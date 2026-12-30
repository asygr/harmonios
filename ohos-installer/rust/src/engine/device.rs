use super::util::{decode_base64_loose, parse_bm_dump, parse_df_k_avail};
use super::{
    default_render_scale, normalize_custom_dimension, normalize_render_scale, CachedDiskStatus,
    DeviceStatus, InstalledGuestItem, InstallerSnapshot, JobStatus, OhosInstallerEngine,
    SimFeatureFlags, DEFAULT_VERSION_CODE,
};
use crate::jailbreak::{self, JailbreakStatus, SILEO_BUNDLE_ID};
use harmonios_converter::toolkit::hap_repack::{
    fast_file_fingerprint, inspect_p7b_profile, read_package_version_code, vm_slot_hsp_modules,
};
use harmonios_converter::toolkit::is_ioscache_so_current;
use harmonios_installer_core::huawei_sign::{self, HuaweiEndpoints};
use harmonios_installer_core::native_sign::generate_keystore_and_csr;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

impl OhosInstallerEngine {
    /// Connect to local/wireless HarmonyOS `hdcd` (e.g. `127.0.0.1:37269` or `10.0.0.140:37269`)
    /// and probe device model, UDID, free space, and installed Harmonios modules.
    pub fn connect_device(&self, raw_addr: &str) -> Result<DeviceStatus, String> {
        let normalized = Self::normalize_local_hdc_addr(raw_addr);
        let addr = normalized.as_str();
        if addr.is_empty() {
            return Err("请输入无线调试地址，例如 127.0.0.1:端口号".into());
        }
        let conn_out = self.run_hdc(None, &["tconn", addr]).map_err(|e| {
            let msg = format!("连接无线调试 {addr} 失败: {e}");
            if let Ok(mut d) = self.device.lock() {
                d.connected = false;
                d.addr = addr.to_string();
                d.last_error = msg.clone();
            }
            msg
        })?;
        if conn_out.contains("[Fail]") {
            let msg = format!("连接无线调试 {addr} 失败: {}", conn_out.trim());
            if let Ok(mut d) = self.device.lock() {
                d.connected = false;
                d.addr = addr.to_string();
                d.last_error = msg.clone();
            }
            return Err(msg);
        }

        if let Ok(mut p) = self.persisted.lock() {
            p.hdc_addr = addr.to_string();
        }
        self.save_persisted();

        self.refresh_device_fast_connect(addr)
    }

    /// Run `param get`, `bm get -u`, `df -k /data`, and `bm dump` in a single
    /// `hdc shell` round-trip so connecting to local wireless debugging flips
    /// `connected = true` immediately instead of blocking on 8–10 serial calls.
    fn probe_device_core(
        &self,
        addr: &str,
        bundle: &str,
        expected_cache_mod: &str,
        expected_systm_mod: &str,
    ) -> Result<(String, String, u64, u32, bool, bool, bool, bool), String> {
        let script = format!(
            "echo '===HM_MODEL==='; param get const.product.model; \
             echo '===HM_UDID==='; bm get -u; \
             echo '===HM_DF==='; df -k /data; \
             echo '===HM_DUMP==='; bm dump -n '{bundle}'"
        );
        let out = self.run_hdc(Some(addr), &["shell", &script]).unwrap_or_default();
        let mut section = "";
        let mut model_raw = String::new();
        let mut udid_raw = String::new();
        let mut df_raw = String::new();
        let mut dump_raw = String::new();
        for line in out.lines() {
            match line.trim() {
                "===HM_MODEL===" => section = "model",
                "===HM_UDID===" => section = "udid",
                "===HM_DF===" => section = "df",
                "===HM_DUMP===" => section = "dump",
                _ => match section {
                    "model" => {
                        model_raw.push_str(line);
                        model_raw.push('\n');
                    }
                    "udid" => {
                        udid_raw.push_str(line);
                        udid_raw.push('\n');
                    }
                    "df" => {
                        df_raw.push_str(line);
                        df_raw.push('\n');
                    }
                    "dump" => {
                        dump_raw.push_str(line);
                        dump_raw.push('\n');
                    }
                    _ => {}
                },
            }
        }
        let model_lower = model_raw.to_ascii_lowercase();
        let model = if model_raw.contains("[E0")
            || model_raw.contains("[Fail]")
            || model_lower.contains("unauthorized")
            || model_lower.contains("not set")
        {
            String::new()
        } else {
            model_raw
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("")
                .to_string()
        };
        let udid = udid_raw
            .lines()
            .map(str::trim)
            .find(|l| l.len() >= 32 && l.chars().all(|c| c.is_ascii_hexdigit()))
            .unwrap_or("")
            .to_string();

        if model.is_empty() && udid.is_empty() {
            let msg = "已连上端口但未通过调试授权，请在手机弹出的「允许无线调试」窗口点允许后重试".to_string();
            if let Ok(mut d) = self.device.lock() {
                d.connected = false;
                d.addr = addr.to_string();
                d.model.clear();
                d.last_error = msg.clone();
            }
            return Err(msg);
        }

        let free_bytes = parse_df_k_avail(&df_raw).unwrap_or(0);
        let (version_code, has_launcher, has_runtime, has_ioscache, has_iossystm) =
            parse_bm_dump(&dump_raw, expected_cache_mod, expected_systm_mod);
        Ok((
            model,
            udid,
            free_bytes,
            version_code,
            has_launcher,
            has_runtime,
            has_ioscache,
            has_iossystm,
        ))
    }

    fn refresh_device_fast_connect(&self, addr: &str) -> Result<DeviceStatus, String> {
        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (expected_cache_mod, expected_systm_mod) = vm_slot_hsp_modules(&active_root);
        let (model, udid, free_bytes, version_code, has_launcher, has_runtime, has_ioscache, has_iossystm) =
            self.probe_device_core(addr, &bundle, &expected_cache_mod, &expected_systm_mod)?;

        let status = {
            let prev = self.device.lock().ok();
            DeviceStatus {
                connected: true,
                addr: addr.to_string(),
                model,
                udid,
                free_bytes,
                version_code,
                has_launcher,
                has_runtime,
                has_ioscache,
                has_iossystm,
                iossystm_prune_version: prev
                    .as_ref()
                    .map(|d| d.iossystm_prune_version.clone())
                    .unwrap_or_default(),
                jb_bootstrap_installed: prev.as_ref().map(|d| d.jb_bootstrap_installed).unwrap_or(false),
                installed_os_version: prev.as_ref().map(|d| d.installed_os_version.clone()).unwrap_or_default(),
                installed_os_build: prev.as_ref().map(|d| d.installed_os_build.clone()).unwrap_or_default(),
                installed_apps: prev.as_ref().map(|d| d.installed_apps.clone()).unwrap_or_default(),
                last_error: String::new(),
            }
        };
        if let Ok(mut d) = self.device.lock() {
            *d = status.clone();
        }
        if has_launcher {
            let addr_owned = addr.to_string();
            let _ = std::thread::Builder::new()
                .name("hm-dev-refresh".into())
                .spawn(move || {
                    if let Ok(engine) = OhosInstallerEngine::get() {
                        let _ = engine.refresh_device_details(&addr_owned, &bundle);
                    }
                });
        }
        Ok(status)
    }

    fn probe_iossystm_prune_version(&self, addr: &str, bundle: &str) -> String {
        let active_root = Self::device_root_path(&self.active_vm_root_rel());
        self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!("cat '{active_root}/System/Library/xpc/.launchd.pruned' 2>/dev/null"),
            ],
        )
        .ok()
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
    }

    fn refresh_device_details(&self, addr: &str, bundle: &str) {
        let installed_apps = self.discover_ios_root_apps(addr, bundle);
        let jb_bootstrap_installed = self.probe_device_jb_installed(addr, bundle);
        let (installed_os_version, installed_os_build) =
            self.probe_installed_ios_version(addr, bundle);
        let iossystm_prune_version = self.probe_iossystm_prune_version(addr, bundle);
        if let Some(rt) = self.probe_reduce_transparency(addr, bundle) {
            let mut changed = false;
            if let Ok(mut p) = self.persisted.lock() {
                if p.reduce_transparency != rt {
                    p.reduce_transparency = rt;
                    changed = true;
                }
            }
            if changed {
                self.save_persisted();
            }
        }
        if let Ok(mut d) = self.device.lock() {
            if d.connected && d.addr == addr {
                d.installed_apps = installed_apps;
                d.jb_bootstrap_installed = jb_bootstrap_installed;
                d.installed_os_version = installed_os_version;
                d.installed_os_build = installed_os_build;
                if !iossystm_prune_version.is_empty() {
                    d.iossystm_prune_version = iossystm_prune_version;
                }
            }
        }
    }

    pub fn refresh_device(&self, addr: &str) -> Result<DeviceStatus, String> {
        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (expected_cache_mod, expected_systm_mod) = vm_slot_hsp_modules(&active_root);
        let (model, udid, free_bytes, version_code, has_launcher, has_runtime, has_ioscache, has_iossystm) =
            self.probe_device_core(addr, &bundle, &expected_cache_mod, &expected_systm_mod)?;
        let installed_apps = if has_launcher {
            self.discover_ios_root_apps(addr, &bundle)
        } else {
            Vec::new()
        };
        let jb_bootstrap_installed = if has_launcher {
            self.probe_device_jb_installed(addr, &bundle)
        } else {
            false
        };
        let (installed_os_version, installed_os_build) = if has_launcher {
            self.probe_installed_ios_version(addr, &bundle)
        } else {
            (String::new(), String::new())
        };
        let iossystm_prune_version = if has_launcher {
            self.probe_iossystm_prune_version(addr, &bundle)
        } else {
            String::new()
        };
        if has_launcher {
            if let Some(rt) = self.probe_reduce_transparency(addr, &bundle) {
                let mut changed = false;
                if let Ok(mut p) = self.persisted.lock() {
                    if p.reduce_transparency != rt {
                        p.reduce_transparency = rt;
                        changed = true;
                    }
                }
                if changed {
                    self.save_persisted();
                }
            }
        }

        let status = DeviceStatus {
            connected: true,
            addr: addr.to_string(),
            model,
            udid,
            free_bytes,
            version_code,
            has_launcher,
            has_runtime,
            has_ioscache,
            has_iossystm,
            iossystm_prune_version,
            jb_bootstrap_installed,
            installed_os_version,
            installed_os_build,
            installed_apps,
            last_error: String::new(),
        };
        if let Ok(mut d) = self.device.lock() {
            *d = status.clone();
        }
        Ok(status)
    }

    pub(super) fn probe_installed_ios_version(&self, addr: &str, bundle: &str) -> (String, String) {
        let mut version = String::new();
        let mut build = String::new();
        let active_root = Self::device_root_path(&self.active_vm_root_rel());

        if let Ok(out) = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!("cat '{active_root}/System/Library/Caches/harmonios/identity' 2>/dev/null"),
            ],
        ) {
            for line in out.lines() {
                let line = line.trim();
                if let Some(v) = line.strip_prefix("os_version=") {
                    let v = v.trim();
                    if !v.is_empty() {
                        version = v.to_string();
                    }
                } else if let Some(b) = line.strip_prefix("os_build=") {
                    let b = b.trim();
                    if !b.is_empty() {
                        build = b.to_string();
                    }
                }
            }
        }

        if version.is_empty() || build.is_empty() {
            if let Ok(out) = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("cat '{active_root}/System/Library/CoreServices/SystemVersion.plist' 2>/dev/null"),
                ],
            ) {
                let mut key: Option<&str> = None;
                for line in out.lines() {
                    let t = line.trim();
                    if t == "<key>ProductVersion</key>" {
                        key = Some("ver");
                    } else if t == "<key>ProductBuildVersion</key>" {
                        key = Some("build");
                    } else if let Some(k) = key {
                        if let Some(rest) = t.strip_prefix("<string>") {
                            if let Some(val) = rest.strip_suffix("</string>") {
                                let val = val.trim();
                                if k == "ver" && version.is_empty() && !val.is_empty() {
                                    version = val.to_string();
                                } else if k == "build" && build.is_empty() && !val.is_empty() {
                                    build = val.to_string();
                                }
                            }
                        }
                        key = None;
                    }
                }
            }
        }

        (version, build)
    }

    /// Discover installed iOS apps live from `ios-root`:
    /// 1. Query `fun.oboard.harmonios`'s loopback IPC bridge (`127.0.0.1:48491`)
    ///    when Harmonios is running.
    /// 2. Fall back to reading `ios-root/private/var/containers/Bundle/Application`
    ///    (user apps) and `ios-root/Applications` (system apps) directly via
    ///    `hdc shell -b fun.oboard.harmonios` when Harmonios is not running.
    pub(super) fn discover_ios_root_apps(&self, addr: &str, bundle: &str) -> Vec<InstalledGuestItem> {
        let active_root_rel = self.active_vm_root_rel();
        let active_root_dev = Self::device_root_path(&active_root_rel);
        let icons_dir = self.local_icons_dir_for(&active_root_rel);
        let _ = fs::create_dir_all(&icons_dir);

        // Primary path: communicate directly with Harmonios main app over localhost IPC
        // only when inspecting the primary VM (secondary VMs scan their isolated root directly
        // so we never display another running VM's apps).
        if Self::is_primary_root_rel(&active_root_rel) {
            if let Some(apps) = crate::ios_root_apps::query_harmonios_bridge_apps(&icons_dir) {
                return apps;
            }
        }

        // Fallback path: scan the active VM's `ios-root` directly via `hdc shell -b`.
        let mut apps: Vec<InstalledGuestItem> = Vec::new();
        let mut seen = std::collections::HashSet::new();

        // 1. User apps: `<active_root>/private/var/containers/Bundle/Application/<UUID>/*.app`
        // Note: HarmonyOS sandbox toybox does not ship `tr`, so emit line-delimited
        // blocks and let `decode_base64_loose` strip whitespace directly in Rust.
        let user_script = format!(
            "sh -c '\
            BASE={active_root_dev}/private/var/containers/Bundle/Application; \
            for udir in \"$BASE\"/*; do \
              [ -d \"$udir\" ] || continue; \
              uuid=${{udir##*/}}; \
              for ap in \"$udir\"/*.app; do \
                [ -e \"$ap\" ] || continue; \
                aname=${{ap##*/}}; \
                [ \"$aname\" = \"HarmoniosHome.app\" ] && continue; \
                target=\"\"; real=\"$ap\"; \
                if [ -f \"$ap\" ]; then \
                  target=$(tail -n +2 \"$ap\" 2>/dev/null | head -n 1); \
                  case \"$target\" in /data/storage/el2/base/*) real=${{target#/}} ;; *) real=\"$target\" ;; esac; \
                fi; \
                plist=\"$real/Info.plist\"; \
                [ -f \"$plist\" ] || continue; \
                echo \"===HMUSER===\"; \
                echo \"$uuid\"; \
                echo \"$aname\"; \
                echo \"$target\"; \
                base64 \"$plist\" 2>/dev/null; \
                echo \"===HMEND===\"; \
              done; \
            done'"
        );
        if let Ok(out) = self.run_hdc(Some(addr), &["shell", "-b", bundle, &user_script]) {
            let mut lines = out.lines();
            while let Some(line) = lines.next() {
                if line.trim() != "===HMUSER===" {
                    continue;
                }
                let uuid = lines.next().unwrap_or("").trim();
                let app_name = lines.next().unwrap_or("").trim();
                let target = lines.next().unwrap_or("").trim();
                let mut b64 = String::new();
                for bl in lines.by_ref() {
                    if bl.trim() == "===HMEND===" {
                        break;
                    }
                    b64.push_str(bl.trim());
                }
                if uuid.is_empty() || app_name.is_empty() || b64.is_empty() {
                    continue;
                }
                let plist_bytes = decode_base64_loose(&b64);
                let module_name = crate::ios_root_apps::extract_guest_module_from_host_path(target)
                    .unwrap_or_default();
                let guest_path =
                    format!("/private/var/containers/Bundle/Application/{uuid}/{app_name}");
                if let Some(app) = crate::ios_root_apps::parse_plist_app(
                    &plist_bytes,
                    app_name,
                    guest_path,
                    "user",
                    uuid.to_string(),
                    module_name,
                ) {
                    if seen.insert(app.bundle_id.clone()) {
                        apps.push(app);
                    }
                }
            }
        }

        // 2. System apps: `<active_root>/Applications/*.app`
        let sys_script = format!(
            "sh -c 'cd {active_root_dev} && tar -cf - Applications/*.app/Info.plist 2>/dev/null | base64'"
        );
        if let Ok(b64) = self.run_hdc(Some(addr), &["shell", "-b", bundle, &sys_script]) {
            let tar_bytes = decode_base64_loose(&b64);
            for (rel_path, plist_bytes) in crate::ios_root_apps::iter_ustar_entries(&tar_bytes) {
                let trimmed = rel_path.trim_start_matches("./");
                let mut parts = trimmed.split('/');
                if parts.next() != Some("Applications") {
                    continue;
                }
                let Some(app_name) = parts.next() else {
                    continue;
                };
                if !app_name.ends_with(".app") || app_name == "HarmoniosHome.app" {
                    continue;
                }
                let guest_path = format!("/Applications/{app_name}");
                if let Some(app) = crate::ios_root_apps::parse_plist_app(
                    &plist_bytes,
                    app_name,
                    guest_path,
                    "system",
                    String::new(),
                    String::new(),
                ) {
                    if seen.insert(app.bundle_id.clone()) {
                        apps.push(app);
                    }
                }
            }
        }

        self.sync_installed_app_icons(addr, bundle, &mut apps);
        apps.sort_by(|a, b| {
            let cat_ord = (a.category != "user").cmp(&(b.category != "user"));
            cat_ord
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
                .then_with(|| a.bundle_id.cmp(&b.bundle_id))
        });
        apps
    }

    pub(super) fn sync_installed_app_icons(
        &self,
        addr: &str,
        bundle: &str,
        apps: &mut [InstalledGuestItem],
    ) {
        if apps.is_empty() {
            return;
        }
        let icons_dir = self.files_dir.join("guest-icons");
        let _ = fs::create_dir_all(&icons_dir);
        let mut need_remote = false;
        for app in apps.iter_mut() {
            let by_bid = icons_dir.join(crate::ios_root_apps::sanitize_icon_filename(&app.bundle_id));
            if let Ok(existing) = fs::read(&by_bid) {
                if crate::ios_root_apps::is_valid_standard_png(&existing) {
                    app.icon_path = by_bid.to_string_lossy().into_owned();
                    continue;
                }
                if let Some(norm) = harmonios_converter::unpacker::normalize_png_bytes_if_cgbi(&existing) {
                    if crate::ios_root_apps::is_valid_standard_png(&norm) && fs::write(&by_bid, &norm).is_ok() {
                        app.icon_path = by_bid.to_string_lossy().into_owned();
                        continue;
                    }
                }
                let _ = fs::remove_file(&by_bid);
            }
            if !app.module_name.is_empty() {
                let by_mod = icons_dir.join(format!("{}.png", app.module_name));
                if let Ok(existing) = fs::read(&by_mod) {
                    if crate::ios_root_apps::is_valid_standard_png(&existing) {
                        app.icon_path = by_mod.to_string_lossy().into_owned();
                        continue;
                    }
                }
            }
            need_remote = true;
        }
        if !need_remote {
            return;
        }
        // 1. Check Harmonios's shared icon cache (`files/guest-icons/<bundleId>.png`) first.
        for remote_dir in [
            "data/storage/el2/base/files/guest-icons",
            "data/storage/el2/base/haps/harmonios/files/guest-icons",
        ] {
            let listing = match self.run_hdc(
                Some(addr),
                &["shell", "-b", bundle, &format!("ls {remote_dir} 2>/dev/null")],
            ) {
                Ok(out) => out,
                Err(_) => continue,
            };
            let remote_files: Vec<&str> = listing
                .split_whitespace()
                .filter(|f| f.ends_with(".png"))
                .collect();
            if remote_files.is_empty() {
                continue;
            }
            for app in apps.iter_mut() {
                if !app.icon_path.is_empty() {
                    continue;
                }
                let bid_fname = crate::ios_root_apps::sanitize_icon_filename(&app.bundle_id);
                let mod_prefix = if app.module_name.is_empty() {
                    String::new()
                } else {
                    format!("{}_", app.module_name)
                };
                let matched = remote_files
                    .iter()
                    .find(|&&f| f == bid_fname)
                    .or_else(|| {
                        if mod_prefix.is_empty() {
                            None
                        } else {
                            remote_files.iter().find(|f| f.starts_with(&mod_prefix))
                        }
                    });
                if let Some(&fname) = matched {
                    let remote = format!("{remote_dir}/{fname}");
                    let local = icons_dir.join(&bid_fname);
                    if let Ok(b64) = self.run_hdc(
                        Some(addr),
                        &["shell", "-b", bundle, &format!("base64 {remote}")],
                    ) {
                        let raw = decode_base64_loose(&b64);
                        if let Some(norm) =
                            harmonios_converter::unpacker::normalize_png_bytes_if_cgbi(&raw)
                        {
                            if crate::ios_root_apps::is_valid_standard_png(&norm)
                                && fs::write(&local, &norm).is_ok()
                            {
                                app.icon_path = local.to_string_lossy().into_owned();
                            }
                        }
                    }
                }
            }
        }

        // 2. Batch-extract and CgBI-decode icons directly from `ios-root/Applications/*.app`
        //    for any system app that isn't cached yet (one fast `tar | base64` round-trip).
        let missing_sys_dirs: Vec<String> = apps
            .iter()
            .filter(|a| a.icon_path.is_empty() && a.app_path.starts_with("/Applications/"))
            .filter_map(|a| {
                let rel = a.app_path.trim_start_matches('/');
                if rel.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+')
                }) {
                    Some(rel.to_string())
                } else {
                    None
                }
            })
            .collect();
        if !missing_sys_dirs.is_empty() {
            // Pick the highest-priority icon PNG per `Applications/<App>.app`, batched
            // in chunks of 20 so the shell line stays compact and fast.
            let mut best_by_app: std::collections::HashMap<String, (i32, Vec<u8>)> =
                std::collections::HashMap::new();
            for chunk in missing_sys_dirs.chunks(20) {
                let globs = chunk
                    .iter()
                    .map(|rel| format!("{rel}/*.png"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let script = format!(
                    "sh -c 'cd data/storage/el2/base/files/ios-root && tar -cf - {globs} 2>/dev/null | base64'"
                );
                if let Ok(b64) = self.run_hdc(Some(addr), &["shell", "-b", bundle, &script]) {
                    let tar_bytes = decode_base64_loose(&b64);
                    for (rel_path, raw) in crate::ios_root_apps::iter_ustar_entries(&tar_bytes) {
                        let trimmed = rel_path.trim_start_matches("./");
                        let Some((app_dir, fname)) = trimmed.rsplit_once('/') else {
                            continue;
                        };
                        let sc = crate::ios_root_apps::score_icon_filename(fname);
                        if sc < 0 {
                            continue;
                        }
                        let replace = best_by_app
                            .get(app_dir)
                            .map(|(old_sc, _)| sc > *old_sc)
                            .unwrap_or(true);
                        if replace {
                            best_by_app.insert(app_dir.to_string(), (sc, raw));
                        }
                    }
                }
            }
            for app in apps.iter_mut() {
                if !app.icon_path.is_empty() || !app.app_path.starts_with("/Applications/") {
                    continue;
                }
                let key = app.app_path.trim_start_matches('/');
                if let Some((_, raw)) = best_by_app.get(key) {
                    if let Some(norm) =
                        harmonios_converter::unpacker::normalize_png_bytes_if_cgbi(raw)
                    {
                        if crate::ios_root_apps::is_valid_standard_png(&norm) {
                            let local = icons_dir
                                .join(crate::ios_root_apps::sanitize_icon_filename(&app.bundle_id));
                            if fs::write(&local, &norm).is_ok() {
                                app.icon_path = local.to_string_lossy().into_owned();
                            }
                        }
                    }
                }
            }
        }

        // 3. Extract and CgBI-decode icons directly from user app bundles inside `ios-root`
        //    (resolving HMHOSTLINK virtual host-binds) for any remaining user apps.
        let need_user = apps
            .iter()
            .any(|a| a.icon_path.is_empty() && a.category == "user" && !a.container_uuid.is_empty());
        if need_user {
            let user_icon_script = concat!(
                "sh -c '",
                "BASE=data/storage/el2/base/files/ios-root/private/var/containers/Bundle/Application; ",
                "for udir in \"$BASE\"/*; do ",
                "  [ -d \"$udir\" ] || continue; ",
                "  uuid=${udir##*/}; ",
                "  for ap in \"$udir\"/*.app; do ",
                "    [ -e \"$ap\" ] || continue; ",
                "    real=\"$ap\"; ",
                "    if [ -f \"$ap\" ]; then ",
                "      target=$(tail -n +2 \"$ap\" 2>/dev/null | head -n 1); ",
                "      case \"$target\" in /data/storage/el2/base/*) real=${target#/} ;; *) real=\"$target\" ;; esac; ",
                "    fi; ",
                "    for p in \"$real\"/*.png; do ",
                "      [ -f \"$p\" ] || continue; ",
                "      fname=${p##*/}; ",
                "      echo \"===HMUICON===\"; ",
                "      echo \"$uuid\"; ",
                "      echo \"$fname\"; ",
                "      base64 \"$p\" 2>/dev/null; ",
                "      echo \"===HMEND===\"; ",
                "    done; ",
                "  done; ",
                "done'"
            );
            if let Ok(out) = self.run_hdc(Some(addr), &["shell", "-b", bundle, user_icon_script]) {
                let mut best_by_uuid: std::collections::HashMap<String, (i32, Vec<u8>)> =
                    std::collections::HashMap::new();
                let mut lines = out.lines();
                while let Some(line) = lines.next() {
                    if line.trim() != "===HMUICON===" {
                        continue;
                    }
                    let uuid = lines.next().unwrap_or("").trim().to_string();
                    let fname = lines.next().unwrap_or("").trim().to_string();
                    let mut b64 = String::new();
                    for bl in lines.by_ref() {
                        if bl.trim() == "===HMEND===" {
                            break;
                        }
                        b64.push_str(bl.trim());
                    }
                    let sc = crate::ios_root_apps::score_icon_filename(&fname);
                    if sc < 0 || uuid.is_empty() || b64.is_empty() {
                        continue;
                    }
                    let replace = best_by_uuid
                        .get(&uuid)
                        .map(|(old_sc, _)| sc > *old_sc)
                        .unwrap_or(true);
                    if replace {
                        best_by_uuid.insert(uuid, (sc, decode_base64_loose(&b64)));
                    }
                }
                for app in apps.iter_mut() {
                    if !app.icon_path.is_empty() || app.container_uuid.is_empty() {
                        continue;
                    }
                    if let Some((_, raw)) = best_by_uuid.get(&app.container_uuid) {
                        if let Some(norm) =
                            harmonios_converter::unpacker::normalize_png_bytes_if_cgbi(raw)
                        {
                            if crate::ios_root_apps::is_valid_standard_png(&norm) {
                                let local = icons_dir
                                    .join(crate::ios_root_apps::sanitize_icon_filename(&app.bundle_id));
                                if fs::write(&local, &norm).is_ok() {
                                    app.icon_path = local.to_string_lossy().into_owned();
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn bundled_version_code_from_disk(&self) -> u32 {
        let tmpl_runtime = self.templates_dir.join("hmruntime-unsigned.hsp");
        let tmpl_entry = self.templates_dir.join("harmonios-unsigned.hap");
        read_package_version_code(&tmpl_runtime)
            .ok()
            .filter(|&v| v > 0)
            .or_else(|| {
                read_package_version_code(&tmpl_entry)
                    .ok()
                    .filter(|&v| v > 0)
            })
            .unwrap_or(DEFAULT_VERSION_CODE)
    }

    /// Recompute filesystem-backed status (signing profile, Huawei auth cache,
    /// sysroot readiness, template readiness, bundled versionCode) off the hot
    /// snapshot path so `get_snapshot()` never performs disk I/O or hashing.
    pub fn refresh_disk_status(&self) {
        let (signing_ready, signing_summary) = match self.signing_material() {
            Ok(m) => {
                let detail = inspect_p7b_profile(Path::new(&m.profile_file), None)
                    .map(|p| format!("{} · {}", p.bundle_name, p.profile_type))
                    .unwrap_or_else(|_| "证书与 Profile 已就绪".into());
                (true, detail)
            }
            Err(e) => (false, e),
        };
        let huawei_auth = huawei_sign::auth_status_from_cache(&self.token_cache_path());
        let sysroot = self.sysroot_dir();
        let ioscache_so_ready = is_ioscache_so_current(&sysroot);
        let templates_ready = self.templates_dir.join("harmonios-unsigned.hap").is_file()
            && self.templates_dir.join("hmruntime-unsigned.hsp").is_file()
            && self.templates_dir.join("guest-shell-unsigned.hap").is_file()
            && self.templates_dir.join("ioscache-shell-unsigned.hsp").is_file();
        let bundled_version_code = self.bundled_version_code_from_disk();

        if let Ok(mut cached) = self.disk_status.lock() {
            *cached = CachedDiskStatus {
                signing_ready,
                signing_summary,
                huawei_auth,
                ioscache_so_ready,
                templates_ready,
                bundled_version_code,
            };
        }
    }

    pub fn get_snapshot(&self) -> InstallerSnapshot {
        let mut device = self.device.lock().map(|d| d.clone()).unwrap_or_default();
        let persisted_vcode = self
            .persisted
            .lock()
            .ok()
            .map(|p| p.installed_runtime_version_code)
            .unwrap_or(0);
        let effective_device_vcode = if !device.has_launcher && !device.has_runtime {
            0
        } else {
            device.version_code.max(persisted_vcode)
        };
        device.version_code = effective_device_vcode;
        let target_bundle = self.target_bundle();
        let cached = self
            .disk_status
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        let pending_auth_url = self
            .pending_auth_url
            .lock()
            .map(|u| u.clone())
            .unwrap_or_default();

        let runtime_update_available = cached.templates_ready
            && device.has_launcher
            && device.has_runtime
            && device.has_ioscache
            && device.version_code > 0
            && cached.bundled_version_code > device.version_code;
        let expected_iossystm_version =
            harmonios_converter::toolkit::ios_system_prep::LAUNCHD_PRUNE_VERSION
                .trim()
                .to_string();
        let iossystm_update_available = device.has_launcher
            && device.has_iossystm
            && !device.iossystm_prune_version.is_empty()
            && device.iossystm_prune_version != expected_iossystm_version;

        let job = self
            .job
            .lock()
            .map(|j| JobStatus {
                running: j.running,
                kind: j.kind.clone(),
                stage: j.stage.clone(),
                progress: j.progress,
                done: j.done,
                ok: j.ok,
                cancelled: j.cancelled,
                error: j.error.clone(),
                logs: j.logs.iter().cloned().collect(),
            })
            .unwrap_or_default();

        let (
            persisted_sileo,
            persisted_tweaks,
            wallpaper_enabled,
            widgets_enabled,
            device_model,
            render_scale,
            assistive_touch_enabled,
            reduce_transparency,
            custom_resolution_enabled,
            custom_width,
            custom_height,
        ) = self
            .persisted
            .lock()
            .ok()
            .map(|p| {
                (
                    p.sileo_enabled,
                    p.tweaks_enabled,
                    p.wallpaper_enabled,
                    p.widgets_enabled,
                    p.device_model.clone(),
                    normalize_render_scale(p.render_scale),
                    p.assistive_touch_enabled,
                    p.reduce_transparency,
                    p.custom_resolution_enabled,
                    normalize_custom_dimension(p.custom_width),
                    normalize_custom_dimension(p.custom_height),
                )
            })
            .unwrap_or((
                false,
                false,
                false,
                false,
                String::new(),
                default_render_scale(),
                true,
                false,
                false,
                0,
                0,
            ));
        let dl_dir = jailbreak::downloads_dir(&self.files_dir);
        let dl_ready = jailbreak::downloads_ready(&dl_dir);
        let local_sileo_deb_ready = jailbreak::local_sileo_deb_path(&dl_dir).is_some();
        let sileo_there = device.jb_bootstrap_installed || dl_ready;
        let sileo_enabled = sileo_there && persisted_sileo;
        let tweaks_enabled = sileo_enabled && persisted_tweaks;
        let sileo_app_installed = device
            .installed_apps
            .iter()
            .any(|a| a.bundle_id == SILEO_BUNDLE_ID);
        let jailbreak = JailbreakStatus {
            sileo_enabled,
            tweaks_enabled,
            bootstrap_installed: device.jb_bootstrap_installed,
            downloads_ready: dl_ready,
            sileo_app_installed,
            local_sileo_deb_ready,
        };

        InstallerSnapshot {
            initialized: true,
            target_bundle,
            device,
            signing_ready: cached.signing_ready,
            signing_summary: cached.signing_summary,
            huawei_auth: cached.huawei_auth,
            pending_auth_url,
            ioscache_so_ready: cached.ioscache_so_ready,
            templates_ready: cached.templates_ready,
            bundled_version_code: cached.bundled_version_code,
            runtime_update_available,
            iossystm_update_available,
            expected_iossystm_version,
            jailbreak,
            features: SimFeatureFlags {
                wallpaper_enabled,
                widgets_enabled,
                device_model,
                render_scale,
                assistive_touch_enabled,
                reduce_transparency,
                custom_resolution_enabled,
                custom_width,
                custom_height,
            },
            job,
        }
    }

    pub(super) fn bundled_runtime_info(&self) -> (u32, String) {
        let tmpl_runtime = self.templates_dir.join("hmruntime-unsigned.hsp");
        let tmpl_entry = self.templates_dir.join("harmonios-unsigned.hap");
        let vc = self.bundled_version_code_from_disk();
        let fp_entry = fast_file_fingerprint(&tmpl_entry).unwrap_or_default();
        let fp_runtime = fast_file_fingerprint(&tmpl_runtime).unwrap_or_default();
        if fp_entry.is_empty() && fp_runtime.is_empty() {
            (vc, String::new())
        } else {
            (vc, format!("{vc}:{fp_entry}:{fp_runtime}"))
        }
    }

    pub fn start_huawei_auto_sign(self: &Arc<Self>) -> Result<(), String> {
        let dev = self.device.lock().map_err(|e| e.to_string())?.clone();
        if !dev.connected || dev.udid.is_empty() {
            return Err("请先连接本机无线调试以获取设备 UDID".into());
        }
        self.begin_job("huawei-sign", "正在启动华为开发者自动签名...")?;
        self.huawei_cancel.store(false, Ordering::SeqCst);

        let engine = Arc::clone(self);
        std::thread::spawn(move || {
            let res = engine.run_huawei_auto_sign_inner(&dev.udid, &dev.model);
            if let Ok(mut u) = engine.pending_auth_url.lock() {
                u.clear();
            }
            engine.refresh_disk_status();
            engine.finish_job(res);
        });
        Ok(())
    }

    pub fn cancel_huawei_auth(&self) {
        self.huawei_cancel.store(true, Ordering::SeqCst);
        if let Ok(mut u) = self.pending_auth_url.lock() {
            u.clear();
        }
    }

    pub(super) fn run_huawei_auto_sign_inner(&self, udid: &str, _model: &str) -> Result<String, String> {
        let signing_dir = self.signing_dir();
        fs::create_dir_all(&signing_dir).map_err(|e| e.to_string())?;
        let bundle = self.target_bundle();
        let endpoints = HuaweiEndpoints::production();

        let p12_path = signing_dir.join("harmonios_debug.p12");
        let csr_path = signing_dir.join("harmonios_debug.csr");
        let key_alias = "debugKey";
        let key_pwd = "harmonios123456";
        let subject = "C=CN,O=Harmonios,OU=Debug,CN=Harmonios On-Device Debug";

        let pending_url = &self.pending_auth_url;
        let p12_for_csr = p12_path.clone();
        let csr_for_csr = csr_path.clone();
        let res = huawei_sign::execute_huawei_auto_sign(
            &endpoints,
            &signing_dir,
            udid,
            &bundle,
            false,
            Duration::from_secs(600),
            &self.huawei_cancel,
            |url| {
                if let Ok(mut guard) = pending_url.lock() {
                    *guard = url.to_string();
                }
                self.push_log(format!("请在打开的华为账号页面完成登录授权: {url}"));
                Ok(())
            },
            || {
                generate_keystore_and_csr(&p12_for_csr, &csr_for_csr, key_alias, key_pwd, subject)?;
                fs::read_to_string(&csr_for_csr).map_err(|e| format!("读取 CSR 失败: {e}"))
            },
            |msg, pct| {
                self.set_progress(pct, msg);
            },
        )?;

        {
            let mut p = self.persisted.lock().map_err(|e| e.to_string())?;
            p.keystore_file = p12_path.to_string_lossy().to_string();
            p.keystore_pwd = key_pwd.to_string();
            p.key_alias = key_alias.to_string();
            p.key_pwd = key_pwd.to_string();
            p.app_cert_file = res.cer_path.to_string_lossy().to_string();
            p.profile_file = res.p7b_path.to_string_lossy().to_string();
            p.sign_alg = "SHA256withECDSA".to_string();
        }
        self.save_persisted();
        Ok(format!("华为账号自动签名完成 ({})", res.user_name))
    }
}
