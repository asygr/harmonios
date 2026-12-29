//! Userspace virtual PTY (`openpty` / `/dev/ptmx` / `/dev/ttysNNN`), `ioctl`
//! (`TIOC*`), and `posix_spawn` / `wait4` / `kill` authentic iOS Darwin shell.
//!
//! HarmonyOS application sandboxes deny access to `/dev/ptmx` via SELinux,
//! and multi-threaded host processes cannot safely `fork()`. Backing each
//! Darwin PTY with a host `AF_UNIX` `SOCK_STREAM` socketpair gives guests a
//! real bidirectional descriptor compatible with `read`, `write`, `fcntl`,
//! `poll`, `select`, and `kevent`/`DispatchSourceRead`, while running an
//! iOS-authentic interactive Darwin shell (`iPhone:~ mobile% `) with virtual
//! Darwin path mapping (`/var/mobile`, `/System`, `/usr`, `/dev`, `/tmp`),
//! VT100 line editing, command history, tab completion, pipes/redirects,
//! `OSC 0`/`OSC 7` title updates, and standard iOS/Darwin CLI utilities.

use super::abi::Errno;
use super::{Process, TrapFrame};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

// Darwin ARM64 ioctl numbers (`sys/ttycom.h`, `sys/filio.h`).
const TIOCGETA: u32 = 0x4048_7413;
const TIOCSETA: u32 = 0x8048_7414;
const TIOCSETAW: u32 = 0x8048_7415;
const TIOCSETAF: u32 = 0x8048_7416;
const TIOCPTYUNLK: u32 = 0x2000_7452;
const TIOCPTYGNAME: u32 = 0x4080_7453;
const TIOCPTYGRANT: u32 = 0x2000_7454;
const TIOCSCTTY: u32 = 0x2000_7461;
const TIOCSWINSZ: u32 = 0x8008_7467;
const TIOCGWINSZ: u32 = 0x4008_7468;
const TIOCSPGRP: u32 = 0x8004_7476;
const TIOCGPGRP: u32 = 0x4004_7477;
const FIONBIO: u32 = 0x8004_667e;
const FIONREAD: u32 = 0x4004_667f;

const WNOHANG: u32 = 1;
const DARWIN_TERMIOS_SIZE: usize = 72;

#[derive(Default)]
pub(crate) struct State {
    inner: Mutex<PtyTable>,
    active: AtomicUsize,
}

#[derive(Default)]
struct PtyTable {
    next_id: u32,
    entries: Vec<PtyEntry>,
}

struct PtyEntry {
    id: u32,
    name: String,
    master_guest_fd: u32,
    #[allow(dead_code)]
    master_host_fd: i32,
    slave_host_fd: i32,
    slave_guest_fds: Vec<u32>,
    winsize: Arc<Mutex<[u16; 4]>>, // row, col, xpixel, ypixel
    termios: Arc<Mutex<[u8; DARWIN_TERMIOS_SIZE]>>,
    pgrp: i32,
    child_pid: Option<u32>,
    child_exited: Arc<AtomicBool>,
    child_kill: Arc<AtomicBool>,
}

fn default_darwin_termios() -> [u8; DARWIN_TERMIOS_SIZE] {
    let mut t = [0u8; DARWIN_TERMIOS_SIZE];
    // c_iflag (ICRNL | IXON = 0x0300)
    t[0..8].copy_from_slice(&0x0300u64.to_le_bytes());
    // c_oflag (OPOST | ONLCR = 0x0003)
    t[8..16].copy_from_slice(&0x0003u64.to_le_bytes());
    // c_cflag (CREAD | CS8 = 0x0b00)
    t[16..24].copy_from_slice(&0x0b00u64.to_le_bytes());
    // c_lflag (ECHO | ICANON | ISIG | IEXTEN = 0x05cb)
    t[24..32].copy_from_slice(&0x05cbu64.to_le_bytes());
    // c_cc defaults (VEOF=4, VERASE=0x7f, VINTR=3, VQUIT=28)
    t[32] = 0x04;
    t[35] = 0x7f;
    t[40] = 0x03;
    t[41] = 0x1c;
    // c_ispeed / c_ospeed = 38400
    t[56..64].copy_from_slice(&38400u64.to_le_bytes());
    t[64..72].copy_from_slice(&38400u64.to_le_bytes());
    t
}

#[cfg(unix)]
extern "C" {
    fn socketpair(domain: i32, ty: i32, protocol: i32, sv: *mut i32) -> i32;
    fn dup(fd: i32) -> i32;
    fn close(fd: i32) -> i32;
    fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
    fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}

#[cfg(unix)]
#[repr(C)]
struct PollFd {
    fd: i32,
    events: i16,
    revents: i16,
}

#[cfg(unix)]
const AF_UNIX: i32 = 1;
#[cfg(unix)]
const SOCK_STREAM: i32 = 1;
#[cfg(unix)]
const POLLIN: i16 = 0x0001;

pub(crate) fn is_ptmx_path(path: &[u8]) -> bool {
    path == b"/dev/ptmx" || path == b"/private/dev/ptmx"
}

pub(crate) fn is_slave_tty_path(path: &[u8]) -> bool {
    path.starts_with(b"/dev/ttys") || path.starts_with(b"/private/dev/ttys")
}

fn fill_darwin_tty_stat(id: u32, out: &mut [u8; 144]) {
    out.fill(0);
    // st_dev (u32 @ 0)
    out[0..4].copy_from_slice(&0x10u32.to_le_bytes());
    // st_mode (u16 @ 4): S_IFCHR (0o020000) | 0o620 = 0x2190
    out[4..6].copy_from_slice(&0x2190u16.to_le_bytes());
    // st_nlink (u16 @ 6)
    out[6..8].copy_from_slice(&1u16.to_le_bytes());
    // st_ino (u64 @ 8)
    out[8..16].copy_from_slice(&u64::from(0x7400 + id).to_le_bytes());
    // st_uid (u32 @ 16): iOS mobile = 501
    out[16..20].copy_from_slice(&501u32.to_le_bytes());
    // st_gid (u32 @ 20): tty = 4
    out[20..24].copy_from_slice(&4u32.to_le_bytes());
    // st_rdev (u32 @ 24): major 16, minor id
    out[24..28].copy_from_slice(&((16u32 << 24) | id).to_le_bytes());
}

pub(crate) fn stat_tty_path(process: &Process, path: &[u8], out: &mut [u8; 144]) -> bool {
    if is_ptmx_path(path) {
        fill_darwin_tty_stat(0, out);
        return true;
    }
    if !is_slave_tty_path(path) || process.pty.active.load(Ordering::Acquire) == 0 {
        return false;
    }
    let normalized = path.strip_prefix(b"/private").unwrap_or(path);
    let Ok(target_name) = std::str::from_utf8(normalized) else {
        return false;
    };
    let table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = table.entries.iter().find(|e| e.name == target_name) {
        fill_darwin_tty_stat(entry.id, out);
        return true;
    }
    false
}

pub(crate) fn stat_tty_fd(process: &Process, guest_fd: u32, out: &mut [u8; 144]) -> bool {
    if process.pty.active.load(Ordering::Acquire) == 0 {
        return false;
    }
    let table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = table
        .entries
        .iter()
        .find(|e| e.master_guest_fd == guest_fd || e.slave_guest_fds.contains(&guest_fd))
    {
        fill_darwin_tty_stat(entry.id, out);
        return true;
    }
    false
}

pub(crate) fn is_pty_fd(process: &Process, guest_fd: u32) -> bool {
    if process.pty.active.load(Ordering::Acquire) == 0 {
        return false;
    }
    let table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    table
        .entries
        .iter()
        .any(|e| e.master_guest_fd == guest_fd || e.slave_guest_fds.contains(&guest_fd))
}

#[cfg(unix)]
pub(crate) fn poll_readable(process: &Process, guest_fd: u32) -> Option<u64> {
    let host_fd = process.files.host(guest_fd)?;
    let mut pfd = PollFd {
        fd: host_fd,
        events: POLLIN,
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd as *mut PollFd, 1, 0) };
    if rc > 0 && (pfd.revents & POLLIN) != 0 {
        Some(4096)
    } else {
        None
    }
}

#[cfg(not(unix))]
pub(crate) fn poll_readable(_process: &Process, _guest_fd: u32) -> Option<u64> {
    None
}

#[cfg(unix)]
pub(crate) fn open_ptmx(process: &Process) -> Result<u32, Errno> {
    let mut sv = [-1i32; 2];
    if unsafe { socketpair(AF_UNIX, SOCK_STREAM, 0, sv.as_mut_ptr()) } != 0 {
        return Err(Errno::Emfile);
    }
    let Some(master_guest_fd) = process.files.insert(sv[0]) else {
        unsafe {
            close(sv[0]);
            close(sv[1]);
        }
        return Err(Errno::Emfile);
    };
    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1);
    table.entries.push(PtyEntry {
        id,
        name: format!("/dev/ttys{:03}", id),
        master_guest_fd,
        master_host_fd: sv[0],
        slave_host_fd: sv[1],
        slave_guest_fds: Vec::new(),
        winsize: Arc::new(Mutex::new([24, 80, 0, 0])),
        termios: Arc::new(Mutex::new(default_darwin_termios())),
        pgrp: process.pid as i32,
        child_pid: None,
        child_exited: Arc::new(AtomicBool::new(false)),
        child_kill: Arc::new(AtomicBool::new(false)),
    });
    process.pty.active.store(table.entries.len(), Ordering::Release);
    Ok(master_guest_fd)
}

#[cfg(not(unix))]
pub(crate) fn open_ptmx(_process: &Process) -> Result<u32, Errno> {
    Err(Errno::Enosys)
}

#[cfg(unix)]
pub(crate) fn open_slave(process: &Process, path: &[u8]) -> Result<u32, Errno> {
    let normalized = path.strip_prefix(b"/private").unwrap_or(path);
    let target_name = std::str::from_utf8(normalized).map_err(|_| Errno::Enoent)?;
    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = table.entries.iter_mut().find(|e| e.name == target_name) else {
        return Err(Errno::Enoent);
    };
    let duped = unsafe { dup(entry.slave_host_fd) };
    if duped < 0 {
        return Err(Errno::Emfile);
    }
    let Some(slave_guest_fd) = process.files.insert(duped) else {
        unsafe {
            close(duped);
        }
        return Err(Errno::Emfile);
    };
    entry.slave_guest_fds.push(slave_guest_fd);
    Ok(slave_guest_fd)
}

#[cfg(not(unix))]
pub(crate) fn open_slave(_process: &Process, _path: &[u8]) -> Result<u32, Errno> {
    Err(Errno::Enosys)
}

pub(crate) fn on_close(process: &Process, guest_fd: u32) {
    if process.pty.active.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut remove_idx = None;
    for (idx, entry) in table.entries.iter_mut().enumerate() {
        if entry.master_guest_fd == guest_fd {
            entry.child_kill.store(true, Ordering::Release);
            #[cfg(unix)]
            if entry.slave_host_fd >= 0 {
                unsafe {
                    close(entry.slave_host_fd);
                }
                entry.slave_host_fd = -1;
            }
            remove_idx = Some(idx);
            break;
        }
        entry.slave_guest_fds.retain(|&fd| fd != guest_fd);
    }
    if let Some(idx) = remove_idx {
        table.entries.remove(idx);
        process.pty.active.store(table.entries.len(), Ordering::Release);
    }
}

fn find_entry_mut(table: &mut PtyTable, guest_fd: u32) -> Option<&mut PtyEntry> {
    table
        .entries
        .iter_mut()
        .find(|e| e.master_guest_fd == guest_fd || e.slave_guest_fds.contains(&guest_fd))
}

pub(crate) fn ioctl(process: &Process, frame: &mut TrapFrame) -> bool {
    let fd = frame.arguments[0] as u32;
    let req = frame.arguments[1] as u32;
    let arg = frame.arguments[2];

    const FIOCLEX: u32 = 0x2000_6601;
    const FIONCLEX: u32 = 0x2000_6602;
    if req == FIONBIO || req == FIOCLEX || req == FIONCLEX {
        return process.complete_bsd_ok(frame, 0);
    }
    if req == FIONREAD {
        if let Some(copy_out) = process.copy_out {
            let zero = 0i32.to_le_bytes();
            let _ = unsafe { copy_out(process.host_context, arg, zero.as_ptr(), zero.len()) };
        }
        return process.complete_bsd_ok(frame, 0);
    }

    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = find_entry_mut(&mut table, fd) else {
        let group = ((req >> 8) & 0xff) as u8;
        if group == b't' {
            return process.complete_bsd_errno(frame, Errno::Enotty);
        }
        return process.complete_bsd_errno(frame, Errno::Enotsup);
    };

    match req {
        TIOCPTYGRANT | TIOCPTYUNLK | TIOCSCTTY => process.complete_bsd_ok(frame, 0),
        TIOCPTYGNAME => {
            let Some(copy_out) = process.copy_out else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let mut buf = [0u8; 128];
            let bytes = entry.name.as_bytes();
            let len = bytes.len().min(buf.len() - 1);
            buf[..len].copy_from_slice(&bytes[..len]);
            if unsafe { copy_out(process.host_context, arg, buf.as_ptr(), len + 1) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        TIOCGWINSZ => {
            let Some(copy_out) = process.copy_out else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let ws = *entry.winsize.lock().unwrap_or_else(|e| e.into_inner());
            let mut raw = [0u8; 8];
            for (i, &v) in ws.iter().enumerate() {
                raw[i * 2..i * 2 + 2].copy_from_slice(&v.to_le_bytes());
            }
            if unsafe { copy_out(process.host_context, arg, raw.as_ptr(), raw.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        TIOCSWINSZ => {
            let Some(copy_in) = process.copy_in else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let mut raw = [0u8; 8];
            if unsafe { copy_in(process.host_context, arg, raw.as_mut_ptr(), raw.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let mut ws = entry.winsize.lock().unwrap_or_else(|e| e.into_inner());
            for i in 0..4 {
                ws[i] = u16::from_le_bytes([raw[i * 2], raw[i * 2 + 1]]);
            }
            process.complete_bsd_ok(frame, 0)
        }
        TIOCGETA => {
            let Some(copy_out) = process.copy_out else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let t = *entry.termios.lock().unwrap_or_else(|e| e.into_inner());
            if unsafe { copy_out(process.host_context, arg, t.as_ptr(), t.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        TIOCSETA | TIOCSETAW | TIOCSETAF => {
            let Some(copy_in) = process.copy_in else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let mut raw = [0u8; DARWIN_TERMIOS_SIZE];
            if unsafe { copy_in(process.host_context, arg, raw.as_mut_ptr(), raw.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            *entry.termios.lock().unwrap_or_else(|e| e.into_inner()) = raw;
            process.complete_bsd_ok(frame, 0)
        }
        TIOCGPGRP => {
            let Some(copy_out) = process.copy_out else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let raw = entry.pgrp.to_le_bytes();
            if unsafe { copy_out(process.host_context, arg, raw.as_ptr(), raw.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        TIOCSPGRP => {
            let Some(copy_in) = process.copy_in else {
                return process.complete_bsd_errno(frame, Errno::Efault);
            };
            let mut raw = [0u8; 4];
            if unsafe { copy_in(process.host_context, arg, raw.as_mut_ptr(), raw.len()) } != 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            entry.pgrp = i32::from_le_bytes(raw);
            process.complete_bsd_ok(frame, 0)
        }
        _ => process.complete_bsd_ok(frame, 0),
    }
}

#[cfg(unix)]
fn populate_launchd_service_cache(process: &Process, adesc_ptr: u64) {
    if adesc_ptr == 0 {
        return;
    }
    let Some(copy_in) = process.copy_in else {
        return;
    };
    let Some(copy_out) = process.copy_out else {
        return;
    };
    let mut desc_bytes = [0u8; 96];
    if unsafe { copy_in(process.host_context, adesc_ptr, desc_bytes.as_mut_ptr(), 96) } != 0 {
        return;
    }
    let pa_ptr = u64::from_le_bytes(desc_bytes[40..48].try_into().unwrap());
    if pa_ptr == 0 {
        return;
    }
    let mut pahdr = [0u8; 8];
    if unsafe { copy_in(process.host_context, pa_ptr, pahdr.as_mut_ptr(), 8) } != 0 {
        return;
    }
    let count = i32::from_le_bytes(pahdr[4..8].try_into().unwrap()).clamp(0, 64) as u64;
    let mut mem_port = 0u32;
    for i in 0..count {
        let mut act = [0u8; 24];
        if unsafe { copy_in(process.host_context, pa_ptr + 8 + i * 24, act.as_mut_ptr(), 24) } != 0
        {
            break;
        }
        let ptype = i32::from_le_bytes(act[0..4].try_into().unwrap());
        let port = u32::from_le_bytes(act[8..12].try_into().unwrap());
        let which = i32::from_le_bytes(act[20..24].try_into().unwrap());
        if ptype == 4 && which == 0 && port != 0 {
            mem_port = port;
            break;
        }
    }
    if mem_port == 0 {
        return;
    }
    let Some(info) = process.mach_hub.lookup_memory_entry_info(process.pid, mem_port) else {
        return;
    };
    let plist_path = crate::host::posix::resolve_guest_path("/System/Library/xpc/launchd.plist");
    let Ok(bytes) = std::fs::read(&plist_path) else {
        return;
    };
    if bytes.len() as u64 > info.size {
        eprintln!(
            "[launchd_cache_loader] plist too large: {} > {}",
            bytes.len(),
            info.size
        );
        return;
    }
    if info.src_addr != 0 {
        let rc = unsafe { copy_out(process.host_context, info.src_addr, bytes.as_ptr(), bytes.len()) };
        if std::env::var_os("HM_TRACE_LAUNCHD_LOG").is_some() {
            eprintln!(
                "[launchd_cache_loader] wrote {} bytes to port={mem_port:#x} addr={:#x} rc={rc}",
                bytes.len(),
                info.src_addr
            );
        }
    } else if info.fd >= 0 {
        extern "C" {
            fn pwrite(fd: i32, buf: *const std::ffi::c_void, count: usize, offset: i64) -> isize;
        }
        let n = unsafe {
            pwrite(
                info.fd,
                bytes.as_ptr() as *const std::ffi::c_void,
                bytes.len(),
                info.base_offset as i64,
            )
        };
        if std::env::var_os("HM_TRACE_LAUNCHD_LOG").is_some() {
            eprintln!(
                "[launchd_cache_loader] pwrite {n}/{} bytes to port={mem_port:#x} fd={} off={}",
                bytes.len(),
                info.fd,
                info.base_offset
            );
        }
    }
}

#[cfg(unix)]
pub(crate) fn posix_spawn(process: &Process, frame: &mut TrapFrame) -> bool {
    let pid_ptr = frame.arguments[0];
    let path_ptr = frame.arguments[1];
    // Virtual Process Model: try spawning a registered Apple daemon or .appex
    // executable as a new in-process virtual process before falling back to
    // the interactive PTY shell path.
    if path_ptr != 0 {
        let mut path_buf = [0u8; 512];
        if let Ok(total) = super::Process::copy_in_cstr(process, path_ptr, &mut path_buf) {
            if let Ok(path_str) = std::str::from_utf8(&path_buf[..total]) {
                if let Some(vpid) = process.mach_hub.spawn_executable(path_str) {
                    if path_str == "/usr/libexec/launchd_cache_loader" {
                        populate_launchd_service_cache(process, frame.arguments[2]);
                    }
                    if pid_ptr != 0 {
                        if let Some(copy_out) = process.copy_out {
                            let raw = (vpid as i32).to_le_bytes();
                            if unsafe {
                                copy_out(process.host_context, pid_ptr, raw.as_ptr(), raw.len())
                            } != 0
                            {
                                return process.complete_bsd_errno(frame, Errno::Efault);
                            }
                        }
                    }
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "VPM posix_spawn: parent={} path={} -> vpid={}",
                            process.pid, path_str, vpid
                        ),
                    );
                    return process.complete_bsd_ok(frame, 0);
                }
            }
        }
    }
    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = table
        .entries
        .iter_mut()
        .rev()
        .find(|e| e.child_pid.is_none() && e.slave_host_fd >= 0)
    else {
        return process.complete_bsd_errno(frame, Errno::Enoent);
    };

    let child_pid = 2000u32.wrapping_add(entry.id);
    let shell_fd = unsafe { dup(entry.slave_host_fd) };
    if shell_fd < 0 {
        return process.complete_bsd_errno(frame, Errno::Emfile);
    }

    entry.child_pid = Some(child_pid);
    entry.pgrp = child_pid as i32;
    entry.child_exited.store(false, Ordering::Release);
    entry.child_kill.store(false, Ordering::Release);

    let tty_short = entry
        .name
        .strip_prefix("/dev/")
        .unwrap_or("ttys000")
        .to_string();
    let winsize = Arc::clone(&entry.winsize);
    let termios = Arc::clone(&entry.termios);
    let exited = Arc::clone(&entry.child_exited);
    let kill = Arc::clone(&entry.child_kill);
    drop(table);

    if pid_ptr != 0 {
        if let Some(copy_out) = process.copy_out {
            let raw = (child_pid as i32).to_le_bytes();
            if unsafe { copy_out(process.host_context, pid_ptr, raw.as_ptr(), raw.len()) } != 0 {
                unsafe {
                    close(shell_fd);
                }
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
        }
    }

    let _ = std::thread::Builder::new()
        .name(format!("hm-ios-pty-{child_pid}"))
        .spawn(move || {
            run_ios_shell(shell_fd, child_pid, &tty_short, winsize, termios, &kill);
            exited.store(true, Ordering::Release);
            unsafe {
                close(shell_fd);
            }
        });

    process.complete_bsd_ok(frame, 0)
}

#[cfg(not(unix))]
pub(crate) fn posix_spawn(process: &Process, frame: &mut TrapFrame) -> bool {
    process.complete_bsd_errno(frame, Errno::Enosys)
}

pub(crate) fn wait4(process: &Process, frame: &mut TrapFrame) -> bool {
    let target_pid = frame.arguments[0] as i32;
    let status_ptr = frame.arguments[1];
    let options = frame.arguments[2] as u32;

    let mut table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut found_any = false;
    for entry in table.entries.iter_mut() {
        let Some(cpid) = entry.child_pid else {
            continue;
        };
        if target_pid > 0 && target_pid as u32 != cpid {
            continue;
        }
        found_any = true;
        if entry.child_exited.load(Ordering::Acquire) {
            entry.child_pid = None;
            if status_ptr != 0 {
                if let Some(copy_out) = process.copy_out {
                    let zero = 0i32.to_le_bytes();
                    let _ = unsafe {
                        copy_out(process.host_context, status_ptr, zero.as_ptr(), zero.len())
                    };
                }
            }
            return process.complete_bsd_ok(frame, u64::from(cpid));
        }
    }
    if found_any && (options & WNOHANG) != 0 {
        return process.complete_bsd_ok(frame, 0);
    }
    process.complete_bsd_errno(frame, Errno::Echild)
}

pub(crate) fn kill(process: &Process, frame: &mut TrapFrame) -> bool {
    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGKILL: i32 = 9;
    const SIGTERM: i32 = 15;
    let pid = frame.arguments[0] as i32;
    let sig = frame.arguments[1] as i32;
    let target = pid.unsigned_abs();
    let table = process.pty.inner.lock().unwrap_or_else(|e| e.into_inner());
    for entry in &table.entries {
        if entry.child_pid == Some(target) {
            if entry.child_exited.load(Ordering::Acquire) {
                return process.complete_bsd_errno(frame, Errno::Esrch);
            }
            if matches!(sig, SIGHUP | SIGINT | SIGKILL | SIGTERM) {
                entry.child_kill.store(true, Ordering::Release);
            }
            return process.complete_bsd_ok(frame, 0);
        }
    }
    if target == process.pid || process.mach_hub.is_process_live(target) {
        return process.complete_bsd_ok(frame, 0);
    }
    process.complete_bsd_errno(frame, Errno::Esrch)
}

// ============================================================================
// Authentic iOS Darwin Virtual Filesystem & Interactive Zsh-Style Shell
// ============================================================================

#[cfg(unix)]
fn write_all_fd(fd: i32, mut data: &[u8]) -> bool {
    while !data.is_empty() {
        let n = unsafe { write(fd, data.as_ptr(), data.len()) };
        if n <= 0 {
            return false;
        }
        data = &data[n as usize..];
    }
    true
}

#[cfg(unix)]
fn write_crlf(fd: i32, text: &str) -> bool {
    let mut out = Vec::with_capacity(text.len() + 16);
    for b in text.bytes() {
        if b == b'\n' {
            out.push(b'\r');
        }
        out.push(b);
    }
    write_all_fd(fd, &out)
}

#[cfg(unix)]
fn format_darwin_login_time() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // Civil date from Unix epoch (UTC+8 fallback or UTC)
    let days = secs.div_euclid(86400);
    let sod = secs.rem_euclid(86400);
    let hh = sod / 3600;
    let mm = (sod % 3600) / 60;
    let ss = sod % 60;
    let wday = ((days + 4).rem_euclid(7)) as usize;
    let wdays = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    // Howard Hinnant's civil_from_days
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as usize;
    let months = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{} {} {:2} {:02}:{:02}:{:02}",
        wdays[wday],
        months[(m - 1).min(11)],
        d,
        hh,
        mm,
        ss
    )
}

#[cfg(unix)]
struct DarwinFs {
    data_root: PathBuf,
    sysroot: PathBuf,
}

#[cfg(unix)]
impl DarwinFs {
    fn detect() -> Self {
        let data_root = if Path::new("/data/storage/el2/base/files").is_dir() {
            PathBuf::from("/data/storage/el2/base/files")
        } else {
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/tmp"))
        };
        let ios_root_cfg = super::vpm_proc::ios_root();
        let sysroot = if !ios_root_cfg.is_empty() && Path::new(&ios_root_cfg).is_dir() {
            PathBuf::from(ios_root_cfg)
        } else {
            let ios_root = data_root.join("ios-root");
            let legacy = data_root.join("sysroot");
            if ios_root.is_dir() {
                ios_root
            } else if legacy.is_dir() {
                legacy
            } else {
                data_root.clone()
            }
        };
        Self { data_root, sysroot }
    }

    fn normalize_virtual(cwd: &str, input: &str, home: &str) -> String {
        let expanded = if input == "~" {
            home.to_string()
        } else if let Some(rest) = input.strip_prefix("~/") {
            format!("{home}/{rest}")
        } else if input.starts_with('/') {
            input.to_string()
        } else if cwd == "/" {
            format!("/{input}")
        } else {
            format!("{cwd}/{input}")
        };
        let mut stack: Vec<String> = Vec::new();
        for comp in Path::new(&expanded).components() {
            match comp {
                Component::RootDir => stack.clear(),
                Component::CurDir => {}
                Component::ParentDir => {
                    stack.pop();
                }
                Component::Normal(seg) => stack.push(seg.to_string_lossy().into_owned()),
                Component::Prefix(_) => {}
            }
        }
        if stack.is_empty() {
            "/".to_string()
        } else {
            format!("/{}", stack.join("/"))
        }
    }

    fn to_host(&self, vpath: &str) -> Option<PathBuf> {
        let p = vpath.strip_prefix("/private").unwrap_or(vpath);
        if p == "/var/mobile" {
            return Some(self.data_root.clone());
        }
        if let Some(rest) = p.strip_prefix("/var/mobile/") {
            return Some(self.data_root.join(rest));
        }
        if p == "/tmp" {
            let tmp = self.data_root.join("tmp");
            let _ = std::fs::create_dir_all(&tmp);
            return Some(tmp);
        }
        if let Some(rest) = p.strip_prefix("/tmp/") {
            let tmp = self.data_root.join("tmp");
            let _ = std::fs::create_dir_all(&tmp);
            return Some(tmp.join(rest));
        }
        if let Some(rest) = p.strip_prefix('/') {
            let candidate = self.sysroot.join(rest);
            if candidate.exists() {
                return Some(candidate);
            }
        }
        let direct = PathBuf::from(vpath);
        if direct.exists() {
            return Some(direct);
        }
        None
    }

    fn is_virtual_dir(&self, vpath: &str) -> bool {
        matches!(
            vpath,
            "/" | "/var"
                | "/private"
                | "/private/var"
                | "/var/mobile"
                | "/private/var/mobile"
                | "/dev"
                | "/tmp"
                | "/System"
                | "/usr"
                | "/Applications"
        ) || self.to_host(vpath).is_some_and(|p| p.is_dir())
    }

    fn list_virtual_dir(&self, vpath: &str) -> Result<Vec<(String, bool, u64)>, String> {
        let mut entries: BTreeMap<String, (bool, u64)> = BTreeMap::new();
        match vpath {
            "/" => {
                for name in ["Applications", "Library", "System", "dev", "private", "tmp", "usr", "var"] {
                    entries.insert(name.into(), (true, 64));
                }
            }
            "/var" | "/private/var" => {
                entries.insert("mobile".into(), (true, 64));
                entries.insert("tmp".into(), (true, 64));
            }
            "/private" => {
                entries.insert("var".into(), (true, 64));
                entries.insert("tmp".into(), (true, 64));
            }
            "/dev" => {
                for name in ["null", "ptmx", "random", "ttys000", "urandom", "zero"] {
                    entries.insert(name.into(), (false, 0));
                }
            }
            _ => {}
        }
        if let Some(host) = self.to_host(vpath) {
            if host.is_dir() {
                if let Ok(rd) = std::fs::read_dir(&host) {
                    for ent in rd.flatten() {
                        let name = ent.file_name().to_string_lossy().into_owned();
                        if name == ".hm_sys" {
                            continue;
                        }
                        let meta = ent.metadata().ok();
                        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
                        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                        entries.insert(name, (is_dir, len));
                    }
                }
            } else if entries.is_empty() {
                return Err(format!("Not a directory: {vpath}"));
            }
        } else if entries.is_empty() {
            return Err(format!("No such file or directory: {vpath}"));
        }
        Ok(entries
            .into_iter()
            .map(|(k, (is_dir, len))| (k, is_dir, len))
            .collect())
    }
}

#[cfg(unix)]
const SHELL_BUILTINS: &[&str] = &[
    "base64", "basename", "cat", "cd", "clear", "cp", "cut", "date", "df", "dirname", "echo", "env", "exit",
    "export", "false", "file", "find", "flight", "free", "grep", "head", "help", "hexdump", "history",
    "hostname", "id", "input", "kill", "killall", "launchctl", "log", "logout", "ls", "mkdir",
    "mv", "open", "pgrep", "pkill", "pmap", "printf", "probe", "ps", "pwd", "reset", "rm", "seq", "simctl",
    "sleep", "sort", "stat", "stty", "sw_vers", "sysctl", "tail", "top", "touch", "tr", "trace", "true",
    "uiopen", "uname", "uniq", "unset", "uptime", "vm_stat", "vmmap", "wc", "which", "whoami",
    "wm", "xcrun",
];

#[cfg(unix)]
struct ShellState {
    fs: DarwinFs,
    cwd: String,
    home: String,
    tty_short: String,
    pid: u32,
    winsize: Arc<Mutex<[u16; 4]>>,
    termios: Arc<Mutex<[u8; DARWIN_TERMIOS_SIZE]>>,
    env: BTreeMap<String, String>,
    history: Vec<String>,
    last_status: i32,
}

#[cfg(unix)]
impl ShellState {
    fn prompt_display_dir(&self) -> String {
        if self.cwd == self.home {
            "~".to_string()
        } else if let Some(rest) = self.cwd.strip_prefix(&format!("{}/", self.home)) {
            format!("~/{rest}")
        } else {
            self.cwd.clone()
        }
    }

    fn format_prompt(&self) -> String {
        let dir = self.prompt_display_dir();
        // OSC 0 window/tab title + classic iOS Darwin zsh prompt: `iPhone:~ mobile% `
        format!("\x1b]0;iPhone: {dir}\x07\x1b[1;32miPhone\x1b[0m:\x1b[1;34m{dir}\x1b[0m mobile% ")
    }

    fn echo_enabled(&self) -> bool {
        let t = self.termios.lock().unwrap_or_else(|e| e.into_inner());
        let lflag = u64::from_le_bytes(t[24..32].try_into().unwrap());
        (lflag & 0x0008) != 0 // Darwin ECHO = 0x8
    }

    fn redraw_line(&self, fd: i32, buf: &[u8], cursor: usize) -> bool {
        let prompt = self.format_prompt();
        let mut seq = Vec::with_capacity(prompt.len() + buf.len() + 32);
        seq.extend_from_slice(b"\r\x1b[K");
        seq.extend_from_slice(prompt.as_bytes());
        seq.extend_from_slice(buf);
        let tail = buf.len().saturating_sub(cursor);
        if tail > 0 {
            seq.extend_from_slice(format!("\x1b[{tail}D").as_bytes());
        }
        write_all_fd(fd, &seq)
    }

    fn tab_complete(&self, line: &mut Vec<u8>, cursor: &mut usize) -> Option<String> {
        let prefix_str = String::from_utf8_lossy(&line[..*cursor]).to_string();
        let token_start = prefix_str
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &prefix_str[token_start..];
        let is_first_word = prefix_str[..token_start].trim().is_empty();

        let mut matches: Vec<String> = Vec::new();
        if is_first_word && !token.contains('/') {
            for &b in SHELL_BUILTINS {
                if b.starts_with(token) {
                    matches.push(b.to_string());
                }
            }
        } else {
            let (dir_part, leaf_prefix) = match token.rfind('/') {
                Some(idx) => (&token[..=idx], &token[idx + 1..]),
                None => ("", token),
            };
            let search_vdir = if dir_part.is_empty() {
                self.cwd.clone()
            } else {
                DarwinFs::normalize_virtual(&self.cwd, dir_part, &self.home)
            };
            if let Ok(entries) = self.fs.list_virtual_dir(&search_vdir) {
                for (name, is_dir, _) in entries {
                    if name.starts_with(leaf_prefix) {
                        let suffix = if is_dir { "/" } else { "" };
                        matches.push(format!("{dir_part}{name}{suffix}"));
                    }
                }
            }
        }

        if matches.is_empty() {
            return None;
        }
        if matches.len() == 1 {
            let completed = &matches[0];
            let rest = completed.strip_prefix(token).unwrap_or("");
            if !rest.is_empty() {
                let mut add = rest.as_bytes().to_vec();
                if !completed.ends_with('/') && is_first_word {
                    add.push(b' ');
                }
                line.splice(*cursor..*cursor, add.iter().copied());
                *cursor += add.len();
            }
            return None;
        }
        Some(matches.join("  "))
    }
}

#[cfg(unix)]
fn run_ios_shell(
    fd: i32,
    pid: u32,
    tty_short: &str,
    winsize: Arc<Mutex<[u16; 4]>>,
    termios: Arc<Mutex<[u8; DARWIN_TERMIOS_SIZE]>>,
    kill: &AtomicBool,
) {
    let fs = DarwinFs::detect();
    let home = "/var/mobile".to_string();
    let mut env = BTreeMap::new();
    env.insert("USER".into(), "mobile".into());
    env.insert("LOGNAME".into(), "mobile".into());
    env.insert("HOME".into(), home.clone());
    env.insert("PWD".into(), home.clone());
    env.insert("SHELL".into(), "/bin/zsh".into());
    env.insert("TERM".into(), "xterm-256color".into());
    env.insert("LANG".into(), "en_US.UTF-8".into());
    env.insert("LC_ALL".into(), "en_US.UTF-8".into());
    env.insert(
        "PATH".into(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
    );

    let mut st = ShellState {
        fs,
        cwd: home.clone(),
        home,
        tty_short: tty_short.to_string(),
        pid,
        winsize,
        termios,
        env,
        history: Vec::new(),
        last_status: 0,
    };

    // Authentic iOS `login` banner: `Last login: Tue Dec  8 19:36:47 on ttys000`
    let banner = format!("Last login: {} on {}\n", format_darwin_login_time(), st.tty_short);
    if !write_crlf(fd, &banner) {
        return;
    }
    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
        return;
    }

    let mut line = Vec::<u8>::new();
    let mut cursor = 0usize;
    let mut hist_idx: Option<usize> = None;
    let mut esc_state = 0u8; // 0=normal, 1=ESC, 2=CSI ('[')
    let mut buf = [0u8; 256];
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };

    while !kill.load(Ordering::Acquire) {
        pfd.revents = 0;
        let ready = unsafe { poll(&mut pfd as *mut PollFd, 1, 50) };
        if ready < 0 {
            break;
        }
        if ready == 0 {
            continue;
        }
        let n = unsafe { read(fd, buf.as_mut_ptr(), buf.len()) };
        if n <= 0 {
            break;
        }
        for &b in &buf[..n as usize] {
            if esc_state == 1 {
                if b == b'[' {
                    esc_state = 2;
                } else {
                    esc_state = 0;
                }
                continue;
            }
            if esc_state == 2 {
                esc_state = 0;
                match b {
                    b'A' => {
                        // Up arrow: previous history
                        if !st.history.is_empty() {
                            let next = match hist_idx {
                                None => st.history.len() - 1,
                                Some(0) => 0,
                                Some(i) => i - 1,
                            };
                            hist_idx = Some(next);
                            line = st.history[next].as_bytes().to_vec();
                            cursor = line.len();
                            if !st.redraw_line(fd, &line, cursor) {
                                return;
                            }
                        }
                    }
                    b'B' => {
                        // Down arrow: next history
                        if let Some(i) = hist_idx {
                            if i + 1 < st.history.len() {
                                hist_idx = Some(i + 1);
                                line = st.history[i + 1].as_bytes().to_vec();
                            } else {
                                hist_idx = None;
                                line.clear();
                            }
                            cursor = line.len();
                            if !st.redraw_line(fd, &line, cursor) {
                                return;
                            }
                        }
                    }
                    b'C' => {
                        // Right arrow
                        if cursor < line.len() {
                            cursor += 1;
                            if !write_all_fd(fd, b"\x1b[C") {
                                return;
                            }
                        }
                    }
                    b'D' => {
                        // Left arrow
                        if cursor > 0 {
                            cursor -= 1;
                            if !write_all_fd(fd, b"\x1b[D") {
                                return;
                            }
                        }
                    }
                    b'H' => {
                        cursor = 0;
                        if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                    b'F' => {
                        cursor = line.len();
                        if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                    _ => {}
                }
                continue;
            }

            match b {
                0x1b => {
                    esc_state = 1;
                }
                b'\r' | b'\n' => {
                    if !write_all_fd(fd, b"\r\n") {
                        return;
                    }
                    let cmd = String::from_utf8_lossy(&line).trim().to_string();
                    line.clear();
                    cursor = 0;
                    hist_idx = None;
                    if !cmd.is_empty() {
                        if st.history.last().map(|s| s.as_str()) != Some(cmd.as_str()) {
                            st.history.push(cmd.clone());
                            if st.history.len() > 200 {
                                st.history.remove(0);
                            }
                        }
                        if !run_command_line(fd, &cmd, &mut st) {
                            return;
                        }
                    }
                    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
                        return;
                    }
                }
                b'\t' => {
                    if let Some(options) = st.tab_complete(&mut line, &mut cursor) {
                        let _ = write_crlf(fd, &format!("\n{options}\n"));
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x7f | 0x08 => {
                    if cursor > 0 {
                        cursor -= 1;
                        line.remove(cursor);
                        if st.echo_enabled() && !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                }
                0x01 => {
                    // Ctrl+A
                    cursor = 0;
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x05 => {
                    // Ctrl+E
                    cursor = line.len();
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x0b => {
                    // Ctrl+K
                    line.truncate(cursor);
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x15 => {
                    // Ctrl+U
                    line.drain(..cursor);
                    cursor = 0;
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x17 => {
                    // Ctrl+W: delete previous word
                    while cursor > 0 && line[cursor - 1].is_ascii_whitespace() {
                        cursor -= 1;
                        line.remove(cursor);
                    }
                    while cursor > 0 && !line[cursor - 1].is_ascii_whitespace() {
                        cursor -= 1;
                        line.remove(cursor);
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x03 => {
                    // Ctrl+C
                    line.clear();
                    cursor = 0;
                    hist_idx = None;
                    st.last_status = 130;
                    if !write_all_fd(fd, b"^C\r\n") {
                        return;
                    }
                    if !write_all_fd(fd, st.format_prompt().as_bytes()) {
                        return;
                    }
                }
                0x04 => {
                    // Ctrl+D on empty line
                    if line.is_empty() {
                        let _ = write_crlf(fd, "logout\n\n[Process completed]\n");
                        return;
                    }
                }
                0x0c => {
                    // Ctrl+L
                    if !write_all_fd(fd, b"\x1b[2J\x1b[H") {
                        return;
                    }
                    if !st.redraw_line(fd, &line, cursor) {
                        return;
                    }
                }
                0x20..=0x7e => {
                    line.insert(cursor, b);
                    cursor += 1;
                    if st.echo_enabled() {
                        if cursor == line.len() {
                            if !write_all_fd(fd, &[b]) {
                                return;
                            }
                        } else if !st.redraw_line(fd, &line, cursor) {
                            return;
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(unix)]
fn expand_vars(s: &str, st: &ShellState) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'?' {
                out.push_str(&st.last_status.to_string());
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'$' {
                out.push_str(&st.pid.to_string());
                i += 2;
                continue;
            }
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let key = &s[start..end];
                if let Some(val) = st.env.get(key) {
                    out.push_str(val);
                }
                i = end;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

#[cfg(unix)]
fn split_shell_words(input: &str, st: &ShellState) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    words.push(expand_vars(&cur, st));
                    cur.clear();
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        words.push(expand_vars(&cur, st));
    }
    words
}

#[cfg(unix)]
#[derive(Copy, Clone, Eq, PartialEq)]
enum ChainOp {
    Always,
    And,
    Or,
}

#[cfg(unix)]
fn split_command_chain(line: &str) -> Vec<(ChainOp, String)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut next_op = ChainOp::Always;
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            cur.push(b as char);
            i += 1;
            continue;
        }
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                cur.push(b as char);
                cur.push(bytes[i + 1] as char);
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
            cur.push(b as char);
            i += 1;
            continue;
        }
        if b == b'\\' && i + 1 < bytes.len() {
            cur.push(b as char);
            cur.push(bytes[i + 1] as char);
            i += 2;
            continue;
        }
        if b == b'\'' {
            in_single = true;
            cur.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' {
            in_double = true;
            cur.push('"');
            i += 1;
            continue;
        }
        if b == b'#' && (cur.is_empty() || cur.ends_with(char::is_whitespace)) {
            break;
        }
        if b == b';' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::Always;
            i += 1;
            continue;
        }
        if b == b'&' && i + 1 < bytes.len() && bytes[i + 1] == b'&' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::And;
            i += 2;
            continue;
        }
        if b == b'|' && i + 1 < bytes.len() && bytes[i + 1] == b'|' {
            let trimmed = cur.trim().to_string();
            if !trimmed.is_empty() {
                out.push((next_op, trimmed));
            }
            cur.clear();
            next_op = ChainOp::Or;
            i += 2;
            continue;
        }
        cur.push(b as char);
        i += 1;
    }
    let trimmed = cur.trim().to_string();
    if !trimmed.is_empty() {
        out.push((next_op, trimmed));
    }
    out
}

/// Evaluate a command line supporting `;`, `&&`, `||`, `#` comments, pipes (`|`), and `>`/`>>` redirects.
#[cfg(unix)]
fn eval_command_line<F>(line: &str, st: &mut ShellState, mut emit: F) -> bool
where
    F: FnMut(&str),
{
    for (op, part) in split_command_chain(line) {
        match op {
            ChainOp::Always => {}
            ChainOp::And if st.last_status != 0 => continue,
            ChainOp::Or if st.last_status == 0 => continue,
            _ => {}
        }
        let (alive, out) = run_pipeline(&part, st);
        if !out.is_empty() {
            emit(&out);
        }
        if !alive {
            return false;
        }
    }
    true
}

/// Split a command line on `;`, `&&`, and `||`, then run each pipeline (`|`) and optional `>`/`>>` redirect.
#[cfg(unix)]
fn run_command_line(fd: i32, line: &str, st: &mut ShellState) -> bool {
    eval_command_line(line, st, |out| {
        let _ = write_crlf(fd, out);
    })
}

#[cfg(unix)]
fn run_pipeline(pipeline: &str, st: &mut ShellState) -> (bool, String) {
    // Handle trailing `>> file` or `> file` redirection on the final stage.
    let mut redir_append = false;
    let mut redir_target: Option<String> = None;
    let pipe_str = if let Some(idx) = pipeline.rfind(">>") {
        redir_append = true;
        redir_target = Some(pipeline[idx + 2..].trim().to_string());
        pipeline[..idx].trim()
    } else if let Some(idx) = pipeline.rfind('>') {
        redir_target = Some(pipeline[idx + 1..].trim().to_string());
        pipeline[..idx].trim()
    } else {
        pipeline
    };

    let stages: Vec<&str> = pipe_str.split('|').map(|s| s.trim()).collect();
    let mut stdin_buf = String::new();
    for stage in stages {
        let args = split_shell_words(stage, st);
        if args.is_empty() {
            continue;
        }
        let (alive, out) = run_single_command(&args, &stdin_buf, st);
        if !alive {
            return (false, out);
        }
        stdin_buf = out;
    }

    if let Some(target_raw) = redir_target {
        let vpath = DarwinFs::normalize_virtual(&st.cwd, &target_raw, &st.home);
        let host = st.fs.to_host(&vpath).unwrap_or_else(|| {
            let rel = vpath
                .strip_prefix("/var/mobile/")
                .unwrap_or(vpath.trim_start_matches('/'));
            st.fs.data_root.join(rel)
        });
        let res = if redir_append {
            use std::io::Write as _;
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&host)
                .and_then(|mut f| f.write_all(stdin_buf.as_bytes()))
        } else {
            std::fs::write(&host, stdin_buf.as_bytes())
        };
        if let Err(e) = res {
            st.last_status = 1;
            return (true, format!("zsh: {e}: {target_raw}\n"));
        }
        return (true, String::new());
    }

    (true, stdin_buf)
}

#[cfg(unix)]
fn run_single_command(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cmd = args[0].as_str();
    st.last_status = 0;

    match cmd {
        "exit" | "logout" => (false, "logout\n\n[Process completed]\n".to_string()),
        "true" => (true, String::new()),
        "false" => {
            st.last_status = 1;
            (true, String::new())
        }
        "clear" | "reset" => (true, "\x1b[2J\x1b[H".to_string()),
        "help" => (
            true,
            "Standard Darwin/iOS & mobile automation commands:\n  \
             Apps:     open, simctl, xcrun simctl, uiopen\n  \
             Input:    input <tap|doubletap|longpress|swipe|drag|keyevent>\n  \
             Logs:     log <show|stream|stats|erase>\n  \
             Display:  wm <size|density>\n  \
             Process:  ps, pgrep, pkill, kill, killall, top, launchctl, sleep\n  \
             Memory:   free, vm_stat, vmmap, pmap, df\n  \
             System:   sw_vers, uname, sysctl, id, whoami, hostname, date, uptime, stty\n  \
             Files:    ls, cd, pwd, cat, head, tail, grep, wc, sort, uniq, cut, tr,\n  \
                       find, stat, file, hexdump, mkdir, touch, cp, mv, rm, seq,\n  \
                       basename, dirname, echo, printf, env, export, unset, which, history, clear, exit\n"
                .to_string(),
        ),
        "pwd" => (true, format!("{}\n", st.cwd)),
        "whoami" => (true, "mobile\n".to_string()),
        "hostname" => (true, "iPhone\n".to_string()),
        "id" => (
            true,
            "uid=501(mobile) gid=501(mobile) groups=501(mobile),250(_analyticsusers),299(systemusers)\n"
                .to_string(),
        ),
        "sw_vers" => {
            let ver = super::sysctl::current_os_version();
            let build = super::sysctl::current_os_build();
            if args.iter().any(|a| a == "-productName") {
                (true, "iPhone OS\n".to_string())
            } else if args.iter().any(|a| a == "-productVersion") {
                (true, format!("{ver}\n"))
            } else if args.iter().any(|a| a == "-buildVersion") {
                (true, format!("{build}\n"))
            } else {
                (
                    true,
                    format!(
                        "ProductName:\t\tiPhone OS\nProductVersion:\t\t{ver}\nBuildVersion:\t\t{build}\n"
                    ),
                )
            }
        }
        "uname" => {
            let rel = super::sysctl::current_os_release();
            let machine = super::sysctl::current_machine();
            let kver = super::sysctl::current_kernel_version();
            let flags: String = args[1..]
                .iter()
                .filter(|a| a.starts_with('-'))
                .cloned()
                .collect();
            let out = if flags.contains('a') {
                format!("Darwin iPhone {rel} {kver} {machine}\n")
            } else if flags.contains('m') {
                format!("{machine}\n")
            } else if flags.contains('p') {
                "arm\n".to_string()
            } else if flags.contains('r') {
                format!("{rel}\n")
            } else if flags.contains('n') {
                "iPhone\n".to_string()
            } else {
                "Darwin\n".to_string()
            };
            (true, out)
        }
        "sysctl" => {
            let rel = super::sysctl::current_os_release();
            let build = super::sysctl::current_os_build();
            let machine = super::sysctl::current_machine();
            let board = super::sysctl::current_board();
            let table: &[(&str, &str)] = &[
                ("kern.ostype", "Darwin"),
                ("kern.osrelease", rel.as_str()),
                ("kern.osversion", build.as_str()),
                ("kern.hostname", "iPhone"),
                ("hw.machine", machine.as_str()),
                ("hw.model", board.as_str()),
                ("hw.ncpu", "8"),
                ("hw.activecpu", "8"),
                ("hw.pagesize", "16384"),
                ("hw.memsize", "8589934592"),
            ];
            let quiet = args.iter().any(|a| a == "-n");
            let queries: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(|s| s.as_str())
                .collect();
            let mut out = String::new();
            if queries.is_empty() {
                for (k, v) in table {
                    out.push_str(&format!("{k}: {v}\n"));
                }
            } else {
                for q in queries {
                    if let Some((_, v)) = table.iter().find(|(k, _)| *k == q) {
                        if quiet {
                            out.push_str(&format!("{v}\n"));
                        } else {
                            out.push_str(&format!("{q}: {v}\n"));
                        }
                    } else {
                        st.last_status = 1;
                        out.push_str(&format!("sysctl: unknown oid '{q}'\n"));
                    }
                }
            }
            (true, out)
        }
        "stty" => {
            let ws = *st.winsize.lock().unwrap_or_else(|e| e.into_inner());
            if args.get(1).map(|s| s.as_str()) == Some("size") {
                (true, format!("{} {}\n", ws[0], ws[1]))
            } else {
                (
                    true,
                    format!(
                        "speed 38400 baud; {} rows; {} columns;\nlflags: icanon isig iexten echo echoe echok\n",
                        ws[0], ws[1]
                    ),
                )
            }
        }
        "date" => (true, format!("{} UTC 2026\n", format_darwin_login_time())),
        "uptime" => (true, "19:36  up 1 day,  4:12, 1 user, load averages: 1.12 1.05 0.98\n".to_string()),
        "ps" => {
            let show_all = args.iter().skip(1).any(|a| a.contains('a') || a.contains('x') || a.contains('e'));
            let procs = super::vpm_proc::snapshot_processes();
            if procs.is_empty() {
                (
                    true,
                    format!(
                        "  PID TTY           TIME CMD\n    1 ??         0:12.40 /sbin/launchd\n   64 ??         0:08.15 /System/Library/CoreServices/SpringBoard.app/SpringBoard\n {:4} {:<8}   0:00.04 -zsh\n",
                        st.pid, st.tty_short
                    ),
                )
            } else {
                let mut out = format!("{:>5} {:>5} {:>4} {:<6} {}\n", "PID", "PPID", "UID", "STAT", "CMD");
                for p in &procs {
                    if p.exited && !show_all {
                        continue;
                    }
                    let stat = if p.exited {
                        format!("Z({})", p.exit_status)
                    } else if p.suspend_count > 0 {
                        "T".to_string()
                    } else {
                        "R".to_string()
                    };
                    out.push_str(&format!(
                        "{:>5} {:>5} {:>4} {:<6} {}\n",
                        p.pid, p.ppid, p.cred.euid, stat, p.executable
                    ));
                }
                out.push_str(&format!(
                    "{:>5} {:>5} {:>4} {:<6} -zsh ({})\n",
                    st.pid, 1, 501, "S+", st.tty_short
                ));
                (true, out)
            }
        }
        "launchctl" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            let filter = args.get(2).map(|s| s.as_str());
            let out = match sub {
                "list" | "services" | "print" => crate::mach_hub::format_services_report(filter),
                "storms" | "absent" => crate::mach_hub::format_storms_report(),
                "ports" | "pending" => {
                    let pid_filter = filter.and_then(|s| s.parse::<u32>().ok());
                    crate::mach_hub::format_ports_report(pid_filter)
                }
                "inbox" | "ipc" => {
                    let pid = filter.and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                    let (inbox, kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(pid);
                    format!("PID {pid} inbox={inbox}\nPID {pid} kq={kq}\n")
                }
                _ => {
                    st.last_status = 1;
                    "usage: launchctl <list|print|ports|storms> [filter]\n".to_string()
                }
            };
            (true, out)
        }
        "log" => cmd_log(args, st),
        "pgrep" => cmd_pgrep_pkill(false, args, st),
        "pkill" => cmd_pgrep_pkill(true, args, st),
        "sleep" => cmd_sleep(args, st),
        "top" => cmd_top(st),
        "free" => cmd_free(args),
        "vm_stat" => cmd_vm_stat(),
        "vmmap" | "pmap" => cmd_vmmap(cmd, st),
        "flight" => cmd_flight(args, st),
        "trace" => cmd_trace(args, st),
        "peek" => cmd_peek(args, st),
        "probe" => cmd_probe(args, st),
        "wm" => cmd_wm(args, st),
        "input" => cmd_input(args, st),
        "open" | "uiopen" => cmd_open_app(cmd, args, st),
        "simctl" => cmd_simctl(&args[1..], st),
        "xcrun" => {
            if args.get(1).map(|s| s.as_str()) == Some("simctl") {
                cmd_simctl(&args[2..], st)
            } else {
                st.last_status = 1;
                (true, "usage: xcrun simctl <list|listapps|launch|terminate|spawn|openurl|get_app_container|status|location> ...\n".to_string())
            }
        }
        "kill" => {
            let mut sig = 15i32;
            let mut target_pid: Option<u32> = None;
            for a in &args[1..] {
                if let Some(rest) = a.strip_prefix('-') {
                    if let Ok(n) = rest.parse::<i32>() {
                        sig = n;
                    } else if rest.eq_ignore_ascii_case("KILL") {
                        sig = 9;
                    } else if rest.eq_ignore_ascii_case("TERM") {
                        sig = 15;
                    }
                } else if let Ok(p) = a.parse::<u32>() {
                    target_pid = Some(p);
                }
            }
            match target_pid {
                Some(pid) => match super::vpm_proc::kill_guest_process(pid, sig) {
                    Ok(()) => (true, format!("sent signal {sig} to pid {pid}\n")),
                    Err(e) => {
                        st.last_status = 1;
                        (true, format!("kill: {e}\n"))
                    }
                },
                None => {
                    st.last_status = 1;
                    (true, "usage: kill [-9|-15] <pid>\n".to_string())
                }
            }
        }
        "killall" => {
            let mut sig = 15i32;
            let mut names: Vec<&str> = Vec::new();
            for a in &args[1..] {
                if let Some(rest) = a.strip_prefix('-') {
                    if let Ok(n) = rest.parse::<i32>() {
                        sig = n;
                    } else if rest.eq_ignore_ascii_case("KILL") {
                        sig = 9;
                    }
                } else {
                    names.push(a.as_str());
                }
            }
            if names.is_empty() {
                st.last_status = 1;
                (true, "usage: killall [-9] <name>\n".to_string())
            } else {
                let procs = super::vpm_proc::snapshot_processes();
                let mut out = String::new();
                let mut matched = 0usize;
                for p in &procs {
                    if p.exited || p.pid <= 1 {
                        continue;
                    }
                    let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                    if names.iter().any(|n| leaf.eq_ignore_ascii_case(n)) {
                        match super::vpm_proc::kill_guest_process(p.pid, sig) {
                            Ok(()) => {
                                matched += 1;
                                out.push_str(&format!("killed {} (pid {})\n", leaf, p.pid));
                            }
                            Err(e) => out.push_str(&format!("killall: {e}\n")),
                        }
                    }
                }
                if matched == 0 {
                    st.last_status = 1;
                    out.push_str(&format!("No matching processes belonging to you were found\n"));
                }
                (true, out)
            }
        }
        "df" => (
            true,
            "Filesystem     Size   Used  Avail Capacity  Mounted on\n/dev/disk0s1s1 256Gi   98Gi  158Gi    39%   /\n/dev/disk0s1s2 256Gi   98Gi  158Gi    39%   /private/var\n"
                .to_string(),
        ),
        "history" => {
            let mut out = String::new();
            for (i, h) in st.history.iter().enumerate() {
                out.push_str(&format!("{:5}  {h}\n", i + 1));
            }
            (true, out)
        }
        "echo" => {
            let no_nl = args.get(1).map(|s| s.as_str()) == Some("-n");
            let start = if no_nl { 2 } else { 1 };
            let mut s = args[start..].join(" ");
            if !no_nl {
                s.push('\n');
            }
            (true, s)
        }
        "printf" => {
            let s = args.get(1).cloned().unwrap_or_default().replace("\\n", "\n").replace("\\t", "\t");
            (true, s)
        }
        "env" => {
            let mut out = String::new();
            for (k, v) in &st.env {
                out.push_str(&format!("{k}={v}\n"));
            }
            (true, out)
        }
        "export" => {
            for arg in &args[1..] {
                if let Some((k, v)) = arg.split_once('=') {
                    st.env.insert(k.to_string(), v.to_string());
                }
            }
            (true, String::new())
        }
        "unset" => {
            for arg in &args[1..] {
                st.env.remove(arg);
            }
            (true, String::new())
        }
        "which" => {
            let mut out = String::new();
            for arg in &args[1..] {
                if matches!(arg.as_str(), "zsh" | "sh") || SHELL_BUILTINS.contains(&arg.as_str()) {
                    out.push_str(&format!("/usr/bin/{arg}\n"));
                } else {
                    st.last_status = 1;
                    out.push_str(&format!("{arg} not found\n"));
                }
            }
            (true, out)
        }
        "basename" => {
            let p = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let name = Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (true, format!("{name}\n"))
        }
        "dirname" => {
            let p = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let parent = Path::new(p)
                .parent()
                .map(|n| n.display().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ".".to_string());
            (true, format!("{parent}\n"))
        }
        "seq" => {
            let nums: Vec<i64> = args[1..].iter().filter_map(|s| s.parse().ok()).collect();
            let (start, end) = match nums.as_slice() {
                [n] => (1, *n),
                [a, b] => (*a, *b),
                _ => (1, 0),
            };
            let mut out = String::new();
            for v in start..=end.min(start + 10_000) {
                out.push_str(&format!("{v}\n"));
            }
            (true, out)
        }
        "cd" => {
            let raw = args.get(1).map(|s| s.as_str()).unwrap_or("~");
            let vpath = DarwinFs::normalize_virtual(&st.cwd, raw, &st.home);
            if st.fs.is_virtual_dir(&vpath) {
                st.cwd = vpath.clone();
                st.env.insert("PWD".into(), vpath);
                (true, String::new())
            } else {
                st.last_status = 1;
                (true, format!("cd: no such file or directory: {raw}\n"))
            }
        }
        "ls" => {
            let mut long = false;
            let mut all = false;
            let mut human = false;
            let mut targets = Vec::new();
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    if a.contains('l') {
                        long = true;
                    }
                    if a.contains('a') {
                        all = true;
                    }
                    if a.contains('h') {
                        human = true;
                    }
                } else if !a.starts_with("--") {
                    targets.push(a.as_str());
                }
            }
            let target = targets.first().copied().unwrap_or(".");
            let vpath = DarwinFs::normalize_virtual(&st.cwd, target, &st.home);
            match st.fs.list_virtual_dir(&vpath) {
                Ok(entries) => {
                    let mut out = String::new();
                    for (name, is_dir, len) in entries {
                        if !all && name.starts_with('.') {
                            continue;
                        }
                        if long {
                            let mode = if is_dir { "drwxr-xr-x" } else { "-rw-r--r--" };
                            let size_str = if human && len >= 1024 * 1024 {
                                format!("{:>5.1}M", len as f64 / (1024.0 * 1024.0))
                            } else if human && len >= 1024 {
                                format!("{:>5.1}K", len as f64 / 1024.0)
                            } else {
                                format!("{:>6}", len)
                            };
                            if is_dir {
                                out.push_str(&format!(
                                    "{mode}  1 mobile  staff {size_str} Dec  8 19:36 \x1b[1;34m{name}\x1b[0m\n"
                                ));
                            } else {
                                out.push_str(&format!(
                                    "{mode}  1 mobile  staff {size_str} Dec  8 19:36 {name}\n"
                                ));
                            }
                        } else if is_dir {
                            out.push_str(&format!("\x1b[1;34m{name}\x1b[0m  "));
                        } else {
                            out.push_str(&format!("{name}  "));
                        }
                    }
                    if !long && !out.is_empty() {
                        out.push('\n');
                    }
                    (true, out)
                }
                Err(e) => {
                    st.last_status = 1;
                    (true, format!("ls: {e}\n"))
                }
            }
        }
        "base64" => {
            // Binary-safe export for debugging: base64 <file> [offset] [len]
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: base64 <file> [offset] [len]\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                Some(bytes) => {
                    let off = args.get(2).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(bytes.len());
                    let len = args.get(3).and_then(|v| v.parse::<usize>().ok()).unwrap_or(bytes.len() - off).min(bytes.len() - off);
                    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
                    let data = &bytes[off..off + len];
                    let mut out = String::with_capacity(len / 3 * 4 + 8);
                    for c in data.chunks(3) {
                        let n = (u32::from(c[0]) << 16)
                            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                            | u32::from(*c.get(2).unwrap_or(&0));
                        out.push(T[(n >> 18) as usize & 63] as char);
                        out.push(T[(n >> 12) as usize & 63] as char);
                        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
                        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
                    }
                    out.push('\n');
                    (true, out)
                }
                None => {
                    st.last_status = 1;
                    (true, format!("base64: {a}: No such file or directory\n"))
                }
            }
        }
        "cat" => {
            if args.len() == 1 {
                return (true, stdin_buf.to_string());
            }
            let mut out = String::new();
            for a in &args[1..] {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(bytes) => {
                        let s = String::from_utf8_lossy(&bytes);
                        out.push_str(&s);
                        if !s.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    None => {
                        st.last_status = 1;
                        out.push_str(&format!("cat: {a}: No such file or directory\n"));
                    }
                }
            }
            (true, out)
        }
        "head" | "tail" => {
            let mut n = 10usize;
            let mut file_arg = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "-n" && i + 1 < args.len() {
                    n = args[i + 1].parse().unwrap_or(10);
                    i += 2;
                } else if let Some(rest) = args[i].strip_prefix('-') {
                    if let Ok(v) = rest.parse::<usize>() {
                        n = v;
                    }
                    i += 1;
                } else {
                    file_arg = Some(args[i].as_str());
                    i += 1;
                }
            }
            let content = if let Some(f) = file_arg {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 1;
                        return (true, format!("{cmd}: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let lines: Vec<&str> = content.lines().collect();
            let slice = if cmd == "head" {
                &lines[..n.min(lines.len())]
            } else {
                &lines[lines.len().saturating_sub(n)..]
            };
            let mut out = slice.join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            (true, out)
        }
        "grep" => {
            let mut ignore_case = false;
            let mut invert = false;
            let mut count_only = false;
            let mut quiet = false;
            let mut line_numbers = false;
            let mut positional: Vec<&str> = Vec::new();
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    for ch in a[1..].chars() {
                        match ch {
                            'i' => ignore_case = true,
                            'v' => invert = true,
                            'c' => count_only = true,
                            'q' => quiet = true,
                            'n' => line_numbers = true,
                            _ => {}
                        }
                    }
                } else {
                    positional.push(a.as_str());
                }
            }
            let Some(&pattern) = positional.first() else {
                st.last_status = 2;
                return (true, "usage: grep [-ivcqn] pattern [file]\n".to_string());
            };
            let content = if let Some(&f) = positional.get(1) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 2;
                        return (true, format!("grep: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let pat_lc = pattern.to_ascii_lowercase();
            let mut out = String::new();
            let mut hits = 0usize;
            for (idx, ln) in content.lines().enumerate() {
                let matched = if ignore_case {
                    ln.to_ascii_lowercase().contains(&pat_lc)
                } else {
                    ln.contains(pattern)
                };
                if matched ^ invert {
                    hits += 1;
                    if !quiet && !count_only {
                        if line_numbers {
                            out.push_str(&format!("{}:{ln}\n", idx + 1));
                        } else {
                            out.push_str(ln);
                            out.push('\n');
                        }
                    }
                }
            }
            if hits == 0 {
                st.last_status = 1;
            }
            if quiet {
                (true, String::new())
            } else if count_only {
                (true, format!("{hits}\n"))
            } else {
                (true, out)
            }
        }
        "wc" => {
            let mut show_l = false;
            let mut show_w = false;
            let mut show_c = false;
            let mut file_arg: Option<&str> = None;
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    for ch in a[1..].chars() {
                        match ch {
                            'l' => show_l = true,
                            'w' => show_w = true,
                            'c' => show_c = true,
                            _ => {}
                        }
                    }
                } else {
                    file_arg = Some(a.as_str());
                }
            }
            let content = if let Some(f) = file_arg {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 1;
                        return (true, format!("wc: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let lines = content.lines().count();
            let words = content.split_whitespace().count();
            let bytes = content.len();
            if !show_l && !show_w && !show_c {
                (true, format!("{lines:8}{words:8}{bytes:8}\n"))
            } else {
                let mut parts = Vec::new();
                if show_l {
                    parts.push(lines.to_string());
                }
                if show_w {
                    parts.push(words.to_string());
                }
                if show_c {
                    parts.push(bytes.to_string());
                }
                (true, format!("{}\n", parts.join(" ")))
            }
        }
        "sort" => cmd_sort(args, stdin_buf, st),
        "uniq" => cmd_uniq(args, stdin_buf, st),
        "cut" => cmd_cut(args, stdin_buf, st),
        "tr" => cmd_tr(args, stdin_buf, st),
        "mkdir" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let rel = vpath
                    .strip_prefix("/var/mobile/")
                    .unwrap_or(vpath.trim_start_matches('/'));
                let host = st.fs.data_root.join(rel);
                if let Err(e) = std::fs::create_dir_all(&host) {
                    st.last_status = 1;
                    return (true, format!("mkdir: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "touch" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let rel = vpath
                    .strip_prefix("/var/mobile/")
                    .unwrap_or(vpath.trim_start_matches('/'));
                let host = st.fs.data_root.join(rel);
                if let Err(e) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&host)
                {
                    st.last_status = 1;
                    return (true, format!("touch: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "rm" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let Some(host) = st.fs.to_host(&vpath) else {
                    st.last_status = 1;
                    return (true, format!("rm: {a}: No such file or directory\n"));
                };
                let res = if host.is_dir() {
                    std::fs::remove_dir_all(&host)
                } else {
                    std::fs::remove_file(&host)
                };
                if let Err(e) = res {
                    st.last_status = 1;
                    return (true, format!("rm: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "cp" | "mv" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(|s| s.as_str())
                .collect();
            if pos.len() < 2 {
                st.last_status = 1;
                return (true, format!("usage: {cmd} source target\n"));
            }
            let src_v = DarwinFs::normalize_virtual(&st.cwd, pos[0], &st.home);
            let dst_v = DarwinFs::normalize_virtual(&st.cwd, pos[1], &st.home);
            let Some(src_h) = st.fs.to_host(&src_v) else {
                st.last_status = 1;
                return (true, format!("{cmd}: {}: No such file or directory\n", pos[0]));
            };
            let dst_rel = dst_v
                .strip_prefix("/var/mobile/")
                .unwrap_or(dst_v.trim_start_matches('/'));
            let dst_h = st.fs.data_root.join(dst_rel);
            let res = if cmd == "cp" {
                std::fs::copy(&src_h, &dst_h).map(|_| ())
            } else {
                std::fs::rename(&src_h, &dst_h)
            };
            if let Err(e) = res {
                st.last_status = 1;
                return (true, format!("{cmd}: {e}\n"));
            }
            (true, String::new())
        }
        "stat" => {
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: stat file\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            match st.fs.to_host(&vpath).and_then(|p| std::fs::metadata(p).ok()) {
                Some(m) => (
                    true,
                    format!(
                        "  File: {vpath}\n  Size: {}\tType: {}\n",
                        m.len(),
                        if m.is_dir() { "directory" } else { "regular file" }
                    ),
                ),
                None => {
                    st.last_status = 1;
                    (true, format!("stat: {a}: No such file or directory\n"))
                }
            }
        }
        "file" => {
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: file path\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            let Some(host) = st.fs.to_host(&vpath) else {
                st.last_status = 1;
                return (true, format!("{a}: cannot open (No such file or directory)\n"));
            };
            if host.is_dir() {
                return (true, format!("{a}: directory\n"));
            }
            let bytes = std::fs::read(&host).unwrap_or_default();
            let kind = if bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
                "Mach-O 64-bit arm64"
            } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "PNG image data"
            } else if bytes.starts_with(b"bplist00") {
                "Apple binary property list"
            } else if bytes.starts_with(b"ttcf") || bytes.starts_with(&[0, 1, 0, 0]) {
                "TrueType font data"
            } else if bytes.iter().all(|&b| b.is_ascii()) {
                "ASCII text"
            } else {
                "data"
            };
            (true, format!("{a}: {kind}\n"))
        }
        "hexdump" => {
            let Some(a) = args.iter().skip(1).find(|a| !a.starts_with('-')) else {
                st.last_status = 1;
                return (true, "usage: hexdump file\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            let Some(bytes) = st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) else {
                st.last_status = 1;
                return (true, format!("hexdump: {a}: No such file or directory\n"));
            };
            let mut out = String::new();
            for (row, chunk) in bytes.iter().take(256).collect::<Vec<_>>().chunks(16).enumerate() {
                out.push_str(&format!("{:08x}  ", row * 16));
                for (i, &&b) in chunk.iter().enumerate() {
                    out.push_str(&format!("{b:02x} "));
                    if i == 7 {
                        out.push(' ');
                    }
                }
                out.push('\n');
            }
            (true, out)
        }
        "find" => {
            let root_arg = args.get(1).map(|s| s.as_str()).unwrap_or(".");
            let vroot = DarwinFs::normalize_virtual(&st.cwd, root_arg, &st.home);
            let mut out = String::new();
            let mut stack = vec![(vroot, 0usize)];
            let mut limit = 200usize;
            while let Some((cur, depth)) = stack.pop() {
                out.push_str(&format!("{cur}\n"));
                limit = limit.saturating_sub(1);
                if limit == 0 || depth >= 3 {
                    continue;
                }
                if let Ok(entries) = st.fs.list_virtual_dir(&cur) {
                    for (name, is_dir, _) in entries.into_iter().rev() {
                        let child = if cur == "/" {
                            format!("/{name}")
                        } else {
                            format!("{cur}/{name}")
                        };
                        if is_dir {
                            stack.push((child, depth + 1));
                        } else if limit > 0 {
                            out.push_str(&format!("{child}\n"));
                            limit = limit.saturating_sub(1);
                        }
                    }
                }
            }
            (true, out)
        }
        other => {
            // Optional fallback to host /system/bin/sh for commands outside built-ins
            let shell_bin = if Path::new("/system/bin/sh").is_file() {
                "/system/bin/sh"
            } else {
                "/bin/sh"
            };
            let host_cwd = st.fs.to_host(&st.cwd).unwrap_or_else(|| st.fs.data_root.clone());
            match std::process::Command::new(shell_bin)
                .arg("-c")
                .arg(args.join(" "))
                .current_dir(host_cwd)
                .output()
            {
                Ok(out) => {
                    st.last_status = out.status.code().unwrap_or(1);
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    combined.push_str(&String::from_utf8_lossy(&out.stderr));
                    (true, combined)
                }
                Err(_) => {
                    st.last_status = 127;
                    (true, format!("zsh: command not found: {other}\n"))
                }
            }
        }
    }
}

#[cfg(unix)]
fn sim_send_touch(finger: u32, phase: u32, x: f32, y: f32) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_touch_c(
                finger: u32,
                phase: u32,
                norm_x: f32,
                norm_y: f32,
                time_ns: u64,
            );
        }
        unsafe {
            hm_ios_simulator_touch_c(finger, phase, x, y, 0);
        }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        super::iokit_sim::inject_hid_touch(finger, phase, x, y, 0);
    }
}

#[cfg(unix)]
fn sim_now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(unix)]
fn sim_normalize_coord(v: f32, max_px: u32) -> f32 {
    if v > 1.0 {
        (v / max_px.max(1) as f32).clamp(0.0, 1.0)
    } else {
        v.clamp(0.0, 1.0)
    }
}

#[cfg(unix)]
fn sim_swipe(x1: f32, y1: f32, x2: f32, y2: f32, dur_ms: u64, hold_end_ms: u64) {
    let steps = (dur_ms / 8).clamp(4, 150);
    let step_ms = (dur_ms / steps).max(1);
    sim_send_touch(0, 0, x1, y1);
    for s in 1..steps {
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
        let t = s as f32 / steps as f32;
        sim_send_touch(0, 1, x1 + (x2 - x1) * t, y1 + (y2 - y1) * t);
    }
    std::thread::sleep(std::time::Duration::from_millis(step_ms));
    sim_send_touch(0, 1, x2, y2);
    if hold_end_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(hold_end_ms));
    }
    sim_send_touch(0, 2, x2, y2);
}

#[cfg(unix)]
fn sim_open_app_bundle(bundle_id: &str) -> bool {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_open_app_c(bundle_id: *const std::ffi::c_char) -> bool;
        }
        let Ok(cstr) = std::ffi::CString::new(bundle_id) else {
            return false;
        };
        unsafe { hm_ios_simulator_open_app_c(cstr.as_ptr()) }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        !bundle_id.is_empty()
    }
}

#[cfg(unix)]
fn sim_set_location(lat: f64, lon: f64) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_set_host_location(
                latitude: f64,
                longitude: f64,
                altitude: f64,
                accuracy: f64,
                speed: f64,
                course: f64,
                timestamp_ms: i64,
                city: *const std::ffi::c_char,
                state: *const std::ffi::c_char,
                country: *const std::ffi::c_char,
                country_code: *const std::ffi::c_char,
                sub_locality: *const std::ffi::c_char,
                street: *const std::ffi::c_char,
                postal_code: *const std::ffi::c_char,
            );
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        unsafe {
            hm_ios_simulator_set_host_location(
                lat,
                lon,
                0.0,
                10.0,
                0.0,
                -1.0,
                ts_ms,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        let _ = (lat, lon);
    }
}

#[cfg(unix)]
// ArkUI consumes the latest requested angle and drives its normal hinge animation.
// Keep geometry, touch mapping and the 3D shell on the same path as manual folds.
static PENDING_HINGE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[no_mangle]
pub extern "C" fn hm_sim_take_hinge_angle() -> i32 {
    PENDING_HINGE.swap(-1, std::sync::atomic::Ordering::AcqRel)
}

fn cmd_input(args: &[String], st: &mut ShellState) -> (bool, String) {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("");
    let dm = super::iokit_sim::render_display_metrics();
    let (w, h) = (dm.native_width, dm.native_height);

    match sub {
        "hinge" => {
            let Some(deg) = args.get(2).and_then(|s| s.parse::<i32>().ok())
                .filter(|angle| (0..=180).contains(angle)) else {
                st.last_status = 1;
                return (true, "usage: input hinge <0..180>\n".into());
            };
            if !super::sysctl::is_iphone_duo() {
                st.last_status = 1;
                return (true, "input hinge requires a Duo display\n".into());
            }
            PENDING_HINGE.store(deg, std::sync::atomic::Ordering::Release);
            (true, format!("hinge queued {deg} degrees\n"))
        }
        "tap" if args.len() >= 4 => {
            let x = args[2].parse::<f32>().unwrap_or(-1.0);
            let y = args[3].parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (
                    true,
                    "usage: input tap <x> <y> (normalized 0..1 or pixels)\n".to_string(),
                );
            }
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            let (mut h0, mut t0) = (0u32, 0u32);
            unsafe { super::iokit_sim::hm_iokit_hid_queue_state(&mut h0, &mut t0) };
            sim_send_touch(0, 0, nx, ny);
            std::thread::sleep(std::time::Duration::from_millis(50));
            sim_send_touch(0, 2, nx, ny);
            let (mut h1, mut t1) = (0u32, 0u32);
            unsafe { super::iokit_sim::hm_iokit_hid_queue_state(&mut h1, &mut t1) };
            (true, format!("tap ({nx:.3}, {ny:.3}) q=({h0},{t0})->({h1},{t1})\n"))
        }
        "doubletap" if args.len() >= 4 => {
            let x = args[2].parse::<f32>().unwrap_or(-1.0);
            let y = args[3].parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (true, "usage: input doubletap <x> <y>\n".to_string());
            }
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            for i in 0..2 {
                sim_send_touch(0, 0, nx, ny);
                std::thread::sleep(std::time::Duration::from_millis(40));
                sim_send_touch(0, 2, nx, ny);
                if i == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(70));
                }
            }
            (true, format!("doubletap ({nx:.3}, {ny:.3})\n"))
        }
        "longpress" if args.len() >= 4 => {
            let x = args[2].parse::<f32>().unwrap_or(-1.0);
            let y = args[3].parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (true, "usage: input longpress <x> <y> [ms]\n".to_string());
            }
            let dur_ms = args
                .get(4)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(600)
                .clamp(100, 5000);
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            sim_send_touch(0, 0, nx, ny);
            std::thread::sleep(std::time::Duration::from_millis(dur_ms));
            sim_send_touch(0, 2, nx, ny);
            (true, format!("longpress ({nx:.3}, {ny:.3}) {dur_ms}ms\n"))
        }
        "swipe" if args.len() >= 6 => {
            let x1 = args[2].parse::<f32>().unwrap_or(0.5);
            let y1 = args[3].parse::<f32>().unwrap_or(0.5);
            let x2 = args[4].parse::<f32>().unwrap_or(0.5);
            let y2 = args[5].parse::<f32>().unwrap_or(0.5);
            let dur_ms = args
                .get(6)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(200)
                .clamp(40, 2000);
            let (nx1, ny1, nx2, ny2) = (
                sim_normalize_coord(x1, w),
                sim_normalize_coord(y1, h),
                sim_normalize_coord(x2, w),
                sim_normalize_coord(y2, h),
            );
            sim_swipe(nx1, ny1, nx2, ny2, dur_ms, 0);
            (
                true,
                format!("swipe ({nx1:.3},{ny1:.3}) -> ({nx2:.3},{ny2:.3}) {dur_ms}ms\n"),
            )
        }
        "drag" | "draganddrop" if args.len() >= 6 => {
            let x1 = args[2].parse::<f32>().unwrap_or(0.5);
            let y1 = args[3].parse::<f32>().unwrap_or(0.5);
            let x2 = args[4].parse::<f32>().unwrap_or(0.5);
            let y2 = args[5].parse::<f32>().unwrap_or(0.5);
            let dur_ms = args
                .get(6)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(500)
                .clamp(100, 3000);
            let (nx1, ny1, nx2, ny2) = (
                sim_normalize_coord(x1, w),
                sim_normalize_coord(y1, h),
                sim_normalize_coord(x2, w),
                sim_normalize_coord(y2, h),
            );
            sim_send_touch(0, 0, nx1, ny1);
            std::thread::sleep(std::time::Duration::from_millis(300));
            let steps = (dur_ms / 10).clamp(6, 150);
            let step_ms = (dur_ms / steps).max(1);
            for s in 1..=steps {
                std::thread::sleep(std::time::Duration::from_millis(step_ms));
                let t = s as f32 / steps as f32;
                sim_send_touch(0, 1, nx1 + (nx2 - nx1) * t, ny1 + (ny2 - ny1) * t);
            }
            sim_send_touch(0, 2, nx2, ny2);
            (
                true,
                format!("drag ({nx1:.3},{ny1:.3}) -> ({nx2:.3},{ny2:.3}) {dur_ms}ms\n"),
            )
        }
        "keyevent" | "key" if args.len() >= 3 => {
            let key = args[2].to_ascii_lowercase();
            match key.as_str() {
                "home" | "keycode_home" | "3" => {
                    sim_swipe(0.5, 0.99, 0.5, 0.65, 144, 0);
                    (true, "keyevent home\n".to_string())
                }
                "back" | "keycode_back" | "4" => {
                    sim_swipe(0.02, 0.50, 0.65, 0.50, 180, 0);
                    (true, "keyevent back\n".to_string())
                }
                "app_switch" | "recents" | "switcher" | "keycode_app_switch" | "187" => {
                    sim_swipe(0.5, 0.99, 0.5, 0.68, 220, 260);
                    (true, "keyevent app_switch\n".to_string())
                }
                "spotlight" | "search" | "keycode_search" | "84" => {
                    sim_swipe(0.5, 0.35, 0.5, 0.68, 180, 0);
                    (true, "keyevent spotlight\n".to_string())
                }
                "control_center" => {
                    sim_swipe(0.88, 0.02, 0.88, 0.40, 180, 0);
                    (true, "keyevent control_center\n".to_string())
                }
                "notification" | "notifications" => {
                    sim_swipe(0.25, 0.02, 0.25, 0.65, 200, 0);
                    (true, "keyevent notification\n".to_string())
                }
                "power" | "lock" | "side" | "keycode_power" | "26" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0x30, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    super::iokit_sim::inject_hid_button(0x0C, 0x30, false, sim_now_ns());
                    (true, "keyevent power\n".to_string())
                }
                "sidelong" | "powerlong" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0x30, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(1200));
                    super::iokit_sim::inject_hid_button(0x0C, 0x30, false, sim_now_ns());
                    (true, "keyevent sidelong\n".to_string())
                }
                "crown" | "menu" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crown\n".to_string())
                }
                "crown2" | "crown_double" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(90));
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crown2\n".to_string())
                }
                "crownlong" | "siri" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(1100));
                    super::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crownlong\n".to_string())
                }
                "volup" | "volume_up" | "keycode_volume_up" | "24" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0xE9, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    super::iokit_sim::inject_hid_button(0x0C, 0xE9, false, sim_now_ns());
                    (true, "keyevent volume_up\n".to_string())
                }
                "voldown" | "volume_down" | "keycode_volume_down" | "25" => {
                    super::iokit_sim::inject_hid_button(0x0C, 0xEA, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    super::iokit_sim::inject_hid_button(0x0C, 0xEA, false, sim_now_ns());
                    (true, "keyevent volume_down\n".to_string())
                }
                "mute" | "ringer" | "keycode_mute" | "164" => {
                    super::iokit_sim::inject_hid_button(0x0B, 0x2F, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    super::iokit_sim::inject_hid_button(0x0B, 0x2F, false, sim_now_ns());
                    (true, "keyevent mute\n".to_string())
                }
                _ => {
                    st.last_status = 1;
                    (
                        true,
                        format!(
                            "input keyevent: unknown key '{key}'\n\
                             supported: home, back, app_switch, power, volume_up, volume_down, mute, spotlight, control_center, notification\n"
                        ),
                    )
                }
            }
        }
        "text" => {
            st.last_status = 1;
            (
                true,
                "input text: hardware keyboard HID injection is not yet supported; use `input tap` on the on-screen keyboard\n"
                    .to_string(),
            )
        }
        _ => {
            st.last_status = 1;
            (
                true,
                "usage: input <hinge 0..180 | tap x y | doubletap x y | longpress x y [ms] | swipe x1 y1 x2 y2 [ms] | drag x1 y1 x2 y2 [ms] | keyevent <key>>\n"
                    .to_string(),
            )
        }
    }
}

#[cfg(unix)]
fn format_installed_apps_list() -> String {
    let root = super::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    let mut out = format!("{:<38} {}\n", "BUNDLE_ID", "NAME");
    for app in &apps {
        out.push_str(&format!("{:<38} {}\n", app.bundle_id, app.name));
    }
    out.push_str(&format!("Total: {} apps\n", apps.len()));
    out
}

#[cfg(unix)]
fn resolve_app_bundle(target: &str) -> Option<(String, String)> {
    let root = super::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    if let Some(app) = apps.iter().find(|a| {
        a.bundle_id.eq_ignore_ascii_case(target) || a.name.eq_ignore_ascii_case(target)
    }) {
        return Some((app.bundle_id.clone(), app.name.clone()));
    }
    // Allow launching a raw bundle identifier (e.g. `com.apple.mobiletimer`) directly.
    if target.contains('.') && !target.contains('/') && !target.contains(' ') {
        return Some((target.to_string(), target.to_string()));
    }
    None
}

#[cfg(unix)]
fn cmd_open_app(cmd: &str, args: &[String], st: &mut ShellState) -> (bool, String) {
    let list_only = args.iter().any(|a| a == "--list" || a == "-l");
    if list_only || (cmd == "uiopen" && args.len() < 2) {
        return (true, format_installed_apps_list());
    }
    let mut target: Option<&str> = None;
    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "-b" | "-a" | "--url" | "-u" => {
                if i + 1 < args.len() {
                    target = Some(args[i + 1].as_str());
                    i += 2;
                    continue;
                }
            }
            s if !s.starts_with('-') => {
                target = Some(s);
            }
            _ => {}
        }
        i += 1;
    }
    let Some(target) = target else {
        st.last_status = 1;
        return (
            true,
            format!("usage: {cmd} [--list | -b <bundle-id> | -a <app-name> | --url <url> | <bundle-id|name|url>]\n"),
        );
    };
    if target.contains("://") {
        return if sim_open_app_bundle(target) {
            (true, format!("opened url {target}\n"))
        } else {
            st.last_status = 1;
            (true, format!("{cmd}: failed to queue url {target}\n"))
        };
    }
    let Some((bundle_id, display_name)) = resolve_app_bundle(target) else {
        st.last_status = 1;
        return (true, format!("{cmd}: app not found: {target}\n"));
    };
    if sim_open_app_bundle(&bundle_id) {
        (true, format!("opened {bundle_id} ({display_name})\n"))
    } else {
        st.last_status = 1;
        (true, format!("{cmd}: failed to queue launch for {bundle_id}\n"))
    }
}

#[cfg(unix)]
fn cmd_simctl(args: &[String], st: &mut ShellState) -> (bool, String) {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    // Standard `simctl <subcmd> [booted] ...` ignores optional device selector `booted`.
    fn strip_booted(slice: &[String]) -> &[String] {
        if slice
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("booted"))
        {
            &slice[1..]
        } else {
            slice
        }
    }

    match sub {
        "list" => {
            if rest
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("devices"))
            {
                let os_ver = super::sysctl::current_os_version();
                let machine = super::sysctl::current_machine();
                (
                    true,
                    format!("== Devices ==\n-- iOS {os_ver} --\n    iPhone ({machine}) (Booted)\n"),
                )
            } else {
                (true, format_installed_apps_list())
            }
        }
        "listapps" => (true, format_installed_apps_list()),
        "openurl" => {
            let tail = strip_booted(rest);
            let Some(url) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl openurl [booted] <url>\n".to_string(),
                );
            };
            if !url.contains("://") {
                st.last_status = 1;
                return (true, format!("simctl openurl: invalid url: {url}\n"));
            }
            if sim_open_app_bundle(url) {
                (true, format!("opened url {url}\n"))
            } else {
                st.last_status = 1;
                (true, format!("simctl openurl: failed to queue {url}\n"))
            }
        }
        "get_app_container" => {
            let tail = strip_booted(rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl get_app_container [booted] <bundle-id> [app|data]\n".to_string(),
                );
            };
            let kind = tail.get(1).map(|s| s.as_str()).unwrap_or("app");
            let bundle_id = resolve_app_bundle(target)
                .map(|(bid, _)| bid)
                .unwrap_or_else(|| target.to_string());
            let found = if kind.eq_ignore_ascii_case("data") {
                find_app_data_container(&bundle_id)
            } else {
                find_app_bundle_container(&bundle_id)
            };
            match found {
                Some(path) => (true, format!("{path}\n")),
                None => {
                    st.last_status = 1;
                    (
                        true,
                        format!("simctl get_app_container: container not found for {bundle_id} ({kind})\n"),
                    )
                }
            }
        }
        "spawn" => {
            let tail = strip_booted(rest);
            let Some(path) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl spawn [booted] <executable-path>\n".to_string(),
                );
            };
            match super::vpm_proc::spawn_direct_guest(path, tail.iter().cloned().collect()) {
                Ok(pid) => (true, format!("spawned {path} pid={pid}\n")),
                Err(e) => {
                    st.last_status = 1;
                    (true, format!("simctl spawn: failed to spawn {path}: {e}\n"))
                }
            }
        }
        "launch" => {
            let tail = strip_booted(rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl launch [booted] <bundle-id|app-name>\n".to_string(),
                );
            };
            let Some((bundle_id, display_name)) = resolve_app_bundle(target) else {
                st.last_status = 1;
                return (true, format!("simctl launch: app not found: {target}\n"));
            };
            if sim_open_app_bundle(&bundle_id) {
                (true, format!("launched {bundle_id} ({display_name})\n"))
            } else {
                st.last_status = 1;
                (true, format!("simctl launch: failed to queue {bundle_id}\n"))
            }
        }
        "terminate" => {
            let tail = strip_booted(rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl terminate [booted] <bundle-id|app-name>\n".to_string(),
                );
            };
            let needle = resolve_app_bundle(target)
                .map(|(_, name)| name)
                .unwrap_or_else(|| target.to_string());
            let needle_lc = needle.to_ascii_lowercase();
            let target_lc = target.to_ascii_lowercase();
            let procs = super::vpm_proc::snapshot_processes();
            let mut killed = 0usize;
            let mut out = String::new();
            for p in &procs {
                if p.exited || p.pid <= 1 {
                    continue;
                }
                let exec_lc = p.executable.to_ascii_lowercase();
                let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                if exec_lc.contains(&target_lc) || exec_lc.contains(&needle_lc) {
                    match super::vpm_proc::kill_guest_process(p.pid, 15) {
                        Ok(()) => {
                            killed += 1;
                            out.push_str(&format!("terminated {} (pid {})\n", leaf, p.pid));
                        }
                        Err(e) => out.push_str(&format!("simctl terminate: {e}\n")),
                    }
                }
            }
            if killed == 0 {
                st.last_status = 1;
                out.push_str(&format!("simctl terminate: no running process for '{target}'\n"));
            }
            (true, out)
        }
        "status" => {
            let procs = super::vpm_proc::snapshot_processes();
            let live_procs = procs.iter().filter(|p| !p.exited).count();
            let mem = super::sysctl::host_memory_pressure_snapshot();
            let dm = super::iokit_sim::render_display_metrics();
            let ios_root = super::vpm_proc::ios_root();
            let os_ver = super::sysctl::current_os_version();
            let machine = super::sysctl::current_machine();
            (
                true,
                format!(
                    "device:         iPhone (iOS {os_ver} / {machine})\n\
                     display:        {}x{} px (render {}x{}, @{}x, {} ppi)\n\
                     ios_root:       {}\n\
                     live_procs:     {}\n\
                     host_vmas:      {} / 65530\n\
                     mem_avail_mb:   {} / {}\n\
                     memorystatus:   {}% (pressure={})\n\
                     tty_port:       127.0.0.1:{}\n",
                    dm.native_width,
                    dm.native_height,
                    dm.render_width,
                    dm.render_height,
                    dm.display_scale,
                    dm.effective_ppi,
                    ios_root,
                    live_procs,
                    mem.vma_count,
                    mem.mem_avail_kb / 1024,
                    mem.mem_total_kb / 1024,
                    mem.memorystatus_level,
                    mem.pressure_level,
                    IOS_TTY_SERVER_PORT
                ),
            )
        }
        "location" => {
            let tail = strip_booted(rest);
            if tail.first().map(|s| s.as_str()) == Some("set") && tail.len() >= 3 {
                let Ok(lat) = tail[1].parse::<f64>() else {
                    st.last_status = 1;
                    return (true, "simctl location: invalid latitude\n".to_string());
                };
                let Ok(lon) = tail[2].parse::<f64>() else {
                    st.last_status = 1;
                    return (true, "simctl location: invalid longitude\n".to_string());
                };
                sim_set_location(lat, lon);
                (true, format!("location set to {lat:.6}, {lon:.6}\n"))
            } else {
                st.last_status = 1;
                (true, "usage: simctl location [booted] set <lat> <lon>\n".to_string())
            }
        }
        _ => {
            st.last_status = 1;
            (
                true,
                "usage: simctl <list|listapps|launch|terminate|spawn|openurl|get_app_container|status|location> ...\n".to_string(),
            )
        }
    }
}

#[cfg(unix)]
fn find_app_bundle_container(bundle_id: &str) -> Option<String> {
    let root = super::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    let app = apps
        .into_iter()
        .find(|a| a.bundle_id.eq_ignore_ascii_case(bundle_id))?;
    let rel = app
        .app_path
        .strip_prefix(&root)
        .unwrap_or(&app.app_path);
    let guest = rel.strip_prefix("/private").unwrap_or(rel);
    Some(if guest.starts_with('/') {
        guest.to_string()
    } else {
        format!("/{guest}")
    })
}

#[cfg(unix)]
fn find_app_data_container(bundle_id: &str) -> Option<String> {
    let root = super::vpm_proc::ios_root();
    let host_dir = format!("{root}/private/var/mobile/Containers/Data/Application");
    let Ok(entries) = std::fs::read_dir(&host_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta = path.join(".com.apple.mobile_container_manager.metadata.plist");
        if let Ok(bytes) = std::fs::read(&meta) {
            if bytes
                .windows(bundle_id.len())
                .any(|w| w.eq_ignore_ascii_case(bundle_id.as_bytes()))
            {
                let uuid = path.file_name()?.to_string_lossy();
                return Some(format!("/var/mobile/Containers/Data/Application/{uuid}"));
            }
        }
    }
    None
}

#[cfg(unix)]
fn parse_duration_secs(spec: &str) -> Option<u64> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    let (num_part, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86400u64)
    } else {
        (s, 1u64)
    };
    num_part.trim().parse::<u64>().ok().map(|v| v.saturating_mul(mult))
}

#[cfg(unix)]
fn extract_predicate_value(rhs: &str) -> String {
    let t = rhs.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

#[cfg(unix)]
fn apply_log_predicate(
    pred: &str,
    process: &mut Option<String>,
    process_exact: &mut bool,
    subsystem: &mut Option<String>,
    contains: &mut Option<String>,
) {
    // Split simple NSPredicate clauses separated by `AND` / `&&`.
    let normalized = pred.replace("&&", " AND ").replace(" and ", " AND ");
    for clause in normalized.split(" AND ") {
        let c = clause.trim().trim_matches(|ch| ch == '(' || ch == ')');
        let lc = c.to_ascii_lowercase();
        let ops: &[(&str, bool)] = &[
            ("==", true),
            ("=", true),
            (" contains[c] ", false),
            (" contains[cd] ", false),
            (" contains ", false),
            (" beginswith[c] ", false),
            (" beginswith ", false),
            (" like ", false),
        ];
        for &(op, exact) in ops {
            if let Some(pos) = lc.find(op) {
                let lhs = lc[..pos].trim();
                let rhs = extract_predicate_value(&c[pos + op.len()..]);
                if rhs.is_empty() {
                    break;
                }
                match lhs {
                    "process" | "processimagepath" => {
                        *process = Some(rhs);
                        *process_exact = exact && lhs == "process";
                    }
                    "subsystem" => {
                        *subsystem = Some(rhs);
                    }
                    "eventmessage" | "composedmessage" | "message" => {
                        *contains = Some(rhs);
                    }
                    _ => {}
                }
                break;
            }
        }
    }
}

#[cfg(unix)]
fn cmd_log(args: &[String], st: &mut ShellState) -> (bool, String) {
    use crate::services::logd::{self, LogLevel, LogQuery};

    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("");
    match sub {
        "stats" => {
            let s = logd::stats();
            let native_msgs = crate::mach_hub::MachHub::global()
                .native_logd()
                .messages_received();
            (
                true,
                format!(
                    "logd ring buffer:  {} / {} entries (total={}, dropped={})\n\
                     levels:            fault={} error={} default={} info={} debug={}\n\
                     native_logd xpc:   {} messages\n",
                    s.retained,
                    s.capacity,
                    s.total_recorded,
                    s.dropped,
                    s.fault_count,
                    s.error_count,
                    s.default_count,
                    s.info_count,
                    s.debug_count,
                    native_msgs
                ),
            )
        }
        "erase" => {
            logd::clear();
            (true, "logd: cleared in-memory log buffer\n".to_string())
        }
        "show" | "stream" => {
            let is_stream = sub == "stream";
            let mut last_secs: Option<u64> = None;
            let mut limit: usize = 200;
            let mut process: Option<String> = None;
            let mut process_exact = false;
            let mut subsystem: Option<String> = None;
            let mut contains: Option<String> = None;
            let mut min_level: Option<LogLevel> = None;
            let mut style = "compact".to_string();
            let mut timeout_secs: f64 = 3.0;

            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--last" if i + 1 < args.len() => {
                        last_secs = parse_duration_secs(&args[i + 1]);
                        if last_secs.is_none() {
                            st.last_status = 1;
                            return (
                                true,
                                format!("log {sub}: invalid --last duration '{}'\n", args[i + 1]),
                            );
                        }
                        i += 2;
                    }
                    "--process" | "--proc" if i + 1 < args.len() => {
                        process = Some(args[i + 1].clone());
                        process_exact = false;
                        i += 2;
                    }
                    "--subsystem" if i + 1 < args.len() => {
                        subsystem = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--predicate" if i + 1 < args.len() => {
                        apply_log_predicate(
                            &args[i + 1],
                            &mut process,
                            &mut process_exact,
                            &mut subsystem,
                            &mut contains,
                        );
                        i += 2;
                    }
                    "--level" if i + 1 < args.len() => {
                        min_level = LogLevel::from_name(&args[i + 1]);
                        if min_level.is_none() {
                            st.last_status = 1;
                            return (
                                true,
                                format!("log {sub}: unknown level '{}'\n", args[i + 1]),
                            );
                        }
                        i += 2;
                    }
                    "--info" => {
                        min_level = Some(LogLevel::Info);
                        i += 1;
                    }
                    "--debug" => {
                        min_level = Some(LogLevel::Debug);
                        i += 1;
                    }
                    "--style" if i + 1 < args.len() => {
                        style = args[i + 1].to_ascii_lowercase();
                        i += 2;
                    }
                    "-n" | "--limit" if i + 1 < args.len() => {
                        limit = args[i + 1].parse::<usize>().unwrap_or(200).clamp(1, 4096);
                        i += 2;
                    }
                    "--timeout" if i + 1 < args.len() => {
                        timeout_secs = args[i + 1]
                            .parse::<f64>()
                            .unwrap_or(3.0)
                            .clamp(0.1, 60.0);
                        i += 2;
                    }
                    _ => {
                        i += 1;
                    }
                }
            }

            // Snapshot pid -> leaf process name once so `pidN` entries display real names.
            let pid_names: BTreeMap<u32, String> = super::vpm_proc::snapshot_processes()
                .into_iter()
                .map(|p| {
                    let leaf = p
                        .executable
                        .rsplit('/')
                        .next()
                        .unwrap_or(&p.executable)
                        .to_string();
                    (p.pid, leaf)
                })
                .collect();

            let format_entries = |entries: Vec<logd::LogEntry>| -> String {
                let mut out = String::new();
                for e in entries {
                    out.push_str(&logd::format_entry(&e, &style));
                    out.push('\n');
                }
                out
            };

            if !is_stream {
                let entries = logd::query(
                    &LogQuery {
                        last_secs,
                        since_seq: 0,
                        limit,
                        process: process.as_deref(),
                        process_exact,
                        subsystem: subsystem.as_deref(),
                        contains: contains.as_deref(),
                        min_level,
                    },
                    Some(&pid_names),
                );
                return (true, format_entries(entries));
            }

            // `log stream`: collect new entries arriving within `--timeout` (default 3s).
            let mut cursor_seq = logd::latest_seq();
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs_f64(timeout_secs);
            let mut collected = Vec::new();
            while std::time::Instant::now() < deadline && collected.len() < limit {
                let batch = logd::query(
                    &LogQuery {
                        last_secs: None,
                        since_seq: cursor_seq,
                        limit: limit.saturating_sub(collected.len()),
                        process: process.as_deref(),
                        process_exact,
                        subsystem: subsystem.as_deref(),
                        contains: contains.as_deref(),
                        min_level,
                    },
                    Some(&pid_names),
                );
                if let Some(last) = batch.last() {
                    cursor_seq = last.seq;
                }
                collected.extend(batch);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            (true, format_entries(collected))
        }
        _ => {
            st.last_status = 1;
            (
                true,
                "usage: log <show|stream|stats|erase> [--last 5m] [--process <name>] [--subsystem <name>] [--predicate '<expr>'] [--level <debug|info|default|error|fault>] [--style <compact|default|syslog>] [-n <count>] [--timeout <sec>]\n"
                    .to_string(),
            )
        }
    }
}

#[cfg(unix)]
fn cmd_wm(args: &[String], st: &mut ShellState) -> (bool, String) {
    let dm = super::iokit_sim::render_display_metrics();
    let scale = u32::from(dm.display_scale.max(1));
    match args.get(1).map(|s| s.as_str()).unwrap_or("") {
        "size" => (
            true,
            format!(
                "Physical size: {}x{}\nRender size: {}x{}\nLogical size: {}x{} (@{}x)\n",
                dm.native_width,
                dm.native_height,
                dm.render_width,
                dm.render_height,
                dm.render_width / scale,
                dm.render_height / scale,
                scale
            ),
        ),
        "density" => (
            true,
            format!(
                "Physical density: {} dpi (@{}x)\n",
                dm.effective_ppi, scale
            ),
        ),
        _ => {
            st.last_status = 1;
            (true, "usage: wm <size|density>\n".to_string())
        }
    }
}

#[cfg(unix)]
fn cmd_pgrep_pkill(is_kill: bool, args: &[String], st: &mut ShellState) -> (bool, String) {
    let cmd = if is_kill { "pkill" } else { "pgrep" };
    let mut sig = 15i32;
    let mut ignore_case = false;
    let mut full_match = false;
    let mut list_name = false;
    let mut pattern: Option<&str> = None;

    for a in &args[1..] {
        if let Some(rest) = a.strip_prefix('-') {
            if is_kill {
                if let Ok(n) = rest.parse::<i32>() {
                    sig = n;
                    continue;
                } else if rest.eq_ignore_ascii_case("KILL") {
                    sig = 9;
                    continue;
                } else if rest.eq_ignore_ascii_case("TERM") {
                    sig = 15;
                    continue;
                }
            }
            for ch in rest.chars() {
                match ch {
                    'i' => ignore_case = true,
                    'f' => full_match = true,
                    'l' => list_name = true,
                    _ => {}
                }
            }
        } else {
            pattern = Some(a.as_str());
        }
    }

    let Some(pat) = pattern else {
        st.last_status = 2;
        return if is_kill {
            (true, "usage: pkill [-9|-15] [-if] <pattern>\n".to_string())
        } else {
            (true, "usage: pgrep [-ifl] <pattern>\n".to_string())
        };
    };

    let pat_lc = pat.to_ascii_lowercase();
    let procs = super::vpm_proc::snapshot_processes();
    let mut out = String::new();
    let mut matched = 0usize;

    for p in &procs {
        if p.exited || (is_kill && p.pid <= 1) {
            continue;
        }
        let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
        let hay = if full_match { p.executable.as_str() } else { leaf };
        let hit = if ignore_case {
            hay.to_ascii_lowercase().contains(&pat_lc)
        } else {
            hay.contains(pat)
        };
        if !hit {
            continue;
        }
        if is_kill {
            match super::vpm_proc::kill_guest_process(p.pid, sig) {
                Ok(()) => {
                    matched += 1;
                    out.push_str(&format!("killed {} (pid {})\n", leaf, p.pid));
                }
                Err(e) => out.push_str(&format!("{cmd}: {e}\n")),
            }
        } else {
            matched += 1;
            if list_name {
                out.push_str(&format!("{} {}\n", p.pid, if full_match { &p.executable } else { leaf }));
            } else {
                out.push_str(&format!("{}\n", p.pid));
            }
        }
    }

    if matched == 0 {
        st.last_status = 1;
    }
    (true, out)
}

#[cfg(unix)]
fn cmd_sleep(args: &[String], st: &mut ShellState) -> (bool, String) {
    let Some(raw) = args.get(1) else {
        st.last_status = 1;
        return (true, "usage: sleep <seconds>\n".to_string());
    };
    let Ok(secs) = raw.parse::<f64>() else {
        st.last_status = 1;
        return (true, format!("sleep: invalid time interval '{raw}'\n"));
    };
    if !secs.is_finite() || secs < 0.0 {
        st.last_status = 1;
        return (true, format!("sleep: invalid time interval '{raw}'\n"));
    }
    let clamped = secs.min(300.0);
    std::thread::sleep(std::time::Duration::from_secs_f64(clamped));
    (true, String::new())
}

#[cfg(unix)]
fn cmd_free(args: &[String]) -> (bool, String) {
    let human = args.iter().any(|a| a == "-h");
    let mem = super::sysctl::host_memory_pressure_snapshot();
    let total_mb = mem.mem_total_kb / 1024;
    let avail_mb = mem.mem_avail_kb / 1024;
    let used_mb = total_mb.saturating_sub(avail_mb);
    if human {
        (
            true,
            format!(
                "              total        used        avail  vmas       pressure\n\
                 Mem:        {:>5.1}Gi     {:>5.1}Gi     {:>5.1}Gi  {}/65530  {}% (lvl {})\n",
                total_mb as f64 / 1024.0,
                used_mb as f64 / 1024.0,
                avail_mb as f64 / 1024.0,
                mem.vma_count,
                mem.memorystatus_level,
                mem.pressure_level
            ),
        )
    } else {
        (
            true,
            format!(
                "              total        used        avail  vmas       pressure\n\
                 Mem(MiB):   {:>7}     {:>7}     {:>7}  {}/65530  {}% (lvl {})\n",
                total_mb, used_mb, avail_mb, mem.vma_count, mem.memorystatus_level, mem.pressure_level
            ),
        )
    }
}

#[cfg(unix)]
fn cmd_vm_stat() -> (bool, String) {
    let mem = super::sysctl::host_memory_pressure_snapshot();
    let page_kb = 16u64;
    let total_pages = mem.mem_total_kb / page_kb;
    let avail_pages = mem.mem_avail_kb / page_kb;
    let used_pages = total_pages.saturating_sub(avail_pages);
    (
        true,
        format!(
            "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
             Pages free:                             {:>12}.\n\
             Pages active:                           {:>12}.\n\
             Pages total:                            {:>12}.\n\
             Host VMA mappings:                      {:>12} / 65530.\n\
             Memorystatus level:                     {:>11}% (pressure={}).\n",
            avail_pages,
            used_pages,
            total_pages,
            mem.vma_count,
            mem.memorystatus_level,
            mem.pressure_level
        ),
    )
}

#[cfg(unix)]
/// `peek <hexaddr | cache+hexoff> [len]` dumps live host-process memory
/// so shared-cache pages served by libhm_ioscache.so or cache-data.pack can be
/// compared with the on-disk cache. Reads go through `/proc/self/mem` and never
/// fault unmapped pages.
fn cmd_peek(args: &[String], st: &mut ShellState) -> (bool, String) {
    use std::os::unix::fs::FileExt;
    let rest: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with('-')).collect();
    let Some(spec) = rest.first() else {
        st.last_status = 1;
        return (true, "usage: peek <0xaddr|cache+0xoff> [len]\n".to_string());
    };
    let parse = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    let base = crate::darwin::SHARED_CACHE_BASE.load(Ordering::Relaxed);
    let addr = if let Some(off) = spec.strip_prefix("cache+") {
        match parse(off) {
            Some(o) if base != 0 => base.wrapping_add(o),
            _ => {
                st.last_status = 1;
                return (true, format!("peek: bad offset or cache base unknown (base=0x{base:x})\n"));
            }
        }
    } else {
        match parse(spec) {
            Some(a) => a,
            None => {
                st.last_status = 1;
                return (true, format!("peek: bad address {spec}\n"));
            }
        }
    };
    let len = rest.get(1).and_then(|s| parse(s)).unwrap_or(0x40).clamp(1, 0x1000) as usize;
    let mut out = format!(
        "cacheBase=0x{base:x} addr=0x{addr:x} cacheOff=0x{:x}\n",
        addr.wrapping_sub(base)
    );
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            let Some((range, _)) = line.split_once(' ') else { continue };
            let Some((lo, hi)) = range.split_once('-') else { continue };
            let (Some(lo), Some(hi)) = (parse(lo), parse(hi)) else { continue };
            if (lo..hi).contains(&addr) {
                out.push_str(&format!("vma: {line}\n"));
            }
        }
    }
    let mut buf = vec![0u8; len];
    match std::fs::File::open("/proc/self/mem").and_then(|f| f.read_at(&mut buf, addr)) {
        Ok(n) => buf.truncate(n),
        Err(e) => {
            st.last_status = 1;
            out.push_str(&format!("peek: read failed: {e}\n"));
            return (true, out);
        }
    }
    for (row, chunk) in buf.chunks(16).enumerate() {
        out.push_str(&format!("{:016x}  ", addr + (row * 16) as u64));
        for b in chunk {
            out.push_str(&format!("{b:02x} "));
        }
        out.push('\n');
    }
    (true, out)
}

#[cfg(unix)]
fn probe_shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=+*?[]@".contains(c))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn probe_exec_native(pid: u32, cmdline: &str) -> (i32, String) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    unsafe {
        extern "C" {
            fn hm_probe_exec(
                pid: u32,
                cmdline: *const std::os::raw::c_char,
                out: *mut std::os::raw::c_char,
                out_cap: usize,
            ) -> i32;
        }
        let c_cmd = std::ffi::CString::new(cmdline).unwrap_or_default();
        let mut buf = vec![0u8; 65536];
        let rc = hm_probe_exec(
            pid,
            c_cmd.as_ptr(),
            buf.as_mut_ptr() as *mut std::os::raw::c_char,
            buf.len(),
        );
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let text = String::from_utf8_lossy(&buf[..nul]).into_owned();
        (rc, text)
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        let _ = (pid, cmdline);
        (1, "probe: native agent unavailable on this target\n".to_string())
    }
}

#[cfg(unix)]
fn probe_resolve_target(spec: &str) -> Result<u32, String> {
    if let Ok(pid) = spec.parse::<u32>() {
        return Ok(pid);
    }
    let needle = spec.to_ascii_lowercase();
    let procs = super::vpm_proc::snapshot_processes();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    for p in &procs {
        let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
        if base.eq_ignore_ascii_case(&needle) {
            exact.push((p.pid, base.to_string(), p.executable.clone()));
        } else if base.to_ascii_lowercase().contains(&needle)
            || p.executable.to_ascii_lowercase().contains(&needle)
        {
            fuzzy.push((p.pid, base.to_string(), p.executable.clone()));
        }
    }
    if exact.len() == 1 {
        return Ok(exact[0].0);
    }
    if exact.is_empty() && fuzzy.len() == 1 {
        return Ok(fuzzy[0].0);
    }
    let mut matches = if !exact.is_empty() { exact } else { fuzzy };
    if matches.is_empty() {
        let mut msg = format!("probe: no live process matches '{spec}'.");
        if !procs.is_empty() {
            let sample: Vec<String> = procs
                .iter()
                .take(8)
                .map(|p| format!("{}({})", p.executable.rsplit('/').next().unwrap_or(&p.executable), p.pid))
                .collect();
            msg.push_str(&format!(" live: {}", sample.join(", ")));
        }
        msg.push('\n');
        return Err(msg);
    }
    matches.truncate(8);
    let list: Vec<String> = matches.iter().map(|(pid, base, _)| format!("{pid} {base}")).collect();
    Err(format!("probe: ambiguous target '{spec}': {}\n", list.join(", ")))
}

#[cfg(unix)]
fn cmd_probe(args: &[String], st: &mut ShellState) -> (bool, String) {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    let json = args.iter().any(|a| a == "--json");
    if sub == "help" || sub == "-h" || sub == "--help" {
        let (rc, out) = probe_exec_native(0, "help");
        st.last_status = rc;
        return (true, out);
    }
    if sub == "ps" {
        let filter = args
            .iter()
            .skip(2)
            .find(|a| !a.starts_with('-'))
            .map(|s| s.to_ascii_lowercase());
        let mut procs = super::vpm_proc::snapshot_processes();
        procs.sort_by_key(|p| p.pid);
        if let Some(ref f) = filter {
            procs.retain(|p| {
                p.executable.to_ascii_lowercase().contains(f)
                    || p.pid.to_string().contains(f)
            });
        }
        if json {
            let items: Vec<String> = procs
                .iter()
                .map(|p| {
                    let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                    let esc_name = base.replace('\\', "\\\\").replace('"', "\\\"");
                    let esc_exe = p.executable.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("{{\"pid\":{},\"ppid\":{},\"name\":\"{esc_name}\",\"exe\":\"{esc_exe}\"}}", p.pid, p.ppid)
                })
                .collect();
            return (true, format!("{{\"processes\":[{}]}}\n", items.join(",")));
        }
        let mut out = String::new();
        for p in &procs {
            let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
            out.push_str(&format!("{:>5} {:>5} {} ({})\n", p.pid, p.ppid, base, p.executable));
        }
        if out.is_empty() {
            out.push_str("(no matching processes)\n");
        }
        return (true, out);
    }
    if sub == "rm" || sub == "clear" {
        let cmdline = args[1..]
            .iter()
            .map(|a| probe_shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let (rc, out) = probe_exec_native(0, &cmdline);
        st.last_status = rc;
        return (true, out);
    }
    if sub == "list" {
        let target_arg = args.iter().skip(2).find(|a| !a.starts_with('-'));
        let pid = match target_arg {
            Some(spec) => match probe_resolve_target(spec) {
                Ok(p) => p,
                Err(e) => {
                    st.last_status = 1;
                    return (true, e);
                }
            },
            None => 0,
        };
        let cmdline = if json { "list --json" } else { "list" };
        let (rc, out) = probe_exec_native(pid, cmdline);
        st.last_status = rc;
        return (true, out);
    }
    if sub == "log" {
        let follow = args.iter().any(|a| a == "--follow" || a == "-f");
        let base_cmd = args[1..]
            .iter()
            .filter(|a| a.as_str() != "--follow" && a.as_str() != "-f")
            .map(|a| probe_shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let (rc, out) = probe_exec_native(0, &base_cmd);
        st.last_status = rc;
        if !follow {
            return (true, out);
        }
        // Snapshot up to 2s of follow updates so non-interactive shells return cleanly.
        #[cfg_attr(not(any(target_env = "ohos", target_os = "android")), allow(unused_mut))]
        let mut combined = out;
        #[cfg(any(target_env = "ohos", target_os = "android"))]
        unsafe {
            extern "C" {
                fn hm_probe_log_seq() -> u64;
            }
            let mut last_seq = hm_probe_log_seq();
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let cur = hm_probe_log_seq();
                if cur > last_seq {
                    let (_, chunk) = probe_exec_native(0, &format!("{base_cmd} --since {last_seq}"));
                    combined.push_str(&chunk);
                    last_seq = cur;
                }
            }
        }
        return (true, combined);
    }

    // Target-scoped commands: classes, methods, ivars, sym, dump, po, trace, stub.
    let Some(target_spec) = args.get(2) else {
        st.last_status = 1;
        return (true, format!("usage: probe {sub} <target> ...\n(run `probe help` for examples)\n"));
    };
    let pid = match probe_resolve_target(target_spec) {
        Ok(p) => p,
        Err(e) => {
            st.last_status = 1;
            return (true, e);
        }
    };

    // Expand `cache+0xoff` for sym/dump/watch/unwatch using the live shared cache base.
    let mut forwarded: Vec<String> = args[1..].to_vec();
    if matches!(sub, "sym" | "dump" | "watch" | "unwatch") && forwarded.len() >= 3 {
        if let Some(off_str) = forwarded[2].strip_prefix("cache+") {
            let base = crate::darwin::SHARED_CACHE_BASE.load(Ordering::Relaxed);
            if let Ok(off) = u64::from_str_radix(off_str.trim_start_matches("0x"), 16) {
                if base != 0 {
                    forwarded[2] = format!("0x{:x}", base.wrapping_add(off));
                }
            }
        }
    }

    let cmdline = forwarded
        .iter()
        .map(|a| probe_shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (rc, out) = probe_exec_native(pid, &cmdline);
    st.last_status = rc;
    (true, out)
}

#[cfg(unix)]
fn cmd_flight(args: &[String], st: &mut ShellState) -> (bool, String) {
    let mut pid: Option<u32> = None;
    let mut max_entries: usize = 64;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-n" {
            i += 1;
            let Some(val) = args.get(i).and_then(|s| s.parse::<usize>().ok()) else {
                st.last_status = 1;
                return (true, "usage: flight <pid> [-n 64]\n".to_string());
            };
            max_entries = val;
        } else if let Some(rest) = a.strip_prefix("-n") {
            let Ok(val) = rest.parse::<usize>() else {
                st.last_status = 1;
                return (true, "usage: flight <pid> [-n 64]\n".to_string());
            };
            max_entries = val;
        } else if pid.is_none() {
            match probe_resolve_target(a) {
                Ok(p) => pid = Some(p),
                Err(_) => match a.parse::<u32>() {
                    Ok(p) => pid = Some(p),
                    Err(_) => {
                        st.last_status = 1;
                        return (true, format!("flight: invalid pid '{a}'\n"));
                    }
                },
            }
        }
        i += 1;
    }
    let Some(target_pid) = pid else {
        st.last_status = 1;
        return (true, "usage: flight <pid> [-n 64]\n".to_string());
    };
    (true, super::flight::format_pid(target_pid, max_entries))
}

#[cfg(unix)]
fn cmd_trace(args: &[String], st: &mut ShellState) -> (bool, String) {
    match super::trace_ctl::handle_command(&args[1..]) {
        Ok(out) => (true, out),
        Err(err) => {
            st.last_status = 1;
            (true, err)
        }
    }
}

fn cmd_vmmap(cmd: &str, st: &mut ShellState) -> (bool, String) {
    match std::fs::read_to_string("/proc/self/maps") {
        Ok(maps) => {
            let mut total = 0usize;
            let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
            for line in maps.lines() {
                total += 1;
                let label = line
                    .split_whitespace()
                    .nth(5)
                    .map(|p| {
                        if p.starts_with('/') {
                            p.rsplit('/').next().unwrap_or(p).to_string()
                        } else {
                            p.to_string()
                        }
                    })
                    .unwrap_or_else(|| "[anon]".to_string());
                *by_kind.entry(label).or_insert(0) += 1;
            }
            let mut top: Vec<(String, usize)> = by_kind.into_iter().collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            let mut out = format!("Total VMAs: {total} (Linux limit ~65530)\n");
            for (name, cnt) in top.iter().take(15) {
                out.push_str(&format!("  {:>6}  {}\n", cnt, name));
            }
            (true, out)
        }
        Err(e) => {
            st.last_status = 1;
            (true, format!("{cmd}: cannot read /proc/self/maps: {e}\n"))
        }
    }
}

#[cfg(unix)]
fn cmd_top(st: &ShellState) -> (bool, String) {
    let procs = super::vpm_proc::snapshot_processes();
    let live: Vec<_> = procs.iter().filter(|p| !p.exited).collect();
    let exited = procs.len().saturating_sub(live.len());
    let mem = super::sysctl::host_memory_pressure_snapshot();
    let dm = super::iokit_sim::render_display_metrics();
    let mut out = format!(
        "Processes: {} total, {} running, {} exited\n\
         Mem: {}M avail / {}M total | VMAs: {}/65530 | Display: {}x{} @{}x\n\n\
         {:>5} {:>5} {:>4} {:<6} {}\n",
        procs.len(),
        live.len(),
        exited,
        mem.mem_avail_kb / 1024,
        mem.mem_total_kb / 1024,
        mem.vma_count,
        dm.native_width,
        dm.native_height,
        dm.display_scale,
        "PID",
        "PPID",
        "UID",
        "STAT",
        "CMD"
    );
    for p in live {
        let stat = if p.suspend_count > 0 { "T" } else { "R" };
        out.push_str(&format!(
            "{:>5} {:>5} {:>4} {:<6} {}\n",
            p.pid, p.ppid, p.cred.euid, stat, p.executable
        ));
    }
    out.push_str(&format!(
        "{:>5} {:>5} {:>4} {:<6} -zsh ({})\n",
        st.pid, 1, 501, "S+", st.tty_short
    ));
    (true, out)
}

#[cfg(unix)]
fn read_cmd_input(file_arg: Option<&str>, stdin_buf: &str, st: &mut ShellState, cmd: &str) -> Result<String, String> {
    if let Some(f) = file_arg {
        let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
        match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
            Some(b) => Ok(String::from_utf8_lossy(&b).into_owned()),
            None => {
                st.last_status = 1;
                Err(format!("{cmd}: {f}: No such file or directory\n"))
            }
        }
    } else {
        Ok(stdin_buf.to_string())
    }
}

#[cfg(unix)]
fn cmd_sort(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let mut reverse = false;
    let mut numeric = false;
    let mut unique = false;
    let mut file_arg = None;
    for a in &args[1..] {
        if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
            for ch in a[1..].chars() {
                match ch {
                    'r' => reverse = true,
                    'n' => numeric = true,
                    'u' => unique = true,
                    _ => {}
                }
            }
        } else {
            file_arg = Some(a.as_str());
        }
    }
    let content = match read_cmd_input(file_arg, stdin_buf, st, "sort") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut lines: Vec<&str> = content.lines().collect();
    if numeric {
        lines.sort_by(|a, b| {
            let fa = a.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            let fb = b.trim().split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0);
            fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal).then_with(|| a.cmp(b))
        });
    } else {
        lines.sort_unstable();
    }
    if reverse {
        lines.reverse();
    }
    if unique {
        lines.dedup();
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    (true, out)
}

#[cfg(unix)]
fn cmd_uniq(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let count = args.iter().any(|a| a == "-c");
    let file_arg = args.iter().skip(1).find(|a| !a.starts_with('-')).map(|s| s.as_str());
    let content = match read_cmd_input(file_arg, stdin_buf, st, "uniq") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut out = String::new();
    let mut prev: Option<&str> = None;
    let mut run = 0usize;
    let flush = |out: &mut String, prev: Option<&str>, run: usize, count: bool| {
        if let Some(line) = prev {
            if count {
                out.push_str(&format!("{run:7} {line}\n"));
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
    };
    for line in content.lines() {
        if prev == Some(line) {
            run += 1;
        } else {
            flush(&mut out, prev, run, count);
            prev = Some(line);
            run = 1;
        }
    }
    flush(&mut out, prev, run, count);
    (true, out)
}

#[cfg(unix)]
fn cmd_cut(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let mut delim = '\t';
    let mut field_idx: Option<usize> = None;
    let mut file_arg: Option<&str> = None;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-d" && i + 1 < args.len() {
            if let Some(ch) = args[i + 1].chars().next() {
                delim = ch;
            }
            i += 2;
        } else if let Some(rest) = a.strip_prefix("-d") {
            if let Some(ch) = rest.chars().next() {
                delim = ch;
            }
            i += 1;
        } else if a == "-f" && i + 1 < args.len() {
            field_idx = args[i + 1].parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            i += 2;
        } else if let Some(rest) = a.strip_prefix("-f") {
            field_idx = rest.parse::<usize>().ok().and_then(|n| n.checked_sub(1));
            i += 1;
        } else if !a.starts_with('-') {
            file_arg = Some(a);
            i += 1;
        } else {
            i += 1;
        }
    }
    let Some(idx) = field_idx else {
        st.last_status = 1;
        return (true, "usage: cut [-d delim] -f <field> [file]\n".to_string());
    };
    let content = match read_cmd_input(file_arg, stdin_buf, st, "cut") {
        Ok(c) => c,
        Err(e) => return (true, e),
    };
    let mut out = String::new();
    for line in content.lines() {
        if let Some(field) = line.split(delim).nth(idx) {
            out.push_str(field);
        }
        out.push('\n');
    }
    (true, out)
}

#[cfg(unix)]
fn expand_tr_set(spec: &str) -> Vec<char> {
    let chars: Vec<char> = spec.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i] <= chars[i + 2] {
            for c in chars[i]..=chars[i + 2] {
                out.push(c);
            }
            i += 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

#[cfg(unix)]
fn cmd_tr(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let delete = args.iter().any(|a| a == "-d");
    let pos: Vec<&str> = args[1..]
        .iter()
        .filter(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .collect();
    if delete {
        let Some(&set1) = pos.first() else {
            st.last_status = 1;
            return (true, "usage: tr [-d] set1 [set2]\n".to_string());
        };
        let del = expand_tr_set(set1);
        let filtered: String = stdin_buf.chars().filter(|c| !del.contains(c)).collect();
        return (true, filtered);
    }
    if pos.len() < 2 {
        st.last_status = 1;
        return (true, "usage: tr [-d] set1 [set2]\n".to_string());
    }
    let from = expand_tr_set(pos[0]);
    let to = expand_tr_set(pos[1]);
    if to.is_empty() {
        return (true, stdin_buf.to_string());
    }
    let mapped: String = stdin_buf
        .chars()
        .map(|c| {
            if let Some(idx) = from.iter().position(|&fc| fc == c) {
                to[idx.min(to.len() - 1)]
            } else {
                c
            }
        })
        .collect();
    (true, mapped)
}

/// Loopback TCP port exposing the iOS Darwin TTY & remote command shell inside
/// `fun.oboard.harmonios`. Forward with `hdc fport tcp:<local> tcp:48492` or
/// connect via `harmonios shell`.
pub const IOS_TTY_SERVER_PORT: u16 = 48492;

#[cfg(unix)]
pub(crate) fn start_ios_tty_server() -> bool {
    use std::net::TcpListener;
    use std::sync::OnceLock;
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        let addr = format!("127.0.0.1:{IOS_TTY_SERVER_PORT}");
        let Ok(listener) = TcpListener::bind(&addr) else {
            return false;
        };
        let spawned = std::thread::Builder::new()
            .name("hm-ios-tty-server".into())
            .spawn(move || {
                static NEXT_TTY_SESSION: std::sync::atomic::AtomicU32 =
                    std::sync::atomic::AtomicU32::new(100);
                for incoming in listener.incoming() {
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    let sid = NEXT_TTY_SESSION.fetch_add(1, Ordering::Relaxed);
                    let _ = std::thread::Builder::new()
                        .name(format!("hm-ios-tty-{sid}"))
                        .spawn(move || handle_tcp_tty_client(stream, sid));
                }
            })
            .is_ok();
        spawned
    })
}

#[cfg(unix)]
fn handle_tcp_tty_client(mut stream: std::net::TcpStream, sid: u32) {
    use std::io::{Read, Write};
    use std::os::unix::io::AsRawFd;

    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));

    // Read optional 1-line handshake: `EXEC <cmd>\n` or `TTY <cols> <rows>\n`.
    let mut header = Vec::with_capacity(128);
    let mut byte = [0u8; 1];
    let mut got_newline = false;
    while header.len() < 4096 {
        match stream.read(&mut byte) {
            Ok(0) => return,
            Ok(_) => {
                if byte[0] == b'\n' {
                    got_newline = true;
                    break;
                }
                if byte[0] != b'\r' {
                    header.push(byte[0]);
                }
            }
            Err(_) => break,
        }
    }
    let _ = stream.set_read_timeout(None);

    let line = if got_newline {
        String::from_utf8_lossy(&header).into_owned()
    } else {
        String::new()
    };

    if let Some(cmd) = line.strip_prefix("EXEC ") {
        let fs = DarwinFs::detect();
        let home = "/var/mobile".to_string();
        let mut env = BTreeMap::new();
        env.insert("USER".into(), "mobile".into());
        env.insert("LOGNAME".into(), "mobile".into());
        env.insert("HOME".into(), home.clone());
        env.insert("PWD".into(), home.clone());
        env.insert("SHELL".into(), "/bin/zsh".into());
        env.insert("TERM".into(), "xterm-256color".into());
        env.insert(
            "PATH".into(),
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(),
        );
        let mut st = ShellState {
            fs,
            cwd: home.clone(),
            home,
            tty_short: format!("ttys{:03}", sid % 1000),
            pid: 9000 + (sid % 1000),
            winsize: Arc::new(Mutex::new([24, 80, 0, 0])),
            termios: Arc::new(Mutex::new(default_darwin_termios())),
            env,
            history: Vec::new(),
            last_status: 0,
        };
        eval_command_line(cmd, &mut st, |out| {
            let _ = stream.write_all(out.as_bytes());
        });
        let _ = stream.flush();
        let _ = stream.shutdown(std::net::Shutdown::Write);
        return;
    }

    let mut cols: u16 = 80;
    let mut rows: u16 = 24;
    if let Some(rest) = line.strip_prefix("TTY ") {
        let mut parts = rest.split_whitespace();
        if let Some(c) = parts.next().and_then(|s| s.parse::<u16>().ok()) {
            cols = c.clamp(20, 500);
        }
        if let Some(r) = parts.next().and_then(|s| s.parse::<u16>().ok()) {
            rows = r.clamp(5, 200);
        }
    }

    let raw_fd = stream.as_raw_fd();
    let tty_short = format!("ttys{:03}", sid % 1000);
    let winsize = Arc::new(Mutex::new([rows, cols, 0, 0]));
    let termios = Arc::new(Mutex::new(default_darwin_termios()));
    let kill = AtomicBool::new(false);
    run_ios_shell(raw_fd, 9000 + (sid % 1000), &tty_short, winsize, termios, &kill);
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::ffi::c_void;

    unsafe extern "C" fn test_copy_in(
        _ctx: *const c_void,
        src: u64,
        dst: *mut u8,
        len: usize,
    ) -> u32 {
        std::ptr::copy_nonoverlapping(src as *const u8, dst, len);
        0
    }

    unsafe extern "C" fn test_copy_out(
        _ctx: *const c_void,
        dst: u64,
        src: *const u8,
        len: usize,
    ) -> u32 {
        std::ptr::copy_nonoverlapping(src, dst as *mut u8, len);
        0
    }

    #[test]
    fn virtual_pty_open_ioctl_and_ios_shell_roundtrip() {
        let mut process = Process::new(1000, 1, 1);
        process.copy_in = Some(test_copy_in);
        process.copy_out = Some(test_copy_out);

        let master = open_ptmx(&process).expect("open_ptmx");
        let mut name_buf = [0u8; 128];
        let mut frame = TrapFrame {
            number: 54,
            arguments: [
                u64::from(master),
                u64::from(TIOCPTYGNAME),
                name_buf.as_mut_ptr() as u64,
                0,
                0,
                0,
                0,
                0,
            ],
            result: [0; 2],
            nzcv: 0,
        };
        assert!(ioctl(&process, &mut frame));
        assert_eq!(frame.nzcv, 0);
        let name_end = name_buf.iter().position(|&b| b == 0).unwrap();
        assert_eq!(&name_buf[..name_end], b"/dev/ttys000");

        let slave = open_slave(&process, &name_buf[..name_end]).expect("open_slave");
        assert_ne!(master, slave);

        // Set & get window size
        let ws_in: [u16; 4] = [40, 100, 0, 0];
        let mut frame_sw = TrapFrame {
            number: 54,
            arguments: [
                u64::from(master),
                u64::from(TIOCSWINSZ),
                ws_in.as_ptr() as u64,
                0,
                0,
                0,
                0,
                0,
            ],
            result: [0; 2],
            nzcv: 0,
        };
        assert!(ioctl(&process, &mut frame_sw));
        let mut ws_out = [0u16; 4];
        let mut frame_gw = TrapFrame {
            number: 54,
            arguments: [
                u64::from(slave),
                u64::from(TIOCGWINSZ),
                ws_out.as_mut_ptr() as u64,
                0,
                0,
                0,
                0,
                0,
            ],
            result: [0; 2],
            nzcv: 0,
        };
        assert!(ioctl(&process, &mut frame_gw));
        assert_eq!(ws_out, ws_in);

        // Spawn iOS shell
        let mut child_pid = 0i32;
        let mut frame_sp = TrapFrame {
            number: 244,
            arguments: [&mut child_pid as *mut i32 as u64, 0, 0, 0, 0, 0, 0, 0],
            result: [0; 2],
            nzcv: 0,
        };
        assert!(posix_spawn(&process, &mut frame_sp));
        assert_eq!(frame_sp.nzcv, 0);
        assert!(child_pid >= 2000);

        let master_host = process.files.host(master).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(80));
        let _ = write_all_fd(
            master_host,
            b"sw_vers -productName\rstty size\recho ios_ok | grep ios_ok\rexit\r",
        );
        std::thread::sleep(std::time::Duration::from_millis(160));
        let mut collected = vec![0u8; 8192];
        let n = unsafe { read(master_host, collected.as_mut_ptr(), collected.len()) };
        assert!(n > 0);
        let text = String::from_utf8_lossy(&collected[..n as usize]);
        assert!(text.contains("Last login:"), "iOS login banner missing: {text}");
        assert!(text.contains("mobile% "), "iOS zsh prompt missing: {text}");
        assert!(text.contains("iPhone OS"), "sw_vers output missing: {text}");
        assert!(text.contains("40 100"), "stty size mismatch: {text}");
        assert!(text.contains("ios_ok"), "pipe output missing: {text}");

        // wait4 should reap the exited child
        let mut status = -1i32;
        let mut frame_w = TrapFrame {
            number: 7,
            arguments: [
                child_pid as u64,
                &mut status as *mut i32 as u64,
                u64::from(WNOHANG),
                0,
                0,
                0,
                0,
                0,
            ],
            result: [0; 2],
            nzcv: 0,
        };
        assert!(wait4(&process, &mut frame_w));
        assert_eq!(frame_w.result[0], child_pid as u64);
        assert_eq!(status, 0);

        on_close(&process, master);
    }

    fn make_test_shell() -> ShellState {
        let mut env = BTreeMap::new();
        env.insert("HOME".into(), "/var/mobile".into());
        env.insert("PWD".into(), "/var/mobile".into());
        ShellState {
            fs: DarwinFs::detect(),
            cwd: "/var/mobile".into(),
            home: "/var/mobile".into(),
            tty_short: "ttys000".into(),
            pid: 9001,
            winsize: Arc::new(Mutex::new([24, 80, 0, 0])),
            termios: Arc::new(Mutex::new(default_darwin_termios())),
            env,
            history: Vec::new(),
            last_status: 0,
        }
    }

    fn eval_to_string(st: &mut ShellState, line: &str) -> String {
        let mut out = String::new();
        eval_command_line(line, st, |s| out.push_str(s));
        out
    }

    #[test]
    fn universal_automation_commands_and_shell_operators() {
        let mut st = make_test_shell();

        // Standard mobile input commands (adb shell input compatible)
        let tap = eval_to_string(&mut st, "input tap 0.5 0.5");
        assert_eq!(st.last_status, 0);
        assert!(tap.contains("tap (0.500, 0.500)"), "unexpected tap output: {tap}");

        let swipe = eval_to_string(&mut st, "input swipe 0.5 0.8 0.5 0.2 50");
        assert_eq!(st.last_status, 0);
        assert!(swipe.contains("swipe (0.500,0.800) -> (0.500,0.200)"), "{swipe}");

        let home = eval_to_string(&mut st, "input keyevent KEYCODE_HOME");
        assert_eq!(st.last_status, 0);
        assert!(home.contains("keyevent home"), "{home}");

        let text_err = eval_to_string(&mut st, "input text hello");
        assert_eq!(st.last_status, 1);
        assert!(text_err.contains("not yet supported"), "{text_err}");

        // Standard app launch commands (`open`, `simctl`, `xcrun simctl`, `uiopen`)
        let opened = eval_to_string(&mut st, "open -b com.apple.mobiletimer");
        assert_eq!(st.last_status, 0);
        assert!(opened.contains("opened com.apple.mobiletimer"), "{opened}");

        let launched = eval_to_string(&mut st, "xcrun simctl launch booted com.apple.Preferences");
        assert_eq!(st.last_status, 0);
        assert!(launched.contains("launched com.apple.Preferences"), "{launched}");

        let status = eval_to_string(&mut st, "simctl status");
        assert_eq!(st.last_status, 0);
        assert!(status.contains("display:") && status.contains("tty_port:"), "{status}");

        let wm = eval_to_string(&mut st, "wm size");
        assert_eq!(st.last_status, 0);
        assert!(wm.contains("Physical size:") && wm.contains("Logical size:"), "{wm}");

        // Standard memory/timing/process commands
        let free_out = eval_to_string(&mut st, "free -m");
        assert_eq!(st.last_status, 0);
        assert!(free_out.contains("Mem(MiB):"), "{free_out}");

        let vm_out = eval_to_string(&mut st, "vm_stat");
        assert_eq!(st.last_status, 0);
        assert!(vm_out.contains("Mach Virtual Memory Statistics"), "{vm_out}");

        let top_out = eval_to_string(&mut st, "top -l 1");
        assert_eq!(st.last_status, 0);
        assert!(top_out.contains("Processes:") && top_out.contains("PID"), "{top_out}");

        let _ = eval_to_string(&mut st, "sleep 0.01");
        assert_eq!(st.last_status, 0);

        // `||`, `&&`, `#` comments, and pipeline utilities (`grep -q/-c/-v`, `wc -l`, `sort`, `uniq`, `cut`, `tr`)
        let chain = eval_to_string(
            &mut st,
            "false || echo fallback_ok && echo and_ok # trailing comment",
        );
        assert_eq!(st.last_status, 0);
        assert_eq!(chain, "fallback_ok\nand_ok\n");

        let pipe = eval_to_string(
            &mut st,
            "printf 'b\\na\\nb\\nc\\n' | sort | uniq -c | grep -v c | wc -l",
        );
        assert_eq!(st.last_status, 0);
        assert_eq!(pipe.trim(), "2");

        let cut_tr = eval_to_string(&mut st, "echo 'foo:bar:baz' | cut -d: -f2 | tr 'a-z' 'A-Z'");
        assert_eq!(st.last_status, 0);
        assert_eq!(cut_tr.trim(), "BAR");

        let which_out = eval_to_string(&mut st, "which input open simctl wm pgrep log");
        assert_eq!(st.last_status, 0);
        assert!(which_out.contains("/usr/bin/input") && which_out.contains("/usr/bin/log"));

        // Standard macOS/iOS `log` command (`log show`, `log stats`, `log erase`)
        let _ = eval_to_string(&mut st, "log erase");
        crate::services::logd::record(
            64,
            crate::services::logd::LogLevel::Default,
            "SpringBoard",
            "com.apple.SpringBoard",
            "home screen ready",
        );
        crate::services::logd::record(
            89,
            crate::services::logd::LogLevel::Error,
            "MobileTimer",
            "os_log",
            "timer alarm failed",
        );
        let log_all = eval_to_string(&mut st, "log show --last 5m");
        assert_eq!(st.last_status, 0);
        assert!(log_all.contains("SpringBoard[64]") && log_all.contains("home screen ready"), "{log_all}");
        assert!(log_all.contains("MobileTimer[89]") && log_all.contains("timer alarm failed"), "{log_all}");

        let log_pred = eval_to_string(
            &mut st,
            "log show --predicate 'process == \"MobileTimer\" AND eventMessage CONTAINS \"alarm\"' --style syslog",
        );
        assert_eq!(st.last_status, 0);
        assert!(log_pred.contains("MobileTimer[89]") && !log_pred.contains("SpringBoard"), "{log_pred}");

        let log_stats = eval_to_string(&mut st, "log stats");
        assert_eq!(st.last_status, 0);
        assert!(log_stats.contains("logd ring buffer:") && log_stats.contains("error="), "{log_stats}");
    }
}
