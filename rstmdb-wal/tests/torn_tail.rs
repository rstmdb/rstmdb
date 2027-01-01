//! On-disk damage a crash leaves behind, without fault injection (#30).

use rstmdb_wal::segment::segment_filename;
use rstmdb_wal::{FsyncPolicy, Wal, WalConfig, WalEntry, WalOffset};
use std::path::Path;

fn config(dir: &Path) -> WalConfig {
    WalConfig::new(dir)
        .with_segment_size(64 * 1024)
        .with_fsync_policy(FsyncPolicy::EveryWrite)
}

fn tick(n: i64) -> WalEntry {
    WalEntry::Checkpoint { timestamp: n }
}

fn timestamps(wal: &Wal) -> Vec<i64> {
    wal.read_from(WalOffset::from_u64(0), None)
        .unwrap()
        .into_iter()
        .map(|(_, _, e)| match e {
            WalEntry::Checkpoint { timestamp } => timestamp,
            other => panic!("unexpected entry {other:?}"),
        })
        .collect()
}

/// A crash in the middle of an append leaves part of a record at the end of
/// the newest segment. After the restart, new entries must not land behind
/// it: the next recovery would stop at the torn record (dropping them) or
/// refuse to open on a CRC mismatch.
#[test]
fn entries_appended_after_a_torn_tail_survive_the_next_restart() {
    // Size of one record, from a scratch WAL.
    let probe = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(probe.path())).unwrap();
    wal.append(&tick(0)).unwrap();
    let record = std::fs::metadata(probe.path().join(segment_filename(1)))
        .unwrap()
        .len();
    drop(wal);

    for kept in 1..record {
        let dir = tempfile::TempDir::new().unwrap();
        let wal = Wal::open(config(dir.path())).unwrap();
        for i in 0..3 {
            wal.append(&tick(i)).unwrap();
        }
        drop(wal);
        // Entry 2 was being written when the process died: only `kept` of
        // its bytes reached the file.
        let segment = dir.path().join(segment_filename(1));
        let full = std::fs::metadata(&segment).unwrap().len();
        let f = std::fs::OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap();
        f.set_len(full - record + kept).unwrap();
        drop(f);

        let wal = Wal::open(config(dir.path()))
            .unwrap_or_else(|e| panic!("kept {kept} of {record} bytes: first open: {e}"));
        assert_eq!(
            timestamps(&wal),
            vec![0, 1],
            "kept {kept} of {record} bytes"
        );
        wal.append(&tick(3)).unwrap();
        wal.append(&tick(4)).unwrap();
        drop(wal);

        let wal = Wal::open(config(dir.path()))
            .unwrap_or_else(|e| panic!("kept {kept} of {record} bytes: second open: {e}"));
        assert_eq!(
            timestamps(&wal),
            vec![0, 1, 3, 4],
            "kept {kept} of {record} bytes"
        );
    }
}

fn segment_with_three(dir: &Path) -> (std::path::PathBuf, u64) {
    let wal = Wal::open(config(dir)).unwrap();
    for i in 0..3 {
        wal.append(&tick(i)).unwrap();
    }
    drop(wal);
    let segment = dir.join(segment_filename(1));
    let len = std::fs::metadata(&segment).unwrap().len();
    (segment, len)
}

/// A zero-filled tail (the file grew, its data never reached the disk) is
/// cut like a torn record.
#[test]
fn zero_filled_tail_is_cut() {
    let dir = tempfile::TempDir::new().unwrap();
    let (segment, _) = segment_with_three(dir.path());
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    std::io::Write::write_all(&mut f, &[0u8; 4096]).unwrap();
    drop(f);

    let wal = Wal::open(config(dir.path())).unwrap();
    wal.append(&tick(3)).unwrap();
    drop(wal);
    let wal = Wal::open(config(dir.path())).unwrap();
    assert_eq!(timestamps(&wal), vec![0, 1, 2, 3]);
}

/// Zeroes in the middle of the newest segment with complete records after
/// them are damage, not a torn tail: opening refuses rather than deleting
/// the records behind them.
#[test]
fn records_behind_a_zeroed_region_are_kept() {
    let dir = tempfile::TempDir::new().unwrap();
    let (segment, len) = segment_with_three(dir.path());
    let record = len / 3;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .open(&segment)
        .unwrap();
    std::io::Seek::seek(&mut f, std::io::SeekFrom::Start(record)).unwrap();
    std::io::Write::write_all(&mut f, &vec![0u8; record as usize]).unwrap();
    drop(f);

    let err = match Wal::open(config(dir.path())) {
        Ok(_) => panic!("opened over a damaged segment"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("segment"), "{err}");
    assert_eq!(std::fs::metadata(&segment).unwrap().len(), len);
}

/// A read-only open (used to read the head of a live WAL) leaves a partial
/// record alone, since it may be an append still in progress, and refuses
/// writes.
#[test]
fn read_only_open_changes_nothing() {
    let dir = tempfile::TempDir::new().unwrap();
    let (segment, _) = segment_with_three(dir.path());
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    std::io::Write::write_all(&mut f, b"WLOG\x01\x00\x00\x00\x00\x00\x10\x00").unwrap();
    drop(f);
    let len = std::fs::metadata(&segment).unwrap().len();

    let wal = Wal::open_read_only(config(dir.path())).unwrap();
    assert_eq!(timestamps(&wal), vec![0, 1, 2]);
    assert!(wal.append(&tick(3)).is_err());
    assert!(wal.sync().is_err());
    drop(wal);
    assert_eq!(std::fs::metadata(&segment).unwrap().len(), len);

    let missing = dir.path().join("none");
    assert!(Wal::open_read_only(config(&missing)).is_err() || !missing.exists());
    assert!(
        !missing.exists(),
        "a read-only open created the WAL directory"
    );
}
