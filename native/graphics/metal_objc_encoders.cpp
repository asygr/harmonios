// Metal ObjC ABI bridge — CommandQueue, CommandBuffer, Render/Blit/Compute Encoders.

#include "metal_objc_bridge_internal.h"

namespace hm::graphics::metal_bridge {

// ============================================================================
// MTLCommandQueue & MTLCommandBuffer (O(1) Rust Pending CB Queue!)
// ============================================================================
void *QueueCommandBuffer(void *self, void *) {
    DrainReadyCommandBuffers();
    return Autorelease(MakeFacade(FacadeKind::CommandBuffer, hm_metal_objc_queue_command_buffer(HandleOf(self)), self));
}
void *QueueCommandBufferDesc(void *self, void *, void *) { return QueueCommandBuffer(self, nullptr); }

void CBAddCompletedHandler(void *self, void *cmd, void *block) {
    if (block) {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        if (auto it = R().handles.find(self); it != R().handles.end()) {
            it->second.hasCompletionHandler = true;
        }
    }
    if (R().entries.addCompletedHandler) {
        hm::probe::SyncCurrentGuestX18();
        R().entries.addCompletedHandler(self, cmd, block);
        hm::probe::SyncCurrentGuestX18();
    }
}


void BoostCurrentThreadQoS(uint32_t pid) {
#if defined(__OHOS__)
    thread_local bool s_boosted = false;
    if (s_boosted) return;
    const uint32_t bbPid = g_backboardPid.load(std::memory_order_relaxed);
    const bool isCompositor = (bbPid != 0 && pid == bbPid) || pid == 25;
    bool isInteractiveUserApp = false;
    if (!isCompositor) {
        const auto &argv = hm::probe::CurrentSession().customArgv;
        if (!argv.empty()) {
            const std::string &exe = argv[0];
            isInteractiveUserApp =
                exe.find(".app/") != std::string::npos &&
                exe.find(".appex/") == std::string::npos &&
                exe.find("Spotlight.app/") == std::string::npos &&
                exe.find("PosterBoard") == std::string::npos;
        }
    }
    // Boost backboardd (compositor), SpringBoard (pid 25), and foreground user app
    // Metal render threads (e.g. Unity GfxDeviceWorker) to USER_INTERACTIVE; keep
    // background wallpaper/widget/Spotlight/daemon GPU threads on efficiency cores.
    if (!isCompositor && !isInteractiveUserApp) return;
    s_boosted = true;
    using SetQosFn = int (*)(int);
    static SetQosFn s_setQos = []() -> SetQosFn {
        if (void *lib = dlopen("libqos.so", RTLD_NOW | RTLD_LOCAL)) {
            return reinterpret_cast<SetQosFn>(dlsym(lib, "OH_QoS_SetThreadQoS"));
        }
        return nullptr;
    }();
    if (s_setQos) {
        (void)s_setQos(5); // QOS_USER_INTERACTIVE
    }
    if (isInteractiveUserApp) {
        (void)setpriority(PRIO_PROCESS, 0, 2);
        const long ncpus = sysconf(_SC_NPROCESSORS_ONLN);
        if (ncpus >= 8) {
            cpu_set_t perfCores;
            CPU_ZERO(&perfCores);
            for (long c = 4; c < ncpus && c < CPU_SETSIZE; ++c) {
                CPU_SET(static_cast<int>(c), &perfCores);
            }
            (void)sched_setaffinity(0, sizeof(perfCores), &perfCores);
        }
    }
#else
    (void)pid;
#endif
}

void CBCommit(void *self, void *) {
    BumpNoCopyEpochs();
    const uint32_t curPid = CurrentPid();
    const uint32_t bbPid = g_backboardPid.load(std::memory_order_relaxed);
    const bool isBb = (bbPid != 0 && curPid == bbPid);
    ScopedBbTimer bbTimer(curPid, g_bbCommitUs);
    BoostCurrentThreadQoS(curPid);
    RecordGpuPidCommit(curPid);
    const uint64_t h = HandleOf(self);
    if (!h) return;
    bool hasCompHandler = false;
    bool hasPresentDrawables = false;
    {
        std::lock_guard<std::mutex> lock(R().handleMutex);
        auto it = R().handles.find(self);
        if (it != R().handles.end()) {
            if (it->second.committed) return;
            it->second.committed = true;
            it->second.completionRetain = true;
            hasCompHandler = it->second.hasCompletionHandler;
            hasPresentDrawables = !it->second.presentDrawables.empty();
        }
    }
    hm_gpu_cb_flush_iosurface_writes(h);
    MsgVoid(self, "retain");
    int32_t commitRc = 0;
    {
        ScopedGuestWaitRelease releaseGate(isBb);
        commitRc = hm_metal_objc_command_buffer_commit(h);
    }
    if (commitRc != 0) {
        static std::atomic<uint32_t> s_commitFails {0};
        if (s_commitFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "CBCommit FAILED pid=%{public}u cb=%{public}llu err=%{public}s",
                curPid, (unsigned long long)h, err);
        }
    }
    hm_gpu_cb_enqueue_pending(curPid, h, reinterpret_cast<uintptr_t>(self));
    // Non-backboardd processes (CoreImage in iconservicesagent, MPS in SpringBoard/apps,
    // and CAMetalLayer drawables in wallpaper extensions / Metal apps) may attach
    // `addCompletedHandler:` or `presentDrawable:` without calling `waitUntilCompleted`.
    // Wait for GPU completion before invoking completion handlers or `-[CAMetalDrawable present]`
    // so backboardd/CARenderServer always composites finished IOSurface pixels.
    if ((hasCompHandler || hasPresentDrawables) && !isBb) {
        const auto t0 = std::chrono::steady_clock::now();
        {
            ScopedGuestWaitRelease releaseGate(false);
            hm_metal_objc_command_buffer_wait(h, 5000);
        }
        const auto us = static_cast<uint64_t>(
            std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now() - t0).count());
        RecordGpuPidWaitUs(curPid, us);
    }
    DrainReadyCommandBuffers();
}

bool CBCommitAndWaitUntilSubmitted(void *self, void *) {
    CBCommit(self, nullptr);
    return true;
}

void CBWait(void *self, void *) {
    const uint64_t h = HandleOf(self);
    if (h) {
        const auto t0 = std::chrono::steady_clock::now();
        {
            ScopedGuestWaitRelease releaseGate(IsBackboardProcess());
            hm_metal_objc_command_buffer_wait(h, 5000);
        }
        const auto us = static_cast<uint64_t>(
            std::chrono::duration_cast<std::chrono::microseconds>(
                std::chrono::steady_clock::now() - t0).count());
        RecordGpuPidWaitUs(CurrentPid(), us);
    }
    DrainReadyCommandBuffers();
}
void CBWaitScheduled(void *self, void *) { DrainReadyCommandBuffers(); }
uint64_t CBStatus(void *self, void *) {
    const int32_t st = hm_metal_objc_command_buffer_status(HandleOf(self));
    return st >= 0 ? static_cast<uint64_t>(st) : 5;
}
void CBSetProtectionOptions(void *self, void *, uint64_t opts) {
    hm_metal_objc_command_buffer_set_protection_options(HandleOf(self), opts);
    std::lock_guard<std::mutex> lock(R().handleMutex);
    if (auto it = R().handles.find(self); it != R().handles.end()) it->second.protectionOptions = opts;
}
uint64_t CBProtectionOptions(void *self, void *) {
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto it = R().handles.find(self);
    return it != R().handles.end() ? it->second.protectionOptions : 0;
}
bool QueueSetGPUPriority(void *, void *, uint64_t) { return true; }
bool QueueSetGPUPriorityOff(void *, void *, uint64_t, uint16_t) { return true; }
void CBPresentDrawable(void *self, void *, void *drawable) {
    if (!drawable) return;
    void *ret = Msg<void *>(drawable, "retain");
    std::lock_guard<std::mutex> lock(R().handleMutex);
    if (auto it = R().handles.find(self); it != R().handles.end()) {
        it->second.presentDrawables.push_back(ret);
    } else if (ret) {
        MsgVoid(ret, "release");
    }
}
void CBPresentDrawableTime(void *s, void *, void *d, double) { CBPresentDrawable(s, nullptr, d); }

bool DrainReadyCommandBuffers() {
    std::lock_guard<std::recursive_mutex> drainLock(R().cbDrainMutex);
    uintptr_t ready[64] {};
    const size_t n = hm_gpu_cb_drain_completed(CurrentPid(), ready, 64);
    for (size_t i = 0; i < n; ++i) {
        void *cb = reinterpret_cast<void *>(ready[i]);
        if (!cb) continue;
        bool needSched = false, needComp = false, needRel = false;
        std::vector<void *> drawables;
        {
            std::lock_guard<std::mutex> lock(R().handleMutex);
            auto it = R().handles.find(cb);
            if (it == R().handles.end()) continue;
            needSched = !it->second.scheduledNotified;
            needComp = !it->second.completedNotified;
            it->second.scheduledNotified = true;
            it->second.completedNotified = true;
            drawables.swap(it->second.presentDrawables);
            needRel = it->second.completionRetain;
            it->second.completionRetain = false;
        }
        if (needSched && R().entries.notifyScheduled) {
            R().entries.notifyScheduled(cb, Sel("didScheduleWithStartTime:endTime:error:"), 0, 0, nullptr);
        }
        if (needComp) {
            for (void *d : drawables) {
                if (d) {
                    MsgVoid(d, "present");
                    MsgVoid(d, "release");
                }
            }
            if (R().entries.notifyCompleted) {
                R().entries.notifyCompleted(cb, Sel("didCompleteWithStartTime:endTime:error:"), 0, 0, nullptr);
            }
        }
        if (needRel) MsgVoid(cb, "release");
    }
    return true;
}

// ============================================================================
// MTLRenderCommandEncoder (100% Rust State Tracking & Glass Batch Flush!)
// ============================================================================
void ApplyEncoderSwap(void *encFacade, const HmGpuDrawAction &act) {
    if (!act.swapped) return;
    static std::atomic<uint32_t> s_swapLogs {0};
    if (s_swapLogs.fetch_add(1, std::memory_order_relaxed) < 16) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
            "GlassBatch swapped enc=%{public}llu cmd=%{public}llu pid=%{public}u",
            (unsigned long long)act.new_enc_handle, (unsigned long long)act.new_cmd_handle, CurrentPid());
    }
    std::lock_guard<std::mutex> lock(R().handleMutex);
    auto ef = R().handles.find(encFacade);
    if (ef != R().handles.end()) {
        void *cbFacade = ef->second.parent;
        ef->second.handle = act.new_enc_handle;
        if (cbFacade) {
            if (auto cf = R().handles.find(cbFacade); cf != R().handles.end()) {
                cf->second.handle = act.new_cmd_handle;
            }
        }
    }
    InvalidateHandleCache();
}

// ---- Render pass encoder ----

template <typename Ret = void *, typename... Args>
inline Ret MsgFast(MsgSendFn msgSend, void *obj, void *sel, Args... args) {
    if (!obj || !sel || !msgSend) return Ret{};
    auto fn = reinterpret_cast<Ret (*)(void *, void *, Args...)>(msgSend);
    return fn(obj, sel, args...);
}

void *CBRenderEncoder(void *self, void *, void *desc) {
    if (!desc) return nullptr;
    const uint32_t curPid = CurrentPid();
    ScopedBbTimer bbTimer(curPid, g_bbEncUs);
    const uint64_t cbHandle = HandleOf(self);
    if (!cbHandle) return nullptr;
    HmMetalRenderPassInfoEx info {};
    auto &tls = GetTlsObjcCache(&R());
    if (__builtin_expect(!tls.msgSend, 0)) {
        tls.msgSend = GuestFn<MsgSendFn>(hm::probe::GuestObjcRuntimeSymbol("_objc_msgSend"));
    }
    const MsgSendFn msgSend = tls.msgSend;
    if (__builtin_expect(!tls.rpSels.ready, 0)) {
        tls.rpSels.colorAttachments = Sel("colorAttachments");
        tls.rpSels.descAtIdx = Sel("_descriptorAtIndex:");
        tls.rpSels.objAtIdx = Sel("objectAtIndexedSubscript:");
        tls.rpSels.texture = Sel("texture");
        tls.rpSels.level = Sel("level");
        tls.rpSels.slice = Sel("slice");
        tls.rpSels.depthPlane = Sel("depthPlane");
        tls.rpSels.loadAction = Sel("loadAction");
        tls.rpSels.storeAction = Sel("storeAction");
        tls.rpSels.clearColor = Sel("clearColor");
        tls.rpSels.resolveTexture = Sel("resolveTexture");
        tls.rpSels.resolveLevel = Sel("resolveLevel");
        tls.rpSels.resolveSlice = Sel("resolveSlice");
        tls.rpSels.resolveDepthPlane = Sel("resolveDepthPlane");
        tls.rpSels.cls = Sel("class");
        tls.rpSels.respondsToSel = Sel("respondsToSelector:");
        tls.rpSels.depthAttachment = Sel("depthAttachment");
        tls.rpSels.clearDepth = Sel("clearDepth");
        tls.rpSels.stencilAttachment = Sel("stencilAttachment");
        tls.rpSels.clearStencil = Sel("clearStencil");
        tls.rpSels.rtArrayLength = Sel("renderTargetArrayLength");
        tls.rpSels.rtWidth = Sel("renderTargetWidth");
        tls.rpSels.rtHeight = Sel("renderTargetHeight");
        tls.rpSels.defRasterSamples = Sel("defaultRasterSampleCount");
        tls.rpSels.ready = true;
    }
    const auto &rs = tls.rpSels;
    // Batch all guest ObjC descriptor reads under a single x18 sync pair
    // instead of ~70 SyncCurrentGuestX18() calls per render pass.
    hm::probe::SyncCurrentGuestX18();
    if (void *atts = MsgFast<void *>(msgSend, desc, rs.colorAttachments)) {
        // Use Apple's non-allocating `_descriptorAtIndex:` peek when available
        // so unused color slots 1..7 return nil without lazily allocating 7 ObjC
        // MTLRenderPassColorAttachmentDescriptorInternal objects per pass.
        static thread_local void *t_peekAttsCls = nullptr;
        static thread_local bool t_peekSupported = false;
        void *attsCls = MsgFast<void *>(msgSend, atts, rs.cls);
        if (__builtin_expect(attsCls != t_peekAttsCls, 0)) {
            t_peekAttsCls = attsCls;
            t_peekSupported = MsgFast<bool>(msgSend, atts, rs.respondsToSel, rs.descAtIdx);
        }
        void *selAtIdx = t_peekSupported ? rs.descAtIdx : rs.objAtIdx;
        for (uint64_t i = 0; i < 8; ++i) {
            void *c = MsgFast<void *>(msgSend, atts, selAtIdx, i);
            if (!c) continue;
            void *tex = MsgFast<void *>(msgSend, c, rs.texture);
            const uint64_t th = HandleOf(tex);
            if (!th) continue;
            info.colors[i].base.texture = th;
            info.colors[i].base.level = MsgFast<uint64_t>(msgSend, c, rs.level);
            info.colors[i].base.slice = MsgFast<uint64_t>(msgSend, c, rs.slice);
            info.colors[i].base.depth_plane = MsgFast<uint64_t>(msgSend, c, rs.depthPlane);
            info.colors[i].base.load_action = MsgFast<uint64_t>(msgSend, c, rs.loadAction);
            info.colors[i].base.store_action = MsgFast<uint64_t>(msgSend, c, rs.storeAction);
            const MTLClearColor cc = MsgFast<MTLClearColor>(msgSend, c, rs.clearColor);
            info.colors[i].base.clear_red = cc.red;
            info.colors[i].base.clear_green = cc.green;
            info.colors[i].base.clear_blue = cc.blue;
            info.colors[i].base.clear_alpha = cc.alpha;
            hm_gpu_cb_note_texture_write(cbHandle, th);
            if (void *rt = MsgFast<void *>(msgSend, c, rs.resolveTexture)) {
                const uint64_t rth = HandleOf(rt);
                info.colors[i].resolve_texture = rth;
                info.colors[i].resolve_level = MsgFast<uint64_t>(msgSend, c, rs.resolveLevel);
                info.colors[i].resolve_slice = MsgFast<uint64_t>(msgSend, c, rs.resolveSlice);
                info.colors[i].resolve_depth_plane = MsgFast<uint64_t>(msgSend, c, rs.resolveDepthPlane);
                if (rth) hm_gpu_cb_note_texture_write(cbHandle, rth);
            }
        }
    }
    if (void *da = MsgFast<void *>(msgSend, desc, rs.depthAttachment)) {
        if (uint64_t th = HandleOf(MsgFast<void *>(msgSend, da, rs.texture))) {
            info.depth.texture = th;
            info.depth.level = MsgFast<uint64_t>(msgSend, da, rs.level);
            info.depth.slice = MsgFast<uint64_t>(msgSend, da, rs.slice);
            info.depth.load_action = MsgFast<uint64_t>(msgSend, da, rs.loadAction);
            info.depth.store_action = MsgFast<uint64_t>(msgSend, da, rs.storeAction);
            info.depth.clear_depth = MsgFast<double>(msgSend, da, rs.clearDepth);
            if (uint64_t rth = HandleOf(MsgFast<void *>(msgSend, da, rs.resolveTexture))) {
                info.depth.resolve_texture = rth;
            }
        }
    }
    if (void *sa = MsgFast<void *>(msgSend, desc, rs.stencilAttachment)) {
        if (uint64_t th = HandleOf(MsgFast<void *>(msgSend, sa, rs.texture))) {
            info.stencil.texture = th;
            info.stencil.level = MsgFast<uint64_t>(msgSend, sa, rs.level);
            info.stencil.slice = MsgFast<uint64_t>(msgSend, sa, rs.slice);
            info.stencil.load_action = MsgFast<uint64_t>(msgSend, sa, rs.loadAction);
            info.stencil.store_action = MsgFast<uint64_t>(msgSend, sa, rs.storeAction);
            info.stencil.clear_stencil = MsgFast<uint32_t>(msgSend, sa, rs.clearStencil);
            if (uint64_t rth = HandleOf(MsgFast<void *>(msgSend, sa, rs.resolveTexture))) {
                info.stencil.resolve_texture = rth;
            }
        }
    }
    info.render_target_array_length = MsgFast<uint64_t>(msgSend, desc, rs.rtArrayLength);
    info.render_target_width = MsgFast<uint64_t>(msgSend, desc, rs.rtWidth);
    info.render_target_height = MsgFast<uint64_t>(msgSend, desc, rs.rtHeight);
    const uint64_t reqDefSamples = MsgFast<uint64_t>(msgSend, desc, rs.defRasterSamples);
    hm::probe::SyncCurrentGuestX18();
    info.default_raster_sample_count = reqDefSamples
        ? ResolveEffectiveSampleCount(0, reqDefSamples)
        : 0;

    uint64_t encH = 0;
    {
        ScopedBbTimer rustTimer(curPid, g_bbEncRustUs);
        encH = hm_metal_objc_command_buffer_render_encoder_ex(cbHandle, &info);
    }
    if (!encH) {
        static std::atomic<uint32_t> s_encFails {0};
        if (s_encFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "CBRenderEncoder FAILED pid=%{public}u color0=%{public}llu err=%{public}s",
                curPid, (unsigned long long)info.colors[0].base.texture, err);
        }
        return nullptr;
    }
    RecordGpuPidPass(curPid);
    BumpNoCopyEpochs();
    void *facade = MakeFacade(FacadeKind::RenderEncoder, encH, self);
    return Autorelease(facade);
}

void EncSetPipeline(void *self, void *, void *pipe) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    const uint64_t eh = HandleOf(self);
    const uint64_t ph = HandleOf(pipe);
    if (hm_metal_objc_encoder_set_pipeline(eh, ph) != 0) {
        static std::atomic<uint32_t> s_setPipeFails {0};
        if (s_setPipeFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "EncSetPipeline FAILED pid=%{public}u self=%{public}p(eh=%{public}llu) pipe=%{public}p(ph=%{public}llu) err=%{public}s",
                CurrentPid(), self, (unsigned long long)eh, pipe, (unsigned long long)ph,
                LastRustError().c_str());
        }
    }
}
void EncSetViewport(void *self, void *, MTLViewport v) {
    hm_metal_objc_encoder_set_viewport(HandleOf(self), v.originX, v.originY, v.width, v.height, v.znear, v.zfar);
}
void EncSetScissor(void *self, void *, MTLScissorRect r) {
    hm_metal_objc_encoder_set_scissor(HandleOf(self), r.x, r.y, r.width, r.height);
}
void EncSetVertexBuffer(void *self, void *, void *buf, uint64_t off, uint64_t idx) {
    const uint32_t curPid = CurrentPid();
    ScopedBbTimer bbTimer(curPid, g_bbSetUs);
    const uint64_t bh = HandleOfSynced(buf);
    if (curPid > 50) {
        static std::atomic<uint32_t> s_vbLogs {0};
        if (__builtin_expect(s_vbLogs.load(std::memory_order_relaxed) < 12, 0) &&
            s_vbLogs.fetch_add(1, std::memory_order_relaxed) < 12) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
                "AppSetVertexBuf pid=%{public}u idx=%{public}llu off=%{public}llu bh=%{public}llu",
                curPid, (unsigned long long)idx, (unsigned long long)off, (unsigned long long)bh);
        }
    }
    hm_metal_objc_encoder_set_buffer(HandleOf(self), bh, off, idx, 0);
}
void EncSetFragmentBuffer(void *self, void *, void *buf, uint64_t off, uint64_t idx) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    hm_metal_objc_encoder_set_buffer(HandleOf(self), HandleOfSynced(buf), off, idx, 1);
}
void EncSetVertexBuffers(void *self, void *, void **bufs, const uint64_t *offs, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_buffer(eh, HandleOfSynced(bufs ? bufs[i] : nullptr), offs ? offs[i] : 0, r.location + i, 0);
}
void EncSetFragmentBuffers(void *self, void *, void **bufs, const uint64_t *offs, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_buffer(eh, HandleOfSynced(bufs ? bufs[i] : nullptr), offs ? offs[i] : 0, r.location + i, 1);
}
void EncSetVertexBufOff(void *self, void *, uint64_t off, uint64_t idx) {
    hm_metal_objc_encoder_set_buffer_offset(HandleOf(self), off, idx, 0);
}
void EncSetFragmentBufOff(void *self, void *, uint64_t off, uint64_t idx) {
    hm_metal_objc_encoder_set_buffer_offset(HandleOf(self), off, idx, 1);
}
void EncSetVertexBytes(void *self, void *, const void *bytes, uint64_t len, uint64_t idx) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    hm_metal_objc_encoder_set_bytes(HandleOf(self), reinterpret_cast<const uint8_t *>(bytes), len, idx, 0);
}
void EncSetVertexBufferStride(void *self, void *, void *buf, uint64_t off, uint64_t /*stride*/, uint64_t idx) {
    EncSetVertexBuffer(self, nullptr, buf, off, idx);
}
void EncSetVertexBuffersStride(void *self, void *, void **bufs, const uint64_t *offs, const uint64_t * /*strides*/, NSRange r) {
    EncSetVertexBuffers(self, nullptr, bufs, offs, r);
}
void EncSetVertexBufOffStride(void *self, void *, uint64_t off, uint64_t /*stride*/, uint64_t idx) {
    EncSetVertexBufOff(self, nullptr, off, idx);
}
void EncSetVertexBytesStride(void *self, void *, const void *bytes, uint64_t len, uint64_t /*stride*/, uint64_t idx) {
    EncSetVertexBytes(self, nullptr, bytes, len, idx);
}
void EncSetFragmentBytes(void *self, void *, const void *bytes, uint64_t len, uint64_t idx) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    hm_metal_objc_encoder_set_bytes(HandleOf(self), reinterpret_cast<const uint8_t *>(bytes), len, idx, 1);
}
void EncSetVertexTex(void *self, void *, void *tex, uint64_t idx) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    hm_metal_objc_encoder_set_vertex_texture(HandleOf(self), HandleOfSynced(tex), idx);
}
void EncSetFragmentTex(void *self, void *, void *tex, uint64_t idx) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbSetUs);
    hm_metal_objc_encoder_set_fragment_texture(HandleOf(self), HandleOfSynced(tex), idx);
}
void EncSetVertexTexs(void *self, void *, void **texs, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_vertex_texture(eh, HandleOfSynced(texs ? texs[i] : nullptr), r.location + i);
}
void EncSetFragmentTexs(void *self, void *, void **texs, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_fragment_texture(eh, HandleOfSynced(texs ? texs[i] : nullptr), r.location + i);
}
void EncSetVertexSamp(void *self, void *, void *samp, uint64_t idx) {
    hm_metal_objc_encoder_set_vertex_sampler(HandleOf(self), HandleOf(samp), idx);
}
void EncSetFragmentSamp(void *self, void *, void *samp, uint64_t idx) {
    hm_metal_objc_encoder_set_fragment_sampler(HandleOf(self), HandleOf(samp), idx);
}
void EncSetVertexSamps(void *self, void *, void **samps, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_vertex_sampler(eh, HandleOf(samps ? samps[i] : nullptr), r.location + i);
}
void EncSetFragmentSamps(void *self, void *, void **samps, NSRange r) {
    const uint64_t eh = HandleOf(self);
    for (uint64_t i = 0; i < r.length; ++i)
        hm_metal_objc_encoder_set_fragment_sampler(eh, HandleOf(samps ? samps[i] : nullptr), r.location + i);
}
void EncSetVertexSampLod(void *s, void *, void *samp, float, float, uint64_t idx) { EncSetVertexSamp(s, nullptr, samp, idx); }
void EncSetFragmentSampLod(void *s, void *, void *samp, float, float, uint64_t idx) { EncSetFragmentSamp(s, nullptr, samp, idx); }
void EncSetDepthStencil(void *self, void *, void *ds) {
    hm_metal_objc_encoder_set_depth_stencil_state(HandleOf(self), HandleOf(ds));
}
void EncSetStencilRef(void *self, void *, uint32_t v) {
    hm_metal_objc_encoder_set_stencil_reference_value(HandleOf(self), v);
}
void EncSetStencilRefFB(void *self, void *, uint32_t f, uint32_t b) {
    hm_metal_objc_encoder_set_stencil_reference_values(HandleOf(self), f, b);
}
void EncSetCullMode(void *self, void *, uint64_t m) {
    hm_metal_objc_encoder_set_cull_mode(HandleOf(self), m);
}
void EncSetFrontFace(void *self, void *, uint64_t w) {
    hm_metal_objc_encoder_set_front_facing_winding(HandleOf(self), w);
}
void EncSetTriFill(void *self, void *, uint64_t m) {
    hm_metal_objc_encoder_set_triangle_fill_mode(HandleOf(self), m);
}
void EncSetDepthClip(void *self, void *, uint64_t m) {
    hm_metal_objc_encoder_set_depth_clip_mode(HandleOf(self), m);
}
void EncSetBlendColor(void *self, void *, float r, float g, float b, float a) {
    hm_metal_objc_encoder_set_blend_color(HandleOf(self), r, g, b, a);
}
void EncSetColorStore(void *self, void *, uint64_t a, uint64_t i) { hm_metal_objc_encoder_set_color_store_action(HandleOf(self), a, i); }
void EncSetDepthStore(void *self, void *, uint64_t a) { hm_metal_objc_encoder_set_depth_store_action(HandleOf(self), a); }
void EncSetStencilStore(void *self, void *, uint64_t a) { hm_metal_objc_encoder_set_stencil_store_action(HandleOf(self), a); }

bool TryBindDummyMissingVertexBuffer(uint64_t eh, const char *err) {
    if (!err) return false;
    const char *p = std::strstr(err, "UnboundVertexBuffer");
    if (!p) return false;
    const char *idxPos = std::strstr(p, "index:");
    if (!idxPos) return false;
    idxPos += 6;
    while (*idxPos == ' ') ++idxPos;
    char *end = nullptr;
    const unsigned long slot = std::strtoul(idxPos, &end, 10);
    if (end == idxPos || slot > 30) return false;
    static std::atomic<uint64_t> s_dummyZeroBuf {0};
    uint64_t dummy = s_dummyZeroBuf.load(std::memory_order_acquire);
    if (!dummy) {
        static std::mutex s_dummyMu;
        std::lock_guard<std::mutex> lock(s_dummyMu);
        dummy = s_dummyZeroBuf.load(std::memory_order_acquire);
        if (!dummy) {
            const uint64_t dev = hm_metal_objc_get_shared_device();
            if (dev) {
                std::vector<uint8_t> zeros(65536, 0);
                dummy = hm_metal_objc_device_new_buffer(dev, zeros.data(), zeros.size(), 0);
                s_dummyZeroBuf.store(dummy, std::memory_order_release);
            }
        }
    }
    if (!dummy) return false;
    static std::atomic<uint32_t> s_dummyLogs {0};
    if (s_dummyLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosCARenderer",
            "Auto-bound 64KB zero dummy vertex buffer slot=%{public}lu pid=%{public}u",
            slot, CurrentPid());
    }
    return hm_metal_objc_encoder_set_buffer(eh, dummy, 0, slot, 0) == 0;
}

void EncDrawBaseInst(void *self, void *, uint64_t prim, uint64_t start, uint64_t count, uint64_t inst, uint64_t baseInst) {
    ++t_noCopyDrawEpoch;
    const uint32_t curPid = CurrentPid();
    ScopedBbTimer bbTimer(curPid, g_bbDrawUs);
    RecordGpuPidDraw(curPid);
    const uint64_t eh = HandleOf(self);
    for (int attempt = 0; attempt < 5; ++attempt) {
        if (hm_metal_objc_encoder_draw(eh, prim, start, count, inst, baseInst) == 0) return;
        const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
        if (attempt < 4 && TryBindDummyMissingVertexBuffer(eh, err)) continue;
        static std::atomic<uint32_t> s_drawFails {0};
        if (s_drawFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "EncDraw FAILED pid=%{public}u err=%{public}s", CurrentPid(), err);
        }
        return;
    }
}
void EncDrawInst(void *s, void *, uint64_t p, uint64_t st, uint64_t c, uint64_t i) { EncDrawBaseInst(s, nullptr, p, st, c, i, 0); }
void EncDraw(void *s, void *, uint64_t p, uint64_t st, uint64_t c) { EncDrawBaseInst(s, nullptr, p, st, c, 1, 0); }

void EncDrawIdxBase(void *self, void *, uint64_t prim, uint64_t count, uint64_t idxType,
    void *idxBuf, uint64_t idxOff, uint64_t inst, int64_t baseVtx, uint64_t baseInst)
{
    ++t_noCopyDrawEpoch;
    const uint32_t curPid = CurrentPid();
    ScopedBbTimer bbTimer(curPid, g_bbDrawUs);
    RecordGpuPidDraw(curPid);
    const uint64_t eh = HandleOf(self);
    const uint64_t ib = HandleOf(idxBuf);
    if (!ib) return;
    for (int attempt = 0; attempt < 5; ++attempt) {
        if (hm_metal_objc_encoder_draw_indexed(eh, prim, count, idxType, ib, idxOff, inst, baseVtx, baseInst) == 0) return;
        const char *err = hm_metal_objc_last_error() ? hm_metal_objc_last_error() : "";
        if (attempt < 4 && TryBindDummyMissingVertexBuffer(eh, err)) continue;
        static std::atomic<uint32_t> s_drawIdxFails {0};
        if (s_drawIdxFails.fetch_add(1, std::memory_order_relaxed) < 16) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosCARenderer",
                "EncDrawIndexed FAILED pid=%{public}u err=%{public}s", CurrentPid(), err);
        }
        return;
    }
}
void EncDrawIdxInst(void *s, void *, uint64_t p, uint64_t c, uint64_t t, void *b, uint64_t o, uint64_t i) {
    EncDrawIdxBase(s, nullptr, p, c, t, b, o, i, 0, 0);
}
void EncDrawIdx(void *s, void *, uint64_t p, uint64_t c, uint64_t t, void *b, uint64_t o) {
    EncDrawIdxBase(s, nullptr, p, c, t, b, o, 1, 0, 0);
}

void EncEnd(void *self, void *) {
    ScopedBbTimer bbTimer(CurrentPid(), g_bbEndUs);
    BumpNoCopyEpochs();
    const uint64_t h = TakeHandle(self, FacadeKind::RenderEncoder);
    if (h) hm_metal_objc_encoder_end(h);
}

// ============================================================================
// MTLBlitCommandEncoder & MTLComputeCommandEncoder
// ============================================================================
void *CBBlitEncoder(void *self, void *) {
    BumpNoCopyEpochs();
    return Autorelease(MakeFacade(FacadeKind::BlitEncoder, hm_metal_objc_command_buffer_blit_encoder(HandleOf(self)), self));
}
void *CBBlitEncoderDesc(void *self, void *, void *) { return CBBlitEncoder(self, nullptr); }

void BlitBufToBuf(void *s, void *, void *src, uint64_t so, void *dst, uint64_t doff, uint64_t sz) {
    hm_metal_objc_blit_copy_buffer_to_buffer(HandleOf(s), HandleOfSynced(src, false), so, HandleOf(dst), doff, sz);
}
void BlitBufToTex(void *s, void *, void *src, uint64_t so, uint64_t bpr, uint64_t bpi, MTLSize sz,
    void *dst, uint64_t slc, uint64_t lvl, MTLOrigin orig)
{
    const uint64_t srcH = HandleOfSynced(src, false);
    const uint64_t dstH = HandleOf(dst);
    if (sz.width == 2 && sz.height == 2) {
        const uint64_t slen = hm_metal_objc_buffer_length(srcH);
        const auto *base = reinterpret_cast<const uint8_t *>(hm_metal_objc_buffer_contents(srcH));
        if (base && so < slen) {
            const uint8_t gid = DetectGlassSentinelId(base + so, slen - so, sz.width, sz.height, bpr);
            if (gid != 0) {
                hm_gpu_texture_set_glass_id(dstH, gid);
                static std::atomic<uint32_t> s_blitSentLogs {0};
                if (s_blitSentLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGlass",
                        "Detected 2x2 glass sentinel id=%{public}u via BlitBufToTex tex=%{public}llu pid=%{public}u",
                        (unsigned)gid, (unsigned long long)dstH, CurrentPid());
                }
            }
        }
    }
    hm_gpu_cb_note_texture_write(HandleOf(CommonParent(s, nullptr)), dstH);
    hm_metal_objc_blit_copy_buffer_to_texture(HandleOf(s), srcH, so, bpr, bpi,
        sz.width, sz.height, sz.depth, dstH, slc, lvl, orig.x, orig.y, orig.z);
}
void BlitBufToTexOpts(void *s, void *, void *src, uint64_t so, uint64_t bpr, uint64_t bpi, MTLSize sz,
    void *dst, uint64_t slc, uint64_t lvl, MTLOrigin orig, uint64_t)
{
    BlitBufToTex(s, nullptr, src, so, bpr, bpi, sz, dst, slc, lvl, orig);
}
void BlitTexToBuf(void *s, void *, void *src, uint64_t slc, uint64_t lvl, MTLOrigin orig, MTLSize sz,
    void *dst, uint64_t doff, uint64_t bpr, uint64_t bpi)
{
    hm_metal_objc_blit_copy_texture_to_buffer(HandleOf(s), HandleOfSynced(src, false), slc, lvl,
        orig.x, orig.y, orig.z, sz.width, sz.height, sz.depth, HandleOf(dst), doff, bpr, bpi);
}
void BlitTexToBufOpts(void *s, void *, void *src, uint64_t slc, uint64_t lvl, MTLOrigin orig, MTLSize sz,
    void *dst, uint64_t doff, uint64_t bpr, uint64_t bpi, uint64_t)
{
    BlitTexToBuf(s, nullptr, src, slc, lvl, orig, sz, dst, doff, bpr, bpi);
}
void BlitTexToTex(void *s, void *, void *src, uint64_t ss, uint64_t sl, MTLOrigin so, MTLSize sz,
    void *dst, uint64_t ds, uint64_t dl, MTLOrigin dorig)
{
    const uint64_t dstH = HandleOf(dst);
    hm_gpu_cb_note_texture_write(HandleOf(CommonParent(s, nullptr)), dstH);
    hm_metal_objc_blit_copy_texture_to_texture(HandleOf(s), HandleOfSynced(src, false), ss, sl,
        so.x, so.y, so.z, sz.width, sz.height, sz.depth, dstH, ds, dl, dorig.x, dorig.y, dorig.z);
}
void BlitTexWhole(void *s, void *, void *src, void *dst) {
    HmMetalTextureInfo info {};
    if (!GetTexInfo(src, info)) return;
    BlitTexToTex(s, nullptr, src, 0, 0, {0, 0, 0}, {info.width, info.height, std::max<uint64_t>(1, info.depth)},
        dst, 0, 0, {0, 0, 0});
}
void BlitTexSlices(void *s, void *, void *src, uint64_t srcSlice, uint64_t srcLevel,
    void *dst, uint64_t dstSlice, uint64_t dstLevel, uint64_t sliceCount, uint64_t levelCount)
{
    HmMetalTextureInfo info {};
    if (!GetTexInfo(src, info)) return;
    for (uint64_t l = 0; l < levelCount; ++l) {
        const uint64_t w = std::max<uint64_t>(1, info.width >> (srcLevel + l));
        const uint64_t h = std::max<uint64_t>(1, info.height >> (srcLevel + l));
        const uint64_t d = std::max<uint64_t>(1, info.depth >> (srcLevel + l));
        for (uint64_t sl = 0; sl < sliceCount; ++sl) {
            BlitTexToTex(s, nullptr, src, srcSlice + sl, srcLevel + l, {0, 0, 0}, {w, h, d},
                dst, dstSlice + sl, dstLevel + l, {0, 0, 0});
        }
    }
}
void BlitFillBuf(void *s, void *, void *buf, NSRange r, uint8_t val) {
    hm_metal_objc_blit_fill_buffer(HandleOf(s), HandleOf(buf), r.location, r.length, val);
}
void BlitGenMips(void *s, void *, void *tex) { hm_metal_objc_blit_generate_mipmaps(HandleOf(s), HandleOf(tex)); }
void BlitEnd(void *self, void *) {
    BumpNoCopyEpochs();
    const uint64_t h = TakeHandle(self, FacadeKind::BlitEncoder);
    if (h) hm_metal_objc_blit_end(h);
}

void *CBComputeEncoderDT(void *self, void *, uint64_t dt) {
    return Autorelease(MakeFacade(FacadeKind::ComputeEncoder, hm_metal_objc_command_buffer_compute_encoder(HandleOf(self), dt), self));
}
void *CBComputeEncoder(void *self, void *) { return CBComputeEncoderDT(self, nullptr, 0); }
void *CBComputeEncoderDesc(void *self, void *, void *) { return CBComputeEncoderDT(self, nullptr, 0); }

uint64_t CompMaxThreads(void *s, void *) { return hm_metal_objc_compute_pipeline_max_total_threads(HandleOf(s)); }
uint64_t CompExecWidth(void *s, void *) { return hm_metal_objc_compute_pipeline_thread_execution_width(HandleOf(s)); }
uint64_t CompStaticTGMem(void *s, void *) { return hm_metal_objc_compute_pipeline_static_threadgroup_memory(HandleOf(s)); }

void CompSetPipeline(void *s, void *, void *p) { hm_metal_objc_compute_set_pipeline(HandleOf(s), HandleOf(p)); }
void CompSetBuffer(void *s, void *, void *b, uint64_t o, uint64_t i) { hm_metal_objc_compute_set_buffer(HandleOf(s), HandleOf(b), o, i); }
void CompSetBuffers(void *s, void *, void **bs, const uint64_t *os, NSRange r) {
    for (uint64_t i = 0; i < r.length; ++i) CompSetBuffer(s, nullptr, bs ? bs[i] : nullptr, os ? os[i] : 0, r.location + i);
}
void CompSetBufOff(void *s, void *, uint64_t o, uint64_t i) { hm_metal_objc_compute_set_buffer_offset(HandleOf(s), o, i); }
void CompSetBytes(void *s, void *, const void *p, uint64_t l, uint64_t i) {
    hm_metal_objc_compute_set_bytes(HandleOf(s), reinterpret_cast<const uint8_t *>(p), l, i);
}
void CompSetTex(void *s, void *, void *t, uint64_t i) {
    const uint64_t th = HandleOf(t);
    hm_gpu_cb_note_texture_write(HandleOf(CommonParent(s, nullptr)), th);
    hm_metal_objc_compute_set_texture(HandleOf(s), th, i);
}
void CompSetTexs(void *s, void *, void **ts, NSRange r) {
    for (uint64_t i = 0; i < r.length; ++i) CompSetTex(s, nullptr, ts ? ts[i] : nullptr, r.location + i);
}
void CompSetSamp(void *s, void *, void *sp, uint64_t i) { hm_metal_objc_compute_set_sampler(HandleOf(s), HandleOf(sp), i); }
void CompSetSamps(void *s, void *, void **sps, NSRange r) {
    for (uint64_t i = 0; i < r.length; ++i) CompSetSamp(s, nullptr, sps ? sps[i] : nullptr, r.location + i);
}
void CompSetTGMem(void *s, void *, uint64_t l, uint64_t i) { hm_metal_objc_compute_set_threadgroup_memory_length(HandleOf(s), l, i); }
void CompDispatchTG(void *s, void *, MTLSize g, MTLSize t) {
    hm_metal_objc_compute_dispatch_threadgroups(HandleOf(s), g.width, g.height, g.depth, t.width, t.height, t.depth);
}
void CompDispatchThreads(void *s, void *, MTLSize w, MTLSize t) {
    hm_metal_objc_compute_dispatch_threads(HandleOf(s), w.width, w.height, w.depth, t.width, t.height, t.depth);
}
void CompDispatchIndirect(void *s, void *, void *b, uint64_t o, MTLSize t) {
    hm_metal_objc_compute_dispatch_threadgroups_indirect(HandleOf(s), HandleOf(b), o, t.width, t.height, t.depth);
}
void CompMemBarrier(void *s, void *, uint64_t sc) { hm_metal_objc_compute_memory_barrier_scope(HandleOf(s), sc); }
void CompEnd(void *self, void *) {
    const uint64_t h = TakeHandle(self, FacadeKind::ComputeEncoder);
    if (h) hm_metal_objc_compute_end(h);
}


void GetQueueMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry qM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"commandBuffer", (void *)&QueueCommandBuffer, "@16@0:8"},
        {"commandBufferWithUnretainedReferences", (void *)&QueueCommandBuffer, "@16@0:8"},
        {"commandBufferWithDescriptor:", (void *)&QueueCommandBufferDesc, "@24@0:8@16"},
        {"setCompletionQueue:", (void *)&NoOpObj, "v24@0:8@16"},
        {"setSubmissionQueue:", (void *)&NoOpObj, "v24@0:8@16"},
        {"setGPUPriority:", (void *)&QueueSetGPUPriority, "B24@0:8Q16"},
        {"setGPUPriority:offset:", (void *)&QueueSetGPUPriorityOff, "B28@0:8Q16S24"},
        {"setBackgroundGPUPriority:", (void *)&QueueSetGPUPriority, "B24@0:8Q16"},
        {"setBackgroundGPUPriority:offset:", (void *)&QueueSetGPUPriorityOff, "B28@0:8Q16S24"},
    };

    outMethods = qM;
    outCount = std::size(qM);
}

void GetCommandBufferMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry cbM[] = {
        {"commandQueue", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"commit", (void *)&CBCommit, "v16@0:8"},
        {"commitAndWaitUntilSubmitted", (void *)&CBCommitAndWaitUntilSubmitted, "B16@0:8"},
        {"enqueue", (void *)&NoOpVoid, "v16@0:8"},
        {"waitUntilCompleted", (void *)&CBWait, "v16@0:8"},
        {"waitUntilComplete", (void *)&CBWait, "v16@0:8"},
        {"waitUntilScheduled", (void *)&CBWaitScheduled, "v16@0:8"},
        {"addCompletedHandler:", (void *)&CBAddCompletedHandler, "v24@0:8@?16"},
        {"status", (void *)&CBStatus, "Q16@0:8"},
        {"retainedReferences", (void *)&RetTrue, "B16@0:8"},
        {"setProtectionOptions:", (void *)&CBSetProtectionOptions, "v24@0:8Q16"},
        {"protectionOptions", (void *)&CBProtectionOptions, "Q16@0:8"},
        {"setResponsibleTaskIDs:count:", (void *)&NoOpObjU64, "v28@0:8r^I16I24"},
        {"renderCommandEncoderWithDescriptor:", (void *)&CBRenderEncoder, "@24@0:8@16"},
        {"blitCommandEncoder", (void *)&CBBlitEncoder, "@16@0:8"},
        {"blitCommandEncoderWithDescriptor:", (void *)&CBBlitEncoderDesc, "@24@0:8@16"},
        {"computeCommandEncoder", (void *)&CBComputeEncoder, "@16@0:8"},
        {"computeCommandEncoderWithDescriptor:", (void *)&CBComputeEncoderDesc, "@24@0:8@16"},
        {"computeCommandEncoderWithDispatchType:", (void *)&CBComputeEncoderDT, "@24@0:8Q16"},
        {"presentDrawable:", (void *)&CBPresentDrawable, "v24@0:8@16"},
        {"presentDrawable:atTime:", (void *)&CBPresentDrawableTime, "v32@0:8@16d24"},
        {"presentDrawable:afterMinimumDuration:", (void *)&CBPresentDrawableTime, "v32@0:8@16d24"},
        {"encodeSignalEvent:value:", (void *)&NoOpObjU64, "v32@0:8@16Q24"},
        {"encodeWaitForEvent:value:", (void *)&NoOpObjU64, "v32@0:8@16Q24"},
    };

    outMethods = cbM;
    outCount = std::size(cbM);
}

void GetRenderEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry encM[] = {
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"pushDebugGroup:", (void *)&NoOpObj, "v24@0:8@16"},
        {"popDebugGroup", (void *)&NoOpVoid, "v16@0:8"},
        {"insertDebugSignpost:", (void *)&NoOpObj, "v24@0:8@16"},
        {"setRenderPipelineState:", (void *)&EncSetPipeline, "v24@0:8@16"},
        {"setViewport:", (void *)&EncSetViewport, "v64@0:8{?=dddddd}16"},
        {"setScissorRect:", (void *)&EncSetScissor, "v48@0:8{?=QQQQ}16"},
        {"setVertexBuffer:offset:atIndex:", (void *)&EncSetVertexBuffer, "v40@0:8@16Q24Q32"},
        {"setVertexBuffers:offsets:withRange:", (void *)&EncSetVertexBuffers, "v48@0:8r^@16r^Q24{_NSRange=QQ}32"},
        {"setVertexBufferOffset:atIndex:", (void *)&EncSetVertexBufOff, "v32@0:8Q16Q24"},
        {"setVertexBytes:length:atIndex:", (void *)&EncSetVertexBytes, "v40@0:8r^v16Q24Q32"},
        {"setVertexBuffer:offset:attributeStride:atIndex:", (void *)&EncSetVertexBufferStride, "v48@0:8@16Q24Q32Q40"},
        {"setVertexBuffers:offsets:attributeStrides:withRange:", (void *)&EncSetVertexBuffersStride, "v56@0:8r^@16r^Q24r^Q32{_NSRange=QQ}40"},
        {"setVertexBufferOffset:attributeStride:atIndex:", (void *)&EncSetVertexBufOffStride, "v40@0:8Q16Q24Q32"},
        {"setVertexBytes:length:attributeStride:atIndex:", (void *)&EncSetVertexBytesStride, "v48@0:8r^v16Q24Q32Q40"},
        {"setVertexTexture:atIndex:", (void *)&EncSetVertexTex, "v32@0:8@16Q24"},
        {"setVertexTextures:withRange:", (void *)&EncSetVertexTexs, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setVertexSamplerState:atIndex:", (void *)&EncSetVertexSamp, "v32@0:8@16Q24"},
        {"setVertexSamplerStates:withRange:", (void *)&EncSetVertexSamps, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setVertexSamplerState:lodMinClamp:lodMaxClamp:atIndex:", (void *)&EncSetVertexSampLod, "v40@0:8@16f24f28Q32"},
        {"setFragmentBuffer:offset:atIndex:", (void *)&EncSetFragmentBuffer, "v40@0:8@16Q24Q32"},
        {"setFragmentBuffers:offsets:withRange:", (void *)&EncSetFragmentBuffers, "v48@0:8r^@16r^Q24{_NSRange=QQ}32"},
        {"setFragmentBufferOffset:atIndex:", (void *)&EncSetFragmentBufOff, "v32@0:8Q16Q24"},
        {"setFragmentBytes:length:atIndex:", (void *)&EncSetFragmentBytes, "v40@0:8r^v16Q24Q32"},
        {"setFragmentTexture:atIndex:", (void *)&EncSetFragmentTex, "v32@0:8@16Q24"},
        {"setFragmentTextures:withRange:", (void *)&EncSetFragmentTexs, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setFragmentSamplerState:atIndex:", (void *)&EncSetFragmentSamp, "v32@0:8@16Q24"},
        {"setFragmentSamplerStates:withRange:", (void *)&EncSetFragmentSamps, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setFragmentSamplerState:lodMinClamp:lodMaxClamp:atIndex:", (void *)&EncSetFragmentSampLod, "v40@0:8@16f24f28Q32"},
        {"setDepthStencilState:", (void *)&EncSetDepthStencil, "v24@0:8@16"},
        {"setStencilReferenceValue:", (void *)&EncSetStencilRef, "v20@0:8I16"},
        {"setStencilFrontReferenceValue:backReferenceValue:", (void *)&EncSetStencilRefFB, "v24@0:8I16I20"},
        {"setCullMode:", (void *)&EncSetCullMode, "v24@0:8Q16"},
        {"setFrontFacingWinding:", (void *)&EncSetFrontFace, "v24@0:8Q16"},
        {"setTriangleFillMode:", (void *)&EncSetTriFill, "v24@0:8Q16"},
        {"setDepthClipMode:", (void *)&EncSetDepthClip, "v24@0:8Q16"},
        {"setBlendColorRed:green:blue:alpha:", (void *)&EncSetBlendColor, "v32@0:8f16f20f24f28"},
        {"setColorStoreAction:atIndex:", (void *)&EncSetColorStore, "v32@0:8Q16Q24"},
        {"setDepthStoreAction:", (void *)&EncSetDepthStore, "v24@0:8Q16"},
        {"setStencilStoreAction:", (void *)&EncSetStencilStore, "v24@0:8Q16"},
        {"useResource:usage:", (void *)&NoOpObjU64, "v32@0:8@16Q24"},
        {"useResources:count:usage:", (void *)&NoOpObjU64U64, "v40@0:8r^@16Q24Q32"},
        {"useResource:usage:stages:", (void *)&NoOpObjU64U64, "v40@0:8@16Q24Q32"},
        {"useResources:count:usage:stages:", (void *)&NoOpObjU64U64U64, "v48@0:8r^@16Q24Q32Q40"},
        {"drawPrimitives:vertexStart:vertexCount:", (void *)&EncDraw, "v40@0:8Q16Q24Q32"},
        {"drawPrimitives:vertexStart:vertexCount:instanceCount:", (void *)&EncDrawInst, "v48@0:8Q16Q24Q32Q40"},
        {"drawPrimitives:vertexStart:vertexCount:instanceCount:baseInstance:", (void *)&EncDrawBaseInst, "v56@0:8Q16Q24Q32Q40Q48"},
        {"drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:", (void *)&EncDrawIdx, "v56@0:8Q16Q24Q32@40Q48"},
        {"drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:", (void *)&EncDrawIdxInst, "v64@0:8Q16Q24Q32@40Q48Q56"},
        {"drawIndexedPrimitives:indexCount:indexType:indexBuffer:indexBufferOffset:instanceCount:baseVertex:baseInstance:", (void *)&EncDrawIdxBase, "v80@0:8Q16Q24Q32@40Q48Q56q64Q72"},
        {"endEncoding", (void *)&EncEnd, "v16@0:8"},
    };

    outMethods = encM;
    outCount = std::size(encM);
}

void GetBlitEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry blitM[] = {
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"pushDebugGroup:", (void *)&NoOpObj, "v24@0:8@16"},
        {"popDebugGroup", (void *)&NoOpVoid, "v16@0:8"},
        {"insertDebugSignpost:", (void *)&NoOpObj, "v24@0:8@16"},
        {"copyFromBuffer:sourceOffset:toBuffer:destinationOffset:size:", (void *)&BlitBufToBuf, "v56@0:8@16Q24@32Q40Q48"},
        {"copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:", (void *)&BlitBufToTex, "v120@0:8@16Q24Q32Q40{?=QQQ}48@72Q80Q88{?=QQQ}96"},
        {"copyFromBuffer:sourceOffset:sourceBytesPerRow:sourceBytesPerImage:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:options:", (void *)&BlitBufToTexOpts, "v128@0:8@16Q24Q32Q40{?=QQQ}48@72Q80Q88{?=QQQ}96Q120"},
        {"copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:", (void *)&BlitTexToBuf, "v120@0:8@16Q24Q32{?=QQQ}40{?=QQQ}64@88Q96Q104Q112"},
        {"copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toBuffer:destinationOffset:destinationBytesPerRow:destinationBytesPerImage:options:", (void *)&BlitTexToBufOpts, "v128@0:8@16Q24Q32{?=QQQ}40{?=QQQ}64@88Q96Q104Q112Q120"},
        {"copyFromTexture:sourceSlice:sourceLevel:sourceOrigin:sourceSize:toTexture:destinationSlice:destinationLevel:destinationOrigin:", (void *)&BlitTexToTex, "v136@0:8@16Q24Q32{?=QQQ}40{?=QQQ}64@88Q96Q104{?=QQQ}112"},
        {"copyFromTexture:toTexture:", (void *)&BlitTexWhole, "v32@0:8@16@24"},
        {"copyFromTexture:sourceSlice:sourceLevel:toTexture:destinationSlice:destinationLevel:sliceCount:levelCount:", (void *)&BlitTexSlices, "v80@0:8@16Q24Q32@40Q48Q56Q64Q72"},
        {"fillBuffer:range:value:", (void *)&BlitFillBuf, "v40@0:8@16{_NSRange=QQ}24C36"},
        {"generateMipmapsForTexture:", (void *)&BlitGenMips, "v24@0:8@16"},
        {"synchronizeResource:", (void *)&NoOpObj, "v24@0:8@16"},
        {"endEncoding", (void *)&BlitEnd, "v16@0:8"},
    };

    outMethods = blitM;
    outCount = std::size(blitM);
}

void GetComputePipelineMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry cpM[] = {
        {"device", (void *)&CommonParent, "@16@0:8"},
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"maxTotalThreadsPerThreadgroup", (void *)&CompMaxThreads, "Q16@0:8"},
        {"threadExecutionWidth", (void *)&CompExecWidth, "Q16@0:8"},
        {"staticThreadgroupMemoryLength", (void *)&CompStaticTGMem, "Q16@0:8"},
    };

    outMethods = cpM;
    outCount = std::size(cpM);
}

void GetComputeEncoderMethodTable(const MethodEntry *&outMethods, size_t &outCount) {
    static const MethodEntry ceM[] = {
        {"label", (void *)&CommonLabel, "@16@0:8"},
        {"setLabel:", (void *)&CommonSetLabel, "v24@0:8@16"},
        {"dispatchType", (void *)&RetZeroU64, "Q16@0:8"},
        {"pushDebugGroup:", (void *)&NoOpObj, "v24@0:8@16"},
        {"popDebugGroup", (void *)&NoOpVoid, "v16@0:8"},
        {"insertDebugSignpost:", (void *)&NoOpObj, "v24@0:8@16"},
        {"setComputePipelineState:", (void *)&CompSetPipeline, "v24@0:8@16"},
        {"setBuffer:offset:atIndex:", (void *)&CompSetBuffer, "v40@0:8@16Q24Q32"},
        {"setBuffers:offsets:withRange:", (void *)&CompSetBuffers, "v48@0:8r^@16r^Q24{_NSRange=QQ}32"},
        {"setBufferOffset:atIndex:", (void *)&CompSetBufOff, "v32@0:8Q16Q24"},
        {"setBytes:length:atIndex:", (void *)&CompSetBytes, "v40@0:8r^v16Q24Q32"},
        {"setTexture:atIndex:", (void *)&CompSetTex, "v32@0:8@16Q24"},
        {"setTextures:withRange:", (void *)&CompSetTexs, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setSamplerState:atIndex:", (void *)&CompSetSamp, "v32@0:8@16Q24"},
        {"setSamplerStates:withRange:", (void *)&CompSetSamps, "v40@0:8r^@16{_NSRange=QQ}24"},
        {"setThreadgroupMemoryLength:atIndex:", (void *)&CompSetTGMem, "v32@0:8Q16Q24"},
        {"dispatchThreadgroups:threadsPerThreadgroup:", (void *)&CompDispatchTG, "v64@0:8{?=QQQ}16{?=QQQ}40"},
        {"dispatchThreads:threadsPerThreadgroup:", (void *)&CompDispatchThreads, "v64@0:8{?=QQQ}16{?=QQQ}40"},
        {"dispatchThreadgroupsWithIndirectBuffer:indirectBufferOffset:threadsPerThreadgroup:", (void *)&CompDispatchIndirect, "v56@0:8@16Q24{?=QQQ}32"},
        {"memoryBarrierWithScope:", (void *)&CompMemBarrier, "v24@0:8Q16"},
        {"useResource:usage:", (void *)&NoOpObjU64, "v32@0:8@16Q24"},
        {"useResources:count:usage:", (void *)&NoOpObjU64U64, "v40@0:8r^@16Q24Q32"},
        {"useHeap:", (void *)&NoOpObj, "v24@0:8@16"},
        {"useHeaps:count:", (void *)&NoOpObjU64, "v32@0:8r^@16Q24"},
        {"endEncoding", (void *)&CompEnd, "v16@0:8"},
    };

    outMethods = ceM;
    outCount = std::size(ceM);
}

} // namespace hm::graphics::metal_bridge
