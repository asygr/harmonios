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
#[cfg(unix)]
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

// Darwin ARM64 ioctl numbers (`sys/ttycom.h`, `sys/filio.h`).
#[cfg(unix)]
mod builtins;
#[cfg(unix)]
mod diag_cmds;
#[cfg(unix)]
mod launchctl_cmds;
#[cfg(unix)]
mod shell;
#[cfg(unix)]
mod sim_cmds;
#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod text_cmds;

#[cfg(unix)]
#[allow(unused_imports)]
pub use sim_cmds::hm_sim_take_hinge_angle;

#[cfg(unix)]
use shell::{eval_command_line, run_ios_shell, DarwinFs, ShellState};

/// Parse a virtual PTY built-in command using `clap`, setting `st.last_status`
/// appropriately (`0` for `--help`/`help`/`--version`, `1` for parse errors).
#[cfg(unix)]
fn parse_clap<T: clap::Parser>(args: &[String], st: &mut ShellState) -> Result<T, String> {
    match T::try_parse_from(args) {
        Ok(parsed) => Ok(parsed),
        Err(err) => {
            if err.use_stderr() {
                st.last_status = 1;
            } else {
                st.last_status = 0;
            }
            Err(err.to_string())
        }
    }
}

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
pub(super) const DARWIN_TERMIOS_SIZE: usize = 72;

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

pub(super) fn default_darwin_termios() -> [u8; DARWIN_TERMIOS_SIZE] {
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
    pub(super) fn read(fd: i32, buf: *mut u8, count: usize) -> isize;
    pub(super) fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    pub(super) fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
}

#[cfg(unix)]
#[repr(C)]
pub(super) struct PollFd {
    pub(super) fd: i32,
    pub(super) events: i16,
    pub(super) revents: i16,
}

#[cfg(unix)]
const AF_UNIX: i32 = 1;
#[cfg(unix)]
const SOCK_STREAM: i32 = 1;
#[cfg(unix)]
pub(super) const POLLIN: i16 = 0x0001;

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

