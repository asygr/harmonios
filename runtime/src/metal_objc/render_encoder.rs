use super::ffi::{handle_mut, handle_ref, owned_handle, protect, release_handle};
use super::iosurface::{mark_tex_iosurface_gpu_dirty, maybe_sync_cpu_iosurface_to_texture};
use super::types::{HmMetalRenderPassInfo, HmMetalRenderPassInfoEx};
use metal2vulkan::metal::{
    CullMode, DepthClipMode, IndexType, PrimitiveType, TriangleFillMode, Winding,
};
use metal2vulkan_runtime::{
    Buffer, ClearColor, CommandBuffer, DepthStencilState, LoadAction, RenderCommandEncoder,
    RenderPassDescriptor, RenderPipelineState, SamplerState, ScissorRect, StorageMode, StoreAction,
    StoreActionOptions, Texture, Viewport,
};

/// Open a real render encoder from the translated descriptor. The returned
/// object owns the runtime encoder until `endEncoding` consumes it.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_render_encoder(
    command_buffer: u64,
    pass_info: *const HmMetalRenderPassInfo,
) -> u64 {
    protect(0, || {
        if pass_info.is_null() {
            return Err("null render pass descriptor".into());
        }
        let info = unsafe { *pass_info };
        let mut pass = RenderPassDescriptor::new();
        for (color, slot) in pass.color_attachments.iter_mut().zip(info.colors) {
            if slot.texture == 0 {
                continue;
            }
            let tex = unsafe { handle_ref::<Texture>(slot.texture, "texture")? };
            color.texture = Some(tex.clone());
            color.level = slot.level;
            color.slice = slot.slice;
            color.depth_plane = slot.depth_plane;
            color.load_action =
                LoadAction::from_raw(slot.load_action).map_err(|e| e.to_string())?;
            color.store_action =
                StoreAction::from_raw(slot.store_action).map_err(|e| e.to_string())?;
            color.store_action_options = StoreActionOptions::from_raw(slot.store_action_options)
                .map_err(|e| e.to_string())?;
            color.clear_color = ClearColor::new(
                slot.clear_red,
                slot.clear_green,
                slot.clear_blue,
                slot.clear_alpha,
            );
        }
        pass.render_target_array_length = info.render_target_array_length;
        pass.render_target_width = info.render_target_width;
        pass.render_target_height = info.render_target_height;
        pass.default_raster_sample_count = info.default_raster_sample_count;
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let encoder = command.render_command_encoder(&pass).map_err(|e| e.to_string())?;
        for (color, slot) in pass.color_attachments.iter().zip(&info.colors) {
            if let Some(tex) = &color.texture {
                if tex.storage_mode() != StorageMode::Memoryless {
                    mark_tex_iosurface_gpu_dirty(slot.texture, tex, command);
                }
            }
        }
        Ok(owned_handle(encoder))
    })
}

/// Drop an encoder abandoned without `endEncoding`.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_release(encoder: u64) {
    crate::vgpu_dispatch!(encoder_release(encoder));
    protect((), || {
        unsafe { release_handle::<RenderCommandEncoder>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_pipeline(encoder: u64, pipeline: u64) -> i32 {
    crate::vgpu_dispatch!(encoder_set_pipeline(encoder, pipeline));
    protect(1, || {
        let pipeline = unsafe { handle_ref::<RenderPipelineState>(pipeline, "pipeline")? };
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_render_pipeline_state(pipeline)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_buffer(
    encoder: u64,
    buffer: u64,
    offset: u64,
    index: u64,
    fragment: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_buffer(encoder, buffer, offset, index, fragment));
    protect(1, || {
        let buffer = if buffer == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<Buffer>(buffer, "buffer")? })
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        let encoder = unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? };
        if fragment != 0 {
            encoder.set_fragment_buffer(buffer, offset, index)
        } else {
            encoder.set_vertex_buffer(buffer, offset, index)
        }
        .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Bind or unbind a real fragment texture. The runtime encoder retains the
/// resource according to its normal command-buffer lifetime rules.
///
/// # Safety
/// `encoder` must be live; a nonzero `texture` must be a live texture handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_fragment_texture(
    encoder: u64,
    texture: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_fragment_texture(encoder, texture, index));
    protect(1, || {
        let texture = if texture == 0 {
            None
        } else {
            let t = unsafe { handle_ref::<Texture>(texture, "texture")? };
            // Fast path: Private textures (offscreen blur/backdrop targets) can never
            // be CPU-written IOSurfaces, so skip 5 mutex lookups per setFragmentTexture!
            if t.storage_mode() != StorageMode::Private {
                let sid = crate::gpu::bridge::hm_gpu_texture_get_iosurface_id(texture);
                if sid != 0 {
                    maybe_sync_cpu_iosurface_to_texture(sid, t, texture);
                }
            }
            Some(t)
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_fragment_texture(texture, index)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_probe_bind_target_copy(encoder: u64, texture: u64) -> i32 {
    use metal2vulkan::metal::{BarrierScope, RenderStages};
    protect(1, || {
        let texture = unsafe { handle_ref::<Texture>(texture, "texture")? };
        let encoder = unsafe { handle_mut::<RenderCommandEncoder>(encoder, "encoder")? };
        encoder.memory_barrier_with_scope(
            BarrierScope::RENDER_TARGETS,
            RenderStages::FRAGMENT,
            RenderStages::FRAGMENT,
        );
        encoder
            .set_fragment_texture(Some(texture), 31)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Bind or unbind a real fragment sampler state.
///
/// # Safety
/// `encoder` must be live; a nonzero `sampler` must be a live sampler handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_fragment_sampler(
    encoder: u64,
    sampler: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_fragment_sampler(encoder, sampler, index));
    protect(1, || {
        let sampler = if sampler == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<SamplerState>(sampler, "sampler")? })
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_fragment_sampler_state(sampler, index)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_viewport(
    encoder: u64,
    origin_x: f64,
    origin_y: f64,
    width: f64,
    height: f64,
    znear: f64,
    zfar: f64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_viewport(encoder, origin_x, origin_y, width, height, znear, zfar));
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_viewport(Viewport::new(
                origin_x, origin_y, width, height, znear, zfar,
            ))
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_draw(
    encoder: u64,
    primitive_type: u64,
    vertex_start: u64,
    vertex_count: u64,
    instance_count: u64,
    base_instance: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_draw(encoder, primitive_type, vertex_start, vertex_count, instance_count, base_instance));
    protect(1, || {
        let primitive_type =
            PrimitiveType::try_from(u32::try_from(primitive_type).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let vertex_start = u32::try_from(vertex_start).map_err(|e| e.to_string())?;
        let vertex_count = u32::try_from(vertex_count).map_err(|e| e.to_string())?;
        let instance_count = u32::try_from(instance_count).map_err(|e| e.to_string())?;
        let base_instance = u32::try_from(base_instance).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .draw_primitives(
                primitive_type,
                vertex_start,
                vertex_count,
                instance_count,
                base_instance,
            )
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Consume the Rust encoder exactly once. Both success and failure consume it,
/// matching `RenderCommandEncoder::end_encoding(self)`.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_end(encoder: u64) -> i32 {
    crate::vgpu_dispatch!(encoder_end(encoder));
    protect(1, || {
        if encoder == 0 || encoder > usize::MAX as u64 {
            return Err(format!("invalid render encoder handle {encoder:#x}"));
        }
        let encoder = unsafe { Box::from_raw(encoder as usize as *mut RenderCommandEncoder) };
        (*encoder).end_encoding().map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_scissor(
    encoder: u64,
    x: u64,
    y: u64,
    width: u64,
    height: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_scissor(encoder, x, y, width, height));
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_scissor_rect(ScissorRect::new(x, y, width, height))
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_buffer_offset(
    encoder: u64,
    offset: u64,
    index: u64,
    fragment: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_buffer_offset(encoder, offset, index, fragment));
    protect(1, || {
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        let encoder = unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? };
        if fragment != 0 {
            encoder.set_fragment_buffer_offset(offset, index)
        } else {
            encoder.set_vertex_buffer_offset(offset, index)
        }
        .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_draw_indexed(
    encoder: u64,
    primitive_type: u64,
    index_count: u64,
    index_type: u64,
    index_buffer: u64,
    index_buffer_offset: u64,
    instance_count: u64,
    base_vertex: i64,
    base_instance: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_draw_indexed(encoder, primitive_type, index_count, index_type, index_buffer, index_buffer_offset, instance_count, base_vertex, base_instance));
    protect(1, || {
        let primitive_type =
            PrimitiveType::try_from(u32::try_from(primitive_type).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        let index_count = u32::try_from(index_count).map_err(|e| e.to_string())?;
        let index_type = IndexType::try_from(u32::try_from(index_type).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let index_buffer = unsafe { handle_ref::<Buffer>(index_buffer, "index buffer")? };
        let instance_count = u32::try_from(instance_count).map_err(|e| e.to_string())?;
        let base_vertex = i32::try_from(base_vertex).map_err(|e| e.to_string())?;
        let base_instance = u32::try_from(base_instance).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .draw_indexed_primitives(
                primitive_type,
                index_count,
                index_type,
                index_buffer,
                index_buffer_offset,
                instance_count,
                base_vertex,
                base_instance,
            )
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_render_encoder_ex(
    command_buffer: u64,
    pass_info: *const HmMetalRenderPassInfoEx,
) -> u64 {
    crate::vgpu_dispatch!(command_buffer_render_encoder_ex(command_buffer, pass_info));
    protect(0, || {
        if pass_info.is_null() {
            return Err("null render pass descriptor".into());
        }
        let info = unsafe { *pass_info };
        let mut pass = RenderPassDescriptor::new();
        for (color, slot) in pass.color_attachments.iter_mut().zip(info.colors) {
            if slot.base.texture == 0 {
                continue;
            }
            let tex = unsafe { handle_ref::<Texture>(slot.base.texture, "texture")? }.clone();
            let is_memoryless = tex.storage_mode() == StorageMode::Memoryless;
            color.texture = Some(tex);
            color.level = slot.base.level;
            color.slice = slot.base.slice;
            color.depth_plane = slot.base.depth_plane;
            if slot.resolve_texture != 0 {
                let resolve = unsafe { handle_ref::<Texture>(slot.resolve_texture, "resolve texture")? };
                color.resolve_texture = Some(resolve.clone());
                color.resolve_level = slot.resolve_level;
                color.resolve_slice = slot.resolve_slice;
                color.resolve_depth_plane = slot.resolve_depth_plane;
            }
            color.load_action =
                LoadAction::from_raw(slot.base.load_action).map_err(|e| e.to_string())?;
            color.store_action =
                StoreAction::from_raw(slot.base.store_action).map_err(|e| e.to_string())?;
            color.store_action_options =
                StoreActionOptions::from_raw(slot.base.store_action_options)
                    .map_err(|e| e.to_string())?;
            color.clear_color = ClearColor::new(
                slot.base.clear_red,
                slot.base.clear_green,
                slot.base.clear_blue,
                slot.base.clear_alpha,
            );
            // On TBDR Maleoon 920C, VK_ATTACHMENT_LOAD_OP_CLEAR is free in tile
            // memory (zero DRAM read) and lets metal2vulkan take its inline
            // primary-CB fast path instead of refusing DontCareLoad into a
            // secondary VkCommandBuffer + full PassSteps plan.
            if !is_memoryless
                && color.resolve_texture.is_none()
                && color.load_action == LoadAction::DontCare
                && color.store_action == StoreAction::Store
            {
                color.load_action = LoadAction::Clear;
                color.clear_color = ClearColor::new(0.0, 0.0, 0.0, 0.0);
            }
        }
        if info.depth.texture != 0 {
            let d = &mut pass.depth_attachment;
            d.texture =
                Some(unsafe { handle_ref::<Texture>(info.depth.texture, "depth texture")? }.clone());
            d.level = info.depth.level;
            d.slice = info.depth.slice;
            d.depth_plane = info.depth.depth_plane;
            if info.depth.resolve_texture != 0 {
                d.resolve_texture = Some(
                    unsafe {
                        handle_ref::<Texture>(info.depth.resolve_texture, "depth resolve texture")?
                    }
                    .clone(),
                );
                d.resolve_level = info.depth.resolve_level;
                d.resolve_slice = info.depth.resolve_slice;
                d.resolve_depth_plane = info.depth.resolve_depth_plane;
            }
            d.load_action =
                LoadAction::from_raw(info.depth.load_action).map_err(|e| e.to_string())?;
            d.store_action =
                StoreAction::from_raw(info.depth.store_action).map_err(|e| e.to_string())?;
            d.store_action_options =
                StoreActionOptions::from_raw(info.depth.store_action_options)
                    .map_err(|e| e.to_string())?;
            d.clear_depth = info.depth.clear_depth;
        }
        if info.stencil.texture != 0 {
            let s = &mut pass.stencil_attachment;
            s.texture = Some(
                unsafe { handle_ref::<Texture>(info.stencil.texture, "stencil texture")? }.clone(),
            );
            s.level = info.stencil.level;
            s.slice = info.stencil.slice;
            s.depth_plane = info.stencil.depth_plane;
            if info.stencil.resolve_texture != 0 {
                s.resolve_texture = Some(
                    unsafe {
                        handle_ref::<Texture>(
                            info.stencil.resolve_texture,
                            "stencil resolve texture",
                        )?
                    }
                    .clone(),
                );
                s.resolve_level = info.stencil.resolve_level;
                s.resolve_slice = info.stencil.resolve_slice;
                s.resolve_depth_plane = info.stencil.resolve_depth_plane;
            }
            s.load_action =
                LoadAction::from_raw(info.stencil.load_action).map_err(|e| e.to_string())?;
            s.store_action =
                StoreAction::from_raw(info.stencil.store_action).map_err(|e| e.to_string())?;
            s.store_action_options =
                StoreActionOptions::from_raw(info.stencil.store_action_options)
                    .map_err(|e| e.to_string())?;
            s.clear_stencil = info.stencil.clear_stencil;
        }
        pass.render_target_array_length = info.render_target_array_length;
        pass.render_target_width = info.render_target_width;
        pass.render_target_height = info.render_target_height;
        pass.default_raster_sample_count = info.default_raster_sample_count;
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let encoder = command.render_command_encoder(&pass).map_err(|e| e.to_string())?;
        for (color, slot) in pass.color_attachments.iter().zip(&info.colors) {
            if let Some(tex) = &color.texture {
                if tex.storage_mode() != StorageMode::Memoryless {
                    mark_tex_iosurface_gpu_dirty(slot.base.texture, tex, command);
                }
            }
            if let Some(resolve) = &color.resolve_texture {
                mark_tex_iosurface_gpu_dirty(slot.resolve_texture, resolve, command);
            }
        }
        Ok(owned_handle(encoder))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_bytes(
    encoder: u64,
    bytes: *const u8,
    length: u64,
    index: u64,
    fragment: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_bytes(encoder, bytes, length, index, fragment));
    protect(1, || {
        if bytes.is_null() && length > 0 {
            return Err("null inline bytes pointer".into());
        }
        let len = usize::try_from(length).map_err(|e| e.to_string())?;
        let slice = if len == 0 {
            &[][..]
        } else {
            unsafe { std::slice::from_raw_parts(bytes, len) }
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        let encoder = unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? };
        if fragment != 0 {
            encoder.set_fragment_bytes(slice, index)
        } else {
            encoder.set_vertex_bytes(slice, index)
        }
        .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_vertex_texture(
    encoder: u64,
    texture: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_vertex_texture(encoder, texture, index));
    protect(1, || {
        let texture = if texture == 0 {
            None
        } else {
            let t = unsafe { handle_ref::<Texture>(texture, "texture")? };
            // Fast path: Private textures (offscreen blur/backdrop targets) can never
            // be CPU-written IOSurfaces, so skip 5 mutex lookups per setFragmentTexture!
            if t.storage_mode() != StorageMode::Private {
                let sid = crate::gpu::bridge::hm_gpu_texture_get_iosurface_id(texture);
                if sid != 0 {
                    maybe_sync_cpu_iosurface_to_texture(sid, t, texture);
                }
            }
            Some(t)
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_vertex_texture(texture, index)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_vertex_sampler(
    encoder: u64,
    sampler: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_vertex_sampler(encoder, sampler, index));
    protect(1, || {
        let sampler = if sampler == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<SamplerState>(sampler, "sampler")? })
        };
        let index = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_vertex_sampler_state(sampler, index)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_depth_stencil_state(
    encoder: u64,
    state: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_depth_stencil_state(encoder, state));
    protect(1, || {
        let state = if state == 0 {
            None
        } else {
            Some(unsafe { handle_ref::<DepthStencilState>(state, "depth stencil state")? })
        };
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_depth_stencil_state(state)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_stencil_reference_value(
    encoder: u64,
    value: u32,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_stencil_reference_value(encoder, value));
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_stencil_reference_value(value);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_stencil_reference_values(
    encoder: u64,
    front: u32,
    back: u32,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_stencil_reference_values(encoder, front, back));
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_stencil_reference_values(front, back);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_cull_mode(encoder: u64, mode: u64) -> i32 {
    crate::vgpu_dispatch!(encoder_set_cull_mode(encoder, mode));
    protect(1, || {
        let mode = CullMode::try_from(u32::try_from(mode).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_cull_mode(mode);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_front_facing_winding(
    encoder: u64,
    winding: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_front_facing_winding(encoder, winding));
    protect(1, || {
        let winding = Winding::try_from(u32::try_from(winding).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_front_facing_winding(winding);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_triangle_fill_mode(
    encoder: u64,
    mode: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_triangle_fill_mode(encoder, mode));
    protect(1, || {
        let mode = TriangleFillMode::try_from(u32::try_from(mode).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_triangle_fill_mode(mode)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_depth_clip_mode(
    encoder: u64,
    mode: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_depth_clip_mode(encoder, mode));
    protect(1, || {
        let mode = DepthClipMode::try_from(u32::try_from(mode).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_depth_clip_mode(mode)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_blend_color(
    encoder: u64,
    red: f32,
    green: f32,
    blue: f32,
    alpha: f32,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_blend_color(encoder, red, green, blue, alpha));
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_blend_color(red, green, blue, alpha);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_color_store_action(
    encoder: u64,
    action: u64,
    index: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_color_store_action(encoder, action, index));
    protect(1, || {
        let parsed = StoreAction::from_raw(action).map_err(|e| e.to_string())?;
        let idx = u32::try_from(index).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_color_store_action(parsed, idx)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_depth_store_action(
    encoder: u64,
    action: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_depth_store_action(encoder, action));
    protect(1, || {
        let parsed = StoreAction::from_raw(action).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_depth_store_action(parsed)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_stencil_store_action(
    encoder: u64,
    action: u64,
) -> i32 {
    crate::vgpu_dispatch!(encoder_set_stencil_store_action(encoder, action));
    protect(1, || {
        let parsed = StoreAction::from_raw(action).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_stencil_store_action(parsed)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}
