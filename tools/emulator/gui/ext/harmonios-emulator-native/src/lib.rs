//! Embedded Rust native module bridging the `nsh` Mirroring GUI to the
//! shared `harmonios_runtime::host::{DeviceProfile, EmulatorSession}` kernel
//! and live `hm-emulator --mode vpm` guest frame streaming.

use harmonios_runtime::host::{
    DeviceProfile, EmulatorSession, ExecutionMode, HubRelayClient, HubRequest, HubResponse,
};
use nsh_core::prelude::*;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceRecord {
    id: String,
    #[serde(default)]
    udid: String,
    name: String,
    model: String,
    profile: String,
    os_version: String,
    os_name: String,
    duo_unfolded: bool,
    available: bool,
    data_dir: String,
    created_at: u64,
}

fn make_udid(seed: &str, ts: u64) -> String {
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325 ^ ts;
    let mut h2: u64 = 0x1000_0000_01b3 ^ (ts.rotate_left(17));
    for &b in seed.as_bytes() {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0100_0000_01b3);
        h2 ^= (b as u64).rotate_left(5);
        h2 = h2.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    format!(
        "{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}",
        (h1 >> 32) as u32,
        (h1 >> 16) as u16,
        (h1 as u16) & 0x0fff,
        (((h2 >> 48) as u16) & 0x3fff) | 0x8000,
        h2 & 0x0000_ffff_ffff_ffff
    )
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceStoreData {
    selected_id: String,
    devices: Vec<DeviceRecord>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RuntimeRecord {
    id: String,
    os_name: String,
    os_version: String,
    build_version: String,
    product_type: String,
    ipsw_path: String,
    root_dir: String,
    os_mount: String,
    sysos_mount: String,
    cache_path: String,
    cache_info_path: String,
    ready: bool,
    installed_at: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallState {
    active: bool,
    phase: String,
    progress: f32,
    detail: String,
    error: String,
    runtime_id: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstalledApp {
    name: String,
    bundle_id: String,
    version: String,
    path: String,
    system: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct OfficialIpswItem {
    id: String,
    device_id: String,
    device_name: String,
    category: String,
    os_name: String,
    version: String,
    build_id: String,
    url: String,
    filename: String,
    file_size: u64,
    verified: bool,
    installed: bool,
    downloaded_bytes: u64,
}

fn emulator_data_root() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(".harmonios")
        .join("emulator")
}

fn devices_json_path() -> PathBuf {
    emulator_data_root().join("devices.json")
}

fn runtimes_json_path() -> PathBuf {
    emulator_data_root().join("runtimes.json")
}

fn runtimes_base_dir() -> PathBuf {
    emulator_data_root().join("runtimes")
}

fn downloads_base_dir() -> PathBuf {
    emulator_data_root().join("downloads")
}

fn install_cancel_flag() -> &'static AtomicBool {
    static CANCEL: OnceLock<AtomicBool> = OnceLock::new();
    CANCEL.get_or_init(|| AtomicBool::new(false))
}

fn active_download_child() -> &'static Mutex<Option<Child>> {
    static CHILD: OnceLock<Mutex<Option<Child>>> = OnceLock::new();
    CHILD.get_or_init(|| Mutex::new(None))
}

fn official_ipsw_cache() -> &'static Mutex<Vec<OfficialIpswItem>> {
    static CACHE: OnceLock<Mutex<Vec<OfficialIpswItem>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn curated_official_ipsws() -> Vec<OfficialIpswItem> {
    let raw = [
        (
            "iPhone14,8",
            "iPhone 14 Plus",
            "iphone",
            "iOS",
            "27.3",
            "24C69",
            "https://updates.cdn-apple.com/2026FallFCS/b7ee7ad4-0319-44db-97b7-fdb37260f630/iPhone14,8_27.3_24C69_Restore.ipsw",
            "iPhone14,8_27.3_24C69_Restore.ipsw",
            11_637_652_488u64,
            true,
        ),
        (
            "iPhone19,4",
            "iPhone Duo",
            "duo",
            "iOS",
            "27.3",
            "24C69",
            "https://updates.cdn-apple.com/2026FallFCS/93115af1-9373-4350-9831-bb3913739d1a/iPhone19,4_27.3_24C69_Restore.ipsw",
            "iPhone19,4_27.3_24C69_Restore.ipsw",
            14_397_793_469u64,
            false,
        ),
        (
            "iPhone19,4",
            "iPhone Duo",
            "duo",
            "iOS",
            "27.3.1",
            "24C101",
            "https://updates.cdn-apple.com/2026FallFCS/846e696e-ebd5-4bd7-8099-b33c9361b3a7/iPhone19,4_27.3.1_24C101_Restore.ipsw",
            "iPhone19,4_27.3.1_24C101_Restore.ipsw",
            14_257_948_877u64,
            false,
        ),
        (
            "iPhone14,8",
            "iPhone 14 Plus",
            "iphone",
            "iOS",
            "27.2.1",
            "24B156",
            "https://updates.cdn-apple.com/2026FallFCS/0ec03e65-d2f4-4a62-9710-32e28e126e60/iPhone14,8_27.2.1_24B156_Restore.ipsw",
            "iPhone14,8_27.2.1_24B156_Restore.ipsw",
            11_434_857_900u64,
            false,
        ),
        (
            "Watch7,1",
            "Apple Watch Series 9",
            "watch",
            "watchOS",
            "27.2",
            "24S118",
            "https://updates.cdn-apple.com/2026FallFCS/fullrestores/142-48899/8300757E-0764-4393-ACB8-F3B486BF7D19/Watch7,1_27.2_24S118_Restore.ipsw",
            "Watch7,1_27.2_24S118_Restore.ipsw",
            4_200_000_000u64,
            true,
        ),
    ];

    raw.into_iter()
        .map(
            |(device_id, device_name, category, os_name, version, build_id, url, filename, file_size, verified)| {
                OfficialIpswItem {
                    id: format!("{device_id}-{build_id}"),
                    device_id: device_id.into(),
                    device_name: device_name.into(),
                    category: category.into(),
                    os_name: os_name.into(),
                    version: version.into(),
                    build_id: build_id.into(),
                    url: url.into(),
                    filename: filename.into(),
                    file_size,
                    verified,
                    installed: false,
                    downloaded_bytes: 0,
                }
            },
        )
        .collect()
}

fn fetch_ipsw_me_device(
    device_id: &str,
    device_name: &str,
    category: &str,
    os_name: &str,
) -> Vec<OfficialIpswItem> {
    let url = format!("https://api.ipsw.me/v4/device/{device_id}?type=ipsw");
    let out = match Command::new("curl")
        .args(["-fsSL", "--connect-timeout", "5", "--max-time", "10", &url])
        .output()
    {
        Ok(o) if o.status.success() => o,
        _ => return Vec::new(),
    };
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&out.stdout) else {
        return Vec::new();
    };
    let Some(firmwares) = json.get("firmwares").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for fw in firmwares {
        let version = fw.get("version").and_then(|v| v.as_str()).unwrap_or("");
        let major: u32 = version
            .split('.')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if major < 27 {
            continue;
        }
        let build_id = fw.get("buildid").and_then(|v| v.as_str()).unwrap_or("");
        let dl_url = fw.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if build_id.is_empty() || dl_url.is_empty() {
            continue;
        }
        let file_size = fw.get("filesize").and_then(|v| v.as_u64()).unwrap_or(0);
        let filename = dl_url
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("{device_id}_{version}_{build_id}_Restore.ipsw"));
        items.push(OfficialIpswItem {
            id: format!("{device_id}-{build_id}"),
            device_id: device_id.into(),
            device_name: device_name.into(),
            category: category.into(),
            os_name: os_name.into(),
            version: version.into(),
            build_id: build_id.into(),
            url: dl_url.into(),
            filename,
            file_size,
            verified: false,
            installed: false,
            downloaded_bytes: 0,
        });
    }
    items
}

fn build_official_ipsw_catalog(device_filter: &str, refresh_network: bool) -> Vec<OfficialIpswItem> {
    let mut items = curated_official_ipsws();

    let mut fetched = if refresh_network {
        let targets = [
            ("iPhone14,8", "iPhone 14 Plus", "iphone", "iOS"),
            ("iPhone19,4", "iPhone Duo", "duo", "iOS"),
            ("Watch7,1", "Apple Watch Series 9", "watch", "watchOS"),
            ("AppleTV14,1", "Apple TV 4K (3rd Gen)", "tv", "tvOS"),
        ];
        let mut net = Vec::new();
        for (dev_id, dev_name, cat, os_name) in targets {
            net.extend(fetch_ipsw_me_device(dev_id, dev_name, cat, os_name));
        }
        if let Ok(mut cache) = official_ipsw_cache().lock() {
            *cache = net.clone();
        }
        net
    } else {
        official_ipsw_cache()
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default()
    };

    for item in fetched.drain(..) {
        if !items
            .iter()
            .any(|existing| existing.url == item.url || existing.id == item.id)
        {
            items.push(item);
        }
    }

    let installed_runtimes = runtime_store()
        .lock()
        .map(|r| r.clone())
        .unwrap_or_default();
    let dl_dir = downloads_base_dir();

    for item in &mut items {
        item.installed = installed_runtimes.iter().any(|r| {
            r.ready
                && (r.build_version.eq_ignore_ascii_case(&item.build_id)
                    || (r.os_name.eq_ignore_ascii_case(&item.os_name)
                        && r.os_version == item.version))
        });
        let local_file = dl_dir.join(&item.filename);
        item.downloaded_bytes = std::fs::metadata(&local_file).map(|m| m.len()).unwrap_or(0);
    }

    let filter = device_filter.trim().to_ascii_lowercase();
    if !filter.is_empty() && filter != "all" {
        items.retain(|it| it.category == filter || it.os_name.to_ascii_lowercase() == filter);
    }
    items
}

fn format_bytes(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

fn probe_remote_content_length(url: &str) -> u64 {
    let Ok(out) = Command::new("curl")
        .args(["-sSIL", "--connect-timeout", "8", "--max-time", "12", url])
        .output()
    else {
        return 0;
    };
    if !out.status.success() {
        return 0;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut len = 0u64;
    for line in text.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                if let Ok(parsed) = v.trim().parse::<u64>() {
                    if parsed > 0 {
                        len = parsed;
                    }
                }
            }
        }
    }
    len
}

fn run_download_and_install_worker(url: String, filename: String, expected_bytes: u64) {
    let fail = |msg: String| {
        session().append_log(format!("IPSW download failed: {msg}"));
        set_install_state(false, "Failed", 0.0, msg.clone(), msg, "");
    };

    install_cancel_flag().store(false, Ordering::Release);

    let dl_dir = downloads_base_dir();
    if let Err(err) = std::fs::create_dir_all(&dl_dir) {
        fail(format!("create downloads dir {}: {err}", dl_dir.display()));
        return;
    }
    let safe_name = sanitize_path_component(
        Path::new(&filename)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Restore.ipsw"),
    );
    let dest_path = dl_dir.join(if safe_name.ends_with(".ipsw") {
        safe_name
    } else {
        format!("{safe_name}.ipsw")
    });

    set_install_state(
        true,
        "Connecting to Apple CDN",
        0.02,
        format!("Preparing download for {}...", dest_path.file_name().and_then(|s| s.to_str()).unwrap_or("Restore.ipsw")),
        "",
        "",
    );

    let total_bytes = if expected_bytes > 0 {
        expected_bytes
    } else {
        probe_remote_content_length(&url)
    };

    let existing_bytes = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
    if total_bytes > 0 && existing_bytes == total_bytes {
        session().append_log(format!(
            "Using already-downloaded IPSW: {}",
            dest_path.display()
        ));
        run_install_ipsw_worker(dest_path);
        return;
    }

    let mut cmd = Command::new("curl");
    cmd.args([
        "-L",
        "-f",
        "-sS",
        "--retry",
        "3",
        "--retry-delay",
        "2",
        "-C",
        "-",
        "-o",
    ])
    .arg(&dest_path)
    .arg(&url)
    .stdout(Stdio::null())
    .stderr(Stdio::piped());

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            fail(format!("spawn curl: {err}"));
            return;
        }
    };
    if let Ok(mut slot) = active_download_child().lock() {
        *slot = Some(child);
    }

    let mut last_bytes = existing_bytes;
    let mut last_tick = std::time::Instant::now();
    let mut speed_bps: f64 = 0.0;

    let exit_status = loop {
        if install_cancel_flag().load(Ordering::Acquire) {
            if let Ok(mut slot) = active_download_child().lock() {
                if let Some(mut c) = slot.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            }
            let cur = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
            set_install_state(
                false,
                "Paused",
                if total_bytes > 0 {
                    (cur as f32 / total_bytes as f32).clamp(0.0, 0.99)
                } else {
                    0.0
                },
                format!(
                    "Download paused at {} — click Download & Install to resume",
                    format_bytes(cur)
                ),
                "",
                "",
            );
            return;
        }

        let maybe_done = {
            let mut slot = active_download_child().lock().ok();
            match slot.as_mut().and_then(|s| s.as_mut()) {
                Some(c) => match c.try_wait() {
                    Ok(Some(status)) => {
                        let finished = slot.and_then(|mut s| s.take());
                        let stderr_msg = finished
                            .and_then(|mut ch| ch.stderr.take())
                            .map(|mut err| {
                                let mut buf = String::new();
                                let _ = std::io::Read::read_to_string(&mut err, &mut buf);
                                buf
                            })
                            .unwrap_or_default();
                        Some((status, stderr_msg))
                    }
                    Ok(None) => None,
                    Err(e) => {
                        if let Some(mut s) = slot {
                            s.take();
                        }
                        fail(format!("curl wait error: {e}"));
                        return;
                    }
                },
                None => {
                    fail("download process lost".into());
                    return;
                }
            }
        };

        if let Some(done) = maybe_done {
            break done;
        }

        let cur = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0);
        let dt = last_tick.elapsed().as_secs_f64();
        if dt >= 0.35 {
            let delta = cur.saturating_sub(last_bytes) as f64;
            let inst = delta / dt;
            speed_bps = if speed_bps <= 1.0 {
                inst
            } else {
                speed_bps * 0.6 + inst * 0.4
            };
            last_bytes = cur;
            last_tick = std::time::Instant::now();
        }
        let progress = if total_bytes > 0 {
            (cur as f32 / total_bytes as f32).clamp(0.01, 0.99)
        } else {
            0.15
        };
        let speed_mb = speed_bps / (1024.0 * 1024.0);
        let detail = if total_bytes > 0 {
            format!(
                "{} / {} · {:.1} MB/s",
                format_bytes(cur),
                format_bytes(total_bytes),
                speed_mb
            )
        } else {
            format!("{} downloaded · {:.1} MB/s", format_bytes(cur), speed_mb)
        };
        set_install_state(true, "Downloading Official IPSW", progress, detail, "", "");
        thread::sleep(Duration::from_millis(250));
    };

    let (status, stderr_msg) = exit_status;
    if !status.success() {
        let msg = if stderr_msg.trim().is_empty() {
            format!("curl exited with status {status}")
        } else {
            stderr_msg.trim().to_string()
        };
        fail(msg);
        return;
    }

    session().append_log(format!(
        "Downloaded official Apple IPSW -> {}",
        dest_path.display()
    ));
    run_install_ipsw_worker(dest_path);
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn install_state_lock() -> &'static Mutex<InstallState> {
    static STATE: OnceLock<Mutex<InstallState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(InstallState::default()))
}

fn set_install_state(
    active: bool,
    phase: impl Into<String>,
    progress: f32,
    detail: impl Into<String>,
    error: impl Into<String>,
    runtime_id: impl Into<String>,
) -> InstallState {
    let next = InstallState {
        active,
        phase: phase.into(),
        progress: progress.clamp(0.0, 1.0),
        detail: detail.into(),
        error: error.into(),
        runtime_id: runtime_id.into(),
    };
    if let Ok(mut guard) = install_state_lock().lock() {
        *guard = next.clone();
    }
    next
}

fn app_scan_cache() -> &'static Mutex<HashMap<(String, String), Vec<InstalledApp>>> {
    static CACHE: OnceLock<Mutex<HashMap<(String, String), Vec<InstalledApp>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn read_plist_json_file(path: &Path) -> Option<serde_json::Value> {
    if !path.exists() {
        return None;
    }
    let out = Command::new("plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(path)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn read_zip_plist_json(ipsw: &Path, entry: &str) -> Option<serde_json::Value> {
    let unzip = Command::new("unzip")
        .arg("-p")
        .arg(ipsw)
        .arg(entry)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !unzip.status.success() || unzip.stdout.is_empty() {
        return None;
    }
    let mut plutil = Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    if let Some(mut stdin) = plutil.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(&unzip.stdout);
    }
    let out = plutil.wait_with_output().ok()?;
    if !out.status.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn locate_dyld_cache_in_mounts(sysos_mount: &Path, os_mount: &Path) -> Option<PathBuf> {
    let rels = [
        "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
        "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e",
        "System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64",
        "System/Cryptexes/OS/System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64",
    ];
    for root in [sysos_mount, os_mount] {
        if root.as_os_str().is_empty() || !root.exists() {
            continue;
        }
        for rel in rels {
            let candidate = root.join(rel);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

fn ensure_cache_info_json(cache_path: &Path, target_info_path: &Path) -> Result<PathBuf, String> {
    if target_info_path.exists() {
        return Ok(target_info_path.to_path_buf());
    }
    if let Some(parent) = target_info_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create cache-info dir {}: {e}", parent.display()))?;
    }
    let cache = harmonios_runtime::cache::read(cache_path)
        .map_err(|e| format!("parse dyld_shared_cache {}: {e}", cache_path.display()))?;
    let json = serde_json::to_string_pretty(&cache)
        .map_err(|e| format!("serialize cache-info.json: {e}"))?;
    let tmp = target_info_path.with_extension("json.tmp");
    std::fs::write(&tmp, json)
        .map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, target_info_path)
        .map_err(|e| format!("rename {}: {e}", target_info_path.display()))?;
    Ok(target_info_path.to_path_buf())
}

fn is_mount_populated(mount_point: &Path) -> bool {
    if mount_point.as_os_str().is_empty() || !mount_point.exists() {
        return false;
    }
    mount_point.join("System").exists()
        || mount_point.join("sbin").exists()
        || mount_point.join("usr").exists()
        || std::fs::read_dir(mount_point)
            .ok()
            .and_then(|mut it| it.next())
            .is_some()
}

fn attach_dmg(dmg_path: &Path, mount_point: &Path) -> Result<(), String> {
    if is_mount_populated(mount_point) {
        return Ok(());
    }
    std::fs::create_dir_all(mount_point)
        .map_err(|e| format!("create mountpoint {}: {e}", mount_point.display()))?;
    let out = Command::new("hdiutil")
        .args(["attach", "-nobrowse", "-readonly", "-noverify", "-mountpoint"])
        .arg(mount_point)
        .arg(dmg_path)
        .output()
        .map_err(|e| format!("spawn hdiutil attach: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        return Err(format!(
            "hdiutil attach {} failed: {} {}",
            dmg_path.display(),
            stderr.trim(),
            stdout.trim()
        ));
    }
    Ok(())
}

fn detach_mount(mount_point: &Path) {
    if mount_point.as_os_str().is_empty() || !mount_point.exists() {
        return;
    }
    if is_mount_populated(mount_point) {
        let _ = Command::new("hdiutil")
            .args(["detach", "-force"])
            .arg(mount_point)
            .output();
    }
}

fn detect_imported_ios273_runtime() -> Option<RuntimeRecord> {
    let os_root = std::env::var_os("HM_IOS_OS_ROOTFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_os"));
    let sysos = std::env::var_os("HM_IOS_ROOTFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_sysos"));
    let cache = std::env::var_os("HM_IOS_CACHE")
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| locate_dyld_cache_in_mounts(&sysos, &os_root))?;
    if !cache.exists() {
        return None;
    }

    let sys_ver_plist = read_plist_json_file(
        &os_root.join("System/Library/CoreServices/SystemVersion.plist"),
    );
    let os_version = sys_ver_plist
        .as_ref()
        .and_then(|v| v.get("ProductVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or("27.3")
        .to_string();
    let build_version = sys_ver_plist
        .as_ref()
        .and_then(|v| v.get("ProductBuildVersion"))
        .and_then(|v| v.as_str())
        .unwrap_or("24C69")
        .to_string();
    let raw_product_name = sys_ver_plist
        .as_ref()
        .and_then(|v| v.get("ProductName"))
        .and_then(|v| v.as_str())
        .unwrap_or("iPhone OS");
    let os_name = match raw_product_name {
        "Watch OS" | "watchOS" => "watchOS",
        "Apple TVOS" | "tvOS" => "tvOS",
        "xrOS" | "visionOS" => "visionOS",
        _ => "iOS",
    }
    .to_string();

    let mut info_candidates = Vec::new();
    if let Some(explicit) = std::env::var_os("HM_IOS_CACHE_INFO") {
        info_candidates.push(PathBuf::from(explicit));
    }
    info_candidates.push(PathBuf::from("../../../artifacts/ios273-sysroot/cache-info.json"));
    info_candidates.push(PathBuf::from("../../../../artifacts/ios273-sysroot/cache-info.json"));
    info_candidates.push(PathBuf::from("artifacts/ios273-sysroot/cache-info.json"));
    if let Some(home) = std::env::var_os("HOME") {
        info_candidates.push(
            PathBuf::from(home).join("Development/Harmonios/artifacts/ios273-sysroot/cache-info.json"),
        );
    }
    let fallback_info = runtimes_base_dir()
        .join(format!("imported-{}", build_version.to_ascii_lowercase()))
        .join("cache-info.json");
    let cache_info = info_candidates
        .into_iter()
        .find(|p| p.exists())
        .or_else(|| ensure_cache_info_json(&cache, &fallback_info).ok())?;

    let id = format!("imported-ios-{}", build_version.to_ascii_lowercase());
    Some(RuntimeRecord {
        id,
        os_name,
        os_version,
        build_version,
        product_type: "iPhone (Mounted)".into(),
        ipsw_path: String::new(),
        root_dir: String::new(),
        os_mount: os_root.to_string_lossy().into_owned(),
        sysos_mount: sysos.to_string_lossy().into_owned(),
        cache_path: cache.to_string_lossy().into_owned(),
        cache_info_path: cache_info.to_string_lossy().into_owned(),
        ready: true,
        installed_at: now_unix_secs(),
    })
}

fn find_stored_dmg(root_dir: &Path, kind: &str) -> Option<PathBuf> {
    let dmg_dir = root_dir.join("dmg");
    if !dmg_dir.exists() {
        return None;
    }
    let named = dmg_dir.join(format!("{kind}.dmg"));
    if named.exists() {
        return Some(named);
    }
    // Fallback: inspect any .dmg files in dmg_dir
    let mut dmgs: Vec<PathBuf> = std::fs::read_dir(&dmg_dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("dmg"))
        .collect();
    dmgs.sort();
    if kind == "os" {
        dmgs.into_iter().next()
    } else {
        dmgs.into_iter().nth(1)
    }
}

fn runtime_is_available(rt: &RuntimeRecord) -> bool {
    if rt.root_dir.is_empty() {
        let has_cache = !rt.cache_path.is_empty() && Path::new(&rt.cache_path).exists();
        let has_os = !rt.os_mount.is_empty() && is_mount_populated(Path::new(&rt.os_mount));
        return has_cache && has_os;
    }
    let root = Path::new(&rt.root_dir);
    let has_mounted = !rt.cache_path.is_empty()
        && Path::new(&rt.cache_path).exists()
        && is_mount_populated(Path::new(&rt.os_mount));
    let has_dmg = find_stored_dmg(root, "os").is_some();
    has_mounted || has_dmg
}

fn save_runtimes(runtimes: &[RuntimeRecord]) {
    let path = runtimes_json_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(runtimes) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn refresh_runtimes_vec(runtimes: &mut Vec<RuntimeRecord>) -> bool {
    let mut dirty = false;
    if let Some(imported) = detect_imported_ios273_runtime() {
        if let Some(existing) = runtimes
            .iter_mut()
            .find(|r| r.id == imported.id || (r.root_dir.is_empty() && r.os_mount == imported.os_mount))
        {
            if existing.cache_path != imported.cache_path
                || existing.cache_info_path != imported.cache_info_path
                || !existing.ready
            {
                existing.cache_path = imported.cache_path;
                existing.cache_info_path = imported.cache_info_path;
                existing.os_version = imported.os_version;
                existing.build_version = imported.build_version;
                existing.ready = true;
                dirty = true;
            }
        } else {
            runtimes.insert(0, imported);
            dirty = true;
        }
    }
    for rt in runtimes.iter_mut() {
        let next_ready = runtime_is_available(rt);
        if rt.ready != next_ready {
            rt.ready = next_ready;
            dirty = true;
        }
    }
    dirty
}

fn load_runtimes() -> Vec<RuntimeRecord> {
    let path = runtimes_json_path();
    let mut runtimes = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<RuntimeRecord>>(&raw).ok())
        .unwrap_or_default();
    if refresh_runtimes_vec(&mut runtimes) || !path.exists() {
        save_runtimes(&runtimes);
    }
    runtimes
}

fn runtime_store() -> &'static Mutex<Vec<RuntimeRecord>> {
    static STORE: OnceLock<Mutex<Vec<RuntimeRecord>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(load_runtimes()))
}

fn find_matching_runtime_in<'a>(
    runtimes: &'a [RuntimeRecord],
    os_name: &str,
    os_version: &str,
) -> Option<&'a RuntimeRecord> {
    let ver = os_version.trim();
    let matches_ver = |r: &RuntimeRecord| -> bool {
        if !r.ready {
            return false;
        }
        if ver.is_empty() {
            return true;
        }
        r.os_version == ver
            || r.build_version.eq_ignore_ascii_case(ver)
            || ver.starts_with(&r.os_version)
            || r.os_version.starts_with(ver)
    };
    runtimes
        .iter()
        .find(|r| matches_ver(r) && r.os_name.eq_ignore_ascii_case(os_name))
        .or_else(|| runtimes.iter().find(|r| matches_ver(r)))
}

fn has_ready_runtime_for(os_name: &str, os_version: &str) -> bool {
    if let Ok(rts) = runtime_store().lock() {
        return find_matching_runtime_in(&rts, os_name, os_version).is_some();
    }
    os_version.starts_with("27.3") && detect_ios273_boot_assets().is_some()
}

fn sync_device_availability_with_runtimes(runtimes: &[RuntimeRecord]) {
    if let Ok(mut store) = device_store().lock() {
        let mut dirty = false;
        for dev in &mut store.devices {
            let next = find_matching_runtime_in(runtimes, &dev.os_name, &dev.os_version).is_some();
            if dev.available != next {
                dev.available = next;
                dirty = true;
            }
        }
        if dirty {
            save_device_store(&store);
        }
    }
}

fn seed_device_data_dir(data_dir: &Path) {
    for rel in [
        "private/var/tmp",
        "private/var/mobile/Library/Preferences",
        "private/var/mobile/Library/Caches",
        "private/var/mobile/Library/Caches/MappedImageCache",
        "private/var/mobile/Library/Caches/com.apple.springboard",
        "private/var/mobile/Library/SpringBoard",
        "private/var/mobile/Library/FrontBoard",
        "private/var/mobile/Library/Application Support",
        "private/var/mobile/Library/MobileContainerManager",
        "private/var/mobile/Library/UserConfigurationProfiles",
        "private/var/mobile/Library/UserNotifications",
        "private/var/mobile/Library/UserNotificationsUI",
        "private/var/mobile/Library/ManagedAppPrivacy",
        "private/var/containers/Data/Application",
        "private/var/containers/Data/System",
        "private/var/containers/Shared/SystemGroup",
        "private/var/root/Library/Caches",
        "private/var/root/Library/Preferences",
        "private/etc",
        "Library",
    ] {
        let _ = std::fs::create_dir_all(data_dir.join(rel));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        for (link, target) in [
            ("var", "private/var"),
            ("tmp", "private/var/tmp"),
            ("etc", "private/etc"),
        ] {
            let p = data_dir.join(link);
            if !p.exists() && p.symlink_metadata().is_err() {
                let _ = symlink(target, &p);
            }
        }
    }
}

fn ensure_runtime_boot_assets(
    rt: &mut RuntimeRecord,
    device_data_dir: Option<&Path>,
) -> Result<BootAssets, String> {
    let os_mount = PathBuf::from(&rt.os_mount);
    let sysos_mount = PathBuf::from(&rt.sysos_mount);

    // Auto-mount managed runtime DMGs if they were detached after a reboot.
    if !rt.root_dir.is_empty() {
        let root_dir = PathBuf::from(&rt.root_dir);
        if !is_mount_populated(&os_mount) {
            if let Some(os_dmg) = find_stored_dmg(&root_dir, "os") {
                attach_dmg(&os_dmg, &os_mount)?;
            }
        }
        if !rt.sysos_mount.is_empty() && !is_mount_populated(&sysos_mount) {
            if let Some(sysos_dmg) = find_stored_dmg(&root_dir, "sysos") {
                attach_dmg(&sysos_dmg, &sysos_mount)?;
            }
        }
    }

    let cache = if !rt.cache_path.is_empty() && Path::new(&rt.cache_path).exists() {
        PathBuf::from(&rt.cache_path)
    } else {
        locate_dyld_cache_in_mounts(&sysos_mount, &os_mount).ok_or_else(|| {
            format!(
                "dyld_shared_cache not found in {} or {}",
                sysos_mount.display(),
                os_mount.display()
            )
        })?
    };
    rt.cache_path = cache.to_string_lossy().into_owned();

    let cache_info = if !rt.cache_info_path.is_empty() && Path::new(&rt.cache_info_path).exists() {
        PathBuf::from(&rt.cache_info_path)
    } else {
        let target = if !rt.root_dir.is_empty() {
            PathBuf::from(&rt.root_dir).join("cache-info.json")
        } else {
            runtimes_base_dir()
                .join(format!("imported-{}", rt.build_version.to_ascii_lowercase()))
                .join("cache-info.json")
        };
        ensure_cache_info_json(&cache, &target)?
    };
    rt.cache_info_path = cache_info.to_string_lossy().into_owned();

    let launchd = [os_mount.join("sbin/launchd"), sysos_mount.join("sbin/launchd")]
        .into_iter()
        .find(|p| p.exists())
        .ok_or_else(|| format!("sbin/launchd not found in {}", os_mount.display()))?;

    let mut rootfs = Vec::new();
    if let Some(data_dir) = device_data_dir {
        seed_device_data_dir(data_dir);
        rootfs.push(data_dir.to_path_buf());
    }
    let var_overlay = PathBuf::from("/tmp/hm_ios273_var");
    if var_overlay.exists()
        && (rt.id.starts_with("imported-") || rt.os_mount == "/tmp/hm_ios273_os")
    {
        rootfs.push(var_overlay);
    }
    if os_mount.exists() {
        rootfs.push(os_mount);
    }
    if !rt.sysos_mount.is_empty() && sysos_mount.exists() && sysos_mount != PathBuf::from(&rt.os_mount) {
        rootfs.push(sysos_mount);
    }

    Ok(BootAssets {
        launchd,
        cache,
        cache_info,
        rootfs,
    })
}

fn sanitize_path_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '_' })
        .collect();
    if cleaned.is_empty() {
        format!("rt-{}", now_unix_secs())
    } else {
        cleaned
    }
}

fn extract_dmg_member_from_ipsw(ipsw: &Path, member: &str, dest_path: &Path) -> Result<(), String> {
    if let Some(parent) = dest_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dmg dir {}: {e}", parent.display()))?;
    }
    let tmp_dir = dest_path
        .parent()
        .unwrap_or_else(|| Path::new("/tmp"))
        .join("_extract_tmp");
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir)
        .map_err(|e| format!("create temp dir {}: {e}", tmp_dir.display()))?;

    let out = Command::new("unzip")
        .args(["-o", "-j"])
        .arg(ipsw)
        .arg(member)
        .arg("-d")
        .arg(&tmp_dir)
        .output()
        .map_err(|e| format!("spawn unzip: {e}"))?;
    if !out.status.success() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("unzip {member} failed: {}", stderr.trim()));
    }

    let extracted_name = Path::new(member)
        .file_name()
        .ok_or_else(|| format!("invalid ZIP member path: {member}"))?;
    let extracted = tmp_dir.join(extracted_name);
    if !extracted.exists() {
        let _ = std::fs::remove_dir_all(&tmp_dir);
        return Err(format!("extracted member {} not found", extracted.display()));
    }

    if member.ends_with(".aea") {
        let aea_out = Command::new("aea")
            .args(["decrypt", "-i"])
            .arg(&extracted)
            .arg("-o")
            .arg(dest_path)
            .output();
        let _ = std::fs::remove_dir_all(&tmp_dir);
        match aea_out {
            Ok(res) if res.status.success() && dest_path.exists() => return Ok(()),
            Ok(res) => {
                let stderr = String::from_utf8_lossy(&res.stderr);
                return Err(format!(
                    "{member} is AEA-encrypted and could not be decrypted automatically: {}",
                    stderr.trim()
                ));
            }
            Err(e) => {
                return Err(format!(
                    "{member} is AEA-encrypted and macOS `aea` tool failed: {e}"
                ));
            }
        }
    }

    if dest_path.exists() {
        let _ = std::fs::remove_file(dest_path);
    }
    std::fs::rename(&extracted, dest_path)
        .map_err(|e| format!("move {} -> {}: {e}", extracted.display(), dest_path.display()))?;
    let _ = std::fs::remove_dir_all(&tmp_dir);
    Ok(())
}

fn find_largest_dmg_in_ipsw(ipsw: &Path) -> Option<String> {
    let out = Command::new("unzip").args(["-l"]).arg(ipsw).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut best: Option<(u64, String)> = None;
    for line in text.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            if let Ok(size) = parts[0].parse::<u64>() {
                let name = parts[3..].join(" ");
                if name.ends_with(".dmg") || name.ends_with(".dmg.aea") {
                    if best.as_ref().map(|(s, _)| size > *s).unwrap_or(true) {
                        best = Some((size, name));
                    }
                }
            }
        }
    }
    best.map(|(_, name)| name)
}

fn run_install_ipsw_worker(ipsw_path: PathBuf) {
    let fail = |msg: String| {
        session().append_log(format!("IPSW install failed: {msg}"));
        set_install_state(false, "Failed", 0.0, msg.clone(), msg, "");
    };

    set_install_state(
        true,
        "Reading IPSW manifest",
        0.08,
        format!("Inspecting {}", ipsw_path.display()),
        "",
        "",
    );

    let manifest = read_zip_plist_json(&ipsw_path, "BuildManifest.plist");
    let restore = read_zip_plist_json(&ipsw_path, "Restore.plist");
    if manifest.is_none() && restore.is_none() {
        fail("Not a valid .ipsw archive: missing BuildManifest.plist and Restore.plist".into());
        return;
    }

    let os_version = manifest
        .as_ref()
        .and_then(|v| v.get("ProductVersion"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            restore
                .as_ref()
                .and_then(|v| v.get("ProductVersion"))
                .and_then(|v| v.as_str())
        })
        .unwrap_or("unknown")
        .to_string();

    let build_version = manifest
        .as_ref()
        .and_then(|v| v.get("ProductBuildVersion"))
        .and_then(|v| v.as_str())
        .or_else(|| {
            restore
                .as_ref()
                .and_then(|v| v.get("ProductBuildVersion"))
                .and_then(|v| v.as_str())
        })
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            ipsw_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("custom")
                .to_string()
        });

    let product_type = manifest
        .as_ref()
        .and_then(|v| v.get("SupportedProductTypes"))
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .or_else(|| {
            restore
                .as_ref()
                .and_then(|v| v.get("SupportedProductTypes"))
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .and_then(|v| v.as_str())
        })
        .unwrap_or("iPhone")
        .to_string();

    let os_name = if product_type.starts_with("Watch") {
        "watchOS"
    } else if product_type.starts_with("AppleTV") {
        "tvOS"
    } else if product_type.starts_with("RealityDevice") {
        "visionOS"
    } else if product_type.starts_with("iPad") {
        "iPadOS"
    } else {
        "iOS"
    }
    .to_string();

    let mut os_dmg_member: Option<String> = None;
    let mut sysos_dmg_member: Option<String> = None;

    if let Some(identities) = manifest
        .as_ref()
        .and_then(|v| v.get("BuildIdentities"))
        .and_then(|v| v.as_array())
    {
        for identity in identities {
            let Some(m) = identity.get("Manifest") else {
                continue;
            };
            if os_dmg_member.is_none() {
                os_dmg_member = m
                    .get("OS")
                    .and_then(|o| o.get("Info"))
                    .and_then(|i| i.get("Path"))
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string());
            }
            if sysos_dmg_member.is_none() {
                sysos_dmg_member = m
                    .get("Cryptex1,SystemOS")
                    .and_then(|o| o.get("Info"))
                    .and_then(|i| i.get("Path"))
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string());
            }
            if os_dmg_member.is_some() && sysos_dmg_member.is_some() {
                break;
            }
        }
    }

    if os_dmg_member.is_none() {
        os_dmg_member = restore
            .as_ref()
            .and_then(|v| v.get("SystemRestoreImages"))
            .and_then(|s| s.get("User"))
            .and_then(|u| u.as_str())
            .map(|s| s.to_string())
            .or_else(|| find_largest_dmg_in_ipsw(&ipsw_path));
    }

    let Some(os_member) = os_dmg_member else {
        fail("Could not locate Root OS DMG inside .ipsw archive".into());
        return;
    };

    let build_dir_name = sanitize_path_component(&build_version);
    let runtime_id = format!(
        "{}-{}-{}",
        os_name.to_ascii_lowercase(),
        sanitize_path_component(&os_version),
        build_dir_name.to_ascii_lowercase()
    );
    let root_dir = runtimes_base_dir().join(&build_dir_name);
    let dmg_dir = root_dir.join("dmg");
    let os_mount = root_dir.join("mounts").join("os");
    let sysos_mount = root_dir.join("mounts").join("sysos");

    // Detach any prior mounts in this build directory before overwriting DMGs.
    detach_mount(&os_mount);
    detach_mount(&sysos_mount);

    set_install_state(
        true,
        "Extracting Root OS DMG",
        0.22,
        format!("Extracting {os_member} for {os_name} {os_version} ({build_version})..."),
        "",
        &runtime_id,
    );
    let os_dmg_dest = dmg_dir.join("os.dmg");
    if let Err(err) = extract_dmg_member_from_ipsw(&ipsw_path, &os_member, &os_dmg_dest) {
        fail(err);
        return;
    }

    let mut has_sysos = false;
    if let Some(sysos_member) = sysos_dmg_member.filter(|m| m != &os_member) {
        set_install_state(
            true,
            "Extracting SystemOS Cryptex DMG",
            0.52,
            format!("Extracting {sysos_member}..."),
            "",
            &runtime_id,
        );
        let sysos_dmg_dest = dmg_dir.join("sysos.dmg");
        if let Err(err) = extract_dmg_member_from_ipsw(&ipsw_path, &sysos_member, &sysos_dmg_dest) {
            fail(err);
            return;
        }
        has_sysos = true;
    }

    set_install_state(
        true,
        "Mounting Root OS image",
        0.74,
        format!("Attaching {} -> {}", os_dmg_dest.display(), os_mount.display()),
        "",
        &runtime_id,
    );
    if let Err(err) = attach_dmg(&os_dmg_dest, &os_mount) {
        fail(err);
        return;
    }

    if has_sysos {
        let sysos_dmg_dest = dmg_dir.join("sysos.dmg");
        set_install_state(
            true,
            "Mounting SystemOS Cryptex",
            0.82,
            format!(
                "Attaching {} -> {}",
                sysos_dmg_dest.display(),
                sysos_mount.display()
            ),
            "",
            &runtime_id,
        );
        if let Err(err) = attach_dmg(&sysos_dmg_dest, &sysos_mount) {
            fail(err);
            return;
        }
    }

    set_install_state(
        true,
        "Indexing dyld_shared_cache",
        0.90,
        "Locating dyld_shared_cache and generating cache-info.json...",
        "",
        &runtime_id,
    );
    let effective_sysos = if has_sysos {
        sysos_mount.clone()
    } else {
        PathBuf::new()
    };
    let cache_path = locate_dyld_cache_in_mounts(&effective_sysos, &os_mount);
    let (cache_path_str, cache_info_str, ready) = match cache_path {
        Some(cp) => {
            let info_dest = root_dir.join("cache-info.json");
            match ensure_cache_info_json(&cp, &info_dest) {
                Ok(ip) => (
                    cp.to_string_lossy().into_owned(),
                    ip.to_string_lossy().into_owned(),
                    true,
                ),
                Err(err) => {
                    fail(err);
                    return;
                }
            }
        }
        None => {
            fail("Mounted IPSW images do not contain a dyld_shared_cache_arm64e".into());
            return;
        }
    };

    let record = RuntimeRecord {
        id: runtime_id.clone(),
        os_name: os_name.clone(),
        os_version: os_version.clone(),
        build_version: build_version.clone(),
        product_type,
        ipsw_path: ipsw_path.to_string_lossy().into_owned(),
        root_dir: root_dir.to_string_lossy().into_owned(),
        os_mount: os_mount.to_string_lossy().into_owned(),
        sysos_mount: if has_sysos {
            sysos_mount.to_string_lossy().into_owned()
        } else {
            String::new()
        },
        cache_path: cache_path_str,
        cache_info_path: cache_info_str,
        ready,
        installed_at: now_unix_secs(),
    };

    if let Ok(mut runtimes) = runtime_store().lock() {
        runtimes.retain(|r| r.id != record.id);
        runtimes.push(record);
        save_runtimes(&runtimes);
        sync_device_availability_with_runtimes(&runtimes);
    }

    if let Ok(mut cache) = app_scan_cache().lock() {
        cache.clear();
    }

    let done_msg = format!("Installed {os_name} {os_version} ({build_version})");
    session().append_log(done_msg.clone());
    set_install_state(false, "Installed", 1.0, done_msg, "", runtime_id);
}

fn scan_apps_in_mounts(os_mount: &str, sysos_mount: &str) -> Vec<InstalledApp> {
    let key = (os_mount.to_string(), sysos_mount.to_string());
    if let Ok(cache) = app_scan_cache().lock() {
        if let Some(hit) = cache.get(&key) {
            return hit.clone();
        }
    }

    // Fast path via system python3 plistlib (reads 200+ binary Info.plists in ~0.25s).
    let py_script = r#"
import glob, json, os, plistlib, sys
roots = [r for r in sys.argv[1:] if r and os.path.isdir(r)]
seen = set()
apps = []
patterns = []
for r in roots:
    patterns.append(os.path.join(r, "System", "Library", "CoreServices", "SpringBoard.app"))
    patterns.append(os.path.join(r, "Applications", "*.app"))
    patterns.append(os.path.join(r, "System", "Applications", "*.app"))
for pat in patterns:
    for app_dir in sorted(glob.glob(pat)):
        if not os.path.isdir(app_dir):
            continue
        info_path = os.path.join(app_dir, "Info.plist")
        name = os.path.basename(app_dir)[:-4]
        bundle_id = ""
        version = ""
        if os.path.isfile(info_path):
            try:
                with open(info_path, "rb") as f:
                    d = plistlib.load(f)
                name = str(d.get("CFBundleDisplayName") or d.get("CFBundleName") or name)
                bundle_id = str(d.get("CFBundleIdentifier") or "")
                version = str(d.get("CFBundleShortVersionString") or d.get("CFBundleVersion") or "")
            except Exception:
                pass
        dedup = bundle_id or app_dir
        if dedup in seen:
            continue
        seen.add(dedup)
        apps.append({
            "name": name,
            "bundleId": bundle_id or f"com.apple.{os.path.basename(app_dir)[:-4]}",
            "version": version,
            "path": app_dir,
            "system": True,
        })
apps.sort(key=lambda a: (0 if a["bundleId"] == "com.apple.springboard" else 1, a["name"].lower()))
print(json.dumps(apps))
"#;

    let mut apps: Vec<InstalledApp> = Command::new("python3")
        .args(["-c", py_script, os_mount, sysos_mount])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| serde_json::from_slice::<Vec<InstalledApp>>(&o.stdout).ok())
        .unwrap_or_default();

    // Pure-Rust + plutil fallback if python3 is unavailable.
    if apps.is_empty() {
        let mut seen = std::collections::HashSet::new();
        for root_str in [os_mount, sysos_mount] {
            if root_str.is_empty() {
                continue;
            }
            let apps_dir = Path::new(root_str).join("Applications");
            if let Ok(entries) = std::fs::read_dir(&apps_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("app") || !path.is_dir() {
                        continue;
                    }
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("App")
                        .to_string();
                    let plist = read_plist_json_file(&path.join("Info.plist"));
                    let name = plist
                        .as_ref()
                        .and_then(|v| {
                            v.get("CFBundleDisplayName")
                                .or_else(|| v.get("CFBundleName"))
                                .and_then(|s| s.as_str())
                        })
                        .unwrap_or(&stem)
                        .to_string();
                    let bundle_id = plist
                        .as_ref()
                        .and_then(|v| v.get("CFBundleIdentifier"))
                        .and_then(|s| s.as_str())
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| format!("com.apple.{stem}"));
                    let version = plist
                        .as_ref()
                        .and_then(|v| {
                            v.get("CFBundleShortVersionString")
                                .or_else(|| v.get("CFBundleVersion"))
                                .and_then(|s| s.as_str())
                        })
                        .unwrap_or("")
                        .to_string();
                    if seen.insert(bundle_id.clone()) {
                        apps.push(InstalledApp {
                            name,
                            bundle_id,
                            version,
                            path: path.to_string_lossy().into_owned(),
                            system: true,
                        });
                    }
                }
            }
        }
        apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    }

    if !apps.is_empty() {
        if let Ok(mut cache) = app_scan_cache().lock() {
            cache.insert(key, apps.clone());
        }
    }
    apps
}

fn default_device_store() -> DeviceStoreData {
    DeviceStoreData {
        selected_id: String::new(),
        devices: Vec::new(),
    }
}

fn save_device_store(store: &DeviceStoreData) {
    let path = devices_json_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(store) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn load_device_store() -> DeviceStoreData {
    let path = devices_json_path();
    let runtimes = runtime_store()
        .lock()
        .map(|r| r.clone())
        .unwrap_or_default();
    let mut store = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<DeviceStoreData>(&raw).ok())
        .unwrap_or_else(|| {
            let seeded = default_device_store();
            save_device_store(&seeded);
            seeded
        });
    // Refresh live availability and backfill UDID if missing from older devices.json.
    let mut dirty = false;
    for dev in &mut store.devices {
        if dev.udid.is_empty() {
            dev.udid = make_udid(&dev.id, dev.created_at);
            dirty = true;
        }
        let has_rt = find_matching_runtime_in(&runtimes, &dev.os_name, &dev.os_version).is_some();
        if dev.available != has_rt {
            dev.available = has_rt;
            dirty = true;
        }
    }
    if dirty {
        save_device_store(&store);
    }
    if !store.devices.iter().any(|d| d.id == store.selected_id) {
        if let Some(first) = store.devices.first() {
            store.selected_id = first.id.clone();
        }
    }
    store
}

fn device_store() -> &'static Mutex<DeviceStoreData> {
    static STORE: OnceLock<Mutex<DeviceStoreData>> = OnceLock::new();
    STORE.get_or_init(|| {
        let data = load_device_store();
        if let Some(sel) = data.devices.iter().find(|d| d.id == data.selected_id) {
            let target = DeviceProfile::parse(&sel.profile).unwrap_or(DeviceProfile::Iphone);
            session().set_profile(target);
            if target == DeviceProfile::Duo {
                session().set_duo_unfolded(sel.duo_unfolded);
            }
        }
        Mutex::new(data)
    })
}

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const DEFAULT_IPC_DIR: &str = "/tmp/hm_ios273_ipc";

fn send_hid_ipc(payload: serde_json::Value) {
    #[cfg(unix)]
    {
        let ipc_dir = std::env::var_os("HM_IPC_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_IPC_DIR));
        let hid_sock = ipc_dir.join("hid.sock");
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            if let Ok(sock) = std::os::unix::net::UnixDatagram::unbound() {
                let _ = sock.send_to(&bytes, &hid_sock);
            }
        }
    }
}

fn session() -> &'static EmulatorSession {
    static SESSION: OnceLock<EmulatorSession> = OnceLock::new();
    SESSION.get_or_init(|| {
        EmulatorSession::new(DeviceProfile::Iphone).expect("init EmulatorSession")
    })
}

struct LiveVm {
    child: Arc<Mutex<Option<Child>>>,
    stop_flag: Arc<AtomicBool>,
    watcher: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    stdout_reader: Option<JoinHandle<()>>,
}

fn live_vm() -> &'static Mutex<Option<LiveVm>> {
    static LIVE_VM: OnceLock<Mutex<Option<LiveVm>>> = OnceLock::new();
    LIVE_VM.get_or_init(|| Mutex::new(None))
}

fn find_hm_emulator_bin() -> PathBuf {
    if let Ok(explicit) = std::env::var("HM_EMULATOR_BIN") {
        let p = PathBuf::from(explicit);
        if p.exists() {
            return p;
        }
    }
    let candidates = [
        PathBuf::from("../target/release/hm-emulator"),
        PathBuf::from("tools/emulator/target/release/hm-emulator"),
        PathBuf::from("../target/debug/hm-emulator"),
        PathBuf::from("tools/emulator/target/debug/hm-emulator"),
    ];
    for candidate in candidates {
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("hm-emulator")
}

struct BootAssets {
    launchd: PathBuf,
    cache: PathBuf,
    cache_info: PathBuf,
    rootfs: Vec<PathBuf>,
}

fn detect_ios273_boot_assets() -> Option<BootAssets> {
    let os_root = std::env::var_os("HM_IOS_OS_ROOTFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_os"));
    let sysos = std::env::var_os("HM_IOS_ROOTFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/hm_ios273_sysos"));
    let cache = std::env::var_os("HM_IOS_CACHE")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            sysos.join("System/Library/Caches/com.apple.dyld/dyld_shared_cache_arm64e")
        });
    if !cache.exists() {
        return None;
    }

    let mut info_candidates = Vec::new();
    if let Some(explicit) = std::env::var_os("HM_IOS_CACHE_INFO") {
        info_candidates.push(PathBuf::from(explicit));
    }
    info_candidates.push(PathBuf::from("../../../artifacts/ios273-sysroot/cache-info.json"));
    info_candidates.push(PathBuf::from("../../../../artifacts/ios273-sysroot/cache-info.json"));
    info_candidates.push(PathBuf::from("artifacts/ios273-sysroot/cache-info.json"));
    if let Some(home) = std::env::var_os("HOME") {
        info_candidates.push(
            PathBuf::from(home).join("Development/Harmonios/artifacts/ios273-sysroot/cache-info.json"),
        );
    }
    let cache_info = info_candidates.into_iter().find(|p| p.exists())?;

    let mut rootfs = Vec::new();
    let var_overlay = PathBuf::from("/tmp/hm_ios273_var");
    if var_overlay.exists() {
        rootfs.push(var_overlay);
    }
    if os_root.exists() {
        rootfs.push(os_root.clone());
    }
    if sysos.exists() {
        rootfs.push(sysos.clone());
    }
    if rootfs.is_empty() {
        return None;
    }
    let launchd = [os_root.join("sbin/launchd"), sysos.join("sbin/launchd")]
        .into_iter()
        .find(|p| p.exists())?;

    Some(BootAssets {
        launchd,
        cache,
        cache_info,
        rootfs,
    })
}

fn kill_child_tree(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    if pid > 0 {
        // `hm-emulator --mode vpm` runs in its own process group (`process_group(0)`),
        // so signalling `-pid` cleanly stops forked daemons (`launchd`/`backboardd`/`SpringBoard`).
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
        }
        for _ in 0..8 {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn stop_live_vm_inner(update_session: bool) {
    let prev = live_vm().lock().ok().and_then(|mut slot| slot.take());
    if let Some(mut vm) = prev {
        vm.stop_flag.store(true, Ordering::Release);
        if let Ok(mut guard) = vm.child.lock() {
            if let Some(mut child) = guard.take() {
                kill_child_tree(&mut child);
            }
        }
        if let Some(handle) = vm.watcher.take() {
            let _ = handle.join();
        }
        if let Some(handle) = vm.stderr_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = vm.stdout_reader.take() {
            let _ = handle.join();
        }
        if update_session {
            session().set_boot_state(false, "stopped", "iOS VM stopped");
            session().append_log("Stopped hm-emulator --mode vpm");
            session().render_frame();
        }
    } else if update_session {
        session().set_boot_state(false, "ready", "No running iOS VM");
        session().render_frame();
    }
}

/// Infer `(width, height, bytes_per_row)` for a raw BGRA8888 surface file when
/// `hub.sock` metadata is not available.
fn infer_bgra_dimensions(byte_len: usize, fallback_w: u32, fallback_h: u32) -> Option<(u32, u32, u32)> {
    if byte_len == 0 {
        return None;
    }
    let candidates: &[(u32, u32)] = &[
        (fallback_w, fallback_h),
        (1536, 2952),
        (1284, 2778),
        (1290, 2796),
        (1272, 2860),
        (848, 1906),
        (1398, 2034),
        (2853, 2007),
        (352, 430),
        (360, 810),
        (396, 576),
        (640, 450),
    ];
    for &(w, h) in candidates {
        if w == 0 || h == 0 {
            continue;
        }
        let min_stride = (w as usize) * 4;
        if byte_len == min_stride.saturating_mul(h as usize) {
            return Some((w, h, min_stride as u32));
        }
        if byte_len % (h as usize) == 0 {
            let stride = byte_len / (h as usize);
            if stride >= min_stride && stride <= min_stride + 256 {
                return Some((w, h, stride as u32));
            }
        }
    }
    None
}

fn spawn_surface_watcher(
    ipc_dir: PathBuf,
    stop: Arc<AtomicBool>,
    child_ref: Arc<Mutex<Option<Child>>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("hm-surface-watcher".into())
        .spawn(move || {
            let surfaces_dir = ipc_dir.join("surfaces");
            let latest_meta_path = surfaces_dir.join("surface_latest.json");
            let hub_sock = ipc_dir.join("hub.sock");
            let mut last_hub_seq = 0u64;
            let mut last_meta_swap = 0u64;
            let mut seen_files: HashMap<PathBuf, (Option<SystemTime>, u64)> = HashMap::new();

            while !stop.load(Ordering::Acquire) {
                let mut pushed_from_hub = false;

                // 0. Preferred path: atomic `surface_latest.json` sidecar written by hm-emulator
                if let Ok(raw) = std::fs::read(&latest_meta_path) {
                    if let Ok(meta) = serde_json::from_slice::<serde_json::Value>(&raw) {
                        let swap_id = meta.get("swapId").and_then(|v| v.as_u64()).unwrap_or(0);
                        let w = meta.get("width").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let h = meta.get("height").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let bpr = meta.get("bytesPerRow").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
                        let path_str = meta.get("path").and_then(|v| v.as_str()).unwrap_or("");
                        if swap_id != 0 && swap_id != last_meta_swap && w > 0 && h > 0 && bpr > 0 && !path_str.is_empty() {
                            let backing = PathBuf::from(path_str);
                            if let Ok(bytes) = std::fs::read(&backing) {
                                if session().push_bgra_frame(w, h, bpr, &bytes) {
                                    last_meta_swap = swap_id;
                                    pushed_from_hub = true;
                                    if let Ok(fmeta) = std::fs::metadata(&backing) {
                                        seen_files.insert(
                                            backing,
                                            (fmeta.modified().ok(), fmeta.len()),
                                        );
                                    }
                                }
                            }
                        } else if swap_id != 0 && swap_id == last_meta_swap {
                            pushed_from_hub = true;
                        }
                    }
                }

                // 1. Secondary path: exact SurfaceDescriptor from `hub.sock`
                if !pushed_from_hub && hub_sock.exists() {
                    let client = HubRelayClient::new(&hub_sock);
                    if let Ok(HubResponse::Surface { descriptor }) =
                        client.call(&HubRequest::LatestSurface)
                    {
                        if descriptor.seq != last_hub_seq {
                            let backing = PathBuf::from(&descriptor.backing_path);
                            if let Ok(bytes) = std::fs::read(&backing) {
                                if session().push_bgra_frame(
                                    descriptor.width,
                                    descriptor.height,
                                    descriptor.bytes_per_row,
                                    &bytes,
                                ) {
                                    last_hub_seq = descriptor.seq;
                                    pushed_from_hub = true;
                                    if let Ok(meta) = std::fs::metadata(&backing) {
                                        seen_files.insert(
                                            backing,
                                            (meta.modified().ok(), meta.len()),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                // 2. Fallback path: watch `<ipc-dir>/surfaces/*.bgra` directly
                if !pushed_from_hub {
                    if let Ok(entries) = std::fs::read_dir(&surfaces_dir) {
                        let mut newest: Option<(PathBuf, Option<SystemTime>, u64)> = None;
                        for entry in entries.flatten() {
                            let path = entry.path();
                            if path.extension().and_then(|e| e.to_str()) != Some("bgra") {
                                continue;
                            }
                            let Ok(meta) = entry.metadata() else { continue };
                            let len = meta.len();
                            if len == 0 {
                                continue;
                            }
                            let mtime = meta.modified().ok();
                            let prev = seen_files.get(&path);
                            if prev == Some(&(mtime, len)) {
                                continue;
                            }
                            let replace = match &newest {
                                None => true,
                                Some((_, best_t, _)) => mtime >= *best_t,
                            };
                            if replace {
                                newest = Some((path, mtime, len));
                            }
                        }
                        if let Some((path, mtime, len)) = newest {
                            if let Ok(bytes) = std::fs::read(&path) {
                                let (profile, unfolded) = session().profile_and_posture();
                                let (fw, fh) = profile.logical_dimensions_with_posture(unfolded);
                                if let Some((w, h, stride)) =
                                    infer_bgra_dimensions(bytes.len(), fw, fh)
                                {
                                    if session().push_bgra_frame(w, h, stride, &bytes) {
                                        seen_files.insert(path, (mtime, len));
                                    }
                                }
                            }
                        }
                    }
                }

                // 3. Reap child if `hm-emulator` exited on its own
                if let Ok(mut guard) = child_ref.lock() {
                    if let Some(child) = guard.as_mut() {
                        if let Ok(Some(exit_status)) = child.try_wait() {
                            *guard = None;
                            session().set_boot_state(
                                false,
                                "exited",
                                format!("hm-emulator exited ({exit_status})"),
                            );
                            session().append_log(format!("hm-emulator exited: {exit_status}"));
                            session().render_frame();
                            break;
                        }
                    } else {
                        break;
                    }
                }

                thread::sleep(Duration::from_millis(33));
            }
        })
        .expect("spawn surface watcher thread")
}

fn spawn_log_pipe<R: std::io::Read + Send + 'static>(reader: R, prefix: &'static str) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("hm-vpm-{prefix}"))
        .spawn(move || {
            use std::io::Write;
            let mut log_file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(PathBuf::from(DEFAULT_IPC_DIR).join("vpm_boot.log"))
                .ok();
            let buf = BufReader::new(reader);
            for line in buf.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    if let Some(ref mut f) = log_file {
                        let _ = writeln!(f, "[{prefix}] {trimmed}");
                    }
                    session().append_log(trimmed.to_string());
                }
            }
        })
        .expect("spawn log pipe thread")
}

#[native_module("harmonios-emulator-native")]
fn native(registry: &mut Registry) {
    registry.module::<EmulatorNative>();
}

/// Embedded Rust simulator session backed by `harmonios_runtime::host`.
#[module]
pub struct EmulatorNative;

#[module]
impl EmulatorNative {
    /// Return the current session snapshot as JSON (including `baseUrl`, `seq`,
    /// `profile`, `duoUnfolded`, and `booting`).
    pub fn get_state() -> String {
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Switch display geometry between `"iphone"`, `"duo"`, and `"watch"`.
    pub fn set_profile(profile: String) -> String {
        let target = DeviceProfile::parse(&profile).unwrap_or(DeviceProfile::Iphone);
        session().set_profile(target);
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Toggle `iPhone Duo` fold/unfold posture (`false` = outer `1398x2034`,
    /// `true` = inner `2853x2007`) and persist to `devices.json`.
    pub fn set_duo_unfolded(unfolded: bool) -> String {
        session().set_duo_unfolded(unfolded);
        if let Ok(mut store) = device_store().lock() {
            let sel_id = store.selected_id.clone();
            if let Some(dev) = store.devices.iter_mut().find(|d| d.id == sel_id) {
                dev.duo_unfolded = unfolded;
                save_device_store(&store);
            }
        }
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Return the persisted device list and selected device ID from
    /// `~/.harmonios/emulator/devices.json`.
    pub fn list_devices() -> String {
        let store = device_store().lock().map(|s| s.clone()).unwrap_or_else(|_| default_device_store());
        serde_json::to_string(&store).unwrap_or_else(|_| "{}".into())
    }

    /// Select a persisted device by ID, sync `EmulatorSession` geometry/posture,
    /// and persist the selection to `devices.json`.
    pub fn select_device(id: String) -> String {
        if let Ok(mut store) = device_store().lock() {
            if let Some(dev) = store.devices.iter().find(|d| d.id == id).cloned() {
                store.selected_id = dev.id.clone();
                save_device_store(&store);
                let target = DeviceProfile::parse(&dev.profile).unwrap_or(DeviceProfile::Iphone);
                session().set_profile(target);
                if target == DeviceProfile::Duo {
                    session().set_duo_unfolded(dev.duo_unfolded);
                }
            }
            return serde_json::to_string(&*store).unwrap_or_else(|_| "{}".into());
        }
        "{}".into()
    }

    /// Create and persist a new simulator device in `~/.harmonios/emulator/devices.json`.
    pub fn create_device(
        name: String,
        profile: String,
        model: String,
        os_version: String,
    ) -> String {
        let clean_name = name.trim();
        let norm_profile = match profile.trim().to_ascii_lowercase().as_str() {
            "duo" | "iphone-duo" | "iphone_duo" => "duo",
            "watch" | "watchos" | "apple-watch" => "watch",
            _ => "iphone",
        };
        let os_name = if norm_profile == "watch" { "watchOS" } else { "iOS" };
        let clean_ver = if os_version.trim().is_empty() {
            "27.3".to_string()
        } else {
            os_version.trim().to_string()
        };
        let clean_model = if model.trim().is_empty() {
            match norm_profile {
                "duo" => "Simulator".to_string(),
                "watch" => "Apple Watch Series 10".to_string(),
                _ => "iPhone 16 Pro".to_string(),
            }
        } else {
            model.trim().to_string()
        };
        let final_name = if clean_name.is_empty() {
            match norm_profile {
                "duo" => "iPhone Duo".to_string(),
                "watch" => "Apple Watch".to_string(),
                _ => "iPhone".to_string(),
            }
        } else {
            clean_name.to_string()
        };
        let now = now_unix_secs();
        let id = format!("sim-{norm_profile}-{now}");
        let data_dir = emulator_data_root().join("devices").join(&id);
        let _ = std::fs::create_dir_all(&data_dir);
        let available = has_ready_runtime_for(os_name, &clean_ver);
        let record = DeviceRecord {
            id: id.clone(),
            udid: make_udid(&id, now),
            name: final_name,
            model: clean_model,
            profile: norm_profile.to_string(),
            os_version: clean_ver,
            os_name: os_name.to_string(),
            duo_unfolded: norm_profile == "duo",
            available,
            data_dir: data_dir.to_string_lossy().into_owned(),
            created_at: now,
        };
        if let Ok(mut store) = device_store().lock() {
            store.devices.push(record.clone());
            store.selected_id = id;
            save_device_store(&store);
            let target = DeviceProfile::parse(&record.profile).unwrap_or(DeviceProfile::Iphone);
            session().set_profile(target);
            if target == DeviceProfile::Duo {
                session().set_duo_unfolded(record.duo_unfolded);
            }
            return serde_json::to_string(&*store).unwrap_or_else(|_| "{}".into());
        }
        "{}".into()
    }

    /// Delete a persisted device from `~/.harmonios/emulator/devices.json`.
    pub fn delete_device(id: String) -> String {
        if let Ok(mut store) = device_store().lock() {
            if store.devices.len() > 1 {
                store.devices.retain(|d| d.id != id);
                if store.selected_id == id {
                    if let Some(first) = store.devices.first().cloned() {
                        store.selected_id = first.id.clone();
                        let target = DeviceProfile::parse(&first.profile).unwrap_or(DeviceProfile::Iphone);
                        session().set_profile(target);
                        if target == DeviceProfile::Duo {
                            session().set_duo_unfolded(first.duo_unfolded);
                        }
                    }
                }
                save_device_store(&store);
            }
            return serde_json::to_string(&*store).unwrap_or_else(|_| "{}".into());
        }
        "{}".into()
    }

    /// Rename a persisted device in `~/.harmonios/emulator/devices.json`.
    pub fn rename_device(id: String, name: String) -> String {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            if let Ok(mut store) = device_store().lock() {
                if let Some(dev) = store.devices.iter_mut().find(|d| d.id == id) {
                    dev.name = trimmed.to_string();
                    save_device_store(&store);
                }
                return serde_json::to_string(&*store).unwrap_or_else(|_| "{}".into());
            }
        }
        Self::list_devices()
    }

    /// Toggle whether a persisted device appears under Available vs Unavailable.
    pub fn set_device_available(id: String, available: bool) -> String {
        if let Ok(mut store) = device_store().lock() {
            if let Some(dev) = store.devices.iter_mut().find(|d| d.id == id) {
                dev.available = available;
                save_device_store(&store);
            }
            return serde_json::to_string(&*store).unwrap_or_else(|_| "{}".into());
        }
        Self::list_devices()
    }

    /// Reveal the device's persistent `dataDir` in macOS Finder.
    pub fn show_in_finder(id: String) -> String {
        if let Ok(store) = device_store().lock() {
            if let Some(dev) = store.devices.iter().find(|d| d.id == id) {
                let dir = PathBuf::from(&dev.data_dir);
                let _ = std::fs::create_dir_all(&dir);
                let _ = Command::new("open").arg(&dir).spawn();
                session().append_log(format!("Opened {} in Finder", dir.display()));
            }
        }
        Self::list_devices()
    }

    /// Reset a simulator's persistent content and settings (`dataDir`).
    pub fn reset_device(id: String) -> String {
        stop_live_vm_inner(true);
        if let Ok(store) = device_store().lock() {
            if let Some(dev) = store.devices.iter().find(|d| d.id == id) {
                let dir = PathBuf::from(&dev.data_dir);
                let _ = std::fs::remove_dir_all(&dir);
                let _ = std::fs::create_dir_all(&dir);
                session().append_log(format!("Reset content & settings for {}", dev.name));
            }
        }
        Self::list_devices()
    }

    /// Return all installed and auto-detected runtimes from
    /// `~/.harmonios/emulator/runtimes.json` as a JSON array.
    pub fn list_runtimes() -> String {
        if let Ok(mut rts) = runtime_store().lock() {
            if refresh_runtimes_vec(&mut rts) {
                save_runtimes(&rts);
                sync_device_availability_with_runtimes(&rts);
            }
            return serde_json::to_string(&*rts).unwrap_or_else(|_| "[]".into());
        }
        "[]".into()
    }

    /// Open the native macOS file picker to choose a `.ipsw` firmware image.
    /// Returns the selected POSIX path, or an empty string if cancelled.
    pub fn pick_ipsw_file() -> String {
        let script = r#"try
POSIX path of (choose file with prompt "Select an iOS IPSW firmware image" of type {"ipsw", "com.apple.itunes.ipsw", "public.zip-archive"})
on error number -128
""
end try"#;
        match Command::new("osascript").args(["-e", script]).output() {
            Ok(out) if out.status.success() => {
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            }
            _ => String::new(),
        }
    }

    /// Install a `.ipsw` runtime on a background thread into
    /// `~/.harmonios/emulator/runtimes/<build>/`, updating `get_install_state()`.
    pub fn install_ipsw(ipsw_path: String) -> String {
        let trimmed = ipsw_path.trim().to_string();
        if trimmed.is_empty() {
            let st = set_install_state(false, "Failed", 0.0, "No .ipsw file selected", "No .ipsw file selected", "");
            return serde_json::to_string(&st).unwrap_or_else(|_| "{}".into());
        }
        let path = PathBuf::from(&trimmed);
        if !path.exists() {
            let msg = format!("IPSW file not found: {trimmed}");
            let st = set_install_state(false, "Failed", 0.0, msg.clone(), msg, "");
            return serde_json::to_string(&st).unwrap_or_else(|_| "{}".into());
        }
        if let Ok(cur) = install_state_lock().lock() {
            if cur.active {
                return serde_json::to_string(&*cur).unwrap_or_else(|_| "{}".into());
            }
        }
        let initial = set_install_state(
            true,
            "Starting",
            0.03,
            format!("Preparing {}", path.display()),
            "",
            "",
        );
        let _ = thread::Builder::new()
            .name("hm-ipsw-installer".into())
            .spawn(move || run_install_ipsw_worker(path));
        serde_json::to_string(&initial).unwrap_or_else(|_| "{}".into())
    }

    /// Return the current background IPSW installation progress as JSON.
    pub fn get_install_state() -> String {
        let st = install_state_lock()
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        serde_json::to_string(&st).unwrap_or_else(|_| "{}".into())
    }

    /// Detach mounted DMGs (if managed), remove the runtime directory, remove
    /// the entry from `runtimes.json`, and refresh device availability.
    pub fn remove_runtime(id: String) -> String {
        let mut removed: Option<RuntimeRecord> = None;
        if let Ok(mut rts) = runtime_store().lock() {
            if let Some(pos) = rts.iter().position(|r| r.id == id) {
                removed = Some(rts.remove(pos));
                save_runtimes(&rts);
                sync_device_availability_with_runtimes(&rts);
            }
        }
        if let Some(rt) = removed {
            if !rt.root_dir.is_empty() {
                let root_path = PathBuf::from(&rt.root_dir);
                if root_path.starts_with(runtimes_base_dir()) {
                    detach_mount(Path::new(&rt.os_mount));
                    detach_mount(Path::new(&rt.sysos_mount));
                    let _ = std::fs::remove_dir_all(&root_path);
                }
            }
            if let Ok(mut cache) = app_scan_cache().lock() {
                cache.clear();
            }
            session().append_log(format!(
                "Removed runtime {} {} ({})",
                rt.os_name, rt.os_version, rt.build_version
            ));
        }
        Self::list_runtimes()
    }

    /// Scan real `/Applications/*.app` inside the active runtime's `osMount` /
    /// `sysosMount` and return real app names and bundle IDs from `Info.plist`.
    pub fn list_installed_apps() -> String {
        let selected = device_store()
            .lock()
            .ok()
            .and_then(|s| s.devices.iter().find(|d| d.id == s.selected_id).cloned());
        let active_rt = runtime_store().lock().ok().and_then(|rts| {
            if let Some(dev) = selected.as_ref() {
                find_matching_runtime_in(&rts, &dev.os_name, &dev.os_version).cloned()
            } else {
                None
            }
            .or_else(|| rts.iter().find(|r| r.ready).cloned())
        });
        let apps = match active_rt {
            Some(rt) => scan_apps_in_mounts(&rt.os_mount, &rt.sysos_mount),
            None => Vec::new(),
        };
        serde_json::to_string(&apps).unwrap_or_else(|_| "[]".into())
    }

    /// Launch `hm-emulator --mode vpm` in the background using the selected
    /// device's matching installed runtime (auto-mounting its DMGs if needed)
    /// and its persistent `dataDir`, streaming live BGRA8888 frames into `MirrorServer`.
    pub fn boot_ios() -> String {
        stop_live_vm_inner(false);

        let ipc_dir = PathBuf::from(DEFAULT_IPC_DIR);
        let surfaces_dir = ipc_dir.join("surfaces");
        if let Err(err) = std::fs::create_dir_all(&surfaces_dir) {
            session().set_boot_state(false, "error", format!("create ipc dir: {err}"));
            session().append_log(format!("ERROR: create {}: {err}", surfaces_dir.display()));
            session().render_frame();
            return serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into());
        }

        let selected = device_store()
            .lock()
            .ok()
            .and_then(|s| s.devices.iter().find(|d| d.id == s.selected_id).cloned());
        let data_dir_opt = selected
            .as_ref()
            .filter(|d| !d.data_dir.is_empty())
            .map(|d| PathBuf::from(&d.data_dir));

        let resolved_assets: Result<BootAssets, String> = (|| {
            if let Ok(mut rts) = runtime_store().lock() {
                refresh_runtimes_vec(&mut rts);
                let matched_idx = if let Some(dev) = selected.as_ref() {
                    let target_ver = dev.os_version.trim();
                    rts.iter()
                        .position(|r| {
                            r.ready
                                && r.os_name.eq_ignore_ascii_case(&dev.os_name)
                                && (r.os_version == target_ver
                                    || target_ver.starts_with(&r.os_version)
                                    || r.os_version.starts_with(target_ver))
                        })
                        .or_else(|| {
                            rts.iter().position(|r| {
                                r.ready
                                    && (r.os_version == target_ver
                                        || target_ver.starts_with(&r.os_version)
                                        || r.os_version.starts_with(target_ver))
                            })
                        })
                } else {
                    rts.iter().position(|r| r.ready)
                };

                if let Some(idx) = matched_idx {
                    let assets = ensure_runtime_boot_assets(
                        &mut rts[idx],
                        data_dir_opt.as_deref(),
                    )?;
                    save_runtimes(&rts);
                    return Ok(assets);
                }
            }

            if let Some(mut assets) = detect_ios273_boot_assets() {
                if let Some(ref data_dir) = data_dir_opt {
                    seed_device_data_dir(data_dir);
                    assets.rootfs.insert(0, data_dir.clone());
                }
                return Ok(assets);
            }

            let label = selected
                .as_ref()
                .map(|d| format!("{} {}", d.os_name, d.os_version))
                .unwrap_or_else(|| "iOS".into());
            Err(format!(
                "No installed runtime for {label}. Install an .ipsw runtime first."
            ))
        })();

        let assets = match resolved_assets {
            Ok(a) => a,
            Err(err) => {
                session().set_boot_state(false, "error", err.clone());
                session().append_log(format!("ERROR: {err}"));
                session().render_frame();
                return serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into());
            }
        };

        let bin = find_hm_emulator_bin();
        // Clean stale surface files from previous boots so hm-surface-watcher
        // only presents frames produced by this boot session.
        let surfaces_dir = ipc_dir.join("surfaces");
        let _ = std::fs::remove_file(surfaces_dir.join("surface_latest.json"));
        if let Ok(entries) = std::fs::read_dir(&surfaces_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("bgra") {
                    let _ = std::fs::remove_file(p);
                }
            }
        }
        let mut cmd = Command::new(&bin);
        cmd.arg(&assets.launchd)
            .args(["--mode", "vpm"])
            .arg("--ipc-dir")
            .arg(&ipc_dir)
            .arg("--cache")
            .arg(&assets.cache)
            .arg("--cache-info")
            .arg(&assets.cache_info);
        for rootfs in &assets.rootfs {
            cmd.arg("--rootfs").arg(rootfs);
        }
        cmd.args([
            "--max-traps",
            "100000000",
            "--run-ms",
            "3600000",
            "--timeout-ms",
            "3600000",
        ])
        .env("OBJC_DISABLE_INITIALIZE_FORK_SAFETY", "YES")
        .env("HM_IPC_DIR", &ipc_dir)
        .env("HM_HUB_SOCK", ipc_dir.join("hub.sock"))
        .env("HM_NATIVE_TIER1", "1")
        .env("HM_NATIVE_CONTAINERMANAGERD", "0")
        .env("HM_PROBE_4CC664", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        #[cfg(unix)]
        cmd.process_group(0);

        match cmd.spawn() {
            Ok(mut child) => {
                let pid = child.id();
                let stdout_reader = child.stdout.take().map(|out| spawn_log_pipe(out, "stdout"));
                let stderr_reader = child.stderr.take().map(|err| spawn_log_pipe(err, "stderr"));
                let stop_flag = Arc::new(AtomicBool::new(false));
                let child_ref = Arc::new(Mutex::new(Some(child)));
                let watcher = spawn_surface_watcher(
                    ipc_dir.clone(),
                    Arc::clone(&stop_flag),
                    Arc::clone(&child_ref),
                );
                if let Ok(mut slot) = live_vm().lock() {
                    *slot = Some(LiveVm {
                        child: child_ref,
                        stop_flag,
                        watcher: Some(watcher),
                        stderr_reader,
                        stdout_reader,
                    });
                }
                session().set_boot_state(
                    true,
                    "booting",
                    format!("Booting iOS VPM (pid {pid})"),
                );
                session().append_log(format!(
                    "Spawned {} --mode vpm --ipc-dir {} (pid={pid})",
                    Path::new(&bin).display(),
                    ipc_dir.display()
                ));
                session().render_frame();
            }
            Err(err) => {
                session().set_boot_state(false, "error", format!("spawn failed: {err}"));
                session().append_log(format!("ERROR: spawn {}: {err}", bin.display()));
                session().render_frame();
            }
        }
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Cleanly stop the background `hm-emulator --mode vpm` process tree and
    /// surface watcher.
    pub fn stop_ios() -> String {
        stop_live_vm_inner(true);
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Switch kernel execution mode between `"single"` and `"multi"`.
    pub fn set_mode(mode: String) -> String {
        if let Some(parsed) = ExecutionMode::parse(&mode) {
            session().set_execution_mode(parsed);
        }
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Deliver a tap gesture at logical guest pixel coordinates `(x, y)`.
    pub fn send_tap(x: i32, y: i32) -> String {
        session().handle_tap(x, y);
        let snap = session().snapshot();
        let nx = (x as f64 / snap.width.max(1) as f64).clamp(0.0, 1.0);
        let ny = (y as f64 / snap.height.max(1) as f64).clamp(0.0, 1.0);
        send_hid_ipc(serde_json::json!({ "tap": [nx, ny] }));
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into())
    }

    /// Deliver a long-press gesture at logical guest pixel coordinates `(x, y)`.
    pub fn send_long_press(x: i32, y: i32) -> String {
        session().handle_long_press(x, y);
        let snap = session().snapshot();
        let nx = (x as f64 / snap.width.max(1) as f64).clamp(0.0, 1.0);
        let ny = (y as f64 / snap.height.max(1) as f64).clamp(0.0, 1.0);
        send_hid_ipc(serde_json::json!({ "longPress": [nx, ny] }));
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into())
    }

    /// Deliver a swipe gesture from `(x1, y1)` to `(x2, y2)` with duration in ms.
    pub fn send_swipe(x1: i32, y1: i32, x2: i32, y2: i32, duration_ms: i32) -> String {
        session().handle_swipe(x1, y1, x2, y2, duration_ms);
        let snap = session().snapshot();
        let w = snap.width.max(1) as f64;
        let h = snap.height.max(1) as f64;
        let nx1 = (x1 as f64 / w).clamp(0.0, 1.0);
        let ny1 = (y1 as f64 / h).clamp(0.0, 1.0);
        let nx2 = (x2 as f64 / w).clamp(0.0, 1.0);
        let ny2 = (y2 as f64 / h).clamp(0.0, 1.0);
        send_hid_ipc(serde_json::json!({ "swipe": [nx1, ny1, nx2, ny2, duration_ms.max(80)] }));
        serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into())
    }

    /// Deliver a virtual hardware key event (`home`, `power`, `app_switch`, `spotlight`).
    pub fn send_key(key: String) -> String {
        session().handle_key(&key);
        send_hid_ipc(serde_json::json!({ "key": key }));
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Deliver text input to the guest session.
    pub fn send_text(text: String) -> String {
        session().handle_text(&text);
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// Clear buffered guest console output.
    pub fn clear_logs() -> String {
        session().clear_logs();
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }

    /// List official Apple IPSW firmware images (curated Apple CDN URLs +
    /// optional live `api.ipsw.me` refresh), matching `ohos-installer`.
    pub fn list_official_ipsws(device_filter: String, refresh_network: bool) -> String {
        let items = build_official_ipsw_catalog(&device_filter, refresh_network);
        serde_json::to_string(&items).unwrap_or_else(|_| "[]".into())
    }

    /// Download an official Apple IPSW with resumable `curl -C -` into
    /// `~/.harmonios/emulator/downloads/` and automatically install/mount it.
    pub fn download_and_install_ipsw(
        url: String,
        filename: String,
        expected_bytes: i64,
    ) -> String {
        let trimmed_url = url.trim().to_string();
        if trimmed_url.is_empty() || !trimmed_url.starts_with("http") {
            let st = set_install_state(
                false,
                "Failed",
                0.0,
                "Invalid IPSW URL",
                "Invalid IPSW URL",
                "",
            );
            return serde_json::to_string(&st).unwrap_or_else(|_| "{}".into());
        }
        if let Ok(guard) = install_state_lock().lock() {
            if guard.active {
                return serde_json::to_string(&*guard).unwrap_or_else(|_| "{}".into());
            }
        }
        let fname = if filename.trim().is_empty() {
            trimmed_url
                .rsplit('/')
                .next()
                .unwrap_or("Restore.ipsw")
                .to_string()
        } else {
            filename.trim().to_string()
        };
        let expected = if expected_bytes > 0 {
            expected_bytes as u64
        } else {
            0
        };
        let st = set_install_state(
            true,
            "Starting download",
            0.01,
            format!("Queued {fname}..."),
            "",
            "",
        );
        thread::spawn(move || {
            run_download_and_install_worker(trimmed_url, fname, expected);
        });
        serde_json::to_string(&st).unwrap_or_else(|_| "{}".into())
    }

    /// Pause/cancel an in-flight official IPSW download (partial file is kept
    /// so subsequent downloads resume cleanly via `curl -C -`).
    pub fn cancel_install() -> String {
        install_cancel_flag().store(true, Ordering::Release);
        if let Ok(mut slot) = active_download_child().lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let st = install_state_lock()
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        serde_json::to_string(&st).unwrap_or_else(|_| "{}".into())
    }

    /// Clear all persistent simulator devices and data directories so the user
    /// can walk through a clean-slate simulator creation flow.
    pub fn clear_all_data() -> String {
        stop_live_vm_inner(false);
        install_cancel_flag().store(true, Ordering::Release);
        if let Ok(mut slot) = active_download_child().lock() {
            if let Some(mut child) = slot.take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        let _ = std::fs::remove_dir_all(emulator_data_root().join("devices"));
        let _ = std::fs::remove_file(devices_json_path());
        if let Ok(mut store) = device_store().lock() {
            *store = default_device_store();
            save_device_store(&store);
        }
        if let Ok(mut cache) = app_scan_cache().lock() {
            cache.clear();
        }
        session().set_boot_state(false, "ready", "Cleared all simulator data");
        session().append_log("Cleared all simulator devices and data");
        session().render_frame();
        device_store()
            .lock()
            .ok()
            .and_then(|s| serde_json::to_string(&*s).ok())
            .unwrap_or_else(|| "{\"selectedId\":\"\",\"devices\":[]}".into())
    }

    /// Execute an arm64/arm64e iOS Mach-O image in an isolated `hm-emulator`
    /// worker process and feed its JSON report back into the live session.
    pub fn run_image(image_path: String) -> String {
        let path = image_path.trim();
        if path.is_empty() {
            session().append_log("ERROR: empty image path");
            session().render_frame();
            return serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into());
        }
        let bin = find_hm_emulator_bin();
        let mut cmd = Command::new(&bin);
        cmd.args([path, "--json", "--quiet"]);
        if path.ends_with("/launchd") {
            if let Some(assets) = detect_ios273_boot_assets() {
                cmd.arg("--cache").arg(assets.cache);
                cmd.arg("--cache-info").arg(assets.cache_info);
                for rootfs in assets.rootfs {
                    cmd.arg("--rootfs").arg(rootfs);
                }
                cmd.args(["--exe-path", "/sbin/launchd", "--run-ms", "500", "--max-traps", "200000"]);
                cmd.env("HM_PROBE_4CC664", "1");
            }
        }
        match cmd.output() {
            Ok(out) => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                if let Ok(report) = serde_json::from_str::<serde_json::Value>(&stdout) {
                    let status = report
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("stopped")
                        .to_string();
                    let traps = report.get("traps").and_then(|v| v.as_u64()).unwrap_or(0);
                    let tls_traps =
                        report.get("tlsTraps").and_then(|v| v.as_u64()).unwrap_or(0);
                    let pac_stripped = report
                        .get("pacStripped")
                        .or_else(|| report.pointer("/image/pacStripped"))
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    let elapsed_ms =
                        report.get("elapsedMs").and_then(|v| v.as_u64()).unwrap_or(0);
                    let returned = report.get("returned").and_then(|v| v.as_i64());
                    let console = report
                        .get("console")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    session().record_run_result(
                        path.to_string(),
                        status,
                        traps,
                        tls_traps,
                        pac_stripped,
                        elapsed_ms,
                        returned,
                        console,
                    );
                } else {
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    session().record_run_result(
                        path.to_string(),
                        "error".into(),
                        0,
                        0,
                        0,
                        0,
                        None,
                        &format!("hm-emulator failed: {stderr}"),
                    );
                }
            }
            Err(err) => {
                session().record_run_result(
                    path.to_string(),
                    "error".into(),
                    0,
                    0,
                    0,
                    0,
                    None,
                    &format!("spawn {}: {err}", bin.display()),
                );
            }
        }
        serde_json::to_string(&session().snapshot()).unwrap_or_else(|_| "{}".into())
    }
}
