use super::device::{SHARED_DEVICE, SHARED_QUEUE};
use super::ffi::{handle_ref, owned_handle, protect};
use ash::vk::{self, Handle as VkHandle};
use metal2vulkan::metal::{PixelFormat, TextureUsage};
use metal2vulkan_runtime::{
    BlitOption, CommandBuffer, CommandBufferStatus, CpuCacheMode, Device, HazardTrackingMode,
    Origin, Region, ResourceOptions, Size, StorageMode, Texture, TextureDescriptor,
};
use std::collections::HashMap;
use std::ptr;
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

// Packed and two-plane XR targets can coexist for one IOSurface. Keep the
// canonical backing for views and readback. Only base scanout follows writes.
pub(super) struct SurfaceTextures<T = Texture> {
    pub(super) canonical: T,
    // Track ordinary writes too: they may be submitted after an XR write
    // that was encoded later. Weak callbacks cannot outlive a registration.
    pub(super) scanout: Option<Arc<Mutex<Option<T>>>>,
}

impl<T: Clone> SurfaceTextures<T> {
    pub(super) fn new(canonical: T) -> Self {
        Self { canonical, scanout: None }
    }

    pub(super) fn displayed(&self) -> T {
        self.scanout
            .as_ref()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_else(|| self.canonical.clone())
    }

    pub(super) fn pending_write(
        &mut self,
        target: &T,
        format: PixelFormat,
        size: (u64, u64),
        extent: (u64, u64),
    ) -> Option<impl FnOnce() + Clone + use<T>> {
        if size != extent {
            return None;
        }
        let xr = matches!(
            format,
            PixelFormat::RGB10A82PXR10
                | PixelFormat::RGB10A82PXR10SRGB
                | PixelFormat::BGRA10XR
                | PixelFormat::BGRA10XRSRGB
                | PixelFormat::BGR10XR
                | PixelFormat::BGR10XRSRGB
        );
        let slot = Arc::downgrade(self.scanout.get_or_insert_with(Default::default));
        let next = xr.then(|| target.clone());
        Some(move || {
            if let Some(slot) = slot.upgrade() {
                let old = std::mem::replace(&mut *slot.lock().unwrap_or_else(|e| e.into_inner()), next);
                drop(old);
            }
        })
    }
}

static IOSURFACE_TEXTURES: OnceLock<Mutex<HashMap<u32, SurfaceTextures>>> = OnceLock::new();
static IOSURFACE_CPU_SEEDS: OnceLock<Mutex<HashMap<u32, u32>>> = OnceLock::new();
static IOSURFACE_RELEASE_HOOK_ONCE: Once = Once::new();

fn iosurface_textures() -> &'static Mutex<HashMap<u32, SurfaceTextures>> {
    IOSURFACE_TEXTURES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn iosurface_cpu_seeds() -> &'static Mutex<HashMap<u32, u32>> {
    IOSURFACE_CPU_SEEDS.get_or_init(|| Mutex::new(HashMap::new()))
}

extern "C" fn iosurface_gpu_release_cb(
    surface_id: u32,
    backing: *const crate::iosurface::GpuBacking,
) {
    let expected_vk_image = if backing.is_null() {
        0
    } else {
        unsafe { (*backing).vk_image }
    };
    let removed = {
        let mut map = iosurface_textures()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let should_remove = if expected_vk_image == 0 {
            true
        } else {
            map.get(&surface_id).is_some_and(|t| {
                unsafe { t.canonical.vk_image() }.map(|i| i.as_raw()).unwrap_or(0) == expected_vk_image
            })
        };
        if should_remove {
            map.remove(&surface_id)
        } else {
            None
        }
    };
    if removed.is_some() || expected_vk_image == 0 {
        iosurface_cpu_seeds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&surface_id);
    }
    drop(removed);
}

/// If `surface_id` has never been written by a GPU command buffer (`last_write_generation == 0`)
/// and its CPU `IOSurface` seed advanced (`seed > 1`, meaning CPU `IOSurfaceUnlock` wrote pixels
/// into the shared memory buffer — e.g. `CGContext`-rendered app/SpringBoard layers), upload the
/// latest CPU pixels into the shared Vulkan `Texture` so the Metal compositor samples real pixels.
/// GPU-written surfaces (`last_write_generation > 0`) bypass this completely (zero CPU copies).
pub(crate) fn sync_iosurface_cpu_if_needed(surface_id: u32, texture: &Texture) {
    maybe_sync_cpu_iosurface_to_texture(surface_id, texture, 0);
}

fn detect_glass_sentinel_2x2(pixels: &[u8], bpr: usize) -> u8 {
    if bpr < 8 || pixels.len() < bpr + 8 {
        return 0;
    }
    let px = [
        &pixels[0..4],
        &pixels[4..8],
        &pixels[bpr..bpr + 4],
        &pixels[bpr + 4..bpr + 8],
    ];
    if px[0][0] == 0x48 && px[0][1] == 0x4D && px[0][3] == 0xFF && px[0][2] >= 1 && px[0][2] <= 254 {
        let id = px[0][2];
        if px[1..].iter().all(|p| p[0] == 0x48 && p[1] == 0x4D && p[2] == id && p[3] == 0xFF) {
            return id;
        }
    }
    if px[0][2] == 0x48 && px[0][1] == 0x4D && px[0][3] == 0xFF && px[0][0] >= 1 && px[0][0] <= 254 {
        let id = px[0][0];
        if px[1..].iter().all(|p| p[0] == id && p[1] == 0x4D && p[2] == 0x48 && p[3] == 0xFF) {
            return id;
        }
    }
    0
}

fn iosurface_glass_ids() -> &'static Mutex<HashMap<u32, u8>> {
    static MAP: OnceLock<Mutex<HashMap<u32, u8>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pixel_format_block_height(pf: PixelFormat) -> usize {
    use PixelFormat as P;
    match pf {
        P::ASTC4x2SRGB | P::ASTC4x2LDR => 2,
        P::ASTC4x4SRGB
        | P::ASTC4x4LDR
        | P::ASTC5x4SRGB
        | P::ASTC5x4LDR
        | P::ASTC8x4SRGB
        | P::ASTC8x4LDR
        | P::BC1RGBA
        | P::BC1RGBASRGB
        | P::BC2RGBA
        | P::BC2RGBASRGB
        | P::BC3RGBA
        | P::BC3RGBASRGB
        | P::BC4RUnorm
        | P::BC4RSnorm
        | P::BC5RGUnorm
        | P::BC5RGSnorm
        | P::BC6HRGBFloat
        | P::BC6HRGBUfloat
        | P::BC7RGBAUnorm
        | P::BC7RGBAUnormSRGB
        | P::EACR11Unorm
        | P::EACR11Snorm
        | P::EACRG11Unorm
        | P::EACRG11Snorm
        | P::EACRGBA8
        | P::EACRGBA8SRGB
        | P::ETC2RGB8
        | P::ETC2RGB8SRGB
        | P::ETC2RGB8A1
        | P::ETC2RGB8A1SRGB => 4,
        P::ASTC5x5SRGB
        | P::ASTC5x5LDR
        | P::ASTC6x5SRGB
        | P::ASTC6x5LDR
        | P::ASTC8x5SRGB
        | P::ASTC8x5LDR
        | P::ASTC10x5SRGB
        | P::ASTC10x5LDR => 5,
        P::ASTC6x6SRGB
        | P::ASTC6x6LDR
        | P::ASTC8x6SRGB
        | P::ASTC8x6LDR
        | P::ASTC10x6SRGB
        | P::ASTC10x6LDR => 6,
        P::ASTC8x8SRGB | P::ASTC8x8LDR | P::ASTC10x8SRGB | P::ASTC10x8LDR => 8,
        P::ASTC10x10SRGB | P::ASTC10x10LDR | P::ASTC12x10SRGB | P::ASTC12x10LDR => 10,
        P::ASTC12x12SRGB | P::ASTC12x12LDR => 12,
        _ => 1,
    }
}

pub(super) fn maybe_sync_cpu_iosurface_to_texture(surface_id: u32, texture: &Texture, tex_handle: u64) {
    if tex_handle != 0 {
        if let Some(&gid) = iosurface_glass_ids()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&surface_id)
        {
            if gid != 0 {
                crate::gpu::bridge::hm_gpu_texture_set_glass_id(tex_handle, gid);
            }
        }
    }
    if texture.storage_mode() == StorageMode::Private {
        return;
    }
    if let Some(gpu) = crate::iosurface::table().lookup_gpu_image(surface_id) {
        if gpu.last_write_generation > 0 {
            return;
        }
    }
    let is_compressed = pixel_format_block_height(texture.pixel_format()) > 1;
    let seed = crate::iosurface::table().surface_seed(surface_id);
    if !is_compressed && seed <= 1 {
        return;
    }
    let effective_seed = seed.max(1);
    {
        let seeds = iosurface_cpu_seeds()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if seeds.get(&surface_id).copied().unwrap_or(0) >= effective_seed {
            return;
        }
    }
    let mut detected_glass: u8 = 0;
    let uploaded = crate::iosurface::table()
        .with_surface_pixels(surface_id, |props, pixels| {
            if props.width != texture.width()
                || props.height != texture.height()
                || props.bytes_per_row == 0
            {
                return false;
            }
            let block_h = (props.element_height as usize)
                .max(pixel_format_block_height(texture.pixel_format()))
                .max(1);
            let rows = (props.height as usize).div_ceil(block_h);
            let needed = (props.bytes_per_row as usize).saturating_mul(rows);
            if pixels.len() < needed {
                return false;
            }
            if props.width == 2 && props.height == 2 {
                detected_glass = detect_glass_sentinel_2x2(pixels, props.bytes_per_row as usize);
            }
            let region = Region::new_2d(0, 0, props.width, props.height);
            match texture.replace_region(region, 0, 0, &pixels[..needed], props.bytes_per_row, 0) {
                Ok(()) => true,
                Err(e) => {
                    if is_compressed {
                        eprintln!(
                            "IOSurface ASTC upload failed id={surface_id} {}x{} fmt={:?} bpr={} needed={} pix={} err={e}",
                            props.width, props.height, texture.pixel_format(), props.bytes_per_row, needed, pixels.len()
                        );
                    }
                    false
                }
            }
        })
        .unwrap_or(false);
    if detected_glass != 0 {
        iosurface_glass_ids()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(surface_id, detected_glass);
        if tex_handle != 0 {
            crate::gpu::bridge::hm_gpu_texture_set_glass_id(tex_handle, detected_glass);
        }
    }
    if uploaded {
        iosurface_cpu_seeds()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(surface_id, effective_seed);
    }
}

pub(super) fn ensure_iosurface_release_hook() {
    IOSURFACE_RELEASE_HOOK_ONCE.call_once(|| {
        crate::iosurface::set_gpu_release_callback(Some(iosurface_gpu_release_cb));
    });
}

/// Look up the retained shared `metal2vulkan_runtime::Texture` for `IOSurface` `surface_id`.
pub(crate) fn lookup_iosurface_texture(surface_id: u32) -> Option<Texture> {
    let map = iosurface_textures().lock().unwrap_or_else(|e| e.into_inner());
    map.get(&surface_id).map(|entry| entry.canonical.clone())
}

pub(crate) fn scanout_texture(id: u32) -> Option<Texture> {
    let map = iosurface_textures().lock().unwrap_or_else(|e| e.into_inner());
    map.get(&id).map(SurfaceTextures::displayed)
}

pub(super) fn pending_surface_write(sid: u32, tex: &Texture) -> Option<impl FnOnce() + Clone + use<>> {
    let mut map = iosurface_textures().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.get_mut(&sid)?;
    let extent = (entry.canonical.width(), entry.canonical.height());
    entry.pending_write(tex, tex.pixel_format(), (tex.width(), tex.height()), extent)
}

pub(super) fn mark_tex_iosurface_gpu_dirty(tex_handle: u64, tex: &Texture, command: &CommandBuffer) {
    let sid = crate::gpu::bridge::hm_gpu_texture_get_iosurface_id(tex_handle);
    if sid == 0 {
        return;
    }
    if let Some(publish) = pending_surface_write(sid, tex) {
        // Publish in queue order. If the command is abandoned or registration
        // fails, the previous submitted image remains visible.
        let _ = command.add_submission_handler(Box::new(move |_| publish()));
    }
    crate::iosurface::table().mark_gpu_dirty(sid);
}

/// Synchronize a GPU-rendered `IOSurface` back into its CPU shared-memory pixel
/// buffer when a guest process (e.g. `SpringBoard` / `SplashBoard` capturing an
/// App Switcher snapshot) calls `IOSurfaceLock`.
pub(crate) fn sync_gpu_iosurface_to_cpu(
    surface_id: u32,
    dst_ptr: *mut u8,
    alloc_size: usize,
    width: u32,
    height: u32,
    bytes_per_row: u32,
    current_seed: u32,
) -> bool {
    crate::vgpu_dispatch!(sync_iosurface_to_cpu(
        surface_id,
        dst_ptr,
        alloc_size,
        width,
        height,
        bytes_per_row,
        current_seed,
    ));
    if surface_id == 0 || dst_ptr.is_null() || width == 0 || height == 0 || bytes_per_row == 0 {
        return false;
    }
    let need = (bytes_per_row as usize).saturating_mul(height as usize);
    if need == 0 || need > alloc_size {
        return false;
    }
    let Some(texture) = scanout_texture(surface_id) else {
        return false;
    };
    let queue = {
        let q = SHARED_QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        q.clone()
    };
    let Some(queue) = queue else {
        return false;
    };
    let copy_w = (width as u64).min(texture.width());
    let copy_h = (height as u64).min(texture.height());
    if copy_w == 0 || copy_h == 0 {
        return false;
    }
    let device = texture.device();
    let Ok(options) = ResourceOptions::from_raw(0) else {
        return false;
    };
    let Ok(staging) = device.new_buffer(need as u64, options) else {
        return false;
    };
    let Ok(cmd) = queue.command_buffer() else {
        return false;
    };
    let Ok(mut blit) = cmd.blit_command_encoder() else {
        return false;
    };
    if blit
        .copy_from_texture_to_buffer(
            &texture,
            0,
            0,
            Origin::new(0, 0, 0),
            Size::new(copy_w, copy_h, 1),
            &staging,
            0,
            bytes_per_row as u64,
            need as u64,
            BlitOption::None,
        )
        .is_err()
    {
        return false;
    }
    if blit.end_encoding().is_err() || cmd.commit().is_err() {
        return false;
    }
    if cmd.wait_until_completed_for(Duration::from_secs(3)).is_err() {
        return false;
    }
    if cmd.status() != CommandBufferStatus::Completed {
        return false;
    }
    let Some(contents) = staging.contents() else {
        return false;
    };
    unsafe {
        ptr::copy_nonoverlapping(contents.as_ptr().cast::<u8>(), dst_ptr, need);
    }
    iosurface_cpu_seeds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(surface_id, current_seed);
    true
}

/// Bind or allocate a `StorageMode::Private` (device-local / AFBC-ready) Vulkan `VkImage`
/// `Texture` for an `IOSurface` on the single shared `VkDevice`.
/// Subsequent calls from ANY VPM thread (`backboardd`, `SpringBoard`, apps) with the same
/// `surface_id` clone the exact same `VkImage` with zero allocation and zero CPU copy.
///
/// # Safety
/// `device` must be a live device handle (or 0 to use the shared device).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_iosurface_ensure_texture(
    device: u64,
    surface_id: u32,
    width: u64,
    height: u64,
    pixel_format: u64,
    usage: u32,
    storage_mode: u64,
    owner_pid: u32,
) -> u64 {
    #[cfg(target_os = "macos")]
    if let Some(ops) = crate::vgpu::native_metal_ops() {
        let tex_handle = unsafe {
            (ops.iosurface_ensure_texture)(
                device,
                surface_id,
                width,
                height,
                pixel_format,
                usage,
                storage_mode,
                owner_pid,
            )
        };
        if tex_handle != 0 {
            let seed = crate::iosurface::table().surface_seed(surface_id);
            let prev_seed = iosurface_cpu_seeds()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&surface_id)
                .copied()
                .unwrap_or(0);
            if seed > prev_seed {
                let uploaded = crate::iosurface::table()
                    .with_surface_pixels(surface_id, |props, pixels| {
                        if props.width == 0 || props.height == 0 || props.bytes_per_row == 0 {
                            return false;
                        }
                        let raw_fmt = u32::try_from(pixel_format).unwrap_or(80);
                        let pf = PixelFormat::try_from(raw_fmt).unwrap_or(PixelFormat::BGRA8Unorm);
                        let block_h = (props.element_height as usize)
                            .max(pixel_format_block_height(pf))
                            .max(1);
                        let rows = (props.height as usize).div_ceil(block_h);
                        let needed = (props.bytes_per_row as usize).saturating_mul(rows);
                        if pixels.len() < needed {
                            return false;
                        }
                        let region = super::types::HmMetalRegion {
                            origin_x: 0,
                            origin_y: 0,
                            origin_z: 0,
                            width: props.width.min(width),
                            height: props.height.min(height),
                            depth: 1,
                        };
                        unsafe {
                            (ops.texture_replace_region)(
                                tex_handle,
                                pixels.as_ptr().cast(),
                                needed,
                                props.bytes_per_row,
                                0,
                                &region,
                                0,
                                0,
                            ) == 0
                        }
                    })
                    .unwrap_or(false);
                if uploaded {
                    iosurface_cpu_seeds()
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(surface_id, seed);
                }
            }
        }
        return tex_handle;
    }
    protect(0, || {
        ensure_iosurface_release_hook();
        if surface_id == 0 || width == 0 || height == 0 {
            return Err("invalid IOSurface id or texture dimensions".into());
        }
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).unwrap_or(PixelFormat::BGRA8Unorm);

        // Fast path: reuse the existing shared VkImage-backed Texture if already registered.
        // If a caller wraps the same IOSurface with a different compatible pixelFormat
        // (e.g. BGRA8Unorm vs BGRA8Unorm_sRGB between BKDisplayRenderOverlay and QuartzCore),
        // create a zero-copy texture view so render pipeline color attachment formats match.
        if let Some(existing) = lookup_iosurface_texture(surface_id) {
            if existing.width() == width && existing.height() == height {
                if existing.pixel_format() == pf {
                    let h = owned_handle(existing.clone());
                    maybe_sync_cpu_iosurface_to_texture(surface_id, &existing, h);
                    return Ok(h);
                }
                if let Ok(view) = existing.new_texture_view(pf) {
                    let h = owned_handle(view.clone());
                    maybe_sync_cpu_iosurface_to_texture(surface_id, &existing, h);
                    return Ok(h);
                }
            }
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

        let mut descriptor = TextureDescriptor::texture_2d(pf, width, height, false);
        let parsed_usage = TextureUsage::try_from(usage).unwrap_or(TextureUsage::empty());
        let is_compressed = pixel_format_block_height(pf) > 1;
        descriptor.usage = if is_compressed {
            parsed_usage | TextureUsage::SHADER_READ
        } else {
            parsed_usage
                | TextureUsage::RENDER_TARGET
                | TextureUsage::SHADER_READ
                | TextureUsage::PIXEL_FORMAT_VIEW
        };
        // Respect MTLStorageModePrivate (2) for pure GPU render-target IOSurfaces
        // (AFBC-ready, zero CPU overhead), and keep MTLStorageModeShared (0) — or
        // CPU-seeded read-only IOSurfaces (e.g. CGContext icon/text layers and
        // ASTC snapshot surfaces) — as Shared so `maybe_sync_cpu_iosurface_to_texture`
        // can upload CPU pixels without hitting CpuAccessPrivate.
        let has_cpu_pixels = crate::iosurface::table().surface_seed(surface_id) > 1;
        let requested_rt = parsed_usage.contains(TextureUsage::RENDER_TARGET);
        let rt_metrics = crate::darwin::iokit_sim::render_display_metrics();
        let min_rt_w = u64::from(rt_metrics.render_width / 2).max(160);
        let min_rt_h = u64::from(rt_metrics.render_height / 2).max(160);
        let is_fullscreen_rt = requested_rt && width >= min_rt_w && height >= min_rt_h;
        let sm = if !is_compressed && storage_mode == 2 && is_fullscreen_rt && !has_cpu_pixels {
            StorageMode::Private
        } else {
            StorageMode::Shared
        };
        descriptor.resource_options = ResourceOptions::new(
            sm,
            CpuCacheMode::DefaultCache,
            HazardTrackingMode::Default,
        );
        if let Some(existing) = iosurface_textures()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&surface_id)
            .map(|entry| &entry.canonical)
            .filter(|t| t.width() == width && t.height() == height)
            .cloned()
        {
            if existing.pixel_format() == pf {
                return Ok(owned_handle(existing));
            }
            if let Ok(view) = existing.new_texture_view(pf) {
                return Ok(owned_handle(view));
            }
        }
        let texture = dev.new_texture(&descriptor).map_err(|e| e.to_string())?;
        let raw_vk_image = unsafe { texture.vk_image() }
            .map(|img| img.as_raw())
            .unwrap_or(0);

        let (canonical_handle, replaced_old) = {
            let mut map = iosurface_textures()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(winner) = map
                .get(&surface_id)
                .map(|entry| &entry.canonical)
                .filter(|t| t.width() == width && t.height() == height)
                .cloned()
            {
                if winner.pixel_format() == pf {
                    return Ok(owned_handle(winner));
                }
                if let Ok(view) = winner.new_texture_view(pf) {
                    return Ok(owned_handle(view));
                }
            }
            let old = map.insert(surface_id, SurfaceTextures::new(texture.clone()));
            // Use the raw VkImage as canonical identifier; `IOSURFACE_TEXTURES` owns the Texture lifetime.
            (raw_vk_image, old)
        };
        if let Some(prev) = replaced_old {
            iosurface_cpu_seeds()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&surface_id);
            drop(prev);
        }

        let vk_format = match pf {
            PixelFormat::BGRA8Unorm => vk::Format::B8G8R8A8_UNORM.as_raw() as u32,
            PixelFormat::RGBA8Unorm => vk::Format::R8G8B8A8_UNORM.as_raw() as u32,
            PixelFormat::RGBA16Float => vk::Format::R16G16B16A16_SFLOAT.as_raw() as u32,
            _ => vk::Format::B8G8R8A8_UNORM.as_raw() as u32,
        };
        let render_metrics = crate::darwin::iokit_sim::render_display_metrics();
        let is_fullscreen = width >= u64::from(render_metrics.render_width) / 2
            && height >= u64::from(render_metrics.render_height) / 2;

        let registered = crate::iosurface::table().register_gpu_image(
            surface_id,
            crate::iosurface::GpuBacking {
                vk_image: raw_vk_image,
                vk_image_view: 0,
                vk_device_memory: 0,
                metal_texture_handle: canonical_handle,
                width: width as u32,
                height: height as u32,
                vk_format,
                is_private_gpu: sm == StorageMode::Private,
                owner_pid,
                last_write_generation: 0,
                is_fullscreen_candidate: is_fullscreen,
                ..Default::default()
            },
        );
        if !registered {
            let mut map = iosurface_textures()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if map
                .get(&surface_id)
                .is_some_and(|t| unsafe { t.canonical.vk_image() }.map(|i| i.as_raw()).unwrap_or(0) == raw_vk_image)
            {
                map.remove(&surface_id);
            }
            return Err(format!("IOSurface {surface_id} released before GPU registration"));
        }

        maybe_sync_cpu_iosurface_to_texture(surface_id, &texture, 0);
        Ok(owned_handle(texture))
    })
}
