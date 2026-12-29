//! Core in-memory VPM `mach_msg` / `mach_msg2` message routing.

#[cfg(unix)]
use super::relay::ipc_transport;
use super::state::{
    is_launchd_check_in_routine, record_promoted_fg_service, set_hub_lock_stage, MachHub,
    PortBinding, PortObject, ReplyContext, ROLE_CHECKED, ROLE_MOBILEACTIVATIOND, ROLE_POSTERBOARD,
    ROLE_SECURITYD, ROLE_SPRINGBOARD, ROLE_SYSTEM_STATUS,
};
use super::{
    copyin_result_disposition, read_u32, read_u64, write_u32, write_u64, DeliveredMessage,
    DeliveredOolSegment, GlobalPortId, MACH_MSGH_BITS_COMPLEX, MACH_MSG_GUARDED_PORT_DESCRIPTOR,
    MACH_MSG_OOL_DESCRIPTOR, MACH_MSG_OOL_PORTS_DESCRIPTOR, MACH_MSG_OOL_VOLATILE_DESCRIPTOR,
    MACH_MSG_PORT_DESCRIPTOR, MACH_MSG_TYPE_MAKE_SEND_ONCE, MACH_MSG_TYPE_MOVE_SEND,
    MACH_MSG_TYPE_MOVE_SEND_ONCE, MACH_SEND_INVALID_DATA, MACH_SEND_INVALID_DEST,
    MAX_VPM_MESSAGE_BYTES, MAX_VPM_OOL_BYTES,
};
use crate::darwin::abi::IdentityPort;
use crate::darwin::Process;
use crate::mig::ids::MiscMachRoutine;
use crate::services::locationd::NotifyRoutine;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};

impl MachHub {
    /// Attempt to route a Mach send (`mach_msg` / `mach_msg2`) from `sender`
    /// to another virtual process in the hub.
    ///
    /// Returns:
    /// - `None` if `remote_port` is NOT a cross-process port (caller proceeds
    ///   with normal local/service handling).
    /// - `Some(0)` if delivered to the peer virtual process.
    /// - `Some(mach_err)` if `remote_port` was a cross-process port but the
    ///   send failed (e.g. dead peer or invalid descriptor/memory).
    pub fn try_route_send(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
    ) -> Option<u32> {
        self.try_route_send_with_header(sender, msg_address, msg_size, auxiliary, None)
    }

    pub fn try_route_send_with_header(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
        header_override: Option<[u32; 6]>,
    ) -> Option<u32> {
        self.try_route_send_with_mode(
            sender,
            msg_address,
            msg_size,
            auxiliary,
            header_override,
            true,
        )
    }

    pub(super) fn try_route_send_with_mode(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
        header_override: Option<[u32; 6]>,
        sim_mode: bool,
    ) -> Option<u32> {
        if msg_address == 0 || !(24..=MAX_VPM_MESSAGE_BYTES).contains(&msg_size) {
            return None;
        }
        let read = sender.copy_in?;
        let mut header = [0u8; 24];
        if unsafe {
            read(
                sender.host_context,
                msg_address,
                header.as_mut_ptr(),
                header.len(),
            )
        } != 0
        {
            return None;
        }
        let mem_remote = read_u32(&header, 8);
        let apply_override = header_override.filter(|hdr| mem_remote == 0 && hdr[2] != 0);
        let remote_port = match apply_override {
            Some(hdr) => hdr[2],
            None => mem_remote,
        };
        if remote_port == 0 {
            return None;
        }
        if !sim_mode {
            // Fast check without copying full body if not a cross-process port.
            if !self.is_remote_port(sender.pid, remote_port) {
                return None;
            }
        } else {
            // Exclude kernel identity / MIG / IOKit service ports so synchronous kernel RPCs
            // never get routed into user message queues. Check live `state.bindings` BEFORE
            // `is_iokit_port` so a recycled port slot previously used as an IOKit handle can
            // never shadow a bound cross-VPM Mach service port.
            if IdentityPort::from_raw(remote_port).is_some()
                || remote_port == sender.clock_port.load(Ordering::Acquire)
                || remote_port == sender.io_main_port.load(Ordering::Acquire)
                || remote_port == sender.io_registry_port.load(Ordering::Acquire)
                || remote_port == sender.io_display_service_port.load(Ordering::Acquire)
                || sender.thread_objects.is_live(remote_port)
                || sender.is_known_thread_port(remote_port)
            {
                return None;
            }
            enum SimPortCheck {
                NotRoutable,
                BoundOk,
                Unbound,
            }
            let mut hub_dead_log: Option<(u32, u64, String)> = None;
            let check = {
                let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(b) = state.bindings.get(&(sender.pid, remote_port)) {
                    if state.task_pids_by_port.contains_key(&b.global_id)
                        || state.memory_entries.contains_key(&b.global_id)
                        || state.iosurface_ports.contains_key(&b.global_id)
                        || state.fileports.contains_key(&b.global_id)
                        || state.semaphores.contains_key(&b.global_id)
                    {
                        SimPortCheck::NotRoutable
                    } else {
                        let ok = state.parked_ports.contains(&b.global_id)
                            || state
                                .ports
                                .get(&b.global_id)
                                .is_some_and(|o| o.owner_pid != 0);
                        if !ok && sim_mode {
                            let msg_id = match apply_override {
                                Some(hdr) if hdr[0] != 0 => hdr[5],
                                _ => read_u32(&header, 20),
                            };
                            if msg_id == 0x7730_3074 || msg_id == 0x7749_4e74 {
                                let svc = state
                                    .port_lookup_names
                                    .get(&b.global_id)
                                    .cloned()
                                    .unwrap_or_else(|| "?".to_string());
                                hub_dead_log = Some((msg_id, b.global_id.0, svc));
                            }
                        }
                        if ok {
                            SimPortCheck::BoundOk
                        } else {
                            SimPortCheck::NotRoutable
                        }
                    }
                } else {
                    SimPortCheck::Unbound
                }
            };
            if let Some((msg_id, gid, svc)) = hub_dead_log {
                crate::darwin::xpc::console_line(
                    sender,
                    format_args!(
                        "SimSendFail(hub-dead): pid={} id=0x{msg_id:x} remote=0x{remote_port:x} gid={gid} svc={svc}",
                        sender.pid
                    ),
                );
            }
            // Release `self.inner` BEFORE calling into `iokit_sim` to preserve
            // strict lock ordering and prevent 3-thread RWLock AB-BA deadlocks.
            match check {
                SimPortCheck::NotRoutable => return None,
                SimPortCheck::BoundOk => {}
                SimPortCheck::Unbound => {
                    if crate::darwin::iokit_sim::is_iokit_port(sender, remote_port) {
                        return None;
                    }
                    if !(sender.ports.has_receive(remote_port)
                        || sender.ports.send_once_target(remote_port).is_some())
                    {
                        return None;
                    }
                }
            }
        }

        // Copy full inline message bytes from sender memory.
        let mut bytes = vec![0u8; msg_size];
        if unsafe {
            read(
                sender.host_context,
                msg_address,
                bytes.as_mut_ptr(),
                msg_size,
            )
        } != 0
        {
            return Some(MACH_SEND_INVALID_DATA);
        }
        // Normalize msgh_size (and apply scalar mach_msg2 register header overrides
        // matching XNU mach_msg2_trap ONLY when the user buffer header has
        // zero msgh_remote_port, keeping populated in-memory headers authoritative).
        if let Some(hdr) = apply_override {
            if hdr[0] != 0 {
                write_u32(&mut bytes, 0, hdr[0]);
                write_u32(
                    &mut bytes,
                    4,
                    if hdr[1] != 0 { hdr[1] } else { msg_size as u32 },
                );
                write_u32(&mut bytes, 8, hdr[2]);
                write_u32(&mut bytes, 12, hdr[3]);
                write_u32(&mut bytes, 16, hdr[4]);
                write_u32(&mut bytes, 20, hdr[5]);
            }
        }
        write_u32(&mut bytes, 4, msg_size as u32);

        // Pre-copy OOL buffers from sender address space BEFORE acquiring `self.inner`
        // so copying up to 4 MiB OOL payloads never blocks other virtual processes.
        let orig_bits = read_u32(&bytes, 0);
        let complex = orig_bits & MACH_MSGH_BITS_COMPLEX != 0;
        let mut pre_ool_payloads: VecDeque<Vec<u8>> = VecDeque::new();
        let mut sender_deallocs: Vec<(u64, u64)> = Vec::new();
        if complex {
            if bytes.len() < 28 {
                return Some(MACH_SEND_INVALID_DATA);
            }
            let desc_count = read_u32(&bytes, 24) as usize;
            let mut offset = 28usize;
            for _ in 0..desc_count {
                if offset + 12 > bytes.len() {
                    return Some(MACH_SEND_INVALID_DATA);
                }
                let desc_type = bytes[offset + 11];
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => {
                        offset += 12;
                    }
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        offset += 16;
                    }
                    MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let ool_addr = read_u64(&bytes, offset);
                        let ool_dealloc = bytes[offset + 8] != 0;
                        let mut ool_size = read_u32(&bytes, offset + 12) as usize;
                        // Some iOS 27 MIG servers (notably wifid reply 0x110a2 for 0x1103e)
                        // zero `ool.address` when returning no payload but leave `ool.size`
                        // at MIG's 0xAAAAAAAA fill pattern. Normalize it to an empty OOL
                        // descriptor instead of failing mach_msg2_trap with
                        // MACH_SEND_INVALID_DATA (which aborts _dispatch_mach_mig_demux).
                        if ool_addr == 0 && ool_size == 0xaaaa_aaaa {
                            write_u32(&mut bytes, offset + 12, 0);
                            ool_size = 0;
                        }
                        if ool_size > MAX_VPM_OOL_BYTES {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let mut ool_data = vec![0u8; ool_size];
                        if ool_size > 0 {
                            let rc = if ool_addr == 0 {
                                0xffff
                            } else {
                                unsafe {
                                    read(
                                        sender.host_context,
                                        ool_addr,
                                        ool_data.as_mut_ptr(),
                                        ool_size,
                                    )
                                }
                            };
                            if rc != 0 {
                                return Some(MACH_SEND_INVALID_DATA);
                            }
                            if ool_dealloc {
                                sender_deallocs.push((ool_addr, ool_size as u64));
                            }
                        }
                        pre_ool_payloads.push_back(ool_data);
                        offset += 16;
                    }
                    MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let ool_addr = read_u64(&bytes, offset);
                        let ool_dealloc = bytes[offset + 8] != 0;
                        let count = read_u32(&bytes, offset + 12) as usize;
                        let byte_len = count.saturating_mul(4);
                        if byte_len > MAX_VPM_OOL_BYTES {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let mut raw_ports = vec![0u8; byte_len];
                        if byte_len > 0 {
                            let rc = if ool_addr == 0 {
                                0xffff
                            } else {
                                unsafe {
                                    read(
                                        sender.host_context,
                                        ool_addr,
                                        raw_ports.as_mut_ptr(),
                                        byte_len,
                                    )
                                }
                            };
                            if rc != 0 {
                                return Some(MACH_SEND_INVALID_DATA);
                            }
                            if ool_dealloc {
                                sender_deallocs.push((ool_addr, byte_len as u64));
                            }
                        }
                        pre_ool_payloads.push_back(raw_ports);
                        offset += 16;
                    }
                    _ => {
                        return Some(MACH_SEND_INVALID_DATA);
                    }
                }
            }
        }

        // Pre-evaluate parked bootstrap lookup (which may check `sleepd` on disk)
        // BEFORE acquiring `self.inner` so no filesystem syscalls run under the global lock.
        let pre_local_disp = (orig_bits >> 8) & 0x1f;
        let pre_local_port = read_u32(&bytes, 12);
        let pre_msg_id = read_u32(&bytes, 20);
        let pre_parked_lookup = if sim_mode
            && (pre_msg_id == 0x4000_0324 || pre_msg_id == 0x4000_00cf)
            && pre_local_port != 0
            && pre_local_disp != 0
        {
            let parked = Self::parked_bootstrap_lookup_service(&bytes, complex);
            if parked.is_none() {
                // Dynamic XPC-dependency-aware VA slot promotion: when a foreground
                // interactive process (SpringBoard, backboardd, InputUI, Spotlight,
                // PosterBoard, or any .app/) looks up a MachService, promote that
                // service for 20s so `fg-reserved` cannot deadlock the UI thread.
                if let Some(svc_name) = Self::extract_bootstrap_lookup_name(&bytes, complex) {
                    if Self::is_foreground_requester_pid(sender.pid) {
                        record_promoted_fg_service(svc_name);
                    }
                }
            }
            parked
        } else {
            None
        };

        // Pre-fetch sender effective UID BEFORE acquiring `self.inner` so
        // `vpm_proc::proc_table` is never acquired while holding `MachHub::inner`.
        let sender_uid = crate::darwin::vpm_proc::effective_uid(sender);

        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        set_hub_lock_stage(1);
        state
            .processes
            .entry(sender.pid)
            .or_insert(sender as *const Process as usize);

        let remote_binding = if let Some(&b) = state.bindings.get(&(sender.pid, remote_port)) {
            b
        } else if sim_mode {
            if sender.pid == 1 && pre_msg_id == 0x2000_0000 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!(
                    "[mach_hub] pid=1 send_msg reply remote={remote_port:#x} NOT in bindings (has_recv={} send_once={:?})",
                    sender.ports.has_receive(remote_port),
                    sender.ports.send_once_target(remote_port),
                );
            }
            if let Some(target) = sender.ports.send_once_target(remote_port) {
                let Ok(gid) = self.ensure_global_port_locked(&mut state, sender, target) else {
                    return Some(MACH_SEND_INVALID_DEST);
                };
                if let Some(obj) = state.ports.get_mut(&gid) {
                    obj.send_holders.push((sender.pid, remote_port));
                }
                let b = PortBinding {
                    global_id: gid,
                    is_send_once: true,
                };
                state.bindings.insert((sender.pid, remote_port), b);
                b
            } else if sender.ports.has_receive(remote_port) {
                let Ok(gid) = self.ensure_global_port_locked(&mut state, sender, remote_port)
                else {
                    return Some(MACH_SEND_INVALID_DEST);
                };
                PortBinding {
                    global_id: gid,
                    is_send_once: false,
                }
            } else {
                return Some(MACH_SEND_INVALID_DEST);
            }
        } else {
            return Some(MACH_SEND_INVALID_DEST);
        };
        if (pre_msg_id == 0x2d51 || pre_msg_id == 0x2d52)
            && crate::darwin::trace_ctl::bootstrap_enabled(sender.pid, None)
        {
            eprintln!(
                "[mach_hub] trace 0x{pre_msg_id:x} pid={} remote={remote_port:#x} local={pre_local_port:#x} complex={complex} parked={} gid={}",
                sender.pid,
                state.parked_ports.contains(&remote_binding.global_id),
                remote_binding.global_id.0
            );
        }
        set_hub_lock_stage(2);
        #[cfg(unix)]
        if let Some((target_pid, service_name)) =
            state.remote_services.get(&remote_binding.global_id).cloned()
        {
            // Intercept built-in pure-Rust system services (logd, notifyd, cfprefsd,
            // timed, etc.) locally instead of forwarding their lookup to a remote
            // launchd that hasn't spawned xpcproxy for them.
            let intercept_native_lookup =
                sim_mode && target_pid == 1 && pre_parked_lookup.is_some();
            if intercept_native_lookup
                && crate::darwin::trace_ctl::bootstrap_enabled(
                    sender.pid,
                    pre_parked_lookup.as_ref().map(|(s, _)| s.as_str()),
                )
            {
                if let Some((ref svc, ref kind)) = pre_parked_lookup {
                    eprintln!(
                        "[mach_hub] intercept_native_lookup from={} svc={svc} kind={kind:?}",
                        sender.pid
                    );
                }
            }
            if !intercept_native_lookup {
                if let Some(transport) = ipc_transport() {
                    return self.route_remote_port_send(
                        state,
                        transport,
                        sender,
                        target_pid,
                        service_name,
                        remote_port,
                        remote_binding,
                        orig_bits,
                        pre_msg_id,
                        pre_local_port,
                        pre_local_disp,
                        complex,
                        bytes,
                        pre_ool_payloads,
                        sender_deallocs,
                    );
                }
            }
        }
        if state.parked_ports.contains(&remote_binding.global_id) {
            return self.route_parked_port_send(
                state,
                sender,
                remote_port,
                remote_binding,
                orig_bits,
                complex,
                bytes,
                pre_ool_payloads,
                sender_deallocs,
            );
        }

        let Some((dest_pid, dest_local_port)) = state
            .ports
            .get(&remote_binding.global_id)
            .map(|o| (o.owner_pid, o.owner_port))
        else {
            return Some(MACH_SEND_INVALID_DEST);
        };
        if !sim_mode && dest_pid == sender.pid {
            return None;
        }
        let remote_disp = orig_bits & 0x1f;
        let local_disp = (orig_bits >> 8) & 0x1f;
        let orig_local_port = read_u32(&bytes, 12);
        let msg_id = read_u32(&bytes, 20);

        if sim_mode
            && dest_pid == 1
            && (msg_id == 0x4000_0324 || msg_id == 0x4000_00cf)
            && orig_local_port != 0
            && local_disp != 0
        {
            if let Some((parked_name, svc_kind)) = pre_parked_lookup {
                if !state.services.contains_key(parked_name.as_str()) {
                    let parked_gid =
                        if let Some(&gid) = state.parked_services.get(parked_name.as_str()) {
                            gid
                        } else {
                            let gid = self.alloc_global_id();
                            state.ports.insert(
                                gid,
                                PortObject {
                                    owner_pid: 0,
                                    owner_port: 0,
                                    send_holders: Vec::new(),
                                    port_destroyed_notify: None,
                                },
                            );
                            state.parked_ports.insert(gid);
                            state.native_port_kinds.insert(gid, svc_kind);
                            state.port_lookup_names.insert(gid, parked_name.clone());
                            state.parked_services.insert(parked_name, gid);
                        gid
                    };
                    if let Some(send_port) =
                        Self::grant_global_send_locked(&mut state, sender, parked_gid)
                    {
                        Self::consume_sender_send_once_locked(
                            &mut state,
                            sender,
                            remote_port,
                            remote_binding,
                            remote_disp,
                        );
                        let mut reply_buf = [0u8; 512];
                        // In simulator mode both `TASK_AUDIT_TOKEN` and
                        // `encode_trailer_explicit` report `pidversion = 1`.
                        // Passing `sender.thread_id` causes `libxpc` to abort
                        // with "request originated from a different execcnt".
                        let len = crate::xpc::XpcEncoder::build_bootstrap_service_reply(
                            &mut reply_buf,
                            orig_local_port,
                            send_port,
                            sender.pid,
                            1,
                        );
                        write_u32(&mut reply_buf, 20, 0x2000_0000);
                        // Spoof `launchd` (pid=1) in the audit trailer so privileged
                        // `libxpc` bootstrap pipes (`_xpc_pipe_routine_with_flags`)
                        // accept the reply instead of trapping with SIGTRAP.
                        drop(state);
                        if Self::queue_parked_xpc_reply(
                            sender,
                            orig_local_port,
                            reply_buf[..len].to_vec(),
                            1,
                        ) {
                            Self::dealloc_sender_ool(sender, &sender_deallocs);
                            return Some(0);
                        }
                        return Some(MACH_SEND_INVALID_DEST);
                    }
                }
            }
        }

        let receiver: &Process = if dest_pid == sender.pid {
            sender
        } else {
            let Some(&receiver_addr) = state.processes.get(&dest_pid) else {
                return Some(MACH_SEND_INVALID_DEST);
            };
            if receiver_addr == 0 {
                return Some(MACH_SEND_INVALID_DEST);
            }
            // SAFETY: `receiver_addr` is live and non-null for the entire duration we hold `state`.
            unsafe { &*(receiver_addr as *const Process) }
        };

        // 1. Translate sender's reply port (`msgh_local_port`) into receiver's
        //    `msgh_remote_port` per XNU `ipc_kmsg_copyout_header`.
        if orig_local_port != 0 && local_disp != 0 && sim_mode {
            if state.last_reply_context.len() >= 4096 {
                state.last_reply_context.clear();
            }
            state.last_reply_context.insert(
                (sender.pid, orig_local_port),
                ReplyContext {
                    dest_pid,
                    dest_local_port,
                    dest_global_id: remote_binding.global_id,
                    msg_id,
                },
            );
        }
        set_hub_lock_stage(3);
        let mut rollback_ports: Vec<(GlobalPortId, u32)> = Vec::new();
        let mut deferred_iokit_removals: Vec<(u32, u32)> = Vec::new();
        let (rx_remote_port, rx_remote_disp) = if orig_local_port != 0 && local_disp != 0 {
            match self.translate_port_right_locked_tracked(
                &mut state,
                sender,
                receiver,
                orig_local_port,
                local_disp,
                &mut rollback_ports,
                &mut deferred_iokit_removals,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    Self::rollback_translated_ports_locked(&mut state, receiver, &rollback_ports);
                    drop(state);
                    for (rpid, rport) in deferred_iokit_removals {
                        crate::darwin::iokit_sim::remove_port(rpid, rport);
                    }
                    crate::darwin::xpc::console_line(
                        sender,
                        format_args!(
                            "SimMachRightErr: pid={} -> pid={} port=0x{:x} disp={} ptype={:?} err=0x{:x}",
                            sender.pid,
                            dest_pid,
                            orig_local_port,
                            local_disp,
                            sender.ports.port_type(orig_local_port),
                            err
                        ),
                    );
                    return Some(err);
                }
            }
        } else {
            (0, 0)
        };

        let rx_local_disp = match remote_disp {
            MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSG_TYPE_MAKE_SEND_ONCE => {
                MACH_MSG_TYPE_MOVE_SEND_ONCE
            }
            _ => MACH_MSG_TYPE_MOVE_SEND,
        };

        // Rewrite Mach header with swapped remote/local ports & dispositions.
        let new_bits = (orig_bits & MACH_MSGH_BITS_COMPLEX)
            | (rx_local_disp << 8)
            | (rx_remote_disp & 0x1f);
        write_u32(&mut bytes, 0, new_bits);
        write_u32(&mut bytes, 8, rx_remote_port);
        write_u32(&mut bytes, 12, dest_local_port);

        // 2. Translate complex descriptors (ports, pre-copied OOL buffers, OOL port arrays).
        set_hub_lock_stage(4);
        let mut ool_segments = Vec::new();
        let mut first_translated_rx_port = 0u32;
        if complex {
            let desc_count = read_u32(&bytes, 24) as usize;
            let mut offset = 28usize;
            for _ in 0..desc_count {
                let desc_type = bytes[offset + 11];
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => {
                        let p_name = read_u32(&bytes, offset);
                        let p_disp = u32::from(bytes[offset + 10]);
                        match self.translate_port_right_locked_tracked(
                            &mut state,
                            sender,
                            receiver,
                            p_name,
                            p_disp,
                            &mut rollback_ports,
                            &mut deferred_iokit_removals,
                        ) {
                            Ok((new_name, new_disp)) => {
                                if first_translated_rx_port == 0 && new_name != 0 {
                                    first_translated_rx_port = new_name;
                                }
                                write_u32(&mut bytes, offset, new_name);
                                bytes[offset + 10] = new_disp as u8;
                            }
                            Err(err) => {
                                Self::rollback_translated_ports_locked(
                                    &mut state,
                                    receiver,
                                    &rollback_ports,
                                );
                                drop(state);
                                for (rpid, rport) in deferred_iokit_removals {
                                    crate::darwin::iokit_sim::remove_port(rpid, rport);
                                }
                                crate::darwin::xpc::console_line(
                                    sender,
                                    format_args!(
                                        "SimMachRightErr: pid={} -> pid={} port=0x{:x} disp={} ptype={:?} err=0x{:x}",
                                        sender.pid,
                                        dest_pid,
                                        p_name,
                                        p_disp,
                                        sender.ports.port_type(p_name),
                                        err
                                    ),
                                );
                                return Some(err);
                            }
                        }
                        offset += 12;
                    }
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                        let p_name = read_u32(&bytes, offset + 12);
                        let p_disp = u32::from(bytes[offset + 10]);
                        match self.translate_port_right_locked_tracked(
                            &mut state,
                            sender,
                            receiver,
                            p_name,
                            p_disp,
                            &mut rollback_ports,
                            &mut deferred_iokit_removals,
                        ) {
                            Ok((new_name, new_disp)) => {
                                write_u32(&mut bytes, offset + 12, new_name);
                                bytes[offset + 10] = new_disp as u8;
                            }
                            Err(err) => {
                                Self::rollback_translated_ports_locked(
                                    &mut state,
                                    receiver,
                                    &rollback_ports,
                                );
                                drop(state);
                                for (rpid, rport) in deferred_iokit_removals {
                                    crate::darwin::iokit_sim::remove_port(rpid, rport);
                                }
                                crate::darwin::xpc::console_line(
                                    sender,
                                    format_args!(
                                        "SimMachRightErr: pid={} -> pid={} port=0x{:x} disp={} ptype={:?} err=0x{:x}",
                                        sender.pid,
                                        dest_pid,
                                        p_name,
                                        p_disp,
                                        sender.ports.port_type(p_name),
                                        err
                                    ),
                                );
                                return Some(err);
                            }
                        }
                        offset += 16;
                    }
                    MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                        let ool_copy = bytes[offset + 9];
                        let ool_data = pre_ool_payloads.pop_front().unwrap_or_default();
                        // Receiver owns virtual-copy OOL pages mapped at copyout.
                        bytes[offset + 8] = u8::from(ool_copy == 1);
                        write_u64(&mut bytes, offset, 0);
                        ool_segments.push(DeliveredOolSegment {
                            descriptor_address_offset: offset,
                            data: ool_data,
                        });
                        offset += 16;
                    }
                    MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                        let p_disp = u32::from(bytes[offset + 10]);
                        let count = read_u32(&bytes, offset + 12) as usize;
                        let mut raw_ports = pre_ool_payloads.pop_front().unwrap_or_default();
                        let mut out_disp = copyin_result_disposition(p_disp).unwrap_or(p_disp);
                        for i in 0..count {
                            let p_name = read_u32(&raw_ports, i * 4);
                            match self.translate_port_right_locked_tracked(
                                &mut state,
                                sender,
                                receiver,
                                p_name,
                                p_disp,
                                &mut rollback_ports,
                                &mut deferred_iokit_removals,
                            ) {
                                Ok((new_name, new_disp)) => {
                                    write_u32(&mut raw_ports, i * 4, new_name);
                                    if p_name != 0 {
                                        out_disp = new_disp;
                                    }
                                }
                                Err(err) => {
                                    Self::rollback_translated_ports_locked(
                                        &mut state,
                                        receiver,
                                        &rollback_ports,
                                    );
                                    drop(state);
                                    for (rpid, rport) in deferred_iokit_removals {
                                        crate::darwin::iokit_sim::remove_port(rpid, rport);
                                    }
                                    crate::darwin::xpc::console_line(
                                        sender,
                                        format_args!(
                                            "SimMachRightErr: pid={} -> pid={} port=0x{:x} disp={} ptype={:?} err=0x{:x}",
                                            sender.pid,
                                            dest_pid,
                                            p_name,
                                            p_disp,
                                            sender.ports.port_type(p_name),
                                            err
                                        ),
                                    );
                                    return Some(err);
                                }
                            }
                        }
                        bytes[offset + 10] = out_disp as u8;
                        write_u64(&mut bytes, offset, 0);
                        ool_segments.push(DeliveredOolSegment {
                            descriptor_address_offset: offset,
                            data: raw_ports,
                        });
                        offset += 16;
                    }
                    _ => {
                        Self::rollback_translated_ports_locked(
                            &mut state,
                            receiver,
                            &rollback_ports,
                        );
                        drop(state);
                        for (rpid, rport) in deferred_iokit_removals {
                            crate::darwin::iokit_sim::remove_port(rpid, rport);
                        }
                        return Some(MACH_SEND_INVALID_DATA);
                    }
                }
            }
        }

        // 3. Consume sender's send-once right if this was a one-shot reply.
        set_hub_lock_stage(5);
        Self::consume_sender_send_once_locked(
            &mut state,
            sender,
            remote_port,
            remote_binding,
            remote_disp,
        );

        // 4. Deliver into receiver's VPM inbox and wake receiver's mach_msg +
        //    kevent(EVFILT_MACHPORT) workloop!
        //    All external diagnostics, `vpm_proc`, `locationd`, `flight`, and
        //    `xpc::console_line` calls are deferred until AFTER `drop(state)` so
        //    `MachHub::inner` never nests with external subsystem locks.
        const LOG_VPM_IPC: bool = false;
        static ROUTE_LOG_COUNT: AtomicU64 = AtomicU64::new(0);
        let route_log_snapshot = if LOG_VPM_IPC && ROUTE_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 60 {
            Some((read_u32(&bytes, 20), read_u32(&bytes, 0), bytes.len()))
        } else {
            None
        };
        let cached_sender_role = if sender.pid <= 1 {
            Some(0u8)
        } else {
            state.process_roles.get(&sender.pid).copied()
        };
        let cached_dest_role = if dest_pid <= 1 {
            Some(0u8)
        } else {
            state.process_roles.get(&dest_pid).copied()
        };
        let sender_role = cached_sender_role.unwrap_or(0);
        let dest_role = cached_dest_role.unwrap_or(0);
        let need_cache_sender_role = cached_sender_role.is_none();
        let need_cache_dest_role = cached_dest_role.is_none();
        let mut hot_pair_log: Option<(u32, String, usize, Vec<u8>)> = None;
        let mut ca_reply_err_log: Option<(u32, i32, usize)> = None;
        {
            let msg_id = read_u32(&bytes, 20);
            // Track launchd XPC lookup/checkin service names only on bootstrap lookup/checkin requests.
            if dest_pid == 1
                && rx_remote_port != 0
                && (msg_id == 0x4000_0324 || msg_id == 0x4000_0327)
                && state.pending_lookups.len() < 512
            {
                let name_hint = bytes
                    .windows(5)
                    .position(|w| w == b"name\0")
                    .and_then(|p| {
                        let tail = &bytes[p + 5..];
                        tail.windows(10).position(|w| w == b"com.apple.").map(|q| &tail[q..])
                    })
                    .or_else(|| {
                        bytes
                            .windows(10)
                            .position(|w| w == b"com.apple.")
                            .map(|q| &bytes[q..])
                    })
                    .map(|slice| {
                        let end = slice
                            .iter()
                            .position(|&b| !(0x21..=0x7e).contains(&b))
                            .unwrap_or(slice.len())
                            .min(64);
                        String::from_utf8_lossy(&slice[..end]).into_owned()
                    });
                if let Some(svc) = name_hint {
                    if let Some(gid) = state.bindings.get(&(1, rx_remote_port)).map(|b| b.global_id) {
                        state.pending_lookups.insert(gid, svc);
                    }
                }
            } else if sender.pid == 1 {
                if let Some(svc) = state.pending_lookups.remove(&remote_binding.global_id) {
                    let mut svc_hash: u64 = 0xcbf2_9ce4_8422_2325;
                    for &b in svc.as_bytes() {
                        svc_hash ^= u64::from(b);
                        svc_hash = svc_hash.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    if first_translated_rx_port != 0 {
                        state.absent_lookup_rates.remove(&(dest_pid, svc_hash));
                        if state.port_lookup_names.len() < 4096 {
                            if let Some(gid) = state
                                .bindings
                                .get(&(dest_pid, first_translated_rx_port))
                                .map(|b| b.global_id)
                            {
                                state.port_lookup_names.insert(gid, svc);
                            }
                        }
                    } else {
                        let has_error = Self::extract_xpc_payload(&bytes, complex)
                            .and_then(crate::xpc::XpcDecoder::parse_root)
                            .and_then(|root| {
                                crate::xpc::XpcDecoder::dictionary_get(root, b"error")
                            })
                            .and_then(crate::xpc::XpcDecoder::integer)
                            .is_some_and(|e| e != 0);
                        if has_error {
                            let now = std::time::Instant::now();
                            if state.absent_lookup_rates.len() > 1024 {
                                state
                                    .absent_lookup_rates
                                    .retain(|_, (t, _)| now.duration_since(*t).as_secs() < 5);
                            }
                            let entry = state
                                .absent_lookup_rates
                                .entry((dest_pid, svc_hash))
                                .or_insert((now, 0));
                            if now.duration_since(entry.0).as_secs() >= 2 {
                                entry.0 = now;
                                entry.1 = 1;
                            } else {
                                entry.1 = entry.1.saturating_add(1);
                            }
                        }
                    }
                }
            }
            if state.hot_pair_logged < 8 {
                let now = std::time::Instant::now();
                let expired = state
                    .hot_pair_window_start
                    .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_secs(2));
                if expired {
                    state.hot_pair_window_start = Some(now);
                    state.hot_pair_counts.clear();
                }
                let cnt = state
                    .hot_pair_counts
                    .entry((sender.pid, dest_pid))
                    .or_insert(0);
                *cnt = cnt.saturating_add(1);
                if *cnt == 300 {
                    state.hot_pair_logged = state.hot_pair_logged.saturating_add(1);
                    let svc = state
                        .port_lookup_names
                        .get(&remote_binding.global_id)
                        .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
                        .cloned()
                        .unwrap_or_else(|| "?".to_string());
                    let end = bytes.len().min(192);
                    let sample = bytes.get(24..end).unwrap_or(&[]).to_vec();
                    hot_pair_log = Some((msg_id, svc, bytes.len(), sample));
                }
            }
            if (msg_id == 0x7730_3074 || msg_id == 0x7749_4e74) && first_translated_rx_port != 0 {
                Self::propagate_conn_service_name_locked(
                    &mut state,
                    remote_binding.global_id,
                    dest_pid,
                    first_translated_rx_port,
                );
            }
            if (0x9d6c..=0x9dce).contains(&msg_id) && bytes.len() >= 36 {
                let retcode = read_u32(&bytes, 32) as i32;
                if retcode != 0 {
                    ca_reply_err_log = Some((msg_id, retcode, bytes.len()));
                }
            }
        }
        let mut to_launchd_log: Option<(u64, u32, usize, String)> = None;
        if dest_pid == 1 && sender.pid > 1 {
            static TO_L_CNT: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = TO_L_CNT.fetch_add(1, Ordering::Relaxed);
            if n >= 2000 && n % 2000 == 0 {
                let msg_id = read_u32(&bytes, 20);
                let svc = bytes
                    .windows(10)
                    .position(|w| w == b"com.apple.")
                    .map(|p| {
                        let slice = &bytes[p..bytes.len().min(p + 64)];
                        let end = slice
                            .iter()
                            .position(|&b| !(0x21..=0x7e).contains(&b))
                            .unwrap_or(slice.len());
                        String::from_utf8_lossy(&slice[..end]).into_owned()
                    })
                    .unwrap_or_else(|| "?".to_string());
                to_launchd_log = Some((n, msg_id, bytes.len(), svc));
            }
        }
        // Generic absent-service storm controller (zero hardcoded service/process
        // names): only throttle lookups for services where `launchd` itself
        // returned `error != 0` with no port > 8 times within a 2s window.
        // Live services (which resolve to a port) always have 0ms delay.
        let (absent_storm_sleep_ms, absent_storm_log): (u64, Option<(String, u32)>) = if dest_pid
            == 1
            && sender.pid > 1
            && bytes.len() >= 48
            && read_u32(&bytes, 20) == MiscMachRoutine::DomainLookupEndpointPipe.raw()
        {
            let maybe_name = Self::extract_xpc_payload(&bytes, complex)
                .and_then(crate::xpc::XpcDecoder::parse_root)
                .and_then(|root| {
                    let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
                        .and_then(crate::xpc::XpcDecoder::integer);
                    if is_launchd_check_in_routine(routine) {
                        return None;
                    }
                    crate::xpc::XpcDecoder::dictionary_get(root, b"name")
                        .and_then(crate::xpc::XpcDecoder::string)
                        .map(|s| s.trim_end_matches('\0'))
                })
                .filter(|name| !name.is_empty());
            if let Some(svc_name) = maybe_name {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for &b in svc_name.as_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                let now = std::time::Instant::now();
                if let Some(&(t, cnt)) = state.absent_lookup_rates.get(&(sender.pid, h)) {
                    if now.duration_since(t).as_secs() < 2 && cnt > 8 {
                        let log = if cnt == 9 || cnt % 50 == 9 {
                            Some((svc_name.to_string(), cnt))
                        } else {
                            None
                        };
                        (200, log)
                    } else {
                        (0, None)
                    }
                } else {
                    (0, None)
                }
            } else {
                (0, None)
            }
        } else {
            (0, None)
        };
        let secd_log_snapshot = if !bytes.is_empty()
            && (sender_role & ROLE_SECURITYD) != 0
            && (dest_role & ROLE_MOBILEACTIVATIOND) != 0
        {
            static SECD_REPLY_LOG_COUNT: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if SECD_REPLY_LOG_COUNT.load(Ordering::Relaxed) < 8
                && bytes.windows(b"error".len()).any(|w| w == b"error")
                && SECD_REPLY_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 8
            {
                let msg_id = read_u32(&bytes, 20);
                let start = bytes
                    .windows(b"NSDescription".len())
                    .position(|w| w == b"NSDescription")
                    .unwrap_or_else(|| bytes.len().min(24));
                let end = bytes.len().min(start + 180);
                Some((msg_id, bytes.len(), bytes[start..end].to_vec()))
            } else {
                None
            }
        } else {
            None
        };
        let obs_msg_id = read_u32(&bytes, 20);
        let deferred_notify_obs = NotifyRoutine::from_raw(obs_msg_id)
            .filter(|r| r.is_observed())
            .map(|obs_routine| {
                let obs_port = if obs_routine.is_reply() {
                    dest_local_port
                } else {
                    read_u32(&bytes, 8)
                };
                let obs_gid = if obs_port != 0 {
                    state
                        .bindings
                        .get(&(dest_pid, obs_port))
                        .map(|b| b.global_id.0)
                        .unwrap_or(0)
                } else {
                    0
                };
                let copy_len = bytes.len().min(512);
                (obs_routine, obs_gid, bytes[..copy_len].to_vec())
            });
        // Copy service name into a fixed stack buffer so `flight::record_mach_send`
        // runs outside `MachHub::inner` with zero heap allocation on the hot path.
        let mut flight_svc_buf = [0u8; 64];
        let mut flight_svc_len = 0usize;
        if let Some(svc) = state
            .port_lookup_names
            .get(&remote_binding.global_id)
            .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
        {
            let mut n = svc.len().min(flight_svc_buf.len());
            while n > 0 && !svc.is_char_boundary(n) {
                n -= 1;
            }
            flight_svc_buf[..n].copy_from_slice(&svc.as_bytes()[..n]);
            flight_svc_len = n;
        }
        let flight_svc: Option<&str> = if flight_svc_len > 0 {
            std::str::from_utf8(&flight_svc_buf[..flight_svc_len]).ok()
        } else {
            None
        };
        let delivered = DeliveredMessage {
            dest_port: dest_local_port,
            bytes,
            ool_segments,
            auxiliary: auxiliary.to_vec(),
            sender_pid: sender.pid,
            sender_uid,
            sender_tid: sender.thread_id as u32,
        };
        set_hub_lock_stage(6);
        if !receiver.vpm_inbox.push(delivered) {
            Self::rollback_translated_ports_locked(&mut state, receiver, &rollback_ports);
            drop(state);
            for (rpid, rport) in deferred_iokit_removals {
                crate::darwin::iokit_sim::remove_port(rpid, rport);
            }
            crate::darwin::flight::record_mach_send(
                sender.pid,
                crate::darwin::flight::current_tid(sender),
                flight_svc,
                obs_msg_id,
                complex,
                remote_port,
                orig_local_port,
                false,
                0x1000_0004,
            );
            return Some(0x1000_0004); // MACH_SEND_TIMED_OUT (queue full)
        }
        set_hub_lock_stage(7);
        receiver.workqueue.machport_message_arrived(&receiver.ports, dest_local_port);
        set_hub_lock_stage(8);
        receiver.workqueue.dispatch_manager_message_arrived();
        set_hub_lock_stage(9);
        receiver.xpc.notify();
        drop(state);

        // Flush all deferred cross-subsystem calls outside `MachHub::inner`.
        for (rpid, rport) in deferred_iokit_removals {
            crate::darwin::iokit_sim::remove_port(rpid, rport);
        }
        if let Some((obs_routine, obs_gid, obs_bytes)) = deferred_notify_obs {
            crate::services::locationd::observe_notifyd_ipc(
                obs_routine,
                obs_gid,
                dest_pid,
                dest_local_port,
                &obs_bytes,
            );
        }
        crate::darwin::flight::record_mach_send(
            sender.pid,
            crate::darwin::flight::current_tid(sender),
            flight_svc,
            obs_msg_id,
            complex,
            remote_port,
            orig_local_port,
            true,
            0,
        );
        if crate::darwin::trace_ctl::enabled(
            crate::darwin::trace_ctl::TRACE_MACH,
            sender.pid,
            flight_svc,
        ) {
            eprintln!(
                "[mach_hub] send pid={}->{} svc={} id={obs_msg_id:#x} cplx={} rem={remote_port:#x} rep={orig_local_port:#x}",
                sender.pid,
                dest_pid,
                flight_svc.unwrap_or("-"),
                u8::from(complex),
            );
        }
        if need_cache_sender_role || need_cache_dest_role {
            let resolve_role = |pid: u32| -> Option<(u32, u8)> {
                let exe = crate::darwin::vpm_proc::executable_of(pid);
                if exe.is_empty() || exe.ends_with("/xpcproxy") {
                    return None;
                }
                let mut role = ROLE_CHECKED;
                if exe.ends_with("/systemstatusd") {
                    role |= ROLE_SYSTEM_STATUS;
                } else if exe.ends_with("/SpringBoard")
                    || exe.ends_with("/Carousel")
                    || exe.ends_with("/PineBoard")
                    || exe.ends_with("/BreadBoard")
                {
                    role |= ROLE_SPRINGBOARD;
                } else if exe.ends_with("/PosterBoard") {
                    role |= ROLE_POSTERBOARD;
                } else if exe.ends_with("/securityd") {
                    role |= ROLE_SECURITYD;
                } else if exe.ends_with("/mobileactivationd") {
                    role |= ROLE_MOBILEACTIVATIOND;
                }
                Some((pid, role))
            };
            let s_res = need_cache_sender_role.then(|| resolve_role(sender.pid)).flatten();
            let d_res = (need_cache_dest_role && dest_pid != sender.pid)
                .then(|| resolve_role(dest_pid))
                .flatten();
            if s_res.is_some() || d_res.is_some() {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                for (pid, role) in s_res.into_iter().chain(d_res) {
                    if (role & ROLE_SYSTEM_STATUS) != 0 {
                        st.system_status_pid = pid;
                    } else if (role & ROLE_SPRINGBOARD) != 0 {
                        st.springboard_pid = pid;
                    } else if (role & ROLE_POSTERBOARD) != 0 {
                        st.posterboard_pid = pid;
                    }
                    st.process_roles.insert(pid, role);
                }
            }
        }
        if let Some((msg_id, msg_bits, total_len)) = route_log_snapshot {
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "VPM route: pid={} -> pid={} id=0x{:x} bits=0x{:x} size={} dest=0x{:x} reply=0x{:x}",
                    sender.pid,
                    dest_pid,
                    msg_id,
                    msg_bits,
                    total_len,
                    dest_local_port,
                    rx_remote_port,
                ),
            );
        }
        if let Some((msg_id, svc, total_len, sample)) = hot_pair_log {
            let src_exe = crate::darwin::vpm_proc::executable_of(sender.pid);
            let dst_exe = crate::darwin::vpm_proc::executable_of(dest_pid);
            let mut ascii = String::with_capacity(sample.len());
            for b in sample {
                ascii.push(if (0x20..=0x7e).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimMachHotPair: pid={}({}) -> pid={}({}) id=0x{:x} port=0x{:x} svc={} len={} ascii={}",
                    sender.pid,
                    src_exe.rsplit('/').next().unwrap_or(&src_exe),
                    dest_pid,
                    dst_exe.rsplit('/').next().unwrap_or(&dst_exe),
                    msg_id,
                    dest_local_port,
                    svc,
                    total_len,
                    ascii
                ),
            );
        }
        if let Some((msg_id, retcode, total_len)) = ca_reply_err_log {
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimCARenderReply err: pid={} -> pid={} id=0x{:x} ret={} len={}",
                    sender.pid, dest_pid, msg_id, retcode, total_len
                ),
            );
        }
        if let Some((n, msg_id, total_len, svc)) = to_launchd_log {
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimToLaunchd pid={} n={} id=0x{:x} len={} svc={}",
                    sender.pid, n, msg_id, total_len, svc
                ),
            );
        }
        if let Some((svc_name, cnt)) = absent_storm_log {
            let exe = crate::darwin::vpm_proc::executable_of(sender.pid);
            let short_exe = exe.rsplit('/').next().unwrap_or(&exe);
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimAbsentStorm: pid={}({short_exe}) svc={svc_name} count={cnt} sleepMs={absent_storm_sleep_ms}",
                    sender.pid
                ),
            );
        }
        if absent_storm_sleep_ms > 0 {
            if let (Some(leave), Some(enter)) = (sender.wait_leave, sender.wait_enter) {
                unsafe { leave() };
                std::thread::sleep(std::time::Duration::from_millis(absent_storm_sleep_ms));
                unsafe { enter() };
            } else {
                std::thread::sleep(std::time::Duration::from_millis(absent_storm_sleep_ms));
            }
        }
        if let Some((msg_id, total_len, tail_bytes)) = secd_log_snapshot {
            let mut ascii = String::with_capacity(tail_bytes.len());
            for b in tail_bytes {
                ascii.push(if (0x20..=0x7e).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimSecdReply: pid={} -> pid={} id=0x{:x} len={} tail={}",
                    sender.pid, dest_pid, msg_id, total_len, ascii
                ),
            );
        }
        Self::dealloc_sender_ool(sender, &sender_deallocs);
        Some(0)
    }

}
