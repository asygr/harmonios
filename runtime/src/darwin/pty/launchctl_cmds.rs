//! Comprehensive Darwin `launchctl` command built with `clap`.
//!
//! Backs domain/service queries, port resolution, signaling, and hostinfo directly
//! with `MachHub` and `VpmKernel`, while tracking runtime-mutable launchd metadata
//! (disabled overrides, domain env vars, resource limits, debug configs, submitted
//! jobs, and persistent-in-session config parameters) in an in-memory `LaunchdState`.

use super::builtins::run_single_command;
use super::parse_clap;
use super::shell::{DarwinFs, ShellState};
use clap::{Parser, Subcommand};
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

#[derive(Parser)]
#[command(
    name = "launchctl",
    about = "Interfaces with launchd (Harmonios virtual Darwin bootstrapper)",
    disable_version_flag = true,
    override_usage = "launchctl <subcommand> ... | help [subcommand]",
    after_help = "Target specifier forms:\n  system/[service-name]\n  user/<uid>/[service-name]\n  gui/<uid>/[service-name]\n  session/<asid>/[service-name]\n  pid/<pid>/[service-name]"
)]
struct LaunchctlCli {
    #[command(subcommand)]
    command: Option<LaunchctlCmd>,
}

#[derive(Subcommand)]
enum LaunchctlCmd {
    /// Bootstraps a domain or a service into a domain.
    Bootstrap {
        domain_target: String,
        #[arg(required = true)]
        service_paths: Vec<String>,
    },
    /// Tears down a domain or removes a service from a domain.
    Bootout {
        target: String,
        service_paths: Vec<String>,
    },
    /// Enables an existing service.
    Enable { service_target: String },
    /// Disables an existing service.
    Disable { service_target: String },
    /// Forces an existing service to start.
    Kickstart {
        /// Kill the running instance before restarting.
        #[arg(short = 'k')]
        kill: bool,
        /// Print the PID of the service.
        #[arg(short = 'p')]
        print_pid: bool,
        service_target: String,
    },
    /// Attach the system's debugger to a service.
    Attach {
        #[arg(short = 'k')]
        kill: bool,
        #[arg(short = 's')]
        start: bool,
        #[arg(short = 'x')]
        exclusive: bool,
        service_target: String,
    },
    /// Configures the next invocation of a service for debugging.
    Debug {
        service_target: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        flags: Vec<String>,
    },
    /// Sends a signal to the service instance.
    Kill {
        signal: String,
        service_target: String,
    },
    /// Prints the reason a service is running.
    Blame { service_target: String },
    /// Prints a description of a domain or service.
    Print { target: Option<String> },
    /// Prints information about the service cache.
    PrintCache,
    /// Prints which services are disabled.
    PrintDisabled {
        #[arg(default_value = "system")]
        domain_target: String,
    },
    /// Prints service identifier given an xpc event token.
    PrintToken { token: String },
    /// Prints a property list embedded in a binary (targets Info.plist by default).
    Plist {
        #[arg(required = true)]
        args: Vec<String>,
    },
    /// Prints port information about a process.
    Procinfo { pid: u32 },
    /// Prints port information about the host.
    Hostinfo,
    /// Resolves a port name from a process to an endpoint in launchd.
    Resolveport { owner_pid: u32, port_name: String },
    /// Reads or modifies launchd's resource limits.
    Limit {
        resource: Option<String>,
        soft: Option<String>,
        hard: Option<String>,
    },
    /// Runs the specified analysis tool against launchd in a non-reentrant manner.
    Examine {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Modifies persistent configuration parameters for launchd domains.
    Config {
        domain: String,
        parameter: String,
        value: Option<String>,
    },
    /// Dumps launchd state to stdout.
    Dumpstate,
    /// Dumps launchd XPC string caches to stdout.
    DumpXsc,
    /// Dumps the jetsam properties category for all services.
    Dumpjpcategory,
    /// Initiates a system reboot of the specified type.
    Reboot {
        #[arg(default_value = "system")]
        kind: String,
    },
    /// Brings the system up from single-user mode with a console shell.
    Bootshell,
    /// Legacy: bootstraps a service or directory of services.
    Load {
        #[arg(short = 'w')]
        write: bool,
        #[arg(short = 'F')]
        force: bool,
        #[arg(short = 'S')]
        session: Option<String>,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Legacy: unloads a service or directory of services.
    Unload {
        #[arg(short = 'w')]
        write: bool,
        #[arg(short = 'S')]
        session: Option<String>,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Unloads the specified service name.
    Remove { label: String },
    /// Lists information about services.
    List { service_name: Option<String> },
    /// Starts the specified service.
    Start { label: String },
    /// Stops the specified service if it is running.
    Stop { label: String },
    /// Sets the specified environment variable for all services within the domain.
    Setenv { key: String, value: String },
    /// Unsets the specified environment variables for all services within the domain.
    Unsetenv {
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Gets the value of an environment variable from within launchd.
    Getenv { key: String },
    /// Execute a program in another process' bootstrap context.
    Bsexec {
        pid: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Execute a program in the bootstrap context of a given user.
    Asuser {
        uid: String,
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Reloads the active trial factors.
    ReloadAtf,
    /// Submit a basic job from the command line.
    Submit {
        #[arg(short = 'l', required = true)]
        label: String,
        #[arg(short = 'p')]
        program: Option<String>,
        #[arg(short = 'o')]
        stdout: Option<String>,
        #[arg(short = 'e')]
        stderr: Option<String>,
        #[arg(last = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },
    /// Prints the PID of the launchd controlling the session.
    Managerpid,
    /// Prints the UID of the current launchd session.
    Manageruid,
    /// Prints the name of the current launchd session.
    Managername,
    /// Prints a description of an error.
    Error {
        #[arg(allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Prints the launchd variant.
    Variant,
    /// Prints the launchd version.
    Version,

    // Harmonios diagnostic extensions (preserved for compatibility).
    /// Prints the MachHub service table.
    Services { filter: Option<String> },
    /// Prints absent-service lookup storms.
    #[command(alias = "absent")]
    Storms,
    /// Prints MachHub port counts or per-PID ports.
    #[command(alias = "pending")]
    Ports { pid: Option<u32> },
    /// Prints MachHub inbox/kqueue state for a PID.
    #[command(alias = "ipc")]
    Inbox {
        #[arg(default_value_t = 1)]
        pid: u32,
    },
    /// Views or toggles native vs Rust service overrides.
    #[command(aliases = ["backend", "mode"])]
    Profile {
        #[arg(default_value = "list")]
        action: String,
        target: Option<String>,
    },
}

#[derive(Clone, Debug)]
struct JobRecord {
    label: String,
    domain: String,
    program: Option<String>,
    args: Vec<String>,
    plist_path: Option<String>,
    last_pid: Option<u32>,
    blame: String,
    debug_flags: Vec<String>,
}

struct LaunchdState {
    disabled: BTreeMap<String, BTreeMap<String, bool>>,
    env: BTreeMap<String, String>,
    limits: BTreeMap<String, (String, String)>,
    config: BTreeMap<String, BTreeMap<String, String>>,
    jobs: BTreeMap<String, JobRecord>,
    event_tokens: BTreeMap<String, String>,
}

impl LaunchdState {
    fn new() -> Self {
        let mut limits = BTreeMap::new();
        limits.insert("cpu".into(), ("unlimited".into(), "unlimited".into()));
        limits.insert("filesize".into(), ("unlimited".into(), "unlimited".into()));
        limits.insert("data".into(), ("unlimited".into(), "unlimited".into()));
        limits.insert("stack".into(), ("8388608".into(), "67104768".into()));
        limits.insert("core".into(), ("0".into(), "unlimited".into()));
        limits.insert("rss".into(), ("unlimited".into(), "unlimited".into()));
        limits.insert("memlock".into(), ("unlimited".into(), "unlimited".into()));
        limits.insert("maxproc".into(), ("2666".into(), "4000".into()));
        limits.insert("maxfiles".into(), ("256".into(), "unlimited".into()));

        let mut env = BTreeMap::new();
        env.insert("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into());

        Self {
            disabled: BTreeMap::new(),
            env,
            limits,
            config: BTreeMap::new(),
            jobs: BTreeMap::new(),
            event_tokens: BTreeMap::new(),
        }
    }
}

fn state() -> &'static Mutex<LaunchdState> {
    static STATE: OnceLock<Mutex<LaunchdState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(LaunchdState::new()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TargetSpec {
    domain: String,
    service: Option<String>,
    pid: Option<u32>,
}

fn parse_target(raw: &str) -> TargetSpec {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed == "system" {
        return TargetSpec {
            domain: "system".into(),
            service: None,
            pid: None,
        };
    }
    if let Some(rest) = trimmed.strip_prefix("system/") {
        return TargetSpec {
            domain: "system".into(),
            service: (!rest.is_empty()).then(|| rest.to_string()),
            pid: None,
        };
    }
    for prefix in ["user/", "gui/", "session/"] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let mut parts = rest.splitn(2, '/');
            let id = parts.next().unwrap_or("");
            let svc = parts
                .next()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            return TargetSpec {
                domain: format!("{prefix}{id}"),
                service: svc,
                pid: None,
            };
        }
    }
    if let Some(rest) = trimmed.strip_prefix("pid/") {
        let mut parts = rest.splitn(2, '/');
        let pid_str = parts.next().unwrap_or("");
        let pid = pid_str.parse::<u32>().ok();
        let svc = parts
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        return TargetSpec {
            domain: format!("pid/{pid_str}"),
            service: svc,
            pid,
        };
    }
    TargetSpec {
        domain: "system".into(),
        service: (!trimmed.is_empty()).then(|| trimmed.to_string()),
        pid: None,
    }
}

fn parse_signal(raw: &str) -> Option<i32> {
    if let Ok(n) = raw.parse::<i32>() {
        return (1..=31).contains(&n).then_some(n);
    }
    let up = raw.to_ascii_uppercase();
    let name = up.strip_prefix("SIG").unwrap_or(&up);
    match name {
        "HUP" => Some(1),
        "INT" => Some(2),
        "QUIT" => Some(3),
        "ILL" => Some(4),
        "TRAP" => Some(5),
        "ABRT" => Some(6),
        "EMT" => Some(7),
        "FPE" => Some(8),
        "KILL" => Some(9),
        "BUS" => Some(10),
        "SEGV" => Some(11),
        "SYS" => Some(12),
        "PIPE" => Some(13),
        "ALRM" => Some(14),
        "TERM" => Some(15),
        "URG" => Some(16),
        "STOP" => Some(17),
        "TSTP" => Some(18),
        "CONT" => Some(19),
        "CHLD" => Some(20),
        "TTIN" => Some(21),
        "TTOU" => Some(22),
        "IO" => Some(23),
        "XCPU" => Some(24),
        "XFSZ" => Some(25),
        "VTALRM" => Some(26),
        "PROF" => Some(27),
        "WINCH" => Some(28),
        "INFO" => Some(29),
        "USR1" => Some(30),
        "USR2" => Some(31),
        _ => None,
    }
}

fn parse_port_num(raw: &str) -> Option<u32> {
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16).ok()
    } else {
        s.parse::<u32>().ok()
    }
}

fn resolve_target_pid(spec: &TargetSpec) -> Option<u32> {
    if let Some(pid) = spec.pid {
        if spec.service.is_none() {
            return crate::darwin::vpm_proc::pid_exists(pid).then_some(pid);
        }
    }
    let svc = spec.service.as_deref()?;
    if let Some(pid) = crate::mach_hub::resolve_service_pid(svc) {
        return Some(pid);
    }
    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = guard.jobs.get(svc) {
        if let Some(pid) = job.last_pid {
            if crate::darwin::vpm_proc::pid_exists(pid) {
                return Some(pid);
            }
        }
    }
    None
}

fn error_description(code: i32) -> &'static str {
    match code {
        0 => "0: (no error)",
        1 => "1: Operation not permitted",
        2 => "2: No such file or directory",
        3 => "3: No such process",
        4 => "4: Interrupted system call",
        5 => "5: Input/output error",
        9 => "9: Bad file descriptor",
        11 => "11: Resource deadlock avoided",
        12 => "12: Cannot allocate memory",
        13 => "13: Permission denied",
        16 => "16: Resource busy",
        17 => "17: File exists",
        19 => "19: Operation not supported by device",
        22 => "22: Invalid argument",
        24 => "24: Too many open files",
        35 => "35: Resource temporarily unavailable",
        45 => "45: Operation not supported",
        60 => "60: Operation timed out",
        61 => "61: Connection refused",
        78 => "78: Function not implemented",
        107 => "107: Malformed bundle",
        108 => "108: Invalid property list",
        109 => "109: Invalid or missing Program/ProgramArguments",
        110 => "110: Could not find or verify service",
        111 => "111: Domain is currently booting",
        112 => "112: Service cannot be loaded in requested session",
        113 => "113: Could not find specified service",
        114 => "114: Service is not in the specified state",
        115 => "115: Service is disabled",
        116 => "116: Service has not been launched",
        117 => "117: Service is not running",
        118 => "118: Invalid domain target",
        119 => "119: Input/output error reading plist",
        120 => "120: Unspecified service error",
        121 => "121: Operation not permitted in current context",
        122 => "122: Service is already loaded",
        123 => "123: Service cannot load in requested session",
        125 => "125: Domain does not support specified action",
        126 => "126: Operation not permitted while System Integrity Protection is engaged",
        127 => "127: Path not found",
        128 => "128: Executable missing or invalid",
        129 => "129: Service exited with abnormal code",
        130 => "130: Service is being torn down",
        131 => "131: Invalid or malformed request",
        132 => "132: Service cannot be loaded due to constraints",
        133 => "133: Service already bootstrapped",
        134 => "134: Service cannot be loaded",
        135 => "135: Request timed out",
        136 => "136: Service failed to check in",
        137 => "137: Domain does not exist",
        138 => "138: Service was not enabled",
        139 => "139: Service has invalid label",
        140 => "140: Service cannot be unloaded",
        141 => "141: Service is not allowed to run",
        142 => "142: Invalid path",
        143 => "143: Service terminated by signal",
        144 => "144: Bootout in progress",
        145 => "145: Failed to create domain",
        146 => "146: Service could not be started",
        147 => "147: Operation requires root privileges",
        148 => "148: Launchd subsystem error",
        149 => "149: Invalid service target",
        150 => "150: Operation not permitted while System Integrity Protection is engaged",
        151 => "151: Unrecognized Mach-O file",
        152 => "152: Missing entitlement",
        153 => "153: Service disabled by system policy",
        154 => "154: Invalid XPC event token",
        155 => "155: Invalid endpoint",
        156 => "156: Process does not exist",
        157 => "157: Job failed to exec",
        _ => "Unknown error",
    }
}

fn extract_plist_string(xml: &str, key: &str) -> Option<String> {
    let needle = format!("<key>{key}</key>");
    let start = xml.find(&needle)? + needle.len();
    let rest = &xml[start..];
    let s_open = rest.find("<string>")? + "<string>".len();
    let after = &rest[s_open..];
    let s_close = after.find("</string>")?;
    Some(after[..s_close].trim().to_string())
}

fn extract_plist_args(xml: &str) -> Vec<String> {
    let needle = "<key>ProgramArguments</key>";
    let Some(start) = xml.find(needle) else {
        return Vec::new();
    };
    let rest = &xml[start + needle.len()..];
    let Some(a_open) = rest.find("<array>") else {
        return Vec::new();
    };
    let body = &rest[a_open + "<array>".len()..];
    let Some(a_close) = body.find("</array>") else {
        return Vec::new();
    };
    let mut slice = &body[..a_close];
    let mut out = Vec::new();
    while let Some(so) = slice.find("<string>") {
        let after = &slice[so + "<string>".len()..];
        let Some(sc) = after.find("</string>") else {
            break;
        };
        out.push(after[..sc].trim().to_string());
        slice = &after[sc + "</string>".len()..];
    }
    out
}

fn extract_macho_section(bytes: &[u8], segname: &str, sectname: &str) -> Option<Vec<u8>> {
    if bytes.len() < 32 || &bytes[0..4] != &[0xcf, 0xfa, 0xed, 0xfe] {
        return None;
    }
    let ncmds = u32::from_le_bytes(bytes[16..20].try_into().ok()?) as usize;
    let mut off = 32usize;
    for _ in 0..ncmds {
        if off + 8 > bytes.len() {
            break;
        }
        let cmd = u32::from_le_bytes(bytes[off..off + 4].try_into().ok()?);
        let cmdsize = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().ok()?) as usize;
        if cmdsize < 8 || off + cmdsize > bytes.len() {
            break;
        }
        if cmd == 0x19 && cmdsize >= 72 {
            let nsects = u32::from_le_bytes(bytes[off + 64..off + 68].try_into().ok()?) as usize;
            let mut soff = off + 72;
            for _ in 0..nsects {
                if soff + 80 > off + cmdsize {
                    break;
                }
                let s_name = std::str::from_utf8(&bytes[soff..soff + 16])
                    .unwrap_or("")
                    .trim_end_matches('\0');
                let s_seg = std::str::from_utf8(&bytes[soff + 16..soff + 32])
                    .unwrap_or("")
                    .trim_end_matches('\0');
                if s_seg == segname && s_name == sectname {
                    let size = u64::from_le_bytes(bytes[soff + 40..soff + 48].try_into().ok()?) as usize;
                    let file_off =
                        u32::from_le_bytes(bytes[soff + 48..soff + 52].try_into().ok()?) as usize;
                    if file_off.saturating_add(size) <= bytes.len() {
                        return Some(bytes[file_off..file_off + size].to_vec());
                    }
                }
                soff += 80;
            }
        }
        off += cmdsize;
    }
    None
}

fn read_plist_file(st: &ShellState, raw_path: &str) -> Result<String, String> {
    let vpath = DarwinFs::normalize_virtual(&st.cwd, raw_path, &st.home);
    let host = st
        .fs
        .to_host(&vpath)
        .ok_or_else(|| format!("Could not find file: {raw_path}"))?;
    let bytes = std::fs::read(&host).map_err(|e| format!("{raw_path}: {e}"))?;
    if bytes.starts_with(b"bplist00") {
        return Ok(format!(
            "<binary property list: {} bytes at {vpath}>\n",
            bytes.len()
        ));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn load_job_from_plist(
    st: &ShellState,
    domain: &str,
    raw_path: &str,
) -> Result<(String, Option<u32>), String> {
    let xml = read_plist_file(st, raw_path)?;
    let label = extract_plist_string(&xml, "Label").unwrap_or_else(|| {
        std::path::Path::new(raw_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_path.to_string())
    });
    let prog_args = extract_plist_args(&xml);
    let program = extract_plist_string(&xml, "Program").or_else(|| prog_args.first().cloned());

    let mut spawned_pid = None;
    if let Some(ref exe) = program {
        let argv = if prog_args.is_empty() {
            vec![exe.clone()]
        } else {
            prog_args.clone()
        };
        if let Ok(pid) = crate::darwin::vpm_proc::spawn_direct_guest(exe, argv) {
            spawned_pid = Some(pid);
        }
    }

    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .disabled
        .entry(domain.to_string())
        .or_default()
        .insert(label.clone(), false);
    guard.jobs.insert(
        label.clone(),
        JobRecord {
            label: label.clone(),
            domain: domain.to_string(),
            program,
            args: prog_args,
            plist_path: Some(raw_path.to_string()),
            last_pid: spawned_pid,
            blame: if spawned_pid.is_some() {
                "bootstrapped".into()
            } else {
                "loaded".into()
            },
            debug_flags: Vec::new(),
        },
    );
    Ok((label, spawned_pid))
}

fn remove_service_by_label(label: &str) -> bool {
    let mut found = false;
    if let Some(pid) = crate::mach_hub::resolve_service_pid(label) {
        let _ = crate::darwin::vpm_proc::kill_guest_process(pid, 15);
        found = true;
    }
    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(job) = guard.jobs.remove(label) {
        if let Some(pid) = job.last_pid {
            let _ = crate::darwin::vpm_proc::kill_guest_process(pid, 15);
        }
        found = true;
    }
    found
}

pub(super) fn cmd_launchctl(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<LaunchctlCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let cmd = cli.command.unwrap_or(LaunchctlCmd::List { service_name: None });

    match cmd {
        LaunchctlCmd::List { service_name } => {
            if let Some(target) = service_name {
                if let Some((pid, kind, endpoints)) = crate::mach_hub::lookup_service_info(&target)
                {
                    let mut out = format!("{{\n\t\"Label\" = \"{target}\";\n");
                    if pid > 0 {
                        out.push_str(&format!("\t\"PID\" = {pid};\n"));
                        let exe = crate::darwin::vpm_proc::executable_of(pid);
                        out.push_str(&format!("\t\"Program\" = \"{exe}\";\n"));
                    }
                    out.push_str("\t\"LastExitStatus\" = 0;\n");
                    out.push_str(&format!("\t\"Type\" = \"{kind}\";\n"));
                    out.push_str("\t\"MachServices\" = {\n");
                    for (ep, gid) in endpoints {
                        out.push_str(&format!("\t\t\"{ep}\" = mach-port-object(0x{gid:x});\n"));
                    }
                    out.push_str("\t};\n};\n");
                    return (true, out);
                }
                let list_out = crate::mach_hub::format_launchctl_list(Some(&target));
                if list_out.lines().count() > 1 {
                    return (true, list_out);
                }
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(job) = guard.jobs.get(target.as_str()) {
                    let mut out = format!("{{\n\t\"Label\" = \"{}\";\n", job.label);
                    if let Some(pid) = job.last_pid {
                        out.push_str(&format!("\t\"PID\" = {pid};\n"));
                    }
                    if let Some(ref p) = job.program {
                        out.push_str(&format!("\t\"Program\" = \"{p}\";\n"));
                    }
                    out.push_str("\t\"LastExitStatus\" = 0;\n};\n");
                    return (true, out);
                }
                st.last_status = 113;
                (true, format!("Could not find service \"{target}\" in domain\n"))
            } else {
                (true, crate::mach_hub::format_launchctl_list(None))
            }
        }

        LaunchctlCmd::Print { target } => {
            let Some(raw) = target else {
                return (true, crate::mach_hub::format_services_report(None));
            };
            let spec = parse_target(&raw);
            if let Some(svc) = spec.service.as_deref() {
                if let Some(mut out) = crate::mach_hub::format_launchd_service_print(svc) {
                    let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(job) = guard.jobs.get(svc) {
                        if !job.debug_flags.is_empty() {
                            out.push_str(&format!(
                                "\tdebug flags = {}\n",
                                job.debug_flags.join(" ")
                            ));
                        }
                    }
                    return (true, out);
                }
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                if let Some(job) = guard.jobs.get(svc) {
                    let mut out = format!("{}/{svc} = {{\n", job.domain);
                    out.push_str(&format!(
                        "\tactive count = {}\n",
                        usize::from(job.last_pid.is_some())
                    ));
                    if let Some(ref p) = job.program {
                        out.push_str(&format!("\tprogram = {p}\n"));
                    }
                    if let Some(pid) = job.last_pid {
                        out.push_str(&format!("\tpid = {pid}\n"));
                    }
                    if let Some(ref plist) = job.plist_path {
                        out.push_str(&format!("\tpath = {plist}\n"));
                    }
                    out.push_str(&format!(
                        "\tstate = {}\n",
                        if job.last_pid.is_some() {
                            "running"
                        } else {
                            "waiting"
                        }
                    ));
                    out.push_str("}\n");
                    return (true, out);
                }
                let fallback = crate::mach_hub::format_services_report(Some(svc));
                if fallback.lines().count() > 2 {
                    return (true, fallback);
                }
                st.last_status = 113;
                (
                    true,
                    format!(
                        "Could not find service \"{svc}\" in domain for {}\n",
                        spec.domain
                    ),
                )
            } else if let Some(pid) = spec.pid {
                if !crate::darwin::vpm_proc::pid_exists(pid) {
                    st.last_status = 3;
                    return (true, format!("Could not find domain for pid/{pid}\n"));
                }
                let exe = crate::darwin::vpm_proc::executable_of(pid);
                let mut out =
                    format!("pid/{pid} = {{\n\ttype = pid\n\tpid = {pid}\n\tprogram = {exe}\n}}\n");
                out.push_str(&crate::mach_hub::format_ports_report(Some(pid)));
                (true, out)
            } else {
                let mut out = crate::mach_hub::format_launchd_domain_print(&spec.domain, None);
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                if !guard.env.is_empty() {
                    out.push_str("\tenvironment = {\n");
                    for (k, v) in &guard.env {
                        out.push_str(&format!("\t\t{k} => {v}\n"));
                    }
                    out.push_str("\t}\n");
                }
                (true, out)
            }
        }

        LaunchctlCmd::Bootstrap {
            domain_target,
            service_paths,
        } => {
            let spec = parse_target(&domain_target);
            let mut out = String::new();
            for path in &service_paths {
                match load_job_from_plist(st, &spec.domain, path) {
                    Ok((label, Some(pid))) => {
                        out.push_str(&format!(
                            "Bootstrapped {}/{label} (pid {pid})\n",
                            spec.domain
                        ));
                    }
                    Ok((label, None)) => {
                        out.push_str(&format!("Bootstrapped {}/{label}\n", spec.domain));
                    }
                    Err(e) => {
                        st.last_status = 5;
                        out.push_str(&format!("Bootstrap failed: 5: Input/output error ({e})\n"));
                    }
                }
            }
            (true, out)
        }

        LaunchctlCmd::Bootout {
            target,
            service_paths,
        } => {
            let spec = parse_target(&target);
            let mut out = String::new();
            if !service_paths.is_empty() && spec.service.is_none() {
                for path in &service_paths {
                    let label = read_plist_file(st, path)
                        .ok()
                        .and_then(|xml| extract_plist_string(&xml, "Label"))
                        .unwrap_or_else(|| {
                            std::path::Path::new(path)
                                .file_stem()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_else(|| path.to_string())
                        });
                    remove_service_by_label(&label);
                    out.push_str(&format!("Booted out {}/{label}\n", spec.domain));
                }
                return (true, out);
            }
            if let Some(ref svc) = spec.service {
                if !remove_service_by_label(svc) {
                    st.last_status = 3;
                    return (true, "Boot-out failed: 3: No such process\n".into());
                }
                (true, format!("Booted out {}/{svc}\n", spec.domain))
            } else {
                st.last_status = 125;
                (
                    true,
                    "Boot-out failed: 125: Domain does not support specified action\n".into(),
                )
            }
        }

        LaunchctlCmd::Enable { service_target } => {
            let spec = parse_target(&service_target);
            let Some(svc) = spec.service else {
                st.last_status = 118;
                return (
                    true,
                    "Invalid service target; expected <domain>/<service>\n".into(),
                );
            };
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .disabled
                .entry(spec.domain)
                .or_default()
                .insert(svc, false);
            (true, String::new())
        }

        LaunchctlCmd::Disable { service_target } => {
            let spec = parse_target(&service_target);
            let Some(svc) = spec.service else {
                st.last_status = 118;
                return (
                    true,
                    "Invalid service target; expected <domain>/<service>\n".into(),
                );
            };
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            guard
                .disabled
                .entry(spec.domain)
                .or_default()
                .insert(svc.clone(), true);
            if let Some(job) = guard.jobs.get_mut(&svc) {
                job.blame = "disabled".into();
            }
            (true, String::new())
        }

        LaunchctlCmd::PrintDisabled { domain_target } => {
            let spec = parse_target(&domain_target);
            let guard = state().lock().unwrap_or_else(|e| e.into_inner());
            let mut out = String::from("\ndisabled services = {\n");
            if let Some(map) = guard.disabled.get(&spec.domain) {
                for (label, is_disabled) in map {
                    out.push_str(&format!(
                        "\t\"{label}\" => {}\n",
                        if *is_disabled { "disabled" } else { "enabled" }
                    ));
                }
            }
            out.push_str("}\n");
            (true, out)
        }

        LaunchctlCmd::Kickstart {
            kill,
            print_pid,
            service_target,
        } => {
            let spec = parse_target(&service_target);
            let Some(svc) = spec.service.clone() else {
                st.last_status = 118;
                return (true, "Invalid service target\n".into());
            };
            let existing_pid = resolve_target_pid(&spec);
            if kill {
                if let Some(pid) = existing_pid {
                    let _ = crate::darwin::vpm_proc::kill_guest_process(pid, 9);
                }
            }
            let maybe_prog = {
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .jobs
                    .get(&svc)
                    .and_then(|j| j.program.clone().map(|p| (p, j.args.clone())))
            };
            if let Some((prog, job_args)) = maybe_prog {
                let argv = if job_args.is_empty() {
                    vec![prog.clone()]
                } else {
                    job_args
                };
                match crate::darwin::vpm_proc::spawn_direct_guest(&prog, argv) {
                    Ok(pid) => {
                        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(job) = guard.jobs.get_mut(&svc) {
                            job.last_pid = Some(pid);
                            job.blame = "kickstart".into();
                        }
                        if print_pid {
                            return (true, format!("service spawned with pid: {pid}\n"));
                        }
                        return (
                            true,
                            format!("Kickstarted {}/{svc} (pid {pid})\n", spec.domain),
                        );
                    }
                    Err(e) => {
                        st.last_status = 146;
                        return (true, format!("Could not kickstart service \"{svc}\": {e}\n"));
                    }
                }
            }
            if let Some(pid) = existing_pid {
                if print_pid {
                    return (true, format!("service spawned with pid: {pid}\n"));
                }
                return (
                    true,
                    format!("Service {}/{svc} is running (pid {pid})\n", spec.domain),
                );
            }
            st.last_status = 113;
            (
                true,
                format!(
                    "Could not find service \"{svc}\" in domain for {}\n",
                    spec.domain
                ),
            )
        }

        LaunchctlCmd::Kill {
            signal,
            service_target,
        } => {
            let Some(sig) = parse_signal(&signal) else {
                st.last_status = 22;
                return (true, format!("Unrecognized signal: {signal}\n"));
            };
            let spec = parse_target(&service_target);
            let Some(pid) = resolve_target_pid(&spec) else {
                st.last_status = 113;
                return (true, format!("Could not find service \"{service_target}\"\n"));
            };
            match crate::darwin::vpm_proc::kill_guest_process(pid, sig) {
                Ok(()) => (true, format!("Sent signal {sig} to pid {pid}\n")),
                Err(e) => {
                    st.last_status = 3;
                    (true, format!("kill: {e}\n"))
                }
            }
        }

        LaunchctlCmd::Attach { service_target, .. } => {
            let spec = parse_target(&service_target);
            if let Some(pid) = resolve_target_pid(&spec) {
                st.last_status = 45;
                (
                    true,
                    format!(
                        "Service {service_target} is running (pid {pid}), but debugserver attachment is not available in virtual PTY.\n"
                    ),
                )
            } else {
                st.last_status = 113;
                (true, format!("Could not find service \"{service_target}\"\n"))
            }
        }

        LaunchctlCmd::Debug {
            service_target,
            flags,
        } => {
            let spec = parse_target(&service_target);
            let Some(svc) = spec.service else {
                st.last_status = 118;
                return (true, "Invalid service target\n".into());
            };
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.jobs.entry(svc.clone()).or_insert_with(|| JobRecord {
                label: svc.clone(),
                domain: spec.domain.clone(),
                program: None,
                args: Vec::new(),
                plist_path: None,
                last_pid: None,
                blame: "debug".into(),
                debug_flags: Vec::new(),
            });
            entry.debug_flags = flags;
            (
                true,
                format!("Service configured for next launch: {}/{svc}\n", spec.domain),
            )
        }

        LaunchctlCmd::Blame { service_target } => {
            let spec = parse_target(&service_target);
            let Some(svc) = spec.service else {
                st.last_status = 118;
                return (true, "Invalid service target\n".into());
            };
            {
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .disabled
                    .get(&spec.domain)
                    .and_then(|m| m.get(&svc))
                    .copied()
                    .unwrap_or(false)
                {
                    return (true, "disabled\n".into());
                }
                if let Some(job) = guard.jobs.get(&svc) {
                    return (true, format!("{}\n", job.blame));
                }
            }
            if let Some((pid, kind, _)) = crate::mach_hub::lookup_service_info(&svc) {
                if pid > 0 {
                    (true, format!("ipc (mach) [pid {pid}, {kind}]\n"))
                } else {
                    (true, format!("{kind}\n"))
                }
            } else {
                st.last_status = 113;
                (
                    true,
                    format!(
                        "Could not find service \"{svc}\" in domain for {}\n",
                        spec.domain
                    ),
                )
            }
        }

        LaunchctlCmd::PrintCache => (true, crate::mach_hub::format_launchd_cache_report()),
        LaunchctlCmd::DumpXsc => (true, crate::mach_hub::format_launchd_xsc_report()),

        LaunchctlCmd::PrintToken { token } => {
            let guard = state().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(svc) = guard.event_tokens.get(&token) {
                (true, format!("{svc}\n"))
            } else {
                st.last_status = 113;
                (
                    true,
                    format!("No service found for xpc event token: {token}\n"),
                )
            }
        }

        LaunchctlCmd::Plist { args: plist_args } => {
            let (seg_sect, path) = if plist_args.len() >= 2 && plist_args[0].contains(',') {
                (Some(plist_args[0].as_str()), plist_args[1].as_str())
            } else {
                (None, plist_args[0].as_str())
            };
            let vpath = DarwinFs::normalize_virtual(&st.cwd, path, &st.home);
            let Some(host) = st.fs.to_host(&vpath) else {
                st.last_status = 2;
                return (true, format!("Could not open file: {path}\n"));
            };
            let Ok(bytes) = std::fs::read(&host) else {
                st.last_status = 5;
                return (true, format!("Could not read file: {path}\n"));
            };
            let (seg, sect) = seg_sect
                .and_then(|s| s.split_once(','))
                .unwrap_or(("__TEXT", "__info_plist"));
            if let Some(sec_bytes) = extract_macho_section(&bytes, seg, sect) {
                return (true, format!("{}\n", String::from_utf8_lossy(&sec_bytes)));
            }
            if bytes.starts_with(b"<?xml") || bytes.starts_with(b"<!DOCTYPE plist") {
                return (true, String::from_utf8_lossy(&bytes).into_owned());
            }
            st.last_status = 108;
            (
                true,
                format!("Could not find embedded {seg},{sect} plist in {path}\n"),
            )
        }

        LaunchctlCmd::Procinfo { pid } => {
            let Some(entry) = crate::darwin::vpm_proc::snapshot_pid(pid) else {
                st.last_status = 3;
                return (true, format!("Could not find process {pid}\n"));
            };
            let mut out = format!(
                "program path = {}\n\
                 pid = {}\n\
                 ppid = {}\n\
                 uid = {}\n\
                 gid = {}\n\
                 euid = {}\n\
                 egid = {}\n\
                 suspend count = {}\n\
                 exited = {}\n",
                entry.executable,
                entry.pid,
                entry.ppid,
                entry.cred.ruid,
                entry.cred.rgid,
                entry.cred.euid,
                entry.cred.egid,
                entry.suspend_count,
                entry.exited
            );
            out.push_str(&crate::mach_hub::format_ports_report(Some(pid)));
            (true, out)
        }

        LaunchctlCmd::Hostinfo => {
            let stats = crate::mach_hub::launchd_hub_stats();
            let va = crate::darwin::vpm_proc::va_slot_capacity();
            let live = crate::darwin::vpm_proc::live_process_count();
            let os_ver = crate::darwin::sysctl::current_os_version();
            let build = crate::darwin::sysctl::current_os_build();
            let out = format!(
                "host:\n\
                 \tos version = iPhone OS {os_ver} ({build})\n\
                 \tlive processes = {live}\n\
                 \tva slots = {} / {} (shared_text={})\n\
                 \tglobal ports = {}\n\
                 \tport bindings = {}\n\
                 \thost special ports = {}\n\
                 \tregistered services = {}\n\
                 \tparked services = {}\n\
                 \tnative port handlers = {}\n\
                 \tremote services = {}\n\
                 \tsemaphores = {}\n\
                 \tmemory entries = {}\n\
                 \tpending lookups = {}\n\
                 \tactivating = {}\n\
                 \tfailed cooldowns = {}\n",
                va.used_slots,
                va.max_slots,
                va.shared_text_active,
                stats.global_ports,
                stats.bindings,
                stats.host_special_ports,
                stats.registered_services,
                stats.parked_services,
                stats.native_ports,
                stats.remote_services,
                stats.semaphores,
                stats.memory_entries,
                stats.pending_lookups,
                stats.activating,
                stats.failed_cooldowns,
            );
            (true, out)
        }

        LaunchctlCmd::Resolveport {
            owner_pid,
            port_name,
        } => {
            let Some(port) = parse_port_num(&port_name) else {
                st.last_status = 22;
                return (true, format!("Invalid port name: {port_name}\n"));
            };
            match crate::mach_hub::resolve_port_for_pid(owner_pid, port) {
                Some((gid, resolved_owner, svc, is_send_once)) => {
                    let right = if is_send_once {
                        "send-once"
                    } else {
                        "send/receive"
                    };
                    let svc_str = if svc.is_empty() { "<anonymous>" } else { &svc };
                    (
                        true,
                        format!(
                            "0x{port:x} in pid {owner_pid} -> global 0x{gid:x} (owner pid {resolved_owner}, right={right}, service={svc_str})\n"
                        ),
                    )
                }
                None => {
                    st.last_status = 155;
                    (
                        true,
                        format!("Could not resolve port 0x{port:x} in pid {owner_pid}\n"),
                    )
                }
            }
        }

        LaunchctlCmd::Limit {
            resource,
            soft,
            hard,
        } => {
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            let Some(res) = resource else {
                let mut out = String::new();
                for (k, (s, h)) in &guard.limits {
                    out.push_str(&format!("\t{k:<12}{s:<12}{h}\n"));
                }
                return (true, out);
            };
            if !guard.limits.contains_key(&res) {
                st.last_status = 22;
                return (true, format!("Unknown limit resource: {res}\n"));
            }
            let Some(s) = soft else {
                let (s, h) = &guard.limits[&res];
                return (true, format!("\t{res:<12}{s:<12}{h}\n"));
            };
            let h = hard.unwrap_or_else(|| s.clone());
            guard.limits.insert(res, (s, h));
            (true, String::new())
        }

        LaunchctlCmd::Config {
            domain,
            parameter,
            value,
        } => {
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(val) = value {
                guard
                    .config
                    .entry(domain.clone())
                    .or_default()
                    .insert(parameter.clone(), val.clone());
                (
                    true,
                    format!("Configuration saved ({domain}: {parameter} = {val})\n"),
                )
            } else {
                let val = guard
                    .config
                    .get(&domain)
                    .and_then(|m| m.get(&parameter))
                    .map(|s| s.as_str())
                    .unwrap_or("(not set)");
                (true, format!("{val}\n"))
            }
        }

        LaunchctlCmd::Dumpstate => {
            let mut out = String::from("launchd state dump\n==================\n");
            out.push_str("managerpid = 1\nmanageruid = 0\nmanagername = System\nvariant = RELEASE\n");
            out.push_str(&crate::mach_hub::format_launchd_cache_report());
            {
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                out.push_str("\nenvironment = {\n");
                for (k, v) in &guard.env {
                    out.push_str(&format!("\t{k} => {v}\n"));
                }
                out.push_str("}\n\nresource limits = {\n");
                for (k, (s, h)) in &guard.limits {
                    out.push_str(&format!("\t{k:<12}{s:<12}{h}\n"));
                }
                out.push_str("}\n\ndisabled services = {\n");
                for (dom, map) in &guard.disabled {
                    for (label, d) in map {
                        out.push_str(&format!(
                            "\t{dom}/{label} => {}\n",
                            if *d { "disabled" } else { "enabled" }
                        ));
                    }
                }
                out.push_str("}\n\n");
            }
            out.push_str(&crate::mach_hub::format_launchd_domain_print("system", None));
            (true, out)
        }

        LaunchctlCmd::Dumpjpcategory => {
            let procs = crate::darwin::vpm_proc::snapshot_processes();
            let mut out = String::from("PID\tCATEGORY\tLABEL\n");
            for p in &procs {
                if p.exited {
                    continue;
                }
                let cat = if p.pid == 1 {
                    "System"
                } else if p.executable.contains("SpringBoard") || p.executable.contains(".app/") {
                    "DaemonInteractive"
                } else {
                    "DaemonStandard"
                };
                let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                out.push_str(&format!("{}\t{}\t{}\n", p.pid, cat, leaf));
            }
            (true, out)
        }

        LaunchctlCmd::Load { paths, .. } => {
            let mut out = String::new();
            for p in &paths {
                match load_job_from_plist(st, "system", p) {
                    Ok((label, Some(pid))) => {
                        out.push_str(&format!("Loaded {label} (pid {pid})\n"));
                    }
                    Ok((label, None)) => {
                        out.push_str(&format!("Loaded {label}\n"));
                    }
                    Err(e) => {
                        st.last_status = 5;
                        out.push_str(&format!("Load failed: 5: {e}\n"));
                    }
                }
            }
            (true, out)
        }

        LaunchctlCmd::Unload { write, paths, .. } => {
            let mut out = String::new();
            for p in &paths {
                let label = read_plist_file(st, p)
                    .ok()
                    .and_then(|xml| extract_plist_string(&xml, "Label"))
                    .unwrap_or_else(|| {
                        std::path::Path::new(p)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| p.to_string())
                    });
                remove_service_by_label(&label);
                if write {
                    let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
                    guard
                        .disabled
                        .entry("system".into())
                        .or_default()
                        .insert(label.clone(), true);
                }
                out.push_str(&format!("Unloaded {label}\n"));
            }
            (true, out)
        }

        LaunchctlCmd::Remove { label } => {
            if !remove_service_by_label(&label) {
                st.last_status = 3;
                (true, format!("Could not find service \"{label}\"\n"))
            } else {
                (true, String::new())
            }
        }

        LaunchctlCmd::Start { label } => {
            let spec = parse_target(&label);
            let svc = spec.service.unwrap_or(label);
            let maybe_prog = {
                let guard = state().lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .jobs
                    .get(&svc)
                    .and_then(|j| j.program.clone().map(|p| (p, j.args.clone())))
            };
            if let Some((prog, job_args)) = maybe_prog {
                let argv = if job_args.is_empty() {
                    vec![prog.clone()]
                } else {
                    job_args
                };
                match crate::darwin::vpm_proc::spawn_direct_guest(&prog, argv) {
                    Ok(pid) => {
                        let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(job) = guard.jobs.get_mut(&svc) {
                            job.last_pid = Some(pid);
                            job.blame = "start".into();
                        }
                        return (true, String::new());
                    }
                    Err(e) => {
                        st.last_status = 146;
                        return (true, format!("launchctl start: {e}\n"));
                    }
                }
            }
            if crate::mach_hub::resolve_service_pid(&svc).is_some() {
                return (true, String::new());
            }
            st.last_status = 3;
            (true, format!("Could not find service \"{svc}\"\n"))
        }

        LaunchctlCmd::Stop { label } => {
            let spec = parse_target(&label);
            let Some(pid) = resolve_target_pid(&spec) else {
                st.last_status = 3;
                return (true, format!("Could not find service \"{label}\"\n"));
            };
            match crate::darwin::vpm_proc::kill_guest_process(pid, 15) {
                Ok(()) => (true, String::new()),
                Err(e) => {
                    st.last_status = 3;
                    (true, format!("launchctl stop: {e}\n"))
                }
            }
        }

        LaunchctlCmd::Setenv { key, value } => {
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            guard.env.insert(key, value);
            (true, String::new())
        }

        LaunchctlCmd::Unsetenv { keys } => {
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            for key in keys {
                guard.env.remove(&key);
            }
            (true, String::new())
        }

        LaunchctlCmd::Getenv { key } => {
            let guard = state().lock().unwrap_or_else(|e| e.into_inner());
            match guard.env.get(&key) {
                Some(val) => (true, format!("{val}\n")),
                None => {
                    st.last_status = 1;
                    (true, String::new())
                }
            }
        }

        LaunchctlCmd::Bsexec { command, .. } | LaunchctlCmd::Asuser { command, .. } => {
            run_single_command(&command, "", st)
        }

        LaunchctlCmd::Submit {
            label,
            program,
            command,
            ..
        } => {
            let exe = program.or_else(|| command.first().cloned());
            let mut spawned_pid = None;
            if let Some(ref prog) = exe {
                let argv = if command.is_empty() {
                    vec![prog.clone()]
                } else {
                    command.clone()
                };
                if let Ok(pid) = crate::darwin::vpm_proc::spawn_direct_guest(prog, argv) {
                    spawned_pid = Some(pid);
                }
            }
            let mut guard = state().lock().unwrap_or_else(|e| e.into_inner());
            guard.jobs.insert(
                label.clone(),
                JobRecord {
                    label,
                    domain: "system".into(),
                    program: exe,
                    args: command,
                    plist_path: None,
                    last_pid: spawned_pid,
                    blame: "submitted".into(),
                    debug_flags: Vec::new(),
                },
            );
            (true, String::new())
        }

        LaunchctlCmd::Managerpid => (true, "1\n".to_string()),
        LaunchctlCmd::Manageruid => (true, "0\n".to_string()),
        LaunchctlCmd::Managername => (true, "System\n".to_string()),
        LaunchctlCmd::Variant => (true, "RELEASE\n".to_string()),
        LaunchctlCmd::Version => {
            let ver = crate::darwin::sysctl::current_os_version();
            let build = crate::darwin::sysctl::current_os_build();
            (
                true,
                format!(
                    "Darwin Bootstrapper Version 7.0.0 (Harmonios): iPhone OS {ver} ({build})\n"
                ),
            )
        }

        LaunchctlCmd::Error { args: err_args } => {
            let code_arg = err_args
                .iter()
                .find(|a| !matches!(a.as_str(), "posix" | "mach" | "bootstrap"));
            let Some(code_str) = code_arg else {
                st.last_status = 1;
                return (
                    true,
                    "Usage: launchctl error [posix | mach | bootstrap] <code>\n".into(),
                );
            };
            match code_str.parse::<i32>() {
                Ok(code) => (true, format!("{}\n", error_description(code))),
                Err(_) => {
                    st.last_status = 22;
                    (true, format!("Unrecognized error code: {code_str}\n"))
                }
            }
        }

        LaunchctlCmd::Examine { .. } => {
            st.last_status = 45;
            (
                true,
                "launchctl examine is not supported in virtual PTY.\n".into(),
            )
        }
        LaunchctlCmd::Bootshell => {
            st.last_status = 45;
            (
                true,
                "launchctl bootshell is not supported in virtual PTY.\n".into(),
            )
        }
        LaunchctlCmd::ReloadAtf => (true, "Active trial factors reloaded.\n".into()),
        LaunchctlCmd::Reboot { kind } => {
            st.last_status = 45;
            (
                true,
                format!(
                    "launchctl reboot ({kind}) is disabled in virtual PTY; restart the simulator from the host.\n"
                ),
            )
        }

        // Harmonios diagnostic extensions.
        LaunchctlCmd::Services { filter } => {
            (true, crate::mach_hub::format_services_report(filter.as_deref()))
        }
        LaunchctlCmd::Storms => (true, crate::mach_hub::format_storms_report()),
        LaunchctlCmd::Ports { pid } => (true, crate::mach_hub::format_ports_report(pid)),
        LaunchctlCmd::Inbox { pid } => {
            let (inbox, kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(pid);
            (true, format!("PID {pid} inbox={inbox}\nPID {pid} kq={kq}\n"))
        }
        LaunchctlCmd::Profile { action, target } => match action.as_str() {
            "list" | "status" => (
                true,
                crate::services::profile::format_profiles_report(target.as_deref()),
            ),
            "rust" | "native" | "reset" | "default" => {
                let Some(id) = target.as_deref() else {
                    st.last_status = 1;
                    return (
                        true,
                        "usage: launchctl profile <list|rust|native|reset> <id|mach_service|label|all>\n"
                            .to_string(),
                    );
                };
                let mode = match action.as_str() {
                    "rust" => Some(true),
                    "native" => Some(false),
                    _ => None,
                };
                match crate::services::profile::set_runtime_override(id, mode) {
                    Ok(msg) => (true, msg),
                    Err(err) => {
                        st.last_status = 1;
                        (true, err)
                    }
                }
            }
            other => (
                true,
                crate::services::profile::format_profiles_report(Some(other)),
            ),
        },
    }
}
