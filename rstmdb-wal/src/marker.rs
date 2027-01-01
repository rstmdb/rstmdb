//! Persistent `compacted_through` marker.
//!
//! Remembers the start offset of the last record in the newest segment ever
//! deleted by compaction, so a replica positioned exactly on that record
//! (which needs nothing from the deleted segment) is not rejected.

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

pub(crate) const FILE_NAME: &str = "compaction_marker.json";
const TMP_NAME: &str = "compaction_marker.json.tmp";

#[derive(Serialize, Deserialize)]
struct Marker {
    compacted_through: u64,
}

/// Loads the marker. Missing file or corrupt content yields `None`.
pub(crate) fn load(dir: &Path) -> Option<u64> {
    let path = dir.join(FILE_NAME);
    let data = match fs::read(&path) {
        Ok(d) => d,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!("cannot read compaction marker {}: {}", path.display(), e);
            }
            return None;
        }
    };
    match serde_json::from_slice::<Marker>(&data) {
        Ok(m) => Some(m.compacted_through),
        Err(e) => {
            tracing::warn!(
                "ignoring corrupt compaction marker {}: {}",
                path.display(),
                e
            );
            None
        }
    }
}

/// Atomically stores the marker: temp file, fsync, rename, fsync dir.
pub(crate) fn store(dir: &Path, value: u64) -> std::io::Result<()> {
    let path = dir.join(FILE_NAME);
    let tmp = dir.join(TMP_NAME);
    let data = serde_json::to_vec(&Marker {
        compacted_through: value,
    })
    .map_err(std::io::Error::other)?;
    {
        let mut file = File::create(&tmp)?;
        file.write_all(&data)?;
        file.sync_all()?;
    }
    if let Err(e) = crate::failpoint::check(crate::failpoint::MARKER_RENAME)
        .and_then(|()| fs::rename(&tmp, &path))
    {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    sync_dir(dir);
    Ok(())
}

/// Removes the marker file (no marker). Missing file is fine.
pub(crate) fn clear(dir: &Path) -> std::io::Result<()> {
    match fs::remove_file(dir.join(FILE_NAME)) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    sync_dir(dir);
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}
