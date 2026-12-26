#include "internal.h"
#include "../shared_text_guards.h"
#include "../execution/core/execution_dispatcher.h"
#if defined(__ANDROID__)
#include "android_wx_loader.h"
#endif

#include <chrono>
#include <dlfcn.h>
#include <fcntl.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>
#if defined(__aarch64__)
#ifdef HM_HAS_AOT_TARGET
#include "target_image.h"
#endif
#endif

namespace hm::probe {

bool AdaptUnsignedObjcPointer(int number, void *context)
{
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    if (number != SIGILL || !context || !activeProbe || activeApp != hm_target_image || !activeGuest) return false;
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    MarkAppCodeExecuted(state.pc);
    if (state.pc < guestBegin || state.pc > guestEnd - 4) return false;
    const auto instruction = *reinterpret_cast<const uint32_t *>(state.pc);
    const auto operation = instruction & ~0x3ffU;
    constexpr uint32_t autib = 0xdac11400U;
    constexpr uint32_t autda = 0xdac11800U;
    constexpr uint32_t autia = 0xd73f0800U;
    if (operation != autib && operation != autda && (instruction & ~0x1fU) != autia) return false;
    const auto valueReg = instruction & 31;
    const auto modifierReg = (instruction >> 5) & 31;
    if (valueReg == 31) return false;
    const auto base = reinterpret_cast<uintptr_t>(activeApp);
    if ((instruction & ~0x1fU) == autia) {
        // autia xN: authenticate instruction address with key A (modifier 0)
        const auto raw = state.regs[valueReg] & 0x0000ffffffffffffULL;
        state.regs[valueReg] = hm_pac_sign_pointer(raw, 0, 0);
        state.pc += 4;
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (operation == autib) {
        // libunwind stores a procedure pointer and its address discriminator
        // as adjacent 64-bit values in the guest exception frame. The original
        // ARM64 App writes that pointer without a PAC; ARM64e libunwind then
        // reads it here and authenticates it with the IB key. Adapt only a
        // live guest stack slot whose stored value is the pointer being
        // authenticated, and only for an audited App/cache code address.
        const auto value = state.regs[valueReg];
        const auto modifier = state.regs[modifierReg];
        const auto stackBase = reinterpret_cast<uintptr_t>(activeGuest->stack);
        const auto stackEnd = stackBase + activeGuest->stackSize;
        const bool valueInCache = value >= guestBegin && value < guestEnd;
        const bool valueInApp = value >= base && value - base < HM_TARGET_SPAN;
        if ((modifier & 7) != 0 || !stackBase || modifier < stackBase + 8 ||
            modifier > stackEnd || (value & 3) != 0 || (!valueInCache && !valueInApp)) {
            return false;
        }
        uint64_t current = 0;
        if (hm_guest_copy_in(activeGuest, modifier - 8,
                reinterpret_cast<uint8_t *>(&current), sizeof(current)) || current != value) {
            return false;
        }
        const auto signedValue = hm_pac_sign_pointer(value, modifier, 1);
        state.regs[valueReg] = signedValue;
        HmDarwinTrap trace {};
        trace.number = -1006;
        trace.arguments[0] = modifier - 8;
        trace.arguments[1] = value;
        trace.arguments[2] = modifier;
        trace.result[0] = signedValue;
        RecordTrap(state.pc, state.regs[30], trace, true);
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (state.pc == guestBegin + 0x1ce6ca8 && operation == autda) {
        state.pc = guestBegin + 0x1ce6cc0;
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (state.pc == guestBegin + 0x1ce6cd8 && operation == autda) {
        state.pc = guestBegin + 0x1ce6cf0;
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    if (state.pc == guestBegin + 0x1cb76b0 && operation == autda) {
        state.pc = guestBegin + 0x1cb76c8;
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    // ARM64 associated-conformance tail thunks pass an unsigned opaque
    // descriptor to the ARM64e SwiftCore entry. Both the descriptor and the
    // thunk come from the immutable App bytes audited by the packager. Limit
    // conversion to the observed SwiftCore caller and its original AUTDA;
    // never authenticate an arbitrary stack/cache pointer on the App's behalf.
    if (state.pc == guestBegin + 0x1d72454 &&
        state.regs[modifierReg] == 0xbdd1 &&
        state.regs[30] == guestBegin + 0x1d3a5b0 &&
        std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16) == 0) {
        for (size_t i = 0; i < HM_TARGET_SWIFT_OPAQUE_COUNT; ++i) {
            const auto &record = HM_TARGET_SWIFT_OPAQUE[i];
            if (state.regs[valueReg] != base + record.offset || state.regs[9] != base + record.accessor) continue;
            uint64_t header;
            std::memcpy(&header, reinterpret_cast<const void *>(base + record.offset), sizeof(header));
            if (header != record.header) continue;
            const auto signedValue = hm_pac_sign_pointer(base + record.offset, 0xbdd1, 2);
            state.regs[valueReg] = signedValue;
            HmDarwinTrap trace {};
            trace.number = -1004;
            trace.arguments[0] = base + record.offset;
            trace.arguments[1] = base + record.accessor;
            trace.arguments[2] = record.header;
            trace.result[0] = signedValue;
            RecordTrap(state.pc, state.regs[30], trace, true);
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
    }
    for (size_t i = 0; i < HM_TARGET_OBJC_POINTER_COUNT; ++i) {
        const auto &record = HM_TARGET_OBJC_POINTERS[i];
        if (record.cacheTarget && std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16)) continue;
        const auto slot = base + record.slot;
        const auto expected = (record.cacheTarget ? reinterpret_cast<uintptr_t>(activeGuest->base) : base) + record.target;
        const auto modifier = (slot & 0x0000ffffffffffffULL) | (record.diversity << 48);
        uint64_t current; std::memcpy(&current, reinterpret_cast<const void *>(slot), 8);
        if (current != expected || state.regs[valueReg] != expected || state.regs[modifierReg] != modifier) continue;
        // The original ARM64 App contains an unsigned rebase or class bind.
        // Adapt exactly its audited field to the ARM64e runtime contract;
        // retain AUTDA itself and retry it with a correctly signed pointer.
        const auto signedValue = hm_pac_sign_pointer(expected, modifier, 2);
        std::memcpy(reinterpret_cast<void *>(slot), &signedValue, 8);
        state.regs[valueReg] = signedValue;
        HmDarwinTrap recordTrace {};
        recordTrace.number = -1001;
        recordTrace.arguments[0] = slot;
        recordTrace.arguments[1] = expected;
        recordTrace.result[0] = signedValue;
        RecordTrap(state.pc, state.regs[30], recordTrace, true);
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
    // An ARM64 Swift app calls an ARM64e Swift runtime with unsigned
    // conformance descriptors. Apple's runtime authenticates this one
    // argument at swift_getWitnessTable. Bind the adaptation to that exact
    // cache instruction, diversity, and the audited target image bounds.
    constexpr uint64_t swiftWitnessAuthOffset = 0x1cb76b0;
    constexpr uint64_t swiftWitnessDiversity = 0xc6eb;
    const auto value = state.regs[valueReg];
    if (state.pc == guestBegin + swiftWitnessAuthOffset &&
        state.regs[modifierReg] == swiftWitnessDiversity &&
        std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16) == 0) {
        for (size_t i = 0; i < HM_TARGET_SWIFT_WITNESS_COUNT; ++i) {
            const auto &record = HM_TARGET_SWIFT_WITNESSES[i];
            if (state.regs[30] != base + record.caller || value != guestBegin + record.target) continue;
            uint64_t current;
            std::memcpy(&current, reinterpret_cast<const void *>(base + record.slot), sizeof(current));
            if (current != value) continue;
            const auto signedValue = hm_pac_sign_pointer(value, swiftWitnessDiversity, 2);
            state.regs[valueReg] = signedValue;
            HmDarwinTrap trace {};
            trace.number = -1005;
            trace.arguments[0] = base + record.slot;
            trace.arguments[1] = value;
            trace.arguments[2] = base + record.caller;
            trace.result[0] = signedValue;
            RecordTrap(state.pc, state.regs[30], trace, true);
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
    }
    if (state.pc == guestBegin + swiftWitnessAuthOffset &&
        state.regs[modifierReg] == swiftWitnessDiversity && InAppCode(state.regs[30]) &&
        std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16) == 0) {
        // __swift5_proto uses 32-bit relative references: a valid conformance
        // may be aligned to four bytes. Whitelist its immutable descriptor
        // instead of rejecting it for not being pointer-aligned.
        for (size_t i = 0; i < HM_TARGET_SWIFT_LOCAL_CONFORMANCE_COUNT; ++i) {
            const auto &record = HM_TARGET_SWIFT_LOCAL_CONFORMANCES[i];
            if (value != base + record.offset) continue;
            uint64_t header[2];
            std::memcpy(header, activeApp + record.offset, sizeof(header));
            if (header[0] != record.first || header[1] != record.second) return false;
            const auto signedValue = hm_pac_sign_pointer(value, swiftWitnessDiversity, 2);
            state.regs[valueReg] = signedValue;
            HmDarwinTrap recordTrace {};
            recordTrace.number = -1002;
            if (inspectingUiSnapshot) ++uiSnapshot.localConformanceAdaptations;
            recordTrace.arguments[0] = value;
            recordTrace.arguments[1] = signedValue;
            recordTrace.result[0] = swiftWitnessDiversity;
            RecordTrap(state.pc, state.regs[30], recordTrace, true);
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
    }
    // ARM64 relative-indirect protocol references resolve through unsigned
    // GOT imports. The converter records each slot and its exact cache export;
    // never infer metadata ownership from a previous App's data addresses.
    bool abiDataAuthSite = false;
    if (std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16) == 0) {
        for (size_t i = 0; i < HM_TARGET_SWIFT_ABI_AUTH_SITE_COUNT; ++i) {
            const auto &site = HM_TARGET_SWIFT_ABI_AUTH_SITES[i];
            if (state.pc != guestBegin + site.pc) continue;
            uint64_t words[2] {};
            std::memcpy(words, reinterpret_cast<const void *>(state.pc - 12), sizeof(words));
            abiDataAuthSite = words[0] == site.first && words[1] == site.second;
            break;
        }
    }
    if (abiDataAuthSite) {
        if (state.regs[modifierReg] == 0xae86) {
            for (size_t i = 0; i < HM_TARGET_SWIFT_LOCAL_TYPE_COUNT; ++i) {
                const auto &record = HM_TARGET_SWIFT_LOCAL_TYPES[i];
                const auto expected = base + record.offset;
                if (state.regs[valueReg] != expected) continue;
                uint64_t header[2] {};
                std::memcpy(header, reinterpret_cast<const void *>(expected), sizeof(header));
                if (header[0] != record.first || header[1] != record.second) return false;
                const auto signedValue = hm_pac_sign_pointer(expected, 0xae86, 2);
                state.regs[valueReg] = signedValue;
                HmDarwinTrap trace {};
                trace.number = -1003;
                trace.arguments[0] = expected;
                trace.arguments[1] = expected;
                trace.arguments[2] = 0xae86;
                trace.arguments[3] = 1;
                trace.result[0] = signedValue;
                RecordTrap(state.pc, state.regs[30], trace, true);
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return true;
            }
        }
        for (size_t i = 0; i < HM_TARGET_SWIFT_ABI_REFERENCE_COUNT; ++i) {
            const auto &record = HM_TARGET_SWIFT_ABI_REFERENCES[i];
            const auto slot = base + record.slot;
            const auto expected = (record.cacheTarget == 1 ? guestBegin : base) + record.target;
            const auto modifier = (slot & 0x0000ffffffffffffULL) | (record.diversity << 48);
            if (state.regs[valueReg] != expected || state.regs[modifierReg] != modifier) continue;
            uint64_t current = 0;
            std::memcpy(&current, reinterpret_cast<const void *>(slot), sizeof(current));
            if (current != expected) return false;
            if (record.cacheTarget == 0) {
                uint64_t header[2] {};
                std::memcpy(header, reinterpret_cast<const void *>(expected), sizeof(header));
                if (header[0] != record.first || header[1] != record.second) return false;
            } else if (record.cacheTarget == 2) {
                uint64_t metadata[2] {};
                std::memcpy(metadata, reinterpret_cast<const void *>(slot + 8), sizeof(metadata));
                if (metadata[0] != record.first || metadata[1] != base + record.second) return false;
            }
            const auto signedValue = hm_pac_sign_pointer(expected, modifier, 2);
            state.regs[valueReg] = signedValue;
            HmDarwinTrap trace {};
            trace.number = -1003;
            trace.arguments[0] = slot;
            trace.arguments[1] = expected;
            trace.arguments[2] = modifier;
            trace.result[0] = signedValue;
            RecordTrap(state.pc, state.regs[30], trace, true);
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
    }
#endif
    return false;
}

bool AdaptSignedSwiftValueWitness(int number, siginfo_t *info, void *context)
{
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    if (number != SIGSEGV || !info || !context || !activeProbe || !activeGuest ||
        activeApp != hm_target_image) return false;
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const auto base = reinterpret_cast<uintptr_t>(activeApp);
    if (!InAppCode(state.pc) ||
        std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16)) return false;
    for (size_t i = 0; i < HM_TARGET_SWIFT_VALUE_WITNESS_LOAD_COUNT; ++i) {
        const auto &record = HM_TARGET_SWIFT_VALUE_WITNESS_LOADS[i];
        if (state.pc != base + record.pc) continue;
        // The packager bounded this pair to the immutable App __text. App
        // code is outside the cache/heap address space accepted by copy_in.
        if (record.pc < 4 || record.pc > HM_TARGET_SPAN - 4) return false;
        uint32_t instructions[2];
        std::memcpy(instructions, activeApp + record.pc - 4, sizeof(instructions));
        if (instructions[0] != record.metadataLoad || instructions[1] != record.layoutLoad) return false;
        const auto tableRegister = record.metadataLoad & 31;
        const auto metadataRegister = (record.metadataLoad >> 5) & 31;
        const auto metadata = state.regs[metadataRegister];
        if ((metadata & 7) || metadata < 8) return false;
        uint64_t stored = 0;
        const auto slot = metadata - 8;
        if (hm_guest_copy_in(activeGuest, slot, reinterpret_cast<uint8_t *>(&stored), 8) ||
            stored != state.regs[tableRegister]) return false;
        const auto raw = hm_pac_strip_data(stored);
        const auto field = ((record.layoutLoad >> 10) & 0xfff) * 8;
        if (raw == stored || (raw & 7) ||
            reinterpret_cast<uintptr_t>(info->si_addr) != stored + field) return false;
        // Validate the original DA signature. Never modify Apple metadata or
        // turn an invalid pointer into an accepted one by simply stripping it.
        const auto modifier = (slot & 0x0000ffffffffffffULL) | (uint64_t(0x2e3f) << 48);
        const auto expected = hm_pac_sign_pointer(raw, modifier, 2);
        if (inspectingUiSnapshot) {
            uiSnapshot.valueWitnessStored = stored;
            uiSnapshot.valueWitnessExpected = expected;
        }
        if (expected != stored) return false;
        uint8_t layout[88];
        if (hm_guest_copy_in(activeGuest, raw, layout, sizeof(layout))) return false;
        state.regs[tableRegister] = raw;
        if (inspectingUiSnapshot) ++uiSnapshot.valueWitnessAdaptations;
        HmDarwinTrap trace {};
        trace.number = -1007;
        trace.arguments[0] = slot;
        trace.arguments[1] = stored;
        trace.arguments[2] = modifier;
        trace.result[0] = raw;
        RecordTrap(state.pc, state.regs[30], trace, true);
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
#endif
    return false;
}

bool DispatchSwiftValueWitnessAddress(int number, void *context)
{
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    if (number != SIGTRAP || !context || !activeProbe || !activeGuest || activeApp != hm_target_image) return false;
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const auto base = reinterpret_cast<uintptr_t>(activeApp);
    if (!InAppCode(state.pc) || std::memcmp(activeGuest->base + 88, HM_TARGET_OBJC_CACHE_UUID, 16)) return false;
    if (guestStopping && guestStopping->load(std::memory_order_acquire)) {
        cancelledByScheduler = true;
        return false;
    }
    for (size_t i = 0; i < HM_TARGET_SWIFT_VWT_ADDRESS_SITE_COUNT; ++i) {
        const auto &site = HM_TARGET_SWIFT_VWT_ADDRESS_SITES[i];
        if (state.pc != base + site.pc) continue;
        uint32_t words[2] {};
        std::memcpy(words, activeApp + site.pc - 4, sizeof(words));
        if (words[0] != site.metadataLoad || words[1] != HM_TARGET_SWIFT_VWT_ADDRESS_BRK) return false;
        const auto tableRegister = site.metadataLoad & 31;
        const auto metadataRegister = (site.metadataLoad >> 5) & 31;
        const auto metadata = state.regs[metadataRegister];
        if (metadata < 8 || (metadata & 7)) return false;
        const auto slot = metadata - 8;
        uint64_t stored = 0;
        if (hm_guest_copy_in(activeGuest, slot, reinterpret_cast<uint8_t *>(&stored), sizeof(stored)) ||
            stored != state.regs[tableRegister]) return false;
        const auto raw = hm_pac_strip_data(stored);
        const auto modifier = (slot & 0x0000ffffffffffffULL) | (uint64_t(0x2e3f) << 48);
        bool valid = hm_pac_sign_pointer(raw, modifier, 2) == stored;
        if (!valid && raw == stored) {
            for (size_t j = 0; j < HM_TARGET_SWIFT_ABI_REFERENCE_COUNT; ++j) {
                const auto &reference = HM_TARGET_SWIFT_ABI_REFERENCES[j];
                const auto expected = (reference.cacheTarget == 1 ? guestBegin : base) + reference.target;
                if (reference.diversity == 0x2e3f && slot == base + reference.slot && raw == expected) {
                    valid = true; break;
                }
            }
        }
        if (!valid || (raw & 7)) return false;
        uint8_t layout[88] {};
        if (hm_guest_copy_in(activeGuest, raw, layout, sizeof(layout))) return false;
        MarkAppCodeExecuted(state.pc);
        const auto destination = site.operation & 31;
        state.regs[destination] = raw + 64;
        HmDarwinTrap trace {};
        trace.number = -1008;
        trace.arguments[0] = slot;
        trace.arguments[1] = stored;
        trace.arguments[2] = modifier;
        trace.arguments[3] = site.operation;
        trace.result[0] = raw + 64;
        RecordTrap(state.pc, state.regs[30], trace, true);
        state.pc += 4;
        CurrentSession().swiftVwtAddressBridges.fetch_add(1, std::memory_order_relaxed);
        trapCount.fetch_add(1, std::memory_order_relaxed);
        return true;
    }
#endif
    return false;
}

namespace {
std::atomic<int> guestBreakpointScope {1};

// ---------------------------------------------------------------------------
// Module 4: Software Memory Write Watchpoints (up to 8 slots, async-signal-safe)
// ---------------------------------------------------------------------------
constexpr size_t kMaxWatchpoints = 8;

struct WatchpointSlot {
    bool active = false;
    uint32_t pid = 0;
    uintptr_t startAddr = 0;
    size_t size = 0;
    uintptr_t pageBase = 0;
    size_t pageLen = 0;
    uint32_t hitCount = 0;
    uint32_t maxHits = 1;
};

std::atomic_flag gWatchLock = ATOMIC_FLAG_INIT;
std::atomic<uint32_t> gWatchActiveCount {0};
WatchpointSlot gWatchpoints[kMaxWatchpoints] {};

struct WatchSpinGuard {
    WatchSpinGuard() noexcept {
        while (gWatchLock.test_and_set(std::memory_order_acquire)) {}
    }
    ~WatchSpinGuard() noexcept {
        gWatchLock.clear(std::memory_order_release);
    }
};

bool RangesOverlap(uintptr_t aBase, size_t aLen, uintptr_t bBase, size_t bLen) noexcept {
    return aBase < bBase + bLen && bBase < aBase + aLen;
}

bool AnyOtherActiveOverlapsLocked(size_t skipIdx, uintptr_t base, size_t len) noexcept {
    for (size_t i = 0; i < kMaxWatchpoints; ++i) {
        if (i == skipIdx || !gWatchpoints[i].active) continue;
        if (RangesOverlap(gWatchpoints[i].pageBase, gWatchpoints[i].pageLen, base, len)) {
            return true;
        }
    }
    return false;
}

#if defined(__aarch64__)
inline int64_t SignExtend(uint64_t val, unsigned bits) noexcept {
    const uint64_t shift = 64U - bits;
    return static_cast<int64_t>(val << shift) >> shift;
}

inline uint64_t ReadGpOrZr(const mcontext_t &st, uint32_t reg) noexcept {
    return reg == 31U ? 0ULL : st.regs[reg];
}

inline uint64_t ReadGpOrSp(const mcontext_t &st, uint32_t reg) noexcept {
    return reg == 31U ? st.sp : st.regs[reg];
}

inline void WriteGpOrSp(mcontext_t &st, uint32_t reg, uint64_t val) noexcept {
    if (reg == 31U) st.sp = val;
    else st.regs[reg] = val;
}

inline void StoreBytes(uintptr_t addr, uint64_t val, uint32_t bytes) noexcept {
    switch (bytes) {
        case 1: *reinterpret_cast<volatile uint8_t *>(addr) = static_cast<uint8_t>(val); break;
        case 2: *reinterpret_cast<volatile uint16_t *>(addr) = static_cast<uint16_t>(val); break;
        case 4: *reinterpret_cast<volatile uint32_t *>(addr) = static_cast<uint32_t>(val); break;
        case 8: *reinterpret_cast<volatile uint64_t *>(addr) = val; break;
        default: break;
    }
}

// Emulate common ARM64 GP store instructions in-handler while the watched page
// is temporarily RW, then advance PC by 4 so the page can be re-protected RO.
bool EmulateArm64Store(mcontext_t &st, uint32_t insn, uintptr_t &outAddr, uint64_t &outVal, uint32_t &outSize) noexcept {
    // 1. Unsigned-offset STR / STRW / STRH / STRB: [31:30]=size, [29:22]=11100100
    if ((insn & 0x3fc00000U) == 0x39000000U) {
        const uint32_t szLog = (insn >> 30) & 3U;
        const uint32_t bytes = 1U << szLog;
        const uint64_t imm12 = static_cast<uint64_t>((insn >> 10) & 0xfffU) << szLog;
        const uint32_t rn = (insn >> 5) & 31U;
        const uint32_t rt = insn & 31U;
        const uintptr_t addr = static_cast<uintptr_t>(ReadGpOrSp(st, rn) + imm12);
        const uint64_t val = ReadGpOrZr(st, rt);
        StoreBytes(addr, val, bytes);
        st.pc += 4;
        outAddr = addr; outVal = val; outSize = bytes;
        return true;
    }
    // 2. Unscaled STUR / pre-index STR / post-index STR: [29:21]=111000000, [11:10]!=10
    if ((insn & 0x3fe00000U) == 0x38000000U) {
        const uint32_t mode = (insn >> 10) & 3U;
        if (mode != 2U) {
            const uint32_t szLog = (insn >> 30) & 3U;
            const uint32_t bytes = 1U << szLog;
            const int64_t simm9 = SignExtend((insn >> 12) & 0x1ffU, 9);
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rt = insn & 31U;
            const uint64_t base = ReadGpOrSp(st, rn);
            const uintptr_t addr = (mode == 1U)
                ? static_cast<uintptr_t>(base)
                : static_cast<uintptr_t>(static_cast<int64_t>(base) + simm9);
            const uint64_t val = ReadGpOrZr(st, rt);
            StoreBytes(addr, val, bytes);
            if (mode == 1U || mode == 3U) {
                WriteGpOrSp(st, rn, static_cast<uint64_t>(static_cast<int64_t>(base) + simm9));
            }
            st.pc += 4;
            outAddr = addr; outVal = val; outSize = bytes;
            return true;
        }
    }
    // 3. Register-offset STR / STRW / STRH / STRB: [29:21]=111000001, [11:10]=10
    if ((insn & 0x3fe00c00U) == 0x38200800U) {
        const uint32_t szLog = (insn >> 30) & 3U;
        const uint32_t bytes = 1U << szLog;
        const uint32_t rm = (insn >> 16) & 31U;
        const uint32_t option = (insn >> 13) & 7U;
        const uint32_t sBit = (insn >> 12) & 1U;
        const uint32_t rn = (insn >> 5) & 31U;
        const uint32_t rt = insn & 31U;
        uint64_t idx = ReadGpOrZr(st, rm);
        if (option == 2U) idx = static_cast<uint32_t>(idx); // UXTW
        else if (option == 6U) idx = static_cast<uint64_t>(static_cast<int64_t>(static_cast<int32_t>(idx))); // SXTW
        else if (option != 3U && option != 7U) return false; // only UXTW/LSL/SXTW/SXTX
        if (sBit) idx <<= szLog;
        const uintptr_t addr = static_cast<uintptr_t>(ReadGpOrSp(st, rn) + idx);
        const uint64_t val = ReadGpOrZr(st, rt);
        StoreBytes(addr, val, bytes);
        st.pc += 4;
        outAddr = addr; outVal = val; outSize = bytes;
        return true;
    }
    // 4. STP / STNP (32-bit opc=00, 64-bit opc=10): [29:26]=1010, [22]=0, [25:23] in 0..3
    if ((insn & 0x7c400000U) == 0x28000000U) {
        const uint32_t opc = (insn >> 30) & 3U;
        const uint32_t mode = (insn >> 23) & 7U;
        if ((opc == 0U || opc == 2U) && mode <= 3U) {
            const uint32_t elemBytes = (opc == 2U) ? 8U : 4U;
            const int64_t simm7 = SignExtend((insn >> 15) & 0x7fU, 7) * static_cast<int64_t>(elemBytes);
            const uint32_t rt2 = (insn >> 10) & 31U;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rt1 = insn & 31U;
            const uint64_t base = ReadGpOrSp(st, rn);
            const uintptr_t addr = (mode == 1U)
                ? static_cast<uintptr_t>(base)
                : static_cast<uintptr_t>(static_cast<int64_t>(base) + simm7);
            const uint64_t v1 = ReadGpOrZr(st, rt1);
            const uint64_t v2 = ReadGpOrZr(st, rt2);
            StoreBytes(addr, v1, elemBytes);
            StoreBytes(addr + elemBytes, v2, elemBytes);
            if (mode == 1U || mode == 3U) {
                WriteGpOrSp(st, rn, static_cast<uint64_t>(static_cast<int64_t>(base) + simm7));
            }
            st.pc += 4;
            outAddr = addr; outVal = v1; outSize = elemBytes * 2U;
            return true;
        }
    }
    // 5. STLR / STLRW / STLRH / STLRB: [29:10]=00100010011111111111
    if ((insn & 0x3ffffc00U) == 0x089ffc00U) {
        const uint32_t szLog = (insn >> 30) & 3U;
        const uint32_t bytes = 1U << szLog;
        const uint32_t rn = (insn >> 5) & 31U;
        const uint32_t rt = insn & 31U;
        const uintptr_t addr = static_cast<uintptr_t>(ReadGpOrSp(st, rn));
        const uint64_t val = ReadGpOrZr(st, rt);
        std::atomic_thread_fence(std::memory_order_release);
        StoreBytes(addr, val, bytes);
        st.pc += 4;
        outAddr = addr; outVal = val; outSize = bytes;
        return true;
    }
    return false;
}
#endif
} // namespace

int WatchpointAdd(uint32_t pid, uintptr_t addr, size_t size, uint32_t maxHits, std::string &out) {
    if (addr < 0x10000ULL) {
        out = "watch: invalid address\n";
        return 1;
    }
    if (size == 0) size = 8;
    if (size > 65536) size = 65536;
    if (maxHits == 0) maxHits = 1;
    if (maxHits > 16) maxHits = 16;

    const long ps = sysconf(_SC_PAGESIZE);
    const uintptr_t pageSize = (ps > 0) ? static_cast<uintptr_t>(ps) : 4096ULL;
    const uintptr_t pageBase = addr & ~(pageSize - 1ULL);
    const uintptr_t pageEnd = (addr + size + pageSize - 1ULL) & ~(pageSize - 1ULL);
    const size_t pageLen = static_cast<size_t>(pageEnd - pageBase);

    size_t chosen = kMaxWatchpoints;
    int mprotectErr = 0;
    {
        WatchSpinGuard lock;
        for (size_t i = 0; i < kMaxWatchpoints; ++i) {
            if (gWatchpoints[i].active && gWatchpoints[i].pid == pid && gWatchpoints[i].startAddr == addr) {
                chosen = i;
                break;
            }
        }
        if (chosen == kMaxWatchpoints) {
            for (size_t i = 0; i < kMaxWatchpoints; ++i) {
                if (!gWatchpoints[i].active) {
                    chosen = i;
                    break;
                }
            }
        }
        if (chosen == kMaxWatchpoints) {
            out = "watch: all 8 watchpoint slots in use (run `probe unwatch <pid> all`)\n";
            return 1;
        }
        if (mprotect(reinterpret_cast<void *>(pageBase), pageLen, PROT_READ) != 0) {
            mprotectErr = errno;
        } else {
            const bool wasActive = gWatchpoints[chosen].active;
            gWatchpoints[chosen] = {true, pid, addr, size, pageBase, pageLen, 0, maxHits};
            if (!wasActive) {
                gWatchActiveCount.fetch_add(1, std::memory_order_release);
            }
        }
    }
    if (mprotectErr != 0) {
        char buf[160];
        std::snprintf(buf, sizeof(buf),
            "watch: mprotect(0x%llx, %zu, PROT_READ) failed: errno=%d (%s)\n",
            static_cast<unsigned long long>(pageBase), pageLen, mprotectErr, std::strerror(mprotectErr));
        out = buf;
        return 1;
    }
    char buf[220];
    std::snprintf(buf, sizeof(buf),
        "watch #%zu armed: pid=%u addr=0x%llx size=%zu page=0x%llx+%zu max_hits=%u\n",
        chosen, pid, static_cast<unsigned long long>(addr), size,
        static_cast<unsigned long long>(pageBase), pageLen, maxHits);
    out = buf;
    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosWatch",
        "ProbeWatch ARMED slot=%{public}zu pid=%{public}u addr=0x%{public}llx size=%{public}zu page=0x%{public}llx+%{public}zu maxHits=%{public}u",
        chosen, pid, (unsigned long long)addr, size, (unsigned long long)pageBase, pageLen, maxHits);
    return 0;
}

int WatchpointRemove(uint32_t pid, uintptr_t addr, bool removeAll, std::string &out) {
    size_t removed = 0;
    {
        WatchSpinGuard lock;
        for (size_t i = 0; i < kMaxWatchpoints; ++i) {
            auto &wp = gWatchpoints[i];
            if (!wp.active) continue;
            if (pid != 0 && wp.pid != pid) continue;
            if (!removeAll && wp.startAddr != addr) continue;
            const uintptr_t pBase = wp.pageBase;
            const size_t pLen = wp.pageLen;
            wp.active = false;
            gWatchActiveCount.fetch_sub(1, std::memory_order_release);
            if (!AnyOtherActiveOverlapsLocked(i, pBase, pLen)) {
                mprotect(reinterpret_cast<void *>(pBase), pLen, PROT_READ | PROT_WRITE);
            }
            ++removed;
        }
    }
    char buf[96];
    std::snprintf(buf, sizeof(buf), "unwatched %zu watchpoint(s)\n", removed);
    out = buf;
    return removed > 0 || removeAll ? 0 : 1;
}

void WatchpointList(uint32_t filterPid, std::vector<WatchpointInfo> &out) {
    out.clear();
    WatchSpinGuard lock;
    for (size_t i = 0; i < kMaxWatchpoints; ++i) {
        const auto &wp = gWatchpoints[i];
        if (!wp.active) continue;
        if (filterPid != 0 && wp.pid != filterPid) continue;
        out.push_back({static_cast<uint32_t>(i), wp.pid, wp.startAddr, wp.size,
            wp.pageBase, wp.pageLen, wp.hitCount, wp.maxHits, wp.active});
    }
}

void WatchpointCleanupPid(uint32_t pid) {
    if (pid == 0 || gWatchActiveCount.load(std::memory_order_relaxed) == 0) return;
    std::string ignored;
    WatchpointRemove(pid, 0, true, ignored);
}

bool TryHandleWatchpointFault(const siginfo_t *info, void *context) noexcept {
#if defined(__aarch64__)
    if (gWatchActiveCount.load(std::memory_order_acquire) == 0) return false;
    if (!info || !context || info->si_code != SEGV_ACCERR) return false;
    auto &st = static_cast<ucontext_t *>(context)->uc_mcontext;
    const uintptr_t faultAddr = reinterpret_cast<uintptr_t>(info->si_addr);
    if (faultAddr == st.pc) return false;

    bool pageMatched = false;
    bool targetHit = false;
    bool keepProtected = false;
    bool emulated = false;
    bool autoUnprotected = false;
    uintptr_t pageBase = 0;
    size_t pageLen = 0;
    uint32_t hitSlot = 0;
    uint32_t hitPid = 0;
    uint32_t hitNum = 0;
    uint32_t hitMax = 0;
    uint64_t beforeVal = 0;
    uint32_t insn = 0;
    uintptr_t emuAddr = 0;
    uint64_t emuVal = 0;
    uint32_t emuSize = 0;
    const uint64_t faultPcSnap = st.pc;
    const uint64_t faultLrSnap = st.regs[30];
    const uint64_t x0 = st.regs[0], x1 = st.regs[1], x2 = st.regs[2], x3 = st.regs[3];
    uint64_t bt[4] {};

    {
        WatchSpinGuard lock;
        for (size_t i = 0; i < kMaxWatchpoints; ++i) {
            const auto &wp = gWatchpoints[i];
            if (!wp.active) continue;
            if (faultAddr >= wp.pageBase && faultAddr < wp.pageBase + wp.pageLen) {
                pageMatched = true;
                pageBase = wp.pageBase;
                pageLen = wp.pageLen;
                break;
            }
        }
        if (!pageMatched) return false;

        if ((st.pc & 3ULL) == 0 && st.pc >= 0x10000ULL) {
            insn = *reinterpret_cast<const uint32_t *>(st.pc);
        }

        // Check if faultAddr falls inside any active watchpoint's exact [startAddr, startAddr+size).
        for (size_t i = 0; i < kMaxWatchpoints; ++i) {
            auto &wp = gWatchpoints[i];
            if (!wp.active) continue;
            if (faultAddr >= wp.startAddr && faultAddr < wp.startAddr + wp.size) {
                if (!targetHit) {
                    // Page is currently PROT_READ, so reading beforeVal is safe.
                    const uintptr_t readAddr = (faultAddr + 8 <= wp.pageBase + wp.pageLen)
                        ? faultAddr : (wp.pageBase + wp.pageLen - 8);
                    std::memcpy(&beforeVal, reinterpret_cast<const void *>(readAddr), sizeof(beforeVal));
                    hitSlot = static_cast<uint32_t>(i);
                    hitPid = wp.pid;
                    hitNum = wp.hitCount + 1;
                    hitMax = wp.maxHits;
                    targetHit = true;
                }
                ++wp.hitCount;
                if (wp.hitCount >= wp.maxHits) {
                    wp.active = false;
                    gWatchActiveCount.fetch_sub(1, std::memory_order_release);
                }
            }
        }

        // Determine if any active watchpoint still needs this page protected.
        for (size_t i = 0; i < kMaxWatchpoints; ++i) {
            if (gWatchpoints[i].active &&
                RangesOverlap(gWatchpoints[i].pageBase, gWatchpoints[i].pageLen, pageBase, pageLen)) {
                keepProtected = true;
                break;
            }
        }

        // Temporarily unprotect the page to allow the store.
        mprotect(reinterpret_cast<void *>(pageBase), pageLen, PROT_READ | PROT_WRITE);

        if (keepProtected) {
            // Try to emulate the faulting store instruction and re-arm PROT_READ.
            if (insn != 0 && EmulateArm64Store(st, insn, emuAddr, emuVal, emuSize)) {
                emulated = true;
                mprotect(reinterpret_cast<void *>(pageBase), pageLen, PROT_READ);
            } else {
                // Unemulated store: deactivate watchpoints on this page so we never deadlock.
                for (size_t i = 0; i < kMaxWatchpoints; ++i) {
                    if (gWatchpoints[i].active &&
                        RangesOverlap(gWatchpoints[i].pageBase, gWatchpoints[i].pageLen, pageBase, pageLen)) {
                        gWatchpoints[i].active = false;
                        gWatchActiveCount.fetch_sub(1, std::memory_order_release);
                    }
                }
                autoUnprotected = true;
            }
        }
    }

    if (targetHit || autoUnprotected) {
        const uint64_t gBase = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
        const uint64_t pcOff = (gBase && faultPcSnap >= gBase) ? (faultPcSnap - gBase) : 0;
        const uint64_t lrOff = (gBase && faultLrSnap >= gBase) ? (faultLrSnap - gBase) : 0;
        const long tid = syscall(SYS_gettid);
        if (activeGuest) {
            uint64_t fp = st.regs[29];
            for (int f = 0; f < 4 && fp >= 0x10000ULL && !(fp & 7ULL); ++f) {
                uint64_t pair[2] {};
                if (hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(pair), sizeof(pair)) != 0) break;
                bt[f] = hm_pac_strip_instruction(pair[1]);
                if (pair[0] <= fp) break;
                fp = pair[0];
            }
        }
        if (targetHit) {
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosWatch",
                "ProbeWatch HIT slot=%{public}u pid=%{public}u tid=%{public}ld hit=%{public}u/%{public}u addr=0x%{public}llx before=0x%{public}llx pc=0x%{public}llx(cache+0x%{public}llx) lr=0x%{public}llx(cache+0x%{public}llx) insn=0x%{public}08x x0=0x%{public}llx x1=0x%{public}llx x2=0x%{public}llx x3=0x%{public}llx bt=0x%{public}llx,0x%{public}llx,0x%{public}llx,0x%{public}llx mode=%{public}s",
                hitSlot, hitPid, tid, hitNum, hitMax,
                (unsigned long long)faultAddr, (unsigned long long)beforeVal,
                (unsigned long long)faultPcSnap, (unsigned long long)pcOff,
                (unsigned long long)faultLrSnap, (unsigned long long)lrOff,
                insn,
                (unsigned long long)x0, (unsigned long long)x1,
                (unsigned long long)x2, (unsigned long long)x3,
                (unsigned long long)bt[0], (unsigned long long)bt[1],
                (unsigned long long)bt[2], (unsigned long long)bt[3],
                emulated ? "emulated" : (autoUnprotected ? "auto-unprotect" : "final-unprotect"));
        } else if (autoUnprotected) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosWatch",
                "ProbeWatch auto-unprotected (unemulated collateral store) addr=0x%{public}llx pc=0x%{public}llx(cache+0x%{public}llx) insn=0x%{public}08x",
                (unsigned long long)faultAddr, (unsigned long long)faultPcSnap,
                (unsigned long long)pcOff, insn);
        }
    }
    return true;
#else
    (void)info;
    (void)context;
    return false;
#endif
}

void ConfigureGuestBreakpointScope(int scope) noexcept
{
    guestBreakpointScope.store(scope >= 2 && scope <= 3 ? scope : 1, std::memory_order_relaxed);
}

int GuestBreakpointScope() noexcept
{
    return guestBreakpointScope.load(std::memory_order_relaxed);
}

bool IsGuestProbeActive() noexcept
{
    return activeProbe != nullptr;
}

bool TryFastGuestCacheDataFault(const siginfo_t *info, const void *context) noexcept
{
#if defined(__OHOS__) && defined(__aarch64__)
    if (TryHandleWatchpointFault(info, const_cast<void *>(context))) return true;
    if (!info || info->si_code != SEGV_ACCERR || !activeProbe || !activeGuest) return false;
    const auto faultAddr = reinterpret_cast<uintptr_t>(info->si_addr);
    const auto savedErrno = errno;
    if (hm_cache_exec_fault(activeGuest, faultAddr)) {
        errno = savedErrno;
        return true;
    }
    if (context && faultAddr == static_cast<const ucontext_t *>(context)->uc_mcontext.pc) {
        errno = savedErrno;
        return false;
    }
    const bool loaded = hm_cache_data_fault(activeGuest, faultAddr);
    errno = savedErrno;
    if (!loaded) return false;
    auto &faultSession = CurrentSession();
    faultSession.dataFaultRequests.fetch_add(1, std::memory_order_relaxed);
    faultSession.dataFaultLoaded.fetch_add(1, std::memory_order_relaxed);
    return true;
#else
    (void)info;
    (void)context;
    return false;
#endif
}

bool IsGuestCacheTlsBreakpoint(const siginfo_t *info, const void *context) noexcept
{
#if defined(__OHOS__) && defined(__aarch64__)
    if (!info || info->si_code != TRAP_BRKPT || !context || !activeProbe ||
            !activeProcess || !activeGuest || !guestBegin || guestEnd <= guestBegin ||
            (guestStopping && guestStopping->load(std::memory_order_acquire))) return false;
    const auto pc = static_cast<const ucontext_t *>(context)->uc_mcontext.pc;
    if (pc != reinterpret_cast<uintptr_t>(info->si_addr) || (pc & 3)) return false;
    const bool inCache = pc >= guestBegin && pc < guestEnd && guestEnd - pc >= sizeof(uint32_t);
    const bool inBootstrap = !inCache && bootstrapBegin && bootstrapEnd > bootstrapBegin &&
        pc >= bootstrapBegin && pc < bootstrapEnd && bootstrapEnd - pc >= sizeof(uint32_t);
    const bool inApp = !inCache && !inBootstrap && InAppCode(pc);
    if (!inCache && !inBootstrap && !inApp) return false;
    // Any SIGTRAP inside guest code (cache, dyld bootstrap, or target app/dylibs)
    // belongs to the guest runtime: TLS reads (`brk #0x4a00|r`), syscall/AOT
    // dispatch (`brk #0x484d`), runtime breakpoints (`brk #0xfffe`), and guest
    // traps (`brk #0`/`brk #1`) that ProbeSignal must isolate to the faulting
    // virtual process via siglongjmp rather than letting HarmonyOS
    // DFX_SignalHandler/processdump kill the entire host process.
    return true;
#else
    (void)info;
    (void)context;
    return false;
#endif
}

extern "C" void hm_set_in_signal_handler(bool enter);

namespace {
struct SignalHandlerGuard {
    SignalHandlerGuard() { hm_set_in_signal_handler(true); }
    ~SignalHandlerGuard() { hm_set_in_signal_handler(false); }
};
} // namespace

void ProbeSignal(int number, siginfo_t *info, void *context)
{
    SignalHandlerGuard signalDepthGuard;
#if defined(__aarch64__)
    if (number == SIGSEGV && info && context && TryHandleWatchpointFault(info, context)) {
        return;
    }
    if (number == SIGTRAP && context && IsGuestCacheTlsBreakpoint(info, context)) {
        // The outer route has already matched the active guest and code range.
        // Fast-path our runtime opcodes; let guest brk #0/#1 fall through to
        // full ProbeSignal diagnostics + per-virtual-process siglongjmp.
        const auto pc = static_cast<ucontext_t *>(context)->uc_mcontext.pc;
        const auto instruction = *reinterpret_cast<const uint32_t *>(pc);
        if (instruction == 0xd43fffc0U &&
            (pc == guestBegin + 0x1a251610ULL || pc == guestBegin + 0x1a24c6ccULL)) {
            static_cast<ucontext_t *>(context)->uc_mcontext.pc += 4;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if ((instruction & 0xfffffc1fU) == 0xd4294000U) {
            if (DispatchGuestTlsBreakpoint(context, instruction)) return;
        } else if (instruction == 0xd42909a0U || instruction == 0xd43fffc0U) {
            if (DispatchDarwinTrap(number, context)) return;
        } else if (instruction == 0xd4200020U && activeGuest && activeGuest->sharedTextMode &&
                   pc >= reinterpret_cast<uintptr_t>(activeGuest->base) + 12 &&
                   pc + 4 <= reinterpret_cast<uintptr_t>(activeGuest->base) + activeGuest->span) {
            // Shared-TEXT Swift dynamicCast / MetadataKind switch assertion:
            // `cbz w11, fallback; cmp w11, #4; b.eq ...; brk #1`.
            // Take the function's own `cbz w11` fallback (`mov w8, #2; b epilogue`).
            uint32_t wPrev3 = 0, wPrev2 = 0, wPrev1 = 0;
            std::memcpy(&wPrev3, reinterpret_cast<const void *>(pc - 12), 4);
            std::memcpy(&wPrev2, reinterpret_cast<const void *>(pc - 8), 4);
            std::memcpy(&wPrev1, reinterpret_cast<const void *>(pc - 4), 4);
            if ((wPrev3 & 0xff00001fU) == 0x3400000bU &&
                wPrev2 == 0x7100117fU &&
                (wPrev1 & 0xff00001fU) == 0x54000000U) {
                auto &st = static_cast<ucontext_t *>(context)->uc_mcontext;
                const uint64_t cBase = reinterpret_cast<uintptr_t>(activeGuest->base);
                const uint64_t cEnd = cBase + activeGuest->span;
                const uint64_t fp = st.regs[29];
                if (fp == st.sp + 0x190ULL && (fp & 7ULL) == 0) {
                    uint64_t savedX29 = 0, savedX30 = 0;
                    std::memcpy(&savedX29, reinterpret_cast<const void *>(fp), 8);
                    std::memcpy(&savedX30, reinterpret_cast<const void *>(fp + 8), 8);
                    const uint64_t retPc = hm_pac_strip_instruction(savedX30);
                    if (retPc >= cBase && retPc < cEnd) {
                        const uint64_t origW11 = st.regs[11];
                        const uint64_t origX0 = st.regs[0];
                        const uint64_t origX1 = st.regs[1];
                        const uint64_t origX8 = st.regs[8];
                        const uint64_t origX9 = st.regs[9];
                        const uint64_t origX19 = st.regs[19];
                        const uint64_t origX20 = st.regs[20];
                        std::memcpy(&st.regs[28], reinterpret_cast<const void *>(fp - 0x50), 8);
                        std::memcpy(&st.regs[27], reinterpret_cast<const void *>(fp - 0x48), 8);
                        std::memcpy(&st.regs[26], reinterpret_cast<const void *>(fp - 0x40), 8);
                        std::memcpy(&st.regs[25], reinterpret_cast<const void *>(fp - 0x38), 8);
                        std::memcpy(&st.regs[24], reinterpret_cast<const void *>(fp - 0x30), 8);
                        std::memcpy(&st.regs[23], reinterpret_cast<const void *>(fp - 0x28), 8);
                        std::memcpy(&st.regs[22], reinterpret_cast<const void *>(fp - 0x20), 8);
                        std::memcpy(&st.regs[21], reinterpret_cast<const void *>(fp - 0x18), 8);
                        std::memcpy(&st.regs[20], reinterpret_cast<const void *>(fp - 0x10), 8);
                        std::memcpy(&st.regs[19], reinterpret_cast<const void *>(fp - 0x08), 8);
                        st.regs[29] = savedX29;
                        st.regs[30] = retPc;
                        // Preserve valid Metadata* in x0 (e.g. swift_checkMetadataState)
                        // and return MetadataState::Complete (0) in x1 so KeyPath/type
                        // demangling receives the instantiated Metadata instead of NULL.
                        st.regs[0] = origX0;
                        st.regs[1] = 0;
                        st.sp = fp + 0x10;
                        st.pc = retPc;
                        static std::atomic<uint64_t> sSwiftCastTrapGuards {0};
                        const uint64_t gn = sSwiftCastTrapGuards.fetch_add(1, std::memory_order_relaxed) + 1;
                        if (gn <= 5) {
                            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                                "SharedText Swift cast-kind brk unwound n=%{public}llu pc=0x%{public}llx -> ret=0x%{public}llx w11=0x%{public}llx x0=0x%{public}llx x1=0x%{public}llx x8=0x%{public}llx x9=0x%{public}llx x19=0x%{public}llx x20=0x%{public}llx",
                                static_cast<unsigned long long>(gn),
                                static_cast<unsigned long long>(pc),
                                static_cast<unsigned long long>(retPc),
                                static_cast<unsigned long long>(origW11),
                                static_cast<unsigned long long>(origX0),
                                static_cast<unsigned long long>(origX1),
                                static_cast<unsigned long long>(origX8),
                                static_cast<unsigned long long>(origX9),
                                static_cast<unsigned long long>(origX19),
                                static_cast<unsigned long long>(origX20));
                        }
                        return;
                    }
                }
            }
        }
    }
    if (context) {
        auto &registers=static_cast<ucontext_t *>(context)->uc_mcontext;
        auto &session=CurrentSession();
        session.lastSignalPc.store(registers.pc,std::memory_order_relaxed);
        session.lastSignalLr.store(registers.regs[30],std::memory_order_relaxed);
        session.lastSignalAddress.store(info?reinterpret_cast<uintptr_t>(info->si_addr):0,std::memory_order_relaxed);
        session.lastSignalNumber.store(number,std::memory_order_relaxed);
        session.signalCount.fetch_add(1,std::memory_order_relaxed);
    }
#endif
#if defined(__ANDROID__)
    if (number == SIGSEGV && info) {
        const auto savedErrno = errno;
        const bool wxLoaded = hm_android_fault_wx_cache(reinterpret_cast<uintptr_t>(info->si_addr));
        errno = savedErrno;
        if (wxLoaded) return;
    }
#endif
#if defined(__aarch64__)
    if (context && (number == SIGSEGV || number == SIGBUS || number == SIGTRAP)) {
        static thread_local volatile sig_atomic_t sigLogCount = 0;
        if (sigLogCount++ < 4) {
            auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
            uint32_t insn = 0;
            if (activeGuest) hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(&insn), sizeof(insn));
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "ProbeSignal entry: signo=%{public}d code=%{public}d addr=0x%{public}llx pc=0x%{public}llx lr=0x%{public}llx x0=0x%{public}llx x1=0x%{public}llx x2=0x%{public}llx insn=0x%{public}08x activeProbe=%{public}p",
                number, info ? info->si_code : 0,
                (unsigned long long)(info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0),
                (unsigned long long)state.pc, (unsigned long long)state.regs[30],
                (unsigned long long)state.regs[0], (unsigned long long)state.regs[1],
                (unsigned long long)state.regs[2],
                insn, activeProbe);
        }
        // A trap storm that repeats one site hides behind the capped-entry log.
        // Record each distinct guest offset once so the loop can be named.
        // The table lives in the session and is cleared when the first touch
        // arms it, so boot traps do not consume the storm's slots.
        if (auto &siteSession = CurrentSession(); siteSession.dataFaultTableArmed.load(std::memory_order_relaxed)) {
            if (const uint64_t base = guestBegin ? guestBegin : siteSession.g_guestBegin) {
                auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
                const uint64_t offset = state.pc - base;
                const uint64_t returnOffset = state.regs[30] - base;
                const unsigned seenCount = siteSession.trapSiteCount.load(std::memory_order_relaxed);
                bool known = false;
                unsigned slot = 0;
                for (; slot < seenCount && slot < 64; ++slot)
                    if (siteSession.trapSiteOffsets[slot].load(std::memory_order_relaxed) == offset) { known = true; break; }
                if (known)
                    siteSession.trapSiteHits[slot].fetch_add(1, std::memory_order_relaxed);
                else if (seenCount < 64) {
                    siteSession.trapSiteOffsets[seenCount].store(offset, std::memory_order_relaxed);
                    siteSession.trapSiteHits[seenCount].store(1, std::memory_order_relaxed);
                    siteSession.trapSiteCount.store(seenCount + 1, std::memory_order_relaxed);
                    uint32_t insn = 0;
                    if (activeGuest) hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(&insn), sizeof(insn));
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                        "ProbeSignal site: signo=%{public}d offset=0x%{public}llx lrOffset=0x%{public}llx insn=0x%{public}08x",
                        number, (unsigned long long)offset, (unsigned long long)returnOffset, insn);
                }
            }
        }
    }
#endif
    bool isInstrFetchFault = false;
#if defined(__aarch64__)
    if (context && info && reinterpret_cast<uintptr_t>(info->si_addr) ==
            static_cast<const ucontext_t *>(context)->uc_mcontext.pc) {
        isInstrFetchFault = true;
    }
#endif
    if ((number == SIGBUS || number == SIGSEGV) && activeProbe && activeGuest && info) {
        const auto savedErrno = errno;
        if (hm_cache_exec_fault(activeGuest, reinterpret_cast<uintptr_t>(info->si_addr))) {
            errno = savedErrno;
            return;
        }
        if (isInstrFetchFault && context) {
            const auto &st = static_cast<const ucontext_t *>(context)->uc_mcontext;
            const uintptr_t gBase = reinterpret_cast<uintptr_t>(activeGuest->base);
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "ExecFault miss sig=%{public}d code=%{public}d off=0x%{public}llx pc=0x%{public}llx gBase=0x%{public}llx",
                number, info->si_code,
                static_cast<unsigned long long>(gBase ? (st.pc - gBase) : st.pc),
                static_cast<unsigned long long>(st.pc),
                static_cast<unsigned long long>(gBase));
        }
        errno = savedErrno;
    }
    if (isInstrFetchFault && activeProbe && activeGuest && info && context) {
        const auto &session = CurrentSession();
        if (session.interpRegistry &&
                hm::exec::TryPivotFromSignal(number, info, context, *session.interpRegistry,
                    const_cast<HmCacheImage *>(activeGuest))) {
            return;
        }
    }
    if ((number == SIGBUS || number == SIGSEGV) && activeProbe && activeGuest && info && !isInstrFetchFault) {
        const auto savedErrno = errno;
        const bool loaded = hm_cache_data_fault(activeGuest, reinterpret_cast<uintptr_t>(info->si_addr));
        errno = savedErrno;
        auto &faultSession = CurrentSession();
        faultSession.lastFaultLoaded.store(loaded?1:0,std::memory_order_relaxed);
        faultSession.lastPagerError.store(hm_cache_data_error(activeGuest),std::memory_order_relaxed);
        // Storm visibility: the entry log caps out, so keep cumulative
        // counters and distinct guest-relative fault addresses here. A
        // 16-entry scan per fault is negligible next to the pager fault
        // itself and stays bounded under a sustained storm.
        faultSession.dataFaultRequests.fetch_add(1,std::memory_order_relaxed);
        (loaded?faultSession.dataFaultLoaded:faultSession.dataFaultFailed).fetch_add(1,std::memory_order_relaxed);
        if (const uint64_t base = guestBegin ? guestBegin : faultSession.g_guestBegin) {
            const uint64_t offset = reinterpret_cast<uintptr_t>(info->si_addr) - base;
            faultSession.lastFaultAddressOffset.store(offset,std::memory_order_relaxed);
            if (faultSession.dataFaultTableArmed.load(std::memory_order_relaxed)) {
                const unsigned count = faultSession.dataFaultAddressCount.load(std::memory_order_relaxed);
                unsigned slot = 0;
                for (; slot < count && slot < 16; ++slot)
                    if (faultSession.dataFaultAddressOffsets[slot].load(std::memory_order_relaxed) == offset) break;
                if (slot < 16) {
                    if (slot == count) {
                        faultSession.dataFaultAddressCount.store(count + 1,std::memory_order_relaxed);
                        faultSession.dataFaultAddressOffsets[slot].store(offset,std::memory_order_relaxed);
                    }
                    faultSession.dataFaultAddressHits[slot].fetch_add(1,std::memory_order_relaxed);
                } else faultSession.dataFaultAddressOverflow.fetch_add(1,std::memory_order_relaxed);
            }
        }
        if (loaded) return;
    }
#if defined(__aarch64__)
    if ((number == SIGBUS || number == SIGSEGV) && activeProbe && activeGuest &&
        activeGuest->sharedTextMode && info && context && !isInstrFetchFault) {
        auto TryEmulateSharedTextNominalAccess = [](const HmCacheImage *guest,
            uint64_t faultAddr, void *ctx) noexcept -> bool
        {
            if (!guest || !guest->sharedTextMode || !ctx) return false;
            uint64_t compactAddr = 0;
            if (!hm_cache_translate_shared_text_private_addr(guest, faultAddr, compactAddr)) {
                return false;
            }
            auto &state = static_cast<ucontext_t *>(ctx)->uc_mcontext;
    if ((state.pc & 3) != 0) return false;
    // Fault in target page(s) in the process's privateDataSlot (handling 16-byte LDP/STP straddle).
    (void)hm_cache_data_fault(guest, compactAddr);
    if (((compactAddr & 0x3fffULL) + 15ULL) >= 0x4000ULL) {
        (void)hm_cache_data_fault(guest, compactAddr + 15ULL);
    }

    const uint32_t insn = *reinterpret_cast<const uint32_t *>(state.pc);
    auto readReg = [&](uint32_t r) -> uint64_t { return r < 31 ? state.regs[r] : 0ULL; };
    auto writeReg = [&](uint32_t r, uint64_t v) { if (r < 31) state.regs[r] = v; };
    auto readBase = [&](uint32_t r) -> uint64_t { return r < 31 ? state.regs[r] : state.sp; };
    auto writeBase = [&](uint32_t r, uint64_t v) { if (r < 31) state.regs[r] = v; else state.sp = v; };
    auto loadSized = [](uint64_t addr, uint32_t sizeCode, uint32_t opc) -> uint64_t {
        switch (sizeCode) {
            case 0: {
                uint8_t v = *reinterpret_cast<const uint8_t *>(addr);
                if (opc == 2) return static_cast<uint64_t>(static_cast<int64_t>(static_cast<int8_t>(v)));
                if (opc == 3) return static_cast<uint64_t>(static_cast<uint32_t>(static_cast<int32_t>(static_cast<int8_t>(v))));
                return v;
            }
            case 1: {
                uint16_t v = 0;
                std::memcpy(&v, reinterpret_cast<const void *>(addr), 2);
                if (opc == 2) return static_cast<uint64_t>(static_cast<int64_t>(static_cast<int16_t>(v)));
                if (opc == 3) return static_cast<uint64_t>(static_cast<uint32_t>(static_cast<int32_t>(static_cast<int16_t>(v))));
                return v;
            }
            case 2: {
                uint32_t v = 0;
                std::memcpy(&v, reinterpret_cast<const void *>(addr), 4);
                if (opc == 2) return static_cast<uint64_t>(static_cast<int64_t>(static_cast<int32_t>(v)));
                return v;
            }
            default: {
                uint64_t v = 0;
                std::memcpy(&v, reinterpret_cast<const void *>(addr), 8);
                return v;
            }
        }
    };
    auto storeSized = [](uint64_t addr, uint32_t sizeCode, uint64_t val) {
        switch (sizeCode) {
            case 0: { uint8_t v = static_cast<uint8_t>(val); *reinterpret_cast<uint8_t *>(addr) = v; break; }
            case 1: { uint16_t v = static_cast<uint16_t>(val); std::memcpy(reinterpret_cast<void *>(addr), &v, 2); break; }
            case 2: { uint32_t v = static_cast<uint32_t>(val); std::memcpy(reinterpret_cast<void *>(addr), &v, 4); break; }
            default: { std::memcpy(reinterpret_cast<void *>(addr), &val, 8); break; }
        }
    };

    bool handled = false;
    const uint32_t rt = insn & 31U;
    const uint32_t rn = (insn >> 5) & 31U;
    const uint32_t sizeCode = (insn >> 30) & 3U;
    const bool isSimd = ((insn >> 26) & 1U) != 0;

    auto findFpsimd = [&]() -> struct fpsimd_context * {
        auto *p = reinterpret_cast<uint8_t *>(state.__reserved);
        const uint8_t *end = p + sizeof(state.__reserved);
        while (p + sizeof(struct _aarch64_ctx) <= end) {
            auto *hdr = reinterpret_cast<struct _aarch64_ctx *>(p);
            if (hdr->magic == 0 || hdr->size == 0) break;
            if (hdr->magic == FPSIMD_MAGIC && p + sizeof(struct fpsimd_context) <= end) {
                return reinterpret_cast<struct fpsimd_context *>(p);
            }
            p += hdr->size;
        }
        return nullptr;
    };

    // 1. Integer & SIMD LDR/STR (unsigned offset, unscaled, pre-index, post-index, register offset)
    const bool isUnsignedOff = (insn & 0x3b000000U) == 0x39000000U;
    const bool isImm9Ls = (insn & 0x3b200000U) == 0x38000000U;
    const bool isRegOffLs = (insn & 0x3b200c00U) == 0x38200800U;
    if ((isUnsignedOff || isImm9Ls || isRegOffLs) && !isSimd) {
        const uint32_t opc = (insn >> 22) & 3U;
        if (opc == 0) {
            storeSized(compactAddr, sizeCode, readReg(rt));
            handled = true;
        } else if (opc == 1 || opc == 2 || (opc == 3 && sizeCode < 2)) {
            writeReg(rt, loadSized(compactAddr, sizeCode, opc));
            handled = true;
        }
        if (handled && isImm9Ls) {
            const uint32_t mode = (insn >> 10) & 3U;
            if (mode == 1 || mode == 3) {
                const int64_t imm9 = (static_cast<int32_t>((insn >> 12) & 0x1ffU) << 23) >> 23;
                writeBase(rn, static_cast<uint64_t>(static_cast<int64_t>(readBase(rn)) + imm9));
            }
        }
    } else if ((isUnsignedOff || isImm9Ls || isRegOffLs) && isSimd) {
        if (auto *fp = findFpsimd()) {
            const uint32_t opc = (insn >> 22) & 3U;
            const bool isLoad = (opc & 1U) != 0;
            const size_t nbytes = (opc >= 2U && sizeCode == 0U) ? 16U : (size_t(1) << sizeCode);
            if (nbytes <= 16U) {
                if (isLoad) {
                    __uint128_t val = 0;
                    std::memcpy(&val, reinterpret_cast<const void *>(compactAddr), nbytes);
                    fp->vregs[rt] = val;
                } else {
                    __uint128_t val = fp->vregs[rt];
                    std::memcpy(reinterpret_cast<void *>(compactAddr), &val, nbytes);
                }
                handled = true;
                if (isImm9Ls) {
                    const uint32_t mode = (insn >> 10) & 3U;
                    if (mode == 1 || mode == 3) {
                        const int64_t imm9 = (static_cast<int32_t>((insn >> 12) & 0x1ffU) << 23) >> 23;
                        writeBase(rn, static_cast<uint64_t>(static_cast<int64_t>(readBase(rn)) + imm9));
                    }
                }
            }
        }
    }
    // 2. Integer & SIMD LDP/STP/LDPSW (signed offset, pre-index, post-index, non-temporal)
    else if ((insn & 0x3a000000U) == 0x28000000U && !isSimd) {
        const uint32_t opc = (insn >> 30) & 3U;
        const uint32_t isLoad = (insn >> 22) & 1U;
        const uint32_t rt2 = (insn >> 10) & 31U;
        if (opc == 2) { // 64-bit
            if (isLoad) {
                writeReg(rt, loadSized(compactAddr, 3, 1));
                writeReg(rt2, loadSized(compactAddr + 8, 3, 1));
            } else {
                storeSized(compactAddr, 3, readReg(rt));
                storeSized(compactAddr + 8, 3, readReg(rt2));
            }
            handled = true;
        } else if (opc == 0) { // 32-bit
            if (isLoad) {
                writeReg(rt, loadSized(compactAddr, 2, 1));
                writeReg(rt2, loadSized(compactAddr + 4, 2, 1));
            } else {
                storeSized(compactAddr, 2, readReg(rt));
                storeSized(compactAddr + 4, 2, readReg(rt2));
            }
            handled = true;
        } else if (opc == 1 && isLoad) { // LDPSW
            writeReg(rt, loadSized(compactAddr, 2, 2));
            writeReg(rt2, loadSized(compactAddr + 4, 2, 2));
            handled = true;
        }
        if (handled) {
            const uint32_t mode = (insn >> 23) & 3U;
            if (mode == 1 || mode == 3) {
                const int64_t imm7 = (static_cast<int32_t>((insn >> 15) & 0x7fU) << 25) >> 25;
                const int64_t scale = (opc == 2) ? 8 : 4;
                writeBase(rn, static_cast<uint64_t>(static_cast<int64_t>(readBase(rn)) + imm7 * scale));
            }
        }
    }
    // 2b. SIMD LDP/STP (`S`/`D`/`Q`, signed offset, pre-index, post-index, non-temporal)
    else if ((insn & 0x3a000000U) == 0x28000000U && isSimd) {
        if (auto *fp = findFpsimd()) {
            const uint32_t opc = (insn >> 30) & 3U;
            const uint32_t isLoad = (insn >> 22) & 1U;
            const uint32_t rt2 = (insn >> 10) & 31U;
            const size_t nbytes = (opc == 0) ? 4U : (opc == 1) ? 8U : (opc == 2) ? 16U : 0U;
            if (nbytes > 0) {
                if (isLoad) {
                    __uint128_t v1 = 0, v2 = 0;
                    std::memcpy(&v1, reinterpret_cast<const void *>(compactAddr), nbytes);
                    std::memcpy(&v2, reinterpret_cast<const void *>(compactAddr + nbytes), nbytes);
                    fp->vregs[rt] = v1;
                    fp->vregs[rt2] = v2;
                } else {
                    __uint128_t v1 = fp->vregs[rt], v2 = fp->vregs[rt2];
                    std::memcpy(reinterpret_cast<void *>(compactAddr), &v1, nbytes);
                    std::memcpy(reinterpret_cast<void *>(compactAddr + nbytes), &v2, nbytes);
                }
                handled = true;
                const uint32_t mode = (insn >> 23) & 3U;
                if (mode == 1 || mode == 3) {
                    const int64_t imm7 = (static_cast<int32_t>((insn >> 15) & 0x7fU) << 25) >> 25;
                    writeBase(rn, static_cast<uint64_t>(static_cast<int64_t>(readBase(rn)) + imm7 * static_cast<int64_t>(nbytes)));
                }
            }
        }
    }
    // 2c. ARMv8.3 LDAPR / LDAPRB / LDAPRH (`(insn & 0x3ffffc00) == 0x38bfc000`)
    else if ((insn & 0x3ffffc00U) == 0x38bfc000U) {
        uint64_t v = 0;
        switch (sizeCode) {
            case 0: v = __atomic_load_n(reinterpret_cast<const uint8_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
            case 1: v = __atomic_load_n(reinterpret_cast<const uint16_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
            case 2: v = __atomic_load_n(reinterpret_cast<const uint32_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
            default: v = __atomic_load_n(reinterpret_cast<const uint64_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
        }
        writeReg(rt, v);
        handled = true;
    }
    // 2d. ARMv8.4 LDAPUR / STLUR (`(insn & 0x3f200c00) == 0x19000000`)
    else if ((insn & 0x3f200c00U) == 0x19000000U) {
        const uint32_t opc = (insn >> 22) & 3U;
        if (opc == 0) {
            const uint64_t v = readReg(rt);
            switch (sizeCode) {
                case 0: __atomic_store_n(reinterpret_cast<uint8_t *>(compactAddr), static_cast<uint8_t>(v), __ATOMIC_RELEASE); break;
                case 1: __atomic_store_n(reinterpret_cast<uint16_t *>(compactAddr), static_cast<uint16_t>(v), __ATOMIC_RELEASE); break;
                case 2: __atomic_store_n(reinterpret_cast<uint32_t *>(compactAddr), static_cast<uint32_t>(v), __ATOMIC_RELEASE); break;
                default: __atomic_store_n(reinterpret_cast<uint64_t *>(compactAddr), v, __ATOMIC_RELEASE); break;
            }
            handled = true;
        } else if (opc == 1 || opc == 2 || (opc == 3 && sizeCode < 2)) {
            __atomic_thread_fence(__ATOMIC_ACQUIRE);
            writeReg(rt, loadSized(compactAddr, sizeCode, opc));
            handled = true;
        }
    }
    // 3. LSE CAS (`CAS`, `CASA`, `CASL`, `CASAL`) — MUST precede LDAR/STLR/LDXR/STXR
    // because both share top bits `(insn & 0x3f000000) == 0x08000000` (CAS has bit 21 = 1).
    else if ((insn & 0x3fa07c00U) == 0x08a07c00U) {
        const uint32_t rs = (insn >> 16) & 31U;
        const uint64_t desired = readReg(rt);
        switch (sizeCode) {
            case 0: { uint8_t exp = static_cast<uint8_t>(readReg(rs)); __atomic_compare_exchange_n(reinterpret_cast<uint8_t *>(compactAddr), &exp, static_cast<uint8_t>(desired), false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE); writeReg(rs, exp); break; }
            case 1: { uint16_t exp = static_cast<uint16_t>(readReg(rs)); __atomic_compare_exchange_n(reinterpret_cast<uint16_t *>(compactAddr), &exp, static_cast<uint16_t>(desired), false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE); writeReg(rs, exp); break; }
            case 2: { uint32_t exp = static_cast<uint32_t>(readReg(rs)); __atomic_compare_exchange_n(reinterpret_cast<uint32_t *>(compactAddr), &exp, static_cast<uint32_t>(desired), false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE); writeReg(rs, exp); break; }
            default: { uint64_t exp = readReg(rs); __atomic_compare_exchange_n(reinterpret_cast<uint64_t *>(compactAddr), &exp, desired, false, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE); writeReg(rs, exp); break; }
        }
        handled = true;
    }
    // 4. Load-Acquire / Store-Release / Exclusive (`LDAR`, `STLR`, `LDAXR`, `STLXR`, `LDXR`, `STXR`)
    else if ((insn & 0x3f200000U) == 0x08000000U) {
        const bool isLoad = ((insn >> 22) & 1U) != 0;
        const bool isOrdered = ((insn >> 23) & 1U) != 0;
        const uint32_t rs = (insn >> 16) & 31U;
        if (isLoad) {
            uint64_t v = 0;
            switch (sizeCode) {
                case 0: v = __atomic_load_n(reinterpret_cast<const uint8_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
                case 1: v = __atomic_load_n(reinterpret_cast<const uint16_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
                case 2: v = __atomic_load_n(reinterpret_cast<const uint32_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
                default: v = __atomic_load_n(reinterpret_cast<const uint64_t *>(compactAddr), __ATOMIC_ACQUIRE); break;
            }
            writeReg(rt, v);
            handled = true;
        } else {
            const uint64_t v = readReg(rt);
            switch (sizeCode) {
                case 0: __atomic_store_n(reinterpret_cast<uint8_t *>(compactAddr), static_cast<uint8_t>(v), __ATOMIC_RELEASE); break;
                case 1: __atomic_store_n(reinterpret_cast<uint16_t *>(compactAddr), static_cast<uint16_t>(v), __ATOMIC_RELEASE); break;
                case 2: __atomic_store_n(reinterpret_cast<uint32_t *>(compactAddr), static_cast<uint32_t>(v), __ATOMIC_RELEASE); break;
                default: __atomic_store_n(reinterpret_cast<uint64_t *>(compactAddr), v, __ATOMIC_RELEASE); break;
            }
            // STXR/STLXR (o2 == 0) writes status 0 (success) to Rs.
            if (!isOrdered) {
                writeReg(rs, 0ULL);
            }
            handled = true;
        }
    }
    // 5. LSE Atomic RMW (`SWP`, `LDADD`, `LDCLR`, `LDEOR`, `LDSET`)
    else if ((insn & 0x3b200c00U) == 0x38200000U) {
        const uint32_t rs = (insn >> 16) & 31U;
        const uint32_t op = (insn >> 12) & 0xfU;
        const uint64_t arg = readReg(rs);
        auto doRmw = [&](auto *ptr) -> uint64_t {
            using T = std::remove_pointer_t<decltype(ptr)>;
            const T a = static_cast<T>(arg);
            switch (op) {
                case 0x0: return __atomic_fetch_add(ptr, a, __ATOMIC_ACQ_REL);
                case 0x1: return __atomic_fetch_and(ptr, static_cast<T>(~a), __ATOMIC_ACQ_REL);
                case 0x2: return __atomic_fetch_xor(ptr, a, __ATOMIC_ACQ_REL);
                case 0x3: return __atomic_fetch_or(ptr, a, __ATOMIC_ACQ_REL);
                case 0x8: return __atomic_exchange_n(ptr, a, __ATOMIC_ACQ_REL);
                default: return 0;
            }
        };
        if (op <= 3U || op == 8U) {
            uint64_t old = 0;
            switch (sizeCode) {
                case 0: old = doRmw(reinterpret_cast<uint8_t *>(compactAddr)); break;
                case 1: old = doRmw(reinterpret_cast<uint16_t *>(compactAddr)); break;
                case 2: old = doRmw(reinterpret_cast<uint32_t *>(compactAddr)); break;
                default: old = doRmw(reinterpret_cast<uint64_t *>(compactAddr)); break;
            }
            writeReg(rt, old);
            handled = true;
        }
    }

    static std::atomic<uint64_t> sRedirectCount {0};
    struct HotPcSlot {
        std::atomic<uint64_t> pc {0};
        std::atomic<uint64_t> hits {0};
        std::atomic<uint32_t> insn {0};
    };
    constexpr size_t kHotSlots = 1024;
    static HotPcSlot sHotPcs[kHotSlots];
    static HotPcSlot sSbHotPcs[kHotSlots];
    static std::atomic<uint64_t> sSbRedirectCount {0};
    const uint64_t curPc = static_cast<uint64_t>(state.pc);
    auto recordHot = [&](HotPcSlot *table) {
        const size_t h = static_cast<size_t>((curPc >> 2) * 2654435761ULL) & (kHotSlots - 1U);
        for (size_t probe = 0; probe < 16; ++probe) {
            auto &slot = table[(h + probe) & (kHotSlots - 1U)];
            uint64_t existing = slot.pc.load(std::memory_order_relaxed);
            if (existing == curPc) {
                slot.hits.fetch_add(1, std::memory_order_relaxed);
                break;
            }
            if (existing == 0 && slot.pc.compare_exchange_strong(existing, curPc, std::memory_order_relaxed)) {
                slot.insn.store(insn, std::memory_order_relaxed);
                slot.hits.store(1, std::memory_order_relaxed);
                break;
            }
        }
    };
    const bool isSb = (!CurrentSession().customArgv.empty() &&
        CurrentSession().customArgv[0].find("SpringBoard") != std::string::npos);
    if (handled && curPc != 0) {
        recordHot(sHotPcs);
        if (isSb) {
            recordHot(sSbHotPcs);
            const uint64_t sbn = sSbRedirectCount.fetch_add(1, std::memory_order_relaxed) + 1;
            if ((sbn % 500000ULL) == 0ULL) {
                struct Entry { uint64_t pc; uint64_t hits; uint32_t insn; };
                std::vector<Entry> top;
                top.reserve(kHotSlots);
                for (auto &slot : sSbHotPcs) {
                    const uint64_t pc = slot.pc.load(std::memory_order_relaxed);
                    const uint64_t hits = slot.hits.load(std::memory_order_relaxed);
                    if (pc && hits >= 2000) top.push_back({pc, hits, slot.insn.load(std::memory_order_relaxed)});
                }
                std::sort(top.begin(), top.end(), [](const Entry &a, const Entry &b) { return a.hits > b.hits; });
                std::string summary;
                uint64_t topSum = 0;
                for (size_t i = 0; i < std::min<size_t>(top.size(), 15); ++i) {
                    topSum += top[i].hits;
                    char buf[80];
                    std::snprintf(buf, sizeof(buf), "%s0x%llx(%08x):%llu",
                        i ? " " : "", static_cast<unsigned long long>(top[i].pc),
                        top[i].insn, static_cast<unsigned long long>(top[i].hits));
                    summary += buf;
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                    "SpringBoardHotPCs n=%{public}llu top15Sum=%{public}llu(%{public}llu%%) distinct=%{public}zu top=[%{public}s]",
                    static_cast<unsigned long long>(sbn),
                    static_cast<unsigned long long>(topSum),
                    static_cast<unsigned long long>(sbn ? (topSum * 100ULL / sbn) : 0ULL),
                    top.size(), summary.c_str());
            }
        }
    }
    const uint64_t n = sRedirectCount.fetch_add(1, std::memory_order_relaxed) + 1;
    if (!handled || n <= 5 || (n % 500000ULL) == 0ULL) {
        OH_LOG_Print(LOG_APP, handled ? LOG_INFO : LOG_WARN, 0x484d, "HarmoniosPager",
            "SharedTextNominalRedirect n=%{public}llu handled=%{public}d pc=0x%{public}llx insn=0x%{public}08x nominal=0x%{public}llx compact=0x%{public}llx",
            static_cast<unsigned long long>(n), int(handled),
            static_cast<unsigned long long>(state.pc), insn,
            static_cast<unsigned long long>(faultAddr),
            static_cast<unsigned long long>(compactAddr));
    }
            if (!handled) return false;
            // Promote nominal base register(s) ONLY for the verified libobjc
            // _read_images classlist walk (`add x21, x22, x27, uxtx #3; ldr x23, [x21]`).
            hm_try_promote_libobjc_classlist_loop(
                state.pc,
                reinterpret_cast<uintptr_t>(guest->base),
                guest->span,
                insn, rn, rt,
                faultAddr, compactAddr,
                state.regs,
                [guest](uint64_t nominal, uint64_t &compact) {
                    return hm_cache_translate_shared_text_private_addr(guest, nominal, compact);
                });
            state.pc += 4;
            return true;
        };
        const auto savedErrno = errno;
        const bool emulated = TryEmulateSharedTextNominalAccess(
            activeGuest, reinterpret_cast<uintptr_t>(info->si_addr), context);
        errno = savedErrno;
        if (emulated) return;

        // Shared-TEXT libobjc headerForClass -> getsegmentdata(mh, "__DATA", &sz):
        // jump cleanly to getsegmentdata's own `return NULL;` epilogue when `mh` is invalid.
        {
            auto &st = static_cast<ucontext_t *>(context)->uc_mcontext;
            uint64_t epiloguePc = 0;
            if (hm_check_getsegmentdata_invalid_header(
                    st.pc,
                    reinterpret_cast<uintptr_t>(activeGuest->base),
                    activeGuest->span,
                    st.regs[21],
                    epiloguePc)) {
                st.pc = epiloguePc;
                return;
            }
            // Shared-TEXT Swift release/destroy null-isa guard (instruction-pattern
            // verified, no hardcoded offsets): if `ldur x8, [x16, #-0x10]` faults
            // below 0x1000 right before `blr x8; ldp x29, x30, [sp, #0x50]`, skip
            // the bogus destroy and return via the function's own epilogue.
            const uint64_t nullFaultAddr = reinterpret_cast<uintptr_t>(info->si_addr);
            if (nullFaultAddr < 0x1000ULL && (st.pc & 3ULL) == 0 &&
                st.pc >= reinterpret_cast<uintptr_t>(activeGuest->base) &&
                st.pc + 20 <= reinterpret_cast<uintptr_t>(activeGuest->base) + activeGuest->span) {
                uint32_t w0 = 0, w3 = 0, w4 = 0;
                std::memcpy(&w0, reinterpret_cast<const void *>(st.pc), 4);
                std::memcpy(&w3, reinterpret_cast<const void *>(st.pc + 12), 4);
                std::memcpy(&w4, reinterpret_cast<const void *>(st.pc + 16), 4);
                if (w0 == 0xf85f0e08U && w3 == 0xd63f0100U && w4 == 0xa9457bfdU) {
                    static std::atomic<uint64_t> sSwiftDestroyGuards {0};
                    const uint64_t gn = sSwiftDestroyGuards.fetch_add(1, std::memory_order_relaxed) + 1;
                    if (gn <= 5) {
                        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                            "SharedText Swift null-isa destroy guarded n=%{public}llu pc=0x%{public}llx x16=0x%{public}llx",
                            static_cast<unsigned long long>(gn),
                            static_cast<unsigned long long>(st.pc),
                            static_cast<unsigned long long>(st.regs[16]));
                    }
                    st.pc += 16;
                    return;
                }
            }
            // Shared-TEXT Swift null-metadata VWT guard (instruction-pattern
            // verified, no hardcoded offsets): if `ldur x8, [x9, #-0x8]` faults
            // at `-8` (`x9 == 0`) right before `mov x16, x8; mov x17, x9; movk x17, #0x2e3f, lsl #48`,
            // return nil/0 cleanly via the function's own `sub sp, x29, #0x40; ldp x29, x30, [sp, #0x40]` epilogue.
            if (nullFaultAddr == 0xfffffffffffffff8ULL && st.regs[9] == 0 && (st.pc & 3ULL) == 0 &&
                st.pc >= reinterpret_cast<uintptr_t>(activeGuest->base) &&
                st.pc + 0x400ULL <= reinterpret_cast<uintptr_t>(activeGuest->base) + activeGuest->span) {
                uint32_t w0 = 0, w1 = 0, w2 = 0, w3 = 0;
                std::memcpy(&w0, reinterpret_cast<const void *>(st.pc), 4);
                std::memcpy(&w1, reinterpret_cast<const void *>(st.pc + 4), 4);
                std::memcpy(&w2, reinterpret_cast<const void *>(st.pc + 8), 4);
                std::memcpy(&w3, reinterpret_cast<const void *>(st.pc + 12), 4);
                if (w0 == 0xf85f8d28U && w1 == 0xaa0803f0U && w2 == 0xaa0903f1U && w3 == 0xf2e5c7f1U) {
                    for (uint64_t off = 16; off + 8 <= 0x400ULL; off += 4) {
                        uint32_t e0 = 0, e1 = 0;
                        std::memcpy(&e0, reinterpret_cast<const void *>(st.pc + off), 4);
                        std::memcpy(&e1, reinterpret_cast<const void *>(st.pc + off + 4), 4);
                        if (e0 == 0xd10103bfU && e1 == 0xa9447bfdU) {
                            static std::atomic<uint64_t> sSwiftVwtGuards {0};
                            const uint64_t gn = sSwiftVwtGuards.fetch_add(1, std::memory_order_relaxed) + 1;
                            if (gn <= 5) {
                                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                                    "SharedText Swift null-metadata VWT guarded n=%{public}llu pc=0x%{public}llx -> epilogue=0x%{public}llx",
                                    static_cast<unsigned long long>(gn),
                                    static_cast<unsigned long long>(st.pc),
                                    static_cast<unsigned long long>(st.pc + off));
                            }
                            st.regs[0] = 0;
                            st.pc += off;
                            return;
                        }
                    }
                }
            }
            // Shared-TEXT Swift null-VWT call guard (`ldr x8, [x16, #0x28]!` with x16==0
            // right before `blr x8; mov x0, x19; ldp x29, x30, [sp, #0x10]`): skip the
            // bogus VWT call and return cleanly via the function's epilogue at `pc + 20`,
            // or unwind through `savedX29` when the immediate caller's `[sp + 0x28]` return
            // address is NULL (broken destroy trampoline frame).
            if (nullFaultAddr == 0x28ULL && st.regs[16] == 0 && (st.pc & 3ULL) == 0 &&
                st.pc >= reinterpret_cast<uintptr_t>(activeGuest->base) &&
                st.pc + 28 <= reinterpret_cast<uintptr_t>(activeGuest->base) + activeGuest->span) {
                uint32_t w0 = 0, w4 = 0, w6 = 0;
                std::memcpy(&w0, reinterpret_cast<const void *>(st.pc), 4);
                std::memcpy(&w4, reinterpret_cast<const void *>(st.pc + 16), 4);
                std::memcpy(&w6, reinterpret_cast<const void *>(st.pc + 24), 4);
                if (w0 == 0xf8428e08U && w4 == 0xd63f0100U && w6 == 0xa9417bfdU) {
                    static std::atomic<uint64_t> sSwiftVwtCopyGuards {0};
                    const uint64_t gn = sSwiftVwtCopyGuards.fetch_add(1, std::memory_order_relaxed) + 1;
                    const uint64_t cBase = reinterpret_cast<uintptr_t>(activeGuest->base);
                    const uint64_t cEnd = cBase + activeGuest->span;
                    uint64_t savedX29 = 0, retAddr = 0, callerSavedLr = 0;
                    std::memcpy(&savedX29, reinterpret_cast<const void *>(st.sp + 0x10), 8);
                    std::memcpy(&retAddr, reinterpret_cast<const void *>(st.sp + 0x18), 8);
                    std::memcpy(&callerSavedLr, reinterpret_cast<const void *>(st.sp + 0x28), 8);
                    bool unwoundViaFp = false;
                    const uint64_t callerLrStripped = hm_pac_strip_instruction(callerSavedLr);
                    if ((callerLrStripped < cBase || callerLrStripped >= cEnd) &&
                        retAddr >= cBase && retAddr + 8 <= cEnd &&
                        savedX29 > st.sp && (savedX29 - st.sp) <= 0x200ULL && (savedX29 & 7ULL) == 0) {
                        uint32_t r0 = 0, r1 = 0;
                        std::memcpy(&r0, reinterpret_cast<const void *>(retAddr), 4);
                        std::memcpy(&r1, reinterpret_cast<const void *>(retAddr + 4), 4);
                        if (r0 == 0xa8c17bfdU && r1 == 0xd65f03c0U) {
                            uint64_t gpX29 = 0, gpX30 = 0;
                            std::memcpy(&gpX29, reinterpret_cast<const void *>(savedX29), 8);
                            std::memcpy(&gpX30, reinterpret_cast<const void *>(savedX29 + 8), 8);
                            const uint64_t gpPc = hm_pac_strip_instruction(gpX30);
                            if (gpPc >= cBase && gpPc < cEnd) {
                                // Restore the enclosing `0x6101c63e80`-style frame (`add x29, sp, #0x50`):
                                // x20/x19 at [savedX29-0x10], x10/x9 at -0x20, x12/x11 at -0x30,
                                // x14/x13 at -0x40, x15 at -0x50, sp = savedX29 + 0x10.
                                std::memcpy(&st.regs[20], reinterpret_cast<const void *>(savedX29 - 0x10), 8);
                                std::memcpy(&st.regs[19], reinterpret_cast<const void *>(savedX29 - 0x08), 8);
                                std::memcpy(&st.regs[10], reinterpret_cast<const void *>(savedX29 - 0x20), 8);
                                std::memcpy(&st.regs[9],  reinterpret_cast<const void *>(savedX29 - 0x18), 8);
                                std::memcpy(&st.regs[12], reinterpret_cast<const void *>(savedX29 - 0x30), 8);
                                std::memcpy(&st.regs[11], reinterpret_cast<const void *>(savedX29 - 0x28), 8);
                                std::memcpy(&st.regs[14], reinterpret_cast<const void *>(savedX29 - 0x40), 8);
                                std::memcpy(&st.regs[13], reinterpret_cast<const void *>(savedX29 - 0x38), 8);
                                std::memcpy(&st.regs[15], reinterpret_cast<const void *>(savedX29 - 0x50), 8);
                                st.regs[29] = gpX29;
                                st.regs[30] = gpPc;
                                st.sp = savedX29 + 0x10;
                                st.pc = gpPc;
                                unwoundViaFp = true;
                            }
                        }
                    }
                    if (gn <= 5) {
                        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                            "SharedText Swift null-VWT call guarded n=%{public}llu pc=0x%{public}llx unwindFp=%{public}d nextPc=0x%{public}llx",
                            static_cast<unsigned long long>(gn),
                            static_cast<unsigned long long>(st.pc),
                            unwoundViaFp ? 1 : 0,
                            static_cast<unsigned long long>(unwoundViaFp ? st.pc : (st.pc + 20)));
                    }
                    if (!unwoundViaFp) {
                        st.pc += 20;
                    }
                    return;
                }
            }
            // Shared-TEXT Swift null-object VWT destroy thunk guard:
            // `ldr x0, [x0]; b swift_release` called with `x0 == 0` (leaf/tail-call
            // thunk with no stack frame). Return cleanly to `lr` when `lr` is in cache.
            if (nullFaultAddr == 0 && st.regs[0] == 0 && (st.pc & 3ULL) == 0 &&
                st.pc >= reinterpret_cast<uintptr_t>(activeGuest->base) &&
                st.pc + 8 <= reinterpret_cast<uintptr_t>(activeGuest->base) + activeGuest->span) {
                uint32_t w0 = 0, w1 = 0;
                std::memcpy(&w0, reinterpret_cast<const void *>(st.pc), 4);
                std::memcpy(&w1, reinterpret_cast<const void *>(st.pc + 4), 4);
                const uint64_t lrPc = hm_pac_strip_instruction(st.regs[30]);
                const uint64_t cBase = reinterpret_cast<uintptr_t>(activeGuest->base);
                if (w0 == 0xf9400000U && (w1 & 0xfc000000U) == 0x14000000U &&
                    lrPc >= cBase && lrPc < cBase + activeGuest->span) {
                    static std::atomic<uint64_t> sSwiftNullObjDestroy {0};
                    const uint64_t gn = sSwiftNullObjDestroy.fetch_add(1, std::memory_order_relaxed) + 1;
                    if (gn <= 5) {
                        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                            "SharedText Swift null-obj VWT destroy guarded n=%{public}llu pc=0x%{public}llx -> lr=0x%{public}llx",
                            static_cast<unsigned long long>(gn),
                            static_cast<unsigned long long>(st.pc),
                            static_cast<unsigned long long>(lrPc));
                    }
                    st.pc = lrPc;
                    return;
                }
            }
        }
    }
    if ((number == SIGBUS || number == SIGSEGV) && activeProbe && activeGuest &&
        activeGuest->sharedTextMode && activeGuest->privateDataBase && info && context && isInstrFetchFault) {
        // Shared-TEXT PrivateData -> __TEXT RelativeDirectPointer jump:
        // if an instruction fetch faults at `nominal_code_addr + (compact - nominal)`,
        // redirect `pc` back into the executable Shared-TEXT range.
        auto &st = static_cast<ucontext_t *>(context)->uc_mcontext;
        const uint64_t faultAddr = reinterpret_cast<uintptr_t>(info->si_addr);
        uint64_t targetPc = 0;
        const uint64_t hintPtrs[5] = {
            st.regs[16], st.regs[17], st.regs[0], st.regs[8], st.regs[9]
        };
        if (st.pc == faultAddr &&
            hm_cache_try_redirect_shared_text_shifted_pc(activeGuest, faultAddr, targetPc, hintPtrs, 5)) {
            static std::atomic<uint64_t> sShiftedPcRedirects {0};
            const uint64_t rn = sShiftedPcRedirects.fetch_add(1, std::memory_order_relaxed) + 1;
            if (rn <= 10) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "SharedText shifted-PC redirected n=%{public}llu fault=0x%{public}llx -> target=0x%{public}llx lr=0x%{public}llx x16=0x%{public}llx",
                    static_cast<unsigned long long>(rn),
                    static_cast<unsigned long long>(faultAddr),
                    static_cast<unsigned long long>(targetPc),
                    static_cast<unsigned long long>(st.regs[30]),
                    static_cast<unsigned long long>(st.regs[16]));
            }
            st.pc = targetPc;
            return;
        }
    }
#endif

    if (DispatchSwiftValueWitnessAddress(number, context)) return;
    if (AdaptSignedSwiftValueWitness(number, info, context)) return;
    if (AdaptUnsignedObjcPointer(number, context)) return;
#if defined(__aarch64__)
    if (number == SIGILL && context && activeGuest && (static_cast<ucontext_t *>(context)->uc_mcontext.pc & 3) == 0) {
        auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
        const uint32_t insn = *reinterpret_cast<const uint32_t *>(state.pc);
        {
            static std::atomic<uint64_t> sSigillTotal{0};
            const uint64_t c = sSigillTotal.fetch_add(1, std::memory_order_relaxed) + 1;
            if (c % 250000ULL == 1ULL) {
                const uint64_t off = (guestBegin && state.pc >= guestBegin)
                    ? (state.pc - guestBegin) : 0;
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "SIGILL_HOT n=%{public}llu off=0x%{public}llx pc=0x%{public}llx insn=0x%{public}08x",
                    (unsigned long long)c,
                    (unsigned long long)off, (unsigned long long)state.pc, insn);
            }
        }
        bool handled = false;
        if ((insn & 0xfffffc00U) == 0xd71f0800U || (insn & 0xfffffc00U) == 0xd71f0c00U) {
            // braa / brab xN, xM
            const uint32_t rn = (insn >> 5) & 31U;
            state.pc = hm_pac_strip_instruction(rn == 31U ? 0ULL : state.regs[rn]);
            handled = true;
        } else if ((insn & 0xfffffc00U) == 0xd73f0800U || (insn & 0xfffffc00U) == 0xd73f0c00U) {
            // blraa / blrab xN, xM
            const uint32_t rn = (insn >> 5) & 31U;
            const uint64_t target = hm_pac_strip_instruction(rn == 31U ? 0ULL : state.regs[rn]);
            state.regs[30] = state.pc + 4;
            state.pc = target;
            handled = true;
        } else if ((insn & 0xfffffc1fU) == 0xd61f081fU || (insn & 0xfffffc1fU) == 0xd61f0c1fU) {
            // braaz / brabz xN
            const uint32_t rn = (insn >> 5) & 31U;
            state.pc = hm_pac_strip_instruction(rn == 31U ? 0ULL : state.regs[rn]);
            handled = true;
        } else if ((insn & 0xfffffc1fU) == 0xd63f081fU || (insn & 0xfffffc1fU) == 0xd63f0c1fU) {
            // blraaz / blrabz xN
            const uint32_t rn = (insn >> 5) & 31U;
            const uint64_t target = hm_pac_strip_instruction(rn == 31U ? 0ULL : state.regs[rn]);
            state.regs[30] = state.pc + 4;
            state.pc = target;
            handled = true;
        } else if ((insn & 0xfffffbe0U) == 0xd65f0be0U) {
            // retaa / retab / retaasppcr / retabsppcr
            state.pc = hm_pac_strip_instruction(state.regs[30]);
            handled = true;
        } else if ((insn & 0xfffff000U) == 0xdac10000U || (insn & 0xfffff000U) == 0xdac12000U) {
            // pacia / pacib / pacda / pacdb / paciza / pacizb / pacdza / pacdzb
            state.pc += 4;
            handled = true;
        } else if ((insn & 0xfffff000U) == 0xdac11000U || (insn & 0xfffff000U) == 0xdac13000U ||
                   (insn & 0xffffffe0U) == 0xdac143e0U || (insn & 0xffffffe0U) == 0xdac147e0U) {
            // autia / autib / autda / autdb / autiz* / autdz* / xpaci / xpacd
            const uint32_t rd = insn & 31U;
            if (rd < 31U) state.regs[rd] = hm_pac_strip_data(state.regs[rd]);
            state.pc += 4;
            handled = true;
        } else if ((insn & 0xffe0fc00U) == 0x9ac03000U) {
            // pacga xD, xN, xM
            const uint32_t rd = insn & 31U;
            if (rd < 31U) state.regs[rd] = 0;
            state.pc += 4;
            handled = true;
        } else if ((insn & 0x7ff00000U) == 0x11c00000U) {
            // ARMv8.9 FEAT_CSSC: SMAX / UMAX / SMIN / UMIN (immediate)
            // 0x11c00000 = SMAX (#simm8), 0x11c40000 = UMAX (#uimm8)
            // 0x11c80000 = SMIN (#simm8), 0x11cc0000 = UMIN (#uimm8)
            const bool sf = (insn >> 31) != 0;
            const uint32_t op = (insn >> 18) & 3U;
            const uint32_t imm8 = (insn >> 10) & 0xffU;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rd = insn & 31U;
            const uint64_t a = (rn == 31U) ? 0ULL : state.regs[rn];
            uint64_t res = 0;
            if (sf) {
                if (op == 0U || op == 2U) {
                    const int64_t sa = static_cast<int64_t>(a);
                    const int64_t sb = static_cast<int64_t>(static_cast<int8_t>(imm8));
                    res = (op == 0U) ? ((sa > sb) ? a : static_cast<uint64_t>(sb))
                                     : ((sa < sb) ? a : static_cast<uint64_t>(sb));
                } else {
                    const uint64_t ub = static_cast<uint64_t>(imm8);
                    res = (op == 1U) ? ((a > ub) ? a : ub) : ((a < ub) ? a : ub);
                }
            } else {
                const uint32_t a32 = static_cast<uint32_t>(a);
                if (op == 0U || op == 2U) {
                    const int32_t sa = static_cast<int32_t>(a32);
                    const int32_t sb = static_cast<int32_t>(static_cast<int8_t>(imm8));
                    res = (op == 0U) ? ((sa > sb) ? static_cast<uint64_t>(a32) : static_cast<uint64_t>(static_cast<uint32_t>(sb)))
                                     : ((sa < sb) ? static_cast<uint64_t>(a32) : static_cast<uint64_t>(static_cast<uint32_t>(sb)));
                } else {
                    const uint32_t ub = imm8;
                    res = (op == 1U) ? static_cast<uint64_t>((a32 > ub) ? a32 : ub)
                                     : static_cast<uint64_t>((a32 < ub) ? a32 : ub);
                }
            }
            if (rd < 31U) state.regs[rd] = res;
            state.pc += 4;
            handled = true;
        } else if ((insn & 0x7fe0f000U) == 0x1ac06000U) {
            // ARMv8.9 FEAT_CSSC: SMAX / UMAX / SMIN / UMIN (register)
            // 0x6000 = SMAX, 0x6400 = UMAX, 0x6800 = SMIN, 0x6c00 = UMIN
            const bool sf = (insn >> 31) != 0;
            const uint32_t op = (insn >> 10) & 3U;
            const uint32_t rm = (insn >> 16) & 31U;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rd = insn & 31U;
            const uint64_t a = (rn == 31U) ? 0ULL : state.regs[rn];
            const uint64_t b = (rm == 31U) ? 0ULL : state.regs[rm];
            uint64_t res = 0;
            if (sf) {
                if (op == 0U) res = (static_cast<int64_t>(a) > static_cast<int64_t>(b)) ? a : b;
                else if (op == 1U) res = (a > b) ? a : b;
                else if (op == 2U) res = (static_cast<int64_t>(a) < static_cast<int64_t>(b)) ? a : b;
                else res = (a < b) ? a : b;
            } else {
                const uint32_t a32 = static_cast<uint32_t>(a);
                const uint32_t b32 = static_cast<uint32_t>(b);
                if (op == 0U) res = (static_cast<int32_t>(a32) > static_cast<int32_t>(b32)) ? a32 : b32;
                else if (op == 1U) res = (a32 > b32) ? a32 : b32;
                else if (op == 2U) res = (static_cast<int32_t>(a32) < static_cast<int32_t>(b32)) ? a32 : b32;
                else res = (a32 < b32) ? a32 : b32;
            }
            if (rd < 31U) state.regs[rd] = res;
            state.pc += 4;
            handled = true;
        } else if ((insn & 0x7ffffc00U) == 0x5ac01800U || (insn & 0x7ffffc00U) == 0x5ac01c00U ||
                   (insn & 0x7ffffc00U) == 0x5ac02000U) {
            // ARMv8.9 FEAT_CSSC: CTZ (0x1800), CNT (0x1c00), ABS (0x2000)
            const bool sf = (insn >> 31) != 0;
            const uint32_t sub = (insn >> 10) & 0x3fU;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rd = insn & 31U;
            const uint64_t a = (rn == 31U) ? 0ULL : state.regs[rn];
            uint64_t res = 0;
            if (sub == 0x06U) {
                // CTZ
                res = sf ? static_cast<uint64_t>(a ? __builtin_ctzll(a) : 64)
                         : static_cast<uint64_t>(static_cast<uint32_t>(a) ? __builtin_ctz(static_cast<uint32_t>(a)) : 32);
            } else if (sub == 0x07U) {
                // CNT
                res = sf ? static_cast<uint64_t>(__builtin_popcountll(a))
                         : static_cast<uint64_t>(__builtin_popcount(static_cast<uint32_t>(a)));
            } else {
                // ABS
                if (sf) {
                    const int64_t s = static_cast<int64_t>(a);
                    res = (s < 0) ? (0ULL - a) : a;
                } else {
                    const uint32_t a32 = static_cast<uint32_t>(a);
                    const int32_t s32 = static_cast<int32_t>(a32);
                    res = (s32 < 0) ? static_cast<uint64_t>(0U - a32) : static_cast<uint64_t>(a32);
                }
            }
            if (rd < 31U) state.regs[rd] = res;
            state.pc += 4;
            handled = true;
        } else if (insn == 0xd50324ffU || insn == 0xdac1a3feU || insn == 0xdac1a7feU ||
                   insn == 0xdac1bffeU || insn == 0xdac1bbfeU ||
                   (insn & 0xffe0001fU) == 0xf380001fU || (insn & 0xffe0001fU) == 0xf3a0001fU) {
            // ARMv9.5 FEAT_PAuth_LR: PACM / PACIASPPC / PACIBSPPC / AUTIASPPC / AUTIBSPPC / PACIBSPPCR-style
            state.pc += 4;
            handled = true;
        } else if ((insn & 0xffe0001fU) == 0x5500001fU || (insn & 0xffe0001fU) == 0x5520001fU) {
            // ARMv9.5 FEAT_PAuth_LR: RETAASPPC / RETABSPPC
            state.pc = hm_pac_strip_instruction(state.regs[30]);
            handled = true;
        } else if ((insn & 0xffe00000U) == 0x9b600000U) {
            // ARMv9.5 FEAT_CPA: MADDPT (o0=0) / MSUBPT (o0=1)
            const bool isSub = ((insn >> 15) & 1U) != 0;
            const uint32_t rm = (insn >> 16) & 31U;
            const uint32_t ra = (insn >> 10) & 31U;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rd = insn & 31U;
            const uint64_t a = (ra == 31U) ? 0ULL : state.regs[ra];
            const uint64_t n = (rn == 31U) ? 0ULL : state.regs[rn];
            const uint64_t m = (rm == 31U) ? 0ULL : state.regs[rm];
            const uint64_t prod = n * m;
            if (rd < 31U) state.regs[rd] = isSub ? (a - prod) : (a + prod);
            state.pc += 4;
            handled = true;
        } else if ((insn & 0xffe0e000U) == 0x9a002000U || (insn & 0xffe0e000U) == 0xda002000U) {
            // ARMv9.5 FEAT_CPA: ADDPT / SUBPT
            const bool isSub = ((insn >> 30) & 1U) != 0;
            const uint32_t rm = (insn >> 16) & 31U;
            const uint32_t imm3 = (insn >> 10) & 7U;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rd = insn & 31U;
            const uint64_t base = (rn == 31U) ? state.sp : state.regs[rn];
            const uint64_t off = ((rm == 31U) ? 0ULL : state.regs[rm]) << imm3;
            const uint64_t res = isSub ? (base - off) : (base + off);
            if (rd == 31U) state.sp = res;
            else state.regs[rd] = res;
            state.pc += 4;
            handled = true;
        } else if ((insn & 0xff200400U) == 0xf8200400U) {
            // ldraa / ldrab xT, [xN, #simm10]{!}
            const int64_t sBit = (insn >> 22) & 1U;
            const int64_t imm9 = (insn >> 12) & 0x1ffU;
            const int64_t offset = ((sBit ? -512LL : 0LL) + imm9) * 8LL;
            const bool writeback = ((insn >> 11) & 1U) != 0;
            const uint32_t rn = (insn >> 5) & 31U;
            const uint32_t rt = insn & 31U;
            const uint64_t base = (rn == 31U) ? state.sp : hm_pac_strip_data(state.regs[rn]);
            const uint64_t addr = static_cast<uint64_t>(static_cast<int64_t>(base) + offset);
            uint64_t val = 0;
            if (hm_guest_copy_in(activeGuest, addr, reinterpret_cast<uint8_t *>(&val), sizeof(val)) == 0) {
                if (rt < 31U) state.regs[rt] = val;
                if (writeback) {
                    if (rn == 31U) state.sp = addr;
                    else state.regs[rn] = addr;
                }
                state.pc += 4;
                handled = true;
            }
        }
        if (handled) {
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
#endif
#if defined(__aarch64__)
    if (number == SIGSEGV && context && activeGuest) {
        auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
        const auto gBase = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
        const uintptr_t faultAddr = info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0;
        if (gBase && state.pc == faultAddr &&
                state.pc >= gBase + 0x148000000ULL && state.pc < gBase + 0x14801c000ULL) {
            // SubCache 33 objc_msgSend$ selector stubs (0x148000000..0x14801c000) are
            // omitted from libhm_ioscache.so (LOAD 285 begins at 0x14801c000).
            // Emulate libswiftQuartzCore's 3 NSValue stubs async-signal-safely using
            // pre-cached selectors & _objc_msgSend (e.g. NavigationStack back-button
            // long-press history menu).
            auto &session = CurrentSession();
            const uint64_t stubOff = state.pc - gBase;
            auto isSubCache33 = [gBase](uint64_t addr) -> bool {
                return addr >= gBase + 0x148000000ULL && addr < gBase + 0x14801c000ULL;
            };
            uint64_t sel = 0;
            uint64_t msgSend = session.cachedObjcMsgSend.load(std::memory_order_acquire);
            if (isSubCache33(msgSend)) msgSend = 0;
            if (!msgSend) {
                // `/usr/lib/objc/libobjcMsgSend.dylib` at cache+0x8000800 is an executable
                // copy of `_objc_msgSend` in LOAD 1 (`0x400000..0x8130000`). Verify its
                // ARM64e `cmp x0, #0` (0xf100001f) prologue before caching.
                uint32_t probeInsn = 0;
                const uint64_t execMsgSend = gBase + 0x8000800ULL;
                if (hm_guest_copy_in(activeGuest, execMsgSend, reinterpret_cast<uint8_t *>(&probeInsn), 4) == 0 &&
                        probeInsn == 0xf100001fU) {
                    msgSend = execMsgSend;
                    session.cachedObjcMsgSend.store(msgSend, std::memory_order_release);
                }
            }
            if (stubOff == 0x148000800ULL && msgSend) {
                // Direct branch to subCache33's non-executable copy of `_objc_msgSend`
                // (`x1` already holds the selector).
                state.pc = msgSend;
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
            switch (stubOff) {
                case 0x148007780ULL:
                    sel = session.cachedSelValueWithBytesObjCType.load(std::memory_order_acquire);
                    if (!sel) sel = gBase + 0x757cfc20ULL; // initWithBytes:objCType:
                    break;
                case 0x148004e20ULL:
                    sel = session.cachedSelObjCType.load(std::memory_order_acquire);
                    if (!sel) sel = gBase + 0x75314cc8ULL; // objCType
                    break;
                case 0x148007770ULL:
                    sel = session.cachedSelGetValueSize.load(std::memory_order_acquire);
                    if (!sel) sel = gBase + 0x7530eb2bULL; // getValue:size:
                    break;
                // libusd_ms.dylib (MercuryPosterExtension / Celosia 3D wallpaper):
                //   0x14800b570 -> -[NSURL URLByResolvingSymlinksInPath]
                //   0x14800b5e0 -> -[NSString UTF8String]
                case 0x14800b570ULL: sel = gBase + 0x762f5e1fULL; break;
                case 0x14800b5e0ULL: sel = gBase + 0x755efdc8ULL; break;
                default: break;
            }
            // Generic decoder for non-executable subCache33 `objc_msgSend$` stubs:
            //   adrp x1, page; add/ldr x1, x1, #off; (b _objc_msgSend | adrp x16 + ldr/add x16 + br x16)
            uint32_t stubInsns[4] {};
            if ((!sel || !msgSend) &&
                    hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(stubInsns), sizeof(stubInsns)) == 0) {
                auto decodeAdrp = [](uint64_t pc, uint32_t insn) -> uint64_t {
                    int64_t imm = (static_cast<int64_t>((insn >> 5) & 0x7ffffU) << 2) |
                                  static_cast<int64_t>((insn >> 29) & 0x3U);
                    if (imm & (1LL << 20)) imm |= ~((1LL << 21) - 1);
                    return (pc & ~0xfffULL) + static_cast<uint64_t>(imm << 12);
                };
                const uint32_t i0 = stubInsns[0], i1 = stubInsns[1], i2 = stubInsns[2], i3 = stubInsns[3];
                if (!sel && (i0 & 0x9f00001fU) == 0x90000001U) {
                    const uint64_t selPage = decodeAdrp(state.pc, i0);
                    if ((i1 & 0xffc003ffU) == 0x91000021U) {
                        // ADD X1, X1, #imm12 (direct C-string SEL in dyld_shared_cache)
                        sel = selPage + static_cast<uint64_t>((i1 >> 10) & 0xfffU);
                    } else if ((i1 & 0xffc003ffU) == 0xf9400021U) {
                        // LDR X1, [X1, #imm12*8] (indirect __objc_selrefs load)
                        const uint64_t selAddr = selPage + (static_cast<uint64_t>((i1 >> 10) & 0xfffU) << 3);
                        uint64_t loadedSel = 0;
                        if (hm_guest_copy_in(activeGuest, selAddr, reinterpret_cast<uint8_t *>(&loadedSel), 8) == 0) {
                            sel = loadedSel;
                        }
                    }
                }
                if (!msgSend) {
                    uint64_t candidate = 0;
                    if ((i2 & 0xfc000000U) == 0x14000000U) {
                        int64_t imm26 = static_cast<int64_t>(i2 & 0x03ffffffU);
                        if (imm26 & (1LL << 25)) imm26 |= ~((1LL << 26) - 1);
                        candidate = (state.pc + 8) + static_cast<uint64_t>(imm26 << 2);
                    } else if ((i2 & 0x9f00001fU) == 0x90000010U) {
                        const uint64_t base16 = decodeAdrp(state.pc + 8, i2);
                        if ((i3 & 0xffc003ffU) == 0xf9400210U) {
                            const uint64_t ptrAddr = base16 + (static_cast<uint64_t>((i3 >> 10) & 0xfffU) << 3);
                            uint64_t loadedFn = 0;
                            if (hm_guest_copy_in(activeGuest, ptrAddr, reinterpret_cast<uint8_t *>(&loadedFn), 8) == 0) {
                                candidate = hm_pac_strip_instruction(loadedFn);
                            }
                        } else if ((i3 & 0xffc003ffU) == 0x91000210U) {
                            candidate = base16 + static_cast<uint64_t>((i3 >> 10) & 0xfffU);
                        }
                    }
                    if (candidate && !isSubCache33(candidate)) {
                        msgSend = candidate;
                        session.cachedObjcMsgSend.store(msgSend, std::memory_order_release);
                    }
                }
            }
            if (sel && msgSend) {
                state.regs[1] = sel;
                state.pc = msgSend;
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "Unmapped subCache33 objc_msgSend$ stub offset=0x%{public}llx lrOffset=0x%{public}llx sel=0x%{public}llx msgSend=0x%{public}llx insns=0x%{public}08x/0x%{public}08x/0x%{public}08x/0x%{public}08x",
                (unsigned long long)stubOff, (unsigned long long)(state.regs[30] - gBase),
                (unsigned long long)sel, (unsigned long long)msgSend,
                stubInsns[0], stubInsns[1], stubInsns[2], stubInsns[3]);
        }
        if (gBase && state.pc == gBase + 0x5b4584ULL && state.regs[1] == 0) {
            // libxpc reply handler block called with NULL reply context (x1 == NULL).
            // Clear x20 before jumping to the epilogue at 0x5b46d0 (which tail-calls
            // _objc_release(x20)) so we never double-release the caller's dmsg!
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "libxpc 0x5b4584 NULL reply context recovered (x0=0x%{public}llx x2=0x%{public}llx)",
                (unsigned long long)state.regs[0], (unsigned long long)state.regs[2]);
            state.regs[20] = 0;
            state.pc = gBase + 0x5b46d0ULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        // ----------------------------------------------------------------------
        // Signal Fault Recovery Rules for ARM64e PAC / Tagged ISA
        // ----------------------------------------------------------------------
        // In PAC-stripped mode or on unhandled async callbacks, specific Darwin
        // framework epilogues / functions can fault on NULL object dereference
        // or unmapped side tables. Each pattern here recovers cleanly by jumping
        // to the documented function epilogue / return address.

        if (gBase && (state.pc == gBase + 0x41b35cULL || state.pc == gBase + 0x41b34cULL)) {
            // libobjc casal sideTable loop recovery -> jump to success path
            state.pc = gBase + 0x41b368ULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x41a7d8ULL && state.regs[0] == 0) {
            // libobjc class helper called with NULL class while holding runtimeLock
            // (e.g. Network.framework OS_nw_* class realization): jump to stack-balanced
            // NULL-return epilogue at 0x41a818 so runtimeLock is released cleanly.
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "libobjc NULL-class helper recovered pcOff=0x41a7d8 lrOff=0x%{public}llx",
                (unsigned long long)(state.regs[30] >= gBase ? state.regs[30] - gBase : state.regs[30]));
            state.pc = gBase + 0x41a818ULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x419aa8ULL && state.regs[27] == 0) {
            // Caller of 0x41a7c8 superclass walk loop (ldr x16, [x27, #8]!) when x27 == NULL:
            // exit the walk loop cleanly at 0x419aec so libobjc releases runtimeLock instead
            // of crashing a worker thread while holding it.
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "libobjc NULL-superclass walk recovered pcOff=0x419aa8");
            state.pc = gBase + 0x419aecULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x419b74ULL && state.regs[28] == 0) {
            // Second superclass walk loop in the same libobjc helper (ldr x16, [x28, #8]!)
            // when x28 == NULL: exit the walk loop cleanly at 0x419bbc so runtimeLock is released.
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "libobjc NULL-superclass walk recovered pcOff=0x419b74");
            state.pc = gBase + 0x419bbcULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && (state.pc == gBase + 0x405974ULL || state.pc == gBase + 0x4058dcULL || state.pc == gBase + 0x40527cULL || state.pc == gBase + 0x800083cULL || state.pc == gBase + 0x40f4a0ULL || state.pc == gBase + 0x40be18ULL)) {
            // libobjc tagged isa / msgSend / object_getClass invalid pointer recovery.
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "objc retain/release/msgSend/getClass invalid pointer recovered pc=0x%{public}llx lr=0x%{public}llx x0=0x%{public}llx x16=0x%{public}llx x17=0x%{public}llx address=0x%{public}llx",
                (unsigned long long)state.pc, (unsigned long long)state.regs[30],
                (unsigned long long)state.regs[0], (unsigned long long)state.regs[16],
                (unsigned long long)state.regs[17],
                (unsigned long long)(info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0));
            state.regs[0] = 0;
            state.pc = state.regs[30];
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.regs[30] == gBase + 0x78d37c0ULL) {
            // ImageIO RawCamera plugin function pointer recovery -> return NULL
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "ImageIO RawCamera plugin function pointer recovered pc=0x%{public}llx lr=0x%{public}llx",
                (unsigned long long)state.pc, (unsigned long long)state.regs[30]);
            state.regs[0] = 0;
            state.pc = state.regs[30];
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && info && reinterpret_cast<uintptr_t>(info->si_addr) == state.pc &&
            state.pc >= gBase && state.pc < guestEnd && (state.pc & 3) == 0) {
            const uint64_t retLr = hm_pac_strip_instruction(state.regs[30]);
            uint32_t insn = 0;
            const bool unmappedSubcache =
                hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(&insn), sizeof(insn)) != 0;
            const bool isFallthroughSamePage =
                state.pc > retLr && (state.pc - retLr) <= 0x1000ULL && insn != 0xd503237fU;
            if (!isFallthroughSamePage && retLr > 0x100000004ULL && (retLr & 3) == 0 && retLr != state.pc) {
                uint32_t callInsn = 0;
                const bool callerIsCall =
                    hm_guest_copy_in(activeGuest, retLr - 4, reinterpret_cast<uint8_t *>(&callInsn), sizeof(callInsn)) == 0 &&
                    (((callInsn & 0xfc000000U) == 0x94000000U) || // BL
                     ((callInsn & 0xfffffc1fU) == 0xd63f0000U) || // BLR
                     ((callInsn & 0xfffffc00U) == 0xd73f0800U));  // BLRAA/BLRAB
                if (callerIsCall && (unmappedSubcache || info->si_code == SEGV_ACCERR || insn == 0xd503237fU)) {
                    // Stripped unmapped or non-executable dyld subcache function (e.g.
                    // VideoToolbox hardware codec plugin registration, CoreMedia/AVFAudio
                    // optional subcache entrypoints): return 0 cleanly so frameworks fall back.
                    // Rate-limit logging per thread so repeated calls (e.g. dasd) don't flood hilog.
                    static thread_local volatile sig_atomic_t strippedSubcacheLogCount = 0;
                    if (strippedSubcacheLogCount++ < 8) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                            "Stripped dyld subcache function recovered pcOff=0x%{public}llx lrOff=0x%{public}llx unmapped=%{public}d insn=0x%{public}08x",
                            (unsigned long long)(state.pc - gBase),
                            (unsigned long long)(retLr >= gBase ? retLr - gBase : retLr),
                            int(unmappedSubcache), insn);
                    }
                    state.regs[0] = 0;
                    state.pc = retLr;
                    trapCount.fetch_add(1, std::memory_order_relaxed);
                    return;
                }
            }
        }
        if (gBase && state.pc == gBase + 0x1cb1eecULL && info &&
            reinterpret_cast<uintptr_t>(info->si_addr) < 0x1000 &&
            state.regs[0] < 0x1000) {
            // Swift FixedSizeBufferValueWitnesses::getEnumTagSinglePayload called with a
            // null/near-null OpaqueValue* (e.g. iOS 27 LinkSecurity.framework singleton
            // queried by WebKit::hasURLsRequiringEnhancedSecurityCheck when imagent's
            // EnhancedLinkSecurityStore is absent): return emptyCases (x1 -> Optional.none).
            const uint64_t retLr = hm_pac_strip_instruction(state.regs[30]);
            if (retLr >= gBase && retLr < guestEnd && (retLr & 3) == 0 && retLr != state.pc) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                    "Swift getEnumTagSinglePayload null value recovered x0=0x%{public}llx x1=0x%{public}llx lrOff=0x%{public}llx",
                    (unsigned long long)state.regs[0], (unsigned long long)state.regs[1],
                    (unsigned long long)(retLr - gBase));
                state.regs[0] = state.regs[1];
                state.pc = retLr;
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
        }
        if (gBase && state.pc == gBase + 0x1cc7d1cULL && info &&
            reinterpret_cast<uintptr_t>(info->si_addr) < 0x1000 &&
            state.regs[0] < 0x1000) {
            // Swift POD initializeWithCopy (40-byte store to [x0]) called with null/near-null
            // destination (e.g. LinkSecurity.framework dispatch_once singleton storage when
            // backing service is absent): skip store and return cleanly.
            const uint64_t retLr = hm_pac_strip_instruction(state.regs[30]);
            if (retLr >= gBase && retLr < guestEnd && (retLr & 3) == 0 && retLr != state.pc) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                    "Swift pod initializeWithCopy null dest recovered x0=0x%{public}llx x1=0x%{public}llx lrOff=0x%{public}llx",
                    (unsigned long long)state.regs[0], (unsigned long long)state.regs[1],
                    (unsigned long long)(retLr - gBase));
                state.pc = retLr;
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
        }
        if (gBase && state.pc == gBase + 0x3c8b4000ULL && info &&
            reinterpret_cast<uintptr_t>(info->si_addr) == state.pc) {
            // AudioToolbox.framework/AudioCodecs + 0x2000 falls through across a
            // stripped 16KB page boundary inside AudioCodecs registration; unwind
            // the current frame cleanly back to AudioToolboxCore (fp -> {prevFp, lr}).
            uint64_t framePair[2] {};
            const uint64_t fp = state.regs[29];
            if (fp >= state.sp && (fp - state.sp) <= 0x4000 &&
                hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(framePair), sizeof(framePair)) == 0) {
                const uint64_t prevFp = framePair[0];
                const uint64_t retPc = hm_pac_strip_instruction(framePair[1]);
                if (retPc >= gBase && retPc < guestEnd && (retPc & 3) == 0 && retPc != state.pc) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                        "AudioCodecs stripped page fallthrough unwound pcOff=0x3c8b4000 fpDelta=0x%{public}llx retOff=0x%{public}llx",
                        (unsigned long long)(fp - state.sp),
                        (unsigned long long)(retPc - gBase));
                    state.regs[29] = prevFp;
                    state.regs[30] = retPc;
                    state.sp = fp + 16;
                    state.regs[0] = 0;
                    state.pc = retPc;
                    trapCount.fetch_add(1, std::memory_order_relaxed);
                    return;
                }
            }
        }
        if (gBase && state.pc == gBase + 0x1ed0853cULL && state.regs[0] == 0) {
            // AudioToolboxCore + 0x1753c dereferences NULL AudioComponent singleton
            // returned from stripped subcache call at 0x1ed08538: unwind [sp..sp+0x30]
            // (x22,x21 at +0x00, x20,x19 at +0x10, x29,x30 at +0x20) and return 0.
            uint64_t saved[6] {};
            if (hm_guest_copy_in(activeGuest, state.sp, reinterpret_cast<uint8_t *>(saved), sizeof(saved)) == 0) {
                state.regs[22] = saved[0];
                state.regs[21] = saved[1];
                state.regs[20] = saved[2];
                state.regs[19] = saved[3];
                state.regs[29] = saved[4];
                state.regs[30] = saved[5];
                state.sp += 0x30;
                state.regs[0] = 0;
                state.pc = hm_pac_strip_instruction(saved[5]);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                    "AudioToolboxCore NULL singleton recovered pcOff=0x1ed0853c retOff=0x%{public}llx",
                    (unsigned long long)(state.pc >= gBase ? state.pc - gBase : state.pc));
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
        }
        if (gBase && (state.pc == gBase + 0x43ec808ULL || state.pc == gBase + 0x43ec814ULL)) {
            // QuartzCore render_layer nil/corrupt pointer dereference -> jump to function exit (returns 0)
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "QuartzCore render_layer nil dereference recovered, jumped to exit pc=0x%{public}llx",
                (unsigned long long)state.pc);
            state.pc = gBase + 0x43ec7c8ULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x2eb069c4ULL &&
            (state.regs[8] == 0 || state.regs[8] >= 0xfffffffffffffff0ULL)) {
            // libdispatch _dispatch_lane_serial_drain reads TSD[27] (DISPATCH_WLH_ANON = -4)
            // on a dynamic bsdthread_create pthread and executes `ldr x0, [x8, #48]; cbz x0, exit`.
            // Zero x0 and advance past the load so the worker exits cleanly instead of faulting.
            static std::atomic<int> wlhLogs {0};
            if (wlhLogs.fetch_add(1, std::memory_order_relaxed) < 3) {
                uint64_t fp = state.regs[29], f[6] {};
                for (int i = 0; i < 6 && fp >= 0x10000ULL && !(fp & 7); ++i) {
                    uint64_t pair[2] {};
                    if (hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(pair), sizeof(pair))) break;
                    f[i] = hm_pac_strip_instruction(pair[1]);
                    if (pair[0] <= fp) break;
                    fp = pair[0];
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                    "libdispatch WLH_ANON 0x2eb069c4 recovered lrOff=0x%{public}llx x20=0x%{public}llx f0=0x%{public}llx f1=0x%{public}llx f2=0x%{public}llx f3=0x%{public}llx",
                    (unsigned long long)(state.regs[30] - gBase), (unsigned long long)state.regs[20],
                    (unsigned long long)(f[0] - gBase), (unsigned long long)(f[1] - gBase),
                    (unsigned long long)(f[2] - gBase), (unsigned long long)(f[3] - gBase));
            }
            state.regs[0] = 0;
            state.pc += 4;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x2eaf8744ULL &&
            (state.regs[8] == 0 || state.regs[8] >= 0xfffffffffffffff0ULL)) {
            // libdispatch _dispatch_lane_serial_drain WLH priority check reads TSD[27]
            // (DISPATCH_WLH_ANON = -4) when draining a workloop queue on a root-queue worker.
            // Jump to 0x2eaf8758 (the exact branch target of `tbz w21, #0x14, 0x2eaf8758`)
            // so the serial drain continues cleanly.
            state.pc = gBase + 0x2eaf8758ULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (info && reinterpret_cast<uintptr_t>(info->si_addr) == state.pc) {
            char mapLine[256] = "none";
            if (int mfd = open("/proc/self/maps", O_RDONLY); mfd >= 0) {
                char buf[4096];
                size_t len = 0;
                ssize_t n = 0;
                bool found = false;
                while (!found && (n = read(mfd, buf + len, sizeof(buf) - 1 - len)) > 0) {
                    len += static_cast<size_t>(n);
                    buf[len] = '\0';
                    char *p = buf;
                    while (char *nl = strchr(p, '\n')) {
                        *nl = '\0';
                        unsigned long long lo = 0, hi = 0;
                        if (sscanf(p, "%llx-%llx", &lo, &hi) == 2 &&
                            state.pc >= lo && state.pc < hi) {
                            snprintf(mapLine, sizeof(mapLine), "%s", p);
                            found = true;
                            break;
                        }
                        p = nl + 1;
                    }
                    const size_t rem = len - static_cast<size_t>(p - buf);
                    if (!found && rem < sizeof(buf) - 1) {
                        memmove(buf, p, rem);
                        len = rem;
                    } else {
                        len = 0;
                    }
                }
                close(mfd);
            }
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSignal",
                "Unhandled instr-fetch SIGSEGV si_code=%{public}d pc=0x%{public}llx pcOff=0x%{public}llx map=%{public}s",
                info->si_code, (unsigned long long)state.pc,
                (unsigned long long)(gBase && state.pc >= gBase ? state.pc - gBase : 0),
                mapLine);
        }
    }
    if (number == SIGTRAP && context && activeGuest) {
        auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
        const auto gBase = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
        // QuartzCore HDRProcessor init abort guard (instruction-pattern verified,
        // no hardcoded offsets): if `initWithDevice:config:` returns nil on a
        // non-Apple GPU (no HDRProcessing Metal pipeline), QuartzCore logs
        // "CoreAnimation: Error initializing HDRProcessor." and calls abort() on a
        // dispatch_sync workqueue, permanently deadlocking backboardd's main thread.
        // Unwind cleanly through the caller's own epilogue returning nil (SDR fallback).
        if (gBase && activeGuest->span > 0x100) {
            uint64_t fp = state.regs[29];
            for (int depth = 0; depth < 4 && fp >= state.sp && (fp - state.sp) <= 0x10000 && !(fp & 7); ++depth) {
                uint64_t pair[2] {};
                if (hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(pair), sizeof(pair)) != 0) break;
                const uint64_t callerFp = pair[0];
                const uint64_t callerLr = pair[1] & 0x0000ffffffffffffULL;
                if (callerLr >= gBase + 0x68 && callerLr < gBase + activeGuest->span &&
                    callerFp >= fp && (callerFp - fp) <= 0x10000 && !(callerFp & 7)) {
                    uint32_t insns[5] {};
                    if (hm_guest_copy_in(activeGuest, callerLr - 0x68,
                            reinterpret_cast<uint8_t *>(insns), sizeof(insns)) == 0 &&
                        insns[0] == 0xb40000a0U && // cbz x0, +0x14
                        insns[1] == 0xa9427bfdU && // ldp x29, x30, [sp, #0x20]
                        insns[2] == 0xa9414ff4U && // ldp x20, x19, [sp, #0x10]
                        insns[3] == 0x9100c3ffU && // add sp, sp, #0x30
                        insns[4] == 0xd65f03c0U) { // ret
                        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                            "QuartzCore HDRProcessor abort recovered -> returning nil (SDR fallback) lr=0x%{public}llx",
                            static_cast<unsigned long long>(callerLr));
                        state.regs[0] = 0;
                        state.regs[29] = callerFp;
                        state.sp = callerFp - 0x20;
                        state.pc = callerLr - 0x64;
                        return;
                    }
                }
                if (callerFp <= fp) break;
                fp = callerFp;
            }
        }
        constexpr uint64_t fbsModeInitializerAssertOffset = 0x27ce290cULL;
        if (gBase && state.pc >= gBase &&
            state.pc - gBase == fbsModeInitializerAssertOffset && state.regs[19]) {
            uint8_t object[80] {};
            if (!hm_guest_copy_in(activeGuest, state.regs[19], object, sizeof(object))) {
                uint64_t width = 0, height = 0, preferredScale = 0;
                uint64_t scaleOverrideBits = 0, refreshRateBits = 0;
                uint64_t gamut = 0, hdr = 0, rotation = 0;
                std::memcpy(&width, object + 8, sizeof(width));
                std::memcpy(&height, object + 16, sizeof(height));
                std::memcpy(&preferredScale, object + 24, sizeof(preferredScale));
                std::memcpy(&scaleOverrideBits, object + 32, sizeof(scaleOverrideBits));
                std::memcpy(&refreshRateBits, object + 40, sizeof(refreshRateBits));
                std::memcpy(&gamut, object + 48, sizeof(gamut));
                std::memcpy(&hdr, object + 56, sizeof(hdr));
                std::memcpy(&rotation, object + 64, sizeof(rotation));
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "FBSModeSnapshot object=0x%{public}llx width=%{public}llu height=%{public}llu preferredScale=%{public}llu scaleOverrideBits=0x%{public}llx refreshRateBits=0x%{public}llx gamut=%{public}llu hdr=%{public}llu rotation=%{public}llu virtual=%{public}u",
                    (unsigned long long)state.regs[19], (unsigned long long)width,
                    (unsigned long long)height, (unsigned long long)preferredScale,
                    (unsigned long long)scaleOverrideBits, (unsigned long long)refreshRateBits,
                    (unsigned long long)gamut, (unsigned long long)hdr,
                    (unsigned long long)rotation, static_cast<unsigned>(object[72]));
            }
        }
        if (gBase && state.pc == gBase + 0x7f78a08ULL) {
            // Check for CA::Transaction::finish_frame() assert(s->_frame_depth)
            // triggered when an app spins a nested -[NSRunLoop runUntilDate:]
            // inside a touch handler (e.g. Filza Create ZIP / Paste).
            // Unwind cleanly through finish_frame's own epilogue so all
            // callee-saved registers are restored and the nested runloop continues.
            uint64_t fp = state.regs[29];
            uint64_t finishFp = 0;
            uint64_t finishCallSite = 0;
            for (int depth = 0; depth < 6 && fp >= state.sp && (fp - state.sp) <= 0x10000 && !(fp & 7); ++depth) {
                uint64_t pair[2] {};
                if (hm_guest_copy_in(activeGuest, fp, reinterpret_cast<uint8_t *>(pair), sizeof(pair)) != 0) break;
                const uint64_t retPc = hm_pac_strip_instruction(pair[1]);
                if (retPc == gBase + 0x440d064ULL) {
                    finishFp = pair[0];
                    finishCallSite = retPc;
                    break;
                }
                if (pair[0] <= fp) break;
                fp = pair[0];
            }
            if (finishFp && finishCallSite) {
                // Scan backwards from the cold __assert_rtn call for the normal
                // ret/retab and preceding ldp epilogue inside finish_frame.
                uint64_t retPcInsn = 0;
                for (uint64_t scan = finishCallSite - 4; scan + 128 >= finishCallSite; scan -= 4) {
                    uint32_t w = 0;
                    if (hm_guest_copy_in(activeGuest, scan, reinterpret_cast<uint8_t *>(&w), 4) != 0) break;
                    if (w == 0xd65f03c0U || w == 0xd65f0fffU) {
                        retPcInsn = scan;
                        break;
                    }
                }
                if (retPcInsn) {
                    uint64_t epiStart = retPcInsn;
                    int64_t fpOffset = -1;
                    for (uint64_t scan = retPcInsn - 4; scan + 48 >= retPcInsn; scan -= 4) {
                        uint32_t w = 0;
                        if (hm_guest_copy_in(activeGuest, scan, reinterpret_cast<uint8_t *>(&w), 4) != 0) break;
                        const bool isLdpSpSigned = (w & 0xffc003e0U) == 0xa94003e0U; // ldp Xt1, Xt2, [sp, #imm]
                        const bool isLdpSpPost = (w & 0xffc003e0U) == 0xa8c003e0U;   // ldp Xt1, Xt2, [sp], #imm
                        const bool isAddSp = (w & 0xffc003ffU) == 0x910003ffU;       // add sp, sp, #imm
                        if (!isLdpSpSigned && !isLdpSpPost && !isAddSp) break;
                        epiStart = scan;
                        if ((isLdpSpSigned || isLdpSpPost) && (w & 0x1fU) == 29 && ((w >> 10) & 0x1fU) == 30) {
                            const int32_t imm7 = static_cast<int32_t>((w >> 15) & 0x7fU);
                            const int32_t signedImm7 = (imm7 & 0x40) ? (imm7 | ~0x7f) : imm7;
                            fpOffset = isLdpSpSigned ? static_cast<int64_t>(signedImm7) * 8 : 0;
                        }
                    }
                    if (fpOffset >= 0) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                            "CA::Transaction::finish_frame assert unwound epiOff=0x%{public}llx fpOff=%{public}lld",
                            (unsigned long long)(epiStart - gBase), (long long)fpOffset);
                        state.regs[29] = finishFp;
                        state.sp = finishFp - static_cast<uint64_t>(fpOffset);
                        state.pc = epiStart;
                        trapCount.fetch_add(1, std::memory_order_relaxed);
                        return;
                    }
                }
            }
            if (hm_pac_strip_instruction(state.regs[30]) != state.pc) {
                // A self-return cannot recover: leave the fault to normal reporting.
                // Preserve the legacy return only when it actually leaves abort.
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                    "abort() bypassed pc=0x%{public}llx lr=0x%{public}llx",
                    (unsigned long long)state.pc, (unsigned long long)state.regs[30]);
                state.pc = state.regs[30];
                trapCount.fetch_add(1, std::memory_order_relaxed);
                return;
            }
        }
        if (gBase && (state.pc == gBase + 0x1a251610ULL || state.pc == gBase + 0x1a24c6ccULL)) {
            // Restore bypassed NOP at CTFontDescriptorCreateForUIType or CTFontCreateWithFontDescriptor
            state.pc += 4;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
        if (gBase && state.pc == gBase + 0x2eb286f8ULL &&
            hm_pac_strip_instruction(state.regs[30]) == gBase + 0x2eaf9e58ULL &&
            state.regs[0] == 0x1ffe1000000000ULL) {
            // libdispatch _dispatch_workloop_dispose sees DISPATCH_QUEUE_DIRTY (1<<36)
            // still set on an idle workloop being disposed (e.g. nw_connection teardown).
            // Stack has already been restored by the cold trap helper; jump to normal dispose tail.
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSignal",
                "libdispatch workloop dispose DIRTY state recovered state=0x%{public}llx",
                (unsigned long long)state.regs[0]);
            state.pc = gBase + 0x2eaf9e2cULL;
            trapCount.fetch_add(1, std::memory_order_relaxed);
            return;
        }
    }
#endif
    if (DispatchDarwinTrap(number, context)) return;
    if (activeProbe) {
        if (inspectingUiSnapshot) {
            uiSnapshot.signal = number;
            uiSnapshot.faultAddress = info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0;
#if defined(__aarch64__)
            if (context) {
                const auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
                uint32_t insn = 0;
                if (activeGuest) hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(&insn), sizeof(insn));
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "ProbeSignal: signo=%{public}d, pc=0x%{public}llx, lr=0x%{public}llx, insn=0x%{public}08x, x16=%{public}lld a1=0x%{public}llx a2=0x%{public}llx a3=0x%{public}llx a4=0x%{public}llx a5=0x%{public}llx a6=0x%{public}llx a7=0x%{public}llx",
                    number, (unsigned long long)state.pc, (unsigned long long)state.regs[30],
                    insn, (long long)state.regs[16],
                    (unsigned long long)state.regs[1], (unsigned long long)state.regs[2],
                    (unsigned long long)state.regs[3], (unsigned long long)state.regs[4],
                    (unsigned long long)state.regs[5], (unsigned long long)state.regs[6],
                    (unsigned long long)state.regs[7]);
                uiSnapshot.faultPc = state.pc;
                uiSnapshot.faultLr = state.regs[30];
                std::copy(std::begin(state.regs), std::end(state.regs), uiSnapshot.faultRegisters);
                if (state.regs[29] >= sizeof(uiSnapshot.faultFrameBytes)) {
                    uiSnapshot.capturedFrameBytes = !hm_guest_copy_in(activeGuest,
                        state.regs[29] - sizeof(uiSnapshot.faultFrameBytes),
                        uiSnapshot.faultFrameBytes, sizeof(uiSnapshot.faultFrameBytes));
                }
                if (uiSnapshot.capturedFrameBytes) {
                    static constexpr char hex[] = "0123456789abcdef";
                    char encoded[sizeof(uiSnapshot.faultFrameBytes) * 2 + 1] {};
                    for (size_t i = 0; i < sizeof(uiSnapshot.faultFrameBytes); ++i) {
                        encoded[i * 2] = hex[uiSnapshot.faultFrameBytes[i] >> 4];
                        encoded[i * 2 + 1] = hex[uiSnapshot.faultFrameBytes[i] & 15];
                    }
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                        "Scene fault context: x24=0x%{public}llx x25=0x%{public}llx fp=0x%{public}llx frameBeforeFP=%{public}s",
                        (unsigned long long)state.regs[24], (unsigned long long)state.regs[25],
                        (unsigned long long)state.regs[29], encoded);
                }
                if (static_cast<int32_t>(state.regs[16]) == 521 && activeGuest) {
                    for (size_t i = 0; i + 1 < sizeof(uiSnapshot.abortReason); ++i) {
                        char byte = 0;
                        if (hm_guest_copy_in(activeGuest, state.regs[4] + i,
                                reinterpret_cast<uint8_t *>(&byte), 1) || !byte) break;
                        uiSnapshot.abortReason[i] = byte >= 32 && byte < 127 ? byte : '?';
                    }
                }
                for (size_t i = 0; i < 8; ++i) uiSnapshot.faultArguments[i] = state.regs[i];
                // Preserve the actual failing dispatch, before another recovered
                // scene fault replaces this snapshot. Never dereference guest
                // selectors or frame pointers directly from the signal handler.
                char faultSelector[160] {};
                for (size_t i = 0; activeGuest && i + 1 < sizeof(faultSelector); ++i) {
                    uint8_t byte = 0;
                    if (hm_guest_copy_in(activeGuest, hm_pac_strip_data(state.regs[1]) + i,
                            &byte, 1) || !byte) break;
                    faultSelector[i] = byte >= 32 && byte < 127 ? static_cast<char>(byte) : '?';
                }
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                    "Scene dispatch fault: stage=%{public}u address=0x%{public}llx x0=0x%{public}llx x1=0x%{public}llx x2=0x%{public}llx x3=0x%{public}llx x9=0x%{public}llx selector=%{public}s",
                    uiSnapshot.stage, (unsigned long long)uiSnapshot.faultAddress,
                    (unsigned long long)state.regs[0], (unsigned long long)state.regs[1],
                    (unsigned long long)state.regs[2], (unsigned long long)state.regs[3],
                    (unsigned long long)state.regs[9], faultSelector);
                for (unsigned reg : {0U, 2U}) {
                    uint64_t words[6] {};
                    const bool read = activeGuest && !hm_guest_copy_in(activeGuest,
                        hm_pac_strip_data(state.regs[reg]), reinterpret_cast<uint8_t *>(words), sizeof(words));
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                        "Scene dispatch object x%{public}u read=%{public}d words=%{public}llx,%{public}llx,%{public}llx,%{public}llx,%{public}llx,%{public}llx",
                        reg, read ? 1 : 0, (unsigned long long)words[0], (unsigned long long)words[1],
                        (unsigned long long)words[2], (unsigned long long)words[3],
                        (unsigned long long)words[4], (unsigned long long)words[5]);
                }
                uiSnapshot.faultFrameCount = 0;
                uint64_t frame = state.regs[29];
                while (uiSnapshot.faultFrameCount < std::size(uiSnapshot.faultFrames)) {
                    uint64_t record[2];
                    if ((frame & 15) || !activeGuest || hm_guest_copy_in(activeGuest, frame,
                            reinterpret_cast<uint8_t *>(record), sizeof(record))) break;
                    const auto next = hm_pac_strip_data(record[0]);
                    uiSnapshot.faultFrames[uiSnapshot.faultFrameCount++] =
                        hm_pac_strip_instruction(record[1]);
                    if (next <= frame) break;
                    frame = next;
                }
                for (size_t i = 0; i < uiSnapshot.faultFrameCount; ++i) {
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                        "Scene dispatch frame %{public}u pc=0x%{public}llx",
                        static_cast<unsigned>(i), (unsigned long long)uiSnapshot.faultFrames[i]);
                }
            }
#endif
#if defined(__aarch64__)
            GuestWaitLeave();
#endif
            siglongjmp(*activeProbe, 1);
        }
        caughtSignal = number;
#if defined(__aarch64__)
        if (context) {
            const auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
            dispatchFaultCall = dispatchingCall;
            for (size_t i = 0; i < 8; ++i) dispatchFaultArguments[i] = dispatchingArguments[i];
            std::memset(dispatchFaultPath, 0, sizeof(dispatchFaultPath));
            if (dispatchFaultCall && activeGuest && dispatchingArguments[0]) {
                for (size_t i = 0; i + 1 < sizeof(dispatchFaultPath); ++i) {
                    char byte = 0;
                    if (hm_guest_copy_in(activeGuest, dispatchingArguments[0] + i,
                        reinterpret_cast<uint8_t *>(&byte), 1) || !byte) break;
                    dispatchFaultPath[i] = byte >= 32 && byte < 127 ? byte : '?';
                }
            }
            faultPc = state.pc;
            faultLr = state.regs[30];
            faultSp = state.sp;
            capturedFaultStack = activeGuest && !hm_guest_copy_in(activeGuest, faultSp,
                faultStackBytes, sizeof(faultStackBytes));
            capturedFaultPc = activeGuest && !hm_guest_copy_in(activeGuest, faultPc,
                faultPcBytes, sizeof(faultPcBytes));
            lastSyscall = static_cast<int64_t>(state.regs[16]);
            for (size_t i = 0; i < 8; ++i) faultArguments[i] = state.regs[i];
            for (size_t i = 0; i < std::size(faultRegisters); ++i) faultRegisters[i] = state.regs[19 + i];
            for (size_t i = 0; i < 11; ++i) faultVolatile[i] = state.regs[8 + i];
            capturedX17 = activeGuest && !hm_guest_copy_in(activeGuest, state.regs[17],
                faultX17Bytes, sizeof(faultX17Bytes));
            faultFrameCount = 0;
            std::memset(faultString, 0, sizeof(faultString));
            std::memset(faultFormat, 0, sizeof(faultFormat));
            if (activeGuest) {
                for (size_t i = 0; i + 1 < sizeof(faultString); ++i) {
                    char byte = 0;
                    if (hm_guest_copy_in(activeGuest, state.regs[20] + i,
                        reinterpret_cast<uint8_t *>(&byte), 1)) break;
                    if (!byte) break;
                    faultString[i] = byte >= 32 && byte < 127 ? byte : '?';
                }
                for (size_t i = 0; i + 1 < sizeof(faultFormat); ++i) {
                    char byte = 0;
                    if (hm_guest_copy_in(activeGuest, state.regs[2] + i,
                        reinterpret_cast<uint8_t *>(&byte), 1)) break;
                    if (!byte) break;
                    faultFormat[i] = byte >= 32 && byte < 127 ? byte : '?';
                }
                auto walkFrames = [&](uint64_t startFrame, bool markApp) {
                    uint64_t frame = startFrame;
                    for (size_t i = 0; i < sizeof(faultFrames) / sizeof(faultFrames[0]); ++i) {
                        uint64_t record[2];
                        if (frame & 15 || hm_guest_copy_in(activeGuest, frame,
                            reinterpret_cast<uint8_t *>(record), sizeof(record))) break;
                        constexpr uint64_t pointerMask = 0x0000ffffffffffffULL;
                        const uint64_t returnAddress = record[1] & pointerMask;
                        const uint64_t nextFrame = record[0] & pointerMask;
                        if (!returnAddress) break;
                        if (markApp) MarkAppCodeExecuted(returnAddress);
                        faultFrames[faultFrameCount++] = returnAddress;
                        if (nextFrame <= frame) break;
                        frame = nextFrame;
                    }
                };
                walkFrames(state.regs[29], true);
                if (faultFrameCount == 0 && (state.sp & 15) == 0) {
                    // When x29 is clobbered / non-stack (e.g. pc==lr heap jump),
                    // walk the live frame chain rooted at sp so bt= is populated.
                    walkFrames(state.sp, false);
                }
            }
            if (activeGuest && unsupportedDarwinCall) {
                if (static_cast<int32_t>(lastSyscall) == -47) {
                    const auto size = state.regs[2] >> 32;
                    if (size >= 24 && size <= sizeof(machRequest) &&
                        !hm_guest_copy_in(activeGuest, state.regs[0], machRequest, size))
                        machRequestSize = size;
                }
                if (static_cast<int32_t>(lastSyscall) == -24)
                    capturedPortOptions = !hm_guest_copy_in(activeGuest, state.regs[1],
                        reinterpret_cast<uint8_t *>(portOptions), sizeof(portOptions));
                uint64_t path = static_cast<int32_t>(lastSyscall) == 5 ? state.regs[0] : 0;
                if (static_cast<int32_t>(lastSyscall) == 463) path = state.regs[1];
                if (static_cast<int32_t>(lastSyscall) == 521) path = state.regs[4];
                size_t limit = sizeof(requestedPath) - 1;
                uint32_t mib[2] {};
                if (static_cast<int32_t>(lastSyscall) == 202 && state.regs[1] == 2 &&
                    !hm_guest_copy_in(activeGuest, state.regs[0], reinterpret_cast<uint8_t *>(mib), sizeof(mib)) &&
                    mib[0] == 0 && mib[1] == 3) {
                    path = state.regs[4];
                    if (state.regs[5] < limit) limit = state.regs[5];
                }
                for (size_t i = 0; path && i < limit; ++i) {
                    if (hm_guest_copy_in(activeGuest, path + i,
                        reinterpret_cast<uint8_t *>(requestedPath + i), 1)) {
                        requestedPath[0] = 0; break;
                    }
                    if (!requestedPath[i]) break;
                }
            }
        }
        faultAddress = info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0;
        GuestWaitLeave();
#endif
        siglongjmp(*activeProbe, 1);
    }
    static thread_local bool inForwarding = false;
    if (inForwarding) return;
    inForwarding = true;
    for (size_t i = 0; i < signalCount; ++i) {
        if (signals[i] != number) continue;
        const auto *snapshot = PreviousGuestSignalAction(number);
        if (!snapshot) _exit(128 + number);
        const auto &previous = *snapshot;
#if defined(__aarch64__)
        if (context) {
            const auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
            uint32_t insn = 0;
            if (activeGuest) hm_guest_copy_in(activeGuest, state.pc, reinterpret_cast<uint8_t *>(&insn), sizeof(insn));
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "ProbeSignal forwarding to previous: signo=%{public}d pc=0x%{public}llx lr=0x%{public}llx insn=0x%{public}08x activeProbe=%{public}p",
                number, (unsigned long long)state.pc, (unsigned long long)state.regs[30],
                insn, activeProbe);
            // Persist an async-signal-safe snapshot into crash-logs/ so log exports
            // still capture exact PC, instruction word, and si_addr after hilog rollover.
            const uint64_t gBase = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
            const uint64_t siAddr = info ? reinterpret_cast<uintptr_t>(info->si_addr) : 0;
            const int siCode = info ? info->si_code : 0;
            if (!insn && state.pc >= 0x1000 && (state.pc & 3ULL) == 0 && siAddr != state.pc) {
                std::memcpy(&insn, reinterpret_cast<const void *>(state.pc), sizeof(insn));
            }
            char buf[2048];
            size_t len = 0;
            auto appendStr = [&](const char *s) {
                if (!s) return;
                while (*s && len + 1 < sizeof(buf)) buf[len++] = *s++;
            };
            auto appendBaseName = [&](const char *path) {
                if (!path || !*path) { appendStr("?"); return; }
                const char *base = path;
                for (const char *p = path; *p; ++p) {
                    if (*p == '/') base = p + 1;
                }
                appendStr(*base ? base : path);
            };
            auto appendHex = [&](uint64_t v, int minDigits) {
                static constexpr char hex[] = "0123456789abcdef";
                char tmp[16];
                int n = 0;
                do {
                    tmp[n++] = hex[v & 0xf];
                    v >>= 4;
                } while (v || n < minDigits);
                while (n > 0 && len + 1 < sizeof(buf)) buf[len++] = tmp[--n];
            };
            auto appendDec = [&](int64_t v) {
                if (v < 0) {
                    if (len + 1 < sizeof(buf)) buf[len++] = '-';
                    v = -v;
                }
                char tmp[24];
                int n = 0;
                do {
                    tmp[n++] = static_cast<char>('0' + (v % 10));
                    v /= 10;
                } while (v);
                while (n > 0 && len + 1 < sizeof(buf)) buf[len++] = tmp[--n];
            };
            appendStr("signo="); appendDec(number);
            appendStr(" si_code="); appendDec(siCode);
            appendStr(" pid="); appendDec(static_cast<int64_t>(getpid()));
#if defined(__linux__) && defined(SYS_gettid)
            appendStr(" tid="); appendDec(static_cast<int64_t>(syscall(SYS_gettid)));
#endif
            appendStr("\npc=0x"); appendHex(state.pc, 1);
            appendStr(" pcOff=0x"); appendHex((gBase && state.pc >= gBase) ? (state.pc - gBase) : 0, 1);
            appendStr(" insn=0x"); appendHex(insn, 8);
            appendStr("\nlr=0x"); appendHex(state.regs[30], 1);
            appendStr(" lrOff=0x"); appendHex((gBase && state.regs[30] >= gBase) ? (state.regs[30] - gBase) : 0, 1);
            appendStr("\nsp=0x"); appendHex(state.sp, 1);
            appendStr(" fp=0x"); appendHex(state.regs[29], 1);
            appendStr(" si_addr=0x"); appendHex(siAddr, 1);
            appendStr(" gBase=0x"); appendHex(gBase, 1);
            appendStr("\nx0..x7=");
            for (int r = 0; r < 8; ++r) {
                if (r) appendStr(" ");
                appendStr("0x"); appendHex(state.regs[r], 1);
            }
            appendStr("\n");
            mkdir("/data/storage/el2/base/files/crash-logs", 0755);
            const int crashFd = open("/data/storage/el2/base/files/crash-logs/native-signal-last.txt",
                O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
            if (crashFd >= 0) {
                // Flush core async-signal-safe registers first before dladdr/FP walk.
                (void)write(crashFd, buf, len);
                len = 0;
                auto appendAddrInfo = [&](const char *label, uint64_t rawAddr) {
                    const uint64_t addr = rawAddr & 0x0000FFFFFFFFFFFFULL;
                    Dl_info dl {};
                    const bool ok = addr >= 0x1000 && dladdr(reinterpret_cast<const void *>(addr), &dl) && dl.dli_fbase;
                    appendStr(label);
                    appendStr("=");
                    if (ok) {
                        appendBaseName(dl.dli_fname);
                        appendStr("+0x");
                        appendHex(addr - reinterpret_cast<uintptr_t>(dl.dli_fbase), 1);
                        if (dl.dli_sname && *dl.dli_sname) {
                            appendStr(" (");
                            appendStr(dl.dli_sname);
                            if (dl.dli_saddr) {
                                appendStr("+0x");
                                appendHex(addr - reinterpret_cast<uintptr_t>(dl.dli_saddr), 1);
                            }
                            appendStr(")");
                        }
                    } else {
                        appendStr("0x");
                        appendHex(addr, 1);
                    }
                    appendStr("\n");
                };
                appendAddrInfo("pcMod", state.pc);
                appendAddrInfo("lrMod", state.regs[30]);
                const uint64_t sp = state.sp;
                uint64_t fp = state.regs[29];
                for (int frame = 0; frame < 8 && fp > sp && fp < sp + (1ULL << 20) && (fp & 7ULL) == 0; ++frame) {
                    uint64_t saved[2] {};
                    std::memcpy(saved, reinterpret_cast<const void *>(fp), sizeof(saved));
                    if (!saved[1]) break;
                    char fLabel[4] = { 'f', static_cast<char>('0' + frame), '\0', '\0' };
                    appendAddrInfo(fLabel, saved[1]);
                    if (saved[0] <= fp) break;
                    fp = saved[0];
                }
                if (len > 0) (void)write(crashFd, buf, len);
                close(crashFd);
            }
        }
#endif
        if (previous.sa_handler == SIG_IGN) { inForwarding = false; return; }
        if (previous.sa_handler == SIG_DFL) {
            sigaction(number, &previous, nullptr);
            raise(number);
        } else if (previous.sa_flags & SA_SIGINFO) {
            previous.sa_sigaction(number, info, context);
        } else {
            previous.sa_handler(number);
        }
        inForwarding = false;
        return;
    }
    inForwarding = false;
}

// ---------------------------------------------------------------------------
// PC sampler: a logging-only SIGUSR2 handler driven by a CPU-burn watchdog.
// Unlike ProbeSignal this never mutates registers, never longjmps, and never
// routes to previous handlers; it only records where the sampled thread is
// executing so a pure-compute spin loop (no traps, no syscalls) can be named.
// ---------------------------------------------------------------------------
static void SampleSignalHandler(int, siginfo_t *, void *context)
{
#if defined(__aarch64__)
    if (!context) return;
    auto &state = static_cast<ucontext_t *>(context)->uc_mcontext;
    const uint64_t pc = state.pc;
    const uint64_t lr = state.regs[30];
    const uint64_t base = guestBegin ? guestBegin : CurrentSession().g_guestBegin;
    // Cache offsets are well below 8 GiB into the mapping; anything above
    // that is host code and is logged as an offset into the runtime module.
    const bool guestPc = base && pc >= base && pc - base < (1ULL << 33);
    if (guestPc) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "SamplePC offset=0x%{public}llx lrOffset=0x%{public}llx sp=0x%{public}llx",
            (unsigned long long)(pc - base), (unsigned long long)(lr - base),
            (unsigned long long)state.sp);
    } else {
        static uintptr_t moduleBase = 0;
        if (!moduleBase) {
            Dl_info info {};
            if (dladdr(reinterpret_cast<void *>(&InstallSampleSignalHandler), &info) && info.dli_fbase)
                moduleBase = reinterpret_cast<uintptr_t>(info.dli_fbase);
        }
        if (moduleBase && pc >= moduleBase) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "SamplePC hostOffset=0x%{public}llx pc=0x%{public}llx lr=0x%{public}llx sp=0x%{public}llx",
                (unsigned long long)(pc - moduleBase), (unsigned long long)pc,
                (unsigned long long)lr, (unsigned long long)state.sp);
        } else {
            // The PC belongs to another loaded module (e.g. the relinked
            // Apple cache ELF). dladdr names it and gives its base so the
            // sample becomes a stable file offset.
            Dl_info pcInfo {};
            const bool named = dladdr(reinterpret_cast<const void *>(pc), &pcInfo);
            // The lr is PAC-signed; the low 48 bits carry the caller address.
            const uint64_t lrStripped = lr & 0x0000FFFFFFFFFFFFULL;
            Dl_info lrInfo {};
            const bool lrNamed = dladdr(reinterpret_cast<const void *>(lrStripped), &lrInfo);
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
                "SamplePC host pc=0x%{public}llx lr=0x%{public}llx gBase=0x%{public}llx module=%{public}s pcOffset=0x%{public}llx lrStripped=0x%{public}llx lrModule=%{public}s lrOffset=0x%{public}llx",
                (unsigned long long)pc, (unsigned long long)lr,
                (unsigned long long)base,
                named && pcInfo.dli_fname ? pcInfo.dli_fname : "?",
                (unsigned long long)(named ? pc - reinterpret_cast<uintptr_t>(pcInfo.dli_fbase) : 0),
                (unsigned long long)lrStripped,
                lrNamed && lrInfo.dli_fname ? lrInfo.dli_fname : "?",
                (unsigned long long)(lrNamed ? lrStripped - reinterpret_cast<uintptr_t>(lrInfo.dli_fbase) : 0));
        }
    }
    // Walk the frame-pointer chain (up to 8 frames, bounded to the stack
    // region above sp) so the whole loop is visible, not just its inner
    // site. The storm burns inside guest cache code (objc/swiftCore TLS
    // hooks), so this must run for guest PCs too, not only host PCs.
    // Frames above sp are mapped stack; memcpy there is safe.
    const uint64_t gBase = base; // guest cache base for offset decoding
    // The instruction at the hot site names the loop kind: our syscall
    // hook is 0xd42909a0 (brk #0x484d), TLS hooks are 0xd42940xx.
    const auto readInsn = [](uint64_t address) -> uint32_t {
        // Only safe for the executing pc (guaranteed mapped); reading a
        // stale lr could fault inside the handler.
        uint32_t word = 0;
        std::memcpy(&word, reinterpret_cast<const void *>(address), sizeof(word));
        return word;
    };
    const uint32_t pcInsn = readInsn(pc);
    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
        "SampleInsn pcInsn=0x%{public}08x", pcInsn);
    const uint64_t sp = state.sp;
    uint64_t fp = state.regs[29];
    for (int frame = 0; frame < 8 && fp > sp && fp < sp + (1ULL << 20); ++frame) {
        uint64_t saved[2] {};
        std::memcpy(saved, reinterpret_cast<const void *>(fp), sizeof(saved));
        const uint64_t returnPc = saved[1];
        if (!returnPc) break;
        const uint64_t stripped = returnPc & 0x0000FFFFFFFFFFFFULL;
        Dl_info frameInfo {};
        const bool frameNamed = dladdr(reinterpret_cast<const void *>(stripped), &frameInfo);
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSignal",
            "SampleFrame %d raw=0x%{public}llx pc=0x%{public}llx pcOffset=0x%{public}llx gOffset=0x%{public}llx frameModule=%{public}s",
            frame + 1, (unsigned long long)returnPc, (unsigned long long)stripped,
            (unsigned long long)(frameNamed ? stripped - reinterpret_cast<uintptr_t>(frameInfo.dli_fbase) : 0),
            (unsigned long long)(gBase && stripped >= gBase ? stripped - gBase : 0),
            frameNamed && frameInfo.dli_fname ? frameInfo.dli_fname : "?");
        if (saved[0] <= fp) break;
        fp = saved[0];
    }
#endif
}

void InstallSampleSignalHandler()
{
    struct sigaction action {};
    action.sa_sigaction = SampleSignalHandler;
    // SA_RESTART so an in-flight host syscall interrupted by the sample
    // resumes transparently; the guest spin is user-space compute anyway.
    action.sa_flags = SA_SIGINFO | SA_RESTART;
    sigemptyset(&action.sa_mask);
    sigaction(SIGUSR2, &action, nullptr);
}

} // namespace hm::probe
