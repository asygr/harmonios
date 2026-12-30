#include "internal.h"
#include "frame_diagnostics.h"
#include "workers.h"
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif

namespace hm::probe {

#if defined(__aarch64__)
namespace {
class GuestRootSignalStack {
public:
    explicit GuestRootSignalStack(bool managedRoot)
    {
        // Some Harmony builds supply a 28 KiB alternate stack. Guest syscall
        // dispatch and HiLog (IsRemoteDiagMode -> OpenWorkSpace) can exceed
        // 64 KiB when entered from a trap.
        constexpr size_t capacity = 256 * 1024;
        if (!managedRoot || sigaltstack(nullptr, &previous) != 0 ||
            (previous.ss_flags & (SS_DISABLE | SS_ONSTACK)) || previous.ss_size >= capacity) return;
        const long pageSize = sysconf(_SC_PAGESIZE);
        if (pageSize <= 0) return;
        const size_t guard = static_cast<size_t>(pageSize);
        size = capacity + guard;
        auto *allocation = static_cast<uint8_t *>(mmap(nullptr, size, PROT_NONE,
            MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
        if (allocation == MAP_FAILED) return;
        stack_t replacement {};
        replacement.ss_sp = allocation + guard;
        replacement.ss_size = capacity;
        if (mprotect(replacement.ss_sp, capacity, PROT_READ | PROT_WRITE) != 0 ||
            sigaltstack(&replacement, nullptr) != 0) {
            munmap(allocation, size);
            return;
        }
        mapping = allocation;
    }

    ~GuestRootSignalStack()
    {
        if (mapping && sigaltstack(&previous, nullptr) == 0) munmap(mapping, size);
    }

    GuestRootSignalStack(const GuestRootSignalStack &) = delete;
    GuestRootSignalStack &operator=(const GuestRootSignalStack &) = delete;

private:
    stack_t previous {};
    void *mapping = nullptr;
    size_t size = 0;
};
}
#endif

bool Execute(void *entry, HmProbeResult &result, int expected,
    HmProcess *process, size_t codeSize,
    void *guestStack, const void *appHeader,
    const HmCacheImage *cache, GuestSessionState *session)
{
    GuestSessionScope sessionScope(session ? *session : CurrentSession());
    std::unique_lock<std::mutex> sessionExecution(CurrentSession().executionMutex,std::try_to_lock);
    if (!sessionExecution.owns_lock()) {result.status="session-already-running";return false;}
    // Legacy callers still reuse the original address space. Private sessions
    // own distinct mappings/state and share the process-lifetime signal router.
    std::unique_lock<std::mutex> legacyExecution(probeMutex,std::defer_lock);
    if (&CurrentSession()==&LegacySession()) legacyExecution.lock();
#ifdef HM_HAS_AOT_TARGET
    HmTargetScope targetScope(cache ? cache->target.get() : nullptr);
#endif
    if (CurrentSession().stopRequested.load()) {result.status="execution-cancelled";return false;}
    const auto startingFrame = hm_frame_diagnostics_total_count();
    if (const int error=EnsureGuestSignalRouter(ProbeSignal, IsGuestCacheTlsBreakpoint)) {
        result.error=error;result.status="signal-router-unavailable";return false;
    }
    // Virtual processes (VPM daemons) spawned on-demand from inside another
    // guest's SIGTRAP syscall handler inherit SIGTRAP blocked in their POSIX
    // signal mask. On Linux/ARM64, executing `brk` with SIGTRAP blocked causes
    // force_sig_fault to bypass the signal handler and kill the entire process.
    {
        sigset_t unblock;
        sigemptyset(&unblock);
        sigaddset(&unblock, SIGTRAP);
        sigaddset(&unblock, SIGSEGV);
        sigaddset(&unblock, SIGBUS);
        sigaddset(&unblock, SIGILL);
        sigaddset(&unblock, SIGUSR2);
        pthread_sigmask(SIG_UNBLOCK, &unblock, nullptr);
    }
#if defined(__aarch64__)
    GuestRootSignalStack signalStack(cache && CurrentSession().logicalPid != 0);
#endif
    sigjmp_buf jump;
    caughtSignal = 0;
    trapCount = 0;
    faultPc = faultAddress = faultLr = 0;
    lastSyscall = 0;
    dispatchingCall = 0;
    dispatchFaultCall = 0;
    std::fill(std::begin(dispatchFaultArguments), std::end(dispatchFaultArguments), 0);
    std::memset(dispatchFaultPath, 0, sizeof(dispatchFaultPath));
    faultFrameCount = 0;
    capturedX17 = false;
    capturedDiagnosticRegisters = false;
    CurrentSession().appCodeExecuted = false;
    CurrentSession().applicationEstablished.store(false, std::memory_order_relaxed);
    CurrentSession().appCodeTrapCount.store(0, std::memory_order_relaxed);
    CurrentSession().appCodeWitnessPc.store(0, std::memory_order_relaxed);
    CurrentSession().appEntryNs.store(0, std::memory_order_relaxed);
    CurrentSession().entryWitnessTrapCount.store(0, std::memory_order_relaxed);
    CurrentSession().appleFramePresented.store(false, std::memory_order_relaxed);
    sceneBlockingCandidates = sceneStackMatched = 0;
    lastSceneCandidateLr = lastSceneCandidateFp = 0;
    lastSceneCandidateMatched = false;
    uiSnapshot = {};
    CurrentSession().guestConsoleMirrors.store(0, std::memory_order_relaxed);
    CurrentSession().probeConsoleMirrors.store(0, std::memory_order_relaxed);
    inspectingUiSnapshot = false;
    appearanceForwarded = false;
    threadCallCount = threadRegistrationSize = 0;
    keventCallCount = keventCallDropped = 0;
    std::fill(std::begin(keventCalls), std::end(keventCalls), KeventCallAudit {});
    std::fill(std::begin(threadCalls), std::end(threadCalls), ThreadCallAudit {});
    std::memset(threadRegistration, 0, sizeof(threadRegistration));
    std::memset(diagnosticRegisters, 0, sizeof(diagnosticRegisters));
    stopUnknownSyscall = cache != nullptr;
    unsupportedDarwinCall = false;
    unsupportedCount = 0;
    cancelledByScheduler = false;
    directCallCount.store(0, std::memory_order_relaxed);
    CurrentSession().swiftVwtAddressBridges.store(0, std::memory_order_relaxed);
    CurrentSession().g_swiftUIRedLayerReady.store(false, std::memory_order_relaxed);
    hm_touch_queue_clear(CurrentSession().guestTouchQueue);
    for (auto &slot : CurrentSession().activeTouches) slot = {};
    for (auto &slot : CurrentSession().pointerStates) slot = {};
    CurrentSession().persistentTouch = nullptr;
    CurrentSession().g_establishedWindow.store(0, std::memory_order_relaxed);
#if defined(__aarch64__)
    guestStopping = nullptr;
#endif
    sceneBootstrapAttempted = false;
    sceneRetryAfterNs = 0;
    sceneResumePc = 0;
    earlyHooksPending = false;
    simMetalRegisterPending = false;
    simExceptionObserverPending = false;
    probeDrainPending = false;
    idleMachReceiveCount = 0;
    lastIdleMachReceivePort = 0;
    lastIdleTrapCount = 0;
    lastIdleGuestWorker = false;
    lastIdleAppCodeExecuted = false;
    capturedPortOptions = false;
    machRequestSize = 0;
    machSendRequestSize = 0;
    capturedSendVectors = false;
    guestConsoleSize = 0;
    CurrentSession().xpcServiceNameCount = CurrentSession().xpcServiceNameDropped = 0;
    std::fill(std::begin(CurrentSession().xpcServiceNames), std::end(CurrentSession().xpcServiceNames), XpcServiceNameAudit {});
    std::memset(guestConsole, 0, sizeof(guestConsole));
    trapTraceCount = trapTraceNext = 0;
    activeGuest = cache;
    activeApp = static_cast<const uint8_t *>(appHeader);
    std::memset(requestedPath, 0, sizeof(requestedPath));
    activeProcess = process;
    SetSessionProcess(process);
    if (CurrentSession().stopRequested.load()) hm_process_stop_threads(process);
    guestBegin = reinterpret_cast<uintptr_t>(entry);
    guestEnd = guestBegin + codeSize;
    bootstrapBegin = bootstrapEnd = 0;
    if (cache) {
        CurrentSession().g_activeGuest = cache;
        CurrentSession().g_guestBegin = reinterpret_cast<uintptr_t>(cache->base);
        CurrentSession().g_guestEnd = CurrentSession().g_guestBegin + cache->span;
        guestBegin = reinterpret_cast<uintptr_t>(cache->base); guestEnd = guestBegin + cache->span;
        bootstrapBegin = reinterpret_cast<uintptr_t>(cache->bootstrapBase);
        bootstrapEnd = bootstrapBegin + cache->bootstrapSpan;
    }
#if defined(__aarch64__)
    GuestWorkers workers(process, cache, activeApp);
    const bool workersStarted = cache && process && workers.Start();
    if (workersStarted) CurrentSession().g_activeWorkers.store(&workers, std::memory_order_release);
    if (cache && process && !workersStarted) {
        result.status = "worker-setup-failed";
        activeGuest = nullptr; activeApp = nullptr; activeProcess = nullptr; SetSessionProcess(nullptr);
        return false;
    }
#endif
    const bool rootTimeShared = CurrentSession().timeSharedSlot >= 0;
    if (rootTimeShared && !guestGateHeld) {
        GuestWaitEnter();
    }
    if (sigsetjmp(jump, 1) == 0) {
        activeProbe = &jump;
        // The App's entry is never called directly: original Apple dyld owns linking.
        int value;
#if defined(__aarch64__)
        hm_set_guest_x18(hm_process_tsd_base(process));
        value = cache ? hm_enter_apple_dyld(entry, guestStack) :
            guestStack ? hm_enter_guest_stack(entry, guestStack, appHeader) : reinterpret_cast<int (*)()>(entry)();
#else
        value = reinterpret_cast<int (*)()>(entry)();
#endif
        activeProbe = nullptr;
        result.value = value;
        result.status = value == expected ? "passed" : "wrong-result";
    } else {
        activeProbe = nullptr;
        if (cancelledByScheduler) {
            result.status = "execution-cancelled";
            result.signal = 0;
            result.value = 0;
        } else {
            result.signal = caughtSignal;
            result.status = "execution-fault";
        }
        // Do not re-enter UIKit after cancellation/fault with stopped workers.
        // Scene delivery belongs to the live main-thread trampoline above.
    }
    if (guestGateHeld) {
        GuestWaitLeave();
    }
#if defined(__aarch64__)
    const std::string workerDiagnostics = workersStarted ? workers.Finish() : "";
    CurrentSession().g_activeWorkers.store(nullptr, std::memory_order_release);
    const bool diagnosticTimeout = cancelledByScheduler && workersStarted &&
        workers.timedOut.load(std::memory_order_acquire);
    CollectProbeResult(result, startingFrame, diagnosticTimeout, workerDiagnostics);
#else
    CollectProbeResult(result, startingFrame, false, "");
#endif
    stopUnknownSyscall = false;
#if defined(__aarch64__)
    guestStopping = nullptr;
#endif
    activeProcess = nullptr;
    SetSessionProcess(nullptr);
    guestBegin = guestEnd = 0;
    bootstrapBegin = bootstrapEnd = 0;
    return result.status == "passed";
}

} // namespace hm::probe
