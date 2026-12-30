use super::command_buffer::command_buffer_failure;
use super::ffi::{handle_ref, owned_handle, protect, release_handle};
use super::types::{HmMetalRegion, HmMetalTextureInfo};
use metal2vulkan::metal::{
    PixelFormat, TextureSwizzle, TextureSwizzleChannels, TextureType, TextureUsage,
};
use metal2vulkan_runtime::{
    Buffer, CommandBuffer, CommandBufferStatus, CpuCacheMode, Device,
    HazardTrackingMode, Region, ResourceOptions, StorageMode, Texture,
    TextureDescriptor,
};
use std::ffi::c_void;
use std::ptr;
use std::time::Duration;

/// Create a shared 2D BGRA8 texture for CARenderer and real blit readback,
/// matching `MTLTextureDescriptor`'s default storage mode and preserving Store.
/// `usage` contains Metal `MTLTextureUsage` bits. Returns zero on failure.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_bgra8_texture(
    device: u64,
    width: u64,
    height: u64,
    usage: u32,
) -> u64 {
    protect(0, || {
        new_2d_texture(
            device,
            width,
            height,
            usage,
            PixelFormat::BGRA8Unorm.as_raw(),
        )
    })
}

/// Create a shared, single-level 2D texture with the descriptor's real pixel
/// format. This is the upload/render-target path used by CoreAnimation.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_texture(
    device: u64,
    width: u64,
    height: u64,
    usage: u32,
    pixel_format: u64,
) -> u64 {
    protect(0, || {
        let pixel_format = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        new_2d_texture(device, width, height, usage, pixel_format)
    })
}

fn new_2d_texture(
    device: u64,
    width: u64,
    height: u64,
    usage: u32,
    pixel_format: u32,
) -> Result<u64, String> {
    new_shaped_texture(device, width, height, 1, 2, usage, pixel_format)
}

/// Create a single-level, single-slice 2D or 3D texture using the backend's
/// actual texture shape. The dimensions are never flattened to a 2D image.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_shaped_texture(
    device: u64,
    width: u64,
    height: u64,
    depth: u64,
    texture_type: u64,
    usage: u32,
    pixel_format: u64,
) -> u64 {
    protect(0, || {
        let pixel_format = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        new_shaped_texture(
            device,
            width,
            height,
            depth,
            texture_type,
            usage,
            pixel_format,
        )
    })
}

fn new_shaped_texture(
    device: u64,
    width: u64,
    height: u64,
    depth: u64,
    texture_type: u64,
    usage: u32,
    pixel_format: u32,
) -> Result<u64, String> {
    if width == 0 || height == 0 || depth == 0 {
        return Err("texture dimensions must be nonzero".into());
    }
    if !matches!(texture_type, 2 | 7) || (texture_type == 2 && depth != 1) {
        return Err("only 2D and 3D texture shapes are supported".into());
    }
    let pixel_format = PixelFormat::try_from(pixel_format).map_err(|e| e.to_string())?;
    let usage = TextureUsage::try_from(usage).map_err(|e| e.to_string())?;
    let mut descriptor = TextureDescriptor::texture_2d(pixel_format, width, height, false);
    descriptor.texture_type = if texture_type == 7 {
        TextureType::Type3D
    } else {
        TextureType::Type2D
    };
    descriptor.depth = depth;
    descriptor.usage = usage;
    descriptor.resource_options = ResourceOptions::new(
        StorageMode::Shared,
        CpuCacheMode::DefaultCache,
        HazardTrackingMode::Default,
    );
    let texture = unsafe { handle_ref::<Device>(device, "device")? }
        .new_texture(&descriptor)
        .map_err(|e| e.to_string())?;
    Ok(owned_handle(texture))
}

/// Clone (retain) a texture handle.
///
/// # Safety
/// `texture` must be a live texture handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_clone(texture: u64) -> u64 {
    crate::vgpu_dispatch!(texture_clone(texture));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Texture>(texture, "texture")? }.clone(),
        ))
    })
}

/// Copy a completed BGRA render target into an independent shared texture.
/// The returned handle can be read after the renderer reuses its destination.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_snapshot(texture: u64) -> u64 {
    use metal2vulkan_runtime::{Origin, Size};
    protect(0, || {
        let source = unsafe { handle_ref::<Texture>(texture, "texture")? };
        if source.texture_type() != TextureType::Type2D
            || source.pixel_format() != PixelFormat::BGRA8Unorm
            || source.storage_mode() != StorageMode::Shared
            || source.mipmap_level_count() != 1
            || source.array_length() != 1
            || source.depth() != 1
        {
            return Err("texture snapshot requires a single shared BGRA 2D texture".into());
        }
        let device = source.device();
        let mut descriptor = TextureDescriptor::texture_2d(
            PixelFormat::BGRA8Unorm,
            source.width(),
            source.height(),
            false,
        );
        descriptor.usage = source.usage();
        descriptor.resource_options = source.resource_options();
        let destination = device.new_texture(&descriptor).map_err(|e| e.to_string())?;
        let queue = device.new_command_queue().map_err(|e| e.to_string())?;
        let command = queue.command_buffer().map_err(|e| e.to_string())?;
        let mut blit = command.blit_command_encoder().map_err(|e| e.to_string())?;
        blit.copy_from_texture_to_texture(
            source,
            0,
            0,
            Origin::new(0, 0, 0),
            Size::new(source.width(), source.height(), 1),
            &destination,
            0,
            0,
            Origin::new(0, 0, 0),
        )
        .map_err(|e| e.to_string())?;
        blit.end_encoding().map_err(|e| e.to_string())?;
        command.commit().map_err(|e| e.to_string())?;
        command
            .wait_until_completed_for(Duration::from_secs(60))
            .map_err(|_| "texture snapshot timed out".to_string())?;
        if command.status() != CommandBufferStatus::Completed {
            return Err(command_buffer_failure(&command));
        }
        Ok(owned_handle(destination))
    })
}

/// Copy the current attachment on the command buffer that produced it.
/// Keeping the blit in this stream gives the following render pass a real
/// attachment-load boundary without a second queue or a CPU wait.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_copy_on_command_buffer(
    texture: u64,
    command_buffer: u64,
) -> u64 {
    crate::vgpu_dispatch!(texture_copy_on_command_buffer(texture, command_buffer));
    use metal2vulkan_runtime::{Origin, Size};
    protect(0, || {
        let source = unsafe { handle_ref::<Texture>(texture, "texture")? };
        if source.texture_type() != TextureType::Type2D
            || source.pixel_format() != PixelFormat::BGRA8Unorm
            || source.storage_mode() != StorageMode::Shared
            || source.mipmap_level_count() != 1
            || source.array_length() != 1
            || source.depth() != 1
        {
            return Err("attachment copy requires a single shared BGRA 2D texture".into());
        }
        let mut descriptor = TextureDescriptor::texture_2d(
            PixelFormat::BGRA8Unorm,
            source.width(),
            source.height(),
            false,
        );
        descriptor.usage = source.usage();
        descriptor.resource_options = source.resource_options();
        let destination = source
            .device()
            .new_texture(&descriptor)
            .map_err(|e| e.to_string())?;
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let mut blit = command.blit_command_encoder().map_err(|e| e.to_string())?;
        blit.copy_from_texture_to_texture(
            source,
            0,
            0,
            Origin::new(0, 0, 0),
            Size::new(source.width(), source.height(), 1),
            &destination,
            0,
            0,
            Origin::new(0, 0, 0),
        )
        .map_err(|e| e.to_string())?;
        blit.end_encoding().map_err(|e| e.to_string())?;
        Ok(owned_handle(destination))
    })
}

/// Copy a 2D BGRA8 render target directly into a host-visible shared buffer on
/// an existing command buffer. Eliminates the extra texture snapshot allocation
/// and the second GPU queue submission/fence wait performed by `Texture::get_bytes`.
/// Returns zero on success and one on failure.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_copy_to_buffer_on_command_buffer(
    texture: u64,
    buffer: u64,
    command_buffer: u64,
    bytes_per_row: u64,
    bytes_per_image: u64,
) -> i32 {
    crate::vgpu_dispatch!(texture_copy_to_buffer_on_command_buffer(texture, buffer, command_buffer, bytes_per_row, bytes_per_image));
    use metal2vulkan_runtime::{BlitOption, Origin, Size};
    protect(1, || {
        let source = unsafe { handle_ref::<Texture>(texture, "texture")? };
        if source.texture_type() != TextureType::Type2D
            || source.pixel_format() != PixelFormat::BGRA8Unorm
            || source.mipmap_level_count() != 1
            || source.array_length() != 1
            || source.depth() != 1
        {
            return Err("buffer blit requires a single 2D BGRA8 texture".into());
        }
        let destination = unsafe { handle_ref::<Buffer>(buffer, "buffer")? };
        let row_bytes = source
            .width()
            .checked_mul(4)
            .ok_or_else(|| "texture row byte overflow".to_string())?;
        if bytes_per_row < row_bytes {
            return Err("destination bytes_per_row is smaller than texture row".into());
        }
        let min_len = bytes_per_row
            .checked_mul(source.height().saturating_sub(1))
            .and_then(|v| v.checked_add(row_bytes))
            .ok_or_else(|| "destination buffer size overflow".to_string())?;
        if destination.length() < min_len {
            return Err("destination buffer is smaller than texture readback extent".into());
        }
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let mut blit = command.blit_command_encoder().map_err(|e| e.to_string())?;
        blit.copy_from_texture_to_buffer(
            source,
            0,
            0,
            Origin::new(0, 0, 0),
            Size::new(source.width(), source.height(), 1),
            destination,
            0,
            bytes_per_row,
            bytes_per_image,
            BlitOption::None,
        )
        .map_err(|e| e.to_string())?;
        blit.end_encoding().map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Release a texture handle. Zero is accepted.
///
/// # Safety
/// `texture` must be zero or a live texture handle owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_release(texture: u64) {
    crate::vgpu_dispatch!(texture_release(texture));
    protect((), || {
        unsafe { release_handle::<Texture>(texture) };
        Ok(())
    });
}

/// Clone the texture's device into a new owned handle.
///
/// # Safety
/// `texture` must be a live texture handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_device(texture: u64) -> u64 {
    crate::vgpu_dispatch!(texture_device(texture));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Texture>(texture, "texture")? }
                .device()
                .clone(),
        ))
    })
}

/// Read real texture properties. Returns zero on success and one on failure.
///
/// # Safety
/// `texture` must be live and `info` must address a writable info structure.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_info(
    texture: u64,
    info: *mut HmMetalTextureInfo,
) -> i32 {
    crate::vgpu_dispatch!(texture_info(texture, info));
    protect(1, || {
        if info.is_null() {
            return Err("null texture info output".into());
        }
        let texture = unsafe { handle_ref::<Texture>(texture, "texture")? };
        let value = HmMetalTextureInfo {
            device_registry_id: texture.device().registry_id(),
            pixel_format: u64::from(texture.pixel_format().as_raw()),
            texture_type: u64::from(texture.texture_type().as_raw()),
            width: texture.width(),
            height: texture.height(),
            depth: texture.depth(),
            mipmap_level_count: texture.mipmap_level_count(),
            array_length: texture.array_length(),
            sample_count: texture.sample_count(),
            usage: u64::from(texture.usage().as_raw()),
            storage_mode: texture.storage_mode().raw(),
            cpu_cache_mode: texture.cpu_cache_mode().raw(),
            hazard_tracking_mode: texture.hazard_tracking_mode().raw(),
            resource_options: texture.resource_options().raw(),
            allow_gpu_optimized_contents: u64::from(texture.allow_gpu_optimized_contents()),
        };
        // SAFETY: the caller supplies the writable output structure.
        unsafe { *info = value };
        Ok(0)
    })
}

/// Synchronously read texels through `Texture::get_bytes` (Metal `getBytes`).
/// Returns zero on success and one on failure.
///
/// # Safety
/// `texture` must be live, `region` must be readable, and `output` must address
/// `output_len` writable bytes with the supplied row/image strides.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_get_bytes(
    texture: u64,
    output: *mut c_void,
    output_len: usize,
    bytes_per_row: u64,
    bytes_per_image: u64,
    region: *const HmMetalRegion,
    level: u64,
    slice: u64,
) -> i32 {
    crate::vgpu_dispatch!(texture_get_bytes(texture, output, output_len, bytes_per_row, bytes_per_image, region, level, slice));
    protect(1, || {
        if output.is_null() || region.is_null() {
            return Err("null texture readback argument".into());
        }
        let region = unsafe { *region };
        let bytes = unsafe { std::slice::from_raw_parts_mut(output.cast::<u8>(), output_len) };
        let texture = unsafe { handle_ref::<Texture>(texture, "texture")? };
        if texture.storage_mode() == StorageMode::Private {
            use metal2vulkan_runtime::{BlitOption, Origin, Size};
            let device = texture.device();
            let options = ResourceOptions::from_raw(0).map_err(|e| e.to_string())?;
            let staging = device
                .new_buffer(output_len as u64, options)
                .map_err(|e| e.to_string())?;
            let queue = device.new_command_queue().map_err(|e| e.to_string())?;
            let cmd = queue.command_buffer().map_err(|e| e.to_string())?;
            let mut blit = cmd.blit_command_encoder().map_err(|e| e.to_string())?;
            let bpi = if bytes_per_image != 0 {
                bytes_per_image
            } else {
                bytes_per_row.saturating_mul(region.height)
            };
            blit.copy_from_texture_to_buffer(
                texture,
                slice,
                level,
                Origin::new(region.origin_x, region.origin_y, region.origin_z),
                Size::new(region.width, region.height, region.depth),
                &staging,
                0,
                bytes_per_row,
                bpi,
                BlitOption::None,
            )
            .map_err(|e| e.to_string())?;
            blit.end_encoding().map_err(|e| e.to_string())?;
            cmd.commit().map_err(|e| e.to_string())?;
            cmd.wait_until_completed_for(Duration::from_secs(10))
                .map_err(|_| "private texture readback timed out".to_string())?;
            if cmd.status() != CommandBufferStatus::Completed {
                return Err(command_buffer_failure(&cmd));
            }
            let contents = staging
                .contents()
                .ok_or_else(|| "staging buffer has no CPU contents".to_string())?;
            unsafe {
                ptr::copy_nonoverlapping(contents.as_ptr().cast::<u8>(), bytes.as_mut_ptr(), output_len)
            };
            return Ok(0);
        }
        texture
            .get_bytes(
                bytes,
                bytes_per_row,
                bytes_per_image,
                Region::new_3d(
                    region.origin_x,
                    region.origin_y,
                    region.origin_z,
                    region.width,
                    region.height,
                    region.depth,
                ),
                level,
                slice,
            )
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Read the host probe's offscreen target directly via GPU blit.
/// The texture must be live and output must cover 128 * 128 * 4 bytes.
#[cfg(target_os = "macos")]
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_probe_blit_128(texture: u64, output: *mut u8) -> i32 {
    use metal2vulkan_runtime::{BlitOption, Origin, Size};
    protect(1, || {
        const LEN: usize = 128 * 128 * 4;
        let texture = unsafe { handle_ref::<Texture>(texture, "texture")? };
        if output.is_null() || texture.width() != 128 || texture.height() != 128 {
            return Err("invalid offscreen target for the probe".into());
        }
        let device = texture.device();
        let options = ResourceOptions::from_raw(0).map_err(|e| e.to_string())?;
        let staging = device
            .new_buffer(LEN as u64, options)
            .map_err(|e| e.to_string())?;
        let queue = device.new_command_queue().map_err(|e| e.to_string())?;
        let cmd = queue.command_buffer().map_err(|e| e.to_string())?;
        let mut blit = cmd.blit_command_encoder().map_err(|e| e.to_string())?;
        blit.copy_from_texture_to_buffer(
            texture,
            0,
            0,
            Origin::new(0, 0, 0),
            Size::new(128, 128, 1),
            &staging,
            0,
            128 * 4,
            LEN as u64,
            BlitOption::None,
        )
        .map_err(|e| e.to_string())?;
        blit.end_encoding().map_err(|e| e.to_string())?;
        cmd.commit().map_err(|e| e.to_string())?;
        cmd.wait_until_completed_for(Duration::from_secs(5))
            .map_err(|_| "probe blit timed out".to_string())?;
        if cmd.status() != CommandBufferStatus::Completed {
            return Err(command_buffer_failure(&cmd));
        }
        let contents = staging
            .contents()
            .ok_or_else(|| "probe staging has no CPU contents".to_string())?;
        unsafe { ptr::copy_nonoverlapping(contents.as_ptr().cast::<u8>(), output, LEN) };
        Ok(0)
    })
}

/// Upload real caller-owned texels through `Texture::replace_region` (Metal
/// `replaceRegion`). The runtime consumes the bytes synchronously; no pointer
/// is retained after this call.
///
/// # Safety
/// `texture` must be live, `region` readable, and `bytes` must address
/// `bytes_len` readable bytes with the supplied row/image strides.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_replace_region(
    texture: u64,
    bytes: *const c_void,
    bytes_len: usize,
    bytes_per_row: u64,
    bytes_per_image: u64,
    region: *const HmMetalRegion,
    level: u64,
    slice: u64,
) -> i32 {
    crate::vgpu_dispatch!(texture_replace_region(texture, bytes, bytes_len, bytes_per_row, bytes_per_image, region, level, slice));
    protect(1, || {
        if bytes.is_null() || region.is_null() {
            return Err("null texture upload argument".into());
        }
        let region = unsafe { *region };
        let bytes = unsafe { std::slice::from_raw_parts(bytes.cast::<u8>(), bytes_len) };
        unsafe { handle_ref::<Texture>(texture, "texture")? }
            .replace_region(
                Region::new_3d(
                    region.origin_x,
                    region.origin_y,
                    region.origin_z,
                    region.width,
                    region.height,
                    region.depth,
                ),
                level,
                slice,
                bytes,
                bytes_per_row,
                bytes_per_image,
            )
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Return the runtime texture's actual protection options (Metal's default is
/// zero; this runtime does not manufacture protected resources).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_protection_options(texture: u64) -> u64 {
    crate::vgpu_dispatch!(texture_protection_options(texture));
    protect(0, || {
        Ok(unsafe { handle_ref::<Texture>(texture, "texture")? }.protection_options())
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
enum DepthStencilPixelFormat {
    Depth16Unorm = 250,
    Depth32Float = 252,
    Stencil8 = 253,
    Depth24UnormStencil8 = 255,
    Depth32FloatStencil8 = 260,
    X32Stencil8 = 261,
    X24Stencil8 = 262,
}

impl DepthStencilPixelFormat {
    const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            250 => Some(Self::Depth16Unorm),
            252 => Some(Self::Depth32Float),
            253 => Some(Self::Stencil8),
            255 => Some(Self::Depth24UnormStencil8),
            260 => Some(Self::Depth32FloatStencil8),
            261 => Some(Self::X32Stencil8),
            262 => Some(Self::X24Stencil8),
            _ => None,
        }
    }
}

fn is_depth_or_stencil_format(raw_format: u32) -> bool {
    DepthStencilPixelFormat::from_raw(raw_format).is_some()
}

pub(super) fn decode_swizzle(raw: u32) -> Result<TextureSwizzleChannels, String> {
    let ch = |shift: u32| -> Result<TextureSwizzle, String> {
        TextureSwizzle::try_from((raw >> shift) & 0xff).map_err(|e| e.to_string())
    };
    Ok(TextureSwizzleChannels::new(ch(0)?, ch(8)?, ch(16)?, ch(24)?))
}

fn encode_swizzle(swizzle: TextureSwizzleChannels) -> u32 {
    (swizzle.red.as_raw() & 0xff)
        | ((swizzle.green.as_raw() & 0xff) << 8)
        | ((swizzle.blue.as_raw() & 0xff) << 16)
        | ((swizzle.alpha.as_raw() & 0xff) << 24)
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_texture_ex2(
    device: u64,
    width: u64,
    height: u64,
    depth: u64,
    mipmap_level_count: u64,
    array_length: u64,
    sample_count: u64,
    texture_type: u64,
    usage: u32,
    pixel_format: u64,
    storage_mode: u64,
    swizzle: u32,
) -> u64 {
    crate::vgpu_dispatch!(device_new_texture_ex2(device, width, height, depth, mipmap_level_count, array_length, sample_count, texture_type, usage, pixel_format, storage_mode, swizzle));
    protect(0, || {
        if width == 0 || height == 0 || depth == 0 {
            return Err("texture dimensions must be nonzero".into());
        }
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pixel_format = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let raw_usage = usage;
        let usage = TextureUsage::try_from(raw_usage).map_err(|e| e.to_string())?;
        let tex_type = TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut descriptor = TextureDescriptor::texture_2d(
            pixel_format,
            width,
            height,
            mipmap_level_count > 1,
        );
        descriptor.texture_type = tex_type;
        descriptor.depth = depth;
        descriptor.mipmap_level_count = mipmap_level_count.max(1);
        descriptor.array_length = array_length.max(1);
        descriptor.sample_count = sample_count.max(1);
        descriptor.usage = usage;
        descriptor.swizzle = decode_swizzle(swizzle)?;
        let is_transient_rt = (usage.contains(TextureUsage::RENDER_TARGET)
            || is_depth_or_stencil_format(raw_fmt)
            || sample_count > 1)
            && !usage.contains(TextureUsage::SHADER_READ)
            && (raw_usage & 0x02) == 0; // not MTLTextureUsageShaderWrite
        let sm = if storage_mode == 3
            && crate::gpu::capabilities().has_lazily_allocated_memory
            && is_transient_rt
        {
            StorageMode::Memoryless
        } else if is_depth_or_stencil_format(raw_fmt)
            || sample_count > 1
            || texture_type == 4
            || storage_mode == 2
            || storage_mode == 3
        {
            StorageMode::Private
        } else {
            StorageMode::Shared
        };
        descriptor.resource_options = ResourceOptions::new(
            sm,
            CpuCacheMode::DefaultCache,
            HazardTrackingMode::Default,
        );
        let texture = unsafe { handle_ref::<Device>(device, "device")? }
            .new_texture(&descriptor)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(texture))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_texture_ex(
    device: u64,
    width: u64,
    height: u64,
    depth: u64,
    mipmap_level_count: u64,
    array_length: u64,
    sample_count: u64,
    texture_type: u64,
    usage: u32,
    pixel_format: u64,
    storage_mode: u64,
) -> u64 {
    unsafe {
        hm_metal_objc_device_new_texture_ex2(
            device,
            width,
            height,
            depth,
            mipmap_level_count,
            array_length,
            sample_count,
            texture_type,
            usage,
            pixel_format,
            storage_mode,
            encode_swizzle(TextureSwizzleChannels::DEFAULT),
        )
    }
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_new_texture(
    buffer: u64,
    width: u64,
    height: u64,
    depth: u64,
    mipmap_level_count: u64,
    array_length: u64,
    sample_count: u64,
    texture_type: u64,
    usage: u32,
    pixel_format: u64,
    swizzle: u32,
    offset: u64,
    bytes_per_row: u64,
    bytes_per_image: u64,
    is_linear_spi: u64,
) -> u64 {
    crate::vgpu_dispatch!(buffer_new_texture(buffer, width, height, depth, mipmap_level_count, array_length, sample_count, texture_type, usage, pixel_format, swizzle, offset, bytes_per_row, bytes_per_image, is_linear_spi));
    protect(0, || {
        if width == 0 || height == 0 || depth == 0 {
            return Err("buffer texture dimensions must be nonzero".into());
        }
        let buf = unsafe { handle_ref::<Buffer>(buffer, "buffer")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let parsed_usage = TextureUsage::try_from(usage).map_err(|e| e.to_string())?;
        let tex_type =
            TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let mut descriptor =
            TextureDescriptor::texture_2d(pf, width, height, mipmap_level_count > 1);
        descriptor.texture_type = tex_type;
        descriptor.depth = depth;
        descriptor.mipmap_level_count = mipmap_level_count.max(1);
        descriptor.array_length = array_length.max(1);
        descriptor.sample_count = sample_count.max(1);
        descriptor.usage = parsed_usage;
        descriptor.swizzle = decode_swizzle(swizzle)?;
        descriptor.resource_options = buf.resource_options();
        let tex = if is_linear_spi != 0 {
            buf.new_linear_texture(&descriptor, offset, bytes_per_row, bytes_per_image)
        } else {
            buf.new_texture(&descriptor, offset, bytes_per_row)
        }
        .map_err(|e| e.to_string())?;
        Ok(owned_handle(tex))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_new_view(
    texture: u64,
    pixel_format: u64,
) -> u64 {
    crate::vgpu_dispatch!(texture_new_view(texture, pixel_format));
    protect(0, || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let view = tex.new_texture_view(pf).map_err(|e| e.to_string())?;
        Ok(owned_handle(view))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_new_view_range(
    texture: u64,
    pixel_format: u64,
    texture_type: u64,
    level_start: u64,
    level_len: u64,
    slice_start: u64,
    slice_len: u64,
) -> u64 {
    crate::vgpu_dispatch!(texture_new_view_range(texture, pixel_format, texture_type, level_start, level_len, slice_start, slice_len));
    protect(0, || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let tt = TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let levels = level_start..level_start.saturating_add(level_len);
        let slices = slice_start..slice_start.saturating_add(slice_len);
        let view = tex
            .new_texture_view_with_levels_slices(pf, tt, levels, slices)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(view))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_new_view_swizzle(
    texture: u64,
    pixel_format: u64,
    texture_type: u64,
    level_start: u64,
    level_len: u64,
    slice_start: u64,
    slice_len: u64,
    swizzle: u32,
) -> u64 {
    crate::vgpu_dispatch!(texture_new_view_swizzle(texture, pixel_format, texture_type, level_start, level_len, slice_start, slice_len, swizzle));
    protect(0, || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let tt = TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let levels = level_start..level_start.saturating_add(level_len);
        let slices = slice_start..slice_start.saturating_add(slice_len);
        let sw = decode_swizzle(swizzle)?;
        let view = tex
            .new_texture_view_with_swizzle(pf, tt, levels, slices, sw)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(view))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_swizzle(texture: u64) -> u32 {
    crate::vgpu_dispatch!(texture_swizzle(texture));
    protect(encode_swizzle(TextureSwizzleChannels::DEFAULT), || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        Ok(encode_swizzle(tex.swizzle()))
    })
}
