use super::*;
use super::receive_sources::{deliver_vpm_message_bytes, encode_trailer, requested_trailer};

pub(in crate::darwin) fn local_message_waiting(process: &Process, port: u32) -> bool {
    let direct = process.ports.has_receive(port);
    let port_set = process.ports.has_port_set(port);
    if !direct && !port_set {
        return false;
    }
    process
        .xpc
        .with(|buffers| {
            (0..buffers.local_message_count).any(|index| {
                let member = buffers.local_message_at(index).port;
                (direct && member == port)
                    || (port_set && process.ports.port_set_contains(port, member))
            })
        })
        .unwrap_or(false)
}

/// Complete EVFILT_MACHPORT using the same local FIFO as mach_msg.
/// XNU ipc_pset.c:filt_machportprocess returns a receive result in fflags,
/// never the registration's MACH_RCV_* options. When the knote specifies no
/// receive buffer (ext[0]==0 && ext[1]==0) and the workqueue supplies a stack
/// data region (`data_bottom`, `data_size`), carve the message from the top of
/// that region (XNU KEVENT_FLAG_STACK_DATA) and report its address in ext[0].
pub(in crate::darwin) fn complete_machport_event_with_data(
    process: &Process,
    event: &mut [u8; 72],
    data_bottom: u64,
    data_size: u64,
    mut data_left: Option<&mut u64>,
) -> bool {
    let ident = u64::from_le_bytes(event[0..8].try_into().unwrap()) as u32;
    let options = u32::from_le_bytes(event[24..28].try_into().unwrap());
    let reg_address = u64::from_le_bytes(event[40..48].try_into().unwrap());
    let reg_capacity = u64::from_le_bytes(event[48..56].try_into().unwrap());
    let use_stack_data =
        reg_address == 0 && reg_capacity == 0 && data_bottom != 0 && data_size > 0;
    let effective_options = if use_stack_data {
        options | 0x4 | 0x8 // MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY (XNU ipc_pset.c:1087)
    } else {
        options
    };
    let local_delivered = process
        .xpc
        .with(|buffers| {
            let Some(index) = (0..buffers.local_message_count).find(|i| {
                let member = buffers.local_message_at(*i).port;
                member == ident || process.ports.port_set_contains(ident, member)
            }) else {
                return false;
            };
            let message = buffers.local_message_at_mut(index);
            if options & 2 == 0 {
                // XNU ipc_pset.c:filt_machportprocess: readiness-only EVFILT_MACHPORT
                // (e.g. launchd's MACH_RCV_SYNC_PEEK = 0x8000 without MACH_RCV_MSG = 0x2)
                // reports the ready member port in `data` and MUST clear `fflags` to 0
                // (leaving registration kn_sfflags=0x8000 in fflags trips libdispatch
                // `_dispatch_kev_mach_msg_recv` brk #1).
                event[24..28].fill(0);
                event[32..40].copy_from_slice(&u64::from(message.port).to_le_bytes());
                event[64..72].fill(0);
                return true;
            }
            let length = message.length;
            let trailer = requested_trailer(u64::from(effective_options));
            let mut result = RCV_TOO_LARGE;
            let mut received = false;
            let mut target_address = reg_address;
            if let Some(trailer) = trailer {
                let needed = length + trailer + message.auxiliary_length;
                let (addr, cap) = if use_stack_data {
                    if (needed as u64) <= data_size {
                        let dst = (data_bottom + data_size - needed as u64) & !7u64;
                        if dst >= data_bottom {
                            (dst, needed as u64)
                        } else {
                            (0, 0)
                        }
                    } else {
                        (0, 0)
                    }
                } else {
                    (reg_address, reg_capacity)
                };
                if addr != 0 && cap >= needed as u64 {
                    target_address = addr;
                    message.bytes[12..16].copy_from_slice(&message.port.to_le_bytes());
                    encode_trailer(process, &mut message.bytes, length, trailer, message.sender);
                    result = RCV_INVALID_DATA;
                    if let Some(write) = process.copy_out {
                        let body_ok = unsafe {
                            write(
                                process.host_context,
                                addr,
                                message.bytes.as_ptr(),
                                length + trailer,
                            )
                        } == 0;
                        let aux_ok = message.auxiliary_length == 0
                            || (body_ok
                                && unsafe {
                                    write(
                                        process.host_context,
                                        addr + (length + trailer) as u64,
                                        message.auxiliary.as_ptr(),
                                        message.auxiliary_length,
                                    )
                                } == 0);
                        if body_ok && aux_ok {
                            result = 0;
                            received = true;
                        }
                    }
                }
            } else {
                result = RCV_INVALID_DATA;
            }
            let size = if received {
                length + trailer.unwrap()
            } else if result == RCV_TOO_LARGE {
                length
            } else {
                0
            };
            let port = if result == RCV_TOO_LARGE && effective_options & 8 != 0 {
                message.port
            } else {
                0
            };
            if use_stack_data {
                if received {
                    event[40..48].copy_from_slice(&target_address.to_le_bytes());
                    if let Some(left) = data_left.as_deref_mut() {
                        *left = target_address - data_bottom;
                    }
                } else {
                    event[40..48].fill(0);
                }
            }
            event[24..28].copy_from_slice(&result.to_le_bytes());
            event[32..40].copy_from_slice(&u64::from(port).to_le_bytes());
            event[48..56].copy_from_slice(&(size as u64).to_le_bytes());
            event[56..64].fill(0); // No message QoS override in the local FIFO.
            event[64..72].copy_from_slice(&(message.auxiliary_length as u64).to_le_bytes());
            // XNU consumes a dequeued message even when copyout fails. A
            // too-small buffer is a peek and must leave it queued for retry.
            if received || result == RCV_INVALID_DATA {
                buffers.remove_local_message(index);
                process
                    .workqueue
                    .dispatch_manager_message_consumed(buffers.local_message_count == 0);
            }
            true
        })
        .unwrap_or(false);
    if local_delivered {
        return true;
    }
    complete_vpm_machport_event_with_data(process, event, data_bottom, data_size, data_left)
}

fn complete_vpm_machport_event_with_data(
    process: &Process,
    event: &mut [u8; 72],
    data_bottom: u64,
    data_size: u64,
    data_left: Option<&mut u64>,
) -> bool {
    let ident = u64::from_le_bytes(event[0..8].try_into().unwrap()) as u32;
    let options = u32::from_le_bytes(event[24..28].try_into().unwrap());
    let reg_address = u64::from_le_bytes(event[40..48].try_into().unwrap());
    let reg_capacity = u64::from_le_bytes(event[48..56].try_into().unwrap());
    let use_stack_data =
        reg_address == 0 && reg_capacity == 0 && data_bottom != 0 && data_size > 0;
    let effective_options = if use_stack_data {
        options | 0x4 | 0x8 // MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY (XNU ipc_pset.c:1087)
    } else {
        options
    };

    if options & 2 == 0 {
        let Some((dest_port, _, _)) = process.vpm_inbox.peek_matching(&process.ports, ident) else {
            return false;
        };
        if process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] pid=1 kevent peek ident={ident:#x} dest={dest_port:#x}");
        }
        event[24..28].fill(0);
        event[32..40].copy_from_slice(&u64::from(dest_port).to_le_bytes());
        event[64..72].fill(0);
        return true;
    }

    let Some(mut msg) = process.vpm_inbox.pop_matching(&process.ports, ident) else {
        return false;
    };
    let length = msg.bytes.len();
    let aux_len = msg.auxiliary.len();
    let trace_pid1 = process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some();
    let trace_from_pid = if trace_pid1 { msg.sender_pid } else { 0 };
    let trace_msg_id = if trace_pid1 { word(&msg.bytes, 20).unwrap_or(0) } else { 0 };
    let trace_loc = if trace_pid1 { word(&msg.bytes, 12).unwrap_or(0) } else { 0 };
    let trailer = requested_trailer(u64::from(effective_options));
    let mut result = RCV_TOO_LARGE;
    let mut received = false;
    let mut target_address = reg_address;
    let mut effective_cap = reg_capacity;

    if let Some(trailer) = trailer {
        let needed = length + trailer + aux_len;
        let (addr, cap) = if use_stack_data {
            if (needed as u64) <= data_size {
                let dst = (data_bottom + data_size - needed as u64) & !7u64;
                if dst >= data_bottom {
                    (dst, needed as u64)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            }
        } else {
            (reg_address, reg_capacity)
        };
        effective_cap = cap;
        if addr != 0 && cap >= needed as u64 {
            target_address = addr;
            if let Some(write) = process.copy_out {
                match deliver_vpm_message_bytes(process, write, addr, &mut msg, trailer) {
                    Ok(()) => {
                        let aux_ok = aux_len == 0
                            || unsafe {
                                write(
                                    process.host_context,
                                    addr + (length + trailer) as u64,
                                    msg.auxiliary.as_ptr(),
                                    aux_len,
                                )
                            } == 0;
                        if aux_ok {
                            result = 0;
                            received = true;
                        } else {
                            result = RCV_INVALID_DATA;
                        }
                    }
                    Err(err) => result = err,
                }
            } else {
                result = RCV_INVALID_DATA;
            }
        }
    } else {
        result = RCV_INVALID_DATA;
    }

    let size = if received {
        length + trailer.unwrap()
    } else if result == RCV_TOO_LARGE {
        length
    } else {
        0
    };
    let port = if result == RCV_TOO_LARGE && effective_options & 8 != 0 {
        msg.dest_port
    } else {
        0
    };
    let msg_id = word(&msg.bytes, 20).unwrap_or(0);
    let msg_dest = msg.dest_port;
    if result == RCV_TOO_LARGE {
        // Peek failed due to insufficient buffer: leave message at front for retry.
        process.vpm_inbox.push_front(msg);
    }
    if trace_pid1 {
        eprintln!(
            "[xpc] pid=1 kevent deliver ident={ident:#x} dest={msg_dest:#x} from_pid={trace_from_pid} loc={trace_loc:#x} msg_id={trace_msg_id:#x} len={length} trailer={trailer:?} cap={effective_cap} result={result:#x} recv={received}"
        );
        if trace_msg_id == 0x4000_0388 && std::env::var_os("HM_TRACE_AFTER_388").is_some() {
            PID1_DELIVER_TRACE_LEFT.store(80, Ordering::Release);
        }
    }
    const LOG_VPM_IPC: bool = false;
    static VPM_RX_KEVENT_LOGS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    if LOG_VPM_IPC && VPM_RX_KEVENT_LOGS.fetch_add(1, Ordering::Relaxed) < 64 {
        console_line(
            process,
            format_args!(
                "VPM rx kevent: pid={} ident=0x{:x} dest=0x{:x} id=0x{:x} len={} cap={} stack={} addr=0x{:x} res=0x{:x}",
                process.pid, ident, msg_dest, msg_id, length, effective_cap, use_stack_data as u8, target_address, result
            ),
        );
    }
    if use_stack_data {
        if received {
            event[40..48].copy_from_slice(&target_address.to_le_bytes());
            if let Some(left) = data_left {
                *left = target_address - data_bottom;
            }
        } else {
            event[40..48].fill(0);
        }
    }
    event[24..28].copy_from_slice(&result.to_le_bytes());
    event[32..40].copy_from_slice(&u64::from(port).to_le_bytes());
    event[48..56].copy_from_slice(&(size as u64).to_le_bytes());
    event[56..64].fill(0);
    event[64..72].copy_from_slice(&(aux_len as u64).to_le_bytes());
    true
}
