#pragma once

#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <memory>
#include <mutex>
#include <thread>
#include <vector>

namespace hm {

enum class VThreadPriority : uint8_t {
    Interactive = 0, // SpringBoard, backboardd, AssistiveTouch, foreground apps
    Background  = 1, // System daemons, extensions, background workers
};

struct alignas(16) HmVThreadContext {
    uint64_t x19 = 0, x20 = 0;
    uint64_t x21 = 0, x22 = 0;
    uint64_t x23 = 0, x24 = 0;
    uint64_t x25 = 0, x26 = 0;
    uint64_t x27 = 0, x28 = 0;
    uint64_t x29 = 0, x30 = 0;
    uint64_t sp = 0, reserved = 0;
    double d8 = 0, d9 = 0;
    double d10 = 0, d11 = 0;
    double d12 = 0, d13 = 0;
    double d14 = 0, d15 = 0;
};

struct HmVThreadFiber;

// 8-byte lock-free cooperative wait primitive (single atomic state word):
//   0        = Empty
//   1        = Signaled (wake arrived before park)
//   ptr >=16 = Parked HmVThreadFiber* waiting to be woken
struct HmVThreadWaiter {
    static constexpr uintptr_t kEmpty = 0;
    static constexpr uintptr_t kSignaled = 1;
    std::atomic<uintptr_t> state {kEmpty};
};

// Coalesced stack arena: packs many virtual thread stacks into large mmap
// chunks so VMA count remains O(1) even with thousands of concurrent vthreads.
class HmVThreadStackArena {
public:
    explicit HmVThreadStackArena(size_t stackBytes = 64 * 1024, size_t chunkSlots = 128);
    ~HmVThreadStackArena();

    HmVThreadStackArena(const HmVThreadStackArena &) = delete;
    HmVThreadStackArena &operator=(const HmVThreadStackArena &) = delete;

    uint8_t *Acquire();
    void Release(uint8_t *base);

    size_t StackBytes() const { return stackBytes_; }
    size_t ChunkCount() const;
    size_t ActiveStacks() const;

private:
    struct Chunk {
        void *base = nullptr;
        size_t bytes = 0;
    };

    size_t stackBytes_;
    size_t chunkSlots_;
    mutable std::mutex mu_;
    std::vector<Chunk> chunks_;
    std::vector<uint8_t *> freeList_;
    size_t activeCount_ = 0;
};

struct HmVThreadPoolStats {
    size_t osWorkerCount = 0;
    size_t activeFibers = 0;
    size_t pendingInteractive = 0;
    size_t pendingBackground = 0;
    size_t stackArenaChunks = 0;
    uint64_t totalSwitches = 0;
    uint64_t directHandoffs = 0;
    uint64_t steals = 0;
    uint64_t totalTasksCompleted = 0;
};

// Global M:N virtual thread scheduler & work-stealing OS worker pool.
// Features per-worker local run queues, lock-free direct IPC handoff
// (`runNext`), work stealing, 8-byte lock-free waiters, fiber object pooling,
// coalesced stack arena, and a single shared timer wheel thread.
class HmVThreadPool {
public:
    explicit HmVThreadPool(size_t osWorkers = 0, size_t stackBytes = 64 * 1024);
    ~HmVThreadPool();

    HmVThreadPool(const HmVThreadPool &) = delete;
    HmVThreadPool &operator=(const HmVThreadPool &) = delete;

    static HmVThreadPool &Global();
    static bool IsEnabled();
    static void SetEnabled(bool enabled);
    static uint32_t DataDeltaTlsKey();

    bool SpawnFiber(VThreadPriority priority,
                    int64_t dataDelta,
                    uint64_t ownerPid,
                    std::function<void()> fn);

    void SubmitTask(VThreadPriority priority, std::function<void()> fn);

    uint64_t ScheduleTimer(std::chrono::milliseconds delay, std::function<void()> cb);
    void CancelTimer(uint64_t timerId);

    // Cooperative operations callable ONLY from inside a running fiber.
    static void YieldCurrent();
    static void ParkCurrent(HmVThreadWaiter &waiter);
    static void Wake(HmVThreadWaiter &waiter);
    static uint64_t CurrentOwnerPid();
    static int64_t CurrentDataDelta();
    static bool InFiber();

    void Drain();
    void Shutdown();
    HmVThreadPoolStats Stats() const;

    static void RunFiberEntry(HmVThreadFiber *fiber);

private:
    struct WorkItem {
        HmVThreadFiber *fiber = nullptr;
        std::function<void()> task;
    };
    struct alignas(64) WorkerLane {
        std::mutex mu;
        std::deque<WorkItem> interactiveQ;
        std::deque<WorkItem> backgroundQ;
        // Single-slot lock-free fast path for direct IPC handoff on the same core.
        std::atomic<HmVThreadFiber *> runNext {nullptr};
    };
    struct TimerEntry {
        uint64_t id = 0;
        std::chrono::steady_clock::time_point deadline;
        std::function<void()> cb;
        bool canceled = false;
    };

    void WorkerLoop(size_t workerIdx);
    void TimerLoop();
    void EnqueueFiber(HmVThreadFiber *fiber, bool preferDirectHandoff);
    bool PopWork(size_t workerIdx, WorkItem &out);
    void NotifyOneIfSleeping();
    HmVThreadFiber *AllocFiberObj();
    void ReleaseFiber(HmVThreadFiber *fiber);

    size_t osWorkerCount_ = 0;
    HmVThreadStackArena stackArena_;

    std::vector<std::unique_ptr<WorkerLane>> lanes_;

    // Global overflow / external submission queues.
    mutable std::mutex globalMu_;
    std::condition_variable globalCv_;
    std::deque<WorkItem> globalInteractiveQ_;
    std::deque<WorkItem> globalBackgroundQ_;
    std::atomic<uint32_t> sleepingWorkers_ {0};

    // Pooled fiber descriptors to avoid heap allocator lock contention.
    std::mutex fiberPoolMu_;
    std::vector<HmVThreadFiber *> freeFibers_;

    std::atomic<bool> stopping_ {false};
    std::atomic<size_t> activeItems_ {0};
    std::atomic<size_t> activeFibers_ {0};
    std::atomic<uint64_t> totalSwitches_ {0};
    std::atomic<uint64_t> directHandoffs_ {0};
    std::atomic<uint64_t> steals_ {0};
    std::atomic<uint64_t> totalTasksCompleted_ {0};

    std::mutex drainMu_;
    std::condition_variable drainCv_;

    std::vector<std::thread> workers_;

    std::mutex timerMu_;
    std::condition_variable timerCv_;
    std::vector<TimerEntry> timers_;
    uint64_t nextTimerId_ = 1;
    std::thread timerThread_;
};

} // namespace hm
