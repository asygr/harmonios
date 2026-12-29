//! Multi-process host IPC transport (`hub.sock`) relay and poll pump.

use super::memory_entry::{open_cross_process_fd, FileportEntry, MemoryEntry};
use super::state::{MachHub, PortBinding, PortObject};
use super::{read_u32, write_u32, DeliveredMessage, DeliveredOolSegment};
use crate::darwin::Process;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[cfg(unix)]
static IPC_TRANSPORT: OnceLock<Mutex<Option<Arc<dyn crate::host::IpcTransport>>>> =
    OnceLock::new();

#[cfg(unix)]
pub fn set_ipc_transport(transport: Option<Arc<dyn crate::host::IpcTransport>>) {
    let lock = IPC_TRANSPORT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = transport;
    }
}

#[cfg(unix)]
pub fn ipc_transport() -> Option<Arc<dyn crate::host::IpcTransport>> {
    IPC_TRANSPORT
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

#[cfg(unix)]
static PENDING_SVC_BY_REPLY: OnceLock<Mutex<HashMap<(u32, u32), (bool, String)>>> =
    OnceLock::new();

#[cfg(unix)]
pub(super) fn record_pending_svc_reply(pid: u32, reply_port: u32, is_checkin: bool, name: String) {
    if reply_port == 0 || name.is_empty() {
        return;
    }
    let map = PENDING_SVC_BY_REPLY.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert((pid, reply_port), (is_checkin, name));
    }
}

#[cfg(unix)]
pub(super) fn take_pending_svc_reply(pid: u32, reply_port: u32) -> Option<(bool, String)> {
    PENDING_SVC_BY_REPLY
        .get()
        .and_then(|map| map.lock().ok())
        .and_then(|mut guard| guard.remove(&(pid, reply_port)))
}

#[cfg(unix)]
static HUB_SOCK_PATH: OnceLock<Mutex<Option<std::path::PathBuf>>> = OnceLock::new();

#[cfg(unix)]
pub fn set_hub_sock_path(path: Option<std::path::PathBuf>) {
    let lock = HUB_SOCK_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = path.clone();
    }
    let transport = path.map(|p| -> Arc<dyn crate::host::IpcTransport> {
        Arc::new(crate::host::HubRelayClient::new(p))
    });
    set_ipc_transport(transport);
}

#[cfg(unix)]
pub fn hub_sock_path() -> Option<std::path::PathBuf> {
    HUB_SOCK_PATH
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

/// Start a lightweight background receive pump that polls the installed
/// [`crate::host::IpcTransport`] mailbox for `pid` and delivers incoming
/// cross-process Mach messages into `vpm_inbox`.
///
/// No-op in single-process mode when `ipc_transport()` is `None`.
#[cfg(unix)]
pub fn start_ipc_poll_pump(
    hub: Arc<MachHub>,
    process_addr: usize,
    pid: u32,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let transport = ipc_transport()?;
    if process_addr == 0 || pid == 0 {
        return None;
    }
    std::thread::Builder::new()
        .name(format!("hm-ipc-pump-{pid}"))
        .spawn(move || {
            let mut last_active = std::time::Instant::now();
            while !stop.load(Ordering::Acquire) {
                let messages = match transport.poll_mach_msgs(pid, 64) {
                    Ok(list) => list,
                    Err(e) => {
                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            eprintln!("[mach_hub] relay poll ERR pid={pid}: {e}");
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };
                if messages.is_empty() {
                    let sleep_dur = if last_active.elapsed() < Duration::from_millis(250) {
                        Duration::from_micros(150)
                    } else {
                        Duration::from_millis(5)
                    };
                    std::thread::sleep(sleep_dur);
                    continue;
                }
                last_active = std::time::Instant::now();
                for msg in messages {
                    let owner = unsafe { &*(process_addr as *const Process) };
                    if let Some(rest) = msg.service.strip_prefix("pd_rescue:") {
                        if let Some((notify_hex, orig_hex)) = rest.split_once(':') {
                            let notify_port = u32::from_str_radix(
                                notify_hex.strip_prefix("0x").unwrap_or(notify_hex),
                                16,
                            )
                            .unwrap_or(0);
                            let orig_port = u32::from_str_radix(
                                orig_hex.strip_prefix("0x").unwrap_or(orig_hex),
                                16,
                            )
                            .unwrap_or(0);
                            if notify_port != 0 && orig_port != 0 {
                                if !owner.ports.has_receive(orig_port) {
                                    let _ = owner.ports.grant_receive_on_existing_send(orig_port);
                                }
                                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                    eprintln!(
                                        "[mach_hub] pd_rescue pid={pid} notify={notify_port:#x} orig={orig_port:#x} has_recv={}",
                                        owner.ports.has_receive(orig_port)
                                    );
                                }
                                MachHub::enqueue_port_destroyed_notification(
                                    process_addr,
                                    notify_port,
                                    orig_port,
                                );
                            }
                        }
                        continue;
                    }
                    let is_reply = msg.service.starts_with("reply:");
                    let is_migrated = msg.service.starts_with("migrated:");
                    let (dest_port, desc_from_pid) =
                        if let Some(rest) = msg
                            .service
                            .strip_prefix("migrated:")
                            .or_else(|| msg.service.strip_prefix("moved:"))
                        {
                            let (key, owner_pid_num) =
                                if let Some((owner_pid, hex)) = rest.split_once(':') {
                                    (
                                        format!("port_owner:{owner_pid}:{hex}"),
                                        if is_migrated {
                                            owner_pid.parse::<u32>().unwrap_or(msg.from_pid)
                                        } else {
                                            msg.from_pid
                                        },
                                    )
                                } else {
                                    (format!("port_owner:{}:{rest}", msg.from_pid), msg.from_pid)
                                };
                            let mut resolved_owner: Option<(u32, String)> = None;
                            if let Some(t) = ipc_transport() {
                                let attempts = if is_migrated { 1 } else { 25 };
                                for i in 0..attempts {
                                    if let Ok(Some(found)) = t.lookup_service(&key) {
                                        resolved_owner = Some(found);
                                        break;
                                    }
                                    if i + 1 < attempts {
                                        std::thread::sleep(std::time::Duration::from_millis(2));
                                    }
                                }
                            }
                            if let Some((owner_p, ref val)) = resolved_owner {
                                if owner_p != pid && !is_migrated {
                                    if let Some(t) = ipc_transport() {
                                        let trimmed = val.strip_prefix("0x").unwrap_or(val);
                                        if let Ok(port_num) = u32::from_str_radix(trimmed, 16) {
                                            let fwd_svc = format!("port:{port_num:#x}");
                                            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                                eprintln!(
                                                    "[mach_hub] relay fwd-moved pid={pid} from={} svc={} -> {owner_p}:{fwd_svc} msg_id={:#x}",
                                                    msg.from_pid, msg.service, msg.msg_id
                                                );
                                            }
                                            let _ = t.send_mach_msg_with_ool(
                                                msg.from_pid,
                                                owner_p,
                                                &fwd_svc,
                                                msg.msg_id,
                                                msg.bytes,
                                                msg.ool_segments,
                                            );
                                            continue;
                                        }
                                    }
                                }
                            }
                            let p = resolved_owner
                                .and_then(|(_, v)| {
                                    let trimmed = v.strip_prefix("0x").unwrap_or(&v);
                                    u32::from_str_radix(trimmed, 16).ok()
                                })
                                .unwrap_or(0);
                            (p, owner_pid_num)
                        } else if let Some(hex) = msg
                            .service
                            .strip_prefix("reply:")
                            .or_else(|| msg.service.strip_prefix("port:"))
                        {
                            let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
                            (u32::from_str_radix(trimmed, 16).unwrap_or(0), msg.from_pid)
                        } else {
                            let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                            let p = state
                                .services
                                .get(&msg.service)
                                .copied()
                                .or_else(|| {
                                    (msg.service == "com.apple.xpc.launchd.bootstrap")
                                        .then(crate::darwin::vpm_proc::default_bootstrap_gid)
                                        .flatten()
                                })
                                .and_then(|gid| state.ports.get(&gid))
                                .map(|obj| obj.owner_port)
                                .unwrap_or(0);
                            (p, msg.from_pid)
                        };
                    if dest_port != 0 && !is_reply && !is_migrated {
                        let moved_fwd = {
                            let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                            state
                                .bindings
                                .get(&(pid, dest_port))
                                .and_then(|b| state.remote_services.get(&b.global_id))
                                .filter(|(np, ns)| *np != pid && ns.starts_with("moved:"))
                                .cloned()
                        };
                        if let Some((new_pid, new_svc)) = moved_fwd {
                            if let Some(t) = ipc_transport() {
                                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                    eprintln!(
                                        "[mach_hub] relay fwd-port pid={pid} from={} dest={dest_port:#x} -> {new_pid}:{new_svc} msg_id={:#x}",
                                        msg.from_pid, msg.msg_id
                                    );
                                }
                                let _ = t.send_mach_msg_with_ool(
                                    msg.from_pid,
                                    new_pid,
                                    &new_svc,
                                    msg.msg_id,
                                    msg.bytes,
                                    msg.ool_segments,
                                );
                                continue;
                            }
                        }
                    }
                    if dest_port == 0 || !owner.ports.has_receive(dest_port) {
                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            eprintln!(
                                "[mach_hub] relay drop pid={pid} from={} svc={} dest={dest_port:#x} has_recv={}",
                                msg.from_pid,
                                msg.service,
                                dest_port != 0 && owner.ports.has_receive(dest_port)
                            );
                        }
                        continue;
                    }
                    let mut bytes = msg.bytes;
                    if is_migrated && bytes.len() >= 24 {
                        // Migrated messages were already copyout-swapped when the previous
                        // owner received them: `msgh_remote_port` is the reply port (in
                        // `desc_from_pid`'s namespace) and `msgh_local_port` is the old
                        // receive port. Do NOT swap them a second time.
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_remote = read_u32(&bytes, 8);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let orig_local_disp = (orig_bits >> 8) & 0x1f;
                        let mut rx_remote_port = 0u32;
                        let mut rx_remote_disp = 0u32;
                        if orig_remote != 0 && orig_remote_disp != 0 {
                            let target = ipc_transport()
                                .and_then(|t| {
                                    t.lookup_service(&format!(
                                        "reply_owner:{desc_from_pid}:{orig_remote:#x}"
                                    ))
                                    .ok()
                                    .flatten()
                                    .or_else(|| {
                                        t.lookup_service(&format!(
                                            "port_owner:{desc_from_pid}:{orig_remote:#x}"
                                        ))
                                        .ok()
                                        .flatten()
                                        .map(|(p, h)| (p, format!("port:{h}")))
                                    })
                                })
                                .unwrap_or((desc_from_pid, format!("port:{orig_remote:#x}")));
                            if let Some(proxy_reply) = owner.ports.construct_send() {
                                let gid = hub.alloc_global_id();
                                let mut state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                state.ports.insert(
                                    gid,
                                    PortObject {
                                        owner_pid: target.0,
                                        owner_port: orig_remote,
                                        send_holders: vec![(pid, proxy_reply)],
                                        port_destroyed_notify: None,
                                    },
                                );
                                state.bindings.insert(
                                    (pid, proxy_reply),
                                    PortBinding {
                                        global_id: gid,
                                        is_send_once: orig_remote_disp == 21
                                            || orig_remote_disp == 18,
                                    },
                                );
                                state.remote_services.insert(gid, target);
                                rx_remote_port = proxy_reply;
                                rx_remote_disp = match orig_remote_disp {
                                    21 | 18 => 18u32,
                                    20 | 17 | 19 => 17u32,
                                    other => other,
                                };
                            }
                        }
                        let new_bits = (orig_bits & 0x8000_0000)
                            | (orig_local_disp << 8)
                            | (rx_remote_disp & 0x1f);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, rx_remote_port);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if !is_reply && bytes.len() >= 24 {
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_local = read_u32(&bytes, 12);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let orig_local_disp = (orig_bits >> 8) & 0x1f;
                        let rx_local_disp = match orig_remote_disp {
                            21 | 18 => 18u32,
                            20 | 17 | 19 => 17u32,
                            other => other,
                        };
                        let mut rx_remote_disp = 0u32;
                        let mut rx_remote_port = 0u32;
                        if orig_local != 0 && orig_local_disp != 0 {
                            if let Some(proxy_reply) = owner.ports.construct_send() {
                                let gid = hub.alloc_global_id();
                                let mut state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                state.ports.insert(
                                    gid,
                                    PortObject {
                                        owner_pid: msg.from_pid,
                                        owner_port: orig_local,
                                        send_holders: vec![(pid, proxy_reply)],
                                        port_destroyed_notify: None,
                                    },
                                );
                                state.bindings.insert(
                                    (pid, proxy_reply),
                                    PortBinding {
                                        global_id: gid,
                                        is_send_once: orig_local_disp == 21 || orig_local_disp == 18,
                                    },
                                );
                                state.remote_services.insert(
                                    gid,
                                    (msg.from_pid, format!("reply:{orig_local:#x}")),
                                );
                                rx_remote_port = proxy_reply;
                                rx_remote_disp = match orig_local_disp {
                                    21 | 18 => 18u32,
                                    20 | 17 | 19 => 17u32,
                                    other => other,
                                };
                            }
                        }
                        // XNU `ipc_kmsg_copyout_header`: swap remote/local ports & dispositions.
                        // Receiver sees `dest_port` in `msgh_local_port` (offset 12) and the
                        // reply right in `msgh_remote_port` (offset 8). Clear foreign voucher.
                        let new_bits = (orig_bits & 0x8000_0000)
                            | (rx_local_disp << 8)
                            | (rx_remote_disp & 0x1f);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, rx_remote_port);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if is_reply && bytes.len() >= 24 {
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let rx_local_disp = match orig_remote_disp {
                            21 | 18 => 18u32,
                            20 | 17 | 19 => 17u32,
                            other => other,
                        };
                        let new_bits = (orig_bits & 0x8000_0000) | (rx_local_disp << 8);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, 0);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if bytes.len() >= 12 {
                        write_u32(&mut bytes, 12, dest_port);
                    }
                    // Translate complex Mach port descriptor dispositions & names
                    // (e.g. `launchd` -> `xpcproxy` `0x400002bc` job payload).
                    let reply_svc = if is_reply {
                        take_pending_svc_reply(pid, dest_port)
                    } else {
                        None
                    };
                    let mut ool_segments: Vec<DeliveredOolSegment> = msg
                        .ool_segments
                        .into_iter()
                        .map(|s| DeliveredOolSegment {
                            descriptor_address_offset: s.descriptor_address_offset,
                            data: s.data,
                        })
                        .collect();
                    if bytes.len() >= 28 && (read_u32(&bytes, 0) & 0x8000_0000) != 0 {
                        let desc_count = read_u32(&bytes, 24) as usize;
                        let mut off = 28usize;
                        for idx in 0..desc_count.min(64) {
                            if off + 12 > bytes.len() {
                                break;
                            }
                            let desc_type = bytes[off + 11];
                            match desc_type {
                                0 | 4 => {
                                    // MACH_MSG_PORT_DESCRIPTOR (12B, name@+0) or
                                    // MACH_MSG_GUARDED_PORT_DESCRIPTOR (16B, name@+12).
                                    let is_guarded = desc_type == 4;
                                    if is_guarded && off + 16 > bytes.len() {
                                        break;
                                    }
                                    let name_off = if is_guarded { off + 12 } else { off };
                                    let orig_name = read_u32(&bytes, name_off);
                                    let orig_disp = bytes[off + 10];
                                    let rx_disp = match orig_disp {
                                        21 | 18 => 18u8,
                                        20 | 17 | 19 => 17u8,
                                        16 => 16u8,
                                        other => other,
                                    };
                                    bytes[off + 10] = rx_disp;
                                    if orig_name != 0 {
                                        let new_name = if rx_disp == 16 {
                                            owner.ports.allocate_receive().unwrap_or(0)
                                        } else {
                                            owner.ports.construct_send().unwrap_or(0)
                                        };
                                        if new_name != 0 {
                                            let gid = hub.alloc_global_id();
                                            let (target_pid, target_svc) = if rx_disp == 16 {
                                                // MOVE_RECEIVE: this process now owns the receive right.
                                                if let Some(transport) = ipc_transport() {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}",
                                                    );
                                                    let _ = transport.register_service(
                                                        pid,
                                                        &key,
                                                        &format!("{new_name:#x}"),
                                                    );
                                                    if let Some((true, ref svc_name)) = reply_svc {
                                                        let svc_key =
                                                            format!("svc_owner:{svc_name}");
                                                        let _ = transport.register_service(
                                                            pid,
                                                            &svc_key,
                                                            &format!("{new_name:#x}"),
                                                        );
                                                        if std::env::var_os("HM_TRACE_BOOTSTRAP")
                                                            .is_some()
                                                        {
                                                            eprintln!(
                                                                "[mach_hub] svc_owner register {svc_name} -> {pid}:{new_name:#x}"
                                                            );
                                                        }
                                                    }
                                                }
                                                (pid, format!("port:{new_name:#x}"))
                                            } else {
                                                // SEND / SEND_ONCE: check if checked-in service or receive right moved.
                                                let moved_by_svc = if let Some((false, ref svc_name)) =
                                                    reply_svc
                                                {
                                                    ipc_transport().and_then(|t| {
                                                        t.lookup_service(&format!(
                                                            "svc_owner:{svc_name}"
                                                        ))
                                                        .ok()
                                                        .flatten()
                                                    })
                                                } else {
                                                    None
                                                };
                                                let moved = moved_by_svc.or_else(|| {
                                                    ipc_transport().and_then(|t| {
                                                        let key = format!(
                                                            "port_owner:{desc_from_pid}:{orig_name:#x}",
                                                        );
                                                        t.lookup_service(&key).ok().flatten()
                                                    })
                                                });
                                                if let Some((owner_pid, owner_port_hex)) = moved {
                                                    (owner_pid, format!("port:{owner_port_hex}"))
                                                } else {
                                                    (desc_from_pid, format!("port:{orig_name:#x}"))
                                                }
                                            };
                                            let mut state =
                                                hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                            state.ports.insert(
                                                gid,
                                                PortObject {
                                                    owner_pid: target_pid,
                                                    owner_port: if rx_disp == 16 {
                                                        new_name
                                                    } else {
                                                        orig_name
                                                    },
                                                    send_holders: if rx_disp == 16 {
                                                        Vec::new()
                                                    } else {
                                                        vec![(pid, new_name)]
                                                    },
                                                    port_destroyed_notify: None,
                                                },
                                            );
                                            if rx_disp == 16 {
                                                let pd_key = format!(
                                                    "pd_notify:{desc_from_pid}:{orig_name:#x}"
                                                );
                                                drop(state);
                                                let pd_target = ipc_transport().and_then(|t| {
                                                    t.lookup_service(&pd_key).ok().flatten()
                                                });
                                                if let Some((npid, nport_hex)) = pd_target {
                                                    let mut st = hub
                                                        .inner
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    st.remote_pd_notify.insert(
                                                        (pid, new_name),
                                                        (npid, nport_hex, orig_name),
                                                    );
                                                }
                                            } else {
                                                state.bindings.insert(
                                                    (pid, new_name),
                                                    PortBinding {
                                                        global_id: gid,
                                                        is_send_once: rx_disp == 18,
                                                    },
                                                );
                                                state
                                                    .remote_services
                                                    .insert(gid, (target_pid, target_svc.clone()));
                                                drop(state);
                                                #[cfg(unix)]
                                                if let Some(transport) = ipc_transport() {
                                                    #[cfg(target_os = "macos")]
                                                    let resolved_task_pid = if orig_name == 0x103 {
                                                        Some(desc_from_pid)
                                                    } else {
                                                        transport
                                                            .lookup_service(&format!(
                                                                "task_port:{desc_from_pid}:{orig_name:#x}"
                                                            ))
                                                            .ok()
                                                            .flatten()
                                                            .and_then(|(_, val)| val.parse::<u32>().ok())
                                                    };
                                                    #[cfg(target_os = "macos")]
                                                    if let Some(tpid) = resolved_task_pid {
                                                        let mut st = hub
                                                            .inner
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        st.task_pids_by_port.insert(gid, tpid);
                                                        st.task_ports_by_pid
                                                            .entry(tpid)
                                                            .or_insert(gid);
                                                        st.remote_services.remove(&gid);
                                                        drop(st);
                                                        let _ = transport.register_service(
                                                            pid,
                                                            &format!("task_port:{pid}:{new_name:#x}"),
                                                            &tpid.to_string(),
                                                        );
                                                    }
                                                    let me_key = format!(
                                                        "mem_entry:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    if let Ok(Some((_, val))) =
                                                        transport.lookup_service(&me_key)
                                                    {
                                                        let parts: Vec<&str> =
                                                            val.splitn(4, ':').collect();
                                                        if parts.len() == 4 {
                                                            let size = parts[0]
                                                                .parse::<u64>()
                                                                .unwrap_or(0);
                                                            let base_offset = parts[1]
                                                                .parse::<u64>()
                                                                .unwrap_or(0);
                                                            let immutable = parts[2] == "1";
                                                            let shm_path = parts[3].to_string();
                                                            let fd = open_cross_process_fd(
                                                                &shm_path, immutable,
                                                            );
                                                            if fd >= 0 && size > 0 {
                                                                let mut st = hub
                                                                    .inner
                                                                    .lock()
                                                                    .unwrap_or_else(|e| {
                                                                        e.into_inner()
                                                                    });
                                                                st.memory_entries.insert(
                                                                    gid,
                                                                    MemoryEntry {
                                                                        fd,
                                                                        owns_fd: true,
                                                                        src_addr: 0,
                                                                        size,
                                                                        base_offset,
                                                                        immutable,
                                                                        shm_path: Some(shm_path),
                                                                        #[cfg(target_os = "macos")]
                                                                        owns_shm_path: false,
                                                                    },
                                                                );
                                                                drop(st);
                                                                let _ = transport.register_service(
                                                                    pid,
                                                                    &format!(
                                                                        "mem_entry:{pid}:{new_name:#x}"
                                                                    ),
                                                                    &val,
                                                                );
                                                            }
                                                        }
                                                    } else if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "iosurf_port:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        if let Ok(surface_id) = val.parse::<u32>() {
                                                            let mut st = hub
                                                                .inner
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            st.iosurface_ports
                                                                .insert(gid, surface_id);
                                                            drop(st);
                                                            let _ = transport.register_service(
                                                                pid,
                                                                &format!(
                                                                    "iosurf_port:{pid}:{new_name:#x}"
                                                                ),
                                                                &val,
                                                            );
                                                        }
                                                    } else if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "fileport:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        let parts: Vec<&str> =
                                                            val.splitn(3, '\t').collect();
                                                        if parts.len() == 3 {
                                                            let kind = if parts[0] == "1" {
                                                                crate::vfs::DescriptorKind::Socket
                                                            } else {
                                                                crate::vfs::DescriptorKind::File
                                                            };
                                                            let guest_path =
                                                                parts[1].as_bytes().to_vec();
                                                            let host_path = parts[2];
                                                            let fd = open_cross_process_fd(
                                                                host_path, false,
                                                            );
                                                            if fd >= 0 {
                                                                let mut st = hub
                                                                    .inner
                                                                    .lock()
                                                                    .unwrap_or_else(|e| {
                                                                        e.into_inner()
                                                                    });
                                                                st.fileports.insert(
                                                                    gid,
                                                                    FileportEntry {
                                                                        host_fd: fd,
                                                                        path: guest_path,
                                                                        kind,
                                                                    },
                                                                );
                                                                drop(st);
                                                                let _ = transport.register_service(
                                                                    pid,
                                                                    &format!(
                                                                        "fileport:{pid}:{new_name:#x}"
                                                                    ),
                                                                    &val,
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            write_u32(&mut bytes, name_off, new_name);
                                            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                                eprintln!(
                                                    "[mach_hub] relay desc[{idx}] pid={pid} type={desc_type} port {orig_name:#x}->{new_name:#x} disp {orig_disp}->{rx_disp} target={target_pid}:{target_svc}"
                                                );
                                            }
                                        }
                                    }
                                    off += if is_guarded { 16 } else { 12 };
                                }
                                1 | 3 => off += 16, // OOL / OOL_VOLATILE
                                2 => {
                                    // MACH_MSG_OOL_PORTS_DESCRIPTOR (16 bytes)
                                    if off + 16 > bytes.len() {
                                        break;
                                    }
                                    let orig_disp = bytes[off + 10];
                                    let rx_disp = match orig_disp {
                                        21 | 18 => 18u8,
                                        20 | 17 | 19 => 17u8,
                                        16 => 16u8,
                                        other => other,
                                    };
                                    bytes[off + 10] = rx_disp;
                                    if let Some(seg) = ool_segments
                                        .iter_mut()
                                        .find(|s| s.descriptor_address_offset == off)
                                    {
                                        let count = seg.data.len() / 4;
                                        for pi in 0..count {
                                            let p_off = pi * 4;
                                            let orig_name = u32::from_le_bytes([
                                                seg.data[p_off],
                                                seg.data[p_off + 1],
                                                seg.data[p_off + 2],
                                                seg.data[p_off + 3],
                                            ]);
                                            if orig_name == 0 {
                                                continue;
                                            }
                                            let new_name = if rx_disp == 16 {
                                                owner.ports.allocate_receive().unwrap_or(0)
                                            } else {
                                                owner.ports.construct_send().unwrap_or(0)
                                            };
                                            if new_name == 0 {
                                                continue;
                                            }
                                            let gid = hub.alloc_global_id();
                                            let (target_pid, target_svc) = if rx_disp == 16 {
                                                if let Some(transport) = ipc_transport() {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    let _ = transport.register_service(
                                                        pid,
                                                        &key,
                                                        &format!("{new_name:#x}"),
                                                    );
                                                }
                                                (pid, format!("port:{new_name:#x}"))
                                            } else {
                                                let moved = ipc_transport().and_then(|t| {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    t.lookup_service(&key).ok().flatten()
                                                });
                                                if let Some((owner_pid, owner_port_hex)) = moved {
                                                    (owner_pid, format!("port:{owner_port_hex}"))
                                                } else {
                                                    (desc_from_pid, format!("port:{orig_name:#x}"))
                                                }
                                            };
                                            {
                                                let mut state = hub
                                                    .inner
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                state.ports.insert(
                                                    gid,
                                                    PortObject {
                                                        owner_pid: target_pid,
                                                        owner_port: if rx_disp == 16 {
                                                            new_name
                                                        } else {
                                                            orig_name
                                                        },
                                                        send_holders: if rx_disp == 16 {
                                                            Vec::new()
                                                        } else {
                                                            vec![(pid, new_name)]
                                                        },
                                                        port_destroyed_notify: None,
                                                    },
                                                );
                                                if rx_disp != 16 {
                                                    state.bindings.insert(
                                                        (pid, new_name),
                                                        PortBinding {
                                                            global_id: gid,
                                                            is_send_once: rx_disp == 18,
                                                        },
                                                    );
                                                    state
                                                        .remote_services
                                                        .insert(gid, (target_pid, target_svc));
                                                }
                                            }
                                            #[cfg(unix)]
                                            if rx_disp != 16 {
                                                if let Some(transport) = ipc_transport() {
                                                    if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "iosurf_port:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        if let Ok(surface_id) = val.parse::<u32>() {
                                                            let mut st = hub
                                                                .inner
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            st.iosurface_ports
                                                                .insert(gid, surface_id);
                                                            drop(st);
                                                            let _ = transport.register_service(
                                                                pid,
                                                                &format!(
                                                                    "iosurf_port:{pid}:{new_name:#x}"
                                                                ),
                                                                &val,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            seg.data[p_off..p_off + 4]
                                                .copy_from_slice(&new_name.to_le_bytes());
                                        }
                                    }
                                    off += 16;
                                }
                                _ => break,
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if bytes.len() >= 24 && std::env::var_os("HM_TRACE_CARENDER").is_some() {
                        let mid = read_u32(&bytes, 20);
                        if (0x9c00..=0x9dff).contains(&mid) {
                            let ret = if bytes.len() >= 36 {
                                read_u32(&bytes, 32) as i32
                            } else {
                                0
                            };
                            eprintln!(
                                "[ca_trace] RECV pid={pid} from={} svc={} dest={dest_port:#x} id={mid:#x} len={} ool={} ret={ret}",
                                msg.from_pid,
                                msg.service,
                                bytes.len(),
                                ool_segments.len()
                            );
                        }
                    }
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        let msg_id = if bytes.len() >= 24 {
                            read_u32(&bytes, 20)
                        } else {
                            0
                        };
                        let bits = if bytes.len() >= 4 {
                            read_u32(&bytes, 0)
                        } else {
                            0
                        };
                        let loc = if bytes.len() >= 16 {
                            read_u32(&bytes, 12)
                        } else {
                            0
                        };
                        eprintln!(
                            "[mach_hub] relay recv pid={pid} from={} svc={} dest={dest_port:#x} bits={bits:#x} loc={loc:#x} msg_id={msg_id:#x} len={}",
                            msg.from_pid,
                            msg.service,
                            bytes.len()
                        );
                        if bytes.len() > 24 {
                            let preview: String = bytes[24..]
                                .iter()
                                .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
                                .collect();
                            let err_note = bytes
                                .windows(6)
                                .position(|w| w == b"error\0")
                                .and_then(|pos| {
                                    let val_off = (pos + 6 + 3) & !3;
                                    // 4-byte XPC type tag + 8-byte i64 value
                                    if val_off + 12 <= bytes.len() {
                                        let v = i64::from_le_bytes(
                                            bytes[val_off + 4..val_off + 12].try_into().ok()?,
                                        );
                                        Some(format!(" [xpc_error={v}]"))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_default();
                            let mut xpc_fields = String::new();
                            if msg_id == 0x4000_0324 || msg_id == 0x4000_0325 {
                                if let Some(payload) = MachHub::extract_xpc_payload(&bytes, (bits & 0x8000_0000) != 0) {
                                    if let Some(root) = crate::xpc::XpcDecoder::parse_root(payload) {
                                        let h = crate::xpc::XpcDecoder::dictionary_get(root, b"handle")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let t = crate::xpc::XpcDecoder::dictionary_get(root, b"type")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let f = crate::xpc::XpcDecoder::dictionary_get(root, b"flags")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let lh = crate::xpc::XpcDecoder::dictionary_get(root, b"lookup-handle")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let nm = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
                                            .and_then(crate::xpc::XpcDecoder::string)
                                            .unwrap_or("?");
                                        xpc_fields = format!(" [xpc name={nm} handle={h:?} type={t:?} flags={f:#x?} lh={lh:?}]");
                                    }
                                }
                            }
                            eprintln!("[mach_hub] relay body: {preview}{err_note}{xpc_fields}");
                        }
                    }
                    let pushed = owner.vpm_inbox.push(DeliveredMessage {
                        dest_port,
                        bytes,
                        ool_segments,
                        auxiliary: Vec::new(),
                        sender_pid: msg.from_pid,
                        sender_uid: 0,
                        sender_tid: 1,
                    });
                    if pushed {
                        owner
                            .workqueue
                            .machport_message_arrived(&owner.ports, dest_port);
                        owner.xpc.notify();
                    }
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[mach_hub] relay pushed pid={pid} dest={dest_port:#x} ok={pushed}"
                        );
                    }
                }
            }
        })
        .ok()
}

