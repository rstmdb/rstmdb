//! Persistent replica cursor: the replica's position on the primary.
//!
//! Stored as a small JSON file next to the WAL so a restarted replica can
//! resume streaming instead of re-syncing from scratch.

use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

/// Replica position: the primary WAL offset consumed and the matching local
/// WAL record (its sequence and offset).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplicationCursor {
    pub primary_offset: u64,
    pub local_sequence: u64,
    /// Local WAL offset of the record holding the entry at `primary_offset`.
    /// On resume, the local records after it are the ones to skip. `0` (a
    /// file written before this field existed) means unknown.
    #[serde(default)]
    pub local_offset: u64,
}

/// Compaction floor for a replica's own WAL (#58): a restart resumes from
/// the stored cursor's local record and skips the records after it, so
/// segments from that record on stay. `None` without a cursor (the replica
/// then resumes by sequence and needs no local record); `Some(0)`, keeping
/// everything, when the cursor cannot be read or names no local record.
pub fn cursor_compaction_floor(wal_dir: &Path) -> Option<u64> {
    match ReplicationCursor::load(wal_dir) {
        Ok(None) => None,
        Ok(Some(c)) if c.primary_offset == 0 => None,
        Ok(Some(c)) => Some(c.local_offset),
        Err(_) => Some(0),
    }
}

impl ReplicationCursor {
    pub const FILE_NAME: &'static str = "replication_cursor.json";
    const TMP_NAME: &'static str = "replication_cursor.json.tmp";

    /// Path of the cursor file inside `wal_dir`.
    pub fn path(wal_dir: &Path) -> PathBuf {
        wal_dir.join(Self::FILE_NAME)
    }

    /// Ok(None) when missing. A file that exists but cannot be read or
    /// parsed is an error (`InvalidData` when corrupt), never treated as
    /// missing: the caller must not silently drop to the sequence path.
    pub fn load(wal_dir: &Path) -> std::io::Result<Option<Self>> {
        let path = Self::path(wal_dir);
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_slice(&bytes).map(Some).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt replication cursor {}: {}", path.display(), e),
            )
        })
    }

    /// Atomic: temp file, fsync, rename, fsync dir.
    pub fn store(&self, wal_dir: &Path) -> std::io::Result<()> {
        let path = Self::path(wal_dir);
        let tmp = wal_dir.join(Self::TMP_NAME);
        let data = serde_json::to_vec(self).map_err(std::io::Error::other)?;
        {
            let mut file = File::create(&tmp)?;
            file.write_all(&data)?;
            file.sync_all()?;
        }
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        sync_dir(wal_dir);
        Ok(())
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) {
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;
    use rstmdb_wal::{Wal, WalConfig};
    use tempfile::TempDir;

    fn cur(a: u64, b: u64) -> ReplicationCursor {
        ReplicationCursor {
            primary_offset: a,
            local_sequence: b,
            local_offset: a + b,
        }
    }

    #[test]
    fn local_offset_round_trips() {
        let dir = TempDir::new().unwrap();
        let c = ReplicationCursor {
            primary_offset: 42,
            local_sequence: 7,
            local_offset: 1_099_511_627_812,
        };
        c.store(dir.path()).unwrap();
        let loaded = ReplicationCursor::load(dir.path()).unwrap().unwrap();
        assert_eq!(loaded, c);
        assert_eq!(loaded.local_offset, 1_099_511_627_812);
    }

    #[test]
    fn file_without_local_offset_loads_with_zero() {
        let dir = TempDir::new().unwrap();
        fs::write(
            ReplicationCursor::path(dir.path()),
            br#"{"primary_offset":42,"local_sequence":7}"#,
        )
        .unwrap();
        assert_eq!(
            ReplicationCursor::load(dir.path()).unwrap(),
            Some(ReplicationCursor {
                primary_offset: 42,
                local_sequence: 7,
                local_offset: 0,
            })
        );
    }

    #[test]
    fn store_then_load_round_trips() {
        let dir = TempDir::new().unwrap();
        cur(42, 7).store(dir.path()).unwrap();
        assert_eq!(
            ReplicationCursor::load(dir.path()).unwrap(),
            Some(cur(42, 7))
        );
    }

    #[test]
    fn load_missing_is_none() {
        let dir = TempDir::new().unwrap();
        assert_eq!(ReplicationCursor::load(dir.path()).unwrap(), None);
    }

    #[test]
    fn load_corrupt_cursor_is_error() {
        let dir = TempDir::new().unwrap();
        fs::write(ReplicationCursor::path(dir.path()), b"{\"primary_offset\":").unwrap();
        let err = ReplicationCursor::load(dir.path()).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn store_overwrites_atomically() {
        let dir = TempDir::new().unwrap();
        cur(1, 1).store(dir.path()).unwrap();
        cur(2, 3).store(dir.path()).unwrap();
        assert_eq!(
            ReplicationCursor::load(dir.path()).unwrap(),
            Some(cur(2, 3))
        );
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![ReplicationCursor::FILE_NAME.to_string()]);
    }

    #[test]
    fn wal_open_ignores_cursor_file() {
        let dir = TempDir::new().unwrap();
        let before = Wal::open(WalConfig::new(dir.path()))
            .unwrap()
            .next_sequence();
        cur(10, 5).store(dir.path()).unwrap();
        let wal = Wal::open(WalConfig::new(dir.path())).unwrap();
        assert_eq!(wal.next_sequence(), before);
    }
}
