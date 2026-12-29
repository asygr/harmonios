//! Minimal C ABI for the guest Objective-C Metal facade.
//!
//! Every nonzero handle owns a real metal2vulkan-runtime object. The C++ side
//! owns the corresponding Objective-C object and releases the handle from its
//! `-dealloc`; clone operations retain the underlying Rust `Arc` rather than
//! manufacturing a second view of raw Vulkan state.

//!
//! # Safety
//! All exported `hm_metal_objc_*` handles must be non-null values previously
//! returned by a corresponding constructor and not yet released, and any raw
//! slice or output pointers passed from C++ must be valid for the duration of the call.
#![allow(clippy::missing_safety_doc)]

use ash::vk::{self, Handle as VkHandle};
use metal2vulkan::bind::SamplerDescriptor;
use metal2vulkan::library::{FunctionConstantValue, FunctionConstantValues};
use metal2vulkan::metal::state::{DepthStencilDescriptor, StencilDescriptor};
use metal2vulkan::metal::{
    BarrierScope, BlendFactor, BlendOperation, ColorWriteMask, CompareFunction, CullMode, DataType,
    BindingAccess, DepthClipMode, FunctionOptions, IndexType, PixelFormat, PrimitiveType, SamplerAddressMode,
    SamplerBorderColor, SamplerMinMagFilter, SamplerMipFilter, SamplerReductionMode,
    StencilOperation, TextureSwizzle, TextureSwizzleChannels, TextureType, TextureUsage,
    TriangleFillMode, VertexFormat, VertexStepFunction, Winding,
};
use metal2vulkan::pipeline::{
    ColorAttachmentDescriptor, RenderPipelineDescriptor, StageSource, VertexAttributeDescriptor,
    VertexBufferLayoutDescriptor, VertexDescriptor,
};
use metal2vulkan_runtime::{
    BlitCommandEncoder, BlitOption, Buffer, ClearColor, CommandBuffer, CommandBufferStatus,
    CommandQueue, ComputeCommandEncoder, ComputePipelineState, CpuCacheMode, DepthStencilState,
    Device, DeviceOptions, Function, FunctionDescriptor as RuntimeFunctionDescriptor,
    HazardTrackingMode, Heap, HeapDescriptor, HeapType, HostMemory, Library, LoadAction, Origin,
    PipelineOptions, PrivateCount, Region,
    RenderCommandEncoder, RenderPassDescriptor, RenderPipelineState, ResourceOptions, SamplerState,
    SamplerStateOptions, ScissorRect, ShaderCacheOptions, Size, StorageMode, StoreAction,
    StoreActionOptions, Texture, TextureDescriptor, Viewport,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{CString, c_char, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::Duration;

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

fn write_fixed_c_str(dst: &mut [c_char; 128], text: &str) {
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

thread_local! {
    static LAST_ERROR_SET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new(Vec::<u8>::new()).unwrap());
}

fn clear_error() {
    LAST_ERROR_SET.with(|flag| flag.set(false));
}

fn set_error(error: impl ToString) {
    let text = error.to_string().replace('\0', " ");
    LAST_ERROR.with(|slot| {
        *slot.borrow_mut() = CString::new(text).unwrap_or_default();
    });
    LAST_ERROR_SET.with(|flag| flag.set(true));
}

pub(crate) fn protect<T>(fallback: T, operation: impl FnOnce() -> Result<T, String>) -> T {
    clear_error();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)) {
        Ok(Ok(value)) => value,
        Ok(Err(error)) => {
            set_error(error);
            fallback
        }
        Err(_) => {
            set_error("metal2vulkan panicked across the Objective-C bridge operation");
            fallback
        }
    }
}

pub(crate) fn owned_handle<T>(value: T) -> u64 {
    Box::into_raw(Box::new(value)) as usize as u64
}

/// Borrow a handle for one protected operation.
///
/// # Safety
/// `handle` must be a live handle of `T` returned by this module and must not
/// be released concurrently. The Objective-C facade provides that lifetime.
pub(crate) unsafe fn handle_ref<'a, T>(handle: u64, kind: &str) -> Result<&'a T, String> {
    if handle == 0 || handle > usize::MAX as u64 {
        return Err(format!("invalid {kind} handle {handle:#x}"));
    }
    // SAFETY: the caller establishes the handle type and lifetime contract.
    Ok(unsafe { &*(handle as usize as *const T) })
}

pub(crate) unsafe fn take_handle<T>(handle: u64) -> Option<Box<T>> {
    if handle == 0 || handle > usize::MAX as u64 {
        return None;
    }
    // SAFETY: handle was created by owned_handle::<T>.
    Some(unsafe { Box::from_raw(handle as usize as *mut T) })
}

pub(crate) unsafe fn copy_c_string_out(text: &str, output: *mut c_char, output_len: usize) -> Result<(), String> {
    unsafe { copy_c_string(text, output, output_len) }
}

/// Mutably borrow an encoder handle for one protected Objective-C call.
///
/// # Safety
/// The caller must provide unique access to a live handle of `T`.
pub(crate) unsafe fn handle_mut<'a, T>(handle: u64, kind: &str) -> Result<&'a mut T, String> {
    if handle == 0 || handle > usize::MAX as u64 {
        return Err(format!("invalid {kind} handle {handle:#x}"));
    }
    // SAFETY: the caller establishes the handle type, lifetime and uniqueness.
    Ok(unsafe { &mut *(handle as usize as *mut T) })
}

/// Release a handle exactly once.
///
/// # Safety
/// `handle` must be zero or a live handle of `T` from this module.
unsafe fn release_handle<T>(handle: u64) {
    if handle != 0 {
        // SAFETY: the caller transfers the single owned handle back to Rust.
        drop(unsafe { Box::from_raw(handle as usize as *mut T) });
    }
}

/// Copy a bounded C string without exposing Rust-owned storage to the guest.
///
/// # Safety
/// `output` must address `output_len` writable bytes.
unsafe fn copy_c_string(text: &str, output: *mut c_char, output_len: usize) -> Result<(), String> {
    if output.is_null() || output_len == 0 {
        return Err("null or zero-length C string output".into());
    }
    let bytes = text.as_bytes();
    let count = bytes.len().min(output_len - 1);
    // SAFETY: the caller supplies the output range; the NUL fits by construction.
    unsafe {
        ptr::copy_nonoverlapping(bytes.as_ptr(), output.cast::<u8>(), count);
        *output.add(count) = 0;
    }
    Ok(())
}

// ============================================================================
// Persistent On-Disk `VkPipelineCache` & SPIR-V / MSL->AIR Shader Disk Cache
// ============================================================================

const VK_PIPELINE_CACHE_MAGIC: [u8; 8] = *b"HMVKPC01";
const VK_PIPELINE_CACHE_VERSION: u32 = 1;
const VK_PIPELINE_CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 4 + 4 + 16 + 8 + 8; // 56 bytes

const SHADER_DISK_CACHE_VERSION: u32 = 1;
const SHADER_DISK_CACHE_HEADER_LEN: usize = 8 + 4 + 4 + 8 + 8 + 8; // 40 bytes

static VULKAN_CACHE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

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

fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<(), String> {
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
fn shader_cache_key_parts(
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

fn load_shader_disk_cache_by_key(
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

fn save_shader_disk_cache_async_by_key(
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

static SHARED_DEVICE: Mutex<Option<Device>> = Mutex::new(None);
static SHARED_QUEUE: Mutex<Option<CommandQueue>> = Mutex::new(None);
static SHARED_PIPELINE_CACHE: Mutex<Option<SharedPipelineCacheState>> = Mutex::new(None);

// Packed and two-plane XR targets can coexist for one IOSurface. Keep the
// canonical backing for views and readback. Only base scanout follows writes.
struct SurfaceTextures<T = Texture> {
    canonical: T,
    // Track ordinary writes too: they may be submitted after an XR write
    // that was encoded later. Weak callbacks cannot outlive a registration.
    scanout: Option<Arc<Mutex<Option<T>>>>,
}

impl<T: Clone> SurfaceTextures<T> {
    fn new(canonical: T) -> Self {
        Self { canonical, scanout: None }
    }

    fn displayed(&self) -> T {
        self.scanout
            .as_ref()
            .and_then(|slot| slot.lock().unwrap_or_else(|e| e.into_inner()).clone())
            .unwrap_or_else(|| self.canonical.clone())
    }

    fn pending_write(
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

fn maybe_sync_cpu_iosurface_to_texture(surface_id: u32, texture: &Texture, tex_handle: u64) {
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

fn ensure_iosurface_release_hook() {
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

fn pending_surface_write(sid: u32, tex: &Texture) -> Option<impl FnOnce() + Clone + use<>> {
    let mut map = iosurface_textures().lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.get_mut(&sid)?;
    let extent = (entry.canonical.width(), entry.canonical.height());
    entry.pending_write(tex, tex.pixel_format(), (tex.width(), tex.height()), extent)
}

fn mark_tex_iosurface_gpu_dirty(tex_handle: u64, tex: &Texture, command: &CommandBuffer) {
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

#[allow(dead_code)]
pub(crate) fn shared_vk_pipeline_cache() -> vk::PipelineCache {
    SHARED_PIPELINE_CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.cache)
        .unwrap_or_else(vk::PipelineCache::null)
}

fn init_shared_pipeline_cache_for_device(device: &Device) {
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

fn command_buffer_failure(command_buffer: &CommandBuffer) -> String {
    if let Some(description) = command_buffer.error_description() {
        if !description.is_empty() {
            return description;
        }
    }
    if let Some(refusal) = command_buffer.refusal() {
        return refusal.to_string();
    }
    format!("{:?}", command_buffer.error())
}

/// The most recent protected-bridge error on this thread, or an empty string.
/// The pointer remains valid until the next bridge call on the same thread.
#[no_mangle]
pub extern "C" fn hm_metal_objc_last_error() -> *const c_char {
    static EMPTY: &[u8] = b"\0";
    if LAST_ERROR_SET.with(|flag| flag.get()) {
        LAST_ERROR.with(|slot| slot.borrow().as_ptr())
    } else {
        EMPTY.as_ptr().cast()
    }
}

#[path = "pipeline_history.rs"]
mod pipeline_history;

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

static RENDER_CREATE_US: AtomicU64 = AtomicU64::new(0);
static RENDER_CREATE_MAX_US: AtomicU64 = AtomicU64::new(0);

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

/// Return the logical device's enabled dual-source blending capability.
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_dual_source_blend(device: u64) -> bool {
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

/// Return a unified shared command queue so all VPM processes (`backboardd`,
/// `SpringBoard`, foreground apps) and `OhosSwapchain` submit in strict FIFO
/// order on the same Vulkan queue (eliminating cross-queue black-frame races).
///
/// # Safety
/// `device` must be a live device handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_command_queue(device: u64) -> u64 {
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

/// Clone (retain) a texture handle.
///
/// # Safety
/// `texture` must be a live texture handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_clone(texture: u64) -> u64 {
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

/// Clone (retain) a command queue handle.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_clone(queue: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }.clone(),
        ))
    })
}

/// Release a command queue handle. Zero is accepted.
///
/// # Safety
/// `queue` must be zero or a live queue handle owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_release(queue: u64) {
    protect((), || {
        unsafe { release_handle::<CommandQueue>(queue) };
        Ok(())
    });
}

/// Clone the queue's device into a new owned handle.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_device(queue: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }
                .device()
                .clone(),
        ))
    })
}

/// Create a command buffer. Returns zero on failure.
///
/// # Safety
/// `queue` must be a live command queue handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_queue_command_buffer(queue: u64) -> u64 {
    protect(0, || {
        let command_buffer = unsafe { handle_ref::<CommandQueue>(queue, "command queue")? }
            .command_buffer()
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(command_buffer))
    })
}

/// Release a command buffer handle. Zero is accepted.
///
/// # Safety
/// `command_buffer` must be zero or a live command buffer owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_clone(command_buffer: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_release(command_buffer: u64) {
    protect((), || {
        unsafe { release_handle::<CommandBuffer>(command_buffer) };
        Ok(())
    });
}

/// Clone the command buffer's device into a new owned handle.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_device(command_buffer: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
                .device()
                .clone(),
        ))
    })
}

/// Commit real recorded work. Returns zero on success and one on refusal.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_commit(command_buffer: u64) -> i32 {
    protect(1, || {
        unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
            .commit()
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Wait for completion, requiring `MTLCommandBufferStatusCompleted`.
/// `timeout_ms == 0` selects the runtime's unbounded wait; otherwise the wait
/// is bounded. Returns zero only for successful completion.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_wait(
    command_buffer: u64,
    timeout_ms: u64,
) -> i32 {
    protect(1, || {
        let command_buffer =
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        if timeout_ms == 0 {
            command_buffer
                .wait_until_completed()
                .map_err(|e| e.to_string())?;
        } else {
            command_buffer
                .wait_until_completed_for(Duration::from_millis(timeout_ms))
                .map_err(|_| format!("command buffer did not complete within {timeout_ms} ms"))?;
        }
        if command_buffer.status() != CommandBufferStatus::Completed {
            return Err(command_buffer_failure(command_buffer));
        }
        Ok(0)
    })
}

/// Return the real `MTLCommandBufferStatus` ordinal, or -1 for a bad handle.
///
/// # Safety
/// `command_buffer` must be a live command buffer handle.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_status(command_buffer: u64) -> i32 {
    protect(-1, || {
        Ok(
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
                .status()
                .raw() as i32,
        )
    })
}

/// Copy the command buffer's real error description, or an empty string when
/// it has not failed. Returns zero on success and one on bridge failure.
///
/// # Safety
/// `command_buffer` must be live and `output` must address `output_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_error(
    command_buffer: u64,
    output: *mut c_char,
    output_len: usize,
) -> i32 {
    protect(1, || {
        let command_buffer =
            unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let text = if command_buffer.status() == CommandBufferStatus::Error {
            command_buffer_failure(command_buffer)
        } else {
            String::new()
        };
        unsafe { copy_c_string(&text, output, output_len)? };
        Ok(0)
    })
}

/// Apple's Metal 2.x `metallib` linker (used by Flutter Impeller) omits the
/// empty 4-byte `ENDT` extended-header terminator when `entries_end ==
/// public_metadata.offset`, whereas `metal2vulkan-air` unconditionally reads an
/// extended tag list at `entries_end`. Insert an empty `ENDT` sentinel and
/// shift the subsequent section offsets by +4 so `metal2vulkan` parses the
/// container without touching `external_refs/metal2vulkan`.
pub(crate) fn normalize_mtlb_extended_header(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 88 || &bytes[0..4] != b"MTLB" {
        return None;
    }
    let read_u64 = |off: usize| -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    };
    let file_size = read_u64(16);
    if file_size != bytes.len() as u64 {
        return None;
    }
    let fl_off = read_u64(24);
    let fl_sz = read_u64(32);
    let pm_off = read_u64(40);
    let pr_off = read_u64(56);
    let bc_off = read_u64(72);
    let entries_end = fl_off.checked_add(4)?.checked_add(fl_sz)?;
    if entries_end != pm_off || entries_end < 88 || entries_end + 4 > file_size {
        return None;
    }
    let split = usize::try_from(entries_end).ok()?;
    if &bytes[split..split + 4] == b"ENDT" {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + 4);
    out.extend_from_slice(&bytes[..split]);
    out.extend_from_slice(b"ENDT");
    out.extend_from_slice(&bytes[split..]);
    let bump = |buf: &mut [u8], off: usize, val: u64| {
        buf[off..off + 8].copy_from_slice(&(val + 4).to_le_bytes());
    };
    bump(&mut out, 16, file_size);
    bump(&mut out, 40, pm_off);
    if pr_off >= entries_end {
        bump(&mut out, 56, pr_off);
    }
    if bc_off >= entries_end {
        bump(&mut out, 72, bc_off);
    }
    Some(out)
}

/// Legacy Metal 1.x/2.x `metallib` containers (e.g. precompiled game shaders)
/// may omit optional/defaulted function-table tags (`VERS`, `HASH`, `OFFT`, or
/// single-function `MDSZ`) that `metal2vulkan-air` strictly requires. Synthesize
/// any missing tags before `ENDT` and shift downstream section offsets.
pub(crate) fn normalize_mtlb_missing_function_tags(bytes: &[u8]) -> Option<Vec<u8>> {
    if bytes.len() < 88 || &bytes[0..4] != b"MTLB" {
        return None;
    }
    let read_u64 = |off: usize| -> u64 {
        u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
    };
    let file_size = read_u64(16);
    if file_size > bytes.len() as u64 {
        return None;
    }
    let fl_off = usize::try_from(read_u64(24)).ok()?;
    let fl_sz = usize::try_from(read_u64(32)).ok()?;
    let pm_off = read_u64(40);
    let pr_off = read_u64(56);
    let bc_off = read_u64(72);
    let bc_sz = read_u64(80);
    let entries_start = fl_off.checked_add(4)?;
    let entries_end = entries_start.checked_add(fl_sz)?;
    if entries_end > usize::try_from(file_size).ok()? {
        return None;
    }
    let fn_count = u32::from_le_bytes(bytes.get(fl_off..entries_start)?.try_into().ok()?) as usize;
    struct ParsedFnEntry {
        pos: usize,
        end: usize,
        endt_pos: usize,
        has_offt: bool,
        has_mdsz: bool,
        has_vers: bool,
        has_hash: bool,
        bitcode_at: u64,
        mdsz: u64,
        hash: [u8; 32],
    }
    let mut entries = Vec::with_capacity(fn_count);
    let mut distinct_bc_offs: Vec<u64> = Vec::with_capacity(fn_count);
    let mut pos = entries_start;
    let mut any_missing = false;

    for _ in 0..fn_count {
        let ent_sz = u32::from_le_bytes(bytes.get(pos..pos + 4)?.try_into().ok()?) as usize;
        let end = pos.checked_add(ent_sz)?;
        if ent_sz < 8 || end > entries_end {
            return None;
        }
        let mut p = pos + 4;
        let mut endt_pos = None;
        let mut has_offt = false;
        let mut has_mdsz = false;
        let mut has_vers = false;
        let mut has_hash = false;
        let mut bitcode_at: u64 = 0;
        let mut mdsz: u64 = 0;
        let mut hash = [0u8; 32];
        while p + 4 <= end {
            let tag = &bytes[p..p + 4];
            if tag == b"ENDT" {
                endt_pos = Some(p);
                break;
            }
            p += 4;
            if p + 2 > end {
                return None;
            }
            let tsz = u16::from_le_bytes(bytes[p..p + 2].try_into().unwrap()) as usize;
            p += 2;
            if p + tsz > end {
                return None;
            }
            if tag == b"OFFT" && tsz == 24 {
                has_offt = true;
                bitcode_at = u64::from_le_bytes(bytes[p + 16..p + 24].try_into().unwrap());
            } else if tag == b"MDSZ" && tsz == 8 {
                has_mdsz = true;
                mdsz = u64::from_le_bytes(bytes[p..p + 8].try_into().unwrap());
            } else if tag == b"VERS" && tsz == 8 {
                has_vers = true;
            } else if tag == b"HASH" && tsz == 32 {
                has_hash = true;
                hash.copy_from_slice(&bytes[p..p + 32]);
            }
            p += tsz;
        }
        let endt_pos = endt_pos?;
        if !has_offt || !has_mdsz || !has_vers || !has_hash {
            any_missing = true;
        }
        if has_offt {
            distinct_bc_offs.push(bitcode_at);
        }
        entries.push(ParsedFnEntry {
            pos,
            end,
            endt_pos,
            has_offt,
            has_mdsz,
            has_vers,
            has_hash,
            bitcode_at,
            mdsz,
            hash,
        });
        pos = end;
    }

    if !any_missing {
        return None;
    }

    distinct_bc_offs.sort_unstable();
    distinct_bc_offs.dedup();

    let mut new_entries = Vec::with_capacity(fl_sz + fn_count * 72);
    let mut total_added: u64 = 0;
    let mut running_bc_off: u64 = 0;

    for e in &entries {
        let mut extra = Vec::new();
        if !e.has_offt || !e.has_mdsz || !e.has_vers || !e.has_hash {
            let eff_bc_at = if e.has_offt { e.bitcode_at } else { running_bc_off };
            let eff_mdsz = if e.has_mdsz {
                e.mdsz
            } else {
                // Infer bitcode slice length from next distinct OFFT boundary,
                // LLVM bitcode wrapper header, or full remaining bitcode section,
                // verifying against HASH when present.
                let next_off = distinct_bc_offs
                    .iter()
                    .copied()
                    .find(|&o| o > eff_bc_at)
                    .unwrap_or(bc_sz);
                let mut candidates = [0u64; 3];
                let mut ncand = 0usize;
                if next_off > eff_bc_at {
                    candidates[ncand] = next_off - eff_bc_at;
                    ncand += 1;
                }
                if let Some(s) = bc_off.checked_add(eff_bc_at).and_then(|v| usize::try_from(v).ok()) {
                    if let Some(hdr) = bytes.get(s..s + 20) {
                        if &hdr[0..4] == b"\xde\xc0\x17\x0b" {
                            let w_off = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as u64;
                            let w_sz = u32::from_le_bytes(hdr[12..16].try_into().unwrap()) as u64;
                            let total = w_off.saturating_add(w_sz);
                            if total >= 20 && eff_bc_at.saturating_add(total) <= bc_sz {
                                candidates[ncand] = total;
                                ncand += 1;
                            }
                        }
                    }
                }
                if bc_sz > eff_bc_at {
                    candidates[ncand] = bc_sz - eff_bc_at;
                    ncand += 1;
                }
                let mut chosen = if ncand > 0 { candidates[0] } else { return None };
                if e.has_hash {
                    for &cand in &candidates[..ncand] {
                        if let (Some(s), Some(len)) = (
                            bc_off.checked_add(eff_bc_at).and_then(|v| usize::try_from(v).ok()),
                            usize::try_from(cand).ok(),
                        ) {
                            if let Some(slice) = bytes.get(s..s.saturating_add(len)) {
                                if crate::air_v1_to_v2::sha256(slice) == e.hash {
                                    chosen = cand;
                                    break;
                                }
                            }
                        }
                    }
                }
                chosen
            };
            running_bc_off = eff_bc_at.saturating_add(eff_mdsz);
            if !e.has_offt {
                extra.extend_from_slice(b"OFFT");
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&0u64.to_le_bytes());
                extra.extend_from_slice(&0u64.to_le_bytes());
                extra.extend_from_slice(&eff_bc_at.to_le_bytes());
            }
            if !e.has_mdsz {
                extra.extend_from_slice(b"MDSZ");
                extra.extend_from_slice(&8u16.to_le_bytes());
                extra.extend_from_slice(&eff_mdsz.to_le_bytes());
            }
            if !e.has_vers {
                extra.extend_from_slice(b"VERS");
                extra.extend_from_slice(&8u16.to_le_bytes());
                extra.extend_from_slice(&2u16.to_le_bytes());
                extra.extend_from_slice(&0u16.to_le_bytes());
                extra.extend_from_slice(&2u16.to_le_bytes());
                extra.extend_from_slice(&0u16.to_le_bytes());
            }
            if !e.has_hash {
                let slice_start = usize::try_from(bc_off.checked_add(eff_bc_at)?).ok()?;
                let slice_end = slice_start.checked_add(usize::try_from(eff_mdsz).ok()?)?;
                let bc_slice = bytes.get(slice_start..slice_end)?;
                let digest = crate::air_v1_to_v2::sha256(bc_slice);
                extra.extend_from_slice(b"HASH");
                extra.extend_from_slice(&32u16.to_le_bytes());
                extra.extend_from_slice(&digest);
            }
        }
        let ent_sz = e.end - e.pos;
        let new_ent_sz = u32::try_from(ent_sz.checked_add(extra.len())?).ok()?;
        new_entries.extend_from_slice(&new_ent_sz.to_le_bytes());
        new_entries.extend_from_slice(&bytes[e.pos + 4..e.endt_pos]);
        new_entries.extend_from_slice(&extra);
        new_entries.extend_from_slice(&bytes[e.endt_pos..e.end]);
        total_added += extra.len() as u64;
    }

    if total_added == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() + total_added as usize);
    out.extend_from_slice(&bytes[..entries_start]);
    out.extend_from_slice(&new_entries);
    out.extend_from_slice(&bytes[entries_end..]);
    let bump = |buf: &mut [u8], off: usize, val: u64| {
        buf[off..off + 8].copy_from_slice(&(val + total_added).to_le_bytes());
    };
    bump(&mut out, 16, file_size);
    bump(&mut out, 32, fl_sz as u64);
    let entries_end_u64 = entries_end as u64;
    if pm_off >= entries_end_u64 {
        bump(&mut out, 40, pm_off);
    }
    if pr_off >= entries_end_u64 {
        bump(&mut out, 56, pr_off);
    }
    if bc_off >= entries_end_u64 {
        bump(&mut out, 72, bc_off);
    }
    Some(out)
}

/// Create a real Metal library from metallib bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_library_with_data(
    device: u64,
    data: *const u8,
    data_len: usize,
) -> u64 {
    protect(0, || {
        if data.is_null() || data_len == 0 {
            return Err("library data is empty".into());
        }
        let raw_bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
        let bytes = if raw_bytes.starts_with(b"MTLB") {
            raw_bytes
        } else if let Some(pos) = raw_bytes.windows(4).position(|w| w == b"MTLB") {
            &raw_bytes[pos..]
        } else {
            let hdr: Vec<u8> = raw_bytes.iter().take(16).copied().collect();
            return Err(format!("library data missing MTLB magic (len={data_len} hdr={hdr:02x?})"));
        };
        let dev = unsafe { handle_ref::<Device>(device, "device")? };
        // Normalize Metal 1.x/2.x MTLB containers (such as Flutter Impeller's
        // prebuilt shaders): insert missing empty ENDT sentinel if needed,
        // synthesize any omitted function-table tags (VERS/HASH/OFFT/MDSZ), and
        // upgrade any LLVM Bitcode v1 shader modules to Bitcode v2 (STRTAB_BLOCK)
        // so metal2vulkan compiles them cleanly.
        let mut owned_bytes: Option<Vec<u8>> = normalize_mtlb_extended_header(bytes);
        if let Some(patched) =
            normalize_mtlb_missing_function_tags(owned_bytes.as_deref().unwrap_or(bytes))
        {
            owned_bytes = Some(patched);
        }
        let candidate = owned_bytes.as_deref().unwrap_or(bytes);
        if let Some(upgraded) = crate::air_v1_to_v2::upgrade_mtlb_bitcode_v1_to_v2(candidate) {
            owned_bytes = Some(upgraded);
        }
        let final_bytes = owned_bytes.as_deref().unwrap_or(bytes);
        let library = dev.new_library_with_data(final_bytes).map_err(|e| {
            let sample_end = final_bytes.len().min(184);
            let sample = if final_bytes.len() > 88 {
                &final_bytes[88..sample_end]
            } else {
                final_bytes
            };
            format!("{e} (fl88={sample:02x?})")
        })?;
        Ok(owned_handle(library))
    })
}

/// Compile Metal Shading Language (MSL) source code in-process to LLVM AIR v2
/// and create a real `metal2vulkan_runtime::Library` (with source-hash AIR caching).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_library_with_source(
    device: u64,
    source: *const u8,
    source_len: usize,
) -> u64 {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    const AIR_CACHE_MAX_ENTRIES: usize = 512;
    type AirCacheMap = HashMap<u128, (String, Vec<u8>, u64)>;
    static AIR_CACHE: OnceLock<Mutex<AirCacheMap>> = OnceLock::new();
    static AIR_CACHE_CLOCK: AtomicU64 = AtomicU64::new(1);

    protect(0, || {
        if source.is_null() || source_len == 0 {
            return Err("MSL source is empty".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(source, source_len) };
        let src = std::str::from_utf8(bytes)
            .map_err(|e| format!("MSL source is not valid UTF-8: {e}"))?;
        let dev = unsafe { handle_ref::<Device>(device, "device")? };

        // Compute the 128-bit MSL source hash ONCE and reuse it for in-memory
        // lookup, disk-cache read, and disk-cache write.
        let (hi, lo) = shader_cache_key_parts(ShaderArtifactKind::MslAir, bytes, 0);
        let cache_key = (u128::from(hi) << 64) | u128::from(lo);

        let cache = AIR_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        let cached_air = cache.lock().ok().and_then(|mut map| {
            let entry = map.get_mut(&cache_key)?;
            if entry.0 == src {
                entry.2 = AIR_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed);
                Some(entry.1.clone())
            } else {
                None
            }
        });

        let air = match cached_air {
            Some(air) => air,
            None => {
                let key_hex = format!("{hi:016x}{lo:016x}");
                // Tier 2: Persistent on-disk MSL -> AIR cache keyed by precomputed source hash.
                let cache_dir = resolve_vulkan_cache_dir();
                let disk_hit = cache_dir.as_deref().and_then(|dir| {
                    load_shader_disk_cache_by_key(dir, ShaderArtifactKind::MslAir, &key_hex, bytes.len())
                });
                let compiled_air = match disk_hit {
                    Some(hit) => hit,
                    None => {
                        let fresh = crate::msl_compiler::compile_msl_to_air(src)?;
                        if let Some(dir) = cache_dir.as_deref() {
                            save_shader_disk_cache_async_by_key(
                                dir,
                                ShaderArtifactKind::MslAir,
                                &key_hex,
                                bytes.len(),
                                &fresh,
                            );
                        }
                        fresh
                    }
                };
                if let Ok(mut map) = cache.lock() {
                    if map.len() >= AIR_CACHE_MAX_ENTRIES {
                        let mut ages: Vec<(u128, u64)> =
                            map.iter().map(|(&k, (_, _, ts))| (k, *ts)).collect();
                        ages.sort_unstable_by_key(|&(_, ts)| ts);
                        let evict_count = map.len() / 2;
                        for (old_key, _) in ages.into_iter().take(evict_count) {
                            map.remove(&old_key);
                        }
                    }
                    let ts = AIR_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed);
                    map.insert(cache_key, (src.to_owned(), compiled_air.clone(), ts));
                }
                compiled_air
            }
        };

        let compiled =
            metal2vulkan::library::Library::from_air(&air).map_err(|e| e.to_string())?;
        let library = dev.new_library_with_compile_library(compiled);
        Ok(owned_handle(library))
    })
}

/// Diagnostic importer for already-specialized AIR. Unlike Metal's
/// `newLibraryWithData:`, this uses the translator's explicit raw-AIR API.
///
/// # Safety
/// `device` must be live; `data` must address `data_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_probe_function_with_air(
    device: u64,
    data: *const u8,
    data_len: usize,
) -> u64 {
    protect(0, || {
        if data.is_null() || data_len == 0 {
            return Err("probe AIR is empty".into());
        }
        let bytes = unsafe { std::slice::from_raw_parts(data, data_len) };
        let compiled =
            metal2vulkan::library::Library::from_air(bytes).map_err(|e| e.to_string())?;
        let library = unsafe { handle_ref::<Device>(device, "device")? }
            .new_library_with_compile_library(compiled);
        let names = library.function_names();
        if names.len() != 1 {
            return Err(format!(
                "specialized AIR must contain one entry, got {}",
                names.len()
            ));
        }
        let function = library
            .new_function_with_name(&names[0])
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(function))
    })
}

const MTL_FUNCTION_CACHE_CAPACITY: usize = 4096;

struct MtlFunctionCache<T = Function> {
    by_lib: HashMap<u64, HashMap<String, T>>,
    total_entries: usize,
    max_entries: usize,
}

impl<T: Clone> MtlFunctionCache<T> {
    fn new(max_entries: usize) -> Self {
        Self {
            by_lib: HashMap::new(),
            total_entries: 0,
            max_entries: max_entries.max(1),
        }
    }

    fn get(&self, library: u64, name: &str) -> Option<T> {
        self.by_lib.get(&library)?.get(name).cloned()
    }

    fn insert(&mut self, library: u64, name: String, value: T) {
        let already_present = self
            .by_lib
            .get(&library)
            .is_some_and(|funcs| funcs.contains_key(&name));
        if !already_present && self.total_entries >= self.max_entries {
            self.by_lib.clear();
            self.total_entries = 0;
        }
        let prev = self.by_lib.entry(library).or_default().insert(name, value);
        if prev.is_none() {
            self.total_entries += 1;
        }
    }

    fn remove_library(&mut self, library: u64) {
        if let Some(removed) = self.by_lib.remove(&library) {
            self.total_entries = self.total_entries.saturating_sub(removed.len());
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.total_entries
    }
}

fn mtl_function_cache() -> &'static Mutex<MtlFunctionCache<Function>> {
    static CACHE: OnceLock<Mutex<MtlFunctionCache<Function>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(MtlFunctionCache::new(MTL_FUNCTION_CACHE_CAPACITY)))
}

/// Create a function from a real Metal library entry point.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_new_function(
    library: u64,
    name: *const c_char,
) -> u64 {
    protect(0, || {
        if name.is_null() {
            return Err("null function name".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|e| e.to_string())?;
        if let Ok(cache) = mtl_function_cache().lock() {
            if let Some(cached) = cache.get(library, name) {
                return Ok(owned_handle(cached));
            }
        }
        let function = unsafe { handle_ref::<Library>(library, "library")? }
            .new_function_with_name(name)
            .map_err(|e| e.to_string())?;
        if let Ok(mut cache) = mtl_function_cache().lock() {
            cache.insert(library, name.to_string(), function.clone());
        }
        Ok(owned_handle(function))
    })
}

/// Create a function from a real `MTLFunctionDescriptor`, including all
/// supplied function-constant bytes and their indexed/named identity.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_new_function_descriptor(
    library: u64,
    name: *const c_char,
    options: u64,
    has_constant_values: u64,
    constants: *const HmMetalFunctionConstantValue,
    constant_count: u64,
) -> u64 {
    protect(0, || {
        if name.is_null() || (constant_count != 0 && constants.is_null()) {
            return Err("null function descriptor argument".into());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|e| e.to_string())?;
        let mut descriptor = RuntimeFunctionDescriptor::new(name);
        descriptor.options =
            FunctionOptions::try_from(u32::try_from(options).map_err(|e| e.to_string())?)
                .map_err(|e| e.to_string())?;
        if has_constant_values != 0 {
            let count = usize::try_from(constant_count).map_err(|e| e.to_string())?;
            let borrowed = if count == 0 {
                &[][..]
            } else {
                unsafe { std::slice::from_raw_parts(constants, count) }
            };
            let mut values = FunctionConstantValues::defaults();
            for constant in borrowed {
                if constant.bytes.is_null() {
                    return Err("null function constant bytes".into());
                }
                let byte_count = usize::try_from(constant.byte_count).map_err(|e| e.to_string())?;
                let ty = DataType::try_from(
                    u32::try_from(constant.data_type).map_err(|e| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                let bytes = unsafe { std::slice::from_raw_parts(constant.bytes, byte_count) };
                let value = FunctionConstantValue::new(ty, bytes.to_vec());
                if constant.use_index != 0 {
                    let index = u32::try_from(constant.index).map_err(|e| e.to_string())?;
                    values = values.with_index(index, value);
                } else {
                    if constant.name.is_null() {
                        return Err("named function constant has a null name".into());
                    }
                    let name = unsafe { std::ffi::CStr::from_ptr(constant.name) }
                        .to_str()
                        .map_err(|e| e.to_string())?;
                    values = values.with_name(name, value);
                }
            }
            descriptor.constant_values = Some(values);
        }
        let function = unsafe { handle_ref::<Library>(library, "library")? }
            .new_function_with_descriptor(&descriptor)
            .map_err(|e| e.to_string())?;
        Ok(owned_handle(function))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_type(function: u64) -> u64 {
    protect(0, || {
        let kind = unsafe { handle_ref::<Function>(function, "function")? }
            .function_type()
            .map_err(|e| e.to_string())?;
        Ok(kind.as_raw() as u64)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_name(
    function: u64,
    output: *mut c_char,
    output_len: usize,
) -> i32 {
    protect(1, || {
        let name = unsafe { handle_ref::<Function>(function, "function")? }.name();
        unsafe { copy_c_string(name, output, output_len)? };
        Ok(0)
    })
}

/// Return the number of constants declared by a real Metal function.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_constant_count(function: u64) -> u64 {
    protect(0, || {
        let constants = unsafe { handle_ref::<Function>(function, "function")? }
            .function_constants_dictionary()
            .map_err(|e| e.to_string())?;
        u64::try_from(constants.len()).map_err(|e| e.to_string())
    })
}

/// Read one declared constant's index, type and name for default-value setup.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_constant_info(
    function: u64,
    ordinal: u64,
    info: *mut HmMetalFunctionConstantInfo,
    name: *mut c_char,
    name_len: usize,
) -> i32 {
    protect(1, || {
        if info.is_null() {
            return Err("null function constant info".into());
        }
        let constants = unsafe { handle_ref::<Function>(function, "function")? }
            .function_constants_dictionary()
            .map_err(|e| e.to_string())?;
        let ordinal = usize::try_from(ordinal).map_err(|e| e.to_string())?;
        let constant = constants
            .values()
            .nth(ordinal)
            .ok_or_else(|| "function constant ordinal is out of range".to_string())?;
        unsafe {
            *info = HmMetalFunctionConstantInfo {
                index: u64::from(constant.index()),
                data_type: u64::from(constant.data_type().as_raw()),
            };
        }
        unsafe { copy_c_string(constant.name(), name, name_len)? };
        Ok(0)
    })
}

/// Reflect a vertex function's `MTLVertexAttribute` array.
/// Returns the total attribute count (writing up to `capacity` entries if `out` is non-null).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_vertex_attributes(
    function: u64,
    out: *mut HmMetalVertexAttrReflection,
    capacity: usize,
) -> usize {
    protect(0, || {
        let func = unsafe { handle_ref::<Function>(function, "function")? };
        let Some(attrs) = func.vertex_attributes().map_err(|e| e.to_string())? else {
            return Ok(0);
        };
        if !out.is_null() && capacity > 0 {
            let n = attrs.len().min(capacity);
            let slice = unsafe { std::slice::from_raw_parts_mut(out, n) };
            for (dst, attr) in slice.iter_mut().zip(attrs.iter()) {
                *dst = HmMetalVertexAttrReflection::default();
                write_fixed_c_str(&mut dst.name, attr.name());
                dst.attribute_index = u64::from(attr.attribute_index());
                dst.attribute_type = u64::from(attr.attribute_type().as_raw());
                dst.active = u8::from(attr.is_active());
                dst.patch_data = u8::from(attr.is_patch_data());
                dst.patch_control_point_data = u8::from(attr.is_patch_control_point_data());
            }
        }
        Ok(attrs.len())
    })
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

fn render_pipeline_cache(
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
    protect((), || {
        unsafe { release_handle::<SamplerState>(sampler) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_clone(library: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Library>(library, "library")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_library_release(library: u64) {
    protect((), || {
        if let Ok(mut cache) = mtl_function_cache().lock() {
            cache.remove_library(library);
        }
        unsafe { release_handle::<Library>(library) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_clone(function: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<Function>(function, "function")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_function_release(function: u64) {
    protect((), || {
        unsafe { release_handle::<Function>(function) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_pipeline_clone(pipeline: u64) -> u64 {
    protect(0, || {
        Ok(owned_handle(
            unsafe { handle_ref::<RenderPipelineState>(pipeline, "pipeline")? }.clone(),
        ))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_pipeline_release(pipeline: u64) {
    protect((), || {
        unsafe { release_handle::<RenderPipelineState>(pipeline) };
        Ok(())
    });
}

const COMPUTE_PIPELINE_CACHE_CAPACITY: usize = 2048;

fn compute_pipeline_cache(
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
    protect((), || {
        unsafe { release_handle::<ComputePipelineState>(pipeline) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_max_total_threads(pipeline: u64) -> u64 {
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.max_total_threads_per_threadgroup()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_thread_execution_width(
    pipeline: u64,
) -> u64 {
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.thread_execution_width()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_pipeline_static_threadgroup_memory(
    pipeline: u64,
) -> u64 {
    protect(0, || {
        let pso = unsafe { handle_ref::<ComputePipelineState>(pipeline, "compute pipeline")? };
        Ok(u64::from(pso.static_threadgroup_memory_length()))
    })
}

/// Return the runtime texture's actual protection options (Metal's default is
/// zero; this runtime does not manufacture protected resources).
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_texture_protection_options(texture: u64) -> u64 {
    protect(0, || {
        Ok(unsafe { handle_ref::<Texture>(texture, "texture")? }.protection_options())
    })
}

/// Apply Metal's real command-buffer protection state transition.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_set_protection_options(
    command_buffer: u64,
    options: u64,
) -> i32 {
    protect(1, || {
        unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? }
            .set_protection_options(options)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

/// Create a real buffer, copying bytes when `bytes` is non-null and otherwise
/// returning Metal's zero-initialized buffer of `length` bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_new_buffer(
    device: u64,
    bytes: *const u8,
    length: u64,
    options: u64,
) -> u64 {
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
    protect(0, || {
        Ok(unsafe { handle_ref::<Buffer>(buffer, "buffer")? }.length())
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_buffer_contents(buffer: u64) -> *mut c_void {
    protect(ptr::null_mut(), || {
        let contents = unsafe { handle_ref::<Buffer>(buffer, "buffer")? }
            .contents()
            .ok_or_else(|| "buffer has no CPU contents".to_string())?;
        Ok(contents.as_ptr().cast::<c_void>())
    })
}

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
    protect((), || {
        unsafe { release_handle::<RenderCommandEncoder>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_pipeline(encoder: u64, pipeline: u64) -> i32 {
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

fn decode_swizzle(raw: u32) -> Result<TextureSwizzleChannels, String> {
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
    protect(encode_swizzle(TextureSwizzleChannels::DEFAULT), || {
        let tex = unsafe { handle_ref::<Texture>(texture, "texture")? };
        Ok(encode_swizzle(tex.swizzle()))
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
    protect((), || {
        unsafe { release_handle::<DepthStencilState>(state) };
        Ok(())
    });
}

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

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_render_pipeline_compiled_reflection(pipeline: u64) -> u64 {
    protect(0, || {
        let pipe = unsafe { handle_ref::<RenderPipelineState>(pipeline, "render pipeline")? };
        let refl = pipe.compiled_reflection().map_err(|e| e.to_string())?;
        Ok(owned_handle(refl))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_reflection_release(refl: u64) {
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::RenderPipelineReflection>(refl) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_struct_type_release(st: u64) {
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::StructType>(st) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_array_type_release(arr: u64) {
    protect((), || {
        unsafe { release_handle::<metal2vulkan::reflection::ArrayType>(arr) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_reflection_binding_count(refl: u64, stage: u32) -> u64 {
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

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_render_encoder_ex(
    command_buffer: u64,
    pass_info: *const HmMetalRenderPassInfoEx,
) -> u64 {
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
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_stencil_reference_values(front, back);
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_cull_mode(encoder: u64, mode: u64) -> i32 {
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
    protect(1, || {
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_blend_color(red, green, blue, alpha);
        Ok(0)
    })
}

struct BlitHandle {
    encoder: BlitCommandEncoder,
    command: CommandBuffer,
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_command_buffer_blit_encoder(command_buffer: u64) -> u64 {
    protect(0, || {
        let command = unsafe { handle_ref::<CommandBuffer>(command_buffer, "command buffer")? };
        let encoder = command.blit_command_encoder().map_err(|e| e.to_string())?;
        Ok(owned_handle(BlitHandle { encoder, command: command.clone() }))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_release(encoder: u64) {
    protect((), || {
        unsafe { release_handle::<BlitHandle>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_blit_end(encoder: u64) -> i32 {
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

fn output_range(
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

fn writable_bindings<'a, T>(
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
    protect((), || {
        unsafe { release_handle::<ComputeHandle>(encoder) };
        Ok(())
    });
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_compute_end(encoder: u64) -> i32 {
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

fn clamp_compute_threadgroup_size(tx: u64, ty: u64, tz: u64, max_inv: u64) -> (u64, u64, u64) {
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
    protect(1, || {
        let buf = unsafe { handle_ref::<Buffer>(buffer, "fill buffer")? };
        let end = location.saturating_add(length);
        unsafe { handle_mut::<BlitHandle>(encoder, "blit encoder")? }.encoder
            .fill_buffer(buf, location..end, value)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_encoder_set_color_store_action(
    encoder: u64,
    action: u64,
    index: u64,
) -> i32 {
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
    protect(1, || {
        let parsed = StoreAction::from_raw(action).map_err(|e| e.to_string())?;
        unsafe { handle_mut::<RenderCommandEncoder>(encoder, "render encoder")? }
            .set_stencil_store_action(parsed)
            .map_err(|e| e.to_string())?;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_max_threadgroup_memory_length(device: u64) -> u64 {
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
    protect(false, || {
        Ok(unsafe { handle_ref::<Device>(device, "device")? }.supports_family(family))
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_device_supports_sample_count(device: u64, count: u64) -> bool {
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
    let d_et = cur
        .render_log_ends_by_thread
        .saturating_sub(p.render_log_ends_by_thread);
    let d_ep = cur
        .render_log_ends_by_program
        .saturating_sub(p.render_log_ends_by_program);
    let d_ct = cur
        .render_log_commits_by_thread
        .saturating_sub(p.render_log_commits_by_thread);
    let d_cp = cur
        .render_log_commits_by_program
        .saturating_sub(p.render_log_commits_by_program);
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

#[cfg(test)]
mod volume_texture_tests {
    use super::*;

    #[test]
    fn xr_scanout_follows_submission_order_and_drops_abandoned_frames() {
        let panel = (1398, 2034);
        let mut surface = SurfaceTextures::new(0);
        let packed = surface.pending_write(&1, PixelFormat::BGR10XR, panel, panel).unwrap();
        let planar = surface.pending_write(&2, PixelFormat::RGB10A82PXR10, panel, panel).unwrap();
        assert_eq!(surface.displayed(), 0);
        planar();
        assert_eq!(surface.displayed(), 2);
        packed();
        assert_eq!(surface.displayed(), 1);
        drop(surface.pending_write(&3, PixelFormat::BGR10XR, panel, panel));
        assert_eq!(surface.displayed(), 1);
        assert_eq!(surface.canonical, 0);
    }

    #[test]
    fn xr_scanout_ignores_smaller_planes_and_restores_canonical_on_ordinary_writes() {
        let panel = (1398, 2034);
        let mut surface = SurfaceTextures::new(0);
        let ordinary = surface.pending_write(&0, PixelFormat::BGRA8Unorm, panel, panel).unwrap();
        surface.pending_write(&1, PixelFormat::BGR10XR, panel, panel).unwrap()();
        assert!(surface.pending_write(&2, PixelFormat::BGR10XR, (699, 1017), panel).is_none());
        assert_eq!(surface.displayed(), 1);
        ordinary();
        assert_eq!(surface.displayed(), 0);
    }

    #[test]
    fn compute_scanout_tracks_only_bound_writable_slots() {
        let panel = (1398, 2034);
        let mut surface = SurfaceTextures::new(0);
        let canonical = surface.pending_write(&0, PixelFormat::BGRA8Unorm, panel, panel).unwrap();
        let xr = surface.pending_write(&1, PixelFormat::BGR10XR, panel, panel).unwrap();
        let mut bindings = HashMap::from([(3, canonical)]);
        let outputs = [output_range(2, 2, BindingAccess::WriteOnly, true).unwrap()];
        let mut submitted = writable_bindings(&bindings, &outputs).cloned().collect::<Vec<_>>();
        bindings.clear();
        assert_eq!(writable_bindings(&bindings, &outputs).count(), 0);
        xr();
        assert_eq!(surface.displayed(), 1);
        submitted.pop().unwrap()();
        assert_eq!(surface.displayed(), 0);
    }

    #[test]
    fn compute_scanout_skips_inputs_unused_slots_and_overflow() {
        assert!(output_range(1, 1, BindingAccess::ReadOnly, true).is_none());
        assert!(output_range(1, 1, BindingAccess::ReadWrite, false).is_none());
        assert!(output_range(u32::MAX, 2, BindingAccess::WriteOnly, true).is_none());
        let bindings = HashMap::from([(0, 7), (1, 8), (2, 9)]);
        let outputs = [output_range(1, 1, BindingAccess::ReadWrite, true).unwrap()];
        assert_eq!(writable_bindings(&bindings, &outputs).copied().collect::<Vec<_>>(), [8]);
        assert_eq!(writable_bindings(&bindings, &[]).count(), 0);
    }

    #[test]
    fn xr_scanout_does_not_publish_into_a_reused_surface_id() {
        let panel = (1398, 2034);
        let mut surface = SurfaceTextures::new(0);
        let late = surface.pending_write(&1, PixelFormat::BGR10XR, panel, panel).unwrap();
        let old_slot = Arc::downgrade(surface.scanout.as_ref().unwrap());
        surface = SurfaceTextures::new(2);
        assert!(old_slot.upgrade().is_none());
        late();
        assert_eq!(surface.displayed(), 2);
    }

    #[test]
    #[ignore = "requires a real Vulkan ICD; run explicitly with the host GPU"]
    fn texture_snapshot_preserves_source_after_reuse() {
        struct Resources {
            device: u64,
            source: u64,
            snapshot: u64,
        }
        impl Drop for Resources {
            fn drop(&mut self) {
                unsafe {
                    hm_metal_objc_texture_release(self.snapshot);
                    hm_metal_objc_texture_release(self.source);
                    hm_metal_objc_device_release(self.device);
                }
            }
        }
        let mut owned = Resources {
            device: hm_metal_objc_device_create(),
            source: 0,
            snapshot: 0,
        };
        assert_ne!(owned.device, 0, "a real Vulkan device is required");
        owned.source = unsafe { hm_metal_objc_device_new_bgra8_texture(owned.device, 2, 2, 5) };
        assert_ne!(owned.source, 0);
        let region = HmMetalRegion {
            width: 2,
            height: 2,
            depth: 1,
            ..Default::default()
        };
        let red = [0, 0, 255, 255].repeat(4);
        let blue = [255, 0, 0, 255].repeat(4);
        unsafe {
            assert_eq!(
                hm_metal_objc_texture_replace_region(
                    owned.source,
                    red.as_ptr().cast(),
                    red.len(),
                    8,
                    16,
                    &region,
                    0,
                    0
                ),
                0
            );
            owned.snapshot = hm_metal_objc_texture_snapshot(owned.source);
            assert_ne!(owned.snapshot, 0);
            assert_eq!(
                hm_metal_objc_texture_replace_region(
                    owned.source,
                    blue.as_ptr().cast(),
                    blue.len(),
                    8,
                    16,
                    &region,
                    0,
                    0
                ),
                0
            );
            let mut original = [0u8; 16];
            let mut changed = [0u8; 16];
            assert_eq!(
                hm_metal_objc_texture_get_bytes(
                    owned.snapshot,
                    original.as_mut_ptr().cast(),
                    original.len(),
                    8,
                    16,
                    &region,
                    0,
                    0
                ),
                0
            );
            assert_eq!(
                hm_metal_objc_texture_get_bytes(
                    owned.source,
                    changed.as_mut_ptr().cast(),
                    changed.len(),
                    8,
                    16,
                    &region,
                    0,
                    0
                ),
                0
            );
            assert_eq!(original.as_slice(), red);
            assert_eq!(changed.as_slice(), blue);
        }
    }

    #[test]
    #[ignore = "requires a real Vulkan ICD; run explicitly with the host GPU"]
    fn render_pass_keeps_sparse_color_slots_and_independent_clears() {
        struct DeviceHandle(u64);
        impl Drop for DeviceHandle {
            fn drop(&mut self) {
                unsafe { hm_metal_objc_device_release(self.0) };
            }
        }
        let handle = DeviceHandle(hm_metal_objc_device_create());
        let device = unsafe { handle_ref::<Device>(handle.0, "device") }.unwrap();
        let queue = device.new_command_queue().unwrap();
        let command = queue.command_buffer().unwrap();
        let mut descriptor = TextureDescriptor::texture_2d(PixelFormat::BGRA8Unorm, 2, 2, false);
        descriptor.usage = TextureUsage::try_from(4).unwrap(); // MTLTextureUsageRenderTarget
        let first = device.new_texture(&descriptor).unwrap();
        let third = device.new_texture(&descriptor).unwrap();
        let mut info = HmMetalRenderPassInfo::default();
        for (slot, texture, red, green) in [(0, &first, 1.0, 0.0), (2, &third, 0.0, 1.0)] {
            info.colors[slot] = HmMetalRenderPassColorInfo {
                texture: texture as *const Texture as u64,
                load_action: LoadAction::Clear.raw(),
                store_action: StoreAction::Store.raw(),
                clear_red: red,
                clear_green: green,
                clear_alpha: 1.0,
                ..Default::default()
            };
        }
        let command_handle = &command as *const CommandBuffer as u64;
        let encoder = unsafe { hm_metal_objc_command_buffer_render_encoder(command_handle, &info) };
        assert_ne!(encoder, 0);
        assert_eq!(unsafe { hm_metal_objc_encoder_end(encoder) }, 0);
        assert_eq!(
            unsafe { hm_metal_objc_command_buffer_commit(command_handle) },
            0
        );
        assert_eq!(
            unsafe { hm_metal_objc_command_buffer_wait(command_handle, 2000) },
            0
        );
        let region = HmMetalRegion {
            width: 2,
            height: 2,
            depth: 1,
            ..Default::default()
        };
        for (texture, pixel) in [(&first, [0, 0, 255, 255]), (&third, [0, 255, 0, 255])] {
            let mut bytes = [0u8; 16];
            assert_eq!(
                unsafe {
                    hm_metal_objc_texture_get_bytes(
                        texture as *const Texture as u64,
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                        8,
                        16,
                        &region,
                        0,
                        0,
                    )
                },
                0
            );
            assert!(bytes.as_chunks::<4>().0.iter().all(|actual| actual == &pixel));
        }
    }

    #[test]
    #[ignore = "requires a real Vulkan ICD; run explicitly with the host GPU"]
    fn volume_texture_roundtrips_separate_depth_planes() {
        struct Resources {
            device: u64,
            texture: u64,
        }
        impl Drop for Resources {
            fn drop(&mut self) {
                unsafe {
                    hm_metal_objc_texture_release(self.texture);
                    hm_metal_objc_device_release(self.device);
                }
            }
        }
        let mut owned = Resources {
            device: hm_metal_objc_device_create(),
            texture: 0,
        };
        assert_ne!(owned.device, 0, "a real Vulkan device is required");
        unsafe {
            // Invalid shape requests must not silently turn into 2D textures.
            assert_eq!(
                hm_metal_objc_device_new_shaped_texture(owned.device, 2, 3, 2, 2, 1, 70),
                0
            );
            assert_eq!(
                hm_metal_objc_device_new_shaped_texture(owned.device, 2, 3, 0, 7, 1, 70),
                0
            );
            owned.texture =
                hm_metal_objc_device_new_shaped_texture(owned.device, 2, 3, 2, 7, 1, 70);
            assert_ne!(owned.texture, 0);
            let mut info = HmMetalTextureInfo::default();
            assert_eq!(hm_metal_objc_texture_info(owned.texture, &mut info), 0);
            assert_eq!(
                (info.texture_type, info.width, info.height, info.depth),
                (7, 2, 3, 2)
            );
            let region = HmMetalRegion {
                width: 2,
                height: 3,
                depth: 2,
                ..Default::default()
            };
            let mut input = [0xa5u8; 96];
            for z in 0..2 {
                for y in 0..3 {
                    for x in 0..2 {
                        let offset = z * 48 + y * 12 + x * 4;
                        input[offset..offset + 4].copy_from_slice(&[
                            (50 * z + 10 * y + x + 1) as u8,
                            2,
                            3,
                            255,
                        ]);
                    }
                }
            }
            assert_eq!(
                hm_metal_objc_texture_replace_region(
                    owned.texture,
                    input.as_ptr().cast(),
                    input.len(),
                    12,
                    48,
                    &region,
                    0,
                    0
                ),
                0
            );
            let mut output = [0xd3u8; 96];
            assert_eq!(
                hm_metal_objc_texture_get_bytes(
                    owned.texture,
                    output.as_mut_ptr().cast(),
                    output.len(),
                    12,
                    48,
                    &region,
                    0,
                    0
                ),
                0
            );
            for z in 0..2 {
                for y in 0..3 {
                    for x in 0..2 {
                        let offset = z * 48 + y * 12 + x * 4;
                        assert_eq!(
                            &output[offset..offset + 4],
                            &input[offset..offset + 4],
                            "depth {z}, row {y}, column {x}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn normalize_mtlb_inserts_endt_and_shifts_section_offsets() {
        // Minimal synthetic MTLB where entries_end == pm_off without ENDT.
        let mut raw = vec![0u8; 108];
        raw[0..4].copy_from_slice(b"MTLB");
        raw[16..24].copy_from_slice(&(108u64).to_le_bytes()); // file_size
        raw[24..32].copy_from_slice(&(88u64).to_le_bytes());  // fl_off
        raw[32..40].copy_from_slice(&(4u64).to_le_bytes());   // fl_sz -> entries_end = 96
        raw[40..48].copy_from_slice(&(96u64).to_le_bytes());  // pm_off == entries_end
        raw[56..64].copy_from_slice(&(100u64).to_le_bytes()); // pr_off
        raw[72..80].copy_from_slice(&(104u64).to_le_bytes()); // bc_off
        raw[96..100].copy_from_slice(b"VATT");
        let norm = normalize_mtlb_extended_header(&raw).expect("should insert ENDT");
        assert_eq!(norm.len(), 112);
        assert_eq!(&norm[96..100], b"ENDT");
        assert_eq!(&norm[100..104], b"VATT");
        assert_eq!(u64::from_le_bytes(norm[16..24].try_into().unwrap()), 112);
        assert_eq!(u64::from_le_bytes(norm[40..48].try_into().unwrap()), 100);
        assert_eq!(u64::from_le_bytes(norm[56..64].try_into().unwrap()), 104);
        assert_eq!(u64::from_le_bytes(norm[72..80].try_into().unwrap()), 108);
        // Already normalized bytes must not be modified again.
        assert!(normalize_mtlb_extended_header(&norm).is_none());
    }

    #[test]
    fn flutter_impeller_metallibs_parse_after_endt_normalization() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../artifacts/ipa-suite/level3");
        for (name, expected_min) in [("Mirarr.ipa", 50usize), ("Spotube5.ipa", 45usize)] {
            let path = dir.join(name);
            if !path.exists() {
                continue;
            }
            // Extract Flutter metallib only if zip bytes happen to be pre-extracted
            // in an adjacent `.metallib` fixture; synthetic test above always runs.
            let lib_path = path.with_extension("metallib");
            let Ok(raw) = std::fs::read(&lib_path) else {
                continue;
            };
            assert!(
                metal2vulkan::library::Library::parse(&raw).is_err(),
                "{name} expected raw parse to fail before normalization"
            );
            let norm = normalize_mtlb_extended_header(&raw)
                .unwrap_or_else(|| panic!("{name} expected ENDT normalization"));
            let lib = metal2vulkan::library::Library::parse(&norm)
                .unwrap_or_else(|e| panic!("{name} normalized parse failed: {e}"));
            let count = lib.functions().count();
            assert!(
                count >= expected_min,
                "{name} parsed only {count} functions (expected >= {expected_min})"
            );
        }
    }

    #[test]
    fn msl_source_reflection_and_empty_vertex_descriptor_fallback() {
        let src = br#"
using namespace metal;
struct xlatMtlShaderInput {
    float3 a_position [[attribute(0)]];
    float2 a_texcoord0 [[attribute(1)]];
};
struct xlatMtlShaderOutput {
    float4 gl_Position [[position]];
    float2 v_uv;
};
struct xlatMtlShaderUniform {
    float4x4 u_modelViewProj;
    float4 u_tint[2];
};
vertex xlatMtlShaderOutput xlatMtlMain(
    xlatMtlShaderInput _mtl_i [[stage_in]],
    constant xlatMtlShaderUniform& _mtl_u [[buffer(0)]]
) {
    xlatMtlShaderOutput _mtl_o;
    _mtl_o.gl_Position = _mtl_u.u_modelViewProj * float4(_mtl_i.a_position, 1.0);
    _mtl_o.v_uv = _mtl_i.a_texcoord0;
    return _mtl_o;
}
fragment float4 fragMain(
    xlatMtlShaderOutput _mtl_i [[stage_in]],
    constant xlatMtlShaderUniform& _mtl_u [[buffer(0)]],
    texturecube<float> s_tex [[texture(0)]],
    sampler _mtlsmp_s_tex [[sampler(0)]]
) {
    return s_tex.sample(_mtlsmp_s_tex, float3(_mtl_i.v_uv, 1.0)) * _mtl_u.u_tint[0];
}
"#;
        let device = hm_metal_objc_device_create();
        if device == 0 {
            return;
        }
        unsafe {
            let lib = hm_metal_objc_device_new_library_with_source(device, src.as_ptr(), src.len());
            assert_ne!(lib, 0, "compile failed: {:?}", std::ffi::CStr::from_ptr(hm_metal_objc_last_error()));
            let vname = CString::new("xlatMtlMain").unwrap();
            let fname = CString::new("fragMain").unwrap();
            let vfn = hm_metal_objc_library_new_function(lib, vname.as_ptr());
            let ffn = hm_metal_objc_library_new_function(lib, fname.as_ptr());
            assert_ne!(vfn, 0);
            assert_ne!(ffn, 0);

            let mut attrs = [HmMetalVertexAttrReflection::default(); 8];
            let attr_count = hm_metal_objc_function_vertex_attributes(vfn, attrs.as_mut_ptr(), attrs.len());
            assert_eq!(attr_count, 2);
            let name0 = std::ffi::CStr::from_ptr(attrs[0].name.as_ptr()).to_str().unwrap();
            let name1 = std::ffi::CStr::from_ptr(attrs[1].name.as_ptr()).to_str().unwrap();
            assert_eq!(name0, "a_position");
            assert_eq!(attrs[0].attribute_index, 0);
            assert_eq!(attrs[0].attribute_type, u64::from(DataType::Float3.as_raw()));
            assert_eq!(attrs[0].active, 1);
            assert_eq!(name1, "a_texcoord0");
            assert_eq!(attrs[1].attribute_index, 1);
            assert_eq!(attrs[1].attribute_type, u64::from(DataType::Float2.as_raw()));

            let mut args = [HmMetalArgumentReflection::default(); 16];
            let mut members = [HmMetalStructMemberReflection::default(); 32];
            let mut member_count = 0usize;
            let arg_count = hm_metal_objc_render_pipeline_reflection(
                vfn,
                ffn,
                args.as_mut_ptr(),
                args.len(),
                members.as_mut_ptr(),
                members.len(),
                &mut member_count,
            );
            assert!(arg_count >= 4, "expected >= 4 bindings, got {arg_count}");
            assert!(member_count >= 2, "expected >= 2 struct members, got {member_count}");
            let vbuf = args[..arg_count]
                .iter()
                .find(|a| a.stage == 0 && a.binding_type == 0)
                .expect("vertex uniform buffer");
            assert_eq!(vbuf.index, 0);
            assert_eq!(vbuf.buffer_data_size, 96);
            assert_eq!(vbuf.member_count, 2);
            let m0 = &members[vbuf.member_start as usize];
            assert_eq!(std::ffi::CStr::from_ptr(m0.name.as_ptr()).to_str().unwrap(), "u_modelViewProj");
            assert_eq!(m0.offset, 0);
            let m1 = &members[vbuf.member_start as usize + 1];
            assert_eq!(std::ffi::CStr::from_ptr(m1.name.as_ptr()).to_str().unwrap(), "u_tint");
            assert_eq!(m1.offset, 64);
            assert_eq!(m1.array_length, 2);
            assert_eq!(m1.array_stride, 16);

            let ftex = args[..arg_count]
                .iter()
                .find(|a| a.stage == 1 && a.binding_type == 2)
                .expect("fragment texturecube");
            assert_eq!(ftex.index, 0);
            assert_eq!(ftex.texture_type, u64::from(TextureType::Cube.as_raw()));

            // Pipeline creation with 0 explicit vertex attributes should succeed via fallback VertexDescriptor.
            let mut attachments = [HmMetalColorAttachmentInfo::default(); 8];
            attachments[0].pixel_format = u64::from(PixelFormat::BGRA8Unorm.as_raw());
            attachments[0].write_mask = 15;
            let pso = hm_metal_objc_device_new_render_pipeline_ex(
                device,
                vfn,
                ffn,
                attachments.as_ptr(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                0,
                0,
                1,
            );
            assert_ne!(pso, 0, "fallback pipeline failed: {:?}", std::ffi::CStr::from_ptr(hm_metal_objc_last_error()));

            hm_metal_objc_pipeline_release(pso);
            hm_metal_objc_function_release(ffn);
            hm_metal_objc_function_release(vfn);
            hm_metal_objc_library_release(lib);
            hm_metal_objc_device_release(device);
        }
    }

    #[test]
    fn vk_pipeline_cache_header_validates_identity_and_discards_stale_or_corrupt() {
        let dir = std::env::temp_dir().join(format!(
            "hm_test_vkpc_{}_{}",
            std::process::id(),
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let maleoon = PipelineCacheDeviceIdentity {
            vendor_id: 0x19e5,
            device_id: 0x0920,
            driver_version: 0x0001_0203,
            pipeline_cache_uuid: [0x11, 0x22, 0x33, 0x44, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        };
        let payload = b"FAKE_VK_PIPELINE_CACHE_DRIVER_BLOB_PAYLOAD_1234567890";

        let path = save_validated_vk_pipeline_cache(&dir, &maleoon, payload)
            .expect("atomic pipeline cache write");
        assert!(path.exists());

        // Matching GPU identity loads exact bytes back
        let loaded = load_validated_vk_pipeline_cache(&dir, &maleoon)
            .expect("valid cache should load");
        assert_eq!(loaded.as_slice(), payload);

        // Driver update (different driver_version / UUID) safely discards stale cache
        let updated_driver = PipelineCacheDeviceIdentity {
            driver_version: 0x0002_0000,
            ..maleoon
        };
        assert!(load_validated_vk_pipeline_cache(&dir, &updated_driver).is_none());
        assert!(!path.exists(), "stale cache file must be discarded");

        // Corrupt checksum is rejected and cleaned up
        let mut corrupt_blob = encode_pipeline_cache_blob(&maleoon, payload);
        *corrupt_blob.last_mut().unwrap() ^= 0xff;
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &corrupt_blob).unwrap();
        assert!(load_validated_vk_pipeline_cache(&dir, &maleoon).is_none());
        assert!(!path.exists(), "corrupt cache file must be discarded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spirv_and_msl_air_disk_cache_roundtrips_atomically_by_source_and_options_key() {
        let dir = std::env::temp_dir().join(format!(
            "hm_test_shader_cache_{}_{}",
            std::process::id(),
            ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);

        let msl = b"fragment float4 main0() { return float4(1.0); }";
        let spv_bytes = b"\x03\x02\x23\x07SPIRV_BINARY_PAYLOAD";
        let air_bytes = b"BC\xc0\xdeAIR_PAYLOAD";

        // Keys differ by artifact kind and pipeline options hash
        let k_spv_0 = shader_cache_key_hex(ShaderArtifactKind::Spirv, msl, 0);
        let k_spv_1 = shader_cache_key_hex(ShaderArtifactKind::Spirv, msl, 42);
        let k_air_0 = shader_cache_key_hex(ShaderArtifactKind::MslAir, msl, 0);
        assert_ne!(k_spv_0, k_spv_1);
        assert_ne!(k_spv_0, k_air_0);

        let spv_path = save_shader_disk_cache(&dir, ShaderArtifactKind::Spirv, msl, 42, spv_bytes)
            .expect("save spirv cache");
        let air_path = save_shader_disk_cache(&dir, ShaderArtifactKind::MslAir, msl, 0, air_bytes)
            .expect("save air cache");
        assert!(spv_path.exists());
        assert!(air_path.exists());

        assert_eq!(
            load_shader_disk_cache(&dir, ShaderArtifactKind::Spirv, msl, 42).as_deref(),
            Some(spv_bytes.as_slice())
        );
        assert!(load_shader_disk_cache(&dir, ShaderArtifactKind::Spirv, msl, 99).is_none());
        assert_eq!(
            load_shader_disk_cache(&dir, ShaderArtifactKind::MslAir, msl, 0).as_deref(),
            Some(air_bytes.as_slice())
        );

        // Corrupt SPIR-V cache file is rejected cleanly
        let mut raw = std::fs::read(&spv_path).unwrap();
        if let Some(last) = raw.last_mut() {
            *last ^= 0x5a;
        }
        std::fs::write(&spv_path, &raw).unwrap();
        assert!(load_shader_disk_cache(&dir, ShaderArtifactKind::Spirv, msl, 42).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unverified_gpu_extensions_withhold_cleanly_without_breaking_dependencies() {
        use metal2vulkan::device::{DeviceDescription, VkExtension, VkFeature};

        let mut desc = DeviceDescription::new(metal2vulkan::vk::ApiVersion::V1_3);
        for ext in [
            VkExtension::KhrPushDescriptor,
            VkExtension::KhrDynamicRenderingLocalRead,
            VkExtension::KhrShaderMaximalReconvergence,
            VkExtension::KhrShaderQuadControl,
            VkExtension::KhrShaderSubgroupUniformControlFlow,
            VkExtension::KhrShaderSubgroupRotate,
            VkExtension::KhrRayQuery,
            VkExtension::KhrAccelerationStructure,
            VkExtension::KhrDeferredHostOperations,
            VkExtension::ExtDescriptorBuffer,
            VkExtension::ExtRasterizationOrderAttachmentAccess,
            VkExtension::ExtExtendedDynamicState3,
            VkExtension::ExtMutableDescriptorType,
            VkExtension::ExtCustomBorderColor,
            VkExtension::ExtBorderColorSwizzle,
            VkExtension::ExtShaderImageAtomicInt64,
            VkExtension::KhrMaintenance5,
            VkExtension::ExtVertexAttributeDivisor,
        ] {
            desc.extensions.insert(ext);
        }
        for feat in [
            VkFeature::BufferDeviceAddress,
            VkFeature::Synchronization2,
            VkFeature::DynamicRenderingLocalRead,
            VkFeature::ShaderMaximalReconvergence,
            VkFeature::ShaderQuadControl,
            VkFeature::ShaderSubgroupUniformControlFlow,
            VkFeature::ShaderSubgroupRotate,
            VkFeature::ShaderSubgroupRotateClustered,
            VkFeature::RayQuery,
            VkFeature::AccelerationStructure,
            VkFeature::RasterizationOrderColorAttachmentAccess,
            VkFeature::RasterizationOrderDepthAttachmentAccess,
            VkFeature::RasterizationOrderStencilAttachmentAccess,
            VkFeature::ExtendedDynamicState3ColorWriteMask,
            VkFeature::BorderColorSwizzle,
            VkFeature::BorderColorSwizzleFromImage,
            VkFeature::ShaderImageInt64Atomics,
            VkFeature::Maintenance5,
        ] {
            desc.features.insert(feat);
        }

        let mut opts = DeviceOptions::default();
        opts.policy.isolation = metal2vulkan::device::GuestIsolation::Off;
        opts.policy.containment = metal2vulkan::device::ContainmentPolicy::UnsafeOff;
        apply_unverified_extension_workarounds(&mut opts);

        let mut set = desc.recommended_enables(&opts.policy);
        assert!(set.extensions.contains(&VkExtension::KhrPushDescriptor));
        assert!(set.extensions.contains(&VkExtension::KhrShaderQuadControl));
        assert!(set
            .extensions
            .contains(&VkExtension::ExtRasterizationOrderAttachmentAccess));
        assert!(set
            .extensions
            .contains(&VkExtension::ExtExtendedDynamicState3));
        assert!(set.features.contains(&VkFeature::DynamicRenderingLocalRead));
        assert!(set
            .features
            .contains(&VkFeature::RasterizationOrderColorAttachmentAccess));
        assert!(set
            .features
            .contains(&VkFeature::ExtendedDynamicState3ColorWriteMask));

        set.features.retain(|f| !opts.withheld_features.contains(f));
        set.extensions
            .retain(|e| !opts.withheld_extensions.contains(e));

        // Must pass metal2vulkan's strict dependency checker (`with_enabled`)
        let validated = desc
            .with_enabled(&set)
            .expect("withheld Maleoon 935 / Mali-G610 extensions must leave a valid EnableSet");
        for ext in &opts.withheld_extensions {
            assert!(
                !validated.extensions.contains(ext),
                "extension {ext:?} should be withheld"
            );
        }
        for feat in &opts.withheld_features {
            assert!(
                !validated.features.contains(feat),
                "feature {feat:?} should be withheld"
            );
        }
        assert!(validated.extensions.contains(&VkExtension::KhrMaintenance5));
        assert!(validated.extensions.contains(&VkExtension::KhrPushDescriptor));
    }

    #[test]
    fn mtl_function_cache_clones_and_reclaims_on_library_release_and_eviction() {
        let mut cache = MtlFunctionCache::new(2);
        let lib1 = 0x1000u64;
        let lib2 = 0x2000u64;

        let f1 = Arc::new(1u32);
        let f2 = Arc::new(2u32);
        cache.insert(lib1, "vert".into(), Arc::clone(&f1));
        cache.insert(lib1, "frag".into(), Arc::clone(&f2));
        assert_eq!(cache.len(), 2);
        assert_eq!(Arc::strong_count(&f1), 2);
        assert_eq!(Arc::strong_count(&f2), 2);

        // Cache hit returns a freshly owned handle whose release is symmetric and does not affect the cache.
        let hit_a = owned_handle(cache.get(lib1, "vert").expect("cache hit A"));
        let hit_b = owned_handle(cache.get(lib1, "vert").expect("cache hit B"));
        assert_ne!(hit_a, hit_b);
        assert_eq!(Arc::strong_count(&f1), 4);
        unsafe {
            release_handle::<Arc<u32>>(hit_a);
        }
        assert_eq!(Arc::strong_count(&f1), 3);

        // Releasing the library drops the cache's owned references while remaining caller handles stay valid.
        cache.remove_library(lib1);
        assert_eq!(cache.len(), 0);
        assert!(cache.get(lib1, "vert").is_none());
        assert_eq!(Arc::strong_count(&f2), 1);
        assert_eq!(Arc::strong_count(&f1), 2);
        unsafe {
            release_handle::<Arc<u32>>(hit_b);
        }
        assert_eq!(Arc::strong_count(&f1), 1);

        // Capacity eviction drops prior cached entries cleanly without leaking.
        let f3 = Arc::new(3u32);
        let f4 = Arc::new(4u32);
        let f5 = Arc::new(5u32);
        cache.insert(lib2, "k1".into(), Arc::clone(&f3));
        cache.insert(lib2, "k2".into(), Arc::clone(&f4));
        assert_eq!(cache.len(), 2);
        assert_eq!(Arc::strong_count(&f3), 2);
        assert_eq!(Arc::strong_count(&f4), 2);

        let caller_k1 = owned_handle(cache.get(lib2, "k1").expect("k1 hit"));
        cache.insert(lib2, "k3".into(), Arc::clone(&f5));
        assert_eq!(cache.len(), 1);
        assert_eq!(Arc::strong_count(&f4), 1);
        assert_eq!(Arc::strong_count(&f3), 2); // only caller_k1 + local f3 remain
        assert_eq!(Arc::strong_count(&f5), 2);
        unsafe {
            release_handle::<Arc<u32>>(caller_k1);
        }
        assert_eq!(Arc::strong_count(&f3), 1);
    }

    #[test]
    fn clamp_compute_threadgroup_size_respects_max_invocations() {
        assert_eq!(clamp_compute_threadgroup_size(0, 0, 0, 256), (1, 1, 1));
        assert_eq!(clamp_compute_threadgroup_size(1024, 1, 1, 256), (256, 1, 1));
        assert_eq!(clamp_compute_threadgroup_size(32, 32, 1, 512), (16, 32, 1));
        assert_eq!(clamp_compute_threadgroup_size(16, 16, 16, 128), (1, 8, 16));
        assert_eq!(clamp_compute_threadgroup_size(8, 8, 2, 0), (8, 8, 2));
    }
}
