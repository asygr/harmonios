#include "data_pager_internal.h"
#include <algorithm>
#include <cctype>
#include <cerrno>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <fcntl.h>
#include <fstream>
#include <sys/stat.h>
#include <time.h>
#include <unistd.h>
#include <unordered_map>

extern "C" int hm_mach_hub_lock_holder(uint32_t *out_line, uint64_t *out_tid, uint64_t *out_held_ms);

namespace harmonios::data_pager_internal {

std::atomic<uint64_t> gSharedCleanClusters {0};
std::atomic<uint64_t> gSharedCleanPages {0};
std::atomic<uint64_t> gRebasedMemfdClusters {0};
std::atomic<uint64_t> gRebasedMemfdPages {0};
std::atomic<uint64_t> gAnonFallbackClusters {0};
std::atomic<uint64_t> gAnonFallbackPages {0};
std::atomic<uint64_t> gLoadCalls {0};
std::atomic<uint64_t> gLoadTotalUs {0};
std::atomic<uint64_t> gSparseMprotMaps {0};
std::atomic<uint64_t> gSparseMprotHits {0};

size_t CountSelfVmas() {
    const int fd = open("/proc/self/maps", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return 0;
    size_t lines = 0;
    char buf[8192];
    for (;;) {
        const ssize_t n = read(fd, buf, sizeof(buf));
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        for (ssize_t i = 0; i < n; ++i) {
            if (buf[i] == '\n') ++lines;
        }
    }
    close(fd);
    return lines;
}

void LogSelfVmaBreakdown(const char *tag) {
    const int fd = open("/proc/self/maps", O_RDONLY | O_CLOEXEC);
    if (fd < 0) return;
    size_t total = 0, anonNone = 0, anonRo = 0, anonRw = 0;
    size_t ioscache = 0, overlay = 0, targetSo = 0, pagerTmp = 0, packFile = 0;
    size_t anonNamed = 0, memfdOther = 0, dmabufDev = 0, iosRootfs = 0, ohosSysSo = 0, otherFile = 0;
    std::unordered_map<std::string, size_t> topBuckets;
    auto normalizeBucket = [](const char *p) -> std::string {
        if (!p || !*p) return "<empty>";
        if (p[0] == '[') {
            std::string s(p);
            if (s.size() > 32) s.resize(32);
            return s;
        }
        if (std::strstr(p, "memfd:")) {
            const char *m = std::strstr(p, "memfd:");
            std::string s(m);
            const size_t del = s.find(" (deleted)");
            if (del != std::string::npos) s.resize(del);
            // Strip trailing numeric/hex suffixes after last '_' or '-'
            for (size_t i = s.size(); i > 6; --i) {
                if (s[i - 1] == '_' || s[i - 1] == '-') {
                    bool allHexNum = true;
                    for (size_t j = i; j < s.size(); ++j) {
                        if (!std::isxdigit(static_cast<unsigned char>(s[j]))) { allHexNum = false; break; }
                    }
                    if (allHexNum && i < s.size()) { s.resize(i - 1); break; }
                }
            }
            return s;
        }
        if (std::strstr(p, "dmabuf") || std::strstr(p, "/dev/")) {
            const char *sl = std::strrchr(p, '/');
            return sl ? std::string("/dev/") + (sl + 1) : std::string(p);
        }
        if (std::strstr(p, "libhm_target_")) return "libhm_target_*.so";
        if (std::strstr(p, "libhm_sys_")) return "libhm_sys_*.so";
        if (std::strstr(p, "libhm_ioscache")) return "libhm_ioscache.so";
        if (std::strstr(p, "cache-data.pack")) return "cache-data.pack";
        if (std::strstr(p, "/system/") || std::strstr(p, "/vendor/") || std::strstr(p, "/lib/")) {
            return "ohos:/system+vendor";
        }
        if (std::strstr(p, "/el1/bundle/libs/")) return "ohos:bundle/libs";
        const char *dot = std::strrchr(p, '.');
        if (dot && std::strlen(dot) <= 10 && std::strchr(dot, '/') == nullptr) {
            return std::string("file:*") + dot;
        }
        const char *sl = std::strrchr(p, '/');
        return sl ? std::string("file:") + (sl + 1) : std::string(p);
    };
    char buf[4096];
    char line[512];
    size_t lineLen = 0;
    auto finishLine = [&]() {
        if (!lineLen) return;
        line[lineLen] = '\0';
        ++total;
        // Find path column (first '/' or '[' after perms)
        const char *path = nullptr;
        for (const char *q = line; *q; ++q) {
            if (*q == '/' || *q == '[') { path = q; break; }
        }
        if (path) {
            if (std::strstr(path, "libhm_ioscache")) {
                ++ioscache;
            } else if (std::strstr(path, "libhm_sys_")) {
                ++overlay;
            } else if (std::strstr(path, "libhm_target_")) {
                ++targetSo;
            } else if (std::strstr(path, "hm_pager_") || std::strstr(path, "hm_cache_data")) {
                ++pagerTmp;
            } else if (std::strstr(path, "cache-data.pack")) {
                ++packFile;
            } else if (path[0] == '[') {
                ++anonNamed;
                ++topBuckets[normalizeBucket(path)];
            } else if (std::strstr(path, "memfd:")) {
                ++memfdOther;
                ++topBuckets[normalizeBucket(path)];
            } else if (std::strstr(path, "/dev/") || std::strstr(path, "dmabuf") ||
                       std::strstr(path, "ashmem") || std::strstr(path, "gralloc")) {
                ++dmabufDev;
                ++topBuckets[normalizeBucket(path)];
            } else if (std::strstr(path, "/system/") || std::strstr(path, "/vendor/") ||
                       std::strstr(path, "/lib/") || std::strstr(path, "/el1/bundle/libs/")) {
                ++ohosSysSo;
                ++topBuckets[normalizeBucket(path)];
            } else if (std::strstr(path, "ios-root") || std::strstr(path, "Containers") ||
                       std::strstr(path, "/System/Library/") || std::strstr(path, "/var/") ||
                       std::strstr(path, "/el2/")) {
                ++iosRootfs;
                ++topBuckets[normalizeBucket(path)];
            } else {
                ++otherFile;
                ++topBuckets[normalizeBucket(path)];
            }
        } else {
            const char *sp = std::strchr(line, ' ');
            if (sp && sp[1] == '-' && sp[2] == '-') ++anonNone;
            else if (sp && sp[1] == 'r' && sp[2] == 'w') ++anonRw;
            else ++anonRo;
        }
        lineLen = 0;
    };
    for (;;) {
        const ssize_t n = read(fd, buf, sizeof(buf));
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) break;
        for (ssize_t i = 0; i < n; ++i) {
            if (buf[i] == '\n') {
                finishLine();
            } else if (lineLen + 1 < sizeof(line)) {
                line[lineLen++] = buf[i];
            }
        }
    }
    finishLine();
    close(fd);
    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosPager",
        "VmaBreakdown(%{public}s): total=%{public}zu anon(none=%{public}zu ro=%{public}zu rw=%{public}zu named=%{public}zu) ioscache=%{public}zu sysSo=%{public}zu targetSo=%{public}zu pager=%{public}zu pack=%{public}zu memfdOther=%{public}zu devDma=%{public}zu iosRoot=%{public}zu ohosSo=%{public}zu other=%{public}zu",
        tag, total, anonNone, anonRo, anonRw, anonNamed, ioscache, overlay, targetSo,
        pagerTmp, packFile, memfdOther, dmabufDev, iosRootfs, ohosSysSo, otherFile);
    std::vector<std::pair<size_t, std::string>> ranked;
    ranked.reserve(topBuckets.size());
    for (const auto &kv : topBuckets) ranked.emplace_back(kv.second, kv.first);
    std::sort(ranked.begin(), ranked.end(), [](const auto &a, const auto &b) { return a.first > b.first; });
    std::string topStr;
    for (size_t i = 0; i < ranked.size() && i < 12; ++i) {
        if (i) topStr += ' ';
        topStr += ranked[i].second + "=" + std::to_string(ranked[i].first);
    }
    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosPager",
        "VmaTop(%{public}s): %{public}s", tag, topStr.c_str());
}

uint64_t MonotonicMs() {
    timespec ts {};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec) * 1000ULL +
           static_cast<uint64_t>(ts.tv_nsec) / 1000000ULL;
}

uint64_t MonotonicSec() {
    struct timespec ts {};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return static_cast<uint64_t>(ts.tv_sec);
}

uint64_t ParseBufKb(const char *buf, const char *key) {
    const char *p = std::strstr(buf, key);
    if (!p) return 0;
    p += std::strlen(key);
    while (*p == ' ' || *p == '\t') ++p;
    return std::strtoull(p, nullptr, 10);
}

bool ReadProcFile(const char *path, char *buf, size_t cap) {
    const int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) {
        buf[0] = '\0';
        return false;
    }
    const ssize_t n = read(fd, buf, cap - 1);
    close(fd);
    if (n <= 0) {
        buf[0] = '\0';
        return false;
    }
    buf[n] = '\0';
    return true;
}

uint64_t ParseProcKb(const char *path, const char *key) {
    char buf[4096];
    if (!ReadProcFile(path, buf, sizeof(buf))) return 0;
    return ParseBufKb(buf, key);
}

const char *BackingModeStr(HmPagerBackingMode m) {
    return m == HmPagerBackingMode::TempFile ? "tmpfile" : "memfd";
}

const char *ReclaimModeStr(HmPagerReclaimMode m) {
    switch (m) {
        case HmPagerReclaimMode::None: return "none";
        case HmPagerReclaimMode::Cold: return "cold";
        case HmPagerReclaimMode::Pageout: return "pageout";
        case HmPagerReclaimMode::Adaptive: return "adaptive";
    }
    return "unknown";
}

void RecordClusterStats(bool sharedClean, bool backing, uint64_t clusterPages) {
    if (sharedClean) {
        gSharedCleanClusters.fetch_add(1, std::memory_order_relaxed);
        gSharedCleanPages.fetch_add(clusterPages, std::memory_order_relaxed);
    } else if (backing) {
        gRebasedMemfdClusters.fetch_add(1, std::memory_order_relaxed);
        gRebasedMemfdPages.fetch_add(clusterPages, std::memory_order_relaxed);
    } else {
        gAnonFallbackClusters.fetch_add(1, std::memory_order_relaxed);
        gAnonFallbackPages.fetch_add(clusterPages, std::memory_order_relaxed);
    }
    const uint64_t sc = gSharedCleanClusters.load(std::memory_order_relaxed);
    const uint64_t rc = gRebasedMemfdClusters.load(std::memory_order_relaxed);
    const uint64_t ac = gAnonFallbackClusters.load(std::memory_order_relaxed);
    const uint64_t total = sc + rc + ac;
    if (total == 256 || total == 1024 || total == 4096 || (total > 0 && (total % 8192) == 0)) {
        const uint64_t sp = gSharedCleanPages.load(std::memory_order_relaxed);
        const uint64_t rp = gRebasedMemfdPages.load(std::memory_order_relaxed);
        const uint64_t ap = gAnonFallbackPages.load(std::memory_order_relaxed);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "PagerStats: sharedCleanClusters=%{public}llu(%{public}lluMB) rebasedClusters=%{public}llu(%{public}lluMB) anonFallbackClusters=%{public}llu(%{public}lluMB)",
            static_cast<unsigned long long>(sc), static_cast<unsigned long long>((sp * PAGE) >> 20),
            static_cast<unsigned long long>(rc), static_cast<unsigned long long>((rp * PAGE) >> 20),
            static_cast<unsigned long long>(ac), static_cast<unsigned long long>((ap * PAGE) >> 20));
    }
}

} // namespace harmonios::data_pager_internal

using namespace harmonios::data_pager_internal;

void HmDataPager::ConfigureGlobal(const HmPagerGlobalConfig &cfg) {
    std::lock_guard<std::mutex> lock(gConfigMutex);
    gPagerConfig = cfg;
    gPagerConfig.clusterPages = std::clamp<uint64_t>(
        gPagerConfig.clusterPages ? gPagerConfig.clusterPages : 64, 1, kMaxClusterPages);
    if (gPagerConfig.reclaimBudgetMb < 8) gPagerConfig.reclaimBudgetMb = 8;
    if (gPagerConfig.reclaimBudgetMb > 512) gPagerConfig.reclaimBudgetMb = 512;
}

HmPagerGlobalConfig HmDataPager::GetGlobalConfig() {
    std::lock_guard<std::mutex> lock(gConfigMutex);
    return gPagerConfig;
}

void HmDataPager::LoadExperimentConfig(const std::string &cfgPath) {
    std::ifstream in(cfgPath);
    if (!in.is_open()) {
        const auto cfg = GetGlobalConfig();
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "PagerConfig(default): backing=%{public}s reclaim=%{public}s clusterPages=%{public}llu(%{public}lluKB) budget=%{public}lluMB idleSec=%{public}llu",
            BackingModeStr(cfg.backingMode), ReclaimModeStr(cfg.reclaimMode),
            static_cast<unsigned long long>(cfg.clusterPages),
            static_cast<unsigned long long>((cfg.clusterPages * PAGE) >> 10),
            static_cast<unsigned long long>(cfg.reclaimBudgetMb),
            static_cast<unsigned long long>(cfg.coldIdleSec));
        return;
    }
    HmPagerGlobalConfig cfg = GetGlobalConfig();
    std::string line;
    while (std::getline(in, line)) {
        if (line.empty() || line[0] == '#') continue;
        const auto eq = line.find('=');
        if (eq == std::string::npos) continue;
        const std::string k = line.substr(0, eq);
        std::string v = line.substr(eq + 1);
        while (!v.empty() && (v.back() == '\r' || v.back() == '\n' || v.back() == ' ')) v.pop_back();
        if (k == "backing") {
            if (v == "memfd") cfg.backingMode = HmPagerBackingMode::Memfd;
            else if (v == "tmpfile") cfg.backingMode = HmPagerBackingMode::TempFile;
        } else if (k == "reclaim") {
            if (v == "none") cfg.reclaimMode = HmPagerReclaimMode::None;
            else if (v == "cold") cfg.reclaimMode = HmPagerReclaimMode::Cold;
            else if (v == "pageout") cfg.reclaimMode = HmPagerReclaimMode::Pageout;
            else if (v == "adaptive") cfg.reclaimMode = HmPagerReclaimMode::Adaptive;
        } else if (k == "cluster_pages") {
            cfg.clusterPages = std::strtoull(v.c_str(), nullptr, 10);
        } else if (k == "budget_mb") {
            cfg.reclaimBudgetMb = std::strtoull(v.c_str(), nullptr, 10);
        } else if (k == "idle_sec") {
            cfg.coldIdleSec = std::strtoull(v.c_str(), nullptr, 10);
        } else if (k == "sparse_mprotect") {
            cfg.sparseMprotect = (v == "1" || v == "true" || v == "on");
        }
    }
    ConfigureGlobal(cfg);
    cfg = GetGlobalConfig();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
        "PagerConfig(file=%{public}s): backing=%{public}s reclaim=%{public}s clusterPages=%{public}llu(%{public}lluKB) budget=%{public}lluMB idleSec=%{public}llu sparseMprot=%{public}d",
        cfgPath.c_str(), BackingModeStr(cfg.backingMode), ReclaimModeStr(cfg.reclaimMode),
        static_cast<unsigned long long>(cfg.clusterPages),
        static_cast<unsigned long long>((cfg.clusterPages * PAGE) >> 10),
        static_cast<unsigned long long>(cfg.reclaimBudgetMb),
        static_cast<unsigned long long>(cfg.coldIdleSec),
        int(cfg.sparseMprotect));
}

void HmDataPager::SetBackingDir(const std::string &dir) {
    std::lock_guard<std::mutex> lock(gConfigMutex);
    gBackingDir = dir;
    if (gBackingDir.empty()) return;
    (void)mkdir(gBackingDir.c_str(), 0700);
    // Clean any stale hm_pager_*.bin files from a previous crashed run.
    DIR *dp = opendir(gBackingDir.c_str());
    if (dp) {
        size_t cleaned = 0;
        while (struct dirent *ent = readdir(dp)) {
            if (std::strncmp(ent->d_name, "hm_pager_", 9) == 0) {
                std::string full = gBackingDir + "/" + ent->d_name;
                if (unlink(full.c_str()) == 0) ++cleaned;
            }
        }
        closedir(dp);
        if (cleaned > 0) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "Cleaned %{public}zu stale pager temp files in %{public}s", cleaned, gBackingDir.c_str());
        }
    }
}

uint64_t HmDataPager::CurrentVmRssMb(uint64_t *fileMb) {
    char status[4096];
    ReadProcFile("/proc/self/status", status, sizeof(status));
    if (fileMb) *fileMb = ParseBufKb(status, "RssFile:") / 1024;
    return ParseBufKb(status, "VmRSS:") / 1024;
}

uint64_t HmDataPager::CurrentPssMb() {
    const uint64_t pss = ParseProcKb("/proc/self/smaps_rollup", "Pss:") / 1024;
    return pss > 0 ? pss : CurrentVmRssMb();
}

uint64_t HmDataPager::CurrentMemAvailMb() {
    return ParseProcKb("/proc/meminfo", "MemAvailable:") / 1024;
}

void HmDataPager::LogGlobalMemStats(int round, size_t liveProcs) {
    char statusBuf[4096];
    char smapsBuf[4096];
    char meminfoBuf[4096];
    ReadProcFile("/proc/self/status", statusBuf, sizeof(statusBuf));
    ReadProcFile("/proc/self/smaps_rollup", smapsBuf, sizeof(smapsBuf));
    ReadProcFile("/proc/meminfo", meminfoBuf, sizeof(meminfoBuf));
    const uint64_t vmSizeGb = ParseBufKb(statusBuf, "VmSize:") / (1024 * 1024);
    const uint64_t vmRssMb = ParseBufKb(statusBuf, "VmRSS:") / 1024;
    const uint64_t rssAnonMb = ParseBufKb(statusBuf, "RssAnon:") / 1024;
    const uint64_t rssFileMb = ParseBufKb(statusBuf, "RssFile:") / 1024;
    const uint64_t rssShmemMb = ParseBufKb(statusBuf, "RssShmem:") / 1024;
    const uint64_t vmSwapMb = ParseBufKb(statusBuf, "VmSwap:") / 1024;
    const uint64_t threads = ParseBufKb(statusBuf, "Threads:");
    const uint64_t pssMb = ParseBufKb(smapsBuf, "Pss:") / 1024;
    const uint64_t swapPssMb = ParseBufKb(smapsBuf, "SwapPss:") / 1024;
    const uint64_t memAvailMb = ParseBufKb(meminfoBuf, "MemAvailable:") / 1024;
    const uint64_t swapFreeMb = ParseBufKb(meminfoBuf, "SwapFree:") / 1024;
    const size_t vmas = CachedSelfVmaCount(true);
    const uint64_t cleanMb = (gSharedCleanPages.load(std::memory_order_relaxed) * PAGE) / (1024 * 1024);
    const uint64_t rebasedMb = (gRebasedMemfdPages.load(std::memory_order_relaxed) * PAGE) / (1024 * 1024);
    const uint64_t anonMb = (gAnonFallbackPages.load(std::memory_order_relaxed) * PAGE) / (1024 * 1024);
    const uint64_t reclaimedMb = gBgReclaimedBytes.load(std::memory_order_relaxed) >> 20;
    const uint64_t reclaimRounds = gBgReclaimRounds.load(std::memory_order_relaxed);
    const uint64_t loadCalls = gLoadCalls.load(std::memory_order_relaxed);
    const uint64_t loadTotalUs = gLoadTotalUs.load(std::memory_order_relaxed);
    const uint64_t avgFaultUs = loadCalls > 0 ? (loadTotalUs / loadCalls) : 0;
    const uint64_t spMaps = gSparseMprotMaps.load(std::memory_order_relaxed);
    const uint64_t spHits = gSparseMprotHits.load(std::memory_order_relaxed);
    const auto cfg = GetGlobalConfig();

    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
        "SimMemStats#%{public}d procs=%{public}zu thr=%{public}llu VmSize=%{public}lluGB VmRSS=%{public}lluMB(anon=%{public}llu file=%{public}llu shmem=%{public}llu) PSS=%{public}lluMB VmSwap=%{public}lluMB(SwapPss=%{public}lluMB) MemAvail=%{public}lluMB SwapFree=%{public}lluMB vmas=%{public}zu pager(clean=%{public}lluMB rebased=%{public}lluMB anon=%{public}lluMB bgReclaimed=%{public}lluMB/%{public}llu faults=%{public}llu/%{public}lluus sp=%{public}d:%{public}llu/%{public}llu mode=%{public}s/%{public}s/%{public}lluKB)",
        round, liveProcs,
        static_cast<unsigned long long>(threads),
        static_cast<unsigned long long>(vmSizeGb),
        static_cast<unsigned long long>(vmRssMb),
        static_cast<unsigned long long>(rssAnonMb),
        static_cast<unsigned long long>(rssFileMb),
        static_cast<unsigned long long>(rssShmemMb),
        static_cast<unsigned long long>(pssMb),
        static_cast<unsigned long long>(vmSwapMb),
        static_cast<unsigned long long>(swapPssMb),
        static_cast<unsigned long long>(memAvailMb),
        static_cast<unsigned long long>(swapFreeMb),
        vmas,
        static_cast<unsigned long long>(cleanMb),
        static_cast<unsigned long long>(rebasedMb),
        static_cast<unsigned long long>(anonMb),
        static_cast<unsigned long long>(reclaimedMb),
        static_cast<unsigned long long>(reclaimRounds),
        static_cast<unsigned long long>(loadCalls),
        static_cast<unsigned long long>(avgFaultUs),
        int(cfg.sparseMprotect),
        static_cast<unsigned long long>(spMaps),
        static_cast<unsigned long long>(spHits),
        BackingModeStr(cfg.backingMode),
        ReclaimModeStr(cfg.reclaimMode),
        static_cast<unsigned long long>((cfg.clusterPages * PAGE) >> 10));
    {
        uint32_t holdLine = 0;
        uint64_t holdTid = 0;
        uint64_t heldMs = 0;
        if (hm_mach_hub_lock_holder(&holdLine, &holdTid, &heldMs) && heldMs >= 250) {
            char comm[64] = {};
            char path[64] = {};
            std::snprintf(path, sizeof(path), "/proc/self/task/%llu/comm",
                static_cast<unsigned long long>(holdTid));
            if (FILE *fp = std::fopen(path, "r")) {
                if (std::fgets(comm, sizeof(comm), fp)) {
                    size_t n = std::strlen(comm);
                    while (n > 0 && (comm[n - 1] == '\n' || comm[n - 1] == '\r')) comm[--n] = '\0';
                }
                std::fclose(fp);
            }
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                "SimHubLockHeld#%{public}d line=%{public}u tid=%{public}llu comm=%{public}s heldMs=%{public}llu",
                round, holdLine, static_cast<unsigned long long>(holdTid),
                comm[0] ? comm : "?", static_cast<unsigned long long>(heldMs));
        }
    }
    if (round == 1 || round == 2 || round == 4) {
        LogSelfVmaBreakdown(round == 1 ? "round1" : (round == 2 ? "round2" : "round4"));
    }
    if (round == 3 || round == 6) {
        std::ifstream in("/proc/self/smaps");
        if (in.is_open()) {
            // 0:ioscache 1:cacheData 2:hmPager 3:sysSo 4:anonUnnamed 5:anonNamed
            // 6:memfdOther 7:devDma 8:targetSo 9:iosRoot 10:ohosSo 11:other
            constexpr int kN = 12;
            uint64_t pssKb[kN] {}, rssKb[kN] {}, swpKb[kN] {};
            struct BucketAgg { uint64_t pssKb = 0, rssKb = 0, swpKb = 0, vmas = 0; };
            std::unordered_map<std::string, BucketAgg> detailed;
            int cur = 11;
            std::string curKey = "other";
            std::string line;
            while (std::getline(in, line)) {
                if (!line.empty() && std::isxdigit(static_cast<unsigned char>(line[0])) &&
                    line.find('-') != std::string::npos) {
                    const size_t pathPos = line.find_first_of("/[");
                    if (pathPos == std::string::npos) {
                        cur = 4;
                        curKey = "<anon-unnamed>";
                    } else {
                        const char *p = line.c_str() + pathPos;
                        if (std::strstr(p, "libhm_ioscache")) { cur = 0; curKey = "libhm_ioscache.so"; }
                        else if (std::strstr(p, "cache-data")) { cur = 1; curKey = "cache-data.pack"; }
                        else if (std::strstr(p, "hm_pager_") || std::strstr(p, "hm_cache_data")) {
                            cur = 2;
                            curKey = std::strstr(p, "hm_cache_data") ? "hm_cache_data" : "hm_pager";
                        } else if (std::strstr(p, "libhm_sys_")) { cur = 3; curKey = "libhm_sys_*.so"; }
                        else if (std::strstr(p, "libhm_target_")) { cur = 8; curKey = "libhm_target_*.so"; }
                        else if (p[0] == '[') {
                            cur = 5;
                            curKey.assign(p);
                            if (curKey.size() > 28) curKey.resize(28);
                        } else if (std::strstr(p, "memfd:")) {
                            cur = 6;
                            const char *m = std::strstr(p, "memfd:");
                            curKey.assign(m);
                            const size_t del = curKey.find(" (deleted)");
                            if (del != std::string::npos) curKey.resize(del);
                            for (size_t i = curKey.size(); i > 6; --i) {
                                if (curKey[i - 1] == '_' || curKey[i - 1] == '-') {
                                    bool allHex = true;
                                    for (size_t j = i; j < curKey.size(); ++j) {
                                        if (!std::isxdigit(static_cast<unsigned char>(curKey[j]))) { allHex = false; break; }
                                    }
                                    if (allHex && i < curKey.size()) { curKey.resize(i - 1); break; }
                                }
                            }
                        } else if (std::strstr(p, "/dev/") || std::strstr(p, "dmabuf") ||
                                   std::strstr(p, "ashmem") || std::strstr(p, "gralloc")) {
                            cur = 7;
                            const char *sl = std::strrchr(p, '/');
                            curKey = sl ? std::string("/dev/") + (sl + 1) : std::string(p);
                        } else if (std::strstr(p, "/system/") || std::strstr(p, "/vendor/") ||
                                   std::strstr(p, "/lib/") || std::strstr(p, "/el1/bundle/libs/")) {
                            cur = 10;
                            curKey = std::strstr(p, "/el1/bundle/libs/") ? "ohos:bundle/libs" : "ohos:/system+vendor";
                        } else if (std::strstr(p, "ios-root") || std::strstr(p, "Containers") ||
                                   std::strstr(p, "/System/Library/") || std::strstr(p, "/var/") ||
                                   std::strstr(p, "/el2/")) {
                            cur = 9;
                            const char *dot = std::strrchr(p, '.');
                            if (dot && std::strlen(dot) <= 10 && std::strchr(dot, '/') == nullptr) {
                                curKey = std::string("ios:*") + dot;
                            } else {
                                const char *sl = std::strrchr(p, '/');
                                curKey = sl ? std::string("ios:") + (sl + 1) : "ios:other";
                            }
                        } else {
                            cur = 11;
                            const char *sl = std::strrchr(p, '/');
                            curKey = sl ? std::string("other:") + (sl + 1) : std::string(p);
                        }
                    }
                    ++detailed[curKey].vmas;
                } else if (line.compare(0, 4, "Pss:") == 0) {
                    const uint64_t v = std::strtoull(line.c_str() + 4, nullptr, 10);
                    pssKb[cur] += v;
                    detailed[curKey].pssKb += v;
                } else if (line.compare(0, 4, "Rss:") == 0) {
                    const uint64_t v = std::strtoull(line.c_str() + 4, nullptr, 10);
                    rssKb[cur] += v;
                    detailed[curKey].rssKb += v;
                } else if (line.compare(0, 8, "SwapPss:") == 0) {
                    const uint64_t v = std::strtoull(line.c_str() + 8, nullptr, 10);
                    swpKb[cur] += v;
                    detailed[curKey].swpKb += v;
                }
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "SimPssBreakdown#%{public}d ioscache=%{public}llu/%{public}lluMB cacheData=%{public}llu/%{public}lluMB hmPager=%{public}llu/%{public}lluMB sysSo=%{public}llu/%{public}lluMB targetSo=%{public}llu/%{public}lluMB anon=%{public}llu/%{public}lluMB(swp=%{public}lluMB) anonNamed=%{public}llu/%{public}lluMB(swp=%{public}lluMB) memfdOther=%{public}llu/%{public}lluMB devDma=%{public}llu/%{public}lluMB iosRoot=%{public}llu/%{public}lluMB ohosSo=%{public}llu/%{public}lluMB other=%{public}llu/%{public}lluMB",
                round,
                (unsigned long long)(pssKb[0] >> 10), (unsigned long long)(rssKb[0] >> 10),
                (unsigned long long)(pssKb[1] >> 10), (unsigned long long)(rssKb[1] >> 10),
                (unsigned long long)(pssKb[2] >> 10), (unsigned long long)(rssKb[2] >> 10),
                (unsigned long long)(pssKb[3] >> 10), (unsigned long long)(rssKb[3] >> 10),
                (unsigned long long)(pssKb[8] >> 10), (unsigned long long)(rssKb[8] >> 10),
                (unsigned long long)(pssKb[4] >> 10), (unsigned long long)(rssKb[4] >> 10), (unsigned long long)(swpKb[4] >> 10),
                (unsigned long long)(pssKb[5] >> 10), (unsigned long long)(rssKb[5] >> 10), (unsigned long long)(swpKb[5] >> 10),
                (unsigned long long)(pssKb[6] >> 10), (unsigned long long)(rssKb[6] >> 10),
                (unsigned long long)(pssKb[7] >> 10), (unsigned long long)(rssKb[7] >> 10),
                (unsigned long long)(pssKb[9] >> 10), (unsigned long long)(rssKb[9] >> 10),
                (unsigned long long)(pssKb[10] >> 10), (unsigned long long)(rssKb[10] >> 10),
                (unsigned long long)(pssKb[11] >> 10), (unsigned long long)(rssKb[11] >> 10));
            std::vector<std::pair<uint64_t, std::string>> ranked;
            ranked.reserve(detailed.size());
            for (const auto &kv : detailed) {
                if ((kv.second.pssKb >> 10) >= 4 || kv.second.vmas >= 200) {
                    ranked.emplace_back(kv.second.pssKb, kv.first);
                }
            }
            std::sort(ranked.begin(), ranked.end(), [](const auto &a, const auto &b) { return a.first > b.first; });
            std::string topStr;
            for (size_t i = 0; i < ranked.size() && i < 14; ++i) {
                const auto &agg = detailed[ranked[i].second];
                if (i) topStr += ' ';
                topStr += ranked[i].second + "=" +
                    std::to_string(agg.pssKb >> 10) + "/" +
                    std::to_string(agg.rssKb >> 10) + "MB(" +
                    std::to_string(agg.vmas) + "v)";
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
                "SimPssTop#%{public}d %{public}s", round, topStr.c_str());
        }
    }
}

void HmDataPager::SetClusterPages(uint64_t pages) {
    clusterPagesOverride_ = std::clamp<uint64_t>(pages ? pages : 32, 1, kMaxClusterPages);
    clusterPages_ = clusterPagesOverride_;
}

void HmDataPager::SetEphemeralAnon(bool ephemeral) {
    ephemeralAnon_ = ephemeral;
}

void HmDataPager::SetForeground(bool foreground) {
    isForeground_.store(foreground, std::memory_order_relaxed);
}

void HmDataPager::SetRecordHotClusters(bool record) {
    recordHotClusters_ = record;
}

size_t HmDataPager::CachedSelfVmaCount(bool backgroundSweep) {
    static std::atomic<uint64_t> sLastCheckSec {0};
    static std::atomic<size_t> sCachedVmas {0};
    const uint64_t now = MonotonicSec();
    uint64_t prev = sLastCheckSec.load(std::memory_order_relaxed);
    // Only the 8 s lifecycle sweep may reuse a recent, low-pressure snapshot.
    // Refresh on the next sweep even during continuous input. Launch guards
    // retain their normal one-second cadence.
    const size_t cached = sCachedVmas.load(std::memory_order_relaxed);
    if (backgroundSweep && cached != 0 && cached < 44000 && now - prev < 16 &&
        IsInInteractionQuietWindow()) {
        return cached;
    }
    if (now != prev && sLastCheckSec.compare_exchange_strong(
            prev, now, std::memory_order_relaxed)) {
        const size_t v = CountSelfVmas();
        sCachedVmas.store(v, std::memory_order_relaxed);
        return v;
    }
    return sCachedVmas.load(std::memory_order_relaxed);
}

size_t HmDataPager::RecordedHotClusterCount() {
    return std::min<size_t>(
        gHotClusterCount.load(std::memory_order_acquire),
        kMaxRecordedHotClusters);
}

std::vector<HmHotCluster> HmDataPager::SnapshotHotClusters(size_t maxCount) {
    const size_t n = std::min<size_t>(
        gHotClusterCount.load(std::memory_order_acquire),
        kMaxRecordedHotClusters);
    std::vector<HmHotCluster> out;
    out.reserve(std::min(n, maxCount));
    for (size_t i = 0; i < n && out.size() < maxCount; ++i) {
        const HmHotCluster c = gHotClusterBuf[i];
        bool dup = false;
        for (const auto &prev : out) {
            if (prev.mappingIdx == c.mappingIdx &&
                prev.clusterStartPage == c.clusterStartPage) {
                dup = true;
                break;
            }
        }
        if (!dup) out.push_back(c);
    }
    return out;
}

bool HmDataPager::LoadHotClustersFromDisk(const std::string &path) {
    if (path.empty()) return false;
    const int fd = open(path.c_str(), O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;
    uint32_t hdr[3] {};
    const ssize_t nh = read(fd, hdr, sizeof(hdr));
    if (nh != static_cast<ssize_t>(sizeof(hdr)) || hdr[0] != 0x484D4843U || hdr[1] != 1U ||
        hdr[2] == 0 || hdr[2] > kMaxRecordedHotClusters) {
        close(fd);
        return false;
    }
    const uint32_t count = hdr[2];
    std::vector<HmHotCluster> tmp(count);
    const size_t bodyBytes = size_t(count) * sizeof(HmHotCluster);
    const ssize_t nb = read(fd, tmp.data(), bodyBytes);
    close(fd);
    if (nb != static_cast<ssize_t>(bodyBytes)) return false;
    if (gHotClusterCount.load(std::memory_order_acquire) == 0) {
        std::memcpy(gHotClusterBuf, tmp.data(), bodyBytes);
        gHotClusterCount.store(count, std::memory_order_release);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
            "Loaded %{public}u persisted hot clusters from %{public}s", count, path.c_str());
        return true;
    }
    return false;
}

bool HmDataPager::SaveHotClustersToDisk(const std::string &path) {
    if (path.empty()) return false;
    auto clusters = SnapshotHotClusters(kMaxRecordedHotClusters);
    if (clusters.empty()) return false;
    const std::string tmpPath = path + ".tmp";
    const int fd = open(tmpPath.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    if (fd < 0) return false;
    uint32_t hdr[3] { 0x484D4843U, 1U, static_cast<uint32_t>(clusters.size()) };
    const size_t bodyBytes = clusters.size() * sizeof(HmHotCluster);
    const bool ok =
        (write(fd, hdr, sizeof(hdr)) == static_cast<ssize_t>(sizeof(hdr))) &&
        (write(fd, clusters.data(), bodyBytes) == static_cast<ssize_t>(bodyBytes));
    close(fd);
    if (!ok) {
        unlink(tmpPath.c_str());
        return false;
    }
    if (rename(tmpPath.c_str(), path.c_str()) != 0) {
        unlink(tmpPath.c_str());
        return false;
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosPager",
        "Saved %{public}zu hot clusters to %{public}s", clusters.size(), path.c_str());
    return true;
}
