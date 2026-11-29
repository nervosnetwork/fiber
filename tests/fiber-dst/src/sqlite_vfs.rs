//! VFS fault injection for real SQLite connections opened by Fiber DST.

use std::any::Any;
use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::mem::{align_of, size_of};
use std::os::raw::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, Weak};

use fiber_store::simulation::{register_vfs_resolver, BatchCommitHook, VfsBinding};
use rusqlite::ffi::{
    self, sqlite3_file, sqlite3_filename, sqlite3_int64, sqlite3_io_methods, sqlite3_vfs,
};

const VFS_NAME: &str = "fiber-dst";
type DiskRegistry = HashMap<PathBuf, Weak<Mutex<DiskState>>>;
static DISKS: LazyLock<Mutex<DiskRegistry>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static VFS: OnceLock<Result<Vfs, String>> = OnceLock::new();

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
}

/// Select a batch by the key prefixes it puts and deletes. Supplied conditions must all match.
#[derive(Clone, Debug)]
pub struct BatchTarget {
    /// Require a put with this prefix, when supplied.
    pub put_prefix: Option<Vec<u8>>,
    /// Require a delete with this prefix, when supplied.
    pub delete_prefix: Option<Vec<u8>>,
}

#[derive(Default)]
struct DiskState {
    armed: Option<DiskFault>,
    batch: Option<BatchTarget>,
    skip_batches: u64,
    skip_syncs: u64,
    hit: Option<DiskFault>,
    total_fault_hits: u64,
    write_ops: u64,
    read_ops: u64,
    batch_commits: u64,
    sync_ops: u64,
    wal_path: Option<PathBuf>,
    last_synced_wal_len: u64,
}

thread_local! {
    // SQLite calls the VFS synchronously. Other threads or connections must not
    // inherit the scope of the selected transaction.
    static ACTIVE_BATCH: Cell<*const Mutex<DiskState>> = const { Cell::new(ptr::null()) };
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
}

/// Fault control associated with one simulated node's database directory.
#[derive(Clone)]
pub struct SimulatedDisk(Arc<DiskRegistration>);

struct DiskRegistration {
    path: PathBuf,
    state: Arc<Mutex<DiskState>>,
}

impl SimulatedDisk {
    /// Register a directory before opening its SQLite databases.
    pub fn new(path: &Path) -> Result<Self, String> {
        register_vfs_resolver(Arc::new(vfs_for));
        std::fs::create_dir_all(path).map_err(|e| e.to_string())?;
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        let state = Arc::new(Mutex::new(DiskState::default()));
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
        state.hit = None;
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
        state.hit = None;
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
        state.hit = None;
    }

    /// Return the fault actually delivered to SQLite since the last `clear()`.
    pub fn hit(&self) -> Option<DiskFault> {
        lock(&self.0.state).hit
    }

    /// Cumulative number of faults actually delivered to SQLite across the entire run.
    pub fn total_fault_hits(&self) -> u64 {
        lock(&self.0.state).total_fault_hits
    }

    /// Total VFS write calls executed on this simulated node's SQLite files.
    pub fn write_ops(&self) -> u64 {
        lock(&self.0.state).write_ops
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

    /// Clear the pending fault and receipt before restarting a node.
    pub fn clear(&self) {
        let mut state = lock(&self.0.state);
        state.armed = None;
        state.batch = None;
        state.skip_batches = 0;
        state.skip_syncs = 0;
        state.hit = None;
    }

    /// Simulate an abrupt power-loss crash by discarding all `-wal` bytes written since the last
    /// completed `xSync` on the WAL file and removing the `-shm` index before reopening.
    /// Returns the number of unsynced WAL bytes discarded.
    pub fn discard_unsynced_wal(&self) -> Result<u64, String> {
        let (wal_path, synced_len) = {
            let state = lock(&self.0.state);
            let wal = state
                .wal_path
                .clone()
                .unwrap_or_else(|| self.0.path.join("data.sqlite-wal"));
            (wal, state.last_synced_wal_len)
        };
        let shm_path = self.0.path.join("data.sqlite-shm");
        if shm_path.exists() {
            let _ = std::fs::remove_file(&shm_path);
        }
        if !wal_path.exists() {
            return Ok(0);
        }
        let current_len = std::fs::metadata(&wal_path)
            .map_err(|e| e.to_string())?
            .len();
        if current_len <= synced_len {
            return Ok(0);
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .map_err(|e| e.to_string())?;
        file.set_len(synced_len).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
        Ok(current_len - synced_len)
    }
}

impl Drop for DiskRegistration {
    fn drop(&mut self) {
        lock(&DISKS).remove(&self.path);
    }
}

fn lock<T>(value: &Mutex<T>) -> MutexGuard<'_, T> {
    value.lock().unwrap_or_else(|error| error.into_inner())
}

fn vfs_for(path: &Path) -> Result<Option<VfsBinding>, String> {
    let disks = lock(&DISKS);
    if disks.is_empty() {
        return Ok(None);
    }
    let path = path.canonicalize().map_err(|e| e.to_string())?;
    let Some(disk) = disks.get(&path).and_then(Weak::upgrade) else {
        return Ok(None);
    };
    drop(disks);
    VFS.get_or_init(register).as_ref().map_err(Clone::clone)?;
    Ok(Some((VFS_NAME, Arc::new(BatchFaults(disk)))))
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
    is_wal: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
        let resolved = if filename.is_null() {
            None
        } else {
            let name = CStr::from_ptr(filename).to_string_lossy();
            if name.is_empty() {
                None
            } else {
                let file_path = PathBuf::from(name.as_ref());
                let canonical_dir = file_path.parent().and_then(|dir| dir.canonicalize().ok());
                let disk = canonical_dir.as_ref().and_then(|dir| {
                    let disks = lock(&DISKS);
                    dir.ancestors()
                        .find_map(|ancestor| disks.get(ancestor).and_then(Weak::upgrade))
                });
                if disk.is_none() && is_persistent_file {
                    return ffi::SQLITE_CANTOPEN;
                }
                disk.map(|disk| {
                    let is_wal = (flags & ffi::SQLITE_OPEN_WAL) != 0 || name.ends_with("-wal");
                    (disk, file_path, is_wal)
                })
            }
        };
        let result = parent_open(parent, filename, file, flags, out);
        if result != ffi::SQLITE_OK || (*file).pMethods.is_null() {
            return result;
        }
        let Some((disk, file_path, is_wal)) = resolved else {
            return result;
        };
        if is_wal {
            let mut state = lock(&disk);
            state.wal_path = Some(file_path.clone());
            if let Ok(meta) = std::fs::metadata(&file_path) {
                if state.last_synced_wal_len == 0 || meta.len() < state.last_synced_wal_len {
                    state.last_synced_wal_len = meta.len();
                }
            }
        }
        let original = (*file).pMethods;
        let mut methods = *original;
        methods.xClose = Some(close);
        methods.xRead = Some(read);
        methods.xWrite = Some(write);
        methods.xSync = Some(sync);
        methods.xLock = Some(lock_file);
        if (*original).xShmLock.is_some() {
            methods.xShmLock = Some(shm_lock);
        }
        let tail = file.cast::<u8>().add(vfs.tail_offset).cast::<FileTail>();
        tail.write(FileTail {
            methods,
            original,
            disk,
            path: file_path,
            is_wal,
        });
        (*file).pMethods = ptr::addr_of!((*tail).methods);
        result
    }
}

fn fault(disk: &Mutex<DiskState>, op: VfsOp) -> Option<(DiskFault, c_int)> {
    let mut state = lock(disk);
    match op {
        VfsOp::Sync => state.sync_ops = state.sync_ops.saturating_add(1),
        VfsOp::Write => state.write_ops = state.write_ops.saturating_add(1),
        VfsOp::Read => state.read_ops = state.read_ops.saturating_add(1),
        VfsOp::Lock => {}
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
        (DiskFault::SyncIo, VfsOp::Sync) => ffi::SQLITE_IOERR_FSYNC,
        (DiskFault::ReadIo, VfsOp::Read) => ffi::SQLITE_IOERR_READ,
        (DiskFault::Busy, VfsOp::Lock) => ffi::SQLITE_BUSY,
        (DiskFault::Locked, VfsOp::Lock) => ffi::SQLITE_LOCKED,
        _ => return None,
    };
    state.armed = None;
    state.batch = None;
    state.skip_batches = 0;
    state.skip_syncs = 0;
    state.hit = Some(plan);
    state.total_fault_hits = state.total_fault_hits.saturating_add(1);
    Some((plan, result))
}

unsafe fn tail(file: *mut sqlite3_file) -> *mut FileTail {
    // SAFETY: these callbacks are installed only on a live FileTail and its
    // first repr(C) field is the methods table referenced by pMethods.
    unsafe { (*file).pMethods.cast_mut().cast::<FileTail>() }
}

unsafe extern "C" fn close(file: *mut sqlite3_file) -> c_int {
    // SAFETY: xClose is called once for an opened file. Restore the parent's
    // methods before dropping the tail and passing the still-live file back.
    unsafe {
        let tail = tail(file);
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
        if let Some((_, code)) = fault(&tail.disk, VfsOp::Read) {
            return code;
        }
        (*tail.original)
            .xRead
            .map_or(ffi::SQLITE_IOERR_READ, |read| {
                read(file, data, bytes, offset)
            })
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
        if let Some((plan, code)) = fault(&tail.disk, VfsOp::Write) {
            if plan == DiskFault::TornWrite && bytes > 1 {
                if let Some(parent_write) = (*tail.original).xWrite {
                    // Persist a torn half-page/half-frame prefix before returning the I/O error.
                    let _ = parent_write(file, data, bytes / 2, offset);
                }
            }
            return code;
        }
        (*tail.original)
            .xWrite
            .map_or(ffi::SQLITE_IOERR_WRITE, |write| {
                write(file, data, bytes, offset)
            })
    }
}

unsafe extern "C" fn sync(file: *mut sqlite3_file, flags: c_int) -> c_int {
    // SAFETY: as for xWrite, SQLite keeps the opened file and methods alive.
    unsafe {
        let tail = &*tail(file);
        if let Some((_, code)) = fault(&tail.disk, VfsOp::Sync) {
            return code;
        }
        let code = (*tail.original)
            .xSync
            .map_or(ffi::SQLITE_IOERR_FSYNC, |sync| sync(file, flags));
        if code == ffi::SQLITE_OK && tail.is_wal {
            if let Ok(meta) = std::fs::metadata(&tail.path) {
                let mut state = lock(&tail.disk);
                state.wal_path = Some(tail.path.clone());
                state.last_synced_wal_len = meta.len();
            }
        }
        code
    }
}

unsafe extern "C" fn lock_file(file: *mut sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let tail = &*tail(file);
        if level > ffi::SQLITE_LOCK_NONE {
            if let Some((_, code)) = fault(&tail.disk, VfsOp::Lock) {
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
            if let Some((_, code)) = fault(&tail.disk, VfsOp::Lock) {
                return code;
            }
        }
        (*tail.original)
            .xShmLock
            .map_or(ffi::SQLITE_OK, |shm_fn| shm_fn(file, offset, n, flags))
    }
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
    }
}
