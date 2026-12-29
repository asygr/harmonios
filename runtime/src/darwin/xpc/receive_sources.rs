use super::state::ReplySender;
use super::*;

pub(super) fn encode_trailer(
    process: &Process,
    bytes: &mut [u8],
    length: usize,
    trailer: usize,
    sender: ReplySender,
) {
    bytes[length..length + trailer].fill(0);
    put(bytes, length + 4, trailer as u32);
    let dest_port = word(bytes, 12).unwrap_or(0);
    if trailer >= 60 && dest_port != 0 {
        if let Ok(ctx) = process.ports.get_context(dest_port) {
            bytes[length + 52..length + 60].copy_from_slice(&ctx.to_le_bytes());
        }
    }
    if matches!(sender, ReplySender::Kernel) {
        // XNU's kernel security token is {0,1}; its audit token is all zero.
        if trailer >= 20 {
            put(bytes, length + 16, 1);
        }
        return;
    }
    if trailer >= 20 {
        let (uid, pid) = match sender {
            ReplySender::LocalProcess => (crate::darwin::vpm_proc::effective_uid(process), process.pid),
            ReplySender::Bootstrap => (0, 1),
            ReplySender::Kernel => (0, 0), // returned above
        };
        put(bytes, length + 12, uid);
        put(bytes, length + 16, uid);
        if trailer >= 52 {
            let (euid, egid, ruid, rgid, asid, pidver) =
                if let Some((_, euid, egid, ruid, rgid, asid)) = crate::darwin::vpm_proc::cred_of_pid(pid) {
                    (euid, egid, ruid, rgid, asid, 1u32)
                } else {
                    (uid, uid, uid, uid, 100_000, 1)
                };
            put(bytes, length + 12, euid);
            put(bytes, length + 16, egid);
            for (field, value) in [u32::MAX, euid, egid, ruid, rgid, pid, asid, pidver]
                .into_iter()
                .enumerate()
            {
                put(bytes, length + 20 + field * 4, value);
            }
        }
    }
}

pub(super) fn requested_trailer(options: u64) -> Option<usize> {
    match (options >> 24) & 0xff {
        0 => Some(8),  // MACH_RCV_TRAILER_NULL (format_0)
        1 => Some(12), // MACH_RCV_TRAILER_SEQNO
        2 => Some(20), // MACH_RCV_TRAILER_SENDER
        3 => Some(52), // MACH_RCV_TRAILER_AUDIT
        4 => Some(60), // MACH_RCV_TRAILER_CTX
        5 => Some(68), // MACH_RCV_TRAILER_AV (mach_msg_mac_trailer_t)
        6 => Some(68), // MACH_RCV_TRAILER_LABELS
        7 => Some(68), // MACH_RCV_TRAILER_FILTER
        _ => None,
    }
}

pub(super) struct ReceiveLayout {
    pub(super) address: u64,
    pub(super) capacity: usize,
    pub(super) auxiliary_address: u64,
    pub(super) auxiliary_capacity: usize,
}

pub(super) fn local_receive_layout(process: &Process, frame: &TrapFrame) -> Option<ReceiveLayout> {
    let a = frame.arguments;
    if a[1] & 0x1_0000_0000 == 0 {
        return Some(ReceiveLayout {
            address: a[0],
            capacity: a[6] as u32 as usize,
            auxiliary_address: 0,
            auxiliary_capacity: 0,
        });
    }
    let nvec = ((a[2] >> 32) as u32).max(a[6] as u32);
    if nvec != 1 && nvec != 2 {
        return None;
    }
    let read = process.copy_in?;
    let mut vectors = [0u8; 48];
    if unsafe {
        read(
            process.host_context,
            a[0],
            vectors.as_mut_ptr(),
            (nvec as usize) * 24,
        )
    } != 0
    {
        return None;
    }
    let (auxiliary_address, auxiliary_capacity) = if nvec == 2 {
        let auxiliary_data = u64::from_le_bytes(vectors[24..32].try_into().ok()?);
        let auxiliary_overwrite = u64::from_le_bytes(vectors[32..40].try_into().ok()?);
        let cap = word(&vectors, 44)? as usize;
        let addr = if auxiliary_overwrite != 0 {
            auxiliary_overwrite
        } else {
            auxiliary_data
        };
        if cap != 0 && (addr == 0 || cap < 8) {
            return None;
        }
        (addr, cap)
    } else {
        (0, 0)
    };
    let data = u64::from_le_bytes(vectors[..8].try_into().ok()?);
    let receive_address = u64::from_le_bytes(vectors[8..16].try_into().ok()?);
    Some(ReceiveLayout {
        // mach_msg_vector_t: data, rcv_addr, send_size, rcv_size.
        // A distinct overwrite buffer takes precedence over the send buffer.
        address: if receive_address != 0 {
            receive_address
        } else {
            data
        },
        capacity: word(&vectors, 20)? as usize,
        auxiliary_address,
        auxiliary_capacity,
    })
}

// One coalesced host-to-main event per guest, independent of ordinary FIFO
// capacity. Generations preserve an event posted while copyout is in progress.
pub(super) const SCENE_EVENT_ID: u32 = 0x484d0001;

pub(in crate::darwin) fn register_scene_port(process: &Process, port: u32) -> bool {
    port != 0 && process.ports.has_receive(port) &&
        process.xpc.scene_port.compare_exchange(0, port, Ordering::AcqRel, Ordering::Acquire)
            .map_or_else(|existing| existing == port, |_| true)
}

pub(in crate::darwin) fn post_scene_event(process: &Process) -> bool {
    let port = process.xpc.scene_port.load(Ordering::Acquire);
    if process.stopping.load(Ordering::Acquire) || port == 0 || !process.ports.has_receive(port) {
        return false;
    }
    process.xpc.scene_sent.fetch_add(1, Ordering::AcqRel);
    process.xpc.notify();
    true
}

pub(in crate::darwin) fn scene_event_generations(process: &Process) -> [u64; 2] {
    // Sample consumption first so a concurrent producer cannot make the
    // reported consumed generation newer than the posted generation.
    let received = process.xpc.scene_received.load(Ordering::Acquire);
    let sent = process.xpc.scene_sent.load(Ordering::Acquire);
    [sent, received]
}

pub(super) fn receive_scene_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let port = process.xpc.scene_port.load(Ordering::Acquire);
    let receiver = (frame.arguments[5] >> 32) as u32;
    let delivered = port != 0
        && process.ports.has_receive(port)
        && (receiver == port || process.ports.port_set_contains(receiver, port));
    if !delivered {
        // A posted event that no receive call can deliver is a stall, not an
        // idle poll. Record the receiver identity so the two causes separate:
        // no line at all means the guest stopped calling mach_msg.
        let sent = process.xpc.scene_sent.load(Ordering::Acquire);
        let received = process.xpc.scene_received.load(Ordering::Acquire);
        if sent != received {
            static FIRST_RECEIVER: AtomicU32 = AtomicU32::new(0);
            if FIRST_RECEIVER.compare_exchange(0, receiver, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                console_line(process, format_args!(
                    "SceneReceiver mismatch first receiver=0x{receiver:x} port=0x{port:x}"));
            }
            static UNDELIVERED: AtomicU32 = AtomicU32::new(0);
            if UNDELIVERED.fetch_add(1, Ordering::Relaxed) < 24 {
                console_line(process, format_args!(
                    "SceneReceive undeliverable receiver=0x{receiver:x} port=0x{port:x} sent={sent} received={received} hasReceive={} setHas={}",
                    process.ports.has_receive(port),
                    process.ports.port_set_contains(receiver, port)));
            }
        }
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    let trailer = requested_trailer(frame.arguments[1])?;
    let write = process.copy_out?;
    process.xpc.with(|_| {
        let sent = process.xpc.scene_sent.load(Ordering::Acquire);
        if sent == process.xpc.scene_received.load(Ordering::Acquire) {
            return None;
        }
        if layout.capacity < 24 + trailer { return Some(RCV_TOO_LARGE); }
        let mut message = [0u8; 24 + MAX_TRAILER_SIZE];
        for (index, value) in [17u32 << 8, 24, 0, port, 0, SCENE_EVENT_ID].into_iter().enumerate() {
            message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        encode_trailer(process, &mut message, 24, trailer, ReplySender::LocalProcess);
        if unsafe { write(process.host_context, layout.address, message.as_ptr(), 24 + trailer) } != 0 {
            return Some(RCV_INVALID_DATA);
        }
        process.xpc.scene_received.store(sent, Ordering::Release);
        Some(0)
    })?
}

pub(super) fn receive_local_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let port = (a[5] >> 32) as u32;
    let direct = process.ports.has_receive(port);
    let port_set = process.ports.has_port_set(port);
    if !direct && !port_set {
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    if layout.address == 0 {
        return None;
    }
    let trailer = requested_trailer(a[1])?;
    let write = process.copy_out?;
    process.xpc.with(|buffers| {
        let index = (0..buffers.local_message_count).find(|index| {
            let member = buffers.local_message_at(*index).port;
            (direct && member == port)
                || (port_set && process.ports.port_set_contains(port, member))
        })?;
        let message = buffers.local_message_at_mut(index);
        let length = message.length;
        // Witness: deliveries to the launchd-pipe registration port show
        // whether the guest actually picks up the queued pipe endpoint.
        if message.length == 44 && word(&message.bytes, 20) == Some(0x7730_3074) {
            if let Some(console) = process.console {
                let mut writer = FixedWriter::<96>::new();
                let _ = writeln!(
                    writer,
                    "pipe endpoint delivered: recv=0x{:x} id=0x{:x}",
                    message.port,
                    word(&message.bytes, 20).unwrap_or(0)
                );
                unsafe {
                    console(
                        process.host_context,
                        2,
                        writer.as_bytes().as_ptr(),
                        writer.as_bytes().len(),
                    );
                }
            }
        }
        // Mach delivery names the receiving port in msgh_local_port. CF's runloop
        // reads it back as livePort to recognise the main-queue dispatch wake;
        // without this it stays the sender's (NULL) reply port and the wake is
        // never serviced.
        message.bytes[12..16].copy_from_slice(&message.port.to_le_bytes());
        if layout.capacity < length + trailer {
            if a[1] & RCV_LARGE != 0 && layout.capacity >= 8 {
                if let Some(size_address) = layout.address.checked_add(4) {
                    let bytes = (length as u32).to_le_bytes();
                    let _ = unsafe { write(process.host_context, size_address, bytes.as_ptr(), 4) };
                }
                if a[1] & RCV_LARGE_IDENTITY != 0 && layout.capacity >= 16 {
                    if let Some(port_address) = layout.address.checked_add(12) {
                        let bytes = message.port.to_le_bytes();
                        let _ =
                            unsafe { write(process.host_context, port_address, bytes.as_ptr(), 4) };
                    }
                }
            }
            return Some(RCV_TOO_LARGE);
        }
        encode_trailer(
            process,
            &mut message.bytes,
            length,
            trailer,
            message.sender,
        );
        if unsafe {
            write(
                process.host_context,
                layout.address,
                message.bytes.as_ptr(),
                length + trailer,
            )
        } != 0
        {
            return Some(RCV_INVALID_DATA);
        }
        // XNU drops auxiliary data when a receiver supplies no room. With
        // room but no payload it writes the eight-byte EOF header instead.
        let empty_auxiliary = [0u8; 8];
        let auxiliary = if message.auxiliary_length == 0 {
            &empty_auxiliary[..]
        } else {
            &message.auxiliary[..message.auxiliary_length]
        };
        if layout.auxiliary_address != 0 && layout.auxiliary_capacity >= auxiliary.len() &&
            unsafe { write(process.host_context, layout.auxiliary_address, auxiliary.as_ptr(), auxiliary.len()) } != 0 {
            return Some(RCV_INVALID_DATA);
        }
        buffers.remove_local_message(index);
        process
            .workqueue
            .dispatch_manager_message_consumed(buffers.local_message_count == 0);
        Some(0)
    })?
}

pub(super) fn receive_timer_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if a[1] & 3 != 2 {
        return None;
    }
    let receive_port = (a[5] >> 32) as u32;
    if !process.ports.has_receive(receive_port) && !process.ports.has_port_set(receive_port) {
        return None;
    }
    let clock = process.clock?;
    let mut now = 0u64;
    if unsafe { clock(process.host_context, 0, &mut now) } != 0 {
        return None;
    }
    // A timer that is armed and never fires is a comparison problem until proven
    // otherwise: the deadline comes from the guest and "now" from the host clock,
    // so they have to share a time base. Record both the first few times a receive
    // runs with no due timer, which is exactly the idle case.
    let port = match process.ports.expired_timer_for_receive(receive_port, now) {
        Some(port) => port,
        None => {
            {
                static NO_DUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if NO_DUE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    crate::darwin::note_timer_probe(now, process.ports.earliest_timer_deadline(receive_port));
                }
            }
            return None;
        }
    };
    let layout = local_receive_layout(process, frame)?;
    let trailer = requested_trailer(a[1])?;
    if layout.capacity < 48 + trailer {
        return Some(RCV_TOO_LARGE);
    }
    let write = process.copy_out?;
    let mut message = [0u8; 48 + 68];
    for (index, value) in [17 << 8, 48, 0, port, 0, 0].into_iter().enumerate() {
        message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    encode_trailer(process, &mut message, 48, trailer, ReplySender::Kernel);
    if unsafe {
        write(
            process.host_context,
            layout.address,
            message.as_ptr(),
            48 + trailer,
        )
    } != 0
    {
        return Some(RCV_INVALID_DATA);
    }
    process.ports.cancel_timer(port).ok()?;
    process.timer_cancels_after_delivery.fetch_add(1, Ordering::Release);
    process.timer_deliveries.fetch_add(1, Ordering::Release);
    Some(0)
}

pub static PID1_DELIVER_TRACE_LEFT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

pub(super) fn encode_trailer_explicit(
    bytes: &mut [u8],
    length: usize,
    trailer: usize,
    uid: u32,
    pid: u32,
    tid: u32,
    context: u64,
) {
    bytes[length..length + trailer].fill(0);
    put(bytes, length + 4, trailer as u32);
    if trailer >= 60 {
        bytes[length + 52..length + 60].copy_from_slice(&context.to_le_bytes());
    }
    if pid == 0 {
        // XNU kernel-originated notifications (`MACH_NOTIFY_PORT_DESTROYED`,
        // `MACH_NOTIFY_DEAD_NAME`, `MACH_NOTIFY_NO_SENDERS`, `MACH_NOTIFY_SEND_ONCE`)
        // carry `KERNEL_SECURITY_TOKEN = {0, 1}` and `KERNEL_AUDIT_TOKEN = {0; 8}`.
        // `launchd` validates `audit_token == KERNEL_AUDIT_TOKEN` before accepting
        // returned receive rights!
        if trailer >= 20 {
            put(bytes, length + 16, 1);
        }
        return;
    }
    if trailer >= 20 {
        put(bytes, length + 12, uid);
        put(bytes, length + 16, uid);
        if trailer >= 52 {
            let (euid, egid, ruid, rgid, asid, pidver) =
                if let Some((_, euid, egid, ruid, rgid, asid)) = crate::darwin::vpm_proc::cred_of_pid(pid) {
                    (euid, egid, ruid, rgid, asid, 1u32)
                } else {
                    (uid, uid, uid, uid, 100_000, 1)
                };
            let _ = tid;
            put(bytes, length + 12, euid);
            put(bytes, length + 16, egid);
            for (field, value) in [u32::MAX, euid, egid, ruid, rgid, pid, asid, pidver]
                .into_iter()
                .enumerate()
            {
                put(bytes, length + 20 + field * 4, value);
            }
        }
    }
}

pub(super) fn copy_out_of_line_sized(
    process: &Process,
    write: crate::darwin::CopyOut,
    bytes: &[u8],
) -> Result<(u64, u64), u32> {
    if bytes.is_empty() {
        return Ok((0, 0));
    }
    let (Some(map), Some(deallocate)) = (process.vm_map, process.vm_deallocate) else {
        return Err(RCV_BODY_VM_SPACE);
    };
    let page = GUEST_PAGE_SIZE;
    let alloc_size = ((bytes.len() as u64) + page - 1) & !(page - 1);
    let mut address = 0;
    if unsafe { map(process.host_context, &mut address, alloc_size, page - 1, 1, 3) } != 0 {
        return Err(RCV_BODY_VM_SPACE);
    }
    let wrc = unsafe { write(process.host_context, address, bytes.as_ptr(), bytes.len()) };
    if wrc != 0 {
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] ool write FAIL pid={} addr={address:#x} len={} rc={wrc}", process.pid, bytes.len());
        }
        unsafe { deallocate(process.host_context, address, alloc_size) };
        return Err(RCV_INVALID_DATA);
    }
    Ok((address, alloc_size))
}

pub(super) fn deliver_vpm_message_bytes(
    process: &Process,
    write: crate::darwin::CopyOut,
    dest_address: u64,
    msg: &mut crate::mach_hub::DeliveredMessage,
    trailer: usize,
) -> Result<(), u32> {
    let mut mappings: Vec<(usize, u64, u64)> = Vec::new();
    for seg in &msg.ool_segments {
        match copy_out_of_line_sized(process, write, &seg.data) {
            Ok((addr, alloc_size)) => {
                let off = seg.descriptor_address_offset;
                if off + 8 <= msg.bytes.len() {
                    msg.bytes[off..off + 8].copy_from_slice(&addr.to_le_bytes());
                }
                if alloc_size > 0 {
                    mappings.push((off, addr, alloc_size));
                }
            }
            Err(err) => {
                if let Some(deallocate) = process.vm_deallocate {
                    for (_, addr, alloc_size) in mappings {
                        unsafe { deallocate(process.host_context, addr, alloc_size) };
                    }
                }
                return Err(err);
            }
        }
    }
    let body_len = msg.bytes.len();
    msg.bytes.resize(body_len + trailer, 0);
    let port_context = process.ports.get_context(msg.dest_port).unwrap_or(0);
    encode_trailer_explicit(
        &mut msg.bytes,
        body_len,
        trailer,
        msg.sender_uid,
        msg.sender_pid,
        msg.sender_tid,
        port_context,
    );
    let wrc = unsafe {
        write(
            process.host_context,
            dest_address,
            msg.bytes.as_ptr(),
            msg.bytes.len(),
        )
    };
    if wrc != 0 {
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] msg write FAIL pid={} addr={dest_address:#x} len={} rc={wrc}", process.pid, msg.bytes.len());
        }
        if let Some(deallocate) = process.vm_deallocate {
            for (_, addr, alloc_size) in mappings {
                unsafe { deallocate(process.host_context, addr, alloc_size) };
            }
        }
        return Err(RCV_INVALID_DATA);
    }
    Ok(())
}

pub(super) fn receive_vpm_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let port = (a[5] >> 32) as u32;
    if !process.ports.has_receive(port) && !process.ports.has_port_set(port) {
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    if layout.address == 0 {
        return None;
    }
    let trailer = requested_trailer(a[1])?;
    let write = process.copy_out?;
    let mut msg = process.vpm_inbox.pop_matching(&process.ports, port)?;
    if process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
        let msg_id = word(&msg.bytes, 20).unwrap_or(0);
        let loc = word(&msg.bytes, 12).unwrap_or(0);
        eprintln!(
            "[xpc] pid=1 mach_msg pop port={port:#x} dest={:#x} from_pid={} loc={loc:#x} msg_id={msg_id:#x} len={}",
            msg.dest_port,
            msg.sender_pid,
            msg.bytes.len()
        );
    }
    let length = msg.bytes.len();
    if layout.capacity < length + trailer {
        let dest_port = msg.dest_port;
        process.vpm_inbox.push_front(msg);
        if a[1] & RCV_LARGE != 0 && a[1] & RCV_STACK == 0 && layout.capacity >= 8 {
            if let Some(size_addr) = layout.address.checked_add(4) {
                let bytes = (length as u32).to_le_bytes();
                let _ = unsafe { write(process.host_context, size_addr, bytes.as_ptr(), 4) };
            }
            if a[1] & RCV_LARGE_IDENTITY != 0 && layout.capacity >= 16 {
                if let Some(port_addr) = layout.address.checked_add(12) {
                    let bytes = dest_port.to_le_bytes();
                    let _ = unsafe { write(process.host_context, port_addr, bytes.as_ptr(), 4) };
                }
            }
        }
        return Some(RCV_TOO_LARGE);
    }
    let msg_id = word(&msg.bytes, 20).unwrap_or(0);
    let msg_dest = msg.dest_port;
    if let Err(err) = deliver_vpm_message_bytes(process, write, layout.address, &mut msg, trailer) {
        return Some(err);
    }
    const LOG_VPM_IPC: bool = false;
    if LOG_VPM_IPC {
        console_line(
            process,
            format_args!(
                "VPM rx mach_msg: pid={} port=0x{:x} dest=0x{:x} id=0x{:x} len={}",
                process.pid, port, msg_dest, msg_id, length
            ),
        );
    }
    let empty_aux = [0u8; 8];
    let aux = if msg.auxiliary.is_empty() {
        &empty_aux[..]
    } else {
        msg.auxiliary.as_slice()
    };
    if layout.auxiliary_address != 0
        && layout.auxiliary_capacity >= aux.len()
        && unsafe {
            write(
                process.host_context,
                layout.auxiliary_address,
                aux.as_ptr(),
                aux.len(),
            )
        } != 0
    {
        return Some(RCV_INVALID_DATA);
    }
    Some(0)
}
