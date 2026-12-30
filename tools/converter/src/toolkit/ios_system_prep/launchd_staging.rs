use super::super::{ipsw_fs, pacstrip, Result};
use super::config::{
    is_watchos_root, EXTRA_BOOT_DAEMON_PATHS, LAUNCHD_CORE_KEEP_LABELS,
    LAUNCHD_DISABLED_LABELS, LAUNCHD_EAGER_LABELS, LAUNCHD_PRUNE_VERSION,
    LAUNCHD_REENABLED_LABELS, PRUNED_POSTER_APPS, WATCH_DISABLED_LABELS,
    WATCH_KEEP_LABELS, WATCH_OWN_LABELS,
};
use super::patches_registry::{write_synthetic_apfs_disk, write_xml_plist};
use harmonios_format::iokit_registry::TvGuest;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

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

pub(super) fn stage_system_apps(ios_root: &Path) -> Result<()> {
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

pub(super) fn mark_migrated(ios_root: &Path, var_dir: &Path) -> Result<()> {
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

pub(super) fn write_disabled_daemons(launchd_db_dir: &Path, is_watch: bool) -> Result<()> {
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

pub(super) fn job_program_path(job: &plist::Dictionary) -> Option<String> {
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

pub(super) fn pac_strip_macho_in_place(path: &Path) {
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

pub(super) fn pac_strip_simulator_standalone_plugins(ios_root: &Path) {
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

pub(super) fn copy_dir_recursive_if_absent(src: &Path, dst: &Path) -> Result<()> {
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

pub(super) fn stage_and_collect_system_app_execs(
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

pub(super) fn collect_bundles_in_dir(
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

pub(super) fn collect_bundles_recursive(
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

pub(super) fn framework_file(rel: &str) -> bool {
    rel.contains(".framework/")
}

pub(super) fn macho_magic(bytes: &[u8]) -> bool {
    matches!(bytes.get(..4), Some([0xcf, 0xfa, 0xed, 0xfe] | [0xca, 0xfe, 0xba, 0xbe | 0xbf]))
}

pub(super) fn has_macho_header(path: &Path) -> Result<bool> {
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
pub(super) fn stage_framework_binary(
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
pub(super) fn collect_framework_execs(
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

pub(super) fn collect_system_extension_execs(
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
                        let keep_launch_events = !is_watch
                            && matches!(
                                label.as_str(),
                                "com.apple.weatherd" | "com.apple.osanalytics.osanalyticshelper"
                            );
                        if !keep_launch_events {
                            job.remove("LaunchEvents");
                        }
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

