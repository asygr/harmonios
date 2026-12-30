use super::parse_clap;
use super::shell::ShellState;
use clap::{Args, Parser, Subcommand};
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

#[derive(Parser)]
#[command(
    name = "log",
    disable_version_flag = true,
    override_usage = "log <show|stream|stats|erase> [--last 5m] [--process <name>] [--subsystem <name>] [--predicate '<expr>'] [--level <debug|info|default|error|fault>] [--style <compact|default|syslog>] [-n <count>] [--timeout <sec>]"
)]
struct LogCli {
    #[command(subcommand)]
    command: LogCmd,
}

#[derive(Subcommand)]
enum LogCmd {
    /// Display logd ring-buffer statistics.
    Stats,
    /// Clear the in-memory logd buffer.
    Erase,
    /// Query historical log entries.
    Show(LogQueryArgs),
    /// Stream new log entries until timeout or limit is reached.
    Stream(LogQueryArgs),
}

#[derive(Args)]
struct LogQueryArgs {
    /// Relative duration window (e.g. 30s, 5m, 1h, 1d).
    #[arg(long)]
    last: Option<String>,
    /// Filter by process name substring.
    #[arg(long, alias = "proc")]
    process: Option<String>,
    /// Filter by subsystem name.
    #[arg(long)]
    subsystem: Option<String>,
    /// Filter by simple NSPredicate expression.
    #[arg(long)]
    predicate: Option<String>,
    /// Minimum log level (debug, info, default, error, fault).
    #[arg(long)]
    level: Option<String>,
    /// Shortcut for `--level info`.
    #[arg(long)]
    info: bool,
    /// Shortcut for `--level debug`.
    #[arg(long)]
    debug: bool,
    /// Output style (compact, default, syslog).
    #[arg(long, default_value = "compact")]
    style: String,
    /// Maximum number of entries to return (1..=4096).
    #[arg(short = 'n', long)]
    limit: Option<String>,
    /// Stream collection timeout in seconds (0.1..=60.0).
    #[arg(long)]
    timeout: Option<String>,
}

pub(super) fn cmd_log(args: &[String], st: &mut ShellState) -> (bool, String) {
    use crate::services::logd::{self, LogLevel, LogQuery};

    let cli = match parse_clap::<LogCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };

    match cli.command {
        LogCmd::Stats => {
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
        LogCmd::Erase => {
            logd::clear();
            (true, "logd: cleared in-memory log buffer\n".to_string())
        }
        other => {
            let (is_stream, q) = match other {
                LogCmd::Show(q) => (false, q),
                LogCmd::Stream(q) => (true, q),
                _ => unreachable!(),
            };
            let sub = if is_stream { "stream" } else { "show" };

            let last_secs = if let Some(ref raw) = q.last {
                match parse_duration_secs(raw) {
                    Some(v) => Some(v),
                    None => {
                        st.last_status = 1;
                        return (true, format!("log {sub}: invalid --last duration '{raw}'\n"));
                    }
                }
            } else {
                None
            };

            let mut process = q.process;
            let mut process_exact = false;
            let mut subsystem = q.subsystem;
            let mut contains: Option<String> = None;
            if let Some(ref pred) = q.predicate {
                apply_log_predicate(
                    pred,
                    &mut process,
                    &mut process_exact,
                    &mut subsystem,
                    &mut contains,
                );
            }

            let min_level = if let Some(ref raw) = q.level {
                match LogLevel::from_name(raw) {
                    Some(lvl) => Some(lvl),
                    None => {
                        st.last_status = 1;
                        return (true, format!("log {sub}: unknown level '{raw}'\n"));
                    }
                }
            } else if q.info {
                Some(LogLevel::Info)
            } else if q.debug {
                Some(LogLevel::Debug)
            } else {
                None
            };

            let style = q.style.to_ascii_lowercase();
            let limit = q
                .limit
                .as_deref()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(200)
                .clamp(1, 4096);
            let timeout_secs = q
                .timeout
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(3.0)
                .clamp(0.1, 60.0);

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
    }
}

#[derive(Parser)]
#[command(name = "wm", disable_version_flag = true)]
struct WmCli {
    #[command(subcommand)]
    command: WmCmd,
}

#[derive(Subcommand)]
enum WmCmd {
    /// Print physical, render, and logical display dimensions.
    Size,
    /// Print physical display density.
    Density,
}

pub(super) fn cmd_wm(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<WmCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let dm = crate::darwin::iokit_sim::render_display_metrics();
    let scale = u32::from(dm.display_scale.max(1));
    match cli.command {
        WmCmd::Size => (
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
        WmCmd::Density => (
            true,
            format!(
                "Physical density: {} dpi (@{}x)\n",
                dm.effective_ppi, scale
            ),
        ),
    }
}

#[derive(Parser)]
#[command(name = "pgrep", disable_version_flag = true)]
struct PgrepCli {
    /// Match case-insensitively.
    #[arg(short = 'i')]
    ignore_case: bool,
    /// Match against full executable path.
    #[arg(short = 'f')]
    full_match: bool,
    /// List process name alongside PID.
    #[arg(short = 'l')]
    list_name: bool,
    /// Pattern to match against process names.
    pattern: Option<String>,
}

#[derive(Parser)]
#[command(name = "pkill", disable_version_flag = true)]
struct PkillCli {
    /// Signal number to send (default 15).
    #[arg(short = 's', long, default_value_t = 15)]
    signal: i32,
    /// Match case-insensitively.
    #[arg(short = 'i')]
    ignore_case: bool,
    /// Match against full executable path.
    #[arg(short = 'f')]
    full_match: bool,
    /// Pattern to match against process names.
    pattern: Option<String>,
}

fn normalize_pkill_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    if let Some(first) = args.first() {
        out.push(first.clone());
    }
    for a in args.iter().skip(1) {
        if let Some(rest) = a.strip_prefix('-') {
            if rest.eq_ignore_ascii_case("KILL") {
                out.push("--signal".to_string());
                out.push("9".to_string());
                continue;
            }
            if rest.eq_ignore_ascii_case("TERM") {
                out.push("--signal".to_string());
                out.push("15".to_string());
                continue;
            }
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                out.push("--signal".to_string());
                out.push(rest.to_string());
                continue;
            }
        }
        out.push(a.clone());
    }
    out
}

pub(super) fn cmd_pgrep_pkill(is_kill: bool, args: &[String], st: &mut ShellState) -> (bool, String) {
    let cmd = if is_kill { "pkill" } else { "pgrep" };
    let (sig, ignore_case, full_match, list_name, pattern) = if is_kill {
        let norm = normalize_pkill_args(args);
        let cli = match parse_clap::<PkillCli>(&norm, st) {
            Ok(c) => c,
            Err(msg) => return (true, msg),
        };
        (cli.signal, cli.ignore_case, cli.full_match, false, cli.pattern)
    } else {
        let cli = match parse_clap::<PgrepCli>(args, st) {
            Ok(c) => c,
            Err(msg) => return (true, msg),
        };
        (15, cli.ignore_case, cli.full_match, cli.list_name, cli.pattern)
    };

    let Some(pat) = pattern.as_deref() else {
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
                out.push_str(&format!(
                    "{} {}\n",
                    p.pid,
                    if full_match { &p.executable } else { leaf }
                ));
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

#[derive(Parser)]
#[command(name = "sleep", disable_version_flag = true)]
struct SleepCli {
    /// Time interval in seconds.
    #[arg(allow_hyphen_values = true)]
    seconds: String,
}

pub(super) fn cmd_sleep(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<SleepCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let raw = &cli.seconds;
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

#[derive(Parser)]
#[command(name = "free", disable_help_flag = true, disable_version_flag = true)]
struct FreeCli {
    /// Display output in megabytes (default).
    #[arg(short = 'm')]
    megabytes: bool,
    /// Display output in human-readable format.
    #[arg(short = 'h')]
    human: bool,
    /// Print help.
    #[arg(long = "help", action = clap::ArgAction::Help)]
    help: Option<bool>,
}

pub(super) fn cmd_free(args: &[String]) -> (bool, String) {
    let cli = match FreeCli::try_parse_from(args) {
        Ok(c) => c,
        Err(err) => return (true, err.to_string()),
    };
    let _ = cli.megabytes;
    let mem = crate::darwin::sysctl::host_memory_pressure_snapshot();
    let total_mb = mem.mem_total_kb / 1024;
    let avail_mb = mem.mem_avail_kb / 1024;
    let used_mb = total_mb.saturating_sub(avail_mb);
    if cli.human {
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

#[derive(Parser)]
#[command(name = "vm_stat", disable_version_flag = true)]
struct VmStatCli {}

pub(super) fn cmd_vm_stat() -> (bool, String) {
    if let Err(err) = VmStatCli::try_parse_from(["vm_stat"]) {
        return (true, err.to_string());
    }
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

#[derive(Parser)]
#[command(name = "peek", disable_version_flag = true)]
struct PeekCli {
    /// Target address (`0xaddr` or `cache+0xoff`).
    address: String,
    /// Byte length in hex (default 0x40, clamped to 1..=0x1000).
    len: Option<String>,
}

/// `peek <hexaddr | cache+hexoff> [len]` dumps live host-process memory
/// so shared-cache pages served by libhm_ioscache.so or cache-data.pack can be
/// compared with the on-disk cache. Reads go through `/proc/self/mem` and never
/// fault unmapped pages.
pub(super) fn cmd_peek(args: &[String], st: &mut ShellState) -> (bool, String) {
    use std::os::unix::fs::FileExt;
    let cli = match parse_clap::<PeekCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let spec = &cli.address;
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
    let len = cli
        .len
        .as_deref()
        .and_then(parse)
        .unwrap_or(0x40)
        .clamp(1, 0x1000) as usize;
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
                .map(|p| {
                    format!(
                        "{}({})",
                        p.executable.rsplit('/').next().unwrap_or(&p.executable),
                        p.pid
                    )
                })
                .collect();
            msg.push_str(&format!(" live: {}", sample.join(", ")));
        }
        msg.push('\n');
        return Err(msg);
    }
    matches.truncate(8);
    let list: Vec<String> = matches
        .iter()
        .map(|(pid, base, _)| format!("{pid} {base}"))
        .collect();
    Err(format!("probe: ambiguous target '{spec}': {}\n", list.join(", ")))
}

#[derive(Parser)]
#[command(
    name = "probe",
    disable_version_flag = true,
    disable_help_flag = true,
    disable_help_subcommand = true
)]
struct ProbeCli {
    /// Show native probe help.
    #[arg(short = 'h', long = "help")]
    help: bool,
    #[command(subcommand)]
    command: Option<ProbeCmd>,
}

#[derive(Subcommand)]
enum ProbeCmd {
    /// Show native probe help.
    Help,
    /// List live guest processes.
    Ps {
        /// Optional substring filter.
        filter: Option<String>,
        /// Output JSON format.
        #[arg(long)]
        json: bool,
    },
    /// Remove a probe hook.
    Rm {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Clear all probe hooks.
    Clear {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// List installed probes, optionally filtered by target.
    List {
        /// Optional process PID or name.
        target: Option<String>,
        /// Output JSON format.
        #[arg(long)]
        json: bool,
    },
    /// Show or follow probe log output.
    Log {
        /// Follow new probe log lines for up to 2s.
        #[arg(short = 'f', long)]
        follow: bool,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Target-scoped native probe commands (classes, methods, ivars, sym, dump, po, trace, stub, watch, unwatch).
    #[command(external_subcommand)]
    External(Vec<String>),
}

pub(super) fn cmd_probe(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<ProbeCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };

    if cli.help {
        let (rc, out) = probe_exec_native(0, "help");
        st.last_status = rc;
        return (true, out);
    }

    let command = cli.command.unwrap_or(ProbeCmd::Help);
    match command {
        ProbeCmd::Help => {
            let (rc, out) = probe_exec_native(0, "help");
            st.last_status = rc;
            (true, out)
        }
        ProbeCmd::Ps { filter, json } => {
            let filter_lc = filter.map(|s| s.to_ascii_lowercase());
            let mut procs = crate::darwin::vpm_proc::snapshot_processes();
            procs.sort_by_key(|p| p.pid);
            if let Some(ref f) = filter_lc {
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
                        format!(
                            "{{\"pid\":{},\"ppid\":{},\"name\":\"{esc_name}\",\"exe\":\"{esc_exe}\"}}",
                            p.pid, p.ppid
                        )
                    })
                    .collect();
                return (true, format!("{{\"processes\":[{}]}}\n", items.join(",")));
            }
            let mut out = String::new();
            for p in &procs {
                let base = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                out.push_str(&format!(
                    "{:>5} {:>5} {} ({})\n",
                    p.pid, p.ppid, base, p.executable
                ));
            }
            if out.is_empty() {
                out.push_str("(no matching processes)\n");
            }
            (true, out)
        }
        ProbeCmd::Rm { args: extra } => {
            let cmdline = std::iter::once("rm")
                .chain(extra.iter().map(|s| s.as_str()))
                .map(probe_shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            let (rc, out) = probe_exec_native(0, &cmdline);
            st.last_status = rc;
            (true, out)
        }
        ProbeCmd::Clear { args: extra } => {
            let cmdline = std::iter::once("clear")
                .chain(extra.iter().map(|s| s.as_str()))
                .map(probe_shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            let (rc, out) = probe_exec_native(0, &cmdline);
            st.last_status = rc;
            (true, out)
        }
        ProbeCmd::List { target, json } => {
            let pid = match target {
                Some(ref spec) => match probe_resolve_target(spec) {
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
            (true, out)
        }
        ProbeCmd::Log { follow, args: extra } => {
            let base_cmd = std::iter::once("log")
                .chain(extra.iter().map(|s| s.as_str()))
                .map(probe_shell_quote)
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
                        let (_, chunk) =
                            probe_exec_native(0, &format!("{base_cmd} --since {last_seq}"));
                        combined.push_str(&chunk);
                        last_seq = cur;
                    }
                }
            }
            (true, combined)
        }
        ProbeCmd::External(mut forwarded) => {
            let sub = forwarded.first().map(|s| s.as_str()).unwrap_or("");
            let Some(target_spec) = forwarded.get(1) else {
                st.last_status = 1;
                return (
                    true,
                    format!("usage: probe {sub} <target> ...\n(run `probe help` for examples)\n"),
                );
            };
            let pid = match probe_resolve_target(target_spec) {
                Ok(p) => p,
                Err(e) => {
                    st.last_status = 1;
                    return (true, e);
                }
            };

            // Expand `cache+0xoff` for sym/dump/watch/unwatch using the live shared cache base.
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
    }
}

#[derive(Parser)]
#[command(name = "flight", disable_version_flag = true)]
struct FlightCli {
    /// Process PID or name.
    pid: String,
    /// Maximum number of entries to display.
    #[arg(short = 'n', default_value_t = 64)]
    max_entries: usize,
}

pub(super) fn cmd_flight(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<FlightCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let target_pid = match probe_resolve_target(&cli.pid) {
        Ok(p) => p,
        Err(_) => match cli.pid.parse::<u32>() {
            Ok(p) => p,
            Err(_) => {
                st.last_status = 1;
                return (true, format!("flight: invalid pid '{}'\n", cli.pid));
            }
        },
    };
    (true, crate::darwin::flight::format_pid(target_pid, cli.max_entries))
}

#[derive(Parser)]
#[command(name = "trace", disable_version_flag = true)]
struct TraceCli {
    /// Trace control arguments forwarded to `trace_ctl`.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    args: Vec<String>,
}

pub(super) fn cmd_trace(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<TraceCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    match crate::darwin::trace_ctl::handle_command(&cli.args) {
        Ok(out) => (true, out),
        Err(err) => {
            st.last_status = 1;
            (true, err)
        }
    }
}

#[derive(Parser)]
#[command(disable_version_flag = true)]
struct VmmapCli {}

pub(super) fn cmd_vmmap(cmd: &str, st: &mut ShellState) -> (bool, String) {
    if let Err(msg) = parse_clap::<VmmapCli>(&[cmd.to_string()], st) {
        return (true, msg);
    }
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

#[derive(Parser)]
#[command(name = "top", disable_version_flag = true)]
struct TopCli {
    /// Number of samples to display (accepted for compatibility).
    #[arg(short = 'l')]
    #[allow(dead_code)]
    samples: Option<usize>,
}

pub(super) fn cmd_top(st: &ShellState) -> (bool, String) {
    if let Err(err) = TopCli::try_parse_from(["top"]) {
        return (true, err.to_string());
    }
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
