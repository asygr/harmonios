//! Diagnostic text reports for services, ports, and absent-service lookup storms.

use super::MachHub;
use std::collections::HashSet;

/// Format standard Darwin `launchctl list` output: `PID\tStatus\tLabel`.
pub(crate) fn format_launchctl_list(filter: Option<&str>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(String, u32)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (gid, name) in &state.port_lookup_names {
        let label = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if let Some(f) = filter {
            if !label.contains(f) {
                continue;
            }
        }
        if !seen.insert(label.to_string()) {
            continue;
        }
        let owner_pid = state.ports.get(gid).map(|p| p.owner_pid).unwrap_or(0);
        rows.push((label.to_string(), owner_pid));
    }
    for name in state.parked_services.keys() {
        let label = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if let Some(f) = filter {
            if !label.contains(f) {
                continue;
            }
        }
        if !seen.insert(label.to_string()) {
            continue;
        }
        rows.push((label.to_string(), 0));
    }
    drop(state);
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from("PID\tStatus\tLabel\n");
    for (label, pid) in rows {
        if pid > 0 {
            out.push_str(&format!("{pid}\t0\t{label}\n"));
        } else {
            out.push_str(&format!("-\t0\t{label}\n"));
        }
    }
    out
}

pub(crate) fn format_services_report(filter: Option<&str>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(String, u32, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (gid, name) in &state.port_lookup_names {
        if let Some(f) = filter {
            if !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let owner_pid = state.ports.get(gid).map(|p| p.owner_pid).unwrap_or(0);
        let kind = if let Some(nk) = state.native_port_kinds.get(gid) {
            format!("native:{nk:?}")
        } else if state.parked_ports.contains(gid) {
            "parked".to_string()
        } else {
            "live".to_string()
        };
        rows.push((name.clone(), owner_pid, kind));
    }
    for (name, gid) in &state.parked_services {
        if let Some(f) = filter {
            if !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let kind = state
            .native_port_kinds
            .get(gid)
            .map(|nk| format!("native:{nk:?}"))
            .unwrap_or_else(|| "parked".to_string());
        rows.push((name.clone(), 0, kind));
    }
    drop(state);
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = format!("{:<6} {:<16} {}\n", "PID", "KIND", "SERVICE");
    for (name, pid, kind) in &rows {
        let exe = if *pid > 0 {
            let e = crate::darwin::vpm_proc::executable_of(*pid);
            let leaf = e.rsplit('/').next().unwrap_or(&e);
            format!("{kind}({leaf})")
        } else {
            kind.clone()
        };
        out.push_str(&format!("{:<6} {:<24} {}\n", pid, exe, name));
    }
    out.push_str(&format!("Total: {} services\n", rows.len()));
    out
}

pub(crate) fn format_ports_report(pid_filter: Option<u32>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut by_pid: std::collections::BTreeMap<u32, (usize, usize)> =
        std::collections::BTreeMap::new();
    for port in state.ports.values() {
        by_pid.entry(port.owner_pid).or_default().0 += 1;
        for &(holder_pid, _) in &port.send_holders {
            by_pid.entry(holder_pid).or_default().1 += 1;
        }
    }
    let pending: Vec<(u64, String)> = state
        .pending_lookups
        .iter()
        .map(|(&gid, name)| (gid.0, name.clone()))
        .collect();
    let mut detail_ports: Vec<(u64, u32, usize, String)> = Vec::new();
    if let Some(pid) = pid_filter {
        for (&gid, port) in &state.ports {
            if port.owner_pid == pid {
                let svc = state
                    .port_lookup_names
                    .get(&gid)
                    .cloned()
                    .unwrap_or_default();
                detail_ports.push((gid.0, port.owner_port, port.send_holders.len(), svc));
            }
        }
        detail_ports.sort_by_key(|x| x.1);
    }
    let total_ports = state.ports.len();
    let total_bindings = state.bindings.len();
    drop(state);

    let mut out = String::new();
    if let Some(pid) = pid_filter {
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        out.push_str(&format!(
            "PID {pid} ({exe}): {} owned receive ports\n",
            detail_ports.len()
        ));
        out.push_str(&format!(
            "{:<10} {:<10} {:<8} {}\n",
            "LOCAL", "GLOBAL", "SENDERS", "SERVICE"
        ));
        for (gid, local, senders, svc) in detail_ports.iter().take(64) {
            out.push_str(&format!(
                "0x{:<8x} 0x{:<8x} {:<8} {}\n",
                local, gid, senders, svc
            ));
        }
        if detail_ports.len() > 64 {
            out.push_str(&format!("... ({} more)\n", detail_ports.len() - 64));
        }
    } else {
        out.push_str(&format!(
            "MachHub: {} global ports, {} bindings, {} pending lookups\n",
            total_ports,
            total_bindings,
            pending.len()
        ));
        out.push_str(&format!("{:<6} {:<8} {:<8} {}\n", "PID", "RX", "TX", "EXE"));
        for (pid, (rx, tx)) in &by_pid {
            let exe = if *pid == 0 {
                "<kernel>".to_string()
            } else {
                let e = crate::darwin::vpm_proc::executable_of(*pid);
                e.rsplit('/').next().unwrap_or(&e).to_string()
            };
            out.push_str(&format!("{:<6} {:<8} {:<8} {}\n", pid, rx, tx, exe));
        }
        if !pending.is_empty() {
            out.push_str("\nPending launchd lookups:\n");
            for (gid, name) in pending.iter().take(20) {
                out.push_str(&format!("  reply_gid=0x{gid:x} {name}\n"));
            }
        }
    }
    out
}

pub(crate) fn format_storms_report() -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let mut rows: Vec<(u32, u64, u32, u128)> = state
        .absent_lookup_rates
        .iter()
        .map(|(&(pid, hash), &(started, count))| {
            (pid, hash, count, now.saturating_duration_since(started).as_millis())
        })
        .collect();
    drop(state);
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    if rows.is_empty() {
        return "No absent-service lookup storms recorded.\n".to_string();
    }
    let mut out = format!("{:<6} {:<8} {:<10} {:<18} {}\n", "PID", "COUNT", "AGE_MS", "HASH", "EXE");
    for (pid, hash, count, age_ms) in rows.iter().take(40) {
        let exe = crate::darwin::vpm_proc::executable_of(*pid);
        let leaf = exe.rsplit('/').next().unwrap_or(&exe);
        out.push_str(&format!(
            "{:<6} {:<8} {:<10} 0x{:016x} {}\n",
            pid, count, age_ms, hash, leaf
        ));
    }
    out
}

/// Summary counters from `MachHub` for `launchctl hostinfo` / `dumpstate`.
pub(crate) struct LaunchdHubStats {
    pub(crate) global_ports: usize,
    pub(crate) bindings: usize,
    pub(crate) registered_services: usize,
    pub(crate) parked_services: usize,
    pub(crate) native_ports: usize,
    pub(crate) pending_lookups: usize,
    pub(crate) activating: usize,
    pub(crate) failed_cooldowns: usize,
    pub(crate) host_special_ports: usize,
    pub(crate) remote_services: usize,
    pub(crate) semaphores: usize,
    pub(crate) memory_entries: usize,
}

pub(crate) fn launchd_hub_stats() -> LaunchdHubStats {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    LaunchdHubStats {
        global_ports: state.ports.len(),
        bindings: state.bindings.len(),
        registered_services: state.services.len(),
        parked_services: state.parked_services.len(),
        native_ports: state.native_port_kinds.len(),
        pending_lookups: state.pending_lookups.len(),
        activating: state.activating.len(),
        failed_cooldowns: state.failed_services.len(),
        host_special_ports: state.host_special_ports.len(),
        remote_services: state.remote_services.len(),
        semaphores: state.semaphores.len(),
        memory_entries: state.memory_entries.len(),
    }
}

/// Resolve a service label (with or without `conn:` prefix) to its owning PID.
pub(crate) fn resolve_service_pid(label: &str) -> Option<u32> {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(&gid) = state.services.get(label) {
        if let Some(p) = state.ports.get(&gid) {
            if p.owner_pid > 0 {
                return Some(p.owner_pid);
            }
        }
    }
    let conn_name = format!("conn:{label}");
    if let Some(&gid) = state.services.get(&conn_name) {
        if let Some(p) = state.ports.get(&gid) {
            if p.owner_pid > 0 {
                return Some(p.owner_pid);
            }
        }
    }
    for (gid, name) in &state.port_lookup_names {
        let stripped = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if name == label || stripped == label {
            if let Some(p) = state.ports.get(gid) {
                if p.owner_pid > 0 {
                    return Some(p.owner_pid);
                }
            }
        }
    }
    None
}

/// Return `(owner_pid, kind, matched_endpoints)` for a service label if present in `MachHub`.
pub(crate) fn lookup_service_info(label: &str) -> Option<(u32, String, Vec<(String, u64)>)> {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut endpoints: Vec<(String, u64)> = Vec::new();
    let mut owner_pid = 0u32;
    let mut kind = String::new();
    let mut seen = HashSet::new();

    for (gid, name) in &state.port_lookup_names {
        let stripped = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if name == label || stripped == label {
            if seen.insert(name.clone()) {
                endpoints.push((name.clone(), gid.0));
            }
            if owner_pid == 0 {
                owner_pid = state.ports.get(gid).map(|p| p.owner_pid).unwrap_or(0);
            }
            if kind.is_empty() {
                kind = if let Some(nk) = state.native_port_kinds.get(gid) {
                    format!("native:{nk:?}")
                } else if state.parked_ports.contains(gid) {
                    "parked".to_string()
                } else {
                    "live".to_string()
                };
            }
        }
    }
    for (name, gid) in &state.parked_services {
        let stripped = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if name == label || stripped == label {
            if seen.insert(name.clone()) {
                endpoints.push((name.clone(), gid.0));
            }
            if kind.is_empty() {
                kind = state
                    .native_port_kinds
                    .get(gid)
                    .map(|nk| format!("native:{nk:?}"))
                    .unwrap_or_else(|| "parked".to_string());
            }
        }
    }
    if endpoints.is_empty() {
        return None;
    }
    if kind.is_empty() {
        kind = "live".to_string();
    }
    Some((owner_pid, kind, endpoints))
}

/// Resolve a process's local Mach port name to `(global_id, owner_pid, service_name, is_send_once)`.
pub(crate) fn resolve_port_for_pid(pid: u32, local_port: u32) -> Option<(u64, u32, String, bool)> {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let binding = state.bindings.get(&(pid, local_port))?;
    let gid = binding.global_id;
    let owner_pid = state.ports.get(&gid).map(|p| p.owner_pid).unwrap_or(0);
    let svc = state
        .port_lookup_names
        .get(&gid)
        .cloned()
        .or_else(|| {
            state
                .services
                .iter()
                .find(|(_, &g)| g == gid)
                .map(|(k, _)| k.clone())
        })
        .unwrap_or_default();
    Some((gid.0, owner_pid, svc, binding.is_send_once))
}

pub(crate) fn format_launchd_cache_report() -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = format!(
        "service cache:\n\
         \tregistered services = {}\n\
         \tparked services = {}\n\
         \tnative port handlers = {}\n\
         \tactivating = {}\n\
         \tfailed cooldowns = {}\n\
         \tlookup name entries = {}\n",
        state.services.len(),
        state.parked_services.len(),
        state.native_port_kinds.len(),
        state.activating.len(),
        state.failed_services.len(),
        state.port_lookup_names.len(),
    );
    if !state.activating.is_empty() {
        let now = std::time::Instant::now();
        out.push_str("\tcurrently activating = {\n");
        for (name, started) in &state.activating {
            out.push_str(&format!(
                "\t\t{} ({}ms)\n",
                name,
                now.saturating_duration_since(*started).as_millis()
            ));
        }
        out.push_str("\t}\n");
    }
    if !state.failed_services.is_empty() {
        let now = std::time::Instant::now();
        out.push_str("\tfailed cooldowns = {\n");
        for (name, started) in &state.failed_services {
            out.push_str(&format!(
                "\t\t{} ({}ms ago)\n",
                name,
                now.saturating_duration_since(*started).as_millis()
            ));
        }
        out.push_str("\t}\n");
    }
    out
}

pub(crate) fn format_launchd_xsc_report() -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut names: Vec<String> = state.port_lookup_names.values().cloned().collect();
    for k in state.services.keys() {
        names.push(k.clone());
    }
    for k in state.parked_services.keys() {
        names.push(k.clone());
    }
    drop(state);
    names.sort();
    names.dedup();
    let mut out = format!("xpc string cache ({} unique entries):\n", names.len());
    for (idx, name) in names.iter().take(200).enumerate() {
        out.push_str(&format!("\t[{idx:4}] {name}\n"));
    }
    if names.len() > 200 {
        out.push_str(&format!("\t... ({} more)\n", names.len() - 200));
    }
    out
}

pub(crate) fn format_launchd_service_print(label: &str) -> Option<String> {
    let (owner_pid, kind, endpoints) = lookup_service_info(label)?;
    let mut out = format!("system/{label} = {{\n");
    out.push_str(&format!("\tactive count = {}\n", if owner_pid > 0 { 1 } else { 0 }));
    if owner_pid > 0 {
        let exe = crate::darwin::vpm_proc::executable_of(owner_pid);
        out.push_str(&format!("\tprogram = {exe}\n"));
        out.push_str(&format!("\tpid = {owner_pid}\n"));
        out.push_str("\tstate = running\n");
    } else {
        out.push_str("\tstate = waiting\n");
    }
    out.push_str(&format!("\ttype = {kind}\n"));
    out.push_str(&format!("\tendpoints = {{\n"));
    for (ep, gid) in endpoints {
        out.push_str(&format!("\t\t\"{ep}\" = {{\n\t\t\tport = 0x{gid:x}\n\t\t\tactive = 1\n\t\t}}\n"));
    }
    out.push_str("\t}\n}\n");
    Some(out)
}

pub(crate) fn format_launchd_domain_print(domain: &str, filter: Option<&str>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(String, u32, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (gid, name) in &state.port_lookup_names {
        let label = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if let Some(f) = filter {
            if !label.contains(f) && !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(label.to_string()) {
            continue;
        }
        let pid = state.ports.get(gid).map(|p| p.owner_pid).unwrap_or(0);
        let kind = if let Some(nk) = state.native_port_kinds.get(gid) {
            format!("native:{nk:?}")
        } else if state.parked_ports.contains(gid) {
            "parked".to_string()
        } else {
            "live".to_string()
        };
        rows.push((label.to_string(), pid, kind));
    }
    for (name, gid) in &state.parked_services {
        let label = name.strip_prefix("conn:").unwrap_or(name.as_str());
        if let Some(f) = filter {
            if !label.contains(f) && !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(label.to_string()) {
            continue;
        }
        let kind = state
            .native_port_kinds
            .get(gid)
            .map(|nk| format!("native:{nk:?}"))
            .unwrap_or_else(|| "parked".to_string());
        rows.push((label.to_string(), 0, kind));
    }
    let total_ports = state.ports.len();
    let pending = state.pending_lookups.len();
    drop(state);
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    let mut out = format!("{domain} = {{\n");
    out.push_str("\ttype = system\n");
    out.push_str("\thandle = 0\n");
    out.push_str(&format!("\tactive count = {}\n", rows.len()));
    out.push_str(&format!("\tglobal ports = {total_ports}\n"));
    out.push_str(&format!("\tpending lookups = {pending}\n"));
    out.push_str("\tservices = {\n");
    for (label, pid, kind) in &rows {
        let pid_str = if *pid > 0 {
            pid.to_string()
        } else {
            "-".to_string()
        };
        out.push_str(&format!("\t\t{pid_str:>5}  {kind:<16} {label}\n"));
    }
    out.push_str("\t}\n}\n");
    out
}

