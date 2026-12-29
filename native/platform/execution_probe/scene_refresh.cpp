// Minimal VPM scene observer for Harmonios.
// With `CA_DISABLE_COMPUTE_BLUR=1`, `CA_DISABLE_BACKDROP_COMPUTE=1`, `RB_DISABLE_GPU=1`,
// and `metal2vulkan` in-place attachment reads, Core Animation renders native iOS blur,
// Liquid Glass, widgets, and SwiftUI apps directly on Vulkan without hijacking layers.

#include "internal.h"
#include "scene.h"
#include "../vpm_simulator.h"
#include "hm_log.h"

namespace hm::probe {

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
namespace {

void SpringBoardOpenAppTimerCallback(void *, void *)
{
    if (!hm_ios_simulator_has_pending_open_app()) return;
    std::string bundleId;
    if (!hm_ios_simulator_take_pending_open_app(bundleId) || bundleId.empty()) return;

    GuestX18Guard x18Guard;
    auto *previousProbe = activeProbe;
    const bool previousInspecting = inspectingUiSnapshot;
    sigjmp_buf openJump;
    if (sigsetjmp(openJump, 1) == 0) {
        activeProbe = &openJump;
        inspectingUiSnapshot = true;

        GuestSceneCalls calls;
        void *strCls = calls.getClass("NSString");
        void *nsBid = strCls
            ? calls.callObjects(strCls, "stringWithUTF8String:", const_cast<char *>(bundleId.c_str()))
            : nullptr;
        bool lsOk = false;
        bool uiOk = false;
        const bool isUrl = bundleId.find("://") != std::string::npos;
        if (nsBid && isUrl) {
            void *urlCls = calls.getClass("NSURL");
            void *nsUrl = urlCls ? calls.callObjects(urlCls, "URLWithString:", nsBid) : nullptr;
            if (nsUrl) {
                void *lsCls = calls.getClass("LSApplicationWorkspace");
                void *ws = lsCls ? calls.callObjects(lsCls, "defaultWorkspace") : nullptr;
                if (ws) {
                    using OpenUrlCfgFn = void (*)(void *, void *, void *, void *, void *);
                    void *sel = calls.selector("openURL:configuration:completionHandler:");
                    void *imp = calls.lookup(ws, "openURL:configuration:completionHandler:");
                    if (sel && imp) {
                        SyncCurrentGuestX18();
                        reinterpret_cast<OpenUrlCfgFn>(imp)(ws, sel, nsUrl, nullptr, nullptr);
                        lsOk = true;
                    }
                }
            }
        } else if (nsBid) {
            using OpenByIdFn = uint8_t (*)(void *, void *, void *);
            void *lsCls = calls.getClass("LSApplicationWorkspace");
            void *ws = lsCls ? calls.callObjects(lsCls, "defaultWorkspace") : nullptr;
            if (ws) {
                void *sel = calls.selector("openApplicationWithBundleID:");
                void *imp = calls.lookup(ws, "openApplicationWithBundleID:");
                if (sel && imp) {
                    SyncCurrentGuestX18();
                    lsOk = reinterpret_cast<OpenByIdFn>(imp)(ws, sel, nsBid) != 0;
                }
            }
            if (!lsOk) {
                using LaunchSuspFn = uint8_t (*)(void *, void *, void *, uint8_t);
                void *uiCls = calls.getClass("UIApplication");
                void *app = uiCls ? calls.callObjects(uiCls, "sharedApplication") : nullptr;
                if (app) {
                    void *sel = calls.selector("launchApplicationWithIdentifier:suspended:");
                    void *imp = calls.lookup(app, "launchApplicationWithIdentifier:suspended:");
                    if (sel && imp) {
                        SyncCurrentGuestX18();
                        uiOk = reinterpret_cast<LaunchSuspFn>(imp)(app, sel, nsBid, 0) != 0;
                    }
                }
            }
        }
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "SpringBoard openApp target=%{public}s url=%{public}d lsOk=%{public}d uiOk=%{public}d",
            bundleId.c_str(), isUrl ? 1 : 0, lsOk ? 1 : 0, uiOk ? 1 : 0);
    } else {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
            "SpringBoard openApp faulted bundleId=%{public}s", bundleId.c_str());
    }
    activeProbe = previousProbe;
    inspectingUiSnapshot = previousInspecting;
}

} // namespace

void InstallVpmGlassAndCornerObserver()
{
    if (CurrentSession().customArgv.empty() ||
        (CurrentSession().customArgv[0].find("SpringBoard") == std::string::npos &&
         CurrentSession().customArgv[0].find("Carousel") == std::string::npos)) {
        return;
    }
    using Dlsym = void *(*)(void *, const char *);
    const auto dlsym = reinterpret_cast<Dlsym>(GuestObjcRuntimeSymbol("_dlsym"));
    if (!dlsym) return;
    const auto symbol = [&](const char *name) {
        SyncCurrentGuestX18();
        return dlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), name);
    };
    using GetLoopFn = void *(*)();
    using GetTimeFn = double (*)();
    using TimerCb = void (*)(void *, void *);
    using CreateTimerFn = void *(*)(void *, double, double, uint64_t, int64_t, TimerCb, void *);
    using AddTimerFn = void (*)(void *, void *, void *);

    const auto getMain = reinterpret_cast<GetLoopFn>(symbol("CFRunLoopGetMain"));
    const auto getTime = reinterpret_cast<GetTimeFn>(symbol("CFAbsoluteTimeGetCurrent"));
    const auto createTimer = reinterpret_cast<CreateTimerFn>(symbol("CFRunLoopTimerCreate"));
    const auto addTimer = reinterpret_cast<AddTimerFn>(symbol("CFRunLoopAddTimer"));
    auto *commonModes = static_cast<void **>(symbol("kCFRunLoopCommonModes"));
    if (!getMain || !getTime || !createTimer || !addTimer || !commonModes || !*commonModes) {
        return;
    }
    SyncCurrentGuestX18();
    void *mainLoop = getMain();
    if (!mainLoop) return;
    SyncCurrentGuestX18();
    const double now = getTime();
    const auto signedCb = reinterpret_cast<TimerCb>(hm_pac_sign_pointer(
        reinterpret_cast<uint64_t>(&SpringBoardOpenAppTimerCallback), 0, 0));
    SyncCurrentGuestX18();
    void *timer = createTimer(nullptr, now + 0.25, 0.2, 0, 0, signedCb, nullptr);
    if (!timer) return;
    SyncCurrentGuestX18();
    addTimer(mainLoop, timer, *commonModes);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
        "Installed SpringBoard VPM openApp RunLoop timer on pid=%{public}llu",
        static_cast<unsigned long long>(CurrentSession().logicalPid));
}
#endif

void StopPresentWorker(GuestSessionState &) {}
bool GuestSceneCalls::RefreshEstablishedWindow() { return false; }
bool PrepareGuestImageLayer(GuestSceneCalls &, void *) { return false; }
bool RememberPreparedGuestImage(GuestSceneCalls &, void *, void *) { return false; }

} // namespace hm::probe
