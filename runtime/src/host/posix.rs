//! Reusable POSIX host callbacks for `harmonios_runtime::darwin::Process`.
//!
//! Desktop backends and any future Rust-side HarmonyOS host can install these
//! callbacks directly instead of re-implementing file I/O, stat translation,
//! VM mapping, clocks, and errno mapping per host.

use crate::darwin::{
    hm_process_set_aot_map_file, hm_process_set_clock, hm_process_set_directory_reader,
    hm_process_set_file_io, hm_process_set_file_mutation, hm_process_set_file_read_into,
    hm_process_set_file_readlink, hm_process_set_file_stat, hm_process_set_file_truncate,
    hm_process_set_files, hm_process_set_map_file, hm_process_set_vm_deallocate,
    hm_process_set_vm_map, hm_process_set_vm_reallocate, hm_process_set_vm_remap, Process,
};
use crate::host::{darwin_errno, darwin_error, fill_darwin_stat, host_protection};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};

static ROOTFS_OVERLAYS: OnceLock<RwLock<Vec<PathBuf>>> = OnceLock::new();

fn overlays() -> &'static RwLock<Vec<PathBuf>> {
    ROOTFS_OVERLAYS.get_or_init(|| RwLock::new(Vec::new()))
}

/// Add a host directory to the guest root filesystem overlay search order.
/// Directories added earlier take precedence. Paths under `/dev/` pass through
/// directly to the host so `/dev/null` and `/dev/urandom` continue to work.
pub fn set_rootfs(path: impl Into<PathBuf>) {
    if let Ok(mut list) = overlays().write() {
        list.push(path.into());
    }
}

/// Resolve a guest path against the configured `rootfs` overlays when present.
/// For paths that do not yet exist in any overlay (e.g. `mkdir` or
/// `open(O_CREAT)` under `/var` or `/tmp`), fall back to the first overlay so
/// guest writes never escape onto the macOS host filesystem.
pub fn resolve_guest_path(guest: &str) -> PathBuf {
    if guest.starts_with('/') && !guest.starts_with("/dev/") {
        if let Ok(list) = overlays().read() {
            let rel = guest.trim_start_matches('/');
            for root in list.iter() {
                let candidate = root.join(rel);
                if candidate.symlink_metadata().is_ok() {
                    return candidate;
                }
            }
            if let Some(first) = list.first() {
                return first.join(rel);
            }
        }
    }
    PathBuf::from(guest)
}

/// Install the standard POSIX host callbacks (clock, files, file I/O,
/// mutations, readlink, truncate, directory reading, lstat/fstat, anonymous
/// `vm_map` / `vm_reallocate` / `vm_deallocate`, and `map_file`).
///
/// # Safety
/// `process` must be a valid live pointer from `hm_process_create`.
pub unsafe fn install_posix_callbacks(process: *mut Process) {
    unsafe {
        hm_process_set_clock(process, Some(clock));
        hm_process_set_files(process, Some(open), Some(close), Some(duplicate));
        hm_process_set_file_io(process, Some(read), Some(seek));
        hm_process_set_file_read_into(process, Some(read_into));
        hm_process_set_file_mutation(process, Some(write), Some(mutate), Some(sync));
        hm_process_set_file_readlink(process, Some(readlink));
        hm_process_set_file_truncate(process, Some(truncate));
        hm_process_set_directory_reader(process, Some(read_directory));
        hm_process_set_file_stat(process, Some(stat));
        hm_process_set_vm_map(process, Some(vm_map));
        hm_process_set_map_file(process, Some(map_file));
        hm_process_set_aot_map_file(process, Some(aot_map_file));
        hm_process_set_vm_reallocate(process, Some(vm_reallocate));
        hm_process_set_vm_remap(process, Some(vm_remap));
        hm_process_set_vm_deallocate(process, Some(vm_deallocate));
    }
}

/// Fill `target` with cryptographically secure random bytes.
///
/// # Safety
/// `target` must be valid for writes of `size` bytes.
pub unsafe fn fill_entropy(target: *mut u8, size: usize) -> u32 {
    if size == 0 {
        return 0;
    }
    #[cfg(target_vendor = "apple")]
    {
        unsafe { libc::arc4random_buf(target as *mut c_void, size) };
        0
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let mut written = 0usize;
        while written < size {
            let result =
                unsafe { libc::getrandom(target.add(written) as *mut c_void, size - written, 0) };
            if result < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                return darwin_error(&err);
            }
            written += result as usize;
        }
        0
    }
}

pub unsafe extern "C" fn clock(_context: *const c_void, kind: u32, out: *mut u64) -> u32 {
    if out.is_null() {
        return 14;
    }
    let id = if kind == 2 {
        libc::CLOCK_REALTIME
    } else {
        #[cfg(target_os = "macos")]
        {
            // Match `mach_absolute_time()` / `cntvct_el0` on macOS: `CLOCK_MONOTONIC`
            // drifts ahead across sleep, making every `mk_timer_arm` / `CFRunLoop`
            // deadline look immediately expired.
            libc::CLOCK_UPTIME_RAW
        }
        #[cfg(not(target_os = "macos"))]
        {
            libc::CLOCK_MONOTONIC
        }
    };
    let mut value: libc::timespec = unsafe { std::mem::zeroed() };
    if unsafe { libc::clock_gettime(id, &mut value) } != 0 {
        return 5;
    }
    unsafe { out.write(value.tv_sec as u64 * 1_000_000_000 + value.tv_nsec as u64) };
    0
}

pub unsafe extern "C" fn open(
    _context: *const c_void,
    parent: i32,
    path: *const u8,
    length: usize,
    flags: u32,
    mode: u32,
    descriptor: *mut i32,
) -> u32 {
    if path.is_null() || descriptor.is_null() || length == 0 || length >= 1024 {
        return 22;
    }
    let bytes = unsafe { std::slice::from_raw_parts(path, length) };
    if bytes.contains(&0) {
        return 22;
    }
    let text = String::from_utf8_lossy(bytes).into_owned();
    let mut options = OpenOptions::new();
    match flags & 3 {
        0 => {
            options.read(true);
        }
        1 => {
            options.write(true);
        }
        2 => {
            options.read(true).write(true);
        }
        _ => return 22,
    }
    if flags & 0x0008 != 0 {
        options.append(true);
    }
    if flags & 0x0200 != 0 {
        if flags & 0x0800 != 0 {
            options.create_new(true);
        } else {
            options.create(true);
        }
    }
    if flags & 0x0400 != 0 {
        options.truncate(true);
    }
    let mut custom = 0i32;
    if flags & 0x0004 != 0 {
        custom |= libc::O_NONBLOCK;
    }
    if flags & 0x0100 != 0 {
        custom |= libc::O_NOFOLLOW;
    }
    if custom != 0 {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(custom);
    }
    let _ = (parent, mode);
    let resolved = resolve_guest_path(&text);
    let result = options.open(&resolved);
    if std::env::var_os("HM_TRACE_OPEN").is_some() {
        let tag = match &result {
            Ok(f) => format!("fd={}", f.as_raw_fd()),
            Err(e) => format!("err={}", darwin_error(e)),
        };
        eprintln!("[open] {text} -> {} ({tag})", resolved.display());
    }
    match result {
        Ok(file) => {
            let fd = file.as_raw_fd();
            std::mem::forget(file);
            unsafe { descriptor.write(fd) };
            0
        }
        Err(error) => darwin_error(&error),
    }
}

pub unsafe extern "C" fn close(_context: *const c_void, descriptor: i32) -> u32 {
    if unsafe { libc::close(descriptor) } == 0 {
        0
    } else {
        darwin_errno()
    }
}

pub unsafe extern "C" fn duplicate(
    _context: *const c_void,
    descriptor: i32,
    output: *mut i32,
) -> u32 {
    if output.is_null() {
        return 22;
    }
    let copy = unsafe { libc::dup(descriptor) };
    if copy < 0 {
        return darwin_errno();
    }
    unsafe { output.write(copy) };
    0
}

pub unsafe extern "C" fn read(
    _context: *const c_void,
    descriptor: i32,
    output: *mut u8,
    size: usize,
    offset: i64,
    count: *mut usize,
) -> u32 {
    if count.is_null() || (output.is_null() && size != 0) {
        return 22;
    }
    let result = unsafe {
        if offset < 0 {
            libc::read(descriptor, output as *mut c_void, size)
        } else {
            libc::pread(descriptor, output as *mut c_void, size, offset)
        }
    };
    if result < 0 {
        return darwin_errno();
    }
    unsafe { count.write(result as usize) };
    0
}

pub unsafe extern "C" fn read_into(
    context: *const c_void,
    descriptor: i32,
    guest_address: u64,
    size: usize,
    offset: i64,
    count: *mut usize,
) -> u32 {
    unsafe { read(context, descriptor, guest_address as *mut u8, size, offset, count) }
}

pub unsafe extern "C" fn write(
    _context: *const c_void,
    descriptor: i32,
    input: *const u8,
    size: usize,
    offset: i64,
    count: *mut usize,
) -> u32 {
    if count.is_null() || (input.is_null() && size != 0) {
        return 22;
    }
    let result = unsafe {
        if offset < 0 {
            libc::write(descriptor, input as *const c_void, size)
        } else {
            libc::pwrite(descriptor, input as *const c_void, size, offset)
        }
    };
    if result < 0 {
        return darwin_errno();
    }
    unsafe { count.write(result as usize) };
    0
}

pub unsafe extern "C" fn seek(
    _context: *const c_void,
    descriptor: i32,
    offset: i64,
    whence: u32,
    out: *mut i64,
) -> u32 {
    if out.is_null() {
        return 22;
    }
    let result = unsafe { libc::lseek(descriptor, offset, whence as i32) };
    if result < 0 {
        return darwin_errno();
    }
    unsafe { out.write(result) };
    0
}

pub unsafe extern "C" fn sync(_context: *const c_void, descriptor: i32) -> u32 {
    if unsafe { libc::fsync(descriptor) } == 0 {
        0
    } else {
        darwin_errno()
    }
}

pub unsafe extern "C" fn truncate(
    _context: *const c_void,
    descriptor: i32,
    length: u64,
) -> u32 {
    if unsafe { libc::ftruncate(descriptor, length as libc::off_t) } == 0 {
        0
    } else {
        darwin_errno()
    }
}

pub unsafe extern "C" fn readlink(
    _context: *const c_void,
    path: *const u8,
    length: usize,
    output: *mut u8,
    output_size: usize,
    count: *mut usize,
) -> u32 {
    if path.is_null() || count.is_null() || (output.is_null() && output_size != 0) {
        return 14;
    }
    if length == 0 || length >= 1024 {
        return 22;
    }
    let bytes = unsafe { std::slice::from_raw_parts(path, length) };
    if bytes.contains(&0) {
        return 22;
    }
    let resolved = resolve_guest_path(&String::from_utf8_lossy(bytes));
    let Ok(c_path) = std::ffi::CString::new(resolved.to_string_lossy().as_bytes()) else {
        return 22;
    };
    let result = unsafe { libc::readlink(c_path.as_ptr(), output as *mut libc::c_char, output_size) };
    if result < 0 {
        return darwin_errno();
    }
    unsafe { count.write(result as usize) };
    0
}

#[cfg(target_os = "macos")]
extern "C" {
    fn __getdirentries64(
        fd: libc::c_int,
        buf: *mut libc::c_char,
        nbytes: libc::size_t,
        basep: *mut libc::off_t,
    ) -> libc::ssize_t;
}

pub unsafe extern "C" fn read_directory(
    _context: *const c_void,
    descriptor: i32,
    output: *mut u8,
    size: usize,
    count: *mut usize,
    position: *mut i64,
) -> u32 {
    if count.is_null() || position.is_null() || (output.is_null() && size != 0) {
        return 14;
    }
    if size < 32 {
        return 22;
    }
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(descriptor, &mut info) } != 0 {
        return darwin_errno();
    }
    if (info.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return 20; // ENOTDIR
    }
    #[cfg(target_os = "macos")]
    {
        let mut base: libc::off_t = 0;
        let result = unsafe {
            __getdirentries64(descriptor, output as *mut libc::c_char, size, &mut base)
        };
        if result < 0 {
            return darwin_errno();
        }
        unsafe {
            count.write(result as usize);
            position.write(base as i64);
        }
        0
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (descriptor, output, size, count, position);
        45 // ENOTSUP
    }
}

pub unsafe extern "C" fn mutate(
    _context: *const c_void,
    operation: u32,
    from: *const u8,
    from_size: usize,
    to: *const u8,
    to_size: usize,
    argument: u32,
) -> u32 {
    let path = |pointer: *const u8, size: usize| -> Option<PathBuf> {
        if size == 0 || size >= 1024 || pointer.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pointer, size) };
        if bytes.contains(&0) {
            return None;
        }
        Some(resolve_guest_path(&String::from_utf8_lossy(bytes)))
    };
    let raw_str = |pointer: *const u8, size: usize| -> Option<String> {
        if size == 0 || size >= 1024 || pointer.is_null() {
            return None;
        }
        let bytes = unsafe { std::slice::from_raw_parts(pointer, size) };
        if bytes.contains(&0) {
            return None;
        }
        Some(String::from_utf8_lossy(bytes).into_owned())
    };
    let Some(source) = path(from, from_size) else {
        return 22;
    };
    match operation {
        9 => {
            // link / linkat: `to` is existing target, `from` is new link path
            let Some(existing) = path(to, to_size) else {
                return 22;
            };
            std::fs::hard_link(&existing, &source).map_or_else(|e| darwin_error(&e), |()| 0)
        }
        10 => {
            if (argument & 0x80) != 0 {
                std::fs::remove_dir(&source).map_or_else(|e| darwin_error(&e), |()| 0)
            } else {
                std::fs::remove_file(&source).map_or_else(|e| darwin_error(&e), |()| 0)
            }
        }
        33 => {
            // access(path, W_OK)
            #[cfg(unix)]
            {
                use std::os::unix::ffi::OsStrExt;
                let Ok(c_path) = std::ffi::CString::new(source.as_os_str().as_bytes()) else {
                    return 22;
                };
                if unsafe { libc::access(c_path.as_ptr(), libc::W_OK) } == 0 {
                    0
                } else {
                    darwin_error(&std::io::Error::last_os_error())
                }
            }
            #[cfg(not(unix))]
            {
                0
            }
        }
        57 => {
            // symlink / symlinkat: `to` is raw target string, `from` is link path
            let Some(target_str) = raw_str(to, to_size) else {
                return 22;
            };
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&target_str, &source)
                    .map_or_else(|e| darwin_error(&e), |()| 0)
            }
            #[cfg(not(unix))]
            {
                let _ = target_str;
                45
            }
        }
        128 => {
            let Some(destination) = path(to, to_size) else {
                return 22;
            };
            #[cfg(target_os = "macos")]
            if (argument & 2) != 0 {
                // RENAME_SWAP (renameatx_np / renamex_np / exchangedata)
                use std::os::unix::ffi::OsStrExt;
                let Ok(c_src) = std::ffi::CString::new(source.as_os_str().as_bytes()) else {
                    return 22;
                };
                let Ok(c_dst) = std::ffi::CString::new(destination.as_os_str().as_bytes()) else {
                    return 22;
                };
                unsafe extern "C" {
                    fn renamex_np(
                        from: *const libc::c_char,
                        to: *const libc::c_char,
                        flags: libc::c_uint,
                    ) -> libc::c_int;
                }
                if unsafe { renamex_np(c_src.as_ptr(), c_dst.as_ptr(), argument) } == 0 {
                    return 0;
                }
                return darwin_error(&std::io::Error::last_os_error());
            }
            if (argument & 4) != 0 && destination.symlink_metadata().is_ok() {
                return 17; // EEXIST (RENAME_EXCL)
            }
            std::fs::rename(&source, &destination).map_or_else(|e| darwin_error(&e), |()| 0)
        }
        136 => std::fs::create_dir(&source).map_or_else(|e| darwin_error(&e), |()| 0),
        _ => 45,
    }
}

pub unsafe extern "C" fn stat(
    _context: *const c_void,
    parent: i32,
    path: *const u8,
    length: usize,
    flags: u32,
    output: *mut u8,
    output_size: usize,
) -> u32 {
    if output.is_null() || output_size < 144 {
        return 14;
    }
    if flags > 1 {
        return 22;
    }
    if length == 0 || path.is_null() {
        if parent < 0 {
            return 9;
        }
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(parent, &mut info) } != 0 {
            return darwin_errno();
        }
        info.st_uid = 0;
        info.st_gid = 0;
        unsafe { fill_darwin_stat(&info, output) };
        return 0;
    }
    if length >= 1024 {
        return 63;
    }
    let bytes = unsafe { std::slice::from_raw_parts(path, length) };
    if bytes.contains(&0) {
        return 22;
    }
    let text = String::from_utf8_lossy(bytes).into_owned();
    let resolved = resolve_guest_path(&text);
    let Ok(c_path) = std::ffi::CString::new(resolved.to_string_lossy().as_bytes()) else {
        return 22;
    };
    let mut info: libc::stat = unsafe { std::mem::zeroed() };
    let rc = if flags == 1 {
        unsafe { libc::lstat(c_path.as_ptr(), &mut info) }
    } else {
        unsafe { libc::stat(c_path.as_ptr(), &mut info) }
    };
    if rc != 0 {
        return darwin_errno();
    }
    info.st_uid = 0;
    info.st_gid = 0;
    unsafe { fill_darwin_stat(&info, output) };
    0
}

pub unsafe extern "C" fn vm_map(
    _context: *const c_void,
    address: *mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    protection: u32,
) -> u32 {
    if address.is_null() || size == 0 {
        return 22;
    }
    let requested = unsafe { *address };
    let anywhere = (flags & 1) != 0;
    let prot = host_protection(protection);
    // Darwin vm_flags: VM_FLAGS_FIXED = 0, VM_FLAGS_ANYWHERE = 1.
    // Only apply MAP_FIXED when the caller explicitly requested a fixed address.
    if requested != 0 && !anywhere {
        let result = unsafe {
            libc::mmap(
                requested as *mut c_void,
                size as usize,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                -1,
                0,
            )
        };
        if result == libc::MAP_FAILED {
            return darwin_errno();
        }
        unsafe { address.write(result as u64) };
        return 0;
    }
    let page = crate::host::memory::PAGE_SIZE;
    let align = if mask > page - 1 {
        mask.saturating_add(1).next_power_of_two()
    } else {
        page
    };
    if align <= page || !anywhere {
        let result = unsafe {
            libc::mmap(
                requested as *mut c_void,
                size as usize,
                prot,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if result == libc::MAP_FAILED {
            return darwin_errno();
        }
        unsafe { address.write(result as u64) };
        return 0;
    }
    // Honor Darwin's alignment mask (required by iOS 27.3 xzm_malloc segments).
    let Some(total) = size.checked_add(align) else {
        return 12; // ENOMEM
    };
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            total as usize,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if raw == libc::MAP_FAILED {
        return darwin_errno();
    }
    let base = raw as u64;
    let aligned = (base + align - 1) & !(align - 1);
    let lead = aligned - base;
    let tail = (base + total).saturating_sub(aligned + size);
    if lead > 0 {
        let _ = unsafe { libc::munmap(base as *mut c_void, lead as usize) };
    }
    if tail > 0 {
        let _ = unsafe { libc::munmap((aligned + size) as *mut c_void, tail as usize) };
    }
    if prot != libc::PROT_NONE
        && unsafe { libc::mprotect(aligned as *mut c_void, size as usize, prot) } != 0
    {
        let err = darwin_errno();
        let _ = unsafe { libc::munmap(aligned as *mut c_void, size as usize) };
        return err;
    }
    unsafe { address.write(aligned) };
    0
}

pub unsafe extern "C" fn map_file(
    _context: *const c_void,
    address: *mut u64,
    size: u64,
    protection: u32,
    flags: u32,
    fd: i32,
    offset: u64,
) -> u32 {
    if address.is_null() || size == 0 || fd < 0 {
        return 22;
    }
    let mut options = if flags & 0x0001 != 0 {
        libc::MAP_SHARED
    } else {
        libc::MAP_PRIVATE
    };
    if unsafe { *address } != 0 && flags & 0x0010 != 0 {
        options |= libc::MAP_FIXED;
    }
    let result = unsafe {
        libc::mmap(
            *address as *mut c_void,
            size as usize,
            host_protection(protection),
            options,
            fd,
            offset as libc::off_t,
        )
    };
    if result == libc::MAP_FAILED {
        return darwin_errno();
    }
    unsafe { address.write(result as u64) };
    0
}

pub unsafe extern "C" fn aot_map_file(
    context: *const c_void,
    address: *mut u64,
    size: u64,
    protection: u32,
    flags: u32,
    fd: i32,
    offset: u64,
) -> u32 {
    let err = unsafe { map_file(context, address, size, protection, flags, fd, offset) };
    if err == 0 || protection & 4 == 0 {
        return err;
    }
    if address.is_null() || size == 0 || fd < 0 {
        return 22;
    }
    let mut options = libc::MAP_PRIVATE | libc::MAP_ANON;
    if unsafe { *address } != 0 && flags & 0x0010 != 0 {
        options |= libc::MAP_FIXED;
    }
    let mapped = unsafe {
        libc::mmap(
            *address as *mut c_void,
            size as usize,
            libc::PROT_READ | libc::PROT_WRITE,
            options,
            -1,
            0,
        )
    };
    if mapped == libc::MAP_FAILED {
        return darwin_errno();
    }
    let mut filled = 0usize;
    let total = size as usize;
    while filled < total {
        let got = unsafe {
            libc::pread(
                fd,
                (mapped as *mut u8).add(filled) as *mut c_void,
                total - filled,
                (offset + filled as u64) as libc::off_t,
            )
        };
        if got <= 0 {
            break;
        }
        filled += got as usize;
    }
    if unsafe { libc::mprotect(mapped, total, host_protection(protection)) } != 0 {
        let mprot_err = darwin_errno();
        unsafe { libc::munmap(mapped, total) };
        return mprot_err;
    }
    unsafe { address.write(mapped as u64) };
    0
}

pub unsafe extern "C" fn vm_remap(
    _context: *const c_void,
    target_address: *mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    src_address: u64,
    copy: u32,
    cur_protection: *mut u32,
    max_protection: *mut u32,
    inheritance: u32,
) -> u32 {
    if target_address.is_null() || size == 0 {
        return 4; // KERN_INVALID_ARGUMENT
    }
    #[cfg(target_vendor = "apple")]
    {
        extern "C" {
            fn mach_vm_remap(
                target_task: libc::mach_port_t,
                target_address: *mut u64,
                size: u64,
                mask: u64,
                flags: libc::c_int,
                src_task: libc::mach_port_t,
                src_address: u64,
                copy: libc::boolean_t,
                cur_protection: *mut libc::vm_prot_t,
                max_protection: *mut libc::vm_prot_t,
                inheritance: libc::vm_inherit_t,
            ) -> libc::kern_return_t;
        }
        let mut target = unsafe { *target_address };
        let mut cur: libc::vm_prot_t = 0;
        let mut max: libc::vm_prot_t = 0;
        #[allow(deprecated)]
        let self_task = unsafe { libc::mach_task_self() };
        let kr = unsafe {
            mach_vm_remap(
                self_task,
                &mut target,
                size,
                mask,
                flags as libc::c_int,
                self_task,
                src_address,
                copy as libc::boolean_t,
                &mut cur,
                &mut max,
                inheritance as libc::vm_inherit_t,
            )
        };
        if kr == 0 {
            unsafe { target_address.write(target) };
            if !cur_protection.is_null() {
                unsafe { cur_protection.write(cur as u32) };
            }
            if !max_protection.is_null() {
                unsafe { max_protection.write(max as u32) };
            }
        }
        kr as u32
    }
    #[cfg(not(target_vendor = "apple"))]
    {
        let _ = (mask, flags, src_address, copy, cur_protection, max_protection, inheritance);
        46 // KERN_NOT_SUPPORTED
    }
}

pub unsafe extern "C" fn vm_reallocate(
    _context: *const c_void,
    old_address: u64,
    old_size: u64,
    new_address: *mut u64,
    new_size: u64,
    _mask: u64,
    flags: u32,
    protection: u32,
) -> u32 {
    if new_address.is_null() || new_size == 0 {
        return 22;
    }
    let mut target = unsafe { *new_address };
    let err = unsafe { vm_map(std::ptr::null(), &mut target, new_size, 0, flags, protection) };
    if err != 0 {
        return err;
    }
    let copy_len = old_size.min(new_size) as usize;
    if old_address != 0 && copy_len > 0 {
        unsafe {
            std::ptr::copy_nonoverlapping(old_address as *const u8, target as *mut u8, copy_len);
        }
    }
    if old_address != 0 && old_size > 0 {
        let _ = unsafe { libc::munmap(old_address as *mut c_void, old_size as usize) };
    }
    unsafe { new_address.write(target) };
    0
}

pub unsafe extern "C" fn vm_deallocate(_context: *const c_void, address: u64, size: u64) -> u32 {
    if unsafe { libc::munmap(address as *mut c_void, size as usize) } == 0 {
        0
    } else {
        darwin_errno()
    }
}
