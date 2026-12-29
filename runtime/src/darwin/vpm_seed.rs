//! RootFS boot preference seeding and LaunchServices / PosterBoard / Control Center
//! self-healing for simulator-mode iOS virtual process boot.

use std::io::Read;
use std::path::{Path, PathBuf};

/// Ensure a binary plist at `path` has `key = value` while preserving any other
/// existing keys. Only writes to disk when the value differs or the file is absent.
fn ensure_binary_plist_bool(path: &Path, key: &str, value: bool) {
    let mut dict = plist::Value::from_file(path)
        .ok()
        .and_then(plist::Value::into_dictionary)
        .unwrap_or_default();
    if dict.get(key).and_then(plist::Value::as_boolean) != Some(value) {
        dict.insert(key.into(), plist::Value::Boolean(value));
        let _ = plist::Value::Dictionary(dict).to_file_binary(path);
    }
}

/// Build the `com.apple.migration.plist` dictionary marking `build` as migrated
/// so SpringBoard/PosterBoard/backboardd/powerd skip DataMigrator waits.
fn build_migration_plist(build: &str) -> plist::Dictionary {
    let mut last_res = plist::Dictionary::new();
    last_res.insert("buildVersion".into(), plist::Value::String(build.into()));
    last_res.insert("success".into(), plist::Value::Boolean(true));

    let mut disp = plist::Dictionary::new();
    disp.insert(
        "EraseIsRapidReturnToService".into(),
        plist::Value::Boolean(false),
    );
    disp.insert("SyntheticDidUpgrade".into(), plist::Value::Boolean(false));
    disp.insert("buildVersion".into(), plist::Value::String(build.into()));

    let mut mig = plist::Dictionary::new();
    mig.insert(
        "DMLastMigrationResults".into(),
        plist::Value::Dictionary(last_res),
    );
    mig.insert(
        "DMUserDataDisposition".into(),
        plist::Value::Dictionary(disp),
    );
    mig.insert("LastSystemVersion".into(), plist::Value::String(build.into()));
    mig
}

/// Seed `com.apple.migration.plist` in both mobile and root Preferences if absent,
/// matching `SystemVersion.plist`'s `ProductBuildVersion` (default `"24A437"`).
fn seed_migration_plists(ios_root: &Path, mobile_prefs: &Path) {
    let root_prefs = ios_root.join("private/var/root/Library/Preferences");
    let _ = std::fs::create_dir_all(&root_prefs);
    let paths = [
        mobile_prefs.join("com.apple.migration.plist"),
        root_prefs.join("com.apple.migration.plist"),
    ];
    if paths.iter().all(|p| p.is_file()) {
        return;
    }
    let build = plist::Value::from_file(
        ios_root.join("System/Library/CoreServices/SystemVersion.plist"),
    )
    .ok()
    .and_then(|v| {
        v.as_dictionary()
            .and_then(|d| d.get("ProductBuildVersion"))
            .and_then(plist::Value::as_string)
            .map(str::to_string)
    })
    .unwrap_or_else(|| "24A437".into());
    let mig = plist::Value::Dictionary(build_migration_plist(&build));
    for migration_path in paths {
        if !migration_path.is_file() {
            let _ = mig.to_file_binary(&migration_path);
        }
    }
}

/// Stream a file in 64 KiB chunks and check whether all ASCII `needles` appear
/// case-insensitively in a single pass, exiting early as soon as every needle
/// has been matched. Handles needles split across chunk boundaries via overlap.
fn file_contains_all_ascii_icase(path: &Path, needles: &[&[u8]]) -> bool {
    if needles.is_empty() {
        return true;
    }
    debug_assert!(needles.len() <= 8);
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let max_len = needles.iter().map(|n| n.len()).max().unwrap_or(0);
    if max_len == 0 {
        return true;
    }

    let mut remaining: u8 = (1u8 << needles.len()) - 1;
    let mut first_byte_bits = [0u8; 256];
    for (idx, needle) in needles.iter().enumerate() {
        if let Some(&first) = needle.first() {
            let bit = 1u8 << idx;
            first_byte_bits[first.to_ascii_lowercase() as usize] |= bit;
            first_byte_bits[first.to_ascii_uppercase() as usize] |= bit;
        } else {
            remaining &= !(1u8 << idx);
        }
    }
    if remaining == 0 {
        return true;
    }

    const CHUNK_SIZE: usize = 64 * 1024;
    let overlap = max_len.saturating_sub(1);
    let mut buf = vec![0u8; overlap + CHUNK_SIZE];
    let mut valid = 0usize;

    loop {
        let n = match file.read(&mut buf[valid..]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return false,
        };
        let total = valid + n;
        let window = &buf[..total];
        for i in 0..total {
            let candidates = first_byte_bits[window[i] as usize] & remaining;
            if candidates != 0 {
                for (idx, needle) in needles.iter().enumerate() {
                    let bit = 1u8 << idx;
                    if (candidates & bit) != 0
                        && i + needle.len() <= total
                        && window[i..i + needle.len()].eq_ignore_ascii_case(needle)
                    {
                        remaining &= !bit;
                        if remaining == 0 {
                            return true;
                        }
                    }
                }
            }
        }
        if overlap > 0 && total > overlap {
            buf.copy_within(total - overlap..total, 0);
            valid = overlap;
        } else {
            valid = total;
        }
    }
    remaining == 0
}

/// Magic header for Harmonios host-bind virtual symlinks (`kHmHostLinkMagic` in
/// `native/platform/guest_files.cpp`). Works on HarmonyOS where `symlink(2)`
/// returns `EPERM`, and is presented transparently as a directory/file by the
/// simulator VFS (`ResolveSimPathRoot` / `getdirentries`).
const HM_HOST_LINK_MAGIC: &[u8] = b"\x7fHMHOSTLINK\n";

/// Compute a deterministic RFC 4122 v5-style uppercase UUID from `bundle_id`
/// so a given user app always maps to the same Bundle & Data container UUIDs
/// across simulator reboots.
fn deterministic_bundle_uuid(bundle_id: &str) -> String {
    fn fnv1a_64(seed: u64, data: &[u8]) -> u64 {
        let mut h = seed;
        for &b in data {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }
    let hi = fnv1a_64(0xcbf2_9ce4_8422_2325, bundle_id.as_bytes());
    let mut lo_input = Vec::with_capacity(bundle_id.len() + 18);
    lo_input.extend_from_slice(b"harmonios.mcm.v1:");
    lo_input.extend_from_slice(bundle_id.as_bytes());
    let lo = fnv1a_64(0x8422_2325_cbf2_9ce4, &lo_input);

    let mut bytes = [0u8; 16];
    bytes[0..8].copy_from_slice(&hi.to_be_bytes());
    bytes[8..16].copy_from_slice(&lo.to_be_bytes());
    // RFC 4122 version 5 + variant 1
    bytes[6] = (bytes[6] & 0x0f) | 0x50;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// Build an iOS 27 MobileContainerManager `.com.apple.mobile_container_manager.metadata.plist`
/// dictionary for a Bundle (`content_class = 1`) or Data (`content_class = 2`) container.
fn build_mcm_metadata_plist(content_class: i64, bundle_id: &str, uuid: &str) -> plist::Dictionary {
    let mut info = plist::Dictionary::new();
    if content_class == 2 {
        info.insert(
            "com.apple.MobileInstallation.ContentProtectionClass".into(),
            plist::Value::Integer((-1i64).into()),
        );
    }

    let mut ownership = plist::Dictionary::new();
    ownership.insert("gid".into(), plist::Value::Integer(501.into()));
    ownership.insert("mode".into(), plist::Value::String("u+rwx,g+rx,o+rx".into()));
    ownership.insert("uid".into(), plist::Value::Integer(501.into()));
    ownership.insert("version".into(), plist::Value::Integer(1.into()));

    let mut user_identity = plist::Dictionary::new();
    user_identity.insert(
        "personaUniqueString".into(),
        plist::Value::String("FEEDEEEE-DDDD-CCCC-BBBB-0000000001F5".into()),
    );
    user_identity.insert("posixGID".into(), plist::Value::Integer(501.into()));
    user_identity.insert("posixUID".into(), plist::Value::Integer(501.into()));
    user_identity.insert("type".into(), plist::Value::Integer(0.into()));
    user_identity.insert("version".into(), plist::Value::String("2".into()));

    let creator = if content_class == 1 {
        "com.apple.installd"
    } else {
        "com.apple.lsd"
    };

    let mut dict = plist::Dictionary::new();
    dict.insert(
        "MCMMetadataActiveDPClass".into(),
        plist::Value::Integer((-1i64).into()),
    );
    dict.insert(
        "MCMMetadataContentClass".into(),
        plist::Value::Integer(content_class.into()),
    );
    dict.insert("MCMMetadataCreator".into(), plist::Value::String(creator.into()));
    dict.insert(
        "MCMMetadataIdentifier".into(),
        plist::Value::String(bundle_id.into()),
    );
    dict.insert("MCMMetadataInfo".into(), plist::Value::Dictionary(info));
    dict.insert(
        "MCMMetadataOwnership".into(),
        plist::Value::Dictionary(ownership),
    );
    dict.insert(
        "MCMMetadataSchemaVersion".into(),
        plist::Value::Integer(1.into()),
    );
    dict.insert("MCMMetadataUUID".into(), plist::Value::String(uuid.into()));
    dict.insert(
        "MCMMetadataUserIdentity".into(),
        plist::Value::Dictionary(user_identity),
    );
    dict.insert("MCMMetadataVersion".into(), plist::Value::Integer(9.into()));
    dict
}

fn ensure_mcm_metadata_plist(path: &Path, content_class: i64, bundle_id: &str, uuid: &str) {
    let matches_existing = plist::Value::from_file(path)
        .ok()
        .and_then(plist::Value::into_dictionary)
        .is_some_and(|d| {
            d.get("MCMMetadataContentClass")
                .and_then(plist::Value::as_signed_integer)
                == Some(content_class)
                && d.get("MCMMetadataIdentifier")
                    .and_then(plist::Value::as_string)
                    == Some(bundle_id)
                && d.get("MCMMetadataUUID").and_then(plist::Value::as_string) == Some(uuid)
        });
    if !matches_existing {
        let dict = build_mcm_metadata_plist(content_class, bundle_id, uuid);
        let _ = plist::Value::Dictionary(dict).to_file_binary(path);
    }
}

fn read_host_bind_target(path: &Path) -> Option<String> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() {
        return std::fs::read_link(path)
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
    }
    if !meta.file_type().is_file() || meta.len() < HM_HOST_LINK_MAGIC.len() as u64 || meta.len() > 2048 {
        return None;
    }
    let bytes = std::fs::read(path).ok()?;
    let target = bytes.strip_prefix(HM_HOST_LINK_MAGIC)?;
    std::str::from_utf8(target).ok().map(str::to_string)
}

fn write_host_bind_link(link_path: &Path, target: &str) {
    let mut payload = Vec::with_capacity(HM_HOST_LINK_MAGIC.len() + target.len());
    payload.extend_from_slice(HM_HOST_LINK_MAGIC);
    payload.extend_from_slice(target.as_bytes());
    if std::fs::read(link_path).ok().as_deref() == Some(payload.as_slice()) {
        return;
    }
    let _ = std::fs::remove_file(link_path);
    let _ = std::fs::write(link_path, &payload);
}

struct DiscoveredGuestApp {
    bundle_id: String,
    app_name: String,
    host_app_path: String,
}

/// Discover installed user guest HAP `.app` bundles under `<ios_root>/../../haps/guest_*/files/apps/*.app`,
/// stage them into `private/var/containers/Bundle/Application/<UUID>/<AppName>.app` via zero-copy
/// `HMHOSTLINK` host-bind entries with iOS 27 MobileContainerManager metadata plists, ensure matching
/// `private/var/mobile/Containers/Data/Application/<UUID>` directories exist, and clean up stale
/// containers for uninstalled guest HAPs.
///
/// Returns `true` when the installed guest app set changed relative to `private/var/.guest_apps_stamp`,
/// signalling `heal_stale_launchservices_csstore` to invalidate LaunchServices `.csstore` caches.
fn sync_installed_guest_apps(ios_root: &Path, var_dir: &Path) -> bool {
    let mut discovered: Vec<DiscoveredGuestApp> = Vec::new();
    if let Some(haps_dir) = ios_root.parent().and_then(Path::parent).map(|p| p.join("haps")) {
        if let Ok(hap_entries) = std::fs::read_dir(&haps_dir) {
            for hap_entry in hap_entries.flatten() {
                let mod_name = hap_entry.file_name();
                let Some(mod_str) = mod_name.to_str() else {
                    continue;
                };
                if !mod_str.starts_with("guest_") || !hap_entry.path().is_dir() {
                    continue;
                }
                let apps_dir = hap_entry.path().join("files/apps");
                let Ok(app_entries) = std::fs::read_dir(&apps_dir) else {
                    continue;
                };
                for app_entry in app_entries.flatten() {
                    let app_name_os = app_entry.file_name();
                    let Some(app_name) = app_name_os.to_str() else {
                        continue;
                    };
                    if app_name.starts_with('.')
                        || !app_name.ends_with(".app")
                        || app_name == "HarmoniosHome.app"
                    {
                        continue;
                    }
                    let app_path = app_entry.path();
                    if !app_path.is_dir() {
                        continue;
                    }
                    let info_plist = app_path.join("Info.plist");
                    let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_file(&info_plist) else {
                        continue;
                    };
                    let Some(bundle_id) = dict
                        .get("CFBundleIdentifier")
                        .and_then(plist::Value::as_string)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                    else {
                        continue;
                    };
                    let Some(executable) = dict
                        .get("CFBundleExecutable")
                        .and_then(plist::Value::as_string)
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    if std::fs::symlink_metadata(app_path.join(executable)).is_err() {
                        continue;
                    }
                    discovered.push(DiscoveredGuestApp {
                        bundle_id,
                        app_name: app_name.to_string(),
                        host_app_path: app_path.to_string_lossy().into_owned(),
                    });
                }
            }
        }
    }

    discovered.sort_by(|a, b| {
        a.bundle_id
            .cmp(&b.bundle_id)
            .then_with(|| a.host_app_path.cmp(&b.host_app_path))
    });
    // Keep the deterministic latest entry when duplicate guest HAPs share a bundle ID.
    let mut deduped: Vec<DiscoveredGuestApp> = Vec::with_capacity(discovered.len());
    for app in discovered {
        if deduped
            .last()
            .is_some_and(|prev| prev.bundle_id == app.bundle_id)
        {
            *deduped.last_mut().unwrap() = app;
        } else {
            deduped.push(app);
        }
    }

    let bundle_apps_root = var_dir.join("containers/Bundle/Application");
    let data_apps_root = var_dir.join("mobile/Containers/Data/Application");
    let mut active_uuids = std::collections::HashSet::with_capacity(deduped.len());

    for app in &deduped {
        let uuid = deterministic_bundle_uuid(&app.bundle_id);
        active_uuids.insert(uuid.clone());

        let bundle_container = bundle_apps_root.join(&uuid);
        if std::fs::create_dir_all(&bundle_container).is_ok() {
            // Remove any stale `.app` host-bind inside this UUID container if the
            // bundle directory name changed.
            if let Ok(entries) = std::fs::read_dir(&bundle_container) {
                for entry in entries.flatten() {
                    let fname = entry.file_name();
                    let Some(name_str) = fname.to_str() else {
                        continue;
                    };
                    if name_str.ends_with(".app")
                        && name_str != app.app_name
                        && read_host_bind_target(&entry.path()).is_some()
                    {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
            write_host_bind_link(&bundle_container.join(&app.app_name), &app.host_app_path);
            ensure_mcm_metadata_plist(
                &bundle_container.join(".com.apple.mobile_container_manager.metadata.plist"),
                1,
                &app.bundle_id,
                &uuid,
            );
        }

        let data_container = data_apps_root.join(&uuid);
        for sub in ["Documents", "Library/Caches", "Library/Preferences", "tmp"] {
            let _ = std::fs::create_dir_all(data_container.join(sub));
        }
        ensure_mcm_metadata_plist(
            &data_container.join(".com.apple.mobile_container_manager.metadata.plist"),
            2,
            &app.bundle_id,
            &uuid,
        );
    }

    // Remove stale guest-app Bundle containers whose guest HAP was uninstalled.
    // Only remove containers that hold a host-bind/symlink `.app` staged by us.
    if let Ok(entries) = std::fs::read_dir(&bundle_apps_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(dir_name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if active_uuids.contains(&dir_name) {
                continue;
            }
            let has_staged_guest_link = std::fs::read_dir(&path)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .any(|child| {
                    child
                        .file_name()
                        .to_str()
                        .is_some_and(|n| n.ends_with(".app"))
                        && read_host_bind_target(&child.path()).is_some()
                });
            if has_staged_guest_link {
                let _ = std::fs::remove_dir_all(&path);
            }
        }
    }

    // Remove legacy `/Applications/<AppName>.app` host-binds pointing into `haps/guest_*`
    // so LaunchServices registers user apps strictly under `/private/var/containers/Bundle/Application/`.
    let sys_apps_dir = ios_root.join("Applications");
    if let Ok(entries) = std::fs::read_dir(&sys_apps_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Some(target) = read_host_bind_target(&path) {
                if target.contains("/haps/guest_") {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }

    let mut new_stamp = String::new();
    for app in &deduped {
        new_stamp.push_str(&app.bundle_id);
        new_stamp.push('\t');
        new_stamp.push_str(&app.host_app_path);
        new_stamp.push('\n');
    }
    let stamp_path = var_dir.join(".guest_apps_stamp");
    let old_stamp = std::fs::read_to_string(&stamp_path).unwrap_or_default();
    if new_stamp != old_stamp {
        let _ = std::fs::write(&stamp_path, &new_stamp);
        return true;
    }
    false
}

fn is_watchos_root(ios_root: &Path) -> bool {
    let sv_path = ios_root.join("System/Library/CoreServices/SystemVersion.plist");
    plist::Value::from_file(&sv_path)
        .ok()
        .and_then(|v| v.into_dictionary())
        .and_then(|d| d.get("ProductName").and_then(plist::Value::as_string).map(|s| s == "Watch OS"))
        .unwrap_or(false)
}

/// Heal stale/empty LaunchServices `.csstore` databases created before
/// `installd` + `containermanagerd` (or ExtensionKit wallpaper `.appex`
/// bundles) were present, or when installed user guest apps changed.
fn heal_stale_launchservices_csstore(
    var_dir: &Path,
    has_poster_appex_on_disk: bool,
    has_collections_poster: bool,
    is_watchos: bool,
    force_rebuild: bool,
) {
    let mut candidate_cache_dirs: Vec<PathBuf> = vec![
        var_dir.join("mobile/Library/Caches"),
        var_dir.join("db/lsd"),
    ];
    for container_root in [
        var_dir.join("mobile/Containers/Data/InternalDaemon"),
        var_dir.join("containers/Data/System"),
        var_dir.join("containers/Data/InternalDaemon"),
    ] {
        if let Ok(entries) = std::fs::read_dir(&container_root) {
            for entry in entries.flatten() {
                candidate_cache_dirs.push(entry.path().join("Library/Caches"));
            }
        }
    }

    let required_needles: &[&[u8]] = if let Some(guest) = crate::darwin::sysctl::tv_guest() {
        &[guest.launcher().as_bytes()]
    } else if is_watchos {
        &[b"com.apple.Carousel"]
    } else if !has_poster_appex_on_disk {
        &[b"com.apple.springboard"]
    } else if has_collections_poster {
        &[
            b"com.apple.springboard",
            b"com.apple.posterkit.provider",
            b"CollectionsPoster",
        ]
    } else {
        &[
            b"com.apple.springboard",
            b"com.apple.posterkit.provider",
            b"MercuryPosterExtension",
        ]
    };

    let mut stale_lsdb = force_rebuild;
    let mut csstore_paths = Vec::new();
    let mut backup_paths = Vec::new();
    for caches in &candidate_cache_dirs {
        let Ok(files) = std::fs::read_dir(caches) else {
            continue;
        };
        for file in files.flatten() {
            let p = file.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if fname.ends_with(".csstore.known_good") {
                backup_paths.push(p);
                continue;
            }
            if fname.ends_with(".csstore") {
                csstore_paths.push(p.clone());
                if !stale_lsdb
                    && fname.starts_with("com.apple.LaunchServices-")
                    && !file_contains_all_ascii_icase(&p, required_needles)
                {
                    stale_lsdb = true;
                }
            }
        }
    }
    if force_rebuild {
        for p in csstore_paths.iter().chain(backup_paths.iter()) {
            let _ = std::fs::remove_file(p);
        }
        let _ = std::fs::remove_file(
            var_dir.join("installd/Library/MobileInstallation/LastBuildInfo.plist"),
        );
    } else if stale_lsdb {
        for p in &csstore_paths {
            let _ = std::fs::remove_file(p);
        }
        let mut restored = false;
        for bp in &backup_paths {
            if let Some(name) = bp.file_name().and_then(|n| n.to_str()) {
                if let Some(orig_name) = name.strip_suffix(".known_good") {
                    if file_contains_all_ascii_icase(bp, required_needles) {
                        let target = bp.with_file_name(orig_name);
                        if std::fs::copy(bp, &target).is_ok() {
                            restored = true;
                        }
                    }
                }
            }
        }
        if !restored {
            let _ = std::fs::remove_file(
                var_dir.join("installd/Library/MobileInstallation/LastBuildInfo.plist"),
            );
        }
    } else {
        // Snapshot validated LaunchServices `.csstore` files so a mid-write
        // `aa force-stop` can restore instantaneously instead of triggering a
        // full ~120s lsd rebuild.
        for p in &csstore_paths {
            if let Some(fname) = p.file_name().and_then(|n| n.to_str()) {
                if fname.starts_with("com.apple.LaunchServices-") {
                    let backup = p.with_file_name(format!("{fname}.known_good"));
                    let src_len = std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
                    let dst_len = std::fs::metadata(&backup).map(|m| m.len()).unwrap_or(0);
                    if src_len > 0 && src_len != dst_len {
                        let _ = std::fs::copy(p, &backup);
                    }
                }
            }
        }
    }
}

/// Heal a broken/accumulated PosterBoard `PRBPosterExtensionDataStore`.
fn has_non_black_poster_home_snapshot(prb_store: &Path) -> bool {
    let Ok(ver_dirs) = std::fs::read_dir(prb_store) else {
        return false;
    };
    for ver in ver_dirs.flatten() {
        let switcher_idx = ver.path().join("PRPosterRoleLockScreen-switcher-index.json");
        if switcher_idx
            .metadata()
            .map(|m| m.len() > 256)
            .unwrap_or(false)
            && std::fs::read_to_string(&switcher_idx)
                .map(|s| s.contains("com.apple.MercuryPoster") && s.contains("Snapshot.pks"))
                .unwrap_or(false)
        {
            return true;
        }
        let ext_dir = ver.path().join("Extensions");
        let Ok(exts) = std::fs::read_dir(&ext_dir) else {
            continue;
        };
        for ext in exts.flatten() {
            let cfgs_dir = ext.path().join("configurations");
            let Ok(cfgs) = std::fs::read_dir(&cfgs_dir) else {
                continue;
            };
            for cfg in cfgs.flatten() {
                let versions_dir = cfg.path().join("versions");
                let Ok(vers) = std::fs::read_dir(&versions_dir) else {
                    continue;
                };
                for v in vers.flatten() {
                    let vpath = v.path();
                    let Ok(files) = std::fs::read_dir(&vpath) else {
                        continue;
                    };
                    let mut has_atx = false;
                    let mut has_nonzero_color = false;
                    let mut saw_meta = false;
                    for f in files.flatten() {
                        let fname = f.file_name().to_string_lossy().into_owned();
                        if fname.starts_with("RuntimeSnapshot-")
                            && (fname.ends_with("-home.atx") || fname.ends_with("-home.png"))
                        {
                            if f.metadata().map(|m| m.len() > 4096).unwrap_or(false) {
                                has_atx = true;
                            }
                        } else if fname.starts_with("RuntimeSnapshotColorStatisticsMetadata-")
                            && fname.ends_with("-home.plist")
                        {
                            saw_meta = true;
                            if let Ok(plist::Value::Dictionary(root)) = plist::Value::from_file(f.path()) {
                                if let Some(plist::Value::Array(objs)) = root.get("$objects") {
                                    for obj in objs {
                                        if let plist::Value::Dictionary(d) = obj {
                                            let contrast = d.get("averageContrast").and_then(plist::Value::as_real).unwrap_or(0.0);
                                            let sat = d.get("averageSaturation").and_then(plist::Value::as_real).unwrap_or(0.0);
                                            if contrast > 0.001 || sat > 0.001 {
                                                has_nonzero_color = true;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if has_atx && (!saw_meta || has_nonzero_color) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn heal_poster_extension_data_store(ios_root: &Path, var_dir: &Path, has_poster_appex_on_disk: bool) {
    let has_erofs = ios_root.join("rootfs.erofs").is_file();
    let has_exkit_service = has_erofs
        || [
            "System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice",
            "System/Cryptexes/OS/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice",
        ]
        .iter()
        .any(|rel| ios_root.join(rel).exists());
    if !has_poster_appex_on_disk || !has_exkit_service {
        return;
    }
    let prb_store = var_dir.join("mobile/Library/Application Support/PRBPosterExtensionDataStore");
    if !prb_store.is_dir() {
        return;
    }

    let wallpaper_enabled = std::fs::read_to_string(
        ios_root.join("System/Library/Caches/harmonios/features.json"),
    )
    .ok()
    .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    .and_then(|v| v.get("wallpaperEnabled").and_then(|b| b.as_bool()))
    .unwrap_or(false);

    let mut has_system_poster_ext = false;
    let mut has_committed_config = false;
    let mut has_sqlite_db = false;
    let mut mercury_config_count = 0usize;
    if let Ok(ver_dirs) = std::fs::read_dir(&prb_store) {
        for ver in ver_dirs.flatten() {
            let ver_path = ver.path();
            if let Ok(ver_entries) = std::fs::read_dir(&ver_path) {
                for entry in ver_entries.flatten() {
                    let name = entry.file_name();
                    let name_str = name.to_string_lossy();
                    if (name_str.contains(".sqlite") || name_str.ends_with(".db"))
                        && entry.metadata().map(|m| m.len() > 0).unwrap_or(false)
                    {
                        has_sqlite_db = true;
                    }
                }
            }
            let ext_dir = ver_path.join("Extensions");
            for provider in [
                "com.apple.WallpaperKit.CollectionsPoster",
                "com.apple.MercuryPoster",
                "com.apple.PaperBoard.LegacyPoster",
            ] {
                let provider_dir = ext_dir.join(provider);
                if provider_dir.is_dir() {
                    has_system_poster_ext = true;
                    let cfgs_dir = provider_dir.join("configurations");
                    if let Ok(cfgs) = std::fs::read_dir(&cfgs_dir) {
                        for cfg in cfgs.flatten() {
                            let versions_dir = cfg.path().join("versions");
                            if versions_dir.is_dir()
                                && std::fs::read_dir(&versions_dir)
                                    .ok()
                                    .is_some_and(|mut rd| rd.next().is_some())
                            {
                                has_committed_config = true;
                            }
                            if provider == "com.apple.MercuryPoster" {
                                mercury_config_count += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    let black_heal_marker = var_dir.join("mobile/Library/Application Support/.poster_black_heal_v1");
    let stale_black_snapshot = wallpaper_enabled
        && !black_heal_marker.is_file()
        && !has_non_black_poster_home_snapshot(&prb_store);
    if !has_system_poster_ext
        || !has_committed_config
        || !has_sqlite_db
        || mercury_config_count > 32
        || stale_black_snapshot
    {
        let _ = std::fs::remove_dir_all(&prb_store);
        let _ = std::fs::remove_file(
            var_dir.join("mobile/Library/Application Support/DataStoreReadyMarker"),
        );
        let _ = std::fs::remove_file(
            var_dir.join("mobile/Library/Preferences/com.apple.PosterBoard.unprotectedUserDefaults.plist"),
        );
        if stale_black_snapshot {
            let _ = std::fs::write(&black_heal_marker, b"1\n");
        }
    }
}

/// Unconditionally disable iOS 27 `EnhancedGlass` (Liquid Glass multi-pass
/// CoreImage CPU displacement/blur shaders) in IconServices FeatureFlags.
/// iPhone Duo: QuartzCore only applies the inner panel's `DisplayRotation` when
/// `os_feature_enabled("Multitouch", "RotateTouches")` is true (read by backboardd).
fn seed_multitouch_feature_flags(ios_root: &Path, var_dir: &Path) {
    if !crate::darwin::sysctl::is_iphone_duo() {
        return;
    }
    // Keep both RotateTouches and RPRotateTouches false so the 2007x2853 inner panel
    // runs in native portrait (669x951) when the phone is upright and rotates into
    // wide-fold landscape (951x669) together with UIStatusBarWindow via real sensor input.
    let mut enabled = plist::Dictionary::new();
    enabled.insert("Enabled".into(), plist::Value::Boolean(false));
    let mut ff = plist::Dictionary::new();
    ff.insert("RotateTouches".into(), plist::Value::Dictionary(enabled));
    let ff_val = plist::Value::Dictionary(ff);
    let mut sb_enabled = plist::Dictionary::new();
    sb_enabled.insert("Enabled".into(), plist::Value::Boolean(false));
    let mut sb_ff = plist::Dictionary::new();
    sb_ff.insert("RPRotateTouches".into(), plist::Value::Dictionary(sb_enabled));
    let sb_ff_val = plist::Value::Dictionary(sb_ff);

    let var_ff_dir = var_dir.join("preferences/FeatureFlags/Domain");
    if std::fs::create_dir_all(&var_ff_dir).is_ok() {
        let _ = ff_val.to_file_xml(var_ff_dir.join("Multitouch.plist"));
        let _ = sb_ff_val.to_file_xml(var_ff_dir.join("SpringBoard.plist"));
    }
    let lib_prefs = ios_root.join("Library/Preferences");
    if std::fs::symlink_metadata(&lib_prefs).map(|m| m.file_type().is_dir()).unwrap_or(false) {
        let lib_ff_dir = lib_prefs.join("FeatureFlags/Domain");
        if std::fs::create_dir_all(&lib_ff_dir).is_ok() {
            let _ = ff_val.to_file_xml(lib_ff_dir.join("Multitouch.plist"));
            let _ = sb_ff_val.to_file_xml(lib_ff_dir.join("SpringBoard.plist"));
        }
    }
}

fn seed_iconservices_feature_flags(ios_root: &Path, var_dir: &Path) {
    let make_disabled = || {
        let mut d = plist::Dictionary::new();
        d.insert("Enabled".into(), plist::Value::Boolean(false));
        plist::Value::Dictionary(d)
    };
    let mut ff = plist::Dictionary::new();
    ff.insert("EnhancedGlass".into(), make_disabled());
    ff.insert("OverrideSolarium".into(), make_disabled());
    ff.insert(
        "icon_segmentation_analytics_for_all_icons".into(),
        make_disabled(),
    );
    ff.insert("debug_placeholder_icons".into(), make_disabled());
    ff.insert("interior_debug_content".into(), make_disabled());
    let ff_val = plist::Value::Dictionary(ff);

    let var_ff_dir = var_dir.join("preferences/FeatureFlags/Domain");
    if std::fs::create_dir_all(&var_ff_dir).is_ok() {
        let _ = ff_val.to_file_xml(var_ff_dir.join("IconServices.plist"));
    }
    let lib_prefs = ios_root.join("Library/Preferences");
    if std::fs::symlink_metadata(&lib_prefs)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
    {
        let lib_ff_dir = lib_prefs.join("FeatureFlags/Domain");
        if std::fs::create_dir_all(&lib_ff_dir).is_ok() {
            let _ = ff_val.to_file_xml(lib_ff_dir.join("IconServices.plist"));
        }
    }
}

/// Heal or seed Control Center `ModuleConfiguration.plist` and `ControlsIconState.plist`.
fn seed_control_center(var_dir: &Path) {
    let cc_dir = var_dir.join("mobile/Library/ControlCenter");
    let cc_module_cfg = cc_dir.join("ModuleConfiguration.plist");
    if !cc_module_cfg.is_file() {
        let _ = std::fs::create_dir_all(&cc_dir);
        let mut mcfg = plist::Dictionary::new();
        mcfg.insert("version".into(), plist::Value::Integer(1.into()));
        mcfg.insert(
            "module-identifiers".into(),
            plist::Value::Array(
                [
                    "com.apple.control-center.FlashlightModule",
                    "com.apple.control-center.LowPowerModule",
                    "com.apple.control-center.MuteModule",
                    "com.apple.control-center.AppearanceModule",
                    "com.apple.control-center.CalculatorModule",
                    "com.apple.control-center.CameraModule",
                    "com.apple.mobiletimer.controlcenter.timer",
                ]
                .into_iter()
                .map(|s| plist::Value::String(s.into()))
                .collect(),
            ),
        );
        let _ = plist::Value::Dictionary(mcfg).to_file_binary(&cc_module_cfg);
    }

    let cc_icon_state = cc_dir.join("ControlsIconState.plist");
    let page0_is_healthy = cc_icon_state.is_file()
        && plist::Value::from_file(&cc_icon_state)
            .ok()
            .and_then(|v| v.into_dictionary())
            .and_then(|d| d.get("iconLists").and_then(plist::Value::as_array).cloned())
            .and_then(|pages| pages.first().and_then(plist::Value::as_array).cloned())
            .is_some_and(|page0| {
                if page0.is_empty() {
                    return false;
                }
                // Detect a degraded partial-migration plist where every tile on Page 0
                // is one of our `CC01000*` seeds with `elementType = "control"` and
                // zero `elementType = "module"` tiles survived.
                let all_degraded_control_stubs = page0.len() <= 3
                    && page0.iter().all(|item| {
                        let Some(dict) = item.as_dictionary() else {
                            return false;
                        };
                        let is_seeded_id = dict
                            .get("displayIdentifier")
                            .and_then(plist::Value::as_string)
                            .is_some_and(|id| id.starts_with("CC01000"));
                        let has_only_control_elem = dict
                            .get("elements")
                            .and_then(plist::Value::as_array)
                            .is_some_and(|elems| {
                                !elems.is_empty()
                                    && elems.iter().all(|e| {
                                        e.as_dictionary()
                                            .and_then(|ed| ed.get("elementType"))
                                            .and_then(plist::Value::as_string)
                                            == Some("control")
                                    })
                            });
                        is_seeded_id && has_only_control_elem
                    });
                let has_core_cc_modules = page0.iter().any(|item| {
                    item.as_dictionary()
                        .and_then(|d| d.get("elements"))
                        .and_then(|e| e.as_array())
                        .is_some_and(|elems| {
                            elems.iter().any(|el| {
                                el.as_dictionary()
                                    .and_then(|d| d.get("moduleIdentifier"))
                                    .and_then(|m| m.as_string())
                                    == Some("com.apple.control-center.ConnectivityModule")
                            })
                        })
                });
                let has_broken_focus = page0.iter().any(|item| {
                    item.as_dictionary()
                        .and_then(|d| d.get("elements"))
                        .and_then(|e| e.as_array())
                        .is_some_and(|elems| {
                            elems.iter().any(|el| {
                                el.as_dictionary()
                                    .and_then(|d| d.get("moduleIdentifier"))
                                    .and_then(|m| m.as_string())
                                    == Some("com.apple.FocusUIModule")
                            })
                        })
                });
                !all_degraded_control_stubs && has_core_cc_modules && !has_broken_focus && page0.len() >= 10
            });

    if page0_is_healthy {
        return;
    }

    let _ = std::fs::create_dir_all(&cc_dir);
    let _ = std::fs::remove_file(cc_dir.join("ControlsDesiredIconState.plist"));
    let make_cc_item = |display_id: &str, grid_size: &str, elem: plist::Dictionary| -> plist::Value {
        let mut item = plist::Dictionary::new();
        item.insert(
            "allowsExternalSuggestions".into(),
            plist::Value::Boolean(true),
        );
        item.insert("allowsSuggestions".into(), plist::Value::Boolean(true));
        item.insert(
            "displayIdentifier".into(),
            plist::Value::String(display_id.into()),
        );
        item.insert(
            "elements".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(elem)]),
        );
        item.insert("gridSize".into(), plist::Value::String(grid_size.into()));
        item.insert("iconType".into(), plist::Value::String("custom".into()));
        plist::Value::Dictionary(item)
    };
    let make_cc_module = |display_id: &str,
                          source_id: &str,
                          container_bid: &str,
                          module_id: &str,
                          grid_size: &str|
     -> plist::Value {
        let mut elem = plist::Dictionary::new();
        elem.insert(
            "containerBundleIdentifier".into(),
            plist::Value::String(container_bid.into()),
        );
        elem.insert(
            "dataSourceUniqueIdentifier".into(),
            plist::Value::String(source_id.into()),
        );
        elem.insert("elementType".into(), plist::Value::String("module".into()));
        elem.insert(
            "moduleIdentifier".into(),
            plist::Value::String(module_id.into()),
        );
        make_cc_item(display_id, grid_size, elem)
    };

    let page0 = plist::Value::Array(vec![
        make_cc_module(
            "CC010001-0000-4000-8000-000000000001",
            "CC010001-0000-4000-8000-000000000101",
            "com.apple.springboard",
            "com.apple.control-center.ConnectivityModule",
            "medium",
        ),
        make_cc_module(
            "CC010002-0000-4000-8000-000000000002",
            "CC010002-0000-4000-8000-000000000102",
            "com.apple.springboard",
            "com.apple.mediaremote.controlcenter.nowplaying",
            "medium",
        ),
        make_cc_module(
            "CC010003-0000-4000-8000-000000000003",
            "CC010003-0000-4000-8000-000000000103",
            "com.apple.springboard",
            "com.apple.control-center.OrientationLockModule",
            "small",
        ),
        make_cc_module(
            "CC010004-0000-4000-8000-000000000004",
            "CC010004-0000-4000-8000-000000000104",
            "com.apple.springboard",
            "com.apple.mediaremote.controlcenter.airplaymirroring",
            "small",
        ),
        make_cc_module(
            "CC010005-0000-4000-8000-000000000005",
            "CC010005-0000-4000-8000-000000000105",
            "com.apple.springboard",
            "com.apple.control-center.DisplayModule",
            "smallTall",
        ),
        make_cc_module(
            "CC010006-0000-4000-8000-000000000006",
            "CC010006-0000-4000-8000-000000000106",
            "com.apple.springboard",
            "com.apple.mediaremote.controlcenter.audio",
            "smallTall",
        ),
        make_cc_module(
            "CC010007-0000-4000-8000-000000000007",
            "CC010007-0000-4000-8000-000000000107",
            "com.apple.springboard",
            "com.apple.control-center.FlashlightModule",
            "small",
        ),
        make_cc_module(
            "CC010008-0000-4000-8000-000000000008",
            "CC010008-0000-4000-8000-000000000108",
            "com.apple.springboard",
            "com.apple.mobiletimer.controlcenter.timer",
            "small",
        ),
        make_cc_module(
            "CC010009-0000-4000-8000-000000000009",
            "CC010009-0000-4000-8000-000000000109",
            "com.apple.springboard",
            "com.apple.control-center.CalculatorModule",
            "small",
        ),
        make_cc_module(
            "CC010010-0000-4000-8000-000000000010",
            "CC010010-0000-4000-8000-000000000110",
            "com.apple.springboard",
            "com.apple.control-center.CameraModule",
            "small",
        ),
        make_cc_module(
            "CC010011-0000-4000-8000-000000000011",
            "CC010011-0000-4000-8000-000000000111",
            "com.apple.springboard",
            "com.apple.control-center.LowPowerModule",
            "small",
        ),
        make_cc_module(
            "CC010012-0000-4000-8000-000000000012",
            "CC010012-0000-4000-8000-000000000112",
            "com.apple.springboard",
            "com.apple.control-center.AppearanceModule",
            "small",
        ),
    ]);
    let page1 = plist::Value::Array(vec![make_cc_module(
        "7CC4F71D-BE1F-47DB-BF41-3B39A6888A04",
        "22055627-F5B1-4897-BB86-B0D21AE83A8E",
        "com.apple.springboard",
        "com.apple.mediaremote.controlcenter.nowplaying",
        "largeExtraTall",
    )]);
    let page2 = plist::Value::Array(vec![make_cc_module(
        "24D94183-069E-4F8A-8329-1271DC903AC4",
        "239CA505-6903-4E39-ADD6-FFEFAFC8196B",
        "com.apple.springboard",
        "com.apple.control-center.ConnectivityModule",
        "largeExtraTall",
    )]);

    let page_uuids = [
        "9DF37DED-18CE-4BCF-9D1B-4E315C1C4DE8",
        "523929A6-0E7C-488D-8282-2AFD41BB59F5",
        "F0A87F42-ABAA-4595-9316-E59BF8DDD1B2",
    ];
    let mut list_metadata = plist::Dictionary::new();
    for uuid in &page_uuids {
        let mut meta = plist::Dictionary::new();
        meta.insert(
            "fixedLocations".into(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        meta.insert(
            "fixedLocationsGridColumns".into(),
            plist::Value::Integer(4.into()),
        );
        meta.insert(
            "fixedLocationsGridRows".into(),
            plist::Value::Integer(8.into()),
        );
        meta.insert(
            "rotatedFixedLocations".into(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        meta.insert("rotatedOrder".into(), plist::Value::Array(Vec::new()));
        list_metadata.insert((*uuid).into(), plist::Value::Dictionary(meta));
    }

    let mut root = plist::Dictionary::new();
    root.insert("buttonBar".into(), plist::Value::Array(Vec::new()));
    root.insert(
        "displayName".into(),
        plist::Value::String("Control Center Root".into()),
    );
    root.insert(
        "iconLists".into(),
        plist::Value::Array(vec![page0, page1, page2]),
    );
    root.insert(
        "listMetadata".into(),
        plist::Value::Dictionary(list_metadata),
    );
    root.insert(
        "listUniqueIdentifiers".into(),
        plist::Value::Array(
            page_uuids
                .into_iter()
                .map(|u| plist::Value::String(u.into()))
                .collect(),
        ),
    );
    root.insert(
        "uniqueIdentifier".into(),
        plist::Value::String("control-center-root".into()),
    );
    root.insert("widgetVersion".into(), plist::Value::Integer(1000.into()));
    let _ = plist::Value::Dictionary(root).to_file_binary(&cc_icon_state);
}

fn seed_tv_button(mobile_prefs: &Path) {
    let prefs = mobile_prefs.join("com.apple.PineBoardServices.plist");
    if !prefs.exists() {
        let mut defaults = plist::Dictionary::new();
        defaults.insert("WatchListButtonEnabled".into(), false.into());
        let _ = plist::Value::Dictionary(defaults).to_file_binary(prefs);
    }
}

/// Seed core first-boot preference plists inside `<ios_root>/private/var` so
/// `SpringBoard` goes straight to the Home Screen (skipping Setup Assistant,
/// Lock Screen auto-lock, and DataMigrator) and CoreAnimation renders 8-bit BGRA
/// (`CAEnableDeepFramebuffer=false`) matching our Vulkan zero-copy swapchain.
pub fn seed_simulator_boot_preferences(ios_root: &Path) {
    let var_dir = ios_root.join("private/var");
    crate::darwin::sysctl::load_identity_from_ios_root(ios_root);
    // Ensure partial/extracted sysroots provide BackBoard's full HID event
    // processor configuration (including `BKHIDDirectTouchEventProcessor` in
    // `ProcessorChains.Digitizer`). An empty `ProcessorChains` causes
    // `backboardd` to route all touch events through `BKHIDDefaultEventProcessor`
    // without hit-testing (`contextID == 0`), causing UIKit to drop every touch.
    let bb_cfg = ios_root.join("System/Library/BackBoard/EventProcessorConfiguration.plist");
    let bb_cfg_has_digitizer = plist::Value::from_file(&bb_cfg)
        .ok()
        .and_then(|v| v.as_dictionary().cloned())
        .and_then(|d| d.get("ProcessorChains").and_then(|c| c.as_dictionary()).cloned())
        .is_some_and(|chains| {
            chains
                .get("Digitizer")
                .and_then(|d| d.as_array())
                .is_some_and(|arr| !arr.is_empty())
        });
    let tv = crate::darwin::sysctl::tv_guest();
    if !bb_cfg_has_digitizer && tv != Some(harmonios_format::iokit_registry::TvGuest::AppleTv) {
        if let Some(parent) = bb_cfg.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let s = |v: &str| plist::Value::String(v.into());
        let mut chains = plist::Dictionary::new();
        chains.insert("Accelerometer".into(), plist::Value::Array(vec![s("BKAccelerometerInterface")]));
        chains.insert(
            "Biometric".into(),
            plist::Value::Array(vec![s("BKHumanPresenceHIDEventProcessor"), s("BKHIDBiometricEventProcessor")]),
        );
        chains.insert("Button".into(), plist::Value::Array(vec![s("BKHIDGameControllerEventProcessor")]));
        chains.insert(
            "Digitizer".into(),
            plist::Value::Array(vec![
                s("BKHIDDirectTouchEventProcessor"),
                s("BKHIDMousePointerEventProcessor"),
                s("BKHIDNullEventProcessor"),
            ]),
        );
        chains.insert("GameController".into(), plist::Value::Array(vec![s("BKHIDGameControllerEventProcessor")]));
        chains.insert("GenericGesture".into(), plist::Value::Array(vec![s("BKHIDGenericGestureEventProcessor")]));
        chains.insert(
            "Keyboard".into(),
            plist::Value::Array(vec![
                s("BKHIDEventRecognizerEngine"),
                s("BKKeyboardHIDEventProcessor"),
                s("BKSmartCoverHIDEventProcessor"),
                s("BKButtonHIDEventProcessor"),
            ]),
        );
        chains.insert("NavigationSwipe".into(), plist::Value::Array(vec![s("BKHIDNavigationSwipeEventProcessor")]));
        chains.insert(
            "Pointer".into(),
            plist::Value::Array(vec![s("BKHIDMousePointerEventProcessor"), s("BKHIDPointerEventProcessor")]),
        );
        chains.insert("Proximity".into(), plist::Value::Array(vec![s("BKHIDProximityEventProcessor")]));
        chains.insert("Scale".into(), plist::Value::Array(vec![s("BKHIDMousePointerEventProcessor")]));
        chains.insert(
            "Scroll".into(),
            plist::Value::Array(vec![s("BKHIDMousePointerEventProcessor"), s("BKHIDScrollEventProcessor")]),
        );
        chains.insert(
            "TouchSensitiveButton".into(),
            plist::Value::Array(vec![s("BKHIDTouchSensitiveButtonEventProcessor")]),
        );
        chains.insert("Unicode".into(), plist::Value::Array(vec![s("BKKeyboardHIDEventProcessor")]));
        chains.insert(
            "VendorDefined".into(),
            plist::Value::Array(vec![s("BKHIDEventRecognizerEngine"), s("BKHIDVendorDefinedEventProcessor")]),
        );
        let mut dict = plist::Dictionary::new();
        dict.insert(
            "CreationOrder".into(),
            plist::Value::Array(vec![
                s("BKHIDDefaultEventProcessor"),
                s("BKHIDNullEventProcessor"),
                s("BKHIDEventRecognizerEngine"),
                s("BKSmartCoverHIDEventProcessor"),
                s("BKKeyboardHIDEventProcessor"),
                s("BKHumanPresenceHIDEventProcessor"),
                s("BKButtonHIDEventProcessor"),
                s("BKHIDNavigationSwipeEventProcessor"),
                s("BKHIDDirectTouchEventProcessor"),
                s("BKHIDGameControllerEventProcessor"),
                s("BKHIDVendorDefinedEventProcessor"),
                s("BKHIDPointerEventProcessor"),
                s("BKHIDScrollEventProcessor"),
                s("BKHIDGenericGestureEventProcessor"),
                s("BKHIDBiometricEventProcessor"),
                s("BKHIDMousePointerEventProcessor"),
                s("BKAccelerometerInterface"),
                s("BKHIDProximityEventProcessor"),
                s("BKHIDTouchSensitiveButtonEventProcessor"),
            ]),
        );
        dict.insert("DefaultProcessor".into(), s("BKHIDDefaultEventProcessor"));
        dict.insert("ProcessorChains".into(), plist::Value::Dictionary(chains));
        let _ = plist::Value::Dictionary(dict).to_file_xml(&bb_cfg);
    }
    // Clear transient scene/snapshot state left dirty across force-stops so
    // SpringBoard never restores a stale black FBScene/SplashBoard snapshot on
    // subsequent boots (preserves all user data, Preferences, Containers, lsd,
    // and vk_cache).
    for stale in [
        var_dir.join("mobile/Library/SplashBoard"),
        var_dir.join("mobile/Library/FrontBoard"),
    ] {
        let _ = std::fs::remove_dir_all(&stale);
    }
    if let Some(files_dir) = ios_root.parent() {
        let _ = std::fs::remove_dir_all(files_dir.join("sim-shm/posix_shm"));
    }
    let managed = var_dir.join("Managed Preferences/mobile");
    let mobile_prefs = var_dir.join("mobile/Library/Preferences");
    let keybags = var_dir.join("keybags");
    let _ = std::fs::create_dir_all(&managed);
    let _ = std::fs::create_dir_all(&mobile_prefs);
    let _ = std::fs::create_dir_all(&keybags);
    // Ensure `/private/etc/master.passwd`, `passwd`, and `group` exist in the
    // writable overlay when absent from the read-only EROFS rootfs (iOS 27
    // moved user records to DarwinDirectory, and launchd falls back to
    // `/etc/master.passwd` during early boot to resolve `mobile` and daemon UIDs).
    let etc_dir = ios_root.join("private/etc");
    let _ = std::fs::create_dir_all(&etc_dir);
    let master_passwd_path = etc_dir.join("master.passwd");
    let needs_passwd_seed = !master_passwd_path.is_file()
        || !std::fs::read_to_string(&master_passwd_path)
            .map(|s| s.contains("_launchservicesd:") && s.contains("_logd:") && s.contains("mobile:"))
            .unwrap_or(false);
    if needs_passwd_seed {
        const MASTER_PASSWD: &str = "\
root:*:0:0::0:0:System Administrator:/var/root:/bin/sh\n\
nobody:*:-2:-2::0:0:Unprivileged User:/var/empty:/usr/bin/false\n\
daemon:*:1:1::0:0:System Services:/var/root:/usr/bin/false\n\
_networkd:*:24:24::0:0:Network Services:/var/networkd:/usr/bin/false\n\
_wireless:*:25:25::0:0:Wireless Services:/var/wireless:/usr/bin/false\n\
_appstore:*:33:33::0:0:Mac App Store Service:/var/db/appstore:/usr/bin/false\n\
_appleevents:*:55:55::0:0:AppleEvents Daemon:/var/empty:/usr/bin/false\n\
_securityd:*:64:64::0:0:securityd:/var/empty:/usr/bin/false\n\
_mdnsresponder:*:65:65::0:0:mDNSResponder:/var/empty:/usr/bin/false\n\
_windowserver:*:88:88::0:0:WindowServer:/var/empty:/usr/bin/false\n\
_spotlight:*:89:89::0:0:Spotlight:/var/empty:/usr/bin/false\n\
_softwareupdate:*:200:200::0:0:Software Update Service:/var/db/softwareupdate:/usr/bin/false\n\
_coreaudiod:*:202:202::0:0:Core Audio Daemon:/var/empty:/usr/bin/false\n\
_locationd:*:205:205::0:0:Location Daemon:/var/db/locationd:/usr/bin/false\n\
_timezone:*:210:210::0:0:AutoTimeZoneDaemon:/var/empty:/usr/bin/false\n\
_usbmuxd:*:213:213::0:0:iPhone OS Device Daemon:/var/db/lockdown:/usr/bin/false\n\
_warmd:*:224:224::0:0:Warm Daemon:/var/empty:/usr/bin/false\n\
_assetcache:*:235:235::0:0:Asset Cache Service:/var/empty:/usr/bin/false\n\
_launchservicesd:*:239:239::0:0:_launchservicesd:/var/empty:/usr/bin/false\n\
_iconservices:*:240:240::0:0:IconServices:/var/empty:/usr/bin/false\n\
_distnote:*:241:241::0:0:DistNote:/var/empty:/usr/bin/false\n\
_nsurlsessiond:*:242:242::0:0:NSURLSession Daemon:/var/db/nsurlsessiond:/usr/bin/false\n\
_displaypolicyd:*:244:244::0:0:Display Policy Daemon:/var/empty:/usr/bin/false\n\
_astris:*:245:245::0:0:Astris Services:/var/db/astris:/usr/bin/false\n\
_gamecontrollerd:*:247:247::0:0:Game Controller Daemon:/var/empty:/usr/bin/false\n\
_mbsetupuser:*:248:248::0:0:Setup User:/var/setup:/usr/bin/false\n\
_ondemand:*:249:249::0:0:On Demand Resource Daemon:/var/db/ondemand:/usr/bin/false\n\
_mobileasset:*:253:253::0:0:MobileAsset User:/var/ma:/usr/bin/false\n\
_coremedia:*:255:255::0:0:CoreMedia:/var/empty:/usr/bin/false\n\
_datadetectors:*:257:257::0:0:DataDetectors:/var/db/datadetectors:/usr/bin/false\n\
_captiveagent:*:258:258::0:0:captiveagent:/var/empty:/usr/bin/false\n\
_installd:*:260:260::0:0:Install Daemon:/var/installd:/usr/bin/false\n\
_hidd:*:261:261::0:0:HID Library User:/var/db/hidd:/usr/bin/false\n\
_cmiodalassistants:*:262:262::0:0:CoreMedia IO Assistants User:/var/db/cmiodalassistants:/usr/bin/false\n\
_analyticsd:*:263:263::0:0:Analytics Daemon:/var/db/analyticsd:/usr/bin/false\n\
_fpsd:*:265:265::0:0:FPS Daemon:/var/db/fpsd:/usr/bin/false\n\
_timed:*:266:266::0:0:Time Sync Daemon:/var/db/timed:/usr/bin/false\n\
_nearbyd:*:268:268::0:0:Proximity and Ranging Daemon:/var/db/nearbyd:/usr/bin/false\n\
_reportmemoryexception:*:269:269::0:0:ReportMemoryException:/var/db/reportmemoryexception:/usr/bin/false\n\
_driverkit:*:270:270::0:0:DriverKit:/var/empty:/usr/bin/false\n\
_logd:*:272:272::0:0:Log Daemon:/var/db/diagnostics:/usr/bin/false\n\
_appinstalld:*:273:273::0:0:App Install Daemon:/var/db/appinstalld:/usr/bin/false\n\
_installcoordinationd:*:274:274::0:0:Install Coordination Daemon:/var/db/installcoordinationd:/usr/bin/false\n\
_rmd:*:277:277::0:0:Remote Management Daemon:/var/db/rmd:/usr/bin/false\n\
_accessoryupdater:*:278:278::0:0:Accessory Updater:/var/db/accessoryupdater:/usr/bin/false\n\
_trustd:*:282:282::0:0:trustd:/var/empty:/usr/bin/false\n\
_darwindaemon:*:284:284::0:0:Darwin Daemon:/var/db/darwindaemon:/usr/bin/false\n\
_chronod:*:287:287::0:0:Chrono Daemon:/var/empty:/usr/bin/false\n\
_biome:*:289:289::0:0:Biome Daemon:/var/db/biome:/usr/bin/false\n\
_mobilegestalthelper:*:293:293::0:0:MobileGestaltHelper:/var/empty:/usr/bin/false\n\
_systemstatusd:*:298:298::0:0:SystemStatus Services:/var/empty:/usr/bin/false\n\
_reportsystemmemory:*:302:302::0:0:ReportSystemMemory:/var/empty:/usr/bin/false\n\
_naturallanguaged:*:304:304::0:0:Natural Language Services:/var/db/com.apple.naturallanguaged:/usr/bin/false\n\
_diagnosticservicesd:*:307:307::0:0:Diagnostic Services:/var/empty:/usr/bin/false\n\
_oahd:*:441:441::0:0:OAH Daemon:/var/empty:/usr/bin/false\n\
mobile:*:501:501::0:0:Mobile User:/var/mobile:/bin/sh\n";
        let _ = std::fs::write(&master_passwd_path, MASTER_PASSWD);
        let passwd_path = etc_dir.join("passwd");
        let mut passwd = String::new();
        let mut group = String::from(
            "wheel:*:0:root\n\
staff:*:20:root,mobile\n\
_analyticsusers:*:250:mobile,_analyticsd,_logd\n\
systemusers:*:299:mobile\n",
        );
        for line in MASTER_PASSWD.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() == 10 {
                passwd.push_str(&format!(
                    "{}:{}:{}:{}:{}:{}:{}\n",
                    parts[0], parts[1], parts[2], parts[3], parts[7], parts[8], parts[9]
                ));
                if parts[0] != "root" {
                    group.push_str(&format!("{}:*:{}:{}\n", parts[0], parts[3], parts[0]));
                }
            }
        }
        let _ = std::fs::write(&passwd_path, passwd);
        let _ = std::fs::write(etc_dir.join("group"), group);
    }
    // Ensure `/System/Library/Frameworks/CoreFoundation.framework/Info.plist` exists
    // in the overlay so `libMobileGestaltExtensions.dylib` (`CFBundleGetInfoDictionary`)
    // never dereferences a NULL CFBundleRef during SpringBoard startup.
    let cf_fw_dir = ios_root.join("System/Library/Frameworks/CoreFoundation.framework");
    let cf_info_plist = cf_fw_dir.join("Info.plist");
    if !cf_info_plist.is_file() {
        let _ = std::fs::create_dir_all(&cf_fw_dir);
        let mut cf_dict = plist::Dictionary::new();
        cf_dict.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.apple.CoreFoundation".into()),
        );
        cf_dict.insert(
            "CFBundleName".into(),
            plist::Value::String("CoreFoundation".into()),
        );
        cf_dict.insert(
            "CFBundleExecutable".into(),
            plist::Value::String("CoreFoundation".into()),
        );
        cf_dict.insert(
            "CFBundlePackageType".into(),
            plist::Value::String("FMWK".into()),
        );
        cf_dict.insert(
            "CFBundleShortVersionString".into(),
            plist::Value::String("6.9".into()),
        );
        cf_dict.insert(
            "CFBundleVersion".into(),
            plist::Value::String("4200".into()),
        );
        let _ = plist::Value::Dictionary(cf_dict).to_file_binary(&cf_info_plist);
    }
    // Register en0 as an AirPort/Wi-Fi service with live host IPv4/DNS in
    // SystemConfiguration preferences.plist so configd's IPConfiguration.bundle
    // + IPMonitor.bundle publish State:/Network/Service/fun.oboard.harmonios.en0/IPv4
    // and promote en0 to State:/Network/Global/IPv4 (PrimaryInterface = en0).
    let sc_dir = var_dir.join("preferences/SystemConfiguration");
    let _ = std::fs::create_dir_all(&sc_dir);
    let sc_prefs = sc_dir.join("preferences.plist");
    {
        const WIFI_SVC_ID: &str = "fun.oboard.harmonios.en0";
        let wifi_info = crate::darwin::wifi::current_info();
        let (addr, mask, gw) = if wifi_info.online {
            (wifi_info.ipv4_addr, wifi_info.ipv4_mask, wifi_info.ipv4_gateway)
        } else {
            ([10, 0, 2, 15], [255, 255, 255, 0], [10, 0, 2, 2])
        };
        let fmt_ip = |ip: [u8; 4]| format!("{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
        let mut iface = plist::Dictionary::new();
        iface.insert("DeviceName".into(), plist::Value::String("en0".into()));
        iface.insert("Hardware".into(), plist::Value::String("AirPort".into()));
        iface.insert("Type".into(), plist::Value::String("Ethernet".into()));
        iface.insert("UserDefinedName".into(), plist::Value::String("Wi-Fi".into()));
        let mut svc_ipv4 = plist::Dictionary::new();
        svc_ipv4.insert("ConfigMethod".into(), plist::Value::String("Manual".into()));
        svc_ipv4.insert(
            "Addresses".into(),
            plist::Value::Array(vec![plist::Value::String(fmt_ip(addr))]),
        );
        svc_ipv4.insert(
            "SubnetMasks".into(),
            plist::Value::Array(vec![plist::Value::String(fmt_ip(mask))]),
        );
        if gw != [0, 0, 0, 0] {
            svc_ipv4.insert("Router".into(), plist::Value::String(fmt_ip(gw)));
        }
        let mut svc_dns = plist::Dictionary::new();
        let dns_vals: Vec<plist::Value> = if !wifi_info.dns_servers.is_empty() {
            wifi_info
                .dns_servers
                .iter()
                .map(|ip| plist::Value::String(fmt_ip(*ip)))
                .collect()
        } else if gw != [0, 0, 0, 0] {
            vec![plist::Value::String(fmt_ip(gw))]
        } else {
            vec![plist::Value::String("8.8.8.8".into())]
        };
        svc_dns.insert("ServerAddresses".into(), plist::Value::Array(dns_vals));

        let mut svc = plist::Dictionary::new();
        svc.insert("Interface".into(), plist::Value::Dictionary(iface));
        svc.insert("IPv4".into(), plist::Value::Dictionary(svc_ipv4));
        svc.insert("DNS".into(), plist::Value::Dictionary(svc_dns));
        svc.insert("UserDefinedName".into(), plist::Value::String("Wi-Fi".into()));
        let mut services = plist::Dictionary::new();
        services.insert(WIFI_SVC_ID.into(), plist::Value::Dictionary(svc));
        let mut link = plist::Dictionary::new();
        link.insert("__LINK__".into(), plist::Value::String(format!("/NetworkServices/{WIFI_SVC_ID}")));
        let mut set_svc = plist::Dictionary::new();
        set_svc.insert(WIFI_SVC_ID.into(), plist::Value::Dictionary(link));
        let mut ipv4 = plist::Dictionary::new();
        ipv4.insert("ServiceOrder".into(), plist::Value::Array(vec![plist::Value::String(WIFI_SVC_ID.into())]));
        let mut global = plist::Dictionary::new();
        global.insert("IPv4".into(), plist::Value::Dictionary(ipv4));
        let mut net = plist::Dictionary::new();
        net.insert("Service".into(), plist::Value::Dictionary(set_svc));
        net.insert("Global".into(), plist::Value::Dictionary(global));
        let mut set0 = plist::Dictionary::new();
        set0.insert("Network".into(), plist::Value::Dictionary(net));
        let mut sets = plist::Dictionary::new();
        sets.insert("00000000-0000-0000-0000-000000000000".into(), plist::Value::Dictionary(set0));
        let mut doc = plist::Dictionary::new();
        doc.insert("CurrentSet".into(), plist::Value::String("/Sets/00000000-0000-0000-0000-000000000000".into()));
        doc.insert("NetworkServices".into(), plist::Value::Dictionary(services));
        doc.insert("Sets".into(), plist::Value::Dictionary(sets));
        let _ = plist::Value::Dictionary(doc).to_file_xml(&sc_prefs);
    }
    for rel in [
        "Library",
        "private/preboot",
        "private/xarts",
        "private/var/Keychains",
        "private/var/Managed Preferences",
        "private/var/preferences",
        "private/var/Caches",
        "private/var/logs",
        "private/var/Application Support",
        "private/var/mobile/Library/Keychains",
        "private/var/run/lockdown",
        "private/var/installd/Library/Caches",
        "private/var/installd/Library/MobileInstallation",
        "private/var/mobile/Library/Logs/MobileInstallation",
        "private/var/mobile/Library/ControlCenter",
        "private/var/mobile/Library/DuetActivityScheduler",
        "private/var/mobile/Library/DuetExpertCenter",
    ] {
        let _ = std::fs::create_dir_all(ios_root.join(rel));
    }
    #[cfg(unix)]
    {
        for (link_rel, target) in [
            ("Library/Keychains", "/private/var/Keychains"),
            ("Library/Managed Preferences", "/private/var/Managed Preferences"),
            ("Library/Preferences", "/private/var/preferences"),
            ("Library/Caches", "/private/var/Caches"),
            ("Library/Logs", "/private/var/logs"),
            ("Library/Application Support", "/private/var/Application Support"),
        ] {
            let link_path = ios_root.join(link_rel);
            if std::fs::symlink_metadata(&link_path).is_err()
                && std::os::unix::fs::symlink(target, &link_path).is_err()
            {
                let _ = std::fs::create_dir_all(&link_path);
            }
        }
    }
    let xart_gl = ios_root.join("private/xarts/6B0E3C9A-1D27-4F2A-9C11-D27A00000001.gl");
    if !xart_gl.is_file() {
        let _ = std::fs::write(xart_gl, b"");
    }

    // 1. Managed SpringBoard preference:
    // - SBDontLockEver = true (go straight to Home Screen)
    // - SBEnableControlCenterPrototypeFeatures = true (sets CCSModuleRepository
    //   `_ignoreAllowedList = YES` so ControlCenterServices never drops valid
    //   bundles if `ModuleAllowedList.plist` bundle resolution is unavailable)
    let mut sb_dict = plist::Dictionary::new();
    sb_dict.insert("SBDontLockEver".into(), plist::Value::Boolean(true));
    sb_dict.insert(
        "SBEnableControlCenterPrototypeFeatures".into(),
        plist::Value::Boolean(true),
    );
    if crate::darwin::sysctl::is_iphone_duo() {
        // iPhone Duo (`V68AP`) renders the circular bottom-trailing Spotlight
        // Search button on both cover (D76) and unfolded inner (D77) screens
        // when `SBHomeScreenDefaults.showsHomeScreenSearchAffordance` is YES.
        sb_dict.insert(
            "SBHomeScreenShowsSearchButton".into(),
            plist::Value::Boolean(true),
        );
        sb_dict.insert(
            "SBHomeScreenShowsSearchAffordance".into(),
            plist::Value::Boolean(true),
        );
    }
    let _ = plist::Value::Dictionary(sb_dict)
        .to_file_binary(managed.join("com.apple.springboard.plist"));

    // 2. Managed GlobalPreferences: CAEnableDeepFramebuffer = false (8-bit BGRA
    //    to halve CoreAnimation scanout bandwidth).
    ensure_binary_plist_bool(
        &managed.join(".GlobalPreferences.plist"),
        "CAEnableDeepFramebuffer",
        false,
    );

    // 2b. Mobile GlobalPreferences: ensure NSDateFormatter / NSLocale has a valid
    // locale & language on first boot so SBStatusBarStateAggregator._updateTimeItems
    // never receives an empty locale/date format, and ensure AppleKeyboards +
    // AppleKeyboardsExpanded are populated so InputUI renders the software QWERTY
    // keyboard instead of only the compact emoji bar.
    let mobile_gp_path = mobile_prefs.join(".GlobalPreferences.plist");
    let mut mobile_gp = plist::Value::from_file(&mobile_gp_path)
        .ok()
        .and_then(|v| v.into_dictionary())
        .unwrap_or_default();
    let mut mobile_gp_changed = !mobile_gp_path.is_file();
    if !mobile_gp.contains_key("AppleLocale") || !mobile_gp.contains_key("AppleLanguages") {
        let (default_locale, default_langs) = resolve_default_host_locale_and_languages(ios_root);
        if !mobile_gp.contains_key("AppleLocale") {
            mobile_gp.insert("AppleLocale".into(), plist::Value::String(default_locale));
            mobile_gp_changed = true;
        }
        if !mobile_gp.contains_key("AppleLanguages") {
            mobile_gp.insert(
                "AppleLanguages".into(),
                plist::Value::Array(default_langs.into_iter().map(plist::Value::String).collect()),
            );
            mobile_gp_changed = true;
        }
    }
    let buddy_lang = mobile_gp
        .get("AppleLanguages")
        .and_then(plist::Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(plist::Value::as_string)
        .map(str::to_string)
        .unwrap_or_else(|| "en-US".to_string());
    let buddy_locale = mobile_gp
        .get("AppleLocale")
        .and_then(plist::Value::as_string)
        .map(str::to_string)
        .unwrap_or_else(|| "en_US".to_string());
    let preferred_extra_kb: Option<&str> = if buddy_lang.starts_with("zh-Hans")
        || buddy_locale.starts_with("zh_CN")
        || buddy_locale.starts_with("zh-Hans")
    {
        Some("zh_Hans-Pinyin@sw=Pinyin-Simplified;hw=Automatic")
    } else if buddy_lang.starts_with("zh-Hant")
        || buddy_locale.starts_with("zh_TW")
        || buddy_locale.starts_with("zh_HK")
        || buddy_locale.starts_with("zh-Hant")
    {
        Some("zh_Hant-Pinyin@sw=Pinyin-Traditional;hw=Automatic")
    } else {
        None
    };
    let existing_kbs: Vec<String> = mobile_gp
        .get("AppleKeyboards")
        .and_then(plist::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_string().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if existing_kbs.is_empty() {
        let mut kbs: Vec<plist::Value> = Vec::new();
        if let Some(extra) = preferred_extra_kb {
            kbs.push(plist::Value::String(extra.into()));
        }
        kbs.push(plist::Value::String("en_US@sw=QWERTY;hw=Automatic".into()));
        kbs.push(plist::Value::String("emoji@sw=Emoji".into()));
        mobile_gp.insert("AppleKeyboards".into(), plist::Value::Array(kbs));
        mobile_gp.insert(
            "AppleKeyboardsExpanded".into(),
            plist::Value::Integer(1.into()),
        );
        mobile_gp_changed = true;
    } else if let Some(extra) = preferred_extra_kb {
        // Upgrade earlier default-only ["en_US", "emoji@sw=Emoji"] seeds on Chinese
        // locales so Simplified/Traditional Pinyin is available out of the box.
        let is_legacy_en_only = existing_kbs.len() == 2
            && existing_kbs[0].starts_with("en_US")
            && existing_kbs[1] == "emoji@sw=Emoji";
        if is_legacy_en_only {
            mobile_gp.insert(
                "AppleKeyboards".into(),
                plist::Value::Array(vec![
                    plist::Value::String(extra.into()),
                    plist::Value::String("en_US@sw=QWERTY;hw=Automatic".into()),
                    plist::Value::String("emoji@sw=Emoji".into()),
                ]),
            );
            mobile_gp.insert(
                "AppleKeyboardsExpanded".into(),
                plist::Value::Integer(1.into()),
            );
            mobile_gp_changed = true;
        }
    }
    if mobile_gp_changed {
        let _ = plist::Value::Dictionary(mobile_gp).to_file_binary(&mobile_gp_path);
    }

    // 3. PurpleBuddy Setup Assistant completion plist
    let mut buddy = plist::Dictionary::new();
    buddy.insert("SetupDone".into(), plist::Value::Boolean(true));
    buddy.insert("SetupFinishedAllSteps".into(), plist::Value::Boolean(true));
    buddy.insert(
        "SetupState".into(),
        plist::Value::String("SetupUsingAssistant".into()),
    );
    buddy.insert("SetupVersion".into(), plist::Value::Integer(11.into()));
    buddy.insert("ForceNoBuddy".into(), plist::Value::Boolean(true));
    buddy.insert(
        "SetupLastExit".into(),
        plist::Value::Date(plist::Date::from(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_796_083_200),
        )),
    );
    buddy.insert(
        "setupMigratorVersion".into(),
        plist::Value::Integer(13.into()),
    );
    buddy.insert("HSA2UpgradeMiniBuddy3Ran".into(), plist::Value::Boolean(true));
    buddy.insert("PaymentMiniBuddy4Ran".into(), plist::Value::Boolean(true));
    buddy.insert("Language".into(), plist::Value::String(buddy_lang));
    buddy.insert("Locale".into(), plist::Value::String(buddy_locale));
    let _ = plist::Value::Dictionary(buddy)
        .to_file_binary(mobile_prefs.join("com.apple.purplebuddy.plist"));

    if tv == Some(harmonios_format::iokit_registry::TvGuest::AppleTv) {
        seed_tv_button(&mobile_prefs);
    }

    // 3a. On watchOS, skip iPhone pairing setup via `com.apple.nanobuddy.plist`.
    let is_watchos = is_watchos_root(ios_root);
    if is_watchos {
        let mut nanobuddy = plist::Dictionary::new();
        nanobuddy.insert("ForceNoBuddy".into(), plist::Value::Boolean(true));
        nanobuddy.insert("SetupDone".into(), plist::Value::Boolean(true));
        let _ = plist::Value::Dictionary(nanobuddy)
            .to_file_binary(mobile_prefs.join("com.apple.nanobuddy.plist"));
    }

    // 3b. One-time self-heal for existing RootFS extracts that missed empty `.lproj`
    // directories (dropped by streaming extraction prior to this fix, or skipped by v1
    // when a bundle already contained `Base.lproj`). Modern iOS 27 `.loctable` bundles
    // omit `CFBundleLocalizations` from Info.plist and rely on empty `<locale>.lproj`
    // dirs for `CFBundleCopyBundleLocalizations` discovery. When `.lproj` dirs are
    // added (or when upgrading from v1), invalidate LaunchServices `.csstore` and
    // SpringBoard's cached icon label bitmaps so Home Screen labels localize too.
    let lproj_repaired = repair_missing_loctable_lproj_dirs(ios_root);
    if lproj_repaired {
        clear_springboard_label_caches(&var_dir);
    }

    // 4. DataMigration completion plists (matching SystemVersion.plist ProductBuildVersion)
    seed_migration_plists(ios_root, &mobile_prefs);

    // 5. Persona manifest keybag (version 1, empty dict) if absent
    let persona_kb = keybags.join("persona.kb");
    if !persona_kb.is_file() {
        let mut pdict = plist::Dictionary::new();
        pdict.insert(
            "UsePersonaManifestVersion".into(),
            plist::Value::Integer(1.into()),
        );
        pdict.insert(
            "UsePersonaGenerationID".into(),
            plist::Value::Integer(1.into()),
        );
        pdict.insert(
            "UserPersonaDictionary".into(),
            plist::Value::Dictionary(plist::Dictionary::new()),
        );
        let _ = plist::Value::Dictionary(pdict).to_file_binary(&persona_kb);
    }

    // 5b. Stage installed user guest HAPs into `/private/var/containers/Bundle/Application/<UUID>`
    // and ensure matching Data containers exist; invalidate `.csstore` whenever the set changes.
    let guest_apps_changed = sync_installed_guest_apps(ios_root, &var_dir);

    // 6. Heal stale/empty LaunchServices `.csstore` databases (single-pass streaming scan).
    let targets_json = std::fs::read_to_string(
        ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json"),
    )
    .unwrap_or_default();
    let has_collections_poster = [
        "System/Library/ExtensionKit/Extensions/CollectionsPoster.appex",
        "System/Cryptexes/OS/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex",
    ]
    .iter()
    .any(|rel| ios_root.join(rel).exists())
        || targets_json.contains("CollectionsPoster");
    let has_mercury_poster = [
        "System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex",
        "System/Cryptexes/OS/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex",
    ]
    .iter()
    .any(|rel| ios_root.join(rel).exists())
        || targets_json.contains("MercuryPosterExtension");
    let has_poster_appex_on_disk = has_collections_poster || has_mercury_poster;
    heal_stale_launchservices_csstore(
        &var_dir,
        has_poster_appex_on_disk,
        has_collections_poster,
        is_watchos,
        guest_apps_changed || lproj_repaired,
    );

    // 7. Ensure PosterBoard / wallpaper / statusbar daemons are not left disabled
    // in a pre-existing `private/var/db/com.apple.xpc.launchd/disabled.plist`.
    let disabled_plist = var_dir.join("db/com.apple.xpc.launchd/disabled.plist");
    if disabled_plist.is_file() {
        if let Ok(plist::Value::Dictionary(mut dict)) = plist::Value::from_file(&disabled_plist) {
            let mut changed = false;
            for label in [
                "com.apple.dasd",
                "com.apple.nanoregistryd",
                "com.apple.nanoregistrylaunchd",
                "com.apple.pluginkit.pkd",
                "com.apple.extensionkitservice",
                "com.apple.springboard.SBRendererService",
                "com.apple.assistivetouchd",
                "com.apple.PosterBoard",
                "com.apple.systemstatusd",
                "com.apple.mediaremoted",
                "com.apple.donotdisturbd",
            ] {
                if dict.remove(label).is_some() {
                    changed = true;
                }
            }
            if changed {
                let _ = plist::Value::Dictionary(dict).to_file_xml(&disabled_plist);
            }
        }
    }

    // 7b. Disable iOS built-in AssistiveTouch when it was previously auto-seeded
    // by Harmonios (`AssistiveTouchEnabledByiTunes == true`). Harmonios now
    // renders its own zero-slot ArkUI AssistiveTouch floating ball, reclaiming
    // `assistivetouchd`'s VA slot and RAM while still respecting manual user
    // toggles in iOS Settings.
    let ax_plist = mobile_prefs.join("com.apple.Accessibility.plist");
    if let Ok(plist::Value::Dictionary(mut ax_dict)) = plist::Value::from_file(&ax_plist) {
        let was_auto_seeded = ax_dict
            .get("AssistiveTouchEnabledByiTunes")
            .and_then(plist::Value::as_boolean)
            .unwrap_or(false);
        if was_auto_seeded {
            for key in [
                "AssistiveTouchEnabled",
                "AssistiveTouchEnabledByiTunes",
                "AssistiveTouchUIEnabled",
            ] {
                ax_dict.insert(key.into(), plist::Value::Boolean(false));
            }
            let _ = plist::Value::Dictionary(ax_dict).to_file_binary(&ax_plist);
        }
    }

    // 7c. Move optional auto-removable wallpaper proxy apps out of `/Applications`
    // into `/private/var/staged_system_apps/.pruned` so PosterBoard never spawns
    // a 7-extension boot burst while keeping `CollectionsPoster` & `MercuryPoster`.
    let apps_dir = ios_root.join("Applications");
    let pruned_dir = var_dir.join("staged_system_apps/.pruned");
    for proxy_app in [
        "AegirProxyApp.app",
        "EmojiPoster.app",
        "GradientPoster.app",
        "KaleidoscopePosterApp.app",
        "PridePosterApp.app",
        "UnityPosterApp.app",
        "WeatherPosterApp.app",
    ] {
        let src = apps_dir.join(proxy_app);
        if src.exists() {
            let _ = std::fs::create_dir_all(&pruned_dir);
            let dst = pruned_dir.join(proxy_app);
            if dst.exists() {
                let _ = std::fs::remove_dir_all(&dst);
            }
            let _ = std::fs::rename(&src, &dst);
        }
    }

    // 7d. Move non-Home-Screen background widget `.appex`es out of
    // `/Applications/*.app/PlugIns` into `/private/var/staged_system_apps/.pruned_widgets`
    // so `chronod` does not trigger a 46-widget 20s retry storm against the
    // single-process VPM 48-slot VA limit during boot. Keep Home Screen widgets
    // (`WeatherWidget`, `CalendarWidgetExtension`), Control Center controls, and
    // wallpaper poster extensions intact.
    let pruned_widgets_dir = var_dir.join("staged_system_apps/.pruned_widgets");
    let mut pruned_any_widget = false;
    const KEPT_APP_PLUGINS: &[&str] = &[
        "WeatherWidget.appex",
        "CalendarWidgetExtension.appex",
        "BarcodeScannerWidgetExtension.appex",
    ];
    for app_root in [apps_dir.clone(), ios_root.join("System/Applications")] {
        let Ok(app_entries) = std::fs::read_dir(&app_root) else {
            continue;
        };
        for app_entry in app_entries.flatten() {
            let app_path = app_entry.path();
            if app_path.extension().and_then(|e| e.to_str()) != Some("app") {
                continue;
            }
            let plugins_dir = app_path.join("PlugIns");
            let Ok(plugin_entries) = std::fs::read_dir(&plugins_dir) else {
                continue;
            };
            let app_name = app_entry.file_name().to_string_lossy().into_owned();
            for p_entry in plugin_entries.flatten() {
                let p_name = p_entry.file_name().to_string_lossy().into_owned();
                if !p_name.ends_with(".appex") {
                    continue;
                }
                if KEPT_APP_PLUGINS.iter().any(|k| *k == p_name)
                    || p_name.contains("Poster")
                    || (p_name.contains("Control")
                        && !p_name.contains("AdaptiveMusic")
                        && !p_name.contains("LauncherControl"))
                    || p_name.contains("Toggle")
                {
                    continue;
                }
                let lower = p_name.to_ascii_lowercase();
                let is_bg_widget = lower.contains("widget")
                    || lower.contains("launchercontrol")
                    || lower.contains("tipsswift")
                    || lower.contains("newstag")
                    || lower.contains("newstoday")
                    || lower.contains("adaptivemusic")
                    || lower.contains("incallactivities")
                    || lower.contains("findmy");
                if !is_bg_widget {
                    continue;
                }
                let _ = std::fs::create_dir_all(&pruned_widgets_dir);
                let dst = pruned_widgets_dir.join(format!("{app_name}__{p_name}"));
                if dst.exists() {
                    let _ = std::fs::remove_dir_all(&dst);
                }
                if std::fs::rename(p_entry.path(), &dst).is_ok() {
                    pruned_any_widget = true;
                }
            }
        }
    }
    if pruned_any_widget {
        let lsd_caches = var_dir.join("mobile/Library/Caches");
        if let Ok(entries) = std::fs::read_dir(&lsd_caches) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("com.apple.LaunchServices") && name.ends_with(".csstore") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
    }

    // 8. Heal broken/accumulated PosterBoard `PRBPosterExtensionDataStore`.
    heal_poster_extension_data_store(ios_root, &var_dir, has_poster_appex_on_disk);

    // 8b. Unconditionally disable iOS 27 `EnhancedGlass` in IconServices FeatureFlags.
    seed_iconservices_feature_flags(ios_root, &var_dir);
    seed_multitouch_feature_flags(ios_root, &var_dir);

    // 9. Heal or seed Control Center `ModuleConfiguration.plist` and `ControlsIconState.plist`.
    seed_control_center(&var_dir);

    // 10. Automatically invalidate `com.apple.MobileGestalt.plist` whenever the
    // active virtual display geometry or `@2x`/`@3x` backing scale changess
    // reads stale `@3x` cached metrics on an `@2x` framebuffer.
    let dm = crate::darwin::iokit_sim::render_display_metrics();
    let machine = crate::darwin::sysctl::current_machine();
    let board = crate::darwin::sysctl::current_board();
    let (marketing_bytes, base_subtype, island_loc, idiom_bytes) =
        crate::darwin::iokit_sim::device_profile_for_machine(&machine);
    // iPhone Duo (`iPhone19,4` / `V68AP`) uses ArtworkDeviceSubType 2034 on the
    // outer 1398x2034 panel and 2853 on the unfolded 2853x2007 inner panel.
    // Xcode keeps ArtworkDeviceSubType=2034 for both panels; SpringBoard then keeps
    // the compact right-side status bar on the unfolded inner panel as well.
    let subtype = base_subtype;
    let marketing_name = String::from_utf8_lossy(marketing_bytes)
        .trim_end_matches('\0')
        .to_string();
    let idiom = String::from_utf8_lossy(idiom_bytes)
        .trim_end_matches('\0')
        .to_string();
    let has_island = island_loc.is_some();
    let display_key = format!(
        "{}x{}@{}x:{}:",
        dm.render_width, dm.render_height, dm.display_scale, dm.effective_ppi
    );
    let expected_mode = format!("{}{}:sub{}_v7\n", display_key, machine, subtype);
    let mg_mode_stamp = var_dir.join(".mg_cache_mode_v1");
    let prev_mode = std::fs::read_to_string(&mg_mode_stamp).unwrap_or_default();

    let mut mg_files = vec![var_dir.join("mobile/Library/Caches/com.apple.MobileGestalt.plist")];
    if let Ok(entries) = std::fs::read_dir(var_dir.join("containers/Shared/SystemGroup")) {
        for entry in entries.flatten() {
            mg_files.push(
                entry
                    .path()
                    .join("Library/Caches/com.apple.MobileGestalt.plist"),
            );
        }
    }

    if prev_mode != expected_mode {
        // Invalidate stale MobileGestalt caches whenever display geometry, scale,
        // or the simulated device model (e.g. iPad -> iPhone) changes.
        for path in &mg_files {
            if path.is_file() {
                let _ = std::fs::remove_file(path);
            }
        }
        let _ = std::fs::write(&mg_mode_stamp, expected_mode.as_bytes());
    }

    // Patch any existing MobileGestalt cache plist in-place so MarketingProductName,
    // ProductType, HardwareModel, and ArtworkDeviceSubType always match the selected
    // simulated device model (overriding stale base-firmware iPhone 14 Plus entries).
    const PRODUCT_TYPE_KEYS: &[&str] = &[
        "0+nc/Udy4WNG8S+Q7a/s1A",
        "h9jDsbgj7xIVeIQ8S3/X3Q",
        "xNN67KktpWp7syTT3S1BFA",
        "+1TeoctsaQC55zwHZ6MESg",
        "myx96YOqBSDzLwljSYWBiQ",
        "GEsznZwAYGOa1a67QU1Uew",
        "MKE8hwsOxxRCtwBk2aDBZA",
        "G91h5IuJvXISeyngNFqEpg",
    ];
    const HARDWARE_MODEL_KEYS: &[&str] = &[
        "GGIIDN/ANr8X2WrgS6nBYQ",
        "/YYygAofPDbhrwToVsXdeA",
        "oQNDePXjSD1z7W0ddqt9tg",
        "dW5fpt/6HhaTbnK/UqL6cA",
        "ZGraRMW0TsxCvONeeJ5C2w",
        "uCIk6n9Am5fsV2cTjhqFQw",
        "oYicEKzVTz4/CxxE05pEgQ",
        "b4e7mEbjqfewD6oXmo0U5g",
        "yAfB6E2v0++rHtdW7SDg8w",
    ];
    const MARKETING_NAME_KEYS: &[&str] = &[
        "Z/dqyWS6OZTRy10UcmUAhw",
        "bbtR9jQx50Fv5Af/affNtA",
    ];
    for path in &mg_files {
        if !path.is_file() {
            continue;
        }
        if let Ok(mut root) = plist::Value::from_file(path) {
            let mut changed = false;
            if let Some(dict) = root.as_dictionary_mut() {
                if let Some(extra) = dict
                    .get_mut("CacheExtra")
                    .and_then(plist::Value::as_dictionary_mut)
                {
                    if let Some(traits) = extra
                        .get_mut("oPeik/9e8lQWMszEjbPzng")
                        .and_then(plist::Value::as_dictionary_mut)
                    {
                        let prev_sub = traits
                            .get("ArtworkDeviceSubType")
                            .and_then(plist::Value::as_signed_integer)
                            .unwrap_or(-1);
                        if prev_sub != i64::from(subtype) {
                            traits.insert(
                                "ArtworkDeviceSubType".to_string(),
                                plist::Value::Integer(i64::from(subtype).into()),
                            );
                            changed = true;
                        }
                        if traits
                            .get("ArtworkDeviceProductDescription")
                            .and_then(plist::Value::as_string)
                            != Some(marketing_name.as_str())
                        {
                            traits.insert(
                                "ArtworkDeviceProductDescription".to_string(),
                                plist::Value::String(marketing_name.clone()),
                            );
                            changed = true;
                        }
                        if traits
                            .get("ArtworkDeviceIdiom")
                            .and_then(plist::Value::as_string)
                            != Some(idiom.as_str())
                        {
                            traits.insert(
                                "ArtworkDeviceIdiom".to_string(),
                                plist::Value::String(idiom.clone()),
                            );
                            changed = true;
                        }
                    }
                    if machine == "iPhone19,4" {
                        // QuartzCore AppleDisplay reads MGCopyAnswer("DisplayExtendedProperties")
                        // (obfuscated key pR+R7mU9EhKaQ/yQNzP/9w) as an array of dicts indexed
                        // by IOMFB `primary` (0 = active main, 1 = secondary).
                        let inner_main = dm.render_width > dm.render_height;
                        let rot_deg = 0.0;
                        let surf_type = if inner_main { 2 } else { 1 };
                        let mut d0 = plist::Dictionary::new();
                        d0.insert("DisplayRotation".into(), plist::Value::Real(rot_deg));
                        d0.insert("DeviceSurfaceType".into(), plist::Value::Integer(surf_type.into()));
                        let mut d1 = plist::Dictionary::new();
                        d1.insert("DisplayRotation".into(), plist::Value::Real(rot_deg));
                        d1.insert("DeviceSurfaceType".into(), plist::Value::Integer(surf_type.into()));
                        let desired = plist::Value::Array(vec![
                            plist::Value::Dictionary(d0),
                            plist::Value::Dictionary(d1),
                        ]);
                        if extra.get("pR+R7mU9EhKaQ/yQNzP/9w") != Some(&desired) {
                            extra.insert("pR+R7mU9EhKaQ/yQNzP/9w".to_string(), desired);
                            changed = true;
                        }
                    }
                    if extra.get("YlEtTtHlNesRBMal1CqRaA")
                        != Some(&plist::Value::Boolean(has_island))
                    {
                        extra.insert(
                            "YlEtTtHlNesRBMal1CqRaA".to_string(),
                            plist::Value::Boolean(has_island),
                        );
                        changed = true;
                    }
                    for &key in MARKETING_NAME_KEYS {
                        if extra.get(key).and_then(plist::Value::as_string)
                            != Some(marketing_name.as_str())
                        {
                            extra.insert(
                                key.to_string(),
                                plist::Value::String(marketing_name.clone()),
                            );
                            changed = true;
                        }
                    }
                    for &key in PRODUCT_TYPE_KEYS {
                        if extra.get(key).and_then(plist::Value::as_string)
                            != Some(machine.as_str())
                        {
                            extra.insert(
                                key.to_string(),
                                plist::Value::String(machine.clone()),
                            );
                            changed = true;
                        }
                    }
                    for &key in HARDWARE_MODEL_KEYS {
                        if extra.get(key).and_then(plist::Value::as_string)
                            != Some(board.as_str())
                        {
                            extra.insert(
                                key.to_string(),
                                plist::Value::String(board.clone()),
                            );
                            changed = true;
                        }
                    }
                    for (_k, v) in extra.iter_mut() {
                        if let Some(s) = v.as_string() {
                            if s == "iPhone14,8" && machine != "iPhone14,8" {
                                *v = plist::Value::String(machine.clone());
                                changed = true;
                            } else if s == "D28AP" && board != "D28AP" {
                                *v = plist::Value::String(board.clone());
                                changed = true;
                            } else if s == "iPhone 14 Plus" && marketing_name != "iPhone 14 Plus" {
                                *v = plist::Value::String(marketing_name.clone());
                                changed = true;
                            }
                        }
                    }
                }
            }
            if changed {
                let _ = root.to_file_binary(path);
            }
        }
    }
}

/// Normalize a BCP-47 host language tag (e.g. `zh-Hans-CN`, `zh_CN`, `en-Latn-US`)
/// into the canonical Apple `AppleLanguages` tag format.
fn normalize_apple_language_tag(raw: &str, host_region: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip POSIX encoding/modifiers such as `.UTF-8` or `@calendar=...`.
    let base = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .split('@')
        .next()
        .unwrap_or(trimmed)
        .replace('_', "-");
    let parts: Vec<&str> = base.split('-').filter(|s| !s.is_empty()).collect();
    let lang = parts.first()?.to_ascii_lowercase();
    if !lang.chars().all(|c| c.is_ascii_alphabetic()) || lang.len() < 2 {
        return None;
    }
    let mut script: Option<String> = None;
    let mut region: Option<String> = None;
    for part in &parts[1..] {
        if part.len() == 4 && part.chars().all(|c| c.is_ascii_alphabetic()) {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                let mut s = String::with_capacity(4);
                s.push(first.to_ascii_uppercase());
                for c in chars {
                    s.push(c.to_ascii_lowercase());
                }
                script = Some(s);
            }
        } else if part.len() == 2 && part.chars().all(|c| c.is_ascii_alphabetic()) {
            region = Some(part.to_ascii_uppercase());
        }
    }
    let reg = region.or_else(|| {
        let r = host_region.trim().to_ascii_uppercase();
        (r.len() == 2 && r.chars().all(|c| c.is_ascii_alphabetic())).then_some(r)
    });
    if lang == "zh" {
        let sc = script.unwrap_or_else(|| match reg.as_deref() {
            Some("TW") | Some("HK") | Some("MO") => "Hant".to_string(),
            _ => "Hans".to_string(),
        });
        return Some(match reg {
            Some(r) => format!("zh-{sc}-{r}"),
            None => format!("zh-{sc}"),
        });
    }
    if let Some(r) = reg {
        Some(format!("{lang}-{r}"))
    } else {
        Some(lang)
    }
}

/// Derive a safe iOS `AppleLocale` identifier (e.g. `zh_CN`, `zh_TW`, `en_US`)
/// from the host's primary language tag and region.
fn derive_apple_locale(primary_lang: &str, host_region: &str) -> String {
    let lang = primary_lang
        .split('-')
        .next()
        .unwrap_or("en")
        .to_ascii_lowercase();
    let tag_region = primary_lang
        .split('-')
        .skip(1)
        .find(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_alphabetic()))
        .map(|p| p.to_ascii_uppercase());
    let region = if host_region.len() == 2 && host_region.chars().all(|c| c.is_ascii_alphabetic()) {
        host_region.to_ascii_uppercase()
    } else if let Some(r) = tag_region {
        r
    } else if lang == "zh" {
        if primary_lang.contains("Hant") {
            "TW".to_string()
        } else {
            "CN".to_string()
        }
    } else {
        "US".to_string()
    };
    format!("{lang}_{region}")
}

fn parse_host_locale_json(raw: &str) -> (String, String, Vec<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (String::new(), String::new(), Vec::new());
    };
    let locale = val
        .get("locale")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let region = val
        .get("region")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let languages = val
        .get("languages")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    (locale, region, languages)
}

/// Resolve default `AppleLocale` and `AppleLanguages` for first boot from
/// HarmonyOS host metadata (`host_locale.json` written by `HarmoniosSimulatorAbility`),
/// falling back to `HM_HOST_LOCALE` / `HM_HOST_REGION` / `HM_HOST_LANGUAGES` env vars
/// and finally `en_US` / `["en-US"]`.
fn resolve_default_host_locale_and_languages(ios_root: &Path) -> (String, Vec<String>) {
    let json_path = ios_root.join("System/Library/Caches/harmonios/host_locale.json");
    let (mut locale_raw, mut region_raw, mut langs_raw) = std::fs::read_to_string(&json_path)
        .ok()
        .map(|s| parse_host_locale_json(&s))
        .unwrap_or_default();

    if locale_raw.is_empty() {
        locale_raw = std::env::var("HM_HOST_LOCALE").unwrap_or_default();
    }
    if region_raw.is_empty() {
        region_raw = std::env::var("HM_HOST_REGION").unwrap_or_default();
    }
    if langs_raw.is_empty() {
        if let Ok(env_langs) = std::env::var("HM_HOST_LANGUAGES") {
            langs_raw = env_langs
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
    }

    let mut apple_langs: Vec<String> = Vec::new();
    for raw in (!locale_raw.is_empty())
        .then_some(locale_raw.as_str())
        .into_iter()
        .chain(langs_raw.iter().take(2).map(String::as_str))
    {
        if let Some(tag) = normalize_apple_language_tag(raw, &region_raw) {
            if !apple_langs.iter().any(|existing| existing == &tag) {
                apple_langs.push(tag);
            }
        }
    }

    if apple_langs.is_empty() {
        return ("en_US".to_string(), vec!["en-US".to_string()]);
    }
    let apple_locale = derive_apple_locale(&apple_langs[0], &region_raw);
    if !apple_langs.iter().any(|t| t == "en" || t.starts_with("en-")) {
        apple_langs.push("en".to_string());
    }
    (apple_locale, apple_langs)
}

fn is_valid_locale_key(key: &str) -> bool {
    if key.len() < 2 || key.len() > 16 || key == "LocProvenance" {
        return false;
    }
    let bytes = key.as_bytes();
    if !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

fn repair_bundle_lproj_from_loctables(bundle_dir: &Path) -> u32 {
    let mut created = 0u32;
    let Ok(rd) = std::fs::read_dir(bundle_dir) else {
        return 0;
    };
    let mut loctables = Vec::new();
    let mut has_lproj = false;
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.ends_with(".lproj") && name_str != "Base.lproj" {
            has_lproj = true;
        } else if name_str.ends_with(".loctable") {
            loctables.push(ent.path());
        }
    }
    if has_lproj || loctables.is_empty() {
        return 0;
    }
    // Prefer InfoPlist.loctable -> Localizable.loctable -> first remaining .loctable.
    loctables.sort_by_key(|p| {
        let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
        if n == "InfoPlist.loctable" {
            0
        } else if n == "Localizable.loctable" {
            1
        } else {
            2
        }
    });
    for lt in loctables {
        let Ok(meta) = std::fs::metadata(&lt) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            continue;
        }
        let Ok(val) = plist::Value::from_file(&lt) else {
            continue;
        };
        let Some(dict) = val.as_dictionary() else {
            continue;
        };
        let mut found_any = false;
        for key in dict.keys() {
            if !is_valid_locale_key(key) {
                continue;
            }
            let lproj_dir = bundle_dir.join(format!("{key}.lproj"));
            if !lproj_dir.exists() && std::fs::create_dir(&lproj_dir).is_ok() {
                created += 1;
                found_any = true;
            }
        }
        if found_any {
            break;
        }
    }
    created
}

fn clear_springboard_label_caches(var_dir: &Path) {
    let cache_dir = var_dir.join("mobile/Library/Caches/MappedImageCache");
    let Ok(rd) = std::fs::read_dir(&cache_dir) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with("com.apple.springboard-ContentCache_")
            || name_str.starts_with("com.apple.springboard-LegibilityCache_")
        {
            let _ = std::fs::remove_dir_all(ent.path());
        }
    }
}

fn repair_missing_loctable_lproj_dirs(ios_root: &Path) -> bool {
    let stamp_dir = ios_root.join("System/Library/Caches/harmonios");
    let stamp = stamp_dir.join(".lproj_repaired_v2");
    if stamp.is_file() {
        return false;
    }
    let prev_v1_present = stamp_dir.join(".lproj_repaired_v1").is_file();
    let containers = [
        ("System/Library/CoreServices", ".app"),
        ("System/Library/CoreServices", ".bundle"),
        ("System/Library/PreferenceBundles", ".bundle"),
        ("System/Library/PrivateFrameworks", ".framework"),
        ("System/Library/Frameworks", ".framework"),
        ("Applications", ".app"),
    ];
    let mut created_total = 0u32;
    let mut bundles_scanned = 0u32;
    for (rel, suffix) in containers {
        let dir = ios_root.join(rel);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for ent in rd.flatten() {
            let name = ent.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.ends_with(suffix) {
                continue;
            }
            let path = ent.path();
            if !path.is_dir() {
                continue;
            }
            bundles_scanned += 1;
            created_total += repair_bundle_lproj_from_loctables(&path);
        }
    }
    let _ = std::fs::create_dir_all(&stamp_dir);
    let _ = std::fs::write(
        &stamp,
        format!("bundles_scanned={bundles_scanned} created_lproj_dirs={created_total}\n"),
    );
    created_total > 0 || prev_v1_present
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_csstore_scanner_matches_across_chunk_boundary_and_case() {
        let path = std::env::temp_dir().join(format!(
            "hm_vpm_csstore_scan_{}.csstore",
            std::process::id()
        ));
        // Place needles right across the 64 KiB chunk boundary with mixed casing.
        let mut data = vec![b'x'; 65530];
        data.extend_from_slice(b"COM.APPLE.SPRINGBOARD");
        data.extend_from_slice(&vec![b'y'; 65520]);
        data.extend_from_slice(b"com.apple.PosterKit.Provider");
        data.extend_from_slice(&vec![b'z'; 100]);
        data.extend_from_slice(b"collectionsposter");
        std::fs::write(&path, &data).unwrap();

        assert!(file_contains_all_ascii_icase(
            &path,
            &[
                b"com.apple.springboard",
                b"com.apple.posterkit.provider",
                b"CollectionsPoster",
            ]
        ));
        assert!(!file_contains_all_ascii_icase(
            &path,
            &[
                b"com.apple.springboard",
                b"MercuryPosterExtension",
            ]
        ));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn guest_app_discovery_stages_containers_invalidates_csstore_and_cleans_up() {
        let base = std::env::temp_dir().join(format!(
            "hm_vpm_guest_apps_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let ios_root = base.join("files/ios-root");
        let var_dir = ios_root.join("private/var");
        let lsd_caches = var_dir.join("mobile/Library/Caches");
        let installd_mi = var_dir.join("installd/Library/MobileInstallation");
        std::fs::create_dir_all(&lsd_caches).unwrap();
        std::fs::create_dir_all(&installd_mi).unwrap();

        let csstore = lsd_caches.join("com.apple.LaunchServices-6031-v2.csstore");
        let last_build = installd_mi.join("LastBuildInfo.plist");
        std::fs::write(&csstore, b"com.apple.springboard").unwrap();
        std::fs::write(&last_build, b"dummy").unwrap();

        // Stage a guest HAP under `<base>/haps/guest_candycru_c873d106/files/apps/candycrushsaga.app`.
        let guest_hap = base.join("haps/guest_candycru_c873d106");
        let app_dir = guest_hap.join("files/apps/candycrushsaga.app");
        std::fs::create_dir_all(&app_dir).unwrap();
        let mut info = plist::Dictionary::new();
        info.insert(
            "CFBundleIdentifier".into(),
            plist::Value::String("com.midasplayer.apps.candycrushsaga".into()),
        );
        info.insert(
            "CFBundleExecutable".into(),
            plist::Value::String("candycrushsaga".into()),
        );
        plist::Value::Dictionary(info)
            .to_file_xml(app_dir.join("Info.plist"))
            .unwrap();
        std::fs::write(app_dir.join("candycrushsaga"), b"\xcf\xfa\xed\xfe").unwrap();

        // Also place a legacy `/Applications/candycrushsaga.app` host-bind to verify cleanup.
        let legacy_apps = ios_root.join("Applications");
        std::fs::create_dir_all(&legacy_apps).unwrap();
        write_host_bind_link(
            &legacy_apps.join("candycrushsaga.app"),
            &app_dir.to_string_lossy(),
        );

        // 1. First boot: discovers Candy Crush, stages Bundle + Data containers, invalidates `.csstore`.
        seed_simulator_boot_preferences(&ios_root);

        let expected_uuid = deterministic_bundle_uuid("com.midasplayer.apps.candycrushsaga");
        assert_eq!(expected_uuid.len(), 36);
        assert_eq!(
            expected_uuid,
            deterministic_bundle_uuid("com.midasplayer.apps.candycrushsaga")
        );

        let bundle_container = var_dir
            .join("containers/Bundle/Application")
            .join(&expected_uuid);
        let staged_link = bundle_container.join("candycrushsaga.app");
        assert_eq!(
            read_host_bind_target(&staged_link).as_deref(),
            Some(app_dir.to_string_lossy().as_ref())
        );

        let bundle_meta = plist::Value::from_file(
            bundle_container.join(".com.apple.mobile_container_manager.metadata.plist"),
        )
        .unwrap()
        .into_dictionary()
        .unwrap();
        assert_eq!(
            bundle_meta
                .get("MCMMetadataContentClass")
                .and_then(plist::Value::as_signed_integer),
            Some(1)
        );
        assert_eq!(
            bundle_meta
                .get("MCMMetadataIdentifier")
                .and_then(plist::Value::as_string),
            Some("com.midasplayer.apps.candycrushsaga")
        );
        assert_eq!(
            bundle_meta
                .get("MCMMetadataUUID")
                .and_then(plist::Value::as_string),
            Some(expected_uuid.as_str())
        );
        assert!(bundle_meta
            .get("MCMMetadataInfo")
            .and_then(plist::Value::as_dictionary)
            .is_some());

        let data_container = var_dir
            .join("mobile/Containers/Data/Application")
            .join(&expected_uuid);
        for sub in ["Documents", "Library/Caches", "Library/Preferences", "tmp"] {
            assert!(data_container.join(sub).is_dir(), "missing data subdir {sub}");
        }
        let data_meta = plist::Value::from_file(
            data_container.join(".com.apple.mobile_container_manager.metadata.plist"),
        )
        .unwrap()
        .into_dictionary()
        .unwrap();
        assert_eq!(
            data_meta
                .get("MCMMetadataContentClass")
                .and_then(plist::Value::as_signed_integer),
            Some(2)
        );
        assert_eq!(
            data_meta
                .get("MCMMetadataIdentifier")
                .and_then(plist::Value::as_string),
            Some("com.midasplayer.apps.candycrushsaga")
        );
        assert_eq!(
            data_meta
                .get("MCMMetadataUUID")
                .and_then(plist::Value::as_string),
            Some(expected_uuid.as_str())
        );

        // Legacy `/Applications` host-bind removed, `.csstore` + `LastBuildInfo.plist` invalidated.
        assert!(!legacy_apps.join("candycrushsaga.app").exists());
        assert!(!csstore.exists(), "csstore must be invalidated on install");
        assert!(!last_build.exists(), "LastBuildInfo.plist must be removed on install");

        // 2. Second boot with unchanged guest app: `.csstore` must NOT be invalidated.
        std::fs::write(&csstore, b"com.apple.springboard").unwrap();
        seed_simulator_boot_preferences(&ios_root);
        assert!(
            csstore.exists(),
            "csstore must be preserved when guest app set is unchanged"
        );

        // 3. Uninstall guest HAP: stale Bundle container is removed and `.csstore` invalidated.
        std::fs::remove_dir_all(&guest_hap).unwrap();
        seed_simulator_boot_preferences(&ios_root);
        assert!(
            !bundle_container.exists(),
            "stale Bundle container must be removed after guest HAP uninstall"
        );
        assert!(
            !csstore.exists(),
            "csstore must be invalidated when guest HAP is uninstalled"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn host_locale_defaults_inject_zh_hans_cn_and_preserve_existing_user_prefs() {
        let base = std::env::temp_dir().join(format!(
            "hm_vpm_locale_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ios_root = base.join("ios-root");
        let cache_dir = ios_root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::write(
            cache_dir.join("host_locale.json"),
            r#"{"locale":"zh-Hans-CN","region":"CN","languages":["zh-Hans-CN","en-Latn-US"]}"#,
        )
        .unwrap();

        let (locale, langs) = resolve_default_host_locale_and_languages(&ios_root);
        assert_eq!(locale, "zh_CN");
        assert_eq!(langs, vec!["zh-Hans-CN", "en-US"]);

        // First boot seeds host locale defaults.
        seed_simulator_boot_preferences(&ios_root);
        let gp_path = ios_root.join("private/var/mobile/Library/Preferences/.GlobalPreferences.plist");
        let gp = plist::Value::from_file(&gp_path)
            .unwrap()
            .into_dictionary()
            .unwrap();
        assert_eq!(
            gp.get("AppleLocale").and_then(plist::Value::as_string),
            Some("zh_CN")
        );
        assert_eq!(
            gp.get("AppleLanguages")
                .and_then(plist::Value::as_array)
                .and_then(|a| a.first())
                .and_then(plist::Value::as_string),
            Some("zh-Hans-CN")
        );

        // User-chosen preference in Settings must NOT be overwritten on next boot.
        let mut custom = gp;
        custom.insert("AppleLocale".into(), plist::Value::String("ja_JP".into()));
        custom.insert(
            "AppleLanguages".into(),
            plist::Value::Array(vec![plist::Value::String("ja-JP".into())]),
        );
        plist::Value::Dictionary(custom)
            .to_file_binary(&gp_path)
            .unwrap();
        seed_simulator_boot_preferences(&ios_root);
        let gp_after = plist::Value::from_file(&gp_path)
            .unwrap()
            .into_dictionary()
            .unwrap();
        assert_eq!(
            gp_after.get("AppleLocale").and_then(plist::Value::as_string),
            Some("ja_JP")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn loctable_repair_handles_base_lproj_and_invalidates_ls_and_sb_caches() {
        let base = std::env::temp_dir().join(format!(
            "hm_vpm_lproj_v2_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ios_root = base.join("ios-root");
        let app_dir = ios_root.join("Applications/Maps.app");
        std::fs::create_dir_all(app_dir.join("Base.lproj")).unwrap();
        let mut lt = plist::Dictionary::new();
        lt.insert("en".into(), plist::Value::Dictionary(plist::Dictionary::new()));
        lt.insert("zh_CN".into(), plist::Value::Dictionary(plist::Dictionary::new()));
        plist::Value::Dictionary(lt)
            .to_file_binary(&app_dir.join("InfoPlist.loctable"))
            .unwrap();

        let stamp_dir = ios_root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&stamp_dir).unwrap();
        std::fs::write(stamp_dir.join(".lproj_repaired_v1"), "old\n").unwrap();

        let var_dir = ios_root.join("private/var");
        let ls_dir = var_dir.join("mobile/Containers/Data/InternalDaemon/ID/Library/Caches");
        std::fs::create_dir_all(&ls_dir).unwrap();
        let csstore = ls_dir.join("com.apple.LaunchServices-1-v2.csstore");
        let known_good = ls_dir.join("com.apple.LaunchServices-1-v2.csstore.known_good");
        std::fs::write(&csstore, b"stale").unwrap();
        std::fs::write(&known_good, b"stale").unwrap();

        let sb_cache = var_dir.join("mobile/Library/Caches/MappedImageCache");
        let content_cache = sb_cache.join("com.apple.springboard-ContentCache_zh_CN_DefaultCache");
        let legibility_cache = sb_cache.join("com.apple.springboard-LegibilityCache_zh_CN_DefaultCache");
        let wallpaper_cache = sb_cache.join("Wallpaper");
        std::fs::create_dir_all(&content_cache).unwrap();
        std::fs::create_dir_all(&legibility_cache).unwrap();
        std::fs::create_dir_all(&wallpaper_cache).unwrap();

        assert!(repair_missing_loctable_lproj_dirs(&ios_root));
        assert!(app_dir.join("zh_CN.lproj").is_dir());
        assert!(app_dir.join("en.lproj").is_dir());

        // Second run is a no-op.
        assert!(!repair_missing_loctable_lproj_dirs(&ios_root));

        // Cache invalidation clears ContentCache/LegibilityCache and preserves Wallpaper.
        clear_springboard_label_caches(&var_dir);
        assert!(!content_cache.exists());
        assert!(!legibility_cache.exists());
        assert!(wallpaper_cache.is_dir());

        heal_stale_launchservices_csstore(&var_dir, false, false, false, true);
        assert!(!csstore.exists());
        assert!(!known_good.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn tv_guest_home_button_preserves_user_settings() {
        let dir = std::env::temp_dir().join(format!("hm-tv-button-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("com.apple.PineBoardServices.plist");
        seed_tv_button(&dir);
        let mut prefs = plist::Value::from_file(&path).unwrap().into_dictionary().unwrap();
        assert_eq!(prefs["WatchListButtonEnabled"].as_boolean(), Some(false));
        prefs.insert("WatchListButtonEnabled".into(), true.into());
        plist::Value::Dictionary(prefs.clone()).to_file_binary(&path).unwrap();
        seed_tv_button(&dir);
        assert_eq!(plist::Value::from_file(&path).unwrap().into_dictionary(), Some(prefs));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watchos_boot_prep_seeds_nanobuddy_and_checks_carousel_csstore() {
        let base = std::env::temp_dir().join(format!(
            "hm_vpm_watchos_test_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let ios_root = base.join("ios-root");
        let core = ios_root.join("System/Library/CoreServices");
        std::fs::create_dir_all(&core).unwrap();
        let mut sv = plist::Dictionary::new();
        sv.insert("ProductName".into(), plist::Value::String("Watch OS".into()));
        sv.insert("ProductVersion".into(), plist::Value::String("27.2".into()));
        sv.insert("ProductBuildVersion".into(), plist::Value::String("24S118".into()));
        plist::Value::Dictionary(sv)
            .to_file_binary(core.join("SystemVersion.plist"))
            .unwrap();
        assert!(is_watchos_root(&ios_root));

        seed_simulator_boot_preferences(&ios_root);
        let nb = plist::Value::from_file(
            ios_root.join("private/var/mobile/Library/Preferences/com.apple.nanobuddy.plist"),
        )
        .unwrap()
        .into_dictionary()
        .unwrap();
        assert_eq!(nb.get("ForceNoBuddy").and_then(plist::Value::as_boolean), Some(true));
        assert_eq!(nb.get("SetupDone").and_then(plist::Value::as_boolean), Some(true));

        let _ = std::fs::remove_dir_all(&base);
    }
}
