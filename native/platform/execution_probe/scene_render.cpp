#include "scene.h"
#include "kits/drag/drag_kit.h"
#include "text_editing.h"
#include "harmony_surface.h"
#include "bgra_frame.h"
#include "ca_layer_renderer.h"
#include <atomic>
#include <cstdio>
#include <cstring>
#include <ctime>
#include <functional>
#include <mutex>
#include <thread>
#include <unistd.h>
#include <sys/syscall.h>

namespace hm::probe {
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
// ---------------------------------------------------------------------------
// Spin sampler. A touch-ended spin loop runs as pure guest compute: no traps,
// no syscalls, no render-service traffic, so nothing logs while it burns the
// delivery thread. A watchdog tracks that thread's CPU time in
// /proc/self/task/<tid>/stat and, on sustained burn, sends logging-only
// SIGUSR2 PC samples (SampleSignalHandler in signal.cpp).
// ---------------------------------------------------------------------------
std::atomic<pid_t> gSamplerTid {0};
std::atomic<uint64_t> gSamplerProgressNs {0};
std::atomic<bool> gSamplerFirstFramePresented {false};
std::atomic<int64_t> gRootActiveDarwinSyscall {0};
std::atomic<uint64_t> gRootActiveDarwinPc {0};
std::atomic<uint64_t> gRootActiveDarwinLr {0};
std::atomic<uint64_t> gRootActiveDarwinFp {0};
std::atomic<uint64_t> gRootActiveDarwinArg0 {0};
std::atomic<uint64_t> gRootActiveDarwinArg1 {0};
std::atomic<uint64_t> gRootActiveDarwinArg2 {0};
std::atomic<uint64_t> gRootGuestBegin {0};

namespace {
std::atomic<bool> gSamplerRunning {false};

uint64_t SamplerThreadTicks(pid_t tid)
{
    char path[64];
    snprintf(path, sizeof(path), "/proc/self/task/%d/stat", tid);
    FILE *file = fopen(path, "r");
    if (!file) return 0;
    char line[512] {};
    const size_t nread = fread(line, 1, sizeof(line) - 1, file);
    fclose(file);
    // utime+stime are fields 14/15. Field 2 (comm) may contain spaces and
    // field 3 (state) is a letter, so parse the numeric tokens after ')'
    // and skip the state letter: the numeric tokens that follow are fields
    // 4, 5, ... in order.
    const char *cursor = static_cast<const char *>(memchr(line, ')', nread));
    if (!cursor) return 0;
    ++cursor;
    while (*cursor == ' ') ++cursor;
    if (!*cursor) return 0;
    ++cursor; // skip the single-character state field
    unsigned field = 3; // the field number the next numeric token maps to
    uint64_t utime = 0, stime = 0;
    while (*cursor) {
        while (*cursor == ' ') ++cursor;
        if (!*cursor) break;
        unsigned long long value = 0;
        if (sscanf(cursor, "%llu", &value) != 1) break;
        if (field == 14) utime = value;
        if (field == 15) { stime = value; break; }
        ++field;
        const char *next = static_cast<const char *>(memchr(cursor, ' ', strlen(cursor)));
        if (!next) break;
        cursor = next;
    }
    return utime + stime;
}

void SamplerWatchdog()
{
    gSamplerRunning.store(true, std::memory_order_release);
    uint64_t previousTicks = 0;
    int incidentSamples = 0;
    uint64_t lastStallSampleNs = 0;
    for (;;) {
        usleep(700 * 1000);
        const pid_t tid = gSamplerTid.load(std::memory_order_acquire);
        if (!tid) continue;
        const uint64_t ticks = SamplerThreadTicks(tid);
        if (!ticks) continue;
        const uint64_t delta = ticks > previousTicks ? ticks - previousTicks : 0;
        previousTicks = ticks;
        // 100 ticks/s: sustained burn over a 700 ms window (>88% of a full core,
        // i.e. >62/70 ticks) indicates a guest spin storm without false-triggering
        // SIGUSR2 + dladdr during active 90 FPS scrolling.
        if (delta > 62) {
            // Quantify the storm cost split: ticks per watchdog window vs
            // the trap counters in the same window. Logged every ~3.5 s
            // while the burn persists.
            if (incidentSamples % 5 == 0)
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "StormCPU tid=%{public}d windowTicks=%{public}llu totalTicks=%{public}llu",
                    tid, (unsigned long long)delta, (unsigned long long)ticks);
            if (incidentSamples < 90) {
                syscall(SYS_tgkill, getpid(), tid, SIGUSR2);
                ++incidentSamples;
            }
        } else {
            incidentSamples = 0;
        }
        timespec now {};
        clock_gettime(CLOCK_MONOTONIC, &now);
        const uint64_t nowNs = uint64_t(now.tv_sec) * 1000000000ULL + now.tv_nsec;
        const uint64_t progressNs = std::max(
            gSamplerProgressNs.load(std::memory_order_acquire),
            CurrentSession().lastMetalDirectPresentNs.load(std::memory_order_acquire));
        static uint64_t lastStallProgressNs = 0;
        static unsigned stallSamplesForWindow = 0;
        if (progressNs != lastStallProgressNs) {
            lastStallProgressNs = progressNs;
            stallSamplesForWindow = 0;
        }
        if (progressNs != 0 && nowNs > progressNs &&
                nowNs - progressNs > 4'000'000'000ULL &&
                nowNs - lastStallSampleNs > 2'000'000'000ULL &&
                stallSamplesForWindow < 4) {
            ++stallSamplesForWindow;
            const int64_t activeSys = gRootActiveDarwinSyscall.load(std::memory_order_acquire);
            const uint64_t activePc = gRootActiveDarwinPc.load(std::memory_order_relaxed);
            const uint64_t activeLr = gRootActiveDarwinLr.load(std::memory_order_relaxed);
            const uint64_t activeA0 = gRootActiveDarwinArg0.load(std::memory_order_relaxed);
            const uint64_t activeA1 = gRootActiveDarwinArg1.load(std::memory_order_relaxed);
            const uint64_t activeA2 = gRootActiveDarwinArg2.load(std::memory_order_relaxed);
            const uint64_t gBase = gRootGuestBegin.load(std::memory_order_relaxed);
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "StallSample tid=%{public}d noProgressMs=%{public}llu activeSys=%{public}lld pcOff=0x%{public}llx lrOff=0x%{public}llx a0=0x%{public}llx a1=0x%{public}llx a2=0x%{public}llx",
                tid, (unsigned long long)((nowNs - progressNs) / 1000000ULL),
                (long long)activeSys,
                (unsigned long long)(gBase && activePc >= gBase ? activePc - gBase : activePc),
                (unsigned long long)(gBase && activeLr >= gBase ? activeLr - gBase : activeLr),
                (unsigned long long)activeA0, (unsigned long long)activeA1, (unsigned long long)activeA2);
            if (uint64_t fp = gRootActiveDarwinFp.load(std::memory_order_relaxed)) {
                uint64_t f[10] {};
                for (int i = 0; i < 10 && fp >= 0x10000 && (fp & 7) == 0; ++i) {
                    const auto *pair = reinterpret_cast<const uint64_t *>(fp);
                    const uint64_t nextFp = pair[0];
                    const uint64_t lr = hm_pac_strip_instruction(pair[1]);
                    if (!lr) break;
                    f[i] = (gBase && lr >= gBase) ? (lr - gBase) : lr;
                    if (nextFp <= fp || nextFp - fp > 0x100000) break;
                    fp = nextFp;
                }
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "StallFrames f0=0x%{public}llx f1=0x%{public}llx f2=0x%{public}llx f3=0x%{public}llx f4=0x%{public}llx f5=0x%{public}llx f6=0x%{public}llx f7=0x%{public}llx",
                    (unsigned long long)f[0], (unsigned long long)f[1], (unsigned long long)f[2], (unsigned long long)f[3],
                    (unsigned long long)f[4], (unsigned long long)f[5], (unsigned long long)f[6], (unsigned long long)f[7]);
            }
            syscall(SYS_tgkill, getpid(), tid, SIGUSR2);
            lastStallSampleNs = nowNs;
        }
    }
}

} // namespace

void StartSamplerWatchdog()
{
    static std::once_flag once;
    std::call_once(once, [] {
        InstallSampleSignalHandler();
        std::thread(SamplerWatchdog).detach();
    });
}

void MarkSamplerProgress()
{
    timespec now {};
    clock_gettime(CLOCK_MONOTONIC, &now);
    gSamplerProgressNs.store(uint64_t(now.tv_sec) * 1000000000ULL + now.tv_nsec,
        std::memory_order_release);
}

void GuestSceneCalls::DispatchPendingTouches(void *window, void *application, const HmCacheImage *, uint64_t)
{
    if (!window || !application) return;
    // Track the delivery thread so the CPU-burn watchdog knows where to look.
    // The delivery thread is stable across events; the watchdog samples its
    // PC via SIGUSR2 when it burns CPU without returning to the run loop.
    StartSamplerWatchdog();
    gSamplerTid.store(static_cast<pid_t>(syscall(SYS_gettid)), std::memory_order_release);
    // Bootstrap/geometry snapshots may also encounter the touch queue. Once
    // the source is installed, only its normal main-RunLoop callback may drain
    // it; a legacy scene trampoline must not reenter UIKit to deliver input.
    if (CurrentSession().sceneEventSourceReady.load(std::memory_order_acquire) &&
            !CurrentSession().sceneEventDispatching) return;

    using SetLocFn = void (*)(void *, void *, double, double, bool);
    using SetPhaseFn = void (*)(void *, void *, long long);
    using SetTapFn = void (*)(void *, void *, unsigned long long);
    using SetTsFn = void (*)(void *, void *, double);
    using SetFirstFn = void (*)(void *, void *, bool);
    using HitTestFn = void *(*)(void *, void *, double, double, void *);
    using AddTouchFn = void (*)(void *, void *, void *, bool);
    using Dlsym = void *(*)(void *, const char *);

    const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));

#if !defined(__APPLE__)
    // The target reads touch/options as consecutive 32-bit stack words.
    // AAPCS64 would put separate narrow parameters eight bytes apart. One
    // eight-byte aggregate transports Darwin's actual stack layout intact.
    struct HIDContactOptions { uint32_t touch, options; };
    static_assert(sizeof(HIDContactOptions) == 8);
    using IOHIDEventCreateDigitizerEventFn = void *(*)(void *, uint64_t,
        uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
        double, double, double, double, double, uint32_t, HIDContactOptions);
#else
    using IOHIDEventCreateDigitizerEventFn = void *(*)(void *, uint64_t,
        uint32_t, uint32_t, uint32_t, uint32_t, uint32_t,
        double, double, double, double, double, uint32_t, uint32_t, uint32_t);
#endif
    using IOHIDEventCreateDigitizerFingerEventWithQualityFn = void *(*)(void *,
        uint64_t, uint32_t, uint32_t, uint32_t,
        double, double, double, double, double,
        double, double, double, double, double,
        uint32_t, uint32_t, uint32_t);
    using IOHIDEventSetIntegerValueFn = void (*)(void *, uint32_t, int);
    using IOHIDEventAppendEventFn = void (*)(void *, void *);
    using CFReleaseFn = void (*)(const void *);
    using MachAbsTime = uint64_t (*)();

    struct TouchSymbolCache {
        uint64_t base = 0;
        IOHIDEventCreateDigitizerEventFn createDigitizer = nullptr;
        IOHIDEventCreateDigitizerFingerEventWithQualityFn createFinger = nullptr;
        IOHIDEventSetIntegerValueFn setInteger = nullptr;
        IOHIDEventAppendEventFn appendEvent = nullptr;
        CFReleaseFn cfRelease = nullptr;
        MachAbsTime machAbs = nullptr;
        void *touchClass = nullptr;
    };
    static thread_local TouchSymbolCache symCache;
    const uint64_t cacheBase = CurrentSession().g_guestBegin;
    if (symCache.base != cacheBase || !symCache.touchClass) {
        SyncCurrentGuestX18();
        symCache = {};
        symCache.base = cacheBase;
        if (dlsym) {
            auto *global = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
            symCache.createDigitizer = reinterpret_cast<IOHIDEventCreateDigitizerEventFn>(
                dlsym(global, "IOHIDEventCreateDigitizerEvent"));
            symCache.createFinger = reinterpret_cast<IOHIDEventCreateDigitizerFingerEventWithQualityFn>(
                dlsym(global, "IOHIDEventCreateDigitizerFingerEventWithQuality"));
            symCache.setInteger = reinterpret_cast<IOHIDEventSetIntegerValueFn>(
                dlsym(global, "IOHIDEventSetIntegerValue"));
            symCache.appendEvent = reinterpret_cast<IOHIDEventAppendEventFn>(
                dlsym(global, "IOHIDEventAppendEvent"));
            symCache.cfRelease = reinterpret_cast<CFReleaseFn>(
                dlsym(global, "CFRelease"));
            symCache.machAbs = reinterpret_cast<MachAbsTime>(
                dlsym(global, "mach_absolute_time"));
        }
        symCache.touchClass = getClass("UITouch");
    }
    const auto createDigitizer = symCache.createDigitizer;
    const auto createFinger = symCache.createFinger;
    const auto setInteger = symCache.setInteger;
    const auto appendEvent = symCache.appendEvent;
    const auto cfRelease = symCache.cfRelease;
    const auto machAbs = symCache.machAbs;
    void *touchClass = symCache.touchClass;
    if (!touchClass) return;


    GuestTouchEvent input {};
    unsigned movesDeliveredThisTurn = 0;
    unsigned eventsDeliveredThisTurn = 0;
    auto &session = CurrentSession();
    auto syncPersistentTouch = [&]() {
        session.persistentTouch = nullptr;
        for (const auto &slot : session.activeTouches) {
            if (slot.active && slot.touch) {
                session.persistentTouch = slot.touch;
                break;
            }
        }
    };
    auto findTouchSlot = [&](int32_t pid) -> int {
        for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
            if (session.activeTouches[i].active && session.activeTouches[i].pointerId == pid)
                return static_cast<int>(i);
        }
        return -1;
    };
    auto allocTouchSlot = [&]() -> int {
        for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
            if (!session.activeTouches[i].active) return static_cast<int>(i);
        }
        return -1;
    };
    auto acquireTouchesEvent = [&]() -> void * {
        void *ev = callObject(application, "_touchesEvent");
        if (!ev) ev = callObjects(application, "_touchesEventForWindow:", window);
        if (!ev) {
            void *evtClass = getClass("UITouchesEvent");
            if (!evtClass) evtClass = getClass("UIEvent");
            if (evtClass) {
                void *allocEvt = callObject(evtClass, "alloc");
                ev = lookup(allocEvt, "_init") ? callObject(allocEvt, "_init") : callObject(allocEvt, "init");
            }
        }
        return ev;
    };
    auto endStaleTouchSlot = [&](int staleSlot, uint64_t endNs) {
        if (staleSlot < 0 || staleSlot >= static_cast<int>(GuestSessionState::kMaxActiveTouches)) return;
        auto &entry = session.activeTouches[staleSlot];
        if (!entry.active || !entry.touch) {
            entry = {};
            syncPersistentTouch();
            return;
        }
        void *staleTouch = entry.touch;
        void *ev = acquireTouchesEvent();
        if (void *setPhase = lookup(staleTouch, "setPhase:")) {
            reinterpret_cast<SetPhaseFn>(setPhase)(staleTouch, selector("setPhase:"), 3LL);
        }
        if (void *setTs = lookup(staleTouch, "setTimestamp:")) {
            reinterpret_cast<SetTsFn>(setTs)(staleTouch, selector("setTimestamp:"), static_cast<double>(endNs) * 1e-9);
        }
        for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
            if (static_cast<int>(i) == staleSlot) continue;
            if (session.activeTouches[i].active && session.activeTouches[i].touch) {
                void *sib = session.activeTouches[i].touch;
                if (void *sp = lookup(sib, "setPhase:")) {
                    reinterpret_cast<SetPhaseFn>(sp)(sib, selector("setPhase:"), 2LL);
                }
            }
        }
        if (ev) {
            callObject(ev, "_clearTouches");
            void *addImp = lookup(ev, "_addTouch:forDelayedDelivery:");
            for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
                if (!session.activeTouches[i].active || !session.activeTouches[i].touch) continue;
                if (addImp) {
                    reinterpret_cast<AddTouchFn>(addImp)(ev, selector("_addTouch:forDelayedDelivery:"), session.activeTouches[i].touch, false);
                } else {
                    callObjects(ev, "_addTouch:", session.activeTouches[i].touch);
                }
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                "Synthetically ending stale touch slot=%{public}d id=%{public}d touch=%{public}p",
                staleSlot, entry.pointerId, staleTouch);
            callObjects(application, "sendEvent:", ev);
        }
        entry = {};
        syncPersistentTouch();
    };
    while (PopGuestTouch(input)) {
        const auto inputData = input;
        const auto type = inputData.type;
        const auto pointerId = inputData.pointerId;
        const auto touchX = inputData.x;
        const auto touchY = inputData.y;
        const auto timestampNs = inputData.timestampNs;
        long long phase = 0;
        switch (type) {
            case 0: phase = 0; break; // Began
            case 2: phase = 1; break; // Moved
            case 1: phase = 3; break; // Ended
            case 3: phase = 4; break; // Cancelled
            default: continue;
        }

        int slotIndex = findTouchSlot(pointerId);
        sigjmp_buf touchJump;
        auto *prevProbe = activeProbe;
        if (sigsetjmp(touchJump, 1) != 0) {
            activeProbe = prevProbe;
            if (slotIndex >= 0 && (phase == 3 || phase == 4)) {
                session.activeTouches[slotIndex] = {};
            }
            syncPersistentTouch();
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosTouch", "Touch event dispatch caught a signal; recovering");
            continue;
        }
        activeProbe = &touchJump;

        if (HandleTextEditMenuTouch(CurrentSession(), *this, window, phase, touchX, touchY)) {
            if (slotIndex >= 0 && (phase == 3 || phase == 4)) {
                session.activeTouches[slotIndex] = {};
            }
            syncPersistentTouch();
            activeProbe = prevProbe;
            continue;
        }

        kits::NoteDragTouchLocation(touchX, touchY);
        if (kits::IsDragSessionActive()) {
            if (kits::ConsumePendingDragTouchCancel() && slotIndex >= 0 &&
                session.activeTouches[slotIndex].active && session.activeTouches[slotIndex].touch) {
                void *cancelTouch = session.activeTouches[slotIndex].touch;
                if (void *sp = lookup(cancelTouch, "setPhase:")) {
                    reinterpret_cast<SetPhaseFn>(sp)(cancelTouch, selector("setPhase:"), 4LL);
                }
                if (void *ev = acquireTouchesEvent()) {
                    callObject(ev, "_clearTouches");
                    callObjects(ev, "_addTouch:", cancelTouch);
                    callObjects(application, "sendEvent:", ev);
                }
                session.activeTouches[slotIndex] = {};
                syncPersistentTouch();
                slotIndex = -1;
            }
            if (kits::DeliverDragTouch(*this, window, application, type, touchX, touchY)) {
                if (slotIndex >= 0 && (phase == 3 || phase == 4)) {
                    session.activeTouches[slotIndex] = {};
                    syncPersistentTouch();
                }
                activeProbe = prevProbe;
                ++eventsDeliveredThisTurn;
                continue;
            }
        }

        void *touch = nullptr;
        if (phase == 0) {
            // Never overwrite an active UITouch for the same pointerId without
            // ending it first; otherwise apps tracking UITouch* identity (e.g.
            // Minecraft's tracked[12]) leak that finger as permanently held down.
            if (slotIndex >= 0) {
                endStaleTouchSlot(slotIndex, timestampNs);
                slotIndex = -1;
            }
            slotIndex = allocTouchSlot();
            if (slotIndex < 0) {
                endStaleTouchSlot(0, timestampNs);
                slotIndex = 0;
            }
            void *allocTouch = callObject(touchClass, "alloc");
            touch = allocTouch ? callObject(allocTouch, "init") : nullptr;
            if (touch) {
                session.activeTouches[slotIndex] = {true, pointerId, touch, touchX, touchY};
                syncPersistentTouch();
            }
        } else if (phase == 1) {
            if (slotIndex >= 0 && session.activeTouches[slotIndex].touch) {
                touch = session.activeTouches[slotIndex].touch;
                session.activeTouches[slotIndex].lastX = touchX;
                session.activeTouches[slotIndex].lastY = touchY;
            } else {
                // Promote an orphan Move (e.g. from legacy single-ID hosts after a
                // second finger lifted) to a full Began so hit-test and _responder
                // are properly bound instead of delivering with responder=(nil).
                slotIndex = allocTouchSlot();
                if (slotIndex < 0) {
                    endStaleTouchSlot(0, timestampNs);
                    slotIndex = 0;
                }
                void *allocTouch = callObject(touchClass, "alloc");
                touch = allocTouch ? callObject(allocTouch, "init") : nullptr;
                if (touch) {
                    phase = 0;
                    session.activeTouches[slotIndex] = {true, pointerId, touch, touchX, touchY};
                    syncPersistentTouch();
                }
            }
        } else {
            // phase == 3 (Ended) or phase == 4 (Cancelled):
            // Must match an active touch; never fabricate a brand-new UITouch with
            // responder=(nil) that the app never saw in touchesBegan:.
            if (slotIndex >= 0 && session.activeTouches[slotIndex].touch) {
                touch = session.activeTouches[slotIndex].touch;
                session.activeTouches[slotIndex].lastX = touchX;
                session.activeTouches[slotIndex].lastY = touchY;
            } else {
                activeProbe = prevProbe;
                continue;
            }
        }
        if (!touch) {
            activeProbe = prevProbe;
            continue;
        }

        void *event = acquireTouchesEvent();

        // UIKit binds a touch to its initial window & hit view for the entire sequence.
        // Walk all visible windows in reverse z-order (topmost / highest windowLevel first)
        // on phase == 0 so overlays like UIMenu / UIAlertController / context menu windows
        // receive touches ahead of the main app window.
        void *activeWindow = (phase == 0) ? nullptr : callObject(touch, "window");
        void *targetView = phase == 0 ? nullptr : callObject(touch, "view");
        void *boundResponder = phase == 0 ? nullptr : callObject(touch, "_responder");
        if (phase == 0) {
            void *scene = lookup(window, "windowScene") ? callObject(window, "windowScene") : nullptr;
            std::vector<void *> allWins;
            auto appendWins = [&](void *list) {
                const unsigned long cnt = list ? callCount(list, "count") : 0;
                for (unsigned long i = 0; i < cnt; ++i) {
                    void *w = callObjects(list, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                    if (!w) continue;
                    bool dup = false;
                    for (void *e : allWins) if (e == w) { dup = true; break; }
                    if (!dup) allWins.push_back(w);
                }
            };
            if (scene && lookup(scene, "_allWindowsIncludingInternalWindows:onlyVisibleWindows:")) {
                using AllWinsFn = void *(*)(void *, void *, bool, bool);
                appendWins(reinterpret_cast<AllWinsFn>(lookup(scene, "_allWindowsIncludingInternalWindows:onlyVisibleWindows:"))(
                    scene, selector("_allWindowsIncludingInternalWindows:onlyVisibleWindows:"), true, true));
            }
            if (void *winCls = getClass("UIWindow")) {
                if (void *imp = lookup(winCls, "allWindowsIncludingInternalWindows:onlyVisibleWindows:")) {
                    using AllWinsFn = void *(*)(void *, void *, bool, bool);
                    appendWins(reinterpret_cast<AllWinsFn>(imp)(
                        winCls, selector("allWindowsIncludingInternalWindows:onlyVisibleWindows:"), true, true));
                }
            }
            if (scene && lookup(scene, "windows")) appendWins(callObject(scene, "windows"));
            if (lookup(application, "windows")) appendWins(callObject(application, "windows"));
            using FloatFn = double (*)(void *, void *);
            std::stable_sort(allWins.begin(), allWins.end(), [&](void *a, void *b) {
                const double la = lookup(a, "windowLevel")
                    ? reinterpret_cast<FloatFn>(lookup(a, "windowLevel"))(a, selector("windowLevel")) : 0.0;
                const double lb = lookup(b, "windowLevel")
                    ? reinterpret_cast<FloatFn>(lookup(b, "windowLevel"))(b, selector("windowLevel")) : 0.0;
                return la < lb;
            });
            const unsigned long winCount = allWins.size();
            // Hit-test active inputAccessoryView docked above the HarmonyOS keyboard (~315pt)
            // before falling through to the main window.
            for (void *w : allWins) {
                const char *wCls = w ? getClassName(getObjectClass(w)) : nullptr;
                if (!wCls || std::strstr(wCls, "TextEffects") == nullptr) continue;
                if (lookup(w, "isHidden") && callCount(w, "isHidden")) continue;
                void *fr = lookup(window, "firstResponder") ? callObject(window, "firstResponder") : nullptr;
                if (!fr && lookup(w, "firstResponder")) fr = callObject(w, "firstResponder");
                void *acc = (fr && lookup(fr, "inputAccessoryView")) ? callObject(fr, "inputAccessoryView") : nullptr;
                if (acc && (!lookup(acc, "isHidden") || !callCount(acc, "isHidden"))) {
                    struct AccRect { double x, y, w, h; };
                    using GetRect = AccRect (*)(void *, void *);
                    const auto getB = reinterpret_cast<GetRect>(lookup(acc, "bounds"));
                    const auto getWB = reinterpret_cast<GetRect>(lookup(window, "bounds"));
                    const auto ab = getB ? getB(acc, selector("bounds")) : AccRect{};
                    const auto wb = getWB ? getWB(window, selector("bounds")) : AccRect{};
                    if (ab.w > 10.0 && ab.h > 10.0 && wb.h > 100.0) {
                        const double accTop = std::max(100.0, wb.h - 315.0 - ab.h);
                        const double accLeft = (wb.w - ab.w) * 0.5;
                        if (touchX >= accLeft && touchX <= accLeft + ab.w &&
                                touchY >= accTop && touchY <= accTop + ab.h) {
                            void *accHitImp = lookup(acc, "hitTest:withEvent:");
                            if (accHitImp) {
                                void *hit = reinterpret_cast<HitTestFn>(accHitImp)(
                                    acc, selector("hitTest:withEvent:"), touchX - accLeft, touchY - accTop, event);
                                if (hit) {
                                    activeWindow = lookup(acc, "window") && callObject(acc, "window")
                                        ? callObject(acc, "window") : w;
                                    targetView = hit;
                                }
                            }
                        }
                    }
                }
                break;
            }
            for (unsigned long idx = winCount; !targetView && idx > 0; --idx) {
                void *w = allWins[idx - 1];
                if (!w) continue;
                const char *wCls = getClassName(getObjectClass(w));
                const bool isTextEffects = wCls && std::strstr(wCls, "TextEffects") != nullptr;
                if (wCls && (std::strstr(wCls, "Keyboard") != nullptr ||
                        std::strstr(wCls, "Snapshot") != nullptr)) {
                    continue;
                }
                if (lookup(w, "isHidden") && callCount(w, "isHidden")) continue;
                if (lookup(w, "isUserInteractionEnabled") && !callCount(w, "isUserInteractionEnabled")) continue;
                if (lookup(w, "alpha")) {
                    const double a = reinterpret_cast<FloatFn>(lookup(w, "alpha"))(w, selector("alpha"));
                    if (a < 0.01) continue;
                }
                void *wHitImp = lookup(w, "hitTest:withEvent:");
                if (!wHitImp) continue;
                void *hit = reinterpret_cast<HitTestFn>(wHitImp)(w, selector("hitTest:withEvent:"), touchX, touchY, event);
                if (isTextEffects && hit) {
                    if (hit == w) {
                        hit = nullptr;
                    } else {
                        for (void *cur = hit; cur && cur != w; cur = callObject(cur, "superview")) {
                            const char *cCls = getClassName(getObjectClass(cur));
                            if (cCls && (std::strstr(cCls, "InputSet") != nullptr ||
                                    std::strstr(cCls, "Keyboard") != nullptr ||
                                    std::strstr(cCls, "EditingOverlay") != nullptr ||
                                    std::strstr(cCls, "RemoteInput") != nullptr)) {
                                hit = nullptr;
                                break;
                            }
                        }
                    }
                }
                if (hit) {
                    activeWindow = w;
                    targetView = hit;
                    if (w != window) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                            "Topmost window hit: win=%{public}p class=%{public}s hit=%{public}p hitClass=%{public}s (winCount=%{public}lu)",
                            w, wCls ? wCls : "?", hit, getClassName(getObjectClass(hit)), winCount);
                    }
                    break;
                }
            }
        }
        if (!activeWindow) activeWindow = window;
        callObjects(touch, "setWindow:", activeWindow);

        void *setLocImp = lookup(touch, "_setLocationInWindow:resetPrevious:");
        if (setLocImp) {
            reinterpret_cast<SetLocFn>(setLocImp)(touch, selector("_setLocationInWindow:resetPrevious:"), touchX, touchY, (phase == 0));
        }

        if (!targetView && !boundResponder) {
            void *hitTestImp = lookup(activeWindow, "hitTest:withEvent:");
            if (hitTestImp) {
                targetView = reinterpret_cast<HitTestFn>(hitTestImp)(activeWindow, selector("hitTest:withEvent:"), touchX, touchY, event);
            }
            if (!targetView) {
                void *rvc = callObject(activeWindow, "rootViewController");
                targetView = rvc ? callObject(rvc, "view") : activeWindow;
            }
        }
        if (phase == 0 && targetView) {
            callObjects(touch, "setView:", targetView);
        }

        void *setPhaseImp = lookup(touch, "setPhase:");
        if (setPhaseImp) {
            reinterpret_cast<SetPhaseFn>(setPhaseImp)(touch, selector("setPhase:"), phase);
        }

        void *setTapImp = lookup(touch, "setTapCount:");
        if (setTapImp) {
            reinterpret_cast<SetTapFn>(setTapImp)(touch, selector("setTapCount:"), 1ULL);
        }

        const double touchTime = static_cast<double>(timestampNs) * 1e-9;
        void *setTsImp = lookup(touch, "setTimestamp:");
        if (setTsImp) {
            reinterpret_cast<SetTsFn>(setTsImp)(touch, selector("setTimestamp:"), touchTime);
        }

        if (phase == 0 && lookup(touch, "_setIsFirstTouchForView:")) {
            bool firstForView = true;
            for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
                if (static_cast<int>(i) == slotIndex) continue;
                if (session.activeTouches[i].active && session.activeTouches[i].touch &&
                        callObject(session.activeTouches[i].touch, "view") == targetView) {
                    firstForView = false;
                    break;
                }
            }
            reinterpret_cast<SetFirstFn>(lookup(touch, "_setIsFirstTouchForView:"))(touch, selector("_setIsFirstTouchForView:"), firstForView);
        }
        if (phase == 0) {
            using SetU8Fn = void (*)(void *, void *, uint8_t);
            if (void *imp = lookup(touch, "_setPathIndex:")) {
                reinterpret_cast<SetU8Fn>(imp)(touch, selector("_setPathIndex:"), static_cast<uint8_t>(slotIndex + 1));
            }
            if (void *imp = lookup(touch, "_setPathIdentity:")) {
                reinterpret_cast<SetU8Fn>(imp)(touch, selector("_setPathIdentity:"), static_cast<uint8_t>(slotIndex + 2));
            }
        }

        void *handEvent = nullptr;
        if (createDigitizer && createFinger && setInteger && appendEvent && machAbs) {
            // Guest Mach timebase is Apple A15 24 MHz (125/3 ns/tick).
#if defined(__APPLE__)
            const uint64_t mTime = machAbs();
#else
            const uint64_t mTime = static_cast<uint64_t>((static_cast<unsigned __int128>(timestampNs) * 3U) / 125U);
#endif
            const uint32_t mask = (phase == 1) ? 4 : (1 | 2);
            const bool isTouching = phase != 3 && phase != 4;
            bool anyTouching = isTouching;
            for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
                if (static_cast<int>(i) == slotIndex) continue;
                if (session.activeTouches[i].active && session.activeTouches[i].touch) {
                    anyTouching = true;
                    break;
                }
            }
#if !defined(__APPLE__)
            handEvent = createDigitizer(nullptr, mTime, 3, 0, 0, mask, 0, 0, 0, 0, 0, 0,
                anyTouching ? 1U : 0U, HIDContactOptions {anyTouching ? 1U : 0U, 0});
#else
            handEvent = createDigitizer(nullptr, mTime, 3, 0, 0, mask, 0, 0, 0, 0, 0, 0,
                anyTouching ? 1U : 0U, anyTouching ? 1U : 0U, 0);
#endif
            if (handEvent) {
                setInteger(handEvent, 0xb0019, 1);
                void *finger = createFinger(nullptr, mTime, static_cast<uint32_t>(slotIndex + 1),
                    static_cast<uint32_t>(slotIndex + 2), mask, touchX, touchY, 0.0, 0.0, 0.0,
                    5.0, 5.0, 1.0, 1.0, 1.0, isTouching, isTouching, 0);
                if (finger) {
                    setInteger(finger, 0xb0019, 1);
                    appendEvent(handEvent, finger);
                    if (cfRelease) cfRelease(finger);
                }
                for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
                    if (static_cast<int>(i) == slotIndex) continue;
                    const auto &sib = session.activeTouches[i];
                    if (!sib.active || !sib.touch) continue;
                    void *sibFinger = createFinger(nullptr, mTime, static_cast<uint32_t>(i + 1),
                        static_cast<uint32_t>(i + 2), 0, sib.lastX, sib.lastY, 0.0, 0.0, 0.0,
                        5.0, 5.0, 1.0, 1.0, 1.0, 1, 1, 0);
                    if (sibFinger) {
                        setInteger(sibFinger, 0xb0019, 1);
                        appendEvent(handEvent, sibFinger);
                        if (cfRelease) cfRelease(sibFinger);
                    }
                }
                if (lookup(touch, "_setHidEvent:")) {
                    callObjects(touch, "_setHidEvent:", handEvent);
                }
                if (event && lookup(event, "_setHIDEvent:")) {
                    callObjects(event, "_setHIDEvent:", handEvent);
                }
            }
        }

        if (event) {
            callObject(event, "_clearTouches");
            if (phase == 0 && CurrentSession().logicalPid && hm_guest_pac_is_stripped()) {
                using Rehit = void *(*)(void *, void *, bool);
                const auto rehit = reinterpret_cast<Rehit>(GuestObjcRuntimeSymbol("UITouch.rehitTest"));
                void *container = rehit ? rehit(touch, event, true) : nullptr;
                if (container) {
                    const auto *className = getClassName(getObjectClass(container));
                    if (container == targetView && className &&
                            std::strcmp(className, "UIViewControllerWrapperView") == 0) {
                        // A settled navigation wrapper can be attached to the window
                        // while its hosting view has no UIKit event window.
                        auto *subviews = callObject(container, "subviews");
                        const auto count = callCount(subviews, "count");
                        for (unsigned long index = 0; index < count; ++index) {
                            auto *content = callObjects(subviews, "objectAtIndexedSubscript:",
                                reinterpret_cast<void *>(index));
                            if (!content) continue;
                            const auto *contentClass = getClassName(getObjectClass(content));
                            if (!contentClass || !std::strstr(contentClass, "NavigationStackHostingController") ||
                                    !std::strstr(contentClass, "HostingView") ||
                                    callObject(content, "window") ||
                                    !callCount(content, "isUserInteractionEnabled") ||
                                    callCount(content, "isHidden")) continue;
                            container = content;
                            break;
                        }
                    }
                    // iOS 26/27 Liquid Glass places UIKit._UIReparentingView above
                    // _UIContextMenuPlatterTransitionView inside _UIContextMenuContainerView,
                    // redirecting hitTest: to UIKit.MagicMorphView (under
                    // _UIMorphAnimationContainerView) and shadowing _UIContextMenuView +
                    // UICollectionView. Retarget through _UIContextMenuPlatterTransitionView
                    // so the real menu list & collection view receive touches and gestures.
                    if (className && (std::strstr(className, "MagicMorph") ||
                            std::strstr(className, "_UIMorphAnimation"))) {
                        void *wsubs = callObject(activeWindow, "subviews");
                        const auto wsc = wsubs ? callCount(wsubs, "count") : 0;
                        struct CGPoint2D { double x, y; };
                        using ConvertPtFn = CGPoint2D (*)(void *, void *, double, double, void *);
                        for (unsigned long wi = wsc; wi > 0; --wi) {
                            void *sv = callObjects(wsubs, "objectAtIndexedSubscript:",
                                reinterpret_cast<void *>(wi - 1));
                            if (!sv || callCount(sv, "isHidden")) continue;
                            const char *svCls = getClassName(getObjectClass(sv));
                            if (!svCls || !std::strstr(svCls, "_UIContextMenuContainerView")) continue;
                            auto findListView = [&](auto &self, void *v, int depth) -> void * {
                                if (!v || depth > 5 || callCount(v, "isHidden")) return nullptr;
                                const char *vc = getClassName(getObjectClass(v));
                                if (vc && (std::strstr(vc, "_UIContextMenuListView") || std::strstr(vc, "UICollectionView"))) {
                                    return v;
                                }
                                void *ss = callObject(v, "subviews");
                                const auto sc = ss ? callCount(ss, "count") : 0;
                                for (unsigned long k = sc; k > 0; --k) {
                                    void *sub = callObjects(ss, "objectAtIndexedSubscript:", reinterpret_cast<void *>(k - 1));
                                    if (!sub) continue;
                                    const char *scCls = getClassName(getObjectClass(sub));
                                    if (scCls && std::strstr(scCls, "_UIReparentingView")) continue;
                                    if (void *found = self(self, sub, depth + 1)) return found;
                                }
                                return nullptr;
                            };
                            void *listView = findListView(findListView, sv, 0);
                            void *realHit = nullptr;
                            if (listView) {
                                void *convImp = lookup(listView, "convertPoint:fromView:");
                                void *hitImp = lookup(listView, "hitTest:withEvent:");
                                if (convImp && hitImp) {
                                    auto localPt = reinterpret_cast<ConvertPtFn>(convImp)(
                                        listView, selector("convertPoint:fromView:"), touchX, touchY, activeWindow);
                                    realHit = reinterpret_cast<HitTestFn>(hitImp)(
                                        listView, selector("hitTest:withEvent:"), localPt.x, localPt.y, event);
                                }
                                if (!realHit) realHit = listView;
                            }
                            if (realHit) {
                                targetView = realHit;
                                container = realHit;
                                callObjects(touch, "setView:", realHit);
                                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                                    "Retargeted MagicMorphView touch to %{public}s (%{public}p)",
                                    getClassName(getObjectClass(realHit)), realHit);
                            }
                            break;
                        }
                    }
                    callObjects(touch, "_setResponder:", container);
                    callObjects(event, "_addGestureRecognizersFromContainer:toTouch:", container, touch);
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                    "Native hit-test: responder=%{public}p class=%{public}s view=%{public}p gestures=%{public}lu",
                    container, container ? getClassName(getObjectClass(container)) : "nil",
                    targetView, callCount(callObject(touch, "gestureRecognizers"), "count"));
#ifdef HM_INPUT_DIAGNOSTICS
                auto auditContainer = [&](void *object) {
                    if (!object) return;
                    auto *parent = callObject(object, "_parentGestureRecognizerContainer");
                    auto *acting = callObject(object, "_actingParentGestureRecognizerContainer");
                    auto *proxy = callObject(object, "_proxyView");
                    auto *children = callObject(object, "_childGestureRecognizerContainers");
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                        "Container object=%{public}p class=%{public}s parent=%{public}p acting=%{public}p proxy=%{public}p children=%{public}lu gestures=%{public}lu window=%{public}p eventWindow=%{public}p",
                        object, getClassName(getObjectClass(object)), parent, acting, proxy,
                        callCount(children, "count"), callCount(callObject(object, "gestureRecognizers"), "count"),
                        callObject(object, "window"), callObject(object, "_eventReceivingWindow"));
                    auto *subviews = callObject(object, "subviews");
                    const auto subviewCount = callCount(subviews, "count");
                    for (unsigned long i = 0; i < subviewCount && i < 8; ++i) {
                        auto *subview = callObjects(subviews, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "Container subview index=%{public}lu object=%{public}p class=%{public}s window=%{public}p parent=%{public}p gestures=%{public}lu",
                            i, subview, getClassName(getObjectClass(subview)), callObject(subview, "window"),
                            callObject(subview, "_parentGestureRecognizerContainer"),
                            callCount(callObject(subview, "gestureRecognizers"), "count"));
                    }
                    if (lookup(object, "frame") && lookup(object, "bounds") && lookup(object, "pointInside:withEvent:")) {
                        struct Point { double x, y; };
                        struct Rect { double x, y, width, height; };
                        using RectFn = Rect (*)(void *, void *);
                        using InsideFn = bool (*)(void *, void *, Point, void *);
                        const auto rect = reinterpret_cast<RectFn>(lookup(object, "frame"))(object, selector("frame"));
                        const auto bounds = reinterpret_cast<RectFn>(lookup(object, "bounds"))(object, selector("bounds"));
                        const auto inside = reinterpret_cast<InsideFn>(lookup(object, "pointInside:withEvent:"))(
                            object, selector("pointInside:withEvent:"), Point {touchX, touchY}, event);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "Container geometry frame=(%{public}f,%{public}f,%{public}f,%{public}f) bounds=(%{public}f,%{public}f,%{public}f,%{public}f) insideWindowPoint=%{public}d",
                            rect.x, rect.y, rect.width, rect.height, bounds.x, bounds.y, bounds.width, bounds.height, int(inside));
                        auto *controller = callObject(object, "_viewControllerForAncestor");
                        using HitTest = void *(*)(void *, void *, double, double, void *);
                        auto *ordinary = hitTestImp
                            ? reinterpret_cast<HitTest>(hitTestImp)(object, selector("hitTest:withEvent:"), touchX, touchY, event)
                            : nullptr;
                        auto *proxyWindow = callObject(object, "_eventReceivingWindow");
                        using WindowHitTest = void *(*)(void *, void *, double, double, void *, void *);
                        auto *windowHit = lookup(object, "_hitTest:withEvent:windowServerHitTestWindow:")
                            ? reinterpret_cast<WindowHitTest>(lookup(object, "_hitTest:withEvent:windowServerHitTestWindow:"))(
                                object, selector("_hitTest:withEvent:windowServerHitTestWindow:"),
                                touchX, touchY, event, proxyWindow)
                            : nullptr;
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "Container window hit=%{public}p class=%{public}s eventWindow=%{public}p",
                            windowHit, windowHit ? getClassName(getObjectClass(windowHit)) : "nil", proxyWindow);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "Container native hit=%{public}p class=%{public}s controller=%{public}p class=%{public}s clips=%{public}lu",
                            ordinary, ordinary ? getClassName(getObjectClass(ordinary)) : "nil",
                            controller, controller ? getClassName(getObjectClass(controller)) : "nil",
                            callCount(object, "clipsToBounds"));
                    }
                };
                auditContainer(container);
#endif
#ifdef HM_INPUT_DIAGNOSTICS
                auto *ancestor = container;
                for (unsigned index = 0; ancestor && index < 6; ++index) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                        "Gesture container level=%{public}u object=%{public}p class=%{public}s",
                        index, ancestor, getClassName(getObjectClass(ancestor)));
                    if (lookup(ancestor, "isUserInteractionEnabled")) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                            "Gesture view state interactive=%{public}lu hidden=%{public}lu alpha=%{public}.3f window=%{public}p",
                            callCount(ancestor, "isUserInteractionEnabled"), callCount(ancestor, "isHidden"),
                            [&] { using Float = double (*)(void *, void *);
                                const auto method = lookup(ancestor, "alpha");
                                return method ? reinterpret_cast<Float>(method)(ancestor, selector("alpha")) : 0.0; }(),
                            callObject(ancestor, "window"));
                    }
                    ancestor = callObject(ancestor, "superview");
                }
#endif
            }
            // Set all sibling active touches to UITouchPhaseStationary (2) and
            // include every active touch in UITouchesEvent so UIKit delivers
            // accurate multi-touch sets and event.allTouches.
            void *addTouchImp = lookup(event, "_addTouch:forDelayedDelivery:");
            for (size_t i = 0; i < GuestSessionState::kMaxActiveTouches; ++i) {
                if (!session.activeTouches[i].active || !session.activeTouches[i].touch) continue;
                void *t = session.activeTouches[i].touch;
                if (static_cast<int>(i) != slotIndex) {
                    if (void *sp = lookup(t, "setPhase:")) {
                        reinterpret_cast<SetPhaseFn>(sp)(t, selector("setPhase:"), 2LL);
                    }
                    if (void *sts = lookup(t, "setTimestamp:")) {
                        reinterpret_cast<SetTsFn>(sts)(t, selector("setTimestamp:"), touchTime);
                    }
                }
                if (addTouchImp) {
                    reinterpret_cast<AddTouchFn>(addTouchImp)(event, selector("_addTouch:forDelayedDelivery:"), t, false);
                } else {
                    callObjects(event, "_addTouch:", t);
                }
            }

            if (phase != 1) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                    "Touch source time: phase=%{public}lld id=%{public}d slot=%{public}d ns=%{public}llu responder=%{public}p",
                    phase, pointerId, slotIndex, (unsigned long long)timestampNs, callObject(touch, "_responder"));
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                    "Delivering touch type=%{public}d id=%{public}d phase=%{public}lld pt=(%{public}f,%{public}f) to view=%{public}s (%{public}p)",
                    type, pointerId, phase, touchX, touchY, targetView ? getClassName(getObjectClass(targetView)) : "null", targetView);
            }
            const bool hostText = targetView && lookup(targetView, "insertText:") &&
                lookup(targetView, "deleteBackward") && lookup(targetView, "setText:") &&
                callCount(targetView, "canBecomeFirstResponder");
            if (phase == 0 && !hostText && CurrentSession().guestTextTarget) {
                void *previous = CurrentSession().guestTextTarget;
                CurrentSession().guestTextTarget = nullptr;
                {
                    std::lock_guard<std::mutex> textLock(CurrentSession().guestTextMutex);
                    CurrentSession().guestTextEvents.clear();
                    CurrentSession().guestTextFocused.store(false, std::memory_order_release);
                }
                EndHostTextEditing(CurrentSession(), *this, previous);
            }
            if (hostText) {
                HandleHostTextTouch(CurrentSession(), *this, window, targetView, phase, touchX, touchY, timestampNs);
            }
            if (phase == 3 && targetView) {
                const char *name = getClassName(getObjectClass(targetView));
                if (name && std::strstr(name, "Text"))
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosInput",
                        "before dispatch class=%{public}s insert=%{public}d delete=%{public}d setText=%{public}d canFocus=%{public}lu focused=%{public}lu",
                        name, int(lookup(targetView, "insertText:") != nullptr),
                        int(lookup(targetView, "deleteBackward") != nullptr), int(lookup(targetView, "setText:") != nullptr),
                        callCount(targetView, "canBecomeFirstResponder"), callCount(targetView, "isFirstResponder"));
            }

#ifdef HM_INPUT_DIAGNOSTICS
            const auto auditGestures = [&](const char *stage, uint64_t sourceNs) {
                timespec now {};
                const uint64_t dispatchNs = clock_gettime(CLOCK_MONOTONIC, &now) == 0
                    ? uint64_t(now.tv_sec) * 1000000000ULL + now.tv_nsec : 0;
                auto *recognizers = callObject(touch, "gestureRecognizers");
                const auto count = callCount(recognizers, "count");
                for (unsigned long i = 0; i < count && i < 8; ++i) {
                    auto *recognizer = callObjects(recognizers, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                    if (!recognizer) continue;
                    auto *events = callObject(recognizer, "_activeEvents");
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                        "stage=%{public}s touch=%{public}p ns=%{public}llu phase=%{public}lld class=%{public}s recognizer=%{public}p state=%{public}lu touches=%{public}lu events=%{public}lu dispatchNs=%{public}llu",
                        stage, touch, (unsigned long long)sourceNs, phase,
                        getClassName(getObjectClass(recognizer)), recognizer, callCount(recognizer, "state"),
                        callCount(recognizer, "numberOfTouches"), callCount(events, "count"), (unsigned long long)dispatchNs);
                    if (!std::strcmp(getClassName(getObjectClass(recognizer)), "SwiftUI.UIKitGestureRecognizer")) {
                        auto *gestureView = callObject(recognizer, "view");
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "SwiftUI recognizer enabled=%{public}lu view=%{public}p delegate=%{public}p targetView=%{public}p touchView=%{public}p",
                            callCount(recognizer, "isEnabled"), gestureView, callObject(recognizer, "delegate"),
                            targetView, callObject(touch, "view"));
                    }
#ifdef HM_CA_HOLD_EVENT_PROBE
                    auto *longPress = getClass("UILongPressGestureRecognizer");
                    if (!dlsym || !longPress || !callObjects(recognizer, "isKindOfClass:", longPress)) continue;
                    auto *global = reinterpret_cast<void *>(intptr_t(-2));
                    const auto find = reinterpret_cast<void *(*)(void *, const char *)>(dlsym(global, "class_getInstanceVariable"));
                    const auto read = reinterpret_cast<void *(*)(void *, void *)>(dlsym(global, "object_getIvar"));
                    auto *delayed = getClass("UIDelayedAction");
                    auto *actionIvar = find ? find(longPress, "_enoughTimeElapsed") : nullptr;
                    auto *timerIvar = find && delayed ? find(delayed, "m_timer") : nullptr;
                    auto *action = read && actionIvar ? read(recognizer, actionIvar) : nullptr;
                    auto *timer = action && timerIvar ? read(action, timerIvar) : nullptr;
                    auto *date = callObject(timer, "fireDate");
                    const auto until = reinterpret_cast<double (*)(void *, void *)>(lookup(date, "timeIntervalSinceNow"));
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                        "hold timer stage=%{public}s phase=%{public}lld action=%{public}p timer=%{public}p valid=%{public}lu remaining=%{public}.6f",
                        stage, phase, action, timer, callCount(timer, "isValid"),
                        until ? until(date, selector("timeIntervalSinceNow")) : 0.0);
                    if (timer && cfRelease) {
                        const auto current = reinterpret_cast<void *(*)()>(dlsym(global, "CFRunLoopGetCurrent"));
                        const auto modes = reinterpret_cast<void *(*)(void *)>(dlsym(global, "CFRunLoopCopyAllModes"));
                        const auto currentMode = reinterpret_cast<void *(*)(void *)>(dlsym(global, "CFRunLoopCopyCurrentMode"));
                        const auto contains = reinterpret_cast<bool (*)(void *, void *, void *)>(dlsym(global, "CFRunLoopContainsTimer"));
                        const auto nextFire = reinterpret_cast<double (*)(void *, void *)>(dlsym(global, "CFRunLoopGetNextTimerFireDate"));
                        const auto absolute = reinterpret_cast<double (*)()>(dlsym(global, "CFAbsoluteTimeGetCurrent"));
                        const auto equal = reinterpret_cast<bool (*)(void *, void *)>(dlsym(global, "CFEqual"));
                        if (!current || !modes || !currentMode || !contains || !equal) continue;
                        auto *loop = current();
                        auto *active = currentMode(loop);
                        auto *registered = modes(loop);
                        const auto modeCount = callCount(registered, "count");
                        for (unsigned long j = 0; j < modeCount && j < 16; ++j) {
                            auto *mode = callObjects(registered, "objectAtIndex:", reinterpret_cast<void *>(j));
                            if (!mode) continue;
                            const bool isCurrent = active && equal(active, mode);
                            const bool hasTimer = contains(loop, timer, mode);
                            if (isCurrent || hasTimer) OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                                "hold mode stage=%{public}s phase=%{public}lld timer=%{public}p mode=%{public}s current=%{public}d contains=%{public}d nextDelta=%{public}.6f",
                                stage, phase, timer, static_cast<const char *>(callObject(mode, "UTF8String")), int(isCurrent), int(hasTimer),
                                nextFire && absolute ? nextFire(loop, mode) - absolute() : 0.0);
                        }
                        if (registered) cfRelease(registered);
                        if (active) cfRelease(active);
                    }
#endif
                }
            };
            if (phase != 1) auditGestures("before", timestampNs);
            if (!hostText) callObjects(application, "sendEvent:", event);
            if (phase != 1) auditGestures("after", timestampNs);
#else
            timespec sendStart {}, sendEnd {};
            const bool measureSend = (phase == 0 || phase == 3) && clock_gettime(CLOCK_MONOTONIC, &sendStart) == 0;
            if (!hostText) callObjects(application, "sendEvent:", event);
            if (measureSend && clock_gettime(CLOCK_MONOTONIC, &sendEnd) == 0) {
                const double sendMs = (double(sendEnd.tv_sec - sendStart.tv_sec) * 1e3) +
                    (double(sendEnd.tv_nsec - sendStart.tv_nsec) * 1e-6);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch",
                    "sendEvent finished phase=%{public}lld elapsedMs=%{public}.2f", phase, sendMs);
            }
#endif
            if (phase == 3 && targetView) {
                const char *targetName = getClassName(getObjectClass(targetView));
                if (targetName && std::strstr(targetName, "Text"))
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosInput",
                        "text target class=%{public}s insert=%{public}d delete=%{public}d canFocus=%{public}lu focused=%{public}lu",
                        targetName, int(lookup(targetView, "insertText:") != nullptr),
                        int(lookup(targetView, "deleteBackward") != nullptr),
                        callCount(targetView, "canBecomeFirstResponder"), callCount(targetView, "isFirstResponder"));
            }
            // UIApplication owns window, responder and gesture delivery.
            // Replaying the same touch through each of those layers creates
            // duplicate began sequences and corrupts recognizer touch counts.

        }

        if (handEvent && cfRelease) {
            cfRelease(handEvent);
        }

        if (phase == 1) {
            CurrentSession().sceneNeedsFrame.store(true, std::memory_order_release);
            hm_frame_schedule_arm_touch(CurrentSession().frameSchedule);
        } else if (phase == 3 || phase == 4) {
            if (slotIndex >= 0 && slotIndex < static_cast<int>(GuestSessionState::kMaxActiveTouches)) {
                session.activeTouches[slotIndex] = {};
            }
            syncPersistentTouch();
            // Control callbacks that mutate SwiftUI state run here; ask the
            // hosting view to lay out once the touch has fully ended.
            CurrentSession().guestTapCompleted.store(true, std::memory_order_release);
            // Paint the transition: every UIKit update for the next 60
            // cycles renders a frame. Setting the countdown HERE covers
            // both delivery paths (inline sendEvent and the phase-2
            // pending-input dispatch) — run1 showed the phase-2 path never
            // runs when the inline path wins the race, so paints starved.
            hm_frame_schedule_arm_touch(CurrentSession().frameSchedule);
        }

        activeProbe = prevProbe;
        if (CurrentSession().sceneEventSourceReady.load(std::memory_order_acquire)) {
            // Drain consecutive queued TouchMove events, Move->Up/Cancel releases,
            // and concurrent multi-touch pointer events in chronological order so
            // finger lifts and multi-touch controls never lag frames behind.
            {
                GuestTouchEvent pending {};
                if (!hm_touch_queue_front(session.guestTouchQueue, &pending)) break;
                if (phase == 1 && pending.type == 2) {
                    if (++movesDeliveredThisTurn < 8) continue;
                    break;
                }
                if (phase == 1 && (pending.type == 1 || pending.type == 3)) {
                    if (++eventsDeliveredThisTurn < 12) continue;
                    break;
                }
                if (pending.pointerId != pointerId && ++eventsDeliveredThisTurn < 12) {
                    continue;
                }
                if (phase != 0 || pending.type != 1 || pending.pointerId != pointerId ||
                    pending.timestampNs < timestampNs ||
                    pending.timestampNs - timestampNs > 160000000ULL) break;
            }
            if (dlsym && cfRelease && session.sceneEventDispatching) {
                auto *global = reinterpret_cast<void *>(intptr_t(-2));
                const auto findIvar = reinterpret_cast<void *(*)(void *, const char *)>(dlsym(global, "class_getInstanceVariable"));
                const auto getIvar = reinterpret_cast<void *(*)(void *, void *)>(dlsym(global, "object_getIvar"));
                const auto currentLoop = reinterpret_cast<void *(*)()>(dlsym(global, "CFRunLoopGetCurrent"));
                const auto addTimer = reinterpret_cast<void (*)(void *, void *, void *)>(dlsym(global, "CFRunLoopAddTimer"));
                const auto removeTimer = reinterpret_cast<void (*)(void *, void *, void *)>(dlsym(global, "CFRunLoopRemoveTimer"));
                const auto runMode = reinterpret_cast<int (*)(void *, double, bool)>(dlsym(global, "CFRunLoopRunInMode"));
                auto *longPress = getClass("UILongPressGestureRecognizer");
                auto *heldAction = getClass("UIDelayedAction");
                auto *actionIvar = findIvar && longPress ? findIvar(longPress, "_enoughTimeElapsed") : nullptr;
                auto *timerIvar = findIvar && heldAction ? findIvar(heldAction, "m_timer") : nullptr;
                if (getIvar && actionIvar && timerIvar && currentLoop && addTimer && removeTimer && runMode) {
                    using IsKindOfClass = bool (*)(void *, void *, void *);
                    using DoubleGetter = double (*)(void *, void *);
                    auto *recognizers = callObject(touch, "gestureRecognizers");
                    const auto count = callCount(recognizers, "count");
                    for (unsigned long i = 0; i < count && i < 32; ++i) {
                        auto *recognizer = callObjects(recognizers, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                        if (!recognizer) continue;
                        const auto isKind = reinterpret_cast<IsKindOfClass>(lookup(recognizer, "isKindOfClass:"));
                        if (!isKind || !isKind(recognizer, selector("isKindOfClass:"), longPress)) continue;
                        auto *action = getIvar(recognizer, actionIvar);
                        auto *timer = action ? getIvar(action, timerIvar) : nullptr;
                        if (!timer || !callCount(timer, "isValid")) continue;
                        auto *fireDate = callObject(timer, "fireDate");
                        const auto untilFn = fireDate ? reinterpret_cast<DoubleGetter>(lookup(fireDate, "timeIntervalSinceNow")) : nullptr;
                        const double remainingSec = untilFn ? untilFn(fireDate, selector("timeIntervalSinceNow")) : 0.0;
                        const char *recClass = getClassName(getObjectClass(recognizer));
                        // Short taps only need zero/short-delay press recognizers (e.g. UISwitch /
                        // SwiftUI button press) to arm before Ended. Never block waiting for a
                        // 0.5s long-press recognizer (e.g. UICollectionView / UIContextMenu).
                        if (remainingSec > 0.05) {
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                                "Skipped long isolated touch timer class=%{public}s remainingSec=%{public}.3f",
                                recClass ? recClass : "?", remainingSec);
                            continue;
                        }
                        auto *mode = callObjects(getClass("NSString"), "stringWithUTF8String:",
                            const_cast<char *>("org.harmonios.touch-timer"));
                        auto *loop = currentLoop();
                        if (!mode || !loop) continue;
                        timespec timerStart {}, timerEnd {};
                        clock_gettime(CLOCK_MONOTONIC, &timerStart);
                        callObject(timer, "retain");
                        addTimer(loop, timer, mode);
                        const double waitSec = remainingSec > 0.0 ? (remainingSec + 0.002) : 0.0;
                        const int result = runMode(mode, waitSec, true);
                        removeTimer(loop, timer, mode);
                        callObject(timer, "release");
                        clock_gettime(CLOCK_MONOTONIC, &timerEnd);
                        const double elapsedMs = (double(timerEnd.tv_sec - timerStart.tv_sec) * 1e3) +
                            (double(timerEnd.tv_nsec - timerStart.tv_nsec) * 1e-6);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                            "Isolated touch timer class=%{public}s remainingSec=%{public}.3f elapsedMs=%{public}.2f returned %{public}d state=%{public}lu",
                            recClass ? recClass : "?", remainingSec, elapsedMs, result, callCount(recognizer, "state"));
                    }
                }
                using Update = void (*)(void *);
                const auto update = reinterpret_cast<Update>(GuestObjcRuntimeSymbol("UIGestureEnvironment.update"));
                auto *environment = callObject(application, "_gestureEnvironment");
                if (update && environment) {
                    timespec updStart {}, updEnd {};
                    clock_gettime(CLOCK_MONOTONIC, &updStart);
                    update(environment);
                    clock_gettime(CLOCK_MONOTONIC, &updEnd);
                    const double updMs = (double(updEnd.tv_sec - updStart.tv_sec) * 1e3) +
                        (double(updEnd.tv_nsec - updStart.tv_nsec) * 1e-6);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGesture",
                        "UIGestureEnvironment.update elapsedMs=%{public}.2f", updMs);
                }
            }

        }
    }
}

static void *CreateSystemFontFromDisk(const char *path, double size) {
    using Dlsym = void *(*)(void *, const char *);
    const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
    if (!dlsym) return nullptr;

    using CFURLCreate = void *(*)(void *, void *, int, bool);
    using CFStringCreate = void *(*)(void *, const char *, uint32_t);
    using CGDataProviderCreateWithURL = void *(*)(void *);
    using CGFontCreateWithDataProvider = void *(*)(void *);
    using CTFontCreateWithGraphicsFontFn = void *(*)(void *, double, void *, void *);
    using CFReleaseFn = void (*)(const void *);

    const auto cfStringCreate = reinterpret_cast<CFStringCreate>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CFStringCreateWithCString"));
    const auto cfUrlCreate = reinterpret_cast<CFURLCreate>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CFURLCreateWithFileSystemPath"));
    const auto cgDataCreate = reinterpret_cast<CGDataProviderCreateWithURL>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGDataProviderCreateWithURL"));
    const auto cgFontCreate = reinterpret_cast<CGFontCreateWithDataProvider>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGFontCreateWithDataProvider"));
    const auto ctFontCreate = reinterpret_cast<CTFontCreateWithGraphicsFontFn>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CTFontCreateWithGraphicsFont"));
    const auto cfRelease = reinterpret_cast<CFReleaseFn>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CFRelease"));

    if (!cfStringCreate || !cfUrlCreate || !cgDataCreate || !cgFontCreate || !ctFontCreate) return nullptr;

    void *str = cfStringCreate(nullptr, path, 0x08000100);
    if (!str) return nullptr;
    void *url = cfUrlCreate(nullptr, str, 0, false);
    if (cfRelease) cfRelease(str);
    if (!url) return nullptr;

    void *prov = cgDataCreate(url);
    if (cfRelease) cfRelease(url);
    if (!prov) return nullptr;

    void *gf = cgFontCreate(prov);
    if (cfRelease) cfRelease(prov);
    if (!gf) return nullptr;

    void *ctf = ctFontCreate(gf, size, nullptr, nullptr);
    if (cfRelease) cfRelease(gf);
    return ctf;
}


static void *Hooked_systemFontOfSize(void *self, void *_cmd, double size) {
    GuestX18Guard x18Guard;
    using Dlsym = void *(*)(void *, const char *);
    using CTFontCreateUIFontFn = void *(*)(uint32_t, double, void *);
    using CFStringCreate = void *(*)(void *, const char *, uint32_t);
    using CFReleaseFn = void (*)(const void *);
    struct FontSymbolCache {
        uint64_t base = 0;
        CTFontCreateUIFontFn ctFontCreateUI = nullptr;
        CFStringCreate cfStringCreate = nullptr;
        CFReleaseFn cfRelease = nullptr;
    };
    static thread_local FontSymbolCache fontCache;
    const uint64_t base = CurrentSession().g_guestBegin;
    if (fontCache.base != base || !fontCache.ctFontCreateUI) {
        const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
        fontCache = {};
        fontCache.base = base;
        if (dlsym) {
            auto *global = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
            fontCache.ctFontCreateUI = reinterpret_cast<CTFontCreateUIFontFn>(dlsym(global, "CTFontCreateUIFontForLanguage"));
            fontCache.cfStringCreate = reinterpret_cast<CFStringCreate>(dlsym(global, "CFStringCreateWithCString"));
            fontCache.cfRelease = reinterpret_cast<CFReleaseFn>(dlsym(global, "CFRelease"));
        }
    }
    const auto ctFontCreateUI = fontCache.ctFontCreateUI;
    const auto cfStringCreate = fontCache.cfStringCreate;
    const auto cfRelease = fontCache.cfRelease;

    if (ctFontCreateUI && cfStringCreate) {
        void *zhStr = cfStringCreate(nullptr, "zh-Hans", 0x08000100);
        // CTFont.h: User is 0; System is 2. Requesting User can select
        // LastResort on a guest without a configured user font preference.
        constexpr uint32_t kCTFontUIFontSystem = 2;
        void *font = ctFontCreateUI(kCTFontUIFontSystem, size, zhStr);
        if (zhStr && cfRelease) cfRelease(zhStr);
        if (font) return font;
    }
    if (CurrentSession().g_orig_systemFontOfSize) return CurrentSession().g_orig_systemFontOfSize(self, _cmd, size);
    return nullptr;
}


static void *Hooked_preferredLanguages(void *self, void *_cmd) {
    GuestX18Guard x18Guard;
    void *arrClass = GuestSceneCalls().getClass("NSArray");
    void *strClass = GuestSceneCalls().getClass("NSString");
    if (arrClass && strClass) {
        void *zh = GuestSceneCalls().callObjects(strClass, "stringWithUTF8String:", const_cast<char *>("zh-Hans"));
        void *en = GuestSceneCalls().callObjects(strClass, "stringWithUTF8String:", const_cast<char *>("en"));
        // The ELF bridge passes fixed arguments in registers. Darwin ARM64
        // variadic arguments use the stack, so arrayWithObjects: would read
        // unrelated caller data as objects after its first argument.
        void *languages[] = {zh, en};
        if (zh && en) return GuestSceneCalls().callObjects(arrClass,
            "arrayWithObjects:count:", languages, reinterpret_cast<void *>(2));
    }
    if (CurrentSession().g_orig_preferredLanguages) return CurrentSession().g_orig_preferredLanguages(self, _cmd);
    return nullptr;
}

static void *Hooked_preferredLanguagesForCurrentUser(void *self, void *_cmd, bool flag) {
    return Hooked_preferredLanguages(self, _cmd);
}

static bool IsLastResortGuestFont(void *font) {
    if (!font) return false;
    GuestSceneCalls calls;
    std::string fontName;
    if (void *nameObj = calls.callObject(font, "fontName")) {
        if (const auto *utf8 = reinterpret_cast<const char *>(calls.callObject(nameObj, "UTF8String"))) {
            fontName = utf8;
            if (std::strstr(utf8, "LastResort")) return true;
        }
    }
    if (void *famObj = calls.callObject(font, "familyName")) {
        if (const auto *utf8 = reinterpret_cast<const char *>(calls.callObject(famObj, "UTF8String"))) {
            if (std::strstr(utf8, "LastResort")) return true;
        }
    }
    // Minimal sysroots omit optional fonts like Menlo.ttc / Courier.ttc while
    // CoreText metadata still knows their descriptor names. Check the underlying
    // CGFont's PostScript name (which resolves to ".LastResort" when the font
    // file is absent) and verify named glyph "A" exists for non-icon/emoji fonts.
    if (fontName.find("Emoji") == std::string::npos &&
        fontName.find("Symbol") == std::string::npos &&
        fontName.find("Icon") == std::string::npos &&
        fontName.find("Dingbat") == std::string::npos) {
        using Dlsym = void *(*)(void *, const char *);
        using CopyGraphicsFontFn = void *(*)(void *, void **);
        using CGFontCopyPSNameFn = void *(*)(void *);
        using GetGlyphWithNameFn = uint16_t (*)(void *, void *);
        using CFStringCreateFn = void *(*)(void *, const char *, uint32_t);
        using CFReleaseFn = void (*)(const void *);
        struct CheckSyms {
            uint64_t base = 0;
            CopyGraphicsFontFn copyCg = nullptr;
            CGFontCopyPSNameFn cgPsName = nullptr;
            GetGlyphWithNameFn glyphWithName = nullptr;
            CFStringCreateFn cfStr = nullptr;
            CFReleaseFn cfRelease = nullptr;
            void *strA = nullptr;
        };
        static thread_local CheckSyms syms;
        const uint64_t base = CurrentSession().g_guestBegin;
        if (syms.base != base) {
            syms = {};
            syms.base = base;
            const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
            if (dlsym) {
                auto *global = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
                syms.copyCg = reinterpret_cast<CopyGraphicsFontFn>(dlsym(global, "CTFontCopyGraphicsFont"));
                syms.cgPsName = reinterpret_cast<CGFontCopyPSNameFn>(dlsym(global, "CGFontCopyPostScriptName"));
                syms.glyphWithName = reinterpret_cast<GetGlyphWithNameFn>(dlsym(global, "CTFontGetGlyphWithName"));
                syms.cfStr = reinterpret_cast<CFStringCreateFn>(dlsym(global, "CFStringCreateWithCString"));
                syms.cfRelease = reinterpret_cast<CFReleaseFn>(dlsym(global, "CFRelease"));
                if (syms.cfStr) {
                    SyncCurrentGuestX18();
                    syms.strA = syms.cfStr(nullptr, "A", 0x08000100);
                }
            }
        }
        if (syms.copyCg && syms.cgPsName) {
            SyncCurrentGuestX18();
            if (void *cg = syms.copyCg(font, nullptr)) {
                SyncCurrentGuestX18();
                void *psObj = syms.cgPsName(cg);
                bool isLastResort = false;
                if (psObj) {
                    if (const auto *psUtf8 = reinterpret_cast<const char *>(calls.callObject(psObj, "UTF8String"))) {
                        if (std::strstr(psUtf8, "LastResort")) isLastResort = true;
                    }
                    if (syms.cfRelease) { SyncCurrentGuestX18(); syms.cfRelease(psObj); }
                }
                if (syms.cfRelease) { SyncCurrentGuestX18(); syms.cfRelease(cg); }
                if (isLastResort) return true;
            }
        }
        if (syms.glyphWithName && syms.strA) {
            SyncCurrentGuestX18();
            if (syms.glyphWithName(font, syms.strA) == 0) {
                return true;
            }
        }
    }
    return false;
}

static double GuestFontPointSize(void *font, double fallback) {
    if (fallback > 0.0) return fallback;
    if (!font) return 14.0;
    GuestSceneCalls calls;
    if (void *imp = calls.lookup(font, "pointSize")) {
        void *sel = calls.selector("pointSize");
        SyncCurrentGuestX18();
        const double pt = reinterpret_cast<double (*)(void *, void *)>(imp)(font, sel);
        if (pt > 0.0) return pt;
    }
    return 14.0;
}

static void *Hooked_systemFontOfSizeWeight(void *self, void *_cmd, double size, double weight) {
    GuestX18Guard x18Guard;
    void *font = nullptr;
    if (CurrentSession().g_orig_systemFontOfSizeWeight) {
        SyncCurrentGuestX18();
        font = CurrentSession().g_orig_systemFontOfSizeWeight(self, _cmd, size, weight);
    }
    if (font && !IsLastResortGuestFont(font)) return font;
    return Hooked_systemFontOfSize(self, _cmd, size);
}

static void *Hooked_fontWithNameSize(void *self, void *_cmd, void *nameObj, double size) {
    GuestX18Guard x18Guard;
    void *font = nullptr;
    if (CurrentSession().g_orig_fontWithNameSize) {
        SyncCurrentGuestX18();
        font = CurrentSession().g_orig_fontWithNameSize(self, _cmd, nameObj, size);
    }
    if (font && !IsLastResortGuestFont(font)) return font;
    if (!font && nameObj) {
        GuestSceneCalls calls;
        const auto *utf8 = reinterpret_cast<const char *>(calls.callObject(nameObj, "UTF8String"));
        if (!utf8 || (!std::strstr(utf8, "Courier") && !std::strstr(utf8, "Menlo") &&
                      !std::strstr(utf8, "Mono") && !std::strstr(utf8, "Helvetica") &&
                      !std::strstr(utf8, "Arial") && !std::strstr(utf8, "Times"))) {
            return nullptr;
        }
    }
    return Hooked_systemFontOfSize(self, _cmd, GuestFontPointSize(font, size));
}

static void *Hooked_fontWithDescriptorSize(void *self, void *_cmd, void *descriptor, double size) {
    GuestX18Guard x18Guard;
    void *font = nullptr;
    if (CurrentSession().g_orig_fontWithDescriptorSize) {
        SyncCurrentGuestX18();
        font = CurrentSession().g_orig_fontWithDescriptorSize(self, _cmd, descriptor, size);
    }
    if (font && IsLastResortGuestFont(font)) {
        return Hooked_systemFontOfSize(self, _cmd, GuestFontPointSize(font, size));
    }
    return font;
}

static void *Hooked_monospacedSystemFontOfSizeWeight(void *self, void *_cmd, double size, double weight) {
    GuestX18Guard x18Guard;
    void *font = nullptr;
    if (CurrentSession().g_orig_monospacedSystemFontOfSizeWeight) {
        SyncCurrentGuestX18();
        font = CurrentSession().g_orig_monospacedSystemFontOfSizeWeight(self, _cmd, size, weight);
    }
    if (!font || IsLastResortGuestFont(font)) {
        return Hooked_systemFontOfSize(self, _cmd, size > 0.0 ? size : 14.0);
    }
    return font;
}

void GuestSceneCalls::EnsureFontsInitialized(uint64_t base) {
    (void)base;
    if (CurrentSession().fontsRegistered) return;
    CurrentSession().fontsRegistered = true;

    // Swizzle [UIFont systemFontOfSize:] and [UIFont systemFontOfSize:weight:]
    // to invoke CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, size, "zh-Hans")
    // which automatically binds the complete CascadeList including PingFangSC!
    using ClassGetInstanceMethod = void *(*)(void *, void *);
    using MethodSetImp = void *(*)(void *, void *);
    using MethodGetImp = void *(*)(void *);
    const auto classGetInstanceMethod = reinterpret_cast<ClassGetInstanceMethod>(GuestObjcRuntimeSymbol("_class_getInstanceMethod"));
    const auto methodSetImp = reinterpret_cast<MethodSetImp>(GuestObjcRuntimeSymbol("_method_setImplementation"));
    const auto methodGetImp = reinterpret_cast<MethodGetImp>(GuestObjcRuntimeSymbol("_method_getImplementation"));

    void *uiFontClass = getClass("UIFont");
    void *uiFontMetaClass = uiFontClass ? getObjectClass(uiFontClass) : nullptr;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Swizzling check: uiFontMetaClass=%{public}p classGetInstanceMethod=%{public}p methodSetImp=%{public}p",
        uiFontMetaClass, classGetInstanceMethod, methodSetImp);
    if (uiFontMetaClass && classGetInstanceMethod && methodSetImp && methodGetImp) {
        void *m1 = classGetInstanceMethod(uiFontMetaClass, selector("systemFontOfSize:"));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "class_getInstanceMethod(UIFontMeta, systemFontOfSize:) -> %{public}p", m1);
        if (m1) {
            CurrentSession().g_orig_systemFontOfSize = reinterpret_cast<void *(*)(void *, void *, double)>(
                methodSetImp(m1, reinterpret_cast<void *>(&Hooked_systemFontOfSize)));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Swizzled [UIFont systemFontOfSize:] -> Hooked_systemFontOfSize (orig=%{public}p)", CurrentSession().g_orig_systemFontOfSize);
        }
        void *m2 = classGetInstanceMethod(uiFontMetaClass, selector("systemFontOfSize:weight:"));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "class_getInstanceMethod(UIFontMeta, systemFontOfSize:weight:) -> %{public}p", m2);
        if (m2) {
            CurrentSession().g_orig_systemFontOfSizeWeight = reinterpret_cast<void *(*)(void *, void *, double, double)>(
                methodSetImp(m2, reinterpret_cast<void *>(&Hooked_systemFontOfSizeWeight)));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Swizzled [UIFont systemFontOfSize:weight:] -> Hooked_systemFontOfSizeWeight (orig=%{public}p)", CurrentSession().g_orig_systemFontOfSizeWeight);
        }
        if (void *m3 = classGetInstanceMethod(uiFontMetaClass, selector("fontWithName:size:"))) {
            CurrentSession().g_orig_fontWithNameSize = reinterpret_cast<void *(*)(void *, void *, void *, double)>(
                methodSetImp(m3, reinterpret_cast<void *>(&Hooked_fontWithNameSize)));
        }
        if (void *m4 = classGetInstanceMethod(uiFontMetaClass, selector("fontWithDescriptor:size:"))) {
            CurrentSession().g_orig_fontWithDescriptorSize = reinterpret_cast<void *(*)(void *, void *, void *, double)>(
                methodSetImp(m4, reinterpret_cast<void *>(&Hooked_fontWithDescriptorSize)));
        }
        if (void *m5 = classGetInstanceMethod(uiFontMetaClass, selector("monospacedSystemFontOfSize:weight:"))) {
            CurrentSession().g_orig_monospacedSystemFontOfSizeWeight = reinterpret_cast<void *(*)(void *, void *, double, double)>(
                methodSetImp(m5, reinterpret_cast<void *>(&Hooked_monospacedSystemFontOfSizeWeight)));
        }

        void *localeClass = getClass("NSLocale");
        void *localeMetaClass = localeClass ? getObjectClass(localeClass) : nullptr;
        if (localeMetaClass) {
            void *mPref = classGetInstanceMethod(localeMetaClass, selector("preferredLanguages"));
            if (mPref) {
                CurrentSession().g_orig_preferredLanguages = reinterpret_cast<void *(*)(void *, void *)>(
                    methodSetImp(mPref, reinterpret_cast<void *>(&Hooked_preferredLanguages)));
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Swizzled [NSLocale preferredLanguages] -> Hooked_preferredLanguages");
            }
            void *mPrefUser = classGetInstanceMethod(localeMetaClass, selector("_preferredLanguagesForCurrentUser:"));
            if (mPrefUser) {
                CurrentSession().g_orig_preferredLanguagesForCurrentUser = reinterpret_cast<void *(*)(void *, void *, bool)>(
                    methodSetImp(mPrefUser, reinterpret_cast<void *>(&Hooked_preferredLanguagesForCurrentUser)));
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Swizzled [NSLocale _preferredLanguagesForCurrentUser:] -> Hooked_preferredLanguagesForCurrentUser");
            }
        }
    }
}

void GuestSceneCalls::InspectWindow(void *window, void *application, const HmCacheImage *guest, uint64_t base)
{
    const auto inspectNow = [] {
        timespec time {};
        clock_gettime(CLOCK_MONOTONIC, &time);
        return uint64_t(time.tv_sec) * 1000000000ULL + time.tv_nsec;
    };
    const auto inspectMark = [&](const char *stage, uint64_t startedNs) {
        const uint64_t now = inspectNow();
        MarkSamplerProgress();
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosBenchmark",
            "scene.%{public}s ns=%{public}llu elapsedMs=%{public}.3f",
            stage, (unsigned long long)now, (now - startedNs) / 1000000.0);
    };
    EnsureFontsInitialized(base);
    // Navigation inspection is opt-in after the first completed tap. Do not
    // swizzle UIKit view lifecycle during initial scene construction.
    if (window && application) InstallGuestSceneEventSource();
    if (window && application && HasPendingGuestTouch()) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosTouch", "InspectWindow: dispatching pending touches to window=%{public}p", window);
        DispatchPendingTouches(window, application, guest, base);
    }
    if (window) {
        void *runLoopClass = getClass("NSRunLoop");
        void *machPortClass = getClass("NSMachPort");
        if (runLoopClass && machPortClass) {
            void *runLoop = callObject(runLoopClass, "currentRunLoop");
            void *port = callObject(machPortClass, "port");
            if (runLoop && port) {
                using Dlsym = void *(*)(void *, const char *);
                const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
                void *nsDefMode = nullptr;
                void *nsComMode = nullptr;
                if (dlsym) {
                    auto *defPtr = reinterpret_cast<void **>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "NSDefaultRunLoopMode"));
                    if (defPtr) nsDefMode = *defPtr;
                    auto *comPtr = reinterpret_cast<void **>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "NSRunLoopCommonModes"));
                    if (comPtr) nsComMode = *comPtr;
                }
                if (!nsDefMode) nsDefMode = callObjects(getClass("NSString"), "stringWithUTF8String:", const_cast<char *>("kCFRunLoopDefaultMode"));
                if (!nsComMode) nsComMode = callObjects(getClass("NSString"), "stringWithUTF8String:", const_cast<char *>("kCFRunLoopCommonModes"));
                callObjects(runLoop, "addPort:forMode:", port, nsDefMode);
                callObjects(runLoop, "addPort:forMode:", port, nsComMode);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Added NSMachPort %{public}p to NSRunLoop %{public}p to keep runloop active", port, runLoop);
            }
        }

        if (application && HasPendingGuestTouch()) {
            DispatchPendingTouches(window, application, guest, base);
        }
        uiSnapshot.stage = 8;
        void *windowContext = callObject(window, "_context");
        if (!windowContext) windowContext = callObject(window, "context");
        if (!windowContext) {
            void *localContext = callObject(getClass("CAContext"), "localContext");
            if (localContext && lookup(window, "_setContext:")) {
                callObjects(window, "_setContext:", localContext);
            } else if (localContext && lookup(window, "setContext:")) {
                callObjects(window, "setContext:", localContext);
            }
        }
        void *rootViewController = callObject(window, "rootViewController");
        if (uiSnapshot.uiScene) callObjects(window, "setWindowScene:", reinterpret_cast<void *>(uiSnapshot.uiScene));
        void *windowScene = callObject(window, "windowScene");
        if (windowScene) {
            void *lifecycleMonitor = callObject(windowScene, "_lifecycleMonitor");
            if (lifecycleMonitor) {
                // Set _connected = 1 (byte at offset 25)
                uint8_t one = 1;
                hm_guest_copy_out(activeGuest, reinterpret_cast<uint64_t>(lifecycleMonitor) + 25, &one, 1);
                // Set _transitioning = 1 (byte at offset 24)
                hm_guest_copy_out(activeGuest, reinterpret_cast<uint64_t>(lifecycleMonitor) + 24, &one, 1);
                // Set _transitionState = [NSNumber numberWithInteger:0] (pointer at offset 16)
                void *num0 = callObjects(getClass("NSNumber"), "numberWithInteger:", reinterpret_cast<void *>(0));
                uint64_t numVal = reinterpret_cast<uint64_t>(num0);
                hm_guest_copy_out(activeGuest, reinterpret_cast<uint64_t>(lifecycleMonitor) + 16, reinterpret_cast<uint8_t *>(&numVal), 8);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Set lifecycleMonitor transitioning to state 0 with num0=%{public}p", num0);
            }
            // Fast-path: activate CFPreferences global flag to eliminate 13,000 XPC retries
            uint8_t one = 1;
            hm_guest_copy_out(activeGuest, guestBegin + 0x63f262f8ULL, &one, 1);

            // Connect localContext to window and window.layer.
            // Retain localContext before storing directly into UIWindow's
            // _boundContext ivar: [CAContext localContext] is autoreleased, and
            // raw hm_guest_copy_out bypasses ARC, which previously left a
            // dangling pointer after the autorelease pool drained and caused
            // -[UIWindow _contextId] to crash on every subsequent sendEvent:.
            void *existingWinCtx = lookup(window, "_boundContext") ? callObject(window, "_boundContext") : nullptr;
            if (!existingWinCtx && lookup(window, "_context")) existingWinCtx = callObject(window, "_context");
            void *localContext = existingWinCtx ? existingWinCtx : callObject(getClass("CAContext"), "localContext");
            void *winLayer = callObject(window, "layer");
            if (localContext && winLayer) {
                callObjects(localContext, "setLayer:", winLayer);
                if (!existingWinCtx) {
                    callObject(localContext, "retain");
                    uint64_t ctxVal = reinterpret_cast<uint64_t>(localContext);
                    hm_guest_copy_out(activeGuest, reinterpret_cast<uint64_t>(window) + 472, reinterpret_cast<uint8_t *>(&ctxVal), 8);
                }
            }
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "UIScene activationState=%{public}lu", windowScene ? callCount(windowScene, "activationState") : 0);
        if (windowScene) {
            void *sceneContext = callObject(windowScene, "_context");
            if (!sceneContext) sceneContext = callObject(windowScene, "context");
            if (!sceneContext) {
                void *localContext = callObject(getClass("CAContext"), "localContext");
                if (localContext && lookup(windowScene, "_setContext:")) {
                    callObjects(windowScene, "_setContext:", localContext);
                } else if (localContext && lookup(windowScene, "setContext:")) {
                    callObjects(windowScene, "setContext:", localContext);
                }
                sceneContext = callObject(windowScene, "_context");
                if (!sceneContext) sceneContext = callObject(windowScene, "context");
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Window scene context after local attachment: %{public}p", sceneContext);
        }
        rootViewController = callObject(window, "rootViewController");
        if (rootViewController) {
            const double safeTop = CurrentSession().g_safeTop.load(std::memory_order_acquire);
            const double safeLeft = CurrentSession().g_safeLeft.load(std::memory_order_acquire);
            const double safeBottom = CurrentSession().g_safeBottom.load(std::memory_order_acquire);
            const double safeRight = CurrentSession().g_safeRight.load(std::memory_order_acquire);
            struct Insets { double top, left, bottom, right; };
            Insets winSafe {};
            if (lookup(window, "safeAreaInsets")) {
                using GetInsets = Insets (*)(void *, void *);
                winSafe = reinterpret_cast<GetInsets>(lookup(window, "safeAreaInsets"))(window, selector("safeAreaInsets"));
            }
            const double addTop = std::max(0.0, safeTop - winSafe.top);
            const double addLeft = std::max(0.0, safeLeft - winSafe.left);
            const double addBottom = std::max(0.0, safeBottom - winSafe.bottom);
            const double addRight = std::max(0.0, safeRight - winSafe.right);
            const auto setInsetsImp = lookup(rootViewController, "setAdditionalSafeAreaInsets:");
            if (setInsetsImp && (addTop > 0 || addBottom > 0 || addLeft > 0 || addRight > 0 || winSafe.top > 0 || winSafe.bottom > 0)) {
                using SetInsets = void (*)(void *, void *, double, double, double, double);
                reinterpret_cast<SetInsets>(setInsetsImp)(rootViewController,
                    selector("setAdditionalSafeAreaInsets:"), addTop, addLeft, addBottom, addRight);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                    "Applied guest safe area: win=(%{public}.1f,%{public}.1f,%{public}.1f,%{public}.1f) additional=(%{public}.1f,%{public}.1f,%{public}.1f,%{public}.1f)",
                    winSafe.top, winSafe.bottom, winSafe.left, winSafe.right,
                    addTop, addBottom, addLeft, addRight);
            }
        }
        void *rootView = rootViewController ? callObject(rootViewController, "view") : nullptr;
        // Keep CARenderer and CAContext attached to window.layer (UIWindowLayer)
        // rather than rootView.layer. UIKit's ___windowForView resolves a newly
        // added subview's UIWindow via [context.layer class] == UIWindowLayer;
        // attaching rootView.layer detaches it from window.layer and leaves
        // dynamically inserted subviews (e.g. SwiftUI List cells) with window==nil.
        void *windowLayer = callObject(window, "layer");
        void *rootViewLayer = rootView ? callObject(rootView, "layer") : nullptr;
        void *layer = windowLayer ? windowLayer : rootViewLayer;
        void *sublayers = layer ? callObject(layer, "sublayers") : nullptr;
        uiSnapshot.windowScene = reinterpret_cast<uint64_t>(windowScene);
        uiSnapshot.rootViewController = reinterpret_cast<uint64_t>(rootViewController);
        uiSnapshot.rootView = reinterpret_cast<uint64_t>(rootView);
        uiSnapshot.layer = reinterpret_cast<uint64_t>(layer);
        uiSnapshot.sublayers = reinterpret_cast<uint64_t>(sublayers);
        uiSnapshot.sublayerCount = sublayers ? callCount(sublayers, "count") : 0;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Window details: rootVC=%{public}p rootView=%{public}p layer=%{public}p sublayers=%{public}lu is_attached=%{public}d",
            rootViewController, rootView, layer, uiSnapshot.sublayerCount, hm_harmony_surface_is_attached() ? 1 : 0);
        struct SceneRect { double x, y, w, h; };
        auto readRect = [&](void *object, const char *name) {
            SceneRect result {};
            if (object) {
                void *implementation = lookup(object, name);
                if (implementation) {
                    using Method = SceneRect (*)(void *, void *);
                    result = reinterpret_cast<Method>(implementation)(object, selector(name));
                }
            }
            return result;
        };
        auto writeRect = [&](void *object, const char *name, SceneRect rect) {
            void *implementation = object ? lookup(object, name) : nullptr;
            if (implementation) {
                using Method = void (*)(void *, void *, double, double, double, double);
                reinterpret_cast<Method>(implementation)(object, selector(name), rect.x, rect.y, rect.w, rect.h);
            }
        };
        void *screen = windowScene ? callObject(windowScene, "screen") : nullptr;
        if (!screen) screen = callObject(getClass("UIScreen"), "mainScreen");
        if (screen && !callObject(screen, "displayConfiguration")) {
            EnsureGuestDisplayConfiguration(*this, screen);
        }
        if (screen && !callObject(screen, "displayConfiguration")) {
            void *fbsConfigClass = getClass("FBSDisplayConfiguration");
            void *caDisplayClass = getClass("CADisplay");
            void *dispConfig = nullptr;
            if (fbsConfigClass && caDisplayClass) {
                void *mainCADisplay = callObject(caDisplayClass, "mainDisplay");
                if (mainCADisplay) {
                    void *allocCfg = callObject(fbsConfigClass, "alloc");
                    if (allocCfg && lookup(allocCfg, "initWithCADisplay:isMainDisplay:")) {
                        dispConfig = callObjects(allocCfg, "initWithCADisplay:isMainDisplay:", mainCADisplay, reinterpret_cast<void *>(1));
                    } else if (allocCfg && lookup(allocCfg, "initWithCADisplay:")) {
                        dispConfig = callObjects(allocCfg, "initWithCADisplay:", mainCADisplay);
                    }
                }
            }
            if (dispConfig && lookup(screen, "setDisplayConfiguration:")) {
                callObjects(screen, "setDisplayConfiguration:", dispConfig);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Populated [UIScreen setDisplayConfiguration:] fallback with %{public}p", dispConfig);
            }
        }
        auto assigned = readRect(screen, "bounds");
        const uint64_t inspectContentStartedNs = inspectNow();
        {
            uint32_t pixelWidth = 0, pixelHeight = 0;
            if (hm_harmony_surface_get_geometry(&pixelWidth, &pixelHeight) && pixelWidth && pixelHeight) {
                const float scale = hm_process_display_scale(activeProcess ? activeProcess : CurrentSession().g_activeProcess);
                if (scale > 0) assigned = {0, 0, pixelWidth / scale, pixelHeight / scale};
            }
        }
        if (assigned.w > 0 && assigned.h > 0) {
            writeRect(window, "setFrame:", assigned);
            writeRect(window, "setBounds:", assigned);
            writeRect(rootView, "setFrame:", assigned);
            writeRect(rootView, "setBounds:", assigned);
            writeRect(layer, "setFrame:", assigned);
            writeRect(layer, "setBounds:", assigned);
            if (rootViewLayer && rootViewLayer != layer) {
                writeRect(rootViewLayer, "setFrame:", assigned);
                writeRect(rootViewLayer, "setBounds:", assigned);
            }
        }
        const auto windowBounds = readRect(window, "bounds");
        const auto viewBounds = readRect(rootView, "bounds");
        const auto viewFrame = readRect(rootView, "frame");
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Assigned window geometry: %{public}f,%{public}f %{public}fx%{public}f",
            assigned.x, assigned.y, assigned.w, assigned.h);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Window/view geometry: window=%{public}f,%{public}f %{public}fx%{public}f viewBounds=%{public}f,%{public}f %{public}fx%{public}f viewFrame=%{public}f,%{public}f %{public}fx%{public}f",
            windowBounds.x, windowBounds.y, windowBounds.w, windowBounds.h,
            viewBounds.x, viewBounds.y, viewBounds.w, viewBounds.h,
            viewFrame.x, viewFrame.y, viewFrame.w, viewFrame.h);
        const char *rootVCName = rootViewController ? getClassName(getObjectClass(rootViewController)) : nullptr;
        const char *rootViewName = rootView ? getClassName(getObjectClass(rootView)) : nullptr;
        const char *windowSceneName = windowScene ? getClassName(getObjectClass(windowScene)) : nullptr;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Window classes: rootVC=%{public}s rootView=%{public}s windowScene=%{public}s hidden=%{public}lu",
            rootVCName ? rootVCName : "null", rootViewName ? rootViewName : "null",
            windowSceneName ? windowSceneName : "null", window ? callCount(window, "isHidden") : 0);
        if (window && !callCount(window, "isKeyWindow") && lookup(window, "makeKeyWindow")) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Making visible window key (single attempt)");
            callObject(window, "makeKeyWindow");
        }
        if (rootViewController && lookup(rootViewController, "_appearState") &&
            lookup(rootViewController, "endAppearanceTransition")) {
            const auto isKind = [&](const char *clsName) -> bool {
                void *cls = getClass(clsName);
                return cls && callObjects(rootViewController, "isKindOfClass:", cls) != nullptr;
            };
            const bool isContainer = isKind("UISplitViewController") ||
                                     isKind("UINavigationController") ||
                                     isKind("UITabBarController");
            const auto appearState = static_cast<int>(callCount(rootViewController, "_appearState"));
            if (!isContainer && appearState == 1) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                    "Finishing leaf rootVC appearance transition: rootVC=%{public}s appearState=%{public}d",
                    rootVCName ? rootVCName : "null", appearState);
                sigjmp_buf appearJump {};
                auto *savedProbe = activeProbe;
                activeProbe = &appearJump;
                if (sigsetjmp(appearJump, 1) == 0) {
                    callObject(rootViewController, "endAppearanceTransition");
                } else {
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene",
                        "Leaf rootVC endAppearanceTransition faulted for %{public}s; continuing",
                        rootVCName ? rootVCName : "null");
                }
                activeProbe = savedProbe;
            }
        }
        {
            void *contents = layer ? callObject(layer, "contents") : nullptr;
            void *layerBackground = layer ? callObject(layer, "backgroundColor") : nullptr;
            void *viewBackground = rootView ? callObject(rootView, "backgroundColor") : nullptr;
            void *layerDelegate = layer ? callObject(layer, "delegate") : nullptr;
            void *subviews = rootView ? callObject(rootView, "subviews") : nullptr;
            using ColorComponents = const double *(*)(void *);
            using Dlsym = void *(*)(void *, const char *);
            const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
            const auto components = dlsym ? reinterpret_cast<ColorComponents>(
                dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorGetComponents")) : nullptr;
            auto logColor = [&](const char *name, void *color) {
                if (!color) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "%{public}s=(nil)", name);
                    return;
                }
                const double *rgba = components ? components(color) : nullptr;
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                    "%{public}s=%{public}p rgba=%{public}f,%{public}f,%{public}f,%{public}f",
                    name, color, rgba ? rgba[0] : -1.0, rgba ? rgba[1] : -1.0,
                    rgba ? rgba[2] : -1.0, rgba ? rgba[3] : -1.0);
            };
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Root content: layerClass=%{public}s contents=%{public}p delegate=%{public}p subviews=%{public}lu hidden=%{public}lu",
                layer ? getClassName(getObjectClass(layer)) : "null", contents, layerDelegate,
                subviews ? callCount(subviews, "count") : 0, rootView ? callCount(rootView, "isHidden") : 0);
            logColor("Root layer background", layerBackground);
            logColor("Root view background", viewBackground);
            auto &hostingMethodsDumped = CurrentSession().hostingMethodsDumped;
            if (!hostingMethodsDumped) {
                hostingMethodsDumped = true;
                using CopyMethods = void **(*)(void *, unsigned *);
                using MethodName = void *(*)(void *);
                const auto copyMethods = reinterpret_cast<CopyMethods>(GuestObjcRuntimeSymbol("_class_copyMethodList"));
                const auto methodName = reinterpret_cast<MethodName>(GuestObjcRuntimeSymbol("_method_getName"));
                const auto freeMethods = reinterpret_cast<void (*)(void *)>(GuestObjcRuntimeSymbol("_free"));
                void *hostingView = nullptr;
                void *hostingVC = nullptr;
                if (rootView) {
                    void *subs = callObject(rootView, "subviews");
                    if (subs && callCount(subs, "count") > 0) {
                        hostingView = callObjects(subs, "objectAtIndexedSubscript:", reinterpret_cast<void *>(0));
                    }
                }
                if (rootViewController) {
                    void *kids = callObject(rootViewController, "childViewControllers");
                    if (kids && callCount(kids, "count") > 0) {
                        hostingVC = callObjects(kids, "objectAtIndexedSubscript:", reinterpret_cast<void *>(0));
                    }
                }
                (void)copyMethods;
                (void)methodName;
                (void)freeMethods;
                (void)hostingView;
                (void)hostingVC;
                void *swiftUIDelClass = getClass("_SwiftUILayerDelegate");
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "_SwiftUILayerDelegate class=%{public}p", swiftUIDelClass);
                if (swiftUIDelClass) {
                    using SuperclassFn = void *(*)(void *);
                    auto superclassFn = reinterpret_cast<SuperclassFn>(GuestObjcRuntimeSymbol("_class_getSuperclass"));
                    void *sup = superclassFn ? superclassFn(swiftUIDelClass) : nullptr;
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "_SwiftUILayerDelegate superclass=%{public}s (%{public}p)",
                        sup ? getClassName(sup) : "nil", sup);
                }
            }
        }
#ifdef HM_SCENE_STARTUP_DIAGNOSTICS
        inspectMark("inspectContent", inspectContentStartedNs);
        for (uint32_t index = 0; sublayers && index < std::min<uint32_t>(uiSnapshot.sublayerCount, 8); ++index) {
            void *sublayer = callObjects(sublayers, "objectAtIndexedSubscript:", reinterpret_cast<void *>(index));
            if (!sublayer) continue;
            const char *name = getClassName(getObjectClass(sublayer));
            void *contents = callObject(sublayer, "contents");
            void *background = callObject(sublayer, "backgroundColor");
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Layer[%{public}u]: class=%{public}s contents=%{public}p background=%{public}p",
                index, name ? name : "null", contents, background);
            if (background) {
                using Dlsym = void *(*)(void *, const char *);
                using ColorComponents = const double *(*)(void *);
                using ColorComponentCount = size_t (*)(void *);
                const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
                const auto components = dlsym ? reinterpret_cast<ColorComponents>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorGetComponents")) : nullptr;
                const auto componentCount = dlsym ? reinterpret_cast<ColorComponentCount>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorGetNumberOfComponents")) : nullptr;
                const double *rgba = components ? components(background) : nullptr;
                const size_t count = componentCount ? componentCount(background) : 0;
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                    "Layer[%{public}u] background components: count=%{public}zu rgba=%{public}f,%{public}f,%{public}f,%{public}f",
                    index, count,
                    rgba && count >= 2 ? rgba[0] : -1.0, rgba && count >= 2 ? rgba[1] : -1.0,
                    rgba && count >= 4 ? rgba[2] : -1.0, rgba && count >= 4 ? rgba[3] : -1.0);
            }
        }
#ifdef HM_SCENE_STARTUP_DIAGNOSTICS
        // Recursive inspection is diagnostic-only. Rasterising backing stores
        // and logging each node can take tens of seconds during first bringup.
        std::function<void(void *, int)> dumpLayers = [&](void *curLayer, int depth) {
            if (!curLayer || depth > 6) return;
            const char *className = getClassName(getObjectClass(curLayer));
            void *delegate = callObject(curLayer, "delegate");
            const char *delName = delegate ? getClassName(getObjectClass(delegate)) : "nil";
            void *bg = callObject(curLayer, "backgroundColor");
            double r = -1, g = -1, b = -1, a = -1;
            if (bg) {
                using Dlsym = void *(*)(void *, const char *);
                using ColorComponents = const double *(*)(void *);
                using ColorComponentCount = size_t (*)(void *);
                const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
                const auto components = dlsym ? reinterpret_cast<ColorComponents>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorGetComponents")) : nullptr;
                const auto componentCount = dlsym ? reinterpret_cast<ColorComponentCount>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorGetNumberOfComponents")) : nullptr;
                const double *rgba = components ? components(bg) : nullptr;
                const size_t count = componentCount ? componentCount(bg) : 0;
                if (rgba && count >= 2) { r = rgba[0]; g = rgba[1]; }
                if (rgba && count >= 4) { b = rgba[2]; a = rgba[3]; }
            }
            if (!PrepareGuestImageLayer(*this, curLayer)) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Could not prepare UIKit image orientation");
                return;
            }
            void *contents = callObject(curLayer, "contents");
            const char *contentsClass = contents ? getClassName(getObjectClass(contents)) : "nil";
            const auto bounds = readRect(curLayer, "bounds");
            const auto frame = readRect(curLayer, "frame");
            using Dlsym = void *(*)(void *, const char *);
            using CGImgSize = size_t (*)(void *);
            const auto dlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
            const auto imgWidth = dlsym ? reinterpret_cast<CGImgSize>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageGetWidth")) : nullptr;
            const auto imgHeight = dlsym ? reinterpret_cast<CGImgSize>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageGetHeight")) : nullptr;
            size_t iw = (contents && imgWidth) ? imgWidth(contents) : 0;
            size_t ih = (contents && imgHeight) ? imgHeight(contents) : 0;
            using CFCopyTypeIDDesc = void *(*)(uint64_t);
            using CFGetTypeIDFn = uint64_t (*)(void *);
            const auto cfGetTypeID = dlsym ? reinterpret_cast<CFGetTypeIDFn>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CFGetTypeID")) : nullptr;
            const auto cfCopyDesc = dlsym ? reinterpret_cast<CFCopyTypeIDDesc>(dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CFCopyTypeIDDescription")) : nullptr;
            const char *cfName = nullptr;
            if (contents && cfGetTypeID && cfCopyDesc) {
                void *desc = cfCopyDesc(cfGetTypeID(contents));
                if (desc) cfName = reinterpret_cast<const char *>(callObject(desc, "UTF8String"));
            }
            void *subs = callObject(curLayer, "sublayers");
            bool hasSublayersWithBackingStore = false;
            if (subs) {
                size_t c = callCount(subs, "count");
                for (size_t i = 0; i < c; ++i) {
                    void *sub = callObjects(subs, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                    if (sub && callObject(sub, "contents")) {
                        hasSublayersWithBackingStore = true;
                        break;
                    }
                }
            }
            bool isTextLayer = className && (std::strstr(className, "Drawing") || std::strstr(className, "Label") || std::strstr(className, "Text"));
            bool isContainerView = delName && (std::strstr(delName, "ProbeCanvas") || std::strstr(delName, "Window") || std::strstr(delName, "Transition") || std::strstr(delName, "DropShadow"));
            bool shouldRasterize = depth > 0 && contents && cfName &&
                (!std::strcmp(cfName, "CABackingStore") ||
                 (contentsClass && !std::strcmp(contentsClass, "CATintedImage"))) &&
                (isTextLayer || (!hasSublayersWithBackingStore && !isContainerView));
            if (shouldRasterize) {
                using CreateColorSpace = void *(*)();
                using ReleaseColorSpace = void (*)(void *);
                using CreateBitmapContext = void *(*)(void *, size_t, size_t, size_t, size_t, void *, uint32_t);
                using ReleaseContext = void (*)(void *);
                const auto createColorSpace = dlsym ? reinterpret_cast<CreateColorSpace>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorSpaceCreateDeviceRGB")) : nullptr;
                const auto releaseColorSpace = dlsym ? reinterpret_cast<ReleaseColorSpace>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorSpaceRelease")) : nullptr;
                const auto createBitmapCtx = dlsym ? reinterpret_cast<CreateBitmapContext>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGBitmapContextCreate")) : nullptr;
                const auto releaseCtx = dlsym ? reinterpret_cast<ReleaseContext>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGContextRelease")) : nullptr;
                using MakeImage = void *(*)(void *);
                const auto makeImg = dlsym ? reinterpret_cast<MakeImage>(
                    dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGBitmapContextCreateImage")) : nullptr;

                if (bounds.w > 0 && bounds.h > 0 && createColorSpace && createBitmapCtx && makeImg) {
                    size_t bw = static_cast<size_t>(bounds.w * 2);
                    size_t bh = static_cast<size_t>(bounds.h * 2);
                    void *cs = createColorSpace();
                    // Let CoreGraphics own snapshot storage beyond this stack frame.
                    void *bctx = createBitmapCtx(nullptr, bw, bh, 8, bw * 4, cs, 0x2002);
                    if (bctx) {
                        bool isTextOrDrawingOrHosting = (className && (std::strstr(className, "Label") || std::strstr(className, "Drawing"))) ||
                            (delName && std::strstr(delName, "UIHostingView"));
                        if (!isTextOrDrawingOrHosting) {
                            using FillColor = void (*)(void *, double, double, double, double);
                            using FillRect = void (*)(void *, double, double, double, double);
                            const auto setFill = reinterpret_cast<FillColor>(GuestObjcRuntimeSymbol("_CGContextSetRGBFillColor"));
                            const auto fillRect = reinterpret_cast<FillRect>(GuestObjcRuntimeSymbol("_CGContextFillRect"));
                            if (setFill && fillRect) {
                                setFill(bctx, 1.0, 1.0, 1.0, 1.0);
                                fillRect(bctx, 0, 0, bw, bh);
                            }
                        }
                        using ScaleContext = void (*)(void *, double, double);
                        const auto scale = dlsym ? reinterpret_cast<ScaleContext>(
                            dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGContextScaleCTM")) : nullptr;
                        if (scale) scale(bctx, 2.0, 2.0);
                        callObjects(curLayer, "renderInContext:", bctx);

                        using BitmapData = void *(*)(void *);
                        const auto getData = dlsym ? reinterpret_cast<BitmapData>(
                            dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGBitmapContextGetData")) : nullptr;
                        const auto *lbuf = getData ? static_cast<const uint8_t *>(getData(bctx)) : nullptr;
                        size_t darkCount = 0;
                        for (size_t p = 0; lbuf && p + 3 < bw * bh * 4; p += 4) {
                            if (lbuf[p+3] > 50 && (lbuf[p] < 100 || lbuf[p+1] < 100 || lbuf[p+2] < 100)) darkCount++;
                        }
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                            "Rasterized %{public}s (%{public}s): darkCount=%{public}zu total=%{public}zu bytes[0..7]=%{public}u,%{public}u,%{public}u,%{public}u %{public}u,%{public}u,%{public}u,%{public}u",
                            className ? className : "", cfName, darkCount, bw * bh,
                            lbuf ? lbuf[0] : 0, lbuf ? lbuf[1] : 0, lbuf ? lbuf[2] : 0, lbuf ? lbuf[3] : 0,
                            lbuf ? lbuf[4] : 0, lbuf ? lbuf[5] : 0, lbuf ? lbuf[6] : 0, lbuf ? lbuf[7] : 0);
                        void *img = makeImg(bctx);
                        if (img) {
                            callObjects(curLayer, "setContents:", img);
                            RememberPreparedGuestImage(*this, curLayer, img);
                            using SetDoubleFn = void (*)(void *, void *, double);
                            if (lookup(curLayer, "setContentsScale:")) {
                                reinterpret_cast<SetDoubleFn>(lookup(curLayer, "setContentsScale:"))(
                                    curLayer, selector("setContentsScale:"), 2.0);
                            }
                            contents = img;
                            contentsClass = "CGImage";
                            using ReleaseImage = void (*)(void *);
                            const auto releaseImage = dlsym ? reinterpret_cast<ReleaseImage>(
                                dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageRelease")) : nullptr;
                            if (releaseImage) releaseImage(img);
                        }
                        if (releaseCtx) releaseCtx(bctx);
                    }
                    if (cs && releaseColorSpace) releaseColorSpace(cs);
                }
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Tree[%{public}d] layer=%{public}p class=%{public}s del=%{public}s b=(%{public}.1f,%{public}.1f,%{public}.1fx%{public}.1f) f=(%{public}.1f,%{public}.1f,%{public}.1fx%{public}.1f) contents=%{public}p (%{public}s, cf=%{public}s)",
                depth, curLayer, className ? className : "null", delName, bounds.x, bounds.y, bounds.w, bounds.h, frame.x, frame.y, frame.w, frame.h, contents, contentsClass, cfName ? cfName : "nil");
            if (subs) {
                size_t c = callCount(subs, "count");
                for (size_t i = 0; i < c && i < 10; ++i) {
                    void *sub = callObjects(subs, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                    dumpLayers(sub, depth + 1);
                }
            }
        };
        void *winLayer = window ? callObject(window, "layer") : nullptr;
        if (winLayer) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "=== Dumping Window Layer Tree ===");
            dumpLayers(winLayer, 0);
        }
        inspectMark("inspectTree", inspectContentStartedNs);
        // Probe SF symbol resolution directly: is UIImage systemImageNamed
        // functional in this guest at all?
        {
            void *symName = callObjects(getClass("NSString"), "stringWithUTF8String:",
                const_cast<char *>("globe"));
            void *uiImg = callObjects(getClass("UIImage"), "systemImageNamed:", symName);
            void *cgImg = uiImg ? callObject(uiImg, "CGImage") : nullptr;
            uiSnapshot.sfsymbolImage = reinterpret_cast<uint64_t>(uiImg);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "SFSymbol classes: SFSymbolAssets=%{public}p SFSymbolImage=%{public}p UIImage=%{public}p CUICatalog=%{public}p",
                getClass("_SFSymbolAssets"), getClass("_SFSymbolImage"), getClass("UIImage"), getClass("CUICatalog"));
            auto &symbolClassesDumped = CurrentSession().symbolClassesDumped;
            if (!symbolClassesDumped) {
                symbolClassesDumped = true;
                using CopyClasses = void **(*)(uint32_t *);
                using ClassNameFn = const char *(*)(void *);
                auto copyClasses = reinterpret_cast<CopyClasses>(GuestObjcRuntimeSymbol("_objc_copyClassList"));
                auto className = reinterpret_cast<ClassNameFn>(GuestObjcRuntimeSymbol("_class_getName"));
                if (copyClasses && className) {
                    uint32_t count = 0;
                    void **classes = copyClasses(&count);
                    std::string names;
                    uint32_t matched = 0;
                    for (uint32_t i = 0; classes && i < count; ++i) {
                        const char *n = className(classes[i]);
                        if (!n) continue;
                        if (std::strstr(n, "Symbol")) {
                            ++matched;
                            if (names.size() < 2000) {
                                if (!names.empty()) names += ',';
                                names += n;
                            }
                        }
                    }
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                        "Symbol classes total=%{public}u matched=%{public}u: %{public}s",
                        count, matched, names.c_str());
                }
            }
            // The SFSymbols catalog image lives in the packed cache but is not
            // auto-loaded until somebody dlopens the framework. Force it, then
            // re-check helper classes and the resolve result.
            using SfDlopen = void *(*)(const char *, int);
            auto sfDlopen = reinterpret_cast<SfDlopen>(GuestObjcRuntimeSymbol("_dlopen"));
            const auto sfFramework = "/System/Library/PrivateFrameworks/SFSymbols.framework/SFSymbols";
            void *sfPath = callObjects(getClass("NSString"), "stringWithUTF8String:",
                const_cast<char *>(sfFramework));
            void *sfHandle = (sfDlopen && sfPath) ? sfDlopen(
                reinterpret_cast<const char *>(callObject(sfPath, "UTF8String")), 2) : nullptr;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "SFSymbols dlopen=%{public}p post: SFSymbolAssets=%{public}p SFSymbolImage=%{public}p",
                sfHandle, getClass("_SFSymbolAssets"), getClass("_SFSymbolImage"));
            void *uiImg2 = callObjects(getClass("UIImage"), "systemImageNamed:", symName);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "SFSymbol probe v2: systemImageNamed globe -> UIImage=%{public}p CGImage=%{public}p",
                uiImg2, uiImg2 ? callObject(uiImg2, "CGImage") : nullptr);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "SFSymbol probe: systemImageNamed globe -> UIImage=%{public}p CGImage=%{public}p",
                uiImg, cgImg);
        }
        inspectMark("inspectSymbols", inspectContentStartedNs);
#endif
#endif
        inspectMark("inspectReady", inspectContentStartedNs);
        inspectMark("layout", inspectContentStartedNs);
        MarkSamplerProgress();
        uiSnapshot.stage = 9;
        // SwiftUI has already installed its root view by this point. Do not
        // replay appearance callbacks or move its root view between parents;
        // those operations bypass UIKit's controller containment bookkeeping.
        void *fixtureUiImg = nullptr;
        void *fixtureCgImg = nullptr;
#ifdef HM_SCENE_STARTUP_DIAGNOSTICS
        {
            void *bundle = callObject(getClass("NSBundle"), "mainBundle");
            void *bpath = bundle ? callObject(bundle, "bundlePath") : nullptr;
            const char *bstr = bpath ? reinterpret_cast<const char *>(callObject(bpath, "UTF8String")) : "null";
            void *rpath = bundle ? callObjects(bundle, "pathForResource:ofType:",
                callObjects(getClass("NSString"), "stringWithUTF8String:", const_cast<char *>("fixture")),
                callObjects(getClass("NSString"), "stringWithUTF8String:", const_cast<char *>("png"))) : nullptr;
            const char *rstr = rpath ? reinterpret_cast<const char *>(callObject(rpath, "UTF8String")) : "null";
            void *data = rpath ? callObjects(getClass("NSData"), "dataWithContentsOfFile:", rpath) : nullptr;
            size_t dlen = data ? callCount(data, "length") : 0;
            using Dlsym = void *(*)(void *, const char *);
            const auto dlsymLocal = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
            using CGDataProviderCreate = void *(*)(void *, const void *, size_t, void *);
            using CGImageCreateFn = void *(*)(size_t, size_t, size_t, size_t, size_t, void *, uint32_t, void *, const double *, bool, uint32_t);
            const auto cgDataCreateWithData = dlsymLocal ? reinterpret_cast<CGDataProviderCreate>(
                dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGDataProviderCreateWithData")) : nullptr;
            const auto cgImgCreate = dlsymLocal ? reinterpret_cast<CGImageCreateFn>(
                dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageCreate")) : nullptr;
            using CreateColorSpace = void *(*)();
            const auto createCS = dlsymLocal ? reinterpret_cast<CreateColorSpace>(
                dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorSpaceCreateDeviceRGB")) : nullptr;

            // Generate the canonical 96x96 6x6 color checkerboard raw RGBA texels
            static const std::vector<uint8_t> checkerRgba = [] {
                std::vector<uint8_t> pixels(96 * 96 * 4, 255);
                for (int y = 0; y < 96; ++y) {
                    for (int x = 0; x < 96; ++x) {
                        const int colorIdx = (x / 16 + y / 16) % 3;
                        const size_t p = (y * 96 + x) * 4;
                        pixels[p + 0] = colorIdx == 0 ? 255 : 0;
                        pixels[p + 1] = colorIdx == 1 ? 255 : 0;
                        pixels[p + 2] = colorIdx == 2 ? 255 : 0;
                    }
                }
                return pixels;
            }();
            if (cgDataCreateWithData && cgImgCreate && createCS) {
                void *prov = cgDataCreateWithData(nullptr, checkerRgba.data(), checkerRgba.size(), nullptr);
                void *cs = createCS();
                if (prov && cs) {
                    constexpr uint32_t kImageAlphaNoneSkipLast = 5;
                    constexpr uint32_t kBitmapByteOrder32Big = 4u << 12;
                    fixtureCgImg = cgImgCreate(96, 96, 8, 32, 96 * 4, cs, kImageAlphaNoneSkipLast | kBitmapByteOrder32Big, prov, nullptr, false, 0);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Direct created fixture CGImage via CGImageCreate: %{public}p", fixtureCgImg);
                }
            }
            if (!fixtureCgImg) {
                fixtureUiImg = rpath ? callObjects(getClass("UIImage"), "imageWithContentsOfFile:", rpath) : nullptr;
                if (!fixtureUiImg && data) {
                    fixtureUiImg = callObjects(getClass("UIImage"), "imageWithData:", data);
                }
                fixtureCgImg = fixtureUiImg ? callObject(fixtureUiImg, "CGImage") : nullptr;
            }
            using CGImgSize = size_t (*)(void *);
            const auto imgWidth = dlsymLocal ? reinterpret_cast<CGImgSize>(dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageGetWidth")) : nullptr;
            const auto imgHeight = dlsymLocal ? reinterpret_cast<CGImgSize>(dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageGetHeight")) : nullptr;
            size_t uiw = (fixtureCgImg && imgWidth) ? imgWidth(fixtureCgImg) : 0;
            size_t uih = (fixtureCgImg && imgHeight) ? imgHeight(fixtureCgImg) : 0;
            using CGImgSrcCreate = void *(*)(void *, void *);
            using CGImgSrcMakeImg = void *(*)(void *, size_t, void *);
            const auto cgSrcCreate = dlsymLocal ? reinterpret_cast<CGImgSrcCreate>(
                dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageSourceCreateWithData")) : nullptr;
            const auto cgSrcMakeImg = dlsymLocal ? reinterpret_cast<CGImgSrcMakeImg>(
                dlsymLocal(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGImageSourceCreateImageAtIndex")) : nullptr;
            void *src = (data && cgSrcCreate) ? cgSrcCreate(data, nullptr) : nullptr;
            void *fromSrc = (src && cgSrcMakeImg) ? cgSrcMakeImg(src, 0, nullptr) : nullptr;
            size_t sw = (fromSrc && imgWidth) ? imgWidth(fromSrc) : 0;
            size_t sh = (fromSrc && imgHeight) ? imgHeight(fromSrc) : 0;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Bundle.main: data=%{public}p dlen=%{public}zu uiImg=%{public}p cgImg=%{public}p(%{public}zux%{public}zu) src=%{public}p fromSrc=%{public}p(%{public}zux%{public}zu)",
                data, dlen, fixtureUiImg, fixtureCgImg, uiw, uih, src, fromSrc, sw, sh);
        }
#endif
        if (rootView) {
            inspectMark("rootBackground", inspectContentStartedNs);
            void *viewBg = callObject(rootView, "backgroundColor");
            void *rootLayer = callObject(rootView, "layer");
            if (viewBg && rootLayer && !callObject(rootLayer, "backgroundColor")) {
                void *cgColor = callObject(viewBg, "CGColor");
                if (cgColor) callObjects(rootLayer, "setBackgroundColor:", cgColor);
            }
            inspectMark("rootBackgroundComplete", inspectContentStartedNs);
            // The first local snapshot must see the layout produced by the
            // real hosting view, including UIKit children created on demand.
            callObject(rootView, "layoutIfNeeded");
            void *subviews = callObject(rootView, "subviews");
            if (subviews) {
                size_t subCount = callCount(subviews, "count");
                for (size_t i = 0; i < subCount; ++i) {
                    void *sv = callObjects(subviews, "objectAtIndexedSubscript:", reinterpret_cast<void *>(i));
                    if (sv) {
                        void *imgViewClass = getClass("UIImageView");
                        if (imgViewClass && callObjects(sv, "isKindOfClass:", imgViewClass)) {
                            void *curImg = callObject(sv, "image");
                            void *svLayer = callObject(sv, "layer");
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "UIImageView %{public}p: image=%{public}p layer=%{public}p", sv, curImg, svLayer);
                            if (!curImg && fixtureUiImg) {
                                callObjects(sv, "setImage:", fixtureUiImg);
                                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                    "Assigned pre-decoded UIImage %{public}p to UIImageView %{public}p", fixtureUiImg, sv);
                            }
                            if (fixtureCgImg && svLayer && !callObject(svLayer, "contents")) {
                                callObjects(svLayer, "setContents:", fixtureCgImg);
                                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                    "Assigned CGImage %{public}p to UIImageView layer %{public}p", fixtureCgImg, svLayer);
                            }
                        }
                    }
                }
            }
        }
        inspectMark("subviewsComplete", inspectContentStartedNs);
        if (layer) {
            uint32_t width = 0;
            uint32_t height = 0;
            bool gotGeom = hm_harmony_surface_get_geometry(&width, &height);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Surface geometry: got=%{public}d w=%{public}u h=%{public}u", gotGeom ? 1 : 0, width, height);
            if (gotGeom && width > 0 && height > 0) {
                using Dlsym = void *(*)(void *, const char *);
                const auto cgDlsym = reinterpret_cast<Dlsym>(HmGuestObjcRuntimeSymbol("_dlsym"));
                using CreateColorSpace = void *(*)();
                using ReleaseColorSpace = void (*)(void *);
                using CreateBitmapContext = void *(*)(void *, size_t, size_t, size_t, size_t, void *, uint32_t);
                using ReleaseContext = void (*)(void *);

                const auto createColorSpace = cgDlsym ? reinterpret_cast<CreateColorSpace>(
                    cgDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorSpaceCreateDeviceRGB")) : nullptr;
                const auto releaseColorSpace = cgDlsym ? reinterpret_cast<ReleaseColorSpace>(
                    cgDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGColorSpaceRelease")) : nullptr;
                const auto createBitmapCtx = cgDlsym ? reinterpret_cast<CreateBitmapContext>(
                    cgDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGBitmapContextCreate")) : nullptr;
                const auto releaseCtx = cgDlsym ? reinterpret_cast<ReleaseContext>(
                    cgDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGContextRelease")) : nullptr;

                std::vector<uint8_t> pixels(static_cast<size_t>(width) * height * 4, 0);
                void *colorSpace = createColorSpace ? createColorSpace() : nullptr;
                void *ctx = (colorSpace && createBitmapCtx) ? createBitmapCtx(
                    pixels.data(), width, height, 8, width * 4, colorSpace, 0x4001) : nullptr;
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                    "BitmapCtx: cs=%{public}p ctx=%{public}p", colorSpace, ctx);
                if (ctx) {
                    auto &bitmapFormatProbeDone = CurrentSession().bitmapFormatProbeDone;
                    if (!bitmapFormatProbeDone) {
                        bitmapFormatProbeDone = true;
                        using FillColor = void (*)(void *, double, double, double, double);
                        using FillRect = void (*)(void *, double, double, double, double);
                        const auto setFill = reinterpret_cast<FillColor>(GuestObjcRuntimeSymbol("_CGContextSetRGBFillColor"));
                        const auto fillRect = reinterpret_cast<FillRect>(GuestObjcRuntimeSymbol("_CGContextFillRect"));
                        for (uint32_t info : {0x2000U, 0x2001U, 0x2002U, 0x2003U, 0x4001U, 0x4002U}) {
                            uint32_t probe[4] {};
                            void *probeCtx = createBitmapCtx(probe, 2, 2, 8, 8, colorSpace, info);
                            if (probeCtx && setFill && fillRect) {
                                setFill(probeCtx, 1, 0, 0, 1);
                                fillRect(probeCtx, 0, 0, 2, 2);
                            }
                            const auto *bytes = reinterpret_cast<const uint8_t *>(probe);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "Bitmap format probe 0x%{public}x: ctx=%{public}p BGRA=%{public}u,%{public}u,%{public}u,%{public}u",
                                info, probeCtx, bytes[0], bytes[1], bytes[2], bytes[3]);
                            if (probeCtx && releaseCtx) releaseCtx(probeCtx);
                        }
                    }
                    inspectMark("snapshotContext", inspectContentStartedNs);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Calling renderInContext on layer %{public}p", layer);
                    sigjmp_buf renderJump;
                    auto *prevProbe = activeProbe;
                    if (sigsetjmp(renderJump, 1) == 0) {
                        activeProbe = &renderJump;
                        char renderError[512] {};
                        void *sceneContext = windowScene ? callObject(windowScene, "_context") : nullptr;
                        if (!sceneContext && windowScene) sceneContext = callObject(windowScene, "context");
                        void *fbsObject = reinterpret_cast<void *>(uiSnapshot.fbsScene);
                        if (!sceneContext && fbsObject) sceneContext = callObject(fbsObject, "context");
                        if (!sceneContext && fbsObject) {
                            void *contexts = callObject(fbsObject, "contexts");
                            if (contexts && callCount(contexts, "count")) {
                                sceneContext = callObject(contexts, "anyObject");
                            }
                        }
                        if (!sceneContext) {
                            void *allContexts = callObject(getClass("CAContext"), "allContexts");
                            const auto contextCount = allContexts ? callCount(allContexts, "count") : 0;
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "CAContext allContexts count=%{public}lu", contextCount);
                            for (uint32_t index = 0; index < contextCount && !sceneContext; ++index) {
                                void *candidate = callObjects(allContexts, "objectAtIndex:",
                                    reinterpret_cast<void *>(static_cast<uintptr_t>(index)));
                                if (candidate && callObject(candidate, "layer")) sceneContext = candidate;
                            }
                        }
                        if (!sceneContext) {
                            const uint32_t clientPort = hm_process_core_animation_port(activeProcess);
                            if (clientPort) {
                                callObjects(getClass("CAContext"), "setClientPort:",
                                    reinterpret_cast<void *>(static_cast<uintptr_t>(clientPort)));
                            }
                            void *remoteImplementation = lookup(getClass("CAContext"), "remoteContextWithOptions:");
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "remoteContextWithOptions implementation=cache+0x%{public}llx",
                                remoteImplementation ? (unsigned long long)(hm_pac_strip_instruction(
                                    reinterpret_cast<uint64_t>(remoteImplementation)) - guestBegin) : 0ULL);
                            void *initRemoteImplementation = getImplementation(getClass("CAContext"),
                                selector("initRemoteWithOptions:"));
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "initRemoteWithOptions implementation=cache+0x%{public}llx",
                                initRemoteImplementation ? (unsigned long long)(hm_pac_strip_instruction(
                                    reinterpret_cast<uint64_t>(initRemoteImplementation)) - guestBegin) : 0ULL);
                            void *initImplementation = getImplementation(getClass("CAContext"),
                                selector("initWithOptions:localContext:"));
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "initWithOptions:localContext implementation=cache+0x%{public}llx",
                                initImplementation ? (unsigned long long)(hm_pac_strip_instruction(
                                    reinterpret_cast<uint64_t>(initImplementation)) - guestBegin) : 0ULL);
                            void *options = callObject(getClass("NSDictionary"), "dictionary");
                            sceneContext = callObjects(getClass("CAContext"), "remoteContextWithOptions:", options);
                        }
                        if (!sceneContext) {
                            sceneContext = callObject(getClass("CAContext"), "localContext");
                            if (sceneContext) callObjects(sceneContext, "setLayer:", layer);
                        }
                        if (layer) {
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "=== RootView Layer Tree immediately before CARenderer ===");
#ifdef HM_SCENE_STARTUP_DIAGNOSTICS
                        dumpLayers(layer, 0);
#endif
                        }
                        inspectMark("renderBegin", inspectContentStartedNs);
                        InstallExceptionObserver();
                        const int realResult = hm_ca_renderer_render_layer(layer, sceneContext, width, height,
                            windowBounds.w, windowBounds.h, pixels.data(), pixels.size(), renderError, sizeof(renderError));
                        // Keep ObserveSceneException installed after CARenderer so app/background
                        // thread NSExceptions are still captured in HarmoniosException logs.
                        inspectMark("renderEnd", inspectContentStartedNs);
                        const size_t centerIdx = (static_cast<size_t>(240) * width + 160) * 4;
                        if (centerIdx + 3 < pixels.size()) {
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "Center pixel (160, 240) BGRA=%{public}u,%{public}u,%{public}u,%{public}u",
                                pixels[centerIdx], pixels[centerIdx + 1], pixels[centerIdx + 2], pixels[centerIdx + 3]);
                        }
                        uint64_t redDomCount = 0;
                        for (size_t i = 0; i + 3 < pixels.size(); i += 4) {
                            if (pixels[i + 3] >= 200 && pixels[i + 2] >= 200 && pixels[i + 1] <= 120 && pixels[i] <= 120) {
                                redDomCount++;
                            }
                        }
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                            "CARenderer red-dominant pixels count: %{public}llu",
                            (unsigned long long)redDomCount);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                            "Scene context for real render: %{public}p", sceneContext);
                        bool visible = false;
                        if (realResult == 0) {
                            for (size_t index = 0; index + 3 < pixels.size(); index += 4) {
                                if (pixels[index + 3] && (pixels[index] || pixels[index + 1] || pixels[index + 2])) {
                                    visible = true;
                                    break;
                                }
                            }
                        }
                        bool convertSnapshot = false;
                        if (realResult == 0 && visible) {
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "real CARenderer/Metal layer render returned visible pixels");
                        } else {
                            convertSnapshot = true;
                            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene",
                                "rendering view hierarchy via renderInContext: width=%{public}u height=%{public}u", width, height);
                            std::fill(pixels.begin(), pixels.end(), 255);
                            double scaleX = 1, scaleY = 1;
                            if (hm_snapshot_scale(width, height, windowBounds.w, windowBounds.h, &scaleX, &scaleY)) {
                                using ScaleContext = void (*)(void *, double, double);
                                const auto scale = cgDlsym ? reinterpret_cast<ScaleContext>(
                                    cgDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), "CGContextScaleCTM")) : nullptr;
                                if (scale) {
                                    scale(ctx, scaleX, scaleY);
                                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                        "Snapshot point-to-pixel scale: x=%{public}f y=%{public}f", scaleX, scaleY);
                                }
                            }
                            callObjects(rootViewLayer ? rootViewLayer : layer, "renderInContext:", ctx);
                        }
                        if (convertSnapshot) {
                            const bool converted = hm_rgba_to_bgra_bottom_up(
                                pixels.data(), pixels.size(), width, height, width * 4);
                            OH_LOG_Print(LOG_APP, converted ? LOG_INFO : LOG_WARN, 0x484d, "HarmoniosScene",
                                "Quartz RGBA to top-left BGRA conversion=%{public}d", converted ? 1 : 0);
                        }
                        activeProbe = prevProbe;
                        inspectMark("render", inspectContentStartedNs);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "layer snapshot completed");
                        for (uint32_t y : {0U, height / 4, height / 2, height * 3 / 4, height - 1}) {
                            for (uint32_t x : {0U, width / 4, width / 2, width * 3 / 4}) {
                                const size_t at = (static_cast<size_t>(y) * width + x) * 4;
                                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                    "Snapshot pixel (%{public}u,%{public}u): BGRA=%{public}u,%{public}u,%{public}u,%{public}u",
                                    x, y, pixels[at], pixels[at + 1], pixels[at + 2], pixels[at + 3]);
                            }
                        }
                        if (releaseCtx) releaseCtx(ctx);
                        if (colorSpace && releaseColorSpace) releaseColorSpace(colorSpace);
                        inspectMark("convert", inspectContentStartedNs);
                        inspectMark("presentBegin", inspectContentStartedNs);
                        HmRenderSurfaceResult pres {false, "unpresented"};
                        static const bool vkSwapchainEnabled = [] {
                            if (const char *flag = std::getenv("HM_CA_VK_SWAPCHAIN"); flag && flag[0])
                                return flag[0] != '0';
                            FILE *file = std::fopen("/data/storage/el2/base/files/harmonios-vk-swapchain", "r");
                            if (!file) return true;
                            int value = 1;
                            const bool parsed = std::fscanf(file, "%d", &value) == 1;
                            std::fclose(file);
                            return parsed ? value != 0 : true;
                        }();
                        if (!convertSnapshot && realResult == 0 && visible && vkSwapchainEnabled &&
                                hm_harmony_surface_is_visible() &&
                                hm_ca_renderer_present_current_target_to_swapchain(
                                    width, height, &hm_harmony_surface_present_vk_texture)) {
                            pres = {true, "vk-swapchain-presented"};
                        } else {
                            pres = hm_harmony_surface_present_layer_snapshot(pixels.data(), pixels.size(), width, height, width * 4);
                        }
                        inspectMark("present", inspectContentStartedNs);
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                            "hm_harmony_surface_present_bgra returned: success=%{public}d status=%{public}s",
                            pres.success ? 1 : 0, pres.status ? pres.status : "null");
                        // The snapshot fallback rasterizes the layer tree while
                        // SwiftUI is still installing glyph bitmaps and their
                        // tints. Measured on device: the accepted first frame
                        // can carry 180-degree-rotated letterforms and
                        // channel-swapped colours, and because the scene then
                        // goes idle that frame is never replaced. Ask for
                        // follow-up paints so the settled tree overwrites it.
                        if (pres.success && convertSnapshot &&
                                CurrentSession().scenePaints.load(std::memory_order_relaxed) == 0) {
                            CurrentSession().sceneNeedsFrame.store(true, std::memory_order_release);
                            hm_frame_schedule_arm_settle(CurrentSession().frameSchedule);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                                "First frame came from the snapshot fallback; scheduling settled repaints guest=%{public}llu",
                                (unsigned long long)CurrentSession().logicalPid);
                        }
                    } else {
                        activeProbe = prevProbe;
                        if (releaseCtx) releaseCtx(ctx);
                        if (colorSpace && releaseColorSpace) releaseColorSpace(colorSpace);
                        // A partial tree is diagnostic evidence of a render fault,
                        // never a valid SwiftUI frame. Keep the original fault and
                        // do not present/count the partially rasterized buffer.
                        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene",
                            "Layer rendering caught a signal; partial snapshot discarded");
                    }
                } else if (colorSpace && releaseColorSpace) {
                    releaseColorSpace(colorSpace);
                }
            }
        }
    }
}
#endif
} // namespace hm::probe
