#include "internal.h"
#include "probe_agent.h"
#include "process_profile.h"
#include "guest_registry.h"
#include "kits/audio/audio_kit.h"
#include "../objc_aot.h"
#if defined(__aarch64__)
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif
#endif
#include "entry_prologue.h"
#include "mach_receive.h"
#include "ca_renderer_state.h"
#include <sched.h>
#include <sys/time.h>

namespace hm::probe {
namespace {
struct GuestTsdCache {
    const HmProcess *process = nullptr;
    uint64_t base = 0;
    std::atomic<uint64_t> *tlsCounter = nullptr;
    std::atomic<uint64_t> *x18Matches = nullptr;
    GuestSessionState *session = nullptr;
    bool valid = false;
    bool fastReady = false;
};
thread_local GuestTsdCache guestTsdCache;

void RecordGuestX18Mismatch(GuestSessionState &session, uint64_t pc, uint64_t lr, uint64_t got, uint64_t expected) noexcept
{
    const auto idx = session.tlsX18Mismatches.fetch_add(1, std::memory_order_relaxed);
    if (idx < std::size(session.tlsX18MismatchLog)) {
        session.tlsX18MismatchLog[idx] = {pc, lr, got, expected};
    }
}

uint64_t GuestTsdBase(HmProcess *process)
{
    if (!guestTsdCache.valid || guestTsdCache.process != process) {
        guestTsdCache.fastReady = false;
        guestTsdCache.process = process;
        guestTsdCache.base = hm_process_tsd_base(process);
        guestTsdCache.valid = true;
    }
    return guestTsdCache.base;
}
}

#if defined(__aarch64__)
void SyncCurrentGuestX18() noexcept
{
    uint64_t tsd = (guestTsdCache.valid && guestTsdCache.process == activeProcess) ? guestTsdCache.base : 0;
    if (!tsd && activeProcess) tsd = GuestTsdBase(activeProcess);
    hm_sync_guest_x18_with_data_delta(tsd, activeGuest);
}

void FlushGuestX18Audit(GuestSessionState &session)
{
    const auto matches = session.tlsX18Matches.load(std::memory_order_relaxed);
    const auto mismatches = session.tlsX18Mismatches.load(std::memory_order_relaxed);
    const auto prevLogged = session.tlsX18LoggedMismatches.exchange(mismatches, std::memory_order_relaxed);
    static thread_local uint64_t lastLoggedMatches = 0;
    const bool matchMilestone = matches > lastLoggedMatches &&
        (lastLoggedMatches == 0 || matches - lastLoggedMatches >= 50000ULL);
    if (mismatches > prevLogged || (prevLogged == 0 && matchMilestone)) {
        lastLoggedMatches = matches;
        const auto gBegin = session.g_guestBegin;
        OH_LOG_Print(LOG_APP, mismatches ? LOG_WARN : LOG_INFO, 0x484d, "HarmoniosTlsX18",
            "guest=%{public}llu x18Audit matches=%{public}llu mismatches=%{public}llu",
            (unsigned long long)session.logicalPid,
            (unsigned long long)matches, (unsigned long long)mismatches);
        const size_t limit = std::min<size_t>(mismatches, std::size(session.tlsX18MismatchLog));
        for (size_t i = prevLogged; i < limit; ++i) {
            const auto &m = session.tlsX18MismatchLog[i];
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosTlsX18",
                "x18Mismatch[%{public}zu] pc=0x%{public}llx (cache+0x%{public}llx) lr=0x%{public}llx got=0x%{public}llx expected=0x%{public}llx",
                i, (unsigned long long)m.pc,
                (unsigned long long)(m.pc >= gBegin ? m.pc - gBegin : 0ULL),
                (unsigned long long)m.lr,
                (unsigned long long)m.got, (unsigned long long)m.expected);
        }
    }
}
#endif

bool TryFastGuestTlsBreakpoint(const siginfo_t *info, void *context) noexcept
{
#if defined(__OHOS__) && defined(__aarch64__)
    if (!guestTsdCache.fastReady || !context || !info || info->si_code != TRAP_BRKPT ||
            guestTsdCache.process != activeProcess || !activeProbe ||
            (guestStopping && guestStopping->load(std::memory_order_relaxed))) {
        return false;
    }
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const auto pc = static_cast<uintptr_t>(state.pc);
    if (pc < guestBegin || pc >= guestEnd || (pc & 3)) return false;
    const auto instruction = *reinterpret_cast<const uint32_t *>(pc);
    if ((instruction & 0xfffffc1fU) != 0xd4294000U) return false;
    const auto reg = (instruction >> 5) & 31;
    const uint64_t expected = guestTsdCache.base;
    if (state.regs[18] == expected) {
        if (guestTsdCache.x18Matches) guestTsdCache.x18Matches->fetch_add(1, std::memory_order_relaxed);
    } else {
        if (guestTsdCache.session) RecordGuestX18Mismatch(*guestTsdCache.session, pc, state.regs[30], state.regs[18], expected);
        state.regs[18] = expected;
    }
    if (activeGuest && activeGuest->sharedTextMode) {
        const uint64_t effectiveTsd = state.regs[18] ? state.regs[18] : hm_bootstrap_shared_text_tsd_page();
        state.regs[18] = effectiveTsd;
        const uint16_t off = activeGuest->tlsDeltaX18Offset
            ? activeGuest->tlsDeltaX18Offset : kSharedTextDataDeltaOffset;
        hm_write_guest_x18_data_delta(effectiveTsd, activeGuest->dataDelta, off);
    }
    if (reg != 31) state.regs[reg] = expected;
    state.pc = pc + 4;
    if (guestTsdCache.tlsCounter) guestTsdCache.tlsCounter->fetch_add(1, std::memory_order_relaxed);
    return true;
#else
    (void)info;
    (void)context;
    return false;
#endif
}

bool InAppCode(uintptr_t address)
{
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    const auto base = reinterpret_cast<uintptr_t>(activeApp);
    if (base && address >= base) {
        const auto offset = address - base;
        for (size_t index = 0; index < HM_TARGET_SEGMENT_COUNT; ++index) {
            const auto &segment = HM_TARGET_SEGMENTS[index];
            if (segment.protection & 4 && offset >= segment.offset &&
                offset - segment.offset < segment.size) return true;
        }
    }
    if (activeGuest && hm_objc_aot_contains_code(activeGuest, address)) {
        return true;
    }
#endif
    return false;
}

void MarkAppCodeExecuted(uintptr_t address)
{
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    if (!InAppCode(address) || CurrentSession().appCodeExecuted.exchange(true, std::memory_order_acq_rel)) return;
    uint64_t appEntryNs = 0;
    hm_guest_clock(nullptr, 0, &appEntryNs);
    CurrentSession().appEntryNs.store(appEntryNs, std::memory_order_release);
    CurrentSession().appCodeWitnessPc.store(address, std::memory_order_relaxed);
    CurrentSession().appCodeTrapCount.store(trapCount.load(std::memory_order_relaxed), std::memory_order_relaxed);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
        "AppCode first executed at pc=0x%{public}llx (traps=%{public}llu)",
        (unsigned long long)address, (unsigned long long)CurrentSession().appCodeTrapCount.load(std::memory_order_relaxed));
#endif
}

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
template<typename State>
bool SceneIdleStackMatches(const State &state)
{
    auto inRunLoopIdle = [&](uint64_t signedAddress) {
        constexpr uint64_t pointerMask = 0x0000ffffffffffffULL;
        const auto address = hm_pac_strip_instruction(signedAddress) & pointerMask;
        if (address < guestBegin + 4) return false;
        const auto offset = address - guestBegin - 4;
        for (size_t index = 0; index < HM_TARGET_SCENE_IDLE_RANGE_COUNT; ++index) {
            const auto &range = HM_TARGET_SCENE_IDLE_RANGES[index];
            if (offset >= range.begin && offset < range.end) return true;
        }
        // Fallback CoreFoundation __CFRunLoopRun / __CFRunLoopServiceMachPort
        // idle ranges (covers both raw caches and on-device IPSW-generated caches).
        // Do NOT match libsystem_kernel (0xb7ef0000..0xb7f00000) here: every
        // mach_msg call in the process has lr inside libsystem_kernel, which
        // would hijack the main thread mid-call while holding os_unfair_lock
        // (e.g. CFBundle/CoreAnimation) and trigger __os_unfair_lock_recursive_abort.
        if ((offset >= 6508144ULL && offset < 6515028ULL) ||
            (offset >= 6571040ULL && offset < 6571920ULL)) {
            return true;
        }
        // For retries: match CoreFoundation CFRunLoop and libdispatch main-queue idle wait ranges
        if (uiSnapshot.retryCount > 0) {
            if ((offset >= 0xb7ef0000ULL && offset <= 0xb7f00000ULL) ||
                (offset >= 0x2eaf0000ULL && offset <= 0x2eb20000ULL)) {
                return true;
            }
        }
        return false;
    };
    if (inRunLoopIdle(state.regs[30])) return true;
    if (sceneBlockingCandidates <= 5) {
        const auto address = hm_pac_strip_instruction(state.regs[30]);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "RunLoop stack candidate lr=cache+0x%{public}llx",
            address >= guestBegin + 4 ? (unsigned long long)(address - guestBegin - 4) : 0ULL);
    }
    constexpr uint64_t pointerMask = 0x0000ffffffffffffULL;
    uint64_t fp = state.regs[29] & pointerMask;
    for (size_t i = 0; i < 16; ++i) {
        uint64_t record[2] {};
        if (!fp || (fp & 15) ||
            hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(record), sizeof(record))) break;
        const auto caller = hm_pac_strip_instruction(record[1]) & pointerMask;
        if (sceneBlockingCandidates <= 5) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "RunLoop stack candidate frame=%{public}zu cache+0x%{public}llx", i,
                caller >= guestBegin + 4 ? (unsigned long long)(caller - guestBegin - 4) : 0ULL);
        }
        // Never inject while an interrupted caller still owns os_unfair_lock.
        const auto off = caller >= guestBegin + 4 ? caller - guestBegin - 4 : 0;
        if (off >= 0xc37e3e8 && off <= 0xc37e450) return false;
        if (inRunLoopIdle(record[1])) return true;
        const auto next = hm_pac_strip_data(record[0]) & pointerMask;
        if (next <= fp) break;
        fp = next;
    }
    return false;
}

template<typename State>
uintptr_t FindAppCodeCallerOutsideDyld(const State &state)
{
    constexpr uint64_t pointerMask = 0x0000ffffffffffffULL;
    auto inDyldBootstrap = [&](uintptr_t addr) {
        return bootstrapBegin && bootstrapEnd && addr >= bootstrapBegin && addr < bootstrapEnd;
    };
    const auto lr = static_cast<uintptr_t>(hm_pac_strip_instruction(state.regs[30]) & pointerMask);
    if (inDyldBootstrap(lr)) return 0;
    if (InAppCode(lr)) return lr;
    uint64_t fp = hm_pac_strip_data(state.regs[29]) & pointerMask;
    for (size_t i = 0; i < 24; ++i) {
        uint64_t record[2] {};
        if (!fp || (fp & 15) ||
            hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(record), sizeof(record))) {
            break;
        }
        const auto caller = static_cast<uintptr_t>(hm_pac_strip_instruction(record[1]) & pointerMask);
        if (inDyldBootstrap(caller)) return 0;
        if (InAppCode(caller)) return caller;
        const auto next = hm_pac_strip_data(record[0]) & pointerMask;
        if (next <= fp) break;
        fp = next;
    }
    return 0;
}
#endif

bool DispatchGuestTlsBreakpoint(void *context, uint32_t instruction)
{
#if defined(__aarch64__)
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const auto pc = static_cast<uintptr_t>(state.pc);
    HmProcess *proc = activeProcess ? activeProcess : CurrentSession().g_activeProcess;
    const auto gBegin = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
    const bool isHeadless = CurrentSession().headless.load(std::memory_order_relaxed);
    const bool uiKitHeadlessAllowed = !isHeadless ||
        CurrentSession().enteredUIApplicationMain.load(std::memory_order_acquire);
#if defined(HM_HAS_AOT_TARGET)
    const bool sceneInjectionAllowed = uiKitHeadlessAllowed && !inspectingUiSnapshot &&
        !CurrentSession().sceneEventDispatching && !CurrentSession().scenePainting;
#endif
    const auto reg = (instruction >> 5) & 31;
    const uint64_t expectedTsd = GuestTsdBase(proc);
    auto &tlsSession = CurrentSession();
    if (expectedTsd) {
        if (state.regs[18] == expectedTsd) {
            tlsSession.tlsX18Matches.fetch_add(1, std::memory_order_relaxed);
        } else {
            RecordGuestX18Mismatch(tlsSession, pc, state.regs[30], state.regs[18], expectedTsd);
            state.regs[18] = expectedTsd;
        }
    }
    if (activeGuest && activeGuest->sharedTextMode) {
        const uint64_t effectiveTsd = state.regs[18] ? state.regs[18] : hm_bootstrap_shared_text_tsd_page();
        state.regs[18] = effectiveTsd;
        const uint16_t off = activeGuest->tlsDeltaX18Offset
            ? activeGuest->tlsDeltaX18Offset : kSharedTextDataDeltaOffset;
        hm_write_guest_x18_data_delta(effectiveTsd, activeGuest->dataDelta, off);
    }
    if (reg != 31) state.regs[reg] = expectedTsd;
    if (!CurrentSession().appCodeExecuted.load(std::memory_order_relaxed))
        MarkAppCodeExecuted(pc);
    state.pc = pc + 4;
    trapCount.fetch_add(1, std::memory_order_relaxed);
    const auto fastTraps = tlsSession.tlsFastTraps.fetch_add(1, std::memory_order_relaxed) + 1;
    (void)fastTraps;
#if defined(HM_HAS_AOT_TARGET)
    if (activeProcess && guestTsdCache.valid &&
            guestTsdCache.process == activeProcess) {
        guestTsdCache.tlsCounter = &tlsSession.tlsFastTraps;
        guestTsdCache.x18Matches = &tlsSession.tlsX18Matches;
        guestTsdCache.session = &tlsSession;
        guestTsdCache.fastReady = true;
    }
#endif
    return true;
#else
    (void)context;
    (void)instruction;
    return false;
#endif
}

#if defined(__aarch64__)
struct HmFastSvcFrame {
    uint64_t regs[31];
    uint64_t sp;
    uint64_t pc;
    uint64_t pstate;
};
static_assert(offsetof(HmFastSvcFrame, regs) == 0, "HmFastSvcFrame::regs offset");
static_assert(offsetof(HmFastSvcFrame, sp) == 248, "HmFastSvcFrame::sp offset");
static_assert(offsetof(HmFastSvcFrame, pc) == 256, "HmFastSvcFrame::pc offset");
static_assert(offsetof(HmFastSvcFrame, pstate) == 264, "HmFastSvcFrame::pstate offset");

template <typename StateT>
bool DispatchDarwinTrapCore(StateT &state, void *context, uint32_t instruction, bool fromFastSvc)
{
    HmProcess *proc = activeProcess ? activeProcess : CurrentSession().g_activeProcess;
    const auto pc = static_cast<uintptr_t>(state.pc);
    const bool isHeadless = CurrentSession().headless.load(std::memory_order_relaxed);
    if (!activeProbe || !proc) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "DispatchDarwinTrap unhandled: activeProbe=%{public}p proc=%{public}p pc=0x%{public}llx insn=0x%{public}x",
            activeProbe, proc, (unsigned long long)pc, instruction);
        return false;
    }
    const auto gBegin = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
    const auto gEnd = guestEnd ? guestEnd : CurrentSession().g_guestEnd;
    const bool inCache = gBegin && pc >= gBegin && (gEnd ? pc <= gEnd - 4 : true);
    const bool inBootstrap = bootstrapBegin && pc >= bootstrapBegin && pc <= bootstrapEnd - 4;
    const bool inApp = InAppCode(pc);
    if (!inCache && !inBootstrap && !inApp) {
        // A rewritten guest instruction (svc/tpidrro/pac -> brk) that neither
        // we nor any prior handler recognises must never trap-loop: the
        // kernel replays the same instruction forever and freezes the
        // thread. Record once per PC, then skip the instruction so the guest
        // keeps running (the skipped semantic surfaces as follow-up faults
        // instead of a silent hang).
        static thread_local uintptr_t lastLoopPc = 0;
        static thread_local unsigned loopCount = 0;
        if (lastLoopPc == pc) {
            if (++loopCount >= 2) {
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSignal",
                    "Trap loop breaker: skipping unhandled brk pc=0x%{public}llx insn=0x%{public}x after %{public}u replays",
                    (unsigned long long)pc, instruction, loopCount);
                state.pc = pc + 4;
                return true;
            }
        } else {
            lastLoopPc = pc;
            loopCount = 1;
        }
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "DispatchDarwinTrap outside cache: pc=0x%{public}llx gBegin=0x%{public}llx gEnd=0x%{public}llx bBegin=0x%{public}llx bEnd=0x%{public}llx",
            (unsigned long long)pc, (unsigned long long)gBegin, (unsigned long long)gEnd,
            (unsigned long long)bootstrapBegin, (unsigned long long)bootstrapEnd);
        return false;
    }
    if ((guestStopping && guestStopping->load(std::memory_order_acquire)) ||
            CurrentSession().stopRequested.load(std::memory_order_acquire)) {
        // Same loop hazard as the outside-cache path: a rejected trap that
        // the caller cannot progress would replay forever.
        static thread_local uintptr_t lastStoppedPc = 0;
        static thread_local unsigned stoppedCount = 0;
        if (lastStoppedPc == pc && ++stoppedCount >= 2) {
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSignal",
                "Trap loop breaker (guestStopping): skipping pc=0x%{public}llx",
                (unsigned long long)pc);
            state.pc = pc + 4;
            return true;
        }
        if (lastStoppedPc != pc) { lastStoppedPc = pc; stoppedCount = 1; }
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "DispatchDarwinTrap rejected by guestStopping pc=0x%{public}llx",
            (unsigned long long)pc);
        cancelledByScheduler = true;
        return false;
    }
#if defined(HM_HAS_AOT_TARGET)
    // Three lifecycle boundaries share one packed instruction. Testing the
    // instruction once and then the guest offsets keeps the four byte compares
    // off the two hot paths that reach them twenty thousand times a second -
    // the TLS hook below and the dispatch that follows - where none of the three
    // can match, since they only ever fire once each at startup.
    if (instruction == 0xd43fffc0U) {
    if (pc == guestBegin + 0x491407cULL) {
        CurrentSession().enteredUIApplicationMain.store(true, std::memory_order_release);
        // UIApplicationMain is exclusively entered from the guest app's main().
        // Apps compiled without an entry-witness-compatible first instruction
        // (e.g. ObjC/C main() starting with `stp`) have HM_TARGET_ENTRY_WITNESS_INSTALLED == 0,
        // so mark appCodeExecuted here (using LR if in AppCode).
        const uintptr_t callerPc = static_cast<uintptr_t>(hm_pac_strip_instruction(state.regs[30]));
        if (InAppCode(callerPc)) {
            MarkAppCodeExecuted(callerPc);
        } else if (!CurrentSession().appCodeExecuted.exchange(true, std::memory_order_acq_rel)) {
            uint64_t appEntryNs = 0;
            hm_guest_clock(nullptr, 0, &appEntryNs);
            CurrentSession().appEntryNs.store(appEntryNs, std::memory_order_release);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "Harmonios",
                "AppCode entered via UIApplicationMain (lr=0x%{public}llx, traps=%{public}llu)",
                (unsigned long long)callerPc, (unsigned long long)trapCount.load(std::memory_order_relaxed));
        }
        if (!guestWorker &&
            CurrentSession().simNeedsMetalDevice.load(std::memory_order_acquire) &&
            !CurrentSession().simMetalDeviceRegistered.exchange(true, std::memory_order_acq_rel)) {
            simMetalRegisterPending = true;
            sceneResumePc = pc + 4;
            state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
        } else {
            state.pc = pc + 4;
        }
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (pc == guestBegin + 0x6d8d68ULL) {
        state.pc = pc + 4;
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (pc == guestBegin + 0x2eaff690ULL) {
        // The packer replaces dispatch_main's initial NOP.
        if (!guestWorker &&
            CurrentSession().simNeedsMetalDevice.load(std::memory_order_acquire) &&
            !CurrentSession().simMetalDeviceRegistered.exchange(true, std::memory_order_acq_rel)) {
            simMetalRegisterPending = true;
            sceneResumePc = pc + 4;
            state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
        } else {
            state.pc = pc + 4;
        }
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    }
    if (activeApp && pc == reinterpret_cast<uintptr_t>(activeApp) + HM_TARGET_ENTRY_OFFSET) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "App entry trap: instruction=0x%{public}x sp=0x%{public}llx guest=%{public}p",
            instruction, (unsigned long long)state.sp, activeGuest);
    }
    if (activeApp && pc == reinterpret_cast<uintptr_t>(activeApp) + HM_TARGET_ENTRY_OFFSET &&
            instruction == HM_TARGET_ENTRY_WITNESS_INSTRUCTION && HM_TARGET_ENTRY_WITNESS_INSTALLED) {
        // Replay the exact audited LC_MAIN prologue selected by the converter.
        // This is not an inference from an arbitrary App/ABI bridge trap.
        if (!activeGuest || !HmReplayEntryPrologue(HM_TARGET_ENTRY_REPLAY_KIND,
                state.sp, state.regs, std::size(state.regs), HM_TARGET_ENTRY_ORIGINAL_WORD)) return false;
        CurrentSession().entryWitnessTrapCount.fetch_add(1, std::memory_order_relaxed);
        MarkAppCodeExecuted(pc);
        if (!guestWorker &&
            CurrentSession().simNeedsMetalDevice.load(std::memory_order_acquire) &&
            !CurrentSession().simMetalDeviceRegistered.exchange(true, std::memory_order_acq_rel)) {
            simMetalRegisterPending = true;
            sceneResumePc = pc + 4;
            state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
        } else {
            state.pc += 4;
        }
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
#endif
    if ((instruction & 0xffe0001fU) == 0xd4400000U) {
        // Audited diagnostic HLT inserted by pack_cache. Record all argument
        // registers and stop without pretending to skip the original call.
        HmDarwinTrap record {};
        record.number = -2000;
        for (size_t i = 0; i < 8; ++i) record.arguments[i] = state.regs[i];
        if (!inspectingUiSnapshot) {
            for (size_t i = 0; i < std::size(diagnosticRegisters); ++i)
                diagnosticRegisters[i] = state.regs[i];
            capturedDiagnosticRegisters = true;
        }
        RecordTrap(pc, state.regs[30], record, false);
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return false;
    }
    if ((instruction & 0xfffffc1fU) == 0xd4294000U)
        return DispatchGuestTlsBreakpoint(context, instruction);
    const uint32_t curLogicalPid = CurrentSession().logicalPid;
    auto recordSyscallPerf = [fromFastSvc, curLogicalPid](int64_t num, bool isFast, uint64_t a1, uint64_t a3, uint64_t res) {
        thread_local uint32_t t_sample = 0;
        if ((++t_sample & 63U) != 0) return;
        static constexpr size_t kHistSize = 768; // maps syscall [-128 .. 639] -> [0 .. 767]
        static constexpr size_t kPidHistSize = 128;
        static std::atomic<uint32_t> sHist[kHistSize] {};
        static std::atomic<uint32_t> sPidHist[kPidHistSize] {};
        static std::atomic<uint64_t> sTotal {0};
        static std::atomic<uint64_t> sFastSvc {0};
        static std::atomic<uint64_t> sSigtrap {0};
        static std::atomic<uint64_t> sFast {0};
        static std::atomic<uint64_t> sSlow {0};
        static std::atomic<uint64_t> sOorCnt {0};
        static std::atomic<int64_t> sOorNum {0};
        static std::atomic<uint64_t> s502Act {0}, s502A3 {0}, s502Res {0};
        static std::atomic<uint64_t> sLastFlushNs {0};
        if (curLogicalPid < kPidHistSize) {
            sPidHist[curLogicalPid].fetch_add(1, std::memory_order_relaxed);
        }
        const int64_t idx = num + 128;
        if (idx >= 0 && idx < static_cast<int64_t>(kHistSize)) {
            sHist[idx].fetch_add(1, std::memory_order_relaxed);
        } else {
            sOorCnt.fetch_add(1, std::memory_order_relaxed);
            sOorNum.store(num, std::memory_order_relaxed);
        }
        if (num == 502) {
            s502Act.store(a1, std::memory_order_relaxed);
            s502A3.store(a3, std::memory_order_relaxed);
            s502Res.store(res, std::memory_order_relaxed);
        }
        if (fromFastSvc) sFastSvc.fetch_add(1, std::memory_order_relaxed);
        else sSigtrap.fetch_add(1, std::memory_order_relaxed);
        if (isFast) sFast.fetch_add(1, std::memory_order_relaxed);
        else sSlow.fetch_add(1, std::memory_order_relaxed);
        const uint64_t n = sTotal.fetch_add(1, std::memory_order_relaxed) + 1;
        if ((n & 2047ULL) == 0) {
            timespec ts {};
            clock_gettime(CLOCK_MONOTONIC, &ts);
            const uint64_t nowNs = uint64_t(ts.tv_sec) * 1000000000ULL + ts.tv_nsec;
            uint64_t prev = sLastFlushNs.load(std::memory_order_relaxed);
            if (prev == 0) {
                sLastFlushNs.compare_exchange_strong(prev, nowNs, std::memory_order_relaxed);
            } else if (nowNs > prev && nowNs - prev >= 2000000000ULL &&
                       sLastFlushNs.compare_exchange_strong(prev, nowNs, std::memory_order_relaxed)) {
                struct Entry { int32_t num; uint32_t cnt; };
                Entry top[6] {};
                uint64_t windowTotal = 0;
                for (size_t i = 0; i < kHistSize; ++i) {
                    const uint32_t c = sHist[i].exchange(0, std::memory_order_relaxed);
                    if (!c) continue;
                    windowTotal += c;
                    if (c > top[5].cnt) {
                        top[5] = {static_cast<int32_t>(i) - 128, c};
                        for (int k = 5; k > 0 && top[k].cnt > top[k - 1].cnt; --k) std::swap(top[k], top[k - 1]);
                    }
                }
                Entry topPid[4] {};
                for (size_t p = 0; p < kPidHistSize; ++p) {
                    const uint32_t c = sPidHist[p].exchange(0, std::memory_order_relaxed);
                    if (!c) continue;
                    if (c > topPid[3].cnt) {
                        topPid[3] = {static_cast<int32_t>(p), c};
                        for (int k = 3; k > 0 && topPid[k].cnt > topPid[k - 1].cnt; --k) std::swap(topPid[k], topPid[k - 1]);
                    }
                }
                const uint64_t fastSvcCnt = sFastSvc.exchange(0, std::memory_order_relaxed);
                const uint64_t sigtrapCnt = sSigtrap.exchange(0, std::memory_order_relaxed);
                const uint64_t fastCnt = sFast.exchange(0, std::memory_order_relaxed);
                const uint64_t slowCnt = sSlow.exchange(0, std::memory_order_relaxed);
                const uint64_t oorCnt = sOorCnt.exchange(0, std::memory_order_relaxed);
                const int64_t oorNum = sOorNum.load(std::memory_order_relaxed);
                const double secs = double(nowNs - prev) / 1e9;
                if (windowTotal + oorCnt >= 2000) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSyscallPerf",
                        "traps/s=%{public}.0f (fast=%{public}.0f slow=%{public}.0f) pids=[%{public}d:%{public}u %{public}d:%{public}u %{public}d:%{public}u %{public}d:%{public}u] top: %{public}d=%{public}u %{public}d=%{public}u %{public}d=%{public}u %{public}d=%{public}u %{public}d=%{public}u %{public}d=%{public}u",
                        double(windowTotal + oorCnt) / secs,
                        double(fastCnt) / secs, double(slowCnt) / secs,
                        topPid[0].num, topPid[0].cnt, topPid[1].num, topPid[1].cnt,
                        topPid[2].num, topPid[2].cnt, topPid[3].num, topPid[3].cnt,
                        top[0].num, top[0].cnt, top[1].num, top[1].cnt,
                        top[2].num, top[2].cnt, top[3].num, top[3].cnt,
                        top[4].num, top[4].cnt, top[5].num, top[5].cnt);
                }
            }
        }
    };
    const auto *fastGuest = CurrentSession().g_activeGuest;
    if (instruction == 0xd42909a0 && proc && fastGuest && !inspectingUiSnapshot) {
        // Lock-free fast paths BEFORE acquiring the global guestGate mutex.
        // Eliminates cross-thread serialization across 10-16 Minecraft worker
        // threads during map/asset loading (madvise, swtch_pri, gettimeofday,
        // __pthread_canceled, and parallel thread-safe VFS file I/O).
        const int64_t fastNum = static_cast<int64_t>(state.regs[16]);
        thread_local uint32_t t_consecutiveSwtchPri = 0;
        if (fastNum != -59 && fastNum != -60) {
            t_consecutiveSwtchPri = 0;
        }
        if (fastNum == -3 || fastNum == 0xfffffffdLL || fastNum == -4 || fastNum == 0xfffffffcLL) {
            // mach_absolute_time (-3 / 0xfffffffd) & mach_continuous_time (-4 / 0xfffffffc):
            // lock-free monotonic clock without acquiring global guestGate.
            uint64_t ticks = 0;
            const uint32_t continuous = (fastNum == -4 || fastNum == 0xfffffffcLL) ? 1U : 0U;
            if (hm_guest_clock(fastGuest, continuous, &ticks) == 0) {
                recordSyscallPerf(continuous ? -4 : -3, true, 0, 0, 0);
                // Convert internal CLOCK_MONOTONIC/BOOTTIME nanoseconds to Apple A15
                // 24 MHz Mach ticks (timebase 125/3 ns/tick).
                state.regs[0] = static_cast<uint64_t>(
                    (static_cast<unsigned __int128>(ticks) * 3ULL) / 125ULL);
                state.pc = pc + 4;
                return true;
            }
        }
        if (fastNum == 74 && fastGuest->sharedTextMode && state.regs[2] == 1) {
            // Shared-TEXT mode: dyld freezes a Mach-O's __DATA_CONST / __AUTH_CONST
            // to PROT_READ right after binding its GOT / chained-fixup pointers.
            // Translate any dyld-bound pointers targeting dyld_shared_cache PrivateData
            // from nominal `sharedTextBase + off` to this process's `privateDataBase + compactOff`
            // so pointer identity (e.g. `_xpc_type_dictionary`, `_OBJC_CLASS_$_*`,
            // `_dispatch_main_q`) matches code inside Shared-TEXT.
            const uint64_t mAddr = state.regs[0];
            const uint64_t mLen = state.regs[1];
            const uint64_t cacheLo = reinterpret_cast<uintptr_t>(fastGuest->base);
            const uint64_t cacheHi = cacheLo + fastGuest->span;
            const uint64_t privLo = reinterpret_cast<uintptr_t>(fastGuest->privateDataBase);
            const uint64_t privHi = privLo + fastGuest->privateDataSize;
            const bool inCache = (mAddr >= cacheLo && mAddr < cacheHi);
            const bool inPriv = (mAddr >= privLo && mAddr < privHi);
            if (!inCache && !inPriv && mAddr >= 0x10000ULL && (mAddr & 7ULL) == 0 &&
                mLen >= 8 && mLen <= (64ULL << 20)) {
                auto rewriteRegion = [&](uint64_t rAddr, uint64_t rLen) -> size_t {
                    size_t count = 0;
                    auto *slots = reinterpret_cast<uint64_t *>(static_cast<uintptr_t>(rAddr));
                    const size_t nSlots = static_cast<size_t>(rLen / 8ULL);
                    for (size_t i = 0; i < nSlots; ++i) {
                        const uint64_t raw = slots[i];
                        const uint64_t rawAddr = raw & 0x0000ffffffffffffULL;
                        if (rawAddr < cacheLo || rawAddr >= cacheHi) continue;
                        uint64_t compactAddr = 0;
                        if (hm_cache_translate_shared_text_private_addr(fastGuest, rawAddr, compactAddr)) {
                            slots[i] = (raw & 0xffff000000000000ULL) | compactAddr;
                            ++count;
                        }
                    }
                    return count;
                };
                size_t rewritten = rewriteRegion(mAddr, mLen);
                // Also translate writable __DATA of the main executable if this mprotect
                // is freezing its __DATA_CONST (e.g. static structs holding cache pointers).
                if (fastGuest->targetBase && fastGuest->target &&
                    fastGuest->target->segments && fastGuest->target->segmentCount > 0) {
                    const uint64_t tBase = reinterpret_cast<uintptr_t>(fastGuest->targetBase);
                    const uint64_t tEnd = tBase + fastGuest->target->span;
                    if (mAddr >= tBase && mAddr < tEnd) {
                        const auto *segs = static_cast<const HmTargetSegment *>(fastGuest->target->segments);
                        for (size_t si = 0; si < fastGuest->target->segmentCount; ++si) {
                            const auto &tr = segs[si];
                            const uint64_t segAddr = tBase + tr.offset;
                            if (segAddr == mAddr) continue;
                            if ((tr.protection & 2U) != 0 && (tr.protection & 4U) == 0 && tr.size >= 8) {
                                rewritten += rewriteRegion(segAddr, tr.size);
                            }
                        }
                    }
                }
                static std::atomic<uint32_t> sGotLogCount {0};
                if (rewritten > 0 && sGotLogCount.fetch_add(1, std::memory_order_relaxed) < 16) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                        "SharedTextGotTranslate pid=%{public}d addr=0x%{public}llx len=0x%{public}llx rewritten=%{public}zu",
                        curLogicalPid,
                        static_cast<unsigned long long>(mAddr),
                        static_cast<unsigned long long>(mLen),
                        rewritten);
                }
            }
        }
        if (fastNum == 75 && state.regs[2] <= 10) {
            // madvise(addr, len, MADV_NORMAL..MADV_PAGEOUT): advisory no-op.
            recordSyscallPerf(fastNum, true, 0, 0, 0);
            state.regs[0] = 0;
            state.pstate &= ~(1ULL << 29);
            state.pc = pc + 4;
            return true;
        }
        if (fastNum == -59 || fastNum == -60) {
            // swtch_pri / swtch: yield without holding guestGate.
            // On Linux, sched_yield() returns in ~200ns when idle cores exist,
            // causing Intel TBB worker spin-loops (e.g. MercuryPosterExtension
            // Celosia) to burn cores and starve SpringBoard. Keep zero-latency
            // sched_yield() for short spinlocks, then apply gentle nanosleep
            // backoff on sustained consecutive spin-waits.
            // Note: thread_switch (-61) is handled in ports.rs with a 5ms burst
            // window so SpringBoard's SWITCH_OPTION_DEPRESS handoffs never stall.
            recordSyscallPerf(fastNum, true, 0, 0, 0);
            const uint32_t spins = ++t_consecutiveSwtchPri;
            if (spins <= 16) {
                sched_yield();
            } else {
                struct timespec ts {};
                ts.tv_nsec = (spins <= 64) ? 50000L : ((spins <= 128) ? 500000L : 2000000L); // 50us -> 500us -> 2ms
                nanosleep(&ts, nullptr);
            }
            state.regs[0] = 0;
            state.pc = pc + 4;
            return true;
        }
        if (fastNum == 333 || fastNum == 327 ||
            fastNum == 178 || fastNum == 179 || fastNum == 180 || fastNum == 529) {
            // __pthread_canceled (333), issetugid (327), kdebug_trace* (178..180),
            // os_fault_with_payload (529): lock-free zero return without guestGate.
            recordSyscallPerf(fastNum, true, 0, 0, 0);
            state.regs[0] = 0;
            state.pstate &= ~(1ULL << 29);
            state.pc = pc + 4;
            return true;
        }
        if (fastNum == 116 && state.regs[1] == 0 && state.regs[2] == 0 && state.regs[0] != 0 &&
            hm_guest_range_writable(fastGuest, state.regs[0], 16)) {
            // gettimeofday(tp, NULL, NULL): write Darwin timeval directly.
            // 3-arg XNU gettimeofday(tp, tz, &mach_abs_time) falls through to
            // parallel time::gettimeofday so mach_absolute_time is written.
            timeval tv {};
            if (gettimeofday(&tv, nullptr) == 0) {
                recordSyscallPerf(fastNum, true, 0, 0, 0);
                struct DarwinTimeval { int64_t sec; int32_t usec; int32_t pad; };
                const DarwinTimeval dtv {static_cast<int64_t>(tv.tv_sec), static_cast<int32_t>(tv.tv_usec), 0};
                std::memcpy(reinterpret_cast<void *>(state.regs[0]), &dtv, sizeof(dtv));
                state.regs[0] = 0;
                state.pstate &= ~(1ULL << 29);
                state.pc = pc + 4;
                return true;
            }
        }
        // Pure-parallel syscalls: Process::files, psynch, ulock, semwait,
        // semaphores, and read-only queries are internally thread-safe and
        // DarwinWaitLeave/Enter only touches guestGate when already held.
        // Running without guestGate lets all Minecraft map-loading, LevelDB,
        // and Bedrock worker threads execute and synchronize concurrently.
        const bool isParallelSyscall =
            fastNum == 3 || fastNum == 4 || fastNum == 5 || fastNum == 6 ||
            fastNum == 20 || fastNum == 24 || fastNum == 25 ||
            fastNum == 33 || fastNum == 39 || fastNum == 43 || fastNum == 47 || fastNum == 48 ||
            fastNum == 92 || fastNum == 95 || fastNum == 116 ||
            fastNum == 153 || fastNum == 154 || fastNum == 169 || fastNum == 170 ||
            fastNum == 194 || fastNum == 195 || fastNum == 199 || fastNum == 202 ||
            fastNum == 220 || fastNum == 228 ||
            (fastNum >= 266 && fastNum <= 274) || fastNum == 286 ||
            (fastNum >= 301 && fastNum <= 308) || fastNum == 312 ||
            fastNum == 327 || fastNum == 329 || fastNum == 334 || fastNum == 336 ||
            fastNum == 338 || fastNum == 339 || fastNum == 340 || fastNum == 344 ||
            fastNum == 345 || fastNum == 346 || fastNum == 372 ||
            fastNum == 396 || fastNum == 397 || fastNum == 398 || fastNum == 399 ||
            fastNum == 406 || fastNum == 408 || fastNum == 414 || fastNum == 415 ||
            fastNum == 420 || fastNum == 423 || fastNum == 441 || fastNum == 442 ||
            fastNum == 461 || fastNum == 463 || fastNum == 466 || fastNum == 469 ||
            fastNum == 470 || fastNum == 472 || fastNum == 476 ||
            fastNum == 484 || fastNum == 485 || fastNum == 486 || fastNum == 502 ||
            fastNum == 515 || fastNum == 516 || fastNum == 544 ||
            fastNum == -36 || fastNum == -35 || fastNum == -34 || fastNum == -33 ||
            fastNum == -18 ||
            (fastNum == -47 && (guestWorker || (isHeadless &&
                (!CurrentSession().simNeedsMetalDevice.load(std::memory_order_acquire) ||
                 CurrentSession().simMetalDeviceRegistered.load(std::memory_order_acquire)))));
        if (isParallelSyscall) {
            HmDarwinTrap fastFrame {};
            fastFrame.number = fastNum;
            for (size_t i = 0; i < 8; ++i) fastFrame.arguments[i] = state.regs[i];
            fastFrame.nzcv = state.pstate;
            if (!guestWorker) {
                auto &sess = CurrentSession();
                sess.activeRootPc.store(pc, std::memory_order_relaxed);
                sess.activeRootLr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
                sess.activeRootFp.store(state.regs[29], std::memory_order_relaxed);
                sess.activeRootArg0.store(fastFrame.arguments[0], std::memory_order_relaxed);
                sess.activeRootArg1.store(fastFrame.arguments[1], std::memory_order_relaxed);
                sess.lastRootSyscall.store(fastNum, std::memory_order_relaxed);
                sess.activeRootSyscall.store(fastNum, std::memory_order_release);
                if (!isHeadless) {
                    gRootGuestBegin.store(gBegin, std::memory_order_relaxed);
                    gRootActiveDarwinPc.store(pc, std::memory_order_relaxed);
                    gRootActiveDarwinLr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
                    gRootActiveDarwinFp.store(state.regs[29], std::memory_order_relaxed);
                    gRootActiveDarwinArg0.store(fastFrame.arguments[0], std::memory_order_relaxed);
                    gRootActiveDarwinArg1.store(fastFrame.arguments[1], std::memory_order_relaxed);
                    gRootActiveDarwinArg2.store(fastFrame.arguments[2], std::memory_order_relaxed);
                    gRootActiveDarwinSyscall.store(fastNum, std::memory_order_release);
                }
            } else if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
                auto &w = CurrentSession().activeWorkers[guestWorkerSlot];
                w.workloop.store(workerWorkloop, std::memory_order_relaxed);
                w.pc.store(pc, std::memory_order_relaxed);
                w.lr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
                w.fp.store(state.regs[29], std::memory_order_relaxed);
                w.syscall.store(fastNum, std::memory_order_release);
            } else if (guestDynamicSlot < 16) {
                auto &d = CurrentSession().activeDynamic[guestDynamicSlot];
                d.workloop.store(fastFrame.arguments[5] >> 32, std::memory_order_relaxed);
                d.pc.store(pc, std::memory_order_relaxed);
                d.lr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
                d.fp.store(state.regs[29], std::memory_order_relaxed);
                d.syscall.store(fastNum, std::memory_order_release);
            }
            const bool wasHeld = guestGateHeld;
            const int fastDispatched = hm_darwin_dispatch(proc, &fastFrame);
            if (!guestWorker) {
                CurrentSession().activeRootSyscall.store(0, std::memory_order_release);
                if (!isHeadless) {
                    gRootActiveDarwinSyscall.store(0, std::memory_order_release);
                }
            } else if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
                CurrentSession().activeWorkers[guestWorkerSlot].syscall.store(0, std::memory_order_release);
            } else if (guestDynamicSlot < 16) {
                CurrentSession().activeDynamic[guestDynamicSlot].syscall.store(0, std::memory_order_release);
            }
            if (!wasHeld && guestGateHeld) GuestWaitLeave();
            if (fastDispatched == 0) {
                recordSyscallPerf(fastNum, true, fastFrame.arguments[1], fastFrame.arguments[3], fastFrame.result[0]);
                state.regs[0] = fastFrame.result[0];
                state.regs[1] = fastFrame.result[1];
                state.pstate = fastFrame.nzcv;
                state.pc = pc + 4;
                return true;
            }
        }
    }
    DynamicGuestGateGuard dynamicGate;
    MarkAppCodeExecuted(pc);
    if (instruction == 0xd4360020) {
        if (inspectingUiSnapshot) return false;
        // brk #0xb001: __os_unfair_lock_recursive_abort / corruption abort in libsystem_platform.
        // Recover from redundant lock aborts in interrupted guest threads by returning to caller,
        // unless returning to LR loops straight back to the same trap site.
        thread_local uint64_t lastBrkB001Pc = 0;
        thread_local uint32_t sameBrkB001Count = 0;
        if (pc == lastBrkB001Pc) {
            ++sameBrkB001Count;
        } else {
            lastBrkB001Pc = pc;
            sameBrkB001Count = 1;
        }
        if (sameBrkB001Count >= 2) {
            state.pc = pc + 4;
            sameBrkB001Count = 0;
        } else {
            state.pc = state.regs[30];
        }
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (instruction != 0xd42909a0) return false;
    // A Darwin syscall can change the current guest thread's TSD base. Force
    // the next TPIDRRO_EL0 hook to read the authoritative runtime value.
    guestTsdCache.valid = false;
    HmDarwinTrap frame {};
    frame.number = static_cast<int64_t>(state.regs[16]);
    if (inspectingUiSnapshot) uiSnapshot.lastSyscall = frame.number;
    else lastSyscall = frame.number;
    for (size_t i = 0; i < 8; ++i) frame.arguments[i] = state.regs[i];
    uint64_t indirect = 0;
    if (guestWorker && !dynamicGuest && frame.number == 368 &&
        (frame.arguments[0] == 4 || frame.arguments[0] == 0x40 || frame.arguments[0] == 0x100)) {
        // Kernel return parks a worker; it must never return to libpthread.
        // Apply any real deferred changelist before retiring this upcall.
        if (frame.arguments[2]) {
            HmDarwinTrap changes {};
            const bool workloopReturn = workerWorkloop != 0;
            changes.number = workloopReturn ? 375 : 374;
            changes.arguments[0] = workloopReturn ? workerWorkloop : ~0ULL;
            changes.arguments[1] = frame.arguments[1];
            changes.arguments[2] = frame.arguments[2];
            changes.arguments[7] = workloopReturn ? 0x403 : 0x23;
            AuditKeventChanges(changes);
            const int deferredResult = hm_darwin_dispatch(proc, &changes);
            if (deferredResult != 0 || changes.result[0]) {
                // Benign changelist errors (ENOENT=2 on EV_DELETE of an already-removed
                // kevent, EINPROGRESS=36 on KN_DEFERDELETE, ESTALE=70 on workloop debounce)
                // must still park the worker rather than falling back to SIGTRAP after
                // libpthread tore down state.
                if (deferredResult != 0 ||
                    (changes.result[0] != 2 && changes.result[0] != 36 && changes.result[0] != 70)) {
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosScene",
                        "Deferred kevent failed: syscall=%{public}lld ident=0x%{public}llx dispatch=%{public}d result=0x%{public}llx flags=0x%{public}llx",
                        (long long)changes.number, (unsigned long long)changes.arguments[0], deferredResult,
                        (unsigned long long)changes.result[0], (unsigned long long)changes.arguments[7]);
                    return false;
                }
            }
        }
        RecordTrap(pc, state.regs[30], frame, true);
        workerParked = true;
        siglongjmp(*activeProbe, 1);
    }
    if ((frame.number == -15 || frame.number == -10) && activeGuest) {
        hm_guest_copy_in(activeGuest, frame.arguments[1],
            reinterpret_cast<uint8_t *>(&indirect), sizeof(indirect));
    }
    if (frame.number == -47 && activeGuest && (frame.arguments[1] & 1)) {
        auto *request = inspectingUiSnapshot ? uiSnapshot.machSendRequest : machSendRequest;
        auto *vectorOutput = inspectingUiSnapshot ? uiSnapshot.machSendVectors : machSendVectors;
        auto &requestSize = inspectingUiSnapshot ? uiSnapshot.machSendRequestSize : machSendRequestSize;
        auto &hasVectors = inspectingUiSnapshot ? uiSnapshot.capturedSendVectors : capturedSendVectors;
        requestSize = 0;
        hasVectors = false;
        uint64_t sendSize = frame.arguments[2] >> 32;
        uint64_t sendAddress = frame.arguments[0];
        if (frame.arguments[1] & (1ULL << 32)) {
            uint8_t vectors[48] {};
            if (sendSize == 2 && !hm_guest_copy_in(activeGuest, frame.arguments[0],
                    vectors, sizeof(vectors))) {
                std::memcpy(vectorOutput, vectors, sizeof(vectors));
                hasVectors = true;
                std::memcpy(&sendAddress, vectors, sizeof(sendAddress));
                std::memcpy(&sendSize, vectors + 16, sizeof(uint32_t));
            } else {
                sendSize = 0;
            }
        }
        if (sendSize >= 24 && sendSize <= sizeof(machSendRequest) &&
            !hm_guest_copy_in(activeGuest, sendAddress, request, sendSize))
            requestSize = sendSize;
    }
    frame.nzcv = state.pstate;
    // Rust dispatch is allocation-free; configured native callbacks perform
    // bounded host operations without replacing the host's thread state.
    dispatchingCall = frame.number;
    std::copy(std::begin(frame.arguments), std::end(frame.arguments), dispatchingArguments);
    // Read change lists before dispatch: ERROR_EVENTS may reuse the same
    // buffer for receipts and overwrite the original request.
    if (frame.number == 369 || frame.number == 374 || frame.number == 375) AuditKeventChanges(frame);
    if (frame.number == -47 && (frame.arguments[4] >> 32) == 2881) {
        const uint32_t remote = static_cast<uint32_t>(frame.arguments[3]);
        const uint64_t debug = hm_darwin_debug_port(proc, remote);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "IOServiceGetMatchingServices remote=0x%{public}x send=%{public}d receive=%{public}d ioMain=0x%{public}x",
            remote, int(debug & 1), int((debug >> 1) & 1), uint32_t(debug >> 32));
    }
    if (frame.number == -47 && (frame.arguments[4] >> 32) == 2862) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "IOServiceOpen remote=0x%{public}x a1=0x%{public}llx a5=0x%{public}llx a6=0x%{public}llx a7=0x%{public}llx",
            uint32_t(frame.arguments[3]), (unsigned long long)frame.arguments[1],
            (unsigned long long)frame.arguments[5], (unsigned long long)frame.arguments[6],
            (unsigned long long)frame.arguments[7]);
    }
    if (frame.number == 360) {
        uint32_t layout[2] {};
        if (hm_process_pthread_layout(proc, layout)) {
            uint64_t start = 0, entry = 0, tsd = 0, dq = 0;
            hm_process_get_bsdthread_registration(proc, &start, &entry, &tsd, &dq);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "BSD thread create layout size=%{public}u machSelfOffset=%{public}u tsd=%{public}llu dq=%{public}llu func=0x%{public}llx lr=0x%{public}llx",
                layout[0], layout[1], (unsigned long long)tsd, (unsigned long long)dq,
                (unsigned long long)frame.arguments[0],
                (unsigned long long)state.regs[30]);
        }
    }
    const bool isSelfExit =
        frame.number == 1 /* SYS_exit */ ||
        (frame.number == 520 /* SYS_terminate_with_payload */ &&
         (frame.arguments[0] == 0 ||
          static_cast<uint32_t>(frame.arguments[0]) == CurrentSession().logicalPid));
    if (isSelfExit) {
        const int exitCode = frame.number == 1 ? static_cast<int>(frame.arguments[0]) : 9;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Guest requested process exit via syscall %{public}lld (pid=%{public}llu status=%{public}d)",
            static_cast<long long>(frame.number),
            static_cast<unsigned long long>(CurrentSession().logicalPid),
            exitCode);
        CurrentSession().stopRequested.store(true, std::memory_order_release);
        hm_process_stop_threads(proc);
        cancelledByScheduler = true;
        return false;
    }
    if (dynamicGuest && frame.number == 361) {
        // __bsdthread_terminate(stackaddr, freesize, kport, sem) never returns
        // on success. Record cleanup args and leave through the guarded exit
        // onto the host stack so kport, sem, thread slot, and stack VM are freed.
        dynamicNormalExit = true;
        dynamicExitStackAddr = frame.arguments[0];
        dynamicExitFreeSize = frame.arguments[1];
        dynamicExitKport = static_cast<uint32_t>(frame.arguments[2]);
        dynamicExitSem = static_cast<uint32_t>(frame.arguments[3]);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene", "Dynamic normal bsdthread exit");
        if (activeProbe) siglongjmp(*activeProbe, 1);
        return false;
    }
    if (!guestWorker && !dynamicGuest && frame.number == 361) {
        // Apple daemons (`launchd`, `logd`, `notifyd`, `backboardd`, etc.) call
        // `dispatch_main()` -> `pthread_exit(NULL)` -> `__bsdthread_terminate(361)`
        // on the root thread while their libdispatch workqueue and dynamic threads
        // continue serving Mach/XPC events. Park the root host thread outside
        // `guestGate` until process shutdown so `GuestWorkers` stays alive.
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Root thread parked in dispatch_main (__bsdthread_terminate)");
        GuestWaitLeave();
        while (!(guestStopping && guestStopping->load(std::memory_order_acquire)) &&
               !CurrentSession().stopRequested.load(std::memory_order_acquire) &&
               !hm_process_is_stopping(proc)) {
            std::this_thread::sleep_for(std::chrono::milliseconds(25));
        }
        GuestWaitEnter();
        cancelledByScheduler = true;
        return false;
    }
#ifdef HM_CA_HOLD_EVENT_PROBE
    const bool auditTimer = !guestWorker && CurrentSession().persistentTouch;
    const bool auditReceive = activeGuest && frame.number == -47 && (frame.arguments[1] & 3) == 2 &&
        CurrentSession().scenePaints.load(std::memory_order_relaxed);
    const auto timerDeliveriesBefore = auditReceive ? hm_process_timer_delivery_count(proc) : 0;
#endif
    if (!guestWorker) {
        auto &sess = CurrentSession();
        sess.activeRootPc.store(pc, std::memory_order_relaxed);
        sess.activeRootLr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
        sess.activeRootFp.store(state.regs[29], std::memory_order_relaxed);
        sess.activeRootArg0.store(frame.arguments[0], std::memory_order_relaxed);
        sess.activeRootArg1.store(frame.arguments[1], std::memory_order_relaxed);
        sess.lastRootSyscall.store(frame.number, std::memory_order_relaxed);
        sess.activeRootSyscall.store(frame.number, std::memory_order_release);
        if (!isHeadless) {
            gRootGuestBegin.store(gBegin, std::memory_order_relaxed);
            gRootActiveDarwinPc.store(pc, std::memory_order_relaxed);
            gRootActiveDarwinLr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
            gRootActiveDarwinFp.store(state.regs[29], std::memory_order_relaxed);
            gRootActiveDarwinArg0.store(frame.arguments[0], std::memory_order_relaxed);
            gRootActiveDarwinArg1.store(frame.arguments[1], std::memory_order_relaxed);
            gRootActiveDarwinArg2.store(frame.arguments[2], std::memory_order_relaxed);
            gRootActiveDarwinSyscall.store(frame.number, std::memory_order_release);
        }
    } else if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
        auto &w = CurrentSession().activeWorkers[guestWorkerSlot];
        w.workloop.store(workerWorkloop, std::memory_order_relaxed);
        w.pc.store(pc, std::memory_order_relaxed);
        w.lr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
        w.fp.store(state.regs[29], std::memory_order_relaxed);
        w.syscall.store(frame.number, std::memory_order_release);
    } else if (guestDynamicSlot < 16) {
        auto &d = CurrentSession().activeDynamic[guestDynamicSlot];
        d.workloop.store(frame.arguments[5] >> 32, std::memory_order_relaxed);
        d.pc.store(pc, std::memory_order_relaxed);
        d.lr.store(hm_pac_strip_instruction(state.regs[30]), std::memory_order_relaxed);
        d.fp.store(state.regs[29], std::memory_order_relaxed);
        d.syscall.store(frame.number, std::memory_order_release);
    }
    {
        // Keep the thread's live register/SP snapshot up to date before any
        // potentially blocking Darwin syscall (where GuestWaitLeave releases
        // the execution gate) so Boehm/IL2CPP GC thread_get_state scans real
        // stack frames and registers instead of the initial empty thread state.
        HmDynamicThreadState savedState {};
        for (size_t i = 0; i < 29; ++i) savedState.x[i] = state.regs[i];
        savedState.fp = state.regs[29];
        savedState.lr = state.regs[30];
        savedState.sp = state.sp;
        savedState.pc = state.pc;
        savedState.cpsr = static_cast<uint32_t>(state.pstate);
        hm_process_save_current_thread_state(proc, &savedState);
    }
    const int dispatched = hm_darwin_dispatch(proc, &frame);
    recordSyscallPerf(frame.number, false, frame.arguments[1], frame.arguments[3], frame.result[0]);
    if (!guestWorker) {
        CurrentSession().activeRootSyscall.store(0, std::memory_order_release);
        if (!isHeadless) {
            gRootActiveDarwinSyscall.store(0, std::memory_order_release);
        }
    } else if (guestWorkerSlot < std::size(CurrentSession().activeWorkers)) {
        CurrentSession().activeWorkers[guestWorkerSlot].syscall.store(0, std::memory_order_release);
    } else if (guestDynamicSlot < 16) {
        CurrentSession().activeDynamic[guestDynamicSlot].syscall.store(0, std::memory_order_release);
    }
#ifdef HM_CA_HOLD_EVENT_PROBE
    if (!guestWorker && (frame.number >= -95 && frame.number <= -91) &&
            CurrentSession().scenePaints.load(std::memory_order_relaxed)) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
            "hold mach timer op=%{public}lld port=0x%{public}llx a1=%{public}llu a2=%{public}llu ret=0x%{public}llx held=%{public}d",
            (long long)frame.number, (unsigned long long)frame.arguments[0],
            (unsigned long long)frame.arguments[1], (unsigned long long)frame.arguments[2],
            (unsigned long long)frame.result[0], int(auditTimer));
    }
    const bool timerDelivered = auditReceive && frame.result[0] == 0 &&
        hm_process_timer_delivery_count(proc) != timerDeliveriesBefore;
    if (auditReceive && (auditTimer || timerDelivered)) {
        static thread_local unsigned receiveAudits = 0;
        static thread_local void *timerProcess = nullptr;
        static thread_local uint32_t timerPort = 0, timerSet = 0;
        if (timerProcess != proc) {
            timerProcess = proc;
            timerPort = timerSet = 0;
        }
        const bool success = frame.result[0] == 0;
        if (success || receiveAudits++ < 64) {
            auto address = frame.arguments[0];
            if (frame.arguments[1] & (1ULL << 32)) {
                uint64_t vector[2] {};
                address = !hm_guest_copy_in(activeGuest, address, reinterpret_cast<uint8_t *>(vector), sizeof(vector))
                    ? (vector[1] ? vector[1] : vector[0]) : 0;
            }
            uint32_t header[6] {};
            const bool copied = success && address && !hm_guest_copy_in(activeGuest, address,
                reinterpret_cast<uint8_t *>(header), sizeof(header));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                "hold mach recv set=0x%{public}x ret=0x%{public}llx timeout=%{public}u copied=%{public}d port=0x%{public}x size=%{public}u id=0x%{public}x delta=%{public}d held=%{public}d worker=%{public}d",
                uint32_t(frame.arguments[5] >> 32), (unsigned long long)frame.result[0],
                uint32_t(frame.arguments[7]), int(copied), header[3], header[1], header[5],
                int(timerDelivered), int(auditTimer), int(guestWorker));
            const auto receive = uint32_t(frame.arguments[5] >> 32);
            if (auditTimer && timerDelivered && copied && header[1] == 48 && !header[5] && receive != header[3]) {
                timerPort = header[3];
                timerSet = receive;
            }
            if (auditTimer && timerPort && frame.result[0] == 0x10004003 && receive != timerSet) {
                const auto deadline = hm_darwin_debug_timer_deadline(proc, timerSet, timerPort);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                    "hold mach pending timer=0x%{public}x ownSet=0x%{public}x deadline=%{public}llu receive=0x%{public}x receiveDeadline=%{public}llu",
                    timerPort, timerSet, (unsigned long long)deadline,
                    receive, (unsigned long long)hm_darwin_debug_timer_deadline(proc, receive, timerPort));
                static thread_local unsigned stackAudits = 0;
                if (deadline && stackAudits < 3) {
                    const auto sample = ++stackAudits;
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                        "hold wait stack sample=%{public}u pc=0x%{public}llx lr=0x%{public}llx options=0x%{public}llx",
                        sample, (unsigned long long)pc, (unsigned long long)hm_pac_strip_instruction(state.regs[30]),
                        (unsigned long long)frame.arguments[1]);
                    constexpr uint64_t mask = 0x0000ffffffffffffULL;
                    uint64_t fp = state.regs[29] & mask;
                    for (unsigned i = 0; i < 24; ++i) {
                        uint64_t record[2] {};
                        if (!fp || (fp & 15) || hm_guest_copy_in(activeGuest, fp,
                                reinterpret_cast<uint8_t *>(record), sizeof(record))) break;
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                            "hold wait frame sample=%{public}u index=%{public}u lr=0x%{public}llx",
                            sample, i, (unsigned long long)(hm_pac_strip_instruction(record[1]) & mask));
                        const auto next = hm_pac_strip_data(record[0]) & mask;
                        if (next <= fp) break;
                        fp = next;
                    }
                }
            }
        }
    }
    if (frame.number == 301 || frame.number == 302) {
        static thread_local unsigned mutexAuditCount = 0;
        if (mutexAuditCount++ < 16) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosHold",
                "psynch number=%{public}lld mutex=0x%{public}llx mgen=0x%{public}llx ugen=0x%{public}llx owner=0x%{public}llx flags=0x%{public}llx result=%{public}llu dispatched=%{public}d",
                (long long)frame.number, (unsigned long long)frame.arguments[0],
                (unsigned long long)frame.arguments[1], (unsigned long long)frame.arguments[2],
                (unsigned long long)frame.arguments[3], (unsigned long long)frame.arguments[4],
                (unsigned long long)frame.result[0], dispatched);
        }
    }
#endif
    if (frame.number == -11) {
        static std::atomic<uint32_t> purgeControlNotices {0};
        if (purgeControlNotices.fetch_add(1, std::memory_order_relaxed) < 4) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosGuest",
                "Purge control reply: task=0x%{public}llx address=0x%{public}llx control=%{public}llu state=0x%{public}llx result=%{public}llu dispatched=%{public}d",
                (unsigned long long)frame.arguments[0], (unsigned long long)frame.arguments[1],
                (unsigned long long)frame.arguments[2], (unsigned long long)frame.arguments[3],
                (unsigned long long)frame.result[0], dispatched);
        }
    }
    if (dynamicGuest && dynamicSyscallLogCount < 16) {
        ++dynamicSyscallLogCount;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Dynamic syscall number=%{public}lld id=0x%{public}x a0=0x%{public}llx a1=0x%{public}llx result=0x%{public}llx dispatched=%{public}d",
            (long long)frame.number, frame.number == -47 ? static_cast<uint32_t>(frame.arguments[4] >> 32) : 0,
            (unsigned long long)frame.arguments[0], (unsigned long long)frame.arguments[1],
            (unsigned long long)frame.result[0], dispatched);
    }
    if (dynamicGuest && frame.number == 4) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Dynamic write fd=%{public}d size=%{public}llu result=%{public}lld dispatched=%{public}d",
            static_cast<int>(frame.arguments[0]), (unsigned long long)frame.arguments[2],
            (long long)frame.result[0], dispatched);
    }
    static constexpr bool kLogMachMessages = false;
    if (kLogMachMessages && inspectingUiSnapshot && frame.number != -47 && frame.number < 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Mach trap number=%{public}lld dispatched=%{public}d a0=0x%{public}llx a1=0x%{public}llx a2=0x%{public}llx a3=0x%{public}llx a4=0x%{public}llx result=0x%{public}llx",
            (long long)frame.number, dispatched,
            (unsigned long long)frame.arguments[0], (unsigned long long)frame.arguments[1],
            (unsigned long long)frame.arguments[2], (unsigned long long)frame.arguments[3],
            (unsigned long long)frame.arguments[4], (unsigned long long)frame.result[0]);
    }
    if (frame.number == -47 && (frame.arguments[4] >> 32) == 2862) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "IOServiceOpen dispatched=%{public}d handlerCount=%{public}u result=0x%{public}llx",
            dispatched, hm_darwin_debug_iokit_open(proc), (unsigned long long)frame.result[0]);
    }
    if (frame.number == -47 && (frame.arguments[4] >> 32) == 2865 && frame.result[0] != 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "IOConnectMethod err: remote=0x%{public}x dispatched=%{public}d result=0x%{public}llx",
            static_cast<uint32_t>(frame.arguments[3]), dispatched,
            (unsigned long long)frame.result[0]);
    }
    if (kLogMachMessages && inspectingUiSnapshot && frame.number == -47 && (frame.arguments[1] & 1)) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Mach send: options=0x%{public}llx destination=0x%{public}x reply=0x%{public}x id=0x%{public}x result=0x%{public}llx",
            (unsigned long long)frame.arguments[1], uint32_t(frame.arguments[3]),
            uint32_t(frame.arguments[3] >> 32), uint32_t(frame.arguments[4] >> 32),
            (unsigned long long)frame.result[0]);
    }
    if (kLogMachMessages && inspectingUiSnapshot && activeGuest && frame.number == -47 &&
            (frame.arguments[1] & 2) && !(frame.arguments[1] & (1ULL << 32))) {
        uint32_t header[6] {};
        const bool copied = frame.result[0] == 0 && !hm_guest_copy_in(activeGuest,
            frame.arguments[0], reinterpret_cast<uint8_t *>(header), sizeof(header));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Mach receive: options=0x%{public}llx expected=0x%{public}x result=0x%{public}llx header=%{public}d bits=0x%{public}x remote=0x%{public}x local=0x%{public}x id=0x%{public}x",
            (unsigned long long)frame.arguments[1], uint32_t(frame.arguments[5] >> 32),
            (unsigned long long)frame.result[0], copied ? 1 : 0, header[0], header[2], header[3], header[5]);
    }
    AuditXpcServiceNames(frame, dispatched == 0);
    dispatchingCall = 0;
    // Guest workers require their own host thread, TSD and real event data.
    // Keep requests queued until that scheduler exists; never re-enter Apple
    // pthread code on the interrupted thread from this signal handler.
    if (frame.number == 360 || frame.number == 361 || frame.number == 366 ||
        frame.number == 367 || frame.number == 368) {
        const auto opcode = frame.number == 368 ? frame.arguments[0] : 0;
        size_t slot = 0;
        while (slot < threadCallCount && (threadCalls[slot].number != frame.number ||
                threadCalls[slot].opcode != opcode)) ++slot;
        if (slot == threadCallCount && threadCallCount < std::size(threadCalls)) ++threadCallCount;
        if (slot < std::size(threadCalls)) {
            auto &record = threadCalls[slot];
            record.number = frame.number; record.opcode = opcode; ++record.count;
            std::copy(std::begin(frame.arguments), std::end(frame.arguments), record.arguments);
            record.result = frame.result[0];
        }
        if (frame.number == 366 && activeGuest) {
            const size_t size = std::min<size_t>(frame.arguments[4], sizeof(threadRegistration));
            if (size && !hm_guest_copy_in(activeGuest, frame.arguments[3], threadRegistration, size))
                threadRegistrationSize = size;
        }
    }
    if (dispatched < 0) {
        RecordTrap(pc, state.regs[30], frame, false, indirect);
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "Darwin dispatch rejected: number=%{public}lld result=%{public}d pc=0x%{public}llx",
            (long long)frame.number, dispatched, (unsigned long long)pc);
        return false;
    }
    RecordTrap(pc, state.regs[30], frame, dispatched == 0, indirect);
    if ((guestStopping && guestStopping->load(std::memory_order_acquire)) ||
            CurrentSession().stopRequested.load(std::memory_order_acquire) ||
            hm_process_is_stopping(proc)) {
        cancelledByScheduler = true;
        return false;
    }
    if (stopUnknownSyscall && dispatched != 0) {
        if (!inspectingUiSnapshot) {
            size_t slot = 0;
            while (slot < unsupportedCount && unsupportedCalls[slot].number != frame.number) ++slot;
            if (slot == unsupportedCount) {
                slot = unsupportedCount < std::size(unsupportedCalls) ? unsupportedCount++ : unsupportedCount - 1;
                unsupportedCalls[slot] = {};
            }
            auto &call = unsupportedCalls[slot];
            call.number = frame.number;
            ++call.count;
            for (size_t i = 0; i < 8; ++i) call.arguments[i] = frame.arguments[i];
            call.result = frame.result[0];
            call.delivered = static_cast<int32_t>(frame.number) >= 0 && static_cast<int32_t>(frame.number) != 521;
            // Preserve bounded pathname evidence for missing file operations;
            // raw guest addresses are unavailable after this attempt ends.
            if (activeGuest && (frame.number == 33 || frame.number == 220 ||
                    frame.number == 340 || frame.number == 398)) {
                std::memset(call.path, 0, sizeof(call.path));
                for (size_t n = 0; n + 1 < sizeof(call.path); ++n) {
                    if (hm_guest_copy_in(activeGuest, frame.arguments[0] + n,
                            reinterpret_cast<uint8_t *>(call.path + n), 1)) {
                        call.path[n] = 0;
                        break;
                    }
                    if (!call.path[n]) break;
                }
            }
        }
        // Unsupported BSD operations return real Darwin ENOSYS/carry so Apple
        // code can take its own optional-feature fallback. Mach interfaces need
        // their individual return conventions and remain explicit stop points.
        // A requested abort is always terminal for this guest attempt.
        if (static_cast<int32_t>(frame.number) < 0 || static_cast<int32_t>(frame.number) == 521) {
            uint32_t msghId = 0, remotePort = 0;
            uint8_t rawHead[40] {};
            if (frame.number == -47) {
                msghId = static_cast<uint32_t>(frame.arguments[4] >> 32);
                remotePort = static_cast<uint32_t>(frame.arguments[3] >> 32);
                if (activeGuest && frame.arguments[0]) {
                    hm_guest_copy_in(activeGuest, frame.arguments[0], rawHead, sizeof(rawHead));
                    if (!msghId) std::memcpy(&msghId, rawHead + 20, 4);
                    if (!remotePort) std::memcpy(&remotePort, rawHead + 8, 4);
                }
            }
            const auto gBase = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "Unhandled Mach trap number=%{public}lld id=%{public}u remote=0x%{public}x a0=0x%{public}llx a1=0x%{public}llx a2=0x%{public}llx pcOff=0x%{public}llx lrOff=0x%{public}llx worker=%{public}d fullSim=%{public}d",
                (long long)frame.number, msghId, remotePort,
                (unsigned long long)frame.arguments[0], (unsigned long long)frame.arguments[1],
                (unsigned long long)frame.arguments[2],
                (unsigned long long)(gBase && pc >= gBase ? pc - gBase : pc),
                (unsigned long long)(gBase && state.regs[30] >= gBase ? hm_pac_strip_instruction(state.regs[30]) - gBase : state.regs[30]),
                int(guestWorker), 1);
            if (static_cast<int32_t>(frame.number) == 521) {
                if (!inspectingUiSnapshot) unsupportedDarwinCall = true;
                return false;
            }
        }
    }
    const bool dispatchingSceneEvent = !guestWorker && CurrentSession().sceneEventDispatching;
    (void)dispatchingSceneEvent;
    state.regs[0] = frame.result[0];
    state.regs[1] = frame.result[1];
    state.pstate = frame.nzcv;
    if (const uint64_t updatedTsd = GuestTsdBase(proc)) {
        state.regs[18] = updatedTsd;
    }
    if (activeGuest && activeGuest->sharedTextMode) {
        const uint64_t effectiveTsd = state.regs[18] ? state.regs[18] : hm_bootstrap_shared_text_tsd_page();
        state.regs[18] = effectiveTsd;
        const uint16_t off = activeGuest->tlsDeltaX18Offset
            ? activeGuest->tlsDeltaX18Offset : kSharedTextDataDeltaOffset;
        hm_write_guest_x18_data_delta(effectiveTsd, activeGuest->dataDelta, off);
    }
    const auto resumePc = hm_process_resume_pc(proc, state.pc + 4);
    const bool idleMachReceive = hm_is_idle_mach_receive(frame.number, frame.arguments[1],
        frame.arguments[2], frame.arguments[4], frame.arguments[5], frame.result[0]);
    if (idleMachReceive) {
        ++idleMachReceiveCount;
        if (!guestWorker) CurrentSession().sceneRunloopWake.store(true, std::memory_order_release);
        lastIdleMachReceivePort = static_cast<uint32_t>(frame.number == -47 ? (frame.arguments[5] >> 32) : frame.arguments[4]);
        lastIdleTrapCount = trapCount.load(std::memory_order_relaxed);
        lastIdleGuestWorker = guestWorker;
        lastIdleAppCodeExecuted = CurrentSession().appCodeExecuted;
        if (!guestWorker && CurrentSession().appCodeExecuted && idleMachReceiveCount <= 5) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
                "RunLoop idle candidate: lr=0x%{public}llx fp=0x%{public}llx traps=%{public}llu",
                (unsigned long long)state.regs[30], (unsigned long long)state.regs[29],
                (unsigned long long)lastIdleTrapCount);
        }
    }
    const auto &curExe = CurrentSession().customArgv.empty()
        ? std::string()
        : CurrentSession().customArgv[0];
    const auto profile = hm::probe::ResolveProcessProfile(
        CurrentSession().profileFlags.load(std::memory_order_relaxed), curExe);
    const bool isUserApp = profile.has(hm::probe::kProfUserApp);
#if defined(HM_HAS_AOT_TARGET)
    if (!guestWorker && isUserApp && frame.number == -47 &&
            !CurrentSession().appCodeExecuted.load(std::memory_order_relaxed)) {
        if (const uintptr_t appCaller = FindAppCodeCallerOutsideDyld(state)) {
            MarkAppCodeExecuted(appCaller);
        }
    }
#endif
    const bool idleKitEligible =
        profile.has(hm::probe::kProfIdleKitTrigger) &&
        (!isUserApp || CurrentSession().appCodeExecuted);
    if (!guestWorker && !inspectingUiSnapshot &&
            frame.number == -47 &&
            ((frame.arguments[4] >> 32) == 2862 ||
             (idleKitEligible &&
              (!isUserApp || SceneIdleStackMatches(state)) &&
              (idleMachReceive ||
               ((frame.arguments[1] & 3) == 2 &&
                (isUserApp || trapCount.load(std::memory_order_relaxed) >= 600))))) &&
            CurrentSession().simNeedsMetalDevice.load(std::memory_order_acquire) &&
            !CurrentSession().simMetalDeviceRegistered.exchange(true, std::memory_order_acq_rel)) {
        simMetalRegisterPending = true;
        sceneResumePc = resumePc;
        state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
    } else if (!guestWorker && !inspectingUiSnapshot &&
            (frame.number == -47 ||
             (frame.number == 375 && !CurrentSession().customArgv.empty() &&
              CurrentSession().customArgv[0].size() >= 4 &&
              CurrentSession().customArgv[0].compare(
                  CurrentSession().customArgv[0].size() - 4, 4, "/lsd") == 0)) &&
            (InAppCode(pc) || trapCount.load(std::memory_order_relaxed) >= 100) &&
            !CurrentSession().exceptionObserverInstalled &&
            !CurrentSession().customArgv.empty() &&
            ((CurrentSession().customArgv[0].size() >= 5 &&
              CurrentSession().customArgv[0].compare(
                  CurrentSession().customArgv[0].size() - 5, 5, "/dasd") == 0) ||
             (CurrentSession().customArgv[0].size() >= 4 &&
              CurrentSession().customArgv[0].compare(
                  CurrentSession().customArgv[0].size() - 4, 4, "/lsd") == 0) ||
             CurrentSession().customArgv[0].find("backboardd") != std::string::npos ||
             CurrentSession().customArgv[0].find("Carousel") != std::string::npos) &&
            !CurrentSession().simExceptionObserverAttempted.exchange(true, std::memory_order_acq_rel)) {
        simExceptionObserverPending = true;
        sceneResumePc = resumePc;
        state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
    } else if (!inspectingUiSnapshot && !earlyHooksPending &&
               !simExceptionObserverPending && !simMetalRegisterPending &&
               !probeDrainPending &&
               hm::probe::HasPendingProbeForPid(
                   static_cast<uint32_t>(CurrentSession().logicalPid))) {
        probeDrainPending = true;
        sceneResumePc = resumePc;
        state.pc = reinterpret_cast<uintptr_t>(&hm_scene_trampoline);
    } else {
        state.pc = resumePc;
    }
    trapCount.fetch_add(1, std::memory_order_relaxed);
    return true;
}
#endif

bool DispatchDarwinTrap(int number, void *context)
{
#if defined(__aarch64__)
    if (number != SIGTRAP || !context) return false;
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const auto instruction = *reinterpret_cast<const uint32_t *>(static_cast<uintptr_t>(state.pc));
    return DispatchDarwinTrapCore(state, context, instruction, false);
#else
    (void)number;
    (void)context;
    return false;
#endif
}

#if defined(__aarch64__)
extern "C" void hm_fast_svc_dispatch(HmFastSvcFrame *frame)
{
    if (!frame) return;
    if (DispatchDarwinTrapCore(*frame, nullptr, 0xd42909a0U, true)) {
        return;
    }
    if (activeProbe) {
        caughtSignal = SIGTRAP;
        faultPc = frame->pc;
        faultLr = frame->regs[30];
        siglongjmp(*activeProbe, 1);
    }
    frame->pc += 4;
}
#endif

} // namespace hm::probe
