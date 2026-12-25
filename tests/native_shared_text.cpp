#include "data_pager.h"
#include "shared_text_guards.h"
#include <array>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <iostream>
#include <string>
#include <sys/mman.h>
#include <unistd.h>
#include <vector>

namespace {

constexpr uint64_t PAGE = 0x4000;
constexpr uint64_t CACHE_SPAN = 0x80000;
constexpr uint64_t PREFERRED = 0x180000000ULL;

uint32_t Crc32(const uint8_t *data, size_t size) {
    uint32_t crc = 0xffffffffU;
    for (size_t i = 0; i < size; ++i) {
        crc ^= data[i];
        for (int bit = 0; bit < 8; ++bit) {
            crc = (crc >> 1) ^ (0xedb88320U & (0U - (crc & 1U)));
        }
    }
    return ~crc;
}

void PutU16(std::vector<uint8_t> &buf, size_t off, uint16_t v) {
    std::memcpy(buf.data() + off, &v, 2);
}
void PutU32(std::vector<uint8_t> &buf, size_t off, uint32_t v) {
    std::memcpy(buf.data() + off, &v, 4);
}
void PutU64(std::vector<uint8_t> &buf, size_t off, uint64_t v) {
    std::memcpy(buf.data() + off, &v, 8);
}
uint64_t ReadU64(const uint8_t *p) {
    uint64_t v = 0;
    std::memcpy(&v, p, 8);
    return v;
}

uint8_t *AllocAligned(size_t bytes) {
    auto *raw = static_cast<uint8_t *>(mmap(
        nullptr, bytes + PAGE, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0));
    assert(raw != MAP_FAILED);
    const auto aligned = (reinterpret_cast<uintptr_t>(raw) + PAGE - 1) & ~(PAGE - 1);
    auto *base = reinterpret_cast<uint8_t *>(aligned);
    const auto prefix = static_cast<size_t>(base - raw);
    if (prefix) munmap(raw, prefix);
    if (PAGE > prefix) munmap(base + bytes, PAGE - prefix);
    return base;
}

uint64_t DummySign(uint64_t ptr, uint64_t /*mod*/, uint32_t /*key*/) {
    return ptr;
}

// Build a synthetic v1 HMDATA01 pack on disk with 2 mappings:
//  - mapping 0: cache offset 0x10000 (1 page, RW, slide-v5 rebase chain with:
//      +0x00: rebase -> cache offset 0x00080 (SharedText)
//      +0x08: rebase -> cache offset 0x10040 (PrivateData mapping 0)
//      +0x10: rebase -> cache offset 0x40080 (PrivateData mapping 1, compacted!)
//    )
//  - mapping 1: cache offset 0x40000 (1 page, RW, no slide info, payload "AUTH_PG1")
std::string WriteSyntheticDataPack(const uint8_t uuid[16]) {
    const uint64_t metadataSize = PAGE;
    const uint64_t fileBytes = metadataSize + 2 * PAGE;
    std::vector<uint8_t> img(fileBytes, 0);

    // Page 0 data (at metadataSize): slide-v5 chain (non-auth rebases)
    // V5 regular rebase encoding:
    //   bits 0..33  = target (runtimeOffset from valueAdd=0)
    //   bits 34..41 = high8
    //   bits 51..61 = next (in 8-byte units; 0 = end of chain)
    //   bit  63     = 0 (not auth)
    const size_t p0 = metadataSize;
    auto encodeV5Rebase = [](uint64_t targetOffset, uint64_t nextIn8B) -> uint64_t {
        return (targetOffset & ((1ULL << 34) - 1)) | ((nextIn8B & 0x7ffULL) << 52);
    };
    PutU64(img, p0 + 0x00, encodeV5Rebase(0x00080ULL, 1)); // next -> +0x08
    PutU64(img, p0 + 0x08, encodeV5Rebase(0x10040ULL, 1)); // next -> +0x10
    PutU64(img, p0 + 0x10, encodeV5Rebase(0x40080ULL, 0)); // end of chain
    std::memcpy(img.data() + p0 + 0x40, "PRIV_PG0", 8);

    // Page 1 data (at metadataSize + PAGE): plain data
    const size_t p1 = metadataSize + PAGE;
    std::memcpy(img.data() + p1 + 0x80, "AUTH_PG1", 8);

    const uint32_t crc0 = Crc32(img.data() + p0, PAGE);
    const uint32_t crc1 = Crc32(img.data() + p1, PAGE);

    // Metadata tables after 2 * 80 = 160 bytes (starting at offset 64 + 160 = 224)
    const uint64_t m0StartsOff = 224;
    const uint64_t m0CrcOff = 232;
    const uint64_t m1CrcOff = 240;
    PutU16(img, m0StartsOff, 0); // start at byte 0 of page 0
    PutU32(img, m0CrcOff, crc0);
    PutU32(img, m1CrcOff, crc1);

    // Mapping 0 record at offset 64 (80 bytes)
    const size_t rec0 = 64;
    PutU64(img, rec0 + 0, 0x10000ULL);        // start
    PutU64(img, rec0 + 8, PAGE);              // size
    PutU64(img, rec0 + 16, p0);               // dataOffset
    PutU64(img, rec0 + 24, 0x303ULL);         // max=3, init=3
    PutU64(img, rec0 + 32, PAGE);             // slidePage = 16 KiB (v5)
    PutU64(img, rec0 + 40, PREFERRED);        // valueAdd = preferred_base
    PutU64(img, rec0 + 48, m0StartsOff);      // startsOffset
    PutU64(img, rec0 + 56, 1);                // startsCount = 1
    PutU64(img, rec0 + 64, m0CrcOff);         // crcOffset
    PutU64(img, rec0 + 72, 0);                // reserved

    // Mapping 1 record at offset 64 + 80 = 144 (80 bytes)
    const size_t rec1 = 144;
    PutU64(img, rec1 + 0, 0x40000ULL);        // start
    PutU64(img, rec1 + 8, PAGE);              // size
    PutU64(img, rec1 + 16, p1);               // dataOffset
    PutU64(img, rec1 + 24, 0x303ULL);         // max=3, init=3
    PutU64(img, rec1 + 32, 0);                // slidePage = 0 (no rebases)
    PutU64(img, rec1 + 40, 0);                // valueAdd = 0
    PutU64(img, rec1 + 48, 0);                // startsOffset
    PutU64(img, rec1 + 56, 0);                // startsCount
    PutU64(img, rec1 + 64, m1CrcOff);         // crcOffset
    PutU64(img, rec1 + 72, 0);                // reserved

    // 64-byte header
    std::memcpy(img.data(), "HMDATA01", 8);
    std::memcpy(img.data() + 8, uuid, 16);
    PutU64(img, 24, PREFERRED);
    PutU64(img, 32, CACHE_SPAN);
    PutU64(img, 40, 2);                       // count = 2 mappings
    PutU64(img, 48, fileBytes);
    PutU32(img, 56, static_cast<uint32_t>(metadataSize));
    const uint32_t metaCrc = Crc32(img.data() + 64, metadataSize - 64);
    PutU32(img, 60, metaCrc);

    char pathBuf[] = "/tmp/hm_st_pager_test_XXXXXX";
    const int fd = mkstemp(pathBuf);
    assert(fd >= 0);
    const ssize_t written = pwrite(fd, img.data(), img.size(), 0);
    assert(written == static_cast<ssize_t>(img.size()));
    close(fd);
    return std::string(pathBuf);
}

void TestDataPagerSharedTextAndIsolation() {
    uint8_t uuid[16];
    std::memset(uuid, 0x5a, sizeof(uuid));
    const std::string packPath = WriteSyntheticDataPack(uuid);

    uint8_t *sharedTextBase = AllocAligned(CACHE_SPAN);
    uint8_t *slotA = AllocAligned(2 * PAGE);
    uint8_t *slotB = AllocAligned(2 * PAGE);

    const char *err = "";
    auto index = HmDataPager::OpenIndex(
        packPath.c_str(), sharedTextBase, CACHE_SPAN, uuid, PREFERRED, err);
    assert(index != nullptr);

    HmDataPager pagerA, pagerB;
    assert(pagerA.Attach(index, sharedTextBase, CACHE_SPAN, DummySign));
    assert(pagerB.Attach(index, sharedTextBase, CACHE_SPAN, DummySign));

    // Invalid configs must fail cleanly
    HmSharedTextDomainConfig badCfg {};
    assert(!pagerA.ConfigureSharedText(badCfg)); // null bases
    badCfg.sharedTextBase = sharedTextBase;
    badCfg.privateDataBase = slotA;
    badCfg.privateDataSize = 0;
    assert(!pagerA.ConfigureSharedText(badCfg)); // zero size

    // Valid dual-domain compacted config:
    //   cache [0x10000..0x14000) -> compact [0x0000..0x4000)
    //   cache [0x40000..0x44000) -> compact [0x4000..0x8000)
    HmSharedTextDomainConfig cfgA {};
    cfgA.sharedTextBase = sharedTextBase;
    cfgA.privateDataBase = slotA;
    cfgA.privateDataSize = 2 * PAGE;
    cfgA.nominalDataOffset = 0x10000ULL;
    cfgA.privateDataRanges = {
        {0x10000ULL, 0x14000ULL, 0x0000ULL, true},
        {0x40000ULL, 0x44000ULL, 0x4000ULL, true},
    };
    assert(pagerA.ConfigureSharedText(cfgA));
    assert(pagerA.IsSharedTextMode());

    HmSharedTextDomainConfig cfgB = cfgA;
    cfgB.privateDataBase = slotB;
    assert(pagerB.ConfigureSharedText(cfgB));

    // Boundary & offset resolution checks
    uint64_t compact = 0;
    assert(!pagerA.IsPrivateDataOffset(0x0fff8ULL, &compact));
    assert(pagerA.IsPrivateDataOffset(0x10000ULL, &compact) && compact == 0x0000ULL);
    assert(pagerA.IsPrivateDataOffset(0x13ff8ULL, &compact) && compact == 0x3ff8ULL);
    assert(!pagerA.IsPrivateDataOffset(0x14000ULL, &compact));
    assert(pagerA.IsPrivateDataOffset(0x40080ULL, &compact) && compact == 0x4080ULL);
    assert(!pagerA.IsPrivateDataOffset(0x44000ULL, &compact));

    // ResolveRebaseTarget checks
    assert(pagerA.ResolveRebaseTarget(0x00080ULL) ==
           reinterpret_cast<uintptr_t>(sharedTextBase) + 0x00080ULL);
    assert(pagerA.ResolveRebaseTarget(0x10040ULL) ==
           reinterpret_cast<uintptr_t>(slotA) + 0x0040ULL);
    assert(pagerA.ResolveRebaseTarget(0x40080ULL) ==
           reinterpret_cast<uintptr_t>(slotA) + 0x4080ULL);
    assert(pagerB.ResolveRebaseTarget(0x40080ULL) ==
           reinterpret_cast<uintptr_t>(slotB) + 0x4080ULL);

    // Fault mapping 0 & mapping 1 in both process slots and verify per-process rebasing & isolation
    const auto addrA0 = reinterpret_cast<uintptr_t>(slotA);
    const auto addrA1 = reinterpret_cast<uintptr_t>(slotA + PAGE);
    const auto addrB0 = reinterpret_cast<uintptr_t>(slotB);
    const auto addrB1 = reinterpret_cast<uintptr_t>(slotB + PAGE);

    assert(pagerA.Contains(addrA0, PAGE));
    assert(pagerA.Contains(addrA1, PAGE));
    assert(pagerB.Contains(addrB0, PAGE));
    assert(pagerB.Contains(addrB1, PAGE));

    assert(pagerA.Fault(addrA0));
    assert(pagerA.Fault(addrA1));
    assert(pagerB.Fault(addrB0));
    assert(pagerB.Fault(addrB1));

    // Verify SharedText pointer is identical across processes
    const uint64_t expectedTextPtr = reinterpret_cast<uintptr_t>(sharedTextBase) + 0x80ULL;
    assert(ReadU64(slotA + 0x00) == expectedTextPtr);
    assert(ReadU64(slotB + 0x00) == expectedTextPtr);

    // Verify PrivateData pointers point strictly into each process's own private slot
    assert(ReadU64(slotA + 0x08) == reinterpret_cast<uintptr_t>(slotA) + 0x0040ULL);
    assert(ReadU64(slotA + 0x10) == reinterpret_cast<uintptr_t>(slotA) + 0x4080ULL);
    assert(ReadU64(slotB + 0x08) == reinterpret_cast<uintptr_t>(slotB) + 0x0040ULL);
    assert(ReadU64(slotB + 0x10) == reinterpret_cast<uintptr_t>(slotB) + 0x4080ULL);

    // Verify payload and cross-process write isolation
    assert(std::memcmp(slotA + 0x40, "PRIV_PG0", 8) == 0);
    assert(std::memcmp(slotA + PAGE + 0x80, "AUTH_PG1", 8) == 0);
    assert(std::memcmp(slotB + 0x40, "PRIV_PG0", 8) == 0);
    assert(std::memcmp(slotB + PAGE + 0x80, "AUTH_PG1", 8) == 0);

    std::memcpy(slotA + 0x40, "MUTATED!", 8);
    assert(std::memcmp(slotA + 0x40, "MUTATED!", 8) == 0);
    assert(std::memcmp(slotB + 0x40, "PRIV_PG0", 8) == 0); // Process B untouched!

    pagerA.Reset();
    pagerB.Reset();
    munmap(sharedTextBase, CACHE_SPAN);
    munmap(slotA, 2 * PAGE);
    munmap(slotB, 2 * PAGE);
    unlink(packPath.c_str());
}

void TestCacheImageNominalWindowWithSlide() {
    HmSharedTextLayout layout {};
    layout.enabled = true;
    layout.globalTextBase = 0x180000000ULL;
    layout.privateDataRanges = {
        {0x60000000ULL, 0x61000000ULL, 0x00000000ULL, true},
        {0xe8000000ULL, 0xe9400000ULL, 0x01000000ULL, true},
    };

    // Simulate non-zero slide where mapped `base` is valid (0x6100000000) while
    // `image.base` has not yet been assigned (nullptr) — locks down cache_image.cpp:507.
    const auto *mappedBase = reinterpret_cast<const uint8_t *>(0x6100000000ULL);
    uint64_t start = 0, span = 0;
    assert(hm_compute_shared_text_private_nominal_window(mappedBase, layout, start, span));
    assert(start == 0x6160000000ULL);
    assert(span == (0xe9400000ULL - 0x60000000ULL));

    // Null base or disabled layout must return false and zero out outputs
    assert(!hm_compute_shared_text_private_nominal_window(nullptr, layout, start, span));
    assert(start == 0 && span == 0);

    layout.enabled = false;
    assert(!hm_compute_shared_text_private_nominal_window(mappedBase, layout, start, span));
    assert(start == 0 && span == 0);
}

void TestGetsegmentdataInvalidHeaderGuard() {
    alignas(16) std::array<uint8_t, 0x200> fakeCache {};
    const uint64_t cBase = reinterpret_cast<uintptr_t>(fakeCache.data());
    const uint64_t cSpan = fakeCache.size();

    // Place valid getsegmentdata sequence at cBase + 0x60:
    //   cBase + 0x40 (pc - 0x20): cbz w23, +16 insns (imm19 = +16 -> target = cBase + 0x80)
    //   cBase + 0x60 (pc):        ldr w8, [x25]      (0xb9400328)
    //   cBase + 0x64 (pc + 4):    cmp w8, #25        (0x7100651f)
    const uint64_t pc = cBase + 0x60;
    const uint32_t cbzForward = 0x34000017U | ((16U & 0x7ffffU) << 5);
    const uint32_t ldrW8 = 0xb9400328U;
    const uint32_t cmp25 = 0x7100651fU;
    std::memcpy(fakeCache.data() + 0x40, &cbzForward, 4);
    std::memcpy(fakeCache.data() + 0x60, &ldrW8, 4);
    std::memcpy(fakeCache.data() + 0x64, &cmp25, 4);

    // Case 1: Valid MH_MAGIC_64 at cBase + 0x100 -> guard must NOT trigger
    const uint32_t validMagic = 0xfeedfacfU;
    std::memcpy(fakeCache.data() + 0x100, &validMagic, 4);
    uint64_t epilogue = 0;
    assert(!hm_check_getsegmentdata_invalid_header(pc, cBase, cSpan, cBase + 0x100, epilogue));

    // Case 2: Corrupted / code bytes at cBase + 0x120 -> guard MUST redirect to cBase + 0x80
    const uint32_t bogusCode = 0xd503201fU; // NOP
    std::memcpy(fakeCache.data() + 0x120, &bogusCode, 4);
    assert(hm_check_getsegmentdata_invalid_header(pc, cBase, cSpan, cBase + 0x120, epilogue));
    assert(epilogue == cBase + 0x80);

    // Case 3: Negative imm19 in cbz w23 (e.g., -4 insns -> cBase + 0x30)
    const uint32_t negImm19 = static_cast<uint32_t>(-4) & 0x7ffffU;
    const uint32_t cbzBackward = 0x34000017U | (negImm19 << 5);
    std::memcpy(fakeCache.data() + 0x40, &cbzBackward, 4);
    assert(hm_check_getsegmentdata_invalid_header(pc, cBase, cSpan, cBase + 0x120, epilogue));
    assert(epilogue == cBase + 0x30);

    // Case 4: Truncated mh at end of cache (mh + 4 > cBase + cSpan) -> must NOT read OOB
    assert(!hm_check_getsegmentdata_invalid_header(pc, cBase, cSpan, cBase + cSpan - 2, epilogue));

    // Case 5: Mismatched instruction at pc -> must NOT trigger
    const uint32_t otherInsn = 0xd503201fU;
    std::memcpy(fakeCache.data() + 0x60, &otherInsn, 4);
    assert(!hm_check_getsegmentdata_invalid_header(pc, cBase, cSpan, cBase + 0x120, epilogue));
}

void TestLibobjcClasslistLoopPromotion() {
    alignas(16) std::array<uint8_t, 0x100> fakeCode {};
    const uint64_t cBase = reinterpret_cast<uintptr_t>(fakeCode.data());
    const uint64_t cSpan = fakeCode.size();

    const uint64_t pc = cBase + 0x20;
    const uint32_t addInsn = 0x8b3b6ed5U; // add x21, x22, x27, uxtx #3
    const uint32_t ldrInsn = 0xf94002b7U; // ldr x23, [x21]
    std::memcpy(fakeCode.data() + 0x1c, &addInsn, 4);
    std::memcpy(fakeCode.data() + 0x20, &ldrInsn, 4);

    // Mock translator with two non-contiguous private ranges having DIFFERENT deltas:
    //   range 0: [0x6160000000..0x6160010000) -> delta +0x100000000
    //   range 1: [0x6160010000..0x6160020000) -> delta +0x100020000 (compacted gap!)
    auto translate = [](uint64_t nominal, uint64_t &compact) -> bool {
        if (nominal >= 0x6160000000ULL && nominal < 0x6160010000ULL) {
            compact = nominal + 0x100000000ULL;
            return true;
        }
        if (nominal >= 0x6160010000ULL && nominal < 0x6160020000ULL) {
            compact = nominal + 0x100020000ULL;
            return true;
        }
        return false;
    };

    // Case 1: Entire array [base, base + count*8) inside range 0 -> promote BOTH x21 and x22
    uint64_t regs[31] {};
    regs[20] = 64;
    regs[22] = 0x6160001000ULL;
    regs[21] = 0x6160001000ULL + 16;
    bool promotedBase = false;
    assert(hm_try_promote_libobjc_classlist_loop(
        pc, cBase, cSpan, ldrInsn, 21, 23,
        regs[21], regs[21] + 0x100000000ULL, regs, translate, &promotedBase));
    assert(promotedBase);
    assert(regs[21] == 0x6260001010ULL);
    assert(regs[22] == 0x6260001000ULL);

    // Case 2: Array crosses compacted gap from range 0 into range 1 -> MUST NOT promote x22!
    uint64_t regsGap[31] {};
    regsGap[20] = 0x2000; // 0x2000 * 8 = 0x10000 -> crosses 0x6160010000 boundary!
    regsGap[22] = 0x6160008000ULL;
    regsGap[21] = 0x6160008000ULL;
    promotedBase = false;
    assert(hm_try_promote_libobjc_classlist_loop(
        pc, cBase, cSpan, ldrInsn, 21, 23,
        regsGap[21], regsGap[21] + 0x100000000ULL, regsGap, translate, &promotedBase));
    assert(!promotedBase);
    assert(regsGap[21] == 0x6260008000ULL);
    assert(regsGap[22] == 0x6160008000ULL); // x22 preserved!

    // Case 3: count == 0 -> x21 promoted, x22 NOT promoted
    uint64_t regsZero[31] {};
    regsZero[20] = 0;
    regsZero[22] = 0x6160001000ULL;
    regsZero[21] = 0x6160001000ULL;
    promotedBase = false;
    assert(hm_try_promote_libobjc_classlist_loop(
        pc, cBase, cSpan, ldrInsn, 21, 23,
        regsZero[21], regsZero[21] + 0x100000000ULL, regsZero, translate, &promotedBase));
    assert(!promotedBase);
    assert(regsZero[22] == 0x6160001000ULL);

    // Case 4: Wrong previous instruction -> refuse promotion completely
    const uint32_t nop = 0xd503201fU;
    std::memcpy(fakeCode.data() + 0x1c, &nop, 4);
    uint64_t regsBadPrev[31] {};
    regsBadPrev[20] = 16;
    regsBadPrev[22] = 0x6160001000ULL;
    regsBadPrev[21] = 0x6160001000ULL;
    assert(!hm_try_promote_libobjc_classlist_loop(
        pc, cBase, cSpan, ldrInsn, 21, 23,
        regsBadPrev[21], regsBadPrev[21] + 0x100000000ULL, regsBadPrev, translate, &promotedBase));
    assert(regsBadPrev[21] == 0x6160001000ULL);
    assert(regsBadPrev[22] == 0x6160001000ULL);

    // Case 5: libswiftCore Metadata reader (`mov x19, x0; ldr x8, [x0]; sub x8, x8, #0x800`)
    const uint32_t movX19X0 = 0xaa0003f3U;
    const uint32_t ldrX8X0  = 0xf9400008U;
    const uint32_t subX8    = 0xd1200108U;
    std::memcpy(fakeCode.data() + 0x40, &movX19X0, 4);
    std::memcpy(fakeCode.data() + 0x44, &ldrX8X0, 4);
    std::memcpy(fakeCode.data() + 0x48, &subX8, 4);
    uint64_t regsSwift[31] {};
    regsSwift[0] = 0x6160002000ULL;
    regsSwift[19] = 0x6160002000ULL;
    promotedBase = false;
    assert(hm_try_promote_libobjc_classlist_loop(
        cBase + 0x44, cBase, cSpan, ldrX8X0, 0, 8,
        0x6160002000ULL, 0x6260002000ULL, regsSwift, translate, &promotedBase));
    assert(promotedBase);
    assert(regsSwift[0] == 0x6260002000ULL);
    assert(regsSwift[19] == 0x6260002000ULL);

    // Case 6: libswiftCore _conformsToProtocol prologue (`add x29, sp, #0x190; ldr x8, [x0]; cmp x8, #0x7ff`)
    const uint32_t addX29Sp190 = 0x910643fdU;
    const uint32_t cmpX8_7ff   = 0xf11ffd1fU;
    std::memcpy(fakeCode.data() + 0x50, &addX29Sp190, 4);
    std::memcpy(fakeCode.data() + 0x54, &ldrX8X0, 4);
    std::memcpy(fakeCode.data() + 0x58, &cmpX8_7ff, 4);
    uint64_t regsSwift2[31] {};
    regsSwift2[0] = 0x6160002000ULL;
    promotedBase = false;
    assert(hm_try_promote_libobjc_classlist_loop(
        cBase + 0x54, cBase, cSpan, ldrX8X0, 0, 8,
        0x6160002000ULL, 0x6260002000ULL, regsSwift2, translate, &promotedBase));
    assert(promotedBase);
    assert(regsSwift2[0] == 0x6260002000ULL);
}

void TestShiftedPcRedirectFromPrivateDataRelPtr() {
    HmSharedTextLayout layout {};
    layout.enabled = true;
    layout.privateDataRanges = {
        {0x60000000ULL, 0x61000000ULL, 0x00000000ULL, true},
        {0xe8000000ULL, 0xe9000000ULL, 0x01000000ULL, true},
    };
    const uint64_t cacheBase = 0x610000c000ULL;
    const uint64_t cacheSpan = 0x190000000ULL;
    const uint64_t privBase  = 0x6ad6084000ULL;
    // Delta for range 0 = (privBase + 0) - (cacheBase + 0x60000000) = 0x976078000
    const uint64_t realCodePc = 0x6109ad859cULL;
    const uint64_t shiftedPc  = realCodePc + (privBase - (cacheBase + 0x60000000ULL));

    uint64_t target = 0;
    auto isExec = [&](uint64_t addr) { return addr == realCodePc; };
    assert(hm_try_redirect_shared_text_shifted_pc(
        shiftedPc, cacheBase, cacheSpan, privBase, 0x60000000ULL, layout, isExec, target));
    assert(target == realCodePc);

    // Symmetric (-delta) and 8 GiB downward-shifted VWT code pointer cases
    const uint64_t negShiftedPc = realCodePc - (privBase - (cacheBase + 0x60000000ULL));
    assert(hm_try_redirect_shared_text_shifted_pc(
        negShiftedPc, cacheBase, cacheSpan, privBase, 0x60000000ULL, layout, isExec, target));
    assert(target == realCodePc);

    const uint64_t down8gPc = realCodePc - 0x200000000ULL;
    assert(hm_try_redirect_shared_text_shifted_pc(
        down8gPc, cacheBase, cacheSpan, privBase, 0x60000000ULL, layout, isExec, target));
    assert(target == realCodePc);

    // Unaligned PC or PC already inside cacheBase..cacheBase+span must be rejected
    assert(!hm_try_redirect_shared_text_shifted_pc(
        shiftedPc + 2, cacheBase, cacheSpan, privBase, 0x60000000ULL, layout, isExec, target));
    assert(!hm_try_redirect_shared_text_shifted_pc(
        realCodePc, cacheBase, cacheSpan, privBase, 0x60000000ULL, layout, isExec, target));
}

} // namespace

int main() {
    TestDataPagerSharedTextAndIsolation();
    TestCacheImageNominalWindowWithSlide();
    TestGetsegmentdataInvalidHeaderGuard();
    TestLibobjcClasslistLoopPromotion();
    TestShiftedPcRedirectFromPrivateDataRelPtr();
    std::cout << "native_shared_text: pager isolation, nominal window, getsegmentdata, libobjc loop & shifted-PC guards passed\n";
    return 0;
}
