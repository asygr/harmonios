use super::super::abi::Errno;
use super::super::{sysctl, Process};
use super::{
    apply_pending_spawn_ports, is_shared_text_active, kernel, mark_process_exited,
    register_process, reset_for_boot, seed_simulator_boot_preferences, set_full_spawner,
    set_va_slot_capacity, stash_exec_handoff_state, va_slot_capacity, wait_if_suspended, VpmCred,
    VpmProcEntry, VpmSpawnSpec,
};
use std::ffi::{c_char, CStr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

// ============================================================================
// C-ABI Exports for Native VPM Simulator Host Launcher
// ============================================================================

#[no_mangle]
pub extern "C" fn hm_vpm_reset_for_boot() {
    reset_for_boot();
}


/// Prune `LaunchDaemons` entries from `<ios_root>/System/Library/xpc/launchd.plist`
/// whose executable is not present in `ios-system-targets.json` (preserving a full
/// backup at `launchd.plist.orig`) so `launchd` immediately answers
/// `BOOTSTRAP_UNKNOWN_SERVICE` for optional uncompiled helpers (like `logd_helper`)
/// instead of handing out dead-end on-demand Mach ports that stall `logd`/`backboardd`.
///
/// # Safety
/// `ios_root_c` must be a valid NUL-terminated C string or null.
static CAMERA_PROVIDER_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn is_camera_provider_enabled() -> bool {
    CAMERA_PROVIDER_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn hm_vpm_prune_uncompiled_launchd_jobs(ios_root_c: *const c_char) -> u32 {
    if ios_root_c.is_null() {
        return 0;
    }
    let Ok(ios_root_str) = CStr::from_ptr(ios_root_c).to_str() else {
        return 0;
    };
    let ios_root = std::path::Path::new(ios_root_str);
    seed_simulator_boot_preferences(ios_root);
    let manifest_path = ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json");
    let xpc_dir = ios_root.join("System/Library/xpc");
    let cache_path = xpc_dir.join("launchd.plist");
    if !manifest_path.is_file() || !cache_path.is_file() {
        return 0;
    }
    let Ok(manifest_raw) = std::fs::read_to_string(&manifest_path) else {
        return 0;
    };
    let Ok(manifest_val) = serde_json::from_str::<serde_json::Value>(&manifest_raw) else {
        return 0;
    };
    let Some(targets_arr) = manifest_val.get("targets").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut allowed = std::collections::BTreeSet::<String>::new();
    for noop in [
        "/sbin/fsck",
        "/sbin/fsck_apfs",
        "/sbin/mount",
        "/sbin/mount_apfs",
        "/sbin/umount",
        "/sbin/pfctl",
        "/usr/libexec/cc_fips_test",
        "/usr/libexec/dirs_cleaner",
        "/usr/libexec/dirhelper",
    ] {
        allowed.insert(noop.to_string());
    }
    for item in targets_arr {
        if let Some(gp) = item.get("guestPath").and_then(|v| v.as_str()) {
            allowed.insert(gp.to_string());
            if let Some(rest) = gp.strip_prefix("/System/Cryptexes/OS") {
                allowed.insert(rest.to_string());
            } else if gp.starts_with("/System/") || gp.starts_with("/usr/") {
                allowed.insert(format!("/System/Cryptexes/OS{gp}"));
            }
            // On iOS, `/usr/libexec/containermanagerd_system` is a hardlink of
            // `/usr/libexec/containermanagerd` (`--runmode=privileged`); keep
            // `com.apple.containermanagerd.system` whenever `containermanagerd` is built.
            if gp == "/usr/libexec/containermanagerd" {
                allowed.insert("/usr/libexec/containermanagerd_system".to_string());
                allowed.insert("/System/Cryptexes/OS/usr/libexec/containermanagerd_system".to_string());
            }
        }
    }
    let pkd_daemon_ready = [
        "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon",
        "System/Cryptexes/OS/System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon",
    ]
    .iter()
    .any(|rel| ios_root.join(rel).is_file());
    let (wallpaper_enabled, widgets_enabled) = {
        let cfg_path = ios_root.join("System/Library/Caches/harmonios/features.json");
        let parsed = std::fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let wp = parsed
            .as_ref()
            .and_then(|v| v.get("wallpaperEnabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let wg = parsed
            .as_ref()
            .and_then(|v| v.get("widgetsEnabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        (wp, wg)
    };
    let camera_enabled = ios_root
        .join("System/Library/MediaCapture/ISP.mediacapture")
        .is_file();
    CAMERA_PROVIDER_ENABLED.store(camera_enabled, std::sync::atomic::Ordering::Relaxed);
    let tv_launcher = sysctl::tv_guest().map(|guest| guest.launcher());
    let stamp_path = xpc_dir.join(if tv_launcher.is_some() {
        ".launchd.compiled_only_tv1"
    } else {
        ".launchd.compiled_only_v80"
    });
    let cur_cache_len = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
    crate::services::profile::load_persisted_overrides(ios_root);
    let mut native_profile = crate::services::profile::enabled_profile_summary();
    if sysctl::is_watchos() {
        // Re-prune existing Watch instances from launchd.plist.orig.
        native_profile.push_str(";watch_nfc=off");
    }
    let stamp_expected = format!(
        "targets={};cache_len={};pkd_ready={};assistive=1;wallpaper={};widgets={};camera={};boot_fast=19;native={}\n",
        targets_arr.len(),
        cur_cache_len,
        u8::from(pkd_daemon_ready),
        u8::from(wallpaper_enabled),
        u8::from(widgets_enabled),
        u8::from(camera_enabled),
        native_profile
    );
    if std::fs::read_to_string(&stamp_path)
        .map(|s| s == stamp_expected)
        .unwrap_or(false)
    {
        return 0;
    }
    let orig_path = xpc_dir.join("launchd.plist.orig");
    // If `prepareSimulator` refreshed `launchd.plist` with a larger unpruned copy,
    // refresh `launchd.plist.orig` as well so we prune from the latest firmware cache.
    let orig_len = std::fs::metadata(&orig_path).map(|m| m.len()).unwrap_or(0);
    if !orig_path.is_file() || cur_cache_len > orig_len {
        let _ = std::fs::copy(&cache_path, &orig_path);
    }
    // Re-read from `launchd.plist.orig` when available so updated pruning rules
    // apply cleanly without accumulating stale removals from older stamps.
    let source_path = if orig_path.is_file() {
        &orig_path
    } else {
        &cache_path
    };
    let Ok(val) = plist::Value::from_file(source_path) else {
        return 0;
    };
    let Some(mut doc) = val.into_dictionary() else {
        return 0;
    };
    // hardware drivers absent on non-Apple SoCs, Watch/Vision companion services, always-crashing
    // daemons, telemetry/proactive/Duet schedulers, and non-essential services that cause boot
    // storms and exhaust VPM VA slots. Daemons that live clients retry-loop on or that wallpaper /
    // widgets / Control Center / Settings depend on (`dasd`, `chronod`, `duetexpertd`,
    // `mobileassetd`, `siriactionsd`, `linkd`, `mediaremoted`, `donotdisturbd`,
    // `intelligentroutingd`, `generativeexperiencesd`, `assistantd`, `locationd`, `sharingd`,
    // `liveactivitiesd`, `nanoregistryd`, `videocodecd`, etc.) are intentionally NOT disabled and
    // stay on-demand (or eager in `EAGER_CORE_BOOT_LABELS`).
    const DISABLED_HARDWARE_OR_TELEMETRY_LABELS: &[&str] = &[
        // Absent SEP DRM, IOWatchdog, NVMe panic dump, CoreDevice TCP pairing.
        "com.apple.fairplayd.H2",
        "com.apple.fairplayd.A2",
        "com.apple.CoreAuthentication.daemon",
        "com.apple.communicationtrustd",
        "com.apple.watchdogd",
        "com.apple.DumpPanic",
        "com.apple.dt.remotepairingdeviced",
        "com.apple.BlueTool",
        // Apple Watch / Vision / companion sync.
        "com.apple.nanoprefsyncd.2",
        "com.apple.wcd",
        "com.apple.pairedsyncd",
        "com.apple.bulletindistributord",
        "com.apple.brook.brookcompaniond",
        "com.apple.nanophone",
        "com.apple.magicswitchd.companion",
        "com.apple.companioninferenceserviced",
        "com.apple.replicatord",
        "com.apple.nanotimekitcompaniond",
        "com.apple.watchpresenced",
        "com.apple.visioncompaniond",
        // Hearing accessibility (spin-loops without Bluetooth/cloudpaird).
        "com.apple.accessibility.heard",
        // Hardware / firmware / accessory / UWB / NFC / camera ISP updaters.
        "com.apple.iomfb_bics_daemon",
        "com.apple.iomfb_fdr_loader",
        "com.apple.mtmergeprops",
        "com.apple.batterytrapd",
        "com.apple.peakpowermanagerd",
        "com.apple.accessoryupdaterd",
        "com.apple.driverkitd",
        "com.apple.appleh13camerad",
        "com.apple.dietappleh13camerad",
        "com.apple.uarpassetmanagerd",
        "com.apple.uarpd",
        "com.apple.uarphidd",
        "com.apple.uarppersonalizationd",
        "com.apple.usbsmartcardreaderd",
        "com.apple.retimerd",
        "com.apple.ioupsd",
        "com.apple.wifiFirmwareLoader",
        "com.apple.corerepaird",
        "com.apple.sensorkitd",
        "com.apple.SensorKitALSHelper",
        "com.apple.facemetricsd",
        "com.apple.nearbyd",
        "com.apple.wirelessinsightsd",
        "com.apple.accessoryd",
        "com.apple.caraccessoryd",
        "com.apple.dockaccessoryd",
        "com.apple.nfcd",
        "com.apple.ACCHWComponentAuthService",
        // Hardware-absent daemons on HarmonyOS (no FaceID/SEP/baseband/Apple BT/WiFi driver):
        // leaving `biometrickitd.pearl` registered stalls SpringBoard main thread on `com.apple.pearld`.
        "com.apple.biometrickitd.pearl",
        "com.apple.biometrickitd",
        // WirelessRadioManager and aonsensed stay enableds:
        // wifid storms on com.apple.aonsensed.xpc and defers scans without
        // the radio coex manager, leaving Settings' "Other Networks" empty.
        "com.apple.seld",
        "com.apple.PerfPowerServices",
        "com.apple.powerexceptionsd",
        "com.apple.dhcp6d",
        "com.apple.sntpd",
        "com.apple.ClarityBoard",
        "com.apple.checkerboard",
        "com.apple.devicerecoveryassistant",
        "com.apple.manageddeviced",
        "com.apple.sleepd",
        "com.apple.datamigrator",
        "com.apple.datamigratorhelper",
        "com.apple.misagent",
        "com.apple.DiskArbitration.diskarbitrationd",
        "com.apple.diskarbitrationd",
        "com.apple.audiomxd",
        "com.apple.locationd",
        "com.apple.geod",
        // Disabled until assistantd's libdispatch worker fault (c+0x2eb0c178) is resolved;
        // enabling assistantd currently deadlocks SpringBoard on com.apple.assistant.settings.
        "com.apple.assistantd",
        "com.apple.videocodecd",
        // OTA / crash reporters / setup buddy / iPad pointer UI.
        "com.apple.OTACrashCopier",
        "com.apple.mobile.softwareupdated",
        "com.apple.softwareupdateservicesd",
        "com.apple.DumpBasebandCrash",
        "com.apple.terminusd",
        "com.apple.purplebuddy.budd",
        "com.apple.PointerUI.pointeruid",
        // Pure telemetry, analytics, and diagnostic uploaders.
        "com.apple.osanalytics.osanalyticshelper",
        "com.apple.GSSCred",
        "com.apple.osanalytics.osanalyticshelper.agent",
        "com.apple.analyticsagent",
        "com.apple.audioanalyticsd",
        "com.apple.ecosystemanalyticsd",
        "com.apple.geoanalyticsd",
        "com.apple.inputanalyticsd",
        "com.apple.wifianalyticsd",
        "com.apple.cloudtelemetryd",
        "com.apple.hangtelemetryd",
        "com.apple.libsqlite3.dbtelemetryd",
        "com.apple.usbctelemetryd",
        "com.apple.rtcreportingd",
        "com.apple.diagnosticspushd",
        "com.apple.logd_reporter",
        "com.apple.signpost.signpost_reporter",
        "com.apple.systemstats.microstackshot_periodic",
        "com.apple.nand.aspcarry",
        "com.apple.proactiveeventtrackerd",
        "com.apple.Maps.geocorrectiond",
        "com.apple.ap.adprivacyd",
        // Background Duet / proactive / AI / Fitness+ schedulers that trigger boot storms.
        // Keep `com.apple.biomed` on-demand so native `dasd` (BiomeStorage) can check in
        // and schedule PosterBoard's boot-time wallpaper tasks.
        "com.apple.contextstored",
        "com.apple.coreduetd",
        "com.apple.suggestd",
        "com.apple.siriknowledged",
        "com.apple.modelcatalogd",
        "com.apple.modelmanagerd",
        "com.apple.visualintelligenced",
        "com.apple.spotlightknowledged",
        "com.apple.spotlightknowledged.updater",
        "com.apple.parsecd",
        "com.apple.triald",
        "com.apple.fitcore",
        "com.apple.fitcore.session",
        "com.apple.activityawardsd",
        "com.apple.activitysharingd",
        // HomeKit / Thread / Siri Speech / MicroLocation.
        "com.apple.homed",
        "com.apple.ThreadCommissionerService",
        "com.apple.sirittsd",
        "com.apple.corespeechd",
        "com.apple.ospredictiond",
        "com.apple.milod",
        // Cellular / Telephony / FaceTime / iMessage / Voicemail.
        "com.apple.CommCenter",
        "com.apple.CommCenterMobileHelper",
        "com.apple.telephonyutilities.callservicesd",
        "com.apple.callverificationd",
        "com.apple.voicemail.vmd",
        "com.apple.imagent",
        "com.apple.transparencyd",
        "com.apple.StatusKitAgent",
        "com.apple.sociallayerd",
        "com.apple.cmfsyncagent",
        // iCloud / Push / Store / TV / GameCenter / Wallet / Finance.
        "com.apple.backupd",
        "com.apple.ind",
        "com.apple.ndoagent",
        "com.apple.devicecheckd",
        "com.apple.amsengagementd",
        "com.apple.watchlistd",
        "com.apple.videosubscriptionsd",
        "com.apple.gamed",
        "com.apple.gamepolicyd",
        "com.apple.passd",
        "com.apple.seserviced",
        "com.apple.frauddefensed",
        // Routine / Maps Push / Health.
        "com.apple.routined",
        "com.apple.Maps.mapspushd",
        "com.apple.healthd",
        // Screen Time / Family Controls / MDM / Device Configuration.
        "com.apple.ScreenTimeSettingsAgent",
        "com.apple.UsageTrackingAgent",
        "com.apple.FamilyControlsAgent",
        "com.apple.ManagedSettingsAgent",
        "com.apple.familycircled",
        "com.apple.askpermissiond",
        "com.apple.deviceconfigurationd",
        "com.apple.DeviceConfigurationAgent",
        "com.apple.appmanagedfeaturesd",
        // Continuity / CarPlay / External Accessories / Telemetry / Indexers.
        "com.apple.rapportd",
        "com.apple.cloudpaird",
        "com.apple.coreservices.useractivityd",
        "com.apple.carkitd",
        "com.apple.deviceaccessd",
        "com.apple.bluetoothuserd",
        "com.apple.wifip2pd",
        "com.apple.MobileInternetSharing",
        "com.apple.analyticsd",
        "com.apple.privacyaccountingd",
        "com.apple.batteryintelligenced",
        "com.apple.powerexperienced",
        "com.apple.remoted",
        "com.apple.centaurid",
        "com.apple.networkserviceproxy",
        "com.apple.symptomsd",
        "com.apple.pfd",
        "com.apple.mediaanalysisd",
        // Spotlight / Accessibility / Background indexers.
        "com.apple.searchd",
        "com.apple.AccessibilityUIServer",
        "com.apple.accessibility.axassetsd",
        "com.apple.corespotlightservice",
        "com.apple.spotlight.IndexAgent",
        "com.apple.siriappintentsd",
        "com.apple.remoteappintentsd",
        "com.apple.contacts.postersyncd",
        "com.apple.contacts.donation-agent",
        "com.apple.assetsd.nebulad",
        "com.apple.uiintelligencesupport.agent",
        "com.apple.email.maild",
    ];
    // Strict allowlist of core boot daemons allowed to keep eager RunAtLoad/KeepAlive
    // at second 0. Every other compiled daemon stays on-demand via its MachServices,
    // keeping VMA count and RSS lean for 120 FPS single-process VPM.
    const EAGER_CORE_BOOT_LABELS: &[&str] = &[
        "com.apple.SpringBoard",
        "com.apple.Carousel",
        "com.apple.backboardd",
        "com.apple.runningboardd",
        "com.apple.containermanagerd",
        "com.apple.containermanagerd.system",
        "com.apple.mobile.keybagd",
        "com.apple.mobile.usermanagerd",
        "com.apple.lsd",
        "com.apple.cfprefsd.xpc.daemon",
        "com.apple.chronod",
        "com.apple.dasd",
        "com.apple.iconservices.iconservicesagent",
        "com.apple.pluginkit.pkd",
        // Guaranteed-every-boot SpringBoard sync-XPC dependencies: launch in
        // parallel at t=1.8s across all 12 cores instead of serially blocking
        // SpringBoard for ~15s (zero extra VA slots or RAM).
        "com.apple.PosterBoard",
        "com.apple.distnoted.xpc.daemon",
        "com.apple.powerd",
        "com.apple.configd",
        "com.apple.mobilegestalt.xpc",
        "com.apple.nehelper",
        "com.apple.localizationswitcherd",
        "com.apple.systemstatusd",
        "com.apple.mobileactivationd",
        "com.apple.accountsd",
        "com.apple.tccd",
        "com.apple.securityd",
        "com.apple.trustd",
        "com.apple.mDNSResponder.reloaded",
        "com.apple.usernotificationsd",
        "com.apple.managedconfiguration.profiled",
        "com.apple.coreservicesd",
        "com.apple.splashboard",
        "com.apple.TextInput.kbd",
        "com.apple.donotdisturbd",
        "com.apple.chronod",
    ];
    let mut removed = 0u32;
    for section in ["LaunchDaemons", "LaunchAgents", "XPCServices"] {
        let Some(lds) = doc
            .get_mut(section)
            .and_then(plist::Value::as_dictionary_mut)
        else {
            continue;
        };
        let keys: Vec<String> = lds.keys().cloned().collect();
        for key in keys {
            let (should_remove, should_defer) = {
                let Some(job) = lds.get(&key).and_then(plist::Value::as_dictionary) else {
                    continue;
                };
                let label = job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let is_pkd = label == "com.apple.pluginkit.pkd"
                    || label == "com.apple.pkd"
                    || key.contains("com.apple.pluginkit.pkd");
                let is_wallpaper_job = label == "com.apple.PosterBoard"
                    || label.contains("PosterBoard")
                    || key.contains("PosterBoard")
                    || key.contains("MercuryPoster")
                    || key.contains("CollectionsPoster")
                    || key.contains("PosterPlatformSupportBundleService");
                let is_widget_job = label == "com.apple.chronod"
                    || label.contains("WidgetRenderer")
                    || key.contains("com.apple.chronod")
                    || key.contains("WidgetRenderer")
                    || key.contains("WeatherWidget")
                    || key.contains("CalendarWidgetExtension");
                let is_camera_job = label == "com.apple.cameracaptured"
                    || key.contains("com.apple.cameracaptured");
                let is_shared_text_blocked = false;
                let is_watch = sysctl::is_watchos();
                const WATCH_OWN_LABELS: &[&str] = &[
                    "com.apple.nanoprefsyncd.2",
                    "com.apple.wcd",
                    "com.apple.pairedsyncd",
                    "com.apple.bulletindistributord",
                    "com.apple.nanophone",
                    "com.apple.companioninferenceserviced",
                    "com.apple.nanotimekitcompaniond",
                    "com.apple.watchpresenced",
                ];
                // Mach timebase, locationd expects watch motion sensors not present in the
                // virtual registry, and passd/phone-only services are disabled on watchOS.
                const WATCH_DISABLED_LABELS: &[&str] = &[
                    "com.apple.deviceconfigurationd",
                    "com.apple.DeviceConfigurationAgent",
                    "com.apple.accessoryd",
                    "com.apple.biomed",
                    "com.apple.searchd",
                    "com.apple.spotlight.IndexAgent",
                    "com.apple.homed",
                    "com.apple.rapportd",
                    "com.apple.healthlited",
                    "com.apple.locationd",
                    "com.apple.passd",
                    // With nfcd and passd absent, the Watch wallet companion repeatedly
                    // traps and restarts when Carousel handles the side button.
                    "com.apple.nanopassd",
                    "com.apple.CommCenterGizmo",
                ];
                let bt_missing_firmware = label == "com.apple.bluetoothd"
                    && !ios_root
                        .join("usr/share/firmware/bluetooth")
                        .read_dir()
                        .ok()
                        .is_some_and(|mut d| d.next().is_some());
                let native_replaced =
                    crate::services::profile::is_launchd_label_replaced(label)
                        || crate::services::profile::is_launchd_label_replaced(key.as_str());
                let watch_disabled = is_watch && WATCH_DISABLED_LABELS.contains(&label);
                let label_disabled = native_replaced
                    || watch_disabled
                    || bt_missing_firmware
                    || (DISABLED_HARDWARE_OR_TELEMETRY_LABELS.contains(&label)
                        && !(is_watch && WATCH_OWN_LABELS.contains(&label)));
                let key_disabled = (!pkd_daemon_ready && is_pkd)
                    || (!wallpaper_enabled && is_wallpaper_job)
                    || (!widgets_enabled && is_widget_job)
                    || (!camera_enabled && is_camera_job)
                    || is_shared_text_blocked
                    || (section != "XPCServices" && label_disabled);
                if key_disabled {
                    (true, false)
                } else {
                    let prog = job
                        .get("Program")
                        .and_then(plist::Value::as_string)
                        .filter(|s| s.starts_with('/'))
                        .or_else(|| {
                            job.get("ProgramArguments")
                                .and_then(plist::Value::as_array)
                                .and_then(|a| a.first())
                                .and_then(plist::Value::as_string)
                                .filter(|s| s.starts_with('/'))
                        });
                    let remove = match prog {
                        Some(p) => {
                            if section == "XPCServices" {
                                !allowed.contains(p) && !p.starts_with("/Applications/")
                            } else {
                                !allowed.contains(p)
                            }
                        }
                        None => {
                            if section == "XPCServices" {
                                // `XPCServices` entries in `launchd.plist` are often keyed
                                // by bundle path (`/.../extensionkitservice.xpc`) with
                                // `_executablePath`, `BundleProgram`, or
                                // `_infoPlist.CFBundleExecutable` instead of `Program`.
                                let exec_hint = job
                                    .get("_executablePath")
                                    .and_then(plist::Value::as_string)
                                    .or_else(|| {
                                        job.get("BundleProgram").and_then(plist::Value::as_string)
                                    })
                                    .or_else(|| {
                                        job.get("_infoPlist")
                                            .and_then(plist::Value::as_dictionary)
                                            .and_then(|ip| ip.get("CFBundleExecutable"))
                                            .and_then(plist::Value::as_string)
                                    });
                                let keep_xpc = match exec_hint {
                                    Some(p) if p.starts_with('/') => {
                                        allowed.contains(p) || p.starts_with("/Applications/")
                                    }
                                    Some(rel) if !rel.is_empty() && key.starts_with('/') => {
                                        let joined =
                                            format!("{}/{}", key.trim_end_matches('/'), rel);
                                        allowed.contains(&joined)
                                            || key.starts_with("/Applications/")
                                    }
                                    _ => {
                                        let prefix = format!("{}/", key.trim_end_matches('/'));
                                        allowed.contains(&key)
                                            || key.starts_with("/Applications/")
                                            || (key.starts_with('/')
                                                && allowed.iter().any(|a| a.starts_with(&prefix)))
                                    }
                                };
                                !keep_xpc
                            } else {
                                job.get("BundleProgram").is_some()
                            }
                        }
                    };
                    let defer = section != "XPCServices"
                        && !remove
                        && tv_launcher != Some(label)
                        && !EAGER_CORE_BOOT_LABELS.contains(&label);
                    (remove, defer)
                }
            };
            if should_remove {
                lds.remove(&key);
                removed += 1;
            } else if let Some(job) = lds.get_mut(&key).and_then(plist::Value::as_dictionary_mut) {
                if should_defer {
                    job.remove("RunAtLoad");
                    job.remove("KeepAlive");
                    // On iOS, weatherd relies on XPC activity and background URL session
                    // LaunchEvents to wake and refresh WeatherKit data before Weather opens
                    let keep_launch_events = !sysctl::is_watchos()
                        && job.get("Label").and_then(plist::Value::as_string)
                            == Some("com.apple.weatherd");
                    if !keep_launch_events {
                        job.remove("LaunchEvents");
                    }
                    job.remove("StartInterval");
                    job.remove("StartCalendarInterval");
                }
                if job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .is_some_and(|l| matches!(l, "com.apple.SpringBoard" | "com.apple.Carousel"))
                {
                    // Ensure launchd unconditionally respawns the system shell after
                    // backboardd restarts (e.g. iPhone Duo outer <-> inner display switch)
                    // instead of leaving the screen stuck on the spinner.
                    job.insert("KeepAlive".to_string(), plist::Value::Boolean(true));
                    job.insert("ThrottleInterval".to_string(), plist::Value::Integer(1.into()));
                }
                if job.get("Label").and_then(plist::Value::as_string) == Some("com.apple.configd")
                    && !allowed.contains("/System/Library/SystemConfiguration/IPMonitor.bundle/IPMonitor")
                    && !ios_root.join("System/Library/SystemConfiguration/IPMonitor.bundle").exists()
                {
                    if let Some(ms) = job.get_mut("MachServices").and_then(plist::Value::as_dictionary_mut) {
                        for svc in [
                            "com.apple.SystemConfiguration.NetworkInformation",
                            "com.apple.SystemConfiguration.DNSConfiguration",
                            "com.apple.SystemConfiguration.IPMonitorControl",
                            "com.apple.SystemConfiguration.NetworkCategoryManager",
                            "com.apple.SystemConfiguration.USBDeviceConfig",
                            "com.apple.network.IPConfiguration",
                            "com.apple.network.EAPOLController",
                        ] {
                            ms.remove(svc);
                        }
                    }
                }
            }
        }
    }
    // Prune uncompiled framework XPCServices inside `SystemLibraryTreeState`
    // (e.g. `com.apple.datamigrator`, `com.apple.MobileInstallationHelperService`,
    // `com.apple.ACCHWComponentAuthService`) so `launchd` immediately returns
    // `BOOTSTRAP_UNKNOWN_SERVICE` instead of stalling SpringBoard/installd/lsd
    // in 10-second ThrottleInterval loops on `posix_spawn -> ENOENT`.
    if let Some(tree) = doc
        .get_mut("SystemLibraryTreeState")
        .and_then(plist::Value::as_dictionary_mut)
    {
        for entry in tree.values_mut() {
            let Some(bundles) = entry
                .as_dictionary_mut()
                .and_then(|d| d.get_mut("_serviceBundles"))
                .and_then(plist::Value::as_array_mut)
            else {
                continue;
            };
            let before = bundles.len();
            bundles.retain(|b| {
                let Some(bd) = b.as_dictionary() else {
                    return false;
                };
                let exec = bd
                    .get("_executablePath")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let bundle_path = bd
                    .get("_bundlePath")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let bid = bd
                    .get("_infoPlist")
                    .and_then(plist::Value::as_dictionary)
                    .and_then(|ip| ip.get("CFBundleIdentifier"))
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                if DISABLED_HARDWARE_OR_TELEMETRY_LABELS
                    .iter()
                    .any(|&d| bid == d || exec.contains(d))
                {
                    return false;
                }
                if exec.starts_with('/') {
                    allowed.contains(exec) || exec.starts_with("/Applications/")
                } else if !exec.is_empty() && bundle_path.starts_with('/') {
                    let joined = format!("{}/{}", bundle_path.trim_end_matches('/'), exec);
                    allowed.contains(&joined) || bundle_path.starts_with("/Applications/")
                } else {
                    false
                }
            });
            removed += (before - bundles.len()) as u32;
        }
    }
    // Prune heavy gallery poster & boot-time ControlCenter AppExtensions in
    // single-process VPM simulator mode: spawning 15+ UIKit poster `.appex`es
    // simultaneously during first boot exhausts Linux `vm.max_map_count`
    // (`cache-data-page-map-failed`) and adds 15-20s of CPU starvation on the
    // White Apple boot screen. Keep `CollectionsPoster.appex` and
    // `MercuryPosterExtension.appex` for the default iOS 27 wallpaper.
    // Keep PosterBoard's fallback/placeholder posters (`LegacyPoster`, `LoadingPoster`,
    // `NullPoster`) alongside `CollectionsPoster` / `MercuryPosterExtension`:
    // `PBFInitialPosterHelper` falls back to `LegacyPoster.appex` during first-boot
    // LockScreen setup before `CollectionsPoster` descriptors finish reloading, and
    // pruning it leaves `switcherConfiguration == nil` (triggering `brk #0` in
    // `-[PBFPosterExtensionDataStoreXPCServiceGlue posterExtensionDataStore:didInitializeWithSwitcherConfiguration:withChanges:]`).
    // Also keep the Control Center parity ControlWidget extensions (`CalculatorWidget`,
    // `WorldClockWidget`, `LauncherControlExtension`) listed in
    // `ControlCenterUI.framework/ModuleParityControlMigrationList.plist`.
    const KEPT_CONTROL_CENTER_APPEX_SUBSTRINGS: &[&str] = &[
        "CalculatorWidget.appex",
        "WorldClockWidget.appex",
        "LauncherControlExtension.appex",
        "BarcodeScannerWidgetExtension.appex",
        "WeatherWidget.appex",
    ];
    const PRUNED_BOOT_APPEX_SUBSTRINGS: &[&str] = &[
        "UnityPosterApp.app/Extensions/",
        "GradientPoster.app/Extensions/",
        "EmojiPoster.app/Extensions/",
        "KaleidoscopePosterApp.app/Extensions/",
        "PridePosterApp.app/Extensions/",
        "WeatherPosterApp.app/Extensions/",
        "ClockPosterExtension.appex",
        "PhotosPosterProvider.appex",
        "AmbientPhotoFramePosterProvider.appex",
        "AvatarPosterExtension.appex",
        "DynamicBackgroundPosterExtension.appex",
        "GradientBackgroundPosterExtension.appex",
        "PSECollectionExtension.appex",
        "MonogramPosterExtension.appex",
        "SimpleDigitalPosterExtension.appex",
        "SimpleClockPosterExtension.appex",
        "InfographPoster.appex",
        "PhotosMemoriesPoster.appex",
        "CalendarPosterExtension.appex",
        "ImagePlaygroundPosterExtension.appex",
        "PhotosClockPoster.appex",
        "WidgetFaceExtension.appex",
        "WeatherFace.appex",
        "AccessibilityControlsExtension.appex",
        "ToggleAirplaneModeExtension.appex",
        "MusicRecognitionControls.appex",
        "pivtoken.appex",
        "secelemtoken.appex",
        "Widget.appex",
        "Widgets.appex",
        "WidgetsExtension.appex",
        "WidgetExtension.appex",
        "WidgetPeople.appex",
        "NewsTag.appex",
    ];
    for ext_section in ["AppExtensions", "AppRemovalServices"] {
        if let Some(exts) = doc
            .get_mut(ext_section)
            .and_then(plist::Value::as_dictionary_mut)
        {
            let keys: Vec<String> = exts.keys().cloned().collect();
            for key in keys {
                let kept_cc = KEPT_CONTROL_CENTER_APPEX_SUBSTRINGS
                    .iter()
                    .any(|pat| key.contains(pat) && (widgets_enabled || *pat != "WeatherWidget.appex"));
                if !kept_cc
                    && PRUNED_BOOT_APPEX_SUBSTRINGS
                        .iter()
                        .any(|pat| key.contains(pat))
                {
                    exts.remove(&key);
                    removed += 1;
                    continue;
                }
                let keep = exts
                    .get(&key)
                    .and_then(plist::Value::as_dictionary)
                    .map(|d| {
                        let exec = d
                            .get("_executablePath")
                            .and_then(plist::Value::as_string)
                            .or_else(|| {
                                d.get("_infoPlist")
                                    .and_then(plist::Value::as_dictionary)
                                    .and_then(|ip| ip.get("CFBundleExecutable"))
                                    .and_then(plist::Value::as_string)
                            });
                        match exec {
                            Some(p) if p.starts_with('/') => allowed.contains(p),
                            Some(rel) if !rel.is_empty() => {
                                let joined = format!("{}/{}", key.trim_end_matches('/'), rel);
                                allowed.contains(&joined)
                            }
                            _ => false,
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    exts.remove(&key);
                    removed += 1;
                }
            }
        }
    }
    if plist::Value::Dictionary(doc)
        .to_file_binary(&cache_path)
        .is_ok()
    {
        let new_cache_len = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
        let stamp_final = format!(
            "targets={};cache_len={};pkd_ready={};assistive=1;wallpaper={};widgets={};camera={};boot_fast=19;native={}\n",
            targets_arr.len(),
            new_cache_len,
            u8::from(pkd_daemon_ready),
            u8::from(wallpaper_enabled),
            u8::from(widgets_enabled),
            u8::from(camera_enabled),
            native_profile
        );
        let _ = std::fs::write(&stamp_path, stamp_final);
    }
    removed
}

/// # Safety
/// `executable` must be a valid NUL-terminated C string or null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_register_process(
    pid: u32,
    ppid: u32,
    uid: u32,
    gid: u32,
    executable: *const c_char,
) {
    let exe = if executable.is_null() {
        "guest"
    } else {
        CStr::from_ptr(executable).to_str().unwrap_or("guest")
    };
    register_process(pid, ppid, uid, gid, exe);
}

/// # Safety
/// `process` must point to a valid mutable `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_stash_exec_state(process: *mut Process) -> bool {
    if let Some(p) = process.as_mut() {
        stash_exec_handoff_state(p)
    } else {
        false
    }
}

/// # Safety
/// `process` must point to a valid mutable `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_apply_spawn_ports(process: *mut Process) {
    if let Some(p) = process.as_mut() {
        apply_pending_spawn_ports(p);
    }
}

/// # Safety
/// `process` must point to a valid `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_wait_if_suspended(process: *const Process) {
    if let Some(p) = process.as_ref() {
        wait_if_suspended(p.pid, &p.stopping);
    }
}

#[no_mangle]
pub extern "C" fn hm_vpm_mark_process_exited(pid: u32, status: i32) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    unsafe {
        extern "C" {
            fn hm_probe_cleanup_pid(pid: u32);
        }
        hm_probe_cleanup_pid(pid);
    }
    mark_process_exited(pid, status);
}

pub type HmCFullSpawnCallback = unsafe extern "C" fn(
    pid: u32,
    ppid: u32,
    setexec: bool,
    start_suspended: bool,
    uid: u32,
    gid: u32,
    executable: *const c_char,
    container: *const c_char,
    argv_json: *const c_char,
    envp_json: *const c_char,
) -> i32;

static C_FULL_SPAWNER: AtomicU32 = AtomicU32::new(0);
static C_FULL_SPAWNER_FN: Mutex<Option<HmCFullSpawnCallback>> = Mutex::new(None);

pub fn spawn_direct_guest(executable: &str, argv: Vec<String>) -> Result<u32, String> {
    let k = kernel();
    let spawner = {
        let t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        t.full_spawner.clone()
    }
    .ok_or_else(|| "VPM full spawner not registered".to_string())?;

    let gpath = executable.to_string();
    let argv_final = if argv.is_empty() {
        vec![gpath.clone()]
    } else {
        argv
    };
    let spec = {
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        let allocated_pid = t.next_pid;
        t.next_pid += 1;
        let cred = VpmCred::mobile();
        let mut child_entry = VpmProcEntry::new(allocated_pid, 1, cred, &gpath);
        child_entry.pgid = allocated_pid;
        child_entry.sid = allocated_pid;
        t.procs.insert(allocated_pid, child_entry);
        k.proc_epoch.fetch_add(1, Ordering::AcqRel);
        k.proc_cv.notify_all();
        VpmSpawnSpec {
            pid: allocated_pid,
            ppid: 1,
            setexec: false,
            start_suspended: false,
            cloexec_default: false,
            executable: gpath,
            argv: argv_final,
            envp: Vec::new(),
            container: String::new(),
            cred,
            persona: 0,
            bootstrap_port: None,
            registered_ports: [None, None, None],
            file_actions: Vec::new(),
        }
    };

    match spawner(&spec) {
        Ok(pid) => Ok(pid),
        Err(errno) => {
            mark_process_exited(spec.pid, -1);
            Err(format!("errno={errno}"))
        }
    }
}

#[no_mangle]
pub extern "C" fn hm_vpm_set_c_full_spawner(cb: Option<HmCFullSpawnCallback>) {
    {
        let mut slot = C_FULL_SPAWNER_FN.lock().unwrap_or_else(|e| e.into_inner());
        *slot = cb;
    }
    if cb.is_some() {
        C_FULL_SPAWNER.store(1, Ordering::Release);
        set_full_spawner(Some(Arc::new(|spec: &VpmSpawnSpec| -> Result<u32, u32> {
            let cb = {
                let slot = C_FULL_SPAWNER_FN.lock().unwrap_or_else(|e| e.into_inner());
                (*slot).ok_or(Errno::Enosys.code())?
            };
            let exe_c = std::ffi::CString::new(spec.executable.as_str()).unwrap_or_default();
            let cont_c = std::ffi::CString::new(spec.container.as_str()).unwrap_or_default();
            let argv_s = serde_json::to_string(&spec.argv).unwrap_or_else(|_| "[]".into());
            let envp_s = serde_json::to_string(&spec.envp).unwrap_or_else(|_| "[]".into());
            let argv_c = std::ffi::CString::new(argv_s).unwrap_or_default();
            let envp_c = std::ffi::CString::new(envp_s).unwrap_or_default();
            let rc = unsafe {
                cb(
                    spec.pid,
                    spec.ppid,
                    spec.setexec,
                    spec.start_suspended,
                    spec.cred.euid,
                    spec.cred.egid,
                    exe_c.as_ptr(),
                    cont_c.as_ptr(),
                    argv_c.as_ptr(),
                    envp_c.as_ptr(),
                )
            };
            if rc == 0 {
                Ok(spec.pid)
            } else {
                Err(rc.unsigned_abs())
            }
        })));
    } else {
        C_FULL_SPAWNER.store(0, Ordering::Release);
        set_full_spawner(None);
    }
}

pub type HmCKillCallback = unsafe extern "C" fn(pid: u32, sig: i32);

static C_KILL_FN: Mutex<Option<HmCKillCallback>> = Mutex::new(None);

#[no_mangle]
pub extern "C" fn hm_vpm_set_c_kill_handler(cb: Option<HmCKillCallback>) {
    let mut slot = C_KILL_FN.lock().unwrap_or_else(|e| e.into_inner());
    *slot = cb;
}

#[no_mangle]
pub extern "C" fn hm_vpm_set_va_slot_capacity(
    shared_text_active: bool,
    used_slots: u32,
    max_slots: u32,
) {
    set_va_slot_capacity(shared_text_active, used_slots, max_slots);
}

#[no_mangle]
pub extern "C" fn hm_vpm_is_shared_text_active() -> bool {
    is_shared_text_active()
}

#[no_mangle]
pub extern "C" fn hm_vpm_va_slots_used() -> u32 {
    va_slot_capacity().used_slots
}

#[no_mangle]
pub extern "C" fn hm_vpm_va_slots_max() -> u32 {
    va_slot_capacity().max_slots
}

pub(super) fn notify_c_kill(pid: u32, sig: i32) {
    let cb = {
        let slot = C_KILL_FN.lock().unwrap_or_else(|e| e.into_inner());
        *slot
    };
    if let Some(f) = cb {
        unsafe { f(pid, sig) };
    }
}

