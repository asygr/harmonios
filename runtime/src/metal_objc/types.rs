use std::ffi::c_char;

/// C layout shared with ca_renderer_probe.cpp. All fields use Metal's raw
/// 64-bit `NSUInteger` representation on the ARM64 guest.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalTextureInfo {
    pub device_registry_id: u64,
    pub pixel_format: u64,
    pub texture_type: u64,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
    pub mipmap_level_count: u64,
    pub array_length: u64,
    pub sample_count: u64,
    pub usage: u64,
    pub storage_mode: u64,
    pub cpu_cache_mode: u64,
    pub hazard_tracking_mode: u64,
    pub resource_options: u64,
    pub allow_gpu_optimized_contents: u64,
}

/// C layout shared with ca_renderer_probe.cpp for `MTLRegion` readback.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRegion {
    pub origin_x: u64,
    pub origin_y: u64,
    pub origin_z: u64,
    pub width: u64,
    pub height: u64,
    pub depth: u64,
}

/// The single color attachment needed by the scene-0 render pass. Other
/// attachments are rejected by the Objective-C descriptor translator rather
/// than silently discarded.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassColorInfo {
    pub texture: u64,
    pub level: u64,
    pub slice: u64,
    pub depth_plane: u64,
    pub load_action: u64,
    pub store_action: u64,
    pub store_action_options: u64,
    pub clear_red: f64,
    pub clear_green: f64,
    pub clear_blue: f64,
    pub clear_alpha: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassInfo {
    pub colors: [HmMetalRenderPassColorInfo; 8],
    pub render_target_array_length: u64,
    pub render_target_width: u64,
    pub render_target_height: u64,
    pub default_raster_sample_count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassColorInfoEx {
    pub base: HmMetalRenderPassColorInfo,
    pub resolve_texture: u64,
    pub resolve_level: u64,
    pub resolve_slice: u64,
    pub resolve_depth_plane: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassDepthInfo {
    pub texture: u64,
    pub level: u64,
    pub slice: u64,
    pub depth_plane: u64,
    pub resolve_texture: u64,
    pub resolve_level: u64,
    pub resolve_slice: u64,
    pub resolve_depth_plane: u64,
    pub load_action: u64,
    pub store_action: u64,
    pub store_action_options: u64,
    pub clear_depth: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassStencilInfo {
    pub texture: u64,
    pub level: u64,
    pub slice: u64,
    pub depth_plane: u64,
    pub resolve_texture: u64,
    pub resolve_level: u64,
    pub resolve_slice: u64,
    pub resolve_depth_plane: u64,
    pub load_action: u64,
    pub store_action: u64,
    pub store_action_options: u64,
    pub clear_stencil: u32,
    pub _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalRenderPassInfoEx {
    pub colors: [HmMetalRenderPassColorInfoEx; 8],
    pub depth: HmMetalRenderPassDepthInfo,
    pub stencil: HmMetalRenderPassStencilInfo,
    pub render_target_array_length: u64,
    pub render_target_width: u64,
    pub render_target_height: u64,
    pub default_raster_sample_count: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalStencilInfo {
    pub compare_function: u64,
    pub stencil_failure_operation: u64,
    pub depth_failure_operation: u64,
    pub depth_stencil_pass_operation: u64,
    pub read_mask: u32,
    pub write_mask: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalDepthStencilInfo {
    pub depth_compare_function: u64,
    pub depth_write_enabled: u64,
    pub has_front_stencil: u64,
    pub has_back_stencil: u64,
    pub front_stencil: HmMetalStencilInfo,
    pub back_stencil: HmMetalStencilInfo,
}

/// `MTLRenderPipelineColorAttachmentDescriptor`'s real blend state.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalColorAttachmentInfo {
    pub pixel_format: u64,
    pub blending_enabled: u64,
    pub source_rgb_blend_factor: u64,
    pub destination_rgb_blend_factor: u64,
    pub rgb_blend_operation: u64,
    pub source_alpha_blend_factor: u64,
    pub destination_alpha_blend_factor: u64,
    pub alpha_blend_operation: u64,
    pub write_mask: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalVertexAttributeInfo {
    pub index: u64,
    pub format: u64,
    pub offset: u64,
    pub buffer_index: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalVertexLayoutInfo {
    pub buffer_index: u64,
    pub stride: u64,
    pub step_function: u64,
    pub step_rate: u64,
}

/// The real `MTLSamplerDescriptor` fields needed to create a sampler state.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalSamplerInfo {
    pub min_filter: u64,
    pub mag_filter: u64,
    pub mip_filter: u64,
    pub s_address_mode: u64,
    pub t_address_mode: u64,
    pub r_address_mode: u64,
    pub border_color: u64,
    pub normalized_coordinates: u64,
    pub max_anisotropy: u64,
    pub compare_function: u64,
    pub reduction_mode: u64,
    pub support_argument_buffers: u64,
    pub lod_average: u64,
    pub lod_min_clamp: f32,
    pub lod_max_clamp: f32,
}

/// One borrowed function-constant value, valid for the descriptor call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct HmMetalFunctionConstantValue {
    pub name: *const c_char,
    pub index: u64,
    pub use_index: u64,
    pub data_type: u64,
    pub bytes: *const u8,
    pub byte_count: u64,
}

/// Public declaration metadata for one function constant.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmMetalFunctionConstantInfo {
    pub index: u64,
    pub data_type: u64,
}

/// Reflection metadata for one `MTLVertexAttribute`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HmMetalVertexAttrReflection {
    pub name: [c_char; 128],
    pub attribute_index: u64,
    pub attribute_type: u64,
    pub active: u8,
    pub patch_data: u8,
    pub patch_control_point_data: u8,
    pub _pad: [u8; 5],
}

impl Default for HmMetalVertexAttrReflection {
    fn default() -> Self {
        Self {
            name: [0; 128],
            attribute_index: 0,
            attribute_type: 0,
            active: 0,
            patch_data: 0,
            patch_control_point_data: 0,
            _pad: [0; 5],
        }
    }
}

/// Reflection metadata for one `MTLArgument` / `MTLBinding`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HmMetalArgumentReflection {
    pub name: [c_char; 128],
    pub stage: u32, // 0 = vertex, 1 = fragment
    pub binding_type: u32,
    pub access: u32,
    pub index: u32,
    pub active: u8,
    pub _pad: [u8; 7],
    pub buffer_alignment: u64,
    pub buffer_data_size: u64,
    pub buffer_data_type: u64,
    pub texture_type: u64,
    pub texture_data_type: u64,
    pub member_start: u32,
    pub member_count: u32,
}

impl Default for HmMetalArgumentReflection {
    fn default() -> Self {
        Self {
            name: [0; 128],
            stage: 0,
            binding_type: 0,
            access: 0,
            index: 0,
            active: 0,
            _pad: [0; 7],
            buffer_alignment: 0,
            buffer_data_size: 0,
            buffer_data_type: 0,
            texture_type: 0,
            texture_data_type: 0,
            member_start: 0,
            member_count: 0,
        }
    }
}

/// Reflection metadata for one `MTLStructMember` (with optional `MTLArrayType` / nested struct).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HmMetalStructMemberReflection {
    pub name: [c_char; 128],
    pub offset: u64,
    pub data_type: u64,
    pub argument_index: u32,
    pub array_length: u32,
    pub array_stride: u64,
    pub array_element_type: u64,
    pub child_member_start: u32,
    pub child_member_count: u32,
}

impl Default for HmMetalStructMemberReflection {
    fn default() -> Self {
        Self {
            name: [0; 128],
            offset: 0,
            data_type: 0,
            argument_index: 0,
            array_length: 0,
            array_stride: 0,
            array_element_type: 0,
            child_member_start: 0,
            child_member_count: 0,
        }
    }
}

/// Raw shared Vulkan device/queue handles exported to C++ graphics layer.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct HmVulkanSharedHandles {
    pub vk_instance: u64,
    pub vk_physical_device: u64,
    pub vk_device: u64,
    pub vk_queue: u64,
    pub queue_family_index: u32,
    pub _pad: u32,
    pub device_handle: u64,
    pub queue_handle: u64,
}

/// Configure the persistent on-disk directory for `VkPipelineCache`, `metal2vulkan`
/// shader cache, and compiled SPIR-V / MSL->AIR caches.
///
/// # Safety

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct HmMetalBindingInfo {
    pub binding_type: u64,
    pub access: u64,
    pub index: u64,
    pub is_used: u8,
    pub is_argument: u8,
    pub is_depth_texture: u8,
    pub _pad: [u8; 5],
    pub buffer_alignment: u64,
    pub buffer_data_size: u64,
    pub buffer_data_type: u64,
    pub texture_type: u64,
    pub texture_data_type: u64,
    pub array_length: u64,
    pub tg_alignment: u64,
    pub tg_data_size: u64,
    pub struct_handle: u64,
    pub name_ptr: *const u8,
    pub name_len: usize,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct HmMetalStructMemberInfo {
    pub offset: u64,
    pub data_type: u64,
    pub argument_index: u64,
    pub struct_handle: u64,
    pub array_handle: u64,
    pub name_ptr: *const u8,
    pub name_len: usize,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub struct HmMetalArrayTypeInfo {
    pub element_type: u64,
    pub array_length: u64,
    pub stride: u64,
    pub elem_struct_handle: u64,
    pub elem_array_handle: u64,
}
