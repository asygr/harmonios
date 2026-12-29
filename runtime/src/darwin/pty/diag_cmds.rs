use super::shell::ShellState;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

fn parse_duration_secs(spec: &str) -> Option<u64> {
    let s = spec.trim();
    if s.is_empty() {
        return None;
    }
    let (num_part, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86400u64)
    } else {
        (s, 1u64)
    };
    num_part.trim().parse::<u64>().ok().map(|v| v.saturating_mul(mult))
}

fn extract_predicate_value(rhs: &str) -> String {
    let t = rhs.trim();
    if (t.starts_with('"') && t.ends_with('"') && t.len() >= 2)
        || (t.starts_with('\'') && t.ends_with('\'') && t.len() >= 2)
    {
        t[1..t.len() - 1].to_string()
    } else {
        t.to_string()
    }
}

fn apply_log_predicate(
    pred: &str,
    process: &mut Option<String>,
    process_exact: &mut bool,
    subsystem: &mut Option<String>,
    contains: &mut Option<String>,
) {
    // Split simple NSPredicate clauses separated by `AND` / `&&`.
    let normalized = pred.replace("&&", " AND ").replace(" and ", " AND ");
    for clause in normalized.split(" AND ") {
        let c = clause.trim().trim_matches(|ch| ch == '(' || ch == ')');
        let lc = c.to_ascii_lowercase();
        let ops: &[(&str, bool)] = &[
            ("==", true),
            ("=", true),
            (" contains[c] ", false),
            (" contains[cd] ", false),
            (" contains ", false),
            (" beginswith[c] ", false),
            (" beginswith ", false),
            (" like ", false),
        ];
        for &(op, exact) in ops {
            if let Some(pos) = lc.find(op) {
                let lhs = lc[..pos].trim();
                let rhs = extract_predicate_value(&c[pos + op.len()..]);
                if rhs.is_empty() {
                    break;
                }
                match lhs {
                    "process" | "processimagepath" => {
                        *process = Some(rhs);
                        *process_exact = exact && lhs == "process";
                    }
                    "subsystem" => {
                        *subsystem = Some(rhs);
                    }
                    "eventmessage" | "composedmessage" | "message" => {
                        *contains = Some(rhs);
                    }
                    _ => {}
                }
                break;
            }
        }
    }
}

pub(super) fn cmd_log(args: &[String], st: &mut ShellState) -> (bool, String) {
    use crate::services::logd::{self, LogLevel, LogQuery};

    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("");
    match sub {
        "stats" => {
            let s = logd::stats();
            let native_msgs = crate::mach_hub::MachHub::global()
                .native_logd()
                .messages_received();
            (
                true,
                format!(
                    "logd ring buffer:  {} / {} entries (total={}, dropped={})\n\
                     levels:            fault={} error={} default={} info={} debug={}\n\
                     native_logd xpc:   {} messages\n",
                    s.retained,
                    s.capacity,
                    s.total_recorded,
                    s.dropped,
                    s.fault_count,
                    s.error_count,
                    s.default_count,
                    s.info_count,
                    s.debug_count,
                    native_msgs
                ),
            )
        }
        "erase" => {
            logd::clear();
            (true, "logd: cleared in-memory log buffer\n".to_string())
        }
        "show" | "stream" => {
            let is_stream = sub == "stream";
            let mut last_secs: Option<u64> = None;
            let mut limit: usize = 200;
            let mut process: Option<String> = None;
            let mut process_exact = false;
            let mut subsystem: Option<String> = None;
            let mut contains: Option<String> = None;
            let mut min_level: Option<LogLevel> = None;
            let mut style = "compact".to_string();
            let mut timeout_secs: f64 = 3.0;

            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--last" if i + 1 < args.len() => {
                        last_secs = parse_duration_secs(&args[i + 1]);
                        if last_secs.is_none() {
                            st.last_status = 1;
                            return (
                                true,
                                format!("log {sub}: invalid --last duration '{}'\n", args[i + 1]),
                            );
                        }
                        i += 2;
                    }
                    "--process" | "--proc" if i + 1 < args.len() => {
                        process = Some(args[i + 1].clone());
                        process_exact = false;
                        i += 2;
                    }
                    "--subsystem" if i + 1 < args.len() => {
                        subsystem = Some(args[i + 1].clone());
                        i += 2;
                    }
                    "--predicate" if i + 1 < args.len() => {
                        apply_log_predicate(
                            &args[i + 1],
                            &mut process,
                            &mut process_exact,
                            &mut subsystem,
                            &mut contains,
                        );
                        i += 2;
                    }
                    "--level" if i + 1 < args.len() => {
                        min_level = LogLevel::from_name(&args[i + 1]);
                        if min_level.is_none() {
                            st.last_status = 1;
                            return (
                                true,
                                format!("log {sub}: unknown level '{}'\n", args[i + 1]),
                            );
                        }
                        i += 2;
                    }
                    "--info" => {
                        min_level = Some(LogLevel::Info);
                        i += 1;
                    }
                    "--debug" => {
                        min_level = Some(LogLevel::Debug);
                        i += 1;
                    }
                    "--style" if i + 1 < args.len() => {
                        style = args[i + 1].to_ascii_lowercase();
                        i += 2;
                    }
                    "-n" | "--limit" if i + 1 < args.len() => {
                        limit = args[i + 1].parse::<usize>().unwrap_or(200).clamp(1, 4096);
                        i += 2;
                    }
                    "--timeout" if i + 1 < args.len() => {
                        timeout_secs = args[i + 1]
                            .parse::<f64>()
                            .unwrap_or(3.0)
                            .clamp(0.1, 60.0);
                        i += 2;
                    }
                    _ => {
                        i += 1;
                    }
                }
            }

            // Snapshot pid -> leaf process name once so `pidN` entries display real names.
            let pid_names: BTreeMap<u32, String> = crate::darwin::vpm_proc::snapshot_processes()
                .into_iter()
                .map(|p| {
                    let leaf = p
                        .executable
                        .rsplit('/')
                        .next()
                        .unwrap_or(&p.executable)
                        .to_string();
                    (p.pid, leaf)
                })
                .collect();

            let format_entries = |entries: Vec<logd::LogEntry>| -> String {
                let mut out = String::new();
                for e in entries {
                    out.push_str(&logd::format_entry(&e, &style));
                    out.push('\n');
                }
                out
            };

            if !is_stream {
                let entries = logd::query(
                    &LogQuery {
                        last_secs,
                        since_seq: 0,
                        limit,
                        process: process.as_deref(),
                        process_exact,
                        subsystem: subsystem.as_deref(),
                        contains: contains.as_deref(),
                        min_level,
                    },
                    Some(&pid_names),
                );
                return (true, format_entries(entries));
            }

            // `log stream`: collect new entries arriving within `--timeout` (default 3s).
            let mut cursor_seq = logd::latest_seq();
            let deadline = std::time::Instant::now()
                + std::time::Duration::from_secs_f64(timeout_secs);
            let mut collected = Vec::new();
            while std::time::Instant::now() < deadline && collected.len() < limit {
                let batch = logd::query(
                    &LogQuery {
                        last_secs: None,
                        since_seq: cursor_seq,
                        limit: limit.saturating_sub(collected.len()),
                        process: process.as_deref(),
                        process_exact,
                        subsystem: subsystem.as_deref(),
                        contains: contains.as_deref(),
                        min_level,
                    },
                    Some(&pid_names),
                );
                if let Some(last) = batch.last() {
                    cursor_seq = last.seq;
                }
                collected.extend(batch);
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            (true, format_entries(collected))
        }
        _ => {
            st.last_status = 1;
            (
                true,
                "usage: log <show|stream|stats|erase> [--last 5m] [--process <name>] [--subsystem <name>] [--predicate '<expr>'] [--level <debug|info|default|error|fault>] [--style <compact|default|syslog>] [-n <count>] [--timeout <sec>]\n"
                    .to_string(),
            )
        }
    }
}

pub(super) fn cmd_wm(args: &[String], st: &mut ShellState) -> (bool, String) {
    let dm = crate::darwin::iokit_sim::render_display_metrics();
    let scale = u32::from(dm.display_scale.max(1));
    match args.get(1).map(|s| s.as_str()).unwrap_or("") {
        "size" => (
            true,
            format!(
                "Physical size: {}x{}\nRender size: {}x{}\nLogical size: {}x{} (@{}x)\n",
                dm.native_width,
                dm.native_height,
                dm.render_width,
                dm.render_height,
                dm.render_width / scale,
                dm.render_height / scale,
                scale
            ),
        ),
        "density" => (
            true,
            format!(
                "Physical density: {} dpi (@{}x)\n",
                dm.effective_ppi, scale
            ),
        ),
        _ => {
            st.last_status = 1;
            (true, "usage: wm <size|density>\n".to_string())
        }
    }
}

pub(super) fn cmd_pgrep_pkill(is_kill: bool, args: &[String], st: &mut ShellState) -> (bool, String) {
    let cmd = if is_kill { "pkill" } else { "pgrep" };
    let mut sig = 15i32;
    let mut ignore_case = false;
    let mut full_match = false;
    let mut list_name = false;
    let mut pattern: Option<&str> = None;

    for a in &args[1..] {
        if let Some(rest) = a.strip_prefix('-') {
            if is_kill {
                if let Ok(n) = rest.parse::<i32>() {
                    sig = n;
                    continue;
                } else if rest.eq_ignore_ascii_case("KILL") {
                    sig = 9;
                    continue;
                } else if rest.eq_ignore_ascii_case("TERM") {
                    sig = 15;
                    continue;
                }
            }
            for ch in rest.chars() {
                match ch {
                    'i' => ignore_case = true,
                    'f' => full_match = true,
                    'l' => list_name = true,
                    _ => {}
                }
            }
        } else {
            pattern = Some(a.as_str());
        }
    }

    let Some(pat) = pattern else {
        st.last_status = 2;
        return if is_kill {
            (true, "usage: pkill [-9|-15] [-if] <pattern>\n".to_string())
        } else {
            (true, "usage: pgrep [-ifl] <pattern>\n".to_string())
        };
    };

    let pat_lc = pat.to_ascii_lowercase();
    let procs = crate::darwin::vpm_proc::snapshot_processes();
    let mut out = String::new();
    let mut matched = 0usize;

    for p in &procs {
        if p.exited || (is_kill && p.pid <= 1) {
            continue;
        }
        let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
        let hay = if full_match { p.executable.as_str() } else { leaf };
        let hit = if ignore_case {
            hay.to_ascii_lowercase().contains(&pat_lc)
        } else {
            hay.contains(pat)
        };
        if !hit {
            continue;
        }
        if is_kill {
            match crate::darwin::vpm_proc::kill_guest_process(p.pid, sig) {
                Ok(()) => {
                    matched += 1;
                    out.push_str(&format!("killed {} (pid {})\n", leaf, p.pid));
                }
                Err(e) => out.push_str(&format!("{cmd}: {e}\n")),
            }
        } else {
            matched += 1;
            if list_name {
                out.push_str(&format!("{} {}\n", p.pid, if full_match { &p.executable } else { leaf }));
            } else {
                out.push_str(&format!("{}\n", p.pid));
            }
        }
    }

    if matched == 0 {
        st.last_status = 1;
    }
    (true, out)
}

pub(super) fn cmd_sleep(args: &[String], st: &mut ShellState) -> (bool, String) {
    let Some(raw) = args.get(1) else {
        st.last_status = 1;
        return (true, "usage: sleep <seconds>\n".to_string());
    };
    let Ok(secs) = raw.parse::<f64>() else {
        st.last_status = 1;
        return (true, format!("sleep: invalid time interval '{raw}'\n"));
    };
    if !secs.is_finite() || secs < 0.0 {
        st.last_status = 1;
        return (true, format!("sleep: invalid time interval '{raw}'\n"));
    }
    let clamped = secs.min(300.0);
    std::thread::sleep(std::time::Duration::from_secs_f64(clamped));
    (true, String::new())
}

pub(super) fn cmd_free(args: &[String]) -> (bool, String) {
    let human = args.iter().any(|a| a == "-h");
    let mem = crate::darwin::sysctl::host_memory_pressure_snapshot();
    let total_mb = mem.mem_total_kb / 1024;
    let avail_mb = mem.mem_avail_kb / 1024;
    let used_mb = total_mb.saturating_sub(avail_mb);
    if human {
        (
            true,
            format!(
                "              total        used        avail  vmas       pressure\n\
                 Mem:        {:>5.1}Gi     {:>5.1}Gi     {:>5.1}Gi  {}/65530  {}% (lvl {})\n",
                total_mb as f64 / 1024.0,
                used_mb as f64 / 1024.0,
                avail_mb as f64 / 1024.0,
                mem.vma_count,
                mem.memorystatus_level,
                mem.pressure_level
            ),
        )
    } else {
        (
            true,
            format!(
                "              total        used        avail  vmas       pressure\n\
                 Mem(MiB):   {:>7}     {:>7}     {:>7}  {}/65530  {}% (lvl {})\n",
                total_mb, used_mb, avail_mb, mem.vma_count, mem.memorystatus_level, mem.pressure_level
            ),
        )
    }
}

pub(super) fn cmd_vm_stat() -> (bool, String) {
    let mem = crate::darwin::sysctl::host_memory_pressure_snapshot();
    let page_kb = 16u64;
    let total_pages = mem.mem_total_kb / page_kb;
    let avail_pages = mem.mem_avail_kb / page_kb;
    let used_pages = total_pages.saturating_sub(avail_pages);
    (
        true,
        format!(
            "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
             Pages free:                             {:>12}.\n\
             Pages active:                           {:>12}.\n\
             Pages total:                            {:>12}.\n\
             Host VMA mappings:                      {:>12} / 65530.\n\
             Memorystatus level:                     {:>11}% (pressure={}).\n",
            avail_pages,
            used_pages,
            total_pages,
            mem.vma_count,
            mem.memorystatus_level,
            mem.pressure_level
        ),
    )
}

/// `peek <hexaddr | cache+hexoff> [len]` dumps live host-process memory
/// so shared-cache pages served by libhm_ioscache.so or cache-data.pack can be
/// compared with the on-disk cache. Reads go through `/proc/self/mem` and never
/// fault unmapped pages.
pub(super) fn cmd_peek(args: &[String], st: &mut ShellState) -> (bool, String) {
    use std::os::unix::fs::FileExt;
    let rest: Vec<&String> = args.iter().skip(1).filter(|a| !a.starts_with('-')).collect();
    let Some(spec) = rest.first() else {
        st.last_status = 1;
        return (true, "usage: peek <0xaddr|cache+0xoff> [len]\n".to_string());
    };
    let parse = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
    let base = crate::darwin::SHARED_CACHE_BASE.load(Ordering::Relaxed);
    let addr = if let Some(off) = spec.strip_prefix("cache+") {
        match parse(off) {
            Some(o) if base != 0 => base.wrapping_add(o),
            _ => {
                st.last_status = 1;
                return (true, format!("peek: bad offset or cache base unknown (base=0x{base:x})\n"));
            }
        }
    } else {
        match parse(spec) {
            Some(a) => a,
            None => {
                st.last_status = 1;
                return (true, format!("peek: bad address {spec}\n"));
            }
        }
    };
    let len = rest.get(1).and_then(|s| parse(s)).unwrap_or(0x40).clamp(1, 0x1000) as usize;
    let mut out = format!(
        "cacheBase=0x{base:x} addr=0x{addr:x} cacheOff=0x{:x}\n",
        addr.wrapping_sub(base)
    );
    if let Ok(maps) = std::fs::read_to_string("/proc/self/maps") {
        for line in maps.lines() {
            let Some((range, _)) = line.split_once(' ') else { continue };
            let Some((lo, hi)) = range.split_once('-') else { continue };
            let (Some(lo), Some(hi)) = (parse(lo), parse(hi)) else { continue };
            if (lo..hi).contains(&addr) {
                out.push_str(&format!("vma: {line}\n"));
            }
        }
    }
    let mut buf = vec![0u8; len];
    match std::fs::File::open("/proc/self/mem").and_then(|f| f.read_at(&mut buf, addr)) {
        Ok(n) => buf.truncate(n),
        Err(e) => {
            st.last_status = 1;
            out.push_str(&format!("peek: read failed: {e}\n"));
            return (true, out);
        }
    }
    for (row, chunk) in buf.chunks(16).enumerate() {
        out.push_str(&format!("{:016x}  ", addr + (row * 16) as u64));
        for b in chunk {
            out.push_str(&format!("{b:02x} "));
        }
        out.push('\n');
    }
    (true, out)
}

fn probe_shell_quote(arg: &str) -> String {
    if arg.is_empty() {
        return "''".to_string();
    }
    if arg
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./:=+*?[]@".contains(c))
    {
        return arg.to_string();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn probe_exec_native(pid: u32, cmdline: &str) -> (i32, String) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    unsafe {
        extern "C" {
            fn hm_probe_exec(
                pid: u32,
                cmdline: *const std::os::raw::c_char,
                out: *mut std::os::raw::c_char,
                out_cap: usize,
            ) -> i32;
        }
        let c_cmd = std::ffi::CString::new(cmdline).unwrap_or_default();
        let mut buf = vec![0u8; 65536];
        let rc = hm_probe_exec(
            pid,
            c_cmd.as_ptr(),
            buf.as_mut_ptr() as *mut std::os::raw::c_char,
            buf.len(),
        );
        let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let text = String::from_utf8_lossy(&buf[..nul]).into_owned();
        (rc, text)
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        let _ = (pid, cmdline);
        (1, "probe: native agent unavailable on this target\n".to_string())
    }
}

fn probe_resolve_target(spec: &str) -> Result<u32, String> {
    if let Ok(pid) = spec.parse::<u32>() {
        return Ok(pid);
    }
    let needle = spec.to_ascii_lowercase();
    let procs = crate::darwin::vpm_proc::snapshot_processes();
    let mut exact = Vec::new();
    let mut fuzzy = Vec::new();
    for p in &procs {
        let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
        if base.eq_ignore_ascii_case(&needle) {
            exact.push((p.pid, base.to_string(), p.executable.clone()));
        } else if base.to_ascii_lowercase().contains(&needle)
            || p.executable.to_ascii_lowercase().contains(&needle)
        {
            fuzzy.push((p.pid, base.to_string(), p.executable.clone()));
        }
    }
    if exact.len() == 1 {
        return Ok(exact[0].0);
    }
    if exact.is_empty() && fuzzy.len() == 1 {
        return Ok(fuzzy[0].0);
    }
    let mut matches = if !exact.is_empty() { exact } else { fuzzy };
    if matches.is_empty() {
        let mut msg = format!("probe: no live process matches '{spec}'.");
        if !procs.is_empty() {
            let sample: Vec<String> = procs
                .iter()
                .take(8)
                .map(|p| format!("{}({})", p.executable.rsplit('/').next().unwrap_or(&p.executable), p.pid))
                .collect();
            msg.push_str(&format!(" live: {}", sample.join(", ")));
        }
        msg.push('\n');
        return Err(msg);
    }
    matches.truncate(8);
    let list: Vec<String> = matches.iter().map(|(pid, base, _)| format!("{pid} {base}")).collect();
    Err(format!("probe: ambiguous target '{spec}': {}\n", list.join(", ")))
}

pub(super) fn cmd_probe(args: &[String], st: &mut ShellState) -> (bool, String) {
    let sub = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    let json = args.iter().any(|a| a == "--json");
    if sub == "help" || sub == "-h" || sub == "--help" {
        let (rc, out) = probe_exec_native(0, "help");
        st.last_status = rc;
        return (true, out);
    }
    if sub == "ps" {
        let filter = args
            .iter()
            .skip(2)
            .find(|a| !a.starts_with('-'))
            .map(|s| s.to_ascii_lowercase());
        let mut procs = crate::darwin::vpm_proc::snapshot_processes();
        procs.sort_by_key(|p| p.pid);
        if let Some(ref f) = filter {
            procs.retain(|p| {
                p.executable.to_ascii_lowercase().contains(f)
                    || p.pid.to_string().contains(f)
            });
        }
        if json {
            let items: Vec<String> = procs
                .iter()
                .map(|p| {
                    let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                    let esc_name = base.replace('\\', "\\\\").replace('"', "\\\"");
                    let esc_exe = p.executable.replace('\\', "\\\\").replace('"', "\\\"");
                    format!("{{\"pid\":{},\"ppid\":{},\"name\":\"{esc_name}\",\"exe\":\"{esc_exe}\"}}", p.pid, p.ppid)
                })
                .collect();
            return (true, format!("{{\"processes\":[{}]}}\n", items.join(",")));
        }
        let mut out = String::new();
        for p in &procs {
            let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
            out.push_str(&format!("{:>5} {:>5} {} ({})\n", p.pid, p.ppid, base, p.executable));
        }
        if out.is_empty() {
            out.push_str("(no matching processes)\n");
        }
        return (true, out);
    }
    if sub == "rm" || sub == "clear" {
        let cmdline = args[1..]
            .iter()
            .map(|a| probe_shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let (rc, out) = probe_exec_native(0, &cmdline);
        st.last_status = rc;
        return (true, out);
    }
    if sub == "list" {
        let target_arg = args.iter().skip(2).find(|a| !a.starts_with('-'));
        let pid = match target_arg {
            Some(spec) => match probe_resolve_target(spec) {
                Ok(p) => p,
                Err(e) => {
                    st.last_status = 1;
                    return (true, e);
                }
            },
            None => 0,
        };
        let cmdline = if json { "list --json" } else { "list" };
        let (rc, out) = probe_exec_native(pid, cmdline);
        st.last_status = rc;
        return (true, out);
    }
    if sub == "log" {
        let follow = args.iter().any(|a| a == "--follow" || a == "-f");
        let base_cmd = args[1..]
            .iter()
            .filter(|a| a.as_str() != "--follow" && a.as_str() != "-f")
            .map(|a| probe_shell_quote(a))
            .collect::<Vec<_>>()
            .join(" ");
        let (rc, out) = probe_exec_native(0, &base_cmd);
        st.last_status = rc;
        if !follow {
            return (true, out);
        }
        // Snapshot up to 2s of follow updates so non-interactive shells return cleanly.
        #[cfg_attr(not(any(target_env = "ohos", target_os = "android")), allow(unused_mut))]
        let mut combined = out;
        #[cfg(any(target_env = "ohos", target_os = "android"))]
        unsafe {
            extern "C" {
                fn hm_probe_log_seq() -> u64;
            }
            let mut last_seq = hm_probe_log_seq();
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(200));
                let cur = hm_probe_log_seq();
                if cur > last_seq {
                    let (_, chunk) = probe_exec_native(0, &format!("{base_cmd} --since {last_seq}"));
                    combined.push_str(&chunk);
                    last_seq = cur;
                }
            }
        }
        return (true, combined);
    }

    // Target-scoped commands: classes, methods, ivars, sym, dump, po, trace, stub.
    let Some(target_spec) = args.get(2) else {
        st.last_status = 1;
        return (true, format!("usage: probe {sub} <target> ...\n(run `probe help` for examples)\n"));
    };
    let pid = match probe_resolve_target(target_spec) {
        Ok(p) => p,
        Err(e) => {
            st.last_status = 1;
            return (true, e);
        }
    };

    // Expand `cache+0xoff` for sym/dump/watch/unwatch using the live shared cache base.
    let mut forwarded: Vec<String> = args[1..].to_vec();
    if matches!(sub, "sym" | "dump" | "watch" | "unwatch") && forwarded.len() >= 3 {
        if let Some(off_str) = forwarded[2].strip_prefix("cache+") {
            let base = crate::darwin::SHARED_CACHE_BASE.load(Ordering::Relaxed);
            if let Ok(off) = u64::from_str_radix(off_str.trim_start_matches("0x"), 16) {
                if base != 0 {
                    forwarded[2] = format!("0x{:x}", base.wrapping_add(off));
                }
            }
        }
    }

    let cmdline = forwarded
        .iter()
        .map(|a| probe_shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let (rc, out) = probe_exec_native(pid, &cmdline);
    st.last_status = rc;
    (true, out)
}

pub(super) fn cmd_flight(args: &[String], st: &mut ShellState) -> (bool, String) {
    let mut pid: Option<u32> = None;
    let mut max_entries: usize = 64;
    let mut i = 1usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-n" {
            i += 1;
            let Some(val) = args.get(i).and_then(|s| s.parse::<usize>().ok()) else {
                st.last_status = 1;
                return (true, "usage: flight <pid> [-n 64]\n".to_string());
            };
            max_entries = val;
        } else if let Some(rest) = a.strip_prefix("-n") {
            let Ok(val) = rest.parse::<usize>() else {
                st.last_status = 1;
                return (true, "usage: flight <pid> [-n 64]\n".to_string());
            };
            max_entries = val;
        } else if pid.is_none() {
            match probe_resolve_target(a) {
                Ok(p) => pid = Some(p),
                Err(_) => match a.parse::<u32>() {
                    Ok(p) => pid = Some(p),
                    Err(_) => {
                        st.last_status = 1;
                        return (true, format!("flight: invalid pid '{a}'\n"));
                    }
                },
            }
        }
        i += 1;
    }
    let Some(target_pid) = pid else {
        st.last_status = 1;
        return (true, "usage: flight <pid> [-n 64]\n".to_string());
    };
    (true, crate::darwin::flight::format_pid(target_pid, max_entries))
}

pub(super) fn cmd_trace(args: &[String], st: &mut ShellState) -> (bool, String) {
    match crate::darwin::trace_ctl::handle_command(&args[1..]) {
        Ok(out) => (true, out),
        Err(err) => {
            st.last_status = 1;
            (true, err)
        }
    }
}

pub(super) fn cmd_vmmap(cmd: &str, st: &mut ShellState) -> (bool, String) {
    match std::fs::read_to_string("/proc/self/maps") {
        Ok(maps) => {
            let mut total = 0usize;
            let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
            for line in maps.lines() {
                total += 1;
                let label = line
                    .split_whitespace()
                    .nth(5)
                    .map(|p| {
                        if p.starts_with('/') {
                            p.rsplit('/').next().unwrap_or(p).to_string()
                        } else {
                            p.to_string()
                        }
                    })
                    .unwrap_or_else(|| "[anon]".to_string());
                *by_kind.entry(label).or_insert(0) += 1;
            }
            let mut top: Vec<(String, usize)> = by_kind.into_iter().collect();
            top.sort_by(|a, b| b.1.cmp(&a.1));
            let mut out = format!("Total VMAs: {total} (Linux limit ~65530)\n");
            for (name, cnt) in top.iter().take(15) {
                out.push_str(&format!("  {:>6}  {}\n", cnt, name));
            }
            (true, out)
        }
        Err(e) => {
            st.last_status = 1;
            (true, format!("{cmd}: cannot read /proc/self/maps: {e}\n"))
        }
    }
}

pub(super) fn cmd_top(st: &ShellState) -> (bool, String) {
    let procs = crate::darwin::vpm_proc::snapshot_processes();
    let live: Vec<_> = procs.iter().filter(|p| !p.exited).collect();
    let exited = procs.len().saturating_sub(live.len());
    let mem = crate::darwin::sysctl::host_memory_pressure_snapshot();
    let dm = crate::darwin::iokit_sim::render_display_metrics();
    let mut out = format!(
        "Processes: {} total, {} running, {} exited\n\
         Mem: {}M avail / {}M total | VMAs: {}/65530 | Display: {}x{} @{}x\n\n\
         {:>5} {:>5} {:>4} {:<6} {}\n",
        procs.len(),
        live.len(),
        exited,
        mem.mem_avail_kb / 1024,
        mem.mem_total_kb / 1024,
        mem.vma_count,
        dm.native_width,
        dm.native_height,
        dm.display_scale,
        "PID",
        "PPID",
        "UID",
        "STAT",
        "CMD"
    );
    for p in live {
        let stat = if p.suspend_count > 0 { "T" } else { "R" };
        out.push_str(&format!(
            "{:>5} {:>5} {:>4} {:<6} {}\n",
            p.pid, p.ppid, p.cred.euid, stat, p.executable
        ));
    }
    out.push_str(&format!(
        "{:>5} {:>5} {:>4} {:<6} -zsh ({})\n",
        st.pid, 1, 501, "S+", st.tty_short
    ));
    (true, out)
}

