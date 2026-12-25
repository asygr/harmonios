#include "internal.h"
#include "../../graphics/harmony_surface.h"
#if defined(__aarch64__)
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif
#endif
#include "workers.h"
#include "../vthread_pool.h"
#include "process_profile.h"
#if defined(__linux__) || defined(__OHOS__)
#include <dlfcn.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/stat.h>
#endif

extern "C" void hm_process_wait_dynamic_thread(const HmProcess *process, uint32_t timeout_ms);
extern "C" uint64_t hm_process_workqueue_epoch(const HmProcess *process);
extern "C" void hm_process_wait_workqueue(const HmProcess *process, uint64_t observed_epoch, uint32_t timeout_ms);
extern "C" void hm_process_wake_workqueue(const HmProcess *process);
extern "C" uint64_t hm_vpm_presented_frame_count();
extern "C" void hm_flight_dump_pid(uint32_t pid, size_t max_entries) __attribute__((weak));
extern "C" size_t hm_flight_format_pid(
    uint32_t pid, size_t max_entries, char *out, size_t out_cap) __attribute__((weak));

namespace hm::probe {

namespace {
void EmitCrashTrapsAndFlightFile(
    uint64_t pid,
    const char *exe,
    const char *kind,
    uint64_t workerId,
    int sig,
    int64_t sys,
    uint64_t pc,
    uint64_t lr,
    uint64_t addr,
    uint64_t cacheBase,
    const std::string &fullDiag)
{
    constexpr size_t kMaxDumpTraps = 64;
    const size_t first = trapTraceCount < trapTraceCapacity ? 0 : trapTraceNext;

    // Collect indices of the most recent non-(-1000) traps, up to 64.
    size_t indices[kMaxDumpTraps] {};
    size_t kept = 0;
    size_t startIdx = trapTraceCount;
    for (size_t i = trapTraceCount; i > 0 && kept < kMaxDumpTraps; --i) {
        const size_t slot = (first + i - 1) % trapTraceCapacity;
        if (trapTrace[slot].number == -1000) continue;
        indices[kept++] = slot;
        startIdx = i - 1;
    }
    (void)startIdx;
    // Reverse so output is chronological (oldest -> newest).
    std::reverse(indices, indices + kept);

    std::ostringstream hilogTraps;
    std::ostringstream fileTraps;
    for (size_t i = 0; i < kept; ++i) {
        const auto &r = trapTrace[indices[i]];
        hilogTraps << "[#" << std::dec << r.sequence << " t=" << r.tsUs
            << " n=" << r.number << " pc=0x" << std::hex << r.pc
            << " r0=0x" << r.result[0];
        if (r.number == -47 || r.number == -31) {
            hilogTraps << " rem=0x" << r.remotePort
                << " rep=0x" << r.replyPort
                << " id=0x" << r.msgId;
        }
        hilogTraps << " a0=0x" << r.arguments[0]
            << " a1=0x" << r.arguments[1]
            << " a2=0x" << r.arguments[2]
            << " a3=0x" << r.arguments[3] << "] ";

        fileTraps << "#" << std::dec << r.sequence
            << " ts_us=" << r.tsUs
            << " num=" << r.number
            << " disp=" << (r.dispatched ? 1 : 0)
            << " pc=0x" << std::hex << r.pc
            << " lr=0x" << r.caller
            << " r0=0x" << r.result[0]
            << " r1=0x" << r.result[1];
        if (r.number == -47 || r.number == -31) {
            fileTraps << " remote=0x" << r.remotePort
                << " reply=0x" << r.replyPort
                << " msg_id=0x" << r.msgId;
        }
        for (size_t a = 0; a < std::size(r.arguments); ++a) {
            fileTraps << " a" << std::dec << a << "=0x" << std::hex << r.arguments[a];
        }
        fileTraps << "\n";
    }

    const std::string hilogStr = hilogTraps.str();
    if (!hilogStr.empty()) {
        constexpr size_t kChunk = 750;
        const size_t totalChunks = (hilogStr.size() + kChunk - 1) / kChunk;
        for (size_t ci = 0; ci < totalChunks; ++ci) {
            const size_t off = ci * kChunk;
            const std::string piece = hilogStr.substr(off, std::min(kChunk, hilogStr.size() - off));
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                "SimWorkqueue traps pid=%{public}llu exe=%{public}s worker=%{public}llu chunk=%{public}zu/%{public}zu: %{public}s",
                (unsigned long long)pid, exe ? exe : "?", (unsigned long long)workerId,
                ci + 1, totalChunks, piece.c_str());
        }
    }

    if (hm_flight_dump_pid) {
        hm_flight_dump_pid(static_cast<uint32_t>(pid), 64);
    }

    // Persist full crash summary + 64-entry thread trap trace + Rust flight log.
    static constexpr const char *kCrashDir = "/data/storage/el2/base/files/crashes";
#if defined(__linux__) || defined(__OHOS__)
    mkdir(kCrashDir, 0755);
#endif
    struct timespec wallTs {};
    clock_gettime(CLOCK_REALTIME, &wallTs);
    const uint64_t tsSec = static_cast<uint64_t>(wallTs.tv_sec);
    char crashPath[256] {};
    std::snprintf(crashPath, sizeof(crashPath), "%s/pid_%llu_%llu.txt",
        kCrashDir, (unsigned long long)pid, (unsigned long long)tsSec);
    std::ofstream ofs(crashPath, std::ios::out | std::ios::trunc);
    if (ofs.is_open()) {
        ofs << "=== Harmonios Crash Flight Report ===\n"
            << "pid=" << std::dec << pid
            << " exe=" << (exe ? exe : "?")
            << " kind=" << (kind ? kind : "?")
            << " worker=" << workerId
            << " signal=" << sig
            << " syscall=" << sys << "\n"
            << "pc=0x" << std::hex << pc
            << " lr=0x" << lr
            << " address=0x" << addr
            << " cacheBase=0x" << cacheBase << "\n";
        ofs << "frames(" << std::dec << faultFrameCount << "):";
        for (size_t i = 0; i < faultFrameCount; ++i) {
            ofs << " 0x" << std::hex << faultFrames[i];
        }
        ofs << "\n\n=== Thread Trap Trace (last " << std::dec << kept << " entries) ===\n"
            << fileTraps.str();
        if (hm_flight_format_pid) {
            std::vector<char> flightBuf(32768, '\0');
            const size_t n = hm_flight_format_pid(
                static_cast<uint32_t>(pid), 64, flightBuf.data(), flightBuf.size());
            if (n > 0) {
                ofs << "\n=== Rust Flight Recorder (last 64 events) ===\n";
                ofs.write(flightBuf.data(), static_cast<std::streamsize>(
                    std::min(n, flightBuf.size() - 1)));
                if (flightBuf[std::min(n, flightBuf.size() - 1) - 1] != '\n') ofs << "\n";
            }
        }
        if (!fullDiag.empty()) {
            ofs << "\n=== Full Fault Diagnostics ===\n" << fullDiag << "\n";
        }
        ofs.flush();
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
            "Crash flight report saved: %{public}s (traps=%{public}zu)",
            crashPath, kept);
    }
}

void SetGuestHostThreadName(char prefix, const GuestSessionState *session) {
#if defined(__linux__) || defined(__OHOS__)
    if (!session) return;
    const uint64_t pid = session->logicalPid;
    const char *base = "guest";
    if (!session->customArgv.empty() && !session->customArgv[0].empty()) {
        const std::string &exe = session->customArgv[0];
        const size_t slash = exe.find_last_of('/');
        base = (slash != std::string::npos && slash + 1 < exe.size())
            ? exe.c_str() + slash + 1
            : exe.c_str();
    }
    char name[16] {};
    std::snprintf(name, sizeof(name), "%c%llu:%s", prefix, (unsigned long long)pid, base);
    prctl(PR_SET_NAME, name, 0, 0, 0);
#else
    (void)prefix;
    (void)session;
#endif
}
void ElevateAssistiveTouchWorkerPriority(const GuestSessionState *session) {
#if defined(__linux__) || defined(__OHOS__)
    if (!session) return;
    const uint32_t flags = session->profileFlags.load(std::memory_order_relaxed);
    const bool isAssistive = (flags & static_cast<uint32_t>(kProfAssistiveTouch)) != 0 ||
        (!session->customArgv.empty() &&
         (session->customArgv[0].find("assistivetouchd") != std::string::npos ||
          session->customArgv[0].find("AssistiveTouch.app/") != std::string::npos));
    if (!isAssistive) return;
    // AssistiveTouch receives AXEventTap HID events and renders menu overlays
    // on workqueue / dynamic BSD threads; elevate all of them to nice=1 +
    // QOS_USER_INTERACTIVE (5) so taps are never starved by foreground apps.
    (void)setpriority(PRIO_PROCESS, 0, 1);
    using SetQosFn = int (*)(int);
    static SetQosFn s_setQos = []() -> SetQosFn {
        if (void *lib = dlopen("libqos.so", RTLD_NOW | RTLD_LOCAL)) {
            return reinterpret_cast<SetQosFn>(dlsym(lib, "OH_QoS_SetThreadQoS"));
        }
        return nullptr;
    }();
    if (s_setQos) {
        (void)s_setQos(5);
    }
#else
    (void)session;
#endif
}
bool IsInteractivePrioritySession(const GuestSessionState *session) {
    if (!session || session->customArgv.empty()) return true;
    const std::string &exe = session->customArgv[0];
    if (exe.find("SpringBoard") != std::string::npos ||
        exe.find("backboardd") != std::string::npos ||
        exe.find("assistivetouchd") != std::string::npos ||
        exe.find("AssistiveTouch") != std::string::npos ||
        exe.find("/launchd") != std::string::npos ||
        exe.find("runningboardd") != std::string::npos) {
        return true;
    }
    return exe.find(".app/") != std::string::npos &&
           exe.find(".appex/") == std::string::npos &&
           exe.find("PosterBoard") == std::string::npos &&
           exe.find("Spotlight.app/") == std::string::npos;
}
bool NeedsDeepWorkerPool(const GuestSessionState *session) {
    if (!session || session->customArgv.empty()) return false;
    const std::string &exe = session->customArgv[0];
    return exe.find("/dasd") != std::string::npos ||
           exe.find("/chronod") != std::string::npos ||
           exe.find("/cfprefsd") != std::string::npos ||
           exe.find("/lsd") != std::string::npos ||
           exe.find("/wifid") != std::string::npos ||
           exe.find("/bluetoothd") != std::string::npos ||
           exe.find("/securityd") != std::string::npos ||
           exe.find("/configd") != std::string::npos ||
           exe.find("/containermanagerd") != std::string::npos ||
           exe.find("PosterBoard") != std::string::npos;
}
} // namespace

#if defined(__aarch64__)
uint32_t ValidateDynamicThreadState(const void *context, uint64_t pc, uint64_t sp, uint32_t flags)
{
    constexpr uint32_t NoPtrauth = 1, IbSignedLr = 2;
    constexpr uint32_t NotSupported = 46, InvalidArgument = 4;
    const auto *cache = static_cast<const HmCacheImage *>(context);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
        "Dynamic state candidate pc=0x%{public}llx sp=0x%{public}llx flags=0x%{public}x cache=%{public}p app=%{public}d",
        (unsigned long long)pc, (unsigned long long)sp, flags, cache, cache && InAppCode(pc) ? 1 : 0);
    if (!cache) return InvalidArgument;
#ifdef HM_HAS_AOT_TARGET
    HmTargetScope targetScope(cache->target.get());
#endif
    // Signed thread-state and IB-signed-LR conversion is a separate boundary.
    // Raw pointers are also valid in the cache's globally stripped PAC mode.
    if ((flags & ~(NoPtrauth | IbSignedLr)) || (flags & IbSignedLr) ||
        (!(flags & NoPtrauth) && !hm_guest_pac_is_stripped())) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Dynamic state rejected: PAC form");
        return NotSupported;
    }
    if ((pc & 3) || (sp & 15) || sp < 16 || (pc >> 48) || (sp >> 48)) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Dynamic state rejected: alignment/address");
        return InvalidArgument;
    }
    const auto inRange = [](const uint8_t *base, size_t span, uint64_t address) {
        const auto start = reinterpret_cast<uintptr_t>(base);
        return start && address >= start && address - start <= span && span - (address - start) >= 4;
    };
    // These are the same cache/bootstrap execution envelopes admitted by the
    // trap handler. AOT code has a narrower executable-segment check.
    const bool appCode = InAppCode(pc);
    if (!inRange(cache->base, cache->span, pc) &&
        !inRange(cache->bootstrapBase, cache->bootstrapSpan, pc) && !appCode) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Dynamic state rejected: PC outside executable envelopes");
        return InvalidArgument;
    }
    // AOT executable segments are validated by InAppCode's own metadata. The
    // cache/bootstrap envelopes additionally prove their bytes are readable.
    if (!appCode) {
        uint8_t instruction[4] {};
        if (hm_guest_copy_in(cache, pc, instruction, sizeof(instruction))) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Dynamic state rejected: PC unreadable");
            return InvalidArgument;
        }
    }
    // The gate serializes guest memory access. A same-byte round trip verifies
    // writable stack metadata without changing the guest's initial stack.
    uint8_t stack[16] {};
    if (hm_guest_copy_in(cache, sp - sizeof(stack), stack, sizeof(stack)) ||
        hm_guest_copy_out(cache, sp - sizeof(stack), stack, sizeof(stack))) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene", "Dynamic state rejected: SP not writable");
        return InvalidArgument;
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Dynamic state accepted");
    return 0;
}

GuestWorkers::GuestWorkers(HmProcess *p, const HmCacheImage *c, const uint8_t *a) : process(p), cache(c), app(a), session(&CurrentSession()) {}

bool GuestWorkers::Stop()
{
    const bool first = !stopping.exchange(true, std::memory_order_acq_rel);
    // HiLog can block in localtime while recovering from a guest fault.
    hm_process_stop_threads(process);
    return first;
}

void GuestWorkers::Run(Worker &worker, uint64_t id) {
        void *hostStackBase = nullptr;
        size_t hostStackSize = 0;
        stack_t hostSignalStack {};
        sigaltstack(nullptr, &hostSignalStack);
        pthread_attr_t hostAttributes;
        if (!pthread_getattr_np(pthread_self(), &hostAttributes)) {
            pthread_attr_getstack(&hostAttributes, &hostStackBase, &hostStackSize);
            pthread_attr_destroy(&hostAttributes);
        }
        GuestSessionScope sessionScope(*session);
        SetGuestHostThreadName('w', session);
        ElevateAssistiveTouchWorkerPriority(session);
#ifdef HM_HAS_AOT_TARGET
        HmTargetScope targetScope(cache->target.get());
#endif
        bool initialized = false, attached = false;
        const auto self = worker.allocation + Guard + Stack;
        activeProcess = process; activeGuest = cache; activeApp = app;
        sigset_t unblock;
        sigemptyset(&unblock);
        sigaddset(&unblock, SIGTRAP);
        sigaddset(&unblock, SIGSEGV);
        sigaddset(&unblock, SIGBUS);
        sigaddset(&unblock, SIGILL);
        pthread_sigmask(SIG_UNBLOCK, &unblock, nullptr);
        guestBegin = reinterpret_cast<uintptr_t>(cache->base); guestEnd = guestBegin + cache->span;
        bootstrapBegin = reinterpret_cast<uintptr_t>(cache->bootstrapBase);
        bootstrapEnd = bootstrapBegin + cache->bootstrapSpan;
        guestStopping = &stopping; guestWorker = true;
        guestWorkerSlot = (id >= 0x10000 && id < 0x10000 + std::size(workers))
            ? static_cast<uint32_t>(id - 0x10000) : 0xffffffffU;
        stopUnknownSyscall = true;
        uint32_t idleSpins = 0;
        while (!stopping.load(std::memory_order_acquire) && !session->stopRequested.load(std::memory_order_acquire)) {
            uint64_t start = 0, entry = 0, tsd = 0, dq = 0;
            uint32_t layout[2] {};
            // Check bsdthread registration outside `guestGate` so idle workers
            // never contend against the root thread during dyld startup/exec.
            if (!hm_process_get_bsdthread_registration(process, &start, &entry, &tsd, &dq) ||
                !hm_process_pthread_layout(process, layout) || !tsd || layout[0] > Pthread) {
                std::this_thread::sleep_for(std::chrono::milliseconds(5));
                continue;
            }
            GuestWaitEnter();
            if (stopping.load(std::memory_order_acquire) || session->stopRequested.load(std::memory_order_acquire)) { GuestWaitLeave(); break; }
            const uint64_t wqEpoch = hm_process_workqueue_epoch(process);
            alignas(8) uint8_t event[72] {};
            uint32_t priority = 0;
            uint64_t workloop = 0;
            const bool poppedEvent = hm_process_pop_workloop_event(process, event);
            int16_t eventFilter = 0;
            if (poppedEvent) std::memcpy(&eventFilter, event + 8, 2);
            const bool timerEvent = poppedEvent && eventFilter == -7;
            const bool workloopEvent = poppedEvent && !timerEvent;
            if (poppedEvent && workloopEvent) std::memcpy(&workloop, event, 8);
            // Reserve a full page below `self` (`pthread_t`) for the event list so
            // libdispatch can write multiple deferred kevent_qos_s entries back
            // in-place without overflowing into `self->sig`. Directly below the
            // 8-byte workloop ID (`eventList - 8`), reserve a 32 KB stack-data
            // region for XNU KEVENT_FLAG_STACK_DATA EVFILT_MACHPORT direct receive
            // when a knote registers ext[0]=0, ext[1]=0.
            auto *eventList = reinterpret_cast<uint8_t *>(self - 0x1000);
            constexpr uint64_t KeventDataSize = 32 * 1024;
            const uint64_t dataTop = reinterpret_cast<uintptr_t>(eventList) - 16;
            const uint64_t dataBottom = dataTop - KeventDataSize;
            uint64_t dataLeft = KeventDataSize;
            bool machportEvent = false;
            if (!poppedEvent) {
                if (const uint64_t ready = hm_process_next_machport_workloop(process)) {
                    // The dynamic workloop ID and the event's port/port-set ident
                    // are distinct. Never derive one from the other.
                    machportEvent = hm_process_pop_machport_event_with_data(
                        process, ready, event, dataBottom, KeventDataSize, &dataLeft);
                    if (machportEvent) workloop = ready;
                }
            }
            const bool workloopUpcall = workloopEvent || machportEvent;
            // Do not let a level-triggered manager event starve early dyld /
            // UIApplication startup. Once the application exists and ordinary
            // workloop/Machport delivery fails, service the real registered
            // manager event before root queues; complete its lease after park.
            const bool managerEvent = !managerPoisoned.load(std::memory_order_acquire) &&
                (CurrentSession().fullSimulatorProcess.load(std::memory_order_acquire) ||
                 CurrentSession().applicationEstablished.load(std::memory_order_acquire) ||
                 CurrentSession().widgetExtListenerStarted.load(std::memory_order_acquire)
#ifdef HM_HAS_AOT_TARGET
                || HM_TARGET_ENTRY_OFFSET == 16384
#endif
                ) &&
                !workloopUpcall && !timerEvent && hm_process_next_manager_event(process) &&
                hm_process_pop_manager_event_with_data(
                    process, event, dataBottom, KeventDataSize, &dataLeft);
            const bool anonymousEvent = timerEvent || managerEvent;
            if (managerEvent) {
                const uint64_t call = worker.calls + 1;
                if (!CurrentSession().fullSimulatorProcess.load(std::memory_order_relaxed) &&
                        (call <= 4 || (call & (call - 1)) == 0)) {
                    uint64_t evIdent = 0;
                    int16_t evFilter = 0;
                    uint16_t evFlags = 0;
                    uint32_t evFflags = 0;
                    uint64_t evData = 0;
                    std::memcpy(&evIdent, event + 0, 8);
                    std::memcpy(&evFilter, event + 8, 2);
                    std::memcpy(&evFlags, event + 10, 2);
                    std::memcpy(&evFflags, event + 24, 4);
                    std::memcpy(&evData, event + 32, 8);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                        "Dispatch manager delivery: pid=%{public}llu worker=%{public}llu call=%{public}llu filter=%{public}d ident=0x%{public}llx flags=0x%{public}x fflags=0x%{public}x data=0x%{public}llx",
                        (unsigned long long)CurrentSession().logicalPid,
                        (unsigned long long)id, (unsigned long long)call,
                        (int)evFilter, (unsigned long long)evIdent,
                        (unsigned)evFlags, (unsigned)evFflags,
                        (unsigned long long)evData);
                }
            }
            const bool eventUpcall = workloopUpcall || anonymousEvent;
            if (!eventUpcall && !hm_process_pop_root_thread(process, &priority)) {
                GuestWaitLeave();
                ++idleSpins;
                const bool interactive = IsInteractivePrioritySession(session);
                const bool inEarlyBoot = (hm_vpm_presented_frame_count() < 100);
                const uint32_t sleepMs = inEarlyBoot
                    ? (idleSpins <= 16 ? 2 : 10)
                    : (interactive ? 250 : 500);
                hm_process_wait_workqueue(process, wqEpoch, sleepMs);
                continue;
            }
            idleSpins = 0;
            struct WorkerBusyGuard {
                GuestWorkers *owner;
                ~WorkerBusyGuard() {
                    std::lock_guard<std::mutex> wLock(owner->workersMutex);
                    if (owner->workersBusy > 0) --owner->workersBusy;
                }
            } busyGuard {this};
            {
                std::lock_guard<std::mutex> wLock(workersMutex);
                ++workersBusy;
                if (!stopping.load(std::memory_order_acquire) &&
                    !session->stopRequested.load(std::memory_order_acquire) &&
                    workersBusy >= workersLaunched &&
                    workersLaunched < activeWorkerCount) {
                    const size_t nextIdx = workersLaunched++;
                    workers[nextIdx].host = std::thread([this, nextIdx] {
                        Run(workers[nextIdx], 0x10000 + nextIdx);
                    });
                }
            }
            if (CurrentSession().fullSimulatorProcess.load(std::memory_order_acquire) &&
                hm_game_mode_is_active()) {
                const char *exe = CurrentSession().customArgv.empty()
                    ? "" : CurrentSession().customArgv[0].c_str();
                const uint32_t delayMs = hm_game_mode_daemon_throttle_delay_ms(
                    exe, static_cast<uint32_t>(CurrentSession().logicalPid));
                if (delayMs > 0) {
                    GuestWaitLeave();
                    std::this_thread::sleep_for(std::chrono::milliseconds(delayMs));
                    GuestWaitEnter();
                }
            }
            if (eventUpcall) std::memcpy(&priority, event + 12, 4);
            worker.workloop = workerWorkloop = workloop;
            if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
                CurrentSession().activeWorkers[guestWorkerSlot].workloop.store(
                    workloop, std::memory_order_release);
            }
            if (dq) {
                // bsdthread_register's dispatchqueue_offset identifies the TSD
                // slot used by libdispatch for current-queue identity.
                std::memcpy(reinterpret_cast<void *>(self + tsd + dq), &workloop, sizeof(workloop));
            }
            {
                // When a worker previously parked via WQOPS_THREAD_KEVENT_RETURN
                // or exited abnormally during an anonymous timer/manager event,
                // libdispatch can leave DISPATCH_WLH_ANON (~3, low bit optional)
                // in TSD+216 (__TSD_DISPATCH_WORKLOOP_WLH). Reusing the worker
                // with that stale sentinel trips
                // "BUG IN LIBDISPATCH: Lingering DISPATCH_WLH_ANON" (brk #1).
                uint64_t wlh = 0;
                std::memcpy(&wlh, reinterpret_cast<const void *>(self + tsd + 216), sizeof(wlh));
                if ((wlh & ~1ULL) == ~3ULL) {
                    const uint64_t zero = 0;
                    std::memcpy(reinterpret_cast<void *>(self + tsd + 216), &zero, sizeof(zero));
                }
            }
            if (eventUpcall && keventCallCount < std::size(keventCalls)) {
                auto &record = keventCalls[keventCallCount++];
                record = {};
                record.workloop = workloop;
                record.delivery = true;
                std::memcpy(record.words, event, sizeof(event));
            }
            const uint32_t qosBits = (priority >> 8) & 0x3fU;
            const bool isEventManager = anonymousEvent && ((priority & 0x02000000U) != 0);
            const uint32_t qos = isEventManager ? 0U : (qosBits ? static_cast<uint32_t>(__builtin_ffs(qosBits)) : 4U);
            if (eventUpcall && !isEventManager && qosBits == 0) {
                // Ensure kevent_qos_s.qos carries a valid default QoS bit (THREAD_QOS_LEGACY = 0x0800)
                // so Swift/SessionCore daemons (e.g. liveactivitiesd) never trap on `unknown qos=0`.
                const uint32_t patchedPrio = priority | 0x0800U;
                std::memcpy(event + 12, &patchedPrio, 4);
            }
            uint32_t port = 0;
            if (!attached) {
                port = hm_process_attach_thread(process, id, self + tsd);
                if (!port) { worker.diagnostics = "thread-attachment-failed"; Stop(); GuestWaitLeave(); break; }
                attached = true;
                const uint64_t machPort = port;
                std::memcpy(reinterpret_cast<void *>(self + tsd + layout[1]), &machPort, 8);
            } else {
                HmDarwinTrap identity {}; identity.number = -27;
                hm_darwin_dispatch(process, &identity); port = identity.result[0];
            }
            // Copy the 8-byte workloop ID immediately before the event list,
            // and place the worker's initial SP safely below any stack-allocated
            // Machport message data carved from `[dataBottom, dataTop)`.
            std::memcpy(eventList - 8, &workloop, 8);
            std::memcpy(eventList, event, sizeof(event));
            const uint64_t workerSp = ((machportEvent || managerEvent) && dataLeft < KeventDataSize)
                ? (((dataBottom + dataLeft) - 0x100) & ~15ULL)
                : (reinterpret_cast<uintptr_t>(eventList) - 0x100);
            sigjmp_buf jump;
            workerParked = false; caughtSignal = 0; trapCount = 0; cancelledByScheduler = false;
            faultPc = faultLr = 0; lastSyscall = 0; unsupportedDarwinCall = false;
            trapTraceCount = trapTraceNext = 0; guestConsoleSize = 0;
            machSendRequestSize = machRequestSize = 0; capturedSendVectors = false;
            const uint64_t upcallKindFlags = workloopUpcall
                ? (0x00400000ULL | 0x00080000ULL)
                : (anonymousEvent
                    ? (isEventManager ? (0x00100000ULL | 0x00080000ULL) : 0x00080000ULL)
                    : 0ULL);
            const uint64_t prioFlags = isEventManager ? 0ULL : (0x00004000ULL | qos);
            const uint64_t flags = upcallKindFlags | 0x00200000ULL | 0x00040000ULL |
                prioFlags | (initialized ? 0x00020000ULL : 0ULL) |
                ((priority & 0x80000000U) ? 0x00010000ULL : 0ULL) |
                ((priority & 0x08000000U) ? 0x01000000ULL : 0ULL);
            ++worker.calls;
            if (!eventUpcall) ++worker.rootCalls;
            // libdispatch's anonymous kevent/timer/manager path (_dispatch_mgr_invoke,
            // WQ_FLAG_THREAD_KEVENT) is single-threaded and asserts exclusive ownership
            // of the manager lock (brk #1 at cache+0x2eb033cc if two workers enter
            // concurrently). Serialize anonymousEvent deliveries across the worker pool.
            // Release `guestGate` BEFORE acquiring `anonymousEventMutex` so we never
            // nest `anonymousEventMutex` inside `guestGate` (AB-BA deadlock if the
            // holder of `anonymousEventMutex` traps into a syscall and waits for `guestGate`).
            GuestWaitLeave();
            std::unique_lock<std::mutex> anonymousLock;
            if (anonymousEvent) {
                anonymousLock = std::unique_lock<std::mutex>(anonymousEventMutex);
                if (stopping.load(std::memory_order_acquire) ||
                    session->stopRequested.load(std::memory_order_acquire)) {
                    anonymousLock.unlock();
                    GuestWaitEnter();
                    if (managerEvent) hm_process_finish_manager(process);
                    if (timerEvent) hm_process_finish_timer(process);
                    GuestWaitLeave();
                    break;
                }
            }
            if (sigsetjmp(jump, 1) == 0) {
                activeProbe = &jump;
                // Registered ARM64e C function pointers use IA/zero. Failed
                // authentication stays invalid and is caught by this guard.
                const auto authenticated = hm_pac_auth_function(entry);
                hm_sync_guest_x18_with_data_delta(self + tsd, cache);
                hm_enter_workqueue_thread(reinterpret_cast<void *>(authenticated),
                    reinterpret_cast<void *>(workerSp),
                    reinterpret_cast<void *>(self), port,
                    reinterpret_cast<void *>(worker.allocation + Guard), eventUpcall ? eventList : nullptr,
                    flags, eventUpcall ? 1 : 0);
                worker.diagnostics = "pthread-entry-returned-unexpectedly";
            }
            if (anonymousLock.owns_lock()) anonymousLock.unlock();
            if (!guestGateHeld) GuestWaitEnter();
            activeProbe = nullptr;
            if (workerParked) {
                initialized = true;
                ++worker.parks;
                if (!eventUpcall) ++worker.rootParks;
                if (worker.workloop) hm_process_finish_workloop(process, worker.workloop);
                if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
                    CurrentSession().activeWorkers[guestWorkerSlot].workloop.store(
                        0, std::memory_order_release);
                }
                if (managerEvent) hm_process_finish_manager(process);
                if (timerEvent) hm_process_finish_timer(process);
            }
            if (anonymousLock.owns_lock()) anonymousLock.unlock();
            if (!workerParked) {
                worker.pc = faultPc; worker.lr = faultLr; worker.address = faultAddress;
                worker.signal = caughtSignal; worker.syscall = lastSyscall;
                if (lastSyscall == 521 && activeGuest && faultArguments[4]) {
                    char abortReason[128] {};
                    for (size_t i = 0; i + 1 < sizeof(abortReason); ++i) {
                        char byte = 0;
                        if (hm_guest_copy_in(activeGuest, faultArguments[4] + i,
                                reinterpret_cast<uint8_t *>(&byte), 1) || !byte) break;
                        abortReason[i] = byte >= 32 && byte < 127 ? byte : '?';
                    }
                    uint64_t sigWord = 0;
                    std::memcpy(&sigWord, reinterpret_cast<const void *>(self), sizeof(sigWord));
                    OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                        "Workqueue abort_with_payload: reason='%{public}s' code=0x%{public}llx self=0x%{public}llx sig=0x%{public}llx x18=0x%{public}llx init=%{public}d calls=%{public}llu parks=%{public}llu frames=%{public}zu f0=0x%{public}llx f1=0x%{public}llx f2=0x%{public}llx f3=0x%{public}llx",
                        abortReason, (unsigned long long)faultArguments[1],
                        (unsigned long long)self, (unsigned long long)sigWord,
                        (unsigned long long)faultVolatile[10], initialized ? 1 : 0,
                        (unsigned long long)worker.calls, (unsigned long long)worker.parks,
                        faultFrameCount,
                        faultFrameCount > 0 ? (unsigned long long)(faultFrames[0] - guestBegin) : 0ULL,
                        faultFrameCount > 1 ? (unsigned long long)(faultFrames[1] - guestBegin) : 0ULL,
                        faultFrameCount > 2 ? (unsigned long long)(faultFrames[2] - guestBegin) : 0ULL,
                        faultFrameCount > 3 ? (unsigned long long)(faultFrames[3] - guestBegin) : 0ULL);
                } else if (worker.signal == 5 && activeGuest && faultArguments[0] >= 0x10000ULL) {
                    // Log BSInvalidParameterAssert / __bs_set_crash_log_message string in x0.
                    char trapMsg[256] = {};
                    for (size_t i = 0; i + 1 < sizeof(trapMsg); ++i) {
                        char byte = 0;
                        if (hm_guest_copy_in(activeGuest, faultArguments[0] + i,
                                reinterpret_cast<uint8_t *>(&byte), 1) || !byte) break;
                        trapMsg[i] = byte >= 32 && byte < 127 ? byte : '?';
                    }
                    if (trapMsg[0]) {
                        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                            "Workqueue SIGTRAP message pid=%{public}llu worker=%{public}llu: '%{public}s'",
                            (unsigned long long)CurrentSession().logicalPid,
                            (unsigned long long)id, trapMsg);
                    }
                }
                std::ostringstream detail;
                detail << "args" << std::hex;
                for (auto value : faultArguments) detail << " 0x" << value;
                detail << " x8..x18";
                for (auto value : faultVolatile) detail << " 0x" << value;
                detail << " x19..x30";
                for (auto value : faultRegisters) detail << " 0x" << value;
                detail << " targetForSymbolication=0x" << hm_pac_strip_instruction(faultVolatile[0]);
                detail << " frames";
                for (size_t n = 0; n < faultFrameCount; ++n) detail << " 0x" << faultFrames[n];
                detail << " kevents dropped=" << std::dec << keventCallDropped << std::hex;
                for (size_t n = 0; n < keventCallCount; ++n) {
                    const auto &event = keventCalls[n];
                    detail << " [delivery=" << event.delivery << " wl=0x" << event.workloop
                        << " flags=0x" << event.syscallFlags << " words";
                    for (auto word : event.words) detail << " 0x" << word;
                    detail << ']';
                }
                detail << " console=";
                detail.write(guestConsole, guestConsoleSize);
                if (machSendRequestSize) {
                    detail << " machSendRequest=";
                    constexpr char hex[] = "0123456789abcdef";
                    for (size_t n = 0; n < machSendRequestSize; ++n)
                        detail << hex[machSendRequest[n] >> 4] << hex[machSendRequest[n] & 15];
                }
                if (capturedSendVectors) {
                    detail << " sendVectors=";
                    constexpr char hex[] = "0123456789abcdef";
                    for (auto byte : machSendVectors) detail << hex[byte >> 4] << hex[byte & 15];
                }
                detail << " traps";
                const auto first = trapTraceCount < trapTraceCapacity ? 0 : trapTraceNext;
                for (size_t n = 0; n < trapTraceCount; ++n) {
                    const auto &record = trapTrace[(first + n) % trapTraceCapacity];
                    if (record.number == -1000) continue;
                    detail << " [" << std::dec << record.number << " pc=0x" << std::hex << record.pc
                        << " r0=0x" << record.result[0];
                    for (size_t n = 0; n < std::size(record.arguments); ++n) detail << " a" << n << "=0x" << record.arguments[n];
                    detail << ']';
                }
                worker.diagnostics += detail.str();
                sigaltstack(nullptr, &hostSignalStack);
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                    "Workqueue exit: worker=%{public}llu first=%{public}d retired=%{public}d faults=%{public}u signal=%{public}d syscall=%{public}lld pc=0x%{public}llx lr=0x%{public}llx address=0x%{public}llx frames=%{public}zu f0=0x%{public}llx f1=0x%{public}llx f2=0x%{public}llx f3=0x%{public}llx f4=0x%{public}llx f5=0x%{public}llx",
                    (unsigned long long)id, worker.primaryFault ? 1 : 0,
                    worker.retired ? 1 : 0, worker.startupFaults, worker.signal,
                    (long long)worker.syscall, (unsigned long long)worker.pc,
                    (unsigned long long)worker.lr, (unsigned long long)worker.address,
                    faultFrameCount,
                    faultFrameCount > 0 ? (unsigned long long)faultFrames[0] : 0ULL,
                    faultFrameCount > 1 ? (unsigned long long)faultFrames[1] : 0ULL,
                    faultFrameCount > 2 ? (unsigned long long)faultFrames[2] : 0ULL,
                    faultFrameCount > 3 ? (unsigned long long)faultFrames[3] : 0ULL,
                    faultFrameCount > 4 ? (unsigned long long)faultFrames[4] : 0ULL,
                    faultFrameCount > 5 ? (unsigned long long)faultFrames[5] : 0ULL);
                {
                    const std::string fullDiag = detail.str();
                    const std::string diagSnippet = fullDiag.substr(0, 700);
                    OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                        "SimWorkqueue fault detail pid=%{public}llu exe=%{public}s worker=%{public}llu: %{public}s",
                        (unsigned long long)CurrentSession().logicalPid,
                        CurrentSession().customArgv.empty() ? "?" : CurrentSession().customArgv[0].c_str(),
                        (unsigned long long)id, diagSnippet.c_str());
                    const size_t consolePos = fullDiag.find(" console=");
                    if (consolePos != std::string::npos) {
                        const size_t consoleEnd = fullDiag.find(" traps ", consolePos);
                        const size_t len = (consoleEnd == std::string::npos)
                            ? fullDiag.size() - consolePos
                            : consoleEnd - consolePos;
                        for (size_t off = 0; off < len && off < 3200; off += 800) {
                            const std::string chunk = fullDiag.substr(consolePos + off, std::min<size_t>(800, len - off));
                            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                                "SimWorkqueue console pid=%{public}llu exe=%{public}s worker=%{public}llu off=%{public}zu: %{public}s",
                                (unsigned long long)CurrentSession().logicalPid,
                                CurrentSession().customArgv.empty() ? "?" : CurrentSession().customArgv[0].c_str(),
                                (unsigned long long)id, off, chunk.c_str());
                        }
                    }
                    EmitCrashTrapsAndFlightFile(
                        CurrentSession().logicalPid,
                        CurrentSession().customArgv.empty() ? "?" : CurrentSession().customArgv[0].c_str(),
                        "workqueue",
                        id,
                        worker.signal,
                        worker.syscall,
                        worker.pc,
                        worker.lr,
                        worker.address,
                        cache ? reinterpret_cast<uintptr_t>(cache->base) : 0ULL,
                        fullDiag);
                    if (worker.syscall == 1 && faultFrameCount > 0 && faultFrames[0] > 0x80) {
                        uint8_t code[128] {};
                        const uint64_t codeStart = faultFrames[0] - 0x60;
                        if (hm_guest_copy_in(cache, codeStart, code, sizeof(code)) == 0) {
                            char hexBuf[sizeof(code) * 2 + 1] {};
                            constexpr char hex[] = "0123456789abcdef";
                            for (size_t bi = 0; bi < sizeof(code); ++bi) {
                                hexBuf[bi * 2] = hex[code[bi] >> 4];
                                hexBuf[bi * 2 + 1] = hex[code[bi] & 15];
                            }
                            const uint64_t cacheOff = faultFrames[0] - reinterpret_cast<uintptr_t>(cache->base);
                            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                                "SimWorkqueue exitCode pid=%{public}llu exe=%{public}s f0=cache+0x%{public}llx start=0x%{public}llx bytes=%{public}s",
                                (unsigned long long)CurrentSession().logicalPid,
                                CurrentSession().customArgv.empty() ? "?" : CurrentSession().customArgv[0].c_str(),
                                (unsigned long long)cacheOff, (unsigned long long)codeStart, hexBuf);
                        }
                    }
                }
                if (worker.workloop) hm_process_finish_workloop(process, worker.workloop);
                if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
                    CurrentSession().activeWorkers[guestWorkerSlot].workloop.store(
                        0, std::memory_order_release);
                }
                if (managerEvent) {
                    hm_process_finish_manager(process);
                }
                if (timerEvent) hm_process_finish_timer(process);
                // Clear per-upcall libdispatch TSD pointers (queue, basepri,
                // wlh, and especially TSD+0xe8 __TSD_DISPATCH_DEFERRED_ITEMS
                // which points at the aborted stack frame &di). Otherwise the
                // next upcall on this worker sees non-zero TSD+0xe8, calls
                // free() on the stale stack address in a loop, and can fault
                // while holding _dispatch_mgr_q's lock.
                {
                    const uint64_t zero = 0;
                    static constexpr uint64_t kDispatchTransientTsds[] = {
                        0x28, 0xa0, 0xa8, 0xb0, 0xb8, 0xc8, 0xd8, 0xe0, 0xe8, 0xf0
                    };
                    for (uint64_t offset : kDispatchTransientTsds) {
                        std::memcpy(reinterpret_cast<void *>(self + tsd + offset),
                            &zero, sizeof(zero));
                    }
                    if (dq) {
                        std::memcpy(reinterpret_cast<void *>(self + tsd + dq),
                            &zero, sizeof(zero));
                    }
                }
                // Progressive backoff when a workqueue worker repeatedly faults
                // (e.g. UserEventAgent throwing uncaught NSException in a loop)
                // so it cannot peg host CPU cores at 100%+.
                {
                    static thread_local uint64_t lastFaultNs = 0;
                    static thread_local uint32_t faultBurst = 0;
                    struct timespec ts {};
                    clock_gettime(CLOCK_MONOTONIC, &ts);
                    const uint64_t nowNs = static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL
                        + static_cast<uint64_t>(ts.tv_nsec);
                    if (lastFaultNs && (nowNs - lastFaultNs) < 5000000000ULL) {
                        ++faultBurst;
                    } else {
                        faultBurst = 1;
                    }
                    lastFaultNs = nowNs;
                    if (faultBurst >= 4) {
                        usleep(std::min<uint32_t>(faultBurst, 20U) * 10000U);
                    }
                }
            }
            GuestWaitLeave();
        }
        if (attached) hm_process_detach_thread(process);
        guestWorker = false; guestStopping = nullptr; activeGuest = nullptr; activeProcess = nullptr;
    }

void GuestWorkers::RunDynamic() {
        GuestSessionScope sessionScope(*session);
        SetGuestHostThreadName('d', session);
        ElevateAssistiveTouchWorkerPriority(session);
#ifdef HM_HAS_AOT_TARGET
        HmTargetScope targetScope(cache->target.get());
#endif
        activeProcess = process; activeGuest = cache; activeApp = app;
        sigset_t unblock;
        sigemptyset(&unblock);
        sigaddset(&unblock, SIGTRAP);
        sigaddset(&unblock, SIGSEGV);
        sigaddset(&unblock, SIGBUS);
        sigaddset(&unblock, SIGILL);
        pthread_sigmask(SIG_UNBLOCK, &unblock, nullptr);
        guestBegin = reinterpret_cast<uintptr_t>(cache->base); guestEnd = guestBegin + cache->span;
        bootstrapBegin = reinterpret_cast<uintptr_t>(cache->bootstrapBase);
        bootstrapEnd = bootstrapBegin + cache->bootstrapSpan;
        guestStopping = &stopping; guestWorker = true; dynamicGuest = true; stopUnknownSyscall = true;
        while (!stopping.load(std::memory_order_acquire) && !session->stopRequested.load(std::memory_order_acquire)) {
            HmDynamicThreadStart start {};
            uint32_t slot = 0;
            for (; slot < DynamicSlots; ++slot) {
                if (hm_process_pop_dynamic_thread(process, slot, &start)) break;
            }
            if (slot == DynamicSlots) {
                hm_process_wait_dynamic_thread(process, 500);
                continue;
            }
            GuestWaitEnter();
            if (stopping.load(std::memory_order_acquire) || session->stopRequested.load(std::memory_order_acquire)) {
                hm_process_finish_dynamic_thread(process, slot);
                GuestWaitLeave();
                break;
            }
            {
                std::lock_guard<std::mutex> dynLock(dynamicMutex);
                ++dynamicCalls;
                ++dynamicHostsBusy;
                if (!stopping.load(std::memory_order_acquire) &&
                    dynamicHostsBusy >= dynamicHostsLaunched &&
                    dynamicHostsLaunched < DynamicHostCount) {
                    const size_t nextIdx = dynamicHostsLaunched++;
                    dynamicHosts[nextIdx] = std::thread([this] { RunDynamic(); });
                }
            }
            uint64_t ignoredStart = 0, ignoredEntry = 0, tsdOffset = 224, ignoredDispatchQueue = 0;
            hm_process_get_bsdthread_registration(process, &ignoredStart, &ignoredEntry, &tsdOffset, &ignoredDispatchQueue);
            const uint64_t initialTsd = start.slot & 0x80000000U ? start.state.x[0] + tsdOffset : 0;
            const uint32_t port = (start.slot & 0x7fffffffU) == slot ?
                hm_process_attach_dynamic_thread(process, slot, initialTsd) : 0;
            if (!port || port != start.port) {
                std::ostringstream detail;
                detail << "dynamic-thread-attachment-failed id=0x" << std::hex << start.id
                    << " slot=" << std::dec << slot << " expectedPort=0x" << std::hex << start.port
                    << " attachedPort=" << port;
                {
                    std::lock_guard<std::mutex> dynLock(dynamicMutex);
                    dynamicDiagnostics = detail.str();
                    dynamicPrimaryFault = Stop();
                }
                // Finish owns object-aware detach/TLS cleanup even when attach
                // failed, and consumes the runner's reference exactly once.
                {
                    std::lock_guard<std::mutex> dynLock(dynamicMutex);
                    if (dynamicHostsBusy > 0) --dynamicHostsBusy;
                }
                hm_process_finish_dynamic_thread(process, slot);
                GuestWaitLeave();
                continue;
            }

            workerParked = false; caughtSignal = 0; trapCount = 0; cancelledByScheduler = false;
            guestDynamicSlot = slot < 16 ? slot : 0xffffffffU;
            dynamicNormalExit = false;
            dynamicExitStackAddr = 0;
            dynamicExitFreeSize = 0;
            dynamicExitKport = 0;
            dynamicExitSem = 0;
            dynamicSyscallLogCount = 0;
            faultPc = faultAddress = faultLr = 0; lastSyscall = 0; unsupportedDarwinCall = false;
            faultFrameCount=0;std::fill(std::begin(faultArguments),std::end(faultArguments),0);
            trapTraceCount = trapTraceNext = 0; guestConsoleSize = 0;
            machSendRequestSize = machRequestSize = 0; capturedSendVectors = false;
            uint32_t kport = 0;
            const int kportRead = start.slot & 0x80000000U ?
                hm_guest_copy_in(cache, start.state.x[0] + 248, reinterpret_cast<uint8_t *>(&kport), sizeof(kport)) : 0;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "Dynamic entry slot=%{public}u pc=0x%{public}llx sp=0x%{public}llx kport=0x%{public}x read=%{public}d",
                slot, (unsigned long long)start.state.pc, (unsigned long long)start.state.sp, kport, kportRead);
            sigjmp_buf jump;
            if (sigsetjmp(jump, 1) == 0) {
                activeProbe = &jump;
                // Let the creator and other native workers run while this guest
                // thread executes. Trap entry reacquires the same gate.
                GuestWaitLeave();
                uint64_t dynTsd = initialTsd ? initialTsd : hm_process_tsd_base(process);
                if (cache && cache->sharedTextMode) {
                    if (!dynTsd) dynTsd = hm_bootstrap_shared_text_tsd_page();
                    hm_write_guest_x18_shared_text_slots(dynTsd, cache);
                }
                start.state.x[18] = dynTsd;
                hm_enter_guest_state(&start.state);
                {
                    std::lock_guard<std::mutex> dynLock(dynamicMutex);
                    dynamicDiagnostics = "dynamic-guest-state-entry-returned-unexpectedly";
                }
            }
            GuestWaitEnter();
            activeProbe = nullptr;
            const bool normalExit = dynamicNormalExit;
            const uint64_t exitStackAddr = dynamicExitStackAddr;
            const uint64_t exitFreeSize = dynamicExitFreeSize;
            const uint32_t exitKport = dynamicExitKport;
            const uint32_t exitSem = dynamicExitSem;
            dynamicNormalExit = false;
            dynamicExitStackAddr = 0;
            dynamicExitFreeSize = 0;
            dynamicExitKport = 0;
            dynamicExitSem = 0;
            if (!normalExit && !cancelledByScheduler &&
                    !stopping.load(std::memory_order_acquire) &&
                    !session->stopRequested.load(std::memory_order_acquire) &&
                    !hm_process_is_stopping(process)) {
                const bool startupFault =
                    !CurrentSession().g_establishedWindow.load(std::memory_order_relaxed);
                bool localPrimary = false, localRetired = false;
                uint32_t localStartupFaults = 0;
                {
                    std::lock_guard<std::mutex> dynLock(dynamicMutex);
                    if (startupFault) {
                        ++dynamicStartupFaults;
                        dynamicPrimaryFault = dynamicStartupFaults == 1;
                        dynamicRetired = dynamicStartupFaults >= 2;
                    }
                    localPrimary = dynamicPrimaryFault;
                    localRetired = dynamicRetired;
                    localStartupFaults = dynamicStartupFaults;
                    if (dynamicDiagnostics.empty()) {
                        std::ostringstream detail;
                        detail << "dynamic-guest-exit-fault signal=" << caughtSignal
                            << " syscall=" << lastSyscall << " pc=0x" << std::hex << faultPc;
                        dynamicDiagnostics = detail.str();
                    }
                }
                const bool retireWorker = startupFault && !localRetired;
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                    "Dynamic worker exit: slot=%{public}u first=%{public}d retired=%{public}d faults=%{public}u signal=%{public}d syscall=%{public}lld pc=0x%{public}llx addr=0x%{public}llx",
                    slot, localPrimary ? 1 : 0, localRetired ? 1 : 0,
                    localStartupFaults, caughtSignal,
                    (long long)lastSyscall, (unsigned long long)faultPc,
                    (unsigned long long)faultAddress);
                std::ostringstream faultDetails;
                faultDetails << "lr=0x" << std::hex << faultLr << " addr=0x" << faultAddress;
#if defined(__linux__) || defined(__OHOS__)
                auto appendModule = [&](const char *label, uint64_t addr) {
                    if (addr < 0x1000) return;
                    Dl_info dl {};
                    if (dladdr(reinterpret_cast<const void *>(addr), &dl) && dl.dli_fbase) {
                        const char *path = dl.dli_fname ? dl.dli_fname : "?";
                        const char *slash = std::strrchr(path, '/');
                        const char *baseName = (slash && slash[1]) ? slash + 1 : path;
                        const uint64_t off = addr - reinterpret_cast<uintptr_t>(dl.dli_fbase);
                        faultDetails << " " << label << "=" << baseName << "+0x" << std::hex << off;
                        if (dl.dli_sname && dl.dli_saddr) {
                            const uint64_t symOff = addr - reinterpret_cast<uintptr_t>(dl.dli_saddr);
                            faultDetails << "(" << dl.dli_sname << "+0x" << symOff << ")";
                        }
                    }
                };
                appendModule("pcMod", faultPc);
                appendModule("lrMod", faultLr);
#endif
                faultDetails << " args=";
                for (auto argument:faultArguments) faultDetails << " 0x" << argument;
                faultDetails << " frames=";
                for(size_t frame=0;frame<std::min<size_t>(faultFrameCount,16);++frame) {
                    faultDetails << " 0x" << faultFrames[frame];
#if defined(__linux__) || defined(__OHOS__)
                    if (frame < 8 && faultFrames[frame] >= 0x1000) {
                        Dl_info dl {};
                        if (dladdr(reinterpret_cast<const void *>(faultFrames[frame]), &dl) && dl.dli_fbase) {
                            const char *path = dl.dli_fname ? dl.dli_fname : "?";
                            const char *slash = std::strrchr(path, '/');
                            const char *baseName = (slash && slash[1]) ? slash + 1 : path;
                            const uint64_t off = faultFrames[frame] - reinterpret_cast<uintptr_t>(dl.dli_fbase);
                            faultDetails << "[" << baseName << "+0x" << off << "]";
                        }
                    }
#endif
                }
                if (lastSyscall==-47 && (faultArguments[1]&1)) {
                    const auto bytes=std::min<uint64_t>(faultArguments[2]>>32,96);
                    uint8_t request[96] {};
                    if(bytes && !hm_guest_copy_in(cache,faultArguments[0],request,bytes)) {
                        static constexpr char hex[]="0123456789abcdef";
                        faultDetails << " request=";
                        for(size_t byte=0;byte<bytes;++byte)
                            faultDetails << hex[request[byte]>>4] << hex[request[byte]&15];
                    }
                }
                OH_LOG_Print(LOG_APP,LOG_ERROR,0x484d,"HarmoniosGuest",
                    "Dynamic worker details slot=%{public}u %{public}s",slot,faultDetails.str().c_str());
                EmitCrashTrapsAndFlightFile(
                    CurrentSession().logicalPid,
                    CurrentSession().customArgv.empty() ? "?" : CurrentSession().customArgv[0].c_str(),
                    "dynamic",
                    slot,
                    caughtSignal,
                    lastSyscall,
                    faultPc,
                    faultLr,
                    faultAddress,
                    cache ? reinterpret_cast<uintptr_t>(cache->base) : 0ULL,
                    faultDetails.str());

                if (retireWorker) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGuest",
                        "Retired startup dynamic worker slot=%{public}u; root remains live", slot);
                }
            }
            if (normalExit) {
                hm_process_finish_bsdthread(process, slot, exitStackAddr,
                    exitFreeSize, exitKport, exitSem);
            } else {
                hm_process_finish_dynamic_thread(process, slot);
            }
            {
                std::lock_guard<std::mutex> dynLock(dynamicMutex);
                if (dynamicHostsBusy > 0) --dynamicHostsBusy;
            }
            GuestWaitLeave();
        }
        activeProbe = nullptr;
        dynamicGuest = false; guestWorker = false; guestStopping = nullptr;
        activeGuest = nullptr; activeApp = nullptr; activeProcess = nullptr;
    }

bool GuestWorkers::Start() {
        hm_process_set_wait_hooks(process, DarwinWaitLeave, DarwinWaitEnter);
        const uint32_t requestedWorkers = session
            ? session->workqueueWorkerCount.load(std::memory_order_acquire) : 0;
        const bool vthreadPoolEnabled = hm::HmVThreadPool::IsEnabled();
        if (requestedWorkers > 0) {
            size_t count = requestedWorkers;
            // configd's plugin workloops issue concurrent synchronous SCDynamicStore
            // Mach RPCs back to configd's own server workloop; capping it to 6 workers
            // starves the server workloop and self-deadlocks configd & SpringBoard.
            if (session && !session->customArgv.empty() &&
                session->customArgv[0].find("/configd") != std::string::npos &&
                count < 16) {
                count = 16;
            }
            activeWorkerCount = std::min<size_t>(count, std::size(workers));
        } else if (NeedsDeepWorkerPool(session)) {
            // Keep 16 workers for deep-fanout daemons (lsd, cfprefsd, securityd,
            // dasd, wifid, chronod) until guest workqueue threads are multiplexed
            // onto HmVThreadPool; cutting them to 8 starves lsd workloops on boot.
            activeWorkerCount = 16;
        } else if (session && session->headless.load(std::memory_order_acquire)) {
            activeWorkerCount = IsInteractivePrioritySession(session) ? 8 : (vthreadPoolEnabled ? 4 : 6);
        } else {
            activeWorkerCount = IsInteractivePrioritySession(session) ? 24 : (vthreadPoolEnabled ? 6 : 8);
        }
        // All mappings are registered before concurrent host threads exist.
        for (size_t i = 0; i < activeWorkerCount; ++i) {
            auto &worker = workers[i];
            if (hm_guest_vm_map(cache, &worker.allocation, Allocation, Guard - 1, 1, 3) ||
                hm_cache_vm_protect(cache, worker.allocation, Guard, 0, 0) ||
                hm_cache_vm_protect(cache, worker.allocation + Allocation - Guard, Guard, 0, 0)) {
                hm_process_set_wait_hooks(process, nullptr, nullptr);
                return false;
            }
        }
        hm_process_set_dynamic_thread_validator(process, ValidateDynamicThreadState);
        // Main guest enters userspace with guestGate released (matching Run and
        // RunDynamic) and reacquires it on Darwin traps via DynamicGuestGateGuard.
        guestStopping = &stopping;
        {
            std::lock_guard<std::mutex> wLock(workersMutex);
            const size_t initialWorkers = std::min<size_t>(
                activeWorkerCount,
                IsInteractivePrioritySession(session) ? 4u : 2u);
            workersLaunched = initialWorkers;
            workersBusy = 0;
            for (size_t i = 0; i < initialWorkers; ++i)
                workers[i].host = std::thread([this, i] { Run(workers[i], 0x10000 + i); });
        }
        {
            std::lock_guard<std::mutex> dynLock(dynamicMutex);
            dynamicHostsLaunched = 1;
            dynamicHostsBusy = 0;
            dynamicHosts[0] = std::thread([this] { RunDynamic(); });
        }
        if (session && session->diagnosticTimeoutSeconds > 0) {
            if (hm::HmVThreadPool::IsEnabled()) {
                const auto delay = std::chrono::seconds(session->diagnosticTimeoutSeconds);
                sharedTimerId = hm::HmVThreadPool::Global().ScheduleTimer(
                    std::chrono::duration_cast<std::chrono::milliseconds>(delay),
                    [this]() {
                        timedOut.store(true, std::memory_order_release);
                        Stop();
                    });
            } else {
                timer = std::thread([this] {
                    GuestSessionScope sessionScope(*session);
                    std::unique_lock<std::mutex> lock(timerMutex);
                    const auto limit = session->diagnosticTimeoutSeconds;
                    if (!timerCondition.wait_for(lock, std::chrono::seconds(limit), [this] { return timerDone; })) {
                        timedOut.store(true, std::memory_order_release);
                        Stop();
                    }
                });
            }
        }
        return true;
    }

std::string GuestWorkers::Finish() {
        Stop();
        hm_process_wake_workqueue(process);
        { std::lock_guard<std::mutex> lock(timerMutex); timerDone = true; }
        timerCondition.notify_all();
        GuestWaitLeave();
        for (size_t idx = 0; ; ++idx) {
            std::thread toJoin;
            {
                std::lock_guard<std::mutex> wLock(workersMutex);
                if (idx >= workersLaunched) break;
                toJoin = std::move(workers[idx].host);
            }
            if (toJoin.joinable()) toJoin.join();
        }
        for (size_t idx = 0; ; ++idx) {
            std::thread toJoin;
            {
                std::lock_guard<std::mutex> dynLock(dynamicMutex);
                if (idx >= dynamicHostsLaunched) break;
                toJoin = std::move(dynamicHosts[idx]);
            }
            if (toJoin.joinable()) toJoin.join();
        }
        hm_process_set_dynamic_thread_validator(process, nullptr);
        if (sharedTimerId != 0) {
            hm::HmVThreadPool::Global().CancelTimer(sharedTimerId);
            sharedTimerId = 0;
        }
        if (timer.joinable()) timer.join();
        guestStopping = nullptr;
        std::ostringstream out;
        out << " guest workers";
        for (auto &worker : workers) {
            out << " [calls=" << worker.calls << " parks=" << worker.parks << " workloop=0x" << std::hex
                << worker.workloop << " pc=0x" << worker.pc << " lr=0x" << worker.lr << std::dec
                << " signal=" << worker.signal << " syscall=" << worker.syscall << " rootCalls=" << worker.rootCalls
                << " rootParks=" << worker.rootParks << " address=0x" << std::hex << worker.address
                << std::dec << " primaryFault=" << worker.primaryFault << " retired=" << worker.retired
                << " startupFaults=" << worker.startupFaults << ' ' << worker.diagnostics << ']';
        }
        out << " dynamic [calls=" << dynamicCalls << " primaryFault=" << dynamicPrimaryFault
            << " retired=" << dynamicRetired << " startupFaults=" << dynamicStartupFaults
            << ' ' << dynamicDiagnostics << ']';
        return out.str();
    }
#endif

bool IsInteractivePrioritySession(const GuestSessionState *session) {
    if (!session || session->customArgv.empty()) return true;
    const std::string &exe = session->customArgv[0];
    if (exe.find("SpringBoard") != std::string::npos ||
        exe.find("backboardd") != std::string::npos ||
        exe.find("assistivetouchd") != std::string::npos ||
        exe.find("AssistiveTouch") != std::string::npos ||
        exe.find("/launchd") != std::string::npos ||
        exe.find("runningboardd") != std::string::npos) {
        return true;
    }
    return exe.find(".app/") != std::string::npos &&
           exe.find(".appex/") == std::string::npos &&
           exe.find("PosterBoard") == std::string::npos &&
           exe.find("Spotlight.app/") == std::string::npos;
}
bool NeedsDeepWorkerPool(const GuestSessionState *session) {
    if (!session || session->customArgv.empty()) return false;
    const std::string &exe = session->customArgv[0];
    return exe.find("/dasd") != std::string::npos ||
           exe.find("/chronod") != std::string::npos ||
           exe.find("/cfprefsd") != std::string::npos ||
           exe.find("/lsd") != std::string::npos ||
           exe.find("/wifid") != std::string::npos ||
           exe.find("/bluetoothd") != std::string::npos ||
           exe.find("/securityd") != std::string::npos ||
           exe.find("/configd") != std::string::npos ||
           exe.find("/containermanagerd") != std::string::npos ||
           exe.find("PosterBoard") != std::string::npos;
}
} // namespace hm::probe
