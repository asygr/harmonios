#pragma once

// Internal shared declarations for the split Metal ObjC ABI bridge.
// Do NOT include outside native/graphics/metal_objc_*.cpp.

#include "ca_layer_renderer.h"
#include "ca_renderer_state.h"
#include "harmony_surface.h"
#include "metal_objc_ffi.h"
#include "render_performance.h"
#include "../platform/execution_probe/internal.h"
#include "../platform/execution_probe/session_state.h"
#include "hm_log.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <dlfcn.h>
#include <mutex>
#if defined(__linux__) || defined(__OHOS__)
#include <sched.h>
#include <sys/resource.h>
#include <unistd.h>
#endif
#include <string>
#include <unordered_map>
#include <vector>

extern "C" void GuestWaitLeave();
extern "C" void GuestWaitEnter();

namespace hm::graphics::metal_bridge {

using hm::graphics::CGPoint;
using hm::graphics::CGRect;
using hm::graphics::CGSize;
using hm::graphics::FacadeKind;
using hm::graphics::HandleEntry;
using hm::graphics::kFacadeCount;
using hm::graphics::ObjcMethodDescription;
using hm::graphics::RenderGeometry;
using hm::graphics::RendererSessionState;
using hm::graphics::RuntimeApi;

struct MTLOrigin { uint64_t x, y, z; };
struct MTLSize { uint64_t width, height, depth; };
struct MTLRegion { MTLOrigin origin; MTLSize size; };
struct MTLViewport { double originX, originY, width, height, znear, zfar; };
struct MTLScissorRect { uint64_t x, y, width, height; };
struct MTLClearColor { double red, green, blue, alpha; };
struct NSRange { uint64_t location, length; };
struct MTLResourceID { uint64_t _impl; };
struct MTLTextureSwizzleChannels { uint8_t red, green, blue, alpha; };

struct MethodEntry {
    const char *sel;
    void *imp;
    const char *types;
};

struct ScopedGuestWaitRelease {
    bool active;
    explicit ScopedGuestWaitRelease(bool enable = true) : active(enable) {
        if (active) GuestWaitLeave();
    }
    ~ScopedGuestWaitRelease() {
        if (active) GuestWaitEnter();
    }
};

inline RendererSessionState &R() { return *hm::probe::CurrentSession().renderer; }
inline uint32_t CurrentPid() { return static_cast<uint32_t>(hm::probe::CurrentSession().logicalPid); }

extern std::atomic<uint32_t> g_backboardPid;

inline bool IsBackboardProcess() {
    const uint32_t bbPid = g_backboardPid.load(std::memory_order_relaxed);
    return bbPid != 0 && CurrentPid() == bbPid;
}

extern std::atomic<uint64_t> g_bbEncUs;
extern std::atomic<uint64_t> g_bbEncRustUs;
extern std::atomic<uint64_t> g_bbDrawUs;
extern std::atomic<uint64_t> g_bbEndUs;
extern std::atomic<uint64_t> g_bbCommitUs;
extern std::atomic<uint64_t> g_bbSetUs;
extern std::atomic<uint64_t> g_bbResTexUs;
extern std::atomic<uint64_t> g_bbResIosurfUs;
extern std::atomic<uint64_t> g_bbResBufUs;
extern std::atomic<uint64_t> g_bbResPipeUs;
// Monotonic non-destructive GPU totals for the live FPS/Perf HUD overlay.
extern std::atomic<uint64_t> g_hudGpuCommits;
extern std::atomic<uint64_t> g_hudGpuPasses;
extern std::atomic<uint64_t> g_hudGpuDraws;
extern std::atomic<uint64_t> g_hudGpuWorkUs;

struct ScopedBbTimer {
    std::atomic<uint64_t> *target = nullptr;
    std::chrono::steady_clock::time_point t0;
    ScopedBbTimer(uint32_t pid, std::atomic<uint64_t> &counter) {
        const uint32_t bbPid = g_backboardPid.load(std::memory_order_relaxed);
        if (bbPid != 0 && pid == bbPid) {
            target = &counter;
            t0 = std::chrono::steady_clock::now();
        }
    }
    ~ScopedBbTimer() {
        if (target) {
            const auto us = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::microseconds>(
                    std::chrono::steady_clock::now() - t0).count());
            target->fetch_add(us, std::memory_order_relaxed);
            g_hudGpuWorkUs.fetch_add(us, std::memory_order_relaxed);
        }
    }
};

struct GpuPidSlot {
    std::atomic<uint32_t> pid {0};
    std::atomic<uint32_t> commits {0};
    std::atomic<uint32_t> passes {0};
    std::atomic<uint32_t> draws {0};
    std::atomic<uint64_t> waitUs {0};
};
inline constexpr size_t kGpuPidSlots = 64;
extern GpuPidSlot g_gpuPidSlots[kGpuPidSlots];

void RecordGpuPidCommit(uint32_t pid);
void RecordGpuPidPass(uint32_t pid);
void RecordGpuPidDraw(uint32_t pid);
void RecordGpuPidWaitUs(uint32_t pid, uint64_t us);

std::string LastRustError();

template <typename Fn>
inline Fn GuestFn(uint64_t addr) {
    return reinterpret_cast<Fn>(static_cast<uintptr_t>(addr));
}

// ---- Guest ObjC Messaging (per-session cacheBase, lock-free TLS cache!) ----
using MsgSendFn = void *(*)(void *, void *, ...);

struct TlsObjcCache {
    RendererSessionState *session = nullptr;
    MsgSendFn msgSend = nullptr;
    using GetIdFn = uint32_t (*)(void *);
    GetIdFn iosurfaceGetId = nullptr;
    bool iosurfaceGetIdChecked = false;
    struct PtrSlot { const char *key = nullptr; void *val = nullptr; };
    std::array<PtrSlot, 256> sels {};
    std::array<PtrSlot, 32> classes {};
    struct RenderPassSels {
        bool ready = false;
        void *colorAttachments = nullptr;
        void *descAtIdx = nullptr;
        void *objAtIdx = nullptr;
        void *texture = nullptr;
        void *level = nullptr;
        void *slice = nullptr;
        void *depthPlane = nullptr;
        void *loadAction = nullptr;
        void *storeAction = nullptr;
        void *clearColor = nullptr;
        void *resolveTexture = nullptr;
        void *resolveLevel = nullptr;
        void *resolveSlice = nullptr;
        void *resolveDepthPlane = nullptr;
        void *cls = nullptr;
        void *respondsToSel = nullptr;
        void *depthAttachment = nullptr;
        void *clearDepth = nullptr;
        void *stencilAttachment = nullptr;
        void *clearStencil = nullptr;
        void *rtArrayLength = nullptr;
        void *rtWidth = nullptr;
        void *rtHeight = nullptr;
        void *defRasterSamples = nullptr;
    } rpSels;
};

extern thread_local TlsObjcCache t_objcCache;

inline TlsObjcCache &GetTlsObjcCache(RendererSessionState *sess) {
    if (__builtin_expect(t_objcCache.session != sess, 0)) {
        t_objcCache.session = sess;
        t_objcCache.msgSend = nullptr;
        t_objcCache.iosurfaceGetId = nullptr;
        t_objcCache.iosurfaceGetIdChecked = false;
        t_objcCache.sels.fill({});
        t_objcCache.classes.fill({});
        t_objcCache.rpSels = {};
    }
    return t_objcCache;
}

MsgSendFn GetMsgSend();
void *Sel(const char *name);
void *Cls(const char *name);

template <typename Ret = void *, typename... Args>
inline Ret Msg(void *obj, const char *selName, Args... args) {
    if (!obj) return Ret{};
    void *s = Sel(selName);
    if (!s) return Ret{};
    hm::probe::SyncCurrentGuestX18();
    auto fn = reinterpret_cast<Ret (*)(void *, void *, Args...)>(GetMsgSend());
    Ret out = fn(obj, s, args...);
    hm::probe::SyncCurrentGuestX18();
    return out;
}

template <typename... Args>
inline void MsgVoid(void *obj, const char *selName, Args... args) {
    if (!obj) return;
    void *s = Sel(selName);
    if (!s) return;
    hm::probe::SyncCurrentGuestX18();
    auto fn = reinterpret_cast<void (*)(void *, void *, Args...)>(GetMsgSend());
    fn(obj, s, args...);
    hm::probe::SyncCurrentGuestX18();
}

bool Responds(void *obj, const char *selName);
void *NsString(const char *utf8);
std::string FromNsString(void *ns);
void *Autorelease(void *obj);
void *MakeNSError(const std::string &msg);

// ---- Lock-Free Thread-Local Fast Handle Cache ----
struct FastSlot {
    void *obj = nullptr;
    uint64_t handle = 0;
    FacadeKind kind = FacadeKind::Count;
    uint64_t gen = 0;
    bool hasNoCopy = false;
    const uint8_t *noCopySrcPtr = nullptr;
    uint64_t noCopyBufHandle = 0;
    uint64_t noCopyCopyOffset = 0;
    uint64_t noCopyCopyLen = 0;
    uint64_t syncedEpoch = 0;
};

inline constexpr size_t kFastCacheSize = 256;
extern std::array<std::atomic<uint64_t>, static_cast<size_t>(FacadeKind::Count)> gKindCacheGen;
extern thread_local std::array<FastSlot, kFastCacheSize> t_fastCache;
extern thread_local uint64_t t_noCopyPassEpoch;
extern thread_local uint64_t t_noCopyDrawEpoch;

inline void BumpNoCopyEpochs() {
    ++t_noCopyPassEpoch;
    ++t_noCopyDrawEpoch;
}

inline size_t FastCacheSlot(void *obj) {
    const uintptr_t p = reinterpret_cast<uintptr_t>(obj);
    return ((p >> 4) ^ (p >> 12)) & (kFastCacheSize - 1);
}

void InvalidateHandleCache(FacadeKind kind = FacadeKind::Count);
void UpdateFastSlotNoCopy(void *obj, const HandleEntry &e);
bool LookupHandleSlot(void *obj, FastSlot *&outSlot);
bool LookupHandle(void *obj, uint64_t &outHandle, FacadeKind &outKind, bool *outHasNoCopy = nullptr);
uint64_t HandleOf(void *obj);
void SyncNoCopyFromSlot(FastSlot &slot, bool allowDedup);
uint64_t HandleOfSynced(void *obj, bool allowDedup = true);
FacadeKind KindOf(void *obj);
void ReleaseRustHandle(FacadeKind kind, uint64_t handle);
void *MakeFacade(FacadeKind kind, uint64_t handle, void *parent = nullptr);
uint64_t TakeHandle(void *obj, FacadeKind expectedKind);
uint8_t DetectGlassSentinelId(const uint8_t *b, size_t len, uint64_t w, uint64_t h, uint64_t bpr);

// ---- Common Fallback & Lifecycle IMPs ----
void FacadeDealloc(void *self, void *);
void *FacadeMethodSig(void *self, void *, void *sel);
void FacadeForwardInv(void *, void *, void *);
uint64_t RetZeroU64(void *, void *);
uint64_t RetOneU64(void *, void *);
bool RetFalse(void *, void *);
bool RetTrue(void *, void *);
uint8_t DeviceSupportsMemorylessRenderTargets(void *, void *);
void *RetNil(void *, void *);
void NoOpVoid(void *, void *);
void NoOpObj(void *, void *, void *);
void NoOpU64(void *, void *, uint64_t);
void NoOpU64U64(void *, void *, uint64_t, uint64_t);
void NoOpObjU64(void *, void *, void *, uint64_t);
void NoOpObjU64U64(void *, void *, void *, uint64_t, uint64_t);
void NoOpObjU64U64U64(void *, void *, void *, uint64_t, uint64_t, uint64_t);
void *CommonParent(void *self, void *);
void *CommonLabel(void *self, void *);
void CommonSetLabel(void *self, void *, void *label);

// ---- Cross-TU helpers & method tables: metal_objc_device.cpp ----
uint64_t ResolveEffectiveSampleCount(uint64_t devHandle, uint64_t requested);
uint32_t PackSwizzle(MTLTextureSwizzleChannels s);
void ReadTextureDescriptor(void *desc, uint64_t &w, uint64_t &h, uint64_t &d, uint64_t &mips,
    uint64_t &arr, uint64_t &samples, uint64_t &type, uint32_t &usage,
    uint64_t &fmt, uint64_t &storage, uint32_t &swizzle);
void PixelFormatBlockInfo(uint64_t fmt, uint64_t &bw, uint64_t &bh, uint64_t &bpb);
void GetDeviceMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void RegisterTextureLayoutClass(RendererSessionState &r, void *nsobj);

// ---- Cross-TU helpers & method tables: metal_objc_resources.cpp ----
bool GetTexInfo(void *self, HmMetalTextureInfo &out);
void *BuildRenderPipelineReflectionObj(uint64_t pipeHandle);
void InstallFunctionConstantValuesHooks();
void GetTextureMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetLibraryMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetFunctionMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetPipelineMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetBufferMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetSamplerMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetDepthStencilMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void RegisterReflectionClasses(RendererSessionState &r, void *nsobj);

// ---- Cross-TU helpers & method tables: metal_objc_encoders.cpp ----
bool DrainReadyCommandBuffers();
void GetQueueMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetCommandBufferMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetRenderEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetBlitEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetComputePipelineMethodTable(const MethodEntry *&outMethods, size_t &outCount);
void GetComputeEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount);

} // namespace hm::graphics::metal_bridge
