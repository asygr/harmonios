// Metal ObjC ABI bridge — MTLDevice & texture layout implementation.

#include "metal_objc_bridge_internal.h"

namespace hm::graphics::metal_bridge {

// ============================================================================
// MTLDevice
// ============================================================================
void *DeviceName(void *, void *) {
    // Apple MPS (MPSImageGaussianBlur) parses the "Apple" prefix on device.name
    // to construct its MPSDevice; reporting the raw Vulkan vendor string causes MPSKernel.mm assert.
    return NsString("Apple GPU");
}
void *DeviceFamilyName(void *, void *) { return NsString("Apple"); }
uint64_t DeviceRegistryID(void *self, void *) { return hm_metal_objc_device_registry_id(HandleOf(self)); }
uint64_t DeviceMaxBufferLen(void *self, void *) { return hm_metal_objc_device_max_buffer_length(HandleOf(self)); }
uint64_t DeviceMaxColorAtts(void *self, void *) { return hm_metal_objc_device_max_color_attachments(HandleOf(self)); }
uint64_t DeviceMaxThreadgroupMem(void *self, void *) { return hm_metal_objc_device_max_threadgroup_memory_length(HandleOf(self)); }
MTLSize DeviceMaxThreadsPerTG(void *self, void *) {
    uint64_t w = 256, h = 256, d = 64;
    hm_metal_objc_device_max_threads_per_threadgroup(HandleOf(self), &w, &h, &d);
    return {w, h, d};
}
bool DeviceSupportsFamily(void *self, void *, int64_t fam) {
    // Apple1..3 (1001..1003) + Common1..2 (3001..3002) satisfy MPSDevice without
    // triggering Apple4+ (1004+) tile/heap assertions in QuartzCore.
    if ((fam >= 1001 && fam <= 1003) || (fam >= 3001 && fam <= 3002)) return true;
    if (fam >= 1004 && fam <= 1010) return false;
    return hm_metal_objc_device_supports_family(HandleOf(self), fam);
}
bool DeviceSupportsFeatureSet(void *, void *, uint64_t fs) { return fs <= 15; }

uint64_t ResolveEffectiveSampleCount(uint64_t devHandle, uint64_t requested) {
    const uint64_t c = std::max<uint64_t>(1, requested);
    if (c != 2) return c;
    static std::atomic<int> s_promote2x {-1};
    int mode = s_promote2x.load(std::memory_order_acquire);
    if (mode < 0 && devHandle) {
        const bool has2 = hm_metal_objc_device_supports_sample_count(devHandle, 2);
        const bool has4 = hm_metal_objc_device_supports_sample_count(devHandle, 4);
        mode = (!has2 && has4) ? 1 : 0;
        s_promote2x.store(mode, std::memory_order_release);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
            "Vulkan MSAA capabilities: 2x=%{public}d 4x=%{public}d promote2xTo4x=%{public}d",
            int(has2), int(has4), mode);
    }
    return mode == 1 ? 4 : c;
}

bool DeviceSupportsTextureSampleCount(void *self, void *, uint64_t c) {
    const uint64_t dev = HandleOf(self);
    if (!dev) return c == 1 || c == 4;
    const uint64_t eff = ResolveEffectiveSampleCount(dev, c);
    return hm_metal_objc_device_supports_sample_count(dev, eff);
}
uint64_t DevicePrivateCount(void *self, void *sel) {
    const char *name = (sel && R().runtime.sel_getName) ? R().runtime.sel_getName(sel) : nullptr;
    return name ? hm_metal_objc_device_private_count(HandleOf(self), name) : 0;
}
uint64_t DeviceReturn64(void *, void *) { return 64; }
uint64_t DeviceReturn256(void *, void *) { return 256; }
uint64_t DeviceReturn16384(void *, void *) { return 16384; }
uint64_t DeviceReturn2048(void *, void *) { return 2048; }
uint64_t DeviceReturn31(void *, void *) { return 31; }
uint64_t DeviceReturn32(void *, void *) { return 32; }
uint64_t DeviceReturn124(void *, void *) { return 124; }
uint64_t DeviceReturn65536(void *, void *) { return 65536; }
uint64_t DeviceReturn2(void *, void *) { return 2; }
uint64_t DeviceMaxTextureWidth2D(void *, void *) { return 16384; }
uint64_t DeviceMaxTextureHeight2D(void *, void *) { return 16384; }
uint64_t DeviceMaxTextureDepth3D(void *, void *) { return 2048; }
uint64_t DeviceRecommendedMaxWorkingSetSize(void *, void *) { return 2ULL * 1024ULL * 1024ULL * 1024ULL; }
uint64_t DeviceCurrentAllocatedSize(void *, void *) { return 0; }
uint64_t DeviceMinLinearTexAlign(void *, void *, uint64_t) { return 64; }
uint64_t DeviceFeatureProfile(void *, void *) { return 0; }
uint64_t DeviceMinBufferNoCopyAlign(void *, void *) { return 4096; }

void *DeviceNewCommandQueue(void *self, void *) {
    return MakeFacade(FacadeKind::Queue, hm_metal_objc_device_new_command_queue(HandleOf(self)), self);
}
void *DeviceNewCommandQueueMax(void *self, void *, uint64_t) { return DeviceNewCommandQueue(self, nullptr); }
void *DeviceNewCommandQueueDesc(void *self, void *, void *) { return DeviceNewCommandQueue(self, nullptr); }

uint32_t PackSwizzle(MTLTextureSwizzleChannels s) {
    return uint32_t(s.red) | (uint32_t(s.green) << 8) | (uint32_t(s.blue) << 16) | (uint32_t(s.alpha) << 24);
}

void ReadTextureDescriptor(void *desc, uint64_t &w, uint64_t &h, uint64_t &d, uint64_t &mips,
    uint64_t &arr, uint64_t &samples, uint64_t &type, uint32_t &usage, uint64_t &fmt,
    uint64_t &storage, uint32_t &swizzle)
{
    w = std::max<uint64_t>(1, Msg<uint64_t>(desc, "width"));
    h = std::max<uint64_t>(1, Msg<uint64_t>(desc, "height"));
    d = std::max<uint64_t>(1, Msg<uint64_t>(desc, "depth"));
    mips = std::max<uint64_t>(1, Msg<uint64_t>(desc, "mipmapLevelCount"));
    arr = std::max<uint64_t>(1, Msg<uint64_t>(desc, "arrayLength"));
    samples = std::max<uint64_t>(1, Msg<uint64_t>(desc, "sampleCount"));
    type = Msg<uint64_t>(desc, "textureType");
    usage = static_cast<uint32_t>(Msg<uint64_t>(desc, "usage"));
    fmt = Msg<uint64_t>(desc, "pixelFormat");
    storage = Msg<uint64_t>(desc, "storageMode");
    swizzle = 0;
    if (Responds(desc, "swizzle")) {
        swizzle = PackSwizzle(Msg<MTLTextureSwizzleChannels>(desc, "swizzle"));
    }
}

struct TextureLayoutInfo {
    uint64_t width = 1;
    uint64_t height = 1;
    uint64_t mipLevels = 1;
    uint64_t arrayLength = 1;
    uint64_t blockW = 1;
    uint64_t blockH = 1;
    uint64_t blockBytes = 4;
    uint64_t sliceBytes = 0;
    uint64_t totalSize = 0;
};

struct MTLTextureLayoutWatermark {
    uint64_t lo;
    uint64_t hi;
};

static std::mutex g_texLayoutMu;
static std::unordered_map<void *, TextureLayoutInfo> g_texLayouts;

void PixelFormatBlockInfo(uint64_t fmt, uint64_t &bw, uint64_t &bh, uint64_t &bpb) {
    switch (fmt) {
        // ASTC sRGB (186..200), LDR (204..218), HDR (222..236)
        case 186: case 204: case 222: bw = 4; bh = 4; bpb = 16; return;
        case 187: case 205: case 223: bw = 5; bh = 4; bpb = 16; return;
        case 188: case 206: case 224: bw = 5; bh = 5; bpb = 16; return;
        case 189: case 207: case 225: bw = 6; bh = 5; bpb = 16; return;
        case 190: case 208: case 226: bw = 6; bh = 6; bpb = 16; return;
        case 192: case 210: case 228: bw = 8; bh = 5; bpb = 16; return;
        case 193: case 211: case 229: bw = 8; bh = 6; bpb = 16; return;
        case 194: case 212: case 230: bw = 8; bh = 8; bpb = 16; return;
        case 195: case 213: case 231: bw = 10; bh = 5; bpb = 16; return;
        case 196: case 214: case 232: bw = 10; bh = 6; bpb = 16; return;
        case 197: case 215: case 233: bw = 10; bh = 8; bpb = 16; return;
        case 198: case 216: case 234: bw = 10; bh = 10; bpb = 16; return;
        case 199: case 217: case 235: bw = 12; bh = 10; bpb = 16; return;
        case 200: case 218: case 236: bw = 12; bh = 12; bpb = 16; return;
        // PVRTC (Metal requires bytesPerRow=0, bytesPerImage=0; min 2x2 blocks = 32 bytes)
        case 160: case 161: case 164: case 165:
            bw = 8; bh = 4; bpb = 8; return;
        case 162: case 163: case 166: case 167:
            bw = 4; bh = 4; bpb = 8; return;
        // ETC2 / EAC / BC
        case 130: case 131: case 140: case 141: case 142: case 143: case 170: case 171: case 180: case 181:
            bw = 4; bh = 4; bpb = 8; return;
        case 132: case 133: case 134: case 135: case 144: case 145: case 150: case 151: case 152: case 153:
        case 172: case 173: case 174: case 175: case 176: case 177: case 178: case 179: case 182: case 183:
            bw = 4; bh = 4; bpb = 16; return;
        default: break;
    }
    bw = 1;
    bh = 1;
    if (fmt >= 1 && fmt <= 14) bpb = 1;
    else if (fmt >= 20 && fmt <= 43) bpb = 2;
    else if (fmt >= 100 && fmt <= 119) bpb = 8;
    else if (fmt >= 120 && fmt <= 126) bpb = 16;
    else bpb = 4;
}

static bool TexLayoutMipParams(const TextureLayoutInfo &info, uint64_t slice, uint64_t level,
                               uint64_t &outOffset, uint64_t &outRowBytes, uint64_t &outLevelBytes) {
    if (slice >= info.arrayLength || level >= info.mipLevels) return false;
    uint64_t off = slice * info.sliceBytes;
    for (uint64_t l = 0; l <= level; ++l) {
        const uint64_t mw = std::max<uint64_t>(1, info.width >> l);
        const uint64_t mh = std::max<uint64_t>(1, info.height >> l);
        const uint64_t bx = (mw + info.blockW - 1) / info.blockW;
        const uint64_t by = (mh + info.blockH - 1) / info.blockH;
        const uint64_t bpr = bx * info.blockBytes;
        const uint64_t sz = by * bpr;
        if (l == level) {
            outOffset = off;
            outRowBytes = bpr;
            outLevelBytes = sz;
            return true;
        }
        off += sz;
    }
    return false;
}

static uint64_t TexLayoutSize(void *self, void *) {
    std::lock_guard<std::mutex> lock(g_texLayoutMu);
    auto it = g_texLayouts.find(self);
    return it != g_texLayouts.end() ? it->second.totalSize : 0;
}

static uint64_t TexLayoutAlignment(void *, void *) { return 16; }

static MTLTextureLayoutWatermark TexLayoutWatermark(void *, void *) {
    return {0x484d5f4c494e4541ULL, 0x525f4c41594f5554ULL};
}

static void TexLayoutInitialize(void *self, void *, void *mem) {
    if (!mem) return;
    uint64_t sz = 0;
    {
        std::lock_guard<std::mutex> lock(g_texLayoutMu);
        auto it = g_texLayouts.find(self);
        if (it != g_texLayouts.end()) sz = it->second.totalSize;
    }
    if (sz > 0) std::memset(mem, 0, static_cast<size_t>(sz));
}

static void TexLayoutFinalize(void *, void *, void *) {}

static void TexLayoutCopyFromLinear(void *self, void *,
                                    const void *linearBytes, uint64_t linearOffset,
                                    uint64_t linearBpr, uint64_t /*linearBpi*/,
                                    void *textureMemory, uint64_t slice, uint64_t level,
                                    MTLRegion region) {
    if (!linearBytes || !textureMemory || region.size.width == 0 || region.size.height == 0) return;
    TextureLayoutInfo info {};
    {
        std::lock_guard<std::mutex> lock(g_texLayoutMu);
        auto it = g_texLayouts.find(self);
        if (it == g_texLayouts.end()) return;
        info = it->second;
    }
    uint64_t mipOff = 0, dstBpr = 0, mipBytes = 0;
    if (!TexLayoutMipParams(info, slice, level, mipOff, dstBpr, mipBytes)) return;
    const uint64_t rx = region.origin.x / info.blockW;
    const uint64_t ry = region.origin.y / info.blockH;
    const uint64_t cols = (region.size.width + info.blockW - 1) / info.blockW;
    const uint64_t rows = (region.size.height + info.blockH - 1) / info.blockH;
    const uint64_t copyBpr = std::min(cols * info.blockBytes, dstBpr > rx * info.blockBytes ? dstBpr - rx * info.blockBytes : 0);
    const uint64_t srcStride = linearBpr ? linearBpr : copyBpr;
    if (copyBpr == 0) return;
    const auto *srcBase = static_cast<const uint8_t *>(linearBytes) + linearOffset;
    auto *dstBase = static_cast<uint8_t *>(textureMemory) + mipOff;
    for (uint64_t r = 0; r < rows; ++r) {
        const uint64_t dOff = (ry + r) * dstBpr + rx * info.blockBytes;
        if (dOff + copyBpr > mipBytes || mipOff + dOff + copyBpr > info.totalSize) break;
        std::memcpy(dstBase + dOff, srcBase + r * srcStride, static_cast<size_t>(copyBpr));
    }
}

static void TexLayoutCopyFromTexture(void *self, void *,
                                     const void *textureMemory, uint64_t slice, uint64_t level,
                                     MTLRegion region,
                                     void *linearBytes, uint64_t linearOffset,
                                     uint64_t linearBpr, uint64_t /*linearBpi*/) {
    if (!linearBytes || !textureMemory || region.size.width == 0 || region.size.height == 0) return;
    TextureLayoutInfo info {};
    {
        std::lock_guard<std::mutex> lock(g_texLayoutMu);
        auto it = g_texLayouts.find(self);
        if (it == g_texLayouts.end()) return;
        info = it->second;
    }
    uint64_t mipOff = 0, srcBpr = 0, mipBytes = 0;
    if (!TexLayoutMipParams(info, slice, level, mipOff, srcBpr, mipBytes)) return;
    const uint64_t rx = region.origin.x / info.blockW;
    const uint64_t ry = region.origin.y / info.blockH;
    const uint64_t cols = (region.size.width + info.blockW - 1) / info.blockW;
    const uint64_t rows = (region.size.height + info.blockH - 1) / info.blockH;
    const uint64_t copyBpr = std::min(cols * info.blockBytes, srcBpr > rx * info.blockBytes ? srcBpr - rx * info.blockBytes : 0);
    const uint64_t dstStride = linearBpr ? linearBpr : copyBpr;
    if (copyBpr == 0) return;
    const auto *srcBase = static_cast<const uint8_t *>(textureMemory) + mipOff;
    auto *dstBase = static_cast<uint8_t *>(linearBytes) + linearOffset;
    for (uint64_t r = 0; r < rows; ++r) {
        const uint64_t sOff = (ry + r) * srcBpr + rx * info.blockBytes;
        if (sOff + copyBpr > mipBytes || mipOff + sOff + copyBpr > info.totalSize) break;
        std::memcpy(dstBase + r * dstStride, srcBase + sOff, static_cast<size_t>(copyBpr));
    }
}

static void TexLayoutDealloc(void *self, void *) {
    {
        std::lock_guard<std::mutex> lock(g_texLayoutMu);
        g_texLayouts.erase(self);
    }
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}

static void *DeviceNewTextureLayout(void *, void *, void *desc, bool /*isHeapOrBuffer*/) {
    if (!desc) return nullptr;
    void *cls = Cls("HMRealMetalTextureLayout");
    if (!cls) return nullptr;
    uint64_t w, h, d, mips, arr, samples, type, fmt, storage;
    uint32_t usage, swizzle;
    ReadTextureDescriptor(desc, w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    if (w == 0 || h == 0) return nullptr;
    TextureLayoutInfo info {};
    info.width = w;
    info.height = h;
    info.mipLevels = std::max<uint64_t>(1, mips);
    info.arrayLength = std::max<uint64_t>(1, arr);
    PixelFormatBlockInfo(fmt, info.blockW, info.blockH, info.blockBytes);
    uint64_t sliceSz = 0;
    for (uint64_t l = 0; l < info.mipLevels; ++l) {
        const uint64_t mw = std::max<uint64_t>(1, info.width >> l);
        const uint64_t mh = std::max<uint64_t>(1, info.height >> l);
        const uint64_t bx = (mw + info.blockW - 1) / info.blockW;
        const uint64_t by = (mh + info.blockH - 1) / info.blockH;
        sliceSz += bx * by * info.blockBytes;
    }
    info.sliceBytes = sliceSz;
    info.totalSize = sliceSz * info.arrayLength;
    if (info.totalSize == 0) return nullptr;
    void *obj = Msg<void *>(cls, "alloc");
    if (!obj) return nullptr;
    {
        std::lock_guard<std::mutex> lock(g_texLayoutMu);
        g_texLayouts[obj] = info;
    }
    return obj;
}

void *DeviceNewTexture(void *self, void *, void *desc) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbResTexUs);
    if (!desc) return nullptr;
    uint64_t w, h, d, mips, arr, samples, type, fmt, storage;
    uint32_t usage, swizzle;
    ReadTextureDescriptor(desc, w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    const uint64_t dev = HandleOf(self);
    const uint64_t effSamples = ResolveEffectiveSampleCount(dev, samples);
    const uint64_t handle = hm_metal_objc_device_new_texture_ex2(
        dev, w, h, d, mips, arr, effSamples, type, usage, fmt, storage, swizzle);
    if (!handle) {
        static std::atomic<uint32_t> s_texFails {0};
        if (s_texFails.fetch_add(1, std::memory_order_relaxed) < 32) {
            const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "DeviceNewTexture FAILED pid=%{public}u %{public}llux%{public}llu samples=%{public}llu(eff=%{public}llu) type=%{public}llu fmt=%{public}llu usage=0x%{public}x storage=%{public}llu err=%{public}s",
                CurrentPid(), (unsigned long long)w, (unsigned long long)h,
                (unsigned long long)samples, (unsigned long long)effSamples,
                (unsigned long long)type, (unsigned long long)fmt,
                usage, (unsigned long long)storage, err);
        }
        return nullptr;
    }
    hm_gpu_texture_register(handle, 0, static_cast<uint32_t>(w), static_cast<uint32_t>(h), fmt);
    return MakeFacade(FacadeKind::Texture, handle, self);
}

uint32_t GuestIOSurfaceGetID(void *surface) {
    if (!surface) return 0;
    auto *sess = &R();
    auto &c = GetTlsObjcCache(sess);
    if (__builtin_expect(!c.iosurfaceGetIdChecked, 0)) {
        c.iosurfaceGetIdChecked = true;
        if (sess->runtime.dlsym) {
            c.iosurfaceGetId = reinterpret_cast<TlsObjcCache::GetIdFn>(
                sess->runtime.dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "IOSurfaceGetID"));
        }
    }
    if (__builtin_expect(c.iosurfaceGetId != nullptr, 1)) {
        hm::probe::SyncCurrentGuestX18();
        const uint32_t id = c.iosurfaceGetId(surface);
        hm::probe::SyncCurrentGuestX18();
        return id;
    }
    return Responds(surface, "surfaceID") ? Msg<uint32_t>(surface, "surfaceID") : 0;
}

void *DeviceNewTextureWithIOSurface(void *self, void *, void *desc, void *surface, uint64_t plane) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbResIosurfUs);
    if (!desc) return nullptr;
    uint64_t w, h, d, mips, arr, samples, type, fmt, storage;
    uint32_t usage, swizzle;
    ReadTextureDescriptor(desc, w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    const uint32_t sid = GuestIOSurfaceGetID(surface);
    const uint64_t handle = sid
        ? hm_metal_objc_iosurface_ensure_texture(HandleOf(self), sid, w, h, fmt, usage, storage, CurrentPid())
        : hm_metal_objc_device_new_texture_ex2(HandleOf(self), w, h, d, mips, arr, samples, type, usage, fmt, storage, swizzle);
    if (!handle) {
        static std::atomic<uint32_t> s_iosurfTexFails {0};
        if (s_iosurfTexFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "DeviceNewTextureWithIOSurface FAILED pid=%{public}u sid=%{public}u %{public}llux%{public}llu fmt=%{public}llu usage=0x%{public}x storage=%{public}llu err=%{public}s",
                CurrentPid(), sid, (unsigned long long)w, (unsigned long long)h,
                (unsigned long long)fmt, usage, (unsigned long long)storage, err);
        }
        return nullptr;
    }
    hm_gpu_texture_register(handle, sid, static_cast<uint32_t>(w), static_cast<uint32_t>(h), fmt);
    void *obj = MakeFacade(FacadeKind::Texture, handle, self);
    if (obj && surface) {
        void *retSurf = Msg<void *>(surface, "retain");
        std::lock_guard<std::mutex> lock(R().handleMutex);
        if (auto it = R().handles.find(obj); it != R().handles.end()) {
            it->second.iosurfaceId = sid;
            it->second.iosurface = retSurf;
            it->second.iosurfacePlane = plane;
        }
    }
    return obj;
}

void *DeviceNewTextureWithIOSurfaceSlice(void *self, void *cmd, void *desc, void *surface, uint64_t plane, uint64_t) {
    return DeviceNewTextureWithIOSurface(self, cmd, desc, surface, plane);
}
void *DeviceNewTextureWithIOSurfaceOptions(void *self, void *cmd, void *desc, void *surface, uint64_t plane, uint64_t) {
    return DeviceNewTextureWithIOSurface(self, cmd, desc, surface, plane);
}
void *DeviceNewTextureWithIOSurfaceSliceOptions(void *self, void *cmd, void *desc, void *surface, uint64_t plane, uint64_t, uint64_t) {
    return DeviceNewTextureWithIOSurface(self, cmd, desc, surface, plane);
}

void *DeviceNewBufferLen(void *self, void *, uint64_t len, uint64_t opts) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbResBufUs);
    return MakeFacade(FacadeKind::Buffer, hm_metal_objc_device_new_buffer(HandleOf(self), nullptr, len, opts), self);
}
void *DeviceNewBufferBytes(void *self, void *, const void *bytes, uint64_t len, uint64_t opts) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbResBufUs);
    return MakeFacade(FacadeKind::Buffer,
        hm_metal_objc_device_new_buffer(HandleOf(self), reinterpret_cast<const uint8_t *>(bytes), len, opts), self);
}
void *DeviceNewBufferNoCopy(void *self, void *, void *bytes, uint64_t len, uint64_t opts, void *) {
    void *obj = DeviceNewBufferBytes(self, nullptr, bytes, len, opts);
    if (obj && bytes && len > 0) {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        if (auto it = R().handles.find(obj); it != R().handles.end()) {
            it->second.noCopyPtr = bytes;
            it->second.noCopyLen = len;
            it->second.noCopyBufHandle = it->second.handle;
            it->second.noCopyCopyOffset = 0;
            it->second.noCopyCopyLen = len;
            UpdateFastSlotNoCopy(obj, it->second);
        }
    }
    return obj;
}

void *LoadLibraryFromNSData(void *self, void *data, void **errorOut) {
    if (!data) return nullptr;
    const uint8_t *bytes = Msg<const uint8_t *>(data, "bytes");
    const uint64_t len = Msg<uint64_t>(data, "length");
    if (!bytes || !len) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "LoadLibraryFromNSData empty bytes=%{public}p len=%{public}llu pid=%{public}u",
            bytes, (unsigned long long)len, CurrentPid());
        return nullptr;
    }
    const uint64_t h = hm_metal_objc_device_new_library_with_data(HandleOf(self), bytes, static_cast<size_t>(len));
    if (!h) {
        const std::string err = LastRustError();
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "DeviceNewLibraryWithData FAILED pid=%{public}u len=%{public}llu err=%{public}s",
            CurrentPid(), (unsigned long long)len, err.c_str());
        if (errorOut) *errorOut = MakeNSError(err);
        return nullptr;
    }
    return MakeFacade(FacadeKind::Library, h, self);
}

void *DeviceNewLibraryWithData(void *self, void *, void *dispatchData, void **errorOut) {
    // dispatch_data_t is toll-free bridged to NSData on Darwin.
    return LoadLibraryFromNSData(self, dispatchData, errorOut);
}

void *DeviceNewLibraryWithURL(void *self, void *, void *url, void **errorOut) {
    if (!url) return nullptr;
    void *pathNs = Msg<void *>(url, "path");
    const std::string path = FromNsString(pathNs);
    // CoreImage's `ci_*.metallib` (MTLLibraryTypeCoreImage) expects Apple's private
    // `_MTLLibrary` C++ internals and faults at +0x28 inside CoreImage when handed a
    // facade library, killing `iconservicesagent` workers and blocking SpringBoard/Settings.
    // Returning NSError lets CoreImage cleanly fall back to its CPU kernel path.
    if (path.find("CoreImage.framework/") != std::string::npos) {
        if (errorOut) *errorOut = MakeNSError("CoreImage Metal library uses CPU fallback");
        return nullptr;
    }
    void *nsDataCls = Cls("NSData");
    void *data = nsDataCls ? Msg<void *>(nsDataCls, "dataWithContentsOfURL:options:error:", url, 0ULL, errorOut) : nullptr;
    if (!data && nsDataCls && pathNs) {
        data = Msg<void *>(nsDataCls, "dataWithContentsOfFile:", pathNs);
    }
    if (!data) {
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "DeviceNewLibraryURL failed to read path=%{public}s pid=%{public}u", path.c_str(), CurrentPid());
        return nullptr;
    }
    void *lib = LoadLibraryFromNSData(self, data, errorOut);
    if (lib) {
        if (path.find("QuartzCore.framework/default.metallib") != std::string::npos) {
            g_backboardPid.store(CurrentPid(), std::memory_order_relaxed);
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
            "DeviceNewLibraryURL loaded path=%{public}s handle=%{public}llu",
            path.c_str(), (unsigned long long)HandleOf(lib));
    } else {
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "DeviceNewLibraryURL parse failed path=%{public}s err=%{public}s",
            path.c_str(), LastRustError().c_str());
    }
    return lib;
}

void *DeviceNewLibraryWithURLOpts(void *self, void *, void *url, void *, void **errorOut) {
    return DeviceNewLibraryWithURL(self, nullptr, url, errorOut);
}

void *DeviceNewLibraryWithFile(void *self, void *, void *path, void **errorOut) {
    if (!path) return nullptr;
    void *urlCls = Cls("NSURL");
    void *url = urlCls ? Msg<void *>(urlCls, "fileURLWithPath:", path) : nullptr;
    return DeviceNewLibraryWithURL(self, nullptr, url, errorOut);
}

void *DeviceNewLibraryWithFileOpts(void *self, void *, void *path, void *, void **errorOut) {
    return DeviceNewLibraryWithFile(self, nullptr, path, errorOut);
}

void *DeviceNewDefaultLibraryBundle(void *self, void *, void *bundle, void **errorOut) {
    if (!bundle) {
        void *bCls = Cls("NSBundle");
        bundle = bCls ? Msg<void *>(bCls, "mainBundle") : nullptr;
    }
    if (!bundle) return nullptr;
    void *url = Msg<void *>(bundle, "URLForResource:withExtension:", NsString("default"), NsString("metallib"));
    if (!url) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "DeviceNewDefaultLibraryBundle: no default.metallib in bundle pid=%{public}u", CurrentPid());
        return nullptr;
    }
    return DeviceNewLibraryWithURL(self, nullptr, url, errorOut);
}
void *DeviceNewDefaultLibrary(void *self, void *) { return DeviceNewDefaultLibraryBundle(self, nullptr, nullptr, nullptr); }

void *DeviceNewLibraryWithSource(void *self, void *, void *source, void *, void **errorOut) {
    const std::string src = FromNsString(source);
    if (src.empty()) return nullptr;
    const uint64_t h = hm_metal_objc_device_new_library_with_source(
        HandleOf(self), reinterpret_cast<const uint8_t *>(src.data()), src.size());
    if (!h) {
        const std::string err = LastRustError();
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "DeviceNewLibraryWithSource FAILED pid=%{public}u len=%{public}zu err=%{public}s",
            CurrentPid(), src.size(), err.c_str());
        if (errorOut) *errorOut = MakeNSError(err);
        return nullptr;
    }
    return MakeFacade(FacadeKind::Library, h, self);
}

void *DeviceNewSampler(void *self, void *, void *desc) {
    HmMetalSamplerInfo info {};
    if (desc) {
        info.min_filter = Msg<uint64_t>(desc, "minFilter");
        info.mag_filter = Msg<uint64_t>(desc, "magFilter");
        info.mip_filter = Msg<uint64_t>(desc, "mipFilter");
        info.s_address_mode = Msg<uint64_t>(desc, "sAddressMode");
        info.t_address_mode = Msg<uint64_t>(desc, "tAddressMode");
        info.r_address_mode = Msg<uint64_t>(desc, "rAddressMode");
        info.border_color = Msg<uint64_t>(desc, "borderColor");
        info.normalized_coordinates = Msg<bool>(desc, "normalizedCoordinates") ? 1 : 0;
        info.max_anisotropy = std::max<uint64_t>(1, Msg<uint64_t>(desc, "maxAnisotropy"));
        info.compare_function = Msg<uint64_t>(desc, "compareFunction");
        info.lod_min_clamp = Msg<float>(desc, "lodMinClamp");
        info.lod_max_clamp = Msg<float>(desc, "lodMaxClamp");
    } else {
        info.normalized_coordinates = 1;
        info.max_anisotropy = 1;
        info.lod_max_clamp = 3.402823466e+38f;
    }
    return MakeFacade(FacadeKind::Sampler, hm_metal_objc_device_new_sampler(HandleOf(self), &info), self);
}

void *DeviceNewDepthStencil(void *self, void *, void *desc) {
    HmMetalDepthStencilInfo info {};
    auto readStencil = [](void *s, HmMetalStencilInfo &out) {
        if (!s) return false;
        out.compare_function = Msg<uint64_t>(s, "stencilCompareFunction");
        out.stencil_failure_operation = Msg<uint64_t>(s, "stencilFailureOperation");
        out.depth_failure_operation = Msg<uint64_t>(s, "depthFailureOperation");
        out.depth_stencil_pass_operation = Msg<uint64_t>(s, "depthStencilPassOperation");
        out.read_mask = Msg<uint32_t>(s, "readMask");
        out.write_mask = Msg<uint32_t>(s, "writeMask");
        return true;
    };
    if (desc) {
        info.depth_compare_function = Msg<uint64_t>(desc, "depthCompareFunction");
        info.depth_write_enabled = Msg<bool>(desc, "isDepthWriteEnabled") ? 1 : 0;
        info.has_front_stencil = readStencil(Msg<void *>(desc, "frontFaceStencil"), info.front_stencil) ? 1 : 0;
        info.has_back_stencil = readStencil(Msg<void *>(desc, "backFaceStencil"), info.back_stencil) ? 1 : 0;
    }
    return MakeFacade(FacadeKind::DepthStencil, hm_metal_objc_device_new_depth_stencil_state(HandleOf(self), &info), self);
}

void *DeviceNewRenderPipeline(void *self, void *, void *desc, void **errorOut) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbResPipeUs);
    if (!desc) return nullptr;
    void *vFn = Msg<void *>(desc, "vertexFunction");
    void *fFn = Msg<void *>(desc, "fragmentFunction");
    const uint64_t vh = HandleOf(vFn);
    const uint64_t fh = HandleOf(fFn);
    if (!vh) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "DeviceNewRenderPipeline missing vertexFunction pid=%{public}u", CurrentPid());
        if (errorOut) *errorOut = MakeNSError("render pipeline missing vertexFunction");
        return nullptr;
    }
    HmMetalColorAttachmentInfo att[8] {};
    if (void *atts = Msg<void *>(desc, "colorAttachments")) {
        for (uint64_t i = 0; i < 8; ++i) {
            void *c = Msg<void *>(atts, "objectAtIndexedSubscript:", i);
            if (!c) continue;
            const uint64_t pf = Msg<uint64_t>(c, "pixelFormat");
            if (!pf) continue;
            att[i].pixel_format = pf;
            att[i].blending_enabled = Msg<bool>(c, "isBlendingEnabled") ? 1 : 0;
            att[i].source_rgb_blend_factor = Msg<uint64_t>(c, "sourceRGBBlendFactor");
            att[i].destination_rgb_blend_factor = Msg<uint64_t>(c, "destinationRGBBlendFactor");
            att[i].rgb_blend_operation = Msg<uint64_t>(c, "rgbBlendOperation");
            att[i].source_alpha_blend_factor = Msg<uint64_t>(c, "sourceAlphaBlendFactor");
            att[i].destination_alpha_blend_factor = Msg<uint64_t>(c, "destinationAlphaBlendFactor");
            att[i].alpha_blend_operation = Msg<uint64_t>(c, "alphaBlendOperation");
            att[i].write_mask = Msg<uint64_t>(c, "writeMask");
        }
    }
    std::vector<HmMetalVertexAttributeInfo> attrs;
    std::vector<HmMetalVertexLayoutInfo> layouts;
    if (void *vd = Msg<void *>(desc, "vertexDescriptor")) {
        if (void *aArr = Msg<void *>(vd, "attributes")) {
            for (uint64_t i = 0; i < 31; ++i) {
                void *a = Msg<void *>(aArr, "objectAtIndexedSubscript:", i);
                if (!a) continue;
                const uint64_t fmt = Msg<uint64_t>(a, "format");
                if (fmt != 0) {
                    attrs.push_back({i, fmt, Msg<uint64_t>(a, "offset"), Msg<uint64_t>(a, "bufferIndex")});
                }
            }
        }
        if (void *lArr = Msg<void *>(vd, "layouts")) {
            for (uint64_t i = 0; i < 31; ++i) {
                void *l = Msg<void *>(lArr, "objectAtIndexedSubscript:", i);
                if (!l) continue;
                const uint64_t stride = Msg<uint64_t>(l, "stride");
                if (stride != 0) {
                    layouts.push_back({i, stride, Msg<uint64_t>(l, "stepFunction"), Msg<uint64_t>(l, "stepRate")});
                }
            }
        }
    }
    if (CurrentPid() > 50) {
        static std::atomic<uint32_t> s_appPipeLogs {0};
        if (s_appPipeLogs.fetch_add(1, std::memory_order_relaxed) < 12) {
            std::string bufIdxList;
            for (const auto &a : attrs) {
                if (!bufIdxList.empty()) bufIdxList += ",";
                bufIdxList += std::to_string(a.index) + "@" + std::to_string(a.buffer_index) + ":" + std::to_string(a.format);
            }
            std::string layList;
            for (const auto &l : layouts) {
                if (!layList.empty()) layList += ",";
                layList += std::to_string(l.buffer_index) + ":" + std::to_string(l.stride);
            }
            std::string vdDesc;
            void *aArrPtr = nullptr;
            void *a0Ptr = nullptr;
            uint64_t a0Fmt = 0, a0Off = 0, a0Buf = 0;
            if (void *vd = Msg<void *>(desc, "vertexDescriptor")) {
                aArrPtr = Msg<void *>(vd, "attributes");
                if (aArrPtr) {
                    a0Ptr = Msg<void *>(aArrPtr, "objectAtIndexedSubscript:", static_cast<uint64_t>(0));
                    if (a0Ptr) {
                        a0Fmt = Msg<uint64_t>(a0Ptr, "format");
                        a0Off = Msg<uint64_t>(a0Ptr, "offset");
                        a0Buf = Msg<uint64_t>(a0Ptr, "bufferIndex");
                    }
                }
                vdDesc = FromNsString(Msg<void *>(vd, "description"));
                for (char &ch : vdDesc) {
                    if (ch == '\n' || ch == '\r' || ch == '\t') ch = ' ';
                }
                if (vdDesc.size() > 450) vdDesc.resize(450);
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
                "AppPipeline pid=%{public}u attrs=%{public}zu [%{public}s] layouts=%{public}zu [%{public}s] aArr=%{public}p a0=%{public}p(%{public}llu/%{public}llu/%{public}llu) vd=%{public}s",
                CurrentPid(), attrs.size(), bufIdxList.c_str(), layouts.size(), layList.c_str(),
                aArrPtr, a0Ptr, (unsigned long long)a0Fmt, (unsigned long long)a0Off, (unsigned long long)a0Buf,
                vdDesc.c_str());
        }
    }
    const uint64_t depthFmt = Msg<uint64_t>(desc, "depthAttachmentPixelFormat");
    const uint64_t stencilFmt = Msg<uint64_t>(desc, "stencilAttachmentPixelFormat");
    const uint64_t samples = ResolveEffectiveSampleCount(
        HandleOf(self), std::max<uint64_t>(1, Msg<uint64_t>(desc, "rasterSampleCount")));
    uint64_t h = 0;
    {
        ScopedGuestWaitRelease releaseGate(IsBackboardProcess());
        h = hm_metal_objc_device_new_render_pipeline_ex(
            HandleOf(self), vh, fh, att,
            attrs.data(), attrs.size(), layouts.data(), layouts.size(),
            depthFmt, stencilFmt, samples);
    }
    if (!h) {
        const std::string err = LastRustError();
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosCARenderer",
            "DeviceNewRenderPipeline FAILED pid=%{public}u colorFmt=%{public}llu err=%{public}s",
            CurrentPid(), (unsigned long long)att[0].pixel_format, err.c_str());
        if (errorOut) *errorOut = MakeNSError(err);
        return nullptr;
    }
    return MakeFacade(FacadeKind::Pipeline, h, self);
}


void *DeviceNewRenderPipelineOpts(void *self, void *, void *desc, uint64_t, void **reflOut, void **errOut) {
    void *pipe = DeviceNewRenderPipeline(self, nullptr, desc, errOut);
    if (reflOut) {
        *reflOut = pipe ? BuildRenderPipelineReflectionObj(HandleOf(pipe)) : nullptr;
    }
    return pipe;
}

void *DeviceNewComputePipelineFn(void *self, void *, void *fn, void **errorOut) {
    const uint64_t fh = HandleOf(fn);
    if (!fh) return nullptr;
    uint64_t h = 0;
    {
        ScopedGuestWaitRelease releaseGate(IsBackboardProcess());
        h = hm_metal_objc_device_new_compute_pipeline(HandleOf(self), fh);
    }
    if (!h) {
        if (errorOut) *errorOut = MakeNSError(LastRustError());
        return nullptr;
    }
    return MakeFacade(FacadeKind::ComputePipeline, h, self);
}

void *DeviceNewComputePipelineDesc(void *self, void *, void *desc, uint64_t, void **reflOut, void **errOut) {
    if (reflOut) *reflOut = nullptr;
    void *fn = desc ? Msg<void *>(desc, "computeFunction") : nullptr;
    return DeviceNewComputePipelineFn(self, nullptr, fn, errOut);
}
void *DeviceNewComputePipelineDescErr(void *self, void *, void *desc, void **errOut) {
    return DeviceNewComputePipelineDesc(self, nullptr, desc, 0, nullptr, errOut);
}
void *DeviceNewComputePipelineFnOpts(void *self, void *, void *fn, uint64_t, void **reflOut, void **errOut) {
    if (reflOut) *reflOut = nullptr;
    return DeviceNewComputePipelineFn(self, nullptr, fn, errOut);
}

void *DeviceNewSharedEvent(void *self, void *) {
    void *cls = Cls("HarmoniosMetalSharedEvent");
    if (!cls) return nullptr;
    void *obj = Msg<void *>(cls, "alloc");
    return obj;
}

uint64_t DeviceSharedMemSize(void *, void *) { return 4ULL * 1024ULL * 1024ULL * 1024ULL; }
uint64_t DeviceDedicatedMemSize(void *, void *) { return 0; }

void GetDeviceMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry devM[] = {
        {"name", (void *)&DeviceName, "@16@0:8"},
        {"familyName", (void *)&DeviceFamilyName, "@16@0:8"},
        {"vendorName", (void *)&DeviceFamilyName, "@16@0:8"},
        {"productName", (void *)&DeviceName, "@16@0:8"},
        {"registryID", (void *)&DeviceRegistryID, "Q16@0:8"},
        {"maxBufferLength", (void *)&DeviceMaxBufferLen, "Q16@0:8"},
        {"maxColorAttachments", (void *)&DeviceMaxColorAtts, "Q16@0:8"},
        {"maxThreadgroupMemoryLength", (void *)&DeviceMaxThreadgroupMem, "Q16@0:8"},
        {"maxThreadsPerThreadgroup", (void *)&DeviceMaxThreadsPerTG, "{?=QQQ}16@0:8"},
        {"supportsFamily:", (void *)&DeviceSupportsFamily, "B24@0:8q16"},
        {"supportsFeatureSet:", (void *)&DeviceSupportsFeatureSet, "B24@0:8Q16"},
        {"supportsTextureSampleCount:", (void *)&DeviceSupportsTextureSampleCount, "B24@0:8Q16"},
        {"maxTextureWidth2D", (void *)&DeviceMaxTextureWidth2D, "Q16@0:8"},
        {"maxTextureHeight2D", (void *)&DeviceMaxTextureHeight2D, "Q16@0:8"},
        {"maxTextureDepth3D", (void *)&DeviceMaxTextureDepth3D, "Q16@0:8"},
        {"recommendedMaxWorkingSetSize", (void *)&DeviceRecommendedMaxWorkingSetSize, "Q16@0:8"},
        {"currentAllocatedSize", (void *)&DeviceCurrentAllocatedSize, "Q16@0:8"},
        {"sharedMemorySize", (void *)&DeviceSharedMemSize, "Q16@0:8"},
        {"dedicatedMemorySize", (void *)&DeviceDedicatedMemSize, "Q16@0:8"},
        {"newTextureLayoutWithDescriptor:isHeapOrBufferBacked:", (void *)&DeviceNewTextureLayout, "@28@0:8@16B24"},
        {"minimumLinearTextureAlignmentForPixelFormat:", (void *)&DeviceMinLinearTexAlign, "Q24@0:8Q16"},
        {"minimumTextureBufferAlignmentForPixelFormat:", (void *)&DeviceMinLinearTexAlign, "Q24@0:8Q16"},
        {"minBufferNoCopyAlignmentBytes", (void *)&DeviceMinBufferNoCopyAlign, "Q16@0:8"},
        {"featureProfile", (void *)&DeviceFeatureProfile, "Q16@0:8"},
        {"hasUnifiedMemory", (void *)&RetTrue, "B16@0:8"},
        {"isLowPower", (void *)&RetFalse, "B16@0:8"},
        {"isHeadless", (void *)&RetFalse, "B16@0:8"},
        {"isRemovable", (void *)&RetFalse, "B16@0:8"},
        {"newCommandQueue", (void *)&DeviceNewCommandQueue, "@16@0:8"},
        {"newCommandQueueWithMaxCommandBufferCount:", (void *)&DeviceNewCommandQueueMax, "@24@0:8Q16"},
        {"newCommandQueueWithDescriptor:", (void *)&DeviceNewCommandQueueDesc, "@24@0:8@16"},
        {"newTextureWithDescriptor:", (void *)&DeviceNewTexture, "@24@0:8@16"},
        {"newSharedTextureWithDescriptor:", (void *)&DeviceNewTexture, "@24@0:8@16"},
        {"newTextureWithDescriptor:iosurface:plane:", (void *)&DeviceNewTextureWithIOSurface, "@40@0:8@16^{__IOSurface=}24Q32"},
        {"newTextureWithDescriptor:iosurface:plane:slice:", (void *)&DeviceNewTextureWithIOSurfaceSlice, "@48@0:8@16^{__IOSurface=}24Q32Q40"},
        {"newTextureWithDescriptor:iosurface:plane:options:", (void *)&DeviceNewTextureWithIOSurfaceOptions, "@48@0:8@16^{__IOSurface=}24Q32Q40"},
        {"newTextureWithDescriptor:iosurface:plane:slice:options:", (void *)&DeviceNewTextureWithIOSurfaceSliceOptions, "@56@0:8@16^{__IOSurface=}24Q32Q40Q48"},
        {"gpuCoreCount", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxVertexAmplificationCount", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"deviceLinearTextureAlignmentBytes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"linearTextureAlignmentBytes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"iosurfaceTextureAlignmentBytes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"iosurfaceReadOnlyTextureAlignmentBytes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxVertexBuffers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxFragmentBuffers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeBuffers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxTileBuffers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxVertexTextures", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxFragmentTextures", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeTextures", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxTileTextures", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxVertexSamplers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxFragmentSamplers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeSamplers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxTileSamplers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeLocalMemorySizes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeThreadgroupMemory", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxComputeThreadgroupMemoryAlignmentBytes", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxPredicatedNestingDepth", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxRasterizationRateLayerCount", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxTextureLayers", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxTotalComputeThreadsPerThreadgroup", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"maxViewportCount", (void *)&DevicePrivateCount, "Q16@0:8"},
        {"minConstantBufferAlignmentBytes", (void *)&DeviceReturn256, "Q16@0:8"},
        {"minLinearTextureAlignmentForPixelFormat:", (void *)&DeviceMinLinearTexAlign, "Q24@0:8Q16"},
        {"linearTextureArrayAlignmentBytes", (void *)&DeviceReturn64, "Q16@0:8"},
        {"linearTextureArrayAlignmentSlice", (void *)&DeviceReturn64, "Q16@0:8"},
        {"deviceLinearReadOnlyTextureAlignmentBytes", (void *)&DeviceReturn64, "Q16@0:8"},
        {"maxTextureWidth1D", (void *)&DeviceReturn16384, "Q16@0:8"},
        {"maxTextureWidth3D", (void *)&DeviceReturn2048, "Q16@0:8"},
        {"maxTextureHeight3D", (void *)&DeviceReturn2048, "Q16@0:8"},
        {"maxTextureDimensionCube", (void *)&DeviceReturn16384, "Q16@0:8"},
        {"maxTextureBufferWidth", (void *)&DeviceReturn16384, "Q16@0:8"},
        {"maxVertexAttributes", (void *)&DeviceReturn31, "Q16@0:8"},
        {"maxInterpolants", (void *)&DeviceReturn32, "Q16@0:8"},
        {"maxInterpolatedComponents", (void *)&DeviceReturn124, "Q16@0:8"},
        {"maxFramebufferStorageBits", (void *)&DeviceReturn256, "Q16@0:8"},
        {"maxFunctionConstantIndices", (void *)&DeviceReturn65536, "Q16@0:8"},
        {"maxConstantBufferArguments", (void *)&DeviceReturn31, "Q16@0:8"},
        {"readWriteTextureSupport", (void *)&DeviceReturn2, "Q16@0:8"},
        {"argumentBuffersSupport", (void *)&RetOneU64, "Q16@0:8"},
        {"supportsSharedStorageTextures", (void *)&RetTrue, "B16@0:8"},
        {"supportsBufferWithIOSurface", (void *)&RetTrue, "B16@0:8"},
        {"supportsSharedTextureHandles", (void *)&RetTrue, "B16@0:8"},
        {"supportsRenderToLinearTextures", (void *)&RetTrue, "B16@0:8"},
        {"supportsLinearTextureFromSharedBuffer", (void *)&RetTrue, "B16@0:8"},
        {"supportsNonPrivateDepthStencilTextures", (void *)&RetTrue, "B16@0:8"},
        {"supportsSRGBwrites", (void *)&RetTrue, "B16@0:8"},
        {"supportsTextureSwizzle", (void *)&RetTrue, "B16@0:8"},
        {"supportsBGR10A2", (void *)&RetTrue, "B16@0:8"},
        {"supportsRGBA10A2Gamma", (void *)&RetTrue, "B16@0:8"},
        {"supports32BitFloatFiltering", (void *)&RetTrue, "B16@0:8"},
        {"supportsRenderTextureWrites", (void *)&RetTrue, "B16@0:8"},
        {"supportsRelaxedTextureViewRequirements", (void *)&RetTrue, "B16@0:8"},
        {"supportsSeparateDepthStencil", (void *)&RetTrue, "B16@0:8"},
        {"supportsRenderTargetTextureRotation", (void *)&RetTrue, "B16@0:8"},
        {"supportsFragmentOnlyEncoders", (void *)&RetTrue, "B16@0:8"},
        {"supportsLargeFramebufferConfigs", (void *)&RetTrue, "B16@0:8"},
        {"supportsASTCTextureCompression", (void *)&RetTrue, "B16@0:8"},
        {"supportsFastMathInfNaNPropagation", (void *)&RetTrue, "B16@0:8"},
        {"supportsInvariantVertexPosition", (void *)&RetTrue, "B16@0:8"},
        {"supportsComputeMemoryBarrier", (void *)&RetTrue, "B16@0:8"},
        {"supportsRenderMemoryBarrier", (void *)&RetTrue, "B16@0:8"},
        {"supportsPartialRenderMemoryBarrier", (void *)&RetTrue, "B16@0:8"},
        {"supportsDepthClipMode", (void *)&RetTrue, "B16@0:8"},
        {"supportsBaseVertexInstanceDrawing", (void *)&RetTrue, "B16@0:8"},
        {"supportsSamplerCompareFunction", (void *)&RetTrue, "B16@0:8"},
        {"supportsArrayOfTextures", (void *)&RetTrue, "B16@0:8"},
        {"supportsArrayOfSamplers", (void *)&RetTrue, "B16@0:8"},
        {"supportsFragmentBufferWrites", (void *)&RetTrue, "B16@0:8"},
        {"supportsRenderPassWithoutRenderTarget", (void *)&RetTrue, "B16@0:8"},
        {"supportsTextureOutOfBoundsReads", (void *)&RetTrue, "B16@0:8"},
        {"supportsQuadGroup", (void *)&RetTrue, "B16@0:8"},
        {"supportsQuadShufflesAndBroadcast", (void *)&RetTrue, "B16@0:8"},
        {"supportsNonUniformThreadgroupSize", (void *)&RetTrue, "B16@0:8"},
        {"supportsMipLevelsSmallerThanBlockSize", (void *)&RetTrue, "B16@0:8"},
        {"supportsConcurrentComputeDispatch", (void *)&RetTrue, "B16@0:8"},
        {"supportsReadWriteBufferArguments", (void *)&RetTrue, "B16@0:8"},
        {"supportsReadWriteTextureArguments", (void *)&RetTrue, "B16@0:8"},
        {"supportsExtendedYUVFormats", (void *)&RetTrue, "B16@0:8"},
        {"supportsLimitedYUVFormats", (void *)&RetTrue, "B16@0:8"},
        {"supportsPublicXR10Formats", (void *)&RetTrue, "B16@0:8"},
        {"supportsExtendedXR10Formats", (void *)&RetTrue, "B16@0:8"},
        {"supportsDynamicAttributeStride", (void *)&RetTrue, "B16@0:8"},
        {"supportsLinearTexture2DArray", (void *)&RetTrue, "B16@0:8"},
        {"supportsNativeHardwareFP16", (void *)&RetTrue, "B16@0:8"},
        {"supportsSIMDGroup", (void *)&RetTrue, "B16@0:8"},
        {"supportsSIMDShuffleAndFill", (void *)&RetTrue, "B16@0:8"},
        {"supportsSIMDReduction", (void *)&RetTrue, "B16@0:8"},
        {"supportsCorrectTextureUsageBits", (void *)&RetTrue, "B16@0:8"},
        {"supportsMemorylessRenderTargets", (void *)&DeviceSupportsMemorylessRenderTargets, "B16@0:8"},
        {"supportsTileShaders", (void *)&RetFalse, "B16@0:8"},
        {"supportsRasterOrderGroups", (void *)&RetFalse, "B16@0:8"},
        {"supportsYCBCRFormats12", (void *)&RetFalse, "B16@0:8"},
        {"supportsYCBCRPackedFormats12", (void *)&RetFalse, "B16@0:8"},
        {"supportsVertexAmplificationCount:", (void *)&RetFalse, "B24@0:8Q16"},
        {"newBufferWithLength:options:", (void *)&DeviceNewBufferLen, "@32@0:8Q16Q24"},
        {"newBufferWithBytes:length:options:", (void *)&DeviceNewBufferBytes, "@40@0:8r^v16Q24Q32"},
        {"newBufferWithBytesNoCopy:length:options:deallocator:", (void *)&DeviceNewBufferNoCopy, "@48@0:8^v16Q24Q32@?40"},
        {"newDefaultLibrary", (void *)&DeviceNewDefaultLibrary, "@16@0:8"},
        {"newDefaultLibraryWithBundle:error:", (void *)&DeviceNewDefaultLibraryBundle, "@32@0:8@16^@24"},
        {"newLibraryWithData:error:", (void *)&DeviceNewLibraryWithData, "@32@0:8@16^@24"},
        {"newLibraryWithURL:error:", (void *)&DeviceNewLibraryWithURL, "@32@0:8@16^@24"},
        {"newLibraryWithURL:options:error:", (void *)&DeviceNewLibraryWithURLOpts, "@40@0:8@16@24^@32"},
        {"newLibraryWithFile:error:", (void *)&DeviceNewLibraryWithFile, "@32@0:8@16^@24"},
        {"newLibraryWithFile:options:error:", (void *)&DeviceNewLibraryWithFileOpts, "@40@0:8@16@24^@32"},
        {"newLibraryWithSource:options:error:", (void *)&DeviceNewLibraryWithSource, "@40@0:8@16@24^@32"},
        {"newSamplerStateWithDescriptor:", (void *)&DeviceNewSampler, "@24@0:8@16"},
        {"newDepthStencilStateWithDescriptor:", (void *)&DeviceNewDepthStencil, "@24@0:8@16"},
        {"newRenderPipelineStateWithDescriptor:error:", (void *)&DeviceNewRenderPipeline, "@32@0:8@16^@24"},
        {"newRenderPipelineStateWithDescriptor:options:reflection:error:", (void *)&DeviceNewRenderPipelineOpts, "@48@0:8@16Q24^@32^@40"},
        {"newComputePipelineStateWithFunction:error:", (void *)&DeviceNewComputePipelineFn, "@32@0:8@16^@24"},
        {"newComputePipelineStateWithFunction:options:reflection:error:", (void *)&DeviceNewComputePipelineFnOpts, "@48@0:8@16Q24^@32^@40"},
        {"newComputePipelineStateWithDescriptor:error:", (void *)&DeviceNewComputePipelineDescErr, "@32@0:8@16^@24"},
        {"newComputePipelineStateWithDescriptor:options:reflection:error:", (void *)&DeviceNewComputePipelineDesc, "@48@0:8@16Q24^@32^@40"},
        {"newSharedEvent", (void *)&DeviceNewSharedEvent, "@16@0:8"},
        {"newEvent", (void *)&DeviceNewSharedEvent, "@16@0:8"},
        {"supportsDynamicLibraries", (void *)&RetFalse, "B16@0:8"},
        {"supportsRenderDynamicLibraries", (void *)&RetFalse, "B16@0:8"},
        {"supportsFunctionPointers", (void *)&RetFalse, "B16@0:8"},
        {"supportsFunctionPointersFromRender", (void *)&RetFalse, "B16@0:8"},
        {"supportsPrimitiveMotionBlur", (void *)&RetFalse, "B16@0:8"},
    };

    outMethods = devM;
    outCount = std::size(devM);
}

void RegisterTextureLayoutClass(RendererSessionState &r, void *nsobj) {
    if (!Cls("HMRealMetalTextureLayout")) {
        if (void *tlCls = r.runtime.objc_allocateClassPair(nsobj, "HMRealMetalTextureLayout", 0)) {
            const MethodEntry tlM[] = {
                {"size", (void *)&TexLayoutSize, "Q16@0:8"},
                {"alignment", (void *)&TexLayoutAlignment, "Q16@0:8"},
                {"watermark", (void *)&TexLayoutWatermark, "{?=QQ}16@0:8"},
                {"initializeTextureMemory:", (void *)&TexLayoutInitialize, "v24@0:8^v16"},
                {"finalizeTextureMemory:", (void *)&TexLayoutFinalize, "v24@0:8^v16"},
                {"copyFromLinearBytes:linearOffset:linearBytesPerRow:linearBytesPerImage:toTextureMemory:textureSlice:textureLevel:textureRegion:", (void *)&TexLayoutCopyFromLinear, "v112@0:8r^v16Q24Q32Q40^v48Q56Q64{{?=QQQ}{?=QQQ}}72"},
                {"copyFromTextureMemory:textureSlice:textureLevel:textureRegion:toLinearBytes:linearOffset:linearBytesPerRow:linearBytesPerImage:", (void *)&TexLayoutCopyFromTexture, "v112@0:8r^v16Q24Q32{{?=QQQ}{?=QQQ}}40^v88Q96Q104Q112"},
                {"dealloc", (void *)&TexLayoutDealloc, "v16@0:8"},
            };
            for (const auto &m : tlM) r.runtime.class_addMethod(tlCls, Sel(m.sel), m.imp, m.types);
            r.runtime.objc_registerClassPair(tlCls);
        }
    }
}

} // namespace hm::graphics::metal_bridge
