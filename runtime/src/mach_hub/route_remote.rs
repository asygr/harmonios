//! Cross-host-process (`hub.sock`) Mach message send routing.

use super::relay::record_pending_svc_reply;
use super::state::{HubState, MachHub, PortBinding, TrackedHubGuard};
use super::{
    read_u32, write_u32, MACH_MSG_GUARDED_PORT_DESCRIPTOR, MACH_MSG_OOL_DESCRIPTOR,
    MACH_MSG_OOL_PORTS_DESCRIPTOR, MACH_MSG_OOL_VOLATILE_DESCRIPTOR, MACH_MSG_PORT_DESCRIPTOR,
    MACH_SEND_INVALID_DEST,
};
use crate::darwin::Process;
use std::collections::VecDeque;
use std::sync::Arc;

impl MachHub {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn route_remote_port_send(
        &self,
        mut state: TrackedHubGuard<'_, HubState>,
        transport: Arc<dyn crate::host::IpcTransport>,
        sender: &Process,
        target_pid: u32,
        service_name: String,
        remote_port: u32,
        remote_binding: PortBinding,
        orig_bits: u32,
        pre_msg_id: u32,
        pre_local_port: u32,
        pre_local_disp: u32,
        complex: bool,
        bytes: Vec<u8>,
        pre_ool_payloads: VecDeque<Vec<u8>>,
        sender_deallocs: Vec<(u64, u64)>,
    ) -> Option<u32> {
        // Break `backboardd` self-deadlock: during early startup, `BKSHIDServices`
        // inside `backboardd` looks up `com.apple.backboard.hid.services` before
        // `backboardd` itself has checked it in; sending `0x5b8d92` to launchd's
        // un-checked-in port stalls `backboardd` before it can check in
        // `com.apple.backboard.display.services` and `com.apple.backboard.hid.services`.
        if target_pid == 1
            && pre_msg_id == 0x4000_00cf
            && pre_local_port != 0
            && pre_local_disp != 0
            && Self::extract_bootstrap_lookup_name(&bytes, complex)
                .as_deref()
                == Some("com.apple.backboard.hid.services")
            && crate::darwin::vpm_proc::snapshot_pid(sender.pid)
                .is_some_and(|e| e.executable.ends_with("/backboardd"))
            && transport
                .lookup_service("svc_owner:com.apple.backboard.hid.services")
                .ok()
                .flatten()
                .is_none()
        {
            let mut reply_buf = [0u8; 512];
            let len = crate::xpc::XpcEncoder::build_bootstrap_lookup_error(
                &mut reply_buf,
                pre_local_port,
                sender.pid,
                1,
            );
            write_u32(&mut reply_buf, 20, 0x2000_0000);
            Self::consume_sender_send_once_locked(
                &mut state,
                sender,
                remote_port,
                remote_binding,
                orig_bits & 0x1f,
            );
            if Self::queue_parked_xpc_reply(
                sender,
                pre_local_port,
                reply_buf[..len].to_vec(),
                1,
            ) {
                drop(state);
                Self::dealloc_sender_ool(sender, &sender_deallocs);
                return Some(0);
            }
        }
        let (mut target_pid, mut service_name) = (target_pid, service_name);
        let chain_start = if let Some(hex) = service_name.strip_prefix("port:") {
            let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
            u32::from_str_radix(trimmed, 16)
                .ok()
                .map(|p| (target_pid, p, false))
        } else if let Some(rest) = service_name.strip_prefix("moved:") {
            rest.split_once(':').and_then(|(op, hex)| {
                let op_pid = op.parse::<u32>().ok()?;
                let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
                let op_port = u32::from_str_radix(trimmed, 16).ok()?;
                Some((op_pid, op_port, true))
            })
        } else {
            None
        };
        if let Some((start_pid, start_port, is_moved)) = chain_start {
            let mut cur_pid = start_pid;
            let mut cur_port = start_port;
            let mut hopped = false;
            for _ in 0..4 {
                let key = format!("port_owner:{cur_pid}:{cur_port:#x}");
                let Some((next_pid, next_val)) =
                    transport.lookup_service(&key).ok().flatten()
                else {
                    break;
                };
                let next_trimmed = next_val.strip_prefix("0x").unwrap_or(&next_val);
                let Ok(next_port) = u32::from_str_radix(next_trimmed, 16) else {
                    break;
                };
                if (next_pid, next_port) == (cur_pid, cur_port) {
                    break;
                }
                cur_pid = next_pid;
                cur_port = next_port;
                hopped = true;
            }
            if hopped
                || (!is_moved
                    && (cur_pid != target_pid
                        || format!("port:{cur_port:#x}") != service_name))
            {
                target_pid = cur_pid;
                service_name = format!("port:{cur_port:#x}");
            }
        }
        let remote_disp = orig_bits & 0x1f;
        let msg_id = read_u32(&bytes, 20);
        Self::consume_sender_send_once_locked(
            &mut state,
            sender,
            remote_port,
            remote_binding,
            remote_disp,
        );
        let payload = bytes.clone();
        let mut relay_ool: Vec<crate::host::hub_relay::RelayedOol> = Vec::new();
        if complex && payload.len() >= 28 {
            let desc_count = read_u32(&payload, 24) as usize;
            let mut off = 28usize;
            let mut ool_iter = pre_ool_payloads;
            for _ in 0..desc_count {
                if off + 12 > payload.len() {
                    break;
                }
                let desc_type = payload[off + 11];
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => {
                        #[cfg(target_os = "macos")]
                        {
                            let port_name = read_u32(&payload, off);
                            if port_name != 0 {
                                let task_pid = if port_name == 0x103 {
                                    Some(sender.pid)
                                } else {
                                    state
                                        .bindings
                                        .get(&(sender.pid, port_name))
                                        .and_then(|b| {
                                            state.task_pids_by_port.get(&b.global_id)
                                        })
                                        .copied()
                                };
                                if let Some(tpid) = task_pid {
                                    let _ = transport.register_service(
                                        sender.pid,
                                        &format!(
                                            "task_port:{}:{port_name:#x}",
                                            sender.pid
                                        ),
                                        &tpid.to_string(),
                                    );
                                }
                            }
                        }
                        off += 12;
                    }
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                        if off + 16 > payload.len() {
                            break;
                        }
                        #[cfg(target_os = "macos")]
                        {
                            let port_name = read_u32(&payload, off + 12);
                            if port_name != 0 {
                                let task_pid = if port_name == 0x103 {
                                    Some(sender.pid)
                                } else {
                                    state
                                        .bindings
                                        .get(&(sender.pid, port_name))
                                        .and_then(|b| {
                                            state.task_pids_by_port.get(&b.global_id)
                                        })
                                        .copied()
                                };
                                if let Some(tpid) = task_pid {
                                    let _ = transport.register_service(
                                        sender.pid,
                                        &format!(
                                            "task_port:{}:{port_name:#x}",
                                            sender.pid
                                        ),
                                        &tpid.to_string(),
                                    );
                                }
                            }
                        }
                        off += 16;
                    }
                    MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                        if off + 16 > payload.len() {
                            break;
                        }
                        if let Some(data) = ool_iter.pop_front() {
                            relay_ool.push(crate::host::hub_relay::RelayedOol {
                                descriptor_address_offset: off,
                                data,
                            });
                        }
                        off += 16;
                    }
                    MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                        if off + 16 > payload.len() {
                            break;
                        }
                        if let Some(data) = ool_iter.pop_front() {
                            #[cfg(unix)]
                            {
                                let count = data.len() / 4;
                                for pi in 0..count {
                                    let p_off = pi * 4;
                                    let port_name = u32::from_le_bytes([
                                        data[p_off],
                                        data[p_off + 1],
                                        data[p_off + 2],
                                        data[p_off + 3],
                                    ]);
                                    if port_name == 0 {
                                        continue;
                                    }
                                    let surf_id = state
                                        .bindings
                                        .get(&(sender.pid, port_name))
                                        .and_then(|b| {
                                            state.iosurface_ports.get(&b.global_id)
                                        })
                                        .copied();
                                    if let Some(sid) = surf_id {
                                        let _ = transport.register_service(
                                            sender.pid,
                                            &format!(
                                                "iosurf_port:{}:{port_name:#x}",
                                                sender.pid
                                            ),
                                            &sid.to_string(),
                                        );
                                    }
                                }
                            }
                            relay_ool.push(crate::host::hub_relay::RelayedOol {
                                descriptor_address_offset: off,
                                data,
                            });
                        }
                        off += 16;
                    }
                    _ => break,
                }
            }
        }
        let from_pid = sender.pid;
        if target_pid == 1
            && matches!(
                msg_id,
                0x4000_00ce
                    | 0x4000_0320
                    | 0x4000_0325
                    | 0x4000_00cf
                    | 0x4000_0324
            )
        {
            if let Some(svc_name) = Self::extract_bootstrap_lookup_name(&payload, complex)
            {
                let is_checkin =
                    matches!(msg_id, 0x4000_00ce | 0x4000_0320 | 0x4000_0325);
                record_pending_svc_reply(
                    from_pid,
                    pre_local_port,
                    is_checkin,
                    svc_name.to_string(),
                );
            }
        }
        drop(state);
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!(
                "[mach_hub] relay send from={from_pid} to={target_pid} svc={service_name} msg_id={msg_id:#x} len={} ool={}",
                payload.len(),
                relay_ool.len()
            );
            if msg_id == 0x11170 && payload.len() >= 28 {
                eprintln!(
                    "[mach_hub]   0x11170 orig_bits={:#x} rem={:#x} loc={:#x} vouch={:#x} dcnt={}",
                    read_u32(&payload, 0),
                    read_u32(&payload, 8),
                    read_u32(&payload, 12),
                    read_u32(&payload, 16),
                    read_u32(&payload, 24),
                );
            }
            if from_pid == 1 && complex && payload.len() >= 40 && payload[39] == 0 {
                let d0 = read_u32(&payload, 28);
                let d0_disp = payload[38];
                eprintln!(
                    "[mach_hub]   pid=1 reply desc[0]={d0:#x} disp={d0_disp} has_recv={} has_so={}",
                    sender.ports.has_receive(d0),
                    sender.ports.send_once_target(d0).is_some()
                );
            }
        }
        let move_recv_port = if complex && payload.len() >= 40 && payload[38] == 16 {
            if payload[39] == 0 {
                Some(read_u32(&payload, 28))
            } else if payload[39] == 4 && payload.len() >= 44 {
                Some(read_u32(&payload, 40))
            } else {
                None
            }
        } else {
            None
        };
        if let Some(d0) = move_recv_port {
            let pd_info = {
                let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                st.bindings
                    .get(&(from_pid, d0))
                    .and_then(|b| st.ports.get(&b.global_id))
                    .and_then(|obj| obj.port_destroyed_notify)
                    .and_then(|ngid| st.ports.get(&ngid))
                    .filter(|nobj| nobj.owner_pid != 0 && nobj.owner_port != 0)
                    .map(|nobj| (nobj.owner_pid, nobj.owner_port))
            }
            .or_else(|| {
                sender.ports.notification_info(d0).and_then(|(nid, nport)| {
                    (nid == 69 && nport != 0).then_some((from_pid, nport))
                })
            });
            if let Some((npid, nport)) = pd_info {
                let pd_key = format!("pd_notify:{from_pid}:{d0:#x}");
                let _ = transport.register_service(npid, &pd_key, &format!("{nport:#x}"));
            }
        }
        #[cfg(target_os = "macos")]
        if (0x9c00..=0x9dff).contains(&msg_id)
            && std::env::var_os("HM_TRACE_CARENDER").is_some()
        {
            let ret = if payload.len() >= 36 {
                read_u32(&payload, 32) as i32
            } else {
                0
            };
            eprintln!(
                "[ca_trace] SEND from={from_pid} to={target_pid} svc={service_name} id={msg_id:#x} len={} ool={} complex={} ret={ret}",
                payload.len(),
                relay_ool.len(),
                complex
            );
        }
        match transport.send_mach_msg_with_ool(
            from_pid,
            target_pid,
            &service_name,
            msg_id,
            payload,
            relay_ool,
        ) {
            Err(_err) => {
                #[cfg(target_os = "macos")]
                eprintln!(
                    "[mach_hub] relay send ERR from={from_pid} to={target_pid} svc={service_name} msg_id={msg_id:#x}: {_err}"
                );
            }
            Ok(()) => {
            if let Some(d0) = move_recv_port {
                // Recursively migrate queued messages for `d0` and any nested
                // `MOVE_RECEIVE` (`disp == 16`) ports carried inside those queued
                // messages (e.g. `w00t` carrying a new XPC connection port that
                // already has the client's first RPC queued on it).
                let mut pending_ports = std::collections::VecDeque::from([d0]);
                let mut visited_ports = std::collections::HashSet::from([d0]);
                while let Some(cur_port) = pending_ports.pop_front() {
                    // If this process still holds a send right to `cur_port`, route
                    // future sends directly to `target_pid` in FIFO order behind
                    // this MOVE_RECEIVE message via `moved:{from_pid}:{cur_port:#x}`
                    // so sends issued before `target_pid` registers `port_owner`
                    // never race.
                    let mut st =
                        self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(b) = st.bindings.get(&(from_pid, cur_port)).copied() {
                        st.remote_services.insert(
                            b.global_id,
                            (target_pid, format!("moved:{from_pid}:{cur_port:#x}")),
                        );
                    }
                    drop(st);
                    let migrated = sender.vpm_inbox.drain_port(cur_port);
                    for dm in migrated {
                        let mid = if dm.bytes.len() >= 24 {
                            read_u32(&dm.bytes, 20)
                        } else {
                            0
                        };
                        let mool: Vec<crate::host::hub_relay::RelayedOol> = dm
                            .ool_segments
                            .into_iter()
                            .map(|s| crate::host::hub_relay::RelayedOol {
                                descriptor_address_offset: s.descriptor_address_offset,
                                data: s.data,
                            })
                            .collect();
                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            eprintln!(
                                "[mach_hub] migrate MOVE_RECEIVE from={from_pid}:{cur_port:#x} to={target_pid} msg_id={mid:#x} len={}",
                                dm.bytes.len()
                            );
                        }
                        // Preserve the already-swapped reply port (`msgh_remote_port`)
                        // of this migrated message so the new owner replies directly
                        // to the original client rather than `from_pid`'s stale alias.
                        if dm.bytes.len() >= 24 {
                            let hdr_remote = read_u32(&dm.bytes, 8);
                            if hdr_remote != 0 {
                                let st = self
                                    .inner
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if let Some(b) =
                                    st.bindings.get(&(from_pid, hdr_remote))
                                {
                                    if let Some((tp, tsvc)) =
                                        st.remote_services.get(&b.global_id)
                                    {
                                        let key = format!(
                                            "reply_owner:{from_pid}:{hdr_remote:#x}"
                                        );
                                        let _ =
                                            transport.register_service(*tp, &key, tsvc);
                                    }
                                }
                                drop(st);
                            }
                        }
                        if dm.bytes.len() >= 28
                            && (read_u32(&dm.bytes, 0) & 0x8000_0000) != 0
                        {
                            let dc = read_u32(&dm.bytes, 24) as usize;
                            let mut off = 28usize;
                            let st = self
                                .inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            for _ in 0..dc.min(32) {
                                if off + 12 > dm.bytes.len() {
                                    break;
                                }
                                match dm.bytes[off + 11] {
                                    0 => {
                                        let p = read_u32(&dm.bytes, off);
                                        let disp = dm.bytes[off + 10];
                                        if p != 0 && disp == 16 {
                                            if visited_ports.insert(p) {
                                                pending_ports.push_back(p);
                                            }
                                        } else if p != 0 && disp != 16 {
                                            if let Some(b) =
                                                st.bindings.get(&(from_pid, p))
                                            {
                                                if let Some((tp, tsvc)) =
                                                    st.remote_services.get(&b.global_id)
                                                {
                                                    if let Some(hex) =
                                                        tsvc.strip_prefix("port:")
                                                    {
                                                        let key = format!(
                                                            "port_owner:{from_pid}:{p:#x}"
                                                        );
                                                        let _ = transport
                                                            .register_service(
                                                                *tp, &key, hex,
                                                            );
                                                    }
                                                }
                                            }
                                        }
                                        off += 12;
                                    }
                                    1 | 2 => off += 16,
                                    _ => break,
                                }
                            }
                            drop(st);
                        }
                        let orig_sender = if dm.sender_pid != 0 {
                            dm.sender_pid
                        } else {
                            from_pid
                        };
                        let _ = transport.send_mach_msg_with_ool(
                            orig_sender,
                            target_pid,
                            &format!("migrated:{from_pid}:{cur_port:#x}"),
                            mid,
                            dm.bytes,
                            mool,
                        );
                    }
                }
            }
            return Some(0);
            }
        }
        Some(MACH_SEND_INVALID_DEST)
    }
}
