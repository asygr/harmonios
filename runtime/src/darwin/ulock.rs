//! Darwin user locks (__ulock_wait/__ulock_wake) with real blocking.
//!
//! Guest threads execute on host threads inside the syscall trap, so a wait
//! blocks the calling host thread on a process-local waiter table while
//! other guest threads keep running and eventually wake it. This module is
//! the deliberate exception to the allocation-free, lock-free dispatch rule:
//! correctness of a blocked guest thread requires a host condvar here.
//!
//! Semantics follow XNU sys_ulock.c: a mismatched comparison value returns
//! success immediately, a successful wait returns the number of remaining
//! waiters on the same address, an empty wake returns ENOENT, and
//! ULF_NO_ERRNO reports errors as a negative return value without carry.

use super::{Clock, CopyIn, TrapFrame};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
const ENOENT: u32 = 2;
const ESRCH: u32 = 3;
const ETIMEDOUT: u32 = 60;

const UL_OPCODE_MASK: u32 = 0xff;
const UL_COMPARE_AND_WAIT: u32 = 1;
const UL_UNFAIR_LOCK: u32 = 2;
const UL_COMPARE_AND_WAIT_SHARED: u32 = 3;
const UL_UNFAIR_LOCK64_SHARED: u32 = 4;
const UL_COMPARE_AND_WAIT64: u32 = 5;
const UL_COMPARE_AND_WAIT64_SHARED: u32 = 6;

const ULF_WAKE_ALL: u32 = 0x100;
const ULF_WAKE_THREAD: u32 = 0x200;
const ULF_WAKE_ALLOW_NON_OWNER: u32 = 0x400;
const ULF_WAKE_MASK: u32 = 0x0000_0700 | ULF_NO_ERRNO;
const ULF_WAIT_MASK: u32 = 0x0007_0000 | ULF_NO_ERRNO | ULF_DEADLINE;
const ULF_NO_ERRNO: u32 = 0x0100_0000;
const ULF_DEADLINE: u32 = 0x0200_0000;

/// A single blocked guest thread. Wake one pops one slot; wake all drains.
struct Slot {
    woken: Mutex<bool>,
    cond: Condvar,
}

type Key = (usize, u64);

type WaiterVec = Vec<Weak<Slot>>;
type WaiterShardMap = HashMap<Key, WaiterVec>;

#[repr(align(64))]
struct WaiterShard {
    /// Active waiter count in this shard, used for Dekker-ordered lock-free
    /// empty-wake skips in `wake()`.
    waiters: AtomicUsize,
    map: Mutex<WaiterShardMap>,
}

const SHARDS: usize = 64;
static WAITERS: std::sync::OnceLock<[WaiterShard; SHARDS]> = std::sync::OnceLock::new();

#[inline]
fn shard_index(key: Key) -> usize {
    (((key.1 >> 4) ^ (key.0 as u64 >> 4)) as usize) & (SHARDS - 1)
}

#[inline]
fn get_shard(key: Key) -> &'static WaiterShard {
    let shards = WAITERS.get_or_init(|| {
        std::array::from_fn(|_| WaiterShard {
            waiters: AtomicUsize::new(0),
            map: Mutex::new(HashMap::new()),
        })
    });
    &shards[shard_index(key)]
}

fn with_bucket<R>(key: Key, f: impl FnOnce(&mut WaiterShardMap) -> R) -> R {
    let mut guard = get_shard(key)
        .map
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    f(&mut guard)
}

fn lock_size(opcode: u32) -> Option<usize> {
    match opcode {
        UL_COMPARE_AND_WAIT | UL_UNFAIR_LOCK | UL_COMPARE_AND_WAIT_SHARED => Some(4),
        UL_COMPARE_AND_WAIT64 | UL_UNFAIR_LOCK64_SHARED | UL_COMPARE_AND_WAIT64_SHARED => Some(8),
        _ => None,
    }
}

fn read_lock_value(
    copy_in: Option<CopyIn>,
    context: *const c_void,
    address: u64,
    size: usize,
) -> Result<u64, u32> {
    let Some(read) = copy_in else {
        return Err(EFAULT);
    };
    let mut bytes = [0u8; 8];
    let error = unsafe { read(context, address, bytes.as_mut_ptr(), size) };
    if error != 0 {
        return Err(EFAULT);
    }
    Ok(match size {
        4 => u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64,
        _ => u64::from_le_bytes(bytes),
    })
}

/// Returns the guest-visible result: Ok(remaining waiters) or Err(errno).
pub(super) struct WaitControl<'a> {
    pub stopping: &'a std::sync::atomic::AtomicBool,
    pub leave: Option<unsafe extern "C" fn()>,
    pub enter: Option<unsafe extern "C" fn()>,
}

struct WaitGuard<'a>(Option<WaitControl<'a>>);
impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        if let Some(control) = &self.0 {
            if let Some(enter) = control.enter {
                unsafe { enter() };
            }
        }
    }
}

#[cfg(test)]
pub(super) fn wait(
    copy_in: Option<CopyIn>,
    context: *const c_void,
    owner: usize,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    wait_controlled(copy_in, context, owner, frame, None, None)
}

// XNU converts the old 32-bit microsecond timeout to nanoseconds before
// entering wait2. wait2 carries a full-width nanosecond timeout; DEADLINE
// uses the guest's 24 MHz mach_absolute_time timebase (125/3 ns/tick).
fn timeout_duration(
    frame: &TrapFrame,
    clock: Option<Clock>,
    context: *const c_void,
) -> Result<Option<Duration>, u32> {
    let timeout = if frame.number == 544 {
        frame.arguments[3]
    } else {
        u64::from(frame.arguments[3] as u32) * 1000
    };
    if timeout == 0 {
        return Ok(None);
    }
    let remaining = if frame.arguments[0] as u32 & ULF_DEADLINE != 0 {
        let mut now = 0;
        let Some(clock) = clock else {
            return Err(5);
        };
        if unsafe { clock(context, 0, &mut now) } != 0 {
            return Err(5);
        }
        super::mach_ticks_to_ns(timeout).saturating_sub(now)
    } else {
        timeout
    };
    Ok(Some(Duration::from_nanos(remaining)))
}

pub(super) fn wait_controlled(
    copy_in: Option<CopyIn>,
    context: *const c_void,
    owner: usize,
    frame: &TrapFrame,
    control: Option<WaitControl<'_>>,
    clock: Option<Clock>,
) -> Result<u64, u32> {
    let operation = frame.arguments[0] as u32;
    let address = frame.arguments[1];
    let expected = frame.arguments[2];
    let opcode = operation & UL_OPCODE_MASK;
    let flags = operation & !UL_OPCODE_MASK;
    if flags & !ULF_WAIT_MASK != 0 {
        return Err(EINVAL);
    }
    let Some(size) = lock_size(opcode) else {
        return Err(EINVAL);
    };
    if address == 0 || !address.is_multiple_of(size as u64) {
        return Err(EFAULT);
    }
    let key = (owner, address);
    // Lock-free fast pre-check: if the lock word already changed before we
    // allocate a Slot or acquire the waiter shard mutex, bail out immediately
    // with zero heap allocation and zero mutex contention.
    match read_lock_value(copy_in, context, address, size) {
        Err(error) => return Err(error),
        Ok(value) if value != expected => return Ok(0),
        _ => {}
    }
    let slot = std::sync::Arc::new(Slot {
        woken: Mutex::new(false),
        cond: Condvar::new(),
    });
    let shard = get_shard(key);
    // Register before re-comparing so a concurrent wake cannot be lost between
    // the value check and the block. Increment the shard waiter counter with
    // SeqCst before the second lock-word read (Dekker pair with wake()).
    shard.waiters.fetch_add(1, Ordering::SeqCst);
    with_bucket(key, |table| {
        let list = table.entry(key).or_default();
        list.retain(|weak| weak.strong_count() > 0);
        list.push(std::sync::Arc::downgrade(&slot));
    });
    // Remove this slot and report the remaining waiter count. Never touches
    // the slot's own lock, so it cannot deadlock against a waker.
    let finish = |result: Result<u64, u32>| -> Result<u64, u32> {
        let remaining = with_bucket(key, |table| {
            if let Some(list) = table.get_mut(&key) {
                list.retain(|weak| {
                    weak.upgrade()
                        .map(|live| !std::sync::Arc::ptr_eq(&live, &slot))
                        .unwrap_or(false)
                });
                let remaining = list.len();
                if list.is_empty() {
                    table.remove(&key);
                }
                remaining
            } else {
                0
            }
        });
        shard.waiters.fetch_sub(1, Ordering::Release);
        result.map(|_| remaining as u64)
    };
    match read_lock_value(copy_in, context, address, size) {
        Err(error) => return finish(Err(error)),
        Ok(value) if value != expected => return finish(Ok(0)),
        _ => {}
    }
    let mut woken = slot.woken.lock().unwrap_or_else(|error| error.into_inner());
    let deadline = match timeout_duration(frame, clock, context) {
        Ok(Some(duration)) => match Instant::now().checked_add(duration) {
            Some(deadline) => Some(deadline),
            None => {
                drop(woken);
                return finish(Err(EINVAL));
            }
        },
        Ok(None) => None,
        Err(error) => {
            drop(woken);
            return finish(Err(error));
        }
    };
    if let Some(control) = &control {
        if let Some(leave) = control.leave {
            unsafe { leave() };
        }
    }
    let control = WaitGuard(control);
    let wait_started = Instant::now();
    let mut logged_wait = false;
    loop {
        if !logged_wait
            && wait_started.elapsed() >= Duration::from_secs(3)
            && std::env::var_os("HM_TRACE_ULOCK").is_some()
        {
            logged_wait = true;
            let now_val = read_lock_value(copy_in, context, address, size).ok();
            eprintln!(
                "[ulock] wait >=3s owner={owner} op={operation:#x} opcode={opcode} addr={address:#x} expected={expected:#x} now={now_val:?}"
            );
        }
        if control
            .0
            .as_ref()
            .is_some_and(|c| c.stopping.load(std::sync::atomic::Ordering::Acquire))
        {
            drop(woken);
            return finish(Err(4)); // EINTR: shutdown, not a synthetic wake.
        }
        if *woken {
            drop(woken);
            return finish(Ok(0));
        }
        match deadline {
            None => {
                if control.0.is_some() {
                    woken = slot
                        .cond
                        .wait_timeout(woken, Duration::from_millis(250))
                        .unwrap_or_else(|error| error.into_inner())
                        .0;
                    if !*woken
                        && (opcode == UL_UNFAIR_LOCK || opcode == UL_UNFAIR_LOCK64_SHARED)
                        && matches!(read_lock_value(copy_in, context, address, size), Ok(0))
                    {
                        static LOGS: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
                            eprintln!(
                                "SimUlockLostWake: owner={owner} op=0x{operation:x} addr=0x{address:x} expected=0x{expected:x} now=0"
                            );
                        }
                        drop(woken);
                        return finish(Ok(0));
                    }
                } else {
                    woken = slot
                        .cond
                        .wait(woken)
                        .unwrap_or_else(|error| error.into_inner());
                }
            }
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    drop(woken);
                    return finish(Err(ETIMEDOUT));
                }
                let (guard, _) = slot
                    .cond
                    .wait_timeout(
                        woken,
                        if control.0.is_some() {
                            (deadline - now).min(Duration::from_millis(250))
                        } else {
                            deadline - now
                        },
                    )
                    .unwrap_or_else(|error| error.into_inner());
                woken = guard;
            }
        }
    }
}

pub(super) fn wake(owner: usize, frame: &TrapFrame) -> Result<u64, u32> {
    let operation = frame.arguments[0] as u32;
    let address = frame.arguments[1];
    let opcode = operation & UL_OPCODE_MASK;
    let flags = operation & !UL_OPCODE_MASK;
    if lock_size(opcode).is_none() {
        return Err(EINVAL);
    }
    if flags & !ULF_WAKE_MASK != 0 {
        return Err(EINVAL);
    }
    if flags & ULF_WAKE_THREAD != 0 && (flags & ULF_WAKE_ALL != 0 || opcode == UL_UNFAIR_LOCK) {
        return Err(EINVAL);
    }
    if flags & ULF_WAKE_ALLOW_NON_OWNER != 0 && opcode != UL_UNFAIR_LOCK {
        return Err(EINVAL);
    }
    if address == 0 {
        return Err(EINVAL);
    }
    // Waking a specific guest thread needs Mach thread ports, which this
    // kernel does not model for guest threads.
    if flags & ULF_WAKE_THREAD != 0 {
        return Err(ESRCH);
    }
    let key = (owner, address);
    // Lock-free empty-wake fast path (Dekker-ordered against wait()'s
    // SeqCst fetch_add before the second lock-word load): 65%-74% of
    // ulock_wake calls have no waiter and return ENOENT without touching
    // the shard mutex.
    std::sync::atomic::fence(Ordering::SeqCst);
    if get_shard(key).waiters.load(Ordering::Acquire) == 0 {
        return Err(ENOENT);
    }
    // Phase 1: detach the target slots under the table lock only.
    let detached = with_bucket(key, |table| -> Result<Vec<std::sync::Arc<Slot>>, u32> {
        let Some(list) = table.get_mut(&key) else {
            return Err(ENOENT);
        };
        list.retain(|weak| weak.strong_count() > 0);
        if list.is_empty() {
            table.remove(&key);
            return Err(ENOENT);
        }
        if flags & ULF_WAKE_ALL != 0 {
            let all: Vec<_> = list.iter().filter_map(Weak::upgrade).collect();
            table.remove(&key);
            Ok(all)
        } else {
            match list.first().and_then(Weak::upgrade) {
                Some(slot) => {
                    list.remove(0);
                    if list.is_empty() {
                        table.remove(&key);
                    }
                    Ok(vec![slot])
                }
                None => {
                    table.remove(&key);
                    Err(ENOENT)
                }
            }
        }
    })?;
    // Phase 2: wake outside the table lock; waiters finish by touching the
    // table, so locking in the other order here would deadlock.
    for slot in &detached {
        *slot.woken.lock().unwrap_or_else(|error| error.into_inner()) = true;
        slot.cond.notify_all();
    }
    Ok(0)
}

/// Maps a lock result onto the BSD carry/errno convention used by dispatch.
pub(super) fn apply(frame: &mut TrapFrame, result: Result<u64, u32>, carry: u64) {
    let no_errno = frame.arguments[0] as u32 & ULF_NO_ERRNO != 0;
    match result {
        Ok(value) => {
            frame.result = [value, 0];
            frame.nzcv &= !carry;
        }
        Err(error) if no_errno => {
            frame.result = [(-(error as i64)) as u64, 0];
            frame.nzcv &= !carry;
        }
        Err(error) => {
            frame.result = [error as u64, 0];
            frame.nzcv |= carry;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    unsafe extern "C" fn memcpy_in(
        _context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        unsafe { std::ptr::copy_nonoverlapping(address as *const u8, out, size) };
        0
    }

    unsafe extern "C" fn failing_in(
        _context: *const c_void,
        _address: u64,
        _out: *mut u8,
        _size: usize,
    ) -> u32 {
        1
    }

    fn frame(number: i64, operation: u32, address: u64, value: u64, extra: u64) -> TrapFrame {
        TrapFrame {
            number,
            arguments: [operation as u64, address, value, extra, 0, 0, 0, 0],
            ..Default::default()
        }
    }

    #[test]
    fn mismatched_value_returns_success_without_blocking() {
        static LOCK: AtomicU32 = AtomicU32::new(0xaaaa);
        let owner = &LOCK as *const _ as usize;
        let frame = frame(
            515,
            UL_COMPARE_AND_WAIT,
            &LOCK as *const _ as u64,
            0xbbbb,
            0,
        );
        assert_eq!(
            wait(Some(memcpy_in), std::ptr::null(), owner, &frame),
            Ok(0)
        );
    }

    #[test]
    fn faulting_address_reports_efault_and_bad_operations_are_rejected() {
        static LOCK: AtomicU32 = AtomicU32::new(1);
        let owner = &LOCK as *const _ as usize;
        let address = &LOCK as *const _ as u64;
        let bad_read = frame(515, UL_COMPARE_AND_WAIT, address, 1, 0);
        assert_eq!(
            wait(Some(failing_in), std::ptr::null(), owner, &bad_read),
            Err(EFAULT)
        );
        let bad_opcode = frame(515, 42, address, 1, 0);
        assert_eq!(
            wait(Some(memcpy_in), std::ptr::null(), owner, &bad_opcode),
            Err(EINVAL)
        );
        // Bits 8-15 hold wake-only flags and are invalid in a wait.
        let bad_flags = frame(515, UL_COMPARE_AND_WAIT | 0x0000_0100, address, 1, 0);
        assert_eq!(
            wait(Some(memcpy_in), std::ptr::null(), owner, &bad_flags),
            Err(EINVAL)
        );
        let misaligned = frame(515, UL_COMPARE_AND_WAIT, address + 1, 1, 0);
        assert_eq!(
            wait(Some(memcpy_in), std::ptr::null(), owner, &misaligned),
            Err(EFAULT)
        );
    }

    #[test]
    fn timed_wait_expires_with_etimedout() {
        static LOCK: AtomicU32 = AtomicU32::new(7);
        let owner = &LOCK as *const _ as usize;
        let frame = frame(515, UL_COMPARE_AND_WAIT, &LOCK as *const _ as u64, 7, 5_000);
        let started = Instant::now();
        assert_eq!(
            wait(Some(memcpy_in), std::ptr::null(), owner, &frame),
            Err(ETIMEDOUT)
        );
        assert!(started.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn blocked_waiter_wakes_after_value_change_and_wake() {
        static LOCK: AtomicU32 = AtomicU32::new(0);
        let owner = &LOCK as *const _ as usize;
        let address = &LOCK as *const _ as u64;
        let waiter = std::thread::spawn(move || {
            let frame = frame(515, UL_COMPARE_AND_WAIT, address, 0, 0);
            wait(Some(memcpy_in), std::ptr::null(), owner, &frame)
        });
        std::thread::sleep(Duration::from_millis(50));
        LOCK.store(1, Ordering::SeqCst);
        let wake_frame = frame(516, UL_COMPARE_AND_WAIT, address, 0, 0);
        assert_eq!(wake(owner, &wake_frame), Ok(0));
        assert_eq!(waiter.join().unwrap(), Ok(0));
        // The lock was consumed by the wake; waking again finds no waiters.
        assert_eq!(wake(owner, &wake_frame), Err(ENOENT));
    }

    #[test]
    fn wake_all_releases_every_waiter() {
        static LOCK: AtomicU32 = AtomicU32::new(3);
        let owner = &LOCK as *const _ as usize;
        let address = &LOCK as *const _ as u64;
        let waiters: Vec<_> = (0..2)
            .map(|_| {
                std::thread::spawn(move || {
                    let frame = frame(515, UL_COMPARE_AND_WAIT, address, 3, 0);
                    wait(Some(memcpy_in), std::ptr::null(), owner, &frame)
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        LOCK.store(0, Ordering::SeqCst);
        let wake_all = frame(516, UL_COMPARE_AND_WAIT | ULF_WAKE_ALL, address, 0, 0);
        assert!(wake(owner, &wake_all).is_ok());
        for waiter in waiters {
            assert!(waiter.join().unwrap().is_ok());
        }
    }

    #[test]
    fn wake_validates_flag_combinations_and_empty_table() {
        static LOCK: AtomicU32 = AtomicU32::new(0);
        let owner = &LOCK as *const _ as usize;
        let address = &LOCK as *const _ as u64;
        assert_eq!(
            wake(owner, &frame(516, UL_COMPARE_AND_WAIT, 0, 0, 0)),
            Err(EINVAL)
        );
        assert_eq!(
            wake(owner, &frame(516, UL_COMPARE_AND_WAIT, address, 0, 0)),
            Err(ENOENT)
        );
        assert_eq!(
            wake(
                owner,
                &frame(
                    516,
                    UL_COMPARE_AND_WAIT | ULF_WAKE_ALLOW_NON_OWNER,
                    address,
                    0,
                    0
                )
            ),
            Err(EINVAL)
        );
        assert_eq!(
            wake(
                owner,
                &frame(
                    516,
                    UL_COMPARE_AND_WAIT | ULF_WAKE_ALL | ULF_WAKE_THREAD,
                    address,
                    0,
                    0
                )
            ),
            Err(EINVAL)
        );
        assert_eq!(wake(owner, &frame(516, 77, address, 0, 0)), Err(EINVAL));
    }

    #[test]
    fn no_errno_reports_negative_values_without_carry() {
        let mut no_errno_frame = frame(515, UL_COMPARE_AND_WAIT | ULF_NO_ERRNO, 0, 0, 0);
        no_errno_frame.nzcv = 0;
        ulock_result_apply(&mut no_errno_frame, Err(EINVAL));
        assert_eq!(no_errno_frame.result[0], (-(EINVAL as i64)) as u64);
        assert_eq!(no_errno_frame.nzcv & TEST_CARRY, 0);
        let mut errno_frame = frame(515, UL_COMPARE_AND_WAIT, 0, 0, 0);
        errno_frame.nzcv = 0;
        ulock_result_apply(&mut errno_frame, Err(EINVAL));
        assert_eq!(errno_frame.result[0], EINVAL as u64);
        assert_eq!(errno_frame.nzcv & TEST_CARRY, TEST_CARRY);
    }

    #[test]
    fn wait2_timeout_keeps_nanoseconds_and_full_width_deadlines() {
        unsafe extern "C" fn clock(_: *const c_void, _: u32, out: *mut u64) -> u32 {
            *out = 100;
            0
        }
        let address = 0x1000;
        let legacy = frame(515, UL_COMPARE_AND_WAIT, address, 0, 1);
        assert_eq!(
            timeout_duration(&legacy, None, std::ptr::null()),
            Ok(Some(Duration::from_nanos(1000)))
        );
        let modern = frame(544, UL_COMPARE_AND_WAIT, address, 0, 0x1_0000_0001);
        assert_eq!(
            timeout_duration(&modern, None, std::ptr::null()),
            Ok(Some(Duration::from_nanos(0x1_0000_0001)))
        );
        // clock returns 100 ns; 3 ticks = 125 ns (+25 ns), 2 ticks = 83 ns (0 remaining).
        for (timeout, expected) in [(3, 25), (2, 0)] {
            let absolute = frame(544, UL_COMPARE_AND_WAIT | ULF_DEADLINE, address, 0, timeout);
            assert_eq!(
                timeout_duration(&absolute, Some(clock), std::ptr::null()),
                Ok(Some(Duration::from_nanos(expected)))
            );
            assert_eq!(timeout_duration(&absolute, None, std::ptr::null()), Err(5));
        }
        let forever = frame(544, UL_COMPARE_AND_WAIT | ULF_DEADLINE, address, 0, 0);
        assert_eq!(timeout_duration(&forever, None, std::ptr::null()), Ok(None));
    }

    #[test]
    fn wait2_blocks_until_real_wake_and_times_out_without_wake() {
        static LOCK: AtomicU32 = AtomicU32::new(7);
        let owner = &LOCK as *const _ as usize;
        let address = &LOCK as *const _ as u64;
        let worker = std::thread::spawn(move || {
            wait(
                Some(memcpy_in),
                std::ptr::null(),
                owner,
                &frame(544, UL_COMPARE_AND_WAIT, address, 7, 0),
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while with_bucket((owner, address), |table| !table.contains_key(&(owner, address))) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(
            wake(owner, &frame(516, UL_COMPARE_AND_WAIT, address, 0, 0)),
            Ok(0)
        );
        assert_eq!(worker.join().unwrap(), Ok(0));
        assert_eq!(
            wait(
                Some(memcpy_in),
                std::ptr::null(),
                owner,
                &frame(544, UL_COMPARE_AND_WAIT, address, 7, 1_000_000)
            ),
            Err(ETIMEDOUT)
        );
        assert_eq!(
            wait(
                Some(memcpy_in),
                std::ptr::null(),
                owner,
                &frame(544, UL_COMPARE_AND_WAIT | 0x04000000, address, 7, 0)
            ),
            Err(EINVAL)
        );
    }

    #[test]
    fn shutdown_interrupts_wait_and_balances_gate_hooks() {
        use std::cell::Cell;
        thread_local! { static COUNTS: Cell<(u32, u32)> = const { Cell::new((0, 0)) }; }
        unsafe extern "C" fn leave() {
            let (a, b) = COUNTS.get();
            COUNTS.set((a + 1, b));
        }
        unsafe extern "C" fn enter() {
            let (a, b) = COUNTS.get();
            COUNTS.set((a, b + 1));
        }
        static LOCK: AtomicU32 = AtomicU32::new(7);
        let stopping = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancelled = stopping.clone();
        let owner = &LOCK as *const _ as usize;
        let worker = std::thread::spawn(move || {
            let result = wait_controlled(
                Some(memcpy_in),
                std::ptr::null(),
                owner,
                &frame(515, UL_COMPARE_AND_WAIT, &LOCK as *const _ as u64, 7, 0),
                Some(WaitControl {
                    stopping: &cancelled,
                    leave: Some(leave),
                    enter: Some(enter),
                }),
                None,
            );
            assert_eq!(COUNTS.get(), (1, 1));
            result
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while with_bucket((owner, &LOCK as *const _ as u64), |table| {
            !table.contains_key(&(owner, &LOCK as *const _ as u64))
        }) {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        stopping.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(worker.join().unwrap(), Err(4));
    }

    const TEST_CARRY: u64 = 1 << 29;

    fn ulock_result_apply(frame: &mut TrapFrame, result: Result<u64, u32>) {
        apply(frame, result, TEST_CARRY);
    }

    #[test]
    fn empty_wake_fast_path_skips_shard_mutex_and_returns_enoent() {
        static LOCK: AtomicU32 = AtomicU32::new(0);
        let owner = (&LOCK as *const _ as usize) ^ 0x55AA_1234;
        let addr = &LOCK as *const _ as u64;
        let key = (owner, addr);
        assert_eq!(get_shard(key).waiters.load(Ordering::Acquire), 0);
        let wake_frame = frame(516, UL_UNFAIR_LOCK, addr, 0, 0);
        assert_eq!(wake(owner, &wake_frame), Err(ENOENT));
    }
}
