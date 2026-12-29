#include "vpm_simulator_internal.h"
#include "execution_probe.h"
#include "guest_registry.h"
#include "harmony_surface.h"
#include "hm_log.h"
#include "vpm_hardware_bridge.h"
#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <sstream>
#include <thread>
#include <unistd.h>

namespace harmonios::vpm_sim {

std::string JsonEscape(const std::string &input)
{
    std::string out;
    out.reserve(input.size() + 16);
    for (unsigned char c : input) {
        switch (c) {
            case '"': out += "\\\""; break;
            case '\\': out += "\\\\"; break;
            case '\b': out += "\\b"; break;
            case '\f': out += "\\f"; break;
            case '\n': out += "\\n"; break;
            case '\r': out += "\\r"; break;
            case '\t': out += "\\t"; break;
            default:
                if (c < 0x20) {
                    char buf[8];
                    std::snprintf(buf, sizeof(buf), "\\u%04x", unsigned(c));
                    out += buf;
                } else {
                    out.push_back(static_cast<char>(c));
                }
        }
    }
    return out;
}

namespace {

struct PerfHudTracker {
    static constexpr size_t kRecentCap = 160;
    static constexpr size_t kHistBuckets = 28;
    static constexpr uint64_t kBucketNs = 500000000ULL; // 500 ms

    std::mutex mu;
    uint64_t recentTsNs[kRecentCap] {};
    uint32_t recentDtUs[kRecentCap] {};
    size_t recentHead = 0;
    size_t recentCount = 0;

    uint64_t histBucketId[kHistBuckets] {};
    uint16_t histFrames[kHistBuckets] {};

    uint64_t prevSampleNs = 0;
    uint64_t prevSysBusy = 0;
    uint64_t prevSysTotal = 0;
    bool prevSysValid = false;
    uint64_t prevProcCpuNs = 0;
    uint64_t prevDraws = 0;
    uint64_t prevPasses = 0;
    uint64_t prevGpuWorkUs = 0;
    uint64_t prevPresentUs = 0;
    uint64_t prevFrames = 0;
    std::atomic<uint64_t> totalPresentUs {0};
    double lastCpuPct = 0.0;
    double lastGpuPct = 0.0;
    uint64_t lastDrawsPerSec = 0;
    uint64_t lastPassesPerSec = 0;

    // Background async sampler for OH_HiDebug_GetSystemCpuUsage & OH_HiDebug_GetGraphicsMemory
    // (those IPC calls take ~5-15ms, so keep them off the UI/NAPI thread).
    std::atomic<uint64_t> lastPollNs {0};
    std::atomic<bool> bgStarted {false};
    std::atomic<int32_t> hidebugSysCpuX10 {-1};   // 0..1000 (tenths of a percent), -1 = unavailable
    std::atomic<uint32_t> hidebugGfxMemKb {0};
    std::atomic<uint32_t> hidebugAppPssKb {0};

    void EnsureBgSamplerStarted(uint64_t nowNs) {
        lastPollNs.store(nowNs, std::memory_order_relaxed);
        bool expected = false;
        if (!bgStarted.compare_exchange_strong(expected, true, std::memory_order_acq_rel)) {
            return;
        }
        std::thread([this]() {
            struct NativeMemInfoBuf {
                uint32_t pss;
                uint32_t vss;
                uint32_t rss;
                uint32_t rest[13];
            };
            using GetSysCpuFn = double (*)();
            using GetAppCpuFn = double (*)();
            using GetGfxMemFn = int32_t (*)(uint32_t *);
            using GetNativeMemFn = void (*)(NativeMemInfoBuf *);
            void *lib = dlopen("libohhidebug.so", RTLD_LAZY | RTLD_LOCAL);
            auto getSysCpu = lib ? reinterpret_cast<GetSysCpuFn>(dlsym(lib, "OH_HiDebug_GetSystemCpuUsage")) : nullptr;
            auto getAppCpu = lib ? reinterpret_cast<GetAppCpuFn>(dlsym(lib, "OH_HiDebug_GetAppCpuUsage")) : nullptr;
            auto getGfxMem = lib ? reinterpret_cast<GetGfxMemFn>(dlsym(lib, "OH_HiDebug_GetGraphicsMemory")) : nullptr;
            auto getNativeMem = lib ? reinterpret_cast<GetNativeMemFn>(dlsym(lib, "OH_HiDebug_GetAppNativeMemInfo")) : nullptr;
            uint32_t tick = 0;
            for (;;) {
                uint64_t curNs = 0;
                hm_guest_clock(nullptr, 0, &curNs);
                const uint64_t lastNs = lastPollNs.load(std::memory_order_relaxed);
                const bool active = (curNs >= lastNs) && ((curNs - lastNs) < 3000000000ULL);
                if (active) {
                    double cpu = 0.0;
                    if (getSysCpu) {
                        cpu = getSysCpu();
                    }
                    if (cpu <= 0.0 && getAppCpu) {
                        cpu = getAppCpu();
                    }
                    if (cpu > 0.0) {
                        // HiDebug returns 0.0..1.0; guard in case a ROM returns 0..100.
                        double pct = (cpu <= 1.0) ? (cpu * 100.0) : cpu;
                        if (pct > 100.0) pct = 100.0;
                        hidebugSysCpuX10.store(static_cast<int32_t>(pct * 10.0 + 0.5), std::memory_order_relaxed);
                    }
                    if (getGfxMem) {
                        uint32_t kb = 0;
                        if (getGfxMem(&kb) == 0 && kb > 0) {
                            hidebugGfxMemKb.store(kb, std::memory_order_relaxed);
                        }
                    }
                    // Sample PSS every 4th tick (~2s) to keep smaps_rollup overhead minimal.
                    if (getNativeMem && (tick % 4 == 0)) {
                        NativeMemInfoBuf memBuf {};
                        getNativeMem(&memBuf);
                        if (memBuf.pss > 0) {
                            hidebugAppPssKb.store(memBuf.pss, std::memory_order_relaxed);
                        }
                    }
                    ++tick;
                    std::this_thread::sleep_for(std::chrono::milliseconds(500));
                } else {
                    std::this_thread::sleep_for(std::chrono::milliseconds(1000));
                }
            }
        }).detach();
    }

    void RecordPresent(uint64_t nowNs, uint64_t prevNs) {
        std::lock_guard<std::mutex> lock(mu);
        uint32_t dtUs = 0;
        if (prevNs != 0 && nowNs > prevNs) {
            const uint64_t d = (nowNs - prevNs) / 1000ULL;
            if (d < 5000000ULL) {
                dtUs = static_cast<uint32_t>(d);
            }
        }
        recentTsNs[recentHead] = nowNs;
        recentDtUs[recentHead] = dtUs;
        recentHead = (recentHead + 1) % kRecentCap;
        if (recentCount < kRecentCap) ++recentCount;

        const uint64_t bId = nowNs / kBucketNs;
        const size_t slot = static_cast<size_t>(bId % kHistBuckets);
        if (histBucketId[slot] != bId) {
            histBucketId[slot] = bId;
            histFrames[slot] = 1;
        } else if (histFrames[slot] < 60000) {
            ++histFrames[slot];
        }
    }
};

PerfHudTracker &PerfHud()
{
    static PerfHudTracker tracker;
    return tracker;
}

uint64_t ParseProcFieldKb(const char *buf, const char *key)
{
    if (!buf || !key) return 0;
    const char *p = std::strstr(buf, key);
    if (!p) return 0;
    p += std::strlen(key);
    while (*p == ' ' || *p == '\t') ++p;
    return std::strtoull(p, nullptr, 10);
}

bool ReadSmallTextFile(const char *path, char *buf, size_t cap)
{
    if (!path || !buf || cap < 2) return false;
    FILE *fp = std::fopen(path, "r");
    if (!fp) return false;
    const size_t n = std::fread(buf, 1, cap - 1, fp);
    std::fclose(fp);
    buf[n] = '\0';
    return n > 0;
}

bool ReadSysCpuTimes(uint64_t &outBusy, uint64_t &outTotal)
{
    char buf[512];
    if (!ReadSmallTextFile("/proc/stat", buf, sizeof(buf))) return false;
    if (std::strncmp(buf, "cpu ", 4) != 0) return false;
    unsigned long long user = 0, nice = 0, sys = 0, idle = 0, iowait = 0, irq = 0, softirq = 0, steal = 0;
    const int n = std::sscanf(buf + 4, "%llu %llu %llu %llu %llu %llu %llu %llu",
        &user, &nice, &sys, &idle, &iowait, &irq, &softirq, &steal);
    if (n < 4) return false;
    const uint64_t idleAll = static_cast<uint64_t>(idle + iowait);
    const uint64_t busyAll = static_cast<uint64_t>(user + nice + sys + irq + softirq + steal);
    outBusy = busyAll;
    outTotal = busyAll + idleAll;
    return outTotal > 0;
}

uint64_t ReadSelfCpuNs()
{
    struct timespec ts {};
    if (clock_gettime(CLOCK_PROCESS_CPUTIME_ID, &ts) == 0) {
        return static_cast<uint64_t>(ts.tv_sec) * 1000000000ULL + static_cast<uint64_t>(ts.tv_nsec);
    }
    return 0;
}

std::string ReadCpuFreqSummary()
{
    uint64_t minKhz = 0, maxKhz = 0;
    char path[96];
    char buf[64];
    for (int cpu = 0; cpu < 12; ++cpu) {
        std::snprintf(path, sizeof(path), "/sys/devices/system/cpu/cpu%d/cpufreq/scaling_cur_freq", cpu);
        if (!ReadSmallTextFile(path, buf, sizeof(buf))) continue;
        const uint64_t khz = std::strtoull(buf, nullptr, 10);
        if (khz < 100000ULL || khz > 6000000ULL) continue;
        if (minKhz == 0 || khz < minKhz) minKhz = khz;
        if (khz > maxKhz) maxKhz = khz;
    }
    if (maxKhz == 0) return {};
    char out[32];
    if (minKhz > 0 && minKhz != maxKhz) {
        std::snprintf(out, sizeof(out), "%.1f/%.1f",
            static_cast<double>(maxKhz) / 1000000.0,
            static_cast<double>(minKhz) / 1000000.0);
    } else {
        std::snprintf(out, sizeof(out), "%.1fG", static_cast<double>(maxKhz) / 1000000.0);
    }
    return std::string(out);
}

std::vector<int> ReadThermalZonesC()
{
    std::vector<int> vals;
    char path[96];
    char buf[64];
    for (int z = 0; z < 20; ++z) {
        std::snprintf(path, sizeof(path), "/sys/class/thermal/thermal_zone%d/temp", z);
        if (!ReadSmallTextFile(path, buf, sizeof(buf))) continue;
        const long raw = std::strtol(buf, nullptr, 10);
        int degC = (raw > 1000) ? static_cast<int>((raw + 500) / 1000) : static_cast<int>(raw);
        if (degC >= 18 && degC <= 110) {
            vals.push_back(degC);
        }
    }
    if (vals.empty()) return vals;
    std::sort(vals.begin(), vals.end(), std::greater<int>());
    if (vals.size() > 3) vals.resize(3);
    return vals;
}


void FlushCoalescedTouchMovesOnPresent(uint64_t nowNs)
{
    uint32_t qh = 0, qt = 0;
    hm_iokit_hid_queue_state(&qh, &qt);
    if (HidQueueUnreadBytes(qh, qt) > 380u) return;
    PendingTouchMove batch[5] {};
    bool any = false;
    {
        std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
        const uint64_t vsyncNs = hm_harmony_vsync_get_period_ns();
        const uint64_t minGapNs = ((vsyncNs ? vsyncNs : 8333333ULL) * 75ULL) / 100ULL;
        const uint64_t elapsedNs = nowNs > g_lastMoveFlushNs ? (nowNs - g_lastMoveFlushNs) : 0;
        if (elapsedNs >= minGapNs) {
            for (uint32_t f = 0; f < 5; ++f) {
                if (g_pendingMoves[f].pending) {
                    batch[f] = g_pendingMoves[f];
                    g_pendingMoves[f].pending = false;
                    any = true;
                }
            }
            if (any) {
                g_lastMoveFlushNs = nowNs;
            }
        }
    }
    if (any) {
        for (uint32_t f = 0; f < 5; ++f) {
            if (batch[f].pending) {
                hm_iokit_hid_touch(f, 1, batch[f].x, batch[f].y, batch[f].ts);
            }
        }
    }
}

} // namespace

void OnSimulatorPresentSurface(
    uint32_t /*swapId*/,
    uint32_t surfaceId,
    uint32_t width,
    uint32_t height,
    uint32_t bytesPerRow,
    uint32_t /*pixelFormat*/,
    const uint8_t *pixels,
    size_t len)
{
    if (!pixels || !len || !width || !height || !bytesPerRow) return;
    auto &sim = Sim();
    sim.frontSurfaceId.store(surfaceId, std::memory_order_relaxed);
    sim.frameWidth.store(width, std::memory_order_relaxed);
    sim.frameHeight.store(height, std::memory_order_relaxed);
    uint64_t nowNs = 0;
    hm_guest_clock(nullptr, 0, &nowNs);
    const uint64_t prevNs = sim.lastPresentNs.exchange(nowNs, std::memory_order_relaxed);
    PerfHud().RecordPresent(nowNs, prevNs);
    const uint64_t frameNo = sim.presentedFrames.fetch_add(1, std::memory_order_release) + 1;
    if (frameNo == 14) NotifyBootHomeScreenReady();
    const uint64_t activeProj = g_activeProjectedWindowHandle.load(std::memory_order_acquire);
    bool cpuOk = false;
    const char *cpuStatus = "projected";
    if (activeProj != 0) {
        cpuOk = hm_guest_registry_present_bgra(
            activeProj, pixels, len, width, height, bytesPerRow);
    }
    if (!cpuOk) {
        hm::probe::GuestSessionScope legacyScope(hm::probe::LegacySession());
        const auto res = hm_harmony_surface_present_bgra(pixels, len, width, height, bytesPerRow);
        cpuOk = res.success;
        cpuStatus = res.status ? res.status : "";
    }
    if (frameNo <= 10 || (frameNo % 300) == 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "backboardd scanout frame=%{public}llu surface=%{public}u %{public}ux%{public}u stride=%{public}u ok=%{public}d status=%{public}s",
            (unsigned long long)frameNo, surfaceId, width, height, bytesPerRow,
            cpuOk ? 1 : 0, cpuStatus);
    }
}


} // namespace harmonios::vpm_sim

using namespace harmonios::vpm_sim;

extern "C" bool OnProjectedAppPresentSurface(
    uint64_t windowId,
    uint64_t /*swapchainHandle*/,
    uint32_t swapId,
    uint32_t surfaceId,
    bool directScanout)
{
    if (!hm_guest_registry_present_iosurface_gpu(windowId, swapId, surfaceId, directScanout)) {
        return false;
    }
    static std::atomic<uint64_t> projectedFrames {0};
    const uint64_t count = projectedFrames.fetch_add(1, std::memory_order_acq_rel) + 1;
    if (count <= 5 || (count % 120) == 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Projected app GPU frame #%{public}llu window=%{public}llu swap=%{public}u surface=%{public}u direct=%{public}d",
            static_cast<unsigned long long>(count),
            static_cast<unsigned long long>(windowId),
            swapId, surfaceId, directScanout ? 1 : 0);
    }
    return true;
}


extern "C" bool OnSimulatorPresentSurfaceGpu(
    uint32_t swapId, uint32_t baseSurfaceId,
    const uint32_t *overlaySurfaceIds, size_t overlayCount,
    bool directScanout)
{
    uint64_t presentStartNs = 0;
    hm_guest_clock(nullptr, 0, &presentStartNs);
    const uint64_t activeProj = g_activeProjectedWindowHandle.load(std::memory_order_acquire);
    bool presented = false;
    if (activeProj != 0) {
        presented = hm_guest_registry_present_iosurface_gpu_ex(
            activeProj, swapId, baseSurfaceId, overlaySurfaceIds, overlayCount, directScanout);
    }
    if (!presented) {
        hm::probe::GuestSessionScope legacyScope(hm::probe::LegacySession());
        presented = hm_harmony_surface_present_iosurface_gpu(
            swapId, baseSurfaceId, overlaySurfaceIds, overlayCount, directScanout);
    }
    if (!presented) {
        return false;
    }
    auto &sim = Sim();
    const uint64_t count = sim.presentedFrames.fetch_add(1, std::memory_order_acq_rel) + 1;
    if (count == 55) NotifyBootHomeScreenReady();
    sim.frontSurfaceId.store(baseSurfaceId, std::memory_order_relaxed);
    uint64_t nowNs = 0;
    hm_guest_clock(nullptr, 0, &nowNs);
    if (nowNs > presentStartNs) {
        const uint64_t pUs = (nowNs - presentStartNs) / 1000ULL;
        if (pUs < 200000ULL) {
            PerfHud().totalPresentUs.fetch_add(pUs, std::memory_order_relaxed);
        }
    }
    const uint64_t prevNs = sim.lastPresentNs.exchange(nowNs, std::memory_order_relaxed);
    PerfHud().RecordPresent(nowNs, prevNs);
    FlushCoalescedTouchMovesOnPresent(nowNs);
    {
        const uint64_t downNs = g_pendingTouchDownNs.exchange(0, std::memory_order_acq_rel);
        if (downNs != 0 && nowNs > downNs) {
            const uint64_t latUs = (nowNs - downNs) / 1000ULL;
            if (latUs < 5000000ULL) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "TouchToPresentMs=%{public}.1f (%{public}llu us)",
                    static_cast<double>(latUs) / 1000.0,
                    static_cast<unsigned long long>(latUs));
            }
        }
    }

    // 1-second FPS + frame interval P50/P95/P99 telemetry for 120fps scroll profiling
    {
        static std::mutex s_fpsMu;
        static uint64_t s_winStartNs = 0;
        static uint32_t s_winFrames = 0;
        static uint64_t s_winPrevDraws = 0, s_winPrevPasses = 0;
        static std::vector<uint32_t> s_dtUs;
        std::lock_guard<std::mutex> lock(s_fpsMu);
        if (s_winStartNs == 0) {
            s_winStartNs = nowNs;
            s_dtUs.reserve(256);
        }
        if (prevNs != 0 && nowNs > prevNs) {
            const uint64_t dtUs = (nowNs - prevNs) / 1000ULL;
            if (dtUs < 5000000ULL) {
                s_dtUs.push_back(static_cast<uint32_t>(dtUs));
            }
        }
        ++s_winFrames;
        const uint64_t elapsedNs = (nowNs > s_winStartNs) ? (nowNs - s_winStartNs) : 0;
        if (elapsedNs >= 1000000000ULL) {
            const double fps = (static_cast<double>(s_winFrames) * 1e9) / static_cast<double>(elapsedNs);
            uint32_t dtP50 = 0, dtP95 = 0, dtP99 = 0;
            uint32_t activeCount = 0;
            uint64_t activeSumUs = 0;
            if (!s_dtUs.empty()) {
                for (uint32_t dt : s_dtUs) {
                    if (dt < 100000U) {
                        ++activeCount;
                        activeSumUs += dt;
                    }
                }
                std::sort(s_dtUs.begin(), s_dtUs.end());
                const size_t n = s_dtUs.size();
                dtP50 = s_dtUs[n / 2];
                dtP95 = s_dtUs[(n * 95) / 100];
                dtP99 = s_dtUs[(n * 99) / 100];
            }
            const double animFps = (activeCount > 0 && activeSumUs > 0)
                ? (static_cast<double>(activeCount) * 1e6) / static_cast<double>(activeSumUs)
                : 0.0;
            HmGpuTelemetry tel {};
            hm_gpu_telemetry_snapshot(&tel);
            const uint64_t dDraws = tel.total_draws - s_winPrevDraws;
            const uint64_t dPasses = tel.total_passes - s_winPrevPasses;
            s_winPrevDraws = tel.total_draws;
            s_winPrevPasses = tel.total_passes;
            const uint64_t vsyncPeriodNs = hm_harmony_vsync_get_period_ns();
            const uint32_t vsyncHz = vsyncPeriodNs ? static_cast<uint32_t>((1000000000ULL + vsyncPeriodNs / 2) / vsyncPeriodNs) : 0;
            char topGpu[256] {};
            hm_metal_objc_gpu_pid_stats_delta(topGpu, sizeof(topGpu));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "SimFps1s frames=%{public}u fps=%{public}.1f anim=%{public}u/%{public}.1ffps vsyncHz=%{public}u vsyncPeriodUs=%{public}llu dtUs(p50=%{public}u p95=%{public}u p99=%{public}u) presentUs(p50=%{public}u p95=%{public}u p99=%{public}u) draws=+%{public}llu passes=+%{public}llu topGpu=[%{public}s]",
                s_winFrames, fps, activeCount, animFps, vsyncHz,
                static_cast<unsigned long long>(vsyncPeriodNs / 1000ULL),
                dtP50, dtP95, dtP99,
                tel.p50_us, tel.p95_us, tel.p99_us,
                static_cast<unsigned long long>(dDraws),
                static_cast<unsigned long long>(dPasses),
                topGpu);
            s_winStartNs = nowNs;
            s_winFrames = 0;
            s_dtUs.clear();
        }
    }

    if (count <= 5 || (count % 120) == 0) {
        HmGpuTelemetry tel {};
        hm_gpu_telemetry_snapshot(&tel);
        static uint64_t s_prevDraws = 0, s_prevPasses = 0;
        const uint64_t dDraws = tel.total_draws - s_prevDraws;
        const uint64_t dPasses = tel.total_passes - s_prevPasses;
        s_prevDraws = tel.total_draws;
        s_prevPasses = tel.total_passes;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Presented GPU zero-copy frame #%{public}llu swap=%{public}u surface=%{public}u overlays=%{public}zu direct=%{public}d draws=+%{public}llu passes=+%{public}llu presentUs(p50=%{public}u p95=%{public}u p99=%{public}u) glass=%{public}llu",
            static_cast<unsigned long long>(count), swapId, baseSurfaceId, overlayCount,
            directScanout ? 1 : 0, static_cast<unsigned long long>(dDraws),
            static_cast<unsigned long long>(dPasses), tel.p50_us, tel.p95_us, tel.p99_us,
            static_cast<unsigned long long>(tel.total_glass_batches));
    }
    return true;
}


std::string hm_ios_simulator_status_json()
{
    auto &sim = Sim();
    std::ostringstream out;
    uint64_t brSeq = 0;
    const float br = hm_vpm_hw_get_brightness(&brSeq);
    const uint32_t sbBootFlags = hm_springboard_boot_flags();
    std::lock_guard<std::mutex> lock(sim.mutex);
    out << "{"
        << "\"running\":" << (sim.running ? "true" : "false")
        << ",\"booting\":" << (sim.booting ? "true" : "false")
        << ",\"displayBrightness\":" << br
        << ",\"displayBrightnessSeq\":" << brSeq
        << ",\"unpackingRoot\":" << (sim.unpackingRoot.load(std::memory_order_acquire) ? "true" : "false")
        << ",\"unpackBytesDone\":" << sim.unpackBytesDone.load(std::memory_order_relaxed)
        << ",\"unpackBytesTotal\":" << sim.unpackBytesTotal.load(std::memory_order_relaxed)
        << ",\"unpackEntries\":" << sim.unpackEntries.load(std::memory_order_relaxed)
        << ",\"presentedFrames\":" << sim.presentedFrames.load(std::memory_order_acquire)
        << ",\"springBoardBootFlags\":" << sbBootFlags
        << ",\"springBoardReady\":" << (sbBootFlags != 0 ? "true" : "false")
        << ",\"frontSurfaceId\":" << sim.frontSurfaceId.load(std::memory_order_relaxed)
        << ",\"frameWidth\":" << sim.frameWidth.load(std::memory_order_relaxed)
        << ",\"frameHeight\":" << sim.frameHeight.load(std::memory_order_relaxed)
        << ",\"lastPresentNs\":" << sim.lastPresentNs.load(std::memory_order_relaxed)
        << ",\"totalSpawns\":" << sim.totalSpawns.load(std::memory_order_relaxed)
        << ",\"totalExecHandoffs\":" << sim.totalExecHandoffs.load(std::memory_order_relaxed)
        << ",\"registeredTargets\":" << sim.targetByGuestPath.size()
        << ",\"liveProcessCount\":" << sim.liveProcs.size()
        << ",\"bootError\":\"" << JsonEscape(sim.bootError) << "\""
        << ",\"liveProcesses\":[";
    bool first = true;
    for (const auto &[pid, rec] : sim.liveProcs) {
        if (!first) out << ',';
        first = false;
        out << "{\"pid\":" << pid
            << ",\"ppid\":" << rec.ppid
            << ",\"executable\":\"" << JsonEscape(rec.executable) << "\"}";
    }
    out << "],\"recentExits\":[";
    first = true;
    for (const auto &ex : sim.recentExits) {
        if (!first) out << ',';
        first = false;
        out << "{\"pid\":" << ex.pid
            << ",\"executable\":\"" << JsonEscape(ex.executable) << "\""
            << ",\"status\":\"" << JsonEscape(ex.status) << "\""
            << ",\"signal\":" << ex.signal
            << ",\"syscall\":" << ex.syscall << "}";
    }
    out << "],\"missingBinaries\":[";
    first = true;
    for (const auto &m : sim.missingBinaries) {
        if (!first) out << ',';
        first = false;
        out << '"' << JsonEscape(m) << '"';
    }
    out << "]}";
    return out.str();
}

std::string hm_ios_simulator_perf_json()
{
    uint64_t nowNs = 0;
    hm_guest_clock(nullptr, 0, &nowNs);

    auto &hud = PerfHud();
    hud.EnsureBgSamplerStarted(nowNs);
    double fps = 0.0;
    double p50Ms = 0.0;
    double p95Ms = 0.0;
    uint32_t history[PerfHudTracker::kHistBuckets] {};
    double cpuPct = 0.0;
    double gpuPct = 0.0;
    uint64_t drawsPerSec = 0;
    uint64_t passesPerSec = 0;

    HmGpuTelemetry tel {};
    hm_gpu_telemetry_snapshot(&tel);
    uint64_t hudCommits = 0, hudPasses = 0, hudDraws = 0, hudGpuWorkUs = 0;
    hm_metal_objc_gpu_hud_totals(&hudCommits, &hudPasses, &hudDraws, &hudGpuWorkUs);
    const uint64_t totalDraws = tel.total_draws + hudDraws;
    const uint64_t totalPasses = tel.total_passes + hudPasses;
    const uint64_t totalPresentUs = hud.totalPresentUs.load(std::memory_order_relaxed);

    const uint64_t vsyncPeriodNs = hm_harmony_vsync_get_period_ns();
    const uint32_t targetHz = vsyncPeriodNs
        ? static_cast<uint32_t>((1000000000ULL + vsyncPeriodNs / 2) / vsyncPeriodNs)
        : 120u;

    {
        std::lock_guard<std::mutex> lock(hud.mu);
        uint32_t dts[PerfHudTracker::kRecentCap];
        size_t dtCount = 0;
        uint32_t winFrames = 0;
        for (size_t i = 0; i < hud.recentCount; ++i) {
            const uint64_t ts = hud.recentTsNs[i];
            if (ts != 0 && nowNs >= ts && (nowNs - ts) <= 1000000000ULL) {
                ++winFrames;
                if (hud.recentDtUs[i] > 0) {
                    dts[dtCount++] = hud.recentDtUs[i];
                }
            }
        }
        fps = static_cast<double>(winFrames);
        if (dtCount > 0) {
            std::sort(dts, dts + dtCount);
            p50Ms = static_cast<double>(dts[dtCount / 2]) / 1000.0;
            p95Ms = static_cast<double>(dts[(dtCount * 95) / 100]) / 1000.0;
        }

        const uint64_t curBucket = nowNs / PerfHudTracker::kBucketNs;
        const uint64_t inBucketNs = nowNs % PerfHudTracker::kBucketNs;
        for (size_t i = 0; i < PerfHudTracker::kHistBuckets; ++i) {
            const uint64_t offset = static_cast<uint64_t>(PerfHudTracker::kHistBuckets - 1 - i);
            const uint64_t bId = (curBucket >= offset) ? (curBucket - offset) : 0;
            const size_t slot = static_cast<size_t>(bId % PerfHudTracker::kHistBuckets);
            if (bId != 0 && hud.histBucketId[slot] == bId) {
                if (offset == 0) {
                    const double fracSec = std::max(0.18, static_cast<double>(inBucketNs) / 1e9);
                    const uint32_t est = static_cast<uint32_t>(static_cast<double>(hud.histFrames[slot]) / fracSec + 0.5);
                    history[i] = std::min<uint32_t>(est, targetHz);
                } else {
                    history[i] = std::min<uint32_t>(static_cast<uint32_t>(hud.histFrames[slot]) * 2u, targetHz);
                }
            } else {
                history[i] = 0u;
            }
        }

        uint64_t sysBusy = 0, sysTotal = 0;
        const bool sysOk = ReadSysCpuTimes(sysBusy, sysTotal);
        const uint64_t procCpuNs = ReadSelfCpuNs();
        const int32_t hdCpuX10 = hud.hidebugSysCpuX10.load(std::memory_order_relaxed);
        const uint64_t curPresentedFrames = Sim().presentedFrames.load(std::memory_order_acquire);

        if (hud.prevSampleNs != 0 && nowNs > hud.prevSampleNs) {
            const uint64_t elapsedNs = nowNs - hud.prevSampleNs;
            const double elapsedSec = static_cast<double>(elapsedNs) / 1e9;
            if (elapsedSec >= 0.15) {
                if (hdCpuX10 >= 0) {
                    hud.lastCpuPct = static_cast<double>(hdCpuX10) / 10.0;
                } else if (sysOk && hud.prevSysValid && sysTotal > hud.prevSysTotal && sysBusy >= hud.prevSysBusy) {
                    double pct = (static_cast<double>(sysBusy - hud.prevSysBusy) * 100.0)
                        / static_cast<double>(sysTotal - hud.prevSysTotal);
                    if (pct < 0.0) pct = 0.0;
                    if (pct > 100.0) pct = 100.0;
                    hud.lastCpuPct = pct;
                } else if (procCpuNs >= hud.prevProcCpuNs) {
                    const long ncpu = sysconf(_SC_NPROCESSORS_ONLN);
                    const double denom = static_cast<double>(elapsedNs) * static_cast<double>(ncpu > 0 ? ncpu : 1);
                    double pct = (static_cast<double>(procCpuNs - hud.prevProcCpuNs) * 100.0) / denom;
                    if (pct < 0.0) pct = 0.0;
                    if (pct > 100.0) pct = 100.0;
                    hud.lastCpuPct = pct;
                }

                const uint64_t dDraws = (totalDraws >= hud.prevDraws) ? (totalDraws - hud.prevDraws) : 0;
                const uint64_t dPasses = (totalPasses >= hud.prevPasses) ? (totalPasses - hud.prevPasses) : 0;
                const uint64_t dGpuWorkUs = (hudGpuWorkUs >= hud.prevGpuWorkUs) ? (hudGpuWorkUs - hud.prevGpuWorkUs) : 0;
                const uint64_t dPresentUs = (totalPresentUs >= hud.prevPresentUs) ? (totalPresentUs - hud.prevPresentUs) : 0;
                const uint64_t dFrames = (curPresentedFrames >= hud.prevFrames) ? (curPresentedFrames - hud.prevFrames) : 0;
                hud.lastDrawsPerSec = static_cast<uint64_t>(static_cast<double>(dDraws) / elapsedSec);
                hud.lastPassesPerSec = static_cast<uint64_t>(static_cast<double>(dPasses) / elapsedSec);

                const uint64_t estSwapGpuUs = dFrames * static_cast<uint64_t>(tel.p50_us > 0 ? tel.p50_us : 800u);
                const uint64_t effPresentUs = std::max(dPresentUs, estSwapGpuUs);
                const double elapsedUs = static_cast<double>(elapsedNs) / 1000.0;
                double gPct = (static_cast<double>(dGpuWorkUs + effPresentUs) * 100.0) / elapsedUs;
                if (gPct < 0.0) gPct = 0.0;
                if (gPct > 100.0) gPct = 100.0;
                hud.lastGpuPct = gPct;

                hud.prevSampleNs = nowNs;
                hud.prevSysBusy = sysBusy;
                hud.prevSysTotal = sysTotal;
                hud.prevSysValid = sysOk;
                hud.prevProcCpuNs = procCpuNs;
                hud.prevDraws = totalDraws;
                hud.prevPasses = totalPasses;
                hud.prevGpuWorkUs = hudGpuWorkUs;
                hud.prevPresentUs = totalPresentUs;
                hud.prevFrames = curPresentedFrames;
            }
        } else {
            if (hdCpuX10 >= 0) {
                hud.lastCpuPct = static_cast<double>(hdCpuX10) / 10.0;
            }
            hud.prevSampleNs = nowNs;
            hud.prevSysBusy = sysBusy;
            hud.prevSysTotal = sysTotal;
            hud.prevSysValid = sysOk;
            hud.prevProcCpuNs = procCpuNs;
            hud.prevDraws = totalDraws;
            hud.prevPasses = totalPasses;
            hud.prevGpuWorkUs = hudGpuWorkUs;
            hud.prevPresentUs = totalPresentUs;
            hud.prevFrames = curPresentedFrames;
        }
        cpuPct = hud.lastCpuPct;
        gpuPct = hud.lastGpuPct;
        drawsPerSec = hud.lastDrawsPerSec;
        passesPerSec = hud.lastPassesPerSec;
    }

    const double presentP50Ms = static_cast<double>(tel.p50_us) / 1000.0;
    const double presentP95Ms = static_cast<double>(tel.p95_us) / 1000.0;

    char statusBuf[4096] {};
    char meminfoBuf[4096] {};
    ReadSmallTextFile("/proc/self/status", statusBuf, sizeof(statusBuf));
    ReadSmallTextFile("/proc/meminfo", meminfoBuf, sizeof(meminfoBuf));
    const uint64_t rssMb = ParseProcFieldKb(statusBuf, "VmRSS:") / 1024ULL;
    const uint64_t rssAnonMb = ParseProcFieldKb(statusBuf, "RssAnon:") / 1024ULL;
    const uint64_t threads = ParseProcFieldKb(statusBuf, "Threads:");
    const uint64_t memTotalMb = ParseProcFieldKb(meminfoBuf, "MemTotal:") / 1024ULL;
    const uint64_t memAvailMb = ParseProcFieldKb(meminfoBuf, "MemAvailable:") / 1024ULL;
    const uint64_t memUsedMb = (memTotalMb > memAvailMb) ? (memTotalMb - memAvailMb) : rssMb;
    const double memPct = (memTotalMb > 0)
        ? (static_cast<double>(memUsedMb) * 100.0 / static_cast<double>(memTotalMb))
        : 0.0;

    size_t liveProcs = 0;
    uint64_t presentedFrames = 0;
    {
        auto &sim = Sim();
        presentedFrames = sim.presentedFrames.load(std::memory_order_acquire);
        std::lock_guard<std::mutex> lock(sim.mutex);
        liveProcs = sim.liveProcs.size();
    }

    const uint64_t gfxMemMb = hud.hidebugGfxMemKb.load(std::memory_order_relaxed) / 1024ULL;
    const uint64_t appPssMb = hud.hidebugAppPssKb.load(std::memory_order_relaxed) / 1024ULL;
    const uint64_t appMemMb = (appPssMb > 0) ? appPssMb : rssMb;
    const std::string cpuFreq = ReadCpuFreqSummary();
    const std::vector<int> temps = ReadThermalZonesC();

    std::ostringstream out;
    out << "{\"fps\":" << static_cast<int>(fps + 0.5)
        << ",\"targetHz\":" << targetHz
        << ",\"p50Ms\":" << (static_cast<int>(p50Ms * 10.0 + 0.5) / 10.0)
        << ",\"p95Ms\":" << (static_cast<int>(p95Ms * 10.0 + 0.5) / 10.0)
        << ",\"presentP50Ms\":" << (static_cast<int>(presentP50Ms * 10.0 + 0.5) / 10.0)
        << ",\"presentP95Ms\":" << (static_cast<int>(presentP95Ms * 10.0 + 0.5) / 10.0)
        << ",\"drawsPerSec\":" << drawsPerSec
        << ",\"passesPerSec\":" << passesPerSec
        << ",\"presentedFrames\":" << presentedFrames
        << ",\"cpuPct\":" << static_cast<int>(cpuPct + 0.5)
        << ",\"cpuFreq\":\"" << JsonEscape(cpuFreq) << "\""
        << ",\"gpuPct\":" << static_cast<int>(gpuPct + 0.5)
        << ",\"gpuMemMb\":" << gfxMemMb
        << ",\"appMemMb\":" << appMemMb
        << ",\"rssMb\":" << rssMb
        << ",\"rssAnonMb\":" << rssAnonMb
        << ",\"memPct\":" << static_cast<int>(memPct + 0.5)
        << ",\"memUsedMb\":" << memUsedMb
        << ",\"memTotalMb\":" << memTotalMb
        << ",\"liveProcs\":" << liveProcs
        << ",\"threads\":" << threads
        << ",\"temps\":[";
    for (size_t i = 0; i < temps.size(); ++i) {
        if (i > 0) out << ',';
        out << temps[i];
    }
    out << "],\"history\":[";
    for (size_t i = 0; i < PerfHudTracker::kHistBuckets; ++i) {
        if (i > 0) out << ',';
        out << history[i];
    }
    out << "]}";
    return out.str();
}

extern "C" uint64_t hm_vpm_presented_frame_count()
{
    return Sim().presentedFrames.load(std::memory_order_acquire);
}

bool hm_ios_simulator_is_landscape()
{
    return hm_metal_objc_swapchain_is_landscape();
}
