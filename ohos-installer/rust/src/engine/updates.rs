use super::{CachedRootfsBrowser, DeviceStatus, OhosInstallerEngine};
use harmonios_converter::toolkit::apps::factory_reset_sandbox_script;
use harmonios_converter::toolkit::hap_repack::{
    discover_ioscache_ext_parts, repack_base_hap_or_hsp, repack_base_hap_with_label,
    repack_ioscache_ext_hsp_for_module, repack_ioscache_hsp_for_module,
    repack_ioscache_hsp_with_boot, vm_slot_cache_ext_module, vm_slot_hsp_modules, SigningMaterial,
};
use harmonios_converter::toolkit::ios_system_prep::{
    build_iossystm_only_from_ipsw_streaming_for_module,
    build_rootfs_only_from_ipsw_streaming_for_module,
    extract_selected_rootfs_from_ipsw_streaming, normalize_selected_rootfs_prefixes,
    RootfsBrowser, RootfsTreeEntry,
};
use harmonios_converter::toolkit::{
    rebuild_ioscache_from_ipsw, set_cancel_flag, set_progress_hook,
};
use harmonios_installer_core::native_sign::sign_hap_native;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

impl OhosInstallerEngine {
    pub fn start_import_ipsw_and_install_env(
        self: &Arc<Self>,
        ipsw_path: String,
        target_root_dir: String,
        target_label: String,
    ) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("请先连接本机无线调试".into());
        }
        let target_root_rel = Self::normalize_target_root_rel(&target_root_dir)?;
        let label = {
            let trimmed = target_label.trim();
            if trimmed.is_empty() {
                "iOS".to_string()
            } else {
                trimmed.to_string()
            }
        };
        let _ = self.signing_material()?;
        self.close_rootfs_browser();
        self.begin_job("ipsw-env", &format!("准备导入 {label} 固件"))?;

        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.run_import_ipsw_and_install_env_inner(
                &dev.addr,
                Path::new(&ipsw_path),
                &target_root_rel,
                &label,
            );
            engine.refresh_disk_status();
            engine.finish_job(res);
        });
        Ok(())
    }

    pub fn start_update_runtime(self: &Arc<Self>) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("请先连接无线调试".into());
        }
        let _ = self.signing_material()?;
        self.begin_job("update-runtime", "正在准备更新果易通与运行环境...")?;

        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.update_runtime_inner(&dev);
            engine.refresh_disk_status();
            engine.finish_job(res);
        });
        Ok(())
    }

    /// List immediate subdirectories under virtual iOS RootFS path `rel_path` (`""` for `/`)
    /// from an `.ipsw` file (cached across successive expands for instant tree browsing).
    pub fn list_rootfs_dirs(
        &self,
        ipsw_path: &str,
        rel_path: &str,
    ) -> Result<Vec<RootfsTreeEntry>, String> {
        let trimmed = ipsw_path.trim();
        if trimmed.is_empty() {
            return Err("缺少 .ipsw 固件路径".into());
        }
        let mut guard = self
            .rootfs_browser
            .lock()
            .map_err(|_| "RootFS 目录浏览器锁异常".to_string())?;
        let need_open = match guard.as_ref() {
            Some(cached) => cached.key != trimmed,
            None => true,
        };
        if need_open {
            *guard = None;
            let fcs_cache = self.sysroot_dir().join(".fcs_keys");
            let browse_work = self.work_dir().join("rootfs_browse");
            let browser = RootfsBrowser::open(Path::new(trimmed), &fcs_cache, &browse_work)?;
            *guard = Some(CachedRootfsBrowser {
                key: trimmed.to_string(),
                browser,
            });
        }
        guard
            .as_mut()
            .ok_or_else(|| "RootFS 目录浏览器未就绪".to_string())?
            .browser
            .list_subdirs(rel_path)
    }

    /// Release any cached IPSW RootFS browser handle.
    pub fn close_rootfs_browser(&self) {
        if let Ok(mut guard) = self.rootfs_browser.lock() {
            *guard = None;
        }
    }

    /// Update a single environment component without touching the others:
    /// - `"app"`: `harmonios.hap` (主程序，无需 IPSW)
    /// - `"runtime"`: `hmruntime.hsp` (运行库，无需 IPSW)
    /// - `"ioscache"`: `libhm_ioscache.so` + `libhm_iosboot.so` + `cache-data.pack` + `ioscache.hsp` (需要 IPSW)
    /// - `"iossystm"` / `"system"`: 仅重构 `iossystm.hsp` + `launchd`/设备树配置，不重写 RootFS (需要 IPSW)
    /// - `"sysapps"`: 仅重构系统应用 (`/Applications` + `staged_system_apps`) (需要 IPSW)
    /// - `"fonts"`: 仅重构系统字体与着色器资源 (`System/Library/Fonts` + `sysroot`) (需要 IPSW)
    /// - `"rootfs"`: `ios-root` 根文件系统（支持通过 `selected_paths` 仅重构指定目录树）(需要 IPSW)
    pub fn start_update_component(
        self: &Arc<Self>,
        component: String,
        ipsw_path: String,
        selected_paths: Vec<String>,
    ) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("请先连接本机无线调试".into());
        }
        let _ = self.signing_material()?;
        self.close_rootfs_browser();

        let comp = component.trim().to_ascii_lowercase();
        let (job_kind, init_stage) = match comp.as_str() {
            "app" => ("update-app", "准备更新果易通"),
            "runtime" => ("update-runtime", "准备更新运行库"),
            "ioscache" => {
                if ipsw_path.trim().is_empty() {
                    return Err("单独更新 iOS 共享缓存需要选择 .ipsw 固件".into());
                }
                ("update-ioscache", "准备重建共享缓存")
            }
            "iossystm" | "system" => {
                if ipsw_path.trim().is_empty() {
                    return Err("单独重构系统守护进程需要选择 .ipsw 固件".into());
                }
                ("update-iossystm", "准备重建系统守护")
            }
            "sysapps" => {
                if ipsw_path.trim().is_empty() {
                    return Err("单独重构系统应用需要选择 .ipsw 固件".into());
                }
                ("update-sysapps", "准备重建系统应用")
            }
            "fonts" => {
                if ipsw_path.trim().is_empty() {
                    return Err("单独重构字体与系统资源需要选择 .ipsw 固件".into());
                }
                ("update-fonts", "准备重建字体资源")
            }
            "rootfs" => {
                if ipsw_path.trim().is_empty() {
                    return Err("单独更新 RootFS 需要选择 .ipsw 固件".into());
                }
                ("update-rootfs", "准备重建系统镜像")
            }
            other => {
                return Err(format!(
                    "不支持的组件名称 '{other}'，仅支持 app / runtime / ioscache / iossystm / sysapps / fonts / rootfs"
                ));
            }
        };

        self.begin_job(job_kind, init_stage)?;
        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = match comp.as_str() {
                "app" => engine.update_app_only_inner(&dev),
                "runtime" => engine.update_runtime_only_inner(&dev),
                "ioscache" => engine.update_ioscache_only_inner(&dev, Path::new(&ipsw_path)),
                "iossystm" | "system" => {
                    engine.update_iossystm_only_inner(&dev, Path::new(&ipsw_path))
                }
                "sysapps" => engine.update_sysapps_only_inner(&dev, Path::new(&ipsw_path)),
                "fonts" => engine.update_fonts_only_inner(&dev, Path::new(&ipsw_path)),
                "rootfs" => {
                    engine.update_rootfs_only_inner(&dev, Path::new(&ipsw_path), selected_paths)
                }
                _ => Err("不支持的组件".into()),
            };
            engine.refresh_disk_status();
            engine.finish_job(res);
        });
        Ok(())
    }

    pub fn start_factory_reset(self: &Arc<Self>) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected {
            return Err("请先连接无线调试".into());
        }
        self.begin_job("factory-reset", "正在准备恢复出厂设置...")?;

        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.factory_reset_inner(&dev);
            engine.refresh_disk_status();
            engine.finish_job(res);
        });
        Ok(())
    }

    pub(super) fn factory_reset_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
        let bundle = self.target_bundle();
        self.set_progress(15, "正在停止果易通进程...");
        self.force_stop_target_bundle(&dev.addr);
        std::thread::sleep(Duration::from_millis(400));

        self.set_progress(45, "正在清理当前模拟器用户数据、应用容器与系统缓存...");
        let active_root_rel = self.active_vm_root_rel();
        let reset_script = factory_reset_sandbox_script(Some(&active_root_rel));
        let out = self.run_hdc(
            Some(&dev.addr),
            &["shell", "-b", &bundle, &reset_script],
        )?;
        let trimmed = out.trim();
        if !trimmed.is_empty() {
            self.push_log(format!("factory-reset: {trimmed}"));
        }
        if trimmed.contains("FACTORY_RESET_NO_IOS_ROOT") {
            return Err("未找到 iOS 运行环境目录 (ios-root)，请先安装完整运行环境".into());
        }
        if !trimmed.contains("FACTORY_RESET_OK") {
            return Err(format!("恢复出厂设置失败: {trimmed}"));
        }

        self.set_progress(85, "正在刷新设备状态与应用列表...");
        let _ = self.refresh_device(&dev.addr);
        Ok("已恢复出厂设置（已保留系统固件与缓存，下次打开果易通将重新初始化 iOS）".into())
    }

    pub(super) fn force_stop_target_bundle(&self, addr: &str) {
        let bundle = self.target_bundle();
        if let Ok(out) = self.run_hdc(Some(addr), &["shell", "aa", "force-stop", &bundle]) {
            let trimmed = out.trim();
            if !trimmed.is_empty() {
                self.push_log(format!("force-stop {bundle}: {trimmed}"));
            }
        }
    }

    /// Ensures `<bundle>/data/storage/el2/base/files` exists without leaving `InstallerAbility`
    /// in the background where HarmonyOS `SUSPEND_MANAGER` freezes long transfers after 30s.
    pub(super) fn ensure_target_sandbox_dir(&self, addr: &str, bundle: &str) {
        let probe = self
            .run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    "test -d data/storage/el2/base/files && echo EXISTS",
                ],
            )
            .unwrap_or_default();
        if probe.contains("EXISTS") {
            return;
        }
        let _ = self.run_hdc(
            Some(addr),
            &["shell", "aa", "start", "-a", "HarmoniosAbility", "-b", bundle],
        );
        std::thread::sleep(Duration::from_millis(800));
        // Bring InstallerAbility right back to foreground so the installer isn't frozen mid-transfer.
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "aa",
                "start",
                "-b",
                "fun.oboard.harmonios.installer",
                "-m",
                "entry",
                "-a",
                "InstallerAbility",
            ],
        );
    }

    pub(super) fn uninstall_stale_ioscache_ext_hsps(
        &self,
        addr: &str,
        bundle: &str,
        cache_mod: &str,
        max_kept_part: usize,
    ) {
        let start_part = max_kept_part.max(1) + 1;
        for part_idx in start_part..=4 {
            let ext_mod = vm_slot_cache_ext_module(cache_mod, part_idx);
            let _ = self.run_hdc(
                Some(addr),
                &["shell", "bm", "uninstall", "-n", bundle, "-m", &ext_mod],
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn sync_ioscache_ext_hsps(
        &self,
        addr: &str,
        sysroot: &Path,
        work: &Path,
        tmpl_ioscache: &Path,
        signing: &SigningMaterial,
        bundle: &str,
        version_code: u32,
        cache_mod: &str,
        base_progress: u8,
    ) -> Result<(), String> {
        let ext_parts = discover_ioscache_ext_parts(sysroot);
        let mut max_part = 1usize;
        for (part_idx, ext_so) in &ext_parts {
            max_part = max_part.max(*part_idx);
            let ext_mod = vm_slot_cache_ext_module(cache_mod, *part_idx);
            let unsigned_hsp = work.join(format!("{ext_mod}-unsigned.hsp"));
            let signed_hsp = work.join(format!("{ext_mod}-signed.hsp"));
            self.check_job_cancelled()?;
            self.set_progress(
                base_progress,
                format!("正在打包扩展缓存 ({ext_mod}.hsp)..."),
            );
            repack_ioscache_ext_hsp_for_module(
                tmpl_ioscache,
                ext_so,
                bundle,
                version_code,
                cache_mod,
                *part_idx,
                &unsigned_hsp,
            )?;
            self.set_progress(
                base_progress.saturating_add(1),
                format!("正在签名扩展缓存 ({ext_mod}.hsp)..."),
            );
            sign_hap_native(signing, &unsigned_hsp, &signed_hsp)?;
            let _ = fs::remove_file(&unsigned_hsp);
            self.check_job_cancelled().inspect_err(|_| {
                let _ = fs::remove_file(&signed_hsp);
            })?;
            self.set_progress(
                base_progress.saturating_add(2),
                format!("正在安装扩展缓存 ({ext_mod}.hsp)..."),
            );
            let pstr = signed_hsp.to_string_lossy().to_string();
            let out = self.run_hdc(Some(addr), &["install", "-r", &pstr])?;
            let _ = fs::remove_file(&signed_hsp);
            self.push_log(format!("install {ext_mod}.hsp: {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                return Err(format!("安装 {ext_mod}.hsp 失败: {}", out.trim()));
            }
        }
        self.uninstall_stale_ioscache_ext_hsps(addr, bundle, cache_mod, max_part);
        Ok(())
    }

    pub(super) fn update_runtime_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let sysroot = self.sysroot_dir();
        let work = self.work_dir().join("env");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;

        let tmpl_ioscache = self.templates_dir.join("ioscache-shell-unsigned.hsp");
        let tmpl_runtime = self.templates_dir.join("hmruntime-unsigned.hsp");
        let tmpl_entry = self.templates_dir.join("harmonios-unsigned.hap");
        for p in [&tmpl_runtime, &tmpl_entry] {
            if !p.is_file() {
                return Err(format!("缺少内置运行环境模板: {}", p.display()));
            }
        }

        let (bundled_vc, bundled_fp) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 && dev.has_ioscache {
            dev.version_code
        } else {
            bundled_vc
        };

        let need_boot_ioscache = !sysroot.join(".ioscache_has_fast_svc_v1").is_file();
        let mut install_queue: Vec<(u8, &str, PathBuf)> = Vec::new();
        if !dev.has_ioscache || need_boot_ioscache {
            let cache_so = sysroot.join("libhm_ioscache.so");
            if !cache_so.is_file() || !tmpl_ioscache.is_file() {
                return Err("缺少系统缓存 (ioscache)，请前往「安装环境」选择 .ipsw 一键安装".into());
            }
            let boot_so = self.ensure_iosboot_so(Some(&dev.addr))?;
            self.set_progress(15, "正在打包系统缓存与引导库 (ioscache.hsp)...");
            let ioscache_unsigned = work.join("ioscache-unsigned.hsp");
            repack_ioscache_hsp_with_boot(
                &tmpl_ioscache,
                &cache_so,
                Some(&boot_so),
                &bundle,
                target_bms_vc,
                &ioscache_unsigned,
            )?;
            self.set_progress(35, "正在签名 ioscache.hsp...");
            let ioscache_signed = work.join("ioscache-signed.hsp");
            sign_hap_native(&signing, &ioscache_unsigned, &ioscache_signed)?;
            let _ = fs::remove_file(&ioscache_unsigned);
            install_queue.push((60, "ioscache.hsp", ioscache_signed));
        }

        // In-place runtime/launcher upgrade: align hmruntime.hsp & harmonios.hap to the
        // device's existing BMS versionCode so BMS updates them cleanly in ~4s without
        // touching the 2.3 GB ioscache.hsp or wiping any installed guest_* modules.
        let runtime_unsigned = work.join("hmruntime-unsigned.hsp");
        let entry_unsigned = work.join("harmonios-unsigned.hap");
        let runtime_signed = work.join("hmruntime-signed.hsp");
        let entry_signed = work.join("harmonios-signed.hap");

        self.set_progress(25, "正在准备新版运行环境 (hmruntime.hsp)...");
        let runtime_src = if target_bms_vc != bundled_vc {
            repack_base_hap_or_hsp(&tmpl_runtime, &bundle, target_bms_vc, &runtime_unsigned)?;
            runtime_unsigned.as_path()
        } else {
            tmpl_runtime.as_path()
        };
        self.set_progress(45, "正在签名新版运行环境 (hmruntime.hsp)...");
        sign_hap_native(&signing, runtime_src, &runtime_signed)?;
        let _ = fs::remove_file(&runtime_unsigned);

        self.set_progress(58, "正在准备并签名新版果易通主程序 (harmonios.hap)...");
        let primary_label = self.active_vm_display_name();
        let entry_src = if target_bms_vc != bundled_vc
            || bundle != "fun.oboard.harmonios"
            || primary_label.is_some()
        {
            repack_base_hap_with_label(
                &tmpl_entry,
                &bundle,
                target_bms_vc,
                primary_label.as_deref(),
                &entry_unsigned,
            )?;
            entry_unsigned.as_path()
        } else {
            tmpl_entry.as_path()
        };
        sign_hap_native(&signing, entry_src, &entry_signed)?;
        let _ = fs::remove_file(&entry_unsigned);

        install_queue.push((75, "hmruntime.hsp", runtime_signed));
        install_queue.push((90, "harmonios.hap", entry_signed));

        self.force_stop_target_bundle(&dev.addr);
        for (pct, label, path) in install_queue {
            self.set_progress(pct, format!("正在更新 {label}..."));
            let pstr = path.to_string_lossy().to_string();
            let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr])?;
            let _ = fs::remove_file(&path);
            self.push_log(format!("install {label}: {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                return Err(format!("更新 {label} 失败: {}", out.trim()));
            }
            if label == "ioscache.hsp" {
                let _ = fs::write(sysroot.join(".ioscache_has_fast_svc_v1"), b"1");
                self.sync_ioscache_ext_hsps(
                    &dev.addr,
                    &sysroot,
                    &work,
                    &tmpl_ioscache,
                    &signing,
                    &bundle,
                    target_bms_vc,
                    "ioscache",
                    63,
                )?;
            }
        }
        let _ = fs::remove_file(work.join("ioscache-signed.hsp"));

        if let Ok(mut p) = self.persisted.lock() {
            p.installed_runtime_fingerprint = bundled_fp;
            p.installed_runtime_version_code = bundled_vc;
        }
        self.save_persisted();
        let _ = self.refresh_device(&dev.addr);
        Ok(format!("果易通与运行环境已更新至 vCode {bundled_vc}"))
    }

    pub(super) fn update_app_only_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let work = self.work_dir().join("env");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;

        let tmpl_entry = self.templates_dir.join("harmonios-unsigned.hap");
        if !tmpl_entry.is_file() {
            return Err(format!("缺少内置主程序模板: {}", tmpl_entry.display()));
        }

        let (bundled_vc, _) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 {
            dev.version_code
        } else {
            bundled_vc
        };

        let entry_unsigned = work.join("harmonios-only-unsigned.hap");
        let entry_signed = work.join("harmonios-only-signed.hap");

        self.set_progress(25, "正在准备果易通主程序 (harmonios.hap)...");
        let primary_label = self.active_vm_display_name();
        let entry_src = if target_bms_vc != bundled_vc
            || bundle != "fun.oboard.harmonios"
            || primary_label.is_some()
        {
            repack_base_hap_with_label(
                &tmpl_entry,
                &bundle,
                target_bms_vc,
                primary_label.as_deref(),
                &entry_unsigned,
            )?;
            entry_unsigned.as_path()
        } else {
            tmpl_entry.as_path()
        };

        self.set_progress(55, "正在签名果易通主程序 (harmonios.hap)...");
        sign_hap_native(&signing, entry_src, &entry_signed)?;
        let _ = fs::remove_file(&entry_unsigned);

        self.force_stop_target_bundle(&dev.addr);
        self.set_progress(80, "正在安装果易通主程序 (harmonios.hap)...");
        let pstr = entry_signed.to_string_lossy().to_string();
        let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr])?;
        let _ = fs::remove_file(&entry_signed);
        self.push_log(format!("install harmonios.hap (only): {}", out.trim()));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            return Err(format!("更新 harmonios.hap 失败: {}", out.trim()));
        }
        let _ = self.refresh_device(&dev.addr);
        let msg = format!("已单独更新果易通主程序 (harmonios.hap · 模板 vCode {bundled_vc})");
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_runtime_only_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let work = self.work_dir().join("env");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;

        let tmpl_runtime = self.templates_dir.join("hmruntime-unsigned.hsp");
        if !tmpl_runtime.is_file() {
            return Err(format!("缺少内置运行库模板: {}", tmpl_runtime.display()));
        }

        let (bundled_vc, bundled_fp) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 {
            dev.version_code
        } else {
            bundled_vc
        };

        let runtime_unsigned = work.join("hmruntime-only-unsigned.hsp");
        let runtime_signed = work.join("hmruntime-only-signed.hsp");

        self.set_progress(25, "正在准备新版运行库 (hmruntime.hsp)...");
        let runtime_src = if target_bms_vc != bundled_vc {
            repack_base_hap_or_hsp(&tmpl_runtime, &bundle, target_bms_vc, &runtime_unsigned)?;
            runtime_unsigned.as_path()
        } else {
            tmpl_runtime.as_path()
        };

        self.set_progress(55, "正在签名新版运行库 (hmruntime.hsp)...");
        sign_hap_native(&signing, runtime_src, &runtime_signed)?;
        let _ = fs::remove_file(&runtime_unsigned);

        self.force_stop_target_bundle(&dev.addr);
        self.set_progress(80, "正在安装新版运行库 (hmruntime.hsp)...");
        let pstr = runtime_signed.to_string_lossy().to_string();
        let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr])?;
        let _ = fs::remove_file(&runtime_signed);
        self.push_log(format!("install hmruntime.hsp (only): {}", out.trim()));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            return Err(format!("更新 hmruntime.hsp 失败: {}", out.trim()));
        }

        if let Ok(mut p) = self.persisted.lock() {
            p.installed_runtime_fingerprint = bundled_fp;
            p.installed_runtime_version_code = bundled_vc;
        }
        self.save_persisted();
        let _ = self.refresh_device(&dev.addr);
        let msg = format!("已单独更新运行库 (hmruntime.hsp · 模板 vCode {bundled_vc})");
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_ioscache_only_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
    ) -> Result<String, String> {
        struct ProgressHookGuard;
        impl Drop for ProgressHookGuard {
            fn drop(&mut self) {
                set_progress_hook(None);
                set_cancel_flag(None);
            }
        }
        set_cancel_flag(Some(Arc::clone(&self.job_cancel)));
        let _guard = ProgressHookGuard;
        self.check_job_cancelled()?;

        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (cache_mod, _) = vm_slot_hsp_modules(&active_root);
        let sysroot = self.local_sysroot_dir_for(&active_root);
        let tmpl_ioscache = self.templates_dir.join("ioscache-shell-unsigned.hsp");
        if !tmpl_ioscache.is_file() {
            return Err(format!("缺少内置缓存模板: {}", tmpl_ioscache.display()));
        }

        let (bundled_vc, _) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 {
            dev.version_code
        } else {
            bundled_vc
        };

        let work = self.work_dir().join("env");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;
        let ioscache_unsigned = work.join("ioscache-only-unsigned.hsp");
        let ioscache_signed = work.join("ioscache-only-signed.hsp");

        if ipsw_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("hsp"))
        {
            self.set_progress(75, "正在使用本机证书签名预构建 ioscache.hsp...");
            let _ = fs::remove_file(&ioscache_signed);
            sign_hap_native(&signing, ipsw_path, &ioscache_signed)?;
            self.check_job_cancelled().inspect_err(|_| {
                let _ = fs::remove_file(&ioscache_signed);
            })?;
            self.force_stop_target_bundle(&dev.addr);
            self.set_progress(88, "正在安装 ioscache.hsp...");
            let pstr = ioscache_signed.to_string_lossy().to_string();
            let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr])?;
            let _ = fs::remove_file(&ioscache_signed);
            self.push_log(format!("install ioscache.hsp (prebuilt): {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                return Err(format!("安装 ioscache.hsp 失败: {}", out.trim()));
            }
            let _ = self.refresh_device(&dev.addr);
            let msg = "已更新预构建 iOS 共享缓存 (ioscache.hsp)".to_string();
            self.set_progress(100, msg.clone());
            return Ok(msg);
        }

        self.set_progress(3, "正在从 IPSW 流式重建 iOS 共享缓存（跳过 RootFS 与其他组件）...");
        let engine_for_cb = Arc::clone(self);
        set_progress_hook(Some(Arc::new(move |pct, msg| {
            let mapped = 3u8.saturating_add(((pct.min(100) * 67) / 100) as u8);
            engine_for_cb.set_progress(mapped, msg);
        })));
        let build_res = rebuild_ioscache_from_ipsw(ipsw_path, &sysroot);
        set_progress_hook(None);
        if ipsw_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("cli-"))
        {
            let _ = fs::remove_file(ipsw_path);
        }
        build_res?;
        self.check_job_cancelled()?;

        let cache_so = sysroot.join("libhm_ioscache.so");
        let boot_so = self.ensure_iosboot_so(Some(&dev.addr))?;

        self.set_progress(73, format!("正在打包 {cache_mod}.hsp..."));
        repack_ioscache_hsp_for_module(
            &tmpl_ioscache,
            &cache_so,
            Some(&boot_so),
            &bundle,
            target_bms_vc,
            &cache_mod,
            &ioscache_unsigned,
        )?;
        self.set_progress(80, format!("正在签名 {cache_mod}.hsp..."));
        sign_hap_native(&signing, &ioscache_unsigned, &ioscache_signed)?;
        let _ = fs::remove_file(&ioscache_unsigned);

        self.check_job_cancelled().inspect_err(|_| {
            let _ = fs::remove_file(&ioscache_signed);
        })?;
        self.force_stop_target_bundle(&dev.addr);
        self.set_progress(88, format!("正在安装 {cache_mod}.hsp..."));
        let pstr = ioscache_signed.to_string_lossy().to_string();
        let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr])?;
        let _ = fs::remove_file(&ioscache_signed);
        self.push_log(format!("install {cache_mod}.hsp (only): {}", out.trim()));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            return Err(format!("安装 {cache_mod}.hsp 失败: {}", out.trim()));
        }
        let _ = fs::write(sysroot.join(".ioscache_has_fast_svc_v1"), b"1");
        self.sync_ioscache_ext_hsps(
            &dev.addr,
            &sysroot,
            &work,
            &tmpl_ioscache,
            &signing,
            &bundle,
            target_bms_vc,
            &cache_mod,
            90,
        )?;

        self.set_progress(94, "正在同步 cache-data.pack 与缓存元数据至果易通沙箱...");
        self.ensure_target_sandbox_dir(&dev.addr, &bundle);
        self.sync_sysroot_to_sandbox(&dev.addr, &bundle, &sysroot, &active_root)?;
        let _ = self.refresh_device(&dev.addr);
        let msg = format!("已单独更新 iOS 共享缓存 ({cache_mod}.hsp + cache-data.pack)");
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_iossystm_only_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
    ) -> Result<String, String> {
        struct ProgressHookGuard;
        impl Drop for ProgressHookGuard {
            fn drop(&mut self) {
                set_progress_hook(None);
                set_cancel_flag(None);
            }
        }
        set_cancel_flag(Some(Arc::clone(&self.job_cancel)));
        let _guard = ProgressHookGuard;
        self.check_job_cancelled()?;

        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (_, systm_mod) = vm_slot_hsp_modules(&active_root);
        let active_root_dev = Self::device_root_path(&active_root);
        let sysroot = self.local_sysroot_dir_for(&active_root);
        if !sysroot.join("libhm_ioscache.so").is_file() {
            return Err("本地缺少 libhm_ioscache.so，请先重建「共享缓存 (ioscache)」或执行完整安装".into());
        }
        let tmpl_ioscache = self.templates_dir.join("ioscache-shell-unsigned.hsp");
        if !tmpl_ioscache.is_file() {
            return Err(format!("缺少内置模板: {}", tmpl_ioscache.display()));
        }

        let (bundled_vc, _) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 {
            dev.version_code
        } else {
            bundled_vc
        };

        let sim_work = self.work_dir().join("iossystm_only");
        let _ = fs::remove_dir_all(&sim_work);
        let shard_dir = sim_work.join("shards");
        fs::create_dir_all(&shard_dir).map_err(|e| e.to_string())?;

        self.ensure_target_sandbox_dir(&dev.addr, &bundle);
        let _ = self.run_hdc(
            Some(&dev.addr),
            &[
                "shell",
                "-b",
                &bundle,
                &format!("mkdir -p '{active_root_dev}' && rm -f data/storage/el2/base/files/.ios-root-shard.tar"),
            ],
        );

        let (tx, pusher_handle) = self.spawn_double_buffered_shard_pusher(
            &dev.addr,
            &bundle,
            "iossystm-overlay",
            4,
            &active_root,
        );

        self.set_progress(2, format!("正在仅重构系统守护进程 ({systm_mod}.hsp，跳过 RootFS)..."));
        let engine_for_cb = Arc::clone(self);
        set_progress_hook(Some(Arc::new(move |pct, msg| {
            let mapped = 2u8.saturating_add(((pct.min(100) * 78) / 100) as u8);
            engine_for_cb.set_progress(mapped, msg);
        })));

        let build_res = build_iossystm_only_from_ipsw_streaming_for_module(
            ipsw_path,
            &sysroot,
            &sim_work,
            &tmpl_ioscache,
            &bundle,
            target_bms_vc,
            Some((
                &shard_dir,
                Box::new(move |idx, path, entries, bytes| {
                    tx.send((idx, path, entries, bytes))
                        .map_err(|_| "后台沙箱写入线程异常终止".to_string())
                }),
            )),
            &systm_mod,
        );
        set_progress_hook(None);
        let built = match build_res {
            Ok(b) => b,
            Err(e) => {
                let real_err = match pusher_handle.join() {
                    Ok(Err(pe)) => pe,
                    Err(_) => "后台沙箱写入线程发生 panic".to_string(),
                    _ => e,
                };
                let _ = fs::remove_dir_all(&sim_work);
                return Err(real_err);
            }
        };

        let iossystm_unsigned = sim_work.join("iossystm-unsigned.hsp");
        let iossystm_signed = sim_work.join("iossystm-signed.hsp");
        self.set_progress(82, "正在签名系统守护进程包 (iossystm.hsp)...");
        if let Err(e) = sign_hap_native(&signing, &iossystm_unsigned, &iossystm_signed) {
            let _ = pusher_handle.join();
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        let _ = fs::remove_file(&iossystm_unsigned);

        self.force_stop_target_bundle(&dev.addr);
        self.set_progress(88, "正在安装系统守护进程包 (iossystm.hsp)...");
        let pstr = iossystm_signed.to_string_lossy().to_string();
        let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr]);
        let _ = fs::remove_file(&iossystm_signed);
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                let _ = pusher_handle.join();
                let _ = fs::remove_dir_all(&sim_work);
                return Err(e);
            }
        };
        self.push_log(format!("install iossystm.hsp (system-only): {}", out.trim()));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            let _ = pusher_handle.join();
            let _ = fs::remove_dir_all(&sim_work);
            return Err(format!("安装 iossystm.hsp 失败: {}", out.trim()));
        }

        self.set_progress(95, "正在同步系统配置覆盖分片...");
        match pusher_handle.join() {
            Ok(Ok(_)) => {}
            Ok(Err(pe)) => {
                let _ = fs::remove_dir_all(&sim_work);
                return Err(pe);
            }
            Err(_) => {
                let _ = fs::remove_dir_all(&sim_work);
                return Err("后台沙箱写入线程发生 panic".to_string());
            }
        }

        let _ = fs::remove_dir_all(&sim_work);
        let _ = self.refresh_device(&dev.addr);
        let msg = format!(
            "已单独重构系统守护进程包 iossystm.hsp（{} 个目标，未重写 RootFS）",
            built.manifest.targets.len()
        );
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_selected_rootfs_stream_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
        selected_paths: &[String],
        extract_sysroot_fonts: bool,
        extract_system_apps_cache: bool,
        invalidate_lsd: bool,
        sync_sysroot: bool,
        tag: &'static str,
        start_msg: &str,
    ) -> Result<String, String> {
        struct ProgressHookGuard;
        impl Drop for ProgressHookGuard {
            fn drop(&mut self) {
                set_progress_hook(None);
                set_cancel_flag(None);
            }
        }
        set_cancel_flag(Some(Arc::clone(&self.job_cancel)));
        let _guard = ProgressHookGuard;
        self.check_job_cancelled()?;

        let bundle = self.target_bundle();
        let sysroot = self.sysroot_dir();
        let work = self.work_dir().join(format!("partial_{tag}"));
        let _ = fs::remove_dir_all(&work);
        let shard_dir = work.join("shards");
        fs::create_dir_all(&shard_dir).map_err(|e| e.to_string())?;

        self.force_stop_target_bundle(&dev.addr);
        self.ensure_target_sandbox_dir(&dev.addr, &bundle);
        let _ = self.run_hdc(
            Some(&dev.addr),
            &[
                "shell",
                "-b",
                &bundle,
                "mkdir -p data/storage/el2/base/files/ios-root && rm -f data/storage/el2/base/files/.ios-root-shard.tar",
            ],
        );

        let (tx, pusher_handle) = self.spawn_double_buffered_shard_pusher(
            &dev.addr,
            &bundle,
            tag,
            6,
            "ios-root",
        );

        self.set_progress(2, start_msg);
        let engine_for_cb = Arc::clone(self);
        set_progress_hook(Some(Arc::new(move |pct, msg| {
            let mapped = 2u8.saturating_add(((pct.min(100) * 86) / 100) as u8);
            engine_for_cb.set_progress(mapped, msg);
        })));

        let res = extract_selected_rootfs_from_ipsw_streaming(
            ipsw_path,
            &sysroot,
            &work.join("extract"),
            selected_paths,
            extract_sysroot_fonts,
            extract_system_apps_cache,
            &shard_dir,
            Box::new(move |idx, path, entries, bytes| {
                tx.send((idx, path, entries, bytes))
                    .map_err(|_| "后台沙箱写入线程异常终止".to_string())
            }),
        );
        set_progress_hook(None);

        let built = match res {
            Ok(b) => b,
            Err(e) => {
                let real_err = match pusher_handle.join() {
                    Ok(Err(pe)) => pe,
                    Err(_) => "后台沙箱写入线程发生 panic".to_string(),
                    _ => e,
                };
                let _ = fs::remove_dir_all(&work);
                return Err(real_err);
            }
        };

        self.set_progress(90, "正在等待后台分片写入完成...");
        match pusher_handle.join() {
            Ok(Ok(_)) => {}
            Ok(Err(pe)) => {
                let _ = fs::remove_dir_all(&work);
                return Err(pe);
            }
            Err(_) => {
                let _ = fs::remove_dir_all(&work);
                return Err("后台沙箱写入线程发生 panic".to_string());
            }
        }

        let _ = fs::remove_dir_all(&work);
        if sync_sysroot {
            let active_root = self.active_vm_root_rel();
            self.set_progress(95, "正在同步字体与系统资源至果易通沙箱...");
            self.sync_sysroot_to_sandbox(&dev.addr, &bundle, &sysroot, &active_root)?;
        }
        if invalidate_lsd {
            self.set_progress(97, "正在刷新系统应用注册缓存...");
            self.invalidate_device_lsd_and_legacy_staged_apps(&dev.addr, &bundle);
        }
        let _ = self.refresh_device(&dev.addr);
        Ok(format!(
            "{} 文件 · {:.1} MB",
            built.files,
            built.bytes as f64 / (1024.0 * 1024.0)
        ))
    }

    pub(super) fn update_sysapps_only_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
    ) -> Result<String, String> {
        let prefixes = vec!["Applications".to_string()];
        let summary = self.update_selected_rootfs_stream_inner(
            dev,
            ipsw_path,
            &prefixes,
            false,
            true,
            true,
            false,
            "sysapps-only",
            "正在仅重构系统应用 (/Applications)...",
        )?;
        let msg = format!("已单独重构系统应用（{summary}）");
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_fonts_only_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
    ) -> Result<String, String> {
        let prefixes = vec![
            "System/Library/Fonts".to_string(),
            "System/Library/CoreServices/SystemVersion.plist".to_string(),
        ];
        let summary = self.update_selected_rootfs_stream_inner(
            dev,
            ipsw_path,
            &prefixes,
            true,
            false,
            false,
            true,
            "fonts-only",
            "正在仅重构系统字体与着色器资源...",
        )?;
        let msg = format!("已单独重构字体与系统资源（{summary}）");
        self.set_progress(100, msg.clone());
        Ok(msg)
    }

    pub(super) fn update_rootfs_only_inner(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        ipsw_path: &Path,
        selected_paths: Vec<String>,
    ) -> Result<String, String> {
        let normalized = normalize_selected_rootfs_prefixes(&selected_paths);
        if !normalized.is_empty() {
            let touches_fonts = normalized.iter().any(|p| {
                p == "System"
                    || p == "System/Library"
                    || p.starts_with("System/Library/Fonts")
            });
            let touches_apps = normalized
                .iter()
                .any(|p| p == "Applications" || p.starts_with("Applications/"));
            let preview = if normalized.len() <= 3 {
                normalized.join(", ")
            } else {
                format!("{} 等 {} 个目录", normalized[..2].join(", "), normalized.len())
            };
            let summary = self.update_selected_rootfs_stream_inner(
                dev,
                ipsw_path,
                &normalized,
                touches_fonts,
                touches_apps,
                touches_apps,
                touches_fonts,
                "rootfs-selected",
                &format!("正在按需重构 {preview}..."),
            )?;
            let msg = format!("已完成选中目录重建（{preview} · {summary}）");
            self.set_progress(100, msg.clone());
            return Ok(msg);
        }

        // Full RootFS rebuild: if `iossystm.hsp` is already installed on device, stream full
        // RootFS directly without wasting 40–60s recompiling/re-signing `iossystm.hsp`
        // (users can rebuild `iossystm` separately via "重建 system"). If `iossystm` is NOT
        // installed yet, run the combined `build_rootfs_only_from_ipsw_streaming` path.
        if dev.has_iossystm {
            let summary = self.update_selected_rootfs_stream_inner(
                dev,
                ipsw_path,
                &[],
                true,
                true,
                true,
                true,
                "rootfs-full",
                "正在全量流式重构 RootFS（保留现有 iossystm）...",
            )?;
            let msg = format!("已全量重构 RootFS（{summary}）");
            self.set_progress(100, msg.clone());
            return Ok(msg);
        }

        struct ProgressHookGuard;
        impl Drop for ProgressHookGuard {
            fn drop(&mut self) {
                set_progress_hook(None);
                set_cancel_flag(None);
            }
        }
        set_cancel_flag(Some(Arc::clone(&self.job_cancel)));
        let _guard = ProgressHookGuard;
        self.check_job_cancelled()?;

        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (_, systm_mod) = vm_slot_hsp_modules(&active_root);
        let sysroot = self.local_sysroot_dir_for(&active_root);
        if !sysroot.join("libhm_ioscache.so").is_file() {
            return Err("本地缺少 libhm_ioscache.so，请先单独更新「iOS 共享缓存」或执行完整安装".into());
        }
        let tmpl_ioscache = self.templates_dir.join("ioscache-shell-unsigned.hsp");
        if !tmpl_ioscache.is_file() {
            return Err(format!("缺少内置模板: {}", tmpl_ioscache.display()));
        }

        let (bundled_vc, _) = self.bundled_runtime_info();
        let target_bms_vc = if dev.version_code > 0 {
            dev.version_code
        } else {
            bundled_vc
        };

        let sim_work = self.work_dir().join("rootfs_only");
        let _ = fs::remove_dir_all(&sim_work);
        let shard_dir = sim_work.join("shards");
        fs::create_dir_all(&shard_dir).map_err(|e| e.to_string())?;

        let mut live_sandbox_stream = false;
        if dev.has_launcher || dev.version_code > 0 {
            self.ensure_target_sandbox_dir(&dev.addr, &bundle);
            if self
                .prepare_clean_ios_root_for_full_stream(&dev.addr, &bundle, &active_root)
                .is_ok()
            {
                live_sandbox_stream = true;
            }
        }

        let pending_shards: Arc<Mutex<Vec<(usize, PathBuf, u64, u64)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let mut pusher_handle: Option<std::thread::JoinHandle<Result<usize, String>>> = None;

        self.set_progress(
            2,
            if live_sandbox_stream {
                "正在流式单独更新 RootFS..."
            } else {
                "正在直连挂载 IPSW 单独提取 RootFS..."
            },
        );
        let engine_for_cb = Arc::clone(self);
        set_progress_hook(Some(Arc::new(move |pct, msg| {
            let mapped = 2u8.saturating_add(((pct.min(100) * 76) / 100) as u8);
            engine_for_cb.set_progress(mapped, msg);
        })));

        let build_res = if live_sandbox_stream {
            let (tx, handle) = self.spawn_double_buffered_shard_pusher(
                &dev.addr,
                &bundle,
                "rootfs-only",
                6,
                &active_root,
            );
            pusher_handle = Some(handle);
            build_rootfs_only_from_ipsw_streaming_for_module(
                ipsw_path,
                &sysroot,
                &sim_work,
                &tmpl_ioscache,
                &bundle,
                target_bms_vc,
                Some((
                    &shard_dir,
                    Box::new(move |idx, path, entries, bytes| {
                        tx.send((idx, path, entries, bytes))
                            .map_err(|_| "后台沙箱写入线程异常终止".to_string())
                    }),
                )),
                &systm_mod,
            )
        } else {
            let pending_ref = Arc::clone(&pending_shards);
            build_rootfs_only_from_ipsw_streaming_for_module(
                ipsw_path,
                &sysroot,
                &sim_work,
                &tmpl_ioscache,
                &bundle,
                target_bms_vc,
                Some((
                    &shard_dir,
                    Box::new(move |idx, path, entries, bytes| {
                        if let Ok(mut guard) = pending_ref.lock() {
                            guard.push((idx, path, entries, bytes));
                        }
                        Ok(())
                    }),
                )),
                &systm_mod,
            )
        };
        set_progress_hook(None);
        if ipsw_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("cli-"))
        {
            let _ = fs::remove_file(ipsw_path);
        }
        let built = match build_res {
            Ok(b) => b,
            Err(e) => {
                let real_err = if let Some(h) = pusher_handle.take() {
                    match h.join() {
                        Ok(Err(pe)) => pe,
                        Err(_) => "后台沙箱写入线程发生 panic".to_string(),
                        _ => e,
                    }
                } else {
                    e
                };
                let _ = fs::remove_dir_all(&sim_work);
                return Err(real_err);
            }
        };
        if let Err(e) = self.check_job_cancelled() {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }

        let iossystm_unsigned = sim_work.join("iossystm-unsigned.hsp");
        let iossystm_signed = sim_work.join("iossystm-signed.hsp");
        self.set_progress(82, "正在签名系统守护进程包 (iossystm.hsp)...");
        if let Err(e) = sign_hap_native(&signing, &iossystm_unsigned, &iossystm_signed) {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        let _ = fs::remove_file(&iossystm_unsigned);

        self.force_stop_target_bundle(&dev.addr);
        self.set_progress(88, "正在安装系统守护进程包 (iossystm.hsp)...");
        let pstr = iossystm_signed.to_string_lossy().to_string();
        let out = self.run_hdc(Some(&dev.addr), &["install", "-r", &pstr]);
        let _ = fs::remove_file(&iossystm_signed);
        let out = match out {
            Ok(o) => o,
            Err(e) => {
                if let Some(h) = pusher_handle.take() {
                    let _ = h.join();
                }
                let _ = fs::remove_dir_all(&sim_work);
                return Err(e);
            }
        };
        self.push_log(format!("install iossystm.hsp (only): {}", out.trim()));
        if !out.to_ascii_lowercase().contains("install bundle successfully") {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(format!("安装 iossystm.hsp 失败: {}", out.trim()));
        }

        if let Some(h) = pusher_handle.take() {
            self.set_progress(95, "正在等待后台 RootFS 分片写入完成...");
            let pusher_res = match h.join() {
                Ok(r) => r,
                Err(_) => Err("后台沙箱写入线程发生 panic".to_string()),
            };
            if let Err(pe) = pusher_res {
                let _ = fs::remove_dir_all(&sim_work);
                return Err(pe);
            }
        }

        if !live_sandbox_stream && built.streamed_shards {
            self.ensure_target_sandbox_dir(&dev.addr, &bundle);
            let _ = self.run_hdc(
                Some(&dev.addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    "mkdir -p data/storage/el2/base/files/ios-root && rm -f data/storage/el2/base/files/.ios-root-shard.tar",
                ],
            );
            let shards = pending_shards
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let total_shards = shards.len().max(1);
            for (i, (shard_idx, shard_path, entries, bytes)) in shards.into_iter().enumerate() {
                self.check_job_cancelled().inspect_err(|_| {
                    let _ = fs::remove_dir_all(&sim_work);
                })?;
                let pct = 90u8.saturating_add((((i + 1) * 8) / total_shards) as u8).min(98);
                self.set_progress(
                    pct,
                    format!(
                        "正在直写 RootFS 分片 #{shard_idx}/{total_shards}（{entries} 项 · {:.1} MB）...",
                        bytes as f64 / (1024.0 * 1024.0)
                    ),
                );
                let res = self.push_one_ios_root_shard(&dev.addr, &bundle, shard_idx, &shard_path);
                let _ = fs::remove_file(&shard_path);
                res.inspect_err(|_| {
                    let _ = fs::remove_dir_all(&sim_work);
                })?;
            }
        }
        let _ = fs::remove_dir_all(&sim_work);
        self.set_progress(97, "正在同步字体与系统资源至果易通沙箱...");
        self.ensure_target_sandbox_dir(&dev.addr, &bundle);
        self.sync_sysroot_to_sandbox(&dev.addr, &bundle, &sysroot, &active_root)?;
        self.invalidate_device_lsd_and_legacy_staged_apps(&dev.addr, &bundle);
        let _ = self.refresh_device(&dev.addr);
        let msg = format!(
            "已单独更新 RootFS 与系统模拟器（{} 个目标 + {} 个系统应用）",
            built.manifest.targets.len(),
            built.system_apps_extracted
        );
        self.set_progress(100, msg.clone());
        Ok(msg)
    }
}
