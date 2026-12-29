use super::*;
use metal2vulkan::metal::{BindingAccess, DataType, PixelFormat, TextureType, TextureUsage};
use metal2vulkan_runtime::{
    CommandBuffer, Device, DeviceOptions, LoadAction, StoreAction, Texture, TextureDescriptor,
};
use std::collections::HashMap;
use std::ffi::CString;
use std::ptr;
use std::sync::atomic::Ordering;
use std::sync::Arc;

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
