//! Owned, bounded Mach semaphores. Tokens and FIFO/LIFO grants are real;
//! the guest gate is released only while waiting for an actual notification.
use super::abi::{KernReturn, SyncPolicy, Syscall};
use super::{Process, TrapFrame};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Condvar, Mutex,
};
use std::time::{Duration, Instant};

const LIMIT: usize = 256;
const WAITERS: usize = 32;
#[derive(Clone, Copy, Default)]
struct Waiter {
    id: u64,
    state: u8,
}
#[derive(Clone, Copy, Default)]
struct Entry {
    name: u32,
    count: u32,
    policy: u32,
    next: u64,
    waiters: [Waiter; WAITERS],
}
struct Pool {
    entries: Vec<Entry>,
    waits: u64,
    signals: u64,
    last_wait: u32,
    last_signal: u32,
    signal_epoch: u64,
}
pub(crate) struct State {
    pool: Mutex<Pool>,
    cv: Condvar,
    hwm: AtomicUsize,
}
impl Default for State {
    fn default() -> Self {
        Self {
            pool: Mutex::new(Pool {
                entries: vec![Entry::default(); LIMIT],
                waits: 0,
                signals: 0,
                last_wait: 0,
                last_signal: 0,
                signal_epoch: 0,
            }),
            cv: Condvar::new(),
            hwm: AtomicUsize::new(0),
        }
    }
}
impl State {
    pub(crate) fn notify_all(&self) {
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.signal_epoch = pool.signal_epoch.wrapping_add(1);
        self.cv.notify_all();
    }

    fn wait_epoch(&self) -> u64 {
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signal_epoch
    }

    fn wait_for_signal(&self, observed: u64, timeout: Option<Duration>) {
        let pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if pool.signal_epoch != observed {
            return;
        }
        let dur = timeout
            .map(|d| d.min(Duration::from_millis(250)))
            .unwrap_or_else(|| Duration::from_millis(250));
        let _ = self.cv.wait_timeout(pool, dur);
    }

    pub(crate) fn create(&self, process: &Process, policy: u32, count: i32) -> Result<u32, u32> {
        if !matches!(
            SyncPolicy::from_raw(policy),
            Some(SyncPolicy::Fifo | SyncPolicy::Lifo)
        ) || count < 0
        {
            return Err(KernReturn::InvalidArgument.code());
        }
        let name = process
            .ports
            .construct_send()
            .ok_or(KernReturn::ResourceShortage.code())?;
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(idx) = pool.entries.iter().position(|e| e.name == 0) else {
            process.ports.discard_unpublished(name);
            return Err(KernReturn::ResourceShortage.code());
        };
        pool.entries[idx] = Entry {
            name,
            count: count as u32,
            policy,
            ..Entry::default()
        };
        self.hwm.fetch_max(idx + 1, Ordering::Release);
        drop(pool);
        process
            .mach_hub
            .register_semaphore(process, name, count as u32);
        Ok(name)
    }
    pub(crate) fn abandon(&self, process: &Process, name: u32) {
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = pool.entries[..hwm].iter_mut().find(|e| e.name == name) {
            *entry = Entry::default();
            pool.signal_epoch = pool.signal_epoch.wrapping_add(1);
            self.cv.notify_all();
        }
        drop(pool);
        process.mach_hub.destroy_semaphore(process.pid, name);
        process.ports.discard_unpublished(name);
    }

    pub(crate) fn destroy(&self, process: &Process, name: u32) -> u32 {
        if name == 0 {
            return KernReturn::InvalidArgument.code();
        }
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let found = {
            let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = pool.entries[..hwm].iter_mut().find(|e| e.name == name) {
                *entry = Entry::default();
                pool.signal_epoch = pool.signal_epoch.wrapping_add(1);
                self.cv.notify_all();
                true
            } else {
                false
            }
        };
        if !found {
            return KernReturn::InvalidArgument.code();
        }
        process.mach_hub.destroy_semaphore(process.pid, name);
        let _ = process.ports.deallocate(name);
        KernReturn::Success.code()
    }
    fn contains(&self, name: u32) -> bool {
        if name == 0 {
            return false;
        }
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        self.pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries[..hwm]
            .iter()
            .any(|e| e.name == name)
    }
    fn grant(entry: &mut Entry) -> u32 {
        let next = if SyncPolicy::from_raw(entry.policy) == Some(SyncPolicy::Lifo) {
            entry
                .waiters
                .iter_mut()
                .filter(|w| w.state == 1)
                .max_by_key(|w| w.id)
        } else {
            entry
                .waiters
                .iter_mut()
                .filter(|w| w.state == 1)
                .min_by_key(|w| w.id)
        };
        if let Some(waiter) = next {
            waiter.state = 2;
            KernReturn::Success.code()
        } else if entry.count < i32::MAX as u32 {
            entry.count += 1;
            KernReturn::Success.code()
        } else {
            KernReturn::ResourceShortage.code()
        }
    }
    pub(super) fn signal(&self, name: u32) -> u32 {
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.signals += 1;
        pool.last_signal = name;
        let res = pool.entries[..hwm]
            .iter_mut()
            .find(|e| e.name == name)
            .map_or(KernReturn::InvalidArgument.code(), Self::grant);
        if res == KernReturn::Success.code() {
            pool.signal_epoch = pool.signal_epoch.wrapping_add(1);
            self.cv.notify_all();
        }
        res
    }
    fn signal_all(&self, name: u32) -> u32 {
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.signals += 1;
        pool.last_signal = name;
        let Some(entry) = pool.entries[..hwm].iter_mut().find(|e| e.name == name) else {
            return KernReturn::InvalidArgument.code();
        };
        for waiter in &mut entry.waiters {
            if waiter.state == 1 {
                waiter.state = 2;
            }
        }
        pool.signal_epoch = pool.signal_epoch.wrapping_add(1);
        self.cv.notify_all();
        KernReturn::Success.code()
    }
    fn begin(&self, name: u32) -> Result<u64, u32> {
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        pool.waits += 1;
        pool.last_wait = name;
        let entry = pool.entries[..hwm]
            .iter_mut()
            .find(|e| e.name == name)
            .ok_or(KernReturn::InvalidArgument.code())?;
        if entry.count != 0 {
            entry.count -= 1;
            return Ok(0);
        }
        let waiter = entry
            .waiters
            .iter_mut()
            .find(|w| w.state == 0)
            .ok_or(KernReturn::ResourceShortage.code())?;
        entry.next = entry
            .next
            .checked_add(1)
            .ok_or(KernReturn::ResourceShortage.code())?;
        *waiter = Waiter {
            id: entry.next,
            state: 1,
        };
        Ok(waiter.id)
    }
    fn poll(&self, name: u32, id: u64, cancel: bool) -> Option<u32> {
        let hwm = self.hwm.load(Ordering::Acquire).min(LIMIT);
        let mut pool = self.pool.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = pool.entries[..hwm].iter_mut().find(|e| e.name == name) else {
            return Some(KernReturn::Terminated.code());
        };
        let Some(index) = entry
            .waiters
            .iter()
            .position(|w| w.id == id && w.state != 0)
        else {
            return Some(KernReturn::InvalidArgument.code());
        };
        let granted = entry.waiters[index].state == 2;
        if granted || cancel {
            entry.waiters[index] = Waiter::default();
            if cancel && granted {
                Self::grant(entry);
            }
            Some(if cancel {
                KernReturn::Aborted.code()
            } else {
                KernReturn::Success.code()
            })
        } else {
            None
        }
    }
}

pub(super) fn dispatch(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let trap = i32::try_from(frame.number).ok().and_then(Syscall::from_raw)?;
    if !matches!(
        trap,
        Syscall::SemaphoreSignal
            | Syscall::SemaphoreSignalAll
            | Syscall::SemaphoreWait
            | Syscall::SemaphoreWaitSignal
            | Syscall::SemaphoreTimedwait
            | Syscall::SemaphoreTimedwaitSignal
    ) {
        return None;
    }
    fn parse_timedwait_duration(frame: &TrapFrame, trap: Syscall) -> Result<Option<Duration>, u32> {
        if !matches!(
            trap,
            Syscall::SemaphoreTimedwait | Syscall::SemaphoreTimedwaitSignal
        ) {
            return Ok(None);
        }
        let sec_idx = if trap == Syscall::SemaphoreTimedwaitSignal {
            2
        } else {
            1
        };
        let nsec_idx = sec_idx + 1;
        let raw = frame.arguments[sec_idx];
        let sec = raw as u32;
        let packed_nsec = (raw >> 32) as u32 as i32;
        let nsec = if (raw >> 32) != 0 {
            if !(0..1_000_000_000).contains(&packed_nsec) {
                return Err(KernReturn::InvalidArgument.code());
            }
            packed_nsec
        } else {
            let arg_nsec = frame.arguments[nsec_idx] as u32 as i32;
            if !(0..1_000_000_000).contains(&arg_nsec) {
                if arg_nsec == 1_000_000_000 {
                    return Err(KernReturn::InvalidArgument.code());
                }
                // ARM64 callers pack {tv_sec, tv_nsec} in one register and leave
                // the next register uninitialized when tv_nsec == 0.
                0
            } else {
                arg_nsec
            }
        };
        Ok(Some(Duration::new(u64::from(sec), nsec as u32)))
    }
    let name = frame.arguments[0] as u32;
    if frame.arguments[0] != u64::from(name) || !process.ports.has_send(name) {
        return Some(KernReturn::InvalidArgument.code());
    }
    if let Some(shared) = process.mach_hub.lookup_semaphore(process.pid, name) {
        if trap == Syscall::SemaphoreSignal {
            return Some(shared.signal());
        }
        if trap == Syscall::SemaphoreSignalAll {
            return Some(shared.signal_all());
        }
        let is_wait_signal = matches!(
            trap,
            Syscall::SemaphoreWaitSignal | Syscall::SemaphoreTimedwaitSignal
        );
        if is_wait_signal {
            let sig_name = frame.arguments[1] as u32;
            if frame.arguments[1] != u64::from(sig_name) || !process.ports.has_send(sig_name) {
                return Some(KernReturn::InvalidArgument.code());
            }
            let sig_res = if let Some(sig_shared) =
                process.mach_hub.lookup_semaphore(process.pid, sig_name)
            {
                sig_shared.signal()
            } else if process.semaphores.contains(sig_name) {
                process.semaphores.signal(sig_name)
            } else {
                return Some(KernReturn::InvalidArgument.code());
            };
            if sig_res != KernReturn::Success.code() {
                return Some(sig_res);
            }
        }
        let timeout = match parse_timedwait_duration(frame, trap) {
            Ok(t) => t,
            Err(e) => return Some(e),
        };
        match shared.try_acquire() {
            Ok(true) => return Some(KernReturn::Success.code()),
            Err(e) => return Some(e),
            Ok(false) => {}
        }
        if let Some(duration) = timeout {
            if duration.is_zero() {
                return Some(KernReturn::OperationTimedOut.code());
            }
        }
        let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) else {
            return None;
        };
        unsafe { leave() };
        let res = shared.wait(timeout, &process.stopping);
        unsafe { enter() };
        return Some(res);
    }
    if !process.semaphores.contains(name) {
        return Some(KernReturn::InvalidArgument.code());
    }
    if trap == Syscall::SemaphoreSignal {
        let result = process.semaphores.signal(name);
        return Some(result);
    }
    if trap == Syscall::SemaphoreSignalAll {
        let result = process.semaphores.signal_all(name);
        return Some(result);
    }
    // semaphore_wait_signal_trap (-37) and semaphore_timedwait_signal_trap (-39):
    // atomically signal arguments[1] before waiting on arguments[0].
    let is_wait_signal = matches!(
        trap,
        Syscall::SemaphoreWaitSignal | Syscall::SemaphoreTimedwaitSignal
    );
    if is_wait_signal {
        let sig_name = frame.arguments[1] as u32;
        if frame.arguments[1] != u64::from(sig_name)
            || !process.ports.has_send(sig_name)
            || !process.semaphores.contains(sig_name)
        {
            return Some(KernReturn::InvalidArgument.code());
        }
        let sig_res = process.semaphores.signal(sig_name);
        if sig_res != KernReturn::Success.code() {
            return Some(sig_res);
        }
    }
    let timeout = match parse_timedwait_duration(frame, trap) {
        Ok(t) => t,
        Err(e) => return Some(e),
    };
    let id = match process.semaphores.begin(name) {
        Ok(id) => id,
        Err(e) => return Some(e),
    };
    if id == 0 {
        return Some(KernReturn::Success.code());
    }
    if let Some(duration) = timeout {
        if duration.is_zero() {
            process.semaphores.poll(name, id, true);
            return Some(KernReturn::OperationTimedOut.code());
        }
    }
    let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) else {
        process.semaphores.poll(name, id, true);
        return None;
    };
    let deadline = timeout.and_then(|d| Instant::now().checked_add(d));
    loop {
        let observed = process.semaphores.wait_epoch();
        let stopping = process.stopping.load(Ordering::Acquire);
        if let Some(result) = process.semaphores.poll(name, id, stopping) {
            return Some(result);
        }
        let remaining = match deadline {
            Some(end) => {
                let now = Instant::now();
                if now >= end {
                    let result = process.semaphores.poll(name, id, true);
                    return Some(match result.and_then(KernReturn::from_raw) {
                        Some(KernReturn::Aborted) | None => KernReturn::OperationTimedOut.code(),
                        Some(other) => other.code(),
                    });
                }
                Some(end - now)
            }
            None => None,
        };
        unsafe { leave() };
        process.semaphores.wait_for_signal(observed, remaining);
        unsafe { enter() };
    }
}

/// # Safety
/// Caller holds the process lifetime and supplies eight writable words.
#[no_mangle]
pub unsafe extern "C" fn hm_process_semaphore_snapshot(
    process: *const Process,
    out: *mut u64,
    capacity: usize,
) -> usize {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    if out.is_null() || capacity < 8 {
        return 0;
    }
    let pool = process
        .semaphores
        .pool
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut words = [0u64; 8];
    for entry in pool.entries.iter().filter(|e| e.name != 0) {
        words[0] += 1;
        words[3] += u64::from(entry.count);
        words[1] += entry.waiters.iter().filter(|w| w.state == 1).count() as u64;
        words[2] += entry.waiters.iter().filter(|w| w.state == 2).count() as u64;
    }
    words[4] = pool.waits;
    words[5] = pool.signals;
    words[6] = u64::from(pool.last_wait);
    words[7] = u64::from(pool.last_signal);
    std::ptr::copy_nonoverlapping(words.as_ptr(), out, words.len());
    words.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, time::Duration};
    thread_local! { static GATES:Cell<(u32,u32)>=const {Cell::new((0,0))}; }
    unsafe extern "C" fn leave() {
        GATES.with(|s| {
            let (a, b) = s.get();
            s.set((a + 1, b));
        });
    }
    unsafe extern "C" fn enter() {
        GATES.with(|s| {
            let (a, b) = s.get();
            s.set((a, b + 1));
        });
    }
    fn frame(number: i64, name: u32) -> TrapFrame {
        TrapFrame {
            number,
            arguments: [u64::from(name), 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        }
    }
    #[test]
    fn independent_counts_and_owned_ports_do_not_alias() {
        let process = Process::new(1, 0, 1);
        let other = Process::new(2, 0, 2);
        let a = process.semaphores.create(&process, 0, 2).unwrap();
        let b = process.semaphores.create(&process, 0, 0).unwrap();
        assert_ne!(a, b);
        assert_eq!(dispatch(&process, &frame(-36, a)), Some(0));
        assert_eq!(dispatch(&process, &frame(-36, a)), Some(0));
        assert_eq!(dispatch(&process, &frame(-36, a)), None); // no gate: no fake wake
        assert_eq!(dispatch(&other, &frame(-33, a)), Some(4));
        assert_eq!(dispatch(&process, &frame(-33, b)), Some(0));
        assert_eq!(dispatch(&process, &frame(-36, b)), Some(0));
        assert_eq!(dispatch(&process, &frame(-36, a)), None);
        let mut counts = [99u64; 8];
        assert_eq!(
            unsafe { hm_process_semaphore_snapshot(&process, counts.as_mut_ptr(), 7) },
            0
        );
        assert_eq!(counts, [99u64; 8]);
        assert_eq!(
            unsafe { hm_process_semaphore_snapshot(&process, counts.as_mut_ptr(), 8) },
            8
        );
        assert_eq!(counts[..6], [2, 0, 0, 0, 5, 1]);
        assert_eq!((counts[6], counts[7]), (u64::from(a), u64::from(b)));
        assert_eq!(process.semaphores.create(&process, 1, 0), Err(4));
        assert_eq!(process.semaphores.create(&process, 0, -1), Err(4));
    }
    #[test]
    fn ordered_grants_and_cancelled_waiters_preserve_tokens() {
        let process = Process::new(1, 0, 1);
        for policy in [0, 2] {
            let name = process.semaphores.create(&process, policy, 0).unwrap();
            let a = process.semaphores.begin(name).unwrap();
            let b = process.semaphores.begin(name).unwrap();
            let (first, last) = if policy == 0 { (a, b) } else { (b, a) };
            assert_eq!(process.semaphores.signal(name), 0);
            assert_eq!(process.semaphores.poll(name, last, false), None);
            assert_eq!(process.semaphores.poll(name, first, true), Some(14));
            assert_eq!(process.semaphores.poll(name, last, false), Some(0));
            let queued = process.semaphores.begin(name).unwrap();
            assert_ne!(queued, 0);
            assert_eq!(process.semaphores.poll(name, queued, true), Some(14));
            assert_eq!(process.semaphores.signal(name), 0);
            assert_eq!(process.semaphores.begin(name), Ok(0));
        }
    }
    #[test]
    fn wait_balances_gate_and_ignores_unrelated_notifications() {
        let mut process = Process::new(1, 0, 1);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let name = process.semaphores.create(&process, 0, 0).unwrap();
        let completed = std::sync::atomic::AtomicBool::new(false);
        GATES.with(|s| s.set((0, 0)));
        std::thread::scope(|scope| {
            let address = &process as *const Process as usize;
            let completed = &completed;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(3));
                let process = unsafe { &*(address as *const Process) };
                process.xpc.notify();
                std::thread::sleep(Duration::from_millis(3));
                assert!(!completed.load(Ordering::Acquire));
                assert_eq!(dispatch(process, &frame(-33, name)), Some(0));
            });
            assert_eq!(dispatch(&process, &frame(-36, name)), Some(0));
            completed.store(true, Ordering::Release);
        });
        GATES.with(|s| {
            let (left, entered) = s.get();
            assert!(left > 0);
            assert_eq!(left, entered);
        });
    }
    #[test]
    fn stop_notifies_real_waiter_and_returns_aborted() {
        let mut process = Process::new(1, 0, 1);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let name = process.semaphores.create(&process, 0, 0).unwrap();
        GATES.with(|s| s.set((0, 0)));
        std::thread::scope(|scope| {
            let address = &process as *const Process as usize;
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(3));
                unsafe { super::super::hm_process_stop_threads(address as *const Process) };
            });
            assert_eq!(dispatch(&process, &frame(-36, name)), Some(14));
        });
        GATES.with(|s| {
            let (left, entered) = s.get();
            assert!(left > 0);
            assert_eq!(left, entered);
        });
    }
    #[test]
    fn timedwait_handles_immediate_timeout_real_timeout_and_signal_wake() {
        let mut process = Process::new(1, 0, 1);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let name = process.semaphores.create(&process, 0, 0).unwrap();
        let timed = |sec: u64, nsec: u64| TrapFrame {
            number: -38,
            arguments: [u64::from(name), sec, nsec, 0, 0, 0, 0, 0],
            ..TrapFrame::default()
        };
        assert_eq!(dispatch(&process, &timed(0, 1_000_000_000)), Some(4));
        assert_eq!(dispatch(&process, &timed(0, 0)), Some(49));
        assert_eq!(dispatch(&process, &timed(0, 5_000_000)), Some(49));
        assert_eq!(dispatch(&process, &frame(-33, name)), Some(0));
        assert_eq!(dispatch(&process, &timed(0, 0)), Some(0));
    }
    #[test]
    fn timedwait_accepts_packed_arm64_timespec_and_uninitialized_nsec() {
        let mut process = Process::new(1, 0, 1);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let name = process.semaphores.create(&process, 0, 0).unwrap();
        let timed = |arg1: u64, arg2: u64| TrapFrame {
            number: -38,
            arguments: [u64::from(name), arg1, arg2, 0, 0, 0, 0, 0],
            ..TrapFrame::default()
        };
        // Packed {tv_sec=0, tv_nsec=2_000_000} in x1 with garbage in x2.
        assert_eq!(dispatch(&process, &timed(2_000_000u64 << 32, 0xdead_beef)), Some(49));
        // Unpacked tv_sec=0, tv_nsec=0 with uninitialized negative x2 (treated as 0ns).
        assert_eq!(dispatch(&process, &timed(0, u64::MAX)), Some(49));
        // Invalid packed tv_nsec == 1_000_000_000 still fails with KERN_INVALID_ARGUMENT (4).
        assert_eq!(dispatch(&process, &timed(1_000_000_000u64 << 32, 0)), Some(4));
    }
}
