//! Mach port-right translation (`MOVE_RECEIVE`, `MAKE_SEND`, `COPY_SEND`,
//! `MOVE_SEND`, `MAKE_SEND_ONCE`, `MOVE_SEND_ONCE`) and queued-message retranslation.

use super::state::{HubState, MachHub, PortBinding, PortObject};
use super::{
    copyin_result_disposition, read_u32, write_u32, DeliveredMessage, GlobalPortId,
    MACH_MSGH_BITS_COMPLEX, MACH_MSG_GUARDED_PORT_DESCRIPTOR, MACH_MSG_OOL_DESCRIPTOR,
    MACH_MSG_OOL_PORTS_DESCRIPTOR, MACH_MSG_OOL_VOLATILE_DESCRIPTOR, MACH_MSG_PORT_DESCRIPTOR,
    MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_DISPOSE_RECEIVE, MACH_MSG_TYPE_DISPOSE_SEND,
    MACH_MSG_TYPE_DISPOSE_SEND_ONCE, MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE,
    MACH_MSG_TYPE_MOVE_RECEIVE, MACH_MSG_TYPE_MOVE_SEND, MACH_MSG_TYPE_MOVE_SEND_ONCE,
    MACH_PORT_TYPE_DEAD_NAME, MACH_SEND_INVALID_DEST, MACH_SEND_INVALID_RIGHT,
};
use crate::darwin::Process;

impl MachHub {
    pub(super) fn ensure_global_port_locked(
        &self,
        state: &mut HubState,
        owner: &Process,
        local_port: u32,
    ) -> Result<GlobalPortId, u32> {
        if let Some(binding) = state.bindings.get(&(owner.pid, local_port)) {
            return Ok(binding.global_id);
        }
        if local_port == 0x103 {
            // IdentityPort::Task — bind to the process's canonical task port so
            // cross-VPM `CARenderServer` `_XRegisterClient` transfers resolve via
            // `pid_for_task` and fire `MACH_NOTIFY_DEAD_NAME` when the client exits.
            let id = if let Some(&existing) = state.task_ports_by_pid.get(&owner.pid) {
                existing
            } else {
                let id = self.alloc_global_id();
                state.ports.insert(
                    id,
                    PortObject {
                        owner_pid: owner.pid,
                        owner_port: 0x103,
                        send_holders: vec![(owner.pid, 0x103)],
                        port_destroyed_notify: None,
                    },
                );
                state.task_ports_by_pid.insert(owner.pid, id);
                state.task_pids_by_port.insert(id, owner.pid);
                id
            };
            state
                .bindings
                .entry((owner.pid, 0x103))
                .or_insert(PortBinding {
                    global_id: id,
                    is_send_once: false,
                });
            if let Some(obj) = state.ports.get_mut(&id) {
                if !obj.send_holders.contains(&(owner.pid, 0x103)) {
                    obj.send_holders.push((owner.pid, 0x103));
                }
            }
            return Ok(id);
        }
        if owner.ports.has_receive(local_port) {
            let id = self.alloc_global_id();
            state.ports.insert(
                id,
                PortObject {
                    owner_pid: owner.pid,
                    owner_port: local_port,
                    send_holders: Vec::new(),
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (owner.pid, local_port),
                PortBinding {
                    global_id: id,
                    is_send_once: false,
                },
            );
            return Ok(id);
        }
        // Kernel/service send rights (e.g. Host, Task, IOKit object ports) have
        // `has_send` without a local receive right; promote them into a kernel-owned
        // global port object so passing them across XPC/MIG never fails with
        // `MACH_SEND_INVALID_RIGHT` (0x1000000a).
        if owner.ports.has_send(local_port) {
            let id = self.alloc_global_id();
            state.ports.insert(
                id,
                PortObject {
                    owner_pid: 0,
                    owner_port: 0,
                    send_holders: vec![(owner.pid, local_port)],
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (owner.pid, local_port),
                PortBinding {
                    global_id: id,
                    is_send_once: false,
                },
            );
            return Ok(id);
        }
        if let Some(target) = owner.ports.send_once_target(local_port) {
            return self.ensure_global_port_locked(state, owner, target);
        }
        Err(MACH_SEND_INVALID_RIGHT)
    }

    pub(super) fn rollback_translated_ports_locked(
        state: &mut HubState,
        receiver: &Process,
        created: &[(GlobalPortId, u32)],
    ) {
        for &(gid, port) in created.iter().rev() {
            state.bindings.remove(&(receiver.pid, port));
            if let Some(obj) = state.ports.get_mut(&gid) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == receiver.pid && n == port));
            }
            if !receiver.ports.discard_send_once(port) {
                let _ = receiver.ports.deallocate(port);
            }
        }
    }

    pub(super) fn translate_port_right_locked_tracked(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
        rollback: &mut Vec<(GlobalPortId, u32)>,
        deferred_iokit_removals: &mut Vec<(u32, u32)>,
    ) -> Result<(u32, u32), u32> {
        self.translate_port_right_locked_impl(
            state,
            sender,
            receiver,
            sender_port,
            disposition,
            Some(rollback),
            Some(deferred_iokit_removals),
        )
    }

    pub(super) fn translate_port_right_locked(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
    ) -> Result<(u32, u32), u32> {
        self.translate_port_right_locked_impl(
            state,
            sender,
            receiver,
            sender_port,
            disposition,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn translate_port_right_locked_impl(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
        mut created_rx: Option<&mut Vec<(GlobalPortId, u32)>>,
        mut deferred_iokit_removals: Option<&mut Vec<(u32, u32)>>,
    ) -> Result<(u32, u32), u32> {
        // XNU `ipc_kmsg_copyin_port_descriptor`: `!MACH_PORT_VALID(name)`
        // (`MACH_PORT_NULL = 0` and `MACH_PORT_DEAD = 0xffff_ffff`) bypasses
        // `ipc_object_copyin` and passes straight through with `copyin_type(disp)`.
        if sender_port == 0 {
            return Ok((0, copyin_result_disposition(disposition).unwrap_or(0)));
        }
        if sender_port == u32::MAX {
            let out_disp =
                copyin_result_disposition(disposition).ok_or(MACH_SEND_INVALID_RIGHT)?;
            return Ok((if out_disp == 0 { 0 } else { u32::MAX }, out_disp));
        }
        // XNU `MACH_MSG_TYPE_DISPOSE_*`: consume sender's right and deliver NULL.
        if matches!(
            disposition,
            MACH_MSG_TYPE_DISPOSE_RECEIVE
                | MACH_MSG_TYPE_DISPOSE_SEND
                | MACH_MSG_TYPE_DISPOSE_SEND_ONCE
        ) {
            match disposition {
                MACH_MSG_TYPE_DISPOSE_RECEIVE => {
                    let _ = sender.ports.destroy(sender_port);
                }
                MACH_MSG_TYPE_DISPOSE_SEND => {
                    let _ = sender.ports.deallocate(sender_port);
                }
                MACH_MSG_TYPE_DISPOSE_SEND_ONCE => {
                    let _ = sender.ports.deallocate(sender_port);
                }
                _ => {}
            }
            return Ok((0, 0));
        }
        // XNU `ipc_object_copyin` (`IPC_OBJECT_COPYIN_FLAGS_DEADOK`): sending a
        // `DEAD_NAME` entry with `COPY_SEND`, `MOVE_SEND`, or `MOVE_SEND_ONCE`
        // succeeds and copies out to the receiver as `MACH_PORT_DEAD` (`u32::MAX`).
        if matches!(
            disposition,
            MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_MOVE_SEND_ONCE
        ) && sender.ports.port_type(sender_port) == Ok(MACH_PORT_TYPE_DEAD_NAME)
        {
            if matches!(
                disposition,
                MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_MOVE_SEND_ONCE
            ) {
                let _ = sender.ports.modify_dead_name_refs(sender_port, -1);
            }
            let out_disp = copyin_result_disposition(disposition).unwrap_or(MACH_MSG_TYPE_MOVE_SEND);
            return Ok((u32::MAX, out_disp));
        }
        let res = match disposition {
            MACH_MSG_TYPE_MOVE_RECEIVE => {
                if !sender.ports.has_receive(sender_port) {
                    return Err(MACH_SEND_INVALID_RIGHT);
                }
                if sender.pid == receiver.pid {
                    let _ = self.ensure_global_port_locked(state, sender, sender_port)?;
                    return Ok((sender_port, MACH_MSG_TYPE_MOVE_RECEIVE));
                }
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let new_recv = Self::allocate_or_upgrade_receive_locked(
                    state,
                    global_id,
                    receiver,
                    deferred_iokit_removals.as_deref_mut(),
                )
                .ok_or(MACH_SEND_INVALID_DEST)?;
                // Transfer receive ownership to receiver. If sender still holds
                // send refs to this port, keep its binding pointing to `global_id`
                // so future sends route to the new owner!
                sender.ports.revoke_receive_keep_send(sender_port);
                let sender_kept_send = sender.ports.has_send(sender_port);
                if !sender_kept_send {
                    state.bindings.remove(&(sender.pid, sender_port));
                }
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.owner_pid = receiver.pid;
                    obj.owner_port = new_recv;
                    if sender_kept_send
                        && !obj.send_holders.contains(&(sender.pid, sender_port))
                    {
                        obj.send_holders.push((sender.pid, sender_port));
                    }
                }
                // Drain already-queued VPM messages before modifying bindings, re-translate
                // every embedded reply/descriptor port right from `sender` (e.g. `launchd`)
                // into `receiver` (e.g. checked-in daemon), and wake `receiver`!
                let drained = sender.vpm_inbox.drain_for_port(sender_port);
                let had_queued = !drained.is_empty();
                for mut queued in drained {
                    self.retranslate_queued_message_locked(
                        state,
                        sender,
                        receiver,
                        &mut queued,
                        new_recv,
                    );
                    let _ = receiver.vpm_inbox.push(queued);
                }
                if had_queued {
                    receiver.workqueue.machport_message_arrived(&receiver.ports, new_recv);
                    receiver.xpc.notify();
                }
                Ok((new_recv, MACH_MSG_TYPE_MOVE_RECEIVE))
            }
            MACH_MSG_TYPE_MAKE_SEND | MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MOVE_SEND => {
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let Some(obj) = state.ports.get_mut(&global_id) else {
                    return Err(MACH_SEND_INVALID_RIGHT);
                };
                let target_port = if obj.owner_pid == receiver.pid {
                    let p = obj.owner_port;
                    receiver.ports.acquire_send(p);
                    p
                } else if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
                    p == receiver.pid
                        && state
                            .bindings
                            .get(&(p, n))
                            .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                        && receiver.ports.has_send(n)
                }) {
                    receiver.ports.acquire_send(existing);
                    existing
                } else {
                    let new_send = receiver
                        .ports
                        .construct_send()
                        .ok_or(MACH_SEND_INVALID_DEST)?;
                    if let Some(ref mut removals) = deferred_iokit_removals {
                        removals.push((receiver.pid, new_send));
                    } else {
                        crate::darwin::iokit_sim::remove_port(receiver.pid, new_send);
                    }
                    obj.send_holders.push((receiver.pid, new_send));
                    state.bindings.insert(
                        (receiver.pid, new_send),
                        PortBinding {
                            global_id,
                            is_send_once: false,
                        },
                    );
                    if let Some(ref mut list) = created_rx {
                        list.push((global_id, new_send));
                    }
                    new_send
                };
                if disposition == MACH_MSG_TYPE_MAKE_SEND {
                    sender.ports.note_make_send(sender_port);
                }
                if disposition == MACH_MSG_TYPE_MOVE_SEND {
                    let _ = sender.ports.deallocate(sender_port);
                    if !sender.ports.has_send(sender_port) {
                        if !sender.ports.has_receive(sender_port) {
                            state.bindings.remove(&(sender.pid, sender_port));
                            if let Some(o) = state.ports.get_mut(&global_id) {
                                o.send_holders
                                    .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                            }
                        } else {
                            Self::check_no_senders_locked(state, sender, sender_port, 0);
                        }
                    }
                }
                Ok((target_port, MACH_MSG_TYPE_MOVE_SEND))
            }
            MACH_MSG_TYPE_MAKE_SEND_ONCE | MACH_MSG_TYPE_MOVE_SEND_ONCE => {
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let new_so = receiver
                    .ports
                    .allocate_external_send_once()
                    .ok_or(MACH_SEND_INVALID_DEST)?;
                if let Some(ref mut removals) = deferred_iokit_removals {
                    removals.push((receiver.pid, new_so));
                } else {
                    crate::darwin::iokit_sim::remove_port(receiver.pid, new_so);
                }
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.send_holders.push((receiver.pid, new_so));
                }
                state.bindings.insert(
                    (receiver.pid, new_so),
                    PortBinding {
                        global_id,
                        is_send_once: true,
                    },
                );
                if let Some(ref mut list) = created_rx {
                    list.push((global_id, new_so));
                }
                if disposition == MACH_MSG_TYPE_MOVE_SEND_ONCE {
                    if sender.ports.send_once_target(sender_port).is_some() {
                        state.bindings.remove(&(sender.pid, sender_port));
                        if let Some(o) = state.ports.get_mut(&global_id) {
                            o.send_holders
                                .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                        }
                        let _ = sender.ports.discard_send_once(sender_port);
                    } else if sender.ports.has_receive(sender_port)
                        && state
                            .bindings
                            .get(&(sender.pid, sender_port))
                            .is_none_or(|b| !b.is_send_once)
                    {
                        let _ = sender.ports.consume_self_send_once(sender_port);
                    } else {
                        state.bindings.remove(&(sender.pid, sender_port));
                        if let Some(o) = state.ports.get_mut(&global_id) {
                            o.send_holders
                                .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                        }
                        let _ = sender.ports.deallocate(sender_port);
                    }
                }
                Ok((new_so, MACH_MSG_TYPE_MOVE_SEND_ONCE))
            }
            _ => Err(MACH_SEND_INVALID_RIGHT),
        };
        res
    }

    pub(super) fn propagate_conn_service_name_locked(
        state: &mut HubState,
        parent_gid: GlobalPortId,
        dest_pid: u32,
        child_rx_port: u32,
    ) {
        if let Some(parent_svc) = state.port_lookup_names.get(&parent_gid).cloned() {
            let child_gid = state
                .bindings
                .get(&(dest_pid, child_rx_port))
                .map(|b| b.global_id)
                .or_else(|| {
                    state.ports.iter().find_map(|(&gid, obj)| {
                        (obj.owner_pid == dest_pid && obj.owner_port == child_rx_port)
                            .then_some(gid)
                    })
                });
            if let Some(child_gid) = child_gid {
                state
                    .port_lookup_names
                    .entry(child_gid)
                    .or_insert_with(|| format!("conn:{parent_svc}"));
            }
        }
    }

    pub(super) fn retranslate_queued_message_locked(
        &self,
        state: &mut HubState,
        old_owner: &Process,
        new_owner: &Process,
        queued: &mut DeliveredMessage,
        new_recv: u32,
    ) {
        queued.dest_port = new_recv;
        if queued.bytes.len() < 24 {
            return;
        }
        write_u32(&mut queued.bytes, 12, new_recv);
        let bits = read_u32(&queued.bytes, 0);
        let remote_disp = bits & 0x1f;
        let complex = bits & MACH_MSGH_BITS_COMPLEX != 0;
        let remote_port = read_u32(&queued.bytes, 8);
        if remote_port != 0 && remote_disp != 0 {
            match self.translate_port_right_locked(
                state,
                old_owner,
                new_owner,
                remote_port,
                remote_disp,
            ) {
                Ok((new_remote, new_disp)) => {
                    let updated_bits = (bits & !0x1f) | (new_disp & 0x1f);
                    write_u32(&mut queued.bytes, 0, updated_bits);
                    write_u32(&mut queued.bytes, 8, new_remote);
                }
                Err(_) => {
                    write_u32(&mut queued.bytes, 0, bits & !0x1f);
                    write_u32(&mut queued.bytes, 8, 0);
                }
            }
        }
        if !complex || queued.bytes.len() < 28 {
            return;
        }
        let desc_count = read_u32(&queued.bytes, 24) as usize;
        let mut offset = 28usize;
        for _ in 0..desc_count {
            if offset + 12 > queued.bytes.len() {
                break;
            }
            let desc_type = queued.bytes[offset + 11];
            match desc_type {
                MACH_MSG_PORT_DESCRIPTOR => {
                    let p_name = read_u32(&queued.bytes, offset);
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    if p_name != 0 && p_disp != 0 {
                        if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                            state, old_owner, new_owner, p_name, p_disp,
                        ) {
                            write_u32(&mut queued.bytes, offset, new_name);
                            queued.bytes[offset + 10] = new_disp as u8;
                        } else {
                            write_u32(&mut queued.bytes, offset, 0);
                        }
                    }
                    offset += 12;
                }
                MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    let p_name = read_u32(&queued.bytes, offset + 12);
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    if p_name != 0 && p_disp != 0 {
                        if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                            state, old_owner, new_owner, p_name, p_disp,
                        ) {
                            write_u32(&mut queued.bytes, offset + 12, new_name);
                            queued.bytes[offset + 10] = new_disp as u8;
                        } else {
                            write_u32(&mut queued.bytes, offset + 12, 0);
                        }
                    }
                    offset += 16;
                }
                MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    offset += 16;
                }
                MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    let count = read_u32(&queued.bytes, offset + 12) as usize;
                    if let Some(seg_idx) = queued
                        .ool_segments
                        .iter()
                        .position(|s| s.descriptor_address_offset == offset)
                    {
                        let mut out_disp = p_disp;
                        for i in 0..count {
                            if (i + 1) * 4 > queued.ool_segments[seg_idx].data.len() {
                                break;
                            }
                            let p_name = read_u32(&queued.ool_segments[seg_idx].data, i * 4);
                            if p_name != 0 && p_disp != 0 {
                                if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                                    state, old_owner, new_owner, p_name, p_disp,
                                ) {
                                    write_u32(&mut queued.ool_segments[seg_idx].data, i * 4, new_name);
                                    out_disp = new_disp;
                                } else {
                                    write_u32(&mut queued.ool_segments[seg_idx].data, i * 4, 0);
                                }
                            }
                        }
                        queued.bytes[offset + 10] = out_disp as u8;
                    }
                    offset += 16;
                }
                _ => break,
            }
        }
    }
}
