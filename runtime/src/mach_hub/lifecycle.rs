//! Virtual process registration, exec/spawn port inheritance, port-destroyed /
//! send-once / no-senders notifications, and IPC state inspection helpers.

#[cfg(unix)]
use super::relay::ipc_transport;
use super::state::{HubState, MachHub, OnDemandExecSpawner, OnDemandSpawner, PortBinding, PortObject};
use super::{
    read_u32, write_u32, DeliveredMessage, GlobalPortId, MACH_MSGH_BITS_COMPLEX,
    MACH_MSG_PORT_DESCRIPTOR, MACH_MSG_TYPE_MOVE_RECEIVE, MACH_MSG_TYPE_MOVE_SEND_ONCE,
};
use crate::darwin::abi::MachNotifyId;
use crate::darwin::Process;
use std::collections::HashSet;
use std::sync::atomic::Ordering;

impl MachHub {
    /// Register a live virtual `Process` by its Darwin PID so other virtual
    /// processes can route Mach messages directly to it.
    ///
    /// # Safety
    /// `process` must be null or point to a valid, pinned `Process` whose lifetime
    /// exceeds its registration until `unregister_process` or `detach_process_for_exec`.
    pub unsafe fn register_process(&self, process: *const Process) {
        if process.is_null() {
            return;
        }
        let pid = (*process).pid;
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.processes.insert(pid, process as usize);
    }

    /// Detach a virtual `Process` pointer prior to `Process::drop` during an in-place
    /// `POSIX_SPAWN_SETEXEC` / `execve` replacement, preserving all Mach ports and
    /// service registrations while ensuring no peer dereferences the old `Process`.
    pub fn detach_process_for_exec(&self, pid: u32) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.processes.get_mut(&pid) {
            *slot = 0;
        }
    }

    /// Returns true when `(pid, local_port)` is a private reply port previously
    /// sent to a peer (`last_reply_context` present) whose peer has already
    /// consumed/destroyed its send-once right (`send_holders.is_empty()`),
    /// meaning no peer can ever deliver a reply on this port.
    pub fn is_orphaned_reply_port(&self, pid: u32, local_port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, local_port)) else {
            return false;
        };
        let Some(obj) = state.ports.get(&binding.global_id) else {
            return false;
        };
        obj.owner_pid == pid
            && obj.owner_port == local_port
            && obj.send_holders.is_empty()
            && state.last_reply_context.contains_key(&(pid, local_port))
    }

    /// Returns true when `(pid, local_port)` has never been bound into
    /// `MachHub` (no cross-process peer holds a send/send-once right to it).
    pub fn is_local_only_port(&self, pid: u32, local_port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !state.bindings.contains_key(&(pid, local_port))
    }

    /// Describe who owns or holds send/send-once rights to `(pid, local_port)` for
    /// non-intrusive Simulator IPC wait diagnostics.
    pub fn describe_port_target(&self, pid: u32, local_port: u32) -> String {
        let (gid, owner_pid, owner_port, holders, svc_opt, last_ctx) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(binding) = state.bindings.get(&(pid, local_port)) else {
                return "local-only".into();
            };
            let gid = binding.global_id;
            let Some(obj) = state.ports.get(&gid) else {
                return format!("gid={} unmapped", gid.0);
            };
            let holders = obj.send_holders.clone();
            let svc_opt = state
                .port_lookup_names
                .get(&gid)
                .or_else(|| state.pending_lookups.get(&gid))
                .cloned();
            let last_ctx = state.last_reply_context.get(&(pid, local_port)).map(|&ctx| {
                let svc = state
                    .port_lookup_names
                    .get(&ctx.dest_global_id)
                    .or_else(|| state.pending_lookups.get(&ctx.dest_global_id))
                    .cloned()
                    .unwrap_or_else(|| "?".to_string());
                (ctx.dest_pid, ctx.dest_local_port, ctx.msg_id, svc)
            });
            (gid, obj.owner_pid, obj.owner_port, holders, svc_opt, last_ctx)
        };
        let mut peers = Vec::new();
        for (hpid, hport) in holders {
            if hpid == pid {
                peers.push(format!("self@0x{hport:x}"));
            } else {
                let exe = crate::darwin::vpm_proc::executable_of(hpid);
                peers.push(format!("peer={hpid}({exe})@0x{hport:x}"));
            }
        }
        let svc_suffix = svc_opt.map(|s| format!(" svc={s}")).unwrap_or_default();
        let ctx_suffix = last_ctx
            .map(|(dest_pid, dest_local_port, msg_id, svc)| {
                let dst_exe = crate::darwin::vpm_proc::executable_of(dest_pid);
                let short_dst = dst_exe.rsplit('/').next().unwrap_or(&dst_exe);
                format!(
                    " last=to={dest_pid}({short_dst})@0x{dest_local_port:x}/svc={svc}/id=0x{msg_id:x}"
                )
            })
            .unwrap_or_default();
        format!(
            "gid={} owner={owner_pid}@0x{owner_port:x} holders=[{}]{svc_suffix}{ctx_suffix}",
            gid.0,
            peers.join(",")
        )
    }

    /// Compact per-entry listing of messages queued in `launchd` (`pid=1`) with resolved
    /// service names so `hilog` never truncates them.
    pub fn debug_launchd_inbox_lines(&self, limit: usize) -> Vec<String> {
        let rows = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&proc_addr) = state.processes.get(&1) else {
                return Vec::new();
            };
            if proc_addr == 0 {
                return Vec::new();
            }
            let proc_ref = unsafe { &*(proc_addr as *const Process) };
            let ordered = {
                let inner = proc_ref.vpm_inbox.inner.lock().unwrap_or_else(|e| e.into_inner());
                let mut items: Vec<(u64, u32, u32, u32)> = inner
                    .buckets
                    .values()
                    .flat_map(|q| {
                        q.iter().map(|(seq, m)| {
                            let id = if m.bytes.len() >= 24 {
                                read_u32(&m.bytes, 20)
                            } else {
                                0
                            };
                            (*seq, m.dest_port, m.sender_pid, id)
                        })
                    })
                    .collect();
                items.sort_by_key(|(seq, _, _, _)| *seq);
                items.truncate(limit);
                items
            };
            let mut rows = Vec::with_capacity(ordered.len());
            for (_, dest_port, sender_pid, id) in ordered {
                let gid = state
                    .bindings
                    .get(&(1, dest_port))
                    .map(|b| b.global_id)
                    .unwrap_or(GlobalPortId(0));
                let svc = state
                    .port_lookup_names
                    .get(&gid)
                    .map(String::as_str)
                    .or_else(|| {
                        state
                            .services
                            .iter()
                            .find(|(_, &g)| g == gid)
                            .map(|(k, _)| k.as_str())
                    })
                    .unwrap_or("?")
                    .to_string();
                rows.push((dest_port, gid.0, svc, id, sender_pid));
            }
            rows
        };
        rows.into_iter()
            .map(|(dest_port, gid, svc, id, sender_pid)| {
                let exe = crate::darwin::vpm_proc::executable_of(sender_pid);
                let short_exe = exe.rsplit('/').next().unwrap_or(&exe);
                format!(
                    "port=0x{dest_port:x} gid={gid} svc={svc} id=0x{id:x} from={sender_pid}({short_exe})"
                )
            })
            .collect()
    }

    /// Compact diagnostic snapshot of a peer process's VPM inbox and kevent state.
    pub fn debug_process_ipc_state(&self, target_pid: u32) -> (String, String) {
        let (inbox, kq, raw_ports) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&proc_addr) = state.processes.get(&target_pid) else {
                return (format!("pid={target_pid} not-registered"), String::new());
            };
            if proc_addr == 0 {
                return (format!("pid={target_pid} detached-for-exec"), String::new());
            }
            let proc_ref = unsafe { &*(proc_addr as *const Process) };
            let inbox = proc_ref.vpm_inbox.debug_summary();
            let kq = proc_ref.workqueue.debug_summary(proc_ref);
            let mut raw_ports = Vec::new();
            if target_pid == 1 {
                let mut seen = Vec::new();
                for item in proc_ref.vpm_inbox.peek_ports_and_senders(8) {
                    if seen.contains(&item.0) {
                        continue;
                    }
                    seen.push(item.0);
                    let gid = state
                        .bindings
                        .get(&(target_pid, item.0))
                        .map(|b| b.global_id)
                        .unwrap_or(GlobalPortId(0));
                    let svc = state
                        .services
                        .iter()
                        .find(|(_, &g)| g == gid)
                        .map(|(k, _)| k.as_str())
                        .unwrap_or("?")
                        .to_string();
                    raw_ports.push((item.0, gid.0, svc, item.1));
                }
            }
            (inbox, kq, raw_ports)
        };
        let mut port_names = String::new();
        for (port, gid, svc, sender_pid) in raw_ports {
            let exe = crate::darwin::vpm_proc::executable_of(sender_pid);
            if !port_names.is_empty() {
                port_names.push(',');
            }
            port_names.push_str(&format!("0x{port:x}=gid{gid}({svc},from={sender_pid}={exe})"));
        }
        (
            format!("pid={target_pid} inbox=({inbox}) ports=[{port_names}]"),
            format!("pid={target_pid} kq=({kq})"),
        )
    }

    /// Arm or clear a hub-level `MACH_NOTIFY_PORT_DESTROYED` (69) notification on
    /// `target_port` (owned by `process`). Survives `MACH_MSG_TYPE_MOVE_RECEIVE` so
    /// when a daemon that checked in a `MachServices` port exits, `launchd` receives
    /// the receive right back intact instead of destroying the service port.
    ///
    /// Returns `Some(previous_notify_port)` if a previous hub-level notification was
    /// replaced (expressed as a fresh external `SEND_ONCE` right in `process`), or
    /// `None` if no hub-level notification was previously armed.
    pub fn set_port_destroyed_notify(
        &self,
        process: &Process,
        target_port: u32,
        notify_port: u32,
        want_previous: bool,
    ) -> Option<u32> {
        if target_port == 0 || target_port == u32::MAX || !process.ports.has_receive(target_port) {
            return None;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        let Ok(target_gid) = self.ensure_global_port_locked(&mut state, process, target_port) else {
            return None;
        };
        let new_notify_gid = if notify_port == 0 || notify_port == u32::MAX {
            None
        } else {
            self.ensure_global_port_locked(&mut state, process, notify_port)
                .ok()
        };
        let prev_gid = state
            .ports
            .get_mut(&target_gid)
            .and_then(|obj| std::mem::replace(&mut obj.port_destroyed_notify, new_notify_gid));
        if !want_previous {
            return None;
        }
        let prev_gid = prev_gid?;
        if !state.ports.contains_key(&prev_gid) {
            return None;
        }
        let prev_so = process.ports.allocate_external_send_once()?;
        if let Some(prev_obj) = state.ports.get_mut(&prev_gid) {
            prev_obj.send_holders.push((process.pid, prev_so));
        }
        state.bindings.insert(
            (process.pid, prev_so),
            PortBinding {
                global_id: prev_gid,
                is_send_once: true,
            },
        );
        Some(prev_so)
    }

    /// Return whether `(pid, port)` has a live hub-level `MACH_NOTIFY_PORT_DESTROYED` (69)
    /// notification armed (even if armed by a prior owner before `MOVE_RECEIVE`).
    pub fn has_port_destroyed_notify(&self, pid: u32, port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.remote_pd_notify.contains_key(&(pid, port)) {
            return true;
        }
        let Some(binding) = state.bindings.get(&(pid, port)) else {
            return false;
        };
        let Some(obj) = state.ports.get(&binding.global_id) else {
            return false;
        };
        obj.port_destroyed_notify
            .is_some_and(|ngid| state.ports.contains_key(&ngid))
    }

    /// Allocate a receive right in `receiver` for `global_id`, or upgrade an
    /// existing non-send-once `SEND` right that `receiver` already holds for
    /// `global_id` in-place to `RECEIVE | SEND` (matching XNU `ipc_right_copyout`
    /// so `launchd` gets back the exact original port name on `PORT_DESTROYED`).
    pub(super) fn allocate_or_upgrade_receive_locked(
        state: &mut HubState,
        global_id: GlobalPortId,
        receiver: &Process,
        deferred_iokit_removals: Option<&mut Vec<(u32, u32)>>,
    ) -> Option<u32> {
        let existing_send = state.ports.get(&global_id).and_then(|obj| {
            obj.send_holders
                .iter()
                .find(|&&(p, n)| {
                    p == receiver.pid
                        && state
                            .bindings
                            .get(&(p, n))
                            .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                        && receiver.ports.has_send(n)
                        && !receiver.ports.has_receive(n)
                })
                .map(|&(_, n)| n)
        });
        if let Some(existing) = existing_send {
            if receiver.ports.grant_receive_on_existing_send(existing) {
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.send_holders
                        .retain(|&(p, n)| !(p == receiver.pid && n == existing));
                }
                state.bindings.insert(
                    (receiver.pid, existing),
                    PortBinding {
                        global_id,
                        is_send_once: false,
                    },
                );
                return Some(existing);
            }
        }
        let new_recv = receiver.ports.allocate_receive()?;
        if let Some(removals) = deferred_iokit_removals {
            removals.push((receiver.pid, new_recv));
        } else {
            crate::darwin::iokit_sim::remove_port(receiver.pid, new_recv);
        }
        state.bindings.insert(
            (receiver.pid, new_recv),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(new_recv)
    }

    pub(super) fn enqueue_port_destroyed_notification(
        notifier_addr: usize,
        notify_port: u32,
        moved_recv_port: u32,
    ) {
        if notifier_addr == 0 || notify_port == 0 || moved_recv_port == 0 {
            return;
        }
        let notifier = unsafe { &*(notifier_addr as *const Process) };
        if !notifier.ports.has_receive(notify_port) {
            return;
        }
        // XNU mach_port_destroyed_notification_t (LP64, 40 bytes):
        //   0..24:  mach_msg_header_t (bits=COMPLEX | (MOVE_SEND_ONCE<<8), size=40, local=notify_port, id=69)
        //   24..28: mach_msg_body_t (msgh_descriptor_count=1)
        //   28..40: mach_msg_port_descriptor_t (name=moved_recv_port, disposition=MOVE_RECEIVE(16), type=0)
        let mut msg = vec![0u8; 40];
        write_u32(
            &mut msg,
            0,
            MACH_MSGH_BITS_COMPLEX | (MACH_MSG_TYPE_MOVE_SEND_ONCE << 8),
        );
        write_u32(&mut msg, 4, 40);
        write_u32(&mut msg, 8, 0);
        write_u32(&mut msg, 12, notify_port);
        write_u32(&mut msg, 16, 0);
        write_u32(&mut msg, 20, 69);
        write_u32(&mut msg, 24, 1);
        write_u32(&mut msg, 28, moved_recv_port);
        msg[38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
        msg[39] = MACH_MSG_PORT_DESCRIPTOR;
        if notifier.vpm_inbox.push(DeliveredMessage {
            dest_port: notify_port,
            bytes: msg,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        }) {
            notifier.workqueue.machport_message_arrived(&notifier.ports, notify_port);
            notifier.workqueue.dispatch_manager_message_arrived();
            notifier.xpc.notify();
        }
    }

    /// Unregister a virtual `Process` on exit/drop, returning any ports armed
    /// with `MACH_NOTIFY_PORT_DESTROYED` (69) back to their notifier (e.g.
    /// `launchd`), removing remaining services, firing `MACH_NOTIFY_DEAD_NAME`
    /// (72) on peer send rights, and releasing cross-process bindings.
    pub fn unregister_process(&self, pid: u32) {
        self.native_notifyd.unregister_pid(pid);
        crate::iosurface::table().cleanup_process(pid, None);
        crate::darwin::iokit_sim::cleanup_process(pid);
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let dying_proc_ptr = state.processes.remove(&pid).unwrap_or(0);
        if let Some(tport_gid) = state.task_ports_by_pid.remove(&pid) {
            state.task_pids_by_port.remove(&tport_gid);
        }
        let owned_ids: Vec<GlobalPortId> = state
            .ports
            .iter()
            .filter_map(|(id, obj)| (obj.owner_pid == pid).then_some(*id))
            .collect();

        let mut destroyed_ids: Vec<GlobalPortId> = Vec::new();
        let mut pd_notifications: Vec<(usize, u32, u32)> = Vec::new();
        let mut rescued_wakes: Vec<(usize, u32)> = Vec::new();
        let mut deferred_iokit_removals: Vec<(u32, u32)> = Vec::new();

        for id in owned_ids {
            let rescue_target = state.ports.get(&id).and_then(|obj| {
                let notify_gid = obj.port_destroyed_notify?;
                if notify_gid == id {
                    return None;
                }
                let notify_obj = state.ports.get(&notify_gid)?;
                if notify_obj.owner_pid == 0
                    || notify_obj.owner_pid == pid
                    || notify_obj.owner_port == 0
                {
                    return None;
                }
                let &notifier_addr = state.processes.get(&notify_obj.owner_pid)?;
                (notifier_addr != 0).then_some((
                    notify_obj.owner_pid,
                    notify_obj.owner_port,
                    notifier_addr,
                    obj.owner_port,
                ))
            });

            if let Some((notifier_pid, notify_port, notifier_addr, old_port)) = rescue_target {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if let Some(obj) = state.ports.get_mut(&id) {
                    obj.port_destroyed_notify = None;
                }
                if let Some(new_recv) = Self::allocate_or_upgrade_receive_locked(
                    &mut state,
                    id,
                    notifier,
                    Some(&mut deferred_iokit_removals),
                ) {
                    state.bindings.remove(&(pid, old_port));
                    if let Some(obj) = state.ports.get_mut(&id) {
                        obj.owner_pid = notifier_pid;
                        obj.owner_port = new_recv;
                        obj.send_holders.retain(|&(p, _)| p != pid);
                    }
                    if dying_proc_ptr != 0 {
                        let dying_proc = unsafe { &*(dying_proc_ptr as *const Process) };
                        let drained = dying_proc.vpm_inbox.drain_for_port(old_port);
                        let had_queued = !drained.is_empty();
                        for mut queued in drained {
                            self.retranslate_queued_message_locked(
                                &mut state,
                                dying_proc,
                                notifier,
                                &mut queued,
                                new_recv,
                            );
                            let _ = notifier.vpm_inbox.push(queued);
                        }
                        if had_queued {
                            rescued_wakes.push((notifier_addr, new_recv));
                        }
                    }
                    pd_notifications.push((notifier_addr, notify_port, new_recv));
                    continue;
                }
            }
            destroyed_ids.push(id);
        }

        let destroyed_set: HashSet<GlobalPortId> = destroyed_ids.iter().copied().collect();
        state.services.retain(|_, id| !destroyed_set.contains(id));
        state
            .host_special_ports
            .retain(|_, id| !destroyed_set.contains(id));
        for id in &destroyed_ids {
            state.pending_lookups.remove(id);
            state.port_lookup_names.remove(id);
        }
        state.process_roles.remove(&pid);
        if state.system_status_pid == pid {
            state.system_status_pid = 0;
        }
        if state.springboard_pid == pid {
            state.springboard_pid = 0;
        }
        if state.posterboard_pid == pid {
            state.posterboard_pid = 0;
        }
        state.last_reply_context.retain(|&(p, _), ctx| {
            p != pid && ctx.dest_pid != pid && !destroyed_set.contains(&ctx.dest_global_id)
        });

        // Also collect any unused cross-process SEND_ONCE rights held by `pid` so
        // waiting callers receive `MACH_NOTIFY_SEND_ONCE` (71) instead of hanging.
        let mut released = HashSet::new();
        let mut send_once_notifications: Vec<(usize, u32)> = Vec::new();
        for (&(holder_pid, _), binding) in &state.bindings {
            if holder_pid == pid && !binding.is_send_once && !destroyed_set.contains(&binding.global_id) {
                released.insert(binding.global_id);
            }
            if holder_pid == pid
                && binding.is_send_once
                && !destroyed_set.contains(&binding.global_id)
            {
                if let Some(obj) = state.ports.get(&binding.global_id) {
                    if obj.owner_pid != 0 && obj.owner_pid != pid && obj.owner_port != 0 {
                        if let Some(&owner_addr) = state.processes.get(&obj.owner_pid) {
                            if owner_addr != 0 {
                                send_once_notifications.push((owner_addr, obj.owner_port));
                            }
                        }
                    }
                }
            }
        }

        // Notify live peers holding send rights to any truly destroyed port owned by `pid`
        // (`MACH_NOTIFY_DEAD_NAME = 72` for `launchd` / `runningboardd` / `libxpc` / `backboardd`!).
        let mut dead_notifications: Vec<(usize, u32, u32)> = Vec::new();
        for id in &destroyed_ids {
            if let Some(obj) = state.ports.remove(id) {
                for (holder_pid, holder_port) in obj.send_holders {
                    if holder_pid != pid {
                        if let Some(&proc_addr) = state.processes.get(&holder_pid) {
                            if proc_addr != 0 {
                                dead_notifications.push((proc_addr, holder_port, pid));
                            }
                        }
                    }
                }
            }
        }
        let mut pd_logs: Vec<(u32, u32)> = Vec::new();
        for (notifier_addr, notify_port, new_recv) in pd_notifications {
            static PORT_DESTROYED_LOG_COUNT: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            if notifier_addr != 0 {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if notifier.pid == 1 && PORT_DESTROYED_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 32
                {
                    pd_logs.push((notify_port, new_recv));
                }
            }
            Self::enqueue_port_destroyed_notification(notifier_addr, notify_port, new_recv);
        }
        for (notifier_addr, new_recv) in rescued_wakes {
            let notifier = unsafe { &*(notifier_addr as *const Process) };
            notifier.workqueue.machport_message_arrived(&notifier.ports, new_recv);
            notifier.workqueue.dispatch_manager_message_arrived();
            notifier.xpc.notify();
        }
        for (proc_addr, dead_port, _dead_pid) in dead_notifications {
            let holder = unsafe { &*(proc_addr as *const Process) };
            if let Some(notify_port) = holder.ports.mark_remote_dead(dead_port) {
                let mut msg = vec![0u8; 36];
                // mach_dead_name_notification_t: local bits=0x1200 (SEND_ONCE<<8), size=36, local=notify_port, id=72
                write_u32(&mut msg, 0, 0x1200);
                write_u32(&mut msg, 4, 36);
                write_u32(&mut msg, 8, 0);
                write_u32(&mut msg, 12, notify_port);
                write_u32(&mut msg, 16, 0);
                write_u32(&mut msg, 20, 72);
                msg[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]); // NDR
                write_u32(&mut msg, 32, dead_port);
                let _ = holder.vpm_inbox.push(DeliveredMessage {
                    dest_port: notify_port,
                    bytes: msg,
                    ool_segments: Vec::new(),
                    auxiliary: Vec::new(),
                    sender_pid: 0,
                    sender_uid: 0,
                    sender_tid: 0,
                });
                holder.workqueue.machport_message_arrived(&holder.ports, notify_port);
                holder.workqueue.dispatch_manager_message_arrived();
                holder.xpc.notify();
            }
        }
        for (owner_addr, owner_port) in send_once_notifications {
            Self::enqueue_send_once_notification(owner_addr, owner_port);
        }

        state.bindings.retain(|(p, _), binding| {
            *p != pid && !destroyed_set.contains(&binding.global_id)
        });
        for obj in state.ports.values_mut() {
            obj.send_holders.retain(|(p, _)| *p != pid);
        }
        for gid in released {
            Self::check_owner_no_senders(&state, gid);
        }
        let orphan_kobjects: Vec<GlobalPortId> = state
            .ports
            .iter()
            .filter_map(|(id, obj)| {
                (obj.owner_pid == 0 && obj.send_holders.is_empty()).then_some(*id)
            })
            .collect();
        let mut released_surfaces: Vec<u32> = Vec::new();
        for id in orphan_kobjects {
            state.ports.remove(&id);
            state.fileports.remove(&id);
            state.memory_entries.remove(&id);
            state.parked_ports.remove(&id);
            state.native_port_kinds.remove(&id);
            state.parked_client_event_ports.remove(&id);
            state.parked_services.retain(|_, v| *v != id);
            if let Some(surf_id) = state.iosurface_ports.remove(&id) {
                released_surfaces.push(surf_id);
            }
            if let Some(sem) = state.semaphores.remove(&id) {
                sem.destroy();
            }
        }
        drop(state);
        for (rpid, rport) in deferred_iokit_removals {
            crate::darwin::iokit_sim::remove_port(rpid, rport);
        }
        for (notify_port, new_recv) in pd_logs {
            crate::services::logd::record(
                1,
                crate::services::logd::LogLevel::Default,
                "launchd",
                "runtime",
                &format!(
                    "SimPortDestroyed: dead_pid={pid} -> notifier=1 notify_port=0x{notify_port:x} recv_port=0x{new_recv:x}"
                ),
            );
        }
        for surf_id in released_surfaces {
            crate::iosurface::table().release_global(surf_id);
        }
        self.service_ready.notify_all();
    }

    pub(super) fn enqueue_send_once_notification(owner_addr: usize, owner_port: u32) {
        if owner_addr == 0 || owner_port == 0 {
            return;
        }
        let owner = unsafe { &*(owner_addr as *const Process) };
        if !owner.ports.has_receive(owner_port) {
            return;
        }
        let mut msg = vec![0u8; 24];
        // mach_send_once_notification_t: bare 24-byte header, local bits=0x1200 (MOVE_SEND_ONCE<<8), local=owner_port, id=71
        write_u32(&mut msg, 0, 0x1200);
        write_u32(&mut msg, 4, 24);
        write_u32(&mut msg, 8, 0);
        write_u32(&mut msg, 12, owner_port);
        write_u32(&mut msg, 16, 0);
        write_u32(&mut msg, 20, 71);
        if owner.vpm_inbox.push(DeliveredMessage {
            dest_port: owner_port,
            bytes: msg,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        }) {
            owner.workqueue.machport_message_arrived(&owner.ports, owner_port);
            owner.xpc.notify();
        }
    }

    // SEND_ONCE rights are independent of the ordinary send rights counted by
    // MACH_PORT_RECEIVE_STATUS and MACH_NOTIFY_NO_SENDERS.
    pub(super) fn has_remote_senders(state: &HubState, owner: &Process, port: u32) -> bool {
        let Some(binding) = state.bindings.get(&(owner.pid, port)) else {
            return false;
        };
        state.ports.get(&binding.global_id).is_some_and(|obj| {
            obj.send_holders.iter().any(|&(pid, name)| {
                pid != owner.pid && state.bindings.get(&(pid, name)).is_some_and(|right| {
                    !right.is_send_once && right.global_id == binding.global_id
                })
            })
        })
    }

    pub(crate) fn has_senders(&self, owner: &Process, port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        owner.ports.has_send(port) || Self::has_remote_senders(&state, owner, port)
    }

    pub(super) fn check_no_senders_locked(state: &HubState, owner: &Process, port: u32, sync: u32) {
        let Some((id, notify)) = owner.ports.notification_info(port) else { return };
        if id != MachNotifyId::NoSenders as u32
            || owner.ports.has_send(port)
            || Self::has_remote_senders(state, owner, port)
            || ipc_transport().is_some()
        {
            return;
        }
        let count = owner.ports.mscount(port).unwrap_or(0);
        if count >= sync && owner.ports.take_no_senders(port, notify) {
            crate::darwin::xpc::enqueue_kernel_notification(owner, notify, id, Some(count));
        }
    }

    pub(crate) fn check_no_senders(&self, owner: &Process, port: u32, sync: u32) {
        if !matches!(owner.ports.notification_info(port),
            Some((id, _)) if id == MachNotifyId::NoSenders as u32)
        {
            return;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::check_no_senders_locked(&state, owner, port, sync);
    }

    pub(super) fn check_owner_no_senders(state: &HubState, gid: GlobalPortId) {
        let Some(obj) = state.ports.get(&gid) else { return };
        let Some(&addr) = state.processes.get(&obj.owner_pid) else { return };
        if addr != 0 {
            // Registration pins the process while the hub lock is held.
            let owner = unsafe { &*(addr as *const Process) };
            if owner.ports.has_receive(obj.owner_port) {
                Self::check_no_senders_locked(state, owner, obj.owner_port, 0);
            }
        }
    }

    /// Clean up stale `MachHub` send/binding entries when a process releases its
    /// last right on `port` so recycled `PortTable` names never collide with old
    /// `iokit_sim` or XPC bindings.
    pub fn unbind_deallocated_port(&self, pid: u32, port: u32) {
        if port == 0 || port == u32::MAX {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, port)).copied() else {
            return;
        };
        let mut notify_target = None;
        if let Some(obj) = state.ports.get_mut(&binding.global_id) {
            if obj.owner_pid == pid && obj.owner_port == port {
                return;
            }
            obj.send_holders.retain(|&(p, n)| !(p == pid && n == port));
            if binding.is_send_once && obj.owner_pid != 0 && obj.owner_port != 0 {
                notify_target = Some((obj.owner_pid, obj.owner_port));
            }
        }
        state.bindings.remove(&(pid, port));
        if !binding.is_send_once {
            Self::check_owner_no_senders(&state, binding.global_id);
        }
        if let Some((owner_pid, owner_port)) = notify_target {
            if let Some(&owner_addr) = state.processes.get(&owner_pid) {
                if owner_addr != 0 {
                    Self::enqueue_send_once_notification(owner_addr, owner_port);
                }
            }
        }
    }

    /// Release an unused cross-process `SEND_ONCE` right `(process.pid, name)` and
    /// deliver `MACH_NOTIFY_SEND_ONCE` (71) to the peer receive owner.
    pub fn drop_external_send_once(&self, process: &Process, name: u32) -> Option<u32> {
        if name == 0 || name == u32::MAX {
            return None;
        }
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let binding = state.bindings.get(&(process.pid, name)).copied()?;
            if !binding.is_send_once {
                return None;
            }
            state.bindings.remove(&(process.pid, name));
            let mut owner_target = None;
            if let Some(obj) = state.ports.get_mut(&binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == process.pid && n == name));
                if obj.owner_pid != 0 && obj.owner_port != 0 {
                    owner_target = Some((obj.owner_pid, obj.owner_port));
                }
            }
            if let Some((owner_pid, owner_port)) = owner_target {
                if let Some(&owner_addr) = state.processes.get(&owner_pid) {
                    if owner_addr != 0 {
                        Self::enqueue_send_once_notification(owner_addr, owner_port);
                    }
                }
            }
        }
        let _ = process.ports.deallocate(name);
        Some(0)
    }

    /// Handle teardown of a single receive port `(pid, port)` (`mach_port_destruct` /
    /// `mach_port_destroy` / `mach_port_mod_refs(MACH_PORT_RIGHT_RECEIVE, -1)`).
    ///
    /// If `MACH_NOTIFY_PORT_DESTROYED` (69) is armed on this port pointing to a live
    /// notifier, rescues the port by transferring its receive right to the notifier
    /// (preserving `GlobalPortId`, service bindings, queued messages, and all client
    /// send rights) and returns `true`. Otherwise destroys the port, fires
    /// `MACH_NOTIFY_DEAD_NAME` (72) and `MACH_NOTIFY_SEND_ONCE` (71), and returns
    /// `false`.
    pub fn notify_receive_port_destroyed(
        &self,
        pid: u32,
        port: u32,
        keep_caller_send: bool,
    ) -> bool {
        if port == 0 || port == u32::MAX {
            return false;
        }
        let mut dead_notifications: Vec<(usize, u32, u32)> = Vec::new();
        let mut send_once_notifications: Vec<(usize, u32)> = Vec::new();
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((notifier_pid, notify_port_hex, orig_port)) =
                state.remote_pd_notify.remove(&(pid, port))
            {
                drop(state);
                if let Some(transport) = ipc_transport() {
                    let svc = format!("pd_rescue:{notify_port_hex}:{orig_port:#x}");
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[mach_hub] remote pd_rescue send from={pid}:{port:#x} to={notifier_pid} {svc}"
                        );
                    }
                    let _ = transport.send_mach_msg(0, notifier_pid, &svc, 69, Vec::new());
                }
                return true;
            }
            let Some(binding) = state.bindings.get(&(pid, port)).copied() else {
                return false;
            };
            let is_owner = state
                .ports
                .get(&binding.global_id)
                .is_some_and(|obj| obj.owner_pid == pid && obj.owner_port == port);
            if !is_owner {
                return false;
            }
            let owner_proc_ptr = state.processes.get(&pid).copied().unwrap_or(0);
            let gid = binding.global_id;

            let rescue_target = state.ports.get(&gid).and_then(|obj| {
                let notify_gid = obj.port_destroyed_notify?;
                if notify_gid == gid {
                    return None;
                }
                let notify_obj = state.ports.get(&notify_gid)?;
                if notify_obj.owner_pid == 0 || notify_obj.owner_port == 0 {
                    return None;
                }
                let &notifier_addr = state.processes.get(&notify_obj.owner_pid)?;
                (notifier_addr != 0).then_some((
                    notify_obj.owner_pid,
                    notify_obj.owner_port,
                    notifier_addr,
                ))
            });

            if let Some((notifier_pid, notify_port, notifier_addr)) = rescue_target {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if let Some(obj) = state.ports.get_mut(&gid) {
                    obj.port_destroyed_notify = None;
                }
                let mut deferred_iokit_removals: Vec<(u32, u32)> = Vec::new();
                if let Some(new_recv) = Self::allocate_or_upgrade_receive_locked(
                    &mut state,
                    gid,
                    notifier,
                    Some(&mut deferred_iokit_removals),
                ) {
                    if !keep_caller_send {
                        state.bindings.remove(&(pid, port));
                    }
                    if let Some(obj) = state.ports.get_mut(&gid) {
                        obj.owner_pid = notifier_pid;
                        obj.owner_port = new_recv;
                        if keep_caller_send
                            && notifier_pid != pid
                            && !obj.send_holders.contains(&(pid, port))
                        {
                            obj.send_holders.push((pid, port));
                        }
                    }
                    let mut had_queued = false;
                    if owner_proc_ptr != 0 {
                        let owner_proc = unsafe { &*(owner_proc_ptr as *const Process) };
                        let drained = owner_proc.vpm_inbox.drain_for_port(port);
                        had_queued = !drained.is_empty();
                        for mut queued in drained {
                            if notifier_pid == pid {
                                queued.dest_port = new_recv;
                            } else {
                                self.retranslate_queued_message_locked(
                                    &mut state,
                                    owner_proc,
                                    notifier,
                                    &mut queued,
                                    new_recv,
                                );
                            }
                            let _ = notifier.vpm_inbox.push(queued);
                        }
                    }
                    Self::enqueue_port_destroyed_notification(
                        notifier_addr,
                        notify_port,
                        new_recv,
                    );
                    if had_queued {
                        notifier.workqueue.machport_message_arrived(&notifier.ports, new_recv);
                        notifier.workqueue.dispatch_manager_message_arrived();
                        notifier.xpc.notify();
                    }
                    drop(state);
                    for (rpid, rport) in deferred_iokit_removals {
                        crate::darwin::iokit_sim::remove_port(rpid, rport);
                    }
                    return true;
                }
            }

            state.bindings.remove(&(pid, port));
            state.services.retain(|_, id| *id != gid);
            state.host_special_ports.retain(|_, id| *id != gid);
            if let Some(obj) = state.ports.remove(&gid) {
                for (holder_pid, holder_port) in obj.send_holders {
                    if holder_pid != pid {
                        if let Some(&proc_addr) = state.processes.get(&holder_pid) {
                            if proc_addr != 0 {
                                dead_notifications.push((proc_addr, holder_port, pid));
                            }
                        }
                    }
                    state.bindings.remove(&(holder_pid, holder_port));
                }
            }
            if owner_proc_ptr != 0 {
                let owner_proc = unsafe { &*(owner_proc_ptr as *const Process) };
                for queued in owner_proc.vpm_inbox.drain_for_port(port) {
                    if queued.bytes.len() >= 24 {
                        let qbits = read_u32(&queued.bytes, 0);
                        let rdisp = qbits & 0x1f;
                        let rport = read_u32(&queued.bytes, 8);
                        if rdisp == MACH_MSG_TYPE_MOVE_SEND_ONCE && rport != 0 {
                            if let Some(rb) = state.bindings.remove(&(pid, rport)) {
                                let mut notify_owner = None;
                                if let Some(ro) = state.ports.get_mut(&rb.global_id) {
                                    ro.send_holders.retain(|&(p, n)| !(p == pid && n == rport));
                                    if ro.owner_pid != 0 && ro.owner_port != 0 {
                                        notify_owner = Some((ro.owner_pid, ro.owner_port));
                                    }
                                }
                                if let Some((opid, oport)) = notify_owner {
                                    if let Some(&oaddr) = state.processes.get(&opid) {
                                        if oaddr != 0 {
                                            send_once_notifications.push((oaddr, oport));
                                        }
                                    }
                                }
                            }
                            let _ = owner_proc.ports.deallocate(rport);
                        }
                    }
                }
            }
            for (proc_addr, dead_port, _dead_pid) in dead_notifications {
                let holder = unsafe { &*(proc_addr as *const Process) };
                if let Some(notify_port) = holder.ports.mark_remote_dead(dead_port) {
                    let mut msg = vec![0u8; 36];
                    write_u32(&mut msg, 0, 0x1200);
                    write_u32(&mut msg, 4, 36);
                    write_u32(&mut msg, 8, 0);
                    write_u32(&mut msg, 12, notify_port);
                    write_u32(&mut msg, 16, 0);
                    write_u32(&mut msg, 20, 72);
                    msg[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
                    write_u32(&mut msg, 32, dead_port);
                    let _ = holder.vpm_inbox.push(DeliveredMessage {
                        dest_port: notify_port,
                        bytes: msg,
                        ool_segments: Vec::new(),
                        auxiliary: Vec::new(),
                        sender_pid: 0,
                        sender_uid: 0,
                        sender_tid: 0,
                    });
                    holder.workqueue.machport_message_arrived(&holder.ports, notify_port);
                    holder.workqueue.dispatch_manager_message_arrived();
                    holder.xpc.notify();
                }
            }
            for (owner_addr, owner_port) in send_once_notifications {
                Self::enqueue_send_once_notification(owner_addr, owner_port);
            }
        }
        false
    }

    pub fn set_on_demand_spawner(&self, spawner: Option<OnDemandSpawner>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.spawner = spawner;
    }

    pub fn set_exec_spawner(&self, spawner: Option<OnDemandExecSpawner>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.exec_spawner = spawner;
    }

    pub fn spawn_executable(&self, path: &str) -> Option<u32> {
        let spawner = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.exec_spawner.clone()?
        };
        let handle = spawner(path);
        (handle != 0).then_some(handle as u32)
    }

    pub fn is_process_live(&self, pid: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.processes.contains_key(&pid)
    }

    /// Export a Mach send or receive right from `owner` (`PSPA_SPECIAL` /
    /// `PSPA_REGISTERED_PORTS` / inherited `bootstrap_port`) as a `GlobalPortId`
    /// that can be imported into the spawned/execed child `Process`.
    pub fn export_port_for_spawn(&self, owner: &Process, local_port: u32) -> Option<GlobalPortId> {
        if local_port == 0 {
            return None;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(owner.pid)
            .or_insert(owner as *const Process as usize);
        self.ensure_global_port_locked(&mut state, owner, local_port).ok()
    }

    /// Import a `GlobalPortId` exported during `posix_spawn` into `child` as a
    /// local Mach send right.
    pub fn import_port_from_spawn(&self, child: &Process, global_id: GlobalPortId) -> Option<u32> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .insert(child.pid, child as *const Process as usize);
        let HubState {
            ref mut ports,
            ref mut bindings,
            ..
        } = *state;
        let obj = ports.get_mut(&global_id)?;
        if obj.owner_pid == child.pid && child.ports.has_receive(obj.owner_port) {
            let p = obj.owner_port;
            child.ports.acquire_send(p);
            return Some(p);
        }
        if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
            p == child.pid
                && bindings
                    .get(&(p, n))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && child.ports.has_send(n)
        }) {
            child.ports.acquire_send(existing);
            return Some(existing);
        }
        let new_send = child.ports.construct_send()?;
        obj.send_holders.push((child.pid, new_send));
        bindings.insert(
            (child.pid, new_send),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(new_send)
    }

    /// Resolve a `GlobalPortId` in the spawning process into a cross-process
    /// hub target `(owner_pid, service_name)` so a forked child can send
    /// bootstrap messages to the exact per-job port `launchd` assigned it.
    pub fn remote_target_for_global_id(&self, global_id: GlobalPortId) -> Option<(u32, String)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((pid, svc)) = state.remote_services.get(&global_id) {
            return Some((*pid, svc.clone()));
        }
        let obj = state.ports.get(&global_id)?;
        if obj.owner_pid != 0 && obj.owner_port != 0 {
            return Some((obj.owner_pid, format!("port:{:#x}", obj.owner_port)));
        }
        None
    }

    /// Bind a forked child's `TASK_BOOTSTRAP_PORT` directly to a cross-process
    /// hub target `(target_pid, service_name)` (e.g. `launchd`'s per-job
    /// bootstrap port `port:0xXXXX`).
    pub fn bind_remote_bootstrap_port(
        &self,
        child: &Process,
        target_pid: u32,
        service_name: &str,
    ) -> Option<u32> {
        let local = child.ports.construct_send()?;
        let gid = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .insert(child.pid, child as *const Process as usize);
        state.ports.insert(
            gid,
            PortObject {
                owner_pid: target_pid,
                owner_port: 0,
                send_holders: vec![(child.pid, local)],
                port_destroyed_notify: None,
            },
        );
        state
            .remote_services
            .insert(gid, (target_pid, service_name.to_string()));
        state.bindings.insert(
            (child.pid, local),
            PortBinding {
                global_id: gid,
                is_send_once: false,
            },
        );
        drop(state);
        child.bootstrap_port.store(local, Ordering::Release);
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!(
                "[mach_hub] pid={} bound remote bootstrap -> target={target_pid}:{service_name} local={local:#x}",
                child.pid
            );
        }
        Some(local)
    }

    /// Rebind `pid` to a freshly constructed `Process` across `POSIX_SPAWN_SETEXEC`
    /// (`xpcproxy` -> target daemon/app), clearing stale pre-exec port-name bindings
    /// from `xpcproxy` while preserving `pid` in `MachHub`.
    ///
    /// # Safety
    /// `new_process` must be null or point to a valid, pinned `Process` whose lifetime
    /// exceeds its registration until `unregister_process` or `detach_process_for_exec`.
    pub unsafe fn rebind_process_after_exec(&self, new_process: *const Process) {
        if new_process.is_null() {
            return;
        }
        let pid = (*new_process).pid;
        crate::iosurface::table().cleanup_process(pid, None);
        crate::darwin::iokit_sim::cleanup_process(pid);
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.bindings.retain(|(p, _), _| *p != pid);
        for obj in state.ports.values_mut() {
            obj.send_holders.retain(|(p, _)| *p != pid);
        }
        state.processes.insert(pid, new_process as usize);
    }


    /// Wake `EVFILT_PROC` / signal waiters across live virtual processes when a
    /// virtual process forks, execs, or exits (`parent_pid` receives `SIGCHLD` on exit).
    pub fn notify_process_state_change(&self, parent_pid: u32, is_exit: bool) {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (&pid, &ptr) in &state.processes {
            if ptr == 0 {
                continue;
            }
            let proc_ref = unsafe { &*(ptr as *const Process) };
            proc_ref.workqueue.dispatch_manager_message_arrived();
            proc_ref.workqueue.wake_workers();
            if is_exit && parent_pid != 0 && pid == parent_pid {
                proc_ref.workqueue.deliver_signal(20); // SIGCHLD
                crate::darwin::semwait::notify_signal(proc_ref);
            } else {
                proc_ref.xpc.notify();
            }
        }
    }

}
