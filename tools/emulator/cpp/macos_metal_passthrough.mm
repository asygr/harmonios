// Native macOS Metal.framework passthrough backend for the zero-cost `vgpu`
// abstraction (`runtime/src/vgpu/mod.rs`).
//
// Directly executes iOS guest Metal AIR libraries, MSL sources, render/compute
// pipelines, samplers, depth-stencil states, and encoders on the host Apple
// Silicon Metal GPU — completely bypassing metal2vulkan (SPIR-V) and MoltenVK.

#import <Foundation/Foundation.h>
#import <Metal/Metal.h>

#include "metal_objc_ffi.h"

#include <algorithm>
#include <atomic>
#include <cstring>
#include <mutex>
#include <string>
#include <unordered_map>

namespace {

std::mutex g_state_mu;
id<MTLDevice> g_shared_device = nil;
id<MTLCommandQueue> g_shared_queue = nil;
id<MTLCommandBuffer> g_last_committed_cb = nil;
std::unordered_map<uint32_t, id<MTLTexture>> g_iosurface_textures;
std::unordered_map<uint64_t, uint32_t> g_texture_swizzles;

static inline uint64_t retain_handle(id obj) {
    if (!obj) return 0;
    return reinterpret_cast<uint64_t>((__bridge_retained void *)obj);
}

static inline void release_handle(uint64_t h) {
    if (!h) return;
    id obj = (__bridge_transfer id)reinterpret_cast<void *>(h);
    (void)obj;
}

template <typename T>
static inline T borrow_handle(uint64_t h) {
    if (!h) return nil;
    return (__bridge T)reinterpret_cast<void *>(h);
}

static int32_t copy_nsstring_out(NSString *str, char *out, size_t len) {
    if (!out || len == 0) return 1;
    const char *utf8 = str ? [str UTF8String] : "";
    if (!utf8) utf8 = "";
    size_t n = std::min(std::strlen(utf8), len - 1);
    std::memcpy(out, utf8, n);
    out[n] = '\0';
    return 0;
}

static MTLTextureSwizzle decode_swizzle_ch(uint32_t ch) {
    switch (ch & 0xFF) {
        case 0: return MTLTextureSwizzleZero;
        case 1: return MTLTextureSwizzleOne;
        case 2: return MTLTextureSwizzleRed;
        case 3: return MTLTextureSwizzleGreen;
        case 4: return MTLTextureSwizzleBlue;
        case 5: return MTLTextureSwizzleAlpha;
        default: return MTLTextureSwizzleRed;
    }
}

static MTLTextureSwizzleChannels decode_swizzle(uint32_t packed) {
    if (packed == 0) {
        return MTLTextureSwizzleChannelsDefault;
    }
    return MTLTextureSwizzleChannelsMake(
        decode_swizzle_ch(packed & 0xFF),
        decode_swizzle_ch((packed >> 8) & 0xFF),
        decode_swizzle_ch((packed >> 16) & 0xFF),
        decode_swizzle_ch((packed >> 24) & 0xFF)
    );
}

static MTLStorageMode map_storage_mode(uint64_t sm) {
    // On Apple Silicon Unified Memory, Shared is zero-copy for both CPU & GPU.
    // Keep Memoryless as Memoryless when requested; map Private -> Private for
    // pure GPU attachments unless IOSurface readback is needed.
    switch (sm) {
        case 0: return MTLStorageModeShared;
        case 2: return MTLStorageModePrivate;
        case 3: return MTLStorageModeMemoryless;
        default: return MTLStorageModeShared;
    }
}

static id<MTLDevice> ensure_shared_device() {
    std::lock_guard<std::mutex> lk(g_state_mu);
    if (!g_shared_device) {
        g_shared_device = MTLCreateSystemDefaultDevice();
        if (g_shared_device) {
            fprintf(stderr, "[vgpu:metal] native macOS Metal passthrough active: %s\n",
                    [[g_shared_device name] UTF8String]);
        }
    }
    return g_shared_device;
}

static id<MTLCommandQueue> ensure_shared_queue() {
    id<MTLDevice> dev = ensure_shared_device();
    std::lock_guard<std::mutex> lk(g_state_mu);
    if (!g_shared_queue && dev) {
        g_shared_queue = [dev newCommandQueue];
    }
    return g_shared_queue;
}

} // namespace

@interface HmNativeRenderPipeline : NSObject
@property (nonatomic, strong) id<MTLRenderPipelineState> state;
@property (nonatomic, strong) MTLRenderPipelineReflection *reflection;
@end

@implementation HmNativeRenderPipeline
@end

// ============================================================================
// Device & Queue
// ============================================================================

static uint64_t nm_device_create() {
    @autoreleasepool {
        return retain_handle(ensure_shared_device());
    }
}

static uint64_t nm_get_shared_device() {
    return nm_device_create();
}

static uint64_t nm_get_shared_queue() {
    @autoreleasepool {
        return retain_handle(ensure_shared_queue());
    }
}

static uint64_t nm_device_clone(uint64_t dev) {
    @autoreleasepool {
        return retain_handle(borrow_handle<id<MTLDevice>>(dev));
    }
}

static void nm_device_release(uint64_t dev) {
    @autoreleasepool { release_handle(dev); }
}

static int32_t nm_device_name(uint64_t dev, char *out, size_t len) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) return 1;
        return copy_nsstring_out(d.name, out, len);
    }
}

static uint64_t nm_device_registry_id(uint64_t dev) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        return d ? d.registryID : 0;
    }
}

static uint64_t nm_device_max_buffer_length(uint64_t dev) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        return d ? (uint64_t)d.maxBufferLength : (256ULL * 1024 * 1024);
    }
}

static uint64_t nm_device_max_color_attachments(uint64_t dev) {
    (void)dev;
    return 8;
}

static uint64_t nm_device_max_threadgroup_memory_length(uint64_t dev) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        return d ? (uint64_t)d.maxThreadgroupMemoryLength : (32ULL * 1024);
    }
}

static int32_t nm_device_max_threads_per_threadgroup(uint64_t dev, uint64_t *w, uint64_t *h, uint64_t *d_out) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) return 1;
        MTLSize s = d.maxThreadsPerThreadgroup;
        if (w) *w = s.width;
        if (h) *h = s.height;
        if (d_out) *d_out = s.depth;
        return 0;
    }
}

static bool nm_device_supports_family(uint64_t dev, int64_t family) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) return false;
        return [d supportsFamily:(MTLGPUFamily)family];
    }
}

static bool nm_device_supports_sample_count(uint64_t dev, uint64_t count) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) return false;
        return [d supportsTextureSampleCount:(NSUInteger)count];
    }
}

static bool nm_device_supports_framebuffer_fetch(uint64_t dev) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        return d != nil;
    }
}

static bool nm_device_dual_source_blend(uint64_t dev) {
    (void)dev;
    return true;
}

static uint64_t nm_device_new_command_queue(uint64_t dev) {
    (void)dev;
    return nm_get_shared_queue();
}

static uint64_t nm_queue_clone(uint64_t q) {
    @autoreleasepool { return retain_handle(borrow_handle<id<MTLCommandQueue>>(q)); }
}

static void nm_queue_release(uint64_t q) {
    @autoreleasepool { release_handle(q); }
}

static uint64_t nm_queue_device(uint64_t q) {
    @autoreleasepool {
        id<MTLCommandQueue> queue = borrow_handle<id<MTLCommandQueue>>(q);
        return queue ? retain_handle(queue.device) : 0;
    }
}

static uint64_t nm_queue_command_buffer(uint64_t q) {
    @autoreleasepool {
        id<MTLCommandQueue> queue = borrow_handle<id<MTLCommandQueue>>(q);
        if (!queue) return 0;
        id<MTLCommandBuffer> cb = [queue commandBuffer];
        return retain_handle(cb);
    }
}

// ============================================================================
// Buffers
// ============================================================================

static uint64_t nm_device_new_buffer(uint64_t dev, const uint8_t *bytes, uint64_t len, uint64_t opts) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d) return 0;
        // Force Shared storage so CPU contents() is always accessible on Apple Silicon.
        MTLResourceOptions ro = (MTLResourceOptions)(opts & ~0xF0ULL) | MTLResourceStorageModeShared;
        id<MTLBuffer> buf = bytes
            ? [d newBufferWithBytes:bytes length:(NSUInteger)len options:ro]
            : [d newBufferWithLength:(NSUInteger)len options:ro];
        return retain_handle(buf);
    }
}

static void nm_buffer_release(uint64_t buf) {
    @autoreleasepool { release_handle(buf); }
}

static uint64_t nm_buffer_length(uint64_t buf) {
    @autoreleasepool {
        id<MTLBuffer> b = borrow_handle<id<MTLBuffer>>(buf);
        return b ? (uint64_t)b.length : 0;
    }
}

static void *nm_buffer_contents(uint64_t buf) {
    @autoreleasepool {
        id<MTLBuffer> b = borrow_handle<id<MTLBuffer>>(buf);
        return b ? [b contents] : nullptr;
    }
}

// ============================================================================
// Textures & IOSurface
// ============================================================================

static uint64_t nm_device_new_texture_ex2(
    uint64_t dev, uint64_t w, uint64_t h, uint64_t depth,
    uint64_t mips, uint64_t arr, uint64_t samples, uint64_t type,
    uint32_t usage, uint64_t fmt, uint64_t storage, uint32_t swizzle
) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d || w == 0 || h == 0) return 0;
        MTLTextureDescriptor *desc = [[MTLTextureDescriptor alloc] init];
        desc.textureType = (MTLTextureType)type;
        desc.pixelFormat = (MTLPixelFormat)fmt;
        desc.width = (NSUInteger)w;
        desc.height = (NSUInteger)h;
        desc.depth = (NSUInteger)std::max<uint64_t>(depth, 1);
        desc.mipmapLevelCount = (NSUInteger)std::max<uint64_t>(mips, 1);
        desc.arrayLength = (NSUInteger)std::max<uint64_t>(arr, 1);
        desc.sampleCount = (NSUInteger)std::max<uint64_t>(samples, 1);
        desc.usage = (MTLTextureUsage)usage;
        MTLStorageMode sm = map_storage_mode(storage);
        // Multisample textures must be Private or Memoryless on Metal.
        if (desc.sampleCount > 1 && sm == MTLStorageModeShared) {
            sm = MTLStorageModePrivate;
        }
        desc.storageMode = sm;
        if (swizzle != 0) {
            desc.swizzle = decode_swizzle(swizzle);
        }
        id<MTLTexture> tex = [d newTextureWithDescriptor:desc];
        uint64_t handle = retain_handle(tex);
        if (handle && swizzle != 0) {
            std::lock_guard<std::mutex> lk(g_state_mu);
            g_texture_swizzles[handle] = swizzle;
        }
        return handle;
    }
}

static uint64_t nm_iosurface_ensure_texture(
    uint64_t dev, uint32_t surface_id, uint64_t w, uint64_t h,
    uint64_t fmt, uint32_t usage, uint64_t storage, uint32_t owner_pid
) {
    (void)storage;
    (void)owner_pid;
    @autoreleasepool {
        if (surface_id == 0 || w == 0 || h == 0) return 0;
        MTLPixelFormat pf = (fmt != 0) ? (MTLPixelFormat)fmt : MTLPixelFormatBGRA8Unorm;
        {
            std::lock_guard<std::mutex> lk(g_state_mu);
            auto it = g_iosurface_textures.find(surface_id);
            if (it != g_iosurface_textures.end() && it->second != nil) {
                id<MTLTexture> existing = it->second;
                if (existing.width == w && existing.height == h) {
                    if (existing.pixelFormat == pf) {
                        return retain_handle(existing);
                    }
                    id<MTLTexture> view = [existing newTextureViewWithPixelFormat:pf];
                    if (view) return retain_handle(view);
                }
            }
        }
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d) return 0;

        MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:pf
                                                                                        width:(NSUInteger)w
                                                                                       height:(NSUInteger)h
                                                                                    mipmapped:NO];
        // Compressed formats (ASTC) cannot have RenderTarget usage.
        bool is_astc = (pf >= 186 && pf <= 221);
        desc.usage = is_astc
            ? ((MTLTextureUsage)usage | MTLTextureUsageShaderRead)
            : ((MTLTextureUsage)usage | MTLTextureUsageRenderTarget | MTLTextureUsageShaderRead | MTLTextureUsagePixelFormatView);
        desc.storageMode = MTLStorageModeShared;

        id<MTLTexture> tex = [d newTextureWithDescriptor:desc];
        if (!tex) return 0;
        {
            std::lock_guard<std::mutex> lk(g_state_mu);
            g_iosurface_textures[surface_id] = tex;
        }
        return retain_handle(tex);
    }
}

static bool nm_sync_iosurface_to_cpu(
    uint32_t surface_id, uint8_t *dst_ptr, size_t alloc_size,
    uint32_t width, uint32_t height, uint32_t bytes_per_row, uint32_t current_seed
) {
    (void)current_seed;
    @autoreleasepool {
        if (surface_id == 0 || !dst_ptr || width == 0 || height == 0 || bytes_per_row == 0) {
            return false;
        }
        size_t need = (size_t)bytes_per_row * (size_t)height;
        if (need == 0 || need > alloc_size) return false;

        id<MTLTexture> tex = nil;
        id<MTLCommandBuffer> cb = nil;
        {
            std::lock_guard<std::mutex> lk(g_state_mu);
            auto it = g_iosurface_textures.find(surface_id);
            if (it != g_iosurface_textures.end()) tex = it->second;
            cb = g_last_committed_cb;
        }
        if (!tex) return false;
        if (cb && cb.status < MTLCommandBufferStatusCompleted) {
            [cb waitUntilCompleted];
        }
        NSUInteger copyW = std::min<NSUInteger>(width, tex.width);
        NSUInteger copyH = std::min<NSUInteger>(height, tex.height);
        if (copyW == 0 || copyH == 0) return false;
        [tex getBytes:dst_ptr
          bytesPerRow:(NSUInteger)bytes_per_row
           fromRegion:MTLRegionMake2D(0, 0, copyW, copyH)
          mipmapLevel:0];
        return true;
    }
}

static uint64_t nm_buffer_new_texture(
    uint64_t buf, uint64_t w, uint64_t h, uint64_t d,
    uint64_t mips, uint64_t arr, uint64_t samples, uint64_t type,
    uint32_t usage, uint64_t fmt, uint32_t swizzle,
    uint64_t offset, uint64_t bpr, uint64_t bpi, uint64_t is_linear_spi
) {
    (void)bpi; (void)is_linear_spi;
    @autoreleasepool {
        id<MTLBuffer> b = borrow_handle<id<MTLBuffer>>(buf);
        if (!b || w == 0 || h == 0) return 0;
        MTLTextureDescriptor *desc = [[MTLTextureDescriptor alloc] init];
        desc.textureType = (MTLTextureType)type;
        desc.pixelFormat = (MTLPixelFormat)fmt;
        desc.width = (NSUInteger)w;
        desc.height = (NSUInteger)h;
        desc.depth = (NSUInteger)std::max<uint64_t>(d, 1);
        desc.mipmapLevelCount = (NSUInteger)std::max<uint64_t>(mips, 1);
        desc.arrayLength = (NSUInteger)std::max<uint64_t>(arr, 1);
        desc.sampleCount = (NSUInteger)std::max<uint64_t>(samples, 1);
        desc.usage = (MTLTextureUsage)usage;
        desc.storageMode = b.storageMode;
        if (swizzle != 0) desc.swizzle = decode_swizzle(swizzle);
        id<MTLTexture> tex = [b newTextureWithDescriptor:desc offset:(NSUInteger)offset bytesPerRow:(NSUInteger)bpr];
        return retain_handle(tex);
    }
}

static uint64_t nm_texture_clone(uint64_t tex) {
    @autoreleasepool { return retain_handle(borrow_handle<id<MTLTexture>>(tex)); }
}

static uint64_t nm_texture_device(uint64_t tex) {
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        return t ? retain_handle(t.device) : 0;
    }
}

static uint64_t nm_texture_new_view(uint64_t tex, uint64_t fmt) {
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t) return 0;
        return retain_handle([t newTextureViewWithPixelFormat:(MTLPixelFormat)fmt]);
    }
}

static uint64_t nm_texture_new_view_range(
    uint64_t tex, uint64_t fmt, uint64_t type,
    uint64_t lvl_start, uint64_t lvl_len, uint64_t slc_start, uint64_t slc_len
) {
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t) return 0;
        return retain_handle([t newTextureViewWithPixelFormat:(MTLPixelFormat)fmt
                                                  textureType:(MTLTextureType)type
                                                       levels:NSMakeRange(lvl_start, lvl_len)
                                                       slices:NSMakeRange(slc_start, slc_len)]);
    }
}

static uint64_t nm_texture_new_view_swizzle(
    uint64_t tex, uint64_t fmt, uint64_t type,
    uint64_t lvl_start, uint64_t lvl_len, uint64_t slc_start, uint64_t slc_len, uint32_t swizzle
) {
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t) return 0;
        id<MTLTexture> v = [t newTextureViewWithPixelFormat:(MTLPixelFormat)fmt
                                                textureType:(MTLTextureType)type
                                                     levels:NSMakeRange(lvl_start, lvl_len)
                                                     slices:NSMakeRange(slc_start, slc_len)
                                                    swizzle:decode_swizzle(swizzle)];
        uint64_t h = retain_handle(v);
        if (h && swizzle != 0) {
            std::lock_guard<std::mutex> lk(g_state_mu);
            g_texture_swizzles[h] = swizzle;
        }
        return h;
    }
}

static uint32_t nm_texture_swizzle(uint64_t tex) {
    std::lock_guard<std::mutex> lk(g_state_mu);
    auto it = g_texture_swizzles.find(tex);
    return it != g_texture_swizzles.end() ? it->second : 0;
}

static void nm_texture_release(uint64_t tex) {
    {
        std::lock_guard<std::mutex> lk(g_state_mu);
        g_texture_swizzles.erase(tex);
    }
    @autoreleasepool { release_handle(tex); }
}

static int32_t nm_texture_info(uint64_t tex, HmMetalTextureInfo *info) {
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t || !info) return 1;
        std::memset(info, 0, sizeof(*info));
        info->device_registry_id = t.device.registryID;
        info->pixel_format = (uint64_t)t.pixelFormat;
        info->texture_type = (uint64_t)t.textureType;
        info->width = (uint64_t)t.width;
        info->height = (uint64_t)t.height;
        info->depth = (uint64_t)t.depth;
        info->mipmap_level_count = (uint64_t)t.mipmapLevelCount;
        info->array_length = (uint64_t)t.arrayLength;
        info->sample_count = (uint64_t)t.sampleCount;
        info->usage = (uint64_t)t.usage;
        info->storage_mode = (uint64_t)t.storageMode;
        info->cpu_cache_mode = (uint64_t)t.cpuCacheMode;
        info->hazard_tracking_mode = (uint64_t)t.hazardTrackingMode;
        info->resource_options = (uint64_t)t.resourceOptions;
        info->allow_gpu_optimized_contents = t.allowGPUOptimizedContents ? 1 : 0;
        return 0;
    }
}

static int32_t nm_texture_get_bytes(
    uint64_t tex, void *out, size_t out_len,
    uint64_t bpr, uint64_t bpi, const HmMetalRegion *region, uint64_t level, uint64_t slice
) {
    (void)out_len;
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t || !out || !region) return 1;
        MTLRegion r = MTLRegionMake3D(region->origin_x, region->origin_y, region->origin_z,
                                      region->width, region->height, std::max<uint64_t>(region->depth, 1));
        [t getBytes:out bytesPerRow:(NSUInteger)bpr bytesPerImage:(NSUInteger)bpi
         fromRegion:r mipmapLevel:(NSUInteger)level slice:(NSUInteger)slice];
        return 0;
    }
}

static int32_t nm_texture_replace_region(
    uint64_t tex, const void *bytes, size_t bytes_len,
    uint64_t bpr, uint64_t bpi, const HmMetalRegion *region, uint64_t level, uint64_t slice
) {
    (void)bytes_len;
    @autoreleasepool {
        id<MTLTexture> t = borrow_handle<id<MTLTexture>>(tex);
        if (!t || !bytes || !region) return 1;
        if (t.storageMode == MTLStorageModePrivate) return 0;
        MTLRegion r = MTLRegionMake3D(region->origin_x, region->origin_y, region->origin_z,
                                      region->width, region->height, std::max<uint64_t>(region->depth, 1));
        [t replaceRegion:r mipmapLevel:(NSUInteger)level slice:(NSUInteger)slice
               withBytes:bytes bytesPerRow:(NSUInteger)bpr bytesPerImage:(NSUInteger)bpi];
        return 0;
    }
}

static uint64_t nm_texture_protection_options(uint64_t tex) {
    (void)tex;
    return 0;
}

static uint64_t nm_texture_copy_on_command_buffer(uint64_t tex, uint64_t cb_h) {
    @autoreleasepool {
        id<MTLTexture> src = borrow_handle<id<MTLTexture>>(tex);
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!src || !cb) return 0;
        MTLTextureDescriptor *desc = [MTLTextureDescriptor texture2DDescriptorWithPixelFormat:src.pixelFormat
                                                                                        width:src.width
                                                                                       height:src.height
                                                                                    mipmapped:NO];
        desc.storageMode = MTLStorageModeShared;
        desc.usage = src.usage | MTLTextureUsageShaderRead;
        id<MTLTexture> dst = [src.device newTextureWithDescriptor:desc];
        if (!dst) return 0;
        id<MTLBlitCommandEncoder> blit = [cb blitCommandEncoder];
        [blit copyFromTexture:src sourceSlice:0 sourceLevel:0
                 sourceOrigin:MTLOriginMake(0, 0, 0)
                   sourceSize:MTLSizeMake(src.width, src.height, 1)
                    toTexture:dst destinationSlice:0 destinationLevel:0
            destinationOrigin:MTLOriginMake(0, 0, 0)];
        [blit endEncoding];
        return retain_handle(dst);
    }
}

static int32_t nm_texture_copy_to_buffer_on_command_buffer(
    uint64_t tex, uint64_t buf, uint64_t cb_h, uint64_t bpr, uint64_t bpi
) {
    @autoreleasepool {
        id<MTLTexture> src = borrow_handle<id<MTLTexture>>(tex);
        id<MTLBuffer> dst = borrow_handle<id<MTLBuffer>>(buf);
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!src || !dst || !cb) return 1;
        id<MTLBlitCommandEncoder> blit = [cb blitCommandEncoder];
        [blit copyFromTexture:src sourceSlice:0 sourceLevel:0
                 sourceOrigin:MTLOriginMake(0, 0, 0)
                   sourceSize:MTLSizeMake(src.width, src.height, 1)
                     toBuffer:dst destinationOffset:0
       destinationBytesPerRow:(NSUInteger)bpr destinationBytesPerImage:(NSUInteger)bpi];
        [blit endEncoding];
        return 0;
    }
}

// ============================================================================
// Libraries & Functions
// ============================================================================

static uint64_t nm_device_new_library_with_data(uint64_t dev, const uint8_t *data, size_t len) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d || !data || len == 0) return 0;
        dispatch_data_t dd = dispatch_data_create(data, len, dispatch_get_global_queue(0, 0), DISPATCH_DATA_DESTRUCTOR_DEFAULT);
        NSError *err = nil;
        id<MTLLibrary> lib = [d newLibraryWithData:dd error:&err];
        if (!lib && err) {
            fprintf(stderr, "[vgpu:metal] newLibraryWithData(%zu B) failed: %s\n",
                    len, [[err localizedDescription] UTF8String]);
        }
        return retain_handle(lib);
    }
}

static uint64_t nm_device_new_library_with_source(uint64_t dev, const uint8_t *src, size_t len) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d || !src || len == 0) return 0;
        NSString *nsSrc = [[NSString alloc] initWithBytes:src length:len encoding:NSUTF8StringEncoding];
        if (!nsSrc) return 0;
        NSError *err = nil;
        id<MTLLibrary> lib = [d newLibraryWithSource:nsSrc options:nil error:&err];
        if (!lib && err) {
            fprintf(stderr, "[vgpu:metal] newLibraryWithSource failed: %s\n",
                    [[err localizedDescription] UTF8String]);
        }
        return retain_handle(lib);
    }
}

static uint64_t nm_library_clone(uint64_t lib) {
    @autoreleasepool { return retain_handle(borrow_handle<id<MTLLibrary>>(lib)); }
}

static void nm_library_release(uint64_t lib) {
    @autoreleasepool { release_handle(lib); }
}

static uint64_t nm_library_new_function(uint64_t lib, const char *name) {
    @autoreleasepool {
        id<MTLLibrary> l = borrow_handle<id<MTLLibrary>>(lib);
        if (!l || !name) return 0;
        NSString *nsName = [NSString stringWithUTF8String:name];
        return retain_handle([l newFunctionWithName:nsName]);
    }
}

static uint64_t nm_library_new_function_descriptor(
    uint64_t lib, const char *name, uint64_t options,
    uint64_t has_constants, const HmMetalFunctionConstantValue *constants, uint64_t count
) {
    (void)options;
    @autoreleasepool {
        id<MTLLibrary> l = borrow_handle<id<MTLLibrary>>(lib);
        if (!l || !name) return 0;
        NSString *nsName = [NSString stringWithUTF8String:name];
        if (!has_constants || !constants || count == 0) {
            return retain_handle([l newFunctionWithName:nsName]);
        }
        MTLFunctionConstantValues *fcv = [[MTLFunctionConstantValues alloc] init];
        for (uint64_t i = 0; i < count; ++i) {
            const auto &c = constants[i];
            if (!c.bytes) continue;
            if (c.use_index) {
                [fcv setConstantValue:c.bytes type:(MTLDataType)c.data_type atIndex:(NSUInteger)c.index];
            } else if (c.name) {
                NSString *cname = [NSString stringWithUTF8String:c.name];
                [fcv setConstantValue:c.bytes type:(MTLDataType)c.data_type withName:cname];
            }
        }
        NSError *err = nil;
        id<MTLFunction> fn = [l newFunctionWithName:nsName constantValues:fcv error:&err];
        if (!fn && err) {
            fprintf(stderr, "[vgpu:metal] newFunctionWithName(%s, constants=%llu) failed: %s\n",
                    name, (unsigned long long)count, [[err localizedDescription] UTF8String]);
        }
        return retain_handle(fn);
    }
}

static uint64_t nm_function_clone(uint64_t fn) {
    @autoreleasepool { return retain_handle(borrow_handle<id<MTLFunction>>(fn)); }
}

static void nm_function_release(uint64_t fn) {
    @autoreleasepool { release_handle(fn); }
}

static uint64_t nm_function_type(uint64_t fn) {
    @autoreleasepool {
        id<MTLFunction> f = borrow_handle<id<MTLFunction>>(fn);
        return f ? (uint64_t)f.functionType : 0;
    }
}

static int32_t nm_function_name(uint64_t fn, char *out, size_t len) {
    @autoreleasepool {
        id<MTLFunction> f = borrow_handle<id<MTLFunction>>(fn);
        if (!f) return 1;
        return copy_nsstring_out(f.name, out, len);
    }
}

static size_t nm_function_vertex_attributes(uint64_t fn, HmMetalVertexAttrReflection *out, size_t cap) {
    @autoreleasepool {
        id<MTLFunction> f = borrow_handle<id<MTLFunction>>(fn);
        if (!f) return 0;
        NSArray<MTLVertexAttribute *> *attrs = f.vertexAttributes;
        if (!attrs) return 0;
        size_t n = attrs.count;
        if (out && cap > 0) {
            size_t copy_n = std::min(n, cap);
            for (size_t i = 0; i < copy_n; ++i) {
                MTLVertexAttribute *a = attrs[i];
                std::memset(&out[i], 0, sizeof(out[i]));
                copy_nsstring_out(a.name, out[i].name, sizeof(out[i].name));
                out[i].attribute_index = (uint64_t)a.attributeIndex;
                out[i].attribute_type = (uint64_t)a.attributeType;
                out[i].active = a.active ? 1 : 0;
                out[i].patch_data = a.patchData ? 1 : 0;
                out[i].patch_control_point_data = a.patchControlPointData ? 1 : 0;
            }
        }
        return n;
    }
}

// ============================================================================
// Pipelines, Reflection, Samplers, DepthStencil
// ============================================================================

static uint64_t nm_device_new_render_pipeline_ex(
    uint64_t dev, uint64_t vertex, uint64_t fragment,
    const HmMetalColorAttachmentInfo *att, const HmMetalVertexAttributeInfo *attrs, uint64_t attr_count,
    const HmMetalVertexLayoutInfo *layouts, uint64_t layout_count,
    uint64_t depth_fmt, uint64_t stencil_fmt, uint64_t sample_count
) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d) return 0;
        MTLRenderPipelineDescriptor *desc = [[MTLRenderPipelineDescriptor alloc] init];
        desc.vertexFunction = borrow_handle<id<MTLFunction>>(vertex);
        desc.fragmentFunction = borrow_handle<id<MTLFunction>>(fragment);
        desc.rasterSampleCount = (NSUInteger)std::max<uint64_t>(sample_count, 1);
        desc.depthAttachmentPixelFormat = (MTLPixelFormat)depth_fmt;
        desc.stencilAttachmentPixelFormat = (MTLPixelFormat)stencil_fmt;

        if (att) {
            MTLRenderPipelineColorAttachmentDescriptor *ca = desc.colorAttachments[0];
            ca.pixelFormat = (MTLPixelFormat)att->pixel_format;
            ca.blendingEnabled = att->blending_enabled != 0;
            ca.sourceRGBBlendFactor = (MTLBlendFactor)att->source_rgb_blend_factor;
            ca.destinationRGBBlendFactor = (MTLBlendFactor)att->destination_rgb_blend_factor;
            ca.rgbBlendOperation = (MTLBlendOperation)att->rgb_blend_operation;
            ca.sourceAlphaBlendFactor = (MTLBlendFactor)att->source_alpha_blend_factor;
            ca.destinationAlphaBlendFactor = (MTLBlendFactor)att->destination_alpha_blend_factor;
            ca.alphaBlendOperation = (MTLBlendOperation)att->alpha_blend_operation;
            ca.writeMask = (MTLColorWriteMask)att->write_mask;
        }

        if ((attrs && attr_count > 0) || (layouts && layout_count > 0)) {
            MTLVertexDescriptor *vd = [MTLVertexDescriptor vertexDescriptor];
            for (uint64_t i = 0; i < attr_count && attrs; ++i) {
                if (attrs[i].index < 31) {
                    vd.attributes[attrs[i].index].format = (MTLVertexFormat)attrs[i].format;
                    vd.attributes[attrs[i].index].offset = (NSUInteger)attrs[i].offset;
                    vd.attributes[attrs[i].index].bufferIndex = (NSUInteger)attrs[i].buffer_index;
                }
            }
            for (uint64_t i = 0; i < layout_count && layouts; ++i) {
                if (layouts[i].buffer_index < 31) {
                    vd.layouts[layouts[i].buffer_index].stride = (NSUInteger)layouts[i].stride;
                    vd.layouts[layouts[i].buffer_index].stepFunction = (MTLVertexStepFunction)layouts[i].step_function;
                    vd.layouts[layouts[i].buffer_index].stepRate = (NSUInteger)std::max<uint64_t>(layouts[i].step_rate, 1);
                }
            }
            desc.vertexDescriptor = vd;
        }

        MTLRenderPipelineReflection *refl = nil;
        NSError *err = nil;
        id<MTLRenderPipelineState> pso = [d newRenderPipelineStateWithDescriptor:desc
                                                                         options:MTLPipelineOptionArgumentInfo | MTLPipelineOptionBufferTypeInfo
                                                                      reflection:&refl
                                                                           error:&err];
        if (!pso) {
            fprintf(stderr, "[vgpu:metal] newRenderPipelineState failed: %s\n",
                    err ? [[err localizedDescription] UTF8String] : "unknown");
            return 0;
        }
        HmNativeRenderPipeline *wrap = [[HmNativeRenderPipeline alloc] init];
        wrap.state = pso;
        wrap.reflection = refl;
        return retain_handle(wrap);
    }
}

static uint64_t nm_pipeline_clone(uint64_t p) {
    @autoreleasepool { return retain_handle(borrow_handle<HmNativeRenderPipeline *>(p)); }
}

static void nm_pipeline_release(uint64_t p) {
    @autoreleasepool { release_handle(p); }
}

static uint64_t nm_render_pipeline_compiled_reflection(uint64_t p) {
    @autoreleasepool {
        HmNativeRenderPipeline *wrap = borrow_handle<HmNativeRenderPipeline *>(p);
        return (wrap && wrap.reflection) ? retain_handle(wrap.reflection) : 0;
    }
}

static void nm_reflection_release(uint64_t r) { @autoreleasepool { release_handle(r); } }
static void nm_struct_type_release(uint64_t s) { @autoreleasepool { release_handle(s); } }
static void nm_array_type_release(uint64_t a) { @autoreleasepool { release_handle(a); } }

static uint64_t nm_reflection_binding_count(uint64_t refl_h, uint32_t stage) {
    @autoreleasepool {
        MTLRenderPipelineReflection *refl = borrow_handle<MTLRenderPipelineReflection *>(refl_h);
        if (!refl) return 0;
        NSArray<id<MTLBinding>> *bindings = (stage == 0) ? refl.vertexBindings : refl.fragmentBindings;
        return bindings ? (uint64_t)bindings.count : 0;
    }
}

static uint64_t nm_reflection_binding_info(uint64_t refl_h, uint32_t stage, uint64_t idx, HmMetalBindingInfo *out) {
    @autoreleasepool {
        MTLRenderPipelineReflection *refl = borrow_handle<MTLRenderPipelineReflection *>(refl_h);
        if (!refl || !out) return 0;
        NSArray<id<MTLBinding>> *bindings = (stage == 0) ? refl.vertexBindings : refl.fragmentBindings;
        if (!bindings || idx >= bindings.count) return 0;
        id<MTLBinding> b = bindings[(NSUInteger)idx];
        std::memset(out, 0, sizeof(*out));
        out->binding_type = (uint64_t)b.type;
        out->access = (uint64_t)b.access;
        out->index = (uint64_t)b.index;
        out->is_used = b.isUsed ? 1 : 0;
        out->is_argument = b.isArgument ? 1 : 0;
        if (b.name) {
            const char *utf8 = [b.name UTF8String];
            out->name_ptr = reinterpret_cast<const uint8_t *>(utf8);
            out->name_len = utf8 ? std::strlen(utf8) : 0;
        }
        if (b.type == MTLBindingTypeBuffer && [b conformsToProtocol:@protocol(MTLBufferBinding)]) {
            id<MTLBufferBinding> bb = (id<MTLBufferBinding>)b;
            out->buffer_alignment = (uint64_t)bb.bufferAlignment;
            out->buffer_data_size = (uint64_t)bb.bufferDataSize;
            out->buffer_data_type = (uint64_t)bb.bufferDataType;
            if (bb.bufferStructType) {
                out->struct_handle = retain_handle(bb.bufferStructType);
            }
        } else if (b.type == MTLBindingTypeTexture && [b conformsToProtocol:@protocol(MTLTextureBinding)]) {
            id<MTLTextureBinding> tb = (id<MTLTextureBinding>)b;
            out->texture_type = (uint64_t)tb.textureType;
            out->texture_data_type = (uint64_t)tb.textureDataType;
            out->is_depth_texture = tb.isDepthTexture ? 1 : 0;
            out->array_length = (uint64_t)tb.arrayLength;
        } else if (b.type == MTLBindingTypeThreadgroupMemory && [b conformsToProtocol:@protocol(MTLThreadgroupBinding)]) {
            id<MTLThreadgroupBinding> tg = (id<MTLThreadgroupBinding>)b;
            out->tg_alignment = (uint64_t)tg.threadgroupMemoryAlignment;
            out->tg_data_size = (uint64_t)tg.threadgroupMemoryDataSize;
        }
        return 1;
    }
}

static uint64_t nm_struct_member_count(uint64_t st_h) {
    @autoreleasepool {
        MTLStructType *st = borrow_handle<MTLStructType *>(st_h);
        return (st && st.members) ? (uint64_t)st.members.count : 0;
    }
}

static uint64_t nm_struct_member_info(uint64_t st_h, uint64_t idx, HmMetalStructMemberInfo *out) {
    @autoreleasepool {
        MTLStructType *st = borrow_handle<MTLStructType *>(st_h);
        if (!st || !st.members || idx >= st.members.count || !out) return 0;
        MTLStructMember *m = st.members[(NSUInteger)idx];
        std::memset(out, 0, sizeof(*out));
        out->offset = (uint64_t)m.offset;
        out->data_type = (uint64_t)m.dataType;
        out->argument_index = (uint64_t)m.argumentIndex;
        if (m.structType) out->struct_handle = retain_handle(m.structType);
        if (m.arrayType) out->array_handle = retain_handle(m.arrayType);
        if (m.name) {
            const char *utf8 = [m.name UTF8String];
            out->name_ptr = reinterpret_cast<const uint8_t *>(utf8);
            out->name_len = utf8 ? std::strlen(utf8) : 0;
        }
        return 1;
    }
}

static uint64_t nm_array_type_info(uint64_t arr_h, HmMetalArrayTypeInfo *out) {
    @autoreleasepool {
        MTLArrayType *arr = borrow_handle<MTLArrayType *>(arr_h);
        if (!arr || !out) return 0;
        std::memset(out, 0, sizeof(*out));
        out->element_type = (uint64_t)arr.elementType;
        out->array_length = (uint64_t)arr.arrayLength;
        out->stride = (uint64_t)arr.stride;
        if (arr.elementStructType) out->elem_struct_handle = retain_handle(arr.elementStructType);
        if (arr.elementArrayType) out->elem_array_handle = retain_handle(arr.elementArrayType);
        return 1;
    }
}

static uint64_t nm_device_new_compute_pipeline(uint64_t dev, uint64_t fn_h) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        id<MTLFunction> fn = borrow_handle<id<MTLFunction>>(fn_h);
        if (!d || !fn) return 0;
        NSError *err = nil;
        id<MTLComputePipelineState> cps = [d newComputePipelineStateWithFunction:fn error:&err];
        if (!cps && err) {
            fprintf(stderr, "[vgpu:metal] newComputePipelineState failed: %s\n",
                    [[err localizedDescription] UTF8String]);
        }
        return retain_handle(cps);
    }
}

static void nm_compute_pipeline_release(uint64_t p) { @autoreleasepool { release_handle(p); } }

static uint64_t nm_compute_pipeline_max_total_threads(uint64_t p) {
    @autoreleasepool {
        id<MTLComputePipelineState> cps = borrow_handle<id<MTLComputePipelineState>>(p);
        return cps ? (uint64_t)cps.maxTotalThreadsPerThreadgroup : 1024;
    }
}

static uint64_t nm_compute_pipeline_thread_execution_width(uint64_t p) {
    @autoreleasepool {
        id<MTLComputePipelineState> cps = borrow_handle<id<MTLComputePipelineState>>(p);
        return cps ? (uint64_t)cps.threadExecutionWidth : 32;
    }
}

static uint64_t nm_compute_pipeline_static_threadgroup_memory(uint64_t p) {
    @autoreleasepool {
        id<MTLComputePipelineState> cps = borrow_handle<id<MTLComputePipelineState>>(p);
        return cps ? (uint64_t)cps.staticThreadgroupMemoryLength : 0;
    }
}

static uint64_t nm_device_new_sampler(uint64_t dev, const HmMetalSamplerInfo *info) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d || !info) return 0;
        MTLSamplerDescriptor *sd = [[MTLSamplerDescriptor alloc] init];
        sd.minFilter = (MTLSamplerMinMagFilter)info->min_filter;
        sd.magFilter = (MTLSamplerMinMagFilter)info->mag_filter;
        sd.mipFilter = (MTLSamplerMipFilter)info->mip_filter;
        sd.sAddressMode = (MTLSamplerAddressMode)info->s_address_mode;
        sd.tAddressMode = (MTLSamplerAddressMode)info->t_address_mode;
        sd.rAddressMode = (MTLSamplerAddressMode)info->r_address_mode;
        sd.borderColor = (MTLSamplerBorderColor)info->border_color;
        sd.normalizedCoordinates = info->normalized_coordinates != 0;
        sd.maxAnisotropy = (NSUInteger)std::max<uint64_t>(info->max_anisotropy, 1);
        sd.compareFunction = (MTLCompareFunction)info->compare_function;
        sd.supportArgumentBuffers = info->support_argument_buffers != 0;
        sd.lodAverage = info->lod_average != 0;
        sd.lodMinClamp = info->lod_min_clamp;
        sd.lodMaxClamp = info->lod_max_clamp;
        return retain_handle([d newSamplerStateWithDescriptor:sd]);
    }
}

static void nm_sampler_release(uint64_t s) { @autoreleasepool { release_handle(s); } }

static uint64_t nm_device_new_depth_stencil_state(uint64_t dev, const HmMetalDepthStencilInfo *info) {
    @autoreleasepool {
        id<MTLDevice> d = borrow_handle<id<MTLDevice>>(dev);
        if (!d) d = ensure_shared_device();
        if (!d || !info) return 0;
        MTLDepthStencilDescriptor *dsd = [[MTLDepthStencilDescriptor alloc] init];
        dsd.depthCompareFunction = (MTLCompareFunction)info->depth_compare_function;
        dsd.depthWriteEnabled = info->depth_write_enabled != 0;
        if (info->has_front_stencil) {
            MTLStencilDescriptor *fs = [[MTLStencilDescriptor alloc] init];
            fs.stencilCompareFunction = (MTLCompareFunction)info->front_stencil.compare_function;
            fs.stencilFailureOperation = (MTLStencilOperation)info->front_stencil.stencil_failure_operation;
            fs.depthFailureOperation = (MTLStencilOperation)info->front_stencil.depth_failure_operation;
            fs.depthStencilPassOperation = (MTLStencilOperation)info->front_stencil.depth_stencil_pass_operation;
            fs.readMask = info->front_stencil.read_mask;
            fs.writeMask = info->front_stencil.write_mask;
            dsd.frontFaceStencil = fs;
        }
        if (info->has_back_stencil) {
            MTLStencilDescriptor *bs = [[MTLStencilDescriptor alloc] init];
            bs.stencilCompareFunction = (MTLCompareFunction)info->back_stencil.compare_function;
            bs.stencilFailureOperation = (MTLStencilOperation)info->back_stencil.stencil_failure_operation;
            bs.depthFailureOperation = (MTLStencilOperation)info->back_stencil.depth_failure_operation;
            bs.depthStencilPassOperation = (MTLStencilOperation)info->back_stencil.depth_stencil_pass_operation;
            bs.readMask = info->back_stencil.read_mask;
            bs.writeMask = info->back_stencil.write_mask;
            dsd.backFaceStencil = bs;
        }
        return retain_handle([d newDepthStencilStateWithDescriptor:dsd]);
    }
}

static void nm_depth_stencil_release(uint64_t ds) { @autoreleasepool { release_handle(ds); } }

// ============================================================================
// Command Buffers
// ============================================================================

static uint64_t nm_command_buffer_clone(uint64_t cb) {
    @autoreleasepool { return retain_handle(borrow_handle<id<MTLCommandBuffer>>(cb)); }
}

static uint64_t nm_command_buffer_device(uint64_t cb_h) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        return cb ? retain_handle(cb.device) : 0;
    }
}

static void nm_command_buffer_release(uint64_t cb) { @autoreleasepool { release_handle(cb); } }

static int32_t nm_command_buffer_commit(uint64_t cb_h) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!cb) return 1;
        [cb commit];
        {
            std::lock_guard<std::mutex> lk(g_state_mu);
            g_last_committed_cb = cb;
        }
        return 0;
    }
}

static int32_t nm_command_buffer_wait(uint64_t cb_h, uint64_t timeout_ms) {
    (void)timeout_ms;
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!cb) return 1;
        [cb waitUntilCompleted];
        return (cb.status == MTLCommandBufferStatusCompleted) ? 0 : 1;
    }
}

static int32_t nm_command_buffer_status(uint64_t cb_h) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        return cb ? (int32_t)cb.status : -1;
    }
}

static int32_t nm_command_buffer_error(uint64_t cb_h, char *out, size_t len) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!cb) return 1;
        return copy_nsstring_out(cb.error ? cb.error.localizedDescription : @"", out, len);
    }
}

static int32_t nm_command_buffer_set_protection_options(uint64_t cb, uint64_t opts) {
    (void)cb; (void)opts;
    return 0;
}

// ============================================================================
// Render Command Encoder
// ============================================================================

static uint64_t nm_command_buffer_render_encoder_ex(uint64_t cb_h, const HmMetalRenderPassInfoEx *info) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!cb || !info) return 0;
        MTLRenderPassDescriptor *rpd = [MTLRenderPassDescriptor renderPassDescriptor];
        for (int i = 0; i < 8; ++i) {
            const auto &c = info->colors[i];
            if (c.base.texture == 0) continue;
            MTLRenderPassColorAttachmentDescriptor *ca = rpd.colorAttachments[i];
            ca.texture = borrow_handle<id<MTLTexture>>(c.base.texture);
            ca.level = (NSUInteger)c.base.level;
            ca.slice = (NSUInteger)c.base.slice;
            ca.depthPlane = (NSUInteger)c.base.depth_plane;
            ca.loadAction = (MTLLoadAction)c.base.load_action;
            ca.storeAction = (MTLStoreAction)c.base.store_action;
            ca.storeActionOptions = (MTLStoreActionOptions)c.base.store_action_options;
            ca.clearColor = MTLClearColorMake(c.base.clear_red, c.base.clear_green, c.base.clear_blue, c.base.clear_alpha);
            if (c.resolve_texture != 0) {
                ca.resolveTexture = borrow_handle<id<MTLTexture>>(c.resolve_texture);
                ca.resolveLevel = (NSUInteger)c.resolve_level;
                ca.resolveSlice = (NSUInteger)c.resolve_slice;
                ca.resolveDepthPlane = (NSUInteger)c.resolve_depth_plane;
            }
        }
        if (info->depth.texture != 0) {
            rpd.depthAttachment.texture = borrow_handle<id<MTLTexture>>(info->depth.texture);
            rpd.depthAttachment.level = (NSUInteger)info->depth.level;
            rpd.depthAttachment.slice = (NSUInteger)info->depth.slice;
            rpd.depthAttachment.depthPlane = (NSUInteger)info->depth.depth_plane;
            rpd.depthAttachment.loadAction = (MTLLoadAction)info->depth.load_action;
            rpd.depthAttachment.storeAction = (MTLStoreAction)info->depth.store_action;
            rpd.depthAttachment.clearDepth = info->depth.clear_depth;
            if (info->depth.resolve_texture != 0) {
                rpd.depthAttachment.resolveTexture = borrow_handle<id<MTLTexture>>(info->depth.resolve_texture);
            }
        }
        if (info->stencil.texture != 0) {
            rpd.stencilAttachment.texture = borrow_handle<id<MTLTexture>>(info->stencil.texture);
            rpd.stencilAttachment.level = (NSUInteger)info->stencil.level;
            rpd.stencilAttachment.slice = (NSUInteger)info->stencil.slice;
            rpd.stencilAttachment.depthPlane = (NSUInteger)info->stencil.depth_plane;
            rpd.stencilAttachment.loadAction = (MTLLoadAction)info->stencil.load_action;
            rpd.stencilAttachment.storeAction = (MTLStoreAction)info->stencil.store_action;
            rpd.stencilAttachment.clearStencil = info->stencil.clear_stencil;
        }
        if (info->render_target_array_length > 0) {
            rpd.renderTargetArrayLength = (NSUInteger)info->render_target_array_length;
        }
        if (info->render_target_width > 0) {
            rpd.renderTargetWidth = (NSUInteger)info->render_target_width;
        }
        if (info->render_target_height > 0) {
            rpd.renderTargetHeight = (NSUInteger)info->render_target_height;
        }
        if (info->default_raster_sample_count > 0) {
            rpd.defaultRasterSampleCount = (NSUInteger)info->default_raster_sample_count;
        }
        id<MTLRenderCommandEncoder> enc = [cb renderCommandEncoderWithDescriptor:rpd];
        return retain_handle(enc);
    }
}

static void nm_encoder_release(uint64_t enc) { @autoreleasepool { release_handle(enc); } }

static int32_t nm_encoder_end(uint64_t enc_h) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc endEncoding];
        return 0;
    }
}

static int32_t nm_encoder_set_pipeline(uint64_t enc_h, uint64_t pipe_h) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        HmNativeRenderPipeline *wrap = borrow_handle<HmNativeRenderPipeline *>(pipe_h);
        if (!enc || !wrap || !wrap.state) return 1;
        [enc setRenderPipelineState:wrap.state];
        return 0;
    }
}

static int32_t nm_encoder_set_viewport(uint64_t enc_h, double ox, double oy, double w, double h, double zn, double zf) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        MTLViewport vp = {ox, oy, w, h, zn, zf};
        [enc setViewport:vp];
        return 0;
    }
}

static int32_t nm_encoder_set_scissor(uint64_t enc_h, uint64_t x, uint64_t y, uint64_t w, uint64_t h) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        MTLScissorRect sr = {(NSUInteger)x, (NSUInteger)y, (NSUInteger)w, (NSUInteger)h};
        [enc setScissorRect:sr];
        return 0;
    }
}

static int32_t nm_encoder_set_buffer(uint64_t enc_h, uint64_t buf_h, uint64_t off, uint64_t idx, uint64_t frag) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        id<MTLBuffer> buf = borrow_handle<id<MTLBuffer>>(buf_h);
        if (!enc) return 1;
        if (frag) [enc setFragmentBuffer:buf offset:(NSUInteger)off atIndex:(NSUInteger)idx];
        else [enc setVertexBuffer:buf offset:(NSUInteger)off atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_buffer_offset(uint64_t enc_h, uint64_t off, uint64_t idx, uint64_t frag) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        if (frag) [enc setFragmentBufferOffset:(NSUInteger)off atIndex:(NSUInteger)idx];
        else [enc setVertexBufferOffset:(NSUInteger)off atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_bytes(uint64_t enc_h, const uint8_t *bytes, uint64_t len, uint64_t idx, uint64_t frag) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc || !bytes) return 1;
        if (frag) [enc setFragmentBytes:bytes length:(NSUInteger)len atIndex:(NSUInteger)idx];
        else [enc setVertexBytes:bytes length:(NSUInteger)len atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_vertex_texture(uint64_t enc_h, uint64_t tex_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setVertexTexture:borrow_handle<id<MTLTexture>>(tex_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_fragment_texture(uint64_t enc_h, uint64_t tex_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setFragmentTexture:borrow_handle<id<MTLTexture>>(tex_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_vertex_sampler(uint64_t enc_h, uint64_t samp_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setVertexSamplerState:borrow_handle<id<MTLSamplerState>>(samp_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_fragment_sampler(uint64_t enc_h, uint64_t samp_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setFragmentSamplerState:borrow_handle<id<MTLSamplerState>>(samp_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_depth_stencil_state(uint64_t enc_h, uint64_t ds_h) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setDepthStencilState:borrow_handle<id<MTLDepthStencilState>>(ds_h)];
        return 0;
    }
}

static int32_t nm_encoder_set_stencil_reference_value(uint64_t enc_h, uint32_t val) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setStencilReferenceValue:val];
        return 0;
    }
}

static int32_t nm_encoder_set_stencil_reference_values(uint64_t enc_h, uint32_t front, uint32_t back) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setStencilFrontReferenceValue:front backReferenceValue:back];
        return 0;
    }
}

static int32_t nm_encoder_set_cull_mode(uint64_t enc_h, uint64_t mode) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setCullMode:(MTLCullMode)mode];
        return 0;
    }
}

static int32_t nm_encoder_set_front_facing_winding(uint64_t enc_h, uint64_t winding) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setFrontFacingWinding:(MTLWinding)winding];
        return 0;
    }
}

static int32_t nm_encoder_set_triangle_fill_mode(uint64_t enc_h, uint64_t mode) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setTriangleFillMode:(MTLTriangleFillMode)mode];
        return 0;
    }
}

static int32_t nm_encoder_set_depth_clip_mode(uint64_t enc_h, uint64_t mode) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setDepthClipMode:(MTLDepthClipMode)mode];
        return 0;
    }
}

static int32_t nm_encoder_set_blend_color(uint64_t enc_h, float r, float g, float b, float a) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setBlendColorRed:r green:g blue:b alpha:a];
        return 0;
    }
}

static int32_t nm_encoder_set_color_store_action(uint64_t enc_h, uint64_t action, uint64_t idx) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setColorStoreAction:(MTLStoreAction)action atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_encoder_set_depth_store_action(uint64_t enc_h, uint64_t action) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setDepthStoreAction:(MTLStoreAction)action];
        return 0;
    }
}

static int32_t nm_encoder_set_stencil_store_action(uint64_t enc_h, uint64_t action) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setStencilStoreAction:(MTLStoreAction)action];
        return 0;
    }
}

static int32_t nm_encoder_draw(
    uint64_t enc_h, uint64_t prim, uint64_t start, uint64_t count,
    uint64_t instances, uint64_t base_instance
) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc drawPrimitives:(MTLPrimitiveType)prim
                vertexStart:(NSUInteger)start
                vertexCount:(NSUInteger)count
              instanceCount:(NSUInteger)std::max<uint64_t>(instances, 1)
               baseInstance:(NSUInteger)base_instance];
        return 0;
    }
}

static int32_t nm_encoder_draw_indexed(
    uint64_t enc_h, uint64_t prim, uint64_t count, uint64_t index_type,
    uint64_t index_buf_h, uint64_t index_off, uint64_t instances,
    int64_t base_vertex, uint64_t base_instance
) {
    @autoreleasepool {
        id<MTLRenderCommandEncoder> enc = borrow_handle<id<MTLRenderCommandEncoder>>(enc_h);
        id<MTLBuffer> ib = borrow_handle<id<MTLBuffer>>(index_buf_h);
        if (!enc || !ib) return 1;
        [enc drawIndexedPrimitives:(MTLPrimitiveType)prim
                        indexCount:(NSUInteger)count
                         indexType:(MTLIndexType)index_type
                       indexBuffer:ib
                 indexBufferOffset:(NSUInteger)index_off
                     instanceCount:(NSUInteger)std::max<uint64_t>(instances, 1)
                        baseVertex:(NSInteger)base_vertex
                      baseInstance:(NSUInteger)base_instance];
        return 0;
    }
}

// ============================================================================
// Blit Command Encoder
// ============================================================================

static uint64_t nm_command_buffer_blit_encoder(uint64_t cb_h) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        return cb ? retain_handle([cb blitCommandEncoder]) : 0;
    }
}

static void nm_blit_release(uint64_t enc) { @autoreleasepool { release_handle(enc); } }

static int32_t nm_blit_end(uint64_t enc_h) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc endEncoding];
        return 0;
    }
}

static int32_t nm_blit_copy_buffer_to_buffer(
    uint64_t enc_h, uint64_t src_h, uint64_t src_off, uint64_t dst_h, uint64_t dst_off, uint64_t size
) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLBuffer> src = borrow_handle<id<MTLBuffer>>(src_h);
        id<MTLBuffer> dst = borrow_handle<id<MTLBuffer>>(dst_h);
        if (!enc || !src || !dst) return 1;
        [enc copyFromBuffer:src sourceOffset:(NSUInteger)src_off toBuffer:dst destinationOffset:(NSUInteger)dst_off size:(NSUInteger)size];
        return 0;
    }
}

static int32_t nm_blit_copy_buffer_to_texture(
    uint64_t enc_h, uint64_t src_h, uint64_t src_off, uint64_t bpr, uint64_t bpi,
    uint64_t w, uint64_t h, uint64_t d, uint64_t dst_h, uint64_t slice, uint64_t level,
    uint64_t x, uint64_t y, uint64_t z
) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLBuffer> src = borrow_handle<id<MTLBuffer>>(src_h);
        id<MTLTexture> dst = borrow_handle<id<MTLTexture>>(dst_h);
        if (!enc || !src || !dst) return 1;
        [enc copyFromBuffer:src sourceOffset:(NSUInteger)src_off
          sourceBytesPerRow:(NSUInteger)bpr sourceBytesPerImage:(NSUInteger)bpi
                 sourceSize:MTLSizeMake(w, h, std::max<uint64_t>(d, 1))
                  toTexture:dst destinationSlice:(NSUInteger)slice destinationLevel:(NSUInteger)level
          destinationOrigin:MTLOriginMake(x, y, z)];
        return 0;
    }
}

static int32_t nm_blit_copy_texture_to_buffer(
    uint64_t enc_h, uint64_t src_h, uint64_t slice, uint64_t level,
    uint64_t x, uint64_t y, uint64_t z, uint64_t w, uint64_t h, uint64_t d,
    uint64_t dst_h, uint64_t dst_off, uint64_t bpr, uint64_t bpi
) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLTexture> src = borrow_handle<id<MTLTexture>>(src_h);
        id<MTLBuffer> dst = borrow_handle<id<MTLBuffer>>(dst_h);
        if (!enc || !src || !dst) return 1;
        [enc copyFromTexture:src sourceSlice:(NSUInteger)slice sourceLevel:(NSUInteger)level
                sourceOrigin:MTLOriginMake(x, y, z) sourceSize:MTLSizeMake(w, h, std::max<uint64_t>(d, 1))
                    toBuffer:dst destinationOffset:(NSUInteger)dst_off
      destinationBytesPerRow:(NSUInteger)bpr destinationBytesPerImage:(NSUInteger)bpi];
        return 0;
    }
}

static int32_t nm_blit_copy_texture_to_texture(
    uint64_t enc_h, uint64_t src_h, uint64_t src_slice, uint64_t src_level,
    uint64_t sx, uint64_t sy, uint64_t sz, uint64_t w, uint64_t h, uint64_t d,
    uint64_t dst_h, uint64_t dst_slice, uint64_t dst_level, uint64_t dx, uint64_t dy, uint64_t dz
) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLTexture> src = borrow_handle<id<MTLTexture>>(src_h);
        id<MTLTexture> dst = borrow_handle<id<MTLTexture>>(dst_h);
        if (!enc || !src || !dst) return 1;
        [enc copyFromTexture:src sourceSlice:(NSUInteger)src_slice sourceLevel:(NSUInteger)src_level
                sourceOrigin:MTLOriginMake(sx, sy, sz) sourceSize:MTLSizeMake(w, h, std::max<uint64_t>(d, 1))
                   toTexture:dst destinationSlice:(NSUInteger)dst_slice destinationLevel:(NSUInteger)dst_level
           destinationOrigin:MTLOriginMake(dx, dy, dz)];
        return 0;
    }
}

static int32_t nm_blit_fill_buffer(uint64_t enc_h, uint64_t buf_h, uint64_t loc, uint64_t len, uint8_t val) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLBuffer> buf = borrow_handle<id<MTLBuffer>>(buf_h);
        if (!enc || !buf) return 1;
        [enc fillBuffer:buf range:NSMakeRange(loc, len) value:val];
        return 0;
    }
}

static int32_t nm_blit_generate_mipmaps(uint64_t enc_h, uint64_t tex_h) {
    @autoreleasepool {
        id<MTLBlitCommandEncoder> enc = borrow_handle<id<MTLBlitCommandEncoder>>(enc_h);
        id<MTLTexture> tex = borrow_handle<id<MTLTexture>>(tex_h);
        if (!enc || !tex) return 1;
        [enc generateMipmapsForTexture:tex];
        return 0;
    }
}

// ============================================================================
// Compute Command Encoder
// ============================================================================

static uint64_t nm_command_buffer_compute_encoder(uint64_t cb_h, uint64_t dispatch_type) {
    @autoreleasepool {
        id<MTLCommandBuffer> cb = borrow_handle<id<MTLCommandBuffer>>(cb_h);
        if (!cb) return 0;
        id<MTLComputeCommandEncoder> enc = [cb computeCommandEncoderWithDispatchType:(MTLDispatchType)dispatch_type];
        return retain_handle(enc);
    }
}

static void nm_compute_release(uint64_t enc) { @autoreleasepool { release_handle(enc); } }

static int32_t nm_compute_end(uint64_t enc_h) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc endEncoding];
        return 0;
    }
}

static int32_t nm_compute_set_pipeline(uint64_t enc_h, uint64_t pipe_h) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        id<MTLComputePipelineState> cps = borrow_handle<id<MTLComputePipelineState>>(pipe_h);
        if (!enc || !cps) return 1;
        [enc setComputePipelineState:cps];
        return 0;
    }
}

static int32_t nm_compute_set_buffer(uint64_t enc_h, uint64_t buf_h, uint64_t off, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setBuffer:borrow_handle<id<MTLBuffer>>(buf_h) offset:(NSUInteger)off atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_set_buffer_offset(uint64_t enc_h, uint64_t off, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setBufferOffset:(NSUInteger)off atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_set_bytes(uint64_t enc_h, const uint8_t *bytes, uint64_t len, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc || !bytes) return 1;
        [enc setBytes:bytes length:(NSUInteger)len atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_set_texture(uint64_t enc_h, uint64_t tex_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setTexture:borrow_handle<id<MTLTexture>>(tex_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_set_sampler(uint64_t enc_h, uint64_t samp_h, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setSamplerState:borrow_handle<id<MTLSamplerState>>(samp_h) atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_set_threadgroup_memory_length(uint64_t enc_h, uint64_t len, uint64_t idx) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc setThreadgroupMemoryLength:(NSUInteger)len atIndex:(NSUInteger)idx];
        return 0;
    }
}

static int32_t nm_compute_dispatch_threadgroups(
    uint64_t enc_h, uint64_t gx, uint64_t gy, uint64_t gz,
    uint64_t tx, uint64_t ty, uint64_t tz
) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc dispatchThreadgroups:MTLSizeMake(gx, gy, gz) threadsPerThreadgroup:MTLSizeMake(tx, ty, tz)];
        return 0;
    }
}

static int32_t nm_compute_dispatch_threads(
    uint64_t enc_h, uint64_t wx, uint64_t wy, uint64_t wz,
    uint64_t tx, uint64_t ty, uint64_t tz
) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc dispatchThreads:MTLSizeMake(wx, wy, wz) threadsPerThreadgroup:MTLSizeMake(tx, ty, tz)];
        return 0;
    }
}

static int32_t nm_compute_dispatch_threadgroups_indirect(
    uint64_t enc_h, uint64_t buf_h, uint64_t off, uint64_t tx, uint64_t ty, uint64_t tz
) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        id<MTLBuffer> buf = borrow_handle<id<MTLBuffer>>(buf_h);
        if (!enc || !buf) return 1;
        [enc dispatchThreadgroupsWithIndirectBuffer:buf indirectBufferOffset:(NSUInteger)off
                              threadsPerThreadgroup:MTLSizeMake(tx, ty, tz)];
        return 0;
    }
}

static int32_t nm_compute_memory_barrier_scope(uint64_t enc_h, uint64_t scope) {
    @autoreleasepool {
        id<MTLComputeCommandEncoder> enc = borrow_handle<id<MTLComputeCommandEncoder>>(enc_h);
        if (!enc) return 1;
        [enc memoryBarrierWithScope:(MTLBarrierScope)scope];
        return 0;
    }
}

// ============================================================================
// Exported NativeMetalVgpuOps table (layout-identical to runtime/src/vgpu/mod.rs)
// ============================================================================

struct HmNativeMetalVgpuOpsTable {
    void *fns[130];
};

extern "C" const void *hm_macos_native_metal_vgpu_ops(void) {
    static const HmNativeMetalVgpuOpsTable kOps = {{
        // Device & Queue (20)
        (void *)nm_device_create,
        (void *)nm_get_shared_device,
        (void *)nm_get_shared_queue,
        (void *)nm_device_clone,
        (void *)nm_device_release,
        (void *)nm_device_name,
        (void *)nm_device_registry_id,
        (void *)nm_device_max_buffer_length,
        (void *)nm_device_max_color_attachments,
        (void *)nm_device_max_threadgroup_memory_length,
        (void *)nm_device_max_threads_per_threadgroup,
        (void *)nm_device_supports_family,
        (void *)nm_device_supports_sample_count,
        (void *)nm_device_supports_framebuffer_fetch,
        (void *)nm_device_dual_source_blend,
        (void *)nm_device_new_command_queue,
        (void *)nm_queue_clone,
        (void *)nm_queue_release,
        (void *)nm_queue_device,
        (void *)nm_queue_command_buffer,

        // Buffers (4)
        (void *)nm_device_new_buffer,
        (void *)nm_buffer_release,
        (void *)nm_buffer_length,
        (void *)nm_buffer_contents,

        // Textures & IOSurface (17)
        (void *)nm_device_new_texture_ex2,
        (void *)nm_iosurface_ensure_texture,
        (void *)nm_buffer_new_texture,
        (void *)nm_texture_clone,
        (void *)nm_texture_device,
        (void *)nm_texture_new_view,
        (void *)nm_texture_new_view_range,
        (void *)nm_texture_new_view_swizzle,
        (void *)nm_texture_swizzle,
        (void *)nm_texture_release,
        (void *)nm_texture_info,
        (void *)nm_texture_get_bytes,
        (void *)nm_texture_replace_region,
        (void *)nm_texture_protection_options,
        (void *)nm_texture_copy_on_command_buffer,
        (void *)nm_texture_copy_to_buffer_on_command_buffer,
        (void *)nm_sync_iosurface_to_cpu,

        // Libraries & Functions (11)
        (void *)nm_device_new_library_with_data,
        (void *)nm_device_new_library_with_source,
        (void *)nm_library_clone,
        (void *)nm_library_release,
        (void *)nm_library_new_function,
        (void *)nm_library_new_function_descriptor,
        (void *)nm_function_clone,
        (void *)nm_function_release,
        (void *)nm_function_type,
        (void *)nm_function_name,
        (void *)nm_function_vertex_attributes,

        // Pipelines, Reflection, Samplers, DepthStencil (21)
        (void *)nm_device_new_render_pipeline_ex,
        (void *)nm_pipeline_clone,
        (void *)nm_pipeline_release,
        (void *)nm_render_pipeline_compiled_reflection,
        (void *)nm_reflection_release,
        (void *)nm_struct_type_release,
        (void *)nm_array_type_release,
        (void *)nm_reflection_binding_count,
        (void *)nm_reflection_binding_info,
        (void *)nm_struct_member_count,
        (void *)nm_struct_member_info,
        (void *)nm_array_type_info,
        (void *)nm_device_new_compute_pipeline,
        (void *)nm_compute_pipeline_release,
        (void *)nm_compute_pipeline_max_total_threads,
        (void *)nm_compute_pipeline_thread_execution_width,
        (void *)nm_compute_pipeline_static_threadgroup_memory,
        (void *)nm_device_new_sampler,
        (void *)nm_sampler_release,
        (void *)nm_device_new_depth_stencil_state,
        (void *)nm_depth_stencil_release,

        // Command Buffers (8)
        (void *)nm_command_buffer_clone,
        (void *)nm_command_buffer_device,
        (void *)nm_command_buffer_release,
        (void *)nm_command_buffer_commit,
        (void *)nm_command_buffer_wait,
        (void *)nm_command_buffer_status,
        (void *)nm_command_buffer_error,
        (void *)nm_command_buffer_set_protection_options,

        // Render Encoder (26)
        (void *)nm_command_buffer_render_encoder_ex,
        (void *)nm_encoder_release,
        (void *)nm_encoder_end,
        (void *)nm_encoder_set_pipeline,
        (void *)nm_encoder_set_viewport,
        (void *)nm_encoder_set_scissor,
        (void *)nm_encoder_set_buffer,
        (void *)nm_encoder_set_buffer_offset,
        (void *)nm_encoder_set_bytes,
        (void *)nm_encoder_set_vertex_texture,
        (void *)nm_encoder_set_fragment_texture,
        (void *)nm_encoder_set_vertex_sampler,
        (void *)nm_encoder_set_fragment_sampler,
        (void *)nm_encoder_set_depth_stencil_state,
        (void *)nm_encoder_set_stencil_reference_value,
        (void *)nm_encoder_set_stencil_reference_values,
        (void *)nm_encoder_set_cull_mode,
        (void *)nm_encoder_set_front_facing_winding,
        (void *)nm_encoder_set_triangle_fill_mode,
        (void *)nm_encoder_set_depth_clip_mode,
        (void *)nm_encoder_set_blend_color,
        (void *)nm_encoder_set_color_store_action,
        (void *)nm_encoder_set_depth_store_action,
        (void *)nm_encoder_set_stencil_store_action,
        (void *)nm_encoder_draw,
        (void *)nm_encoder_draw_indexed,

        // Blit Encoder (9)
        (void *)nm_command_buffer_blit_encoder,
        (void *)nm_blit_release,
        (void *)nm_blit_end,
        (void *)nm_blit_copy_buffer_to_buffer,
        (void *)nm_blit_copy_buffer_to_texture,
        (void *)nm_blit_copy_texture_to_buffer,
        (void *)nm_blit_copy_texture_to_texture,
        (void *)nm_blit_fill_buffer,
        (void *)nm_blit_generate_mipmaps,

        // Compute Encoder (14)
        (void *)nm_command_buffer_compute_encoder,
        (void *)nm_compute_release,
        (void *)nm_compute_end,
        (void *)nm_compute_set_pipeline,
        (void *)nm_compute_set_buffer,
        (void *)nm_compute_set_buffer_offset,
        (void *)nm_compute_set_bytes,
        (void *)nm_compute_set_texture,
        (void *)nm_compute_set_sampler,
        (void *)nm_compute_set_threadgroup_memory_length,
        (void *)nm_compute_dispatch_threadgroups,
        (void *)nm_compute_dispatch_threads,
        (void *)nm_compute_dispatch_threadgroups_indirect,
        (void *)nm_compute_memory_barrier_scope,
    }};
    return &kOps;
}
