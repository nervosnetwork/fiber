//! Fast in-memory SQLite WAL VFS for `fiber-fuzz`, avoiding host ext4 `fsync()` overhead while
//! preserving 100% real SQLite WAL recovery semantics and adding deterministic torn-WAL /
//! power-loss injection for stateful storage fuzzing.

use std::any::Any;
use std::collections::BTreeMap;
use std::ffi::CStr;
use std::mem::size_of;
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{fence, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};

use fiber_store::simulation::{register_vfs_resolver, BatchCommitHook};
use rusqlite::ffi::{
    self, sqlite3_file, sqlite3_filename, sqlite3_int64, sqlite3_io_methods, sqlite3_vfs,
};

use crate::prng::SimPrng;

const VFS_NAME: &str = "fiber-fuzz-mem";
const UNIX_EPOCH_JULIAN_MS: i64 = 210_866_760_000_000;

type DiskRegistry = BTreeMap<PathBuf, Weak<Mutex<DiskState>>>;
static DISKS: LazyLock<Mutex<DiskRegistry>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));
static VFS_INIT: OnceLock<Result<(), String>> = OnceLock::new();
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_RAND_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct MemFile {
    data: Vec<u8>,
    synced: Vec<u8>,
    shm_regions: Vec<Box<[u8]>>,
    shm_locks: [i32; 8],
}

#[derive(Default)]
struct DiskState {
    files: BTreeMap<PathBuf, MemFile>,
    retired_shm: Vec<Box<[u8]>>,
    active_shm_handles: usize,
    power_loss_active: bool,
    sync_count: u64,
    write_count: u64,
}

impl DiskState {
    fn retire_all_shm(&mut self) {
        for file in self.files.values_mut() {
            self.retired_shm.append(&mut file.shm_regions);
            file.shm_locks = [0; 8];
        }
        if self.active_shm_handles == 0 {
            self.retired_shm.clear();
        }
    }
}

#[derive(Debug)]
struct NoopBatchHook;

impl BatchCommitHook for NoopBatchHook {
    fn enter_batch(
        &self,
        _has_put_prefix: &dyn Fn(&[u8]) -> bool,
        _has_delete_prefix: &dyn Fn(&[u8]) -> bool,
    ) -> Option<Box<dyn Any>> {
        None
    }
}

/// Handle to an isolated in-memory SQLite disk mounted at `root`.
pub struct MemDisk {
    root: PathBuf,
    state: Arc<Mutex<DiskState>>,
}

impl MemDisk {
    /// Mount a fresh in-memory SQLite disk at `root`, registering the VFS resolver once.
    pub fn mount(root: &Path) -> Self {
        ensure_registered();
        let canonical = canonical_root(root);
        let state = Arc::new(Mutex::new(DiskState::default()));
        let mut reg = DISKS.lock().unwrap_or_else(|e| e.into_inner());
        reg.insert(canonical.clone(), Arc::downgrade(&state));
        Self {
            root: canonical,
            state,
        }
    }

    /// Enter power-loss mode before dropping an open `Store`: all subsequent close-time
    /// writes, truncates, syncs, and `-wal` deletes become no-ops so the uncheckpointed
    /// `-wal` file survives `drop(store)` intact (just like a sudden power cut).
    pub fn begin_power_loss(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.power_loss_active = true;
    }

    /// Exit power-loss mode after `drop(store)` has released all handles, discarding volatile
    /// `-shm` state (safely retiring SHM buffers if any handle remained mapped).
    pub fn finish_power_loss(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.power_loss_active = false;
        st.retire_all_shm();
    }

    /// Inject a realistic post-commit torn WAL tail (a partial frame appended after the last
    /// valid WAL frame) and retire volatile `-shm` state, simulating a power loss mid-write of
    /// a subsequent transaction. SQLite MUST recover cleanly via WAL checksums with zero lost
    /// committed data.
    pub fn inject_torn_wal_tail(&self, rng: &mut SimPrng) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let wal_key = st
            .files
            .keys()
            .find(|p| p.to_string_lossy().ends_with("-wal"))
            .cloned();
        let Some(wal_key) = wal_key else {
            return false;
        };
        let Some(wal) = st.files.get_mut(&wal_key) else {
            return false;
        };
        if wal.data.len() < 32 {
            return false;
        }
        // Append a deterministic partial frame (1..2048 bytes) that cannot validate its WAL
        // checksum; SQLite must ignore the torn tail and preserve all prior committed frames.
        let tail_len = rng.range_usize(1, 2048);
        let mut tail = vec![0u8; tail_len];
        for b in &mut tail {
            *b = rng.below_u64(256) as u8;
        }
        wal.data.extend_from_slice(&tail);
        wal.synced = wal.data.clone();
        st.retire_all_shm();
        true
    }

    /// Snapshot current disk bytes (all files, including uncheckpointed `-wal` if captured in
    /// power-loss mode or before close) for deterministic rollback / crash testing.
    pub fn snapshot(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.files
            .iter()
            .map(|(k, f)| (k.clone(), f.data.clone()))
            .collect()
    }

    /// Restore a previously taken snapshot, safely retiring any live SHM allocations first so
    /// no raw pointers handed to SQLite can ever become dangling.
    pub fn restore_snapshot(&self, snap: &BTreeMap<PathBuf, Vec<u8>>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.retire_all_shm();
        st.files.clear();
        for (path, bytes) in snap {
            st.files.insert(
                path.clone(),
                MemFile {
                    data: bytes.clone(),
                    synced: bytes.clone(),
                    shm_regions: Vec::new(),
                    shm_locks: [0; 8],
                },
            );
        }
    }

    pub fn sync_count(&self) -> u64 {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).sync_count
    }

    pub fn write_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .write_count
    }
}

impl Drop for MemDisk {
    fn drop(&mut self) {
        let mut reg = DISKS.lock().unwrap_or_else(|e| e.into_inner());
        reg.remove(&self.root);
    }
}

fn canonical_root(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

fn lookup_disk(path: &Path) -> Option<Arc<Mutex<DiskState>>> {
    let reg = DISKS.lock().unwrap_or_else(|e| e.into_inner());
    for anc in path.ancestors() {
        if let Some(weak) = reg.get(anc) {
            if let Some(arc) = weak.upgrade() {
                return Some(arc);
            }
        }
    }
    None
}

fn ensure_registered() {
    let res = VFS_INIT.get_or_init(|| {
        register_mem_vfs()?;
        register_vfs_resolver(Arc::new(|path: &Path| {
            let resolved = canonical_root(path);
            if lookup_disk(&resolved).is_some() {
                Ok(Some((
                    VFS_NAME,
                    Arc::new(NoopBatchHook) as Arc<dyn BatchCommitHook>,
                )))
            } else {
                Ok(None)
            }
        }));
        Ok(())
    });
    if let Err(err) = res {
        panic!("fiber-fuzz mem_vfs registration failed: {err}");
    }
}

#[repr(C)]
struct MemFileHandle {
    base: sqlite3_file,
    disk: Arc<Mutex<DiskState>>,
    path: PathBuf,
    delete_on_close: bool,
    shm_mapped: bool,
    shm_shared_mask: u8,
    shm_excl_mask: u8,
}

fn release_handle_shm_locks(shm_excl_mask: &mut u8, shm_shared_mask: &mut u8, file: &mut MemFile) {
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
            zName: c"fiber-fuzz-mem".as_ptr(),
            pAppData: ptr::null_mut(),
            xOpen: Some(mem_open),
            xDelete: Some(mem_delete),
            xAccess: Some(mem_access),
            xFullPathname: Some(mem_full_pathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(mem_randomness),
            xSleep: Some(mem_sleep),
            xCurrentTime: Some(mem_current_time),
            xGetLastError: Some(mem_get_last_error),
            xCurrentTimeInt64: Some(mem_current_time_int64),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        });
        let rc = ffi::sqlite3_vfs_register(&mut *vfs, 0);
        if rc != ffi::SQLITE_OK {
            return Err(format!("sqlite3_vfs_register failed ({rc})"));
        }
        Box::leak(vfs);
        Ok(())
    }
}

unsafe extern "C" fn mem_get_last_error(_: *mut sqlite3_vfs, _: c_int, _: *mut c_char) -> c_int {
    0
}

unsafe extern "C" fn mem_randomness(
    _: *mut sqlite3_vfs,
    n_byte: c_int,
    z_out: *mut c_char,
) -> c_int {
    if n_byte <= 0 || z_out.is_null() {
        return 0;
    }
    let base = NEXT_RAND_COUNTER.fetch_add(1, Ordering::Relaxed);
    let slice = unsafe { std::slice::from_raw_parts_mut(z_out.cast::<u8>(), n_byte as usize) };
    let mut state = base.wrapping_mul(0x9E37_79B9_7F4A_7C15).wrapping_add(1);
    for b in slice.iter_mut() {
        state = state
            .wrapping_mul(0xBF58_476D_1CE4_E5B9)
            .wrapping_add(0x94D0_49BB_1331_11EB);
        *b = (state >> 56) as u8;
    }
    n_byte
}

unsafe extern "C" fn mem_sleep(_: *mut sqlite3_vfs, microseconds: c_int) -> c_int {
    microseconds.max(0)
}

unsafe extern "C" fn mem_current_time(_: *mut sqlite3_vfs, out: *mut f64) -> c_int {
    if !out.is_null() {
        unsafe {
            *out = (UNIX_EPOCH_JULIAN_MS + 1_700_000_000_000) as f64 / 86_400_000.0;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_current_time_int64(
    _: *mut sqlite3_vfs,
    out: *mut sqlite3_int64,
) -> c_int {
    if !out.is_null() {
        unsafe {
            *out = UNIX_EPOCH_JULIAN_MS + 1_700_000_000_000;
        }
    }
    ffi::SQLITE_OK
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
    let name = unsafe { CStr::from_ptr(filename) }.to_string_lossy();
    let resolved = canonical_root(Path::new(name.as_ref()));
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
    let path = PathBuf::from(unsafe { CStr::from_ptr(filename) }.to_string_lossy().as_ref());
    if let Some(disk) = lookup_disk(&path) {
        let st = disk.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            *res_out = c_int::from(st.files.contains_key(&path));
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
    let path = PathBuf::from(unsafe { CStr::from_ptr(filename) }.to_string_lossy().as_ref());
    if let Some(disk) = lookup_disk(&path) {
        let mut st = disk.lock().unwrap_or_else(|e| e.into_inner());
        if st.power_loss_active {
            return ffi::SQLITE_OK;
        }
        if let Some(mut removed) = st.files.remove(&path) {
            st.retired_shm.append(&mut removed.shm_regions);
            if st.active_shm_handles == 0 {
                st.retired_shm.clear();
            }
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
    let delete_on_close = (flags & ffi::SQLITE_OPEN_DELETEONCLOSE) != 0;
    let name = if filename.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(filename) }
            .to_string_lossy()
            .into_owned()
    };
    let (disk, path, delete_on_close) = if name.is_empty() {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let d = Arc::new(Mutex::new(DiskState::default()));
        let p = PathBuf::from(format!("/__fiber_fuzz_tmp_{id}"));
        d.lock()
            .unwrap_or_else(|e| e.into_inner())
            .files
            .insert(p.clone(), MemFile::default());
        (d, p, true)
    } else {
        let p = PathBuf::from(&name);
        let Some(d) = lookup_disk(&p) else {
            return ffi::SQLITE_CANTOPEN;
        };
        {
            let mut st = d.lock().unwrap_or_else(|e| e.into_inner());
            if !st.files.contains_key(&p) {
                if (flags & ffi::SQLITE_OPEN_CREATE) == 0 {
                    return ffi::SQLITE_CANTOPEN;
                }
                st.files.insert(p.clone(), MemFile::default());
            }
        }
        (d, p, delete_on_close)
    };
    unsafe {
        file.cast::<MemFileHandle>().write(MemFileHandle {
            base: sqlite3_file {
                pMethods: &MEM_IO_METHODS,
            },
            disk,
            path,
            delete_on_close,
            shm_mapped: false,
            shm_shared_mask: 0,
            shm_excl_mask: 0,
        });
        if !out_flags.is_null() {
            *out_flags = flags;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_close(file: *mut sqlite3_file) -> c_int {
    let mut handle = unsafe { ptr::read(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = st.files.get_mut(&handle.path) {
        release_handle_shm_locks(&mut handle.shm_excl_mask, &mut handle.shm_shared_mask, f);
    }
    if handle.shm_mapped {
        st.active_shm_handles = st.active_shm_handles.saturating_sub(1);
    }
    if handle.delete_on_close && !st.power_loss_active {
        if let Some(mut removed) = st.files.remove(&handle.path) {
            st.retired_shm.append(&mut removed.shm_regions);
        }
    }
    if st.active_shm_handles == 0 {
        st.retired_shm.clear();
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_read(
    file: *mut sqlite3_file,
    buf: *mut c_void,
    i_amt: c_int,
    i_ofst: sqlite3_int64,
) -> c_int {
    if i_amt <= 0 {
        return ffi::SQLITE_OK;
    }
    if buf.is_null() || i_ofst < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    let handle = unsafe { &*(file.cast::<MemFileHandle>()) };
    let st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    let Some(f) = st.files.get(&handle.path) else {
        return ffi::SQLITE_IOERR_READ;
    };
    let out = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), i_amt as usize) };
    let off = i_ofst as usize;
    if off >= f.data.len() {
        out.fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    let avail = (f.data.len() - off).min(out.len());
    out[..avail].copy_from_slice(&f.data[off..off + avail]);
    if avail < out.len() {
        out[avail..].fill(0);
        return ffi::SQLITE_IOERR_SHORT_READ;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_write(
    file: *mut sqlite3_file,
    buf: *const c_void,
    i_amt: c_int,
    i_ofst: sqlite3_int64,
) -> c_int {
    if i_amt <= 0 {
        return ffi::SQLITE_OK;
    }
    if buf.is_null() || i_ofst < 0 {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let handle = unsafe { &*(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    if st.power_loss_active {
        return ffi::SQLITE_OK;
    }
    st.write_count = st.write_count.saturating_add(1);
    let Some(f) = st.files.get_mut(&handle.path) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    let src = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), i_amt as usize) };
    let off = i_ofst as usize;
    let end = off.saturating_add(src.len());
    if f.data.len() < end {
        f.data.resize(end, 0);
    }
    f.data[off..end].copy_from_slice(src);
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_truncate(file: *mut sqlite3_file, size: sqlite3_int64) -> c_int {
    if size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let handle = unsafe { &*(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    if st.power_loss_active {
        return ffi::SQLITE_OK;
    }
    if let Some(f) = st.files.get_mut(&handle.path) {
        f.data.truncate(size as usize);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_sync(file: *mut sqlite3_file, _flags: c_int) -> c_int {
    let handle = unsafe { &*(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    if st.power_loss_active {
        return ffi::SQLITE_OK;
    }
    st.sync_count = st.sync_count.saturating_add(1);
    if let Some(f) = st.files.get_mut(&handle.path) {
        f.synced = f.data.clone();
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_file_size(file: *mut sqlite3_file, out: *mut sqlite3_int64) -> c_int {
    let handle = unsafe { &*(file.cast::<MemFileHandle>()) };
    let st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    let len = st.files.get(&handle.path).map_or(0, |f| f.data.len());
    if !out.is_null() {
        unsafe {
            *out = len as sqlite3_int64;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_lock(_: *mut sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_unlock(_: *mut sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_check_reserved_lock(_: *mut sqlite3_file, out: *mut c_int) -> c_int {
    if !out.is_null() {
        unsafe {
            *out = 0;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_file_control(
    _: *mut sqlite3_file,
    _op: c_int,
    _arg: *mut c_void,
) -> c_int {
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn mem_sector_size(_: *mut sqlite3_file) -> c_int {
    4096
}

unsafe extern "C" fn mem_device_characteristics(_: *mut sqlite3_file) -> c_int {
    0
}

unsafe extern "C" fn mem_shm_map(
    file: *mut sqlite3_file,
    i_pg: c_int,
    pgsz: c_int,
    b_extend: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    if i_pg < 0 || pgsz <= 0 || pp.is_null() {
        return ffi::SQLITE_IOERR_SHMMAP;
    }
    let handle = unsafe { &mut *(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    let first_map = !handle.shm_mapped;
    let Some(f) = st.files.get_mut(&handle.path) else {
        return ffi::SQLITE_IOERR_SHMMAP;
    };
    let idx = i_pg as usize;
    if idx >= f.shm_regions.len() {
        if b_extend == 0 {
            unsafe {
                *pp = ptr::null_mut();
            }
            return ffi::SQLITE_OK;
        }
        while f.shm_regions.len() <= idx {
            f.shm_regions.push(vec![0u8; pgsz as usize].into_boxed_slice());
        }
    }
    let ptr_out = f.shm_regions[idx].as_mut_ptr().cast::<c_void>();
    if first_map {
        handle.shm_mapped = true;
        st.active_shm_handles = st.active_shm_handles.saturating_add(1);
    }
    unsafe {
        *pp = ptr_out;
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_shm_lock(
    file: *mut sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    if offset < 0 || n <= 0 || offset + n > 8 {
        return ffi::SQLITE_IOERR_SHMLOCK;
    }
    let handle = unsafe { &mut *(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    let Some(f) = st.files.get_mut(&handle.path) else {
        return ffi::SQLITE_IOERR_SHMLOCK;
    };
    let lock_op = (flags & ffi::SQLITE_SHM_LOCK) != 0;
    let excl = (flags & ffi::SQLITE_SHM_EXCLUSIVE) != 0;
    for slot in (offset as usize)..((offset + n) as usize) {
        if lock_op {
            if excl {
                if f.shm_locks[slot] != 0 {
                    return ffi::SQLITE_BUSY;
                }
            } else if f.shm_locks[slot] < 0 {
                return ffi::SQLITE_BUSY;
            }
        }
    }
    for slot in (offset as usize)..((offset + n) as usize) {
        let bit = 1u8 << slot;
        if lock_op {
            if excl {
                f.shm_locks[slot] = -1;
                handle.shm_excl_mask |= bit;
            } else {
                f.shm_locks[slot] += 1;
                handle.shm_shared_mask |= bit;
            }
        } else if excl && (handle.shm_excl_mask & bit) != 0 {
            f.shm_locks[slot] = 0;
            handle.shm_excl_mask &= !bit;
        } else if !excl && (handle.shm_shared_mask & bit) != 0 {
            f.shm_locks[slot] = (f.shm_locks[slot] - 1).max(0);
            handle.shm_shared_mask &= !bit;
        }
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn mem_shm_barrier(_: *mut sqlite3_file) {
    fence(Ordering::SeqCst);
}

unsafe extern "C" fn mem_shm_unmap(file: *mut sqlite3_file, delete_flag: c_int) -> c_int {
    let handle = unsafe { &mut *(file.cast::<MemFileHandle>()) };
    let mut st = handle.disk.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = st.files.get_mut(&handle.path) {
        release_handle_shm_locks(&mut handle.shm_excl_mask, &mut handle.shm_shared_mask, f);
    }
    if handle.shm_mapped {
        handle.shm_mapped = false;
        st.active_shm_handles = st.active_shm_handles.saturating_sub(1);
    }
    if delete_flag != 0 && !st.power_loss_active {
        if let Some(f) = st.files.get_mut(&handle.path) {
            let mut old = std::mem::take(&mut f.shm_regions);
            f.shm_locks = [0; 8];
            st.retired_shm.append(&mut old);
        }
    }
    if st.active_shm_handles == 0 {
        st.retired_shm.clear();
    }
    ffi::SQLITE_OK
}
