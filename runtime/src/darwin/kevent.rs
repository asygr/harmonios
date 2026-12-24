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
const EVFILT_EXCEPT: i16 = -13;
const EVFILT_MEMORYSTATUS: i16 = -14;
const EVFILT_WORKLOOP: i16 = -17;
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
}

struct ProcWatchReg {
    workloop: u64,
    ident: u32,
    fflags: u32,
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
    if lease.kind() == crate::vfs::DescriptorKind::Socket {
        // On Linux, unconnected AF_UNIX SOCK_STREAM sockets spuriously report
        // bare POLLHUP (0x0010) without POLLIN, whereas listening sockets with
        // pending clients and peer-closed connected sockets set POLLIN (0x0001).
        if (pfd.revents & 0x0001) == 0 {
            return None;
        }
        return Some((1, (pfd.revents & 0x0018) != 0));
    }
    #[cfg(target_os = "macos")]
    const FIONREAD: usize = 0x4004_667f;
    #[cfg(not(target_os = "macos"))]
    const FIONREAD: usize = 0x541b;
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

    fn signal_manager(&self) {
        self.manager_epoch.fetch_add(1, Ordering::AcqRel);
        self.pending.store(true, Ordering::Release);
    }

    pub(crate) fn dispatch_manager_message_arrived(&self) {
        if self.present.load(Ordering::Acquire) && self.enabled.load(Ordering::Acquire) {
            self.signal_manager();
            self.wake_workers();
        }
    }

    pub(super) fn dispatch_manager_message_consumed(&self, queue_drained: bool) {
        if queue_drained && !self.user_triggered.load(Ordering::Acquire) {
            self.pending.store(false, Ordering::Release);
        }
    }

    fn apply_timer(&self, process: &Process, event: &[u8; KEVENT_QOS_SIZE]) -> Result<(), u32> {
        let note = UserNote::from_bytes(event).ok_or(ENOTSUP)?;
        let timer_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        let existing = self.timers[..timer_hwm].iter().position(|timer| {
            timer.state.load(Ordering::Acquire) & TIMER_USED != 0
                && timer.ident.load(Ordering::Acquire) == note.ident
        });
        let Some(index) = existing.or_else(|| {
            (note.flags & EV_ADD != 0)
                .then(|| {
                    self.timers
                        .iter()
                        .position(|timer| timer.state.load(Ordering::Acquire) & TIMER_USED == 0)
                })
                .flatten()
        }) else {
            return Err(if note.flags & EV_ADD != 0 && note.flags & EV_DELETE == 0 {
                28
            } else {
                ENOENT
            });
        };
        let timer = &self.timers[index];
        if note.flags & EV_DELETE != 0 {
            timer.state.store(0, Ordering::Release);
            return Ok(());
        }
        if note.flags & EV_ADD != 0 && note.data > i64::MAX as u64 {
            return Err(EINVAL);
        }
        let interval = scale_interval(note.data as i64, note.fflags & !NOTE_ABSOLUTE)?;
        const WALL_EPOCH_MIN_NS: u64 = 1_000_000_000_000_000_000;
        let is_mach_clock = (note.fflags & NOTE_MACHTIME != 0)
            || (note.fflags & NOTE_MACH_CONTINUOUS_TIME != 0 && interval < WALL_EPOCH_MIN_NS);
        let wall_absolute = note.fflags & NOTE_ABSOLUTE != 0 && !is_mach_clock;
        let now = clock_now(process)?;
        let deadline = if wall_absolute {
            let wall_now_ns = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            now.saturating_add(interval.saturating_sub(wall_now_ns))
        } else if note.fflags & NOTE_ABSOLUTE != 0 {
            interval
        } else if note.flags & EV_ADD != 0 {
            now.saturating_add(interval)
        } else {
            timer.deadline_ns.load(Ordering::Acquire)
        };
        timer.ident.store(note.ident, Ordering::Relaxed);
        timer.flags.store(u32::from(note.flags), Ordering::Relaxed);
        timer.fflags.store(note.fflags, Ordering::Relaxed);
        timer.interval_ns.store(interval, Ordering::Relaxed);
        timer.deadline_ns.store(deadline, Ordering::Relaxed);
        for (index, word) in timer.raw.iter().enumerate() {
            word.store(read_u64(event, index * 8), Ordering::Relaxed);
        }
        let mut state = TIMER_USED;
        if note.flags & EV_DISABLE == 0 {
            state |= TIMER_ENABLED;
        }
        if note.flags & EV_ONESHOT != 0 || note.fflags & NOTE_ABSOLUTE != 0 {
            state |= TIMER_ONESHOT;
        }
        timer.state.store(state, Ordering::Release);
        self.timer_hwm.fetch_max(index + 1, Ordering::Release);
        Ok(())
    }

    fn pop_timer(&self, process: &Process, output: *mut u8) -> bool {
        // EVFILT_TIMER upcalls run on libdispatch's singleton _dispatch_mgr_q
        // just like EVFILT_USER manager events. Serialize both with
        // manager_leased so two workers never contend on _dispatch_mgr_q
        // ("BUG IN LIBDISPATCH: Locking the manager should not fail").
        if self.manager_leased.load(Ordering::Acquire) {
            return false;
        }
        let timer_hwm = self.timer_hwm.load(Ordering::Acquire).min(TIMER_CAPACITY);
        if timer_hwm == 0 {
            return false;
        }
        let Ok(now) = clock_now(process) else {
            return false;
        };
        for timer in &self.timers[..timer_hwm] {
            let state = timer.state.load(Ordering::Acquire);
            if state & (TIMER_USED | TIMER_ENABLED) != TIMER_USED | TIMER_ENABLED {
                continue;
            }
            let deadline = timer.deadline_ns.load(Ordering::Acquire);
            if deadline > now {
                continue;
            }
            if self
                .manager_leased
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                return false;
            }
            let interval = timer.interval_ns.load(Ordering::Acquire);
            let expirations = (now - deadline).checked_div(interval).map_or(1, |q| q + 1);
            let mut bytes = [0u8; KEVENT_QOS_SIZE];
            for (index, word) in timer.raw.iter().enumerate() {
                write_u64(&mut bytes, index * 8, word.load(Ordering::Relaxed));
            }
            write_u64(&mut bytes, 32, expirations);
            let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                & !(EV_ADD | EV_DELETE | EV_RECEIPT);
            bytes[10..12].copy_from_slice(&flags.to_le_bytes());
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
            if state & TIMER_ONESHOT != 0 {
                timer.state.store(0, Ordering::Release);
            } else {
                timer.deadline_ns.store(
                    next_repeating_deadline(deadline, interval, now),
                    Ordering::Release,
                );
            }
            return true;
        }
        false
    }

    fn next_manager(&self) -> bool {
        self.present.load(Ordering::Acquire)
            && self.enabled.load(Ordering::Acquire)
            && self.pending.load(Ordering::Acquire)
            && !self.manager_leased.load(Ordering::Acquire)
    }

    fn pop_manager(&self, output: *mut u8) -> bool {
        let lease_epoch = self.manager_epoch.load(Ordering::Acquire);
        if !self.next_manager()
            || self
                .manager_leased
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return false;
        }
        if !self.present.load(Ordering::Acquire)
            || !self.enabled.load(Ordering::Acquire)
            || !self.pending.load(Ordering::Acquire)
        {
            self.manager_leased.store(false, Ordering::Release);
            return false;
        }
        self.manager_lease_epoch
            .store(lease_epoch, Ordering::Release);
        let mut bytes = [0u8; KEVENT_QOS_SIZE];
        for (i, word) in self.manager_event.iter().enumerate() {
            write_u64(&mut bytes, i * 8, word.load(Ordering::Relaxed));
        }
        write_u64(&mut bytes, 0, self.ident.load(Ordering::Acquire));
        bytes[8..10].copy_from_slice(&EVFILT_USER.to_le_bytes());
        let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
            & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
        bytes[10..12].copy_from_slice(&flags.to_le_bytes());
        write_u64(&mut bytes, 16, self.udata.load(Ordering::Acquire));
        let fflags = self.fflags.load(Ordering::Acquire) & !NOTE_FFCTRLMASK;
        bytes[24..28].copy_from_slice(&fflags.to_le_bytes());
        write_u64(&mut bytes, 32, self.data.load(Ordering::Acquire));
        if self.clear.load(Ordering::Acquire) {
            self.user_triggered.store(false, Ordering::Release);
            self.pending.store(false, Ordering::Release);
        } else {
            self.user_triggered.store(false, Ordering::Release);
        }
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
        true
    }

    fn finish_manager(&self) {
        // A trigger published while this upcall was leased belongs to the next
        // drain. Clear only the generation consumed by this upcall.
        let redrive = self.manager_epoch.load(Ordering::Acquire)
            != self.manager_lease_epoch.load(Ordering::Acquire);
        self.pending.store(redrive, Ordering::Release);
        self.manager_leased.store(false, Ordering::Release);
    }

    fn finish_timer(&self) {
        self.manager_leased.store(false, Ordering::Release);
    }

    const ANON_MACHPORT_WORKLOOP: u64 = u64::MAX - 2;

    fn apply_machport(
        &self,
        process: &Process,
        workloop: u64,
        note: UserNote,
        event: &[u8; KEVENT_QOS_SIZE],
    ) -> Result<(), u32> {
        const CONTROL_FLAGS: u16 = EV_ADD
            | EV_DELETE
            | EV_ENABLE
            | EV_DISABLE
            | EV_RECEIPT
            | 0x0010
            | 0x0020
            | 0x0080
            | 0x0100
            | 0x0200;
        if note.flags & !CONTROL_FLAGS != 0
            || note.flags & (EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE) == 0
        {
            return Err(EINVAL);
        }
        if workloop == 0 || note.ident == 0 || note.ident > u32::MAX as u64 {
            return Err(EINVAL);
        }
        let port = note.ident as u32;
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        let existing = self.machports[..mp_hwm]
            .iter()
            .position(|registration| {
                registration.workloop.load(Ordering::Acquire) == workloop
                    && registration.ident.load(Ordering::Acquire) == note.ident
                    && (note.flags & EV_UDATA_SPECIFIC == 0
                        || note.udata == 0
                        || registration.event[2].load(Ordering::Relaxed) == note.udata)
            })
            .or_else(|| {
                self.machports[..mp_hwm].iter().position(|registration| {
                    registration.workloop.load(Ordering::Acquire) == workloop
                        && registration.ident.load(Ordering::Acquire) == note.ident
                })
            });
        if note.flags & EV_DELETE != 0 {
            let Some(index) = existing else {
                return Ok(());
            };
            let registration = &self.machports[index];
            let reg_flags = registration.flags.load(Ordering::Acquire);
            // XNU KN_DEFERDELETE: deleting a disabled EV_DISPATCH2 knote without EV_ENABLE
            // returns EINPROGRESS (36) until the servicer acknowledges with EV_DELETE|EV_ENABLE.
            if (reg_flags as u16 & EV_DISPATCH2) == EV_DISPATCH2
                && (note.flags & EV_ENABLE) == 0
                && (reg_flags as u16 & EV_DISABLE) != 0
            {
                registration
                    .flags
                    .fetch_or(REG_DEFER_DELETE, Ordering::Release);
                return Err(EINPROGRESS);
            }
            registration.ready.store(false, Ordering::Release);
            registration.flags.store(0, Ordering::Release);
            registration.ident.store(0, Ordering::Release);
            registration.workloop.store(0, Ordering::Release);
            return Ok(());
        }
        if existing.is_none() {
            if note.flags & EV_ADD == 0 {
                return Err(ENOENT);
            }
            if !process.ports.has_receive(port) && !process.ports.has_port_set(port) {
                return Err(ENOENT);
            }
        }
        let index = match existing.or_else(|| {
            self.machports
                .iter()
                .position(|registration| registration.workloop.load(Ordering::Acquire) == 0)
        }) {
            Some(index) => index,
            None => return Err(35),
        };
        let registration = &self.machports[index];
        if note.flags & EV_ADD != 0 {
            for (i, word) in registration.event.iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            registration.ident.store(note.ident, Ordering::Relaxed);
            registration
                .flags
                .store(note.flags as u32, Ordering::Relaxed);
        } else {
            let mut cur_flags = registration.flags.load(Ordering::Acquire);
            if note.flags & EV_ENABLE != 0 {
                cur_flags &= !u32::from(EV_DISABLE);
                cur_flags |= u32::from(EV_ENABLE);
            }
            if note.flags & EV_DISABLE != 0 {
                cur_flags |= u32::from(EV_DISABLE);
            }
            registration.flags.store(cur_flags, Ordering::Relaxed);
        }
        let cur_flags = registration.flags.load(Ordering::Acquire);
        let enabled = cur_flags & u32::from(EV_DISABLE) == 0 && cur_flags & REG_DEFER_DELETE == 0;
        if !enabled {
            registration.ready.store(false, Ordering::Release);
        }
        // Publish workloop + hwm BEFORE checking vpm_inbox so a concurrent
        // machport_message_arrived() cannot miss this registration (store-load race).
        registration.workloop.store(workloop, Ordering::Release);
        self.machport_hwm.fetch_max(index + 1, Ordering::Release);
        std::sync::atomic::fence(Ordering::SeqCst);
        let port_valid = process.ports.has_receive(port) || process.ports.has_port_set(port);
        let has_waiting = port_valid
            && (super::xpc::local_message_waiting(process, port)
                || process.vpm_inbox.has_pending_for(&process.ports, port));
        if enabled && has_waiting {
            if super::trace_ctl::enabled(super::trace_ctl::TRACE_MACH, process.pid, None)
                || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some())
            {
                eprintln!(
                    "[kevent] pid={} mp rearm wl={workloop:#x} port={port:#x} flags={:#x} cur={cur_flags:#x}",
                    process.pid, note.flags
                );
            }
            registration.ready.store(true, Ordering::Release);
            if workloop != Self::ANON_MACHPORT_WORKLOOP {
                self.wake_workers();
            }
        } else if existing.is_some()
            && note.flags & (EV_ENABLE | EV_DELETE | EV_ADD) != 0
            && (super::trace_ctl::enabled(super::trace_ctl::TRACE_MACH, process.pid, None)
                || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()))
        {
            if process.vpm_inbox.has_pending_for(&process.ports, port) {
                eprintln!(
                    "[kevent] pid={} mp update-with-pending wl={workloop:#x} port={port:#x} flags={:#x} cur={cur_flags:#x} enabled={enabled} valid={port_valid}",
                    process.pid, note.flags
                );
            }
        }
        const LOG_VPM_IPC: bool = false;
        if LOG_VPM_IPC && process.pid != 1000 && note.flags & EV_ADD != 0 {
            super::xpc::console_line(
                process,
                format_args!(
                    "VPM kevent machport reg: pid={} wl=0x{:x} port=0x{:x} flags=0x{:x} waiting={}",
                    process.pid, workloop, port, note.flags, has_waiting as u8
                ),
            );
        }
        Ok(())
    }

    pub(crate) fn machport_message_arrived(&self, ports: &crate::mach::Space, port: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        let has_psets = ports.has_any_port_sets();
        let mut woke = false;
        for registration in &self.machports[..mp_hwm] {
            if registration.workloop.load(Ordering::Acquire) != 0
                && registration.flags.load(Ordering::Acquire) & u32::from(EV_DISABLE) == 0
            {
                let ident = registration.ident.load(Ordering::Acquire) as u32;
                if ident == port || (has_psets && ports.port_set_contains(ident, port)) {
                    registration.ready.store(true, Ordering::Release);
                    woke = true;
                }
            }
        }
        if woke {
            self.wake_workers();
        }
    }

    fn machport_leased(&self, workloop: u64) -> bool {
        let wl_hwm = self.workloop_hwm.load(Ordering::Acquire).min(WORKLOOP_CAPACITY);
        let lease_hwm = self
            .machport_lease_hwm
            .load(Ordering::Acquire)
            .min(MACHPORT_CAPACITY);
        self.workloop_requests[..wl_hwm].iter().any(|slot| {
            let value = slot.load(Ordering::Acquire);
            value & IDENT_MASK == workloop && value & LEASED != 0
        }) || self.machport_leases[..lease_hwm]
            .iter()
            .any(|slot| slot.load(Ordering::Acquire) == workloop)
    }

    fn next_machport_workloop(&self, process: &Process) -> u64 {
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        for registration in &self.machports[..mp_hwm] {
            let workloop = registration.workloop.load(Ordering::Acquire);
            if workloop != 0
                && workloop != Self::ANON_MACHPORT_WORKLOOP
                && registration.flags.load(Ordering::Acquire) & u32::from(EV_DISABLE) == 0
                && (registration.ready.load(Ordering::Acquire)
                    || process
                        .vpm_inbox
                        .has_pending_for(&process.ports, registration.ident.load(Ordering::Acquire) as u32))
                && !self.machport_leased(workloop)
            {
                return workloop;
            }
        }
        if let Ok(regs) = self.pty_reads.try_lock() {
            for reg in regs.iter() {
                if reg.workloop != 0
                    && reg.enabled
                    && !self.machport_leased(reg.workloop)
                    && poll_readable_fd(process, reg.ident as u32).is_some()
                {
                    return reg.workloop;
                }
            }
        }
        if let Ok(regs) = self.proc_watches.try_lock() {
            for reg in regs.iter() {
                if reg.workloop != 0 && reg.enabled && !self.machport_leased(reg.workloop) {
                    let mut ex = reg.seen_execs;
                    let mut fk = reg.seen_forks;
                    let mut dx = reg.delivered_exit;
                    if super::vpm_proc::poll_proc_watch(reg.ident, reg.fflags, &mut ex, &mut fk, &mut dx)
                        .is_some()
                    {
                        return reg.workloop;
                    }
                }
            }
        }
        if let Ok(regs) = self.signal_watches.try_lock() {
            for reg in regs.iter() {
                if reg.workloop != 0
                    && reg.enabled
                    && reg.pending_count > 0
                    && !self.machport_leased(reg.workloop)
                {
                    return reg.workloop;
                }
            }
        }
        0
    }

    fn pop_machport(
        &self,
        process: &Process,
        workloop: u64,
        output: *mut u8,
        data_bottom: u64,
        data_size: u64,
        data_left: Option<&mut u64>,
    ) -> bool {
        // Reserve the machport lease atomically with workloop_requests under
        // workloop_lock so a workloop can never be simultaneously delivered to
        // two workers (one via machport_leases and one via workloop_requests),
        // which causes libdispatch "Invalid wlh state" refcount underflows.
        let lease = {
            let _guard = self.workloop_lock.lock().unwrap_or_else(|e| e.into_inner());
            if self.machport_leased(workloop) {
                return false;
            }
            let Some(slot) = self
                .machport_leases
                .iter()
                .position(|slot| slot.load(Ordering::Acquire) == 0)
            else {
                return false;
            };
            self.machport_leases[slot].store(workloop, Ordering::Release);
            self.machport_lease_hwm
                .fetch_max(slot + 1, Ordering::Release);
            slot
        };
        let mut data_left = data_left;
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        for registration in &self.machports[..mp_hwm] {
            let reg_flags = registration.flags.load(Ordering::Acquire);
            if registration.workloop.load(Ordering::Acquire) != workloop
                || reg_flags & u32::from(EV_DISABLE) != 0
            {
                continue;
            }
            let ident = registration.ident.load(Ordering::Acquire) as u32;
            let was_ready = registration.ready.swap(false, Ordering::AcqRel);
            let has_vpm = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            if !was_ready && !has_vpm {
                continue;
            }
            let mut bytes = [0u8; KEVENT_QOS_SIZE];
            for (i, word) in registration.event.iter().enumerate() {
                write_u64(&mut bytes, i * 8, word.load(Ordering::Relaxed));
            }
            // Strip control/input-only flags (and EV_VANISHED, which is an output
            // notification meaning the port was destroyed) before delivering.
            let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | EV_VANISHED);
            bytes[10..12].copy_from_slice(&flags.to_le_bytes());
            if !super::xpc::complete_machport_event_with_data(
                process,
                &mut bytes,
                data_bottom,
                data_size,
                data_left.as_deref_mut(),
            ) {
                continue;
            }
            let has_more = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            super::flight::record_machport_ev(
                process.pid,
                threads::id(process),
                workloop,
                u64::from(ident),
                reg_flags,
                0,
            );
            if super::trace_ctl::enabled(super::trace_ctl::TRACE_MACH, process.pid, None)
                || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some())
            {
                eprintln!(
                    "[kevent] pid={} mp fire wl={workloop:#x} ident={ident:#x} reg_flags={reg_flags:#x} has_more={has_more}",
                    process.pid
                );
            }
            if reg_flags & (u32::from(EV_DISPATCH) | u32::from(EV_ONESHOT)) != 0 {
                if std::env::var_os("HM_TEST_REARM_MP").is_some()
                    && reg_flags & u32::from(EV_ONESHOT) == 0
                {
                    if has_more {
                        registration.ready.store(true, Ordering::Release);
                    }
                } else {
                    registration
                        .flags
                        .fetch_or(u32::from(EV_DISABLE), Ordering::Release);
                }
            } else if has_more {
                registration.ready.store(true, Ordering::Release);
            }
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
            return true;
        }
        if let Ok(mut regs) = self.pty_reads.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != workloop || !reg.enabled {
                    continue;
                }
                let Some((avail, is_eof)) = poll_readable_fd(process, reg.ident as u32) else {
                    continue;
                };
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_READ.to_le_bytes());
                let mut flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                if is_eof {
                    flags |= EV_EOF;
                }
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                write_u64(&mut bytes, 32, avail);
                if (flags & (0x0080 | EV_ONESHOT) != 0) || (is_eof && avail == 0 && (flags & 0x0020) != 0) {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        if let Ok(mut regs) = self.proc_watches.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != workloop || !reg.enabled {
                    continue;
                }
                let Some((fired, data)) = super::vpm_proc::poll_proc_watch(
                    reg.ident,
                    reg.fflags,
                    &mut reg.seen_execs,
                    &mut reg.seen_forks,
                    &mut reg.delivered_exit,
                ) else {
                    continue;
                };
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_PROC.to_le_bytes());
                let mut flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                if (fired & 0x8000_0000) != 0 {
                    flags |= EV_EOF | EV_ONESHOT;
                }
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                bytes[24..28].copy_from_slice(&fired.to_le_bytes());
                write_u64(&mut bytes, 32, data as u64);
                if (flags & (0x0080 | EV_ONESHOT) != 0) || reg.delivered_exit {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        if let Ok(mut regs) = self.signal_watches.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != workloop || !reg.enabled || reg.pending_count == 0 {
                    continue;
                }
                let count = std::mem::take(&mut reg.pending_count);
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_SIGNAL.to_le_bytes());
                let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                bytes[24..28].copy_from_slice(&0u32.to_le_bytes());
                write_u64(&mut bytes, 32, count);
                if flags & (0x0080 | EV_ONESHOT) != 0 {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        let _guard = self.workloop_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.machport_leases[lease].store(0, Ordering::Release);
        false
    }

    fn matches(&self, note: UserNote) -> bool {
        self.present.load(Ordering::Acquire) && self.ident.load(Ordering::Relaxed) == note.ident
    }

    #[cfg(test)]
    fn apply(&self, note: UserNote) -> Result<(), u32> {
        self.apply_event(0, note, &[0; KEVENT_QOS_SIZE])
    }

    fn apply_event(
        &self,
        workloop: u64,
        note: UserNote,
        event: &[u8; KEVENT_QOS_SIZE],
    ) -> Result<(), u32> {
        if note.filter == EVFILT_WORKLOOP {
            if note.fflags & NOTE_WL_DISCOVER_INTERMEDIATE != 0 {
                return Ok(());
            }
            let command = note.fflags & NOTE_WL_COMMANDS_MASK;
            if command == NOTE_WL_SYNC_IPC
                || (command == 0
                    && note.fflags
                        & (NOTE_WL_END_OWNERSHIP
                            | NOTE_WL_DISCOVER_OWNER
                            | NOTE_WL_UPDATE_QOS
                            | NOTE_WL_IGNORE_ESTALE
                            | 0x2)
                        != 0)
                || command == 0x2
            {
                // Ownership / turnstile QoS / debounce updates without a thread request.
                return Ok(());
            }
            if command != NOTE_WL_THREAD_REQUEST {
                return Err(EINVAL);
            }
            if note.ident == 0 || note.ident > IDENT_MASK {
                return Err(EINVAL);
            }
            let qos_word = u32::from_le_bytes(event[12..16].try_into().unwrap());
            let parked_zero_qos = note.flags & EV_DELETE == 0
                && (note.flags & EV_DISABLE != 0
                    || (note.flags & EV_ENABLE == 0
                        && note.fflags & NOTE_WL_UPDATE_QOS != 0
                        && ((qos_word >> 8) & 0x3fff) == 0));
            let mut _guard = self.workloop_lock.lock().unwrap_or_else(|e| e.into_inner());
            let wl_hwm = self.workloop_hwm.load(Ordering::Acquire).min(WORKLOOP_CAPACITY);
            if note.flags & EV_DELETE != 0 || parked_zero_qos {
                for slot in &self.workloop_requests[..wl_hwm] {
                    let value = slot.load(Ordering::Acquire);
                    if value & IDENT_MASK == note.ident {
                        let replacement = if value & LEASED != 0 {
                            note.ident | LEASED
                        } else {
                            0
                        };
                        slot.store(replacement, Ordering::Release);
                    }
                }
                return Ok(());
            }
            // Serialize slot updates with pop/finish via mutex
            // so concurrent pokes never race into spurious EAGAIN or leaked LEASED slots.
            let slot = self.workloop_requests[..wl_hwm]
                .iter()
                .position(|slot| slot.load(Ordering::Acquire) & IDENT_MASK == note.ident)
                .or_else(|| {
                    self.workloop_requests
                        .iter()
                        .position(|slot| slot.load(Ordering::Acquire) == 0)
                });
            let Some(index) = slot else {
                return Err(35);
            };
            let previous = self.workloop_requests[index].load(Ordering::Acquire);
            let generation = &self.workloop_generations[index];
            generation.store(generation.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
            for (i, word) in self.workloop_events[index].iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            self.workloop_requests[index].store(
                note.ident | (previous & LEASED) | if previous & LEASED != 0 { REDRIVE } else { 0 },
                Ordering::Release,
            );
            self.workloop_hwm.fetch_max(index + 1, Ordering::Release);
            return Ok(());
        }
        if matches!(
            note.filter,
            EVFILT_READ
                | EVFILT_WRITE
                | EVFILT_VNODE
                | EVFILT_PROC
                | EVFILT_SIGNAL
                | EVFILT_FS
                | EVFILT_MEMORYSTATUS
                | EVFILT_TIMER
        ) {
            const CONTROL_FLAGS: u16 = EV_ADD
                | EV_DELETE
                | EV_ENABLE
                | EV_DISABLE
                | EV_RECEIPT
                | 0x0010
                | 0x0020
                | 0x0080
                | 0x0100
                | 0x0200;
            let required = if matches!(
                note.filter,
                EVFILT_READ
                    | EVFILT_WRITE
                    | EVFILT_VNODE
                    | EVFILT_PROC
                    | EVFILT_SIGNAL
                    | EVFILT_FS
            ) {
                EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE
            } else {
                EV_ADD | EV_DELETE
            };
            if note.flags & !CONTROL_FLAGS != 0 || note.flags & required == 0 {
                return Err(EINVAL);
            }
            if note.filter == EVFILT_READ {
                let mut regs = self.pty_reads.lock().unwrap_or_else(|e| e.into_inner());
                if note.flags & EV_DELETE != 0 {
                    if let Some(idx) = regs.iter().position(|r| {
                        r.workloop == workloop
                            && r.ident == note.ident
                            && udata_matches(&r.raw_event, note)
                    }) {
                        let saved_flags =
                            u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                        if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                            && (note.flags & EV_ENABLE) == 0
                            && !regs[idx].enabled
                        {
                            regs[idx].defer_delete = true;
                            return Err(EINPROGRESS);
                        }
                        regs.swap_remove(idx);
                    }
                } else if let Some(existing) = regs.iter_mut().find(|r| {
                    r.workloop == workloop
                        && r.ident == note.ident
                        && udata_matches(&r.raw_event, note)
                }) {
                    existing.raw_event = *event;
                    if note.flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                        existing.enabled = true;
                    }
                } else if note.flags & EV_ADD != 0 {
                    regs.push(PtyReadReg {
                        workloop,
                        ident: note.ident,
                        raw_event: *event,
                        enabled: (note.flags & EV_DISABLE) == 0,
                        defer_delete: false,
                    });
                }
            } else if note.filter == EVFILT_PROC {
                let target_pid = note.ident as u32;
                let mut regs = self.proc_watches.lock().unwrap_or_else(|e| e.into_inner());
                if note.flags & EV_DELETE != 0 {
                    if let Some(idx) = regs.iter().position(|r| {
                        r.workloop == workloop
                            && r.ident == target_pid
                            && udata_matches(&r.raw_event, note)
                    }) {
                        let saved_flags =
                            u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                        if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                            && (note.flags & EV_ENABLE) == 0
                            && !regs[idx].enabled
                        {
                            regs[idx].defer_delete = true;
                            return Err(EINPROGRESS);
                        }
                        regs.swap_remove(idx);
                    }
                } else if let Some(existing) = regs.iter_mut().find(|r| {
                    r.workloop == workloop
                        && r.ident == target_pid
                        && udata_matches(&r.raw_event, note)
                }) {
                    existing.raw_event = *event;
                    if note.fflags != 0 {
                        existing.fflags = note.fflags;
                    }
                    if note.flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                        existing.enabled = true;
                    }
                } else if note.flags & EV_ADD != 0 {
                    let (seen_execs, seen_forks) =
                        super::vpm_proc::current_proc_counters(target_pid);
                    let enabled = (note.flags & EV_DISABLE) == 0;
                    regs.push(ProcWatchReg {
                        workloop,
                        ident: target_pid,
                        fflags: note.fflags,
                        seen_execs,
                        seen_forks,
                        delivered_exit: false,
                        raw_event: *event,
                        enabled,
                        defer_delete: false,
                    });
                    if workloop == 0 && enabled {
                        let mut ex = seen_execs;
                        let mut fk = seen_forks;
                        let mut dx = false;
                        if super::vpm_proc::poll_proc_watch(
                            target_pid,
                            note.fflags,
                            &mut ex,
                            &mut fk,
                            &mut dx,
                        )
                        .is_some()
                        {
                            self.dispatch_manager_message_arrived();
                        }
                    }
                }
            } else if note.filter == EVFILT_SIGNAL {
                let signo = note.ident as u32;
                let mut regs = self
                    .signal_watches
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if note.flags & EV_DELETE != 0 {
                    if let Some(idx) = regs.iter().position(|r| {
                        r.workloop == workloop
                            && r.signo == signo
                            && udata_matches(&r.raw_event, note)
                    }) {
                        let saved_flags =
                            u16::from_le_bytes(regs[idx].raw_event[10..12].try_into().unwrap());
                        if (saved_flags & EV_DISPATCH2) == EV_DISPATCH2
                            && (note.flags & EV_ENABLE) == 0
                            && !regs[idx].enabled
                        {
                            regs[idx].defer_delete = true;
                            return Err(EINPROGRESS);
                        }
                        regs.swap_remove(idx);
                    }
                } else if let Some(existing) = regs.iter_mut().find(|r| {
                    r.workloop == workloop
                        && r.signo == signo
                        && udata_matches(&r.raw_event, note)
                }) {
                    existing.raw_event = *event;
                    if note.flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if note.flags & (EV_ADD | EV_ENABLE) != 0 && !existing.defer_delete {
                        existing.enabled = true;
                        if existing.pending_count > 0 {
                            if workloop == 0 {
                                self.dispatch_manager_message_arrived();
                            } else {
                                self.wake_workers();
                            }
                        }
                    }
                } else if note.flags & EV_ADD != 0 {
                    regs.push(SignalWatchReg {
                        workloop,
                        signo,
                        raw_event: *event,
                        enabled: (note.flags & EV_DISABLE) == 0,
                        defer_delete: false,
                        pending_count: 0,
                    });
                }
            }
            // Control knotes for dispatch sources (read/write/vnode/proc/signal/
            // memory-pressure/timer). Accept registration and soft-delete receipts
            // cleanly so libdispatch never traps with ENOTSUP.
            return Ok(());
        }
        let present = self.matches(note);
        let mut flags = note.flags;
        if flags & EV_DELETE != 0 {
            flags &= !EV_ADD;
        }
        if flags & EV_DISABLE != 0 {
            flags &= !EV_ENABLE;
        }

        if !present && flags & EV_ADD == 0 {
            return Err(ENOENT);
        }
        if present && flags & EV_DELETE != 0 {
            self.present.store(false, Ordering::Release);
            self.enabled.store(false, Ordering::Release);
            self.pending.store(false, Ordering::Release);
            self.user_triggered.store(false, Ordering::Release);
            return Ok(());
        }

        if !present {
            for (i, word) in self.manager_event.iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            self.ident.store(note.ident, Ordering::Relaxed);
            self.udata.store(note.udata, Ordering::Relaxed);
            self.fflags.store(note.fflags, Ordering::Relaxed);
            self.data.store(note.data, Ordering::Relaxed);
            self.clear.store(flags & 0x0020 != 0, Ordering::Relaxed);
            self.enabled
                .store(flags & EV_DISABLE == 0, Ordering::Release);
            self.pending.store(false, Ordering::Release);
            self.user_triggered.store(false, Ordering::Release);
            if note.fflags & NOTE_TRIGGER != 0 {
                self.user_triggered.store(true, Ordering::Release);
                self.signal_manager();
            }
            self.present.store(true, Ordering::Release);
            return Ok(());
        }

        if flags & EV_ADD != 0 {
            let prev_w1 = self.manager_event[1].load(Ordering::Relaxed).to_le_bytes();
            let prev_qos = u32::from_le_bytes(prev_w1[4..8].try_into().unwrap());
            for (i, word) in self.manager_event.iter().enumerate() {
                word.store(read_u64(event, i * 8), Ordering::Relaxed);
            }
            let new_qos = u32::from_le_bytes(event[12..16].try_into().unwrap());
            if new_qos == 0 && prev_qos != 0 {
                let mut w1 = self.manager_event[1].load(Ordering::Relaxed).to_le_bytes();
                w1[4..8].copy_from_slice(&prev_qos.to_le_bytes());
                self.manager_event[1].store(u64::from_le_bytes(w1), Ordering::Relaxed);
            }
            if note.udata != 0 {
                self.udata.store(note.udata, Ordering::Relaxed);
            }
            self.clear.store(flags & 0x0020 != 0, Ordering::Relaxed);
        }
        if note.data != 0 {
            self.data.store(note.data, Ordering::Relaxed);
        }
        let control = note.fflags & NOTE_FFCTRLMASK;
        let value = note.fflags & NOTE_FFLAGSMASK;
        let mut stored = self.fflags.load(Ordering::Relaxed);
        match control {
            NOTE_FFAND => stored &= value,
            NOTE_FFOR => stored |= value,
            NOTE_FFCOPY => stored = value,
            _ => {}
        }
        self.fflags.store(stored, Ordering::Relaxed);
        if note.fflags & NOTE_TRIGGER != 0 {
            self.user_triggered.store(true, Ordering::Release);
            self.signal_manager();
        }
        if flags & EV_ENABLE != 0 {
            self.enabled.store(true, Ordering::Release);
        } else if flags & EV_DISABLE != 0 {
            self.enabled.store(false, Ordering::Release);
        }
        Ok(())
    }
}

fn copy_in_event(read: CopyIn, process: &Process, address: u64) -> Result<[u8; 72], u32> {
    let mut event = [0u8; KEVENT_QOS_SIZE];
    let error = unsafe {
        read(
            process.host_context,
            address,
            event.as_mut_ptr(),
            event.len(),
        )
    };
    (error == 0).then_some(event).ok_or(EFAULT)
}

fn copy_out_event(
    write: CopyOut,
    process: &Process,
    address: u64,
    event: &[u8; 72],
) -> Result<(), u32> {
    let error = unsafe { write(process.host_context, address, event.as_ptr(), event.len()) };
    (error == 0).then_some(()).ok_or(EFAULT)
}

fn log_rejected_event(process: &Process, event: &[u8; KEVENT_QOS_SIZE], workloop: bool, error: u32) {
    let Some(console) = process.console else {
        return;
    };
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut message = [b' '; 6 + 24 * 3 + 1];
    message[0] = b'K';
    message[1] = b'V';
    message[2] = if workloop { b'W' } else { b'Q' };
    message[3] = HEX[((error >> 4) & 15) as usize];
    message[4] = HEX[(error & 15) as usize];
    message[5] = b' ';
    for (index, byte) in event[..24].iter().copied().enumerate() {
        let at = 6 + index * 3;
        message[at] = HEX[(byte >> 4) as usize];
        message[at + 1] = HEX[(byte & 15) as usize];
        message[at + 2] = b' ';
    }
    message[message.len() - 1] = b'\n';
    unsafe {
        console(process.host_context, 2, message.as_ptr(), message.len());
    }
}

fn receipt(mut event: [u8; 72], error: u32) -> [u8; 72] {
    let flags = u16::from_le_bytes(event[10..12].try_into().unwrap()) | EV_ERROR;
    event[10..12].copy_from_slice(&flags.to_le_bytes());
    write_u64(&mut event, 32, error as u64);
    event
}

/// Handle the audited `kevent_qos` workqueue control path.
///
/// `Ok(count)` is the Darwin syscall result; `Err(errno)` sets BSD carry.
/// `None` leaves the call on the runtime's normal unsupported path.
pub(super) fn qos(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    dispatch_changes(process, frame, false)
}

/// Handle dynamic workloop control through `kevent_id`.
pub(super) fn id(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    if frame.arguments[0] == 0 {
        return Some(Err(EINVAL));
    }
    dispatch_changes(process, frame, true)
}

fn log_rejected_header(process: &Process, frame: &TrapFrame, workloop: bool, reason: u32) {
    let Some(console) = process.console else {
        return;
    };
    let msg = format!(
        "KVH{} r={} id=0x{:x} nc={} ne={} a5=0x{:x} a6=0x{:x} fl=0x{:x}\n",
        if workloop { 'W' } else { 'Q' },
        reason,
        frame.arguments[0],
        frame.arguments[2] as i32,
        frame.arguments[4] as i32,
        frame.arguments[5],
        frame.arguments[6],
        frame.arguments[7] as u32
    );
    unsafe {
        console(process.host_context, 2, msg.as_ptr(), msg.len());
    }
}

fn dispatch_changes(
    process: &Process,
    frame: &TrapFrame,
    workloop: bool,
) -> Option<Result<u64, u32>> {
    let (Some(read), Some(write)) = (process.copy_in, process.copy_out) else {
        return None;
    };
    let flags = frame.arguments[7] as u32;
    let required = if workloop {
        KEVENT_FLAG_WORKLOOP
    } else {
        KEVENT_FLAG_WORKQ
    };
    if flags & required == 0 || flags & !(KEVENT_FLAG_USER | KEVENT_FLAG_WORKLOOP_ALLOWED) != 0 {
        log_rejected_header(process, frame, workloop, 1);
        return None;
    }
    if workloop && flags & KEVENT_FLAG_WORKQ != 0 {
        log_rejected_header(process, frame, workloop, 2);
        return Some(Err(EINVAL));
    }
    if !workloop && flags & KEVENT_FLAG_WORKLOOP != 0 {
        log_rejected_header(process, frame, workloop, 3);
        return Some(Err(EINVAL));
    }

    let nchanges = frame.arguments[2] as u32 as i32;
    let nevents = frame.arguments[4] as u32 as i32;
    if !(0..=MAX_CHANGES).contains(&nchanges) || !(0..=MAX_EVENTS).contains(&nevents) {
        log_rejected_header(process, frame, workloop, 4);
        return Some(Err(EINVAL));
    }
    let workloop_drain = workloop && flags & KEVENT_FLAG_PARKING != 0;
    if (frame.arguments[5] != 0 || frame.arguments[6] != 0)
        && flags & KEVENT_FLAG_ERROR_EVENTS == 0
        && !workloop_drain
    {
        log_rejected_header(process, frame, workloop, 5);
        return Some(Err(ENOTSUP));
    }
    if nevents > 0 && flags & KEVENT_FLAG_ERROR_EVENTS == 0 && !workloop_drain {
        log_rejected_header(process, frame, workloop, 6);
        // XNU rejects event requests against the process workqueue unless the
        // caller only asked for registration receipts.
        return Some(Err(EINVAL));
    }
    if nchanges > 0 && frame.arguments[1] == 0 {
        return Some(Err(EFAULT));
    }

    let mut output_address = frame.arguments[3];
    let mut stored_error = 0;
    let mut output_count = 0;
    for index in 0..nchanges {
        let address = frame.arguments[1].wrapping_add(index as u64 * KEVENT_QOS_SIZE as u64);
        let event = match copy_in_event(read, process, address) {
            Ok(event) => event,
            Err(error) => return Some(Err(error)),
        };
        let note = match UserNote::from_bytes(&event) {
            Some(note) => note,
            None => {
                log_rejected_event(process, &event, workloop, ENOTSUP);
                return Some(Err(ENOTSUP));
            }
        };
        let apply = || {
            if note.filter == EVFILT_MACHPORT {
                let wl_id = if workloop {
                    frame.arguments[0]
                } else {
                    State::ANON_MACHPORT_WORKLOOP
                };
                let res = process
                    .workqueue
                    .apply_machport(process, wl_id, note, &event);
                super::flight::record_machport_ev(
                    process.pid,
                    threads::id(process),
                    wl_id,
                    note.ident,
                    note.fflags,
                    res.err().map(|e| e as i32).unwrap_or(0),
                );
                if super::trace_ctl::enabled(super::trace_ctl::TRACE_MACH, process.pid, None)
                    || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some())
                {
                    eprintln!(
                        "[kevent] pid={} apply_machport wl={wl_id:#x} port={:#x} flags={:#x} res={res:?}",
                        process.pid, note.ident, note.flags
                    );
                }
                if let Err(err) = res {
                    super::xpc::console_line(
                        process,
                        format_args!(
                            "VPM kevent machport ERR: pid={} wl=0x{:x} port=0x{:x} flags=0x{:x} err={}",
                            process.pid, frame.arguments[0], note.ident, note.flags, err
                        ),
                    );
                }
                return res;
            }
            if note.filter == EVFILT_TIMER {
                return process.workqueue.apply_timer(process, &event);
            }
            let command = note.fflags & NOTE_WL_COMMANDS_MASK;
            if super::trace_ctl::wl_enabled(process.pid)
                && note.filter == EVFILT_WORKLOOP
                && matches!(command, NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE)
            {
                let ext0 = read_u64(&event, 48);
                let ext1 = read_u64(&event, 56);
                let ext2 = read_u64(&event, 64);
                let mut cur = [0u8; 8];
                if ext0 != 0 && ext0.is_multiple_of(8) {
                    let _ = unsafe { read(process.host_context, ext0, cur.as_mut_ptr(), 8) };
                }
                eprintln!(
                    "[kevent] pid={} wl={:#x} ident={:#x} flags={:#x} fflags={:#x} cmd={command:#x} ext=({ext0:#x},{ext1:#x},{ext2:#x}) cur={:#x}",
                    process.pid,
                    frame.arguments[0],
                    note.ident,
                    note.flags,
                    note.fflags,
                    u64::from_le_bytes(cur)
                );
            }
            if note.filter == EVFILT_WORKLOOP
                && note.fflags & NOTE_WL_DISCOVER_INTERMEDIATE != 0
            {
                if command == NOTE_WL_SYNC_WAKE && workloop && frame.arguments[0] != note.ident {
                    let _ = process.workqueue.sync.change(
                        (frame.arguments[0], note.ident),
                        note.flags,
                        command,
                        threads::id(process),
                    );
                }
                let wl_id = if workloop { frame.arguments[0] } else { 0 };
                return process.workqueue.apply_event(wl_id, note, &event);
            }
            if note.filter != EVFILT_WORKLOOP
                || !matches!(command, NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE)
            {
                let wl_id = if workloop { frame.arguments[0] } else { 0 };
                return process.workqueue.apply_event(wl_id, note, &event);
            }
            // XNU only permits a blocking registration as the last change,
            // with a free error-event output slot on a dynamic workloop.
            if !workloop
                || (command == 4
                    && (index + 1 != nchanges
                        || flags & KEVENT_FLAG_ERROR_EVENTS == 0
                        || output_count >= nevents))
            {
                return Err(ENOTSUP);
            }
            let waiter = process.workqueue.sync.change(
                (frame.arguments[0], note.ident),
                note.flags,
                command,
                threads::id(process),
            )?;
            if let Some(waiter) = waiter {
                workloop_sync::wait(
                    &waiter,
                    &process.stopping,
                    process.wait_leave,
                    process.wait_enter,
                )?;
            }
            Ok(())
        };
        let result = if note.filter == EVFILT_WORKLOOP && read_u64(&event, 48) != 0 {
            // XNU EV_EXTIDX_WL_ADDR/MASK/VALUE debounce: no request is
            // registered when userspace queue state has changed.
            let mut bytes = [0u8; 8];
            let addr = read_u64(&event, 48);
            let error = if !addr.is_multiple_of(8)
                || unsafe { read(process.host_context, addr, bytes.as_mut_ptr(), 8) } != 0
            {
                Some(EFAULT)
            } else if (u64::from_le_bytes(bytes) ^ read_u64(&event, 64)) & read_u64(&event, 56) != 0
            {
                Some(70) // ESTALE
            } else {
                None
            };
            match error {
                Some(70) if note.fflags & 0x100 != 0 => {
                    if super::trace_ctl::wl_enabled(process.pid)
                        && (note.fflags & NOTE_WL_COMMANDS_MASK) == NOTE_WL_SYNC_WAKE
                    {
                        eprintln!(
                            "[kevent] ESTALE-ignored SYNC_WAKE pid={} wl={:#x} ident={:#x} fflags={:#x}",
                            process.pid, frame.arguments[0], note.ident, note.fflags
                        );
                    }
                    Ok(())
                }
                Some(error) => {
                    if super::trace_ctl::wl_enabled(process.pid) {
                        eprintln!(
                            "[kevent] wl-err={error} pid={} wl={:#x} ident={:#x} fflags={:#x}",
                            process.pid, frame.arguments[0], note.ident, note.fflags
                        );
                    }
                    Err(error)
                }
                None => apply(),
            }
        } else {
            apply()
        };
        if note.filter == EVFILT_WORKLOOP {
            let wl_cmd = note.fflags & NOTE_WL_COMMANDS_MASK;
            if matches!(wl_cmd, NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE) {
                super::flight::record_wl_sync(
                    process.pid,
                    threads::id(process),
                    wl_cmd == NOTE_WL_SYNC_WAKE,
                    if workloop { frame.arguments[0] } else { 0 },
                    note.ident,
                    note.fflags,
                    result.err().map(|e| e as i32).unwrap_or(0),
                );
            }
        }
        if let Err(error) = result {
            // ESTALE (70) on EVFILT_WORKLOOP is normal XNU debounce when userspace
            // changed dq_state concurrently; avoid spamming stderr[fatal].
            if !(note.filter == EVFILT_WORKLOOP && error == 70) {
                log_rejected_event(process, &event, workloop, error);
            }
        }
        let wants_receipt = note.flags & EV_RECEIPT != 0 || result.is_err();
        if wants_receipt && output_count < nevents {
            if output_address == 0 {
                return Some(Err(EFAULT));
            }
            let error = result.err().unwrap_or(0);
            if let Err(error) =
                copy_out_event(write, process, output_address, &receipt(event, error))
            {
                return Some(Err(error));
            }
            output_address = output_address.wrapping_add(KEVENT_QOS_SIZE as u64);
            output_count += 1;
        } else if let Err(error) = result {
            stored_error = error;
        }
    }
    if nchanges > 0 && stored_error == 0 {
        process.workqueue.wake_workers();
    }
    Some(if stored_error == 0 {
        Ok(output_count as u64)
    } else {
        Err(stored_error)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_workqueue_epoch(process: *const Process) -> u64 {
    process.as_ref().map(|p| p.workqueue.wake_epoch()).unwrap_or(0)
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_wait_workqueue(
    process: *const Process,
    observed_epoch: u64,
    timeout_ms: u32,
) {
    if let Some(process) = process.as_ref() {
        let effective_ms = process.workqueue.compute_idle_wait_ms(process, timeout_ms);
        process.workqueue.wait_workers(observed_epoch, effective_ms);
    }
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_wake_workqueue(process: *const Process) {
    if let Some(process) = process.as_ref() {
        process.workqueue.wake_all_workers();
    }
}

/// # Safety
/// The process is live; output points to 72 writable bytes. Consume only
/// outside guest execution while holding the native scheduler gate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_workloop_event(
    process: *const Process,
    output: *mut u8,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    if output.is_null() {
        return false;
    }
    if let Ok(now) = clock_now(process) {
        if process.ports.has_expired_timer(now) {
            super::semwait::notify_signal(process);
        }
    }
    if process.workqueue.pop_timer(process, output) {
        return true;
    }
    let mut guard = process
        .workqueue
        .workloop_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let wl_hwm = process
        .workqueue
        .workloop_hwm
        .load(Ordering::Acquire)
        .min(WORKLOOP_CAPACITY);
    for index in 0..wl_hwm {
        let slot = &process.workqueue.workloop_requests[index];
        let lease_hwm = process
            .workqueue
            .machport_lease_hwm
            .load(Ordering::Acquire)
            .min(MACHPORT_CAPACITY);
        let ident = slot.load(Ordering::Acquire);
        if ident == 0
            || ident & LEASED != 0
            || process.workqueue.machport_leases[..lease_hwm]
                .iter()
                .any(|lease| lease.load(Ordering::Acquire) == (ident & IDENT_MASK))
        {
            continue;
        }
        let mut bytes = [0u8; KEVENT_QOS_SIZE];
        for (i, word) in process.workqueue.workloop_events[index].iter().enumerate() {
            write_u64(&mut bytes, i * 8, word.load(Ordering::Relaxed));
        }
        // Re-validate libdispatch's userspace workloop state (`EV_EXTIDX_WL_ADDR`
        // at offset 48, `WL_MASK` at 56, `WL_VALUE` at 64) before delivering a
        // queued or redriven `EVFILT_WORKLOOP` upcall. Drop `workloop_lock` before
        // invoking guest `copy_in` FFI. A concurrent poke of the same workloop
        // invalidates this sample even if it reused the same slot and QoS.
        let wl_addr = read_u64(&bytes, 48);
        let wl_mask = read_u64(&bytes, 56);
        let wl_value = read_u64(&bytes, 64);
        if wl_addr != 0 && wl_addr.is_multiple_of(8) && wl_mask & 1 != 0 {
            if let Some(read) = process.copy_in {
                let generation = &process.workqueue.workloop_generations[index];
                let observed = generation.load(Ordering::Relaxed);
                drop(guard);
                let mut state_bytes = [0u8; 8];
                let read_rc =
                    unsafe { read(process.host_context, wl_addr, state_bytes.as_mut_ptr(), 8) };
                guard = process
                    .workqueue
                    .workloop_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let cur_lease_hwm = process
                    .workqueue
                    .machport_lease_hwm
                    .load(Ordering::Acquire)
                    .min(MACHPORT_CAPACITY);
                if slot.load(Ordering::Acquire) != ident
                    || generation.load(Ordering::Relaxed) != observed
                    || process.workqueue.machport_leases[..cur_lease_hwm]
                        .iter()
                        .any(|lease| lease.load(Ordering::Acquire) == (ident & IDENT_MASK))
                {
                    continue;
                }
                if read_rc == 0 {
                    const WL_STATE_MASK: u64 = 0x0000_0060_0000_0001;
                    const WL_STATE_EXPECTED: u64 = 0x0000_0020_0000_0001;
                    let cur = u64::from_le_bytes(state_bytes);
                    // While a sync owner drains the workloop in userspace (low 30 lock-owner bits),
                    // keep the pending NOTE_WL_THREAD_REQUEST intact until ownership ends (XNU).
                    let lock_owner = (cur as u32) & !3u32;
                    if lock_owner != 0 {
                        continue;
                    }
                    let stale = ((wl_value & WL_STATE_MASK) == WL_STATE_EXPECTED
                        && (cur & WL_STATE_MASK) != WL_STATE_EXPECTED)
                        || ((wl_value & 1) == 1 && (cur & 1) == 0);
                    if stale {
                        slot.store(0, Ordering::Release);
                        continue;
                    }
                }
            }
        }
        // Deliver the actual registered userspace-work knote, with command
        // modifiers removed. This is not a dummy event to force a callback.
        write_u64(&mut bytes, 0, ident);
        bytes[8..10].copy_from_slice(&EVFILT_WORKLOOP.to_le_bytes());
        let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
            & !(EV_ADD | EV_DELETE | EV_RECEIPT);
        bytes[10..12].copy_from_slice(&flags.to_le_bytes());
        bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len());
        slot.store(ident | LEASED, Ordering::Release);
        return true;
    }
    drop(guard);
    false
}

/// # Safety
/// Call while holding the guest gate after this workloop's upcall parks.
#[no_mangle]
pub unsafe extern "C" fn hm_process_finish_workloop(process: *const Process, ident: u64) {
    let Some(process) = process.as_ref() else {
        return;
    };
    let _guard = process
        .workqueue
        .workloop_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let lease_hwm = process
        .workqueue
        .machport_lease_hwm
        .load(Ordering::Acquire)
        .min(MACHPORT_CAPACITY);
    for slot in &process.workqueue.machport_leases[..lease_hwm] {
        if slot.load(Ordering::Acquire) == ident {
            slot.store(0, Ordering::Release);
        }
    }
    let wl_hwm = process
        .workqueue
        .workloop_hwm
        .load(Ordering::Acquire)
        .min(WORKLOOP_CAPACITY);
    for slot in &process.workqueue.workloop_requests[..wl_hwm] {
        let value = slot.load(Ordering::Acquire);
        if value & IDENT_MASK == ident && value & LEASED != 0 {
            let next = if value & REDRIVE != 0 { ident } else { 0 };
            slot.store(next, Ordering::Release);
            return;
        }
    }
}

/// Return a ready, enabled dynamic workloop without consuming its readiness.
/// Zero means no schedulable Machport workloop. Ordinary and Machport leases
/// are both respected, so an idle workloop can be discovered without faking a
/// userspace thread request.
/// # Safety
/// The process is live and native guest execution is serialized by its gate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_next_machport_workloop(process: *const Process) -> u64 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    process.workqueue.next_machport_workloop(process)
}

impl State {
    fn has_ready_pty_read(&self, process: &Process) -> bool {
        if self.manager_leased.load(Ordering::Acquire) {
            return false;
        }
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        for registration in &self.machports[..mp_hwm] {
            if registration.workloop.load(Ordering::Acquire) == Self::ANON_MACHPORT_WORKLOOP
                && registration.flags.load(Ordering::Acquire) & u32::from(EV_DISABLE) == 0
            {
                let ident = registration.ident.load(Ordering::Acquire) as u32;
                if registration.ready.load(Ordering::Acquire)
                    || (ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident))
                {
                    return true;
                }
            }
        }
        if let Ok(regs) = self.pty_reads.try_lock() {
            if regs.iter().any(|r| {
                r.workloop == 0
                    && r.enabled
                    && poll_readable_fd(process, r.ident as u32).is_some()
            }) {
                return true;
            }
        }
        if let Ok(regs) = self.proc_watches.try_lock() {
            if regs.iter().any(|r| {
                if r.workloop != 0 || !r.enabled {
                    return false;
                }
                let mut ex = r.seen_execs;
                let mut fk = r.seen_forks;
                let mut dx = r.delivered_exit;
                super::vpm_proc::poll_proc_watch(r.ident, r.fflags, &mut ex, &mut fk, &mut dx)
                    .is_some()
            }) {
                return true;
            }
        }
        if let Ok(regs) = self.signal_watches.try_lock() {
            if regs
                .iter()
                .any(|r| r.workloop == 0 && r.enabled && r.pending_count > 0)
            {
                return true;
            }
        }
        false
    }

    fn pop_ready_pty_read(
        &self,
        process: &Process,
        output: *mut u8,
        data_bottom: u64,
        data_size: u64,
        mut data_left: Option<&mut u64>,
    ) -> bool {
        if self.manager_leased.swap(true, Ordering::AcqRel) {
            return false;
        }
        let mp_hwm = self.machport_hwm.load(Ordering::Acquire).min(MACHPORT_CAPACITY);
        for registration in &self.machports[..mp_hwm] {
            let reg_flags = registration.flags.load(Ordering::Acquire);
            if registration.workloop.load(Ordering::Acquire) != Self::ANON_MACHPORT_WORKLOOP
                || reg_flags & u32::from(EV_DISABLE) != 0
            {
                continue;
            }
            let ident = registration.ident.load(Ordering::Acquire) as u32;
            let was_ready = registration.ready.swap(false, Ordering::AcqRel);
            let has_vpm = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            if !was_ready && !has_vpm {
                continue;
            }
            let mut bytes = [0u8; KEVENT_QOS_SIZE];
            for (i, word) in registration.event.iter().enumerate() {
                write_u64(&mut bytes, i * 8, word.load(Ordering::Relaxed));
            }
            let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | EV_VANISHED);
            bytes[10..12].copy_from_slice(&flags.to_le_bytes());
            if !super::xpc::complete_machport_event_with_data(
                process,
                &mut bytes,
                data_bottom,
                data_size,
                data_left.as_deref_mut(),
            ) {
                continue;
            }
            let has_more = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            super::flight::record_machport_ev(
                process.pid,
                threads::id(process),
                Self::ANON_MACHPORT_WORKLOOP,
                u64::from(ident),
                reg_flags,
                0,
            );
            if super::trace_ctl::enabled(super::trace_ctl::TRACE_MACH, process.pid, None)
                || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some())
            {
                eprintln!(
                    "[kevent] pid={} mp fire wl=mgr ident={ident:#x} reg_flags={reg_flags:#x} has_more={has_more}",
                    process.pid
                );
            }
            if reg_flags & (u32::from(EV_DISPATCH) | u32::from(EV_ONESHOT)) != 0 {
                if std::env::var_os("HM_TEST_REARM_MP").is_some()
                    && reg_flags & u32::from(EV_ONESHOT) == 0
                {
                    if has_more {
                        registration.ready.store(true, Ordering::Release);
                    }
                } else {
                    registration
                        .flags
                        .fetch_or(u32::from(EV_DISABLE), Ordering::Release);
                }
            } else if has_more {
                registration.ready.store(true, Ordering::Release);
            }
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
            return true;
        }
        if let Ok(mut regs) = self.pty_reads.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != 0 || !reg.enabled {
                    continue;
                }
                let Some((avail, is_eof)) = poll_readable_fd(process, reg.ident as u32) else {
                    continue;
                };
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_READ.to_le_bytes());
                let mut flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                if is_eof {
                    flags |= EV_EOF;
                }
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                write_u64(&mut bytes, 32, avail);
                if (flags & (0x0080 | EV_ONESHOT) != 0) || (is_eof && avail == 0 && (flags & 0x0020) != 0) {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        if let Ok(mut regs) = self.proc_watches.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != 0 || !reg.enabled {
                    continue;
                }
                let Some((fired, data)) = super::vpm_proc::poll_proc_watch(
                    reg.ident,
                    reg.fflags,
                    &mut reg.seen_execs,
                    &mut reg.seen_forks,
                    &mut reg.delivered_exit,
                ) else {
                    continue;
                };
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_PROC.to_le_bytes());
                let mut flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                if (fired & 0x8000_0000) != 0 {
                    flags |= EV_EOF | EV_ONESHOT;
                }
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                bytes[24..28].copy_from_slice(&fired.to_le_bytes());
                write_u64(&mut bytes, 32, data as u64);
                if (flags & (0x0080 | EV_ONESHOT) != 0) || reg.delivered_exit {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        if let Ok(mut regs) = self.signal_watches.try_lock() {
            for reg in regs.iter_mut() {
                if reg.workloop != 0 || !reg.enabled || reg.pending_count == 0 {
                    continue;
                }
                let count = std::mem::take(&mut reg.pending_count);
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&EVFILT_SIGNAL.to_le_bytes());
                let flags = u16::from_le_bytes(bytes[10..12].try_into().unwrap())
                    & !(EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_RECEIPT | 0x0200);
                bytes[10..12].copy_from_slice(&flags.to_le_bytes());
                bytes[24..28].copy_from_slice(&0u32.to_le_bytes());
                write_u64(&mut bytes, 32, count);
                if flags & (0x0080 | EV_ONESHOT) != 0 {
                    reg.enabled = false;
                }
                unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, bytes.len()) };
                return true;
            }
        }
        self.manager_leased.store(false, Ordering::Release);
        false
    }
}

/// Return whether the process dispatch manager has a deliverable pending event.
/// This only peeks; pop consumes pending according to EV_CLEAR and leases the
/// single event-manager upcall until `hm_process_finish_manager`.
/// # Safety
/// The process is live and native guest execution is serialized by its gate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_next_manager_event(process: *const Process) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    process.workqueue.next_manager() || process.workqueue.has_ready_pty_read(process)
}

/// Pop the actual dispatch-manager EVFILT_USER event. No EVFILT_WORKLOOP or
/// direct-receive completion is synthesized. The event retains its registered
/// identity, udata, stored fflags/data and QoS/ext layout.
/// # Safety
/// The process is live and output points to 72 writable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_manager_event(
    process: *const Process,
    output: *mut u8,
) -> bool {
    hm_process_pop_manager_event_with_data(process, output, 0, 0, std::ptr::null_mut())
}

/// # Safety
/// The process is live, `output` points to 72 writable bytes, and `data_left`
/// is either null or points to a writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_manager_event_with_data(
    process: *const Process,
    output: *mut u8,
    data_bottom: u64,
    data_size: u64,
    data_left: *mut u64,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    if output.is_null() {
        return false;
    }
    let left_ref = data_left.as_mut();
    process.workqueue.pop_manager(output)
        || process
            .workqueue
            .pop_ready_pty_read(process, output, data_bottom, data_size, left_ref)
}

/// Release the single dispatch-manager upcall lease after it parks.
/// # Safety
/// The process is live and native guest execution is serialized by its gate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_finish_manager(process: *const Process) {
    let Some(process) = process.as_ref() else {
        return;
    };
    process.workqueue.finish_manager();
}

/// Release the _dispatch_mgr_q serialization lease held by a timer upcall
/// without clearing any pending EVFILT_USER manager trigger.
/// # Safety
/// The process is live and native guest execution is serialized by its gate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_finish_timer(process: *const Process) {
    let Some(process) = process.as_ref() else {
        return;
    };
    process.workqueue.finish_timer();
}

/// Pop one real EVFILT_MACHPORT readiness record and lease its workloop until
/// `hm_process_finish_workloop`. The 72-byte event keeps its port/port-set ident.
/// MACH_RCV_MSG registrations complete local FIFO receipt, or return the real
/// receive error/size/identity; readiness-only registrations leave it queued.
/// # Safety
/// The process is live and output points to 72 writable bytes. Call only while
/// holding the native guest execution gate for `workloop`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_machport_event(
    process: *const Process,
    workloop: u64,
    output: *mut u8,
) -> bool {
    hm_process_pop_machport_event_with_data(process, workloop, output, 0, 0, std::ptr::null_mut())
}

/// Pop one real EVFILT_MACHPORT readiness record with an optional workqueue
/// stack data buffer (`[data_bottom, data_bottom + data_size)`). When the
/// registered knote has `ext[0] == 0 && ext[1] == 0` with `MACH_RCV_MSG`,
/// the received message is carved from the top of the stack data region and
/// `*data_left` receives the remaining bytes from `data_bottom`.
/// # Safety
/// The process is live, `output` points to 72 writable bytes, and `data_left`
/// is either null or points to a writable `u64`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_machport_event_with_data(
    process: *const Process,
    workloop: u64,
    output: *mut u8,
    data_bottom: u64,
    data_size: u64,
    data_left: *mut u64,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    if output.is_null() || workloop == 0 {
        return false;
    }
    let left_ref = data_left.as_mut();
    process
        .workqueue
        .pop_machport(process, workloop, output, data_bottom, data_size, left_ref)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::c_void;

    const BASE: u64 = 0x1000;

    struct Memory(Vec<u8>);

    unsafe extern "C" fn copy_in(
        context: *const c_void,
        address: u64,
        output: *mut u8,
        size: usize,
    ) -> u32 {
        let memory = &*(context as *const Memory);
        let Ok(offset) = usize::try_from(address.wrapping_sub(BASE)) else {
            return EFAULT;
        };
        let Some(bytes) = memory.0.get(offset..offset.saturating_add(size)) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, size);
        0
    }

    unsafe extern "C" fn copy_out(
        context: *const c_void,
        address: u64,
        input: *const u8,
        size: usize,
    ) -> u32 {
        let memory = &mut *(context as *mut Memory);
        let Ok(offset) = usize::try_from(address.wrapping_sub(BASE)) else {
            return EFAULT;
        };
        let Some(bytes) = memory.0.get_mut(offset..offset.saturating_add(size)) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(input, bytes.as_mut_ptr(), size);
        0
    }

    fn process(memory: &mut Memory) -> Process {
        let mut process = Process::new(1, 0, 2);
        process.host_context = memory as *mut Memory as *const c_void;
        process.copy_in = Some(copy_in);
        process.copy_out = Some(copy_out);
        process
    }

    fn write_event(memory: &mut Memory, offset: usize, note: UserNote) {
        let event = &mut memory.0[offset..offset + KEVENT_QOS_SIZE];
        write_u64(event, 0, note.ident);
        event[8..10].copy_from_slice(&note.filter.to_le_bytes());
        event[10..12].copy_from_slice(&note.flags.to_le_bytes());
        write_u64(event, 16, note.udata);
        event[24..28].copy_from_slice(&note.fflags.to_le_bytes());
        write_u64(event, 32, note.data);
    }

    fn frame(changes: u64, nchanges: u64, events: u64, nevents: u64, flags: u64) -> TrapFrame {
        TrapFrame {
            number: 374,
            arguments: [
                -1i64 as u64,
                changes,
                nchanges,
                events,
                nevents,
                0,
                0,
                flags,
            ],
            ..Default::default()
        }
    }

    fn manager_note(flags: u16, fflags: u32) -> UserNote {
        UserNote {
            ident: 1,
            filter: EVFILT_USER,
            flags,
            fflags,
            data: 0,
            udata: !7,
        }
    }

    fn register_manager(process: &Process, memory: &mut Memory, flags: u16, fflags: u32) {
        let note = manager_note(flags, fflags);
        write_event(memory, 0, note);
        memory.0[12..16].copy_from_slice(&0x21ffu32.to_le_bytes());
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x23);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);
    }

    fn register_machport(
        process: &Process,
        memory: &mut Memory,
        workloop: u64,
        port: u32,
        flags: u16,
    ) -> TrapFrame {
        let mut note = manager_note(flags, 0);
        note.filter = EVFILT_MACHPORT;
        note.ident = port as u64;
        write_event(memory, 0, note);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        trap
    }

    fn send_local_message(process: &Process, memory: &mut Memory, port: u32, id: u32) -> u32 {
        for (index, value) in [0x13, 24, port, 0, 0, id].into_iter().enumerate() {
            memory.0[0x200 + index * 4..0x200 + index * 4 + 4]
                .copy_from_slice(&value.to_le_bytes());
        }
        let frame = TrapFrame {
            number: -47,
            arguments: [
                BASE + 0x200,
                0x4_0000_0011,
                (24 << 32) | 0x13,
                port as u64,
                (id as u64) << 32,
                0,
                0,
                0,
            ],
            ..Default::default()
        };
        super::super::xpc::send_local(process, &frame, BASE + 0x200, 24)
    }

    #[test]
    fn sync_wait_prepost_and_shutdown_use_dynamic_workloop_receipts() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let process = process(&mut memory);
        let mut note = manager_note(EV_ADD | EV_DISABLE, 8);
        note.filter = EVFILT_WORKLOOP;
        note.ident = 0x1203;
        note.udata = 0x4000;
        write_event(&mut memory, 0, note);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = 0x4000;
        assert!(process.dispatch(&mut trap)); // wake before the wait is posted
        assert_eq!(trap.result[0], 0);
        note.fflags = 4;
        write_event(&mut memory, 0, note);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 0);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        note.ident += 4; // a different waiter cannot consume the prepost
        write_event(&mut memory, 0, note);
        process.stopping.store(true, Ordering::Release);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 1);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 4); // EINTR, not successful wake
        let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
        assert_ne!(flags & EV_ERROR, 0);
        trap.arguments[4] = 0; // blocking register requires an error output slot
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], u64::from(ENOTSUP));
        assert_ne!(trap.nzcv & super::super::CARRY, 0);
    }

    #[test]
    fn workloop_delivery_preserves_event_and_leases_until_park() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let process = process(&mut memory);
        let mut note = manager_note(EV_ADD | EV_ENABLE, 0x111);
        note.filter = EVFILT_WORKLOOP;
        note.ident = 0x4000;
        note.udata = 0x1234;
        write_event(&mut memory, 0, note);
        memory.0[12..16].copy_from_slice(&0x800008ffu32.to_le_bytes());
        write_u64(&mut memory.0, 48, BASE + 0x200);
        write_u64(&mut memory.0, 56, 1);
        write_u64(&mut memory.0, 64, 1);
        write_u64(&mut memory.0, 0x200, 1);
        let mut trap = frame(BASE, 1, 0, 0, 0x403);
        trap.number = 375;
        trap.arguments[0] = 0x4000;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 0);
        let mut event = [0u8; 72];
        unsafe {
            assert!(hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            assert_eq!(read_u64(&event, 0), 0x4000);
            assert_eq!(read_u64(&event, 16), 0x1234);
            assert_eq!(
                u32::from_le_bytes(event[12..16].try_into().unwrap()),
                0x800008ff
            );
            assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 1);
            assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            // Updating an active workloop must not admit a second servicer.
            assert!(process.dispatch(&mut trap));
            assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            hm_process_finish_workloop(&process, 0x4000);
            assert!(hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            hm_process_finish_workloop(&process, 0x4000);
            assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            // A stale update with IGNORE_ESTALE must not enqueue work.
            write_u64(&mut memory.0, 0x200, 0);
            assert!(process.dispatch(&mut trap));
            assert_eq!(trap.result[0], 0);
            assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
            note.fflags = 1;
            write_event(&mut memory, 0, note);
            write_u64(&mut memory.0, 48, BASE + 0x200);
            write_u64(&mut memory.0, 56, 1);
            write_u64(&mut memory.0, 64, 1);
            assert!(process.dispatch(&mut trap));
            assert_eq!(trap.result[0], 70);
            assert!(!hm_process_pop_workloop_event(&process, event.as_mut_ptr()));
        }
    }

    #[test]
    fn workloop_requests_preserve_manager_and_each_other() {
        let state = State::default();
        state
            .apply(manager_note(EV_ADD | 0x20, NOTE_TRIGGER))
            .unwrap();
        let mut request = manager_note(EV_ADD, 1);
        request.filter = EVFILT_WORKLOOP;
        let last_ident = 1 + WORKLOOP_CAPACITY as u64;
        for ident in 2..=last_ident {
            request.ident = ident;
            state.apply(request).unwrap();
        }
        // Duplicate registration does not consume another slot.
        state.apply(request).unwrap();
        request.ident = last_ident + 1;
        assert_eq!(state.apply(request), Err(35));
        assert_eq!(state.ident.load(Ordering::Acquire), 1);
        assert!(state.pending.load(Ordering::Acquire));
        assert!(state.clear.load(Ordering::Acquire));
        request.ident = 5;
        request.flags = EV_DELETE;
        state.apply(request).unwrap();
        request.ident = last_ident + 1;
        request.flags = EV_ADD;
        state.apply(request).unwrap();
        let ids: Vec<_> = state
            .workloop_requests
            .iter()
            .map(|slot| slot.load(Ordering::Acquire))
            .collect();
        assert!(!ids.contains(&5));
        assert!(ids.contains(&2) && ids.contains(&last_ident) && ids.contains(&(last_ident + 1)));
    }

    #[test]
    fn concurrent_workloop_pokes_never_race_into_eagain_or_leak_slots() {
        use std::thread;

        #[derive(Clone, Copy)]
        struct SendProcess(*const Process);
        impl SendProcess {
            fn ptr(self) -> *const Process {
                self.0
            }
        }
        unsafe impl Sync for SendProcess {}
        unsafe impl Send for SendProcess {}

        let mut memory = Memory(vec![0; 0x200]);
        let process = process(&mut memory);
        let shared = SendProcess(&process);

        thread::scope(|scope| {
            let poker = scope.spawn(move || {
                let proc_ref = unsafe { &*shared.ptr() };
                let mut request = manager_note(EV_ADD, 1);
                request.filter = EVFILT_WORKLOOP;
                for round in 0..400u64 {
                    for ident in 1..=16u64 {
                        request.ident = 0x1000 + ident + (round % 4) * 16;
                        proc_ref
                            .workqueue
                            .apply(request)
                            .expect("concurrent workloop poke must not fail with EAGAIN");
                    }
                }
            });

            let worker = scope.spawn(move || {
                let mut event = [0u8; KEVENT_QOS_SIZE];
                for _ in 0..20_000 {
                    unsafe {
                        if hm_process_pop_workloop_event(shared.ptr(), event.as_mut_ptr()) {
                            let ident = read_u64(&event, 0);
                            hm_process_finish_workloop(shared.ptr(), ident);
                        } else {
                            thread::yield_now();
                        }
                    }
                }
            });

            poker.join().unwrap();
            worker.join().unwrap();
        });

        // Drain any remaining queued or redriven workloops and verify zero slots leak.
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            while hm_process_pop_workloop_event(&process, event.as_mut_ptr()) {
                let ident = read_u64(&event, 0);
                hm_process_finish_workloop(&process, ident);
            }
        }
        assert!(process
            .workqueue
            .workloop_requests
            .iter()
            .all(|slot| slot.load(Ordering::Acquire) == 0));
    }

    #[test]
    fn pop_workloop_request_cannot_consume_manager_event_or_lose_null_output() {
        let mut memory = Memory(vec![0; 0x200]);
        let process = process(&mut memory);
        process
            .workqueue
            .apply(manager_note(EV_ADD, NOTE_TRIGGER))
            .unwrap();
        let mut output = [99u8; 72];
        unsafe {
            assert!(!hm_process_pop_workloop_event(
                &process,
                output.as_mut_ptr()
            ));
            assert_eq!(output, [99; 72]);
            let mut request = manager_note(EV_ADD, 1);
            request.filter = EVFILT_WORKLOOP;
            request.ident = 42;
            process.workqueue.apply(request).unwrap();
            assert!(!hm_process_pop_workloop_event(
                &process,
                std::ptr::null_mut()
            ));
            assert!(hm_process_pop_workloop_event(&process, output.as_mut_ptr()));
            assert_eq!(read_u64(&output, 0), 42);
            assert!(!hm_process_pop_workloop_event(
                &process,
                output.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, 42);
        }
        assert!(process.workqueue.pending.load(Ordering::Acquire));
    }

    #[test]
    fn registers_the_dispatch_manager_user_event() {
        let mut memory = Memory(vec![0u8; 0x200]);
        write_event(&mut memory, 0, manager_note(EV_ADD | 0x20, 0));
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert!(!process.workqueue.pending.load(Ordering::Relaxed));
    }

    #[test]
    fn manager_send_local_produces_real_event_and_idle_delivery() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        register_manager(
            &process,
            &mut memory,
            EV_ADD | EV_ENABLE,
            NOTE_FFCOPY | 0x123,
        );
        unsafe {
            assert!(!hm_process_next_manager_event(&process));
        }
        assert_eq!(send_local_message(&process, &mut memory, port, 90), 0);
        unsafe {
            assert!(hm_process_next_manager_event(&process));
            assert!(hm_process_next_manager_event(&process));
        }
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            assert!(!hm_process_next_manager_event(&process));
        }
        assert_eq!(read_u64(&event, 0), 1);
        assert_eq!(
            i16::from_le_bytes(event[8..10].try_into().unwrap()),
            EVFILT_USER
        );
        assert_eq!(read_u64(&event, 16), !7);
        assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0x123);
        assert_eq!(read_u64(&event, 32), 0);
        assert_eq!(
            u32::from_le_bytes(event[12..16].try_into().unwrap()),
            0x21ff
        );
        unsafe {
            hm_process_finish_manager(&process);
            assert!(!hm_process_next_manager_event(&process));
            process.workqueue.dispatch_manager_message_arrived();
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            hm_process_finish_manager(&process);
            process.workqueue.dispatch_manager_message_arrived();
            assert!(hm_process_next_manager_event(&process));
            process.workqueue.dispatch_manager_message_consumed(true);
            assert!(!hm_process_next_manager_event(&process));
            process.workqueue.dispatch_manager_message_arrived();
            assert!(hm_process_next_manager_event(&process));
        }
    }

    #[test]
    fn manager_trigger_during_lease_is_redriven_after_park() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
        assert_eq!(send_local_message(&process, &mut memory, port, 94), 0);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            process.workqueue.dispatch_manager_message_arrived();
            hm_process_finish_manager(&process);
            assert!(hm_process_next_manager_event(&process));
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            hm_process_finish_manager(&process);
            assert!(!hm_process_next_manager_event(&process));
        }
    }

    #[test]
    fn manager_clear_disable_and_delete_control_pending_and_delivery() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        register_manager(&process, &mut memory, EV_ADD | EV_ENABLE | 0x20, 0);
        assert_eq!(send_local_message(&process, &mut memory, port, 91), 0);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            assert!(!hm_process_next_manager_event(&process));
            hm_process_finish_manager(&process);
            assert!(!hm_process_next_manager_event(&process));
        }
        assert_eq!(send_local_message(&process, &mut memory, port, 92), 0);
        register_manager(&process, &mut memory, EV_ADD | EV_DISABLE, 0);
        unsafe {
            assert!(!hm_process_next_manager_event(&process));
            assert!(!hm_process_pop_manager_event(&process, event.as_mut_ptr()));
        }
        register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
        unsafe {
            assert!(hm_process_next_manager_event(&process));
            assert!(hm_process_pop_manager_event(&process, event.as_mut_ptr()));
            hm_process_finish_manager(&process);
        }
        register_manager(&process, &mut memory, EV_DELETE, 0);
        assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
        unsafe {
            assert!(!hm_process_next_manager_event(&process));
        }
    }

    #[test]
    fn unknown_workloop_command_returns_an_error_receipt() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0100, 0);
        note.filter = EVFILT_WORKLOOP;
        write_event(&mut memory, 0, note);
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            16,
            u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        trap.number = 375;
        trap.arguments[0] = 0x607c_03c000;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), u64::from(EINVAL));
    }

    #[test]
    fn machport_process_workqueue_registration_is_explicitly_unsupported() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0080 | 0x0100 | 0x0200, 0);
        note.filter = EVFILT_MACHPORT;
        note.ident = 3;
        write_event(&mut memory, 0, note);
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            16,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), u64::from(ENOTSUP));
        assert!(!process.workqueue.present.load(Ordering::Relaxed));
    }

    #[test]
    fn machport_direct_receive_matches_native_buffer_failures() {
        let mut memory = Memory(vec![0u8; 0x800]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let mut note = manager_note(EV_ADD | EV_ENABLE, 0x0300_000e);
        note.filter = EVFILT_MACHPORT;
        note.ident = port as u64;
        assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
        for (address, capacity, expected) in [
            (0, 0, 0x1000_4004u32),
            (0xdead, 128, 0x1000_4008),
            (BASE + 0x400, 128, 0),
        ] {
            if expected == 0 {
                assert_eq!(send_local_message(&process, &mut memory, port, 93), 0);
            }
            write_event(&mut memory, 0, note);
            write_u64(&mut memory.0, 40, address);
            write_u64(&mut memory.0, 48, capacity);
            let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
            trap.number = 375;
            trap.arguments[0] = 0x4000;
            assert!(process.dispatch(&mut trap));
            assert_eq!(trap.result, [0, 0]);
            let mut event = [0u8; 72];
            unsafe {
                assert!(hm_process_pop_machport_event(
                    &process,
                    0x4000,
                    event.as_mut_ptr()
                ));
            }
            assert_eq!(
                u32::from_le_bytes(event[24..28].try_into().unwrap()),
                expected
            );
            if expected == 0x1000_4004 {
                assert_eq!(read_u64(&event, 32), u64::from(port));
                assert_eq!(read_u64(&event, 48), 24);
            }
            if expected == 0 {
                assert_eq!(read_u64(&event, 48), 76);
                assert_eq!(
                    u32::from_le_bytes(memory.0[0x414..0x418].try_into().unwrap()),
                    93
                );
                assert_eq!(
                    u32::from_le_bytes(memory.0[0x40c..0x410].try_into().unwrap()),
                    port
                );
            }
            assert_eq!(
                super::super::xpc::local_message_waiting(&process, port),
                expected == 0x1000_4004
            );
            unsafe {
                hm_process_finish_workloop(&process, 0x4000);
            }
        }
    }

    #[test]
    fn machport_registration_and_matching_send_produce_real_readiness() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let first = process.ports.construct(0x10).unwrap();
        let second = process.ports.construct(0x10).unwrap();
        let workloop = 0x4000;
        assert_eq!(
            register_machport(&process, &mut memory, workloop, first, EV_ADD | EV_ENABLE).result,
            [0, 0]
        );
        assert_eq!(
            register_machport(&process, &mut memory, workloop, second, EV_ADD | EV_ENABLE).result,
            [0, 0]
        );
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
        assert_eq!(send_local_message(&process, &mut memory, first, 77), 0);
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
        assert_eq!(read_u64(&event, 0), first as u64);
        assert_eq!(
            i16::from_le_bytes(event[8..10].try_into().unwrap()),
            EVFILT_MACHPORT
        );
        assert_eq!(read_u64(&event, 16), !7);
        assert_eq!(read_u64(&event, 32), first as u64);
        unsafe {
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, workloop);
        }
        assert_eq!(send_local_message(&process, &mut memory, second, 78), 0);
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
        assert_eq!(read_u64(&event, 0), second as u64);
    }

    #[test]
    fn next_machport_workloop_peeks_without_consuming_and_honors_lease() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x4000;
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        unsafe {
            assert_eq!(hm_process_next_machport_workloop(&process), 0);
        }
        assert_eq!(send_local_message(&process, &mut memory, port, 82), 0);
        unsafe {
            assert_eq!(hm_process_next_machport_workloop(&process), workloop);
            assert_eq!(hm_process_next_machport_workloop(&process), workloop);
        }
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            assert_eq!(hm_process_next_machport_workloop(&process), 0);
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, workloop);
            assert_eq!(hm_process_next_machport_workloop(&process), 0);
        }
        assert_eq!(send_local_message(&process, &mut memory, port, 83), 0);
        unsafe {
            assert_eq!(hm_process_next_machport_workloop(&process), workloop);
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, workloop);
        }
    }

    #[test]
    fn machport_disable_enable_and_delete_control_readiness() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x4000;
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        assert_eq!(send_local_message(&process, &mut memory, port, 79), 0);
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_DISABLE);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        unsafe {
            assert!(hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&process, workloop);
        }
        register_machport(&process, &mut memory, workloop, port, EV_DELETE);
        assert_eq!(send_local_message(&process, &mut memory, port, 80), 0);
        unsafe {
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
    }

    #[test]
    fn machport_capacity_and_invalid_rights_return_real_errors() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        for workloop in 1..=MACHPORT_CAPACITY as u64 {
            assert_eq!(
                register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE).result,
                [0, 0]
            );
        }
        let full = register_machport(
            &process,
            &mut memory,
            MACHPORT_CAPACITY as u64 + 1,
            port,
            EV_ADD | EV_ENABLE | EV_RECEIPT,
        );
        assert_eq!(full.result, [1, 0]);
        assert_eq!(read_u64(&memory.0, 0x120), 35);
        let invalid = register_machport(
            &process,
            &mut memory,
            MACHPORT_CAPACITY as u64 + 2,
            0xdead,
            EV_ADD | EV_ENABLE | EV_RECEIPT,
        );
        assert_eq!(invalid.result, [1, 0]);
        assert_eq!(read_u64(&memory.0, 0x120), u64::from(ENOENT));
    }

    #[test]
    fn full_local_queue_does_not_create_additional_machport_readiness() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x4000;
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        let cap = crate::darwin::xpc::LOCAL_MESSAGE_CAPACITY as u32;
        for id in 0..cap {
            assert_eq!(send_local_message(&process, &mut memory, port, id), 0);
            unsafe {
                assert!(hm_process_pop_machport_event(
                    &process,
                    workloop,
                    event.as_mut_ptr()
                ));
                hm_process_finish_workloop(&process, workloop);
            }
        }
        assert_eq!(
            send_local_message(&process, &mut memory, port, cap),
            0x1000_0004
        );
        unsafe {
            assert!(!hm_process_pop_machport_event(
                &process,
                workloop,
                event.as_mut_ptr()
            ));
        }
    }

    #[test]
    fn machport_arrival_preserves_gate_balance_while_waking_local_receive() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        static ENTERED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn leave() {
            LEFT.fetch_add(1, AtomicOrdering::SeqCst);
        }
        unsafe extern "C" fn enter() {
            ENTERED.fetch_add(1, AtomicOrdering::SeqCst);
        }
        let mut memory = Box::new(Memory(vec![0u8; 0x400]));
        let mut process = Box::new(process(&mut memory));
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x4000;
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        register_manager(&process, &mut memory, EV_ADD | EV_ENABLE, 0);
        let process_address = (&*process as *const Process) as usize;
        let receive = TrapFrame {
            number: -47,
            arguments: [
                BASE + 0x300,
                0x4_0700_020e,
                0,
                0,
                0,
                (port as u64) << 32,
                128,
                0,
            ],
            ..Default::default()
        };
        let receiver = std::thread::spawn(move || unsafe {
            super::super::xpc::receive(&*(process_address as *const Process), &receive)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while LEFT.load(AtomicOrdering::SeqCst) == 0 {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!receiver.is_finished());
        assert_eq!(send_local_message(&process, &mut memory, port, 81), 0);
        assert_eq!(receiver.join().unwrap(), Some(0));
        let mut event = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            // The competing receiver already consumed the message. XNU
            // suppresses this stale readiness instead of delivering a ghost.
            assert!(!hm_process_pop_machport_event(
                &*process,
                workloop,
                event.as_mut_ptr()
            ));
            hm_process_finish_workloop(&*process, workloop);
            // The successful local receive consumed the message and its manager
            // notification; there is no second event left to deliver.
            assert!(!hm_process_next_manager_event(&*process));
            assert!(!hm_process_pop_manager_event(&*process, event.as_mut_ptr()));
        }
        assert_eq!(
            LEFT.load(AtomicOrdering::SeqCst),
            ENTERED.load(AtomicOrdering::SeqCst)
        );
    }

    #[test]
    fn memorystatus_control_registration_returns_without_faking_events() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD | EV_ENABLE | 0x0080 | 0x0100, 0);
        note.filter = EVFILT_MEMORYSTATUS;
        note.ident = 0;
        write_event(&mut memory, 0, note);
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            16,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert!(!process.workqueue.present.load(Ordering::Relaxed));
    }

    #[test]
    fn timer_control_registration_delivers_real_expiry_once() {
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            unsafe { *output = 1_000 };
            0
        }
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD | EV_ENABLE, 0);
        note.filter = EVFILT_TIMER;
        note.ident = 0x1234;
        write_event(&mut memory, 0, note);
        let mut process = process(&mut memory);
        process.clock = Some(clock);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            16,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe { hm_process_pop_workloop_event(&process, event.as_mut_ptr()) });
        assert_eq!(
            i16::from_le_bytes(event[8..10].try_into().unwrap()),
            EVFILT_TIMER
        );
        assert_eq!(read_u64(&event, 32), 1);
        assert!(!unsafe { hm_process_pop_workloop_event(&process, event.as_mut_ptr()) });
    }

    #[test]
    fn workloop_control_registration_returns_a_receipt_without_faking_events() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_RECEIPT | EV_ADD | EV_DELETE | EV_ENABLE, 0x21);
        note.filter = EVFILT_WORKLOOP;
        write_event(&mut memory, 0, note);
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            1,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
        assert_ne!(flags & EV_ERROR, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 0);
        assert!(!process.workqueue.present.load(Ordering::Relaxed));
    }

    #[test]
    fn trigger_updates_the_registered_event_and_clear_receipt_is_copied_out() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let mut note = manager_note(EV_ADD | 0x20, 0);
        write_event(&mut memory, 0, note);
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        assert!(process.dispatch(&mut trap));

        note.flags = EV_RECEIPT;
        note.fflags = NOTE_TRIGGER;
        write_event(&mut memory, 0x100, note);
        let mut trap = frame(
            BASE + 0x100,
            1,
            BASE + 0x200,
            1,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert!(process.workqueue.pending.load(Ordering::Relaxed));
        let flags = u16::from_le_bytes(memory.0[0x20a..0x20c].try_into().unwrap());
        assert_ne!(flags & EV_ERROR, 0);
        assert_eq!(read_u64(&memory.0, 0x220), 0);
    }

    #[test]
    fn absent_delete_faults_and_ordinary_polling_remains_unsupported() {
        let mut memory = Memory(vec![0u8; 0x200]);
        write_event(&mut memory, 0, manager_note(EV_DELETE, 0));
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [ENOENT as u64, 0]);
        assert_ne!(trap.nzcv & super::super::CARRY, 0);

        let mut trap = frame(
            BASE,
            0,
            BASE + 0x100,
            1,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [EINVAL as u64, 0]);
    }

    #[test]
    fn backend_failures_are_receipts_when_output_space_exists() {
        let mut memory = Memory(vec![0u8; 0x300]);
        write_event(&mut memory, 0, manager_note(EV_RECEIPT | EV_DELETE, 0));
        let process = process(&mut memory);
        let mut trap = frame(
            BASE,
            1,
            BASE + 0x100,
            1,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        let flags = u16::from_le_bytes(memory.0[0x10a..0x10c].try_into().unwrap());
        assert_ne!(flags & EV_ERROR, 0);
        assert_eq!(read_u64(&memory.0, 0x120), ENOENT as u64);
    }

    #[test]
    fn timer_control_is_accepted_but_data_buffers_stay_outside_the_boundary() {
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            unsafe { *output = 1_000 };
            0
        }
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD, 0);
        note.ident = 7;
        write_event(&mut memory, 0, note);
        memory.0[8..10].copy_from_slice(&(-7i16).to_le_bytes());
        let mut process = process(&mut memory);
        process.clock = Some(clock);
        let mut trap = frame(
            BASE,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);

        write_event(&mut memory, 0, manager_note(EV_ADD, 0));
        let mut trap = frame(
            BASE,
            1,
            0,
            0,
            u64::from(KEVENT_FLAG_WORKQ | KEVENT_FLAG_IMMEDIATE),
        );
        trap.arguments[5] = BASE + 0x100;
        trap.arguments[6] = BASE + 0x108;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [ENOTSUP as u64, 0]);
    }

    #[test]
    fn workloop_accepts_signal_source_registration_and_removal() {
        let mut memory = Memory(vec![0u8; 0x300]);
        let mut note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, 0x42);
        note.filter = EVFILT_SIGNAL;
        note.ident = 30; // SIGUSR1
        write_event(&mut memory, 0, note);
        let proc_add = process(&mut memory);
        let mut trap = TrapFrame {
            number: 375,
            arguments: [
                0x6000,
                BASE,
                1,
                BASE + 0x100,
                1,
                0,
                0,
                u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
            ],
            ..Default::default()
        };
        assert!(proc_add.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 0);

        let mut remove = manager_note(EV_DELETE | EV_RECEIPT, 0x42);
        remove.filter = EVFILT_SIGNAL;
        remove.ident = 30;
        write_event(&mut memory, 0, remove);
        let proc_del = process(&mut memory);
        assert!(proc_del.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 0);
    }

    #[test]
    fn workloop_accepts_read_write_vnode_and_wallclock_timer_sources() {
        let mut memory = Memory(vec![0u8; 0x300]);
        for filter in [EVFILT_READ, EVFILT_WRITE, EVFILT_VNODE, EVFILT_PROC] {
            let mut note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, 0);
            note.filter = filter;
            note.ident = 7;
            write_event(&mut memory, 0, note);
            let proc = process(&mut memory);
            let mut trap = TrapFrame {
                number: 375,
                arguments: [
                    0x7000,
                    BASE,
                    1,
                    BASE + 0x100,
                    1,
                    0,
                    0,
                    u64::from(
                        KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS,
                    ),
                ],
                ..Default::default()
            };
            assert!(proc.dispatch(&mut trap));
            assert_eq!(trap.result, [1, 0]);
            assert_eq!(trap.nzcv & super::super::CARRY, 0);
            assert_eq!(read_u64(&memory.0, 0x120), 0);
        }

        // Wall-clock absolute EVFILT_TIMER (NOTE_ABSOLUTE without NOTE_MACHTIME)
        unsafe extern "C" fn test_clock(_ctx: *const c_void, _kind: u32, out: *mut u64) -> u32 {
            *out = 1_000_000_000;
            0
        }
        let mut timer_note = manager_note(EV_ADD | EV_ENABLE | EV_RECEIPT, NOTE_ABSOLUTE | 0x4);
        timer_note.filter = EVFILT_TIMER;
        timer_note.ident = 99;
        timer_note.data = 1_700_000_000_000_000_000;
        write_event(&mut memory, 0, timer_note);
        let mut proc_timer = process(&mut memory);
        proc_timer.clock = Some(test_clock);
        let mut trap = TrapFrame {
            number: 375,
            arguments: [
                0x7000,
                BASE,
                1,
                BASE + 0x100,
                1,
                0,
                0,
                u64::from(KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS),
            ],
            ..Default::default()
        };
        assert!(proc_timer.dispatch(&mut trap));
        assert_eq!(trap.result, [1, 0]);
        assert_eq!(trap.nzcv & super::super::CARRY, 0);
        assert_eq!(read_u64(&memory.0, 0x120), 0);
    }

    #[test]
    fn workloop_request_cannot_overlap_active_machport_lease_on_same_workloop() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x5000u64;
        register_machport(&process, &mut memory, workloop, port, EV_ADD | EV_ENABLE);
        assert_eq!(send_local_message(&process, &mut memory, port, 91), 0);

        // Worker A leases workloop via Machport delivery.
        let mut event = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe { hm_process_pop_machport_event(&process, workloop, event.as_mut_ptr()) });

        // Another thread enqueues a userspace EVFILT_WORKLOOP request on the SAME workloop.
        let mut wl_note = manager_note(EV_ADD | EV_ENABLE, 0x111);
        wl_note.filter = EVFILT_WORKLOOP;
        wl_note.ident = workloop;
        write_event(&mut memory, 0, wl_note);
        let mut trap = frame(BASE, 1, 0, 0, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 0);

        // Worker B must NOT pop the workloop request while Worker A still holds the machport lease!
        let mut event2 = [0u8; KEVENT_QOS_SIZE];
        assert!(!unsafe { hm_process_pop_workloop_event(&process, event2.as_mut_ptr()) });

        // Once Worker A finishes, Worker B can pop the queued workloop request cleanly.
        unsafe { hm_process_finish_workloop(&process, workloop) };
        assert!(unsafe { hm_process_pop_workloop_event(&process, event2.as_mut_ptr()) });
        assert_eq!(read_u64(&event2, 0), workloop);
        unsafe { hm_process_finish_workloop(&process, workloop) };
    }

    #[test]
    fn stale_copy_in_cannot_discard_a_reissued_workloop_request() {
        const WL: u64 = 0x6000;
        const ENQUEUED: u64 = 0x001f_fea5_0000_0001;
        struct Race<'a> {
            queue: &'a State,
            event: [u8; KEVENT_QOS_SIZE],
            reissued: std::cell::Cell<bool>,
        }

        unsafe extern "C" fn read_state(
            context: *const c_void,
            address: u64,
            output: *mut u8,
            size: usize,
        ) -> u32 {
            let race = &*context.cast::<Race>();
            if address != WL + 0x38 || size != 8 {
                return EFAULT;
            }
            let mut state = ENQUEUED;
            if !race.reissued.replace(true) {
                // The old drain completed. Re-enqueue the very same event
                // between sampling dq_state and reacquiring workloop_lock.
                state = 0;
                let note = UserNote::from_bytes(&race.event).unwrap();
                if race.queue.apply_event(WL, note, &race.event).is_err() {
                    return EFAULT;
                }
            }
            std::ptr::copy_nonoverlapping(state.to_le_bytes().as_ptr(), output, size);
            0
        }

        let mut process = Process::new(1, 0, 2);
        let mut event = [0u8; KEVENT_QOS_SIZE];
        write_u64(&mut event, 0, WL);
        event[8..10].copy_from_slice(&EVFILT_WORKLOOP.to_le_bytes());
        event[10..12].copy_from_slice(&(EV_ADD | EV_ENABLE).to_le_bytes());
        event[12..16].copy_from_slice(&0x8000_10ffu32.to_le_bytes());
        event[24..28].copy_from_slice(&0x111u32.to_le_bytes());
        write_u64(&mut event, 48, WL + 0x38);
        write_u64(&mut event, 56, 0x0000_0067_0000_0001);
        write_u64(&mut event, 64, ENQUEUED);
        let race = Race {
            queue: &process.workqueue,
            event,
            reissued: std::cell::Cell::new(false),
        };
        process.host_context = std::ptr::from_ref(&race).cast();
        process.copy_in = Some(read_state);
        let note = UserNote::from_bytes(&event).unwrap();
        process.workqueue.apply_event(WL, note, &event).unwrap();
        let mut out = [0u8; KEVENT_QOS_SIZE];
        unsafe {
            assert!(!hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
            assert!(race.reissued.get());
            assert!(hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
            assert_eq!(read_u64(&out, 0), WL);
            hm_process_finish_workloop(&process, WL);
            assert!(!hm_process_pop_workloop_event(&process, out.as_mut_ptr()));
        }
    }

    #[test]
    fn stale_redriven_workloop_request_is_dropped_when_dq_state_already_drained() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let workloop = 0x6000u64;
        let state_offset = 0x200usize;
        let state_addr = BASE + state_offset as u64;
        let pended_state: u64 = 0x0000_0020_0000_0001; // ENQUEUED | DRAIN_PENDED
        write_u64(&mut memory.0, state_offset, pended_state);

        let mut note_bytes = [0u8; KEVENT_QOS_SIZE];
        write_u64(&mut note_bytes, 0, workloop);
        note_bytes[8..10].copy_from_slice(&EVFILT_WORKLOOP.to_le_bytes());
        note_bytes[10..12].copy_from_slice(&(EV_ADD | EV_ENABLE).to_le_bytes());
        note_bytes[24..28].copy_from_slice(&0x111u32.to_le_bytes());
        write_u64(&mut note_bytes, 48, state_addr);
        write_u64(&mut note_bytes, 56, 0x0000_0037_0000_0001);
        write_u64(&mut note_bytes, 64, pended_state);
        memory.0[0..KEVENT_QOS_SIZE].copy_from_slice(&note_bytes);

        // Initial EV_ADD and pop (Worker A leases workloop).
        let mut trap = frame(BASE, 1, 0, 0, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        let mut out = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

        // Concurrent EV_ADD while Worker A is running sets REDRIVE.
        let mut trap2 = frame(BASE, 1, 0, 0, 0x403);
        trap2.number = 375;
        trap2.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap2));

        // Worker A drains the new item itself and clears ENQUEUED/DRAIN_PENDED,
        // then parks without EV_DELETE.
        write_u64(&mut memory.0, state_offset, 0);
        unsafe { hm_process_finish_workloop(&process, workloop) };

        // Popping must discard the stale REDRIVE instead of triggering Invalid wlh state.
        assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

        // Conversely, if ENQUEUED|DRAIN_PENDED remain set (even with QoS/dirty bits
        // updated), the request MUST still be delivered.
        write_u64(&mut memory.0, state_offset, pended_state);
        let mut trap3 = frame(BASE, 1, 0, 0, 0x403);
        trap3.number = 375;
        trap3.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap3));
        write_u64(&mut memory.0, state_offset, pended_state | (0x14u64 << 32));
        assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
        assert_eq!(read_u64(&out, 0), workloop);
        unsafe { hm_process_finish_workloop(&process, workloop) };
    }

    #[test]
    fn machport_zero_buffer_uses_stack_data_and_disables_ev_dispatch() {
        let mut memory = Memory(vec![0u8; 0x1000]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x7777u64;

        // Register EVFILT_MACHPORT exactly like libdispatch XPC listeners:
        // ext[0]=0, ext[1]=0, flags=EV_ADD|EV_ENABLE|EV_DISPATCH|EV_UDATA_SPECIFIC|EV_VANISHED (0x385),
        // fflags=MACH_RCV_MSG|MACH_RCV_LARGE|MACH_RCV_LARGE_IDENTITY|audit trailer (0x0300_000e).
        let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH | 0x0100 | EV_VANISHED, 0x0300_000e);
        note.filter = EVFILT_MACHPORT;
        note.ident = port as u64;
        write_event(&mut memory, 0, note);
        write_u64(&mut memory.0, 40, 0);
        write_u64(&mut memory.0, 48, 0);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);

        // Enqueue two messages back-to-back into VPM inbox.
        for id in [0x7730_3074u32, 0x1000_0000u32] {
            let mut raw = vec![0u8; 24];
            raw[0..4].copy_from_slice(&0x1100u32.to_le_bytes());
            raw[4..8].copy_from_slice(&24u32.to_le_bytes());
            raw[12..16].copy_from_slice(&port.to_le_bytes());
            raw[20..24].copy_from_slice(&id.to_le_bytes());
            process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
                dest_port: port,
                bytes: raw,
                auxiliary: Vec::new(),
                ool_segments: Vec::new(),
                sender_uid: 2000,
                sender_pid: 1000,
                sender_tid: 1,
            });
        }

        let data_bottom = BASE + 0x400;
        let data_size = 0x400u64;
        let mut data_left = data_size;
        let mut event = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe {
            hm_process_pop_machport_event_with_data(
                &process,
                workloop,
                event.as_mut_ptr(),
                data_bottom,
                data_size,
                &mut data_left,
            )
        });
        // Delivered cleanly with fflags == 0, EV_VANISHED stripped, ext[0] inside stack data.
        assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
        let out_flags = u16::from_le_bytes(event[10..12].try_into().unwrap());
        assert_eq!(out_flags & (EV_ADD | EV_ENABLE | EV_VANISHED), 0);
        assert_ne!(out_flags & EV_DISPATCH, 0);
        let msg_addr = read_u64(&event, 40);
        let msg_size = read_u64(&event, 48);
        assert!(msg_addr >= data_bottom && msg_addr < data_bottom + data_size);
        assert_eq!(msg_addr & 7, 0);
        assert_eq!(msg_size, 76); // 24-byte header + 52-byte audit trailer
        assert_eq!(data_left, msg_addr - data_bottom);
        let mem_off = (msg_addr - BASE) as usize;
        assert_eq!(
            u32::from_le_bytes(memory.0[mem_off + 20..mem_off + 24].try_into().unwrap()),
            0x7730_3074
        );

        // Finishing workloop must NOT immediately re-fire because EV_DISPATCH disabled the knote.
        unsafe { hm_process_finish_workloop(&process, workloop) };
        assert_eq!(unsafe { hm_process_next_machport_workloop(&process) }, 0);

        // Re-arm with EV_ENABLE (without EV_ADD), like libdispatch's WQOPS_THREAD_WORKLOOP_RETURN.
        let mut rearm = manager_note(EV_ENABLE | EV_DISPATCH | 0x0100, 0);
        rearm.filter = EVFILT_MACHPORT;
        rearm.ident = port as u64;
        write_event(&mut memory, 0, rearm);
        let mut trap2 = frame(BASE, 1, 0, 0, 0x403);
        trap2.number = 375;
        trap2.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap2));
        assert_eq!(trap2.result, [0, 0]);

        // Now the second queued message is immediately deliverable!
        assert_eq!(
            unsafe { hm_process_next_machport_workloop(&process) },
            workloop
        );
        data_left = data_size;
        assert!(unsafe {
            hm_process_pop_machport_event_with_data(
                &process,
                workloop,
                event.as_mut_ptr(),
                data_bottom,
                data_size,
                &mut data_left,
            )
        });
        assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
        let msg2_addr = read_u64(&event, 40);
        let mem2_off = (msg2_addr - BASE) as usize;
        assert_eq!(
            u32::from_le_bytes(memory.0[mem2_off + 20..mem2_off + 24].try_into().unwrap()),
            0x1000_0000
        );
        unsafe { hm_process_finish_workloop(&process, workloop) };
    }

    #[test]
    fn machport_defer_delete_and_post_move_receive_delete_follow_xnu_invariants() {
        let mut memory = Memory(vec![0u8; 0x600]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0x8888u64;

        // Register EV_DISPATCH2 (EV_DISPATCH | EV_UDATA_SPECIFIC) machport knote and deliver 1 message
        // so the knote transitions to KN_DISABLED.
        let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH2, 0);
        note.filter = EVFILT_MACHPORT;
        note.ident = port as u64;
        note.udata = 0xdead_beef;
        write_event(&mut memory, 0, note);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);

        assert_eq!(send_local_message(&process, &mut memory, port, 42), 0);
        let mut delivered = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe { hm_process_pop_machport_event(&process, workloop, delivered.as_mut_ptr()) });
        unsafe { hm_process_finish_workloop(&process, workloop) };

        // Simulate launchd transferring the receive right out via MOVE_RECEIVE before EV_DELETE.
        assert!(process.ports.revoke_receive_keep_send(port));
        assert!(!process.ports.has_receive(port));

        // First EV_DELETE without EV_ENABLE on disabled EV_DISPATCH2 knote -> EINPROGRESS (36).
        let mut del1 = manager_note(EV_DELETE | EV_DISPATCH2 | EV_RECEIPT, 0);
        del1.filter = EVFILT_MACHPORT;
        del1.ident = port as u64;
        del1.udata = 0xdead_beef;
        write_event(&mut memory, 0, del1);
        let mut trap_del1 = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap_del1.number = 375;
        trap_del1.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap_del1));
        assert_eq!(trap_del1.result, [1, 0]);
        assert_eq!(read_u64(&memory.0, 0x120), EINPROGRESS as u64);

        // Final EV_DELETE | EV_ENABLE acknowledgement -> 0 (dropped cleanly even without receive right).
        let mut del2 = manager_note(EV_DELETE | EV_ENABLE | EV_DISPATCH2 | EV_RECEIPT, 0);
        del2.filter = EVFILT_MACHPORT;
        del2.ident = port as u64;
        del2.udata = 0xdead_beef;
        write_event(&mut memory, 0, del2);
        let mut trap_del2 = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap_del2.number = 375;
        trap_del2.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap_del2));
        assert_eq!(trap_del2.result, [1, 0]);
        assert_eq!(read_u64(&memory.0, 0x120), 0);
    }

    #[test]
    fn workloop_ownership_modifiers_and_zero_qos_parking_succeed() {
        let mut memory = Memory(vec![0u8; 0x400]);
        let process = process(&mut memory);
        let workloop = 0x9999u64;

        for fflags in [
            NOTE_WL_END_OWNERSHIP,
            NOTE_WL_DISCOVER_OWNER,
            NOTE_WL_UPDATE_QOS,
            NOTE_WL_SYNC_WAKE | NOTE_WL_DISCOVER_OWNER | NOTE_WL_IGNORE_ESTALE | NOTE_WL_DISCOVER_INTERMEDIATE,
        ] {
            let mut note = manager_note(EV_ADD | EV_RECEIPT, fflags);
            note.filter = EVFILT_WORKLOOP;
            note.ident = workloop;
            write_event(&mut memory, 0, note);
            let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
            trap.number = 375;
            trap.arguments[0] = workloop;
            assert!(process.dispatch(&mut trap));
            assert_eq!(read_u64(&memory.0, 0x120), 0, "fflags=0x{fflags:x} failed");
        }

        // Enqueue a workloop request with non-zero QoS, then park it via EV_ADD (no EV_ENABLE)
        // + NOTE_WL_UPDATE_QOS + qos=0 NOTE_WL_THREAD_REQUEST.
        let mut req = manager_note(EV_ADD | EV_ENABLE, NOTE_WL_THREAD_REQUEST);
        req.filter = EVFILT_WORKLOOP;
        req.ident = workloop;
        write_event(&mut memory, 0, req);
        memory.0[12..16].copy_from_slice(&0x0000_0800u32.to_le_bytes());
        let mut trap = frame(BASE, 1, 0, 0, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));

        let mut park_req =
            manager_note(EV_ADD, NOTE_WL_THREAD_REQUEST | NOTE_WL_UPDATE_QOS);
        park_req.filter = EVFILT_WORKLOOP;
        park_req.ident = workloop;
        write_event(&mut memory, 0, park_req);
        memory.0[12..16].copy_from_slice(&0u32.to_le_bytes());
        let mut trap_park = frame(BASE, 1, 0, 0, 0x403);
        trap_park.number = 375;
        trap_park.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap_park));

        let mut out = [0u8; KEVENT_QOS_SIZE];
        assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
    }

    #[test]
    fn readiness_only_machport_clears_sync_peek_fflags_to_zero() {
        let mut memory = Memory(vec![0u8; 0x600]);
        let process = process(&mut memory);
        let port = process.ports.construct(0x10).unwrap();
        let workloop = 0xaaaa_u64;

        // Register readiness-only EVFILT_MACHPORT with MACH_RCV_SYNC_PEEK (0x8000), no MACH_RCV_MSG (0x2),
        // matching launchd's on-demand MachServices watcher.
        let mut note = manager_note(EV_ADD | EV_ENABLE | EV_DISPATCH2, 0x8000);
        note.filter = EVFILT_MACHPORT;
        note.ident = port as u64;
        write_event(&mut memory, 0, note);
        let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result, [0, 0]);

        let mut raw = vec![0u8; 24];
        raw[0..4].copy_from_slice(&0x1100u32.to_le_bytes());
        raw[4..8].copy_from_slice(&24u32.to_le_bytes());
        raw[12..16].copy_from_slice(&port.to_le_bytes());
        raw[20..24].copy_from_slice(&0x4000_02ceu32.to_le_bytes());
        process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
            dest_port: port,
            bytes: raw,
            auxiliary: Vec::new(),
            ool_segments: Vec::new(),
            sender_uid: 0,
            sender_pid: 42,
            sender_tid: 1,
        });

        let mut event = [0u8; KEVENT_QOS_SIZE];
        assert!(unsafe { hm_process_pop_machport_event(&process, workloop, event.as_mut_ptr()) });
        // Delivered event MUST clear fflags to 0 (not leave kn_sfflags=0x8000) and report port in data.
        assert_eq!(u32::from_le_bytes(event[24..28].try_into().unwrap()), 0);
        assert_eq!(read_u64(&event, 32), port as u64);
        unsafe { hm_process_finish_workloop(&process, workloop) };
    }

    #[test]
    fn thread_request_survives_while_sync_owner_holds_workloop() {
        let mut memory = Memory(vec![0u8; 0x600]);
        let process = process(&mut memory);
        let workloop = 0xbeef_0000u64;
        let state_addr = BASE + 0x200;
        let mask = 0x0000_0060_0000_0001u64;
        let expected = 0x0000_0020_0000_0001u64;
        // Sync owner holds the queue (`lock_owner = 0x1200`), so bit 0 / ENQUEUED differ from `expected`.
        let held_state = 0x1203u64;
        memory.0[0x200..0x208].copy_from_slice(&held_state.to_le_bytes());

        let mut req = manager_note(EV_ADD | EV_ENABLE, NOTE_WL_THREAD_REQUEST | NOTE_WL_IGNORE_ESTALE);
        req.filter = EVFILT_WORKLOOP;
        req.ident = workloop;
        write_event(&mut memory, 0, req);
        memory.0[12..16].copy_from_slice(&0x0000_0800u32.to_le_bytes());
        memory.0[48..56].copy_from_slice(&state_addr.to_le_bytes());
        memory.0[56..64].copy_from_slice(&mask.to_le_bytes());
        memory.0[64..72].copy_from_slice(&expected.to_le_bytes());
        // Register without ext[1] debounce (ext[1]=0 on registration, or match expected temporarily).
        memory.0[0x200..0x208].copy_from_slice(&expected.to_le_bytes());
        let mut trap = frame(BASE, 1, 0, 0, 0x403);
        trap.number = 375;
        trap.arguments[0] = workloop;
        assert!(process.dispatch(&mut trap));

        // Now a sync owner acquires the workloop (`lock_owner != 0`) before a worker pops it.
        memory.0[0x200..0x208].copy_from_slice(&held_state.to_le_bytes());
        let mut out = [0u8; KEVENT_QOS_SIZE];
        assert!(!unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });

        // Once the sync owner releases the workloop back to `expected`, the pending request must still fire!
        memory.0[0x200..0x208].copy_from_slice(&expected.to_le_bytes());
        assert!(unsafe { hm_process_pop_workloop_event(&process, out.as_mut_ptr()) });
        assert_eq!(read_u64(&out, 0), workloop);
        unsafe { hm_process_finish_workloop(&process, workloop) };
    }

    #[test]
    fn evfilt_proc_udata_specific_coexists_on_same_workloop_and_pid() {
        use crate::darwin::vpm_proc::{NOTE_EXEC, NOTE_EXIT};
        let mut memory = Memory(vec![0u8; 0x600]);
        let process = process(&mut memory);
        let workloop = 0x6000_0000_0000_1234u64;
        let target_pid = 42u64;

        // First registration: launchd job exit monitor (NOTE_EXIT, udata = 0x1111).
        let mut n1 = manager_note(EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC, NOTE_EXIT);
        n1.filter = EVFILT_PROC;
        n1.ident = target_pid;
        n1.udata = 0x1111;
        write_event(&mut memory, 0, n1);
        let mut t1 = frame(BASE, 1, 0, 0, 0x403);
        t1.number = 375;
        t1.arguments[0] = workloop;
        assert!(process.dispatch(&mut t1));

        // Second registration: pid/<N> sub-domain exec source (NOTE_EXEC, udata = 0x2222).
        let mut n2 = manager_note(EV_ADD | EV_ENABLE | EV_UDATA_SPECIFIC, NOTE_EXEC);
        n2.filter = EVFILT_PROC;
        n2.ident = target_pid;
        n2.udata = 0x2222;
        write_event(&mut memory, 0, n2);
        let mut t2 = frame(BASE, 1, 0, 0, 0x403);
        t2.number = 375;
        t2.arguments[0] = workloop;
        assert!(process.dispatch(&mut t2));

        // Both knotes must coexist instead of n2 clobbering n1.
        let regs = process.workqueue.proc_watches.lock().unwrap();
        let matching: Vec<(u64, u32)> = regs
            .iter()
            .filter(|r| r.workloop == workloop && r.ident == target_pid as u32)
            .map(|r| {
                let udata = u64::from_le_bytes(r.raw_event[16..24].try_into().unwrap());
                let fflags = u32::from_le_bytes(r.raw_event[24..28].try_into().unwrap());
                (udata, fflags)
            })
            .collect();
        assert_eq!(matching, vec![(0x1111, NOTE_EXIT), (0x2222, NOTE_EXEC)]);
    }
}
