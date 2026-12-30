use super::*;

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
pub(in crate::darwin) fn qos(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    dispatch_changes(process, frame, false)
}

/// Handle dynamic workloop control through `kevent_id`.
pub(in crate::darwin) fn id(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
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
                crate::darwin::flight::record_machport_ev(
                    process.pid,
                    threads::id(process),
                    wl_id,
                    note.ident,
                    note.fflags,
                    res.err().map(|e| e as i32).unwrap_or(0),
                );
                if crate::darwin::trace_ctl::enabled(crate::darwin::trace_ctl::TRACE_MACH, process.pid, None)
                    || (process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some())
                {
                    eprintln!(
                        "[kevent] pid={} apply_machport wl={wl_id:#x} port={:#x} flags={:#x} res={res:?}",
                        process.pid, note.ident, note.flags
                    );
                }
                if let Err(err) = res {
                    crate::darwin::xpc::console_line(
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
            if crate::darwin::trace_ctl::wl_enabled(process.pid)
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
                    if crate::darwin::trace_ctl::wl_enabled(process.pid)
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
                    if crate::darwin::trace_ctl::wl_enabled(process.pid) {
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
        if matches!(note.filter, EVFILT_READ | EVFILT_WRITE | EVFILT_SOCK) && process.pid > 50 {
            static RWREG_LOG: AtomicU32 = AtomicU32::new(0);
            if RWREG_LOG.fetch_add(1, Ordering::Relaxed) < 30 {
                let msg = format!(
                    "[kevent] pid={} filt={} wl={:#x} fd={} flags={:#x} fflags={:#x} res={:?}\n",
                    process.pid,
                    note.filter,
                    if workloop { frame.arguments[0] } else { 0 },
                    note.ident,
                    note.flags,
                    note.fflags,
                    result
                );
                console_log(process, &msg);
            }
        }
        if note.filter == EVFILT_WORKLOOP {
            let wl_cmd = note.fflags & NOTE_WL_COMMANDS_MASK;
            if matches!(wl_cmd, NOTE_WL_SYNC_WAIT | NOTE_WL_SYNC_WAKE) {
                crate::darwin::flight::record_wl_sync(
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
