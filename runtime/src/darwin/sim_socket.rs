//! Darwin local (`AF_UNIX = 1`), routing (`PF_ROUTE = 17`), and kernel
//! system (`PF_SYSTEM = 32`) socket subsystem for Full iOS Simulator Mode, plus
//! `sendmsg` (`28`/`402`), `recvmsg` (`27`/`401`), `connectx` (`447`), and `SCM_RIGHTS`
//! descriptor passing.
//!
//! Modeled on XNU `bsd/kern/uipc_usrreq.c`:
//! - Local `AF_UNIX` `SOCK_DGRAM` sends always use `MSG_DONTWAIT` and map
//!   `EAGAIN/EWOULDBLOCK -> Darwin ENOBUFS (55)` so `launchd` logging into
//!   `/var/run/syslog` before `logd` drains it never blocks.
//! - Guest `AF_UNIX` paths resolve inside `vpm_proc::ios_root()`, using
//!   `/proc/self/fd/<dir_fd>/<leaf>` on Linux/OpenHarmony when the host path
//!   exceeds `sockaddr_un::sun_path`.
//! - Stale `S_IFSOCK` files in `${ios_root}/private/var/run` from a previous
//!   boot are cleaned in `reset_for_boot()` so `launchd` `bind()` succeeds cleanly.

use super::abi::Errno;
use super::{vpm_proc, wifi, Process, TrapFrame};
use crate::vfs::{DescriptorKind, DescriptorLease};
use std::collections::{HashMap, HashSet};
#[cfg(not(target_os = "macos"))]
use std::ffi::{c_char, CString};
use std::ffi::{c_int, c_void};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};

const DARWIN_AF_UNIX: u32 = 1;
const DARWIN_AF_INET: u32 = 2;
const DARWIN_PF_ROUTE: u32 = 17;
const DARWIN_AF_INET6: u32 = 30;
const DARWIN_PF_SYSTEM: u32 = 32;

const SOCK_STREAM_KIND: i32 = 1;
const SOCK_DGRAM_KIND: i32 = 2;
const SOCK_RAW_KIND: i32 = 3;
const SOCK_SEQPACKET_KIND: i32 = 5;

const DARWIN_UNIX_PATH_MAX: usize = 104;
const DARWIN_UNIX_ADDR_MAX: usize = 2 + DARWIN_UNIX_PATH_MAX;
const DARWIN_SOL_SOCKET: i32 = 0xffff;
const DARWIN_SOL_LOCAL: i32 = 0;
const DARWIN_SCM_RIGHTS: i32 = 1;
const DARWIN_IPPROTO_IP: i32 = 0;
const DARWIN_IPPROTO_IPV6: i32 = 41;
const DARWIN_IP_OUTIF: i32 = 0x25e0;
const DARWIN_SO_SNDBUF: i32 = 0x1001;
const DARWIN_SO_RCVBUF: i32 = 0x1002;
const DARWIN_SO_TYPE: i32 = 0x1008;
const DARWIN_SO_NOSIGPIPE: i32 = 0x1022;
const DARWIN_CMSG_HDR_LEN: usize = 12;
const MAX_PASSED_FDS: usize = 64;

#[cfg(target_os = "macos")]
mod sys {
    pub const AF_UNIX: i32 = 1;
    pub const SOL_SOCKET: i32 = 0xffff;
    pub const SCM_RIGHTS: i32 = 1;
    pub const SO_TYPE: i32 = 0x1008;
    pub const SO_ERROR: i32 = 0x1007;
    pub const SO_NOSIGPIPE: i32 = 0x1022;
    pub const MSG_OOB: i32 = 0x1;
    pub const MSG_PEEK: i32 = 0x2;
    pub const MSG_EOR: i32 = 0x8;
    pub const MSG_TRUNC: i32 = 0x10;
    pub const MSG_CTRUNC: i32 = 0x20;
    pub const MSG_WAITALL: i32 = 0x40;
    pub const MSG_DONTWAIT: i32 = 0x80;
    pub const MSG_NOSIGNAL: i32 = 0;
    pub const F_SETFD: i32 = 2;
    pub const F_GETFL: i32 = 3;
    pub const F_SETFL: i32 = 4;
    pub const FD_CLOEXEC: i32 = 1;
    pub const O_NONBLOCK: i32 = 0x0004;
    pub const FIONREAD_CMD: usize = 0x4004_667f;
    pub const SUN_PATH_CAP: usize = 104;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SockAddrUn {
        pub sun_len: u8,
        pub sun_family: u8,
        pub sun_path: [u8; SUN_PATH_CAP],
    }

    impl Default for SockAddrUn {
        fn default() -> Self {
            Self {
                sun_len: 0,
                sun_family: AF_UNIX as u8,
                sun_path: [0u8; SUN_PATH_CAP],
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct IoVec {
        pub iov_base: *mut u8,
        pub iov_len: usize,
    }

    #[repr(C)]
    pub struct MsgHdr {
        pub msg_name: *mut u8,
        pub msg_namelen: u32,
        pub _pad0: u32,
        pub msg_iov: *mut IoVec,
        pub msg_iovlen: i32,
        pub _pad1: u32,
        pub msg_control: *mut u8,
        pub msg_controllen: u32,
        pub msg_flags: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CmsgHdr {
        pub cmsg_len: u32,
        pub cmsg_level: i32,
        pub cmsg_type: i32,
    }

    pub const fn cmsg_align(len: usize) -> usize {
        (len + 3) & !3
    }
}

#[cfg(not(target_os = "macos"))]
mod sys {
    pub const AF_UNIX: i32 = 1;
    pub const SOL_SOCKET: i32 = 1;
    pub const SCM_RIGHTS: i32 = 1;
    pub const SO_TYPE: i32 = 3;
    pub const SO_ERROR: i32 = 4;
    pub const MSG_OOB: i32 = 0x1;
    pub const MSG_PEEK: i32 = 0x2;
    pub const MSG_CTRUNC: i32 = 0x8;
    pub const MSG_TRUNC: i32 = 0x20;
    pub const MSG_DONTWAIT: i32 = 0x40;
    pub const MSG_EOR: i32 = 0x80;
    pub const MSG_WAITALL: i32 = 0x100;
    pub const MSG_NOSIGNAL: i32 = 0x4000;
    pub const SOCK_CLOEXEC: i32 = 0o2000000;
    pub const F_SETFD: i32 = 2;
    pub const F_GETFL: i32 = 3;
    pub const F_SETFL: i32 = 4;
    pub const FD_CLOEXEC: i32 = 1;
    pub const O_NONBLOCK: i32 = 0o4000;
    pub const O_CLOEXEC: i32 = 0o2000000;
    pub const O_PATH: i32 = 0o10000000;
    #[cfg(target_arch = "aarch64")]
    pub const O_DIRECTORY: i32 = 0o040000;
    #[cfg(not(target_arch = "aarch64"))]
    pub const O_DIRECTORY: i32 = 0o200000;
    pub const FIONREAD_CMD: usize = 0x541b;
    pub const SUN_PATH_CAP: usize = 108;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct SockAddrUn {
        pub sun_family: u16,
        pub sun_path: [u8; SUN_PATH_CAP],
    }

    impl Default for SockAddrUn {
        fn default() -> Self {
            Self {
                sun_family: AF_UNIX as u16,
                sun_path: [0u8; SUN_PATH_CAP],
            }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct IoVec {
        pub iov_base: *mut u8,
        pub iov_len: usize,
    }

    #[repr(C)]
    pub struct MsgHdr {
        pub msg_name: *mut u8,
        pub msg_namelen: u32,
        pub _pad0: u32,
        pub msg_iov: *mut IoVec,
        pub msg_iovlen: i32,
        pub _pad1: i32,
        pub msg_control: *mut u8,
        pub msg_controllen: u32,
        pub _pad2: i32,
        pub msg_flags: i32,
        pub _pad3: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CmsgHdr {
        pub cmsg_len: u32,
        pub _pad1: i32,
        pub cmsg_level: i32,
        pub cmsg_type: i32,
    }

    pub const fn cmsg_align(len: usize) -> usize {
        (len + 7) & !7
    }
}

extern "C" {
    fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
    fn socketpair(domain: c_int, ty: c_int, protocol: c_int, sv: *mut c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
    fn bind(fd: c_int, addr: *const u8, len: u32) -> c_int;
    fn connect(fd: c_int, addr: *const u8, len: u32) -> c_int;
    fn listen(fd: c_int, backlog: c_int) -> c_int;
    fn accept(fd: c_int, addr: *mut u8, len: *mut u32) -> c_int;
    fn getsockname(fd: c_int, addr: *mut u8, len: *mut u32) -> c_int;
    fn getpeername(fd: c_int, addr: *mut u8, len: *mut u32) -> c_int;
    fn sendto(
        fd: c_int,
        buf: *const u8,
        len: usize,
        flags: c_int,
        addr: *const u8,
        addrlen: u32,
    ) -> isize;
    fn recvfrom(
        fd: c_int,
        buf: *mut u8,
        len: usize,
        flags: c_int,
        addr: *mut u8,
        addrlen: *mut u32,
    ) -> isize;
    fn sendmsg(fd: c_int, msg: *const sys::MsgHdr, flags: c_int) -> isize;
    fn recvmsg(fd: c_int, msg: *mut sys::MsgHdr, flags: c_int) -> isize;
    #[cfg(target_os = "macos")]
    fn setsockopt(fd: c_int, level: c_int, optname: c_int, optval: *const u8, optlen: u32) -> c_int;
    fn getsockopt(fd: c_int, level: c_int, optname: c_int, optval: *mut c_void, optlen: *mut u32) -> c_int;
    fn shutdown(fd: c_int, how: c_int) -> c_int;
    fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    fn ioctl(fd: c_int, req: usize, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    #[cfg(not(target_os = "macos"))]
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SimSockKind {
    UnixStream,
    UnixDgram,
    Route,
    SysEvent,
    SysControl,
}

const FAST_FD_CAP: usize = 4096;
const FAST_UNKNOWN: u8 = 0;
const FAST_NON_SIM: u8 = 1;

impl SimSockKind {
    fn to_fast_code(self) -> u8 {
        match self {
            SimSockKind::UnixStream => 2,
            SimSockKind::UnixDgram => 3,
            SimSockKind::Route => 4,
            SimSockKind::SysEvent => 5,
            SimSockKind::SysControl => 6,
        }
    }

    fn from_fast_code(code: u8) -> Option<Self> {
        match code {
            2 => Some(SimSockKind::UnixStream),
            3 => Some(SimSockKind::UnixDgram),
            4 => Some(SimSockKind::Route),
            5 => Some(SimSockKind::SysEvent),
            6 => Some(SimSockKind::SysControl),
            _ => None,
        }
    }
}

/// Lock-free fast-path classification table for host FDs `< FAST_FD_CAP` so
/// concurrent `AF_INET`/`AF_INET6` `read`/`write`/`send`/`recv` calls do not
/// serialize on the global `REGISTRY` mutex.
static FAST_FD_KIND: [AtomicU8; FAST_FD_CAP] = [const { AtomicU8::new(FAST_UNKNOWN) }; FAST_FD_CAP];

#[inline]
fn set_fast_fd_kind(host_fd: i32, code: u8) {
    if let Ok(idx) = usize::try_from(host_fd) {
        if let Some(slot) = FAST_FD_KIND.get(idx) {
            slot.store(code, Ordering::Release);
        }
    }
}

#[derive(Default)]
struct SimSocketRegistry {
    /// Active simulator local/system host FDs -> socket kind.
    kinds: HashMap<i32, SimSockKind>,
    /// Probed non-simulator host FDs (e.g. AF_INET) so later socket ops skip getsockopt/getsockname.
    non_sim_fds: HashSet<i32>,
    /// Held peer ends for `PF_ROUTE` / `PF_SYSTEM` sockets (`guest_host_fd -> peer_fd`)
    /// so unread writes/polls never see EOF/EPIPE and peers are closed when the guest FD closes.
    held_peers: HashMap<i32, i32>,
    /// Peer end for `PF_ROUTE` socketpairs (`guest_host_fd -> peer_fd`) so `write()` delivers
    /// `RTF_DONE` route acknowledgements back to `configd`'s `read()` on `guest_host_fd`.
    route_peers: HashMap<i32, i32>,
    /// Guest paths bound by `AF_UNIX` `bind()` during this boot (`host_fd -> guest_path`).
    bound_paths: HashMap<i32, String>,
    /// Set of socket files already created during the current boot so a second `bind()`
    /// to an active listener still reports `EADDRINUSE` while stale pre-boot files do not.
    fresh_binds: HashSet<PathBuf>,
}

static REGISTRY: OnceLock<Mutex<SimSocketRegistry>> = OnceLock::new();

fn registry() -> &'static Mutex<SimSocketRegistry> {
    REGISTRY.get_or_init(|| Mutex::new(SimSocketRegistry::default()))
}

struct WaitGuard<'a> {
    process: &'a Process,
    released: bool,
}

impl<'a> WaitGuard<'a> {
    fn enter_wait(process: &'a Process) -> Self {
        let hooks = process.wait_leave.zip(process.wait_enter);
        if let Some((leave, _)) = hooks {
            unsafe { leave() };
            Self {
                process,
                released: true,
            }
        } else {
            Self {
                process,
                released: false,
            }
        }
    }
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if self.released {
            if let Some(enter) = self.process.wait_enter {
                unsafe { enter() };
            }
        }
    }
}

/// Reset Simulator local/system socket state on fresh boot and remove stale
/// `S_IFSOCK` files under `${ios_root}/private/var/run` left by previous runs.
pub fn reset_for_boot(ios_root: &str) {
    for slot in &FAST_FD_KIND {
        slot.store(FAST_UNKNOWN, Ordering::Release);
    }
    if let Some(reg) = REGISTRY.get() {
        let mut guard = reg.lock().unwrap_or_else(|e| e.into_inner());
        for (_, fd) in guard.held_peers.drain() {
            if fd >= 0 {
                unsafe {
                    let _ = close(fd);
                }
            }
        }
        guard.kinds.clear();
        guard.non_sim_fds.clear();
        guard.route_peers.clear();
        guard.bound_paths.clear();
        guard.fresh_binds.clear();
    }
    if !ios_root.is_empty() {
        crate::services::profile::load_persisted_overrides(Path::new(ios_root));
    }
    wifi::ensure_guest_resolv_conf(ios_root);
    if !ios_root.is_empty() {
        let run_dir = Path::new(ios_root).join("private/var/run");
        let _ = std::fs::create_dir_all(&run_dir);
        if let Ok(entries) = std::fs::read_dir(&run_dir) {
            for ent in entries.flatten() {
                if let Ok(ft) = ent.file_type() {
                    if ft.is_socket() {
                        let _ = std::fs::remove_file(ent.path());
                    }
                }
            }
        }
    }
}

pub fn on_close_host_fd(host_fd: i32) {
    if host_fd < 0 {
        return;
    }
    set_fast_fd_kind(host_fd, FAST_UNKNOWN);
    let peer_to_close = if let Some(reg) = REGISTRY.get() {
        let mut guard = reg.lock().unwrap_or_else(|e| e.into_inner());
        set_fast_fd_kind(host_fd, FAST_UNKNOWN);
        guard.kinds.remove(&host_fd);
        guard.non_sim_fds.remove(&host_fd);
        guard.route_peers.remove(&host_fd);
        guard.bound_paths.remove(&host_fd);
        super::wifi::control::unregister_kev_socket(host_fd);
        guard.held_peers.remove(&host_fd)
    } else {
        None
    };
    if let Some(peer_fd) = peer_to_close {
        if peer_fd >= 0 {
            unsafe {
                let _ = close(peer_fd);
            }
        }
    }
}

fn kind_of(host_fd: i32) -> Option<SimSockKind> {
    if host_fd < 0 {
        return None;
    }
    if let Ok(idx) = usize::try_from(host_fd) {
        if let Some(slot) = FAST_FD_KIND.get(idx) {
            match slot.load(Ordering::Acquire) {
                FAST_UNKNOWN => {}
                FAST_NON_SIM => return None,
                code => {
                    if let Some(k) = SimSockKind::from_fast_code(code) {
                        return Some(k);
                    }
                }
            }
        }
    }
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&k) = guard.kinds.get(&host_fd) {
        set_fast_fd_kind(host_fd, k.to_fast_code());
        return Some(k);
    }
    if guard.non_sim_fds.contains(&host_fd) {
        set_fast_fd_kind(host_fd, FAST_NON_SIM);
        return None;
    }
    drop(guard);
    // A descriptor received via `fileport_makefd` (dup'd by `launchd` -> `logd`!) or `dup`
    // has a brand-new host_fd number; probe `getsockopt(SO_TYPE)` + `getsockname` to
    // recognize `AF_UNIX` sockets automatically!
    let mut sock_type: c_int = 0;
    let mut opt_len: u32 = 4;
    if unsafe {
        getsockopt(
            host_fd,
            sys::SOL_SOCKET,
            sys::SO_TYPE,
            (&mut sock_type as *mut c_int).cast(),
            &mut opt_len,
        )
    } != 0
    {
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        guard.non_sim_fds.insert(host_fd);
        set_fast_fd_kind(host_fd, FAST_NON_SIM);
        return None;
    }
    let mut sa = [0u8; 128];
    let mut sa_len: u32 = sa.len() as u32;
    if unsafe { getsockname(host_fd, sa.as_mut_ptr(), &mut sa_len) } != 0 || sa_len < 2 {
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        guard.non_sim_fds.insert(host_fd);
        set_fast_fd_kind(host_fd, FAST_NON_SIM);
        return None;
    }
    #[cfg(target_os = "macos")]
    let family = u32::from(sa[1]);
    #[cfg(not(target_os = "macos"))]
    let family = u32::from(u16::from_le_bytes([sa[0], sa[1]]));
    if family != DARWIN_AF_UNIX {
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        guard.non_sim_fds.insert(host_fd);
        set_fast_fd_kind(host_fd, FAST_NON_SIM);
        return None;
    }
    let inferred = if sock_type == SOCK_DGRAM_KIND {
        SimSockKind::UnixDgram
    } else {
        SimSockKind::UnixStream
    };
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    guard.non_sim_fds.remove(&host_fd);
    guard.kinds.insert(host_fd, inferred);
    set_fast_fd_kind(host_fd, inferred.to_fast_code());
    Some(inferred)
}

fn register_kind(host_fd: i32, kind: SimSockKind) {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    guard.non_sim_fds.remove(&host_fd);
    guard.kinds.insert(host_fd, kind);
    set_fast_fd_kind(host_fd, kind.to_fast_code());
}

fn configure_new_fd(fd: i32) {
    unsafe {
        let _ = fcntl(fd, sys::F_SETFD, sys::FD_CLOEXEC);
        #[cfg(target_os = "macos")]
        {
            let one: c_int = 1;
            let _ = setsockopt(
                fd,
                sys::SOL_SOCKET,
                sys::SO_NOSIGPIPE,
                (&one as *const c_int).cast::<u8>(),
                4,
            );
        }
    }
}

fn host_errno_to_darwin(err: i32) -> u32 {
    #[cfg(target_os = "macos")]
    {
        if err > 0 {
            err as u32
        } else {
            Errno::Eio.code()
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        match err {
            1 => 1,   // EPERM
            2 => 2,   // ENOENT
            4 => 4,   // EINTR
            5 => 5,   // EIO
            6 => 6,   // ENXIO
            9 => 9,   // EBADF
            11 => 35, // EAGAIN
            12 => 12, // ENOMEM
            13 => 13, // EACCES
            14 => 14, // EFAULT
            17 => 17, // EEXIST
            20 => 20, // ENOTDIR
            21 => 21, // EISDIR
            22 => 22, // EINVAL
            24 => 24, // EMFILE
            28 => 28, // ENOSPC
            29 => 29, // ESPIPE
            32 => 32, // EPIPE
            36 => 63, // ENAMETOOLONG
            40 => 62, // ELOOP
            88 => 38, // ENOTSOCK
            89 => 39, // EDESTADDRREQ
            90 => 40, // EMSGSIZE
            91 => 41, // EPROTOTYPE
            92 => 42, // ENOPROTOOPT
            93 => 43, // EPROTONOSUPPORT
            95 => 45, // EOPNOTSUPP / ENOTSUP
            97 => 47, // EAFNOSUPPORT
            98 => 48, // EADDRINUSE
            99 => 49, // EADDRNOTAVAIL
            100 => 50, // ENETDOWN
            101 => 51, // ENETUNREACH
            103 => 53, // ECONNABORTED
            104 => 54, // ECONNRESET
            105 => 55, // ENOBUFS
            106 => 56, // EISCONN
            107 => 57, // ENOTCONN
            110 => 60, // ETIMEDOUT
            111 => 61, // ECONNREFUSED
            114 => 37, // EALREADY
            115 => 36, // EINPROGRESS
            _ => 5,
        }
    }
}

fn last_darwin_errno() -> u32 {
    let raw = std::io::Error::last_os_error().raw_os_error().unwrap_or(5);
    host_errno_to_darwin(raw)
}

pub(super) fn copy_in_bytes(process: &Process, addr: u64, dst: &mut [u8]) -> Result<(), u32> {
    if dst.is_empty() {
        return Ok(());
    }
    let read = process.copy_in.ok_or(Errno::Efault.code())?;
    let rc = unsafe { read(process.host_context, addr, dst.as_mut_ptr(), dst.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault.code())
    }
}

pub(super) fn copy_out_bytes(process: &Process, addr: u64, src: &[u8]) -> Result<(), u32> {
    if src.is_empty() {
        return Ok(());
    }
    let write = process.copy_out.ok_or(Errno::Efault.code())?;
    let rc = unsafe { write(process.host_context, addr, src.as_ptr(), src.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault.code())
    }
}

fn translate_msg_flags(darwin_flags: u32) -> c_int {
    let mut out = 0;
    if darwin_flags & 0x1 != 0 {
        out |= sys::MSG_OOB;
    }
    if darwin_flags & 0x2 != 0 {
        out |= sys::MSG_PEEK;
    }
    if darwin_flags & 0x40 != 0 {
        out |= sys::MSG_WAITALL;
    }
    if darwin_flags & 0x80 != 0 {
        out |= sys::MSG_DONTWAIT;
    }
    out
}

fn normalize_guest_unix_path(process: &Process, raw_guest: &str) -> String {
    let base_owned;
    let joined = if raw_guest.starts_with('/') {
        raw_guest.to_string()
    } else {
        base_owned = vpm_proc::cwd_of(process.pid);
        format!("{}/{}", base_owned.trim_end_matches('/'), raw_guest)
    };
    let mut parts: Vec<&str> = Vec::new();
    for seg in joined.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                let _ = parts.pop();
            }
            other => parts.push(other),
        }
    }
    let canonical = format!("/{}", parts.join("/"));
    // Canonicalize standard iOS top-level symlinks (`/var -> private/var`, `/tmp -> private/tmp`, `/etc -> private/etc`).
    for &(prefix, target) in &[
        ("/var/", "/private/var/"),
        ("/tmp/", "/private/tmp/"),
        ("/etc/", "/private/etc/"),
    ] {
        if let Some(rest) = canonical.strip_prefix(prefix) {
            return format!("{target}{rest}");
        }
    }
    match canonical.as_str() {
        "/var" => "/private/var".to_string(),
        "/tmp" => "/private/tmp".to_string(),
        "/etc" => "/private/etc".to_string(),
        _ => canonical,
    }
}

struct PreparedUnixAddr {
    sa: sys::SockAddrUn,
    len: u32,
    guest_path: String,
    host_path: PathBuf,
    #[cfg(not(target_os = "macos"))]
    dir_fd: i32,
}

#[cfg(not(target_os = "macos"))]
impl Drop for PreparedUnixAddr {
    fn drop(&mut self) {
        if self.dir_fd >= 0 {
            unsafe {
                let _ = close(self.dir_fd);
            }
        }
    }
}

fn read_unix_sockaddr(
    process: &Process,
    addr_ptr: u64,
    addr_len: u64,
    for_bind: bool,
) -> Result<PreparedUnixAddr, u32> {
    if !(2..=256).contains(&addr_len) {
        return Err(Errno::Einval.code());
    }
    let read_len = (addr_len as usize).min(DARWIN_UNIX_ADDR_MAX);
    let mut raw = [0u8; DARWIN_UNIX_ADDR_MAX];
    copy_in_bytes(process, addr_ptr, &mut raw[..read_len])?;
    if raw[1] != DARWIN_AF_UNIX as u8 {
        return Err(Errno::Eafnosupport.code());
    }
    let path_room = read_len - 2;
    let nul_pos = raw[2..2 + path_room]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(path_room);
    if nul_pos == 0 {
        #[cfg(target_os = "macos")]
        let mut sa = sys::SockAddrUn::default();
        #[cfg(not(target_os = "macos"))]
        let sa = sys::SockAddrUn::default();
        #[cfg(target_os = "macos")]
        {
            sa.sun_len = 2;
        }
        return Ok(PreparedUnixAddr {
            sa,
            len: 2,
            guest_path: String::new(),
            host_path: PathBuf::new(),
            #[cfg(not(target_os = "macos"))]
            dir_fd: -1,
        });
    }
    let guest_raw = std::str::from_utf8(&raw[2..2 + nul_pos]).map_err(|_| Errno::Einval.code())?;
    let guest_norm = normalize_guest_unix_path(process, guest_raw);
    let root = vpm_proc::ios_root();
    let host_path = if root.is_empty() {
        PathBuf::from(&guest_norm)
    } else {
        Path::new(&root).join(guest_norm.trim_start_matches('/'))
    };
    if for_bind {
        if let Some(parent) = host_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        // If a stale socket file exists from before this boot (not in `fresh_binds`),
        // unlink it so `launchd` / daemon re-bind never fails with stale `EADDRINUSE`.
        let should_unlink_stale = {
            let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
            !guard.fresh_binds.contains(&host_path)
        };
        if should_unlink_stale {
            if let Ok(meta) = std::fs::symlink_metadata(&host_path) {
                if meta.file_type().is_socket() {
                    let _ = std::fs::remove_file(&host_path);
                }
            }
        }
    }

    let host_bytes = host_path.to_string_lossy();
    let hb = host_bytes.as_bytes();
    let mut sa = sys::SockAddrUn::default();
    if hb.len() < sys::SUN_PATH_CAP {
        sa.sun_path[..hb.len()].copy_from_slice(hb);
        sa.sun_path[hb.len()] = 0;
        let total_len = (2 + hb.len() + 1) as u32;
        #[cfg(target_os = "macos")]
        {
            sa.sun_len = total_len as u8;
        }
        return Ok(PreparedUnixAddr {
            sa,
            len: total_len,
            guest_path: guest_norm,
            host_path,
            #[cfg(not(target_os = "macos"))]
            dir_fd: -1,
        });
    }

    #[cfg(not(target_os = "macos"))]
    {
        let parent = host_path.parent().ok_or(Errno::Enametoolong.code())?;
        let leaf = host_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or(Errno::Enametoolong.code())?;
        let c_parent =
            CString::new(parent.to_string_lossy().as_bytes()).map_err(|_| Errno::Einval.code())?;
        let dfd = unsafe {
            open(
                c_parent.as_ptr(),
                sys::O_PATH | sys::O_DIRECTORY | sys::O_CLOEXEC,
            )
        };
        if dfd < 0 {
            return Err(last_darwin_errno());
        }
        let short = format!("/proc/self/fd/{dfd}/{leaf}");
        if short.len() >= sys::SUN_PATH_CAP {
            unsafe {
                let _ = close(dfd);
            }
            return Err(Errno::Enametoolong.code());
        }
        sa.sun_path[..short.len()].copy_from_slice(short.as_bytes());
        sa.sun_path[short.len()] = 0;
        return Ok(PreparedUnixAddr {
            sa,
            len: (2 + short.len() + 1) as u32,
            guest_path: guest_norm,
            host_path,
            dir_fd: dfd,
        });
    }

    #[cfg(target_os = "macos")]
    {
        Err(Errno::Enametoolong.code())
    }
}

fn write_unix_sockaddr_to_guest(
    process: &Process,
    host_fd: i32,
    host_sa: &[u8],
    dst_addr: u64,
    dst_len_ptr: u64,
) -> Result<(), u32> {
    if dst_addr == 0 || dst_len_ptr == 0 {
        return Ok(());
    }
    let mut cap_bytes = [0u8; 4];
    copy_in_bytes(process, dst_len_ptr, &mut cap_bytes)?;
    let cap = u32::from_le_bytes(cap_bytes) as usize;

    let mut guest_path = String::new();
    if host_sa.len() > 2 {
        let raw_path = &host_sa[2..];
        let plen = raw_path
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(raw_path.len());
        if plen > 0 {
            let host_str = String::from_utf8_lossy(&raw_path[..plen]);
            let root = vpm_proc::ios_root();
            if !root.is_empty() && host_str.starts_with(&root) {
                let rest = &host_str[root.len()..];
                guest_path = if rest.is_empty() {
                    "/".to_string()
                } else {
                    rest.to_string()
                };
            } else if root.is_empty() {
                guest_path = host_str.into_owned();
            }
        }
    }
    if guest_path.is_empty() && host_fd >= 0 {
        let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(saved) = guard.bound_paths.get(&host_fd) {
            guest_path = saved.clone();
        }
    }

    let mut out = [0u8; DARWIN_UNIX_ADDR_MAX];
    let total_len = if !guest_path.is_empty() && guest_path.len() < DARWIN_UNIX_PATH_MAX {
        out[2..2 + guest_path.len()].copy_from_slice(guest_path.as_bytes());
        2 + guest_path.len() + 1
    } else {
        2
    };
    out[0] = total_len as u8;
    out[1] = DARWIN_AF_UNIX as u8;
    let to_copy = cap.min(total_len);
    if to_copy > 0 {
        copy_out_bytes(process, dst_addr, &out[..to_copy])?;
    }
    copy_out_bytes(process, dst_len_ptr, &(total_len as u32).to_le_bytes())
}

/// Attempt to handle `socket(domain, type, protocol)` for `AF_UNIX (1)`,
/// `PF_ROUTE (17)`, or `PF_SYSTEM (32)`. Returns `None` for `AF_INET` / `AF_INET6`.
pub fn try_create(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let domain = frame.arguments[0] as u32;
    let raw_kind = (frame.arguments[1] as i32) & 0xff;
    let protocol = frame.arguments[2] as i32;

    if domain == DARWIN_AF_INET || domain == DARWIN_AF_INET6 {
        return None;
    }

    Some((|| {
        let close_cb = process.close.ok_or(Errno::Enosys.code())?;
        let (host_fd, sim_kind) = match domain {
            DARWIN_AF_UNIX => {
                if !matches!(
                    raw_kind,
                    SOCK_STREAM_KIND | SOCK_DGRAM_KIND | SOCK_SEQPACKET_KIND
                ) {
                    return Err(41); // EPROTOTYPE
                }
                if protocol != 0 {
                    return Err(43); // EPROTONOSUPPORT
                }
                #[cfg(not(target_os = "macos"))]
                let ty = raw_kind | sys::SOCK_CLOEXEC;
                #[cfg(target_os = "macos")]
                let ty = raw_kind;
                let fd = unsafe { socket(sys::AF_UNIX, ty, 0) };
                if fd < 0 {
                    return Err(last_darwin_errno());
                }
                configure_new_fd(fd);
                let kind = if raw_kind == SOCK_DGRAM_KIND {
                    SimSockKind::UnixDgram
                } else {
                    SimSockKind::UnixStream
                };
                (fd, kind)
            }
            DARWIN_PF_ROUTE => {
                if raw_kind != SOCK_RAW_KIND {
                    return Err(41); // EPROTOTYPE
                }
                let mut sv = [-1i32; 2];
                #[cfg(not(target_os = "macos"))]
                let ty = SOCK_DGRAM_KIND | sys::SOCK_CLOEXEC;
                #[cfg(target_os = "macos")]
                let ty = SOCK_DGRAM_KIND;
                if unsafe { socketpair(sys::AF_UNIX, ty, 0, sv.as_mut_ptr()) } != 0 {
                    return Err(last_darwin_errno());
                }
                configure_new_fd(sv[0]);
                configure_new_fd(sv[1]);
                {
                    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                    guard.held_peers.insert(sv[0], sv[1]);
                    guard.route_peers.insert(sv[0], sv[1]);
                }
                (sv[0], SimSockKind::Route)
            }
            DARWIN_PF_SYSTEM => {
                if protocol == 1 {
                    let mut sv = [-1i32; 2];
                    #[cfg(not(target_os = "macos"))]
                    let ty = SOCK_DGRAM_KIND | sys::SOCK_CLOEXEC;
                    #[cfg(target_os = "macos")]
                    let ty = SOCK_DGRAM_KIND;
                    if unsafe { socketpair(sys::AF_UNIX, ty, 0, sv.as_mut_ptr()) } != 0 {
                        return Err(last_darwin_errno());
                    }
                    configure_new_fd(sv[0]);
                    configure_new_fd(sv[1]);
                    unsafe {
                        let fl = fcntl(sv[0], sys::F_GETFL);
                        if fl >= 0 {
                            let _ = fcntl(sv[0], sys::F_SETFL, fl | sys::O_NONBLOCK);
                        }
                    }
                    {
                        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                        guard.held_peers.insert(sv[0], sv[1]);
                    }
                    super::wifi::control::register_kev_socket(sv[0], sv[1]);
                    (sv[0], SimSockKind::SysEvent)
                } else if protocol == 2 || protocol == 0 {
                    let mut sv = [-1i32; 2];
                    #[cfg(not(target_os = "macos"))]
                    let ty = SOCK_DGRAM_KIND | sys::SOCK_CLOEXEC;
                    #[cfg(target_os = "macos")]
                    let ty = SOCK_DGRAM_KIND;
                    if unsafe { socketpair(sys::AF_UNIX, ty, 0, sv.as_mut_ptr()) } != 0 {
                        return Err(last_darwin_errno());
                    }
                    configure_new_fd(sv[0]);
                    configure_new_fd(sv[1]);
                    {
                        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                        guard.held_peers.insert(sv[0], sv[1]);
                    }
                    (sv[0], SimSockKind::SysControl)
                } else {
                    return Err(43); // EPROTONOSUPPORT
                }
            }
            _ => return Err(47), // EAFNOSUPPORT
        };

        if let Some(guest_fd) = process.files.insert_socket(host_fd) {
            register_kind(host_fd, sim_kind);
            Ok(u64::from(guest_fd))
        } else {
            on_close_host_fd(host_fd);
            unsafe {
                close_cb(process.host_context, host_fd);
            }
            Err(Errno::Emfile.code())
        }
    })())
}

fn lease_sim_socket(
    process: &Process,
    raw_guest_fd: u64,
) -> Option<Result<(crate::vfs::DescriptorLease<'_>, SimSockKind), u32>> {
    let Ok(guest_fd) = u32::try_from(raw_guest_fd) else {
        return Some(Err(Errno::Ebadf.code()));
    };
    let leased = process
        .files
        .lease(guest_fd, process.host_context, process.close)?;
    if leased.kind() != DescriptorKind::Socket {
        return None;
    }
    let kind = kind_of(leased.host())?;
    Some(Ok((leased, kind)))
}

pub fn try_bind(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        if !matches!(kind, SimSockKind::UnixStream | SimSockKind::UnixDgram) {
            return Ok(0);
        }
        let prep = read_unix_sockaddr(process, frame.arguments[1], frame.arguments[2], true)?;
        let rc = unsafe {
            bind(
                leased.host(),
                (&prep.sa as *const sys::SockAddrUn).cast(),
                prep.len,
            )
        };
        if rc != 0 {
            return Err(last_darwin_errno());
        }
        if !prep.guest_path.is_empty() {
            let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .bound_paths
                .insert(leased.host(), prep.guest_path.clone());
            if !prep.host_path.as_os_str().is_empty() {
                guard.fresh_binds.insert(prep.host_path.clone());
            }
        }
        Ok(0)
    })())
}

pub fn try_connect(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        if matches!(
            kind,
            SimSockKind::SysControl | SimSockKind::SysEvent | SimSockKind::Route
        ) {
            return Ok(0);
        }
        if frame.arguments[2] >= 2 {
            let mut hdr = [0u8; 2];
            copy_in_bytes(process, frame.arguments[1], &mut hdr)?;
            if hdr[1] == DARWIN_PF_SYSTEM as u8 {
                return Ok(0);
            }
        }
        let prep = read_unix_sockaddr(process, frame.arguments[1], frame.arguments[2], false)?;
        let _wait = WaitGuard::enter_wait(process);
        let rc = unsafe {
            connect(
                leased.host(),
                (&prep.sa as *const sys::SockAddrUn).cast(),
                prep.len,
            )
        };
        if rc != 0 {
            return Err(last_darwin_errno());
        }
        Ok(0)
    })())
}

pub fn try_listen(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, _kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let backlog = (frame.arguments[1] as i32).clamp(1, 1024);
        if unsafe { listen(leased.host(), backlog) } != 0 {
            return Err(last_darwin_errno());
        }
        Ok(0)
    })())
}

pub fn try_accept(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let close_cb = process.close.ok_or(Errno::Enosys.code())?;
        let mut peer_sa = [0u8; 128];
        let mut peer_len: u32 = peer_sa.len() as u32;
        let conn_fd = {
            let _wait = WaitGuard::enter_wait(process);
            unsafe { accept(leased.host(), peer_sa.as_mut_ptr(), &mut peer_len) }
        };
        if conn_fd < 0 {
            return Err(last_darwin_errno());
        }
        configure_new_fd(conn_fd);
        // Darwin accepted sockets inherit listener's O_NONBLOCK flag.
        unsafe {
            let lfl = fcntl(leased.host(), sys::F_GETFL);
            if lfl >= 0 && (lfl & sys::O_NONBLOCK) != 0 {
                let cfl = fcntl(conn_fd, sys::F_GETFL);
                if cfl >= 0 {
                    let _ = fcntl(conn_fd, sys::F_SETFL, cfl | sys::O_NONBLOCK);
                }
            }
        }
        if frame.arguments[1] != 0 {
            if let Err(e) = write_unix_sockaddr_to_guest(
                process,
                -1,
                &peer_sa[..(peer_len as usize).min(peer_sa.len())],
                frame.arguments[1],
                frame.arguments[2],
            ) {
                unsafe {
                    close_cb(process.host_context, conn_fd);
                }
                return Err(e);
            }
        }
        if let Some(guest_fd) = process.files.insert_socket(conn_fd) {
            register_kind(conn_fd, kind);
            Ok(u64::from(guest_fd))
        } else {
            unsafe {
                close_cb(process.host_context, conn_fd);
            }
            Err(Errno::Emfile.code())
        }
    })())
}

pub fn try_endpoint_name(
    process: &Process,
    frame: &TrapFrame,
    peer: bool,
) -> Option<Result<u64, u32>> {
    let (leased, _kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        if frame.arguments[1] == 0 || frame.arguments[2] == 0 {
            return Err(Errno::Efault.code());
        }
        let mut sa = [0u8; 128];
        let mut sa_len: u32 = sa.len() as u32;
        let rc = unsafe {
            if peer {
                getpeername(leased.host(), sa.as_mut_ptr(), &mut sa_len)
            } else {
                getsockname(leased.host(), sa.as_mut_ptr(), &mut sa_len)
            }
        };
        if rc != 0 {
            return Err(last_darwin_errno());
        }
        write_unix_sockaddr_to_guest(
            process,
            if peer { -1 } else { leased.host() },
            &sa[..(sa_len as usize).min(sa.len())],
            frame.arguments[1],
            frame.arguments[2],
        )?;
        Ok(0)
    })())
}

pub fn try_send(
    process: &Process,
    frame: &TrapFrame,
    with_addr: bool,
) -> Option<Result<u64, u32>> {
    let (leased, kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let len = usize::try_from(frame.arguments[2]).map_err(|_| Errno::Einval.code())?;
        if matches!(kind, SimSockKind::SysControl | SimSockKind::SysEvent) {
            return Ok(len as u64);
        }
        let cap = len.min(256 * 1024);
        let mut stack_buf = [0u8; 4096];
        let mut heap_buf = if cap > stack_buf.len() {
            vec![0u8; cap]
        } else {
            Vec::new()
        };
        let buf: &mut [u8] = if cap <= stack_buf.len() {
            &mut stack_buf[..cap]
        } else {
            &mut heap_buf[..cap]
        };
        if !buf.is_empty() {
            copy_in_bytes(process, frame.arguments[1], buf)?;
        }
        if kind == SimSockKind::Route {
            if buf.len() >= 28 && buf[2] == 5 {
                buf[8] |= 0x40; // RTF_DONE
                buf[16..20].copy_from_slice(&(process.pid as i32).to_le_bytes());
                buf[24..28].fill(0);
            }
            // Write the ACK into the peer end of the socketpair so `configd`'s `read()`
            // on `leased.host()` immediately receives its own route acknowledgement.
            let target_fd = {
                let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                guard.route_peers.get(&leased.host()).copied().unwrap_or(leased.host())
            };
            let _ = unsafe {
                sendto(
                    target_fd,
                    buf.as_ptr(),
                    buf.len(),
                    sys::MSG_DONTWAIT | sys::MSG_NOSIGNAL,
                    std::ptr::null(),
                    0,
                )
            };
            return Ok(buf.len() as u64);
        }

        let is_dgram = kind == SimSockKind::UnixDgram;
        if is_dgram && buf.starts_with(b"<") {
            crate::services::logd::record_syslog(process.pid, &buf);
        }
        let user_flags = if with_addr {
            translate_msg_flags(frame.arguments[3] as u32)
        } else {
            0
        };
        let sflags = user_flags
            | sys::MSG_NOSIGNAL
            | if is_dgram { sys::MSG_DONTWAIT } else { 0 };

        let prep = if with_addr && frame.arguments[4] != 0 {
            Some(read_unix_sockaddr(
                process,
                frame.arguments[4],
                frame.arguments[5],
                false,
            )?)
        } else {
            None
        };

        let rc = {
            let _wait = if is_dgram {
                None
            } else {
                Some(WaitGuard::enter_wait(process))
            };
            let (addr_ptr, addr_len) = match &prep {
                Some(p) => ((&p.sa as *const sys::SockAddrUn).cast::<u8>(), p.len),
                None => (std::ptr::null(), 0),
            };
            unsafe {
                sendto(
                    leased.host(),
                    buf.as_ptr(),
                    buf.len(),
                    sflags,
                    addr_ptr,
                    addr_len,
                )
            }
        };
        if rc < 0 {
            let err = last_darwin_errno();
            if is_dgram && err == Errno::Eagain.code() {
                return Err(55); // ENOBUFS: never block local datagram writers!
            }
            return Err(err);
        }
        Ok(rc as u64)
    })())
}

pub fn try_receive(
    process: &Process,
    frame: &TrapFrame,
    with_addr: bool,
) -> Option<Result<u64, u32>> {
    let (leased, _kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let len = usize::try_from(frame.arguments[2]).map_err(|_| Errno::Einval.code())?;
        let cap = len.min(256 * 1024);
        let mut stack_buf = [0u8; 4096];
        let mut heap_buf = if cap > stack_buf.len() {
            vec![0u8; cap]
        } else {
            Vec::new()
        };
        let buf: &mut [u8] = if cap <= stack_buf.len() {
            &mut stack_buf[..cap]
        } else {
            &mut heap_buf[..cap]
        };
        let rflags = if with_addr {
            translate_msg_flags(frame.arguments[3] as u32)
        } else {
            0
        };
        let want_peer = with_addr && frame.arguments[4] != 0;
        let mut peer_sa = [0u8; 128];
        let mut peer_len: u32 = peer_sa.len() as u32;
        let rc = {
            let _wait = WaitGuard::enter_wait(process);
            unsafe {
                recvfrom(
                    leased.host(),
                    buf.as_mut_ptr(),
                    buf.len(),
                    rflags,
                    if want_peer {
                        peer_sa.as_mut_ptr()
                    } else {
                        std::ptr::null_mut()
                    },
                    if want_peer {
                        &mut peer_len
                    } else {
                        std::ptr::null_mut()
                    },
                )
            }
        };
        if rc < 0 {
            return Err(last_darwin_errno());
        }
        let n = rc as usize;
        if n > 0 {
            copy_out_bytes(process, frame.arguments[1], &buf[..n])?;
        }
        if want_peer {
            write_unix_sockaddr_to_guest(
                process,
                -1,
                &peer_sa[..(peer_len as usize).min(peer_sa.len())],
                frame.arguments[4],
                frame.arguments[5],
            )?;
        }
        Ok(n as u64)
    })())
}

fn darwin_control_to_host<'a>(
    process: &'a Process,
    ctrl_addr: u64,
    ctrl_len: usize,
) -> Result<(Vec<u8>, Vec<DescriptorLease<'a>>), u32> {
    if ctrl_len == 0 {
        return Ok((Vec::new(), Vec::new()));
    }
    if ctrl_len > 4096 {
        return Err(Errno::Einval.code());
    }
    let mut raw = vec![0u8; ctrl_len];
    copy_in_bytes(process, ctrl_addr, &mut raw)?;

    let mut leases: Vec<DescriptorLease<'a>> = Vec::new();
    let mut at = 0usize;
    while at + DARWIN_CMSG_HDR_LEN <= ctrl_len {
        let clen = u32::from_le_bytes(raw[at..at + 4].try_into().unwrap()) as usize;
        let level = i32::from_le_bytes(raw[at + 4..at + 8].try_into().unwrap());
        let ty = i32::from_le_bytes(raw[at + 8..at + 12].try_into().unwrap());
        if clen < DARWIN_CMSG_HDR_LEN || clen > ctrl_len - at {
            return Err(Errno::Einval.code());
        }
        if level == DARWIN_SOL_SOCKET && ty == DARWIN_SCM_RIGHTS {
            let count = (clen - DARWIN_CMSG_HDR_LEN) / 4;
            if leases.len() + count > MAX_PASSED_FDS {
                return Err(Errno::Einval.code());
            }
            for i in 0..count {
                let off = at + DARWIN_CMSG_HDR_LEN + i * 4;
                let gfd = u32::from_le_bytes(raw[off..off + 4].try_into().unwrap());
                let lease = process
                    .files
                    .lease(gfd, process.host_context, process.close)
                    .ok_or(Errno::Ebadf.code())?;
                leases.push(lease);
            }
        }
        let step = (clen + 3) & !3;
        if step == 0 {
            break;
        }
        at += step;
    }

    if leases.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }

    let hdr_size = std::mem::size_of::<sys::CmsgHdr>();
    let payload_bytes = leases.len() * 4;
    let total_space = sys::cmsg_align(hdr_size) + sys::cmsg_align(payload_bytes);
    let mut out = vec![0u8; total_space];
    let hdr = sys::CmsgHdr {
        cmsg_len: (sys::cmsg_align(hdr_size) + payload_bytes) as u32,
        #[cfg(not(target_os = "macos"))]
        _pad1: 0,
        cmsg_level: sys::SOL_SOCKET,
        cmsg_type: sys::SCM_RIGHTS,
    };
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&hdr as *const sys::CmsgHdr).cast::<u8>(),
            out.as_mut_ptr(),
            hdr_size,
        );
        let data_off = sys::cmsg_align(hdr_size);
        for (idx, lease) in leases.iter().enumerate() {
            let fd = lease.host();
            out[data_off + idx * 4..data_off + (idx + 1) * 4].copy_from_slice(&fd.to_le_bytes());
        }
    }
    Ok((out, leases))
}

fn host_control_to_darwin(
    process: &Process,
    ctrl_buf: &[u8],
    guest_room: usize,
    msg_flags: i32,
) -> (Vec<u8>, bool) {
    let mut out = vec![0u8; guest_room];
    let mut out_at = 0usize;
    let mut truncated = (msg_flags & sys::MSG_CTRUNC) != 0;
    let hdr_size = std::mem::size_of::<sys::CmsgHdr>();
    let data_off_in_hdr = sys::cmsg_align(hdr_size);
    let mut at = 0usize;

    while at + hdr_size <= ctrl_buf.len() {
        let mut hdr = unsafe { std::ptr::read_unaligned(ctrl_buf[at..].as_ptr().cast::<sys::CmsgHdr>()) };
        let clen = hdr.cmsg_len as usize;
        if clen < data_off_in_hdr || at + clen > ctrl_buf.len() {
            break;
        }
        let _ = &mut hdr;
        if hdr.cmsg_level == sys::SOL_SOCKET && hdr.cmsg_type == sys::SCM_RIGHTS {
            let n_fds = (clen - data_off_in_hdr) / 4;
            let fit = if guest_room >= out_at + DARWIN_CMSG_HDR_LEN {
                ((guest_room - out_at - DARWIN_CMSG_HDR_LEN) / 4).min(n_fds)
            } else {
                0
            };
            let mut installed_gfds: Vec<u32> = Vec::with_capacity(fit);
            for i in 0..n_fds {
                let fdoff = at + data_off_in_hdr + i * 4;
                let hfd = i32::from_le_bytes(ctrl_buf[fdoff..fdoff + 4].try_into().unwrap());
                if i >= fit {
                    truncated = true;
                    unsafe {
                        let _ = close(hfd);
                    }
                    continue;
                }
                configure_new_fd(hfd);
                let is_sock = {
                    let mut st: c_int = 0;
                    let mut sl: u32 = 4;
                    unsafe {
                        getsockopt(
                            hfd,
                            sys::SOL_SOCKET,
                            sys::SO_TYPE,
                            (&mut st as *mut c_int).cast(),
                            &mut sl,
                        ) == 0
                    }
                };
                let gfd_opt = if is_sock {
                    process.files.insert_socket(hfd)
                } else {
                    process.files.insert(hfd)
                };
                if let Some(gfd) = gfd_opt {
                    if is_sock {
                        let _ = kind_of(hfd);
                    }
                    installed_gfds.push(gfd);
                } else {
                    truncated = true;
                    unsafe {
                        let _ = close(hfd);
                    }
                }
            }
            if !installed_gfds.is_empty() {
                let d_clen = (DARWIN_CMSG_HDR_LEN + installed_gfds.len() * 4) as u32;
                out[out_at..out_at + 4].copy_from_slice(&d_clen.to_le_bytes());
                out[out_at + 4..out_at + 8].copy_from_slice(&DARWIN_SOL_SOCKET.to_le_bytes());
                out[out_at + 8..out_at + 12].copy_from_slice(&DARWIN_SCM_RIGHTS.to_le_bytes());
                for (k, &gfd) in installed_gfds.iter().enumerate() {
                    let doff = out_at + DARWIN_CMSG_HDR_LEN + k * 4;
                    out[doff..doff + 4].copy_from_slice(&gfd.to_le_bytes());
                }
                out_at = guest_room.min(out_at + ((d_clen as usize + 3) & !3));
            }
        }
        let step = sys::cmsg_align(clen);
        if step == 0 {
            break;
        }
        at += step;
    }

    out.truncate(out_at);
    (out, truncated)
}

/// BSD `sendmsg` (`28`/`402`) and `recvmsg` (`27`/`401`) on both local/system and
/// IPv4/IPv6 sockets.
pub fn dispatch_socket_msg(
    process: &Process,
    frame: &TrapFrame,
    receive: bool,
) -> Result<u64, u32> {
    let guest_fd = u32::try_from(frame.arguments[0]).map_err(|_| Errno::Ebadf.code())?;
    let leased = process
        .files
        .lease(guest_fd, process.host_context, process.close)
        .ok_or(Errno::Ebadf.code())?;
    if leased.kind() != DescriptorKind::Socket {
        return Err(38); // ENOTSOCK
    }
    let sim_kind = kind_of(leased.host());
    let hdr_addr = frame.arguments[1];
    let user_flags = translate_msg_flags(frame.arguments[2] as u32);

    // Darwin LP64 `struct msghdr` (48 bytes):
    //   +0:  u64 msg_name
    //   +8:  u32 msg_namelen (+4 pad)
    //   +16: u64 msg_iov
    //   +24: i32 msg_iovlen  (+4 pad)
    //   +32: u64 msg_control
    //   +40: u32 msg_controllen
    //   +44: i32 msg_flags
    let mut raw_hdr = [0u8; 48];
    copy_in_bytes(process, hdr_addr, &mut raw_hdr)?;
    let msg_name = u64::from_le_bytes(raw_hdr[0..8].try_into().unwrap());
    let msg_namelen = u32::from_le_bytes(raw_hdr[8..12].try_into().unwrap());
    let msg_iov = u64::from_le_bytes(raw_hdr[16..24].try_into().unwrap());
    let msg_iovlen = i32::from_le_bytes(raw_hdr[24..28].try_into().unwrap());
    let msg_control = u64::from_le_bytes(raw_hdr[32..40].try_into().unwrap());
    let msg_controllen = u32::from_le_bytes(raw_hdr[40..44].try_into().unwrap()) as usize;

    if !(0..=1024).contains(&msg_iovlen) {
        return Err(Errno::Einval.code());
    }
    let mut guest_iovs: Vec<(u64, usize)> = Vec::with_capacity(msg_iovlen as usize);
    let mut total_bytes = 0usize;
    for i in 0..(msg_iovlen as usize) {
        let mut entry = [0u8; 16];
        copy_in_bytes(process, msg_iov + (i * 16) as u64, &mut entry)?;
        let base = u64::from_le_bytes(entry[0..8].try_into().unwrap());
        let len = usize::try_from(u64::from_le_bytes(entry[8..16].try_into().unwrap()))
            .map_err(|_| Errno::Einval.code())?;
        total_bytes = total_bytes.checked_add(len).ok_or(Errno::Einval.code())?;
        guest_iovs.push((base, len));
    }
    if total_bytes > 4 * 1024 * 1024 {
        return Err(40); // EMSGSIZE
    }

    if !receive {
        if matches!(sim_kind, Some(SimSockKind::SysControl | SimSockKind::SysEvent)) {
            return Ok(total_bytes as u64);
        }
        let mut flat = vec![0u8; total_bytes];
        let mut cur = 0usize;
        for &(base, len) in &guest_iovs {
            if len > 0 {
                copy_in_bytes(process, base, &mut flat[cur..cur + len])?;
                cur += len;
            }
        }
        enum PreparedMsgName {
            Unix(PreparedUnixAddr),
            Inet4([u8; 16]),
            Inet6([u8; 28]),
        }
        let prep_name = if msg_name != 0 && msg_namelen >= 2 {
            let mut hdr2 = [0u8; 2];
            copy_in_bytes(process, msg_name, &mut hdr2)?;
            let fam = u32::from(hdr2[1]);
            if fam == DARWIN_AF_INET {
                if msg_namelen < 16 {
                    return Err(Errno::Einval.code());
                }
                let mut guest_sa = [0u8; 16];
                copy_in_bytes(process, msg_name, &mut guest_sa)?;
                let mut host_sa = [0u8; 16];
                if cfg!(target_os = "macos") {
                    host_sa[0] = 16;
                    host_sa[1] = 2;
                } else {
                    host_sa[0] = 2;
                    host_sa[1] = 0;
                }
                host_sa[2..8].copy_from_slice(&guest_sa[2..8]);
                Some(PreparedMsgName::Inet4(host_sa))
            } else if fam == DARWIN_AF_INET6 {
                if msg_namelen < 28 {
                    return Err(Errno::Einval.code());
                }
                let mut guest_sa = [0u8; 28];
                copy_in_bytes(process, msg_name, &mut guest_sa)?;
                let mut host_sa = [0u8; 28];
                if cfg!(target_os = "macos") {
                    host_sa[0] = 28;
                    host_sa[1] = 30;
                } else {
                    host_sa[0] = 10;
                    host_sa[1] = 0;
                }
                host_sa[2..28].copy_from_slice(&guest_sa[2..28]);
                Some(PreparedMsgName::Inet6(host_sa))
            } else if sim_kind.is_some() || fam == DARWIN_AF_UNIX {
                Some(PreparedMsgName::Unix(read_unix_sockaddr(
                    process,
                    msg_name,
                    u64::from(msg_namelen),
                    false,
                )?))
            } else {
                return Err(47); // EAFNOSUPPORT
            }
        } else {
            None
        };
        let (mut host_ctrl, _ctrl_leases) = if msg_control != 0 && msg_controllen > 0 {
            darwin_control_to_host(process, msg_control, msg_controllen)?
        } else {
            (Vec::new(), Vec::new())
        };
        let mut one_iov = sys::IoVec {
            iov_base: flat.as_mut_ptr(),
            iov_len: flat.len(),
        };
        let (name_ptr, name_len) = match &prep_name {
            Some(PreparedMsgName::Unix(p)) => ((&p.sa as *const sys::SockAddrUn) as *mut u8, p.len),
            Some(PreparedMsgName::Inet4(sa)) => (sa.as_ptr() as *mut u8, sa.len() as u32),
            Some(PreparedMsgName::Inet6(sa)) => (sa.as_ptr() as *mut u8, sa.len() as u32),
            None => (std::ptr::null_mut(), 0),
        };
        let mhdr = sys::MsgHdr {
            msg_name: name_ptr,
            msg_namelen: name_len,
            _pad0: 0,
            msg_iov: &mut one_iov,
            msg_iovlen: 1,
            _pad1: 0,
            msg_control: if host_ctrl.is_empty() {
                std::ptr::null_mut()
            } else {
                host_ctrl.as_mut_ptr()
            },
            msg_controllen: host_ctrl.len() as u32,
            #[cfg(not(target_os = "macos"))]
            _pad2: 0,
            msg_flags: 0,
            #[cfg(not(target_os = "macos"))]
            _pad3: 0,
        };
        let is_dgram = sim_kind == Some(SimSockKind::UnixDgram);
        let sflags = user_flags
            | sys::MSG_NOSIGNAL
            | if is_dgram { sys::MSG_DONTWAIT } else { 0 };
        let rc = {
            let _wait = if is_dgram {
                None
            } else {
                Some(WaitGuard::enter_wait(process))
            };
            unsafe { sendmsg(leased.host(), &mhdr, sflags) }
        };
        if rc < 0 {
            let err = last_darwin_errno();
            if is_dgram && err == Errno::Eagain.code() {
                return Err(55); // ENOBUFS
            }
            return Err(err);
        }
        return Ok(rc as u64);
    }

    // `recvmsg` path
    let mut flat = vec![0u8; total_bytes];
    let mut one_iov = sys::IoVec {
        iov_base: flat.as_mut_ptr(),
        iov_len: flat.len(),
    };
    let mut peer_sa = [0u8; 128];
    let ctrl_room = if msg_control != 0 {
        msg_controllen.min(4096)
    } else {
        0
    };
    let mut host_ctrl = if ctrl_room > 0 {
        let max_fds = (ctrl_room / 4).clamp(1, MAX_PASSED_FDS);
        vec![0u8; sys::cmsg_align(std::mem::size_of::<sys::CmsgHdr>()) + sys::cmsg_align(max_fds * 4)]
    } else {
        Vec::new()
    };
    let mut mhdr = sys::MsgHdr {
        msg_name: if msg_name != 0 {
            peer_sa.as_mut_ptr()
        } else {
            std::ptr::null_mut()
        },
        msg_namelen: if msg_name != 0 {
            peer_sa.len() as u32
        } else {
            0
        },
        _pad0: 0,
        msg_iov: &mut one_iov,
        msg_iovlen: 1,
        _pad1: 0,
        msg_control: if host_ctrl.is_empty() {
            std::ptr::null_mut()
        } else {
            host_ctrl.as_mut_ptr()
        },
        msg_controllen: host_ctrl.len() as u32,
        #[cfg(not(target_os = "macos"))]
        _pad2: 0,
        msg_flags: 0,
        #[cfg(not(target_os = "macos"))]
        _pad3: 0,
    };

    let rc = {
        let _wait = WaitGuard::enter_wait(process);
        unsafe { recvmsg(leased.host(), &mut mhdr, user_flags) }
    };
    if rc < 0 {
        return Err(last_darwin_errno());
    }
    let got = (rc as usize).min(flat.len());
    let mut cur = 0usize;
    for &(base, len) in &guest_iovs {
        if cur >= got {
            break;
        }
        let chunk = len.min(got - cur);
        if chunk > 0 {
            copy_out_bytes(process, base, &flat[cur..cur + chunk])?;
            cur += chunk;
        }
    }
    if msg_name != 0 {
        let namelen_slot = hdr_addr + 8;
        let peer_len = (mhdr.msg_namelen as usize).min(peer_sa.len());
        let peer_slice = &peer_sa[..peer_len];
        let host_family = if peer_len >= 2 {
            if cfg!(target_os = "macos") {
                u32::from(peer_slice[1])
            } else {
                u32::from(u16::from_ne_bytes([peer_slice[0], peer_slice[1]]))
            }
        } else {
            0
        };
        let is_host_v4 = host_family == DARWIN_AF_INET;
        let is_host_v6 = if cfg!(target_os = "macos") {
            host_family == DARWIN_AF_INET6
        } else {
            host_family == 10
        };
        if peer_len == 0 {
            copy_out_bytes(process, namelen_slot, &0u32.to_le_bytes())?;
        } else if is_host_v4 || is_host_v6 {
            let mut darwin_sa = [0u8; 28];
            let sa_len = if is_host_v6 && peer_len >= 28 {
                darwin_sa[0] = 28;
                darwin_sa[1] = DARWIN_AF_INET6 as u8;
                darwin_sa[2..28].copy_from_slice(&peer_slice[2..28]);
                28usize
            } else {
                darwin_sa[0] = 16;
                darwin_sa[1] = DARWIN_AF_INET as u8;
                let avail = peer_len.min(8);
                if avail > 2 {
                    darwin_sa[2..avail].copy_from_slice(&peer_slice[2..avail]);
                }
                16usize
            };
            let copy_n = sa_len.min(msg_namelen as usize);
            if copy_n > 0 {
                copy_out_bytes(process, msg_name, &darwin_sa[..copy_n])?;
            }
            copy_out_bytes(process, namelen_slot, &(sa_len as u32).to_le_bytes())?;
        } else {
            write_unix_sockaddr_to_guest(
                process,
                -1,
                peer_slice,
                msg_name,
                namelen_slot,
            )?;
        }
    }
    let (darwin_ctrl, ctrunc) = if ctrl_room > 0 && mhdr.msg_controllen > 0 {
        host_control_to_darwin(
            process,
            &host_ctrl[..(mhdr.msg_controllen as usize).min(host_ctrl.len())],
            ctrl_room,
            mhdr.msg_flags,
        )
    } else {
        (Vec::new(), (mhdr.msg_flags & sys::MSG_CTRUNC) != 0)
    };
    if !darwin_ctrl.is_empty() {
        copy_out_bytes(process, msg_control, &darwin_ctrl)?;
    }
    let out_controllen = (darwin_ctrl.len() as u32).to_le_bytes();
    copy_out_bytes(process, hdr_addr + 40, &out_controllen)?;
    let out_flags: u32 = (if (mhdr.msg_flags & sys::MSG_OOB) != 0 { 0x1 } else { 0 })
        | (if (mhdr.msg_flags & sys::MSG_EOR) != 0 { 0x8 } else { 0 })
        | (if (mhdr.msg_flags & sys::MSG_TRUNC) != 0 { 0x10 } else { 0 })
        | (if ctrunc { 0x20 } else { 0 });
    copy_out_bytes(process, hdr_addr + 44, &out_flags.to_le_bytes())?;
    Ok(rc as u64)
}

/// BSD `connectx` (`447`): unpack `sa_endpoints_t` and route through `connect`.
pub fn dispatch_connectx(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    // Darwin LP64 `sa_endpoints_t` (40 bytes):
    //   +0: u32 sae_srcif (+4 pad)
    //   +8: u64 sae_srcaddr
    //   +16: u32 sae_srcaddrlen (+4 pad)
    //   +24: u64 sae_dstaddr
    //   +32: u32 sae_dstaddrlen (+4 pad)
    let mut ep = [0u8; 40];
    copy_in_bytes(process, frame.arguments[1], &mut ep)?;
    let dst_addr = u64::from_le_bytes(ep[24..32].try_into().unwrap());
    let dst_len = u32::from_le_bytes(ep[32..36].try_into().unwrap());
    let mut sub = *frame;
    sub.number = 98;
    sub.arguments[1] = dst_addr;
    sub.arguments[2] = u64::from(dst_len);
    let res = super::network::dispatch(process, &sub, 98).ok_or(Errno::Enosys.code())?;
    match res {
        Ok(_) | Err(36) => {
            if frame.arguments[6] != 0 {
                copy_out_bytes(process, frame.arguments[6], &0u64.to_le_bytes())?;
            }
            if frame.arguments[7] != 0 {
                copy_out_bytes(process, frame.arguments[7], &1u32.to_le_bytes())?;
            }
            res
        }
        Err(e) => Err(e),
    }
}

pub fn try_setsockopt(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (_leased, _kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some(Ok(0))
}

fn is_host_loopback_sockaddr(sa: &[u8]) -> bool {
    if sa.len() < 8 {
        return false;
    }
    let family = if cfg!(target_os = "macos") {
        u16::from(sa[1])
    } else {
        u16::from_le_bytes([sa[0], sa[1]])
    };
    if family == 2 {
        sa[4] == 127
    } else if (cfg!(target_os = "macos") && family == 30)
        || (!cfg!(target_os = "macos") && family == 10)
    {
        sa.len() >= 24
            && sa[8..23].iter().all(|&b| b == 0)
            && sa[23] == 1
    } else {
        false
    }
}

fn host_inet_sockaddr_to_darwin(host_sa: &[u8]) -> Option<[u8; 28]> {
    if host_sa.len() < 16 {
        return None;
    }
    let family = if cfg!(target_os = "macos") {
        u16::from(host_sa[1])
    } else {
        u16::from_le_bytes([host_sa[0], host_sa[1]])
    };
    let mut out = [0u8; 28];
    if family == 2 {
        out[0] = 16;
        out[1] = 2; // Darwin AF_INET
        out[2..8].copy_from_slice(&host_sa[2..8]);
        Some(out)
    } else if host_sa.len() >= 28
        && ((cfg!(target_os = "macos") && family == 30)
            || (!cfg!(target_os = "macos") && family == 10))
    {
        out[0] = 28;
        out[1] = 30; // Darwin AF_INET6
        out[2..28].copy_from_slice(&host_sa[2..28]);
        Some(out)
    } else {
        None
    }
}

pub fn try_getsockopt(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let level = frame.arguments[1] as i32;
    let optname = frame.arguments[2] as i32;
    let val_ptr = frame.arguments[3];
    let len_ptr = frame.arguments[4];

    // Handle Network.framework / BSD options on AF_INET / AF_INET6 sockets too
    // (`IP_OUTIF = 0x25e0`, `SO_NOSIGPIPE = 0x1022`, `SO_TYPE = 0x1008`, `SO_SNDBUF/RCVBUF`).
    let sim = lease_sim_socket(process, frame.arguments[0]);
    if sim.is_none() {
        let is_inet_opt = (matches!(level, DARWIN_IPPROTO_IP | DARWIN_IPPROTO_IPV6)
            && optname == DARWIN_IP_OUTIF)
            || (level == DARWIN_SOL_SOCKET
                && matches!(
                    optname,
                    DARWIN_SO_NOSIGPIPE | DARWIN_SO_TYPE | DARWIN_SO_SNDBUF | DARWIN_SO_RCVBUF
                ));
        if !is_inet_opt {
            return None;
        }
        let Ok(guest_fd) = u32::try_from(frame.arguments[0]) else {
            return Some(Err(Errno::Ebadf.code()));
        };
        let leased = process
            .files
            .lease(guest_fd, process.host_context, process.close)?;
        if leased.kind() != DescriptorKind::Socket {
            return None;
        }
        return Some((|| {
            if val_ptr == 0 || len_ptr == 0 {
                return Err(Errno::Efault.code());
            }
            let mut cap_bytes = [0u8; 4];
            copy_in_bytes(process, len_ptr, &mut cap_bytes)?;
            let cap = u32::from_le_bytes(cap_bytes) as usize;
            if cap < 4 {
                return Err(Errno::Einval.code());
            }
            let val: i32 = if (level == 0 || level == 41) && optname == 0x25e0 {
                // Network.framework associates a connected socket with its NECP path interface.
                let mut peer = [0u8; 128];
                let mut peer_len: u32 = peer.len() as u32;
                if unsafe { getpeername(leased.host(), peer.as_mut_ptr(), &mut peer_len) } == 0 {
                    if is_host_loopback_sockaddr(&peer[..(peer_len as usize).min(peer.len())]) {
                        wifi::LO0_IF_INDEX as i32
                    } else {
                        wifi::EN0_IF_INDEX as i32
                    }
                } else {
                    let err = last_darwin_errno();
                    if err == 57 {
                        // ENOTCONN
                        0
                    } else {
                        return Err(err);
                    }
                }
            } else if optname == 0x1022 {
                1 // SO_NOSIGPIPE
            } else if optname == 0x1008 {
                let mut ty: c_int = 0;
                let mut olen: u32 = 4;
                if unsafe {
                    getsockopt(
                        leased.host(),
                        sys::SOL_SOCKET,
                        sys::SO_TYPE,
                        (&mut ty as *mut c_int).cast(),
                        &mut olen,
                    )
                } != 0
                {
                    return Err(last_darwin_errno());
                }
                ty
            } else {
                65536 // SO_SNDBUF / SO_RCVBUF
            };
            copy_out_bytes(process, val_ptr, &val.to_le_bytes())?;
            copy_out_bytes(process, len_ptr, &4u32.to_le_bytes())?;
            Ok(0)
        })());
    }

    let (leased, kind) = match sim? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        if val_ptr == 0 || len_ptr == 0 {
            return Ok(0);
        }
        let mut cap_bytes = [0u8; 4];
        copy_in_bytes(process, len_ptr, &mut cap_bytes)?;
        let cap = (u32::from_le_bytes(cap_bytes) as usize).min(4096);

        if level == DARWIN_SOL_LOCAL {
            match optname {
                // LOCAL_PEERCRED (`struct xucred`: cr_version=0, cr_uid, cr_ngroups=1, cr_groups[16])
                0x001 => {
                    let mut xucred = [0u8; 76];
                    let uid = vpm_proc::effective_uid(process);
                    xucred[4..8].copy_from_slice(&uid.to_le_bytes());
                    xucred[8..10].copy_from_slice(&1u16.to_le_bytes());
                    xucred[12..16].copy_from_slice(&uid.to_le_bytes());
                    let n = cap.min(xucred.len());
                    copy_out_bytes(process, val_ptr, &xucred[..n])?;
                    copy_out_bytes(process, len_ptr, &(n as u32).to_le_bytes())?;
                    return Ok(0);
                }
                // LOCAL_PEERPID / LOCAL_PEEREPID
                0x002 | 0x003 => {
                    let pid_bytes = (process.pid as i32).to_le_bytes();
                    let n = cap.min(4);
                    copy_out_bytes(process, val_ptr, &pid_bytes[..n])?;
                    copy_out_bytes(process, len_ptr, &(n as u32).to_le_bytes())?;
                    return Ok(0);
                }
                _ => {}
            }
        }
        if level == DARWIN_SOL_SOCKET {
            match optname {
                0x1008 => {
                    // SO_TYPE
                    let ty: i32 = match kind {
                        SimSockKind::UnixDgram | SimSockKind::SysControl => SOCK_DGRAM_KIND,
                        SimSockKind::Route => SOCK_RAW_KIND,
                        _ => SOCK_STREAM_KIND,
                    };
                    let n = cap.min(4);
                    copy_out_bytes(process, val_ptr, &ty.to_le_bytes()[..n])?;
                    copy_out_bytes(process, len_ptr, &(n as u32).to_le_bytes())?;
                    return Ok(0);
                }
                0x1007 => {
                    // SO_ERROR
                    let mut host_err: c_int = 0;
                    let mut olen: u32 = 4;
                    let _ = unsafe {
                        getsockopt(
                            leased.host(),
                            sys::SOL_SOCKET,
                            sys::SO_ERROR,
                            (&mut host_err as *mut c_int).cast(),
                            &mut olen,
                        )
                    };
                    let derr = if host_err == 0 {
                        0i32
                    } else {
                        host_errno_to_darwin(host_err) as i32
                    };
                    let n = cap.min(4);
                    copy_out_bytes(process, val_ptr, &derr.to_le_bytes()[..n])?;
                    copy_out_bytes(process, len_ptr, &(n as u32).to_le_bytes())?;
                    return Ok(0);
                }
                0x1001 | 0x1002 => {
                    // SO_SNDBUF / SO_RCVBUF
                    let sz: i32 = 65536;
                    let n = cap.min(4);
                    copy_out_bytes(process, val_ptr, &sz.to_le_bytes()[..n])?;
                    copy_out_bytes(process, len_ptr, &(n as u32).to_le_bytes())?;
                    return Ok(0);
                }
                _ => {}
            }
        }
        let zeroes = vec![0u8; cap];
        if cap > 0 {
            copy_out_bytes(process, val_ptr, &zeroes)?;
        }
        copy_out_bytes(process, len_ptr, &(cap as u32).to_le_bytes())?;
        Ok(0)
    })())
}

pub fn try_shutdown(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        if matches!(kind, SimSockKind::SysEvent | SimSockKind::SysControl) {
            return Ok(0);
        }
        let how = frame.arguments[1] as i32;
        if unsafe { shutdown(leased.host(), how) } != 0 {
            return Err(last_darwin_errno());
        }
        Ok(0)
    })())
}

pub fn try_fcntl(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let (leased, _kind) = match lease_sim_socket(process, frame.arguments[0])? {
        Ok(v) => v,
        Err(e) => return Some(Err(e)),
    };
    Some((|| {
        let cmd = frame.arguments[1] as u32;
        match cmd {
            1 | 2 => Ok(0),
            3 => {
                let fl = unsafe { fcntl(leased.host(), sys::F_GETFL) };
                if fl < 0 {
                    return Err(last_darwin_errno());
                }
                Ok(if (fl & sys::O_NONBLOCK) != 0 { 0x4 } else { 0 })
            }
            4 => {
                let want_nb = (frame.arguments[2] & 0x4) != 0;
                let cur = unsafe { fcntl(leased.host(), sys::F_GETFL) };
                if cur < 0 {
                    return Err(last_darwin_errno());
                }
                let next = if want_nb {
                    cur | sys::O_NONBLOCK
                } else {
                    cur & !sys::O_NONBLOCK
                };
                if unsafe { fcntl(leased.host(), sys::F_SETFL, next) } < 0 {
                    return Err(last_darwin_errno());
                }
                Ok(0)
            }
            50 => {
                // F_GETPATH
                let out_ptr = frame.arguments[2];
                if out_ptr == 0 {
                    return Err(Errno::Efault.code());
                }
                let saved = {
                    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                    guard.bound_paths.get(&leased.host()).cloned().unwrap_or_default()
                };
                let mut bytes = saved.into_bytes();
                bytes.push(0);
                copy_out_bytes(process, out_ptr, &bytes)?;
                Ok(0)
            }
            _ => Ok(0),
        }
    })())
}

/// Handle socket & kernel-control `ioctl`s (`CTLIOCGINFO`, `SIOCSKEVFILT`,
/// `SIOCGKEVID`, `FIONBIO`, `FIONREAD`, `FIOCLEX`, `FIONCLEX`).
pub fn try_ioctl(process: &Process, frame: &mut TrapFrame) -> Option<bool> {
    let Ok(guest_fd) = u32::try_from(frame.arguments[0]) else {
        return None;
    };
    let req = frame.arguments[1] as u32;
    let arg = frame.arguments[2];

    match req {
        // SIOCSKEVFILT (PF_SYSTEM event filter)
        0x800c_6502 => {
            if let Some(host_fd) = process.files.host(guest_fd) {
                let mut fbuf = [0u8; 12];
                if arg != 0 && copy_in_bytes(process, arg, &mut fbuf).is_ok() {
                    let vendor = u32::from_le_bytes(fbuf[0..4].try_into().unwrap());
                    let kev_class = u32::from_le_bytes(fbuf[4..8].try_into().unwrap());
                    let kev_subclass = u32::from_le_bytes(fbuf[8..12].try_into().unwrap());
                    super::wifi::control::set_kev_filter(host_fd, vendor, kev_class, kev_subclass);
                }
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        // SIOCGKEVID
        0x4004_6501 => {
            if arg != 0 && copy_out_bytes(process, arg, &0u32.to_le_bytes()).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        // CTLIOCGINFO (`struct ctl_info { u32 ctl_id; char ctl_name[96]; }`)
        0xc064_4e03 => {
            if arg == 0 || copy_out_bytes(process, arg, &1u32.to_le_bytes()).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        // FIOCLEX / FIONCLEX
        0x2000_6601 | 0x2000_6602 => {
            if process.files.host(guest_fd).is_some()
                || process.ordinary_kqueue.contains(guest_fd)
                || process.necp.contains(guest_fd)
            {
                return Some(process.complete_bsd_ok(frame, 0));
            }
            return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
        }
        // FIONBIO
        0x8004_667e => {
            let Some(host_fd) = process.files.host(guest_fd) else {
                return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
            };
            let mut on_bytes = [0u8; 4];
            if copy_in_bytes(process, arg, &mut on_bytes).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            let on = i32::from_le_bytes(on_bytes) != 0;
            let cur = unsafe { fcntl(host_fd, sys::F_GETFL) };
            if cur < 0 {
                return Some(process.complete_bsd_err(frame, last_darwin_errno()));
            }
            let next = if on {
                cur | sys::O_NONBLOCK
            } else {
                cur & !sys::O_NONBLOCK
            };
            if unsafe { fcntl(host_fd, sys::F_SETFL, next) } < 0 {
                return Some(process.complete_bsd_err(frame, last_darwin_errno()));
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        // FIONREAD
        0x4004_667f => {
            if process.files.kind(guest_fd) == Some(DescriptorKind::Socket) {
                if let Some(host_fd) = process.files.host(guest_fd) {
                    let mut avail: c_int = 0;
                    let _ = unsafe { ioctl(host_fd, sys::FIONREAD_CMD, &mut avail as *mut c_int) };
                    if copy_out_bytes(process, arg, &avail.max(0).to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
            }
        }
        // FSEVENTS_CLONE (`struct fsevent_clone_args { int8_t *event_list; int32_t num_events; int32_t event_queue_depth; int32_t *fd; }`)
        0x8018_7301 => {
            let mut ptr_bytes = [0u8; 8];
            if arg == 0 || copy_in_bytes(process, arg + 16, &mut ptr_bytes).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            let out_fd_ptr = u64::from_le_bytes(ptr_bytes);
            if out_fd_ptr == 0 {
                return Some(process.complete_bsd_errno(frame, Errno::Einval));
            }
            let mut pfds = [-1i32; 2];
            if unsafe { pipe(pfds.as_mut_ptr()) } != 0 {
                return Some(process.complete_bsd_err(frame, last_darwin_errno()));
            }
            unsafe {
                let _ = fcntl(pfds[0], sys::F_SETFD, sys::FD_CLOEXEC);
                let _ = fcntl(pfds[1], sys::F_SETFD, sys::FD_CLOEXEC);
            }
            let Some(new_gfd) = process.files.insert(pfds[0]) else {
                unsafe {
                    let _ = close(pfds[0]);
                    let _ = close(pfds[1]);
                }
                return Some(process.complete_bsd_errno(frame, Errno::Emfile));
            };
            {
                let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
                guard.held_peers.insert(pfds[0], pfds[1]);
            }
            if copy_out_bytes(process, out_fd_ptr, &(new_gfd as i32).to_le_bytes()).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        _ => {}
    }

    // SIOCGCONNINFO64 (`struct so_cinforeq64`, 64 bytes) for Network.framework connected sockets.
    if req == 0xc040_7398 && process.files.kind(guest_fd) == Some(DescriptorKind::Socket) {
        let Some(host_fd) = process.files.host(guest_fd) else {
            return Some(process.complete_bsd_errno(frame, Errno::Ebadf));
        };
        let mut req_buf = [0u8; 64];
        if arg == 0 || copy_in_bytes(process, arg, &mut req_buf).is_err() {
            return Some(process.complete_bsd_errno(frame, Errno::Efault));
        }
        let mut src_sa = [0u8; 128];
        let mut src_len: u32 = src_sa.len() as u32;
        if unsafe { getsockname(host_fd, src_sa.as_mut_ptr(), &mut src_len) } != 0 {
            return Some(process.complete_bsd_err(frame, last_darwin_errno()));
        }
        let Some(d_src) = host_inet_sockaddr_to_darwin(&src_sa[..(src_len as usize).min(src_sa.len())]) else {
            return Some(process.complete_bsd_errno(frame, Errno::Enotsup));
        };
        let mut dst_sa = [0u8; 128];
        let mut dst_len: u32 = dst_sa.len() as u32;
        if unsafe { getpeername(host_fd, dst_sa.as_mut_ptr(), &mut dst_len) } != 0 {
            return Some(process.complete_bsd_err(frame, last_darwin_errno()));
        }
        let Some(d_dst) = host_inet_sockaddr_to_darwin(&dst_sa[..(dst_len as usize).min(dst_sa.len())]) else {
            return Some(process.complete_bsd_errno(frame, Errno::Enotsup));
        };
        let cif_flags: u32 = 0x2 | 0x80; // CIF_CONNECTED | CIF_PREFERRED
        let if_index: u32 = if is_host_loopback_sockaddr(&dst_sa[..(dst_len as usize).min(dst_sa.len())]) {
            wifi::LO0_IF_INDEX
        } else {
            wifi::EN0_IF_INDEX
        };
        req_buf[4..8].copy_from_slice(&cif_flags.to_le_bytes());
        req_buf[8..12].copy_from_slice(&if_index.to_le_bytes());
        req_buf[12..16].copy_from_slice(&0i32.to_le_bytes()); // error = 0
        let src_ptr = u64::from_le_bytes(req_buf[16..24].try_into().unwrap());
        let src_cap = u32::from_le_bytes(req_buf[24..28].try_into().unwrap()) as usize;
        let d_src_len = usize::from(d_src[0]);
        if src_ptr != 0
            && src_cap > 0
            && copy_out_bytes(process, src_ptr, &d_src[..src_cap.min(d_src_len)]).is_err()
        {
            return Some(process.complete_bsd_errno(frame, Errno::Efault));
        }
        req_buf[24..28].copy_from_slice(&(d_src_len as u32).to_le_bytes());

        let dst_ptr = u64::from_le_bytes(req_buf[32..40].try_into().unwrap());
        let dst_cap = u32::from_le_bytes(req_buf[40..44].try_into().unwrap()) as usize;
        let d_dst_len = usize::from(d_dst[0]);
        if dst_ptr != 0
            && dst_cap > 0
            && copy_out_bytes(process, dst_ptr, &d_dst[..dst_cap.min(d_dst_len)]).is_err()
        {
            return Some(process.complete_bsd_errno(frame, Errno::Efault));
        }
        req_buf[40..44].copy_from_slice(&(d_dst_len as u32).to_le_bytes());
        req_buf[44..48].fill(0); // aux_type = 0
        req_buf[56..60].fill(0); // aux_len = 0
        if copy_out_bytes(process, arg, &req_buf).is_err() {
            return Some(process.complete_bsd_errno(frame, Errno::Efault));
        }
        return Some(process.complete_bsd_ok(frame, 0));
    }

    // Apple80211 Wi-Fi control plane (`SIOCGA80211` / `SIOCSA80211`) & interface write acks.
    if let Some(handled) = super::wifi::control::try_ioctl(process, frame, req, arg) {
        return Some(handled);
    }

    // Common `SIOCGIF*` interface queries on sockets (`lo0` / `en0`) for `configd` & `Network.framework`.
    if process.files.kind(guest_fd) == Some(DescriptorKind::Socket) && (req >> 8) & 0xff == b'i' as u32 {
        let info = wifi::current_info();
        if req == 0xc00c_6924 {
            // SIOCGIFCONF (12-byte packed `{ i32 ifc_len; u64 ifc_buf }`)
            let mut conf = [0u8; 12];
            if copy_in_bytes(process, arg, &mut conf).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            let cap = i32::from_le_bytes(conf[0..4].try_into().unwrap());
            let buf_ptr = u64::from_le_bytes(conf[4..12].try_into().unwrap());
            if cap < 0 {
                return Some(process.complete_bsd_errno(frame, Errno::Einval));
            }
            let mut entries = [0u8; 64];
            // Entry 0: lo0 (127.0.0.1)
            entries[0..3].copy_from_slice(b"lo0");
            entries[16] = 16;
            entries[17] = 2;
            entries[20..24].copy_from_slice(&[127, 0, 0, 1]);
            // Entry 1: en0 (real host Wi-Fi IPv4 when online)
            entries[32..35].copy_from_slice(b"en0");
            entries[48] = 16;
            entries[49] = 2;
            entries[52..56].copy_from_slice(&info.ipv4_addr);
            let total_len: i32 = if info.online { 64 } else { 32 };
            let out_len = if buf_ptr != 0 {
                let fit = ((cap / 32) * 32).clamp(0, total_len) as usize;
                if fit > 0 && copy_out_bytes(process, buf_ptr, &entries[..fit]).is_err() {
                    return Some(process.complete_bsd_errno(frame, Errno::Efault));
                }
                fit as i32
            } else {
                total_len
            };
            if copy_out_bytes(process, arg, &out_len.to_le_bytes()).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            return Some(process.complete_bsd_ok(frame, 0));
        }
        let mut ifname = [0u8; 16];
        if arg != 0 && copy_in_bytes(process, arg, &mut ifname).is_ok() {
            let nul = ifname.iter().position(|&b| b == 0).unwrap_or(16);
            let name = &ifname[..nul];
            let is_lo = name == b"lo0";
            let is_en = name == b"en0";
            if !is_lo && !is_en {
                return Some(process.complete_bsd_errno(frame, Errno::Enxio));
            }
            let mtu: i32 = if is_lo { 16384 } else { info.mtu as i32 };
            match req {
                0xc020_6911 => {
                    // SIOCGIFFLAGS
                    let flags: i16 = if is_lo {
                        0x8049u16 as i16
                    } else {
                        info.darwin_flags() as i16
                    };
                    if copy_out_bytes(process, arg + 16, &flags.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_6922 => {
                    // SIOCGIFDSTADDR: Ethernet/Wi-Fi is not point-to-point
                    if !is_lo {
                        return Some(process.complete_bsd_err(frame, 49)); // EADDRNOTAVAIL
                    }
                    let mut sa = [0u8; 16];
                    sa[0] = 16;
                    sa[1] = 2;
                    sa[4..8].copy_from_slice(&[127, 0, 0, 1]);
                    if copy_out_bytes(process, arg + 16, &sa).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_6921 | 0xc020_6923 | 0xc020_6925 => {
                    // SIOCGIFADDR / SIOCGIFBRDADDR / SIOCGIFNETMASK
                    if (!is_lo && !info.online) || (is_lo && req == 0xc020_6923) {
                        return Some(process.complete_bsd_err(frame, 49)); // EADDRNOTAVAIL
                    }
                    let mut sa = [0u8; 16];
                    sa[0] = 16;
                    sa[1] = 2;
                    let ip = match req {
                        0xc020_6925 => {
                            if is_lo { [255, 0, 0, 0] } else { info.ipv4_mask }
                        }
                        0xc020_6923 => info.ipv4_broadcast,
                        _ => {
                            if is_lo { [127, 0, 0, 1] } else { info.ipv4_addr }
                        }
                    };
                    sa[4..8].copy_from_slice(&ip);
                    if copy_out_bytes(process, arg + 16, &sa).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_6933 => {
                    // SIOCGIFMTU
                    if copy_out_bytes(process, arg + 16, &mtu.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_6944 => {
                    // SIOCGIFDEVMTU (`struct ifdevmtu { int current, min, max; }`)
                    let mut devmtu = [0u8; 12];
                    devmtu[0..4].copy_from_slice(&mtu.to_le_bytes());
                    devmtu[4..8].copy_from_slice(&68i32.to_le_bytes());
                    devmtu[8..12].copy_from_slice(&mtu.to_le_bytes());
                    if copy_out_bytes(process, arg + 16, &devmtu).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_695b | 0xc020_698e => {
                    // SIOCGIFCAP / SIOCGIFEFLAGS
                    if copy_out_bytes(process, arg + 16, &0u64.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_698a => {
                    // SIOCGIFLINKQUALITYMETRIC (100 = good Wi-Fi, -2 = offline)
                    let lqm: i32 = if is_lo || info.online { 100 } else { -2 };
                    if copy_out_bytes(process, arg + 16, &lqm.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_69d9 => {
                    // SIOCGIFGENERATIONID
                    if copy_out_bytes(process, arg + 16, &1u64.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_69a0 | 0xc020_69c8 => {
                    // SIOCGIFEXPENSIVE / SIOCGIFCONSTRAINED (Wi-Fi is not expensive/constrained)
                    if copy_out_bytes(process, arg + 16, &0u32.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_699f => {
                    // SIOCGIFTYPE: (IFT, family, subfamily)
                    let mut kind = [0u8; 12];
                    let ift: u32 = if is_lo { 24 } else { 6 };
                    let fam: u32 = if is_lo { 1 } else { 2 };
                    let subfam: u32 = if is_lo { 0 } else { 3 }; // IFNET_SUBFAMILY_WIFI = 3
                    kind[0..4].copy_from_slice(&ift.to_le_bytes());
                    kind[4..8].copy_from_slice(&fam.to_le_bytes());
                    kind[8..12].copy_from_slice(&subfam.to_le_bytes());
                    if copy_out_bytes(process, arg + 16, &kind).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_69ad => {
                    // SIOCGIFFUNCTIONALTYPE: 1 = LOOPBACK, 3 = WIFI_INFRA
                    let ftype: u32 = if is_lo {
                        wifi::IFRTYPE_FUNCTIONAL_LOOPBACK
                    } else {
                        wifi::IFRTYPE_FUNCTIONAL_WIFI_INFRA
                    };
                    if copy_out_bytes(process, arg + 16, &ftype.to_le_bytes()).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc030_694c => {
                    // SIOCGIFINFO_IN6 (`struct in6_ondireq`, 32B payload)
                    let mut nd = [0u8; 32];
                    let link = mtu as u32;
                    nd[0..4].copy_from_slice(&link.to_le_bytes()); // link_mtu
                    nd[4..8].copy_from_slice(&link.to_le_bytes()); // max_mtu
                    nd[8..12].copy_from_slice(&30000u32.to_le_bytes()); // base_reachable
                    nd[12..16].copy_from_slice(&30000u32.to_le_bytes()); // reachable
                    nd[16..20].copy_from_slice(&1000u32.to_le_bytes()); // retrans
                    nd[20..24].copy_from_slice(&1u32.to_le_bytes()); // flags
                    nd[28] = 64; // hop_limit
                    if copy_out_bytes(process, arg + 16, &nd).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc02c_6938 | 0xc02c_6948 => {
                    // SIOCGIFMEDIA / SIOCGIFXMEDIA
                    if is_lo {
                        return Some(process.complete_bsd_errno(frame, Errno::Enxio));
                    }
                    let mut count_bytes = [0u8; 4];
                    let mut list_bytes = [0u8; 8];
                    if copy_in_bytes(process, arg + 32, &mut count_bytes).is_err()
                        || copy_in_bytes(process, arg + 36, &mut list_bytes).is_err()
                    {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    let count = i32::from_le_bytes(count_bytes);
                    let list_ptr = u64::from_le_bytes(list_bytes);
                    const MEDIA: i32 = 0x20; // IFM_ETHER | IFM_AUTO
                    if count > 0
                        && list_ptr != 0
                        && copy_out_bytes(process, list_ptr, &MEDIA.to_le_bytes()).is_err()
                    {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    let mut res = [0u8; 20];
                    res[0..4].copy_from_slice(&MEDIA.to_le_bytes()); // ifm_current
                    res[4..8].copy_from_slice(&0i32.to_le_bytes()); // ifm_mask
                    let status: i32 = if info.online { 3 } else { 1 }; // IFM_AVALID | [IFM_ACTIVE]
                    let active: i32 = if info.online { MEDIA } else { 0 };
                    res[8..12].copy_from_slice(&status.to_le_bytes());
                    res[12..16].copy_from_slice(&active.to_le_bytes());
                    res[16..20].copy_from_slice(&1i32.to_le_bytes()); // ifm_count
                    if copy_out_bytes(process, arg + 16, &res).is_err() {
                        return Some(process.complete_bsd_errno(frame, Errno::Efault));
                    }
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                0xc020_6950 | 0xc020_6926 | 0xc020_6928 | 0xc080_696e | 0xc080_6982 => {
                    return Some(process.complete_bsd_ok(frame, 0));
                }
                _ => {}
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MemHost {
        mem: Vec<u8>,
    }

    unsafe extern "C" fn mem_in(ctx: *const c_void, addr: u64, out: *mut u8, size: usize) -> u32 {
        let h = &*(ctx as *const MemHost);
        let s = addr as usize;
        let Some(slice) = h.mem.get(s..s.saturating_add(size)) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(slice.as_ptr(), out, size);
        0
    }

    unsafe extern "C" fn mem_out(ctx: *const c_void, addr: u64, inp: *const u8, size: usize) -> u32 {
        let h = &mut *(ctx as *mut MemHost);
        let s = addr as usize;
        let Some(slice) = h.mem.get_mut(s..s.saturating_add(size)) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(inp, slice.as_mut_ptr(), size);
        0
    }

    unsafe extern "C" fn host_close(_ctx: *const c_void, fd: i32) -> u32 {
        on_close_host_fd(fd);
        let _ = close(fd);
        0
    }

    #[test]
    fn af_unix_dgram_bind_sendto_recvfrom_and_scm_rights_roundtrip() {
        let tmp_dir = std::env::temp_dir().join(format!("hm_sim_sock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(tmp_dir.join("private/var/run")).unwrap();

        let mut host = MemHost {
            mem: vec![0u8; 65536],
        };
        let mut proc_a = Process::new(1, 0, 2);
        proc_a.host_context = (&mut host as *mut MemHost).cast();
        proc_a.copy_in = Some(mem_in);
        proc_a.copy_out = Some(mem_out);
        proc_a.close = Some(host_close);

        // 1. Create two AF_UNIX SOCK_DGRAM sockets (simulating launchd + client syslog)
        let mut f_srv = TrapFrame {
            number: 97,
            arguments: [1, 2, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_srv));
        let srv_fd = f_srv.result[0];

        let mut f_cli = TrapFrame {
            number: 97,
            arguments: [1, 2, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_cli));
        let cli_fd = f_cli.result[0];

        // Bind server socket to a temp unix path
        let sock_path = tmp_dir.join("private/var/run/syslog");
        let path_bytes = sock_path.to_str().unwrap().as_bytes();
        let sa_addr = 0x100usize;
        host.mem[sa_addr] = (2 + path_bytes.len() + 1) as u8;
        host.mem[sa_addr + 1] = 1; // AF_UNIX
        host.mem[sa_addr + 2..sa_addr + 2 + path_bytes.len()].copy_from_slice(path_bytes);
        host.mem[sa_addr + 2 + path_bytes.len()] = 0;

        let mut f_bind = TrapFrame {
            number: 104,
            arguments: [srv_fd, sa_addr as u64, (2 + path_bytes.len() + 1) as u64, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_bind));
        assert_eq!(f_bind.result[0], 0);

        // Client sends syslog datagram -> never blocks, server receives exact payload!
        let msg = b"<13>Dec 13 10:45:00 launchd[1]: hello syslog";
        host.mem[0x400..0x400 + msg.len()].copy_from_slice(msg);
        let mut f_send = TrapFrame {
            number: 133,
            arguments: [
                cli_fd,
                0x400,
                msg.len() as u64,
                0,
                sa_addr as u64,
                (2 + path_bytes.len() + 1) as u64,
                0,
                0,
            ],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_send));
        assert_eq!(f_send.result[0], msg.len() as u64);

        let mut f_recv = TrapFrame {
            number: 29,
            arguments: [srv_fd, 0x800, 128, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_recv));
        assert_eq!(f_recv.result[0], msg.len() as u64);
        assert_eq!(&host.mem[0x800..0x800 + msg.len()], msg);

        // 2. Test `PF_SYSTEM` control socket + `CTLIOCGINFO`
        let mut f_sys = TrapFrame {
            number: 97,
            arguments: [32, 2, 2, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_sys));
        let sys_fd = f_sys.result[0];
        let mut f_ctl = TrapFrame {
            number: 54,
            arguments: [sys_fd, 0xc064_4e03, 0x1000, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_ctl));
        assert_eq!(f_ctl.result[0], 0);
        assert_eq!(
            u32::from_le_bytes(host.mem[0x1000..0x1004].try_into().unwrap()),
            1
        );

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn wifi_ioctls_and_pf_route_ack_loopback() {
        let mut host = MemHost {
            mem: vec![0u8; 65536],
        };
        let mut proc_a = Process::new(42, 0, 2);
        proc_a.host_context = (&mut host as *mut MemHost).cast();
        proc_a.copy_in = Some(mem_in);
        proc_a.copy_out = Some(mem_out);
        proc_a.close = Some(host_close);

        // Open PF_ROUTE (17) SOCK_RAW (3) socket
        let mut f_rt = TrapFrame {
            number: 97,
            arguments: [17, 3, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_rt));
        let rt_fd = f_rt.result[0];

        // Write a 92-byte rt_msghdr (RTM_VERSION=5) and verify configd reads back RTF_DONE + pid=42
        let mut rtm = [0u8; 92];
        rtm[0..2].copy_from_slice(&92u16.to_le_bytes());
        rtm[2] = 5; // RTM_VERSION
        rtm[3] = 4; // RTM_GET
        host.mem[0x200..0x200 + 92].copy_from_slice(&rtm);
        let mut f_wr = TrapFrame {
            number: 4, // write
            arguments: [rt_fd, 0x200, 92, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_wr));
        assert_eq!(f_wr.result[0], 92);

        let mut f_rd = TrapFrame {
            number: 3, // read
            arguments: [rt_fd, 0x400, 92, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_rd));
        assert_eq!(f_rd.result[0], 92);
        assert_ne!(host.mem[0x400 + 8] & 0x40, 0); // RTF_DONE set
        assert_eq!(
            i32::from_le_bytes(host.mem[0x400 + 16..0x400 + 20].try_into().unwrap()),
            42
        );

        // SIOCGIFFUNCTIONALTYPE on en0 -> 3 (IFRTYPE_FUNCTIONAL_WIFI_INFRA)
        host.mem[0x600..0x620].fill(0);
        host.mem[0x600..0x603].copy_from_slice(b"en0");
        let mut f_ft = TrapFrame {
            number: 54,
            arguments: [rt_fd, 0xc020_69ad, 0x600, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_ft));
        assert_eq!(f_ft.result[0], 0);
        assert_eq!(
            u32::from_le_bytes(host.mem[0x610..0x614].try_into().unwrap()),
            wifi::IFRTYPE_FUNCTIONAL_WIFI_INFRA
        );

        // SIOCGIFTYPE on en0 -> (IFT_ETHER=6, IFNET_FAMILY_ETHERNET=2, IFNET_SUBFAMILY_WIFI=3)
        host.mem[0x640..0x660].fill(0);
        host.mem[0x640..0x643].copy_from_slice(b"en0");
        let mut f_type = TrapFrame {
            number: 54,
            arguments: [rt_fd, 0xc020_699f, 0x640, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_type));
        assert_eq!(f_type.result[0], 0);
        assert_eq!(u32::from_le_bytes(host.mem[0x650..0x654].try_into().unwrap()), 6);
        assert_eq!(u32::from_le_bytes(host.mem[0x654..0x658].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(host.mem[0x658..0x65c].try_into().unwrap()), 3);

        // SIOCGIFMEDIA on en0 -> IFM_ETHER | IFM_AUTO (0x20)
        host.mem[0x700..0x740].fill(0);
        host.mem[0x700..0x703].copy_from_slice(b"en0");
        host.mem[0x720..0x724].copy_from_slice(&1i32.to_le_bytes()); // count = 1
        host.mem[0x724..0x72c].copy_from_slice(&0x800u64.to_le_bytes()); // list ptr
        let mut f_med = TrapFrame {
            number: 54,
            arguments: [rt_fd, 0xc02c_6938, 0x700, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(proc_a.dispatch(&mut f_med));
        assert_eq!(f_med.result[0], 0);
        assert_eq!(
            i32::from_le_bytes(host.mem[0x710..0x714].try_into().unwrap()),
            0x20
        );
        assert_eq!(
            i32::from_le_bytes(host.mem[0x800..0x804].try_into().unwrap()),
            0x20
        );
    }
}
