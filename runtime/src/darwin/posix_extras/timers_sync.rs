use super::{
    copy_in_bytes, copy_out_bytes, current_thread_key, read_clock_ns, read_le_i32, read_le_i64,
    read_le_u32, EventlinkEntry, ItimerSlot, State,
};
use crate::darwin::abi::{ClockKind, Errno, KernReturn};
use crate::darwin::{vpm_proc, Process, TrapFrame};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

// ============================================================================
// 4. Interval timers: setitimer (83) & getitimer (86)
// ============================================================================

fn encode_itimerval(interval_us: u64, remaining_us: u64) -> [u8; 32] {
    let mut buf = [0u8; 32];
    let int_sec = (interval_us / 1_000_000) as i64;
    let int_usec = (interval_us % 1_000_000) as i32;
    let val_sec = (remaining_us / 1_000_000) as i64;
    let val_usec = (remaining_us % 1_000_000) as i32;
    buf[0..8].copy_from_slice(&int_sec.to_le_bytes());
    buf[8..12].copy_from_slice(&int_usec.to_le_bytes());
    buf[16..24].copy_from_slice(&val_sec.to_le_bytes());
    buf[24..28].copy_from_slice(&val_usec.to_le_bytes());
    buf
}

fn decode_itimerval(buf: &[u8; 32]) -> Result<(u64, u64), u32> {
    let int_sec = read_le_i64(buf, 0);
    let int_usec = read_le_i32(buf, 8);
    let val_sec = read_le_i64(buf, 16);
    let val_usec = read_le_i32(buf, 24);
    if int_sec < 0
        || !(0..1_000_000).contains(&int_usec)
        || val_sec < 0
        || !(0..1_000_000).contains(&val_usec)
    {
        return Err(Errno::Einval.code());
    }
    let interval_us = (int_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(int_usec as u64);
    let value_us = (val_sec as u64)
        .saturating_mul(1_000_000)
        .saturating_add(val_usec as u64);
    Ok((interval_us, value_us))
}

fn compute_remaining_us(slot: &mut ItimerSlot, now_ns: u64) -> (u64, u64) {
    if slot.deadline_ns == 0 {
        return (slot.interval_us, 0);
    }
    if now_ns < slot.deadline_ns {
        let rem_ns = slot.deadline_ns - now_ns;
        return (slot.interval_us, rem_ns.div_ceil(1_000));
    }
    if slot.interval_us > 0 {
        let interval_ns = slot.interval_us.saturating_mul(1_000).max(1);
        let elapsed = now_ns - slot.deadline_ns;
        let rem_ns = interval_ns - (elapsed % interval_ns);
        slot.deadline_ns = now_ns.saturating_add(rem_ns);
        (slot.interval_us, rem_ns.div_ceil(1_000))
    } else {
        slot.deadline_ns = 0;
        (0, 0)
    }
}

pub(crate) fn setitimer(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let which = frame.arguments[0];
    if which > 2 {
        return Err(Errno::Einval.code());
    }
    let itv_ptr = frame.arguments[1];
    let oitv_ptr = frame.arguments[2];

    let new_timer = if itv_ptr != 0 {
        let mut raw = [0u8; 32];
        copy_in_bytes(process, itv_ptr, &mut raw)?;
        Some(decode_itimerval(&raw)?)
    } else {
        None
    };

    let now_ns = read_clock_ns(process, ClockKind::Monotonic);
    let old_bytes = {
        let mut slots = state.itimers.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut slots[which as usize];
        let (old_int_us, old_rem_us) = compute_remaining_us(slot, now_ns);
        let old = encode_itimerval(old_int_us, old_rem_us);
        if let Some((interval_us, value_us)) = new_timer {
            if value_us == 0 {
                slot.interval_us = 0;
                slot.deadline_ns = 0;
            } else {
                slot.interval_us = interval_us;
                slot.deadline_ns = now_ns.saturating_add(value_us.saturating_mul(1_000));
            }
        }
        old
    };

    if oitv_ptr != 0 {
        copy_out_bytes(process, oitv_ptr, &old_bytes)?;
    }
    Ok(0)
}

pub(crate) fn getitimer(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let which = frame.arguments[0];
    let itv_ptr = frame.arguments[1];
    if which > 2 {
        return Err(Errno::Einval.code());
    }
    let now_ns = read_clock_ns(process, ClockKind::Monotonic);
    let bytes = {
        let mut slots = state.itimers.lock().unwrap_or_else(|e| e.into_inner());
        let (int_us, rem_us) = compute_remaining_us(&mut slots[which as usize], now_ns);
        encode_itimerval(int_us, rem_us)
    };
    copy_out_bytes(process, itv_ptr, &bytes)?;
    Ok(0)
}

// ============================================================================
// 5. Pthread cancellation: __pthread_markcancel (332) & __pthread_canceled (333)
// ============================================================================

pub(crate) fn pthread_markcancel(
    _process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let thread_port = frame.arguments[0];
    if thread_port == 0 {
        return Err(Errno::Esrch.code());
    }
    let mut guard = state.cancels.lock().unwrap_or_else(|e| e.into_inner());
    guard.entry(thread_port).or_default().pending = true;
    Ok(0)
}

pub(crate) fn pthread_canceled(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let action = frame.arguments[0] as i32;
    let key = current_thread_key(process);
    let mut guard = state.cancels.lock().unwrap_or_else(|e| e.into_inner());
    let entry = guard.entry(key).or_default();
    match action {
        0 => {
            if entry.enabled && entry.pending {
                entry.pending = false;
                Err(Errno::Ecanceled.code())
            } else {
                Ok(0)
            }
        }
        1 => {
            entry.enabled = true;
            Ok(0)
        }
        2 => {
            entry.enabled = false;
            Ok(0)
        }
        3 => {
            entry.async_mode = false;
            Ok(0)
        }
        4 => {
            entry.async_mode = true;
            Ok(0)
        }
        _ => Err(Errno::Einval.code()),
    }
}

// ============================================================================
// 6. Mach Eventlink (496, 497, 498)
// ============================================================================

pub(super) const EVENTLINK_SIGNAL_COUNT_MASK: u64 = 0x00ff_ffff_ffff_ffff;
pub(super) const EVENTLINK_SIGNAL_ERROR_SHIFT: u32 = 56;
pub(super) const MELSW_OPTION_NO_WAIT: u32 = 0x1;

fn encode_eventlink_retval(count: u64, kr: KernReturn) -> u64 {
    (count & EVENTLINK_SIGNAL_COUNT_MASK)
        | ((u64::from(kr.code()) & 0xff) << EVENTLINK_SIGNAL_ERROR_SHIFT)
}

fn eventlink_for_port(state: &State, port: u32) -> Arc<(Mutex<EventlinkEntry>, Condvar)> {
    let mut map = state.eventlinks.lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(port)
            .or_insert_with(|| Arc::new((Mutex::new(EventlinkEntry::default()), Condvar::new()))),
    )
}

fn eventlink_do_wait(
    process: &Process,
    pair: &Arc<(Mutex<EventlinkEntry>, Condvar)>,
    wait_count: u64,
    deadline: u64,
    option: u32,
) -> u64 {
    let (lock, cv) = &**pair;
    let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if guard.signal_count > wait_count {
        return encode_eventlink_retval(guard.signal_count, KernReturn::Success);
    }
    if (option & MELSW_OPTION_NO_WAIT) != 0 {
        return encode_eventlink_retval(guard.signal_count, KernReturn::OperationTimedOut);
    }
    drop(guard);

    let hooks = process.wait_leave.zip(process.wait_enter);
    if let Some((leave, _)) = hooks {
        unsafe { leave() };
    }

    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let ret = loop {
        if guard.signal_count > wait_count {
            break encode_eventlink_retval(guard.signal_count, KernReturn::Success);
        }
        if process.stopping.load(Ordering::Acquire) {
            break encode_eventlink_retval(guard.signal_count, KernReturn::Aborted);
        }
        let slice = if deadline != 0 {
            let now_ns = read_clock_ns(process, ClockKind::Monotonic);
            if now_ns >= deadline {
                break encode_eventlink_retval(guard.signal_count, KernReturn::OperationTimedOut);
            }
            Duration::from_nanos(deadline - now_ns).min(Duration::from_millis(50))
        } else {
            Duration::from_millis(50)
        };
        guard = cv
            .wait_timeout(guard, slice)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    };
    drop(guard);

    if let Some((_, enter)) = hooks {
        unsafe { enter() };
    }
    ret
}

pub(crate) fn mach_eventlink_signal(
    _process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let port = frame.arguments[0] as u32;
    let signal_count = frame.arguments[1];
    if port == 0 {
        return Ok(encode_eventlink_retval(0, KernReturn::InvalidName));
    }
    let pair = eventlink_for_port(state, port);
    let (lock, cv) = &*pair;
    let new_count = {
        let mut entry = lock.lock().unwrap_or_else(|e| e.into_inner());
        entry.signal_count = if signal_count > entry.signal_count {
            signal_count
        } else {
            entry.signal_count.saturating_add(1)
        };
        let c = entry.signal_count;
        cv.notify_all();
        c
    };
    Ok(encode_eventlink_retval(new_count, KernReturn::Success))
}

pub(crate) fn mach_eventlink_wait_until(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let port = frame.arguments[0] as u32;
    let wait_count = frame.arguments[1];
    let deadline = frame.arguments[2];
    let _clock_id = frame.arguments[3] as u32;
    let option = frame.arguments[4] as u32;
    if port == 0 {
        return Ok(encode_eventlink_retval(0, KernReturn::InvalidName));
    }
    let pair = eventlink_for_port(state, port);
    Ok(eventlink_do_wait(
        process, &pair, wait_count, deadline, option,
    ))
}

pub(crate) fn mach_eventlink_signal_wait_until(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let port = frame.arguments[0] as u32;
    let wait_count = frame.arguments[1];
    let signal_count = frame.arguments[2];
    let deadline = frame.arguments[3];
    let _clock_id = frame.arguments[4] as u32;
    let option = frame.arguments[5] as u32;
    if port == 0 {
        return Ok(encode_eventlink_retval(0, KernReturn::InvalidName));
    }
    let pair = eventlink_for_port(state, port);
    {
        let (lock, cv) = &*pair;
        let mut entry = lock.lock().unwrap_or_else(|e| e.into_inner());
        entry.signal_count = if signal_count > entry.signal_count {
            signal_count
        } else {
            entry.signal_count.saturating_add(1)
        };
        cv.notify_all();
    }
    Ok(eventlink_do_wait(
        process, &pair, wait_count, deadline, option,
    ))
}

// ============================================================================
// 7. Supplementary Groups & Priority
// ============================================================================

const MAX_GROUPS: usize = 64;
const MAX_GUID_GROUPS_BYTES: usize = 256;

pub(crate) fn getgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let ngroups = frame.arguments[0] as i32;
    let out_ptr = frame.arguments[1];
    if ngroups < 0 {
        return Err(Errno::Einval.code());
    }
    let list = {
        let mut guard = state.groups.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .groups
            .get_or_insert_with(|| vec![vpm_proc::cred_of(process).egid])
            .clone()
    };
    if ngroups == 0 {
        return Ok(list.len() as u64);
    }
    if (ngroups as usize) < list.len() {
        return Err(Errno::Einval.code());
    }
    if !list.is_empty() && (process.copy_out.is_some() || out_ptr == 0) {
        let mut bytes = Vec::with_capacity(list.len() * 4);
        for g in &list {
            bytes.extend_from_slice(&g.to_le_bytes());
        }
        copy_out_bytes(process, out_ptr, &bytes)?;
    }
    Ok(list.len() as u64)
}

pub(crate) fn setgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let ngroups = frame.arguments[0] as i32;
    let in_ptr = frame.arguments[1];
    if ngroups < 0 || (ngroups as usize) > MAX_GROUPS {
        return Err(Errno::Einval.code());
    }
    let count = ngroups as usize;
    let mut next = Vec::with_capacity(count);
    if count > 0 {
        let mut raw = vec![0u8; count * 4];
        copy_in_bytes(process, in_ptr, &mut raw)?;
        for chunk in raw.chunks_exact(4) {
            next.push(read_le_u32(chunk, 0));
        }
    }
    let mut guard = state.groups.lock().unwrap_or_else(|e| e.into_inner());
    guard.groups = Some(next);
    Ok(0)
}

fn set_guid_groups(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
    is_wgroups: bool,
) -> Result<u64, u32> {
    let setlen = frame.arguments[0] as i32;
    let in_ptr = frame.arguments[1];
    if setlen < 0 || (setlen as usize) > MAX_GUID_GROUPS_BYTES {
        return Err(Errno::Einval.code());
    }
    let len = setlen as usize;
    let mut data = vec![0u8; len];
    if len > 0 {
        copy_in_bytes(process, in_ptr, &mut data)?;
    }
    let mut guard = state.groups.lock().unwrap_or_else(|e| e.into_inner());
    if is_wgroups {
        guard.wgroups = data;
    } else {
        guard.sgroups = data;
    }
    Ok(0)
}

fn get_guid_groups(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
    is_wgroups: bool,
) -> Result<u64, u32> {
    let setlen_ptr = frame.arguments[0];
    let out_ptr = frame.arguments[1];
    let mut cap_buf = [0u8; 4];
    copy_in_bytes(process, setlen_ptr, &mut cap_buf)?;
    let cap = i32::from_le_bytes(cap_buf);
    if cap < 0 {
        return Err(Errno::Einval.code());
    }
    let stored = {
        let guard = state.groups.lock().unwrap_or_else(|e| e.into_inner());
        if is_wgroups {
            guard.wgroups.clone()
        } else {
            guard.sgroups.clone()
        }
    };
    copy_out_bytes(process, setlen_ptr, &(stored.len() as i32).to_le_bytes())?;
    if out_ptr != 0 {
        if (cap as usize) < stored.len() {
            return Err(Errno::Enomem.code());
        }
        if !stored.is_empty() {
            copy_out_bytes(process, out_ptr, &stored)?;
        }
    }
    Ok(0)
}

pub(crate) fn setsgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    set_guid_groups(process, state, frame, false)
}

pub(crate) fn getsgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    get_guid_groups(process, state, frame, false)
}

pub(crate) fn setwgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    set_guid_groups(process, state, frame, true)
}

pub(crate) fn getwgroups(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    get_guid_groups(process, state, frame, true)
}

fn normalize_priority_target(process: &Process, which: i32, who: u64) -> Result<(i32, u64), u32> {
    let target = match which {
        0 | 1 | 4 | 0x1000 | 0x1001 => {
            if who == 0 {
                u64::from(process.pid)
            } else {
                who
            }
        }
        2 => {
            if who == 0 {
                u64::from(vpm_proc::cred_of(process).euid)
            } else {
                who
            }
        }
        3 => {
            if who == 0 {
                current_thread_key(process)
            } else {
                who
            }
        }
        _ => return Err(Errno::Einval.code()),
    };
    Ok((which, target))
}

pub(crate) fn setpriority(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let which = frame.arguments[0] as i32;
    let who = frame.arguments[1];
    let raw_prio = frame.arguments[2] as i32;
    let key = normalize_priority_target(process, which, who)?;
    let prio = if (0..=2).contains(&which) {
        raw_prio.clamp(-20, 20)
    } else {
        raw_prio
    };
    let mut guard = state.priorities.lock().unwrap_or_else(|e| e.into_inner());
    guard.insert(key, prio);
    Ok(0)
}

pub(crate) fn getpriority(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let which = frame.arguments[0] as i32;
    let who = frame.arguments[1];
    let key = normalize_priority_target(process, which, who)?;
    let guard = state.priorities.lock().unwrap_or_else(|e| e.into_inner());
    let val = guard.get(&key).copied().unwrap_or(0);
    Ok(i64::from(val) as u64)
}

// ============================================================================
// 8. Clock / NTP / Bridge time (140, 527, 528, 531)
// ============================================================================

const MOD_OFFSET: u32 = 0x0001;
const MOD_FREQUENCY: u32 = 0x0002;
const MOD_MAXERROR: u32 = 0x0004;
const MOD_ESTERROR: u32 = 0x0008;
const MOD_STATUS: u32 = 0x0010;
const MOD_TIMECONST: u32 = 0x0020;
pub(super) const MOD_TAI: u32 = 0x0080;

pub(crate) fn adjtime(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let delta_ptr = frame.arguments[0];
    let olddelta_ptr = frame.arguments[1];

    let new_delta = if delta_ptr != 0 {
        let mut raw = [0u8; 16];
        copy_in_bytes(process, delta_ptr, &mut raw)?;
        let sec = read_le_i64(&raw, 0);
        let usec = read_le_i32(&raw, 8);
        if !(-999_999..=999_999).contains(&usec) {
            return Err(Errno::Einval.code());
        }
        Some((sec, usec))
    } else {
        None
    };

    let old_bytes = {
        let mut guard = state.ntp.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&guard.adj_sec.to_le_bytes());
        out[8..12].copy_from_slice(&guard.adj_usec.to_le_bytes());
        if let Some((sec, usec)) = new_delta {
            guard.adj_sec = sec;
            guard.adj_usec = usec;
        }
        out
    };

    if olddelta_ptr != 0 {
        copy_out_bytes(process, olddelta_ptr, &old_bytes)?;
    }
    Ok(0)
}

pub(crate) fn ntp_gettime(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let ntvp = frame.arguments[0];
    let now_ns = read_clock_ns(process, ClockKind::Realtime);
    let sec = (now_ns / 1_000_000_000) as i64;
    let nsec = (now_ns % 1_000_000_000) as i64;
    let (maxerror, esterror, tai) = {
        let guard = state.ntp.lock().unwrap_or_else(|e| e.into_inner());
        (guard.maxerror, guard.esterror, guard.tai)
    };
    let mut buf = [0u8; 48];
    buf[0..8].copy_from_slice(&sec.to_le_bytes());
    buf[8..16].copy_from_slice(&nsec.to_le_bytes());
    buf[16..24].copy_from_slice(&maxerror.to_le_bytes());
    buf[24..32].copy_from_slice(&esterror.to_le_bytes());
    buf[32..40].copy_from_slice(&tai.to_le_bytes());
    buf[40..44].copy_from_slice(&0i32.to_le_bytes()); // TIME_OK
    copy_out_bytes(process, ntvp, &buf)?;
    Ok(0)
}

pub(crate) fn ntp_adjtime(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let txp = frame.arguments[0];
    let mut buf = [0u8; 136];
    copy_in_bytes(process, txp, &mut buf)?;
    let modes = read_le_u32(&buf, 0);

    {
        let mut guard = state.ntp.lock().unwrap_or_else(|e| e.into_inner());
        if (modes & MOD_OFFSET) != 0 {
            guard.offset = read_le_i64(&buf, 8);
        }
        if (modes & MOD_FREQUENCY) != 0 {
            guard.freq = read_le_i64(&buf, 16);
        }
        if (modes & MOD_MAXERROR) != 0 {
            guard.maxerror = read_le_i64(&buf, 24);
        }
        if (modes & MOD_ESTERROR) != 0 {
            guard.esterror = read_le_i64(&buf, 32);
        }
        if (modes & MOD_STATUS) != 0 {
            guard.status = read_le_i32(&buf, 40);
        }
        if (modes & MOD_TIMECONST) != 0 {
            guard.constant = read_le_i64(&buf, 48);
        }
        if (modes & MOD_TAI) != 0 {
            guard.tai = read_le_i64(&buf, 48);
        }
        buf[8..16].copy_from_slice(&guard.offset.to_le_bytes());
        buf[16..24].copy_from_slice(&guard.freq.to_le_bytes());
        buf[24..32].copy_from_slice(&guard.maxerror.to_le_bytes());
        buf[32..40].copy_from_slice(&guard.esterror.to_le_bytes());
        buf[40..44].copy_from_slice(&guard.status.to_le_bytes());
        buf[48..56].copy_from_slice(&guard.constant.to_le_bytes());
        buf[56..64].copy_from_slice(&1i64.to_le_bytes()); // precision: 1 us
        buf[64..72].copy_from_slice(&32_768_000i64.to_le_bytes()); // tolerance: 500 ppm
    }

    copy_out_bytes(process, txp, &buf)?;
    Ok(0)
}

pub(crate) fn mach_bridge_remote_time(
    process: &Process,
    _state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    if frame.arguments[0] != 0 {
        Ok(frame.arguments[0])
    } else {
        Ok(read_clock_ns(process, ClockKind::Continuous))
    }
}

