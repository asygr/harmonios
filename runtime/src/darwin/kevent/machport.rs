use super::*;

impl State {
    pub(super) const ANON_MACHPORT_WORKLOOP: u64 = u64::MAX - 2;

    pub(super) fn apply_machport(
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
            && (crate::darwin::xpc::local_message_waiting(process, port)
                || process.vpm_inbox.has_pending_for(&process.ports, port));
        if enabled && has_waiting {
            if crate::darwin::trace_ctl::enabled(crate::darwin::trace_ctl::TRACE_MACH, process.pid, None)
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
            && (crate::darwin::trace_ctl::enabled(crate::darwin::trace_ctl::TRACE_MACH, process.pid, None)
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
            crate::darwin::xpc::console_line(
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

    pub(super) fn machport_leased(&self, workloop: u64) -> bool {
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

    pub(super) fn next_machport_workloop(&self, process: &Process) -> u64 {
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
                if reg.workloop != 0 && reg.enabled && !self.machport_leased(reg.workloop) {
                    let filter = reg_filter(&reg.raw_event);
                    let ready = if filter == EVFILT_SOCK {
                        let req_fflags =
                            u32::from_le_bytes(reg.raw_event[24..28].try_into().unwrap());
                        poll_sock_fd(process, reg.ident as u32, req_fflags, reg.fired_fflags)
                            .is_some()
                    } else {
                        poll_fd_rw(process, reg.ident as u32, filter).is_some()
                    };
                    if ready {
                        return reg.workloop;
                    }
                }
            }
        }
        if let Ok(regs) = self.proc_watches.try_lock() {
            for reg in regs.iter() {
                if reg.workloop != 0 && reg.enabled && !self.machport_leased(reg.workloop) {
                    let mut ex = reg.seen_execs;
                    let mut fk = reg.seen_forks;
                    let mut dx = reg.delivered_exit;
                    if crate::darwin::vpm_proc::poll_proc_watch(reg.ident, reg.fflags, &mut ex, &mut fk, &mut dx)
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

    pub(super) fn pop_machport(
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
                workloop,
                u64::from(ident),
                reg_flags,
                0,
            );
            if crate::darwin::trace_ctl::enabled(crate::darwin::trace_ctl::TRACE_MACH, process.pid, None)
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
                    static SWL_LOG: AtomicU32 = AtomicU32::new(0);
                    if SWL_LOG.fetch_add(1, Ordering::Relaxed) < 15 {
                        let msg = format!(
                            "[kevent] pid={} EVFILT_SOCK fire wl={workloop:#x} fd={} fflags={:#x} eof={}\n",
                            process.pid, reg.ident, matched, is_eof
                        );
                        console_log(process, &msg);
                    }
                } else if filter == EVFILT_WRITE {
                    static WWL_LOG: AtomicU32 = AtomicU32::new(0);
                    if WWL_LOG.fetch_add(1, Ordering::Relaxed) < 10 {
                        let msg = format!(
                            "[kevent] pid={} EVFILT_WRITE fire wl={workloop:#x} fd={} avail={} eof={}\n",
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
                if reg.workloop != workloop || !reg.enabled {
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
}
