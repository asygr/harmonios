use super::state::{LocalMessage, ReplySender};
use super::*;

/// Enqueue an ordinary send-only Mach message to a receive right owned by this
/// process. Known XPC services are attempted by the caller first; this FIFO is
/// for local producers such as libdispatch's main-queue RunLoop wakeup.
pub(in crate::darwin) fn send_local(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
) -> u32 {
    send_local_with_auxiliary(process, _frame, address, message_size, &[])
}

pub(in crate::darwin) fn send_local_unrouted(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
) -> u32 {
    send_local_unrouted_with_auxiliary(process, _frame, address, message_size, &[])
}

pub(in crate::darwin) fn send_local_with_auxiliary(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
    auxiliary: &[u8],
) -> u32 {
    if auxiliary.len() > 128 { return INVALID_DATA; }
    if let Some(routed) = process
        .mach_hub
        .try_route_send(process, address, message_size, auxiliary)
    {
        return routed;
    }
    send_local_unrouted_with_auxiliary(process, _frame, address, message_size, auxiliary)
}

pub(in crate::darwin) fn send_local_unrouted_with_auxiliary(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
    auxiliary: &[u8],
) -> u32 {
    if auxiliary.len() > 128 { return INVALID_DATA; }
    let Some(read) = process.copy_in else {
        return INVALID_DATA;
    };
    if address == 0 || message_size < 24 {
        return INVALID_DATA;
    }
    // Read the message header first so the destination port comes from the
    // message itself, not from trap-specific register semantics (mach_msg vs
    // mach_msg2 disagree on which argument carries the remote port).
    let mut header = [0u8; 24];
    if unsafe {
        read(
            process.host_context,
            address,
            header.as_mut_ptr(),
            header.len(),
        )
    } != 0
    {
        return INVALID_DATA;
    }
    let Some(destination) = word(&header, 8) else {
        return INVALID_DATA;
    };
    let send_once = word(&header, 0).unwrap_or(0) & 255 == 18;
    let mut self_send_once = false;
    let port = if send_once {
        // Inline send-only messages. Descriptor/reply/voucher transfers need
        // their own copyin transaction, not a silently discarded header field.
        if word(&header, 0) != Some(18) || word(&header, 12) != Some(0) || word(&header, 16) != Some(0) {
            return INVALID_DATA;
        }
        if let Some(target) = process.ports.send_once_target(destination) {
            target
        } else if process.ports.has_receive(destination)
            && process.ports.self_send_once_refs(destination) > 0
        {
            self_send_once = true;
            destination
        } else {
            return SEND_INVALID_DEST;
        }
    } else { destination };
    if !process.ports.has_receive(port) {
        return SEND_INVALID_DEST;
    }
    if message_size > LOCAL_MESSAGE_BODY_CAPACITY {
        return INVALID_DATA;
    }
    let result = process.xpc.with(|buffers| {
        for index in (0..buffers.local_message_count).rev() {
            if !process
                .ports
                .has_receive(buffers.local_message_at(index).port)
            {
                buffers.remove_local_message(index);
            }
        }
        let Some(slot) = buffers.local_push_slot() else {
            return SEND_TIMED_OUT;
        };
        slot.bytes.fill(0);
        slot.length = message_size;
        slot.port = port;
        slot.auxiliary.fill(0);
        slot.auxiliary[..auxiliary.len()].copy_from_slice(auxiliary);
        slot.auxiliary_length = auxiliary.len();
        slot.sender = ReplySender::LocalProcess;
        if unsafe {
            read(
                process.host_context,
                address,
                slot.bytes.as_mut_ptr(),
                message_size,
            )
        } != 0
        {
            *slot = LocalMessage::default();
            return INVALID_DATA;
        }
        // Validate the destination port only. The header's msgh_size field may be
        // 0 for mach_msg2 messages (the real length comes from the trap's a[2]),
        // so comparing it against message_size would wrongly reject valid sends.
        if slot.bytes[..24] != header {
            *slot = LocalMessage::default();
            return SEND_INVALID_DEST;
        }
        if send_once {
            let consumed = if self_send_once {
                process.ports.consume_self_send_once(destination)
            } else {
                process.ports.consume_send_once(destination, port)
            };
            if !consumed {
                *slot = LocalMessage::default();
                return SEND_INVALID_DEST;
            }
            // Native Mach reference: consumed send-once destination is reported
            // as the receiver's local name with local disposition PORT_SEND_ONCE.
            put(&mut slot.bytes, 0, 18 << 8);
            put(&mut slot.bytes, 8, 0);
        }
        buffers.local_message_count += 1;
        0
    });
    if result == Some(0) {
        process.workqueue.machport_message_arrived(&process.ports, port);
        process.workqueue.dispatch_manager_message_arrived();
        process.xpc.notify();
    }
    // A nested/concurrent trap cannot safely alias the transport buffers. Do
    // not turn that temporary inability to enqueue into a successful send.
    result.unwrap_or(SEND_TIMED_OUT)
}

pub(crate) fn enqueue_kernel_notification(
    process: &Process,
    target: u32,
    msgid: u32,
    payload_u32: Option<u32>,
) -> bool {
    if target == 0 || target == u32::MAX || !process.ports.has_receive(target) {
        return false;
    }
    let size = if payload_u32.is_some() { 36 } else { 24 };
    let mut raw = vec![0u8; size];
    for (index, value) in [18 << 8, size as u32, 0, target, 0, msgid]
        .into_iter()
        .enumerate()
    {
        put(&mut raw, index * 4, value);
    }
    if let Some(val) = payload_u32 {
        raw[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
        put(&mut raw, 32, val);
    }
    let ok = process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
        dest_port: target,
        bytes: raw,
        ool_segments: Vec::new(),
        auxiliary: Vec::new(),
        sender_pid: 0,
        sender_uid: 0,
        sender_tid: 0,
    });
    if ok {
        process.workqueue.machport_message_arrived(&process.ports, target);
        process.workqueue.dispatch_manager_message_arrived();
        process.xpc.notify();
    }
    ok
}

pub(crate) fn drop_alias_or_external_send_once(process: &Process, name: u32) -> Option<u32> {
    if let Some(res) = process.mach_hub.drop_external_send_once(process, name) {
        return Some(res);
    }
    let target = process.ports.send_once_object(name)?;
    if !process.ports.has_receive(target) {
        return Some(if process.ports.discard_send_once(name) { 0 } else { 15 });
    }
    if !process.ports.consume_send_once(name, target) {
        return Some(15);
    }
    let _ = enqueue_kernel_notification(process, target, 71, None);
    Some(0)
}

pub(crate) fn drop_self_send_once(process: &Process, name: u32) -> Option<u32> {
    if !process.ports.consume_self_send_once(name) {
        return None;
    }
    if process.ports.has_receive(name) {
        let _ = enqueue_kernel_notification(process, name, 71, None);
    }
    Some(0)
}

/// Dropping a live send-once right delivers MACH_NOTIFY_SEND_ONCE. Merely
/// clearing its name would lose a real notification on which clients can wait.
pub(crate) fn drop_send_once(process: &Process, name: u32) -> Option<u32> {
    drop_alias_or_external_send_once(process, name).or_else(|| drop_self_send_once(process, name))
}

/// fires `MACH_NOTIFY_DEAD_NAME` (72) for `SEND_POSSIBLE` on an already-dead name,
/// `MACH_NOTIFY_SEND_POSSIBLE` (66) immediately when `sync != 0`, and
/// `MACH_NOTIFY_SEND_ONCE` (71) if an error fails after consuming the notify right.
pub(crate) fn request_notification_sim(
    process: &Process,
    target_name: u32,
    msgid: u32,
    sync: u32,
    notify_name: u32,
    notify_poly: u32,
) -> Result<u32, u32> {
    use crate::darwin::abi::KernReturn;
    use crate::mig::PortDisposition;

    let disp = PortDisposition::from_raw(notify_poly);
    enum NotifyCopyin {
        None,
        LocalReceive(u32),
        LocalAlias(u32),
        SelfSendOnce(u32),
        ExternalSendOnce(u32),
    }

    let notify_copyin = if notify_name == 0 {
        NotifyCopyin::None
    } else if notify_name == u32::MAX {
        return Err(KernReturn::InvalidCapability.code());
    } else {
        match disp {
            Some(PortDisposition::MakeSendOnce) => {
                if !process.ports.has_receive(notify_name) && !process.ports.has_send(notify_name) {
                    return Err(KernReturn::InvalidRight.code());
                }
                NotifyCopyin::LocalReceive(notify_name)
            }
            Some(PortDisposition::MoveSendOnce) => {
                if let Some(target) = process.ports.send_once_target(notify_name) {
                    if !process.ports.consume_send_once(notify_name, target) {
                        return Err(KernReturn::InvalidRight.code());
                    }
                    NotifyCopyin::LocalAlias(target)
                } else if process.ports.consume_self_send_once(notify_name) {
                    NotifyCopyin::SelfSendOnce(notify_name)
                } else if process.mach_hub.is_remote_port(process.pid, notify_name) {
                    NotifyCopyin::ExternalSendOnce(notify_name)
                } else {
                    return Err(KernReturn::InvalidRight.code());
                }
            }
            _ => return Err(KernReturn::InvalidRight.code()),
        }
    };

    let notify_target = match notify_copyin {
        NotifyCopyin::None => 0,
        NotifyCopyin::LocalReceive(t)
        | NotifyCopyin::LocalAlias(t)
        | NotifyCopyin::SelfSendOnce(t) => t,
        NotifyCopyin::ExternalSendOnce(_) => 0,
    };

    let fail_notify = || match notify_copyin {
        NotifyCopyin::None => {}
        NotifyCopyin::LocalReceive(t)
        | NotifyCopyin::LocalAlias(t)
        | NotifyCopyin::SelfSendOnce(t) => {
            let _ = enqueue_kernel_notification(process, t, 71, None);
        }
        NotifyCopyin::ExternalSendOnce(n) => {
            let _ = process.mach_hub.drop_external_send_once(process, n);
        }
    };

    if target_name == 0 {
        fail_notify();
        return Err(KernReturn::InvalidArgument.code());
    }

    let is_already_dead = target_name == u32::MAX
        || process.ports.port_type(target_name) == Ok(1 << 20);
    if is_already_dead {
        if msgid == 72 {
            if notify_name != 0 {
                fail_notify();
                return Err(KernReturn::InvalidArgument.code());
            }
            return Ok(0);
        }
        if msgid == 66 {
            if notify_name != 0 {
                if target_name != u32::MAX {
                    let _ = process.ports.modify_dead_name_refs(target_name, 1);
                }
                if matches!(notify_copyin, NotifyCopyin::ExternalSendOnce(n) if n != 0) {
                    let _ = process.mach_hub.drop_external_send_once(process, notify_name);
                } else {
                    let _ = enqueue_kernel_notification(process, notify_target, 72, Some(target_name));
                }
            }
            return Ok(0);
        }
    }

    let store_notify = match notify_copyin {
        NotifyCopyin::None => 0,
        NotifyCopyin::LocalReceive(n)
        | NotifyCopyin::LocalAlias(n)
        | NotifyCopyin::SelfSendOnce(n) => n,
        NotifyCopyin::ExternalSendOnce(n) => n,
    };
    let store_poly = if matches!(
        notify_copyin,
        NotifyCopyin::LocalAlias(_) | NotifyCopyin::SelfSendOnce(_)
    ) {
        PortDisposition::MakeSendOnce as u32
    } else {
        notify_poly
    };

    let (swap_notify, swap_poly) = if msgid == 66 && sync != 0 && notify_name != 0 {
        (0, store_poly)
    } else {
        (store_notify, store_poly)
    };

    let mut previous = match process
        .ports
        .request_notification(target_name, msgid, swap_notify, swap_poly)
    {
        Ok(prev) => prev,
        Err(err) => {
            fail_notify();
            return Err(err);
        }
    };

    if msgid == 70 && swap_notify != 0 {
        process.mach_hub.check_no_senders(process, target_name, sync);
    } else if msgid == 69 {
        if let Some(hub_prev) = process.mach_hub.set_port_destroyed_notify(
            process,
            target_name,
            swap_notify,
            previous == 0,
        ) {
            previous = hub_prev;
        }
    } else if msgid == 66 && sync != 0 && notify_name != 0 {
        let _ = enqueue_kernel_notification(process, notify_target, 66, Some(target_name));
    }

    if previous != 0 && previous != u32::MAX && process.ports.has_receive(previous) {
        previous = process.ports.make_send_once(previous).unwrap_or(0);
    }
    Ok(previous)
}
