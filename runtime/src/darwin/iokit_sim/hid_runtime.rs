//! IOHIDEventService runtime queue management and touch/button/scroll/
//! orientation/motion event injection.

use super::*;

// ---- HidEvent wire structures (`IOHIDEventCreateWithBytes`) live in `crate::darwin::hid` ----

pub(super) fn ensure_hid_service_locked<'a>(
    hid: &'a mut HidRuntime,
    reg: &SimRegistry,
    node: usize,
) -> &'a mut HidServiceBinding {
    if let Some(pos) = hid.services.iter().position(|s| s.node == node) {
        return &mut hid.services[pos];
    }
    let props = &reg.nodes[node].props;
    let usage_page = props
        .get("PrimaryUsagePage")
        .and_then(|v| v.integer())
        .unwrap_or(0) as u32;
    let usage = props
        .get("PrimaryUsage")
        .and_then(|v| v.integer())
        .unwrap_or(0) as u32;
    let node_id = reg.nodes[node].id;
    hid.services.push(HidServiceBinding {
        node,
        node_id,
        usage_page,
        usage,
        shared_fd: -1,
        host_queue: std::ptr::null_mut(),
        guest_mappings: HashMap::new(),
        owner_pid: 0,
        notify_port: 0,
        input_time_ns: 0,
        display_id: props.get("DisplayID").and_then(|v| v.integer()).unwrap_or(0) as u32,
    });
    hid.services.last_mut().unwrap()
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn hid_log_maps_for_addr(addr: usize, queue_base: usize, fd: i32, len: usize) {
    let end = addr.saturating_add(len);
    let q_end = queue_base.saturating_add(HID_QUEUE_BYTES as usize);
    let mut matches = String::new();
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            let Some((range, _)) = line.split_once(' ') else {
                continue;
            };
            let Some((s, e)) = range.split_once('-') else {
                continue;
            };
            let (Ok(start), Ok(stop)) = (usize::from_str_radix(s, 16), usize::from_str_radix(e, 16))
            else {
                continue;
            };
            let hits_dst = start < end && stop > addr;
            let hits_q = start < q_end && stop > queue_base;
            if hits_dst || hits_q {
                if !matches.is_empty() {
                    matches.push_str(" | ");
                }
                matches.push_str(line);
                if matches.len() > 700 {
                    break;
                }
            }
        }
    }
    eprintln!(
        "SimHidQueueFault: dst={:#x}..{:#x} len={} queue={:#x}..{:#x} fd={} maps=[{}]",
        addr, end, len, queue_base, q_end, fd, matches
    );
}

/// Write `data` to `dst` in `svc.host_queue`.
///
/// Uses `process_vm_writev` on Linux/HarmonyOS so an unexpected `SEGV_ACCERR`
/// on the shared queue page logs `/proc/self/maps` and drops the sample
/// instead of crashing the entire host process from `SensorAgentProxy`.
#[inline]
unsafe fn hid_queue_write_bytes(
    dst: *mut u8,
    src: &[u8],
    queue_base: *mut u32,
    fd: i32,
) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        #[repr(C)]
        struct IoVec {
            iov_base: *mut c_void,
            iov_len: usize,
        }
        extern "C" {
            fn getpid() -> i32;
            fn process_vm_writev(
                pid: i32,
                local_iov: *const IoVec,
                liovcnt: usize,
                remote_iov: *const IoVec,
                riovcnt: usize,
                flags: usize,
            ) -> isize;
        }
        let local = IoVec {
            iov_base: src.as_ptr() as *mut c_void,
            iov_len: src.len(),
        };
        let remote = IoVec {
            iov_base: dst as *mut c_void,
            iov_len: src.len(),
        };
        let written = process_vm_writev(getpid(), &local, 1, &remote, 1, 0);
        if written == src.len() as isize {
            return true;
        }
        let err = if written < 0 {
            std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
        } else {
            0
        };
        // EFAULT (14): page is unmapped or non-writable; log and drop instead of crashing.
        if err == 14 || (written >= 0 && written != src.len() as isize) {
            static FAULT_LOGS: AtomicU32 = AtomicU32::new(0);
            if FAULT_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
                hid_log_maps_for_addr(dst as usize, queue_base as usize, fd, src.len());
            }
            return false;
        }
        // Fallback if process_vm_writev is blocked by seccomp/kernel (ENOSYS/EPERM).
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        return true;
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let _ = (queue_base, fd);
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        true
    }
}

pub(super) fn hid_enqueue_bytes(
    svc: &mut HidServiceBinding,
    data: &[u8],
    force_notify: bool,
) -> Option<(u32, u32, Vec<u8>)> {
    if svc.host_queue.is_null() || svc.notify_port == 0 || svc.owner_pid == 0 {
        return None;
    }
    let size = u32::try_from(data.len()).ok()?;
    let entry = size.checked_add(4)?;
    if entry == 0 || entry >= HID_QUEUE_SIZE {
        return None;
    }
    unsafe {
        let head_atom = &*(svc.host_queue.add(1) as *const AtomicU32);
        let tail_atom = &*(svc.host_queue.add(2) as *const AtomicU32);
        let head = head_atom.load(Ordering::Acquire);
        let tail = tail_atom.load(Ordering::Acquire);
        if head > HID_QUEUE_SIZE || tail > HID_QUEUE_SIZE {
            return None;
        }
        let entries_base = svc.host_queue.add(3) as *mut u8;
        let size_bytes = size.to_le_bytes();
        let q_base = svc.host_queue;
        let q_fd = svc.shared_fd;

        let new_tail = if tail >= head {
            if tail.checked_add(entry).is_some_and(|end| end <= HID_QUEUE_SIZE) {
                if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd)
                    || !hid_queue_write_bytes(entries_base.add(tail as usize + 4), data, q_base, q_fd)
                {
                    return None;
                }
                tail + entry
            } else if head > entry {
                if !hid_queue_write_bytes(entries_base, &size_bytes, q_base, q_fd) {
                    return None;
                }
                if HID_QUEUE_SIZE - tail >= 4 {
                    if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd) {
                        return None;
                    }
                }
                if !hid_queue_write_bytes(entries_base.add(4), data, q_base, q_fd) {
                    return None;
                }
                entry
            } else {
                return None;
            }
        } else if head - tail > entry {
            if !hid_queue_write_bytes(entries_base.add(tail as usize), &size_bytes, q_base, q_fd)
                || !hid_queue_write_bytes(entries_base.add(tail as usize + 4), data, q_base, q_fd)
            {
                return None;
            }
            tail + entry
        } else {
            return None;
        };

        tail_atom.store(new_tail, Ordering::SeqCst);
        std::sync::atomic::fence(Ordering::SeqCst);
        if force_notify || tail == head_atom.load(Ordering::SeqCst) {
            // Queue transitioned empty -> non-empty (or forced for Down/Up/Cancel so
            // an interactive touch can never be stranded by an ARM64 store/load race).
            let mut msg = vec![0u8; 24];
            msg[0..4].copy_from_slice(&0x1100u32.to_le_bytes()); // MOVE_SEND local
            msg[4..8].copy_from_slice(&24u32.to_le_bytes());
            msg[12..16].copy_from_slice(&svc.notify_port.to_le_bytes());
            return Some((svc.owner_pid, svc.notify_port, msg));
        }
    }
    None
}

/// Inject a multi-touch contact (`finger` 0..4, `phase` 0=Down, 1=Move, 2=Up, 3=Cancel,
/// `x`/`y` normalized `0.0..=1.0`, `time_ns` host monotonic ns or `0`).
pub fn inject_hid_touch(finger: u32, phase: u32, x: f32, y: f32, time_ns: u64) {
    if finger >= 5 || phase > 3 {
        return;
    }
    ensure_registry_loaded();
    let (pending_notify, orient_notify) = {
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let orient_notify = if phase == 0 && !FIRST_ORIENTATION_SENT.swap(true, Ordering::AcqRel) {
            if let Some(o_idx) = hid.services.iter().position(|s| {
                s.usage_page == USAGE_PAGE_SENSOR && s.usage == USAGE_DEVICE_ORIENTATION
            }) {
                let orient = CURRENT_ORIENTATION.load(Ordering::Acquire).clamp(1, 6);
                let o_node_id = hid.services[o_idx].node_id;
                let o_ts = mach_time_of(&mut hid.services[o_idx].input_time_ns, time_ns);
                let pkt = hid::orientation::build_host_packet(o_ts, o_node_id, orient);
                hid_enqueue_bytes(&mut hid.services[o_idx], pkt.as_wire_bytes(), true)
            } else {
                None
            }
        } else {
            None
        };
        let is_touch = |s: &HidServiceBinding| {
            s.usage_page == USAGE_PAGE_DIGITIZER && s.usage == USAGE_TOUCH_SCREEN
        };
        // iPhone Duo: disp0 (DisplayID = 1, mainTouchscreen) is always the active
        // primary display in both folded and unfolded postures.
        let active_display_id: u32 = 1;
        let routed = hid
            .services
            .iter()
            .position(|s| is_touch(s) && s.display_id == active_display_id)
            .or_else(|| hid.services.iter().position(|s| is_touch(s) && s.display_id == 0));
        let Some(svc_idx) = routed.or_else(|| hid.services.iter().position(|s| is_touch(s)))
        else {
            if let Some((owner_pid, notify_port, msg)) = orient_notify {
                drop(hid);
                let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
                    owner_pid,
                    notify_port,
                    msg,
                );
            }
            return;
        };
        let node_id = hid.services[svc_idx].node_id;

        let f_idx = finger as usize;
        // Synthesize lift/cancel if duplicate Down, or ignore orphan Move/Up.
        if phase == 0 && hid.fingers[f_idx].down {
            hid.fingers[f_idx].down = false;
        } else if phase != 0 && !hid.fingers[f_idx].down {
            return;
        }

        let cx = x.clamp(0.0, 1.0);
        let cy = y.clamp(0.0, 1.0);
        hid.fingers[f_idx].x = cx;
        hid.fingers[f_idx].y = cy;
        hid.fingers[f_idx].down = phase < 2;

        const K_RANGE: u32 = 1;
        const K_TOUCH: u32 = 2;
        const K_POSITION: u32 = 4;
        const K_CANCEL: u32 = 1 << 7;
        const K_FROM_EDGE_TIP: u32 = 1 << 11;
        const K_OPT_ABSOLUTE: u32 = 1;
        const K_OPT_RANGE: u32 = 1 << 16;
        const K_OPT_TOUCH: u32 = 1 << 17;
        const K_OPT_DISPLAY_INTEGRATED: u32 = 1 << 19;
        const K_DIGITIZER: u32 = 11;
        const K_HAND: u32 = 3;
        const K_FINGER: u32 = 2;

        let pw = PANEL_WIDTH.load(Ordering::Acquire).max(1) as f32;
        let ph = PANEL_HEIGHT.load(Ordering::Acquire).max(1) as f32;
        let ppi = PANEL_PPI.load(Ordering::Acquire).max(227) as f32;
        // Edge-tip rim threshold so top-right Control Center swipe (~50pt status bar)
        // and bottom-edge Home swipe reliably set `kIOHIDDigitizerEventFromEdgeTip`
        // even when starting slightly below HarmonyOS's own `SCBGestureTopBar`.
        let rim_x = ((2.5 / 25.4) * ppi / pw).max(0.035);
        let rim_y = ((2.5 / 25.4) * ppi / ph).max(0.06);
        if phase == 0 {
            hid.fingers[f_idx].from_edge =
                cx < rim_x || cx > 1.0 - rim_x || cy < rim_y || cy > 1.0 - rim_y;
        }
        let mut change = if phase == 1 {
            K_POSITION
        } else {
            K_RANGE | K_TOUCH
        };
        if phase == 3 {
            change |= K_CANCEL;
        }
        if hid.fingers[f_idx].from_edge {
            change |= K_FROM_EDGE_TIP;
        }
        let any_down = hid.fingers.iter().any(|g| g.down);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);

        let mut elements = [HidDigitizerElement::default(); 6];
        let head_opts = K_OPT_ABSOLUTE | if any_down { K_OPT_RANGE | K_OPT_TOUCH } else { 0 };
        let head = HidEventHeader {
            timestamp: ts,
            sender: node_id,
            options: head_opts,
            attribute_length: 0,
            event_count: 0,
        };
        let mut hand = HidDigitizerEventData {
            size: std::mem::size_of::<HidDigitizerEventData>() as u32,
            event_type: K_DIGITIZER,
            options: head_opts | K_OPT_DISPLAY_INTEGRATED,
            x: cx as f64,
            y: cy as f64,
            transducer_type: K_HAND,
            event_mask: change & !K_FROM_EDGE_TIP,
            ..Default::default()
        };

        let mut count = 1usize;
        for k in 0..5usize {
            let g = hid.fingers[k];
            let changed = k == f_idx;
            if !g.down && !changed {
                continue;
            }
            let e_opts = K_OPT_ABSOLUTE | if g.down { K_OPT_RANGE | K_OPT_TOUCH } else { 0 };
            let e_mask = if changed { change } else { 0 };
            let finger_ev = HidDigitizerEventData {
                size: std::mem::size_of::<HidDigitizerEventData>() as u32,
                event_type: K_DIGITIZER,
                options: e_opts,
                depth: 1,
                x: g.x as f64,
                y: g.y as f64,
                transducer_index: (k + 1) as u32,
                transducer_type: K_FINGER,
                identity: (k + 2) as u32,
                event_mask: e_mask,
                orientation_type: 2,
                quality: 1.0,
                density: 1.0,
                irregularity: 1.0,
                major_radius: 5.0,
                minor_radius: 5.0,
                ..Default::default()
            };
            hand.child_event_mask |= e_mask;
            elements[count].h = HidEventHeader {
                options: e_opts,
                ..head
            };
            elements[count].e = finger_ev;
            count += 1;
        }
        elements[0].h = head;
        elements[0].e = hand;
        for elem in elements.iter_mut().take(count) {
            elem.h.event_count = count as u32;
        }

        let byte_len = count * std::mem::size_of::<HidDigitizerElement>();
        let raw_bytes =
            unsafe { std::slice::from_raw_parts(elements.as_ptr().cast::<u8>(), byte_len) };
        (
            hid_enqueue_bytes(&mut hid.services[svc_idx], raw_bytes, true),
            orient_notify,
        )
    };
    if let Some((owner_pid, notify_port, msg)) = orient_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

/// Inject a hardware button event (e.g. `usage_page=0x0C, usage=0x40` for Home,
/// `0x30` for Lock/Power, `0xE9`/`0xEA` for Volume Up/Down).
pub fn inject_hid_button(usage_page: u32, usage: u32, down: bool, time_ns: u64) {
    ensure_registry_loaded();
    let pending_notify = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        if usage_page == USAGE_PAGE_TELEPHONY && usage == USAGE_RINGER {
            RINGER_ON.store(down, Ordering::Release);
        }
        let target_pair = if usage_page == 0x07 && crate::darwin::sysctl::tv_guest() == Some(TvGuest::AppleTv) {
            (1, 6) // Generic Desktop / Keyboard
        } else if usage_page == USAGE_PAGE_TELEPHONY && usage == USAGE_RINGER {
            (USAGE_PAGE_TELEPHONY, USAGE_TELEPHONY_PHONE)
        } else {
            (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL)
        };
        let Some(svc_idx) = hid
            .services
            .iter()
            .position(|s| (s.usage_page, s.usage) == target_pair)
        else {
            return;
        };
        let node_id = reg
            .nodes
            .get(hid.services[svc_idx].node)
            .map(|n| n.id)
            .unwrap_or(0x1_0000_0109);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);
        let elem = hid::keyboard::build_element(ts, node_id, usage_page, usage, down);
        hid_enqueue_bytes(&mut hid.services[svc_idx], elem.as_wire_bytes(), true)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

// Neither the ArkUI slider nor a guest IOConnect callback should wait for
// Mach IPC. Coalesce bursts by reading the latest angle on the worker.
pub(super) fn schedule_hinge_sample() {
    static TX: OnceLock<Option<std::sync::mpsc::SyncSender<()>>> = OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("hm-hinge".into())
            .spawn(move || {
                let mut previous: Option<(u64, f64)> = None;
                while rx.recv().is_ok() {
                    let angle = f64::from(DUO_HINGE_ANGLE_MILLIDEG.load(Ordering::Acquire)) / 1000.;
                    let pending_list = {
                        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                        let mut out = Vec::with_capacity(2);
                        if let Some(svc) = hid.services.iter_mut().find(|s| {
                            hid::hinge::USAGE.matches(s.usage_page, s.usage)
                        }) {
                            let ts = mach_time_of(&mut svc.input_time_ns, 0);
                            let now = svc.input_time_ns;
                            let speed = previous.map_or(0., |(t, a)| {
                                let dt = now.saturating_sub(t);
                                if (1_000_000..=250_000_000).contains(&dt) && angle > 0. && angle < 180. {
                                    (angle - a) * 1e9 / dt as f64
                                } else { 0. }
                            });
                            previous = Some((now, angle));
                            let pkt = hid::hinge::sample(ts, svc.node_id, angle, speed);
                            if let Some(n) = hid_enqueue_bytes(svc, pkt.as_wire_bytes(), true) {
                                out.push(n);
                            }
                        }
                        if let Some(svc) = hid.services.iter_mut().find(|s| {
                            hid::hinge::AVP_RELAY_USAGE.matches(s.usage_page, s.usage)
                        }) {
                            let ts = mach_time_of(&mut svc.input_time_ns, 0);
                            let pkt = hid::hinge::avp_hinge_sample(ts, svc.node_id, angle);
                            if let Some(n) = hid_enqueue_bytes(svc, &pkt, true) {
                                out.push(n);
                            }
                        }
                        out
                    };
                    for (pid, port, msg) in pending_list {
                        let _ = crate::mach_hub::MachHub::global()
                            .send_kernel_notification(pid, port, msg);
                    }
                }
            }).ok().map(|_| tx)
    });
    if let Some(tx) = tx {
        let _ = tx.try_send(());
    }
}

/// Inject a scroll wheel / Apple Watch Digital Crown event (`kIOHIDEventTypeScroll = 6`).
pub fn inject_hid_scroll(dx: f32, dy: f32, time_ns: u64) {
    if !(dx.is_finite() && dy.is_finite() && dx.abs() < 4096.0 && dy.abs() < 4096.0) {
        return;
    }
    ensure_registry_loaded();
    let pending_notify = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let Some(svc_idx) = hid
            .services
            .iter()
            .position(|s| (s.usage_page, s.usage) == (USAGE_PAGE_CONSUMER, USAGE_CONSUMER_CONTROL))
        else {
            return;
        };
        let node_id = reg
            .nodes
            .get(hid.services[svc_idx].node)
            .map(|n| n.id)
            .unwrap_or(0x1_0000_0109);
        let ts = mach_time_of(&mut hid.services[svc_idx].input_time_ns, time_ns);
        let elem = hid::scroll::build_element(ts, node_id, dx, dy);
        hid_enqueue_bytes(&mut hid.services[svc_idx], elem.as_wire_bytes(), true)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

/// Inject a device orientation event (`1`=portrait, `2`=portrait upside down,
/// `3`=landscape right, `4`=landscape left, `5`=face up, `6`=face down) into
/// the registered `orientation` HID event service (`USAGE_PAGE_SENSOR / 0x8A`).
pub(super) fn panel_orientation(raw: u32, duo_inner: bool, previous: u32) -> u32 {
    let clamped = raw.clamp(1, 6);
    if duo_inner && matches!(clamped, 5 | 6) {
        // A flat host has no in-plane gravity vector; retain the last active
        // orientation (defaulting to Portrait=1, which is upright wide-fold
        // under DisplayExtendedProperties.DisplayRotation=270).
        return if matches!(previous, 1..=4) {
            previous
        } else {
            1
        };
    }
    clamped
}

pub fn inject_hid_orientation(orientation: u32, time_ns: u64) -> (i32, u32, u32, u32) {
    ensure_registry_loaded();
    let orient = panel_orientation(
        orientation,
        crate::darwin::sysctl::is_iphone_duo()
            && PANEL_WIDTH.load(Ordering::Acquire) > PANEL_HEIGHT.load(Ordering::Acquire),
        CURRENT_ORIENTATION.load(Ordering::Acquire),
    );
    CURRENT_ORIENTATION.store(orient, Ordering::Release);
    // Native `locationd` replacement: publish the device orientation to UIKit clients.
    let _ = crate::services::locationd::publish_device_orientation(orient);
    let (pending_notify, q_head, q_tail, q_pid) = {
        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let Some(o_idx) = hid
            .services
            .iter()
            .position(|s| s.usage_page == USAGE_PAGE_SENSOR && s.usage == USAGE_DEVICE_ORIENTATION)
        else {
            return (0, 0, 0, 0);
        };
        let o_node = hid.services[o_idx].node_id;
        let o_ts = mach_time_of(&mut hid.services[o_idx].input_time_ns, time_ns);
        let pkt = hid::orientation::build_host_packet(o_ts, o_node, orient);
        let notify = hid_enqueue_bytes(&mut hid.services[o_idx], pkt.as_wire_bytes(), true);
        let svc = &hid.services[o_idx];
        let (qh, qt) = if !svc.host_queue.is_null() {
            unsafe {
                let h = (&*(svc.host_queue.add(1) as *const AtomicU32)).load(Ordering::Acquire);
                let t = (&*(svc.host_queue.add(2) as *const AtomicU32)).load(Ordering::Acquire);
                (h, t)
            }
        } else {
            (0, 0)
        };
        (notify, qh, qt, svc.owner_pid)
    };
    if let Some((owner_pid, notify_port, msg)) = pending_notify {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
        (2, q_head, q_tail, q_pid)
    } else {
        (1, q_head, q_tail, q_pid)
    }
}

/// Update live accelerometer (g) & gyroscope (rad/s) motion sample from host sensors
/// and enqueue real `IOHIDMotionEventData` packets into `accel` / `gyro` / `devicemotion`
/// HID services (plus the shared latest `DeviceMotion` snapshot for FastPath clients).
pub fn inject_hid_motion(ax: f64, ay: f64, az: f64, gx: f64, gy: f64, gz: f64, time_ns: u64) {
    static MOTION_SEQ: AtomicU32 = AtomicU32::new(0);
    hid::device_motion::record_sample((ax, ay, az, gx, gy, gz, time_ns));
    ensure_registry_loaded();
    let seq = MOTION_SEQ.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let attitude = hid::device_motion::quat_from_gravity(ax, ay, az);
    let sample_ns = if time_ns != 0 {
        time_ns
    } else {
        monotonic_now_ns()
    };
    let mut dm_ev_for_fast_path: Option<HidDeviceMotionEvent> = None;
    let notifications = {
        let mut hid_state = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(3);
        if let Some(a_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::accelerometer::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[a_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let pkt = hid::accelerometer::build_element(ts, svc.node_id, seq, ax, ay, az);
            if let Some(n) = hid_enqueue_bytes(svc, pkt.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        if let Some(g_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::gyroscope::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[g_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let pkt = hid::gyroscope::build_element(ts, svc.node_id, seq, gx, gy, gz);
            if let Some(n) = hid_enqueue_bytes(svc, pkt.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        if let Some(d_idx) = hid_state
            .services
            .iter()
            .position(|s| hid::device_motion::USAGE.matches(s.usage_page, s.usage))
        {
            let svc = &mut hid_state.services[d_idx];
            let ts = mach_time_of(&mut svc.input_time_ns, time_ns);
            let dm = hid::device_motion::build_event(ts, svc.node_id, attitude, gx, gy, gz);
            dm_ev_for_fast_path = Some(dm);
            if let Some(n) = hid_enqueue_bytes(svc, dm.as_wire_bytes(), false) {
                out.push(n);
            }
        }
        out
    };
    if let Some(dm) = dm_ev_for_fast_path {
        hid::device_motion::record_latest_event(sample_ns, dm);
    }
    for (owner_pid, notify_port, msg) in notifications {
        let _ = crate::mach_hub::MachHub::global().send_kernel_notification(
            owner_pid,
            notify_port,
            msg,
        );
    }
}

