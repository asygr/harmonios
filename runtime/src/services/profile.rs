//! Centralized profile & feature-flag registry for in-process slotless Rust
//! replacements of Apple iOS/watchOS system daemons.
//!
//! Single source of truth shared by:
//! - `mach_hub.rs`: intercepts `bootstrap_look_up` for enabled Mach services
//!   and routes them directly to the corresponding in-process Rust engine.
//! - `darwin/vpm_proc.rs`: automatically prunes the corresponding `launchd`
//!   job labels from `launchd.plist` (and skips eager RunAtLoad) so the Apple
//!   daemon binary is never spawned, reclaiming its full VA slot, VMAs, PSS,
//!   host threads, and boot latency.
//!
//! Every service has its own independent toggle (`HM_NATIVE_<ID>=0|1`) so each
//! daemon can be enabled, A/B-benchmarked, and rolled back independently.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

/// Routing target inside `MachHub` when a service is intercepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeServiceRoute {
    Timed,
    Notifyd,
    Cfprefsd,
    Logd,
    Containermanagerd,
    Dnssd,
    Parked,
}

/// Static descriptor for a single replaceable Apple daemon.
#[derive(Clone, Copy, Debug)]
pub struct NativeServiceSpec {
    pub id: &'static str,
    pub tier: u8,
    pub env_var: &'static str,
    pub default_enabled: bool,
    pub route: NativeServiceRoute,
    pub canonical_service: &'static str,
    pub mach_services: &'static [&'static str],
    pub launchd_labels: &'static [&'static str],
}

/// Master table of all slotless Rust daemon replacements.
/// Flip `default_enabled` to `true` ONLY after on-device verification passes.
pub const NATIVE_SERVICE_PROFILES: &[NativeServiceSpec] = &[
    // ------------------------------------------------------------------------
    // Tier 1: High-traffic core daemons with dedicated Rust engines
    // ------------------------------------------------------------------------
    NativeServiceSpec {
        id: "timed",
        tier: 1,
        env_var: "HM_NATIVE_TIMED",
        default_enabled: true,
        route: NativeServiceRoute::Timed,
        canonical_service: "com.apple.timed.xpc",
        mach_services: &["com.apple.timed.xpc"],
        launchd_labels: &["com.apple.timed"],
    },
    NativeServiceSpec {
        id: "notifyd",
        tier: 1,
        env_var: "HM_NATIVE_NOTIFYD",
        default_enabled: false,
        route: NativeServiceRoute::Notifyd,
        canonical_service: "com.apple.system.notification_center",
        mach_services: &["com.apple.system.notification_center"],
        launchd_labels: &["com.apple.notifyd"],
    },
    NativeServiceSpec {
        id: "cfprefsd",
        tier: 1,
        env_var: "HM_NATIVE_CFPREFSD",
        default_enabled: true,
        route: NativeServiceRoute::Cfprefsd,
        canonical_service: "com.apple.cfprefsd.daemon",
        mach_services: &[
            "com.apple.cfprefsd.daemon",
            "com.apple.cfprefsd.agent",
            "com.apple.cfprefsd.daemon.system",
        ],
        launchd_labels: &[
            "com.apple.cfprefsd.xpc.daemon",
            "com.apple.cfprefsd.xpc.agent",
            "com.apple.cfprefsd.xpc.daemon.system",
        ],
    },
    NativeServiceSpec {
        id: "logd",
        tier: 1,
        env_var: "HM_NATIVE_LOGD",
        default_enabled: true,
        route: NativeServiceRoute::Logd,
        canonical_service: "com.apple.logd",
        mach_services: &[
            "com.apple.logd",
            "com.apple.logd.events",
            "com.apple.logd.admin",
            "com.apple.logd.watchdog",
        ],
        launchd_labels: &["com.apple.logd", "com.apple.logd_helper"],
    },
    NativeServiceSpec {
        id: "containermanagerd",
        tier: 1,
        env_var: "HM_NATIVE_CONTAINERMANAGERD",
        default_enabled: true,
        route: NativeServiceRoute::Containermanagerd,
        canonical_service: "com.apple.containermanagerd",
        mach_services: &[
            "com.apple.containermanagerd",
            "com.apple.containermanagerd.system",
        ],
        launchd_labels: &[
            "com.apple.containermanagerd",
            "com.apple.containermanagerd.system",
        ],
    },
    NativeServiceSpec {
        id: "dnssd",
        tier: 1,
        env_var: "HM_NATIVE_DNSSD",
        default_enabled: false,
        route: NativeServiceRoute::Dnssd,
        canonical_service: "com.apple.dnssd.service",
        mach_services: &["com.apple.dnssd.service"],
        launchd_labels: &["com.apple.mDNSResponder.reloaded"],
    },
    NativeServiceSpec {
        id: "nehelper",
        tier: 2,
        env_var: "HM_NATIVE_NEHELPER",
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.nehelper",
        mach_services: &["com.apple.nehelper", "com.apple.networkd_privileged"],
        launchd_labels: &["com.apple.nehelper"],
    },
    NativeServiceSpec {
        id: "configd",
        tier: 2,
        env_var: "HM_NATIVE_CONFIGD",
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.SystemConfiguration.configd",
        mach_services: &[
            "com.apple.SystemConfiguration.configd",
            "com.apple.SystemConfiguration.DNSConfiguration",
            "com.apple.SystemConfiguration.NetworkInformation",
            "com.apple.SystemConfiguration.IPMonitorControl",
            "com.apple.SystemConfiguration.NetworkCategoryManager",
            "com.apple.SystemConfiguration.USBDeviceConfig",
            "com.apple.network.IPConfiguration",
            "com.apple.network.EAPOLController",
        ],
        launchd_labels: &["com.apple.configd"],
    },
    // ------------------------------------------------------------------------
    // Tier 2: Stateless / IPC / absent-hardware daemons
    // ------------------------------------------------------------------------
    NativeServiceSpec {
        id: "mobilegestalt",
        tier: 2,
        env_var: "HM_NATIVE_MOBILEGESTALT",
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.mobilegestalt.xpc",
        mach_services: &["com.apple.mobilegestalt.xpc"],
        launchd_labels: &["com.apple.mobilegestalt.xpc"],
    },
    NativeServiceSpec {
        id: "distnoted",
        tier: 2,
        env_var: "HM_NATIVE_DISTNOTED",
        // Keep real distnoted: TextInput (kbd), InputUI, pasted, and Spotlight
        // exchange distributed notifications (e.g. keyboard/input-mode/pasteboard
        // state changes) that break when distnoted is parked.
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.distributed_notifications@1v3",
        mach_services: &[
            "com.apple.distributed_notifications@1v3",
            "com.apple.distributed_notifications@Uv3",
        ],
        launchd_labels: &[
            "com.apple.distnoted.xpc.daemon",
            "com.apple.distnoted.xpc.agent",
        ],
    },
    NativeServiceSpec {
        id: "usermanagerd",
        tier: 2,
        env_var: "HM_NATIVE_USERMANAGERD",
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.mobile.usermanagerd.xpc",
        mach_services: &["com.apple.mobile.usermanagerd.xpc"],
        launchd_labels: &["com.apple.mobile.usermanagerd"],
    },
    NativeServiceSpec {
        id: "fseventsd",
        tier: 2,
        env_var: "HM_NATIVE_FSEVENTSD",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.FSEvents",
        mach_services: &["com.apple.FSEvents"],
        launchd_labels: &["com.apple.fseventsd"],
    },
    NativeServiceSpec {
        id: "powerd",
        tier: 2,
        env_var: "HM_NATIVE_POWERD",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.PowerManagement.control",
        mach_services: &[
            "com.apple.PowerManagement.control",
            "com.apple.iokit.powerdxpc",
            "com.apple.powerui.smartchargeclient",
        ],
        launchd_labels: &["com.apple.powerd", "com.apple.PowerUIAgent"],
    },
    NativeServiceSpec {
        id: "tccd",
        tier: 2,
        env_var: "HM_NATIVE_TCCD",
        // Keep real tccd: pasted (UIPasteboard) and UIKit synchronously query
        // com.apple.tccd for kTCCServicePasteboard authorization when opening
        // the edit menu / Paste action; empty parked replies stall/deny paste.
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.tccd",
        mach_services: &["com.apple.tccd", "com.apple.tccd.system"],
        launchd_labels: &["com.apple.tccd"],
    },
    NativeServiceSpec {
        id: "dasd",
        tier: 2,
        env_var: "HM_NATIVE_DASD",
        // Keep native dasd (with on-demand biomed) so PosterBoard's boot-time
        // wallpaper snapshot/activation tasks are scheduled by iOS natively.
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.duetactivityscheduler",
        mach_services: &[
            "com.apple.duetactivityscheduler",
            "com.apple.dasd",
            "com.apple.dasd.stats",
        ],
        launchd_labels: &["com.apple.dasd"],
    },
    NativeServiceSpec {
        id: "nanoregistry",
        tier: 2,
        env_var: "HM_NATIVE_NANOREGISTRY",
        // Keep native nanoregistryd/nanoregistrylaunchd on demand so dasd's
        // +[NRPairedDeviceRegistry sharedInstance] does not deadlock before
        // checking in com.apple.duetactivityscheduler.
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.nano.nanoregistry.paireddeviceregistry",
        mach_services: &[
            "com.apple.nano.nanoregistry.paireddeviceregistry",
            "com.apple.nano.nanoregistry.nanoregistrylaunchd",
        ],
        launchd_labels: &[
            "com.apple.nanoregistryd",
            "com.apple.nanoregistrylaunchd",
        ],
    },
    NativeServiceSpec {
        id: "wifid",
        tier: 2,
        env_var: "HM_NATIVE_WIFID",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.wifi.manager",
        mach_services: &["com.apple.wifi.manager", "com.apple.wifid"],
        launchd_labels: &["com.apple.wifid"],
    },
    NativeServiceSpec {
        id: "donotdisturbd",
        tier: 2,
        env_var: "HM_NATIVE_DONOTDISTURBD",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.donotdisturb.service",
        mach_services: &[
            "com.apple.donotdisturb.service",
            "com.apple.donotdisturbd",
        ],
        launchd_labels: &["com.apple.donotdisturbd"],
    },
    NativeServiceSpec {
        id: "mobiletimerd",
        tier: 2,
        env_var: "HM_NATIVE_MOBILETIMERD",
        // Keep real mobiletimerd on watchOS (NanoTimer), but park on iOS so
        // remindd -> calaccessd -> CalendarWidgetExtension does not block on
        // com.apple.MobileTimer.alarmserver during widget timeline reloads.
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.MobileTimer.alarmserver",
        mach_services: &[
            "com.apple.MobileTimer.alarmserver",
            "com.apple.MobileTimer.timerserver",
            "com.apple.mobiletimerd",
        ],
        launchd_labels: &["com.apple.mobiletimerd"],
    },
    NativeServiceSpec {
        id: "mediaremoted",
        tier: 2,
        env_var: "HM_NATIVE_MEDIAREMOTED",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.mediaremoted.xpc",
        mach_services: &[
            "com.apple.mediaremoted.xpc",
            "com.apple.mediaremoted",
        ],
        launchd_labels: &["com.apple.mediaremoted"],
    },
    NativeServiceSpec {
        id: "liveactivitiesd",
        tier: 2,
        env_var: "HM_NATIVE_LIVEACTIVITIESD",
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.sessionservices",
        mach_services: &[
            "com.apple.sessionservices",
            "com.apple.liveactivitiesd",
        ],
        launchd_labels: &["com.apple.liveactivitiesd"],
    },
    NativeServiceSpec {
        id: "appprotectiond",
        tier: 2,
        env_var: "HM_NATIVE_APPPROTECTIOND",
        // Keep real appprotectiond: iOS 27 Spotlight, InputUI, and UIKit query
        // com.apple.appprotectiond.* over NSXPCConnection for app-lock/visibility
        // checks during text input and edit menu presentation.
        default_enabled: false,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.appprotectiond.read",
        mach_services: &[
            "com.apple.appprotectiond.read",
            "com.apple.appprotectiond.write",
            "com.apple.appprotectiond.guard",
            "com.apple.appprotectiond.extensioninfo",
            "com.apple.appprotectiond.viewsubjectinfo",
        ],
        launchd_labels: &["com.apple.appprotectiond"],
    },
    NativeServiceSpec {
        id: "setstoreupdateservice",
        tier: 2,
        env_var: "HM_NATIVE_SETSTOREUPDATESERVICE",
        // Cascade / IntelligencePlatform SetStore daemon is not run in VPM;
        // calaccessd and remindd block synchronously on com.apple.SetStoreUpdateService
        // during CalendarWidgetExtension timeline reloads unless it is parked.
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.SetStoreUpdateService",
        mach_services: &["com.apple.SetStoreUpdateService"],
        launchd_labels: &["com.apple.SetStoreUpdateService"],
    },
    NativeServiceSpec {
        id: "remindd",
        tier: 2,
        env_var: "HM_NATIVE_REMINDD",
        // calaccessd synchronously queries com.apple.remindd during Calendar
        // widget timeline reloads; real remindd never checks in com.apple.remindd
        // in VPM, stalling CalendarWidgetExtension until ChronodWidgetExtensionWatchdog.
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.remindd",
        mach_services: &["com.apple.remindd"],
        launchd_labels: &["com.apple.remindd"],
    },
    NativeServiceSpec {
        id: "usernotificationsd",
        tier: 2,
        env_var: "HM_NATIVE_USERNOTIFICATIONSD",
        // SpringBoard already owns usernotificationservice/settingsservice;
        // the separate usernotificationsd daemon crash-loops every 10s under
        // VPM and blocks weatherd on com.apple.usernotifications.listener.
        default_enabled: true,
        route: NativeServiceRoute::Parked,
        canonical_service: "com.apple.usernotifications.listener",
        mach_services: &[
            "com.apple.usernotifications.listener",
            "com.apple.usernotificationsvendor.listener",
        ],
        launchd_labels: &["com.apple.usernotificationsd"],
    },
];

/// Legacy master switch kept for compatibility (`set_native_tier1_interception`).
static LEGACY_TIER1_OVERRIDE: AtomicBool = AtomicBool::new(false);

/// Live per-profile runtime override set from PTY (`launchctl profile`):
/// `0` = unset, `1` = force native (Apple daemon), `2` = force Rust engine.
const OVERRIDE_UNSET: u8 = 0;
const OVERRIDE_NATIVE: u8 = 1;
const OVERRIDE_RUST: u8 = 2;

static RUNTIME_OVERRIDES: [AtomicU8; NATIVE_SERVICE_PROFILES.len()] = {
    const INIT: AtomicU8 = AtomicU8::new(OVERRIDE_UNSET);
    [INIT; NATIVE_SERVICE_PROFILES.len()]
};

static OVERRIDES_FILE: RwLock<Option<PathBuf>> = RwLock::new(None);
const OVERRIDES_REL_PATH: &str = "private/var/db/harmonios-native-profiles.txt";

fn runtime_override_at(idx: usize) -> Option<bool> {
    match RUNTIME_OVERRIDES[idx].load(Ordering::Acquire) {
        OVERRIDE_NATIVE => Some(false),
        OVERRIDE_RUST => Some(true),
        _ => None,
    }
}

/// Bind the persistent override file path under `ios_root` and load any saved
/// `id=rust|native` overrides. Call before reading `enabled_profile_summary()`.
pub fn load_persisted_overrides(ios_root: &Path) {
    let path = ios_root.join(OVERRIDES_REL_PATH);
    if let Ok(mut guard) = OVERRIDES_FILE.write() {
        *guard = Some(path.clone());
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((id, mode)) = trimmed.split_once('=') else {
            continue;
        };
        let val = match mode.trim() {
            "rust" | "on" | "1" | "true" => OVERRIDE_RUST,
            "native" | "off" | "0" | "false" => OVERRIDE_NATIVE,
            _ => continue,
        };
        if let Some(idx) = NATIVE_SERVICE_PROFILES.iter().position(|s| s.id == id.trim()) {
            RUNTIME_OVERRIDES[idx].store(val, Ordering::Release);
        }
    }
}

fn save_persisted_overrides() {
    let path_opt = OVERRIDES_FILE.read().ok().and_then(|g| g.clone()).or_else(|| {
        let root = crate::darwin::vpm_proc::ios_root();
        if root.is_empty() {
            None
        } else {
            Some(PathBuf::from(root).join(OVERRIDES_REL_PATH))
        }
    });
    let Some(path) = path_opt else {
        return;
    };
    if let Ok(mut guard) = OVERRIDES_FILE.write() {
        if guard.is_none() {
            *guard = Some(path.clone());
        }
    }
    let mut lines = String::new();
    for (idx, spec) in NATIVE_SERVICE_PROFILES.iter().enumerate() {
        match RUNTIME_OVERRIDES[idx].load(Ordering::Acquire) {
            OVERRIDE_RUST => lines.push_str(&format!("{}=rust\n", spec.id)),
            OVERRIDE_NATIVE => lines.push_str(&format!("{}=native\n", spec.id)),
            _ => {}
        }
    }
    if lines.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, lines);
}

fn matches_profile_target(spec: &NativeServiceSpec, target: &str) -> bool {
    if target.eq_ignore_ascii_case(spec.id) {
        return true;
    }
    spec.mach_services
        .iter()
        .any(|m| m.eq_ignore_ascii_case(target))
        || spec
            .launchd_labels
            .iter()
            .any(|l| l.eq_ignore_ascii_case(target))
}

/// Set or clear a live runtime override (`Some(true)` = Rust, `Some(false)` = native,
/// `None` = reset) for a profile `id`, Mach service name, launchd label, or `"all"`.
pub fn set_runtime_override(target: &str, mode: Option<bool>) -> Result<String, String> {
    let raw = match mode {
        Some(true) => OVERRIDE_RUST,
        Some(false) => OVERRIDE_NATIVE,
        None => OVERRIDE_UNSET,
    };
    let mut changed = Vec::new();
    if target.eq_ignore_ascii_case("all") {
        for (idx, spec) in NATIVE_SERVICE_PROFILES.iter().enumerate() {
            RUNTIME_OVERRIDES[idx].store(raw, Ordering::Release);
            changed.push(spec.id);
        }
    } else {
        for (idx, spec) in NATIVE_SERVICE_PROFILES.iter().enumerate() {
            if matches_profile_target(spec, target) {
                RUNTIME_OVERRIDES[idx].store(raw, Ordering::Release);
                changed.push(spec.id);
            }
        }
    }
    if changed.is_empty() {
        return Err(format!(
            "unknown service profile '{target}'. run `launchctl profile` to list IDs.\n"
        ));
    }
    save_persisted_overrides();
    let label = match mode {
        Some(true) => "rust",
        Some(false) => "native",
        None => "default",
    };
    let persisted = OVERRIDES_FILE
        .read()
        .ok()
        .and_then(|g| g.clone())
        .is_some();
    Ok(format!(
        "set [{}] -> {} (live for new lookups{}; reboot to re-prune/respawn launchd jobs)\n",
        changed.join(", "),
        label,
        if persisted { ", persisted" } else { "" }
    ))
}

/// Format a human-readable table of all native vs Rust service profiles.
pub fn format_profiles_report(filter: Option<&str>) -> String {
    let mut out = String::from("ID                   TIER  ACTIVE  SOURCE    ROUTE              CANONICAL\n");
    let needle = filter.map(|f| f.to_ascii_lowercase());
    for (idx, spec) in NATIVE_SERVICE_PROFILES.iter().enumerate() {
        if let Some(ref n) = needle {
            let hit = spec.id.to_ascii_lowercase().contains(n)
                || spec.canonical_service.to_ascii_lowercase().contains(n)
                || spec
                    .mach_services
                    .iter()
                    .any(|m| m.to_ascii_lowercase().contains(n))
                || spec
                    .launchd_labels
                    .iter()
                    .any(|l| l.to_ascii_lowercase().contains(n));
            if !hit {
                continue;
            }
        }
        let (active, source) = if let Some(ov) = runtime_override_at(idx) {
            (ov, "pty")
        } else if let Some(ov) = cached_env_overrides()[idx] {
            (ov, "env")
        } else if (spec.id == "nanoregistry" || spec.id == "mobiletimerd")
            && crate::darwin::sysctl::is_watchos()
        {
            (false, "watchos")
        } else if spec.tier == 1 && LEGACY_TIER1_OVERRIDE.load(Ordering::Acquire) {
            (true, "legacy")
        } else {
            (spec.default_enabled, "default")
        };
        out.push_str(&format!(
            "{:<20} T{:<4} {:<7} {:<9} {:<18} {}\n",
            spec.id,
            spec.tier,
            if active { "rust" } else { "native" },
            source,
            format!("{:?}", spec.route),
            spec.canonical_service
        ));
    }
    out
}

pub fn set_legacy_tier1_override(enabled: bool) {
    LEGACY_TIER1_OVERRIDE.store(enabled, Ordering::Release);
}

pub fn legacy_tier1_override() -> bool {
    LEGACY_TIER1_OVERRIDE.load(Ordering::Acquire)
}

/// Cached per-profile env var overrides (`HM_NATIVE_<ID>`) parsed once at first
/// lookup to avoid `getenv` + `String` allocation on every `bootstrap_look_up`.
fn cached_env_overrides() -> &'static [Option<bool>; NATIVE_SERVICE_PROFILES.len()] {
    static OVERRIDES: OnceLock<[Option<bool>; NATIVE_SERVICE_PROFILES.len()]> = OnceLock::new();
    OVERRIDES.get_or_init(|| {
        let mut arr = [None; NATIVE_SERVICE_PROFILES.len()];
        for (slot, spec) in arr.iter_mut().zip(NATIVE_SERVICE_PROFILES.iter()) {
            if let Ok(val) = std::env::var(spec.env_var) {
                *slot = Some(!matches!(val.trim(), "0" | "false" | "off" | "no" | "FALSE"));
            }
        }
        arr
    })
}

#[inline]
fn is_spec_index_enabled(idx: usize) -> bool {
    let spec = &NATIVE_SERVICE_PROFILES[idx];
    if let Some(override_val) = runtime_override_at(idx) {
        return override_val;
    }
    if let Some(override_val) = cached_env_overrides()[idx] {
        return override_val;
    }
    if (spec.id == "nanoregistry" || spec.id == "mobiletimerd")
        && crate::darwin::sysctl::is_watchos()
    {
        return false;
    }
    if spec.tier == 1 && LEGACY_TIER1_OVERRIDE.load(Ordering::Acquire) {
        return true;
    }
    spec.default_enabled
}

/// Evaluate whether a given `NativeServiceSpec` is currently enabled.
/// Priority: explicit `HM_NATIVE_<ID>` env var > watchOS guard > legacy tier1 override (for tier 1) > `default_enabled`.
pub fn is_spec_enabled(spec: &NativeServiceSpec) -> bool {
    if let Some(idx) = NATIVE_SERVICE_PROFILES
        .iter()
        .position(|s| s.id == spec.id)
    {
        return is_spec_index_enabled(idx);
    }
    if let Ok(val) = std::env::var(spec.env_var) {
        return !matches!(val.trim(), "0" | "false" | "off" | "no" | "FALSE");
    }
    if (spec.id == "nanoregistry" || spec.id == "mobiletimerd")
        && crate::darwin::sysctl::is_watchos()
    {
        return false;
    }
    if spec.tier == 1 && LEGACY_TIER1_OVERRIDE.load(Ordering::Acquire) {
        return true;
    }
    spec.default_enabled
}

/// Look up whether `mach_service_name` should be intercepted by an enabled Rust
/// profile entry, returning `(canonical_service, route)`.
#[inline]
pub fn resolve_mach_service(name: &str) -> Option<(&'static str, NativeServiceRoute)> {
    // Fast jump-table dispatch to avoid scanning ~45 strings on every lookup.
    let idx = match name {
        "com.apple.timed.xpc" => 0,
        "com.apple.system.notification_center" => 1,
        "com.apple.cfprefsd.daemon"
        | "com.apple.cfprefsd.agent"
        | "com.apple.cfprefsd.daemon.system" => 2,
        "com.apple.logd"
        | "com.apple.logd.events"
        | "com.apple.logd.admin"
        | "com.apple.logd.watchdog" => 3,
        "com.apple.containermanagerd" | "com.apple.containermanagerd.system" => 4,
        "com.apple.dnssd.service" => 5,
        "com.apple.nehelper" | "com.apple.networkd_privileged" => 6,
        "com.apple.SystemConfiguration.configd"
        | "com.apple.SystemConfiguration.DNSConfiguration"
        | "com.apple.SystemConfiguration.NetworkInformation"
        | "com.apple.SystemConfiguration.IPMonitorControl"
        | "com.apple.SystemConfiguration.NetworkCategoryManager"
        | "com.apple.SystemConfiguration.USBDeviceConfig"
        | "com.apple.network.IPConfiguration"
        | "com.apple.network.EAPOLController" => 7,
        "com.apple.mobilegestalt.xpc" => 8,
        "com.apple.distributed_notifications@1v3" | "com.apple.distributed_notifications@Uv3" => 9,
        "com.apple.mobile.usermanagerd.xpc" => 10,
        "com.apple.FSEvents" => 11,
        "com.apple.PowerManagement.control"
        | "com.apple.iokit.powerdxpc"
        | "com.apple.powerui.smartchargeclient" => 12,
        "com.apple.tccd" | "com.apple.tccd.system" => 13,
        "com.apple.duetactivityscheduler" | "com.apple.dasd" | "com.apple.dasd.stats" => 14,
        "com.apple.nano.nanoregistry.paireddeviceregistry"
        | "com.apple.nano.nanoregistry.nanoregistrylaunchd" => 15,
        "com.apple.wifi.manager" | "com.apple.wifid" => 16,
        "com.apple.donotdisturb.service" | "com.apple.donotdisturbd" => 17,
        "com.apple.MobileTimer.alarmserver"
        | "com.apple.MobileTimer.timerserver"
        | "com.apple.mobiletimerd" => 18,
        "com.apple.mediaremoted.xpc" | "com.apple.mediaremoted" => 19,
        "com.apple.sessionservices" | "com.apple.liveactivitiesd" => 20,
        "com.apple.appprotectiond.read"
        | "com.apple.appprotectiond.write"
        | "com.apple.appprotectiond.guard"
        | "com.apple.appprotectiond.extensioninfo"
        | "com.apple.appprotectiond.viewsubjectinfo" => 21,
        "com.apple.SetStoreUpdateService" => 22,
        "com.apple.remindd" => 23,
        "com.apple.usernotifications.listener"
        | "com.apple.usernotificationsvendor.listener" => 24,
        _ => return None,
    };
    let spec = &NATIVE_SERVICE_PROFILES[idx];
    is_spec_index_enabled(idx).then_some((spec.canonical_service, spec.route))
}

/// Returns `true` if `launchd_label` belongs to an enabled Rust native service
/// profile and therefore should be pruned from `launchd.plist`.
pub fn is_launchd_label_replaced(label: &str) -> bool {
    for spec in NATIVE_SERVICE_PROFILES {
        if spec.launchd_labels.contains(&label) {
            return is_spec_enabled(spec);
        }
    }
    false
}

/// Human-readable summary of all enabled profile IDs (for boot diagnostics).
pub fn enabled_profile_summary() -> String {
    let ids: Vec<&str> = NATIVE_SERVICE_PROFILES
        .iter()
        .filter(|s| is_spec_enabled(s))
        .map(|s| s.id)
        .collect();
    ids.join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_profile_enables_timed_by_default() {
        assert_eq!(
            resolve_mach_service("com.apple.timed.xpc"),
            Some(("com.apple.timed.xpc", NativeServiceRoute::Timed))
        );
        assert!(is_launchd_label_replaced("com.apple.timed"));
        assert!(!is_launchd_label_replaced("com.apple.SpringBoard"));
    }

    #[test]
    fn all_profile_entries_have_non_empty_metadata() {
        for spec in NATIVE_SERVICE_PROFILES {
            assert!(!spec.id.is_empty());
            assert!(spec.env_var.starts_with("HM_NATIVE_"));
            assert!(!spec.mach_services.is_empty());
            assert!(!spec.launchd_labels.is_empty());
        }
    }

    #[test]
    fn runtime_override_toggles_rust_and_native_live() {
        let orig = resolve_mach_service("com.apple.dnssd.service").is_some();
        let _ = set_runtime_override("dnssd", Some(true)).unwrap();
        assert_eq!(
            resolve_mach_service("com.apple.dnssd.service"),
            Some(("com.apple.dnssd.service", NativeServiceRoute::Dnssd))
        );
        assert!(format_profiles_report(Some("dnssd")).contains("rust"));
        let _ = set_runtime_override("com.apple.dnssd.service", Some(false)).unwrap();
        assert_eq!(resolve_mach_service("com.apple.dnssd.service"), None);
        assert!(format_profiles_report(Some("dnssd")).contains("native"));
        let _ = set_runtime_override("dnssd", None).unwrap();
        assert_eq!(
            resolve_mach_service("com.apple.dnssd.service").is_some(),
            orig
        );
    }
}
