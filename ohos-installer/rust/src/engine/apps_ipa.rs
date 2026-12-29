use super::util::{
    ceil_char_boundary, floor_char_boundary, format_local_like_timestamp, local_cpu_isa_summary,
    parse_all_guest_bundle_modules, write_uncompressed_ustar, ExportedLogInfo,
};
use super::{DeviceStatus, OhosInstallerEngine, DEFAULT_VERSION_CODE};
use harmonios_converter::toolkit::hap_repack::{
    read_guest_hap_identity, repack_guest_hap, vm_slot_hsp_modules,
};
use harmonios_converter::toolkit::ipsw_fs::SYSTEM_APP_CATALOG;
use harmonios_converter::toolkit::{CANCELLED_ERR, IOSCACHE_STAMP_NAME};
use harmonios_installer_core::native_sign::sign_hap_native;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

impl OhosInstallerEngine {
    pub(super) fn run_install_system_apps_with_progress(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        pct_start: u8,
        pct_end: u8,
    ) -> Result<String, String> {
        let ids_csv = "system_all";
        let force_reinstall = false;
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let sysroot = self.sysroot_dir();
        let cache_so = sysroot.join("libhm_ioscache.so");
        let tmpl_guest = self.templates_dir.join("guest-shell-unsigned.hap");
        if !tmpl_guest.is_file() {
            return Err(format!("缺少内置 Guest 模板: {}", tmpl_guest.display()));
        }

        let cache_info = sysroot.join("cache-info.json");
        let data_pack = sysroot.join("cache-data.pack");
        if cache_info.is_file() {
            std::env::set_var("HM_CACHE_INFO", &cache_info);
        }
        if data_pack.is_file() {
            std::env::set_var("HM_CACHE_DATA_PACK", &data_pack);
        }

        let version_code = if dev.version_code > 0 {
            dev.version_code
        } else {
            DEFAULT_VERSION_CODE
        };
        let installed_bids: std::collections::HashSet<String> = dev
            .installed_apps
            .iter()
            .map(|a| a.bundle_id.to_ascii_lowercase())
            .collect();

        let requested_tokens: Vec<String> = ids_csv
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let want_recommended = requested_tokens.is_empty()
            || requested_tokens.iter().any(|t| t == "recommended");
        let want_system_all = requested_tokens.iter().any(|t| t == "system_all");
        let want_all = want_system_all || requested_tokens.iter().any(|t| t == "all");
        let home_only = requested_tokens.len() == 1 && requested_tokens[0] == "ios_home";

        struct InstallTarget {
            name: String,
            source_path: PathBuf,
        }

        let mut targets: Vec<InstallTarget> = Vec::new();
        let mut skipped: usize = 0;

        // 1. Optional bundled iOS Home (skipped when `system_all` is requested)
        let include_home = !want_system_all
            && (want_recommended
                || requested_tokens.iter().any(|t| t == "all" || t == "ios_home"));
        if include_home {
            let home_ipa = self.templates_dir.join("HarmoniosHome.ipa");
            if home_ipa.is_file() {
                let already = installed_bids.contains("fun.oboard.harmonios.home");
                if !already || force_reinstall || home_only {
                    targets.push(InstallTarget {
                        name: "iOS Home 桌面".into(),
                        source_path: home_ipa,
                    });
                } else {
                    skipped += 1;
                }
            } else if home_only {
                return Err("安装器未内置 HarmoniosHome.ipa，请重新打包安装器".into());
            }
        }

        // 2. Extracted IPSW System Apps
        let sys_apps_dir = sysroot.join("system_apps");
        for spec in SYSTEM_APP_CATALOG {
            let selected = want_all
                || (want_recommended && spec.recommended)
                || requested_tokens.iter().any(|t| t == spec.id || t.eq_ignore_ascii_case(spec.bundle_id));
            if !selected {
                continue;
            }
            let app_path = sys_apps_dir.join(spec.app_dir);
            if !app_path.join("Info.plist").is_file() {
                continue;
            }
            let already = installed_bids.contains(&spec.bundle_id.to_ascii_lowercase());
            if already && !force_reinstall {
                skipped += 1;
                continue;
            }
            targets.push(InstallTarget {
                name: spec.display_name.into(),
                source_path: app_path,
            });
        }

        if targets.is_empty() {
            if skipped > 0 {
                return Ok(format!("选中的 {skipped} 个应用均已安装，无需重复安装"));
            }
            return Err("没有找到可安装的应用（请先导入固件或从固件提取系统应用）".into());
        }

        let total = targets.len();
        let t_batch = std::time::Instant::now();
        let work = self.work_dir().join("sysapps_batch");
        let _ = fs::remove_dir_all(&work);
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        // Pipelined producer-consumer: producer repacks + signs app N+1 on a worker
        // thread while the consumer thread installs app N via HDC, cutting total wall time ~45%!
        struct PreparedHap {
            idx: usize,
            name: String,
            bundle_id: String,
            module_name: String,
            signed_hap: PathBuf,
            prep_secs: f64,
        }

        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<PreparedHap, (String, String)>>(2);
        let work_prod = work.clone();
        let signing_prod = signing.clone();
        let tmpl_prod = tmpl_guest.clone();
        let cache_prod = cache_so.clone();
        let bundle_prod = bundle.clone();
        let cancel_prod = Arc::clone(&self.job_cancel);

        let producer = std::thread::spawn(move || {
            for (idx, target) in targets.into_iter().enumerate() {
                if cancel_prod.load(Ordering::Relaxed) {
                    break;
                }
                let t0 = std::time::Instant::now();
                let unsigned = work_prod.join(format!("sys-{ts}-{idx}-unsigned.hap"));
                let signed = work_prod.join(format!("sys-{ts}-{idx}-signed.hap"));
                let repacked = match repack_guest_hap(
                    &tmpl_prod,
                    &target.source_path,
                    &cache_prod,
                    &bundle_prod,
                    version_code,
                    &unsigned,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = fs::remove_file(&unsigned);
                        let _ = tx.send(Err((target.name, e)));
                        continue;
                    }
                };
                if let Err(e) = sign_hap_native(&signing_prod, &unsigned, &signed) {
                    let _ = fs::remove_file(&unsigned);
                    let _ = fs::remove_file(&signed);
                    let _ = tx.send(Err((target.name, e)));
                    continue;
                }
                let _ = fs::remove_file(&unsigned);
                if tx
                    .send(Ok(PreparedHap {
                        idx,
                        name: target.name,
                        bundle_id: repacked.bundle_id,
                        module_name: repacked.module_name,
                        signed_hap: signed,
                        prep_secs: t0.elapsed().as_secs_f64(),
                    }))
                    .is_err()
                {
                    break;
                }
            }
        });

        let mut ok_count = 0usize;
        let mut failures: Vec<String> = Vec::new();

        let pct_span = pct_end.saturating_sub(pct_start).max(1) as usize;
        self.force_stop_target_bundle(&dev.addr);
        for item in rx {
            if self.job_cancel.load(Ordering::Relaxed) {
                let _ = fs::remove_dir_all(&work);
                return Err(CANCELLED_ERR.to_string());
            }
            match item {
                Ok(prep) => {
                    let pct = (pct_start as usize + ((prep.idx * pct_span) / total.max(1)))
                        .min(pct_end as usize) as u8;
                    self.set_progress(
                        pct,
                        format!(
                            "正在安装系统应用 ({}/{total}) {} · 已用 {:.1}s",
                            prep.idx + 1,
                            prep.name,
                            t_batch.elapsed().as_secs_f64()
                        ),
                    );
                    let t_inst = std::time::Instant::now();
                    let pstr = prep.signed_hap.to_string_lossy().to_string();
                    let inst_res = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr]);
                    let _ = fs::remove_file(&prep.signed_hap);
                    match inst_res {
                        Ok(out) if out.to_ascii_lowercase().contains("install bundle successfully") => {
                            ok_count += 1;
                            self.push_log(format!(
                                "[{}/{total}] {} 成功 (转换 {:.1}s + 安装 {:.1}s)",
                                prep.idx + 1,
                                prep.name,
                                prep.prep_secs,
                                t_inst.elapsed().as_secs_f64()
                            ));
                            self.uninstall_duplicate_guest_modules(
                                &dev.addr,
                                &bundle,
                                &prep.bundle_id,
                                &prep.module_name,
                            );
                        }
                        Ok(out) => {
                            let msg = format!("{}: {}", prep.name, out.trim());
                            self.push_log(format!("失败: {msg}"));
                            failures.push(msg);
                        }
                        Err(e) => {
                            let msg = format!("{}: {e}", prep.name);
                            self.push_log(format!("失败: {msg}"));
                            failures.push(msg);
                        }
                    }
                }
                Err((name, e)) => {
                    let msg = format!("{name}: {e}");
                    self.push_log(format!("转换失败: {msg}"));
                    failures.push(msg);
                }
            }
        }
        let _ = producer.join();
        let _ = fs::remove_dir_all(&work);

        self.set_progress(pct_end, "正在刷新设备应用列表...");
        let _ = self.refresh_device(&dev.addr);

        let elapsed = t_batch.elapsed().as_secs_f64();
        if ok_count == 0 && !failures.is_empty() {
            return Err(format!("安装失败: {}", failures.join("; ")));
        }
        let mut summary = format!("已完成 {ok_count}/{total} 个应用安装（耗时 {elapsed:.1}s）");
        if skipped > 0 {
            summary.push_str(&format!("，跳过 {skipped} 个已安装"));
        }
        if !failures.is_empty() {
            summary.push_str(&format!("，{} 个失败", failures.len()));
        }
        Ok(summary)
    }

    pub fn start_install_ipa(
        self: &Arc<Self>,
        ipa_path: String,
        launch: bool,
    ) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("请先连接本机无线调试".into());
        }
        let _ = self.signing_material()?;
        let cache_so = self.sysroot_dir().join("libhm_ioscache.so");
        if !cache_so.is_file() {
            return Err("本地缺少 libhm_ioscache.so，请先前往「安装环境」一键安装运行环境".into());
        }
        self.begin_job("install-ipa", "正在准备安装包...")?;

        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.run_install_ipa_inner(&dev.addr, Path::new(&ipa_path), launch);
            engine.finish_job(res);
        });
        Ok(())
    }

    pub(super) fn uninstall_duplicate_guest_modules(
        &self,
        addr: &str,
        host_bundle: &str,
        bundle_id: &str,
        keep_module: &str,
    ) {
        let target_bid = bundle_id.trim();
        if target_bid.is_empty() {
            return;
        }
        let Ok(dump) = self.run_hdc(Some(addr), &["shell", "bm", "dump", "-n", host_bundle]) else {
            return;
        };
        for (mod_name, bid) in parse_all_guest_bundle_modules(&dump) {
            if bid == target_bid && mod_name != keep_module && mod_name.starts_with("guest_") {
                self.push_log(format!(
                    "removing previous module {mod_name} for {target_bid}"
                ));
                match self.run_hdc(
                    Some(addr),
                    &["shell", "bm", "uninstall", "-n", host_bundle, "-m", &mod_name],
                ) {
                    Ok(out) => {
                        self.push_log(format!("uninstall {mod_name}: {}", out.trim()));
                    }
                    Err(e) => {
                        self.push_log(format!("warn: failed to remove old module {mod_name}: {e}"));
                    }
                }
            }
        }
    }

    pub(super) fn run_install_ipa_inner(
        self: &Arc<Self>,
        addr: &str,
        ipa_path: &Path,
        launch: bool,
    ) -> Result<String, String> {
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let sysroot = self.sysroot_dir();
        let cache_so = sysroot.join("libhm_ioscache.so");
        let tmpl_guest = self.templates_dir.join("guest-shell-unsigned.hap");
        if !tmpl_guest.is_file() {
            return Err(format!("缺少内置 Guest 模板: {}", tmpl_guest.display()));
        }

        // Point harmonios-converter's cache loader at on-device sysroot metadata
        let cache_info = sysroot.join("cache-info.json");
        let data_pack = sysroot.join("cache-data.pack");
        if cache_info.is_file() {
            std::env::set_var("HM_CACHE_INFO", &cache_info);
        }
        if data_pack.is_file() {
            std::env::set_var("HM_CACHE_DATA_PACK", &data_pack);
        }

        let version_code = self
            .device
            .lock()
            .ok()
            .map(|d| d.version_code)
            .filter(|&v| v > 0)
            .unwrap_or(DEFAULT_VERSION_CODE);

        let work = self.work_dir().join("ipa");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let unsigned_hap = work.join(format!("guest-{ts}-unsigned.hap"));
        let signed_hap = work.join(format!("guest-{ts}-signed.hap"));

        let ext = ipa_path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "hap" || ext == "hsp" {
            let prebuilt_id = if ext == "hap" {
                read_guest_hap_identity(ipa_path).ok()
            } else {
                None
            };
            if let Some((ref mod_name, ref bid, ref app_name, ref abil_name)) = prebuilt_id {
                if let Ok(mut job) = self.job.lock() {
                    job.module_name = mod_name.clone();
                    job.bundle_id = bid.clone();
                    job.app_name = app_name.clone();
                    job.ability_name = abil_name.clone();
                }
            }
            let signed_pkg = work.join(format!("prebuilt-{ts}-signed.{ext}"));
            self.set_progress(65, "正在签名预打包模块...");
            sign_hap_native(&signing, ipa_path, &signed_pkg)?;
            self.force_stop_target_bundle(addr);
            self.set_progress(82, "正在安装到设备...");
            let pstr = signed_pkg.to_string_lossy().to_string();
            let out = self.run_hdc(Some(addr), &["install", "-r", &pstr])?;
            let _ = fs::remove_file(&signed_pkg);
            self.push_log(format!("prebuilt {ext} install: {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                return Err(format!("安装预打包模块失败: {}", out.trim()));
            }
            if let Some((ref mod_name, ref bid, _, _)) = prebuilt_id {
                if !bid.is_empty() && !mod_name.is_empty() {
                    self.uninstall_duplicate_guest_modules(addr, &bundle, bid, mod_name);
                }
            }
            let _ = self.refresh_device(addr);
            self.set_progress(100, "预打包模块安装成功");
            return Ok("预打包模块安装成功".to_string());
        }

        let t_start = std::time::Instant::now();
        self.set_progress(15, "正在转换并打包应用...");
        let hook_engine = Arc::clone(self);
        harmonios_converter::toolkit::set_progress_hook(Some(Arc::new(move |pct, msg| {
            hook_engine.set_progress(pct.clamp(15, 63) as u8, msg);
        })));
        let repacked_res = repack_guest_hap(
            &tmpl_guest,
            ipa_path,
            &cache_so,
            &bundle,
            version_code,
            &unsigned_hap,
        );
        harmonios_converter::toolkit::set_progress_hook(None);
        let repacked = repacked_res?;
        harmonios_converter::toolkit::cache::clear_memo();
        if let Ok(mut job) = self.job.lock() {
            job.bundle_id = repacked.bundle_id.clone();
            job.app_name = repacked.app_name.clone();
            job.module_name = repacked.module_name.clone();
            job.ability_name = repacked.ability_name.clone();
        }
        let repack_ms = t_start.elapsed().as_millis();
        self.push_log(format!(
            "repack {} done in {:.2}s (target.so={} MB)",
            repacked.app_name,
            repack_ms as f64 / 1000.0,
            repacked.target_so_bytes / (1024 * 1024)
        ));

        let t_sign = std::time::Instant::now();
        self.set_progress(65, format!("正在签名 {}...", repacked.app_name));
        sign_hap_native(&signing, &unsigned_hap, &signed_hap)?;
        let _ = fs::remove_file(&unsigned_hap);
        self.push_log(format!(
            "sign {} done in {:.2}s",
            repacked.app_name,
            t_sign.elapsed().as_secs_f64()
        ));

        let t_inst = std::time::Instant::now();
        self.force_stop_target_bundle(addr);
        self.set_progress(82, "正在安装到设备...");
        let pstr = signed_hap.to_string_lossy().to_string();
        let out = self.run_hdc(Some(addr), &["install", "-r", &pstr])?;
        if ipa_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("cli-"))
        {
            if ipa_path.is_dir() {
                let _ = fs::remove_dir_all(ipa_path);
            } else {
                let _ = fs::remove_file(ipa_path);
            }
        }
        self.push_log(format!(
            "install guest ({:.2}s, total {:.2}s): {}",
            t_inst.elapsed().as_secs_f64(),
            t_start.elapsed().as_secs_f64(),
            out.trim()
        ));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            let _ = fs::remove_file(&signed_hap);
            return Err(format!("安装 {} 失败: {}", repacked.app_name, out.trim()));
        }

        // Stage the unpacked .app bundle + manifest.json into the host sandbox
        // AND register its Bundle/Data containers directly inside `ios-root` so
        // both Harmonios and ohos-installer discover the new user app immediately.
        if !repacked.bundle_directory.is_empty() {
            self.set_progress(90, format!("正在注册 {} 到 iOS 根目录...", repacked.app_name));
            if let Err(e) = self.stage_guest_hap_for_vpm(
                addr,
                &bundle,
                &signed_hap,
                &repacked.bundle_id,
                &repacked.module_name,
                &repacked.bundle_directory,
                &work,
            ) {
                self.push_log(format!("warn: VPM bundle staging skipped: {e}"));
            }
        }
        let _ = fs::remove_file(&signed_hap);

        // Remove any legacy/duplicate guest_* modules sharing the same iOS bundle ID
        // (e.g. older installs whose module name included a binary SHA-256 suffix).
        self.uninstall_duplicate_guest_modules(
            addr,
            &bundle,
            &repacked.bundle_id,
            &repacked.module_name,
        );

        let _ = self.refresh_device(addr);
        if launch {
            self.set_progress(95, format!("正在启动 {}...", repacked.app_name));
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "aa",
                    "start",
                    "-b",
                    &bundle,
                    "-m",
                    &repacked.module_name,
                    "-a",
                    &repacked.ability_name,
                ],
            );
        }
        Ok(format!("{} 安装成功", repacked.app_name))
    }

    /// Stage a newly installed guest HAP's `.app` bundle + `manifest.json` into
    /// `data/storage/el2/base/haps/<module_name>/files/apps/<bundle_directory>`
    /// so `DiscoverInstalledGuestAppsLocked` in the VPM simulator immediately
    /// maps `/Applications/<bundle_directory>` -> `libhm_target_<module_name>.so`,
    /// and cache `target/icon.png` into the installer's local `guest-icons/` dir.
    pub(super) fn stage_guest_hap_for_vpm(
        &self,
        addr: &str,
        host_bundle: &str,
        hap_path: &Path,
        bundle_id: &str,
        module_name: &str,
        bundle_directory: &str,
        work_dir: &Path,
    ) -> Result<(), String> {
        let stage_root = work_dir.join(format!("vpm-stage-{module_name}"));
        let _ = fs::remove_dir_all(&stage_root);
        fs::create_dir_all(&stage_root).map_err(|e| e.to_string())?;

        let hap_file = fs::File::open(hap_path).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(std::io::BufReader::new(hap_file))
            .map_err(|e| format!("open guest HAP: {e}"))?;

        let mut files_to_tar: Vec<(PathBuf, String)> = Vec::new();
        let bundle_prefix = "resources/rawfile/target/bundle/";

        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().to_string();
            if name == "resources/rawfile/target/icon.png" {
                let mut icon_bytes = Vec::new();
                if std::io::Read::read_to_end(&mut entry, &mut icon_bytes).is_ok()
                    && icon_bytes.len() > 8
                    && &icon_bytes[0..8] == b"\x89PNG\r\n\x1a\n"
                {
                    let icons_dir = self.files_dir.join("guest-icons");
                    let _ = fs::create_dir_all(&icons_dir);
                    let _ = fs::write(icons_dir.join(format!("{module_name}.png")), &icon_bytes);
                    if !bundle_id.is_empty() {
                        let _ = fs::write(
                            icons_dir.join(crate::ios_root_apps::sanitize_icon_filename(bundle_id)),
                            &icon_bytes,
                        );
                    }
                    // Also include icon.png inside staged bundle so Harmonios can read it too.
                    let icon_dst = stage_root.join("icon.png");
                    if fs::write(&icon_dst, &icon_bytes).is_ok() {
                        files_to_tar.push((icon_dst, "icon.png".to_string()));
                    }
                }
                continue;
            }
            let rel_opt = if name == "resources/rawfile/target/manifest.json" {
                Some("manifest.json".to_string())
            } else {
                name.strip_prefix(bundle_prefix).map(|s| s.to_string())
            };
            let Some(rel) = rel_opt else {
                continue;
            };
            if rel.is_empty() || rel.starts_with('/') || rel.contains("..") {
                continue;
            }
            let dst = stage_root.join(&rel);
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = fs::File::create(&dst).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
            files_to_tar.push((dst, rel));
        }

        if files_to_tar.is_empty() {
            let _ = fs::remove_dir_all(&stage_root);
            return Ok(());
        }

        let tar_path = work_dir.join(format!("vpm-stage-{module_name}.tar"));
        let tar_res = write_uncompressed_ustar(&tar_path, &files_to_tar);
        let _ = fs::remove_dir_all(&stage_root);
        tar_res?;

        let remote_dir = format!("data/storage/el2/base/haps/{module_name}/files/apps/{bundle_directory}");
        let remote_tar = format!("data/storage/el2/base/files/.vpm-stage-{module_name}.tar");
        let lstr = tar_path.to_string_lossy().to_string();
        let send_res = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", host_bundle, &lstr, &remote_tar],
        );
        let _ = fs::remove_file(&tar_path);
        let send_out = send_res?;
        if send_out.contains("[Fail]") {
            return Err(format!("push VPM stage tar failed: {}", send_out.trim()));
        }

        let unpack_cmd = format!(
            "mkdir -p '{remote_dir}' && tar -xmof '{remote_tar}' -C '{remote_dir}' && rm -f '{remote_tar}'"
        );
        let unpack_out = self.run_hdc(Some(addr), &["shell", "-b", host_bundle, &unpack_cmd])?;
        if unpack_out.contains("[Fail]") {
            return Err(format!("unpack VPM stage tar failed: {}", unpack_out.trim()));
        }
        self.push_log(format!("staged VPM bundle -> {remote_dir}"));

        // Register immediately in `ios-root/private/var/containers/Bundle/Application/<UUID>/`
        // + Data container so `ios-root` reflects the newly installed user app right away.
        if !bundle_id.is_empty() && bundle_directory != "HarmoniosHome.app" {
            let uuid = crate::ios_root_apps::deterministic_bundle_uuid(bundle_id);
            let mcm_stage = work_dir.join(format!("iosroot-ctr-{module_name}"));
            let _ = fs::remove_dir_all(&mcm_stage);
            let b_rel = format!("private/var/containers/Bundle/Application/{uuid}");
            let d_rel = format!("private/var/mobile/Containers/Data/Application/{uuid}");
            let b_dir = mcm_stage.join(&b_rel);
            let d_dir = mcm_stage.join(&d_rel);
            fs::create_dir_all(&b_dir).map_err(|e| e.to_string())?;
            fs::create_dir_all(&d_dir).map_err(|e| e.to_string())?;

            let mut link_bytes = Vec::from(crate::ios_root_apps::HM_HOST_LINK_MAGIC);
            link_bytes.extend_from_slice(
                format!("/data/storage/el2/base/haps/{module_name}/files/apps/{bundle_directory}")
                    .as_bytes(),
            );
            let link_file = b_dir.join(bundle_directory);
            fs::write(&link_file, &link_bytes).map_err(|e| e.to_string())?;
            let b_meta_bytes =
                crate::ios_root_apps::build_mcm_metadata_plist_bytes(1, bundle_id, &uuid)?;
            let b_meta_file = b_dir.join(".com.apple.mobile_container_manager.metadata.plist");
            fs::write(&b_meta_file, &b_meta_bytes).map_err(|e| e.to_string())?;
            let d_meta_bytes =
                crate::ios_root_apps::build_mcm_metadata_plist_bytes(2, bundle_id, &uuid)?;
            let d_meta_file = d_dir.join(".com.apple.mobile_container_manager.metadata.plist");
            fs::write(&d_meta_file, &d_meta_bytes).map_err(|e| e.to_string())?;

            let ctr_files = vec![
                (link_file, format!("{b_rel}/{bundle_directory}")),
                (
                    b_meta_file,
                    format!("{b_rel}/.com.apple.mobile_container_manager.metadata.plist"),
                ),
                (
                    d_meta_file,
                    format!("{d_rel}/.com.apple.mobile_container_manager.metadata.plist"),
                ),
            ];
            let ctr_tar = work_dir.join(format!("iosroot-ctr-{module_name}.tar"));
            let ctr_res = write_uncompressed_ustar(&ctr_tar, &ctr_files);
            let _ = fs::remove_dir_all(&mcm_stage);
            if ctr_res.is_ok() {
                let remote_ctr_tar = format!("data/storage/el2/base/files/.iosroot-ctr-{module_name}.tar");
                let lctr = ctr_tar.to_string_lossy().to_string();
                let send_ctr = self.run_hdc(
                    Some(addr),
                    &["file", "send", "-b", host_bundle, &lctr, &remote_ctr_tar],
                );
                let _ = fs::remove_file(&ctr_tar);
                if let Ok(out) = send_ctr {
                    if !out.contains("[Fail]") {
                        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
                        let cmd = format!(
                            "mkdir -p '{active_root_dev}/{b_rel}' '{active_root_dev}/{d_rel}/Documents' '{active_root_dev}/{d_rel}/Library/Caches' '{active_root_dev}/{d_rel}/Library/Preferences' '{active_root_dev}/{d_rel}/tmp' && tar -xmof '{remote_ctr_tar}' -C '{active_root_dev}' && rm -f '{remote_ctr_tar}' '{active_root_dev}'/private/var/mobile/Library/Caches/*.csstore '{active_root_dev}'/private/var/db/lsd/*.csstore"
                        );
                        let _ = self.run_hdc(Some(addr), &["shell", "-b", host_bundle, &cmd]);
                        self.push_log(format!(
                            "registered {active_root_dev} user container -> {b_rel}/{bundle_directory}"
                        ));
                    }
                }
            } else {
                let _ = fs::remove_file(&ctr_tar);
            }
        }
        Ok(())
    }

    pub fn launch_app(
        &self,
        module_name: &str,
        ability_name: &str,
        bundle_id: &str,
    ) -> Result<String, String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("无线调试未连接".into());
        }
        let bundle = self.target_bundle();
        let target_module = if !bundle_id.is_empty() {
            "harmonios"
        } else {
            module_name
        };
        let target_ability = if !bundle_id.is_empty() {
            "HarmoniosAbility"
        } else {
            ability_name
        };
        if !target_module.is_empty() && !target_ability.is_empty() {
            if target_module == "harmonios" && target_ability == "HarmoniosAbility" {
                let active_root = self.active_vm_root_rel();
                let active_os = self.active_vm_os_type();
                let (cache_mod, systm_mod) = vm_slot_hsp_modules(&active_root);
                // Force-stop before switching VM instances so the host process loads
                // the target VM's isolated `ioscache` / `iossystm` HSP cleanly.
                let cur_vm_json = self
                    .run_hdc(
                        Some(&dev.addr),
                        &[
                            "shell",
                            "-b",
                            &bundle,
                            "cat data/storage/el2/base/files/active_vm.json 2>/dev/null",
                        ],
                    )
                    .unwrap_or_default();
                let desired_root_param = if Self::is_primary_root_rel(&active_root) {
                    String::new()
                } else {
                    active_root.clone()
                };
                if !cur_vm_json.is_empty()
                    && (!cur_vm_json.contains(&format!("\"cacheModule\":\"{cache_mod}\""))
                        || !cur_vm_json.contains(&format!("\"rootDir\":\"{desired_root_param}\"")))
                {
                    self.force_stop_target_bundle(&dev.addr);
                }
                let mut args = vec![
                    "shell",
                    "aa",
                    "start",
                    "-b",
                    &bundle,
                    "-m",
                    target_module,
                    "-a",
                    target_ability,
                    "--ps",
                    "vmOsType",
                    &active_os,
                    "--ps",
                    "vmCacheModule",
                    &cache_mod,
                    "--ps",
                    "vmSystmModule",
                    &systm_mod,
                ];
                if !desired_root_param.is_empty() {
                    args.push("--ps");
                    args.push("vmRootDir");
                    args.push(&desired_root_param);
                }
                if !bundle_id.is_empty() {
                    args.push("--ps");
                    args.push("bundleId");
                    args.push(bundle_id);
                    args.push("--ps");
                    args.push("targetBundleId");
                    args.push(bundle_id);
                }
                return self.run_hdc(Some(&dev.addr), &args);
            }
            let args = vec![
                "shell",
                "aa",
                "start",
                "-b",
                &bundle,
                "-m",
                target_module,
                "-a",
                target_ability,
            ];
            return self.run_hdc(Some(&dev.addr), &args);
        }
        let args = vec!["shell", "aa", "start", "-b", &bundle, "-a", "HarmoniosAbility"];
        self.run_hdc(Some(&dev.addr), &args)
    }

    pub fn uninstall_app(
        &self,
        module_name: &str,
        bundle_id: &str,
        container_uuid: &str,
    ) -> Result<String, String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("无线调试未连接".into());
        }
        let mut resolved_mod = module_name.trim().to_string();
        let mut resolved_bid = bundle_id.trim().to_string();
        let mut resolved_uuid = container_uuid.trim().to_string();

        if let Some(found) = dev.installed_apps.iter().find(|a| {
            (!resolved_bid.is_empty() && a.bundle_id == resolved_bid)
                || (!resolved_mod.is_empty() && a.module_name == resolved_mod)
                || (!resolved_uuid.is_empty() && a.container_uuid == resolved_uuid)
        }) {
            if !found.removable || found.category == "system" {
                return Err("系统应用不可卸载".into());
            }
            if resolved_mod.is_empty() {
                resolved_mod = found.module_name.clone();
            }
            if resolved_bid.is_empty() {
                resolved_bid = found.bundle_id.clone();
            }
            if resolved_uuid.is_empty() {
                resolved_uuid = found.container_uuid.clone();
            }
        }

        if resolved_uuid.is_empty() && !resolved_bid.is_empty() {
            resolved_uuid = crate::ios_root_apps::deterministic_bundle_uuid(&resolved_bid);
        }
        if resolved_mod.is_empty() && resolved_uuid.is_empty() {
            return Err("仅支持卸载用户安装的应用".into());
        }

        let bundle = self.target_bundle();
        let mut out = String::new();

        // 1. Uninstall HarmonyOS guest_* module if backed by one (or matching bundleId in bm dump).
        let mut mods_to_remove: Vec<String> = Vec::new();
        if resolved_mod.starts_with("guest_") {
            mods_to_remove.push(resolved_mod.clone());
        } else if !resolved_bid.is_empty() {
            if let Ok(dump) = self.run_hdc(Some(&dev.addr), &["shell", "bm", "dump", "-n", &bundle]) {
                for (m, bid) in parse_all_guest_bundle_modules(&dump) {
                    if bid == resolved_bid && m.starts_with("guest_") && !mods_to_remove.contains(&m) {
                        mods_to_remove.push(m);
                    }
                }
            }
        }
        for mod_name in &mods_to_remove {
            let res = self.run_hdc(
                Some(&dev.addr),
                &["shell", "bm", "uninstall", "-n", &bundle, "-m", mod_name],
            )?;
            let low = res.to_ascii_lowercase();
            if low.contains("error:") || low.contains("failed") || low.contains("[fail]") {
                return Err(format!("卸载失败: {}", res.trim()));
            }
            out = res;
            let _ = fs::remove_file(self.files_dir.join("guest-icons").join(format!("{mod_name}.png")));
            let _ = self.run_hdc(
                Some(&dev.addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    &format!("rm -rf 'data/storage/el2/base/haps/{mod_name}/files/apps'"),
                ],
            );
        }

        // 2. Remove the user app's container under `ios-root/private/var/containers/Bundle/Application/<UUID>`
        //    and clear LaunchServices `.csstore` caches so iOS SpringBoard updates immediately.
        let active_root_rel = self.active_vm_root_rel();
        let active_root_dev = Self::device_root_path(&active_root_rel);
        let active_icons_dev = Self::device_icons_path(&active_root_rel);
        if !resolved_uuid.is_empty()
            && !resolved_uuid.contains('/')
            && !resolved_uuid.contains("..")
        {
            let rm_cmd = format!(
                "rm -rf '{active_root_dev}/private/var/containers/Bundle/Application/{resolved_uuid}' && rm -f '{active_root_dev}'/private/var/mobile/Library/Caches/*.csstore '{active_root_dev}'/private/var/db/lsd/*.csstore"
            );
            let _ = self.run_hdc(Some(&dev.addr), &["shell", "-b", &bundle, &rm_cmd]);
        }
        if !resolved_bid.is_empty() {
            let icon_file = crate::ios_root_apps::sanitize_icon_filename(&resolved_bid);
            let _ = fs::remove_file(self.local_icons_dir_for(&active_root_rel).join(&icon_file));
            let _ = self.run_hdc(
                Some(&dev.addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    &format!("rm -f '{active_icons_dev}/{icon_file}'"),
                ],
            );
        }
        let _ = self.refresh_device(&dev.addr);
        Ok(out.trim().to_string())
    }

    /// Collect recent diagnostics, installer session logs, `fun.oboard.harmonios`
    /// sandbox GPU/crash logs, and device `hilog` into a single timestamped `.log`
    /// file inside `out_dir` ready for HarmonyOS ShareKit sharing.
    pub fn export_recent_logs(&self, out_dir: &Path) -> Result<ExportedLogInfo, String> {
        let target_dir = if out_dir.as_os_str().is_empty() {
            self.files_dir.join("exported-logs")
        } else {
            out_dir.to_path_buf()
        };
        fs::create_dir_all(&target_dir)
            .map_err(|e| format!("创建日志导出目录失败: {e}"))?;

        // Clean up older exported logs in this directory so storage never accumulates.
        if let Ok(rd) = fs::read_dir(&target_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("harmonios-logs-") && n.ends_with(".log"))
                {
                    let _ = fs::remove_file(&p);
                }
            }
        }

        let snap = self.get_snapshot();
        let bundle = self.target_bundle();
        let dev_addr = snap.device.addr.trim().to_string();
        let hdc_connected = snap.device.connected && !dev_addr.is_empty();

        let stamp = format_local_like_timestamp();
        let file_name = format!("harmonios-logs-{stamp}.log");
        let file_path = target_dir.join(&file_name);

        let mut report = String::with_capacity(256 * 1024);
        report.push_str("============================================================\n");
        report.push_str("Harmonios (果易通) Diagnostic Log Bundle\n");
        report.push_str(&format!("Generated (UTC+8): {stamp}\n"));
        report.push_str("============================================================\n\n");

        report.push_str("=== 1. INSTALLER & COMPONENT SUMMARY ===\n");
        report.push_str(&format!(
            "targetBundle: {}\nbundledVersionCode: {}\ndevice.connected: {}\ndevice.addr: {}\ndevice.model: {}\ndevice.versionCode: {}\nhasLauncher: {}  hasRuntime: {}  hasIoscache: {}  hasIossystm: {}\nioscacheSoReady: {}  templatesReady: {}  signingReady: {} ({})\nfreeBytes: {}  installedApps: {}\n{}\nlastError: {}\n",
            snap.target_bundle,
            snap.bundled_version_code,
            snap.device.connected,
            snap.device.addr,
            snap.device.model,
            snap.device.version_code,
            snap.device.has_launcher,
            snap.device.has_runtime,
            snap.device.has_ioscache,
            snap.device.has_iossystm,
            snap.ioscache_so_ready,
            snap.templates_ready,
            snap.signing_ready,
            snap.signing_summary,
            snap.device.free_bytes,
            snap.device.installed_apps.len(),
            local_cpu_isa_summary(),
            snap.device.last_error
        ));

        report.push_str("\n--- Local Installer sysroot/ markers & key files ---\n");
        let sysroot = self.sysroot_dir();
        for name in [
            "libhm_ioscache.so",
            "libhm_iosboot.so",
            "cache-data.pack",
            "cache-info.json",
            IOSCACHE_STAMP_NAME,
            ".ioscache_overrides_v5_sim56_16k",
            ".ioscache_overrides_v4_fast_svc_16k",
            ".ioscache_overrides_v2",
            ".ioscache_has_fast_svc_v1",
            ".iosboot_v2",
            ".rootfs_manifest.tsv",
        ] {
            let p = sysroot.join(name);
            if let Ok(meta) = fs::metadata(&p) {
                report.push_str(&format!("  [OK] {name} ({} bytes)\n", meta.len()));
            } else {
                report.push_str(&format!("  [--] {name} (missing)\n"));
            }
        }

        report.push_str("\n=== 2. INSTALLER SESSION LOGS ===\n");
        report.push_str(&format!(
            "job: kind={} running={} done={} ok={} progress={}% stage={} error={}\n",
            snap.job.kind,
            snap.job.running,
            snap.job.done,
            snap.job.ok,
            snap.job.progress,
            snap.job.stage,
            snap.job.error
        ));
        if snap.job.logs.is_empty() {
            report.push_str("(no installer job logs in current session)\n");
        } else {
            for line in &snap.job.logs {
                report.push_str(line);
                report.push('\n');
            }
        }

        let mut device_alive = hdc_connected;
        if hdc_connected {
            report.push_str("\n=== 3. DEVICE SYSTEM & PACKAGE INFO ===\n");
            let sys_cmd = format!(
                "date; echo \"MODEL=$(param get const.product.model 2>/dev/null)\"; echo \"OS=$(param get const.product.software.version 2>/dev/null)\"; echo \"API=$(param get const.ohos.apiversion 2>/dev/null)\"; df -h /data 2>/dev/null; grep -E 'MemTotal|MemFree|MemAvailable|SwapTotal|SwapFree' /proc/meminfo 2>/dev/null; echo '---PS---'; ps -ef 2>/dev/null | grep -i harmonios | grep -v grep; echo '---BM---'; bm dump -n '{bundle}' 2>&1 | grep -E 'versionCode|versionName|moduleName|bundleName' | head -n 60"
            );
            match self.run_hdc(Some(&dev_addr), &["shell", &sys_cmd]) {
                Ok(out) => {
                    report.push_str(out.trim_end());
                    report.push('\n');
                }
                Err(e) => {
                    report.push_str(&format!("[collect failed: {e}]\n"));
                    device_alive = self.device.lock().map(|d| d.connected).unwrap_or(false);
                }
            }
        }
        if device_alive {
            report.push_str("\n=== 4. HARMONIOS SANDBOX & GPU/CRASH REPORTS ===\n");
            let sandbox_cmd = concat!(
                "ls -la data/storage/el2/base/files/ 2>/dev/null; ",
                "echo '---SYSROOT---'; ls -la data/storage/el2/base/files/sysroot/ 2>/dev/null | head -n 40; ",
                "echo -n 'IOS_ROOT_APPS='; ls data/storage/el2/base/files/ios-root/Applications 2>/dev/null | wc -l; ",
                "echo -n 'STAGED_APPS='; ls data/storage/el2/base/files/ios-root/private/var/staged_system_apps 2>/dev/null | wc -l; ",
                "if [ -f data/storage/el2/base/files/vk_probe_report.txt ]; then echo '---VK_PROBE_REPORT---'; head -c 32768 data/storage/el2/base/files/vk_probe_report.txt; echo ''; fi; ",
                "if [ -d data/storage/el2/base/files/crash-logs ]; then echo '---CRASH_LOGS---'; ls -lt data/storage/el2/base/files/crash-logs 2>/dev/null | head -n 12; for f in $(ls -t data/storage/el2/base/files/crash-logs 2>/dev/null | head -n 5); do echo \"*** crash-logs/$f ***\"; tail -n 200 \"data/storage/el2/base/files/crash-logs/$f\" 2>/dev/null; done; fi; ",
                "for hd in data/storage/el2/log/hiappevent data/storage/el2/base/files/hiappevent; do if [ -d \"$hd\" ]; then echo \"---HIAPPEVENT_LOGS $hd---\"; ls -ltR \"$hd\" 2>/dev/null | head -n 30; for f in $(ls -t \"$hd\"/*.txt \"$hd\"/*.log \"$hd\"/*.json \"$hd\"/*/*.txt \"$hd\"/*/*.log \"$hd\"/*/*.json 2>/dev/null | head -n 4); do [ -f \"$f\" ] || continue; echo \"*** $f ***\"; head -c 16384 \"$f\" 2>/dev/null; echo ''; done; fi; done; ",
                "if [ -d data/storage/el2/base/files/ios-root/private/var/log ]; then echo '---IOS_VAR_LOG---'; ls -lt data/storage/el2/base/files/ios-root/private/var/log 2>/dev/null | head -n 12; for f in $(ls -t data/storage/el2/base/files/ios-root/private/var/log/*.log* 2>/dev/null | head -n 3); do echo \"*** $f ***\"; tail -n 120 \"$f\" 2>/dev/null; done; fi"
            );
            match self.run_hdc(Some(&dev_addr), &["shell", "-b", &bundle, sandbox_cmd]) {
                Ok(out) => {
                    report.push_str(out.trim_end());
                    report.push('\n');
                }
                Err(e) => report.push_str(&format!("[sandbox collect failed: {e}]\n")),
            }

            report.push_str("\n=== 5A. HILOG (HARMONIOS DOMAIN 0x484d — LAST 1500 LINES) ===\n");
            match self.run_hdc(
                Some(&dev_addr),
                &["shell", "hilog -x -D 0x484d 2>/dev/null | tail -n 1500"],
            ) {
                Ok(out) if !out.trim().is_empty() => {
                    report.push_str(out.trim_end());
                    report.push('\n');
                }
                Ok(_) => report.push_str("(no 0x484d domain hilog lines in current ring buffer)\n"),
                Err(e) => report.push_str(&format!("[hilog 0x484d failed: {e}]\n")),
            }

            report.push_str("\n=== 5B. HILOG (HARMONIOS, GPU, VPM & CRASHES — LAST 2500 LINES) ===\n");
            let hilog_filtered_cmd = concat!(
                "hilog -x 2>/dev/null | grep -iE ",
                "'harmonios|HmSim|HmInstaller|Vpm|SpringBoard|backboardd|PosterBoard|metal2vulkan|Vulkan|VK_ERROR|SPV01|40601000|MUSL-LDSO|DfxFaultLogger|cppcrash|jscrash|appfreeze|SIGSEGV|SIGABRT|SIGTRAP|SIGBUS|SIGILL|exit with signal|Cpp Crash|Fatal|FaultLog|oom|lowmemory|484d|libhm_' ",
                "| grep -vE 'fun\\.oboard\\.harmonios\\.installer/(GRALLOC|MAPPER_SRV|DISP_HDI_BUFF|ImageSource|imageUtils|AceTheme)' ",
                "| tail -n 2500"
            );
            match self.run_hdc(Some(&dev_addr), &["shell", hilog_filtered_cmd]) {
                Ok(out) if !out.trim().is_empty() => {
                    report.push_str(out.trim_end());
                    report.push('\n');
                }
                Ok(_) => report.push_str("(no matching hilog lines found)\n"),
                Err(e) => report.push_str(&format!("[hilog filtered failed: {e}]\n")),
            }

            report.push_str("\n=== 6. HILOG (APP DOMAIN TAIL — LAST 600 LINES) ===\n");
            match self.run_hdc(
                Some(&dev_addr),
                &["shell", "hilog -x -t app 2>/dev/null | tail -n 600"],
            ) {
                Ok(out) if !out.trim().is_empty() => {
                    report.push_str(out.trim_end());
                    report.push('\n');
                }
                Ok(_) => report.push_str("(no app-domain hilog lines)\n"),
                Err(e) => report.push_str(&format!("[hilog app tail failed: {e}]\n")),
            }
        } else {
            report.push_str("\n[无线调试 HDC 未连接或已断开，仅导出安装器本地状态与会话日志。请先在第 1 步重新连接无线调试后再导出，以包含设备 hilog 与果易通崩溃/GPU 报告。]\n");
        }

        // Cap total log bundle to ~4 MiB (keeping header + tail) so ShareKit/IM apps accept it smoothly.
        const MAX_EXPORT_BYTES: usize = 4 * 1024 * 1024;
        if report.len() > MAX_EXPORT_BYTES {
            let head_keep = 64 * 1024;
            let tail_keep = MAX_EXPORT_BYTES - head_keep - 128;
            let head_end = floor_char_boundary(&report, head_keep);
            let tail_start = ceil_char_boundary(&report, report.len().saturating_sub(tail_keep));
            let mut trimmed = String::with_capacity(MAX_EXPORT_BYTES);
            trimmed.push_str(&report[..head_end]);
            trimmed.push_str("\n\n... [middle truncated to stay within 4 MB share limit] ...\n\n");
            trimmed.push_str(&report[tail_start..]);
            report = trimmed;
        }

        fs::write(&file_path, report.as_bytes())
            .map_err(|e| format!("写入日志文件失败: {e}"))?;
        let line_count = report.lines().count();
        let size_bytes = report.len() as u64;

        Ok(ExportedLogInfo {
            path: file_path.to_string_lossy().into_owned(),
            file_name,
            size_bytes,
            line_count,
            hdc_connected: device_alive,
        })
    }
}
