use super::*;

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
            crate::darwin::semwait::notify_signal(process);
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
    pub(super) fn has_ready_pty_read(&self, process: &Process) -> bool {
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
                if r.workloop != 0 || !r.enabled {
                    return false;
                }
                let filter = reg_filter(&r.raw_event);
                if filter == EVFILT_SOCK {
                    let req_fflags =
                        u32::from_le_bytes(r.raw_event[24..28].try_into().unwrap());
                    poll_sock_fd(process, r.ident as u32, req_fflags, r.fired_fflags).is_some()
                } else {
                    poll_fd_rw(process, r.ident as u32, filter).is_some()
                }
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
                crate::darwin::vpm_proc::poll_proc_watch(r.ident, r.fflags, &mut ex, &mut fk, &mut dx)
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

    pub(super) fn pop_ready_pty_read(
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
            if !crate::darwin::xpc::complete_machport_event_with_data(
                process,
                &mut bytes,
                data_bottom,
                data_size,
                data_left.as_deref_mut(),
            ) {
                continue;
            }
            let has_more = ident != 0 && process.vpm_inbox.has_pending_for(&process.ports, ident);
            crate::darwin::flight::record_machport_ev(
                process.pid,
                threads::id(process),
                Self::ANON_MACHPORT_WORKLOOP,
                u64::from(ident),
                reg_flags,
                0,
            );
            if crate::darwin::trace_ctl::enabled(crate::darwin::trace_ctl::TRACE_MACH, process.pid, None)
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
                let filter = reg_filter(&reg.raw_event);
                let (avail, is_eof, sock_fflags) = if filter == EVFILT_SOCK {
                    let req_fflags =
                        u32::from_le_bytes(reg.raw_event[24..28].try_into().unwrap());
                    let Some((matched, eof)) =
                        poll_sock_fd(process, reg.ident as u32, req_fflags, reg.fired_fflags)
                    else {
                        continue;
                    };
                    reg.fired_fflags |= matched;
                    (0u64, eof, Some(matched))
                } else {
                    let Some((avail, is_eof)) = poll_fd_rw(process, reg.ident as u32, filter) else {
                        continue;
                    };
                    (avail, is_eof, None)
                };
                if let Some(matched) = sock_fflags {
                    static SMGR_LOG: AtomicU32 = AtomicU32::new(0);
                    if SMGR_LOG.fetch_add(1, Ordering::Relaxed) < 15 {
                        let msg = format!(
                            "[kevent] pid={} EVFILT_SOCK fire wl=mgr fd={} fflags={:#x} eof={}\n",
                            process.pid, reg.ident, matched, is_eof
                        );
                        console_log(process, &msg);
                    }
                } else if filter == EVFILT_WRITE {
                    static WMGR_LOG: AtomicU32 = AtomicU32::new(0);
                    if WMGR_LOG.fetch_add(1, Ordering::Relaxed) < 10 {
                        let msg = format!(
                            "[kevent] pid={} EVFILT_WRITE fire wl=mgr fd={} avail={} eof={}\n",
                            process.pid, reg.ident, avail, is_eof
                        );
                        console_log(process, &msg);
                    }
                }
                let mut bytes = reg.raw_event;
                bytes[8..10].copy_from_slice(&filter.to_le_bytes());
                if let Some(matched) = sock_fflags {
                    bytes[24..28].copy_from_slice(&matched.to_le_bytes());
                }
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
                let Some((fired, data)) = crate::darwin::vpm_proc::poll_proc_watch(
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
