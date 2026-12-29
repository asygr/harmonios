//! Diagnostic text reports for services, ports, and absent-service lookup storms.

use super::MachHub;
use std::collections::HashSet;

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

