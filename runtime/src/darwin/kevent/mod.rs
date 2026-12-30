//! Process workqueue user events and bounded asynchronous workloop requests.
//!
//! The dispatch manager's EVFILT_USER state is separate from workloop event
//! snapshots. Native workers lease real registered events while the execution
//! gate serializes guest/pager access. Ordinary file kqueues, direct Mach
//! message receipt and full ownership/QoS inheritance remain unsupported.

use super::ordinary_kqueue::{
    clock_now, next_repeating_deadline, scale_interval, NOTE_ABSOLUTE, NOTE_MACHTIME,
    NOTE_MACH_CONTINUOUS_TIME,
};
use super::{threads, workloop_sync, CopyIn, CopyOut, Process, TrapFrame};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

mod apply;
mod dispatch;
mod ffi;
mod machport;
mod manager_timer;
#[cfg(test)]
mod tests;

pub(super) use dispatch::{id, qos};
#[allow(unused_imports)]
pub use ffi::{
    hm_process_finish_manager, hm_process_finish_timer, hm_process_finish_workloop,
    hm_process_next_machport_workloop, hm_process_next_manager_event,
    hm_process_pop_machport_event, hm_process_pop_machport_event_with_data,
    hm_process_pop_manager_event, hm_process_pop_manager_event_with_data,
    hm_process_pop_workloop_event, hm_process_wait_workqueue, hm_process_wake_workqueue,
    hm_process_workqueue_epoch,
};

const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
const ENOENT: u32 = 2;
const EINPROGRESS: u32 = 36;
const ENOTSUP: u32 = 45;

const KEVENT_FLAG_IMMEDIATE: u32 = 0x0001;
const KEVENT_FLAG_ERROR_EVENTS: u32 = 0x0002;
const KEVENT_FLAG_STACK_EVENTS: u32 = 0x0004;
const KEVENT_FLAG_STACK_DATA: u32 = 0x0008;
const KEVENT_FLAG_WORKQ: u32 = 0x0020;
const KEVENT_FLAG_DYNAMIC_KQUEUE: u32 = 0x0100;
const KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST: u32 = 0x0200;
const KEVENT_FLAG_WORKLOOP: u32 = 0x0400;
const KEVENT_FLAG_WORKLOOP_NO_WQ_THREAD: u32 = 0x0800;
const KEVENT_FLAG_PARKING: u32 = 0x0002_0000;
const KEVENT_FLAG_USER: u32 = KEVENT_FLAG_IMMEDIATE
    | KEVENT_FLAG_ERROR_EVENTS
    | KEVENT_FLAG_STACK_EVENTS
    | KEVENT_FLAG_STACK_DATA
    | KEVENT_FLAG_WORKQ;
const KEVENT_FLAG_WORKLOOP_ALLOWED: u32 = KEVENT_FLAG_WORKLOOP
    | KEVENT_FLAG_DYNAMIC_KQUEUE
    | KEVENT_FLAG_DYNAMIC_KQ_MUST_EXIST
    | KEVENT_FLAG_WORKLOOP_NO_WQ_THREAD
    | KEVENT_FLAG_PARKING;

const EV_ADD: u16 = 0x0001;
const EV_DELETE: u16 = 0x0002;
const EV_ENABLE: u16 = 0x0004;
const EV_DISABLE: u16 = 0x0008;
const EV_RECEIPT: u16 = 0x0040;
const EV_ONESHOT: u16 = 0x0010;
const EV_EOF: u16 = 0x8000;
const EV_DISPATCH: u16 = 0x0080;
const EV_UDATA_SPECIFIC: u16 = 0x0100;
const EV_DISPATCH2: u16 = EV_DISPATCH | EV_UDATA_SPECIFIC;
const EV_VANISHED: u16 = 0x0200;
const EV_ERROR: u16 = 0x4000;
const REG_DEFER_DELETE: u32 = 0x0001_0000;

const NOTE_WL_THREAD_REQUEST: u32 = 0x0000_0001;
const NOTE_WL_SYNC_WAIT: u32 = 0x0000_0004;
const NOTE_WL_SYNC_WAKE: u32 = 0x0000_0008;
const NOTE_WL_SYNC_IPC: u32 = 0x8000_0000;
const NOTE_WL_COMMANDS_MASK: u32 = 0x8000_000f;
const NOTE_WL_UPDATE_QOS: u32 = 0x0000_0010;
const NOTE_WL_END_OWNERSHIP: u32 = 0x0000_0020;
const NOTE_WL_DISCOVER_OWNER: u32 = 0x0000_0080;
const NOTE_WL_IGNORE_ESTALE: u32 = 0x0000_0100;
const NOTE_WL_DISCOVER_INTERMEDIATE: u32 = 0x0000_0200;

const EVFILT_READ: i16 = -1;
const EVFILT_WRITE: i16 = -2;
const EVFILT_VNODE: i16 = -4;
const EVFILT_PROC: i16 = -5;
const EVFILT_SIGNAL: i16 = -6;
const EVFILT_TIMER: i16 = -7;
const EVFILT_MACHPORT: i16 = -8;
const EVFILT_FS: i16 = -9;
const EVFILT_USER: i16 = -10;
const EVFILT_SOCK: i16 = -13;
const EVFILT_EXCEPT: i16 = -13;
const EVFILT_MEMORYSTATUS: i16 = -14;
const EVFILT_WORKLOOP: i16 = -17;
const NOTE_CONNRESET: u32 = 0x0000_0001;
const NOTE_READCLOSED: u32 = 0x0000_0002;
const NOTE_CONNECTED: u32 = 0x0000_0800;
const NOTE_DISCONNECTED: u32 = 0x0000_1000;
const NOTE_TRIGGER: u32 = 0x0100_0000;
const NOTE_FFAND: u32 = 0x4000_0000;
const NOTE_FFOR: u32 = 0x8000_0000;
const NOTE_FFCOPY: u32 = 0xc000_0000;
const NOTE_FFCTRLMASK: u32 = 0xc000_0000;
const NOTE_FFLAGSMASK: u32 = 0x00ff_ffff;

const TIMER_USED: u32 = 1;
const TIMER_ENABLED: u32 = 2;
const TIMER_ONESHOT: u32 = 4;

const LEASED: u64 = 1 << 63;
const REDRIVE: u64 = 1 << 62;
const IDENT_MASK: u64 = REDRIVE - 1;
const KEVENT_QOS_SIZE: usize = 72;
const MAX_CHANGES: i32 = 64;
const MAX_EVENTS: i32 = 64;
const WORKLOOP_CAPACITY: usize = 2048;
const MACHPORT_CAPACITY: usize = 2048;
const TIMER_CAPACITY: usize = 512;

struct WorkTimer {
    state: AtomicU32,
    ident: AtomicU64,
    flags: AtomicU32,
    fflags: AtomicU32,
    interval_ns: AtomicU64,
    deadline_ns: AtomicU64,
    raw: [AtomicU64; 9],
}

impl Default for WorkTimer {
    fn default() -> Self {
        Self {
            state: AtomicU32::new(0),
            ident: AtomicU64::new(0),
            flags: AtomicU32::new(0),
            fflags: AtomicU32::new(0),
            interval_ns: AtomicU64::new(0),
            deadline_ns: AtomicU64::new(0),
            raw: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

struct MachportRegistration {
    workloop: AtomicU64,
    ident: AtomicU64,
    flags: AtomicU32,
    ready: AtomicBool,
    event: [AtomicU64; 9],
}

impl Default for MachportRegistration {
    fn default() -> Self {
        Self {
            workloop: AtomicU64::new(0),
            ident: AtomicU64::new(0),
            flags: AtomicU32::new(0),
            ready: AtomicBool::new(false),
            event: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }
}

#[inline]
fn udata_matches(raw_event: &[u8; KEVENT_QOS_SIZE], note: UserNote) -> bool {
    let reg_flags = u16::from_le_bytes(raw_event[10..12].try_into().unwrap());
    if (note.flags & EV_UDATA_SPECIFIC) != 0 || (reg_flags & EV_UDATA_SPECIFIC) != 0 {
        read_u64(raw_event, 16) == note.udata
    } else {
        true
    }
}

struct PtyReadReg {
    workloop: u64,
    ident: u64,
    raw_event: [u8; KEVENT_QOS_SIZE],
    enabled: bool,
    defer_delete: bool,
    fired_fflags: u32,
}

struct ProcWatchReg {
    workloop: u64,
    ident: u32,
    fflags: u32,
    identity: Option<crate::darwin::vpm_proc::ProcWatchIdentity>,
    seen_execs: u32,
    seen_forks: u32,
    delivered_exit: bool,
    raw_event: [u8; KEVENT_QOS_SIZE],
    enabled: bool,
    defer_delete: bool,
}

struct SignalWatchReg {
    workloop: u64,
    signo: u32,
    raw_event: [u8; KEVENT_QOS_SIZE],
    enabled: bool,
    defer_delete: bool,
    pending_count: u64,
}

#[repr(C)]
pub struct StateTables {
    sync: workloop_sync::State,
    workloop_lock: std::sync::Mutex<()>,
    workloop_hwm: AtomicUsize,
    machport_hwm: AtomicUsize,
    machport_lease_hwm: AtomicUsize,
    timer_hwm: AtomicUsize,
    pub(super) workloop_requests: [AtomicU64; WORKLOOP_CAPACITY],
    // Protected by workloop_lock. A reissue can repeat both ident and event bytes.
    workloop_generations: [AtomicU64; WORKLOOP_CAPACITY],
    workloop_events: [[AtomicU64; 9]; WORKLOOP_CAPACITY],
    machports: [MachportRegistration; MACHPORT_CAPACITY],
    machport_leases: [AtomicU64; MACHPORT_CAPACITY],
    timers: [WorkTimer; TIMER_CAPACITY],
    pty_reads: std::sync::Mutex<Vec<PtyReadReg>>,
    proc_watches: std::sync::Mutex<Vec<ProcWatchReg>>,
    signal_watches: std::sync::Mutex<Vec<SignalWatchReg>>,
    manager_event: [AtomicU64; 9],
    manager_leased: AtomicBool,
    manager_epoch: AtomicU64,
    manager_lease_epoch: AtomicU64,
    pub(super) present: AtomicBool,
    pub(super) enabled: AtomicBool,
    pub(super) pending: AtomicBool,
    pub(super) user_triggered: AtomicBool,
    pub(super) clear: AtomicBool,
    pub(super) ident: AtomicU64,
    pub(super) udata: AtomicU64,
    pub(super) fflags: AtomicU32,
    pub(super) data: AtomicU64,
}

pub struct State {
    tables: Box<StateTables>,
    wake_mu: std::sync::Mutex<u64>,
    wake_cv: std::sync::Condvar,
}

impl State {
    #[inline]
    pub(crate) fn wake_workers(&self) {
        let mut epoch = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        self.wake_cv.notify_one();
    }

    #[inline]
    pub(crate) fn wake_all_workers(&self) {
        let mut epoch = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        self.wake_cv.notify_all();
    }

    #[inline]
    pub(crate) fn wake_epoch(&self) -> u64 {
        *self.wake_mu.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn compute_idle_wait_ms(&self, process: &Process, requested_ms: u32) -> u32 {
        let mut wait_ms = requested_ms.max(1);
        // If any EVFILT_READ fd/pipe/socket is actively registered, keep a short
        // poll interval because host fds don't push-wake `wake_cv`.
        if let Ok(regs) = self.pty_reads.try_lock() {
            if regs.iter().any(|r| r.enabled) {
                wait_ms = wait_ms.min(25);
            }
        }
        let t_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        if t_hwm > 0 {
            if let Ok(now) = clock_now(process) {
                let mut earliest_future_ns: Option<u64> = None;
                for t in &self.timers[..t_hwm] {
                    let st = t.state.load(Ordering::Acquire);
                    if st & TIMER_USED != 0 && st & TIMER_ENABLED != 0 {
                        let dl = t.deadline_ns.load(Ordering::Acquire);
                        // Ignore already-expired deadlines (`dl <= now`): `pop_timer`
                        // just ran right before `wait_workqueue`, so an unpopped
                        // expired timer is blocked on a leased manager/workloop and
                        // must not cause a 1ms busy-spin.
                        if dl > now {
                            earliest_future_ns =
                                Some(earliest_future_ns.map_or(dl, |cur| cur.min(dl)));
                        }
                    }
                }
                if let Some(dl) = earliest_future_ns {
                    let rem_ms = (dl - now) / 1_000_000;
                    wait_ms = wait_ms.min((rem_ms as u32).max(10));
                }
            }
        }
        wait_ms
    }

    pub(crate) fn deliver_signal(&self, signo: u32) {
        if signo == 0 {
            return;
        }
        let mut wake_manager = false;
        let mut wake_wl = false;
        let mut reg_count = 0usize;
        if let Ok(mut regs) = self.signal_watches.lock() {
            reg_count = regs.len();
            for reg in regs.iter_mut() {
                if reg.signo == signo {
                    reg.pending_count = reg.pending_count.saturating_add(1);
                    if reg.enabled {
                        if reg.workloop == 0 {
                            wake_manager = true;
                        } else {
                            wake_wl = true;
                        }
                    }
                }
            }
        }
        if wake_manager {
            self.dispatch_manager_message_arrived();
        }
        if wake_wl {
            self.wake_workers();
        }
        let _ = reg_count;
    }

    pub(crate) fn wait_workers(&self, observed: u64, timeout_ms: u32) {
        let guard = self.wake_mu.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != observed {
            return;
        }
        let dur = std::time::Duration::from_millis(u64::from(timeout_ms.max(1)));
        let _ = self.wake_cv.wait_timeout(guard, dur);
    }
}

impl std::ops::Deref for State {
    type Target = StateTables;
    fn deref(&self) -> &Self::Target {
        &self.tables
    }
}

impl Default for State {
    fn default() -> Self {
        // Heap-allocate zeroed fixed tables in-place so `Process::new` uses zero
        // stack space for the 2048-slot workloop/machport arrays while `launchd`
        // can register 1000+ MachServices without EAGAIN.
        let tables = unsafe {
            let layout = std::alloc::Layout::new::<StateTables>();
            let ptr = std::alloc::alloc_zeroed(layout) as *mut StateTables;
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            std::ptr::addr_of_mut!((*ptr).sync).write(workloop_sync::State::default());
            std::ptr::addr_of_mut!((*ptr).workloop_lock).write(std::sync::Mutex::new(()));
            std::ptr::addr_of_mut!((*ptr).pty_reads).write(std::sync::Mutex::new(Vec::new()));
            std::ptr::addr_of_mut!((*ptr).proc_watches).write(std::sync::Mutex::new(Vec::new()));
            std::ptr::addr_of_mut!((*ptr).signal_watches).write(std::sync::Mutex::new(Vec::new()));
            Box::from_raw(ptr)
        };
        Self {
            tables,
            wake_mu: std::sync::Mutex::new(0),
            wake_cv: std::sync::Condvar::new(),
        }
    }
}

#[derive(Clone, Copy)]
struct UserNote {
    ident: u64,
    filter: i16,
    flags: u16,
    fflags: u32,
    data: u64,
    udata: u64,
}

impl UserNote {
    fn from_bytes(bytes: &[u8; KEVENT_QOS_SIZE]) -> Option<Self> {
        let filter = i16::from_le_bytes(bytes[8..10].try_into().ok()?);
        if !matches!(
            filter,
            EVFILT_READ
                | EVFILT_WRITE
                | EVFILT_VNODE
                | EVFILT_PROC
                | EVFILT_SIGNAL
                | EVFILT_TIMER
                | EVFILT_MACHPORT
                | EVFILT_FS
                | EVFILT_USER
                | EVFILT_EXCEPT
                | EVFILT_MEMORYSTATUS
                | EVFILT_WORKLOOP
        ) {
            return None;
        }
        Some(Self {
            ident: read_u64(bytes, 0),
            filter,
            flags: u16::from_le_bytes(bytes[10..12].try_into().ok()?) & !0xf000,
            fflags: u32::from_le_bytes(bytes[24..28].try_into().ok()?),
            data: read_u64(bytes, 32),
            udata: read_u64(bytes, 16),
        })
    }
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn write_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn reg_filter(raw_event: &[u8; KEVENT_QOS_SIZE]) -> i16 {
    i16::from_le_bytes(raw_event[8..10].try_into().unwrap())
}

fn poll_sock_fd(
    process: &Process,
    fd: u32,
    req_fflags: u32,
    already_fired: u32,
) -> Option<(u32, bool)> {
    let want = req_fflags & (NOTE_CONNRESET | NOTE_READCLOSED | NOTE_CONNECTED | NOTE_DISCONNECTED);
    let pending_want = want & !already_fired;
    if pending_want == 0 {
        return None;
    }
    if process.necp.contains(fd) || super::pty::is_pty_fd(process, fd) {
        return None;
    }
    let lease = process.files.lease(fd, process.host_context, process.close)?;
    if lease.kind() != crate::vfs::DescriptorKind::Socket {
        return None;
    }
    let host_fd = lease.host();
    if host_fd < 0 {
        return None;
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
        fn getsockopt(
            fd: i32,
            level: i32,
            optname: i32,
            optval: *mut std::ffi::c_void,
            optlen: *mut u32,
        ) -> i32;
    }
    let mut pfd = PollFd {
        fd: host_fd,
        events: 0x001d, // POLLIN | POLLOUT | POLLERR | POLLHUP
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd, 1, 0) };
    if rc <= 0 || pfd.revents == 0 {
        return None;
    }
    let mut matched = 0u32;
    if (pending_want & NOTE_CONNECTED) != 0
        && (pfd.revents & 0x0004) != 0
        && (pfd.revents & 0x0008) == 0
    {
        #[cfg(target_os = "macos")]
        const SOL_SOCKET: i32 = 0xffff;
        #[cfg(target_os = "macos")]
        const SO_ERROR: i32 = 0x1007;
        #[cfg(not(target_os = "macos"))]
        const SOL_SOCKET: i32 = 1;
        #[cfg(not(target_os = "macos"))]
        const SO_ERROR: i32 = 4;
        let mut so_err: i32 = 0;
        let mut optlen: u32 = std::mem::size_of::<i32>() as u32;
        if unsafe {
            getsockopt(
                host_fd,
                SOL_SOCKET,
                SO_ERROR,
                (&mut so_err as *mut i32).cast::<std::ffi::c_void>(),
                &mut optlen,
            )
        } == 0
            && so_err == 0
        {
            matched |= NOTE_CONNECTED;
        }
    }
    if (pending_want & NOTE_CONNRESET) != 0 && (pfd.revents & 0x0008) != 0 {
        matched |= NOTE_CONNRESET;
    }
    if (pending_want & NOTE_READCLOSED) != 0 && (pfd.revents & 0x0010) != 0 {
        matched |= NOTE_READCLOSED;
    }
    if (pending_want & NOTE_DISCONNECTED) != 0 && (pfd.revents & 0x0018) != 0 {
        matched |= NOTE_DISCONNECTED;
    }
    if matched == 0 {
        return None;
    }
    Some((matched, (pfd.revents & 0x0018) != 0))
}

fn poll_fd_rw(process: &Process, fd: u32, filter: i16) -> Option<(u64, bool)> {
    if filter == EVFILT_WRITE {
        poll_writable_fd(process, fd)
    } else {
        poll_readable_fd(process, fd)
    }
}

fn poll_writable_fd(process: &Process, fd: u32) -> Option<(u64, bool)> {
    if process.necp.contains(fd) || super::pty::is_pty_fd(process, fd) {
        return None;
    }
    let lease = process.files.lease(fd, process.host_context, process.close)?;
    let host_fd = lease.host();
    if host_fd < 0 {
        return None;
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
    }
    let mut pfd = PollFd {
        fd: host_fd,
        events: 0x0004, // POLLOUT
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd, 1, 0) };
    if rc <= 0 || (pfd.revents & 0x000c) == 0 {
        return None;
    }
    let is_eof = (pfd.revents & 0x0018) != 0; // POLLERR | POLLHUP
    let avail = if (pfd.revents & 0x0004) != 0 {
        65536
    } else {
        0
    };
    Some((avail, is_eof))
}

fn poll_readable_fd(process: &Process, fd: u32) -> Option<(u64, bool)> {
    if process.necp.contains(fd) {
        return process.necp.poll_readable(fd).map(|n| (n, false));
    }
    if super::pty::is_pty_fd(process, fd) {
        return super::pty::poll_readable(process, fd).map(|n| (n, false));
    }
    let lease = process.files.lease(fd, process.host_context, process.close)?;
    let host_fd = lease.host();
    if host_fd < 0 {
        return None;
    }
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }
    extern "C" {
        fn poll(fds: *mut PollFd, nfds: u64, timeout: i32) -> i32;
        fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
    let mut pfd = PollFd {
        fd: host_fd,
        events: 0x0001, // POLLIN
        revents: 0,
    };
    let rc = unsafe { poll(&mut pfd, 1, 0) };
    if rc <= 0 || (pfd.revents & 0x0019) == 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    const FIONREAD: usize = 0x4004_667f;
    #[cfg(not(target_os = "macos"))]
    const FIONREAD: usize = 0x541b;
    if lease.kind() == crate::vfs::DescriptorKind::Socket {
        // On Linux, unconnected AF_UNIX SOCK_STREAM sockets spuriously report
        // bare POLLHUP (0x0010) without POLLIN, whereas listening sockets with
        // pending clients and peer-closed connected sockets set POLLIN (0x0001).
        if (pfd.revents & 0x0001) == 0 {
            return None;
        }
        let is_eof = (pfd.revents & 0x0018) != 0;
        let mut avail: i32 = 0;
        if unsafe { ioctl(host_fd, FIONREAD, &mut avail) } == 0 && avail > 0 {
            return Some((avail as u64, is_eof));
        }
        if is_eof {
            return Some((0, true));
        }
        // Listening sockets report POLLIN with FIONREAD == 0.
        return Some((1, false));
    }
    let mut avail: i32 = 0;
    if unsafe { ioctl(host_fd, FIONREAD, &mut avail) } == 0 && avail > 0 {
        return Some((avail as u64, (pfd.revents & 0x0018) != 0));
    }
    // Pipe/FIFO EOF or error (POLLERR=0x0008, POLLHUP=0x0010)
    if (pfd.revents & 0x0018) != 0 {
        return Some((0, true));
    }
    None
}

impl State {
    pub(crate) fn debug_summary(&self, process: &Process) -> String {
        let mgr_present = self.present.load(Ordering::Acquire);
        let mgr_enabled = self.enabled.load(Ordering::Acquire);
        let mgr_pending = self.pending.load(Ordering::Acquire);
        let mgr_leased = self.manager_leased.load(Ordering::Acquire);
        let mut wl_leased = Vec::new();
        let wl_hwm = self.workloop_hwm.load(Ordering::Acquire).min(WORKLOOP_CAPACITY);
        for slot in &self.workloop_requests[..wl_hwm] {
            let v = slot.load(Ordering::Acquire);
            if v != 0 && (v & LEASED) != 0 {
                wl_leased.push(format!("0x{:x}", v & IDENT_MASK));
            }
        }
        let mut mp_leased = Vec::new();
        let lease_hwm = self
            .machport_lease_hwm
            .load(Ordering::Acquire)
            .min(MACHPORT_CAPACITY);
        for slot in &self.machport_leases[..lease_hwm] {
            let v = slot.load(Ordering::Acquire);
            if v != 0 {
                mp_leased.push(format!("0x{v:x}"));
            }
        }
        let mut mp_active = 0usize;
        let mut mp_pending = Vec::new();
        let mut mp_ports = Vec::new();
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        for reg in &self.machports[..mp_hwm] {
            let wl = reg.workloop.load(Ordering::Acquire);
            if wl == 0 {
                continue;
            }
            mp_active += 1;
            let ident = reg.ident.load(Ordering::Acquire) as u32;
            let flags = reg.flags.load(Ordering::Acquire);
            let ready = reg.ready.load(Ordering::Acquire);
            let has_msg = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            if mp_ports.len() < 24 {
                let ps = u8::from(process.ports.has_port_set(ident));
                let dis = u8::from(flags & u32::from(EV_DISABLE) != 0);
                mp_ports.push(format!("0x{ident:x}(ps={ps},d={dis})"));
            }
            if ready || has_msg {
                mp_pending.push(format!(
                    "p=0x{ident:x}/wl=0x{wl:x}/f=0x{flags:x}/r={}/m={}/L={}",
                    u8::from(ready),
                    u8::from(has_msg),
                    u8::from(self.machport_leased(wl)),
                ));
                if mp_pending.len() >= 6 {
                    break;
                }
            }
        }
        let now = clock_now(process).unwrap_or(0);
        let mut timers = Vec::new();
        let t_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        for t in &self.timers[..t_hwm] {
            let st = t.state.load(Ordering::Acquire);
            if st & TIMER_USED != 0 {
                let dl = t.deadline_ns.load(Ordering::Acquire);
                let rem_ms = dl.saturating_sub(now) / 1_000_000;
                timers.push(format!("id=0x{:x}/st=0x{st:x}/rem={}ms", t.ident.load(Ordering::Acquire), rem_ms));
                if timers.len() >= 4 {
                    break;
                }
            }
        }
        let mut proc_watches = Vec::new();
        let mut proc_total = 0usize;
        let mut proc_done = 0usize;
        if let Ok(regs) = self.proc_watches.try_lock() {
            proc_total = regs.len();
            for reg in regs.iter() {
                if reg.delivered_exit {
                    proc_done += 1;
                }
                if proc_watches.len() < 4 || reg.delivered_exit {
                    if proc_watches.len() < 8 {
                        proc_watches.push(format!(
                            "pid={}/wl=0x{:x}/ff=0x{:x}/en={}/dx={}",
                            reg.ident,
                            reg.workloop,
                            reg.fflags,
                            u8::from(reg.enabled),
                            u8::from(reg.delivered_exit),
                        ));
                    }
                }
            }
        }
        format!(
            "mgr[p={},e={},pend={},L={}] wlL=[{}] mpL=[{}] mpAct={mp_active}/{mp_hwm} mpPorts=[{}] mpPend=[{}] timers=[{}] procW({proc_done}/{proc_total})=[{}] syncW={}",
            u8::from(mgr_present),
            u8::from(mgr_enabled),
            u8::from(mgr_pending),
            u8::from(mgr_leased),
            wl_leased.join(","),
            mp_leased.join(","),
            mp_ports.join(","),
            mp_pending.join(";"),
            timers.join(","),
            proc_watches.join(","),
            self.sync.len(),
        )
    }
}
