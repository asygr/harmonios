use super::diag_cmds::{
    cmd_flight, cmd_free, cmd_log, cmd_peek, cmd_pgrep_pkill, cmd_probe, cmd_sleep, cmd_top,
    cmd_trace, cmd_vm_stat, cmd_vmmap, cmd_wm,
};
use super::shell::{format_darwin_login_time, DarwinFs, ShellState, SHELL_BUILTINS};
use super::sim_cmds::{cmd_input, cmd_open_app, cmd_simctl};
use super::text_cmds::{cmd_cut, cmd_sort, cmd_tr, cmd_uniq};
use std::path::Path;

pub(super) fn run_single_command(args: &[String], stdin_buf: &str, st: &mut ShellState) -> (bool, String) {
    let cmd = args[0].as_str();
    st.last_status = 0;

    match cmd {
        "exit" | "logout" => (false, "logout\n\n[Process completed]\n".to_string()),
        "true" => (true, String::new()),
        "false" => {
            st.last_status = 1;
            (true, String::new())
        }
        "clear" | "reset" => (true, "\x1b[2J\x1b[H".to_string()),
        "help" => (
            true,
            "Standard Darwin/iOS & mobile automation commands:\n  \
             Apps:     open, simctl, xcrun simctl, uiopen\n  \
             Input:    input <tap|doubletap|longpress|swipe|drag|keyevent>\n  \
             Logs:     log <show|stream|stats|erase>\n  \
             Display:  wm <size|density>\n  \
             Process:  ps, pgrep, pkill, kill, killall, top, launchctl, sleep\n  \
             Memory:   free, vm_stat, vmmap, pmap, df\n  \
             System:   sw_vers, uname, sysctl, id, whoami, hostname, date, uptime, stty\n  \
             Files:    ls, cd, pwd, cat, head, tail, grep, wc, sort, uniq, cut, tr,\n  \
                       find, stat, file, hexdump, mkdir, touch, cp, mv, rm, seq,\n  \
                       basename, dirname, echo, printf, env, export, unset, which, history, clear, exit\n"
                .to_string(),
        ),
        "pwd" => (true, format!("{}\n", st.cwd)),
        "whoami" => (true, "mobile\n".to_string()),
        "hostname" => (true, "iPhone\n".to_string()),
        "id" => (
            true,
            "uid=501(mobile) gid=501(mobile) groups=501(mobile),250(_analyticsusers),299(systemusers)\n"
                .to_string(),
        ),
        "sw_vers" => {
            let ver = crate::darwin::sysctl::current_os_version();
            let build = crate::darwin::sysctl::current_os_build();
            if args.iter().any(|a| a == "-productName") {
                (true, "iPhone OS\n".to_string())
            } else if args.iter().any(|a| a == "-productVersion") {
                (true, format!("{ver}\n"))
            } else if args.iter().any(|a| a == "-buildVersion") {
                (true, format!("{build}\n"))
            } else {
                (
                    true,
                    format!(
                        "ProductName:\t\tiPhone OS\nProductVersion:\t\t{ver}\nBuildVersion:\t\t{build}\n"
                    ),
                )
            }
        }
        "uname" => {
            let rel = crate::darwin::sysctl::current_os_release();
            let machine = crate::darwin::sysctl::current_machine();
            let kver = crate::darwin::sysctl::current_kernel_version();
            let flags: String = args[1..]
                .iter()
                .filter(|a| a.starts_with('-'))
                .cloned()
                .collect();
            let out = if flags.contains('a') {
                format!("Darwin iPhone {rel} {kver} {machine}\n")
            } else if flags.contains('m') {
                format!("{machine}\n")
            } else if flags.contains('p') {
                "arm\n".to_string()
            } else if flags.contains('r') {
                format!("{rel}\n")
            } else if flags.contains('n') {
                "iPhone\n".to_string()
            } else {
                "Darwin\n".to_string()
            };
            (true, out)
        }
        "sysctl" => {
            let rel = crate::darwin::sysctl::current_os_release();
            let build = crate::darwin::sysctl::current_os_build();
            let machine = crate::darwin::sysctl::current_machine();
            let board = crate::darwin::sysctl::current_board();
            let table: &[(&str, &str)] = &[
                ("kern.ostype", "Darwin"),
                ("kern.osrelease", rel.as_str()),
                ("kern.osversion", build.as_str()),
                ("kern.hostname", "iPhone"),
                ("hw.machine", machine.as_str()),
                ("hw.model", board.as_str()),
                ("hw.ncpu", "8"),
                ("hw.activecpu", "8"),
                ("hw.pagesize", "16384"),
                ("hw.memsize", "8589934592"),
            ];
            let quiet = args.iter().any(|a| a == "-n");
            let queries: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(|s| s.as_str())
                .collect();
            let mut out = String::new();
            if queries.is_empty() {
                for (k, v) in table {
                    out.push_str(&format!("{k}: {v}\n"));
                }
            } else {
                for q in queries {
                    if let Some((_, v)) = table.iter().find(|(k, _)| *k == q) {
                        if quiet {
                            out.push_str(&format!("{v}\n"));
                        } else {
                            out.push_str(&format!("{q}: {v}\n"));
                        }
                    } else {
                        st.last_status = 1;
                        out.push_str(&format!("sysctl: unknown oid '{q}'\n"));
                    }
                }
            }
            (true, out)
        }
        "stty" => {
            let ws = *st.winsize.lock().unwrap_or_else(|e| e.into_inner());
            if args.get(1).map(|s| s.as_str()) == Some("size") {
                (true, format!("{} {}\n", ws[0], ws[1]))
            } else {
                (
                    true,
                    format!(
                        "speed 38400 baud; {} rows; {} columns;\nlflags: icanon isig iexten echo echoe echok\n",
                        ws[0], ws[1]
                    ),
                )
            }
        }
        "date" => (true, format!("{} UTC 2026\n", format_darwin_login_time())),
        "uptime" => (true, "19:36  up 1 day,  4:12, 1 user, load averages: 1.12 1.05 0.98\n".to_string()),
        "ps" => {
            let show_all = args.iter().skip(1).any(|a| a.contains('a') || a.contains('x') || a.contains('e'));
            let procs = crate::darwin::vpm_proc::snapshot_processes();
            if procs.is_empty() {
                (
                    true,
                    format!(
                        "  PID TTY           TIME CMD\n    1 ??         0:12.40 /sbin/launchd\n   64 ??         0:08.15 /System/Library/CoreServices/SpringBoard.app/SpringBoard\n {:4} {:<8}   0:00.04 -zsh\n",
                        st.pid, st.tty_short
                    ),
                )
            } else {
                let mut out = format!("{:>5} {:>5} {:>4} {:<6} {}\n", "PID", "PPID", "UID", "STAT", "CMD");
                for p in &procs {
                    if p.exited && !show_all {
                        continue;
                    }
                    let stat = if p.exited {
                        format!("Z({})", p.exit_status)
                    } else if p.suspend_count > 0 {
                        "T".to_string()
                    } else {
                        "R".to_string()
                    };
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
        }
        "launchctl" => {
            let sub = args.get(1).map(|s| s.as_str()).unwrap_or("list");
            let filter = args.get(2).map(|s| s.as_str());
            let out = match sub {
                "list" | "services" | "print" => crate::mach_hub::format_services_report(filter),
                "storms" | "absent" => crate::mach_hub::format_storms_report(),
                "ports" | "pending" => {
                    let pid_filter = filter.and_then(|s| s.parse::<u32>().ok());
                    crate::mach_hub::format_ports_report(pid_filter)
                }
                "inbox" | "ipc" => {
                    let pid = filter.and_then(|s| s.parse::<u32>().ok()).unwrap_or(1);
                    let (inbox, kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(pid);
                    format!("PID {pid} inbox={inbox}\nPID {pid} kq={kq}\n")
                }
                "profile" | "backend" | "mode" => {
                    let action = args.get(2).map(|s| s.as_str()).unwrap_or("list");
                    let target = args.get(3).map(|s| s.as_str());
                    match action {
                        "list" | "status" => crate::services::profile::format_profiles_report(target),
                        "rust" | "native" | "reset" | "default" => {
                            let Some(id) = target else {
                                st.last_status = 1;
                                return (true, "usage: launchctl profile <list|rust|native|reset> <id|mach_service|label|all>\n".to_string());
                            };
                            let mode = match action {
                                "rust" => Some(true),
                                "native" => Some(false),
                                _ => None,
                            };
                            match crate::services::profile::set_runtime_override(id, mode) {
                                Ok(msg) => msg,
                                Err(err) => {
                                    st.last_status = 1;
                                    err
                                }
                            }
                        }
                        other => crate::services::profile::format_profiles_report(Some(other)),
                    }
                }
                _ => {
                    st.last_status = 1;
                    "usage: launchctl <list|print|ports|storms|profile> [filter|action]\n".to_string()
                }
            };
            (true, out)
        }
        "log" => cmd_log(args, st),
        "pgrep" => cmd_pgrep_pkill(false, args, st),
        "pkill" => cmd_pgrep_pkill(true, args, st),
        "sleep" => cmd_sleep(args, st),
        "top" => cmd_top(st),
        "free" => cmd_free(args),
        "vm_stat" => cmd_vm_stat(),
        "vmmap" | "pmap" => cmd_vmmap(cmd, st),
        "flight" => cmd_flight(args, st),
        "trace" => cmd_trace(args, st),
        "peek" => cmd_peek(args, st),
        "probe" => cmd_probe(args, st),
        "wm" => cmd_wm(args, st),
        "input" => cmd_input(args, st),
        "open" | "uiopen" => cmd_open_app(cmd, args, st),
        "simctl" => cmd_simctl(&args[1..], st),
        "xcrun" => {
            if args.get(1).map(|s| s.as_str()) == Some("simctl") {
                cmd_simctl(&args[2..], st)
            } else {
                st.last_status = 1;
                (true, "usage: xcrun simctl <list|listapps|launch|terminate|spawn|openurl|get_app_container|status|location> ...\n".to_string())
            }
        }
        "kill" => {
            let mut sig = 15i32;
            let mut target_pid: Option<u32> = None;
            for a in &args[1..] {
                if let Some(rest) = a.strip_prefix('-') {
                    if let Ok(n) = rest.parse::<i32>() {
                        sig = n;
                    } else if rest.eq_ignore_ascii_case("KILL") {
                        sig = 9;
                    } else if rest.eq_ignore_ascii_case("TERM") {
                        sig = 15;
                    }
                } else if let Ok(p) = a.parse::<u32>() {
                    target_pid = Some(p);
                }
            }
            match target_pid {
                Some(pid) => match crate::darwin::vpm_proc::kill_guest_process(pid, sig) {
                    Ok(()) => (true, format!("sent signal {sig} to pid {pid}\n")),
                    Err(e) => {
                        st.last_status = 1;
                        (true, format!("kill: {e}\n"))
                    }
                },
                None => {
                    st.last_status = 1;
                    (true, "usage: kill [-9|-15] <pid>\n".to_string())
                }
            }
        }
        "killall" => {
            let mut sig = 15i32;
            let mut names: Vec<&str> = Vec::new();
            for a in &args[1..] {
                if let Some(rest) = a.strip_prefix('-') {
                    if let Ok(n) = rest.parse::<i32>() {
                        sig = n;
                    } else if rest.eq_ignore_ascii_case("KILL") {
                        sig = 9;
                    }
                } else {
                    names.push(a.as_str());
                }
            }
            if names.is_empty() {
                st.last_status = 1;
                (true, "usage: killall [-9] <name>\n".to_string())
            } else {
                let procs = crate::darwin::vpm_proc::snapshot_processes();
                let mut out = String::new();
                let mut matched = 0usize;
                for p in &procs {
                    if p.exited || p.pid <= 1 {
                        continue;
                    }
                    let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                    if names.iter().any(|n| leaf.eq_ignore_ascii_case(n)) {
                        match crate::darwin::vpm_proc::kill_guest_process(p.pid, sig) {
                            Ok(()) => {
                                matched += 1;
                                out.push_str(&format!("killed {} (pid {})\n", leaf, p.pid));
                            }
                            Err(e) => out.push_str(&format!("killall: {e}\n")),
                        }
                    }
                }
                if matched == 0 {
                    st.last_status = 1;
                    out.push_str(&format!("No matching processes belonging to you were found\n"));
                }
                (true, out)
            }
        }
        "df" => (
            true,
            "Filesystem     Size   Used  Avail Capacity  Mounted on\n/dev/disk0s1s1 256Gi   98Gi  158Gi    39%   /\n/dev/disk0s1s2 256Gi   98Gi  158Gi    39%   /private/var\n"
                .to_string(),
        ),
        "history" => {
            let mut out = String::new();
            for (i, h) in st.history.iter().enumerate() {
                out.push_str(&format!("{:5}  {h}\n", i + 1));
            }
            (true, out)
        }
        "echo" => {
            let no_nl = args.get(1).map(|s| s.as_str()) == Some("-n");
            let start = if no_nl { 2 } else { 1 };
            let mut s = args[start..].join(" ");
            if !no_nl {
                s.push('\n');
            }
            (true, s)
        }
        "printf" => {
            let s = args.get(1).cloned().unwrap_or_default().replace("\\n", "\n").replace("\\t", "\t");
            (true, s)
        }
        "env" => {
            let mut out = String::new();
            for (k, v) in &st.env {
                out.push_str(&format!("{k}={v}\n"));
            }
            (true, out)
        }
        "export" => {
            for arg in &args[1..] {
                if let Some((k, v)) = arg.split_once('=') {
                    st.env.insert(k.to_string(), v.to_string());
                }
            }
            (true, String::new())
        }
        "unset" => {
            for arg in &args[1..] {
                st.env.remove(arg);
            }
            (true, String::new())
        }
        "which" => {
            let mut out = String::new();
            for arg in &args[1..] {
                if matches!(arg.as_str(), "zsh" | "sh") || SHELL_BUILTINS.contains(&arg.as_str()) {
                    out.push_str(&format!("/usr/bin/{arg}\n"));
                } else {
                    st.last_status = 1;
                    out.push_str(&format!("{arg} not found\n"));
                }
            }
            (true, out)
        }
        "basename" => {
            let p = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let name = Path::new(p)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (true, format!("{name}\n"))
        }
        "dirname" => {
            let p = args.get(1).map(|s| s.as_str()).unwrap_or("");
            let parent = Path::new(p)
                .parent()
                .map(|n| n.display().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| ".".to_string());
            (true, format!("{parent}\n"))
        }
        "seq" => {
            let nums: Vec<i64> = args[1..].iter().filter_map(|s| s.parse().ok()).collect();
            let (start, end) = match nums.as_slice() {
                [n] => (1, *n),
                [a, b] => (*a, *b),
                _ => (1, 0),
            };
            let mut out = String::new();
            for v in start..=end.min(start + 10_000) {
                out.push_str(&format!("{v}\n"));
            }
            (true, out)
        }
        "cd" => {
            let raw = args.get(1).map(|s| s.as_str()).unwrap_or("~");
            let vpath = DarwinFs::normalize_virtual(&st.cwd, raw, &st.home);
            if st.fs.is_virtual_dir(&vpath) {
                st.cwd = vpath.clone();
                st.env.insert("PWD".into(), vpath);
                (true, String::new())
            } else {
                st.last_status = 1;
                (true, format!("cd: no such file or directory: {raw}\n"))
            }
        }
        "ls" => {
            let mut long = false;
            let mut all = false;
            let mut human = false;
            let mut targets = Vec::new();
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    if a.contains('l') {
                        long = true;
                    }
                    if a.contains('a') {
                        all = true;
                    }
                    if a.contains('h') {
                        human = true;
                    }
                } else if !a.starts_with("--") {
                    targets.push(a.as_str());
                }
            }
            let target = targets.first().copied().unwrap_or(".");
            let vpath = DarwinFs::normalize_virtual(&st.cwd, target, &st.home);
            match st.fs.list_virtual_dir(&vpath) {
                Ok(entries) => {
                    let mut out = String::new();
                    for (name, is_dir, len) in entries {
                        if !all && name.starts_with('.') {
                            continue;
                        }
                        if long {
                            let mode = if is_dir { "drwxr-xr-x" } else { "-rw-r--r--" };
                            let size_str = if human && len >= 1024 * 1024 {
                                format!("{:>5.1}M", len as f64 / (1024.0 * 1024.0))
                            } else if human && len >= 1024 {
                                format!("{:>5.1}K", len as f64 / 1024.0)
                            } else {
                                format!("{:>6}", len)
                            };
                            if is_dir {
                                out.push_str(&format!(
                                    "{mode}  1 mobile  staff {size_str} Dec  8 19:36 \x1b[1;34m{name}\x1b[0m\n"
                                ));
                            } else {
                                out.push_str(&format!(
                                    "{mode}  1 mobile  staff {size_str} Dec  8 19:36 {name}\n"
                                ));
                            }
                        } else if is_dir {
                            out.push_str(&format!("\x1b[1;34m{name}\x1b[0m  "));
                        } else {
                            out.push_str(&format!("{name}  "));
                        }
                    }
                    if !long && !out.is_empty() {
                        out.push('\n');
                    }
                    (true, out)
                }
                Err(e) => {
                    st.last_status = 1;
                    (true, format!("ls: {e}\n"))
                }
            }
        }
        "base64" => {
            // Binary-safe export for debugging: base64 <file> [offset] [len]
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: base64 <file> [offset] [len]\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                Some(bytes) => {
                    let off = args.get(2).and_then(|v| v.parse::<usize>().ok()).unwrap_or(0).min(bytes.len());
                    let len = args.get(3).and_then(|v| v.parse::<usize>().ok()).unwrap_or(bytes.len() - off).min(bytes.len() - off);
                    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
                    let data = &bytes[off..off + len];
                    let mut out = String::with_capacity(len / 3 * 4 + 8);
                    for c in data.chunks(3) {
                        let n = (u32::from(c[0]) << 16)
                            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
                            | u32::from(*c.get(2).unwrap_or(&0));
                        out.push(T[(n >> 18) as usize & 63] as char);
                        out.push(T[(n >> 12) as usize & 63] as char);
                        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
                        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
                    }
                    out.push('\n');
                    (true, out)
                }
                None => {
                    st.last_status = 1;
                    (true, format!("base64: {a}: No such file or directory\n"))
                }
            }
        }
        "cat" => {
            if args.len() == 1 {
                return (true, stdin_buf.to_string());
            }
            let mut out = String::new();
            for a in &args[1..] {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(bytes) => {
                        let s = String::from_utf8_lossy(&bytes);
                        out.push_str(&s);
                        if !s.ends_with('\n') {
                            out.push('\n');
                        }
                    }
                    None => {
                        st.last_status = 1;
                        out.push_str(&format!("cat: {a}: No such file or directory\n"));
                    }
                }
            }
            (true, out)
        }
        "head" | "tail" => {
            let mut n = 10usize;
            let mut file_arg = None;
            let mut i = 1;
            while i < args.len() {
                if args[i] == "-n" && i + 1 < args.len() {
                    n = args[i + 1].parse().unwrap_or(10);
                    i += 2;
                } else if let Some(rest) = args[i].strip_prefix('-') {
                    if let Ok(v) = rest.parse::<usize>() {
                        n = v;
                    }
                    i += 1;
                } else {
                    file_arg = Some(args[i].as_str());
                    i += 1;
                }
            }
            let content = if let Some(f) = file_arg {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 1;
                        return (true, format!("{cmd}: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let lines: Vec<&str> = content.lines().collect();
            let slice = if cmd == "head" {
                &lines[..n.min(lines.len())]
            } else {
                &lines[lines.len().saturating_sub(n)..]
            };
            let mut out = slice.join("\n");
            if !out.is_empty() {
                out.push('\n');
            }
            (true, out)
        }
        "grep" => {
            let mut ignore_case = false;
            let mut invert = false;
            let mut count_only = false;
            let mut quiet = false;
            let mut line_numbers = false;
            let mut positional: Vec<&str> = Vec::new();
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    for ch in a[1..].chars() {
                        match ch {
                            'i' => ignore_case = true,
                            'v' => invert = true,
                            'c' => count_only = true,
                            'q' => quiet = true,
                            'n' => line_numbers = true,
                            _ => {}
                        }
                    }
                } else {
                    positional.push(a.as_str());
                }
            }
            let Some(&pattern) = positional.first() else {
                st.last_status = 2;
                return (true, "usage: grep [-ivcqn] pattern [file]\n".to_string());
            };
            let content = if let Some(&f) = positional.get(1) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 2;
                        return (true, format!("grep: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let pat_lc = pattern.to_ascii_lowercase();
            let mut out = String::new();
            let mut hits = 0usize;
            for (idx, ln) in content.lines().enumerate() {
                let matched = if ignore_case {
                    ln.to_ascii_lowercase().contains(&pat_lc)
                } else {
                    ln.contains(pattern)
                };
                if matched ^ invert {
                    hits += 1;
                    if !quiet && !count_only {
                        if line_numbers {
                            out.push_str(&format!("{}:{ln}\n", idx + 1));
                        } else {
                            out.push_str(ln);
                            out.push('\n');
                        }
                    }
                }
            }
            if hits == 0 {
                st.last_status = 1;
            }
            if quiet {
                (true, String::new())
            } else if count_only {
                (true, format!("{hits}\n"))
            } else {
                (true, out)
            }
        }
        "wc" => {
            let mut show_l = false;
            let mut show_w = false;
            let mut show_c = false;
            let mut file_arg: Option<&str> = None;
            for a in &args[1..] {
                if a.starts_with('-') && a.len() > 1 && !a.starts_with("--") {
                    for ch in a[1..].chars() {
                        match ch {
                            'l' => show_l = true,
                            'w' => show_w = true,
                            'c' => show_c = true,
                            _ => {}
                        }
                    }
                } else {
                    file_arg = Some(a.as_str());
                }
            }
            let content = if let Some(f) = file_arg {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, f, &st.home);
                match st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) {
                    Some(b) => String::from_utf8_lossy(&b).into_owned(),
                    None => {
                        st.last_status = 1;
                        return (true, format!("wc: {f}: No such file or directory\n"));
                    }
                }
            } else {
                stdin_buf.to_string()
            };
            let lines = content.lines().count();
            let words = content.split_whitespace().count();
            let bytes = content.len();
            if !show_l && !show_w && !show_c {
                (true, format!("{lines:8}{words:8}{bytes:8}\n"))
            } else {
                let mut parts = Vec::new();
                if show_l {
                    parts.push(lines.to_string());
                }
                if show_w {
                    parts.push(words.to_string());
                }
                if show_c {
                    parts.push(bytes.to_string());
                }
                (true, format!("{}\n", parts.join(" ")))
            }
        }
        "sort" => cmd_sort(args, stdin_buf, st),
        "uniq" => cmd_uniq(args, stdin_buf, st),
        "cut" => cmd_cut(args, stdin_buf, st),
        "tr" => cmd_tr(args, stdin_buf, st),
        "mkdir" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let rel = vpath
                    .strip_prefix("/var/mobile/")
                    .unwrap_or(vpath.trim_start_matches('/'));
                let host = st.fs.data_root.join(rel);
                if let Err(e) = std::fs::create_dir_all(&host) {
                    st.last_status = 1;
                    return (true, format!("mkdir: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "touch" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let rel = vpath
                    .strip_prefix("/var/mobile/")
                    .unwrap_or(vpath.trim_start_matches('/'));
                let host = st.fs.data_root.join(rel);
                if let Err(e) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&host)
                {
                    st.last_status = 1;
                    return (true, format!("touch: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "rm" => {
            for a in args[1..].iter().filter(|a| !a.starts_with('-')) {
                let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
                let Some(host) = st.fs.to_host(&vpath) else {
                    st.last_status = 1;
                    return (true, format!("rm: {a}: No such file or directory\n"));
                };
                let res = if host.is_dir() {
                    std::fs::remove_dir_all(&host)
                } else {
                    std::fs::remove_file(&host)
                };
                if let Err(e) = res {
                    st.last_status = 1;
                    return (true, format!("rm: {a}: {e}\n"));
                }
            }
            (true, String::new())
        }
        "cp" | "mv" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with('-'))
                .map(|s| s.as_str())
                .collect();
            if pos.len() < 2 {
                st.last_status = 1;
                return (true, format!("usage: {cmd} source target\n"));
            }
            let src_v = DarwinFs::normalize_virtual(&st.cwd, pos[0], &st.home);
            let dst_v = DarwinFs::normalize_virtual(&st.cwd, pos[1], &st.home);
            let Some(src_h) = st.fs.to_host(&src_v) else {
                st.last_status = 1;
                return (true, format!("{cmd}: {}: No such file or directory\n", pos[0]));
            };
            let dst_rel = dst_v
                .strip_prefix("/var/mobile/")
                .unwrap_or(dst_v.trim_start_matches('/'));
            let dst_h = st.fs.data_root.join(dst_rel);
            let res = if cmd == "cp" {
                std::fs::copy(&src_h, &dst_h).map(|_| ())
            } else {
                std::fs::rename(&src_h, &dst_h)
            };
            if let Err(e) = res {
                st.last_status = 1;
                return (true, format!("{cmd}: {e}\n"));
            }
            (true, String::new())
        }
        "stat" => {
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: stat file\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            match st.fs.to_host(&vpath).and_then(|p| std::fs::metadata(p).ok()) {
                Some(m) => (
                    true,
                    format!(
                        "  File: {vpath}\n  Size: {}\tType: {}\n",
                        m.len(),
                        if m.is_dir() { "directory" } else { "regular file" }
                    ),
                ),
                None => {
                    st.last_status = 1;
                    (true, format!("stat: {a}: No such file or directory\n"))
                }
            }
        }
        "file" => {
            let Some(a) = args.get(1) else {
                st.last_status = 1;
                return (true, "usage: file path\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            let Some(host) = st.fs.to_host(&vpath) else {
                st.last_status = 1;
                return (true, format!("{a}: cannot open (No such file or directory)\n"));
            };
            if host.is_dir() {
                return (true, format!("{a}: directory\n"));
            }
            let bytes = std::fs::read(&host).unwrap_or_default();
            let kind = if bytes.starts_with(&[0xcf, 0xfa, 0xed, 0xfe]) {
                "Mach-O 64-bit arm64"
            } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                "PNG image data"
            } else if bytes.starts_with(b"bplist00") {
                "Apple binary property list"
            } else if bytes.starts_with(b"ttcf") || bytes.starts_with(&[0, 1, 0, 0]) {
                "TrueType font data"
            } else if bytes.iter().all(|&b| b.is_ascii()) {
                "ASCII text"
            } else {
                "data"
            };
            (true, format!("{a}: {kind}\n"))
        }
        "hexdump" => {
            let Some(a) = args.iter().skip(1).find(|a| !a.starts_with('-')) else {
                st.last_status = 1;
                return (true, "usage: hexdump file\n".to_string());
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, a, &st.home);
            let Some(bytes) = st.fs.to_host(&vpath).and_then(|p| std::fs::read(p).ok()) else {
                st.last_status = 1;
                return (true, format!("hexdump: {a}: No such file or directory\n"));
            };
            let mut out = String::new();
            for (row, chunk) in bytes.iter().take(256).collect::<Vec<_>>().chunks(16).enumerate() {
                out.push_str(&format!("{:08x}  ", row * 16));
                for (i, &&b) in chunk.iter().enumerate() {
                    out.push_str(&format!("{b:02x} "));
                    if i == 7 {
                        out.push(' ');
                    }
                }
                out.push('\n');
            }
            (true, out)
        }
        "find" => {
            let root_arg = args.get(1).map(|s| s.as_str()).unwrap_or(".");
            let vroot = DarwinFs::normalize_virtual(&st.cwd, root_arg, &st.home);
            let mut out = String::new();
            let mut stack = vec![(vroot, 0usize)];
            let mut limit = 200usize;
            while let Some((cur, depth)) = stack.pop() {
                out.push_str(&format!("{cur}\n"));
                limit = limit.saturating_sub(1);
                if limit == 0 || depth >= 3 {
                    continue;
                }
                if let Ok(entries) = st.fs.list_virtual_dir(&cur) {
                    for (name, is_dir, _) in entries.into_iter().rev() {
                        let child = if cur == "/" {
                            format!("/{name}")
                        } else {
                            format!("{cur}/{name}")
                        };
                        if is_dir {
                            stack.push((child, depth + 1));
                        } else if limit > 0 {
                            out.push_str(&format!("{child}\n"));
                            limit = limit.saturating_sub(1);
                        }
                    }
                }
            }
            (true, out)
        }
        other => {
            // Optional fallback to host /system/bin/sh for commands outside built-ins
            let shell_bin = if Path::new("/system/bin/sh").is_file() {
                "/system/bin/sh"
            } else {
                "/bin/sh"
            };
            let host_cwd = st.fs.to_host(&st.cwd).unwrap_or_else(|| st.fs.data_root.clone());
            match std::process::Command::new(shell_bin)
                .arg("-c")
                .arg(args.join(" "))
                .current_dir(host_cwd)
                .output()
            {
                Ok(out) => {
                    st.last_status = out.status.code().unwrap_or(1);
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    combined.push_str(&String::from_utf8_lossy(&out.stderr));
                    (true, combined)
                }
                Err(_) => {
                    st.last_status = 127;
                    (true, format!("zsh: command not found: {other}\n"))
                }
            }
        }
    }
}

