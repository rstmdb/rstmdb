//! I/O fail points for fault-injection and crash tests (#30).
//!
//! Each point names one file-system step. With the `failpoints` feature a
//! test (or the `FAILPOINTS` environment variable of a server built with the
//! feature) can arm a point with the [`fail`] crate's action syntax:
//!
//! | Action | Effect at the point |
//! |--------|---------------------|
//! | `return` | the step fails with an I/O error |
//! | `return(partial)` | write points only: half the bytes are written, then the step fails |
//! | `return(abort)` | the process aborts at once, as a crash at that step |
//! | `return(partial-abort)` | write points only: half the bytes are written, then the process aborts (a torn write) |
//!
//! Counts and sequences work as in `fail`, e.g. `3*off->return` fails the
//! fourth time the step runs. Without the feature every point compiles to
//! nothing.

use std::io;

/// Creating a new WAL segment file.
pub const SEGMENT_CREATE: &str = "wal::segment::create";
/// Fsync of the WAL directory after creating a segment.
pub const SEGMENT_DIR_SYNC: &str = "wal::segment::dir_sync";
/// Writing a record to a segment (supports `partial`).
pub const SEGMENT_WRITE: &str = "wal::segment::write";
/// Cutting a partially written record off the segment after a failed write.
pub const SEGMENT_ROLLBACK: &str = "wal::segment::rollback";
/// Fsync of a segment.
pub const SEGMENT_SYNC: &str = "wal::segment::sync";
/// Truncating a segment's torn tail during recovery.
pub const SEGMENT_TRUNCATE: &str = "wal::segment::truncate";
/// Deleting a compacted segment file.
pub const COMPACT_UNLINK: &str = "wal::compact::unlink";
/// Renaming the new `compaction_marker.json` into place.
pub const MARKER_RENAME: &str = "wal::marker::rename";

/// Every WAL point, for tests that sweep them.
pub const ALL: &[&str] = &[
    SEGMENT_CREATE,
    SEGMENT_DIR_SYNC,
    SEGMENT_WRITE,
    SEGMENT_ROLLBACK,
    SEGMENT_SYNC,
    SEGMENT_TRUNCATE,
    COMPACT_UNLINK,
    MARKER_RENAME,
];

/// What an armed point asks the caller to do.
#[derive(Debug)]
pub enum Injected {
    /// Fail the step with this error.
    Fail(io::Error),
    /// Write points: write half the bytes, then fail with the error.
    Partial(io::Error),
    /// Write points: write half the bytes, then abort the process.
    PartialAbort,
}

/// Evaluates point `name`: `Ok(())` when it is not armed. Aborts the process
/// for `return(abort)`.
#[inline]
pub fn check(name: &str) -> io::Result<()> {
    match eval(name) {
        None => Ok(()),
        Some(Injected::Fail(e)) | Some(Injected::Partial(e)) => Err(e),
        Some(Injected::PartialAbort) => abort(name),
    }
}

/// `out.write_all(data)` at write point `name`, honouring `partial` and
/// `partial-abort`.
#[inline]
pub fn write_all(name: &str, out: &mut impl io::Write, data: &[u8]) -> io::Result<()> {
    match eval(name) {
        None => out.write_all(data),
        Some(Injected::Fail(e)) => Err(e),
        Some(Injected::Partial(e)) => out.write_all(&data[..data.len() / 2]).and(Err(e)),
        Some(Injected::PartialAbort) => {
            out.write_all(&data[..data.len() / 2])?;
            out.flush()?;
            abort(name)
        }
    }
}

fn abort(name: &str) -> ! {
    eprintln!("fail point {name}: aborting the process");
    std::process::abort()
}

/// Like [`check`], but tells write sites to write part of the data for
/// `return(partial)`.
#[inline]
pub fn eval(name: &str) -> Option<Injected> {
    #[cfg(feature = "failpoints")]
    {
        fail::eval(name, |arg| {
            if arg.as_deref() == Some("abort") {
                abort(name)
            }
            *FIRED.lock().entry(name.to_string()).or_insert(0) += 1;
            match arg.as_deref() {
                Some("partial") => Injected::Partial(injected_error(name)),
                Some("partial-abort") => Injected::PartialAbort,
                _ => Injected::Fail(injected_error(name)),
            }
        })
    }
    #[cfg(not(feature = "failpoints"))]
    {
        let _ = name;
        None
    }
}

/// How many times point `name` has injected a failure in this process, so a
/// test can check that the faults it armed were reached.
#[cfg(feature = "failpoints")]
pub fn fired(name: &str) -> usize {
    FIRED.lock().get(name).copied().unwrap_or(0)
}

#[cfg(feature = "failpoints")]
static FIRED: parking_lot::Mutex<std::collections::BTreeMap<String, usize>> =
    parking_lot::Mutex::new(std::collections::BTreeMap::new());

#[cfg(feature = "failpoints")]
fn injected_error(name: &str) -> io::Error {
    io::Error::other(format!("injected failure at fail point {name}"))
}
