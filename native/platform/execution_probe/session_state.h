#pragma once
#include "frame_schedule.h"
#include "webkit_bridge.h"
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <condition_variable>
#include <mutex>
#include <memory>
#include <deque>
#include <string>
#include <vector>
#include <pthread.h>
struct HmCacheImage;
struct HmProcess;
class HmDataPager;
namespace hm::probe { struct GuestTouchEvent; }
struct HmTouchQueue;
extern "C" HmTouchQueue *hm_touch_queue_create(void);
extern "C" void hm_touch_queue_destroy(HmTouchQueue *);
extern "C" bool hm_touch_queue_has_pending(const HmTouchQueue *);
extern "C" size_t hm_touch_queue_len(const HmTouchQueue *);
extern "C" void hm_touch_queue_push(HmTouchQueue *, hm::probe::GuestTouchEvent);
extern "C" bool hm_touch_queue_pop(HmTouchQueue *, hm::probe::GuestTouchEvent *);
extern "C" bool hm_touch_queue_front(HmTouchQueue *, hm::probe::GuestTouchEvent *);
extern "C" void hm_touch_queue_clear(HmTouchQueue *);
namespace hm::graphics { struct RendererSessionState; struct GuestSurfaceState; }
namespace hm::exec { class InterpretedCodeRegistry; }
class HmDataPager;
namespace hm::probe {
struct GuestWorkers;
struct GuestTouchEvent { int32_t type; int32_t pointerId; double x, y; uint64_t timestampNs; };
struct ActiveGuestTouch {
    bool active = false;
    int32_t pointerId = 0;
    void *touch = nullptr;
    double lastX = 0.0;
    double lastY = 0.0;
};
struct PointerInputState {
    bool active = false;
    bool moved = false;
    bool longPressSent = false;
    int32_t pointerId = 0;
    uint64_t downNs = 0;
    double downX = 0.0;
    double downY = 0.0;
    double lastX = 0.0;
    double lastY = 0.0;
};
struct GuestTextEvent { int32_t operation; std::string text; int32_t count; };
struct XpcServiceNameAudit {
    char name[256] {};
    uint8_t request[512] {}, vectors[48] {};
    size_t capturedSize = 0, fullSize = 0;
    uint32_t destination = 0, calls = 0;
    uint64_t arguments[8] {};
    uint64_t result = 0;
    bool inspector = false;
    bool dispatched = false;
};
// Guest-owned shared state, distinct from each host thread's trap/TLS evidence.
// Its owner must join all workers and detach UI callbacks before destruction.
struct GuestSessionState {
    GuestSessionState();
    ~GuestSessionState();
    GuestSessionState(const GuestSessionState &) = delete;
    GuestSessionState &operator=(const GuestSessionState &) = delete;
    std::unique_ptr<hm::graphics::RendererSessionState> renderer;
    std::unique_ptr<hm::graphics::GuestSurfaceState> surface;
    std::unique_ptr<hm::exec::InterpretedCodeRegistry> interpRegistry;
    HmFrameSchedule *const frameSchedule;
    const HmCacheImage * g_activeGuest {nullptr};
    uintptr_t g_guestBegin {0};
    uintptr_t g_guestEnd {0};
    HmProcess * g_activeProcess {nullptr};
    std::atomic<uint64_t> swiftVwtAddressBridges {0};
    std::atomic<uint64_t> guestConsoleMirrors {0};
    std::atomic<uint64_t> probeConsoleMirrors {0};
    std::atomic<uint64_t> g_establishedWindow {0};
    std::atomic<uint64_t> appCodeTrapCount {0};
    std::atomic<uint64_t> appCodeWitnessPc {0};
    std::atomic<uint64_t> dyldEntryNs {0};
    std::atomic<uint64_t> appEntryNs {0};
    std::atomic<uint64_t> entryWitnessTrapCount {0};
    std::atomic<bool> appleFramePresented {false};
    // iOS status bar state synced from UIViewController / UIApplication / Info.plist:
    // statusBarHidden: -1 unknown, 0 visible, 1 hidden
    // statusBarStyle:  -1 unknown, 0 default, 1 lightContent (#FFFFFF), 3 darkContent (#000000)
    // orientationMask: iOS UIInterfaceOrientationMask bitmask (0 unknown, 2 Portrait,
    //                  4 PortraitUpsideDown, 8 LandscapeRight, 16 LandscapeLeft)
    std::atomic<int32_t> statusBarHidden {-1};
    std::atomic<int32_t> statusBarStyle {-1};
    std::atomic<int32_t> orientationMask {0};
    std::atomic<bool> glesActive {false};
    std::atomic<uint64_t> lastMetalDirectPresentNs {0};
    std::atomic<bool> metalDirectBlockedByUiOverlay {false};
    std::atomic<void *> origLayerAddAnimationImp {nullptr};
    std::atomic<void *> origLayerRemoveAnimationImp {nullptr};
    std::atomic<void *> origWindowMakeKeyAndVisibleImp {nullptr};
    std::atomic<uint64_t> originalHoldActionImp {0};
    std::atomic<void *> hostCADisplay {nullptr};
    std::atomic<uint64_t> inputBreakpointRouteUntilNs {0};
    std::atomic<bool> guestSurfaceGeometryChanged {0};
    // Set when the design-compatibility Info.plist patch ran: UIKit then
    // never builds Liquid Glass layers, so per-layer filter stripping in
    // the render walk is dead work and is skipped.
    std::atomic<bool> designCompatActive {false};
    // Walk diagnostics for the dirty-rect decision (rate-limited logging).
    std::atomic<uint32_t> walkVisited {0};
    std::atomic<uint32_t> walkPresentation {0};
    std::atomic<uint32_t> walkMoved {0};
    std::atomic<uint32_t> walkRasterized {0};
    // Dirty-region decision telemetry: rects collected/merged, their pixel
    // area, and the verdict (0 none, 1 too large, 2 region render).
    std::atomic<uint32_t> dirtyRectsCollected {0};
    std::atomic<uint32_t> dirtyRectsMerged {0};
    std::atomic<uint64_t> dirtyAreaPixels {0};
    std::atomic<int> dirtyVerdict {0};
    std::atomic<uint64_t> sceneIdleSkips {0};
    // Set on the guest main thread when a runloop wake times out (mach_msg
    // with a deadline returning timed-out): the moment NSTimer callbacks
    // become due. The scene event hook arms a short countdown from it.
    std::atomic<bool> sceneRunloopWake {false};
    std::atomic<uint32_t> sceneRunloopWakeCountdown {0};
    std::atomic<uint64_t> sceneDisplayDriverPosts {0};
    // Last driver post the event callback acted on; see activityAdvanced.
    uint64_t sceneLastDriverPost {0};
    std::atomic<uint64_t> sceneWalkSkips {0};
    std::atomic<bool> sceneEventSourceReady {false};
    bool sceneEventInstallAttempted = false, sceneEventDispatching = false;
    bool sceneEventDeferred = false;
    std::atomic<bool> sceneFrameObserverReady {false}, sceneNeedsFrame {false};
    // Set whenever a new OHNativeWindow is attached or becomes visible in swapchain mode;
    // bypasses walk/idle skips until at least one complete frame has been presented to it.
    std::atomic<bool> guestSurfaceNeedsPresent {false};
    // A completed guest tap can change SwiftUI state without the hosting view
    // ever being told to lay out; consume this once on the next refresh.
    std::atomic<bool> guestTapCompleted {false};
    void *sceneFrameObserver = nullptr;
    uint64_t sceneLastTimerDelivery = 0;
    bool scenePainting = false;
    std::vector<uint8_t> sceneFramePixels;
    // Asynchronous present: the worker thread owns the memcpy into the
    // HarmonyOS graphic buffer and FlushBuffer (5-90ms when the compositor
    // stalls). The guest main thread hands over a full frame and returns;
    // depth is one frame (newest wins) so no backlog builds up.
    struct PresentSlot {
        std::mutex mutex;
        std::condition_variable ready;
        std::vector<uint8_t> buffer;
        uint32_t width = 0, height = 0;
        bool pending = false, stop = false, started = false;
        // Deferred-readback mode: the worker receives a retained texture
        // and does getBytes + present itself. textureBusy guards the single
        // CARenderer target texture against being re-rendered while the
        // worker still reads it.
        void *texture = nullptr;
        // Command buffer that carries the copy of the rendered frame. The
        // worker waits for it before it reads the pixels back, so the guest
        // main thread does not have to wait for the GPU.
        uint64_t commandBuffer = 0;
        std::atomic<bool> textureBusy {false};
        // Direct GPU-to-SharedBuffer readback pool: eliminates Texture::get_bytes
        // secondary queue submissions and intermediate CPU frame copies.
        struct PendingBufferFrame {
            uint64_t buffer = 0;
            uint64_t commandBuffer = 0;
            uint32_t width = 0, height = 0, stride = 0;
        };
        std::deque<PendingBufferFrame> bufferQueue;
        std::vector<uint64_t> freeReadbackBuffers;
        uint32_t poolWidth = 0, poolHeight = 0, poolStride = 0, poolAllocated = 0;
        std::condition_variable spaceReady;
        // Double-buffer the deferred path: one texture may still be read
        // back while the main thread renders the next frame into the other
        // CARenderer target. depth counts textures handed over but not yet
        // released; inFlight counts renders whose readback is not done.
        std::atomic<unsigned> inFlight {0};
        // Full render job: the worker owns beginFrame/render/endFrame (under
        // a CATransaction lock) plus readback and present, so the guest main
        // thread only walks the tree and commits the transaction.
        void *renderLayer = nullptr;   // retained root layer
        uint32_t renderWidth = 0, renderHeight = 0;
        double renderLogicalWidth = 0, renderLogicalHeight = 0;
        bool renderJob = false;
        std::atomic<uint64_t> renderJobs {0};
        pthread_t thread {};
        std::atomic<uint64_t> submitted {0};
        std::atomic<uint64_t> completed {0};
        std::atomic<uint64_t> dropped {0};
        std::atomic<uint64_t> failures {0};
    };
    PresentSlot presentSlot;
    std::atomic<uint64_t> scenePaints {0}, scenePaintFailures {0}, sceneLayerAudits {0};
    std::atomic<uint64_t> lastPaintEndNs {0};
    std::atomic<uint64_t> lastUpdatePhase2Ns {0};
    void *sceneEventPortObject = nullptr, *sceneEventSource = nullptr;
    // The connected UIKit scene owns this FBS scene. Access only on the guest root.
    void *sceneVisibilityTarget = nullptr;
    bool scenePublishedVisible = false;
    std::atomic<uint64_t> sceneEventCallbacks {0}, sceneEventWrongOwner {0};
    std::atomic<bool> appCodeExecuted {0};
    std::atomic<bool> applicationEstablished {0};
    std::atomic<bool> guestTextFocused {false};
    // The guest root thread owns the retained UIKit object. Other threads
    // communicate only through the bounded event queue and focus flag.
    void *guestTextTarget = nullptr;
    bool guestTextTargetFromFirstResponder = false;
    // Guest-root-owned text editing state (cursor, selection, overlays, actions menu).
    void *dismissedTextTarget = nullptr;
    uint64_t textCursorOffset = 0;
    uint64_t textSelectStart = 0;
    uint64_t textSelectEnd = 0;
    bool textTouchActive = false;
    bool textTouchWasFocused = false;
    bool textCursorDragging = false;
    uint64_t textTouchDownNs = 0;
    double textTouchDownX = 0.0, textTouchDownY = 0.0;
    void *textCaretView = nullptr;
    void *textCaretHandleView = nullptr;
    void *textSelectionView = nullptr;
    void *textMenuView = nullptr;
    void *textMenuSlotViews[4] {};
    int32_t textMenuActions[4] {};
    int32_t textMenuActionCount = 0;
    int32_t textMenuPressedIndex = -1;
    double textMenuX = 0.0, textMenuY = 0.0, textMenuW = 0.0, textMenuH = 0.0;
    std::mutex guestTextMutex;
    std::deque<GuestTextEvent> guestTextEvents;
    WebViewBridgeState webViewBridge;
    std::atomic<bool> caRendererProbeAttempted {0};
    std::atomic<bool> g_swiftUIRedLayerReady {0};
    std::atomic<int32_t> interfaceStyle {0};
    std::atomic<double> g_safeTop {0};
    std::atomic<double> g_safeLeft {0};
    std::atomic<double> g_safeBottom {0};
    std::atomic<double> g_safeRight {0};
    std::atomic<bool> guestSafeAreaDirty {false};
    std::atomic<double> hostSurfacePixelRatio {1};
    uint64_t g_rsBootstrapSlot {0};
    uint64_t g_rsTaskPortSlot {0};
    uint64_t g_rsEarlyByte {0};
    uint64_t g_rsEarlyGlobal {0};
    uint64_t g_rs3544 {0};
    uint64_t g_rsBssFlag {0};
    uint64_t g_rsLookUpFn {0};
    uint64_t g_libxpcPage {0};
    uint64_t g_libxpcInnerSend {0};
    std::atomic<uint64_t> rootTid {0},sampleCount {0},samplePc {0},sampleLr {0},sampleSp {0},sampleFp {0},sampleMask {0};
    std::atomic<uint64_t> sampleFrames[16] {};
    std::atomic<unsigned> sampleFrameCount {0};
    std::atomic<uint64_t> sampleSequence {0};
    std::atomic<uint64_t> lastFaultLoaded {0};
    std::atomic<const char *> lastPagerError {""};
    // Cumulative pager-fault accounting for the guest SIGSEGV/SIGBUS data
    // path. The per-thread ProbeSignal entry log caps at 50, so during a
    // trap storm these counters are the only durable record of the fault
    // stream. Fault addresses are stored as guest-base-relative offsets in
    // a small distinct-value table so the storm's read targets can be
    // classified offline against the cache image map (dyld fixup chains
    // vs elsewhere) without hardcoding image bounds in the signal path.
    std::atomic<uint64_t> dataFaultRequests {0}, dataFaultLoaded {0}, dataFaultFailed {0};
    std::atomic<uint64_t> dataFaultAddressOffsets[16] {};
    std::atomic<uint64_t> dataFaultAddressHits[16] {};
    std::atomic<unsigned> dataFaultAddressCount {0};
    std::atomic<uint64_t> dataFaultAddressOverflow {0}, lastFaultAddressOffset {0};
    // Boot faults thousands of distinct pages once each, filling the table
    // before any interaction. Arm it at first touch so the table describes
    // the touch-triggered phase (the storm) only.
    std::atomic<bool> dataFaultTableArmed {false};
    // Trap-site offsets for the touch-triggered phase, cleared together with
    // the fault table at first touch. Distinct storm sites otherwise hide
    // behind boot traffic and the per-thread entry log cap.
    std::atomic<uint64_t> trapSiteOffsets[64] {};
    std::atomic<uint64_t> trapSiteHits[64] {};
    std::atomic<unsigned> trapSiteCount {0};
    // TLS fast-path accounting for traps handled without the gate guard and
    // trace record.
    std::atomic<uint64_t> tlsFastTraps {0};
    // Display-query probe: one-shot guard (QuartzCore CASGetDisplays).
    bool displayQueryProbeAttempted = false;
    uint64_t velocitySampleOriginal = 0;
    uint64_t displayLinkCreateOriginal = 0;
    void *cachedCADisplay = nullptr;
    uint64_t displayLinkAddOriginal = 0;
    uint64_t displayLinkRemoveOriginal = 0;
    uint64_t displayLinkSetPausedOriginal = 0;
    uint64_t displayLinkInvalidateOriginal = 0;
    uint64_t displayLinkDeallocOriginal = 0;
    uint64_t displayLinkTimestampOriginal = 0;
    uint64_t displayLinkTargetTimestampOriginal = 0;
    uint64_t displayLinkDurationOriginal = 0;
    uint64_t appStateOriginal = 0;
    uint64_t sceneActivationStateOriginal = 0;
    std::atomic<bool> sceneActivatedReady {false};
    bool sceneActivatedPosted = false;
    uint64_t lastDisplayLinkTickNs = 0;
    double (*caCurrentMediaTimeFn)() = nullptr;
    struct DisplayLinkEntry {
        void *link = nullptr;
        void *target = nullptr;
        void *selector = nullptr;
        bool addedToMainRunLoop = false;
        bool paused = false;
        bool invalidated = false;
        bool ownsTarget = false;
        double timestamp = 0.0;
        double targetTimestamp = 0.0;
        double duration = 1.0 / 120.0;
    };
    std::mutex displayLinksMutex;
    std::unordered_map<void *, DisplayLinkEntry> displayLinks;
    bool sceneUpdateProbeAttempted = false;
    uint64_t sceneUpdatePhaseHits[3] {};
    bool sceneUpdatePaintedAfterInput = false;
#ifdef HM_CA_HOLD_EVENT_PROBE
    void *sceneHoldFrameTouch = nullptr;
#endif
    std::atomic<uint64_t> velocitySampleCount {0};
    std::atomic<uint64_t> signalCount {0},lastSignalPc {0},lastSignalLr {0},lastSignalAddress {0},lastSignalNumber {0};
    std::atomic<GuestWorkers *> g_activeWorkers {nullptr};
    XpcServiceNameAudit xpcServiceNames[32] {};
    size_t xpcServiceNameCount=0, xpcServiceNameDropped=0;
    uint64_t logicalPid=0;
    uint32_t diagnosticTimeoutSeconds=180;
    std::atomic<bool> stopRequested {false};
    std::mutex executionMutex;
    pthread_mutex_t guestGate = PTHREAD_MUTEX_INITIALIZER;
    std::atomic<uint64_t> guestGateOwnerTid {0};
    // Serializes process wakeup with scene source registration. The FIFO and
    // pending flag live in the Rust-owned per-session queue.
    std::mutex sceneEventMutex;
    HmTouchQueue *guestTouchQueue;
    // Stationary touch-move filter (protected by sceneEventMutex): real touch
    // hardware emits TouchMove every ~16 ms even with 0 pt movement during a
    // tap, wasting ~50+ ms and breaking short-tap coalescing.
    bool touchActive = false;
    bool touchMoved = false;
    bool touchLongPressSent = false;
    uint64_t touchDownNs = 0;
    double touchDownX = 0.0, touchDownY = 0.0;
    double touchLastX = 0.0, touchLastY = 0.0;
    // Passive x18 guest-TSD invariant telemetry (for zero-trap TLS readiness).
    struct X18Mismatch {
        uint64_t pc = 0, lr = 0, got = 0, expected = 0;
    };
    std::atomic<uint64_t> tlsX18Matches {0};
    std::atomic<uint64_t> tlsX18Mismatches {0};
    std::atomic<uint64_t> tlsX18LoggedMismatches {0};
    X18Mismatch tlsX18MismatchLog[8] {};
    bool renderServerAttempted=false;
    unsigned renderServerEnsureCalls=0;
    uint64_t renderWatchTraps=0;
    uint32_t renderLastToken=0;
    bool renderWatchInit=false,renderWatchArmed=false,renderLoggedBootstrap=false,renderLoggedTask=false;
    void *persistentTouch=nullptr;
    static constexpr size_t kMaxActiveTouches = 12;
    ActiveGuestTouch activeTouches[kMaxActiveTouches] {};
    PointerInputState pointerStates[kMaxActiveTouches] {};
    void *(*g_orig_systemFontOfSize)(void *,void *,double)=nullptr;
    void *(*g_orig_systemFontOfSizeWeight)(void *,void *,double,double)=nullptr;
    void *(*g_orig_fontWithNameSize)(void *,void *,void *,double)=nullptr;
    void *(*g_orig_fontWithDescriptorSize)(void *,void *,void *,double)=nullptr;
    void *(*g_orig_monospacedSystemFontOfSizeWeight)(void *,void *,double,double)=nullptr;
    void *(*g_orig_preferredLanguages)(void *,void *)=nullptr;
    void *(*g_orig_preferredLanguagesForCurrentUser)(void *,void *,bool)=nullptr;
    bool fontsRegistered=false;
    uint64_t previousExceptionPreprocessor=0;
    bool exceptionObserverInstalled=false;
    std::mutex exceptionMutex;
    std::string lastExceptionName;
    std::string lastExceptionReason;
    std::string lastExceptionFrames;
    uint64_t lastExceptionTimestampNs=0;
    // Cached ObjC runtime symbols for async-signal-safe stub recovery & formatters.
    std::atomic<uint64_t> cachedObjcMsgSend {0};
    std::atomic<int64_t> activeRootSyscall {0};
    std::atomic<uint64_t> activeRootPc {0};
    std::atomic<uint64_t> activeRootLr {0};
    std::atomic<uint64_t> activeRootFp {0};
    std::atomic<uint64_t> activeRootArg0 {0};
    std::atomic<uint64_t> activeRootArg1 {0};
    struct ActiveWorkerSnap {
        std::atomic<int64_t> syscall {0};
        std::atomic<uint64_t> workloop {0};
        std::atomic<uint64_t> pc {0};
        std::atomic<uint64_t> lr {0};
        std::atomic<uint64_t> fp {0};
    } activeWorkers[64], activeDynamic[16];
    std::atomic<uint64_t> cachedSelValueWithBytesObjCType {0};
    std::atomic<uint64_t> cachedSelObjCType {0};
    std::atomic<uint64_t> cachedSelGetValueSize {0};
    std::atomic<uint64_t> origDateFormatterStringFromDate {0};
    std::atomic<uint64_t> origDateFormatterLocalizedString {0};
    std::atomic<uint64_t> origContainerUrlForGroup {0};
    std::atomic<uint64_t> origCreateDirectoryAtURL {0};
    std::atomic<uint64_t> origAnimatorFinishAtPosition {0};
    std::atomic<uint64_t> origFbsSettingsDisplayConfig {0};
    std::atomic<uint64_t> origFbsMonitorMainConfig {0};
    std::atomic<uint64_t> origCIInitWithOptions {0};
    std::atomic<uint64_t> cachedHostDisplayConfig {0};
    std::atomic<bool> earlyRuntimeHooksInstalled {false};
    std::atomic<bool> simNeedsMetalDevice {false};
    std::atomic<bool> simMetalDeviceRegistered {false};
    std::atomic<bool> simDisableIconGlass {false};
    std::atomic<bool> simEnableGlassAndCorners {false};
    std::atomic<uint32_t> profileFlags {0};
    std::atomic<bool> simExceptionObserverAttempted {false};
    std::atomic<uint64_t> appleHidDeliveryManager {0};
    std::atomic<uint64_t> appleHidObserverServer {0};
    std::atomic<uint64_t> appleHidManagerServer {0};
    std::atomic<uint64_t> appleHidOriginalEndpointImp {0};
    std::atomic<uint64_t> appleHidObserverProvider {0};
    std::atomic<uint64_t> appleHidDomainRegistration {0};
    std::atomic<uint64_t> appleHidDomainActivation {0};
    bool appleHidSetupFaulted=false,bksDeliveryProbeFaulted=false;
    bool fbsMethodsDumped=false,sceneConnectionMethodsDumped=false;
    bool hostingMethodsDumped=false,symbolClassesDumped=false,bitmapFormatProbeDone=false;
    // Virtual Process Model (VPM): headless daemon / .appex virtual processes
    // run on background threads without an OHNativeWindow and publish any
    // offscreen CAContext frames into CaContextRegistry for CALayerHost.
    std::atomic<bool> headless {false};
    std::atomic<uint32_t> workqueueWorkerCount {0};
    std::atomic<bool> isWidgetExtension {false};
    std::atomic<bool> widgetExtListenerStarted {false};
    std::atomic<bool> widgetExtMainCalled {false};
    std::atomic<bool> widgetExtDirectStart {false};
    std::atomic<bool> widgetExtAwaitReplyDrain {false};
    std::atomic<uint64_t> widgetExtRunnerObj {0};
    std::atomic<uint64_t> widgetExtServerObj {0};
    std::atomic<uint64_t> widgetExtListenerObj {0};
    std::atomic<uint64_t> widgetExtDelegateObj {0};
    std::atomic<bool> enteredUIApplicationMain {false};
    std::atomic<bool> syntheticDidFinishLaunchingDone {false};
    std::atomic<uint32_t> publishedContextId {0};
    // Single-surface Simulator Mode: when true, detaching the shared XComponent
    // surface during foreground virtual-process switching suspends rendering
    // without terminating/reclaiming the virtual process.
    std::atomic<bool> hostedInSimulator {false};
    // launchd + backboardd + SpringBoard user space running as VPM threads on a single XComponent):
    std::atomic<bool> fullSimulatorProcess {false};
    uint32_t parentLogicalPid = 1;
    std::vector<std::string> customArgv;
    std::vector<std::string> customEnvp;
    bool execReplaced = false;
    // Same-VA Time-Shared Cache Slot binding (-1 = dedicated slot).
    int timeSharedSlot = -1;
    ::HmDataPager *timeSharedPager = nullptr;

};
GuestSessionState &CurrentSession() noexcept;
// Legacy callers without a session retain the previous single-App behavior.
GuestSessionState &LegacySession() noexcept;
// Switch scopes with no execution gate held, or select the same session.
// Signal reads use already initialized TLS and perform no host allocation.
class GuestSessionScope {
public:
    explicit GuestSessionScope(GuestSessionState &session) noexcept;
    ~GuestSessionScope();
    GuestSessionScope(const GuestSessionScope &)=delete;
    GuestSessionScope &operator=(const GuestSessionScope &)=delete;
private:
    GuestSessionState *previous_;
};
void SetSessionProcess(HmProcess *process);
bool DispatchSessionTouch(GuestSessionState &,int32_t type,double x,double y,int32_t pointerId=0);
void CancelGuestSession(GuestSessionState &);
extern thread_local bool guestGateHeld;
extern "C" void GuestWaitLeave();
extern "C" void GuestWaitEnter();
extern "C" void DarwinWaitLeave();
extern "C" void DarwinWaitEnter();
} // namespace hm::probe
