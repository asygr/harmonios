//! On-device HarmonyOS Installer engine (pure Rust).
//!
//! Combines:
//! - `muka-hdc` (TCP-only embedded HDC client for local wireless debugging)
//! - `harmonios-converter` (IPSW import, AOT ELF generation, zero-hvigor HAP/HSP repacking)
//! - `hapsigner` (`native_sign.rs`) + Huawei AGC OAuth auto-signing (`huawei_sign.rs`)
//!
//! All long-running operations run on background worker threads and publish live
//! progress/log snapshots via JSON so ArkTS UI never blocks.

use harmonios_installer_core::huawei_sign::HuaweiAuthStatus;
use harmonios_converter::toolkit::hap_repack::{
    vm_slot_cache_ext_module, vm_slot_hsp_modules, SigningMaterial,
};
use harmonios_converter::toolkit::ios_system_prep::RootfsBrowser;
use crate::jailbreak::JailbreakStatus;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, OnceLock};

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

fn normalize_custom_dimension(v: u32) -> u32 {
    if v == 0 {
        0
    } else {
        v.clamp(320, 4096)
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
    pub custom_resolution_enabled: bool,
    #[serde(default)]
    pub custom_width: u32,
    #[serde(default)]
    pub custom_height: u32,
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
    #[serde(default)]
    pub custom_resolution_enabled: bool,
    #[serde(default)]
    pub custom_width: u32,
    #[serde(default)]
    pub custom_height: u32,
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
    pub iossystm_prune_version: String,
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
    #[serde(default)]
    pub iossystm_update_available: bool,
    #[serde(default)]
    pub expected_iossystm_version: String,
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
}

mod apps_ipa;
mod device;
mod hdc_jobs;
mod import_ipsw;
mod jailbreak_flags;
mod sync_push;
mod updates;
mod util;

pub use util::ExportedLogInfo;
