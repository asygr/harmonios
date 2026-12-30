use super::device::{RENDER_CREATE_MAX_US, RENDER_CREATE_US};
use super::ffi::{handle_ref, owned_handle, protect, release_handle};
use super::types::{
    HmMetalArgumentReflection, HmMetalArrayTypeInfo, HmMetalBindingInfo,
    HmMetalColorAttachmentInfo, HmMetalDepthStencilInfo, HmMetalSamplerInfo,
    HmMetalStencilInfo, HmMetalStructMemberInfo, HmMetalStructMemberReflection,
    HmMetalVertexAttributeInfo, HmMetalVertexLayoutInfo,
};
use metal2vulkan::bind::SamplerDescriptor;
use metal2vulkan::metal::state::{DepthStencilDescriptor, StencilDescriptor};
use metal2vulkan::metal::{
    BlendFactor, BlendOperation, ColorWriteMask, CompareFunction, DataType,
    PixelFormat, SamplerAddressMode, SamplerBorderColor, SamplerMinMagFilter,
    SamplerMipFilter, SamplerReductionMode, StencilOperation, VertexFormat, VertexStepFunction,
};
use metal2vulkan::pipeline::{
    ColorAttachmentDescriptor, RenderPipelineDescriptor, StageSource,
    VertexAttributeDescriptor, VertexBufferLayoutDescriptor, VertexDescriptor,
};
use metal2vulkan_runtime::{
    ComputePipelineState, DepthStencilState, Device, Function, PipelineOptions,
    RenderPipelineState, SamplerState, SamplerStateOptions,
};
use std::collections::HashMap;
use std::ffi::c_char;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

pub(super) fn write_fixed_c_str(dst: &mut [c_char; 128], text: &str) {
    dst.fill(0);
    let bytes = text.as_bytes();
    let count = bytes.len().min(dst.len() - 1);
    for (i, &b) in bytes[..count].iter().enumerate() {
        dst[i] = b as c_char;
    }
}

fn flatten_struct_members(
    st: &metal2vulkan::reflection::StructType,
    out: &mut Vec<HmMetalStructMemberReflection>,
) -> (u32, u32) {
    let start = out.len() as u32;
    let count = st.members().len() as u32;
    // Reserve contiguous slots for this struct's direct members so member_start..member_start+member_count is contiguous.
    out.resize(out.len() + st.members().len(), HmMetalStructMemberReflection::default());
    for (i, m) in st.members().iter().enumerate() {
        let mut entry = HmMetalStructMemberReflection::default();
        write_fixed_c_str(&mut entry.name, m.name());
        entry.offset = m.offset();
        entry.data_type = u64::from(m.data_type().as_raw());
        entry.argument_index = m.argument_index();
        if let Some(arr) = m.array_type() {
            entry.array_length = arr.array_length();
            entry.array_stride = arr.stride();
            entry.array_element_type = u64::from(arr.element_type().as_raw());
            if let Some(elem_st) = arr.element_struct_type() {
                let (cs, cc) = flatten_struct_members(elem_st, out);
                entry.child_member_start = cs;
                entry.child_member_count = cc;
            }
        } else if let Some(sub_st) = m.struct_type() {
            let (cs, cc) = flatten_struct_members(sub_st, out);
            entry.child_member_start = cs;
            entry.child_member_count = cc;
        }
        out[start as usize + i] = entry;
    }
    (start, count)
}

fn fallback_vertex_descriptor_from_function(
    vertex: &Function,
    layouts: &[HmMetalVertexLayoutInfo],
) -> Option<VertexDescriptor> {
    let attrs = vertex.vertex_attributes().ok()??;
    if attrs.is_empty() {
        return None;
    }
    // If the app supplied a vertex buffer layout (e.g. bgfx/RenderDragon), prefer its
    // real buffer_index and stride over synthesizing an unbound fallback slot.
    let (buffer_index, layout_stride_override) = if let Some(first) = layouts.first() {
        let idx = u32::try_from(first.buffer_index).unwrap_or(0);
        let stride = if first.stride > 0 && first.stride != u64::MAX {
            u32::try_from(first.stride).ok()
        } else {
            None
        };
        (idx, stride)
    } else {
        // Choose a vertex buffer slot that does not collide with any vertex uniform/storage buffer binding.
        let mut used_buffers = std::collections::HashSet::new();
        let probe_desc = RenderPipelineDescriptor::new(StageSource::Function(vertex.function_descriptor()));
        if let Ok(refl) = probe_desc.reflection(&metal2vulkan::Budget::standard()) {
            for b in refl.vertex_bindings() {
                if b.binding_type() == metal2vulkan::metal::BindingType::Buffer {
                    used_buffers.insert(b.index());
                }
            }
        }
        ((0u32..=30).rev().find(|idx| !used_buffers.contains(idx)).unwrap_or(30), None)
    };
    let mut vd = VertexDescriptor::new();
    let mut offset = 0u32;
    for attr in &attrs {
        let (fmt, size) = match attr.attribute_type() {
            DataType::Float => (VertexFormat::Float, 4u32),
            DataType::Float2 => (VertexFormat::Float2, 8),
            DataType::Float3 => (VertexFormat::Float3, 12),
            DataType::Float4 => (VertexFormat::Float4, 16),
            DataType::Half => (VertexFormat::Half, 2),
            DataType::Half2 => (VertexFormat::Half2, 4),
            DataType::Half3 => (VertexFormat::Half3, 6),
            DataType::Half4 => (VertexFormat::Half4, 8),
            DataType::Int => (VertexFormat::Int, 4),
            DataType::Int2 => (VertexFormat::Int2, 8),
            DataType::Int3 => (VertexFormat::Int3, 12),
            DataType::Int4 => (VertexFormat::Int4, 16),
            DataType::UInt => (VertexFormat::UInt, 4),
            DataType::UInt2 => (VertexFormat::UInt2, 8),
            DataType::UInt3 => (VertexFormat::UInt3, 12),
            DataType::UInt4 => (VertexFormat::UInt4, 16),
            DataType::Short => (VertexFormat::Short, 2),
            DataType::Short2 => (VertexFormat::Short2, 4),
            DataType::Short3 => (VertexFormat::Short3, 6),
            DataType::Short4 => (VertexFormat::Short4, 8),
            DataType::UShort => (VertexFormat::UShort, 2),
            DataType::UShort2 => (VertexFormat::UShort2, 4),
            DataType::UShort3 => (VertexFormat::UShort3, 6),
            DataType::UShort4 => (VertexFormat::UShort4, 8),
            DataType::Char => (VertexFormat::Char, 1),
            DataType::Char2 => (VertexFormat::Char2, 2),
            DataType::Char3 => (VertexFormat::Char3, 3),
            DataType::Char4 => (VertexFormat::Char4, 4),
            DataType::UChar => (VertexFormat::UChar, 1),
            DataType::UChar2 => (VertexFormat::UChar2, 2),
            DataType::UChar3 => (VertexFormat::UChar3, 3),
            DataType::UChar4 => (VertexFormat::UChar4, 4),
            _ => (VertexFormat::Float4, 16),
        };
        offset = (offset + 3) & !3;
        vd.attributes.insert(
            attr.attribute_index(),
            VertexAttributeDescriptor::new(fmt, offset, buffer_index),
        );
        offset += size;
    }
    if offset == 0 {
        return None;
    }
    let stride = layout_stride_override.unwrap_or((offset + 3) & !3);
    let mut layout = VertexBufferLayoutDescriptor::new(Some(stride));
    layout.step_function = VertexStepFunction::PerVertex;
    layout.step_rate = 1;
    vd.layouts.insert(buffer_index, layout);
    Some(vd)
}

/// Reflect a render pipeline's vertex and fragment bindings (`MTLRenderPipelineReflection`).
/// Returns total binding count written (or available if `out_args` is null).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_render_pipeline_reflection(
    vertex: u64,
    fragment: u64,
    out_args: *mut HmMetalArgumentReflection,
    args_cap: usize,
    out_members: *mut HmMetalStructMemberReflection,
    members_cap: usize,
    out_member_count: *mut usize,
) -> usize {
    protect(0, || {
        let vertex_fn = unsafe { handle_ref::<Function>(vertex, "vertex function")? };
        let mut descriptor =
            RenderPipelineDescriptor::new(StageSource::Function(vertex_fn.function_descriptor()));
        if fragment != 0 {
            let fragment_fn = unsafe { handle_ref::<Function>(fragment, "fragment function")? };
            descriptor.fragment = Some(StageSource::Function(fragment_fn.function_descriptor()));
        }
        let refl = descriptor
            .reflection(&metal2vulkan::Budget::standard())
            .map_err(|e| e.to_string())?;
        let mut args_vec = Vec::new();
        let mut members_vec = Vec::new();
        let mut push_stage = |stage: u32, bindings: &[metal2vulkan::reflection::Binding]| {
            for b in bindings {
                let mut entry = HmMetalArgumentReflection::default();
                write_fixed_c_str(&mut entry.name, b.name());
                entry.stage = stage;
                entry.binding_type = b.binding_type().as_raw();
                entry.access = b.access().as_raw();
                entry.index = b.index();
                entry.active = u8::from(b.is_used());
                if let Some(buf) = b.buffer() {
                    entry.buffer_alignment = buf.buffer_alignment();
                    entry.buffer_data_size = buf.buffer_data_size();
                    entry.buffer_data_type = u64::from(buf.buffer_data_type().as_raw());
                    if let Some(st) = buf.buffer_struct_type() {
                        let (ms, mc) = flatten_struct_members(st, &mut members_vec);
                        entry.member_start = ms;
                        entry.member_count = mc;
                    }
                }
                if let Some(tex) = b.texture() {
                    entry.texture_type = u64::from(tex.texture_type().as_raw());
                    entry.texture_data_type = u64::from(tex.texture_data_type().as_raw());
                }
                args_vec.push(entry);
            }
        };
        push_stage(0, refl.vertex_bindings());
        push_stage(1, refl.fragment_bindings());
        if !out_member_count.is_null() {
            unsafe { *out_member_count = members_vec.len() };
        }
        if !out_members.is_null() && members_cap > 0 && !members_vec.is_empty() {
            let n = members_vec.len().min(members_cap);
            unsafe { ptr::copy_nonoverlapping(members_vec.as_ptr(), out_members, n) };
        }
        if !out_args.is_null() && args_cap > 0 && !args_vec.is_empty() {
            let n = args_vec.len().min(args_cap);
            unsafe { ptr::copy_nonoverlapping(args_vec.as_ptr(), out_args, n) };
        }
        Ok(args_vec.len())
    })
}

/// Create a render pipeline from real vertex/fragment functions.
type RenderPipelineCacheBucketKey = (u64, u64, u64, u32, u32, u32);

pub(super) fn render_pipeline_cache(
) -> &'static Mutex<HashMap<RenderPipelineCacheBucketKey, Vec<(RenderPipelineDescriptor, RenderPipelineState)>>> {
    static CACHE: OnceLock<
        Mutex<HashMap<RenderPipelineCacheBucketKey, Vec<(RenderPipelineDescriptor, RenderPipelineState)>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn new_or_cached_render_pipeline(
    device_handle: u64,
    vertex_handle: u64,
    fragment_handle: u64,
    descriptor: &RenderPipelineDescriptor,
) -> Result<RenderPipelineState, String> {
    let color0 = descriptor.color_attachments[0]
        .as_ref()
        .map(|c| c.pixel_format.as_raw())
        .unwrap_or(0);
    let depth = descriptor
        .depth_format
        .map(|f| f.as_raw())
        .unwrap_or(0);
    let bucket_key = (
        device_handle,
        vertex_handle,
        fragment_handle,
        color0,
        depth,
        descriptor.raster_sample_count,
    );
    if let Ok(cache) = render_pipeline_cache().lock() {
        if let Some(entries) = cache.get(&bucket_key) {
            for (desc, state) in entries {
                if desc == descriptor {
                    return Ok(state.clone());
                }
            }
        }
    }
    let start = std::time::Instant::now();
    let pipeline = unsafe { handle_ref::<Device>(device_handle, "device")? }
        .new_render_pipeline_state(descriptor, &PipelineOptions::default())
        .map_err(|e| e.to_string())?;
    let us = start.elapsed().as_micros() as u64;
    RENDER_CREATE_US.fetch_add(us, Ordering::Relaxed);
    RENDER_CREATE_MAX_US.fetch_max(us, Ordering::Relaxed);
    if let Ok(mut cache) = render_pipeline_cache().lock() {
        if cache.len() > 8192 {
            let mut to_remove = Vec::with_capacity(2048);
            for k in cache.keys().take(2048) {
                to_remove.push(*k);
            }
            for k in to_remove {
                cache.remove(&k);
            }
        }
        cache
            .entry(bucket_key)
            .or_default()
            .push((descriptor.clone(), pipeline.clone()));
    }
    Ok(pipeline)
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_render_pipeline(
    device: u64,
    vertex: u64,
    fragment: u64,
    attachment_info: *const HmMetalColorAttachmentInfo,
    attributes: *const HmMetalVertexAttributeInfo,
    attribute_count: u64,
    layouts: *const HmMetalVertexLayoutInfo,
    layout_count: u64,
) -> u64 {
    protect(0, || {
        if attachment_info.is_null() {
            return Err("null render pipeline color attachment".into());
        }
        let vertex_handle = vertex;
        let fragment_handle = fragment;
        let vertex = unsafe { handle_ref::<Function>(vertex, "vertex function")? };
        let fragment = unsafe { handle_ref::<Function>(fragment, "fragment function")? };
        fn raw(value: u64) -> Result<u32, String> {
            u32::try_from(value).map_err(|e| e.to_string())
        }
        let mut descriptor =
            RenderPipelineDescriptor::new(StageSource::Function(vertex.function_descriptor()));
        descriptor.fragment = Some(StageSource::Function(fragment.function_descriptor()));
        // The facade supplies all eight Metal slots, including unused gaps.
        let attachments = unsafe { std::slice::from_raw_parts(attachment_info, 8) };
        for (slot, info) in descriptor.color_attachments.iter_mut().zip(attachments) {
            if info.pixel_format == 0 {
                continue;
            }
            let pixel_format =
                PixelFormat::try_from(raw(info.pixel_format)?).map_err(|e| e.to_string())?;
            let mut color = ColorAttachmentDescriptor::new(pixel_format);
            color.blending_enabled = info.blending_enabled != 0;
            color.source_rgb_blend_factor =
                BlendFactor::try_from(raw(info.source_rgb_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.destination_rgb_blend_factor =
                BlendFactor::try_from(raw(info.destination_rgb_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.rgb_blend_operation = BlendOperation::try_from(raw(info.rgb_blend_operation)?)
                .map_err(|e| e.to_string())?;
            color.source_alpha_blend_factor =
                BlendFactor::try_from(raw(info.source_alpha_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.destination_alpha_blend_factor =
                BlendFactor::try_from(raw(info.destination_alpha_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.alpha_blend_operation =
                BlendOperation::try_from(raw(info.alpha_blend_operation)?)
                    .map_err(|e| e.to_string())?;
            color.write_mask =
                ColorWriteMask::try_from(raw(info.write_mask)?).map_err(|e| e.to_string())?;
            *slot = Some(color);
        }
        if attribute_count != 0 {
            if attributes.is_null() || (layout_count != 0 && layouts.is_null()) {
                return Err("null vertex descriptor array".into());
            }
            let attribute_count = usize::try_from(attribute_count).map_err(|e| e.to_string())?;
            let layout_count = usize::try_from(layout_count).map_err(|e| e.to_string())?;
            let attributes = unsafe { std::slice::from_raw_parts(attributes, attribute_count) };
            let layouts = if layout_count == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(layouts, layout_count) }
            };
            let mut vertex_descriptor = VertexDescriptor::new();
            for attribute in attributes {
                let index = u32::try_from(attribute.index).map_err(|e| e.to_string())?;
                let format =
                    VertexFormat::try_from(raw(attribute.format)?).map_err(|e| e.to_string())?;
                let offset = u32::try_from(attribute.offset).map_err(|e| e.to_string())?;
                let buffer_index =
                    u32::try_from(attribute.buffer_index).map_err(|e| e.to_string())?;
                vertex_descriptor.attributes.insert(
                    index,
                    VertexAttributeDescriptor::new(format, offset, buffer_index),
                );
            }
            for layout in layouts {
                let buffer_index = u32::try_from(layout.buffer_index).map_err(|e| e.to_string())?;
                let stride = if layout.stride == u64::MAX {
                    None
                } else {
                    Some(u32::try_from(layout.stride).map_err(|e| e.to_string())?)
                };
                let step_function = VertexStepFunction::try_from(raw(layout.step_function)?)
                    .map_err(|e| e.to_string())?;
                let step_rate = u32::try_from(layout.step_rate).map_err(|e| e.to_string())?;
                let mut converted = VertexBufferLayoutDescriptor::new(stride);
                converted.step_function = step_function;
                converted.step_rate = step_rate;
                vertex_descriptor.layouts.insert(buffer_index, converted);
            }
            descriptor.vertex_descriptor = Some(vertex_descriptor);
        } else {
            let layouts_slice = if layout_count == 0 || layouts.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(layouts, usize::try_from(layout_count).unwrap_or(0)) }
            };
            if let Some(fallback_vd) = fallback_vertex_descriptor_from_function(vertex, layouts_slice) {
                descriptor.vertex_descriptor = Some(fallback_vd);
            }
        }
        let pipeline = new_or_cached_render_pipeline(device, vertex_handle, fragment_handle, &descriptor)?;
        Ok(owned_handle(pipeline))
    })
}

/// Create a real sampler state from the Objective-C descriptor. No sampler
/// property is replaced with a scene-specific constant.
///
/// # Safety
/// `device` must be live and `info` must point to a readable descriptor.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_sampler(
    device: u64,
    info: *const HmMetalSamplerInfo,
) -> u64 {
    crate::vgpu_dispatch!(device_new_sampler(device, info));
    protect(0, || {
        if info.is_null() {
            return Err("null sampler descriptor".into());
        }
        let info = unsafe { *info };
        fn raw(value: u64) -> Result<u32, String> {
            u32::try_from(value).map_err(|e| e.to_string())
        }
        let mut descriptor = SamplerDescriptor::new();
        descriptor.min_filter =
            SamplerMinMagFilter::try_from(raw(info.min_filter)?).map_err(|e| e.to_string())?;
        descriptor.mag_filter =
            SamplerMinMagFilter::try_from(raw(info.mag_filter)?).map_err(|e| e.to_string())?;
        descriptor.mip_filter =
            SamplerMipFilter::try_from(raw(info.mip_filter)?).map_err(|e| e.to_string())?;
        descriptor.s_address_mode =
            SamplerAddressMode::try_from(raw(info.s_address_mode)?).map_err(|e| e.to_string())?;
        descriptor.t_address_mode =
            SamplerAddressMode::try_from(raw(info.t_address_mode)?).map_err(|e| e.to_string())?;
        descriptor.r_address_mode =
            SamplerAddressMode::try_from(raw(info.r_address_mode)?).map_err(|e| e.to_string())?;
        descriptor.border_color =
            SamplerBorderColor::try_from(raw(info.border_color)?).map_err(|e| e.to_string())?;
        descriptor.normalized_coordinates = info.normalized_coordinates != 0;
        descriptor.lod_min_clamp = info.lod_min_clamp;
        descriptor.lod_max_clamp = info.lod_max_clamp;
        descriptor.lod_average = info.lod_average != 0;
        descriptor.max_anisotropy = raw(info.max_anisotropy)?;
        descriptor.compare_function =
            CompareFunction::try_from(raw(info.compare_function)?).map_err(|e| e.to_string())?;
        descriptor.reduction_mode =
            SamplerReductionMode::try_from(raw(info.reduction_mode)?).map_err(|e| e.to_string())?;
        let mut options = SamplerStateOptions::default();
        options.support_argument_buffers = info.support_argument_buffers != 0;
        let sampler = unsafe { handle_ref::<Device>(device, "device")? }
            .new_sampler_state_with_options(&descriptor, options)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(sampler))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_sampler_release(sampler: u64) {
    crate::vgpu_dispatch!(sampler_release(sampler));
    protect((), || {
        unsafe { release_handle::<SamplerState>(sampler) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_pipeline_clone(pipeline: u64) -> u64 {
    crate::vgpu_dispatch!(pipeline_clone(pipeline));
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<RenderPipelineState>(pipeline, "pipeline")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_pipeline_release(pipeline: u64) {
    crate::vgpu_dispatch!(pipeline_release(pipeline));
    protect((), || {
        unsafe { release_handle::<RenderPipelineState>(pipeline) };
        Ok(())
    });
}

const COMPUTE_PIPELINE_CACHE_CAPACITY: usize = 2048;

pub(super) fn compute_pipeline_cache(
) -> &'static Mutex<HashMap<(u64, String), Vec<(metal2vulkan::pipeline::FunctionDescriptor, ComputePipelineState)>>> {
    static CACHE: OnceLock<
        Mutex<HashMap<(u64, String), Vec<(metal2vulkan::pipeline::FunctionDescriptor, ComputePipelineState)>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Create a compute pipeline from a real compute `MTLFunction`.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_compute_pipeline(
    device: u64,
    compute_function: u64,
) -> u64 {
    crate::vgpu_dispatch!(device_new_compute_pipeline(device, compute_function));
    protect(0, || {
        let dev_ref = unsafe { handle_ref::<Device>(device, "device")? };
        let function = unsafe { handle_ref::<Function>(compute_function, "compute function")? };
        let fn_desc = function.function_descriptor();
        let bucket_key = (device, function.name().to_owned());
        if let Ok(cache) = compute_pipeline_cache().lock() {
            if let Some(entries) = cache.get(&bucket_key) {
                for (desc, state) in entries {
                    if *desc == fn_desc {
                        return Ok(owned_handle(state.clone()));
                    }
                }
            }
        }
        let pipeline = dev_ref
            .new_compute_pipeline_state_with_function(function, &PipelineOptions::default())
            .map_err(|e| e.to_string())?;
        if let Ok(mut cache) = compute_pipeline_cache().lock() {
            if cache.len() > COMPUTE_PIPELINE_CACHE_CAPACITY {
                let to_remove: Vec<_> = cache.keys().take(512).cloned().collect();
                for k in to_remove {
                    cache.remove(&k);
                }
            }
            cache
                .entry(bucket_key)
                .or_default()
                .push((fn_desc, pipeline.clone()));
        }
        Ok(owned_handle(pipeline))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_release(pipeline: u64) {
    crate::vgpu_dispatch!(compute_pipeline_release(pipeline));
    protect((), || {
        unsafe { release_handle::<ComputePipelineState>(pipeline) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_max_total_threads(pipeline: u64) -> u64 {
    crate::vgpu_dispatch!(compute_pipeline_max_total_threads(pipeline));
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.max_total_threads_per_threadgroup()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_thread_execution_width(
    pipeline: u64,
) -> u64 {
    crate::vgpu_dispatch!(compute_pipeline_thread_execution_width(pipeline));
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.thread_execution_width()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_static_threadgroup_memory(
    pipeline: u64,
) -> u64 {
    crate::vgpu_dispatch!(compute_pipeline_static_threadgroup_memory(pipeline));
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.static_threadgroup_memory_length()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_render_pipeline_ex(
    device: u64,
    vertex: u64,
    fragment: u64,
    attachment_info: *const HmMetalColorAttachmentInfo,
    attributes: *const HmMetalVertexAttributeInfo,
    attribute_count: u64,
    layouts: *const HmMetalVertexLayoutInfo,
    layout_count: u64,
    depth_pixel_format: u64,
    stencil_pixel_format: u64,
    raster_sample_count: u64,
) -> u64 {
    crate::vgpu_dispatch!(device_new_render_pipeline_ex(device, vertex, fragment, attachment_info, attributes, attribute_count, layouts, layout_count, depth_pixel_format, stencil_pixel_format, raster_sample_count));
    protect(0, || {
        if attachment_info.is_null() {
            return Err("null render pipeline color attachment".into());
        }
        let vertex_handle = vertex;
        let fragment_handle = fragment;
        let vertex = unsafe { handle_ref::<Function>(vertex, "vertex function")? };
        fn raw(value: u64) -> Result<u32, String> {
            u32::try_from(value).map_err(|e| e.to_string())
        }
        let mut descriptor =
            RenderPipelineDescriptor::new(StageSource::Function(vertex.function_descriptor()));
        if fragment != 0 {
            let fragment = unsafe { handle_ref::<Function>(fragment, "fragment function")? };
            descriptor.fragment = Some(StageSource::Function(fragment.function_descriptor()));
        } else {
            descriptor.fragment = None;
        }
        let attachments = unsafe { std::slice::from_raw_parts(attachment_info, 8) };
        for (slot, info) in descriptor.color_attachments.iter_mut().zip(attachments) {
            if info.pixel_format == 0 {
                continue;
            }
            let pixel_format =
                PixelFormat::try_from(raw(info.pixel_format)?).map_err(|e| e.to_string())?;
            let mut color = ColorAttachmentDescriptor::new(pixel_format);
            color.blending_enabled = info.blending_enabled != 0;
            color.source_rgb_blend_factor =
                BlendFactor::try_from(raw(info.source_rgb_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.destination_rgb_blend_factor =
                BlendFactor::try_from(raw(info.destination_rgb_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.rgb_blend_operation = BlendOperation::try_from(raw(info.rgb_blend_operation)?)
                .map_err(|e| e.to_string())?;
            color.source_alpha_blend_factor =
                BlendFactor::try_from(raw(info.source_alpha_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.destination_alpha_blend_factor =
                BlendFactor::try_from(raw(info.destination_alpha_blend_factor)?)
                    .map_err(|e| e.to_string())?;
            color.alpha_blend_operation =
                BlendOperation::try_from(raw(info.alpha_blend_operation)?)
                    .map_err(|e| e.to_string())?;
            color.write_mask =
                ColorWriteMask::try_from(raw(info.write_mask)?).map_err(|e| e.to_string())?;
            *slot = Some(color);
        }
        if depth_pixel_format != 0 {
            descriptor.depth_format = Some(
                PixelFormat::try_from(raw(depth_pixel_format)?).map_err(|e| e.to_string())?,
            );
        }
        if stencil_pixel_format != 0 {
            descriptor.stencil_format = Some(
                PixelFormat::try_from(raw(stencil_pixel_format)?).map_err(|e| e.to_string())?,
            );
        }
        if raster_sample_count > 1 {
            descriptor.raster_sample_count = raw(raster_sample_count)?;
        }
        if attribute_count != 0 {
            if attributes.is_null() || (layout_count != 0 && layouts.is_null()) {
                return Err("null vertex descriptor array".into());
            }
            let attribute_count = usize::try_from(attribute_count).map_err(|e| e.to_string())?;
            let layout_count = usize::try_from(layout_count).map_err(|e| e.to_string())?;
            let attributes = unsafe { std::slice::from_raw_parts(attributes, attribute_count) };
            let layouts = if layout_count == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(layouts, layout_count) }
            };
            let mut vertex_descriptor = VertexDescriptor::new();
            for attribute in attributes {
                let index = u32::try_from(attribute.index).map_err(|e| e.to_string())?;
                let format =
                    VertexFormat::try_from(raw(attribute.format)?).map_err(|e| e.to_string())?;
                let offset = u32::try_from(attribute.offset).map_err(|e| e.to_string())?;
                let buffer_index =
                    u32::try_from(attribute.buffer_index).map_err(|e| e.to_string())?;
                vertex_descriptor.attributes.insert(
                    index,
                    VertexAttributeDescriptor::new(format, offset, buffer_index),
                );
            }
            for layout in layouts {
                let buffer_index = u32::try_from(layout.buffer_index).map_err(|e| e.to_string())?;
                let stride = if layout.stride == u64::MAX {
                    None
                } else {
                    Some(u32::try_from(layout.stride).map_err(|e| e.to_string())?)
                };
                let step_function = VertexStepFunction::try_from(raw(layout.step_function)?)
                    .map_err(|e| e.to_string())?;
                let step_rate = u32::try_from(layout.step_rate).map_err(|e| e.to_string())?;
                let mut converted = VertexBufferLayoutDescriptor::new(stride);
                converted.step_function = step_function;
                converted.step_rate = step_rate;
                vertex_descriptor.layouts.insert(buffer_index, converted);
            }
            descriptor.vertex_descriptor = Some(vertex_descriptor);
        } else {
            let layouts_slice = if layout_count == 0 || layouts.is_null() {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(layouts, usize::try_from(layout_count).unwrap_or(0)) }
            };
            if let Some(fallback_vd) = fallback_vertex_descriptor_from_function(vertex, layouts_slice) {
                descriptor.vertex_descriptor = Some(fallback_vd);
            }
        }
        let pipeline = new_or_cached_render_pipeline(device, vertex_handle, fragment_handle, &descriptor)?;
        Ok(owned_handle(pipeline))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_depth_stencil_state(
    device: u64,
    info: *const HmMetalDepthStencilInfo,
) -> u64 {
    crate::vgpu_dispatch!(device_new_depth_stencil_state(device, info));
    protect(0, || {
        if info.is_null() {
            return Err("null depth stencil descriptor".into());
        }
        let info = unsafe { *info };
        fn raw(value: u64) -> Result<u32, String> {
            u32::try_from(value).map_err(|e| e.to_string())
        }
        fn make_stencil(s: HmMetalStencilInfo) -> Result<StencilDescriptor, String> {
            let mut out = StencilDescriptor::default();
            out.stencil_compare_function =
                CompareFunction::try_from(raw(s.compare_function)?).map_err(|e| e.to_string())?;
            out.stencil_failure_operation =
                StencilOperation::try_from(raw(s.stencil_failure_operation)?)
                    .map_err(|e| e.to_string())?;
            out.depth_failure_operation =
                StencilOperation::try_from(raw(s.depth_failure_operation)?)
                    .map_err(|e| e.to_string())?;
            out.depth_stencil_pass_operation =
                StencilOperation::try_from(raw(s.depth_stencil_pass_operation)?)
                    .map_err(|e| e.to_string())?;
            out.read_mask = s.read_mask;
            out.write_mask = s.write_mask;
            Ok(out)
        }
        let mut desc = DepthStencilDescriptor::default();
        desc.depth_compare_function =
            CompareFunction::try_from(raw(info.depth_compare_function)?)
                .map_err(|e| e.to_string())?;
        desc.depth_write_enabled = info.depth_write_enabled != 0;
        if info.has_front_stencil != 0 {
            desc.front_face_stencil = make_stencil(info.front_stencil)?;
        }
        if info.has_back_stencil != 0 {
            desc.back_face_stencil = make_stencil(info.back_stencil)?;
        }
        let state = unsafe { handle_ref::<Device>(device, "device")? }
            .new_depth_stencil_state(&desc)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(state))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_depth_stencil_release(state: u64) {
    crate::vgpu_dispatch!(depth_stencil_release(state));
    protect((), || {
        unsafe { release_handle::<DepthStencilState>(state) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_render_pipeline_compiled_reflection(pipeline: u64) -> u64 {
    crate::vgpu_dispatch!(render_pipeline_compiled_reflection(pipeline));
    protect(0, || {
        let pipe = unsafe { handle_ref::<RenderPipelineState>(pipeline, "render pipeline")? };
        let refl = pipe.compiled_reflection().map_err(|e| e.to_string())?;
        Ok(owned_handle(refl))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_reflection_release(refl: u64) {
    crate::vgpu_dispatch!(reflection_release(refl));
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::RenderPipelineReflection>(refl) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_struct_type_release(st: u64) {
    crate::vgpu_dispatch!(struct_type_release(st));
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::StructType>(st) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_array_type_release(arr: u64) {
    crate::vgpu_dispatch!(array_type_release(arr));
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::ArrayType>(arr) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_reflection_binding_count(refl: u64, stage: u32) -> u64 {
    crate::vgpu_dispatch!(reflection_binding_count(refl, stage));
    protect(0, || {
        let r = unsafe {
            handle_ref::<metal2vulkan::reflection::RenderPipelineReflection>(refl, "reflection")?
        };
        let list = match stage {
            0 => r.vertex_bindings(),
            1 => r.fragment_bindings(),
            2 => r.tile_bindings(),
            _ => &[],
        };
        Ok(list.len() as u64)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_reflection_binding_info(
    refl: u64,
    stage: u32,
    idx: u64,
    out: *mut HmMetalBindingInfo,
) -> u64 {
    crate::vgpu_dispatch!(reflection_binding_info(refl, stage, idx, out));
    protect(0, || {
        if out.is_null() {
            return Err("null binding info out".into());
        }
        let r = unsafe {
            handle_ref::<metal2vulkan::reflection::RenderPipelineReflection>(refl, "reflection")?
        };
        let list = match stage {
            0 => r.vertex_bindings(),
            1 => r.fragment_bindings(),
            2 => r.tile_bindings(),
            _ => return Err("invalid stage".into()),
        };
        let b = list
            .get(usize::try_from(idx).map_err(|e| e.to_string())?)
            .ok_or_else(|| "binding index out of range".to_string())?;
        let mut info = HmMetalBindingInfo {
            binding_type: u64::from(b.binding_type().as_raw()),
            access: u64::from(b.access().as_raw()),
            index: u64::from(b.index()),
            is_used: if b.is_used() { 1 } else { 0 },
            is_argument: if b.is_argument() { 1 } else { 0 },
            array_length: 1,
            name_ptr: b.name().as_ptr(),
            name_len: b.name().len(),
            ..Default::default()
        };
        if let Some(buf) = b.buffer() {
            info.buffer_alignment = buf.buffer_alignment();
            info.buffer_data_size = buf.buffer_data_size();
            info.buffer_data_type = u64::from(buf.buffer_data_type().as_raw());
            if let Some(st) = buf.buffer_struct_type() {
                info.struct_handle = owned_handle(st.clone());
            }
        } else if let Some(tex) = b.texture() {
            info.texture_type = u64::from(tex.texture_type().as_raw());
            info.texture_data_type = u64::from(tex.texture_data_type().as_raw());
            info.is_depth_texture = if tex.is_depth_texture() { 1 } else { 0 };
            info.array_length = u64::from(tex.array_length());
        } else if let Some(tg) = b.threadgroup() {
            info.tg_alignment = tg.threadgroup_memory_alignment();
            info.tg_data_size = tg.threadgroup_memory_data_size();
        }
        unsafe { *out = info };
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_struct_member_count(st: u64) -> u64 {
    crate::vgpu_dispatch!(struct_member_count(st));
    protect(0, || {
        let s = unsafe { handle_ref::<metal2vulkan::reflection::StructType>(st, "struct type")? };
        Ok(s.members().len() as u64)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_struct_member_info(
    st: u64,
    idx: u64,
    out: *mut HmMetalStructMemberInfo,
) -> u64 {
    crate::vgpu_dispatch!(struct_member_info(st, idx, out));
    protect(0, || {
        if out.is_null() {
            return Err("null struct member info out".into());
        }
        let s = unsafe { handle_ref::<metal2vulkan::reflection::StructType>(st, "struct type")? };
        let m = s
            .members()
            .get(usize::try_from(idx).map_err(|e| e.to_string())?)
            .ok_or_else(|| "member index out of range".to_string())?;
        let info = HmMetalStructMemberInfo {
            offset: m.offset(),
            data_type: u64::from(m.data_type().as_raw()),
            argument_index: u64::from(m.argument_index()),
            struct_handle: m.struct_type().map(|t| owned_handle(t.clone())).unwrap_or(0),
            array_handle: m.array_type().map(|t| owned_handle(t.clone())).unwrap_or(0),
            name_ptr: m.name().as_ptr(),
            name_len: m.name().len(),
        };
        unsafe { *out = info };
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_array_type_info(
    arr: u64,
    out: *mut HmMetalArrayTypeInfo,
) -> u64 {
    crate::vgpu_dispatch!(array_type_info(arr, out));
    protect(0, || {
        if out.is_null() {
            return Err("null array type info out".into());
        }
        let a = unsafe { handle_ref::<metal2vulkan::reflection::ArrayType>(arr, "array type")? };
        let info = HmMetalArrayTypeInfo {
            element_type: u64::from(a.element_type().as_raw()),
            array_length: u64::from(a.array_length()),
            stride: a.stride(),
            elem_struct_handle: a
                .element_struct_type()
                .map(|t| owned_handle(t.clone()))
                .unwrap_or(0),
            elem_array_handle: a
                .element_array_type()
                .map(|t| owned_handle(t.clone()))
                .unwrap_or(0),
        };
        unsafe { *out = info };
        Ok(1)
    })
}
