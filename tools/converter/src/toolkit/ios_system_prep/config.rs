use super::super::{ipsw_fs, Result};
use std::fs;
use std::path::Path;

pub(super) const LAUNCHD_PRUNE_VERSION: &str = "p1-2-v14\n";
pub(super) const REGISTRY_VERSION_PHONE: &str = "6\n";

pub(super) const WATCH_KEEP_LABELS: &[&str] = &["com.apple.Carousel"];

pub(super) const WATCH_OWN_LABELS: &[&str] = &[
    "com.apple.nanoprefsyncd.2",
    "com.apple.wcd",
    "com.apple.pairedsyncd",
    "com.apple.bulletindistributord",
    "com.apple.nanophone",
    "com.apple.companioninferenceserviced",
    "com.apple.nanotimekitcompaniond",
    "com.apple.watchpresenced",
];

pub(super) const WATCH_DISABLED_LABELS: &[&str] = &[
    "com.apple.accessoryd",
    "com.apple.biomed",
    "com.apple.searchd",
    "com.apple.spotlight.IndexAgent",
    "com.apple.homed",
    "com.apple.rapportd",
    "com.apple.healthlited",
    "com.apple.locationd",
];

pub(super) fn is_watchos_root(ios_root: &Path) -> bool {
    let sv_path = ios_root.join("System/Library/CoreServices/SystemVersion.plist");
    plist::Value::from_file(&sv_path)
        .ok()
        .and_then(plist::Value::into_dictionary)
        .and_then(|d| {
            d.get("ProductName")
                .and_then(plist::Value::as_string)
                .map(|s| s == "Watch OS")
        })
        .unwrap_or(false)
}

/// Core system daemons whose `launchd.plist` definitions keep eager `RunAtLoad`/`KeepAlive`/`LaunchEvents`.
pub const LAUNCHD_CORE_KEEP_LABELS: &[&str] = &[
    "com.apple.SpringBoard",
    "com.apple.backboardd",
    "com.apple.runningboardd",
    "com.apple.logd",
    "com.apple.UserEventAgent-System",
    "com.apple.containermanagerd",
    "com.apple.containermanagerd.system",
    "com.apple.configd",
    "com.apple.distnoted.xpc.daemon",
    "com.apple.fseventsd",
    "com.apple.mobile.keybagd",
    "com.apple.mobile.usermanagerd",
    "com.apple.MobileFileIntegrity",
    "com.apple.powerd",
    "com.apple.powerexceptionsd",
    "com.apple.timed",
    "com.apple.syslogd",
    "com.apple.securityd",
    "com.apple.tccd",
    "com.apple.trustd",
    "com.apple.notifyd",
    "com.apple.cfprefsd.xpc.daemon.system",
    "com.apple.lsd",
    "com.apple.mDNSResponder.reloaded",
    "com.apple.audiomxd",
    "com.apple.iconservices.iconservicesagent",
    "com.apple.pluginkit.pkd",
    "com.apple.fonts.fontservicesd",
    "com.apple.filesystems.apfs_iosd",
    "com.apple.ClarityBoard",
    "com.apple.checkerboard",
    "com.apple.devicerecoveryassistant",
    "com.apple.dhcp6d",
    "com.apple.sntpd",
    "com.apple.bluetoothd",
    "com.apple.wifid",
    "com.apple.WirelessRadioManager",
    "com.apple.PerfPowerServices",
    "com.apple.seld",
    "com.apple.aonsensed",
];

pub const LAUNCHD_EAGER_LABELS: &[&str] = &["com.apple.chronod"];

pub const LAUNCHD_REENABLED_LABELS: &[&str] = &[
    "com.apple.videocodecd",
    "com.apple.nanoregistryd",
    "com.apple.nanoregistrylaunchd",
    "com.apple.dasd",
    "com.apple.assistantd",
    "com.apple.chronod",
    "com.apple.locationd",
    "com.apple.mobile.lockdown",
    "com.apple.sharingd",
    "com.apple.donotdisturbd",
    "com.apple.liveactivitiesd",
    "com.apple.photoanalysisd",
    "com.apple.systemstatusd",
    "com.apple.mobilegestalt.xpc",
    "com.apple.sleepd",
    // WidgetKit `CHSIntentReference(intent:)` (ControlAction.swift:58) resolves AppIntents
    // metadata through `com.apple.linkd.registry` / `.autoShortcut`; without linkd every
    // widget/control extension traps with `nilError` and widgets render blank.
    "com.apple.linkd",
    // Keep user-space auth, account, and device identity services enabled on demand.
    "com.apple.absd",
    "com.apple.adid",
    "com.apple.akd",
    "com.apple.amsaccountsd",
    "com.apple.appleaccountd",
    "com.apple.appleidsetupd",
    "com.apple.appstored",
    "com.apple.apsd",
    "com.apple.cdpd",
    "com.apple.cloudd",
    "com.apple.ctkd",
    "com.apple.fairplaydeviceidentityd",
    "com.apple.followupd",
    "com.apple.identityservicesd",
    "com.apple.imagent",
    "com.apple.itunesstored",
    "com.apple.syncdefaultsd",
];

pub const LAUNCHD_DISABLED_LABELS: &[&str] = &[
    "com.apple.fairplayd.H2",
    "com.apple.watchdogd",
    "com.apple.DumpPanic",
    "com.apple.dt.remotepairingdeviced",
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
    "com.apple.accessibility.heard",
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
    "com.apple.OTACrashCopier",
    "com.apple.mobile.softwareupdated",
    "com.apple.DumpBasebandCrash",
    "com.apple.terminusd",
    "com.apple.osanalytics.osanalyticshelper",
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
    "com.apple.biomed",
    "com.apple.contextstored",
    "com.apple.coreduetd",
    "com.apple.duetexpertd",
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
    "com.apple.homed",
    "com.apple.ThreadCommissionerService",
    "com.apple.sirittsd",
    "com.apple.corespeechd",
    "com.apple.generativeexperiencesd",
    "com.apple.siriactionsd",
    "com.apple.ospredictiond",
    "com.apple.intelligentroutingd",
    "com.apple.milod",
    "com.apple.CommCenter",
    "com.apple.CommCenterMobileHelper",
    "com.apple.telephonyutilities.callservicesd",
    "com.apple.callverificationd",
    "com.apple.voicemail.vmd",
    "com.apple.transparencyd",
    "com.apple.StatusKitAgent",
    "com.apple.sociallayerd",
    "com.apple.cmfsyncagent",
    "com.apple.backupd",
    "com.apple.ind",
    "com.apple.ndoagent",
    "com.apple.devicecheckd",
    "com.apple.amsengagementd",
    "com.apple.bookassetd",
    "com.apple.jetpackassetd",
    "com.apple.watchlistd",
    "com.apple.videosubscriptionsd",
    "com.apple.gamed",
    "com.apple.gamepolicyd",
    "com.apple.passd",
    "com.apple.financed",
    "com.apple.seserviced",
    "com.apple.frauddefensed",
    "com.apple.routined",
    "com.apple.Maps.mapspushd",
    "com.apple.findmy.findmylocated",
    "com.apple.icloud.findmydeviced",
    "com.apple.icloud.searchpartyd",
    "com.apple.healthd",
    "com.apple.ScreenTimeAgent",
    "com.apple.ScreenTimeSettingsAgent",
    "com.apple.UsageTrackingAgent",
    "com.apple.FamilyControlsAgent",
    "com.apple.ManagedSettingsAgent",
    "com.apple.familycircled",
    "com.apple.askpermissiond",
    "com.apple.dmd",
    "com.apple.deviceconfigurationd",
    "com.apple.DeviceConfigurationAgent",
    "com.apple.appmanagedfeaturesd",
    "com.apple.rapportd",
    "com.apple.cloudpaird",
    "com.apple.coreservices.useractivityd",
    "com.apple.carkitd",
    "com.apple.deviceaccessd",
    "com.apple.bluetoothuserd",
    "com.apple.wifip2pd",
    "com.apple.MobileInternetSharing",
    "com.apple.mobileassetd",
    "com.apple.analyticsd",
    "com.apple.privacyaccountingd",
    "com.apple.batteryintelligenced",
    "com.apple.powerexperienced",
    "com.apple.ctkd",
    "com.apple.remoted",
    "com.apple.centaurid",
    "com.apple.networkserviceproxy",
    "com.apple.symptomsd",
    "com.apple.pfd",
    "com.apple.mediaanalysisd",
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
];

pub(super) const PRUNED_POSTER_APPS: &[&str] = &[];

/// Essential on-demand daemons beyond `LAUNCHD_CORE_KEEP_LABELS` that SpringBoard /
/// PosterBoard / tccd / backboardd / lockdownd / apps wake during boot & interaction.
pub(super) const EXTRA_BOOT_DAEMON_PATHS: &[&str] = &[
    "sbin/launchd",
    "usr/libexec/launchd_cache_loader",
    "usr/libexec/xpcproxy",
    "usr/libexec/backboardd",
    "System/Library/CoreServices/SpringBoard.app/SpringBoard",
    "System/Library/CoreServices/coreservicesd",
    "usr/libexec/misd",
    "usr/libexec/mobileactivationd",
    "usr/libexec/nanoregistryd",
    "usr/libexec/nanoregistrylaunchd",
    "usr/libexec/dasd",
    "usr/libexec/locationd",
    "usr/libexec/lockdownd",
    "usr/libexec/sharingd",
    "usr/libexec/donotdisturbd",
    "usr/libexec/installd",
    "usr/libexec/profiled",
    "usr/libexec/manageddeviced",
    "System/Library/PrivateFrameworks/SleepDaemon.framework/sleepd",
    "usr/libexec/assertiond",
    "usr/libexec/hangtracerd",
    "usr/libexec/biometrickitd",
    "usr/libexec/pasted",
    "System/Library/PrivateFrameworks/Pasteboard.framework/Support/pasted",
    "System/Library/PrivateFrameworks/FontServices.framework/Support/fontservicesd",
    "usr/sbin/sntpd",
    "usr/sbin/filecoordinationd",
    "usr/libexec/mediaremoted",
    "usr/sbin/mediaserverd",
    "Applications/InputUI.app/InputUI",
    "System/Library/TextInput/kbd",
    "usr/libexec/druid",
    "System/Library/PrivateFrameworks/DragUI.framework/Support/druid",
    "System/Library/PrivateFrameworks/ChronoCore.framework/Support/chronod",
    "System/Library/PrivateFrameworks/LiveActivities.framework/Support/liveactivitiesd",
    "Applications/PosterBoard.app/PosterBoard",
    "System/Library/PrivateFrameworks/SystemStatusServer.framework/Support/systemstatusd",
    "usr/libexec/MobileGestaltHelper",
    "usr/libexec/corebrightnessd",
    "System/Library/PrivateFrameworks/AssistantServices.framework/assistantd",
    "System/Library/PrivateFrameworks/UserNotificationsServer.framework/Support/usernotificationsd",
    "usr/libexec/usernotificationsd",
];

/// Core files and directory trees required in `ios-root/` for real `launchd` ->
/// `backboardd` -> `SpringBoard.app` boot.
pub(super) const SIMULATOR_ROOT_FILES: &[&str] = &[
    "sbin/launchd",
    "usr/lib/dyld",
    "usr/lib/libobjc-trampolines.dylib",
    "usr/libexec/xpcproxy",
    "usr/libexec/backboardd",
    "System/Library/xpc/launchd.plist",
    "System/Library/CoreServices/SystemVersion.plist",
];

pub const ROOTFS_EXTRACT_VERSION: &str = "full-unfiltered-v10\n";
pub const ROOTFS_MANIFEST_FILE: &str = ".rootfs_manifest.tsv";
pub const ROOTFS_EXTRACT_STAMP_REL: &str = "System/Library/Caches/harmonios/.rootfs_extract_version";
pub const ROOTFS_FULL_UPGRADE_TOKEN: &str = "__FULL_ROOTFS__";

#[inline]
pub(super) fn rel_matches_prefix(rel: &str, prefix: &str) -> bool {
    rel == prefix
        || (rel.len() > prefix.len()
            && rel.starts_with(prefix)
            && rel.as_bytes()[prefix.len()] == b'/')
}

#[inline]
pub(super) fn ends_with_ignore_ascii_case(name: &str, suffix: &str) -> bool {
    name.len() >= suffix.len()
        && name.is_char_boundary(name.len() - suffix.len())
        && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

pub fn is_kept_lproj_dir(name: &str) -> bool {
    if !ends_with_ignore_ascii_case(name, ".lproj") {
        return true;
    }
    let stem = &name[..name.len() - ".lproj".len()];
    stem.eq_ignore_ascii_case("base")
        || stem.eq_ignore_ascii_case("en")
        || stem.eq_ignore_ascii_case("english")
        || stem.eq_ignore_ascii_case("zh")
        || (stem.len() >= 3
            && stem[..2].eq_ignore_ascii_case("en")
            && matches!(stem.as_bytes()[2], b'_' | b'-'))
        || (stem.len() >= 3
            && stem[..2].eq_ignore_ascii_case("zh")
            && matches!(stem.as_bytes()[2], b'_' | b'-'))
}

/// Full unfiltered APFS extraction filter: extract every RootFS/SystemOS file
/// (fonts, frameworks, assets, localizations, keyboards, configs, system apps)
/// with no size cap or content blacklist, skipping only raw `dyld_shared_cache`
/// blobs (already compiled into `libhm_ioscache.so` + `cache-data.pack` and
/// symlinked at runtime) and `private/var/vm`.
pub fn should_skip_rootfs_entry(guest_rel: &str, _name: &str, _is_dir: bool) -> bool {
    let trimmed = guest_rel.trim_start_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);
    const STRUCTURAL_EXCLUDES: &[&str] = &[
        "System/Library/Caches/com.apple.dyld",
        "System/DriverKit/System/Library/dyld",
        "private/var/vm",
    ];
    STRUCTURAL_EXCLUDES
        .iter()
        .any(|p| rel_matches_prefix(rel, p))
}

pub(super) fn max_bytes_for_rootfs_entry(_guest_rel: &str, _name: &str) -> Option<u64> {
    None
}

pub(super) fn write_rootfs_extract_stamp(ios_root: &Path) -> Result<()> {
    let p = ios_root.join(ROOTFS_EXTRACT_STAMP_REL);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&p, ROOTFS_EXTRACT_VERSION).map_err(|e| format!("write rootfs stamp: {e}"))
}

pub(super) fn extract_full_rootfs_from_readers(
    readers: &mut [ipsw_fs::ApfsReader],
    ios_root: &Path,
    overwrite: bool,
    pct_start: u32,
    pct_end: u32,
    label: &str,
) -> Result<ipsw_fs::FullExtractStats> {
    let mut total = ipsw_fs::FullExtractStats::default();
    let total_vols: usize = readers.iter().map(|r| r.volumes().len()).sum::<usize>().max(1);
    let mut vol_done = 0usize;
    let span = pct_end.saturating_sub(pct_start);

    for reader in readers.iter_mut() {
        let nvols = reader.volumes().len();
        for vol_idx in 0..nvols {
            let cur_base = pct_start + ((vol_done as u32 * span) / total_vols as u32);
            let cur_cap = pct_start + (((vol_done + 1) as u32 * span) / total_vols as u32);
            let st = reader.extract_volume_filtered_with_limits(
                vol_idx,
                ios_root,
                overwrite,
                should_skip_rootfs_entry,
                max_bytes_for_rootfs_entry,
                |s| {
                    let pct = (cur_base + (((s.files + s.symlinks) as u32) / 512).min(cur_cap.saturating_sub(cur_base))).min(pct_end);
                    super::emit_progress(
                        pct,
                        &format!(
                            "{label} ({} 文件 / {:.1} MB)...",
                            total.files + s.files,
                            (total.bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                        ),
                    );
                },
            )?;
            total.files += st.files;
            total.symlinks += st.symlinks;
            total.skipped_entries += st.skipped_entries;
            total.bytes += st.bytes;
            vol_done += 1;
        }
    }
    Ok(total)
}

