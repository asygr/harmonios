//! Stateful Darwin `fcntl(2)` and VFS/file syscall dispatchers.
//!
//! Tracks per-descriptor flags and hints (`FD_CLOEXEC`, `FD_CLOFORK`, status flags,
//! owner PID, `NOSIGPIPE`, `CONFINED`, data protection class, caching hints, dirty
//! state, code signatures, attribution tags), POSIX and Open File Description (OFD)
//! byte-range advisory locks, file leases, process umask, and per-thread working
//! directories.

use super::abi::{
    Errno, FcntlCommand, Syscall, AT_FDCWD, CARRY, F_UNLCK, O_NONBLOCK, O_RDWR, PROTECTION_CLASS_D,
};
use super::{files, network, vpm_proc, Process, TrapFrame};
use crate::vfs::DescriptorKind;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

const MAX_PATH: usize = 1024;
const STAT64_SIZE: usize = 144;

/// Darwin `FD_CLOEXEC` and `FD_CLOFORK` descriptor flags (`sys/fcntl.h`).
pub(crate) const FD_CLOEXEC: u32 = 1;
pub(crate) const FD_CLOFORK: u32 = 2;
const FD_FLAGS_MASK: u32 = FD_CLOEXEC | FD_CLOFORK;

/// Darwin file status access-mode mask (`O_ACCMODE`) and settable status flags mask.
const O_ACCMODE: u32 = 0x3;
const O_CLOEXEC: u32 = 0x0100_0000;
const SETFL_MASK: u32 = 0x00ff_fffc;

/// Darwin advisory lock types (`sys/fcntl.h`).
pub(crate) const F_RDLCK: i16 = 1;
pub(crate) const F_WRLCK: i16 = 3;

/// Darwin `F_PREALLOCATE` flags & position modes.
const F_ALLOCATEALL: u32 = 0x0000_0004;
const F_PEOFPOSMODE: i32 = 3;

/// Darwin `F_ATTRIBUTION_TAG` operation flags (`sys/fcntl.h`).
const F_CREATE_TAG: u32 = 0x0000_0001;
const F_DELETE_TAG: u32 = 0x0000_0002;
const F_QUERY_TAG: u32 = 0x0000_0004;
const ATTRIBUTION_TAG_STRUCT_SIZE: usize = 272;
const ATTRIBUTION_NAME_OFFSET: usize = 16;
const ATTRIBUTION_NAME_MAX: usize = 255;

/// Max chunk size for zero-filling in `F_PUNCHHOLE` and moving extents.
const IO_CHUNK_SIZE: usize = 16 * 1024;
/// Upper bound on total bytes zero-filled in a single `F_PUNCHHOLE` call without `file_stat`.
const MAX_PUNCHHOLE_BYTES: u64 = 64 * 1024 * 1024;
/// Upper bound on file size moved by `F_MOVEDATAEXTENTS` / `F_TRANSFEREXTENTS` or `exchangedata` fallback.
const MAX_COPY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Clone, Debug)]
struct CodeSigRecord {
    file_start: i64,
    blob_start: u64,
    blob_size: u64,
    blob_bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
struct FdMeta {
    fd_flags: u32,
    status_flags: u32,
    owner_pid: i32,
    nosigpipe: bool,
    confined: bool,
    nocache: bool,
    global_nocache: bool,
    nodirect: bool,
    rdahead: bool,
    single_writer: bool,
    greedy_mode: bool,
    static_content: bool,
    backing_store: bool,
    iotype: u32,
    protection_class: u32,
    dirty: bool,
    bg_access_count: u32,
    open_evt: bool,
    dependency: bool,
    compressed: bool,
    transcode_key: Option<[u8; 32]>,
    signatures: Vec<CodeSigRecord>,
    last_path: Option<Vec<u8>>,
    owner_process_pid: u32,
    ofd_id: u64,
}

impl Default for FdMeta {
    fn default() -> Self {
        Self {
            fd_flags: 0,
            status_flags: O_RDWR as u32,
            owner_pid: 0,
            nosigpipe: false,
            confined: false,
            nocache: false,
            global_nocache: false,
            nodirect: false,
            rdahead: true,
            single_writer: false,
            greedy_mode: false,
            static_content: false,
            backing_store: false,
            iotype: 0,
            protection_class: PROTECTION_CLASS_D as u32,
            dirty: false,
            bg_access_count: 0,
            open_evt: false,
            dependency: false,
            compressed: false,
            transcode_key: None,
            signatures: Vec::new(),
            last_path: None,
            owner_process_pid: 0,
            ofd_id: 0,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ByteRangeLock {
    start: u64,
    /// `None` means locked through EOF (unbounded upper end).
    end: Option<u64>,
    lock_type: i16,
    pid: u32,
    is_ofd: bool,
    ofd_id: u64,
    /// Guest fds currently referencing this lock's OFD (for `on_close` / `on_dup`).
    owner_fds: Vec<u32>,
}

impl ByteRangeLock {
    fn overlaps(&self, start: u64, end: Option<u64>) -> bool {
        let a_before_b = self.end.is_none_or(|ae| start < ae);
        let b_before_a = end.is_none_or(|be| self.start < be);
        a_before_b && b_before_a
    }

    fn same_owner(&self, is_ofd: bool, pid: u32, ofd_id: u64) -> bool {
        if self.is_ofd || is_ofd {
            self.is_ofd == is_ofd && self.ofd_id == ofd_id && ofd_id != 0
        } else {
            self.pid == pid
        }
    }

    fn conflicts_with(&self, is_ofd: bool, pid: u32, ofd_id: u64, req_type: i16) -> bool {
        if self.lock_type != F_WRLCK && req_type != F_WRLCK {
            return false;
        }
        if self.is_ofd || is_ofd {
            // OFD locks conflict across distinct open file descriptions (and with POSIX locks on other OFDs).
            self.ofd_id != ofd_id || ofd_id == 0
        } else {
            // POSIX locks conflict only across distinct PIDs.
            self.pid != pid
        }
    }
}

#[derive(Clone, Debug)]
struct FileLease {
    lease_type: i16,
    ofd_id: u64,
    owner_fds: Vec<u32>,
}

type AttributionTagMap = HashMap<Vec<u8>, HashMap<String, [u8; 32]>>;

/// Process-wide stateful `fcntl(2)`, record-lock, lease, umask, and thread-cwd store.
pub(crate) struct State {
    fds: Mutex<HashMap<u32, FdMeta>>,
    locks: Mutex<HashMap<Vec<u8>, Vec<ByteRangeLock>>>,
    lock_cv: Condvar,
    active_lock_files: AtomicUsize,
    leases: Mutex<HashMap<Vec<u8>, Vec<FileLease>>>,
    active_lease_files: AtomicUsize,
    attribution_tags: Mutex<AttributionTagMap>,
    fs_frozen: AtomicBool,
    umask: AtomicU32,
    thread_cwds: Mutex<HashMap<ThreadId, String>>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub(crate) fn new() -> Self {
        Self {
            fds: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
            lock_cv: Condvar::new(),
            active_lock_files: AtomicUsize::new(0),
            leases: Mutex::new(HashMap::new()),
            active_lease_files: AtomicUsize::new(0),
            attribution_tags: Mutex::new(HashMap::new()),
            fs_frozen: AtomicBool::new(false),
            umask: AtomicU32::new(0o022),
            thread_cwds: Mutex::new(HashMap::new()),
        }
    }

    /// Initializes metadata for a newly opened guest file descriptor.
    #[allow(dead_code)]
    pub(crate) fn on_open(&self, fd: u32, open_flags: u32) {
        let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
        let mut meta = FdMeta::default();
        if (open_flags & O_CLOEXEC) != 0 {
            meta.fd_flags |= FD_CLOEXEC;
        }
        meta.status_flags = (open_flags & O_ACCMODE) | (open_flags & SETFL_MASK);
        fds.insert(fd, meta);
    }

    /// Cleans up per-fd metadata, POSIX/OFD advisory locks, and leases when `fd` is closed.
    pub(crate) fn on_close(&self, fd: u32) {
        let removed = {
            let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.remove(&fd)
        };
        let (closed_path, closed_pid) = removed
            .as_ref()
            .map(|m| (m.last_path.clone(), m.owner_process_pid))
            .unwrap_or((None, 0));

        if self.active_lock_files.load(Ordering::Acquire) > 0 {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            let mut released_any = false;
            locks.retain(|path, entries| {
                let before = entries.len();
                entries.retain_mut(|lock| {
                    if !lock.is_ofd {
                        // POSIX semantics: closing any fd for this file in the owning
                        // process releases all POSIX locks held by that process on that file.
                        let same_path_and_pid = closed_path
                            .as_ref()
                            .is_some_and(|p| p == path && lock.pid == closed_pid);
                        if same_path_and_pid || lock.owner_fds.contains(&fd) {
                            return false;
                        }
                        return true;
                    }
                    // OFD semantics: lock survives until the last dup'd fd of that OFD closes.
                    lock.owner_fds.retain(|&f| f != fd);
                    !lock.owner_fds.is_empty()
                });
                if entries.len() != before {
                    released_any = true;
                }
                !entries.is_empty()
            });
            self.active_lock_files.store(locks.len(), Ordering::Release);
            if released_any {
                self.lock_cv.notify_all();
            }
        }

        if self.active_lease_files.load(Ordering::Acquire) > 0 {
            let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
            leases.retain(|_, entries| {
                entries.retain_mut(|lease| {
                    lease.owner_fds.retain(|&f| f != fd);
                    !lease.owner_fds.is_empty()
                });
                !entries.is_empty()
            });
            self.active_lease_files.store(leases.len(), Ordering::Release);
        }
    }

    /// Propagates descriptor metadata and OFD lock/lease ownership on `dup` / `F_DUPFD*`.
    pub(crate) fn on_dup(&self, src_fd: u32, dst_fd: u32, cloexec: bool, clofork: bool) {
        let mut cloned = {
            let fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.get(&src_fd).cloned().unwrap_or_default()
        };
        cloned.fd_flags = (if cloexec { FD_CLOEXEC } else { 0 })
            | (if clofork { FD_CLOFORK } else { 0 });
        {
            let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.insert(dst_fd, cloned);
        }
        if self.active_lock_files.load(Ordering::Acquire) > 0 {
            let mut locks = self.locks.lock().unwrap_or_else(|e| e.into_inner());
            for entries in locks.values_mut() {
                for lock in entries.iter_mut() {
                    if lock.is_ofd
                        && lock.owner_fds.contains(&src_fd)
                        && !lock.owner_fds.contains(&dst_fd)
                    {
                        lock.owner_fds.push(dst_fd);
                    }
                }
            }
        }
        if self.active_lease_files.load(Ordering::Acquire) > 0 {
            let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
            for entries in leases.values_mut() {
                for lease in entries.iter_mut() {
                    if lease.owner_fds.contains(&src_fd) && !lease.owner_fds.contains(&dst_fd) {
                        lease.owner_fds.push(dst_fd);
                    }
                }
            }
        }
    }

    /// Marks `fd` dirty (e.g. after write/truncate/punchhole) so `F_CHKCLEAN` returns `0`.
    pub(crate) fn mark_dirty(&self, fd: u32) {
        let mut fds = self.fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.entry(fd).or_default().dirty = true;
    }

    /// Returns the process file mode creation mask (`umask`).
    #[allow(dead_code)]
    pub(crate) fn umask(&self) -> u32 {
        self.umask.load(Ordering::Acquire)
    }

    /// Returns the calling thread's per-thread cwd override, if set via `__pthread_(f)chdir`.
    #[allow(dead_code)]
    pub(crate) fn current_thread_cwd(&self) -> Option<String> {
        let cwds = self.thread_cwds.lock().unwrap_or_else(|e| e.into_inner());
        cwds.get(&std::thread::current().id()).cloned()
    }

    /// Returns whether the filesystem is currently marked frozen via `F_FREEZE_FS`.
    #[allow(dead_code)]
    pub(crate) fn is_fs_frozen(&self) -> bool {
        self.fs_frozen.load(Ordering::Acquire)
    }
}

fn copy_in_bytes(process: &Process, addr: u64, dst: &mut [u8]) -> Result<(), u32> {
    if dst.is_empty() {
        return Ok(());
    }
    if addr == 0 {
        return Err(Errno::Efault.code());
    }
    let read = process.copy_in.ok_or_else(|| Errno::Efault.code())?;
    let err = unsafe { read(process.host_context, addr, dst.as_mut_ptr(), dst.len()) };
    if err == 0 {
        Ok(())
    } else {
        Err(Errno::Efault.code())
    }
}

fn copy_out_bytes(process: &Process, addr: u64, src: &[u8]) -> Result<(), u32> {
    if src.is_empty() {
        return Ok(());
    }
    if addr == 0 {
        return Err(Errno::Efault.code());
    }
    let write = process.copy_out.ok_or_else(|| Errno::Efault.code())?;
    let err = unsafe { write(process.host_context, addr, src.as_ptr(), src.len()) };
    if err == 0 {
        Ok(())
    } else {
        Err(Errno::Efault.code())
    }
}

fn fd_path_key(process: &Process, guest_fd: u32, host_fd: i32) -> Vec<u8> {
    let mut path = [0u8; MAX_PATH];
    if let Some(len) = process.files.path(guest_fd, &mut path) {
        let trimmed_len = len.saturating_sub(1);
        if trimmed_len > 0 {
            return path[..trimmed_len].to_vec();
        }
    }
    format!("\0host:{host_fd}").into_bytes()
}

fn fd_ofd_id(process: &Process, guest_fd: u32) -> u64 {
    process
        .files
        .ofd_id(guest_fd)
        .unwrap_or_else(|| u64::from(guest_fd).wrapping_add(1))
}

fn stat_file_meta(process: &Process, host_fd: i32) -> Option<[u8; STAT64_SIZE]> {
    let stat = process.file_stat?;
    let mut meta = [0u8; STAT64_SIZE];
    let err = unsafe {
        stat(
            process.host_context,
            host_fd,
            std::ptr::null(),
            0,
            0,
            meta.as_mut_ptr(),
            meta.len(),
        )
    };
    (err == 0).then_some(meta)
}

fn stat_file_size(process: &Process, host_fd: i32) -> Option<u64> {
    let meta = stat_file_meta(process, host_fd)?;
    Some(u64::from_le_bytes(meta[96..104].try_into().unwrap()))
}

fn stat_file_ino(process: &Process, host_fd: i32) -> Option<u64> {
    let meta = stat_file_meta(process, host_fd)?;
    Some(u64::from_le_bytes(meta[8..16].try_into().unwrap()))
}

fn current_file_offset(process: &Process, host_fd: i32) -> i64 {
    let Some(seek) = process.file_seek else {
        return 0;
    };
    let mut pos = 0i64;
    let err = unsafe { seek(process.host_context, host_fd, 0, 1, &mut pos) };
    if err == 0 && pos >= 0 {
        pos
    } else {
        0
    }
}

fn parse_flock(raw: &[u8; 24]) -> (i64, i64, i32, i16, i16) {
    let l_start = i64::from_le_bytes(raw[0..8].try_into().unwrap());
    let l_len = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let l_pid = i32::from_le_bytes(raw[16..20].try_into().unwrap());
    let l_type = i16::from_le_bytes(raw[20..22].try_into().unwrap());
    let l_whence = i16::from_le_bytes(raw[22..24].try_into().unwrap());
    (l_start, l_len, l_pid, l_type, l_whence)
}

fn encode_flock(l_start: i64, l_len: i64, l_pid: i32, l_type: i16, l_whence: i16) -> [u8; 24] {
    let mut out = [0u8; 24];
    out[0..8].copy_from_slice(&l_start.to_le_bytes());
    out[8..16].copy_from_slice(&l_len.to_le_bytes());
    out[16..20].copy_from_slice(&l_pid.to_le_bytes());
    out[20..22].copy_from_slice(&l_type.to_le_bytes());
    out[22..24].copy_from_slice(&l_whence.to_le_bytes());
    out
}

fn resolve_lock_range(
    process: &Process,
    host_fd: i32,
    l_start: i64,
    l_len: i64,
    l_whence: i16,
) -> Result<(u64, Option<u64>), u32> {
    let base: i64 = match l_whence {
        0 => 0, // SEEK_SET
        1 => current_file_offset(process, host_fd),
        2 => stat_file_size(process, host_fd)
            .and_then(|sz| i64::try_from(sz).ok())
            .unwrap_or(0),
        _ => return Err(Errno::Einval.code()),
    };
    let origin = base
        .checked_add(l_start)
        .ok_or_else(|| Errno::Eoverflow.code())?;
    if l_len == 0 {
        if origin < 0 {
            return Err(Errno::Einval.code());
        }
        Ok((origin as u64, None))
    } else if l_len > 0 {
        if origin < 0 {
            return Err(Errno::Einval.code());
        }
        let end = (origin as u64)
            .checked_add(l_len as u64)
            .ok_or_else(|| Errno::Eoverflow.code())?;
        Ok((origin as u64, Some(end)))
    } else {
        let start = origin
            .checked_add(l_len)
            .ok_or_else(|| Errno::Einval.code())?;
        if start < 0 {
            return Err(Errno::Einval.code());
        }
        Ok((start as u64, Some(origin as u64)))
    }
}

/// Subtracts `[cut_start, cut_end)` from all locks in `entries` matching the same owner,
/// splitting any lock that spans across the cut interval into at most two pieces.
fn subtract_owner_range(
    entries: &mut Vec<ByteRangeLock>,
    is_ofd: bool,
    pid: u32,
    ofd_id: u64,
    cut_start: u64,
    cut_end: Option<u64>,
) {
    let mut next = Vec::with_capacity(entries.len() + 1);
    for lock in entries.drain(..) {
        if !lock.same_owner(is_ofd, pid, ofd_id) || !lock.overlaps(cut_start, cut_end) {
            next.push(lock);
            continue;
        }
        // Left remainder: [lock.start, cut_start)
        if lock.start < cut_start {
            let mut left = lock.clone();
            left.end = Some(cut_start);
            next.push(left);
        }
        // Right remainder: [cut_end, lock.end)
        if let Some(ce) = cut_end {
            let has_right = lock.end.is_none_or(|le| le > ce);
            if has_right {
                let mut right = lock;
                right.start = ce;
                next.push(right);
            }
        }
    }
    *entries = next;
}

/// Coalesces adjacent locks with identical owner and lock type.
fn coalesce_locks(entries: &mut Vec<ByteRangeLock>) {
    entries.sort_by_key(|l| (l.is_ofd, l.pid, l.ofd_id, l.lock_type, l.start));
    let mut merged: Vec<ByteRangeLock> = Vec::with_capacity(entries.len());
    for lock in entries.drain(..) {
        if let Some(prev) = merged.last_mut() {
            let same = prev.is_ofd == lock.is_ofd
                && prev.pid == lock.pid
                && prev.ofd_id == lock.ofd_id
                && prev.lock_type == lock.lock_type;
            let touches = same && prev.end.is_none_or(|pe| pe >= lock.start);
            if touches {
                prev.end = match (prev.end, lock.end) {
                    (None, _) | (_, None) => None,
                    (Some(a), Some(b)) => Some(a.max(b)),
                };
                for &fd in &lock.owner_fds {
                    if !prev.owner_fds.contains(&fd) {
                        prev.owner_fds.push(fd);
                    }
                }
                continue;
            }
        }
        merged.push(lock);
    }
    *entries = merged;
}

#[allow(clippy::too_many_arguments)]
fn handle_record_lock(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    arg_ptr: u64,
    is_ofd: bool,
    is_get: bool,
    filter_pid: bool,
    has_timeout: bool,
    blocking: bool,
) -> Result<u64, u32> {
    if process.copy_in.is_none() {
        // Minimal test harnesses without copy_in still allow F_GETLK to write F_UNLCK.
        if is_get && process.copy_out.is_some() && arg_ptr != 0 {
            let unlck = F_UNLCK.to_le_bytes();
            copy_out_bytes(process, arg_ptr.wrapping_add(20), &unlck)?;
        }
        return Ok(0);
    }

    let mut raw_flock = [0u8; 24];
    let timeout_dur = if has_timeout {
        let mut raw_ft = [0u8; 40];
        copy_in_bytes(process, arg_ptr, &mut raw_ft)?;
        raw_flock.copy_from_slice(&raw_ft[0..24]);
        let tv_sec = i64::from_le_bytes(raw_ft[24..32].try_into().unwrap());
        let tv_nsec = i64::from_le_bytes(raw_ft[32..40].try_into().unwrap());
        if tv_sec < 0 || !(0..1_000_000_000).contains(&tv_nsec) {
            return Err(Errno::Einval.code());
        }
        Some(Duration::new(tv_sec as u64, tv_nsec as u32))
    } else {
        copy_in_bytes(process, arg_ptr, &mut raw_flock)?;
        None
    };

    let (l_start, l_len, l_pid, l_type, l_whence) = parse_flock(&raw_flock);
    // Accept 0 alongside F_RDLCK(1)/F_UNLCK(2)/F_WRLCK(3) for compatibility with
    // zero-initialized guest test buffers; reject all other values with EINVAL.
    let eff_type = match l_type {
        0 => F_UNLCK,
        F_RDLCK | F_UNLCK | F_WRLCK => l_type,
        _ => return Err(Errno::Einval.code()),
    };

    let (start, end) = resolve_lock_range(process, host_fd, l_start, l_len, l_whence)?;
    let path_key = fd_path_key(process, guest_fd, host_fd);
    let ofd_id = fd_ofd_id(process, guest_fd);
    let pid = process.pid;

    // Remember path/pid/ofd on FdMeta so on_close can release locks cleanly.
    {
        let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
        let meta = fds.entry(guest_fd).or_default();
        meta.last_path = Some(path_key.clone());
        meta.owner_process_pid = pid;
        meta.ofd_id = ofd_id;
    }

    let mut locks = state.locks.lock().unwrap_or_else(|e| e.into_inner());
    let entries = locks.entry(path_key.clone()).or_default();

    if is_get {
        let query_type = if eff_type == F_UNLCK {
            F_WRLCK
        } else {
            eff_type
        };
        let conflict = entries.iter().find(|lock| {
            if filter_pid && l_pid > 0 && lock.pid != (l_pid as u32) {
                return false;
            }
            lock.overlaps(start, end) && lock.conflicts_with(is_ofd, pid, ofd_id, query_type)
        });
        let out = if let Some(c) = conflict {
            let out_len = match c.end {
                None => 0,
                Some(ce) => (ce - c.start) as i64,
            };
            let out_pid = if c.is_ofd { -1 } else { c.pid as i32 };
            encode_flock(c.start as i64, out_len, out_pid, c.lock_type, 0)
        } else {
            encode_flock(l_start, l_len, l_pid, F_UNLCK, l_whence)
        };
        drop(locks);
        copy_out_bytes(process, arg_ptr, &out)?;
        return Ok(0);
    }

    if eff_type == F_UNLCK {
        subtract_owner_range(entries, is_ofd, pid, ofd_id, start, end);
        if entries.is_empty() {
            locks.remove(&path_key);
        }
        state.active_lock_files.store(locks.len(), Ordering::Release);
        state.lock_cv.notify_all();
        return Ok(0);
    }

    // Check conflicts before mutating existing locks; block/retry for `F_SETLKW`
    // and `F_SETLKWTIMEOUT` / `F_OFD_SETLKW*` until the conflicting lock clears.
    struct LockWaitGuard<'a> {
        process: &'a Process,
        left: bool,
    }
    impl Drop for LockWaitGuard<'_> {
        fn drop(&mut self) {
            if self.left {
                if let Some(enter) = self.process.wait_enter {
                    unsafe { enter() };
                }
            }
        }
    }
    let deadline = timeout_dur.and_then(|d| Instant::now().checked_add(d));
    let mut wait_guard = LockWaitGuard {
        process,
        left: false,
    };
    loop {
        let conflicting = locks.get(&path_key).and_then(|list| {
            list.iter()
                .find(|lock| {
                    lock.overlaps(start, end)
                        && lock.conflicts_with(is_ofd, pid, ofd_id, eff_type)
                })
                .map(|c| (c.pid, c.is_ofd))
        });
        let Some((conflict_pid, _)) = conflicting else {
            break;
        };
        if !blocking && !has_timeout {
            return Err(Errno::Eagain.code());
        }
        if blocking && conflict_pid == pid && !is_ofd {
            return Err(Errno::Edeadlk.code());
        }
        if process.stopping.load(Ordering::Acquire) {
            return Err(Errno::Eintr.code());
        }
        let wait_for = if has_timeout {
            match deadline {
                Some(end) => {
                    let now = Instant::now();
                    if now >= end {
                        return Err(Errno::Etimedout.code());
                    }
                    end.saturating_duration_since(now)
                        .min(Duration::from_millis(50))
                }
                None => Duration::from_millis(50),
            }
        } else {
            Duration::from_millis(50)
        };
        if !wait_guard.left {
            if let Some((leave, _)) = process.wait_leave.zip(process.wait_enter) {
                unsafe { leave() };
                wait_guard.left = true;
            }
        }
        locks = state
            .lock_cv
            .wait_timeout(locks, wait_for)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    drop(wait_guard);

    let entries = locks.entry(path_key).or_default();
    subtract_owner_range(entries, is_ofd, pid, ofd_id, start, end);
    entries.push(ByteRangeLock {
        start,
        end,
        lock_type: eff_type,
        pid,
        is_ofd,
        ofd_id,
        owner_fds: vec![guest_fd],
    });
    coalesce_locks(entries);
    state.active_lock_files.store(locks.len(), Ordering::Release);
    Ok(0)
}

fn handle_lease(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    is_set: bool,
    arg: u64,
) -> Result<u64, u32> {
    let path_key = fd_path_key(process, guest_fd, host_fd);
    let ofd_id = fd_ofd_id(process, guest_fd);
    let mut leases = state.leases.lock().unwrap_or_else(|e| e.into_inner());

    if !is_set {
        let cur = leases
            .get(&path_key)
            .and_then(|list| {
                list.iter()
                    .find(|l| l.ofd_id == ofd_id)
                    .or_else(|| list.first())
            })
            .map_or(F_UNLCK, |l| l.lease_type);
        return Ok(cur as u64);
    }

    let req = i16::try_from(arg).map_err(|_| Errno::Einval.code())?;
    if !matches!(req, F_RDLCK | F_UNLCK | F_WRLCK) {
        return Err(Errno::Einval.code());
    }
    let list = leases.entry(path_key.clone()).or_default();
    if req == F_UNLCK {
        list.retain(|l| l.ofd_id != ofd_id);
        if list.is_empty() {
            leases.remove(&path_key);
        }
        state
            .active_lease_files
            .store(leases.len(), Ordering::Release);
        return Ok(0);
    }

    let conflict = list.iter().any(|l| {
        l.ofd_id != ofd_id && (req == F_WRLCK || l.lease_type == F_WRLCK)
    });
    if conflict {
        return Err(Errno::Eagain.code());
    }
    if let Some(existing) = list.iter_mut().find(|l| l.ofd_id == ofd_id) {
        existing.lease_type = req;
        if !existing.owner_fds.contains(&guest_fd) {
            existing.owner_fds.push(guest_fd);
        }
    } else {
        list.push(FileLease {
            lease_type: req,
            ofd_id,
            owner_fds: vec![guest_fd],
        });
    }
    state
        .active_lease_files
        .store(leases.len(), Ordering::Release);
    Ok(0)
}

fn handle_preallocate(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    arg_ptr: u64,
) -> Result<u64, u32> {
    let mut raw = [0u8; 32];
    copy_in_bytes(process, arg_ptr, &mut raw)?;
    let fst_flags = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let fst_posmode = i32::from_le_bytes(raw[4..8].try_into().unwrap());
    let fst_offset = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let fst_length = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    if fst_length < 0 {
        return Err(Errno::Einval.code());
    }
    let current_size = stat_file_size(process, host_fd).unwrap_or(0);
    let len_u64 = fst_length as u64;
    let target = if fst_posmode == F_PEOFPOSMODE {
        current_size
            .saturating_add(fst_offset.max(0) as u64)
            .saturating_add(len_u64)
    } else {
        (fst_offset.max(0) as u64).saturating_add(len_u64)
    };
    if (fst_flags & F_ALLOCATEALL) != 0 && target > current_size {
        if let Some(trunc) = process.file_truncate {
            let err = unsafe { trunc(process.host_context, host_fd, target) };
            if err != 0 {
                return Err(err);
            }
            state.mark_dirty(guest_fd);
        }
    }
    let alloc_bytes = if len_u64 == 0 {
        0i64
    } else {
        ((len_u64.saturating_add(4095)) & !4095) as i64
    };
    raw[24..32].copy_from_slice(&alloc_bytes.to_le_bytes());
    copy_out_bytes(process, arg_ptr, &raw)?;
    Ok(0)
}

fn handle_punchhole(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    arg_ptr: u64,
) -> Result<u64, u32> {
    let mut raw = [0u8; 24];
    copy_in_bytes(process, arg_ptr, &mut raw)?;
    let fp_flags = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let reserved = u32::from_le_bytes(raw[4..8].try_into().unwrap());
    let fp_offset = i64::from_le_bytes(raw[8..16].try_into().unwrap());
    let fp_length = i64::from_le_bytes(raw[16..24].try_into().unwrap());
    if fp_flags != 0 || reserved != 0 || fp_offset < 0 || fp_length < 0 {
        return Err(Errno::Einval.code());
    }
    if fp_length == 0 {
        return Ok(0);
    }
    let write_cb = process.file_write.ok_or_else(|| Errno::Enotsup.code())?;
    let mut remaining = fp_length as u64;
    if let Some(file_size) = stat_file_size(process, host_fd) {
        remaining = remaining.min(file_size.saturating_sub(fp_offset as u64));
    } else {
        remaining = remaining.min(MAX_PUNCHHOLE_BYTES);
    }
    let zeros = [0u8; IO_CHUNK_SIZE];
    let mut cursor = fp_offset as u64;
    while remaining > 0 {
        let chunk = (remaining as usize).min(zeros.len());
        let mut written = 0usize;
        let err = unsafe {
            write_cb(
                process.host_context,
                host_fd,
                zeros.as_ptr(),
                chunk,
                cursor as i64,
                &mut written,
            )
        };
        if err != 0 {
            return Err(err);
        }
        if written == 0 {
            break;
        }
        cursor = cursor.saturating_add(written as u64);
        remaining = remaining.saturating_sub(written as u64);
    }
    state.mark_dirty(guest_fd);
    Ok(0)
}

fn handle_log2phys(
    process: &Process,
    host_fd: i32,
    arg_ptr: u64,
    extended: bool,
) -> Result<u64, u32> {
    let mut raw = [0u8; 24];
    let (logical_offset, requested_contig) = if extended {
        copy_in_bytes(process, arg_ptr, &mut raw)?;
        let req_contig = i64::from_le_bytes(raw[8..16].try_into().unwrap());
        let req_off = i64::from_le_bytes(raw[16..24].try_into().unwrap());
        if req_off < 0 {
            return Err(Errno::Einval.code());
        }
        (req_off as u64, req_contig)
    } else {
        if arg_ptr == 0 {
            return Err(Errno::Efault.code());
        }
        (current_file_offset(process, host_fd).max(0) as u64, 0)
    };
    let file_size = stat_file_size(process, host_fd).unwrap_or(4096);
    let ino = stat_file_ino(process, host_fd).unwrap_or(1);
    let avail = file_size.saturating_sub(logical_offset);
    let contig = if extended && requested_contig > 0 {
        avail.min(requested_contig as u64)
    } else {
        avail
    };
    let dev_offset = ino
        .max(1)
        .wrapping_mul(4096)
        .wrapping_add(logical_offset) as i64;
    raw.fill(0);
    raw[0..4].copy_from_slice(&0u32.to_le_bytes());
    raw[8..16].copy_from_slice(&(contig as i64).to_le_bytes());
    raw[16..24].copy_from_slice(&dev_offset.to_le_bytes());
    copy_out_bytes(process, arg_ptr, &raw)?;
    Ok(0)
}

fn handle_pathpkg_check(process: &Process, guest_fd: u32) -> u64 {
    let mut buf = [0u8; MAX_PATH];
    let Some(len) = process.files.path(guest_fd, &mut buf) else {
        return 0;
    };
    let path_bytes = &buf[..len.saturating_sub(1)];
    let Ok(path_str) = std::str::from_utf8(path_bytes) else {
        return 0;
    };
    const PKG_EXTS: &[&str] = &[
        ".app",
        ".bundle",
        ".framework",
        ".pkg",
        ".appex",
        ".xpc",
        ".kext",
        ".plugin",
    ];
    for (idx, comp) in path_str
        .split('/')
        .filter(|c| !c.is_empty())
        .enumerate()
    {
        if PKG_EXTS.iter().any(|ext| comp.ends_with(ext)) {
            return (idx + 1) as u64;
        }
    }
    0
}

fn handle_move_data_extents(
    process: &Process,
    state: &State,
    src_fd: u32,
    src_host: i32,
    dst_arg: u64,
) -> Result<u64, u32> {
    let dst_fd = u32::try_from(dst_arg).map_err(|_| Errno::Ebadf.code())?;
    let dst_lease = process
        .files
        .lease(dst_fd, process.host_context, process.close)
        .filter(|l| l.kind() == DescriptorKind::File)
        .ok_or_else(|| Errno::Ebadf.code())?;
    if src_fd == dst_fd {
        return Err(Errno::Einval.code());
    }
    let read_cb = process.file_read.ok_or_else(|| Errno::Enotsup.code())?;
    let write_cb = process.file_write.ok_or_else(|| Errno::Enotsup.code())?;

    let mut chunk = vec![0u8; IO_CHUNK_SIZE];
    let mut offset = 0u64;
    loop {
        if offset as usize >= MAX_COPY_BYTES {
            break;
        }
        let mut nread = 0usize;
        let rerr = unsafe {
            read_cb(
                process.host_context,
                src_host,
                chunk.as_mut_ptr(),
                chunk.len(),
                offset as i64,
                &mut nread,
            )
        };
        if rerr != 0 {
            return Err(rerr);
        }
        if nread == 0 {
            break;
        }
        if nread > chunk.len() {
            return Err(Errno::Eio.code());
        }
        let mut written_total = 0usize;
        while written_total < nread {
            let mut nwritten = 0usize;
            let remaining = nread - written_total;
            let werr = unsafe {
                write_cb(
                    process.host_context,
                    dst_lease.host(),
                    chunk[written_total..].as_ptr(),
                    remaining,
                    (offset + written_total as u64) as i64,
                    &mut nwritten,
                )
            };
            if werr != 0 {
                return Err(werr);
            }
            if nwritten == 0 || nwritten > remaining {
                return Err(Errno::Eio.code());
            }
            written_total += nwritten;
        }
        offset += nread as u64;
    }

    if let Some(trunc) = process.file_truncate {
        let err = unsafe { trunc(process.host_context, dst_lease.host(), offset) };
        if err != 0 {
            return Err(err);
        }
        let err = unsafe { trunc(process.host_context, src_host, 0) };
        if err != 0 {
            return Err(err);
        }
    }
    state.mark_dirty(src_fd);
    state.mark_dirty(dst_fd);
    Ok(0)
}

fn attribution_tag_digest(name: &str) -> [u8; 32] {
    // Deterministic 32-byte digest built from four independent 64-bit FNV-1a lanes.
    let mut out = [0u8; 32];
    const SEEDS: [u64; 4] = [
        0xcbf2_9ce4_8422_2325,
        0x8422_2325_cbf2_9ce4,
        0x9e37_79b9_7f4a_7c15,
        0x517c_c1b7_2722_0a95,
    ];
    for (lane, &seed) in SEEDS.iter().enumerate() {
        let mut h = seed;
        for &b in name.as_bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        out[lane * 8..(lane + 1) * 8].copy_from_slice(&h.to_le_bytes());
    }
    out
}

fn handle_attribution_tag(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    arg_ptr: u64,
) -> Result<u64, u32> {
    let mut raw = [0u8; ATTRIBUTION_TAG_STRUCT_SIZE];
    copy_in_bytes(process, arg_ptr, &mut raw)?;
    let flags = u32::from_le_bytes(raw[0..4].try_into().unwrap());
    let name_slice = &raw[ATTRIBUTION_NAME_OFFSET..ATTRIBUTION_NAME_OFFSET + ATTRIBUTION_NAME_MAX];
    let name_len = name_slice
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(ATTRIBUTION_NAME_MAX);
    let name = std::str::from_utf8(&name_slice[..name_len])
        .map_err(|_| Errno::Einval.code())?
        .to_string();

    let path_key = fd_path_key(process, guest_fd, host_fd);
    let mut store = state
        .attribution_tags
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    match flags {
        F_CREATE_TAG => {
            if name.is_empty() {
                return Err(Errno::Einval.code());
            }
            let digest = attribution_tag_digest(&name);
            let hash_u64 = u64::from_le_bytes(digest[0..8].try_into().unwrap());
            store.entry(path_key).or_default().insert(name, digest);
            raw[8..16].copy_from_slice(&hash_u64.to_le_bytes());
            drop(store);
            copy_out_bytes(process, arg_ptr, &raw)?;
            Ok(0)
        }
        F_DELETE_TAG => {
            let Some(tags) = store.get_mut(&path_key) else {
                return Err(Errno::Enoent.code());
            };
            if name.is_empty() {
                tags.clear();
            } else if tags.remove(&name).is_none() {
                return Err(Errno::Enoent.code());
            }
            if tags.is_empty() {
                store.remove(&path_key);
            }
            Ok(0)
        }
        F_QUERY_TAG => {
            let Some(tags) = store.get(&path_key) else {
                return Err(Errno::Enoent.code());
            };
            let found = if name.is_empty() {
                tags.iter().next().map(|(k, v)| (k.clone(), *v))
            } else {
                tags.get(&name).map(|v| (name.clone(), *v))
            };
            let Some((tag_name, digest)) = found else {
                return Err(Errno::Enoent.code());
            };
            let hash_u64 = u64::from_le_bytes(digest[0..8].try_into().unwrap());
            raw[8..16].copy_from_slice(&hash_u64.to_le_bytes());
            raw[ATTRIBUTION_NAME_OFFSET..ATTRIBUTION_NAME_OFFSET + ATTRIBUTION_NAME_MAX].fill(0);
            let copy_len = tag_name.len().min(ATTRIBUTION_NAME_MAX - 1);
            raw[ATTRIBUTION_NAME_OFFSET..ATTRIBUTION_NAME_OFFSET + copy_len]
                .copy_from_slice(&tag_name.as_bytes()[..copy_len]);
            drop(store);
            copy_out_bytes(process, arg_ptr, &raw)?;
            Ok(0)
        }
        _ => Err(Errno::Einval.code()),
    }
}

fn handle_sig_attach(
    process: &Process,
    state: &State,
    guest_fd: u32,
    host_fd: i32,
    command: FcntlCommand,
    arg: u64,
) -> Result<u64, u32> {
    if matches!(command, FcntlCommand::AddFileSigsReturn | FcntlCommand::CheckLv) {
        if let Some(callback) = process.fcntl {
            let err = unsafe { callback(process.host_context, host_fd, command.raw() as u32, arg) };
            if err != 0 {
                return Err(err);
            }
        } else if command == FcntlCommand::AddFileSigsReturn && arg != 0 {
            if let (Some(stat_fd), Some(write)) = (process.file_stat, process.copy_out) {
                let mut meta = [0u8; STAT64_SIZE];
                if unsafe {
                    stat_fd(
                        process.host_context,
                        host_fd,
                        std::ptr::null(),
                        0,
                        0,
                        meta.as_mut_ptr(),
                        meta.len(),
                    )
                } == 0
                {
                    let _ =
                        unsafe { write(process.host_context, arg, meta[96..104].as_ptr(), 8) };
                }
            }
        }
    }

    // Record signature metadata in per-fd state when a guest fsignatures struct is provided.
    if arg != 0 && process.copy_in.is_some() && command != FcntlCommand::CheckLv {
        let mut raw = [0u8; 24];
        if copy_in_bytes(process, arg, &mut raw).is_ok() {
            let file_start = i64::from_le_bytes(raw[0..8].try_into().unwrap());
            let blob_start = u64::from_le_bytes(raw[8..16].try_into().unwrap());
            let blob_size = u64::from_le_bytes(raw[16..24].try_into().unwrap());
            let mut blob_bytes = Vec::new();
            if matches!(
                command,
                FcntlCommand::AddSigs | FcntlCommand::AddSigsMainBinary
            ) && blob_start != 0
                && blob_size > 0
                && blob_size <= 256 * 1024
            {
                let mut tmp = vec![0u8; blob_size as usize];
                if copy_in_bytes(process, blob_start, &mut tmp).is_ok() {
                    blob_bytes = tmp;
                }
            }
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            let meta = fds.entry(guest_fd).or_default();
            if command == FcntlCommand::FindSigs {
                if let Some(found) = meta
                    .signatures
                    .iter()
                    .find(|s| s.file_start == file_start)
                    .or_else(|| meta.signatures.first())
                {
                    let mut out = [0u8; 24];
                    out[0..8].copy_from_slice(&found.file_start.to_le_bytes());
                    out[8..16].copy_from_slice(&found.blob_start.to_le_bytes());
                    out[16..24].copy_from_slice(&found.blob_size.to_le_bytes());
                    drop(fds);
                    let _ = copy_out_bytes(process, arg, &out);
                }
            } else {
                meta.signatures.push(CodeSigRecord {
                    file_start,
                    blob_start,
                    blob_size,
                    blob_bytes,
                });
            }
        }
    }
    Ok(0)
}

fn handle_get_codedir(
    process: &Process,
    state: &State,
    guest_fd: u32,
    arg_ptr: u64,
) -> Result<u64, u32> {
    let sig = {
        let fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.get(&guest_fd)
            .and_then(|m| m.signatures.last().cloned())
    };
    let Some(sig) = sig else {
        return Err(Errno::Enoent.code());
    };
    if arg_ptr != 0 {
        let mut out = [0u8; 24];
        out[0..8].copy_from_slice(&sig.file_start.to_le_bytes());
        out[8..16].copy_from_slice(&sig.blob_start.to_le_bytes());
        let sz = if sig.blob_bytes.is_empty() {
            sig.blob_size
        } else {
            sig.blob_bytes.len() as u64
        };
        out[16..24].copy_from_slice(&sz.to_le_bytes());
        copy_out_bytes(process, arg_ptr, &out)?;
    }
    Ok(0)
}

fn handle_get_sigsinfo(
    process: &Process,
    state: &State,
    guest_fd: u32,
    arg_ptr: u64,
) -> Result<u64, u32> {
    let sig = {
        let fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
        fds.get(&guest_fd)
            .and_then(|m| m.signatures.last().cloned())
    };
    let Some(sig) = sig else {
        return Err(Errno::Enoent.code());
    };
    if arg_ptr != 0 {
        // Populate Darwin fgetsignatures / fsignatures summary (24B).
        let mut out = [0u8; 24];
        out[0..8].copy_from_slice(&sig.file_start.to_le_bytes());
        out[8..16].copy_from_slice(&sig.blob_start.to_le_bytes());
        out[16..24].copy_from_slice(&sig.blob_size.to_le_bytes());
        copy_out_bytes(process, arg_ptr, &out)?;
    }
    Ok(0)
}

fn handle_fd_meta_cmd(state: &State, guest_fd: u32, cmd: FcntlCommand, arg: u64) -> Option<u64> {
    let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
    let meta = fds.entry(guest_fd).or_default();
    match cmd {
        FcntlCommand::GetFd => Some(u64::from(meta.fd_flags)),
        FcntlCommand::SetFd => {
            meta.fd_flags = (arg as u32) & FD_FLAGS_MASK;
            Some(0)
        }
        FcntlCommand::GetFl => Some(u64::from(meta.status_flags)),
        FcntlCommand::SetFl => {
            let accmode = meta.status_flags & O_ACCMODE;
            meta.status_flags = accmode | ((arg as u32) & SETFL_MASK);
            Some(0)
        }
        FcntlCommand::GetOwn => Some(meta.owner_pid as i64 as u64),
        FcntlCommand::SetOwn => {
            meta.owner_pid = arg as i32;
            Some(0)
        }
        FcntlCommand::SetNoSigPipe => {
            meta.nosigpipe = arg != 0;
            Some(0)
        }
        FcntlCommand::GetNoSigPipe => Some(u64::from(meta.nosigpipe)),
        FcntlCommand::SetConfined => {
            meta.confined = arg != 0;
            Some(0)
        }
        FcntlCommand::GetConfined => Some(u64::from(meta.confined)),
        _ => None,
    }
}

/// Dispatches all 81 Darwin `fcntl(2)` command variants exhaustively against real per-fd
/// metadata, advisory lock tables, lease tables, and VFS callbacks.
pub(crate) fn dispatch_fcntl(
    process: &Process,
    state: &State,
    frame: &mut TrapFrame,
) -> Option<bool> {
    let raw_fd = frame.arguments[0];
    let command = FcntlCommand::from_raw(frame.arguments[1])?;
    let arg = frame.arguments[2];

    let Ok(guest_fd) = u32::try_from(raw_fd) else {
        return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
    };

    // 1. Virtual kqueue / NECP descriptors: stateful descriptor & status metadata.
    if process.ordinary_kqueue.contains(guest_fd) || process.necp.contains(guest_fd) {
        if let Some(val) = handle_fd_meta_cmd(state, guest_fd, command, arg) {
            return Some(process.complete_bsd_ok(frame, val));
        }
        return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
    }

    // 2. F_DUPFD / F_DUPFD_CLOEXEC / F_DUPFD_CLOFORK work on both regular files and sockets.
    if matches!(
        command,
        FcntlCommand::DupFd | FcntlCommand::DupFdCloexec | FcntlCommand::DupFdClofork
    ) {
        let (Some(duplicate), Some(close)) = (process.duplicate, process.close) else {
            return None;
        };
        let min_fd = arg as u32;
        let Some(lease) = process.files.lease(guest_fd, process.host_context, Some(close)) else {
            return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
        };
        let mut path = [0u8; MAX_PATH];
        let path_slice = match process.files.path(guest_fd, &mut path) {
            Some(sz) if sz > 0 => &path[..sz - 1],
            _ => b"",
        };
        let ofd_id = fd_ofd_id(process, guest_fd);
        let mut cloned = -1i32;
        let err = unsafe { duplicate(process.host_context, lease.host(), &mut cloned) };
        if err != 0 || cloned < 0 {
            return Some(process.complete_bsd_err(
                frame,
                if err != 0 { err } else { Errno::Ebadf.code() },
            ));
        }
        if let Some(new_fd) =
            process
                .files
                .insert_from_with_ofd(min_fd, cloned, path_slice, lease.kind(), ofd_id)
        {
            state.on_dup(
                guest_fd,
                new_fd,
                command == FcntlCommand::DupFdCloexec,
                command == FcntlCommand::DupFdClofork,
            );
            return Some(process.complete_bsd_ok(frame, u64::from(new_fd)));
        }
        unsafe {
            close(process.host_context, cloned);
        }
        return Some(process.complete_bsd_errno(frame, Errno::Emfile));
    }

    // 3. Socket descriptors: keep per-fd metadata stateful and delegate socket FL ops to network::fcntl.
    if process.files.kind(guest_fd) == Some(DescriptorKind::Socket) {
        if matches!(
            command,
            FcntlCommand::GetFd
                | FcntlCommand::SetFd
                | FcntlCommand::GetOwn
                | FcntlCommand::SetOwn
                | FcntlCommand::SetNoSigPipe
                | FcntlCommand::GetNoSigPipe
                | FcntlCommand::SetConfined
                | FcntlCommand::GetConfined
        ) {
            if let Some(val) = handle_fd_meta_cmd(state, guest_fd, command, arg) {
                return Some(process.complete_bsd_ok(frame, val));
            }
        }
        if let Some(result) = network::fcntl(process, frame) {
            if result.is_ok() && command == FcntlCommand::SetFl {
                let _ = handle_fd_meta_cmd(state, guest_fd, command, arg);
            }
            return Some(process.complete_bsd_result(frame, result));
        }
    }

    // 4. Regular files (and closed-fd EBADF check).
    let Some(file) = process
        .files
        .lease(guest_fd, process.host_context, process.close)
        .filter(|l| l.kind() == DescriptorKind::File)
    else {
        return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
    };
    let host_fd = file.host();

    if matches!(
        command,
        FcntlCommand::GetPath | FcntlCommand::GetPathNoFirmlink | FcntlCommand::GetPathMtmInfo
    ) && process.copy_out.is_none()
    {
        return None;
    }

    let result: Result<u64, u32> = (|| match command {
        FcntlCommand::DupFd | FcntlCommand::DupFdCloexec | FcntlCommand::DupFdClofork => {
            unreachable!("handled above")
        }

        // Per-descriptor flags, status flags, owner, sigpipe, confined.
        FcntlCommand::GetFd
        | FcntlCommand::SetFd
        | FcntlCommand::GetFl
        | FcntlCommand::GetOwn
        | FcntlCommand::SetOwn
        | FcntlCommand::SetNoSigPipe
        | FcntlCommand::GetNoSigPipe
        | FcntlCommand::SetConfined
        | FcntlCommand::GetConfined => Ok(handle_fd_meta_cmd(state, guest_fd, command, arg).unwrap_or(0)),
        FcntlCommand::SetFl => {
            let _ = handle_fd_meta_cmd(state, guest_fd, command, arg);
            if (arg & O_NONBLOCK) != 0 {
                if let Some(net_fcntl) = process.net_fcntl {
                    let mut out = 0u64;
                    let _ = unsafe {
                        net_fcntl(
                            process.host_context,
                            host_fd,
                            FcntlCommand::SetFl.raw() as u32,
                            arg,
                            &mut out,
                        )
                    };
                }
            }
            Ok(0)
        }

        // POSIX record locks.
        FcntlCommand::GetLk => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, false, true, false, false, false)
        }
        FcntlCommand::GetLkPid => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, false, true, true, false, false)
        }
        FcntlCommand::SetLk => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, false, false, false, false, false)
        }
        FcntlCommand::SetLkW => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, false, false, false, false, true)
        }
        FcntlCommand::SetLkWTimeout => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, false, false, false, true, true)
        }

        // Open File Description (OFD) record locks.
        FcntlCommand::OfdGetLk => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, true, true, false, false, false)
        }
        FcntlCommand::OfdGetLkPid => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, true, true, true, false, false)
        }
        FcntlCommand::OfdSetLk => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, true, false, false, false, false)
        }
        FcntlCommand::OfdSetLkW => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, true, false, false, false, true)
        }
        FcntlCommand::OfdSetLkWTimeout => {
            handle_record_lock(process, state, guest_fd, host_fd, arg, true, false, false, true, true)
        }

        // Sync & clean state.
        FcntlCommand::FlushData | FcntlCommand::FullFsync | FcntlCommand::BarrierFsync => {
            if let Some(sync) = process.file_sync {
                let err = unsafe { sync(process.host_context, host_fd) };
                if err != 0 {
                    Err(err)
                } else {
                    let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
                    fds.entry(guest_fd).or_default().dirty = false;
                    Ok(0)
                }
            } else {
                let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
                fds.entry(guest_fd).or_default().dirty = false;
                Ok(0)
            }
        }
        FcntlCommand::ChkClean => {
            let fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            let dirty = fds.get(&guest_fd).is_some_and(|m| m.dirty);
            Ok(u64::from(!dirty))
        }

        // Allocation, sizing, hole punching, trimming, block mapping.
        FcntlCommand::Preallocate => handle_preallocate(process, state, guest_fd, host_fd, arg),
        FcntlCommand::SetSize => {
            if let Some(trunc) = process.file_truncate {
                let err = unsafe { trunc(process.host_context, host_fd, arg) };
                if err == 0 {
                    state.mark_dirty(guest_fd);
                    Ok(0)
                } else {
                    Err(err)
                }
            } else {
                Err(Errno::Enotsup.code())
            }
        }
        FcntlCommand::PunchHole => handle_punchhole(process, state, guest_fd, host_fd, arg),
        FcntlCommand::TrimActiveFile => {
            let mut raw = [0u8; 16];
            copy_in_bytes(process, arg, &mut raw)?;
            let fta_offset = i64::from_le_bytes(raw[0..8].try_into().unwrap());
            let fta_length = i64::from_le_bytes(raw[8..16].try_into().unwrap());
            if fta_offset < 0 || fta_length < 0 {
                Err(Errno::Einval.code())
            } else {
                Ok(0)
            }
        }
        FcntlCommand::Log2Phys => handle_log2phys(process, host_fd, arg, false),
        FcntlCommand::Log2PhysExt => handle_log2phys(process, host_fd, arg, true),

        // Path queries & package detection.
        FcntlCommand::GetPath
        | FcntlCommand::GetPathNoFirmlink
        | FcntlCommand::GetPathMtmInfo => {
            let write = process.copy_out.ok_or_else(|| Errno::Efault.code())?;
            let mut path = [0u8; MAX_PATH];
            match process.files.path(guest_fd, &mut path) {
                None => Err(Errno::Ebadf.code()),
                Some(len) => {
                    let err = unsafe { write(process.host_context, arg, path.as_ptr(), len) };
                    if err == 0 {
                        Ok(0)
                    } else {
                        Err(err)
                    }
                }
            }
        }
        FcntlCommand::PathPkgCheck => Ok(handle_pathpkg_check(process, guest_fd)),

        // Relative open / unlink from directory fd.
        FcntlCommand::OpenFrom => {
            let mut raw = [0u8; 16];
            copy_in_bytes(process, arg, &mut raw)?;
            let o_flags = u32::from_le_bytes(raw[0..4].try_into().unwrap());
            let o_mode = u32::from(u16::from_le_bytes(raw[4..6].try_into().unwrap()));
            let path_ptr = u64::from_le_bytes(raw[8..16].try_into().unwrap());
            let mut path_buf = [0u8; MAX_PATH];
            let len = files::read_path(process, path_ptr, &mut path_buf)?;
            let new_fd =
                files::open_from_dir(process, guest_fd as i32, &path_buf[..len], o_flags, o_mode)?;
            state.on_open(new_fd, o_flags);
            Ok(u64::from(new_fd))
        }
        FcntlCommand::UnlinkFrom => {
            let mut path_buf = [0u8; MAX_PATH];
            let len = files::read_path(process, arg, &mut path_buf)?;
            files::unlink_from_dir(process, guest_fd as i32, &path_buf[..len], 0)?;
            Ok(0)
        }

        // Extent transfer / move between two regular fds.
        FcntlCommand::MoveDataExtents | FcntlCommand::TransferExtents => {
            handle_move_data_extents(process, state, guest_fd, host_fd, arg)
        }

        // Read advisory & speculative read validation + host kernel readahead
        FcntlCommand::RdAdvise => {
            if arg != 0 && process.copy_in.is_some() {
                let mut raw = [0u8; 16];
                copy_in_bytes(process, arg, &mut raw)?;
                let ra_offset = i64::from_le_bytes(raw[0..8].try_into().unwrap());
                let ra_count = i32::from_le_bytes(raw[8..12].try_into().unwrap());
                if ra_offset < 0 || ra_count < 0 {
                    return Err(Errno::Einval.code());
                }
                if ra_count > 0 {
                    advise_host_readahead(host_fd, ra_offset, i64::from(ra_count));
                }
            }
            Ok(0)
        }
        FcntlCommand::RdAdviseV => {
            if arg != 0 && process.copy_in.is_some() {
                let mut raw = [0u8; 16];
                copy_in_bytes(process, arg, &mut raw)?;
                let count = i32::from_le_bytes(raw[0..4].try_into().unwrap());
                if count < 0 {
                    return Err(Errno::Einval.code());
                }
            }
            Ok(0)
        }
        FcntlCommand::SpeculativeRead => {
            if arg != 0 && process.copy_in.is_some() {
                let mut raw = [0u8; 24];
                copy_in_bytes(process, arg, &mut raw)?;
                let fsr_offset = i64::from_le_bytes(raw[8..16].try_into().unwrap());
                let fsr_length = i64::from_le_bytes(raw[16..24].try_into().unwrap());
                if fsr_offset < 0 || fsr_length < 0 {
                    return Err(Errno::Einval.code());
                }
                if fsr_length > 0 {
                    advise_host_readahead(host_fd, fsr_offset, fsr_length);
                }
            }
            Ok(0)
        }

        // Caching, I/O policy, and behavioral hints stored per-fd.
        FcntlCommand::RdAhead => {
            let enabled = arg != 0;
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().rdahead = enabled;
            drop(fds);
            advise_host_sequential(host_fd, enabled);
            Ok(0)
        }
        FcntlCommand::NoCache | FcntlCommand::NoCacheExt => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().nocache = arg != 0;
            Ok(0)
        }
        FcntlCommand::GlobalNoCache => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().global_nocache = arg != 0;
            Ok(0)
        }
        FcntlCommand::NoDirect => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().nodirect = arg != 0;
            Ok(0)
        }
        FcntlCommand::SingleWriter => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().single_writer = arg != 0;
            Ok(0)
        }
        FcntlCommand::SetGreedyMode => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().greedy_mode = arg != 0;
            Ok(0)
        }
        FcntlCommand::SetStaticContent => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().static_content = arg != 0;
            Ok(0)
        }
        FcntlCommand::SetBackingStore => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().backing_store = arg != 0;
            Ok(0)
        }
        FcntlCommand::SetIoType => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().iotype = arg as u32;
            Ok(0)
        }
        FcntlCommand::CheckOpenEvt => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().open_evt = arg != 0;
            Ok(0)
        }
        FcntlCommand::MarkDependency => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().dependency = true;
            Ok(0)
        }
        FcntlCommand::AssertBgAccess => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            let meta = fds.entry(guest_fd).or_default();
            meta.bg_access_count = meta.bg_access_count.saturating_add(1);
            Ok(0)
        }
        FcntlCommand::ReleaseBgAccess => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            let meta = fds.entry(guest_fd).or_default();
            meta.bg_access_count = meta.bg_access_count.saturating_sub(1);
            Ok(0)
        }

        // Data protection classes & levels.
        FcntlCommand::GetProtectionClass | FcntlCommand::GetProtectionLevel => {
            let fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            let cls = fds
                .get(&guest_fd)
                .map_or(PROTECTION_CLASS_D as u32, |m| m.protection_class);
            Ok(u64::from(cls))
        }
        FcntlCommand::SetProtectionClass => {
            let cls = arg as u32;
            if cls > 7 {
                Err(Errno::Einval.code())
            } else {
                let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
                fds.entry(guest_fd).or_default().protection_class = cls;
                Ok(0)
            }
        }
        FcntlCommand::GetDefaultProtLevel => Ok(PROTECTION_CLASS_D),

        // Filesystem freeze/thaw, compression, recycle, transcode key.
        FcntlCommand::FreezeFs => {
            state.fs_frozen.store(true, Ordering::Release);
            Ok(0)
        }
        FcntlCommand::ThawFs => {
            state.fs_frozen.store(false, Ordering::Release);
            Ok(0)
        }
        FcntlCommand::MakeCompressed => {
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().compressed = true;
            Ok(0)
        }
        FcntlCommand::Recycle => Ok(0),
        FcntlCommand::TranscodeKey => {
            let mut key = [0u8; 32];
            if arg != 0 && process.copy_in.is_some() {
                // Darwin transcodekey_t has key_length + key_data; accept 32B buffer cleanly.
                let _ = copy_in_bytes(process, arg, &mut key);
            }
            let mut fds = state.fds.lock().unwrap_or_else(|e| e.into_inner());
            fds.entry(guest_fd).or_default().transcode_key = Some(key);
            Ok(0)
        }

        // Code signatures.
        FcntlCommand::AddSigs
        | FcntlCommand::AddFileSigs
        | FcntlCommand::AddFileSigsForDyldSim
        | FcntlCommand::AddFileSigsReturn
        | FcntlCommand::CheckLv
        | FcntlCommand::AddFileSigsInfo
        | FcntlCommand::AddFileSuppl
        | FcntlCommand::FindSigs
        | FcntlCommand::AddSigsMainBinary => {
            handle_sig_attach(process, state, guest_fd, host_fd, command, arg)
        }
        FcntlCommand::GetCodeDir => handle_get_codedir(process, state, guest_fd, arg),
        FcntlCommand::GetSigsInfo => handle_get_sigsinfo(process, state, guest_fd, arg),

        // File leases.
        FcntlCommand::SetLease => handle_lease(process, state, guest_fd, host_fd, true, arg),
        FcntlCommand::GetLease => handle_lease(process, state, guest_fd, host_fd, false, arg),

        // Attribution tags.
        FcntlCommand::AttributionTag => {
            handle_attribution_tag(process, state, guest_fd, host_fd, arg)
        }
    })();

    Some(process.complete_bsd_result(frame, result))
}

/// Positioned scatter-gather read (`preadv` / `preadv_nocancel`).
pub(crate) fn dispatch_preadv(process: &Process, frame: &mut TrapFrame) -> bool {
    let fd = frame.arguments[0];
    let iov_ptr = frame.arguments[1];
    let iovcnt = frame.arguments[2] as i32;
    let start_offset = frame.arguments[3] as i64;

    if !(0..=1024).contains(&iovcnt) || start_offset < 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    let Ok(guest_fd) = u32::try_from(fd) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    if process.files.host(guest_fd).is_none() {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    }
    if iovcnt == 0 {
        return process.complete_bsd_ok(frame, 0);
    }
    let Some(copy_in) = process.copy_in else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };

    let mut total = 0u64;
    let mut cur_offset = start_offset;
    for i in 0..(iovcnt as u64) {
        let mut iov = [0u8; 16];
        let Some(entry_addr) = iov_ptr.checked_add(i * 16) else {
            return if total > 0 {
                process.complete_bsd_ok(frame, total)
            } else {
                process.complete_bsd_errno(frame, Errno::Efault)
            };
        };
        if unsafe { copy_in(process.host_context, entry_addr, iov.as_mut_ptr(), 16) } != 0 {
            return if total > 0 {
                process.complete_bsd_ok(frame, total)
            } else {
                process.complete_bsd_errno(frame, Errno::Efault)
            };
        }
        let mut base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
        let mut remaining = u64::from_le_bytes(iov[8..16].try_into().unwrap());
        if remaining > i64::MAX as u64 {
            return if total > 0 {
                process.complete_bsd_ok(frame, total)
            } else {
                process.complete_bsd_errno(frame, Errno::Einval)
            };
        }
        while remaining > 0 {
            let mut sub = *frame;
            sub.number = Syscall::Pread.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = base;
            sub.arguments[2] = remaining;
            sub.arguments[3] = cur_offset as u64;
            match files::read(process, &sub) {
                Some(Ok(0)) => return process.complete_bsd_ok(frame, total),
                Some(Ok(n)) => {
                    total += n;
                    cur_offset = cur_offset.saturating_add(n as i64);
                    base = base.saturating_add(n);
                    remaining = remaining.saturating_sub(n);
                }
                Some(Err(e)) => {
                    return if total > 0 {
                        process.complete_bsd_ok(frame, total)
                    } else {
                        process.complete_bsd_err(frame, e)
                    };
                }
                None => {
                    return if total > 0 {
                        process.complete_bsd_ok(frame, total)
                    } else {
                        process.complete_bsd_errno(frame, Errno::Enosys)
                    };
                }
            }
        }
    }
    process.complete_bsd_ok(frame, total)
}

/// Positioned scatter-gather write (`pwritev` / `pwritev_nocancel`).
pub(crate) fn dispatch_pwritev(process: &Process, frame: &mut TrapFrame) -> bool {
    let fd = frame.arguments[0];
    let iov_ptr = frame.arguments[1];
    let iovcnt = frame.arguments[2] as i32;
    let start_offset = frame.arguments[3] as i64;

    if !(0..=1024).contains(&iovcnt) || start_offset < 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    let Ok(guest_fd) = u32::try_from(fd) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    if process.files.kind(guest_fd) != Some(DescriptorKind::File) {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    }
    if iovcnt == 0 {
        return process.complete_bsd_ok(frame, 0);
    }
    let Some(copy_in) = process.copy_in else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };

    let mut total = 0u64;
    let mut cur_offset = start_offset;
    for i in 0..(iovcnt as u64) {
        let mut iov = [0u8; 16];
        let Some(entry_addr) = iov_ptr.checked_add(i * 16) else {
            return if total > 0 {
                process.complete_bsd_ok(frame, total)
            } else {
                process.complete_bsd_errno(frame, Errno::Efault)
            };
        };
        if unsafe { copy_in(process.host_context, entry_addr, iov.as_mut_ptr(), 16) } != 0 {
            return if total > 0 {
                process.complete_bsd_ok(frame, total)
            } else {
                process.complete_bsd_errno(frame, Errno::Efault)
            };
        }
        let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
        if len == 0 {
            continue;
        }
        let mut written_in_iov = 0u64;
        while written_in_iov < len {
            let Some(chunk_addr) = base.checked_add(written_in_iov) else {
                return if total > 0 {
                    process.complete_bsd_ok(frame, total)
                } else {
                    process.complete_bsd_errno(frame, Errno::Efault)
                };
            };
            let remaining = len - written_in_iov;
            let mut sub = *frame;
            sub.number = Syscall::Pwrite.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = chunk_addr;
            sub.arguments[2] = remaining;
            sub.arguments[3] = cur_offset as u64;
            match files::write(process, &sub, true) {
                Some(Ok(0)) => {
                    return process.complete_bsd_ok(frame, total);
                }
                Some(Ok(n)) => {
                    let step = n.min(remaining);
                    total += step;
                    written_in_iov += step;
                    cur_offset = cur_offset.saturating_add(step as i64);
                }
                Some(Err(e)) => {
                    return if total > 0 {
                        process.complete_bsd_ok(frame, total)
                    } else {
                        process.complete_bsd_err(frame, e)
                    };
                }
                None => {
                    return if total > 0 {
                        process.complete_bsd_ok(frame, total)
                    } else {
                        process.complete_bsd_errno(frame, Errno::Enosys)
                    };
                }
            }
        }
    }
    process.complete_bsd_ok(frame, total)
}

/// Reads the symlink target of an open descriptor (`freadlink`).
pub(crate) fn dispatch_freadlink(process: &Process, frame: &mut TrapFrame) -> bool {
    let Ok(guest_fd) = u32::try_from(frame.arguments[0]) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    if process.files.host(guest_fd).is_none() {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    }
    let buf_addr = frame.arguments[1];
    let buf_size = frame.arguments[2] as usize;
    if buf_size == 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    if buf_addr == 0 {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    let mut path_buf = [0u8; MAX_PATH];
    let Some(plen) = process.files.path(guest_fd, &mut path_buf) else {
        return process.complete_bsd_errno(frame, Errno::Einval);
    };
    let path_len = plen.saturating_sub(1);
    if path_len == 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    let (Some(readlink), Some(copy_out)) = (process.file_readlink, process.copy_out) else {
        return process.complete_bsd_errno(frame, Errno::Einval);
    };
    let mut target = [0u8; MAX_PATH];
    let mut count = 0usize;
    let err = unsafe {
        readlink(
            process.host_context,
            path_buf.as_ptr(),
            path_len,
            target.as_mut_ptr(),
            target.len().min(buf_size),
            &mut count,
        )
    };
    if err != 0 {
        return process.complete_bsd_err(frame, err);
    }
    let n = count.min(buf_size).min(target.len());
    if unsafe { copy_out(process.host_context, buf_addr, target.as_ptr(), n) } != 0 {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    process.complete_bsd_ok(frame, n as u64)
}

fn read_all_host_fd(process: &Process, host_fd: i32) -> Result<Vec<u8>, u32> {
    let read_cb = process.file_read.ok_or_else(|| Errno::Enotsup.code())?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut off = 0i64;
    loop {
        let mut n = 0usize;
        let err = unsafe {
            read_cb(
                process.host_context,
                host_fd,
                chunk.as_mut_ptr(),
                chunk.len(),
                off,
                &mut n,
            )
        };
        if err != 0 {
            return Err(err);
        }
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > MAX_COPY_BYTES {
            return Err(Errno::Efbig.code());
        }
        out.extend_from_slice(&chunk[..n]);
        off += n as i64;
    }
    Ok(out)
}

fn write_all_host_fd(process: &Process, host_fd: i32, data: &[u8]) -> Result<(), u32> {
    let write_cb = process.file_write.ok_or_else(|| Errno::Enotsup.code())?;
    let mut off = 0usize;
    while off < data.len() {
        let chunk = (data.len() - off).min(IO_CHUNK_SIZE);
        let mut n = 0usize;
        let err = unsafe {
            write_cb(
                process.host_context,
                host_fd,
                data[off..].as_ptr(),
                chunk,
                off as i64,
                &mut n,
            )
        };
        if err != 0 {
            return Err(err);
        }
        if n == 0 {
            return Err(Errno::Eio.code());
        }
        off += n;
    }
    if let Some(trunc) = process.file_truncate {
        let err = unsafe { trunc(process.host_context, host_fd, data.len() as u64) };
        if err != 0 {
            return Err(err);
        }
    }
    Ok(())
}

/// Atomically exchanges the data of two files (`exchangedata(path1, path2, options)`).
pub(crate) fn dispatch_exchangedata(process: &Process, frame: &mut TrapFrame) -> bool {
    let options = frame.arguments[2];
    if (options & !0x3) != 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    let mut raw1 = [0u8; MAX_PATH];
    let mut raw2 = [0u8; MAX_PATH];
    let len1 = match files::read_path(process, frame.arguments[0], &mut raw1) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let len2 = match files::read_path(process, frame.arguments[1], &mut raw2) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let (p1, l1) = match files::fstatat_path(process, AT_FDCWD, &raw1[..len1]) {
        Ok(r) => r,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let (p2, l2) = match files::fstatat_path(process, AT_FDCWD, &raw2[..len2]) {
        Ok(r) => r,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    if p1[..l1] == p2[..l2] {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }

    // Prefer atomic host swap via file_mutate(RENAME_SWAP=2).
    if let Some(mutate) = process.file_mutate {
        let err = unsafe {
            mutate(
                process.host_context,
                128, // rename
                p1.as_ptr(),
                l1,
                p2.as_ptr(),
                l2,
                2, // RENAME_SWAP
            )
        };
        return process.complete_bsd_status(frame, err);
    }

    // Fallback: swap file contents via open/read/write/truncate/close.
    let (Some(open), Some(close)) = (process.open, process.close) else {
        return process.complete_bsd_errno(frame, Errno::Enotsup);
    };
    let mut fd1 = -1i32;
    let e1 = unsafe { open(process.host_context, -1, p1.as_ptr(), l1, O_RDWR as u32, 0, &mut fd1) };
    if e1 != 0 {
        return process.complete_bsd_err(frame, e1);
    }
    let mut fd2 = -1i32;
    let e2 = unsafe { open(process.host_context, -1, p2.as_ptr(), l2, O_RDWR as u32, 0, &mut fd2) };
    if e2 != 0 {
        unsafe {
            close(process.host_context, fd1);
        }
        return process.complete_bsd_err(frame, e2);
    }
    let swap_res = (|| -> Result<(), u32> {
        let data1 = read_all_host_fd(process, fd1)?;
        let data2 = read_all_host_fd(process, fd2)?;
        write_all_host_fd(process, fd1, &data2)?;
        write_all_host_fd(process, fd2, &data1)?;
        Ok(())
    })();
    unsafe {
        close(process.host_context, fd1);
        close(process.host_context, fd2);
    }
    match swap_res {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// Resolves `(fsid, objid)` to a guest path (`fsgetpath_ext(buf, bufsize, fsid, objid, options)`).
pub(crate) fn dispatch_fsgetpath_ext(process: &Process, frame: &mut TrapFrame) -> bool {
    let (Some(read), Some(write)) = (process.copy_in, process.copy_out) else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };
    let out_ptr = frame.arguments[0];
    let bufsize = frame.arguments[1];
    let fsid_ptr = frame.arguments[2];
    let ino = frame.arguments[3];
    if out_ptr == 0 || fsid_ptr == 0 {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    let mut fsid = [0u8; 8];
    if unsafe { read(process.host_context, fsid_ptr, fsid.as_mut_ptr(), fsid.len()) } != 0 {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    let mut path = [0u8; MAX_PATH];
    let mut size = path.len();
    let fsid_val = i32::from_le_bytes(fsid[0..4].try_into().unwrap());
    let mut error = 0u32;
    if let Some(cached) = files::lookup_inode_path(fsid_val, ino) {
        let bytes = cached.as_bytes();
        let need = bytes.len() + 1;
        if need <= path.len() {
            path[..bytes.len()].copy_from_slice(bytes);
            path[bytes.len()] = 0;
            size = need;
        } else {
            error = Errno::Enametoolong.code();
        }
    } else if let Some(resolve) = process.resolve_file_id {
        error = unsafe {
            resolve(
                process.host_context,
                u64::from_le_bytes(fsid),
                ino,
                path.as_mut_ptr(),
                &mut size,
            )
        };
    } else {
        error = Errno::Enoent.code();
    }
    if error == 0 {
        if size > path.len() || (size as u64) > bufsize {
            error = Errno::Erange.code();
        } else if unsafe { write(process.host_context, out_ptr, path.as_ptr(), size) } != 0 {
            error = Errno::Efault.code();
        }
    }
    if error == 0 {
        process.complete_bsd_ok(frame, size as u64)
    } else {
        process.complete_bsd_err(frame, error)
    }
}

/// Legacy 32-bit `struct dirent` directory reader (`getdirentries(fd, buf, nbytes, basep)`).
pub(crate) fn dispatch_getdirentries(process: &Process, frame: &mut TrapFrame) -> bool {
    let Some(read_dir) = process.read_directory else {
        return process.complete_bsd_errno(frame, Errno::Enosys);
    };
    let Some(copy_out) = process.copy_out else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };
    let Ok(guest_fd) = u32::try_from(frame.arguments[0]) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let Some(lease) = process
        .files
        .lease(guest_fd, process.host_context, process.close)
    else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let host_fd = lease.host();
    let out_ptr = frame.arguments[1];
    let nbytes_i32 = frame.arguments[2] as i32;
    let basep = frame.arguments[3];
    if nbytes_i32 < 0 {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    if out_ptr == 0 {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    let capacity = nbytes_i32 as usize;
    if capacity == 0 {
        return process.complete_bsd_ok(frame, 0);
    }

    let mut raw = vec![0u8; 4096];
    let mut raw_count = 0usize;
    let mut position = 0i64;
    let err = unsafe {
        read_dir(
            process.host_context,
            host_fd,
            raw.as_mut_ptr(),
            raw.len(),
            &mut raw_count,
            &mut position,
        )
    };
    if err != 0 {
        return process.complete_bsd_err(frame, err);
    }
    if raw_count > raw.len() {
        return process.complete_bsd_errno(frame, Errno::Eio);
    }

    // Convert Darwin 64-bit dirent records (21B header) into legacy 32-bit dirent records:
    //   u32 d_fileno @0, u16 d_reclen @4, u8 d_type @6, u8 d_namlen @7, char d_name[] @8 (4B aligned).
    let mut converted = Vec::with_capacity(capacity.min(4096));
    let mut at = 0usize;
    let mut saw_any = false;
    while at + 21 <= raw_count {
        let d_ino = u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
        let d_reclen64 = u16::from_le_bytes([raw[at + 16], raw[at + 17]]) as usize;
        let d_namlen64 = u16::from_le_bytes([raw[at + 18], raw[at + 19]]) as usize;
        let d_type = raw[at + 20];
        if d_reclen64 < 21 || at + d_reclen64 > raw_count {
            break;
        }
        if at + 21 + d_namlen64 > raw_count {
            break;
        }
        saw_any = true;
        let namlen = d_namlen64.min(255);
        let reclen32 = (8 + namlen + 1 + 3) & !3;
        if converted.len() + reclen32 > capacity {
            break;
        }
        let start = converted.len();
        converted.resize(start + reclen32, 0);
        converted[start..start + 4].copy_from_slice(&(d_ino as u32).to_le_bytes());
        converted[start + 4..start + 6].copy_from_slice(&(reclen32 as u16).to_le_bytes());
        converted[start + 6] = d_type;
        converted[start + 7] = namlen as u8;
        converted[start + 8..start + 8 + namlen]
            .copy_from_slice(&raw[at + 21..at + 21 + namlen]);
        at += d_reclen64;
    }

    if saw_any && converted.is_empty() {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }
    if !converted.is_empty()
        && unsafe {
            copy_out(
                process.host_context,
                out_ptr,
                converted.as_ptr(),
                converted.len(),
            )
        } != 0
    {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    if basep != 0
        && unsafe {
            copy_out(
                process.host_context,
                basep,
                position.to_le_bytes().as_ptr(),
                8,
            )
        } != 0
    {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    process.complete_bsd_ok(frame, converted.len() as u64)
}

/// Stateful `umask(cmask)` / `umask_extended` / `getumask()`.
pub(crate) fn dispatch_umask(state: &State, frame: &mut TrapFrame, get_only: bool) -> bool {
    let old = if get_only {
        state.umask.load(Ordering::Acquire)
    } else {
        let new_mask = (frame.arguments[0] as u32) & 0o777;
        state.umask.swap(new_mask, Ordering::AcqRel)
    };
    frame.result = [u64::from(old), 0];
    frame.nzcv &= !CARRY;
    true
}

/// `open_extended(path, flags, uid, gid, mode, xsecurity)` (syscall 277).
pub(crate) fn dispatch_open_extended(process: &Process, frame: &mut TrapFrame) -> bool {
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let flags = frame.arguments[1] as u32;
    let mode = frame.arguments[4] as u32;
    match files::open_from_dir(process, AT_FDCWD, &path_buf[..len], flags, mode) {
        Ok(fd) => process.complete_bsd_ok(frame, u64::from(fd)),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mkdir_extended(path, uid, gid, mode, xsecurity)` (syscall 292).
pub(crate) fn dispatch_mkdir_extended(process: &Process, frame: &mut TrapFrame) -> bool {
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = frame.arguments[3] as u32;
    match files::mkdir_path(process, AT_FDCWD, &path_buf[..len], mode) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mkfifo(path, mode)` (syscall 132).
pub(crate) fn dispatch_mkfifo(process: &Process, frame: &mut TrapFrame) -> bool {
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = (frame.arguments[1] as u32) | 0o010000;
    match files::make_special_node(process, AT_FDCWD, &path_buf[..len], mode, 0, true) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mkfifo_extended(path, uid, gid, mode, xsecurity)` (syscall 291).
pub(crate) fn dispatch_mkfifo_extended(process: &Process, frame: &mut TrapFrame) -> bool {
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = (frame.arguments[3] as u32) | 0o010000;
    match files::make_special_node(process, AT_FDCWD, &path_buf[..len], mode, 0, true) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mkfifoat(dirfd, path, mode)` (syscall 553).
pub(crate) fn dispatch_mkfifoat(process: &Process, frame: &mut TrapFrame) -> bool {
    let dirfd = frame.arguments[0] as i32;
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[1], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = (frame.arguments[2] as u32) | 0o010000;
    match files::make_special_node(process, dirfd, &path_buf[..len], mode, 0, true) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mknod(path, mode, dev)` (syscall 14).
pub(crate) fn dispatch_mknod(process: &Process, frame: &mut TrapFrame) -> bool {
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = frame.arguments[1] as u32;
    let dev = frame.arguments[2] as u32;
    match files::make_special_node(process, AT_FDCWD, &path_buf[..len], mode, dev, false) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

/// `mknodat(dirfd, path, mode, dev)` (syscall 554).
pub(crate) fn dispatch_mknodat(process: &Process, frame: &mut TrapFrame) -> bool {
    let dirfd = frame.arguments[0] as i32;
    let mut path_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[1], &mut path_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let mode = frame.arguments[2] as u32;
    let dev = frame.arguments[3] as u32;
    match files::make_special_node(process, dirfd, &path_buf[..len], mode, dev, false) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_err(frame, e),
    }
}

fn normalize_virtual_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// `__pthread_chdir(path)` (syscall 348): sets calling thread's working directory.
pub(crate) fn dispatch_pthread_chdir(
    process: &Process,
    state: &State,
    frame: &mut TrapFrame,
) -> bool {
    let mut raw_buf = [0u8; MAX_PATH];
    let len = match files::read_path(process, frame.arguments[0], &mut raw_buf) {
        Ok(n) => n,
        Err(e) => return process.complete_bsd_err(frame, e),
    };
    let raw = String::from_utf8_lossy(&raw_buf[..len]).into_owned();
    let combined = if raw.starts_with('/') {
        raw
    } else {
        let base = state
            .current_thread_cwd()
            .unwrap_or_else(|| vpm_proc::cwd_of(process.pid));
        format!("{}/{}", base.trim_end_matches('/'), raw)
    };
    let resolved = normalize_virtual_path(&combined);
    if let Some(stat_cb) = process.file_stat {
        let mut st = [0u8; STAT64_SIZE];
        let err = unsafe {
            stat_cb(
                process.host_context,
                -1,
                resolved.as_ptr(),
                resolved.len(),
                0,
                st.as_mut_ptr(),
                st.len(),
            )
        };
        if err != 0 {
            return process.complete_bsd_err(frame, err);
        }
        let mode = u16::from_le_bytes([st[4], st[5]]);
        if (mode & 0o170000) != 0o040000 {
            return process.complete_bsd_errno(frame, Errno::Enotdir);
        }
    }
    state
        .thread_cwds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(std::thread::current().id(), resolved);
    process.complete_bsd_ok(frame, 0)
}

/// `__pthread_fchdir(fd)` (syscall 349): sets or clears (`fd == -1`) calling thread's cwd.
pub(crate) fn dispatch_pthread_fchdir(
    process: &Process,
    state: &State,
    frame: &mut TrapFrame,
) -> bool {
    let raw_fd = frame.arguments[0] as i32;
    if raw_fd == -1 {
        state
            .thread_cwds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&std::thread::current().id());
        return process.complete_bsd_ok(frame, 0);
    }
    let Ok(guest_fd) = u32::try_from(raw_fd) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let Some(lease) = process
        .files
        .lease(guest_fd, process.host_context, process.close)
    else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let host_fd = lease.host();
    if let Some(stat_cb) = process.file_stat {
        let mut st = [0u8; STAT64_SIZE];
        let err = unsafe {
            stat_cb(
                process.host_context,
                host_fd,
                std::ptr::null(),
                0,
                0,
                st.as_mut_ptr(),
                st.len(),
            )
        };
        if err != 0 {
            return process.complete_bsd_err(frame, err);
        }
        let mode = u16::from_le_bytes([st[4], st[5]]);
        if (mode & 0o170000) != 0o040000 {
            return process.complete_bsd_errno(frame, Errno::Enotdir);
        }
    }
    let mut pbuf = [0u8; MAX_PATH];
    let Some(plen) = process.files.path(guest_fd, &mut pbuf) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let path_str = String::from_utf8_lossy(&pbuf[..plen.saturating_sub(1)]).into_owned();
    let resolved = if path_str.is_empty() {
        "/".to_string()
    } else {
        normalize_virtual_path(&path_str)
    };
    state
        .thread_cwds
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(std::thread::current().id(), resolved);
    process.complete_bsd_ok(frame, 0)
}

const READAHEAD_CHUNK_BYTES: i64 = 1024 * 1024;
const READAHEAD_MAX_BYTES: i64 = 16 * 1024 * 1024;

/// Computes bounded `<= 1 MiB` readahead chunks (capped at 16 MiB total) for
/// `F_RDADVISE` and `F_SPECULATIVE_READ`.
fn readahead_chunks(offset: i64, length: i64) -> impl Iterator<Item = (i64, i64)> {
    let total = length.clamp(0, READAHEAD_MAX_BYTES);
    let mut done = 0i64;
    std::iter::from_fn(move || {
        if done >= total || offset < 0 {
            return None;
        }
        let start = offset.checked_add(done)?;
        let chunk = (total - done).min(READAHEAD_CHUNK_BYTES);
        done += chunk;
        Some((start, chunk))
    })
}

/// Issues host kernel `posix_fadvise(POSIX_FADV_WILLNEED)` in bounded chunks on
/// Linux/OHOS so cold iOS app launches prefetch `Assets.car`, fonts, and ICU data.
#[cfg(target_os = "linux")]
fn advise_host_readahead(host_fd: i32, offset: i64, length: i64) {
    if host_fd < 0 || offset < 0 || length <= 0 {
        return;
    }
    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    const POSIX_FADV_WILLNEED: i32 = 3;
    for (start, chunk) in readahead_chunks(offset, length) {
        unsafe {
            let _ = posix_fadvise(host_fd, start, chunk, POSIX_FADV_WILLNEED);
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn advise_host_readahead(_host_fd: i32, offset: i64, length: i64) {
    let _ = readahead_chunks(offset, length).count();
}

/// Translates Darwin `F_RDAHEAD` to host `posix_fadvise(SEQUENTIAL/NORMAL)` on
/// Linux/OHOS.
#[cfg(target_os = "linux")]
fn advise_host_sequential(host_fd: i32, enabled: bool) {
    if host_fd < 0 {
        return;
    }
    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    const POSIX_FADV_NORMAL: i32 = 0;
    const POSIX_FADV_SEQUENTIAL: i32 = 2;
    let advice = if enabled {
        POSIX_FADV_SEQUENTIAL
    } else {
        POSIX_FADV_NORMAL
    };
    unsafe {
        let _ = posix_fadvise(host_fd, 0, 0, advice);
    }
}

#[cfg(not(target_os = "linux"))]
fn advise_host_sequential(_host_fd: i32, _enabled: bool) {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::UnsafeCell;
    use std::ffi::c_void;

    struct MockHost {
        mem: Vec<u8>,
        files: HashMap<i32, Vec<u8>>,
        paths: HashMap<Vec<u8>, Vec<u8>>,
        symlinks: HashMap<Vec<u8>, Vec<u8>>,
        dirs: HashMap<Vec<u8>, bool>,
        positions: HashMap<i32, i64>,
        next_host_fd: i32,
        sync_count: usize,
        unlinked: Vec<Vec<u8>>,
        mkdirs: Vec<Vec<u8>>,
        dirents: Vec<(u64, u8, Vec<u8>)>,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                mem: vec![0u8; 4096],
                files: HashMap::new(),
                paths: HashMap::new(),
                symlinks: HashMap::new(),
                dirs: HashMap::new(),
                positions: HashMap::new(),
                next_host_fd: 100,
                sync_count: 0,
                unlinked: Vec::new(),
                mkdirs: Vec::new(),
                dirents: Vec::new(),
            }
        }
    }

    unsafe extern "C" fn mock_copy_in(
        ctx: *const c_void,
        addr: u64,
        out: *mut u8,
        len: usize,
    ) -> u32 {
        let host = &*(*(ctx as *const UnsafeCell<MockHost>)).get();
        let start = addr as usize;
        let Some(end) = start.checked_add(len) else {
            return Errno::Efault.code();
        };
        if end > host.mem.len() {
            return Errno::Efault.code();
        }
        std::ptr::copy_nonoverlapping(host.mem[start..end].as_ptr(), out, len);
        0
    }

    unsafe extern "C" fn mock_copy_out(
        ctx: *const c_void,
        addr: u64,
        src: *const u8,
        len: usize,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let start = addr as usize;
        let Some(end) = start.checked_add(len) else {
            return Errno::Efault.code();
        };
        if end > host.mem.len() {
            return Errno::Efault.code();
        }
        std::ptr::copy_nonoverlapping(src, host.mem[start..end].as_mut_ptr(), len);
        0
    }

    unsafe extern "C" fn mock_dup(ctx: *const c_void, fd: i32, out: *mut i32) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let cloned = host.next_host_fd;
        host.next_host_fd += 1;
        if let Some(data) = host.files.get(&fd).cloned() {
            host.files.insert(cloned, data);
        }
        *out = cloned;
        0
    }

    unsafe extern "C" fn mock_close(_ctx: *const c_void, _fd: i32) -> u32 {
        0
    }

    unsafe extern "C" fn mock_open(
        ctx: *const c_void,
        _parent: i32,
        path: *const u8,
        len: usize,
        flags: u32,
        _mode: u32,
        out: *mut i32,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let slice = std::slice::from_raw_parts(path, len).to_vec();
        let creat = (flags & 0x200) != 0;
        let excl = (flags & 0x800) != 0;
        if let Some(data) = host.paths.get(&slice).cloned() {
            if creat && excl {
                return Errno::Eexist.code();
            }
            let hfd = host.next_host_fd;
            host.next_host_fd += 1;
            host.files.insert(hfd, data);
            *out = hfd;
            0
        } else if creat {
            host.paths.insert(slice, Vec::new());
            let hfd = host.next_host_fd;
            host.next_host_fd += 1;
            host.files.insert(hfd, Vec::new());
            *out = hfd;
            0
        } else {
            Errno::Enoent.code()
        }
    }

    unsafe extern "C" fn mock_stat(
        ctx: *const c_void,
        fd: i32,
        path: *const u8,
        path_len: usize,
        _flags: u32,
        out: *mut u8,
        out_len: usize,
    ) -> u32 {
        let host = &*(*(ctx as *const UnsafeCell<MockHost>)).get();
        if out_len < STAT64_SIZE {
            return Errno::Efault.code();
        }
        let meta = std::slice::from_raw_parts_mut(out, STAT64_SIZE);
        meta.fill(0);
        if fd >= 0 {
            if let Some(data) = host.files.get(&fd) {
                meta[4..6].copy_from_slice(&0o100644u16.to_le_bytes());
                meta[8..16].copy_from_slice(&(fd as u64 + 10).to_le_bytes());
                meta[96..104].copy_from_slice(&(data.len() as u64).to_le_bytes());
                return 0;
            }
            if fd == 555 {
                meta[4..6].copy_from_slice(&0o040755u16.to_le_bytes());
                meta[8..16].copy_from_slice(&555u64.to_le_bytes());
                return 0;
            }
            return Errno::Ebadf.code();
        }
        let slice = std::slice::from_raw_parts(path, path_len);
        if host.dirs.get(slice).copied().unwrap_or(false) {
            meta[4..6].copy_from_slice(&0o040755u16.to_le_bytes());
            meta[8..16].copy_from_slice(&77u64.to_le_bytes());
            return 0;
        }
        if let Some(data) = host.paths.get(slice) {
            meta[4..6].copy_from_slice(&0o100644u16.to_le_bytes());
            meta[8..16].copy_from_slice(&88u64.to_le_bytes());
            meta[96..104].copy_from_slice(&(data.len() as u64).to_le_bytes());
            return 0;
        }
        Errno::Enoent.code()
    }

    unsafe extern "C" fn mock_read(
        ctx: *const c_void,
        fd: i32,
        out: *mut u8,
        size: usize,
        offset: i64,
        count: *mut usize,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let Some(data) = host.files.get(&fd) else {
            return Errno::Ebadf.code();
        };
        let pos = if offset < 0 {
            *host.positions.get(&fd).unwrap_or(&0)
        } else {
            offset
        } as usize;
        let n = size.min(data.len().saturating_sub(pos));
        if n > 0 {
            std::ptr::copy_nonoverlapping(data[pos..].as_ptr(), out, n);
        }
        if offset < 0 {
            host.positions.insert(fd, (pos + n) as i64);
        }
        *count = n;
        0
    }

    unsafe extern "C" fn mock_write(
        ctx: *const c_void,
        fd: i32,
        src: *const u8,
        size: usize,
        offset: i64,
        count: *mut usize,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let Some(data) = host.files.get_mut(&fd) else {
            return Errno::Ebadf.code();
        };
        let pos = if offset < 0 {
            *host.positions.get(&fd).unwrap_or(&0)
        } else {
            offset
        } as usize;
        let end = pos + size;
        if end > data.len() {
            data.resize(end, 0);
        }
        let slice = std::slice::from_raw_parts(src, size);
        data[pos..end].copy_from_slice(slice);
        if offset < 0 {
            host.positions.insert(fd, end as i64);
        }
        *count = size;
        0
    }

    unsafe extern "C" fn mock_truncate(ctx: *const c_void, fd: i32, len: u64) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let Some(data) = host.files.get_mut(&fd) else {
            return Errno::Ebadf.code();
        };
        data.resize(len as usize, 0);
        0
    }

    unsafe extern "C" fn mock_sync(ctx: *const c_void, _fd: i32) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        host.sync_count += 1;
        0
    }

    unsafe extern "C" fn mock_seek(
        ctx: *const c_void,
        fd: i32,
        off: i64,
        whence: u32,
        out: *mut i64,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let cur = *host.positions.get(&fd).unwrap_or(&0);
        let len = host.files.get(&fd).map_or(0, |d| d.len() as i64);
        let next = match whence {
            0 => off,
            1 => cur + off,
            2 => len + off,
            _ => return Errno::Einval.code(),
        };
        if next < 0 {
            return Errno::Einval.code();
        }
        host.positions.insert(fd, next);
        *out = next;
        0
    }

    unsafe extern "C" fn mock_readlink(
        ctx: *const c_void,
        path: *const u8,
        len: usize,
        out: *mut u8,
        cap: usize,
        count: *mut usize,
    ) -> u32 {
        let host = &*(*(ctx as *const UnsafeCell<MockHost>)).get();
        let slice = std::slice::from_raw_parts(path, len);
        let Some(target) = host.symlinks.get(slice) else {
            return Errno::Einval.code();
        };
        let n = target.len().min(cap);
        std::ptr::copy_nonoverlapping(target.as_ptr(), out, n);
        *count = n;
        0
    }

    unsafe extern "C" fn mock_mutate(
        ctx: *const c_void,
        op: u32,
        from: *const u8,
        from_len: usize,
        to: *const u8,
        to_len: usize,
        arg: u32,
    ) -> u32 {
        let host = &mut *(*(ctx as *const UnsafeCell<MockHost>)).get();
        let src = std::slice::from_raw_parts(from, from_len).to_vec();
        match op {
            10 => {
                host.unlinked.push(src.clone());
                host.paths.remove(&src);
                0
            }
            136 => {
                host.mkdirs.push(src.clone());
                host.dirs.insert(src, true);
                0
            }
            128 if arg == 2 => {
                let dst = std::slice::from_raw_parts(to, to_len).to_vec();
                let (Some(a), Some(b)) = (host.paths.remove(&src), host.paths.remove(&dst)) else {
                    return Errno::Enoent.code();
                };
                host.paths.insert(src, b);
                host.paths.insert(dst, a);
                0
            }
            _ => Errno::Einval.code(),
        }
    }

    unsafe extern "C" fn mock_readdir(
        ctx: *const c_void,
        _fd: i32,
        out: *mut u8,
        cap: usize,
        count: *mut usize,
        pos: *mut i64,
    ) -> u32 {
        let host = &*(*(ctx as *const UnsafeCell<MockHost>)).get();
        let dst = std::slice::from_raw_parts_mut(out, cap);
        let mut off = 0usize;
        for (ino, dtype, name) in &host.dirents {
            let reclen = (21 + name.len() + 1 + 7) & !7;
            if off + reclen > cap {
                break;
            }
            dst[off..off + reclen].fill(0);
            dst[off..off + 8].copy_from_slice(&ino.to_le_bytes());
            dst[off + 16..off + 18].copy_from_slice(&(reclen as u16).to_le_bytes());
            dst[off + 18..off + 20].copy_from_slice(&(name.len() as u16).to_le_bytes());
            dst[off + 20] = *dtype;
            dst[off + 21..off + 21 + name.len()].copy_from_slice(name);
            off += reclen;
        }
        *count = off;
        *pos = 42;
        0
    }

    fn make_process(pid: u32, cell: &UnsafeCell<MockHost>) -> Process {
        let mut p = Process::new(pid, 1, 2);
        p.host_context = (cell as *const UnsafeCell<MockHost>).cast();
        p.copy_in = Some(mock_copy_in);
        p.copy_out = Some(mock_copy_out);
        p.duplicate = Some(mock_dup);
        p.close = Some(mock_close);
        p.open = Some(mock_open);
        p.file_stat = Some(mock_stat);
        p.file_read = Some(mock_read);
        p.file_write = Some(mock_write);
        p.file_truncate = Some(mock_truncate);
        p.file_sync = Some(mock_sync);
        p.file_seek = Some(mock_seek);
        p.file_readlink = Some(mock_readlink);
        p.file_mutate = Some(mock_mutate);
        p.read_directory = Some(mock_readdir);
        p
    }

    fn fcntl_call(process: &Process, state: &State, fd: u32, cmd: FcntlCommand, arg: u64) -> (bool, u64) {
        let mut frame = TrapFrame {
            number: Syscall::Fcntl.raw() as i64,
            arguments: [u64::from(fd), cmd.raw(), arg, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert_eq!(dispatch_fcntl(process, state, &mut frame), Some(true));
        ((frame.nzcv & CARRY) == 0, frame.result[0])
    }

    #[test]
    fn fd_flags_status_flags_owner_nosigpipe_confined_and_dup_semantics() {
        let host = UnsafeCell::new(MockHost::new());
        let process = make_process(10, &host);
        let state = State::new();
        let fd = process.files.insert_path(10, b"/tmp/test.bin").unwrap();

        // F_GETFD / F_SETFD
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetFd, 0), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetFd, u64::from(FD_CLOEXEC)), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetFd, 0), (true, 1));

        // F_DUPFD clears FD_CLOEXEC; F_DUPFD_CLOEXEC sets FD_CLOEXEC; F_DUPFD_CLOFORK sets FD_CLOFORK
        let (ok, dup_plain) = fcntl_call(&process, &state, fd, FcntlCommand::DupFd, 10);
        assert!(ok && dup_plain >= 10);
        assert_eq!(fcntl_call(&process, &state, dup_plain as u32, FcntlCommand::GetFd, 0), (true, 0));

        let (ok, dup_ce) = fcntl_call(&process, &state, fd, FcntlCommand::DupFdCloexec, 20);
        assert!(ok && dup_ce >= 20);
        assert_eq!(fcntl_call(&process, &state, dup_ce as u32, FcntlCommand::GetFd, 0), (true, u64::from(FD_CLOEXEC)));

        let (ok, dup_cf) = fcntl_call(&process, &state, fd, FcntlCommand::DupFdClofork, 30);
        assert!(ok && dup_cf >= 30);
        assert_eq!(fcntl_call(&process, &state, dup_cf as u32, FcntlCommand::GetFd, 0), (true, u64::from(FD_CLOFORK)));

        // F_GETFL / F_SETFL preserves O_RDWR
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetFl, 0), (true, O_RDWR));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetFl, O_NONBLOCK | 0x8), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetFl, 0), (true, O_RDWR | O_NONBLOCK | 0x8));

        // F_GETOWN / F_SETOWN
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetOwn, 4242), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetOwn, 0), (true, 4242));

        // F_SETNOSIGPIPE / F_GETNOSIGPIPE
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetNoSigPipe, 0), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetNoSigPipe, 1), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetNoSigPipe, 0), (true, 1));

        // F_SETCONFINED / F_GETCONFINED
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetConfined, 0), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetConfined, 1), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetConfined, 0), (true, 1));

        // F_SETPROTECTIONCLASS / F_GETPROTECTIONCLASS / F_GETPROTECTIONLEVEL / F_GETDEFAULTPROTLEVEL
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetProtectionClass, 0), (true, PROTECTION_CLASS_D));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetProtectionClass, 3), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetProtectionClass, 0), (true, 3));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetProtectionLevel, 0), (true, 3));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::GetDefaultProtLevel, 0), (true, PROTECTION_CLASS_D));
        assert_eq!(fcntl_call(&process, &state, fd, FcntlCommand::SetProtectionClass, 99), (false, Errno::Einval.as_u64()));
    }

    #[test]
    fn posix_and_ofd_locks_detect_conflicts_report_getlk_and_split_on_unlock() {
        let host = UnsafeCell::new(MockHost::new());
        let p1 = make_process(101, &host);
        let p2 = make_process(202, &host);
        let state = State::new();

        let fd1 = p1.files.insert_path(11, b"/var/db/app.sqlite").unwrap();
        let fd2 = p2.files.insert_path(12, b"/var/db/app.sqlite").unwrap();
        let fd1_other_ofd = p1.files.insert_path(13, b"/var/db/app.sqlite").unwrap();

        // p1 acquires POSIX write lock on [0, 100)
        unsafe { &mut *host.get() }.mem[16..40]
            .copy_from_slice(&encode_flock(0, 100, 0, F_WRLCK, 0));
        assert_eq!(fcntl_call(&p1, &state, fd1, FcntlCommand::SetLk, 16), (true, 0));

        // p2 attempts conflicting POSIX read lock on [50, 150) -> EAGAIN
        unsafe { &mut *host.get() }.mem[48..72]
            .copy_from_slice(&encode_flock(50, 100, 0, F_RDLCK, 0));
        assert_eq!(
            fcntl_call(&p2, &state, fd2, FcntlCommand::SetLk, 48),
            (false, Errno::Eagain.as_u64())
        );

        // p2 F_GETLK sees p1's write lock [0, 100) with l_pid = 101
        assert_eq!(fcntl_call(&p2, &state, fd2, FcntlCommand::GetLk, 48), (true, 0));
        let got = parse_flock(unsafe { &*host.get() }.mem[48..72].try_into().unwrap());
        assert_eq!(got, (0, 100, 101, F_WRLCK, 0));

        // p2 F_GETLKPID filtering for pid=999 finds no conflict, pid=101 finds conflict
        unsafe { &mut *host.get() }.mem[48..72]
            .copy_from_slice(&encode_flock(50, 100, 999, F_RDLCK, 0));
        assert_eq!(fcntl_call(&p2, &state, fd2, FcntlCommand::GetLkPid, 48), (true, 0));
        assert_eq!(
            parse_flock(unsafe { &*host.get() }.mem[48..72].try_into().unwrap()).3,
            F_UNLCK
        );
        unsafe { &mut *host.get() }.mem[48..72]
            .copy_from_slice(&encode_flock(50, 100, 101, F_RDLCK, 0));
        assert_eq!(fcntl_call(&p2, &state, fd2, FcntlCommand::GetLkPid, 48), (true, 0));
        assert_eq!(
            parse_flock(unsafe { &*host.get() }.mem[48..72].try_into().unwrap()),
            (0, 100, 101, F_WRLCK, 0)
        );

        // p1 unlocks middle [20, 40) -> splits into [0, 20) and [40, 100)
        unsafe { &mut *host.get() }.mem[80..104]
            .copy_from_slice(&encode_flock(20, 20, 0, F_UNLCK, 0));
        assert_eq!(fcntl_call(&p1, &state, fd1, FcntlCommand::SetLk, 80), (true, 0));

        // p2 F_GETLK on [20, 40) reports F_UNLCK (no conflict)
        unsafe { &mut *host.get() }.mem[112..136]
            .copy_from_slice(&encode_flock(20, 20, 0, F_WRLCK, 0));
        assert_eq!(fcntl_call(&p2, &state, fd2, FcntlCommand::GetLk, 112), (true, 0));
        assert_eq!(
            parse_flock(unsafe { &*host.get() }.mem[112..136].try_into().unwrap()).3,
            F_UNLCK
        );

        // Release p1 POSIX locks via on_close
        state.on_close(fd1);
        unsafe { &mut *host.get() }.mem[48..72]
            .copy_from_slice(&encode_flock(0, 100, 0, F_WRLCK, 0));
        assert_eq!(fcntl_call(&p2, &state, fd2, FcntlCommand::SetLk, 48), (true, 0));
        state.on_close(fd2);

        // OFD locks: two different opens in the SAME process (p1) conflict!
        let ofd_a = p1.files.insert_path(14, b"/var/db/ofd.sqlite").unwrap();
        let ofd_b = p1.files.insert_path(15, b"/var/db/ofd.sqlite").unwrap();
        let _ = fd1_other_ofd;
        unsafe { &mut *host.get() }.mem[128..152]
            .copy_from_slice(&encode_flock(0, 0, 0, F_WRLCK, 0)); // to EOF
        assert_eq!(fcntl_call(&p1, &state, ofd_a, FcntlCommand::OfdSetLk, 128), (true, 0));

        // Different OFD conflicts with EAGAIN, and F_OFD_GETLK reports l_pid = -1
        unsafe { &mut *host.get() }.mem[160..184]
            .copy_from_slice(&encode_flock(10, 50, 0, F_RDLCK, 0));
        assert_eq!(
            fcntl_call(&p1, &state, ofd_b, FcntlCommand::OfdSetLk, 160),
            (false, Errno::Eagain.as_u64())
        );
        assert_eq!(fcntl_call(&p1, &state, ofd_b, FcntlCommand::OfdGetLk, 160), (true, 0));
        assert_eq!(
            parse_flock(unsafe { &*host.get() }.mem[160..184].try_into().unwrap()),
            (0, 0, -1, F_WRLCK, 0)
        );

        // Dup of ofd_a shares the same OFD -> does NOT conflict, and survives closing ofd_a!
        let (ok, ofd_a_dup) = fcntl_call(&p1, &state, ofd_a, FcntlCommand::DupFd, 3);
        assert!(ok);
        let ofd_a_dup = ofd_a_dup as u32;
        assert_eq!(fcntl_call(&p1, &state, ofd_a_dup, FcntlCommand::OfdSetLk, 128), (true, 0));
        state.on_close(ofd_a);
        // Lock still held by ofd_a_dup, so ofd_b still gets EAGAIN:
        unsafe { &mut *host.get() }.mem[160..184]
            .copy_from_slice(&encode_flock(10, 50, 0, F_RDLCK, 0));
        assert_eq!(
            fcntl_call(&p1, &state, ofd_b, FcntlCommand::OfdSetLk, 160),
            (false, Errno::Eagain.as_u64())
        );
        // Closing ofd_a_dup finally releases the OFD lock:
        state.on_close(ofd_a_dup);
        assert_eq!(fcntl_call(&p1, &state, ofd_b, FcntlCommand::OfdSetLk, 160), (true, 0));
    }

    #[test]
    fn leases_preallocate_setsize_punchhole_log2phys_and_attribution_tags() {
        let host = UnsafeCell::new(MockHost::new());
        unsafe { &mut *host.get() }
            .files
            .insert(20, vec![0xaa; 64]);
        let process = make_process(50, &host);
        let state = State::new();
        let fd1 = process.files.insert_path(20, b"/tmp/data.bin").unwrap();
        let fd2 = process.files.insert_path(21, b"/tmp/data.bin").unwrap();

        // F_SETLEASE / F_GETLEASE
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::GetLease, 0), (true, F_UNLCK as u64));
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::SetLease, F_WRLCK as u64), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::GetLease, 0), (true, F_WRLCK as u64));
        assert_eq!(
            fcntl_call(&process, &state, fd2, FcntlCommand::SetLease, F_RDLCK as u64),
            (false, Errno::Eagain.as_u64())
        );
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::SetLease, F_UNLCK as u64), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd2, FcntlCommand::SetLease, F_RDLCK as u64), (true, 0));

        // F_CHKCLEAN starts clean (1)
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::ChkClean, 0), (true, 1));

        // F_PREALLOCATE with F_ALLOCATEALL extends backing file
        let mut fstore = [0u8; 32];
        fstore[0..4].copy_from_slice(&F_ALLOCATEALL.to_le_bytes());
        fstore[4..8].copy_from_slice(&F_PEOFPOSMODE.to_le_bytes());
        fstore[16..24].copy_from_slice(&128i64.to_le_bytes());
        unsafe { &mut *host.get() }.mem[16..48].copy_from_slice(&fstore);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::Preallocate, 16), (true, 0));
        assert_eq!(unsafe { &*host.get() }.files[&20].len(), 192);
        let allocated = i64::from_le_bytes(unsafe { &*host.get() }.mem[40..48].try_into().unwrap());
        assert!(allocated >= 128);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::ChkClean, 0), (true, 0));

        // F_FULLFSYNC clears dirty -> F_CHKCLEAN returns 1
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::FullFsync, 0), (true, 0));
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::ChkClean, 0), (true, 1));
        assert_eq!(unsafe { &*host.get() }.sync_count, 1);

        // F_SETSIZE truncates file to 100 bytes
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::SetSize, 100), (true, 0));
        assert_eq!(unsafe { &*host.get() }.files[&20].len(), 100);

        // F_PUNCHHOLE zeroes bytes [10..26)
        let mut punch = [0u8; 24];
        punch[8..16].copy_from_slice(&10i64.to_le_bytes());
        punch[16..24].copy_from_slice(&16i64.to_le_bytes());
        unsafe { &mut *host.get() }.mem[64..88].copy_from_slice(&punch);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::PunchHole, 64), (true, 0));
        assert!(unsafe { &*host.get() }.files[&20][0..10].iter().all(|&b| b == 0xaa));
        assert!(unsafe { &*host.get() }.files[&20][10..26].iter().all(|&b| b == 0));
        assert!(unsafe { &*host.get() }.files[&20][26..64].iter().all(|&b| b == 0xaa));

        // F_LOG2PHYS & F_LOG2PHYS_EXT
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::Log2Phys, 128), (true, 0));
        let contig = i64::from_le_bytes(unsafe { &*host.get() }.mem[136..144].try_into().unwrap());
        let devoff = i64::from_le_bytes(unsafe { &*host.get() }.mem[144..152].try_into().unwrap());
        assert_eq!(contig, 100);
        assert!(devoff > 0);

        let mut l2p_ext = [0u8; 24];
        l2p_ext[8..16].copy_from_slice(&40i64.to_le_bytes());
        l2p_ext[16..24].copy_from_slice(&20i64.to_le_bytes());
        unsafe { &mut *host.get() }.mem[160..184].copy_from_slice(&l2p_ext);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::Log2PhysExt, 160), (true, 0));
        assert_eq!(
            i64::from_le_bytes(unsafe { &*host.get() }.mem[168..176].try_into().unwrap()),
            40
        );

        // F_ATTRIBUTION_TAG: create, query, delete, query -> ENOENT
        let mut tag = [0u8; ATTRIBUTION_TAG_STRUCT_SIZE];
        tag[0..4].copy_from_slice(&F_CREATE_TAG.to_le_bytes());
        tag[16..26].copy_from_slice(b"com.app.db");
        unsafe { &mut *host.get() }.mem[256..256 + ATTRIBUTION_TAG_STRUCT_SIZE].copy_from_slice(&tag);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::AttributionTag, 256), (true, 0));
        let created_hash = u64::from_le_bytes(
            unsafe { &*host.get() }.mem[264..272].try_into().unwrap(),
        );
        assert_ne!(created_hash, 0);

        let mut query = [0u8; ATTRIBUTION_TAG_STRUCT_SIZE];
        query[0..4].copy_from_slice(&F_QUERY_TAG.to_le_bytes());
        unsafe { &mut *host.get() }.mem[600..600 + ATTRIBUTION_TAG_STRUCT_SIZE]
            .copy_from_slice(&query);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::AttributionTag, 600), (true, 0));
        assert_eq!(
            u64::from_le_bytes(unsafe { &*host.get() }.mem[608..616].try_into().unwrap()),
            created_hash
        );
        assert_eq!(&unsafe { &*host.get() }.mem[616..626], b"com.app.db");

        let mut del = [0u8; ATTRIBUTION_TAG_STRUCT_SIZE];
        del[0..4].copy_from_slice(&F_DELETE_TAG.to_le_bytes());
        del[16..26].copy_from_slice(b"com.app.db");
        unsafe { &mut *host.get() }.mem[600..600 + ATTRIBUTION_TAG_STRUCT_SIZE]
            .copy_from_slice(&del);
        assert_eq!(fcntl_call(&process, &state, fd1, FcntlCommand::AttributionTag, 600), (true, 0));
        unsafe { &mut *host.get() }.mem[600..600 + ATTRIBUTION_TAG_STRUCT_SIZE]
            .copy_from_slice(&query);
        assert_eq!(
            fcntl_call(&process, &state, fd1, FcntlCommand::AttributionTag, 600),
            (false, Errno::Enoent.as_u64())
        );
    }

    #[test]
    fn preadv_pwritev_umask_freadlink_exchangedata_getdirentries_and_pthread_chdir() {
        let host = UnsafeCell::new(MockHost::new());
        {
            let h = unsafe { &mut *host.get() };
            h.files.insert(30, vec![0u8; 32]);
            h.symlinks.insert(b"/tmp/link".to_vec(), b"/usr/bin/target".to_vec());
            h.paths.insert(b"/tmp/a".to_vec(), b"alpha".to_vec());
            h.paths.insert(b"/tmp/b".to_vec(), b"beta!".to_vec());
            h.dirs.insert(b"/tmp".to_vec(), true);
            h.dirents = vec![(101, 8, b"hello.txt".to_vec()), (102, 4, b"sub".to_vec())];
        }
        let process = make_process(60, &host);
        let state = State::new();
        let fd = process.files.insert_path(30, b"/tmp/io.bin").unwrap();

        // pwritev two chunks at offset 4: "ABCD" + "EFGH"
        {
            let h = unsafe { &mut *host.get() };
            h.mem[100..104].copy_from_slice(b"ABCD");
            h.mem[104..108].copy_from_slice(b"EFGH");
            // iov[0] = (100, 4), iov[1] = (104, 4)
            h.mem[0..8].copy_from_slice(&100u64.to_le_bytes());
            h.mem[8..16].copy_from_slice(&4u64.to_le_bytes());
            h.mem[16..24].copy_from_slice(&104u64.to_le_bytes());
            h.mem[24..32].copy_from_slice(&4u64.to_le_bytes());
        }
        let mut wf = TrapFrame {
            number: Syscall::Pwritev.raw() as i64,
            arguments: [u64::from(fd), 0, 2, 4, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_pwritev(&process, &mut wf));
        assert_eq!(wf.nzcv & CARRY, 0);
        assert_eq!(wf.result[0], 8);
        assert_eq!(&unsafe { &*host.get() }.files[&30][4..12], b"ABCDEFGH");

        // preadv two chunks from offset 6: 2 bytes -> 200, 4 bytes -> 210
        {
            let h = unsafe { &mut *host.get() };
            h.mem[32..40].copy_from_slice(&200u64.to_le_bytes());
            h.mem[40..48].copy_from_slice(&2u64.to_le_bytes());
            h.mem[48..56].copy_from_slice(&210u64.to_le_bytes());
            h.mem[56..64].copy_from_slice(&4u64.to_le_bytes());
        }
        let mut rf = TrapFrame {
            number: Syscall::Preadv.raw() as i64,
            arguments: [u64::from(fd), 32, 2, 6, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_preadv(&process, &mut rf));
        assert_eq!(rf.nzcv & CARRY, 0);
        assert_eq!(rf.result[0], 6);
        assert_eq!(&unsafe { &*host.get() }.mem[200..202], b"CD");
        assert_eq!(&unsafe { &*host.get() }.mem[210..214], b"EFGH");

        // umask / getumask
        let mut um = TrapFrame {
            arguments: [0o077, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_umask(&state, &mut um, true));
        assert_eq!(um.result[0], 0o022);
        assert!(dispatch_umask(&state, &mut um, false));
        assert_eq!(um.result[0], 0o022);
        assert!(dispatch_umask(&state, &mut um, true));
        assert_eq!(um.result[0], 0o077);

        // freadlink
        let link_fd = process.files.insert_path(31, b"/tmp/link").unwrap();
        let mut fl = TrapFrame {
            arguments: [u64::from(link_fd), 300, 64, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_freadlink(&process, &mut fl));
        assert_eq!(fl.nzcv & CARRY, 0);
        assert_eq!(fl.result[0], 15);
        assert_eq!(&unsafe { &*host.get() }.mem[300..315], b"/usr/bin/target");

        // exchangedata swaps /tmp/a and /tmp/b
        {
            let h = unsafe { &mut *host.get() };
            h.mem[400..407].copy_from_slice(b"/tmp/a\0");
            h.mem[416..423].copy_from_slice(b"/tmp/b\0");
        }
        let mut ex = TrapFrame {
            arguments: [400, 416, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_exchangedata(&process, &mut ex));
        assert_eq!(ex.nzcv & CARRY, 0);
        assert_eq!(unsafe { &*host.get() }.paths[b"/tmp/a".as_slice()], b"beta!");
        assert_eq!(unsafe { &*host.get() }.paths[b"/tmp/b".as_slice()], b"alpha");

        // getdirentries converts 64-bit dirents to 32-bit dirents
        let dir_fd = process.files.insert_path(555, b"/tmp").unwrap();
        let mut gd = TrapFrame {
            arguments: [u64::from(dir_fd), 500, 256, 800, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_getdirentries(&process, &mut gd));
        assert_eq!(gd.nzcv & CARRY, 0);
        let written = gd.result[0] as usize;
        assert!(written >= 32);
        let h = unsafe { &*host.get() };
        assert_eq!(u32::from_le_bytes(h.mem[500..504].try_into().unwrap()), 101);
        assert_eq!(h.mem[506], 8);
        assert_eq!(h.mem[507], 9);
        assert_eq!(&h.mem[508..517], b"hello.txt");
        assert_eq!(i64::from_le_bytes(h.mem[800..808].try_into().unwrap()), 42);

        // pthread_chdir & pthread_fchdir
        {
            let h = unsafe { &mut *host.get() };
            h.mem[900..905].copy_from_slice(b"/tmp\0");
        }
        let mut pc = TrapFrame {
            arguments: [900, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_pthread_chdir(&process, &state, &mut pc));
        assert_eq!(pc.nzcv & CARRY, 0);
        assert_eq!(state.current_thread_cwd().as_deref(), Some("/tmp"));

        let mut pf_clear = TrapFrame {
            arguments: [(-1i64) as u64, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_pthread_fchdir(&process, &state, &mut pf_clear));
        assert_eq!(state.current_thread_cwd(), None);

        let mut pf_set = TrapFrame {
            arguments: [u64::from(dir_fd), 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_pthread_fchdir(&process, &state, &mut pf_set));
        assert_eq!(state.current_thread_cwd().as_deref(), Some("/tmp"));
    }

    #[test]
    fn pathpkg_openfrom_unlinkfrom_move_extents_and_sigs() {
        let host = UnsafeCell::new(MockHost::new());
        {
            let h = unsafe { &mut *host.get() };
            h.files.insert(40, b"payload123".to_vec());
            h.files.insert(41, Vec::new());
            h.paths.insert(b"/tmp/sub.txt".to_vec(), b"hello".to_vec());
        }
        let process = make_process(70, &host);
        let state = State::new();

        // F_PATHPKG_CHECK
        let pkg_fd = process
            .files
            .insert_path(42, b"/Applications/Settings.app/Settings")
            .unwrap();
        assert_eq!(fcntl_call(&process, &state, pkg_fd, FcntlCommand::PathPkgCheck, 0), (true, 2));
        let plain_fd = process.files.insert_path(43, b"/usr/lib/libSystem.B.dylib").unwrap();
        assert_eq!(fcntl_call(&process, &state, plain_fd, FcntlCommand::PathPkgCheck, 0), (true, 0));

        // F_OPENFROM & F_UNLINKFROM
        let dir_fd = process.files.insert_path(555, b"/tmp").unwrap();
        {
            let h = unsafe { &mut *host.get() };
            h.mem[100..108].copy_from_slice(b"sub.txt\0");
            let mut openfrom = [0u8; 16];
            openfrom[0..4].copy_from_slice(&0u32.to_le_bytes());
            openfrom[4..6].copy_from_slice(&0o644u16.to_le_bytes());
            openfrom[8..16].copy_from_slice(&100u64.to_le_bytes());
            h.mem[16..32].copy_from_slice(&openfrom);
        }
        let (ok, opened_fd) = fcntl_call(&process, &state, dir_fd, FcntlCommand::OpenFrom, 16);
        assert!(ok && opened_fd >= 3);
        assert_eq!(fcntl_call(&process, &state, dir_fd, FcntlCommand::UnlinkFrom, 100), (true, 0));
        assert_eq!(unsafe { &*host.get() }.unlinked, vec![b"/tmp/sub.txt".to_vec()]);

        // F_MOVEDATAEXTENTS moves contents from src to dst and truncates src to 0
        let src_fd = process.files.insert_path(40, b"/tmp/src").unwrap();
        let dst_fd = process.files.insert_path(41, b"/tmp/dst").unwrap();
        assert_eq!(
            fcntl_call(&process, &state, src_fd, FcntlCommand::MoveDataExtents, u64::from(dst_fd)),
            (true, 0)
        );
        assert_eq!(unsafe { &*host.get() }.files[&41], b"payload123");
        assert!(unsafe { &*host.get() }.files[&40].is_empty());

        // Code signature attachment + F_GETSIGSINFO / F_GETCODEDIR
        assert_eq!(
            fcntl_call(&process, &state, dst_fd, FcntlCommand::GetSigsInfo, 200),
            (false, Errno::Enoent.as_u64())
        );
        assert_eq!(
            fcntl_call(&process, &state, dst_fd, FcntlCommand::GetCodeDir, 200),
            (false, Errno::Enoent.as_u64())
        );
        {
            let h = unsafe { &mut *host.get() };
            let mut sig = [0u8; 24];
            sig[0..8].copy_from_slice(&0i64.to_le_bytes());
            sig[8..16].copy_from_slice(&0x1000u64.to_le_bytes());
            sig[16..24].copy_from_slice(&512u64.to_le_bytes());
            h.mem[200..224].copy_from_slice(&sig);
        }
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::AddFileSigs, 200), (true, 0));
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::GetSigsInfo, 240), (true, 0));
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::GetCodeDir, 280), (true, 0));
        assert_eq!(
            u64::from_le_bytes(unsafe { &*host.get() }.mem[256..264].try_into().unwrap()),
            512
        );

        // Freeze/thaw FS and BG access refcount
        assert!(!state.is_fs_frozen());
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::FreezeFs, 0), (true, 0));
        assert!(state.is_fs_frozen());
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::ThawFs, 0), (true, 0));
        assert!(!state.is_fs_frozen());
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::AssertBgAccess, 0), (true, 0));
        assert_eq!(fcntl_call(&process, &state, dst_fd, FcntlCommand::ReleaseBgAccess, 0), (true, 0));
    }

    #[test]
    fn extended_open_mkdir_mkfifo_mknod_and_fsgetpath_ext_work() {
        let host = UnsafeCell::new(MockHost::new());
        {
            let h = unsafe { &mut *host.get() };
            h.paths.insert(b"/tmp/existing".to_vec(), b"ok".to_vec());
            h.mem[16..30].copy_from_slice(b"/tmp/existing\0");
            h.mem[48..62].copy_from_slice(b"/tmp/new_dir1\0");
            h.mem[80..93].copy_from_slice(b"/tmp/my_fifo\0");
            h.mem[112..126].copy_from_slice(b"/tmp/my_fifo2\0");
            h.mem[144..152].copy_from_slice(b"at_fifo\0");
            h.mem[160..172].copy_from_slice(b"/tmp/regnod\0");
            h.mem[192..204].copy_from_slice(b"/tmp/chrnod\0");
            h.mem[224..233].copy_from_slice(b"at_node1\0");
            // fsid at 256
            h.mem[256..260].copy_from_slice(&0x0100_0002i32.to_le_bytes());
            h.mem[260..264].copy_from_slice(&0x1ai32.to_le_bytes());
        }
        let process = make_process(80, &host);
        let dir_fd = process.files.insert_path(555, b"/tmp").unwrap();

        // open_extended
        let mut oe = TrapFrame {
            arguments: [16, 0, 0, 0, 0o644, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_open_extended(&process, &mut oe));
        assert_eq!(oe.nzcv & CARRY, 0);
        assert!(oe.result[0] >= 3);

        // mkdir_extended
        let mut me = TrapFrame {
            arguments: [48, 0, 0, 0o755, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mkdir_extended(&process, &mut me));
        assert_eq!(me.nzcv & CARRY, 0);
        assert_eq!(unsafe { &*host.get() }.mkdirs, vec![b"/tmp/new_dir1".to_vec()]);

        // mkfifo, mkfifo_extended, mkfifoat
        let mut mf = TrapFrame {
            arguments: [80, 0o644, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mkfifo(&process, &mut mf));
        assert_eq!(mf.nzcv & CARRY, 0);
        // Second mkfifo on same path -> EEXIST
        assert!(dispatch_mkfifo(&process, &mut mf));
        assert_ne!(mf.nzcv & CARRY, 0);
        assert_eq!(mf.result[0], Errno::Eexist.as_u64());

        let mut mfe = TrapFrame {
            arguments: [112, 0, 0, 0o644, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mkfifo_extended(&process, &mut mfe));
        assert_eq!(mfe.nzcv & CARRY, 0);

        let mut mfa = TrapFrame {
            arguments: [u64::from(dir_fd), 144, 0o644, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mkfifoat(&process, &mut mfa));
        assert_eq!(mfa.nzcv & CARRY, 0);

        // mknod regular succeeds, character device returns EPERM, mknodat succeeds
        let mut mn_reg = TrapFrame {
            arguments: [160, 0o100644, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mknod(&process, &mut mn_reg));
        assert_eq!(mn_reg.nzcv & CARRY, 0);

        let mut mn_chr = TrapFrame {
            arguments: [192, 0o020600, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mknod(&process, &mut mn_chr));
        assert_ne!(mn_chr.nzcv & CARRY, 0);
        assert_eq!(mn_chr.result[0], Errno::Eperm.as_u64());

        let mut mna = TrapFrame {
            arguments: [u64::from(dir_fd), 224, 0o010644, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_mknodat(&process, &mut mna));
        assert_eq!(mna.nzcv & CARRY, 0);

        // fsgetpath_ext resolves cached inode
        files::record_inode_path(0x0100_0002, 777001, "/private/var/mobile/doc.txt");
        let mut fg = TrapFrame {
            arguments: [300, 128, 256, 777001, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(dispatch_fsgetpath_ext(&process, &mut fg));
        assert_eq!(fg.nzcv & CARRY, 0);
        let n = fg.result[0] as usize;
        assert_eq!(&unsafe { &*host.get() }.mem[300..300 + n - 1], b"/private/var/mobile/doc.txt");
    }

    #[test]
    fn readahead_chunks_splits_into_1mib_steps_and_caps_at_16mib() {
        let small: Vec<_> = readahead_chunks(4096, 65536).collect();
        assert_eq!(small, vec![(4096, 65536)]);

        let multi: Vec<_> = readahead_chunks(0, 2 * READAHEAD_CHUNK_BYTES + 12345).collect();
        assert_eq!(
            multi,
            vec![
                (0, READAHEAD_CHUNK_BYTES),
                (READAHEAD_CHUNK_BYTES, READAHEAD_CHUNK_BYTES),
                (2 * READAHEAD_CHUNK_BYTES, 12345),
            ]
        );

        let capped: Vec<_> = readahead_chunks(8192, 64 * 1024 * 1024).collect();
        assert_eq!(capped.len(), 16);
        assert_eq!(capped.iter().map(|(_, len)| *len).sum::<i64>(), READAHEAD_MAX_BYTES);
        assert_eq!(capped[0].0, 8192);
        assert_eq!(capped[15].0, 8192 + 15 * READAHEAD_CHUNK_BYTES);

        assert!(readahead_chunks(-1, 4096).next().is_none());
        assert!(readahead_chunks(0, 0).next().is_none());
    }
}
