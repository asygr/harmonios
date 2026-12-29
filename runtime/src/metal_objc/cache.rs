use super::device::SHARED_DEVICE;
use super::ffi::{copy_c_string, handle_ref, protect};
use ash::vk;
use metal2vulkan_runtime::Device;
use std::ffi::c_char;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

// ============================================================================
// Persistent On-Disk `VkPipelineCache` & SPIR-V / MSL->AIR Shader Disk Cache
// ============================================================================

const VK_PIPELINE_CACHE_MAGIC: [u8; 8] = *b"HMVKPC01";
const VK_PIPELINE_CACHE_VERSION: u32 = 1;
const VK_PIPELINE_CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 4 + 4 + 16 + 8 + 8; // 56 bytes

const SHADER_DISK_CACHE_VERSION: u32 = 1;
const SHADER_DISK_CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 8 + 8 + 8; // 40 bytes

static VULKAN_CACHE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
pub(super) static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Vulkan physical device identity used to validate persisted `VkPipelineCache` blobs.
/// Any mismatch (e.g. after a HarmonyOS / Maleoon driver update) causes safe discard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PipelineCacheDeviceIdentity {
    pub vendor_id: u32,
    pub device_id: u32,
    pub driver_version: u32,
    pub pipeline_cache_uuid: [u8; 16],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShaderArtifactKind {
    MslAir,
    Spirv,
}

impl ShaderArtifactKind {
    fn magic(self) -> [u8; 8] {
        match self {
            Self::MslAir => *b"HMAIRV01",
            Self::Spirv => *b"HMSPIRV1",
        }
    }

    fn subdir(self) -> &'static str {
        match self {
            Self::MslAir => "msl-air",
            Self::Spirv => "spirv",
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Self::MslAir => "air",
            Self::Spirv => "spv",
        }
    }
}

fn fnv1a_64_seeded(seed: u64, bytes: &[u8]) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_seeded(0xcbf2_9ce4_8422_2325, bytes)
}

/// Configure the persistent on-disk cache root for `VkPipelineCache`, `metal2vulkan`,
/// and compiled SPIR-V / MSL->AIR shader artifacts.
pub fn set_vulkan_cache_dir(path: Option<PathBuf>) {
    let mut slot = VULKAN_CACHE_DIR.lock().unwrap_or_else(|e| e.into_inner());
    *slot = path.filter(|p| !p.as_os_str().is_empty());
}

/// Resolve the active Vulkan cache directory: explicit `hm_vulkan_set_cache_dir`,
/// else `HM_VULKAN_CACHE_DIR`, else `$XDG_CACHE_HOME/harmonios-vk`.
pub fn resolve_vulkan_cache_dir() -> Option<PathBuf> {
    if let Some(dir) = VULKAN_CACHE_DIR
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    {
        return Some(dir);
    }
    if let Some(env_dir) = std::env::var_os("HM_VULKAN_CACHE_DIR") {
        let p = PathBuf::from(env_dir);
        if !p.as_os_str().is_empty() {
            return Some(p);
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME") {
        let p = PathBuf::from(xdg);
        if !p.as_os_str().is_empty() {
            return Some(p.join("harmonios-vk"));
        }
    }
    None
}

type CacheWriteTx = std::sync::mpsc::SyncSender<(PathBuf, Vec<u8>)>;

fn enqueue_async_atomic_write(dest: PathBuf, bytes: Vec<u8>) {
    static WRITER_TX: OnceLock<Option<CacheWriteTx>> = OnceLock::new();
    let tx = WRITER_TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<(PathBuf, Vec<u8>)>(32);
        std::thread::Builder::new()
            .name("hm-vk-cache-io".to_owned())
            .spawn(move || {
                while let Ok((path, data)) = rx.recv() {
                    let _ = atomic_write_file(&path, &data);
                }
            })
            .ok()
            .map(|_| tx)
    });
    if let Some(sender) = tx {
        let _ = sender.try_send((dest, bytes));
    }
}

pub(super) fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let file_name = dest
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("cache.bin");
    let tmp_path = dest.with_file_name(format!(".{file_name}.tmp.{pid}.{seq}"));
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp_path)
            .map_err(|e| format!("create temp cache file failed: {e}"))?;
        f.write_all(bytes)
            .map_err(|e| format!("write temp cache file failed: {e}"))?;
        let _ = f.sync_all();
    }
    if let Err(e) = std::fs::rename(&tmp_path, dest) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("atomic rename failed: {e}"));
    }
    Ok(())
}

/// Encode raw Vulkan `VkPipelineCache` bytes with device identity header & checksum.
pub fn encode_pipeline_cache_blob(
    identity: &PipelineCacheDeviceIdentity,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(VK_PIPELINE_CACHE_HEADER_LEN + payload.len());
    out.extend_from_slice(&VK_PIPELINE_CACHE_MAGIC);
    out.extend_from_slice(&VK_PIPELINE_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&identity.vendor_id.to_le_bytes());
    out.extend_from_slice(&identity.device_id.to_le_bytes());
    out.extend_from_slice(&identity.driver_version.to_le_bytes());
    out.extend_from_slice(&identity.pipeline_cache_uuid);
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&fnv1a_64(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

/// Decode and strictly validate a persisted `VkPipelineCache` blob against the live GPU.
/// Returns `None` on any corruption, truncation, or driver/device mismatch.
pub fn decode_pipeline_cache_blob(
    expected: &PipelineCacheDeviceIdentity,
    blob: &[u8],
) -> Option<Vec<u8>> {
    if blob.len() < VK_PIPELINE_CACHE_HEADER_LEN {
        return None;
    }
    if blob[0..8] != VK_PIPELINE_CACHE_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(blob[8..12].try_into().ok()?);
    let vendor_id = u32::from_le_bytes(blob[12..16].try_into().ok()?);
    let device_id = u32::from_le_bytes(blob[16..20].try_into().ok()?);
    let driver_version = u32::from_le_bytes(blob[20..24].try_into().ok()?);
    let uuid = &blob[24..40];
    let payload_len = u64::from_le_bytes(blob[40..48].try_into().ok()?) as usize;
    let stored_hash = u64::from_le_bytes(blob[48..56].try_into().ok()?);

    if version != VK_PIPELINE_CACHE_VERSION
        || vendor_id != expected.vendor_id
        || device_id != expected.device_id
        || driver_version != expected.driver_version
        || uuid != expected.pipeline_cache_uuid
    {
        return None;
    }
    let payload = blob.get(VK_PIPELINE_CACHE_HEADER_LEN..)?;
    if payload.len() != payload_len || fnv1a_64(payload) != stored_hash {
        return None;
    }
    Some(payload.to_vec())
}

fn pipeline_cache_file_path(cache_dir: &Path, identity: &PipelineCacheDeviceIdentity) -> PathBuf {
    cache_dir.join(format!(
        "vk_pipeline_cache_{:04x}_{:04x}.bin",
        identity.vendor_id, identity.device_id
    ))
}

/// Load and validate a persisted `VkPipelineCache` from `cache_dir`, removing stale/corrupt files.
pub fn load_validated_vk_pipeline_cache(
    cache_dir: &Path,
    identity: &PipelineCacheDeviceIdentity,
) -> Option<Vec<u8>> {
    let path = pipeline_cache_file_path(cache_dir, identity);
    let raw = std::fs::read(&path).ok()?;
    match decode_pipeline_cache_blob(identity, &raw) {
        Some(payload) => Some(payload),
        None => {
            let _ = std::fs::remove_file(&path);
            None
        }
    }
}

/// Atomically persist `VkPipelineCache` data with header validation metadata.
pub fn save_validated_vk_pipeline_cache(
    cache_dir: &Path,
    identity: &PipelineCacheDeviceIdentity,
    payload: &[u8],
) -> Result<PathBuf, String> {
    let path = pipeline_cache_file_path(cache_dir, identity);
    let blob = encode_pipeline_cache_blob(identity, payload);
    atomic_write_file(&path, &blob)?;
    Ok(path)
}

/// Compute `(hi, lo)` 128-bit FNV-1a key in a single pass over `source_bytes`.
pub(super) fn shader_cache_key_parts(
    kind: ShaderArtifactKind,
    source_bytes: &[u8],
    options_hash: u64,
) -> (u64, u64) {
    let mut hi = 0xcbf2_9ce4_8422_2325u64 ^ options_hash;
    let mut lo = fnv1a_64_seeded(
        0xaf63_dc4c_8601_ec8c ^ options_hash.rotate_left(17),
        &source_bytes.len().to_le_bytes(),
    );
    for &b in source_bytes {
        hi ^= u64::from(b);
        hi = hi.wrapping_mul(0x0000_0100_0000_01b3);
        lo ^= u64::from(b);
        lo = lo.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hi = fnv1a_64_seeded(hi, &kind.magic());
    hi = fnv1a_64_seeded(hi, &(source_bytes.len() as u64).to_le_bytes());
    (hi, lo)
}

/// Compute a collision-resistant 128-bit hex key for an MSL/SPIR-V shader cache entry.
pub fn shader_cache_key_hex(
    kind: ShaderArtifactKind,
    source_bytes: &[u8],
    options_hash: u64,
) -> String {
    let (hi, lo) = shader_cache_key_parts(kind, source_bytes, options_hash);
    format!("{hi:016x}{lo:016x}")
}

fn shader_disk_cache_path_from_key(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    key: &str,
) -> PathBuf {
    cache_dir
        .join(kind.subdir())
        .join(&key[0..2])
        .join(format!("{key}.{}", kind.ext()))
}

fn shader_disk_cache_path(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    source_bytes: &[u8],
    options_hash: u64,
) -> PathBuf {
    let key = shader_cache_key_hex(kind, source_bytes, options_hash);
    shader_disk_cache_path_from_key(cache_dir, kind, &key)
}

pub(super) fn load_shader_disk_cache_by_key(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    key: &str,
    source_len: usize,
) -> Option<Vec<u8>> {
    let path = shader_disk_cache_path_from_key(cache_dir, kind, key);
    let raw = std::fs::read(&path).ok()?;
    if raw.len() < SHADER_DISK_CACHE_HEADER_LEN {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    if raw[0..8] != kind.magic() {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    let version = u32::from_le_bytes(raw[8..12].try_into().ok()?);
    let stored_src_len = u64::from_le_bytes(raw[16..24].try_into().ok()?) as usize;
    let payload_len = u64::from_le_bytes(raw[24..32].try_into().ok()?) as usize;
    let stored_hash = u64::from_le_bytes(raw[32..40].try_into().ok()?);
    let payload = raw.get(SHADER_DISK_CACHE_HEADER_LEN..)?;
    if version != SHADER_DISK_CACHE_VERSION
        || stored_src_len != source_len
        || payload.len() != payload_len
        || fnv1a_64(payload) != stored_hash
    {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(payload.to_vec())
}

/// Load a validated compiled shader artifact (AIR or SPIR-V) from disk cache.
pub fn load_shader_disk_cache(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    source_bytes: &[u8],
    options_hash: u64,
) -> Option<Vec<u8>> {
    let key = shader_cache_key_hex(kind, source_bytes, options_hash);
    load_shader_disk_cache_by_key(cache_dir, kind, &key, source_bytes.len())
}

/// Atomically persist a compiled shader artifact (AIR or SPIR-V) to disk cache.
pub fn save_shader_disk_cache(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    source_bytes: &[u8],
    options_hash: u64,
    payload: &[u8],
) -> Result<PathBuf, String> {
    let path = shader_disk_cache_path(cache_dir, kind, source_bytes, options_hash);
    let out = encode_shader_disk_cache_blob(kind, source_bytes.len(), payload);
    atomic_write_file(&path, &out)?;
    Ok(path)
}

fn encode_shader_disk_cache_blob(
    kind: ShaderArtifactKind,
    source_len: usize,
    payload: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(SHADER_DISK_CACHE_HEADER_LEN + payload.len());
    out.extend_from_slice(&kind.magic());
    out.extend_from_slice(&SHADER_DISK_CACHE_VERSION.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(source_len as u64).to_le_bytes());
    out.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    out.extend_from_slice(&fnv1a_64(payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

pub(super) fn save_shader_disk_cache_async_by_key(
    cache_dir: &Path,
    kind: ShaderArtifactKind,
    key: &str,
    source_len: usize,
    payload: &[u8],
) {
    let path = shader_disk_cache_path_from_key(cache_dir, kind, key);
    let out = encode_shader_disk_cache_blob(kind, source_len, payload);
    enqueue_async_atomic_write(path, out);
}

struct SharedPipelineCacheState {
    cache: vk::PipelineCache,
    identity: PipelineCacheDeviceIdentity,
}

static SHARED_PIPELINE_CACHE: Mutex<Option<SharedPipelineCacheState>> = Mutex::new(None);

#[allow(dead_code)]
pub(crate) fn shared_vk_pipeline_cache() -> vk::PipelineCache {
    SHARED_PIPELINE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.cache)
        .unwrap_or_else(vk::PipelineCache::null)
}

pub(super) fn init_shared_pipeline_cache_for_device(device: &Device) {
    let mut slot = SHARED_PIPELINE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        return;
    }
    let handles = unsafe { device.raw() };
    let props = unsafe {
        handles
            .instance
            .get_physical_device_properties(handles.physical_device)
    };
    let identity = PipelineCacheDeviceIdentity {
        vendor_id: props.vendor_id,
        device_id: props.device_id,
        driver_version: props.driver_version,
        pipeline_cache_uuid: props.pipeline_cache_uuid,
    };
    let initial = resolve_vulkan_cache_dir()
        .and_then(|dir| load_validated_vk_pipeline_cache(&dir, &identity))
        .unwrap_or_default();
    let create_info = vk::PipelineCacheCreateInfo::default().initial_data(&initial);
    if let Ok(cache) = unsafe { handles.device.create_pipeline_cache(&create_info, None) } {
        *slot = Some(SharedPipelineCacheState { cache, identity });
    }
}

/// `path` must be null or a valid NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn hm_vulkan_set_cache_dir(path: *const c_char) {
    if path.is_null() {
        set_vulkan_cache_dir(None);
        return;
    }
    if let Ok(s) = unsafe { std::ffi::CStr::from_ptr(path) }.to_str() {
        set_vulkan_cache_dir(Some(PathBuf::from(s)));
    }
}

/// Copy the resolved Vulkan disk cache directory into `out`.
///
/// # Safety
/// `out` must address `out_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_vulkan_get_cache_dir(out: *mut c_char, out_len: usize) -> bool {
    if out.is_null() || out_len == 0 {
        return false;
    }
    let Some(dir) = resolve_vulkan_cache_dir() else {
        return false;
    };
    unsafe { copy_c_string(&dir.to_string_lossy(), out, out_len).is_ok() }
}

/// Flush the active shared `VkPipelineCache` atomically to disk.
///
/// # Safety
/// `device` must be zero (uses shared device) or a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_vulkan_flush_pipeline_cache(device: u64) -> bool {
    protect(false, || {
        let Some(cache_dir) = resolve_vulkan_cache_dir() else {
            return Ok(false);
        };
        let owned_dev;
        let dev_ref: &Device = if device != 0 {
            unsafe { handle_ref::<Device>(device, "device")? }
        } else {
            let guard = SHARED_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(d) = guard.as_ref() else {
                return Ok(false);
            };
            owned_dev = d.clone();
            drop(guard);
            &owned_dev
        };
        let state = SHARED_PIPELINE_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let Some(st) = state.as_ref() else {
            return Ok(false);
        };
        let handles = unsafe { dev_ref.raw() };
        let data = unsafe { handles.device.get_pipeline_cache_data(st.cache) }
            .map_err(|e| format!("vkGetPipelineCacheData failed: {e:?}"))?;
        let identity = st.identity;
        drop(state);
        if data.is_empty() {
            return Ok(false);
        }
        let path = pipeline_cache_file_path(&cache_dir, &identity);
        let blob = encode_pipeline_cache_blob(&identity, &data);
        enqueue_async_atomic_write(path, blob);
        Ok(true)
    })
}
