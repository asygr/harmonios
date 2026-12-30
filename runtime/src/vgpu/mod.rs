//! Zero-cost Virtual GPU (`vgpu`) backend abstraction layer.
//!
//! Sits cleanly between the iOS Guest Metal Objective-C ABI (`runtime/src/metal_objc/`)
//! and concrete GPU execution backends:
//! - **`VulkanVgpu`** (`metal2vulkan` AIR -> SPIR-V -> Vulkan 1.3): compiled directly
//!   on HarmonyOS with **zero runtime indirection, zero vtables, and zero branches**.
//! - **`MetalVgpu`** (macOS native `Metal.framework` passthrough): directly executes
//!   guest Metal AIR / MSL shaders, pipelines, and encoders on Apple Silicon GPUs
//!   without `metal2vulkan` or MoltenVK double-translation.
//!
//! On macOS, backend selection is controlled once at startup via `HM_VGPU_BACKEND`:
//! - `metal` (default when native Metal ops are registered by `hm-emulator`)
//! - `vulkan` (fallback to `metal2vulkan` + MoltenVK for A/B verification)

use crate::metal_objc::{
    HmMetalArrayTypeInfo, HmMetalBindingInfo, HmMetalColorAttachmentInfo,
    HmMetalDepthStencilInfo, HmMetalFunctionConstantValue, HmMetalRegion,
    HmMetalRenderPassInfoEx, HmMetalSamplerInfo, HmMetalStructMemberInfo,
    HmMetalTextureInfo, HmMetalVertexAttrReflection, HmMetalVertexAttributeInfo,
    HmMetalVertexLayoutInfo,
};
use std::ffi::{c_char, c_void};

/// Active virtual GPU execution backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VgpuBackendKind {
    /// `metal2vulkan` (AIR -> SPIR-V -> Vulkan 1.3; HarmonyOS production path).
    Vulkan,
    /// Native macOS `Metal.framework` direct passthrough (zero SPIR-V / MoltenVK).
    Metal,
}

impl VgpuBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vulkan => "vulkan",
            Self::Metal => "metal",
        }
    }
}

/// Zero-cost trait marker representing a concrete virtual GPU backend.
///
/// On non-macOS targets (HarmonyOS), `ActiveVgpu` is statically `VulkanVgpu`
/// with zero dynamic dispatch. On macOS, callers may register a native
/// `Metal.framework` backend via [`register_macos_metal_vgpu`].
pub trait VgpuBackend: Send + Sync {
    const KIND: VgpuBackendKind;
    fn name() -> &'static str {
        Self::KIND.as_str()
    }
}

/// Zero-sized unit backend for the `metal2vulkan` -> Vulkan 1.3 pipeline.
pub struct VulkanVgpu;

impl VgpuBackend for VulkanVgpu {
    const KIND: VgpuBackendKind = VgpuBackendKind::Vulkan;
}

/// Zero-sized unit backend for native macOS `Metal.framework` passthrough.
#[cfg(target_os = "macos")]
pub struct MetalVgpu;

#[cfg(target_os = "macos")]
impl VgpuBackend for MetalVgpu {
    const KIND: VgpuBackendKind = VgpuBackendKind::Metal;
}

/// Static function table implemented by the macOS native `Metal.framework`
/// passthrough (`tools/emulator/cpp/macos_metal_passthrough.mm`).
///
/// Every entry matches the exact C-ABI signature of `hm_metal_objc_*` in
/// `native/graphics/metal_objc_ffi.h`.
#[cfg(target_os = "macos")]
#[repr(C)]
pub struct NativeMetalVgpuOps {
    // Device & Queue
    pub device_create: unsafe extern "C" fn() -> u64,
    pub get_shared_device: unsafe extern "C" fn() -> u64,
    pub get_shared_queue: unsafe extern "C" fn() -> u64,
    pub device_clone: unsafe extern "C" fn(u64) -> u64,
    pub device_release: unsafe extern "C" fn(u64),
    pub device_name: unsafe extern "C" fn(u64, *mut c_char, usize) -> i32,
    pub device_registry_id: unsafe extern "C" fn(u64) -> u64,
    pub device_max_buffer_length: unsafe extern "C" fn(u64) -> u64,
    pub device_max_color_attachments: unsafe extern "C" fn(u64) -> u64,
    pub device_max_threadgroup_memory_length: unsafe extern "C" fn(u64) -> u64,
    pub device_max_threads_per_threadgroup:
        unsafe extern "C" fn(u64, *mut u64, *mut u64, *mut u64) -> i32,
    pub device_supports_family: unsafe extern "C" fn(u64, i64) -> bool,
    pub device_supports_sample_count: unsafe extern "C" fn(u64, u64) -> bool,
    pub device_supports_framebuffer_fetch: unsafe extern "C" fn(u64) -> bool,
    pub device_dual_source_blend: unsafe extern "C" fn(u64) -> bool,
    pub device_new_command_queue: unsafe extern "C" fn(u64) -> u64,
    pub queue_clone: unsafe extern "C" fn(u64) -> u64,
    pub queue_release: unsafe extern "C" fn(u64),
    pub queue_device: unsafe extern "C" fn(u64) -> u64,
    pub queue_command_buffer: unsafe extern "C" fn(u64) -> u64,

    // Buffers
    pub device_new_buffer: unsafe extern "C" fn(u64, *const u8, u64, u64) -> u64,
    pub buffer_release: unsafe extern "C" fn(u64),
    pub buffer_length: unsafe extern "C" fn(u64) -> u64,
    pub buffer_contents: unsafe extern "C" fn(u64) -> *mut c_void,

    // Textures & IOSurface
    pub device_new_texture_ex2: unsafe extern "C" fn(
        u64, u64, u64, u64, u64, u64, u64, u64, u32, u64, u64, u32,
    ) -> u64,
    pub iosurface_ensure_texture:
        unsafe extern "C" fn(u64, u32, u64, u64, u64, u32, u64, u32) -> u64,
    pub buffer_new_texture: unsafe extern "C" fn(
        u64, u64, u64, u64, u64, u64, u64, u64, u32, u64, u32, u64, u64, u64, u64,
    ) -> u64,
    pub texture_clone: unsafe extern "C" fn(u64) -> u64,
    pub texture_device: unsafe extern "C" fn(u64) -> u64,
    pub texture_new_view: unsafe extern "C" fn(u64, u64) -> u64,
    pub texture_new_view_range: unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64) -> u64,
    pub texture_new_view_swizzle:
        unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u32) -> u64,
    pub texture_swizzle: unsafe extern "C" fn(u64) -> u32,
    pub texture_release: unsafe extern "C" fn(u64),
    pub texture_info: unsafe extern "C" fn(u64, *mut HmMetalTextureInfo) -> i32,
    pub texture_get_bytes: unsafe extern "C" fn(
        u64, *mut c_void, usize, u64, u64, *const HmMetalRegion, u64, u64,
    ) -> i32,
    pub texture_replace_region: unsafe extern "C" fn(
        u64, *const c_void, usize, u64, u64, *const HmMetalRegion, u64, u64,
    ) -> i32,
    pub texture_protection_options: unsafe extern "C" fn(u64) -> u64,
    pub texture_copy_on_command_buffer: unsafe extern "C" fn(u64, u64) -> u64,
    pub texture_copy_to_buffer_on_command_buffer:
        unsafe extern "C" fn(u64, u64, u64, u64, u64) -> i32,
    pub sync_iosurface_to_cpu:
        unsafe extern "C" fn(u32, *mut u8, usize, u32, u32, u32, u32) -> bool,

    // Libraries & Functions
    pub device_new_library_with_data: unsafe extern "C" fn(u64, *const u8, usize) -> u64,
    pub device_new_library_with_source: unsafe extern "C" fn(u64, *const u8, usize) -> u64,
    pub library_clone: unsafe extern "C" fn(u64) -> u64,
    pub library_release: unsafe extern "C" fn(u64),
    pub library_new_function: unsafe extern "C" fn(u64, *const c_char) -> u64,
    pub library_new_function_descriptor: unsafe extern "C" fn(
        u64, *const c_char, u64, u64, *const HmMetalFunctionConstantValue, u64,
    ) -> u64,
    pub function_clone: unsafe extern "C" fn(u64) -> u64,
    pub function_release: unsafe extern "C" fn(u64),
    pub function_type: unsafe extern "C" fn(u64) -> u64,
    pub function_name: unsafe extern "C" fn(u64, *mut c_char, usize) -> i32,
    pub function_vertex_attributes:
        unsafe extern "C" fn(u64, *mut HmMetalVertexAttrReflection, usize) -> usize,

    // Pipelines, Samplers, DepthStencil, Reflection
    pub device_new_render_pipeline_ex: unsafe extern "C" fn(
        u64, u64, u64, *const HmMetalColorAttachmentInfo, *const HmMetalVertexAttributeInfo, u64,
        *const HmMetalVertexLayoutInfo, u64, u64, u64, u64,
    ) -> u64,
    pub pipeline_clone: unsafe extern "C" fn(u64) -> u64,
    pub pipeline_release: unsafe extern "C" fn(u64),
    pub render_pipeline_compiled_reflection: unsafe extern "C" fn(u64) -> u64,
    pub reflection_release: unsafe extern "C" fn(u64),
    pub struct_type_release: unsafe extern "C" fn(u64),
    pub array_type_release: unsafe extern "C" fn(u64),
    pub reflection_binding_count: unsafe extern "C" fn(u64, u32) -> u64,
    pub reflection_binding_info:
        unsafe extern "C" fn(u64, u32, u64, *mut HmMetalBindingInfo) -> u64,
    pub struct_member_count: unsafe extern "C" fn(u64) -> u64,
    pub struct_member_info:
        unsafe extern "C" fn(u64, u64, *mut HmMetalStructMemberInfo) -> u64,
    pub array_type_info: unsafe extern "C" fn(u64, *mut HmMetalArrayTypeInfo) -> u64,
    pub device_new_compute_pipeline: unsafe extern "C" fn(u64, u64) -> u64,
    pub compute_pipeline_release: unsafe extern "C" fn(u64),
    pub compute_pipeline_max_total_threads: unsafe extern "C" fn(u64) -> u64,
    pub compute_pipeline_thread_execution_width: unsafe extern "C" fn(u64) -> u64,
    pub compute_pipeline_static_threadgroup_memory: unsafe extern "C" fn(u64) -> u64,
    pub device_new_sampler: unsafe extern "C" fn(u64, *const HmMetalSamplerInfo) -> u64,
    pub sampler_release: unsafe extern "C" fn(u64),
    pub device_new_depth_stencil_state:
        unsafe extern "C" fn(u64, *const HmMetalDepthStencilInfo) -> u64,
    pub depth_stencil_release: unsafe extern "C" fn(u64),

    // Command Buffers
    pub command_buffer_clone: unsafe extern "C" fn(u64) -> u64,
    pub command_buffer_device: unsafe extern "C" fn(u64) -> u64,
    pub command_buffer_release: unsafe extern "C" fn(u64),
    pub command_buffer_commit: unsafe extern "C" fn(u64) -> i32,
    pub command_buffer_wait: unsafe extern "C" fn(u64, u64) -> i32,
    pub command_buffer_status: unsafe extern "C" fn(u64) -> i32,
    pub command_buffer_error: unsafe extern "C" fn(u64, *mut c_char, usize) -> i32,
    pub command_buffer_set_protection_options: unsafe extern "C" fn(u64, u64) -> i32,

    // Render Encoder
    pub command_buffer_render_encoder_ex:
        unsafe extern "C" fn(u64, *const HmMetalRenderPassInfoEx) -> u64,
    pub encoder_release: unsafe extern "C" fn(u64),
    pub encoder_end: unsafe extern "C" fn(u64) -> i32,
    pub encoder_set_pipeline: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_viewport: unsafe extern "C" fn(u64, f64, f64, f64, f64, f64, f64) -> i32,
    pub encoder_set_scissor: unsafe extern "C" fn(u64, u64, u64, u64, u64) -> i32,
    pub encoder_set_buffer: unsafe extern "C" fn(u64, u64, u64, u64, u64) -> i32,
    pub encoder_set_buffer_offset: unsafe extern "C" fn(u64, u64, u64, u64) -> i32,
    pub encoder_set_bytes: unsafe extern "C" fn(u64, *const u8, u64, u64, u64) -> i32,
    pub encoder_set_vertex_texture: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub encoder_set_fragment_texture: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub encoder_set_vertex_sampler: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub encoder_set_fragment_sampler: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub encoder_set_depth_stencil_state: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_stencil_reference_value: unsafe extern "C" fn(u64, u32) -> i32,
    pub encoder_set_stencil_reference_values: unsafe extern "C" fn(u64, u32, u32) -> i32,
    pub encoder_set_cull_mode: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_front_facing_winding: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_triangle_fill_mode: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_depth_clip_mode: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_blend_color: unsafe extern "C" fn(u64, f32, f32, f32, f32) -> i32,
    pub encoder_set_color_store_action: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub encoder_set_depth_store_action: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_set_stencil_store_action: unsafe extern "C" fn(u64, u64) -> i32,
    pub encoder_draw: unsafe extern "C" fn(u64, u64, u64, u64, u64, u64) -> i32,
    pub encoder_draw_indexed:
        unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, i64, u64) -> i32,

    // Blit Encoder
    pub command_buffer_blit_encoder: unsafe extern "C" fn(u64) -> u64,
    pub blit_release: unsafe extern "C" fn(u64),
    pub blit_end: unsafe extern "C" fn(u64) -> i32,
    pub blit_copy_buffer_to_buffer: unsafe extern "C" fn(u64, u64, u64, u64, u64, u64) -> i32,
    pub blit_copy_buffer_to_texture: unsafe extern "C" fn(
        u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64,
    ) -> i32,
    pub blit_copy_texture_to_buffer: unsafe extern "C" fn(
        u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64,
    ) -> i32,
    pub blit_copy_texture_to_texture: unsafe extern "C" fn(
        u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64, u64,
    ) -> i32,
    pub blit_fill_buffer: unsafe extern "C" fn(u64, u64, u64, u64, u8) -> i32,
    pub blit_generate_mipmaps: unsafe extern "C" fn(u64, u64) -> i32,

    // Compute Encoder
    pub command_buffer_compute_encoder: unsafe extern "C" fn(u64, u64) -> u64,
    pub compute_release: unsafe extern "C" fn(u64),
    pub compute_end: unsafe extern "C" fn(u64) -> i32,
    pub compute_set_pipeline: unsafe extern "C" fn(u64, u64) -> i32,
    pub compute_set_buffer: unsafe extern "C" fn(u64, u64, u64, u64) -> i32,
    pub compute_set_buffer_offset: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub compute_set_bytes: unsafe extern "C" fn(u64, *const u8, u64, u64) -> i32,
    pub compute_set_texture: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub compute_set_sampler: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub compute_set_threadgroup_memory_length: unsafe extern "C" fn(u64, u64, u64) -> i32,
    pub compute_dispatch_threadgroups:
        unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64) -> i32,
    pub compute_dispatch_threads:
        unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64) -> i32,
    pub compute_dispatch_threadgroups_indirect:
        unsafe extern "C" fn(u64, u64, u64, u64, u64, u64) -> i32,
    pub compute_memory_barrier_scope: unsafe extern "C" fn(u64, u64) -> i32,
}

#[cfg(target_os = "macos")]
unsafe impl Sync for NativeMetalVgpuOps {}
#[cfg(target_os = "macos")]
unsafe impl Send for NativeMetalVgpuOps {}

#[cfg(target_os = "macos")]
static MACOS_METAL_OPS: std::sync::atomic::AtomicPtr<NativeMetalVgpuOps> =
    std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

/// Register the macOS native `Metal.framework` vgpu backend at process startup.
///
/// Honors `HM_VGPU_BACKEND=vulkan` to keep the `metal2vulkan` + MoltenVK path
/// active for A/B comparison.
#[cfg(target_os = "macos")]
pub fn register_macos_metal_vgpu(ops: *const NativeMetalVgpuOps) -> VgpuBackendKind {
    let want_vulkan = std::env::var("HM_VGPU_BACKEND")
        .map(|v| v.eq_ignore_ascii_case("vulkan") || v.eq_ignore_ascii_case("m2v"))
        .unwrap_or(false);
    if want_vulkan || ops.is_null() {
        MACOS_METAL_OPS.store(std::ptr::null_mut(), std::sync::atomic::Ordering::Release);
        return VgpuBackendKind::Vulkan;
    }
    MACOS_METAL_OPS.store(
        ops as *mut NativeMetalVgpuOps,
        std::sync::atomic::Ordering::Release,
    );
    VgpuBackendKind::Metal
}

/// Returns the active native macOS Metal ops table if `MetalVgpu` is enabled.
///
/// On non-macOS targets (HarmonyOS), this is `#[inline(always)]` returning
/// `None` so LLVM eliminates every dispatch branch at compile time (zero cost).
#[cfg(target_os = "macos")]
#[inline(always)]
pub fn native_metal_ops() -> Option<&'static NativeMetalVgpuOps> {
    let ptr = MACOS_METAL_OPS.load(std::sync::atomic::Ordering::Acquire);
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &*ptr })
    }
}

#[cfg(not(target_os = "macos"))]
#[inline(always)]
pub fn native_metal_ops() -> Option<()> {
    None
}

/// Returns the active virtual GPU backend kind.
#[inline(always)]
pub fn active_backend_kind() -> VgpuBackendKind {
    #[cfg(target_os = "macos")]
    {
        if native_metal_ops().is_some() {
            return VgpuBackendKind::Metal;
        }
    }
    VgpuBackendKind::Vulkan
}

/// Zero-cost dispatch helper used at `runtime/src/metal_objc/` entry points.
///
/// - On HarmonyOS (`not(target_os = "macos")`): expands to `{}` (zero codegen).
/// - On macOS (`target_os = "macos"`): performs a single atomic pointer load
///   and forwards directly to `Metal.framework` when `MetalVgpu` is active.
#[macro_export]
macro_rules! vgpu_dispatch {
    ($method:ident ( $($arg:expr),* $(,)? )) => {{
        #[cfg(target_os = "macos")]
        {
            if let Some(ops) = $crate::vgpu::native_metal_ops() {
                return unsafe { (ops.$method)($($arg),*) };
            }
        }
    }};
}
