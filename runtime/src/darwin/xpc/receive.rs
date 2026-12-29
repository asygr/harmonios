use super::*;
use super::receive_sources::{
    encode_trailer, local_receive_layout, receive_local_once, receive_scene_once,
    receive_timer_once, receive_vpm_once, requested_trailer,
};
use super::state::ReplySender;

pub(in crate::darwin) fn receive_ready(process: &Process, frame: &TrapFrame, _vector: bool) -> Option<u32> {
    let receiver = (frame.arguments[5] >> 32) as u32;
    let start = process.ports.receive_cursor(receiver) % 5;
    // A busy scene source must not cancel a due gesture timer before it can
    // run. Likewise animation timers must not starve main-queue or cross-VPM messages.
    // Rotate only after real successful delivery; failed copyout leaves both
    // the queued event and its scheduling position intact.
    for offset in 0..5 {
        let source = (start + offset) % 5;
        let result = match source {
            0 => receive_scene_once(process, frame),
            1 => receive_timer_once(process, frame),
            2 => receive_once(process, frame),
            3 => receive_local_once(process, frame),
            4.. => receive_vpm_once(process, frame),
        };
        if let Some(result) = result {
            if result == 0 {
                process.ports.set_receive_cursor(receiver, (source + 1) % 5);
            }
            return Some(result);
        }
    }
    None
}

pub(in crate::darwin) fn receive(process: &Process, frame: &TrapFrame) -> Option<u32> {
    process.copy_out?;
    let a = frame.arguments;
    let vector = a[1] & 0x1_0000_0000 != 0;
    let nvec = if vector {
        ((a[2] >> 32) as u32).max(a[6] as u32)
    } else {
        0
    };
    // The scalar receive-only ABI ignores the packed send header. Libxpc
    // keeps those words when retrying a MACH_RCV_LARGE receive.
    if a[1] & 3 != 2 || (vector && nvec != 1 && nvec != 2) || requested_trailer(a[1]).is_none() {
        return None;
    }
    if vector && !local_receive_layout(process, frame).is_some_and(|layout| layout.address != 0) {
        return None;
    }
    let port = (a[5] >> 32) as u32;
    let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) else {
        return receive_ready(process, frame, vector);
    };
    let timed_wait = a[1] & 0x100 != 0;
    let started = std::time::Instant::now();
    let rcv_deadline = if timed_wait {
        let timeout_ms = a[7] as u32;
        if timeout_ms == 0 {
            return receive_ready(process, frame, vector);
        }
        Some(started + Duration::from_millis(u64::from(timeout_ms)))
    } else {
        None
    };
    let is_port_set = process.ports.has_port_set(port);
    let _is_scene_port = port != 0 && port == process.xpc.scene_port.load(Ordering::Acquire);
    let mut logged_sim_wait = false;
    let mut waited = false;
    loop {
        let observed = *process.xpc.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = receive_ready(process, frame, vector) {
            return Some(result);
        }
        if let Some(deadline) = rcv_deadline {
            if std::time::Instant::now() >= deadline {
                return Some(0x1000_4003);
            }
        }
        if process.stopping.load(Ordering::Acquire) {
            return Some(0x10004005);
        }
        if process.touch_pending.load(Ordering::Acquire) {
            return Some(0x10004003);
        }
        if !process.ports.has_receive(port) && !process.ports.has_port_set(port) {
            if std::env::var_os("HM_TRACE_MACH").is_some() {
                eprintln!(
                    "[xpc] rcv port={port:#x} gone waited={waited} opts={:#x} a5={:#x}",
                    a[1], a[5]
                );
            }
            return Some(if waited {
                0x1000_4009 // MACH_RCV_PORT_DIED
            } else {
                0x10004002 // MACH_RCV_INVALID_NAME
            });
        }
        // Synchronous XPC/MIG waits (e.g. NSXPCConnection -> com.apple.lsd.advertisingidentifiers
        // or launchd 0x40000324 lookup for a disabled service) block on a single private reply
        // port, never a RunLoop port set or scene port. If the peer already destroyed its
        // send-once right (`holders=[]`, `self_so=0`) and no reply arrived within 500ms, return
        // MACH_RCV_PORT_DIED (0x10004006): iOS 27 libdispatch's
        // `_dispatch_mach_send_and_wait_for_reply` explicitly checks `w23 == 0x10004006` to
        // dispose the special reply port and return NULL (`XPC_ERROR_CONNECTION_INTERRUPTED`).
        if !is_port_set
            && !_is_scene_port
            && !timed_wait
            && started.elapsed() >= Duration::from_millis(500)
            && process.ports.self_send_once_refs(port) == 0
            && crate::mach_hub::MachHub::global().is_orphaned_reply_port(process.pid, port)
        {
            // Re-check inbox AFTER observing send_holders.is_empty(): a peer
            // delivering a reply consumes its send-once right in MachHub right
            // before enqueuing the reply into our inbox. Without this re-check,
            // a reply arriving >=500ms into a slow launchd SUBMIT_AND_START can
            // falsely return 0x10004006 and crash runningboardd.
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            std::thread::sleep(Duration::from_millis(5));
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            // Deliver a real XNU MACH_NOTIFY_SEND_ONCE (msgh_id=71) instead of
            // synthetic MACH_RCV_PORT_CHANGED (0x10004006): libdispatch's
            // `_dispatch_mach_send_and_wait_for_reply` skips `LIST_REMOVE(dmr)`
            // on 0x10004006 (assuming another thread already cancelled & unlinked
            // it), leaking a dangling stack `dmr` onto `dmr_reply_list`.
            let _ = enqueue_kernel_notification(process, port, 71, None);
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            return Some(0x1000_4006);
        }
        // Unconnected synchronous XPC waits (e.g. BiometricKitXPCClient ->
        // com.apple.biometrickitd, which is disabled in the simulator) allocate a
        // private special reply port (`local-only`, never bound in MachHub,
        // `self_so == 0`, `local_n == 0`) and block forever in libdispatch's
        // `_dispatch_mach_send_and_wait_for_reply` (`opts = 0x40700020e`,
        // `a6 = 0x4000`) while holding `@synchronized(self)`. That leaks 10-17
        // SpringBoard workers onto `objc_sync_enter` and eventually deadlocks
        // SpringBoard's main thread on the Apple logo. Unblock after 200ms with
        // real XNU MACH_NOTIFY_SEND_ONCE (msgh_id=71) so libdispatch cleanly
        // unlinks its stack `dmr`, returns XPC_ERROR_CONNECTION_INTERRUPTED, and
        // releases its lock without corrupting `dm_send_refs->dmr_reply_list`.
        if should_unblock_local_only_sync_reply_wait(
            process,
            port,
            &a,
            is_port_set,
            _is_scene_port,
            timed_wait,
            vector,
            started.elapsed(),
        ) {
            #[cfg(unix)]
            if crate::mach_hub::hub_sock_path().is_some() && (a[1] & 0x4000) == 0 {
                // Pending-connect sync XPC wait (`opts = 0x40700020e`, no
                // `MACH_RCV_SYNC_WAIT`) has `dmr_reply_port == 0` because the
                // queued message was never sent; injecting `msgh_id=71` on
                // `port` triggers libdispatch's "Reply received on unexpected
                // port" abort, whereas `MACH_RCV_PORT_CHANGED` cleanly disposes
                // the special reply port and returns NULL.
                return Some(0x1000_4006);
            }
            let _ = enqueue_kernel_notification(process, port, 71, None);
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            return Some(0x1000_4006);
        }
        if !logged_sim_wait
            && process.pid == 43
            && started.elapsed() >= Duration::from_secs(3)
            && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
        {
            logged_sim_wait = true;
            let (p_in, p_kq) =
                crate::mach_hub::MachHub::global().debug_process_ipc_state(process.pid);
            eprintln!(
                "[xpc] pid=43 wait >=3s is_ps={is_port_set} port={port:#x} opts={:#x} tid={} {p_in} {p_kq}",
                a[1],
                crate::darwin::threads::id(process)
            );
            for line in process.vpm_inbox.debug_sample_messages(15) {
                eprintln!("[xpc]   inbox: {line}");
            }
        }
        if !is_port_set
            && !logged_sim_wait
            && started.elapsed() >= Duration::from_secs(3)
        {
            logged_sim_wait = true;
            let exe = crate::darwin::vpm_proc::executable_of(process.pid);
            let owner_info = crate::mach_hub::MachHub::global().describe_port_target(process.pid, port);
            console_line(
                process,
                format_args!(
                    "SimXpcWait >=3s: pid={} exe={} port=0x{port:x} opts=0x{:x} ({owner_info})",
                    process.pid, exe, a[1]
                ),
            );
            if owner_info.contains("holders=[]") || owner_info == "local-only" {
                let (p_in, p_kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(process.pid);
                let local_n = process
                    .xpc
                    .with(|b| b.local_message_count)
                    .unwrap_or(usize::MAX);
                console_line(
                    process,
                    format_args!(
                        "SimXpcWaitEmpty pid={}: ptype={:?} self_so={} local_n={local_n} a2=0x{:x} a3=0x{:x} a4=0x{:x} a5=0x{:x} a6=0x{:x} a7=0x{:x} {p_in}",
                        process.pid,
                        process.ports.port_type(port),
                        process.ports.self_send_once_refs(port),
                        a[2], a[3], a[4], a[5], a[6], a[7]
                    ),
                );
                console_line(process, format_args!("SimXpcWaitEmpty pid={}: {p_kq}", process.pid));
            }
            static LAST_LAUNCHD_DIAG_MS: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            static LAUNCHD_DIAG_COUNT: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let prev_ms = LAST_LAUNCHD_DIAG_MS.load(std::sync::atomic::Ordering::Relaxed);
            if (owner_info.contains("peer=1(/sbin/launchd)")
                || owner_info.contains("/backboardd)"))
                && LAUNCHD_DIAG_COUNT.load(std::sync::atomic::Ordering::Relaxed) < 8
                && now_ms.saturating_sub(prev_ms) >= 5000
                && LAST_LAUNCHD_DIAG_MS
                    .compare_exchange(
                        prev_ms,
                        now_ms,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                    .is_ok()
            {
                let seq = LAUNCHD_DIAG_COUNT.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                let (l_in, l_kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(1);
                console_line(process, format_args!("SimLaunchdDiag#{seq}: {l_in}"));
                console_line(process, format_args!("SimLaunchdDiag#{seq}: {l_kq}"));
                for line in crate::mach_hub::MachHub::global().debug_launchd_inbox_lines(8) {
                    console_line(process, format_args!("SimLaunchdInbox#{seq}: {line}"));
                }
                if let Some(bb_pid) = crate::darwin::vpm_proc::find_pid_by_exe_suffix("/backboardd") {
                    let (b_in, b_kq) =
                        crate::mach_hub::MachHub::global().debug_process_ipc_state(bb_pid);
                    console_line(process, format_args!("SimBackboardDiag#{seq}: {b_in}"));
                    console_line(process, format_args!("SimBackboardDiag#{seq}: {b_kq}"));
                }
                if let Some(sb_pid) = crate::darwin::vpm_proc::find_pid_by_exe_suffix("/SpringBoard") {
                    let (s_in, s_kq) =
                        crate::mach_hub::MachHub::global().debug_process_ipc_state(sb_pid);
                    console_line(process, format_args!("SimSpringBoardDiag#{seq}: {s_in}"));
                    console_line(process, format_args!("SimSpringBoardDiag#{seq}: {s_kq}"));
                }
            }
        }
        let epoch = process.xpc.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if *epoch != observed {
            continue;
        }
        // Wake near the earliest armed Mach timer on this port/set instead of
        // polling at a fixed 20ms quantum, while avoiding idle 50Hz wake storms
        // across dormant simulator daemon threads.
        let idle_fallback = if !is_port_set && !logged_sim_wait {
                Duration::from_secs(3)
                    .saturating_sub(started.elapsed())
                    .clamp(Duration::from_millis(20), Duration::from_millis(250))
            } else {
                Duration::from_millis(500)
            };
        let mut wait = match (process.clock, process.ports.earliest_timer_deadline(port)) {
            (Some(clock), Some(deadline)) => {
                let mut now = 0u64;
                if unsafe { clock(process.host_context, 0, &mut now) } == 0 {
                    Duration::from_nanos(deadline.saturating_sub(now))
                        .clamp(Duration::from_micros(250), Duration::from_millis(250))
                } else {
                    idle_fallback
                }
            }
            _ => idle_fallback,
        };
        if let Some(deadline) = rcv_deadline {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                drop(epoch);
                return receive_ready(process, frame, vector).or(Some(0x1000_4003));
            }
            wait = wait.min(rem);
        }
        // As with ulock, let another guest worker execute while the calling
        // thread waits for a real reply or local message. Never hold the
        // notification mutex while reacquiring the guest execution gate.
        waited = true;
        unsafe {
            leave();
        }
        let (epoch, _) = process
            .xpc
            .ready
            .wait_timeout(epoch, wait)
            .unwrap_or_else(|e| e.into_inner());
        drop(epoch);
        unsafe {
            enter();
        }
    }
}

fn copy_out_of_line(process: &Process, write: crate::darwin::CopyOut, bytes: &[u8]) -> Result<u64, u32> {
    let (Some(map), Some(deallocate)) = (process.vm_map, process.vm_deallocate) else {
        return Err(RCV_BODY_VM_SPACE);
    };
    let mut address = 0;
    // Allocate in the recipient's own map. The guest can now release it using
    // its normal vm_deallocate call.
    if unsafe { map(process.host_context, &mut address, GUEST_PAGE_SIZE, GUEST_PAGE_SIZE - 1, 1, 3) } != 0 {
        return Err(RCV_BODY_VM_SPACE);
    }
    if unsafe { write(process.host_context, address, bytes.as_ptr(), bytes.len()) } != 0 {
        unsafe { deallocate(process.host_context, address, GUEST_PAGE_SIZE) };
        return Err(RCV_INVALID_DATA);
    }
    Ok(address)
}

pub(super) fn receive_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if a[1] & 3 != 2 {
        return None;
    }
    let vector = a[1] & 0x1_0000_0000 != 0;
    let layout = local_receive_layout(process, frame)?;
    if vector && layout.address == 0 {
        return None;
    }
    let port = (a[5] >> 32) as u32;
    let port_set = process.ports.has_port_set(port);
    let write = process.copy_out?;
    process.xpc.with(|buffers| {
        let index = (0..buffers.reply_count).find(|index| {
            let member = buffers.replies[*index].port;
            member == port || (port_set && process.ports.port_set_contains(port, member))
        })?;
        let trailer = requested_trailer(a[1])?;
        let length = buffers.replies[index].length;
        let reply_port = buffers.replies[index].port;
        let capacity = layout.capacity;
        if capacity < length + trailer {
            console_line(
                process,
                format_args!(
                    "XpcReceive RCV_TOO_LARGE pid={} port=0x{:x} cap={} need={} opt=0x{:x}",
                    process.pid,
                    reply_port,
                    capacity,
                    length + trailer,
                    a[1]
                ),
            );
            // XNU leaves the message queued with MACH_RCV_LARGE and writes
            // only the message size, excluding the requested trailer.
            if a[1] & RCV_LARGE != 0 && a[1] & RCV_STACK == 0 && capacity >= 16 {
                let Some(size_address) = layout.address.checked_add(4) else {
                    return Some(RCV_INVALID_DATA);
                };
                let bytes = (length as u32).to_le_bytes();
                if unsafe { write(process.host_context, size_address, bytes.as_ptr(), 4) } != 0 {
                    return Some(RCV_INVALID_DATA);
                }
                if a[1] & RCV_LARGE_IDENTITY != 0 {
                    let Some(port_address) = layout.address.checked_add(12) else {
                        return Some(RCV_INVALID_DATA);
                    };
                    let bytes = reply_port.to_le_bytes();
                    if unsafe { write(process.host_context, port_address, bytes.as_ptr(), 4) } != 0
                    {
                        return Some(RCV_INVALID_DATA);
                    }
                }
            }
            return Some(RCV_TOO_LARGE);
        }
        let reply = &mut buffers.replies[index];
        let mut mappings = [None; 2];
        let mut mapping_count = 0;
        if let Some(payload) = reply.out_of_line {
            for segment in payload.segments().iter().flatten() {
                match copy_out_of_line(process, write, segment.data.bytes()) {
                    Ok(address) => {
                        let field = segment.descriptor_address_offset;
                        reply.bytes[field..field + 8].copy_from_slice(&address.to_le_bytes());
                        mappings[mapping_count] = Some((field, address));
                        mapping_count += 1;
                    }
                    Err(error) => {
                        if let Some(deallocate) = process.vm_deallocate {
                            for (field, address) in mappings[..mapping_count].iter().flatten() {
                                unsafe {
                                    deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                                }
                                reply.bytes[*field..*field + 8].fill(0);
                            }
                        }
                        if error == RCV_BODY_VM_SPACE {
                            buffers.remove_reply(index);
                        }
                        return Some(error);
                    }
                }
            }
        }
        reply.bytes[12..16].copy_from_slice(&reply.port.to_le_bytes());
        encode_trailer(process, &mut reply.bytes, length, trailer, reply.sender);
        if unsafe {
            write(
                process.host_context,
                layout.address,
                reply.bytes.as_ptr(),
                length + trailer,
            )
        } != 0
        {
            if let Some(deallocate) = process.vm_deallocate {
                for (field, address) in mappings[..mapping_count].iter().flatten() {
                    unsafe {
                        deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                    }
                    reply.bytes[*field..*field + 8].fill(0);
                }
            }
            return Some(RCV_INVALID_DATA);
        }
        // Vectored mach_msg2 callers supply an auxiliary receive vector (e.g.
        // libxpc _xpc_pipe_mach_msg). Write the 8-byte empty auxiliary header
        // when space is provided, matching XNU and receive_local_once.
        let empty_auxiliary = [0u8; 8];
        if layout.auxiliary_address != 0
            && layout.auxiliary_capacity >= empty_auxiliary.len()
            && unsafe {
                write(
                    process.host_context,
                    layout.auxiliary_address,
                    empty_auxiliary.as_ptr(),
                    empty_auxiliary.len(),
                )
            } != 0
        {
            if let Some(deallocate) = process.vm_deallocate {
                for (field, address) in mappings[..mapping_count].iter().flatten() {
                    unsafe {
                        deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                    }
                    reply.bytes[*field..*field + 8].fill(0);
                }
            }
            return Some(RCV_INVALID_DATA);
        }
        if matches!(reply.sender, ReplySender::LocalProcess)
            && word(&reply.bytes, 20) == Some(0x9d8c)
        {
            process
                .core_animation_reply_deliveries
                .fetch_add(1, Ordering::AcqRel);
        }
        buffers.remove_reply(index);
        Some(0)
    })?
}

pub(super) fn should_unblock_local_only_sync_reply_wait(
    process: &Process,
    port: u32,
    a: &[u64; 8],
    is_port_set: bool,
    is_scene_port: bool,
    timed_wait: bool,
    vector: bool,
    elapsed: Duration,
) -> bool {
    const SYNC_XPC_REPLY_OPTS_MASK: u64 = 0x4_0700_020e;
    if is_port_set
        || is_scene_port
        || timed_wait
        || vector
        || elapsed < Duration::from_millis(200)
        || (a[1] & SYNC_XPC_REPLY_OPTS_MASK) != SYNC_XPC_REPLY_OPTS_MASK
        || a[6] != 0x4000
    {
        return false;
    }
    // `MACH_RCV_SYNC_WAIT` (0x4000) is occasionally used for genuine
    // synchronous replies; only unblock those if they remain completely
    // orphaned (`local-only`, `self_so == 0`, `local_n == 0`) for >= 3s
    // (fixes `lsd` hanging all of SpringBoard at boot on iOS 27.3).
    // In multi-process desktop VPM (`hub.sock` relay), both connected
    // (`0x4000`) and pending-connect (`opts = 0x40700020e` while `libxpc`
    // completes `bootstrap_look_up` in `launchd`) sync XPC waits appear
    // `local-only` locally. Unblocking a pending-connect wait at 200ms
    // injects `MACH_NOTIFY_SEND_ONCE` before `dmr_reply_port` is populated,
    // causing `libdispatch` to abort with "Reply received on unexpected port".
    #[cfg(unix)]
    if crate::mach_hub::hub_sock_path().is_some() && elapsed < Duration::from_millis(1500) {
        return false;
    }
    if (a[1] & 0x4000) != 0 && elapsed < Duration::from_secs(3) {
        return false;
    }
    if process.ports.self_send_once_refs(port) != 0 {
        return false;
    }
    if process.xpc.with(|b| b.local_message_count).unwrap_or(1) != 0 {
        return false;
    }
    crate::mach_hub::MachHub::global().is_local_only_port(process.pid, port)
}
