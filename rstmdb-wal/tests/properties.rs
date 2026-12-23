//! Property tests for the WAL record format and the WAL itself (#31).

use bytes::{Bytes, BytesMut};
use proptest::prelude::*;
use rstmdb_wal::{FsyncPolicy, Wal, WalConfig, WalEntry, WalEntryType, WalOffset, WalRecord};
use serde_json::Value;

fn entry_type() -> impl Strategy<Value = WalEntryType> {
    prop_oneof![
        Just(WalEntryType::PutMachine),
        Just(WalEntryType::CreateInstance),
        Just(WalEntryType::ApplyEvent),
        Just(WalEntryType::DeleteInstance),
        Just(WalEntryType::Snapshot),
        Just(WalEntryType::Checkpoint),
        Just(WalEntryType::FlushAll),
        Just(WalEntryType::Noop),
    ]
}

/// Arbitrary JSON, including any finite f64.
fn json() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::Bool),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>()
            .prop_filter("finite", |f| f.is_finite())
            .prop_map(Value::from),
        ".{0,12}".prop_map(Value::String),
    ];
    leaf.prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
            prop::collection::btree_map(".{0,6}", inner, 0..4)
                .prop_map(|m| Value::Object(m.into_iter().collect())),
        ]
    })
}

fn ctx() -> impl Strategy<Value = Value> {
    prop::collection::btree_map("[a-z]{1,4}", json(), 0..4)
        .prop_map(|m| Value::Object(m.into_iter().collect()))
}

fn wal_entry() -> impl Strategy<Value = WalEntry> {
    let id = "[a-z0-9-]{1,8}";
    let key = prop::option::of("[a-z0-9]{1,8}");
    prop_oneof![
        (id, ctx(), key.clone()).prop_map(|(instance_id, initial_ctx, idempotency_key)| {
            WalEntry::CreateInstance {
                instance_id,
                machine: "m".into(),
                version: 1,
                initial_state: "a".into(),
                initial_ctx,
                idempotency_key,
            }
        }),
        (id, ctx(), ctx(), key.clone()).prop_map(|(instance_id, payload, ctx, idempotency_key)| {
            WalEntry::ApplyEvent {
                instance_id,
                event: "GO".into(),
                from_state: "a".into(),
                to_state: "b".into(),
                payload,
                ctx,
                event_id: None,
                idempotency_key,
            }
        }),
        (id, key, prop::option::of(any::<i64>())).prop_map(
            |(instance_id, idempotency_key, deleted_at)| WalEntry::DeleteInstance {
                instance_id,
                idempotency_key,
                deleted_at,
            }
        ),
        any::<i64>().prop_map(|timestamp| WalEntry::Checkpoint { timestamp }),
    ]
}

/// Entries have no `PartialEq`; compare their JSON.
fn same(a: &WalEntry, b: &WalEntry) -> bool {
    serde_json::to_value(a).unwrap() == serde_json::to_value(b).unwrap()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// encode -> decode returns the record, and consumes exactly its bytes.
    #[test]
    fn record_round_trips(
        ty in entry_type(),
        seq in any::<u64>(),
        payload in prop::collection::vec(any::<u8>(), 0..2048),
        trailing in prop::collection::vec(any::<u8>(), 0..16),
    ) {
        let record = WalRecord::new(ty, seq, Bytes::from(payload.clone()));
        let mut buf = record.encode().unwrap();
        let len = buf.len();
        buf.extend_from_slice(&trailing);
        let back = WalRecord::decode(&mut buf, 0).unwrap().expect("complete record");
        prop_assert_eq!(back.header.entry_type, ty);
        prop_assert_eq!(back.header.sequence, seq);
        prop_assert_eq!(back.payload.as_ref(), payload.as_slice());
        prop_assert_eq!(buf.len(), trailing.len());
        prop_assert_eq!(back.disk_size(), len);
    }

    /// A record cut short anywhere (a torn write at the WAL tail) reads as
    /// "incomplete", never as an error or a different record.
    #[test]
    fn truncated_record_is_incomplete(
        ty in entry_type(),
        seq in any::<u64>(),
        payload in prop::collection::vec(any::<u8>(), 1..512),
        cut in any::<prop::sample::Index>(),
    ) {
        let full = WalRecord::new(ty, seq, Bytes::from(payload)).encode().unwrap();
        let at = cut.index(full.len());
        let mut buf = BytesMut::from(&full[..at]);
        prop_assert!(WalRecord::decode(&mut buf, 0).unwrap().is_none());
        prop_assert_eq!(buf.len(), at, "an incomplete decode must not consume input");
    }

    /// A single flipped payload bit is reported as corruption.
    #[test]
    fn flipped_payload_bit_is_detected(
        seq in any::<u64>(),
        payload in prop::collection::vec(any::<u8>(), 1..512),
        bit in any::<prop::sample::Index>(),
    ) {
        let mut buf = WalRecord::new(WalEntryType::ApplyEvent, seq, Bytes::from(payload))
            .encode()
            .unwrap();
        let header = 24; // RECORD_HEADER_SIZE
        let i = header * 8 + bit.index((buf.len() - header) * 8);
        buf[i / 8] ^= 1 << (i % 8);
        prop_assert!(WalRecord::decode(&mut buf, 0).is_err());
    }

    /// Entries appended to a WAL read back unchanged, in order, with their
    /// sequences, also after the WAL is reopened. Small segments force
    /// rotation.
    #[test]
    fn appended_entries_read_back_after_reopen(
        entries in prop::collection::vec(wal_entry(), 1..40),
    ) {
        let dir = tempfile::TempDir::new().unwrap();
        let config = || {
            WalConfig::new(dir.path())
                .with_segment_size(2048)
                .with_fsync_policy(FsyncPolicy::Never)
        };
        let wal = Wal::open(config()).unwrap();
        let mut written = Vec::new();
        for e in &entries {
            let (seq, off) = wal.append(e).unwrap();
            written.push((seq, off));
        }
        drop(wal);

        let wal = Wal::open(config()).unwrap();
        let read = wal.read_from(WalOffset::from_u64(0), None).unwrap();
        prop_assert_eq!(read.len(), entries.len());
        for ((seq, off, got), (e, (wseq, woff))) in read.iter().zip(entries.iter().zip(&written)) {
            prop_assert_eq!(seq, wseq);
            prop_assert_eq!(off, woff);
            prop_assert!(same(got, e), "entry changed: wrote {:?}, read {:?}", e, got);
        }
    }
}
