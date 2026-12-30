//! Kernel-parked and built-in native service (`logd`, `notifyd`, `cfprefsd`,
//! `timed`, `containermanagerd`) Mach message routing.

use super::state::{
    HubState, MachHub, NativeServiceKind, PortBinding, PortObject, TrackedHubGuard,
};
use super::{
    read_u32, GlobalPortId, MACH_MSG_GUARDED_PORT_DESCRIPTOR, MACH_MSG_OOL_DESCRIPTOR,
    MACH_MSG_OOL_PORTS_DESCRIPTOR, MACH_MSG_OOL_VOLATILE_DESCRIPTOR, MACH_MSG_PORT_DESCRIPTOR,
    MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_MOVE_RECEIVE,
    MACH_MSG_TYPE_MOVE_SEND,
};
use crate::darwin::Process;
use std::collections::VecDeque;
use std::sync::atomic::Ordering;

impl MachHub {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn route_parked_port_send(
        &self,
        mut state: TrackedHubGuard<'_, HubState>,
        sender: &Process,
        remote_port: u32,
        remote_binding: PortBinding,
        orig_bits: u32,
        complex: bool,
        bytes: Vec<u8>,
        pre_ool_payloads: VecDeque<Vec<u8>>,
        sender_deallocs: Vec<(u64, u64)>,
    ) -> Option<u32> {
        let svc_kind = state
            .native_port_kinds
            .get(&remote_binding.global_id)
            .copied()
            .unwrap_or(NativeServiceKind::Parked);
        let parked_svc_name = state
            .port_lookup_names
            .get(&remote_binding.global_id)
            .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
            .cloned();
        let remote_disp = orig_bits & 0x1f;
        let local_disp = (orig_bits >> 8) & 0x1f;
        let orig_local_port = read_u32(&bytes, 12);
        let msg_id = read_u32(&bytes, 20);
        Self::consume_sender_send_once_locked(
            &mut state,
            sender,
            remote_port,
            remote_binding,
            remote_disp,
        );
        if (msg_id == 0x7730_3074
            || msg_id == 0x7749_4e74
            || (msg_id == 0x2d50 && svc_kind == NativeServiceKind::Logd))
            && complex
            && bytes.len() >= 40
        {
            let desc_count = read_u32(&bytes, 24).min(8) as usize;
            let mut off = 28usize;
            let mut fh_mem: Option<(u64, u64)> = None;
            let mut created_conn_gid: Option<GlobalPortId> = None;
            let mut client_event_port: u32 = 0;
            for di in 0..desc_count {
                if off + 12 > bytes.len() {
                    break;
                }
                let desc_type = bytes[off + 11];
                let desc_disp = bytes[off + 10] as u32;
                let conn_port = read_u32(&bytes, off);
                if msg_id == 0x2d50 && di == 0 && conn_port != 0 {
                    fh_mem = state
                        .bindings
                        .get(&(sender.pid, conn_port))
                        .and_then(|b| state.memory_entries.get(&b.global_id))
                        .filter(|e| e.src_addr != 0 && e.size >= 0x1000)
                        .map(|e| (e.src_addr, e.size));
                }
                if desc_type == MACH_MSG_PORT_DESCRIPTOR
                    && desc_disp == MACH_MSG_TYPE_MOVE_RECEIVE
                    && conn_port != 0
                {
                    if sender.ports.has_send(conn_port) {
                        let _ = sender.ports.revoke_receive_keep_send(conn_port);
                    }
                    let conn_gid = self.alloc_global_id();
                    created_conn_gid = Some(conn_gid);
                    let kept_send = sender.ports.has_send(conn_port);
                    state.ports.insert(
                        conn_gid,
                        PortObject {
                            owner_pid: 0,
                            owner_port: 0,
                            send_holders: if kept_send {
                                vec![(sender.pid, conn_port)]
                            } else {
                                Vec::new()
                            },
                            port_destroyed_notify: None,
                        },
                    );
                    state.parked_ports.insert(conn_gid);
                    state.native_port_kinds.insert(conn_gid, svc_kind);
                    if msg_id == 0x2d50 {
                        if let Some(mem) = fh_mem {
                            state.firehose_buffers.insert(conn_gid, mem);
                        }
                    }
                    if let Some(svc_name) = state
                        .port_lookup_names
                        .get(&remote_binding.global_id)
                        .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
                        .cloned()
                    {
                        state
                            .port_lookup_names
                            .insert(conn_gid, format!("conn:{}", svc_name));
                    }
                    if kept_send {
                        state.bindings.insert(
                            (sender.pid, conn_port),
                            PortBinding {
                                global_id: conn_gid,
                                is_send_once: false,
                            },
                        );
                    }
                } else if (msg_id == 0x7730_3074 || msg_id == 0x7749_4e74)
                    && desc_type == MACH_MSG_PORT_DESCRIPTOR
                    && matches!(
                        desc_disp,
                        MACH_MSG_TYPE_MAKE_SEND
                            | MACH_MSG_TYPE_COPY_SEND
                            | MACH_MSG_TYPE_MOVE_SEND
                    )
                    && conn_port != 0
                    && client_event_port == 0
                    && sender.ports.has_receive(conn_port)
                {
                    client_event_port = conn_port;
                }
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => off += 12,
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR
                    | MACH_MSG_OOL_DESCRIPTOR
                    | MACH_MSG_OOL_VOLATILE_DESCRIPTOR
                    | MACH_MSG_OOL_PORTS_DESCRIPTOR => off += 16,
                    _ => break,
                }
            }
            if matches!(
                svc_kind,
                NativeServiceKind::Parked | NativeServiceKind::Dnssd
            ) && client_event_port != 0
            {
                if let Some(conn_gid) = created_conn_gid {
                    state
                        .parked_client_event_ports
                        .insert(conn_gid, client_event_port);
                }
            }
            drop(state);
            Self::dealloc_sender_ool(sender, &sender_deallocs);
            return Some(0);
        }
        // Drop `HubState` lock before invoking native service engines so
        // disk-backed services (cfprefsd) and cross-process fanout (notifyd)
        // never contend with or deadlock on `self.inner`.
        drop(state);

        let reply_port = if orig_local_port != 0 && local_disp != 0 {
            orig_local_port
        } else {
            0
        };
        match svc_kind {
            NativeServiceKind::Logd => {
                let req_id = if bytes.len() >= 24 {
                    u32::from_le_bytes(bytes[20..24].try_into().unwrap_or([0; 4]))
                } else {
                    0x1000_0000
                };
                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
                    && (req_id != 0x1000_0000 || complex)
                {
                    eprintln!(
                        "[mach_hub] NativeLogd pid={} remote={remote_port:#x} id={req_id:#x} reply={reply_port:#x} complex={complex} len={}",
                        sender.pid,
                        bytes.len()
                    );
                }
                let payload = Self::extract_xpc_payload(&bytes, complex);
                let mut reply = self
                    .native_logd
                    .handle_message_with_id(payload, req_id, reply_port);
                if req_id == 0x2d51 || req_id == 0x2d52 {
                    let fh_mem = {
                        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        st.firehose_buffers.get(&remote_binding.global_id).copied()
                    };
                    if let Some((buf_addr, buf_size)) = fh_mem {
                        if buf_addr != 0 && buf_size >= 0x2000 && (buf_addr & 7) == 0 {
                            use std::sync::atomic::AtomicU16;
                            let ring_ptr = buf_addr as *const AtomicU16;
                            let state_word = unsafe { ((buf_addr + 0x100) as *const u64).read_volatile() };
                            let old0 = unsafe { ((buf_addr + 0x1d0) as *const u64).read_volatile() };
                            let old1 = unsafe { ((buf_addr + 0x1e8) as *const u64).read_volatile() };
                            let mem_head = ((state_word >> 16) & 0xffff) as usize;
                            let io_head = ((state_word >> 48) & 0xffff) as usize;
                            // Advance each bank's reclaimed cursor strictly by the
                            // contiguous slots starting at `mem_head`/`io_head` that
                            // the client actually populated (`cid != 0`). Never modify
                            // ring entries or overshoot past an empty slot.
                            let mut ready = [0u64; 2];
                            for (bank, head) in [(0usize, mem_head), (1usize, io_head)] {
                                let base_slot = bank * 64;
                                for step in 0..64usize {
                                    let slot = base_slot + ((head + step) & 0x3f);
                                    let val = unsafe { (*ring_ptr.add(slot)).load(Ordering::Acquire) };
                                    if (val & 0x3f) == 0 {
                                        break;
                                    }
                                    ready[bank] += 1;
                                }
                            }
                            if let Some(ref mut r) = reply {
                                if r.len() >= 56 {
                                    let new0 = old0.wrapping_add(ready[0]);
                                    let new1 = old1.wrapping_add(ready[1]);
                                    static FH_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
                                        && FH_LOG.fetch_add(1, Ordering::Relaxed) < 16
                                    {
                                        eprintln!(
                                            "[mach_hub] fh-reclaim pid={} state={state_word:#x} old=({old0},{old1}) ready=({},{}) new=({new0},{new1})",
                                            sender.pid,
                                            ready[0],
                                            ready[1],
                                        );
                                    }
                                    r[36..44].copy_from_slice(&new0.to_le_bytes());
                                    r[44..52].copy_from_slice(&new1.to_le_bytes());
                                }
                            }
                        }
                    } else if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        static FH_MISS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                        if FH_MISS.fetch_add(1, Ordering::Relaxed) < 6 {
                            eprintln!(
                                "[mach_hub] fh-reclaim MISS pid={} gid={}",
                                sender.pid, remote_binding.global_id.0
                            );
                        }
                    }
                }
                if let Some(reply) = reply {
                    Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                }
            }
            NativeServiceKind::Timed => {
                let payload = Self::extract_xpc_payload(&bytes, complex);
                if let Some(reply) = self.native_timed.handle_message(payload, reply_port) {
                    Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                }
            }
            NativeServiceKind::Dnssd => {
                let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                let ool_payload = if inline_payload.is_none() {
                    pre_ool_payloads.iter().find(|buf| {
                        buf.len() >= 4 && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                    })
                } else {
                    None
                };
                let payload = inline_payload.or_else(|| ool_payload.map(|v| v.as_slice()));
                let outcome = self.native_dnssd.handle_message(payload, reply_port);
                if outcome.lookup.is_none() {
                    let cmd_str = payload
                        .and_then(crate::xpc::XpcDecoder::parse_root)
                        .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"command"))
                        .and_then(crate::xpc::XpcDecoder::string)
                        .map(|s| s.trim_end_matches('\0').to_string())
                        .unwrap_or_else(|| "none".to_string());
                    eprintln!(
                        "SimDnssd: rx pid={} id=0x{:x} complex={} inl={} ool={} rp=0x{:x} cmd={}",
                        sender.pid,
                        msg_id,
                        complex as u8,
                        inline_payload.map(|p| p.len()).unwrap_or(0),
                        pre_ool_payloads.len(),
                        reply_port,
                        cmd_str
                    );
                }
                if let Some(reply) = outcome.reply {
                    Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                }
                if let Some(req) = outcome.lookup {
                    let ev_port = {
                        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        st.parked_client_event_ports
                            .get(&remote_binding.global_id)
                            .copied()
                    };
                    if let Some(dest_port) = ev_port.filter(|&p| p != 0) {
                        let sender_pid = sender.pid;
                        let engine = self.native_dnssd.clone();
                        let _ = std::thread::Builder::new()
                            .name("hm-dnssd".to_string())
                            .spawn(move || {
                                let (v4, v6) = engine.resolve_addresses(&req);
                                let built = crate::services::NativeDnssdEngine::build_results_event(
                                    &req, &v4, &v6, dest_port,
                                );
                                eprintln!(
                                    "SimDnssd: pid={} id={} host={} ev=0x{:x} v4={} v6={} built={}",
                                    sender_pid,
                                    req.req_id,
                                    req.hostname,
                                    dest_port,
                                    v4.len(),
                                    v6.len(),
                                    built.as_ref().map(|b| b.len()).unwrap_or(0)
                                );
                                if let Some(event) = built {
                                    MachHub::global().send_kernel_notification(
                                        sender_pid, dest_port, event,
                                    );
                                }
                            });
                    } else {
                        eprintln!(
                            "SimDnssd: pid={} id={} host={} MISSING ev_port (gid={:?})",
                            sender.pid, req.req_id, req.hostname, remote_binding.global_id
                        );
                    }
                }
            }
            NativeServiceKind::Cfprefsd => {
                let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                let ool_payload = if inline_payload.is_none() {
                    pre_ool_payloads.iter().find(|buf| {
                        buf.len() >= 4
                            && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                    })
                } else {
                    None
                };
                let payload = inline_payload.or_else(|| ool_payload.map(|v| v.as_slice()));
                if let Some(reply) = self.native_cfprefsd.handle_message(payload, reply_port) {
                    Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                }
            }
            NativeServiceKind::Containermanagerd => {
                if reply_port != 0 {
                    let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                    let ool_payload = if inline_payload.is_none() {
                        pre_ool_payloads.iter().find(|buf| {
                            buf.len() >= 4
                                && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                        })
                    } else {
                        None
                    };
                    let payload_opt: Option<&[u8]> =
                        inline_payload.or_else(|| ool_payload.map(|v| v.as_slice()));
                    let mut handled = false;
                    if let Some(payload) = payload_opt {
                        if let Some(reply) = self
                            .native_containermanager
                            .handle_in_process_xpc(payload, reply_port, msg_id, sender)
                        {
                            handled = true;
                            Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                        }
                    }
                    if !handled {
                        let _ = crate::darwin::xpc::enqueue_kernel_notification(
                            sender,
                            reply_port,
                            71,
                            None,
                        );
                    }
                }
            }
            NativeServiceKind::Notifyd => {
                let outcome = self.native_notifyd.handle_mig(sender, &bytes);
                if let Some(reply) = outcome.reply {
                    if reply_port != 0 {
                        Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                    }
                }
                for delivery in outcome.deliveries {
                    let msg = crate::services::NativeNotifydEngine::build_delivery_message(
                        delivery,
                    );
                    self.send_kernel_notification(
                        delivery.target_pid,
                        delivery.target_port,
                        msg,
                    );
                }
            }
            NativeServiceKind::FigXpc => {
                if reply_port != 0 {
                    let op = Self::extract_xpc_payload(&bytes, complex)
                        .and_then(crate::xpc::XpcDecoder::parse_root)
                        .and_then(|root| {
                            crate::xpc::XpcDecoder::dictionary_get(root, b".Operation")
                        })
                        .and_then(crate::xpc::XpcDecoder::integer)
                        .unwrap_or(0);
                    let is_ping = op == 0x2e70_6e67; // FourCC '.png' handshake
                    let is_cre8 = op == 0x6372_6538; // FourCC 'cre8' client create
                    static FIG_LOG_CNT: std::sync::atomic::AtomicU32 =
                        std::sync::atomic::AtomicU32::new(0);
                    if !is_ping
                        && sender.pid != 25
                        && sender.pid != 33
                        && sender.pid != 61
                        && sender.pid != 62
                        && sender.pid != 71
                        && sender.pid != 72
                        && FIG_LOG_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 40
                    {
                        let b = (op as u32).to_be_bytes();
                        let c = |x: u8| {
                            if x.is_ascii_graphic() {
                                x as char
                            } else {
                                '.'
                            }
                        };
                        crate::darwin::xpc::console_line(
                            sender,
                            format_args!(
                                "FIG_XPC: pid={} svc={} op=0x{:x} ({}{}{}{}) len={}",
                                sender.pid,
                                parked_svc_name.as_deref().unwrap_or("?"),
                                op,
                                c(b[0]),
                                c(b[1]),
                                c(b[2]),
                                c(b[3]),
                                bytes.len(),
                            ),
                        );
                    }
                    let mut reply_buf = [0u8; 256];
                    if let Some(mut builder) =
                        crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                    {
                        builder.set_message_id(0x2000_0000);
                        // FigXPCRemoteClient validates `.ServerCapabilities` bit 0
                        // to skip secondary server-endpoint setup, reads `.Token`,
                        // and returns `.ErrorReturn`. Succeed on '.png' handshake
                        // and 'cre8' client create so clients proceed instead of
                        // aborting early with -12780.
                        let _ = builder.put_uint64(b".ServerCapabilities", 1);
                        let _ = builder.put_int64(b".Token", 1);
                        let _ = builder.put_int64(
                            b".ErrorReturn",
                            if is_ping || is_cre8 { 0 } else { -12780 },
                        );
                        if let Some(len) = builder.finish() {
                            Self::queue_parked_xpc_reply(
                                sender,
                                reply_port,
                                reply_buf[..len].to_vec(),
                                0,
                            );
                        }
                    }
                }
            }
            NativeServiceKind::Parked => {
                let is_cm = parked_svc_name
                    .as_deref()
                    .is_some_and(|s| s.contains("containermanagerd"));
                if is_cm && reply_port != 0 {
                    let mut cm_handled = false;
                    let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                    let ool_payload = if inline_payload.is_none() {
                        pre_ool_payloads.iter().find(|buf| {
                            buf.len() >= 4
                                && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                        })
                    } else {
                        None
                    };
                    let payload_opt: Option<&[u8]> = inline_payload
                        .or_else(|| ool_payload.map(|v| v.as_slice()));
                    if let Some(payload) = payload_opt {
                        use crate::services::SystemService;
                        let mut reply_buf = [0u8; 8192];
                        let handled = crate::services::ContainerManagerService::default()
                            .handle_xpc(payload, reply_port, remote_port, sender, &mut reply_buf);
                        if let Some(len) = handled {
                            cm_handled = true;
                            if msg_id == 0x4000_0000 && len >= 24 {
                                reply_buf[20..24].copy_from_slice(&0x2000_0000u32.to_le_bytes());
                            }
                            Self::queue_parked_xpc_reply(
                                sender,
                                reply_port,
                                reply_buf[..len].to_vec(),
                                0,
                            );
                        }
                    }
                    if !cm_handled {
                        eprintln!(
                            "[containermanagerd] DROPPED pid={} id={msg_id:#x} cplx={} len={} ools={} rep={reply_port:#x}",
                            sender.pid,
                            u8::from(complex),
                            bytes.len(),
                            pre_ool_payloads.len(),
                        );
                        let _ = crate::darwin::xpc::enqueue_kernel_notification(
                            sender,
                            reply_port,
                            71,
                            None,
                        );
                    }
                    crate::darwin::flight::record_parked_xpc(
                        sender.pid,
                        crate::darwin::flight::current_tid(sender),
                        parked_svc_name.as_deref(),
                        msg_id,
                        complex,
                        remote_port,
                        reply_port,
                        cm_handled,
                        0,
                    );
                    if crate::darwin::trace_ctl::container_enabled(
                        sender.pid,
                        parked_svc_name.as_deref(),
                    ) {
                        eprintln!(
                            "[mach_hub] parked containermanagerd pid={} svc={} id={msg_id:#x} cplx={} rem={remote_port:#x} rep={reply_port:#x} handled={cm_handled}",
                            sender.pid,
                            parked_svc_name.as_deref().unwrap_or("?"),
                            u8::from(complex),
                        );
                    }
                    Self::dealloc_sender_ool(sender, &sender_deallocs);
                    return Some(0);
                }
                let is_wp = parked_svc_name
                    .as_deref()
                    .is_some_and(|s| s.contains("wirelessperception"));
                let is_mg = parked_svc_name
                    .as_deref()
                    .is_some_and(|s| s.contains("mobilegestalt"));
                let mut parked_handled = false;
                if (is_wp || is_mg) && msg_id == 0x4000_0000 && reply_port != 0 {
                    let req_root = Self::extract_xpc_payload(&bytes, complex)
                        .and_then(crate::xpc::XpcDecoder::parse_root);
                    let req_f = req_root
                        .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"f"))
                        .and_then(crate::xpc::XpcDecoder::uint64)
                        .unwrap_or(0);
                    let seq = req_root
                        .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"sequence"))
                        .and_then(crate::xpc::XpcDecoder::uint64)
                        .unwrap_or(1);
                    let proxy = req_root
                        .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"proxynum"))
                        .and_then(crate::xpc::XpcDecoder::uint64)
                        .unwrap_or(1);
                    if crate::darwin::trace_ctl::bootstrap_enabled(
                        sender.pid,
                        parked_svc_name.as_deref(),
                    ) {
                        eprintln!(
                            "[mach_hub] NSXPC reply svc={} f={req_f:#x}->0x22 proxy={proxy} seq={seq} reply_port={reply_port:#x}",
                            parked_svc_name.as_deref().unwrap_or("?")
                        );
                    }
                    let push_cstr = |v: &mut Vec<u8>, s: &[u8]| {
                        if s.len() < 15 {
                            v.push(0x70 | (s.len() as u8));
                        } else {
                            v.push(0x7f);
                            v.push(0x11);
                            v.push(s.len() as u8);
                        }
                        v.extend_from_slice(s);
                    };
                    let push_data = |v: &mut Vec<u8>, d: &[u8]| {
                        if d.len() < 15 {
                            v.push(0x40 | (d.len() as u8));
                        } else {
                            v.push(0x4f);
                            v.push(0x11);
                            v.push(d.len() as u8);
                        }
                        v.extend_from_slice(d);
                    };
                    let mut bplist = Vec::with_capacity(192);
                    bplist.extend_from_slice(b"bplist17");
                    let outer_end_pos = bplist.len() + 1;
                    bplist.push(0xa0); // outer array
                    bplist.extend_from_slice(&0u64.to_le_bytes());
                    bplist.push(0xe0); // null selector (reply)
                    if is_wp {
                        push_cstr(&mut bplist, b"v@?@@\0");
                        let args_end_pos = bplist.len() + 1;
                        bplist.push(0xa0); // arguments array
                        bplist.extend_from_slice(&0u64.to_le_bytes());
                        let dict_end_pos = bplist.len() + 1;
                        bplist.push(0xd0); // envelope dict
                        bplist.extend_from_slice(&0u64.to_le_bytes());
                        push_cstr(&mut bplist, b"$class\0");
                        push_cstr(
                            &mut bplist,
                            b"WirelessPerceptionRuntime.WirelessPerceptionOneShotResultXPCEnvelope\0",
                        );
                        push_cstr(&mut bplist, b"_result\0");
                        push_data(&mut bplist, br#"{"result":{"nilResponse":{}}}"#);
                        let dict_end = (bplist.len() - 1) as u64;
                        bplist[dict_end_pos..dict_end_pos + 8]
                            .copy_from_slice(&dict_end.to_le_bytes());
                        bplist.push(0xe0); // null error
                        let total_end = (bplist.len() - 1) as u64;
                        bplist[args_end_pos..args_end_pos + 8]
                            .copy_from_slice(&total_end.to_le_bytes());
                        bplist[outer_end_pos..outer_end_pos + 8]
                            .copy_from_slice(&total_end.to_le_bytes());
                    } else {
                        // com.apple.mobilegestalt.xpc: `v16@?0@"NSDictionary"8`
                        push_cstr(&mut bplist, b"v@?@\0");
                        let args_end_pos = bplist.len() + 1;
                        bplist.push(0xa0); // arguments array
                        bplist.extend_from_slice(&0u64.to_le_bytes());
                        let dict_end_pos = bplist.len() + 1;
                        bplist.push(0xd0); // empty NSDictionary
                        bplist.extend_from_slice(&0u64.to_le_bytes());
                        push_cstr(&mut bplist, b"$class\0");
                        push_cstr(&mut bplist, b"NSDictionary\0");
                        let dict_end = (bplist.len() - 1) as u64;
                        bplist[dict_end_pos..dict_end_pos + 8]
                            .copy_from_slice(&dict_end.to_le_bytes());
                        let total_end = dict_end;
                        bplist[args_end_pos..args_end_pos + 8]
                            .copy_from_slice(&total_end.to_le_bytes());
                        bplist[outer_end_pos..outer_end_pos + 8]
                            .copy_from_slice(&total_end.to_le_bytes());
                    }
                    let mut reply_buf = [0u8; 512];
                    if let Some(mut builder) =
                        crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                    {
                        builder.set_message_id(0x2000_0000);
                        let _ = builder.put_uint64(b"f", 0x22);
                        let _ = builder.put_uint64(b"proxynum", proxy);
                        let _ = builder.put_uint64(b"sequence", seq);
                        let _ = builder.put_data(b"root", &bplist);
                        if let Some(len) = builder.finish() {
                            parked_handled = true;
                            Self::queue_parked_xpc_reply(
                                sender,
                                reply_port,
                                reply_buf[..len].to_vec(),
                                0,
                            );
                        }
                    }
                } else {
                    let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                    let ool_payload = if inline_payload.is_none() {
                        pre_ool_payloads.iter().find(|buf| {
                            buf.len() >= 4
                                && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                        })
                    } else {
                        None
                    };
                    let xpc_payload = inline_payload
                        .or_else(|| ool_payload.map(|v| v.as_slice()));
                    let is_nsxpc = xpc_payload
                        .and_then(crate::xpc::XpcDecoder::parse_root)
                        .is_some_and(|r| {
                            crate::xpc::XpcDecoder::dictionary_get(r, b"proxynum").is_some()
                                || crate::xpc::XpcDecoder::dictionary_get(r, b"root").is_some()
                        });
                    if reply_port != 0 {
                        if is_nsxpc {
                            // NSXPCConnection expects a `root` bplist17 payload; replying with
                            // an empty XPC dict `{}` causes `-[NSXPCDecoder beginReadingFromXPCObject:]`
                            // to throw `NSInvalidArgumentException`. Sending `MACH_NOTIFY_SEND_ONCE`
                            // delivers a clean `NSXPCConnectionInterrupted` error instead.
                            let _ = crate::darwin::xpc::enqueue_kernel_notification(
                                sender,
                                reply_port,
                                71,
                                None,
                            );
                            parked_handled = true;
                        } else if msg_id != 0 && msg_id < 0x1000_0000 {
                            // Synchronous MIG RPC (e.g. `com.apple.FSEvents` or
                            // `com.apple.PowerManagement.control`): return a 36-byte MIG
                            // error reply (`RetCode = KERN_FAILURE`) rather than a bogus
                            // `0x2000_0000` XPC dictionary.
                            let mut mig_reply = [0u8; 36];
                            mig_reply[0..4].copy_from_slice(&0x1200u32.to_le_bytes());
                            mig_reply[4..8].copy_from_slice(&36u32.to_le_bytes());
                            mig_reply[12..16].copy_from_slice(&reply_port.to_le_bytes());
                            mig_reply[20..24]
                                .copy_from_slice(&msg_id.wrapping_add(100).to_le_bytes());
                            mig_reply[24..32].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
                            mig_reply[32..36].copy_from_slice(&5u32.to_le_bytes());
                            parked_handled = Self::queue_parked_xpc_reply(
                                sender,
                                reply_port,
                                mig_reply.to_vec(),
                                0,
                            );
                        } else {
                            let mut reply_buf = [0u8; 128];
                            if let Some(mut builder) =
                                crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                            {
                                builder.set_message_id(0x2000_0000);
                                if let Some(len) = builder.finish() {
                                    parked_handled = true;
                                    Self::queue_parked_xpc_reply(
                                        sender,
                                        reply_port,
                                        reply_buf[..len].to_vec(),
                                        0,
                                    );
                                }
                            }
                        }
                    } else if is_nsxpc {
                        // Async `NSXPCConnection` calls carry `reply_port == 0` and wait
                        // for a peer reply on `client_event_recv` (or connection interruption).
                        // Deliver `MACH_NOTIFY_NO_SENDERS` (70) to the connection's client
                        // event receive port so `libxpc` raises `XPC_ERROR_CONNECTION_INTERRUPTED`
                        // and unblocks pending reply/error handlers instead of hanging forever.
                        let client_ev = {
                            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            st.parked_client_event_ports
                                .remove(&remote_binding.global_id)
                        };
                        if let Some(ev_port) = client_ev {
                            let count = sender.ports.mscount(ev_port).unwrap_or(1).max(1);
                            let _ = sender.ports.take_no_senders(ev_port, ev_port);
                            parked_handled = crate::darwin::xpc::enqueue_kernel_notification(
                                sender,
                                ev_port,
                                70,
                                Some(count),
                            );
                        }
                    }
                }
                crate::darwin::flight::record_parked_xpc(
                    sender.pid,
                    crate::darwin::flight::current_tid(sender),
                    parked_svc_name.as_deref(),
                    msg_id,
                    complex,
                    remote_port,
                    reply_port,
                    parked_handled,
                    0,
                );
            }
        }
        Self::dealloc_sender_ool(sender, &sender_deallocs);
        Some(0)
    }
}
