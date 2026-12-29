//! Shared memory entries (`mach_make_memory_entry_64`), IOSurface ports,
//! cross-process semaphores, task/host special ports, and Darwin fileports.

#[cfg(unix)]
use super::relay::{hub_sock_path, ipc_transport};
use super::state::{HubState, MachHub, PortBinding, PortObject};
use super::{GlobalPortId, SharedSemaphore};
use crate::darwin::Process;
#[cfg(all(unix, not(target_env = "ohos")))]
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(all(unix, not(target_env = "ohos")))]
use std::sync::{Mutex, OnceLock};
#[cfg(all(unix, not(target_env = "ohos")))]
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug)]
pub struct MemoryEntryInfo {
    pub fd: i32,
    pub src_addr: u64,
    pub size: u64,
    pub base_offset: u64,
    pub immutable: bool,
}

pub(super) struct MemoryEntry {
    pub(super) fd: i32,
    pub(super) owns_fd: bool,
    pub(super) src_addr: u64,
    pub(super) size: u64,
    pub(super) base_offset: u64,
    pub(super) immutable: bool,
    #[cfg(unix)]
    pub(super) shm_path: Option<String>,
    #[cfg(target_os = "macos")]
    pub(super) owns_shm_path: bool,
}

impl Drop for MemoryEntry {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.owns_fd && self.fd >= 0 {
            unsafe {
                host_close_fd(self.fd);
            }
        }
        self.fd = -1;
        #[cfg(target_os = "macos")]
        if self.owns_shm_path {
            if let Some(path) = self.shm_path.take() {
                defer_unlink_mem_entry_shm(path);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn deferred_mem_entry_unlink_queue() -> &'static Mutex<VecDeque<(Instant, String)>> {
    static QUEUE: OnceLock<Mutex<VecDeque<(Instant, String)>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(target_os = "macos")]
fn created_mem_entry_ring() -> &'static Mutex<VecDeque<(Instant, String)>> {
    static RING: OnceLock<Mutex<VecDeque<(Instant, String)>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(target_os = "macos")]
fn prune_deferred_mem_entry_shms() {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut q) = deferred_mem_entry_unlink_queue().lock() {
        while q.len() > 16
            || q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(5))
        {
            if let Some((_, old)) = q.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(target_os = "macos")]
fn defer_unlink_mem_entry_shm(path: String) {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut q) = deferred_mem_entry_unlink_queue().lock() {
        q.push_back((now, path));
        while q.len() > 16
            || q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(5))
        {
            if let Some((_, old)) = q.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(target_os = "macos")]
fn track_created_mem_entry_shm(path: String) {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut ring) = created_mem_entry_ring().lock() {
        ring.push_back((now, path));
        // Unlinking an already-opened/mmapped .shm file on macOS keeps existing
        // fds & mappings valid while guaranteeing disk space is freed as soon as
        // holders close it, even if a daemon leaks Mach port references.
        while ring.len() > 48
            || (ring.len() > 16
                && ring
                    .front()
                    .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(20)))
        {
            if let Some((_, old)) = ring.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

pub(super) struct FileportEntry {
    pub(super) host_fd: i32,
    pub(super) path: Vec<u8>,
    pub(super) kind: crate::vfs::DescriptorKind,
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "close"]
    fn host_close_fd(fd: i32) -> i32;
}

#[cfg(unix)]
fn create_cross_process_mem_entry_fd(alloc_len: u64) -> Option<(i32, String)> {
    #[cfg(target_os = "macos")]
    prune_deferred_mem_entry_shms();
    let sock_path = hub_sock_path()?;
    let dir = std::path::Path::new(&sock_path)
        .parent()?
        .join("mem_entries");
    let _ = std::fs::create_dir_all(&dir);
    static NEXT_MEM_ENTRY_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_MEM_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("me_{}_{}.shm", std::process::id(), seq));
    let path_str = path.to_string_lossy().into_owned();
    let c_path = std::ffi::CString::new(path_str.as_bytes()).ok()?;
    unsafe extern "C" {
        fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
        fn ftruncate(fd: i32, length: i64) -> i32;
    }
    #[cfg(target_os = "macos")]
    const O_CREAT_TRUNC_RDWR: i32 = 0x0002 | 0x0200 | 0x0400; // O_RDWR | O_CREAT | O_TRUNC
    #[cfg(not(target_os = "macos"))]
    const O_CREAT_TRUNC_RDWR: i32 = 0x0002 | 0x0040 | 0x0200; // O_RDWR | O_CREAT | O_TRUNC
    let fd = unsafe { open(c_path.as_ptr(), O_CREAT_TRUNC_RDWR, 0o600u32) };
    if fd < 0 {
        return None;
    }
    if unsafe { ftruncate(fd, alloc_len as i64) } != 0 {
        unsafe {
            host_close_fd(fd);
        }
        #[cfg(target_os = "macos")]
        let _ = std::fs::remove_file(&path);
        return None;
    }
    #[cfg(target_os = "macos")]
    track_created_mem_entry_shm(path_str.clone());
    Some((fd, path_str))
}

#[cfg(unix)]
pub(super) fn open_cross_process_fd(path: &str, read_only: bool) -> i32 {
    let Ok(c_path) = std::ffi::CString::new(path.as_bytes()) else {
        return -1;
    };
    unsafe extern "C" {
        fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
    }
    const O_RDONLY: i32 = 0;
    const O_RDWR: i32 = 2;
    if read_only {
        return unsafe { open(c_path.as_ptr(), O_RDONLY, 0u32) };
    }
    let fd = unsafe { open(c_path.as_ptr(), O_RDWR, 0u32) };
    if fd >= 0 {
        fd
    } else {
        unsafe { open(c_path.as_ptr(), O_RDONLY, 0u32) }
    }
}

#[cfg(unix)]
fn host_fd_to_path(fd: i32) -> Option<String> {
    if fd < 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_GETPATH: i32 = 50;
        let mut buf = [0u8; 1024];
        if unsafe { fcntl(fd, F_GETPATH, buf.as_mut_ptr()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if end > 0 {
                return std::str::from_utf8(&buf[..end]).ok().map(|s| s.to_string());
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = fd;
        None
    }
}

impl Drop for FileportEntry {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.host_fd >= 0 {
            unsafe {
                host_close_fd(self.host_fd);
            }
            self.host_fd = -1;
        }
    }
}


impl MachHub {
    /// Register or create a `mach_make_memory_entry_64` shared memory object in `MachHub`
    /// backed by an anonymous shared FD (when `process.map_file.is_some()` or `MAP_MEM_NAMED_CREATE`),
    /// returning `(entry_port, rounded_size)`.
    pub fn create_memory_entry_full(
        &self,
        process: &Process,
        req_size: u64,
        req_offset: u64,
        permission: u32,
        parent_port: u32,
    ) -> Option<(u32, u64)> {
        if req_size == 0 || req_size > (1u64 << 31) {
            return None;
        }
        let rounded_size = (req_size.checked_add(0x3fff)?) & !0x3fff;

        // Sub-range of an existing parent memory entry
        if parent_port != 0 {
            let parent_info = self.lookup_memory_entry_info(process.pid, parent_port)?;
            let dup_fd = if parent_info.fd >= 0 {
                #[cfg(unix)]
                unsafe {
                    extern "C" {
                        fn dup(fd: i32) -> i32;
                    }
                    dup(parent_info.fd)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            } else {
                -1
            };
            let port = process.ports.construct_send()?;
            let global_id = self.alloc_global_id();
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state
                .processes
                .entry(process.pid)
                .or_insert(process as *const Process as usize);
            state.ports.insert(
                global_id,
                PortObject {
                    owner_pid: 0,
                    owner_port: 0,
                    send_holders: vec![(process.pid, port)],
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (process.pid, port),
                PortBinding {
                    global_id,
                    is_send_once: false,
                },
            );
            #[cfg(unix)]
            let parent_shm_path = state
                .bindings
                .get(&(process.pid, parent_port))
                .and_then(|b| state.memory_entries.get(&b.global_id))
                .and_then(|e| e.shm_path.clone());
            let new_base_offset = parent_info.base_offset.saturating_add(req_offset);
            state.memory_entries.insert(
                global_id,
                MemoryEntry {
                    fd: dup_fd,
                    owns_fd: dup_fd >= 0,
                    src_addr: if parent_info.src_addr != 0 {
                        parent_info.src_addr.saturating_add(req_offset)
                    } else {
                        0
                    },
                    size: rounded_size,
                    base_offset: new_base_offset,
                    immutable: parent_info.immutable,
                    #[cfg(unix)]
                    shm_path: parent_shm_path.clone(),
                    #[cfg(target_os = "macos")]
                    owns_shm_path: false,
                },
            );
            drop(state);
            #[cfg(unix)]
            if let (Some(t), Some(path)) = (ipc_transport(), parent_shm_path) {
                let imm = if parent_info.immutable { 1 } else { 0 };
                let _ = t.register_service(
                    process.pid,
                    &format!("mem_entry:{}:{port:#x}", process.pid),
                    &format!("{rounded_size}:{new_base_offset}:{imm}:{path}"),
                );
            }
            return Some((port, rounded_size));
        }

        const MAX_MEMORY_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
        let named_create = (permission & 0x02_0000) != 0; // MAP_MEM_NAMED_CREATE
        let want_copy = (permission & 0x20_0000) != 0; // MAP_MEM_VM_COPY
        let page_offset = if named_create { 0 } else { req_offset & 0x3fff };
        let aligned_addr = if named_create { 0 } else { req_offset & !0x3fff };
        let alloc_len = req_size
            .checked_add(page_offset)
            .and_then(|v| v.checked_add(0x3fff))
            .map(|v| v & !0x3fff)?;
        if alloc_len == 0 || alloc_len > MAX_MEMORY_ENTRY_BYTES {
            return None;
        }

        // Allocate shared backing FD whenever either `MAP_MEM_NAMED_CREATE` is requested
        // or `process` uses real host VM mappings (`process.map_file.is_some()`).
        let use_shared_fd = named_create || process.map_file.is_some();
        let mut backing_fd = -1i32;
        #[cfg(unix)]
        let mut backing_shm_path: Option<String> = None;
        if use_shared_fd {
            #[cfg(unix)]
            let created_fd = if let Some((x_fd, x_path)) = create_cross_process_mem_entry_fd(alloc_len)
            {
                backing_shm_path = Some(x_path);
                Some(x_fd)
            } else {
                crate::iosurface::create_shared_fd(alloc_len)
            };
            #[cfg(not(unix))]
            let created_fd = crate::iosurface::create_shared_fd(alloc_len);
            if let Some(fd) = created_fd {
                if !named_create
                    && aligned_addr >= 0x4000
                    && aligned_addr.checked_add(alloc_len).is_some()
                {
                    #[cfg(unix)]
                    unsafe {
                        extern "C" {
                            fn mmap(
                                addr: *mut std::ffi::c_void,
                                len: usize,
                                prot: i32,
                                flags: i32,
                                fd: i32,
                                off: i64,
                            ) -> *mut std::ffi::c_void;
                            fn pwrite(
                                fd: i32,
                                buf: *const std::ffi::c_void,
                                count: usize,
                                offset: i64,
                            ) -> isize;
                        }
                        let mut all_pages_valid = false;
                        let mut pwrite_failed = false;
                        let mut active_fd = fd;
                        let mut retried_disk = false;
                        if let Some(read_cb) = process.copy_in {
                            // Copy through a 16 KiB bounce buffer + pwrite() instead of
                            // memcpy'ing directly into a lazy-backed memfd mmap: on ENOSPC
                            // (tmpfs/memfd pressure), a direct memcpy crashes inside
                            // libharmonios.so!hm_guest_copy_in with SIGSEGV/SIGBUS.
                            // Heap-allocate the 16 KiB bounce buffer so `create_memory_entry_full`
                            // never overflows the signal handler's `sigaltstack` when entered via
                            // `brk #0x484d` (`ProbeSignal`).
                            let mut bounce = vec![0u8; 0x4000];
                            loop {
                                all_pages_valid = true;
                                pwrite_failed = false;
                                let mut hit_enospc = false;
                                let mut off = 0u64;
                                while off < alloc_len {
                                    let rc = read_cb(
                                        process.host_context,
                                        aligned_addr + off,
                                        bounce.as_mut_ptr(),
                                        bounce.len(),
                                    );
                                    if rc != 0 {
                                        all_pages_valid = false;
                                        off += 0x4000;
                                        continue;
                                    }
                                    let mut written = 0usize;
                                    while written < bounce.len() {
                                        let n = pwrite(
                                            active_fd,
                                            bounce.as_ptr().add(written).cast(),
                                            bounce.len() - written,
                                            (off + written as u64) as i64,
                                        );
                                        if n <= 0 {
                                            if n < 0 {
                                                let err = std::io::Error::last_os_error();
                                                if err.kind() == std::io::ErrorKind::Interrupted {
                                                    continue;
                                                }
                                                if err.raw_os_error() == Some(28) {
                                                    hit_enospc = true;
                                                } else {
                                                    crate::darwin::xpc::console_line(
                                                        process,
                                                        format_args!(
                                                            "MachHub: pwrite failed off={off:#x} len={alloc_len:#x} err={err}"
                                                        ),
                                                    );
                                                }
                                            }
                                            all_pages_valid = false;
                                            pwrite_failed = true;
                                            break;
                                        }
                                        written += n as usize;
                                    }
                                    if pwrite_failed {
                                        break;
                                    }
                                    off += 0x4000;
                                }
                                if pwrite_failed && hit_enospc && !retried_disk {
                                    if let Some(disk_fd) =
                                        crate::iosurface::create_shared_fd_disk(alloc_len)
                                    {
                                        host_close_fd(active_fd);
                                        active_fd = disk_fd;
                                        retried_disk = true;
                                        continue;
                                    }
                                }
                                break;
                            }
                        }
                        if pwrite_failed {
                            host_close_fd(active_fd);
                            backing_fd = -1;
                            #[cfg(target_os = "macos")]
                            if let Some(path) = backing_shm_path.take() {
                                let _ = std::fs::remove_file(path);
                            }
                        } else {
                            // For live shared entries (`CA::Render::Shmem` / `VM_SHARE`, which
                            // often pass `VM_PROT_READ` for the peer while the creator keeps
                            // writing to its own anonymous pages), remap the creator's own pages
                            // `MAP_SHARED | MAP_FIXED` onto `active_fd` ONLY when outside the
                            // `dyld_shared_cache` slot and every page in
                            // `aligned_addr..aligned_addr + alloc_len` was validated as readable
                            // guest memory. Remapping inside `dyld_shared_cache` would clobber
                            // executable `r-x` code pages (e.g. libmalloc/libdispatch) with `rw-s`.
                            let in_shared_region = process.shared_region_base != 0
                                && aligned_addr >= process.shared_region_base
                                && aligned_addr
                                    < process.shared_region_base.saturating_add(0x1_8000_0000);
                            if !want_copy
                                && !in_shared_region
                                && all_pages_valid
                                && process.map_file.is_some()
                            {
                                const PROT_RW: i32 = 0x1 | 0x2;
                                const MAP_SHARED_FIXED: i32 = 0x01 | 0x10;
                                let mapped = mmap(
                                    aligned_addr as *mut std::ffi::c_void,
                                    alloc_len as usize,
                                    PROT_RW,
                                    MAP_SHARED_FIXED,
                                    active_fd,
                                    0,
                                );
                                if mapped.is_null() || (mapped as isize) == -1 {
                                    crate::darwin::xpc::console_line(
                                        process,
                                        format_args!(
                                            "MachHub: MAP_FIXED failed at {aligned_addr:#x} len={alloc_len:#x}"
                                        ),
                                    );
                                }
                            }
                            backing_fd = active_fd;
                        }
                    }
                } else {
                    backing_fd = fd;
                }
            }
        }

        let port = match process.ports.construct_send() {
            Some(p) => p,
            None => {
                #[cfg(unix)]
                if backing_fd >= 0 {
                    unsafe {
                        host_close_fd(backing_fd);
                    }
                }
                #[cfg(target_os = "macos")]
                if let Some(path) = backing_shm_path.take() {
                    let _ = std::fs::remove_file(path);
                }
                return None;
            }
        };
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        let immutable = !named_create && want_copy;
        state.memory_entries.insert(
            global_id,
            MemoryEntry {
                fd: backing_fd,
                owns_fd: backing_fd >= 0,
                src_addr: if named_create { 0 } else { req_offset },
                size: rounded_size,
                base_offset: page_offset,
                immutable,
                #[cfg(unix)]
                shm_path: backing_shm_path.clone(),
                #[cfg(target_os = "macos")]
                owns_shm_path: backing_shm_path.is_some(),
            },
        );
        drop(state);
        #[cfg(unix)]
        if backing_fd >= 0 {
            if let (Some(t), Some(path)) = (ipc_transport(), backing_shm_path) {
                let imm = if immutable { 1 } else { 0 };
                let _ = t.register_service(
                    process.pid,
                    &format!("mem_entry:{}:{port:#x}", process.pid),
                    &format!("{rounded_size}:{page_offset}:{imm}:{path}"),
                );
            }
        }
        Some((port, rounded_size))
    }

    /// Backwards-compatible helper used by unit tests.
    pub fn register_memory_entry(&self, process: &Process, addr: u64, size: u64) -> Option<u32> {
        let perm = if addr == 0 { 0x02_0003 } else { 0x3 };
        self.create_memory_entry_full(process, size, addr, perm, 0)
            .map(|(port, _)| port)
    }

    /// Look up `(source_addr, size)` for a Mach memory entry port in `pid`.
    pub fn lookup_memory_entry(&self, pid: u32, port: u32) -> Option<(u64, u64)> {
        let info = self.lookup_memory_entry_info(pid, port)?;
        Some((info.src_addr, info.size))
    }

    pub fn lookup_memory_entry_info(&self, pid: u32, port: u32) -> Option<MemoryEntryInfo> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        let e = state.memory_entries.get(&binding.global_id)?;
        Some(MemoryEntryInfo {
            fd: e.fd,
            src_addr: e.src_addr,
            size: e.size,
            base_offset: e.base_offset,
            immutable: e.immutable,
        })
    }

    /// Populate a Mach memory entry referenced by `global_id` directly from a
    /// host file (used by macOS `hm-emulator`'s `launchd_cache_loader` handler).
    pub fn write_memory_entry_from_file(
        &self,
        global_id: GlobalPortId,
        path: &std::path::Path,
    ) -> Result<usize, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let (src_addr, fd, base_offset, size) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = state
                .memory_entries
                .get(&global_id)
                .ok_or_else(|| format!("missing memory entry {global_id:?}"))?;
            (entry.src_addr, entry.fd, entry.base_offset, entry.size)
        };
        if bytes.len() as u64 > size {
            return Err(format!("file {} exceeds memory entry size {size}", bytes.len()));
        }
        if src_addr != 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), src_addr as *mut u8, bytes.len());
            }
            return Ok(bytes.len());
        }
        #[cfg(unix)]
        if fd >= 0 {
            let n = unsafe {
                libc::pwrite(
                    fd,
                    bytes.as_ptr() as *const libc::c_void,
                    bytes.len(),
                    base_offset as i64,
                )
            };
            if n == bytes.len() as isize {
                return Ok(bytes.len());
            }
            return Err(format!("pwrite returned {n}"));
        }
        Err("memory entry has no writable backing".into())
    }

    /// Register a cross-process `IOSurface` Mach port (`IOSurfaceCreateMachPort`).
    pub fn register_iosurface_port(&self, process: &Process, surface_id: u32) -> Option<u32> {
        let port = process.ports.construct_send()?;
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.iosurface_ports.insert(global_id, surface_id);
        drop(state);
        #[cfg(unix)]
        if let Some(t) = ipc_transport() {
            let _ = t.register_service(
                process.pid,
                &format!("iosurf_port:{}:{port:#x}", process.pid),
                &surface_id.to_string(),
            );
        }
        Some(port)
    }

    /// Look up `surface_id` from a Mach port in `pid` (`IOSurfaceLookupFromMachPort`).
    pub fn lookup_iosurface_port(&self, pid: u32, port: u32) -> Option<u32> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        state.iosurface_ports.get(&binding.global_id).copied()
    }

    /// Register a cross-process Mach semaphore (`semaphore_create`) on an existing send port.
    /// Returns `None` for standalone single-process test fixtures not registered in VPM `MachHub`.
    pub fn register_semaphore(
        &self,
        process: &Process,
        port: u32,
        initial_count: u32,
    ) -> Option<Arc<SharedSemaphore>> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !state.processes.contains_key(&process.pid) {
            return None;
        }
        drop(state);
        let sem = Arc::new(SharedSemaphore::new(initial_count));
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.semaphores.insert(global_id, Arc::clone(&sem));
        Some(sem)
    }

    /// Look up a cross-process Mach semaphore by `(pid, port)`.
    pub fn lookup_semaphore(&self, pid: u32, port: u32) -> Option<Arc<SharedSemaphore>> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        state.semaphores.get(&binding.global_id).cloned()
    }

    /// Destroy a cross-process Mach semaphore (wakes all waiters with `KERN_TERMINATED` / 42).
    pub fn destroy_semaphore(&self, pid: u32, port: u32) {
        let sem = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let gid = state.bindings.get(&(pid, port)).map(|b| b.global_id);
            gid.and_then(|id| state.semaphores.remove(&id))
        };
        if let Some(sem) = sem {
            sem.destroy();
        }
    }

    /// Obtain a send right in `caller` naming `target_pid`'s task (`task_for_pid` / `task_name_for_pid`).
    /// When `target_pid` exits, `unregister_process(target_pid)` fires `MACH_NOTIFY_DEAD_NAME` on it!
    pub fn task_port_for_pid(&self, caller: &Process, target_pid: u32) -> Option<u32> {
        if caller.pid == target_pid {
            caller.ports.acquire_send(0x103);
            return Some(0x103);
        }
        #[cfg(unix)]
        let remote_alive = hub_sock_path().is_some_and(|sock| {
            let client = crate::host::HubRelayClient::new(sock);
            matches!(
                client.call(&crate::host::HubRequest::ListProcesses),
                Ok(crate::host::HubResponse::Processes { entries })
                    if entries.iter().any(|(p, _)| *p == target_pid)
            )
        });
        #[cfg(not(unix))]
        let remote_alive = false;
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_alive = remote_alive
            || state.processes.contains_key(&target_pid)
            || crate::darwin::vpm_proc::snapshot_pid(target_pid).is_some_and(|e| !e.exited);
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!(
                "[task_port] caller={} target={target_pid} remote_alive={remote_alive} target_alive={target_alive}",
                caller.pid
            );
        }
        if !target_alive {
            return None;
        }
        state
            .processes
            .entry(caller.pid)
            .or_insert(caller as *const Process as usize);
        let global_id = if let Some(&gid) = state.task_ports_by_pid.get(&target_pid) {
            gid
        } else {
            let gid = self.alloc_global_id();
            state.ports.insert(
                gid,
                PortObject {
                    owner_pid: target_pid,
                    owner_port: 0x103, // IdentityPort::Task
                    send_holders: Vec::new(),
                    port_destroyed_notify: None,
                },
            );
            state.task_ports_by_pid.insert(target_pid, gid);
            state.task_pids_by_port.insert(gid, target_pid);
            gid
        };
        let HubState {
            ref mut ports,
            ref mut bindings,
            ..
        } = *state;
        let obj = ports.get_mut(&global_id)?;
        if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
            p == caller.pid
                && bindings
                    .get(&(p, n))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && caller.ports.has_send(n)
        }) {
            caller.ports.acquire_send(existing);
            return Some(existing);
        }
        let send_name = caller.ports.construct_send()?;
        obj.send_holders.push((caller.pid, send_name));
        bindings.insert(
            (caller.pid, send_name),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        #[cfg(target_os = "macos")]
        {
            let caller_pid = caller.pid;
            drop(state);
            if let Some(t) = ipc_transport() {
                let _ = t.register_service(
                    caller_pid,
                    &format!("task_port:{caller_pid}:{send_name:#x}"),
                    &target_pid.to_string(),
                );
            }
        }
        Some(send_name)
    }

    /// Resolve `target_pid` from a remote task port in `caller_pid` (`pid_for_task` / `task_info`).
    pub fn pid_for_task_port(&self, caller_pid: u32, port: u32) -> Option<u32> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(caller_pid, port))?;
        state.task_pids_by_port.get(&binding.global_id).copied()
    }

    /// Store a global host special port (`host_set_special_port`).
    pub fn set_host_special_port(&self, caller: &Process, which: u32, local_port: u32) -> bool {
        if local_port == 0 {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.host_special_ports.remove(&which);
            return true;
        }
        let Some(gid) = self.export_port_for_spawn(caller, local_port) else {
            return false;
        };
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.host_special_ports.insert(which, gid);
        true
    }

    /// Look up a global host special port (`host_get_special_port`) into `caller`.
    pub fn get_host_special_port(&self, caller: &Process, which: u32) -> Option<u32> {
        let gid = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            *state.host_special_ports.get(&which)?
        };
        self.import_port_from_spawn(caller, gid)
    }

    /// Register a Darwin fileport (`fileport_makeport`) backed by a duplicated
    /// host OS fd and return a send-right Mach port name in `process`.
    /// Ownership of `host_fd` transfers to `MachHub` (closed when all holders exit).
    pub fn register_fileport(
        &self,
        process: &Process,
        host_fd: i32,
        path: &[u8],
        kind: crate::vfs::DescriptorKind,
    ) -> Option<u32> {
        let port = process.ports.construct_send()?;
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.fileports.insert(
            global_id,
            FileportEntry {
                host_fd,
                path: path.to_vec(),
                kind,
            },
        );
        drop(state);
        #[cfg(unix)]
        if let Some(t) = ipc_transport() {
            if let Some(host_path) = host_fd_to_path(host_fd) {
                let kind_num = match kind {
                    crate::vfs::DescriptorKind::Socket => 1,
                    crate::vfs::DescriptorKind::File => 0,
                };
                let guest_str = String::from_utf8_lossy(path);
                let _ = t.register_service(
                    process.pid,
                    &format!("fileport:{}:{port:#x}", process.pid),
                    &format!("{kind_num}\t{guest_str}\t{host_path}"),
                );
            }
        }
        Some(port)
    }

    /// Look up the host OS fd, guest path, and kind for a Darwin fileport
    /// (`fileport_makefd`) in `pid`.
    pub fn lookup_fileport(
        &self,
        pid: u32,
        port: u32,
    ) -> Option<(i32, Vec<u8>, crate::vfs::DescriptorKind)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        let entry = state.fileports.get(&binding.global_id)?;
        Some((entry.host_fd, entry.path.clone(), entry.kind))
    }

}
