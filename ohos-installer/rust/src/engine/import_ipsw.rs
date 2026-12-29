use super::{DeviceStatus, OhosInstallerEngine};
use harmonios_converter::toolkit::hap_repack::{
    repack_base_hap_or_hsp, repack_base_hap_with_label, repack_ioscache_hsp_for_module,
    repack_ioscache_hsp_with_boot, vm_slot_hsp_modules,
};
use harmonios_converter::toolkit::ios_system_prep::{
    build_unified_environment_from_ipsw_streaming_for_module,
    extract_incremental_rootfs_from_ipsw, ROOTFS_EXTRACT_STAMP_REL, ROOTFS_EXTRACT_VERSION,
};
use harmonios_converter::toolkit::{
    is_ioscache_so_current, rebuild_ioscache_from_ipsw, set_cancel_flag, set_progress_hook,
};
use harmonios_installer_core::native_sign::sign_hap_native;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

impl OhosInstallerEngine {
    pub(super) fn run_import_ipsw_and_install_env_inner(
        self: &Arc<Self>,
        addr: &str,
        ipsw_path: &Path,
        target_root_rel: &str,
        target_label: &str,
    ) -> Result<String, String> {
        struct ProgressHookGuard;
        impl Drop for ProgressHookGuard {
            fn drop(&mut self) {
                set_progress_hook(None);
                set_cancel_flag(None);
            }
        }
        set_cancel_flag(Some(Arc::clone(&self.job_cancel)));
        let _cancel_guard = ProgressHookGuard;
        self.check_job_cancelled()?;

        harmonios_converter::toolkit::ios_system_prep::validate_tv_firmware(ipsw_path, target_label)
            .map_err(|e| e.to_string())?;
        let signing = self.signing_material()?;
        let bundle = self.target_bundle();
        let is_primary_root = target_root_rel == "ios-root";
        let (cache_mod, systm_mod) = vm_slot_hsp_modules(target_root_rel);
        let sysroot = self.local_sysroot_dir_for(target_root_rel);
        let tmpl_ioscache = self.templates_dir.join("ioscache-shell-unsigned.hsp");
        let tmpl_runtime = self.templates_dir.join("hmruntime-unsigned.hsp");
        let tmpl_entry = self.templates_dir.join("harmonios-unsigned.hap");
        for p in [&tmpl_ioscache, &tmpl_runtime, &tmpl_entry] {
            if !p.is_file() {
                return Err(format!("缺少内置运行时模板: {}", p.display()));
            }
        }

        let dev_version_code = self
            .device
            .lock()
            .ok()
            .map(|d| d.version_code)
            .unwrap_or(0);
        let (bundled_version_code, bundled_fp) = self.bundled_runtime_info();
        let target_version_code = if dev_version_code > 0 {
            dev_version_code
        } else {
            bundled_version_code
        };

        let sim_work = self.work_dir().join("unified_env");
        let _ = fs::remove_dir_all(&sim_work);
        fs::create_dir_all(&sim_work).map_err(|e| e.to_string())?;

        // Fast path when ios-root + iossystm are ALREADY up to date on the device
        // (`full-blacklist-v7` + ExtensionKit targets), and ONLY `libhm_ioscache.so`
        // needs rebuilding (e.g. expanded 56-framework simulator closure upgrade):
        // skip the 9.5 GB RootFS decrypt/extract/sync and rebuild only `ioscache.hsp`.
        if is_primary_root && dev_version_code > 0 && !is_ioscache_so_current(&sysroot) {
            let device_stamp = self
                .run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        &bundle,
                        &format!(
                            "cat 'data/storage/el2/base/files/ios-root/{ROOTFS_EXTRACT_STAMP_REL}' 2>/dev/null || echo 'MISS'"
                        ),
                    ],
                )
                .unwrap_or_default();
            if device_stamp.trim() == ROOTFS_EXTRACT_VERSION.trim() {
                self.push_log(
                    "fast ioscache-only rebuild: device ios-root already matches current stamp -> streaming rebuild of libhm_ioscache.so",
                );
                self.set_progress(5, "检测到 RootFS 已是最新，正在快速重建新版系统缓存 (ioscache.hsp)...");
                let engine_for_cb = Arc::clone(self);
                set_progress_hook(Some(Arc::new(move |pct, msg| {
                    let mapped = 5u8.saturating_add(((pct.min(100) * 65) / 100) as u8);
                    engine_for_cb.set_progress(mapped, msg);
                })));
                let cache_res = rebuild_ioscache_from_ipsw(ipsw_path, &sysroot);
                set_progress_hook(None);
                if ipsw_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("cli-"))
                {
                    let _ = fs::remove_file(ipsw_path);
                }
                cache_res.inspect_err(|_| {
                    let _ = fs::remove_dir_all(&sim_work);
                })?;
                let cache_so = sysroot.join("libhm_ioscache.so");
                let boot_so = self.ensure_iosboot_so(Some(addr))?;
                let work = self.work_dir().join("env");
                fs::create_dir_all(&work).map_err(|e| e.to_string())?;
                let ioscache_unsigned = work.join("ioscache-unsigned.hsp");
                let ioscache_signed = work.join("ioscache-signed.hsp");
                self.set_progress(75, "正在打包并签名新版 fast_svc ioscache.hsp...");
                repack_ioscache_hsp_with_boot(
                    &tmpl_ioscache,
                    &cache_so,
                    Some(&boot_so),
                    &bundle,
                    target_version_code,
                    &ioscache_unsigned,
                )?;
                sign_hap_native(&signing, &ioscache_unsigned, &ioscache_signed)?;
                let _ = fs::remove_file(&ioscache_unsigned);
                self.force_stop_target_bundle(addr);
                self.set_progress(88, "正在安装新版 fast_svc ioscache.hsp...");
                let pstr = ioscache_signed.to_string_lossy().to_string();
                let out = self.run_hdc(Some(addr), &["install", "-r", &pstr])?;
                let _ = fs::remove_file(&ioscache_signed);
                if !out.to_ascii_lowercase().contains("install bundle successfully") {
                    let _ = fs::remove_dir_all(&sim_work);
                    return Err(format!("安装 ioscache.hsp 失败: {}", out.trim()));
                }
                let _ = fs::write(sysroot.join(".ioscache_has_fast_svc_v1"), b"1");
                if let Err(e) = self.sync_ioscache_ext_hsps(
                    addr,
                    &sysroot,
                    &work,
                    &tmpl_ioscache,
                    &signing,
                    &bundle,
                    target_version_code,
                    &cache_mod,
                    91,
                ) {
                    let _ = fs::remove_dir_all(&sim_work);
                    return Err(e);
                }
                let _ = fs::remove_dir_all(&sim_work);
                let _ = self.sync_sysroot_to_sandbox(addr, &bundle, &sysroot, target_root_rel);
                let msg = "已快速重建并安装 fast_svc 版 ioscache.hsp（跳过重复 RootFS 解压与拷贝），可直接启动模拟器。".to_string();
                self.set_progress(100, msg.clone());
                return Ok(msg);
            }
        }

        // Fast incremental RootFS update path: if the target device already has
        // Harmonios + ios-root installed and local sysroot cache artifacts exist,
        // extract ONLY newly added/unblocked files from the IPSW and overlay them
        // onto the device's existing ios-root (preserving .csstore and user data).
        if is_primary_root
            && dev_version_code > 0
            && is_ioscache_so_current(&sysroot)
            && sysroot.join("cache-data.pack").is_file()
        {
            let device_stamp = self
                .run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        &bundle,
                        &format!(
                            "cat 'data/storage/el2/base/files/ios-root/{ROOTFS_EXTRACT_STAMP_REL}' 2>/dev/null || echo 'MISS'"
                        ),
                    ],
                )
                .unwrap_or_default();
            let stamp_trimmed = device_stamp.trim();
            let has_ext_targets = self
                .run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        &bundle,
                        "grep -c 'ExtensionKit/Extensions' data/storage/el2/base/files/ios-root/System/Library/Caches/harmonios/ios-system-targets.json 2>/dev/null || echo 0",
                    ],
                )
                .unwrap_or_default()
                .trim()
                .parse::<usize>()
                .unwrap_or(0)
                > 0
                && self
                    .run_hdc(
                        Some(addr),
                        &[
                            "shell",
                            "-b",
                            &bundle,
                            "grep -c '\"hidBundleEmbedded\": true' data/storage/el2/base/files/ios-root/System/Library/Caches/harmonios/ios-system-targets.json 2>/dev/null || echo 0",
                        ],
                    )
                    .unwrap_or_default()
                    .trim()
                    .parse::<usize>()
                    .unwrap_or(0)
                    > 0;
            if !stamp_trimmed.is_empty()
                && stamp_trimmed != "MISS"
                && !stamp_trimmed.contains("[Fail]")
                && has_ext_targets
            {
                self.push_log(format!(
                    "incremental rootfs update: detected existing ios-root ({stamp_trimmed}) -> delta sync to {}",
                    ROOTFS_EXTRACT_VERSION.trim()
                ));
                self.set_progress(2, "检测到已有环境，正在增量更新 iOS RootFS...");
                let engine_for_cb = Arc::clone(self);
                set_progress_hook(Some(Arc::new(move |pct, msg| {
                    let mapped = 2u8.saturating_add(((pct.min(100) * 80) / 100) as u8);
                    engine_for_cb.set_progress(mapped, msg);
                })));
                let inc_res = extract_incremental_rootfs_from_ipsw(
                    ipsw_path,
                    &sysroot,
                    &sim_work,
                    Some(stamp_trimmed),
                );
                set_progress_hook(None);
                if ipsw_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("cli-"))
                {
                    let _ = fs::remove_file(ipsw_path);
                }
                let inc = match inc_res {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = fs::remove_dir_all(&sim_work);
                        return Err(e);
                    }
                };
                self.check_job_cancelled()?;
                self.force_stop_target_bundle(addr);
                self.set_progress(85, "正在分片直写增量 RootFS 至果易通沙箱（零大包落盘）...");
                let ios_root_dir = sim_work.join("ios-root");
                let shard_dir = sim_work.join("shards");
                let sync_res = self.sync_ios_root_sharded(
                    addr,
                    &bundle,
                    &ios_root_dir,
                    &shard_dir,
                    85,
                    98,
                    "ios-root",
                );
                let _ = fs::remove_dir_all(&sim_work);
                let (entry_count, total_bytes) = sync_res?;
                self.push_log(format!(
                    "stream-unpacked incremental ios-root ({entry_count} entries, {total_bytes} bytes; {} files, {} symlinks, manifest={})",
                    inc.files, inc.symlinks, inc.manifest_entries
                ));
                self.refresh_disk_status();
                let mb = inc.bytes as f64 / (1024.0 * 1024.0);
                let msg = format!(
                    "RootFS 增量更新完成：新增/更新 {} 个文件（{:.1} MB），已直接写入 ios-root 无需首启解压。",
                    inc.files + inc.symlinks,
                    mb
                );
                self.set_progress(100, msg.clone());
                return Ok(msg);
            }
        }

        let shard_dir = sim_work.join("shards");
        let _ = fs::remove_dir_all(&shard_dir);
        fs::create_dir_all(&shard_dir).map_err(|e| e.to_string())?;

        let work = self.work_dir().join("env");
        fs::create_dir_all(&work).map_err(|e| e.to_string())?;

        // Enable live concurrent sandbox streaming EVEN ON BRAND-NEW DEVICES!
        // `harmonios.hap` only depends on `ioscache` + `hmruntime` (not `iossystm`),
        // so on a clean phone we bootstrap the sandbox in ~5s using the tiny 24 KB
        // `ioscache-shell` + `hmruntime` + `harmonios` templates before Pass 1 starts.
        // That eliminates writing 6 GB of local shards to flash AND overlaps the entire
        // ~4 min shard upload/unpack phase with Pass 2, Pass 3, signing, and sysroot sync!
        let mut live_sandbox_stream = false;
        let mut bootstrapped_runtime_and_app = false;
        let has_launcher = self
            .device
            .lock()
            .map(|d| d.has_launcher)
            .unwrap_or(dev_version_code > 0);
        if !has_launcher {
            self.set_progress(1, "正在预置运行环境沙箱以启用边解压边直写...");
            let shell_unsigned = work.join("ioscache-shell-boot-unsigned.hsp");
            let shell_signed = work.join("ioscache-shell-boot-signed.hsp");
            let rt_unsigned = work.join("hmruntime-boot-unsigned.hsp");
            let rt_signed = work.join("hmruntime-boot-signed.hsp");
            let entry_unsigned_boot = work.join("harmonios-boot-unsigned.hap");
            let entry_signed_boot = work.join("harmonios-boot-signed.hap");

            let boot_res: Result<(), String> = (|| {
                let shell_src = if target_version_code != bundled_version_code
                    || bundle != "fun.oboard.harmonios"
                {
                    repack_base_hap_or_hsp(
                        &tmpl_ioscache,
                        &bundle,
                        target_version_code,
                        &shell_unsigned,
                    )?;
                    shell_unsigned.as_path()
                } else {
                    tmpl_ioscache.as_path()
                };
                let rt_src = if target_version_code != bundled_version_code
                    || bundle != "fun.oboard.harmonios"
                {
                    repack_base_hap_or_hsp(
                        &tmpl_runtime,
                        &bundle,
                        target_version_code,
                        &rt_unsigned,
                    )?;
                    rt_unsigned.as_path()
                } else {
                    tmpl_runtime.as_path()
                };
                let primary_label = self.active_vm_display_name();
                let entry_src = if target_version_code != bundled_version_code
                    || bundle != "fun.oboard.harmonios"
                    || primary_label.is_some()
                {
                    repack_base_hap_with_label(
                        &tmpl_entry,
                        &bundle,
                        target_version_code,
                        primary_label.as_deref(),
                        &entry_unsigned_boot,
                    )?;
                    entry_unsigned_boot.as_path()
                } else {
                    tmpl_entry.as_path()
                };

                for (label, src, dst) in [
                    ("ioscache-shell.hsp", shell_src, shell_signed.as_path()),
                    ("hmruntime.hsp", rt_src, rt_signed.as_path()),
                    ("harmonios.hap", entry_src, entry_signed_boot.as_path()),
                ] {
                    self.check_job_cancelled()?;
                    sign_hap_native(&signing, src, dst)?;
                    let pstr = dst.to_string_lossy().to_string();
                    let out = self.run_hdc(Some(addr), &["install", "-r", &pstr])?;
                    let _ = fs::remove_file(dst);
                    self.push_log(format!("bootstrap {label}: {}", out.trim()));
                    if !out.to_ascii_lowercase().contains("install bundle successfully") {
                        return Err(format!("预置安装 {label} 失败: {}", out.trim()));
                    }
                }
                Ok(())
            })();

            let _ = fs::remove_file(&shell_unsigned);
            let _ = fs::remove_file(&shell_signed);
            let _ = fs::remove_file(&rt_unsigned);
            let _ = fs::remove_file(&rt_signed);
            let _ = fs::remove_file(&entry_unsigned_boot);
            let _ = fs::remove_file(&entry_signed_boot);

            match boot_res {
                Ok(()) => {
                    bootstrapped_runtime_and_app = true;
                }
                Err(e) => {
                    // Non-fatal fallback: if early bootstrap fails for any reason, fall back
                    // gracefully to offline shard staging + post-install unpack.
                    self.push_log(format!("预置沙箱跳过，回退至离线分片模式: {e}"));
                }
            }
        }

        if has_launcher || bootstrapped_runtime_and_app {
            self.ensure_target_sandbox_dir(addr, &bundle);
            if self
                .prepare_clean_ios_root_for_full_stream(addr, &bundle, target_root_rel)
                .is_ok()
            {
                live_sandbox_stream = true;
            }
        }

        let pending_shards: Arc<Mutex<Vec<(usize, PathBuf, u64, u64)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let mut pusher_handle: Option<std::thread::JoinHandle<Result<usize, String>>> = None;

        let engine_for_cb = Arc::clone(self);
        set_progress_hook(Some(Arc::new(move |pct, msg| {
            // Map build_unified_environment_from_ipsw_streaming 0..=100 into 2..=66
            let mapped = 2u8.saturating_add(((pct.min(100) * 64) / 100) as u8);
            engine_for_cb.set_progress(mapped, msg);
        })));

        let build_res = if live_sandbox_stream {
            let (tx, handle) = self.spawn_double_buffered_shard_pusher(
                addr,
                &bundle,
                if is_primary_root { "ios-root" } else { "vm-root" },
                6,
                target_root_rel,
            );
            pusher_handle = Some(handle);
            build_unified_environment_from_ipsw_streaming_for_module(
                ipsw_path,
                &sysroot,
                &sim_work,
                &tmpl_ioscache,
                &bundle,
                target_version_code,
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
            build_unified_environment_from_ipsw_streaming_for_module(
                ipsw_path,
                &sysroot,
                &sim_work,
                &tmpl_ioscache,
                &bundle,
                target_version_code,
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
        self.refresh_disk_status();
        if let Err(e) = self.check_job_cancelled() {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }

        // Repack ioscache (+ hmruntime/harmonios if not already bootstrapped), sign &
        // overlap `hdc install -r ioscache-signed.hsp` with `sign(iossystm.hsp)` while
        // the background double-buffered shard pusher continues draining remaining shards!
        let cache_so = sysroot.join("libhm_ioscache.so");
        let boot_so = match self.ensure_iosboot_so(Some(addr)) {
            Ok(p) => p,
            Err(e) => {
                if let Some(h) = pusher_handle.take() {
                    let _ = h.join();
                }
                let _ = fs::remove_dir_all(&sim_work);
                return Err(e);
            }
        };
        let ioscache_unsigned = work.join("ioscache-unsigned.hsp");
        let iossystm_unsigned = sim_work.join("iossystm-unsigned.hsp");
        let runtime_unsigned = work.join("hmruntime-unsigned.hsp");
        let entry_unsigned = work.join("harmonios-unsigned.hap");
        let ioscache_signed = work.join("ioscache-signed.hsp");
        let iossystm_signed = sim_work.join("iossystm-signed.hsp");
        let runtime_signed = work.join("hmruntime-signed.hsp");
        let entry_signed = work.join("harmonios-signed.hap");

        self.set_progress(67, format!("正在打包并签名共享缓存 ({cache_mod}.hsp)..."));
        if let Err(e) = repack_ioscache_hsp_for_module(
            &tmpl_ioscache,
            &cache_so,
            Some(&boot_so),
            &bundle,
            target_version_code,
            &cache_mod,
            &ioscache_unsigned,
        ) {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        if let Err(e) = sign_hap_native(&signing, &ioscache_unsigned, &ioscache_signed) {
            let _ = fs::remove_file(&ioscache_unsigned);
            let _ = fs::remove_file(&ioscache_signed);
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        let _ = fs::remove_file(&ioscache_unsigned);

        self.force_stop_target_bundle(addr);
        // Overlap `hdc install -r ioscache-signed.hsp` (~25s) with `sign(iossystm.hsp)` (~38s)!
        let inst_engine = Arc::clone(self);
        let inst_addr = addr.to_string();
        let inst_cache_path = ioscache_signed.clone();
        let inst_sysroot = sysroot.clone();
        let ioscache_install_handle = std::thread::spawn(move || -> Result<(), String> {
            let pstr = inst_cache_path.to_string_lossy().to_string();
            let out = inst_engine.run_hdc(Some(&inst_addr), &["install", "-r", &pstr])?;
            let _ = fs::remove_file(&inst_cache_path);
            inst_engine.push_log(format!("install ioscache.hsp: {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                return Err(format!("安装 ioscache.hsp 失败: {}", out.trim()));
            }
            let _ = fs::write(inst_sysroot.join(".ioscache_has_fast_svc_v1"), b"1");
            Ok(())
        });

        self.set_progress(70, "正在签名 iossystm.hsp（后台同步安装 ioscache.hsp）...");
        let sign_systm_res = sign_hap_native(&signing, &iossystm_unsigned, &iossystm_signed);
        let _ = fs::remove_file(&iossystm_unsigned);
        let cache_inst_res = match ioscache_install_handle.join() {
            Ok(r) => r,
            Err(_) => Err("安装 ioscache.hsp 线程发生 panic".to_string()),
        };
        if let Err(e) = sign_systm_res.and(cache_inst_res) {
            let _ = fs::remove_file(&ioscache_signed);
            let _ = fs::remove_file(&iossystm_signed);
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        if let Err(e) = self.sync_ioscache_ext_hsps(
            addr,
            &sysroot,
            &work,
            &tmpl_ioscache,
            &signing,
            &bundle,
            target_version_code,
            &cache_mod,
            71,
        ) {
            let _ = fs::remove_file(&iossystm_signed);
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        harmonios_converter::toolkit::cache::clear_memo();

        // Install the instance's own isolated system HSP (`iossystm` for primary,
        // `hms_<slot>` for secondary VMs — never overwrites the primary HSP!).
        let systm_label = format!("{systm_mod}.hsp");
        let mut remaining_installs: Vec<(u8, String, PathBuf)> =
            vec![(74u8, systm_label, iossystm_signed.clone())];
        if !bootstrapped_runtime_and_app {
            let runtime_src = if target_version_code != bundled_version_code {
                repack_base_hap_or_hsp(&tmpl_runtime, &bundle, target_version_code, &runtime_unsigned)?;
                runtime_unsigned.as_path()
            } else {
                tmpl_runtime.as_path()
            };
            let primary_label = self.active_vm_display_name();
            let entry_src = if target_version_code != bundled_version_code
                || bundle != "fun.oboard.harmonios"
                || primary_label.is_some()
            {
                repack_base_hap_with_label(
                    &tmpl_entry,
                    &bundle,
                    target_version_code,
                    primary_label.as_deref(),
                    &entry_unsigned,
                )?;
                entry_unsigned.as_path()
            } else {
                tmpl_entry.as_path()
            };
            self.set_progress(72, "正在签名 hmruntime.hsp 与 harmonios.hap...");
            sign_hap_native(&signing, runtime_src, &runtime_signed)?;
            sign_hap_native(&signing, entry_src, &entry_signed)?;
            let _ = fs::remove_file(&runtime_unsigned);
            let _ = fs::remove_file(&entry_unsigned);
            remaining_installs.push((76u8, "hmruntime.hsp".into(), runtime_signed.clone()));
            remaining_installs.push((78u8, "harmonios.hap".into(), entry_signed.clone()));
        }

        for (pct, label, path) in remaining_installs {
            if let Err(e) = self.check_job_cancelled() {
                let _ = fs::remove_file(&iossystm_signed);
                let _ = fs::remove_file(&runtime_signed);
                let _ = fs::remove_file(&entry_signed);
                if let Some(h) = pusher_handle.take() {
                    let _ = h.join();
                }
                let _ = fs::remove_dir_all(&sim_work);
                return Err(e);
            }
            self.set_progress(pct, format!("正在安装 {label}..."));
            let pstr = path.to_string_lossy().to_string();
            let out = self.run_hdc(Some(addr), &["install", "-r", &pstr]);
            let _ = fs::remove_file(&path);
            let out = match out {
                Ok(o) => o,
                Err(e) => {
                    let _ = fs::remove_file(&iossystm_signed);
                    let _ = fs::remove_file(&runtime_signed);
                    let _ = fs::remove_file(&entry_signed);
                    if let Some(h) = pusher_handle.take() {
                        let _ = h.join();
                    }
                    let _ = fs::remove_dir_all(&sim_work);
                    return Err(e);
                }
            };
            self.push_log(format!("install {label}: {}", out.trim()));
            if !out.to_ascii_lowercase().contains("install bundle successfully") {
                let _ = fs::remove_file(&iossystm_signed);
                let _ = fs::remove_file(&runtime_signed);
                let _ = fs::remove_file(&entry_signed);
                if let Some(h) = pusher_handle.take() {
                    let _ = h.join();
                }
                let _ = fs::remove_dir_all(&sim_work);
                return Err(format!("安装 {label} 失败: {}", out.trim()));
            }
        }

        if let Err(e) = self.check_job_cancelled() {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }
        self.set_progress(80, "正在初始化运行环境沙箱...");
        self.ensure_target_sandbox_dir(addr, &bundle);

        if let Err(e) = self.sync_sysroot_to_sandbox(addr, &bundle, &sysroot, target_root_rel) {
            if let Some(h) = pusher_handle.take() {
                let _ = h.join();
            }
            let _ = fs::remove_dir_all(&sim_work);
            return Err(e);
        }

        if let Some(h) = pusher_handle.take() {
            self.set_progress(92, "正在等待后台 RootFS 分片写入完成...");
            let pusher_res = match h.join() {
                Ok(r) => r,
                Err(_) => Err("后台沙箱写入线程发生 panic".to_string()),
            };
            if let Err(pe) = pusher_res {
                let _ = fs::remove_dir_all(&sim_work);
                return Err(pe);
            }
        }

        if live_sandbox_stream && built.streamed_shards {
            self.set_progress(95, format!("{target_label} 根文件系统已写入完成"));
            self.push_log(format!(
                "concurrently streamed unified {target_root_rel} ({} entries, {} bytes directly into {target_root_rel})",
                built.streamed_entries, built.streamed_bytes
            ));
            let _ = fs::remove_dir_all(&sim_work);
        } else if built.streamed_shards {
            // Fallback offline shards path (only if early bootstrap failed)
            let remote_root = format!("data/storage/el2/base/files/{target_root_rel}");
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    &format!(
                        "mkdir -p '{remote_root}' && rm -f data/storage/el2/base/files/.ios-root-shard*.tar"
                    ),
                ],
            );
            let shards = pending_shards
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default();
            let total_shards = shards.len().max(1);
            let (tx, handle) = self.spawn_double_buffered_shard_pusher(
                addr,
                &bundle,
                if is_primary_root { "ios-root" } else { "vm-root" },
                4,
                target_root_rel,
            );
            for (i, (shard_idx, shard_path, entries, bytes)) in shards.into_iter().enumerate() {
                if let Err(e) = self.check_job_cancelled() {
                    drop(tx);
                    let _ = handle.join();
                    let _ = fs::remove_dir_all(&sim_work);
                    return Err(e);
                }
                let pct = 84u8.saturating_add((((i + 1) * 14) / total_shards) as u8).min(98);
                self.set_progress(
                    pct,
                    format!(
                        "正在双缓冲直写 {target_label} RootFS 分片 #{shard_idx}/{total_shards}（{entries} 项 · {:.1} MB）...",
                        bytes as f64 / (1024.0 * 1024.0)
                    ),
                );
                if tx.send((shard_idx, shard_path, entries, bytes)).is_err() {
                    break;
                }
            }
            drop(tx);
            let pusher_res = match handle.join() {
                Ok(r) => r,
                Err(_) => Err("后台沙箱写入线程发生 panic".to_string()),
            };
            let _ = fs::remove_dir_all(&sim_work);
            pusher_res?;
            self.push_log(format!(
                "stream-unpacked unified {target_root_rel} ({} entries, {} bytes directly into {target_root_rel})",
                built.streamed_entries, built.streamed_bytes
            ));
        } else {
            self.set_progress(84, format!("正在写入 {target_label} 根文件系统至果易通沙箱..."));
            let ios_root_dir = sim_work.join("ios-root");
            let sync_res = self.sync_ios_root_sharded(
                addr,
                &bundle,
                &ios_root_dir,
                &shard_dir,
                84,
                99,
                target_root_rel,
            );
            let _ = fs::remove_dir_all(&sim_work);
            let (entry_count, total_bytes) = sync_res?;
            self.push_log(format!(
                "stream-unpacked unified {target_root_rel} ({entry_count} entries, {total_bytes} bytes directly into {target_root_rel})"
            ));
        }

        if is_primary_root {
            self.invalidate_device_lsd_and_legacy_staged_apps(addr, &bundle);
        }

        if let Ok(mut p) = self.persisted.lock() {
            p.installed_runtime_fingerprint = bundled_fp;
            p.installed_runtime_version_code = bundled_version_code;
        }
        self.save_persisted();
        let refreshed_dev = self.refresh_device(addr).unwrap_or_else(|_| {
            self.device
                .lock()
                .map(|d| d.clone())
                .unwrap_or_else(|_| DeviceStatus {
                    addr: addr.to_string(),
                    connected: true,
                    ..Default::default()
                })
        });

        self.check_job_cancelled()?;
        // Automatically install ALL extracted iOS system apps as part of unified environment setup
        let sysapps_msg = if built.system_apps_extracted > 0 {
            match self.run_install_system_apps_with_progress(&refreshed_dev, 87, 99) {
                Ok(m) => m,
                Err(e) => {
                    self.push_log(format!("自动安装系统应用跳过/部分失败: {e}"));
                    format!("系统应用安装跳过: {e}")
                }
            }
        } else {
            "未提取到系统应用".into()
        };

        Ok(format!(
            "运行环境与完整 iOS {} ({}) 模拟器已一步安装完成（{} 个守护进程 · {}）",
            built.manifest.product_version,
            built.manifest.build_version,
            built.manifest.targets.len(),
            sysapps_msg
        ))
    }
}
