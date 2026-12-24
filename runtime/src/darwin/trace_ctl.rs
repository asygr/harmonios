//! Runtime Dynamic Trace Control (`trace on/off/status`).
//!
//! Fast-path `enabled()` performs a single `AtomicU64::load(Relaxed)` check so
//! disabled categories incur near-zero overhead on hot Mach/kevent paths.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

pub const TRACE_MACH: u64 = 1 << 0;
pub const TRACE_XPC: u64 = 1 << 1;
pub const TRACE_WL: u64 = 1 << 2;
pub const TRACE_CONTAINER: u64 = 1 << 3;
pub const TRACE_SYSCALL: u64 = 1 << 4;
pub const TRACE_ALL: u64 =
    TRACE_MACH | TRACE_XPC | TRACE_WL | TRACE_CONTAINER | TRACE_SYSCALL;

static FLAGS: AtomicU64 = AtomicU64::new(0);
static PID_FILTER: AtomicU32 = AtomicU32::new(0);
static SVC_FILTER_ACTIVE: AtomicBool = AtomicBool::new(false);

fn svc_filter() -> &'static RwLock<String> {
    static SVC: OnceLock<RwLock<String>> = OnceLock::new();
    SVC.get_or_init(|| RwLock::new(String::new()))
}

#[inline]
pub fn flags() -> u64 {
    FLAGS.load(Ordering::Relaxed)
}

#[inline]
pub fn enabled(flag: u64, pid: u32, svc: Option<&str>) -> bool {
    if (FLAGS.load(Ordering::Relaxed) & flag) == 0 {
        return false;
    }
    enabled_slow(pid, svc)
}

#[cold]
#[inline(never)]
fn enabled_slow(pid: u32, svc: Option<&str>) -> bool {
    let pf = PID_FILTER.load(Ordering::Relaxed);
    if pf != 0 && pid != 0 && pf != pid {
        return false;
    }
    if SVC_FILTER_ACTIVE.load(Ordering::Relaxed) {
        let sub = svc_filter().read().unwrap_or_else(|e| e.into_inner());
        if !sub.is_empty() {
            return svc.is_some_and(|s| s.contains(sub.as_str()));
        }
    }
    true
}

/// Combined helper for `HM_TRACE_WL` env var or dynamic `TRACE_WL`.
#[inline]
pub fn wl_enabled(pid: u32) -> bool {
    enabled(TRACE_WL, pid, None) || std::env::var_os("HM_TRACE_WL").is_some()
}

/// Combined helper for `HM_TRACE_BOOTSTRAP` env var or dynamic `TRACE_MACH`/`TRACE_XPC`.
#[inline]
pub fn bootstrap_enabled(pid: u32, svc: Option<&str>) -> bool {
    enabled(TRACE_MACH | TRACE_XPC, pid, svc) || std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
}

/// Combined helper for `containermanagerd` tracing (`TRACE_CONTAINER` or `HM_TRACE_BOOTSTRAP`).
#[inline]
pub fn container_enabled(pid: u32, svc: Option<&str>) -> bool {
    enabled(TRACE_CONTAINER, pid, svc) || std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
}

pub fn parse_category(name: &str) -> Option<u64> {
    match name.to_ascii_lowercase().as_str() {
        "mach" => Some(TRACE_MACH),
        "xpc" => Some(TRACE_XPC),
        "wl" | "workloop" => Some(TRACE_WL),
        "cm" | "container" | "containermanager" => Some(TRACE_CONTAINER),
        "syscall" | "sys" => Some(TRACE_SYSCALL),
        "all" => Some(TRACE_ALL),
        _ => None,
    }
}

pub fn enable(mask: u64, pid: Option<u32>, svc: Option<&str>) {
    if let Some(p) = pid {
        PID_FILTER.store(p, Ordering::Relaxed);
    }
    if let Some(s) = svc {
        let mut guard = svc_filter().write().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        guard.push_str(s);
        SVC_FILTER_ACTIVE.store(!guard.is_empty(), Ordering::Relaxed);
    }
    FLAGS.fetch_or(mask, Ordering::Relaxed);
}

pub fn disable_all() {
    FLAGS.store(0, Ordering::Relaxed);
    PID_FILTER.store(0, Ordering::Relaxed);
    SVC_FILTER_ACTIVE.store(false, Ordering::Relaxed);
    let mut guard = svc_filter().write().unwrap_or_else(|e| e.into_inner());
    guard.clear();
}

pub fn format_flags(mask: u64) -> String {
    if mask == 0 {
        return "none".to_string();
    }
    let mut parts = Vec::new();
    if mask & TRACE_MACH != 0 {
        parts.push("mach");
    }
    if mask & TRACE_XPC != 0 {
        parts.push("xpc");
    }
    if mask & TRACE_WL != 0 {
        parts.push("wl");
    }
    if mask & TRACE_CONTAINER != 0 {
        parts.push("cm");
    }
    if mask & TRACE_SYSCALL != 0 {
        parts.push("syscall");
    }
    parts.join(",")
}

pub fn status_string() -> String {
    let mask = FLAGS.load(Ordering::Relaxed);
    let pid = PID_FILTER.load(Ordering::Relaxed);
    let svc = svc_filter().read().unwrap_or_else(|e| e.into_inner()).clone();
    let pid_str = if pid == 0 {
        "any".to_string()
    } else {
        pid.to_string()
    };
    let svc_str = if svc.is_empty() {
        "any".to_string()
    } else {
        svc
    };
    format!(
        "trace: flags={} (0x{:x}) pid={} svc={}\n",
        format_flags(mask),
        mask,
        pid_str,
        svc_str
    )
}

/// Handle `trace on <mach|xpc|wl|cm|syscall|all> [pid=<pid>] [svc=<substr>]`,
/// `trace off`, `trace status`.
pub fn handle_command(args: &[String]) -> Result<String, String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("status");
    match sub {
        "status" => Ok(status_string()),
        "off" => {
            disable_all();
            Ok(status_string())
        }
        "on" => {
            if args.len() < 2 {
                return Err(
                    "usage: trace on <mach|xpc|wl|cm|syscall|all> [pid=<pid>] [svc=<substr>]\n"
                        .to_string(),
                );
            }
            let mut mask = 0u64;
            let mut pid: Option<u32> = None;
            let mut svc: Option<String> = None;
            for arg in &args[1..] {
                if let Some(rest) = arg.strip_prefix("pid=") {
                    let parsed = rest
                        .parse::<u32>()
                        .map_err(|_| format!("trace: invalid pid '{rest}'\n"))?;
                    pid = Some(parsed);
                } else if let Some(rest) = arg.strip_prefix("svc=") {
                    svc = Some(rest.to_string());
                } else {
                    for part in arg.split(',') {
                        let Some(flag) = parse_category(part) else {
                            return Err(format!(
                                "trace: unknown category '{part}' (expected mach|xpc|wl|cm|syscall|all)\n"
                            ));
                        };
                        mask |= flag;
                    }
                }
            }
            if mask == 0 {
                return Err(
                    "usage: trace on <mach|xpc|wl|cm|syscall|all> [pid=<pid>] [svc=<substr>]\n"
                        .to_string(),
                );
            }
            enable(mask, pid, svc.as_deref());
            Ok(status_string())
        }
        _ => Err(
            "usage: trace <on <mach|xpc|wl|cm|syscall|all> [pid=<pid>] [svc=<substr>] | off | status>\n"
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // Serialize tests mutating global trace_ctl atomics.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn fast_path_off_and_filters() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        disable_all();
        assert!(!enabled(TRACE_MACH, 44, Some("com.apple.lsd")));
        assert!(!enabled(TRACE_WL, 44, None));

        enable(TRACE_WL, Some(44), None);
        assert!(enabled(TRACE_WL, 44, None));
        assert!(!enabled(TRACE_WL, 45, None));
        assert!(!enabled(TRACE_MACH, 44, None));

        enable(TRACE_CONTAINER, Some(44), Some("containermanagerd"));
        assert!(enabled(
            TRACE_CONTAINER,
            44,
            Some("com.apple.containermanagerd.system")
        ));
        assert!(!enabled(TRACE_CONTAINER, 44, Some("com.apple.lsd")));
        assert!(!enabled(TRACE_CONTAINER, 44, None));

        disable_all();
        assert_eq!(flags(), 0);
        assert!(!enabled(TRACE_CONTAINER, 44, Some("containermanagerd")));
    }

    #[test]
    fn command_parser_on_status_off() {
        let _g = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        disable_all();

        let args: Vec<String> = ["on", "wl,cm", "pid=44", "svc=container"]
            .into_iter()
            .map(String::from)
            .collect();
        let out = handle_command(&args).unwrap();
        assert!(out.contains("wl,cm"));
        assert!(out.contains("pid=44"));
        assert!(out.contains("svc=container"));

        let st = handle_command(&["status".to_string()]).unwrap();
        assert!(st.contains("wl,cm"));

        let off = handle_command(&["off".to_string()]).unwrap();
        assert!(off.contains("flags=none"));
        assert!(off.contains("pid=any"));
        assert!(off.contains("svc=any"));
    }
}
