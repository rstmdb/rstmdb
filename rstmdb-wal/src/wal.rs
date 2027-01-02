//! Main WAL implementation.

use crate::entry::{WalEntry, WalRecord, WalRecordHeader};
use crate::error::WalError;
use crate::segment::{Segment, SegmentId, SegmentScanner};
use crate::{DEFAULT_SEGMENT_SIZE, RECORD_HEADER_SIZE};
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

/// Fsync policy for WAL writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FsyncPolicy {
    /// Fsync after every write (safest, slowest).
    #[default]
    EveryWrite,
    /// Fsync after N writes.
    EveryN(u32),
    /// Fsync after N milliseconds (group commit).
    EveryMs(u32),
    /// Never fsync automatically (caller must call sync), except that a
    /// segment is synced once when it is sealed at rotation.
    Never,
}

/// WAL configuration.
#[derive(Debug, Clone)]
pub struct WalConfig {
    /// Directory to store WAL segments.
    pub dir: PathBuf,
    /// Maximum segment size before rotation.
    pub segment_size: u64,
    /// Fsync policy.
    pub fsync_policy: FsyncPolicy,
}

impl WalConfig {
    /// Creates a new WAL configuration with defaults.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_wal::{WalConfig, FsyncPolicy};
    ///
    /// let config = WalConfig::new("/tmp/wal")
    ///     .with_segment_size(32 * 1024 * 1024)
    ///     .with_fsync_policy(FsyncPolicy::Never);
    /// ```
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            segment_size: DEFAULT_SEGMENT_SIZE,
            fsync_policy: FsyncPolicy::default(),
        }
    }

    pub fn with_segment_size(mut self, size: u64) -> Self {
        self.segment_size = size;
        self
    }

    pub fn with_fsync_policy(mut self, policy: FsyncPolicy) -> Self {
        self.fsync_policy = policy;
        self
    }
}

/// Global WAL offset: (segment_id, offset_within_segment)
/// We encode this as a single u64: segment_id << 40 | offset
/// This gives us ~1TB per segment and ~1 million segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WalOffset(u64);

impl WalOffset {
    const OFFSET_BITS: u64 = 40;
    const OFFSET_MASK: u64 = (1 << Self::OFFSET_BITS) - 1;

    /// Creates a new WAL offset from a segment ID and offset within the segment.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_wal::WalOffset;
    ///
    /// let offset = WalOffset::new(1, 42);
    /// assert_eq!(offset.segment_id(), 1);
    /// assert_eq!(offset.offset(), 42);
    ///
    /// // Roundtrip through u64
    /// let raw = offset.as_u64();
    /// assert_eq!(WalOffset::from_u64(raw), offset);
    /// ```
    pub fn new(segment_id: SegmentId, offset: u64) -> Self {
        assert!(offset <= Self::OFFSET_MASK, "offset too large");
        Self((segment_id << Self::OFFSET_BITS) | offset)
    }

    pub fn segment_id(&self) -> SegmentId {
        self.0 >> Self::OFFSET_BITS
    }

    pub fn offset(&self) -> u64 {
        self.0 & Self::OFFSET_MASK
    }

    pub fn as_u64(&self) -> u64 {
        self.0
    }

    pub fn from_u64(value: u64) -> Self {
        Self(value)
    }
}

/// I/O statistics for the WAL.
#[derive(Debug, Clone, Copy, Default)]
pub struct WalStats {
    /// Total bytes written to WAL.
    pub bytes_written: u64,
    /// Total bytes read from WAL.
    pub bytes_read: u64,
    /// Total write operations.
    pub writes: u64,
    /// Total read operations.
    pub reads: u64,
    /// Total fsync operations.
    pub fsyncs: u64,
}

/// Test-only hook invoked with each entry's assigned sequence number, right
/// after the sequence is allocated and BEFORE the segment write. Lets tests
/// force a specific interleaving of concurrent appends.
#[cfg(feature = "test-hooks")]
pub type AppendHook = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

/// Write-Ahead Log.
pub struct Wal {
    config: WalConfig,
    /// Current segment for writing.
    current_segment: Mutex<Option<Segment>>,
    /// All open segments for reading.
    segments: RwLock<BTreeMap<SegmentId, Arc<Mutex<Segment>>>>,
    /// Next sequence number.
    next_sequence: AtomicU64,
    /// Writes since last fsync (for EveryN policy).
    writes_since_sync: AtomicU64,
    /// Records appended so far; counted under `current_segment`, so a
    /// value read under that lock covers exactly the records written.
    appended: AtomicU64,
    /// Every record counted in `appended` up to this value is on disk.
    synced_through: AtomicU64,
    /// Held by the writer running a group fsync under `every_write`, with
    /// a second handle to the segment it last synced (see
    /// [`Self::wait_durable`]). Taken before `current_segment`, never after.
    group_sync: Mutex<Option<(SegmentId, std::fs::File)>>,
    /// Held across every segment fsync and what its result decides
    /// (latching the WAL, or advancing `synced_through`). The group fsync
    /// runs on a second handle to the same open file, which shares its
    /// writeback error: if two fsyncs overlapped, one could return Ok after
    /// the other got the error, before it was latched. Innermost: nothing
    /// else is locked while it is held.
    fsync_lock: Mutex<()>,
    /// Is the WAL closed?
    closed: AtomicBool,
    /// Set once the WAL must refuse writes until restart: the open segment
    /// was found deleted or replaced on disk, or a write or fsync failed
    /// (see [`WalError::is_fail_closed`]). Every append is refused from then on.
    detached: std::sync::OnceLock<WalError>,
    /// Start offset of the last record in the newest compacted-away segment.
    compacted_through: Mutex<Option<u64>>,
    /// Serializes `compact_before`: marker computation, marker store/clear and
    /// segment deletion form one critical section, so a concurrent call can
    /// never leave the marker below the newest deleted segment's last record.
    /// Never taken while holding `current_segment` (append paths don't use it).
    compaction_lock: Mutex<()>,
    /// I/O statistics counters.
    stats_bytes_written: AtomicU64,
    stats_bytes_read: AtomicU64,
    stats_writes: AtomicU64,
    stats_reads: AtomicU64,
    stats_fsyncs: AtomicU64,
    /// Test-only append hook (see [`AppendHook`]).
    #[cfg(feature = "test-hooks")]
    append_hook: parking_lot::Mutex<Option<AppendHook>>,
}

impl Wal {
    /// Opens or creates a WAL at the configured directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use rstmdb_wal::{Wal, WalConfig, WalEntry, FsyncPolicy, GUARD_SYNTAX_STRICT};
    ///
    /// let dir = tempfile::TempDir::new().unwrap();
    /// let wal = Wal::open(
    ///     WalConfig::new(dir.path()).with_fsync_policy(FsyncPolicy::Never)
    /// ).unwrap();
    ///
    /// // Append an entry
    /// let entry = WalEntry::PutMachine {
    ///     machine: "order".into(),
    ///     version: 1,
    ///     definition_hash: "abc".into(),
    ///     definition: serde_json::json!({}),
    ///     guard_syntax: GUARD_SYNTAX_STRICT,
    /// };
    /// let (sequence, offset) = wal.append(&entry).unwrap();
    /// assert_eq!(sequence, 1);
    ///
    /// // Read it back
    /// let entries = wal.read_from(offset, None).unwrap();
    /// assert_eq!(entries.len(), 1);
    /// ```
    pub fn open(config: WalConfig) -> Result<Self, WalError> {
        Self::open_with(config, false)
    }

    /// Opens an existing WAL only to read it, for example to read its head
    /// while a server is writing it. Nothing on disk is changed: no directory
    /// or segment is created, and a partial record at the end of the newest
    /// segment (possibly an append still in progress) is left alone. Every
    /// write is refused.
    pub fn open_read_only(config: WalConfig) -> Result<Self, WalError> {
        Self::open_with(config, true)
    }

    fn open_with(config: WalConfig, read_only: bool) -> Result<Self, WalError> {
        if !read_only {
            std::fs::create_dir_all(&config.dir)?;
        }

        let wal = Self {
            config: config.clone(),
            current_segment: Mutex::new(None),
            segments: RwLock::new(BTreeMap::new()),
            next_sequence: AtomicU64::new(1),
            writes_since_sync: AtomicU64::new(0),
            appended: AtomicU64::new(0),
            synced_through: AtomicU64::new(0),
            group_sync: Mutex::new(None),
            fsync_lock: Mutex::new(()),
            closed: AtomicBool::new(false),
            detached: std::sync::OnceLock::new(),
            compacted_through: Mutex::new(crate::marker::load(&config.dir)),
            compaction_lock: Mutex::new(()),
            stats_bytes_written: AtomicU64::new(0),
            stats_bytes_read: AtomicU64::new(0),
            stats_writes: AtomicU64::new(0),
            stats_reads: AtomicU64::new(0),
            stats_fsyncs: AtomicU64::new(0),
            #[cfg(feature = "test-hooks")]
            append_hook: parking_lot::Mutex::new(None),
        };

        if read_only {
            let _ = wal
                .detached
                .set(WalError::InvalidState("WAL opened read-only".to_string()));
        }

        // Recover existing segments
        wal.recover(!read_only)?;

        Ok(wal)
    }

    /// Recovers the WAL from existing segments. With `repair`, a torn record
    /// at the end of the newest segment is cut off and an empty WAL gets its
    /// first segment.
    fn recover(&self, repair: bool) -> Result<(), WalError> {
        let segment_ids = SegmentScanner::list_segments(&self.config.dir)?;

        if segment_ids.is_empty() && !repair {
            return Ok(());
        }
        if segment_ids.is_empty() {
            // No existing segments, create first one
            self.rotate_segment()?;
            return Ok(());
        }

        let mut max_sequence = 0u64;

        // Open all segments and find max sequence
        let newest = *segment_ids.last().unwrap();
        for &seg_id in &segment_ids {
            let mut segment = Segment::open(&self.config.dir, seg_id, self.config.segment_size)?;

            // Read all records to find max sequence
            let records = segment.read_all()?;
            for (_, record) in &records {
                max_sequence = max_sequence.max(record.header.sequence);
            }

            // A crash mid-append leaves part of a record at the end of the
            // newest segment (older ones were synced whole when sealed). Cut
            // it off before writing again: an append behind it would be
            // unreadable, as the next recovery stops at the torn record.
            if seg_id == newest && repair {
                let end = records
                    .last()
                    .map_or(0, |(offset, record)| offset + record.disk_size() as u64);
                if end < segment.size() && !is_torn_tail(&read_tail(segment.path(), end)?) {
                    // Reading stopped at zeroes with more data behind them:
                    // damage, not an interrupted append. Cutting here would
                    // delete whatever follows.
                    return Err(WalError::InvalidState(format!(
                        "WAL segment {} cannot be read past offset {} but holds {} more \
                         bytes that are not a partial record; refusing to open rather \
                         than discard them. Keep a copy of the WAL directory, then \
                         restore the data directory from a backup or a replica",
                        segment.path().display(),
                        end,
                        segment.size() - end
                    )));
                }
                if end < segment.size() {
                    tracing::warn!(
                        "WAL segment {} ends in a partial record (a write interrupted by a \
                         crash): truncating it from {} to {} bytes",
                        segment.path().display(),
                        segment.size(),
                        end
                    );
                    segment.truncate_at(end)?;
                }
            }

            self.segments
                .write()
                .insert(seg_id, Arc::new(Mutex::new(segment)));
        }

        // Set next sequence
        self.next_sequence.store(max_sequence + 1, Ordering::SeqCst);

        // Set current segment to latest
        let latest_id = *segment_ids.last().unwrap();
        let latest = self.segments.read().get(&latest_id).cloned();
        if let Some(seg) = latest {
            let segment = {
                let guard = seg.lock();
                Segment::open(&self.config.dir, guard.id(), self.config.segment_size)?
            };
            *self.current_segment.lock() = Some(segment);
        }

        tracing::info!(
            "WAL recovered: {} segments, next_sequence={}",
            segment_ids.len(),
            max_sequence + 1
        );

        Ok(())
    }

    /// Rotates to a new segment.
    fn rotate_segment(&self) -> Result<(), WalError> {
        let mut current = self.current_segment.lock();
        self.rotate_segment_locked(&mut current)
    }

    /// Rotates to a new segment with `self.current_segment` already held.
    fn rotate_segment_locked(&self, current: &mut Option<Segment>) -> Result<(), WalError> {
        // Seal the outgoing segment durably, under every policy: `sync()`
        // only reaches the current segment, so an unsynced tail left behind
        // here would never be synced, while a later `sync()` returned Ok.
        if let Some(old) = current.as_mut() {
            if old.sync_pending() {
                self.sync_segment(old)?;
            }
        }

        let next_id = self
            .segments
            .read()
            .keys()
            .next_back()
            .map(|&id| id + 1)
            .unwrap_or(1);

        let segment = Segment::create(&self.config.dir, next_id, self.config.segment_size)?;

        // Add to segments map
        self.segments.write().insert(
            next_id,
            Arc::new(Mutex::new(Segment::open(
                &self.config.dir,
                next_id,
                self.config.segment_size,
            )?)),
        );

        *current = Some(segment);

        tracing::debug!("Rotated to segment {}", next_id);
        Ok(())
    }

    /// Appends an entry to the WAL.
    /// Installs a test-only [`AppendHook`] invoked with each entry's assigned
    /// sequence, immediately after allocation and before the segment write.
    /// Available only under the `test-hooks` feature.
    #[cfg(feature = "test-hooks")]
    pub fn set_append_hook(&self, hook: AppendHook) {
        *self.append_hook.lock() = Some(hook);
    }

    /// Clears any installed test append hook.
    #[cfg(feature = "test-hooks")]
    pub fn clear_append_hook(&self) {
        *self.append_hook.lock() = None;
    }

    pub fn append(&self, entry: &WalEntry) -> Result<(u64, WalOffset), WalError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(WalError::Closed);
        }
        if let Some(err) = self.detached_error() {
            return Err(err);
        }

        let payload = serde_json::to_vec(entry)?;
        let record_size = RECORD_HEADER_SIZE + payload.len();

        // Test-only interleaving hook: fires after the sequence is allocated but
        // before the segment write, so a test can block this writer and let a
        // later-sequenced append win the segment-lock race — producing the
        // non-monotonic sequence/offset ordering that concurrent writes cause in
        // production. Compiled out entirely without the `test-hooks` feature.
        #[cfg(feature = "test-hooks")]
        let sequence_override = {
            let hook = self.append_hook.lock().clone();
            if let Some(hook) = hook {
                let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
                hook(seq);
                Some(seq)
            } else {
                None
            }
        };

        let mut current = self.current_segment.lock();

        // Fail closed: never acknowledge a write into a segment that is no
        // longer the file at its path (it would be lost on restart). Checked
        // under the segment lock, right before rotation or write: one stat per append.
        if let Some(segment) = current.as_ref() {
            self.verify_segment(segment)?;
        }

        // Check if we need to rotate while holding `current` so directory
        // replacement cannot race between verification and segment creation.
        if current.is_none() || !current.as_ref().unwrap().can_fit(record_size) {
            self.rotate_segment_locked(&mut current)?;
        }

        #[cfg(feature = "test-hooks")]
        let sequence =
            sequence_override.unwrap_or_else(|| self.next_sequence.fetch_add(1, Ordering::SeqCst));
        #[cfg(not(feature = "test-hooks"))]
        let sequence = self.next_sequence.fetch_add(1, Ordering::SeqCst);

        let record = WalRecord::new(entry.entry_type(), sequence, Bytes::from(payload));

        let segment = current.as_mut().unwrap();
        let segment_id = segment.id();
        let offset = match segment.append(&record) {
            Ok(offset) => offset,
            Err(e @ WalError::WriteFailed { .. }) => return Err(self.latch(e)),
            Err(e) => {
                // Nothing of the record is left on disk: hand its sequence
                // back (unless a later one was already taken), so the WAL
                // has no gap that would make a replica look too far behind.
                let _ = self.next_sequence.compare_exchange(
                    sequence + 1,
                    sequence,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                );
                return Err(e);
            }
        };

        let mine = self.appended.fetch_add(1, Ordering::SeqCst) + 1;

        // Update I/O statistics
        self.stats_bytes_written
            .fetch_add(record_size as u64, Ordering::Relaxed);
        self.stats_writes.fetch_add(1, Ordering::Relaxed);

        // Handle fsync policy
        let writes = self.writes_since_sync.fetch_add(1, Ordering::Relaxed) + 1;
        match self.config.fsync_policy {
            FsyncPolicy::EveryWrite => {
                // Wait for the fsync outside the segment lock, so writers
                // that append meanwhile share the next one.
                drop(current);
                self.wait_durable(mine)?;
            }
            FsyncPolicy::EveryN(n) if writes >= n as u64 => {
                self.sync_segment(segment)?;
                self.writes_since_sync.store(0, Ordering::Relaxed);
            }
            _ => {}
        }

        Ok((sequence, WalOffset::new(segment_id, offset)))
    }

    /// Returns the sticky error once the WAL has been detached.
    fn detached_error(&self) -> Option<WalError> {
        self.detached.get().map(|e| match e {
            WalError::InvalidState(reason) => WalError::InvalidState(reason.clone()),
            WalError::SegmentDetached { path, reason } => WalError::SegmentDetached {
                path: path.clone(),
                reason: reason.clone(),
            },
            WalError::WriteFailed { path, reason } => WalError::WriteFailed {
                path: path.clone(),
                reason: reason.clone(),
            },
            other => WalError::InvalidState(other.to_string()),
        })
    }

    /// Latches `err` (a fail-closed error) as the WAL's sticky state, unless
    /// one is already latched, and returns the sticky error.
    fn latch(&self, err: WalError) -> WalError {
        debug_assert!(err.is_fail_closed());
        let message = err.to_string();
        if self.detached.set(err).is_ok() {
            tracing::error!(
                "{}. The write that failed may or may not be present after a restart; \
                 writes acknowledged before it are durable.",
                message
            );
        }
        self.detached_error().expect("latched above")
    }

    /// Returns once the record counted as `mine` in `appended` is on disk
    /// (group commit, #59). The first writer to get here runs one fsync
    /// covering every record appended so far; writers that appended while
    /// it ran find themselves covered, or run the next one. A failed fsync
    /// latches the WAL, so every writer it should have covered gets the
    /// error too.
    fn wait_durable(&self, mine: u64) -> Result<(), WalError> {
        if self.synced_through.load(Ordering::Acquire) >= mine {
            return Ok(());
        }
        let mut handle = self.group_sync.lock();
        if self.synced_through.load(Ordering::Acquire) >= mine {
            return Ok(());
        }
        if let Some(err) = self.detached_error() {
            return Err(err);
        }
        // What this fsync covers: every record written so far. Records in
        // earlier segments were synced when the segment was sealed.
        let (target, id, path) = {
            let current = self.current_segment.lock();
            let target = self.appended.load(Ordering::SeqCst);
            let Some(segment) = current.as_ref() else {
                self.synced_through.fetch_max(target, Ordering::Release);
                return Ok(());
            };
            if handle.as_ref().map(|(id, _)| *id) != Some(segment.id()) {
                // The records are written but cannot be synced: they may
                // still reach disk (and replicas) though their writers get
                // an error, so fail closed like a failed fsync.
                let cloned = segment.sync_handle().map_err(|e| {
                    self.latch(WalError::WriteFailed {
                        path: segment.path().display().to_string(),
                        reason: format!("cannot open the segment for fsync: {e}"),
                    })
                })?;
                *handle = Some((segment.id(), cloned));
            }
            (target, segment.id(), segment.path().to_path_buf())
        };
        let (_, file) = handle.as_ref().expect("set above");
        {
            let _fsync = self.fsync_lock.lock();
            // Another fsync of this file may have failed meanwhile.
            if let Some(err) = self.detached_error() {
                return Err(err);
            }
            if let Err(e) = crate::segment::sync_file(file) {
                return Err(self.latch(WalError::WriteFailed {
                    path: path.display().to_string(),
                    reason: format!("fsync failed: {e}"),
                }));
            }
            self.stats_fsyncs.fetch_add(1, Ordering::Relaxed);
            self.synced_through.fetch_max(target, Ordering::Release);
        }
        // Nothing written since: let rotation and `sync()` skip an fsync.
        let mut current = self.current_segment.lock();
        if let Some(segment) = current.as_mut() {
            if segment.id() == id && self.appended.load(Ordering::SeqCst) == target {
                segment.mark_synced();
            }
        }
        Ok(())
    }

    /// Fsyncs `segment`. A failed fsync latches the WAL closed: the kernel
    /// may already have dropped the dirty pages, so a later fsync that
    /// succeeds would not make them durable.
    fn sync_segment(&self, segment: &mut Segment) -> Result<(), WalError> {
        let _fsync = self.fsync_lock.lock();
        // Checked under the fsync lock: a `sync()` that waited while another
        // fsync failed must not retry the fsync and report success.
        if let Some(err) = self.detached_error() {
            return Err(err);
        }
        if let Err(e) = segment.sync() {
            return Err(self.latch(WalError::WriteFailed {
                path: segment.path().display().to_string(),
                reason: format!("fsync failed: {e}"),
            }));
        }
        self.stats_fsyncs.fetch_add(1, Ordering::Relaxed);
        // Called under `current_segment` for the current segment or one
        // being sealed (earlier ones were sealed durably): every record
        // appended so far is on disk.
        self.synced_through
            .fetch_max(self.appended.load(Ordering::SeqCst), Ordering::Release);
        Ok(())
    }

    /// Verifies that `segment` is still the file at its path; on the first
    /// mismatch, records it (logging an error naming the path) so every later
    /// append is refused.
    fn verify_segment(&self, segment: &Segment) -> Result<(), WalError> {
        if let Some(err) = self.detached_error() {
            return Err(err);
        }
        if let Err(reason) = segment.verify_on_disk() {
            let path = segment.path().display().to_string();
            let latched = WalError::SegmentDetached {
                path: path.clone(),
                reason: reason.clone(),
            };
            if self.detached.set(latched).is_ok() {
                tracing::error!(
                    "WAL segment {} is no longer the file this server writes to ({}); \
                     refusing all writes until restart. Previously acknowledged writes \
                     remain in memory: if the file was unlinked they exist only in the open \
                     descriptor (on Linux, copy from /proc/<pid>/fd/<n> before stopping, or \
                     they are lost on restart); if replaced from a copy, keep the complete \
                     WAL directory before restarting.",
                    path,
                    reason
                );
            }
            return Err(self
                .detached_error()
                .unwrap_or(WalError::SegmentDetached { path, reason }));
        }
        Ok(())
    }

    /// Returns `true` if the WAL has already latched into a fail-closed state
    /// (detached segment or failed write; see [`WalError::is_fail_closed`]).
    pub fn is_detached(&self) -> bool {
        self.detached.get().is_some()
    }

    /// Checks now whether the WAL can accept writes: `Err(SegmentDetached)`
    /// if the open segment was deleted or replaced on disk (checked with one
    /// stat, and sticky once found).
    pub fn check_writable(&self) -> Result<(), WalError> {
        if let Some(err) = self.detached_error() {
            return Err(err);
        }
        let current = self.current_segment.lock();
        match current.as_ref() {
            Some(segment) => self.verify_segment(segment),
            None => Ok(()),
        }
    }

    /// Forces a sync to disk. Earlier segments were synced when they were
    /// sealed at rotation, so on Ok every appended record is durable.
    pub fn sync(&self) -> Result<(), WalError> {
        if let Some(err) = self.detached_error() {
            return Err(err);
        }
        let mut current = self.current_segment.lock();
        if let Some(segment) = current.as_mut() {
            self.sync_segment(segment)?;
        }
        self.writes_since_sync.store(0, Ordering::Relaxed);
        Ok(())
    }

    /// Returns the current I/O statistics.
    pub fn stats(&self) -> WalStats {
        WalStats {
            bytes_written: self.stats_bytes_written.load(Ordering::Relaxed),
            bytes_read: self.stats_bytes_read.load(Ordering::Relaxed),
            writes: self.stats_writes.load(Ordering::Relaxed),
            reads: self.stats_reads.load(Ordering::Relaxed),
            fsyncs: self.stats_fsyncs.load(Ordering::Relaxed),
        }
    }

    /// Returns the fsync policy this WAL was opened with.
    pub fn fsync_policy(&self) -> FsyncPolicy {
        self.config.fsync_policy
    }

    /// Returns the directory this WAL is stored in (`<data_dir>/wal`).
    pub fn dir(&self) -> &std::path::Path {
        &self.config.dir
    }

    /// Returns the next sequence number that will be assigned.
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence.load(Ordering::SeqCst)
    }

    /// Reads entries from the given offset.
    pub fn read_from(
        &self,
        from: WalOffset,
        limit: Option<usize>,
    ) -> Result<Vec<(u64, WalOffset, WalEntry)>, WalError> {
        self.read_records_with(from, limit, |seq, offset, payload| {
            Ok((seq, offset, serde_json::from_slice(&payload)?))
        })
    }

    /// Like [`Self::read_from`] but returns each record's raw payload (the
    /// exact JSON bytes `append` wrote) instead of decoding it.
    pub fn read_payloads_from(
        &self,
        from: WalOffset,
        limit: Option<usize>,
    ) -> Result<Vec<(u64, WalOffset, Bytes)>, WalError> {
        self.read_records_with(from, limit, |seq, offset, payload| {
            Ok((seq, offset, payload))
        })
    }

    /// Walks records from `from` and maps each one as it is read, so a decoding
    /// caller never holds every raw payload in memory at once. I/O statistics
    /// are only updated when the whole read succeeds.
    fn read_records_with<T>(
        &self,
        from: WalOffset,
        limit: Option<usize>,
        mut map: impl FnMut(u64, WalOffset, Bytes) -> Result<T, WalError>,
    ) -> Result<Vec<T>, WalError> {
        let mut results = Vec::new();
        let limit = limit.unwrap_or(usize::MAX);
        if limit == 0 {
            return Ok(results);
        }
        let scanned = self.scan_records(from, Some(limit), |header, offset, payload| {
            results.push(map(header.sequence, offset, payload)?);
            Ok::<bool, WalError>(results.len() < limit)
        });
        scanned.map(|()| results)
    }

    /// Visits every record from `from` on, in WAL order, holding one segment
    /// in memory at a time: reading the whole log with [`Self::read_from`]
    /// needs memory for all of it at once. Stops at the first error `visit`
    /// returns and returns it.
    pub fn scan_from<E: From<WalError>>(
        &self,
        from: WalOffset,
        mut visit: impl FnMut(&WalRecordHeader, WalOffset, Bytes) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut failed = None;
        let scanned = self.scan_records(from, None, |header, offset, payload| {
            match visit(header, offset, payload) {
                Ok(()) => Ok(true),
                Err(e) => {
                    failed = Some(e);
                    Ok(false)
                }
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
        scanned.map_err(E::from)
    }

    /// Walks records from `from` while `visit` returns `Ok(true)`, reading up
    /// to `limit` records from each segment at a time (all of it for
    /// `None`). I/O statistics are updated when the walk succeeds.
    fn scan_records(
        &self,
        from: WalOffset,
        limit: Option<usize>,
        mut visit: impl FnMut(&WalRecordHeader, WalOffset, Bytes) -> Result<bool, WalError>,
    ) -> Result<(), WalError> {
        let segments = self.segments.read();
        let mut bytes_read = 0u64;

        'segments: for (&seg_id, segment) in segments.range(from.segment_id()..) {
            let records = {
                let mut seg = segment.lock();
                // Only the first segment can contain records before `from`.
                if seg_id == from.segment_id() {
                    seg.read_from(from.offset(), limit)?
                } else {
                    seg.read_from(0, limit)?
                }
            };

            for (offset, record) in records {
                let wal_offset = WalOffset::new(seg_id, offset);
                if wal_offset < from {
                    continue;
                }
                bytes_read += record.disk_size() as u64;
                if !visit(&record.header, wal_offset, record.payload)? {
                    break 'segments;
                }
            }
        }

        // Update I/O statistics
        self.stats_bytes_read
            .fetch_add(bytes_read, Ordering::Relaxed);
        self.stats_reads.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Closes the WAL.
    pub fn close(&self) -> Result<(), WalError> {
        self.closed.store(true, Ordering::Release);
        self.sync()?;
        Ok(())
    }

    /// Returns the earliest available offset.
    pub fn earliest_offset(&self) -> Option<WalOffset> {
        let segments = self.segments.read();
        segments.keys().next().map(|&id| WalOffset::new(id, 0))
    }

    /// Start offset of the last record in the newest segment ever deleted by
    /// [`compact_before`](Self::compact_before) (persisted across reopen).
    pub fn compacted_through(&self) -> Option<u64> {
        *self.compacted_through.lock()
    }

    /// Returns the sequence number of the first record in the earliest
    /// segment, or `None` if the WAL holds no records.
    pub fn earliest_sequence(&self) -> Result<Option<u64>, WalError> {
        let Some(earliest) = self.earliest_offset() else {
            return Ok(None);
        };
        Ok(self
            .read_from(earliest, Some(1))?
            .first()
            .map(|(seq, _, _)| *seq))
    }

    /// Verifies that replication can start from the given position without
    /// needing WAL history that compaction already deleted.
    ///
    /// With `from_offset > 0` the offset's segment must still exist. With
    /// `from_offset == 0` the replica resumes after `last_sequence`, so the
    /// earliest retained record must be at most `last_sequence + 1`.
    pub fn check_replication_start(
        &self,
        from_offset: u64,
        last_sequence: u64,
    ) -> Result<(), WalError> {
        if from_offset > 0 {
            if let Some(earliest) = self.earliest_offset() {
                if WalOffset::from_u64(from_offset).segment_id() < earliest.segment_id()
                    && Some(from_offset) != self.compacted_through()
                {
                    return Err(WalError::OffsetTooOld {
                        requested: from_offset,
                        earliest: earliest.as_u64(),
                    });
                }
            }
            return Ok(());
        }
        if let Some(earliest) = self.earliest_sequence()? {
            let requested = last_sequence.saturating_add(1);
            if earliest > requested {
                return Err(WalError::SequenceTooOld {
                    requested,
                    earliest,
                });
            }
        }
        Ok(())
    }

    /// Returns the latest offset.
    pub fn latest_offset(&self) -> Option<WalOffset> {
        let current = self.current_segment.lock();
        current
            .as_ref()
            .map(|seg| WalOffset::new(seg.id(), seg.size()))
    }

    /// Returns the list of segment IDs.
    pub fn segment_ids(&self) -> Vec<SegmentId> {
        self.segments.read().keys().copied().collect()
    }

    /// Compacts the WAL by deleting segments older than the given offset.
    ///
    /// This should only be called after ensuring all instances have snapshots
    /// at or after the given offset.
    ///
    /// Returns the number of segments deleted.
    pub fn compact_before(&self, before_offset: WalOffset) -> Result<usize, WalError> {
        // Fail closed before touching any on-disk segment files: once the WAL is
        // detached, in-memory segment paths can point to restored backup files.
        self.check_writable()?;

        // Held for the whole call (see `compaction_lock`).
        let _compaction = self.compaction_lock.lock();

        let target_segment_id = before_offset.segment_id();

        // Find segments to delete (all segments before the target)
        let segments_to_delete: Vec<SegmentId> = {
            let segments = self.segments.read();
            segments
                .keys()
                .filter(|&&id| id < target_segment_id)
                .copied()
                .collect()
        };

        if segments_to_delete.is_empty() {
            return Ok(0);
        }

        // Persist the marker (last record of the highest deleted segment that
        // has records) before removing any segment file. If a candidate segment
        // cannot be read, the marker is cleared instead: falling back to an
        // older record would let a cursor there skip deleted entries, while a
        // cleared marker only causes a spurious OFFSET_TOO_OLD at the boundary.
        let marker: Result<Option<u64>, ()> = {
            // Clone the handles and release the map lock before reading: a
            // segment can be up to its full size, and holding `segments`
            // meanwhile would block rotation (and so appends).
            let candidates: Vec<(SegmentId, Arc<Mutex<Segment>>)> = {
                let segments = self.segments.read();
                segments_to_delete
                    .iter()
                    .rev()
                    .filter_map(|id| segments.get(id).map(|seg| (*id, seg.clone())))
                    .collect()
            };
            let mut found = Ok(None);
            for (seg_id, seg) in &candidates {
                let records = seg.lock().read_all();
                match records {
                    Ok(records) => {
                        if let Some((off, _)) = records.last() {
                            found = Ok(Some(WalOffset::new(*seg_id, *off).as_u64()));
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "cannot read WAL segment {} while computing compaction marker: {}; clearing marker",
                            seg_id,
                            e
                        );
                        found = Err(());
                        break;
                    }
                }
            }
            found
        };
        match marker {
            Ok(Some(value)) => {
                let mut current = self.compacted_through.lock();
                if current.is_none_or(|c| c < value) {
                    crate::marker::store(&self.config.dir, value)?;
                    *current = Some(value);
                }
            }
            Ok(None) => {}
            Err(()) => {
                let mut current = self.compacted_through.lock();
                crate::marker::clear(&self.config.dir)?;
                *current = None;
            }
        }

        let mut deleted = 0;

        for seg_id in &segments_to_delete {
            // Remove from segments map
            let segment = self.segments.write().remove(seg_id);

            if let Some(seg) = segment {
                // Get path and drop the lock
                let path = {
                    let guard = seg.lock();
                    guard.path().to_path_buf()
                };

                // Delete the file
                if path.exists() {
                    crate::failpoint::check(crate::failpoint::COMPACT_UNLINK)?;
                    std::fs::remove_file(&path)?;
                    tracing::info!("Compacted WAL segment {}", seg_id);
                    deleted += 1;
                }
            }
        }

        Ok(deleted)
    }

    /// Returns the total size of all segments in bytes.
    pub fn total_size(&self) -> u64 {
        let current_info = {
            let current = self.current_segment.lock();
            current.as_ref().map(|seg| (seg.id(), seg.size()))
        };
        let segments = self.segments.read();
        let mut total: u64 = segments.values().map(|s| s.lock().size()).sum();

        // Also include current segment if it's not in the map
        if let Some((current_id, current_size)) = current_info {
            if !segments.contains_key(&current_id) {
                total += current_size;
            }
        }

        total
    }
}

/// WAL writer handle for appending entries.
pub struct WalWriter {
    wal: Arc<Wal>,
}

impl WalWriter {
    pub fn new(wal: Arc<Wal>) -> Self {
        Self { wal }
    }

    pub fn append(&self, entry: &WalEntry) -> Result<(u64, WalOffset), WalError> {
        self.wal.append(entry)
    }

    pub fn sync(&self) -> Result<(), WalError> {
        self.wal.sync()
    }
}

/// WAL reader handle for reading entries.
pub struct WalReader {
    wal: Arc<Wal>,
}

impl WalReader {
    pub fn new(wal: Arc<Wal>) -> Self {
        Self { wal }
    }

    pub fn read_from(
        &self,
        from: WalOffset,
        limit: Option<usize>,
    ) -> Result<Vec<(u64, WalOffset, WalEntry)>, WalError> {
        self.wal.read_from(from, limit)
    }

    pub fn earliest_offset(&self) -> Option<WalOffset> {
        self.wal.earliest_offset()
    }

    pub fn latest_offset(&self) -> Option<WalOffset> {
        self.wal.latest_offset()
    }
}

/// The bytes of the file at `path` from `from` to its end.
fn read_tail(path: &std::path::Path, from: u64) -> Result<Vec<u8>, WalError> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    file.seek(SeekFrom::Start(from))?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    Ok(tail)
}

/// Whether `tail`, the bytes after the last complete record of a segment,
/// is what an interrupted append leaves: less than a header, a header whose
/// record runs past the end of the file, or zeroes (the file grew but the
/// data never reached the disk).
fn is_torn_tail(tail: &[u8]) -> bool {
    if tail.len() < RECORD_HEADER_SIZE || tail.iter().all(|&b| b == 0) {
        return true;
    }
    if tail[0..4] != crate::entry::WAL_MAGIC {
        return false;
    }
    let payload_len = u32::from_be_bytes([tail[8], tail[9], tail[10], tail[11]]) as usize;
    RECORD_HEADER_SIZE + payload_len > tail.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::segment::segment_filename;
    use std::path::Path;
    use tempfile::TempDir;

    fn test_config(dir: &Path) -> WalConfig {
        WalConfig::new(dir)
            .with_segment_size(4096) // Small segments for testing
            .with_fsync_policy(FsyncPolicy::EveryWrite)
    }

    /// Found by the `appended_entries_read_back_after_reopen` property:
    /// without serde_json's `float_roundtrip` feature this value came back one
    /// ulp off, so an instance's context changed across a restart and on
    /// replicas.
    #[test]
    fn float_survives_wal_round_trip() {
        let x = 7.843_103_089_370_953e-178_f64;
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let entry = WalEntry::CreateInstance {
            instance_id: "i".into(),
            machine: "m".into(),
            version: 1,
            initial_state: "a".into(),
            initial_ctx: serde_json::json!({ "x": x }),
            idempotency_key: None,
        };
        wal.append(&entry).unwrap();
        let read = wal.read_from(WalOffset::new(0, 0), None).unwrap();
        let WalEntry::CreateInstance { initial_ctx, .. } = &read[0].2 else {
            panic!("unexpected entry {:?}", read[0].2);
        };
        assert_eq!(initial_ctx["x"].as_f64(), Some(x));
    }

    /// `scan_from` visits the same records as `read_from`, in order, across
    /// segments, and stops at the first error the visitor returns.
    #[test]
    fn scan_from_visits_every_record_in_order() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        for i in 0..200 {
            wal.append(&WalEntry::DeleteInstance {
                instance_id: format!("i-{i}"),
                idempotency_key: None,
                deleted_at: Some(i),
            })
            .unwrap();
        }
        wal.append(&WalEntry::FlushAll { timestamp: 1 }).unwrap();
        assert!(wal.segment_ids().len() > 1, "test needs several segments");

        let mut seen = Vec::new();
        wal.scan_from(WalOffset::from_u64(0), |header, offset, payload| {
            seen.push((header.sequence, offset, header.entry_type, payload));
            Ok::<(), WalError>(())
        })
        .unwrap();
        let read = wal
            .read_payloads_from(WalOffset::from_u64(0), None)
            .unwrap();
        assert_eq!(seen.len(), read.len());
        for ((seq, off, _, payload), (rseq, roff, rpayload)) in seen.iter().zip(&read) {
            assert_eq!((seq, off, payload), (rseq, roff, rpayload));
        }
        assert_eq!(seen.last().unwrap().2, crate::WalEntryType::FlushAll);

        // From the middle, and stopping early.
        let mid = read[150].1;
        let mut n = 0;
        let stopped = wal.scan_from(mid, |_, _, _| {
            n += 1;
            if n == 10 {
                return Err(WalError::Closed);
            }
            Ok(())
        });
        assert!(stopped.is_err());
        assert_eq!(n, 10);
    }

    #[test]
    fn read_payloads_from_returns_appended_bytes() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let mut appended = Vec::new();
        for i in 0..3 {
            let entry = WalEntry::CreateInstance {
                instance_id: format!("i-{i}"),
                machine: "order".to_string(),
                version: 1,
                initial_state: "created".to_string(),
                initial_ctx: serde_json::json!({ "x": 7.296_267_179_458_751e-246_f64 }),
                idempotency_key: None,
            };
            let (seq, off) = wal.append(&entry).unwrap();
            appended.push((seq, off, serde_json::to_vec(&entry).unwrap()));
        }
        let raw = wal.read_payloads_from(appended[1].1, None).unwrap();
        assert_eq!(raw.len(), 2);
        for ((seq, off, payload), (eseq, eoff, ebytes)) in raw.iter().zip(&appended[1..]) {
            assert_eq!((seq, off), (eseq, eoff));
            assert_eq!(payload.as_ref(), ebytes.as_slice());
        }
        // read_from decodes the same records.
        assert_eq!(wal.read_from(appended[1].1, None).unwrap().len(), 2);
    }

    /// `read_from` keeps its pre-existing accounting: a record that fails to
    /// decode returns the error without counting the read in `stats()`.
    #[test]
    fn read_from_decode_error_does_not_bump_stats() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let (_, first) = wal.append(&small_entry(0)).unwrap();
        {
            let mut current = wal.current_segment.lock();
            let seg = current.as_mut().unwrap();
            seg.append(&WalRecord::new(
                crate::entry::WalEntryType::ApplyEvent,
                2,
                Bytes::from_static(b"not json"),
            ))
            .unwrap();
            seg.sync().unwrap();
        }
        let before = wal.stats();
        assert!(matches!(wal.read_from(first, None), Err(WalError::Json(_))));
        let after = wal.stats();
        assert_eq!(after.reads, before.reads);
        assert_eq!(after.bytes_read, before.bytes_read);

        // The raw-payload reader does not decode, so it succeeds and counts.
        let raw = wal.read_payloads_from(first, None).unwrap();
        assert_eq!(raw.len(), 2);
        assert_eq!(raw[1].2.as_ref(), b"not json");
        assert_eq!(wal.stats().reads, before.reads + 1);
    }

    #[test]
    fn test_wal_append_and_read() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();

        let entry = WalEntry::CreateInstance {
            instance_id: "i-1".to_string(),
            machine: "order".to_string(),
            version: 1,
            initial_state: "created".to_string(),
            initial_ctx: serde_json::json!({}),
            idempotency_key: None,
        };

        let (seq, _offset) = wal.append(&entry).unwrap();
        assert_eq!(seq, 1);

        let entries = wal.read_from(WalOffset::new(1, 0), None).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, 1);
    }

    #[test]
    fn test_wal_recovery() {
        let dir = TempDir::new().unwrap();

        // Write some entries
        {
            let wal = Wal::open(test_config(dir.path())).unwrap();
            for i in 0..10 {
                let entry = WalEntry::ApplyEvent {
                    instance_id: "i-1".to_string(),
                    event: format!("E{}", i),
                    from_state: "s1".to_string(),
                    to_state: "s2".to_string(),
                    payload: serde_json::json!({}),
                    ctx: serde_json::json!({}),
                    event_id: None,
                    idempotency_key: None,
                };
                wal.append(&entry).unwrap();
            }
            wal.close().unwrap();
        }

        // Reopen and verify
        {
            let wal = Wal::open(test_config(dir.path())).unwrap();
            assert_eq!(wal.next_sequence(), 11);

            let entries = wal.read_from(WalOffset::new(1, 0), None).unwrap();
            assert_eq!(entries.len(), 10);
        }
    }

    #[test]
    fn test_wal_read_from_matches_full_scan_across_segments() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        for i in 0..60 {
            let entry = WalEntry::ApplyEvent {
                instance_id: "i-1".to_string(),
                event: format!("E{}", i),
                from_state: "s1".to_string(),
                to_state: "s2".to_string(),
                payload: serde_json::json!({"pad": "p".repeat(100)}),
                ctx: serde_json::json!({}),
                event_id: None,
                idempotency_key: None,
            };
            wal.append(&entry).unwrap();
        }

        let all: Vec<WalOffset> = wal
            .read_from(WalOffset::new(0, 0), None)
            .unwrap()
            .into_iter()
            .map(|(_, o, _)| o)
            .collect();
        let first_seg = all[0].segment_id();
        let seg1: Vec<WalOffset> = all
            .iter()
            .copied()
            .filter(|o| o.segment_id() == first_seg)
            .collect();
        assert!(seg1.len() < all.len(), "test needs multiple segments");
        let last1 = *seg1.last().unwrap();

        let cases = [
            (WalOffset::new(first_seg, seg1[3].offset() + 1), None), // mid-record
            (seg1[3], None),                                         // exact boundary
            (WalOffset::new(first_seg, last1.offset() + 1), None),   // end of segment 1
            (seg1[seg1.len() - 2], Some(5)),                         // limit spans segments
        ];
        for (from, limit) in cases {
            let expected: Vec<WalOffset> = all
                .iter()
                .copied()
                .filter(|&o| o >= from)
                .take(limit.unwrap_or(usize::MAX))
                .collect();
            let got: Vec<WalOffset> = wal
                .read_from(from, limit)
                .unwrap()
                .into_iter()
                .map(|(_, o, _)| o)
                .collect();
            assert_eq!(got, expected, "read_from({:?}, {:?})", from, limit);
        }
    }

    #[test]
    fn test_wal_segment_rotation() {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(512) // Very small to force rotation
            .with_fsync_policy(FsyncPolicy::EveryWrite);

        let wal = Wal::open(config).unwrap();

        // Write enough data to force segment rotation
        for i in 0..20 {
            let entry = WalEntry::ApplyEvent {
                instance_id: "i-1".to_string(),
                event: format!("EVENT_{}", i),
                from_state: "s1".to_string(),
                to_state: "s2".to_string(),
                payload: serde_json::json!({"data": "some payload data here"}),
                ctx: serde_json::json!({}),
                event_id: None,
                idempotency_key: None,
            };
            wal.append(&entry).unwrap();
        }

        // Verify multiple segments exist
        let segments = SegmentScanner::list_segments(dir.path()).unwrap();
        assert!(
            segments.len() > 1,
            "Expected multiple segments, got {}",
            segments.len()
        );

        // Verify all entries can still be read
        let entries = wal.read_from(WalOffset::new(1, 0), None).unwrap();
        assert_eq!(entries.len(), 20);
    }

    /// `sync()` only reaches the current segment, so a segment must be
    /// synced when it is sealed at rotation: otherwise `sync()` returns Ok
    /// while earlier segments' tails are still only in the page cache.
    /// Under `every_write`, writers that append while another one's fsync
    /// is running are covered by the next fsync together (#59): fewer
    /// fsyncs than writes, and every acknowledged write is read back.
    #[test]
    fn concurrent_every_write_appends_share_fsyncs() {
        const THREADS: usize = 8;
        const PER_THREAD: usize = 100;
        let dir = TempDir::new().unwrap();
        let wal = Arc::new(
            Wal::open(
                WalConfig::new(dir.path())
                    .with_segment_size(64 * 1024 * 1024)
                    .with_fsync_policy(FsyncPolicy::EveryWrite),
            )
            .unwrap(),
        );
        let start = Arc::new(std::sync::Barrier::new(THREADS));
        let handles: Vec<_> = (0..THREADS)
            .map(|t| {
                let wal = wal.clone();
                let start = start.clone();
                std::thread::spawn(move || {
                    start.wait();
                    for i in 0..PER_THREAD {
                        wal.append(&WalEntry::Checkpoint {
                            timestamp: (t * PER_THREAD + i) as i64,
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let writes = (THREADS * PER_THREAD) as u64;
        let stats = wal.stats();
        assert_eq!(stats.writes, writes);
        assert!(
            stats.fsyncs < writes,
            "{} fsyncs for {writes} concurrent writes: none were shared",
            stats.fsyncs
        );
        let mut seen: Vec<i64> = wal
            .read_from(WalOffset::from_u64(0), None)
            .unwrap()
            .into_iter()
            .map(|(_, _, e)| match e {
                WalEntry::Checkpoint { timestamp } => timestamp,
                other => panic!("unexpected entry {other:?}"),
            })
            .collect();
        seen.sort_unstable();
        assert_eq!(seen, (0..writes as i64).collect::<Vec<_>>());
    }

    #[test]
    fn sync_after_rotation_leaves_no_segment_unsynced() {
        for policy in [FsyncPolicy::Never, FsyncPolicy::EveryN(1000)] {
            let dir = TempDir::new().unwrap();
            let wal = Wal::open(
                WalConfig::new(dir.path())
                    .with_segment_size(256)
                    .with_fsync_policy(policy),
            )
            .unwrap();
            let mut segments = Vec::new();
            let mut i = 0;
            while wal.segment_ids().len() < 3 {
                let (_, off) = wal.append(&small_entry(i)).unwrap();
                segments.push(off.segment_id());
                i += 1;
            }
            segments.dedup();
            wal.sync().unwrap();
            assert!(
                wal.stats().fsyncs >= segments.len() as u64,
                "{policy:?}: {} fsyncs for {} segments holding records",
                wal.stats().fsyncs,
                segments.len()
            );
        }
    }

    /// Rotation adds no fsync when every write is already synced.
    #[test]
    fn rotation_does_not_resync_synced_segments() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(
            WalConfig::new(dir.path())
                .with_segment_size(256)
                .with_fsync_policy(FsyncPolicy::EveryWrite),
        )
        .unwrap();
        let mut writes = 0;
        while wal.segment_ids().len() < 3 {
            wal.append(&small_entry(writes)).unwrap();
            writes += 1;
        }
        assert_eq!(wal.stats().fsyncs, writes as u64);
    }

    fn small_entry(i: usize) -> WalEntry {
        WalEntry::ApplyEvent {
            instance_id: "i-1".to_string(),
            event: format!("E{}", i),
            from_state: "s1".to_string(),
            to_state: "s2".to_string(),
            payload: serde_json::json!({"data": "test payload"}),
            ctx: serde_json::json!({}),
            event_id: None,
            idempotency_key: None,
        }
    }

    fn small_segment_config(dir: &Path) -> WalConfig {
        WalConfig::new(dir)
            .with_segment_size(256)
            .with_fsync_policy(FsyncPolicy::EveryWrite)
    }

    /// Appends until at least 3 segments exist, then compacts everything
    /// before the latest offset. Returns the offset of the first append.
    fn compacted_wal(wal: &Wal) -> u64 {
        let mut first = None;
        let mut i = 0;
        while wal.segment_ids().len() < 3 {
            let (_, off) = wal.append(&small_entry(i)).unwrap();
            first.get_or_insert(off.as_u64());
            i += 1;
        }
        let latest = wal.latest_offset().unwrap();
        assert!(wal.compact_before(latest).unwrap() >= 1);
        first.unwrap()
    }

    #[test]
    fn earliest_sequence_empty_wal_is_none() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(small_segment_config(dir.path())).unwrap();
        assert_eq!(wal.earliest_sequence().unwrap(), None);
    }

    #[test]
    fn check_replication_start_ok_before_compaction() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(small_segment_config(dir.path())).unwrap();
        let mut first = None;
        for i in 0..200 {
            let (_, off) = wal.append(&small_entry(i)).unwrap();
            first.get_or_insert(off.as_u64());
        }
        assert!(wal.check_replication_start(0, 0).is_ok());
        assert!(wal.check_replication_start(first.unwrap(), 0).is_ok());
    }

    #[test]
    fn check_replication_start_rejects_compacted_offset() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(small_segment_config(dir.path())).unwrap();
        let first = compacted_wal(&wal);

        match wal.check_replication_start(first, 0) {
            Err(WalError::OffsetTooOld { requested, .. }) => assert_eq!(requested, first),
            other => panic!("expected OffsetTooOld, got {:?}", other),
        }

        let earliest = wal.earliest_offset().unwrap();
        assert!(wal
            .check_replication_start(earliest.as_u64() + 1, 0)
            .is_ok());
    }

    #[test]
    fn check_replication_start_rejects_compacted_sequence() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(small_segment_config(dir.path())).unwrap();
        compacted_wal(&wal);

        let earliest = wal.earliest_sequence().unwrap().unwrap();
        assert!(earliest > 1);
        match wal.check_replication_start(0, 0) {
            Err(WalError::SequenceTooOld {
                requested,
                earliest: e,
            }) => {
                assert_eq!(requested, 1);
                assert_eq!(e, earliest);
            }
            other => panic!("expected SequenceTooOld, got {:?}", other),
        }
        assert!(wal.check_replication_start(0, earliest - 1).is_ok());
    }

    fn append_until_segments(wal: &Wal, n: usize) {
        let mut i = 0;
        while wal.segment_ids().len() < n {
            wal.append(&small_entry(i)).unwrap();
            i += 1;
        }
    }

    #[test]
    fn unreadable_segment_clears_marker_and_compaction_proceeds() {
        let dir = TempDir::new().unwrap();
        let (last, seg_path) = {
            let wal = Wal::open(tracking_config(dir.path())).unwrap();
            let (last, _) = compact_tracking_last(&wal);
            assert_eq!(wal.compacted_through(), Some(last));
            // Add another segment, then damage the newest sealed one (the
            // highest segment compaction will delete).
            append_until_segments(&wal, 3);
            let ids = wal.segment_ids();
            let sealed = ids[ids.len() - 2];
            let seg2 = dir.path().join(crate::segment::segment_filename(sealed));
            let mut bytes = std::fs::read(&seg2).unwrap();
            for b in bytes.iter_mut().take(40) {
                *b ^= 0xFF;
            }
            std::fs::write(&seg2, &bytes).unwrap();
            let latest = wal.latest_offset().unwrap();
            assert!(wal.compact_before(latest).is_ok());
            assert_eq!(wal.compacted_through(), None);
            assert_eq!(wal.segment_ids(), vec![*ids.last().unwrap()]);
            assert!(wal.check_replication_start(last, 0).is_err());
            (last, seg2)
        };
        assert!(!seg_path.exists());
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        assert_eq!(wal.compacted_through(), None);
        match wal.check_replication_start(last, 0) {
            Err(WalError::OffsetTooOld { .. }) => {}
            other => panic!("expected OffsetTooOld, got {:?}", other),
        }
    }

    #[test]
    fn concurrent_compactions_never_leave_marker_below_deleted() {
        for _ in 0..10 {
            let dir = TempDir::new().unwrap();
            let wal = Arc::new(Wal::open(tracking_config(dir.path())).unwrap());
            append_until_segments(&wal, 6);
            let ids = wal.segment_ids();
            // Make the highest sealed segment unreadable: compacting past it
            // must clear the marker, whatever a concurrent lower compaction does.
            let high = ids[ids.len() - 2];
            let path = dir.path().join(crate::segment::segment_filename(high));
            let mut bytes = std::fs::read(&path).unwrap();
            for b in bytes.iter_mut().take(40) {
                *b ^= 0xFF;
            }
            std::fs::write(&path, &bytes).unwrap();

            let latest = wal.latest_offset().unwrap();
            let low = WalOffset::new(ids[3], 0);
            let a = {
                let wal = wal.clone();
                std::thread::spawn(move || wal.compact_before(latest).unwrap())
            };
            let b = {
                let wal = wal.clone();
                std::thread::spawn(move || wal.compact_before(low).unwrap())
            };
            a.join().unwrap();
            b.join().unwrap();
            assert_eq!(wal.segment_ids(), vec![*ids.last().unwrap()]);
            assert_eq!(wal.compacted_through(), None);
        }
    }

    #[test]
    fn marker_never_moves_backwards() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        compact_tracking_last(&wal);
        let m = wal.compacted_through().unwrap();
        // Compacting again to an earlier offset must not lower it.
        assert_eq!(wal.compact_before(WalOffset::new(1, 0)).unwrap(), 0);
        assert_eq!(wal.compacted_through(), Some(m));
    }

    #[test]
    fn marker_comes_from_highest_deleted_segment() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        append_until_segments(&wal, 3);
        let ids = wal.segment_ids();
        let recs = wal.read_from(WalOffset::new(ids[1], 0), None).unwrap();
        let in_seg2: Vec<_> = recs
            .iter()
            .filter(|(_, o, _)| o.segment_id() == ids[1])
            .collect();
        let expected = in_seg2.last().unwrap().1.as_u64();
        let latest = wal.latest_offset().unwrap();
        assert_eq!(wal.compact_before(latest).unwrap(), 2);
        assert_eq!(wal.compacted_through(), Some(expected));
    }

    fn tracking_config(dir: &Path) -> WalConfig {
        WalConfig::new(dir)
            .with_segment_size(1024)
            .with_fsync_policy(FsyncPolicy::EveryWrite)
    }

    /// Appends until 2 segments exist, then compacts segment 1. Returns
    /// (offset of the last record in segment 1, offset of the record before it).
    fn compact_tracking_last(wal: &Wal) -> (u64, u64) {
        let mut prev = None;
        let mut last_in_first = None;
        let mut i = 0;
        while wal.segment_ids().len() < 2 {
            let (_, off) = wal.append(&small_entry(i)).unwrap();
            i += 1;
            if off.segment_id() == 1 {
                prev = last_in_first;
                last_in_first = Some(off.as_u64());
            }
        }
        let latest = wal.latest_offset().unwrap();
        assert_eq!(wal.compact_before(latest).unwrap(), 1);
        (last_in_first.unwrap(), prev.unwrap())
    }

    #[test]
    fn compacted_through_set_to_last_deleted_record() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        assert_eq!(wal.compacted_through(), None);
        let (last, _) = compact_tracking_last(&wal);
        assert_eq!(wal.compacted_through(), Some(last));
    }

    #[test]
    fn compacted_through_survives_reopen() {
        let dir = TempDir::new().unwrap();
        let last = {
            let wal = Wal::open(tracking_config(dir.path())).unwrap();
            compact_tracking_last(&wal).0
        };
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        assert_eq!(wal.compacted_through(), Some(last));
    }

    #[test]
    fn cursor_on_last_compacted_record_is_accepted() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        let (last, prev) = compact_tracking_last(&wal);
        assert!(wal.check_replication_start(last, 0).is_ok());
        match wal.check_replication_start(prev, 0) {
            Err(WalError::OffsetTooOld { requested, .. }) => assert_eq!(requested, prev),
            other => panic!("expected OffsetTooOld, got {:?}", other),
        }
    }

    #[test]
    fn corrupt_marker_is_ignored() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("compaction_marker.json"), b"{garb").unwrap();
        let wal = Wal::open(tracking_config(dir.path())).unwrap();
        assert_eq!(wal.compacted_through(), None);
    }

    #[test]
    fn test_wal_compaction() {
        let dir = TempDir::new().unwrap();
        let config = WalConfig::new(dir.path())
            .with_segment_size(256) // Very small to force multiple segments
            .with_fsync_policy(FsyncPolicy::EveryWrite);

        let wal = Wal::open(config).unwrap();

        // Write enough data to create multiple segments
        for i in 0..30 {
            let entry = WalEntry::ApplyEvent {
                instance_id: "i-1".to_string(),
                event: format!("E{}", i),
                from_state: "s1".to_string(),
                to_state: "s2".to_string(),
                payload: serde_json::json!({"data": "test payload"}),
                ctx: serde_json::json!({}),
                event_id: None,
                idempotency_key: None,
            };
            wal.append(&entry).unwrap();
        }

        let segment_ids = wal.segment_ids();
        assert!(segment_ids.len() > 2, "Expected multiple segments");

        // Compact segments before the third segment
        if segment_ids.len() >= 3 {
            let compact_before = WalOffset::new(segment_ids[2], 0);
            let deleted = wal.compact_before(compact_before).unwrap();
            assert!(deleted >= 2, "Expected to delete at least 2 segments");

            // Verify remaining segments
            let remaining = wal.segment_ids();
            assert!(remaining.len() < segment_ids.len());
        }
    }

    #[test]
    fn test_wal_segment_ids() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();

        let ids = wal.segment_ids();
        assert!(!ids.is_empty(), "Should have at least one segment");
    }

    fn tick(n: u64) -> WalEntry {
        WalEntry::ApplyEvent {
            instance_id: "i-1".to_string(),
            event: format!("E{}", n),
            from_state: "a".to_string(),
            to_state: "a".to_string(),
            payload: serde_json::json!({"n": n, "pad": "p".repeat(100)}),
            ctx: serde_json::json!({}),
            event_id: None,
            idempotency_key: None,
        }
    }

    fn assert_detached(result: Result<(u64, WalOffset), WalError>, path: &Path, reason: &str) {
        match result {
            Err(err @ WalError::SegmentDetached { .. }) => {
                let msg = err.to_string();
                assert!(msg.contains(&path.display().to_string()), "{}", msg);
                assert!(msg.contains(reason), "{}", msg);
                assert!(!err.is_retryable());
            }
            other => panic!("expected SegmentDetached, got {:?}", other),
        }
    }

    #[test]
    fn test_append_refused_after_segment_file_deleted() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        for n in 0..3 {
            wal.append(&tick(n)).unwrap();
        }
        let segment = dir.path().join(segment_filename(wal.segment_ids()[0]));
        std::fs::remove_file(&segment).unwrap();

        // INFO-style check sees it before any write...
        assert!(matches!(
            wal.check_writable(),
            Err(WalError::SegmentDetached { .. })
        ));
        // ...and every later append is refused without writing.
        let seq = wal.next_sequence();
        assert_detached(wal.append(&tick(3)), &segment, "deleted");
        assert_detached(wal.append(&tick(4)), &segment, "deleted");
        assert_eq!(
            wal.next_sequence(),
            seq,
            "a refused append takes no sequence"
        );
        assert_eq!(wal.stats().writes, 3);
    }

    #[test]
    fn test_append_refused_after_wal_directory_deleted() {
        let parent = TempDir::new().unwrap();
        let dir = parent.path().join("wal");
        let wal = Wal::open(test_config(&dir)).unwrap();
        wal.append(&tick(0)).unwrap();
        let segment = dir.join(segment_filename(wal.segment_ids()[0]));
        std::fs::remove_dir_all(&dir).unwrap();

        assert_detached(wal.append(&tick(1)), &segment, "deleted");
    }

    #[test]
    fn test_append_refused_after_segment_file_replaced() {
        // A byte copy put in place of the open file (a different inode), as
        // when a data directory is restored while the server runs.
        let dir = TempDir::new().unwrap();
        {
            let wal = Wal::open(test_config(dir.path())).unwrap();
            for n in 0..3 {
                wal.append(&tick(n)).unwrap();
            }
            let segment = dir.path().join(segment_filename(wal.segment_ids()[0]));
            let copy = dir.path().join("copy.tmp");
            std::fs::copy(&segment, &copy).unwrap();
            std::fs::rename(&copy, &segment).unwrap();

            let first = wal.append(&tick(3));
            #[cfg(unix)]
            assert_detached(first, &segment, "replaced");
            #[cfg(not(unix))]
            let _ = first;
        }

        // Nothing acknowledged is lost: the copy holds every acknowledged entry.
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let entries = wal.read_from(WalOffset::from_u64(0), None).unwrap();
        assert_eq!(entries.len(), 3);
        // The reopened WAL accepts writes again.
        wal.append(&tick(4)).unwrap();
    }

    #[test]
    fn test_rotation_and_compaction_do_not_detach() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let mut last = WalOffset::from_u64(0);
        for n in 0..200 {
            let (_, offset) = wal.append(&tick(n)).unwrap();
            last = offset;
        }
        assert!(wal.segment_ids().len() >= 4, "expected several rotations");
        wal.check_writable().unwrap();

        // Compaction deletes every segment before the current one.
        let deleted = wal.compact_before(last).unwrap();
        assert!(deleted >= 3);
        wal.check_writable().unwrap();
        for n in 200..260 {
            wal.append(&tick(n)).unwrap();
        }
        wal.check_writable().unwrap();
    }

    #[test]
    fn test_first_refused_append_takes_no_sequence() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        wal.append(&tick(0)).unwrap();
        let segment = dir.path().join(segment_filename(wal.segment_ids()[0]));
        std::fs::remove_file(&segment).unwrap();

        let seq_before = wal.next_sequence();
        // Calling `append` directly without checking `check_writable` first must
        // refuse without allocating a sequence number.
        assert_detached(wal.append(&tick(1)), &segment, "deleted");
        assert_eq!(wal.next_sequence(), seq_before);
        assert_eq!(wal.stats().writes, 1);
    }

    #[test]
    fn test_compact_before_refuses_when_detached_and_preserves_restored_files() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();
        let mut last = WalOffset::from_u64(0);
        for n in 0..200 {
            let (_, offset) = wal.append(&tick(n)).unwrap();
            last = offset;
        }
        let ids = wal.segment_ids();
        assert!(ids.len() >= 3, "expected >=3 segments, got {:?}", ids);

        // Simulate replacing the WAL directory with a copy (Unix) or removing
        // the current segment so compaction would otherwise unlink on-disk state.
        #[cfg(unix)]
        {
            let copy = dir.path().join("wal-copy");
            std::fs::create_dir(&copy).unwrap();
            for &id in &ids {
                let src = dir.path().join(segment_filename(id));
                let dst = copy.join(segment_filename(id));
                std::fs::copy(&src, &dst).unwrap();
                std::fs::remove_file(&src).unwrap();
                std::fs::rename(&dst, &src).unwrap();
            }
            std::fs::remove_dir(&copy).unwrap();
        }
        #[cfg(not(unix))]
        {
            let current = dir.path().join(segment_filename(*ids.last().unwrap()));
            std::fs::remove_file(&current).unwrap();
        }

        assert!(matches!(
            wal.compact_before(last),
            Err(WalError::SegmentDetached { .. })
        ));
        assert!(wal.is_detached());
        // None of the older restored segments were deleted by compaction.
        for &id in &ids[..ids.len() - 1] {
            assert!(
                dir.path().join(segment_filename(id)).exists(),
                "segment {} should still exist after refused compaction",
                id
            );
        }
    }

    #[test]
    fn test_compact_empty_wal() {
        let dir = TempDir::new().unwrap();
        let wal = Wal::open(test_config(dir.path())).unwrap();

        // Compacting with offset 0 should not delete the only segment
        let deleted = wal.compact_before(WalOffset::new(0, 0)).unwrap();
        assert_eq!(deleted, 0);
    }

    #[test]
    fn dir_returns_configured_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let wal = Wal::open(test_config(tmp.path())).unwrap();
        assert_eq!(wal.dir(), tmp.path());
    }
}
