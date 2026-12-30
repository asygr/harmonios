use super::ffi::{handle_mut, handle_ref, owned_handle, protect, release_handle};
use super::iosurface::{mark_tex_iosurface_gpu_dirty, pending_surface_write};
use metal2vulkan::metal::{BarrierScope, BindingAccess};
use metal2vulkan_runtime::{
    BlitCommandEncoder, BlitOption, Buffer, CommandBuffer, ComputeCommandEncoder,
    ComputePipelineState, Origin, SamplerState, Size, Texture,
};
use std::collections::HashMap;

struct BlitHandle {
    encoder: BlitCommandEncoder,
    command: CommandBuffer,
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_blit_encoder(command_buffer: u64) -> u64 {
    crate::vgpu_dispatch!(command_buffer_blit_encoder(command_buffer));
    protect(0, || {
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let encoder = command.blit_command_encoder().map_err(|e| e.to_string())?;
        Ok(owned_handle(BlitHandle { encoder, command: command.clone() }))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_release(encoder: u64) {
    crate::vgpu_dispatch!(blit_release(encoder));
    protect((), || {
        unsafe { release_handle::<BlitHandle>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_end(encoder: u64) -> i32 {
    crate::vgpu_dispatch!(blit_end(encoder));
    protect(1, || {
        if encoder == 0 || encoder > usize::MAX as u64 {
            return Err(format!("invalid blit encoder handle {encoder:#x}"));
        }
        let encoder = unsafe { Box::from_raw(encoder as usize as *mut BlitHandle) };
        encoder.encoder.end_encoding().map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_copy_buffer_to_buffer(
    encoder: u64,
    src_buffer: u64,
    src_offset: u64,
    dst_buffer: u64,
    dst_offset: u64,
    size: u64,
) -> i32 {
    crate::vgpu_dispatch!(blit_copy_buffer_to_buffer(encoder, src_buffer, src_offset, dst_buffer, dst_offset, size));
    protect(1, || {
        let src = unsafe { handle_ref::<Buffer>(src_buffer, "source buffer")? };
        let dst = unsafe { handle_ref::<Buffer>(dst_buffer, "destination buffer")? };
        unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? }.encoder
            .copy_from_buffer_to_buffer(src, src_offset, dst, dst_offset, size)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_copy_buffer_to_texture(
    encoder: u64,
    src_buffer: u64,
    src_offset: u64,
    src_bytes_per_row: u64,
    src_bytes_per_image: u64,
    w: u64,
    h: u64,
    d: u64,
    dst_texture: u64,
    dst_slice: u64,
    dst_level: u64,
    dst_x: u64,
    dst_y: u64,
    dst_z: u64,
) -> i32 {
    crate::vgpu_dispatch!(blit_copy_buffer_to_texture(encoder, src_buffer, src_offset, src_bytes_per_row, src_bytes_per_image, w, h, d, dst_texture, dst_slice, dst_level, dst_x, dst_y, dst_z));
    protect(1, || {
        let src = unsafe { handle_ref::<Buffer>(src_buffer, "source buffer")? };
        let dst = unsafe { handle_ref::<Texture>(dst_texture, "destination texture")? };
        let blit = unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? };
        blit.encoder
            .copy_from_buffer_to_texture(
                src,
                src_offset,
                src_bytes_per_row,
                src_bytes_per_image,
                Size::new(w, h, d),
                dst,
                dst_slice,
                dst_level,
                Origin::new(dst_x, dst_y, dst_z),
                BlitOption::None,
            )
            .map_err(|e| e.to_string())?;
        mark_tex_iosurface_gpu_dirty(dst_texture, dst, &blit.command);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_copy_texture_to_buffer(
    encoder: u64,
    src_texture: u64,
    src_slice: u64,
    src_level: u64,
    src_x: u64,
    src_y: u64,
    src_z: u64,
    w: u64,
    h: u64,
    d: u64,
    dst_buffer: u64,
    dst_offset: u64,
    dst_bytes_per_row: u64,
    dst_bytes_per_image: u64,
) -> i32 {
    crate::vgpu_dispatch!(blit_copy_texture_to_buffer(encoder, src_texture, src_slice, src_level, src_x, src_y, src_z, w, h, d, dst_buffer, dst_offset, dst_bytes_per_row, dst_bytes_per_image));
    protect(1, || {
        let src = unsafe { handle_ref::<Texture>(src_texture, "source texture")? };
        let dst = unsafe { handle_ref::<Buffer>(dst_buffer, "destination buffer")? };
        unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? }.encoder
            .copy_from_texture_to_buffer(
                src,
                src_slice,
                src_level,
                Origin::new(src_x, src_y, src_z),
                Size::new(w, h, d),
                dst,
                dst_offset,
                dst_bytes_per_row,
                dst_bytes_per_image,
                BlitOption::None,
            )
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_copy_texture_to_texture(
    encoder: u64,
    src_texture: u64,
    src_slice: u64,
    src_level: u64,
    src_x: u64,
    src_y: u64,
    src_z: u64,
    w: u64,
    h: u64,
    d: u64,
    dst_texture: u64,
    dst_slice: u64,
    dst_level: u64,
    dst_x: u64,
    dst_y: u64,
    dst_z: u64,
) -> i32 {
    crate::vgpu_dispatch!(blit_copy_texture_to_texture(encoder, src_texture, src_slice, src_level, src_x, src_y, src_z, w, h, d, dst_texture, dst_slice, dst_level, dst_x, dst_y, dst_z));
    protect(1, || {
        let src = unsafe { handle_ref::<Texture>(src_texture, "source texture")? };
        let dst = unsafe { handle_ref::<Texture>(dst_texture, "destination texture")? };
        let blit = unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? };
        blit.encoder
            .copy_from_texture_to_texture(
                src,
                src_slice,
                src_level,
                Origin::new(src_x, src_y, src_z),
                Size::new(w, h, d),
                dst,
                dst_slice,
                dst_level,
                Origin::new(dst_x, dst_y, dst_z),
            )
            .map_err(|e| e.to_string())?;
        mark_tex_iosurface_gpu_dirty(dst_texture, dst, &blit.command);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_generate_mipmaps(
    encoder: u64,
    texture: u64,
) -> i32 {
    crate::vgpu_dispatch!(blit_generate_mipmaps(encoder, texture));
    protect(1, || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? }.encoder
            .generate_mipmaps(tex)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

// Keep only IOSurface bindings. Capture the registration at bind time so a
// recycled texture handle or surface ID cannot redirect a later dispatch.
type ComputePublication = Box<dyn Fn(&CommandBuffer) + Send + Sync>;

struct ComputeHandle {
    encoder: ComputeCommandEncoder,
    command: CommandBuffer,
    bindings: HashMap<u32, ComputePublication>,
    pipeline: Option<ComputePipelineState>,
    outputs: Option<Vec<std::ops::Range<u32>>>,
}

pub(super) fn output_range(
    index: u32,
    length: u32,
    access: BindingAccess,
    used: bool,
) -> Option<std::ops::Range<u32>> {
    if !used || !matches!(access, BindingAccess::WriteOnly | BindingAccess::ReadWrite) {
        return None;
    }
    Some(index..index.checked_add(length)?)
}

pub(super) fn writable_bindings<'a, T>(
    bindings: &'a HashMap<u32, T>,
    outputs: &'a [std::ops::Range<u32>],
) -> impl Iterator<Item = &'a T> {
    bindings.iter().filter_map(move |(index, value)| {
        outputs.iter().any(|range| range.contains(index)).then_some(value)
    })
}

impl ComputeHandle {
    fn bind_surface(&mut self, index: u32, handle: u64, tex: Option<&Texture>) {
        self.bindings.remove(&index);
        let Some(tex) = tex else { return };
        let sid = crate::gpu::bridge::hm_gpu_texture_get_iosurface_id(handle);
        if sid == 0 {
            return;
        }
        if let Some(write) = pending_surface_write(sid, tex) {
            self.bindings.insert(index, Box::new(move |command| {
                let publish = write.clone();
                let _ = command.add_submission_handler(Box::new(move |_| publish()));
            }));
        }
    }

    fn publish_outputs(&mut self) {
        if self.bindings.is_empty() {
            return;
        }
        let Some(pipeline) = &self.pipeline else { return };
        // Binding a texture alone is not a write. Query reflection lazily
        // once per pipeline binding and skip inputs and unknown access.
        let outputs = self.outputs.get_or_insert_with(|| {
            let Ok(reflection) = pipeline.compiled_reflection() else { return Vec::new() };
            reflection.bindings().iter().filter_map(|binding| {
                let length = binding.texture()?.array_length();
                output_range(binding.index(), length, binding.access(), binding.is_used())
            }).collect()
        });
        for publish in writable_bindings(&self.bindings, outputs) {
            publish(&self.command);
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_compute_encoder(
    command_buffer: u64,
    dispatch_type: u64,
) -> u64 {
    crate::vgpu_dispatch!(command_buffer_compute_encoder(command_buffer, dispatch_type));
    protect(0, || {
        let cb = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let encoder = cb
            .compute_command_encoder_with_raw_dispatch_type(dispatch_type)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(ComputeHandle {
            encoder,
            command: cb.clone(),
            bindings: HashMap::new(),
            pipeline: None,
            outputs: None,
        }))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_release(encoder: u64) {
    crate::vgpu_dispatch!(compute_release(encoder));
    protect((), || {
        unsafe { release_handle::<ComputeHandle>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_end(encoder: u64) -> i32 {
    crate::vgpu_dispatch!(compute_end(encoder));
    protect(1, || {
        if encoder == 0 || encoder > usize::MAX as u64 {
            return Err(format!("invalid compute encoder handle {encoder:#x}"));
        }
        let encoder = unsafe { Box::from_raw(encoder as usize as *mut ComputeHandle) };
        encoder.encoder.end_encoding().map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_pipeline(
    encoder: u64,
    pipeline: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_pipeline(encoder, pipeline));
    protect(1, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        enc.encoder.set_compute_pipeline_state(pso).map_err(|e| e.to_string())?;
        enc.pipeline = pso.writes_textures().then(|| pso.clone());
        enc.outputs = None;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_buffer(
    encoder: u64,
    buffer: u64,
    offset: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_buffer(encoder, buffer, offset, index));
    protect(1, || {
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        let buf = if buffer == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<Buffer>(buffer, "buffer")? })
        };
        enc.encoder.set_buffer(buf, offset, idx)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_buffer_offset(
    encoder: u64,
    offset: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_buffer_offset(encoder, offset, index));
    protect(1, || {
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? }.encoder
            .set_buffer_offset(offset, idx)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_bytes(
    encoder: u64,
    bytes: *const u8,
    length: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_bytes(encoder, bytes, length, index));
    protect(1, || {
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        let len = usize::try_from(length).map_err(|e| e.to_string())?;
        let slice = if len == 0 {
            &[]
        } else {
            if bytes.is_null() {
                return Err("null compute setBytes pointer".into());
            }
            unsafe { std::slice::from_raw_parts(bytes, len) }
        };
        unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? }.encoder
            .set_bytes(slice, idx)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_texture(
    encoder: u64,
    texture: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_texture(encoder, texture, index));
    protect(1, || {
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        let tex = if texture == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<Texture>(texture, "texture")? })
        };
        enc.encoder.set_texture(tex, idx).map_err(|e| e.to_string())?;
        enc.bind_surface(idx, texture, tex);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_sampler(
    encoder: u64,
    sampler: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_sampler(encoder, sampler, index));
    protect(1, || {
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        let smp = if sampler == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<SamplerState>(sampler, "sampler")? })
        };
        enc.encoder.set_sampler_state(smp, idx).map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_set_threadgroup_memory_length(
    encoder: u64,
    length: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_set_threadgroup_memory_length(encoder, length, index));
    protect(1, || {
        let len = u32::try_from(length).map_err(|e| e.to_string())?;
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? }.encoder
            .set_threadgroup_memory_length(len, idx)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_dispatch_threadgroups(
    encoder: u64,
    gx: u64,
    gy: u64,
    gz: u64,
    tx: u64,
    ty: u64,
    tz: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_dispatch_threadgroups(encoder, gx, gy, gz, tx, ty, tz));
    protect(1, || {
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        enc.encoder.dispatch_threadgroups(Size::new(gx, gy, gz), Size::new(tx, ty, tz))
            .map_err(|e| e.to_string())?;
        if gx != 0 && gy != 0 && gz != 0 {
            enc.publish_outputs();
        }
        Ok(0)
    })
}

pub(super) fn clamp_compute_threadgroup_size(tx: u64, ty: u64, tz: u64, max_inv: u64) -> (u64, u64, u64) {
    let mut tx = tx.max(1);
    let mut ty = ty.max(1);
    let mut tz = tz.max(1);
    if max_inv > 0 {
        if tz > max_inv {
            tz = max_inv;
        }
        let max_xy = (max_inv / tz).max(1);
        if ty > max_xy {
            ty = max_xy;
        }
        let max_x = (max_inv / ty.saturating_mul(tz).max(1)).max(1);
        if tx > max_x {
            tx = max_x;
        }
    }
    (tx, ty, tz)
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_dispatch_threads(
    encoder: u64,
    wx: u64,
    wy: u64,
    wz: u64,
    tx: u64,
    ty: u64,
    tz: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_dispatch_threads(encoder, wx, wy, wz, tx, ty, tz));
    protect(1, || {
        let max_inv = crate::gpu::capabilities().max_compute_work_group_invocations as u64;
        let (tx, ty, tz) = clamp_compute_threadgroup_size(tx, ty, tz, max_inv);
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        enc.encoder.dispatch_threads(Size::new(wx, wy, wz), Size::new(tx, ty, tz))
            .map_err(|e| e.to_string())?;
        if wx != 0 && wy != 0 && wz != 0 {
            enc.publish_outputs();
        }
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_memory_barrier_scope(
    encoder: u64,
    scope: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_memory_barrier_scope(encoder, scope));
    protect(1, || {
        let raw = u32::try_from(scope).unwrap_or(0);
        let parsed = BarrierScope::try_from(raw).unwrap_or(BarrierScope::BUFFERS | BarrierScope::TEXTURES);
        unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? }.encoder
            .memory_barrier_with_scope(parsed);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_dispatch_threadgroups_indirect(
    encoder: u64,
    buffer: u64,
    offset: u64,
    tx: u64,
    ty: u64,
    tz: u64,
) -> i32 {
    crate::vgpu_dispatch!(compute_dispatch_threadgroups_indirect(encoder, buffer, offset, tx, ty, tz));
    protect(1, || {
        let buf = unsafe { handle_ref::<Buffer>(buffer, "indirect buffer")? };
        let enc = unsafe { handle_mut::<ComputeHandle>(encoder, "compute encoder")? };
        enc.encoder.dispatch_threadgroups_indirect(buf, offset, Size::new(tx, ty, tz))
            .map_err(|e| e.to_string())?;
        enc.publish_outputs();
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_fill_buffer(
    encoder: u64,
    buffer: u64,
    location: u64,
    length: u64,
    value: u8,
) -> i32 {
    crate::vgpu_dispatch!(blit_fill_buffer(encoder, buffer, location, length, value));
    protect(1, || {
        let buf = unsafe { handle_ref::<Buffer>(buffer, "fill buffer")? };
        let end = location.saturating_add(length);
        unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? }.encoder
            .fill_buffer(buf, location..end, value)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}
