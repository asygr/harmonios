use super::super::{
    cache_pack, elf_builder, hap_repack, ipsw_fs, macho, Result,
};
use super::config::{
    extract_full_rootfs_from_readers, write_rootfs_extract_stamp, EXTRA_BOOT_DAEMON_PATHS,
    ROOTFS_FULL_UPGRADE_TOKEN, SIMULATOR_ROOT_FILES,
};
use super::launchd_staging::{
    framework_file, pac_strip_simulator_standalone_plugins, prepare_ios_data_volume_and_launchd,
    stage_and_collect_system_app_execs,
};
use super::patches_registry::{
    decode_device_tree_bytes, install_iokit_registry_to_root,
    resolve_quartzcore_windowserver_patches_with_reader, QuartzCorePatchSpec,
};
use harmonios_format::iokit_registry::{parse_device_tree, TvGuest};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use zip::ZipArchive;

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

pub(super) fn make_system_soname(guest_path: &str, used: &mut BTreeSet<String>) -> String {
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

pub(super) fn try_extract_from_readers(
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

pub(super) fn extract_tree_from_readers(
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

pub(super) fn find_device_tree_member_in_ipsw(ipsw_path: &Path) -> Result<(String, Vec<u8>)> {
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

pub(super) type CompiledDaemonEntry = (String, PathBuf, SystemTargetEntry);
pub(super) type CompiledDaemonList = Vec<(String, PathBuf)>;
pub(super) type DaemonCompileSlot = Option<Result<Option<CompiledDaemonEntry>>>;

/// Read `MemAvailable` (in MiB) from `/proc/meminfo` on Linux/HarmonyOS so
/// heavy IPSW compilation steps can throttle concurrency under tight RAM.
pub(super) fn available_ram_mb() -> Option<u64> {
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
pub(super) fn daemon_compile_worker_count(total_bins: usize) -> usize {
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
pub(super) fn compile_daemons_parallel(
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

