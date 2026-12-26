#pragma once
#include "data_pager.h"
#include <cstdint>
#include <cstring>

// Pure, host-testable Shared-TEXT helper functions shared between runtime
// (cache_image.cpp, signal.cpp) and standalone C++ unit tests.

// Computes the nominal PrivateData virtual-address window `[outStart, outStart + outSpan)`
// from the actual mapped cache `base` (never a potentially-uninitialized `image.base`).
inline bool hm_compute_shared_text_private_nominal_window(
    const uint8_t *base,
    const HmSharedTextLayout &layout,
    uint64_t &outStart,
    uint64_t &outSpan) {
    outStart = 0;
    outSpan = 0;
    if (!base || !layout.enabled || layout.privateDataRanges.empty()) {
        return false;
    }
    const uint64_t baseAddr = reinterpret_cast<uintptr_t>(base);
    const uint64_t minOff = layout.privateDataRanges.front().start;
    const uint64_t maxOff = layout.privateDataRanges.back().end;
    if (maxOff <= minOff) {
        return false;
    }
    outStart = baseAddr + minOff;
    outSpan = maxOff - minOff;
    return true;
}

// Guards Shared-TEXT libobjc `headerForClass -> getsegmentdata(mh, "__DATA", &sz)`:
// when `mh` (x21) points at non-Mach-O bytes inside the shared cache, `getsegmentdata`
// faults at `ldr w8, [x25]; cmp w8, #25` (with `cbz w23, epilogue` at `pc - 0x20`).
// Returns true and sets `outEpiloguePc` to `getsegmentdata`'s `return NULL;` epilogue
// if and only if the instruction signature matches and `mh` does not start with
// `MH_MAGIC_64` (0xfeedfacf).
inline bool hm_check_getsegmentdata_invalid_header(
    uint64_t pc,
    uint64_t cBase,
    uint64_t cSpan,
    uint64_t mh,
    uint64_t &outEpiloguePc) {
    outEpiloguePc = 0;
    if ((pc & 3ULL) != 0 || cSpan < 0x28 || pc < cBase + 0x20 || pc + 8 > cBase + cSpan) {
        return false;
    }
    uint32_t insn0 = 0, insn1 = 0, cbz23 = 0;
    std::memcpy(&insn0, reinterpret_cast<const void *>(pc), 4);
    std::memcpy(&insn1, reinterpret_cast<const void *>(pc + 4), 4);
    std::memcpy(&cbz23, reinterpret_cast<const void *>(pc - 0x20), 4);
    if (insn0 != 0xb9400328U || insn1 != 0x7100651fU || (cbz23 & 0xff00001fU) != 0x34000017U) {
        return false;
    }
    if (mh < cBase || mh + 4 > cBase + cSpan) {
        return false;
    }
    uint32_t magic = 0;
    std::memcpy(&magic, reinterpret_cast<const void *>(mh), 4);
    if (magic == 0xfeedfacfU) {
        return false;
    }
    const int32_t imm19 = (static_cast<int32_t>((cbz23 >> 5) & 0x7ffffU) << 13) >> 13;
    const int64_t target = static_cast<int64_t>(pc - 0x20) + static_cast<int64_t>(imm19) * 4LL;
    if (target < 0) {
        return false;
    }
    outEpiloguePc = static_cast<uint64_t>(target);
    return true;
}

// Safely promotes nominal base register(s) ONLY for verified libobjc `_read_images`
// classlist/selrefs indexed loops:
//   1. `add x21, x22, x27, uxtx #3; ldr x23, [x21]` (promotes `x21` and `x22`)
//   2. `ldr x27, [x26, x24, lsl #3]` (`0xf8787b5b`, promotes `x26` when same-delta)
//   3. `ldr x28, [x27, x21, lsl #3]` (`0xf8757b7c`, promotes `x27` when same-delta)
// Each loop uses an integer element index (never pointer-end comparison), and the
// base register is promoted only when the nominal base translates with the exact
// same `(compact - nominal)` delta as the faulting element address.
template <typename TranslateFn>
inline bool hm_try_promote_libobjc_classlist_loop(
    uint64_t pc,
    uint64_t cBase,
    uint64_t cSpan,
    uint32_t insn,
    uint32_t rn,
    uint32_t rt,
    uint64_t faultAddr,
    uint64_t compactAddr,
    uint64_t regs[31],
    TranslateFn &&translate,
    bool *outPromotedBase = nullptr) {
    if (outPromotedBase) *outPromotedBase = false;
    const bool pcInCache = cSpan >= 8 && pc >= cBase + 4 && pc < cBase + cSpan;
    if (!pcInCache) {
        return false;
    }
    if ((insn == 0xf8787b5bU && rn == 26U && rt == 27U) ||
        (insn == 0xf8757b7cU && rn == 27U && rt == 28U)) {
        const uint64_t baseVal = regs[rn];
        uint64_t compactBase = 0;
        if (translate(baseVal, compactBase) &&
            (compactAddr - compactBase) == (faultAddr - baseVal)) {
            regs[rn] = compactBase;
            if (outPromotedBase) *outPromotedBase = true;
            return true;
        }
        return false;
    }
    // Hot libobjc objc_msgSend / objc_retain / objc_release entrypoints
    // (`ldr x16, [x0]`, 0xf9400010): x0 is the receiver `self` (static Class or
    // NSConstantString). Promoting x0 from nominal to compact lets the callee's
    // ivar reads run natively without re-trapping (never touch x16/x15).
    if (insn == 0xf9400010U && rn == 0U && rt == 16U && regs[0] == faultAddr) {
        regs[0] = compactAddr;
        if (outPromotedBase) *outPromotedBase = true;
        return true;
    }
    // Hot libobjc `[x8]` read-modify-write loop (`ldr x9, [x8]` followed shortly
    // by `str x9, [x8]`): promote x8 to compact so the store & subsequent accesses
    // in the same iteration run natively without 3 redundant SIGSEGVs.
    if (insn == 0xf9400109U && rn == 8U && rt == 9U && regs[8] == faultAddr &&
        pc + 16 <= cBase + cSpan) {
        uint32_t look1 = 0, look2 = 0, look3 = 0;
        std::memcpy(&look1, reinterpret_cast<const void *>(pc + 4), 4);
        std::memcpy(&look2, reinterpret_cast<const void *>(pc + 8), 4);
        std::memcpy(&look3, reinterpret_cast<const void *>(pc + 12), 4);
        if (look1 == 0xf9000109U || look2 == 0xf9000109U || look3 == 0xf9000109U) {
            regs[8] = compactAddr;
            if (outPromotedBase) *outPromotedBase = true;
            return true;
        }
    }
    // libswiftCore Metadata readers (`mov x19, x8; ldr x8, [x0]` and
    // `mov x19, x0; ldr x8, [x0]; sub x8, x8, #0x800`): x0 (and x19 in the
    // second pattern) is a pure input `const Metadata *` read at +0/+8/+0x20/+0x40.
    // Promoting to compact eliminates 3-4 redundant SIGSEGVs per Swift call.
    if (insn == 0xf9400008U && rn == 0U && rt == 8U && regs[0] == faultAddr) {
        uint32_t prev = 0;
        std::memcpy(&prev, reinterpret_cast<const void *>(pc - 4), 4);
        if (prev == 0xaa0803f3U) { // mov x19, x8
            regs[0] = compactAddr;
            if (outPromotedBase) *outPromotedBase = true;
            return true;
        }
        if (prev == 0xaa0003f3U && regs[19] == faultAddr && pc + 8 <= cBase + cSpan) { // mov x19, x0
            uint32_t next = 0;
            std::memcpy(&next, reinterpret_cast<const void *>(pc + 4), 4);
            if (next == 0xd1200108U) { // sub x8, x8, #0x800
                // Promote both x0 and x19 so follow-up reads at +0x20/+0x40/+0x8
                // avoid 3 redundant SIGSEGVs per Swift metadata check.
                regs[0] = compactAddr;
                regs[19] = compactAddr;
                if (outPromotedBase) *outPromotedBase = true;
                return true;
            }
        }
        if (pc + 8 <= cBase + cSpan) {
            uint32_t next = 0;
            std::memcpy(&next, reinterpret_cast<const void *>(pc + 4), 4);
            // Swift Metadata::getKind() / _conformsToProtocol / isClassObject checks
            // (`ldr x8, [x0]` followed by `cmp x8, #0x7ff` / `cmp x8, #0x200` /
            // `sub x8, x8, #1; cmp x8, #0x7fe`): x0 is a pure input `const Metadata *`.
            if (next == 0xf11ffd1fU || next == 0xf108011fU) {
                regs[0] = compactAddr;
                if (outPromotedBase) *outPromotedBase = true;
                return true;
            }
            if (next == 0xd1000508U && pc + 12 <= cBase + cSpan) {
                uint32_t next2 = 0;
                std::memcpy(&next2, reinterpret_cast<const void *>(pc + 8), 4);
                if (next2 == 0xf11ff91fU) {
                    regs[0] = compactAddr;
                    if (outPromotedBase) *outPromotedBase = true;
                    return true;
                }
            }
        }
        return false;
    }
    if (insn != 0xf94002b7U || rn != 21U || rt != 23U) {
        return false;
    }
    uint32_t prev = 0;
    std::memcpy(&prev, reinterpret_cast<const void *>(pc - 4), 4);
    // Match both iOS 27 (`add x21, x22, x27, uxtx #3` = 0x8b3b6ed5) and
    // watchOS 27 (`add x21, x22, x27, lsl #3` = 0x8b1b0ed5) classlist loops.
    if (prev != 0x8b3b6ed5U && prev != 0x8b1b0ed5U) {
        return false;
    }
    const uint64_t rnVal = regs[21];
    const uint64_t baseVal = regs[22];
    const uint64_t count = regs[20];
    uint64_t compactRn = 0;
    if (!translate(rnVal, compactRn) || (compactAddr - compactRn) != (faultAddr - rnVal)) {
        return false;
    }
    regs[21] = compactRn;
    if (count > 0 && count <= 0x100000ULL) {
        uint64_t compactBase = 0;
        if (translate(baseVal, compactBase) &&
            (compactAddr - compactBase) == (faultAddr - baseVal)) {
            const uint64_t lastVal = baseVal + (count - 1ULL) * 8ULL;
            uint64_t compactLast = 0;
            if (translate(lastVal, compactLast) &&
                (compactLast - compactBase) == (lastVal - baseVal)) {
                regs[22] = compactBase;
                if (outPromotedBase) *outPromotedBase = true;
            }
        }
    }
    return true;
}

// Handles instruction-fetch SIGSEGV in Shared-TEXT mode when a 32-bit
// RelativeDirectPointer (or objc_msgSend preoptimized cache_t relative IMP)
// stored inside compacted PrivateData (`privateDataBase`) points back into
// `__TEXT` (`sharedTextBase`): adding the relative offset to the compacted base
// produces `nominal_code_addr + (compact_base - nominal_base)`.
// First checks the exact `(compact - nominal)` delta of any hint register
// (e.g. `x16`, `x0`, `x8`, `x17`) that points into a compacted PrivateData range
// (safe even when `faultPc` lands on a non-executable page inside `cacheSpan`).
// For out-of-cache `faultPc`, falls back to scanning all unique PrivateData deltas.
template <typename IsExecFn>
inline bool hm_try_redirect_shared_text_shifted_pc(
    uint64_t faultPc,
    uint64_t cacheBase,
    uint64_t cacheSpan,
    uint64_t privateDataBase,
    uint64_t nominalDataOffset,
    const HmSharedTextLayout &layout,
    IsExecFn &&isExec,
    uint64_t &outTargetPc,
    const uint64_t *hintPtrs = nullptr,
    size_t hintCount = 0) {
    outTargetPc = 0;
    if (!layout.enabled || !cacheBase || !privateDataBase || (faultPc & 3ULL) != 0) {
        return false;
    }
    const bool inCacheSpan = (faultPc >= cacheBase && faultPc < cacheBase + cacheSpan);
    if (inCacheSpan && isExec(faultPc)) {
        return false;
    }
    // 1. Exact-range hint pass: if a live register (e.g. x16 Class* in objc_msgSend)
    // lies inside a compacted PrivateData range, subtract that exact range's delta.
    if (hintPtrs && hintCount > 0) {
        for (size_t hi = 0; hi < hintCount; ++hi) {
            const uint64_t ptr = hintPtrs[hi] & 0x0000ffffffffffffULL;
            if (ptr < privateDataBase) continue;
            for (const auto &pr : layout.privateDataRanges) {
                const uint64_t prCompact = pr.hasCompactOffset
                    ? pr.compactOffset
                    : (pr.start >= nominalDataOffset ? (pr.start - nominalDataOffset) : 0);
                const uint64_t compactStart = privateDataBase + prCompact;
                const uint64_t prLen = pr.end > pr.start ? (pr.end - pr.start) : 0;
                if (ptr >= compactStart && ptr < compactStart + prLen) {
                    const uint64_t nominalStart = cacheBase + pr.start;
                    const uint64_t delta = compactStart - nominalStart;
                    const uint64_t candidateMinus = faultPc - delta;
                    if (candidateMinus >= cacheBase && candidateMinus + 4 <= cacheBase + cacheSpan &&
                        isExec(candidateMinus)) {
                        outTargetPc = candidateMinus;
                        return true;
                    }
                    break;
                }
            }
        }
    }
    // For in-cache non-exec faults, never guess across unrelated subcache deltas
    // (which could collide with a random __TEXT epilogue); only exact hint matches apply.
    if (inCacheSpan) {
        return false;
    }
    uint64_t lastDelta = UINT64_MAX;
    for (const auto &pr : layout.privateDataRanges) {
        const uint64_t prCompact = pr.hasCompactOffset
            ? pr.compactOffset
            : (pr.start >= nominalDataOffset ? (pr.start - nominalDataOffset) : 0);
        const uint64_t compactStart = privateDataBase + prCompact;
        const uint64_t nominalStart = cacheBase + pr.start;
        const uint64_t delta = compactStart - nominalStart; // wrap-safe two's complement
        if (delta == lastDelta) continue;
        lastDelta = delta;
        const uint64_t candidateMinus = faultPc - delta;
        if (candidateMinus >= cacheBase && candidateMinus + 4 <= cacheBase + cacheSpan &&
            isExec(candidateMinus)) {
            outTargetPc = candidateMinus;
            return true;
        }
        const uint64_t candidatePlus = faultPc + delta;
        if (candidatePlus >= cacheBase && candidatePlus + 4 <= cacheBase + cacheSpan &&
            isExec(candidatePlus)) {
            outTargetPc = candidatePlus;
            return true;
        }
    }
    // Also handle 8 GiB (`0x200000000`) downward-shifted VWT/cache code pointers
    // (observed when a compacted PrivateData VWT entry resolves 8 GiB below cacheBase).
    if (faultPc < cacheBase) {
        const uint64_t shiftedUp = faultPc + 0x200000000ULL;
        if (shiftedUp >= cacheBase && shiftedUp + 4 <= cacheBase + cacheSpan &&
            isExec(shiftedUp)) {
            outTargetPc = shiftedUp;
            return true;
        }
    }
    return false;
}
