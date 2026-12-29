// Clean Rust-first Objective-C Metal ABI bridge for Harmonios.
// Rewritten from scratch: zero legacy probe fixtures, zero C++ glass/encoder state,
// zero global spinlocks, zero O(N) handle-table scans.
// All GPU state, per-PID glass/blur registry, lossless encoder state replay,
// authoritative TextureMeta, and O(1) pending CB queues live in Rust (`runtime/src/gpu/`).

#include "metal_objc_bridge_internal.h"

namespace hm::graphics::metal_bridge {

namespace {
constexpr const char *kFacadeNames[kFacadeCount] = {
    "HMRealMetalDevice", "HMRealMetalTexture", "HMRealMetalCommandQueue",
    "HMRealMetalCommandBuffer", "HMRealMetalLibrary", "HMRealMetalFunction",
    "HMRealMetalRenderPipeline", "HMRealMetalBuffer", "HMRealMetalRenderEncoder",
    "HMRealMetalSampler", "HMRealMetalBlitEncoder", "HMRealMetalDepthStencil",
    "HMRealMetalComputePipeline", "HMRealMetalComputeEncoder"
};
} // namespace

std::atomic<uint32_t> g_backboardPid {0};
std::atomic<uint64_t> g_bbEncUs {0};
std::atomic<uint64_t> g_bbEncRustUs {0};
std::atomic<uint64_t> g_bbDrawUs {0};
std::atomic<uint64_t> g_bbEndUs {0};
std::atomic<uint64_t> g_bbCommitUs {0};
std::atomic<uint64_t> g_bbSetUs {0};
std::atomic<uint64_t> g_bbResTexUs {0};
std::atomic<uint64_t> g_bbResIosurfUs {0};
std::atomic<uint64_t> g_bbResBufUs {0};
std::atomic<uint64_t> g_bbResPipeUs {0};
std::atomic<uint64_t> g_hudGpuCommits {0};
std::atomic<uint64_t> g_hudGpuPasses {0};
std::atomic<uint64_t> g_hudGpuDraws {0};
std::atomic<uint64_t> g_hudGpuWorkUs {0};

GpuPidSlot g_gpuPidSlots[kGpuPidSlots];

GpuPidSlot *SlotForGpuPid(uint32_t pid) {
    if (pid == 0) return nullptr;
    const size_t start = (pid * 2654435761U) & (kGpuPidSlots - 1);
    for (size_t i = 0; i < kGpuPidSlots; ++i) {
        auto &slot = g_gpuPidSlots[(start + i) & (kGpuPidSlots - 1)];
        uint32_t cur = slot.pid.load(std::memory_order_relaxed);
        if (cur == pid) return &slot;
        if (cur == 0) {
            if (slot.pid.compare_exchange_strong(cur, pid, std::memory_order_acq_rel, std::memory_order_relaxed)) {
                return &slot;
            }
            if (cur == pid) return &slot;
        }
    }
    return nullptr;
}

void RecordGpuPidCommit(uint32_t pid) {
    g_hudGpuCommits.fetch_add(1, std::memory_order_relaxed);
    if (auto *s = SlotForGpuPid(pid)) s->commits.fetch_add(1, std::memory_order_relaxed);
}
void RecordGpuPidPass(uint32_t pid) {
    g_hudGpuPasses.fetch_add(1, std::memory_order_relaxed);
    if (auto *s = SlotForGpuPid(pid)) s->passes.fetch_add(1, std::memory_order_relaxed);
}
void RecordGpuPidDraw(uint32_t pid) {
    g_hudGpuDraws.fetch_add(1, std::memory_order_relaxed);
    if (auto *s = SlotForGpuPid(pid)) s->draws.fetch_add(1, std::memory_order_relaxed);
}
void RecordGpuPidWaitUs(uint32_t pid, uint64_t us) {
    g_hudGpuWorkUs.fetch_add(us, std::memory_order_relaxed);
    if (auto *s = SlotForGpuPid(pid)) s->waitUs.fetch_add(us, std::memory_order_relaxed);
}

std::string LastRustError() {
    const char *e = hm_metal_objc_last_error();
    return (e && *e) ? std::string(e) : std::string("unknown-metal-error");
}

thread_local TlsObjcCache t_objcCache {};

MsgSendFn GetMsgSend() {
    auto &c = GetTlsObjcCache(&R());
    if (__builtin_expect(!c.msgSend, 0)) {
        c.msgSend = GuestFn<MsgSendFn>(hm::probe::GuestObjcRuntimeSymbol("_objc_msgSend"));
    }
    return c.msgSend;
}

void *Sel(const char *name) {
    if (!name) return nullptr;
    auto *sess = &R();
    auto &c = GetTlsObjcCache(sess);
    const size_t idx = (reinterpret_cast<uintptr_t>(name) >> 3) & (c.sels.size() - 1);
    if (__builtin_expect(c.sels[idx].key == name && c.sels[idx].val != nullptr, 1)) {
        return c.sels[idx].val;
    }
    auto &rt = sess->runtime;
    void *s = rt.sel_registerName ? rt.sel_registerName(name) : nullptr;
    if (s) {
        c.sels[idx] = {name, s};
    }
    return s;
}

void *Cls(const char *name) {
    if (!name) return nullptr;
    auto *sess = &R();
    auto &c = GetTlsObjcCache(sess);
    const size_t idx = (reinterpret_cast<uintptr_t>(name) >> 3) & (c.classes.size() - 1);
    if (__builtin_expect(c.classes[idx].key == name && c.classes[idx].val != nullptr, 1)) {
        return c.classes[idx].val;
    }
    auto &rt = sess->runtime;
    void *cls = rt.objc_getClass ? rt.objc_getClass(name) : nullptr;
    if (cls) {
        c.classes[idx] = {name, cls};
    }
    return cls;
}


bool Responds(void *obj, const char *selName) {
    if (!obj) return false;
    void *s = Sel(selName);
    if (!s) return false;
    return Msg<bool>(obj, "respondsToSelector:", s);
}

void *NsString(const char *utf8) {
    if (!utf8) return nullptr;
    void *nsCls = Cls("NSString");
    return nsCls ? Msg<void *>(nsCls, "stringWithUTF8String:", utf8) : nullptr;
}

std::string FromNsString(void *ns) {
    if (!ns) return {};
    const char *s = Msg<const char *>(ns, "UTF8String");
    return s ? std::string(s) : std::string();
}

void *Autorelease(void *obj) {
    return obj ? Msg<void *>(obj, "autorelease") : nullptr;
}

void *MakeNSError(const std::string &msg) {
    void *errCls = Cls("NSError");
    void *dictCls = Cls("NSDictionary");
    if (!errCls || !dictCls) return nullptr;
    void *domain = NsString("HarmoniosMetal");
    void *key = NsString("NSLocalizedDescription");
    void *val = NsString(msg.c_str());
    void *info = (key && val) ? Msg<void *>(dictCls, "dictionaryWithObject:forKey:", val, key) : nullptr;
    return Msg<void *>(errCls, "errorWithDomain:code:userInfo:", domain, static_cast<int64_t>(1), info);
}

std::array<std::atomic<uint64_t>, static_cast<size_t>(FacadeKind::Count)> gKindCacheGen {};
thread_local std::array<FastSlot, kFastCacheSize> t_fastCache {};
thread_local uint64_t t_noCopyPassEpoch = 1;
thread_local uint64_t t_noCopyDrawEpoch = 1;

inline void InitKindCacheGensOnce() {
    static std::once_flag s_once;
    std::call_once(s_once, []() {
        for (auto &g : gKindCacheGen) {
            g.store(1, std::memory_order_relaxed);
        }
    });
}

void InvalidateHandleCache(FacadeKind kind) {
    InitKindCacheGensOnce();
    const size_t idx = static_cast<size_t>(kind);
    if (idx < gKindCacheGen.size()) {
        gKindCacheGen[idx].fetch_add(1, std::memory_order_release);
    } else {
        for (auto &g : gKindCacheGen) {
            g.fetch_add(1, std::memory_order_release);
        }
    }
}


void UpdateFastSlotNoCopy(void *obj, const HandleEntry &e) {
    if (!obj) return;
    FastSlot &slot = t_fastCache[FastCacheSlot(obj)];
    if (slot.obj == obj) {
        const bool hasNoCopy = (e.noCopyPtr != nullptr && e.noCopyBufHandle != 0 && e.noCopyCopyLen > 0);
        slot.hasNoCopy = hasNoCopy;
        slot.noCopySrcPtr = reinterpret_cast<const uint8_t *>(e.noCopyPtr);
        slot.noCopyBufHandle = e.noCopyBufHandle;
        slot.noCopyCopyOffset = e.noCopyCopyOffset;
        slot.noCopyCopyLen = e.noCopyCopyLen;
        slot.syncedEpoch = 0;
    }
}

bool LookupHandleSlot(void *obj, FastSlot *&outSlot) {
    if (!obj) {
        outSlot = nullptr;
        return false;
    }
    InitKindCacheGensOnce();
    FastSlot &slot = t_fastCache[FastCacheSlot(obj)];
    if (slot.obj == obj) {
        const size_t kIdx = static_cast<size_t>(slot.kind);
        if (kIdx < gKindCacheGen.size() &&
            slot.gen == gKindCacheGen[kIdx].load(std::memory_order_acquire)) {
            outSlot = &slot;
            return true;
        }
    }
    uint64_t handle = 0;
    FacadeKind kind = FacadeKind::Count;
    bool hasNoCopy = false;
    const uint8_t *noCopySrcPtr = nullptr;
    uint64_t noCopyBufHandle = 0;
    uint64_t noCopyCopyOffset = 0;
    uint64_t noCopyCopyLen = 0;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto it = R().handles.find(obj);
        if (it == R().handles.end()) {
            outSlot = nullptr;
            return false;
        }
        handle = it->second.handle;
        kind = it->second.kind;
        hasNoCopy = (it->second.noCopyPtr != nullptr && it->second.noCopyBufHandle != 0 && it->second.noCopyCopyLen > 0);
        if (hasNoCopy) {
            noCopySrcPtr = reinterpret_cast<const uint8_t *>(it->second.noCopyPtr);
            noCopyBufHandle = it->second.noCopyBufHandle;
            noCopyCopyOffset = it->second.noCopyCopyOffset;
            noCopyCopyLen = it->second.noCopyCopyLen;
        }
    }
    const size_t kIdx = static_cast<size_t>(kind);
    const uint64_t gen = (kIdx < gKindCacheGen.size())
        ? gKindCacheGen[kIdx].load(std::memory_order_acquire)
        : 0;
    slot = {
        obj, handle, kind, gen, hasNoCopy,
        noCopySrcPtr, noCopyBufHandle, noCopyCopyOffset, noCopyCopyLen, 0
    };
    outSlot = &slot;
    return true;
}

bool LookupHandle(void *obj, uint64_t &outHandle, FacadeKind &outKind, bool *outHasNoCopy) {
    FastSlot *slot = nullptr;
    if (!LookupHandleSlot(obj, slot)) {
        outHandle = 0;
        outKind = FacadeKind::Count;
        if (outHasNoCopy) *outHasNoCopy = false;
        return false;
    }
    outHandle = slot->handle;
    outKind = slot->kind;
    if (outHasNoCopy) *outHasNoCopy = slot->hasNoCopy;
    return true;
}

uint64_t HandleOf(void *obj) {
    FastSlot *slot = nullptr;
    return LookupHandleSlot(obj, slot) ? slot->handle : 0;
}

void SyncNoCopyFromSlot(FastSlot &slot, bool allowDedup) {
    if (__builtin_expect(!slot.hasNoCopy || !slot.noCopySrcPtr || !slot.noCopyBufHandle || slot.noCopyCopyLen == 0, 0)) {
        return;
    }
    const uint64_t curEpoch = (slot.kind == FacadeKind::Texture) ? t_noCopyPassEpoch : t_noCopyDrawEpoch;
    if (allowDedup && slot.syncedEpoch == curEpoch) {
        return;
    }
    uint8_t *dstPtr = reinterpret_cast<uint8_t *>(hm_metal_objc_buffer_contents(slot.noCopyBufHandle));
    const uint64_t dstLen = hm_metal_objc_buffer_length(slot.noCopyBufHandle);
    if (!dstPtr || slot.noCopyCopyOffset >= dstLen) return;
    const uint64_t clamped = std::min<uint64_t>(slot.noCopyCopyLen, dstLen - slot.noCopyCopyOffset);
    if (clamped > 0) {
        std::memcpy(dstPtr + slot.noCopyCopyOffset, slot.noCopySrcPtr + slot.noCopyCopyOffset, static_cast<size_t>(clamped));
    }
    slot.syncedEpoch = curEpoch;
}

uint64_t HandleOfSynced(void *obj, bool allowDedup) {
    FastSlot *slot = nullptr;
    if (!LookupHandleSlot(obj, slot)) return 0;
    if (__builtin_expect(slot->hasNoCopy, 0)) {
        SyncNoCopyFromSlot(*slot, allowDedup);
    }
    return slot->handle;
}

FacadeKind KindOf(void *obj) {
    uint64_t h = 0;
    FacadeKind k = FacadeKind::Count;
    return LookupHandle(obj, h, k) ? k : FacadeKind::Count;
}

void ReleaseRustHandle(FacadeKind kind, uint64_t handle) {
    if (!handle) return;
    switch (kind) {
        case FacadeKind::Device: hm_metal_objc_device_release(handle); break;
        case FacadeKind::Texture:
            hm_gpu_texture_unregister(handle);
            hm_metal_objc_texture_release(handle);
            break;
        case FacadeKind::Queue: hm_metal_objc_queue_release(handle); break;
        case FacadeKind::CommandBuffer: hm_metal_objc_command_buffer_release(handle); break;
        case FacadeKind::Library: hm_metal_objc_library_release(handle); break;
        case FacadeKind::Function: hm_metal_objc_function_release(handle); break;
        case FacadeKind::Pipeline: hm_metal_objc_pipeline_release(handle); break;
        case FacadeKind::Buffer: hm_metal_objc_buffer_release(handle); break;
        case FacadeKind::RenderEncoder: hm_metal_objc_encoder_release(handle); break;
        case FacadeKind::Sampler: hm_metal_objc_sampler_release(handle); break;
        case FacadeKind::BlitEncoder: hm_metal_objc_blit_release(handle); break;
        case FacadeKind::DepthStencil: hm_metal_objc_depth_stencil_release(handle); break;
        case FacadeKind::ComputePipeline: hm_metal_objc_compute_pipeline_release(handle); break;
        case FacadeKind::ComputeEncoder: hm_metal_objc_compute_release(handle); break;
        default: break;
    }
}

void *MakeFacade(FacadeKind kind, uint64_t handle, void *parent) {
    if (!handle) return nullptr;
    void *cls = R().facadeClasses[static_cast<size_t>(kind)];
    if (!cls) {
        ReleaseRustHandle(kind, handle);
        return nullptr;
    }
    void *obj = Msg<void *>(cls, "alloc");
    if (!obj) {
        ReleaseRustHandle(kind, handle);
        return nullptr;
    }
    void *retainedParent = parent ? Msg<void *>(parent, "retain") : nullptr;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        HandleEntry entry {};
        entry.kind = kind;
        entry.handle = handle;
        entry.parent = retainedParent;
        R().handles[obj] = std::move(entry);
    }
    // New ObjC object cannot have a stale cache entry (FacadeDealloc already
    // invalidated any previously freed pointer). Populate TLS cache directly
    // instead of wiping the entire cache on every encoder/command buffer!
    InitKindCacheGensOnce();
    const size_t kIdx = static_cast<size_t>(kind);
    const uint64_t gen = (kIdx < gKindCacheGen.size())
        ? gKindCacheGen[kIdx].load(std::memory_order_acquire)
        : 0;
    t_fastCache[FastCacheSlot(obj)] = {obj, handle, kind, gen};
    return obj;
}

uint64_t TakeHandle(void *obj, FacadeKind expectedKind) {
    uint64_t h = 0;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto it = R().handles.find(obj);
        if (it != R().handles.end() && it->second.kind == expectedKind) {
            h = it->second.handle;
            it->second.handle = 0;
        }
    }
    if (h) {
        // Encoders are thread-confined; clearing the single TLS slot avoids
        // thrashing the entire handle cache on every render pass endEncoding!
        if (expectedKind == FacadeKind::RenderEncoder ||
            expectedKind == FacadeKind::BlitEncoder ||
            expectedKind == FacadeKind::ComputeEncoder) {
            auto &slot = t_fastCache[FastCacheSlot(obj)];
            if (slot.obj == obj) slot.obj = nullptr;
        } else {
            InvalidateHandleCache(expectedKind);
        }
    }
    return h;
}

uint8_t DetectGlassSentinelId(const uint8_t *b, size_t len, uint64_t w, uint64_t h, uint64_t bpr) {
    if (!b || w != 2 || h != 2 || bpr < 8 || len < bpr + 8) return 0;
    const uint8_t *px[4] = {b, b + 4, b + bpr, b + bpr + 4};
    if (px[0][0] == 0x48 && px[0][1] == 0x4D && px[0][3] == 0xFF && px[0][2] >= 1 && px[0][2] <= 254) {
        const uint8_t id = px[0][2];
        for (int i = 1; i < 4; ++i)
            if (px[i][0] != 0x48 || px[i][1] != 0x4D || px[i][2] != id || px[i][3] != 0xFF) return 0;
        return id;
    }
    if (px[0][2] == 0x48 && px[0][1] == 0x4D && px[0][3] == 0xFF && px[0][0] >= 1 && px[0][0] <= 254) {
        const uint8_t id = px[0][0];
        for (int i = 1; i < 4; ++i)
            if (px[i][0] != id || px[i][1] != 0x4D || px[i][2] != 0x48 || px[i][3] != 0xFF) return 0;
        return id;
    }
    return 0;
}


// ---- Common Fallback & Lifecycle ----
void FacadeDealloc(void *self, void *) {
    HandleEntry entry {};
    bool found = false;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto it = R().handles.find(self);
        if (it != R().handles.end()) {
            entry = std::move(it->second);
            R().handles.erase(it);
            found = true;
        }
    }
    if (found) {
        InvalidateHandleCache(entry.kind);
        ReleaseRustHandle(entry.kind, entry.handle);
        if (entry.label) MsgVoid(entry.label, "release");
        if (entry.parent) MsgVoid(entry.parent, "release");
        if (entry.iosurface) MsgVoid(entry.iosurface, "release");
        if (entry.parentBuffer) MsgVoid(entry.parentBuffer, "release");
        if (entry.parentTexture) MsgVoid(entry.parentTexture, "release");
        for (void *d : entry.presentDrawables) {
            if (d) MsgVoid(d, "release");
        }
    }
    if (R().runtime.object_dispose) R().runtime.object_dispose(self);
}

void *FacadeMethodSig(void *self, void *, void *sel) {
    static std::atomic<uint32_t> s_unimplLogs {0};
    if (sel && s_unimplLogs.fetch_add(1, std::memory_order_relaxed) < 30) {
        const char *sname = R().runtime.sel_getName ? R().runtime.sel_getName(sel) : "?";
        const char *cname = (R().runtime.object_getClass && R().runtime.class_getName)
            ? R().runtime.class_getName(R().runtime.object_getClass(self)) : "?";
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
            "Unimplemented Metal selector: -[%{public}s %{public}s] pid=%{public}u",
            cname ? cname : "?", sname ? sname : "?", CurrentPid());
    }
    void *sigCls = Cls("NSMethodSignature");
    if (!sigCls || !sel) return nullptr;
    return Msg<void *>(sigCls, "signatureWithObjCTypes:", "v@:");
}

void FacadeForwardInv(void *, void *, void *) {}

uint64_t RetZeroU64(void *, void *) { return 0; }
uint64_t RetOneU64(void *, void *) { return 1; }
bool RetFalse(void *, void *) { return false; }
bool RetTrue(void *, void *) { return true; }
uint8_t DeviceSupportsMemorylessRenderTargets(void *, void *) {
    return hm_gpu_supports_memoryless_targets() ? 1 : 0;
}
void *RetNil(void *, void *) { return nullptr; }
void NoOpVoid(void *, void *) {}
void NoOpObj(void *, void *, void *) {}
void NoOpU64(void *, void *, uint64_t) {}
void NoOpU64U64(void *, void *, uint64_t, uint64_t) {}
void NoOpObjU64(void *, void *, void *, uint64_t) {}
void NoOpObjU64U64(void *, void *, void *, uint64_t, uint64_t) {}
void NoOpObjU64U64U64(void *, void *, void *, uint64_t, uint64_t, uint64_t) {}

void *CommonParent(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.parent : nullptr;
}

void *CommonLabel(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.label : nullptr;
}

void CommonSetLabel(void *self, void *, void *label) {
    void *ret = label ? Msg<void *>(label, "retain") : nullptr;
    void *prev = nullptr;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto it = R().handles.find(self);
        if (it != R().handles.end()) {
            prev = it->second.label;
            it->second.label = ret;
            ret = nullptr;
        }
    }
    if (ret) MsgVoid(ret, "release");
    if (prev) MsgVoid(prev, "release");
}


// ============================================================================
// MTLSharedEvent & CAMetalLayer / HMRealMetalDrawable
// ============================================================================
std::mutex gEventMutex;
std::unordered_map<void *, uint64_t> gEventValues;
uint64_t EvSignaledVal(void *s, void *) { std::lock_guard<std::mutex> l(gEventMutex); return gEventValues[s]; }
void EvSetSignaledVal(void *s, void *, uint64_t v) { std::lock_guard<std::mutex> l(gEventMutex); gEventValues[s] = v; }
bool EvWaitVal(void *, void *, uint64_t, uint64_t) { return true; }
void EvDealloc(void *s, void *) {
    { std::lock_guard<std::mutex> l(gEventMutex); gEventValues.erase(s); }
    if (R().runtime.object_dispose) R().runtime.object_dispose(s);
}

void *MetalLayerDevice(void *, void *) { return R().defaultDevice; }

void EnsureMetalLayerBridge() {
    if (R().metalLayerBridgeReady) return;
    // Leave QuartzCore's native -[CAMetalLayer nextDrawable] intact so CAMetalLayer
    // allocates real IOSurface-backed CAImageQueue drawables via
    // -[MTLDevice newTextureWithDescriptor:iosurface:plane:] and submits them to
    // backboardd/CARenderServer on -[CAMetalDrawable present].
    if (void *mlCls = Cls("CAMetalLayer")) {
        if (void *m = R().runtime.class_getInstanceMethod(mlCls, Sel("preferredDevice"))) {
            R().runtime.method_setImplementation(m, reinterpret_cast<void *>(&MetalLayerDevice));
        }
    }
    R().metalLayerBridgeReady = true;
}


// ============================================================================
// Runtime & Facade Registration
// ============================================================================
bool EnsureRuntime() {
    auto &r = R();
    std::lock_guard<std::mutex> lock(r.runtimeMutex);
    if (r.runtimeReady) return true;
    auto sym = [](const char *n) { return hm::probe::GuestObjcRuntimeSymbol(n); };
    r.runtime.objc_getClass = GuestFn<decltype(r.runtime.objc_getClass)>(sym("_objc_getClass"));
    r.runtime.objc_allocateClassPair = GuestFn<decltype(r.runtime.objc_allocateClassPair)>(sym("_objc_allocateClassPair"));
    r.runtime.objc_registerClassPair = GuestFn<decltype(r.runtime.objc_registerClassPair)>(sym("_objc_registerClassPair"));
    r.runtime.class_addMethod = GuestFn<decltype(r.runtime.class_addMethod)>(sym("_class_addMethod"));
    r.runtime.class_addProtocol = GuestFn<decltype(r.runtime.class_addProtocol)>(sym("_class_addProtocol"));
    r.runtime.class_getInstanceMethod = GuestFn<decltype(r.runtime.class_getInstanceMethod)>(sym("_class_getInstanceMethod"));
    r.runtime.sel_registerName = GuestFn<decltype(r.runtime.sel_registerName)>(sym("_sel_registerName"));
    r.runtime.sel_getName = GuestFn<decltype(r.runtime.sel_getName)>(sym("_sel_getName"));
    r.runtime.object_getClass = GuestFn<decltype(r.runtime.object_getClass)>(sym("_object_getClass"));
    r.runtime.class_getName = GuestFn<decltype(r.runtime.class_getName)>(sym("_class_getName"));
    r.runtime.class_getMethodImplementation = GuestFn<decltype(r.runtime.class_getMethodImplementation)>(sym("_class_getMethodImplementation"));
    r.runtime.method_getTypeEncoding = GuestFn<decltype(r.runtime.method_getTypeEncoding)>(sym("_method_getTypeEncoding"));
    r.runtime.method_setImplementation = GuestFn<decltype(r.runtime.method_setImplementation)>(sym("_method_setImplementation"));
    r.runtime.objc_getProtocol = GuestFn<decltype(r.runtime.objc_getProtocol)>(sym("_objc_getProtocol"));
    r.runtime.object_dispose = GuestFn<decltype(r.runtime.object_dispose)>(sym("_object_dispose"));
    r.runtime.dlopen = GuestFn<decltype(r.runtime.dlopen)>(sym("_dlopen"));
    r.runtime.dlsym = GuestFn<decltype(r.runtime.dlsym)>(sym("_dlsym"));
    if (!r.runtime.objc_getClass || !r.runtime.objc_allocateClassPair || !r.runtime.sel_registerName) return false;
    if (r.runtime.dlsym) {
        void *mtl = r.runtime.dlopen ? r.runtime.dlopen("/System/Library/Frameworks/Metal.framework/Metal", 1) : nullptr;
        void *h = mtl ? mtl : reinterpret_cast<void *>(static_cast<intptr_t>(-2));
        r.entries.copyAllDevices = reinterpret_cast<decltype(r.entries.copyAllDevices)>(r.runtime.dlsym(h, "MTLCopyAllDevices"));
        r.entries.addDevice = reinterpret_cast<decltype(r.entries.addDevice)>(r.runtime.dlsym(h, "MTLAddDevice"));
        r.entries.createDefaultDevice = reinterpret_cast<decltype(r.entries.createDefaultDevice)>(r.runtime.dlsym(h, "MTLCreateSystemDefaultDevice"));
    }
    r.runtimeReady = true;
    return true;
}

bool EnsureFacades() {

    auto &r = R();
    std::lock_guard<std::mutex> lock(r.facadeMutex);
    if (r.facadesReady) return true;
    if (!EnsureRuntime()) return false;
    void *nsobj = Cls("NSObject");
    if (!nsobj) return false;

    if (void *cbBase = Cls("_MTLCommandBuffer")) {
        r.entries.notifyScheduled = reinterpret_cast<decltype(r.entries.notifyScheduled)>(
            r.runtime.class_getMethodImplementation(cbBase, Sel("didScheduleWithStartTime:endTime:error:")));
        r.entries.notifyCompleted = reinterpret_cast<decltype(r.entries.notifyCompleted)>(
            r.runtime.class_getMethodImplementation(cbBase, Sel("didCompleteWithStartTime:endTime:error:")));
        r.entries.addCompletedHandler = reinterpret_cast<decltype(r.entries.addCompletedHandler)>(
            r.runtime.class_getMethodImplementation(cbBase, Sel("addCompletedHandler:")));
    }


    const MethodEntry *tables[kFacadeCount] {};
    size_t counts[kFacadeCount] {};
    GetDeviceMethodTable(tables[static_cast<size_t>(FacadeKind::Device)], counts[static_cast<size_t>(FacadeKind::Device)]);
    GetTextureMethodTable(tables[static_cast<size_t>(FacadeKind::Texture)], counts[static_cast<size_t>(FacadeKind::Texture)]);
    GetQueueMethodTable(tables[static_cast<size_t>(FacadeKind::Queue)], counts[static_cast<size_t>(FacadeKind::Queue)]);
    GetCommandBufferMethodTable(tables[static_cast<size_t>(FacadeKind::CommandBuffer)], counts[static_cast<size_t>(FacadeKind::CommandBuffer)]);
    GetLibraryMethodTable(tables[static_cast<size_t>(FacadeKind::Library)], counts[static_cast<size_t>(FacadeKind::Library)]);
    GetFunctionMethodTable(tables[static_cast<size_t>(FacadeKind::Function)], counts[static_cast<size_t>(FacadeKind::Function)]);
    GetPipelineMethodTable(tables[static_cast<size_t>(FacadeKind::Pipeline)], counts[static_cast<size_t>(FacadeKind::Pipeline)]);
    GetBufferMethodTable(tables[static_cast<size_t>(FacadeKind::Buffer)], counts[static_cast<size_t>(FacadeKind::Buffer)]);
    GetRenderEncoderMethodTable(tables[static_cast<size_t>(FacadeKind::RenderEncoder)], counts[static_cast<size_t>(FacadeKind::RenderEncoder)]);
    GetSamplerMethodTable(tables[static_cast<size_t>(FacadeKind::Sampler)], counts[static_cast<size_t>(FacadeKind::Sampler)]);
    GetBlitEncoderMethodTable(tables[static_cast<size_t>(FacadeKind::BlitEncoder)], counts[static_cast<size_t>(FacadeKind::BlitEncoder)]);
    GetDepthStencilMethodTable(tables[static_cast<size_t>(FacadeKind::DepthStencil)], counts[static_cast<size_t>(FacadeKind::DepthStencil)]);
    GetComputePipelineMethodTable(tables[static_cast<size_t>(FacadeKind::ComputePipeline)], counts[static_cast<size_t>(FacadeKind::ComputePipeline)]);
    GetComputeEncoderMethodTable(tables[static_cast<size_t>(FacadeKind::ComputeEncoder)], counts[static_cast<size_t>(FacadeKind::ComputeEncoder)]);

    const MethodEntry fallbackM[] = {
        {"dealloc", (void *)&FacadeDealloc, "v16@0:8"},
        {"methodSignatureForSelector:", (void *)&FacadeMethodSig, "@24@0:8:16"},
        {"forwardInvocation:", (void *)&FacadeForwardInv, "v24@0:8@16"},
    };


    const char *supers[kFacadeCount] = {
        "_MTLDevice", "_MTLResource", "_MTLCommandQueue", "_MTLCommandBuffer",
        "_MTLLibrary", "_MTLFunction", "_MTLRenderPipelineState", "_MTLBuffer",
        "_MTLRenderCommandEncoder", "_MTLSamplerState", "_MTLBlitCommandEncoder",
        "_MTLDepthStencilState", "_MTLComputePipelineState", "_MTLComputeCommandEncoder"
    };
    const char *protos[kFacadeCount][2] = {
        {"MTLDeviceSPI", "MTLDevice"}, {"MTLTexture", "MTLTextureImplementation"},
        {"MTLCommandQueueSPI", "MTLCommandQueue"}, {"MTLCommandBufferSPI", "MTLCommandBuffer"},
        {"MTLLibrary", nullptr}, {"MTLFunction", nullptr}, {"MTLRenderPipelineState", nullptr},
        {"MTLBuffer", nullptr}, {"MTLRenderCommandEncoder", nullptr}, {"MTLSamplerState", nullptr},
        {"MTLBlitCommandEncoder", nullptr}, {"MTLDepthStencilState", nullptr},
        {"MTLComputePipelineState", nullptr}, {"MTLComputeCommandEncoder", nullptr}
    };

    for (size_t i = 0; i < kFacadeCount; ++i) {
        void *cls = Cls(kFacadeNames[i]);
        if (!cls) {
            void *sup = Cls(supers[i]);
            if (!sup) sup = nsobj;
            cls = r.runtime.objc_allocateClassPair(sup, kFacadeNames[i], 0);
            if (!cls) return false;
            for (size_t j = 0; j < counts[i]; ++j)
                r.runtime.class_addMethod(cls, Sel(tables[i][j].sel), tables[i][j].imp, tables[i][j].types);
            for (const auto &fb : fallbackM)
                r.runtime.class_addMethod(cls, Sel(fb.sel), fb.imp, fb.types);
            for (int p = 0; p < 2 && protos[i][p]; ++p) {
                if (void *pr = r.runtime.objc_getProtocol(protos[i][p]))
                    r.runtime.class_addProtocol(cls, pr);
            }
            r.runtime.objc_registerClassPair(cls);
        }
        r.facadeClasses[i] = cls;
    }


    RegisterTextureLayoutClass(r, nsobj);
    if (!Cls("HarmoniosMetalSharedEvent")) {
        if (void *evCls = r.runtime.objc_allocateClassPair(nsobj, "HarmoniosMetalSharedEvent", 0)) {
            const MethodEntry evM[] = {
                {"device", (void *)&MetalLayerDevice, "@16@0:8"},
                {"signaledValue", (void *)&EvSignaledVal, "Q16@0:8"},
                {"setSignaledValue:", (void *)&EvSetSignaledVal, "v24@0:8Q16"},
                {"waitUntilSignaledValue:timeoutMS:", (void *)&EvWaitVal, "B32@0:8Q16Q24"},
                {"dealloc", (void *)&EvDealloc, "v16@0:8"},
            };
            for (const auto &m : evM) r.runtime.class_addMethod(evCls, Sel(m.sel), m.imp, m.types);
            if (void *pr = r.runtime.objc_getProtocol("MTLSharedEvent")) r.runtime.class_addProtocol(evCls, pr);
            if (void *pr = r.runtime.objc_getProtocol("MTLEvent")) r.runtime.class_addProtocol(evCls, pr);
            r.runtime.objc_registerClassPair(evCls);
        }
    }
    RegisterReflectionClasses(r, nsobj);

    EnsureMetalLayerBridge();
    InstallFunctionConstantValuesHooks();
    r.facadesReady = true;
    return true;
}


} // namespace hm::graphics::metal_bridge

using namespace hm::graphics::metal_bridge;

// ============================================================================
// Public C ABI Exports
// ============================================================================
extern "C" {

bool hm_ca_renderer_register_default_metal_device() {
    if (!EnsureFacades()) return false;
    auto &r = R();
    if (!r.defaultDevice) {
        const uint64_t devH = hm_metal_objc_device_create();
        if (!devH) return false;
        r.defaultDevice = MakeFacade(FacadeKind::Device, devH);
        if (!r.defaultDevice) return false;
    }
    if (r.defaultDevice && r.entries.addDevice && !r.defaultDeviceAdded) {
        r.defaultDeviceAdded = true;
        hm::probe::SyncCurrentGuestX18();
        if (r.entries.copyAllDevices) {
            (void)r.entries.copyAllDevices();
            hm::probe::SyncCurrentGuestX18();
        }
        r.entries.addDevice(r.defaultDevice);
        hm::probe::SyncCurrentGuestX18();
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
            "Registered clean Rust-backed Vulkan MTLDevice pid=%{public}u", CurrentPid());
    }
    return r.defaultDevice != nullptr;
}

bool hm_ca_renderer_flush_metal_layers() {
    return DrainReadyCommandBuffers();
}

void hm_ca_renderer_cleanup_session() {
    hm_gpu_pid_cleanup(CurrentPid());
    auto &r = R();
    std::lock_guard<std::mutex> lock(r.handleMutex);
    for (auto &kv : r.handles) ReleaseRustHandle(kv.second.kind, kv.second.handle);
    r.handles.clear();
    InvalidateHandleCache();
}

bool hm_ca_renderer_supports_native_liquid_glass() {
    // Maleoon 920C lacks VK_EXT_rasterization_order_attachment_access & pixel interlock,
    // so return false to activate Harmonios's native Rust Dual-Kawase blur + Liquid Glass SDF pass.
    return false;
}

uint8_t hm_ca_glass_alloc_or_update(uint8_t existingId, const HmGlassDescriptor *desc) {
    return hm_gpu_glass_alloc_or_update(CurrentPid(), existingId, desc);
}
bool hm_ca_glass_has_any() { return hm_gpu_glass_has_any(); }
void hm_ca_glass_set_occluder_top_y(float topY) { hm_gpu_glass_set_occluder_top_y(CurrentPid(), topY); }
bool hm_ca_glass_take_dirty() { return hm_gpu_glass_take_dirty(); }
void hm_ca_glass_get_target_size(uint32_t *outW, uint32_t *outH) { hm_gpu_glass_get_target_size(outW, outH); }

// Legacy single-app / probe stubs (kept only for linker ABI compatibility with scene_guard / scene_refresh)
int hm_ca_renderer_probe(char *json, size_t len) {
    if (json && len) std::snprintf(json, len, "{\"status\":\"removed-legacy-probe\"}");
    return -1;
}
int hm_ca_renderer_probe_scene1(char *j, size_t l) { return hm_ca_renderer_probe(j, l); }
int hm_ca_renderer_probe_scene2(char *j, size_t l) { return hm_ca_renderer_probe(j, l); }
int hm_ca_renderer_probe_scene3(char *j, size_t l) { return hm_ca_renderer_probe(j, l); }

int hm_ca_renderer_render_layer(void *, void *, uint32_t, uint32_t, double, double,
    uint8_t *, size_t, char *err, size_t errLen) {
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
int hm_ca_renderer_render_layer_region(void *, void *, uint32_t, uint32_t, double, double,
    uint32_t, uint32_t, uint32_t, uint32_t, uint8_t *, size_t, char *err, size_t errLen) {
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
int hm_ca_renderer_render_layer_deferred(void *, void *, uint32_t, uint32_t, double, double,
    void **outTex, char *err, size_t errLen) {
    if (outTex) *outTex = nullptr;
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
int hm_ca_renderer_render_layer_to_swapchain(void *, void *, uint32_t, uint32_t, double, double,
    HmVkSwapchainPresentFn, char *err, size_t errLen) {
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
int hm_ca_renderer_render_layer_to_swapchain_regions(void *, void *, uint32_t, uint32_t, double, double,
    const uint32_t *, size_t, HmVkSwapchainPresentFn, char *err, size_t errLen) {
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
uint64_t hm_ca_renderer_create_readback_buffer(size_t byteSize) {
    const uint64_t dev = hm_metal_objc_get_shared_device();
    if (!dev) return 0;
    const uint64_t buf = hm_metal_objc_device_new_buffer(dev, nullptr, byteSize, 0);
    hm_metal_objc_device_release(dev);
    return buf;
}
int hm_ca_renderer_render_layer_to_buffer(void *, void *, uint32_t, uint32_t, double, double,
    uint64_t, char *err, size_t errLen) {
    if (err && errLen) std::snprintf(err, errLen, "single-app-car-stub");
    return -1;
}
bool hm_ca_renderer_present_current_target_to_swapchain(uint32_t, uint32_t, HmVkSwapchainPresentFn) {
    return false;
}
int hm_ca_renderer_readback_texture(void *tex, uint8_t *out, size_t outLen, uint32_t w, uint32_t h) {
    if (!tex || !out) return -1;
    HmMetalRegion reg {0, 0, 0, w, h, 1};
    return hm_metal_objc_texture_get_bytes(HandleOf(tex), out, outLen, w * 4ULL, w * 4ULL * h, &reg, 0, 0);
}
int hm_ca_renderer_readback_texture_strided(void *tex, uint8_t *out, size_t outLen, uint32_t w, uint32_t h, uint32_t stride) {
    if (!tex || !out) return -1;
    HmMetalRegion reg {0, 0, 0, w, h, 1};
    return hm_metal_objc_texture_get_bytes(HandleOf(tex), out, outLen, stride, uint64_t(stride) * h, &reg, 0, 0);
}
void hm_ca_renderer_release_texture(void *tex) {
    if (tex) MsgVoid(tex, "release");
}

extern "C" void hm_metal_objc_gpu_hud_totals(
    uint64_t *outCommits, uint64_t *outPasses, uint64_t *outDraws, uint64_t *outWorkUs)
{
    if (outCommits) *outCommits = g_hudGpuCommits.load(std::memory_order_relaxed);
    if (outPasses) *outPasses = g_hudGpuPasses.load(std::memory_order_relaxed);
    if (outDraws) *outDraws = g_hudGpuDraws.load(std::memory_order_relaxed);
    if (outWorkUs) *outWorkUs = g_hudGpuWorkUs.load(std::memory_order_relaxed);
}

void hm_metal_objc_gpu_pid_stats_delta(char *buf, size_t cap) {
    if (!buf || cap == 0) return;
    buf[0] = '\0';
    struct Entry { uint32_t pid, c, p, d; uint64_t wUs; };
    Entry active[kGpuPidSlots];
    size_t n = 0;
    for (size_t i = 0; i < kGpuPidSlots; ++i) {
        const uint32_t pid = g_gpuPidSlots[i].pid.load(std::memory_order_relaxed);
        if (!pid) continue;
        const uint32_t c = g_gpuPidSlots[i].commits.exchange(0, std::memory_order_relaxed);
        const uint32_t p = g_gpuPidSlots[i].passes.exchange(0, std::memory_order_relaxed);
        const uint32_t d = g_gpuPidSlots[i].draws.exchange(0, std::memory_order_relaxed);
        const uint64_t w = g_gpuPidSlots[i].waitUs.exchange(0, std::memory_order_relaxed);
        if (c || p || d || w) {
            active[n++] = Entry{pid, c, p, d, w};
        }
    }
    std::sort(active, active + n, [](const Entry &a, const Entry &b) {
        if (a.p != b.p) return a.p > b.p;
        if (a.d != b.d) return a.d > b.d;
        return a.c > b.c;
    });
    size_t pos = 0;
    const size_t limit = n < 4 ? n : 4;
    for (size_t i = 0; i < limit && pos + 1 < cap; ++i) {
        const int written = std::snprintf(
            buf + pos, cap - pos, "%s%u:%u/%u/%u/%llums",
            i ? " " : "",
            active[i].pid, active[i].c, active[i].p, active[i].d,
            (unsigned long long)(active[i].wUs / 1000ULL));
        if (written <= 0) break;
        pos += static_cast<size_t>(written);
        if (pos >= cap) pos = cap - 1;
    }
    const uint64_t encMs = g_bbEncUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t encRustMs = g_bbEncRustUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t drawMs = g_bbDrawUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t endMs = g_bbEndUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t comMs = g_bbCommitUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t setMs = g_bbSetUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t resTexMs = g_bbResTexUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t resIosurfMs = g_bbResIosurfUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t resBufMs = g_bbResBufUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t resPipeMs = g_bbResPipeUs.exchange(0, std::memory_order_relaxed) / 1000ULL;
    const uint64_t resMs = resTexMs + resIosurfMs + resBufMs + resPipeMs;
    if ((encMs || drawMs || endMs || comMs || setMs || resMs) && pos + 1 < cap) {
        const int w = std::snprintf(buf + pos, cap - pos, "%sbbMs(e=%llu/%llu d=%llu n=%llu c=%llu s=%llu r=%llu)",
            pos ? " " : "",
            (unsigned long long)encMs, (unsigned long long)encRustMs,
            (unsigned long long)drawMs,
            (unsigned long long)endMs, (unsigned long long)comMs,
            (unsigned long long)setMs, (unsigned long long)resMs);
        if (w > 0) pos = std::min(cap - 1, pos + static_cast<size_t>(w));
    }
    if (resMs >= 50) {
        static std::atomic<uint32_t> s_resSpikeLogs {0};
        if (s_resSpikeLogs.fetch_add(1, std::memory_order_relaxed) < 20) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosM2vPerf",
                "bb_res_spike total=%{public}llums tex=%{public}llums iosurf=%{public}llums buf=%{public}llums pipe=%{public}llums",
                (unsigned long long)resMs,
                (unsigned long long)resTexMs,
                (unsigned long long)resIosurfMs,
                (unsigned long long)resBufMs,
                (unsigned long long)resPipeMs);
        }
    }
    extern size_t hm_metal_objc_work_counts_delta(char *buf, size_t cap);
    if (encMs >= 10) {
        char wcBuf[256] {};
        if (hm_metal_objc_work_counts_delta(wcBuf, sizeof(wcBuf)) > 0) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosM2vPerf", "M2vCounts %{public}s", wcBuf);
        }
    }
    extern void hm_swapchain_timing_delta(uint64_t *out_fence_us, uint64_t *out_sched_us, uint64_t *out_acq_us, uint64_t *out_count);
    uint64_t swF = 0, swS = 0, swA = 0, swCnt = 0;
    hm_swapchain_timing_delta(&swF, &swS, &swA, &swCnt);
    if (swCnt && pos + 1 < cap) {
        std::snprintf(buf + pos, cap - pos, "%ssw=%llu/%llu/%llu",
            pos ? " " : "",
            (unsigned long long)swF, (unsigned long long)swS, (unsigned long long)swA);
    }
}

} // extern "C"
