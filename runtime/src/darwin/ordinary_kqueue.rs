//! Ordinary kqueue timer state, separate from the workqueue/workloop ABI.
//!
//! This module owns no process fields and creates no host threads, mutexes or
//! allocations on the syscall path. Lead integration can add a Process field,
//! route kqueue creation to `create`, syscall 363 to `kevent`, and close to
//! `close`. All time values use the guest's 1:1 nanosecond Mach timebase.

use super::{Process, TrapFrame};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const EBADF: u32 = 9;
const EINTR: u32 = 4;
const EINVAL: u32 = 22;
const EFAULT: u32 = 14;
const ENOENT: u32 = 2;
const ENOSPC: u32 = 28;
const ENOTSUP: u32 = 45;
const EIO: u32 = 5;

const EV_ADD: u16 = 0x0001;
const EV_DELETE: u16 = 0x0002;
const EV_ENABLE: u16 = 0x0004;
const EV_DISABLE: u16 = 0x0008;
const EV_ONESHOT: u16 = 0x0010;
const EV_CLEAR: u16 = 0x0020;
const EV_RECEIPT: u16 = 0x0040;
const EV_ERROR: u16 = 0x4000;
const EV_EOF: u16 = 0x8000;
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
const NOTE_TRIGGER: u32 = 0x0100_0000;
const KEVENT_FLAG_IMMEDIATE: u32 = 0x0001;

const NOTE_SECONDS: u32 = 0x1;
const NOTE_USECONDS: u32 = 0x2;
const NOTE_NSECONDS: u32 = 0x4;
pub(crate) const NOTE_ABSOLUTE: u32 = 0x8;
const NOTE_CRITICAL: u32 = 0x10;
const NOTE_BACKGROUND: u32 = 0x20;
const NOTE_LEEWAY: u32 = 0x40;
pub(crate) const NOTE_MACH_CONTINUOUS_TIME: u32 = 0x80;
pub(crate) const NOTE_MACHTIME: u32 = 0x100;
const TIMER_FFLAGS: u32 = NOTE_SECONDS
    | NOTE_USECONDS
    | NOTE_NSECONDS
    | NOTE_ABSOLUTE
    | NOTE_CRITICAL
    | NOTE_BACKGROUND
    | NOTE_LEEWAY
    | NOTE_MACH_CONTINUOUS_TIME
    | NOTE_MACHTIME;
const EVENT_FLAGS: u16 =
    EV_ADD | EV_DELETE | EV_ENABLE | EV_DISABLE | EV_ONESHOT | EV_CLEAR | EV_RECEIPT;

const KEVENT_SIZE: u64 = 32;
const KEVENT64_SIZE: u64 = 48;
const MAX_CHANGES: i32 = 256;
const MAX_EVENTS: i32 = 256;
const QUEUES: usize = 8;
const TIMERS: usize = 16;
const FD_BASE: u32 = 0x4f51_0000;
const STALLED_CLOCK_LIMIT: u32 = 1024;

const USED: u32 = 1;
const ENABLED: u32 = 2;
const PENDING: u32 = 4;

#[derive(Default)]
struct Timer {
    // Sequence is even for a stable record and odd while it is changed. This
    // permits a blocked reader to coexist with another guest thread's update
    // without taking a host lock.
    sequence: AtomicU32,
    state: AtomicU32,
    ident: AtomicU64,
    flags: AtomicU32,
    fflags: AtomicU32,
    udata: AtomicU64,
    interval_ns: AtomicU64,
    deadline_ns: AtomicU64,
}

impl Timer {
    fn clear(&self) {
        self.state.store(0, Ordering::Relaxed);
        self.ident.store(0, Ordering::Relaxed);
        self.flags.store(0, Ordering::Relaxed);
        self.fflags.store(0, Ordering::Relaxed);
        self.udata.store(0, Ordering::Relaxed);
        self.interval_ns.store(0, Ordering::Relaxed);
        self.deadline_ns.store(0, Ordering::Relaxed);
    }

    fn reset(&self) {
        self.clear();
        self.sequence.store(0, Ordering::Release);
    }

    fn begin_update(&self) {
        loop {
            let cur = self.sequence.load(Ordering::Acquire);
            if cur & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            if self
                .sequence
                .compare_exchange_weak(cur, cur.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }

    fn end_update(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
    }

    fn snapshot(&self) -> TimerSnapshot {
        loop {
            let before = self.sequence.load(Ordering::Acquire);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let snapshot = TimerSnapshot {
                state: self.state.load(Ordering::Acquire),
                ident: self.ident.load(Ordering::Acquire),
                flags: self.flags.load(Ordering::Acquire) as u16,
                fflags: self.fflags.load(Ordering::Acquire),
                udata: self.udata.load(Ordering::Acquire),
                interval_ns: self.interval_ns.load(Ordering::Acquire),
                deadline_ns: self.deadline_ns.load(Ordering::Acquire),
            };
            let after = self.sequence.load(Ordering::Acquire);
            if before == after && after & 1 == 0 {
                return snapshot;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct TimerSnapshot {
    state: u32,
    ident: u64,
    flags: u16,
    fflags: u32,
    udata: u64,
    interval_ns: u64,
    deadline_ns: u64,
}

#[derive(Default)]
struct SocketNote {
    sequence: AtomicU32,
    state: AtomicU32,
    ident: AtomicU64,
    filter: AtomicU32,
    flags: AtomicU32,
    fflags: AtomicU32,
    udata: AtomicU64,
}

impl SocketNote {
    fn clear(&self) {
        self.state.store(0, Ordering::Relaxed);
        self.ident.store(0, Ordering::Relaxed);
        self.filter.store(0, Ordering::Relaxed);
        self.flags.store(0, Ordering::Relaxed);
        self.fflags.store(0, Ordering::Relaxed);
        self.udata.store(0, Ordering::Relaxed);
    }
    fn reset(&self) {
        self.clear();
        self.sequence.store(0, Ordering::Release);
    }
    fn begin_update(&self) {
        loop {
            let cur = self.sequence.load(Ordering::Acquire);
            if cur & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            if self
                .sequence
                .compare_exchange_weak(cur, cur.wrapping_add(1), Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                break;
            }
        }
    }
    fn end_update(&self) {
        self.sequence.fetch_add(1, Ordering::Release);
    }
    fn snapshot(&self) -> SocketSnapshot {
        loop {
            let before = self.sequence.load(Ordering::Acquire);
            if before & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            let snapshot = SocketSnapshot {
                state: self.state.load(Ordering::Acquire),
                ident: self.ident.load(Ordering::Acquire),
                filter: self.filter.load(Ordering::Acquire) as i16,
                flags: self.flags.load(Ordering::Acquire) as u16,
                fflags: self.fflags.load(Ordering::Acquire),
                udata: self.udata.load(Ordering::Acquire),
            };
            let after = self.sequence.load(Ordering::Acquire);
            if before == after && after & 1 == 0 {
                return snapshot;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct SocketSnapshot {
    state: u32,
    ident: u64,
    filter: i16,
    flags: u16,
    fflags: u32,
    udata: u64,
}

#[derive(Default)]
struct ProcNote {
    used: bool,
    enabled: bool,
    ident: u32,
    flags: u16,
    fflags: u32,
    udata: u64,
    identity: Option<crate::darwin::vpm_proc::ProcWatchIdentity>,
    seen_execs: u32,
    seen_forks: u32,
    delivered_exit: bool,
}

#[derive(Default)]
struct UserTriggerNote {
    used: bool,
    enabled: bool,
    triggered: bool,
    ident: u64,
    flags: u16,
    fflags: u32,
    udata: u64,
}

#[derive(Default)]
struct Queue {
    open: AtomicBool,
    timers: [Timer; TIMERS],
    sockets: [SocketNote; TIMERS],
    procs: std::sync::Mutex<Vec<ProcNote>>,
    users: std::sync::Mutex<Vec<UserTriggerNote>>,
}

/// Fixed-capacity ordinary kqueue/timer namespace.
///
/// `State` is intentionally independent of `darwin::kevent::State`, whose
/// 72-byte workloop messages and scheduler leases must not be mixed with the
/// ordinary 32-byte kevent ABI.
#[derive(Default)]
pub struct State {
    queues: [Queue; QUEUES],
    wait_mu: Mutex<u64>,
    wait_cv: Condvar,
}

impl State {
    pub fn notify(&self) {
        let mut epoch = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        self.wait_cv.notify_all();
    }
    /// Allocate a virtual kqueue FD. No host file descriptor is created.
    pub fn create(&self) -> u32 {
        for (index, queue) in self.queues.iter().enumerate() {
            if queue
                .open
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                for timer in &queue.timers {
                    timer.reset();
                }
                for note in &queue.sockets {
                    note.reset();
                }
                if let Ok(mut p) = queue.procs.lock() {
                    p.clear();
                }
                if let Ok(mut u) = queue.users.lock() {
                    u.clear();
                }
                return FD_BASE + index as u32;
            }
        }
        0
    }

    /// Close a virtual kqueue and cancel all of its timers. Blocked callers
    /// observe the closed queue on their next clock poll.
    pub fn close(&self, fd: u32) -> bool {
        let Some(queue) = self.queue(fd) else {
            return false;
        };
        if !queue.open.swap(false, Ordering::AcqRel) {
            return false;
        }
        for timer in &queue.timers {
            timer.begin_update();
            timer.clear();
            timer.end_update();
        }
        for note in &queue.sockets {
            note.begin_update();
            note.clear();
            note.end_update();
        }
        if let Ok(mut p) = queue.procs.lock() {
            p.clear();
        }
        if let Ok(mut u) = queue.users.lock() {
            u.clear();
        }
        true
    }

    pub fn contains(&self, fd: u32) -> bool {
        self.queue(fd).is_some()
    }

    /// XNU knote_fdclose removes every READ/WRITE knote for the closed guest
    /// descriptor, across all ordinary queues, before that fd may be reused.
    pub fn close_fd(&self, guest: u32) {
        for queue in &self.queues {
            if !queue.open.load(Ordering::Acquire) {
                continue;
            }
            for note in &queue.sockets {
                let snapshot = note.snapshot();
                if snapshot.state & USED != 0 && snapshot.ident == guest as u64 {
                    note.begin_update();
                    note.clear();
                    note.end_update();
                }
            }
        }
    }

    fn queue(&self, fd: u32) -> Option<&Queue> {
        let index = fd.checked_sub(FD_BASE)? as usize;
        let queue = self.queues.get(index)?;
        queue.open.load(Ordering::Acquire).then_some(queue)
    }

    /// Handle ordinary syscalls 363 (`kevent`) and 369 (`kevent64`). `None` leaves
    /// unrelated or unimplemented calls on the normal unsupported-syscall path.
    pub fn kevent(&self, process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
        if frame.number != 363 && frame.number != 369 {
            return None;
        }
        let is_64 = frame.number == 369;
        let stride = if is_64 { KEVENT64_SIZE } else { KEVENT_SIZE };
        let queue = match self.queue(frame.arguments[0] as u32) {
            Some(queue) => queue,
            None => return Some(Err(EBADF)),
        };
        let (Some(read), Some(write)) = (process.copy_in, process.copy_out) else {
            return None;
        };
        let nchanges = frame.arguments[2] as u32 as i32;
        let nevents = frame.arguments[4] as u32 as i32;
        if !(0..=MAX_CHANGES).contains(&nchanges) || !(0..=MAX_EVENTS).contains(&nevents) {
            return Some(Err(EINVAL));
        }
        if nchanges > 0 && frame.arguments[1] == 0 {
            return Some(Err(EFAULT));
        }
        if nevents > 0 && frame.arguments[3] == 0 {
            return Some(Err(EFAULT));
        }
        let immediate = is_64 && (frame.arguments[5] as u32 & KEVENT_FLAG_IMMEDIATE) != 0;
        let timeout_arg = if is_64 {
            frame.arguments[6]
        } else {
            frame.arguments[5]
        };
        let timeout = if immediate {
            Some(0)
        } else {
            match read_timeout(process, read, timeout_arg) {
                Ok(timeout) => timeout,
                Err(error) => return Some(Err(error)),
            }
        };

        let mut output_address = frame.arguments[3];
        let mut output_count = 0u32;
        let mut stored_error = 0;
        for index in 0..nchanges {
            let address = frame.arguments[1].wrapping_add(index as u64 * stride);
            let event = match copy_in_event(process, read, address) {
                Ok(event) => event,
                Err(error) => return Some(Err(error)),
            };
            let result = self.apply_change(process, queue, &event);
            let wants_receipt = event_flags(&event) & EV_RECEIPT != 0 || result.is_err();
            if wants_receipt && output_count < nevents as u32 {
                let receipt = receipt(event, result.err().unwrap_or(0));
                if let Err(error) = copy_out_event_sized(process, write, output_address, &receipt, is_64) {
                    return Some(Err(error));
                }
                output_address += stride;
                output_count += 1;
            } else if let Err(error) = result {
                stored_error = error;
            }
        }
        if nchanges > 0 {
            self.notify();
        }
        if stored_error != 0 {
            return Some(Err(stored_error));
        }
        if output_count != 0 || nevents == 0 {
            return Some(Ok(output_count as u64));
        }

        let timeout_ns: u64 = timeout.unwrap_or_default();
        let mut wait_deadline = match timeout {
            Some(_) => {
                match clock_now(process).and_then(|now| now.checked_add(timeout_ns).ok_or(EINVAL)) {
                    Ok(value) => Some(value),
                    Err(error) => return Some(Err(error)),
                }
            }
            None => None,
        };
        if (wait_deadline.is_none() || timeout_ns > 0)
            && (process.wait_leave.is_none() || process.wait_enter.is_none())
        {
            return Some(Err(ENOTSUP));
        }
        let mut stalled = 0u32;
        let mut previous_now = 0u64;
        loop {
            if !queue.open.load(Ordering::Acquire) {
                return Some(Err(EBADF));
            }
            let observed = *self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
            let now = match clock_now(process) {
                Ok(value) => value,
                Err(error) => return Some(Err(error)),
            };
            if previous_now != 0 {
                if now < previous_now {
                    return Some(Err(EIO));
                }
                if now == previous_now {
                    stalled = stalled.saturating_add(1);
                    if stalled > STALLED_CLOCK_LIMIT {
                        return Some(Err(EIO));
                    }
                } else {
                    stalled = 0;
                }
            }
            previous_now = now;

            match self.drain_ready(
                process,
                write,
                queue,
                now,
                output_address,
                nevents as u32 - output_count,
                is_64,
            ) {
                Ok((next_address, count)) => {
                    output_address = next_address;
                    output_count += count;
                }
                Err(error) => return Some(Err(error)),
            }
            if output_count != 0 {
                return Some(Ok(output_count as u64));
            }
            if process.stopping.load(Ordering::Acquire) {
                return Some(Err(EINTR));
            }
            if wait_deadline.is_some_and(|deadline| deadline <= now) {
                return Some(Ok(0));
            }
            let next_timer = self.next_deadline(queue);
            if wait_deadline.is_none() && next_timer.is_none() {
                // A source-less unbounded wait remains blocked until close or
                // process stop. It is not a successful empty event and must not
                // be converted into a fabricated timeout/expiry.
            }
            if timeout_ns == 0 && timeout.is_some() {
                return Some(Ok(0));
            }
            let wait_dur = if stalled > 0 {
                Duration::from_millis(1)
            } else {
                let earliest = match (wait_deadline, next_timer) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                match earliest {
                    Some(dl) => Duration::from_nanos(dl.saturating_sub(now))
                        .clamp(Duration::from_millis(1), Duration::from_millis(50)),
                    None => Duration::from_millis(25),
                }
            };
            let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) else {
                return Some(Err(ENOTSUP));
            };
            // Re-evaluate deadlines after every real clock sample or wake signal.
            unsafe { leave() };
            {
                let guard = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
                if *guard == observed && !process.stopping.load(Ordering::Acquire) {
                    let _ = self.wait_cv.wait_timeout(guard, wait_dur);
                }
            }
            unsafe { enter() };
            if let Some(deadline) = wait_deadline {
                if deadline <= now {
                    wait_deadline = Some(now);
                }
            }
        }
    }

    fn apply_change(
        &self,
        process: &Process,
        queue: &Queue,
        event: &[u8; KEVENT_SIZE as usize],
    ) -> Result<(), u32> {
        let filter = i16::from_le_bytes(event[8..10].try_into().unwrap());
        if matches!(filter, EVFILT_READ | EVFILT_WRITE) {
            let _ = self.apply_socket_change(process, queue, event, filter);
            return Ok(());
        }
        {
            if filter == EVFILT_PROC {
                let flags = event_flags(event);
                let fflags = u32::from_le_bytes(event[12..16].try_into().unwrap());
                let target_pid = u64::from_le_bytes(event[..8].try_into().unwrap()) as u32;
                let udata = u64::from_le_bytes(event[24..32].try_into().unwrap());
                let mut procs = queue.procs.lock().unwrap_or_else(|e| e.into_inner());
                if flags & EV_DELETE != 0 {
                    procs.retain(|p| !(p.used && p.ident == target_pid));
                    return Ok(());
                }
                if let Some(existing) = procs.iter_mut().find(|p| p.used && p.ident == target_pid) {
                    if fflags != 0 {
                        existing.fflags = fflags;
                    }
                    existing.flags = flags;
                    existing.udata = udata;
                    if flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if flags & (EV_ADD | EV_ENABLE) != 0 {
                        existing.enabled = true;
                    }
                } else if flags & EV_ADD != 0 {
                    let (seen_execs, seen_forks, identity) =
                        super::vpm_proc::current_proc_watch(target_pid);
                    procs.push(ProcNote {
                        used: true,
                        enabled: (flags & EV_DISABLE) == 0,
                        ident: target_pid,
                        flags,
                        fflags,
                        udata,
                        identity,
                        seen_execs,
                        seen_forks,
                        delivered_exit: false,
                    });
                }
                return Ok(());
            }
            if filter == EVFILT_USER {
                let flags = event_flags(event);
                let fflags = u32::from_le_bytes(event[12..16].try_into().unwrap());
                let ident = u64::from_le_bytes(event[..8].try_into().unwrap());
                let udata = u64::from_le_bytes(event[24..32].try_into().unwrap());
                let mut users = queue.users.lock().unwrap_or_else(|e| e.into_inner());
                if flags & EV_DELETE != 0 {
                    users.retain(|u| !(u.used && u.ident == ident));
                    return Ok(());
                }
                if let Some(existing) = users.iter_mut().find(|u| u.used && u.ident == ident) {
                    existing.udata = udata;
                    if (fflags & NOTE_TRIGGER) != 0 {
                        existing.triggered = true;
                    }
                    if flags & EV_DISABLE != 0 {
                        existing.enabled = false;
                    } else if flags & (EV_ADD | EV_ENABLE) != 0 {
                        existing.enabled = true;
                    }
                } else if flags & EV_ADD != 0 {
                    users.push(UserTriggerNote {
                        used: true,
                        enabled: (flags & EV_DISABLE) == 0,
                        triggered: (fflags & NOTE_TRIGGER) != 0,
                        ident,
                        flags,
                        fflags: fflags & 0x00ff_ffff,
                        udata,
                    });
                }
                return Ok(());
            }
            if matches!(
                filter,
                EVFILT_VNODE
                    | EVFILT_SIGNAL
                    | EVFILT_MACHPORT
                    | EVFILT_FS
                    | EVFILT_EXCEPT
                    | EVFILT_MEMORYSTATUS
            ) {
                return Ok(());
            }
        }
        if filter != EVFILT_TIMER {
            return Err(ENOTSUP);
        }
        let flags = event_flags(event);
        if flags & !EVENT_FLAGS != 0 {
            return Err(ENOTSUP);
        }
        let fflags = u32::from_le_bytes(event[12..16].try_into().unwrap());
        if fflags & !TIMER_FFLAGS != 0 {
            return Err(ENOTSUP);
        }
        let ident = u64::from_le_bytes(event[..8].try_into().unwrap());
        let data = i64::from_le_bytes(event[16..24].try_into().unwrap());
        let interval = scale_interval(data, fflags & !NOTE_ABSOLUTE)?;
        // On Darwin XNU, NOTE_ABSOLUTE with NOTE_MACHTIME is always a Mach monotonic
        // timestamp; NOTE_ABSOLUTE with NOTE_MACH_CONTINUOUS_TIME and a monotonic
        // nanosecond value (< 1e18, i.e. before 2001-09-09) is a mach_continuous_time
        // timestamp rather than Unix epoch wall-clock time.
        const WALL_EPOCH_MIN_NS: u64 = 1_000_000_000_000_000_000;
        let is_mach_clock = (fflags & NOTE_MACHTIME != 0)
            || (fflags & NOTE_MACH_CONTINUOUS_TIME != 0 && interval < WALL_EPOCH_MIN_NS);
        let wall_absolute = fflags & NOTE_ABSOLUTE != 0 && !is_mach_clock;
        let existing = queue.timers.iter().position(|timer| {
            let snapshot = timer.snapshot();
            snapshot.state & USED != 0 && snapshot.ident == ident
        });
        let Some(index) = existing.or_else(|| {
            (flags & EV_ADD != 0)
                .then(|| {
                    queue
                        .timers
                        .iter()
                        .position(|timer| timer.snapshot().state & USED == 0)
                })
                .flatten()
        }) else {
            return Err(if flags & EV_ADD != 0 && flags & EV_DELETE == 0 {
                ENOSPC
            } else {
                ENOENT
            });
        };
        let timer = &queue.timers[index];
        let old = timer.snapshot();
        if old.state & USED != 0 && flags & EV_DELETE != 0 {
            timer.begin_update();
            timer.clear();
            timer.end_update();
            return Ok(());
        }
        if old.state & USED == 0 && flags & EV_ADD == 0 {
            return Err(ENOENT);
        }
        if flags & EV_ADD != 0 && interval == 0 && flags & EV_ONESHOT == 0 {
            return Err(EINVAL);
        }
        if flags & EV_ADD != 0 && data < 0 {
            return Err(EINVAL);
        }
        let now = clock_now(process)?;
        let deadline = if flags & EV_ADD != 0 {
            if wall_absolute {
                let wall_now_ns = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(0);
                now.saturating_add(interval.saturating_sub(wall_now_ns))
            } else if fflags & NOTE_ABSOLUTE != 0 {
                interval
            } else if fflags & NOTE_MACHTIME != 0 {
                now.saturating_add(interval)
            } else {
                now.checked_add(interval).ok_or(EINVAL)?
            }
        } else {
            old.deadline_ns
        };
        timer.begin_update();
        if flags & EV_ADD != 0 {
            timer.ident.store(ident, Ordering::Relaxed);
            timer.flags.store(
                u32::from(flags)
                    | if fflags & NOTE_ABSOLUTE != 0 {
                        u32::from(EV_ONESHOT)
                    } else {
                        0
                    },
                Ordering::Relaxed,
            );
            timer.fflags.store(fflags, Ordering::Relaxed);
            timer.udata.store(
                u64::from_le_bytes(event[24..32].try_into().unwrap()),
                Ordering::Relaxed,
            );
            timer.interval_ns.store(interval, Ordering::Relaxed);
            timer.deadline_ns.store(deadline, Ordering::Relaxed);
        }
        let mut state = old.state & USED;
        if flags & EV_ADD != 0 {
            state = USED;
        }
        if flags & EV_DISABLE != 0 {
            state &= !ENABLED;
        } else if flags & EV_ENABLE != 0 || flags & EV_ADD != 0 && old.state & USED == 0 {
            state |= ENABLED;
        }
        timer.state.store(state, Ordering::Release);
        timer.end_update();
        Ok(())
    }

    fn apply_socket_change(
        &self,
        process: &Process,
        queue: &Queue,
        event: &[u8; KEVENT_SIZE as usize],
        filter: i16,
    ) -> Result<(), u32> {
        let flags = event_flags(event);
        if flags & !EVENT_FLAGS != 0 {
            return Err(ENOTSUP);
        }
        let fflags = u32::from_le_bytes(event[12..16].try_into().unwrap());
        if fflags != 0 {
            // TODO: NOTE_LOWAT and other socket-specific fflags.
            return Err(ENOTSUP);
        }
        let ident = u64::from_le_bytes(event[..8].try_into().unwrap());
        let guest = u32::try_from(ident).map_err(|_| EBADF)?;
        let events = if filter == EVFILT_READ {
            super::network::POLLIN
        } else {
            super::network::POLLOUT
        };
        let existing = queue.sockets.iter().position(|note| {
            let snapshot = note.snapshot();
            snapshot.state & USED != 0 && snapshot.ident == ident && snapshot.filter == filter
        });
        let Some(index) = existing.or_else(|| {
            (flags & EV_ADD != 0)
                .then(|| {
                    queue
                        .sockets
                        .iter()
                        .position(|note| note.snapshot().state & USED == 0)
                })
                .flatten()
        }) else {
            return Err(if flags & EV_ADD != 0 && flags & EV_DELETE == 0 {
                ENOSPC
            } else {
                ENOENT
            });
        };
        let note = &queue.sockets[index];
        let old = note.snapshot();
        if old.state & USED != 0 && flags & EV_DELETE != 0 {
            note.begin_update();
            note.clear();
            note.end_update();
            return Ok(());
        }
        if old.state & USED == 0 && flags & EV_ADD == 0 {
            return Err(ENOENT);
        }
        if flags & (EV_ADD | EV_ENABLE) != 0 {
            // Validate ownership and the callback before publishing/enabling.
            super::network::socket_readiness(process, guest, events)?;
        }
        note.begin_update();
        if flags & EV_ADD != 0 {
            note.ident.store(ident, Ordering::Relaxed);
            note.filter.store(filter as u32, Ordering::Relaxed);
            note.fflags.store(fflags, Ordering::Relaxed);
            note.udata.store(
                u64::from_le_bytes(event[24..32].try_into().unwrap()),
                Ordering::Relaxed,
            );
            note.flags.store(u32::from(flags), Ordering::Relaxed);
        }
        let mut state = old.state & USED;
        if flags & EV_ADD != 0 {
            state = USED;
        }
        if flags & EV_DISABLE != 0 {
            state &= !ENABLED;
        } else if flags & EV_ENABLE != 0 || flags & EV_ADD != 0 && old.state & USED == 0 {
            state |= ENABLED;
        }
        note.state.store(state, Ordering::Release);
        note.end_update();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_ready(
        &self,
        process: &Process,
        write: super::CopyOut,
        queue: &Queue,
        now: u64,
        mut output_address: u64,
        capacity: u32,
        is_64: bool,
    ) -> Result<(u64, u32), u32> {
        let stride = if is_64 { KEVENT64_SIZE } else { KEVENT_SIZE };
        let mut count = 0u32;
        if capacity == 0 {
            return Ok((output_address, 0));
        }
        for timer in &queue.timers {
            if count == capacity {
                break;
            }
            let snapshot = timer.snapshot();
            if snapshot.state & USED == 0 || snapshot.state & ENABLED == 0 {
                continue;
            }
            if snapshot.state & PENDING == 0 {
                if snapshot.deadline_ns > now {
                    continue;
                }
                timer.begin_update();
                timer.state.fetch_or(PENDING, Ordering::Release);
                timer.end_update();
            }
            let ready = timer.snapshot();
            let event = timer_event(ready);
            copy_out_event_sized(process, write, output_address, &event, is_64)?;
            output_address += stride;
            count += 1;
            timer.begin_update();
            if ready.flags & EV_ONESHOT != 0 {
                timer.clear();
            } else {
                let next = next_repeating_deadline(ready.deadline_ns, ready.interval_ns, now);
                timer.deadline_ns.store(next, Ordering::Relaxed);
                timer.state.fetch_and(!PENDING, Ordering::Release);
            }
            timer.end_update();
        }
        for note in &queue.sockets {
            if count == capacity {
                break;
            }
            let snapshot = note.snapshot();
            if snapshot.state & USED == 0 || snapshot.state & ENABLED == 0 {
                continue;
            }
            let interests = if snapshot.filter == EVFILT_READ {
                super::network::POLLIN
            } else {
                super::network::POLLOUT
            };
            let (revents, data) =
                super::network::socket_readiness(process, snapshot.ident as u32, interests)?;
            let ready =
                revents & (interests | super::network::POLLERR | super::network::POLLHUP) != 0;
            if !ready {
                if snapshot.state & PENDING != 0 {
                    note.begin_update();
                    note.state.fetch_and(!PENDING, Ordering::Release);
                    note.end_update();
                }
                continue;
            }
            if snapshot.flags & EV_CLEAR != 0 && snapshot.state & PENDING != 0 {
                continue;
            }
            let event = socket_event(snapshot, revents, data);
            copy_out_event_sized(process, write, output_address, &event, is_64)?;
            output_address += stride;
            count += 1;
            note.begin_update();
            if snapshot.flags & EV_ONESHOT != 0 {
                note.clear();
            } else if snapshot.flags & EV_CLEAR != 0 {
                note.state.fetch_or(PENDING, Ordering::Release);
            }
            note.end_update();
        }
            if let Ok(mut procs) = queue.procs.try_lock() {
                for p in procs.iter_mut() {
                    if count == capacity {
                        break;
                    }
                    if !p.used || !p.enabled {
                        continue;
                    }
                    // Keep the registered state pending until this event has
                    // actually been copied out. EFAULT must not consume a
                    // one-shot terminal status or strand its identity.
                    let mut seen_execs = p.seen_execs;
                    let mut seen_forks = p.seen_forks;
                    let mut delivered_exit = p.delivered_exit;
                    let Some((fired, data)) = super::vpm_proc::poll_proc_watch(
                        p.ident,
                        p.identity.as_ref(),
                        p.fflags,
                        &mut seen_execs,
                        &mut seen_forks,
                        &mut delivered_exit,
                    ) else {
                        continue;
                    };
                    let mut event = [0u8; KEVENT_SIZE as usize];
                    event[..8].copy_from_slice(&(p.ident as u64).to_le_bytes());
                    event[8..10].copy_from_slice(&EVFILT_PROC.to_le_bytes());
                    let mut out_flags = p.flags & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
                    if (fired & 0x8000_0000) != 0 {
                        out_flags |= EV_EOF | EV_ONESHOT;
                    }
                    event[10..12].copy_from_slice(&out_flags.to_le_bytes());
                    event[12..16].copy_from_slice(&fired.to_le_bytes());
                    event[16..24].copy_from_slice(&data.to_le_bytes());
                    event[24..32].copy_from_slice(&p.udata.to_le_bytes());
                    copy_out_event_sized(process, write, output_address, &event, is_64)?;
                    p.seen_execs = seen_execs;
                    p.seen_forks = seen_forks;
                    p.delivered_exit = delivered_exit;
                    output_address += stride;
                    count += 1;
                    if (out_flags & EV_ONESHOT != 0) || p.delivered_exit {
                        p.used = false;
                        p.enabled = false;
                        p.identity = None;
                    }
                }
            }
            if let Ok(mut users) = queue.users.try_lock() {
                for u in users.iter_mut() {
                    if count == capacity {
                        break;
                    }
                    if !u.used || !u.enabled || !u.triggered {
                        continue;
                    }
                    let mut event = [0u8; KEVENT_SIZE as usize];
                    event[..8].copy_from_slice(&u.ident.to_le_bytes());
                    event[8..10].copy_from_slice(&EVFILT_USER.to_le_bytes());
                    let out_flags = u.flags & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
                    event[10..12].copy_from_slice(&out_flags.to_le_bytes());
                    event[12..16].copy_from_slice(&u.fflags.to_le_bytes());
                    event[24..32].copy_from_slice(&u.udata.to_le_bytes());
                    copy_out_event_sized(process, write, output_address, &event, is_64)?;
                    output_address += stride;
                    count += 1;
                    if u.flags & EV_ONESHOT != 0 {
                        u.used = false;
                        u.enabled = false;
                    } else if u.flags & EV_CLEAR != 0 {
                        u.triggered = false;
                    }
                }
            }
        Ok((output_address, count))
    }

    fn next_deadline(&self, queue: &Queue) -> Option<u64> {
        queue
            .timers
            .iter()
            .filter_map(|timer| {
                let snapshot = timer.snapshot();
                (snapshot.state & USED != 0 && snapshot.state & ENABLED != 0)
                    .then_some(snapshot.deadline_ns)
            })
            .min()
    }
}

fn event_flags(event: &[u8; KEVENT_SIZE as usize]) -> u16 {
    u16::from_le_bytes(event[10..12].try_into().unwrap())
}

pub(crate) fn scale_interval(data: i64, fflags: u32) -> Result<u64, u32> {
    if data < 0 {
        return Err(EINVAL);
    }
    if fflags & NOTE_MACHTIME != 0
        || (fflags & NOTE_MACH_CONTINUOUS_TIME != 0 && (fflags & 0x7) == 0)
    {
        let value = (data as u128).saturating_mul(125) / 3;
        return Ok(value.min(u64::MAX as u128) as u64);
    }
    let multiplier = match fflags & 0xf {
        0 => 1_000_000u128, // XNU default: milliseconds.
        NOTE_SECONDS => 1_000_000_000u128,
        NOTE_USECONDS => 1_000u128,
        NOTE_NSECONDS => 1u128,
        _ => return Err(ENOTSUP),
    };
    let value = (data as u128).checked_mul(multiplier).ok_or(EINVAL)?;
    u64::try_from(value).map_err(|_| EINVAL)
}

pub(crate) fn next_repeating_deadline(previous: u64, interval: u64, now: u64) -> u64 {
    if interval == 0 {
        return u64::MAX;
    }
    let Some(next) = previous.checked_add(interval) else {
        return u64::MAX;
    };
    if next > now {
        return next;
    }
    let periods = (now - next) / interval + 1;
    match (periods as u128)
        .checked_mul(interval as u128)
        .and_then(|delta| (next as u128).checked_add(delta))
    {
        Some(value) if value <= u64::MAX as u128 => value as u64,
        _ => u64::MAX,
    }
}

pub(crate) fn clock_now(process: &Process) -> Result<u64, u32> {
    let clock = process.clock.ok_or(EIO)?;
    let mut value = 0u64;
    if unsafe { clock(process.host_context, 0, &mut value) } != 0 {
        return Err(EIO);
    }
    Ok(value)
}

fn read_timeout(process: &Process, read: super::CopyIn, address: u64) -> Result<Option<u64>, u32> {
    if address == 0 {
        return Ok(None);
    }
    let mut bytes = [0u8; 16];
    if unsafe {
        read(
            process.host_context,
            address,
            bytes.as_mut_ptr(),
            bytes.len(),
        )
    } != 0
    {
        return Err(EFAULT);
    }
    let seconds = i64::from_le_bytes(bytes[..8].try_into().unwrap());
    let nanoseconds = i64::from_le_bytes(bytes[8..16].try_into().unwrap());
    if seconds < 0 || !(0..1_000_000_000).contains(&nanoseconds) {
        return Err(EINVAL);
    }
    let value = (seconds as u128)
        .checked_mul(1_000_000_000u128)
        .and_then(|value| value.checked_add(nanoseconds as u128))
        .ok_or(EINVAL)?;
    Ok(Some(u64::try_from(value).map_err(|_| EINVAL)?))
}

fn copy_in_event(
    process: &Process,
    read: super::CopyIn,
    address: u64,
) -> Result<[u8; KEVENT_SIZE as usize], u32> {
    if address == 0 {
        return Err(EFAULT);
    }
    let mut event = [0u8; KEVENT_SIZE as usize];
    if unsafe {
        read(
            process.host_context,
            address,
            event.as_mut_ptr(),
            event.len(),
        )
    } != 0
    {
        return Err(EFAULT);
    }
    Ok(event)
}

fn copy_out_event_sized(
    process: &Process,
    write: super::CopyOut,
    address: u64,
    event: &[u8; KEVENT_SIZE as usize],
    is_64: bool,
) -> Result<(), u32> {
    if address == 0 {
        return Err(EFAULT);
    }
    if is_64 {
        let mut ev64 = [0u8; KEVENT64_SIZE as usize];
        ev64[..KEVENT_SIZE as usize].copy_from_slice(event);
        if unsafe { write(process.host_context, address, ev64.as_ptr(), ev64.len()) } != 0 {
            return Err(EFAULT);
        }
    } else if unsafe { write(process.host_context, address, event.as_ptr(), event.len()) } != 0 {
        return Err(EFAULT);
    }
    Ok(())
}

fn timer_event(snapshot: TimerSnapshot) -> [u8; KEVENT_SIZE as usize] {
    let mut event = [0u8; KEVENT_SIZE as usize];
    event[..8].copy_from_slice(&snapshot.ident.to_le_bytes());
    event[8..10].copy_from_slice(&EVFILT_TIMER.to_le_bytes());
    let flags = snapshot.flags & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
    event[10..12].copy_from_slice(&flags.to_le_bytes());
    event[12..16].copy_from_slice(&snapshot.fflags.to_le_bytes());
    event[16..24].copy_from_slice(&1u64.to_le_bytes());
    event[24..32].copy_from_slice(&snapshot.udata.to_le_bytes());
    event
}

fn socket_event(snapshot: SocketSnapshot, revents: u32, data: i64) -> [u8; KEVENT_SIZE as usize] {
    let mut event = [0u8; KEVENT_SIZE as usize];
    event[..8].copy_from_slice(&snapshot.ident.to_le_bytes());
    event[8..10].copy_from_slice(&snapshot.filter.to_le_bytes());
    let mut flags = snapshot.flags & !(EV_ADD | EV_DELETE | EV_RECEIPT | EV_DISABLE);
    if revents & super::network::POLLHUP != 0 && data == 0 {
        // Cached bytes remain readable after HUP; only an empty stream is EOF.
        flags |= EV_EOF;
    }
    event[10..12].copy_from_slice(&flags.to_le_bytes());
    event[12..16].copy_from_slice(&snapshot.fflags.to_le_bytes());
    event[16..24].copy_from_slice(&data.to_le_bytes());
    event[24..32].copy_from_slice(&snapshot.udata.to_le_bytes());
    event
}

fn receipt(mut event: [u8; KEVENT_SIZE as usize], error: u32) -> [u8; KEVENT_SIZE as usize] {
    let flags = event_flags(&event) | EV_ERROR;
    event[10..12].copy_from_slice(&flags.to_le_bytes());
    event[16..24].copy_from_slice(&(error as u64).to_le_bytes());
    event
}

#[cfg(test)]
mod tests {
    #![allow(unused_assignments)]

    use super::*;
    use std::ffi::c_void;

    std::thread_local! {
        static CURRENT_HOST: std::cell::Cell<*mut Host> = const {
            std::cell::Cell::new(std::ptr::null_mut())
        };
    }

    struct Host {
        memory: [u8; 16384],
        now: u64,
        step: u64,
        clock_error: u32,
        clock_calls: u32,
        leaves: u32,
        enters: u32,
        revents: u32,
        available: i64,
        poll_error: u32,
        poll_calls: u32,
    }

    impl Default for Host {
        fn default() -> Self {
            Self {
                memory: [0xaa; 16384],
                now: 1_000_000,
                step: 0,
                clock_error: 0,
                clock_calls: 0,
                leaves: 0,
                enters: 0,
                revents: 0,
                available: 0,
                poll_error: 0,
                poll_calls: 0,
            }
        }
    }

    unsafe extern "C" fn clock(context: *const c_void, kind: u32, output: *mut u64) -> u32 {
        assert_eq!(kind, 0);
        let host = &mut *(context as *mut Host);
        host.clock_calls += 1;
        *output = host.now;
        host.now = host.now.saturating_add(host.step);
        host.clock_error
    }

    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        output: *mut u8,
        size: usize,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        let Ok(start) = usize::try_from(address) else {
            return EFAULT;
        };
        let Some(end) = start.checked_add(size) else {
            return EFAULT;
        };
        let Some(destination) = host.memory.get_mut(start..end) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(destination.as_ptr(), output, size);
        0
    }

    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        input: *const u8,
        size: usize,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        let Ok(start) = usize::try_from(address) else {
            return EFAULT;
        };
        let Some(end) = start.checked_add(size) else {
            return EFAULT;
        };
        let Some(destination) = host.memory.get_mut(start..end) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(input, destination.as_mut_ptr(), size);
        0
    }

    unsafe extern "C" fn leave() {
        CURRENT_HOST.with(|host| (*host.get()).leaves += 1);
    }

    unsafe extern "C" fn enter() {
        CURRENT_HOST.with(|host| (*host.get()).enters += 1);
    }

    unsafe extern "C" fn poll(
        context: *const c_void,
        records: *mut super::super::network::HmNetPollFd,
        count: usize,
        timeout: i32,
        ready: *mut u32,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        assert_eq!(timeout, 0);
        host.poll_calls += 1;
        *ready = 0;
        if host.poll_error != 0 {
            return host.poll_error;
        }
        for record in std::slice::from_raw_parts_mut(records, count) {
            if record.descriptor < 0 {
                record.revents = 0;
                continue;
            }
            record.revents = host.revents;
            record.data = host.available;
            if record.revents != 0 {
                *ready += 1;
            }
        }
        0
    }

    unsafe extern "C" fn close(_: *const c_void, _: i32) -> u32 {
        0
    }

    unsafe extern "C" fn open(
        _: *const c_void,
        _: i32,
        _: *const u8,
        _: usize,
        _: u32,
        _: u32,
        _: *mut i32,
    ) -> u32 {
        78
    }

    fn process(host: &mut Host) -> Process {
        CURRENT_HOST.with(|current| current.set(host));
        put_timeout(host, 2048, 0, 0);
        let mut process = Process::new(1, 0, 2);
        process.host_context = (host as *mut Host).cast();
        process.clock = Some(clock);
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.open = Some(open);
        process.close = Some(close);
        process.net_poll = Some(poll);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        process
    }

    fn frame(
        fd: u32,
        changes: u64,
        nchanges: i32,
        events: u64,
        nevents: i32,
        timeout: u64,
    ) -> TrapFrame {
        let timeout = if timeout == 0 && nevents > 0 {
            2048
        } else {
            timeout
        };
        TrapFrame {
            number: 363,
            arguments: [
                fd as u64,
                changes,
                nchanges as u64,
                events,
                nevents as u64,
                timeout,
                0,
                0,
            ],
            ..Default::default()
        }
    }

    fn infinite_frame(
        fd: u32,
        changes: u64,
        nchanges: i32,
        events: u64,
        nevents: i32,
    ) -> TrapFrame {
        let mut result = frame(fd, changes, nchanges, events, nevents, 0);
        result.arguments[5] = 0;
        result
    }

    fn timer(
        ident: u64,
        flags: u16,
        fflags: u32,
        data: i64,
        udata: u64,
    ) -> [u8; KEVENT_SIZE as usize] {
        let mut event = [0u8; KEVENT_SIZE as usize];
        event[..8].copy_from_slice(&ident.to_le_bytes());
        event[8..10].copy_from_slice(&EVFILT_TIMER.to_le_bytes());
        event[10..12].copy_from_slice(&flags.to_le_bytes());
        event[12..16].copy_from_slice(&fflags.to_le_bytes());
        event[16..24].copy_from_slice(&data.to_le_bytes());
        event[24..32].copy_from_slice(&udata.to_le_bytes());
        event
    }

    fn socket_change(
        ident: u64,
        filter: i16,
        flags: u16,
        udata: u64,
    ) -> [u8; KEVENT_SIZE as usize] {
        let mut event = [0u8; KEVENT_SIZE as usize];
        event[..8].copy_from_slice(&ident.to_le_bytes());
        event[8..10].copy_from_slice(&filter.to_le_bytes());
        event[10..12].copy_from_slice(&flags.to_le_bytes());
        event[24..32].copy_from_slice(&udata.to_le_bytes());
        event
    }

    fn put_timer(host: &mut Host, address: u64, event: &[u8; KEVENT_SIZE as usize]) {
        host.memory[address as usize..address as usize + event.len()].copy_from_slice(event);
    }

    fn put_timeout(host: &mut Host, address: u64, seconds: i64, nanoseconds: i64) {
        host.memory[address as usize..address as usize + 8].copy_from_slice(&seconds.to_le_bytes());
        host.memory[address as usize + 8..address as usize + 16]
            .copy_from_slice(&nanoseconds.to_le_bytes());
    }

    fn output_u16(host: &Host, address: u64, offset: usize) -> u16 {
        u16::from_le_bytes(
            host.memory[address as usize + offset..address as usize + offset + 2]
                .try_into()
                .unwrap(),
        )
    }

    fn output_u64(host: &Host, address: u64, offset: usize) -> u64 {
        u64::from_le_bytes(
            host.memory[address as usize + offset..address as usize + offset + 8]
                .try_into()
                .unwrap(),
        )
    }

    #[test]
    fn proc_watch_kevent_retains_exit_status_after_wait4_reap() {
        use crate::darwin::vpm_proc::{self, NOTE_EXIT, NOTE_EXITSTATUS};
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let parent = Process::new(95_004, 1, 1);
        let child = 95_005u32;
        vpm_proc::register_process(child, parent.pid, 0, 0, "/synthetic/child");
        let fd = state.create();
        let mut note = socket_change(child as u64, EVFILT_PROC, EV_ADD | EV_ENABLE, 0x1234);
        note[12..16].copy_from_slice(&(NOTE_EXIT | NOTE_EXITSTATUS).to_le_bytes());
        put_timer(&mut host, 64, &note);
        assert_eq!(state.kevent(&process, &frame(fd, 64, 1, 4096, 1, 0)), Some(Ok(0)));
        vpm_proc::mark_process_exited(child, 15);
        let mut wait = TrapFrame::default();
        wait.arguments[0] = child as u64;
        assert!(vpm_proc::dispatch_wait4(&parent, &mut wait));
        assert_eq!(wait.result[0], child as u64);
        assert!(!vpm_proc::pid_exists(child));
        assert_eq!(state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)), Some(Ok(1)));
        let flags = u32::from_le_bytes(host.memory[4108..4112].try_into().unwrap());
        assert_eq!(flags, NOTE_EXIT | NOTE_EXITSTATUS);
        assert_eq!(output_u64(&host, 4096, 16), 15);
        assert_eq!(output_u64(&host, 4096, 24), 0x1234);
        assert_eq!(state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)), Some(Ok(0)));
    }

    #[test]
    fn proc_watch_kevent_copyout_fault_does_not_consume_terminal_event() {
        use crate::darwin::vpm_proc::{self, NOTE_EXIT, NOTE_EXITSTATUS};
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let parent = Process::new(97_003, 1, 1);
        let child = 97_004u32;
        vpm_proc::register_process(child, parent.pid, 0, 0, "/synthetic/child");
        let fd = state.create();
        let mut note = socket_change(child as u64, EVFILT_PROC, EV_ADD | EV_ENABLE, 0x1234);
        note[12..16].copy_from_slice(&(NOTE_EXIT | NOTE_EXITSTATUS).to_le_bytes());
        put_timer(&mut host, 64, &note);
        assert_eq!(state.kevent(&process, &frame(fd, 64, 1, 4096, 1, 0)), Some(Ok(0)));
        vpm_proc::mark_process_exited(child, 15);
        let mut wait = TrapFrame::default();
        wait.arguments[0] = child as u64;
        assert!(vpm_proc::dispatch_wait4(&parent, &mut wait));
        assert!(!vpm_proc::pid_exists(child));
        let invalid = host.memory.len() as u64 + 64;
        assert_eq!(state.kevent(&process, &frame(fd, 0, 0, invalid, 1, 0)), Some(Err(EFAULT)));
        assert_eq!(state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)), Some(Ok(1)));
        assert_eq!(u32::from_le_bytes(host.memory[4108..4112].try_into().unwrap()), NOTE_EXIT | NOTE_EXITSTATUS);
        assert_eq!(output_u64(&host, 4096, 16), 15);
        assert_eq!(output_u64(&host, 4096, 24), 0x1234);
        assert_eq!(state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)), Some(Ok(0)));
    }

    #[test]
    fn create_close_validate_virtual_fds_and_timer_cancellation() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        assert_ne!(fd, 0);
        assert!(state
            .kevent(&process, &frame(fd, 0, 0, 4096, 1, 0))
            .is_some());
        assert!(state.close(fd));
        assert!(!state.close(fd));
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Err(EBADF))
        );
        assert_eq!(state.create(), fd);
        assert!(state.close(fd));
        assert_eq!(
            state.kevent(&process, &frame(123, 0, 0, 4096, 1, 0)),
            Some(Err(EBADF))
        );
    }

    #[test]
    fn one_shot_expires_only_at_real_deadline_and_drains_once() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &timer(7, EV_ADD | EV_ENABLE | EV_ONESHOT, 0, 5, 0x1234),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 4_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 1_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(output_u64(&host, 4096, 0), 7);
        assert_eq!(output_u16(&host, 4096, 8), EVFILT_TIMER as u16);
        assert_eq!(output_u64(&host, 4096, 16), 1);
        assert_eq!(output_u64(&host, 4096, 24), 0x1234);
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
    }

    #[test]
    fn repeating_timer_rearms_in_phase_without_past_deadline_storm() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(&mut host, 1024, &timer(9, EV_ADD | EV_ENABLE, 0, 2, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 2_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 8_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
    }

    #[test]
    fn disable_enable_delete_and_missing_delete_have_real_state_transitions() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &timer(3, EV_ADD | EV_ENABLE | EV_DISABLE, 0, 1, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 2, 0)),
            Some(Ok(0))
        );
        put_timer(&mut host, 1024, &timer(3, EV_ENABLE, 0, 1, 0));
        host.now += 1_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 2, 0)),
            Some(Ok(1))
        );
        put_timer(&mut host, 1024, &timer(3, EV_DELETE, 0, 0, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 2, 0)),
            Some(Ok(0))
        );
        put_timer(&mut host, 1024, &timer(3, EV_DELETE | EV_RECEIPT, 0, 0, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 2, 0)),
            Some(Ok(1))
        );
        assert_eq!(output_u16(&host, 4096, 10) & EV_ERROR, EV_ERROR);
        assert_eq!(output_u64(&host, 4096, 16), ENOENT as u64);
    }

    #[test]
    fn time_units_and_absolute_mach_deadlines_are_checked_exactly() {
        for (fflags, data, delta) in [
            (NOTE_SECONDS, 2, 2_000_000_000),
            (NOTE_USECONDS, 2, 2_000),
            (NOTE_NSECONDS, 2, 2),
            (NOTE_MACHTIME, 3, 125),
            (0, 2, 2_000_000),
        ] {
            let state = State::default();
            let mut host = Host::default();
            let process = process(&mut host);
            let fd = state.create();
            put_timer(
                &mut host,
                1024,
                &timer(1, EV_ADD | EV_ENABLE | EV_ONESHOT, fflags, data, 0),
            );
            assert_eq!(
                state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
                Some(Ok(0)),
                "fflags={fflags}"
            );
            host.now += delta - 1;
            assert_eq!(
                state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
                Some(Ok(0)),
                "fflags={fflags}"
            );
            host.now += 1;
            assert_eq!(
                state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
                Some(Ok(1)),
                "fflags={fflags}"
            );
        }
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        let absolute_ticks = super::super::ns_to_mach_ticks(host.now) + 3; // +125 ns
        put_timer(
            &mut host,
            1024,
            &timer(
                2,
                EV_ADD | EV_ENABLE | EV_ONESHOT,
                NOTE_NSECONDS | NOTE_ABSOLUTE | NOTE_MACHTIME,
                absolute_ticks as i64,
                0,
            ),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 125;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );

        // Wall-clock absolute EVFILT_TIMER (NOTE_ABSOLUTE | NOTE_NSECONDS without NOTE_MACHTIME)
        // plus NOTE_LEEWAY / NOTE_MACH_CONTINUOUS_TIME must succeed and fire when due.
        let past_wall_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
            - 1_000_000;
        put_timer(
            &mut host,
            1024,
            &timer(
                3,
                EV_ADD | EV_ENABLE | EV_ONESHOT,
                NOTE_NSECONDS | NOTE_ABSOLUTE | NOTE_LEEWAY | NOTE_MACH_CONTINUOUS_TIME,
                past_wall_ns as i64,
                0,
            ),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(1))
        );
    }

    #[test]
    fn blocking_wait_uses_clock_and_balanced_gate_hooks() {
        let state = State::default();
        let mut host = Host {
            step: 250_000,
            ..Default::default()
        };
        let process = process(&mut host);
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &timer(8, EV_ADD | EV_ENABLE | EV_ONESHOT, 0, 2, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        assert_eq!(
            state.kevent(&process, &infinite_frame(fd, 0, 0, 4096, 1)),
            Some(Ok(1))
        );
        assert!(host.leaves > 0);
        assert_eq!(host.leaves, host.enters);
        assert!(host.now >= 3_000_000);
    }

    #[test]
    fn finite_wait_timeout_is_not_reported_as_timer_expiry() {
        let state = State::default();
        let mut host = Host {
            step: 250_000,
            ..Default::default()
        };
        let process = process(&mut host);
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &timer(8, EV_ADD | EV_ENABLE | EV_ONESHOT, 0, 5, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        put_timeout(&mut host, 2048, 0, 1_000_000);
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 2048)),
            Some(Ok(0))
        );
        assert!(host.leaves > 0);
        assert_eq!(host.leaves, host.enters);
        assert!(host.memory[4096..4128].iter().all(|&byte| byte == 0xaa));
    }

    #[test]
    fn unbounded_wait_without_source_or_hooks_is_explicitly_unsupported() {
        let state = std::sync::Arc::new(State::default());
        let mut host = Host::default();
        let process_with_hooks = process(&mut host);
        let fd = state.create();
        let closer = std::thread::spawn({
            let state = state.clone();
            move || {
                std::thread::sleep(Duration::from_millis(10));
                assert!(state.close(fd));
            }
        });
        assert_eq!(
            state.kevent(&process_with_hooks, &infinite_frame(fd, 0, 0, 4096, 1)),
            Some(Err(EBADF))
        );
        closer.join().unwrap();
        let state = State::default();
        let process_with_hooks = process(&mut host);
        let fd = state.create();
        put_timer(&mut host, 1024, &timer(8, EV_ADD | EV_ENABLE, 0, 5, 0));
        assert_eq!(
            state.kevent(&process_with_hooks, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        let mut process_without_hooks = process(&mut host);
        process_without_hooks.wait_leave = None;
        process_without_hooks.wait_enter = None;
        assert_eq!(
            state.kevent(&process_without_hooks, &infinite_frame(fd, 0, 0, 4096, 1)),
            Some(Err(ENOTSUP))
        );
    }

    #[test]
    fn stalled_clock_bounds_blocking_wait_without_fake_expiry() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(&mut host, 1024, &timer(8, EV_ADD | EV_ENABLE, 0, 5, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        assert_eq!(
            state.kevent(&process, &infinite_frame(fd, 0, 0, 4096, 1)),
            Some(Err(EIO))
        );
        assert!(host.leaves > 0);
        assert_eq!(host.leaves, host.enters);
        assert!(host.memory[4096..4128].iter().all(|&byte| byte == 0xaa));
    }

    #[test]
    fn stopping_a_wait_returns_eintr_not_expiry() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(&mut host, 1024, &timer(8, EV_ADD | EV_ENABLE, 0, 5, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        process.stopping.store(true, Ordering::Release);
        assert_eq!(
            state.kevent(&process, &infinite_frame(fd, 0, 0, 4096, 1)),
            Some(Err(EINTR))
        );
    }

    #[test]
    fn invalid_inputs_and_buffers_return_errors_without_mutation() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 1, 4096, 1, 0)),
            Some(Err(EFAULT))
        );
        put_timer(&mut host, 1024, &timer(1, EV_ADD, 0, 1, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 0, 1, 0)),
            Some(Err(EFAULT))
        );
        put_timer(&mut host, 1024, &timer(1, EV_ADD, 0, -1, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 0, 0)),
            Some(Err(EINVAL))
        );
        put_timer(&mut host, 1024, &timer(1, EV_ADD, 0, 0, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 0, 0)),
            Some(Err(EINVAL))
        );
        put_timer(
            &mut host,
            1024,
            &timer(1, EV_ADD, NOTE_SECONDS | NOTE_USECONDS, 1, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 0, 0)),
            Some(Err(ENOTSUP))
        );
        put_timer(&mut host, 1024, &timer(1, 0x80, 0, 1, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 0, 0)),
            Some(Err(ENOTSUP))
        );
        put_timer(
            &mut host,
            1024,
            &timer(1, EV_ADD, NOTE_SECONDS, i64::MAX, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 0, 0)),
            Some(Err(EINVAL))
        );
        put_timeout(&mut host, 2048, -1, 0);
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 2048)),
            Some(Err(EINVAL))
        );
        put_timeout(&mut host, 2048, 0, 1_000_000_000);
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 2048)),
            Some(Err(EINVAL))
        );
    }

    #[test]
    fn queue_capacity_and_registration_error_receipts_are_bounded() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        for ident in 0..TIMERS as u64 {
            put_timer(
                &mut host,
                1024,
                &timer(ident, EV_ADD | EV_ENABLE, 0, 100, 0),
            );
            assert_eq!(
                state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
                Some(Ok(0))
            );
        }
        put_timer(
            &mut host,
            1024,
            &timer(99, EV_ADD | EV_ENABLE | EV_RECEIPT, 0, 100, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(output_u16(&host, 4096, 10) & EV_ERROR, EV_ERROR);
        assert_eq!(output_u64(&host, 4096, 16), ENOSPC as u64);
    }

    #[test]
    fn failed_output_copy_does_not_drain_pending_timer() {
        let state = State::default();
        let mut host = Host::default();
        let process = process(&mut host);
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &timer(7, EV_ADD | EV_ENABLE | EV_ONESHOT, 0, 1, 0),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.now += 1_000_000;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, u64::MAX, 1, 0)),
            Some(Err(EFAULT))
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );
    }

    #[test]
    fn close_during_blocked_wait_returns_ebadf() {
        let state = std::sync::Arc::new(State::default());
        let mut host = Box::new(Host::default());
        let process = Box::new(process(&mut host));
        let fd = state.create();
        put_timer(&mut host, 1024, &timer(8, EV_ADD | EV_ENABLE, 0, 5, 0));
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        let address = (&*process as *const Process) as usize;
        let worker_state = state.clone();
        let worker = std::thread::spawn(move || unsafe {
            CURRENT_HOST.with(|current| {
                current.set((*(address as *const Process)).host_context as *mut Host)
            });
            worker_state.kevent(
                &*(address as *const Process),
                &infinite_frame(fd, 0, 0, 4096, 1),
            )
        });
        std::thread::sleep(Duration::from_millis(10));
        assert!(state.close(fd));
        assert_eq!(worker.join().unwrap(), Some(Err(EBADF)));
    }

    #[test]
    fn socket_read_write_clear_oneshot_and_close_fd() {
        let mut host = Host::default();
        let process = process(&mut host);
        let state = &process.ordinary_kqueue;
        assert_eq!(process.files.insert_socket(91), Some(3));
        let fd = state.create();
        put_timer(
            &mut host,
            1024,
            &socket_change(3, EVFILT_READ, EV_ADD | EV_ENABLE | EV_CLEAR, 0x55),
        );
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.revents = super::super::network::POLLIN;
        host.available = 7;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(output_u16(&host, 4096, 8), EVFILT_READ as u16);
        assert_eq!(output_u64(&host, 4096, 16), 7);
        assert_eq!(output_u64(&host, 4096, 24), 0x55);
        // EV_CLEAR suppresses a repeated level until readiness first drops.
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.revents = 0;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
        host.revents = super::super::network::POLLIN;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(1))
        );

        put_timer(
            &mut host,
            1024,
            &socket_change(3, EVFILT_WRITE, EV_ADD | EV_ENABLE | EV_ONESHOT, 0x66),
        );
        host.revents = super::super::network::POLLOUT | super::super::network::POLLHUP;
        host.available = 0;
        assert_eq!(
            state.kevent(&process, &frame(fd, 1024, 1, 4096, 1, 0)),
            Some(Ok(1))
        );
        assert_eq!(output_u16(&host, 4096, 8), EVFILT_WRITE as u16);
        assert_ne!(output_u16(&host, 4096, 10) & EV_EOF, 0);
        assert_eq!(output_u64(&host, 4096, 24), 0x66);
        host.revents = super::super::network::POLLIN;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );

        let mut close = TrapFrame {
            number: 6,
            arguments: [3, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut close));
        assert_eq!(close.result[0], 0);
        host.revents = super::super::network::POLLIN;
        assert_eq!(
            state.kevent(&process, &frame(fd, 0, 0, 4096, 1, 0)),
            Some(Ok(0))
        );
    }

    #[test]
    fn dispatch_closes_kqueue_before_files_and_read_write_return_enxio() {
        let mut host = Host::default();
        let process = process(&mut host);
        let state = &process.ordinary_kqueue;
        let fd = state.create();
        for number in [3, 4] {
            let mut frame = TrapFrame {
                number,
                arguments: [fd as u64, 0, 0, 0, 0, 0, 0, 0],
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 6);
        }
        for number in [6, 399] {
            let fd = if number == 399 { state.create() } else { fd };
            let mut frame = TrapFrame {
                number,
                arguments: [fd as u64, 0, 0, 0, 0, 0, 0, 0],
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert!(!state.contains(fd));
        }
    }

    #[test]
    fn wrong_syscall_and_missing_callbacks_fall_through() {
        let state = State::default();
        let process = Process::new(1, 0, 2);
        let mut frame = frame(state.create(), 0, 0, 4096, 1, 0);
        assert_eq!(state.kevent(&process, &frame), None);
        frame.number = 368;
        assert_eq!(state.kevent(&process, &frame), None);
    }

    #[test]
    fn enospc_matches_darwin_errno_and_timer_seqlock_stays_even() {
        assert_eq!(ENOSPC, 28);
        let timer = Timer::default();
        timer.begin_update();
        assert_eq!(timer.sequence.load(Ordering::Acquire) & 1, 1);
        timer.end_update();
        assert_eq!(timer.sequence.load(Ordering::Acquire), 2);
    }
}
