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

// Cooperative wait primitive for parking a virtual thread without blocking
// its underlying OS worker thread.
struct HmVThreadWaiter {
    std::mutex mu;
    HmVThreadFiber *waiter = nullptr;
    bool signaled = false;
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
    uint64_t totalTasksCompleted = 0;
};

// Global M:N virtual thread scheduler & shared OS worker pool.
// Upper layers (VPM, GuestWorkers, MachHub) remain transparent: virtual
// processes submit fibers or workqueue tasks and share a fixed pool of OS
// worker threads instead of spawning 10-24 OS threads per process.
class HmVThreadPool {
public:
    explicit HmVThreadPool(size_t osWorkers = 0, size_t stackBytes = 64 * 1024);
    ~HmVThreadPool();

    HmVThreadPool(const HmVThreadPool &) = delete;
    HmVThreadPool &operator=(const HmVThreadPool &) = delete;

    // Global process-wide pool instance (lazily initialized on first use).
    static HmVThreadPool &Global();

    // Feature gate (respects HM_VTHREAD_POOL=0/1; defaults to enabled in this branch).
    static bool IsEnabled();
    static void SetEnabled(bool enabled);

    // Returns the pthread_key_t slot used on macOS to pass per-vproc data_delta.
    static uint32_t DataDeltaTlsKey();

    // Spawn a cooperative ARM64 fiber virtual thread bound to an optional
    // per-process `dataDelta` (for Shared-TEXT AOT execution).
    bool SpawnFiber(VThreadPriority priority,
                    int64_t dataDelta,
                    uint64_t ownerPid,
                    std::function<void()> fn);

    // Submit a lightweight non-blocking or short-lived task (e.g. a single
    // workqueue turn or deferred cleanup) to the shared OS worker pool.
    void SubmitTask(VThreadPriority priority, std::function<void()> fn);

    // Schedule a one-shot callback on the single shared timer wheel thread
    // (replaces per-process diagnostic timeout std::threads).
    uint64_t ScheduleTimer(std::chrono::milliseconds delay, std::function<void()> cb);
    void CancelTimer(uint64_t timerId);

    // Cooperative operations callable ONLY from inside a running fiber.
    static void YieldCurrent();
    static void ParkCurrent(HmVThreadWaiter &waiter);
    static void Wake(HmVThreadWaiter &waiter);
    static uint64_t CurrentOwnerPid();
    static int64_t CurrentDataDelta();
    static bool InFiber();

    // Wait until all currently spawned fibers and submitted tasks finish.
    void Drain();
    void Shutdown();
    HmVThreadPoolStats Stats() const;

    // Internal entry invoked by vthread_switch.S trampoline.
    static void RunFiberEntry(HmVThreadFiber *fiber);

private:
    struct WorkItem {
        HmVThreadFiber *fiber = nullptr;
        std::function<void()> task;
    };
    struct TimerEntry {
        uint64_t id = 0;
        std::chrono::steady_clock::time_point deadline;
        std::function<void()> cb;
        bool canceled = false;
    };

    void WorkerLoop();
    void TimerLoop();
    void EnqueueFiber(HmVThreadFiber *fiber);
    void ReleaseFiber(HmVThreadFiber *fiber);

    size_t osWorkerCount_ = 0;
    HmVThreadStackArena stackArena_;

    mutable std::mutex rqMu_;
    std::condition_variable rqCv_;
    std::deque<WorkItem> interactiveQ_;
    std::deque<WorkItem> backgroundQ_;
    std::atomic<bool> stopping_ {false};
    std::atomic<size_t> activeItems_ {0};
    std::atomic<size_t> activeFibers_ {0};
    std::atomic<uint64_t> totalSwitches_ {0};
    std::atomic<uint64_t> totalTasksCompleted_ {0};

    std::mutex drainMu_;
    std::condition_variable drainCv_;

    std::vector<std::thread> workers_;

    // Shared timer wheel (1 OS thread for all virtual processes).
    std::mutex timerMu_;
    std::condition_variable timerCv_;
    std::vector<TimerEntry> timers_;
    uint64_t nextTimerId_ = 1;
    std::thread timerThread_;
};

} // namespace hm
