//! On-device HarmonyOS Installer engine (pure Rust).
//!
//! Combines:
//! - `muka-hdc` (TCP-only embedded HDC client for local wireless debugging)
//! - `harmonios-converter` (IPSW import, AOT ELF generation, zero-hvigor HAP/HSP repacking)
//! - `hapsigner` (`native_sign.rs`) + Huawei AGC OAuth auto-signing (`huawei_sign.rs`)
//!
//! All long-running operations run on background worker threads and publish live
//! progress/log snapshots via JSON so ArkTS UI never blocks.

use harmonios_installer_core::huawei_sign::{self, HuaweiAuthStatus, HuaweiEndpoints};
use harmonios_installer_core::native_sign::{generate_keystore_and_csr, sign_hap_native};
use harmonios_converter::toolkit::apps::factory_reset_sandbox_script;
use harmonios_converter::toolkit::hap_repack::{
    discover_ioscache_ext_parts, fast_file_fingerprint, inspect_p7b_profile,
    read_guest_hap_identity, read_package_version_code, repack_base_hap_or_hsp,
    repack_base_hap_with_label, repack_guest_hap, repack_ioscache_ext_hsp_for_module,
    repack_ioscache_hsp_for_module, repack_ioscache_hsp_with_boot, vm_slot_cache_ext_module,
    vm_slot_hsp_modules, SigningMaterial,
};
use harmonios_converter::toolkit::ipsw_fs::SYSTEM_APP_CATALOG;
use harmonios_converter::toolkit::ios_system_prep::{
    build_iossystm_only_from_ipsw_streaming_for_module,
    build_rootfs_only_from_ipsw_streaming_for_module,
    build_unified_environment_from_ipsw_streaming_for_module,
    extract_incremental_rootfs_from_ipsw,
    extract_selected_rootfs_from_ipsw_streaming, normalize_selected_rootfs_prefixes,
    sync_directory_sharded_tars, RootfsBrowser, RootfsTreeEntry, ROOTFS_EXTRACT_STAMP_REL,
    ROOTFS_EXTRACT_VERSION,
};
use harmonios_converter::toolkit::{
    is_ioscache_so_current, rebuild_ioscache_from_ipsw, IOSCACHE_STAMP_NAME,
};
use harmonios_converter::toolkit::macho::build_iosboot_so;
use harmonios_converter::toolkit::{set_cancel_flag, set_progress_hook, CANCELLED_ERR};
use crate::jailbreak::{self, JailbreakBootConfig, JailbreakStatus, SILEO_BUNDLE_ID};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DEFAULT_TARGET_BUNDLE: &str = "fun.oboard.harmonios";
const DEFAULT_VERSION_CODE: u32 = 1000041;
const MAX_LOGS: usize = 300;

fn default_render_scale() -> f32 {
    0.67
}

fn normalize_render_scale(scale: f32) -> f32 {
    if !scale.is_finite() || scale <= 0.0 {
        default_render_scale()
    } else {
        scale.clamp(0.40, 1.0)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedState {
    pub hdc_addr: String,
    pub target_bundle: String,
    pub keystore_file: String,
    pub keystore_pwd: String,
    pub key_alias: String,
    pub key_pwd: String,
    pub app_cert_file: String,
    pub profile_file: String,
    pub sign_alg: String,
    #[serde(default)]
    pub installed_runtime_fingerprint: String,
    #[serde(default)]
    pub installed_runtime_version_code: u32,
    #[serde(default)]
    pub sileo_enabled: bool,
    #[serde(default)]
    pub tweaks_enabled: bool,
    #[serde(default)]
    pub wallpaper_enabled: bool,
    #[serde(default)]
    pub widgets_enabled: bool,
    #[serde(default)]
    pub device_model: String,
    #[serde(default = "default_render_scale")]
    pub render_scale: f32,
    #[serde(default = "default_assistive_touch_enabled")]
    pub assistive_touch_enabled: bool,
    #[serde(default)]
    pub reduce_transparency: bool,
    #[serde(default)]
    pub active_vm_root_rel: String,
    #[serde(default)]
    pub active_vm_os_type: String,
}

fn default_assistive_touch_enabled() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SimFeatureFlags {
    #[serde(default)]
    pub wallpaper_enabled: bool,
    #[serde(default)]
    pub widgets_enabled: bool,
    #[serde(default)]
    pub device_model: String,
    #[serde(default = "default_render_scale")]
    pub render_scale: f32,
    #[serde(default = "default_assistive_touch_enabled")]
    pub assistive_touch_enabled: bool,
    #[serde(default)]
    pub reduce_transparency: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledGuestItem {
    pub name: String,
    pub bundle_id: String,
    pub module_name: String,
    pub ability_name: String,
    pub version: String,
    #[serde(default)]
    pub icon_path: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub app_path: String,
    #[serde(default)]
    pub container_uuid: String,
    #[serde(default)]
    pub removable: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub connected: bool,
    pub addr: String,
    pub model: String,
    pub udid: String,
    pub free_bytes: u64,
    pub version_code: u32,
    pub has_launcher: bool,
    pub has_runtime: bool,
    pub has_ioscache: bool,
    #[serde(default)]
    pub has_iossystm: bool,
    #[serde(default)]
    pub jb_bootstrap_installed: bool,
    #[serde(default)]
    pub installed_os_version: String,
    #[serde(default)]
    pub installed_os_build: String,
    pub installed_apps: Vec<InstalledGuestItem>,
    pub last_error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobStatus {
    pub running: bool,
    pub kind: String,
    pub stage: String,
    pub progress: u8,
    pub done: bool,
    pub ok: bool,
    #[serde(default)]
    pub cancelled: bool,
    pub error: String,
    pub logs: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallerSnapshot {
    pub initialized: bool,
    pub target_bundle: String,
    pub device: DeviceStatus,
    pub signing_ready: bool,
    pub signing_summary: String,
    pub huawei_auth: HuaweiAuthStatus,
    pub pending_auth_url: String,
    pub ioscache_so_ready: bool,
    pub templates_ready: bool,
    pub bundled_version_code: u32,
    pub runtime_update_available: bool,
    pub jailbreak: JailbreakStatus,
    pub features: SimFeatureFlags,
    pub job: JobStatus,
}

#[derive(Default)]
struct JobInner {
    running: bool,
    kind: String,
    stage: String,
    progress: u8,
    done: bool,
    ok: bool,
    cancelled: bool,
    error: String,
    logs: VecDeque<String>,
    cli_job_id: String,
    bundle_id: String,
    app_name: String,
    module_name: String,
    ability_name: String,
}

#[derive(Clone, Debug)]
struct CachedDiskStatus {
    signing_ready: bool,
    signing_summary: String,
    huawei_auth: HuaweiAuthStatus,
    ioscache_so_ready: bool,
    templates_ready: bool,
    bundled_version_code: u32,
}

impl Default for CachedDiskStatus {
    fn default() -> Self {
        Self {
            signing_ready: false,
            signing_summary: String::new(),
            huawei_auth: HuaweiAuthStatus::logged_out(),
            ioscache_so_ready: false,
            templates_ready: false,
            bundled_version_code: DEFAULT_VERSION_CODE,
        }
    }
}

struct CachedRootfsBrowser {
    key: String,
    browser: RootfsBrowser,
}

pub struct OhosInstallerEngine {
    files_dir: PathBuf,
    templates_dir: PathBuf,
    persisted: Mutex<PersistedState>,
    device: Mutex<DeviceStatus>,
    disk_status: Mutex<CachedDiskStatus>,
    job: Mutex<JobInner>,
    pending_auth_url: Mutex<String>,
    hdc_reconnect_lock: Mutex<()>,
    rootfs_browser: Mutex<Option<CachedRootfsBrowser>>,
    huawei_cancel: Arc<AtomicBool>,
    job_cancel: Arc<AtomicBool>,
}

static ENGINE: OnceLock<Arc<OhosInstallerEngine>> = OnceLock::new();

impl OhosInstallerEngine {
    pub fn init(files_dir: PathBuf, templates_dir: PathBuf) -> Result<Arc<Self>, String> {
        fs::create_dir_all(&files_dir).map_err(|e| format!("create files_dir failed: {e}"))?;
        // HarmonyOS app sandbox cannot write to `/tmp`; point `std::env::temp_dir()`
        // at a writable sandbox directory so `.deb` / `.ipa` extractors work cleanly.
        let tmp_dir = files_dir.join("tmp");
        let _ = fs::create_dir_all(&tmp_dir);
        std::env::set_var("TMPDIR", &tmp_dir);
        let key_dir = files_dir.join(".harmony");
        fs::create_dir_all(&key_dir).ok();
        // Pre-configure embedded HDC key directory inside app sandbox
        let _ = muka_hdc::EmbeddedHdc::global(Some(key_dir));

        let state_path = files_dir.join("installer-state.json");
        let mut persisted: PersistedState = fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if persisted.target_bundle.trim().is_empty() {
            persisted.target_bundle = DEFAULT_TARGET_BUNDLE.to_string();
        }
        if persisted.sign_alg.trim().is_empty() {
            persisted.sign_alg = "SHA256withECDSA".to_string();
        }
        if persisted.key_alias.trim().is_empty() {
            persisted.key_alias = "debugKey".to_string();
        }

        let initial_addr = persisted.hdc_addr.clone();
        let engine = Arc::new(Self {
            files_dir,
            templates_dir,
            persisted: Mutex::new(persisted),
            device: Mutex::new(DeviceStatus {
                addr: initial_addr,
                ..Default::default()
            }),
            disk_status: Mutex::new(CachedDiskStatus::default()),
            job: Mutex::new(JobInner::default()),
            pending_auth_url: Mutex::new(String::new()),
            hdc_reconnect_lock: Mutex::new(()),
            rootfs_browser: Mutex::new(None),
            huawei_cancel: Arc::new(AtomicBool::new(false)),
            job_cancel: Arc::new(AtomicBool::new(false)),
        });
        let _ = ENGINE.set(engine.clone());
        let active = ENGINE.get().cloned().unwrap_or(engine);
        active.refresh_disk_status();
        Ok(active)
    }

    pub fn get() -> Result<Arc<Self>, String> {
        ENGINE
            .get()
            .cloned()
            .ok_or_else(|| "Installer engine not initialized".to_string())
    }

    fn state_path(&self) -> PathBuf {
        self.files_dir.join("installer-state.json")
    }

    fn token_cache_path(&self) -> PathBuf {
        self.signing_dir().join("huawei-auth.json")
    }

    fn signing_dir(&self) -> PathBuf {
        self.files_dir.join("signing")
    }

    fn sysroot_dir(&self) -> PathBuf {
        self.local_sysroot_dir_for(&self.active_vm_root_rel())
    }

    fn active_vm_root_rel(&self) -> String {
        let raw = self
            .persisted
            .lock()
            .map(|p| p.active_vm_root_rel.clone())
            .unwrap_or_default();
        Self::normalize_vm_root_rel(&raw)
    }

    fn active_vm_os_type(&self) -> String {
        let raw = self
            .persisted
            .lock()
            .map(|p| p.active_vm_os_type.clone())
            .unwrap_or_default();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            "ios".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn normalize_vm_root_rel(raw: &str) -> String {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() || trimmed == "ios-root" || trimmed.contains("..") {
            "ios-root".to_string()
        } else {
            trimmed.to_string()
        }
    }

    fn is_primary_root_rel(root_rel: &str) -> bool {
        Self::normalize_vm_root_rel(root_rel) == "ios-root"
    }

    fn device_root_path(root_rel: &str) -> String {
        let norm = Self::normalize_vm_root_rel(root_rel);
        format!("data/storage/el2/base/files/{norm}")
    }

    fn device_sysroot_path(root_rel: &str) -> String {
        let norm = Self::normalize_vm_root_rel(root_rel);
        if norm == "ios-root" {
            "data/storage/el2/base/files/sysroot".to_string()
        } else {
            let (cache_mod, _) = vm_slot_hsp_modules(&norm);
            format!("data/storage/el2/base/files/sysroot-{cache_mod}")
        }
    }

    fn device_icons_path(root_rel: &str) -> String {
        let norm = Self::normalize_vm_root_rel(root_rel);
        if norm == "ios-root" {
            "data/storage/el2/base/files/guest-icons".to_string()
        } else {
            let (cache_mod, _) = vm_slot_hsp_modules(&norm);
            format!("data/storage/el2/base/files/guest-icons-{cache_mod}")
        }
    }

    fn local_sysroot_dir_for(&self, root_rel: &str) -> PathBuf {
        let norm = Self::normalize_vm_root_rel(root_rel);
        if norm == "ios-root" {
            self.files_dir.join("sysroot")
        } else {
            let safe_key = norm.replace('/', "_");
            let dir = self.work_dir().join("vm_sysroot").join(safe_key);
            let _ = fs::create_dir_all(&dir);
            dir
        }
    }

    fn local_icons_dir_for(&self, root_rel: &str) -> PathBuf {
        let norm = Self::normalize_vm_root_rel(root_rel);
        if norm == "ios-root" {
            self.files_dir.join("guest-icons")
        } else {
            let safe_key = norm.replace('/', "_");
            self.files_dir.join("vm-guest-icons").join(safe_key)
        }
    }

    pub fn set_active_vm(&self, root_rel: String, os_type: String) -> Result<DeviceStatus, String> {
        let norm_root = Self::normalize_vm_root_rel(&root_rel);
        let norm_os = if os_type.trim().is_empty() {
            "ios".to_string()
        } else {
            os_type.trim().to_string()
        };
        let changed = if let Ok(mut p) = self.persisted.lock() {
            let prev_root = Self::normalize_vm_root_rel(&p.active_vm_root_rel);
            let prev_os = if p.active_vm_os_type.trim().is_empty() {
                "ios".to_string()
            } else {
                p.active_vm_os_type.trim().to_string()
            };
            let is_changed = prev_root != norm_root || prev_os != norm_os;
            if is_changed {
                p.active_vm_root_rel = norm_root.clone();
                p.active_vm_os_type = norm_os.clone();
            }
            is_changed
        } else {
            true
        };
        if !changed {
            return Ok(self
                .device
                .lock()
                .map(|d| d.clone())
                .unwrap_or_default());
        }
        self.save_persisted();
        self.refresh_disk_status();
        let (connected, addr) = self
            .device
            .lock()
            .ok()
            .map(|d| (d.connected, d.addr.clone()))
            .unwrap_or((false, String::new()));
        if connected && !addr.is_empty() {
            self.refresh_device(&addr)
        } else {
            Ok(self
                .device
                .lock()
                .map(|d| d.clone())
                .unwrap_or_default())
        }
    }

    pub fn remove_vm_data(&self, root_rel: String) -> Result<String, String> {
        let norm_root = Self::normalize_vm_root_rel(&root_rel);
        let (cache_mod, systm_mod) = vm_slot_hsp_modules(&norm_root);
        let local_sysroot = self.local_sysroot_dir_for(&norm_root);
        let _ = fs::remove_dir_all(&local_sysroot);
        let _ = fs::remove_dir_all(self.local_icons_dir_for(&norm_root));

        let (connected, addr) = self
            .device
            .lock()
            .ok()
            .map(|d| (d.connected, d.addr.clone()))
            .unwrap_or((false, String::new()));
        if connected && !addr.is_empty() {
            let bundle = self.target_bundle();
            self.force_stop_target_bundle(&addr);
            let mut uninstall_mods = vec![cache_mod.clone(), systm_mod.clone()];
            for part_idx in 2..=4 {
                uninstall_mods.push(vm_slot_cache_ext_module(&cache_mod, part_idx));
            }
            for mod_name in &uninstall_mods {
                let out = self
                    .run_hdc(
                        Some(&addr),
                        &["shell", "bm", "uninstall", "-n", &bundle, "-m", mod_name],
                    )
                    .unwrap_or_default();
                self.push_log(format!("uninstall VM HSP {mod_name}: {}", out.trim()));
            }
            let remote_sysroot = Self::device_sysroot_path(&norm_root);
            let remote_icons = Self::device_icons_path(&norm_root);
            let remote_root = Self::device_root_path(&norm_root);
            let mut rm_targets = vec![
                format!("'{remote_sysroot}'"),
                format!("'{remote_icons}'"),
                format!("'{remote_root}'"),
            ];
            if let Some((parent, _)) = norm_root.rsplit_once('/') {
                if parent.starts_with("vms/") && !parent.contains("..") {
                    rm_targets.push(format!("'data/storage/el2/base/files/{parent}'"));
                }
            }
            let _ = self.run_hdc(
                Some(&addr),
                &[
                    "shell",
                    "-b",
                    &bundle,
                    &format!("rm -rf {}", rm_targets.join(" ")),
                ],
            );
        }
        self.refresh_disk_status();
        Ok(format!("已清理实例数据与缓存模块 ({cache_mod}, {systm_mod})"))
    }

    fn work_dir(&self) -> PathBuf {
        self.files_dir.join("work")
    }

    fn save_persisted(&self) {
        if let Ok(guard) = self.persisted.lock() {
            if let Ok(json) = serde_json::to_string_pretty(&*guard) {
                let _ = fs::write(self.state_path(), json);
            }
        }
    }

    fn target_bundle(&self) -> String {
        self.persisted
            .lock()
            .map(|p| {
                if p.target_bundle.trim().is_empty() {
                    DEFAULT_TARGET_BUNDLE.to_string()
                } else {
                    p.target_bundle.clone()
                }
            })
            .unwrap_or_else(|_| DEFAULT_TARGET_BUNDLE.to_string())
    }

    fn device_model_display_name(model: &str) -> Option<String> {
        let m = model.trim();
        if m.is_empty() {
            return None;
        }
        let label = match m {
            "iPhone19,4" => "iPhone Duo",
            "iPhone18,2" => "iPhone 17 Pro Max",
            "iPhone18,1" => "iPhone 17 Pro",
            "iPhone17,2" => "iPhone 16 Pro Max",
            "iPhone17,1" => "iPhone 16 Pro",
            "iPhone17,4" => "iPhone 16 Plus",
            "iPhone17,3" => "iPhone 16",
            "iPhone16,2" => "iPhone 15 Pro Max",
            "iPhone16,1" => "iPhone 15 Pro",
            "iPhone15,5" => "iPhone 15 Plus",
            "iPhone15,4" => "iPhone 15",
            "iPhone15,3" => "iPhone 14 Pro Max",
            "iPhone15,2" => "iPhone 14 Pro",
            "iPhone14,8" => "iPhone 14 Plus",
            "iPhone14,7" => "iPhone 14",
            "iPhone14,3" => "iPhone 13 Pro Max",
            "iPhone14,2" => "iPhone 13 Pro",
            "iPhone14,5" => "iPhone 13",
            "iPhone14,4" => "iPhone 13 mini",
            "iPhone14,6" => "iPhone SE (3rd gen)",
            "iPhone13,4" => "iPhone 12 Pro Max",
            "iPhone13,2" => "iPhone 12",
            "iPhone12,5" => "iPhone 11 Pro Max",
            "iPhone12,1" => "iPhone 11",
            "iPad16,5" => "iPad Pro 13\" (M4)",
            "iPad16,3" => "iPad Pro 11\" (M4)",
            "iPad14,10" => "iPad Air 13\" (M2)",
            "iPad14,8" => "iPad Air 11\" (M2)",
            "iPad16,1" => "iPad mini (A17 Pro)",
            "iPad13,18" => "iPad (10th gen)",
            "AppleTV14,1" => "Apple TV 4K",
            "HomeAccessory17,1" => "Apple HomeView",
            "Watch7,5" => "Apple Watch Ultra 2",
            "Watch7,2" => "Apple Watch Series 9",
            "Watch7,1" => "Apple Watch Series 9",
            _ => m,
        };
        Some(label.to_string())
    }

    /// Read the active VM's custom display name from `vm_instances.json` so
    /// `fun.oboard.harmonios`'s HarmonyOS desktop icon label matches the device name.
    /// Falls back to the human-readable device model name if the VM name is empty or a generic placeholder.
    fn active_vm_display_name(&self) -> Option<String> {
        if let Ok(raw) = fs::read_to_string(self.files_dir.join("vm_instances.json")) {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                let active_id = val.get("activeId").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(instances) = val.get("instances").and_then(|v| v.as_array()) {
                    if let Some(found) = instances
                        .iter()
                        .find(|it| it.get("id").and_then(|v| v.as_str()) == Some(active_id))
                        .or_else(|| instances.first())
                    {
                        let name = found
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim();
                        if !name.is_empty() && name != "主模拟器" && name != "果易通" {
                            return Some(name.to_string());
                        }
                        if let Some(vm_model) = found.get("deviceModel").and_then(|v| v.as_str()) {
                            if let Some(label) = Self::device_model_display_name(vm_model) {
                                return Some(label);
                            }
                        }
                    }
                }
            }
        }
        let persisted_model = self
            .persisted
            .lock()
            .ok()
            .map(|p| p.device_model.clone())
            .unwrap_or_default();
        Self::device_model_display_name(&persisted_model)
            .or_else(|| Self::device_model_display_name("iPhone15,3"))
    }

    fn signing_material(&self) -> Result<SigningMaterial, String> {
        let p = self.persisted.lock().map_err(|e| e.to_string())?;
        if p.keystore_file.is_empty() || p.app_cert_file.is_empty() || p.profile_file.is_empty() {
            return Err("签名凭证未配置，请先登录华为账号自动签名或导入证书".into());
        }
        if !Path::new(&p.keystore_file).is_file()
            || !Path::new(&p.app_cert_file).is_file()
            || !Path::new(&p.profile_file).is_file()
        {
            return Err("签名凭证文件缺失，请重新生成或导入".into());
        }
        Ok(SigningMaterial {
            keystore_file: p.keystore_file.clone(),
            keystore_pwd: p.keystore_pwd.clone(),
            key_alias: p.key_alias.clone(),
            key_pwd: if p.key_pwd.is_empty() {
                p.keystore_pwd.clone()
            } else {
                p.key_pwd.clone()
            },
            app_cert_file: p.app_cert_file.clone(),
            profile_file: p.profile_file.clone(),
            sign_alg: if p.sign_alg.is_empty() {
                "SHA256withECDSA".to_string()
            } else {
                p.sign_alg.clone()
            },
            compatible_version: 12,
        })
    }

    fn is_hdc_session_dropped(err: &str) -> bool {
        let lower = err.to_ascii_lowercase();
        lower.contains("session not found")
            || lower.contains("connectkey not found")
            || lower.contains("no any connected target")
            || lower.contains("target not found")
            || lower.contains("device not found")
            || lower.contains("is not connected")
            || lower.contains("not connected")
            || lower.contains("connection refused")
            || lower.contains("send to daemon failed")
            || lower.contains("broken pipe")
            || lower.contains("connection reset")
            || lower.contains("unexpected eof")
            || lower.contains("early eof")
            || lower.contains("channel closed")
    }

    fn run_hdc_once(
        hdc: &muka_hdc::EmbeddedHdc,
        target: Option<&str>,
        args: &[&str],
    ) -> Result<String, String> {
        let out = hdc.run(target, args)?;
        let trimmed = out.trim();
        if trimmed.starts_with("[Fail]") {
            return Err(trimmed.to_string());
        }
        Ok(out)
    }

    fn run_hdc(&self, target: Option<&str>, args: &[&str]) -> Result<String, String> {
        let hdc = muka_hdc::EmbeddedHdc::global(Some(self.files_dir.join(".harmony")))?;
        match Self::run_hdc_once(&hdc, target, args) {
            Ok(out) => Ok(out),
            Err(first_err) => {
                let Some(addr) = target.map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(first_err);
                };
                if args.first().copied() == Some("tconn")
                    || !Self::is_hdc_session_dropped(&first_err)
                {
                    return Err(first_err);
                }

                // Wireless debugging TCP sessions can idle-timeout or drop during long
                // CPU-heavy compilation/signing phases (e.g. Pass 3 iossystm.hsp build).
                // Serialize reconnect attempts and transparently retry the command once.
                let _reconn_guard = self.hdc_reconnect_lock.lock().ok();
                // Another concurrent thread may have already reconnected while we waited.
                if let Ok(out) = Self::run_hdc_once(&hdc, Some(addr), args) {
                    return Ok(out);
                }

                self.push_log(format!(
                    "[HDC] 无线调试会话断开 ({first_err})，正在自动重连 {addr}..."
                ));
                let backoffs_ms = [300u64, 800, 1500];
                let mut reconnected = false;
                let mut last_reconn_err = String::new();
                for (attempt, delay_ms) in backoffs_ms.iter().enumerate() {
                    if self.job_cancel.load(Ordering::Relaxed) {
                        return Err(CANCELLED_ERR.to_string());
                    }
                    match Self::run_hdc_once(&hdc, None, &["tconn", addr]) {
                        Ok(_) => {
                            reconnected = true;
                            break;
                        }
                        Err(e) => {
                            last_reconn_err = e;
                            if attempt + 1 < backoffs_ms.len() {
                                std::thread::sleep(Duration::from_millis(*delay_ms));
                            }
                        }
                    }
                }
                if !reconnected {
                    if let Ok(mut d) = self.device.lock() {
                        d.connected = false;
                        d.last_error = format!("无线调试会话断开且自动重连失败: {last_reconn_err}");
                    }
                    return Err(format!(
                        "无线调试会话断开（{first_err}），自动重连 {addr} 失败（{last_reconn_err}），请检查系统「无线调试」开关与端口后重试"
                    ));
                }

                self.push_log(format!("[HDC] 自动重连 {addr} 成功，继续执行..."));
                Self::run_hdc_once(&hdc, Some(addr), args)
            }
        }
    }

    fn push_log(&self, line: impl Into<String>) {
        if let Ok(mut job) = self.job.lock() {
            if job.logs.len() >= MAX_LOGS {
                job.logs.pop_front();
            }
            job.logs.push_back(line.into());
        }
    }

    fn capture_cli_status(job: &JobInner) -> Option<serde_json::Value> {
        if job.cli_job_id.is_empty() {
            return None;
        }
        Some(serde_json::json!({
            "jobId": job.cli_job_id,
            "kind": job.kind,
            "running": job.running,
            "done": job.done,
            "ok": job.ok,
            "cancelled": job.cancelled,
            "progress": job.progress,
            "stage": job.stage,
            "error": job.error,
            "bundleId": job.bundle_id,
            "appName": job.app_name,
            "moduleName": job.module_name,
            "abilityName": job.ability_name,
        }))
    }

    fn write_cli_status(&self, mut payload: serde_json::Value) {
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let version_code = self
            .device
            .lock()
            .ok()
            .map(|d| d.version_code)
            .unwrap_or(0);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("versionCode".into(), serde_json::json!(version_code));
            obj.insert("updatedAt".into(), serde_json::json!(updated_at));
        }
        let dst = self.files_dir.join("cli_status.json");
        let tmp = self.files_dir.join("cli_status.json.tmp");
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &dst);
            }
        }
    }

    fn is_repetitive_progress_line(line: &str) -> bool {
        line.contains("写入 RootFS (")
            || line.contains("解压 SystemOS (")
            || line.contains("解密 SystemOS (")
            || line.contains("解密 RootFS (")
    }

    fn set_progress(&self, progress: u8, stage: impl Into<String>) {
        let s = stage.into();
        let cli_payload = if let Ok(mut job) = self.job.lock() {
            job.progress = progress.min(100);
            job.stage = s.clone();
            let entry = format!("[{progress}%] {s}");
            if Self::is_repetitive_progress_line(&entry)
                && job
                    .logs
                    .back()
                    .is_some_and(|prev| Self::is_repetitive_progress_line(prev))
            {
                if let Some(last) = job.logs.back_mut() {
                    *last = entry;
                }
            } else {
                if job.logs.len() >= MAX_LOGS {
                    job.logs.pop_front();
                }
                job.logs.push_back(entry);
            }
            Self::capture_cli_status(&job)
        } else {
            None
        };
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
    }

    fn begin_job(&self, kind: &str, stage: &str) -> Result<(), String> {
        let job_id_path = self.files_dir.join("cli_job_id.txt");
        let cli_job_id = fs::read_to_string(&job_id_path)
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let _ = fs::remove_file(&job_id_path);
        let cli_payload = {
            let mut job = self.job.lock().map_err(|e| e.to_string())?;
            if job.running {
                return Err(format!("已有任务正在运行: {}", job.kind));
            }
            job.running = true;
            job.kind = kind.to_string();
            job.stage = stage.to_string();
            job.progress = 1;
            job.done = false;
            job.ok = false;
            job.cancelled = false;
            job.error.clear();
            job.logs.clear();
            job.logs.push_back(format!("[1%] {stage}"));
            job.cli_job_id = cli_job_id;
            job.bundle_id.clear();
            job.app_name.clear();
            job.module_name.clear();
            job.ability_name.clear();
            Self::capture_cli_status(&job)
        };
        self.job_cancel.store(false, Ordering::SeqCst);
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
        Ok(())
    }

    pub fn cancel_current_job(&self) {
        self.job_cancel.store(true, Ordering::SeqCst);
        self.huawei_cancel.store(true, Ordering::SeqCst);
        if let Ok(mut job) = self.job.lock() {
            if job.running {
                job.stage = "正在取消...".to_string();
                if job.logs.len() >= MAX_LOGS {
                    job.logs.pop_front();
                }
                job.logs.push_back("[CANCEL] 用户请求取消当前任务...".to_string());
            }
        }
    }

    fn check_job_cancelled(&self) -> Result<(), String> {
        if self.job_cancel.load(Ordering::Relaxed) {
            Err(CANCELLED_ERR.to_string())
        } else {
            Ok(())
        }
    }

    fn emit_hilog_event(status: &str, detail: &str) {
        #[cfg(target_env = "ohos")]
        {
            use std::ffi::CString;
            extern "C" {
                fn OH_LOG_Print(
                    log_type: u32,
                    level: u32,
                    domain: u32,
                    tag: *const std::os::raw::c_char,
                    fmt: *const std::os::raw::c_char,
                    ...
                ) -> std::os::raw::c_int;
            }
            let tag = CString::new("HarmoniosInstallerEvent").unwrap();
            let fmt = CString::new("status=%{public}s detail=%{public}s").unwrap();
            let st = CString::new(status.replace('\0', " ")).unwrap();
            let dt = CString::new(detail.replace('\0', " ").chars().take(400).collect::<String>()).unwrap();
            let level: u32 = if status == "failed" { 6 } else { 4 }; // LOG_ERROR=6, LOG_INFO=4
            unsafe {
                OH_LOG_Print(0, level, 0x484d, tag.as_ptr(), fmt.as_ptr(), st.as_ptr(), dt.as_ptr());
            }
        }
        #[cfg(not(target_env = "ohos"))]
        {
            let _ = (status, detail);
        }
    }

    fn finish_job(&self, res: Result<String, String>) {
        let was_cancelled = self.job_cancel.load(Ordering::SeqCst);
        let cli_payload = if let Ok(mut job) = self.job.lock() {
            job.running = false;
            job.done = true;
            match res {
                Ok(msg) => {
                    job.ok = true;
                    job.cancelled = false;
                    job.progress = 100;
                    job.stage = msg.clone();
                    job.logs.push_back(format!("[100%] {msg}"));
                    Self::emit_hilog_event("done", &msg);
                }
                Err(err) if was_cancelled || err == CANCELLED_ERR || err.contains(CANCELLED_ERR) => {
                    job.ok = false;
                    job.cancelled = true;
                    job.error = CANCELLED_ERR.to_string();
                    job.stage = "已取消安装".to_string();
                    job.logs.push_back("[CANCELLED] 任务已取消".to_string());
                    Self::emit_hilog_event("cancelled", CANCELLED_ERR);
                }
                Err(err) => {
                    job.ok = false;
                    job.cancelled = false;
                    job.error = err.clone();
                    job.stage = format!("失败: {err}");
                    job.logs.push_back(format!("[ERROR] {err}"));
                    Self::emit_hilog_event("failed", &err);
                }
            }
            Self::capture_cli_status(&job)
        } else {
            None
        };
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
    }

    /// If `raw_addr` uses a local interface IP of this device (or `localhost`),
    /// transparently rewrite it to `127.0.0.1:<port>` so local debugging stays
    /// fast and survives Wi-Fi IP changes.
    fn normalize_local_hdc_addr(raw_addr: &str) -> String {
        let trimmed = raw_addr.trim();
        let Some((host, port)) = trimmed.rsplit_once(':') else {
            return trimmed.to_string();
        };
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return trimmed.to_string();
        }
        let host_clean = host.trim().trim_start_matches('[').trim_end_matches(']');
        if host_clean == "127.0.0.1" {
            return format!("127.0.0.1:{port}");
        }
        if host_clean.eq_ignore_ascii_case("localhost") || host_clean == "::1" {
            return format!("127.0.0.1:{port}");
        }
        if let Ok(ip) = host_clean.parse::<std::net::IpAddr>() {
            if ip.is_loopback() || std::net::UdpSocket::bind((ip, 0)).is_ok() {
                return format!("127.0.0.1:{port}");
            }
        }
        trimmed.to_string()
    }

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

        self.refresh_device(addr)
    }

    pub fn refresh_device(&self, addr: &str) -> Result<DeviceStatus, String> {
        let model_raw = self
            .run_hdc(Some(addr), &["shell", "param", "get", "const.product.model"])
            .unwrap_or_default();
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
        let udid_raw = self
            .run_hdc(Some(addr), &["shell", "bm", "get", "-u"])
            .unwrap_or_default();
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

        let free_bytes = self
            .run_hdc(Some(addr), &["shell", "df -k /data"])
            .ok()
            .and_then(|out| parse_df_k_avail(&out))
            .unwrap_or(0);

        let bundle = self.target_bundle();
        let active_root = self.active_vm_root_rel();
        let (expected_cache_mod, expected_systm_mod) = vm_slot_hsp_modules(&active_root);
        let dump = self
            .run_hdc(Some(addr), &["shell", "bm", "dump", "-n", &bundle])
            .unwrap_or_default();
        let (
            version_code,
            has_launcher,
            has_runtime,
            has_ioscache,
            has_iossystm,
        ) = parse_bm_dump(&dump, &expected_cache_mod, &expected_systm_mod);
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

    fn probe_installed_ios_version(&self, addr: &str, bundle: &str) -> (String, String) {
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
    fn discover_ios_root_apps(&self, addr: &str, bundle: &str) -> Vec<InstalledGuestItem> {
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

    fn sync_installed_app_icons(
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

    fn bundled_version_code_from_disk(&self) -> u32 {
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
            jailbreak,
            features: SimFeatureFlags {
                wallpaper_enabled,
                widgets_enabled,
                device_model,
                render_scale,
                assistive_touch_enabled,
                reduce_transparency,
            },
            job,
        }
    }

    fn bundled_runtime_info(&self) -> (u32, String) {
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

    fn run_huawei_auto_sign_inner(&self, udid: &str, _model: &str) -> Result<String, String> {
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

    fn factory_reset_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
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

    fn force_stop_target_bundle(&self, addr: &str) {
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
    fn ensure_target_sandbox_dir(&self, addr: &str, bundle: &str) {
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

    fn uninstall_stale_ioscache_ext_hsps(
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
    fn sync_ioscache_ext_hsps(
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

    fn update_runtime_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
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

    fn update_app_only_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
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

    fn update_runtime_only_inner(&self, dev: &DeviceStatus) -> Result<String, String> {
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

    fn update_ioscache_only_inner(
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

    fn update_iossystm_only_inner(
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

    fn update_selected_rootfs_stream_inner(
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

    fn update_sysapps_only_inner(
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

    fn update_fonts_only_inner(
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

    fn update_rootfs_only_inner(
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

    fn run_import_ipsw_and_install_env_inner(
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

    fn ensure_iosboot_so(&self, addr: Option<&str>) -> Result<PathBuf, String> {
        let sysroot = self.sysroot_dir();
        let boot_so = sysroot.join("libhm_iosboot.so");
        let boot_marker = sysroot.join(".iosboot_v2");
        if boot_so.is_file() && boot_marker.is_file() {
            return Ok(boot_so);
        }
        let find_local = |rel: &str| -> Option<PathBuf> {
            [sysroot.join(rel), sysroot.join("ios-root").join(rel), sysroot.join("sim_ios_root").join(rel)]
                .into_iter()
                .find(|p| p.is_file() && p.metadata().map(|m| m.len() > 0).unwrap_or(false))
        };
        let mut dyld = find_local("usr/lib/dyld");
        let mut objc = find_local("usr/lib/libobjc-trampolines.dylib");
        if dyld.is_none() || objc.is_none() {
            if let Some(a) = addr {
                let bundle = self.target_bundle();
                for (rel, slot) in [
                    ("usr/lib/dyld", &mut dyld),
                    ("usr/lib/libobjc-trampolines.dylib", &mut objc),
                ] {
                    if slot.is_some() {
                        continue;
                    }
                    let local_dst = sysroot.join(rel);
                    if let Some(parent) = local_dst.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let local_str = local_dst.to_string_lossy().to_string();
                    let active_root = self.active_vm_root_rel();
                    let active_root_dev = Self::device_root_path(&active_root);
                    let active_sysroot_dev = Self::device_sysroot_path(&active_root);
                    for remote_prefix in [
                        active_root_dev.as_str(),
                        active_sysroot_dev.as_str(),
                    ] {
                        let remote = format!("{remote_prefix}/{rel}");
                        let _ = self.run_hdc(Some(a), &["file", "recv", "-b", &bundle, &remote, &local_str]);
                        if local_dst.is_file() && local_dst.metadata().map(|m| m.len() > 0).unwrap_or(false) {
                            *slot = Some(local_dst);
                            break;
                        }
                    }
                }
            }
        }
        let dyld_path = dyld.ok_or_else(|| {
            "缺少 usr/lib/dyld（无法端侧构建 libhm_iosboot.so），请重新导入 .ipsw".to_string()
        })?;
        let objc_path = objc.ok_or_else(|| {
            "缺少 usr/lib/libobjc-trampolines.dylib（无法端侧构建 libhm_iosboot.so），请重新导入 .ipsw".to_string()
        })?;
        self.set_progress(10, "正在端侧纯 Rust 构建 libhm_iosboot.so...");
        build_iosboot_so(&dyld_path, &objc_path, &boot_so, true, 8)?;
        let _ = fs::write(&boot_marker, b"1");
        self.push_log(format!("built on-device libhm_iosboot.so -> {}", boot_so.display()));
        Ok(boot_so)
    }

    fn remote_file_size(&self, addr: &str, bundle: &str, remote_path: &str) -> Option<u64> {
        let cmd = format!("stat -c %s '{remote_path}' 2>/dev/null || ls -ln '{remote_path}' 2>/dev/null");
        let out = self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd]).ok()?;
        for line in out.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(sz) = trimmed.parse::<u64>() {
                return Some(sz);
            }
            let cols: Vec<&str> = trimmed.split_whitespace().collect();
            if cols.len() >= 5 {
                if let Ok(sz) = cols[4].parse::<u64>() {
                    return Some(sz);
                }
            }
        }
        None
    }

    fn normalize_target_root_rel(raw: &str) -> Result<String, String> {
        let trimmed = raw.trim().trim_matches('/');
        if trimmed.is_empty() {
            return Ok("ios-root".to_string());
        }
        if trimmed.contains("..") || trimmed.contains('\0') || trimmed.contains('\'') || trimmed.contains('\\') {
            return Err(format!("无效的目标实例根目录路径: {raw}"));
        }
        Ok(trimmed.to_string())
    }

    /// Prepare target instance root directory for a full RootFS stream by removing stale
    /// read-only system trees and top-level symlink paths (`var`/`tmp`/`etc`) from older
    /// installs while preserving all user apps and user data under `private/var/`.
    /// When `target_root_rel` points to a non-primary VM (e.g. `base/watch-27.2-24S118`),
    /// the primary `ios-root` directory is never touched.
    fn prepare_clean_ios_root_for_full_stream(
        &self,
        addr: &str,
        bundle: &str,
        target_root_rel: &str,
    ) -> Result<(), String> {
        let is_primary = target_root_rel == "ios-root";
        if is_primary {
            self.set_progress(1, "正在清理旧系统镜像残留目录（保留用户应用与数据）...");
        } else {
            self.set_progress(
                1,
                format!("正在准备独立实例目录 {target_root_rel}..."),
            );
        }
        let remote_root = format!("data/storage/el2/base/files/{target_root_rel}");
        let cmd = format!(
            "mkdir -p '{remote_root}' && rm -rf \
            '{remote_root}/System' \
            '{remote_root}/Applications' \
            '{remote_root}/usr' \
            '{remote_root}/Library' \
            '{remote_root}/bin' \
            '{remote_root}/sbin' \
            '{remote_root}/Developer' \
            '{remote_root}/var' \
            '{remote_root}/rootfs.erofs' \
            '{remote_root}/rootfs.pack' \
            '{remote_root}/tmp' \
            '{remote_root}/etc' \
            '{remote_root}/private/var/staged_system_apps' \
            data/storage/el2/base/files/.ios-root-shard*.tar \
            2>/dev/null; true"
        );
        self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd])
            .map(|_| ())
    }

    /// Double-buffered background shard pipeline: overlaps `hdc file send` of shard
    /// `N+1` into an alternating remote slot (`.ios-root-shard-{0,1}.tar`) while
    /// `tar -xmof` unpacks shard `N`, gated by a 2-token slot semaphore so two uploads
    /// can never overwrite an active tar unpack.
    fn spawn_double_buffered_shard_pusher(
        self: &Arc<Self>,
        addr: &str,
        bundle: &str,
        log_tag: &'static str,
        queue_cap: usize,
        target_root_rel: &str,
    ) -> (
        std::sync::mpsc::SyncSender<(usize, PathBuf, u64, u64)>,
        std::thread::JoinHandle<Result<usize, String>>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, PathBuf, u64, u64)>(queue_cap.max(2));
        let engine = Arc::clone(self);
        let addr_owned = addr.to_string();
        let bundle_owned = bundle.to_string();
        let remote_root_owned = format!("data/storage/el2/base/files/{target_root_rel}");

        let handle = std::thread::spawn(move || -> Result<usize, String> {
            let (slot_tx, slot_rx) = std::sync::mpsc::sync_channel::<u8>(2);
            let _ = slot_tx.send(0);
            let _ = slot_tx.send(1);
            let (unpack_tx, unpack_rx) =
                std::sync::mpsc::sync_channel::<(u8, usize, u64, u64)>(2);

            let unpack_engine = Arc::clone(&engine);
            let unpack_addr = addr_owned.clone();
            let unpack_bundle = bundle_owned.clone();
            let unpack_root = remote_root_owned.clone();
            let unpack_handle = std::thread::spawn(move || -> Result<usize, String> {
                let mut count = 0usize;
                for (slot, shard_idx, entries, bytes) in unpack_rx {
                    let remote = format!("data/storage/el2/base/files/.ios-root-shard-{slot}.tar");
                    let tar_cmd = format!(
                        "tar -xmof '{remote}' -C '{unpack_root}' 2>&1; rc=$?; if [ $rc -eq 0 ]; then rm -f '{remote}' && echo HM_TAR_OK; else echo \"HM_TAR_ERR rc=$rc\"; fi"
                    );
                    let mut last_err = String::new();
                    let mut unpacked = false;
                    for attempt in 1..=5 {
                        let unpack_out = unpack_engine.run_hdc(
                            Some(&unpack_addr),
                            &["shell", "-b", &unpack_bundle, &tar_cmd],
                        );
                        match unpack_out {
                            Ok(out) if !out.contains("[Fail]") && out.contains("HM_TAR_OK") => {
                                unpacked = true;
                                break;
                            }
                            Ok(out) => {
                                let trimmed = out.trim();
                                let empty_or_drop = trimmed.is_empty()
                                    || Self::is_hdc_session_dropped(trimmed);
                                last_err = if trimmed.is_empty() {
                                    "无线调试连接中断或设备端 tar 无输出".to_string()
                                } else {
                                    trimmed.to_string()
                                };
                                let conflicts = Self::extract_tar_dir_conflicts(trimmed);
                                if attempt < 5 && !conflicts.is_empty() {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压遇到目录/符号链接冲突 ({})，正在清理后重试...",
                                        conflicts.join(", ")
                                    ));
                                    unpack_engine.remove_tar_dir_conflicts(
                                        &unpack_addr,
                                        &unpack_bundle,
                                        &unpack_root,
                                        &conflicts,
                                    );
                                    continue;
                                }
                                if attempt == 1 && empty_or_drop {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压通信中断 ({last_err})，正在重试..."
                                    ));
                                    std::thread::sleep(Duration::from_millis(600));
                                    continue;
                                }
                                break;
                            }
                            Err(e) => {
                                let retryable = Self::is_hdc_session_dropped(&e);
                                last_err = e;
                                if attempt == 1 && retryable {
                                    unpack_engine.push_log(format!(
                                        "[WARN] 分片 #{shard_idx} 解压通道断开 ({last_err})，正在重试..."
                                    ));
                                    std::thread::sleep(Duration::from_millis(600));
                                    continue;
                                }
                                break;
                            }
                        }
                    }
                    if unpacked {
                        let _ = slot_tx.send(slot);
                        count += 1;
                        unpack_engine.push_log(format!(
                            "streamed {log_tag} shard #{shard_idx} -> sandbox ({entries} entries, {:.1} MB)",
                            bytes as f64 / (1024.0 * 1024.0)
                        ));
                    } else {
                        let err = format!("解压 RootFS 分片 #{shard_idx} 失败: {last_err}");
                        unpack_engine.push_log(format!("[ERROR] {err}"));
                        let _ = unpack_engine.run_hdc(
                            Some(&unpack_addr),
                            &["shell", "-b", &unpack_bundle, "rm -f data/storage/el2/base/files/.ios-root-shard*.tar"],
                        );
                        return Err(err);
                    }
                }
                Ok(count)
            });

            let mut upload_err: Option<String> = None;
            for (shard_idx, shard_path, entries, bytes) in rx {
                if upload_err.is_some() {
                    let _ = fs::remove_file(&shard_path);
                    continue;
                }
                // Fast single-file standard EROFS path: push into `<remote_root>/rootfs.erofs`
                // with automatic 512 MiB chunked streaming for >1 GiB images (avoids hdcd's 4 GiB
                // u32 file-send truncation!) and remote size verification.
                if shard_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == "rootfs.erofs")
                {
                    let remote_pack = format!("{remote_root_owned}/rootfs.erofs");
                    let _ = engine.run_hdc(
                        Some(&addr_owned),
                        &["shell", "-b", &bundle_owned, &format!("mkdir -p '{remote_root_owned}'")],
                    );
                    let send_res = engine.push_large_file_chunked(
                        &addr_owned,
                        &bundle_owned,
                        &shard_path,
                        &remote_pack,
                    );
                    let _ = fs::remove_file(&shard_path);
                    match send_res {
                        Ok(sent_bytes) => {
                            engine.push_log(format!(
                                "synced standard EROFS {log_tag} -> {remote_pack} ({entries} entries, {:.1} MB verified)",
                                sent_bytes as f64 / (1024.0 * 1024.0)
                            ));
                        }
                        Err(e) => {
                            let err = format!("推送 rootfs.erofs 失败: {e}");
                            engine.push_log(format!("[ERROR] {err}"));
                            upload_err = Some(err);
                        }
                    }
                    continue;
                }
                let Ok(slot) = slot_rx.recv() else {
                    let _ = fs::remove_file(&shard_path);
                    break;
                };
                let remote = format!("data/storage/el2/base/files/.ios-root-shard-{slot}.tar");
                let shard_str = shard_path.to_string_lossy().to_string();
                let send_res = engine.run_hdc(
                    Some(&addr_owned),
                    &["file", "send", "-b", &bundle_owned, &shard_str, &remote],
                );
                let _ = fs::remove_file(&shard_path);
                match send_res {
                    Ok(out) if !out.contains("[Fail]") => {
                        if unpack_tx.send((slot, shard_idx, entries, bytes)).is_err() {
                            let _ = engine.run_hdc(
                                Some(&addr_owned),
                                &["shell", "-b", &bundle_owned, &format!("rm -f '{remote}'")],
                            );
                            break;
                        }
                    }
                    Ok(out) => {
                        let err = format!(
                            "推送 RootFS 分片 #{shard_idx} 失败: {}",
                            out.trim()
                        );
                        engine.push_log(format!("[ERROR] {err}"));
                        upload_err = Some(err);
                    }
                    Err(e) => {
                        let err = format!("推送 RootFS 分片 #{shard_idx} 失败: {e}");
                        engine.push_log(format!("[ERROR] {err}"));
                        upload_err = Some(err);
                    }
                }
            }
            drop(unpack_tx);
            let unpack_res = match unpack_handle.join() {
                Ok(r) => r,
                Err(_) => Err("后台解压线程发生 panic".to_string()),
            };
            if let Some(e) = upload_err {
                return Err(e);
            }
            unpack_res
        });

        (tx, handle)
    }

    /// Push a potentially >4 GiB file (such as `rootfs.erofs`) into the target bundle's
    /// sandbox via `hdc file send`. HarmonyOS `hdcd` truncates single `file send` transfers
    /// above ~3.6–4 GiB without returning `[Fail]`, so files > 512 MiB are streamed in
    /// 512 MiB slices, appended remotely via `cat`, and verified against exact byte size.
    fn push_large_file_chunked(
        &self,
        addr: &str,
        bundle: &str,
        local_path: &Path,
        remote_path: &str,
    ) -> Result<u64, String> {
        use std::io::{Read, Write};
        const CHUNK_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB per hdc file send

        let total_len = fs::metadata(local_path)
            .map_err(|e| format!("stat {}: {e}", local_path.display()))?
            .len();

        let verify_remote_size = |expected: u64| -> Result<(), String> {
            let out = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("wc -c < '{remote_path}' 2>/dev/null || echo 0"),
                ],
            )?;
            let actual: u64 = out
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if actual != expected {
                return Err(format!(
                    "远端文件大小校验失败 ({remote_path}): 期望 {expected} 字节，实际 {actual} 字节"
                ));
            }
            Ok(())
        };

        if total_len <= CHUNK_BYTES {
            let local_str = local_path.to_string_lossy().to_string();
            let out = self.run_hdc(
                Some(addr),
                &["file", "send", "-b", bundle, &local_str, remote_path],
            )?;
            if out.contains("[Fail]") {
                return Err(out.trim().to_string());
            }
            verify_remote_size(total_len)?;
            return Ok(total_len);
        }

        let num_chunks = total_len.div_ceil(CHUNK_BYTES);
        self.push_log(format!(
            "分片传输大文件 {} ({:.2} GB, 共 {num_chunks} 片 × 512 MB) -> {remote_path}",
            local_path.display(),
            total_len as f64 / (1024.0 * 1024.0 * 1024.0)
        ));

        let remote_part = format!("{remote_path}.part");
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!("rm -f '{remote_path}' '{remote_part}'"),
            ],
        );

        let local_chunk = local_path.with_extension("erofs.chunk.tmp");
        let mut src = fs::File::open(local_path)
            .map_err(|e| format!("open {}: {e}", local_path.display()))?;
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        let mut remaining = total_len;
        let mut chunk_idx = 0u64;

        let res: Result<(), String> = (|| {
            while remaining > 0 {
                chunk_idx += 1;
                let want = remaining.min(CHUNK_BYTES);
                {
                    let mut dst = fs::File::create(&local_chunk)
                        .map_err(|e| format!("create chunk {}: {e}", local_chunk.display()))?;
                    let mut copied = 0u64;
                    while copied < want {
                        let to_read = (want - copied).min(buf.len() as u64) as usize;
                        let n = src
                            .read(&mut buf[..to_read])
                            .map_err(|e| format!("read {}: {e}", local_path.display()))?;
                        if n == 0 {
                            return Err(format!(
                                "unexpected EOF in {} at chunk {chunk_idx}",
                                local_path.display()
                            ));
                        }
                        dst.write_all(&buf[..n])
                            .map_err(|e| format!("write chunk {chunk_idx}: {e}"))?;
                        copied += n as u64;
                    }
                    dst.flush().map_err(|e| format!("flush chunk {chunk_idx}: {e}"))?;
                }
                let local_chunk_str = local_chunk.to_string_lossy().to_string();
                let send_out = self.run_hdc(
                    Some(addr),
                    &["file", "send", "-b", bundle, &local_chunk_str, &remote_part],
                )?;
                let _ = fs::remove_file(&local_chunk);
                if send_out.contains("[Fail]") {
                    return Err(format!("chunk {chunk_idx}/{num_chunks}: {}", send_out.trim()));
                }
                let seek_mb = (chunk_idx - 1) * (CHUNK_BYTES / (1024 * 1024));
                // Note: HarmonyOS SELinux denies `O_APPEND` (`>>`) and `rename`/`mv` on
                // debug_hap paths, while `rm -f` + `dd conv=notrunc seek=<MiB>` succeeds cleanly.
                let append_cmd = format!(
                    "dd if='{remote_part}' of='{remote_path}' bs=1048576 seek={seek_mb} conv=notrunc 2>&1 && rm -f '{remote_part}' && echo HM_CHUNK_OK"
                );
                let append_out = self.run_hdc(Some(addr), &["shell", "-b", bundle, &append_cmd])?;
                if append_out.contains("[Fail]") || !append_out.contains("HM_CHUNK_OK") {
                    return Err(format!(
                        "append chunk {chunk_idx}/{num_chunks} failed: {}",
                        append_out.trim()
                    ));
                }
                remaining -= want;
                if chunk_idx % 4 == 0 || remaining == 0 {
                    self.push_log(format!(
                        "已传输 rootfs.erofs 分片 {chunk_idx}/{num_chunks} ({:.2}/{:.2} GB)",
                        (total_len - remaining) as f64 / (1024.0 * 1024.0 * 1024.0),
                        total_len as f64 / (1024.0 * 1024.0 * 1024.0)
                    ));
                }
            }
            verify_remote_size(total_len)?;
            Ok(())
        })();

        let _ = fs::remove_file(&local_chunk);
        if res.is_err() {
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("rm -f '{remote_path}' '{remote_part}'"),
                ],
            );
        }
        res?;
        Ok(total_len)
    }

    /// Stream-sync `ios_root_dir` into `fun.oboard.harmonios`'s `data/storage/el2/base/files/ios-root`
    /// in 128 MiB tar shards (unpacking and deleting each shard immediately via `/bin/tar -xf`),
    /// avoiding any multi-GB `ios-root.tar` on disk and eliminating the ~100s first-boot unpack.
    fn push_one_ios_root_shard(
        &self,
        addr: &str,
        bundle: &str,
        shard_idx: usize,
        shard_path: &Path,
    ) -> Result<(), String> {
        let active_root_dev = Self::device_root_path(&self.active_vm_root_rel());
        let is_erofs = shard_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.ends_with(".erofs"))
            .unwrap_or(false);
        let shard_str = shard_path.to_string_lossy().to_string();
        if is_erofs {
            let remote_erofs = format!("{active_root_dev}/rootfs.erofs");
            self.push_large_file_chunked(addr, bundle, shard_path, &remote_erofs)
                .map_err(|e| format!("推送 EROFS 只读镜像 (rootfs.erofs) 失败: {e}"))?;
            return Ok(());
        }
        let remote_shard = "data/storage/el2/base/files/.ios-root-shard.tar";
        let send_out = self.run_hdc(
            Some(addr),
            &["file", "send", "-b", bundle, &shard_str, remote_shard],
        )?;
        if send_out.contains("[Fail]") {
            return Err(format!(
                "推送 RootFS 分片 #{shard_idx} 失败: {}",
                send_out.trim()
            ));
        }
        let tar_cmd = format!(
            "tar -xmof '{remote_shard}' -C '{active_root_dev}' 2>&1; rc=$?; if [ $rc -eq 0 ]; then rm -f '{remote_shard}' && echo HM_TAR_OK; else echo \"HM_TAR_ERR rc=$rc\"; fi"
        );
        let mut last_err = String::new();
        let mut unpacked = false;
        for attempt in 1..=5 {
            match self.run_hdc(Some(addr), &["shell", "-b", bundle, &tar_cmd]) {
                Ok(out) if !out.contains("[Fail]") && out.contains("HM_TAR_OK") => {
                    unpacked = true;
                    break;
                }
                Ok(out) => {
                    let trimmed = out.trim();
                    let retryable = trimmed.is_empty() || Self::is_hdc_session_dropped(trimmed);
                    last_err = if trimmed.is_empty() {
                        "无线调试连接中断或设备端 tar 无输出".to_string()
                    } else {
                        trimmed.to_string()
                    };
                    let conflicts = Self::extract_tar_dir_conflicts(trimmed);
                    if attempt < 5 && !conflicts.is_empty() {
                        self.push_log(format!(
                            "[WARN] 分片 #{shard_idx} 解压遇到目录/符号链接冲突 ({})，正在清理后重试...",
                            conflicts.join(", ")
                        ));
                        self.remove_tar_dir_conflicts(
                            addr,
                            bundle,
                            &active_root_dev,
                            &conflicts,
                        );
                        continue;
                    }
                    if attempt == 1 && retryable {
                        std::thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    let retryable = Self::is_hdc_session_dropped(&e);
                    last_err = e;
                    if attempt == 1 && retryable {
                        std::thread::sleep(Duration::from_millis(600));
                        continue;
                    }
                    break;
                }
            }
        }
        if !unpacked {
            let _ = self.run_hdc(
                Some(addr),
                &["shell", "-b", bundle, &format!("rm -f '{remote_shard}'")],
            );
            return Err(format!("解压 RootFS 分片 #{shard_idx} 失败: {last_err}"));
        }
        Ok(())
    }

    /// Parse toybox/busybox `tar` directory-vs-symlink conflict lines such as:
    /// `tar: can't remove: Library/Application Support: Is a directory`
    /// and return validated relative paths safe for `rm -rf` under `unpack_root`.
    fn extract_tar_dir_conflicts(output: &str) -> Vec<String> {
        let mut out = Vec::new();
        for line in output.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_suffix(": Is a directory") else {
                continue;
            };
            let rel = rest
                .strip_prefix("tar: can't remove: ")
                .or_else(|| rest.strip_prefix("tar: can't remove old file "))
                .map(str::trim)
                .unwrap_or("");
            let rel = rel.trim_start_matches("./");
            if rel.is_empty()
                || rel.starts_with('/')
                || rel.split('/').any(|seg| seg.is_empty() || seg == "." || seg == "..")
                || rel.chars().any(|c| {
                    matches!(
                        c,
                        '\'' | '"' | '\\' | '\n' | '\r' | '\0' | '$' | '`' | ';' | '|' | '&'
                    )
                })
            {
                continue;
            }
            if !out.iter().any(|p| p == rel) {
                out.push(rel.to_string());
            }
        }
        out
    }

    fn remove_tar_dir_conflicts(
        &self,
        addr: &str,
        bundle: &str,
        unpack_root: &str,
        conflicts: &[String],
    ) {
        if conflicts.is_empty() {
            return;
        }
        let mut cmd = String::new();
        for rel in conflicts {
            cmd.push_str(&format!("rm -rf '{unpack_root}/{rel}'; "));
        }
        cmd.push_str("true");
        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, &cmd]);
    }

    /// Clear stale LaunchServices `.csstore` caches and any legacy stranded
    /// `private/var/staged_system_apps/*.app` after a full/rootfs-only update so
    /// `lsd` rebuilds a complete index of all `/Applications/*.app` on next boot.
    fn invalidate_device_lsd_and_legacy_staged_apps(&self, addr: &str, bundle: &str) {
        let cmd = concat!(
            "rm -f ",
            "data/storage/el2/base/files/ios-root/private/var/mobile/Library/Caches/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/db/lsd/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/mobile/Containers/Data/InternalDaemon/*/Library/Caches/*.csstore ",
            "data/storage/el2/base/files/ios-root/private/var/installd/Library/MobileInstallation/LastBuildInfo.plist ",
            "data/storage/el2/base/files/ios-root/System/Library/Caches/harmonios/.has_completed_boot ",
            "2>/dev/null; ",
            "rm -rf data/storage/el2/base/files/ios-root/private/var/staged_system_apps/*.app 2>/dev/null; ",
            "true"
        );
        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, cmd]);
    }

    fn sync_ios_root_sharded(
        &self,
        addr: &str,
        bundle: &str,
        ios_root_dir: &Path,
        shard_dir: &Path,
        pct_start: u8,
        pct_end: u8,
        target_root_rel: &str,
    ) -> Result<(u64, u64), String> {
        let remote_root = format!("data/storage/el2/base/files/{target_root_rel}");
        let _ = self.run_hdc(
            Some(addr),
            &[
                "shell",
                "-b",
                bundle,
                &format!(
                    "mkdir -p '{remote_root}' && rm -f data/storage/el2/base/files/ios-root.tar data/storage/el2/base/files/.ios-root-shard.tar"
                ),
            ],
        );
        let remote_shard = "data/storage/el2/base/files/.ios-root-shard.tar";
        const SHARD_BYTES: u64 = 128 * 1024 * 1024;
        sync_directory_sharded_tars(
            ios_root_dir,
            shard_dir,
            SHARD_BYTES,
            |shard_path, shard_idx, shard_bytes, total_entries| {
                self.check_job_cancelled()?;
                let span = pct_end.saturating_sub(pct_start).max(1) as u64;
                let pct = pct_start.saturating_add(
                    ((shard_idx as u64).min(45) * span / 45).min(span) as u8,
                );
                self.set_progress(
                    pct,
                    format!(
                        "正在分片直写 RootFS 第 {shard_idx} 片 ({:.1} MB，累计 {total_entries} 项)...",
                        shard_bytes as f64 / (1024.0 * 1024.0)
                    ),
                );
                let shard_str = shard_path.to_string_lossy().to_string();
                let send_out = self.run_hdc(
                    Some(addr),
                    &["file", "send", "-b", bundle, &shard_str, remote_shard],
                )?;
                if send_out.contains("[Fail]") {
                    return Err(format!("推送 RootFS 分片 #{shard_idx} 失败: {}", send_out.trim()));
                }
                let unpack_out = self.run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        bundle,
                        &format!(
                            "tar -xmof '{remote_shard}' -C '{remote_root}' 2>&1 && rm -f '{remote_shard}' && echo HM_TAR_OK"
                        ),
                    ],
                )?;
                if unpack_out.contains("[Fail]") {
                    return Err(format!(
                        "解压 RootFS 分片 #{shard_idx} 失败: {}",
                        unpack_out.trim()
                    ));
                }
                Ok(())
            },
        )
    }

    fn sync_sysroot_to_sandbox(
        &self,
        addr: &str,
        bundle: &str,
        sysroot: &Path,
        target_root_rel: &str,
    ) -> Result<(), String> {
        let remote_sysroot = Self::device_sysroot_path(target_root_rel);
        let mut small_files: Vec<(PathBuf, String)> = Vec::new();
        for name in ["cache-data.pack.json", "cache-info.json", "package.json"] {
            let p = sysroot.join(name);
            if p.is_file() {
                small_files.push((p, name.to_string()));
            }
        }
        let sys_dir = sysroot.join("System");
        if sys_dir.is_dir() {
            collect_rel_files_recursive(&sys_dir, sysroot, &mut small_files);
        }
        for usr_sub in ["usr/lib", "usr/libexec", "usr/share/icu", "usr/share/locale", "usr/share/langid"] {
            let sub_dir = sysroot.join(usr_sub);
            if sub_dir.is_dir() {
                collect_rel_files_recursive(&sub_dir, sysroot, &mut small_files);
            }
        }
        for tz in [
            "usr/share/zoneinfo.default/UTC",
            "usr/share/zoneinfo.default/PRC",
            "usr/share/zoneinfo.default/Asia/Shanghai",
        ] {
            let p = sysroot.join(tz);
            if p.is_file() {
                small_files.push((p, tz.to_string()));
            }
        }

        let _ = self.run_hdc(
            Some(addr),
            &["shell", "-b", bundle, "mkdir", "-p", &remote_sysroot],
        );

        // 1. Push large cache-data.pack directly with exact byte-size verification,
        //    skipping re-transfer when the sandbox already holds the identical intact pack.
        //    Note: HarmonyOS `sharefs` (`shell -b`) denies `rename()` (`mv`) with EACCES,
        //    so we write directly to `cache-data.pack` and verify `remote_size == local_size`.
        let data_pack = sysroot.join("cache-data.pack");
        if data_pack.is_file() {
            let local_size = fs::metadata(&data_pack).map(|m| m.len()).unwrap_or(0);
            let remote = format!("{remote_sysroot}/cache-data.pack");
            let _ = self.run_hdc(
                Some(addr),
                &[
                    "shell",
                    "-b",
                    bundle,
                    &format!("rm -f '{remote_sysroot}/cache-data.pack.tmp'"),
                ],
            );
            let local_meta = fs::read_to_string(sysroot.join("cache-data.pack.json")).ok();
            let remote_size = self.remote_file_size(addr, bundle, &remote);
            let remote_meta = self
                .run_hdc(
                    Some(addr),
                    &[
                        "shell",
                        "-b",
                        bundle,
                        &format!("cat '{remote_sysroot}/cache-data.pack.json' 2>/dev/null"),
                    ],
                )
                .ok();
            let already_intact = local_size > 64
                && remote_size == Some(local_size)
                && match (&local_meta, &remote_meta) {
                    (Some(l), Some(r)) => l.trim() == r.trim(),
                    (None, _) => true,
                    (Some(_), None) => false,
                };
            if already_intact {
                self.push_log(format!(
                    "cache-data.pack already intact in {remote_sysroot} ({local_size} bytes), skipping re-transfer"
                ));
            } else {
                self.set_progress(96, "正在同步 cache-data.pack...");
                let lstr = data_pack.to_string_lossy().to_string();
                let out =
                    self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote])?;
                if out.contains("[Fail]") {
                    return Err(format!("推送 {remote} 失败: {}", out.trim()));
                }
                let got_size = self.remote_file_size(addr, bundle, &remote).unwrap_or(0);
                if local_size == 0 || got_size != local_size {
                    return Err(format!(
                        "推送 cache-data.pack 不完整（预期 {local_size} 字节，实际 {got_size} 字节），请重试"
                    ));
                }
                self.push_log(format!("synced {remote} ({got_size} bytes verified)"));
            }
        }

        // 2. Pack all remaining sysroot files into a single uncompressed ustar archive so
        //    hundreds of framework/LaunchDaemon files transfer in one HDC roundtrip.
        if !small_files.is_empty() {
            let work = self.work_dir().join("env");
            fs::create_dir_all(&work).map_err(|e| e.to_string())?;
            let tar_local = work.join("sysroot-files.tar");
            self.set_progress(
                97,
                format!("正在打包 {} 个系统资源文件...", small_files.len()),
            );
            let tar_ok = write_uncompressed_ustar(&tar_local, &small_files).is_ok();
            let mut extracted = false;
            if tar_ok {
                self.set_progress(98, "正在推送并解压系统资源包...");
                let lstr = tar_local.to_string_lossy().to_string();
                let remote_tar = format!("{remote_sysroot}/sysroot-files.tar");
                let send_out =
                    self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote_tar]);
                let _ = fs::remove_file(&tar_local);
                if let Ok(out) = send_out {
                    if !out.contains("[Fail]") {
                        let untar_cmd = format!(
                            "tar -xmof '{remote_tar}' -C '{remote_sysroot}' 2>&1 && rm -f '{remote_tar}' && echo HM_TAR_OK"
                        );
                        let untar = self.run_hdc(
                            Some(addr),
                            &["shell", "-b", bundle, &untar_cmd],
                        );
                        if let Ok(u) = untar {
                            if !u.contains("[Fail]") && u.contains("HM_TAR_OK") {
                                extracted = true;
                            }
                        }
                        if !extracted {
                            let _ = self.run_hdc(
                                Some(addr),
                                &["shell", "-b", bundle, &format!("rm -f '{remote_tar}'")],
                            );
                        }
                    }
                }
            }
            if !extracted {
                let total = small_files.len().max(1);
                for (idx, (local, rel)) in small_files.into_iter().enumerate() {
                    if idx % 10 == 0 || idx + 1 == total {
                        let pct = 97u8.saturating_add(((idx * 2) / total) as u8).min(99);
                        let leaf = local
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("file");
                        self.set_progress(pct, format!("正在同步系统资源 ({}/{total}): {leaf}", idx + 1));
                    }
                    let remote = format!("{remote_sysroot}/{rel}");
                    if let Some(parent) = Path::new(&remote).parent() {
                        let pstr = parent.to_string_lossy().to_string();
                        let _ = self.run_hdc(Some(addr), &["shell", "-b", bundle, "mkdir", "-p", &pstr]);
                    }
                    let lstr = local.to_string_lossy().to_string();
                    let out = self.run_hdc(Some(addr), &["file", "send", "-b", bundle, &lstr, &remote])?;
                    if out.contains("[Fail]") {
                        return Err(format!("推送 {remote} 失败: {}", out.trim()));
                    }
                }
            }
        }
        Ok(())
    }

    fn run_install_system_apps_with_progress(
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

    fn uninstall_duplicate_guest_modules(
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

    fn run_install_ipa_inner(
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
    fn stage_guest_hap_for_vpm(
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

    fn probe_device_jb_installed(&self, addr: &str, bundle: &str) -> bool {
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

    fn run_import_sileo_deb(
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

    fn run_set_sileo_enabled(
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

    fn run_set_tweaks_enabled(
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

    fn refresh_existing_jb_runtime_on_device(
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

    fn pull_device_plist_dir(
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
    ) -> Result<SimFeatureFlags, String> {
        let model = device_model.trim().to_string();
        let scale = normalize_render_scale(render_scale);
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
        };
        if connected && !addr.is_empty() {
            self.sync_feature_flags_to_device(&addr, &bundle, &flags)?;
            self.sync_reduce_transparency_to_device(&addr, &bundle, reduce_transparency)?;
        }
        Ok(flags)
    }

    fn probe_reduce_transparency(&self, addr: &str, bundle: &str) -> Option<bool> {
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

    fn sync_reduce_transparency_to_device(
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

    fn sync_feature_flags_to_device(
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
    fn sync_jailbreak_state_to_device(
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

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedLogInfo {
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub line_count: usize,
    pub hdc_connected: bool,
}

fn local_cpu_isa_summary() -> String {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    #[cfg(all(target_arch = "aarch64", target_os = "linux"))]
    {
        extern "C" {
            fn getauxval(r#type: std::ffi::c_ulong) -> std::ffi::c_ulong;
        }
        const AT_HWCAP: std::ffi::c_ulong = 16;
        const AT_HWCAP2: std::ffi::c_ulong = 26;
        let hc = unsafe { getauxval(AT_HWCAP) } as u64;
        let hc2 = unsafe { getauxval(AT_HWCAP2) } as u64;
        let bit = |v: u64, n: u32| -> u8 { ((v >> n) & 1) as u8 };
        // Bit positions from <asm/hwcap.h> (aarch64-linux-ohos):
        // HWCAP:  8=ATOMICS(LSE) 13=JSCVT 14=FCMA 15=LRCPC 20=ASIMDDP 24=DIT 26=ILRCPC 27=FLAGM 30=PACA 31=PACG
        // HWCAP2: 7=FLAGM2 8=FRINT 17=BTI
        format!(
            "cpu.cores: {cores}  AT_HWCAP=0x{hc:x}  AT_HWCAP2=0x{hc2:x}\ncpu.isa: lse={} jscvt={} fcma={} lrcpc={} dotprod={} dit={} lrcpc2={} flagm={} paca={} pacg={} flagm2={} frint={} bti={}",
            bit(hc, 8),
            bit(hc, 13),
            bit(hc, 14),
            bit(hc, 15),
            bit(hc, 20),
            bit(hc, 24),
            bit(hc, 26),
            bit(hc, 27),
            bit(hc, 30),
            bit(hc, 31),
            bit(hc2, 7),
            bit(hc2, 8),
            bit(hc2, 17),
        )
    }
    #[cfg(not(all(target_arch = "aarch64", target_os = "linux")))]
    {
        format!("cpu.cores: {cores}  arch: {}", std::env::consts::ARCH)
    }
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Format current time in UTC+8 (`YYYYMMDD-HHMMSS`) without external date crates.
fn format_local_like_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .saturating_add(8 * 3600);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hh = rem / 3600;
    let mm = (rem % 3600) / 60;
    let ss = rem % 60;
    // Howard Hinnant civil-from-days algorithm
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

fn collect_rel_files_recursive(dir: &Path, sysroot: &Path, out: &mut Vec<(PathBuf, String)>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rel_files_recursive(&path, sysroot, out);
        } else if path.is_file() {
            if let Ok(rel) = path.strip_prefix(sysroot) {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                out.push((path, rel_str));
            }
        }
    }
}

fn write_uncompressed_ustar(tar_path: &Path, files: &[(PathBuf, String)]) -> Result<(), String> {
    use std::io::Write;
    let out_file = fs::File::create(tar_path).map_err(|e| e.to_string())?;
    let mut w = std::io::BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    for (src, rel) in files {
        let meta = fs::metadata(src).map_err(|e| e.to_string())?;
        let size = meta.len();
        let rel_bytes = rel.as_bytes();
        let (prefix, name) = if rel_bytes.len() <= 100 {
            (&[][..], rel_bytes)
        } else {
            // Split at a '/' boundary so prefix <= 155 and name <= 100 (POSIX ustar).
            let mut split_at = None;
            for (idx, &b) in rel_bytes.iter().enumerate() {
                if b == b'/' && idx <= 155 && rel_bytes.len() - idx - 1 <= 100 {
                    split_at = Some(idx);
                }
            }
            let Some(pos) = split_at else {
                return Err(format!("tar path exceeds ustar limit: {rel}"));
            };
            (&rel_bytes[..pos], &rel_bytes[pos + 1..])
        };

        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name);
        hdr[100..108].copy_from_slice(b"0000644\0");
        hdr[108..116].copy_from_slice(b"0000000\0");
        hdr[116..124].copy_from_slice(b"0000000\0");
        let size_oct = format!("{:011o}\0", size);
        hdr[124..136].copy_from_slice(size_oct.as_bytes());
        hdr[136..148].copy_from_slice(b"00000000000\0");
        hdr[148..156].fill(b' ');
        hdr[156] = b'0';
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        if !prefix.is_empty() {
            hdr[345..345 + prefix.len()].copy_from_slice(prefix);
        }
        let cksum: u32 = hdr.iter().map(|&b| b as u32).sum();
        let cksum_oct = format!("{:06o}\0 ", cksum);
        hdr[148..156].copy_from_slice(cksum_oct.as_bytes());

        w.write_all(&hdr).map_err(|e| e.to_string())?;
        let mut src_f = fs::File::open(src).map_err(|e| e.to_string())?;
        let copied = std::io::copy(&mut src_f, &mut w).map_err(|e| e.to_string())?;
        if copied != size {
            return Err(format!("short read while tarring {rel}"));
        }
        let rem = (size % 512) as usize;
        if rem != 0 {
            let pad = [0u8; 512];
            w.write_all(&pad[..512 - rem]).map_err(|e| e.to_string())?;
        }
    }
    w.write_all(&[0u8; 1024]).map_err(|e| e.to_string())?;
    w.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn decode_base64_loose(input: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            _ => continue,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    out
}

fn parse_df_k_avail(out: &str) -> Option<u64> {
    for line in out.lines().skip(1) {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 4 {
            if let Ok(kb) = cols[3].parse::<u64>() {
                return Some(kb.saturating_mul(1024));
            }
        }
    }
    None
}

fn parse_all_guest_bundle_modules(dump: &str) -> Vec<(String, String)> {
    let Some(start) = dump.find('{') else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&dump[start..]) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(modules) = root.get("hapModuleInfos").and_then(|v| v.as_array()) {
        for m in modules {
            let name = m.get("moduleName").and_then(|v| v.as_str()).unwrap_or("");
            if !name.starts_with("guest_") {
                continue;
            }
            if let Some(metas) = m.get("metadata").and_then(|v| v.as_array()) {
                for meta in metas {
                    if meta.get("name").and_then(|v| v.as_str()) == Some("harmonios.guest") {
                        if let Some(val_str) = meta.get("value").and_then(|v| v.as_str()) {
                            if let Ok(g) = serde_json::from_str::<Value>(val_str) {
                                let bid = g["bundleId"].as_str().unwrap_or("").trim();
                                if !bid.is_empty() {
                                    out.push((name.to_string(), bid.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

fn parse_bm_dump(
    dump: &str,
    expected_cache_mod: &str,
    expected_systm_mod: &str,
) -> (u32, bool, bool, bool, bool) {
    let start = match dump.find('{') {
        Some(idx) => idx,
        None => return (0, false, false, false, false),
    };
    let Ok(root) = serde_json::from_str::<Value>(&dump[start..]) else {
        return (0, false, false, false, false);
    };
    let version_code = root
        .get("versionCode")
        .and_then(|v| v.as_u64())
        .or_else(|| {
            root.get("applicationInfo")
                .and_then(|a| a.get("versionCode"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0) as u32;
    let mut has_launcher = false;
    let mut has_runtime = false;
    let mut has_ioscache = false;
    let mut has_iossystm = false;

    if let Some(modules) = root.get("hapModuleInfos").and_then(|v| v.as_array()) {
        for m in modules {
            let name = m.get("moduleName").and_then(|v| v.as_str()).unwrap_or("");
            if name == "harmonios" {
                has_launcher = true;
            } else if name == "hmruntime" {
                has_runtime = true;
            }
            if name == expected_cache_mod {
                has_ioscache = true;
            }
            if name == expected_systm_mod {
                has_iossystm = true;
            }
        }
    }
    (
        version_code,
        has_launcher,
        has_runtime,
        has_ioscache,
        has_iossystm,
    )
}

#[cfg(test)]
mod tests {
    use super::OhosInstallerEngine;

    #[test]
    fn extract_tar_dir_conflicts_parses_and_validates_paths() {
        let out = "tar: can't remove: Library/Application Support: Is a directory\n\
                   tar: can't remove: ./var/mobile/Library: Is a directory\n\
                   tar: can't remove: ../escape: Is a directory\n\
                   tar: can't remove: /abs/path: Is a directory\n\
                   tar: can't remove: bad'quote: Is a directory\n\
                   tar: had errors\n\
                   HM_TAR_ERR rc=1\n";
        assert_eq!(
            OhosInstallerEngine::extract_tar_dir_conflicts(out),
            vec![
                "Library/Application Support".to_string(),
                "var/mobile/Library".to_string(),
            ]
        );
    }
}
