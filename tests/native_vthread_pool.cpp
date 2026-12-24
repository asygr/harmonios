#include "data_pager.h"
#include "signed_guest_view.h"
#include "vthread_pool.h"

#include <array>
#include <atomic>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <fstream>
#include <memory>
#include <string>
#include <sys/mman.h>
#include <unistd.h>
#include <unordered_set>
#include <vector>

namespace {

void TestSharedTextPrivateDataSlotsBreak60Limit() {
    constexpr size_t kProcs = 512; // 8.5x beyond the legacy 60-slot 39-bit VA limit
    constexpr size_t kDataSize = 256 * 1024;
    constexpr uint64_t kNominalBase = 0x180000000ULL;

    std::vector<HmSharedTextDataSlot> slots(kProcs);
    std::unordered_set<uintptr_t> seenBases;
    seenBases.reserve(kProcs);

    for (size_t i = 0; i < kProcs; ++i) {
        assert(hm_acquire_shared_text_data_slot(kDataSize, kNominalBase, slots[i]));
        assert(slots[i].base != nullptr);
        assert(slots[i].size >= kDataSize);
        assert(slots[i].slotId >= 0);
        const auto addr = reinterpret_cast<uintptr_t>(slots[i].base);
        assert((addr & 0x3FFFULL) == 0); // 16 KiB aligned
        assert(seenBases.insert(addr).second);
        assert(slots[i].dataDelta == static_cast<int64_t>(addr) - static_cast<int64_t>(kNominalBase));

        // Write unique marker into each virtual process's private __DATA slot
        uint64_t marker = 0xA070000000000000ULL | static_cast<uint64_t>(i);
        std::memcpy(slots[i].base, &marker, sizeof(marker));
    }

    // Verify zero cross-process corruption across all 512 slots
    for (size_t i = 0; i < kProcs; ++i) {
        uint64_t readback = 0;
        std::memcpy(&readback, slots[i].base, sizeof(readback));
        assert(readback == (0xA070000000000000ULL | static_cast<uint64_t>(i)));
    }

    const auto capPeak = hm_query_va_slot_capacity();
    assert(capPeak.sharedTextActive);
    assert(capPeak.maxSlots == 512);
    assert(capPeak.sharedTextDataSlotsAllocated == kProcs);
    // 64 slots per chunk -> 512 slots fit in only 8 mmap chunks (O(N/64) VMAs!)
    assert(capPeak.sharedTextDataChunks <= 16);

    // Release all 512 slots and re-acquire 512 slots -> must reuse with 0 new chunks
    for (auto &s : slots) {
        hm_release_shared_text_data_slot(s);
        assert(s.slotId == -1 && s.base == nullptr);
    }
    const auto capAfterRelease = hm_query_va_slot_capacity();
    assert(capAfterRelease.sharedTextDataSlotsAllocated == 0);

    for (size_t i = 0; i < kProcs; ++i) {
        assert(hm_acquire_shared_text_data_slot(kDataSize, kNominalBase, slots[i]));
    }
    const auto capReused = hm_query_va_slot_capacity();
    assert(capReused.sharedTextDataSlotsAllocated == kProcs);
    assert(capReused.sharedTextDataChunks == capPeak.sharedTextDataChunks);

    for (auto &s : slots) {
        hm_release_shared_text_data_slot(s);
    }
    std::printf("[PASS] SharedTextPrivateDataArena: %zu concurrent slots in %zu chunks (100%% reuse)\n",
                kProcs, capPeak.sharedTextDataChunks);
}

void TestVThreadPoolCooperativeFibersAndParkWake() {
    hm::HmVThreadPool pool(8, 32 * 1024);

    constexpr size_t kPairs = 1000; // 2,000 cooperative fibers on 8 OS threads
    constexpr int kRounds = 10;

    struct Channel {
        hm::HmVThreadWaiter waiter;
        std::atomic<uint64_t> value {0};
    };
    auto chReq = std::make_unique<Channel[]>(kPairs);
    auto chRep = std::make_unique<Channel[]>(kPairs);
    std::atomic<size_t> verified {0};

    auto t0 = std::chrono::steady_clock::now();
    for (size_t i = 0; i < kPairs; ++i) {
        const uint64_t serverPid = i * 2 + 1;
        const uint64_t clientPid = i * 2 + 2;
        const int64_t serverDelta = static_cast<int64_t>(serverPid * 0x10000);
        const int64_t clientDelta = static_cast<int64_t>(clientPid * 0x10000);

        // Server fiber
        assert(pool.SpawnFiber(hm::VThreadPriority::Background, serverDelta, serverPid, [&, i, serverPid, serverDelta]() {
            assert(hm::HmVThreadPool::InFiber());
            assert(hm::HmVThreadPool::CurrentOwnerPid() == serverPid);
            assert(hm::HmVThreadPool::CurrentDataDelta() == serverDelta);
            for (int r = 0; r < kRounds; ++r) {
                hm::HmVThreadPool::ParkCurrent(chReq[i].waiter);
                uint64_t v = chReq[i].value.load(std::memory_order_acquire);
                assert(hm::HmVThreadPool::CurrentOwnerPid() == serverPid);
                assert(hm::HmVThreadPool::CurrentDataDelta() == serverDelta);
                chRep[i].value.store(v ^ 0x55AA55AAULL, std::memory_order_release);
                hm::HmVThreadPool::Wake(chRep[i].waiter);
                hm::HmVThreadPool::YieldCurrent();
            }
            verified.fetch_add(1, std::memory_order_relaxed);
        }));

        // Client fiber
        assert(pool.SpawnFiber(hm::VThreadPriority::Interactive, clientDelta, clientPid, [&, i, clientPid, clientDelta]() {
            assert(hm::HmVThreadPool::InFiber());
            for (int r = 0; r < kRounds; ++r) {
                uint64_t payload = (clientPid << 16) | static_cast<uint64_t>(r);
                chReq[i].value.store(payload, std::memory_order_release);
                hm::HmVThreadPool::Wake(chReq[i].waiter);
                hm::HmVThreadPool::YieldCurrent();
                hm::HmVThreadPool::ParkCurrent(chRep[i].waiter);
                uint64_t reply = chRep[i].value.load(std::memory_order_acquire);
                assert(reply == (payload ^ 0x55AA55AAULL));
                assert(hm::HmVThreadPool::CurrentOwnerPid() == clientPid);
                assert(hm::HmVThreadPool::CurrentDataDelta() == clientDelta);
            }
            verified.fetch_add(1, std::memory_order_relaxed);
        }));
    }

    pool.Drain();
    auto t1 = std::chrono::steady_clock::now();
    const double ms = std::chrono::duration<double, std::milli>(t1 - t0).count();

    assert(verified.load() == kPairs * 2);
    const auto stats = pool.Stats();
    assert(stats.osWorkerCount == 8);
    assert(stats.activeFibers == 0);
    assert(stats.totalTasksCompleted == kPairs * 2);
    assert(stats.totalSwitches >= kPairs * kRounds * 2);

    std::printf("[PASS] HmVThreadPool: %zu fibers on %zu OS workers in %.1f ms (switches=%llu, stackChunks=%zu)\n",
                kPairs * 2, stats.osWorkerCount, ms,
                static_cast<unsigned long long>(stats.totalSwitches),
                stats.stackArenaChunks);
}

void TestSharedTimerWheel() {
    hm::HmVThreadPool pool(4, 32 * 1024);
    std::atomic<int> fired {0};
    std::atomic<int> canceledFired {0};

    uint64_t t1 = pool.ScheduleTimer(std::chrono::milliseconds(20), [&]() {
        fired.fetch_add(1, std::memory_order_release);
    });
    uint64_t t2 = pool.ScheduleTimer(std::chrono::milliseconds(30), [&]() {
        canceledFired.fetch_add(1, std::memory_order_release);
    });
    assert(t1 != 0 && t2 != 0 && t1 != t2);
    pool.CancelTimer(t2);

    std::this_thread::sleep_for(std::chrono::milliseconds(70));
    assert(fired.load(std::memory_order_acquire) == 1);
    assert(canceledFired.load(std::memory_order_acquire) == 0);
    std::printf("[PASS] HmVThreadPool SharedTimerWheel: 1 fired, 1 canceled\n");
}

uint32_t TestCrc32(const uint8_t *bytes, size_t size) {
    uint32_t value = ~0U;
    for (size_t i = 0; i < size; ++i) {
        value ^= bytes[i];
        for (int bit = 0; bit < 8; ++bit) {
            value = (value >> 1) ^ (0xedb88320U & (0U - (value & 1U)));
        }
    }
    return ~value;
}

void PutU16(uint8_t *p, uint16_t v) { std::memcpy(p, &v, 2); }
void PutU32(uint8_t *p, uint32_t v) { std::memcpy(p, &v, 4); }
void PutU64(uint8_t *p, uint64_t v) { std::memcpy(p, &v, 8); }
uint64_t GetU64(const uint8_t *p) { uint64_t v = 0; std::memcpy(&v, p, 8); return v; }

uint64_t TestDualDomainSigner(uint64_t ptr, uint64_t modifier, uint32_t key) {
    // Deterministic mock PAC signature encoding modifier & key in high bits for verification.
    return (ptr & 0x0000ffffffffffffULL) |
           (((modifier ^ (static_cast<uint64_t>(key) << 40)) & 0xFFFFULL) << 48);
}

void TestSharedTextLayoutJsonParserAndLegacyFallback() {
    const std::string tmpDir = "/tmp/hm_shared_text_json_test_" + std::to_string(getpid());
    const std::string stPath = tmpDir + "_shared.json";
    const std::string legacyPath = tmpDir + "_legacy.json";

    {
        std::ofstream ofs(stPath);
        ofs << R"({
  "version": 3,
  "sharedTextLayout": {
    "globalTextBase": 6442450944,
    "nominalDataBase": 6442582016,
    "privateDataSpan": 635437056,
    "tlsDeltaX18Offset": 4080,
    "roConstMirrorRequired": true,
    "stubMode": "safe_spill",
    "privateDataRanges": [
      {"start": 1611448320, "end": 1873870848, "compactOffset": 0, "kind": "data"},
      {"start": 3893329920, "end": 4141400064, "compactOffset": 262422528, "kind": "auth"}
    ],
    "shareableDataConstRanges": [
      {"start": 1611448320, "end": 1611579392, "kind": "data_const"}
    ]
  }
})";
    }
    {
        std::ofstream ofs(legacyPath);
        ofs << R"({"version": 3, "pacMode": 1})";
    }

    HmSharedTextLayout layout {};
    assert(hm_load_shared_text_layout_json(stPath, layout));
    assert(layout.enabled);
    assert(layout.globalTextBase == 0x180000000ULL);
    assert(layout.nominalDataBase == 0x180020000ULL);
    assert(layout.privateDataSpan == 635437056ULL);
    assert(layout.tlsDeltaX18Offset == kSharedTextDataDeltaOffset);
    assert(layout.tlsDeltaX18Offset == 0x0ff0);
    assert(layout.roConstMirrorRequired);
    assert(layout.stubMode == "safe_spill");
    assert(layout.privateDataRanges.size() == 2);
    assert(layout.privateDataRanges[0].hasCompactOffset && layout.privateDataRanges[0].compactOffset == 0);
    assert(layout.privateDataRanges[1].hasCompactOffset && layout.privateDataRanges[1].compactOffset == 262422528ULL);
    assert(layout.shareableDataConstRanges.size() == 1);

    // Legacy package.json without sharedTextLayout must cleanly fall back (return false).
    HmSharedTextLayout legacyLayout {};
    assert(!hm_load_shared_text_layout_json(legacyPath, legacyLayout));
    assert(!legacyLayout.enabled);

    unlink(stPath.c_str());
    unlink(legacyPath.c_str());
    std::printf("[PASS] SharedTextLayout JSON parser + legacy package.json fallback\n");
}

void TestDualDomainRebasingAnd160ConcurrentPrivateSlots() {
    constexpr uint64_t kPage = 0x4000;
    constexpr uint64_t kPreferred = 0x180000000ULL;
    constexpr uint64_t kSpan = 0x100000ULL; // 1 MiB virtual cache span
    constexpr uint64_t kGroup1Start = 0x20000ULL; // Sparse group 1 offset
    constexpr uint64_t kGroup2Start = 0x80000ULL; // Sparse group 2 offset
    constexpr uint64_t kPrivateSlotBytes = 2 * kPage; // 32 KiB compact slot for both groups
    constexpr uint64_t kSharedTextTarget1 = 0x4080ULL; // Inside __TEXT
    constexpr uint64_t kSharedTextTarget2 = 0x8090ULL; // Inside __TEXT
    constexpr uint64_t kPrivTargetInGroup2 = kGroup2Start + 0x100ULL; // Cross-group PrivateData target
    constexpr uint64_t kPrivTargetInGroup1 = kGroup1Start + 0x040ULL; // Intra-group PrivateData target

    uint8_t uuid[16];
    std::memset(uuid, 0x5A, sizeof(uuid));

    // Build a minimal valid HMDATA01 cache-data.pack with 2 sparse private mappings.
    // Metadata occupies 1 page (0x4000), followed by 2 data pages (group 1 & group 2).
    const size_t fileSize = 3 * kPage;
    std::vector<uint8_t> pack(fileSize, 0);

    // Mapping 0 (kGroup1Start) starts at metadata offset 64 + 2*80 = 224
    const uint64_t m0StartsOff = 224;
    const uint64_t m0CrcOff = m0StartsOff + 8;
    const uint64_t m1StartsOff = m0CrcOff + 8;
    const uint64_t m1CrcOff = m1StartsOff + 8;

    // Populate Mapping 0 page (file offset kPage):
    //   +0:  auth=1, addrDiv=1, key=2 (bit 51=1), div=0x1234, next=1 (8B) -> SharedTextTarget1
    //   +8:  auth=0, high=0x00, next=1 (8B) -> SharedTextTarget2
    //   +16: auth=0, high=0x00, next=1 (8B) -> PrivTargetInGroup2
    //   +24: auth=1, addrDiv=1, key=0 (bit 51=0), div=0x5678, next=0 (end) -> PrivTargetInGroup1
    uint8_t *p0 = pack.data() + kPage;
    const uint64_t raw0 = (1ULL << 63) | (1ULL << 52) | (1ULL << 51) | (1ULL << 50) |
                          (0x1234ULL << 34) | kSharedTextTarget1;
    const uint64_t raw1 = (1ULL << 52) | kSharedTextTarget2;
    const uint64_t raw2 = (1ULL << 52) | kPrivTargetInGroup2;
    const uint64_t raw3 = (1ULL << 63) | (1ULL << 50) | (0x5678ULL << 34) | kPrivTargetInGroup1;
    PutU64(p0 + 0, raw0);
    PutU64(p0 + 8, raw1);
    PutU64(p0 + 16, raw2);
    PutU64(p0 + 24, raw3);

    // Populate Mapping 1 page (file offset 2 * kPage):
    //   +0: auth=0, next=0 -> SharedTextTarget1
    //   +0x100: sentinel marker 0xCAFEBABE11223344
    uint8_t *p1 = pack.data() + 2 * kPage;
    PutU64(p1 + 0, kSharedTextTarget1);
    PutU64(p1 + 0x100, 0xCAFEBABE11223344ULL);

    // Slide starts (1 entry per 16 KiB page, start offset = 0) and CRCs
    PutU16(pack.data() + m0StartsOff, 0);
    PutU32(pack.data() + m0CrcOff, TestCrc32(p0, kPage));
    PutU16(pack.data() + m1StartsOff, 0);
    PutU32(pack.data() + m1CrcOff, TestCrc32(p1, kPage));

    // Write 2 mapping descriptors (80 bytes each) starting at offset 64
    auto writeMapping = [&](size_t idx, uint64_t start, uint64_t dataOff, uint64_t startsOff, uint64_t crcOff) {
        uint8_t *m = pack.data() + 64 + idx * 80;
        PutU64(m + 0, start);
        PutU64(m + 8, kPage);
        PutU64(m + 16, dataOff);
        PutU64(m + 24, 0x303ULL); // initial RW (3 << 8) | max RW (3)
        PutU64(m + 32, kPage);    // slidePage = 16 KiB
        PutU64(m + 40, kPreferred); // valueAdd = preferred
        PutU64(m + 48, startsOff);
        PutU64(m + 56, 1);        // startsCount = 1
        PutU64(m + 64, crcOff);
        PutU64(m + 72, 0);
    };
    writeMapping(0, kGroup1Start, kPage, m0StartsOff, m0CrcOff);
    writeMapping(1, kGroup2Start, 2 * kPage, m1StartsOff, m1CrcOff);

    // Header (64 bytes)
    std::memcpy(pack.data(), "HMDATA01", 8);
    std::memcpy(pack.data() + 8, uuid, 16);
    PutU64(pack.data() + 24, kPreferred);
    PutU64(pack.data() + 32, kSpan);
    PutU64(pack.data() + 40, 2); // mapping count
    PutU64(pack.data() + 48, fileSize);
    PutU32(pack.data() + 56, kPage); // metadataSize
    PutU32(pack.data() + 60, TestCrc32(pack.data() + 64, kPage - 64));

    const std::string packPath = "/tmp/hm_dual_domain_test_" + std::to_string(getpid()) + ".pack";
    {
        std::ofstream ofs(packPath, std::ios::binary);
        ofs.write(reinterpret_cast<const char *>(pack.data()), static_cast<std::streamsize>(pack.size()));
    }

    // Allocate ONE global immutable shared __TEXT base
    void *sharedTextMem = mmap(nullptr, kSpan, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    assert(sharedTextMem != MAP_FAILED);
    auto *sharedTextBase = static_cast<uint8_t *>(sharedTextMem);

    // Spawn 160 concurrent virtual processes (>150), each with its own compact private __DATA slot
    constexpr size_t kConcurrentProcs = 160;
    std::vector<HmSharedTextDataSlot> slots(kConcurrentProcs);
    std::vector<std::unique_ptr<HmDataPager>> pagers(kConcurrentProcs);

    std::vector<HmSharedTextRange> privRanges = {
        {kGroup1Start, kGroup1Start + kPage, 0, true},
        {kGroup2Start, kGroup2Start + kPage, kPage, true},
    };

    for (size_t i = 0; i < kConcurrentProcs; ++i) {
        assert(hm_acquire_shared_text_data_slot(kPrivateSlotBytes, kPreferred + kGroup1Start, slots[i]));
        auto *privBase = static_cast<uint8_t *>(slots[i].base);

        pagers[i] = std::make_unique<HmDataPager>();
        assert(pagers[i]->Open(packPath.c_str(), sharedTextBase, kSpan, uuid, TestDualDomainSigner, kPreferred));

        HmSharedTextDomainConfig cfg {};
        cfg.sharedTextBase = sharedTextBase;
        cfg.privateDataBase = privBase;
        cfg.privateDataSize = slots[i].size;
        cfg.nominalDataOffset = kGroup1Start;
        cfg.privateDataRanges = privRanges;
        assert(pagers[i]->ConfigureSharedText(cfg));
        assert(pagers[i]->IsSharedTextMode());
        assert(pagers[i]->ReserveUnloaded(/*legacy=*/false));

        // Fault group 1 and group 2 inside this virtual process's private slot
        const uint64_t g1Addr = reinterpret_cast<uintptr_t>(privBase);
        const uint64_t g2Addr = reinterpret_cast<uintptr_t>(privBase + kPage);
        assert(pagers[i]->Contains(g1Addr, kPage));
        assert(pagers[i]->Contains(g2Addr, kPage));
        assert(pagers[i]->Fault(g1Addr));
        assert(pagers[i]->Fault(g2Addr));

        // Verify dual-domain rebasing:
        // 1. SharedText PAC-signed pointer -> global sharedTextBase + kSharedTextTarget1
        const uint64_t expPtr0 = TestDualDomainSigner(
            reinterpret_cast<uintptr_t>(sharedTextBase) + kSharedTextTarget1,
            (g1Addr & 0x0000ffffffffffffULL) | (0x1234ULL << 48), 2);
        assert(GetU64(privBase + 0) == expPtr0);

        // 2. SharedText non-PAC pointer -> global sharedTextBase + kSharedTextTarget2
        assert(GetU64(privBase + 8) == reinterpret_cast<uintptr_t>(sharedTextBase) + kSharedTextTarget2);

        // 3. Cross-group PrivateData pointer -> THIS process's privBase + kPage + 0x100
        assert(GetU64(privBase + 16) == g2Addr + 0x100ULL);

        // 4. Intra-group PAC-signed PrivateData pointer -> THIS process's privBase + 0x040
        const uint64_t expPtr3 = TestDualDomainSigner(
            g1Addr + 0x040ULL,
            ((g1Addr + 24) & 0x0000ffffffffffffULL) | (0x5678ULL << 48), 0);
        assert(GetU64(privBase + 24) == expPtr3);

        // 5. Group 2 SharedText pointer + clean data marker
        assert(GetU64(privBase + kPage + 0) == reinterpret_cast<uintptr_t>(sharedTextBase) + kSharedTextTarget1);
        assert(GetU64(privBase + kPage + 0x100) == 0xCAFEBABE11223344ULL);

        // Write unique per-process mutation into private slot
        PutU64(privBase + kPage + 0x108, 0xD00D000000000000ULL | static_cast<uint64_t>(i));
    }

    // Verify zero cross-process corruption across all 160 concurrent private data slots
    for (size_t i = 0; i < kConcurrentProcs; ++i) {
        auto *privBase = static_cast<uint8_t *>(slots[i].base);
        assert(GetU64(privBase + kPage + 0x108) == (0xD00D000000000000ULL | static_cast<uint64_t>(i)));
        assert(GetU64(privBase + 16) == reinterpret_cast<uintptr_t>(privBase + kPage + 0x100));
    }

    const auto cap = hm_query_va_slot_capacity();
    assert(cap.sharedTextActive);
    assert(cap.maxSlots == 512);
    assert(cap.sharedTextDataSlotsAllocated == kConcurrentProcs);

    for (size_t i = 0; i < kConcurrentProcs; ++i) {
        pagers[i]->Reset();
        hm_release_shared_text_data_slot(slots[i]);
    }
    munmap(sharedTextBase, kSpan);
    unlink(packPath.c_str());

    std::printf("[PASS] Dual-domain DataPager rebasing across %zu concurrent private slots (1 global SharedText)\n",
                kConcurrentProcs);
}

} // namespace

int main() {
    TestSharedTextPrivateDataSlotsBreak60Limit();
    TestSharedTextLayoutJsonParserAndLegacyFallback();
    TestDualDomainRebasingAnd160ConcurrentPrivateSlots();
    TestVThreadPoolCooperativeFibersAndParkWake();
    TestSharedTimerWheel();
    std::printf("ALL NATIVE VTHREAD_POOL & SHARED_TEXT_SLOT TESTS PASSED!\n");
    return 0;
}
