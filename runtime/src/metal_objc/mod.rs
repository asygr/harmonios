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

#[path = "../pipeline_history.rs"]
mod pipeline_history;

mod buffer;
mod cache;
mod command_buffer;
mod compute_blit;
mod device;
mod ffi;
mod iosurface;
mod library;
mod pipeline;
mod render_encoder;
mod texture;
mod types;

#[cfg(test)]
mod tests;

pub use buffer::*;
pub use cache::{
    decode_pipeline_cache_blob, encode_pipeline_cache_blob, hm_vulkan_flush_pipeline_cache,
    hm_vulkan_get_cache_dir, hm_vulkan_set_cache_dir, load_shader_disk_cache,
    load_validated_vk_pipeline_cache, resolve_vulkan_cache_dir, save_shader_disk_cache,
    save_validated_vk_pipeline_cache, set_vulkan_cache_dir, shader_cache_key_hex,
    PipelineCacheDeviceIdentity, ShaderArtifactKind,
};
pub use command_buffer::{
    hm_metal_objc_command_buffer_clone, hm_metal_objc_command_buffer_commit,
    hm_metal_objc_command_buffer_device, hm_metal_objc_command_buffer_error,
    hm_metal_objc_command_buffer_release, hm_metal_objc_command_buffer_set_protection_options,
    hm_metal_objc_command_buffer_status, hm_metal_objc_command_buffer_wait,
    hm_metal_objc_queue_clone, hm_metal_objc_queue_command_buffer, hm_metal_objc_queue_device,
    hm_metal_objc_queue_release,
};
pub use compute_blit::{
    hm_metal_objc_blit_copy_buffer_to_buffer, hm_metal_objc_blit_copy_buffer_to_texture,
    hm_metal_objc_blit_copy_texture_to_buffer, hm_metal_objc_blit_copy_texture_to_texture,
    hm_metal_objc_blit_end, hm_metal_objc_blit_fill_buffer, hm_metal_objc_blit_generate_mipmaps,
    hm_metal_objc_blit_release, hm_metal_objc_command_buffer_blit_encoder,
    hm_metal_objc_command_buffer_compute_encoder, hm_metal_objc_compute_dispatch_threadgroups,
    hm_metal_objc_compute_dispatch_threadgroups_indirect, hm_metal_objc_compute_dispatch_threads,
    hm_metal_objc_compute_end, hm_metal_objc_compute_memory_barrier_scope,
    hm_metal_objc_compute_release, hm_metal_objc_compute_set_buffer,
    hm_metal_objc_compute_set_buffer_offset, hm_metal_objc_compute_set_bytes,
    hm_metal_objc_compute_set_pipeline, hm_metal_objc_compute_set_sampler,
    hm_metal_objc_compute_set_texture, hm_metal_objc_compute_set_threadgroup_memory_length,
};
pub use device::{
    hm_metal_objc_device_clone, hm_metal_objc_device_create,
    hm_metal_objc_device_dual_source_blend, hm_metal_objc_device_image_counts,
    hm_metal_objc_device_image_sites, hm_metal_objc_device_max_buffer_length,
    hm_metal_objc_device_max_color_attachments, hm_metal_objc_device_max_threadgroup_memory_length,
    hm_metal_objc_device_max_threads_per_threadgroup, hm_metal_objc_device_name,
    hm_metal_objc_device_new_command_queue, hm_metal_objc_device_private_count,
    hm_metal_objc_device_raw_vk_handles, hm_metal_objc_device_registry_id,
    hm_metal_objc_device_release, hm_metal_objc_device_supports_family,
    hm_metal_objc_device_supports_framebuffer_fetch, hm_metal_objc_device_supports_sample_count,
    hm_metal_objc_get_shared_device, hm_metal_objc_get_shared_queue, hm_metal_objc_glass_render,
    hm_metal_objc_glass_render_batch, hm_metal_objc_work_counts_delta, hm_metal_pipeline_report,
};
pub use ffi::hm_metal_objc_last_error;
pub use iosurface::hm_metal_objc_iosurface_ensure_texture;
pub use library::{
    hm_metal_objc_device_new_library_with_data, hm_metal_objc_device_new_library_with_source,
    hm_metal_objc_function_clone, hm_metal_objc_function_constant_count,
    hm_metal_objc_function_constant_info, hm_metal_objc_function_name,
    hm_metal_objc_function_release, hm_metal_objc_function_type,
    hm_metal_objc_function_vertex_attributes, hm_metal_objc_library_clone,
    hm_metal_objc_library_new_function, hm_metal_objc_library_new_function_descriptor,
    hm_metal_objc_library_release, hm_metal_objc_probe_function_with_air,
};
pub use pipeline::{
    hm_metal_objc_array_type_info, hm_metal_objc_array_type_release,
    hm_metal_objc_compute_pipeline_max_total_threads, hm_metal_objc_compute_pipeline_release,
    hm_metal_objc_compute_pipeline_static_threadgroup_memory,
    hm_metal_objc_compute_pipeline_thread_execution_width, hm_metal_objc_depth_stencil_release,
    hm_metal_objc_device_new_compute_pipeline, hm_metal_objc_device_new_depth_stencil_state,
    hm_metal_objc_device_new_render_pipeline, hm_metal_objc_device_new_render_pipeline_ex,
    hm_metal_objc_device_new_sampler, hm_metal_objc_pipeline_clone, hm_metal_objc_pipeline_release,
    hm_metal_objc_reflection_binding_count, hm_metal_objc_reflection_binding_info,
    hm_metal_objc_reflection_release, hm_metal_objc_render_pipeline_compiled_reflection,
    hm_metal_objc_render_pipeline_reflection, hm_metal_objc_sampler_release,
    hm_metal_objc_struct_member_count, hm_metal_objc_struct_member_info,
    hm_metal_objc_struct_type_release,
};
pub use render_encoder::*;
#[cfg(target_os = "macos")]
pub use texture::hm_metal_objc_probe_blit_128;
pub use texture::{
    hm_metal_objc_buffer_new_texture, hm_metal_objc_device_new_bgra8_texture,
    hm_metal_objc_device_new_shaped_texture, hm_metal_objc_device_new_texture,
    hm_metal_objc_device_new_texture_ex, hm_metal_objc_device_new_texture_ex2,
    hm_metal_objc_texture_clone,
    hm_metal_objc_texture_copy_on_command_buffer,
    hm_metal_objc_texture_copy_to_buffer_on_command_buffer, hm_metal_objc_texture_device,
    hm_metal_objc_texture_get_bytes, hm_metal_objc_texture_info, hm_metal_objc_texture_new_view,
    hm_metal_objc_texture_new_view_range, hm_metal_objc_texture_new_view_swizzle,
    hm_metal_objc_texture_protection_options, hm_metal_objc_texture_release,
    hm_metal_objc_texture_replace_region, hm_metal_objc_texture_snapshot,
    hm_metal_objc_texture_swizzle,
};
pub use types::*;

// Crate-internal re-exports preserved from the original monolithic module.
#[allow(unused_imports)]
pub(crate) use cache::shared_vk_pipeline_cache;
#[allow(unused_imports)]
pub(crate) use device::apply_unverified_extension_workarounds;
pub(crate) use ffi::{
    copy_c_string_out, handle_mut, handle_ref, owned_handle, protect, take_handle,
};
pub(crate) use iosurface::{
    lookup_iosurface_texture, scanout_texture, sync_gpu_iosurface_to_cpu,
    sync_iosurface_cpu_if_needed,
};
#[allow(unused_imports)]
pub(crate) use library::{
    normalize_mtlb_extended_header, normalize_mtlb_missing_function_tags,
};

// Test-only internal re-exports so `tests.rs` can use `super::*` unchanged.
#[cfg(test)]
use cache::ATOMIC_TMP_SEQ;
#[cfg(test)]
use compute_blit::{clamp_compute_threadgroup_size, output_range, writable_bindings};
#[cfg(test)]
use ffi::release_handle;
#[cfg(test)]
use iosurface::SurfaceTextures;
#[cfg(test)]
use library::MtlFunctionCache;
