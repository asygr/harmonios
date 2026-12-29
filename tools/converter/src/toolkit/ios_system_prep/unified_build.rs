use super::super::{cache_pack, hap_repack, ipsw_fs, macho, Result};
use super::config::{
    extract_full_rootfs_from_readers, max_bytes_for_rootfs_entry, should_skip_rootfs_entry,
    write_rootfs_extract_stamp, SIMULATOR_ROOT_FILES,
};
use super::launchd_staging::{
    framework_file, pac_strip_simulator_standalone_plugins, prepare_ios_data_volume_and_launchd,
    prune_launchd_cache_and_collect_programs, stage_and_collect_system_app_execs,
    stage_framework_binary, stage_system_apps,
};
use super::patches_registry::{
    install_iokit_registry_to_root, resolve_quartzcore_windowserver_patches_with_reader,
};
use super::rootfs_browser::save_rootfs_manifest_from_dir;
use super::simulator_prep::{
    compile_daemons_parallel, find_device_tree_member_in_ipsw, try_extract_from_readers,
    PreparedIosSystemManifest,
};
use super::tar_shard::{
    needs_local_ios_root_stage, RootfsShardCallback, StreamingTarShardWriter,
    UnifiedEnvBuildResult,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};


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
pub(super) fn build_unified_environment_from_ipsw_streaming_impl<'a>(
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

