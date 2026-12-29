//! Bootstrap service registry (`check_in_service` / `lookup_service`),
//! process role caching, XPC bootstrap helpers, and kernel notifications.

#[cfg(unix)]
use super::relay::ipc_transport;
use super::state::{
    hub_current_tid, hub_now_ms, is_launchd_check_in_routine, is_promoted_service_exe, HubState,
    MachHub, NativeServiceKind, PortBinding, PortObject, TrackedHubGuard, HUB_LOCK_HELD_SINCE_MS,
    HUB_LOCK_HOLDER_LINE, HUB_LOCK_HOLDER_TID, ROLE_CHECKED, ROLE_MOBILEACTIVATIOND,
    ROLE_POSTERBOARD, ROLE_SECURITYD, ROLE_SPRINGBOARD, ROLE_SYSTEM_STATUS,
};
use super::{read_u32, write_u32, DeliveredMessage, GlobalPortId, MACH_MSG_TYPE_MOVE_SEND_ONCE};
use crate::darwin::Process;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl MachHub {
    /// Check in a Mach service on behalf of a virtual daemon process
    /// (`bootstrap_check_in` / `xpc_connection_create_mach_service(..., LISTENER)`).
    /// Returns the newly allocated receive right in `process`'s port space.
    pub fn check_in_service(&self, process: &Process, name: &str) -> Result<u32, u32> {
        if crate::darwin::trace_ctl::bootstrap_enabled(process.pid, Some(name)) {
            eprintln!("[mach_hub] pid={} check_in_service({name})", process.pid);
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Auto-register the calling process if not yet registered.
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);

        // If an earlier live owner already holds this service, reject duplicate check-in.
        if let Some(&existing_id) = state.services.get(name) {
            if let Some(obj) = state.ports.get(&existing_id) {
                if obj.owner_pid == process.pid {
                    return Ok(obj.owner_port);
                }
                if state.processes.contains_key(&obj.owner_pid) {
                    return Err(1103); // BOOTSTRAP_SERVICE_ACTIVE
                }
            }
        }

        let recv_port = process.ports.allocate_receive().ok_or(6u32)?;
        let global_id = self.alloc_global_id();
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: process.pid,
                owner_port: recv_port,
                send_holders: Vec::new(),
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, recv_port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.services.insert(name.to_string(), global_id);
        state.activating.remove(name);
        state.failed_services.remove(name);
        self.service_ready.notify_all();
        drop(state);
        #[cfg(unix)]
        if let Some(transport) = ipc_transport() {
            let _ = transport.register_service(process.pid, name, &format!("port:{recv_port:#x}"));
        }
        Ok(recv_port)
    }

    /// Record that the on-demand daemon backing `name` exited before checking in
    /// so any waiter in `lookup_service` wakes up immediately and subsequent
    /// retries fail fast during the cooldown window.
    pub fn abort_service_activation(&self, name: &str) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.activating.remove(name);
        state.failed_services.insert(name.to_string(), Instant::now());
        self.service_ready.notify_all();
    }

    /// Returns true if a live virtual process has checked in `name`.
    pub fn has_service(&self, name: &str) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .services
            .get(name)
            .and_then(|id| state.ports.get(id))
            .is_some_and(|obj| state.processes.contains_key(&obj.owner_pid))
    }

    /// Look up a Mach service checked in by another virtual process
    /// (`bootstrap_look_up`). Grants a send right in `process`'s port space
    /// bound to the owning daemon's `GlobalPortId`.
    pub fn lookup_service(&self, process: &Process, name: &str) -> Option<u32> {
        if crate::darwin::trace_ctl::bootstrap_enabled(process.pid, Some(name)) {
            eprintln!("[mach_hub] pid={} lookup_service({name})", process.pid);
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);

        if let Some(port) = Self::grant_service_send_locked(&mut state, process, name) {
            return Some(port);
        }

        // In multi-process mode, consult the supervisor's `hub.sock` relay
        // after releasing `MachHub::inner` so peer OS processes can discover
        // each other's checked-in bootstrap services.
        #[cfg(unix)]
        if let Some(transport) = ipc_transport() {
            drop(state);
            if let Ok(Some((remote_pid, _endpoint))) = transport.lookup_service(name) {
                if remote_pid != 0 && remote_pid != process.pid {
                    let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let global_id = match state.services.get(name).copied() {
                        Some(gid) => gid,
                        None => {
                            let gid = self.alloc_global_id();
                            state.ports.insert(
                                gid,
                                PortObject {
                                    owner_pid: remote_pid,
                                    owner_port: 0,
                                    send_holders: Vec::new(),
                                    port_destroyed_notify: None,
                                },
                            );
                            state.services.insert(name.to_string(), gid);
                            state
                                .remote_services
                                .insert(gid, (remote_pid, name.to_string()));
                            gid
                        }
                    };
                    if let Some(proxy_port) =
                        Self::grant_global_send_locked(&mut state, process, global_id)
                    {
                        return Some(proxy_port);
                    }
                }
            }
            state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(port) = Self::grant_service_send_locked(&mut state, process, name) {
                return Some(port);
            }
        }

        // Fail fast if this service's virtual daemon recently crashed or timed out.
        if state
            .failed_services
            .get(name)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return None;
        }

        // If an on-demand daemon spawner is installed, trigger it once and wait
        // briefly for the virtual daemon to call `bootstrap_check_in`.
        // `xpc::send` releases `process.xpc.buffers` before invoking
        // `lookup_service`, so it is safe to release `guestGate` (`wait_leave`)
        // across the spawn and condvar wait.
        // CRITICAL: `_wait_guard` MUST be dropped ONLY AFTER `self.inner` lock
        // is dropped (never acquire `guestGate` while holding `MachHub::inner`,
        // which would AB-BA deadlock with sibling threads holding `guestGate`).
        struct WaitLeaveGuard<'a>(&'a Process, bool);
        impl Drop for WaitLeaveGuard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    if let Some(enter) = self.0.wait_enter {
                        unsafe { enter() };
                    }
                }
            }
        }
        let spawner = state.spawner.clone()?;
        let should_spawn = state
            .activating
            .get(name)
            .is_none_or(|t| t.elapsed() > Duration::from_secs(3));
        if should_spawn {
            state.activating.insert(name.to_string(), Instant::now());
        }
        drop(state);

        let left_gate = if let Some(leave) = process.wait_leave {
            unsafe { leave() };
            true
        } else {
            false
        };
        let _wait_guard = WaitLeaveGuard(process, left_gate);

        // Inner block guarantees `inner_state` (MachHub::inner) is ALWAYS
        // dropped before `_wait_guard` calls `process.wait_enter()`!
        {
            let mut inner_state = if should_spawn {
                let started = spawner(name);
                let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !started {
                    s.activating.remove(name);
                    return None;
                }
                s
            } else {
                self.inner.lock().unwrap_or_else(|e| e.into_inner())
            };

            let timeout = if name.starts_with("com.harmonios.widgetkit.") {
                Duration::from_secs(20)
            } else {
                Duration::from_millis(3500)
            };
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(port) = Self::grant_service_send_locked(&mut inner_state, process, name)
                {
                    drop(inner_state);
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "VPM MachHub lookup ready: pid={} service={} port=0x{:x}",
                            process.pid, name, port
                        ),
                    );
                    return Some(port);
                }
                if inner_state
                    .failed_services
                    .get(name)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
                {
                    return None;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || process.stopping.load(Ordering::Acquire) {
                    inner_state.activating.remove(name);
                    if remaining.is_zero() {
                        inner_state
                            .failed_services
                            .insert(name.to_string(), Instant::now());
                    }
                    return None;
                }
                let (guard, _) = self
                    .service_ready
                    .wait_timeout(inner_state.into_inner(), remaining.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner());
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line!(), Ordering::Release);
                inner_state = TrackedHubGuard { guard: Some(guard) };
            }
        }
    }

    pub(super) fn grant_global_send_locked(
        state: &mut HubState,
        process: &Process,
        global_id: GlobalPortId,
    ) -> Option<u32> {
        let is_parked = state.parked_ports.contains(&global_id);
        let is_remote = state.remote_services.contains_key(&global_id);
        let obj = state.ports.get_mut(&global_id)?;
        if !is_parked && !is_remote && !state.processes.contains_key(&obj.owner_pid) {
            return None;
        }
        // If caller owns the receive right itself, acquire a send ref on its own port.
        if !is_parked && obj.owner_pid == process.pid {
            let local_port = obj.owner_port;
            process.ports.acquire_send(local_port);
            return Some(local_port);
        }
        // Reuse existing non-send-once send binding in caller if still valid.
        if let Some(&(_, existing_port)) = obj.send_holders.iter().find(|&&(p, local)| {
            p == process.pid
                && state
                    .bindings
                    .get(&(p, local))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && process.ports.has_send(local)
        }) {
            process.ports.acquire_send(existing_port);
            return Some(existing_port);
        }
        let send_port = process.ports.construct_send()?;
        obj.send_holders.push((process.pid, send_port));
        state.bindings.insert(
            (process.pid, send_port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(send_port)
    }

    pub(super) fn grant_service_send_locked(
        state: &mut HubState,
        process: &Process,
        name: &str,
    ) -> Option<u32> {
        let global_id = *state.services.get(name)?;
        Self::grant_global_send_locked(state, process, global_id)
    }

    pub(super) fn cached_process_role_locked(state: &mut HubState, pid: u32) -> u8 {
        if pid <= 1 {
            return 0;
        }
        if let Some(&role) = state.process_roles.get(&pid) {
            return role;
        }
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        if exe.is_empty() || exe.ends_with("/xpcproxy") {
            return 0;
        }
        let mut role = ROLE_CHECKED;
        if exe.ends_with("/systemstatusd") {
            role |= ROLE_SYSTEM_STATUS;
            state.system_status_pid = pid;
        } else if exe.ends_with("/SpringBoard") || exe.ends_with("/Carousel") || exe.ends_with("/PineBoard") || exe.ends_with("/BreadBoard") {
            role |= ROLE_SPRINGBOARD;
            state.springboard_pid = pid;
        } else if exe.ends_with("/PosterBoard") {
            role |= ROLE_POSTERBOARD;
            state.posterboard_pid = pid;
        } else if exe.ends_with("/securityd") {
            role |= ROLE_SECURITYD;
        } else if exe.ends_with("/mobileactivationd") {
            role |= ROLE_MOBILEACTIVATIOND;
        }
        state.process_roles.insert(pid, role);
        role
    }

    pub(super) fn extract_xpc_payload(bytes: &[u8], complex: bool) -> Option<&[u8]> {
        if !complex {
            return bytes.get(24..);
        }
        let mut off = 28usize;
        let limit = bytes.len().min(28 + 16 * 16 + 16);
        while off + 4 <= limit {
            if read_u32(bytes, off) == crate::xpc::XPC_MAGIC {
                return bytes.get(off..);
            }
            off += 4;
        }
        None
    }

    pub(super) fn extract_bootstrap_lookup_name(bytes: &[u8], complex: bool) -> Option<&str> {
        let payload = Self::extract_xpc_payload(bytes, complex)?;
        let root = crate::xpc::XpcDecoder::parse_root(payload)?;
        let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
            .and_then(crate::xpc::XpcDecoder::integer);
        if is_launchd_check_in_routine(routine) {
            return None;
        }
        let name = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
            .and_then(crate::xpc::XpcDecoder::string)?
            .trim_end_matches('\0');
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    pub(super) fn is_foreground_requester_pid(pid: u32) -> bool {
        if pid <= 1 {
            return false;
        }
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        if exe.is_empty() {
            return false;
        }
        exe.ends_with("/SpringBoard")
            || exe.ends_with("/Carousel") || exe.ends_with("/PineBoard") || exe.ends_with("/BreadBoard")
            || exe.ends_with("/backboardd")
            || exe.ends_with("/PosterBoard")
            || exe.contains("InputUI")
            || exe.contains("Spotlight.app/")
            || (exe.contains(".app/") && !exe.contains(".appex/"))
            || is_promoted_service_exe(&exe)
    }

    pub(super) fn parked_bootstrap_lookup_service(
        bytes: &[u8],
        complex: bool,
    ) -> Option<(String, NativeServiceKind)> {
        let payload = Self::extract_xpc_payload(bytes, complex)?;
        let root = crate::xpc::XpcDecoder::parse_root(payload)?;
        let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
            .and_then(crate::xpc::XpcDecoder::integer);
        if is_launchd_check_in_routine(routine) {
            return None;
        }
        let name = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
            .and_then(crate::xpc::XpcDecoder::string)?
            .trim_end_matches('\0');
        // First consult the centralized NativeServiceProfile registry (single
        // source of truth shared with `vpm_proc::hm_vpm_prune_uncompiled_launchd_jobs`).
        if let Some((canonical, route)) = crate::services::profile::resolve_mach_service(name) {
            let kind = match route {
                crate::services::profile::NativeServiceRoute::Timed => NativeServiceKind::Timed,
                crate::services::profile::NativeServiceRoute::Notifyd => NativeServiceKind::Notifyd,
                crate::services::profile::NativeServiceRoute::Cfprefsd => {
                    NativeServiceKind::Cfprefsd
                }
                crate::services::profile::NativeServiceRoute::Logd => NativeServiceKind::Logd,
                crate::services::profile::NativeServiceRoute::Containermanagerd => {
                    NativeServiceKind::Containermanagerd
                }
                crate::services::profile::NativeServiceRoute::Parked => NativeServiceKind::Parked,
            };
            return Some((canonical.to_string(), kind));
        }
        match name {
            "com.apple.DeviceAccess.xpc" => Some((
                "com.apple.DeviceAccess.xpc".to_string(),
                NativeServiceKind::Parked,
            )),
            // Disabled/absent hardware & telemetry services: park them so
            // `SpringBoard`, `powerd`, `backboardd`, `chronod`, `dasd`,
            // `profiled`, and `WeatherWidget` never enter
            // `BOOTSTRAP_UNKNOWN_SERVICE` / `SimAbsentStorm` 200ms sleep
            // cascades during boot or touch.
            "com.apple.sleepd.sleepserver"
            | "com.apple.pearld"
            | "com.apple.PerfPowerTelemetryClientRegistrationService"
            | "com.apple.manageddeviced"
            | "com.apple.replicatorservices"
            | "com.apple.locationd.synchronous"
            | "com.apple.NeighborhoodActivityConduitService"
            | "com.apple.geod"
            | "com.apple.kvsd"
            | "com.apple.spotlight.IndexAgent"
            | "com.apple.uiintelligencesupport.agent"
            | "com.apple.email.maild"
            | "com.apple.wirelessperception.session"
            | "com.apple.MobileInstallationHelperService"
            | "com.apple.security.octagon"
            | "com.apple.wifianalyticsd"
            | "com.apple.WirelessCoexManager" => Some((
                name.to_string(),
                NativeServiceKind::Parked,
            )),
            // SVAS preference requests require a value or an error. The generic
            // parked reply supplies neither, trapping the Settings continuation.
            // Let launchd resolve this domain or report an unavailable service.
            _ if name.starts_with("com.apple.assistant.domain.system.settings.") => None,
            _ if name.starts_with("com.apple.assistant.") => {
                Some((name.to_string(), NativeServiceKind::Parked))
            }
            _ if name.starts_with("com.apple.coremedia.") => {
                let is_cam_service = matches!(
                    name,
                    "com.apple.coremedia.cameraviewfinder"
                        | "com.apple.coremedia.capturesession"
                        | "com.apple.coremedia.capturesource"
                        | "com.apple.coremedia.flashlight"
                        | "com.apple.coremedia.capture.deferred.containermanager.xpc"
                        | "com.apple.coremedia.externalstoragedevicemanager.xpc"
                        | "com.apple.coremedia.figvirtualcapturecard.xpc"
                        | "com.apple.coremedia.sandboxserver.xpc"
                );
                if is_cam_service && crate::darwin::vpm_proc::is_camera_provider_enabled() {
                    return None;
                }
                Some((name.to_string(), NativeServiceKind::FigXpc))
            }
            _ => None,
        }
    }

    pub(super) fn consume_sender_send_once_locked(
        state: &mut HubState,
        sender: &Process,
        remote_port: u32,
        remote_binding: PortBinding,
        remote_disp: u32,
    ) {
        if !(remote_binding.is_send_once || remote_disp == MACH_MSG_TYPE_MOVE_SEND_ONCE) {
            return;
        }
        if sender.ports.send_once_target(remote_port).is_some() {
            state.bindings.remove(&(sender.pid, remote_port));
            if let Some(obj) = state.ports.get_mut(&remote_binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == sender.pid && n == remote_port));
            }
            let _ = sender.ports.discard_send_once(remote_port);
        } else if sender.ports.has_receive(remote_port) && !remote_binding.is_send_once {
            let _ = sender.ports.consume_self_send_once(remote_port);
        } else {
            state.bindings.remove(&(sender.pid, remote_port));
            if let Some(obj) = state.ports.get_mut(&remote_binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == sender.pid && n == remote_port));
            }
            let _ = sender.ports.deallocate(remote_port);
        }
    }

    pub(super) fn dealloc_sender_ool(sender: &Process, sender_deallocs: &[(u64, u64)]) {
        if sender_deallocs.is_empty() {
            return;
        }
        if let Some(dealloc) = sender.vm_deallocate {
            for &(addr, sz) in sender_deallocs {
                unsafe {
                    dealloc(sender.host_context, addr, sz);
                }
            }
        }
    }

    pub(super) fn queue_parked_xpc_reply(
        sender: &Process,
        reply_port: u32,
        reply_bytes: Vec<u8>,
        reply_sender_pid: u32,
    ) -> bool {
        let delivered = DeliveredMessage {
            dest_port: reply_port,
            bytes: reply_bytes,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: reply_sender_pid,
            sender_uid: 0,
            sender_tid: if reply_sender_pid == 1 { 1 } else { 0 },
        };
        if !sender.vpm_inbox.push(delivered) {
            return false;
        }
        sender.workqueue.machport_message_arrived(&sender.ports, reply_port);
        sender.workqueue.dispatch_manager_message_arrived();
        sender.xpc.notify();
        true
    }

    /// Enqueue a kernel-originated notification (e.g. `IOSharedDataQueue` HID wakeup)
    /// directly into `target_pid`'s `dest_local_port` and wake its `EVFILT_MACHPORT` workloop.
    pub fn send_kernel_notification(
        &self,
        target_pid: u32,
        dest_local_port: u32,
        msg_bytes: Vec<u8>,
    ) -> bool {
        if dest_local_port == 0 || msg_bytes.len() < 24 {
            return false;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&receiver_addr) = state.processes.get(&target_pid) else {
            return false;
        };
        if receiver_addr == 0 {
            return false;
        }
        let receiver: &Process = unsafe { &*(receiver_addr as *const Process) };
        if !receiver.ports.has_receive(dest_local_port) {
            return false;
        }
        let ok = receiver.vpm_inbox.push(DeliveredMessage {
            dest_port: dest_local_port,
            bytes: msg_bytes,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        });
        if ok {
            receiver.workqueue.machport_message_arrived(&receiver.ports, dest_local_port);
            receiver.workqueue.dispatch_manager_message_arrived();
            receiver.xpc.notify();
        }
        ok
    }

    /// Send a kernel-originated Mach message directly to a registered guest Mach service
    /// (e.g. `com.apple.system.notification_center`), patching `msgh_local_port` to the
    /// service owner's receive port.
    pub fn send_to_registered_service(&self, name: &str, mut msg_bytes: Vec<u8>) -> bool {
        if msg_bytes.len() < 24 {
            return false;
        }
        let target = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&gid) = state.services.get(name) else {
                return false;
            };
            let Some(obj) = state.ports.get(&gid) else {
                return false;
            };
            (obj.owner_pid, obj.owner_port)
        };
        if target.0 == 0 || target.1 == 0 {
            return false;
        }
        write_u32(&mut msg_bytes, 12, target.1);
        self.send_kernel_notification(target.0, target.1, msg_bytes)
    }

    /// Quick check whether `(pid, local_port)` is a cross-virtual-process port
    /// whose receive owner is another live virtual process.
    pub fn is_remote_port(&self, pid: u32, local_port: u32) -> bool {
        if local_port == 0 {
            return false;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, local_port)) else {
            return false;
        };
        if state.task_pids_by_port.contains_key(&binding.global_id)
            || state.memory_entries.contains_key(&binding.global_id)
            || state.iosurface_ports.contains_key(&binding.global_id)
            || state.fileports.contains_key(&binding.global_id)
            || state.semaphores.contains_key(&binding.global_id)
        {
            return false;
        }
        state
            .ports
            .get(&binding.global_id)
            .is_some_and(|obj| obj.owner_pid != 0 && obj.owner_pid != pid)
    }
}
