#include "vthread_pool.h"

#include <pthread.h>
#include <sys/mman.h>
#include <algorithm>
#include <cstdlib>
#include <cstring>

#if defined(__linux__) || defined(__OHOS__)
#include <sys/prctl.h>
#endif

extern "C" {
#if defined(__aarch64__)
void hm_vthread_switch(hm::HmVThreadContext *from, hm::HmVThreadContext *to);
void hm_vthread_trampoline(void);
#endif
void hm_vthread_fiber_entry(hm::HmVThreadFiber *fiber) {
    hm::HmVThreadPool::RunFiberEntry(fiber);
}
}

namespace hm {

enum class FiberPostAction : uint8_t {
    None = 0,
    Requeue = 1,
    ParkOnWaiter = 2,
};

struct HmVThreadFiber {
    HmVThreadContext ctx {};
    HmVThreadPool *pool = nullptr;
    VThreadPriority priority = VThreadPriority::Background;
    int64_t dataDelta = 0;
    uint64_t ownerPid = 0;
    uint8_t *stackBase = nullptr;
    size_t stackSize = 0;
    std::function<void()> fn;
    std::atomic<bool> finished {false};
};

namespace {

std::atomic<int> gPoolEnabledFlag {-1};

pthread_key_t EnsureDataDeltaKey() {
    static pthread_key_t sKey = []() {
        pthread_key_t k {};
        pthread_key_create(&k, nullptr);
        return k;
    }();
    return sKey;
}

thread_local HmVThreadContext tWorkerCtx {};
thread_local HmVThreadFiber *tCurrentFiber = nullptr;
thread_local HmVThreadPool *tWorkerPool = nullptr;
thread_local size_t tWorkerIdx = SIZE_MAX;
thread_local int64_t tBoundDelta = INT64_MIN;
thread_local FiberPostAction tPostAction = FiberPostAction::None;
thread_local HmVThreadWaiter *tParkWaiter = nullptr;

// Fast inline TLS data_delta binding: skips writes when switching between
// threads of the same virtual process and avoids pthread_setspecific() overhead
// on macOS ARM64 by writing directly into the verified tpidrro_el0 TSD slot.
inline void BindHostThreadDataDelta(int64_t delta) {
    if (tBoundDelta == delta) return;
    tBoundDelta = delta;
    const pthread_key_t key = EnsureDataDeltaKey();
#if defined(__APPLE__) && defined(__aarch64__)
    uint64_t tpidrro = 0;
    asm volatile("mrs %0, tpidrro_el0" : "=r"(tpidrro));
    auto *slots = reinterpret_cast<int64_t *>(tpidrro & ~7ULL);
    slots[key] = delta;
#else
    pthread_setspecific(key, reinterpret_cast<void *>(static_cast<intptr_t>(delta)));
#endif
}

void YieldFiberToWorker(FiberPostAction action, HmVThreadWaiter *waiter = nullptr) {
#if defined(__aarch64__)
    HmVThreadFiber *fiber = tCurrentFiber;
    if (!fiber) return;
    tPostAction = action;
    tParkWaiter = waiter;
    hm_vthread_switch(&fiber->ctx, &tWorkerCtx);
#else
    (void)action;
    (void)waiter;
#endif
}

} // namespace

// ============================================================================
// HmVThreadStackArena
// ============================================================================
HmVThreadStackArena::HmVThreadStackArena(size_t stackBytes, size_t chunkSlots)
    : stackBytes_((stackBytes + 0x3FFFULL) & ~0x3FFFULL),
      chunkSlots_(std::max<size_t>(chunkSlots, 16)) {}

HmVThreadStackArena::~HmVThreadStackArena() {
    std::lock_guard<std::mutex> lk(mu_);
    for (const auto &c : chunks_) {
        if (c.base && c.base != MAP_FAILED) {
            munmap(c.base, c.bytes);
        }
    }
    chunks_.clear();
    freeList_.clear();
}

uint8_t *HmVThreadStackArena::Acquire() {
    std::lock_guard<std::mutex> lk(mu_);
    if (freeList_.empty()) {
        const size_t bytes = stackBytes_ * chunkSlots_;
        void *mem = mmap(nullptr, bytes, PROT_READ | PROT_WRITE,
                         MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        if (mem == MAP_FAILED) {
            return nullptr;
        }
        chunks_.push_back({mem, bytes});
        freeList_.reserve(freeList_.size() + chunkSlots_);
        auto *base = static_cast<uint8_t *>(mem);
        for (size_t i = 0; i < chunkSlots_; ++i) {
            freeList_.push_back(base + (chunkSlots_ - 1 - i) * stackBytes_);
        }
    }
    uint8_t *slot = freeList_.back();
    freeList_.pop_back();
    ++activeCount_;
    return slot;
}

void HmVThreadStackArena::Release(uint8_t *base) {
    if (!base) return;
    std::lock_guard<std::mutex> lk(mu_);
    freeList_.push_back(base);
    if (activeCount_ > 0) --activeCount_;
}

size_t HmVThreadStackArena::ChunkCount() const {
    std::lock_guard<std::mutex> lk(mu_);
    return chunks_.size();
}

size_t HmVThreadStackArena::ActiveStacks() const {
    std::lock_guard<std::mutex> lk(mu_);
    return activeCount_;
}

// ============================================================================
// HmVThreadPool
// ============================================================================
HmVThreadPool::HmVThreadPool(size_t osWorkers, size_t stackBytes)
    : stackArena_(stackBytes, 128) {
    (void)EnsureDataDeltaKey();
    if (osWorkers == 0) {
        if (const char *env = std::getenv("HM_VTHREAD_POOL_WORKERS")) {
            long parsed = std::strtol(env, nullptr, 10);
            if (parsed >= 1 && parsed <= 128) {
                osWorkers = static_cast<size_t>(parsed);
            }
        }
    }
    if (osWorkers == 0) {
        const unsigned hw = std::thread::hardware_concurrency();
        osWorkers = std::clamp<size_t>(hw ? static_cast<size_t>(hw) * 2 : 8, 8, 24);
    }
    osWorkerCount_ = osWorkers;
    lanes_.reserve(osWorkerCount_);
    for (size_t i = 0; i < osWorkerCount_; ++i) {
        lanes_.push_back(std::make_unique<WorkerLane>());
    }
    workers_.reserve(osWorkerCount_);
    for (size_t i = 0; i < osWorkerCount_; ++i) {
        workers_.emplace_back([this, i]() { WorkerLoop(i); });
    }
    timerThread_ = std::thread([this]() { TimerLoop(); });
}

HmVThreadPool::~HmVThreadPool() {
    Shutdown();
    std::lock_guard<std::mutex> lk(fiberPoolMu_);
    for (auto *f : freeFibers_) {
        delete f;
    }
    freeFibers_.clear();
}

HmVThreadPool &HmVThreadPool::Global() {
    static HmVThreadPool sGlobal;
    return sGlobal;
}

bool HmVThreadPool::IsEnabled() {
    int v = gPoolEnabledFlag.load(std::memory_order_acquire);
    if (v >= 0) return v != 0;
    const char *env = std::getenv("HM_VTHREAD_POOL");
    const bool enabled = !(env && (env[0] == '0' || std::strcmp(env, "false") == 0));
    gPoolEnabledFlag.store(enabled ? 1 : 0, std::memory_order_release);
    return enabled;
}

void HmVThreadPool::SetEnabled(bool enabled) {
    gPoolEnabledFlag.store(enabled ? 1 : 0, std::memory_order_release);
}

uint32_t HmVThreadPool::DataDeltaTlsKey() {
    return static_cast<uint32_t>(EnsureDataDeltaKey());
}

HmVThreadFiber *HmVThreadPool::AllocFiberObj() {
    {
        std::lock_guard<std::mutex> lk(fiberPoolMu_);
        if (!freeFibers_.empty()) {
            HmVThreadFiber *f = freeFibers_.back();
            freeFibers_.pop_back();
            return f;
        }
    }
    return new HmVThreadFiber();
}

bool HmVThreadPool::SpawnFiber(VThreadPriority priority,
                               int64_t dataDelta,
                               uint64_t ownerPid,
                               std::function<void()> fn) {
#if !defined(__aarch64__)
    (void)dataDelta;
    (void)ownerPid;
    SubmitTask(priority, std::move(fn));
    return true;
#else
    if (stopping_.load(std::memory_order_acquire) || !fn) return false;
    uint8_t *stack = stackArena_.Acquire();
    if (!stack) return false;

    HmVThreadFiber *fiber = AllocFiberObj();
    fiber->ctx = {};
    fiber->pool = this;
    fiber->priority = priority;
    fiber->dataDelta = dataDelta;
    fiber->ownerPid = ownerPid;
    fiber->stackBase = stack;
    fiber->stackSize = stackArena_.StackBytes();
    fiber->fn = std::move(fn);
    fiber->finished.store(false, std::memory_order_relaxed);

    const uintptr_t top = (reinterpret_cast<uintptr_t>(stack + fiber->stackSize) - 16) & ~0xFULL;
    fiber->ctx.sp = top;
    fiber->ctx.x19 = reinterpret_cast<uint64_t>(fiber);
    fiber->ctx.x30 = reinterpret_cast<uint64_t>(&hm_vthread_trampoline);

    activeItems_.fetch_add(1, std::memory_order_acq_rel);
    activeFibers_.fetch_add(1, std::memory_order_acq_rel);
    EnqueueFiber(fiber, false);
    return true;
#endif
}

void HmVThreadPool::SubmitTask(VThreadPriority priority, std::function<void()> fn) {
    if (stopping_.load(std::memory_order_acquire) || !fn) return;
    activeItems_.fetch_add(1, std::memory_order_acq_rel);
    WorkItem item;
    item.task = std::move(fn);
    if (tWorkerPool == this && tWorkerIdx < lanes_.size()) {
        auto &lane = *lanes_[tWorkerIdx];
        std::lock_guard<std::mutex> lk(lane.mu);
        if (priority == VThreadPriority::Interactive) {
            lane.interactiveQ.push_back(std::move(item));
        } else {
            lane.backgroundQ.push_back(std::move(item));
        }
    } else {
        std::lock_guard<std::mutex> lk(globalMu_);
        if (priority == VThreadPriority::Interactive) {
            globalInteractiveQ_.push_back(std::move(item));
        } else {
            globalBackgroundQ_.push_back(std::move(item));
        }
    }
    NotifyOneIfSleeping();
}

uint64_t HmVThreadPool::ScheduleTimer(std::chrono::milliseconds delay, std::function<void()> cb) {
    if (!cb || stopping_.load(std::memory_order_acquire)) return 0;
    const auto deadline = std::chrono::steady_clock::now() + delay;
    uint64_t id = 0;
    {
        std::lock_guard<std::mutex> lk(timerMu_);
        id = nextTimerId_++;
        timers_.push_back({id, deadline, std::move(cb), false});
    }
    timerCv_.notify_one();
    return id;
}

void HmVThreadPool::CancelTimer(uint64_t timerId) {
    if (timerId == 0) return;
    std::lock_guard<std::mutex> lk(timerMu_);
    for (auto &t : timers_) {
        if (t.id == timerId) {
            t.canceled = true;
            break;
        }
    }
}

void HmVThreadPool::YieldCurrent() {
    if (!tCurrentFiber) {
        std::this_thread::yield();
        return;
    }
    tCurrentFiber->pool->totalSwitches_.fetch_add(1, std::memory_order_relaxed);
    YieldFiberToWorker(FiberPostAction::Requeue);
}

void HmVThreadPool::ParkCurrent(HmVThreadWaiter &waiter) {
    if (!tCurrentFiber) return;
    // Fast lock-free check: if already signaled before park, consume and return immediately!
    uintptr_t expected = HmVThreadWaiter::kSignaled;
    if (waiter.state.compare_exchange_strong(
            expected, HmVThreadWaiter::kEmpty,
            std::memory_order_seq_cst, std::memory_order_relaxed)) {
        return;
    }
    tCurrentFiber->pool->totalSwitches_.fetch_add(1, std::memory_order_relaxed);
    YieldFiberToWorker(FiberPostAction::ParkOnWaiter, &waiter);
}

void HmVThreadPool::Wake(HmVThreadWaiter &waiter) {
    // seq_cst prevents ARM64 Store-Load reordering with the caller's condition store.
    uintptr_t cur = waiter.state.load(std::memory_order_seq_cst);
    for (;;) {
        if (cur == HmVThreadWaiter::kSignaled) {
            return;
        }
        if (cur == HmVThreadWaiter::kEmpty) {
            if (waiter.state.compare_exchange_weak(
                    cur, HmVThreadWaiter::kSignaled,
                    std::memory_order_seq_cst, std::memory_order_seq_cst)) {
                return;
            }
        } else {
            // A parked HmVThreadFiber* is waiting: claim it and wake with direct handoff!
            if (waiter.state.compare_exchange_weak(
                    cur, HmVThreadWaiter::kEmpty,
                    std::memory_order_seq_cst, std::memory_order_seq_cst)) {
                auto *fiber = reinterpret_cast<HmVThreadFiber *>(cur);
                if (fiber && fiber->pool) {
                    fiber->pool->EnqueueFiber(fiber, true);
                }
                return;
            }
        }
    }
}

uint64_t HmVThreadPool::CurrentOwnerPid() {
    return tCurrentFiber ? tCurrentFiber->ownerPid : 0;
}

int64_t HmVThreadPool::CurrentDataDelta() {
    return tCurrentFiber ? tCurrentFiber->dataDelta : 0;
}

bool HmVThreadPool::InFiber() {
    return tCurrentFiber != nullptr;
}

void HmVThreadPool::RunFiberEntry(HmVThreadFiber *fiber) {
    if (fiber && fiber->fn) {
        fiber->fn();
    }
    if (fiber) {
        fiber->finished.store(true, std::memory_order_release);
        fiber->pool->totalSwitches_.fetch_add(1, std::memory_order_relaxed);
    }
    YieldFiberToWorker(FiberPostAction::None);
}

inline void HmVThreadPool::NotifyOneIfSleeping() {
    if (sleepingWorkers_.load(std::memory_order_acquire) > 0) {
        std::lock_guard<std::mutex> lk(globalMu_);
        globalCv_.notify_one();
    }
}

void HmVThreadPool::EnqueueFiber(HmVThreadFiber *fiber, bool preferDirectHandoff) {
    if (!fiber) return;
    if (tWorkerPool == this && tWorkerIdx < lanes_.size()) {
        auto &lane = *lanes_[tWorkerIdx];
        if (preferDirectHandoff) {
            // Lock-free direct IPC handoff: place woken fiber into this core's
            // `runNext` slot for immediate cache-hot execution.
            HmVThreadFiber *prev = lane.runNext.exchange(fiber, std::memory_order_acq_rel);
            directHandoffs_.fetch_add(1, std::memory_order_relaxed);
            if (!prev) {
                return;
            }
            // Demote previous runNext into our local queue.
            fiber = prev;
        }
        {
            std::lock_guard<std::mutex> lk(lane.mu);
            WorkItem item;
            item.fiber = fiber;
            if (fiber->priority == VThreadPriority::Interactive) {
                lane.interactiveQ.push_back(std::move(item));
            } else {
                lane.backgroundQ.push_back(std::move(item));
            }
        }
        NotifyOneIfSleeping();
        return;
    }

    {
        std::lock_guard<std::mutex> lk(globalMu_);
        WorkItem item;
        item.fiber = fiber;
        if (fiber->priority == VThreadPriority::Interactive) {
            globalInteractiveQ_.push_back(std::move(item));
        } else {
            globalBackgroundQ_.push_back(std::move(item));
        }
    }
    NotifyOneIfSleeping();
}

bool HmVThreadPool::PopWork(size_t workerIdx, WorkItem &out) {
    auto &lane = *lanes_[workerIdx];

    // 1. Zero-lock fast path: direct handoff slot on this core.
    if (HmVThreadFiber *fast = lane.runNext.exchange(nullptr, std::memory_order_acq_rel)) {
        out.fiber = fast;
        return true;
    }

    // 2. Local run queue (Interactive before Background).
    {
        std::lock_guard<std::mutex> lk(lane.mu);
        if (!lane.interactiveQ.empty()) {
            out = std::move(lane.interactiveQ.front());
            lane.interactiveQ.pop_front();
            return true;
        }
        if (!lane.backgroundQ.empty()) {
            out = std::move(lane.backgroundQ.front());
            lane.backgroundQ.pop_front();
            return true;
        }
    }

    // 3. Batch-pull up to 16 items from the global queue (never nest locks!).
    {
        WorkItem batchBuf[15];
        size_t batchCount = 0;
        bool isInteractive = false;
        bool got = false;
        {
            std::lock_guard<std::mutex> lk(globalMu_);
            auto pullBatch = [&](std::deque<WorkItem> &src, bool interactive) -> bool {
                if (src.empty()) return false;
                out = std::move(src.front());
                src.pop_front();
                isInteractive = interactive;
                batchCount = std::min<size_t>(src.size(), 15);
                for (size_t i = 0; i < batchCount; ++i) {
                    batchBuf[i] = std::move(src.front());
                    src.pop_front();
                }
                return true;
            };
            got = pullBatch(globalInteractiveQ_, true) || pullBatch(globalBackgroundQ_, false);
        }
        if (got) {
            if (batchCount > 0) {
                std::lock_guard<std::mutex> llk(lane.mu);
                auto &dst = isInteractive ? lane.interactiveQ : lane.backgroundQ;
                for (size_t i = 0; i < batchCount; ++i) {
                    dst.push_back(std::move(batchBuf[i]));
                }
            }
            return true;
        }
    }

    // 4. Work stealing from sibling lanes (never nest locks -> zero AB-BA deadlock).
    const size_t n = lanes_.size();
    for (size_t offset = 1; offset < n; ++offset) {
        auto &victim = *lanes_[(workerIdx + offset) % n];
        if (HmVThreadFiber *vf = victim.runNext.exchange(nullptr, std::memory_order_acq_rel)) {
            out.fiber = vf;
            steals_.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
        WorkItem stolenBuf[15];
        size_t stolenCount = 0;
        bool isInteractive = false;
        bool got = false;
        {
            std::unique_lock<std::mutex> vlk(victim.mu, std::try_to_lock);
            if (!vlk.owns_lock()) continue;
            auto stealHalf = [&](std::deque<WorkItem> &src, bool interactive) -> bool {
                if (src.empty()) return false;
                out = std::move(src.back());
                src.pop_back();
                isInteractive = interactive;
                stolenCount = std::min<size_t>(src.size() / 2, 15);
                for (size_t i = 0; i < stolenCount; ++i) {
                    stolenBuf[i] = std::move(src.back());
                    src.pop_back();
                }
                return true;
            };
            got = stealHalf(victim.interactiveQ, true) || stealHalf(victim.backgroundQ, false);
        }
        if (got) {
            if (stolenCount > 0) {
                std::lock_guard<std::mutex> llk(lane.mu);
                auto &dst = isInteractive ? lane.interactiveQ : lane.backgroundQ;
                for (size_t i = 0; i < stolenCount; ++i) {
                    dst.push_back(std::move(stolenBuf[i]));
                }
            }
            steals_.fetch_add(1, std::memory_order_relaxed);
            return true;
        }
    }

    return false;
}

void HmVThreadPool::ReleaseFiber(HmVThreadFiber *fiber) {
    if (!fiber) return;
    uint8_t *stack = fiber->stackBase;
    fiber->fn = nullptr;
    fiber->stackBase = nullptr;
    {
        std::lock_guard<std::mutex> lk(fiberPoolMu_);
        if (freeFibers_.size() < 4096) {
            freeFibers_.push_back(fiber);
        } else {
            delete fiber;
        }
    }
    stackArena_.Release(stack);
    activeFibers_.fetch_sub(1, std::memory_order_acq_rel);
    totalTasksCompleted_.fetch_add(1, std::memory_order_relaxed);
    if (activeItems_.fetch_sub(1, std::memory_order_acq_rel) == 1) {
        std::lock_guard<std::mutex> lk(drainMu_);
        drainCv_.notify_all();
    }
}

void HmVThreadPool::WorkerLoop(size_t workerIdx) {
#if defined(__linux__) || defined(__OHOS__)
    prctl(PR_SET_NAME, "hm:vthread", 0, 0, 0);
#endif
    // Ensure this OS worker thread's TSD slot is initialized once before
    // fast-path direct writes in BindHostThreadDataDelta().
    pthread_setspecific(EnsureDataDeltaKey(), nullptr);
    tWorkerPool = this;
    tWorkerIdx = workerIdx;
    tBoundDelta = 0;

    for (;;) {
        WorkItem item;
        if (!PopWork(workerIdx, item)) {
            if (stopping_.load(std::memory_order_acquire) &&
                activeItems_.load(std::memory_order_acquire) == 0) {
                break;
            }
            sleepingWorkers_.fetch_add(1, std::memory_order_acq_rel);
            // Re-check once after publishing sleeping state to avoid missed wakeups.
            if (!PopWork(workerIdx, item)) {
                std::unique_lock<std::mutex> lk(globalMu_);
                if (globalInteractiveQ_.empty() && globalBackgroundQ_.empty() &&
                    !stopping_.load(std::memory_order_acquire)) {
                    globalCv_.wait_for(lk, std::chrono::microseconds(250));
                }
            }
            sleepingWorkers_.fetch_sub(1, std::memory_order_acq_rel);
            if (!item.fiber && !item.task) {
                continue;
            }
        }

        if (item.fiber) {
#if defined(__aarch64__)
            HmVThreadFiber *fiber = item.fiber;
            BindHostThreadDataDelta(fiber->dataDelta);
            tCurrentFiber = fiber;
            tPostAction = FiberPostAction::None;
            tParkWaiter = nullptr;

            hm_vthread_switch(&tWorkerCtx, &fiber->ctx);

            tCurrentFiber = nullptr;

            if (fiber->finished.load(std::memory_order_acquire)) {
                ReleaseFiber(fiber);
            } else if (tPostAction == FiberPostAction::Requeue) {
                EnqueueFiber(fiber, false);
            } else if (tPostAction == FiberPostAction::ParkOnWaiter && tParkWaiter) {
                HmVThreadWaiter *w = tParkWaiter;
                tParkWaiter = nullptr;
                // Lock-free post-switch park commit:
                // Try Empty -> fiber*. If a wake already raced in (Signaled),
                // consume Signaled -> Empty and immediately re-enqueue.
                uintptr_t expected = HmVThreadWaiter::kEmpty;
                if (!w->state.compare_exchange_strong(
                        expected, reinterpret_cast<uintptr_t>(fiber),
                        std::memory_order_seq_cst, std::memory_order_seq_cst)) {
                    if (expected == HmVThreadWaiter::kSignaled) {
                        w->state.compare_exchange_strong(
                            expected, HmVThreadWaiter::kEmpty,
                            std::memory_order_seq_cst, std::memory_order_relaxed);
                    }
                    EnqueueFiber(fiber, true);
                }
            }
#endif
        } else if (item.task) {
            item.task();
            totalTasksCompleted_.fetch_add(1, std::memory_order_relaxed);
            if (activeItems_.fetch_sub(1, std::memory_order_acq_rel) == 1) {
                std::lock_guard<std::mutex> lk(drainMu_);
                drainCv_.notify_all();
            }
        }
    }

    tWorkerPool = nullptr;
    tWorkerIdx = SIZE_MAX;
}

void HmVThreadPool::TimerLoop() {
#if defined(__linux__) || defined(__OHOS__)
    prctl(PR_SET_NAME, "hm:vtimer", 0, 0, 0);
#endif
    for (;;) {
        std::vector<std::function<void()>> due;
        {
            std::unique_lock<std::mutex> lk(timerMu_);
            if (stopping_.load(std::memory_order_acquire)) break;
            if (timers_.empty()) {
                timerCv_.wait(lk, [this]() {
                    return !timers_.empty() || stopping_.load(std::memory_order_acquire);
                });
                if (stopping_.load(std::memory_order_acquire)) break;
            } else {
                auto earliest = timers_[0].deadline;
                for (const auto &t : timers_) {
                    if (t.deadline < earliest) earliest = t.deadline;
                }
                timerCv_.wait_until(lk, earliest);
                if (stopping_.load(std::memory_order_acquire)) break;
            }
            const auto now = std::chrono::steady_clock::now();
            auto it = timers_.begin();
            while (it != timers_.end()) {
                if (it->canceled) {
                    it = timers_.erase(it);
                } else if (it->deadline <= now) {
                    due.push_back(std::move(it->cb));
                    it = timers_.erase(it);
                } else {
                    ++it;
                }
            }
        }
        for (auto &cb : due) {
            if (cb) cb();
        }
    }
}

void HmVThreadPool::Drain() {
    std::unique_lock<std::mutex> lk(drainMu_);
    drainCv_.wait(lk, [this]() {
        return activeItems_.load(std::memory_order_acquire) == 0;
    });
}

void HmVThreadPool::Shutdown() {
    if (stopping_.exchange(true, std::memory_order_acq_rel)) return;
    {
        std::lock_guard<std::mutex> lk(globalMu_);
    }
    globalCv_.notify_all();
    {
        std::lock_guard<std::mutex> lk(timerMu_);
    }
    timerCv_.notify_all();
    for (auto &w : workers_) {
        if (w.joinable()) w.join();
    }
    workers_.clear();
    if (timerThread_.joinable()) timerThread_.join();
}

HmVThreadPoolStats HmVThreadPool::Stats() const {
    HmVThreadPoolStats s;
    s.osWorkerCount = osWorkerCount_;
    s.activeFibers = activeFibers_.load(std::memory_order_acquire);
    s.stackArenaChunks = stackArena_.ChunkCount();
    s.totalSwitches = totalSwitches_.load(std::memory_order_acquire);
    s.directHandoffs = directHandoffs_.load(std::memory_order_acquire);
    s.steals = steals_.load(std::memory_order_acquire);
    s.totalTasksCompleted = totalTasksCompleted_.load(std::memory_order_acquire);
    {
        std::lock_guard<std::mutex> lk(globalMu_);
        s.pendingInteractive += globalInteractiveQ_.size();
        s.pendingBackground += globalBackgroundQ_.size();
    }
    for (const auto &lane : lanes_) {
        std::lock_guard<std::mutex> lk(lane->mu);
        s.pendingInteractive += lane->interactiveQ.size();
        s.pendingBackground += lane->backgroundQ.size();
    }
    return s;
}

} // namespace hm
