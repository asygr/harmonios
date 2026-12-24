#include "signed_guest_view.h"
#include "vthread_pool.h"

#include <atomic>
#include <cassert>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <memory>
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

} // namespace

int main() {
    TestSharedTextPrivateDataSlotsBreak60Limit();
    TestVThreadPoolCooperativeFibersAndParkWake();
    TestSharedTimerWheel();
    std::printf("ALL NATIVE VTHREAD_POOL & SHARED_TEXT_SLOT TESTS PASSED!\n");
    return 0;
}
