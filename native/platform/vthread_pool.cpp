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

std::atomic<int> gPoolEnabledFlag {-1}; // -1 = unset (check env, default true)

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
thread_local FiberPostAction tPostAction = FiberPostAction::None;
thread_local HmVThreadWaiter *tParkWaiter = nullptr;

inline void BindHostThreadDataDelta(int64_t delta) {
    pthread_setspecific(EnsureDataDeltaKey(), reinterpret_cast<void *>(static_cast<intptr_t>(delta)));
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
    workers_.reserve(osWorkerCount_);
    for (size_t i = 0; i < osWorkerCount_; ++i) {
        workers_.emplace_back([this]() { WorkerLoop(); });
    }
    timerThread_ = std::thread([this]() { TimerLoop(); });
}

HmVThreadPool::~HmVThreadPool() {
    Shutdown();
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

    auto *fiber = new HmVThreadFiber();
    fiber->pool = this;
    fiber->priority = priority;
    fiber->dataDelta = dataDelta;
    fiber->ownerPid = ownerPid;
    fiber->stackBase = stack;
    fiber->stackSize = stackArena_.StackBytes();
    fiber->fn = std::move(fn);

    const uintptr_t top = (reinterpret_cast<uintptr_t>(stack + fiber->stackSize) - 16) & ~0xFULL;
    fiber->ctx.sp = top;
    fiber->ctx.x19 = reinterpret_cast<uint64_t>(fiber);
    fiber->ctx.x30 = reinterpret_cast<uint64_t>(&hm_vthread_trampoline);

    activeItems_.fetch_add(1, std::memory_order_acq_rel);
    activeFibers_.fetch_add(1, std::memory_order_acq_rel);
    EnqueueFiber(fiber);
    return true;
#endif
}

void HmVThreadPool::SubmitTask(VThreadPriority priority, std::function<void()> fn) {
    if (stopping_.load(std::memory_order_acquire) || !fn) return;
    activeItems_.fetch_add(1, std::memory_order_acq_rel);
    {
        std::lock_guard<std::mutex> lk(rqMu_);
        WorkItem item;
        item.task = std::move(fn);
        if (priority == VThreadPriority::Interactive) {
            interactiveQ_.push_back(std::move(item));
        } else {
            backgroundQ_.push_back(std::move(item));
        }
    }
    rqCv_.notify_one();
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
    {
        std::lock_guard<std::mutex> lk(waiter.mu);
        if (waiter.signaled) {
            waiter.signaled = false;
            return;
        }
    }
    tCurrentFiber->pool->totalSwitches_.fetch_add(1, std::memory_order_relaxed);
    YieldFiberToWorker(FiberPostAction::ParkOnWaiter, &waiter);
}

void HmVThreadPool::Wake(HmVThreadWaiter &waiter) {
    HmVThreadFiber *toWake = nullptr;
    {
        std::lock_guard<std::mutex> lk(waiter.mu);
        if (waiter.waiter) {
            toWake = waiter.waiter;
            waiter.waiter = nullptr;
            waiter.signaled = false;
        } else {
            waiter.signaled = true;
        }
    }
    if (toWake && toWake->pool) {
        toWake->pool->EnqueueFiber(toWake);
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

void HmVThreadPool::EnqueueFiber(HmVThreadFiber *fiber) {
    if (!fiber) return;
    {
        std::lock_guard<std::mutex> lk(rqMu_);
        WorkItem item;
        item.fiber = fiber;
        if (fiber->priority == VThreadPriority::Interactive) {
            interactiveQ_.push_back(std::move(item));
        } else {
            backgroundQ_.push_back(std::move(item));
        }
    }
    rqCv_.notify_one();
}

void HmVThreadPool::ReleaseFiber(HmVThreadFiber *fiber) {
    if (!fiber) return;
    uint8_t *stack = fiber->stackBase;
    delete fiber;
    stackArena_.Release(stack);
    activeFibers_.fetch_sub(1, std::memory_order_acq_rel);
    totalTasksCompleted_.fetch_add(1, std::memory_order_relaxed);
    if (activeItems_.fetch_sub(1, std::memory_order_acq_rel) == 1) {
        std::lock_guard<std::mutex> lk(drainMu_);
        drainCv_.notify_all();
    }
}

void HmVThreadPool::WorkerLoop() {
#if defined(__linux__) || defined(__OHOS__)
    prctl(PR_SET_NAME, "hm:vthread", 0, 0, 0);
#endif
    for (;;) {
        WorkItem item;
        {
            std::unique_lock<std::mutex> lk(rqMu_);
            rqCv_.wait(lk, [this]() {
                return !interactiveQ_.empty() || !backgroundQ_.empty() ||
                       stopping_.load(std::memory_order_acquire);
            });
            if (interactiveQ_.empty() && backgroundQ_.empty() &&
                stopping_.load(std::memory_order_acquire)) {
                break;
            }
            if (!interactiveQ_.empty()) {
                item = std::move(interactiveQ_.front());
                interactiveQ_.pop_front();
            } else {
                item = std::move(backgroundQ_.front());
                backgroundQ_.pop_front();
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
            BindHostThreadDataDelta(0);

            if (fiber->finished.load(std::memory_order_acquire)) {
                ReleaseFiber(fiber);
            } else if (tPostAction == FiberPostAction::Requeue) {
                EnqueueFiber(fiber);
            } else if (tPostAction == FiberPostAction::ParkOnWaiter && tParkWaiter) {
                HmVThreadWaiter *w = tParkWaiter;
                tParkWaiter = nullptr;
                bool alreadySignaled = false;
                {
                    std::lock_guard<std::mutex> lk(w->mu);
                    if (w->signaled) {
                        w->signaled = false;
                        alreadySignaled = true;
                    } else {
                        w->waiter = fiber;
                    }
                }
                if (alreadySignaled) {
                    EnqueueFiber(fiber);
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
        std::lock_guard<std::mutex> lk(rqMu_);
    }
    rqCv_.notify_all();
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
    s.totalTasksCompleted = totalTasksCompleted_.load(std::memory_order_acquire);
    {
        std::lock_guard<std::mutex> lk(rqMu_);
        s.pendingInteractive = interactiveQ_.size();
        s.pendingBackground = backgroundQ_.size();
    }
    return s;
}

} // namespace hm
