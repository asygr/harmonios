//! IOKit MIG routine & user-client external method dispatcher.

use super::*;

pub(super) fn serve_iokit_request(
    process: &Process,
    handle: IoHandle,
    rq: &ParsedMigRequest<'_>,
) -> Option<ReplySpec> {
    ensure_registry_loaded();
    let mut rd = InlineReader::new(rq.data);
    let mut out = ReplySpec::default();
    let node_opt = match handle {
        IoHandle::Object { node } => Some(node),
        IoHandle::IoMain => Some(0),
        _ => None,
    };

    match rq.id {
        2877 => {
            // io_server_version
            out.push_u64(0x0000_0000_1348_0000);
            Some(out)
        }
        2830 => {
            // io_object_get_retain_count
            out.push_u32(1);
            Some(out)
        }
        2800 => {
            // io_object_get_class
            match handle {
                IoHandle::Iterator { .. } => out.push_cstr("IOUserIterator"),
                IoHandle::Connect { .. } => out.push_cstr("IOUserClient"),
                IoHandle::Object { .. } | IoHandle::IoMain if node_opt.is_some() => {
                    let idx = match handle {
                        IoHandle::Object { node } => node,
                        _ => 0,
                    };
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    if let Some(n) = reg.nodes.get(idx) {
                        out.push_cstr(&n.cls);
                    } else {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    }
                }
                _ => out.ret = K_IO_RETURN_BAD_ARGUMENT,
            }
            Some(out)
        }
        2801 => {
            // io_object_conforms_to
            let cls = rd.cstr()?;
            let ok = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes.get(idx).is_some_and(|n| node_conforms(n, &cls))
            } else {
                false
            };
            out.push_u32(u32::from(ok));
            Some(out)
        }
        2860 => {
            // io_object_get_superclass
            let cls = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let mut sup = None;
            for nd in &reg.nodes {
                for w in nd.chain.windows(2) {
                    if w[0] == cls {
                        sup = Some(w[1].clone());
                        break;
                    }
                }
                if sup.is_some() {
                    break;
                }
            }
            if let Some(s) = sup {
                out.push_cstr(&s);
            } else {
                out.ret = K_IO_RETURN_NOT_FOUND;
            }
            Some(out)
        }
        2861 => {
            // io_object_get_bundle_identifier
            let _cls = rd.cstr()?;
            out.push_cstr("com.apple.kernel.iokit");
            Some(out)
        }
        2802 => {
            // io_iterator_next
            let mut next_node = None;
            {
                let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(IoHandle::Iterator { items, pos }) =
                    map.get_mut(&(process.pid, rq.remote))
                {
                    if *pos < items.len() {
                        next_node = Some(items[*pos]);
                        *pos += 1;
                    }
                }
            }
            #[cfg(target_os = "linux")]
            {
                let exe = crate::darwin::vpm_proc::executable_of(process.pid);
                if exe.ends_with("/wifid") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_ITER] pid={} next={next_node:?}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.ports.push(alloc_object_port(process, next_node));
            Some(out)
        }
        2803 => {
            // io_iterator_reset
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Iterator { pos, .. }) = map.get_mut(&(process.pid, rq.remote)) {
                *pos = 0;
            }
            Some(out)
        }
        2834 => {
            // io_iterator_is_valid
            out.push_u32(1);
            Some(out)
        }
        2844 | 2882 | 2858 => {
            // io_service_match_property_table(_bin, _ool)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let raw_match = if rq.id == 2844 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2882 {
                rd.inband()?
            } else {
                if !rq.has_ool || rq.ool_addr == 0 || rq.ool_size > 1_048_576 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let read_cb = process.copy_in?;
                let mut b = vec![0u8; rq.ool_size as usize];
                if unsafe {
                    read_cb(
                        process.host_context,
                        rq.ool_addr,
                        b.as_mut_ptr(),
                        b.len(),
                    )
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                b
            };
            let Ok(m) = parse_os_prop(&raw_match) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let matched = reg.nodes.get(idx).is_some() && entry_matches(&reg, idx, &m);
            if rq.id == 2858 {
                out.push_u32(0); // result = KERN_SUCCESS
            }
            out.push_u32(u32::from(matched));
            Some(out)
        }
        2873 | 2804 | 2880 | 2881 | 2874 | 2857 => {
            // io_service_get_matching_service(s)(_bin, _ool)
            let raw_match = if rq.id == 2873 || rq.id == 2804 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2880 || rq.id == 2881 {
                rd.inband()?
            } else {
                if !rq.has_ool || rq.ool_addr == 0 || rq.ool_size > 1_048_576 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let read_cb = process.copy_in?;
                let mut b = vec![0u8; rq.ool_size as usize];
                if unsafe {
                    read_cb(
                        process.host_context,
                        rq.ool_addr,
                        b.as_mut_ptr(),
                        b.len(),
                    )
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                b
            };
            let Ok(m) = parse_os_prop(&raw_match) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let found = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let mut found = match_all(&reg, &m);
                // backboardd treats the first framebuffer returned as the main
                // LCD, so always list the outer panel (DisplayID 1) first.
                if crate::darwin::sysctl::is_iphone_duo()
                    && found.len() >= 2
                    && found.iter().all(|&i| reg.nodes[i].cls == "IOMobileFramebufferShim")
                {
                    found.sort_by_key(|&i| dt_u32(&reg.nodes[i], "DisplayID").unwrap_or(u32::MAX));
                }
                found
            };
            if m.get("IOProviderClass").and_then(|v| v.as_str()).is_some_and(|s| s.contains("Framebuffer")) {
                crate::darwin::xpc::console_line(process, format_args!("SimFB match pid={} id={} {m:?} {found:?}", process.pid, rq.id));
            }
            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!(
                    "[iokit_sim] matching pid={} id={} query={m:?} -> count={}",
                    process.pid,
                    rq.id,
                    found.len()
                );
            }
            const IO_SERVICE_GET_MATCHING_SERVICE: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingService.raw();
            const IO_SERVICE_GET_MATCHING_SERVICE_BIN: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServiceBin.raw();
            const IO_SERVICE_GET_MATCHING_SERVICE_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServiceOol.raw();
            const IO_SERVICE_GET_MATCHING_SERVICES_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceGetMatchingServicesOol.raw();
            if matches!(
                rq.id,
                IO_SERVICE_GET_MATCHING_SERVICE
                    | IO_SERVICE_GET_MATCHING_SERVICE_BIN
                    | IO_SERVICE_GET_MATCHING_SERVICE_OOL
            ) {
                out.ports
                    .push(alloc_object_port(process, found.first().copied()));
                if rq.id == IO_SERVICE_GET_MATCHING_SERVICE_OOL {
                    out.push_u32(0); // result
                }
            } else {
                out.ports.push(alloc_iterator_port(process, found));
                if rq.id == IO_SERVICE_GET_MATCHING_SERVICES_OOL {
                    out.push_u32(0); // result
                }
            }
            Some(out)
        }
        2883 | 2884 | 2849 | 2868 | 2859 | 2870 => {
            // io_service_add_notification(_bin, _64, _ool)
            let notif_type = rd.cstr()?;
            let raw_match = if rq.id == 2849 || rq.id == 2868 {
                rd.cstr()?.into_bytes()
            } else if rq.id == 2883 || rq.id == 2884 {
                rd.inband()?
            } else {
                if rq.has_ool && rq.ool_addr != 0 && rq.ool_size <= 1_048_576 {
                    let read_cb = process.copy_in?;
                    let mut b = vec![0u8; rq.ool_size as usize];
                    if unsafe {
                        read_cb(
                            process.host_context,
                            rq.ool_addr,
                            b.as_mut_ptr(),
                            b.len(),
                        )
                    } == 0
                    {
                        b
                    } else {
                        Vec::new()
                    }
                } else {
                    Vec::new()
                }
            };
            let found = if matches!(
                notif_type.as_str(),
                "IOServiceFirstPublish"
                    | "IOServicePublish"
                    | "IOServiceFirstMatch"
                    | "IOServiceMatched"
            ) {
                if let Ok(m) = parse_os_prop(&raw_match) {
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    let matches = match_all(&reg, &m);
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[iokit_sim] notif pid={} id={} type={notif_type} query={m:?} -> count={}",
                            process.pid,
                            rq.id,
                            matches.len()
                        );
                    }
                    let hid_count = matches
                        .iter()
                        .filter(|&&idx| {
                            reg.nodes
                                .get(idx)
                                .is_some_and(|n| node_conforms(n, "IOHIDEventService"))
                        })
                        .count();
                    if hid_count > 0 {
                        crate::darwin::xpc::console_line(
                            process,
                            format_args!(
                                "SimHidMatchNotif: pid={} type={} total={} hid={}",
                                process.pid,
                                notif_type,
                                matches.len(),
                                hid_count
                            ),
                        );
                    }
                    #[cfg(target_os = "linux")]
                    {
                        let m_xml = serialize_os_xml(&m);
                        let low = m_xml.to_ascii_lowercase();
                        if low.contains("blue") || low.contains("oly") || low.contains("wifi") || low.contains("80211") || low.contains("wlan") || low.contains("marconi") || low.contains("centauri") || low.contains("bt") || process.pid == 61 || process.pid == 62 {
                            extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                            let short = if m_xml.len() > 220 { &m_xml[..220] } else { &m_xml };
                            let clean: String = short.chars().map(|c| if c == '\n' || c == '\r' { ' ' } else { c }).collect();
                            if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_NOTIF] pid={} type={notif_type} found={} match={clean}", process.pid, matches.len())) {
                                unsafe { hm_hw_log_str(cs.as_ptr()); }
                            }
                        }
                    }
                    matches
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            out.ports.push(alloc_iterator_port(process, found));
            const IO_SERVICE_ADD_NOTIFICATION_OOL_LEGACY: u32 = 2859;
            const IO_SERVICE_ADD_NOTIFICATION_OOL: u32 =
                crate::mig::ids::IOKitRoutine::ServiceAddNotificationOol.raw();
            if matches!(
                rq.id,
                IO_SERVICE_ADD_NOTIFICATION_OOL_LEGACY | IO_SERVICE_ADD_NOTIFICATION_OOL
            ) {
                out.push_u32(0);
            }
            Some(out)
        }
        2850 | 2869 => {
            // io_service_add_interest_notification(_64)
            if rq.nports != 1 || rd.interest(rq.id == 2869).is_none() {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            }
            out.ports.push(alloc_iterator_port(process, Vec::new()));
            Some(out)
        }
        2809 | 2886 => {
            // io_registry_entry_from_path(_ool)
            let path = if rq.id == 2809 {
                rd.cstr()?
            } else {
                let inline = rd.cstr().unwrap_or_default();
                if !inline.is_empty() {
                    inline
                } else if rq.has_ool && rq.ool_addr != 0 && rq.ool_size <= 65536 {
                    let read_cb = process.copy_in?;
                    let mut b = vec![0u8; rq.ool_size as usize];
                    if unsafe {
                        read_cb(
                            process.host_context,
                            rq.ool_addr,
                            b.as_mut_ptr(),
                            b.len(),
                        )
                    } != 0
                    {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                    String::from_utf8_lossy(&b[..end]).into_owned()
                } else {
                    String::new()
                }
            };
            let found = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                entry_from_path(&reg, &path)
            };
            #[cfg(target_os = "linux")]
            {
                let low = path.to_ascii_lowercase();
                if low.contains("wlan") || low.contains("wifi") || low.contains("blue") || low.contains("bt") || low.contains("chosen") || low.contains("oly") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PATH] pid={} path={path} found={found:?}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.ports.push(alloc_object_port(process, found));
            if rq.id == 2886 {
                out.push_u32(0);
            }
            Some(out)
        }
        2827 => {
            // io_registry_get_root_entry
            out.ports.push(alloc_object_port(process, Some(0)));
            Some(out)
        }
        2887 => {
            // io_device_tree_entry_exists_with_name
            let nm = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let exists = reg
                .nodes
                .iter()
                .any(|n| (n.planes & PLANE_IO_DEVICE_TREE) != 0 && n.name == nm);
            #[cfg(target_os = "linux")]
            {
                let low = nm.to_ascii_lowercase();
                if low.contains("wlan") || low.contains("wifi") || low.contains("blue") || low.contains("bt") || low.contains("oly") || low.contains("centauri") || low.contains("marconi") {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_DT_EXISTS] pid={} name={nm} exists={exists}", process.pid)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            out.push_u32(u32::from(exists));
            Some(out)
        }
        2810 | 2843 => {
            // io_registry_entry_get_name(_in_plane)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            if let Some(n) = reg.nodes.get(idx) {
                out.push_cstr(&n.name);
            } else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
            }
            Some(out)
        }
        2854 => {
            // io_registry_entry_get_location_in_plane
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let plane = rd.cstr()?;
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let Some(parent) = reg.nodes.get(idx).and_then(|n| n.parent) else {
                out.ret = K_IO_RETURN_NOT_FOUND;
                return Some(out);
            };
            let sibs = children_in(&reg, parent, plane_bit(&plane));
            let pos = sibs.iter().position(|&s| s == idx).unwrap_or(0);
            out.push_cstr(&format!("{}", pos + 1));
            Some(out)
        }
        2826 | 2885 => {
            // io_registry_entry_get_path(_ool)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let plane = rd.cstr()?;
            let p = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                path_of_entry(&reg, idx, &plane)
            };
            if rq.id == 2885 {
                let mut bytes = p.into_bytes();
                bytes.push(0);
                out.push_cstr("");
                out.set_ool(bytes);
            } else {
                out.push_cstr(&p);
            }
            Some(out)
        }
        2829 => {
            // io_registry_entry_in_plane
            let plane = rd.cstr()?;
            let in_p = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes
                    .get(idx)
                    .is_some_and(|n| (n.planes & plane_bit(&plane)) != 0)
            } else {
                false
            };
            out.push_u32(u32::from(in_p));
            Some(out)
        }
        2871 => {
            // io_registry_entry_get_registry_entry_id
            let entry_id = if let Some(idx) = node_opt {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                reg.nodes.get(idx).map(|n| n.id).unwrap_or(0)
            } else {
                0
            };
            out.push_u64(entry_id);
            Some(out)
        }
        2813 | 2814 | 2833 | 2806 => {
            // child/parent/entry/registry create_iterator
            let plane = rd.cstr()?;
            let bit = plane_bit(&plane);
            let items = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let mut res = Vec::new();
                if rq.id == 2813 {
                    if let Some(idx) = node_opt {
                        if idx < reg.nodes.len() {
                            res = children_in(&reg, idx, bit);
                        }
                    }
                } else if rq.id == 2814 {
                    if let Some(idx) = node_opt {
                        if let Some(p) = reg.nodes.get(idx).and_then(|n| n.parent) {
                            res.push(p);
                        }
                    }
                } else {
                    let options = rd.u32().unwrap_or(0);
                    let start_opt = if rq.id == 2806 {
                        if bit == PLANE_IO_DEVICE_TREE {
                            reg.dt_root
                        } else {
                            Some(0)
                        }
                    } else {
                        node_opt
                    };
                    if let Some(start) = start_opt {
                        if start < reg.nodes.len() {
                            let mut queue = std::collections::VecDeque::from(children_in(
                                &reg, start, bit,
                            ));
                            while let Some(c) = queue.pop_front() {
                                res.push(c);
                                if (options & 1) != 0 {
                                    for k in children_in(&reg, c, bit) {
                                        queue.push_back(k);
                                    }
                                }
                            }
                        }
                    }
                }
                res
            };
            out.ports.push(alloc_iterator_port(process, items));
            Some(out)
        }
        2812 => {
            // io_registry_entry_get_property_bytes
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let nm = rd.cstr()?;
            let cap = rd.u32()? as usize;
            let prop_opt = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let snap = node_props_snapshot(&reg, idx);
                snap.get(&nm).cloned()
            };
            let mut bytes_val = None;
            if let Some(val) = prop_opt {
                bytes_val = Some(val);
            }
            #[cfg(target_os = "linux")]
            {
                if process.pid >= 60 {
                    static B_CNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if B_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 80 {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_BYTES] pid={} idx={idx} key={nm} hit={}", process.pid, bytes_val.is_some())) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
            }
            let Some(val) = bytes_val else {
                #[cfg(target_os = "linux")]
                {
                    let low = nm.to_ascii_lowercase();
                    if low.contains("mac") || low.contains("bluetooth") || low.contains("bt") || low.contains("wifi") || low.contains("80211") || low.contains("oly") {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_MISS] bytes idx={idx} key={nm}")) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
                out.ret = K_IO_RETURN_NO_RESOURCES;
                return Some(out);
            };
            let Some(bytes) = prop_raw_bytes(&val) else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            if bytes.len() > cap {
                out.ret = K_IO_RETURN_IPC_ERROR;
                return Some(out);
            }
            out.push_inband(&bytes);
            Some(out)
        }
        2805 | 2879 | 2889 | 2855 => {
            // get_property (XML/bin/bin_buf/recursively)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let (_plane, nm, options) = if rq.id == 2805 {
                (String::new(), rd.cstr()?, 0u32)
            } else {
                (rd.cstr()?, rd.cstr()?, rd.u32()?)
            };
            let found_val = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let mut cur = Some(idx);
                let mut got = None;
                while let Some(c) = cur {
                    let snap = node_props_snapshot(&reg, c);
                    if let Some(v) = snap.get(&nm) {
                        got = Some(v.clone());
                        break;
                    }
                    cur = if (options & 2) != 0 {
                        reg.nodes[c].parent
                    } else {
                        None
                    };
                }
                got
            };
            #[cfg(target_os = "linux")]
            {
                let low = nm.to_ascii_lowercase();
                if process.pid >= 60 || low.contains("mac") || low.contains("bluetooth") || low.contains("bt-") || low.contains("wifi") || low.contains("80211") || low.contains("hwident") {
                    static P_CNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if P_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 120 {
                        extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                        if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PROP] pid={} id={} idx={idx} key={nm} found={}", process.pid, rq.id, found_val.is_some())) {
                            unsafe { hm_hw_log_str(cs.as_ptr()); }
                        }
                    }
                }
            }
            if nm.starts_with("IOMFBDisplay") || nm == "primary" || nm == "DisplayID" {
                static QUERIES: AtomicU32 = AtomicU32::new(0);
                if QUERIES.fetch_add(1, Ordering::Relaxed) < 70 {
                    crate::darwin::xpc::console_line(process, format_args!(
                        "SimFB property pid={} node={idx} key={nm} found={}",
                        process.pid, found_val.is_some()));
                }
            }
            let Some(val) = found_val else {
                out.ret = K_IO_RETURN_NOT_FOUND;
                return Some(out);
            };
            let bytes = if rq.id == 2805 || rq.id == 2855 {
                let mut x = serialize_os_xml(&val).into_bytes();
                x.push(0);
                x
            } else {
                serialize_os_binary(&val)
            };
            if rq.id == 2889 {
                let buf = rd.u64()?;
                let bufsize = rd.u64()? as usize;
                if buf != 0 && bufsize >= bytes.len() {
                    let write_cb = process.copy_out?;
                    if unsafe {
                        write_cb(process.host_context, buf, bytes.as_ptr(), bytes.len())
                    } != 0
                    {
                        out.ret = K_IO_RETURN_IPC_ERROR;
                        return Some(out);
                    }
                    out.set_ool(Vec::new());
                    out.push_u64(bytes.len() as u64);
                    out.push_u32(0);
                    return Some(out);
                }
                let len = bytes.len() as u32;
                out.set_ool(bytes);
                out.push_u64(0);
                out.push_u32(len);
                return Some(out);
            }
            let len = bytes.len() as u32;
            out.set_ool(bytes);
            out.push_u32(len);
            Some(out)
        }
        2811 | 2878 | 2888 => {
            // get_properties (XML / _bin / _bin_buf)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let all = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if idx >= reg.nodes.len() {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let snap = node_props_snapshot(&reg, idx);
                if snap.as_dict().is_some() {
                    snap
                } else {
                    OsValue::Dict(Vec::new())
                }
            };
            #[cfg(target_os = "linux")]
            {
                if process.pid >= 60 {
                    extern "C" { fn hm_hw_log_str(msg: *const std::ffi::c_char); }
                    if let Ok(cs) = std::ffi::CString::new(format!("[IOKIT_PROPS] pid={} id={} idx={idx}", process.pid, rq.id)) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            let bytes = if rq.id == 2811 {
                let mut x = serialize_os_xml(&all).into_bytes();
                x.push(0);
                x
            } else {
                serialize_os_binary(&all)
            };
            if rq.id == 2888 {
                let buf = rd.u64()?;
                let bufsize = rd.u64()? as usize;
                if buf != 0 && bufsize >= bytes.len() {
                    let write_cb = process.copy_out?;
                    if unsafe {
                        write_cb(process.host_context, buf, bytes.as_ptr(), bytes.len())
                    } != 0
                    {
                        out.ret = K_IO_RETURN_IPC_ERROR;
                        return Some(out);
                    }
                    out.set_ool(Vec::new());
                    out.push_u64(bytes.len() as u64);
                    out.push_u32(0);
                    return Some(out);
                }
                let len = bytes.len() as u32;
                out.set_ool(bytes);
                out.push_u64(0);
                out.push_u32(len);
                return Some(out);
            }
            let len = bytes.len() as u32;
            out.set_ool(bytes);
            out.push_u32(len);
            Some(out)
        }
        2862 => {
            // io_service_open_extended(owningTask, connect_type, ndr, properties)
            let Some(idx) = node_opt else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            };
            let connect_type = rd.u32()?;
            let (is_hid_event, is_motion) = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let Some(n) = reg.nodes.get(idx) else {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                };
                let is_ev = node_conforms(n, "IOHIDEventService");
                let page = n
                    .props
                    .get("PrimaryUsagePage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                let usage = n
                    .props
                    .get("PrimaryUsage")
                    .and_then(|v| v.integer())
                    .unwrap_or(0) as u32;
                (
                    is_ev,
                    page == USAGE_PAGE_APPLE_VENDOR_MOTION && usage == USAGE_DEVICE_MOTION,
                )
            };
            {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if reg.nodes.get(idx).is_some_and(|n| {
                    node_conforms(n, "IO80211Controller") || node_conforms(n, "IO80211Interface")
                }) {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
            }
            if is_hid_event {
                if connect_type == HID_FAST_PATH_CLIENT_TYPE {
                    if !is_motion {
                        out.ret = K_IO_RETURN_UNSUPPORTED;
                        return Some(out);
                    }
                } else if connect_type != HID_EVENT_SERVICE_CLIENT_TYPE {
                    {
                        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                        if let Some(n) = reg.nodes.get(idx) {
                            crate::darwin::xpc::console_line(
                                process,
                                format_args!(
                                    "SimIOServiceOpenErr: pid={} cls={} name={} type=0x{connect_type:x} -> UNSUPPORTED",
                                    process.pid, n.cls, n.name
                                ),
                            );
                        }
                    }
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                } else {
                    let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                    let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                    let _ = ensure_hid_service_locked(&mut hid, &reg, idx);
                }
            }
            let conn_port = alloc_handle_port(
                process,
                IoHandle::Connect {
                    node: idx,
                    connect_type,
                    home_button: false,
                    report_queue_addr: 0,
                    fast_path_addr: 0,
                },
            );
            {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if let Some(n) = reg.nodes.get(idx) {
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "SimIOServiceOpen: pid={} cls={} name={} type=0x{connect_type:x} -> port=0x{conn_port:x}",
                            process.pid, n.cls, n.name
                        ),
                    );
                }
            }
            out.ports.push(conn_port);
            out.push_u32(0); // result = KERN_SUCCESS
            Some(out)
        }
        2863 => {
            // io_connect_map_memory_into_task(memory_type, task, address, size, flags)
            let IoHandle::Connect {
                node,
                connect_type,
                home_button,
                mut report_queue_addr,
                mut fast_path_addr,
            } = handle
            else {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            };
            let mtype = rd.u32()?;
            let (conforms_hid_sys, conforms_hid_ev) = {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                let Some(n) = reg.nodes.get(node) else {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                };
                (
                    node_conforms(n, "IOHIDSystem"),
                    node_conforms(n, "IOHIDEventService"),
                )
            };

            if connect_type == HID_FAST_PATH_CLIENT_TYPE {
                if mtype != 0 {
                    out.ret = K_IO_RETURN_UNSUPPORTED;
                    return Some(out);
                }
                if fast_path_addr == 0 {
                    let Some(vm_map) = process.vm_map else {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    };
                    let mut addr = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut addr,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr != 0 || addr == 0 {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    }
                    fast_path_addr = addr;
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        fast_path_addr: fp,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        *fp = addr;
                    }
                }
                out.push_u64(fast_path_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if conforms_hid_sys {
                // Shared `EvGlobals` 64 KiB page for WindowServer `IOHIDCreateSharedMemory`.
                let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(&existing) = hid.hid_sys_mappings.get(&process.pid) {
                    out.push_u64(existing);
                    out.push_u64(HID_QUEUE_BYTES);
                    return Some(out);
                }
                if hid.hid_sys_fd < 0 {
                    if let Some(fd) = create_shared_fd(HID_QUEUE_BYTES) {
                        hid.hid_sys_fd = fd;
                    }
                }
                let addr = if hid.hid_sys_fd >= 0 {
                    if let Some(map_file) = process.map_file {
                        let mut a = 0u64;
                        let kr = unsafe {
                            map_file(
                                process.host_context,
                                &mut a,
                                HID_QUEUE_BYTES,
                                3, // PROT_READ | PROT_WRITE
                                1, // MAP_SHARED
                                hid.hid_sys_fd,
                                0,
                            )
                        };
                        if kr == 0 {
                            a
                        } else {
                            0
                        }
                    } else {
                        0
                    }
                } else {
                    0
                };
                let final_addr = if addr != 0 {
                    addr
                } else if let Some(vm_map) = process.vm_map {
                    let mut a = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut a,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr == 0 {
                        a
                    } else {
                        0
                    }
                } else {
                    0
                };
                if final_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
                hid.hid_sys_mappings.insert(process.pid, final_addr);
                out.push_u64(final_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if mtype != 0 {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }

            if home_button {
                if report_queue_addr == 0 {
                    let Some(vm_map) = process.vm_map else {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    };
                    let mut addr = 0u64;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut addr,
                            HID_QUEUE_BYTES,
                            ARM64_PAGE_MASK,
                            1,
                            3,
                        )
                    };
                    if kr != 0 || addr == 0 {
                        out.ret = K_IO_RETURN_NO_MEMORY;
                        return Some(out);
                    }
                    if let Some(write_cb) = process.copy_out {
                        unsafe {
                            let _ = write_cb(
                                process.host_context,
                                addr,
                                HID_QUEUE_SIZE.to_le_bytes().as_ptr(),
                                4,
                            );
                        }
                    }
                    report_queue_addr = addr;
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        report_queue_addr: rq_a,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        *rq_a = addr;
                    }
                }
                out.push_u64(report_queue_addr);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }

            if !conforms_hid_ev {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }

            // Map `IOSharedDataQueue` (`MAP_SHARED`) into both host and `backboardd`!
            let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
            let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
            let svc = ensure_hid_service_locked(&mut hid, &reg, node);
            if let Some(&existing) = svc.guest_mappings.get(&process.pid) {
                out.push_u64(existing);
                out.push_u64(HID_QUEUE_BYTES);
                return Some(out);
            }
            if svc.shared_fd < 0 {
                let Some(fd) = create_shared_fd(HID_QUEUE_BYTES) else {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                };
                let Some(host_ptr) = (unsafe { host_mmap_shared_rw(fd, HID_QUEUE_BYTES as usize) })
                else {
                    #[cfg(unix)]
                    unsafe {
                        extern "C" {
                            fn close(fd: i32) -> i32;
                        }
                        let _ = close(fd);
                    }
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                };
                let q_ptr = host_ptr.cast::<u32>();
                unsafe {
                    *q_ptr = HID_QUEUE_SIZE;
                }
                svc.shared_fd = fd;
                svc.host_queue = q_ptr;
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "SimHidQueueMap: pid={} node={} usage={:#x}/{:#x} fd={} notify={:#x} owner={}",
                        process.pid,
                        node,
                        svc.usage_page,
                        svc.usage,
                        fd,
                        svc.notify_port,
                        svc.owner_pid
                    ),
                );
            }
            let mut guest_addr = 0u64;
            if let Some(map_file) = process.map_file {
                let kr = unsafe {
                    map_file(
                        process.host_context,
                        &mut guest_addr,
                        HID_QUEUE_BYTES,
                        3, // PROT_READ | PROT_WRITE
                        1, // MAP_SHARED
                        svc.shared_fd,
                        0,
                    )
                };
                if kr != 0 || guest_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
            } else if let Some(vm_map) = process.vm_map {
                // Unit-test fallback when `map_file` callback isn't wired.
                let kr = unsafe {
                    vm_map(
                        process.host_context,
                        &mut guest_addr,
                        HID_QUEUE_BYTES,
                        ARM64_PAGE_MASK,
                        1,
                        3,
                    )
                };
                if kr != 0 || guest_addr == 0 {
                    out.ret = K_IO_RETURN_NO_MEMORY;
                    return Some(out);
                }
                if let Some(write_cb) = process.copy_out {
                    unsafe {
                        let _ = write_cb(
                            process.host_context,
                            guest_addr,
                            HID_QUEUE_SIZE.to_le_bytes().as_ptr(),
                            4,
                        );
                    }
                }
            } else {
                out.ret = K_IO_RETURN_NO_MEMORY;
                return Some(out);
            }
            svc.guest_mappings.insert(process.pid, guest_addr);
            if hid::hinge::USAGE.matches(svc.usage_page, svc.usage) && svc.notify_port != 0 {
                schedule_hinge_sample();
            }
            out.push_u64(guest_addr);
            out.push_u64(HID_QUEUE_BYTES);
            Some(out)
        }
        2864 => {
            // io_connect_unmap_memory_from_task
            let mut fp_to_free = 0u64;
            {
                let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(IoHandle::Connect { fast_path_addr, .. }) =
                    map.get_mut(&(process.pid, rq.remote))
                {
                    fp_to_free = *fast_path_addr;
                    *fast_path_addr = 0;
                }
            }
            if fp_to_free != 0 {
                if let Some(dealloc) = process.vm_deallocate {
                    unsafe {
                        let _ = dealloc(process.host_context, fp_to_free, HID_QUEUE_BYTES);
                    }
                }
            }
            Some(out)
        }
        2818 | 2867 => {
            // io_connect_set_notification_port(_64)
            if let IoHandle::Connect { node, .. } = handle {
                let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
                if let Some(n) = reg
                    .nodes
                    .get(node)
                    .filter(|n| node_conforms(n, "IOHIDEventService"))
                {
                    let port = if rq.nports > 0 { rq.ports[0] } else { 0 };
                    {
                        let mut hid = hid_lock().lock().unwrap_or_else(|e| e.into_inner());
                        let svc = ensure_hid_service_locked(&mut hid, &reg, node);
                        svc.owner_pid = process.pid;
                        svc.notify_port = port;
                        if hid::hinge::USAGE.matches(svc.usage_page, svc.usage) && port != 0
                            && !svc.host_queue.is_null()
                        {
                            schedule_hinge_sample();
                        }
                    }
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "SimHidNotifyPort: pid={} cls={} name={} port=0x{:x}",
                            process.pid, n.cls, n.name, port
                        ),
                    );
                }
            }
            Some(out)
        }
        2828 | 2821 | 2816 | 2832 | 2890 | 2851 => {
            // set_properties, connect_set_properties, service_close, wait_quiet, acknowledge_notification
            if rq.id == 2816 {
                let mut rq_to_free = 0u64;
                let mut fp_to_free = 0u64;
                {
                    let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(IoHandle::Connect {
                        home_button,
                        report_queue_addr,
                        fast_path_addr,
                        ..
                    }) = map.get_mut(&(process.pid, rq.remote))
                    {
                        rq_to_free = *report_queue_addr;
                        fp_to_free = *fast_path_addr;
                        *report_queue_addr = 0;
                        *fast_path_addr = 0;
                        *home_button = false;
                    }
                }
                if let Some(dealloc) = process.vm_deallocate {
                    if rq_to_free != 0 {
                        unsafe {
                            let _ = dealloc(process.host_context, rq_to_free, HID_QUEUE_BYTES);
                        }
                    }
                    if fp_to_free != 0 {
                        unsafe {
                            let _ = dealloc(process.host_context, fp_to_free, HID_QUEUE_BYTES);
                        }
                    }
                }
            }
            if rq.id == 2828 || rq.id == 2821 {
                let target_node = match handle {
                    IoHandle::Object { node } => Some(node),
                    IoHandle::Connect { node, .. } => Some(node),
                    _ => None,
                };
                if let Some(node_idx) = target_node {
                    if rq.has_ool && rq.ool_addr != 0 && rq.ool_size > 0 && rq.ool_size <= 65536 {
                        if let Some(read_cb) = process.copy_in {
                            let mut prop_bytes = vec![0u8; rq.ool_size as usize];
                            if unsafe {
                                read_cb(
                                    process.host_context,
                                    rq.ool_addr,
                                    prop_bytes.as_mut_ptr(),
                                    prop_bytes.len(),
                                )
                            } == 0
                            {
                                if let Ok(props) = parse_os_prop(&prop_bytes) {
                                    let node_cls = {
                                        let reg = registry_lock()
                                            .read()
                                            .unwrap_or_else(|e| e.into_inner());
                                        reg.nodes.get(node_idx).map(|n| n.cls.clone())
                                    };
                                    match node_cls.as_deref() {
                                        Some("AppleARMBacklight" | "IOMobileFramebufferShim") => {
                                            if let Some(norm) =
                                                extract_brightness_from_os_value(&props)
                                            {
                                                set_display_brightness(norm, true);
                                            }
                                        }
                                        Some("IOBluetoothHCIController" | "AppleBluetoothModule") => {
                                            for key in [
                                                "BluetoothPowerState",
                                                "HCIControllerPowerState",
                                            ] {
                                                if let Some(OsValue::Number { raw, .. }) =
                                                    props.get(key)
                                                {
                                                    let on = *raw != 0;
                                                    let cb_st = if on {
                                                        CB_MANAGER_STATE_POWERED_ON
                                                    } else {
                                                        CB_MANAGER_STATE_POWERED_OFF
                                                    };
                                                    set_bluetooth_state(cb_st, on);
                                                    break;
                                                }
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                }
                out.push_u32(0); // result
            }
            Some(out)
        }
        2831 => {
            // io_service_get_busy_state
            out.push_u32(0);
            Some(out)
        }
        2856 => {
            // io_service_get_state
            out.push_u64(0x3); // kIOServiceRegisteredState | kIOServiceMatchedState
            out.push_u32(0);
            out.push_u64(0);
            Some(out)
        }
        2820 => {
            // io_connect_add_client
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            Some(out)
        }
        2817 => {
            // io_connect_get_service
            if let IoHandle::Connect { node, .. } = handle {
                out.ports.push(alloc_object_port(process, Some(node)));
            } else {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
            }
            Some(out)
        }
        2865 | 2866 | 2872 => {
            serve_connect_method(process, handle, rq, rd, out)
        }
        2836..=2842
        | 2815
        | 2819
        | 2822..=2825
        | 2845..=2848
        | 2852
        | 2853
        | 2875
        | 2876
        | 2891 => {
            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!("[iokit_sim] unsupported pid={} id={}", process.pid, rq.id);
            }
            out.ret = IOReturn::Unsupported.code() as i32;
            Some(out)
        }
        _ => None,
    }
}

