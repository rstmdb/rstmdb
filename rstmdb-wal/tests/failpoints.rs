//! Fault injection for the WAL (#30). Run with `--features failpoints`.
//!
//! The invariant: every append that returned `Ok` is read back, in order,
//! after the WAL is reopened. An append that returned an error has an
//! unknown outcome (like a timeout): it may or may not be there.
#![cfg(feature = "failpoints")]

use fail::FailScenario;
use rstmdb_wal::failpoint::{self, ALL};
use rstmdb_wal::{FsyncPolicy, Wal, WalConfig, WalEntry, WalError, WalOffset};
use std::path::Path;

fn config(dir: &Path) -> WalConfig {
    WalConfig::new(dir)
        .with_segment_size(1024)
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

/// `acked` must appear in `recovered` in order; `recovered` may also hold
/// entries whose append failed, but nothing that was never attempted.
fn assert_acked_survive(acked: &[i64], attempted: i64, recovered: &[i64]) {
    let mut it = recovered.iter();
    for a in acked {
        assert!(
            it.any(|r| r == a),
            "acknowledged entry {a} lost or out of order; recovered {recovered:?}"
        );
    }
    for r in recovered {
        assert!(
            (0..attempted).contains(r),
            "entry {r} was never written; recovered {recovered:?}"
        );
    }
}

/// A write that fails halfway leaves a torn record at the end of the
/// segment. A later append must not land behind it: recovery stops at the
/// torn record and would drop the acknowledged entry.
#[test]
fn partial_write_does_not_hide_later_acknowledged_entries() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    wal.append(&tick(0)).unwrap();

    fail::cfg(failpoint::SEGMENT_WRITE, "1*return(partial)").unwrap();
    assert!(wal.append(&tick(1)).is_err());
    let mut acked = vec![0];
    if wal.append(&tick(2)).is_ok() {
        acked.push(2);
    }
    drop(wal);
    fail::remove(failpoint::SEGMENT_WRITE);

    let wal = Wal::open(config(dir.path())).unwrap();
    assert_acked_survive(&acked, 3, &timestamps(&wal));
    scenario.teardown();
}

/// A write that failed and was cut off leaves nothing on disk, so it must
/// not use up a sequence number: a gap at the start of the retained WAL
/// would make a replica that has everything look too far behind.
#[test]
fn rolled_back_write_leaves_no_sequence_gap() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    assert_eq!(wal.append(&tick(0)).unwrap().0, 1);

    fail::cfg(failpoint::SEGMENT_WRITE, "1*return(partial)").unwrap();
    assert!(wal.append(&tick(1)).is_err());
    fail::remove(failpoint::SEGMENT_WRITE);
    assert_eq!(wal.append(&tick(2)).unwrap().0, 2);
    drop(wal);

    let wal = Wal::open(config(dir.path())).unwrap();
    let sequences: Vec<u64> = wal
        .read_from(WalOffset::from_u64(0), None)
        .unwrap()
        .into_iter()
        .map(|(seq, _, _)| seq)
        .collect();
    assert_eq!(sequences, vec![1, 2]);
    assert_eq!(wal.append(&tick(3)).unwrap().0, 3);
    scenario.teardown();
}

/// After a failed fsync the kernel may already have dropped the dirty
/// pages, so a later successful fsync proves nothing about them. The WAL
/// must refuse every later write instead of acknowledging on top of them.
#[test]
fn failed_fsync_refuses_later_writes() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    wal.append(&tick(0)).unwrap();

    fail::cfg(failpoint::SEGMENT_SYNC, "1*return").unwrap();
    assert!(wal.append(&tick(1)).is_err());
    fail::remove(failpoint::SEGMENT_SYNC);

    let err = wal
        .append(&tick(2))
        .expect_err("a write after a failed fsync was acknowledged");
    assert!(!err.is_retryable(), "{err}");
    assert!(wal.check_writable().is_err());
    assert!(
        wal.sync().is_err(),
        "sync after a failed fsync must not report success"
    );
    scenario.teardown();
}

/// A failed fsync of the WAL directory after creating a segment must not
/// leave the file behind: every later rotation would try to create the
/// same segment and fail, refusing writes until a restart.
#[test]
fn failed_dir_sync_does_not_block_rotation() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    wal.append(&tick(0)).unwrap(); // creates segment 1
    fail::cfg(failpoint::SEGMENT_DIR_SYNC, "1*return").unwrap();
    let mut failed = 0;
    let mut i = 1;
    // Fill segment 1 until rotation to segment 2 fails once, then succeeds.
    while failed == 0 && i < 100 {
        if wal.append(&tick(i)).is_err() {
            failed += 1;
        }
        i += 1;
    }
    assert_eq!(failed, 1, "rotation never failed");
    fail::remove(failpoint::SEGMENT_DIR_SYNC);
    for j in i..i + 5 {
        wal.append(&tick(j))
            .unwrap_or_else(|e| panic!("append after a failed rotation: {e}"));
    }
    scenario.teardown();
}

/// If the partial record cannot be cut off, the WAL refuses further writes;
/// recovery then truncates the torn tail and the acknowledged entries are
/// all there.
#[test]
fn unremovable_partial_write_fails_closed_and_recovers() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    wal.append(&tick(0)).unwrap();
    wal.append(&tick(1)).unwrap();

    fail::cfg(failpoint::SEGMENT_WRITE, "1*return(partial)").unwrap();
    fail::cfg(failpoint::SEGMENT_ROLLBACK, "1*return").unwrap();
    let err = wal.append(&tick(2)).unwrap_err();
    assert!(err.is_fail_closed(), "{err}");
    fail::remove(failpoint::SEGMENT_WRITE);
    fail::remove(failpoint::SEGMENT_ROLLBACK);
    assert!(wal.append(&tick(3)).unwrap_err().is_fail_closed());
    drop(wal);

    let wal = Wal::open(config(dir.path())).unwrap();
    assert_eq!(timestamps(&wal), vec![0, 1]);
    wal.append(&tick(4)).unwrap();
    scenario.teardown();
}

/// Recovery that cannot cut a torn tail off refuses to open, instead of
/// appending behind the torn record; the next open, with the fault gone,
/// recovers every complete entry.
#[test]
fn failed_tail_truncation_refuses_to_open() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = Wal::open(config(dir.path())).unwrap();
    for i in 0..3 {
        wal.append(&tick(i)).unwrap();
    }
    let segment = dir.path().join(rstmdb_wal::segment::segment_filename(1));
    drop(wal);
    // A torn tail: half a record header.
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    std::io::Write::write_all(&mut f, b"WLOG\x01\x00\x00\x00\x10").unwrap();
    drop(f);

    fail::cfg(failpoint::SEGMENT_TRUNCATE, "return").unwrap();
    assert!(Wal::open(config(dir.path())).is_err());
    fail::remove(failpoint::SEGMENT_TRUNCATE);

    let wal = Wal::open(config(dir.path())).unwrap();
    assert_eq!(timestamps(&wal), vec![0, 1, 2]);
    wal.append(&tick(3)).unwrap();
    drop(wal);
    let wal = Wal::open(config(dir.path())).unwrap();
    assert_eq!(timestamps(&wal), vec![0, 1, 2, 3]);
    scenario.teardown();
}

/// Every fail point, failing on its n-th use, during a workload that
/// rotates segments and syncs, with and without compaction (compaction can
/// delete a damaged segment and hide the damage): acknowledged entries
/// survive a reopen, and the WAL reopens.
#[test]
fn acknowledged_entries_survive_any_single_failure() {
    let scenario = FailScenario::setup();
    for compact in [false, true] {
        for &point in ALL {
            for nth in 0..6 {
                for action in ["return", "return(partial)"] {
                    if action == "return(partial)" && point != failpoint::SEGMENT_WRITE {
                        continue;
                    }
                    let dir = tempfile::TempDir::new().unwrap();
                    let wal = Wal::open(config(dir.path())).unwrap();
                    fail::cfg(point, &format!("{nth}*off->1*{action}")).unwrap();

                    let mut acked = Vec::new();
                    // Entries before the last successful compaction point may be gone.
                    let mut compacted_below = 0;
                    let attempted = 40;
                    for i in 0..attempted {
                        match wal.append(&tick(i)) {
                            Ok((_, off)) => {
                                acked.push(i);
                                if compact && i % 10 == 9 && wal.compact_before(off).is_ok() {
                                    compacted_below = i;
                                }
                            }
                            Err(WalError::Json(e)) => panic!("{e}"),
                            Err(_) => {}
                        }
                    }
                    drop(wal);
                    fail::remove(point);

                    let wal = Wal::open(config(dir.path())).unwrap_or_else(|e| {
                    panic!("{point} ({nth}*off->{action}), compaction: {compact}: reopen failed: {e}")
                });
                    let recovered = timestamps(&wal);
                    let acked: Vec<i64> = acked
                        .into_iter()
                        .filter(|a| *a >= compacted_below)
                        .collect();
                    let label = format!("{point} ({nth}*off->{action}), compaction: {compact}");
                    std::panic::catch_unwind(|| {
                        assert_acked_survive(&acked, attempted, &recovered)
                    })
                    .unwrap_or_else(|_| panic!("{label}"));
                }
            }
        }
    }
    // Rollback runs only after a failed write, truncate only in recovery:
    // both have their own tests.
    for &point in ALL {
        if point != failpoint::SEGMENT_ROLLBACK && point != failpoint::SEGMENT_TRUNCATE {
            assert!(failpoint::fired(point) > 0, "{point} never fired");
        }
    }
    scenario.teardown();
}

/// Under `every_write`, writers waiting on a group fsync that fails must
/// not be acknowledged (#59): the failed fsync may have covered their
/// records, and no later fsync can prove them durable.
#[test]
fn failed_group_fsync_fails_waiting_writers() {
    let scenario = FailScenario::setup();
    let dir = tempfile::TempDir::new().unwrap();
    let wal = std::sync::Arc::new(Wal::open(config(dir.path())).unwrap());
    wal.append(&tick(0)).unwrap();

    // The leader's fsync blocks, so the others queue behind it.
    fail::cfg(failpoint::SEGMENT_SYNC, "pause").unwrap();
    let writers: Vec<_> = (1..=4)
        .map(|n| {
            let wal = wal.clone();
            let h = std::thread::spawn(move || wal.append(&tick(n)));
            std::thread::sleep(std::time::Duration::from_millis(50));
            h
        })
        .collect();
    fail::cfg(failpoint::SEGMENT_SYNC, "return").unwrap();
    let results: Vec<Result<_, WalError>> =
        writers.into_iter().map(|h| h.join().unwrap()).collect();
    fail::remove(failpoint::SEGMENT_SYNC);

    let acked: Vec<i64> = results
        .iter()
        .zip(1..)
        .filter(|(r, _)| r.is_ok())
        .map(|(_, n)| n)
        .collect();
    // The first writer's fsync resumes with the old action or fails; every
    // writer after it waited on an fsync that failed.
    assert!(acked.iter().all(|&n| n == 1), "acknowledged {acked:?}");
    assert!(results[1..].iter().all(|r| r.is_err()));
    assert!(wal.append(&tick(5)).is_err(), "WAL kept accepting writes");
    drop(wal);

    let wal = Wal::open(config(dir.path())).unwrap();
    let mut all = vec![0];
    all.extend(acked);
    assert_acked_survive(&all, 6, &timestamps(&wal));
    scenario.teardown();
}
