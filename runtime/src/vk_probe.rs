//! Live Vulkan physical-device capability probe for HarmonyOS NEXT (Maleoon 920C, etc.).
//!
//! Dumps exact hardware properties, queue families, memory types, extensions,
//! Vulkan 1.1/1.2/1.3 & framebuffer-fetch/local-read features, and format
//! capabilities to `<files>/vk_probe_report.txt` once per process.

use ash::vk;
use std::ffi::CStr;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static PROBE_DONE: AtomicBool = AtomicBool::new(false);

fn cstr_to_str(raw: &[std::ffi::c_char]) -> &str {
    unsafe { CStr::from_ptr(raw.as_ptr()) }
        .to_str()
        .unwrap_or("<utf8-err>")
}

fn fmt_api_version(v: u32) -> String {
    format!(
        "{}.{}.{}",
        vk::api_version_major(v),
        vk::api_version_minor(v),
        vk::api_version_patch(v)
    )
}

/// Probe `instance` + `physical_device` and write a detailed report to `out_path`.
///
/// # Safety
/// `instance` and `physical_device` must be valid live Vulkan handles.
pub unsafe fn run_once(
    instance: &ash::Instance,
    physical_device: vk::PhysicalDevice,
    out_path: &Path,
) {
    if PROBE_DONE.swap(true, Ordering::AcqRel) {
        return;
    }

    let mut report = String::with_capacity(16 * 1024);
    let props = instance.get_physical_device_properties(physical_device);
    let _ = writeln!(report, "=== HARMONIOS VULKAN CAPABILITY PROBE ===");
    let _ = writeln!(report, "deviceName: {}", cstr_to_str(&props.device_name));
    let _ = writeln!(report, "deviceType: {:?}", props.device_type);
    let _ = writeln!(report, "apiVersion: {}", fmt_api_version(props.api_version));
    let _ = writeln!(
        report,
        "driverVersion: 0x{:08x} ({})",
        props.driver_version,
        fmt_api_version(props.driver_version)
    );
    let _ = writeln!(
        report,
        "vendorID: 0x{:04x} deviceID: 0x{:04x}",
        props.vendor_id, props.device_id
    );

    let lim = &props.limits;
    let _ = writeln!(report, "\n--- Limits ---");
    let _ = writeln!(
        report,
        "maxImageDimension2D={} maxColorAttachments={} maxPushConstantsSize={} maxBoundDescriptorSets={}",
        lim.max_image_dimension2_d,
        lim.max_color_attachments,
        lim.max_push_constants_size,
        lim.max_bound_descriptor_sets
    );
    let _ = writeln!(
        report,
        "maxPerStageDescriptorSamplers={} maxPerStageDescriptorSampledImages={} maxPerStageDescriptorStorageBuffers={} maxPerStageDescriptorUniformBuffers={}",
        lim.max_per_stage_descriptor_samplers,
        lim.max_per_stage_descriptor_sampled_images,
        lim.max_per_stage_descriptor_storage_buffers,
        lim.max_per_stage_descriptor_uniform_buffers
    );
    let _ = writeln!(
        report,
        "maxMemoryAllocationCount={} maxSamplerAllocationCount={} minUniformBufferOffsetAlignment={} minStorageBufferOffsetAlignment={}",
        lim.max_memory_allocation_count,
        lim.max_sampler_allocation_count,
        lim.min_uniform_buffer_offset_alignment,
        lim.min_storage_buffer_offset_alignment
    );
    let _ = writeln!(
        report,
        "maxComputeWorkGroupInvocations={} maxComputeSharedMemorySize={} timestampPeriod={:.3}",
        lim.max_compute_work_group_invocations,
        lim.max_compute_shared_memory_size,
        lim.timestamp_period
    );

    // Queue families
    let qfams = instance.get_physical_device_queue_family_properties(physical_device);
    let _ = writeln!(report, "\n--- Queue Families ({}) ---", qfams.len());
    for (idx, q) in qfams.iter().enumerate() {
        let _ = writeln!(
            report,
            "  [{}] count={} flags={:?} tsBits={}",
            idx, q.queue_count, q.queue_flags, q.timestamp_valid_bits
        );
    }

    // Memory properties
    let mem = instance.get_physical_device_memory_properties(physical_device);
    let _ = writeln!(
        report,
        "\n--- Memory Heaps ({}) & Types ({}) ---",
        mem.memory_heap_count, mem.memory_type_count
    );
    for i in 0..mem.memory_heap_count as usize {
        let h = mem.memory_heaps[i];
        let _ = writeln!(
            report,
            "  heap[{}]: size={}MB flags={:?}",
            i,
            h.size >> 20,
            h.flags
        );
    }
    for i in 0..mem.memory_type_count as usize {
        let t = mem.memory_types[i];
        let _ = writeln!(
            report,
            "  type[{}]: heap={} flags={:?}",
            i, t.heap_index, t.property_flags
        );
    }

    // Device extensions
    let mut ext_names: Vec<(String, u32)> = instance
        .enumerate_device_extension_properties(physical_device)
        .unwrap_or_default()
        .into_iter()
        .map(|e| (cstr_to_str(&e.extension_name).to_string(), e.spec_version))
        .collect();
    ext_names.sort_by(|a, b| a.0.cmp(&b.0));

    let has_ext = |name: &str| ext_names.iter().any(|(n, _)| n == name);

    let _ = writeln!(report, "\n--- Key Extensions Summary ---");
    for key in [
        "VK_KHR_swapchain",
        "VK_KHR_dynamic_rendering",
        "VK_KHR_dynamic_rendering_local_read",
        "VK_KHR_synchronization2",
        "VK_KHR_timeline_semaphore",
        "VK_KHR_push_descriptor",
        "VK_KHR_imageless_framebuffer",
        "VK_KHR_create_renderpass2",
        "VK_KHR_maintenance4",
        "VK_KHR_maintenance5",
        "VK_KHR_buffer_device_address",
        "VK_EXT_rasterization_order_attachment_access",
        "VK_ARM_rasterization_order_attachment_access",
        "VK_EXT_fragment_shader_interlock",
        "VK_EXT_blend_operation_advanced",
        "VK_EXT_descriptor_indexing",
        "VK_EXT_extended_dynamic_state",
        "VK_EXT_extended_dynamic_state2",
        "VK_EXT_extended_dynamic_state3",
        "VK_EXT_pipeline_creation_cache_control",
        "VK_EXT_graphics_pipeline_library",
        "VK_EXT_shader_object",
        "VK_EXT_external_memory_dma_buf",
        "VK_EXT_image_drm_format_modifier",
        "VK_OHOS_external_memory",
        "VK_OHOS_native_buffer",
    ] {
        let _ = writeln!(report, "  {}: {}", key, has_ext(key));
    }

    let _ = writeln!(report, "\n--- All Device Extensions ({}) ---", ext_names.len());
    for (name, ver) in &ext_names {
        let _ = writeln!(report, "  {} (v{})", name, ver);
    }

    // Features2 + Vulkan 1.1 / 1.2 / 1.3 + optional fetch/interlock/local-read
    let mut f11 = vk::PhysicalDeviceVulkan11Features::default();
    let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
    let mut f13 = vk::PhysicalDeviceVulkan13Features::default();
    let mut f_roaa = vk::PhysicalDeviceRasterizationOrderAttachmentAccessFeaturesEXT::default();
    let mut f_interlock = vk::PhysicalDeviceFragmentShaderInterlockFeaturesEXT::default();
    let mut f_local_read = vk::PhysicalDeviceDynamicRenderingLocalReadFeaturesKHR::default();

    let api_minor = vk::api_version_minor(props.api_version);
    let mut f2 = vk::PhysicalDeviceFeatures2::default();
    if api_minor >= 2 {
        f2 = f2.push_next(&mut f11).push_next(&mut f12);
    }
    if api_minor >= 3 {
        f2 = f2.push_next(&mut f13);
    }
    if has_ext("VK_EXT_rasterization_order_attachment_access")
        || has_ext("VK_ARM_rasterization_order_attachment_access")
    {
        f2 = f2.push_next(&mut f_roaa);
    }
    if has_ext("VK_EXT_fragment_shader_interlock") {
        f2 = f2.push_next(&mut f_interlock);
    }
    if has_ext("VK_KHR_dynamic_rendering_local_read") {
        f2 = f2.push_next(&mut f_local_read);
    }
    instance.get_physical_device_features2(physical_device, &mut f2);

    let f = &f2.features;
    let _ = writeln!(report, "\n--- Core Features ---");
    let _ = writeln!(
        report,
        "  dualSrcBlend={} independentBlend={} samplerAnisotropy={} logicOp={} depthClamp={} fillModeNonSolid={} wideLines={} fragmentStoresAndAtomics={} shaderClipDistance={} shaderCullDistance={} sampleRateShading={} textureCompressionASTC_LDR={}",
        f.dual_src_blend,
        f.independent_blend,
        f.sampler_anisotropy,
        f.logic_op,
        f.depth_clamp,
        f.fill_mode_non_solid,
        f.wide_lines,
        f.fragment_stores_and_atomics,
        f.shader_clip_distance,
        f.shader_cull_distance,
        f.sample_rate_shading,
        f.texture_compression_astc_ldr
    );
    if api_minor >= 2 {
        let _ = writeln!(report, "--- Vulkan 1.2 Features ---");
        let _ = writeln!(
            report,
            "  timelineSemaphore={} bufferDeviceAddress={} descriptorIndexing={} scalarBlockLayout={} imagelessFramebuffer={} separateDepthStencilLayouts={} shaderSampledImageArrayNonUniformIndexing={} runtimeDescriptorArray={} descriptorBindingPartiallyBound={} hostQueryReset={}",
            f12.timeline_semaphore,
            f12.buffer_device_address,
            f12.descriptor_indexing,
            f12.scalar_block_layout,
            f12.imageless_framebuffer,
            f12.separate_depth_stencil_layouts,
            f12.shader_sampled_image_array_non_uniform_indexing,
            f12.runtime_descriptor_array,
            f12.descriptor_binding_partially_bound,
            f12.host_query_reset
        );
    }
    if api_minor >= 3 {
        let _ = writeln!(report, "--- Vulkan 1.3 Features ---");
        let _ = writeln!(
            report,
            "  dynamicRendering={} synchronization2={} inlineUniformBlock={} maintenance4={} pipelineCreationCacheControl={} shaderDemoteToHelperInvocation={} subgroupSizeControl={}",
            f13.dynamic_rendering,
            f13.synchronization2,
            f13.inline_uniform_block,
            f13.maintenance4,
            f13.pipeline_creation_cache_control,
            f13.shader_demote_to_helper_invocation,
            f13.subgroup_size_control
        );
    }
    let _ = writeln!(report, "--- Framebuffer Fetch / Local Read Features ---");
    let _ = writeln!(
        report,
        "  roaa(color={} depth={} stencil={}) interlock(sample={} pixel={} shadingRate={}) dynamicRenderingLocalRead={}",
        f_roaa.rasterization_order_color_attachment_access,
        f_roaa.rasterization_order_depth_attachment_access,
        f_roaa.rasterization_order_stencil_attachment_access,
        f_interlock.fragment_shader_sample_interlock,
        f_interlock.fragment_shader_pixel_interlock,
        f_interlock.fragment_shader_shading_rate_interlock,
        f_local_read.dynamic_rendering_local_read
    );

    // Format support
    let _ = writeln!(report, "\n--- Key Format Properties (optimalTilingFeatures) ---");
    for (label, fmt) in [
        ("B8G8R8A8_UNORM", vk::Format::B8G8R8A8_UNORM),
        ("B8G8R8A8_SRGB", vk::Format::B8G8R8A8_SRGB),
        ("R8G8B8A8_UNORM", vk::Format::R8G8B8A8_UNORM),
        ("R8G8B8A8_SRGB", vk::Format::R8G8B8A8_SRGB),
        ("R16G16B16A16_SFLOAT", vk::Format::R16G16B16A16_SFLOAT),
        ("A2B10G10R10_UNORM", vk::Format::A2B10G10R10_UNORM_PACK32),
        ("R8_UNORM", vk::Format::R8_UNORM),
        ("D32_SFLOAT_S8_UINT", vk::Format::D32_SFLOAT_S8_UINT),
        ("D24_UNORM_S8_UINT", vk::Format::D24_UNORM_S8_UINT),
        ("S8_UINT", vk::Format::S8_UINT),
    ] {
        let fp = instance.get_physical_device_format_properties(physical_device, fmt);
        let _ = writeln!(
            report,
            "  {:20}: opt={:?} lin={:?}",
            label, fp.optimal_tiling_features, fp.linear_tiling_features
        );
    }

    let has_unified_host_cached = (0..mem.memory_type_count as usize).any(|i| {
        let fl = mem.memory_types[i].property_flags;
        fl.contains(
            vk::MemoryPropertyFlags::DEVICE_LOCAL
                | vk::MemoryPropertyFlags::HOST_VISIBLE
                | vk::MemoryPropertyFlags::HOST_CACHED,
        )
    });
    let has_lazily_allocated_memory = (0..mem.memory_type_count as usize).any(|i| {
        let fl = mem.memory_types[i].property_flags;
        fl.contains(
            vk::MemoryPropertyFlags::DEVICE_LOCAL
                | vk::MemoryPropertyFlags::LAZILY_ALLOCATED,
        )
    });
    let queue_count = qfams.first().map(|q| q.queue_count).unwrap_or(1);
    let has_logic_op = f.logic_op != 0;
    let has_imageless_framebuffer =
        f12.imageless_framebuffer != 0 || has_ext("VK_KHR_imageless_framebuffer");
    let has_descriptor_update_template =
        api_minor >= 1 || has_ext("VK_KHR_descriptor_update_template");
    let has_inline_uniform_block =
        f13.inline_uniform_block != 0 || has_ext("VK_EXT_inline_uniform_block");
    let has_astc_decode_mode = has_ext("VK_EXT_astc_decode_mode");
    crate::gpu::set_capabilities(crate::gpu::GpuCapabilities {
        api_minor,
        queue_count,
        has_dynamic_rendering: f13.dynamic_rendering != 0 || has_ext("VK_KHR_dynamic_rendering"),
        has_synchronization2: f13.synchronization2 != 0 || has_ext("VK_KHR_synchronization2"),
        has_timeline_semaphore: f12.timeline_semaphore != 0
            || has_ext("VK_KHR_timeline_semaphore"),
        has_shader_tile_image: has_ext("VK_EXT_shader_tile_image"),
        has_subpass_shading: has_ext("VK_HUAWEI_subpass_shading"),
        has_unified_host_cached_memory: has_unified_host_cached,
        has_ohos_external_memory: has_ext("VK_OHOS_external_memory"),
        has_dual_src_blend: f.dual_src_blend != 0,
        has_lazily_allocated_memory,
        has_logic_op,
        has_imageless_framebuffer,
        has_descriptor_update_template,
        has_inline_uniform_block,
        has_astc_decode_mode,
        max_compute_work_group_invocations: lim.max_compute_work_group_invocations,
        max_bound_descriptor_sets: lim.max_bound_descriptor_sets,
        min_storage_buffer_offset_alignment: lim.min_storage_buffer_offset_alignment,
    });

    let _ = std::fs::write(out_path, report.as_bytes());
}
