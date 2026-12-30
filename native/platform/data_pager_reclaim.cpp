#include "data_pager_internal.h"
#include <algorithm>
#include <chrono>
#include <fcntl.h>
#if __has_include(<malloc.h>)
#include <malloc.h>
#endif
#include <sys/mman.h>
#if defined(__linux__) || defined(__OHOS__)
#include <sys/prctl.h>
#endif
#include <sys/resource.h>
#include <thread>
#include <unistd.h>

namespace harmonios::data_pager_internal {

std::atomic<uint64_t> gBgReclaimedBytes {0};
std::atomic<uint64_t> gBgReclaimRounds {0};
std::atomic<uint64_t> gBgReclaimLastMs {0};
std::atomic<uint64_t> gExecTrimRuns {0};
std::atomic<uint64_t> gReclaimQuietUntilMs {0};

} // namespace harmonios::data_pager_internal

namespace {

std::mutex gReclaimThreadMutex;
std::thread gReclaimThread;
std::atomic<bool> gReclaimStop {false};
std::atomic<bool> gReclaimRunning {false};

} // namespace

using namespace harmonios::data_pager_internal;

void HmDataPager::WaitReclaimIdle() {
    while (inReclaim_.load(std::memory_order_acquire) > 0) {
        std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
}

size_t HmDataPager::ReclaimPagesBg(int advice, size_t maxBytes, bool allowSync, bool &completedSweep) {
    completedSweep = false;
    if (closing_.load(std::memory_order_acquire) || !base_ || maxBytes == 0 || timeSharedMode_) return 0;

    std::vector<ReclaimRun> runs;
    int backingFdLocal = -1;
    bool isTempFileLocal = false;
    {
        while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
            asm volatile("yield" ::: "memory");
#endif
        }
        struct Unlock {
            std::atomic_flag &flag;
            ~Unlock() { flag.clear(std::memory_order_release); }
        } unlock {lock_};

        if (closing_.load(std::memory_order_acquire) || !base_) return 0;
        backingFdLocal = backingFd_;
        isTempFileLocal = backingIsTempFile_;
        size_t plannedBytes = 0;

        const size_t numMappings = mappings_.size();
        if (reclaimMappingCursor_ >= numMappings) {
            reclaimMappingCursor_ = 0;
        }
        size_t mIdx = reclaimMappingCursor_;
        for (; mIdx < numMappings; ++mIdx) {
            const auto &m = mappings_[mIdx];
            const size_t total = m.loaded.size();
            if (total == 0) continue;

            bool allRoZeroRebase = (m.slidePage == 0);
            if (allRoZeroRebase) {
                bool anyLoaded = false;
                for (size_t i = 0; i < total; ++i) {
                    if ((m.permissions[i] & PROT_WRITE) != 0 || m.loaded[i] == 3) {
                        allRoZeroRebase = false;
                        break;
                    }
                    if (m.loaded[i] == 2) anyLoaded = true;
                }
                if (allRoZeroRebase && anyLoaded) {
                    runs.push_back({base_ + m.start, static_cast<size_t>(m.size), true});
                    continue;
                }
            }

            if (plannedBytes >= maxBytes) break;
            size_t i = 0;
            while (i < total && plannedBytes < maxBytes) {
                while (i < total && m.loaded[i] != 2) ++i;
                if (i >= total) break;
                const size_t runStart = i;
                while (i < total && m.loaded[i] == 2) ++i;
                const size_t runBytes = (i - runStart) * PAGE;
                runs.push_back({base_ + m.start + runStart * PAGE, runBytes, false});
                plannedBytes += runBytes;
            }
            if (plannedBytes >= maxBytes) {
                ++mIdx;
                break;
            }
        }
        if (mIdx >= numMappings) {
            reclaimMappingCursor_ = 0;
            completedSweep = true;
        } else {
            reclaimMappingCursor_ = mIdx;
            completedSweep = false;
        }
    }

    if (runs.empty()) return 0;

    // For regular temporary file backing, always flush dirty pages to disk before
    // MADV_PAGEOUT: writable MAP_SHARED __DATA pages can be dirtied directly by
    // guest stores without triggering Fault(), and clean file pages evict
    // immediately without consuming Swap.
    if (allowSync && isTempFileLocal && backingFdLocal >= 0 &&
        !closing_.load(std::memory_order_acquire)) {
        dirtySinceSync_.store(false, std::memory_order_release);
#if defined(__APPLE__)
        (void)fsync(backingFdLocal);
#else
        (void)fdatasync(backingFdLocal);
#endif
    }

    size_t advisedBytes = 0;
    constexpr size_t kSliceBytes = 1024 * 1024; // 1 MiB slices
    for (const auto &run : runs) {
        if (closing_.load(std::memory_order_acquire) || advisedBytes >= maxBytes) break;
        if (run.zeroRebaseRo) {
            // Clean zero-rebase read-only file mapping: MADV_DONTNEED is 100%
            // kernel-safe (no EFAULT, no swap, drops duplicate PTE accounting).
            // Does not consume the MADV_PAGEOUT I/O budget.
            (void)madvise(run.addr, run.len, MADV_DONTNEED);
            continue;
        }
        size_t off = 0;
        while (off < run.len && advisedBytes < maxBytes &&
               !closing_.load(std::memory_order_acquire)) {
            const size_t chunk = std::min({kSliceBytes, run.len - off, maxBytes - advisedBytes});
            (void)madvise(run.addr + off, chunk, advice);
            off += chunk;
            advisedBytes += chunk;
        }
    }
#if defined(POSIX_FADV_DONTNEED)
    if (allowSync && isTempFileLocal && backingFdLocal >= 0 && advisedBytes > 0 &&
        !closing_.load(std::memory_order_acquire)) {
        (void)posix_fadvise(backingFdLocal, 0, 0, POSIX_FADV_DONTNEED);
    }
#endif
    // P1-2: For idle background processes, trim duplicate read-only file-backed
    // libhm_ioscache.so PTEs via MADV_DONTNEED (zaps only this daemon's PTEs
    // without evicting the shared kernel page cache used by foreground procs).
    if (!isForeground_.load(std::memory_order_relaxed) && advice == MADV_PAGEOUT &&
        !closing_.load(std::memory_order_acquire)) {
        const uint64_t nowSec = MonotonicSec();
        const uint64_t lastTrim = lastExecTrimSec_.load(std::memory_order_relaxed);
        if (lastTrim == 0 || (nowSec >= lastTrim && (nowSec - lastTrim) >= 15)) {
            std::vector<std::pair<uint64_t, uint64_t>> execSnapshot;
            {
                while (lock_.test_and_set(std::memory_order_acquire)) {
#if defined(__aarch64__)
                    asm volatile("yield" ::: "memory");
#endif
                }
                execSnapshot = execRanges_;
                lock_.clear(std::memory_order_release);
            }
            if (!execSnapshot.empty()) {
                for (const auto &[addr, len] : execSnapshot) {
                    if (closing_.load(std::memory_order_acquire)) break;
                    (void)madvise(reinterpret_cast<void *>(addr), static_cast<size_t>(len), MADV_DONTNEED);
                }
                lastExecTrimSec_.store(nowSec, std::memory_order_relaxed);
                gExecTrimRuns.fetch_add(1, std::memory_order_relaxed);
            }
        }
    }
    return advisedBytes;
}

void HmDataPager::ReclaimGlobalIfNeeded(size_t /*targetVmaLimit*/, uint64_t /*targetVmRssMb*/) {
    // Reclaim is now handled asynchronously by the dedicated low-priority
    // background memory manager thread (StartReclaimThread) so SIGSEGV,
    // spawn, render, and IPC hot paths are never stalled.
}

uint64_t HmDataPager::ReclaimRssEmergency(uint64_t targetVmRssMb) {
    const uint64_t startRss = CurrentVmRssMb();
    if (startRss <= targetVmRssMb) return startRss;
    static std::atomic_flag s_emergencyInFlight = ATOMIC_FLAG_INIT;
    if (s_emergencyInFlight.test_and_set(std::memory_order_acq_rel)) {
        return startRss;
    }
    struct Guard {
        std::atomic_flag &f;
        ~Guard() { f.clear(std::memory_order_release); }
    } guard {s_emergencyInFlight};
    const auto t0 = std::chrono::steady_clock::now();
    std::vector<HmDataPager *> targets;
    {
        std::lock_guard<std::mutex> lock(gPagersMutex);
        targets.reserve(gActivePagers.size());
        for (HmDataPager *p : gActivePagers) {
            if (!p || p->closing_.load(std::memory_order_acquire)) continue;
            if (p->isForeground_.load(std::memory_order_relaxed)) continue;
            p->inReclaim_.fetch_add(1, std::memory_order_acq_rel);
            targets.push_back(p);
        }
    }
    size_t procsDone = 0;
    uint64_t curRss = startRss;
    for (HmDataPager *p : targets) {
        if (curRss > targetVmRssMb && !gReclaimStop.load(std::memory_order_acquire)) {
            bool completed = false;
            const size_t got = p->ReclaimPagesBg(MADV_PAGEOUT, 256ULL * 1024 * 1024, true, completed);
            if (got > 0) {
                ++procsDone;
                curRss = CurrentVmRssMb();
            }
        }
        p->inReclaim_.fetch_sub(1, std::memory_order_acq_rel);
    }
    const auto dtMs = static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::steady_clock::now() - t0).count());
    const uint64_t curAvail = CurrentMemAvailMb();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
        "EmergencyReclaim: VmRSS=%{public}llu->%{public}lluMB avail=%{public}lluMB procs=%{public}zu time=%{public}llums",
        (unsigned long long)startRss, (unsigned long long)curRss,
        (unsigned long long)curAvail, procsDone,
        (unsigned long long)dtMs);
    return curRss;
}

void HmDataPager::StartReclaimThread() {
    std::lock_guard<std::mutex> lock(gReclaimThreadMutex);
    if (gReclaimRunning.load(std::memory_order_acquire)) return;
    gReclaimStop.store(false, std::memory_order_release);
    gReclaimRunning.store(true, std::memory_order_release);
    gReclaimThread = std::thread([]() {
        (void)setpriority(PRIO_PROCESS, 0, 19);
#if defined(__linux__) || defined(__OHOS__)
        prctl(PR_SET_NAME, "hm:reclaim", 0, 0, 0);
#endif
        size_t rrCursor = 0;
        int64_t prevMajFlt = 0;
        uint64_t prevTickMs = MonotonicMs();
        struct rusage ruInit {};
        if (getrusage(RUSAGE_SELF, &ruInit) == 0) {
            prevMajFlt = ruInit.ru_majflt;
        }
        // Let boot finish (including SpringBoard post-launch asset init) without
        // contending on mmap_lock / zRAM swap, unless host memory is genuinely tight
        // (MemAvailable <= 1536 MB or VmRSS >= 5600 MB).
        for (int i = 0; i < 150 && !gReclaimStop.load(std::memory_order_acquire); ++i) {
            if (i >= 15 && (i % 5) == 0) {
                const uint64_t bootRss = HmDataPager::CurrentVmRssMb();
                const uint64_t bootAvail = HmDataPager::CurrentMemAvailMb();
                if ((bootAvail > 0 && bootAvail <= 1536) || bootRss >= 5600) break;
            }
            std::this_thread::sleep_for(std::chrono::milliseconds(200));
        }
        while (!gReclaimStop.load(std::memory_order_acquire)) {
            const uint64_t rssNow = HmDataPager::CurrentVmRssMb();
            const int sleepSteps = (rssNow >= kReclaimEmergencyRssMb) ? 2 : (rssNow >= 2300 ? 3 : 8);
            for (int i = 0; i < sleepSteps && !gReclaimStop.load(std::memory_order_acquire); ++i) {
                std::this_thread::sleep_for(std::chrono::milliseconds(200));
            }
            if (gReclaimStop.load(std::memory_order_acquire)) break;
            HmDataPager::RunReclaimTick(rrCursor, prevMajFlt, prevTickMs);
        }
        gReclaimRunning.store(false, std::memory_order_release);
    });
}

void HmDataPager::StopReclaimThread() {
    std::thread toJoin;
    {
        std::lock_guard<std::mutex> lock(gReclaimThreadMutex);
        gReclaimStop.store(true, std::memory_order_release);
        if (gReclaimThread.joinable()) {
            toJoin = std::move(gReclaimThread);
        }
    }
    if (toJoin.joinable()) {
        toJoin.join();
    }
}

void HmDataPager::NotifyUserInteraction(uint64_t quietMs) {
    const uint64_t until = MonotonicMs() + quietMs;
    uint64_t cur = gReclaimQuietUntilMs.load(std::memory_order_relaxed);
    while (until > cur && !gReclaimQuietUntilMs.compare_exchange_weak(cur, until, std::memory_order_relaxed)) {
    }
}

bool HmDataPager::IsInInteractionQuietWindow() {
    return MonotonicMs() < gReclaimQuietUntilMs.load(std::memory_order_relaxed);
}

void HmDataPager::RunReclaimTick(size_t &rrCursor, int64_t &prevMajFlt, uint64_t &prevTickMs) {
    const HmPagerGlobalConfig cfg = HmDataPager::GetGlobalConfig();
    if (cfg.reclaimMode == HmPagerReclaimMode::None) return;
    const uint64_t vmRssMb = ParseProcKb("/proc/self/status", "VmRSS:") / 1024;
    const bool rssEmergency = vmRssMb >= kReclaimEmergencyRssMb;
    if (!rssEmergency && MonotonicMs() < gReclaimQuietUntilMs.load(std::memory_order_relaxed)) return;

    const uint64_t nowMs = MonotonicMs();
    const uint64_t nowSec = nowMs / 1000;

    uint64_t majFltPerSec = 0;
    struct rusage ru {};
    if (getrusage(RUSAGE_SELF, &ru) == 0) {
        majFltPerSec = ReclaimMajorFaultsPerSec(prevMajFlt, ru.ru_majflt, prevTickMs, nowMs);
        prevMajFlt = ru.ru_majflt;
        prevTickMs = nowMs;
    }

    const uint64_t memAvailMb = ParseProcKb("/proc/meminfo", "MemAvailable:") / 1024;
    static std::atomic<uint64_t> s_cachedPssMb {0};
    static std::atomic<uint64_t> s_pssSampleSec {0};
    uint64_t pssMb = s_cachedPssMb.load(std::memory_order_relaxed);
    // smaps_rollup walks the process's page tables. With tens of thousands
    // of guest VMAs it can take hundreds of milliseconds, so polling it every
    // few reclaim ticks burns more CPU than the advice itself. RSS, fault
    // rate and MemAvailable still refresh every tick; only the PSS input is
    // sampled at a bounded age.
    constexpr uint64_t kPssRefreshIntervalSec = 15;
    const uint64_t pssSampleSec = s_pssSampleSec.load(std::memory_order_relaxed);
    if (pssMb == 0 || nowSec < pssSampleSec ||
        nowSec - pssSampleSec >= kPssRefreshIntervalSec) {
        pssMb = ParseProcKb("/proc/self/smaps_rollup", "Pss:") / 1024;
        if (pssMb > 0) {
            s_cachedPssMb.store(pssMb, std::memory_order_relaxed);
            s_pssSampleSec.store(nowSec, std::memory_order_relaxed);
        }
    }
    const uint64_t effectivePssMb = pssMb > 0 ? pssMb : vmRssMb;

    const HmReclaimPlan plan = EvaluateReclaimPlan(
        vmRssMb, effectivePssMb, memAvailMb, cfg.reclaimMode, cfg.reclaimBudgetMb, cfg.coldIdleSec, majFltPerSec);
    if (plan.skip) return;
    const int pressure = plan.pressure;
    const uint64_t budgetMb = plan.budgetMb;
    const uint64_t idleThreshold = plan.idleThresholdSec;

    const int bgAdvice = (cfg.reclaimMode == HmPagerReclaimMode::Cold) ? MADV_COLD : MADV_PAGEOUT;
    const bool bgSync = (bgAdvice == MADV_PAGEOUT);
    size_t remainingBytes = static_cast<size_t>(budgetMb) * 1024ULL * 1024ULL;
    const size_t maxTargets = rssEmergency ? 32 : 12;

    struct Target {
        HmDataPager *pager;
        int advice;
        bool sync;
    };
    std::vector<Target> targets;
    {
        std::lock_guard<std::mutex> lock(gPagersMutex);
        const size_t n = gActivePagers.size();
        if (n == 0) return;
        if (rrCursor >= n) rrCursor = 0;
        size_t scanned = 0;
        while (scanned < n && targets.size() < maxTargets) {
            HmDataPager *p = gActivePagers[rrCursor];
            rrCursor = (rrCursor + 1) % n;
            ++scanned;
            if (!p || p->closing_.load(std::memory_order_acquire)) continue;
            const bool isProt = p->isForeground_.load(std::memory_order_relaxed);
            const uint64_t lastFault = p->lastFaultSec_.load(std::memory_order_relaxed);
            const uint64_t lastRec = p->lastReclaimedSec_.load(std::memory_order_relaxed);
            const uint64_t idleSec = (lastFault > 0 && nowSec >= lastFault) ? (nowSec - lastFault) : 0;

            if (isProt) {
                // Never touch foreground/SpringBoard/backboardd except in
                // RSS emergency (>= 2.95 GB); then page out clean/flushable pages.
                if (!rssEmergency) continue;
                if (idleSec < 4) continue;
                if (lastRec > 0 && (nowSec - lastRec) < 8) continue;
                p->inReclaim_.fetch_add(1, std::memory_order_acq_rel);
                const bool usePageout = cfg.reclaimMode != HmPagerReclaimMode::Cold;
                targets.push_back({p, usePageout ? MADV_PAGEOUT : MADV_COLD, usePageout});
            } else {
                if (idleSec < idleThreshold) continue;
                if (lastRec > 0 && lastFault <= lastRec && (nowSec - lastRec) < plan.minRecIntervalSec) continue;
                p->inReclaim_.fetch_add(1, std::memory_order_acq_rel);
                targets.push_back({p, bgAdvice, bgSync});
            }
        }
    }

    if (targets.empty()) return;
    const auto t0 = std::chrono::steady_clock::now();
    size_t reclaimedBytes = 0;
    size_t procsDone = 0;
    for (const auto &t : targets) {
        if (remainingBytes > 0 && !gReclaimStop.load(std::memory_order_acquire) &&
            (rssEmergency || MonotonicMs() >= gReclaimQuietUntilMs.load(std::memory_order_relaxed))) {
            bool completedSweep = false;
            const size_t got = t.pager->ReclaimPagesBg(t.advice, remainingBytes, t.sync, completedSweep);
            if (completedSweep) {
                t.pager->lastReclaimedSec_.store(nowSec, std::memory_order_relaxed);
            }
            if (got > 0) {
                reclaimedBytes += got;
                ++procsDone;
                remainingBytes = (got < remainingBytes) ? (remainingBytes - got) : 0;
            }
        }
        t.pager->inReclaim_.fetch_sub(1, std::memory_order_acq_rel);
    }
    const auto dtMs = static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::milliseconds>(
            std::chrono::steady_clock::now() - t0).count());
    if (reclaimedBytes > 0) {
#if defined(M_FLUSH_THREAD_CACHE)
        if (pressure >= 1) {
            (void)mallopt(M_FLUSH_THREAD_CACHE, 0);
        }
#endif
        gBgReclaimedBytes.fetch_add(reclaimedBytes, std::memory_order_relaxed);
        const uint64_t rounds = gBgReclaimRounds.fetch_add(1, std::memory_order_relaxed) + 1;
        gBgReclaimLastMs.store(dtMs, std::memory_order_relaxed);
        if (rounds <= 5 || (rounds % 100) == 0) {
            const uint64_t endRss = ParseProcKb("/proc/self/status", "VmRSS:") / 1024;
            const uint64_t endAvail = ParseProcKb("/proc/meminfo", "MemAvailable:") / 1024;
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "BgReclaim#%{public}llu procs=%{public}zu advised=%{public}zuMB time=%{public}llums p=%{public}d majFlt/s=%{public}llu RSS=%{public}llu->%{public}lluMB MemAvail=%{public}llu->%{public}lluMB",
                static_cast<unsigned long long>(rounds), procsDone, reclaimedBytes >> 20,
                static_cast<unsigned long long>(dtMs), pressure,
                static_cast<unsigned long long>(majFltPerSec),
                static_cast<unsigned long long>(vmRssMb),
                static_cast<unsigned long long>(endRss),
                static_cast<unsigned long long>(memAvailMb),
                static_cast<unsigned long long>(endAvail));
        }
    }
}
