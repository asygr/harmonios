use super::*;

pub(super) fn send_vector(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let nsend = (a[2] >> 32) as usize;
    if a[1] & MACH64_MSG_VECTOR == 0
        || a[1] & MACH64_SEND_MQ_CALL == 0
        || a[1] & MACH_SEND_MSG == 0
        || !(1..=2).contains(&nsend)
    {
        return None;
    }
    let read = process.copy_in?;
    let mut vectors = [0u8; 48];
    if unsafe {
        read(
            process.host_context,
            a[0],
            vectors.as_mut_ptr(),
            nsend * 24,
        )
    } != 0
    {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    let mut message = [0u8; 24];
    let mut auxiliary = [0u8; 128];
    let mut auxiliary_size = 0;
    for index in 0..nsend {
        let at = index * 24;
        let data = quad(&vectors, at);
        let send_size = word(&vectors, at + 16) as usize;
        let max_vec_size = if index == 0 { 1_048_576 } else { 4096 };
        if send_size > max_vec_size || (send_size != 0 && data == 0) {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
        if index == 1 && send_size != 0 {
            // libdispatch starts attaching tracing activity after the first
            // activity-ID allocation. This is an independent opaque auxiliary
            // vector, not part of the XPC dictionary or a port descriptor.
            // Bound it to libsyscall's 128-byte auxiliary limit and validate
            // its header without placing a large buffer on the trap stack.
            auxiliary_size = send_size;
            if !(8..=auxiliary.len()).contains(&send_size)
                || unsafe {
                    read(
                        process.host_context,
                        data,
                        auxiliary.as_mut_ptr(),
                        send_size,
                    )
                } != 0
                || word(&auxiliary, 0) as usize != send_size
                || word(&auxiliary, 4) != 0
            {
                return Some(MachMsgReturn::SendInvalidData.code());
            }
        }
        if index == 0
            && (send_size < message.len()
                || unsafe {
                    read(
                        process.host_context,
                        data,
                        message.as_mut_ptr(),
                        message.len(),
                    )
                } != 0)
        {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
    }
    let vec_send_size = word(&vectors, 16);
    let raw_msg_size = word(&message, 4);
    let message_size = if raw_msg_size == 0 {
        vec_send_size
    } else {
        raw_msg_size
    };
    let remote = word(&message, 8);
    let local = word(&message, 12);
    let voucher = word(&message, 16);
    let id = word(&message, 20);
    let is_move_send_once =
        PortDisposition::from_raw(word(&message, 0) & 255) == Some(PortDisposition::MoveSendOnce);
    if message_size < 24
        || u64::from(message_size) > vec_send_size as u64
        || message_size != vec_send_size
        || remote != a[3] as u32
        || local != (a[3] >> 32) as u32
        || voucher != a[4] as u32
        || id != (a[4] >> 32) as u32
        || (!process.ports.has_send(remote)
            && !process.ports.has_receive(remote)
            && !(is_move_send_once
                && (process.ports.send_once_target(remote).is_some()
                    || process.mach_hub.is_remote_port(process.pid, remote))))
    {
        if id == 0x7730_3074 || id == 0x7749_4e74 {
            crate::darwin::xpc::console_line(
                process,
                format_args!(
                    "SimSendFail(vec-hdr): pid={} id=0x{id:x} remote=0x{remote:x} a3lo=0x{:x} local=0x{local:x} a3hi=0x{:x} msz={message_size} vsz={vec_send_size} hasS={} hasR={} ptype={:?}",
                    process.pid,
                    a[3] as u32,
                    (a[3] >> 32) as u32,
                    u8::from(process.ports.has_send(remote)),
                    u8::from(process.ports.has_receive(remote)),
                    process.ports.port_type(remote)
                ),
            );
        }
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let send_result = if let Some(routed) = process.mach_hub.try_route_send(
        process,
        quad(&vectors, 0),
        message_size as usize,
        &auxiliary[..auxiliary_size],
    ) {
        Some(routed)
    } else if is_move_send_once {
        Some(crate::darwin::xpc::send_local_unrouted_with_auxiliary(
            process,
            frame,
            quad(&vectors, 0),
            message_size as usize,
            &auxiliary[..auxiliary_size],
        ))
    } else {
        let mut send_frame = TrapFrame {
            number: frame.number,
            arguments: frame.arguments,
            ..Default::default()
        };
        send_frame.arguments[2] =
            (u64::from(message_size) << 32) | u64::from(word(&message, 0));
        send_frame.arguments[3] = (u64::from(local) << 32) | u64::from(remote);
        send_frame.arguments[4] = (u64::from(id) << 32) | u64::from(voucher);
        let sent = crate::darwin::xpc::send_unrouted(
            process,
            &send_frame,
            quad(&vectors, 0),
            message_size as usize,
        );
        if sent.is_some() || !process.ports.has_receive(remote) {
            sent
        } else {
            // Keep the opaque activity payload with the ordinary FIFO message.
            // A RunLoop wakeup can carry the same auxiliary vector as an XPC send.
            Some(crate::darwin::xpc::send_local_unrouted_with_auxiliary(
                process,
                frame,
                quad(&vectors, 0),
                message_size as usize,
                &auxiliary[..auxiliary_size],
            ))
        }
    };
    if a[1] & MACH_RCV_MSG == 0 {
        return send_result;
    }
    let status = send_result?;
    if status != MachMsgReturn::Success.code() {
        return Some(status);
    }
    let mut receive = TrapFrame {
        number: frame.number,
        arguments: frame.arguments,
        ..Default::default()
    };
    receive.arguments[1] &= !MACH_SEND_MSG;
    crate::darwin::xpc::receive(process, &receive).or(Some(
        if process.ports.has_receive((a[5] >> 32) as u32)
            || process.ports.has_port_set((a[5] >> 32) as u32)
        {
            MachMsgReturn::RcvTimedOut.code()
        } else {
            MachMsgReturn::RcvInvalidName.code()
        },
    ))
}
