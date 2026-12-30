//! VFS fault injection for real SQLite connections opened by Fiber DST.

#[cfg(test)]
mod fault_physics_tests;
#[cfg(test)]
mod image_tests;

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::CStr;
use std::fs::Metadata;
use std::mem::{align_of, size_of};
use std::os::raw::{c_char, c_int, c_void};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};

use fiber_store::simulation::{register_vfs_resolver, BatchCommitHook, VfsBinding};
use rusqlite::ffi::{
    self, sqlite3_file, sqlite3_filename, sqlite3_int64, sqlite3_io_methods, sqlite3_vfs,
};

const VFS_NAME: &str = "fiber-dst";
const VFS_MEM_NAME: &str = "fiber-dst-mem";
const UNIX_EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;
type DiskRegistry = HashMap<PathBuf, Weak<Mutex<DiskState>>>;
static DISKS: LazyLock<Mutex<DiskRegistry>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static VFS: OnceLock<Result<Vfs, String>> = OnceLock::new();
static MEM_VFS: OnceLock<Result<(), String>> = OnceLock::new();
static FALLBACK_RNG: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

struct Vfs {
    parent: usize,
    tail_offset: usize,
}

/// A one-shot filesystem error returned by SQLite's VFS.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiskFault {
    /// Fail a file write with SQLITE_IOERR_WRITE.
    WriteIo,
    /// Write a partial/torn prefix before failing with SQLITE_IOERR_WRITE.
    TornWrite,
    /// Fail a file write with SQLITE_FULL.
    DiskFull,
    /// Fail a file sync with SQLITE_IOERR_FSYNC.
    SyncIo,
    /// Fail a file read with SQLITE_IOERR_READ.
    #[allow(dead_code)]
    ReadIo,
    /// Fail a lock acquisition with SQLITE_BUSY.
    Busy,
    /// Fail a lock acquisition with SQLITE_LOCKED.
    Locked,
    /// Silently flip 1 deterministic bit on `xRead` (returning `SQLITE_OK`) and persist the
    /// flipped bit across retries until overwritten, forcing WAL checksum truncation or
    /// `SQLITE_CORRUPT` fail-closed behavior.
    SilentBitrot,
    /// Silently drop an `xWrite` while returning `SQLITE_OK` (lost/phantom write).
    PhantomWrite,
    /// Redirect an `xWrite` to an adjacent 4KiB page offset while returning `SQLITE_OK`.
    MisdirectPage,
}

impl DiskFault {
    /// Whether this fault is expected to terminate/fail-stop the owning SQLite node rather than
    /// being transparently retried by SQLite's busy handler.
    pub fn is_fatal(self) -> bool {
        !matches!(self, Self::Busy)
    }

    /// Unique bitmask representing this disk fault class across a run.
    pub const fn bit(self) -> u16 {
        match self {
            Self::WriteIo => 1 << 0,
            Self::TornWrite => 1 << 1,
            Self::DiskFull => 1 << 2,
            Self::SyncIo => 1 << 3,
            Self::ReadIo => 1 << 4,
            Self::Busy => 1 << 5,
            Self::Locked => 1 << 6,
            Self::SilentBitrot => 1 << 7,
            Self::PhantomWrite => 1 << 8,
            Self::MisdirectPage => 1 << 9,
        }
    }
}

/// Exact byte-level snapshot of a simulated node's SQLite files (`data.sqlite`, `-wal`, etc.)
/// used for stale-disk rollback testing and migration write-boundary crash sweeps.
#[derive(Clone, Debug)]
pub struct DiskSnapshot {
    in_memory: bool,
    files: BTreeMap<PathBuf, Vec<u8>>,
    wal_path: Option<PathBuf>,
}

impl DiskSnapshot {
    /// Number of captured SQLite files in this snapshot.
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Rebase all captured file paths into `target_dir` (canonicalized) so a live node's
    /// populated SQLite snapshot can be restored into an isolated scratch `SimulatedDisk`.
    pub fn rebased_to(&self, target_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(target_dir).map_err(|e| e.to_string())?;
        let canon = target_dir.canonicalize().map_err(|e| e.to_string())?;
        let mut files = BTreeMap::new();
        for (path, bytes) in &self.files {
            if let Some(name) = path.file_name() {
                files.insert(canon.join(name), bytes.clone());
            }
        }
        let wal_path = self
            .wal_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|name| canon.join(name));
        Ok(Self {
            in_memory: true,
            files,
            wal_path,
        })
    }
}

/// Select a batch by the key prefixes it puts and deletes. Supplied conditions must all match.
#[derive(Clone, Debug)]
pub struct BatchTarget {
    /// Require a put with this prefix, when supplied.
    pub put_prefix: Option<Vec<u8>>,
    /// Require a delete with this prefix, when supplied.
    pub delete_prefix: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NthFault {
    op: VfsOp,
    target_count: u64,
    fault: DiskFault,
}

enum MemDirtyOp {
    Write { offset: usize, end: usize },
    Truncate(usize),
}

#[derive(Default)]
struct MemFile {
    is_wal: bool,
    data: Vec<u8>,
    synced: Option<Vec<u8>>,
    dirty: Vec<MemDirtyOp>,
    /// Heap-boxed 32KiB WAL-index (`-shm`) regions so raw pointers handed to SQLite
    /// remain valid even as new regions are appended.
    shm_regions: Vec<Box<[u8]>>,
    /// WAL-index lock table (`SQLITE_SHM_NLOCK = 8` slots):
    /// `0` = unlocked, `> 0` = shared lock count, `-1` = exclusive lock.
    shm_locks: [i32; 8],
    /// Main DB POSIX-style lock state.
    shared_locks: u32,
    reserved_locked: bool,
    pending_locked: bool,
    exclusive_locked: bool,
}

impl MemFile {
    fn sync_incremental(&mut self) {
        if let Some(synced) = self.synced.as_mut() {
            for op in self.dirty.drain(..) {
                match op {
                    MemDirtyOp::Write { offset, end } => {
                        let clamped_end = end.min(self.data.len());
                        if offset < clamped_end {
                            if synced.len() < clamped_end {
                                synced.resize(clamped_end, 0);
                            }
                            synced[offset..clamped_end]
                                .copy_from_slice(&self.data[offset..clamped_end]);
                        }
                    }
                    MemDirtyOp::Truncate(size) => {
                        synced.resize(size, 0);
                    }
                }
            }
            if synced.len() != self.data.len() {
                synced.resize(self.data.len(), 0);
            }
        } else {
            self.synced = Some(self.data.clone());
            self.dirty.clear();
        }
    }
}

type TornWalWrite = (PathBuf, usize, Vec<u8>, Option<[u8; 32]>);

#[derive(Default)]
struct DiskState {
    in_memory: bool,
    armed: Option<DiskFault>,
    batch: Option<BatchTarget>,
    skip_batches: u64,
    skip_syncs: u64,
    nth_fault: Option<NthFault>,
    sticky_fault: Option<DiskFault>,
    hit: Option<DiskFault>,
    fatal_hit: Option<DiskFault>,
    /// Cumulative bitmask of every `DiskFault` class actually delivered during this run
    /// (never cleared by `clear()`, used by `ErrorOracle` for class-scoped panic matching).
    hit_fault_mask: u16,
    /// Track write_ops at last write-biased crash check so live `synchronous=FULL` Swarm runs
    /// can accurately identify recently active WAL writers alongside unsynced dirty bytes.
    last_write_bias_ops: u64,
    /// Persistent bitrot locations `(path, byte_offset) -> xor_mask` so `SilentBitrot`
    /// deterministically returns the exact same flipped bit across retries until overwritten.
    silent_bitrot: BTreeMap<(PathBuf, usize), u8>,
    /// Optional deterministic seed controlling WAL torn-write prefix truncation length.
    torn_write_seed: Option<u64>,
    /// When true, `DiskFault::TornWrite` only triggers on `-wal` writes.
    wal_torn_only: bool,
    /// Optional deterministic seed controlling silent page bitrot coordinate selection.
    bitrot_seed: Option<u64>,
    total_fault_hits: u64,
    fatal_fault_hits: u64,
    write_ops: u64,
    read_ops: u64,
    logical_read_ops: u64,
    batch_commits: u64,
    sync_ops: u64,
    write_counter: u64,
    sync_counter: u64,
    wal_path: Option<PathBuf>,
    images: HashMap<PathBuf, FileImage>,
    mem_files: HashMap<PathBuf, MemFile>,
    /// Retired WAL-index (`-shm`) regions kept alive until `DiskState` itself drops (after all
    /// `MemFileHandle`s release their `Arc<Mutex<DiskState>>`) so SQLite never dereferences a
    /// freed SHM pointer if a connection closes after `complete_power_loss` or `xShmUnmap`.
    retired_shm_regions: Vec<Box<[u8]>>,
    active_shm_handles: u32,
    power_loss_active: bool,
    power_loss_count: u64,
    pending_power_loss: Option<(bool, u64)>,
    /// Last partial `-wal` write produced by `DiskFault::TornWrite`, re-applied after
    /// `complete_power_loss` restores synced bytes so SQLite's real WAL recovery validates
    /// and truncates the torn tail on reopen. Carries an optional 32-byte unsynced WAL header
    /// so fresh-WAL frame-0 torn writes (`wal.synced.is_none()`) are preserved too.
    torn_wal_write: Option<TornWalWrite>,
    active_rw_handles: u32,
    enforce_exclusive_writer: bool,
    /// Monotonic epoch bumped on power-loss / disk rollback to invalidate all fine-grained read
    /// caches in one step.
    global_dirty_epoch: u64,
    /// Per-channel-ID dirty generation for root-namespace channel state writes (prefixes `0`/`1`).
    channel_dirty_gen: HashMap<[u8; 32], u64>,
    /// Dirty generation for channel index/state list mutations (prefixes `0`/`1`/`64`/`66`).
    channel_list_dirty_gen: u64,
    /// Dirty generation for `HOLD_TLC_PREFIX` (`49`) mutations across root and hosted tenants.
    hold_dirty_gen: u64,
}

#[derive(Default)]
struct FileImage {
    last_disk_meta: Option<FileMeta>,
    is_wal: bool,
    synced: Option<Vec<u8>>,
    dirty: Vec<DirtyOp>,
    written: Vec<u8>,
    needs_full_snapshot_on_sync: bool,
}

#[cfg(unix)]
type FileIdentity = (u64, u64);
#[cfg(not(unix))]
type FileIdentity = std::time::SystemTime;

fn file_identity(metadata: &Metadata) -> Option<FileIdentity> {
    #[cfg(unix)]
    {
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        metadata.created().ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileMeta {
    identity: Option<FileIdentity>,
    len: u64,
    #[cfg(unix)]
    modified: (i64, i64),
    #[cfg(unix)]
    changed: (i64, i64),
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

impl FileMeta {
    fn from_metadata(metadata: &Metadata) -> Self {
        Self {
            identity: file_identity(metadata),
            len: metadata.len(),
            #[cfg(unix)]
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
            #[cfg(not(unix))]
            modified: metadata.modified().ok(),
        }
    }

    fn read(path: &Path) -> Option<Self> {
        std::fs::metadata(path)
            .ok()
            .as_ref()
            .map(Self::from_metadata)
    }
}

enum DirtyOp {
    Write { offset: usize, len: usize },
    Truncate(usize),
}

impl FileImage {
    fn track<'a>(
        images: &'a mut HashMap<PathBuf, Self>,
        path: &Path,
        is_wal: bool,
    ) -> &'a mut Self {
        let metadata = FileMeta::read(path);
        if !is_wal {
            let previous_id = images
                .get(path)
                .and_then(|image| image.last_disk_meta.and_then(|meta| meta.identity));
            let current_id = metadata.and_then(|meta| meta.identity);
            if previous_id
                .zip(current_id)
                .is_some_and(|(previous, current)| previous != current)
            {
                // Store::restore_db unlinks the old WAL when replacing the DB.
                let mut wal_name = path.as_os_str().to_owned();
                wal_name.push("-wal");
                let wal_path = Path::new(&wal_name);
                if matches!(std::fs::metadata(wal_path), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
                {
                    images.remove(wal_path);
                }
            }
        }
        let image = images.entry(path.to_path_buf()).or_insert_with(|| Self {
            is_wal,
            ..Self::default()
        });
        image.observe_disk(metadata);
        image
    }

    fn observe_disk(&mut self, metadata: Option<FileMeta>) {
        if metadata.is_none() || metadata != self.last_disk_meta {
            self.needs_full_snapshot_on_sync = true;
        }
        self.last_disk_meta = metadata;
    }

    fn can_track_incrementally(&self) -> bool {
        self.synced.is_some() && !self.needs_full_snapshot_on_sync
    }

    fn before_mutation(&mut self, path: &Path) {
        if self.can_track_incrementally() {
            self.observe_disk(FileMeta::read(path));
        }
    }

    fn after_mutation(&mut self, path: &Path, code: c_int) {
        self.last_disk_meta = FileMeta::read(path);
        if self.last_disk_meta.is_none() || code != ffi::SQLITE_OK {
            // An OS error may leave a partial write or resize behind.
            self.needs_full_snapshot_on_sync = true;
        }
    }

    fn write(&mut self, offset: usize, bytes: &[u8]) {
        self.written.extend_from_slice(bytes);
        self.dirty.push(DirtyOp::Write {
            offset,
            len: bytes.len(),
        });
    }

    fn record_file_size(&mut self) {
        if let Some(metadata) = self
            .last_disk_meta
            .filter(|_| self.can_track_incrementally())
        {
            match usize::try_from(metadata.len) {
                Ok(len) => self.dirty.push(DirtyOp::Truncate(len)),
                Err(_) => self.needs_full_snapshot_on_sync = true,
            }
        }
    }

    fn sync(&mut self, snapshot: impl FnOnce() -> Result<Vec<u8>, c_int>) -> Result<(), c_int> {
        if let Some(synced) = self
            .synced
            .as_mut()
            .filter(|_| !self.needs_full_snapshot_on_sync)
        {
            let mut written = self.written.as_slice();
            for op in &self.dirty {
                match *op {
                    DirtyOp::Write { offset, len } => {
                        let end = offset + len;
                        if synced.len() < end {
                            synced.resize(end, 0);
                        }
                        let (bytes, rest) = written.split_at(len);
                        synced[offset..end].copy_from_slice(bytes);
                        written = rest;
                    }
                    DirtyOp::Truncate(size) => synced.resize(size, 0),
                }
            }
        } else {
            self.synced = Some(snapshot()?);
        }
        self.discard_dirty();
        Ok(())
    }

    fn discard_dirty(&mut self) {
        self.dirty.clear();
        self.written.clear();
        self.needs_full_snapshot_on_sync = false;
    }
}

thread_local! {
    // SQLite calls the VFS synchronously. Other threads or connections must not
    // inherit the scope of the selected transaction.
    static ACTIVE_BATCH: Cell<*const Mutex<DiskState>> = const { Cell::new(ptr::null()) };
    /// When `Some`, unregistered simulation tempdirs opened via `Store::open_db` automatically
    /// bind to ephemeral in-memory `SimulatedDisk`s kept alive until the enclosing scope exits,
    /// avoiding real OS ext4 `fsync()` latency in standalone probes while keeping 100% real SQLite WAL.
    static EPHEMERAL_MEM_DISKS: RefCell<Option<Vec<SimulatedDisk>>> = const { RefCell::new(None) };
}

/// Enable ephemeral in-memory SQLite VFS auto-binding for any unregistered database directory
/// opened on the current thread during `f`, releasing all ephemeral disks when `f` returns.
pub fn with_ephemeral_mem_vfs<R>(f: impl FnOnce() -> R) -> R {
    register_vfs_resolver(Arc::new(vfs_for));
    struct Guard(Option<Vec<SimulatedDisk>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            EPHEMERAL_MEM_DISKS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let prev = EPHEMERAL_MEM_DISKS.with(|slot| slot.borrow_mut().replace(Vec::new()));
    let _guard = Guard(prev);
    f()
}

#[derive(Clone)]
struct BatchFaults(Arc<Mutex<DiskState>>);

impl std::fmt::Debug for BatchFaults {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchFaults").finish_non_exhaustive()
    }
}

struct BatchScope(*const Mutex<DiskState>);

impl Drop for BatchScope {
    fn drop(&mut self) {
        ACTIVE_BATCH.set(self.0);
    }
}

impl BatchCommitHook for BatchFaults {
    fn enter_batch(
        &self,
        has_put_prefix: &dyn Fn(&[u8]) -> bool,
        has_delete_prefix: &dyn Fn(&[u8]) -> bool,
    ) -> Option<Box<dyn Any>> {
        let mut state = lock(&self.0);
        state.batch_commits = state.batch_commits.saturating_add(1);
        if state.armed.is_some()
            && state.batch.as_ref().is_some_and(|target| {
                target.put_prefix.as_deref().is_none_or(has_put_prefix)
                    && target
                        .delete_prefix
                        .as_deref()
                        .is_none_or(has_delete_prefix)
            })
        {
            if state.skip_batches > 0 {
                state.skip_batches -= 1;
                return None;
            }
            Some(Box::new(BatchScope(
                ACTIVE_BATCH.replace(Arc::as_ptr(&self.0)),
            )))
        } else {
            None
        }
    }

    fn record_read(&self, ops: u64) {
        if faults_suppressed_for_driver() {
            return;
        }
        let mut state = lock(&self.0);
        state.logical_read_ops = state.logical_read_ops.saturating_add(ops);
    }

    fn should_flush_read_cache(&self) -> bool {
        if faults_suppressed_for_driver() {
            return false;
        }
        let state = lock(&self.0);
        state.batch.is_none()
            && matches!(
                state.armed,
                Some(DiskFault::ReadIo | DiskFault::SilentBitrot)
            )
    }

    fn on_key_mutated(&self, key: &[u8]) {
        const NS_MAGIC: &[u8] = b"\xfffnn/node-namespace/v1/";
        let (is_root, logical) = if let Some(rest) = key.strip_prefix(NS_MAGIC) {
            if rest.len() >= 4 {
                let ns_len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
                match 4usize.checked_add(ns_len).and_then(|off| rest.get(off..)) {
                    Some(inner) => (false, inner),
                    None => return,
                }
            } else {
                return;
            }
        } else {
            (true, key)
        };
        let Some(&prefix) = logical.first() else {
            return;
        };
        use fnn::fiber_types::schema::{
            CHANNEL_ACTOR_STATE_PREFIX, CHANNEL_IMMUTABLE_STATE_PREFIX,
            CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX, HOLD_TLC_PREFIX, PUBKEY_CHANNEL_ID_PREFIX,
        };
        match prefix {
            CHANNEL_ACTOR_STATE_PREFIX | CHANNEL_IMMUTABLE_STATE_PREFIX => {
                let mut state = lock(&self.0);
                state.channel_list_dirty_gen = state.channel_list_dirty_gen.saturating_add(1);
                if is_root && logical.len() == 33 {
                    let mut cid = [0u8; 32];
                    cid.copy_from_slice(&logical[1..33]);
                    let entry = state.channel_dirty_gen.entry(cid).or_insert(0);
                    *entry = entry.saturating_add(1);
                }
            }
            CHANNEL_OUTPOINT_CHANNEL_ID_PREFIX | PUBKEY_CHANNEL_ID_PREFIX => {
                let mut state = lock(&self.0);
                state.channel_list_dirty_gen = state.channel_list_dirty_gen.saturating_add(1);
            }
            HOLD_TLC_PREFIX => {
                let mut state = lock(&self.0);
                state.hold_dirty_gen = state.hold_dirty_gen.saturating_add(1);
            }
            _ => {}
        }
    }
}

/// Fault control associated with one simulated node's database directory.
#[derive(Clone)]
pub struct SimulatedDisk(Arc<DiskRegistration>);

struct DiskRegistration {
    path: PathBuf,
    state: Arc<Mutex<DiskState>>,
}

/// Outcome of verifying SQLite recovery after a WAL torn write + power loss.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WalTornRecoveryOutcome {
    /// SQLite cleanly rolled back the torn WAL frame and passed `PRAGMA integrity_check`.
    CleanRollback,
    /// SQLite failed closed with an explicit corruption/integrity error without silent divergence.
    FailClosedDetected(String),
}

/// Outcome of verifying deterministic silent page bitrot across consecutive reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BitrotVerificationOutcome {
    /// Bitrot persisted identically across consecutive reads and triggered fail-closed detection.
    FailClosedDetected { first: String, second: String },
    /// Bitrot persisted identically across reads, but SQLite reported `"ok"` (e.g. hit unused space).
    SilentUndetected { first: String, second: String },
}

impl SimulatedDisk {
    /// Register a disk-backed directory before opening its SQLite databases.
    pub fn new(path: &Path) -> Result<Self, String> {
        Self::new_with_mode(path, false)
    }

    /// Register a pure in-memory SQLite VFS directory (zero OS disk I/O for SQLite files)
    /// while preserving full WAL, fault injection, and power-loss rollback semantics.
    pub fn new_in_memory(path: &Path) -> Result<Self, String> {
        Self::new_with_mode(path, true)
    }

    fn new_with_mode(path: &Path, in_memory: bool) -> Result<Self, String> {
        register_vfs_resolver(Arc::new(vfs_for));
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        let state = Arc::new(Mutex::new(DiskState {
            in_memory,
            ..DiskState::default()
        }));
        let mut disks = lock(&DISKS);
        if disks.get(&path).and_then(Weak::upgrade).is_some() {
            return Err(format!(
                "simulation disk already registered: {}",
                path.display()
            ));
        }
        disks.insert(path.clone(), Arc::downgrade(&state));
        Ok(Self(Arc::new(DiskRegistration { path, state })))
    }

    /// Arm one write or sync failure and clear the previous receipt.
    pub fn arm(&self, fault: DiskFault) {
        let mut state = lock(&self.0.state);
        state.armed = Some(fault);
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
    }

    /// Arm a seed-driven WAL torn write (partial header/frame truncation on the next `-wal`
    /// append, followed by `SQLITE_IOERR_WRITE` and preserved torn tail across power loss).
    pub fn arm_wal_torn_write(&self, seed: u64) {
        let mut state = lock(&self.0.state);
        state.armed = Some(DiskFault::TornWrite);
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = Some(seed);
        state.wal_torn_only = true;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
    }

    /// Arm a seed-driven silent page bitrot (deterministic 1-bit flip on `xRead` returning
    /// `SQLITE_OK` and persisting identically across retries until overwritten).
    pub fn arm_silent_page_bitrot(&self, seed: u64) {
        let mut state = lock(&self.0.state);
        state.armed = Some(DiskFault::SilentBitrot);
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = Some(seed);
        state.hit = None;
        state.fatal_hit = None;
    }

    /// Inspect all currently active persistent bitrot coordinates `(path, byte_offset, xor_mask)`
    /// in deterministic `BTreeMap` order.
    #[allow(dead_code)]
    pub fn silent_bitrot_coords(&self) -> Vec<(PathBuf, usize, u8)> {
        let state = lock(&self.0.state);
        state
            .silent_bitrot
            .iter()
            .map(|((path, off), &mask)| (path.clone(), *off, mask))
            .collect()
    }

    /// Verify that a database recovered after a WAL torn write either cleanly rolled back the
    /// torn frame (`PRAGMA integrity_check == "ok"`) or failed closed with a corruption error.
    #[allow(dead_code)]
    pub fn verify_wal_torn_write_recovery(
        &self,
        db_path: &Path,
    ) -> Result<WalTornRecoveryOutcome, String> {
        let vfs = if lock(&self.0.state).in_memory {
            VFS_MEM_NAME
        } else {
            VFS_NAME
        };
        let conn = match rusqlite::Connection::open_with_flags_and_vfs(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
            vfs,
        ) {
            Ok(c) => c,
            Err(err) => return Ok(WalTornRecoveryOutcome::FailClosedDetected(err.to_string())),
        };
        match conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0)) {
            Ok(res) if res == "ok" => Ok(WalTornRecoveryOutcome::CleanRollback),
            Ok(res) => Ok(WalTornRecoveryOutcome::FailClosedDetected(res)),
            Err(err) => Ok(WalTornRecoveryOutcome::FailClosedDetected(err.to_string())),
        }
    }

    /// Verify that an armed `SilentBitrot` fires deterministically, persists identically across
    /// two independent connections/reads, and triggers fail-closed SQLite corruption detection.
    pub fn verify_silent_bitrot_fail_closed(
        &self,
        db_path: &Path,
    ) -> Result<BitrotVerificationOutcome, String> {
        let in_memory = lock(&self.0.state).in_memory;
        let vfs = if in_memory {
            let _ = MEM_VFS.get_or_init(register_mem_vfs);
            VFS_MEM_NAME
        } else {
            let _ = VFS.get_or_init(register);
            VFS_NAME
        };
        let canonical = canonicalize_file_path(db_path).unwrap_or_else(|| db_path.to_path_buf());
        allow_faults_for_standalone_disk(|| {
            let run_check = || -> Result<String, String> {
                let conn = rusqlite::Connection::open_with_flags_and_vfs(
                    &canonical,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
                    vfs,
                )
                .map_err(|e| e.to_string())?;
                conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())
            };
            let first = run_check();
            if self.hit() != Some(DiskFault::SilentBitrot) {
                return Err("SilentBitrot did not fire on SQLite read".to_owned());
            }
            let second = run_check();
            if first != second {
                return Err(format!(
                    "SilentBitrot did not persist deterministically across retries: first={first:?} second={second:?}"
                ));
            }
            match (first, second) {
                (Ok(r1), Ok(r2)) if r1 == "ok" => Ok(BitrotVerificationOutcome::SilentUndetected {
                    first: r1,
                    second: r2,
                }),
                (Ok(r1), Ok(r2)) => Ok(BitrotVerificationOutcome::FailClosedDetected {
                    first: r1,
                    second: r2,
                }),
                (Err(e1), Err(e2)) => Ok(BitrotVerificationOutcome::FailClosedDetected {
                    first: e1,
                    second: e2,
                }),
                _ => unreachable!("first == second already verified"),
            }
        })
    }

    /// Arm an error for a matching batch. It is consumed when the VFS delivers the error.
    pub fn arm_batch(&self, fault: DiskFault, target: BatchTarget) {
        self.arm_batch_after(fault, target, 0);
    }

    /// Allow `skip_batches` matching store batches to commit durably, then fail the next matching
    /// batch with `fault`.
    pub fn arm_batch_after(&self, fault: DiskFault, target: BatchTarget, skip_batches: u64) {
        let mut state = lock(&self.0.state);
        state.armed = Some(fault);
        state.batch = Some(target);
        state.skip_batches = skip_batches;
        state.skip_syncs = 0;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
    }

    /// Allow `skip_batches` store write-batches to commit durably, then fail the next batch.
    #[allow(dead_code)]
    pub fn arm_after_batches(&self, fault: DiskFault, skip_batches: u64) {
        self.arm_batch_after(
            fault,
            BatchTarget {
                put_prefix: None,
                delete_prefix: None,
            },
            skip_batches,
        );
    }

    /// Allow `skip_syncs` SQLite `xSync` calls to succeed (stepping across individual `put`,
    /// `delete`, or batch transactions), then fail the next `xSync` with `SQLITE_IOERR_FSYNC`.
    #[allow(dead_code)]
    pub fn arm_after_syncs(&self, skip_syncs: u64) {
        let mut state = lock(&self.0.state);
        state.armed = Some(DiskFault::SyncIo);
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = skip_syncs;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
    }

    /// Deterministically fail the exact `nth` (1-based) `xSync` call from the current
    /// `sync_count()` with `fault`, simulating power loss right between sync `nth - 1` and
    /// sync `nth`. Once triggered, the disk stays faulted for all subsequent writes and syncs
    /// until [`Self::clear`] is called on restart.
    pub fn arm_fail_on_sync(&self, nth: u64, fault: DiskFault) {
        let mut state = lock(&self.0.state);
        state.armed = None;
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
        let target_count = state.sync_counter.saturating_add(nth.max(1));
        state.nth_fault = Some(NthFault {
            op: VfsOp::Sync,
            target_count,
            fault,
        });
    }

    /// Deterministically fail the exact `nth` (1-based) `xWrite` call from the current
    /// `write_count()` with `fault`, simulating power loss right between write `nth - 1` and
    /// write `nth`. Once triggered, the disk stays faulted for all subsequent writes and syncs
    /// until [`Self::clear`] is called on restart.
    pub fn arm_fail_on_write(&self, nth: u64, fault: DiskFault) {
        let mut state = lock(&self.0.state);
        state.armed = None;
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
        let target_count = state.write_counter.saturating_add(nth.max(1));
        state.nth_fault = Some(NthFault {
            op: VfsOp::Write,
            target_count,
            fault,
        });
    }

    /// Return the currently armed fault (if any).
    pub fn armed(&self) -> Option<DiskFault> {
        lock(&self.0.state).armed
    }

    /// Return the fault actually delivered to SQLite since the last `clear()`.
    pub fn hit(&self) -> Option<DiskFault> {
        lock(&self.0.state).hit
    }

    /// Return the fatal (non-`Busy`) fault actually delivered to SQLite since the last `clear()`.
    pub fn fatal_hit(&self) -> Option<DiskFault> {
        lock(&self.0.state).fatal_hit
    }

    /// Cumulative bitmask of every `DiskFault` class actually delivered on this disk during the run.
    pub fn hit_fault_mask(&self) -> u16 {
        lock(&self.0.state).hit_fault_mask
    }

    /// Return whether this simulated disk currently holds unsynced dirty writes (test helper).
    #[cfg(test)]
    pub fn has_unsynced_dirty_bytes(&self) -> bool {
        let state = lock(&self.0.state);
        if state.in_memory {
            let wal_path = state
                .wal_path
                .clone()
                .unwrap_or_else(|| self.0.path.join("data.sqlite-wal"));
            state.mem_files.values().any(|f| !f.dirty.is_empty())
                || compute_unsynced_mem_bytes(&state.mem_files, &wal_path) > 0
        } else {
            state.images.values().any(|img| !img.dirty.is_empty())
        }
    }

    /// Return whether this disk has either unsynced dirty bytes OR new SQLite write activity
    /// since the previous check (advancing the watermark). Used by Chaos Write-Biased Crash so
    /// both `synchronous=NORMAL` (unsynced dirty buffers) and `synchronous=FULL` (active WAL
    /// writers) receive 8x crash selection bias.
    pub fn has_active_or_unsynced_writes(&self) -> bool {
        let mut state = lock(&self.0.state);
        let dirty = if state.in_memory {
            let wal_path = state
                .wal_path
                .clone()
                .unwrap_or_else(|| self.0.path.join("data.sqlite-wal"));
            state.mem_files.values().any(|f| !f.dirty.is_empty())
                || compute_unsynced_mem_bytes(&state.mem_files, &wal_path) > 0
        } else {
            state.images.values().any(|img| !img.dirty.is_empty())
        };
        let recent = state.write_ops > state.last_write_bias_ops;
        state.last_write_bias_ops = state.write_ops;
        dirty || recent
    }

    /// Capture an exact byte-level snapshot of all SQLite files on this simulated disk
    /// (excluding ephemeral `-shm` files).
    pub fn snapshot_disk(&self) -> Result<DiskSnapshot, String> {
        let state = lock(&self.0.state);
        let mut files = BTreeMap::new();
        if state.in_memory {
            for (path, mem_file) in &state.mem_files {
                if path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-shm"))
                {
                    continue;
                }
                files.insert(path.clone(), mem_file.data.clone());
            }
        } else {
            let entries = std::fs::read_dir(&self.0.path).map_err(|e| e.to_string())?;
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if !is_sqlite_snapshot_file(&path) {
                    continue;
                }
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                files.insert(path, bytes);
            }
        }
        Ok(DiskSnapshot {
            in_memory: state.in_memory,
            files,
            wal_path: state.wal_path.clone(),
        })
    }

    /// Roll back this simulated disk to an earlier byte-level [`DiskSnapshot`]. Rejects if any
    /// live read-write SQLite handle is currently open.
    pub fn restore_disk_snapshot(&self, snapshot: &DiskSnapshot) -> Result<(), String> {
        let mut state = lock(&self.0.state);
        if state.active_rw_handles > 0 {
            return Err(format!(
                "cannot restore disk snapshot while {} live read-write handle(s) remain open",
                state.active_rw_handles
            ));
        }
        if state.in_memory != snapshot.in_memory {
            return Err("disk snapshot storage mode mismatch".to_owned());
        }
        state.global_dirty_epoch = state.global_dirty_epoch.saturating_add(1);
        state.channel_dirty_gen.clear();
        state.silent_bitrot.clear();
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.torn_wal_write = None;
        state.power_loss_active = false;
        state.pending_power_loss = None;
        state.wal_path = snapshot.wal_path.clone();
        if state.in_memory {
            let DiskState {
                mem_files,
                retired_shm_regions,
                active_shm_handles,
                ..
            } = &mut *state;
            for (_, mut old) in mem_files.drain() {
                retired_shm_regions.append(&mut old.shm_regions);
            }
            if *active_shm_handles == 0 {
                retired_shm_regions.clear();
            }
            for (path, bytes) in &snapshot.files {
                let is_wal = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-wal"));
                mem_files.insert(
                    path.clone(),
                    MemFile {
                        is_wal,
                        data: bytes.clone(),
                        synced: Some(bytes.clone()),
                        ..MemFile::default()
                    },
                );
            }
        } else {
            let entries = std::fs::read_dir(&self.0.path).map_err(|e| e.to_string())?;
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                if path.is_file() && is_sqlite_file_or_shm(&path) {
                    let _ = std::fs::remove_file(&path);
                }
            }
            state.images.clear();
            for (path, bytes) in &snapshot.files {
                let is_wal = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with("-wal"));
                let mut f = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(path)
                    .map_err(|e| e.to_string())?;
                use std::io::Write as _;
                f.write_all(bytes).map_err(|e| e.to_string())?;
                f.sync_all().map_err(|e| e.to_string())?;
                state.images.insert(
                    path.clone(),
                    FileImage {
                        last_disk_meta: FileMeta::read(path),
                        is_wal,
                        synced: Some(bytes.clone()),
                        ..FileImage::default()
                    },
                );
            }
        }
        Ok(())
    }

    /// Cumulative number of faults actually delivered to SQLite across the entire run.
    #[allow(dead_code)]
    pub fn total_fault_hits(&self) -> u64 {
        lock(&self.0.state).total_fault_hits
    }

    /// Cumulative number of fatal (non-`Busy`) faults delivered to SQLite across the entire run.
    #[allow(dead_code)]
    pub fn fatal_fault_hits(&self) -> u64 {
        lock(&self.0.state).fatal_fault_hits
    }

    /// Total VFS write calls executed on this simulated node's SQLite files.
    pub fn write_ops(&self) -> u64 {
        lock(&self.0.state).write_ops
    }

    /// Fine-grained dirty version `(global_epoch, channel_gen)` for a single root-namespace
    /// channel ID (`prefixes 0/1`), unaffected by unrelated gossip/payment/other-channel writes.
    pub fn channel_version(&self, channel_id: &fnn::fiber::Hash256) -> (u64, u64) {
        let state = lock(&self.0.state);
        let gen = state
            .channel_dirty_gen
            .get(channel_id.as_ref())
            .copied()
            .unwrap_or(0);
        (state.global_dirty_epoch, gen)
    }

    /// Fine-grained dirty version `(global_epoch, list_gen)` for channel state/index mutations.
    pub fn channel_list_version(&self) -> (u64, u64) {
        let state = lock(&self.0.state);
        (state.global_dirty_epoch, state.channel_list_dirty_gen)
    }

    /// Fine-grained dirty version `(global_epoch, hold_gen)` for `HOLD_TLC_PREFIX (49)` writes
    /// across both root and hosted-tenant namespaces.
    pub fn hold_table_version(&self) -> (u64, u64) {
        let state = lock(&self.0.state);
        (state.global_dirty_epoch, state.hold_dirty_gen)
    }

    /// Total VFS read calls executed on this simulated node's SQLite files.
    pub fn read_ops(&self) -> u64 {
        lock(&self.0.state).read_ops
    }

    /// Total logical key/row reads executed against this node's SQLite store (includes warm-cache
    /// queries served without VFS `xRead`, excluding driver/oracle inspection under `DriverFaultGuard`).
    pub fn logical_read_ops(&self) -> u64 {
        lock(&self.0.state).logical_read_ops
    }

    /// Number of currently open read-write main-DB handles on this simulated disk.
    #[allow(dead_code)]
    pub fn active_rw_handles(&self) -> u32 {
        lock(&self.0.state).active_rw_handles
    }

    /// When enabled, reject a second concurrent read-write open on the main DB with
    /// `SQLITE_BUSY` (modelling exclusive-open / concurrent-restore protection, PR #1768-class).
    pub fn set_enforce_exclusive_writer(&self, enforce: bool) {
        lock(&self.0.state).enforce_exclusive_writer = enforce;
    }

    /// Verify that no live read-write SQLite handle is open before performing an offline restore.
    pub fn assert_exclusive_restore_safe(&self) -> Result<(), String> {
        let active = self.active_rw_handles();
        if active > 0 {
            return Err(format!(
                "cannot restore database while {active} read-write SQLite handle(s) remain open"
            ));
        }
        Ok(())
    }

    /// Total store write-batch commits executed on this simulated node.
    pub fn batch_commits(&self) -> u64 {
        lock(&self.0.state).batch_commits
    }

    /// Total VFS sync calls executed on this simulated node's SQLite files.
    #[allow(dead_code)]
    pub fn sync_ops(&self) -> u64 {
        lock(&self.0.state).sync_ops
    }

    /// Resettable per-disk deterministic `xWrite` counter.
    pub fn write_count(&self) -> u64 {
        lock(&self.0.state).write_counter
    }

    /// Resettable per-disk deterministic `xSync` counter.
    pub fn sync_count(&self) -> u64 {
        lock(&self.0.state).sync_counter
    }

    /// Reset the per-disk `write_count()` and `sync_count()` counters to zero without
    /// altering cumulative telemetry counters (`write_ops()` / `sync_ops()`).
    pub fn reset_counters(&self) {
        let mut state = lock(&self.0.state);
        state.write_counter = 0;
        state.sync_counter = 0;
    }

    /// Clear the pending fault and receipt before restarting a node.
    pub fn clear(&self) {
        let mut state = lock(&self.0.state);
        state.armed = None;
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.nth_fault = None;
        state.sticky_fault = None;
        state.torn_write_seed = None;
        state.wal_torn_only = false;
        state.bitrot_seed = None;
        state.hit = None;
        state.fatal_hit = None;
        state.power_loss_active = false;
        state.pending_power_loss = None;
        state.torn_wal_write = None;
        state.silent_bitrot.clear();
    }

    /// Freeze durable disk writes/checkpoints immediately BEFORE crashing a live node so SQLite's
    /// graceful `Drop` cannot checkpoint or unlink `-wal`. Follow with `crash(node)` and
    /// [`Self::complete_power_loss`].
    pub fn begin_power_loss(&self) -> Result<(bool, u64), String> {
        let mut state = lock(&self.0.state);
        let wal_path = state
            .wal_path
            .clone()
            .unwrap_or_else(|| self.0.path.join("data.sqlite-wal"));
        let (wal_existed, dirty_bytes) = if state.in_memory {
            let wal_existed = state
                .mem_files
                .get(&wal_path)
                .is_some_and(|f| !f.data.is_empty());
            let dirty_bytes = compute_unsynced_mem_bytes(&state.mem_files, &wal_path);
            (wal_existed, dirty_bytes)
        } else {
            let wal_existed = wal_path.exists();
            let dirty_bytes = compute_unsynced_bytes(&state.images, &wal_path)?;
            (wal_existed, dirty_bytes)
        };
        state.power_loss_active = true;
        state.pending_power_loss = Some((wal_existed, dirty_bytes));
        Ok((wal_existed, dirty_bytes))
    }

    pub fn power_loss_count(&self) -> u64 {
        lock(&self.0.state).power_loss_count
    }

    /// Finish a simulated abrupt power loss after the owning host/connection has been dropped:
    /// restore tracked files from their last `xSync` or initial main DB image and remove `-shm`.
    /// Returns `(wal_existed_pre_crash, unsynced_bytes_discarded)`.
    pub fn complete_power_loss(&self) -> Result<(bool, u64), String> {
        let (wal, discarded, _) = self.complete_power_loss_inner(None)?;
        Ok((wal, discarded))
    }

    /// Finish a simulated abrupt power loss with **pre-fsync dirty-page subset reordered
    /// persistence**: after rolling back to the last `xSync` image, deterministically persist a
    /// seeded reordered subset of pre-crash dirty `xWrite` slices (modeling real OS page-cache /
    /// NVMe write reordering prior to `fsync`). Returns `(wal_existed, unsynced_bytes,
    /// reordered_ops_persisted)`.
    pub fn complete_power_loss_reordered(&self, seed: u64) -> Result<(bool, u64, usize), String> {
        self.complete_power_loss_inner(Some(seed))
    }

    fn complete_power_loss_inner(
        &self,
        reorder_seed: Option<u64>,
    ) -> Result<(bool, u64, usize), String> {
        let mut state = lock(&self.0.state);
        state.power_loss_count = state.power_loss_count.saturating_add(1);
        state.global_dirty_epoch = state.global_dirty_epoch.saturating_add(1);
        state.channel_dirty_gen.clear();
        let power_loss_seq = state.power_loss_count;
        let wal_path = state
            .wal_path
            .clone()
            .unwrap_or_else(|| self.0.path.join("data.sqlite-wal"));
        if state.in_memory {
            let summary = match state.pending_power_loss {
                Some(s) => s,
                None => (
                    state
                        .mem_files
                        .get(&wal_path)
                        .is_some_and(|f| !f.data.is_empty()),
                    compute_unsynced_mem_bytes(&state.mem_files, &wal_path),
                ),
            };
            let dirty_slices: Vec<(PathBuf, bool, usize, Vec<u8>)> = if reorder_seed.is_some() {
                let mut paths: Vec<PathBuf> = state.mem_files.keys().cloned().collect();
                paths.sort();
                let mut ops = Vec::new();
                for p in paths {
                    if let Some(f) = state.mem_files.get(&p) {
                        for op in &f.dirty {
                            if let MemDirtyOp::Write { offset, end } = *op {
                                let clamped = end.min(f.data.len());
                                if offset < clamped {
                                    ops.push((
                                        p.clone(),
                                        f.is_wal || p == wal_path,
                                        offset,
                                        f.data[offset..clamped].to_vec(),
                                    ));
                                }
                            }
                        }
                    }
                }
                ops
            } else {
                Vec::new()
            };
            let DiskState {
                mem_files,
                retired_shm_regions,
                active_shm_handles,
                write_ops,
                torn_wal_write,
                ..
            } = &mut *state;
            restore_synced_mem_files(mem_files, retired_shm_regions, &wal_path);
            let mut reordered_applied = 0usize;
            if let Some(seed) = reorder_seed {
                let selected = select_reordered_dirty_subset(seed ^ power_loss_seq, dirty_slices);
                let mut touched_paths: BTreeSet<PathBuf> = BTreeSet::new();
                for (path, is_wal, offset, bytes) in selected {
                    if is_wal {
                        let existing_len = mem_files.get(&path).map_or(0, |f| f.data.len());
                        // Avoid creating a stray 0-byte WAL file when `offset > 0` precedes the header.
                        if offset == 0 || existing_len >= 32 {
                            let entry = mem_files.entry(path.clone()).or_insert_with(|| MemFile {
                                is_wal: true,
                                synced: None,
                                ..MemFile::default()
                            });
                            let end = offset.saturating_add(bytes.len());
                            if entry.data.len() < end {
                                entry.data.resize(end, 0);
                            }
                            entry.data[offset..end].copy_from_slice(&bytes);
                            touched_paths.insert(path);
                            reordered_applied += 1;
                        }
                    } else if let Some(main) = mem_files.get_mut(&path) {
                        let end = offset.saturating_add(bytes.len());
                        if main.data.len() < end {
                            main.data.resize(end, 0);
                        }
                        main.data[offset..end].copy_from_slice(&bytes);
                        touched_paths.insert(path);
                        reordered_applied += 1;
                    }
                }
                // Reconcile `synced` with the bytes that physically survived the power loss so
                // future incremental `mem_sync()` calls never overwrite surviving pages with zeroes.
                for path in touched_paths {
                    if let Some(file) = mem_files.get_mut(&path) {
                        file.synced = Some(file.data.clone());
                        file.dirty.clear();
                    }
                }
            }
            if let Some((path, offset, bytes, header)) = torn_wal_write.take() {
                if offset < 32 {
                    let wal = mem_files.entry(path.clone()).or_insert_with(|| MemFile {
                        is_wal: true,
                        synced: None,
                        ..MemFile::default()
                    });
                    let end = offset.saturating_add(bytes.len());
                    if wal.data.len() < end {
                        wal.data.resize(end, 0);
                    }
                    wal.data[offset..end].copy_from_slice(&bytes);
                } else {
                    if !mem_files.contains_key(&path) {
                        if let Some(hdr) = header {
                            let mut data = Vec::with_capacity(offset.saturating_add(bytes.len()));
                            data.extend_from_slice(&hdr);
                            mem_files.insert(
                                path.clone(),
                                MemFile {
                                    is_wal: true,
                                    synced: None,
                                    data,
                                    ..MemFile::default()
                                },
                            );
                        }
                    }
                    if let Some(wal) = mem_files.get_mut(&path) {
                        if wal.data.len() >= 32 {
                            let end = offset.saturating_add(bytes.len());
                            if wal.data.len() < end {
                                wal.data.resize(end, 0);
                            }
                            wal.data[offset..end].copy_from_slice(&bytes);
                        }
                    }
                }
            }
            if *active_shm_handles == 0 {
                retired_shm_regions.clear();
            }
            *write_ops = write_ops.saturating_add(1);
            state.power_loss_active = false;
            state.pending_power_loss = None;
            return Ok((summary.0, summary.1, reordered_applied));
        }
        let summary = match state.pending_power_loss {
            Some(s) => s,
            None => (
                wal_path.exists(),
                compute_unsynced_bytes(&state.images, &wal_path)?,
            ),
        };
        let dirty_slices: Vec<(PathBuf, bool, usize, Vec<u8>)> = if reorder_seed.is_some() {
            let mut paths: Vec<PathBuf> = state.images.keys().cloned().collect();
            paths.sort();
            let mut ops = Vec::new();
            for p in paths {
                if let Some(image) = state.images.get(&p) {
                    let mut cursor = image.written.as_slice();
                    for op in &image.dirty {
                        if let DirtyOp::Write { offset, len } = *op {
                            if cursor.len() >= len {
                                let (slice, rest) = cursor.split_at(len);
                                cursor = rest;
                                ops.push((
                                    p.clone(),
                                    image.is_wal || p == wal_path,
                                    offset,
                                    slice.to_vec(),
                                ));
                            }
                        }
                    }
                }
            }
            ops
        } else {
            Vec::new()
        };
        restore_synced_images(&self.0.path, &mut state.images, &wal_path)?;
        let mut reordered_applied = 0usize;
        let mut reordered_disk_paths: BTreeSet<PathBuf> = BTreeSet::new();
        if let Some(seed) = reorder_seed {
            use std::io::{Seek, SeekFrom, Write};
            let selected = select_reordered_dirty_subset(seed ^ power_loss_seq, dirty_slices);
            for (path, is_wal, offset, bytes) in selected {
                let allow = if is_wal {
                    offset == 0 || std::fs::metadata(&path).is_ok_and(|m| m.len() >= 32)
                } else {
                    path.exists()
                };
                if allow {
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(is_wal)
                        .truncate(false)
                        .write(true)
                        .open(&path)
                    {
                        if f.seek(SeekFrom::Start(offset as u64)).is_ok()
                            && f.write_all(&bytes).is_ok()
                        {
                            let _ = f.sync_all();
                            reordered_disk_paths.insert(path);
                            reordered_applied += 1;
                        }
                    }
                }
            }
        }
        if let Some((path, offset, bytes, header)) = state.torn_wal_write.take() {
            use std::io::{Seek, SeekFrom, Write};
            if offset < 32 {
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .write(true)
                    .open(&path)
                {
                    if f.seek(SeekFrom::Start(offset as u64)).is_ok() {
                        let _ = f.write_all(&bytes);
                        let _ = f.sync_all();
                    }
                }
            } else {
                if !path.exists() {
                    if let Some(hdr) = header {
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(true)
                            .open(&path)
                        {
                            let _ = f.write_all(&hdr);
                        }
                    }
                }
                if path.exists() && std::fs::metadata(&path).is_ok_and(|m| m.len() >= 32) {
                    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&path) {
                        if f.seek(SeekFrom::Start(offset as u64)).is_ok() {
                            let _ = f.write_all(&bytes);
                            let _ = f.sync_all();
                        }
                    }
                }
            }
        }
        for (path, image) in &mut state.images {
            image.discard_dirty();
            if reordered_disk_paths.contains(path) {
                if let Ok(actual) = std::fs::read(path) {
                    image.synced = Some(actual);
                    image.last_disk_meta = FileMeta::read(path);
                } else {
                    image.needs_full_snapshot_on_sync = true;
                }
            }
        }
        state.images.retain(|_, image| {
            !image.is_wal
                || image
                    .synced
                    .as_ref()
                    .is_some_and(|synced| !synced.is_empty())
        });
        state.power_loss_active = false;
        state.pending_power_loss = None;
        Ok((summary.0, summary.1, reordered_applied))
    }

    /// Simulate an abrupt power-loss crash immediately by rolling back all tracked main DB and
    /// `-wal` bytes written since the last completed `xSync` and removing `-shm`.
    /// Returns the number of unsynced bytes discarded (including in-place WAL wrap-around writes).
    #[cfg(test)]
    pub fn discard_unsynced_wal(&self) -> Result<u64, String> {
        let (_wal_existed, dirty_bytes) = self.begin_power_loss()?;
        let _ = self.complete_power_loss()?;
        Ok(dirty_bytes)
    }
}

fn is_sqlite_snapshot_file(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        (n == "data.sqlite" || n == "data.sqlite-wal" || n == "data.sqlite-journal")
            && !n.ends_with("-shm")
    })
}

fn is_sqlite_file_or_shm(path: &Path) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n == "data.sqlite"
            || n == "data.sqlite-wal"
            || n == "data.sqlite-shm"
            || n == "data.sqlite-journal"
    })
}

fn select_reordered_dirty_subset<T>(seed: u64, mut ops: Vec<T>) -> Vec<T> {
    use rand::Rng as _;
    if ops.is_empty() {
        return ops;
    }
    let mut prng = crate::prng::SimPrng::from_seed(seed).fork("dirty_reorder");
    if ops.len() == 1 {
        return if prng.random_ratio(1, 2) {
            ops
        } else {
            Vec::new()
        };
    }
    prng.shuffle(&mut ops);
    let keep = prng.random_range(1..ops.len());
    ops.truncate(keep);
    ops
}

fn deterministic_torn_prefix(bytes: usize, offset: usize, seed: Option<u64>) -> usize {
    if bytes <= 1 {
        return bytes;
    }
    let Some(seed) = seed else {
        return bytes / 2;
    };
    let mut prng =
        crate::prng::SimPrng::from_seed(seed ^ (offset as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
            .fork("wal_torn");
    // With 1/3 probability on WAL frames/headers (> 24 bytes), tear inside the 24-byte WAL
    // frame header; otherwise choose a deterministic non-empty strict prefix in `1..bytes`.
    if bytes > 24 && prng.below_u64(3) == 0 {
        1 + (prng.below_u64(24) as usize)
    } else {
        1 + (prng.below_u64((bytes - 1) as u64) as usize)
    }
}

fn deterministic_bitrot_coord(offset: usize, buf: &[u8], seed: Option<u64>) -> (usize, u8) {
    let mut hasher = ckb_hash::new_blake2b();
    if let Some(seed) = seed {
        hasher.update(&seed.to_le_bytes());
    }
    hasher.update(&(offset as u64).to_le_bytes());
    hasher.update(buf);
    let mut digest = [0u8; 32];
    hasher.finalize(&mut digest);
    let raw = u64::from_le_bytes(digest[0..8].try_into().unwrap()) as usize;
    // Prefer a non-zero byte (or header byte for page 0) so bitrot deterministically hits
    // live page/WAL content rather than zero-padded free space.
    let non_zero_count = buf.iter().filter(|&&b| b != 0).count();
    let idx = if non_zero_count > 0 {
        let nth = raw % non_zero_count;
        buf.iter()
            .enumerate()
            .filter(|(_, &b)| b != 0)
            .nth(nth)
            .map_or(raw % buf.len(), |(i, _)| i)
    } else {
        raw % buf.len()
    };
    let bit = 1u8 << (digest[8] & 7);
    (idx, bit)
}

fn apply_persistent_bitrot(
    silent_bitrot: &BTreeMap<(PathBuf, usize), u8>,
    path: &Path,
    start: usize,
    buf: &mut [u8],
) {
    if silent_bitrot.is_empty() || buf.is_empty() {
        return;
    }
    let end = start.saturating_add(buf.len());
    for ((rot_path, rot_off), &mask) in silent_bitrot {
        if rot_path == path && *rot_off >= start && *rot_off < end {
            buf[*rot_off - start] ^= mask;
        }
    }
}

fn clear_bitrot_in_range(
    silent_bitrot: &mut BTreeMap<(PathBuf, usize), u8>,
    path: &Path,
    start: usize,
    end: usize,
) {
    if silent_bitrot.is_empty() {
        return;
    }
    silent_bitrot.retain(|(p, off), _| !(p == path && *off >= start && *off < end));
}

fn misdirect_offset(offset: usize) -> usize {
    const PAGE_SIZE: usize = 4096;
    if offset >= PAGE_SIZE {
        offset - PAGE_SIZE
    } else {
        offset + PAGE_SIZE
    }
}

fn diff_bytes(current: &[u8], synced: &[u8]) -> u64 {
    let common = current.len().min(synced.len());
    let changed = current[..common]
        .iter()
        .zip(&synced[..common])
        .filter(|(a, b)| a != b)
        .count();
    let tail = current.len().abs_diff(synced.len());
    (changed + tail) as u64
}

fn compute_unsynced_mem_bytes(mem_files: &HashMap<PathBuf, MemFile>, wal_path: &Path) -> u64 {
    let mut total = 0u64;
    for file in mem_files.values() {
        let synced = match &file.synced {
            Some(synced) => synced.as_slice(),
            None if file.is_wal => &[],
            None => continue,
        };
        total = total.saturating_add(diff_bytes(&file.data, synced));
    }
    if let Some(wal) = mem_files.get(wal_path) {
        if !wal.is_wal && wal.synced.is_none() {
            total = total.saturating_add(wal.data.len() as u64);
        }
    }
    total
}

fn restore_synced_mem_files(
    mem_files: &mut HashMap<PathBuf, MemFile>,
    retired_shm_regions: &mut Vec<Box<[u8]>>,
    wal_path: &Path,
) {
    mem_files.retain(|path, file| {
        retired_shm_regions.append(&mut file.shm_regions);
        file.shm_locks = [0; 8];
        file.shared_locks = 0;
        file.reserved_locked = false;
        file.pending_locked = false;
        file.exclusive_locked = false;
        if (file.is_wal || path == wal_path) && file.synced.as_ref().is_none_or(Vec::is_empty) {
            return false;
        }
        if let Some(synced) = &file.synced {
            file.data = synced.clone();
        }
        file.dirty.clear();
        true
    });
}

fn compute_unsynced_bytes(
    images: &HashMap<PathBuf, FileImage>,
    wal_path: &Path,
) -> Result<u64, String> {
    let mut total = 0u64;
    for (path, image) in images {
        let synced = match &image.synced {
            Some(synced) => synced.as_slice(),
            None if image.is_wal => &[],
            None => continue,
        };
        let current = if path.exists() {
            std::fs::read(path).map_err(|e| e.to_string())?
        } else {
            Vec::new()
        };
        total = total.saturating_add(diff_bytes(&current, synced));
    }
    if !images.contains_key(wal_path) && wal_path.exists() {
        let current = std::fs::read(wal_path).map_err(|e| e.to_string())?;
        total = total.saturating_add(current.len() as u64);
    }
    Ok(total)
}

fn restore_synced_images(
    dir: &Path,
    images: &mut HashMap<PathBuf, FileImage>,
    wal_path: &Path,
) -> Result<(), String> {
    let shm_path = dir.join("data.sqlite-shm");
    if shm_path.exists() {
        let _ = std::fs::remove_file(&shm_path);
    }
    for (path, image) in images.iter_mut() {
        if image.is_wal && image.synced.as_ref().is_none_or(Vec::is_empty) {
            if path.exists() {
                std::fs::remove_file(path).map_err(|e| e.to_string())?;
            }
            continue;
        }
        let Some(synced) = &image.synced else {
            // A failed initial main DB open can leave a tracked file without an image.
            image.last_disk_meta = FileMeta::read(path);
            continue;
        };
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .map_err(|e| e.to_string())?;
        use std::io::Write;
        file.write_all(synced).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        image.last_disk_meta = FileMeta::read(path);
    }
    if !images.contains_key(wal_path) && wal_path.exists() {
        std::fs::remove_file(wal_path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl Drop for DiskRegistration {
    fn drop(&mut self) {
        lock(&DISKS).remove(&self.path);
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

/// Return whether a SQLite database file exists either in an in-memory `SimulatedDisk`
/// or on the host filesystem.
pub fn db_exists(db_path: &Path) -> bool {
    if let Some(disk) = lookup_disk_for_path(db_path) {
        let state = lock(&disk);
        if state.in_memory {
            return state.mem_files.contains_key(db_path)
                || canonicalize_file_path(db_path)
                    .is_some_and(|p| state.mem_files.contains_key(&p));
        }
    }
    db_path.exists()
}

/// Open a read-only SQLite connection to `db_path`, routing through `VFS_MEM_NAME` when
/// `db_path` resides in an in-memory `SimulatedDisk` and falling back to the default VFS
/// otherwise.
pub fn open_readonly_connection(db_path: &Path) -> rusqlite::Result<rusqlite::Connection> {
    if let Some(disk) = lookup_disk_for_path(db_path) {
        let is_mem = lock(&disk).in_memory;
        if is_mem {
            let _ = MEM_VFS.get_or_init(register_mem_vfs);
            let canonical =
                canonicalize_file_path(db_path).unwrap_or_else(|| db_path.to_path_buf());
            return rusqlite::Connection::open_with_flags_and_vfs(
                canonical,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                VFS_MEM_NAME,
            );
        }
    }
    rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
}

fn canonicalize_file_path(file_path: &Path) -> Option<PathBuf> {
    let parent = file_path.parent()?;
    let file_name = file_path.file_name()?;
    Some(parent.canonicalize().ok()?.join(file_name))
}

fn vfs_for(path: &Path) -> Result<Option<VfsBinding>, String> {
    let existing = {
        let disks = lock(&DISKS);
        if disks.is_empty() {
            None
        } else {
            disks.get(path).and_then(Weak::upgrade).or_else(|| {
                let canonical = path.canonicalize().ok()?;
                disks.get(&canonical).and_then(Weak::upgrade)
            })
        }
    };
    let disk = match existing {
        Some(disk) => disk,
        None => {
            let ephemeral_enabled = EPHEMERAL_MEM_DISKS.with(|slot| slot.borrow().is_some());
            if !ephemeral_enabled {
                return Ok(None);
            }
            let created = SimulatedDisk::new_in_memory(path)?;
            let state = Arc::clone(&created.0.state);
            EPHEMERAL_MEM_DISKS.with(|slot| {
                if let Some(list) = slot.borrow_mut().as_mut() {
                    list.push(created);
                }
            });
            state
        }
    };
    let in_memory = lock(&disk).in_memory;
    if in_memory {
        MEM_VFS
            .get_or_init(register_mem_vfs)
            .as_ref()
            .map_err(Clone::clone)?;
        Ok(Some((VFS_MEM_NAME, Arc::new(BatchFaults(disk)))))
    } else {
        VFS.get_or_init(register).as_ref().map_err(Clone::clone)?;
        Ok(Some((VFS_NAME, Arc::new(BatchFaults(disk)))))
    }
}

// The parent owns the first szOsFile bytes and receives its original file pointer
// at every call. SQLite allocates the enlarged file and keeps it alive until xClose.
// The aligned tail belongs to this shim and holds the methods and the fault state.
#[repr(C)]
struct FileTail {
    methods: sqlite3_io_methods,
    original: *const sqlite3_io_methods,
    disk: Arc<Mutex<DiskState>>,
    path: PathBuf,
    is_main_db_rw: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VfsOp {
    Read,
    Write,
    Sync,
    Lock,
}

fn register() -> Result<Vfs, String> {
    // SAFETY: SQLite's built-in default VFS has process lifetime. The registered
    // copy uses that VFS's data and callbacks and retains its allocation forever.
    unsafe {
        let parent = ffi::sqlite3_vfs_find(ptr::null());
        if parent.is_null() || (*parent).xOpen.is_none() {
            return Err("SQLite default VFS unavailable".to_owned());
        }
        let tail_offset = ((*parent).szOsFile as usize).next_multiple_of(align_of::<FileTail>());
        let mut vfs = Box::new(*parent);
        vfs.szOsFile =
            c_int::try_from(tail_offset + size_of::<FileTail>()).map_err(|e| e.to_string())?;
        vfs.zName = c"fiber-dst".as_ptr();
        vfs.pNext = ptr::null_mut();
        vfs.xOpen = Some(open);
        vfs.xDelete = Some(delete_file);
        vfs.xRandomness = Some(randomness);
        vfs.xSleep = Some(sleep_virtual);
        vfs.xCurrentTime = Some(current_time);
        vfs.xCurrentTimeInt64 = Some(current_time_int64);
        let result = ffi::sqlite3_vfs_register(&mut *vfs, 0);
        if result != ffi::SQLITE_OK {
            return Err(format!("SQLite VFS registration failed ({result})"));
        }
        Box::leak(vfs);
        Ok(Vfs {
            parent: parent as usize,
            tail_offset,
        })
    }
}

fn lookup_disk_for_path(file_path: &Path) -> Option<Arc<Mutex<DiskState>>> {
    let parent = file_path.parent()?;
    {
        let disks = lock(&DISKS);
        if let Some(found) = parent
            .ancestors()
            .find_map(|ancestor| disks.get(ancestor).and_then(Weak::upgrade))
        {
            return Some(found);
        }
    }
    let canonical_dir = parent.canonicalize().ok()?;
    let disks = lock(&DISKS);
    canonical_dir
        .ancestors()
        .find_map(|ancestor| disks.get(ancestor).and_then(Weak::upgrade))
}

unsafe extern "C" fn delete_file(
    _: *mut sqlite3_vfs,
    filename: *const c_char,
    sync_dir: c_int,
) -> c_int {
    let Some(Ok(vfs)) = VFS.get() else {
        return ffi::SQLITE_IOERR_DELETE;
    };
    unsafe {
        let parent = vfs.parent as *mut sqlite3_vfs;
        let file_path = if filename.is_null() {
            None
        } else {
            let name = CStr::from_ptr(filename).to_string_lossy();
            (!name.is_empty()).then(|| PathBuf::from(name.as_ref()))
        };
        let disk = file_path.as_deref().and_then(lookup_disk_for_path);
        let mut state = disk.as_deref().map(lock);
        if state.as_ref().is_some_and(|state| state.power_loss_active) {
            return ffi::SQLITE_OK;
        }
        let code = (*parent)
            .xDelete
            .map_or(ffi::SQLITE_OK, |del| del(parent, filename, sync_dir));
        if code == ffi::SQLITE_OK {
            if let (Some(state), Some(path)) = (state.as_mut(), file_path) {
                state.images.remove(&path);
                if state
                    .torn_wal_write
                    .as_ref()
                    .is_some_and(|(p, _, _, _)| p == &path)
                {
                    state.torn_wal_write = None;
                }
            }
        }
        code
    }
}

unsafe extern "C" fn randomness(_: *mut sqlite3_vfs, n_bytes: c_int, out: *mut c_char) -> c_int {
    if n_bytes <= 0 || out.is_null() {
        return 0;
    }
    let len = n_bytes as usize;
    let buf = unsafe { std::slice::from_raw_parts_mut(out.cast::<u8>(), len) };
    if !fnn::simulation::try_fill_random(buf) {
        let mut cursor = 0usize;
        while cursor < len {
            let mut z = FALLBACK_RNG.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            z ^= z >> 31;
            let bytes = z.to_le_bytes();
            let take = (len - cursor).min(8);
            buf[cursor..cursor + take].copy_from_slice(&bytes[..take]);
            cursor += take;
        }
    }
    n_bytes
}

unsafe extern "C" fn sleep_virtual(_: *mut sqlite3_vfs, microseconds: c_int) -> c_int {
    // Never invoke real OS `usleep()` inside the deterministic simulation thread.
    microseconds.max(0)
}

unsafe extern "C" fn current_time_int64(_: *mut sqlite3_vfs, out: *mut sqlite3_int64) -> c_int {
    if !out.is_null() {
        let unix_ms = fnn::now_timestamp_as_millis_u64() as i64;
        unsafe {
            *out = UNIX_EPOCH_JULIAN_MS.saturating_add(unix_ms);
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn current_time(_: *mut sqlite3_vfs, out: *mut f64) -> c_int {
    if !out.is_null() {
        let unix_ms = fnn::now_timestamp_as_millis_u64() as f64;
        unsafe {
            *out = 2_440_587.5 + unix_ms / 86_400_000.0;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn open(
    _: *mut sqlite3_vfs,
    filename: sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    out: *mut c_int,
) -> c_int {
    let Some(Ok(vfs)) = VFS.get() else {
        return ffi::SQLITE_CANTOPEN;
    };
    // SAFETY: SQLite supplies an allocation of the registered size. The parent
    // initializes its leading file and callbacks before the shim writes the tail.
    unsafe {
        let parent = vfs.parent as *mut sqlite3_vfs;
        let Some(parent_open) = (*parent).xOpen else {
            return ffi::SQLITE_CANTOPEN;
        };
        let is_persistent_file = (flags
            & (ffi::SQLITE_OPEN_MAIN_DB | ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL))
            != 0;
        let is_main_db = (flags & ffi::SQLITE_OPEN_MAIN_DB) != 0;
        let resolved = if filename.is_null() {
            None
        } else {
            let name = CStr::from_ptr(filename).to_string_lossy();
            if name.is_empty() {
                None
            } else {
                let file_path = PathBuf::from(name.as_ref());
                let disk = lookup_disk_for_path(&file_path);
                if disk.is_none() && is_persistent_file {
                    return ffi::SQLITE_CANTOPEN;
                }
                disk.map(|disk| {
                    let is_wal = (flags & ffi::SQLITE_OPEN_WAL) != 0 || name.ends_with("-wal");
                    (disk, file_path, is_wal, is_main_db)
                })
            }
        };
        let Some((disk, file_path, is_wal, is_main_db)) = resolved else {
            return parent_open(parent, filename, file, flags, out);
        };
        let requested_main_db_rw = is_main_db
            && (flags & ffi::SQLITE_OPEN_READWRITE) != 0
            && (flags & ffi::SQLITE_OPEN_DELETEONCLOSE) == 0;
        let is_main_db_rw;
        {
            let mut state = lock(&disk);
            if requested_main_db_rw && state.enforce_exclusive_writer && state.active_rw_handles > 0
            {
                (*file).pMethods = ptr::null();
                return ffi::SQLITE_BUSY;
            }
            let result = parent_open(parent, filename, file, flags, out);
            let original = (*file).pMethods;
            if result != ffi::SQLITE_OK || original.is_null() {
                return result;
            }
            let effective_flags = if !out.is_null() { *out } else { flags };
            is_main_db_rw =
                requested_main_db_rw && (effective_flags & ffi::SQLITE_OPEN_READWRITE) != 0;
            if is_wal || is_main_db {
                let image = FileImage::track(&mut state.images, &file_path, is_wal);
                if !is_wal && image.synced.is_none() {
                    // Capture the baseline before another VFS can write to this database.
                    match snapshot_file(file, &*original) {
                        Ok(synced) => image.synced = Some(synced),
                        Err(code) => {
                            if let Some(close) = (*original).xClose {
                                close(file);
                            }
                            (*file).pMethods = ptr::null();
                            return code;
                        }
                    }
                    image.last_disk_meta = FileMeta::read(&file_path);
                    image.needs_full_snapshot_on_sync = image.last_disk_meta.is_none();
                }
            }
            if is_wal {
                state.wal_path = Some(file_path.clone());
            }
            if is_main_db_rw {
                state.active_rw_handles = state.active_rw_handles.saturating_add(1);
            }
        }
        let original = (*file).pMethods;
        let mut methods = *original;
        methods.iVersion = methods.iVersion.min(2);
        methods.xFetch = None;
        methods.xUnfetch = None;
        methods.xClose = Some(close);
        methods.xRead = Some(read);
        methods.xWrite = Some(write);
        methods.xTruncate = Some(truncate_file);
        methods.xSync = Some(sync);
        methods.xLock = Some(lock_file);
        methods.xFileControl = Some(file_control);
        if (*original).xShmLock.is_some() {
            methods.xShmLock = Some(shm_lock);
        }
        let tail = file.cast::<u8>().add(vfs.tail_offset).cast::<FileTail>();
        tail.write(FileTail {
            methods,
            original,
            disk,
            path: file_path,
            is_main_db_rw,
        });
        (*file).pMethods = tail.cast::<sqlite3_io_methods>();
        ffi::SQLITE_OK
    }
}

thread_local! {
    /// Count of active `Harness` instances on this thread. When non-zero and not inside
    /// `allow_faults_for_step`, VFS faults are suppressed so driver/oracle store reads never
    /// trip an armed node fault (e.g. `DiskFault::ReadIo`).
    static DRIVER_FAULT_SUPPRESS_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static IN_SIMULATION_STEP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) struct DriverFaultGuard {
    _suppress_marks: fnn::simulation::MarkSuppressionGuard,
}

impl DriverFaultGuard {
    pub(crate) fn new() -> Self {
        DRIVER_FAULT_SUPPRESS_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self {
            _suppress_marks: fnn::simulation::MarkSuppressionGuard::new(),
        }
    }
}

impl Drop for DriverFaultGuard {
    fn drop(&mut self) {
        DRIVER_FAULT_SUPPRESS_DEPTH.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

pub(crate) fn allow_faults_for_step<R>(f: impl FnOnce() -> R) -> R {
    struct StepGuard(bool);
    impl Drop for StepGuard {
        fn drop(&mut self) {
            IN_SIMULATION_STEP.with(|flag| flag.set(self.0));
        }
    }
    let prev = IN_SIMULATION_STEP.with(|flag| {
        let old = flag.get();
        flag.set(true);
        old
    });
    let _guard = StepGuard(prev);
    fnn::simulation::with_marks_enabled(f)
}

/// Temporarily enable VFS fault injection and counters for standalone in-memory probe disks
/// (such as `migration_write_boundary_sweep` or `run_storage_corruption_fail_closed_probe`) even
/// while a live `Harness` holds `DriverFaultGuard` on this thread.
pub(crate) fn allow_faults_for_standalone_disk<R>(f: impl FnOnce() -> R) -> R {
    struct StepGuard(bool);
    impl Drop for StepGuard {
        fn drop(&mut self) {
            IN_SIMULATION_STEP.with(|flag| flag.set(self.0));
        }
    }
    let prev = IN_SIMULATION_STEP.with(|flag| {
        let old = flag.get();
        flag.set(true);
        old
    });
    let _guard = StepGuard(prev);
    f()
}

/// Temporarily suppress VFS fault injection and `sim_mark!` recording even when invoked from
/// inside `world.step()` (e.g. `Host::run`'s post-open `RecoveryEquivalenceChecker`).
pub(crate) fn with_driver_inspection<R>(f: impl FnOnce() -> R) -> R {
    struct StepGuard(bool);
    impl Drop for StepGuard {
        fn drop(&mut self) {
            IN_SIMULATION_STEP.with(|flag| flag.set(self.0));
        }
    }
    let _fault_guard = DriverFaultGuard::new();
    let prev = IN_SIMULATION_STEP.with(|flag| {
        let old = flag.get();
        flag.set(false);
        old
    });
    let _step_guard = StepGuard(prev);
    f()
}

fn faults_suppressed_for_driver() -> bool {
    DRIVER_FAULT_SUPPRESS_DEPTH.with(|depth| depth.get() > 0)
        && !IN_SIMULATION_STEP.with(|flag| flag.get())
}

fn fault(disk: &Mutex<DiskState>, state: &mut DiskState, op: VfsOp) -> Option<(DiskFault, c_int)> {
    if faults_suppressed_for_driver() {
        return None;
    }
    match op {
        VfsOp::Sync => {
            state.sync_ops = state.sync_ops.saturating_add(1);
            state.sync_counter = state.sync_counter.saturating_add(1);
        }
        VfsOp::Write => {
            state.write_ops = state.write_ops.saturating_add(1);
            state.write_counter = state.write_counter.saturating_add(1);
        }
        VfsOp::Read => state.read_ops = state.read_ops.saturating_add(1),
        VfsOp::Lock => {}
    }
    if let Some(latched) = state.sticky_fault {
        let code = match op {
            VfsOp::Write => match latched {
                DiskFault::DiskFull => ffi::SQLITE_FULL,
                _ => ffi::SQLITE_IOERR_WRITE,
            },
            VfsOp::Sync => ffi::SQLITE_IOERR_FSYNC,
            VfsOp::Read | VfsOp::Lock => return None,
        };
        state.hit = Some(latched);
        state.hit_fault_mask |= latched.bit();
        state.total_fault_hits = state.total_fault_hits.saturating_add(1);
        if latched.is_fatal() {
            state.fatal_hit = Some(latched);
            state.fatal_fault_hits = state.fatal_fault_hits.saturating_add(1);
        }
        return Some((latched, code));
    }
    if let Some(nth) = state.nth_fault {
        if nth.op == op {
            let current = match op {
                VfsOp::Write => state.write_counter,
                VfsOp::Sync => state.sync_counter,
                VfsOp::Read | VfsOp::Lock => 0,
            };
            if current >= nth.target_count {
                let code = match (nth.fault, op) {
                    (DiskFault::DiskFull, VfsOp::Write) => ffi::SQLITE_FULL,
                    (_, VfsOp::Write) => ffi::SQLITE_IOERR_WRITE,
                    (_, VfsOp::Sync) => ffi::SQLITE_IOERR_FSYNC,
                    _ => return None,
                };
                state.nth_fault = None;
                state.sticky_fault = Some(nth.fault);
                state.hit = Some(nth.fault);
                state.hit_fault_mask |= nth.fault.bit();
                state.total_fault_hits = state.total_fault_hits.saturating_add(1);
                if nth.fault.is_fatal() {
                    state.fatal_hit = Some(nth.fault);
                    state.fatal_fault_hits = state.fatal_fault_hits.saturating_add(1);
                }
                return Some((nth.fault, code));
            }
        }
        return None;
    }
    let plan = state.armed?;
    if state.batch.is_some() && !ACTIVE_BATCH.with(|active| ptr::eq(active.get(), disk)) {
        return None;
    }
    if op == VfsOp::Sync && state.skip_syncs > 0 {
        state.skip_syncs -= 1;
        return None;
    }
    let result = match (plan, op) {
        (DiskFault::WriteIo, VfsOp::Write) => ffi::SQLITE_IOERR_WRITE,
        (DiskFault::TornWrite, VfsOp::Write) => ffi::SQLITE_IOERR_WRITE,
        (DiskFault::DiskFull, VfsOp::Write) => ffi::SQLITE_FULL,
        (DiskFault::PhantomWrite, VfsOp::Write) => ffi::SQLITE_OK,
        (DiskFault::MisdirectPage, VfsOp::Write) => ffi::SQLITE_OK,
        (DiskFault::SyncIo, VfsOp::Sync) => ffi::SQLITE_IOERR_FSYNC,
        (DiskFault::ReadIo, VfsOp::Read) => ffi::SQLITE_IOERR_READ,
        (DiskFault::SilentBitrot, VfsOp::Read) => ffi::SQLITE_OK,
        (DiskFault::Busy, VfsOp::Lock) => ffi::SQLITE_BUSY,
        (DiskFault::Locked, VfsOp::Lock) => ffi::SQLITE_LOCKED,
        _ => return None,
    };
    state.armed = None;
    state.batch = None;
    state.skip_batches = 0;
    state.skip_syncs = 0;
    state.hit = Some(plan);
    state.hit_fault_mask |= plan.bit();
    state.total_fault_hits = state.total_fault_hits.saturating_add(1);
    if plan.is_fatal() {
        state.fatal_hit = Some(plan);
        state.fatal_fault_hits = state.fatal_fault_hits.saturating_add(1);
    }
    Some((plan, result))
}

unsafe fn tail(file: *mut sqlite3_file) -> *mut FileTail {
    // SAFETY: VFS is initialized before any shim file callback executes, and every
    // opened file's tail sits at `file + vfs.tail_offset` with full FileTail provenance.
    let vfs = VFS
        .get()
        .and_then(|res| res.as_ref().ok())
        .expect("VFS registered");
    unsafe { file.cast::<u8>().add(vfs.tail_offset).cast::<FileTail>() }
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: xClose is called once for an opened file. Restore the parent's
    // methods before dropping the tail and passing the still-live file back.
    unsafe {
        let tail = tail(file);
        if (*tail).is_main_db_rw {
            let mut state = lock(&(*tail).disk);
            state.active_rw_handles = state.active_rw_handles.saturating_sub(1);
        }
        let original = (*tail).original;
        (*file).pMethods = original;
        ptr::drop_in_place(tail);
        (*original)
            .xClose
            .map_or(ffi::SQLITE_OK, |close| close(file))
    }
}

unsafe extern "C" fn read(
    file: *mut sqlite3_file,
    data: *mut c_void,
    bytes: c_int,
    offset: sqlite3_int64,
) -> c_int {
    unsafe {
        let tail = &*tail(file);
        let bitrot_armed = {
            let mut state = lock(&tail.disk);
            if matches!(state.armed, Some(DiskFault::SilentBitrot))
                && !faults_suppressed_for_driver()
            {
                // Defer consuming SilentBitrot until we verify a full `SQLITE_OK` read succeeded.
                true
            } else {
                if let Some((_, code)) = fault(&tail.disk, &mut state, VfsOp::Read) {
                    return code;
                }
                false
            }
        };
        let code = (*tail.original)
            .xRead
            .map_or(ffi::SQLITE_IOERR_READ, |read| {
                read(file, data, bytes, offset)
            });
        if bytes > 0 && offset >= 0 && !data.is_null() {
            let buf = std::slice::from_raw_parts_mut(data.cast::<u8>(), bytes as usize);
            let start = offset as usize;
            let mut state = lock(&tail.disk);
            if code == ffi::SQLITE_OK && bitrot_armed {
                let bitrot_seed = state.bitrot_seed;
                if let Some((DiskFault::SilentBitrot, _)) =
                    fault(&tail.disk, &mut state, VfsOp::Read)
                {
                    let (rel_idx, mask) = deterministic_bitrot_coord(start, buf, bitrot_seed);
                    state
                        .silent_bitrot
                        .insert((tail.path.clone(), start + rel_idx), mask);
                }
            }
            if code == ffi::SQLITE_OK || code == ffi::SQLITE_IOERR_SHORT_READ {
                apply_persistent_bitrot(&state.silent_bitrot, &tail.path, start, buf);
            }
        }
        code
    }
}

unsafe extern "C" fn write(
    file: *mut sqlite3_file,
    data: *const c_void,
    bytes: c_int,
    offset: sqlite3_int64,
) -> c_int {
    // SAFETY: SQLite holds the file and data valid for this call. Delegate with
    // precisely the same file pointer and arguments when the operation passes.
    unsafe {
        let tail = &*tail(file);
        let mut state = lock(&tail.disk);
        if state.power_loss_active {
            return ffi::SQLITE_OK;
        }
        let is_wal_path = state.wal_path.as_ref() == Some(&tail.path)
            || tail
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("-wal"));
        let skip_wal_only_torn = state.wal_torn_only
            && !is_wal_path
            && matches!(state.armed, Some(DiskFault::TornWrite));
        let torn_seed = state.torn_write_seed;
        let (bytes, target_offset, injected_error, is_torn) = if skip_wal_only_torn {
            (bytes, offset, None, false)
        } else {
            match fault(&tail.disk, &mut state, VfsOp::Write) {
                // Write a torn partial prefix before returning the injected error.
                Some((DiskFault::TornWrite, code)) if bytes > 1 => {
                    let prefix = deterministic_torn_prefix(
                        bytes as usize,
                        offset.max(0) as usize,
                        torn_seed,
                    ) as c_int;
                    (prefix, offset, Some(code), true)
                }
                // PhantomWrite: silently drop the write while returning SQLITE_OK.
                Some((DiskFault::PhantomWrite, _)) => return ffi::SQLITE_OK,
                // MisdirectPage: redirect the write to an adjacent 4KiB page offset.
                Some((DiskFault::MisdirectPage, _)) if offset >= 0 => (
                    bytes,
                    misdirect_offset(offset as usize) as sqlite3_int64,
                    None,
                    false,
                ),
                Some((_, code)) => return code,
                None => (bytes, offset, None, false),
            }
        };
        let Some(parent_write) = (*tail.original).xWrite else {
            return injected_error.unwrap_or(ffi::SQLITE_IOERR_WRITE);
        };
        if bytes > 0 && target_offset >= 0 {
            let start = target_offset as usize;
            clear_bitrot_in_range(
                &mut state.silent_bitrot,
                &tail.path,
                start,
                start.saturating_add(bytes as usize),
            );
        }
        let mut image = state.images.get_mut(&tail.path);
        if let Some(image) = image.as_deref_mut() {
            image.before_mutation(&tail.path);
        }
        let code = parent_write(file, data, bytes, target_offset);
        if let Some(image) = image {
            image.after_mutation(&tail.path, code);
            if (image.can_track_incrementally() || image.is_wal) && bytes > 0 && target_offset >= 0
            {
                let written = std::slice::from_raw_parts(data.cast::<u8>(), bytes as usize);
                image.write(target_offset as usize, written);
            }
        }
        if is_torn && is_wal_path && bytes > 0 && target_offset >= 0 {
            let written = std::slice::from_raw_parts(data.cast::<u8>(), bytes as usize);
            let header = if target_offset >= 32 {
                std::fs::read(&tail.path)
                    .ok()
                    .and_then(|b| b.get(..32).and_then(|s| <[u8; 32]>::try_from(s).ok()))
            } else {
                None
            };
            state.torn_wal_write = Some((
                tail.path.clone(),
                target_offset as usize,
                written.to_vec(),
                header,
            ));
        }
        injected_error.unwrap_or(code)
    }
}

unsafe extern "C" fn truncate_file(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    unsafe {
        let tail = &*tail(file);
        let mut state = lock(&tail.disk);
        if state.power_loss_active {
            return ffi::SQLITE_OK;
        }
        let Some(truncate_fn) = (*tail.original).xTruncate else {
            return ffi::SQLITE_OK;
        };
        let mut image = state.images.get_mut(&tail.path);
        if let Some(image) = image.as_deref_mut() {
            image.before_mutation(&tail.path);
        }
        let code = truncate_fn(file, size);
        if let Some(image) = image {
            // The parent can round up a truncate to its configured chunk size.
            image.after_mutation(&tail.path, code);
            image.record_file_size();
        }
        if code == ffi::SQLITE_OK
            && state
                .torn_wal_write
                .as_ref()
                .is_some_and(|(p, _, _, _)| p == &tail.path)
        {
            state.torn_wal_write = None;
        }
        code
    }
}

unsafe extern "C" fn file_control(file: *mut sqlite3_file, op: c_int, arg: *mut c_void) -> c_int {
    unsafe {
        let tail = &*tail(file);
        let Some(control) = (*tail.original).xFileControl else {
            return ffi::SQLITE_NOTFOUND;
        };
        if op != ffi::SQLITE_FCNTL_SIZE_HINT {
            return control(file, op, arg);
        }
        // With chunked allocation, a size hint can extend the file without xWrite/xTruncate.
        let mut state = lock(&tail.disk);
        if state.power_loss_active {
            return ffi::SQLITE_OK;
        }
        let mut image = state.images.get_mut(&tail.path);
        if let Some(image) = image.as_deref_mut() {
            image.before_mutation(&tail.path);
        }
        let code = control(file, op, arg);
        if let Some(image) = image {
            image.after_mutation(&tail.path, code);
            image.record_file_size();
        }
        code
    }
}

unsafe extern "C" fn sync(file: *mut sqlite3_file, _flags: c_int) -> c_int {
    // SAFETY: as for xWrite, SQLite keeps the opened file and methods alive.
    unsafe {
        let tail = &*tail(file);
        let mut state = lock(&tail.disk);
        if state.power_loss_active {
            return ffi::SQLITE_OK;
        }
        if let Some((_, code)) = fault(&tail.disk, &mut state, VfsOp::Sync) {
            return code;
        }
        // Power loss restores this image, so durability here requires no host fsync.
        if (*tail.original).xSync.is_none() {
            return ffi::SQLITE_IOERR_FSYNC;
        }
        if let Some(image) = state.images.get_mut(&tail.path) {
            image.observe_disk(FileMeta::read(&tail.path));
            let needs_snapshot = !image.can_track_incrementally();
            if let Err(code) = image.sync(|| snapshot_file(file, &*tail.original)) {
                return code;
            }
            if needs_snapshot {
                image.last_disk_meta = FileMeta::read(&tail.path);
            }
        }
        if state
            .torn_wal_write
            .as_ref()
            .is_some_and(|(p, _, _, _)| p == &tail.path)
        {
            state.torn_wal_write = None;
        }
        ffi::SQLITE_OK
    }
}

unsafe fn snapshot_file(
    file: *mut sqlite3_file,
    methods: &sqlite3_io_methods,
) -> Result<Vec<u8>, c_int> {
    let file_size = methods.xFileSize.ok_or(ffi::SQLITE_IOERR_FSTAT)?;
    let read = methods.xRead.ok_or(ffi::SQLITE_IOERR_READ)?;
    let mut size = 0;
    // SAFETY: The VFS callback supplies the live parent file allocation and its I/O methods.
    let code = unsafe { file_size(file, &mut size) };
    if code != ffi::SQLITE_OK {
        return Err(code);
    }
    let len = usize::try_from(size).map_err(|_| ffi::SQLITE_IOERR_FSTAT)?;
    let mut snapshot = Vec::<u8>::new();
    snapshot
        .try_reserve_exact(len)
        .map_err(|_| ffi::SQLITE_NOMEM)?;
    snapshot.resize(len, 0);
    let mut offset = 0;
    // A separate descriptor closed here could release the pager's POSIX locks.
    for chunk in snapshot.chunks_mut(1024 * 1024) {
        // SAFETY: The chunk provides the requested number of writable bytes and the
        // offset is within the size reported by the same live SQLite handle.
        let code = unsafe {
            read(
                file,
                chunk.as_mut_ptr().cast(),
                chunk.len() as c_int,
                offset,
            )
        };
        if code != ffi::SQLITE_OK {
            return Err(code);
        }
        offset += chunk.len() as sqlite3_int64;
    }
    Ok(snapshot)
}

unsafe extern "C" fn lock_file(file: *mut sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let tail = &*tail(file);
        if level > ffi::SQLITE_LOCK_NONE {
            if let Some((_, code)) = fault(&tail.disk, &mut lock(&tail.disk), VfsOp::Lock) {
                return code;
            }
        }
        (*tail.original)
            .xLock
            .map_or(ffi::SQLITE_OK, |lock_fn| lock_fn(file, level))
    }
}

unsafe extern "C" fn shm_lock(
    file: *mut sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    unsafe {
        let tail = &*tail(file);
        if (flags & ffi::SQLITE_SHM_LOCK) != 0 && (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0 {
            if let Some((_, code)) = fault(&tail.disk, &mut lock(&tail.disk), VfsOp::Lock) {
                return code;
            }
        }
        (*tail.original)
            .xShmLock
            .map_or(ffi::SQLITE_OK, |shm_fn| shm_fn(file, offset, n, flags))
    }
}

#[repr(C)]
struct MemFileHandle {
    base: sqlite3_file,
    disk: Arc<Mutex<DiskState>>,
    path: PathBuf,
    is_wal: bool,
    is_main_db: bool,
    is_main_db_rw: bool,
    delete_on_close: bool,
    lock_level: c_int,
    shm_shared_mask: u8,
    shm_excl_mask: u8,
    shm_mapped: bool,
}

static MEM_IO_METHODS: sqlite3_io_methods = sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(mem_close),
    xRead: Some(mem_read),
    xWrite: Some(mem_write),
    xTruncate: Some(mem_truncate),
    xSync: Some(mem_sync),
    xFileSize: Some(mem_file_size),
    xLock: Some(mem_lock),
    xUnlock: Some(mem_unlock),
    xCheckReservedLock: Some(mem_check_reserved_lock),
    xFileControl: Some(mem_file_control),
    xSectorSize: Some(mem_sector_size),
    xDeviceCharacteristics: Some(mem_device_characteristics),
    xShmMap: Some(mem_shm_map),
    xShmLock: Some(mem_shm_lock),
    xShmBarrier: Some(mem_shm_barrier),
    xShmUnmap: Some(mem_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

fn register_mem_vfs() -> Result<(), String> {
    unsafe {
        let mut vfs = Box::new(sqlite3_vfs {
            iVersion: 2,
            szOsFile: c_int::try_from(size_of::<MemFileHandle>()).map_err(|e| e.to_string())?,
            mxPathname: 1024,
            pNext: ptr::null_mut(),
            zName: c"fiber-dst-mem".as_ptr(),
            pAppData: ptr::null_mut(),
            xOpen: Some(mem_open),
            xDelete: Some(mem_delete),
            xAccess: Some(mem_access),
            xFullPathname: Some(mem_full_pathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(randomness),
            xSleep: Some(sleep_virtual),
            xCurrentTime: Some(current_time),
            xGetLastError: Some(mem_get_last_error),
            xCurrentTimeInt64: Some(current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        });
        let result = ffi::sqlite3_vfs_register(&mut *vfs, 0);
        if result != ffi::SQLITE_OK {
            return Err(format!(
                "SQLite in-memory VFS registration failed ({result})"
            ));
        }
        Box::leak(vfs);
        Ok(())
    }
}

unsafe extern "C" fn mem_get_last_error(_: *mut sqlite3_vfs, _: c_int, _: *mut c_char) -> c_int {
    0
}

unsafe extern "C" fn mem_full_pathname(
    _: *mut sqlite3_vfs,
    filename: *const c_char,
    n_out: c_int,
    out: *mut c_char,
) -> c_int {
    if filename.is_null() || out.is_null() || n_out <= 0 {
        return ffi::SQLITE_CANTOPEN;
    }
    let name = unsafe { CStr::from_ptr(filename) }.to_bytes();
    let path = Path::new(std::str::from_utf8(name).unwrap_or(""));
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let bytes = resolved.to_string_lossy().as_bytes().to_vec();
    if bytes.len() + 1 > n_out as usize {
        return ffi::SQLITE_CANTOPEN;
    }
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast::<u8>(), bytes.len());
        *out.add(bytes.len()) = 0;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_access(
    _: *mut sqlite3_vfs,
    filename: *const c_char,
    _flags: c_int,
    res_out: *mut c_int,
) -> c_int {
    if res_out.is_null() {
        return ffi::SQLITE_IOERR_ACCESS;
    }
    unsafe {
        *res_out = 0;
    }
    if filename.is_null() {
        return ffi::SQLITE_OK;
    }
    let name = unsafe { CStr::from_ptr(filename) }.to_string_lossy();
    if name.is_empty() {
        return ffi::SQLITE_OK;
    }
    let file_path = PathBuf::from(name.as_ref());
    if let Some(disk) = lookup_disk_for_path(&file_path) {
        let state = lock(&disk);
        let exists = state.mem_files.contains_key(&file_path);
        unsafe {
            *res_out = c_int::from(exists);
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_delete(
    _: *mut sqlite3_vfs,
    filename: *const c_char,
    _sync_dir: c_int,
) -> c_int {
    if filename.is_null() {
        return ffi::SQLITE_OK;
    }
    let name = unsafe { CStr::from_ptr(filename) }.to_string_lossy();
    if name.is_empty() {
        return ffi::SQLITE_OK;
    }
    let file_path = PathBuf::from(name.as_ref());
    if let Some(disk) = lookup_disk_for_path(&file_path) {
        let mut state = lock(&disk);
        if state.power_loss_active {
            return ffi::SQLITE_OK;
        }
        let DiskState {
            mem_files,
            retired_shm_regions,
            active_shm_handles,
            torn_wal_write,
            ..
        } = &mut *state;
        if let Some(mut removed) = mem_files.remove(&file_path) {
            retired_shm_regions.append(&mut removed.shm_regions);
            if *active_shm_handles == 0 {
                retired_shm_regions.clear();
            }
        }
        if torn_wal_write
            .as_ref()
            .is_some_and(|(p, _, _, _)| p == &file_path)
        {
            *torn_wal_write = None;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_open(
    _: *mut sqlite3_vfs,
    filename: sqlite3_filename,
    file: *mut sqlite3_file,
    flags: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let is_persistent_file = (flags
        & (ffi::SQLITE_OPEN_MAIN_DB | ffi::SQLITE_OPEN_WAL | ffi::SQLITE_OPEN_MAIN_JOURNAL))
        != 0;
    let is_main_db = (flags & ffi::SQLITE_OPEN_MAIN_DB) != 0;
    let delete_on_close = (flags & ffi::SQLITE_OPEN_DELETEONCLOSE) != 0;

    let name = if filename.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(filename) }
            .to_string_lossy()
            .into_owned()
    };

    let (disk, file_path, is_wal, delete_on_close) = if name.is_empty() {
        let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        let temp_disk = Arc::new(Mutex::new(DiskState {
            in_memory: true,
            ..DiskState::default()
        }));
        (
            temp_disk,
            PathBuf::from(format!("/__fiber_dst_mem_tmp_{id}")),
            false,
            true,
        )
    } else {
        let file_path = PathBuf::from(&name);
        let Some(disk) = lookup_disk_for_path(&file_path) else {
            if is_persistent_file {
                return ffi::SQLITE_CANTOPEN;
            }
            let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
            let temp_disk = Arc::new(Mutex::new(DiskState {
                in_memory: true,
                ..DiskState::default()
            }));
            let is_wal = (flags & ffi::SQLITE_OPEN_WAL) != 0 || name.ends_with("-wal");
            let mut state = lock(&temp_disk);
            state.mem_files.insert(
                PathBuf::from(format!("/__fiber_dst_mem_tmp_{id}")),
                MemFile {
                    is_wal,
                    synced: (!is_wal).then(Vec::new),
                    ..MemFile::default()
                },
            );
            drop(state);
            unsafe {
                let handle = file.cast::<MemFileHandle>();
                handle.write(MemFileHandle {
                    base: sqlite3_file {
                        pMethods: &MEM_IO_METHODS,
                    },
                    disk: temp_disk,
                    path: PathBuf::from(format!("/__fiber_dst_mem_tmp_{id}")),
                    is_wal,
                    is_main_db,
                    is_main_db_rw: false,
                    delete_on_close: true,
                    lock_level: ffi::SQLITE_LOCK_NONE,
                    shm_shared_mask: 0,
                    shm_excl_mask: 0,
                    shm_mapped: false,
                });
                if !out_flags.is_null() {
                    *out_flags = flags;
                }
            }
            return ffi::SQLITE_OK;
        };
        let is_wal = (flags & ffi::SQLITE_OPEN_WAL) != 0 || name.ends_with("-wal");
        (disk, file_path, is_wal, delete_on_close)
    };

    let is_main_db_rw = is_main_db && (flags & ffi::SQLITE_OPEN_READWRITE) != 0 && !delete_on_close;
    {
        let mut state = lock(&disk);
        if is_main_db_rw && state.enforce_exclusive_writer && state.active_rw_handles > 0 {
            return ffi::SQLITE_BUSY;
        }
        let create = (flags & ffi::SQLITE_OPEN_CREATE) != 0;
        if !state.mem_files.contains_key(&file_path) {
            if !create {
                return ffi::SQLITE_CANTOPEN;
            }
            state.mem_files.insert(
                file_path.clone(),
                MemFile {
                    is_wal,
                    synced: (!is_wal).then(Vec::new),
                    ..MemFile::default()
                },
            );
        }
        if is_wal {
            state.wal_path = Some(file_path.clone());
        }
        if is_main_db_rw {
            state.active_rw_handles = state.active_rw_handles.saturating_add(1);
        }
    }

    unsafe {
        let handle = file.cast::<MemFileHandle>();
        handle.write(MemFileHandle {
            base: sqlite3_file {
                pMethods: &MEM_IO_METHODS,
            },
            disk,
            path: file_path,
            is_wal,
            is_main_db,
            is_main_db_rw,
            delete_on_close,
            lock_level: ffi::SQLITE_LOCK_NONE,
            shm_shared_mask: 0,
            shm_excl_mask: 0,
            shm_mapped: false,
        });
        if !out_flags.is_null() {
            *out_flags = flags;
        }
    }
    ffi::SQLITE_OK
}

fn release_handle_locks(
    lock_level: &mut c_int,
    shm_shared_mask: &mut u8,
    shm_excl_mask: &mut u8,
    file: &mut MemFile,
) {
    if *lock_level >= ffi::SQLITE_LOCK_SHARED {
        file.shared_locks = file.shared_locks.saturating_sub(1);
    }
    if *lock_level >= ffi::SQLITE_LOCK_RESERVED {
        file.reserved_locked = false;
    }
    if *lock_level >= ffi::SQLITE_LOCK_PENDING {
        file.pending_locked = false;
    }
    if *lock_level >= ffi::SQLITE_LOCK_EXCLUSIVE {
        file.exclusive_locked = false;
    }
    *lock_level = ffi::SQLITE_LOCK_NONE;

    for slot in 0..8usize {
        let bit = 1u8 << slot;
        if (*shm_excl_mask & bit) != 0 {
            if file.shm_locks[slot] == -1 {
                file.shm_locks[slot] = 0;
            }
            *shm_excl_mask &= !bit;
        }
        if (*shm_shared_mask & bit) != 0 {
            if file.shm_locks[slot] > 0 {
                file.shm_locks[slot] -= 1;
            }
            *shm_shared_mask &= !bit;
        }
    }
}

unsafe extern "C" fn mem_close(file: *mut sqlite3_file) -> c_int {
    unsafe {
        let handle = &mut *file.cast::<MemFileHandle>();
        {
            let mut state = lock(&handle.disk);
            let DiskState {
                mem_files,
                retired_shm_regions,
                active_shm_handles,
                active_rw_handles,
                power_loss_active,
                ..
            } = &mut *state;
            if let Some(mem_file) = mem_files.get_mut(&handle.path) {
                release_handle_locks(
                    &mut handle.lock_level,
                    &mut handle.shm_shared_mask,
                    &mut handle.shm_excl_mask,
                    mem_file,
                );
            }
            if handle.shm_mapped {
                handle.shm_mapped = false;
                *active_shm_handles = active_shm_handles.saturating_sub(1);
            }
            if handle.delete_on_close && !*power_loss_active {
                if let Some(mut removed) = mem_files.remove(&handle.path) {
                    retired_shm_regions.append(&mut removed.shm_regions);
                }
            }
            if *active_shm_handles == 0 {
                retired_shm_regions.clear();
            }
            if handle.is_main_db_rw {
                *active_rw_handles = active_rw_handles.saturating_sub(1);
            }
        }
        ptr::drop_in_place(file.cast::<MemFileHandle>());
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_read(
    file: *mut sqlite3_file,
    data: *mut c_void,
    bytes: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if bytes <= 0 {
        return ffi::SQLITE_OK;
    }
    if offset < 0 || data.is_null() {
        return ffi::SQLITE_IOERR_READ;
    }
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    let bitrot_armed =
        matches!(state.armed, Some(DiskFault::SilentBitrot)) && !faults_suppressed_for_driver();
    if !bitrot_armed {
        if let Some((_, code)) = fault(&handle.disk, &mut state, VfsOp::Read) {
            return code;
        }
    }
    let amt = bytes as usize;
    let start = offset as usize;
    let dst = unsafe { std::slice::from_raw_parts_mut(data.cast::<u8>(), amt) };
    let Some(mem_file) = state.mem_files.get(&handle.path) else {
        dst.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    };
    if start >= mem_file.data.len() {
        dst.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    let available = mem_file.data.len() - start;
    if available >= amt {
        dst.copy_from_slice(&mem_file.data[start..start + amt]);
        if bitrot_armed {
            let bitrot_seed = state.bitrot_seed;
            if let Some((DiskFault::SilentBitrot, _)) = fault(&handle.disk, &mut state, VfsOp::Read)
            {
                let (rel_idx, mask) = deterministic_bitrot_coord(start, dst, bitrot_seed);
                state
                    .silent_bitrot
                    .insert((handle.path.clone(), start + rel_idx), mask);
            }
        }
        apply_persistent_bitrot(&state.silent_bitrot, &handle.path, start, dst);
        ffi::SQLITE_OK
    } else {
        dst[..available].copy_from_slice(&mem_file.data[start..start + available]);
        apply_persistent_bitrot(
            &state.silent_bitrot,
            &handle.path,
            start,
            &mut dst[..available],
        );
        dst[available..].fill(0);
        ffi::SQLITE_IOERR_SHORT_READ
    }
}

unsafe extern "C" fn mem_write(
    file: *mut sqlite3_file,
    data: *const c_void,
    bytes: c_int,
    offset: sqlite3_int64,
) -> c_int {
    if bytes <= 0 {
        return ffi::SQLITE_OK;
    }
    if offset < 0 || data.is_null() {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if state.power_loss_active {
        return ffi::SQLITE_OK;
    }
    let skip_wal_only_torn =
        state.wal_torn_only && !handle.is_wal && matches!(state.armed, Some(DiskFault::TornWrite));
    let torn_seed = state.torn_write_seed;
    let (write_len, start, injected_error, is_torn) = if skip_wal_only_torn {
        (bytes as usize, offset as usize, None, false)
    } else {
        match fault(&handle.disk, &mut state, VfsOp::Write) {
            Some((DiskFault::TornWrite, code)) if bytes > 1 => {
                let prefix = deterministic_torn_prefix(bytes as usize, offset as usize, torn_seed);
                (prefix, offset as usize, Some(code), true)
            }
            Some((DiskFault::PhantomWrite, _)) => return ffi::SQLITE_OK,
            Some((DiskFault::MisdirectPage, _)) => (
                bytes as usize,
                misdirect_offset(offset as usize),
                None,
                false,
            ),
            Some((_, code)) => return code,
            None => (bytes as usize, offset as usize, None, false),
        }
    };
    let end = start + write_len;
    clear_bitrot_in_range(&mut state.silent_bitrot, &handle.path, start, end);
    let src = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), write_len) };
    let is_wal = handle.is_wal;
    if is_torn && is_wal && write_len > 0 {
        let header = if start >= 32 {
            state
                .mem_files
                .get(&handle.path)
                .and_then(|f| f.data.get(..32))
                .and_then(|s| <[u8; 32]>::try_from(s).ok())
        } else {
            None
        };
        state.torn_wal_write = Some((handle.path.clone(), start, src.to_vec(), header));
    }
    let mem_file = state
        .mem_files
        .entry(handle.path.clone())
        .or_insert_with(|| MemFile {
            is_wal,
            synced: (!is_wal).then(Vec::new),
            ..MemFile::default()
        });
    if mem_file.data.len() < end {
        mem_file.data.resize(end, 0);
    }
    mem_file.data[start..end].copy_from_slice(src);
    mem_file
        .dirty
        .push(MemDirtyOp::Write { offset: start, end });
    injected_error.unwrap_or(ffi::SQLITE_OK)
}

unsafe extern "C" fn mem_truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    if size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if state.power_loss_active {
        return ffi::SQLITE_OK;
    }
    if let Some(mem_file) = state.mem_files.get_mut(&handle.path) {
        let new_len = size as usize;
        mem_file.data.resize(new_len, 0);
        mem_file.dirty.push(MemDirtyOp::Truncate(new_len));
    }
    if state
        .torn_wal_write
        .as_ref()
        .is_some_and(|(p, _, _, _)| p == &handle.path)
    {
        state.torn_wal_write = None;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_sync(file: *mut sqlite3_file, _flags: c_int) -> c_int {
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if state.power_loss_active {
        return ffi::SQLITE_OK;
    }
    if let Some((_, code)) = fault(&handle.disk, &mut state, VfsOp::Sync) {
        return code;
    }
    if let Some(mem_file) = state.mem_files.get_mut(&handle.path) {
        mem_file.sync_incremental();
    }
    if state
        .torn_wal_write
        .as_ref()
        .is_some_and(|(p, _, _, _)| p == &handle.path)
    {
        state.torn_wal_write = None;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_file_size(file: *mut sqlite3_file, out_size: *mut sqlite3_int64) -> c_int {
    if out_size.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let state = lock(&handle.disk);
    let len = state
        .mem_files
        .get(&handle.path)
        .map_or(0, |f| f.data.len() as sqlite3_int64);
    unsafe {
        *out_size = len;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_lock(file: *mut sqlite3_file, level: c_int) -> c_int {
    let handle = unsafe { &mut *file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if level > ffi::SQLITE_LOCK_NONE {
        if let Some((_, code)) = fault(&handle.disk, &mut state, VfsOp::Lock) {
            return code;
        }
    }
    if handle.lock_level >= level {
        return ffi::SQLITE_OK;
    }
    let Some(mem_file) = state.mem_files.get_mut(&handle.path) else {
        return ffi::SQLITE_IOERR_LOCK;
    };
    if level == ffi::SQLITE_LOCK_SHARED {
        if mem_file.pending_locked || mem_file.exclusive_locked {
            return ffi::SQLITE_BUSY;
        }
        mem_file.shared_locks = mem_file.shared_locks.saturating_add(1);
        handle.lock_level = ffi::SQLITE_LOCK_SHARED;
        return ffi::SQLITE_OK;
    }
    if level == ffi::SQLITE_LOCK_RESERVED {
        if mem_file.reserved_locked || mem_file.exclusive_locked {
            return ffi::SQLITE_BUSY;
        }
        mem_file.reserved_locked = true;
        handle.lock_level = ffi::SQLITE_LOCK_RESERVED;
        return ffi::SQLITE_OK;
    }
    if level == ffi::SQLITE_LOCK_PENDING {
        if mem_file.pending_locked && handle.lock_level < ffi::SQLITE_LOCK_PENDING {
            return ffi::SQLITE_BUSY;
        }
        mem_file.pending_locked = true;
        handle.lock_level = ffi::SQLITE_LOCK_PENDING;
        return ffi::SQLITE_OK;
    }
    if level == ffi::SQLITE_LOCK_EXCLUSIVE {
        let other_readers = mem_file
            .shared_locks
            .saturating_sub(u32::from(handle.lock_level >= ffi::SQLITE_LOCK_SHARED));
        if other_readers > 0
            || (mem_file.exclusive_locked && handle.lock_level < ffi::SQLITE_LOCK_EXCLUSIVE)
        {
            if handle.lock_level < ffi::SQLITE_LOCK_PENDING {
                mem_file.pending_locked = true;
                handle.lock_level = ffi::SQLITE_LOCK_PENDING;
            }
            return ffi::SQLITE_BUSY;
        }
        mem_file.pending_locked = true;
        mem_file.exclusive_locked = true;
        handle.lock_level = ffi::SQLITE_LOCK_EXCLUSIVE;
        return ffi::SQLITE_OK;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_unlock(file: *mut sqlite3_file, level: c_int) -> c_int {
    let handle = unsafe { &mut *file.cast::<MemFileHandle>() };
    if handle.lock_level <= level {
        return ffi::SQLITE_OK;
    }
    let mut state = lock(&handle.disk);
    if let Some(mem_file) = state.mem_files.get_mut(&handle.path) {
        if handle.lock_level >= ffi::SQLITE_LOCK_EXCLUSIVE && level < ffi::SQLITE_LOCK_EXCLUSIVE {
            mem_file.exclusive_locked = false;
        }
        if handle.lock_level >= ffi::SQLITE_LOCK_PENDING && level < ffi::SQLITE_LOCK_PENDING {
            mem_file.pending_locked = false;
        }
        if handle.lock_level >= ffi::SQLITE_LOCK_RESERVED && level < ffi::SQLITE_LOCK_RESERVED {
            mem_file.reserved_locked = false;
        }
        if handle.lock_level >= ffi::SQLITE_LOCK_SHARED && level < ffi::SQLITE_LOCK_SHARED {
            mem_file.shared_locks = mem_file.shared_locks.saturating_sub(1);
        }
    }
    handle.lock_level = level;
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_check_reserved_lock(
    file: *mut sqlite3_file,
    out_res: *mut c_int,
) -> c_int {
    if out_res.is_null() {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    let handle = unsafe { &*file.cast::<MemFileHandle>() };
    let state = lock(&handle.disk);
    let reserved = state
        .mem_files
        .get(&handle.path)
        .is_some_and(|f| f.reserved_locked || f.pending_locked || f.exclusive_locked);
    unsafe {
        *out_res = c_int::from(reserved);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_file_control(
    file: *mut sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    match op {
        ffi::SQLITE_FCNTL_SIZE_HINT => {
            if !arg.is_null() {
                let hint = unsafe { *(arg.cast::<sqlite3_int64>()) };
                if hint > 0 {
                    let handle = unsafe { &*file.cast::<MemFileHandle>() };
                    let mut state = lock(&handle.disk);
                    if !state.power_loss_active {
                        if let Some(mem_file) = state.mem_files.get_mut(&handle.path) {
                            let target = hint as usize;
                            if mem_file.data.capacity() < target {
                                mem_file.data.reserve(target - mem_file.data.len());
                            }
                        }
                    }
                }
            }
            ffi::SQLITE_OK
        }
        ffi::SQLITE_FCNTL_CHUNK_SIZE | ffi::SQLITE_FCNTL_PERSIST_WAL => ffi::SQLITE_OK,
        ffi::SQLITE_FCNTL_POWERSAFE_OVERWRITE => {
            if !arg.is_null() {
                let val = unsafe { &mut *(arg.cast::<c_int>()) };
                if *val < 0 {
                    *val = 1;
                }
            }
            ffi::SQLITE_OK
        }
        _ => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn mem_sector_size(_: *mut sqlite3_file) -> c_int {
    4096
}

unsafe extern "C" fn mem_device_characteristics(_: *mut sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_POWERSAFE_OVERWRITE | ffi::SQLITE_IOCAP_UNDELETABLE_WHEN_OPEN
}

unsafe extern "C" fn mem_shm_map(
    file: *mut sqlite3_file,
    i_pg: c_int,
    pgsz: c_int,
    is_write: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    if pp.is_null() || i_pg < 0 || pgsz <= 0 {
        return ffi::SQLITE_IOERR_SHMMAP;
    }
    let handle = unsafe { &mut *file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if !handle.shm_mapped {
        handle.shm_mapped = true;
        state.active_shm_handles = state.active_shm_handles.saturating_add(1);
    }
    let Some(mem_file) = state.mem_files.get_mut(&handle.path) else {
        unsafe {
            *pp = ptr::null_mut();
        }
        return ffi::SQLITE_IOERR_SHMMAP;
    };
    let idx = i_pg as usize;
    if idx >= mem_file.shm_regions.len() {
        if is_write == 0 {
            unsafe {
                *pp = ptr::null_mut();
            }
            return ffi::SQLITE_OK;
        }
        let region_size = pgsz as usize;
        while mem_file.shm_regions.len() <= idx {
            mem_file
                .shm_regions
                .push(vec![0u8; region_size].into_boxed_slice());
        }
    }
    unsafe {
        *pp = mem_file.shm_regions[idx].as_mut_ptr().cast::<c_void>();
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_shm_lock(
    file: *mut sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    if offset < 0 || n <= 0 || (offset + n) as usize > 8 {
        return ffi::SQLITE_IOERR_SHMLOCK;
    }
    let handle = unsafe { &mut *file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    if (flags & ffi::SQLITE_SHM_LOCK) != 0 && (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0 {
        if let Some((_, code)) = fault(&handle.disk, &mut state, VfsOp::Lock) {
            return code;
        }
    }
    let Some(mem_file) = state.mem_files.get_mut(&handle.path) else {
        return ffi::SQLITE_IOERR_SHMLOCK;
    };
    let start = offset as usize;
    let end = (offset + n) as usize;
    if (flags & ffi::SQLITE_SHM_UNLOCK) != 0 {
        for slot in start..end {
            let bit = 1u8 << slot;
            if (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0 {
                if (handle.shm_excl_mask & bit) != 0 {
                    mem_file.shm_locks[slot] = 0;
                    handle.shm_excl_mask &= !bit;
                }
            } else if (handle.shm_shared_mask & bit) != 0 {
                mem_file.shm_locks[slot] = mem_file.shm_locks[slot].saturating_sub(1);
                handle.shm_shared_mask &= !bit;
            }
        }
        return ffi::SQLITE_OK;
    }
    if (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0 {
        for slot in start..end {
            if mem_file.shm_locks[slot] != 0 {
                return ffi::SQLITE_BUSY;
            }
        }
        for slot in start..end {
            mem_file.shm_locks[slot] = -1;
            handle.shm_excl_mask |= 1u8 << slot;
        }
    } else {
        for slot in start..end {
            if mem_file.shm_locks[slot] < 0 {
                return ffi::SQLITE_BUSY;
            }
        }
        for slot in start..end {
            mem_file.shm_locks[slot] += 1;
            handle.shm_shared_mask |= 1u8 << slot;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_shm_barrier(_: *mut sqlite3_file) {
    std::sync::atomic::fence(Ordering::SeqCst);
}

unsafe extern "C" fn mem_shm_unmap(file: *mut sqlite3_file, delete_flag: c_int) -> c_int {
    let handle = unsafe { &mut *file.cast::<MemFileHandle>() };
    let mut state = lock(&handle.disk);
    let DiskState {
        mem_files,
        retired_shm_regions,
        active_shm_handles,
        power_loss_active,
        ..
    } = &mut *state;
    let power_loss_active = *power_loss_active;
    if handle.shm_mapped {
        handle.shm_mapped = false;
        *active_shm_handles = active_shm_handles.saturating_sub(1);
    }
    if let Some(mem_file) = mem_files.get_mut(&handle.path) {
        for slot in 0..8usize {
            let bit = 1u8 << slot;
            if (handle.shm_excl_mask & bit) != 0 {
                if mem_file.shm_locks[slot] == -1 {
                    mem_file.shm_locks[slot] = 0;
                }
                handle.shm_excl_mask &= !bit;
            }
            if (handle.shm_shared_mask & bit) != 0 {
                if mem_file.shm_locks[slot] > 0 {
                    mem_file.shm_locks[slot] -= 1;
                }
                handle.shm_shared_mask &= !bit;
            }
        }
        if delete_flag != 0 && !power_loss_active {
            retired_shm_regions.append(&mut mem_file.shm_regions);
            mem_file.shm_locks = [0; 8];
        }
    }
    if *active_shm_handles == 0 {
        retired_shm_regions.clear();
    }
    ffi::SQLITE_OK
}

#[cfg(test)]
mod tests {
    use fiber_store::{BatchWriter, StorageBackend, Store};
    use rusqlite::{Connection, OpenFlags};

    use super::{ffi, BatchTarget, DiskFault, SimulatedDisk, VFS_NAME};

    #[test]
    fn simulated_sqlite_fault_matches_both_operations_in_one_batch() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"old/key", b"original");
        store.put(b"old/sibling", b"sibling");
        disk.arm_batch(
            DiskFault::WriteIo,
            BatchTarget {
                put_prefix: Some(b"new/".to_vec()),
                delete_prefix: Some(b"old/".to_vec()),
            },
        );
        store.put(b"new/direct", b"direct");
        let mut delete_only = store.batch();
        delete_only.delete(b"old/sibling");
        delete_only.commit();
        let mut put_only = store.batch();
        put_only.put(b"new/sibling", b"sibling");
        put_only.commit();
        assert_eq!(disk.hit(), None);
        let mut moving = store.batch();
        moving.delete(b"old/key");
        moving.put(b"new/key", b"moved");
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| moving.commit())).is_err()
        );
        assert_eq!(disk.hit(), Some(DiskFault::WriteIo));
        drop(store);
        let store = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            store.get(b"old/key").as_deref(),
            Some(b"original".as_slice())
        );
        assert_eq!(store.get(b"new/key"), None);
        assert_eq!(store.get(b"old/sibling"), None);
        assert_eq!(
            store.get(b"new/direct").as_deref(),
            Some(b"direct".as_slice())
        );
        assert_eq!(
            store.get(b"new/sibling").as_deref(),
            Some(b"sibling".as_slice())
        );
    }

    #[test]
    fn simulated_sqlite_fault_skips_n_batches_before_failing_next_commit() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);

        // Let the first batch (e.g. removing a hold record) commit durably, then fail the
        // second batch (e.g. persisting updated channel state) atomically.
        disk.arm_after_batches(DiskFault::WriteIo, 1);
        let mut first = store.batch();
        first.put(b"step/1", b"committed");
        first.commit();
        assert_eq!(disk.hit(), None);

        let mut second = store.batch();
        second.put(b"step/2", b"rolled-back");
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| second.commit())).is_err()
        );
        assert_eq!(disk.hit(), Some(DiskFault::WriteIo));

        drop(store);
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            reopened.get(b"step/1").as_deref(),
            Some(b"committed".as_slice())
        );
        assert_eq!(reopened.get(b"step/2"), None);
    }

    #[test]
    fn simulated_sqlite_faults_are_node_local_and_batches_are_atomic() {
        for (fault, expected) in [
            (DiskFault::WriteIo, ffi::SQLITE_IOERR_WRITE),
            (DiskFault::DiskFull, ffi::SQLITE_FULL),
            (DiskFault::SyncIo, ffi::SQLITE_IOERR_FSYNC),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let a_dir = temp.path().join("a");
            let b_dir = temp.path().join("b");
            let a_disk = SimulatedDisk::new(&a_dir).unwrap();
            let b_disk = SimulatedDisk::new(&b_dir).unwrap();
            assert_eq!(super::vfs_for(&a_dir).unwrap().unwrap().0, VFS_NAME);
            let open = |path: &std::path::Path| {
                Connection::open_with_flags_and_vfs(
                    path.join("data.sqlite"),
                    OpenFlags::default(),
                    VFS_NAME,
                )
                .unwrap()
            };
            let mut a = open(&a_dir);
            let b = open(&b_dir);
            for node in [&a, &b] {
                node.execute_batch(
                    "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
                     CREATE TABLE first_value (value INTEGER);
                     CREATE TABLE second_value (value INTEGER);
                     INSERT INTO first_value VALUES (0);
                     INSERT INTO second_value VALUES (0);",
                )
                .unwrap();
            }
            a_disk.arm(fault);
            b.execute("UPDATE first_value SET value=1", []).unwrap();
            assert_eq!(a_disk.hit(), None);
            assert_eq!(b_disk.hit(), None);
            let transaction = a.transaction().unwrap();
            transaction
                .execute("UPDATE first_value SET value=1", [])
                .unwrap();
            transaction
                .execute("UPDATE second_value SET value=1", [])
                .unwrap();
            let error = transaction.commit().unwrap_err();
            assert_eq!(error.sqlite_error().unwrap().extended_code, expected);
            assert_eq!(a_disk.hit(), Some(fault));
            drop(a);
            a_disk.clear();
            let a = open(&a_dir);
            let values: (i64, i64) = a
                .query_row(
                    "SELECT first_value.value, second_value.value FROM first_value, second_value",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert!(
                matches!(values, (0, 0) | (1, 1)),
                "partial commit: {values:?}"
            );
        }
    }

    #[test]
    fn torn_write_read_lock_unregistered_fail_closed_and_wal_power_loss() {
        // 1. Fail-closed open on an unregistered directory using VFS_NAME.
        let unregistered = tempfile::tempdir().unwrap();
        let _ensure_vfs = SimulatedDisk::new(tempfile::tempdir().unwrap().path()).unwrap();
        assert!(
            Connection::open_with_flags_and_vfs(
                unregistered.path().join("data.sqlite"),
                OpenFlags::default(),
                VFS_NAME,
            )
            .is_err(),
            "opening a persistent DB in an unregistered directory must fail closed"
        );

        // 2. TornWrite preserves atomicity and SQLite integrity on reopen.
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"k/1", b"v1");
        disk.arm(DiskFault::TornWrite);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut batch = store.batch();
            batch.put(b"k/1", b"v2");
            batch.put(b"k/2", b"v2");
            batch.commit();
        }))
        .is_err());
        assert_eq!(disk.hit(), Some(DiskFault::TornWrite));
        drop(store);
        disk.clear();
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(reopened.get(b"k/1").as_deref(), Some(b"v1".as_slice()));
        assert_eq!(reopened.get(b"k/2"), None);

        // 3. Single-key put matches prefix batch target, and ReadIo/Busy/Locked fire cleanly.
        disk.arm_batch(
            DiskFault::WriteIo,
            BatchTarget {
                put_prefix: Some(b"single/".to_vec()),
                delete_prefix: None,
            },
        );
        reopened.put(b"other/a", b"ok");
        assert_eq!(disk.hit(), None);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reopened.put(b"single/a", b"boom");
        }))
        .is_err());
        assert_eq!(disk.hit(), Some(DiskFault::WriteIo));
        drop(reopened);
        disk.clear();

        for (fault, expected) in [
            (DiskFault::ReadIo, ffi::SQLITE_IOERR_READ),
            (DiskFault::Busy, ffi::SQLITE_BUSY),
            (DiskFault::Locked, ffi::SQLITE_LOCKED),
        ] {
            let conn = Connection::open_with_flags_and_vfs(
                temp.path().join("data.sqlite"),
                OpenFlags::default(),
                VFS_NAME,
            )
            .unwrap();
            conn.busy_timeout(std::time::Duration::ZERO).unwrap();
            let _ = conn.execute_batch("PRAGMA cache_size = 0;");
            disk.arm(fault);
            let err = if fault == DiskFault::ReadIo {
                conn.query_row("SELECT count(*) FROM kv_store", [], |r| r.get::<_, i64>(0))
                    .unwrap_err()
            } else {
                conn.execute("INSERT OR REPLACE INTO kv_store VALUES (X'aa', X'bb')", [])
                    .unwrap_err()
            };
            assert_eq!(err.sqlite_error().unwrap().extended_code, expected);
            assert_eq!(disk.hit(), Some(fault));
            disk.clear();
        }

        // 4. WAL power-loss discard: synchronous=FULL survives intact; synchronous=NORMAL drops
        // unsynced tail cleanly while keeping database readable and integrity-valid.
        let full_dir = tempfile::tempdir().unwrap();
        let full_disk = SimulatedDisk::new(full_dir.path()).unwrap();
        let mut full_store = Store::open_db(full_dir.path()).unwrap();
        full_store.set_sync_writes(true);
        full_store.put(b"durable", b"yes");
        drop(full_store);
        assert_eq!(full_disk.discard_unsynced_wal().unwrap(), 0);
        let reopened_full = Store::open_db(full_dir.path()).unwrap();
        assert_eq!(
            reopened_full.get(b"durable").as_deref(),
            Some(b"yes".as_slice())
        );

        let normal_dir = tempfile::tempdir().unwrap();
        let normal_disk = SimulatedDisk::new(normal_dir.path()).unwrap();
        let normal_store = Store::open_db(normal_dir.path()).unwrap();
        assert!(!normal_store.sync_writes());
        normal_store.put(b"unsynced", b"maybe-lost");
        // Simulate hard power loss before close (do not checkpoint cleanly first).
        let discarded = normal_disk.discard_unsynced_wal().unwrap();
        drop(normal_store);
        assert!(
            discarded > 0,
            "expected unsynced WAL bytes under synchronous=NORMAL"
        );
        let reopened_normal = Store::open_db(normal_dir.path()).unwrap();
        assert_eq!(reopened_normal.get(b"unsynced"), None);
        drop(reopened_normal);

        // 5. Power-loss WAL wrap-around under synchronous=NORMAL: after a checkpoint resets
        // WAL writes back to offset 0, unsynced overwritten frames MUST still be rolled back
        // via begin_power_loss -> drop -> complete_power_loss without graceful close checkpointing.
        let wrap_dir = tempfile::tempdir().unwrap();
        let wrap_disk = SimulatedDisk::new(wrap_dir.path()).unwrap();
        let mut wrap_store = Store::open_db(wrap_dir.path()).unwrap();
        wrap_store.set_sync_writes(true);
        wrap_store.put(b"wrap/synced", b"durable");
        // Drop to checkpoint cleanly and sync main DB, then reopen under synchronous=NORMAL.
        drop(wrap_store);
        let wrap_store = Store::open_db(wrap_dir.path()).unwrap();
        assert!(!wrap_store.sync_writes());
        for i in 0..8u8 {
            wrap_store.put([b'w', i], [i; 512]);
        }
        let (wal_existed, pre_dirty) = wrap_disk.begin_power_loss().unwrap();
        assert!(wal_existed, "expected active WAL before power-loss drop");
        assert!(
            pre_dirty > 0,
            "expected dirty unsynced bytes before power-loss drop"
        );
        drop(wrap_store);
        let (_, discarded_wrap) = wrap_disk.complete_power_loss().unwrap();
        assert!(discarded_wrap > 0);
        let reopened_wrap = Store::open_db(wrap_dir.path()).unwrap();
        assert_eq!(
            reopened_wrap.get(b"wrap/synced").as_deref(),
            Some(b"durable".as_slice())
        );
        assert_eq!(reopened_wrap.get([b'w', 7]), None);
    }

    #[test]
    fn nth_sync_fault_fires_deterministically_stays_latched_and_resets_counters() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);

        // Counters increment during open/schema init and reset cleanly via `reset_counters()`.
        assert!(disk.write_count() > 0);
        assert!(disk.sync_count() > 0);
        disk.reset_counters();
        assert_eq!(disk.write_count(), 0);
        assert_eq!(disk.sync_count(), 0);

        // Measure exact sync count for one put.
        store.put(b"nth_sync/base", b"v0");
        let syncs_per_put = disk.sync_count();
        assert!(syncs_per_put >= 1, "expected at least 1 xSync per put");

        // Reset and arm to fail on the exact sync of the second put (after first put succeeds).
        disk.reset_counters();
        disk.arm_fail_on_sync(syncs_per_put + 1, DiskFault::SyncIo);

        store.put(b"nth_sync/1", b"durable");
        assert_eq!(disk.sync_count(), syncs_per_put);
        assert_eq!(disk.hit(), None);

        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.put(b"nth_sync/2", b"must-fail");
        }))
        .is_err());
        assert_eq!(disk.hit(), Some(DiskFault::SyncIo));
        assert_eq!(disk.fatal_hit(), Some(DiskFault::SyncIo));

        // Disk must stay faulted for subsequent writes/syncs until `clear()` on restart
        // (open a fresh SQLite connection so Store's poisoned mutex doesn't short-circuit).
        let hits_before = disk.total_fault_hits();
        let conn = Connection::open_with_flags_and_vfs(
            temp.path().join("data.sqlite"),
            OpenFlags::default(),
            VFS_NAME,
        )
        .unwrap();
        let err = conn
            .execute("INSERT OR REPLACE INTO kv_store VALUES (X'01', X'02')", [])
            .unwrap_err();
        assert_eq!(
            err.sqlite_error().unwrap().extended_code,
            ffi::SQLITE_IOERR_WRITE
        );
        assert!(disk.total_fault_hits() > hits_before);
        drop(conn);

        // Simulate abrupt power loss right at the failed N-th xSync so unsynced WAL frames
        // written for `nth_sync/2` are discarded back to the last completed xSync (`nth_sync/1`).
        let _ = disk.begin_power_loss().unwrap();
        drop(store);
        let (_, discarded) = disk.complete_power_loss().unwrap();
        assert!(
            discarded > 0,
            "expected unsynced WAL frames from failed N-th xSync to be discarded on power loss"
        );
        disk.clear();
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            reopened.get(b"nth_sync/1").as_deref(),
            Some(b"durable".as_slice())
        );
        assert_eq!(reopened.get(b"nth_sync/2"), None);
        assert_eq!(reopened.get(b"\x01"), None);
    }

    #[test]
    fn nth_write_fault_fires_on_exact_write_boundary_and_stays_latched() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);

        disk.reset_counters();
        store.put(b"nth_write/base", b"v0");
        let writes_per_put = disk.write_count();
        assert!(writes_per_put >= 1, "expected at least 1 xWrite per put");

        // Allow the first put's `writes_per_put` writes to succeed, then fail on the very first
        // write of the second put.
        disk.reset_counters();
        disk.arm_fail_on_write(writes_per_put + 1, DiskFault::WriteIo);

        store.put(b"nth_write/1", b"durable");
        assert_eq!(disk.write_count(), writes_per_put);
        assert_eq!(disk.hit(), None);

        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store.put(b"nth_write/2", b"must-fail");
        }))
        .is_err());
        assert_eq!(disk.hit(), Some(DiskFault::WriteIo));
        assert_eq!(disk.write_count(), writes_per_put + 1);

        // Stays latched until clear() (verified on a fresh SQLite connection).
        let hits_before = disk.total_fault_hits();
        let conn = Connection::open_with_flags_and_vfs(
            temp.path().join("data.sqlite"),
            OpenFlags::default(),
            VFS_NAME,
        )
        .unwrap();
        let err = conn
            .execute("INSERT OR REPLACE INTO kv_store VALUES (X'03', X'04')", [])
            .unwrap_err();
        assert_eq!(
            err.sqlite_error().unwrap().extended_code,
            ffi::SQLITE_IOERR_WRITE
        );
        assert!(disk.total_fault_hits() > hits_before);
        drop(conn);

        drop(store);
        disk.clear();
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            reopened.get(b"nth_write/1").as_deref(),
            Some(b"durable".as_slice())
        );
        assert_eq!(reopened.get(b"nth_write/2"), None);
        assert_eq!(reopened.get(b"\x03"), None);
    }

    #[test]
    fn in_memory_vfs_preserves_wal_faults_power_loss_and_zero_os_db_files() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        assert_eq!(
            super::vfs_for(temp.path()).unwrap().unwrap().0,
            super::VFS_MEM_NAME
        );

        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"mem/k1", b"v1");

        // Zero OS SQLite files should be created on host disk.
        let db_path = temp.path().join("data.sqlite");
        assert!(
            !db_path.exists(),
            "in-memory VFS must not create data.sqlite on host OS disk"
        );
        assert!(super::db_exists(&db_path));

        // Read-only connection helper reads live committed data from in-memory VFS.
        {
            let ro = super::open_readonly_connection(&db_path).unwrap();
            let count: i64 = ro
                .query_row("SELECT count(*) FROM kv_store", [], |r| r.get(0))
                .unwrap();
            assert!(count >= 1);
        }

        // TornWrite preserves atomicity in RAM.
        disk.arm(DiskFault::TornWrite);
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut batch = store.batch();
            batch.put(b"mem/k1", b"v2");
            batch.put(b"mem/k2", b"v2");
            batch.commit();
        }))
        .is_err());
        assert_eq!(disk.hit(), Some(DiskFault::TornWrite));
        drop(store);
        disk.clear();

        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(reopened.get(b"mem/k1").as_deref(), Some(b"v1".as_slice()));
        assert_eq!(reopened.get(b"mem/k2"), None);

        // Power loss under synchronous=NORMAL discards unsynced WAL frames in RAM.
        assert!(!reopened.sync_writes());
        for i in 0..6u8 {
            reopened.put([b'm', i], [i; 256]);
        }
        let (wal_existed, dirty) = disk.begin_power_loss().unwrap();
        assert!(
            wal_existed,
            "expected active in-memory WAL before power loss"
        );
        assert!(
            dirty > 0,
            "expected unsynced in-memory bytes before power loss"
        );
        drop(reopened);
        let (_, discarded) = disk.complete_power_loss().unwrap();
        assert!(discarded > 0);

        let after_crash = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            after_crash.get(b"mem/k1").as_deref(),
            Some(b"v1".as_slice())
        );
        assert_eq!(after_crash.get([b'm', 5]), None);
    }

    #[test]
    fn driver_fault_guard_prevents_read_ops_self_pollution() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        let store = Store::open_db(temp.path()).unwrap();
        store.put(b"k1", b"v1");
        let db_path = temp.path().join("data.sqlite");

        let before = disk.read_ops();
        {
            let _guard = super::DriverFaultGuard::new();
            let conn = super::open_readonly_connection(&db_path).unwrap();
            let count: i64 = conn
                .query_row("SELECT count(*) FROM kv_store", [], |row| row.get(0))
                .unwrap();
            assert!(count >= 1);
        }
        assert_eq!(
            disk.read_ops(),
            before,
            "oracle readonly inspection under DriverFaultGuard must not increment read_ops"
        );
    }

    #[test]
    fn mem_vfs_tracks_active_rw_handles_and_enforces_exclusive_writer() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        assert_eq!(disk.active_rw_handles(), 0);
        assert!(disk.assert_exclusive_restore_safe().is_ok());

        let store = Store::open_db(temp.path()).unwrap();
        store.put(b"k1", b"v1");
        assert_eq!(disk.active_rw_handles(), 1);
        assert!(
            disk.assert_exclusive_restore_safe().is_err(),
            "restore safety check must reject while a live RW handle is open"
        );

        // Under exclusive-writer enforcement, a concurrent RW open fails closed while
        // read-only inspection still succeeds and preserves the live store's data.
        disk.set_enforce_exclusive_writer(true);
        assert!(
            Store::open_db(temp.path()).is_err(),
            "concurrent RW open under exclusive-writer lock must fail closed"
        );
        let db_path = temp.path().join("data.sqlite");
        let ro = super::open_readonly_connection(&db_path).unwrap();
        let count: i64 = ro
            .query_row("SELECT count(*) FROM kv_store", [], |row| row.get(0))
            .unwrap();
        assert!(count >= 1);
        drop(ro);
        assert_eq!(store.get(b"k1").as_deref(), Some(b"v1".as_slice()));

        // Closing the live store releases the handle so offline restore / reopen succeeds.
        drop(store);
        assert_eq!(disk.active_rw_handles(), 0);
        assert!(disk.assert_exclusive_restore_safe().is_ok());
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(reopened.get(b"k1").as_deref(), Some(b"v1".as_slice()));
    }

    #[test]
    fn disk_vfs_tracks_active_rw_handles_and_enforces_exclusive_writer() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new(temp.path()).unwrap();
        assert_eq!(disk.active_rw_handles(), 0);
        assert!(disk.assert_exclusive_restore_safe().is_ok());

        let store = Store::open_db(temp.path()).unwrap();
        store.put(b"dk1", b"dv1");
        assert_eq!(disk.active_rw_handles(), 1);
        assert!(disk.assert_exclusive_restore_safe().is_err());

        disk.set_enforce_exclusive_writer(true);
        assert!(
            Store::open_db(temp.path()).is_err(),
            "concurrent disk-backed RW open under exclusive-writer lock must fail closed"
        );
        drop(store);
        assert_eq!(disk.active_rw_handles(), 0);
        assert!(disk.assert_exclusive_restore_safe().is_ok());
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(reopened.get(b"dk1").as_deref(), Some(b"dv1".as_slice()));
    }

    #[test]
    fn reordered_dirty_power_loss_persists_partial_subset_and_recovers_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"base/k0", b"durable-v0");

        // Switch to synchronous=NORMAL so multiple writes accumulate in MemFile::dirty before fsync.
        store.set_sync_writes(false);
        for i in 0..8u8 {
            store.put([b'd', i], [i.wrapping_add(1); 512]);
        }
        assert!(
            disk.has_unsynced_dirty_bytes(),
            "unsynced writes must set has_unsynced_dirty_bytes() for write-biased crash targeting"
        );
        let (wal_existed, dirty) = disk.begin_power_loss().unwrap();
        assert!(wal_existed && dirty > 0);
        drop(store);
        let (_, _, reordered) = disk.complete_power_loss_reordered(4242).unwrap();
        assert!(
            reordered > 0,
            "reordered power loss must persist a non-empty subset of pre-fsync dirty slices"
        );
        disk.clear();

        // SQLite WAL recovery must cleanly open the database, preserve the durable base key,
        // and pass `PRAGMA integrity_check`.
        let reopened = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            reopened.get(b"base/k0").as_deref(),
            Some(b"durable-v0".as_slice())
        );
        let db_path = temp.path().join("data.sqlite");
        let ro = super::open_readonly_connection(&db_path).unwrap();
        let check: String = ro
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
    }

    #[test]
    fn silent_bitrot_persists_across_retries_and_causes_fail_closed_or_wal_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        {
            let mut store = Store::open_db(temp.path()).unwrap();
            store.set_sync_writes(true);
            for i in 0..32u8 {
                store.put([b'r', i], [i ^ 0x5A; 256]);
            }
        }
        // Snapshot clean disk, then arm SilentBitrot on a fresh connection reading the main DB.
        let clean_snap = disk.snapshot_disk().unwrap();
        let db_path = temp.path().join("data.sqlite");
        disk.arm(DiskFault::SilentBitrot);
        // Open and run PRAGMA integrity_check through the VFS so SQLite reads main DB pages.
        let corrupt_or_detected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let conn = rusqlite::Connection::open_with_flags_and_vfs(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
                super::VFS_MEM_NAME,
            )?;
            let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            // Reading a second time MUST still observe the same persistent bitrot (retry does not heal).
            let check2: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            Ok::<(String, String), rusqlite::Error>((check, check2))
        }));
        assert_eq!(disk.hit(), Some(DiskFault::SilentBitrot));
        assert_ne!(disk.hit_fault_mask() & DiskFault::SilentBitrot.bit(), 0);
        match corrupt_or_detected {
            Ok(Ok((c1, c2))) => {
                // If SQLite read a page whose flipped bit hit free space, both reads must at least
                // be deterministic; if it hit btree/header structure, integrity_check != "ok".
                assert_eq!(c1, c2, "SilentBitrot must be persistent across retries");
            }
            Ok(Err(err)) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("malformed")
                        || msg.contains("not a database")
                        || msg.contains("corrupt"),
                    "unexpected non-corrupt error on SilentBitrot: {msg}"
                );
            }
            Err(_) => {}
        }
        disk.clear();
        disk.restore_disk_snapshot(&clean_snap).unwrap();
        let restored = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            restored.get([b'r', 17]).as_deref(),
            Some([17 ^ 0x5A; 256].as_slice())
        );
    }

    #[test]
    fn phantom_write_misdirect_page_and_disk_snapshot_rollback() {
        let temp = tempfile::tempdir().unwrap();
        let disk = SimulatedDisk::new_in_memory(temp.path()).unwrap();
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"snap/k1", b"state-v1");
        drop(store);

        let snap_v1 = disk.snapshot_disk().unwrap();
        assert!(snap_v1.file_count() >= 1);

        // Advance to v2, verify live handle blocks rollback, then close and roll back to v1.
        let mut store = Store::open_db(temp.path()).unwrap();
        store.set_sync_writes(true);
        store.put(b"snap/k1", b"state-v2");
        store.put(b"snap/k2", b"only-in-v2");
        assert!(
            disk.restore_disk_snapshot(&snap_v1).is_err(),
            "restore_disk_snapshot must reject while a live RW handle is open"
        );
        drop(store);

        disk.restore_disk_snapshot(&snap_v1).unwrap();
        let rolled_back = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            rolled_back.get(b"snap/k1").as_deref(),
            Some(b"state-v1".as_slice())
        );
        assert_eq!(rolled_back.get(b"snap/k2"), None);

        // PhantomWrite: silently drops xWrite while returning SQLITE_OK and records fatal fault hit.
        disk.arm(DiskFault::PhantomWrite);
        rolled_back.put(b"phantom/k", b"lost-value");
        assert_eq!(disk.hit(), Some(DiskFault::PhantomWrite));
        assert_eq!(disk.fatal_hit(), Some(DiskFault::PhantomWrite));
        drop(rolled_back);
        disk.clear();

        // Restore clean snapshot and verify MisdirectPage fires cleanly and records fatal fault hit.
        disk.restore_disk_snapshot(&snap_v1).unwrap();
        let mut store2 = Store::open_db(temp.path()).unwrap();
        store2.set_sync_writes(true);
        disk.arm(DiskFault::MisdirectPage);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            store2.put(b"misdirect/k", [0xAB; 512]);
        }));
        assert_eq!(disk.hit(), Some(DiskFault::MisdirectPage));
        assert_eq!(disk.fatal_hit(), Some(DiskFault::MisdirectPage));
        drop(store2);
        disk.clear();
        disk.restore_disk_snapshot(&snap_v1).unwrap();
        let verified = Store::open_db(temp.path()).unwrap();
        assert_eq!(
            verified.get(b"snap/k1").as_deref(),
            Some(b"state-v1".as_slice())
        );
    }
}
