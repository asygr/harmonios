use super::*;

/// Handle the legacy `mach_msg` (-31) ABI used by CFRunLoop/libdispatch.
/// Send-only wakeups enter the same local FIFO as mach_msg2, while receives are
/// translated to the existing -47 layout without changing their destination.
pub(in crate::darwin) fn message(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if a[1] & MACH_SEND_MSG != 0 {
        let message_size = a[2] as usize;
        if message_size < 24 {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
        let Some(read) = process.copy_in else {
            return Some(MachMsgReturn::SendInvalidData.code());
        };
        let mut header = [0u8; 24];
        if unsafe {
            read(
                process.host_context,
                a[0],
                header.as_mut_ptr(),
                header.len(),
            )
        } != 0
        {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
        let remote_port = word(&header, 8);
        let local_port = word(&header, 12);
        let voucher_port = word(&header, 16);
        let msg_id = word(&header, 20);
        // Synchronous send+receive targeting a kernel identity/service port via
        // legacy mach_msg (-31): translate directly into the mach_msg2 MIG path.
        if a[1] & (MACH_SEND_MSG | MACH_RCV_MSG) == (MACH_SEND_MSG | MACH_RCV_MSG)
            && process.mig.dispatch_target_matches(remote_port, msg_id)
        {
            let mut mig_frame = TrapFrame {
                number: Syscall::MachMsg2 as i64,
                arguments: [
                    a[0],
                    0x2_0000_0003,
                    ((message_size as u64) << 32) | u64::from(word(&header, 0)),
                    (u64::from(local_port) << 32) | u64::from(remote_port),
                    (u64::from(msg_id) << 32) | u64::from(voucher_port),
                    (a[4] << 32) | (a[1] & 0x1_0000_0000),
                    a[3],
                    0,
                ],
                ..Default::default()
            };
            // Preserve MACH_RCV_NOTIFY/priority = 0 if legacy rcv_name matches local_port.
            mig_frame.arguments[5] = u64::from(a[4] as u32) << 32;
            if let Some(res) = message2(process, &mig_frame) {
                return Some(res);
            }
        }
        let mut send_frame = TrapFrame {
            number: frame.number,
            arguments: frame.arguments,
            ..Default::default()
        };
        send_frame.arguments[2] = ((message_size as u64) << 32) | u64::from(word(&header, 0));
        send_frame.arguments[3] = (u64::from(local_port) << 32) | u64::from(remote_port);
        send_frame.arguments[4] = (u64::from(msg_id) << 32) | u64::from(voucher_port);
        if let Some(routed) = process
            .mach_hub
            .try_route_send(process, a[0], message_size, &[])
        {
            if routed != MachMsgReturn::Success.code() || a[1] & MACH_RCV_MSG == 0 {
                return Some(routed);
            }
        } else {
            if PortDisposition::from_raw(word(&header, 0) & 255) == Some(PortDisposition::MoveSendOnce)
                && a[1] & MACH_RCV_MSG == 0
            {
                return Some(crate::darwin::xpc::send_local_unrouted(
                    process,
                    &send_frame,
                    a[0],
                    message_size,
                ));
            }
            let sent = crate::darwin::xpc::send_unrouted(process, &send_frame, a[0], message_size);
            if sent.is_some() || !process.ports.has_receive(send_frame.arguments[3] as u32) {
                return sent;
            }
            let local = crate::darwin::xpc::send_local_unrouted(process, &send_frame, a[0], message_size);
            if local != MachMsgReturn::Success.code() {
                return Some(local);
            }
            if a[1] & MACH_RCV_MSG == 0 {
                return Some(MachMsgReturn::Success.code());
            }
        }
    }
    if a[1] & MACH_RCV_MSG != 0 {
        let mut receive = TrapFrame {
            number: Syscall::MachMsg2 as i64,
            arguments: frame.arguments,
            ..Default::default()
        };
        receive.arguments[1] &= !MACH_SEND_MSG;
        receive.arguments[2] = 0;
        receive.arguments[4] = 0;
        receive.arguments[5] = a[4] << 32;
        receive.arguments[6] = a[3];
        receive.arguments[7] = a[5];
        let result = crate::darwin::xpc::receive(process, &receive);
        if result.is_some() {
            return result;
        }
        let receive_name = a[4] as u32;
        return Some(
            if receive_name != 0
                && (process.ports.has_receive(receive_name)
                    || process.ports.has_port_set(receive_name))
            {
                MachMsgReturn::RcvTimedOut.code()
            } else {
                MachMsgReturn::RcvInvalidName.code()
            },
        );
    }
    None
}
