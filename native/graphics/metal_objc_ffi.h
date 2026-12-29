#pragma once
// Clean C-ABI bridge declarations matching runtime/src/metal_objc.rs and runtime/src/gpu/*.rs.
// All GPU state, per-PID glass registry, lossless render-encoder replay, texture metadata,
// and O(1) pending command-buffer tracking live in Rust (`runtime/src/gpu/`).

#include "ca_layer_renderer.h"
#include <cstddef>
#include <cstdint>

extern "C" {

struct HmMetalTextureInfo {
    uint64_t device_registry_id;
    uint64_t pixel_format;
    uint64_t texture_type;
    uint64_t width;
    uint64_t height;
    uint64_t depth;
    uint64_t mipmap_level_count;
    uint64_t array_length;
    uint64_t sample_count;
    uint64_t usage;
    uint64_t storage_mode;
    uint64_t cpu_cache_mode;
    uint64_t hazard_tracking_mode;
    uint64_t resource_options;
    uint64_t allow_gpu_optimized_contents;
};

struct HmMetalRegion {
    uint64_t origin_x, origin_y, origin_z;
    uint64_t width, height, depth;
};

struct HmMetalRenderPassColorInfo {
    uint64_t texture;
    uint64_t level;
    uint64_t slice;
    uint64_t depth_plane;
    uint64_t load_action;
    uint64_t store_action;
    uint64_t store_action_options;
    double clear_red, clear_green, clear_blue, clear_alpha;
};

struct HmMetalRenderPassColorInfoEx {
    HmMetalRenderPassColorInfo base;
    uint64_t resolve_texture;
    uint64_t resolve_level;
    uint64_t resolve_slice;
    uint64_t resolve_depth_plane;
};

struct HmMetalRenderPassDepthInfo {
    uint64_t texture;
    uint64_t level;
    uint64_t slice;
    uint64_t depth_plane;
    uint64_t resolve_texture;
    uint64_t resolve_level;
    uint64_t resolve_slice;
    uint64_t resolve_depth_plane;
    uint64_t load_action;
    uint64_t store_action;
    uint64_t store_action_options;
    double clear_depth;
};

struct HmMetalRenderPassStencilInfo {
    uint64_t texture;
    uint64_t level;
    uint64_t slice;
    uint64_t depth_plane;
    uint64_t resolve_texture;
    uint64_t resolve_level;
    uint64_t resolve_slice;
    uint64_t resolve_depth_plane;
    uint64_t load_action;
    uint64_t store_action;
    uint64_t store_action_options;
    uint32_t clear_stencil;
    uint32_t _pad;
};

struct HmMetalRenderPassInfoEx {
    HmMetalRenderPassColorInfoEx colors[8];
    HmMetalRenderPassDepthInfo depth;
    HmMetalRenderPassStencilInfo stencil;
    uint64_t render_target_array_length;
    uint64_t render_target_width;
    uint64_t render_target_height;
    uint64_t default_raster_sample_count;
};

struct HmMetalStencilInfo {
    uint64_t compare_function;
    uint64_t stencil_failure_operation;
    uint64_t depth_failure_operation;
    uint64_t depth_stencil_pass_operation;
    uint32_t read_mask;
    uint32_t write_mask;
};

struct HmMetalDepthStencilInfo {
    uint64_t depth_compare_function;
    uint64_t depth_write_enabled;
    uint64_t has_front_stencil;
    uint64_t has_back_stencil;
    HmMetalStencilInfo front_stencil;
    HmMetalStencilInfo back_stencil;
};

struct HmMetalColorAttachmentInfo {
    uint64_t pixel_format;
    uint64_t blending_enabled;
    uint64_t source_rgb_blend_factor;
    uint64_t destination_rgb_blend_factor;
    uint64_t rgb_blend_operation;
    uint64_t source_alpha_blend_factor;
    uint64_t destination_alpha_blend_factor;
    uint64_t alpha_blend_operation;
    uint64_t write_mask;
};

struct HmMetalVertexAttributeInfo {
    uint64_t index;
    uint64_t format;
    uint64_t offset;
    uint64_t buffer_index;
};

struct HmMetalVertexLayoutInfo {
    uint64_t buffer_index;
    uint64_t stride;
    uint64_t step_function;
    uint64_t step_rate;
};

struct HmMetalSamplerInfo {
    uint64_t min_filter;
    uint64_t mag_filter;
    uint64_t mip_filter;
    uint64_t s_address_mode;
    uint64_t t_address_mode;
    uint64_t r_address_mode;
    uint64_t border_color;
    uint64_t normalized_coordinates;
    uint64_t max_anisotropy;
    uint64_t compare_function;
    uint64_t reduction_mode;
    uint64_t support_argument_buffers;
    uint64_t lod_average;
    float lod_min_clamp;
    float lod_max_clamp;
};

struct HmMetalFunctionConstantValue {
    const char *name;
    uint64_t index;
    uint64_t use_index;
    uint64_t data_type;
    const uint8_t *bytes;
    uint64_t byte_count;
};

struct HmMetalVertexAttrReflection {
    char name[128];
    uint64_t attribute_index;
    uint64_t attribute_type;
    uint8_t active;
    uint8_t patch_data;
    uint8_t patch_control_point_data;
    uint8_t _pad[5];
};

struct HmMetalBindingInfo {
    uint64_t binding_type;
    uint64_t access;
    uint64_t index;
    uint8_t is_used;
    uint8_t is_argument;
    uint8_t is_depth_texture;
    uint8_t _pad[5];
    uint64_t buffer_alignment;
    uint64_t buffer_data_size;
    uint64_t buffer_data_type;
    uint64_t texture_type;
    uint64_t texture_data_type;
    uint64_t array_length;
    uint64_t tg_alignment;
    uint64_t tg_data_size;
    uint64_t struct_handle;
    const uint8_t *name_ptr;
    size_t name_len;
};

struct HmMetalStructMemberInfo {
    uint64_t offset;
    uint64_t data_type;
    uint64_t argument_index;
    uint64_t struct_handle;
    uint64_t array_handle;
    const uint8_t *name_ptr;
    size_t name_len;
};

struct HmMetalArrayTypeInfo {
    uint64_t element_type;
    uint64_t array_length;
    uint64_t stride;
    uint64_t elem_struct_handle;
    uint64_t elem_array_handle;
};

uint64_t hm_metal_objc_render_pipeline_compiled_reflection(uint64_t pipeline);
void hm_metal_objc_reflection_release(uint64_t refl);
void hm_metal_objc_struct_type_release(uint64_t st);
void hm_metal_objc_array_type_release(uint64_t arr);
uint64_t hm_metal_objc_reflection_binding_count(uint64_t refl, uint32_t stage);
uint64_t hm_metal_objc_reflection_binding_info(uint64_t refl, uint32_t stage, uint64_t idx, HmMetalBindingInfo *out);
uint64_t hm_metal_objc_struct_member_count(uint64_t st);
uint64_t hm_metal_objc_struct_member_info(uint64_t st, uint64_t idx, HmMetalStructMemberInfo *out);
uint64_t hm_metal_objc_array_type_info(uint64_t arr, HmMetalArrayTypeInfo *out);

struct HmGpuDrawAction {
    bool skip_draw;
    bool swapped;
    uint64_t new_cmd_handle;
    uint64_t new_enc_handle;
};

// ---- Core Rust Metal-to-Vulkan FFI (`runtime/src/metal_objc.rs`) ----
const char *hm_metal_objc_last_error();
uint64_t hm_metal_objc_device_create();
size_t hm_metal_pipeline_report(char *buf, size_t cap);
uint64_t hm_metal_objc_get_shared_device();
uint64_t hm_metal_objc_get_shared_queue();
void hm_metal_objc_device_release(uint64_t device);
int32_t hm_metal_objc_device_name(uint64_t device, char *out, size_t len);
uint64_t hm_metal_objc_device_registry_id(uint64_t device);
uint64_t hm_metal_objc_device_max_buffer_length(uint64_t device);
uint64_t hm_metal_objc_device_max_color_attachments(uint64_t device);
uint64_t hm_metal_objc_device_max_threadgroup_memory_length(uint64_t device);
int32_t hm_metal_objc_device_max_threads_per_threadgroup(uint64_t device, uint64_t *w, uint64_t *h, uint64_t *d);
bool hm_metal_objc_device_supports_family(uint64_t device, int64_t family);
bool hm_metal_objc_device_supports_sample_count(uint64_t device, uint64_t count);
bool hm_metal_objc_device_supports_framebuffer_fetch(uint64_t device);
bool hm_metal_objc_device_dual_source_blend(uint64_t device);
uint64_t hm_metal_objc_device_private_count(uint64_t device, const char *name);
uint64_t hm_metal_objc_device_new_command_queue(uint64_t device);

uint64_t hm_metal_objc_device_new_texture_ex2(uint64_t device, uint64_t w, uint64_t h, uint64_t d,
    uint64_t mips, uint64_t arr, uint64_t samples, uint64_t type, uint32_t usage,
    uint64_t fmt, uint64_t storage, uint32_t swizzle);
uint64_t hm_metal_objc_iosurface_ensure_texture(uint64_t device, uint32_t surface_id,
    uint64_t w, uint64_t h, uint64_t fmt, uint32_t usage, uint64_t storage, uint32_t owner_pid);
uint64_t hm_metal_objc_buffer_new_texture(uint64_t buffer, uint64_t w, uint64_t h, uint64_t d,
    uint64_t mips, uint64_t arr, uint64_t samples, uint64_t type, uint32_t usage, uint64_t fmt,
    uint32_t swizzle, uint64_t offset, uint64_t bpr, uint64_t bpi, uint64_t is_linear_spi);
uint64_t hm_metal_objc_texture_new_view(uint64_t tex, uint64_t fmt);
uint64_t hm_metal_objc_texture_new_view_range(uint64_t tex, uint64_t fmt, uint64_t type,
    uint64_t lvl_start, uint64_t lvl_len, uint64_t slc_start, uint64_t slc_len);
uint64_t hm_metal_objc_texture_new_view_swizzle(uint64_t tex, uint64_t fmt, uint64_t type,
    uint64_t lvl_start, uint64_t lvl_len, uint64_t slc_start, uint64_t slc_len, uint32_t swizzle);
uint32_t hm_metal_objc_texture_swizzle(uint64_t tex);
void hm_metal_objc_texture_release(uint64_t tex);
int32_t hm_metal_objc_texture_info(uint64_t tex, HmMetalTextureInfo *info);
int32_t hm_metal_objc_texture_get_bytes(uint64_t tex, void *out, size_t out_len,
    uint64_t bpr, uint64_t bpi, const HmMetalRegion *region, uint64_t level, uint64_t slice);
int32_t hm_metal_objc_texture_replace_region(uint64_t tex, const void *bytes, size_t bytes_len,
    uint64_t bpr, uint64_t bpi, const HmMetalRegion *region, uint64_t level, uint64_t slice);
uint64_t hm_metal_objc_texture_protection_options(uint64_t tex);
uint64_t hm_metal_objc_texture_copy_on_command_buffer(uint64_t tex, uint64_t cmd);
int32_t hm_metal_objc_texture_copy_to_buffer_on_command_buffer(uint64_t tex, uint64_t buf,
    uint64_t cmd, uint64_t bpr, uint64_t bpi);

uint64_t hm_metal_objc_device_new_buffer(uint64_t device, const uint8_t *bytes, uint64_t len, uint64_t opts);
void hm_metal_objc_buffer_release(uint64_t buf);
uint64_t hm_metal_objc_buffer_length(uint64_t buf);
void *hm_metal_objc_buffer_contents(uint64_t buf);

uint64_t hm_metal_objc_device_new_library_with_data(uint64_t device, const uint8_t *data, size_t len);
uint64_t hm_metal_objc_device_new_library_with_source(uint64_t device, const uint8_t *src, size_t len);
void hm_metal_objc_library_release(uint64_t lib);
uint64_t hm_metal_objc_library_new_function(uint64_t lib, const char *name);
uint64_t hm_metal_objc_library_new_function_descriptor(uint64_t lib, const char *name,
    uint64_t options, uint64_t has_constants, const HmMetalFunctionConstantValue *constants, uint64_t count);
void hm_metal_objc_function_release(uint64_t fn);
uint64_t hm_metal_objc_function_type(uint64_t fn);
int32_t hm_metal_objc_function_name(uint64_t fn, char *out, size_t len);
size_t hm_metal_objc_function_vertex_attributes(uint64_t fn, HmMetalVertexAttrReflection *out, size_t cap);

uint64_t hm_metal_objc_device_new_render_pipeline_ex(uint64_t device, uint64_t vertex, uint64_t fragment,
    const HmMetalColorAttachmentInfo *att, const HmMetalVertexAttributeInfo *attrs, uint64_t attr_count,
    const HmMetalVertexLayoutInfo *layouts, uint64_t layout_count,
    uint64_t depth_fmt, uint64_t stencil_fmt, uint64_t sample_count);
void hm_metal_objc_pipeline_release(uint64_t pipe);
uint64_t hm_metal_objc_device_new_compute_pipeline(uint64_t device, uint64_t fn);
void hm_metal_objc_compute_pipeline_release(uint64_t pipe);
uint64_t hm_metal_objc_compute_pipeline_max_total_threads(uint64_t pipe);
uint64_t hm_metal_objc_compute_pipeline_thread_execution_width(uint64_t pipe);
uint64_t hm_metal_objc_compute_pipeline_static_threadgroup_memory(uint64_t pipe);

uint64_t hm_metal_objc_device_new_sampler(uint64_t device, const HmMetalSamplerInfo *info);
void hm_metal_objc_sampler_release(uint64_t samp);
uint64_t hm_metal_objc_device_new_depth_stencil_state(uint64_t device, const HmMetalDepthStencilInfo *info);
void hm_metal_objc_depth_stencil_release(uint64_t ds);

void hm_metal_objc_queue_release(uint64_t queue);
uint64_t hm_metal_objc_queue_command_buffer(uint64_t queue);
void hm_metal_objc_command_buffer_release(uint64_t cb);
int32_t hm_metal_objc_command_buffer_commit(uint64_t cb);
int32_t hm_metal_objc_command_buffer_wait(uint64_t cb, uint64_t timeout_ms);
int32_t hm_metal_objc_command_buffer_status(uint64_t cb);
int32_t hm_metal_objc_command_buffer_error(uint64_t cb, char *out, size_t len);
int32_t hm_metal_objc_command_buffer_set_protection_options(uint64_t cb, uint64_t opts);

uint64_t hm_metal_objc_command_buffer_render_encoder_ex(uint64_t cb, const HmMetalRenderPassInfoEx *info);
void hm_metal_objc_encoder_release(uint64_t enc);
int32_t hm_metal_objc_encoder_end(uint64_t enc);
int32_t hm_metal_objc_encoder_set_pipeline(uint64_t enc, uint64_t pipe);
int32_t hm_metal_objc_encoder_set_viewport(uint64_t enc, double ox, double oy, double w, double h, double zn, double zf);
int32_t hm_metal_objc_encoder_set_scissor(uint64_t enc, uint64_t x, uint64_t y, uint64_t w, uint64_t h);
int32_t hm_metal_objc_encoder_set_buffer(uint64_t enc, uint64_t buf, uint64_t off, uint64_t idx, uint64_t frag);
int32_t hm_metal_objc_encoder_set_buffer_offset(uint64_t enc, uint64_t off, uint64_t idx, uint64_t frag);
int32_t hm_metal_objc_encoder_set_bytes(uint64_t enc, const uint8_t *bytes, uint64_t len, uint64_t idx, uint64_t frag);
int32_t hm_metal_objc_encoder_set_vertex_texture(uint64_t enc, uint64_t tex, uint64_t idx);
int32_t hm_metal_objc_encoder_set_fragment_texture(uint64_t enc, uint64_t tex, uint64_t idx);
int32_t hm_metal_objc_encoder_set_vertex_sampler(uint64_t enc, uint64_t samp, uint64_t idx);
int32_t hm_metal_objc_encoder_set_fragment_sampler(uint64_t enc, uint64_t samp, uint64_t idx);
int32_t hm_metal_objc_encoder_set_depth_stencil_state(uint64_t enc, uint64_t ds);
int32_t hm_metal_objc_encoder_set_stencil_reference_value(uint64_t enc, uint32_t val);
int32_t hm_metal_objc_encoder_set_stencil_reference_values(uint64_t enc, uint32_t front, uint32_t back);
int32_t hm_metal_objc_encoder_set_cull_mode(uint64_t enc, uint64_t mode);
int32_t hm_metal_objc_encoder_set_front_facing_winding(uint64_t enc, uint64_t winding);
int32_t hm_metal_objc_encoder_set_triangle_fill_mode(uint64_t enc, uint64_t mode);
int32_t hm_metal_objc_encoder_set_depth_clip_mode(uint64_t enc, uint64_t mode);
int32_t hm_metal_objc_encoder_set_blend_color(uint64_t enc, float r, float g, float b, float a);
int32_t hm_metal_objc_encoder_set_color_store_action(uint64_t enc, uint64_t action, uint64_t idx);
int32_t hm_metal_objc_encoder_set_depth_store_action(uint64_t enc, uint64_t action);
int32_t hm_metal_objc_encoder_set_stencil_store_action(uint64_t enc, uint64_t action);
int32_t hm_metal_objc_encoder_draw(uint64_t enc, uint64_t prim, uint64_t start, uint64_t count,
    uint64_t instances, uint64_t base_instance);
int32_t hm_metal_objc_encoder_draw_indexed(uint64_t enc, uint64_t prim, uint64_t count,
    uint64_t index_type, uint64_t index_buf, uint64_t index_off,
    uint64_t instances, int64_t base_vertex, uint64_t base_instance);

uint64_t hm_metal_objc_command_buffer_blit_encoder(uint64_t cb);
void hm_metal_objc_blit_release(uint64_t enc);
int32_t hm_metal_objc_blit_end(uint64_t enc);
int32_t hm_metal_objc_blit_copy_buffer_to_buffer(uint64_t enc, uint64_t src, uint64_t src_off,
    uint64_t dst, uint64_t dst_off, uint64_t size);
int32_t hm_metal_objc_blit_copy_buffer_to_texture(uint64_t enc, uint64_t src, uint64_t src_off,
    uint64_t bpr, uint64_t bpi, uint64_t w, uint64_t h, uint64_t d,
    uint64_t dst, uint64_t slice, uint64_t level, uint64_t x, uint64_t y, uint64_t z);
int32_t hm_metal_objc_blit_copy_texture_to_buffer(uint64_t enc, uint64_t src, uint64_t slice, uint64_t level,
    uint64_t x, uint64_t y, uint64_t z, uint64_t w, uint64_t h, uint64_t d,
    uint64_t dst, uint64_t dst_off, uint64_t bpr, uint64_t bpi);
int32_t hm_metal_objc_blit_copy_texture_to_texture(uint64_t enc, uint64_t src, uint64_t src_slice, uint64_t src_level,
    uint64_t sx, uint64_t sy, uint64_t sz, uint64_t w, uint64_t h, uint64_t d,
    uint64_t dst, uint64_t dst_slice, uint64_t dst_level, uint64_t dx, uint64_t dy, uint64_t dz);
int32_t hm_metal_objc_blit_fill_buffer(uint64_t enc, uint64_t buf, uint64_t loc, uint64_t len, uint8_t val);
int32_t hm_metal_objc_blit_generate_mipmaps(uint64_t enc, uint64_t tex);

uint64_t hm_metal_objc_command_buffer_compute_encoder(uint64_t cb, uint64_t dispatch_type);
void hm_metal_objc_compute_release(uint64_t enc);
int32_t hm_metal_objc_compute_end(uint64_t enc);
int32_t hm_metal_objc_compute_set_pipeline(uint64_t enc, uint64_t pipe);
int32_t hm_metal_objc_compute_set_buffer(uint64_t enc, uint64_t buf, uint64_t off, uint64_t idx);
int32_t hm_metal_objc_compute_set_buffer_offset(uint64_t enc, uint64_t off, uint64_t idx);
int32_t hm_metal_objc_compute_set_bytes(uint64_t enc, const uint8_t *bytes, uint64_t len, uint64_t idx);
int32_t hm_metal_objc_compute_set_texture(uint64_t enc, uint64_t tex, uint64_t idx);
int32_t hm_metal_objc_compute_set_sampler(uint64_t enc, uint64_t samp, uint64_t idx);
int32_t hm_metal_objc_compute_set_threadgroup_memory_length(uint64_t enc, uint64_t len, uint64_t idx);
int32_t hm_metal_objc_compute_dispatch_threadgroups(uint64_t enc, uint64_t gx, uint64_t gy, uint64_t gz,
    uint64_t tx, uint64_t ty, uint64_t tz);
int32_t hm_metal_objc_compute_dispatch_threads(uint64_t enc, uint64_t wx, uint64_t wy, uint64_t wz,
    uint64_t tx, uint64_t ty, uint64_t tz);
int32_t hm_metal_objc_compute_dispatch_threadgroups_indirect(uint64_t enc, uint64_t buf, uint64_t off,
    uint64_t tx, uint64_t ty, uint64_t tz);
int32_t hm_metal_objc_compute_memory_barrier_scope(uint64_t enc, uint64_t scope);

// ---- Rust GPU Core (`runtime/src/gpu/`) ----
bool hm_gpu_supports_memoryless_targets(void);
uint8_t hm_gpu_glass_alloc_or_update(uint32_t pid, uint8_t existing_id, const HmGlassDescriptor *desc);
void hm_gpu_glass_clear_pid(uint32_t pid);
void hm_gpu_glass_set_occluder_top_y(uint32_t pid, float top_y);
bool hm_gpu_glass_has_any(void);
bool hm_gpu_glass_take_dirty(void);
void hm_gpu_glass_get_target_size(uint32_t *out_w, uint32_t *out_h);

void hm_gpu_texture_register(uint64_t tex_handle, uint32_t iosurface_id, uint32_t w, uint32_t h, uint64_t fmt);
void hm_gpu_texture_inherit_view(uint64_t parent_handle, uint64_t view_handle);
void hm_gpu_texture_set_glass_id(uint64_t tex_handle, uint8_t glass_id);
uint32_t hm_gpu_texture_get_iosurface_id(uint64_t tex_handle);
uint8_t hm_gpu_texture_get_glass_id(uint64_t tex_handle);
void hm_gpu_texture_unregister(uint64_t tex_handle);

void hm_gpu_cb_note_texture_write(uint64_t cb_handle, uint64_t tex_handle);
void hm_gpu_cb_flush_iosurface_writes(uint64_t cb_handle);
void hm_gpu_cb_enqueue_pending(uint32_t pid, uint64_t cb_handle, uintptr_t objc_ptr);
size_t hm_gpu_cb_drain_completed(uint32_t pid, uintptr_t *out_objc_ptrs, size_t max_out);
void hm_gpu_pid_cleanup(uint32_t pid);

void hm_gpu_encoder_begin(uintptr_t objc_ptr, uint32_t pid, uint64_t dev, uint64_t queue,
    uint64_t cmd, uint64_t target_tex, const HmMetalRenderPassInfoEx *pass_info);
void hm_gpu_encoder_set_pipeline(uintptr_t objc_ptr, uint64_t pipeline);
void hm_gpu_encoder_set_viewport(uintptr_t objc_ptr, double ox, double oy, double w, double h, double zn, double zf);
void hm_gpu_encoder_set_scissor(uintptr_t objc_ptr, uint64_t x, uint64_t y, uint64_t w, uint64_t h);
void hm_gpu_encoder_set_buffer(uintptr_t objc_ptr, uint32_t stage, size_t index, uint64_t handle, uint64_t offset);
void hm_gpu_encoder_set_buffer_offset(uintptr_t objc_ptr, uint32_t stage, size_t index, uint64_t offset);
void hm_gpu_encoder_set_bytes(uintptr_t objc_ptr, uint32_t stage, size_t index, const uint8_t *bytes, size_t len);
void hm_gpu_encoder_set_texture(uintptr_t objc_ptr, uint32_t stage, size_t index, uint64_t tex_handle);
void hm_gpu_encoder_set_sampler(uintptr_t objc_ptr, uint32_t stage, size_t index, uint64_t sampler);
void hm_gpu_encoder_set_depth_stencil(uintptr_t objc_ptr, uint64_t ds);
void hm_gpu_encoder_set_stencil_ref(uintptr_t objc_ptr, uint32_t front, uint32_t back);
void hm_gpu_encoder_set_cull_mode(uintptr_t objc_ptr, uint64_t mode);
void hm_gpu_encoder_set_front_face(uintptr_t objc_ptr, uint64_t winding);
void hm_gpu_encoder_set_triangle_fill(uintptr_t objc_ptr, uint64_t mode);
void hm_gpu_encoder_set_depth_clip(uintptr_t objc_ptr, uint64_t mode);
void hm_gpu_encoder_set_blend_color(uintptr_t objc_ptr, float r, float g, float b, float a);
HmGpuDrawAction hm_gpu_encoder_before_draw(uintptr_t objc_ptr, uint64_t old_enc_handle);
HmGpuDrawAction hm_gpu_encoder_end(uintptr_t objc_ptr, uint64_t old_enc_handle);

// IOSurface helpers
void hm_iosurface_mark_gpu_written(uint32_t surface_id);

} // extern "C"
