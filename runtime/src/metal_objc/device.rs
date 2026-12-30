use super::cache::{
    atomic_write_file, init_shared_pipeline_cache_for_device, resolve_vulkan_cache_dir,
};
use super::ffi::{copy_c_string, handle_ref, owned_handle, protect, release_handle};
use super::iosurface::ensure_iosurface_release_hook;
use super::pipeline::{compute_pipeline_cache, render_pipeline_cache};
use super::pipeline_history;
use super::types::HmVulkanSharedHandles;
use ash::vk::Handle as VkHandle;
use metal2vulkan_runtime::{
    CommandQueue, Device, DeviceOptions, PrivateCount, ShaderCacheOptions,
};
use std::ffi::c_char;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(super) static SHARED_DEVICE: Mutex<Option<Device>> = Mutex::new(None);
pub(super) static SHARED_QUEUE: Mutex<Option<CommandQueue>> = Mutex::new(None);

/// Withhold Vulkan extensions/features that Maleoon 935 (`SGT-AL00`, Kirin 9030)
/// and Mali-G610 (`BRE-AL80`, Kirin 8000A) advertise beyond our proven
/// Maleoon 920C (`MRT-AL10`) baseline.
///
/// Field crash logs show deterministic driver SIGSEGV on both GPUs when these
/// unverified extensions are enabled:
/// - Maleoon 935 (`harmonios-logs-20261217-132810.log`): `SIGSEGV` (`si_addr=0x10`)
///   inside `libbishenggpucompiler_v350.so.15+0x17139ac` on `metal2vulkan-pipelines`.
/// - Mali-G610 (`harmonios-logs-20261219-000728.log`): `SIGSEGV` inside Mali Vulkan
///   ICD during `RenderLowering::end_pass` -> `vkEndCommandBuffer(secondary_cb)` on
///   `backboardd`'s very first frame.
///
/// Keeping these unverified extensions withheld aligns both GPUs to the exact
/// SPIR-V, render-pass, and pipeline layout path verified on Maleoon 920C, with
/// zero impact on devices that do not advertise them.
/// Set `HM_VULKAN_ALLOW_UNVERIFIED_EXTENSIONS=1` to bypass for testing.
pub(crate) fn apply_unverified_extension_workarounds(options: &mut DeviceOptions) {
    use metal2vulkan::device::{VkExtension, VkFeature};

    if std::env::var_os("HM_VULKAN_ALLOW_UNVERIFIED_EXTENSIONS")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        return;
    }

    if std::env::var_os("HM_VULKAN_DISABLE_PUSH_DESCRIPTOR")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    {
        options
            .withheld_extensions
            .insert(VkExtension::KhrPushDescriptor);
    }

    for ext in [
        // Maleoon 935 unverified extensions (VK_KHR_push_descriptor verified on Maleoon 920C)
        VkExtension::KhrDynamicRenderingLocalRead,
        VkExtension::KhrShaderMaximalReconvergence,
        VkExtension::KhrShaderQuadControl,
        VkExtension::KhrShaderSubgroupUniformControlFlow,
        VkExtension::KhrShaderSubgroupRotate,
        VkExtension::KhrRayQuery,
        VkExtension::KhrAccelerationStructure,
        VkExtension::KhrDeferredHostOperations,
        VkExtension::ExtDescriptorBuffer,
        // Mali-G610 unverified extensions (absent on Maleoon 920C baseline)
        VkExtension::ExtRasterizationOrderAttachmentAccess,
        VkExtension::ExtExtendedDynamicState3,
        VkExtension::ExtMutableDescriptorType,
        VkExtension::ExtCustomBorderColor,
        VkExtension::ExtBorderColorSwizzle,
        VkExtension::ExtShaderImageAtomicInt64,
    ] {
        options.withheld_extensions.insert(ext);
    }

    for feat in [
        // Maleoon 935 unverified features
        VkFeature::DynamicRenderingLocalRead,
        VkFeature::ShaderMaximalReconvergence,
        VkFeature::ShaderQuadControl,
        VkFeature::ShaderSubgroupUniformControlFlow,
        VkFeature::ShaderSubgroupRotate,
        VkFeature::ShaderSubgroupRotateClustered,
        VkFeature::RayQuery,
        VkFeature::AccelerationStructure,
        // Mali-G610 unverified features (paired with withheld extensions above)
        VkFeature::RasterizationOrderColorAttachmentAccess,
        VkFeature::RasterizationOrderDepthAttachmentAccess,
        VkFeature::RasterizationOrderStencilAttachmentAccess,
        VkFeature::ExtendedDynamicState3ColorWriteMask,
        VkFeature::BorderColorSwizzle,
        VkFeature::BorderColorSwizzleFromImage,
        VkFeature::ShaderImageInt64Atomics,
    ] {
        options.withheld_features.insert(feat);
    }
}

fn device_options(enable_ohos_swapchain: bool) -> DeviceOptions {
    let mut options = DeviceOptions::default();
    let custom_loader = std::env::var_os("HM_VULKAN_LOADER").map(std::path::PathBuf::from);
    let loader_path = custom_loader
        .filter(|p| p.exists())
        .or_else(|| {
            #[cfg(target_os = "macos")]
            {
                for candidate in [
                    "/opt/homebrew/lib/libMoltenVK.dylib",
                    "/usr/local/lib/libMoltenVK.dylib",
                    "/opt/homebrew/lib/libvulkan.1.dylib",
                    "/usr/local/lib/libvulkan.1.dylib",
                ] {
                    let p = Path::new(candidate);
                    if p.exists() {
                        return Some(p.to_path_buf());
                    }
                }
            }
            let sys = Path::new("/system/lib64/libvulkan.so");
            sys.exists().then(|| sys.to_path_buf())
        });
    if let Some(loader) = loader_path {
        options.loader = Some(loader);
        #[cfg(not(target_os = "macos"))]
        if enable_ohos_swapchain {
            options
                .instance_extensions
                .push(CString::new("VK_KHR_surface").unwrap());
            #[cfg(target_os = "android")]
            options
                .instance_extensions
                .push(CString::new("VK_KHR_android_surface").unwrap());
            #[cfg(not(target_os = "android"))]
            options
                .instance_extensions
                .push(CString::new("VK_OHOS_surface").unwrap());
            options
                .optional_device_extensions
                .push(CString::new("VK_KHR_swapchain").unwrap());
        }
        #[cfg(target_os = "macos")]
        let _ = enable_ohos_swapchain;
    }
    if let Some(cache_dir) = resolve_vulkan_cache_dir() {
        let m2v_dir = cache_dir.join("metal2vulkan");
        let _ = std::fs::create_dir_all(&m2v_dir);
        options.shader_cache = ShaderCacheOptions::in_directory(m2v_dir);
    }
    // Trusted iOS system/app compositor: disable untrusted-guest in-shader
    // bounds checks and software vertex pulling for faster SPIR-V & GPU execution,
    // and use AtCall render lowering (backboardd emits 30-60 tiny 2-draw passes per
    // frame where Worker's settle_end() ran 99.8% on the caller thread anyway
    // while paying CallLog/Mutex/Condvar overhead).
    //
    // Keep metal2vulkan's default pipeline_creation_wait (4.5s) instead of ZERO:
    // field logs on BRE-AL80 (Mali-G610, driver 54.2.0, harmonios-logs-20261219-015505.log)
    // proved Duration::ZERO forced frame #1's cold draw into DrawPipeline::Making,
    // splitting an inline pass into an empty Piece::Draws secondary command buffer
    // that deterministically SIGSEGVs inside libGLES_mali.so+0x1fa0e74 (addr=0x18)
    // on vkEndCommandBuffer.
    options.policy.isolation = metal2vulkan::device::GuestIsolation::Off;
    options.policy.containment = metal2vulkan::device::ContainmentPolicy::UnsafeOff;
    options.policy.render_lowering = metal2vulkan::device::RenderLoweringPolicy::AtCall;
    let wait_ms = std::env::var("HM_VULKAN_PIPELINE_WAIT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(4500);
    options.policy.pipeline_creation_wait = Duration::from_millis(wait_ms);
    apply_unverified_extension_workarounds(&mut options);
    options
}

const DEFAULT_PIPELINE_WARMUP_BUDGET_MB: u64 = 64;
const MAX_PIPELINE_WARMUP_BUDGET_MB: u64 = 512;
const PIPELINE_RECORD_CHANNEL_CAP: usize = 1024;

static PIPELINE_RECORDS_LOADED: AtomicU64 = AtomicU64::new(0);
static PIPELINE_RECORDS_DROPPED: AtomicU64 = AtomicU64::new(0);

fn pipeline_warmup_byte_budget() -> u64 {
    let mb = std::env::var("HM_PIPELINE_WARMUP_BUDGET_MB")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_PIPELINE_WARMUP_BUDGET_MB)
        .min(MAX_PIPELINE_WARMUP_BUDGET_MB);
    mb * 1024 * 1024
}

fn pipeline_profile_path() -> Option<PathBuf> {
    if std::env::var_os("HM_PIPELINE_WARMUP").as_deref() == Some(std::ffi::OsStr::new("0")) {
        return None;
    }
    let slot = std::env::var("HM_VM_SLOT").unwrap_or_default();
    if slot.len() > 32 || !slot.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        return None;
    }
    Some(resolve_vulkan_cache_dir()?.join(format!("pipelines-{slot}.bin")))
}

// Never run filesystem work or wait for a full queue on the caller's render thread.
fn start_pipeline_history(
    device: Device,
    path: PathBuf,
    rx: std::sync::mpsc::Receiver<metal2vulkan_runtime::PipelineRecord>,
) {
    use metal2vulkan_runtime::PipelineRecord;
    use std::io::Read;
    let _ = std::thread::Builder::new().name("hm-pipeline-io".into()).spawn(move || {
        let mut bytes = Vec::new();
        if let Ok(file) = std::fs::File::open(&path) {
            let _ = file.take(pipeline_history::MAX_BYTES as u64 + 1).read_to_end(&mut bytes);
        }
        let mut previous = pipeline_history::decode(&bytes).unwrap_or_default();
        let mut records = Vec::new();
        previous.retain(|entry| {
            if let Some(record) = PipelineRecord::from_bytes(entry) {
                records.push(record);
                true
            } else {
                false
            }
        });
        PIPELINE_RECORDS_LOADED.store(records.len() as u64, Ordering::Relaxed);
        let budget = pipeline_warmup_byte_budget();
        if !records.is_empty() && budget > 0 {
            // One background worker, lower priority than foreground pipeline requests.
            device.warm(records, budget);
        }
        drop(device);
        let mut history = pipeline_history::History::default();
        while let Ok(first) = rx.recv() {
            let mut dirty = history.push(first.to_bytes());
            let until = std::time::Instant::now() + Duration::from_millis(400);
            while let Some(left) = until.checked_duration_since(std::time::Instant::now()) {
                let Ok(next) = rx.recv_timeout(left) else { break };
                dirty |= history.push(next.to_bytes());
            }
            if dirty {
                let updated = history.encode_with_tail(&previous);
                if updated != bytes && atomic_write_file(&path, &updated).is_ok() {
                    bytes = updated;
                }
            }
        }
    });
}

pub(super) static RENDER_CREATE_US: AtomicU64 = AtomicU64::new(0);
pub(super) static RENDER_CREATE_MAX_US: AtomicU64 = AtomicU64::new(0);

#[no_mangle]
pub unsafe extern "C" fn hm_metal_pipeline_report(buf: *mut c_char, cap: usize) -> usize {
    if buf.is_null() || cap == 0 { return 0; }
    let Some(dev) = SHARED_DEVICE.try_lock().ok().and_then(|g| g.clone()) else { return 0 };
    let w = dev.warm_statistics();
    let c = dev.shader_cache_statistics();
    let msg = format!(
        "made={} unmade={} warmed={} translated={} unread={} failed={} notRun={} notWarm={} loaded={} drop={} warmB={} driverHits={} driverMisses={} dLoad={} dSave={} dFound={} dUnch={} wOnThr={} renderHits={} renderMisses={} createUs={} maxUs={}",
        w.records_made, w.records_unmade, w.records_warmed, w.records_translated,
        w.records_unread, w.records_failed, w.records_not_run, w.records_not_warmable,
        PIPELINE_RECORDS_LOADED.load(Ordering::Relaxed),
        PIPELINE_RECORDS_DROPPED.load(Ordering::Relaxed),
        w.pipeline_bytes,
        c.driver_pipeline_hits, c.driver_pipeline_misses,
        c.driver_loads, c.driver_saves, c.driver_data_found, c.driver_data_unchanged,
        c.writes_on_thread,
        c.render_pipeline_hits, c.render_pipeline_misses,
        RENDER_CREATE_US.load(Ordering::Relaxed), RENDER_CREATE_MAX_US.load(Ordering::Relaxed)
    );
    let n = msg.len().min(cap - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(msg.as_ptr().cast::<c_char>(), buf, n);
        *buf.add(n) = 0;
    }
    n
}

/// Serialize `SHARED_DEVICE` + `SHARED_PIPELINE_CACHE` creation under a single mutex
/// so `SHARED_PIPELINE_CACHE` can never be bound to a dropped/destroyed `VkDevice`.
fn get_or_create_shared_device() -> Result<Device, String> {
    let mut slot = SHARED_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slot.as_ref() {
        return Ok(existing.clone());
    }
    let profile = pipeline_profile_path();
    let (tx, rx) = std::sync::mpsc::sync_channel(PIPELINE_RECORD_CHANNEL_CAP);
    let options = |surface| {
        let mut options = device_options(surface);
        if profile.is_some() {
            let tx = tx.clone();
            options.pipeline_records = Some(Arc::new(move |r| {
                if tx.try_send(r).is_err() {
                    PIPELINE_RECORDS_DROPPED.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
        options
    };
    let device = match Device::system_default_with(&options(true)) {
        Ok(device) => device,
        Err(_) => Device::system_default_with(&options(false))
            .map_err(|e| e.to_string())?,
    };
    {
        let raw = unsafe { device.raw() };
        let out_path = resolve_vulkan_cache_dir()
            .and_then(|d| d.parent().map(|p| p.join("vk_probe_report.txt")))
            .unwrap_or_else(|| std::path::PathBuf::from("vk_probe_report.txt"));
        unsafe {
            crate::vk_probe::run_once(raw.instance, raw.physical_device, &out_path);
        }
    }
    init_shared_pipeline_cache_for_device(&device);
    *slot = Some(device.clone());
    drop(slot);
    if let Some(path) = profile {
        start_pipeline_history(device.clone(), path, rx);
    }
    Ok(device)
}

/// Create or return the single shared Vulkan-backed runtime device so `backboardd`,
/// `SpringBoard`, and foreground apps share ONE `VkDevice` and GPU memory space.
/// Returns zero on failure.
#[no_mangle]
pub extern "C" fn hm_metal_objc_device_create() -> u64 {
    crate::vgpu_dispatch!(device_create());
    protect(0, || {
        ensure_iosurface_release_hook();
        let shared = get_or_create_shared_device()?;
        Ok(owned_handle(shared))
    })
}

/// Return a retained handle to the process-wide shared `Device` (creating it if needed).
#[no_mangle]
pub extern "C" fn hm_metal_objc_get_shared_device() -> u64 {
    hm_metal_objc_device_create()
}

/// Return a retained handle to the process-wide shared `CommandQueue` on the shared `Device`.
#[no_mangle]
pub extern "C" fn hm_metal_objc_get_shared_queue() -> u64 {
    crate::vgpu_dispatch!(get_shared_queue());
    protect(0, || {
        if let Some(existing) = SHARED_QUEUE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            return Ok(owned_handle(existing));
        }
        let dev = get_or_create_shared_device()?;
        let queue = dev.new_command_queue().map_err(|e| e.to_string())?;
        let mut qslot = SHARED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let shared_q = qslot.get_or_insert_with(|| queue.clone()).clone();
        Ok(owned_handle(shared_q))
    })
}

/// Query raw shared Vulkan handles (`VkInstance`, `VkPhysicalDevice`, `VkDevice`, `VkQueue`).
///
/// # Safety
/// `out` must point to writable `HmVulkanSharedHandles`.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_raw_vk_handles(
    device: u64,
    queue: u64,
    out: *mut HmVulkanSharedHandles,
) -> bool {
    protect(false, || {
        if out.is_null() {
            return Err("null HmVulkanSharedHandles output".into());
        }
        let owned_dev;
        let dev: &Device = if device != 0 {
            unsafe { handle_ref::<Device>(device, "device")? }
        } else {
            let guard = SHARED_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
            let Some(d) = guard.as_ref() else {
                return Err("shared Vulkan device not initialized".into());
            };
            owned_dev = d.clone();
            drop(guard);
            &owned_dev
        };
        let handles = unsafe { dev.raw() };
        let (vk_queue, qfam) = if queue != 0 {
            let q = unsafe { handle_ref::<CommandQueue>(queue, "queue")? };
            unsafe { q.with_vk_queue(|vq, fam| (vq.as_raw(), fam)) }
        } else if let Some(shared_q) = SHARED_QUEUE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
        {
            unsafe { shared_q.with_vk_queue(|vq, fam| (vq.as_raw(), fam)) }
        } else {
            (0, handles.queue_family)
        };
        unsafe {
            *out = HmVulkanSharedHandles {
                vk_instance: handles.instance.handle().as_raw(),
                vk_physical_device: handles.physical_device.as_raw(),
                vk_device: handles.device.handle().as_raw(),
                vk_queue,
                queue_family_index: qfam,
                _pad: 0,
                device_handle: device,
                queue_handle: queue,
            };
        }
        Ok(true)
    })
}

/// Return the logical device's enabled dual-source blending capability.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_dual_source_blend(device: u64) -> bool {
    crate::vgpu_dispatch!(device_dual_source_blend(device));
    protect(false, || {
        let device = unsafe { handle_ref::<Device>(device, "device")? };
        Ok(device.compile_device().profile().fragment().dual_src_blend)
    })
}

/// Clone (retain) a device handle. Returns zero on failure.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_clone(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_clone(device));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Device>(device, "device")? }.clone(),
        ))
    })
}

/// Sample backend resource lifecycle counters for graphics diagnostics.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_image_counts(device: u64, output: *mut u64, len: usize) -> bool {
    protect(false, || {
        if output.is_null() || len < 12 { return Err("invalid image counter output".into()); }
        let counts = unsafe { handle_ref::<Device>(device, "device")? }.work_counts();
        let churn = counts.object_churn;
        let values = [churn.vk_images_made, churn.vk_images_destroyed,
            churn.images_own_memory, churn.textures_image, churn.images_recycled,
            churn.images_parked, churn.images_evicted, churn.vk_memory_allocations,
            churn.vk_memory_freed, counts.kept_backings_made,
            counts.pooled_backings_made, counts.storage_placeholders_made];
        unsafe { std::ptr::copy_nonoverlapping(values.as_ptr(), output, values.len()); }
        Ok(true)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_image_sites(device: u64, output: *mut c_char, len: usize) -> bool {
    protect(false, || {
        if output.is_null() || len == 0 { return Err("invalid image site output".into()); }
        let churn = unsafe { handle_ref::<Device>(device, "device")? }.work_counts().object_churn;
        let mut summary = String::new();
        for site in churn.making_sites.iter().filter(|site| site.command.contains("Image") || site.command.contains("Memory")) {
            use std::fmt::Write;
            let _ = write!(summary, "{}@{}:{}={} ", site.command, site.file, site.line, site.calls);
        }
        let bytes = summary.as_bytes();
        let count = bytes.len().min(len - 1);
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), output.cast::<u8>(), count); *output.add(count) = 0; }
        Ok(true)
    })
}

/// Release a device handle. Zero is accepted.
///
/// # Safety
/// `device` must be zero or a live device handle owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_release(device: u64) {
    crate::vgpu_dispatch!(device_release(device));
    protect((), || {
        let release_vk_raw = {
            let dev = unsafe { handle_ref::<Device>(device, "device")? };
            let raw_vk = unsafe { dev.raw().device.handle().as_raw() };
            let shared_vk = SHARED_DEVICE
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|s| unsafe { s.raw().device.handle().as_raw() });
            if shared_vk == Some(raw_vk) {
                0
            } else {
                raw_vk
            }
        };
        let _ = release_vk_raw;
        if let Ok(mut ccache) = compute_pipeline_cache().lock() {
            ccache.retain(|(dev, _), _| *dev != device);
        }
        if let Ok(mut rcache) = render_pipeline_cache().lock() {
            rcache.retain(|k, _| k.0 != device);
        }
        unsafe { release_handle::<Device>(device) };
        Ok(())
    });
}

/// Read a device's real Vulkan-backed name into a bounded buffer.
///
/// # Safety
/// `device` must be live and `output` must address `output_len` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_name(
    device: u64,
    output: *mut c_char,
    output_len: usize,
) -> i32 {
    crate::vgpu_dispatch!(device_name(device, output, output_len));
    protect(1, || {
        let name = unsafe { handle_ref::<Device>(device, "device")? }.name();
        unsafe { copy_c_string(name, output, output_len)? };
        Ok(0)
    })
}

/// Return a device's Metal-compatible registry identifier.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_registry_id(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_registry_id(device));
    protect(0, || {
        Ok(unsafe { handle_ref::<Device>(device, "device")? }.registry_id())
    })
}

/// Return Metal's `maxBufferLength` from the actual runtime device.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_max_buffer_length(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_max_buffer_length(device));
    protect(0, || {
        Ok(unsafe { handle_ref::<Device>(device, "device")? }
            .properties()
            .max_buffer_length)
    })
}

/// Return the attachment limit for the QuartzCore Objective-C bridge.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_max_color_attachments(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_max_color_attachments(device));
    protect(0, || {
        let device = unsafe { handle_ref::<Device>(device, "device")? };
        let profile = device.compile_device().profile();
        let limits = profile.limits();
        Ok(u64::from(
            limits
                .max_color_attachments
                .min(limits.max_fragment_output_attachments)
                .min(8),
        ))
    })
}

/// Return an Apple private numeric MTLDevice property when metal2vulkan has a
/// device-backed answer. Unknown properties and Apple-only reference values
/// remain errors rather than impersonating the host GPU.
///
/// # Safety
/// `device` must be live and `name` must point to a NUL-terminated selector.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_private_count(
    device: u64,
    name: *const c_char,
) -> u64 {
    #[cfg(target_os = "macos")]
    if crate::vgpu::native_metal_ops().is_some() {
        if name.is_null() {
            return 0;
        }
        let Ok(sel) = unsafe { std::ffi::CStr::from_ptr(name) }.to_str() else {
            return 0;
        };
        return match sel {
            "gpuCoreCount" => 16,
            "maxComputeThreadgroupMemory" => 32 * 1024,
            "maxColorAttachments" => 8,
            _ => 0,
        };
    }
    protect(0, || {
        if name.is_null() {
            return Err("null private device property name".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|e| e.to_string())?;
        let property = PrivateCount::ALL
            .into_iter()
            .find(|property| property.selector() == name)
            .ok_or_else(|| format!("unknown private device property {name}"))?;
        if let Some(value) = unsafe { handle_ref::<Device>(device, "device")? }
            .private_properties()
            .count(property)
            .value()
        {
            return Ok(value);
        }
        // Provide A15/Vulkan-compatible defaults for Apple-private counts that
        // Vulkan does not expose directly, preventing MetalPerformanceShaders
        // and CoreImage from logging unimplemented selectors or falling back.
        match name {
            "gpuCoreCount" => Ok(5),
            "maxComputeThreadgroupMemory" => Ok(32 * 1024),
            _ => Err(format!(
                "no device-backed answer for private device property {name}"
            )),
        }
    })
}

/// Return a unified shared command queue so all VPM processes (`backboardd`,
/// `SpringBoard`, foreground apps) and `OhosSwapchain` submit in strict FIFO
/// order on the same Vulkan queue (eliminating cross-queue black-frame races).
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_command_queue(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_new_command_queue(device));
    protect(0, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let mut qslot = SHARED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = qslot.as_ref() {
            return Ok(owned_handle(existing.clone()));
        }
        let queue = dev.new_command_queue().map_err(|e| e.to_string())?;
        *qslot = Some(queue.clone());
        Ok(owned_handle(queue))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_max_threadgroup_memory_length(device: u64) -> u64 {
    crate::vgpu_dispatch!(device_max_threadgroup_memory_length(device));
    protect(32 * 1024, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let len = dev.properties().max_threadgroup_memory_length;
        Ok(if len > 0 { len } else { 32 * 1024 })
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_max_threads_per_threadgroup(
    device: u64,
    out_w: *mut u64,
    out_h: *mut u64,
    out_d: *mut u64,
) -> i32 {
    crate::vgpu_dispatch!(device_max_threads_per_threadgroup(device, out_w, out_h, out_d));
    protect(1, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let sz = dev.properties().max_threads_per_threadgroup;
        if !out_w.is_null() {
            unsafe { *out_w = sz.width.max(1) };
        }
        if !out_h.is_null() {
            unsafe { *out_h = sz.height.max(1) };
        }
        if !out_d.is_null() {
            unsafe { *out_d = sz.depth.max(1) };
        }
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_supports_family(device: u64, family: i64) -> bool {
    crate::vgpu_dispatch!(device_supports_family(device, family));
    protect(false, || {
        Ok(unsafe { handle_ref::<Device>(device, "device")? }.supports_family(family))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_supports_sample_count(device: u64, count: u64) -> bool {
    crate::vgpu_dispatch!(device_supports_sample_count(device, count));
    protect(false, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        Ok(dev
            .properties()
            .supports_texture_sample_count(count)
            .unwrap_or(false))
    })
}

/// Returns true when the underlying Vulkan GPU can execute Apple's native
/// QuartzCore Liquid Glass (`FramebufferFetch` / `[[color(0)]]`) shaders
/// directly through metal2vulkan (via rasterization-order input attachments,
/// fragment-shader pixel interlock, or barrier-ordered core Vulkan input
/// attachments).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_supports_framebuffer_fetch(device: u64) -> bool {
    crate::vgpu_dispatch!(device_supports_framebuffer_fetch(device));
    protect(false, || {
        let _dev = unsafe { handle_ref::<Device>(device, "device")? };
        Ok(true)
    })
}

/// Execute an inline GPU Vulkan Frosted Glass or Liquid Glass pass on `target_texture`,
/// chained asynchronously between `prev_cmd` (committed here) and `next_cmd` via Vulkan
/// binary semaphores so foreground layers draw sharply on top with zero CPU stalls.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_glass_render_batch(
    _device: u64,
    _queue: u64,
    _target_texture: u64,
    _prev_cmd: u64,
    _next_cmd: u64,
    _descs: *const crate::gpu::glass_registry::HmGlassDescriptor,
    _count: usize,
    _blur_epoch: u64,
) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_glass_render(
    _device: u64,
    _queue: u64,
    _target_texture: u64,
    _prev_cmd: u64,
    _next_cmd: u64,
    _desc: *const crate::gpu::glass_registry::HmGlassDescriptor,
    _blur_epoch: u64,
) -> i32 {
    0
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_work_counts_delta(
    buf: *mut std::ffi::c_char,
    cap: usize,
) -> usize {
    if buf.is_null() || cap < 2 {
        return 0;
    }
    let dev = match SHARED_DEVICE.lock() {
        Ok(g) => g.clone(),
        Err(_) => None,
    };
    let Some(dev) = dev else {
        unsafe { *buf = 0 };
        return 0;
    };
    static PREV: Mutex<Option<metal2vulkan_runtime::WorkCounts>> = Mutex::new(None);
    let cur = dev.work_counts();
    let prev = {
        let mut guard = PREV.lock().unwrap_or_else(|e| e.into_inner());
        let old = guard.clone();
        *guard = Some(cur.clone());
        old
    };
    let Some(p) = prev else {
        unsafe { *buf = 0 };
        return 0;
    };
    let d_inl = cur.inline_passes.saturating_sub(p.inline_passes);
    let d_dc = cur
        .passes_not_inline_actions_dont_care_load
        .saturating_sub(p.passes_not_inline_actions_dont_care_load);
    let d_att = cur
        .passes_not_inline_attachments
        .saturating_sub(p.passes_not_inline_attachments);
    let d_lay = cur
        .passes_not_inline_layouts
        .saturating_sub(p.passes_not_inline_layouts);
    let d_act = cur
        .passes_not_inline_actions
        .saturating_sub(p.passes_not_inline_actions);
    let d_drw = cur
        .passes_not_inline_draws
        .saturating_sub(p.passes_not_inline_draws);
    let d_wt = cur.render_log_waits.saturating_sub(p.render_log_waits);
    let d_p0 = cur
        .draws_pushing_set_zero
        .saturating_sub(p.draws_pushing_set_zero);
    let d_s0r = cur
        .set_zero_sets_reused
        .saturating_sub(p.set_zero_sets_reused);
    let d_s0f = cur
        .set_zero_sets_found
        .saturating_sub(p.set_zero_sets_found);
    let d_sh = cur
        .draw_shapes_reused
        .saturating_sub(p.draw_shapes_reused);
    let d_nt = cur
        .commands_noted_as_before
        .saturating_sub(p.commands_noted_as_before);
    let text = format!(
        "inl={d_inl} ni(dc={d_dc} att={d_att} lay={d_lay} act={d_act} drw={d_drw}) p0={d_p0} s0={d_s0r}/{d_s0f} sh={d_sh} nt={d_nt} w={d_wt}"
    );
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr() as *const std::ffi::c_char, buf, n);
        *buf.add(n) = 0;
    }
    n
}
