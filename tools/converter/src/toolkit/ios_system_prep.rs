//! iOS Full-Simulator Firmware & System Packager (`iossystm` HSP + `ios-root`)
//! plus installer template slimmer/versioner (zero Python, zero Go).

use super::{cache, cache_pack, elf_builder, hap_repack, ipsw_fs, macho, pacstrip, write_json, Result};
use harmonios_format::iokit_registry::{
    build_registry, identity_for_device_tree, parse_device_tree, parse_im4p_payload,
    serialize_os_binary, TvGuest,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use zip::write::FileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const LAUNCHD_PRUNE_VERSION: &str = "p1-2-v13\n";
const REGISTRY_VERSION_PHONE: &str = "6\n";

const WATCH_KEEP_LABELS: &[&str] = &["com.apple.Carousel"];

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

const WATCH_DISABLED_LABELS: &[&str] = &[
    "com.apple.accessoryd",
    "com.apple.biomed",
    "com.apple.searchd",
    "com.apple.spotlight.IndexAgent",
    "com.apple.homed",
    "com.apple.rapportd",
    "com.apple.healthlited",
    "com.apple.locationd",
];

fn is_watchos_root(ios_root: &Path) -> bool {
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
    "com.apple.identityservicesd",
    "com.apple.imagent",
    "com.apple.transparencyd",
    "com.apple.StatusKitAgent",
    "com.apple.sociallayerd",
    "com.apple.cmfsyncagent",
    "com.apple.cloudd",
    "com.apple.apsd",
    "com.apple.syncdefaultsd",
    "com.apple.backupd",
    "com.apple.appleaccountd",
    "com.apple.appleidsetupd",
    "com.apple.akd",
    "com.apple.cdpd",
    "com.apple.ind",
    "com.apple.followupd",
    "com.apple.ndoagent",
    "com.apple.devicecheckd",
    "com.apple.adid",
    "com.apple.amsengagementd",
    "com.apple.amsaccountsd",
    "com.apple.appstored",
    "com.apple.itunesstored",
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

const PRUNED_POSTER_APPS: &[&str] = &[];

/// Essential on-demand daemons beyond `LAUNCHD_CORE_KEEP_LABELS` that SpringBoard /
/// PosterBoard / tccd / backboardd / lockdownd / apps wake during boot & interaction.
const EXTRA_BOOT_DAEMON_PATHS: &[&str] = &[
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
const SIMULATOR_ROOT_FILES: &[&str] = &[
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
fn rel_matches_prefix(rel: &str, prefix: &str) -> bool {
    rel == prefix
        || (rel.len() > prefix.len()
            && rel.starts_with(prefix)
            && rel.as_bytes()[prefix.len()] == b'/')
}

#[inline]
fn ends_with_ignore_ascii_case(name: &str, suffix: &str) -> bool {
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

fn max_bytes_for_rootfs_entry(_guest_rel: &str, _name: &str) -> Option<u64> {
    None
}

fn write_rootfs_extract_stamp(ios_root: &Path) -> Result<()> {
    let p = ios_root.join(ROOTFS_EXTRACT_STAMP_REL);
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&p, ROOTFS_EXTRACT_VERSION).map_err(|e| format!("write rootfs stamp: {e}"))
}

fn extract_full_rootfs_from_readers(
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

// ============================================================================
// 1. Installer Template Slimmer, Version Stamper, & HAP Optimizer
//    (Replaces 100% of inline Python in `ohos-installer/scripts/package_installer.sh`)
// ============================================================================

pub fn slim_and_version_installer_templates(
    app_json5_path: &Path,
    state_path: &Path,
    tmpl_dir: &Path,
) -> Result<()> {
    let harmonios_hap = tmpl_dir.join("harmonios-unsigned.hap");
    let hmruntime_hsp = tmpl_dir.join("hmruntime-unsigned.hsp");
    let guest_hap = tmpl_dir.join("guest-shell-unsigned.hap");
    let ioscache_hsp = tmpl_dir.join("ioscache-shell-unsigned.hsp");

    // 1. Slim harmonios-unsigned.hap
    let before = fs::metadata(&harmonios_hap).map_err(|e| e.to_string())?.len();
    let tmp_slim = tmpl_dir.join("harmonios-unsigned.hap.slim");
    {
        let mut zin = ZipArchive::new(File::open(&harmonios_hap).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp_slim).map_err(|e| e.to_string())?);
        let drop_prefixes = [
            "resources/rawfile/target/",
            "resources/rawfile/sysroot/",
            "resources/rawfile/probes/",
            "libs/x86_64/",
        ];
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            if entry.is_dir()
                || name == "ets/sourceMaps.map"
                || drop_prefixes.iter().any(|p| name.starts_with(p))
            {
                continue;
            }
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            let method = if name.ends_with(".so")
                || name.ends_with(".abc")
                || name == "resources.index"
            {
                CompressionMethod::Stored
            } else {
                CompressionMethod::Deflated
            };
            zout.start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp_slim, &harmonios_hap).map_err(|e| e.to_string())?;
    let after = fs::metadata(&harmonios_hap).map_err(|e| e.to_string())?.len();
    println!(
        "    slimmed harmonios-unsigned.hap: {:.2} MB -> {:.2} MB",
        before as f64 / 1048576.0,
        after as f64 / 1048576.0
    );

    // 2. Deterministic content hash of harmonios + hmruntime ignoring versionCode
    let mut h = Sha256::new();
    normalized_zip_hash(&mut h, "harmonios", &harmonios_hap)?;
    normalized_zip_hash(&mut h, "hmruntime", &hmruntime_hsp)?;
    let runtime_hash = format!("{:x}", h.finalize());

    // 3. Parse & bump versionCode in AppScope/app.json5 when runtimeHash changes
    let app_text = fs::read_to_string(app_json5_path).map_err(|e| e.to_string())?;
    let (mut vcode, num_start, num_end) = find_version_code_in_json5(&app_text)
        .ok_or_else(|| format!("versionCode not found in {}", app_json5_path.display()))?;

    let prev_hash = fs::read_to_string(state_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["runtimeHash"].as_str().map(ToOwned::to_owned))
        .unwrap_or_default();

    if !prev_hash.is_empty() && prev_hash != runtime_hash {
        vcode += 1;
        let mut updated = String::with_capacity(app_text.len() + 8);
        updated.push_str(&app_text[..num_start]);
        updated.push_str(&vcode.to_string());
        updated.push_str(&app_text[num_end..]);
        fs::write(app_json5_path, updated).map_err(|e| e.to_string())?;
        println!(
            "    runtime hash changed ({} -> {}), bumped vCode -> {vcode}",
            &prev_hash[..prev_hash.len().min(12)],
            &runtime_hash[..12]
        );
    } else if prev_hash.is_empty() {
        println!(
            "    recorded initial runtime hash {} at vCode {vcode}",
            &runtime_hash[..12]
        );
    } else {
        println!(
            "    runtime hash unchanged ({}), keeping vCode {vcode}",
            &runtime_hash[..12]
        );
    }

    write_json(
        state_path,
        &json!({
            "runtimeHash": runtime_hash,
            "versionCode": vcode,
        }),
    )?;

    // 4. Stamp authoritative versionCode into all 4 templates
    for zp in [&harmonios_hap, &hmruntime_hsp, &guest_hap, &ioscache_hsp] {
        stamp_template_vcode(zp, vcode)?;
    }
    Ok(())
}

fn find_version_code_in_json5(text: &str) -> Option<(u32, usize, usize)> {
    let key = "\"versionCode\"";
    let kpos = text.find(key)? + key.len();
    let rest = &text[kpos..];
    let colon = rest.find(':')? + 1;
    let after_colon = &rest[colon..];
    let digits_rel = after_colon.find(|c: char| c.is_ascii_digit())?;
    let start = kpos + colon + digits_rel;
    let end = text[start..]
        .find(|c: char| !c.is_ascii_digit())
        .map(|off| start + off)
        .unwrap_or(text.len());
    let vc = text[start..end].parse::<u32>().ok()?;
    Some((vc, start, end))
}

fn normalized_zip_hash(h: &mut Sha256, label: &str, zpath: &Path) -> Result<()> {
    h.update(label.as_bytes());
    let mut z =
        ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let mut names: Vec<String> = (0..z.len())
        .filter_map(|i| z.by_index(i).ok().map(|e| e.name().to_string()))
        .filter(|n| !n.ends_with('/'))
        .collect();
    names.sort();
    for name in names {
        let mut entry = z.by_name(&name).map_err(|e| e.to_string())?;
        let mut raw = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
        if name == "module.json" {
            if let Ok(mut obj) = serde_json::from_slice::<Value>(&raw) {
                if obj["app"].is_object() {
                    obj["app"]["versionCode"] = json!(0);
                }
                // serde_json::Value with default Map (BTreeMap) serializes deterministically sorted keys
                if let Ok(canon) = serde_json::to_vec(&obj) {
                    raw = canon;
                }
            }
        } else if name == "pack.info" {
            if let Ok(mut obj) = serde_json::from_slice::<Value>(&raw) {
                if obj["summary"]["app"]["version"].is_object() {
                    obj["summary"]["app"]["version"]["code"] = json!(0);
                }
                if let Ok(canon) = serde_json::to_vec(&obj) {
                    raw = canon;
                }
            }
        }
        h.update(name.as_bytes());
        h.update(Sha256::digest(&raw));
    }
    Ok(())
}

fn stamp_template_vcode(zpath: &Path, vc: u32) -> Result<()> {
    if !zpath.is_file() {
        return Ok(());
    }
    let need_patch = {
        let mut zin = ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut patch = false;
        if let Ok(mut mf) = zin.by_name("module.json") {
            let mut s = String::new();
            let _ = mf.read_to_string(&mut s);
            if let Ok(mj) = serde_json::from_str::<Value>(&s) {
                if mj["app"]["versionCode"].as_u64() != Some(vc as u64) {
                    patch = true;
                }
            }
        }
        patch
    };
    if !need_patch {
        return Ok(());
    }
    let tmp = zpath.with_extension("vc_tmp");
    {
        let mut zin = ZipArchive::new(File::open(zpath).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp).map_err(|e| e.to_string())?);
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_string();
            if name != "module.json" && name != "pack.info" {
                zout.raw_copy_file(entry).map_err(|e| e.to_string())?;
                continue;
            }
            let method = entry.compression();
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            if name == "module.json" {
                let mut obj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                if obj["app"].is_object() {
                    obj["app"]["versionCode"] = json!(vc);
                }
                raw = serde_json::to_vec(&obj).map_err(|e| e.to_string())?;
            } else {
                let mut obj: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
                if obj["summary"]["app"]["version"].is_object() {
                    obj["summary"]["app"]["version"]["code"] = json!(vc);
                }
                raw = serde_json::to_vec(&obj).map_err(|e| e.to_string())?;
            }
            zout.start_file(&name, FileOptions::default().compression_method(method))
                .map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, zpath).map_err(|e| e.to_string())?;
    if let Some(fname) = zpath.file_name().and_then(|n| n.to_str()) {
        println!("    stamped vCode {vc} -> {fname}");
    }
    Ok(())
}

pub fn optimize_installer_hap(hap_path: &Path) -> Result<()> {
    let before = fs::metadata(hap_path).map_err(|e| e.to_string())?.len();
    let level: i32 = std::env::var("HM_HAP_COMPRESS_LEVEL")
        .ok()
        .and_then(|s| s.parse::<i32>().ok())
        .unwrap_or(1)
        .clamp(1, 9);
    let tmp = hap_path.with_extension("opt_tmp");
    {
        let mut zin = ZipArchive::new(File::open(hap_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut zout = ZipWriter::new(File::create(&tmp).map_err(|e| e.to_string())?);
        for i in 0..zin.len() {
            let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            if entry.is_dir() || name == "ets/sourceMaps.map" {
                continue;
            }
            let mut raw = Vec::with_capacity(entry.size() as usize);
            entry.read_to_end(&mut raw).map_err(|e| e.to_string())?;
            let opts = if name == "resources.index"
                || name.ends_with(".abc")
                || name.ends_with(".png")
            {
                FileOptions::default().compression_method(CompressionMethod::Stored)
            } else {
                FileOptions::default()
                    .compression_method(CompressionMethod::Deflated)
                    .compression_level(Some(level))
            };
            zout.start_file(&name, opts).map_err(|e| e.to_string())?;
            zout.write_all(&raw).map_err(|e| e.to_string())?;
        }
        zout.finish().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, hap_path).map_err(|e| e.to_string())?;
    let after = fs::metadata(hap_path).map_err(|e| e.to_string())?.len();
    println!(
        "    compressed installer HAP: {:.2} MB -> {:.2} MB",
        before as f64 / 1048576.0,
        after as f64 / 1048576.0
    );
    Ok(())
}

// ============================================================================
// 2. `dyld_shared_cache_arm64e.symbols` Resolver for `QuartzCore`
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuartzCorePatchSpec {
    pub cache_uuid: String,
    pub accel_renderer_addr: u64,
    pub sw_renderer_addr: u64,
    pub metal_context_create_addr: u64,
    pub branch_word: u32,
}

fn arm64_unconditional_branch(from: u64, to: u64) -> Result<u32> {
    let diff = (to as i64) - (from as i64);
    if (diff & 3) != 0 {
        return Err(format!("unaligned branch target {from:#x} -> {to:#x}"));
    }
    let imm26 = diff >> 2;
    if !(-(1 << 25)..(1 << 25)).contains(&imm26) {
        return Err(format!(
            "branch distance out of 128 MiB range ({from:#x} -> {to:#x})"
        ));
    }
    Ok(0x1400_0000 | ((imm26 as u32) & 0x03ff_ffff))
}

/// Read local symbols for a specific cached dylib (`dylib_vm_offset` from `preferred_base`
/// or `dylib_file_offset` in primary cache) from a `dyld_shared_cache_arm64e.symbols` stream.
fn lookup_local_symbols_in_stream<R: Read + Seek>(
    sym_stream: &mut R,
    stream_len: u64,
    dylib_vm_offset: u64,
    dylib_file_offset: u64,
    wanted: &[&str],
) -> Result<BTreeMap<String, u64>> {
    let mut hdr = [0u8; 0x80];
    sym_stream.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    sym_stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if !hdr.starts_with(b"dyld_v1") {
        return Err("invalid .symbols dyld_v1 header".into());
    }
    let local_off = u64::from_le_bytes(hdr[0x48..0x50].try_into().unwrap());
    let local_size = u64::from_le_bytes(hdr[0x50..0x58].try_into().unwrap());
    if local_off == 0 || local_size < 24 || local_off + 24 > stream_len {
        return Err("missing localSymbolsInfo in .symbols file".into());
    }

    let mut lhdr = [0u8; 24];
    sym_stream
        .seek(SeekFrom::Start(local_off))
        .map_err(|e| e.to_string())?;
    sym_stream.read_exact(&mut lhdr).map_err(|e| e.to_string())?;
    let nlist_off = u32::from_le_bytes(lhdr[0..4].try_into().unwrap()) as u64;
    let nlist_count = u32::from_le_bytes(lhdr[4..8].try_into().unwrap()) as u64;
    let strings_off = u32::from_le_bytes(lhdr[8..12].try_into().unwrap()) as u64;
    let strings_size = u32::from_le_bytes(lhdr[12..16].try_into().unwrap()) as u64;
    let entries_off = u32::from_le_bytes(lhdr[16..20].try_into().unwrap()) as u64;
    let entries_count = u32::from_le_bytes(lhdr[20..24].try_into().unwrap()) as usize;

    if entries_count == 0 || entries_count > 100_000 {
        return Err(format!("unexpected local symbol entriesCount={entries_count}"));
    }

    // Modern dyld uses 16-byte `dyld_cache_local_symbols_entry_64` { u64 dylibOffset; u32 nlistStartIndex; u32 nlistCount }.
    let entries_abs = local_off + entries_off;
    let entries_bytes_64 = entries_count * 16;
    sym_stream
        .seek(SeekFrom::Start(entries_abs))
        .map_err(|e| e.to_string())?;
    let mut entries_buf = vec![0u8; entries_bytes_64];
    sym_stream
        .read_exact(&mut entries_buf)
        .map_err(|e| e.to_string())?;

    let mut target_range: Option<(u64, u64)> = None;
    for chunk in entries_buf.as_chunks::<16>().0 {
        let doff = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
        let start_idx = u32::from_le_bytes(chunk[8..12].try_into().unwrap()) as u64;
        let count = u32::from_le_bytes(chunk[12..16].try_into().unwrap()) as u64;
        if (doff == dylib_vm_offset || doff == dylib_file_offset)
            && start_idx + count <= nlist_count
        {
            target_range = Some((start_idx, count));
            break;
        }
    }

    let (start_idx, count) =
        target_range.ok_or("QuartzCore dylib entry not found in .symbols table")?;
    let nlist_abs = local_off + nlist_off + start_idx * 16;
    let mut nlists = vec![0u8; (count as usize) * 16];
    sym_stream
        .seek(SeekFrom::Start(nlist_abs))
        .map_err(|e| e.to_string())?;
    sym_stream
        .read_exact(&mut nlists)
        .map_err(|e| e.to_string())?;

    let strings_abs = local_off + strings_off;
    let mut found = BTreeMap::new();
    let wanted_set: BTreeSet<&str> = wanted.iter().copied().collect();

    // Group string offsets for only the `count` nlists of QuartzCore so we avoid reading
    // the entire ~200 MB strings pool when streaming from disk.
    let mut min_strx = u64::MAX;
    let mut max_strx = 0u64;
    for nl in nlists.as_chunks::<16>().0 {
        let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
        if strx < strings_size {
            min_strx = min_strx.min(strx);
            max_strx = max_strx.max(strx);
        }
    }
    if min_strx <= max_strx {
        let span_end = (max_strx + 512).min(strings_size);
        let span_len = (span_end - min_strx) as usize;
        if span_len <= 64 * 1024 * 1024 {
            let mut sbuf = vec![0u8; span_len];
            sym_stream
                .seek(SeekFrom::Start(strings_abs + min_strx))
                .map_err(|e| e.to_string())?;
            sym_stream.read_exact(&mut sbuf).map_err(|e| e.to_string())?;
            for nl in nlists.as_chunks::<16>().0 {
                let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
                let n_value = u64::from_le_bytes(nl[8..16].try_into().unwrap());
                if n_value == 0 || strx < min_strx || strx >= span_end {
                    continue;
                }
                let rel = (strx - min_strx) as usize;
                let slice = &sbuf[rel..];
                let nul = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                if let Ok(name) = std::str::from_utf8(&slice[..nul]) {
                    if wanted_set.contains(name) {
                        found.insert(name.to_string(), n_value);
                        if found.len() == wanted_set.len() {
                            return Ok(found);
                        }
                    }
                }
            }
            return Ok(found);
        }
    }

    // Fallback per-entry read if strings are non-contiguous across >64 MiB
    let mut name_buf = [0u8; 256];
    for nl in nlists.as_chunks::<16>().0 {
        let strx = u32::from_le_bytes(nl[0..4].try_into().unwrap()) as u64;
        let n_value = u64::from_le_bytes(nl[8..16].try_into().unwrap());
        if n_value == 0 || strx >= strings_size {
            continue;
        }
        let avail = ((strings_size - strx) as usize).min(name_buf.len());
        sym_stream
            .seek(SeekFrom::Start(strings_abs + strx))
            .map_err(|e| e.to_string())?;
        sym_stream
            .read_exact(&mut name_buf[..avail])
            .map_err(|e| e.to_string())?;
        let nul = name_buf[..avail]
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(avail);
        if let Ok(name) = std::str::from_utf8(&name_buf[..nul]) {
            if wanted_set.contains(name) {
                found.insert(name.to_string(), n_value);
                if found.len() == wanted_set.len() {
                    break;
                }
            }
        }
    }
    Ok(found)
}

/// Dynamically resolve `QuartzCore`'s `CA::WindowServer::AccelServer::renderer()`,
/// `CA::WindowServer::Server::sw_renderer()`, and `CAMetalContextCreate()` for any
/// iOS `dyld_shared_cache_arm64e`, reading `.symbols` either beside `primary_cache`
/// or directly inside a Cryptex APFS `.dmg`.
pub fn resolve_quartzcore_windowserver_patches(
    primary_cache: &Path,
    cryptex_dmg: Option<&Path>,
) -> Result<QuartzCorePatchSpec> {
    let mut reader = match cryptex_dmg.filter(|p| p.is_file()) {
        Some(dmg) => Some(ipsw_fs::ApfsReader::open(dmg)?),
        None => None,
    };
    resolve_quartzcore_windowserver_patches_with_reader(primary_cache, reader.as_mut())
}

pub fn resolve_quartzcore_windowserver_patches_with_reader(
    primary_cache: &Path,
    cryptex_reader: Option<&mut ipsw_fs::ApfsReader>,
) -> Result<QuartzCorePatchSpec> {
    const QC_PATH: &str = "/System/Library/Frameworks/QuartzCore.framework/QuartzCore";
    const SYM_ACCEL: &str = "__ZN2CA12WindowServer11AccelServer8rendererEv";
    const SYM_SW: &str = "__ZN2CA12WindowServer6Server11sw_rendererEv";
    const SYM_METAL_CTX: &str = "_CAMetalContextCreate";

    let c = cache::load(primary_cache)?;
    let cache_uuid = c.files[0].uuid.clone();
    if cache_uuid == "55c72a0a0bfa3cd1b18ca83ff3411ac3" {
        return Ok(QuartzCorePatchSpec {
            cache_uuid,
            accel_renderer_addr: 0x0001_8440_FA38,
            sw_renderer_addr: 0x0001_8477_654C,
            metal_context_create_addr: 0x0001_847B_D61C,
            branch_word: 0x140D_9AC5,
        });
    }
    if cache_uuid == "5d2c3c24243038ad87c8de1e45cab89c" {
        return Ok(QuartzCorePatchSpec {
            cache_uuid,
            accel_renderer_addr: 0x0001_83AC_A964,
            sw_renderer_addr: 0x0001_83DB_7730,
            metal_context_create_addr: 0x0001_83E0_8B14,
            branch_word: 0x140B_B373,
        });
    }
    let qc_img =
        cache::find_image(&c, QC_PATH).ok_or("QuartzCore not found in dyld_shared_cache")?;
    let dylib_vm_off = qc_img.address - c.preferred_base;
    let (_, _, dylib_file_off) = cache::location(&c, qc_img.address, 32)?;

    let sym_path = primary_cache.with_extension("symbols");
    let mut extracted_temp_sym = false;
    if !sym_path.is_file() {
        if let Some(reader) = cryptex_reader {
            let tmp_sym = primary_cache.with_extension("symbols.tmp");
            let mut extracted = false;
            let base_name = primary_cache
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dyld_shared_cache_arm64e");
            let sym_name = format!("{base_name}.symbols");
            let dir_candidates = [
                "System/Library/Caches/com.apple.dyld",
                "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld",
            ];
            let mut seen_entries: Vec<String> = Vec::new();
            for vol_idx in 0..reader.volumes().len() {
                for dir in dir_candidates {
                    let exact = format!("{dir}/{sym_name}");
                    if reader.extract_file_to_path(vol_idx, &exact, &tmp_sym)? {
                        extracted = true;
                        break;
                    }
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, dir) {
                        for entry in entries {
                            seen_entries.push(format!("v{vol_idx}:{dir}/{}", entry.name));
                            if entry.name.ends_with(".symbols") {
                                let found_rel = format!("{dir}/{}", entry.name);
                                if reader.extract_file_to_path(vol_idx, &found_rel, &tmp_sym)? {
                                    extracted = true;
                                    break;
                                }
                            }
                        }
                    }
                    if extracted {
                        break;
                    }
                }
                if extracted {
                    break;
                }
            }
            if !extracted {
                let sample = if seen_entries.is_empty() {
                    "none".to_string()
                } else {
                    seen_entries.into_iter().take(12).collect::<Vec<_>>().join(", ")
                };
                return Err(format!(
                    "dyld_shared_cache_arm64e.symbols not found in Cryptex DMG (base={base_name}, vols={}, seen=[{sample}])",
                    reader.volumes().len()
                ));
            }
            fs::rename(&tmp_sym, &sym_path).map_err(|e| e.to_string())?;
            extracted_temp_sym = true;
        } else {
            return Err(
                "missing dyld_shared_cache_arm64e.symbols (pass Cryptex DMG or keep .symbols)"
                    .into(),
            );
        }
    }

    let mut f = File::open(&sym_path).map_err(|e| e.to_string())?;
    let len = f.metadata().map_err(|e| e.to_string())?.len();
    let local_syms_res = lookup_local_symbols_in_stream(
        &mut f,
        len,
        dylib_vm_off,
        dylib_file_off,
        &[SYM_ACCEL, SYM_SW, SYM_METAL_CTX],
    );
    drop(f);
    if extracted_temp_sym {
        let _ = fs::remove_file(&sym_path);
    }
    let local_syms = local_syms_res?;

    let accel_renderer_addr = *local_syms
        .get(SYM_ACCEL)
        .ok_or("failed to resolve CA::WindowServer::AccelServer::renderer()")?;
    let sw_renderer_addr = *local_syms
        .get(SYM_SW)
        .ok_or("failed to resolve CA::WindowServer::Server::sw_renderer()")?;
    let metal_context_create_addr = match local_syms.get(SYM_METAL_CTX).copied() {
        Some(addr) => addr,
        None => c.preferred_base + cache::code_export(&c, QC_PATH, SYM_METAL_CTX)?,
    };
    let branch_word = arm64_unconditional_branch(accel_renderer_addr, sw_renderer_addr)?;

    Ok(QuartzCorePatchSpec {
        cache_uuid,
        accel_renderer_addr,
        sw_renderer_addr,
        metal_context_create_addr,
        branch_word,
    })
}

// ============================================================================
// 3. IOKit Registry (`DeviceTree.*.im4p` -> `registry.bin` + `identity`),
//    Data Volume (`/private/var`), Synthetic APFS Disk, & `launchd.plist` Pruner
// ============================================================================

pub fn decode_device_tree_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    if !raw.is_empty() && raw[0] == 0x30 {
        let (payload, is_lzfse) = parse_im4p_payload(raw)?;
        if is_lzfse {
            let mut decoded = Vec::new();
            lzfse_rust::decode_bytes(payload, &mut decoded)
                .map_err(|e| format!("LZFSE decode DeviceTree IM4P failed: {e:?}"))?;
            if decoded.is_empty() {
                return Err("LZFSE decode of DeviceTree IM4P produced empty output".into());
            }
            return Ok(decoded);
        }
        return Ok(payload.to_vec());
    }
    Ok(raw.to_vec())
}

pub fn install_iokit_registry_to_root(raw_im4p_or_dt: &[u8], ios_root: &Path) -> Result<PathBuf> {
    let dt_bytes = decode_device_tree_bytes(raw_im4p_or_dt)?;
    let dt = parse_device_tree(&dt_bytes)?;
    let include_camera = ios_root
        .join("System/Library/MediaCapture/ISP.mediacapture")
        .is_file();
    let reg = build_registry(&dt, include_camera);
    let bin = serialize_os_binary(&reg.to_os_value());

    let reg_dir = ios_root.join("System/Library/Caches/harmonios");
    fs::create_dir_all(&reg_dir).map_err(|e| e.to_string())?;
    fs::write(reg_dir.join("DeviceTree"), raw_im4p_or_dt).map_err(|e| e.to_string())?;

    let sys_ver_path = ios_root.join("System/Library/CoreServices/SystemVersion.plist");
    let sys_ver_pair = plist::Value::from_file(&sys_ver_path)
        .ok()
        .and_then(|v| {
            let d = v.into_dictionary()?;
            let ver = d.get("ProductVersion")?.as_string()?.to_string();
            let bld = d.get("ProductBuildVersion")?.as_string()?.to_string();
            Some((ver, bld))
        });
    let id_ref = sys_ver_pair
        .as_ref()
        .map(|(v, b)| (v.as_str(), b.as_str()));
    let id_path = reg_dir.join("identity");
    if let Some(id_text) = identity_for_device_tree(&dt, id_ref) {
        fs::write(&id_path, id_text).map_err(|e| e.to_string())?;
    } else {
        let _ = fs::remove_file(&id_path);
    }

    let reg_path = reg_dir.join("registry.bin");
    fs::write(&reg_path, &bin).map_err(|e| e.to_string())?;
    fs::write(reg_dir.join("registry.version"), REGISTRY_VERSION_PHONE)
        .map_err(|e| e.to_string())?;
    Ok(reg_path)
}

/// Synthesize a valid minimal `NXSB` + `APSB` APFS container header at `disks/disk0s1`
/// beside `ios_root` so boot-time raw superblock checks (`fsck_apfs` / `apfs_iosd`) pass
/// without invoking any external guest tool.
fn write_synthetic_apfs_disk(ios_root: &Path) -> Result<()> {
    let parent = ios_root.parent().unwrap_or(ios_root);
    let disks_dir = parent.join("disks");
    fs::create_dir_all(&disks_dir).map_err(|e| e.to_string())?;
    let disk_path = disks_dir.join("disk0s1");
    if fs::metadata(&disk_path).map(|m| m.len() >= 32768).unwrap_or(false) {
        return Ok(());
    }

    const BS: usize = 4096;
    const BTNODE_ROOT: u16 = 0x0001;
    const BTNODE_LEAF: u16 = 0x0002;
    const BTNODE_FIXED_KV_SIZE: u16 = 0x0004;

    let mut img = vec![0u8; BS * 8];
    let stamp_cksum = |img: &mut [u8], paddr: usize| {
        let b = &mut img[paddr * BS..(paddr + 1) * BS];
        let cksum = ipsw_fs::apfs::fletcher::fletcher64(&b[8..]);
        b[0..8].copy_from_slice(&cksum.to_le_bytes());
    };
    let write_omap_leaf = |img: &mut [u8], paddr: usize, entries: &[(u64, u64)]| {
        let b = &mut img[paddr * BS..(paddr + 1) * BS];
        b[32..34].copy_from_slice(&(BTNODE_ROOT | BTNODE_LEAF | BTNODE_FIXED_KV_SIZE).to_le_bytes());
        b[36..40].copy_from_slice(&(entries.len() as u32).to_le_bytes());
        let toc_len = entries.len() * 4;
        b[42..44].copy_from_slice(&(toc_len as u16).to_le_bytes());
        let key_base = 56 + toc_len;
        let val_end = BS - 40;
        b[val_end + 4..val_end + 8].copy_from_slice(&4096u32.to_le_bytes());
        b[val_end + 8..val_end + 12].copy_from_slice(&16u32.to_le_bytes());
        b[val_end + 12..val_end + 16].copy_from_slice(&16u32.to_le_bytes());
        for (i, &(oid, phys)) in entries.iter().enumerate() {
            let k_off = i * 16;
            let v_off = (i + 1) * 16;
            b[56 + i * 4..56 + i * 4 + 2].copy_from_slice(&(k_off as u16).to_le_bytes());
            b[56 + i * 4 + 2..56 + i * 4 + 4].copy_from_slice(&(v_off as u16).to_le_bytes());
            b[key_base + k_off..key_base + k_off + 8].copy_from_slice(&oid.to_le_bytes());
            b[key_base + k_off + 8..key_base + k_off + 16].copy_from_slice(&1u64.to_le_bytes());
            let vs = val_end - v_off;
            b[vs + 4..vs + 8].copy_from_slice(&4096u32.to_le_bytes());
            b[vs + 8..vs + 16].copy_from_slice(&phys.to_le_bytes());
        }
    };

    // Block 0: NXSB superblock
    img[8..16].copy_from_slice(&1u64.to_le_bytes()); // o_oid = 1
    img[16..24].copy_from_slice(&1u64.to_le_bytes()); // o_xid = 1
    img[24..28].copy_from_slice(&0x8000_0001u32.to_le_bytes()); // OBJECT_TYPE_NX_SUPERBLOCK | EPHEMERAL
    img[32..36].copy_from_slice(b"NXSB");
    img[36..40].copy_from_slice(&4096u32.to_le_bytes());
    img[40..48].copy_from_slice(&33_554_432u64.to_le_bytes()); // 128 GiB in 4 KiB blocks
    img[160..168].copy_from_slice(&1u64.to_le_bytes()); // nx_omap_oid = block 1
    img[180..184].copy_from_slice(&1u32.to_le_bytes()); // nx_max_file_systems = 1
    img[184..192].copy_from_slice(&100u64.to_le_bytes()); // nx_fs_oid[0] = 100
    stamp_cksum(&mut img, 0);

    // Block 1: Container omap -> block 2
    img[BS + 24..BS + 28].copy_from_slice(&0x4000_000bu32.to_le_bytes());
    img[BS + 48..BS + 56].copy_from_slice(&2u64.to_le_bytes());
    stamp_cksum(&mut img, 1);

    // Block 2: Container omap B-tree: oid 100 -> block 3
    img[2 * BS + 24..2 * BS + 28].copy_from_slice(&0x4000_0002u32.to_le_bytes());
    write_omap_leaf(&mut img, 2, &[(100, 3)]);
    stamp_cksum(&mut img, 2);

    // Block 3: APSB System volume superblock
    let voff = 3 * BS;
    img[voff + 8..voff + 16].copy_from_slice(&100u64.to_le_bytes());
    img[voff + 16..voff + 24].copy_from_slice(&1u64.to_le_bytes());
    img[voff + 24..voff + 28].copy_from_slice(&0x0du32.to_le_bytes());
    img[voff + 32..voff + 36].copy_from_slice(b"APSB");
    img[voff + 128..voff + 136].copy_from_slice(&4u64.to_le_bytes());
    img[voff + 136..voff + 144].copy_from_slice(&200u64.to_le_bytes());
    img[voff + 704..voff + 710].copy_from_slice(b"System");
    stamp_cksum(&mut img, 3);

    // Block 4 & 5: Volume omap -> empty catalog root leaf at block 6
    img[4 * BS + 24..4 * BS + 28].copy_from_slice(&0x4000_000bu32.to_le_bytes());
    img[4 * BS + 48..4 * BS + 56].copy_from_slice(&5u64.to_le_bytes());
    stamp_cksum(&mut img, 4);

    img[5 * BS + 24..5 * BS + 28].copy_from_slice(&0x4000_0002u32.to_le_bytes());
    write_omap_leaf(&mut img, 5, &[(200, 6)]);
    stamp_cksum(&mut img, 5);

    img[6 * BS + 24..6 * BS + 28].copy_from_slice(&0x02u32.to_le_bytes());
    img[6 * BS + 32..6 * BS + 34].copy_from_slice(&(BTNODE_ROOT | BTNODE_LEAF).to_le_bytes());
    img[6 * BS + BS - 36..6 * BS + BS - 32].copy_from_slice(&4096u32.to_le_bytes());
    stamp_cksum(&mut img, 6);

    fs::write(&disk_path, &img).map_err(|e| e.to_string())?;
    let embedded_disk_dir = ios_root.join(".sim_disks");
    fs::create_dir_all(&embedded_disk_dir).map_err(|e| e.to_string())?;
    fs::write(embedded_disk_dir.join("disk0s1"), &img).map_err(|e| e.to_string())?;
    Ok(())
}

fn write_xml_plist(path: &Path, dict: plist::Dictionary) -> Result<()> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    plist::Value::Dictionary(dict)
        .to_file_xml(path)
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Prepare `/private/var`, `persona.kb`, `com.apple.purplebuddy.plist`, managed
/// SpringBoard/CoreAnimation preferences, `com.apple.migration.plist`, `disabled.plist`,
/// and prune `System/Library/xpc/launchd.plist`.
///
/// Returns the sorted list of core executable paths referenced by the kept `LaunchDaemons`.
pub fn prepare_ios_data_volume_and_launchd(
    ios_root: &Path,
    lockscreen: bool,
) -> Result<Vec<String>> {
    let var_dir = ios_root.join("private/var");
    let xarts_dir = ios_root.join("private/xarts");
    fs::create_dir_all(&xarts_dir).map_err(|e| e.to_string())?;
    let gl_file = xarts_dir.join("6B0E3C9A-1D27-4F2A-9C11-D27A00000001.gl");
    if !gl_file.exists() {
        fs::write(&gl_file, b"").map_err(|e| e.to_string())?;
    }

    fs::create_dir_all(ios_root.join("Library")).map_err(|e| e.to_string())?;
    for sub in [
        "tmp",
        "vm",
        "boot",
        "Keychains",
        "Managed Preferences",
        "preferences",
        "Caches",
        "Application Support",
        "containers/Shared/SystemGroup",
        "containers/Data/System",
        "containers/Bundle/Application",
        "mobile/Library/Preferences",
        "mobile/Library/Caches",
        "mobile/Library/Keychains",
        "mobile/Library/SpringBoard",
        "mobile/Media",
        "root/Library/Preferences",
        "root/Library/Caches",
        "db/timezone",
        "db/com.apple.xpc.launchd",
        "run/lockdown",
        "logs/CrashReporter",
        "installd/Library/Caches",
        "keybags",
    ] {
        fs::create_dir_all(var_dir.join(sub)).map_err(|e| e.to_string())?;
    }

    // Ensure `/var`, `/tmp`, `/etc`, and `/Library/*` symlinks or directories resolve cleanly inside `ios_root`
    let _ = fs::create_dir_all(ios_root.join("Library"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(var_dir.join("tmp"), fs::Permissions::from_mode(0o1777));
        let _ = fs::set_permissions(var_dir.join("keybags"), fs::Permissions::from_mode(0o700));
        let mut symlinks_supported = true;
        let localtime = var_dir.join("db/timezone/localtime");
        let _ = fs::remove_file(&localtime);
        let _ = ipsw_fs::write_symlink_or_virtual(
            "/usr/share/zoneinfo.default/UTC",
            &localtime,
            &mut symlinks_supported,
        );
        for (link_name, target) in [
            ("var", "private/var"),
            ("etc", "private/etc"),
            ("tmp", "private/var/tmp"),
        ] {
            let lp = ios_root.join(link_name);
            if !lp.exists() && fs::symlink_metadata(&lp).is_err() {
                let _ = ipsw_fs::write_symlink_or_virtual(target, &lp, &mut symlinks_supported);
            }
        }
        for (link_rel, target) in [
            ("Library/Keychains", "/private/var/Keychains"),
            ("Library/Managed Preferences", "/private/var/Managed Preferences"),
            ("Library/Preferences", "/private/var/preferences"),
            ("Library/Caches", "/private/var/Caches"),
            ("Library/Logs", "/private/var/logs"),
            ("Library/Application Support", "/private/var/Application Support"),
        ] {
            let lp = ios_root.join(link_rel);
            if fs::symlink_metadata(&lp).is_err()
                && ipsw_fs::write_symlink_or_virtual(target, &lp, &mut symlinks_supported).is_err()
            {
                let _ = fs::create_dir_all(&lp);
            }
        }
    }

    write_synthetic_apfs_disk(ios_root)?;

    // 1. persona.kb
    let persona_path = var_dir.join("keybags/persona.kb");
    if !persona_path.exists() {
        let mut d = plist::Dictionary::new();
        d.insert("UsePersonaManifestVersion".into(), plist::Value::Integer(1.into()));
        d.insert("UsePersonaGenerationID".into(), plist::Value::Integer(1.into()));
        d.insert(
            "UserPersonaDictionary".into(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        write_xml_plist(&persona_path, d)?;
    }

    // 2. com.apple.purplebuddy.plist (skip Setup Assistant -> land directly on Home Screen)
    {
        let mut d = plist::Dictionary::new();
        d.insert("SetupDone".into(), plist::Value::Boolean(true));
        d.insert("SetupFinishedAllSteps".into(), plist::Value::Boolean(true));
        d.insert(
            "SetupState".into(),
            plist::Value::String("SetupUsingAssistant".into()),
        );
        d.insert("SetupVersion".into(), plist::Value::Integer(11.into()));
        d.insert("ForceNoBuddy".into(), plist::Value::Boolean(true));
        d.insert("setupMigratorVersion".into(), plist::Value::Integer(13.into()));
        d.insert("HSA2UpgradeMiniBuddy3Ran".into(), plist::Value::Boolean(true));
        d.insert("PaymentMiniBuddy4Ran".into(), plist::Value::Boolean(true));
        d.insert("Language".into(), plist::Value::String("zh-Hans-CN".into()));
        d.insert("Locale".into(), plist::Value::String("zh_CN".into()));
        write_xml_plist(
            &var_dir.join("mobile/Library/Preferences/com.apple.purplebuddy.plist"),
            d,
        )?;
    }

    // 2b. Seed .GlobalPreferences.plist with Simplified Chinese (zh-Hans-CN / zh_CN) on first install
    // so SpringBoard, LaunchServices (lsd), and system apps boot in Chinese instead of falling back to en_US.
    for pref_rel in [
        "mobile/Library/Preferences/.GlobalPreferences.plist",
        "root/Library/Preferences/.GlobalPreferences.plist",
    ] {
        let gp_path = var_dir.join(pref_rel);
        if !gp_path.exists() {
            let mut d = plist::Dictionary::new();
            d.insert(
                "AppleLanguages".into(),
                plist::Value::Array(vec![
                    plist::Value::String("zh-Hans-CN".into()),
                    plist::Value::String("en".into()),
                ]),
            );
            d.insert("AppleLocale".into(), plist::Value::String("zh_CN".into()));
            d.insert(
                "AppleKeyboards".into(),
                plist::Value::Array(vec![
                    plist::Value::String(
                        "zh_Hans-Pinyin@sw=Pinyin-Simplified;hw=Automatic".into(),
                    ),
                    plist::Value::String("en_US@sw=QWERTY;hw=Automatic".into()),
                    plist::Value::String("emoji@sw=Emoji".into()),
                ]),
            );
            d.insert(
                "AppleKeyboardsExpanded".into(),
                plist::Value::Integer(1.into()),
            );
            write_xml_plist(&gp_path, d)?;
        }
    }

    // 3. Managed Preferences: SBDontLockEver=true & CAEnableDeepFramebuffer=false (8-bit BGRA8)
    let managed = var_dir.join("Managed Preferences/mobile");
    fs::create_dir_all(&managed).map_err(|e| e.to_string())?;
    let sb_managed = managed.join("com.apple.springboard.plist");
    if lockscreen {
        let _ = fs::remove_file(&sb_managed);
    } else {
        let mut d = plist::Dictionary::new();
        d.insert("SBDontLockEver".into(), plist::Value::Boolean(true));
        write_xml_plist(&sb_managed, d)?;
    }
    {
        let mut d = plist::Dictionary::new();
        d.insert("CAEnableDeepFramebuffer".into(), plist::Value::Boolean(false));
        write_xml_plist(&managed.join(".GlobalPreferences.plist"), d)?;
    }

    // 4. Stage removable system apps & prune auto-removable poster proxy apps
    stage_system_apps(ios_root)?;

    // 5. Mark DataMigrator complete for current ProductBuildVersion
    mark_migrated(ios_root, &var_dir)?;

    // 6. Write disabled.plist & prune System/Library/xpc/launchd.plist
    let is_watch = is_watchos_root(ios_root);
    write_disabled_daemons(&var_dir.join("db/com.apple.xpc.launchd"), is_watch)?;
    prune_launchd_cache_and_collect_programs(ios_root)
}

fn stage_system_apps(ios_root: &Path) -> Result<()> {
    let staged = ios_root.join("private/var/staged_system_apps");
    let pruned = staged.join(".pruned");
    let apps = ios_root.join("Applications");
    fs::create_dir_all(&apps).map_err(|e| e.to_string())?;

    if staged.is_dir() {
        for ent in fs::read_dir(&staged).map_err(|e| e.to_string())? {
            let ent = ent.map_err(|e| e.to_string())?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".app") {
                continue;
            }
            let dst_parent = if PRUNED_POSTER_APPS.contains(&name.as_str()) {
                &pruned
            } else {
                &apps
            };
            fs::create_dir_all(dst_parent).map_err(|e| e.to_string())?;
            let dst = dst_parent.join(&name);
            if dst.exists() {
                let _ = fs::remove_dir_all(&dst);
            }
            fs::rename(ent.path(), dst).map_err(|e| e.to_string())?;
        }
    }
    for &poster in PRUNED_POSTER_APPS {
        let src = apps.join(poster);
        if src.exists() {
            fs::create_dir_all(&pruned).map_err(|e| e.to_string())?;
            let dst = pruned.join(poster);
            if dst.exists() {
                let _ = fs::remove_dir_all(&dst);
            }
            fs::rename(src, dst).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn mark_migrated(ios_root: &Path, var_dir: &Path) -> Result<()> {
    let mig_path = var_dir.join("mobile/Library/Preferences/com.apple.migration.plist");
    if mig_path.exists() {
        return Ok(());
    }
    let sv_path = ios_root.join("System/Library/CoreServices/SystemVersion.plist");
    let build = plist::Value::from_file(&sv_path)
        .ok()
        .and_then(|v| {
            v.into_dictionary()?
                .get("ProductBuildVersion")?
                .as_string()
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| "24A437".into());

    let mut last_res = plist::Dictionary::new();
    last_res.insert("buildVersion".into(), plist::Value::String(build.clone()));
    last_res.insert("success".into(), plist::Value::Boolean(true));

    let mut disp = plist::Dictionary::new();
    disp.insert("EraseIsRapidReturnToService".into(), plist::Value::Boolean(false));
    disp.insert("SyntheticDidUpgrade".into(), plist::Value::Boolean(false));
    disp.insert("buildVersion".into(), plist::Value::String(build.clone()));

    let mut root = plist::Dictionary::new();
    root.insert("DMLastMigrationResults".into(), plist::Value::Dictionary(last_res));
    root.insert("DMUserDataDisposition".into(), plist::Value::Dictionary(disp));
    root.insert("LastSystemVersion".into(), plist::Value::String(build));
    write_xml_plist(&mig_path, root)
}

fn write_disabled_daemons(launchd_db_dir: &Path, is_watch: bool) -> Result<()> {
    fs::create_dir_all(launchd_db_dir).map_err(|e| e.to_string())?;
    let path = launchd_db_dir.join("disabled.plist");
    let mut disabled = plist::Value::from_file(&path)
        .ok()
        .and_then(plist::Value::into_dictionary)
        .unwrap_or_default();
    for &label in LAUNCHD_REENABLED_LABELS {
        disabled.remove(label);
    }
    for &label in LAUNCHD_DISABLED_LABELS {
        if is_watch && WATCH_OWN_LABELS.contains(&label) {
            continue;
        }
        disabled.insert(label.into(), plist::Value::Boolean(true));
    }
    if is_watch {
        for &label in WATCH_DISABLED_LABELS {
            disabled.insert(label.into(), plist::Value::Boolean(true));
        }
    }
    write_xml_plist(&path, disabled)?;
    let migrated = launchd_db_dir.join("disabled.migrated");
    if !migrated.exists() {
        fs::write(&migrated, b"").map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn job_program_path(job: &plist::Dictionary) -> Option<String> {
    if let Some(p) = job.get("Program").and_then(plist::Value::as_string) {
        if p.starts_with('/') {
            return Some(p.to_string());
        }
    }
    if let Some(arr) = job.get("ProgramArguments").and_then(plist::Value::as_array) {
        if let Some(first) = arr.first().and_then(plist::Value::as_string) {
            if first.starts_with('/') {
                return Some(first.to_string());
            }
        }
    }
    None
}

fn pac_strip_macho_in_place(path: &Path) {
    if !path.is_file() {
        return;
    }
    let Ok(mut bytes) = fs::read(path) else {
        return;
    };
    let Ok(parsed) = harmonios_format::macho::parse(&bytes) else {
        return;
    };
    if super::macho::is_arm64e_subtype(parsed.cpu_subtype)
        && pacstrip::strip_macho_code(&mut bytes)
            .map(|r| r.left.is_empty())
            .unwrap_or(false)
    {
        let off = parsed.slice_offset + 8;
        if off + 4 <= bytes.len() {
            bytes[off..off + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        let _ = fs::write(path, &bytes);
    }
}

fn pac_strip_simulator_standalone_plugins(ios_root: &Path) {
    const REL_PATHS: &[&str] = &[
        "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon",
        "System/Library/HIDPlugins/ServicePlugins/IOHIDEventServicePlugin.plugin/IOHIDEventServicePlugin",
        "System/Library/HIDPlugins/IOHIDKeyboardFilter.plugin/IOHIDKeyboardFilter",
        "System/Library/HIDPlugins/IOHIDEventProcessorFilter.plugin/IOHIDEventProcessorFilter",
        "System/Library/HIDPlugins/IOHIDPointerScrollFilter.plugin/IOHIDPointerScrollFilter",
    ];
    for rel in REL_PATHS {
        if let Some(resolved) = ipsw_fs::resolve_virtual_file(ios_root, &ios_root.join(rel)) {
            pac_strip_macho_in_place(&resolved);
        }
    }
}

fn copy_dir_recursive_if_absent(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        return Ok(());
    }
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    let mut symlinks_supported = true;
    for ent in fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))? {
        let ent = ent.map_err(|e| e.to_string())?;
        let src_path = ent.path();
        let dst_path = dst.join(ent.file_name());
        let meta = fs::symlink_metadata(&src_path).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            #[cfg(unix)]
            if let Ok(target) = fs::read_link(&src_path) {
                let _ = ipsw_fs::write_symlink_or_virtual(
                    &target.to_string_lossy(),
                    &dst_path,
                    &mut symlinks_supported,
                );
            }
        } else if let Some(target) = ipsw_fs::read_virtual_symlink(&src_path) {
            let _ = ipsw_fs::write_symlink_or_virtual(&target, &dst_path, &mut symlinks_supported);
        } else if meta.is_dir() {
            copy_dir_recursive_if_absent(&src_path, &dst_path)?;
        } else {
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!(
                    "copy {} -> {}: {e}",
                    src_path.display(),
                    dst_path.display()
                )
            })?;
        }
    }
    Ok(())
}

fn stage_and_collect_system_app_execs(
    ios_root: &Path,
    sysroot_apps_dir: &Path,
    seen_guest_paths: &mut BTreeSet<String>,
    extracted_execs: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let apps_dir = ios_root.join("Applications");
    fs::create_dir_all(&apps_dir).map_err(|e| e.to_string())?;

    if sysroot_apps_dir.is_dir() {
        for ent in fs::read_dir(sysroot_apps_dir).map_err(|e| e.to_string())? {
            let ent = ent.map_err(|e| e.to_string())?;
            let name = ent.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".app")
                || PRUNED_POSTER_APPS.contains(&name.as_str())
                || !ent.path().is_dir()
            {
                continue;
            }
            copy_dir_recursive_if_absent(&ent.path(), &apps_dir.join(&name))?;
        }
    }

    for ent in fs::read_dir(&apps_dir).map_err(|e| e.to_string())? {
        let ent = ent.map_err(|e| e.to_string())?;
        let app_name = ent.file_name().to_string_lossy().into_owned();
        if !app_name.ends_with(".app") || PRUNED_POSTER_APPS.contains(&app_name.as_str()) {
            continue;
        }
        let app_dir = ent.path();
        if !app_dir.is_dir() {
            continue;
        }
        let info_path = app_dir.join("Info.plist");
        let exe_name = plist::Value::from_file(&info_path)
            .ok()
            .and_then(|v| {
                v.into_dictionary()?
                    .get("CFBundleExecutable")?
                    .as_string()
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| app_name.trim_end_matches(".app").to_string());
        if exe_name.is_empty() || exe_name.contains('/') || exe_name.contains("..") {
            continue;
        }
        let host_exe = app_dir.join(&exe_name);
        let Some(host_exe) = ipsw_fs::resolve_virtual_file(ios_root, &host_exe) else {
            continue;
        };
        if let Ok(bytes) = fs::read(&host_exe) {
            if harmonios_format::macho::parse(&bytes).is_err() {
                continue;
            }
        } else {
            continue;
        }
        let guest_path = format!("/Applications/{app_name}/{exe_name}");
        if seen_guest_paths.insert(guest_path.clone()) {
            extracted_execs.push((guest_path, host_exe));
        }
        collect_bundles_in_dir(
            ios_root,
            &app_dir.join("PlugIns"),
            &format!("/Applications/{app_name}/PlugIns"),
            ".appex",
            seen_guest_paths,
            extracted_execs,
        );
        collect_bundles_in_dir(
            ios_root,
            &app_dir.join("Extensions"),
            &format!("/Applications/{app_name}/Extensions"),
            ".appex",
            seen_guest_paths,
            extracted_execs,
        );
        collect_bundles_in_dir(
            ios_root,
            &app_dir.join("XPCServices"),
            &format!("/Applications/{app_name}/XPCServices"),
            ".xpc",
            seen_guest_paths,
            extracted_execs,
        );
        collect_bundles_in_dir(
            ios_root,
            &app_dir.join("PlugIns"),
            &format!("/Applications/{app_name}/PlugIns"),
            ".bundle",
            seen_guest_paths,
            extracted_execs,
        );
        collect_bundles_in_dir(
            ios_root,
            &app_dir.join("Bundles"),
            &format!("/Applications/{app_name}/Bundles"),
            ".bundle",
            seen_guest_paths,
            extracted_execs,
        );
    }
    collect_system_extension_execs(ios_root, seen_guest_paths, extracted_execs)?;
    Ok(())
}

fn collect_bundles_in_dir(
    ios_root: &Path,
    dir: &Path,
    guest_dir: &str,
    suffix: &str,
    seen_guest_paths: &mut BTreeSet<String>,
    extracted_execs: &mut Vec<(String, PathBuf)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let bundle_name = ent.file_name().to_string_lossy().into_owned();
        if !bundle_name.ends_with(suffix) {
            continue;
        }
        let bundle_dir = ent.path();
        if !bundle_dir.is_dir() {
            continue;
        }
        let info_path = bundle_dir.join("Info.plist");
        let exe_name = plist::Value::from_file(&info_path)
            .ok()
            .and_then(|v| {
                v.into_dictionary()?
                    .get("CFBundleExecutable")?
                    .as_string()
                    .map(ToOwned::to_owned)
            })
            .unwrap_or_else(|| bundle_name.trim_end_matches(suffix).to_string());
        if exe_name.is_empty() || exe_name.contains('/') || exe_name.contains("..") {
            continue;
        }
        let host_exe = bundle_dir.join(&exe_name);
        let Some(host_exe) = ipsw_fs::resolve_virtual_file(ios_root, &host_exe) else {
            continue;
        };
        let Ok(bytes) = fs::read(&host_exe) else {
            continue;
        };
        if harmonios_format::macho::parse(&bytes).is_err() {
            continue;
        }
        let guest_path = format!("{guest_dir}/{bundle_name}/{exe_name}");
        if seen_guest_paths.insert(guest_path.clone()) {
            extracted_execs.push((guest_path, host_exe));
        }
    }
}

fn collect_bundles_recursive(
    ios_root: &Path,
    dir: &Path,
    guest_dir: &str,
    suffix: &str,
    max_depth: usize,
    seen_guest_paths: &mut BTreeSet<String>,
    extracted_execs: &mut Vec<(String, PathBuf)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<fs::DirEntry> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for ent in entries {
        let name = ent.file_name().to_string_lossy().into_owned();
        let entry_path = ent.path();
        if name.ends_with(suffix) {
            if !entry_path.is_dir() {
                continue;
            }
            let info_path = entry_path.join("Info.plist");
            let exe_name = plist::Value::from_file(&info_path)
                .ok()
                .and_then(|v| {
                    v.into_dictionary()?
                        .get("CFBundleExecutable")?
                        .as_string()
                        .map(ToOwned::to_owned)
                })
                .unwrap_or_else(|| name.trim_end_matches(suffix).to_string());
            if !exe_name.is_empty() && !exe_name.contains('/') && !exe_name.contains("..") {
                let host_exe = entry_path.join(&exe_name);
                if let Some(resolved_exe) = ipsw_fs::resolve_virtual_file(ios_root, &host_exe) {
                    if let Ok(bytes) = fs::read(&resolved_exe) {
                        if harmonios_format::macho::parse(&bytes).is_ok() {
                            let guest_path = format!("{guest_dir}/{name}/{exe_name}");
                            if seen_guest_paths.insert(guest_path.clone()) {
                                extracted_execs.push((guest_path, resolved_exe));
                            }
                        }
                    }
                }
            }
            if max_depth > 0 {
                let plugins = entry_path.join("PlugIns");
                if plugins.is_dir() {
                    collect_bundles_in_dir(
                        ios_root,
                        &plugins,
                        &format!("{guest_dir}/{name}/PlugIns"),
                        ".appex",
                        seen_guest_paths,
                        extracted_execs,
                    );
                    collect_bundles_in_dir(
                        ios_root,
                        &plugins,
                        &format!("{guest_dir}/{name}/PlugIns"),
                        ".bundle",
                        seen_guest_paths,
                        extracted_execs,
                    );
                }
            }
            continue;
        }
        if max_depth == 0 {
            continue;
        }
        // Recurse into real subdirectories (e.g. PreferenceBundles/AccountSettings/)
        // without following directory symlinks to prevent cycles.
        if let Ok(meta) = fs::symlink_metadata(&entry_path) {
            if meta.file_type().is_dir()
                && !name.ends_with(".lproj")
                && !name.ends_with(".xcassets")
                && !name.ends_with(".framework")
                && !matches!(
                    name.as_str(),
                    "Caches"
                        | "Assets"
                        | "AssetsV2"
                        | "Fonts"
                        | "LinguisticData"
                        | "VoiceServices"
                        | "Speech"
                        | "PreinstalledAssetsV2"
                )
            {
                collect_bundles_recursive(
                    ios_root,
                    &entry_path,
                    &format!("{guest_dir}/{name}"),
                    suffix,
                    max_depth - 1,
                    seen_guest_paths,
                    extracted_execs,
                );
            }
        }
    }
}

fn framework_file(rel: &str) -> bool {
    rel.contains(".framework/")
}

fn macho_magic(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some([0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe | 0xbf]))
}

fn has_macho_header(path: &Path) -> Result<bool> {
    let mut magic = [0; 4];
    let mut file = File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    match file.read_exact(&mut magic) {
        Ok(()) => Ok(macho_magic(&magic)),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

// Files normally streamed directly into RootFS may themselves be Mach-O images
// with arbitrary extensions. Keep only those binaries for AOT, and stream assets
// (including large .car files and localization data) without duplicating them.
fn stage_framework_binary(
    root: &Path,
    rel: &str,
    payload: &ipsw_fs::StreamedPayload<'_>,
) -> Result<bool> {
    use ipsw_fs::StreamedPayload;
    if !framework_file(rel) {
        return Ok(false);
    }
    let binary = match payload {
        StreamedPayload::Bytes(data) => macho_magic(data),
        StreamedPayload::SpillFile(path, _) => has_macho_header(path)?,
        _ => false,
    };
    if !binary {
        return Ok(false);
    }
    let dest = root.join(rel);
    let parent = dest.parent().ok_or("missing framework parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    if fs::symlink_metadata(&dest).is_ok_and(|m| m.is_symlink()) {
        fs::remove_file(&dest).map_err(|e| e.to_string())?;
    }
    match payload {
        StreamedPayload::Bytes(data) => fs::write(&dest, data),
        StreamedPayload::SpillFile(path, _) => fs::copy(path, &dest).map(|_| ()),
        _ => unreachable!(),
    }.map_err(|e| format!("stage {rel}: {e}"))?;
    Ok(true)
}

// Walk the entire mounted image once, including embedded and versioned
// frameworks. Directory links are aliases, not additional trees to descend.
fn collect_framework_execs(
    root: &Path,
    seen: &mut BTreeSet<String>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    let mut stack = vec![root.to_path_buf()];
    let mut binaries = BTreeMap::new();
    while let Some(dir) = stack.pop() {
        super::check_cancelled()?;
        for item in fs::read_dir(&dir).map_err(|e| format!("scan {}: {e}", dir.display()))? {
            let entry = item.map_err(|e| e.to_string())?;
            let ty = entry.file_type().map_err(|e| e.to_string())?;
            let path = entry.path();
            if ty.is_dir() {
                stack.push(path);
                continue;
            }
            if !ty.is_file() {
                continue;
            }
            let rel = path.strip_prefix(root).map_err(|e| e.to_string())?.to_string_lossy();
            // Directory entries use host separators, but both the filter and guest paths use POSIX.
            #[cfg(windows)]
            let rel = rel.replace(std::path::MAIN_SEPARATOR, "/");
            if !framework_file(&rel) || !has_macho_header(&path)? {
                continue;
            }
            let guest = format!("/{rel}");
            if seen.contains(&guest) {
                continue;
            }
            let bytes = fs::read(&path).map_err(|e| format!("read {guest}: {e}"))?;
            let Ok(image) = harmonios_format::macho::parse(&bytes) else {
                continue;
            };
            if matches!(image.file_type, 2 | 6 | 8) {
                binaries.insert(guest, path);
            }
        }
    }
    for (guest, path) in binaries {
        if seen.insert(guest.clone()) {
            out.push((guest, path));
        }
    }
    Ok(())
}

fn collect_system_extension_execs(
    ios_root: &Path,
    seen_guest_paths: &mut BTreeSet<String>,
    extracted_execs: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    // 1. All ExtensionKit system extensions (PosterBoard wallpaper providers,
    //    WidgetKit/Controls/Thumbnail/WebContent extensions, etc.)
    collect_bundles_in_dir(
        ios_root,
        &ios_root.join("System/Library/ExtensionKit/Extensions"),
        "/System/Library/ExtensionKit/Extensions",
        ".appex",
        seen_guest_paths,
        extracted_execs,
    );
    // 1b. Discover ALL standalone Mach-O `.bundle` and `.plugin` binaries under
    //     `/System/Library` (PreferenceBundles, NanoPreferenceBundles, Carousel
    //     SystemStates/ControlCenter, NanoTimeKit FaceBundles/ComplicationBundles,
    //     AccessibilityBundles, HIDPlugins, etc.) in one pass so lazy `dlopen`
    //     never hits missing AOT bundles across iOS or watchOS versions.
    for suffix in [".bundle", ".plugin"] {
        collect_bundles_recursive(
            ios_root,
            &ios_root.join("System/Library"),
            "/System/Library",
            suffix,
            4,
            seen_guest_paths,
            extracted_execs,
        );
    }
    // 2. CoreServices app plugins, extensions, and XPCServices
    if let Ok(rd) = fs::read_dir(ios_root.join("System/Library/CoreServices")) {
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().into_owned();
            if name.ends_with(".app") && ent.path().is_dir() {
                collect_bundles_in_dir(
                    ios_root,
                    &ent.path().join("PlugIns"),
                    &format!("/System/Library/CoreServices/{name}/PlugIns"),
                    ".appex",
                    seen_guest_paths,
                    extracted_execs,
                );
                collect_bundles_in_dir(
                    ios_root,
                    &ent.path().join("Extensions"),
                    &format!("/System/Library/CoreServices/{name}/Extensions"),
                    ".appex",
                    seen_guest_paths,
                    extracted_execs,
                );
                collect_bundles_in_dir(
                    ios_root,
                    &ent.path().join("XPCServices"),
                    &format!("/System/Library/CoreServices/{name}/XPCServices"),
                    ".xpc",
                    seen_guest_paths,
                    extracted_execs,
                );
            }
        }
    }
    collect_framework_execs(ios_root, seen_guest_paths, extracted_execs)
}

pub fn prune_launchd_cache_and_collect_programs(ios_root: &Path) -> Result<Vec<String>> {
    let xpc_dir = ios_root.join("System/Library/xpc");
    let cache_path = xpc_dir.join("launchd.plist");
    if !cache_path.is_file() {
        return Ok(Vec::new());
    }
    let orig_path = xpc_dir.join("launchd.plist.orig");
    let stamp_path = xpc_dir.join(".launchd.pruned");
    if !orig_path.is_file() {
        fs::copy(&cache_path, &orig_path).map_err(|e| format!("backup launchd.plist: {e}"))?;
    }

    let tv = fs::read_to_string(ios_root.join("System/Library/Caches/harmonios/identity"))
        .ok()
        .and_then(|text| text.lines().find_map(|line| {
            TvGuest::from_model(line.strip_prefix("machine=")?)
        }));
    let stamp = tv.map(TvGuest::launcher).unwrap_or(LAUNCHD_PRUNE_VERSION);
    let already_stamped = fs::read_to_string(&stamp_path)
        .map(|s| s == stamp)
        .unwrap_or(false);

    let src_to_read = if already_stamped {
        &cache_path
    } else {
        &orig_path
    };
    let mut doc = plist::Value::from_file(src_to_read)
        .map_err(|e| format!("parse {}: {e}", src_to_read.display()))?
        .into_dictionary()
        .ok_or("launchd.plist root is not a dictionary")?;

    let is_watch = is_watchos_root(ios_root);
    let mut keep_set: BTreeSet<&str> = LAUNCHD_CORE_KEEP_LABELS.iter().copied().collect();
    if is_watch {
        keep_set.extend(WATCH_KEEP_LABELS.iter().copied());
    }
    if let Some(guest) = tv {
        keep_set.insert(guest.launcher());
    }
    let eager_set: BTreeSet<&str> = LAUNCHD_EAGER_LABELS.iter().copied().collect();
    let mut disabled_set: BTreeSet<&str> = LAUNCHD_DISABLED_LABELS
        .iter()
        .copied()
        .filter(|l| !(is_watch && WATCH_OWN_LABELS.contains(l)))
        .collect();
    if is_watch {
        disabled_set.extend(WATCH_DISABLED_LABELS.iter().copied());
    }

    let mut core_programs = BTreeSet::new();
    for &extra in EXTRA_BOOT_DAEMON_PATHS {
        core_programs.insert(format!("/{}", extra.trim_start_matches('/')));
    }

    if let Some(lds) = doc
        .get_mut("LaunchDaemons")
        .and_then(plist::Value::as_dictionary_mut)
    {
        let keys: Vec<String> = lds.keys().cloned().collect();
        for key in keys {
            let remove_job = {
                let Some(job) = lds.get_mut(&key).and_then(plist::Value::as_dictionary_mut) else {
                    continue;
                };
                let label = job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("")
                    .to_string();
                if keep_set.contains(label.as_str()) || eager_set.contains(label.as_str()) {
                    if let Some(prog) = job_program_path(job) {
                        core_programs.insert(prog);
                    }
                    false
                } else if disabled_set.contains(label.as_str()) {
                    true
                } else {
                    // `pruneLaunchdDocFor`: keep all non-disabled
                    // daemons in `launchd.plist` on-demand with `MachServices` intact
                    // and compile their executables into `iossystm.hsp`.
                    if let Some(prog) = job_program_path(job) {
                        core_programs.insert(prog);
                    }
                    if !already_stamped {
                        job.remove("RunAtLoad");
                        job.remove("KeepAlive");
                        job.remove("LaunchEvents");
                    }
                    false
                }
            };
            if remove_job && !already_stamped {
                lds.remove(&key);
            }
        }
    }

    if !already_stamped {
        plist::Value::Dictionary(doc)
            .to_file_binary(&cache_path)
            .map_err(|e| format!("write pruned launchd.plist: {e}"))?;
        fs::write(&stamp_path, stamp).map_err(|e| e.to_string())?;
    }

    Ok(core_programs.into_iter().collect())
}

// ============================================================================
// 4. End-to-End `prepare-ios-system` Packager (`ios-root` + `iossystm.hsp`)
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemTargetEntry {
    pub guest_path: String,
    pub soname: String,
    pub elf_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedIosSystemManifest {
    pub build_version: String,
    pub product_version: String,
    pub cache_uuid: String,
    pub overlay_soname: String,
    pub overlay_blocks: usize,
    pub overlay_bytes: usize,
    pub quartzcore_patch: QuartzCorePatchSpec,
    #[serde(default)]
    pub hid_bundle_embedded: bool,
    pub targets: Vec<SystemTargetEntry>,
}

fn make_system_soname(guest_path: &str, used: &mut BTreeSet<String>) -> String {
    let leaf = Path::new(guest_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("daemon");
    let mut slug = String::with_capacity(leaf.len());
    for ch in leaf.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('_');
        }
    }
    if slug.is_empty() {
        slug.push_str("bin");
    }
    let base = format!("libhm_sys_{slug}.so");
    if used.insert(base.clone()) {
        return base;
    }
    let mut h = Sha256::new();
    h.update(guest_path.as_bytes());
    let short = &format!("{:x}", h.finalize())[..6];
    let dedup = format!("libhm_sys_{slug}_{short}.so");
    used.insert(dedup.clone());
    dedup
}

fn try_extract_from_readers(
    ios_root: &Path,
    readers: &mut [ipsw_fs::ApfsReader],
    rel: &str,
) -> Result<Option<PathBuf>> {
    let Some(dest) = ipsw_fs::resolve_virtual_dest(ios_root, rel) else {
        return Ok(None);
    };
    if let Some(resolved) = ipsw_fs::resolve_virtual_file(ios_root, &dest) {
        return Ok(Some(resolved));
    }
    let rel_trimmed = rel.trim_start_matches('/');
    for reader in readers.iter_mut() {
        for vol_idx in 0..reader.volumes().len() {
            if reader.extract_file_to_path(vol_idx, rel_trimmed, &dest)? {
                return Ok(ipsw_fs::resolve_virtual_file(ios_root, &dest).or(Some(dest)));
            }
            if let Some(stripped) = rel_trimmed.strip_prefix("System/Cryptexes/OS/") {
                if reader.extract_file_to_path(vol_idx, stripped, &dest)? {
                    return Ok(ipsw_fs::resolve_virtual_file(ios_root, &dest).or(Some(dest)));
                }
            } else {
                let cryptex_rel = format!("System/Cryptexes/OS/{rel_trimmed}");
                if reader.extract_file_to_path(vol_idx, &cryptex_rel, &dest)? {
                    return Ok(ipsw_fs::resolve_virtual_file(ios_root, &dest).or(Some(dest)));
                }
            }
        }
    }
    Ok(None)
}

fn extract_tree_from_readers(
    readers: &mut [ipsw_fs::ApfsReader],
    rel: &str,
    dest: &Path,
) -> Result<usize> {
    const SKIP_DIRS: &[&str] = &["SC_Info", "Watch"];
    let rel_trimmed = rel.trim_start_matches('/');
    let mut total = 0usize;
    for reader in readers.iter_mut() {
        for vol_idx in 0..reader.volumes().len() {
            total += reader.extract_tree_filtered(vol_idx, rel_trimmed, dest, SKIP_DIRS)?;
            let cryptex_rel = format!("System/Cryptexes/OS/{rel_trimmed}");
            total += reader.extract_tree_filtered(vol_idx, &cryptex_rel, dest, SKIP_DIRS)?;
        }
    }
    Ok(total)
}

fn find_device_tree_member_in_ipsw(ipsw_path: &Path) -> Result<(String, Vec<u8>)> {
    let f = File::open(ipsw_path).map_err(|e| e.to_string())?;
    let mut z = ZipArchive::new(f).map_err(|e| e.to_string())?;
    let mut candidate = None;
    for i in 0..z.len() {
        let entry = z.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name();
        if name.starts_with("Firmware/all_flash/DeviceTree.") && name.ends_with(".im4p") {
            // J490AP is the tabletop model in a combined HomeView restore.
            if name.eq_ignore_ascii_case("Firmware/all_flash/DeviceTree.j490ap.im4p") {
                candidate = Some(name.to_string());
                break;
            }
            candidate.get_or_insert_with(|| name.to_string());
        }
    }
    let member = candidate.ok_or("no Firmware/all_flash/DeviceTree.*.im4p found in IPSW")?;
    let mut entry = z.by_name(&member).map_err(|e| e.to_string())?;
    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    Ok((member, bytes))
}

/// Reject a mismatched guest before replacing any VM files. Use the
/// DeviceTree, since both products identify themselves as Apple TVOS.
/// Supports both `.ipsw` ZIP archives and Apple TV full OTA `.aea` archives.
pub fn validate_tv_firmware(path: &Path, target: &str) -> Result<()> {
    let expected = match target {
        "tvOS" => Some(TvGuest::AppleTv),
        "HomeView" => Some(TvGuest::HomeView),
        _ => None,
    };
    let (_, bytes) = if super::ota_aea::is_aea_file(path) {
        let fcs_cache = std::env::temp_dir().join("harmonios_fcs_keys");
        let _ = fs::create_dir_all(&fcs_cache);
        super::ota_aea::extract_device_tree_from_ota_aea(path, &fcs_cache)?
    } else {
        find_device_tree_member_in_ipsw(path)?
    };
    let dt = parse_device_tree(&decode_device_tree_bytes(&bytes)?)?;
    let model = dt.prop("model").map(harmonios_format::iokit_registry::cstr_bytes).unwrap_or_default();
    let actual = TvGuest::from_model(model);
    if expected != actual || (actual.is_none() &&
        (model.starts_with("AppleTV") || model.starts_with("HomeAccessory"))) {
        return Err(format!("固件机型 {model} 与目标实例 {target} 不匹配或暂不支持").into());
    }
    Ok(())
}

pub struct PrepareIosSystemOptions<'a> {
    pub ipsw_path: &'a Path,
    pub out_dir: &'a Path,
    pub existing_cryptex_dmg: Option<&'a Path>,
    pub existing_rootfs_dmg: Option<&'a Path>,
    pub existing_cache_primary: Option<&'a Path>,
    pub ioscache_so: &'a Path,
    pub template_ioscache_hsp: &'a Path,
    pub host_bundle_name: &'a str,
    pub version_code: u32,
}

pub fn prepare_ios_simulator_system(
    opts: &PrepareIosSystemOptions<'_>,
) -> Result<PreparedIosSystemManifest> {
    fs::create_dir_all(opts.out_dir).map_err(|e| e.to_string())?;
    let ios_root = opts.out_dir.join("ios-root");
    let work_dir = opts.out_dir.join(".prep_work");
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = opts
        .ioscache_so
        .parent()
        .map(|p| p.join(".fcs_keys"))
        .unwrap_or_else(|| opts.out_dir.join(".fcs_keys"));

    super::emit_progress(5, "Inspecting IPSW & DeviceTree...");
    let summary = ipsw_fs::inspect_ipsw(opts.ipsw_path)?;
    let (_dt_member, dt_im4p_bytes) = find_device_tree_member_in_ipsw(opts.ipsw_path)?;

    // 1. Single-pass Cryptex SystemOS DMG: decrypt -> open APFS ONCE -> extract cache + SystemOS + QC patches -> reclaim DMG
    let cryptex_dmg_path = if let Some(existing) = opts.existing_cryptex_dmg.filter(|p| p.is_file())
    {
        existing.to_path_buf()
    } else if let Some(sys_member) = summary
        .system_os_member
        .as_deref()
        .or(summary.rootfs_member.as_deref())
    {
        let label = if summary.system_os_member.is_some() {
            "SystemOS Cryptex"
        } else {
            "OS RootFS"
        };
        let leaf = Path::new(sys_member)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("SystemOS.dmg.aea");
        let dec_path = work_dir.join(leaf.trim_end_matches(".aea"));
        if !dec_path.is_file() {
            super::emit_progress(10, &format!("Streaming & decrypting {label} DMG..."));
            super::aea_decrypt::decrypt_aea_from_ipsw_member(
                opts.ipsw_path,
                sys_member,
                &dec_path,
                &fcs_cache,
                |w, total| {
                    if let Some(scaled) = w.saturating_mul(12).checked_div(total) {
                        let pct = 10 + scaled.min(12) as u32;
                        super::emit_progress(
                            pct,
                            &format!(
                                "Decrypting {label} ({:.1}/{:.1} GB)...",
                                w as f64 / 1e9,
                                total as f64 / 1e9
                            ),
                        );
                    }
                },
            )?;
        }
        dec_path
    } else {
        return Err("IPSW missing Cryptex1,SystemOS and OS entries".into());
    };

    super::emit_progress(23, "Opening SystemOS APFS volume (single-pass)...");
    let mut sys_readers = [ipsw_fs::ApfsReader::open(&cryptex_dmg_path)?];
    let primary_cache = if let Some(existing) = opts.existing_cache_primary.filter(|p| p.is_file())
    {
        existing.to_path_buf()
    } else {
        super::emit_progress(24, "Extracting dyld_shared_cache_arm64e from SystemOS...");
        let cache_extract_dir = work_dir.join("extracted_cache");
        let map = ipsw_fs::extract_cache_from_apfs_reader(&mut sys_readers[0], &cache_extract_dir)?;
        map.values()
            .find(|p| p.file_name().and_then(|n| n.to_str()) == Some("dyld_shared_cache_arm64e"))
            .cloned()
            .ok_or("dyld_shared_cache_arm64e missing after extraction")?
    };

    let _ = extract_full_rootfs_from_readers(
        &mut sys_readers,
        &ios_root,
        true,
        28,
        33,
        "全量解压 SystemOS",
    )?;
    let mut unresolved_root_files: Vec<&str> = Vec::new();
    for &rel in SIMULATOR_ROOT_FILES {
        if try_extract_from_readers(&ios_root, &mut sys_readers, rel)?.is_none() {
            unresolved_root_files.push(rel);
        }
    }

    super::emit_progress(34, "Resolving QuartzCore WindowServer sw_renderer symbols...");
    let qc_patch = resolve_quartzcore_windowserver_patches_with_reader(
        &primary_cache,
        Some(&mut sys_readers[0]),
    )?;
    drop(sys_readers);
    if cryptex_dmg_path.starts_with(&work_dir) {
        let _ = fs::remove_file(&cryptex_dmg_path);
    }

    // 2. Single-pass RootFS DMG: decrypt -> open APFS ONCE -> extract filtered RootFS + daemons -> reclaim DMG
    let rootfs_dmg_path = if let Some(existing) = opts.existing_rootfs_dmg.filter(|p| p.is_file()) {
        existing.to_path_buf()
    } else {
        let rf_member = summary
            .rootfs_member
            .as_deref()
            .ok_or("IPSW missing RootFS OS entry")?;
        let leaf = Path::new(rf_member)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("RootFS.dmg.aea");
        let dec_path = work_dir.join(leaf.trim_end_matches(".aea"));
        if !dec_path.is_file() {
            super::emit_progress(36, "Streaming & decrypting RootFS DMG...");
            super::aea_decrypt::decrypt_aea_from_ipsw_member(
                opts.ipsw_path,
                rf_member,
                &dec_path,
                &fcs_cache,
                |w, total| {
                    if let Some(scaled) = w.saturating_mul(18).checked_div(total) {
                        let pct = 36 + scaled.min(18) as u32;
                        super::emit_progress(
                            pct,
                            &format!(
                                "Decrypting RootFS ({:.1}/{:.1} GB)...",
                                w as f64 / 1e9,
                                total as f64 / 1e9
                            ),
                        );
                    }
                },
            )?;
        }
        dec_path
    };

    super::emit_progress(54, "Opening RootFS APFS volume...");
    let mut readers = [ipsw_fs::ApfsReader::open(&rootfs_dmg_path)?];

    // 3. Default-full extraction with size blacklist across RootFS
    let _ = extract_full_rootfs_from_readers(
        &mut readers,
        &ios_root,
        true,
        55,
        69,
        "全量解压 iOS 系统根目录",
    )?;
    for &rel in &unresolved_root_files {
        if try_extract_from_readers(&ios_root, &mut readers, rel)?.is_none() {
            return Err(format!("required boot file '{rel}' not found in firmware APFS"));
        }
    }
    pac_strip_simulator_standalone_plugins(&ios_root);
    write_rootfs_extract_stamp(&ios_root)?;

    // 4. Build registry.bin + identity, prepare /private/var, and prune launchd.plist
    super::emit_progress(70, "Building IOKit registry.bin & preparing /private/var...");
    install_iokit_registry_to_root(&dt_im4p_bytes, &ios_root)?;
    let core_programs = prepare_ios_data_volume_and_launchd(&ios_root, false)?;

    // 5. Collect every kept LaunchDaemon executable referenced by launchd.plist
    super::emit_progress(73, "Collecting kept LaunchDaemon executables...");
    let mut extracted_execs: Vec<(String, PathBuf)> = Vec::new();
    let mut seen_guest_paths = BTreeSet::new();
    for guest_path in core_programs {
        let rel = guest_path.trim_start_matches('/');
        if rel.is_empty() || !seen_guest_paths.insert(guest_path.clone()) {
            continue;
        }
        if let Some(host_bin) = try_extract_from_readers(&ios_root, &mut readers, rel)? {
            extracted_execs.push((guest_path, host_bin));
        }
    }

    // Release APFS reader and reclaim temporary 9.5 GB RootFS DMG immediately
    drop(readers);
    if rootfs_dmg_path.starts_with(&work_dir) {
        let _ = fs::remove_file(&rootfs_dmg_path);
    }

    if let Some(sysroot_dir) = opts.ioscache_so.parent() {
        stage_and_collect_system_app_execs(
            &ios_root,
            &sysroot_dir.join("system_apps"),
            &mut seen_guest_paths,
            &mut extracted_execs,
        )?;
    }

    // Also PAC-strip standalone PlugInKitDaemon & HID plugin dylibs on disk if present
    pac_strip_simulator_standalone_plugins(&ios_root);
    println!(
        "    QuartzCore patches ({}): AccelServer::renderer={:#x} -> B sw_renderer={:#x} ({:#010x}), CAMetalContextCreate={:#x}",
        qc_patch.cache_uuid,
        qc_patch.accel_renderer_addr,
        qc_patch.sw_renderer_addr,
        qc_patch.branch_word,
        qc_patch.metal_context_create_addr
    );

    // 7. Compute deduplicated missing shared-cache __TEXT overlays across ALL system binaries
    super::emit_progress(80, "Computing deduplicated shared-cache __TEXT overlays...");
    let exec_host_paths: Vec<PathBuf> = extracted_execs.iter().map(|(_, p)| p.clone()).collect();
    let shared_overlays = cache_pack::compute_merged_missing_cache_overlays(
        &exec_host_paths,
        &primary_cache,
        opts.ioscache_so,
    )?;
    let overlay_blocks = shared_overlays.len();
    let overlay_bytes: usize = shared_overlays.iter().map(|o| o.bytes.len()).sum();
    println!(
        "    shared system cache overlays: {} blocks ({:.2} MiB)",
        overlay_blocks,
        overlay_bytes as f64 / (1024.0 * 1024.0)
    );

    let backboardd_patch_overlays = cache_pack::extract_patched_cache_overlay_pages(
        &primary_cache,
        &[
            (qc_patch.accel_renderer_addr, vec![qc_patch.branch_word]),
            (
                qc_patch.metal_context_create_addr,
                vec![0xD280_0000, 0xD65F_03C0],
            ),
        ],
    )?;

    // 8. Batch-compile all system executables into `libhm_sys_*.so` in pure Rust
    super::emit_progress(85, "Preloading shared-cache AOT context...");
    let preload_ctx = macho::PreloadedArm64eCacheContext::load(&primary_cache)?;
    let so_dir = work_dir.join("so");
    fs::create_dir_all(&so_dir).map_err(|e| e.to_string())?;

    let overlay_soname = "libhm_sys_launchd.so".to_string();
    let (so_files, targets) = compile_daemons_parallel(
        &extracted_execs,
        &preload_ctx,
        &overlay_soname,
        &shared_overlays,
        &backboardd_patch_overlays,
        &so_dir,
        86,
        95,
    )?;

    let manifest = PreparedIosSystemManifest {
        build_version: summary.build_version,
        product_version: summary.product_version,
        cache_uuid: preload_ctx.cache_uuid_hex,
        overlay_soname,
        overlay_blocks,
        overlay_bytes,
        quartzcore_patch: qc_patch,
        hid_bundle_embedded: true,
        targets,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    fs::write(ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json"), &manifest_bytes)
        .map_err(|e| e.to_string())?;
    fs::write(opts.out_dir.join("ios-system-targets.json"), &manifest_bytes)
        .map_err(|e| e.to_string())?;

    // 9. Package `iossystm-unsigned.hsp`
    super::emit_progress(96, "Packaging iossystm-unsigned.hsp...");
    let unsigned_hsp = opts.out_dir.join("iossystm-unsigned.hsp");
    hap_repack::repack_iossystem_hsp(
        opts.template_ioscache_hsp,
        &so_files,
        Some(&manifest_bytes),
        opts.host_bundle_name,
        opts.version_code,
        &unsigned_hsp,
    )?;

    // Clean up temporary cache / ELF staging directory to reclaim disk space
    let _ = fs::remove_dir_all(&work_dir);

    super::emit_progress(100, "iOS simulator system root & iossystm.hsp ready");
    Ok(manifest)
}

/// Incrementally append any missing `EXTRA_BOOT_DAEMON_PATHS` AOT targets (such as
/// `/usr/libexec/launchd_cache_loader`) onto an already-built `iossystm.hsp` without
/// re-extracting or re-compiling the 58+ existing daemons, writing only a small delta
/// `ios-root/` tree containing the newly added PAC-stripped Mach-Os and updated manifest.
pub fn patch_ios_simulator_targets(
    prev_iossystm_hsp: &Path,
    opts: &PrepareIosSystemOptions<'_>,
    missing_root_trees: &[String],
) -> Result<PreparedIosSystemManifest> {
    fs::create_dir_all(opts.out_dir).map_err(|e| e.to_string())?;
    let ios_root = opts.out_dir.join("ios-root");
    let work_dir = opts.out_dir.join(".prep_work");
    let so_dir = work_dir.join("so");
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&so_dir).map_err(|e| e.to_string())?;
    let fcs_cache = opts
        .ioscache_so
        .parent()
        .map(|p| p.join(".fcs_keys"))
        .unwrap_or_else(|| opts.out_dir.join(".fcs_keys"));

    super::emit_progress(5, "Reading existing iossystm.hsp targets...");
    let mut zin = ZipArchive::new(File::open(prev_iossystm_hsp).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;

    let mut manifest_raw = Vec::new();
    {
        let mut mf = zin
            .by_name("resources/rawfile/ios-system-targets.json")
            .map_err(|e| format!("prev iossystm.hsp missing ios-system-targets.json: {e}"))?;
        mf.read_to_end(&mut manifest_raw)
            .map_err(|e| e.to_string())?;
    }
    let mut manifest: PreparedIosSystemManifest =
        serde_json::from_slice(&manifest_raw).map_err(|e| e.to_string())?;

    let mut so_files: Vec<(String, PathBuf)> = Vec::new();
    let mut used_sonames = BTreeSet::new();
    let mut existing_guest_paths = BTreeSet::new();
    for t in &manifest.targets {
        existing_guest_paths.insert(t.guest_path.clone());
        used_sonames.insert(t.soname.clone());
    }

    for i in 0..zin.len() {
        let mut entry = zin.by_index(i).map_err(|e| e.to_string())?;
        let name = entry.name().to_string();
        if let Some(soname) = name.strip_prefix("libs/arm64/") {
            if soname.ends_with(".so") && !soname.contains('/') {
                let dst = so_dir.join(soname);
                let mut out = File::create(&dst).map_err(|e| e.to_string())?;
                std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
                used_sonames.insert(soname.to_string());
                so_files.push((soname.to_string(), dst));
            }
        }
    }
    drop(zin);

    let missing_rels: Vec<&str> = EXTRA_BOOT_DAEMON_PATHS
        .iter()
        .copied()
        .filter(|rel| !existing_guest_paths.contains(&format!("/{rel}")))
        .collect();

    if !missing_rels.is_empty() || !missing_root_trees.is_empty() {
        super::emit_progress(10, "Inspecting IPSW for incremental system targets & resources...");
        let summary = ipsw_fs::inspect_ipsw(opts.ipsw_path)?;

        let rootfs_dmg_path =
            if let Some(existing) = opts.existing_rootfs_dmg.filter(|p| p.is_file()) {
                existing.to_path_buf()
            } else {
                let rf_member = summary
                    .rootfs_member
                    .as_deref()
                    .ok_or("IPSW missing RootFS OS entry")?;
                let leaf = Path::new(rf_member)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("RootFS.dmg.aea");
                let dec_path = work_dir.join(leaf.trim_end_matches(".aea"));
                if !dec_path.is_file() {
                    super::emit_progress(15, "Streaming & decrypting RootFS DMG...");
                    super::aea_decrypt::decrypt_aea_from_ipsw_member(
                        opts.ipsw_path,
                        rf_member,
                        &dec_path,
                        &fcs_cache,
                        |w, total| {
                            if let Some(scaled) = w.saturating_mul(35).checked_div(total) {
                                let pct = 15 + scaled.min(35) as u32;
                                super::emit_progress(
                                    pct,
                                    &format!(
                                        "Decrypting RootFS ({:.1}/{:.1} GB)...",
                                        w as f64 / 1e9,
                                        total as f64 / 1e9
                                    ),
                                );
                            }
                        },
                    )?;
                }
                dec_path
            };

        let wants_full_rootfs = missing_root_trees
            .iter()
            .any(|t| t == ROOTFS_FULL_UPGRADE_TOKEN);
        let mut root_readers = vec![ipsw_fs::ApfsReader::open(&rootfs_dmg_path)?];
        let mut extracted_new: Vec<(String, PathBuf)> = Vec::new();
        let mut seen_new_paths: BTreeSet<String> = existing_guest_paths.clone();
        if wants_full_rootfs {
            super::emit_progress(45, "全量补齐 RootFS 系统目录...");
            let _ = extract_full_rootfs_from_readers(
                &mut root_readers,
                &ios_root,
                false,
                45,
                56,
                "全量补齐 RootFS",
            )?;
        }
        let mut unresolved_rels: Vec<&str> = Vec::new();
        for rel in &missing_rels {
            let guest_path = format!("/{rel}");
            if let Some(host_bin) = try_extract_from_readers(&ios_root, &mut root_readers, rel)? {
                if seen_new_paths.insert(guest_path.clone()) {
                    extracted_new.push((guest_path, host_bin));
                }
            } else {
                unresolved_rels.push(rel);
            }
        }
        let mut unresolved_trees: Vec<&str> = Vec::new();
        let explicit_trees: Vec<&str> = missing_root_trees
            .iter()
            .map(String::as_str)
            .filter(|t| *t != ROOTFS_FULL_UPGRADE_TOKEN)
            .collect();
        if !explicit_trees.is_empty() {
            super::emit_progress(57, "Extracting missing iOS 27 framework configs from RootFS...");
            for tree in explicit_trees {
                let dest = ios_root.join(tree);
                let count = extract_tree_from_readers(&mut root_readers, tree, &dest)?;
                if count == 0 {
                    unresolved_trees.push(tree);
                }
            }
        }
        drop(root_readers);
        if rootfs_dmg_path.starts_with(&work_dir) {
            let _ = fs::remove_file(&rootfs_dmg_path);
        }

        let need_cryptex = wants_full_rootfs
            || !unresolved_rels.is_empty()
            || !unresolved_trees.is_empty()
            || !extracted_new.is_empty();
        let cryptex_dmg_path = if need_cryptex {
            if let Some(existing) = opts.existing_cryptex_dmg.filter(|p| p.is_file()) {
                Some(existing.to_path_buf())
            } else if let Some(sys_member) = summary.system_os_member.as_deref() {
                let leaf = Path::new(sys_member)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("SystemOS.dmg.aea");
                let dec_path = work_dir.join(leaf.trim_end_matches(".aea"));
                if !dec_path.is_file() {
                    super::emit_progress(60, "Streaming & decrypting SystemOS Cryptex DMG...");
                    super::aea_decrypt::decrypt_aea_from_ipsw_member(
                        opts.ipsw_path,
                        sys_member,
                        &dec_path,
                        &fcs_cache,
                        |_, _| {},
                    )?;
                }
                Some(dec_path)
            } else {
                None
            }
        } else {
            None
        };

        if let Some(ref cpath) = cryptex_dmg_path {
            if wants_full_rootfs || !unresolved_rels.is_empty() || !unresolved_trees.is_empty() {
                let mut cryptex_readers = vec![ipsw_fs::ApfsReader::open(cpath)?];
                if wants_full_rootfs {
                    let _ = extract_full_rootfs_from_readers(
                        &mut cryptex_readers,
                        &ios_root,
                        false,
                        62,
                        68,
                        "全量补齐 SystemOS",
                    )?;
                }
                for rel in unresolved_rels {
                    let guest_path = format!("/{rel}");
                    if let Some(host_bin) =
                        try_extract_from_readers(&ios_root, &mut cryptex_readers, rel)?
                    {
                        if seen_new_paths.insert(guest_path.clone()) {
                            extracted_new.push((guest_path, host_bin));
                        }
                    }
                }
                for tree in unresolved_trees {
                    let dest = ios_root.join(tree);
                    let _ = extract_tree_from_readers(&mut cryptex_readers, tree, &dest)?;
                }
                drop(cryptex_readers);
            }
        }

        if wants_full_rootfs {
            if let Ok(all_progs) = prepare_ios_data_volume_and_launchd(&ios_root, false) {
                for guest_path in all_progs {
                    let rel = guest_path.trim_start_matches('/');
                    let dest = ios_root.join(rel);
                    if !rel.is_empty()
                        && dest.is_file()
                        && seen_new_paths.insert(guest_path.clone())
                    {
                        extracted_new.push((guest_path, dest));
                    }
                }
            }
            pac_strip_simulator_standalone_plugins(&ios_root);
            let _ = write_rootfs_extract_stamp(&ios_root);
        }

        if !extracted_new.is_empty() {
            let cryptex_ref = cryptex_dmg_path
                .as_ref()
                .ok_or("IPSW missing Cryptex1,SystemOS and OS entries")?;
            super::emit_progress(70, "Loading dyld_shared_cache AOT context...");
            let primary_cache =
                if let Some(existing) = opts.existing_cache_primary.filter(|p| p.is_file()) {
                    existing.to_path_buf()
                } else {
                    let cache_extract_dir = work_dir.join("extracted_cache");
                    let map = ipsw_fs::extract_cache_from_dmg_no_hdiutil(
                        cryptex_ref,
                        &cache_extract_dir,
                    )?;
                    map.values()
                        .find(|p| {
                            p.file_name().and_then(|n| n.to_str())
                                == Some("dyld_shared_cache_arm64e")
                        })
                        .cloned()
                        .ok_or("dyld_shared_cache_arm64e missing after extraction")?
                };
            let preload_ctx = macho::PreloadedArm64eCacheContext::load(&primary_cache)?;
            let total_new = extracted_new.len();
            for (idx, (guest_path, host_path)) in extracted_new.iter().enumerate() {
                let soname = make_system_soname(guest_path, &mut used_sonames);
                let pct = 80 + ((idx * 14) / total_new.max(1)) as u32;
                super::emit_progress(
                    pct,
                    &format!("Compiling {guest_path} -> {soname} ({}/{total_new})...", idx + 1),
                );
                let ovs = cache_pack::compute_merged_missing_cache_overlays(
                    std::slice::from_ref(host_path),
                    &primary_cache,
                    opts.ioscache_so,
                )
                .unwrap_or_default();
                match macho::build_arm64e_system_target_elf_bytes(
                    host_path,
                    &preload_ctx,
                    &soname,
                    ovs,
                ) {
                    Ok((elf_bytes, normalized_macho, _)) => {
                        fs::write(host_path, &normalized_macho).map_err(|e| e.to_string())?;
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let _ =
                                fs::set_permissions(host_path, fs::Permissions::from_mode(0o755));
                        }
                        let so_path = so_dir.join(&soname);
                        let elf_len = elf_bytes.len();
                        fs::write(&so_path, &elf_bytes).map_err(|e| e.to_string())?;
                        so_files.push((soname.clone(), so_path));
                        manifest.targets.push(SystemTargetEntry {
                            guest_path: guest_path.clone(),
                            soname,
                            elf_bytes: elf_len,
                        });
                    }
                    Err(err) => {
                        if guest_path == "/usr/libexec/launchd_cache_loader" {
                            return Err(format!(
                                "critical target {guest_path} failed AOT compilation: {err}"
                            ));
                        }
                        eprintln!("    [skip non-AOT delta daemon {guest_path}]: {err}");
                        let _ = fs::remove_file(host_path);
                    }
                }
            }
        }
        if let Some(cpath) = cryptex_dmg_path {
            if cpath.starts_with(&work_dir) {
                let _ = fs::remove_file(&cpath);
            }
        }
    }

    manifest
        .targets
        .sort_by(|a, b| a.guest_path.cmp(&b.guest_path));
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let manifest_dest = ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json");
    if let Some(parent) = manifest_dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&manifest_dest, &manifest_bytes).map_err(|e| e.to_string())?;
    fs::write(opts.out_dir.join("ios-system-targets.json"), &manifest_bytes)
        .map_err(|e| e.to_string())?;

    super::emit_progress(96, "Repacking incremental iossystm-unsigned.hsp...");
    let unsigned_hsp = opts.out_dir.join("iossystm-unsigned.hsp");
    hap_repack::repack_iossystem_hsp(
        opts.template_ioscache_hsp,
        &so_files,
        Some(&manifest_bytes),
        opts.host_bundle_name,
        opts.version_code,
        &unsigned_hsp,
    )?;
    let _ = fs::remove_dir_all(&work_dir);
    super::emit_progress(100, "Incremental iossystm.hsp & delta ios-root ready");
    Ok(manifest)
}

type CompiledDaemonEntry = (String, PathBuf, SystemTargetEntry);
type CompiledDaemonList = Vec<(String, PathBuf)>;
type DaemonCompileSlot = Option<Result<Option<CompiledDaemonEntry>>>;

/// Read `MemAvailable` (in MiB) from `/proc/meminfo` on Linux/HarmonyOS so
/// heavy IPSW compilation steps can throttle concurrency under tight RAM.
fn available_ram_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/meminfo").ok()?;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("MemAvailable:") {
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return Some(kb / 1024);
            }
        }
        None
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Choose a safe worker count for parallel daemon AOT compilation based on
/// platform and live available RAM (avoiding 8-thread OOM spikes on phones).
fn daemon_compile_worker_count(total_bins: usize) -> usize {
    let hw = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let ram_cap = match available_ram_mb() {
        Some(mb) if mb < 2500 => 1,
        Some(mb) if mb < 4500 => 2,
        _ => {
            #[cfg(any(target_env = "ohos", target_os = "android"))]
            {
                2
            }
            #[cfg(not(any(target_env = "ohos", target_os = "android")))]
            {
                8
            }
        }
    };
    hw.min(ram_cap).max(1).min(total_bins.max(1))
}

#[allow(clippy::too_many_arguments)]
fn compile_daemons_parallel(
    extracted_execs: &[(String, PathBuf)],
    preload_ctx: &macho::PreloadedArm64eCacheContext,
    overlay_soname: &str,
    shared_overlays: &[elf_builder::CacheOverlayData],
    backboardd_patch_overlays: &[elf_builder::CacheOverlayData],
    so_dir: &Path,
    pct_start: u32,
    pct_end: u32,
) -> Result<(CompiledDaemonList, Vec<SystemTargetEntry>)> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut used_sonames = BTreeSet::new();
    let mut plan: Vec<(String, PathBuf, String, std::sync::Mutex<Vec<elf_builder::CacheOverlayData>>)> =
        Vec::with_capacity(extracted_execs.len());
    for (guest_path, host_path) in extracted_execs {
        let soname = if guest_path == "/sbin/launchd" {
            used_sonames.insert(overlay_soname.to_string());
            overlay_soname.to_string()
        } else {
            make_system_soname(guest_path, &mut used_sonames)
        };
        let ovs: Vec<elf_builder::CacheOverlayData> = if guest_path == "/sbin/launchd" {
            shared_overlays.to_vec()
        } else if guest_path == "/usr/libexec/backboardd" {
            backboardd_patch_overlays.to_vec()
        } else {
            Vec::new()
        };
        plan.push((guest_path.clone(), host_path.clone(), soname, std::sync::Mutex::new(ovs)));
    }

    let total_bins = plan.len().max(1);
    let next_idx = AtomicUsize::new(0);
    let done_count = AtomicUsize::new(0);
    let worker_count = daemon_compile_worker_count(total_bins);
    let pct_span = pct_end.saturating_sub(pct_start);

    let slot_out: std::sync::Mutex<Vec<DaemonCompileSlot>> =
        std::sync::Mutex::new((0..plan.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| loop {
                if super::is_cancelled() {
                    break;
                }
                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                if idx >= plan.len() {
                    break;
                }
                let (ref guest_path, ref host_path, ref soname, ref ovs_lock) = plan[idx];
                let ovs = ovs_lock
                    .lock()
                    .map(|mut g| std::mem::take(&mut *g))
                    .unwrap_or_default();
                let item_res: Result<Option<(String, PathBuf, SystemTargetEntry)>> = (|| {
                    match macho::build_arm64e_system_target_elf_bytes(
                        host_path,
                        preload_ctx,
                        soname,
                        ovs,
                    ) {
                        Ok((elf_bytes, normalized_macho, _)) => {
                            fs::write(host_path, &normalized_macho).map_err(|e| e.to_string())?;
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let _ = fs::set_permissions(
                                    host_path,
                                    fs::Permissions::from_mode(0o755),
                                );
                            }
                            let so_path = so_dir.join(soname);
                            let elf_len = elf_bytes.len();
                            fs::write(&so_path, &elf_bytes).map_err(|e| e.to_string())?;
                            Ok(Some((
                                soname.clone(),
                                so_path,
                                SystemTargetEntry {
                                    guest_path: guest_path.clone(),
                                    soname: soname.clone(),
                                    elf_bytes: elf_len,
                                },
                            )))
                        }
                        Err(err) => {
                            if matches!(
                                guest_path.as_str(),
                                "/sbin/launchd"
                                    | "/usr/libexec/xpcproxy"
                                    | "/usr/libexec/backboardd"
                                    | "/System/Library/CoreServices/SpringBoard.app/SpringBoard"
                            ) || (framework_file(guest_path)
                                && !guest_path.contains(".appex/")
                                && !guest_path.contains("/PlugIns/")) {
                                Err(format!("critical system target {guest_path} failed: {err}"))
                            } else {
                                eprintln!("    [skip non-AOT daemon {guest_path}]: {err}");
                                Ok(None)
                            }
                        }
                    }
                })();
                let finished = done_count.fetch_add(1, Ordering::Relaxed) + 1;
                let pct = pct_start + ((finished as u32 * pct_span) / total_bins as u32);
                super::emit_progress(
                    pct.min(pct_end),
                    &format!("并行编译系统组件 ({finished}/{}): {}...", plan.len(), soname),
                );
                if let Ok(mut guard) = slot_out.lock() {
                    guard[idx] = Some(item_res);
                }
            });
        }
    });
    super::check_cancelled()?;
    let results: Vec<Result<Option<(String, PathBuf, SystemTargetEntry)>>> = slot_out
        .into_inner()
        .unwrap_or_else(|e| e.into_inner())
        .into_iter()
        .flatten()
        .collect();

    let mut so_files = Vec::new();
    let mut targets = Vec::new();
    for res in results {
        if let Some((soname, so_path, entry)) = res? {
            so_files.push((soname, so_path));
            targets.push(entry);
        }
    }
    Ok((so_files, targets))
}

/// Result of an incremental rootfs delta extraction from an IPSW.
#[derive(Clone, Debug, Default)]
pub struct IncrementalRootfsResult {
    pub files: usize,
    pub symlinks: usize,
    pub bytes: u64,
    pub manifest_entries: usize,
}

fn load_rootfs_manifest(sysroot_dir: &Path) -> Option<std::collections::HashSet<String>> {
    let path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let raw = fs::read_to_string(&path).ok()?;
    let mut set = std::collections::HashSet::with_capacity(raw.lines().count());
    for line in raw.lines() {
        let rel = line.trim();
        if !rel.is_empty() {
            set.insert(rel.to_string());
        }
    }
    if set.is_empty() {
        None
    } else {
        Some(set)
    }
}

fn save_rootfs_manifest(
    sysroot_dir: &Path,
    entries: &std::collections::HashSet<String>,
) -> Result<()> {
    use std::io::Write as _;
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let mut sorted: Vec<&str> = entries.iter().map(|s| s.as_str()).collect();
    sorted.sort_unstable();
    let mut out = std::io::BufWriter::new(
        File::create(&path).map_err(|e| format!("create rootfs manifest: {e}"))?,
    );
    for rel in sorted {
        out.write_all(rel.as_bytes())
            .and_then(|_| out.write_all(b"\n"))
            .map_err(|e| format!("write rootfs manifest: {e}"))?;
    }
    out.flush().map_err(|e| format!("flush rootfs manifest: {e}"))
}

/// Stream relative paths under `ios_root` straight into `.rootfs_manifest.tsv`
/// using O(depth) memory (no 250k-entry `HashSet<String>` in RAM).
fn save_rootfs_manifest_from_dir(sysroot_dir: &Path, ios_root: &Path) {
    use std::io::Write as _;
    if fs::create_dir_all(sysroot_dir).is_err() {
        return;
    }
    let final_path = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
    let tmp_path = sysroot_dir.join(format!("{ROOTFS_MANIFEST_FILE}.tmp"));
    let Ok(file) = File::create(&tmp_path) else {
        return;
    };
    let mut out = std::io::BufWriter::with_capacity(64 * 1024, file);
    let mut count = 0usize;
    let mut stack = vec![(ios_root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for item in rd.flatten() {
            let name = item.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let rel = if prefix.is_empty() {
                name_str.to_string()
            } else {
                format!("{prefix}/{name_str}")
            };
            let Ok(meta) = fs::symlink_metadata(item.path()) else {
                continue;
            };
            if meta.is_dir() {
                stack.push((item.path(), rel));
            } else if out
                .write_all(rel.as_bytes())
                .and_then(|_| out.write_all(b"\n"))
                .is_ok()
            {
                count += 1;
            }
        }
    }
    if count > 0 && out.flush().is_ok() {
        ipsw_fs::drop_file_page_cache(out.get_ref());
        drop(out);
        let _ = fs::rename(&tmp_path, &final_path);
    } else {
        drop(out);
        let _ = fs::remove_file(&tmp_path);
    }
}

fn is_newly_allowed_since_v3(guest_rel: &str, name: &str) -> bool {
    let trimmed = guest_rel.trim_start_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);
    if rel_matches_prefix(rel, "Library/Wallpaper")
        || rel_matches_prefix(rel, "System/Library/ExtensionKit/Extensions")
        || rel_matches_prefix(rel, "System/Library/PrivateFrameworks/PlugInKitDaemon.framework")
    {
        return true;
    }
    if ends_with_ignore_ascii_case(name, ".metallib") {
        return true;
    }
    ends_with_ignore_ascii_case(name, ".car")
        && [
            "System/Library/PrivateFrameworks/CoreMaterial.framework",
            "System/Library/PrivateFrameworks/MaterialKit.framework",
            "System/Library/PrivateFrameworks/CoverSheet.framework",
            "System/Library/PrivateFrameworks/PosterBoard.framework",
            "System/Library/PrivateFrameworks/PosterKit.framework",
            "System/Library/PrivateFrameworks/PosterBoardUI.framework",
            "System/Library/PrivateFrameworks/PosterBoardUIServices.framework",
            "System/Library/PrivateFrameworks/PosterBoardServices.framework",
            "System/Library/PrivateFrameworks/PosterFoundation.framework",
        ]
        .iter()
        .any(|p| rel_matches_prefix(rel, p))
}

/// Incrementally extract only newly added or newly unblocked RootFS/SystemOS
/// entries from an IPSW into `delta_out_dir/ios-root`, without rebuilding
/// `libhm_ioscache.so`, `cache-data.pack`, or `iossystm.hsp`.
pub fn extract_incremental_rootfs_from_ipsw(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    delta_out_dir: &Path,
    device_rootfs_version: Option<&str>,
) -> Result<IncrementalRootfsResult> {
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(delta_out_dir).map_err(|e| e.to_string())?;
    let ios_root = delta_out_dir.join("ios-root");
    let work_dir = delta_out_dir.join(".inc_rootfs_work");
    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::remove_dir_all(&ios_root);
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let existing_manifest = load_rootfs_manifest(sysroot_dir);
    let is_v3_fallback = existing_manifest.is_none()
        && matches!(
            device_rootfs_version.map(|v| v.trim()),
            Some("full-blacklist-v3" | "full-blacklist-v4" | "full-blacklist-v5")
        );
    let mut updated_manifest = existing_manifest.clone().unwrap_or_default();

    super::emit_progress(3, "正在解析 IPSW 增量更新清单...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
    let mut members: Vec<(&str, String)> = Vec::new();
    if let Some(sys_m) = summary.system_os_member.clone() {
        members.push(("SystemOS", sys_m));
    }
    if let Some(rf_m) = summary.rootfs_member.clone() {
        if !members.iter().any(|(_, m)| m == &rf_m) {
            members.push(("RootFS", rf_m));
        }
    }
    if members.is_empty() {
        return Err("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries".to_string());
    }

    let mut result = IncrementalRootfsResult::default();
    let member_count = members.len() as u32;
    for (idx, (label, member)) in members.into_iter().enumerate() {
        let base_pct = 5 + (idx as u32 * 85) / member_count;
        let dec_end_pct = base_pct + 55 / member_count;
        let ext_end_pct = base_pct + 85 / member_count;
        let leaf = Path::new(&member)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image.dmg.aea");
        let dmg_path = work_dir.join(leaf.trim_end_matches(".aea"));
        super::emit_progress(base_pct, &format!("正在解密 {label} 镜像（增量比对）..."));
        super::aea_decrypt::decrypt_aea_from_ipsw_member(
            ipsw_path,
            &member,
            &dmg_path,
            &fcs_cache,
            |w, total| {
                if let Some(scaled) = w
                    .saturating_mul(u64::from(dec_end_pct.saturating_sub(base_pct)))
                    .checked_div(total)
                {
                    let pct = base_pct + (scaled as u32).min(dec_end_pct - base_pct);
                    super::emit_progress(
                        pct,
                        &format!(
                            "解密 {label} ({:.1}/{:.1} GB)...",
                            w as f64 / 1e9,
                            total as f64 / 1e9
                        ),
                    );
                }
            },
        )?;

        let mut reader = ipsw_fs::ApfsReader::open(&dmg_path)?;
        let nvols = reader.volumes().len();
        super::emit_progress(dec_end_pct, &format!("正在扫描并增量提取 {label} 新增文件..."));
        for vol_idx in 0..nvols {
            let st = reader.extract_volume_incremental(
                vol_idx,
                &ios_root,
                should_skip_rootfs_entry,
                max_bytes_for_rootfs_entry,
                |guest_rel, name, _is_symlink| {
                    if let Some(ref existing) = existing_manifest {
                        !existing.contains(guest_rel)
                    } else if is_v3_fallback {
                        is_newly_allowed_since_v3(guest_rel, name)
                    } else {
                        true
                    }
                },
                |guest_rel| {
                    if !updated_manifest.contains(guest_rel) {
                        updated_manifest.insert(guest_rel.to_string());
                    }
                },
                |s| {
                    super::emit_progress(
                        ext_end_pct.saturating_sub(2),
                        &format!(
                            "增量提取 {label}（已提取 {} 文件 / {:.1} MB）...",
                            result.files + s.files,
                            (result.bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                        ),
                    );
                },
            )?;
            result.files += st.files;
            result.symlinks += st.symlinks;
            result.bytes += st.bytes;
        }
        drop(reader);
        let _ = fs::remove_file(&dmg_path);
    }

    pac_strip_simulator_standalone_plugins(&ios_root);
    write_rootfs_extract_stamp(&ios_root)?;
    let _ = save_rootfs_manifest(sysroot_dir, &updated_manifest);
    result.manifest_entries = updated_manifest.len();
    let _ = fs::remove_dir_all(&work_dir);
    super::emit_progress(
        100,
        &format!(
            "增量 RootFS 提取完成（{} 文件 / {} 符号链接 / {:.1} MB）",
            result.files,
            result.symlinks,
            result.bytes as f64 / (1024.0 * 1024.0)
        ),
    );
    Ok(result)
}

pub struct UnifiedEnvBuildResult {
    pub manifest: PreparedIosSystemManifest,
    pub system_apps_extracted: usize,
    /// `true` when `ios-root` was streamed directly into 128 MiB tar shards via
    /// the caller's shard callback (including the final local overlay shard).
    pub streamed_shards: bool,
    pub streamed_entries: u64,
    pub streamed_bytes: u64,
}

/// Callback invoked whenever a 128 MiB RootFS/SystemOS ustar shard is finalized
/// on disk: `(shard_idx, shard_path, shard_entries, shard_bytes)`.
pub type RootfsShardCallback<'a> = Box<dyn FnMut(usize, PathBuf, u64, u64) -> Result<()> + 'a>;

/// Decide whether a RootFS/SystemOS entry must be staged locally in `sim_work/ios-root`
/// for Pass 2/3 (launchd config, PAC stripping, daemon/app AOT compilation). All other
/// ~240k+ resource/asset/localization files stream straight into 128 MiB tar shards
/// without ever creating 250k tiny files on local flash.
fn needs_local_ios_root_stage(guest_rel: &str, name: &str) -> bool {
    let trimmed = guest_rel.trim_start_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);

    if matches!(
        rel,
        "usr/lib/dyld"
            | "usr/lib/libobjc-trampolines.dylib"
            | "System/Library/CoreServices/SystemVersion.plist"
            | "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon"
    ) {
        return true;
    }
    if rel_matches_prefix(rel, "sbin")
        || rel_matches_prefix(rel, "usr/libexec")
        || rel_matches_prefix(rel, "usr/sbin")
        || rel_matches_prefix(rel, "System/Library/xpc")
        || rel_matches_prefix(rel, "System/Library/LaunchDaemons")
        || rel_matches_prefix(rel, "System/Library/LaunchAgents")
        || rel_matches_prefix(rel, "System/Library/HIDPlugins")
    {
        return true;
    }
    if SIMULATOR_ROOT_FILES.contains(&rel) || EXTRA_BOOT_DAEMON_PATHS.contains(&rel) {
        return true;
    }
    // Keep Info.plist + extensionless Mach-O executables inside app/extension/daemon bundles
    // so Pass 3 AOT compilation discovers 100% of apps, appex, xpc, and Support daemons.
    let in_bundle_area = framework_file(rel)
        || rel_matches_prefix(rel, "Applications")
        || rel_matches_prefix(rel, "System/Applications")
        || rel_matches_prefix(rel, "System/Library/CoreServices")
        || rel_matches_prefix(rel, "System/Library/ExtensionKit/Extensions")
        || (rel_matches_prefix(rel, "System/Library")
            && (rel.contains(".bundle/") || rel.contains(".plugin/")))
        || rel.contains("/PlugIns/")
        || rel.contains("/Extensions/")
        || rel.contains("/XPCServices/")
        || rel.contains("/Support/");
    let is_dotted_apple_exec = name.starts_with("com.apple.")
        && !matches!(
            name.rsplit('.').next().map(|s| s.to_ascii_lowercase()).as_deref(),
            Some(
                "plist"
                    | "strings"
                    | "loctable"
                    | "json"
                    | "xml"
                    | "txt"
                    | "html"
                    | "js"
                    | "css"
                    | "png"
                    | "jpg"
                    | "jpeg"
                    | "gif"
                    | "svg"
                    | "pdf"
                    | "heic"
                    | "icns"
                    | "car"
                    | "nib"
                    | "wav"
                    | "caf"
                    | "mp3"
                    | "m4a"
                    | "aiff"
                    | "mov"
                    | "mp4"
                    | "ttf"
                    | "otf"
                    | "ttc"
                    | "db"
                    | "sqlite"
                    | "sql"
                    | "dat"
                    | "bin"
                    | "der"
                    | "cer"
                    | "pem"
                    | "dylib"
                    | "appex"
                    | "xpc"
                    | "bundle"
                    | "framework"
                    | "app"
                    | "lproj"
                    | "xcassets"
            )
        );
    if in_bundle_area && (name == "Info.plist" || !name.contains('.') || is_dotted_apple_exec) {
        return true;
    }
    false
}

/// Compact 128-bit path digest (`FNV-1a` + rotated second lane) used by
/// [`StreamingTarShardWriter`] to track all emitted directories and files across
/// Pass 1 (`SystemOS`), Pass 2 (`RootFS`), and Pass 3 (`pack_local_dir`) in ~4 MB RAM
/// so `tar -xmof` never encounters file-over-dir (`EISDIR`) or dir-over-file (`ENOTDIR`).
fn path_digest128(rel: &str) -> (u64, u64) {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x9e3779b97f4a7c15;
    for &b in rel.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (b as u64).wrapping_add(0x517cc1b727220a95);
        h2 = h2.rotate_left(13).wrapping_mul(0x94d049bb133111eb);
    }
    (h1, h2)
}

/// Streaming 128 MiB ustar shard writer that accepts APFS entries directly from
/// [`ipsw_fs::ApfsReader::extract_volume_streaming`], records every extracted path
/// into `.rootfs_manifest.tsv.tmp` in O(1) RAM, deduplicates cross-volume
/// file-vs-directory collisions, and hands off each completed shard immediately
/// to `on_shard` (e.g. a background `hdc` sandbox pusher).
struct StreamingTarShardWriter<'a> {
    shard_dir: PathBuf,
    max_shard_bytes: u64,
    shard_idx: usize,
    cur_path: Option<PathBuf>,
    cur_writer: Option<std::io::BufWriter<File>>,
    cur_bytes: u64,
    cur_entries: u64,
    total_entries: u64,
    total_bytes: u64,
    skipped_conflicts: u64,
    seen_dirs: std::collections::HashSet<(u64, u64)>,
    seen_files: std::collections::HashSet<(u64, u64)>,
    manifest_tmp: PathBuf,
    manifest_final: PathBuf,
    manifest_out: Option<std::io::BufWriter<File>>,
    manifest_count: u64,
    copy_buf: Vec<u8>,
    pack_writer: Option<super::rootfs_pack::RootfsPackWriter>,
    force_tar_mode: bool,
    on_shard: RootfsShardCallback<'a>,
}

/// Files that host-side ArkTS / C++ / installer inspect directly on host disk
/// (outside guest VFS). Everything else (~350k+ read-only system files) is packed
/// sequentially into single-file `rootfs.pack` with zero small-file creation!
fn needs_host_disk_file(guest_rel: &str) -> bool {
    let rel = guest_rel.trim_matches('/');
    if rel == "sbin/launchd"
        || rel == "var"
        || rel == "etc"
        || rel == "tmp"
        || rel == "System/Library/CoreServices/SystemVersion.plist"
        || rel == "System/Library/xpc/launchd.plist"
        || rel.starts_with("System/Library/Caches/harmonios/")
        || rel.starts_with("System/Library/MediaCapture/")
        || rel.starts_with("private/var/")
    {
        return true;
    }
    // Keep top-level `/Applications/*.app/Info.plist` on host disk so the installer's
    // `discover_ios_root_apps` can list system apps quickly without parsing `rootfs.pack`.
    if let Some(rest) = rel.strip_prefix("Applications/") {
        if let Some((app_dir, leaf)) = rest.split_once('/') {
            if app_dir.ends_with(".app") && leaf == "Info.plist" {
                return true;
            }
        }
    }
    false
}

impl<'a> StreamingTarShardWriter<'a> {
    fn new(
        sysroot_dir: &Path,
        shard_dir: &Path,
        max_shard_bytes: u64,
        on_shard: RootfsShardCallback<'a>,
    ) -> Result<Self> {
        Self::new_with_manifest(sysroot_dir, shard_dir, max_shard_bytes, true, on_shard)
    }

    fn new_with_manifest(
        sysroot_dir: &Path,
        shard_dir: &Path,
        max_shard_bytes: u64,
        write_manifest: bool,
        on_shard: RootfsShardCallback<'a>,
    ) -> Result<Self> {
        fs::create_dir_all(shard_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
        let manifest_final = sysroot_dir.join(ROOTFS_MANIFEST_FILE);
        let manifest_tmp = sysroot_dir.join(format!("{ROOTFS_MANIFEST_FILE}.tmp"));
        let manifest_out = if write_manifest {
            File::create(&manifest_tmp)
                .ok()
                .map(|f| std::io::BufWriter::with_capacity(64 * 1024, f))
        } else {
            None
        };
        Ok(Self {
            shard_dir: shard_dir.to_path_buf(),
            max_shard_bytes: max_shard_bytes.max(16 * 1024 * 1024),
            shard_idx: 0,
            cur_path: None,
            cur_writer: None,
            cur_bytes: 0,
            cur_entries: 0,
            total_entries: 0,
            total_bytes: 0,
            skipped_conflicts: 0,
            seen_dirs: std::collections::HashSet::with_capacity(32_768),
            seen_files: std::collections::HashSet::with_capacity(131_072),
            manifest_tmp,
            manifest_final,
            manifest_out,
            manifest_count: 0,
            copy_buf: vec![0u8; 256 * 1024],
            pack_writer: None,
            force_tar_mode: false,
            on_shard,
        })
    }

    fn enable_rootfs_pack(&mut self) -> Result<()> {
        let pack_path = self.shard_dir.join("rootfs.erofs");
        self.pack_writer = Some(super::rootfs_pack::RootfsPackWriter::create(&pack_path)?);
        Ok(())
    }

    /// Check whether writing a regular file or virtual symlink at `guest_rel` is
    /// conflict-free with all previously emitted directories and files.
    /// Returns `false` if `guest_rel` is already a directory (`EISDIR`) or has an
    /// ancestor that was already emitted as a file/virtual-symlink (`ENOTDIR`).
    fn claim_file_path(&mut self, guest_rel: &str) -> bool {
        let rel = guest_rel.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        let self_key = path_digest128(rel);
        if self.seen_dirs.contains(&self_key) {
            self.skipped_conflicts += 1;
            return false;
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                let anc_key = path_digest128(&rel[..idx]);
                if self.seen_files.contains(&anc_key) {
                    self.skipped_conflicts += 1;
                    return false;
                }
            }
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                self.seen_dirs.insert(path_digest128(&rel[..idx]));
            }
        }
        self.seen_files.insert(self_key);
        true
    }

    /// Check whether emitting an empty directory at `guest_rel` is conflict-free.
    fn claim_dir_path(&mut self, guest_rel: &str) -> bool {
        let rel = guest_rel.trim_matches('/');
        if rel.is_empty() {
            return false;
        }
        let self_key = path_digest128(rel);
        if self.seen_files.contains(&self_key) {
            self.skipped_conflicts += 1;
            return false;
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                let anc_key = path_digest128(&rel[..idx]);
                if self.seen_files.contains(&anc_key) {
                    self.skipped_conflicts += 1;
                    return false;
                }
            }
        }
        for (idx, b) in rel.bytes().enumerate() {
            if b == b'/' && idx > 0 {
                self.seen_dirs.insert(path_digest128(&rel[..idx]));
            }
        }
        self.seen_dirs.insert(self_key);
        true
    }

    fn record_manifest(&mut self, guest_rel: &str) {
        if let Some(ref mut mw) = self.manifest_out {
            if mw
                .write_all(guest_rel.as_bytes())
                .and_then(|_| mw.write_all(b"\n"))
                .is_ok()
            {
                self.manifest_count += 1;
            }
        }
    }

    fn ensure_open(&mut self) -> Result<()> {
        if self.cur_writer.is_some() {
            return Ok(());
        }
        self.shard_idx += 1;
        let path = self
            .shard_dir
            .join(format!("stream-shard-{:04}.tar", self.shard_idx));
        let f = File::create(&path)
            .map_err(|e| format!("create streaming shard {}: {e}", path.display()))?;
        self.cur_path = Some(path);
        self.cur_writer = Some(std::io::BufWriter::with_capacity(256 * 1024, f));
        self.cur_bytes = 0;
        self.cur_entries = 0;
        Ok(())
    }

    fn flush_shard(&mut self) -> Result<()> {
        let Some(mut w) = self.cur_writer.take() else {
            return Ok(());
        };
        let path = self.cur_path.take().unwrap();
        let entries = self.cur_entries;
        let bytes = self.cur_bytes;
        self.cur_entries = 0;
        self.cur_bytes = 0;
        if entries == 0 {
            drop(w);
            let _ = fs::remove_file(&path);
            return Ok(());
        }
        w.write_all(&[0u8; 1024]).map_err(|e| e.to_string())?;
        w.flush().map_err(|e| e.to_string())?;
        ipsw_fs::drop_file_page_cache(w.get_ref());
        drop(w);
        (self.on_shard)(self.shard_idx, path, entries, bytes)
    }

    fn write_tar_bytes(&mut self, guest_rel: &str, mode: u32, data: &[u8]) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_file_bytes(guest_rel, data, mode, 0)?;
                self.total_entries += 1;
                self.total_bytes += data.len() as u64;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        if !self.claim_file_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        let size = data.len() as u64;
        // Account for 512-byte ustar header (+ optional GNU LongLink) + 512-byte block
        // padding so tiny-file-dense shards (e.g. inline decmpfs + symlinks) never bloat
        // into a 400+ MB / 170k-entry head-of-line blocker for `tar -xmof`.
        let tar_bytes = size.div_ceil(512) * 512 + if guest_rel.len() > 100 { 1536 } else { 512 };
        if self.cur_entries > 0
            && (self.cur_entries >= MAX_SHARD_ENTRIES
                || self.cur_bytes.saturating_add(tar_bytes) > self.max_shard_bytes)
        {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let rel_bytes = guest_rel.as_bytes();
        if rel_bytes.len() > 100 {
            write_gnu_long_record(w, b'L', rel_bytes)?;
        }
        write_tar_header(w, rel_bytes, mode, size, b'0', b"")?;
        if !data.is_empty() {
            w.write_all(data).map_err(|e| e.to_string())?;
            let pad = (512 - ((size as usize) % 512)) % 512;
            if pad > 0 {
                w.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
            }
        }
        self.cur_entries += 1;
        self.cur_bytes += tar_bytes;
        self.total_entries += 1;
        self.total_bytes += size;
        self.record_manifest(guest_rel);
        if self.cur_bytes >= self.max_shard_bytes || self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        Ok(())
    }

    fn write_tar_spill_file(&mut self, guest_rel: &str, mode: u32, path: &Path, size: u64) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                let mut src = File::open(path).map_err(|e| format!("open spill {}: {e}", path.display()))?;
                pw.add_file_from_reader(guest_rel, &mut src, mode, 0)?;
                self.total_entries += 1;
                self.total_bytes += size;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        if !self.claim_file_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        let tar_bytes = size.div_ceil(512) * 512 + if guest_rel.len() > 100 { 1536 } else { 512 };
        if self.cur_entries > 0
            && (self.cur_entries >= MAX_SHARD_ENTRIES
                || self.cur_bytes.saturating_add(tar_bytes) > self.max_shard_bytes)
        {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let rel_bytes = guest_rel.as_bytes();
        if rel_bytes.len() > 100 {
            write_gnu_long_record(w, b'L', rel_bytes)?;
        }
        write_tar_header(w, rel_bytes, mode, size, b'0', b"")?;
        let mut src = File::open(path).map_err(|e| format!("open spill {}: {e}", path.display()))?;
        let mut remaining = size;
        while remaining > 0 {
            let chunk = (remaining as usize).min(self.copy_buf.len());
            let n = src
                .read(&mut self.copy_buf[..chunk])
                .map_err(|e| format!("read spill {}: {e}", path.display()))?;
            if n == 0 {
                return Err(format!("truncated spill file {}", path.display()));
            }
            w.write_all(&self.copy_buf[..n]).map_err(|e| e.to_string())?;
            remaining -= n as u64;
        }
        let pad = (512 - ((size as usize) % 512)) % 512;
        if pad > 0 {
            w.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
        }
        self.cur_entries += 1;
        self.cur_bytes += tar_bytes;
        self.total_entries += 1;
        self.total_bytes += size;
        self.record_manifest(guest_rel);
        if self.cur_bytes >= self.max_shard_bytes || self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        Ok(())
    }

    fn write_streamed_payload(
        &mut self,
        guest_rel: &str,
        payload: ipsw_fs::StreamedPayload<'_>,
    ) -> Result<()> {
        match payload {
            ipsw_fs::StreamedPayload::Bytes(bytes) => self.write_tar_bytes(guest_rel, 0o644, bytes),
            ipsw_fs::StreamedPayload::SpillFile(path, size) => {
                self.write_tar_spill_file(guest_rel, 0o644, path, size)
            }
            ipsw_fs::StreamedPayload::Symlink(target) => {
                self.write_virtual_symlink(guest_rel, target)
            }
            ipsw_fs::StreamedPayload::EmptyDir => self.write_tar_dir(guest_rel, 0o755),
        }
    }

    fn write_tar_dir(&mut self, guest_rel: &str, mode: u32) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_dir(guest_rel, mode, 0)?;
                self.total_entries += 1;
                return Ok(());
            }
        }
        if !self.claim_dir_path(guest_rel) {
            return Ok(());
        }
        const MAX_SHARD_ENTRIES: u64 = 10_000;
        if self.cur_entries > 0 && self.cur_entries >= MAX_SHARD_ENTRIES {
            self.flush_shard()?;
        }
        self.ensure_open()?;
        let w = self.cur_writer.as_mut().unwrap();
        let dir_rel = format!("{}/", guest_rel.trim_matches('/'));
        let rb = dir_rel.as_bytes();
        if rb.len() > 100 {
            write_gnu_long_record(w, b'L', rb)?;
        }
        write_tar_header(w, rb, mode, 0, b'5', b"")?;
        self.cur_entries += 1;
        self.total_entries += 1;
        self.cur_bytes += if rb.len() > 100 { 1536 } else { 512 };
        Ok(())
    }

    fn write_virtual_symlink(&mut self, guest_rel: &str, target: &str) -> Result<()> {
        if !self.force_tar_mode && !needs_host_disk_file(guest_rel) {
            if let Some(ref mut pw) = self.pack_writer {
                pw.add_symlink(guest_rel, target, 0)?;
                self.total_entries += 1;
                self.record_manifest(guest_rel);
                return Ok(());
            }
        }
        let mut payload =
            Vec::with_capacity(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC.len() + target.len());
        payload.extend_from_slice(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC);
        payload.extend_from_slice(target.as_bytes());
        self.write_tar_bytes(guest_rel, 0o644, &payload)
    }

    /// Pack the small locally-staged overlay directory (`ios_root`, containing normalized
    /// daemon Mach-Os, patched `launchd.plist`, IOKit registry, and `ios-system-targets.json`)
    /// into the final shard(s) so `ios-root` on device has all post-processed files.
    fn pack_local_dir(&mut self, base: &Path) -> Result<()> {
        if !base.is_dir() {
            return Ok(());
        }
        let prev_force = self.force_tar_mode;
        self.force_tar_mode = true;
        let res = self.pack_local_dir_inner(base);
        self.force_tar_mode = prev_force;
        res
    }

    fn pack_local_dir_inner(&mut self, base: &Path) -> Result<()> {
        let mut stack = vec![(base.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            super::check_cancelled()?;
            let mut entries: Vec<fs::DirEntry> = fs::read_dir(&dir)
                .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            entries.sort_by_key(|e| e.file_name());
            for ent in entries {
                let name = ent.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                let rel = if prefix.is_empty() {
                    name_str.to_string()
                } else {
                    format!("{prefix}/{name_str}")
                };
                let path = ent.path();
                let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    if let Ok(target) = fs::read_link(&path) {
                        self.write_virtual_symlink(&rel, &target.to_string_lossy())?;
                    }
                    continue;
                }
                if meta.is_dir() {
                    let is_empty = fs::read_dir(&path)
                        .map(|mut rd| rd.next().is_none())
                        .unwrap_or(false);
                    if is_empty {
                        if !self.claim_dir_path(&rel) {
                            continue;
                        }
                        self.ensure_open()?;
                        let w = self.cur_writer.as_mut().unwrap();
                        let dir_rel = format!("{rel}/");
                        let rb = dir_rel.as_bytes();
                        if rb.len() > 100 {
                            write_gnu_long_record(w, b'L', rb)?;
                        }
                        write_tar_header(w, rb, 0o755, 0, b'5', b"")?;
                        self.cur_entries += 1;
                        self.total_entries += 1;
                    } else {
                        stack.push((path, rel));
                    }
                } else if meta.is_file() {
                    #[cfg(unix)]
                    let mode = {
                        use std::os::unix::fs::PermissionsExt;
                        meta.permissions().mode() & 0o7777
                    };
                    #[cfg(not(unix))]
                    let mode = 0o755u32;
                    let size = meta.len();
                    self.write_tar_spill_file(&rel, mode, &path, size)?;
                }
            }
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(u64, u64)> {
        self.flush_shard()?;
        if let Some(pw) = self.pack_writer.take() {
            super::emit_progress(96, "正在封装标准只读 EROFS 镜像 (rootfs.erofs)...");
            let stats = pw.finish()?;
            (self.on_shard)(0, stats.path, stats.entry_count as u64, stats.total_bytes)?;
        }
        if let Some(mut mw) = self.manifest_out.take() {
            if self.manifest_count > 0 && mw.flush().is_ok() {
                ipsw_fs::drop_file_page_cache(mw.get_ref());
                drop(mw);
                let _ = fs::rename(&self.manifest_tmp, &self.manifest_final);
            } else {
                drop(mw);
                let _ = fs::remove_file(&self.manifest_tmp);
            }
        }
        Ok((self.total_entries, self.total_bytes))
    }
}

/// Single-pass IPSW builder for unified one-step environment setup:
/// mounts SystemOS + RootFS directly from `.ipsw` via on-demand random-access
/// AEA decryption (zero 6 GB DMGs written to disk), builds `libhm_ioscache.so` +
/// `libhm_iosboot.so` + `cache-data.pack`, compiles daemons, and packages
/// `iossystm-unsigned.hsp`.
pub fn build_unified_environment_from_ipsw(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
) -> Result<UnifiedEnvBuildResult> {
    build_unified_environment_from_ipsw_streaming(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        None,
    )
}

/// Streaming variant of [`build_unified_environment_from_ipsw`] that simultaneously:
/// 1. Decrypts `.dmg.aea` segments on-demand straight from `.ipsw` (no 6 GB temp DMG),
/// 2. Extracts APFS files in globally `oid`-sorted order, and
/// 3. Streams ~240k+ non-overlay files straight into 128 MiB ustar tar shards handed
///    off immediately to `shard_pipeline` (`(shard_dir, on_shard)`).
pub fn build_unified_environment_from_ipsw_streaming<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
) -> Result<UnifiedEnvBuildResult> {
    build_unified_environment_from_ipsw_streaming_impl(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        shard_pipeline,
        false,
        "iossystm",
    )
}

/// Variant of [`build_unified_environment_from_ipsw_streaming`] targeting a custom
/// 8-byte system HSP module name (e.g. `"hms_a3f2"` for an isolated secondary VM).
#[allow(clippy::too_many_arguments)]
pub fn build_unified_environment_from_ipsw_streaming_for_module<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
    systm_module_name: &str,
) -> Result<UnifiedEnvBuildResult> {
    build_unified_environment_from_ipsw_streaming_impl(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        shard_pipeline,
        false,
        systm_module_name,
    )
}

/// Normalize a list of user-selected RootFS directory prefixes (trim leading/trailing `/`,
/// drop duplicates and redundant children covered by a selected ancestor).
pub fn normalize_selected_rootfs_prefixes(raw: &[String]) -> Vec<String> {
    let mut cleaned: Vec<String> = raw
        .iter()
        .map(|s| s.trim().trim_matches('/').replace('\\', "/"))
        .filter(|s| !s.is_empty() && !s.contains(".."))
        .collect();
    cleaned.sort();
    cleaned.dedup();
    let mut minimal: Vec<String> = Vec::with_capacity(cleaned.len());
    for p in cleaned {
        if minimal.iter().any(|anc| rel_matches_prefix(&p, anc)) {
            continue;
        }
        minimal.push(p);
    }
    minimal
}

/// Filter predicate for selective RootFS extraction when `selected_prefixes` is non-empty.
/// Returns `true` if the entry should be SKIPPED (pruned).
///
/// Accounts for the two virtual mount points remapped during `extract_volume_streaming`:
/// - `System/Cryptexes/OS` -> `/` (so `System` and `System/Cryptexes` stay traversable)
/// - `private/var/staged_system_apps` / `var/staged_system_apps` -> `Applications`
///   (so `private`, `private/var`, and `var` stay traversable when any `Applications` path is selected)
pub fn should_skip_for_selected_prefixes(
    guest_rel: &str,
    name: &str,
    is_dir: bool,
    selected_prefixes: &[String],
) -> bool {
    if should_skip_rootfs_entry(guest_rel, name, is_dir) {
        return true;
    }
    if selected_prefixes.is_empty() {
        return false;
    }
    let trimmed = guest_rel.trim_matches('/');
    let rel = trimmed
        .strip_prefix("System/Cryptexes/OS/")
        .unwrap_or(trimmed);
    if rel.is_empty() {
        return false;
    }
    // Entry is inside (or equal to) a selected prefix -> keep!
    if selected_prefixes.iter().any(|sel| rel_matches_prefix(rel, sel)) {
        return false;
    }
    if !is_dir {
        return true;
    }
    // Directory is an ancestor of any selected prefix -> descend!
    if selected_prefixes.iter().any(|sel| rel_matches_prefix(sel, rel)) {
        return false;
    }
    // Keep virtual mount ancestors reachable:
    // 1. `System/Cryptexes/OS` remaps to `/`
    if rel == "System" || rel == "System/Cryptexes" || rel == "System/Cryptexes/OS" {
        return false;
    }
    // 2. `private/var/staged_system_apps` & `var/staged_system_apps` remap to `Applications`
    let wants_apps = selected_prefixes
        .iter()
        .any(|sel| rel_matches_prefix(sel, "Applications") || rel_matches_prefix("Applications", sel));
    if wants_apps && matches!(rel, "private" | "private/var" | "var") {
        return false;
    }
    true
}

/// A single directory node returned by [`RootfsBrowser::list_subdirs`].
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootfsTreeEntry {
    pub name: String,
    pub path: String,
    pub has_children: bool,
}

/// On-demand APFS RootFS directory tree browser backed by zero-copy AEA access inside an `.ipsw`.
pub struct RootfsBrowser {
    readers: Vec<ipsw_fs::ApfsReader>,
    tmp_dmgs: Vec<PathBuf>,
}

impl Drop for RootfsBrowser {
    fn drop(&mut self) {
        self.readers.clear();
        for p in &self.tmp_dmgs {
            let _ = fs::remove_file(p);
        }
    }
}

impl RootfsBrowser {
    /// Mount RootFS (and SystemOS if present) from `ipsw_path` for fast lazy directory browsing.
    pub fn open(ipsw_path: &Path, fcs_cache: &Path, work_dir: &Path) -> Result<Self> {
        fs::create_dir_all(fcs_cache).map_err(|e| e.to_string())?;
        fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
        let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
        let mut readers = Vec::new();
        let mut tmp_dmgs = Vec::new();
        let mut members: Vec<String> = Vec::new();
        if let Some(rf) = summary.rootfs_member {
            members.push(rf);
        }
        if let Some(sys) = summary.system_os_member {
            if !members.contains(&sys) {
                members.push(sys);
            }
        }
        if members.is_empty() {
            return Err("IPSW 中未找到 RootFS 或 SystemOS 镜像".into());
        }
        for m in members {
            let (reader, tmp_dmg) =
                ipsw_fs::ApfsReader::open_ipsw_member(ipsw_path, &m, fcs_cache, work_dir, |_, _| {
                })?;
            readers.push(reader);
            if let Some(p) = tmp_dmg {
                tmp_dmgs.push(p);
            }
        }
        Ok(Self { readers, tmp_dmgs })
    }

    fn candidate_apfs_paths(rel_path: &str) -> Vec<String> {
        let norm = rel_path.trim().trim_matches('/');
        let mut out = Vec::new();
        out.push(norm.to_string());
        if norm.is_empty() {
            out.push("System/Cryptexes/OS".to_string());
        } else {
            out.push(format!("System/Cryptexes/OS/{norm}"));
            if norm == "Applications" {
                out.push("private/var/staged_system_apps".to_string());
                out.push("var/staged_system_apps".to_string());
            } else if let Some(rest) = norm.strip_prefix("Applications/") {
                out.push(format!("private/var/staged_system_apps/{rest}"));
                out.push(format!("var/staged_system_apps/{rest}"));
            }
        }
        out
    }

    fn dir_has_any_subdir(&mut self, guest_rel: &str) -> bool {
        let cands = Self::candidate_apfs_paths(guest_rel);
        for reader in &mut self.readers {
            let nvols = reader.volumes().len();
            for vol_idx in 0..nvols {
                for apfs_path in &cands {
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, apfs_path) {
                        for e in entries {
                            if !e.is_dir
                                || e.name == "."
                                || e.name == ".."
                                || e.name.is_empty()
                                || e.name.contains('/')
                            {
                                continue;
                            }
                            let child_rel = if guest_rel.is_empty() {
                                e.name.clone()
                            } else {
                                format!("{guest_rel}/{}", e.name)
                            };
                            if child_rel == "System/Cryptexes/OS"
                                || child_rel == "private/var/staged_system_apps"
                                || child_rel == "var/staged_system_apps"
                                || should_skip_rootfs_entry(&child_rel, &e.name, true)
                            {
                                continue;
                            }
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    /// List immediate subdirectories under virtual iOS RootFS path `rel_path` (`""` for `/`).
    pub fn list_subdirs(&mut self, rel_path: &str) -> Result<Vec<RootfsTreeEntry>> {
        let norm = rel_path.trim().trim_matches('/');
        let cands = Self::candidate_apfs_paths(norm);
        let mut names: BTreeSet<String> = BTreeSet::new();

        for reader in &mut self.readers {
            let nvols = reader.volumes().len();
            for vol_idx in 0..nvols {
                for apfs_path in &cands {
                    if let Ok(Some(entries)) = reader.list_dir(vol_idx, apfs_path) {
                        for e in entries {
                            if !e.is_dir
                                || e.name == "."
                                || e.name == ".."
                                || e.name.is_empty()
                                || e.name.contains('/')
                            {
                                continue;
                            }
                            let child_rel = if norm.is_empty() {
                                e.name.clone()
                            } else {
                                format!("{norm}/{}", e.name)
                            };
                            // Hide raw remapped mount points (they are merged into `/` & `Applications`)
                            if child_rel == "System/Cryptexes/OS"
                                || child_rel == "private/var/staged_system_apps"
                                || child_rel == "var/staged_system_apps"
                            {
                                continue;
                            }
                            if should_skip_rootfs_entry(&child_rel, &e.name, true) {
                                continue;
                            }
                            names.insert(e.name);
                        }
                    }
                }
            }
        }

        // If root `/` is requested and `private/var/staged_system_apps` exists, ensure `Applications` is listed.
        if norm.is_empty() && !names.contains("Applications") {
            let has_staged = self.dir_has_any_subdir("Applications");
            if has_staged {
                names.insert("Applications".to_string());
            }
        }

        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let path = if norm.is_empty() {
                name.clone()
            } else {
                format!("{norm}/{name}")
            };
            let has_children = self.dir_has_any_subdir(&path);
            out.push(RootfsTreeEntry {
                name,
                path,
                has_children,
            });
        }
        Ok(out)
    }
}

/// Summary of a selective RootFS / SystemApps / Fonts streaming extraction.
#[derive(Clone, Debug)]
pub struct SelectedRootfsBuildResult {
    pub files: usize,
    pub symlinks: usize,
    pub bytes: u64,
    pub streamed_entries: u64,
    pub streamed_bytes: u64,
    pub system_apps_extracted: usize,
}

/// Stream only the selected RootFS directory prefixes (or full RootFS when `selected_prefixes`
/// is empty) directly from `ipsw_path` into 128 MiB tar shards without rebuilding `ioscache`
/// or `iossystm.hsp`.
///
/// Unselected subtrees are pruned before any APFS extent read / AEA block decryption,
/// making single-directory updates (e.g. `System/Library/Fonts` or `Applications`) 10x–50x faster.
#[allow(clippy::too_many_arguments)]
pub fn extract_selected_rootfs_from_ipsw_streaming<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    work_dir: &Path,
    selected_prefixes: &[String],
    extract_sysroot_fonts: bool,
    extract_system_apps_cache: bool,
    shard_dir: &Path,
    on_shard: RootfsShardCallback<'a>,
) -> Result<SelectedRootfsBuildResult> {
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(work_dir);
    fs::create_dir_all(work_dir).map_err(|e| e.to_string())?;
    let ios_root = work_dir.join("ios-root");
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    let spill_path = work_dir.join(".stream_entry.tmp");
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let prefixes = normalize_selected_rootfs_prefixes(selected_prefixes);
    let is_full = prefixes.is_empty();
    let mut sw = StreamingTarShardWriter::new_with_manifest(
        sysroot_dir,
        shard_dir,
        128 * 1024 * 1024,
        is_full,
        on_shard,
    )?;
    if is_full {
        sw.enable_rootfs_pack()?;
    }

    super::emit_progress(3, "正在读取 IPSW 清单...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;

    let mut total_files = 0usize;
    let mut total_symlinks = 0usize;
    let mut total_bytes = 0u64;
    let mut system_apps_extracted = 0usize;

    // Only mount SystemOS if full RootFS is requested or a selected prefix could exist under
    // SystemOS (`System/...` or `usr/...`).
    let need_system_os = is_full
        || prefixes.iter().any(|p| {
            rel_matches_prefix(p, "System")
                || rel_matches_prefix("System", p)
                || rel_matches_prefix(p, "usr")
                || rel_matches_prefix("usr", p)
        });

    if need_system_os {
        if let Some(sys_member) = summary.system_os_member.as_deref() {
            super::check_cancelled()?;
            super::emit_progress(8, "正在挂载 SystemOS 镜像...");
            let (mut sys_reader, sys_tmp) = ipsw_fs::ApfsReader::open_ipsw_member(
                ipsw_path,
                sys_member,
                &fcs_cache,
                work_dir,
                |_, _| {},
            )?;
            let prefixes_ref = &prefixes;
            for vol_idx in 0..sys_reader.volumes().len() {
                let st = sys_reader.extract_volume_streaming(
                    vol_idx,
                    &ios_root,
                    &spill_path,
                    true,
                    |rel, name, is_dir| {
                        should_skip_for_selected_prefixes(rel, name, is_dir, prefixes_ref)
                    },
                    max_bytes_for_rootfs_entry,
                    |_rel, _name| false,
                    |rel, payload| sw.write_streamed_payload(rel, payload),
                    |s| {
                        let pct = (10 + (((s.files + s.symlinks) as u32) / 512).min(18)).min(28);
                        super::emit_progress(
                            pct,
                            &format!(
                                "提取 SystemOS ({} 文件 / {:.1} MB)...",
                                total_files + s.files,
                                (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                            ),
                        );
                    },
                )?;
                total_files += st.files;
                total_symlinks += st.symlinks;
                total_bytes += st.bytes;
            }
            drop(sys_reader);
            if let Some(tmp) = sys_tmp {
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
        super::check_cancelled()?;
        super::emit_progress(32, "正在挂载 RootFS 镜像（仅解密已选目录）...");
        let (mut rf_reader, rf_tmp) = ipsw_fs::ApfsReader::open_ipsw_member(
            ipsw_path,
            rootfs_member,
            &fcs_cache,
            work_dir,
            |_, _| {},
        )?;

        if extract_sysroot_fonts {
            super::emit_progress(38, "正在提取字体与系统着色器至 sysroot...");
            let _ = ipsw_fs::extract_sysroot_resources_with_reader(
                &summary.build_version,
                Some(&mut rf_reader),
                None,
                None,
                true,
                sysroot_dir,
            );
        }
        if extract_system_apps_cache {
            super::emit_progress(42, "正在刷新系统应用缓存 (system_apps)...");
            system_apps_extracted = ipsw_fs::extract_system_apps_from_reader(
                &mut rf_reader,
                &sysroot_dir.join("system_apps"),
            )?;
        }

        let prefixes_ref = &prefixes;
        for vol_idx in 0..rf_reader.volumes().len() {
            let st = rf_reader.extract_volume_streaming(
                vol_idx,
                &ios_root,
                &spill_path,
                true,
                |rel, name, is_dir| {
                    should_skip_for_selected_prefixes(rel, name, is_dir, prefixes_ref)
                },
                max_bytes_for_rootfs_entry,
                |rel, _name| {
                    // Only locally stage standalone plugins that need PAC-stripping if they match
                    rel == "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon"
                        || rel_matches_prefix(rel, "System/Library/HIDPlugins")
                },
                |rel, payload| {
                    if (extract_sysroot_fonts || is_full) && ipsw_fs::should_mirror_to_sysroot(rel) {
                        let dst = sysroot_dir.join(rel);
                        if !dst.is_file() {
                            if let Some(parent) = dst.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            match payload {
                                ipsw_fs::StreamedPayload::Bytes(b) => {
                                    let _ = fs::write(&dst, b);
                                }
                                ipsw_fs::StreamedPayload::SpillFile(p, _) => {
                                    let _ = fs::copy(p, &dst);
                                }
                                ipsw_fs::StreamedPayload::Symlink(_)
                                | ipsw_fs::StreamedPayload::EmptyDir => {}
                            }
                        }
                    }
                    sw.write_streamed_payload(rel, payload)
                },
                |s| {
                    let pct = (45 + (((s.files + s.symlinks) as u32) / 3000).min(48)).min(93);
                    super::emit_progress(
                        pct,
                        &format!(
                            "提取已选目录 ({} 文件 / {:.1} MB)...",
                            total_files + s.files,
                            (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                        ),
                    );
                },
            )?;
            total_files += st.files;
            total_symlinks += st.symlinks;
            total_bytes += st.bytes;
        }
        drop(rf_reader);
        if let Some(tmp) = rf_tmp {
            let _ = fs::remove_file(&tmp);
        }
    }

    pac_strip_simulator_standalone_plugins(&ios_root);
    if is_full {
        write_rootfs_extract_stamp(&ios_root)?;
    }
    sw.pack_local_dir(&ios_root)?;
    let (streamed_entries, streamed_bytes) = sw.finish()?;
    let _ = fs::remove_dir_all(work_dir);

    super::emit_progress(100, "目录提取完成");
    Ok(SelectedRootfsBuildResult {
        files: total_files,
        symlinks: total_symlinks,
        bytes: total_bytes,
        streamed_entries,
        streamed_bytes,
        system_apps_extracted,
    })
}

/// System-only (`iossystm.hsp`) streaming builder:
/// rebuilds `iossystm-unsigned.hsp`, `ios-system-targets.json`, `launchd.plist`, and DeviceTree
/// registry WITHOUT extracting or streaming the 150k+ RootFS resource files.
/// Only the minimal Mach-O executables and plists required by `needs_local_ios_root_stage` are
/// read on-demand from IPSW, cutting rebuild time dramatically.
pub fn build_iossystm_only_from_ipsw_streaming<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
) -> Result<UnifiedEnvBuildResult> {
    build_iossystm_only_from_ipsw_streaming_for_module(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        shard_pipeline,
        "iossystm",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_iossystm_only_from_ipsw_streaming_for_module<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
    systm_module_name: &str,
) -> Result<UnifiedEnvBuildResult> {
    if !sysroot_dir.join("libhm_ioscache.so").is_file() {
        return Err("本地缺少 libhm_ioscache.so，请先单独更新「共享缓存 (ioscache)」或执行完整安装".into());
    }
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(sim_out_dir).map_err(|e| e.to_string())?;
    let ios_root = sim_out_dir.join("ios-root");
    let work_dir = sim_out_dir.join(".iossystm_work");
    let _ = fs::remove_dir_all(&work_dir);
    let _ = fs::remove_dir_all(&ios_root);
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");
    let spill_path = work_dir.join(".stream_entry.tmp");

    super::emit_progress(2, "正在读取 IPSW 与设备树...");
    let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
    let (_dt_member, dt_im4p_bytes) = find_device_tree_member_in_ipsw(ipsw_path)?;
    let sys_member = summary
        .system_os_member
        .clone()
        .or_else(|| summary.rootfs_member.clone())
        .ok_or("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries")?;
    let rootfs_same_as_sys = summary.rootfs_member.as_deref() == Some(sys_member.as_str());

    // Pass 1: Mount SystemOS on-demand, extract dyld_shared_cache + minimal staged binaries only.
    super::emit_progress(6, "正在挂载 SystemOS 提取共享缓存与符号...");
    let (mut sys_reader, sys_tmp_dmg) = ipsw_fs::ApfsReader::open_ipsw_member(
        ipsw_path,
        &sys_member,
        &fcs_cache,
        &work_dir,
        |_, _| {},
    )?;
    let cache_dir = work_dir.join("extracted_cache");
    super::emit_progress(12, "正在提取 dyld 共享缓存...");
    let extracted_cache = ipsw_fs::extract_cache_from_apfs_reader(&mut sys_reader, &cache_dir)?;
    let primary_cache = extracted_cache
        .get("dyld_shared_cache_arm64e")
        .cloned()
        .or_else(|| extracted_cache.values().next().cloned())
        .ok_or("dyld_shared_cache_arm64e not found in SystemOS DMG")?;

    let mut sys_readers = [sys_reader];
    let mut unresolved_root_files: Vec<&str> = Vec::new();
    for &rel in SIMULATOR_ROOT_FILES {
        if try_extract_from_readers(&ios_root, &mut sys_readers, rel)?.is_none() {
            unresolved_root_files.push(rel);
        }
    }
    super::emit_progress(24, "正在解析 WindowServer 符号补丁...");
    let qc_patch = resolve_quartzcore_windowserver_patches_with_reader(
        &primary_cache,
        Some(&mut sys_readers[0]),
    )?;
    let mut rf_readers: Vec<ipsw_fs::ApfsReader> = Vec::new();
    let mut rf_dmg_opt: Option<PathBuf> = None;
    if rootfs_same_as_sys {
        rf_readers.extend(sys_readers);
        rf_dmg_opt = sys_tmp_dmg;
    } else {
        // Split firmware may put framework binaries on either APFS image.
        for vol in 0..sys_readers[0].volumes().len() {
            sys_readers[0].extract_volume_streaming(
                vol, &ios_root, &spill_path, true,
                |rel, name, dir| should_skip_rootfs_entry(rel, name, dir)
                    || (!dir && !framework_file(rel)),
                max_bytes_for_rootfs_entry,
                needs_local_ios_root_stage,
                |rel, payload| stage_framework_binary(&ios_root, rel, &payload).map(|_| ()),
                |_| {},
            )?;
        }
        drop(sys_readers);
        if let Some(tmp_dmg) = sys_tmp_dmg {
            let _ = fs::remove_file(&tmp_dmg);
        }
    }

    super::check_cancelled()?;
    let ioscache_so = sysroot_dir.join("libhm_ioscache.so");

    // Pass 2: Mount RootFS and ONLY extract Mach-O executables + plists needed for AOT compilation.
    let mut extracted_execs: Vec<(String, PathBuf)> = Vec::new();
    let mut system_apps_extracted = 0usize;

    if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
        super::emit_progress(30, "正在提取系统守护进程与扩展可执行文件...");
        if !rootfs_same_as_sys {
            let (rf_reader, tmp_rf) = ipsw_fs::ApfsReader::open_ipsw_member(
                ipsw_path,
                rootfs_member,
                &fcs_cache,
                &work_dir,
                |_, _| {},
            )?;
            rf_readers.push(rf_reader);
            rf_dmg_opt = tmp_rf;
        }
        if let Some(rf_reader) = rf_readers.first_mut() {
            let sys_apps_dir = sysroot_dir.join("system_apps");
            let has_cached_sys_apps = sys_apps_dir.is_dir()
                && fs::read_dir(&sys_apps_dir)
                    .map(|mut rd| rd.next().is_some())
                    .unwrap_or(false);
            if !has_cached_sys_apps {
                super::emit_progress(34, "正在提取系统应用可执行文件...");
                system_apps_extracted =
                    ipsw_fs::extract_system_apps_from_reader(rf_reader, &sys_apps_dir)?;
            }
            // Extract ONLY files matching `needs_local_ios_root_stage` (skips ~99.5% of RootFS!).
            for vol_idx in 0..rf_reader.volumes().len() {
                let _ = rf_reader.extract_volume_streaming(
                vol_idx,
                &ios_root,
                &spill_path,
                true,
                |rel, name, is_dir| {
                    if should_skip_rootfs_entry(rel, name, is_dir) {
                        return true;
                    }
                    if is_dir {
                        return false;
                    }
                    !framework_file(rel) && !needs_local_ios_root_stage(rel, name)
                },
                max_bytes_for_rootfs_entry,
                needs_local_ios_root_stage,
                |rel, payload| stage_framework_binary(&ios_root, rel, &payload).map(|_| ()),
                |s| {
                    let pct = (38 + ((s.files as u32) / 40).min(14)).min(52);
                    super::emit_progress(
                        pct,
                        &format!("正在提取系统二进制 ({} 个)...", s.files),
                    );
                },
                )?;
            }
        }
    }

    for &rel in &unresolved_root_files {
        if try_extract_from_readers(&ios_root, &mut rf_readers, rel)?.is_none() {
            return Err(format!("required boot file '{rel}' not found in firmware APFS"));
        }
    }

    super::check_cancelled()?;
    super::emit_progress(54, "正在构建设备树注册表与 launchd 配置...");
    install_iokit_registry_to_root(&dt_im4p_bytes, &ios_root)?;
    // This overlay is unpacked over a live data volume. Never reseed persona,
    // user preferences or the timezone during a system-only repair.
    stage_system_apps(&ios_root)?;
    let core_programs = prune_launchd_cache_and_collect_programs(&ios_root)?;

    let mut seen_guest_paths = BTreeSet::new();
    for guest_path in core_programs {
        let rel = guest_path.trim_start_matches('/');
        if rel.is_empty() || !seen_guest_paths.insert(guest_path.clone()) {
            continue;
        }
        if let Some(host_bin) = try_extract_from_readers(&ios_root, &mut rf_readers, rel)? {
            extracted_execs.push((guest_path, host_bin));
        }
    }
    drop(rf_readers);
    if let Some(rf_dmg) = rf_dmg_opt {
        let _ = fs::remove_file(&rf_dmg);
    }

    stage_and_collect_system_app_execs(
        &ios_root,
        &sysroot_dir.join("system_apps"),
        &mut seen_guest_paths,
        &mut extracted_execs,
    )?;
    pac_strip_simulator_standalone_plugins(&ios_root);

    // Pass 3: Parallel AOT compilation -> iossystm-unsigned.hsp
    super::check_cancelled()?;
    super::emit_progress(58, "正在计算共享缓存代码覆盖区...");
    let exec_host_paths: Vec<PathBuf> = extracted_execs.iter().map(|(_, p)| p.clone()).collect();
    let shared_overlays = cache_pack::compute_merged_missing_cache_overlays(
        &exec_host_paths,
        &primary_cache,
        &ioscache_so,
    )?;
    let overlay_blocks = shared_overlays.len();
    let overlay_bytes: usize = shared_overlays.iter().map(|o| o.bytes.len()).sum();

    let backboardd_patch_overlays = cache_pack::extract_patched_cache_overlay_pages(
        &primary_cache,
        &[
            (qc_patch.accel_renderer_addr, vec![qc_patch.branch_word]),
            (
                qc_patch.metal_context_create_addr,
                vec![0xD280_0000, 0xD65F_03C0],
            ),
        ],
    )?;

    super::emit_progress(63, "正在加载共享缓存 AOT 上下文...");
    let preload_ctx = macho::PreloadedArm64eCacheContext::load(&primary_cache)?;
    let so_dir = work_dir.join("so");
    fs::create_dir_all(&so_dir).map_err(|e| e.to_string())?;

    let overlay_soname = "libhm_sys_launchd.so".to_string();
    let (so_files, targets) = compile_daemons_parallel(
        &extracted_execs,
        &preload_ctx,
        &overlay_soname,
        &shared_overlays,
        &backboardd_patch_overlays,
        &so_dir,
        65,
        92,
    )?;
    let cache_uuid_hex = preload_ctx.cache_uuid_hex.clone();
    drop(shared_overlays);
    drop(backboardd_patch_overlays);
    drop(preload_ctx);
    super::cache::clear_memo();
    let _ = fs::remove_dir_all(&cache_dir);

    let manifest = PreparedIosSystemManifest {
        build_version: summary.build_version,
        product_version: summary.product_version,
        cache_uuid: cache_uuid_hex,
        overlay_soname,
        overlay_blocks,
        overlay_bytes,
        quartzcore_patch: qc_patch,
        hid_bundle_embedded: true,
        targets,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let manifest_dest = ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json");
    if let Some(parent) = manifest_dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&manifest_dest, &manifest_bytes).map_err(|e| e.to_string())?;
    fs::write(sim_out_dir.join("ios-system-targets.json"), &manifest_bytes)
        .map_err(|e| e.to_string())?;

    let (streamed_shards, streamed_entries, streamed_bytes) =
        if let Some((sdir, cb)) = shard_pipeline {
            super::emit_progress(94, "正在封装系统核心配置覆盖分片...");
            let mut sw = StreamingTarShardWriter::new_with_manifest(
                sysroot_dir,
                sdir,
                128 * 1024 * 1024,
                false,
                cb,
            )?;
            sw.pack_local_dir(&ios_root)?;
            let (ent, bytes) = sw.finish()?;
            let _ = fs::remove_dir_all(&ios_root);
            (true, ent, bytes)
        } else {
            (false, 0, 0)
        };

    super::check_cancelled()?;
    super::emit_progress(97, &format!("正在打包系统守护进程包 {systm_module_name}.hsp..."));
    let unsigned_hsp = sim_out_dir.join("iossystm-unsigned.hsp");
    hap_repack::repack_iossystem_hsp_for_module(
        template_ioscache_hsp,
        &so_files,
        Some(&manifest_bytes),
        host_bundle_name,
        version_code,
        systm_module_name,
        &unsigned_hsp,
    )?;
    let _ = fs::remove_dir_all(&work_dir);
    super::emit_progress(100, "系统守护进程包构建完成");
    Ok(UnifiedEnvBuildResult {
        manifest,
        system_apps_extracted,
        streamed_shards,
        streamed_entries,
        streamed_bytes,
    })
}

/// RootFS-only streaming variant: reuses the existing local `sysroot/libhm_ioscache.so`
/// (skipping `libhm_ioscache.so` + `cache-data.pack` rebuild), streams SystemOS + RootFS
/// directly into `shard_pipeline`, and builds `iossystm-unsigned.hsp`.
pub fn build_rootfs_only_from_ipsw_streaming<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
) -> Result<UnifiedEnvBuildResult> {
    build_rootfs_only_from_ipsw_streaming_for_module(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        shard_pipeline,
        "iossystm",
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_rootfs_only_from_ipsw_streaming_for_module<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
    systm_module_name: &str,
) -> Result<UnifiedEnvBuildResult> {
    if !sysroot_dir.join("libhm_ioscache.so").is_file() {
        return Err("本地缺少 libhm_ioscache.so，请先单独更新「iOS 共享缓存」或执行完整安装".into());
    }
    build_unified_environment_from_ipsw_streaming_impl(
        ipsw_path,
        sysroot_dir,
        sim_out_dir,
        template_ioscache_hsp,
        host_bundle_name,
        version_code,
        shard_pipeline,
        true,
        systm_module_name,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_unified_environment_from_ipsw_streaming_impl<'a>(
    ipsw_path: &Path,
    sysroot_dir: &Path,
    sim_out_dir: &Path,
    template_ioscache_hsp: &Path,
    host_bundle_name: &str,
    version_code: u32,
    shard_pipeline: Option<(&Path, RootfsShardCallback<'a>)>,
    skip_ioscache_build: bool,
    systm_module_name: &str,
) -> Result<UnifiedEnvBuildResult> {
    fs::create_dir_all(sysroot_dir).map_err(|e| e.to_string())?;
    fs::create_dir_all(sim_out_dir).map_err(|e| e.to_string())?;
    let ios_root = sim_out_dir.join("ios-root");
    let work_dir = sim_out_dir.join(".unified_work");
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&ios_root).map_err(|e| e.to_string())?;
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let fcs_cache = sysroot_dir.join(".fcs_keys");

    let mut shard_writer = match shard_pipeline {
        Some((sdir, cb)) => {
            let mut sw = StreamingTarShardWriter::new(
                sysroot_dir,
                sdir,
                128 * 1024 * 1024,
                cb,
            )?;
            sw.enable_rootfs_pack()?;
            Some(sw)
        }
        None => None,
    };
    let spill_path = work_dir.join(".stream_entry.tmp");

    let cache_dir = work_dir.join("extracted_cache");
    let (
        summary,
        dt_im4p_bytes,
        rootfs_same_as_sys,
        primary_cache,
        refreshed_boot_inputs,
        mut system_apps_extracted,
        unresolved_root_files,
        qc_patch,
        mut rf_readers,
        mut rf_dmg_opt,
    ) = if super::ota_aea::is_aea_file(ipsw_path) {
        // --------------------------------------------------------------------
        // Native Apple TV 4K full OTA `.aea` single-pass streaming pipeline
        // --------------------------------------------------------------------
        super::emit_progress(4, "正在解密并流式解压完整 OTA 镜像 (.aea)...");
        fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;
        let mut extracted_cache: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut total_files = 0usize;
        let mut total_bytes = 0u64;
        let mut refreshed_boot = false;
        let ota_summary = super::ota_aea::stream_ota_aea(ipsw_path, &fcs_cache, |rel, _mode, data| {
            let name = Path::new(rel)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            let is_dir = matches!(data, super::ota_aea::OtaEntryData::Dir);

            // Always capture dyld_shared_cache_* into cache_dir
            if rel.starts_with("System/Library/Caches/com.apple.dyld/dyld_shared_cache_") {
                if let super::ota_aea::OtaEntryData::File(reader, _) = data {
                    let dst = cache_dir.join(name);
                    let mut out = fs::File::create(&dst).map_err(|e| e.to_string())?;
                    std::io::copy(reader, &mut out).map_err(|e| e.to_string())?;
                    extracted_cache.insert(name.to_string(), dst);
                }
                return Ok(());
            }

            if should_skip_rootfs_entry(rel, name, is_dir) {
                return Ok(());
            }

            let stage_local = shard_writer.is_none() || needs_local_ios_root_stage(rel, name);
            let mirror_sysroot = ipsw_fs::should_mirror_to_sysroot(rel)
                || rel == "usr/lib/dyld"
                || rel == "usr/lib/libobjc-trampolines.dylib";

            match data {
                super::ota_aea::OtaEntryData::Dir => {
                    if stage_local {
                        if let Some(dest) = ipsw_fs::resolve_virtual_dest(&ios_root, rel) {
                            let _ = fs::create_dir_all(&dest);
                        }
                    } else if let Some(ref mut sw) = shard_writer {
                        sw.write_streamed_payload(rel, ipsw_fs::StreamedPayload::EmptyDir)?;
                    }
                }
                super::ota_aea::OtaEntryData::Symlink(target) => {
                    if stage_local {
                        if let Some(dest) = ipsw_fs::resolve_virtual_dest(&ios_root, rel) {
                            if let Some(parent) = dest.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            let mut sym_bytes = Vec::with_capacity(
                                ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC.len() + target.len(),
                            );
                            sym_bytes.extend_from_slice(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC);
                            sym_bytes.extend_from_slice(target.as_bytes());
                            let _ = fs::write(&dest, sym_bytes);
                        }
                    } else if let Some(ref mut sw) = shard_writer {
                        sw.write_streamed_payload(rel, ipsw_fs::StreamedPayload::Symlink(target))?;
                    }
                }
                super::ota_aea::OtaEntryData::File(reader, sz) => {
                    if let Some(max_b) = max_bytes_for_rootfs_entry(rel, name) {
                        if sz > max_b {
                            return Ok(());
                        }
                    }
                    total_files += 1;
                    total_bytes += sz;
                    if total_files % 2000 == 0 {
                        let pct = (6 + ((total_files as u32) / 4000).min(24)).min(30);
                        super::emit_progress(
                            pct,
                            &format!(
                                "解压 OTA RootFS ({total_files} 文件 / {:.1} MB)...",
                                total_bytes as f64 / (1024.0 * 1024.0)
                            ),
                        );
                    }
                    if stage_local {
                        if let Some(dest) = ipsw_fs::resolve_virtual_dest(&ios_root, rel) {
                            if let Some(parent) = dest.parent() {
                                let _ = fs::create_dir_all(parent);
                            }
                            let mut out = fs::File::create(&dest).map_err(|e| e.to_string())?;
                            std::io::copy(reader, &mut out).map_err(|e| e.to_string())?;
                            if mirror_sysroot {
                                let sdst = sysroot_dir.join(rel);
                                if !sdst.is_file() || rel == "usr/lib/dyld" || rel == "usr/lib/libobjc-trampolines.dylib" {
                                    if let Some(parent) = sdst.parent() {
                                        let _ = fs::create_dir_all(parent);
                                    }
                                    if fs::copy(&dest, &sdst).is_ok()
                                        && (rel == "usr/lib/dyld" || rel == "usr/lib/libobjc-trampolines.dylib")
                                    {
                                        refreshed_boot = true;
                                    }
                                }
                            }
                        }
                    } else if sz <= 4 * 1024 * 1024 {
                        let mut buf = Vec::with_capacity(sz as usize);
                        std::io::Read::read_to_end(reader, &mut buf).map_err(|e| e.to_string())?;
                        if mirror_sysroot {
                            let sdst = sysroot_dir.join(rel);
                            if !sdst.is_file() {
                                if let Some(parent) = sdst.parent() {
                                    let _ = fs::create_dir_all(parent);
                                }
                                let _ = fs::write(&sdst, &buf);
                            }
                        }
                        let payload = ipsw_fs::StreamedPayload::Bytes(&buf);
                        if !stage_framework_binary(&ios_root, rel, &payload)? {
                            if let Some(ref mut sw) = shard_writer {
                                sw.write_streamed_payload(rel, payload)?;
                            }
                        }
                    } else {
                        let mut out = fs::File::create(&spill_path).map_err(|e| e.to_string())?;
                        let written = std::io::copy(reader, &mut out).map_err(|e| e.to_string())?;
                        drop(out);
                        if mirror_sysroot {
                            let sdst = sysroot_dir.join(rel);
                            if !sdst.is_file() {
                                if let Some(parent) = sdst.parent() {
                                    let _ = fs::create_dir_all(parent);
                                }
                                let _ = fs::copy(&spill_path, &sdst);
                            }
                        }
                        let payload = ipsw_fs::StreamedPayload::SpillFile(&spill_path, written);
                        if !stage_framework_binary(&ios_root, rel, &payload)? {
                            if let Some(ref mut sw) = shard_writer {
                                sw.write_streamed_payload(rel, payload)?;
                            }
                        }
                    }
                }
            }
            Ok(())
        })?;

        // Materialize hardlinks from AssetData/payloadv2/links.txt for staged files
        for (src_rel, dst_rel) in super::ota_aea::parse_ota_links(&ota_summary.links_txt) {
            if let (Some(src_path), Some(dst_path)) = (
                ipsw_fs::resolve_virtual_dest(&ios_root, &src_rel),
                ipsw_fs::resolve_virtual_dest(&ios_root, &dst_rel),
            ) {
                if src_path.is_file() && !dst_path.exists() {
                    if let Some(parent) = dst_path.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if fs::hard_link(&src_path, &dst_path).is_err() {
                        let _ = fs::copy(&src_path, &dst_path);
                    }
                }
            }
        }

        let primary_cache = extracted_cache
            .get("dyld_shared_cache_arm64e")
            .cloned()
            .or_else(|| extracted_cache.values().next().cloned())
            .ok_or("dyld_shared_cache_arm64e not found in OTA AEA")?;

        let (product_version, build_version) = fs::read(
            ios_root.join("System/Library/CoreServices/SystemVersion.plist"),
        )
        .ok()
        .and_then(|raw| plist::Value::from_reader(std::io::Cursor::new(raw.as_slice())).ok())
        .and_then(|v| v.into_dictionary())
        .map(|d| {
            let pv = d
                .get("ProductVersion")
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            let bv = d
                .get("ProductBuildVersion")
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            (pv, bv)
        })
        .unwrap_or_default();

        let summary = ipsw_fs::IpswSummary {
            path: ipsw_path.to_string_lossy().to_string(),
            product_version,
            build_version,
            system_os_member: None,
            rootfs_member: None,
            ramdisk_member: None,
            file_size: fs::metadata(ipsw_path).map(|m| m.len()).unwrap_or(0),
        };
        let mut unresolved: Vec<&str> = Vec::new();
        for &rel in SIMULATOR_ROOT_FILES {
            if ipsw_fs::resolve_virtual_dest(&ios_root, rel)
                .and_then(|p| ipsw_fs::resolve_virtual_file(&ios_root, &p))
                .is_none()
            {
                unresolved.push(rel);
            }
        }
        super::emit_progress(31, "正在解析 WindowServer 符号补丁...");
        let qc_patch = resolve_quartzcore_windowserver_patches_with_reader(&primary_cache, None)?;
        (
            summary,
            ota_summary.device_tree_bytes,
            true,
            primary_cache,
            refreshed_boot,
            0usize,
            unresolved,
            qc_patch,
            Vec::new(),
            None,
        )
    } else {
        super::emit_progress(2, "Inspecting IPSW & DeviceTree...");
        let summary = ipsw_fs::inspect_ipsw(ipsw_path)?;
        let (_dt_member, dt_im4p_bytes) = find_device_tree_member_in_ipsw(ipsw_path)?;
        let sys_member = summary
            .system_os_member
            .clone()
            .or_else(|| summary.rootfs_member.clone())
            .ok_or("IPSW BuildManifest.plist missing Cryptex1,SystemOS and OS entries")?;
        let rootfs_same_as_sys = summary.rootfs_member.as_deref() == Some(sys_member.as_str());

        // ------------------------------------------------------------------------
        // Pass 1: Mount SystemOS directly from IPSW via on-demand AEA (zero 6 GB DMG!)
        // ------------------------------------------------------------------------
        super::emit_progress(5, "正在直连挂载 SystemOS 加密镜像...");
        let (mut sys_reader, sys_tmp_dmg) = ipsw_fs::ApfsReader::open_ipsw_member(
            ipsw_path,
            &sys_member,
            &fcs_cache,
            &work_dir,
            |w, total| {
                if let Some(scaled) = w.saturating_mul(18).checked_div(total) {
                    let pct = 5 + scaled.min(18) as u32;
                    super::emit_progress(
                        pct,
                        &format!(
                            "解密 SystemOS ({:.1}/{:.1} GB)...",
                            w as f64 / 1e9,
                            total as f64 / 1e9
                        ),
                    );
                }
            },
        )?;

        super::emit_progress(12, "正在提取 dyld 共享缓存...");
        let extracted_cache = ipsw_fs::extract_cache_from_apfs_reader(&mut sys_reader, &cache_dir)?;
        let primary_cache = extracted_cache
            .get("dyld_shared_cache_arm64e")
            .cloned()
            .or_else(|| extracted_cache.values().next().cloned())
            .ok_or("dyld_shared_cache_arm64e not found in SystemOS DMG")?;

        let _ = ipsw_fs::extract_sysroot_resources_with_reader(
            &summary.build_version,
            Some(&mut sys_reader),
            None,
            None,
            false,
            sysroot_dir,
        );
        let mut refreshed_boot_inputs = false;
        for rel in ["usr/lib/dyld", "usr/lib/libobjc-trampolines.dylib"] {
            let dst = sysroot_dir.join(rel);
            let src = cache_dir.join(rel);
            if src.is_file() && (!skip_ioscache_build || !dst.is_file()) {
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if fs::copy(&src, &dst).is_ok() {
                    refreshed_boot_inputs = true;
                }
            }
        }

        let mut system_apps_extracted = 0usize;
        if rootfs_same_as_sys {
            super::emit_progress(22, "正在扫描镜像内置系统应用...");
            system_apps_extracted = ipsw_fs::extract_system_apps_from_reader(
                &mut sys_reader,
                &sysroot_dir.join("system_apps"),
            )?;
        }

        let mut sys_readers = [sys_reader];
        if let Some(ref mut sw) = shard_writer {
            let mut total_files = 0usize;
            let mut total_bytes = 0u64;
            for vol_idx in 0..sys_readers[0].volumes().len() {
                let st = sys_readers[0].extract_volume_streaming(
                    vol_idx,
                    &ios_root,
                    &spill_path,
                    true,
                    should_skip_rootfs_entry,
                    max_bytes_for_rootfs_entry,
                    needs_local_ios_root_stage,
                    |rel, payload| {
                        if rootfs_same_as_sys && ipsw_fs::should_mirror_to_sysroot(rel) {
                            let dst = sysroot_dir.join(rel);
                            if !dst.is_file() {
                                if let Some(parent) = dst.parent() {
                                    let _ = fs::create_dir_all(parent);
                                }
                                match payload {
                                    ipsw_fs::StreamedPayload::Bytes(b) => {
                                        let _ = fs::write(&dst, b);
                                    }
                                    ipsw_fs::StreamedPayload::SpillFile(p, _) => {
                                        let _ = fs::copy(p, &dst);
                                    }
                                    ipsw_fs::StreamedPayload::Symlink(_)
                                    | ipsw_fs::StreamedPayload::EmptyDir => {}
                                }
                            }
                        }
                        if stage_framework_binary(&ios_root, rel, &payload)? {
                            return Ok(());
                        }
                        sw.write_streamed_payload(rel, payload)
                    },
                    |s| {
                        let pct = if rootfs_same_as_sys {
                            (24 + (((s.files + s.symlinks) as u32) / 10000).min(48)).min(72)
                        } else {
                            (24 + (((s.files + s.symlinks) as u32) / 512).min(6)).min(30)
                        };
                        super::emit_progress(
                            pct,
                            &format!(
                                "解压 {} ({} 文件 / {:.1} MB)...",
                                if rootfs_same_as_sys { "RootFS" } else { "SystemOS" },
                                total_files + s.files,
                                (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                            ),
                        );
                    },
                )?;
                total_files += st.files;
                total_bytes += st.bytes;
            }
        } else {
            let _ = extract_full_rootfs_from_readers(
                &mut sys_readers,
                &ios_root,
                true,
                24,
                if rootfs_same_as_sys { 72 } else { 30 },
                if rootfs_same_as_sys { "全量解压 RootFS" } else { "全量解压 SystemOS" },
            )?;
        }
        let mut unresolved_root_files: Vec<&str> = Vec::new();
        for &rel in SIMULATOR_ROOT_FILES {
            if try_extract_from_readers(&ios_root, &mut sys_readers, rel)?.is_none() {
                unresolved_root_files.push(rel);
            }
        }
        super::emit_progress(31, "正在解析 WindowServer 符号补丁...");
        let qc_patch = resolve_quartzcore_windowserver_patches_with_reader(
            &primary_cache,
            Some(&mut sys_readers[0]),
        )?;
        let mut rf_readers: Vec<ipsw_fs::ApfsReader> = Vec::new();
        let mut rf_dmg_opt: Option<PathBuf> = None;
        if rootfs_same_as_sys {
            rf_readers.extend(sys_readers);
            rf_dmg_opt = sys_tmp_dmg;
        } else {
            drop(sys_readers);
            if let Some(tmp_dmg) = sys_tmp_dmg {
                let _ = fs::remove_file(&tmp_dmg);
            }
        }
        (
            summary,
            dt_im4p_bytes,
            rootfs_same_as_sys,
            primary_cache,
            refreshed_boot_inputs,
            system_apps_extracted,
            unresolved_root_files,
            qc_patch,
            rf_readers,
            rf_dmg_opt,
        )
    };

    super::check_cancelled()?;
    // Build sysroot/libhm_ioscache.so + cache-data.pack + cache-info.json before RootFS
    // (skipped in RootFS-only update mode where existing libhm_ioscache.so is reused).
    if skip_ioscache_build {
        super::emit_progress(33, "复用现有系统共享缓存 (libhm_ioscache.so)，跳过重建...");
    } else {
        super::emit_progress(33, "正在构建系统共享缓存与数据包...");
        super::build_ioscache_and_data_pack_from_primary(&primary_cache, sysroot_dir)?;
    }
    // Release Pass 1 global `dyld_shared_cache` memo + page cache before entering
    // Pass 2 (RootFS on-demand decrypt & streaming extraction) so phone RAM stays bounded.
    super::cache::clear_memo();
    ipsw_fs::drop_path_page_cache(&sysroot_dir.join("libhm_ioscache.so"));
    ipsw_fs::drop_path_page_cache(&sysroot_dir.join("cache-data.pack"));
    super::check_cancelled()?;
    let ioscache_so = sysroot_dir.join("libhm_ioscache.so");

    // ------------------------------------------------------------------------
    // Pass 2: Mount RootFS directly from IPSW via on-demand AEA -> stream shards!
    // (Skipped when SystemOS and RootFS are the exact same DMG, e.g. watchOS.)
    // ------------------------------------------------------------------------
    let mut extracted_execs: Vec<(String, PathBuf)> = Vec::new();

    if !rootfs_same_as_sys {
        if let Some(rootfs_member) = summary.rootfs_member.as_deref() {
            super::emit_progress(45, "正在直连挂载 RootFS 加密镜像...");
            let (mut rf_reader, tmp_rf) = ipsw_fs::ApfsReader::open_ipsw_member(
                ipsw_path,
                rootfs_member,
                &fcs_cache,
                &work_dir,
                |w, total| {
                    if let Some(scaled) = w.saturating_mul(12).checked_div(total) {
                        let pct = 45 + scaled.min(12) as u32;
                        super::emit_progress(
                            pct,
                            &format!(
                                "解密 RootFS ({:.1}/{:.1} GB)...",
                                w as f64 / 1e9,
                                total as f64 / 1e9
                            ),
                        );
                    }
                },
            )?;
            // Always extract curated sysroot fonts (`System/Library/Fonts/*`,
            // `PingFangUI.ttc`, `UnicodeSupport`) directly from `rf_reader`:
            // `extract_volume_streaming` skips `System/Library/Fonts` and caps
            // large `.ttc` files, so in-flight mirroring never sees them.
            // Already-cached files in `sysroot_dir` are skipped in O(1).
            super::emit_progress(48, "正在提取字体、Metal 着色器与系统应用...");
            let _ = ipsw_fs::extract_sysroot_resources_with_reader(
                &summary.build_version,
                Some(&mut rf_reader),
                None,
                None,
                false,
                sysroot_dir,
            );
            system_apps_extracted =
                ipsw_fs::extract_system_apps_from_reader(&mut rf_reader, &sysroot_dir.join("system_apps"))?;
            rf_readers.push(rf_reader);
            rf_dmg_opt = tmp_rf;
        }

        if let Some(ref mut sw) = shard_writer {
            let mut total_files = 0usize;
            let mut total_bytes = 0u64;
            for reader in rf_readers.iter_mut() {
                for vol_idx in 0..reader.volumes().len() {
                    let st = reader.extract_volume_streaming(
                        vol_idx,
                        &ios_root,
                        &spill_path,
                        true,
                        should_skip_rootfs_entry,
                        max_bytes_for_rootfs_entry,
                        needs_local_ios_root_stage,
                        |rel, payload| {
                            if ipsw_fs::should_mirror_to_sysroot(rel) {
                                let dst = sysroot_dir.join(rel);
                                if !dst.is_file() {
                                    if let Some(parent) = dst.parent() {
                                        let _ = fs::create_dir_all(parent);
                                    }
                                    match payload {
                                        ipsw_fs::StreamedPayload::Bytes(b) => {
                                            let _ = fs::write(&dst, b);
                                        }
                                        ipsw_fs::StreamedPayload::SpillFile(p, _) => {
                                            let _ = fs::copy(p, &dst);
                                        }
                                        ipsw_fs::StreamedPayload::Symlink(_)
                                        | ipsw_fs::StreamedPayload::EmptyDir => {}
                                    }
                                }
                            }
                            if stage_framework_binary(&ios_root, rel, &payload)? {
                                return Ok(());
                            }
                            sw.write_streamed_payload(rel, payload)
                        },
                        |s| {
                            // Spread 50..=73 smoothly over ~120k–250k RootFS entries
                            let pct = (50 + (((s.files + s.symlinks) as u32) / 6000).min(23)).min(73);
                            super::emit_progress(
                                pct,
                                &format!(
                                    "解压写入 RootFS ({} 文件 / {:.1} MB)...",
                                    total_files + s.files,
                                    (total_bytes + s.bytes) as f64 / (1024.0 * 1024.0)
                                ),
                            );
                        },
                    )?;
                    total_files += st.files;
                    total_bytes += st.bytes;
                }
            }
        } else {
            let _ = extract_full_rootfs_from_readers(
                &mut rf_readers,
                &ios_root,
                true,
                50,
                73,
                "全量解压 RootFS",
            )?;
        }
    }
    if shard_writer.is_some() {
        // Mirror any remaining sysroot resource files that were staged into local `ios_root`
        // (zero APFS/AEA reads — pure local copy from `ios_root`).
        let _ = ipsw_fs::extract_sysroot_resources_with_reader(
            &summary.build_version,
            None,
            Some(&ios_root),
            None,
            false,
            sysroot_dir,
        );
    }
    for &rel in &unresolved_root_files {
        if try_extract_from_readers(&ios_root, &mut rf_readers, rel)?.is_none() {
            return Err(format!("required boot file '{rel}' not found in firmware APFS"));
        }
    }
    // Ensure `/usr/lib/dyld` and `/usr/lib/libobjc-trampolines.dylib` are staged in
    // `sysroot_dir` (falling back to the freshly extracted `ios_root` or `cache_dir`)
    // and build `libhm_iosboot.so` now that both SystemOS and RootFS have been extracted.
    for rel in ["usr/lib/dyld", "usr/lib/libobjc-trampolines.dylib"] {
        let dst = sysroot_dir.join(rel);
        let dst_ok = fs::metadata(&dst).map(|m| m.len() > 0).unwrap_or(false);
        if !dst_ok || (!skip_ioscache_build && !refreshed_boot_inputs) {
            let mut copied = false;
            let resolved_ios = ipsw_fs::resolve_virtual_file(&ios_root, &ios_root.join(rel));
            let cands = [
                resolved_ios,
                Some(ios_root.join(rel)),
                Some(cache_dir.join(rel)),
            ];
            for cand in cands.into_iter().flatten() {
                if ipsw_fs::read_virtual_symlink(&cand).is_some() {
                    continue;
                }
                if fs::metadata(&cand).map(|m| m.len() > 0).unwrap_or(false) {
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    if fs::copy(&cand, &dst).is_ok() {
                        copied = true;
                        break;
                    }
                }
            }
            if !copied {
                if let Ok(Some(extracted)) = try_extract_from_readers(&ios_root, &mut rf_readers, rel) {
                    if let Some(parent) = dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let _ = fs::copy(&extracted, &dst);
                }
            }
        }
    }
    if !skip_ioscache_build || !sysroot_dir.join("libhm_iosboot.so").is_file() {
        super::emit_progress(74, "正在构建系统引导库 libhm_iosboot.so...");
        let boot_so = sysroot_dir.join("libhm_iosboot.so");
        let dyld_bin = sysroot_dir.join("usr/lib/dyld");
        let objc_bin = sysroot_dir.join("usr/lib/libobjc-trampolines.dylib");
        if !dyld_bin.is_file() || !objc_bin.is_file() {
            return Err(format!(
                "缺少构建 libhm_iosboot.so 所需文件: dyld={} objc={}",
                dyld_bin.display(),
                objc_bin.display()
            ));
        }
        macho::build_iosboot_so(&dyld_bin, &objc_bin, &boot_so, true, 8)?;
        let _ = fs::write(sysroot_dir.join(".iosboot_v2"), b"1");
    }
    pac_strip_simulator_standalone_plugins(&ios_root);
    write_rootfs_extract_stamp(&ios_root)?;
    if shard_writer.is_none() {
        save_rootfs_manifest_from_dir(sysroot_dir, &ios_root);
    }

    super::check_cancelled()?;
    super::emit_progress(75, "正在构建设备树注册表与配置 launchd...");
    install_iokit_registry_to_root(&dt_im4p_bytes, &ios_root)?;
    let core_programs = prepare_ios_data_volume_and_launchd(&ios_root, false)?;

    let mut seen_guest_paths = BTreeSet::new();
    for guest_path in core_programs {
        let rel = guest_path.trim_start_matches('/');
        if rel.is_empty() || !seen_guest_paths.insert(guest_path.clone()) {
            continue;
        }
        if let Some(host_bin) = try_extract_from_readers(&ios_root, &mut rf_readers, rel)? {
            extracted_execs.push((guest_path, host_bin));
        }
    }
    drop(rf_readers);
    if let Some(rf_dmg) = rf_dmg_opt {
        let _ = fs::remove_file(&rf_dmg);
    }

    stage_and_collect_system_app_execs(
        &ios_root,
        &sysroot_dir.join("system_apps"),
        &mut seen_guest_paths,
        &mut extracted_execs,
    )?;

    // Also PAC-strip standalone PlugInKitDaemon & HID plugin dylibs on disk if present
    pac_strip_simulator_standalone_plugins(&ios_root);

    // ------------------------------------------------------------------------
    // Pass 3: Overlays + Parallel Daemon Compilation -> iossystm-unsigned.hsp
    // ------------------------------------------------------------------------
    super::check_cancelled()?;
    super::emit_progress(78, "正在计算共享缓存代码覆盖区...");
    let exec_host_paths: Vec<PathBuf> = extracted_execs.iter().map(|(_, p)| p.clone()).collect();
    let shared_overlays = cache_pack::compute_merged_missing_cache_overlays(
        &exec_host_paths,
        &primary_cache,
        &ioscache_so,
    )?;
    let overlay_blocks = shared_overlays.len();
    let overlay_bytes: usize = shared_overlays.iter().map(|o| o.bytes.len()).sum();

    let backboardd_patch_overlays = cache_pack::extract_patched_cache_overlay_pages(
        &primary_cache,
        &[
            (qc_patch.accel_renderer_addr, vec![qc_patch.branch_word]),
            (
                qc_patch.metal_context_create_addr,
                vec![0xD280_0000, 0xD65F_03C0],
            ),
        ],
    )?;

    super::emit_progress(82, "正在加载共享缓存 AOT 上下文...");
    let preload_ctx = macho::PreloadedArm64eCacheContext::load(&primary_cache)?;
    let so_dir = work_dir.join("so");
    fs::create_dir_all(&so_dir).map_err(|e| e.to_string())?;

    let overlay_soname = "libhm_sys_launchd.so".to_string();
    let (so_files, targets) = compile_daemons_parallel(
        &extracted_execs,
        &preload_ctx,
        &overlay_soname,
        &shared_overlays,
        &backboardd_patch_overlays,
        &so_dir,
        83,
        95,
    )?;
    let cache_uuid_hex = preload_ctx.cache_uuid_hex.clone();
    drop(shared_overlays);
    drop(backboardd_patch_overlays);
    drop(preload_ctx);
    super::cache::clear_memo();
    // Reclaim ~4 GB extracted dyld_shared_cache before packing iossystm.hsp.
    let _ = fs::remove_dir_all(&cache_dir);

    let manifest = PreparedIosSystemManifest {
        build_version: summary.build_version,
        product_version: summary.product_version,
        cache_uuid: cache_uuid_hex,
        overlay_soname,
        overlay_blocks,
        overlay_bytes,
        quartzcore_patch: qc_patch,
        hid_bundle_embedded: true,
        targets,
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let manifest_dest = ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json");
    if let Some(parent) = manifest_dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&manifest_dest, &manifest_bytes).map_err(|e| e.to_string())?;
    fs::write(sim_out_dir.join("ios-system-targets.json"), &manifest_bytes)
        .map_err(|e| e.to_string())?;

    let (streamed_shards, streamed_entries, streamed_bytes) = if let Some(mut sw) = shard_writer {
        super::emit_progress(96, "正在封装系统核心覆盖分片...");
        sw.pack_local_dir(&ios_root)?;
        let (ent, bytes) = sw.finish()?;
        let _ = fs::remove_dir_all(&ios_root);
        (true, ent, bytes)
    } else {
        (false, 0, 0)
    };

    super::check_cancelled()?;
    super::emit_progress(97, &format!("正在打包系统守护进程包 {systm_module_name}.hsp..."));
    let unsigned_hsp = sim_out_dir.join("iossystm-unsigned.hsp");
    hap_repack::repack_iossystem_hsp_for_module(
        template_ioscache_hsp,
        &so_files,
        Some(&manifest_bytes),
        host_bundle_name,
        version_code,
        systm_module_name,
        &unsigned_hsp,
    )?;
    let _ = fs::remove_dir_all(&work_dir);
    super::emit_progress(100, "统一系统构建完成");
    Ok(UnifiedEnvBuildResult {
        manifest,
        system_apps_extracted,
        streamed_shards,
        streamed_entries,
        streamed_bytes,
    })
}

// ============================================================================
// 5. POSIX/GNU Tar Packager Preserving Symlinks & Modes (`ios-root.tar`)
// ============================================================================

fn write_tar_octal(field: &mut [u8], mut val: u64) {
    let n = field.len();
    if n == 0 {
        return;
    }
    field[n - 1] = 0;
    for i in (0..n - 1).rev() {
        field[i] = b'0' + ((val & 7) as u8);
        val >>= 3;
    }
}

fn write_tar_header<W: Write>(
    out: &mut W,
    name: &[u8],
    mode: u32,
    size: u64,
    typeflag: u8,
    linkname: &[u8],
) -> Result<()> {
    let mut hdr = [0u8; 512];
    let nlen = name.len().min(100);
    hdr[..nlen].copy_from_slice(&name[..nlen]);
    write_tar_octal(&mut hdr[100..108], mode as u64);
    write_tar_octal(&mut hdr[108..116], 0);
    write_tar_octal(&mut hdr[116..124], 0);
    write_tar_octal(&mut hdr[124..136], size);
    write_tar_octal(&mut hdr[136..148], 0);
    hdr[148..156].fill(b' ');
    hdr[156] = typeflag;
    let llen = linkname.len().min(100);
    hdr[157..157 + llen].copy_from_slice(&linkname[..llen]);
    hdr[257..263].copy_from_slice(b"ustar\0");
    hdr[263..265].copy_from_slice(b"00");

    let cksum: u64 = hdr.iter().map(|&b| b as u64).sum();
    write_tar_octal(&mut hdr[148..155], cksum);
    hdr[155] = b' ';
    out.write_all(&hdr).map_err(|e| e.to_string())
}

fn write_gnu_long_record<W: Write>(out: &mut W, typeflag: u8, text: &[u8]) -> Result<()> {
    let payload_len = text.len() + 1;
    write_tar_header(
        out,
        b"././@LongLink",
        0o644,
        payload_len as u64,
        typeflag,
        b"",
    )?;
    out.write_all(text).map_err(|e| e.to_string())?;
    out.write_all(&[0u8]).map_err(|e| e.to_string())?;
    let pad = (512 - (payload_len % 512)) % 512;
    if pad > 0 {
        out.write_all(&[0u8; 512][..pad])
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn pack_tar_entry_recursive<W: Write>(
    out: &mut W,
    base: &Path,
    cur: &Path,
    buf: &mut [u8],
    count: &mut u64,
) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(cur)
        .map_err(|e| format!("read_dir {}: {e}", cur.display()))?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    entries.sort_by_key(|e| e.file_name());

    for ent in entries {
        if (*count).is_multiple_of(64) {
            super::check_cancelled()?;
        }
        let path = ent.path();
        let rel = path
            .strip_prefix(base)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.is_empty() {
            continue;
        }
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        let ft = meta.file_type();
        let rel_bytes = rel.as_bytes();

        if ft.is_symlink() {
            let target = fs::read_link(&path).map_err(|e| e.to_string())?;
            let target_str = target.to_string_lossy();
            let target_bytes = target_str.as_bytes();
            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            if target_bytes.len() > 100 {
                write_gnu_long_record(out, b'K', target_bytes)?;
            }
            write_tar_header(out, rel_bytes, 0o777, 0, b'2', target_bytes)?;
            *count += 1;
        } else if ft.is_dir() {
            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            write_tar_header(out, rel_bytes, 0o755, 0, b'5', b"")?;
            *count += 1;
            pack_tar_entry_recursive(out, base, &path, buf, count)?;
        } else if ft.is_file() {
            if let Some(target) = ipsw_fs::read_virtual_symlink(&path) {
                let target_bytes = target.as_bytes();
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(out, b'L', rel_bytes)?;
                }
                if target_bytes.len() > 100 {
                    write_gnu_long_record(out, b'K', target_bytes)?;
                }
                write_tar_header(out, rel_bytes, 0o777, 0, b'2', target_bytes)?;
                *count += 1;
                continue;
            }
            let size = meta.len();
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if (meta.permissions().mode() & 0o111) != 0 {
                    0o755
                } else {
                    0o644
                }
            };
            #[cfg(not(unix))]
            let mode = 0o755;

            if rel_bytes.len() > 100 {
                write_gnu_long_record(out, b'L', rel_bytes)?;
            }
            write_tar_header(out, rel_bytes, mode, size, b'0', b"")?;
            let mut f = File::open(&path).map_err(|e| e.to_string())?;
            let mut written = 0u64;
            while written < size {
                let want = ((size - written) as usize).min(buf.len());
                let n = f.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(format!("unexpected EOF packing {}", path.display()));
                }
                out.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                written += n as u64;
            }
            let pad = ((512 - (size % 512)) % 512) as usize;
            if pad > 0 {
                out.write_all(&[0u8; 512][..pad])
                    .map_err(|e| e.to_string())?;
            }
            *count += 1;
        }
    }
    Ok(())
}

pub fn pack_directory_with_symlinks_tar(src_dir: &Path, out_tar: &Path) -> Result<u64> {
    if let Some(p) = out_tar.parent() {
        fs::create_dir_all(p).map_err(|e| e.to_string())?;
    }
    let f = File::create(out_tar).map_err(|e| e.to_string())?;
    let mut writer = std::io::BufWriter::with_capacity(1024 * 1024, f);
    let mut buf = vec![0u8; 512 * 1024];
    let mut count = 0u64;
    pack_tar_entry_recursive(&mut writer, src_dir, src_dir, &mut buf, &mut count)?;
    // Two 512-byte zero EOF blocks
    writer
        .write_all(&[0u8; 1024])
        .map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok(count)
}

/// Pack `src_dir` into bounded-size `.tar` shards (default e.g. 128 MiB each)
/// keeping HarmonyOS virtual-symlink files as plain regular files (no TAR
/// `SYMTYPE`, since OHOS SELinux blocks `symlink()` in `/bin/tar -xf`), and
/// invoke `on_shard(shard_path, shard_index, shard_bytes, total_entries)` for
/// each shard so callers can stream-unpack directly into the target sandbox
/// without ever materializing a multi-GB `ios-root.tar` on disk.
pub fn sync_directory_sharded_tars<F>(
    src_dir: &Path,
    shard_dir: &Path,
    max_shard_bytes: u64,
    mut on_shard: F,
) -> Result<(u64, u64)>
where
    F: FnMut(&Path, usize, u64, u64) -> Result<()>,
{
    fs::create_dir_all(shard_dir).map_err(|e| e.to_string())?;
    let max_bytes = max_shard_bytes.max(4 * 1024 * 1024);
    let mut buf = vec![0u8; 512 * 1024];
    let shard_path = shard_dir.join("ios-root-shard.tar");

    struct ShardState {
        writer: std::io::BufWriter<File>,
        shard_bytes: u64,
        shard_entries: u64,
        shard_index: usize,
        total_entries: u64,
        total_bytes: u64,
    }

    let open_shard = |path: &Path| -> Result<std::io::BufWriter<File>> {
        let f = File::create(path).map_err(|e| e.to_string())?;
        Ok(std::io::BufWriter::with_capacity(1024 * 1024, f))
    };

    let mut state = ShardState {
        writer: open_shard(&shard_path)?,
        shard_bytes: 0,
        shard_entries: 0,
        shard_index: 0,
        total_entries: 0,
        total_bytes: 0,
    };

    let flush_shard = |st: &mut ShardState,
                       shard_path: &Path,
                       on_shard: &mut F,
                       reopen: bool|
     -> Result<()> {
        if st.shard_entries == 0 {
            return Ok(());
        }
        st.writer
            .write_all(&[0u8; 1024])
            .map_err(|e| e.to_string())?;
        st.writer.flush().map_err(|e| e.to_string())?;
        let actual_bytes = fs::metadata(shard_path).map(|m| m.len()).unwrap_or(st.shard_bytes);
        st.shard_index += 1;
        st.total_bytes += actual_bytes;
        on_shard(shard_path, st.shard_index, actual_bytes, st.total_entries)?;
        let _ = fs::remove_file(shard_path);
        st.shard_bytes = 0;
        st.shard_entries = 0;
        if reopen {
            st.writer = open_shard(shard_path)?;
        }
        Ok(())
    };

    fn walk_sharded<F: FnMut(&Path, usize, u64, u64) -> Result<()>>(
        base: &Path,
        dir: &Path,
        shard_path: &Path,
        max_bytes: u64,
        buf: &mut [u8],
        st: &mut ShardState,
        on_shard: &mut F,
        flush_shard: &dyn Fn(&mut ShardState, &Path, &mut F, bool) -> Result<()>,
    ) -> Result<()> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for ent in entries {
            let path = ent.path();
            let rel = path.strip_prefix(base).map_err(|e| e.to_string())?;
            let rel_str = rel.to_string_lossy();
            let rel_bytes = rel_str.as_bytes();
            let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            let ft = meta.file_type();
            if ft.is_dir() {
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, 0o755, 0, b'5', b"")?;
                st.shard_bytes += 512;
                st.shard_entries += 1;
                st.total_entries += 1;
                walk_sharded(base, &path, shard_path, max_bytes, buf, st, on_shard, flush_shard)?;
            } else if ft.is_symlink() {
                // Convert host symlink into Harmonios virtual symlink regular file so
                // HarmonyOS `/bin/tar -xf` extracts it cleanly without `symlink()` EPERM.
                let target = fs::read_link(&path).map_err(|e| e.to_string())?;
                let target_str = target.to_string_lossy();
                let mut payload =
                    Vec::with_capacity(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC.len() + target_str.len());
                payload.extend_from_slice(ipsw_fs::HM_VIRTUAL_SYMLINK_MAGIC);
                payload.extend_from_slice(target_str.as_bytes());
                let size = payload.len() as u64;
                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, 0o644, size, b'0', b"")?;
                st.writer.write_all(&payload).map_err(|e| e.to_string())?;
                let pad = ((512 - (size % 512)) % 512) as usize;
                if pad > 0 {
                    st.writer.write_all(&[0u8; 512][..pad]).map_err(|e| e.to_string())?;
                }
                st.shard_bytes += 512 + size + pad as u64;
                st.shard_entries += 1;
                st.total_entries += 1;
            } else if ft.is_file() {
                let size = meta.len();
                if st.shard_entries > 0 && st.shard_bytes + size + 1024 > max_bytes {
                    flush_shard(st, shard_path, on_shard, true)?;
                }
                #[cfg(unix)]
                let mode = {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) != 0 {
                        0o755
                    } else {
                        0o644
                    }
                };
                #[cfg(not(unix))]
                let mode = 0o755;

                if rel_bytes.len() > 100 {
                    write_gnu_long_record(&mut st.writer, b'L', rel_bytes)?;
                    st.shard_bytes += 1024;
                }
                write_tar_header(&mut st.writer, rel_bytes, mode, size, b'0', b"")?;
                let mut f = File::open(&path).map_err(|e| e.to_string())?;
                let mut written = 0u64;
                while written < size {
                    let want = ((size - written) as usize).min(buf.len());
                    let n = f.read(&mut buf[..want]).map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err(format!("unexpected EOF packing {}", path.display()));
                    }
                    st.writer.write_all(&buf[..n]).map_err(|e| e.to_string())?;
                    written += n as u64;
                }
                let pad = ((512 - (size % 512)) % 512) as usize;
                if pad > 0 {
                    st.writer
                        .write_all(&[0u8; 512][..pad])
                        .map_err(|e| e.to_string())?;
                }
                st.shard_bytes += 512 + size + pad as u64;
                st.shard_entries += 1;
                st.total_entries += 1;
            }
            if st.shard_bytes >= max_bytes {
                flush_shard(st, shard_path, on_shard, true)?;
            }
        }
        Ok(())
    }

    walk_sharded(
        src_dir,
        src_dir,
        &shard_path,
        max_bytes,
        &mut buf,
        &mut state,
        &mut on_shard,
        &flush_shard,
    )?;
    flush_shard(&mut state, &shard_path, &mut on_shard, false)?;
    Ok((state.total_entries, state.total_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_branch_encodes_forward_and_backward_jumps() {
        // Forward +0x36F824 (0x184301BB4 -> 0x1846713D8)
        let b = arm64_unconditional_branch(0x0001_8430_1BB4, 0x0001_8467_13D8).unwrap();
        assert_eq!(b, 0x140d_be09);
        // Backward -4
        assert_eq!(arm64_unconditional_branch(0x1004, 0x1000).unwrap(), 0x17ff_ffff);
    }

    #[test]
    fn tv_launchd_preserves_only_the_matching_launcher() {
        let root = std::env::temp_dir().join(format!("hm-tv-launch-{}", std::process::id()));
        let xpc = root.join("System/Library/xpc");
        let cache = root.join("System/Library/Caches/harmonios");
        fs::create_dir_all(&xpc).unwrap();
        fs::create_dir_all(&cache).unwrap();
        let mut jobs = plist::Dictionary::new();
        for board in ["PineBoard", "BreadBoard"] {
            let mut job = plist::Dictionary::new();
            job.insert("Label".into(), format!("com.apple.{board}").into());
            job.insert("Program".into(), format!("/bin/{board}").into());
            job.insert("RunAtLoad".into(), true.into());
            job.insert("KeepAlive".into(), true.into());
            jobs.insert(board.into(), job.into());
        }
        let mut doc = plist::Dictionary::new();
        doc.insert("LaunchDaemons".into(), jobs.into());
        write_xml_plist(&xpc.join("launchd.plist"), doc).unwrap();
        for (model, eager) in [("AppleTV14,1", "PineBoard"), ("HomeAccessory17,1", "BreadBoard"), ("iPhone14,8", "")] {
            fs::write(cache.join("identity"), format!("machine={model}\n")).unwrap();
            let programs = prune_launchd_cache_and_collect_programs(&root).unwrap();
            let doc = plist::Value::from_file(xpc.join("launchd.plist")).unwrap();
            let jobs = doc.as_dictionary().unwrap()["LaunchDaemons"].as_dictionary().unwrap();
            for board in ["PineBoard", "BreadBoard"] {
                assert!(programs.contains(&format!("/bin/{board}")));
                let job = jobs[board].as_dictionary().unwrap();
                for key in ["RunAtLoad", "KeepAlive"] {
                    assert_eq!(job.get(key).and_then(plist::Value::as_boolean) == Some(true), board == eager);
                }
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn tv_firmware_rejects_mismatched_or_unsupported_models() {
        let path = std::env::temp_dir().join(format!("hm-tv-model-{}.ipsw", std::process::id()));
        for (model, target) in [
            ("AppleTV14,1", "tvOS"), ("HomeAccessory17,1", "HomeView"),
            ("HomeAccessory17,2", ""), ("iPhone14,8", "iOS"),
        ] {
            let mut tree = vec![1, 0, 0, 0, 0, 0, 0, 0];
            tree.extend_from_slice(b"model");
            tree.resize(40, 0);
            tree.extend_from_slice(&(model.len() as u32 + 1).to_le_bytes());
            tree.extend_from_slice(model.as_bytes());
            tree.push(0);
            tree.resize(tree.len().next_multiple_of(4), 0);
            let mut zip = ZipWriter::new(File::create(&path).unwrap());
            zip.start_file("Firmware/all_flash/DeviceTree.board.im4p", FileOptions::default()).unwrap();
            zip.write_all(&tree).unwrap();
            zip.finish().unwrap();
            for label in ["tvOS", "HomeView", "iOS"] {
                assert_eq!(validate_tv_firmware(&path, label).is_ok(), label == target, "{model} {label}");
            }
        }
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn combined_homeview_restore_selects_tabletop_image_and_tree() {
        let path = std::env::temp_dir().join(format!("hm-homeview-{}.ipsw", std::process::id()));
        let mut zip = ZipWriter::new(File::create(&path).unwrap());
        let opts = FileOptions::default();
        let mut identities = Vec::new();
        for board in ["wall", "j490ap"] {
            zip.start_file(format!("Firmware/all_flash/DeviceTree.{board}.im4p"), opts).unwrap();
            zip.write_all(board.as_bytes()).unwrap();
            zip.start_file(format!("{board}.dmg"), opts).unwrap();
            zip.write_all(b"image").unwrap();
            identities.push(json!({
                "Info": {"DeviceClass": board},
                "Manifest": {"OS": {"Info": {"Path": format!("{board}.dmg")}}}
            }));
        }
        zip.start_file("BuildManifest.plist", opts).unwrap();
        plist::to_writer_xml(&mut zip, &json!({"BuildIdentities": identities})).unwrap();
        zip.finish().unwrap();
        let summary = ipsw_fs::inspect_ipsw(&path).unwrap();
        assert_eq!(summary.rootfs_member.as_deref(), Some("j490ap.dmg"));
        assert_eq!(find_device_tree_member_in_ipsw(&path).unwrap().1, b"j490ap");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn prepares_data_volume_apfs_disk_and_prunes_launchd_plist() {
        let dir = std::env::temp_dir().join(format!("hm-ios-prep-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("ios-root");
        fs::create_dir_all(root.join("System/Library/CoreServices")).unwrap();
        fs::create_dir_all(root.join("System/Library/xpc")).unwrap();

        let mut sv = plist::Dictionary::new();
        sv.insert("ProductVersion".into(), plist::Value::String("27.0".into()));
        sv.insert("ProductBuildVersion".into(), plist::Value::String("24A437".into()));
        write_xml_plist(&root.join("System/Library/CoreServices/SystemVersion.plist"), sv).unwrap();

        // Synthetic launchd.plist with 1 core job, 1 disabled job, and 1 on-demand job
        let mut lds = plist::Dictionary::new();
        let mut sb = plist::Dictionary::new();
        sb.insert("Label".into(), plist::Value::String("com.apple.SpringBoard".into()));
        sb.insert(
            "Program".into(),
            plist::Value::String("/System/Library/CoreServices/SpringBoard.app/SpringBoard".into()),
        );
        sb.insert("RunAtLoad".into(), plist::Value::Boolean(true));
        lds.insert("sb.plist".into(), plist::Value::Dictionary(sb));

        let mut wd = plist::Dictionary::new();
        wd.insert("Label".into(), plist::Value::String("com.apple.watchdogd".into()));
        wd.insert("Program".into(), plist::Value::String("/usr/libexec/watchdogd".into()));
        wd.insert("RunAtLoad".into(), plist::Value::Boolean(true));
        lds.insert("wd.plist".into(), plist::Value::Dictionary(wd));

        let mut other = plist::Dictionary::new();
        other.insert("Label".into(), plist::Value::String("com.apple.dasd".into()));
        other.insert("Program".into(), plist::Value::String("/usr/libexec/dasd".into()));
        other.insert("RunAtLoad".into(), plist::Value::Boolean(true));
        other.insert("KeepAlive".into(), plist::Value::Boolean(true));
        lds.insert("other.plist".into(), plist::Value::Dictionary(other));

        let mut act = plist::Dictionary::new();
        act.insert("Label".into(), plist::Value::String("com.apple.mobileactivationd".into()));
        act.insert("Program".into(), plist::Value::String("/usr/libexec/mobileactivationd".into()));
        act.insert("RunAtLoad".into(), plist::Value::Boolean(true));
        act.insert("KeepAlive".into(), plist::Value::Boolean(true));
        lds.insert("act.plist".into(), plist::Value::Dictionary(act));

        let mut doc = plist::Dictionary::new();
        doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(lds));
        plist::Value::Dictionary(doc)
            .to_file_binary(root.join("System/Library/xpc/launchd.plist"))
            .unwrap();

        let progs = prepare_ios_data_volume_and_launchd(&root, false).unwrap();
        assert!(progs.contains(&"/System/Library/CoreServices/SpringBoard.app/SpringBoard".to_string()));
        assert!(!progs.contains(&"/usr/libexec/watchdogd".to_string()));
        assert!(progs.contains(&"/usr/libexec/mobileactivationd".to_string()));

        // Verify NXSB disk superblock was synthesized cleanly
        let disk_bytes = fs::read(dir.join("disks/disk0s1")).unwrap();
        assert_eq!(&disk_bytes[32..36], b"NXSB");

        // Verify pruned launchd.plist
        let pruned = plist::Value::from_file(root.join("System/Library/xpc/launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let p_lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        assert!(p_lds.contains_key("sb.plist"));
        assert!(!p_lds.contains_key("wd.plist"));
        let p_other = p_lds.get("other.plist").unwrap().as_dictionary().unwrap();
        assert!(!p_other.contains_key("RunAtLoad"));
        assert!(!p_other.contains_key("KeepAlive"));
        assert!(p_lds.contains_key("act.plist"));
        let p_act = p_lds.get("act.plist").unwrap().as_dictionary().unwrap();
        assert!(!p_act.contains_key("RunAtLoad"));
        assert!(!p_act.contains_key("KeepAlive"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rootfs_full_extraction_only_skips_dyld_cache_and_vm() {
        // Must only skip raw dyld shared cache blobs (compiled into libhm_ioscache.so) and private/var/vm.
        assert!(should_skip_rootfs_entry(
            "System/Library/Caches/com.apple.dyld",
            "com.apple.dyld",
            true
        ));
        assert!(should_skip_rootfs_entry(
            "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
            "dyld_shared_cache_arm64e",
            false
        ));
        assert!(should_skip_rootfs_entry(
            "System/DriverKit/System/Library/dyld/dyld_shared_cache_arm64e",
            "dyld_shared_cache_arm64e",
            false
        ));
        assert!(should_skip_rootfs_entry(
            "private/var/vm/swapfile0",
            "swapfile0",
            false
        ));

        // Everything else (fonts, frameworks, keyboards, localizations, assets, apps) must be kept with no size cap.
        assert!(!should_skip_rootfs_entry(
            "System/Library/Fonts/Core/SFUI.ttf",
            "SFUI.ttf",
            false
        ));
        assert!(!should_skip_rootfs_entry(
            "System/Library/PrivateFrameworks/FontServices.framework/CorePrivate/PingFangUI.ttc",
            "PingFangUI.ttc",
            false
        ));
        assert!(!should_skip_rootfs_entry(
            "System/Library/PrivateFrameworks/CoreUI.framework/fr.lproj",
            "fr.lproj",
            true
        ));
        assert!(!should_skip_rootfs_entry(
            "System/Library/PrivateFrameworks/Foo.framework/Model.mlmodelc",
            "Model.mlmodelc",
            true
        ));
        assert!(!should_skip_rootfs_entry(
            "System/Library/Speech/Voices",
            "Voices",
            true
        ));
        assert!(!should_skip_rootfs_entry(
            "System/Library/Caches/harmonios/.rootfs_extract_version",
            ".rootfs_extract_version",
            false
        ));
        assert_eq!(
            max_bytes_for_rootfs_entry(
                "System/Library/PrivateFrameworks/FontServices.framework/CorePrivate/PingFangUI.ttc",
                "PingFangUI.ttc"
            ),
            None
        );
        assert_eq!(
            max_bytes_for_rootfs_entry(
                "System/Library/PrivateFrameworks/VisionCore.framework/weights.bin",
                "weights.bin"
            ),
            None
        );
        assert!(is_kept_lproj_dir("Base.lproj"));
        assert!(is_kept_lproj_dir("en.lproj"));
        assert!(is_kept_lproj_dir("zh-Hans.lproj"));
    }

    #[test]
    fn resolve_virtual_dest_traverses_virtual_symlinks() {
        let dir = std::env::temp_dir().join(format!(
            "harmonios_virtual_dest_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("private/var/db")).unwrap();
        let mut symlinks_supported = false;
        ipsw_fs::write_symlink_or_virtual(
            "private/var",
            &dir.join("var"),
            &mut symlinks_supported,
        )
        .unwrap();
        let resolved = ipsw_fs::resolve_virtual_dest(&dir, "var/db/daemon").unwrap();
        assert_eq!(resolved, dir.join("private/var/db/daemon"));

        fs::write(dir.join("regular_file"), b"x").unwrap();
        assert!(ipsw_fs::resolve_virtual_dest(&dir, "regular_file/sub/bin").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pack_tar_converts_virtual_symlinks_to_tar_symlink_entries() {
        let dir = std::env::temp_dir().join(format!(
            "harmonios_virtual_symlink_tar_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("usr/lib")).unwrap();
        let real_path = dir.join("usr/lib/real.dylib");
        fs::write(&real_path, b"dylib-bytes").unwrap();

        let link_path = dir.join("usr/lib/alias.dylib");
        let mut symlinks_supported = false;
        ipsw_fs::write_symlink_or_virtual("real.dylib", &link_path, &mut symlinks_supported).unwrap();
        assert_eq!(
            fs::read(&link_path).unwrap(),
            b"\x7fHMSYMLINK1\nreal.dylib"
        );
        assert_eq!(
            ipsw_fs::resolve_virtual_file(&dir, &link_path).as_deref(),
            Some(real_path.as_path())
        );

        let tar_path = dir.join("out.tar");
        let count = pack_directory_with_symlinks_tar(&dir, &tar_path).unwrap();
        assert!(count >= 2);

        let tar_bytes = fs::read(&tar_path).unwrap();
        let mut off = 0usize;
        let mut found_alias = false;
        while off + 512 <= tar_bytes.len() {
            let hdr = &tar_bytes[off..off + 512];
            if hdr.iter().all(|&b| b == 0) {
                break;
            }
            let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
            let name = std::str::from_utf8(&hdr[..name_end]).unwrap();
            let typeflag = hdr[156];
            let link_end = hdr[157..257].iter().position(|&b| b == 0).unwrap_or(100);
            let linkname = std::str::from_utf8(&hdr[157..157 + link_end]).unwrap();
            let size_end = hdr[124..136]
                .iter()
                .position(|&b| b == 0 || b == b' ')
                .unwrap_or(12);
            let size_str = std::str::from_utf8(&hdr[124..124 + size_end]).unwrap();
            let size = u64::from_str_radix(size_str, 8).unwrap_or(0) as usize;
            if name == "usr/lib/alias.dylib" {
                assert_eq!(typeflag, b'2');
                assert_eq!(linkname, "real.dylib");
                assert_eq!(size, 0);
                found_alias = true;
            }
            let padded = size.div_ceil(512) * 512;
            off += 512 + padded;
        }
        assert!(found_alias, "missing tar symlink entry for usr/lib/alias.dylib");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn needs_local_stage_keeps_execs_and_streams_assets() {
        assert!(needs_local_ios_root_stage("sbin/launchd", "launchd"));
        assert!(needs_local_ios_root_stage("usr/lib/dyld", "dyld"));
        assert!(needs_local_ios_root_stage(
            "usr/lib/libobjc-trampolines.dylib",
            "libobjc-trampolines.dylib"
        ));
        assert!(needs_local_ios_root_stage(
            "Applications/Calculator.app/Info.plist",
            "Info.plist"
        ));
        assert!(needs_local_ios_root_stage(
            "Applications/Calculator.app/Calculator",
            "Calculator"
        ));
        assert!(needs_local_ios_root_stage(
            "System/Library/LaunchDaemons/com.apple.SpringBoard.plist",
            "com.apple.SpringBoard.plist"
        ));
        // Heavy assets/resources must stream straight into tar shards without local staging
        assert!(!needs_local_ios_root_stage(
            "Applications/Calculator.app/AppIcon60x60@2x.png",
            "AppIcon60x60@2x.png"
        ));
        assert!(!needs_local_ios_root_stage(
            "Applications/Calculator.app/Assets.car",
            "Assets.car"
        ));
        assert!(!needs_local_ios_root_stage(
            "System/Library/PrivateFrameworks/CoreUI.framework/Assets.car",
            "Assets.car"
        ));
        assert!(!needs_local_ios_root_stage(
            "Library/Wallpaper/iPhone/wallpaper.png",
            "wallpaper.png"
        ));
    }

    #[test]
    fn streaming_tar_shard_writer_packs_bytes_symlinks_long_paths_and_local_dir() {
        let base = std::env::temp_dir().join(format!("hm_stream_shard_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sysroot = base.join("sysroot");
        let shards_dir = base.join("shards");
        let local_overlay = base.join("local");
        fs::create_dir_all(local_overlay.join("sbin")).unwrap();
        fs::write(local_overlay.join("sbin/launchd"), b"fake-launchd").unwrap();

        let emitted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<(usize, PathBuf, u64, u64)>::new()));
        let emitted_cb = emitted.clone();
        let mut sw = StreamingTarShardWriter::new(
            &sysroot,
            &shards_dir,
            16 * 1024 * 1024,
            Box::new(move |idx, path, entries, bytes| {
                emitted_cb.borrow_mut().push((idx, path, entries, bytes));
                Ok(())
            }),
        )
        .unwrap();

        let long_path = format!(
            "System/Library/PrivateFrameworks/{}/Resources/data.bin",
            "VeryLongFrameworkNameSegment".repeat(4)
        );
        assert!(long_path.len() > 100);
        sw.write_streamed_payload(&long_path, ipsw_fs::StreamedPayload::Bytes(b"hello-stream"))
            .unwrap();
        sw.write_streamed_payload("var", ipsw_fs::StreamedPayload::Symlink("private/var"))
            .unwrap();
        sw.pack_local_dir(&local_overlay).unwrap();
        let (total_entries, total_bytes) = sw.finish().unwrap();

        assert_eq!(total_entries, 3);
        assert!(total_bytes > 20);
        let shards = emitted.borrow();
        assert_eq!(shards.len(), 1);
        assert!(shards[0].1.is_file());
        let manifest_text = fs::read_to_string(sysroot.join(ROOTFS_MANIFEST_FILE)).unwrap();
        assert!(manifest_text.contains(&long_path));
        assert!(manifest_text.contains("sbin/launchd"));
        assert!(manifest_text.contains("var"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn streaming_tar_shard_writer_skips_cross_volume_dir_file_conflicts_and_cryptex_self_symlinks() {
        assert_eq!(
            ipsw_fs::normalize_cryptex_symlink_target(
                "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
                "/System/Cryptexes/OS/System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
            ),
            None
        );
        assert_eq!(
            ipsw_fs::normalize_cryptex_symlink_target(
                "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
                "../../../../System/Cryptexes/OS/System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
            ),
            None
        );
        assert_eq!(
            ipsw_fs::normalize_cryptex_symlink_target(
                "System/Library/Foo",
                "/System/Cryptexes/OS/System/Library/Bar",
            )
            .as_deref(),
            Some("/System/Library/Bar")
        );
        assert_eq!(
            ipsw_fs::normalize_cryptex_symlink_target("var", "private/var").as_deref(),
            Some("private/var")
        );

        let base = std::env::temp_dir().join(format!(
            "hm_stream_conflict_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let sysroot = base.join("sysroot");
        let shards_dir = base.join("shards");
        let unpack_dir = base.join("unpacked");
        let local_overlay = base.join("local");
        fs::create_dir_all(&unpack_dir).unwrap();
        fs::create_dir_all(local_overlay.join("var/db")).unwrap();
        fs::write(local_overlay.join("var/db/bad.txt"), b"should-skip").unwrap();
        fs::create_dir_all(
            local_overlay.join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle"),
        )
        .unwrap();
        fs::write(
            local_overlay
                .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Info.plist"),
            b"<plist/>",
        )
        .unwrap();

        let emitted = std::rc::Rc::new(std::cell::RefCell::new(Vec::<PathBuf>::new()));
        let emitted_cb = emitted.clone();
        let mut sw = StreamingTarShardWriter::new(
            &sysroot,
            &shards_dir,
            16 * 1024 * 1024,
            Box::new(move |_idx, path, _entries, _bytes| {
                emitted_cb.borrow_mut().push(path);
                Ok(())
            }),
        )
        .unwrap();

        sw.write_streamed_payload(
            "System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Data.bin",
            ipsw_fs::StreamedPayload::Bytes(b"real-cryptex-data"),
        )
        .unwrap();
        sw.write_streamed_payload(
            "System/Library/Accounts/DataclassOwners/Bookmarks.bundle",
            ipsw_fs::StreamedPayload::Symlink("/some/other/target"),
        )
        .unwrap();
        sw.write_streamed_payload("var", ipsw_fs::StreamedPayload::Symlink("private/var"))
            .unwrap();
        sw.write_streamed_payload(
            "var/sub/conflict.txt",
            ipsw_fs::StreamedPayload::Bytes(b"x"),
        )
        .unwrap();
        sw.pack_local_dir(&local_overlay).unwrap();
        let skipped = sw.skipped_conflicts;
        let _ = sw.finish().unwrap();
        assert!(skipped >= 3, "expected at least 3 skipped conflicts, got {skipped}");

        for shard in emitted.borrow().iter() {
            let status = std::process::Command::new("tar")
                .args(["-xmof"])
                .arg(shard)
                .arg("-C")
                .arg(&unpack_dir)
                .output()
                .expect("spawn tar");
            assert!(
                status.status.success(),
                "tar -xmof failed on {}: stdout={} stderr={}",
                shard.display(),
                String::from_utf8_lossy(&status.stdout),
                String::from_utf8_lossy(&status.stderr)
            );
        }
        assert!(unpack_dir
            .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Data.bin")
            .is_file());
        assert!(unpack_dir
            .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle/Info.plist")
            .is_file());
        assert!(unpack_dir.join("var").is_file());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    #[ignore = "requires local 11.2 GB iOS 27 IPSW at ~/.harmonios-installer/downloads/iPhone14,8_27.0_24A437_Restore.ipsw"]
    fn real_ipsw_streaming_tar_shards_unpack_cleanly_with_zero_conflicts() {
        let home = std::env::var("HOME").unwrap_or_default();
        let ipsw = PathBuf::from(&home)
            .join(".harmonios-installer/downloads/iPhone14,8_27.0_24A437_Restore.ipsw");
        assert!(ipsw.is_file(), "missing real IPSW at {}", ipsw.display());

        let base =
            std::env::temp_dir().join(format!("hm_real_ipsw_stream_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let sysroot = base.join("sysroot");
        let shards_dir = base.join("shards");
        let local_root = base.join("local_ios_root");
        let unpack_dir = base.join("unpacked_ios_root");
        let work_dir = base.join("work");
        let fcs_cache = PathBuf::from(&home).join(".harmonios-installer/fcs_keys");
        fs::create_dir_all(&sysroot).unwrap();
        fs::create_dir_all(&shards_dir).unwrap();
        fs::create_dir_all(&local_root).unwrap();
        fs::create_dir_all(&unpack_dir).unwrap();
        fs::create_dir_all(&work_dir).unwrap();
        let spill_path = work_dir.join(".spill.tmp");

        let t0 = std::time::Instant::now();
        let summary = ipsw_fs::inspect_ipsw(&ipsw).unwrap();
        let sys_member = summary.system_os_member.as_deref().unwrap();
        let rf_member = summary.rootfs_member.as_deref().unwrap();

        let unpack_dir_cb = unpack_dir.clone();
        let shard_count = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let shard_count_cb = shard_count.clone();
        let mut sw = StreamingTarShardWriter::new(
            &sysroot,
            &shards_dir,
            128 * 1024 * 1024,
            Box::new(move |idx, shard_path, entries, bytes| {
                let out = std::process::Command::new("tar")
                    .args(["-xmof"])
                    .arg(&shard_path)
                    .arg("-C")
                    .arg(&unpack_dir_cb)
                    .output()
                    .map_err(|e| format!("spawn tar: {e}"))?;
                let _ = fs::remove_file(&shard_path);
                if !out.status.success() {
                    return Err(format!(
                        "shard #{idx} ({entries} entries, {bytes} B) tar -xmof FAILED: {}",
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
                shard_count_cb.set(shard_count_cb.get() + 1);
                Ok(())
            }),
        )
        .unwrap();

        let (mut sys_reader, _) = ipsw_fs::ApfsReader::open_ipsw_member(
            &ipsw,
            sys_member,
            &fcs_cache,
            &work_dir,
            |_, _| {},
        )
        .unwrap();
        for vol_idx in 0..sys_reader.volumes().len() {
            sys_reader
                .extract_volume_streaming(
                    vol_idx,
                    &local_root,
                    &spill_path,
                    true,
                    should_skip_rootfs_entry,
                    max_bytes_for_rootfs_entry,
                    needs_local_ios_root_stage,
                    |rel, payload| sw.write_streamed_payload(rel, payload),
                    |_| {},
                )
                .unwrap();
        }
        drop(sys_reader);

        let t_rf = std::time::Instant::now();
        let (mut rf_reader, _) = ipsw_fs::ApfsReader::open_ipsw_member(
            &ipsw,
            rf_member,
            &fcs_cache,
            &work_dir,
            |_, _| {},
        )
        .unwrap();
        let mut rf_bytes = 0u64;
        for vol_idx in 0..rf_reader.volumes().len() {
            let st = rf_reader
                .extract_volume_streaming(
                    vol_idx,
                    &local_root,
                    &spill_path,
                    true,
                    should_skip_rootfs_entry,
                    max_bytes_for_rootfs_entry,
                    needs_local_ios_root_stage,
                    |rel, payload| sw.write_streamed_payload(rel, payload),
                    |_| {},
                )
                .unwrap();
            rf_bytes += st.bytes;
        }
        drop(rf_reader);
        let rf_secs = t_rf.elapsed().as_secs_f64();

        sw.pack_local_dir(&local_root).unwrap();
        let skipped_conflicts = sw.skipped_conflicts;
        let (total_entries, total_bytes) = sw.finish().unwrap();
        let total_secs = t0.elapsed().as_secs_f64();
        eprintln!(
            "REAL IPSW STREAM TEST OK: shards={}, entries={}, bytes={:.1} MB, conflicts_skipped={}, rootfs_rate={:.1} MB/s ({:.1}s), total={:.1}s",
            shard_count.get(),
            total_entries,
            total_bytes as f64 / (1024.0 * 1024.0),
            skipped_conflicts,
            (rf_bytes as f64 / (1024.0 * 1024.0)) / rf_secs.max(0.1),
            rf_secs,
            total_secs
        );

        assert!(
            unpack_dir
                .join("System/Library/Accounts/DataclassOwners/Bookmarks.bundle")
                .is_dir(),
            "Bookmarks.bundle must remain a real directory"
        );
        for app in [
            "Applications/Preferences.app/Info.plist",
            "Applications/Calculator.app/Info.plist",
            "Applications/AppStore.app/Info.plist",
            "Applications/Weather.app/Info.plist",
            "Applications/MobileNotes.app/Info.plist",
            "Applications/Photos.app/Info.plist",
            "Applications/EmojiPoster.app/Info.plist",
        ] {
            assert!(
                unpack_dir.join(app).is_file(),
                "expected system app missing after streaming unpack: {app}"
            );
        }
        let _ = fs::remove_dir_all(&base);
    }

    fn make_minimal_arm64_mh_bundle() -> Vec<u8> {
        let mut buf = vec![0u8; 0x4000];
        // Mach-O 64-bit header: MH_MAGIC_64, CPU_TYPE_ARM64, subtype=0, MH_BUNDLE=8, ncmds=1, sizeofcmds=152
        buf[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        buf[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        buf[8..12].copy_from_slice(&0u32.to_le_bytes());
        buf[12..16].copy_from_slice(&8u32.to_le_bytes()); // MH_BUNDLE
        buf[16..20].copy_from_slice(&1u32.to_le_bytes()); // ncmds
        buf[20..24].copy_from_slice(&152u32.to_le_bytes()); // sizeofcmds = 72 + 80
        buf[24..28].copy_from_slice(&0x0020_0085u32.to_le_bytes()); // flags
        // LC_SEGMENT_64 (0x19), cmdsize = 152
        let seg = 32;
        buf[seg..seg + 4].copy_from_slice(&0x19u32.to_le_bytes());
        buf[seg + 4..seg + 8].copy_from_slice(&152u32.to_le_bytes());
        buf[seg + 8..seg + 14].copy_from_slice(b"__TEXT");
        buf[seg + 24..seg + 32].copy_from_slice(&0u64.to_le_bytes()); // vmaddr
        buf[seg + 32..seg + 40].copy_from_slice(&0x4000u64.to_le_bytes()); // vmsize
        buf[seg + 40..seg + 48].copy_from_slice(&0u64.to_le_bytes()); // fileoff
        buf[seg + 48..seg + 56].copy_from_slice(&0x4000u64.to_le_bytes()); // filesize
        buf[seg + 56..seg + 60].copy_from_slice(&5u32.to_le_bytes()); // maxprot = RX
        buf[seg + 60..seg + 64].copy_from_slice(&5u32.to_le_bytes()); // initprot = RX
        buf[seg + 64..seg + 68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
        // section_64 (__text)
        let sec = seg + 72;
        buf[sec..sec + 6].copy_from_slice(b"__text");
        buf[sec + 16..sec + 22].copy_from_slice(b"__TEXT");
        buf[sec + 32..sec + 40].copy_from_slice(&0x1000u64.to_le_bytes()); // addr
        buf[sec + 40..sec + 48].copy_from_slice(&4u64.to_le_bytes()); // size
        buf[sec + 48..sec + 52].copy_from_slice(&0x1000u32.to_le_bytes()); // offset
        buf[sec + 52..sec + 56].copy_from_slice(&2u32.to_le_bytes()); // align
        buf[sec + 64..sec + 68].copy_from_slice(&0x8000_0400u32.to_le_bytes()); // S_ATTR_PURE_INSTRUCTIONS
        // Single `ret` instruction at 0x1000
        buf[0x1000..0x1004].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
        buf
    }

    #[test]
    fn framework_scan_covers_embedded_versioned_and_arbitrary_binaries() {
        let base = std::env::temp_dir().join(format!("hm_ntk_xpc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let mut expected = BTreeSet::new();
        let binary = make_minimal_arm64_mh_bundle();
        for rel in [
            "System/Library/PrivateFrameworks/New.framework/XPCServices/Make.xpc/Make",
            "Applications/A.app/Frameworks/Outer.framework/Frameworks/Inner.framework/Inner",
            "System/Cryptexes/OS/a/b/c/d/e/f/F.framework/Versions/A/F",
            "Library/More.framework/PlugIns/Extension.appex/Extension",
        ] {
            assert!(needs_local_ios_root_stage(rel, rel.rsplit('/').next().unwrap()));
            let exe = base.join(rel);
            fs::create_dir_all(exe.parent().unwrap()).unwrap();
            fs::write(exe, &binary).unwrap();
            expected.insert(format!("/{rel}"));
        }
        let rel = "Library/More.framework/Support/odd.name";
        assert!(stage_framework_binary(&base, rel, &ipsw_fs::StreamedPayload::Bytes(&binary)).unwrap());
        expected.insert(format!("/{rel}"));
        assert!(!stage_framework_binary(&base, "Library/More.framework/Assets.car",
            &ipsw_fs::StreamedPayload::Bytes(b"resource")).unwrap());
        #[cfg(unix)]
        std::os::unix::fs::symlink(&base, base.join("Library/More.framework/loop")).unwrap();
        let mut seen = BTreeSet::new();
        let mut extracted = Vec::new();
        collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();
        collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();
        fs::remove_dir_all(&base).unwrap();
        assert_eq!(seen, expected);
        assert_eq!(extracted.len(), expected.len());
    }

    #[test]
    fn collect_system_preference_bundles_discovers_nested_and_compiles_mh_bundle() {
        let base = std::env::temp_dir().join(format!(
            "hm_pref_bundles_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let bundle_bytes = make_minimal_arm64_mh_bundle();

        let about_dir = base.join("System/Library/PreferenceBundles/AboutSettings.bundle");
        let mail_dir = base.join("System/Library/PreferenceBundles/AccountSettings/MailSettings.bundle");
        let non_macho_dir = base.join("System/Library/PreferenceBundles/ResourcesOnly.bundle");
        fs::create_dir_all(&about_dir).unwrap();
        fs::create_dir_all(&mail_dir).unwrap();
        fs::create_dir_all(&non_macho_dir).unwrap();

        fs::write(about_dir.join("AboutSettings"), &bundle_bytes).unwrap();
        fs::write(
            mail_dir.join("Info.plist"),
            b"<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict><key>CFBundleExecutable</key><string>MailSettingsCustom</string></dict></plist>",
        )
        .unwrap();
        fs::write(mail_dir.join("MailSettingsCustom"), &bundle_bytes).unwrap();
        fs::write(non_macho_dir.join("ResourcesOnly"), b"not a macho").unwrap();

        let mut seen = BTreeSet::new();
        let mut extracted = Vec::new();
        collect_system_extension_execs(&base, &mut seen, &mut extracted).unwrap();

        let guest_paths: Vec<&str> = extracted.iter().map(|(g, _)| g.as_str()).collect();
        assert_eq!(
            guest_paths,
            vec![
                "/System/Library/PreferenceBundles/AboutSettings.bundle/AboutSettings",
                "/System/Library/PreferenceBundles/AccountSettings/MailSettings.bundle/MailSettingsCustom",
            ]
        );

        let ctx = macho::PreloadedArm64eCacheContext {
            cache_uuid_hex: "00000000000000000000000000000000".to_string(),
            objc_cache_uuid: [0u8; 16],
            objc_runtime_symbols: Vec::new(),
            scene_idle_ranges: Vec::new(),
            swift_abi_auth_sites: Vec::new(),
        };
        let (elf_bytes, norm_macho, info) = macho::build_arm64e_system_target_elf_bytes(
            &extracted[0].1,
            &ctx,
            "libhm_sys_aboutsettings.so",
            Vec::new(),
        )
        .expect("MH_BUNDLE should compile cleanly into AOT ELF");
        assert_eq!(&elf_bytes[0..4], b"\x7fELF");
        assert_eq!(norm_macho.len(), bundle_bytes.len());
        assert_eq!(info["entryOffset"], 0);
        assert_eq!(info["entryWitnessInstalled"], false);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn selective_rootfs_prefix_filter_prunes_unrelated_and_preserves_virtual_mounts() {
        let prefixes = normalize_selected_rootfs_prefixes(&[
            "/System/Library/Fonts/".to_string(),
            "System/Library/Fonts/Core".to_string(),
            "Applications/MobileCal.app".to_string(),
        ]);
        assert_eq!(
            prefixes,
            vec![
                "Applications/MobileCal.app".to_string(),
                "System/Library/Fonts".to_string(),
            ]
        );

        // Selected files and subdirectories are kept
        assert!(!should_skip_for_selected_prefixes(
            "System/Library/Fonts/CoreUI/PingFangUI.ttc",
            "PingFangUI.ttc",
            false,
            &prefixes
        ));
        assert!(!should_skip_for_selected_prefixes(
            "Applications/MobileCal.app/Info.plist",
            "Info.plist",
            false,
            &prefixes
        ));

        // Ancestor directories of selected prefixes stay traversable
        assert!(!should_skip_for_selected_prefixes(
            "System", "System", true, &prefixes
        ));
        assert!(!should_skip_for_selected_prefixes(
            "System/Library",
            "Library",
            true,
            &prefixes
        ));
        assert!(!should_skip_for_selected_prefixes(
            "Applications",
            "Applications",
            true,
            &prefixes
        ));

        // Virtual mount ancestors (`private/var` for staged_system_apps -> Applications,
        // `System/Cryptexes` for Cryptexes/OS -> `/`) stay traversable
        assert!(!should_skip_for_selected_prefixes(
            "private", "private", true, &prefixes
        ));
        assert!(!should_skip_for_selected_prefixes(
            "private/var",
            "var",
            true,
            &prefixes
        ));
        assert!(!should_skip_for_selected_prefixes(
            "System/Cryptexes",
            "Cryptexes",
            true,
            &prefixes
        ));

        // Unrelated directories and files are pruned
        assert!(should_skip_for_selected_prefixes(
            "System/Library/Frameworks",
            "Frameworks",
            true,
            &prefixes
        ));
        assert!(should_skip_for_selected_prefixes(
            "usr/lib/libSystem.B.dylib",
            "libSystem.B.dylib",
            false,
            &prefixes
        ));
        assert!(should_skip_for_selected_prefixes(
            "Applications/MobileSafari.app",
            "MobileSafari.app",
            true,
            &prefixes
        ));

        // Structural dyld cache exclude still applies even if `System/Library` is selected
        let lib_sel = normalize_selected_rootfs_prefixes(&["System/Library".to_string()]);
        assert!(should_skip_for_selected_prefixes(
            "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
            "dyld_shared_cache_arm64e",
            false,
            &lib_sel
        ));
    }
}
