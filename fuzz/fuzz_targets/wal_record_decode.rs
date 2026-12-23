//! WAL records read back from a damaged segment, as recovery does: decode
//! records until the first error or the end, then each payload as an entry.
//!
//! Invariants: no panic; re-encoding a decoded record and decoding it again
//! gives the same record. (Not byte-identical: the two reserved header
//! bytes are ignored on decode and written as 0.)
#![no_main]

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use rstmdb_wal::{WalEntry, WalRecord};

fuzz_target!(|data: &[u8]| {
    let mut buf = BytesMut::from(data);
    let mut offset = 0u64;
    while let Ok(Some(record)) = WalRecord::decode(&mut buf, offset) {
        let mut encoded = record.encode().expect("a decoded record must re-encode");
        let back = WalRecord::decode(&mut encoded, offset)
            .expect("re-encoded record decodes")
            .expect("re-encoded record is complete");
        assert!(encoded.is_empty(), "re-encoded record has trailing bytes");
        assert_eq!(back.header.entry_type, record.header.entry_type);
        assert_eq!(back.header.flags, record.header.flags);
        assert_eq!(back.header.sequence, record.header.sequence);
        assert_eq!(back.payload, record.payload);
        offset = (data.len() - buf.len()) as u64;
        let _ = serde_json::from_slice::<WalEntry>(&record.payload);
    }
});
