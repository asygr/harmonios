use super::{
    normalize_custom_dimension, normalize_render_scale, DeviceStatus, OhosInstallerEngine,
    SimFeatureFlags, DEFAULT_TARGET_BUNDLE,
};
use crate::jailbreak::{self, JailbreakBootConfig, SILEO_BUNDLE_ID};
use harmonios_converter::toolkit::is_ioscache_so_current;
use std::fs;
use std::path::Path;
use std::sync::Arc;

impl OhosInstallerEngine {
    pub(super) fn probe_device_jb_installed(&self, addr: &str, bundle: &str) -> bool {
        let cmd = concat!(
            "if [ -e data/storage/el2/base/files/.sileo-installing ]; then echo NO; ",
            "elif [ -f data/storage/el2/base/files/ios-root/private/var/jb/Library/dpkg/status ] ",
            "|| [ -f data/storage/el2/base/files/ios-root/private/var/jb/.installed_dopamine ]; then echo YES; ",
            "else echo NO; fi"
        );
        self.run_hdc(Some(addr), &["shell", "-b", bundle, cmd])
            .map(|out| out.lines().any(|l| l.trim() == "YES"))
            .unwrap_or(false)
    }

    pub fn start_set_sileo_enabled(self: &Arc<Self>, enabled: bool) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected || dev.addr.is_empty() {
            return Err("请先连接无线调试设备".into());
        }
        if !dev.has_launcher {
            return Err("请先安装果易通运行环境后再配置越狱环境".into());
        }
        let stage = if enabled {
            "正在准备 Sileo 与 Rootless 越狱引导..."
        } else {
            "正在停用 Sileo 越狱环境..."
        };
        self.begin_job("jailbreak-sileo", stage)?;
        let engine = Arc::clone(self);
        let addr = dev.addr;
        std::thread::spawn(move || {
            let res = engine.run_set_sileo_enabled(&addr, enabled);
            engine.finish_job(res);
        });
        Ok(())
    }

    pub fn start_import_sileo_deb(self: &Arc<Self>, deb_path: String) -> Result<(), String> {
        let trimmed = deb_path.trim().to_string();
        if trimmed.is_empty() {
            return Err("未选择 Sileo.deb 文件".into());
        }
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        self.begin_job("jailbreak-sileo", "正在校验本地 Sileo.deb...")?;
        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.run_import_sileo_deb(&dev, Path::new(&trimmed));
            engine.finish_job(res);
        });
        Ok(())
    }

    pub(super) fn run_import_sileo_deb(
        self: &Arc<Self>,
        dev: &DeviceStatus,
        src_deb: &Path,
    ) -> Result<String, String> {
        let dl_dir = jailbreak::downloads_dir(&self.files_dir);
        self.set_progress(15, "正在校验并导入本地 Sileo.deb...");
        let staged = jailbreak::stage_local_sileo_deb(src_deb, &dl_dir)?;
        let _ = fs::remove_file(src_deb);
        self.push_log(format!("sileo: staged local Sileo.deb -> {}", staged.display()));

        // If device is connected & ready and /var/jb is already installed, compile &
        // register Sileo.app right away so the user sees Sileo immediately!
        if dev.connected && !dev.addr.is_empty() && dev.has_launcher {
            let bundle = self.target_bundle();
            let jb_ready = self.probe_device_jb_installed(&dev.addr, &bundle);
            if jb_ready
                && self.signing_material().is_ok()
                && is_ioscache_so_current(&self.sysroot_dir())
            {
                self.set_progress(45, "正在编译、签名并注册 Sileo.app 到桌面...");
                self.run_install_ipa_inner(&dev.addr, &staged, false)?;
                self.push_log("sileo: compiled, signed and registered Sileo.app from local .deb");
                let _ = self.refresh_device(&dev.addr);
                self.set_progress(100, "Sileo.app 已从本地 .deb 安装完成");
                return Ok("Sileo.app 已安装完成，可在桌面或应用页启动".into());
            }
        }

        self.set_progress(100, "已导入本地 Sileo.deb，启用越狱时将直接使用本地包");
        Ok("已导入本地 Sileo.deb（启用越狱时将跳过 GitHub 下载）".into())
    }

    pub fn start_set_tweaks_enabled(self: &Arc<Self>, enabled: bool) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected || dev.addr.is_empty() {
            return Err("请先连接无线调试设备".into());
        }
        if enabled {
            let sileo_on = self
                .persisted
                .lock()
                .ok()
                .map(|p| p.sileo_enabled)
                .unwrap_or(false);
            if !sileo_on {
                return Err("请先开启 Sileo 与 Rootless 越狱引导".into());
            }
        }
        let stage = if enabled {
            "正在开启 Tweak 插件注入..."
        } else {
            "正在关闭 Tweak 插件注入..."
        };
        self.begin_job("jailbreak-tweaks", stage)?;
        let engine = Arc::clone(self);
        let addr = dev.addr;
        std::thread::spawn(move || {
            let res = engine.run_set_tweaks_enabled(&addr, enabled);
            engine.finish_job(res);
        });
        Ok(())
    }

    pub(super) fn run_set_sileo_enabled(
        self: &Arc<Self>,
        addr: &str,
        enabled: bool,
    ) -> Result<String, String> {
        let bundle = self.target_bundle();
        if !enabled {
            self.set_progress(25, "正在移除越狱 LaunchDaemons 与插件白名单...");
            if let Ok(mut p) = self.persisted.lock() {
                p.sileo_enabled = false;
                p.tweaks_enabled = false;
            }
            self.save_persisted();
            self.sync_jailbreak_state_to_device(addr, &bundle, false, false)?;
            self.set_progress(85, "正在刷新设备状态...");
            let _ = self.refresh_device(addr);
            self.set_progress(100, "已停用 Sileo 越狱环境（已保留 /var/jb 下的包与数据）");
            return Ok("已停用 Sileo 越狱环境（重启果易通后生效）".into());
        }

        let already_installed = self.probe_device_jb_installed(addr, &bundle);
        let dl_dir = jailbreak::downloads_dir(&self.files_dir);

        if !already_installed {
            self.set_progress(5, "正在下载 Procursus Rootless 引导与 Sileo (约 23 MB)...");
            self.push_log("sileo: downloading upstream bootstrap and Sileo .deb");
            let engine_dl = Arc::clone(self);
            let mut last_pct: u8 = 5;
            if let Err(e) = jailbreak::download_sileo_inputs(
                &dl_dir,
                &self.job_cancel,
                |done, total, name| {
                    if total > 0 {
                        let pct = 5 + ((done.saturating_mul(40)) / total).min(40) as u8;
                        if pct > last_pct {
                            last_pct = pct;
                            engine_dl.set_progress(
                                pct,
                                format!(
                                    "正在下载 {name} ({:.1} / {:.1} MB)...",
                                    done as f64 / (1024.0 * 1024.0),
                                    total as f64 / (1024.0 * 1024.0)
                                ),
                            );
                        }
                    }
                },
            ) {
                jailbreak::reject_downloads(&dl_dir);
                return Err(e);
            }
            self.check_job_cancelled()?;

            let jb_work = self.work_dir().join("jailbreak");
            fs::create_dir_all(&jb_work).map_err(|e| e.to_string())?;
            let tar_path = jb_work.join("sileo-jb.tar");
            let _ = fs::remove_file(&tar_path);

            self.set_progress(50, "正在校验 SHA-256 并组装 /private/var/jb 引导镜像...");
            let summary = match jailbreak::build_sileo_jb_tar(&dl_dir, &tar_path) {
                Ok(s) => s,
                Err(e) => {
                    jailbreak::reject_downloads(&dl_dir);
                    return Err(e);
                }
            };
            self.push_log(format!(
                "sileo: assembled /private/var/jb tar (bootstrap={} entries, sileo={} entries)",
                summary.bootstrap_entries, summary.sileo_entries
            ));
            self.check_job_cancelled()?;

            self.set_progress(64, "正在推送 Rootless 越狱引导到果易通...");
            let remote_tar = "data/storage/el2/base/files/.sileo-jb.tar";
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    "mkdir -p data/storage/el2/base/files/ios-root/private/var/jb && touch data/storage/el2/base/files/.sileo-installing && rm -f data/storage/el2/base/files/.sileo-jb.tar",
                ],
            );
            let local_str = tar_path.to_string_lossy().to_string();
            let send_out = self.run_hdc(
                Some(addr),
                &["file", "send", "-b", &bundle, &local_str, remote_tar],
            )?;
            let _ = fs::remove_file(&tar_path);
            if send_out.contains("[Fail]") {
                return Err(format!("推送 Sileo 引导镜像失败: {}", send_out.trim()));
            }

            self.set_progress(74, "正在解压 /private/var/jb 到 iOS 根目录...");
            let unpack_cmd = format!(
                "tar -xmof '{remote_tar}' -C data/storage/el2/base/files/ios-root 2>&1; rc=$?; rm -f '{remote_tar}'; if [ $rc -eq 0 ]; then rm -f data/storage/el2/base/files/.sileo-installing && echo HM_TAR_OK; else echo \"HM_TAR_ERR rc=$rc\"; fi"
            );
            let unpack_out = self.run_hdc(Some(addr), &["shell", "-b", &bundle, &unpack_cmd])?;
            if unpack_out.contains("[Fail]") || !unpack_out.contains("HM_TAR_OK") {
                return Err(format!("解压 /private/var/jb 失败: {}", unpack_out.trim()));
            }
            self.push_log("sileo: unpacked /private/var/jb bootstrap into ios-root");
        } else {
            self.set_progress(40, "检测到 /var/jb 已存在，正在刷新受管运行时与虚拟包...");
            self.push_log("sileo: existing /private/var/jb detected; refreshing managed runtime only");
            self.refresh_existing_jb_runtime_on_device(addr, &bundle)?;
        }

        // On HarmonyOS, Sileo.app must be compiled & signed as a guest HAP and
        // registered under `ios-root/private/var/containers/Bundle/Application/`
        // so SpringBoard and ohos-installer both display and launch Sileo.
        // If GitHub is unreachable, skip Sileo gracefully so `/var/jb` still succeeds
        // and the user can manually install Sileo.deb anytime later.
        let mut sileo_skipped_reason: Option<String> = None;
        let sileo_already_registered = self
            .device
            .lock()
            .ok()
            .map(|d| d.installed_apps.iter().any(|a| a.bundle_id == SILEO_BUNDLE_ID))
            .unwrap_or(false);
        if !sileo_already_registered
            && self.signing_material().is_ok()
            && is_ioscache_so_current(&self.sysroot_dir())
        {
            self.set_progress(80, "正在获取 Sileo.deb（若无法访问 GitHub 将自动跳过）...");
            match jailbreak::download_sileo_deb_only(&dl_dir, &self.job_cancel) {
                Ok(sileo_deb_path) => {
                    self.set_progress(84, "正在编译、签名并注册 Sileo.app 到桌面...");
                    match self.run_install_ipa_inner(addr, &sileo_deb_path, false) {
                        Ok(_) => self.push_log("sileo: compiled, signed and registered Sileo.app"),
                        Err(e) => {
                            self.push_log(format!("[WARN] sileo: Sileo.app 安装失败，已跳过: {e}"));
                            sileo_skipped_reason = Some(e);
                        }
                    }
                }
                Err(e) => {
                    self.push_log(format!("[WARN] sileo: 跳过 Sileo.deb 下载，可稍后手动安装: {e}"));
                    sileo_skipped_reason = Some("无法访问 GitHub".into());
                }
            }
        }

        if self.probe_device_jb_installed(addr, &bundle) {
            jailbreak::clear_downloads(&dl_dir);
        }

        let tweaks_on = self
            .persisted
            .lock()
            .ok()
            .map(|p| p.tweaks_enabled)
            .unwrap_or(false);
        if let Ok(mut p) = self.persisted.lock() {
            p.sileo_enabled = true;
        }
        self.save_persisted();

        self.set_progress(92, "正在同步越狱配置与 LaunchDaemons...");
        self.sync_jailbreak_state_to_device(addr, &bundle, true, tweaks_on)?;
        let _ = self.refresh_device(addr);
        if sileo_skipped_reason.is_some() {
            self.set_progress(100, "Rootless 引导已启用（已跳过 Sileo，可随时手动安装 Sileo.deb）");
            Ok("Rootless 引导已启用（Sileo 可稍后手动选择 .deb 安装）".into())
        } else {
            self.set_progress(100, "Sileo 与 Rootless 越狱引导已启用");
            Ok("Sileo 与 Rootless 越狱引导已启用（重启果易通后生效）".into())
        }
    }

    pub(super) fn run_set_tweaks_enabled(
        self: &Arc<Self>,
        addr: &str,
        enabled: bool,
    ) -> Result<String, String> {
        let bundle = self.target_bundle();
        let sileo_on = self
            .persisted
            .lock()
            .ok()
            .map(|p| p.sileo_enabled)
            .unwrap_or(false);
        let effective = sileo_on && enabled;
        if let Ok(mut p) = self.persisted.lock() {
            p.tweaks_enabled = effective;
        }
        self.save_persisted();

        self.set_progress(45, "正在同步 Tweak 插件过滤名单...");
        self.sync_jailbreak_state_to_device(addr, &bundle, sileo_on, effective)?;
        let _ = self.refresh_device(addr);
        let msg = if effective {
            "已开启 Tweak 插件注入（重启果易通后生效）"
        } else {
            "已关闭 Tweak 插件注入（重启果易通后生效）"
        };
        self.set_progress(100, msg);
        Ok(msg.into())
    }

    pub(super) fn refresh_existing_jb_runtime_on_device(
        &self,
        addr: &str,
        bundle: &str,
    ) -> Result<(), String> {
        let jb_work = self.work_dir().join("jailbreak");
        fs::create_dir_all(&jb_work).map_err(|e| e.to_string())?;

        let refresh_tar = jb_work.join("sileo-refresh.tar");
        jailbreak::build_managed_refresh_tar(&refresh_tar)?;
        let remote_tar = "data/storage/el2/base/files/.sileo-refresh.tar";
        let local_str = refresh_tar.to_string_lossy().to_string();
        let send_out = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &local_str, remote_tar],
        )?;
        let _ = fs::remove_file(&refresh_tar);
        if send_out.contains("[Fail]") {
            return Err(format!("推送越狱受管运行时失败: {}", send_out.trim()));
        }

        // Unpack managed dirs/shims, normalize TweakInject/DynamicLibraries
        // using Harmonios virtual symlinks (`\x7fHMSYMLINK1\n...`), and ensure
        // `/bin/sh -> /var/jb/bin/sh` without ever calling forbidden `ln -s`.
        let norm_cmd = format!(
            concat!(
                "tar -xmof '{remote_tar}' -C data/storage/el2/base/files/ios-root 2>&1; rc=$?; rm -f '{remote_tar}'; ",
                "if [ $rc -ne 0 ]; then echo \"HM_TAR_ERR rc=$rc\"; exit 1; fi; ",
                "JB=data/storage/el2/base/files/ios-root/private/var/jb; ",
                "TI=\"$JB/usr/lib/TweakInject\"; DL=\"$JB/Library/MobileSubstrate/DynamicLibraries\"; ",
                "if [ -d \"$DL\" ]; then ",
                "  mkdir -p \"$TI\" && cp -a \"$DL\"/. \"$TI\"/ 2>/dev/null; ",
                "  rm -rf \"$DL\" && printf '\\177HMSYMLINK1\\n/var/jb/usr/lib/TweakInject' > \"$DL\"; ",
                "elif [ ! -e \"$DL\" ]; then ",
                "  mkdir -p \"$TI\" \"$JB/Library/MobileSubstrate\" && printf '\\177HMSYMLINK1\\n/var/jb/usr/lib/TweakInject' > \"$DL\"; ",
                "fi; ",
                "if [ -e \"$JB/bin/sh\" ] && [ ! -e data/storage/el2/base/files/ios-root/bin/sh ]; then ",
                "  mkdir -p data/storage/el2/base/files/ios-root/bin && printf '\\177HMSYMLINK1\\n/var/jb/bin/sh' > data/storage/el2/base/files/ios-root/bin/sh; ",
                "fi; ",
                "echo HM_TAR_OK"
            ),
            remote_tar = remote_tar
        );
        let out = self.run_hdc(Some(addr), &["shell", "-b", bundle, &norm_cmd])?;
        if out.contains("[Fail]") || !out.contains("HM_TAR_OK") {
            return Err(format!("刷新越狱受管运行时失败: {}", out.trim()));
        }

        // Repair virtual packages & hold launchctl in Library/dpkg/status if present.
        let local_status = jb_work.join("dpkg-status");
        let _ = fs::remove_file(&local_status);
        let remote_status = "data/storage/el2/base/files/ios-root/private/var/jb/Library/dpkg/status";
        let local_status_str = local_status.to_string_lossy().to_string();
        if self
            .run_hdc(
                Some(addr),
                &["file", "recv", "-b", bundle, remote_status, &local_status_str],
            )
            .is_ok()
            && local_status.is_file()
        {
            if let Ok(raw) = fs::read_to_string(&local_status) {
                let repaired = jailbreak::ensure_virtual_packages(&raw);
                if repaired != raw {
                    let _ = fs::write(&local_status, repaired);
                    let _ = self.run_hdc(
                        Some(addr),
                        &["file", "send", "-b", bundle, &local_status_str, remote_status],
                    );
                    self.push_log("sileo: repaired virtual packages in Library/dpkg/status");
                }
            }
            let _ = fs::remove_file(&local_status);
        }
        Ok(())
    }

    pub(super) fn pull_device_plist_dir(
        &self,
        addr: &str,
        bundle: &str,
        remote_dir: &str,
        work_tar: &Path,
    ) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        let remote_tmp = "data/storage/el2/base/files/.jb-plists.tar";
        let pack_cmd = format!(
            "if [ -d '{remote_dir}' ]; then (cd '{remote_dir}' && tar -cf /dev/stdout *.plist 2>/dev/null) > '{remote_tmp}'; if [ -s '{remote_tmp}' ]; then echo HM_HAS_PLISTS; else rm -f '{remote_tmp}'; echo HM_EMPTY; fi; else echo HM_EMPTY; fi"
        );
        let Ok(resp) = self.run_hdc(Some(addr), &["shell", "-b", bundle, &pack_cmd]) else {
            return out;
        };
        if !resp.contains("HM_HAS_PLISTS") {
            return out;
        }
        let _ = fs::remove_file(work_tar);
        let local_str = work_tar.to_string_lossy().to_string();
        let recv_ok = self
            .run_hdc(
                Some(addr),
                &["file", "recv", "-b", bundle, remote_tmp, &local_str],
            )
            .is_ok();
        let _ = self.run_hdc(
            Some(addr),
            &["shell", "-b", bundle, &format!("rm -f '{remote_tmp}'")],
        );
        if !recv_ok || !work_tar.is_file() {
            return out;
        }
        if let Ok(f) = fs::File::open(work_tar) {
            let mut ar = tar::Archive::new(f);
            if let Ok(entries) = ar.entries() {
                for entry_res in entries.flatten() {
                    let mut entry = entry_res;
                    if !entry.header().entry_type().is_file() {
                        continue;
                    }
                    let name = entry
                        .path()
                        .ok()
                        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
                        .unwrap_or_default();
                    if !name.ends_with(".plist") {
                        continue;
                    }
                    let mut buf = Vec::new();
                    if std::io::Read::read_to_end(&mut entry, &mut buf).is_ok() {
                        out.push((name, buf));
                    }
                }
            }
        }
        let _ = fs::remove_file(work_tar);
        out
    }

    pub fn set_feature_flags(
        &self,
        wallpaper_enabled: bool,
        widgets_enabled: bool,
        device_model: String,
        render_scale: f32,
        assistive_touch_enabled: bool,
        reduce_transparency: bool,
        custom_resolution_enabled: bool,
        custom_width: u32,
        custom_height: u32,
    ) -> Result<SimFeatureFlags, String> {
        let model = device_model.trim().to_string();
        let scale = normalize_render_scale(render_scale);
        let cw = normalize_custom_dimension(custom_width);
        let ch = normalize_custom_dimension(custom_height);
        let custom_on = custom_resolution_enabled && cw > 0 && ch > 0;
        let bundle = {
            let mut p = self
                .persisted
                .lock()
                .map_err(|_| "状态锁异常".to_string())?;
            p.wallpaper_enabled = wallpaper_enabled;
            p.widgets_enabled = widgets_enabled;
            p.device_model = model.clone();
            p.render_scale = scale;
            p.assistive_touch_enabled = assistive_touch_enabled;
            p.reduce_transparency = reduce_transparency;
            p.custom_resolution_enabled = custom_on;
            p.custom_width = cw;
            p.custom_height = ch;
            if p.target_bundle.is_empty() {
                DEFAULT_TARGET_BUNDLE.to_string()
            } else {
                p.target_bundle.clone()
            }
        };
        self.save_persisted();

        let (connected, addr) = self
            .device
            .lock()
            .ok()
            .map(|d| (d.connected, d.addr.clone()))
            .unwrap_or((false, String::new()));

        let flags = SimFeatureFlags {
            wallpaper_enabled,
            widgets_enabled,
            device_model: model,
            render_scale: scale,
            assistive_touch_enabled,
            reduce_transparency,
            custom_resolution_enabled: custom_on,
            custom_width: cw,
            custom_height: ch,
        };
        if connected && !addr.is_empty() {
            self.sync_feature_flags_to_device(&addr, &bundle, &flags)?;
            self.sync_reduce_transparency_to_device(&addr, &bundle, reduce_transparency)?;
        }
        Ok(flags)
    }

    pub(super) fn probe_reduce_transparency(&self, addr: &str, bundle: &str) -> Option<bool> {
        let feat_dir = self.work_dir().join("features");
        let _ = fs::create_dir_all(&feat_dir);
        let local_plist = feat_dir.join("probe_com.apple.Accessibility.plist");
        let _ = fs::remove_file(&local_plist);
        let local_str = local_plist.to_string_lossy().to_string();
        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
        let candidates = [
            format!("{active_root_dev}/private/var/mobile/Library/Preferences/com.apple.Accessibility.plist"),
            format!("{active_root_dev}/var/mobile/Library/Preferences/com.apple.Accessibility.plist"),
        ];
        let mut fetched = false;
        for remote in &candidates {
            if let Ok(out) = self.run_hdc(
                Some(addr),
                &["file", "recv", "-b", bundle, remote, &local_str],
            ) {
                if !out.contains("[Fail]") && local_plist.is_file() {
                    fetched = true;
                    break;
                }
            }
        }
        if !fetched {
            let _ = fs::remove_file(&local_plist);
            return None;
        }
        let val = plist::Value::from_file(&local_plist).ok();
        let _ = fs::remove_file(&local_plist);
        let dict = val.as_ref().and_then(|v| v.as_dictionary())?;
        dict.get("EnhancedBackgroundContrastEnabled").and_then(|v| {
            v.as_boolean()
                .or_else(|| v.as_unsigned_integer().map(|n| n != 0))
                .or_else(|| v.as_signed_integer().map(|n| n != 0))
        })
    }

    pub(super) fn sync_reduce_transparency_to_device(
        &self,
        addr: &str,
        bundle: &str,
        enabled: bool,
    ) -> Result<(), String> {
        let feat_dir = self.work_dir().join("features");
        fs::create_dir_all(&feat_dir).map_err(|e| e.to_string())?;
        let local_plist = feat_dir.join("com.apple.Accessibility.plist");
        let _ = fs::remove_file(&local_plist);
        let local_str = local_plist.to_string_lossy().to_string();
        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
        let pref_dir_remote = format!("{active_root_dev}/private/var/mobile/Library/Preferences");
        let remote_plist = format!("{pref_dir_remote}/com.apple.Accessibility.plist");
        let _ = self.run_hdc(
            Some(addr),
            &["shell", "-b", bundle, &format!("mkdir -p '{pref_dir_remote}'")],
        );

        let mut dict = match self.run_hdc(
            Some(addr),
            &["file", "recv", "-b", bundle, &remote_plist, &local_str],
        ) {
            Ok(out) if !out.contains("[Fail]") && local_plist.is_file() => {
                plist::Value::from_file(&local_plist)
                    .ok()
                    .and_then(|v| v.into_dictionary())
                    .unwrap_or_default()
            }
            _ => plist::Dictionary::new(),
        };
        dict.insert(
            "EnhancedBackgroundContrastEnabled".to_string(),
            plist::Value::Boolean(enabled),
        );
        plist::Value::Dictionary(dict)
            .to_file_binary(&local_plist)
            .map_err(|e| format!("序列化 com.apple.Accessibility.plist 失败: {e}"))?;

        let send_out = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &local_str, &remote_plist],
        )?;
        let _ = fs::remove_file(&local_plist);
        if send_out.contains("[Fail]") {
            return Err(format!(
                "写入 com.apple.Accessibility.plist 失败: {}",
                send_out.trim()
            ));
        }
        Ok(())
    }

    pub(super) fn sync_feature_flags_to_device(
        &self,
        addr: &str,
        bundle: &str,
        flags: &SimFeatureFlags,
    ) -> Result<(), String> {
        let feat_dir = self.work_dir().join("features");
        fs::create_dir_all(&feat_dir).map_err(|e| e.to_string())?;
        let cfg_local = feat_dir.join("features.json");
        let cfg_json = serde_json::to_string_pretty(flags).map_err(|e| e.to_string())?;
        fs::write(&cfg_local, cfg_json).map_err(|e| e.to_string())?;
        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!("mkdir -p '{active_root_dev}/System/Library/Caches/harmonios'"),
            ],
        );
        let cfg_remote = format!("{active_root_dev}/System/Library/Caches/harmonios/features.json");
        let cfg_local_str = cfg_local.to_string_lossy().to_string();
        let send_cfg = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &cfg_local_str, &cfg_remote],
        )?;
        let _ = fs::remove_file(&cfg_local);
        if send_cfg.contains("[Fail]") {
            return Err(format!("写入 features.json 失败: {}", send_cfg.trim()));
        }
        Ok(())
    }

    /// Sync `jailbreak.json`, `/var/jb/Library/LaunchDaemons/*.plist` into
    /// `System/Library/xpc/launchd.plist`, and `tweak-daemons` into
    /// `System/Library/Caches/harmonios/tweak-daemons` on the target device.
    pub(super) fn sync_jailbreak_state_to_device(
        &self,
        addr: &str,
        bundle: &str,
        sileo_enabled: bool,
        tweaks_enabled: bool,
    ) -> Result<(), String> {
        let jb_work = self.work_dir().join("jailbreak");
        fs::create_dir_all(&jb_work).map_err(|e| e.to_string())?;

        // 1. Write jailbreak.json boot config
        let cfg = JailbreakBootConfig {
            sileo_enabled,
            tweaks_enabled: sileo_enabled && tweaks_enabled,
        };
        let cfg_local = jb_work.join("jailbreak.json");
        let cfg_json = serde_json::to_string_pretty(&cfg).map_err(|e| e.to_string())?;
        fs::write(&cfg_local, cfg_json).map_err(|e| e.to_string())?;
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                "mkdir -p data/storage/el2/base/files/ios-root/System/Library/Caches/harmonios",
            ],
        );
        let cfg_remote = format!(
            "data/storage/el2/base/files/ios-root/{}",
            jailbreak::JAILBREAK_CONFIG_REL
        );
        let cfg_local_str = cfg_local.to_string_lossy().to_string();
        let send_cfg = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &cfg_local_str, &cfg_remote],
        )?;
        let _ = fs::remove_file(&cfg_local);
        if send_cfg.contains("[Fail]") {
            return Err(format!("写入 jailbreak.json 失败: {}", send_cfg.trim()));
        }

        // 2. Sync package LaunchDaemons into System/Library/xpc/launchd.plist
        let remote_launchd = format!(
            "data/storage/el2/base/files/ios-root/{}",
            jailbreak::LAUNCHD_PLIST_REL
        );
        let local_launchd = jb_work.join("launchd.plist");
        let _ = fs::remove_file(&local_launchd);
        let local_launchd_str = local_launchd.to_string_lossy().to_string();
        if self
            .run_hdc(
                Some(addr),
                &[
                    "file",
                    "recv",
                    "-b",
                    bundle,
                    &remote_launchd,
                    &local_launchd_str,
                ],
            )
            .is_ok()
            && local_launchd.is_file()
        {
            let pkg_plists = if sileo_enabled {
                self.pull_device_plist_dir(
                    addr,
                    bundle,
                    "data/storage/el2/base/files/ios-root/private/var/jb/Library/LaunchDaemons",
                    &jb_work.join("pkg-daemons.tar"),
                )
            } else {
                Vec::new()
            };
            if let Ok(raw) = fs::read(&local_launchd) {
                match jailbreak::sync_package_jobs_in_plist(&raw, &pkg_plists, sileo_enabled) {
                    Ok((Some(updated), logs)) => {
                        for line in logs {
                            self.push_log(format!("sileo: {line}"));
                        }
                        if fs::write(&local_launchd, updated).is_ok() {
                            let _ = self.run_hdc(
                                Some(addr),
                                &[
                                    "file",
                                    "send",
                                    "-b",
                                    bundle,
                                    &local_launchd_str,
                                    &remote_launchd,
                                ],
                            );
                            self.push_log("sileo: updated System/Library/xpc/launchd.plist");
                        }
                    }
                    Ok((None, logs)) => {
                        for line in logs {
                            self.push_log(format!("sileo: {line}"));
                        }
                    }
                    Err(e) => {
                        self.push_log(format!("[WARN] sileo: launchd.plist sync skipped: {e}"));
                    }
                }
            }
            let _ = fs::remove_file(&local_launchd);
        }

        // 3. Sync tweak-daemons list
        let remote_tweak_daemons = format!(
            "data/storage/el2/base/files/ios-root/{}",
            jailbreak::TWEAK_DAEMONS_REL
        );
        let daemons = if sileo_enabled && tweaks_enabled {
            let mut plists = self.pull_device_plist_dir(
                addr,
                bundle,
                "data/storage/el2/base/files/ios-root/private/var/jb/usr/lib/TweakInject",
                &jb_work.join("tweak-plists-1.tar"),
            );
            let mut extra = self.pull_device_plist_dir(
                addr,
                bundle,
                "data/storage/el2/base/files/ios-root/private/var/jb/Library/MobileSubstrate/DynamicLibraries",
                &jb_work.join("tweak-plists-2.tar"),
            );
            plists.append(&mut extra);
            jailbreak::collect_tweak_daemons(&plists)
        } else {
            Vec::new()
        };

        if daemons.is_empty() {
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("rm -f '{remote_tweak_daemons}'"),
                ],
            );
        } else {
            let td_local = jb_work.join("tweak-daemons");
            let content = format!("{}\n", daemons.join("\n"));
            fs::write(&td_local, content).map_err(|e| e.to_string())?;
            let td_local_str = td_local.to_string_lossy().to_string();
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "file",
                    "send",
                    "-b",
                    bundle,
                    &td_local_str,
                    &remote_tweak_daemons,
                ],
            );
            let _ = fs::remove_file(&td_local);
            self.push_log(format!(
                "sileo: synced tweak-daemons ({} target daemon(s))",
                daemons.len()
            ));
        }

        Ok(())
    }
}
