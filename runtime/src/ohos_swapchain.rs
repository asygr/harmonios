//! Zero-copy Vulkan `VK_OHOS_surface` + `VK_KHR_swapchain` presenter.
//!
//! Copies or blits `CARenderer`'s `BGRA8Unorm` render target directly onto a
//! HarmonyOS `OHNativeWindow` swapchain image on the GPU, eliminating CPU
//! `Texture::get_bytes` readback and `OHNativeWindow` `mmap`/`memcpy`.

use crate::metal_objc::{
    copy_c_string_out, handle_mut, handle_ref, lookup_iosurface_texture, owned_handle, protect,
    take_handle,
};
use ash::vk;
use metal2vulkan::bind::SamplerDescriptor;
use metal2vulkan::metal::{
    CullMode, PixelFormat, PrimitiveType, SamplerAddressMode, SamplerMinMagFilter,
    SamplerMipFilter, TextureUsage, VertexFormat, VertexStepFunction,
};
use metal2vulkan::pipeline::{
    ColorAttachmentDescriptor, RenderPipelineDescriptor, StageSource, VertexAttributeDescriptor,
    VertexBufferLayoutDescriptor, VertexDescriptor,
};
use metal2vulkan_runtime::{
    Buffer, ClearColor, CommandBuffer, CommandQueue, Device, LoadAction, Origin, PipelineOptions,
    RenderPassDescriptor, RenderPipelineState, ResourceOptions, SamplerState, Size, StoreAction,
    Texture, TextureDescriptor, Viewport,
};
use std::collections::VecDeque;
use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

#[cfg(target_os = "android")]
const VK_STRUCTURE_TYPE_SURFACE_CREATE_INFO_PLATFORM: i32 = 1000008000;
#[cfg(not(target_os = "android"))]
const VK_STRUCTURE_TYPE_SURFACE_CREATE_INFO_PLATFORM: i32 = 1000685000;

#[cfg(target_os = "android")]
const CREATE_SURFACE_PROC_NAME: &std::ffi::CStr = c"vkCreateAndroidSurfaceKHR";
#[cfg(not(target_os = "android"))]
const CREATE_SURFACE_PROC_NAME: &std::ffi::CStr = c"vkCreateSurfaceOHOS";

#[cfg(target_os = "android")]
const PLATFORM_SURFACE_EXT: &str = "VK_KHR_android_surface";
#[cfg(not(target_os = "android"))]
const PLATFORM_SURFACE_EXT: &str = "VK_OHOS_surface";

const MAX_IN_FLIGHT: usize = 3;
const ACQUIRE_TIMEOUT_NS: u64 = 100_000_000; // 100ms
const FENCE_TIMEOUT_NS: u64 = 2_000_000_000; // 2s

#[repr(C)]
struct SurfaceCreateInfoOhos {
    s_type: vk::StructureType,
    p_next: *const c_void,
    flags: u32,
    window: *mut c_void,
}

type PfnVkCreateSurfaceOhos = unsafe extern "system" fn(
    instance: vk::Instance,
    create_info: *const SurfaceCreateInfoOhos,
    allocator: *const vk::AllocationCallbacks<'_>,
    surface: *mut vk::SurfaceKHR,
) -> vk::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChosenFormat {
    format: vk::SurfaceFormatKHR,
    needs_blit: bool,
}

fn choose_surface_format(formats: &[vk::SurfaceFormatKHR]) -> Option<ChosenFormat> {
    if formats.is_empty() {
        return None;
    }
    // CARenderer renders into BGRA8Unorm. Matching B8G8R8A8_UNORM allows a
    // direct vkCmdCopyImage with zero format conversion.
    for &f in formats {
        if f.format == vk::Format::B8G8R8A8_UNORM
            && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
        {
            return Some(ChosenFormat {
                format: f,
                needs_blit: false,
            });
        }
    }
    // Many mobile Vulkan WSI implementations expose R8G8B8A8_UNORM only;
    // vkCmdBlitImage handles the BGRA -> RGBA swizzle in hardware.
    for &f in formats {
        if f.format == vk::Format::R8G8B8A8_UNORM
            && f.color_space == vk::ColorSpaceKHR::SRGB_NONLINEAR
        {
            return Some(ChosenFormat {
                format: f,
                needs_blit: true,
            });
        }
    }
    for &f in formats {
        if f.format == vk::Format::B8G8R8A8_UNORM {
            return Some(ChosenFormat {
                format: f,
                needs_blit: false,
            });
        }
    }
    for &f in formats {
        if f.format == vk::Format::R8G8B8A8_UNORM {
            return Some(ChosenFormat {
                format: f,
                needs_blit: true,
            });
        }
    }
    None
}

fn choose_present_mode(modes: &[vk::PresentModeKHR]) -> vk::PresentModeKHR {
    if modes.contains(&vk::PresentModeKHR::MAILBOX) {
        vk::PresentModeKHR::MAILBOX
    } else {
        vk::PresentModeKHR::FIFO
    }
}

fn choose_composite_alpha(supported: vk::CompositeAlphaFlagsKHR) -> vk::CompositeAlphaFlagsKHR {
    for flag in [
        vk::CompositeAlphaFlagsKHR::OPAQUE,
        vk::CompositeAlphaFlagsKHR::INHERIT,
        vk::CompositeAlphaFlagsKHR::PRE_MULTIPLIED,
        vk::CompositeAlphaFlagsKHR::POST_MULTIPLIED,
    ] {
        if supported.contains(flag) {
            return flag;
        }
    }
    vk::CompositeAlphaFlagsKHR::OPAQUE
}

fn choose_extent(
    caps: &vk::SurfaceCapabilitiesKHR,
    requested_width: u32,
    requested_height: u32,
) -> vk::Extent2D {
    if caps.current_extent.width != u32::MAX && caps.current_extent.height != u32::MAX {
        caps.current_extent
    } else {
        vk::Extent2D {
            width: requested_width.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
            height: requested_height
                .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
        }
    }
}

fn choose_image_count(caps: &vk::SurfaceCapabilitiesKHR) -> u32 {
    // Request 4 images (clamped to max_image_count) so MAX_IN_FLIGHT=3 never
    // stalls in vkAcquireNextImageKHR waiting for RenderService's front buffer.
    let desired = caps.min_image_count.saturating_add(2).max(4);
    if caps.max_image_count > 0 {
        desired.min(caps.max_image_count)
    } else {
        desired
    }
}

struct OverlayLayer {
    src_image: vk::Image,
    src_width: u32,
    src_height: u32,
    _keepalive: Texture,
}

struct PresentJob {
    slot: usize,
    sync_cmd: CommandBuffer,
    src_image: vk::Image,
    src_width: u32,
    src_height: u32,
    src_matches_swapchain: bool,
    overlays: Vec<OverlayLayer>,
    _staging_keepalive: Texture,
}

struct WorkerShared {
    jobs: VecDeque<PresentJob>,
    slot_busy: [bool; MAX_IN_FLIGHT],
    last_status: Result<i32, String>,
    shutdown: bool,
}

struct PresentCore {
    device: Device,
    queue: CommandQueue,
    surface_loader: ash::khr::surface::Instance,
    swapchain_loader: ash::khr::swapchain::Device,
    surface: vk::SurfaceKHR,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    needs_blit: bool,
    command_pool: vk::CommandPool,
    command_buffers: [vk::CommandBuffer; MAX_IN_FLIGHT],
    acquire_semaphores: [vk::Semaphore; MAX_IN_FLIGHT],
    #[cfg_attr(target_os = "android", allow(dead_code))]
    src_ready_semaphores: [vk::Semaphore; MAX_IN_FLIGHT],
    in_flight_fences: [vk::Fence; MAX_IN_FLIGHT],
    fence_needs_wait: [bool; MAX_IN_FLIGHT],
    present_semaphores: Vec<vk::Semaphore>,
    images_in_flight: Vec<Option<vk::Fence>>,
    destroyed: bool,
}

impl Drop for PresentCore {
    fn drop(&mut self) {
        self.destroy_inner();
    }
}

// SAFETY: `PresentCore` is moved once at construction onto its dedicated
// `hm-vk-present` worker thread and never shared across threads concurrently.
unsafe impl Send for PresentCore {}

#[cfg(target_os = "linux")]
fn boost_present_thread_qos() {
    use std::sync::OnceLock;
    static QOS_FN: OnceLock<Option<extern "C" fn(i32) -> i32>> = OnceLock::new();
    let sym = *QOS_FN.get_or_init(|| unsafe {
        extern "C" {
            fn dlopen(filename: *const c_char, flags: i32) -> *mut c_void;
            fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        }
        const RTLD_NOW: i32 = 2;
        let lib = dlopen(c"libqos.so".as_ptr(), RTLD_NOW);
        if lib.is_null() {
            return None;
        }
        let raw = dlsym(lib, c"OH_QoS_SetThreadQoS".as_ptr());
        if raw.is_null() {
            None
        } else {
            Some(std::mem::transmute::<*mut c_void, extern "C" fn(i32) -> i32>(raw))
        }
    });
    if let Some(set_qos) = sym {
        let _ = set_qos(5); // QOS_USER_INTERACTIVE
    }
}

#[cfg(not(target_os = "linux"))]
fn boost_present_thread_qos() {}

/// GPU 3D iPhone Duo Case + Live Screen renderer.
/// Compiles a Metal shader in-process via `msl_compiler` -> LLVM AIR -> SPIR-V
/// and renders the complete 3D hinged iPhone Duo hardware body:
///   - Right half (`side=0`): inner display + black glass bezel + titanium lip
///     + 3D extruded brushed-titanium side walls + Power/Touch ID side button.
///   - Center hinge (`side=2`): cylindrical titanium hinge barrel along the spine.
///   - Left half (`side=1`): inner display front face + 3D extruded titanium side walls
///     + outer Cover Display back face (`disp0`) with asymmetric 8pt hinge / 59pt outer corners.
///
/// Uses exact Xcode DeviceHub kinematics (`rightTilt = 14° * sin(fold)`,
/// `leftAngle = fold - rightTilt`, spine X glide + Z recession) and analytic
/// per-fragment backface culling (`dot(N, V) <= 0 -> discard`) for 100%
/// depth-exact occlusion across all angles 0°..180° with zero depth-buffer overhead.
const DUO_FOLD_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct DuoFoldVertexIn {
    float3 pos [[attribute(0)]];
    float3 normal [[attribute(1)]];
    float2 uv [[attribute(2)]];
    float2 meta [[attribute(3)]]; // x = side (0 right, 1 left, 2 hinge), y = matId
};

struct DuoFoldVertexOut {
    float4 position [[position]];
    float3 worldPos [[user(locn0)]];
    float3 worldNormal [[user(locn1)]];
    float2 uv [[user(locn2)]];
    float2 localXY [[user(locn3)]];
    float2 meta [[user(locn4)]];
};

struct DuoFoldUniforms {
    float cosR;
    float sinR;
    float cosL;
    float sinL;
    float spineX;
    float spineZ;
    float camD;
    float invStageAspect;
    float halfW;
    float halfH;
    float thickness;
    float foldRad;
    float outerAlpha;
    float showBezel;
    float cornerR;      // outer corner radius in world units
    float bezelTotal;   // outer bezel width in world units
    float bezelLip;     // metallic outer rim width in world units
    float hingeRailW;   // folded left hinge rail width in world units
    float hasOuterTex;  // 1.0 if outer cover texture is valid, else 0.0
    float innerRotMode; // 0=none, 1=90, 2=180, 3=270
    float cosRoll;      // smooth Z-axis roll (0° -> 90° CW on portrait host unfold)
    float sinRoll;
};

static inline float sdRoundedHalf(float2 p, float halfW, float halfH, float rOuter, float rInner, bool isLeft) {
    // p.x in [0, halfW] (distance from spine toward outer edge), p.y in [-halfH, halfH].
    float x = isLeft ? -p.x : p.x;
    float cx = halfW * 0.5;
    float2 q = float2(x - cx, p.y);
    float r = (q.x >= 0.0) ? rOuter : rInner;
    float2 b = float2(cx, halfH) - float2(r, r);
    float2 d = abs(q) - b;
    return min(max(d.x, d.y), 0.0) + length(max(d, float2(0.0, 0.0))) - r;
}

static inline float2 applyRotUv(float2 uv, float rotMode) {
    if (rotMode > 0.5 && rotMode < 1.5) {
        return float2(uv.y, 1.0 - uv.x);
    } else if (rotMode > 1.5 && rotMode < 2.5) {
        return float2(1.0 - uv.x, 1.0 - uv.y);
    } else if (rotMode > 2.5) {
        return float2(1.0 - uv.y, uv.x);
    }
    return uv;
}

vertex DuoFoldVertexOut duoFoldVert(
    DuoFoldVertexIn in [[stage_in]],
    constant DuoFoldUniforms& u [[buffer(1)]]
) {
    DuoFoldVertexOut out;
    float side = in.meta.x;
    float matId = in.meta.y;
    float lx = in.pos.x * u.halfW;
    float ly = in.pos.y * u.halfH;
    float lz = in.pos.z * u.thickness;

    float3 n = in.normal;
    float wx = 0.0;
    float wy = ly;
    float wz = 0.0;
    float wnx = n.x;
    float wny = n.y;
    float wnz = n.z;

    // Smooth cylindrical flexible-OLED hinge bend (16-segment curved spine, C1-continuous with rigid wings)
    float zone = 0.085 * u.halfW;
    float halfPhi = u.foldRad * 0.5;
    float rightTilt = atan2(u.sinR, u.cosR);
    float leftAngle = atan2(u.sinL, u.cosL);
    float theta0 = (rightTilt - leftAngle) * 0.5;
    bool useArc = (matId < 0.5) && (halfPhi > 0.004);

    if (useArc) {
        float R = zone / halfPhi;
        float t = clamp(lx / max(0.0001, zone), -1.0, 1.0);
        float ang = theta0 + t * halfPhi;
        float ax = R * (sin(ang) - sin(theta0));
        float az = R * (cos(theta0) - cos(ang));
        if (lx > zone) {
            float wing = lx - zone;
            wx = u.spineX + ax + wing * u.cosR;
            wz = u.spineZ + az + wing * u.sinR;
            wnx = -u.sinR;
            wnz = u.cosR;
        } else if (lx < -zone) {
            float wing = lx + zone;
            wx = u.spineX + ax + wing * u.cosL;
            wz = u.spineZ + az - wing * u.sinL;
            wnx = u.sinL;
            wnz = u.cosL;
        } else {
            wx = u.spineX + ax;
            wz = u.spineZ + az;
            wnx = -sin(ang);
            wnz = cos(ang);
        }
    } else if (side < 0.5) {
        // Right half: rotates inward toward +Z by +rightTilt
        wx = u.spineX + lx * u.cosR - lz * u.sinR;
        wz = u.spineZ + lx * u.sinR + lz * u.cosR;
        wnx = n.x * u.cosR - n.z * u.sinR;
        wnz = n.x * u.sinR + n.z * u.cosR;
    } else if (side < 1.5) {
        // Left half: swings forward toward +Z and across to +X by leftAngle
        wx = u.spineX + lx * u.cosL + lz * u.sinL;
        wz = u.spineZ - lx * u.sinL + lz * u.cosL;
        wnx = n.x * u.cosL + n.z * u.sinL;
        wnz = -n.x * u.sinL + n.z * u.cosL;
    } else {
        // Center titanium hinge barrel: sits right on spine
        float midCos = 0.5 * (u.cosR + u.cosL);
        float midSin = 0.5 * (u.sinL - u.sinR);
        float len = max(0.001, sqrt(midCos * midCos + midSin * midSin));
        midCos /= len;
        midSin /= len;
        wx = u.spineX + lx * midCos + lz * midSin;
        wz = u.spineZ - lx * midSin + lz * midCos;
        wnx = n.x * midCos + n.z * midSin;
        wnz = -n.x * midSin + n.z * midCos;
    }

    // Subtle x86sim defaultView studio pitch (+7° * sin(foldRad)) during mid-fold, 0° when flat
    float pitch = 0.122 * sin(u.foldRad);
    float cp = cos(pitch);
    float sp = sin(pitch);
    float py = wy * cp - wz * sp;
    float pz = wy * sp + wz * cp;
    float pny = wny * cp - wnz * sp;
    float pnz = wny * sp + wnz * cp;

    float rx = wx * u.cosRoll + py * u.sinRoll;
    float ry = -wx * u.sinRoll + py * u.cosRoll;
    float rnx = wnx * u.cosRoll + pny * u.sinRoll;
    float rny = -wnx * u.sinRoll + pny * u.cosRoll;
    float w = max(0.35, u.camD - pz);
    out.position = float4(rx * u.camD * u.invStageAspect, ry * u.camD, 0.0, w);
    out.worldPos = float3(rx, ry, pz);
    out.worldNormal = float3(rnx, rny, pnz);
    out.uv = in.uv;
    out.localXY = float2(lx, ly);
    out.meta = in.meta;
    return out;
}

static inline float studioBox(float x, float a, float b, float soft) {
    return smoothstep(a - soft, a + soft, x) * (1.0 - smoothstep(b - soft, b + soft, x));
}

// Photo studio IBL ported from x86sim/duo3d (overhead softbox, warm left key, cool right rim)
static inline float3 studioIbl(float3 d, float r) {
    float s = r * r;
    float k = 1.0 / (1.0 + 5.0 * s);
    float e = 0.9 * s;
    float up = d.y * 0.5 + 0.5;
    float3 c = mix(float3(0.012, 0.012, 0.014), float3(0.085, 0.087, 0.094), smoothstep(0.2 - e, 0.9 + e, up));
    c += float3(2.0) * k * smoothstep(0.6 - e, 0.8 + e * 0.5, d.y)
        * studioBox(d.x, -0.55, 0.55, 0.12 + e) * studioBox(d.z, -0.2, 0.9, 0.15 + e);
    c += float3(1.05, 1.03, 1.0) * k * smoothstep(0.75 - e, 0.9 + e * 0.2, -d.x)
        * studioBox(d.y, -0.3, 0.65, 0.12 + e);
    c += float3(0.42, 0.45, 0.52) * k * smoothstep(0.76 - e, 0.92 + e * 0.2, d.x)
        * studioBox(d.y, -0.2, 0.6, 0.15 + e);
    c += float3(0.10) * smoothstep(0.75 - e, 0.97, d.z);
    return c + float3(0.14) * s;
}

static inline float3 linColor(float3 g) { return pow(max(g, float3(0.0)), float3(2.2)); }
static inline float3 srgbColor(float3 l) { return pow(clamp(l, float3(0.0), float3(1.0)), float3(1.0 / 2.2)); }
static inline float3 acesTone(float3 c) { return c * (2.51 * c + 0.03) / (c * (2.43 * c + 0.59) + 0.14); }

static inline float3 pbrTitanium(float3 N, float3 V, float3 baseCol, float metal, float rough, float coat) {
    float3 R = reflect(-V, N);
    float fr = pow(1.0 - max(dot(N, V), 0.0), 5.0);
    float3 f0 = mix(float3(0.04), baseCol, metal);
    float3 f = f0 + (max(float3(1.0 - rough), f0) - f0) * fr;
    float3 col = baseCol * (1.0 - metal) * studioIbl(N, 1.0) * 1.6 + f * studioIbl(R, rough);
    float fc = (0.04 + 0.96 * fr) * coat;
    col = col * (1.0 - fc) + studioIbl(R, 0.06) * fc;
    return srgbColor(acesTone(col));
}

fragment float4 duoFoldFrag(
    DuoFoldVertexOut in [[stage_in]],
    constant DuoFoldUniforms& u [[buffer(1)]],
    texture2d<float> innerTex [[texture(0)]],
    texture2d<float> outerTex [[texture(1)]],
    sampler samp [[sampler(0)]]
) {
    float3 N = normalize(in.worldNormal);
    float3 V = normalize(float3(0.0, 0.0, u.camD) - in.worldPos);
    float ndotv = dot(N, V);
    if (ndotv <= -0.015) {
        discard_fragment();
    }

    float side = in.meta.x;
    float matId = in.meta.y;
    float3 R = reflect(-V, N);
    float fr = pow(1.0 - max(ndotv, 0.0), 5.0);

    // Mat 1: 3D Extruded Brushed Natural Titanium Side Wall (with chamfer + antenna breaks)
    if (matId > 0.5 && matId < 1.5) {
        if (u.showBezel < 0.5) {
            discard_fragment();
        }
        float edgeBevel = 1.0 - abs(in.uv.y * 2.0 - 1.0);
        float bevelShade = mix(0.62, 1.06, smoothstep(0.0, 0.25, edgeBevel));
        float brushed = 0.96 + 0.04 * sin(in.localXY.y * 160.0);
        float normY = abs(in.localXY.y) / max(0.001, u.halfH);
        bool isAntenna = (abs(normY - 0.82) < 0.014);
        float3 baseTi = isAntenna ? float3(0.09, 0.092, 0.10) : float3(0.42, 0.43, 0.46) * bevelShade * brushed;
        float metal = isAntenna ? 0.15 : 0.92;
        float rough = isAntenna ? 0.48 : 0.22;
        return float4(pbrTitanium(N, V, baseTi, metal, rough, 0.35), 1.0);
    }

    // Mat 3: Cylindrical Titanium Hinge Barrel
    if (matId > 2.5 && matId < 3.5) {
        if (u.showBezel < 0.5) {
            discard_fragment();
        }
        return float4(pbrTitanium(N, V, float3(0.38, 0.39, 0.42), 0.94, 0.20, 0.40), 1.0);
    }

    // Mat 4: Right-Edge Power / Touch ID Side Button
    if (matId > 3.5) {
        if (u.showBezel < 0.5) {
            discard_fragment();
        }
        return float4(pbrTitanium(N, V, float3(0.48, 0.49, 0.52), 0.95, 0.18, 0.45), 1.0);
    }

    // Mat 2: Left Half Back Face = Outer Cover Display (faces camera when folded!)
    if (matId > 1.5 && matId < 2.5) {
        // Left half localXY.x in [-halfW, 0]: 0 is hinge rail (left when closed), -halfW is outer edge (right when closed).
        float rOuter = u.cornerR * 1.06;
        float rHinge = u.cornerR * 0.15;
        float dOuter = sdRoundedHalf(in.localXY, u.halfW, u.halfH, rOuter, rHinge, true);
        if (dOuter > 0.001) {
            discard_fragment();
        }
        float aa = max(0.0015, fwidth(dOuter) * 1.25);

        // Brushed titanium hinge rail on the spine edge (localXY.x near 0)
        float distFromSpine = abs(in.localXY.x);
        float3 rimCol = pbrTitanium(N, V, float3(0.46, 0.47, 0.50), 0.92, 0.22, 0.35);
        if (u.showBezel > 0.5 && distFromSpine < u.hingeRailW) {
            float tRail = distFromSpine / max(0.0001, u.hingeRailW);
            float railCurve = 0.78 + 0.34 * sin(tRail * 3.14159);
            float3 railCol = pbrTitanium(N, V, float3(0.40, 0.41, 0.44) * railCurve, 0.92, 0.24, 0.30);
            if (tRail > 0.86) {
                railCol = mix(railCol, float3(0.04, 0.04, 0.05), (tRail - 0.86) / 0.14);
            }
            return float4(railCol, 1.0);
        }

        // Outer metallic bezel lip
        float bezelW = (u.showBezel > 0.5) ? u.bezelTotal : 0.0;
        float lipW = (u.showBezel > 0.5) ? u.bezelLip : 0.0;
        if (u.showBezel > 0.5 && dOuter > -lipW) {
            return float4(rimCol, 1.0);
        }

        // Cover screen active rect (inset by hingeRailW on spine, bezelW on outer/top/bottom)
        float railW = (u.showBezel > 0.5) ? u.hingeRailW : 0.0;
        float screenMinX = -u.halfW + bezelW;
        float screenMaxX = -railW - lipW * 0.5;
        float screenMinY = -u.halfH + bezelW;
        float screenMaxY = u.halfH - bezelW;
        float su = (screenMaxX - in.localXY.x) / max(0.0001, screenMaxX - screenMinX);
        float sv = (screenMaxY - in.localXY.y) / max(0.0001, screenMaxY - screenMinY);

        float dScreen = dOuter + bezelW;
        float screenMask = 1.0 - smoothstep(-aa, aa, dScreen);
        if (su < 0.0 || su > 1.0 || sv < 0.0 || sv > 1.0) {
            screenMask = 0.0;
        }

        // Studio Fresnel cover glass reflection (matches x86sim AFS)
        float3 glassRefl = studioIbl(R, 0.0) * (0.04 + 0.96 * fr) * 0.28;
        float3 glassCol = srgbColor(float3(0.004, 0.004, 0.006) + glassRefl);

        float3 coverScreen = glassCol;
        if (u.outerAlpha > 0.005 && screenMask > 0.001) {
            float3 texCol;
            if (u.hasOuterTex > 0.5) {
                texCol = outerTex.sample(samp, clamp(float2(su, sv), float2(0.0), float2(1.0))).rgb;
            } else {
                float2 rightHalfUv = applyRotUv(clamp(float2(0.5 + su * 0.5, sv), float2(0.0), float2(1.0)), u.innerRotMode);
                texCol = innerTex.sample(samp, rightHalfUv).rgb;
            }
            float3 litPic = srgbColor(linColor(texCol) + glassRefl * 0.65);
            coverScreen = mix(glassCol, litPic, u.outerAlpha);
        }
        float3 bezelCol = srgbColor(float3(0.003, 0.003, 0.005) + glassRefl * 0.55);
        float3 col = mix(bezelCol, coverScreen, screenMask);
        return float4(col, 1.0);
    }

    // Mat 0: Inner Display Front Face (Curved flexible OLED across both halves)
    bool isLeft = (side > 0.5);
    float dOuter = sdRoundedHalf(in.localXY, u.halfW, u.halfH, u.cornerR, 0.0, isLeft);
    if (dOuter > 0.001) {
        discard_fragment();
    }
    float aa = max(0.0015, fwidth(dOuter) * 1.25);
    float bezelW = (u.showBezel > 0.5) ? u.bezelTotal : 0.0;
    float lipW = (u.showBezel > 0.5) ? u.bezelLip : 0.0;

    float distSpine = abs(in.localXY.x);
    float distOuterX = u.halfW - distSpine;
    float distOuterY = u.halfH - abs(in.localXY.y);
    float distToOuterEdge = min(distOuterX, distOuterY);

    float dEdgeOuter = (distOuterX < u.cornerR && distOuterY < u.cornerR)
        ? dOuter
        : -distToOuterEdge;

    // Metallic outer titanium lip on top/bottom/outer edges (never on spine!)
    if (u.showBezel > 0.5 && dEdgeOuter > -lipW) {
        return float4(pbrTitanium(N, V, float3(0.46, 0.47, 0.50), 0.92, 0.22, 0.35), 1.0);
    }

    float dScreen = dEdgeOuter + bezelW;
    float screenMask = 1.0 - smoothstep(-aa, aa, dScreen);

    float usableW = max(0.0001, u.halfW - bezelW);
    float usableH = max(0.0001, u.halfH - bezelW);
    float iu = 0.5 + clamp(in.localXY.x / usableW, -1.0, 1.0) * 0.5;
    float iv = 0.5 - clamp(in.localXY.y / usableH, -1.0, 1.0) * 0.5;
    float2 sampleUv = applyRotUv(float2(iu, iv), u.innerRotMode);
    float3 screenLin = linColor(innerTex.sample(samp, sampleUv).rgb);

    // Curved OLED crease ambient occlusion + x86sim Fresnel cover-glass studio reflection
    float sinFold = sin(u.foldRad);
    float creaseBand = exp(-pow(distSpine / max(0.001, u.halfW * 0.09), 1.8));
    float creaseAo = 1.0 - creaseBand * 0.22 * sinFold;
    float3 glassRefl = studioIbl(R, 0.0) * (0.04 + 0.96 * fr) * 0.26 * (0.15 + 0.85 * sinFold);
    float3 screenCol = srgbColor(screenLin * creaseAo + glassRefl);

    float3 bezelCol = srgbColor(float3(0.003, 0.003, 0.005) + glassRefl * 0.5);
    float3 finalCol = mix(bezelCol, screenCol, screenMask);
    return float4(finalCol, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct DuoFoldVertex {
    pos: [f32; 3],
    normal: [f32; 3],
    uv: [f32; 2],
    meta: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct DuoFoldUniforms {
    cos_r: f32,
    sin_r: f32,
    cos_l: f32,
    sin_l: f32,
    spine_x: f32,
    spine_z: f32,
    cam_d: f32,
    inv_stage_aspect: f32,
    half_w: f32,
    half_h: f32,
    thickness: f32,
    fold_rad: f32,
    outer_alpha: f32,
    show_bezel: f32,
    corner_r: f32,
    bezel_total: f32,
    bezel_lip: f32,
    hinge_rail_w: f32,
    has_outer_tex: f32,
    inner_rot_mode: f32,
    cos_roll: f32,
    sin_roll: f32,
}

fn push_quad(
    verts: &mut Vec<DuoFoldVertex>,
    a: DuoFoldVertex,
    b: DuoFoldVertex,
    c: DuoFoldVertex,
    d: DuoFoldVertex,
) {
    verts.push(a);
    verts.push(b);
    verts.push(c);
    verts.push(a);
    verts.push(c);
    verts.push(d);
}

/// Build the static 3D hinged iPhone Duo mesh in canonical half-panel coordinates:
///   - Right half (`side=0`): x in [0, +1], y in [-1, +1], z in [-1, 0]
///   - Hinge barrel (`side=2`): cylindrical spine at x=0, z in [-1, 0]
///   - Left half (`side=1`): x in [-1, 0], y in [-1, +1], z in [-1, 0]
/// Painter's order (Right -> Hinge -> Left) + analytic backface culling in fragment
/// shader produces exact 3D occlusion across all angles 0°..180° without a depth buffer.
fn build_duo_case_mesh() -> Vec<DuoFoldVertex> {
    let mut verts = Vec::with_capacity(2048);

    // Helper to build one half-body (front face, back face, 3D extruded rounded perimeter)
    let build_half = |verts: &mut Vec<DuoFoldVertex>, is_left: bool| {
        let side = if is_left { 1.0 } else { 0.0 };
        let sign = if is_left { -1.0f32 } else { 1.0f32 };

        // 1. Front face (z = 0, normal = +Z, matId = 0):
        //    Subdivide the inner hinge zone (|x| <= 0.085) into 8 smooth strips per half
        //    (16 total across the spine) so the flexible OLED curves smoothly like x86sim's V68.
        let x0 = if is_left { -1.0 } else { 0.0 };
        let x1 = if is_left { 0.0 } else { 1.0 };
        let hinge_zone = 0.085f32;
        let hinge_segs = 8usize;
        let mut xs: Vec<f32> = Vec::with_capacity(hinge_segs + 2);
        if is_left {
            xs.push(-1.0);
            for i in 0..=hinge_segs {
                xs.push(-hinge_zone * (1.0 - i as f32 / hinge_segs as f32));
            }
        } else {
            for i in 0..=hinge_segs {
                xs.push(hinge_zone * (i as f32 / hinge_segs as f32));
            }
            xs.push(1.0);
        }
        for pair in xs.windows(2) {
            let xa = pair[0];
            let xb = pair[1];
            let ua = (xa - x0) / (x1 - x0);
            let ub = (xb - x0) / (x1 - x0);
            push_quad(
                verts,
                DuoFoldVertex { pos: [xa, -1.0, 0.0], normal: [0.0, 0.0, 1.0], uv: [ua, 1.0], meta: [side, 0.0] },
                DuoFoldVertex { pos: [xb, -1.0, 0.0], normal: [0.0, 0.0, 1.0], uv: [ub, 1.0], meta: [side, 0.0] },
                DuoFoldVertex { pos: [xb,  1.0, 0.0], normal: [0.0, 0.0, 1.0], uv: [ub, 0.0], meta: [side, 0.0] },
                DuoFoldVertex { pos: [xa,  1.0, 0.0], normal: [0.0, 0.0, 1.0], uv: [ua, 0.0], meta: [side, 0.0] },
            );
        }

        // 2. Back face (z = -1, normal = -Z):
        //    Left half back face is the Cover Display (matId = 2);
        //    Right half back face is matte titanium housing (matId = 1, rarely seen).
        let back_mat = if is_left { 2.0 } else { 1.0 };
        push_quad(
            verts,
            DuoFoldVertex { pos: [x0, -1.0, -1.0], normal: [0.0, 0.0, -1.0], uv: [0.0, 0.5], meta: [side, back_mat] },
            DuoFoldVertex { pos: [x0,  1.0, -1.0], normal: [0.0, 0.0, -1.0], uv: [0.0, 0.5], meta: [side, back_mat] },
            DuoFoldVertex { pos: [x1,  1.0, -1.0], normal: [0.0, 0.0, -1.0], uv: [1.0, 0.5], meta: [side, back_mat] },
            DuoFoldVertex { pos: [x1, -1.0, -1.0], normal: [0.0, 0.0, -1.0], uv: [1.0, 0.5], meta: [side, back_mat] },
        );

        // 3. 3D Extruded Titanium Side Wall along top, outer rounded corners, outer edge, and bottom.
        //    Rounded corner radius in normalized local units (matches Xcode iPhone Duo outer bezel)
        let rx = 0.132f32;
        let ry = 0.095f32;
        let segs = 10usize;
        let mut ring: Vec<([f32; 2], [f32; 2])> = Vec::with_capacity(segs * 2 + 6);

        // Top straight edge (from spine toward outer corner)
        ring.push(([0.0, 1.0], [0.0, 1.0]));
        ring.push(([sign * (1.0 - rx), 1.0], [0.0, 1.0]));
        // Top-outer rounded corner arc
        for i in 1..=segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::FRAC_PI_2;
            let px = sign * ((1.0 - rx) + rx * a.sin());
            let py = (1.0 - ry) + ry * a.cos();
            let nx = sign * a.sin();
            let ny = a.cos();
            ring.push(([px, py], [nx, ny]));
        }
        // Bottom-outer rounded corner arc
        for i in 0..=segs {
            let a = (i as f32 / segs as f32) * std::f32::consts::FRAC_PI_2;
            let px = sign * ((1.0 - rx) + rx * a.cos());
            let py = -(1.0 - ry) - ry * a.sin();
            let nx = sign * a.cos();
            let ny = -a.sin();
            ring.push(([px, py], [nx, ny]));
        }
        // Bottom straight edge back to spine
        ring.push(([0.0, -1.0], [0.0, -1.0]));

        for w in ring.windows(2) {
            let ([p0x, p0y], [n0x, n0y]) = w[0];
            let ([p1x, p1y], [n1x, n1y]) = w[1];
            push_quad(
                verts,
                DuoFoldVertex { pos: [p0x, p0y, 0.0], normal: [n0x, n0y, 0.0], uv: [0.0, 0.0], meta: [side, 1.0] },
                DuoFoldVertex { pos: [p1x, p1y, 0.0], normal: [n1x, n1y, 0.0], uv: [1.0, 0.0], meta: [side, 1.0] },
                DuoFoldVertex { pos: [p1x, p1y, -1.0], normal: [n1x, n1y, 0.0], uv: [1.0, 1.0], meta: [side, 1.0] },
                DuoFoldVertex { pos: [p0x, p0y, -1.0], normal: [n0x, n0y, 0.0], uv: [0.0, 1.0], meta: [side, 1.0] },
            );
        }

        // 4. Right-edge Power / Touch ID side button (side = 0 only, protruding on +X)
        if !is_left {
            let bx0 = 1.0f32;
            let bx1 = 1.018f32;
            let by0 = 0.20f32;
            let by1 = 0.44f32;
            let bz0 = -0.18f32;
            let bz1 = -0.82f32;
            // Front cap (+Z)
            push_quad(
                verts,
                DuoFoldVertex { pos: [bx0, by0, bz0], normal: [0.0, 0.0, 1.0], uv: [0.0, 0.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx1, by0, bz0], normal: [0.0, 0.0, 1.0], uv: [1.0, 0.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx1, by1, bz0], normal: [0.0, 0.0, 1.0], uv: [1.0, 1.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx0, by1, bz0], normal: [0.0, 0.0, 1.0], uv: [0.0, 1.0], meta: [0.0, 4.0] },
            );
            // Outer face (+X)
            push_quad(
                verts,
                DuoFoldVertex { pos: [bx1, by0, bz0], normal: [1.0, 0.0, 0.0], uv: [0.0, 0.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx1, by0, bz1], normal: [1.0, 0.0, 0.0], uv: [0.0, 1.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx1, by1, bz1], normal: [1.0, 0.0, 0.0], uv: [1.0, 1.0], meta: [0.0, 4.0] },
                DuoFoldVertex { pos: [bx1, by1, bz0], normal: [1.0, 0.0, 0.0], uv: [1.0, 0.0], meta: [0.0, 4.0] },
            );
        }
    };

    // Draw order: Right half first (always behind/beside Left half)
    build_half(&mut verts, false);

    // Cylindrical titanium hinge barrel along x=0 (side = 2, matId = 3)
    let h_segs = 8usize;
    let hr = 0.022f32;
    let hz_center = -0.5f32;
    for i in 0..h_segs {
        let a0 = std::f32::consts::FRAC_PI_2 + (i as f32 / h_segs as f32) * std::f32::consts::PI;
        let a1 = std::f32::consts::FRAC_PI_2 + ((i + 1) as f32 / h_segs as f32) * std::f32::consts::PI;
        let x0 = hr * a0.cos();
        let z0 = hz_center + 0.5 * a0.sin();
        let x1 = hr * a1.cos();
        let z1 = hz_center + 0.5 * a1.sin();
        let n0 = [a0.cos(), 0.0, a0.sin()];
        let n1 = [a1.cos(), 0.0, a1.sin()];
        push_quad(
            &mut verts,
            DuoFoldVertex { pos: [x0, -0.985, z0], normal: n0, uv: [0.0, 0.0], meta: [2.0, 3.0] },
            DuoFoldVertex { pos: [x1, -0.985, z1], normal: n1, uv: [1.0, 0.0], meta: [2.0, 3.0] },
            DuoFoldVertex { pos: [x1,  0.985, z1], normal: n1, uv: [1.0, 1.0], meta: [2.0, 3.0] },
            DuoFoldVertex { pos: [x0,  0.985, z0], normal: n0, uv: [0.0, 1.0], meta: [2.0, 3.0] },
        );
    }

    // Left half last (swings in front of Right half across all 0°..180°)
    build_half(&mut verts, true);

    verts
}

struct DuoFoldRenderer {
    pipeline: RenderPipelineState,
    sampler: SamplerState,
    vertex_buffer: Buffer,
    vertex_count: u32,
    output_texture: Option<Texture>,
    output_extent: (u32, u32),
}

impl DuoFoldRenderer {
    fn new(device: &Device) -> Result<Self, String> {
        let air = crate::msl_compiler::compile_msl_to_air(DUO_FOLD_MSL)
            .map_err(|e| format!("duo fold MSL compile failed: {e}"))?;
        let compiled = metal2vulkan::library::Library::from_air(&air)
            .map_err(|e| format!("duo fold AIR parse failed: {e}"))?;
        let library = device.new_library_with_compile_library(compiled);
        let vert_fn = library
            .new_function_with_name("duoFoldVert")
            .map_err(|e| format!("missing duoFoldVert: {e}"))?;
        let frag_fn = library
            .new_function_with_name("duoFoldFrag")
            .map_err(|e| format!("missing duoFoldFrag: {e}"))?;

        let mut vd = VertexDescriptor::new();
        vd.attributes.insert(0, VertexAttributeDescriptor::new(VertexFormat::Float3, 0, 0));
        vd.attributes.insert(1, VertexAttributeDescriptor::new(VertexFormat::Float3, 12, 0));
        vd.attributes.insert(2, VertexAttributeDescriptor::new(VertexFormat::Float2, 24, 0));
        vd.attributes.insert(3, VertexAttributeDescriptor::new(VertexFormat::Float2, 32, 0));
        let mut layout =
            VertexBufferLayoutDescriptor::new(Some(std::mem::size_of::<DuoFoldVertex>() as u32));
        layout.step_function = VertexStepFunction::PerVertex;
        layout.step_rate = 1;
        vd.layouts.insert(0, layout);

        let mut desc = RenderPipelineDescriptor::new(StageSource::Function(
            vert_fn.function_descriptor(),
        ));
        desc.fragment = Some(StageSource::Function(frag_fn.function_descriptor()));
        desc.vertex_descriptor = Some(vd);
        desc.color_attachments[0] = Some(ColorAttachmentDescriptor::new(PixelFormat::BGRA8Unorm));

        let pipeline = device
            .new_render_pipeline_state(&desc, &PipelineOptions::default())
            .map_err(|e| format!("duo fold pipeline create failed: {e}"))?;

        let mut sdesc = SamplerDescriptor::new();
        sdesc.min_filter = SamplerMinMagFilter::Linear;
        sdesc.mag_filter = SamplerMinMagFilter::Linear;
        sdesc.mip_filter = SamplerMipFilter::NotMipmapped;
        sdesc.s_address_mode = SamplerAddressMode::ClampToEdge;
        sdesc.t_address_mode = SamplerAddressMode::ClampToEdge;
        sdesc.normalized_coordinates = true;
        let sampler = device
            .new_sampler_state(&sdesc)
            .map_err(|e| format!("duo fold sampler create failed: {e}"))?;

        let verts = build_duo_case_mesh();
        let vertex_count = verts.len() as u32;
        let vbytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                verts.as_ptr() as *const u8,
                verts.len() * std::mem::size_of::<DuoFoldVertex>(),
            )
        };
        let vertex_buffer = device
            .new_buffer_with_bytes(vbytes, ResourceOptions::shared())
            .map_err(|e| format!("duo fold vertex buffer failed: {e}"))?;

        Ok(Self {
            pipeline,
            sampler,
            vertex_buffer,
            vertex_count,
            output_texture: None,
            output_extent: (0, 0),
        })
    }

    fn render_fold(
        &mut self,
        device: &Device,
        queue: &CommandQueue,
        inner_tex: &Texture,
        outer_tex: Option<&Texture>,
        dst_w: u32,
        dst_h: u32,
        angle_deg: f32,
        inner_rot_deg: u32,
    ) -> Result<Texture, String> {
        let w = dst_w.max(64);
        let h = dst_h.max(64);
        if self.output_extent != (w, h) || self.output_texture.is_none() {
            let mut tdesc = TextureDescriptor::texture_2d(
                PixelFormat::BGRA8Unorm,
                u64::from(w),
                u64::from(h),
                false,
            );
            tdesc.usage = TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ;
            tdesc.resource_options = ResourceOptions::private();
            let tex = device
                .new_texture(&tdesc)
                .map_err(|e| format!("duo fold rt alloc failed: {e}"))?;
            self.output_texture = Some(tex);
            self.output_extent = (w, h);
        }
        let dst = self.output_texture.as_ref().expect("rt allocated").clone();

        let angle = angle_deg.clamp(0.0, 180.0);
        let t_open = angle / 180.0;
        let hinge_rad = angle.to_radians();
        let fold_rad = (180.0 - angle).to_radians();

        // Exact Xcode DeviceHub kinematics:
        // - Right half gently counter-tilts inward (peak 14° at 90°, 0° at folded & unfolded)
        // - Left half swings forward by (fold - rightTilt) so interior angle == hingeAngle
        let right_tilt = 0.24435 * fold_rad.sin(); // 14 deg
        let left_angle = fold_rad - right_tilt;

        // Compute world-space halfW / halfH in isotropic NDC units (Y in [-1, +1], X in [-stageAspect, +stageAspect])
        let stage_aspect = (w as f32) / (h as f32);
        // Unfolded iPhone Duo is ALWAYS wide landscape (951x669 pt = 1.4215,
        // measured 531/379 = 1.4011 in Xcode DeviceHub); folded outer case is portrait (0.7222).
        let open_aspect = 1.4215f32;
        let closed_aspect = 0.7222f32;

        // Leave 7% margin so 3D perspective expansion (+4.5% at 90°) never clips.
        // Note: Y spans [-half_h, +half_h] (total height = 2 * half_h),
        // while each half's X spans [0, half_w] (1-half width = half_w, 2-half width = 2 * half_w).
        // When the host XComponent is portrait (stage_aspect < 1.0), smoothly roll the 3D Duo
        // 0° -> 90° CW as it unfolds so the wide 2853x2007 inner screen fills the portrait screen;
        // when the host phone itself rotates to landscape (stage_aspect >= 1.0), roll stays 0°.
        let show_bezel = crate::darwin::iokit_sim::duo_show_bezel();
        let pad = if show_bezel { 0.88f32 } else { 0.97f32 };
        let portrait_host = stage_aspect < 1.0;
        let t_roll = t_open * t_open * (3.0 - 2.0 * t_open);
        let roll_rad = if portrait_host {
            std::f32::consts::FRAC_PI_2 * t_roll
        } else {
            0.0
        };
        let cos_roll = roll_rad.cos();
        let sin_roll = roll_rad.sin();

        let open_half_h = if portrait_host {
            (pad * stage_aspect).min(pad / open_aspect)
        } else {
            pad.min((pad * stage_aspect) / open_aspect)
        };
        let open_half_w = open_half_h * open_aspect;
        let closed_half_h = pad.min((pad * stage_aspect) / closed_aspect);
        let closed_half_w = 2.0 * closed_half_h * closed_aspect;

        let half_w = closed_half_w + (open_half_w - closed_half_w) * t_open;
        let half_h = closed_half_h + (open_half_h - closed_half_h) * t_open;

        // Spine glides smoothly from -half_w/2 (centered closed) to 0 (centered unfolded)
        let u_glide = 0.5 * (1.0 - hinge_rad.cos());
        let spine_x = -half_w * 0.5 * (1.0 - u_glide);
        let spine_z = -half_w * 0.14 * fold_rad.sin();
        let cam_d = 4.2f32;
        let thickness = if show_bezel { half_w * 0.068 } else { 0.002 };

        // Bezel & corner metrics proportional to physical iPhone Duo dimensions
        let corner_r = if show_bezel { half_w * 0.132 } else { half_w * 0.055 };
        let bezel_total = if show_bezel { half_w * 0.036 } else { 0.0 };
        let bezel_lip = if show_bezel { half_w * 0.011 } else { 0.0 };
        let hinge_rail_w = if show_bezel { half_w * 0.032 } else { 0.0 };

        // Cover display fades from full live screen at 0° to glossy black cover glass as it swings open (2°..28°).
        // When outer_tex is absent (live fold from unfolded), the shader projects the right half of inner_tex.
        let outer_alpha = (1.0 - ((angle - 2.0) / 24.0).clamp(0.0, 1.0)).powf(1.4);
        // On a portrait host (roll = 90° CW), apply an inverse 270° UV rotation so the
        // native 2007x2853 portrait inner panel displays upright edge-to-edge; on a landscape
        // host (roll = 0°), use inner_rot_deg directly.
        let effective_inner_rot = if portrait_host {
            (inner_rot_deg + 270) % 360
        } else {
            inner_rot_deg % 360
        };
        let inner_rot_mode = match effective_inner_rot {
            90 => 1.0,
            180 => 2.0,
            270 => 3.0,
            _ => 0.0,
        };

        // Publish exact normalized touch rect [u0, v0, u1, v1] inside XComponent so touches stay 1:1.
        // Under portrait_host (roll=90° CW + uv_rot=270°), screen (nx, ny) maps directly to
        // portrait digitizer space (touch_rot = inner_rot_deg % 360 = 0 in portrait).
        crate::darwin::iokit_sim::set_duo_touch_rotation(if angle <= 2.0 {
            0
        } else {
            inner_rot_deg % 360
        });
        if angle <= 2.0 {
            let s = cam_d / (cam_d - thickness);
            let u0 = 0.5 + ((spine_x + hinge_rail_w) * s / stage_aspect) * 0.5;
            let u1 = 0.5 + ((spine_x + half_w - bezel_total) * s / stage_aspect) * 0.5;
            let v0 = 0.5 - ((half_h - bezel_total) * s) * 0.5;
            let v1 = 0.5 - ((-half_h + bezel_total) * s) * 0.5;
            crate::darwin::iokit_sim::set_duo_touch_rect(u0, v0, u1, v1);
        } else if portrait_host {
            // Rolled 90° CW: rx = wy, ry = -wx
            let u0 = 0.5 - ((half_h - bezel_total) / stage_aspect) * 0.5;
            let u1 = 0.5 + ((half_h - bezel_total) / stage_aspect) * 0.5;
            let v0 = 0.5 - (half_w - bezel_total) * 0.5;
            let v1 = 0.5 + (half_w - bezel_total) * 0.5;
            crate::darwin::iokit_sim::set_duo_touch_rect(u0, v0, u1, v1);
        } else {
            let u0 = 0.5 + ((-half_w + bezel_total) / stage_aspect) * 0.5;
            let u1 = 0.5 + ((half_w - bezel_total) / stage_aspect) * 0.5;
            let v0 = 0.5 - (half_h - bezel_total) * 0.5;
            let v1 = 0.5 - (-half_h + bezel_total) * 0.5;
            crate::darwin::iokit_sim::set_duo_touch_rect(u0, v0, u1, v1);
        }

        let uniforms = DuoFoldUniforms {
            cos_r: right_tilt.cos(),
            sin_r: right_tilt.sin(),
            cos_l: left_angle.cos(),
            sin_l: left_angle.sin(),
            spine_x,
            spine_z,
            cam_d,
            inv_stage_aspect: 1.0 / stage_aspect.max(0.01),
            half_w,
            half_h,
            thickness,
            fold_rad,
            outer_alpha,
            show_bezel: if show_bezel { 1.0 } else { 0.0 },
            corner_r,
            bezel_total,
            bezel_lip,
            hinge_rail_w,
            has_outer_tex: if outer_tex.is_some() { 1.0 } else { 0.0 },
            inner_rot_mode,
            cos_roll,
            sin_roll,
        };
        let ubytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                &uniforms as *const DuoFoldUniforms as *const u8,
                std::mem::size_of::<DuoFoldUniforms>(),
            )
        };

        let mut pass = RenderPassDescriptor::new();
        pass.color_attachments[0].texture = Some(dst.clone());
        pass.color_attachments[0].load_action = LoadAction::Clear;
        pass.color_attachments[0].store_action = StoreAction::Store;
        // Clear to exact Xcode DeviceHub canvas backdrop #1B1A23 (RGB 27, 26, 35)
        pass.color_attachments[0].clear_color =
            ClearColor::new(27.0 / 255.0, 26.0 / 255.0, 35.0 / 255.0, 1.0);

        let cmd = queue.command_buffer().map_err(|e| e.to_string())?;
        let mut enc = cmd.render_command_encoder(&pass).map_err(|e| e.to_string())?;
        enc.set_render_pipeline_state(&self.pipeline)
            .map_err(|e| e.to_string())?;
        enc.set_viewport(Viewport {
            origin_x: 0.0,
            origin_y: 0.0,
            width: w as f64,
            height: h as f64,
            znear: 0.0,
            zfar: 1.0,
        })
        .map_err(|e| e.to_string())?;
        enc.set_cull_mode(CullMode::None);
        enc.set_vertex_buffer(Some(&self.vertex_buffer), 0, 0)
            .map_err(|e| e.to_string())?;
        enc.set_vertex_bytes(ubytes, 1).map_err(|e| e.to_string())?;
        enc.set_fragment_bytes(ubytes, 1)
            .map_err(|e| e.to_string())?;
        enc.set_fragment_texture(Some(inner_tex), 0)
            .map_err(|e| e.to_string())?;
        enc.set_fragment_texture(Some(outer_tex.unwrap_or(inner_tex)), 1)
            .map_err(|e| e.to_string())?;
        enc.set_fragment_sampler_state(Some(&self.sampler), 0)
            .map_err(|e| e.to_string())?;
        enc.draw_primitives(PrimitiveType::Triangle, 0, self.vertex_count, 1, 0)
            .map_err(|e| e.to_string())?;
        enc.end_encoding().map_err(|e| e.to_string())?;
        cmd.commit().map_err(|e| e.to_string())?;
        Ok(dst)
    }
}

/// Fullscreen GPU BGRA8 -> RGBA8 blit pass for swapchains that only expose
/// `VK_FORMAT_R8G8B8A8_UNORM`. Renders into a per-slot `RGBA8Unorm` texture of
/// exact swapchain extent so `PresentCore` can use hardware `vkCmdCopyImage`
/// instead of `vkCmdBlitImage` (which fails to compile its internal GLSL shader
/// on Huawei Maleoon / HM_GPU with `S0001: No matching overload for function 'clamp'`).
const RGBA_BLIT_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct BlitVertexIn {
    float2 pos [[attribute(0)]];
    float2 uv [[attribute(1)]];
};

struct BlitVertexOut {
    float4 position [[position]];
    float2 uv [[user(locn0)]];
};

struct BlitUniforms {
    float rotMode;
    float pad0;
    float pad1;
    float pad2;
};

vertex BlitVertexOut rgbaBlitVert(
    BlitVertexIn in [[stage_in]],
    constant BlitUniforms& u [[buffer(1)]]
) {
    BlitVertexOut out;
    out.position = float4(in.pos.x, in.pos.y, 0.0, 1.0);
    if (u.rotMode > 2.5) {
        // 270 deg CW (90 deg CCW)
        out.uv = float2(1.0 - in.uv.y, in.uv.x);
    } else if (u.rotMode > 1.5) {
        // 180 deg
        out.uv = float2(1.0 - in.uv.x, 1.0 - in.uv.y);
    } else if (u.rotMode > 0.5) {
        // 90 deg CW
        out.uv = float2(in.uv.y, 1.0 - in.uv.x);
    } else {
        out.uv = in.uv;
    }
    return out;
}

fragment float4 rgbaBlitFrag(
    BlitVertexOut in [[stage_in]],
    texture2d<float> srcTex [[texture(0)]],
    sampler samp [[sampler(0)]]
) {
    return srcTex.sample(samp, in.uv);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct BlitVertex {
    pos: [f32; 2],
    uv: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BlitUniforms {
    rot_mode: f32,
    pad: [f32; 3],
}

struct RgbaBlitRenderer {
    pipeline: RenderPipelineState,
    sampler: SamplerState,
    vertex_buffer: Buffer,
    output_textures: [Option<Texture>; MAX_IN_FLIGHT],
    output_extent: (u32, u32),
}

impl RgbaBlitRenderer {
    fn new(device: &Device) -> Result<Self, String> {
        let air = crate::msl_compiler::compile_msl_to_air(RGBA_BLIT_MSL)
            .map_err(|e| format!("rgba blit MSL compile failed: {e}"))?;
        let compiled = metal2vulkan::library::Library::from_air(&air)
            .map_err(|e| format!("rgba blit AIR parse failed: {e}"))?;
        let library = device.new_library_with_compile_library(compiled);
        let vert_fn = library
            .new_function_with_name("rgbaBlitVert")
            .map_err(|e| format!("missing rgbaBlitVert: {e}"))?;
        let frag_fn = library
            .new_function_with_name("rgbaBlitFrag")
            .map_err(|e| format!("missing rgbaBlitFrag: {e}"))?;

        let mut vd = VertexDescriptor::new();
        vd.attributes.insert(
            0,
            VertexAttributeDescriptor::new(VertexFormat::Float2, 0, 0),
        );
        vd.attributes.insert(
            1,
            VertexAttributeDescriptor::new(VertexFormat::Float2, 8, 0),
        );
        let mut layout =
            VertexBufferLayoutDescriptor::new(Some(std::mem::size_of::<BlitVertex>() as u32));
        layout.step_function = VertexStepFunction::PerVertex;
        layout.step_rate = 1;
        vd.layouts.insert(0, layout);

        let mut desc = RenderPipelineDescriptor::new(StageSource::Function(
            vert_fn.function_descriptor(),
        ));
        desc.fragment = Some(StageSource::Function(frag_fn.function_descriptor()));
        desc.vertex_descriptor = Some(vd);
        desc.color_attachments[0] = Some(ColorAttachmentDescriptor::new(PixelFormat::RGBA8Unorm));

        let pipeline = device
            .new_render_pipeline_state(&desc, &PipelineOptions::default())
            .map_err(|e| format!("rgba blit pipeline create failed: {e}"))?;

        let mut sdesc = SamplerDescriptor::new();
        sdesc.min_filter = SamplerMinMagFilter::Linear;
        sdesc.mag_filter = SamplerMinMagFilter::Linear;
        sdesc.mip_filter = SamplerMipFilter::NotMipmapped;
        sdesc.s_address_mode = SamplerAddressMode::ClampToEdge;
        sdesc.t_address_mode = SamplerAddressMode::ClampToEdge;
        sdesc.normalized_coordinates = true;
        let sampler = device
            .new_sampler_state(&sdesc)
            .map_err(|e| format!("rgba blit sampler create failed: {e}"))?;

        let verts: [BlitVertex; 6] = [
            BlitVertex { pos: [-1.0, -1.0], uv: [0.0, 1.0] },
            BlitVertex { pos: [ 1.0, -1.0], uv: [1.0, 1.0] },
            BlitVertex { pos: [ 1.0,  1.0], uv: [1.0, 0.0] },
            BlitVertex { pos: [-1.0, -1.0], uv: [0.0, 1.0] },
            BlitVertex { pos: [ 1.0,  1.0], uv: [1.0, 0.0] },
            BlitVertex { pos: [-1.0,  1.0], uv: [0.0, 0.0] },
        ];
        let vbytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                verts.as_ptr() as *const u8,
                std::mem::size_of_val(&verts),
            )
        };
        let vertex_buffer = device
            .new_buffer_with_bytes(vbytes, ResourceOptions::shared())
            .map_err(|e| format!("rgba blit vertex buffer failed: {e}"))?;

        Ok(Self {
            pipeline,
            sampler,
            vertex_buffer,
            output_textures: std::array::from_fn(|_| None),
            output_extent: (0, 0),
        })
    }

    fn blit_to_rgba(
        &mut self,
        device: &Device,
        queue: &CommandQueue,
        src: &Texture,
        dst_w: u32,
        dst_h: u32,
        slot: usize,
        rot_deg: u32,
        #[cfg_attr(target_os = "android", allow(unused_variables))]
        signal_sem: Option<vk::Semaphore>,
    ) -> Result<(Texture, CommandBuffer), String> {
        if dst_w == 0 || dst_h == 0 {
            return Err("rgba blit zero extent".to_owned());
        }
        if self.output_extent != (dst_w, dst_h) {
            for t in &mut self.output_textures {
                *t = None;
            }
            self.output_extent = (dst_w, dst_h);
        }
        if self.output_textures[slot].is_none() {
            let mut tdesc = TextureDescriptor::texture_2d(
                PixelFormat::RGBA8Unorm,
                u64::from(dst_w),
                u64::from(dst_h),
                false,
            );
            tdesc.usage = TextureUsage::RENDER_TARGET | TextureUsage::SHADER_READ;
            tdesc.resource_options = ResourceOptions::private();
            let tex = device
                .new_texture(&tdesc)
                .map_err(|e| format!("rgba blit rt alloc failed: {e}"))?;
            self.output_textures[slot] = Some(tex);
        }
        let dst = self.output_textures[slot].as_ref().expect("rt allocated").clone();

        let rot_mode = match rot_deg % 360 {
            90 => 1.0,
            180 => 2.0,
            270 => 3.0,
            _ => 0.0,
        };
        let uniforms = BlitUniforms {
            rot_mode,
            pad: [0.0; 3],
        };
        let ubytes: &[u8] = unsafe {
            std::slice::from_raw_parts(
                &uniforms as *const BlitUniforms as *const u8,
                std::mem::size_of::<BlitUniforms>(),
            )
        };

        let raw_w = src.width().max(1) as f64;
        let raw_h = src.height().max(1) as f64;
        let (src_w, src_h) = if rot_deg % 180 == 90 {
            (raw_h, raw_w)
        } else {
            (raw_w, raw_h)
        };
        let dst_wf = f64::from(dst_w);
        let dst_hf = f64::from(dst_h);
        let src_aspect = src_w / src_h;
        let dst_aspect = dst_wf / dst_hf;
        let aspect_mismatch = (src_aspect - dst_aspect).abs() / dst_aspect.max(1e-6) > 0.03;
        let (vp_x, vp_y, vp_w, vp_h) = if aspect_mismatch {
            if src_aspect > dst_aspect {
                let h = (dst_wf / src_aspect).max(1.0);
                (0.0, (dst_hf - h) * 0.5, dst_wf, h)
            } else {
                let w = (dst_hf * src_aspect).max(1.0);
                ((dst_wf - w) * 0.5, 0.0, w, dst_hf)
            }
        } else {
            (0.0, 0.0, dst_wf, dst_hf)
        };

        let cmd = queue.command_buffer().map_err(|e| e.to_string())?;
        let mut rpd = RenderPassDescriptor::new();
        rpd.color_attachments[0].texture = Some(dst.clone());
        if aspect_mismatch {
            rpd.color_attachments[0].load_action = LoadAction::Clear;
            rpd.color_attachments[0].clear_color = ClearColor::new(0.0, 0.0, 0.0, 1.0);
        } else {
            rpd.color_attachments[0].load_action = LoadAction::DontCare;
        }
        rpd.color_attachments[0].store_action = StoreAction::Store;
        let mut enc = cmd.render_command_encoder(&rpd).map_err(|e| e.to_string())?;
        enc.set_render_pipeline_state(&self.pipeline)
            .map_err(|e| e.to_string())?;
        enc.set_viewport(Viewport {
            origin_x: vp_x,
            origin_y: vp_y,
            width: vp_w,
            height: vp_h,
            znear: 0.0,
            zfar: 1.0,
        })
        .map_err(|e| e.to_string())?;
        enc.set_cull_mode(CullMode::None);
        enc.set_vertex_buffer(Some(&self.vertex_buffer), 0, 0)
            .map_err(|e| e.to_string())?;
        enc.set_vertex_bytes(ubytes, 1).map_err(|e| e.to_string())?;
        enc.set_fragment_texture(Some(src), 0)
            .map_err(|e| e.to_string())?;
        enc.set_fragment_sampler_state(Some(&self.sampler), 0)
            .map_err(|e| e.to_string())?;
        enc.draw_primitives(PrimitiveType::Triangle, 0, 6, 1, 0)
            .map_err(|e| e.to_string())?;
        enc.end_encoding().map_err(|e| e.to_string())?;
        #[cfg(not(target_os = "android"))]
        if let Some(sem) = signal_sem {
            unsafe { cmd.encode_signal_vk_semaphore(sem) }.map_err(|e| e.to_string())?;
        }
        cmd.commit().map_err(|e| e.to_string())?;
        Ok((dst, cmd))
    }
}

pub struct OhosSwapchain {
    device: Device,
    extent: vk::Extent2D,
    needs_blit: bool,
    staging_textures: [Option<Texture>; MAX_IN_FLIGHT],
    staging_extent: (u32, u32),
    duo_fold_renderer: Option<DuoFoldRenderer>,
    duo_fold_init_failed: bool,
    rgba_blit_renderer: Option<RgbaBlitRenderer>,
    rgba_blit_init_failed: bool,
    #[cfg_attr(target_os = "android", allow(dead_code))]
    src_ready_semaphores: [vk::Semaphore; MAX_IN_FLIGHT],
    shared: Arc<(Mutex<WorkerShared>, Condvar)>,
    worker: Option<JoinHandle<()>>,
    frame_slot: usize,
    destroyed: bool,
}

impl OhosSwapchain {
    unsafe fn create(
        device: &Device,
        queue: &CommandQueue,
        native_window: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<(Self, String), String> {
        if native_window.is_null() || width == 0 || height == 0 {
            return Err("invalid native window or surface extent".to_owned());
        }
        if !device.enables_extension(c"VK_KHR_swapchain") {
            return Err("VK_KHR_swapchain is not enabled on this Vulkan device".to_owned());
        }

        let handles = unsafe { device.raw() };
        let vk_instance = handles.instance.handle();
        let vk_device = handles.device;
        let physical = handles.physical_device;

        let create_surface_fn = unsafe {
            handles
                .entry
                .get_instance_proc_addr(vk_instance, CREATE_SURFACE_PROC_NAME.as_ptr())
        };
        let Some(raw_fn) = create_surface_fn else {
            return Err(format!(
                "{} entry point not available",
                CREATE_SURFACE_PROC_NAME.to_string_lossy()
            ));
        };
        let create_surface_ohos: PfnVkCreateSurfaceOhos = unsafe { std::mem::transmute(raw_fn) };

        let surface_info = SurfaceCreateInfoOhos {
            s_type: vk::StructureType::from_raw(VK_STRUCTURE_TYPE_SURFACE_CREATE_INFO_PLATFORM),
            p_next: ptr::null(),
            flags: 0,
            window: native_window,
        };
        let mut surface = vk::SurfaceKHR::null();
        let surface_res =
            unsafe { create_surface_ohos(vk_instance, &surface_info, ptr::null(), &mut surface) };
        if surface_res != vk::Result::SUCCESS || surface == vk::SurfaceKHR::null() {
            return Err(format!(
                "{} failed: {surface_res:?}",
                CREATE_SURFACE_PROC_NAME.to_string_lossy()
            ));
        }

        let surface_loader = ash::khr::surface::Instance::new(handles.entry, handles.instance);
        let cleanup_surface = |msg: String| -> Result<(Self, String), String> {
            unsafe { surface_loader.destroy_surface(surface, None) };
            Err(msg)
        };

        let queue_family = unsafe { queue.with_vk_queue(|_, family| family) };
        let supported = unsafe {
            surface_loader.get_physical_device_surface_support(physical, queue_family, surface)
        }
        .map_err(|e| format!("get_physical_device_surface_support failed: {e:?}"));
        match supported {
            Ok(true) => {}
            Ok(false) => {
                return cleanup_surface(format!(
                    "queue family {queue_family} does not support presenting to {PLATFORM_SURFACE_EXT}"
                ));
            }
            Err(err) => return cleanup_surface(err),
        }

        let caps = match unsafe {
            surface_loader.get_physical_device_surface_capabilities(physical, surface)
        } {
            Ok(caps) => caps,
            Err(e) => {
                return cleanup_surface(format!(
                    "get_physical_device_surface_capabilities failed: {e:?}"
                ));
            }
        };
        if !caps
            .supported_usage_flags
            .contains(vk::ImageUsageFlags::TRANSFER_DST)
        {
            return cleanup_surface(format!(
                "swapchain lacks TRANSFER_DST usage (supported={:?})",
                caps.supported_usage_flags
            ));
        }

        let formats = match unsafe {
            surface_loader.get_physical_device_surface_formats(physical, surface)
        } {
            Ok(formats) => formats,
            Err(e) => {
                return cleanup_surface(format!(
                    "get_physical_device_surface_formats failed: {e:?}"
                ));
            }
        };
        let Some(chosen) = choose_surface_format(&formats) else {
            return cleanup_surface(format!("no supported BGRA8/RGBA8 UNORM format in {formats:?}"));
        };

        let modes = unsafe {
            surface_loader
                .get_physical_device_surface_present_modes(physical, surface)
                .unwrap_or_else(|_| vec![vk::PresentModeKHR::FIFO])
        };
        let present_mode = choose_present_mode(&modes);
        let raw_extent = choose_extent(&caps, width, height);
        let pre_transform = if caps
            .supported_transforms
            .contains(vk::SurfaceTransformFlagsKHR::IDENTITY)
        {
            vk::SurfaceTransformFlagsKHR::IDENTITY
        } else {
            caps.current_transform
        };
        let rotated_90_270 = pre_transform.intersects(
            vk::SurfaceTransformFlagsKHR::ROTATE_90
                | vk::SurfaceTransformFlagsKHR::ROTATE_270,
        );
        let extent = if rotated_90_270 && raw_extent.width > raw_extent.height {
            vk::Extent2D {
                width: raw_extent
                    .height
                    .clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                height: raw_extent
                    .width
                    .clamp(caps.min_image_extent.height, caps.max_image_extent.height),
            }
        } else {
            raw_extent
        };
        if extent.width == 0 || extent.height == 0 {
            return cleanup_surface("swapchain extent is zero".to_owned());
        }
        let image_count = choose_image_count(&caps);
        let composite_alpha = choose_composite_alpha(caps.supported_composite_alpha);
        let image_usage = vk::ImageUsageFlags::TRANSFER_DST
            | (caps.supported_usage_flags & vk::ImageUsageFlags::COLOR_ATTACHMENT);

        let swapchain_loader = device
            .with_loader_word(|| ash::khr::swapchain::Device::new(handles.instance, vk_device));
        let create_info = vk::SwapchainCreateInfoKHR::default()
            .surface(surface)
            .min_image_count(image_count)
            .image_format(chosen.format.format)
            .image_color_space(chosen.format.color_space)
            .image_extent(extent)
            .image_array_layers(1)
            .image_usage(image_usage)
            .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
            .pre_transform(pre_transform)
            .composite_alpha(composite_alpha)
            .present_mode(present_mode)
            .clipped(true);

        let swapchain = match device
            .with_loader_word(|| unsafe { swapchain_loader.create_swapchain(&create_info, None) })
        {
            Ok(sc) => sc,
            Err(e) => return cleanup_surface(format!("vkCreateSwapchainKHR failed: {e:?}")),
        };

        let images = match unsafe { swapchain_loader.get_swapchain_images(swapchain) } {
            Ok(imgs) if !imgs.is_empty() => imgs,
            Ok(_) => {
                unsafe {
                    swapchain_loader.destroy_swapchain(swapchain, None);
                    surface_loader.destroy_surface(surface, None);
                }
                return Err("swapchain returned zero images".to_owned());
            }
            Err(e) => {
                unsafe {
                    swapchain_loader.destroy_swapchain(swapchain, None);
                    surface_loader.destroy_surface(surface, None);
                }
                return Err(format!("vkGetSwapchainImagesKHR failed: {e:?}"));
            }
        };

        let pool_info = vk::CommandPoolCreateInfo::default()
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
            .queue_family_index(queue_family);
        let command_pool = match unsafe { vk_device.create_command_pool(&pool_info, None) } {
            Ok(pool) => pool,
            Err(e) => {
                unsafe {
                    swapchain_loader.destroy_swapchain(swapchain, None);
                    surface_loader.destroy_surface(surface, None);
                }
                return Err(format!("vkCreateCommandPool failed: {e:?}"));
            }
        };

        let alloc_info = vk::CommandBufferAllocateInfo::default()
            .command_pool(command_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(MAX_IN_FLIGHT as u32);
        let allocated_cmds = match device
            .with_loader_word(|| unsafe { vk_device.allocate_command_buffers(&alloc_info) })
        {
            Ok(cmds) if cmds.len() == MAX_IN_FLIGHT => cmds,
            Ok(_) => {
                unsafe {
                    vk_device.destroy_command_pool(command_pool, None);
                    swapchain_loader.destroy_swapchain(swapchain, None);
                    surface_loader.destroy_surface(surface, None);
                }
                return Err("unexpected command buffer count".to_owned());
            }
            Err(e) => {
                unsafe {
                    vk_device.destroy_command_pool(command_pool, None);
                    swapchain_loader.destroy_swapchain(swapchain, None);
                    surface_loader.destroy_surface(surface, None);
                }
                return Err(format!("vkAllocateCommandBuffers failed: {e:?}"));
            }
        };
        let command_buffers: [vk::CommandBuffer; MAX_IN_FLIGHT] =
            std::array::from_fn(|i| allocated_cmds[i]);

        let sem_info = vk::SemaphoreCreateInfo::default();
        let fence_info = vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED);
        let mut acquire_semaphores = [vk::Semaphore::null(); MAX_IN_FLIGHT];
        let mut src_ready_semaphores = [vk::Semaphore::null(); MAX_IN_FLIGHT];
        let mut in_flight_fences = [vk::Fence::null(); MAX_IN_FLIGHT];
        let mut present_semaphores = Vec::with_capacity(images.len());

        let mut sync_err: Option<String> = None;
        for i in 0..MAX_IN_FLIGHT {
            match unsafe { vk_device.create_semaphore(&sem_info, None) } {
                Ok(s) => acquire_semaphores[i] = s,
                Err(e) => {
                    sync_err = Some(format!("create acquire semaphore failed: {e:?}"));
                    break;
                }
            }
            match unsafe { vk_device.create_semaphore(&sem_info, None) } {
                Ok(s) => src_ready_semaphores[i] = s,
                Err(e) => {
                    sync_err = Some(format!("create src_ready semaphore failed: {e:?}"));
                    break;
                }
            }
            match unsafe { vk_device.create_fence(&fence_info, None) } {
                Ok(f) => in_flight_fences[i] = f,
                Err(e) => {
                    sync_err = Some(format!("create fence failed: {e:?}"));
                    break;
                }
            }
        }
        if sync_err.is_none() {
            for _ in 0..images.len() {
                match unsafe { vk_device.create_semaphore(&sem_info, None) } {
                    Ok(s) => present_semaphores.push(s),
                    Err(e) => {
                        sync_err = Some(format!("create present semaphore failed: {e:?}"));
                        break;
                    }
                }
            }
        }
        if let Some(err) = sync_err {
            unsafe {
                for s in acquire_semaphores.into_iter().filter(|s| *s != vk::Semaphore::null()) {
                    vk_device.destroy_semaphore(s, None);
                }
                for s in src_ready_semaphores
                    .into_iter()
                    .filter(|s| *s != vk::Semaphore::null())
                {
                    vk_device.destroy_semaphore(s, None);
                }
                for f in in_flight_fences.into_iter().filter(|f| *f != vk::Fence::null()) {
                    vk_device.destroy_fence(f, None);
                }
                for s in present_semaphores {
                    vk_device.destroy_semaphore(s, None);
                }
                vk_device.destroy_command_pool(command_pool, None);
                swapchain_loader.destroy_swapchain(swapchain, None);
                surface_loader.destroy_surface(surface, None);
            }
            return Err(err);
        }

        let info = format!(
            "fmt={:?} mode={:?} imgs={} extent={}x{} blit={} modes={:?}",
            chosen.format.format,
            present_mode,
            images.len(),
            extent.width,
            extent.height,
            u8::from(chosen.needs_blit),
            modes,
        );
        let images_in_flight = vec![None; images.len()];
        let mut core = PresentCore {
            device: device.clone(),
            queue: queue.clone(),
            surface_loader,
            swapchain_loader,
            surface,
            swapchain,
            images,
            extent,
            needs_blit: chosen.needs_blit,
            command_pool,
            command_buffers,
            acquire_semaphores,
            src_ready_semaphores,
            in_flight_fences,
            fence_needs_wait: [true; MAX_IN_FLIGHT],
            present_semaphores,
            images_in_flight,
            destroyed: false,
        };
        let shared = Arc::new((
            Mutex::new(WorkerShared {
                jobs: VecDeque::with_capacity(MAX_IN_FLIGHT),
                slot_busy: [false; MAX_IN_FLIGHT],
                last_status: Ok(0),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker = std::thread::Builder::new()
            .name("hm-vk-present".to_owned())
            .spawn(move || {
                boost_present_thread_qos();
                let (lock, cvar) = &*worker_shared;
                loop {
                    let job = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.jobs.is_empty() && !guard.shutdown {
                            guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        match guard.jobs.pop_front() {
                            Some(j) => j,
                            None => break,
                        }
                    };
                    let slot = job.slot;
                    let res = unsafe { core.execute_present(job) };
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.slot_busy[slot] = false;
                    // Preserve terminal OUT_OF_DATE / Err until the caller observes it.
                    let keep_prev = matches!(&guard.last_status, Err(_) | Ok(2));
                    if !keep_prev {
                        guard.last_status = res;
                    }
                    cvar.notify_all();
                }
                core.destroy_inner();
            })
            .map_err(|e| format!("failed to spawn hm-vk-present worker: {e}"))?;

        Ok((
            Self {
                device: device.clone(),
                extent,
                needs_blit: chosen.needs_blit,
                staging_textures: std::array::from_fn(|_| None),
                staging_extent: (0, 0),
                duo_fold_renderer: None,
                duo_fold_init_failed: false,
                rgba_blit_renderer: None,
                rgba_blit_init_failed: false,
                src_ready_semaphores,
                shared,
                worker: Some(worker),
                frame_slot: 0,
                destroyed: false,
            },
            info,
        ))
    }

    /// Enqueue a GPU copy of `texture` into a per-slot staging texture on `queue`,
    /// signal `src_ready_sem`, and hand `wait_until_scheduled + acquire + blit + present`
    /// to the dedicated `hm-vk-present` worker thread so the main thread returns immediately.
    /// Returns 0 on success, 1 on SUBOPTIMAL_KHR (presented), 2 on OUT_OF_DATE_KHR.
    unsafe fn present(&mut self, queue: &CommandQueue, texture: &Texture) -> Result<i32, String> {
        unsafe { self.present_with_overlays(queue, texture, &[]) }
    }

    /// Present `texture` (plus optional GPU overlay `Texture` layers composited on GPU)
    /// directly onto the `VK_OHOS_surface` Swapchain with zero CPU pixel copies.
    unsafe fn present_with_overlays(
        &mut self,
        queue: &CommandQueue,
        texture: &Texture,
        overlay_textures: &[Texture],
    ) -> Result<i32, String> {
        let src_width = u32::try_from(texture.width()).map_err(|_| "texture width overflow")?;
        let src_height = u32::try_from(texture.height()).map_err(|_| "texture height overflow")?;
        if src_width == 0 || src_height == 0 {
            return Err("render target texture has zero extent".to_owned());
        }

        let slot = self.frame_slot;
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = &guard.last_status {
                return Err(err.clone());
            }
            if let Ok(2) = guard.last_status {
                return Ok(2);
            }
            // Wait only if this slot from MAX_IN_FLIGHT (4) frames ago is still
            // being presented by the worker thread.
            while guard.slot_busy[slot] {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if let Err(err) = &guard.last_status {
                return Err(err.clone());
            }
            if let Ok(2) = guard.last_status {
                return Ok(2);
            }
        }

        if self.staging_extent != (src_width, src_height) {
            // Drain any in-flight presents before replacing staging textures.
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            while guard.slot_busy.iter().any(|&b| b) {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            for tex in &mut self.staging_textures {
                *tex = None;
            }
            self.staging_extent = (src_width, src_height);
        }

        if self.staging_textures[slot].is_none() {
            let mut desc = TextureDescriptor::texture_2d(
                PixelFormat::BGRA8Unorm,
                u64::from(src_width),
                u64::from(src_height),
                false,
            );
            desc.usage = TextureUsage::SHADER_READ | TextureUsage::RENDER_TARGET;
            desc.resource_options = ResourceOptions::private();
            let tex = self.device.new_texture(&desc).map_err(|e| e.to_string())?;
            self.staging_textures[slot] = Some(tex);
        }
        let staging = self.staging_textures[slot]
            .as_ref()
            .expect("staging texture initialized")
            .clone();
        let src_image = unsafe { staging.vk_image() }
            .ok_or_else(|| "staging texture has no raw VkImage".to_owned())?;

        let mut overlays = Vec::with_capacity(overlay_textures.len());
        for ov in overlay_textures {
            let ow = u32::try_from(ov.width()).unwrap_or(0);
            let oh = u32::try_from(ov.height()).unwrap_or(0);
            if ow == 0 || oh == 0 {
                continue;
            }
            if let Some(ov_img) = unsafe { ov.vk_image() } {
                overlays.push(OverlayLayer {
                    src_image: ov_img,
                    src_width: ow,
                    src_height: oh,
                    _keepalive: ov.clone(),
                });
            }
        }

        // Encode GPU-side copy(target -> staging[slot]) + binary semaphore signal on
        // the same FIFO queue right after CARenderer's render command buffer.
        // Because `staging[slot]` is exclusive to `slot` for 4 frames, the main thread
        // never needs to wait_until_scheduled or wait for swapchain acquire/blit/present.
        let sync_cmd = queue.command_buffer().map_err(|e| e.to_string())?;
        {
            let mut blit = sync_cmd.blit_command_encoder().map_err(|e| e.to_string())?;
            blit.copy_from_texture_to_texture(
                texture,
                0,
                0,
                Origin::new(0, 0, 0),
                Size::new(u64::from(src_width), u64::from(src_height), 1),
                &staging,
                0,
                0,
                Origin::new(0, 0, 0),
            )
            .map_err(|e| e.to_string())?;
            blit.end_encoding().map_err(|e| e.to_string())?;
        }
        #[cfg(not(target_os = "android"))]
        unsafe { sync_cmd.encode_signal_vk_semaphore(self.src_ready_semaphores[slot]) }
            .map_err(|e| e.to_string())?;
        sync_cmd.commit().map_err(|e| e.to_string())?;

        let status = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.slot_busy[slot] = true;
            guard.jobs.push_back(PresentJob {
                slot,
                sync_cmd,
                src_image,
                src_width,
                src_height,
                src_matches_swapchain: false,
                overlays,
                _staging_keepalive: staging,
            });
            cvar.notify_one();
            match &guard.last_status {
                Ok(code) => *code,
                Err(_) => 0,
            }
        };
        self.frame_slot = (slot + 1) % MAX_IN_FLIGHT;
        Ok(status)
    }

    /// Zero-copy HWC direct-scanout path for a single fullscreen GPU IOSurface
    /// texture: skips staging texture allocation and redundant GPU->GPU copy.
    unsafe fn present_iosurface_direct(
        &mut self,
        queue: &CommandQueue,
        texture: &Texture,
    ) -> Result<i32, String> {
        let src_width = u32::try_from(texture.width()).map_err(|_| "texture width overflow")?;
        let src_height = u32::try_from(texture.height()).map_err(|_| "texture height overflow")?;
        if src_width == 0 || src_height == 0 {
            return Err("render target texture has zero extent".to_owned());
        }

        let slot = self.frame_slot;
        let (lock, cvar) = &*self.shared;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = &guard.last_status {
                return Err(err.clone());
            }
            if let Ok(2) = guard.last_status {
                return Ok(2);
            }
            while guard.slot_busy[slot] {
                guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
            if let Err(err) = &guard.last_status {
                return Err(err.clone());
            }
            if let Ok(2) = guard.last_status {
                return Ok(2);
            }
        }

        let is_landscape = src_width > src_height;
        let explicit_rot = source_rotation_deg();
        let rot_deg = if crate::darwin::sysctl::is_iphone_duo() {
            if (explicit_rot == 90 || explicit_rot == 270)
                && src_width < src_height
                && self.extent.width > self.extent.height
            {
                explicit_rot
            } else {
                0
            }
        } else if is_landscape {
            180
        } else {
            0
        };
        let effective_landscape = if rot_deg % 180 == 90 {
            src_height > src_width
        } else {
            is_landscape
        };
        record_source_orientation(effective_landscape);
        let (effective_tex, eff_w, eff_h, src_matches_swapchain, prebuilt_sync_cmd) = if self.needs_blit
            && !self.rgba_blit_init_failed
        {
            if self.rgba_blit_renderer.is_none() {
                match RgbaBlitRenderer::new(&self.device) {
                    Ok(r) => self.rgba_blit_renderer = Some(r),
                    Err(err) => {
                        self.rgba_blit_init_failed = true;
                        eprintln!("[harmonios] rgba blit renderer init failed: {err}");
                    }
                }
            }
            if let Some(renderer) = self.rgba_blit_renderer.as_mut() {
                #[cfg(not(target_os = "android"))]
                let sig = Some(self.src_ready_semaphores[slot]);
                #[cfg(target_os = "android")]
                let sig = None;
                match renderer.blit_to_rgba(
                    &self.device,
                    queue,
                    texture,
                    self.extent.width,
                    self.extent.height,
                    slot,
                    rot_deg,
                    sig,
                ) {
                    Ok((rgba_tex, blit_cmd)) => {
                        (rgba_tex, self.extent.width, self.extent.height, true, Some(blit_cmd))
                    }
                    Err(err) => {
                        eprintln!("[harmonios] rgba blit render failed: {err}");
                        (texture.clone(), src_width, src_height, false, None)
                    }
                }
            } else {
                (texture.clone(), src_width, src_height, false, None)
            }
        } else {
            (texture.clone(), src_width, src_height, false, None)
        };
        let src_image = unsafe { effective_tex.vk_image() }
            .ok_or_else(|| "IOSurface texture has no raw VkImage".to_owned())?;

        let sync_cmd = match prebuilt_sync_cmd {
            Some(cmd) => cmd,
            None => {
                let cmd = queue.command_buffer().map_err(|e| e.to_string())?;
                #[cfg(not(target_os = "android"))]
                unsafe { cmd.encode_signal_vk_semaphore(self.src_ready_semaphores[slot]) }
                    .map_err(|e| e.to_string())?;
                cmd.commit().map_err(|e| e.to_string())?;
                cmd
            }
        };

        let status = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.slot_busy[slot] = true;
            guard.jobs.push_back(PresentJob {
                slot,
                sync_cmd,
                src_image,
                src_width: eff_w,
                src_height: eff_h,
                src_matches_swapchain,
                overlays: Vec::new(),
                _staging_keepalive: effective_tex,
            });
            cvar.notify_one();
            match &guard.last_status {
                Ok(code) => *code,
                Err(_) => 0,
            }
        };
        self.frame_slot = (slot + 1) % MAX_IN_FLIGHT;
        Ok(status)
    }

    fn try_render_duo_fold(
        &mut self,
        queue: &CommandQueue,
        inner_tex: &Texture,
        outer_tex: Option<&Texture>,
        angle_deg: f32,
        inner_rot_deg: u32,
    ) -> Option<Texture> {
        if self.duo_fold_init_failed {
            return None;
        }
        if self.duo_fold_renderer.is_none() {
            match DuoFoldRenderer::new(&self.device) {
                Ok(renderer) => {
                    self.duo_fold_renderer = Some(renderer);
                }
                Err(err) => {
                    self.duo_fold_init_failed = true;
                    eprintln!("[harmonios] duo fold 3D renderer unavailable, falling back: {err}");
                    return None;
                }
            }
        }
        let dst_w = self.extent.width;
        let dst_h = self.extent.height;
        match self.duo_fold_renderer.as_mut().unwrap().render_fold(
            &self.device,
            queue,
            inner_tex,
            outer_tex,
            dst_w,
            dst_h,
            angle_deg,
            inner_rot_deg,
        ) {
            Ok(tex) => Some(tex),
            Err(err) => {
                eprintln!("[harmonios] duo fold 3D render failed, falling back: {err}");
                None
            }
        }
    }

    fn destroy_inner(&mut self) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
        self.duo_fold_renderer = None;
        self.rgba_blit_renderer = None;
        for tex in &mut self.staging_textures {
            *tex = None;
        }
    }
}

static SWAP_TIMING_N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SWAP_TIMING_FENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SWAP_TIMING_SCHED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static SWAP_TIMING_ACQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[no_mangle]
pub unsafe extern "C" fn hm_swapchain_timing_delta(
    out_fence_us: *mut u64,
    out_sched_us: *mut u64,
    out_acq_us: *mut u64,
    out_count: *mut u64,
) {
    use std::sync::atomic::Ordering;
    let n = SWAP_TIMING_N.swap(0, Ordering::Relaxed);
    let sf = SWAP_TIMING_FENCE.swap(0, Ordering::Relaxed);
    let ss = SWAP_TIMING_SCHED.swap(0, Ordering::Relaxed);
    let sa = SWAP_TIMING_ACQ.swap(0, Ordering::Relaxed);
    let d = n.max(1);
    if !out_fence_us.is_null() {
        *out_fence_us = sf / d;
    }
    if !out_sched_us.is_null() {
        *out_sched_us = ss / d;
    }
    if !out_acq_us.is_null() {
        *out_acq_us = sa / d;
    }
    if !out_count.is_null() {
        *out_count = n;
    }
}

impl PresentCore {
    unsafe fn execute_present(&mut self, job: PresentJob) -> Result<i32, String> {
        let PresentJob {
            slot,
            sync_cmd,
            src_image,
            src_width,
            src_height,
            src_matches_swapchain,
            overlays,
            _staging_keepalive,
        } = job;

        let handles = unsafe { self.device.raw() };
        let vk_device = handles.device;
        let fence = self.in_flight_fences[slot];

        // Wait until `sync_cmd` is scheduled BEFORE waiting on `fence[slot]`
        // and BEFORE acquiring a swapchain image:
        // 1. Overlapping the CPU lowering/scheduler wait (`sync_cmd`) with the
        //    GPU execution of slot `slot-2` (`fence[slot]`) avoids serializing
        //    `swS + swF`.
        // 2. Keeping both waits before `acquire_next_image` guarantees we never
        //    hold a HarmonyOS 4-buffer BufferQueue slot while shaders compile
        //    or GPU work is still queued.
        let t_sched = std::time::Instant::now();
        #[cfg(target_os = "android")]
        sync_cmd.wait_until_completed().map_err(|e| e.to_string())?;
        #[cfg(not(target_os = "android"))]
        let src_ready_sem = self.src_ready_semaphores[slot];
        #[cfg(not(target_os = "android"))]
        sync_cmd.wait_until_scheduled().map_err(|e| e.to_string())?;
        let sched_us = t_sched.elapsed().as_micros() as u64;

        let t_enter = std::time::Instant::now();
        // Wait for the previous use of this slot (2 frames ago) so its
        // acquire semaphore, src_ready semaphore, and command buffer are idle.
        // Keeping MAX_IN_FLIGHT=2 against HarmonyOS's 4-buffer BufferQueue
        // guarantees at least 2 free buffers so NativeWindowRequestBuffer
        // never hits 40601000 (NATIVE_ERROR_NO_BUFFER -> ERROR_SURFACE_LOST_KHR).
        if self.fence_needs_wait[slot] {
            unsafe { vk_device.wait_for_fences(&[fence], true, FENCE_TIMEOUT_NS) }
                .map_err(|e| format!("vkWaitForFences(slot) failed: {e:?}"))?;
        }
        let fence_us = t_enter.elapsed().as_micros() as u64;

        let t_acq = std::time::Instant::now();
        let acquire_sem = self.acquire_semaphores[slot];
        let mut acquire_result = Err(vk::Result::TIMEOUT);
        for attempt in 0..8 {
            acquire_result = unsafe {
                self.swapchain_loader.acquire_next_image(
                    self.swapchain,
                    ACQUIRE_TIMEOUT_NS,
                    acquire_sem,
                    vk::Fence::null(),
                )
            };
            match acquire_result {
                Ok(_) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => break,
                Err(vk::Result::TIMEOUT | vk::Result::NOT_READY | vk::Result::ERROR_SURFACE_LOST_KHR)
                    if attempt < 7 =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        let acq_us = t_acq.elapsed().as_micros() as u64;
        {
            use std::sync::atomic::Ordering;
            SWAP_TIMING_FENCE.fetch_add(fence_us, Ordering::Relaxed);
            SWAP_TIMING_SCHED.fetch_add(sched_us, Ordering::Relaxed);
            SWAP_TIMING_ACQ.fetch_add(acq_us, Ordering::Relaxed);
            SWAP_TIMING_N.fetch_add(1, Ordering::Relaxed);
        }
        let (image_index, acquire_suboptimal) = match acquire_result {
            Ok(pair) => pair,
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR | vk::Result::ERROR_SURFACE_LOST_KHR) => {
                return Ok(2)
            }
            Err(e) => return Err(format!("vkAcquireNextImageKHR failed: {e:?}")),
        };
        let idx = image_index as usize;
        if idx >= self.images.len() {
            return Err(format!("swapchain image index {idx} out of range"));
        }

        // Wait if another in-flight slot still owns this swapchain image's
        // present semaphore.
        if let Some(prev_fence) = self.images_in_flight[idx] {
            if prev_fence != fence {
                unsafe { vk_device.wait_for_fences(&[prev_fence], true, FENCE_TIMEOUT_NS) }
                    .map_err(|e| format!("vkWaitForFences(image) failed: {e:?}"))?;
            }
        }

        // Record the GPU copy/blit command buffer.
        let cmd = self.command_buffers[slot];
        let dst_image = self.images[idx];
        let subresource_range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let subresource_layers = vk::ImageSubresourceLayers {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            mip_level: 0,
            base_array_layer: 0,
            layer_count: 1,
        };

        unsafe {
            vk_device
                .reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("vkResetCommandBuffer failed: {e:?}"))?;
            let begin_info = vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT);
            vk_device
                .begin_command_buffer(cmd, &begin_info)
                .map_err(|e| format!("vkBeginCommandBuffer failed: {e:?}"))?;

            let pre_barriers = [
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(src_image)
                    .subresource_range(subresource_range),
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_image)
                    .subresource_range(subresource_range),
            ];
            vk_device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &pre_barriers,
            );

            let same_extent = src_width == self.extent.width && src_height == self.extent.height;
            let is_landscape = src_width > src_height;
            let flip_180 = !src_matches_swapchain
                && is_landscape
                && !crate::darwin::sysctl::is_iphone_duo();
            if !src_matches_swapchain {
                record_source_orientation(is_landscape);
            }
            if (src_matches_swapchain || !self.needs_blit) && same_extent && !flip_180 {
                let region = vk::ImageCopy {
                    src_subresource: subresource_layers,
                    src_offset: vk::Offset3D::default(),
                    dst_subresource: subresource_layers,
                    dst_offset: vk::Offset3D::default(),
                    extent: vk::Extent3D {
                        width: src_width,
                        height: src_height,
                        depth: 1,
                    },
                };
                vk_device.cmd_copy_image(
                    cmd,
                    src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                );
            } else {
                let dst_w = self.extent.width as f64;
                let dst_h = self.extent.height as f64;
                let src_aspect = (src_width as f64) / (src_height.max(1) as f64);
                let dst_aspect = dst_w / dst_h.max(1.0);
                let (fit_x0, fit_y0, fit_x1, fit_y1) =
                    if (src_aspect - dst_aspect).abs() > 0.05 && dst_w > 0.0 && dst_h > 0.0 {
                        let (w, h) = if src_aspect > dst_aspect {
                            (dst_w, dst_w / src_aspect)
                        } else {
                            (dst_h * src_aspect, dst_h)
                        };
                        let x0 = ((dst_w - w) * 0.5).round() as i32;
                        let y0 = ((dst_h - h) * 0.5).round() as i32;
                        (x0, y0, x0 + w.round() as i32, y0 + h.round() as i32)
                    } else {
                        (0, 0, self.extent.width as i32, self.extent.height as i32)
                    };
                if fit_x0 > 0
                    || fit_y0 > 0
                    || fit_x1 < self.extent.width as i32
                    || fit_y1 < self.extent.height as i32
                {
                    let black = vk::ClearColorValue {
                        float32: [0.0, 0.0, 0.0, 1.0],
                    };
                    let range = vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    };
                    vk_device.cmd_clear_color_image(
                        cmd,
                        dst_image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &black,
                        &[range],
                    );
                }
                let region = vk::ImageBlit {
                    src_subresource: subresource_layers,
                    src_offsets: [
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: src_width as i32,
                            y: src_height as i32,
                            z: 1,
                        },
                    ],
                    dst_subresource: subresource_layers,
                    dst_offsets: if flip_180 {
                        [
                            vk::Offset3D {
                                x: fit_x1,
                                y: fit_y1,
                                z: 0,
                            },
                            vk::Offset3D {
                                x: fit_x0,
                                y: fit_y0,
                                z: 1,
                            },
                        ]
                    } else {
                        [
                            vk::Offset3D {
                                x: fit_x0,
                                y: fit_y0,
                                z: 0,
                            },
                            vk::Offset3D {
                                x: fit_x1,
                                y: fit_y1,
                                z: 1,
                            },
                        ]
                    },
                };
                // Always use VK_FILTER_LINEAR for vkCmdBlitImage: at 1:1 extent linear
                // sampling at texel centers is exact, and Huawei Maleoon (HM_GPU) fails
                // to compile its internal VK_FILTER_NEAREST blit shader ("S0001: No
                // matching overload for function 'clamp' found"), returning
                // ERROR_OUT_OF_DEVICE_MEMORY from vkEndCommandBuffer.
                let filter = vk::Filter::LINEAR;
                vk_device.cmd_blit_image(
                    cmd,
                    src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[region],
                    filter,
                );
            }

            // Multi-layer GPU composition when system overlays or extra SwapEnd layers are active.
            for ov in &overlays {
                let ov_pre = [
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                        .old_layout(vk::ImageLayout::GENERAL)
                        .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(ov.src_image)
                        .subresource_range(subresource_range),
                    vk::ImageMemoryBarrier::default()
                        .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                        .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                        .image(dst_image)
                        .subresource_range(subresource_range),
                ];
                vk_device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &ov_pre,
                );

                // Scale overlay proportionally relative to base source -> native swapchain extent.
                let dst_w = ((u64::from(ov.src_width) * u64::from(self.extent.width))
                    / u64::from(src_width.max(1)))
                .clamp(1, u64::from(self.extent.width)) as i32;
                let dst_h = ((u64::from(ov.src_height) * u64::from(self.extent.height))
                    / u64::from(src_height.max(1)))
                .clamp(1, u64::from(self.extent.height)) as i32;
                let ov_region = vk::ImageBlit {
                    src_subresource: subresource_layers,
                    src_offsets: [
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: ov.src_width as i32,
                            y: ov.src_height as i32,
                            z: 1,
                        },
                    ],
                    dst_subresource: subresource_layers,
                    dst_offsets: [
                        vk::Offset3D { x: 0, y: 0, z: 0 },
                        vk::Offset3D {
                            x: dst_w,
                            y: dst_h,
                            z: 1,
                        },
                    ],
                };
                vk_device.cmd_blit_image(
                    cmd,
                    ov.src_image,
                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                    dst_image,
                    vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                    &[ov_region],
                    vk::Filter::LINEAR,
                );

                let ov_post = [vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(ov.src_image)
                    .subresource_range(subresource_range)];
                vk_device.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                        | vk::PipelineStageFlags::FRAGMENT_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &ov_post,
                );
            }

            let post_barriers = [
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_READ)
                    .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
                    .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(src_image)
                    .subresource_range(subresource_range),
                vk::ImageMemoryBarrier::default()
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty())
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .image(dst_image)
                    .subresource_range(subresource_range),
            ];
            vk_device.cmd_pipeline_barrier(
                cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT
                    | vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &post_barriers,
            );

            vk_device
                .end_command_buffer(cmd)
                .map_err(|e| format!("vkEndCommandBuffer failed: {e:?}"))?;
        }

        unsafe { vk_device.reset_fences(&[fence]) }
            .map_err(|e| format!("vkResetFences failed: {e:?}"))?;
        self.fence_needs_wait[slot] = false;

        let present_sem = self.present_semaphores[idx];
        #[cfg(target_os = "android")]
        let wait_sems = [acquire_sem];
        #[cfg(target_os = "android")]
        let wait_stages = [vk::PipelineStageFlags::TRANSFER];
        #[cfg(not(target_os = "android"))]
        let wait_sems = [src_ready_sem, acquire_sem];
        #[cfg(not(target_os = "android"))]
        let wait_stages = [
            vk::PipelineStageFlags::TRANSFER,
            vk::PipelineStageFlags::TRANSFER,
        ];
        let cmds = [cmd];
        let signal_sems = [present_sem];
        let submit_info = vk::SubmitInfo::default()
            .wait_semaphores(&wait_sems)
            .wait_dst_stage_mask(&wait_stages)
            .command_buffers(&cmds)
            .signal_semaphores(&signal_sems);

        let swapchains = [self.swapchain];
        let image_indices = [image_index];
        let present_info = vk::PresentInfoKHR::default()
            .wait_semaphores(&signal_sems)
            .swapchains(&swapchains)
            .image_indices(&image_indices);

        let t0 = std::time::Instant::now();
        let present_res = unsafe {
            self.queue.with_vk_queue(|vk_queue, _| -> Result<bool, vk::Result> {
                vk_device.queue_submit(vk_queue, &[submit_info], fence)?;
                self.fence_needs_wait[slot] = true;
                self.images_in_flight[idx] = Some(fence);
                self.swapchain_loader.queue_present(vk_queue, &present_info)
            })
        };
        crate::gpu::record_frame_time_us(t0.elapsed().as_micros().min(u32::MAX as u128) as u32);
        if present_res.is_err() && !self.fence_needs_wait[slot] {
            self.images_in_flight[idx] = None;
        }

        match present_res {
            Ok(false) => Ok(if acquire_suboptimal { 1 } else { 0 }),
            Ok(true) => Ok(1),
            Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => Ok(2),
            Err(e) => Err(format!("vkQueueSubmit/vkQueuePresentKHR failed: {e:?}")),
        }
    }

    fn destroy_inner(&mut self) {
        if self.destroyed {
            return;
        }
        self.destroyed = true;
        unsafe {
            let handles = self.device.raw();
            let vk_device = handles.device;
            let live_fences: Vec<vk::Fence> = self
                .in_flight_fences
                .iter()
                .enumerate()
                .filter_map(|(i, &f)| {
                    (self.fence_needs_wait[i] && f != vk::Fence::null()).then_some(f)
                })
                .collect();
            if !live_fences.is_empty() {
                let _ = vk_device.wait_for_fences(&live_fences, true, FENCE_TIMEOUT_NS);
            }
            self.queue.with_vk_queue(|vk_queue, _| {
                let _ = vk_device.queue_wait_idle(vk_queue);
            });
            for s in self.acquire_semaphores {
                if s != vk::Semaphore::null() {
                    vk_device.destroy_semaphore(s, None);
                }
            }
            for s in self.src_ready_semaphores {
                if s != vk::Semaphore::null() {
                    vk_device.destroy_semaphore(s, None);
                }
            }
            for f in self.in_flight_fences {
                if f != vk::Fence::null() {
                    vk_device.destroy_fence(f, None);
                }
            }
            for s in self.present_semaphores.drain(..) {
                if s != vk::Semaphore::null() {
                    vk_device.destroy_semaphore(s, None);
                }
            }
            if self.command_pool != vk::CommandPool::null() {
                vk_device.destroy_command_pool(self.command_pool, None);
            }
            if self.swapchain != vk::SwapchainKHR::null() {
                self.swapchain_loader
                    .destroy_swapchain(self.swapchain, None);
            }
            if self.surface != vk::SurfaceKHR::null() {
                self.surface_loader.destroy_surface(self.surface, None);
            }
        }
    }
}

impl Drop for OhosSwapchain {
    fn drop(&mut self) {
        self.destroy_inner();
    }
}

/// # Safety
/// All caller pointers must remain valid for the duration of the call and point to properly
/// aligned storage or NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_swapchain_supported(device: u64) -> bool {
    protect(false, || {
        let device = unsafe { handle_ref::<Device>(device, "device")? };
        Ok(device.enables_extension(c"VK_KHR_swapchain"))
    })
}

/// # Safety
/// `native_window` must be a valid OHOS native window handle; `info_out` may be null or writable up to `info_len` bytes.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_swapchain_create(
    device: u64,
    queue: u64,
    native_window: *mut c_void,
    width: u32,
    height: u32,
    info_out: *mut c_char,
    info_len: usize,
) -> u64 {
    protect(0, || {
        let device = unsafe { handle_ref::<Device>(device, "device")? };
        let queue = unsafe { handle_ref::<CommandQueue>(queue, "queue")? };
        let (swapchain, info) =
            unsafe { OhosSwapchain::create(device, queue, native_window, width, height)? };
        if !info_out.is_null() && info_len > 0 {
            let _ = unsafe { copy_c_string_out(&info, info_out, info_len) };
        }
        Ok(owned_handle(swapchain))
    })
}

/// # Safety
/// `swapchain`, `queue`, and `texture` must be valid live handles created by this module.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_swapchain_present(
    swapchain: u64,
    queue: u64,
    texture: u64,
) -> i32 {
    protect(-1, || {
        let swapchain = unsafe { handle_mut::<OhosSwapchain>(swapchain, "swapchain")? };
        let queue = unsafe { handle_ref::<CommandQueue>(queue, "queue")? };
        let texture = unsafe { handle_ref::<Texture>(texture, "texture")? };
        unsafe { swapchain.present(queue, texture) }
    })
}

static LAST_SRC_LANDSCAPE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
static SOURCE_ROTATION_DEG: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

// ArkTS sizes its single XComponent from the scanout, including CPU fallback.
pub(crate) fn record_source_orientation(landscape: bool) {
    LAST_SRC_LANDSCAPE.store(landscape, std::sync::atomic::Ordering::Release);
}

pub(crate) fn set_source_rotation_deg(deg: u32) {
    SOURCE_ROTATION_DEG.store(deg % 360, std::sync::atomic::Ordering::Release);
}

pub(crate) fn source_rotation_deg() -> u32 {
    SOURCE_ROTATION_DEG.load(std::sync::atomic::Ordering::Acquire)
}

#[no_mangle]
pub extern "C" fn hm_metal_objc_swapchain_is_landscape() -> bool {
    LAST_SRC_LANDSCAPE.load(std::sync::atomic::Ordering::Acquire)
}

/// Present a shared GPU `IOSurface` (and optional GPU overlay `IOSurface`s) directly
/// onto `swapchain` on `queue` with zero CPU pixel copies.
/// Returns 0 on OK, 1 on SUBOPTIMAL, 2 on OUT_OF_DATE, -1 on error / missing GPU backing.
/// # Safety
/// `swapchain` and `queue` must be valid live handles; `overlay_surface_ids` may be null or point to `overlay_count` readable IDs.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_swapchain_present_iosurface(
    swapchain: u64,
    queue: u64,
    base_surface_id: u32,
    overlay_surface_ids: *const u32,
    overlay_count: usize,
    direct_scanout: bool,
) -> i32 {
    protect(-1, || {
        let swapchain = unsafe { handle_mut::<OhosSwapchain>(swapchain, "swapchain")? };
        let queue = unsafe { handle_ref::<CommandQueue>(queue, "queue")? };
        let Some(base_tex) = crate::metal_objc::scanout_texture(base_surface_id) else {
            return Err(format!(
                "IOSurface {base_surface_id} has no shared GPU Texture backing"
            ));
        };
        crate::metal_objc::sync_iosurface_cpu_if_needed(base_surface_id, &base_tex);
        let mut overlays = Vec::new();
        if !direct_scanout && !overlay_surface_ids.is_null() && overlay_count > 0 {
            let slice = unsafe { std::slice::from_raw_parts(overlay_surface_ids, overlay_count.min(4)) };
            for &ov_id in slice {
                if ov_id != 0 && ov_id != base_surface_id {
                    if let Some(ov_tex) = lookup_iosurface_texture(ov_id) {
                        crate::metal_objc::sync_iosurface_cpu_if_needed(ov_id, &ov_tex);
                        overlays.push(ov_tex);
                    }
                }
            }
        }
        // On iPhone Duo, render the complete 3D hinged case + live inner & outer displays
        // directly at swapchain resolution so bezel, 3D extruded titanium side walls,
        // hinge rail, power button, and perspective-warped screens are 100% pixel-locked at 120fps.
        let is_duo = crate::darwin::sysctl::is_iphone_duo();
        let (duo_angle, _duo_posture, _duo_crease) = crate::darwin::iokit_sim::duo_state_snapshot();
        let mut duo_case_rendered = false;
        let effective_tex = if is_duo {
            let (outer_id, inner_id) = crate::darwin::iokit_sim::duo_panel_surface_ids();
            let inner_tex_opt = if inner_id != 0 && inner_id != base_surface_id {
                crate::metal_objc::scanout_texture(inner_id)
            } else {
                None
            };
            let outer_tex_opt = if outer_id != 0 && outer_id != base_surface_id {
                crate::metal_objc::scanout_texture(outer_id)
            } else if outer_id == base_surface_id {
                Some(base_tex.clone())
            } else {
                None
            };
            let inner_ref: &Texture = inner_tex_opt.as_ref().unwrap_or(&base_tex);
            let outer_ref: Option<&Texture> = outer_tex_opt.as_ref();
            let explicit_rot = source_rotation_deg();
            // When QuartzCore rotates the 2007x2853 inner panel by 270° (nativeOrientation=3, D77),
            // backboardd rasterizes the 951x669 wide-fold layout 90° CCW in texture UV space;
            // apply 90° CW (applyRotUv mode 1) so the wide-fold inner screen renders upright.
            let inner_rot = if explicit_rot == 270 && inner_ref.width() < inner_ref.height() {
                90u32
            } else if explicit_rot == 90 && inner_ref.width() < inner_ref.height() {
                270u32
            } else {
                0u32
            };
            match swapchain.try_render_duo_fold(queue, inner_ref, outer_ref, duo_angle, inner_rot) {
                Some(folded) => {
                    duo_case_rendered = true;
                    folded
                }
                None => base_tex,
            }
        } else {
            base_tex
        };

        if duo_case_rendered {
            // Already rendered at exact swapchain resolution and orientation;
            // temporarily clear rotation so present_iosurface_direct blits 1:1.
            let prev_rot = source_rotation_deg();
            set_source_rotation_deg(0);
            let res = unsafe { swapchain.present_iosurface_direct(queue, &effective_tex) };
            set_source_rotation_deg(prev_rot);
            res
        } else if direct_scanout && overlays.is_empty() {
            unsafe { swapchain.present_iosurface_direct(queue, &effective_tex) }
        } else {
            unsafe { swapchain.present_with_overlays(queue, &effective_tex, &overlays) }
        }
    })
}

#[no_mangle]
pub unsafe extern "C" fn hm_gpu_iosurface_get_extent(
    surface_id: u32,
    out_width: *mut u32,
    out_height: *mut u32,
) -> bool {
    let Some(tex) = lookup_iosurface_texture(surface_id) else {
        return false;
    };
    let w = u32::try_from(tex.width()).unwrap_or(0);
    let h = u32::try_from(tex.height()).unwrap_or(0);
    if w == 0 || h == 0 {
        return false;
    }
    if !out_width.is_null() {
        unsafe { *out_width = w };
    }
    if !out_height.is_null() {
        unsafe { *out_height = h };
    }
    true
}

/// # Safety
/// `swapchain` must be 0 or a valid handle returned by `hm_metal_objc_swapchain_create` not yet destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_metal_objc_swapchain_destroy(swapchain: u64) {
    protect((), || {
        if let Some(mut owned) = unsafe { take_handle::<OhosSwapchain>(swapchain) } {
            owned.destroy_inner();
        }
        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_bgra8_unorm_copy_over_rgba8_blit() {
        let formats = [
            vk::SurfaceFormatKHR {
                format: vk::Format::R8G8B8A8_UNORM,
                color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
            },
            vk::SurfaceFormatKHR {
                format: vk::Format::B8G8R8A8_UNORM,
                color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
            },
        ];
        let chosen = choose_surface_format(&formats).unwrap();
        assert_eq!(chosen.format.format, vk::Format::B8G8R8A8_UNORM);
        assert!(!chosen.needs_blit);
    }

    #[test]
    fn falls_back_to_rgba8_unorm_with_blit() {
        let formats = [vk::SurfaceFormatKHR {
            format: vk::Format::R8G8B8A8_UNORM,
            color_space: vk::ColorSpaceKHR::SRGB_NONLINEAR,
        }];
        let chosen = choose_surface_format(&formats).unwrap();
        assert_eq!(chosen.format.format, vk::Format::R8G8B8A8_UNORM);
        assert!(chosen.needs_blit);
    }

    #[test]
    fn prefers_mailbox_then_fifo() {
        assert_eq!(
            choose_present_mode(&[vk::PresentModeKHR::FIFO, vk::PresentModeKHR::MAILBOX]),
            vk::PresentModeKHR::MAILBOX
        );
        assert_eq!(
            choose_present_mode(&[vk::PresentModeKHR::FIFO, vk::PresentModeKHR::IMMEDIATE]),
            vk::PresentModeKHR::FIFO
        );
    }

    #[test]
    fn rgba_blit_msl_compiles_to_valid_air_and_library() {
        let air = crate::msl_compiler::compile_msl_to_air(RGBA_BLIT_MSL)
            .expect("RGBA_BLIT_MSL must compile to LLVM AIR v2");
        assert!(!air.is_empty());
        let lib = metal2vulkan::library::Library::from_air(&air)
            .expect("RGBA_BLIT_MSL AIR must parse in metal2vulkan");
        assert!(lib.function("rgbaBlitVert").is_ok());
        assert!(lib.function("rgbaBlitFrag").is_ok());
    }

    #[test]
    fn duo_fold_msl_compiles_to_valid_air_and_library() {
        let air = crate::msl_compiler::compile_msl_to_air(DUO_FOLD_MSL)
            .expect("DUO_FOLD_MSL must compile to LLVM AIR v2");
        assert!(!air.is_empty());
        let lib = metal2vulkan::library::Library::from_air(&air)
            .expect("DUO_FOLD_MSL AIR must parse in metal2vulkan");
        assert!(lib.function("duoFoldVert").is_ok());
        assert!(lib.function("duoFoldFrag").is_ok());
    }

    #[test]
    fn clamps_image_count_to_capabilities() {
        let caps = vk::SurfaceCapabilitiesKHR {
            min_image_count: 2,
            max_image_count: 3,
            ..Default::default()
        };
        assert_eq!(choose_image_count(&caps), 3);
        let uncapped = vk::SurfaceCapabilitiesKHR {
            min_image_count: 2,
            max_image_count: 0,
            ..Default::default()
        };
        assert_eq!(choose_image_count(&uncapped), 3);
    }
}
