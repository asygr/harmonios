#pragma once
#include "signal_router.h"

#include "../execution_probe.h"
#include "harmonios.h"
#include "cache_image.h"
#include "signed_guest_view.h"
#include "session_state.h"
#include "hm_log.h"
#include <dlfcn.h>
#include <sstream>
#include <cstdio>
#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <fstream>
#include <mutex>
#include <setjmp.h>
#include <signal.h>
#include <sys/mman.h>
#include <unistd.h>
#include <vector>
#include <ucontext.h>
#include <time.h>
#include <atomic>
#include <algorithm>
#include <thread>
#include <chrono>
#include <condition_variable>
#include <deque>
#include <pthread.h>
extern "C" uint32_t hm_process_core_animation_port(void *process);
extern "C" uint32_t hm_process_port_rights(HmProcess *process, uint32_t name);
extern "C" void hm_process_set_touch_pending(HmProcess *, bool);
extern "C" bool hm_process_register_scene_port(const HmProcess *, uint32_t);
extern "C" bool hm_process_post_scene_event(const HmProcess *);
extern "C" uint64_t hm_process_timer_delivery_count(const HmProcess *);

#if defined(__aarch64__)
extern "C" int hm_enter_guest_stack(void *entry, void *stack, const void *header);
extern "C" void hm_enter_workqueue_thread(void *, void *, void *, uint64_t, void *, void *, uint64_t, uint64_t);
extern "C" void hm_enter_guest_state(const HmDynamicThreadState *state);
extern "C" int hm_enter_apple_dyld(void *entry, void *stack);
extern "C" void hm_process_set_vm_reallocate(HmProcess *, decltype(&hm_guest_vm_reallocate));
extern "C" uint64_t hm_process_next_machport_workloop(const HmProcess *);
extern "C" bool hm_process_pop_machport_event(const HmProcess *, uint64_t, uint8_t *);
extern "C" bool hm_process_pop_machport_event_with_data(
    const HmProcess *, uint64_t, uint8_t *, uint64_t, uint64_t, uint64_t *);
extern "C" bool hm_process_next_manager_event(const HmProcess *);
extern "C" bool hm_process_pop_manager_event(const HmProcess *, uint8_t *);
extern "C" bool hm_process_pop_manager_event_with_data(
    const HmProcess *, uint8_t *, uint64_t, uint64_t, uint64_t *);
extern "C" void hm_process_finish_manager(const HmProcess *);
extern "C" void hm_process_finish_timer(const HmProcess *);
extern "C" void hm_process_finish_bsdthread(
    HmProcess *, uint32_t, uint64_t, uint64_t, uint32_t, uint32_t);
extern "C" void hm_scene_trampoline();
extern "C" uint64_t hm_scene_probe_from_guest();
extern "C" uint64_t hm_darwin_debug_port(void *, uint32_t);
extern "C" uint64_t hm_darwin_debug_timer_deadline(void *, uint32_t, uint32_t);
extern "C" uint32_t hm_darwin_debug_iokit_open(void *);
extern "C" int hm_boot_stack_probe_entry();
extern "C" uint64_t hm_hardware_pac_sign_pointer(uint64_t pointer, uint64_t modifier, uint32_t key) asm("hm_pac_sign_pointer");
extern "C" uint64_t hm_pac_strip_instruction(uint64_t pointer);
extern "C" uint64_t hm_pac_strip_data(uint64_t pointer);
extern "C" uint64_t hm_hardware_pac_auth_function(uint64_t pointer) asm("hm_pac_auth_function");
inline uint64_t hm_pac_sign_pointer(uint64_t pointer, uint64_t modifier, uint32_t key)
{
    return hm_guest_sign_pointer(pointer, modifier, key);
}
inline uint64_t hm_pac_auth_function(uint64_t pointer)
{
    return hm_guest_pac_is_stripped() ? hm_pac_strip_instruction(pointer) : hm_hardware_pac_auth_function(pointer);
}
inline void hm_set_guest_x18(uint64_t tsd) noexcept
{
    if (tsd) asm volatile("mov x18, %0" :: "r"(tsd));
}
inline uint64_t hm_read_guest_x18() noexcept
{
    uint64_t value = 0;
    asm volatile("mov %0, x18" : "=r"(value));
    return value;
}
inline void hm_write_guest_x18_data_delta(uint64_t tsd, int64_t dataDelta,
    uint16_t offset = kSharedTextDataDeltaOffset) noexcept
{
    if (tsd && (tsd & 7ULL) == 0 && offset <= 32760 && (offset & 7U) == 0) {
        *reinterpret_cast<int64_t *>(static_cast<uintptr_t>(tsd) + offset) = dataDelta;
    }
}
inline void hm_write_guest_x18_shared_text_slots(uint64_t tsd, const HmCacheImage *cache) noexcept
{
    if (!cache || !cache->sharedTextMode || !tsd || (tsd & 7ULL) != 0) return;
    const uint16_t off = cache->tlsDeltaX18Offset
        ? cache->tlsDeltaX18Offset : kSharedTextDataDeltaOffset;
    hm_write_guest_x18_data_delta(tsd, cache->dataDelta, off);
    // Adjacent TSD slots (506..509, 511) for Shared-TEXT RelativeDirectPointer & dyld normalization:
    //   0x0fd0: &hm_shared_text_compact_to_nominal_ptr,
    //   0x0fd8: firstPrivateNominal, 0x0fe0: privateNominalSpan,
    //   0x0fe8: const HmCacheImage*, 0x0ff8: &hm_shared_text_translate_ptr
    auto *base = reinterpret_cast<uint8_t *>(static_cast<uintptr_t>(tsd));
    *reinterpret_cast<uint64_t *>(base + 0x0fd0) =
        reinterpret_cast<uintptr_t>(&hm_shared_text_compact_to_nominal_ptr);
    *reinterpret_cast<uint64_t *>(base + 0x0fd8) = cache->sharedTextPrivateNominalStart;
    *reinterpret_cast<uint64_t *>(base + 0x0fe0) = cache->sharedTextPrivateNominalSpan;
    *reinterpret_cast<uint64_t *>(base + 0x0fe8) = reinterpret_cast<uintptr_t>(cache);
    *reinterpret_cast<uint64_t *>(base + 0x0ff8) =
        reinterpret_cast<uintptr_t>(&hm_shared_text_translate_ptr);
}
inline uint64_t hm_bootstrap_shared_text_tsd_page() noexcept
{
    // Early bootstrap TSD page used before libsystem_pthread calls
    // thread_set_tsd_base, ensuring [x18, #0x0ff0] is always readable.
    struct alignas(0x1000) BootstrapTsdPage {
        uint8_t bytes[0x2000];
    };
    static thread_local BootstrapTsdPage tBootstrapTsd {};
    return reinterpret_cast<uintptr_t>(tBootstrapTsd.bytes);
}
inline void hm_sync_guest_x18_with_data_delta(uint64_t tsd, const HmCacheImage *cache) noexcept
{
    if (cache && cache->sharedTextMode) {
        if (!tsd) tsd = hm_bootstrap_shared_text_tsd_page();
        hm_write_guest_x18_shared_text_slots(tsd, cache);
        hm_set_guest_x18(tsd);
        return;
    }
    if (tsd) hm_set_guest_x18(tsd);
}
#endif

static_assert(sizeof(HmDynamicThreadState) == 272, "ARM_THREAD_STATE64 ABI");
static_assert(sizeof(HmDynamicThreadStart) == 288, "dynamic thread start ABI");
static_assert(offsetof(HmDynamicThreadStart, state) == 16, "dynamic thread state offset");

// Private implementation boundary. Keep the public ABI in execution_probe.h.
namespace hm::probe {

// Safe-area state is also called by the NAPI bridge on non-ARM targets.

struct TrapRecord {
    uint64_t sequence;
    uint64_t tsUs;
    int64_t number;
    uintptr_t pc;
    uintptr_t caller;
    uint64_t arguments[8];
    uint64_t indirect;
    uint64_t result[2];
    uint32_t remotePort;
    uint32_t replyPort;
    uint32_t msgId;
    bool dispatched;
};

struct ThreadCallAudit {
    int64_t number = 0;
    uint64_t opcode = 0, count = 0, arguments[8] {}, result = 0;
};

struct KeventCallAudit {
    uint64_t workloop = 0;
    uint64_t syscallFlags = 0;
    uint64_t words[9] {};
    bool scene = false;
    bool delivery = false;
};

struct UiSnapshot {
    uint64_t valueWitnessStored = 0;
    uint64_t valueWitnessExpected = 0;
    uint32_t valueWitnessAdaptations = 0;
    uint32_t localConformanceAdaptations = 0;
    bool inspected = false;
    int signal = 0;
    uint64_t faultPc = 0;
    uint64_t faultAddress = 0;
    uint64_t faultLr = 0;
    uint64_t faultArguments[8] {};
    uint64_t faultRegisters[31] {};
    uint8_t faultFrameBytes[192] {};
    bool capturedFrameBytes = false;
    uint64_t faultFrames[16] {};
    size_t faultFrameCount = 0;
    uint64_t traps = 0;
    int64_t lastSyscall = 0;
    TrapRecord trace[64] {};
    size_t traceCount = 0, traceNext = 0;
    char console[2048] {};
    char abortReason[512] {};
    char exceptionName[128] {}, exceptionReason[768] {};
    uint8_t machSendRequest[4096] {}, machSendVectors[48] {};
    size_t machSendRequestSize = 0;
    bool capturedSendVectors = false;
    uint64_t exceptionObject = 0, exceptionFrames[16] {};
    size_t exceptionFrameCount = 0;
    size_t consoleSize = 0;
    bool faulted = false;
    uint64_t application = 0;
    uint64_t windows = 0;
    uint64_t windowCount = 0;
    uint64_t window = 0;
    uint64_t windowScene = 0;
    uint64_t rootViewController = 0;
    uint64_t rootView = 0;
    uint64_t appleHidServer = 0;
    bool appleHidServerAttempted = false;
    bool appleHidServerActivated = false;
    uint64_t layer = 0;
    uint64_t sublayers = 0;
    uint64_t sublayerCount = 0;
    uint64_t sfsymbolImage = 0;
    uint32_t stage = 0;
    uint32_t failureStage = 0;
    uint32_t applicationSelectorMask = 0;
    uint32_t delegateSelectorMask = 0;
    uint64_t delegate = 0;
    uint64_t sceneSession = 0;
    uint64_t sceneConfiguration = 0;
    uint64_t sceneSpecification = 0;
    uint64_t fbsScene = 0;
    uint64_t workspaceFuture = 0;
    uint64_t workspaceResult = 0;
    uint64_t workspaceFaultPc = 0;
    bool sceneFromWorkspace = false;
    uint64_t connectionOptions = 0;
    uint64_t connectionContext = 0;
    uint64_t uiScene = 0;
    uint64_t sceneDelegate = 0;
    bool sceneContextRequired = false;
    bool sceneRequested = false;
    bool attempted = false;
    uint32_t retryCount = 0;
};

struct UnsupportedCall { int64_t number; uint64_t arguments[8]; uint64_t result; bool delivered; uint64_t count; char path[512]; };



extern std::mutex probeMutex;
extern thread_local sigjmp_buf * activeProbe;
extern thread_local volatile sig_atomic_t caughtSignal;
extern thread_local HmProcess * activeProcess;
extern thread_local uintptr_t guestBegin;
extern thread_local uintptr_t guestEnd;
extern thread_local uintptr_t bootstrapBegin;
extern thread_local uintptr_t bootstrapEnd;
extern thread_local std::atomic<uint64_t> trapCount;
extern thread_local std::atomic<uint64_t> directCallCount;
extern thread_local bool cancelledByScheduler;
extern thread_local bool sceneBootstrapAttempted;
extern thread_local uint64_t sceneRetryAfterNs;
extern thread_local uint64_t sceneResumePc;
extern thread_local bool earlyHooksPending;
extern thread_local bool simMetalRegisterPending;
extern thread_local bool simExceptionObserverPending;
extern thread_local bool probeDrainPending;
extern thread_local uint64_t idleMachReceiveCount;
extern thread_local uint32_t lastIdleMachReceivePort;
extern thread_local uint64_t lastIdleTrapCount;
extern thread_local bool lastIdleGuestWorker;
extern thread_local bool lastIdleAppCodeExecuted;
extern thread_local bool stopUnknownSyscall;
extern thread_local bool unsupportedDarwinCall;
extern thread_local uint64_t faultPc;
extern thread_local uint64_t faultAddress;
extern thread_local uint64_t faultLr;
extern thread_local uint64_t faultSp;
extern thread_local uint8_t faultStackBytes[32];
extern thread_local bool capturedFaultStack;
extern thread_local uint8_t faultPcBytes[16];
extern thread_local bool capturedFaultPc;
extern thread_local int64_t lastSyscall;
extern thread_local int64_t dispatchingCall;
extern thread_local uint64_t dispatchingArguments[8];
extern thread_local int64_t dispatchFaultCall;
extern thread_local uint64_t dispatchFaultArguments[8];
extern thread_local char dispatchFaultPath[256];
extern thread_local uint64_t faultArguments[8];
extern thread_local uint64_t faultFrames[32];
extern thread_local size_t faultFrameCount;
extern thread_local uint64_t faultRegisters[12];
extern thread_local uint64_t sceneBlockingCandidates;
extern thread_local uint64_t sceneStackMatched;
extern thread_local uint64_t lastSceneCandidateLr;
extern thread_local uint64_t lastSceneCandidateFp;
extern thread_local bool lastSceneCandidateMatched;
extern thread_local ThreadCallAudit threadCalls[16];
extern thread_local size_t threadCallCount;
extern thread_local uint8_t threadRegistration[128];
extern thread_local size_t threadRegistrationSize;
extern thread_local KeventCallAudit keventCalls[64];
extern thread_local size_t keventCallCount;
extern thread_local size_t keventCallDropped;
extern thread_local UiSnapshot uiSnapshot;
bool HasPendingGuestTouch();
bool PopGuestTouch(GuestTouchEvent &event);
extern thread_local bool inspectingUiSnapshot;
extern thread_local bool appearanceForwarded;
extern thread_local uint64_t faultVolatile[11];
extern thread_local uint8_t faultX17Bytes[32];
extern thread_local bool capturedX17;
extern thread_local bool capturedDiagnosticRegisters;
extern thread_local uint64_t diagnosticRegisters[32];
extern thread_local char faultString[192];
extern thread_local char faultFormat[192];
extern thread_local const HmCacheImage * activeGuest;
extern thread_local const uint8_t * activeApp;
extern thread_local char requestedPath[1024];
extern thread_local UnsupportedCall unsupportedCalls[16];
extern thread_local size_t unsupportedCount;
extern thread_local uint64_t portOptions[3];
extern thread_local bool capturedPortOptions;
extern thread_local uint8_t machRequest[1064];
extern thread_local size_t machRequestSize;
extern thread_local uint8_t machSendRequest[4096];
extern thread_local size_t machSendRequestSize;
extern thread_local uint8_t machSendVectors[48];
extern thread_local bool capturedSendVectors;
extern thread_local char guestConsole[8192];
extern thread_local size_t guestConsoleSize;
inline constexpr size_t trapTraceCapacity = 256;
extern thread_local TrapRecord trapTrace[256];
extern thread_local size_t trapTraceCount;
extern thread_local size_t trapTraceNext;
#if defined(__aarch64__)
extern thread_local bool guestGateHeld;
extern thread_local bool guestWorker;
extern thread_local uint32_t guestWorkerSlot;
extern thread_local uint32_t guestDynamicSlot;
extern thread_local bool dynamicGuest;
extern thread_local bool dynamicNormalExit;
extern thread_local uint64_t dynamicExitStackAddr;
extern thread_local uint64_t dynamicExitFreeSize;
extern thread_local uint32_t dynamicExitKport;
extern thread_local uint32_t dynamicExitSem;
extern thread_local uint32_t dynamicSyscallLogCount;
extern thread_local bool workerParked;
extern thread_local uint64_t workerWorkloop;
extern thread_local std::atomic<bool> * guestStopping;
#endif

extern "C" void hm_guest_console(const void *, uint32_t, const uint8_t *, size_t);
void ConfigureHostDisplay(HmProcess *process);
void AuditXpcServiceNames(const HmDarwinTrap &frame, bool dispatched);
void AuditKeventChanges(const HmDarwinTrap &frame);
void RecordTrap(uintptr_t pc, uintptr_t caller, const HmDarwinTrap &frame,
    bool dispatched, uint64_t indirect = 0);
bool InAppCode(uintptr_t address);
void MarkAppCodeExecuted(uintptr_t address);
bool DispatchDarwinTrap(int number, void *context);
void ProbeSignal(int number, siginfo_t *info, void *context);
bool DispatchGuestTlsBreakpoint(void *, uint32_t);
bool IsGuestCacheTlsBreakpoint(const siginfo_t *info, const void *context) noexcept;
// Software memory write watchpoints (up to 8 active slots).
struct WatchpointInfo {
    uint32_t slot;
    uint32_t pid;
    uintptr_t startAddr;
    size_t size;
    uintptr_t pageBase;
    size_t pageLen;
    uint32_t hitCount;
    uint32_t maxHits;
    bool active;
};
int WatchpointAdd(uint32_t pid, uintptr_t addr, size_t size, uint32_t maxHits, std::string &out);
int WatchpointRemove(uint32_t pid, uintptr_t addr, bool removeAll, std::string &out);
void WatchpointList(uint32_t filterPid, std::vector<WatchpointInfo> &out);
void WatchpointCleanupPid(uint32_t pid);
bool TryHandleWatchpointFault(const siginfo_t *info, void *context) noexcept;
// Logging-only SIGUSR2 PC sampler for pure-compute spin loops (no traps).
void InstallSampleSignalHandler();
void InstallDisplayLinkGuard();
extern std::atomic<pid_t> gSamplerTid;
extern std::atomic<bool> gSamplerFirstFramePresented;
extern std::atomic<int64_t> gRootActiveDarwinSyscall;
extern std::atomic<uint64_t> gRootActiveDarwinPc;
extern std::atomic<uint64_t> gRootActiveDarwinLr;
extern std::atomic<uint64_t> gRootActiveDarwinFp;
extern std::atomic<uint64_t> gRootActiveDarwinArg0;
extern std::atomic<uint64_t> gRootActiveDarwinArg1;
extern std::atomic<uint64_t> gRootActiveDarwinArg2;
extern std::atomic<uint64_t> gRootGuestBegin;
void StartSamplerWatchdog();
void MarkSamplerProgress();
uint64_t GuestObjcRuntimeSymbol(const char *name);
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
void RestoreExceptionObserver();
void InstallVpmGlassAndCornerObserver();
#endif
#if defined(__aarch64__)
extern "C" void GuestWaitLeave();
extern "C" void GuestWaitEnter();
void SyncCurrentGuestX18() noexcept;
void FlushGuestX18Audit(GuestSessionState &session);
struct GuestX18Guard {
    uint64_t saved;
    GuestX18Guard() noexcept : saved(hm_read_guest_x18()) {}
    ~GuestX18Guard() noexcept {
        if (saved) hm_set_guest_x18(saved);
        else SyncCurrentGuestX18();
    }
};
struct DynamicGuestGateGuard {
    bool acquired = false;
    DynamicGuestGateGuard() {
        // Every guest thread (main, GCD workqueue, and dynamic pthread) runs
        // guest userspace with guestGate released so a pure-userspace spin-wait
        // on one thread can never starve another thread at a Darwin syscall.
        if (!guestGateHeld) {
            GuestWaitEnter();
            acquired = true;
        }
    }
    ~DynamicGuestGateGuard() {
        if (acquired) GuestWaitLeave();
    }
};
#endif
void CollectProbeResult(HmProbeResult &result, uint64_t startingFrame,
    bool diagnosticTimeout, const std::string &workerDiagnostics);
bool Execute(void *entry, HmProbeResult &result, int expected = 42,
    HmProcess *process = nullptr, size_t codeSize = 0,
    void *guestStack = nullptr, const void *appHeader = nullptr,
    const HmCacheImage *cache = nullptr, GuestSessionState *session = nullptr);
} // namespace hm::probe
