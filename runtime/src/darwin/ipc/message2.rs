use super::*;

pub(in crate::darwin) fn message2(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if let Some(result) = crate::darwin::xpc::receive(process, frame) {
        return Some(result);
    }
    if let Some(result) = crate::darwin::iokit_sim::message2(process, frame) {
        return Some(result);
    }
    if let Some(result) = vector::send_vector(process, frame) {
        return Some(result);
    }
    // mach_msg2 packs send_size (low 32) and rcv_size (high 32) into a[2].
    // Some legacy callers place the size in the high half instead; accept the
    // first plausible value so both ABIs reach the local FIFO.
    let hi = (a[2] >> 32) as usize;
    let lo = (a[2] & 0xffff_ffff) as usize;
    let max_inline = 1_048_576;
    let request_size = if (24..=max_inline).contains(&hi) {
        hi
    } else {
        lo
    };
    let tried_hub_route = a[1] & MACH_SEND_MSG != 0
        && (a[1] & MACH64_SEND_KOBJECT_CALL == 0)
        && (24..=max_inline).contains(&request_size);
    if tried_hub_route {
        let header_override =
            if a[1] & MACH64_MSG_VECTOR == 0 && (a[2] >> 32) >= 24 && (a[3] as u32) != 0 {
                Some([
                    a[2] as u32,
                    request_size as u32,
                    a[3] as u32,
                    (a[3] >> 32) as u32,
                    a[4] as u32,
                    (a[4] >> 32) as u32,
                ])
            } else {
                None
            };
        if let Some(routed) = process
            .mach_hub
            .try_route_send_with_header(process, a[0], request_size, &[], header_override)
        {
            if routed != MachMsgReturn::Success.code() || a[1] & MACH_RCV_MSG == 0 {
                return Some(routed);
            }
            let mut receive = TrapFrame {
                number: frame.number,
                arguments: frame.arguments,
                ..Default::default()
            };
            receive.arguments[1] &= !MACH_SEND_MSG;
            receive.arguments[2] = 0;
            return crate::darwin::xpc::receive(process, &receive).or(Some(
                if process.ports.has_receive((a[5] >> 32) as u32) {
                    MachMsgReturn::RcvTimedOut.code()
                } else {
                    MachMsgReturn::RcvInvalidName.code()
                },
            ));
        }
    }
    if a[1] & MACH_SEND_MSG != 0 && a[1] & MACH_RCV_MSG == 0 && (24..=4096).contains(&request_size)
    {
        if let Some(read) = process.copy_in {
            let mut header = [0u8; 24];
            if unsafe {
                read(
                    process.host_context,
                    a[0],
                    header.as_mut_ptr(),
                    header.len(),
                )
            } == 0
                && PortDisposition::from_raw(word(&header, 0) & 255)
                    == Some(PortDisposition::MoveSendOnce)
            {
                return Some(if tried_hub_route {
                    crate::darwin::xpc::send_local_unrouted(process, frame, a[0], request_size)
                } else {
                    crate::darwin::xpc::send_local(process, frame, a[0], request_size)
                });
            }
        }
    }
    // libdispatch uses the mach_msg2 message-queue fast path for local
    // send-only notifications. Compatibility services keep their handlers;
    // process-owned receive destinations use the real local FIFO below.
    if a[1] & MACH64_SEND_MQ_CALL != 0 {
        if a[1] & MACH_SEND_MSG == 0 {
            if a[1] & MACH_RCV_MSG == 0 {
                return None;
            }
            // Scalar and vector receive-only calls both use a5's high half as
            // the receive name. No queued local/XPC reply was available.
            let receive = (a[5] >> 32) as u32;
            return Some(
                if receive != 0
                    && (process.ports.has_receive(receive) || process.ports.has_port_set(receive))
                {
                    MachMsgReturn::RcvTimedOut.code()
                } else {
                    MachMsgReturn::RcvInvalidName.code()
                },
            );
        }
        if request_size < 24 {
            return None;
        }
        // mach_msg2 packs the receive name (or 0 for send-only) in a[3]; the
        // actual destination lives in the message header. Read it there so the
        // check works for both send-only and combined traps.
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
        let remote = word(&header, 8);
        // The message header's own msgh_size (offset 4) is authoritative; a[2]'s
        // size packing varies between legacy and mach_msg2 callers.
        let msg_size = word(&header, 4) as usize;
        let body_size = if (24..=1_048_576).contains(&msg_size) {
            msg_size
        } else {
            request_size
        };
        // XNU lets a task send to its own receive right (the runloop poke sends
        // a COPY_SEND message to the main queue port that the task itself owns).
        // Accept a local receive destination even without an explicit send ref.
        let dest_ok = process.ports.has_send(remote) || process.ports.has_receive(remote);
        if !dest_ok {
            let msg_id = word(&header, 20);
            if msg_id == 0x7730_3074 || msg_id == 0x7749_4e74 {
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "SimSendFail(mq-dest): pid={} id=0x{msg_id:x} remote=0x{remote:x} ptype={:?}",
                        process.pid,
                        process.ports.port_type(remote)
                    ),
                );
            }
            return Some(MachMsgReturn::SendInvalidDest.code());
        }
        if a[1] & MACH_RCV_MSG == 0 {
            let mut send_frame = TrapFrame {
                number: frame.number,
                arguments: frame.arguments,
                ..Default::default()
            };
            send_frame.arguments[2] = ((body_size as u64) << 32) | u64::from(word(&header, 0));
            send_frame.arguments[3] =
                (u64::from(word(&header, 12)) << 32) | u64::from(word(&header, 8));
            send_frame.arguments[4] =
                (u64::from(word(&header, 20)) << 32) | u64::from(word(&header, 16));
            let sent = if tried_hub_route {
                crate::darwin::xpc::send_unrouted(process, &send_frame, a[0], body_size)
            } else {
                crate::darwin::xpc::send(process, &send_frame, a[0], body_size)
            };
            if sent.is_some() || !process.ports.has_receive(remote) {
                return sent;
            }
            return Some(if tried_hub_route {
                crate::darwin::xpc::send_local_unrouted(process, frame, a[0], body_size)
            } else {
                crate::darwin::xpc::send_local(process, frame, a[0], body_size)
            });
        }
        if a[1] & MACH_RCV_MSG != 0 {
            let sent = if tried_hub_route {
                crate::darwin::xpc::send_unrouted(process, frame, a[0], request_size)
            } else {
                crate::darwin::xpc::send(process, frame, a[0], request_size)
            }
            .unwrap_or(MachMsgReturn::SendInvalidDest.code());
            if sent != MachMsgReturn::Success.code() {
                return Some(sent);
            }
            // A combined send-and-receive must block until its reply or a queued
            // message is delivered: the guest's workqueue/dispatch coordination
            // and general receives depend on this blocking wait (Content Matrix
            // B asserted in the workqueue manager when this was made
            // non-blocking; A's general receive needs it too). The blocking
            // receive waits until a reply or queued message arrives, matching the
            // synchronous semantics the guest expects.
            let mut receive = TrapFrame {
                number: frame.number,
                arguments: frame.arguments,
                ..Default::default()
            };
            receive.arguments[1] &= !MACH_SEND_MSG;
            receive.arguments[2] = 0;
            return crate::darwin::xpc::receive(process, &receive).or(Some(
                if process.ports.has_receive((a[5] >> 32) as u32) {
                    MachMsgReturn::RcvTimedOut.code()
                } else {
                    MachMsgReturn::RcvInvalidName.code()
                },
            ));
        }
        return Some(MachMsgReturn::Success.code());
    }
    // Scalar send-and-receive, kernel-object call, no voucher, descriptors,
    // timeout or receive priority. Other modes need their own state machine.
    // Receive-only operations cannot block the host signal/trap thread. Known
    // process ports currently have no queued reply, so report Darwin's real
    // MACH_RCV_TIMED_OUT and let the guest event loop continue.
    if a[1] & MACH_RCV_MSG != 0 && a[1] & MACH_SEND_MSG == 0 && a[2] == 0 {
        let receive = (a[5] >> 32) as u32;
        if receive != 0
            && (process.ports.has_receive(receive) || process.ports.has_port_set(receive))
        {
            return Some(MachMsgReturn::RcvTimedOut.code());
        }
    }
    let id = (a[4] >> 32) as u32;
    let task_port = IdentityPort::Task.raw();
    let host_port = IdentityPort::Host.raw();
    // The host bootstrap port is process-owned, but this compatibility kernel
    // does not yet register launchd services. XPC service lookup uses ids with
    // the 0x40000000 flag and an attached voucher. Report the destination as
    // unavailable so libxpc can take its normal optional-service fallback
    // instead of treating the Darwin trap itself as an implementation failure.
    let bootstrap_lookup = false;
    let max_mig_size = 4096;
    if !(24..=max_mig_size).contains(&request_size) || !request_size.is_multiple_of(4) {
        return None;
    }
    {
        let bits_low = a[2] as u32 & 0xffff;
        let remote_disp = bits_low & 0x1f;
        let local_disp = (bits_low >> 8) & 0x1f;
        let has_rcv = (a[1] & MACH_RCV_MSG) != 0;
        let remote_ok =
            PortDisposition::from_raw(remote_disp).is_some_and(PortDisposition::is_send_right);
        let local_ok = match local_disp {
            0 => !has_rcv,
            raw => PortDisposition::from_raw(raw) == Some(PortDisposition::MakeSendOnce),
        };
        if (a[1] & MACH_SEND_MSG) == 0
            || (a[1] & (MACH64_MSG_VECTOR | MACH64_SEND_MQ_CALL)) != 0
            || !remote_ok
            || !local_ok
            || a[5] as u32 > 64
        {
            return None;
        }
    }
    let remote = a[3] as u32;
    let local = (a[3] >> 32) as u32;
    let known_clock = process
        .clock_port
        .load(std::sync::atomic::Ordering::Acquire);
    let known_io_main = process
        .io_main_port
        .load(std::sync::atomic::Ordering::Acquire);
    let known_io_registry = process
        .io_registry_port
        .load(std::sync::atomic::Ordering::Acquire);
    let known_io_display = process
        .io_display_service_port
        .load(std::sync::atomic::Ordering::Acquire);
    let deferred_reclamation =
        remote == task_port && id == MiscMachRoutine::DeferredReclamationBufferInit.raw();
    let valid_destination = (remote == host_port && HostRoutine::from_raw(id).is_some())
        || (remote == task_port
            && (MachPortRoutine::from_raw(id).is_some()
                || TaskRoutine::from_raw(id).is_some()
                || MachVmRoutine::from_raw(id).is_some()
                || VmMapRoutine::from_raw(id).is_some()))
        || (TaskRoutine::from_raw(id).is_some()
            && process.mach_hub.pid_for_task_port(process.pid, remote).is_some())
        || (MemoryEntryRoutine::from_raw(id).is_some()
            && process.mach_hub.lookup_memory_entry(process.pid, remote).is_some())
        || (MachVoucherRoutine::from_raw(id).is_some() && process.ports.has_send(remote))
        || (ThreadActRoutine::from_raw(id) == Some(ThreadActRoutine::Terminate)
            && process.thread_objects.contains(remote))
        || (TaskRoutine::from_raw(id) == Some(TaskRoutine::IdentityTokenGetTaskPort)
            && process.ports.has_receive(remote))
        || (ThreadActRoutine::from_raw(id)
            .is_some_and(|r| r != ThreadActRoutine::Terminate)
            && (process.thread_objects.contains(remote) || process.is_known_thread_port(remote)))
        || (ClockRoutine::from_raw(id).is_some() && known_clock != 0 && remote == known_clock)
        || (IOKitRoutine::from_raw(id).is_some()
            && ((known_io_main != 0 && remote == known_io_main)
                || (known_io_registry != 0 && remote == known_io_registry)
                || (known_io_display != 0 && remote == known_io_display)
                || process
                    .ports
                    .kobject(remote)
                    .is_ok_and(|(ktype, _)| ktype == 28 || ktype == 29)))
        || deferred_reclamation
        || bootstrap_lookup;
    let sim_kobject_fallback = (a[1] & MACH64_SEND_KOBJECT_CALL) != 0
        || matches!(
            remote,
            x if x == host_port
                || x == task_port
                || x == IdentityPort::Thread.raw()
                || (known_clock != 0 && x == known_clock)
                || process.thread_objects.contains(x)
                || process.is_known_thread_port(x)
                || process.mach_hub.pid_for_task_port(process.pid, x).is_some()
                || process.mach_hub.lookup_memory_entry(process.pid, x).is_some()
        );
    if !valid_destination && !sim_kobject_fallback {
        return if (a[1] & MACH_SEND_MSG) != 0 {
            Some(MachMsgReturn::SendInvalidDest.code())
        } else {
            None
        };
    }
    let (read, write) = (process.copy_in?, process.copy_out?);
    if matches!(
        TaskRoutine::from_raw(id),
        Some(
            TaskRoutine::Threads | TaskRoutine::SemaphoreCreate | TaskRoutine::SemaphoreDestroy
        )
    ) && !process.ports.has_send(remote)
        && !process.ports.acquire_send(remote)
    {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    if IOKitRoutine::from_raw(id) == Some(IOKitRoutine::RegistryEntryFromPath)
        && known_io_main != 0
        && remote == known_io_main
        && process.ports.has_receive(remote)
        && !process.ports.has_send(remote)
        && !process.ports.acquire_send(remote)
    {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    if !process.ports.has_send(remote) {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let has_rcv = (a[1] & MACH_RCV_MSG) != 0;
    if has_rcv {
        let valid_local = local != 0
            && local == (a[5] >> 32) as u32
            && (process.ports.has_receive(local) || process.ports.is_reply(local));
        if !valid_local {
            return Some(MachMsgReturn::RcvInvalidName.code());
        }
    }
    let mut request = [0u8; 4096];
    if unsafe {
        read(
            process.host_context,
            a[0],
            request.as_mut_ptr(),
            request_size,
        )
    } != 0
    {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    if word(&request, 0) & 0x7fff_ffff != a[2] as u32 & 0x7fff_ffff
        || word(&request, 4) != request_size as u32
        || word(&request, 8) != remote
        || word(&request, 12) != local
        || word(&request, 20) != id
    {
        return Some(MachMsgReturn::SendInvalidHeader.code());
    }

    if bootstrap_lookup {
        let name_bytes = &request[24..request_size];
        let end = name_bytes
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name_bytes.len());
        let name = std::str::from_utf8(&name_bytes[..end]).unwrap_or("");
        let service_port = process.mach_hub.lookup_service(process, name).or_else(|| {
            let service = process.bootstrap_namespace.get_service_by_name(name);
            service
                .as_ref()
                .and_then(|service| service.bootstrap_port(process))
        });
        let success = service_port.is_some();
        let length = if success { 52 } else { 36 };
        if has_rcv && (frame.arguments[6] as u32) < length as u32 {
            if let Some(sp) = service_port {
                let _ = process.ports.deallocate(sp);
            }
            return Some(MachMsgReturn::RcvTooLarge.code());
        }
        let mut reply = [0u8; 72];
        write_value(&mut reply, 0, if success { 0x8000_1200 } else { 0x1200 });
        write_value(&mut reply, 4, length as u32);
        write_value(&mut reply, 12, local);
        write_value(&mut reply, 20, id + 100);
        if let Some(sp) = service_port {
            if !has_rcv {
                let _ = process.ports.deallocate(sp);
                return Some(MachMsgReturn::Success.code());
            }
            write_value(&mut reply, 24, 1);
            MigEncoder::write_port_descriptor(
                &mut reply,
                28,
                sp,
                PortDisposition::MoveSend,
            );
            reply[40..48].copy_from_slice(&NDR);
            write_value(&mut reply, 48, KernReturn::Success.code());
        } else {
            if !has_rcv {
                return Some(MachMsgReturn::Success.code());
            }
            reply[24..32].copy_from_slice(&NDR);
            write_value(&mut reply, 32, BootstrapStatus::UnknownService.code());
        }
        return Some(unsafe { write(process.host_context, a[0], reply.as_ptr(), length) });
    }

    if deferred_reclamation {
        // Deferred reclamation is optional. Apple clients handle a real
        // KERN_NOT_SUPPORTED without creating a reply message.
        return Some(KernReturn::NotSupported.code());
    }

    let msg = crate::mig::MachMessage::parse(&request[..request_size])?;
    let mut one_way_frame;
    let dispatch_frame = if !has_rcv {
        one_way_frame = *frame;
        if (one_way_frame.arguments[6] as u32) < 512 {
            one_way_frame.arguments[6] = 512;
        }
        &one_way_frame
    } else {
        frame
    };
    enum ReplyStorage {
        Inline([u8; 72]),
        Heap(Vec<u8>),
    }
    impl ReplyStorage {
        fn as_mut_slice(&mut self, len: usize) -> &mut [u8] {
            match self {
                Self::Inline(buf) => &mut buf[..len],
                Self::Heap(vec) => &mut vec[..len],
            }
        }
    }
    let (mut storage, reply_size, is_complex) =
        match process.mig.dispatch(process, dispatch_frame, &msg) {
            Some(crate::mig::MigReply::Status(err)) => {
                return Some(if !has_rcv && err == KernReturn::Success.code() {
                    MachMsgReturn::Success.code()
                } else {
                    err
                });
            }
            Some(crate::mig::MigReply::Buffer {
                bytes,
                size,
                complex,
            }) => (ReplyStorage::Inline(bytes), size as u32, complex),
            Some(crate::mig::MigReply::LargeBuffer { bytes, complex }) => {
                let size = bytes.len() as u32;
                (ReplyStorage::Heap(bytes), size, complex)
            }
            None => {
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "[sim-mig-miss] pid={} remote=0x{:x} id={}",
                        process.pid, remote, id
                    ),
                );
                if !has_rcv {
                    return Some(MachMsgReturn::Success.code());
                }
                if (frame.arguments[6] as u32) < 36 {
                    return Some(MachMsgReturn::RcvTooLarge.code());
                }
                let mut buf = [0u8; 72];
                buf[24..32].copy_from_slice(&NDR);
                write_value(&mut buf, 32, MigReturn::BadId.code());
                (ReplyStorage::Inline(buf), 36, false)
            }
        };
    if !has_rcv {
        return Some(MachMsgReturn::Success.code());
    }
    let reply = storage.as_mut_slice(reply_size as usize);
    let rollback_mig_reply_rights = |reply: &[u8]| {
        if is_complex {
            if MachPortRoutine::from_raw(id) == Some(MachPortRoutine::ExtractRight) {
                let port = word(reply, 28);
                let disp = (word(reply, 36) >> 16) & 0xff;
                if PortDisposition::from_raw(disp) == Some(PortDisposition::MoveSendOnce) {
                    process.ports.discard_send_once(port);
                } else {
                    process.ports.deallocate(port);
                }
            }
            if ThreadActRoutine::from_raw(id) == Some(ThreadActRoutine::GetSpecialPort) {
                process.ports.deallocate(word(reply, 28));
            }
            match TaskRoutine::from_raw(id) {
                Some(TaskRoutine::SemaphoreCreate) => {
                    process.semaphores.abandon(process, word(reply, 28));
                }
                Some(TaskRoutine::ThreadCreate | TaskRoutine::ThreadCreateRunning) => {
                    process.thread_objects.abandon(process, word(reply, 28));
                }
                Some(TaskRoutine::CreateIdentityToken) => {
                    process.ports.discard_unpublished(word(reply, 28));
                }
                Some(TaskRoutine::IdentityTokenGetTaskPort) => {
                    process.ports.deallocate(task_port);
                }
                Some(TaskRoutine::GetSpecialPort) => {
                    let port = word(reply, 28);
                    if port == task_port || port == host_port {
                        process.ports.deallocate(port);
                    }
                }
                _ => {}
            }
        } else if matches!(
            MachPortRoutine::from_raw(id),
            Some(MachPortRoutine::Allocate | MachPortRoutine::Construct)
        ) && reply_size >= 40
            && word(reply, 32) == KernReturn::Success.code()
        {
            process.ports.discard_unpublished(word(reply, 36));
        }
    };
    if (frame.arguments[6] as u32) < reply_size {
        rollback_mig_reply_rights(reply);
        return Some(MachMsgReturn::RcvTooLarge.code());
    }
    let reply_bits = if is_complex { 0x8000_1200 } else { 0x1200 };
    for (i, value) in [reply_bits, reply_size, 0, local, 0, id + 100]
        .into_iter()
        .enumerate()
    {
        write_value(reply, i * 4, value);
    }
    // COPY_SEND preserves the host send reference. MAKE_SEND_ONCE supplies a
    // single kernel reply and is consumed by this synchronous delivery; it does
    // not create a lasting user send right on the reply port.
    if unsafe {
        write(
            process.host_context,
            a[0],
            reply.as_ptr(),
            reply_size as usize,
        )
    } != 0
    {
        rollback_mig_reply_rights(reply);
        Some(MachMsgReturn::RcvInvalidData.code())
    } else {
        if TaskRoutine::from_raw(id) == Some(TaskRoutine::ThreadCreateRunning)
            && is_complex
            && !process.thread_objects.publish(word(reply, 28))
        {
            return Some(MachMsgReturn::SendInvalidHeader.code());
        }
        Some(MachMsgReturn::Success.code())
    }
}
