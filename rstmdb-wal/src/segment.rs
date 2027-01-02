//! WAL segment management.
//!
//! The WAL is split into fixed-size segments for easier management:
//! - Rotation: New segment when current exceeds size limit
//! - Cleanup: Old segments can be deleted after snapshotting
//! - Recovery: Segments can be read independently

use crate::entry::{WalRecord, WAL_MAGIC};
use crate::error::WalError;
use crate::failpoint;
use crate::RECORD_HEADER_SIZE;
use bytes::BytesMut;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// Segment identifier (monotonically increasing).
pub type SegmentId = u64;

/// Segment file name format: NNNNNNNNNNNNNNNN.wal (16 hex digits)
pub fn segment_filename(id: SegmentId) -> String {
    format!("{:016x}.wal", id)
}

/// Parse segment ID from filename.
pub fn parse_segment_filename(name: &str) -> Option<SegmentId> {
    let name = name.strip_suffix(".wal")?;
    if name.len() != 16 {
        return None;
    }
    u64::from_str_radix(name, 16).ok()
}

/// Minimum spacing between in-memory record-boundary checkpoints.
const INDEX_INTERVAL: u64 = 64 * 1024;

/// Identity of an open file: device and inode on Unix. Elsewhere only the
/// file's existence at its path can be checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl FileIdentity {
    fn of(meta: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
            }
        }
        #[cfg(not(unix))]
        {
            let _ = meta;
            Self {}
        }
    }
}

/// A single WAL segment file.
pub struct Segment {
    id: SegmentId,
    path: PathBuf,
    file: File,
    /// Identity of `file` when it was opened, to detect the path being
    /// deleted or replaced while the segment is in use.
    identity: FileIdentity,
    size: u64,
    max_size: u64,
    sync_pending: bool,
    /// Sparse, sorted record start offsets (roughly one per `INDEX_INTERVAL`
    /// bytes), learned from appends and scans. Lets `read_from` resume near the
    /// requested offset instead of rescanning the segment from the start —
    /// the replication tailer reads the tail every few milliseconds.
    index: Vec<u64>,
}

/// Fsyncs a segment file's data (the `SEGMENT_SYNC` fail point).
pub fn sync_file(file: &File) -> Result<(), WalError> {
    failpoint::check(failpoint::SEGMENT_SYNC)?;
    file.sync_data()?;
    Ok(())
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> Result<(), WalError> {
    failpoint::check(failpoint::SEGMENT_DIR_SYNC)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}

/// Windows cannot fsync a directory; the fail point still marks the step so
/// fault-injection tests behave the same on every platform.
#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> Result<(), WalError> {
    failpoint::check(failpoint::SEGMENT_DIR_SYNC)?;
    Ok(())
}

impl Segment {
    /// Creates a new segment file.
    pub fn create(dir: &Path, id: SegmentId, max_size: u64) -> Result<Self, WalError> {
        let path = dir.join(segment_filename(id));
        failpoint::check(failpoint::SEGMENT_CREATE)?;
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)?;
        // Persist the new directory entry: without it a record fsynced into
        // this segment can vanish with the file after a power loss. If that
        // fails, remove the file so a retry can create the segment again.
        if let Err(e) = sync_dir(dir) {
            drop(file);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        let identity = FileIdentity::of(&file.metadata()?);

        Ok(Self {
            id,
            path,
            file,
            identity,
            size: 0,
            max_size,
            sync_pending: false,
            index: Vec::new(),
        })
    }

    /// Opens an existing segment file for reading and appending.
    pub fn open(dir: &Path, id: SegmentId, max_size: u64) -> Result<Self, WalError> {
        let path = dir.join(segment_filename(id));
        let file = OpenOptions::new().read(true).write(true).open(&path)?;

        let meta = file.metadata()?;
        let size = meta.len();
        let identity = FileIdentity::of(&meta);

        Ok(Self {
            id,
            path,
            file,
            identity,
            size,
            max_size,
            sync_pending: false,
            index: Vec::new(),
        })
    }

    /// Checks that the file at this segment's path is still the file the
    /// segment has open. Returns why not otherwise: the path was deleted
    /// (unlinked), or a different file now exists there (replaced; detected
    /// by device and inode on Unix). One `stat` of the path.
    pub fn verify_on_disk(&self) -> Result<(), String> {
        match std::fs::metadata(&self.path) {
            Ok(meta) if FileIdentity::of(&meta) == self.identity => Ok(()),
            Ok(_) => Err("a different file now exists at this path (replaced)".to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Err("the file was deleted (unlinked)".to_string())
            }
            Err(e) => Err(format!("the file cannot be checked: {}", e)),
        }
    }

    /// Returns the segment ID.
    pub fn id(&self) -> SegmentId {
        self.id
    }

    /// Returns the segment file path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns the current size of the segment.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Returns whether the segment is full.
    pub fn is_full(&self) -> bool {
        self.size >= self.max_size
    }

    /// Returns whether the segment can fit a record of the given size.
    pub fn can_fit(&self, record_size: usize) -> bool {
        self.size + record_size as u64 <= self.max_size
    }

    /// Appends a record to the segment.
    pub fn append(&mut self, record: &WalRecord) -> Result<u64, WalError> {
        let encoded = record.encode()?;
        let offset = self.size;

        self.file.seek(SeekFrom::End(0))?;
        if let Err(e) = failpoint::write_all(failpoint::SEGMENT_WRITE, &mut self.file, &encoded) {
            // Part of the record may be on disk. Cut it off, or the next
            // record would land behind a torn one and recovery would stop
            // there (or refuse to open).
            let cut = failpoint::check(failpoint::SEGMENT_ROLLBACK)
                .and_then(|()| self.file.set_len(offset));
            return match cut {
                Ok(()) => Err(e.into()),
                Err(cut) => Err(WalError::WriteFailed {
                    path: self.path.display().to_string(),
                    reason: format!(
                        "write failed ({e}) and the partial record could not be removed ({cut})"
                    ),
                }),
            };
        }
        self.size += encoded.len() as u64;
        self.sync_pending = true;
        note_boundary(&mut self.index, offset);

        Ok(offset)
    }

    /// Whether records were written since the last sync.
    pub fn sync_pending(&self) -> bool {
        self.sync_pending
    }

    /// Syncs the segment to disk.
    pub fn sync(&mut self) -> Result<(), WalError> {
        if self.sync_pending {
            sync_file(&self.file)?;
            self.sync_pending = false;
        }
        Ok(())
    }

    /// A second handle to the segment file, for an fsync that runs without
    /// the segment lock (group commit).
    pub fn sync_handle(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    /// Records that an fsync through a [`Self::sync_handle`] covered
    /// everything written to the segment so far.
    pub fn mark_synced(&mut self) {
        self.sync_pending = false;
    }

    /// Reads all records from the segment.
    pub fn read_all(&mut self) -> Result<Vec<(u64, WalRecord)>, WalError> {
        self.read_from(0, None)
    }

    /// Reads records whose offset is `>= start`, at most `limit` of them.
    /// `start` need not be a record boundary: scanning resumes from the nearest
    /// known boundary at or before it, and records before `start` are skipped.
    ///
    /// Records before that boundary are not decoded, so corruption there does
    /// not surface here; `read_all` (and recovery) still scan from offset 0.
    pub fn read_from(
        &mut self,
        start: u64,
        limit: Option<usize>,
    ) -> Result<Vec<(u64, WalRecord)>, WalError> {
        let limit = limit.unwrap_or(usize::MAX);
        if limit == 0 {
            return Ok(Vec::new());
        }

        let checkpoint = self.checkpoint_for(start)?;
        match self.scan(checkpoint, start, limit) {
            // Either the file changed behind the index's back in a way the
            // magic check couldn't catch, or there is genuine corruption past
            // the checkpoint. Drop the checkpoints from here on (earlier ones
            // are still trusted) and rescan from 0, which is authoritative.
            Err(_) if checkpoint > 0 => {
                self.index.retain(|&c| c < checkpoint);
                self.scan(0, start, limit)
            }
            result => result,
        }
    }

    /// Returns the nearest indexed record boundary at or before `start`,
    /// verifying it still lies within the file and begins with `WAL_MAGIC`.
    /// The index assumes the file only changes through this `Segment`; if it
    /// was rewritten or truncated out of band, the index is dropped and the
    /// scan restarts from 0.
    ///
    /// Only reads tolerate out-of-band changes: `append` still trusts the
    /// cached `size`, so offsets it returns after such a change are wrong.
    fn checkpoint_for(&mut self, start: u64) -> Result<u64, WalError> {
        let checkpoint = match self.index.partition_point(|&c| c <= start) {
            0 => return Ok(0),
            i => self.index[i - 1],
        };

        let mut magic = [0u8; 4];
        let valid = checkpoint + RECORD_HEADER_SIZE as u64 <= self.file.metadata()?.len() && {
            self.file.seek(SeekFrom::Start(checkpoint))?;
            self.file.read_exact(&mut magic)?;
            magic == WAL_MAGIC
        };
        if valid {
            Ok(checkpoint)
        } else {
            self.index.clear();
            Ok(0)
        }
    }

    /// Decodes records from `offset` (a record boundary) to EOF, returning up
    /// to `limit` of those at or after `start`.
    fn scan(
        &mut self,
        mut offset: u64,
        start: u64,
        limit: usize,
    ) -> Result<Vec<(u64, WalRecord)>, WalError> {
        let from_checkpoint = offset > 0;
        let mut records = Vec::new();

        self.file.seek(SeekFrom::Start(offset))?;
        let mut reader = BufReader::new(&self.file);
        let mut buf = BytesMut::new();

        loop {
            // Read more data if needed
            let mut chunk = vec![0u8; 8192];
            match reader.read(&mut chunk) {
                Ok(0) => break, // EOF
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(e.into()),
            }

            // Try to decode records
            while buf.len() >= RECORD_HEADER_SIZE {
                let record_offset = offset;
                match WalRecord::decode(&mut buf, record_offset)? {
                    Some(record) => {
                        let record_size = record.disk_size();
                        note_boundary(&mut self.index, record_offset);
                        if record_offset >= start {
                            records.push((record_offset, record));
                            if records.len() == limit {
                                return Ok(records);
                            }
                        }
                        offset += record_size as u64;
                    }
                    None => break, // Need more data
                }
            }
        }

        // Undecodable bytes at EOF. From offset 0 that's a torn tail (an append
        // in flight or a crash mid-write) and the records so far are the answer.
        // From a checkpoint it may instead be a stale checkpoint landing on
        // bytes that merely look like a header, so report it and let
        // `read_from` rescan from 0 rather than return a short result.
        if from_checkpoint && !buf.is_empty() {
            return Err(WalError::InvalidHeader {
                offset,
                reason: "undecodable bytes at end of segment".to_string(),
            });
        }

        Ok(records)
    }

    /// Reads a single record at the given offset.
    pub fn read_at(&mut self, offset: u64) -> Result<Option<WalRecord>, WalError> {
        self.file.seek(SeekFrom::Start(offset))?;

        let mut buf = BytesMut::with_capacity(RECORD_HEADER_SIZE + 4096);
        let mut chunk = vec![0u8; RECORD_HEADER_SIZE + 4096];

        loop {
            match self.file.read(&mut chunk) {
                Ok(0) => return Ok(None), // EOF
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(e.into()),
            }

            match WalRecord::decode(&mut buf, offset)? {
                Some(record) => return Ok(Some(record)),
                None => continue, // Need more data
            }
        }
    }

    /// Truncates the segment at the given offset (for recovery from partial writes).
    pub fn truncate_at(&mut self, offset: u64) -> Result<(), WalError> {
        failpoint::check(failpoint::SEGMENT_TRUNCATE)?;
        self.file.set_len(offset)?;
        self.size = offset;
        self.index.retain(|&c| c < offset);
        self.file.seek(SeekFrom::End(0))?;
        // The new length must be durable too, or a power loss could bring
        // the cut bytes back.
        self.sync_pending = true;
        self.sync()?;
        Ok(())
    }
}

/// Records `offset` (a record boundary) in the sparse index unless a
/// checkpoint already exists within `INDEX_INTERVAL` bytes before it.
fn note_boundary(index: &mut Vec<u64>, offset: u64) {
    let i = index.partition_point(|&c| c <= offset);
    if i > 0 && offset < index[i - 1] + INDEX_INTERVAL {
        return;
    }
    index.insert(i, offset);
}

/// Segment directory scanner.
pub struct SegmentScanner;

impl SegmentScanner {
    /// Lists all segment IDs in a directory, sorted ascending.
    pub fn list_segments(dir: &Path) -> Result<Vec<SegmentId>, WalError> {
        let mut segments = Vec::new();

        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if let Some(id) = parse_segment_filename(&name) {
                segments.push(id);
            }
        }

        segments.sort();
        Ok(segments)
    }

    /// Returns the latest segment ID, or None if no segments exist.
    pub fn latest_segment(dir: &Path) -> Result<Option<SegmentId>, WalError> {
        let segments = Self::list_segments(dir)?;
        Ok(segments.last().copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::entry::WalEntryType;
    use crate::DEFAULT_SEGMENT_SIZE;
    use bytes::Bytes;
    use tempfile::TempDir;

    #[test]
    fn test_segment_filename() {
        assert_eq!(segment_filename(0), "0000000000000000.wal");
        assert_eq!(segment_filename(255), "00000000000000ff.wal");
        assert_eq!(segment_filename(0xDEADBEEF), "00000000deadbeef.wal");
    }

    #[test]
    fn test_parse_segment_filename() {
        assert_eq!(parse_segment_filename("0000000000000000.wal"), Some(0));
        assert_eq!(parse_segment_filename("00000000000000ff.wal"), Some(255));
        assert_eq!(parse_segment_filename("invalid.wal"), None);
        assert_eq!(parse_segment_filename("0000000000000000.txt"), None);
    }

    #[test]
    fn test_segment_create_and_append() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();

        let record = WalRecord::new(
            WalEntryType::ApplyEvent,
            1,
            Bytes::from(r#"{"test":"data"}"#),
        );
        let offset = segment.append(&record).unwrap();
        assert_eq!(offset, 0);

        segment.sync().unwrap();
        assert!(segment.size() > 0);
    }

    #[test]
    fn test_segment_read_all() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();

        // Write multiple records
        for i in 0..5 {
            let record = WalRecord::new(
                WalEntryType::ApplyEvent,
                i,
                Bytes::from(format!(r#"{{"seq":{}}}"#, i)),
            );
            segment.append(&record).unwrap();
        }
        segment.sync().unwrap();

        // Read them back
        let records = segment.read_all().unwrap();
        assert_eq!(records.len(), 5);
        for (i, (_, record)) in records.iter().enumerate() {
            assert_eq!(record.header.sequence, i as u64);
        }
    }

    /// Appends `n` records with ~1KB payloads so the segment spans many index
    /// checkpoints. Returns the record start offsets.
    fn fill_segment(segment: &mut Segment, n: u64) -> Vec<u64> {
        (0..n)
            .map(|i| {
                let payload = format!(r#"{{"seq":{},"pad":"{}"}}"#, i, "x".repeat(1000));
                let record = WalRecord::new(WalEntryType::ApplyEvent, i, Bytes::from(payload));
                segment.append(&record).unwrap()
            })
            .collect()
    }

    /// `read_from(start)` must return exactly the records whose offset is
    /// `>= start`, for record boundaries and arbitrary mid-record offsets alike.
    fn assert_read_from_matches(segment: &mut Segment, offsets: &[u64]) {
        let probes = offsets
            .iter()
            .flat_map(|&o| [o, o + 1, o.saturating_sub(1)])
            .chain([0, segment.size(), segment.size() + 10]);
        for start in probes {
            let expected: Vec<u64> = offsets.iter().copied().filter(|&o| o >= start).collect();
            let got: Vec<u64> = segment
                .read_from(start, None)
                .unwrap()
                .into_iter()
                .map(|(o, _)| o)
                .collect();
            assert_eq!(got, expected, "read_from({})", start);
        }
    }

    #[test]
    fn test_segment_read_from_fresh_segment() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let offsets = fill_segment(&mut segment, 300);
        assert_read_from_matches(&mut segment, &offsets);
    }

    #[test]
    fn test_segment_read_from_reopened_segment() {
        let dir = TempDir::new().unwrap();
        let offsets = {
            let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
            let offsets = fill_segment(&mut segment, 300);
            segment.sync().unwrap();
            offsets
        };

        // Reopened: no in-memory index yet. A read from the tail must still be
        // correct (before and after the first full scan builds the index).
        let mut segment = Segment::open(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let last = *offsets.last().unwrap();
        assert_eq!(segment.read_from(last, None).unwrap().len(), 1);
        assert_read_from_matches(&mut segment, &offsets);

        // Appends after reopen keep the index consistent.
        let mut all = offsets.clone();
        all.extend(fill_segment(&mut segment, 50));
        assert_read_from_matches(&mut segment, &all);
    }

    #[test]
    fn test_segment_read_from_after_truncate() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let offsets = fill_segment(&mut segment, 300);

        // Truncate mid-segment, then append different records over the old tail:
        // stale checkpoints past the cut must not be used.
        let cut = offsets[120];
        segment.truncate_at(cut).unwrap();
        let mut all = offsets[..120].to_vec();
        for i in 0..200u64 {
            let payload = format!(r#"{{"new":{},"pad":"{}"}}"#, i, "y".repeat(333));
            let record = WalRecord::new(WalEntryType::ApplyEvent, 1000 + i, Bytes::from(payload));
            all.push(segment.append(&record).unwrap());
        }
        assert_read_from_matches(&mut segment, &all);
    }

    #[test]
    fn test_segment_read_from_survives_out_of_band_rewrite() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let old = fill_segment(&mut segment, 300);
        segment.read_all().unwrap(); // warm the index

        // Rewrite the file in place behind this handle's back (manual repair,
        // copy over a live file) with differently sized records, so learned
        // checkpoints land mid-record or past the new EOF.
        let other = TempDir::new().unwrap();
        let mut replacement = Segment::create(other.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let mut new = Vec::new();
        for i in 0..150u64 {
            let payload = format!(r#"{{"r":{},"pad":"{}"}}"#, i, "z".repeat(777));
            let record = WalRecord::new(WalEntryType::ApplyEvent, i, Bytes::from(payload));
            new.push(replacement.append(&record).unwrap());
        }
        replacement.sync().unwrap();
        std::fs::copy(replacement.path(), segment.path()).unwrap();
        assert!(old.last() > new.last());

        assert_read_from_matches(&mut segment, &new);
    }

    #[test]
    fn test_segment_read_from_limit() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let offsets = fill_segment(&mut segment, 300);

        for (start, limit) in [(0, 0), (0, 5), (offsets[100] + 1, 7), (offsets[290], 50)] {
            let expected: Vec<u64> = offsets
                .iter()
                .copied()
                .filter(|&o| o >= start)
                .take(limit)
                .collect();
            let got: Vec<u64> = segment
                .read_from(start, Some(limit))
                .unwrap()
                .into_iter()
                .map(|(o, _)| o)
                .collect();
            assert_eq!(got, expected, "read_from({}, Some({}))", start, limit);
        }
    }

    /// Overwrites `segment`'s file out of band with a record whose payload
    /// carries `planted` (a fake record header) exactly at a checkpoint the
    /// segment learned earlier, followed by a few ordinary records. Returns the
    /// planted checkpoint and the new file's record offsets.
    fn rewrite_with_planted_header(
        segment: &mut Segment,
        planted: [u8; RECORD_HEADER_SIZE],
    ) -> (u64, Vec<u64>) {
        let checkpoint = segment.index[2];
        let other = TempDir::new().unwrap();
        let mut replacement = Segment::create(other.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();

        let mut payload = vec![b'a'; checkpoint as usize - RECORD_HEADER_SIZE];
        payload.extend_from_slice(&planted);
        payload.extend_from_slice(&[b'b'; 100]);
        let mut offsets = vec![replacement
            .append(&WalRecord::new(
                WalEntryType::ApplyEvent,
                0,
                Bytes::from(payload),
            ))
            .unwrap()];
        for i in 1..6u64 {
            let record = WalRecord::new(WalEntryType::ApplyEvent, i, Bytes::from("{}"));
            offsets.push(replacement.append(&record).unwrap());
        }
        replacement.sync().unwrap();
        std::fs::copy(replacement.path(), segment.path()).unwrap();
        (checkpoint, offsets)
    }

    fn fake_header(entry_type: u8, payload_len: u32) -> [u8; RECORD_HEADER_SIZE] {
        let mut h = [0u8; RECORD_HEADER_SIZE];
        h[0..4].copy_from_slice(&WAL_MAGIC);
        h[4] = entry_type;
        h[8..12].copy_from_slice(&payload_len.to_be_bytes());
        h
    }

    fn read_offsets(segment: &mut Segment, start: u64) -> Vec<u64> {
        segment
            .read_from(start, None)
            .unwrap()
            .into_iter()
            .map(|(o, _)| o)
            .collect()
    }

    #[test]
    fn test_segment_stale_checkpoint_with_magic_but_invalid_header() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        fill_segment(&mut segment, 300);
        segment.read_all().unwrap();

        // Passes the magic check, then fails to decode (unknown entry type):
        // the scan must fall back to offset 0 instead of erroring.
        let (checkpoint, offsets) =
            rewrite_with_planted_header(&mut segment, fake_header(0x7f, 10));
        let expected: Vec<u64> = offsets
            .iter()
            .copied()
            .filter(|&o| o >= checkpoint)
            .collect();
        assert_eq!(read_offsets(&mut segment, checkpoint), expected);
        assert_read_from_matches(&mut segment, &offsets);
    }

    #[test]
    fn test_segment_stale_checkpoint_with_magic_and_overlong_length() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        fill_segment(&mut segment, 300);
        segment.read_all().unwrap();

        // Valid-looking header whose length runs past EOF: decoding just waits
        // for more data until EOF. From a checkpoint that must not silently
        // return a short result.
        let header = fake_header(WalEntryType::ApplyEvent as u8, 1_000_000);
        let (checkpoint, offsets) = rewrite_with_planted_header(&mut segment, header);
        let expected: Vec<u64> = offsets
            .iter()
            .copied()
            .filter(|&o| o >= checkpoint)
            .collect();
        assert_eq!(read_offsets(&mut segment, checkpoint), expected);
        assert_read_from_matches(&mut segment, &offsets);
    }

    #[test]
    fn test_segment_corruption_past_checkpoint_is_reported() {
        let dir = TempDir::new().unwrap();
        let mut segment = Segment::create(dir.path(), 1, DEFAULT_SEGMENT_SIZE).unwrap();
        let offsets = fill_segment(&mut segment, 300);
        segment.read_all().unwrap();
        // Genuine corruption: flip a payload byte of the last record (CRC
        // mismatch), which lies past the last learned checkpoint.
        let bad = *offsets.last().unwrap();
        let checkpoint = *segment.index.iter().rev().find(|&&c| c <= bad).unwrap();
        let earlier: Vec<u64> = segment
            .index
            .iter()
            .copied()
            .filter(|&c| c < checkpoint)
            .collect();
        assert!(!earlier.is_empty());
        {
            let mut f = OpenOptions::new().write(true).open(segment.path()).unwrap();
            f.seek(SeekFrom::Start(bad + RECORD_HEADER_SIZE as u64 + 1))
                .unwrap();
            std::io::Write::write_all(&mut f, b"#").unwrap();
        }

        assert!(segment.read_from(bad, None).is_err());
        assert!(
            earlier.iter().all(|c| segment.index.contains(c)),
            "checkpoints before the corruption should survive: {:?}",
            segment.index
        );
    }
}
