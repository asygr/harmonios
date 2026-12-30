use super::ffi::{handle_ref, owned_handle, protect, release_handle};
use super::texture::decode_swizzle;
use metal2vulkan::metal::{PixelFormat, TextureType, TextureUsage};
use metal2vulkan_runtime::{
    Buffer, CpuCacheMode, Device, HazardTrackingMode, Heap, HeapDescriptor, HeapType,
    HostMemory, ResourceOptions, StorageMode, TextureDescriptor,
};
use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;

/// Create a real buffer, copying bytes when `bytes` is non-null and otherwise
/// returning Metal's zero-initialized buffer of `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_buffer(
    device: u64,
    bytes: *const u8,
    length: u64,
    options: u64,
) -> u64 {
    crate::vgpu_dispatch!(device_new_buffer(device, bytes, length, options));
    protect(0, || {
        let device = unsafe { handle_ref::<Device>(device, "device")? };
        let options = ResourceOptions::from_raw(options).map_err(|e| e.to_string())?;
        let buffer = if bytes.is_null() {
            device.new_buffer(length, options)
        } else {
            let length = usize::try_from(length).map_err(|e| e.to_string())?;
            let bytes = unsafe { std::slice::from_raw_parts(bytes, length) };
            device.new_buffer_with_bytes(bytes, options)
        }
        .map_err(|e| e.to_string())?;
        Ok(owned_handle(buffer))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_clone(buffer: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Buffer>(buffer, "buffer")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_release(buffer: u64) {
    crate::vgpu_dispatch!(buffer_release(buffer));
    protect((), || {
        unsafe { release_handle::<Buffer>(buffer) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_device(buffer: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Buffer>(buffer, "buffer")? }
                .device()
                .clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_length(buffer: u64) -> u64 {
    crate::vgpu_dispatch!(buffer_length(buffer));
    protect(0, || {
        Ok(unsafe { handle_ref::<Buffer>(buffer, "buffer")? }.length())
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_contents(buffer: u64) -> *mut c_void {
    crate::vgpu_dispatch!(buffer_contents(buffer));
    protect(ptr::null_mut(), || {
        let contents = unsafe { handle_ref::<Buffer>(buffer, "buffer")? }
            .contents()
            .ok_or_else(|| "buffer has no CPU contents".to_string())?;
        Ok(contents.as_ptr().cast::<c_void>())
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_heap(
    device: u64,
    size: u64,
    heap_type: u64,
    storage_mode: u64,
    address_ptr: u64,
) -> u64 {
    protect(0, || {
        if size == 0 {
            return Err("heap size must be nonzero".into());
        }
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let ht = match heap_type {
            1 => HeapType::Placement,
            _ => HeapType::Automatic,
        };
        let sm = if address_ptr != 0 {
            StorageMode::Shared
        } else if storage_mode == 2 {
            StorageMode::Private
        } else {
            StorageMode::Shared
        };
        let opts = ResourceOptions::new(
            sm,
            CpuCacheMode::DefaultCache,
            HazardTrackingMode::Default,
        );
        let desc = HeapDescriptor::new(ht, size, opts);
        let heap = if let Some(ptr) = std::ptr::NonNull::new(address_ptr as *mut u8) {
            let mem = HostMemory::new(ptr).with_import_gate(Arc::new(|_| false));
            unsafe { dev.new_heap_with_bytes_no_copy(mem, &desc, None, None) }
                .map_err(|e| e.to_string())?
        } else {
            dev.new_heap(&desc).map_err(|e| e.to_string())?
        };
        Ok(owned_handle(heap))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_new_texture(
    heap: u64,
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
    has_offset: u32,
) -> u64 {
    protect(0, || {
        if width == 0 || height == 0 || depth == 0 {
            return Err("heap texture dimensions must be nonzero".into());
        }
        let heap_ref = unsafe { handle_ref::<Heap>(heap, "heap")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let usage = TextureUsage::try_from(usage).map_err(|e| e.to_string())?;
        let tex_type = TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut descriptor = TextureDescriptor::texture_2d(
            pf,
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
        descriptor.resource_options = ResourceOptions::new(
            heap_ref.storage_mode(),
            CpuCacheMode::DefaultCache,
            HazardTrackingMode::Default,
        );
        let tex = if has_offset != 0 {
            heap_ref.new_texture_at_offset(&descriptor, offset)
        } else {
            heap_ref.new_texture(&descriptor)
        }
        .map_err(|e| e.to_string())?;
        Ok(owned_handle(tex))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_new_buffer(
    heap: u64,
    length: u64,
    options: u64,
    offset: u64,
    has_offset: u32,
) -> u64 {
    protect(0, || {
        let heap_ref = unsafe { handle_ref::<Heap>(heap, "heap")? };
        let _ = options;
        let opts = ResourceOptions::new(
            heap_ref.storage_mode(),
            CpuCacheMode::DefaultCache,
            HazardTrackingMode::Default,
        );
        let buf = if has_offset != 0 {
            heap_ref.new_buffer_at_offset(length, opts, offset)
        } else {
            heap_ref.new_buffer(length, opts)
        }
        .map_err(|e| e.to_string())?;
        Ok(owned_handle(buf))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_size(heap: u64) -> u64 {
    protect(0, || Ok(unsafe { handle_ref::<Heap>(heap, "heap")? }.size()))
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_used_size(heap: u64) -> u64 {
    protect(0, || Ok(unsafe { handle_ref::<Heap>(heap, "heap")? }.used_size()))
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_max_available_size(heap: u64, alignment: u64) -> u64 {
    protect(0, || {
        unsafe { handle_ref::<Heap>(heap, "heap")? }
            .max_available_size(alignment)
            .map_err(|e| e.to_string())
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_heap_release(heap: u64) {
    protect((), || {
        unsafe { release_handle::<Heap>(heap) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_heap_texture_size_and_align(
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
    out_size: *mut u64,
    out_align: *mut u64,
) -> bool {
    protect(false, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let raw_fmt = u32::try_from(pixel_format).map_err(|e| e.to_string())?;
        let pf = PixelFormat::try_from(raw_fmt).map_err(|e| e.to_string())?;
        let usage = TextureUsage::try_from(usage).map_err(|e| e.to_string())?;
        let tex_type = TextureType::try_from(u32::try_from(texture_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let mut descriptor = TextureDescriptor::texture_2d(pf, width.max(1), height.max(1), mipmap_level_count > 1);
        descriptor.texture_type = tex_type;
        descriptor.depth = depth.max(1);
        descriptor.mipmap_level_count = mipmap_level_count.max(1);
        descriptor.array_length = array_length.max(1);
        descriptor.sample_count = sample_count.max(1);
        descriptor.usage = usage;
        descriptor.swizzle = decode_swizzle(swizzle)?;
        let sm = if storage_mode == 2 { StorageMode::Private } else { StorageMode::Shared };
        descriptor.resource_options = ResourceOptions::new(sm, CpuCacheMode::DefaultCache, HazardTrackingMode::Default);
        let sa = dev.heap_texture_size_and_align(&descriptor).map_err(|e| e.to_string())?;
        if !out_size.is_null() {
            unsafe { *out_size = sa.size };
        }
        if !out_align.is_null() {
            unsafe { *out_align = sa.align };
        }
        Ok(true)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_heap_buffer_size_and_align(
    device: u64,
    length: u64,
    options: u64,
    out_size: *mut u64,
    out_align: *mut u64,
) -> bool {
    protect(false, || {
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        let sm = if ((options >> 4) & 0xf) == 2 { StorageMode::Private } else { StorageMode::Shared };
        let opts = ResourceOptions::new(sm, CpuCacheMode::DefaultCache, HazardTrackingMode::Default);
        let sa = dev.heap_buffer_size_and_align(length, opts);
        if !out_size.is_null() {
            unsafe { *out_size = sa.size };
        }
        if !out_align.is_null() {
            unsafe { *out_align = sa.align };
        }
        Ok(true)
    })
}
