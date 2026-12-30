#include "vpm_simulator_internal.h"
#include "execution_probe/process_profile.h"
#include "execution_probe/webkit_bridge.h"
#include "../graphics/metal_objc_ffi.h"
#include "cache_image.h"
#include "entry_prologue.h"
#include "execution_probe.h"
#include "guest_files.h"
#include "harmonios.h"
#include "hm_log.h"
#include "mem_probe.h"
#include "objc_aot.h"
#include "rootfs_pack.h"
#include "system_library_name.h"
#include "vpm_memory_pressure.h"
#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <filesystem>
#include <fstream>
#include <signal.h>
#include <sys/resource.h>
#include <sys/stat.h>
#if defined(__linux__) || defined(__OHOS__)
#include <sched.h>
#include <sys/prctl.h>
#endif
#include <sys/syscall.h>
#include <thread>
#include <unistd.h>

namespace harmonios::vpm_sim {

const HmTargetDescriptor *OpenBundleDescriptor(const std::string &soname, int flags)
{
    if (soname.empty()) return nullptr;
    static std::mutex s_dlMutex;
    static std::unordered_map<std::string, const HmTargetDescriptor *> s_cachedDescs;
    std::lock_guard<std::mutex> dlLock(s_dlMutex);
    auto it = s_cachedDescs.find(soname);
    if (it != s_cachedDescs.end() && it->second) {
        return it->second;
    }
    const char *envSlot = std::getenv("HM_VM_SLOT");
    const std::string effectiveSoname = hm::SystemLibraryName(soname, envSlot);
    void *h = dlopen(effectiveSoname.c_str(), flags);
    if (!h && effectiveSoname[0] != '/') {
        const char *prefixes[] = {
            "/data/storage/el1/bundle/libs/arm64/",
            "/data/storage/el1/bundle/hmruntime/libs/arm64/",
            "/data/storage/el1/bundle/iossystm/libs/arm64/",
        };
        for (const char *prefix : prefixes) {
            const std::string full = std::string(prefix) + effectiveSoname;
            if ((h = dlopen(full.c_str(), flags)) != nullptr) {
                break;
            }
        }
        // Installed guest HAP target libraries (`libhm_target_<modName>.so`) live under
        // `/data/storage/el1/bundle/<modName>/libs/arm64/`.
        if (!h && soname.rfind("libhm_target_", 0) == 0 &&
            soname.size() > 16 && soname.substr(soname.size() - 3) == ".so") {
            const std::string modName = soname.substr(13, soname.size() - 16);
            const std::string candidates[] = {
                "/data/storage/el1/bundle/" + modName + "/libs/arm64/" + soname,
                "/data/storage/el1/bundle/" + modName + "/libs/arm64-v8a/" + soname,
            };
            for (const auto &full : candidates) {
                if ((h = dlopen(full.c_str(), flags)) != nullptr) {
                    break;
                }
            }
        }
        // Fallback: scan installed `guest_*` HAPs for custom library names (`libhm_app_*.so`, etc.).
        if (!h) {
            if (DIR *haps = opendir("/data/storage/el2/base/haps")) {
                while (struct dirent *ent = readdir(haps)) {
                    const std::string modName = ent->d_name;
                    if (modName.rfind("guest_", 0) != 0) continue;
                    const std::string full = "/data/storage/el1/bundle/" + modName + "/libs/arm64/" + soname;
                    if ((h = dlopen(full.c_str(), flags)) != nullptr) {
                        break;
                    }
                }
                closedir(haps);
            }
        }
    }
    if (!h) return nullptr;
    using DescribeFn = const HmTargetDescriptor *(*)();
    auto describe = reinterpret_cast<DescribeFn>(dlsym(h, "hm_target_descriptor_v1"));
    const HmTargetDescriptor *desc = describe ? describe() : nullptr;
    if (desc) {
        s_cachedDescs[soname] = desc;
    }
    return desc;
}


namespace {

bool PreadBundleFdExact(int fd, void *buf, size_t len, uint64_t off)
{
    if (hm_rootfs_pack_is_fd(fd)) {
        size_t got = 0;
        return hm_rootfs_pack_read(fd, static_cast<uint8_t *>(buf), len, static_cast<int64_t>(off), &got) == 0 &&
               got == len;
    }
    return pread(fd, buf, len, static_cast<off_t>(off)) == static_cast<ssize_t>(len);
}

uint64_t ReadMachoCodeEndFromFd(int fd, uint64_t fileSize, uint32_t *outSigOff, uint32_t *outSigSize)
{
    if (outSigOff) *outSigOff = 0;
    if (outSigSize) *outSigSize = 0;
    uint32_t hdr[8] {};
    if (!PreadBundleFdExact(fd, hdr, sizeof(hdr), 0)) return fileSize;
    if (hdr[0] != 0xfeedfacfU) return fileSize; // MH_MAGIC_64
    const uint32_t ncmds = hdr[4];
    const uint32_t sizeofcmds = hdr[5];
    if (ncmds == 0 || sizeofcmds == 0 || sizeofcmds > 1024 * 1024) return fileSize;
    std::vector<uint8_t> cmds(sizeofcmds);
    if (!PreadBundleFdExact(fd, cmds.data(), sizeofcmds, 32)) return fileSize;
    size_t off = 0;
    for (uint32_t i = 0; i < ncmds && off + 8 <= cmds.size(); ++i) {
        uint32_t cmd = 0, cmdsize = 0;
        std::memcpy(&cmd, cmds.data() + off, 4);
        std::memcpy(&cmdsize, cmds.data() + off + 4, 4);
        if (cmdsize < 8 || off + cmdsize > cmds.size()) break;
        if (cmd == 0x1dU && cmdsize >= 16) { // LC_CODE_SIGNATURE
            uint32_t dataoff = 0, datasize = 0;
            std::memcpy(&dataoff, cmds.data() + off + 8, 4);
            std::memcpy(&datasize, cmds.data() + off + 12, 4);
            if (outSigOff) *outSigOff = dataoff;
            if (outSigSize) *outSigSize = datasize;
            if (dataoff > 0 && dataoff <= fileSize) return dataoff;
        }
        off += cmdsize;
    }
    return fileSize;
}


} // namespace

bool TryLazyLoadSystemAotBundle(const char *hostPath, int fd, HmLazyAotBundleResult &out)
{
    if (!hostPath || !hostPath[0] || fd < 0) return false;
    std::string soname;
    std::string guestPath;
    {
        auto &sim = Sim();
        std::lock_guard<std::mutex> lock(sim.mutex);
        const std::string &root = sim.config.iosRoot;
        if (root.empty()) return false;
        std::string hp(hostPath);
        if (hm_rootfs_pack_is_fd(fd)) {
            if (hp.empty() || hp[0] != '/') return false;
            guestPath = hp;
        } else {
            std::string normRoot = root;
            while (normRoot.size() > 1 && normRoot.back() == '/') normRoot.pop_back();
            if (hp.size() <= normRoot.size() || hp.compare(0, normRoot.size(), normRoot) != 0 ||
                hp[normRoot.size()] != '/') {
                return false;
            }
            guestPath = hp.substr(normRoot.size());
        }
        // Never intercept the calling process's own main executable (which dyld
        // opens to inspect headers/code-signature and already has targetView),
        // nor standalone daemons living under *.framework/Support/ or Executables/.
        const auto &curArgv = hm::probe::CurrentSession().customArgv;
        if (!curArgv.empty() && curArgv[0] == guestPath) {
            return false;
        }
        if (guestPath.find("/Support/") != std::string::npos ||
            guestPath.find("/Executables/") != std::string::npos ||
            guestPath.find("/XPCServices/") != std::string::npos ||
            guestPath.find(".appex/") != std::string::npos ||
            guestPath.find(".app/") != std::string::npos) {
            return false;
        }
        const bool isCameraProvider = (guestPath == "/System/Library/MediaCapture/ISP.mediacapture");
        if (!isCameraProvider &&
            guestPath.find(".bundle/") == std::string::npos &&
            guestPath.find(".plugin/") == std::string::npos &&
            guestPath.find(".framework/") == std::string::npos &&
            guestPath.find(".dylib") == std::string::npos) {
            return false;
        }
        // Standalone Mach-O executables (MH_EXECUTE = 2) are never dlopen()'d
        // into another process (e.g. lsd scanning .appex/app binaries via
        // read-only mmap). Only MH_DYLIB (6) / MH_BUNDLE (8) can be lazy-loaded.
        uint32_t mhHdr[4] {};
        if (PreadBundleFdExact(fd, mhHdr, sizeof(mhHdr), 0)) {
            if (mhHdr[0] == 0xfeedfacfU && mhHdr[3] == 2U /* MH_EXECUTE */) {
                return false;
            }
        }
        if (isCameraProvider) {
            soname = "libhm_sys_isp_mediacapture.so";
        } else {
            auto it = sim.targetByGuestPath.find(guestPath);
            if (it == sim.targetByGuestPath.end()) return false;
            soname = it->second;
        }
    }
    const HmTargetDescriptor *desc = OpenBundleDescriptor(soname, RTLD_NOW | RTLD_LOCAL);
    if (!desc || desc->abiVersion != HM_TARGET_DESCRIPTOR_ABI_VERSION ||
        !desc->image || !desc->span || !desc->segments || !desc->segmentCount) {
        return false;
    }
    HmSignedGuestLimits limits {};
    limits.maxSpan = 256ULL * 1024 * 1024;
    limits.maxSegments = 64;
    const std::string mapErr = hm_map_signed_guest_view(desc->image, out.alias, 0, limits);
    if (!mapErr.empty() || out.alias.base == reinterpret_cast<void *>(-1) || !out.alias.entry) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
            "Lazy AOT bundle map failed for %{public}s (%{public}s): %{public}s",
            guestPath.c_str(), soname.c_str(), mapErr.c_str());
        return false;
    }
    struct stat st {};
    if (hm_rootfs_pack_is_fd(fd)) {
        std::string canon;
        if (hm_rootfs_pack_fstat(fd, st, canon) != 0 || st.st_size <= 0) {
            out.alias.Clear();
            return false;
        }
    } else if (fstat(fd, &st) != 0 || st.st_size <= 0) {
        out.alias.Clear();
        return false;
    }
    const uint64_t fileSize = static_cast<uint64_t>(st.st_size);
    uint32_t sigOff = 0, sigSize = 0;
    const uint64_t codeEnd = ReadMachoCodeEndFromFd(fd, fileSize, &sigOff, &sigSize);
    out.view.relativePath = guestPath.size() > 1 && guestPath[0] == '/' ? guestPath.substr(1) : guestPath;
    out.view.image = static_cast<uint8_t *>(out.alias.entry);
    out.view.span = desc->span;
    out.view.fileSize = fileSize;
    out.view.sliceOffset = 0;
    out.view.signatureOffset = sigOff;
    out.view.signatureSize = sigSize;
    out.view.codeEnd = codeEnd;
    out.view.segments.clear();
    out.view.segments.reserve(desc->segmentCount);
    const auto *segs = static_cast<const HmTargetSegment *>(desc->segments);
    for (size_t i = 0; i < desc->segmentCount; ++i) {
        HmEmbeddedDylibSegment es {};
        es.vmOffset = segs[i].offset;
        es.vmSize = segs[i].size;
        es.fileOffset = segs[i].offset;
        es.fileSize = segs[i].size;
        es.protection = static_cast<uint32_t>(segs[i].protection & 7U);
        out.view.segments.push_back(es);
    }
    return true;
}

void RunVirtualProcessThread(SpawnJob job)
{
    auto &sim = Sim();
    std::string iosRoot;
    {
        std::lock_guard<std::mutex> lock(sim.mutex);
        iosRoot = sim.config.iosRoot;
        uint64_t nowNs = 0;
        hm_guest_clock(nullptr, 0, &nowNs);
        sim.liveProcs[job.pid] = LiveProcRecord {
            job.pid, job.ppid, job.guestExecutable, job.targetSoname, nowNs, 0, 0
        };
        auto isUserAppExe = [](const std::string &e) {
            if (e.find(".appex/") != std::string::npos) return false;
            const bool inApps =
                e.find("/Applications/") != std::string::npos ||
                e.find("/Bundle/Application/") != std::string::npos;
            if (!inApps) return false;
            if (e.find("SpringBoard") != std::string::npos ||
                (e.find("Carousel") != std::string::npos || IsTvLauncher(e)) ||
                e.find("AssistiveTouch") != std::string::npos ||
                e.find("InputUI") != std::string::npos ||
                e.find("Spotlight") != std::string::npos ||
                e.find("PosterBoard") != std::string::npos ||
                e.find("WidgetRenderer") != std::string::npos ||
                e.find("ClockAngel") != std::string::npos) {
                return false;
            }
            return true;
        };
        if (isUserAppExe(job.guestExecutable)) {
            const uint32_t prevFg = sim.foregroundAppPid;
            if (prevFg != 0 && prevFg != job.pid) {
                auto pit = sim.liveProcs.find(prevFg);
                if (pit != sim.liveProcs.end() && pit->second.backgroundedNs == 0) {
                    pit->second.backgroundedNs = nowNs;
                }
                for (auto &kv : sim.liveProcs) {
                    if (kv.second.ownerAppPid == prevFg && kv.second.backgroundedNs == 0) {
                        kv.second.backgroundedNs = nowNs;
                    }
                }
            }
            sim.foregroundAppPid = job.pid;
        } else if (job.guestExecutable.find("com.apple.WebKit.") != std::string::npos) {
            sim.liveProcs[job.pid].ownerAppPid = sim.foregroundAppPid;
        }
    }

    HmSignedGuestView reusedCacheView;
    for (;;) {
#if defined(__linux__) || defined(__OHOS__)
        {
            const size_t slash = job.guestExecutable.find_last_of('/');
            const char *base = (slash != std::string::npos && slash + 1 < job.guestExecutable.size())
                ? job.guestExecutable.c_str() + slash + 1
                : job.guestExecutable.c_str();
            char tname[16] {};
            std::snprintf(tname, sizeof(tname), "p%u:%s", job.pid, base);
            prctl(PR_SET_NAME, tname, 0, 0, 0);
        }
#endif
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "VPM launch pid=%{public}u ppid=%{public}u uid=%{public}u exe=%{public}s so=%{public}s argc=%{public}zu arg1=%{public}s",
            job.pid, job.ppid, job.uid, job.guestExecutable.c_str(),
            job.targetSoname.c_str(), job.argv.size(),
            job.argv.size() >= 2 ? job.argv[1].c_str() : "");

        // Start chronod immediately in parallel with backboardd/SpringBoard

        const bool isAppex = job.guestExecutable.find(".appex/") != std::string::npos;
        const bool isWallpaperPosterAppex =
            job.guestExecutable.find("CollectionsPoster.appex/") != std::string::npos ||
            job.guestExecutable.find("MercuryPosterExtension.appex/") != std::string::npos ||
            job.guestExecutable.find("InfographPoster.appex/") != std::string::npos ||
            job.guestExecutable.find("PhotosPosterProvider.appex/") != std::string::npos ||
            job.guestExecutable.find("LoadingPoster.appex/") != std::string::npos ||
            job.guestExecutable.find("NullPoster.appex/") != std::string::npos;
        const bool isControlCenter =
            job.guestExecutable.find("ControlCenter") != std::string::npos ||
            job.guestExecutable.find("ToggleAirplaneModeExtension") != std::string::npos ||
            job.guestExecutable.find("ToggleCellularDataModeExtension") != std::string::npos ||
            job.guestExecutable.find("PersonalHotspotControlExtension") != std::string::npos ||
            job.guestExecutable.find("WiFiSettingsControlsExtension") != std::string::npos ||
            job.guestExecutable.find("WirelessModemSettingsControlsExtension") != std::string::npos ||
            job.guestExecutable.find("DisplayAndBrightnessSettingsExtension") != std::string::npos ||
            job.guestExecutable.find("SoundAndHapticsControls") != std::string::npos ||
            job.guestExecutable.find("LauncherControlExtension") != std::string::npos;
        const bool isWeatherWidget =
            job.guestExecutable.find("WeatherWidget.appex/") != std::string::npos;
        // Never skip any iOS system service or extension: rely on HmDataPager's
        // single-VMA clean mappings and transparent cold read-only reclamation
        // (ReclaimGlobalIfNeeded) to keep VMA count and physical RSS bounded.
        HmDataPager::ReclaimGlobalIfNeeded(36000, 1800);

        const HmTargetDescriptor *desc = OpenBundleDescriptor(job.targetSoname, RTLD_NOW | RTLD_LOCAL);
        if (!desc) {
            const char *dlErr = dlerror();
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                "VPM dlopen/descriptor failed pid=%{public}u so=%{public}s err=%{public}s",
                job.pid, job.targetSoname.c_str(), dlErr ? dlErr : "unknown");
            hm_vpm_mark_process_exited(job.pid, 127 << 8);
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.liveProcs.erase(job.pid);
            sim.recentExits.push_back({job.pid, job.guestExecutable, "dlopen-failed", 0, 0});
            if (sim.recentExits.size() > 24) sim.recentExits.pop_front();
            return;
        }

        uint64_t launchStartNs = 0;
        hm_guest_clock(nullptr, 0, &launchStartNs);
        uint64_t bootNs = sim.bootStartNs.load(std::memory_order_relaxed);
        if (bootNs == 0) {
            sim.bootStartNs.compare_exchange_strong(bootNs, launchStartNs, std::memory_order_relaxed);
            bootNs = sim.bootStartNs.load(std::memory_order_relaxed);
        }

        std::shared_ptr<const std::vector<uint8_t>> expectedBytes;
        {
            static std::mutex s_expectedMutex;
            static std::unordered_map<std::string, std::shared_ptr<const std::vector<uint8_t>>> s_expectedCache;
            const std::string cacheKey = job.hostExecutable + "|" +
                std::to_string(reinterpret_cast<uintptr_t>(desc));
            {
                std::lock_guard<std::mutex> lock(s_expectedMutex);
                auto it = s_expectedCache.find(cacheKey);
                if (it != s_expectedCache.end()) {
                    expectedBytes = it->second;
                }
            }
            if (!expectedBytes) {
                auto built = std::make_shared<std::vector<uint8_t>>();
                const std::string expErr = ExpectedTargetBytes(*desc, job.hostExecutable, *built);
                if (!expErr.empty()) {
                    OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                        "VPM ExpectedTarget failed pid=%{public}u exe=%{public}s err=%{public}s",
                        job.pid, job.guestExecutable.c_str(), expErr.c_str());
                    hm_vpm_mark_process_exited(job.pid, 126 << 8);
                    std::lock_guard<std::mutex> lock(sim.mutex);
                    sim.liveProcs.erase(job.pid);
                    sim.recentExits.push_back({job.pid, job.guestExecutable, expErr, 0, 0});
                    if (sim.recentExits.size() > 24) sim.recentExits.pop_front();
                    return;
                }
                std::lock_guard<std::mutex> lock(s_expectedMutex);
                auto [it, inserted] = s_expectedCache.emplace(cacheKey, std::move(built));
                expectedBytes = it->second;
            }
        }

        const std::string arg1 = job.argv.size() > 1 ? job.argv[1] : std::string();
        // Never sleep-gate runningboardd-launched .appex/xpcproxy processes here:
        // runningboardd holds its launch queue lock waiting for launchd to report
        // spawn completion, so sleeping here stalls SpringBoard and PosterBoard.
        const hm::probe::ProcessProfile profile = hm::probe::ClassifyProcess(
            job.guestExecutable, arg1, job.pid, isWallpaperPosterAppex, isControlCenter);
        const bool isXpcProxy = profile.has(hm::probe::kProfXpcProxy);
        const bool isForegroundPriority =
            profile.has(hm::probe::kProfForegroundPriority) ||
            hm_vpm_is_service_promoted(arg1.c_str(), job.guestExecutable.c_str());
        if (isForegroundPriority) {
            HmDataPager::NotifyUserInteraction(2500);
        }

        // Stagger concurrent Prepare() calls for background daemons (max 4 at a time),
        // while letting foreground UI apps bypass the gate immediately so app launch
        // never waits behind background widget spawns.
        static std::mutex s_prepGateMutex;
        static std::condition_variable s_prepGateCv;
        static int s_prepInFlight = 0;
        const bool hasReusedCache = (reusedCacheView.entry != nullptr);
        const bool bypassPrepGate = isForegroundPriority || isXpcProxy || hasReusedCache;
        if (!isForegroundPriority && !isXpcProxy &&
            HmDataPager::CachedSelfVmaCount() >= 58000) {
            static std::atomic<uint32_t> sVmaGuardLogs {0};
            if (sVmaGuardLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
                    "VPM vma-guard deferred pid=%{public}u exe=%{public}s vmas=%{public}zu",
                    job.pid, job.guestExecutable.c_str(), HmDataPager::CachedSelfVmaCount());
            }
            return;
        }
        if (!bypassPrepGate) {
            std::unique_lock<std::mutex> pLock(s_prepGateMutex);
            s_prepGateCv.wait(pLock, []() { return s_prepInFlight < 8; });
            ++s_prepInFlight;
        }
        auto owner = std::make_unique<HmGuestSessionOwner>();
        owner->foregroundPriority = isForegroundPriority;
        const bool isAssistiveTouch =
            job.guestExecutable.find("assistivetouchd") != std::string::npos ||
            job.guestExecutable.find("AssistiveTouch.app/") != std::string::npos ||
            (isXpcProxy && arg1.find("assistivetouchd") != std::string::npos);
        const bool isWallpaperOrWidget =
            isWallpaperPosterAppex ||
            (job.guestExecutable.find("WidgetRenderer") != std::string::npos);
        const bool isBootPrewarmConsumer =
            !isXpcProxy && (
                isAssistiveTouch ||
                isWallpaperOrWidget ||
                (!g_prewarmHomeReady.load(std::memory_order_acquire) && (
                    (job.guestExecutable.find("SpringBoard") != std::string::npos) ||
                    (job.guestExecutable.find("backboardd") != std::string::npos) ||
                    (job.guestExecutable.find("PosterBoard") != std::string::npos) ||
                    (job.guestExecutable.find("/chronod") != std::string::npos) ||
                    (job.guestExecutable.find("/lsd") != std::string::npos) ||
                    (job.guestExecutable.find("runningboardd") != std::string::npos))));
        const bool isPrewarmConsumer =
            isBootPrewarmConsumer || (
                !isXpcProxy &&
                (job.guestExecutable.find(".app/") != std::string::npos) &&
                (job.guestExecutable.find(".appex/") == std::string::npos) &&
                !IsTvLauncher(job.guestExecutable) &&
                (job.guestExecutable.find("SpringBoard") == std::string::npos) &&
                (job.guestExecutable.find("PosterBoard") == std::string::npos) &&
                (job.guestExecutable.find("WidgetRenderer") == std::string::npos) &&
                (job.guestExecutable.find("InputUI") == std::string::npos) &&
                (job.guestExecutable.find("Spotlight") == std::string::npos) &&
                (job.guestExecutable.find("SystemVoiceAssistant") == std::string::npos));
        PrewarmedFgSlot prewarmedSlot;
        bool usedPrewarmedSlot = false;
        if (isPrewarmConsumer && TryPopPrewarmedFgSlot(prewarmedSlot)) {
            if (reusedCacheView.entry != nullptr) {
                // Free the replaced xpcproxy 8 GiB cacheView off the critical
                // app-launch thread and after SpringBoard's ~450ms zoom-in
                // animation so munmap/mmap_lock doesn't freeze the animation.
                auto oldView = std::make_shared<HmSignedGuestView>(std::move(reusedCacheView));
                const bool homeReady = g_prewarmHomeReady.load(std::memory_order_acquire);
                std::thread([oldView, homeReady]() {
                    if (homeReady) {
                        std::this_thread::sleep_for(std::chrono::milliseconds(800));
                    }
                    oldView->Clear();
                }).detach();
            }
            owner->cacheView = std::move(prewarmedSlot.cacheView);
            owner->cacheViewPrewarmed = true;
            usedPrewarmedSlot = true;
        } else if (hasReusedCache) {
            owner->cacheView = std::move(reusedCacheView);
        }
        const bool isWebKitHelper =
            job.guestExecutable.find("com.apple.WebKit.") != std::string::npos;
        if (isForegroundPriority || isWebKitHelper) {
            uint64_t rssMb = HmDataPager::CurrentVmRssMb();
            uint64_t memAvailMb = HmDataPager::CurrentMemAvailMb();
            const bool trueMemPressure =
                (memAvailMb > 0 && memAvailMb <= 1536ULL) || rssMb >= 5200ULL;
            if (trueMemPressure) {
                uint64_t targetRssMb =
                    g_prewarmHomeReady.load(std::memory_order_acquire) ? 2900ULL : 3300ULL;
                if (memAvailMb > 0 && memAvailMb <= 1536ULL) {
                    // On 8GB/12GB devices under real host memory pressure, ensure we
                    // actually reclaim even if process VmRSS is below 2900/3300 MB.
                    const uint64_t pressureTarget = rssMb > 512ULL ? (rssMb - 512ULL) : 0ULL;
                    targetRssMb = std::min(targetRssMb, pressureTarget);
                }
                // Reclaim clean file-backed pages before killing live wallpaper/widget hosts.
                (void)HmDataPager::ReclaimRssEmergency(targetRssMb);
                rssMb = HmDataPager::CurrentVmRssMb();
                memAvailMb = HmDataPager::CurrentMemAvailMb();
            }
            const bool stillUnderPressure =
                (memAvailMb > 0 && memAvailMb <= 1536ULL) || rssMb >= 5200ULL;
            const uint64_t availMb = stillUnderPressure ? memAvailMb : UINT64_MAX;
            if (stillUnderPressure) {
                uint64_t jetsamNowNs = 0;
                hm_guest_clock(nullptr, 0, &jetsamNowNs);
                constexpr uint64_t kBootProtectNs = 25ULL * 1000000000ULL;
                std::vector<std::pair<uint32_t, std::string>> victims;
                {
                    std::lock_guard<std::mutex> lock(sim.mutex);
                    int webContentCount = 0;
                    for (const auto &kv : sim.liveProcs) {
                        if (kv.second.executable.find("com.apple.WebKit.WebContent") != std::string::npos) {
                            ++webContentCount;
                        }
                    }
                    std::vector<std::tuple<int, uint64_t, uint32_t, std::string>> candidates;
                    for (const auto &kv : sim.liveProcs) {
                        const uint32_t p = kv.first;
                        const auto &rec = kv.second;
                        if (p == job.pid || p <= 25) continue;
                        const uint64_t age = jetsamNowNs > rec.startedNs ? (jetsamNowNs - rec.startedNs) : 0;
                        if (age < kBootProtectNs) continue;
                        if (rec.executable.find("com.apple.WebKit.") != std::string::npos) continue;
                        if (rec.executable.find("AssistiveTouch") != std::string::npos) continue;
                        if (rec.executable.find("ClockFace.app/ClockFace") != std::string::npos) continue;
                        if (rec.executable.find("Carousel.app/Carousel") != std::string::npos || IsTvLauncher(rec.executable)) continue;
                        const bool isWallpaperOrWidget =
                            rec.executable.find("PosterBoard") != std::string::npos ||
                            rec.executable.find("WidgetRenderer_Default") != std::string::npos ||
                            rec.executable.find("Poster.appex") != std::string::npos ||
                            rec.executable.find("PosterExtension.appex") != std::string::npos ||
                            rec.executable.find("Widget.appex") != std::string::npos ||
                            rec.executable.find("WidgetExtension.appex") != std::string::npos;
                        if (isWallpaperOrWidget && availMb >= 768) {
                            continue;
                        }
                        if (rec.executable.find(".appex/") != std::string::npos) {
                            candidates.emplace_back(0, rec.startedNs, p, rec.executable);
                        } else if (rssMb > 4000 &&
                                   (rec.executable.find("PosterBoard") != std::string::npos ||
                                    rec.executable.find("WidgetRenderer_Default") != std::string::npos ||
                                    rec.executable.find("Spotlight") != std::string::npos ||
                                    rec.executable.find("ClockAngel") != std::string::npos)) {
                            candidates.emplace_back(1, rec.startedNs, p, rec.executable);
                        }
                    }
                    std::sort(candidates.begin(), candidates.end());
                    for (size_t i = 0; i < candidates.size() && victims.size() < 4; ++i) {
                        victims.emplace_back(std::get<2>(candidates[i]), std::get<3>(candidates[i]));
                    }
                    if (victims.empty() && webContentCount > 2) {
                        uint32_t oldestWc = 0;
                        uint64_t oldestWcNs = UINT64_MAX;
                        std::string oldestWcExe;
                        for (const auto &kv : sim.liveProcs) {
                            const uint32_t p = kv.first;
                            const auto &rec = kv.second;
                            if (p == job.pid || p <= 25) continue;
                            if (rec.executable.find("com.apple.WebKit.WebContent") == std::string::npos) continue;
                            if (rec.startedNs < oldestWcNs) {
                                oldestWcNs = rec.startedNs;
                                oldestWc = p;
                                oldestWcExe = rec.executable;
                            }
                        }
                        if (oldestWc != 0) victims.emplace_back(oldestWc, oldestWcExe);
                    }
                }
                for (const auto &v : victims) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                        "VPM RSS Jetsam (rss=%{public}lluMB) evicting pid=%{public}u exe=%{public}s for pid=%{public}u exe=%{public}s",
                        (unsigned long long)rssMb, v.first, v.second.c_str(), job.pid, job.guestExecutable.c_str());
                    OnVpmKillProcess(v.first, 9);
                }
                if (!victims.empty()) {
                    std::this_thread::sleep_for(std::chrono::milliseconds(100));
                    rssMb = HmDataPager::CurrentVmRssMb();
                    memAvailMb = HmDataPager::CurrentMemAvailMb();
                    if ((memAvailMb > 0 && memAvailMb <= 1536ULL) || rssMb >= 5200ULL) {
                        uint64_t targetRssMb =
                            g_prewarmHomeReady.load(std::memory_order_acquire) ? 2900ULL : 3300ULL;
                        if (memAvailMb > 0 && memAvailMb <= 1536ULL) {
                            const uint64_t pressureTarget = rssMb > 512ULL ? (rssMb - 512ULL) : 0ULL;
                            targetRssMb = std::min(targetRssMb, pressureTarget);
                        }
                        (void)HmDataPager::ReclaimRssEmergency(targetRssMb);
                    }
                }
            }
        }
        std::string prepErr = owner->Prepare(desc, expectedBytes->data(), expectedBytes->size());
        if (prepErr == "private-cache-reserve-alias" && isForegroundPriority) {
            PrewarmedFgSlot reclaimed;
            while (prepErr == "private-cache-reserve-alias" && TryPopPrewarmedFgSlot(reclaimed)) {
                reclaimed.pager.reset();
                reclaimed.cacheView.Clear();
                prepErr = owner->Prepare(desc, expectedBytes->data(), expectedBytes->size());
            }
            // Jetsam VA-slot eviction: when all 62 CacheVaArena slots are occupied,
            // evict an idle/suspended background .appex (or duplicate poster extension)
            // so foreground apps and WebKit ExtensionKit helpers never starve or trigger
            // runningboardd "unexpected state after START: 1".
            for (int evictTry = 0; evictTry < 2 && prepErr == "private-cache-reserve-alias"; ++evictTry) {
                uint32_t victimPid = 0;
                uint64_t oldestNs = UINT64_MAX;
                std::string victimExe;
                {
                    std::lock_guard<std::mutex> lock(sim.mutex);
                    // First pass: evict duplicate MercuryPosterExtension or non-WebKit .appex.
                    // Second pass (if none found): evict oldest idle WebKit.WebContent when > 2 exist.
                    int mercuryCount = 0;
                    int webContentCount = 0;
                    for (const auto &kv : sim.liveProcs) {
                        if (kv.second.executable.find("MercuryPosterExtension") != std::string::npos) {
                            ++mercuryCount;
                        } else if (kv.second.executable.find("com.apple.WebKit.WebContent") != std::string::npos) {
                            ++webContentCount;
                        }
                    }
                    for (const auto &kv : sim.liveProcs) {
                        const uint32_t p = kv.first;
                        const auto &rec = kv.second;
                        if (p == job.pid || p <= 60) continue;
                        if (rec.executable.find(".appex/") == std::string::npos) continue;
                        if (rec.executable.find("com.apple.WebKit.") != std::string::npos) continue;
                        if (rec.executable.find("MercuryPosterExtension") != std::string::npos &&
                            mercuryCount <= 1) {
                            continue;
                        }
                        if (rec.executable.find("WeatherWidget.appex") != std::string::npos ||
                            rec.executable.find("CalendarWidgetExtension.appex") != std::string::npos ||
                            rec.executable.find("CalendarWidget.framework/PlugIns/IntentsExtension.appex") != std::string::npos ||
                            rec.executable.find("WeatherIntents.appex") != std::string::npos) {
                            continue;
                        }
                        if (rec.startedNs < oldestNs) {
                            oldestNs = rec.startedNs;
                            victimPid = p;
                            victimExe = rec.executable;
                        }
                    }
                    const bool requesterIsPoster =
                        job.guestExecutable.find("MercuryPosterExtension") != std::string::npos ||
                        (!job.argv.empty() && job.argv.size() > 1 &&
                         job.argv[1].find("MercuryPoster") != std::string::npos);
                    if (victimPid == 0 && !requesterIsPoster && webContentCount > 3) {
                        for (const auto &kv : sim.liveProcs) {
                            const uint32_t p = kv.first;
                            const auto &rec = kv.second;
                            if (p == job.pid || p <= 60) continue;
                            if (rec.executable.find("com.apple.WebKit.WebContent") == std::string::npos) continue;
                            if (rec.startedNs < oldestNs) {
                                oldestNs = rec.startedNs;
                                victimPid = p;
                                victimExe = rec.executable;
                            }
                        }
                    }
                    // Third pass: when all VA slots are occupied by daemons (no .appex victims),
                    // evict the single oldest non-UI/non-core daemon (p >= 60) so foreground apps
                    // and their transitively promoted XPC dependencies can always start.
                    if (victimPid == 0) {
                        for (const auto &kv : sim.liveProcs) {
                            const uint32_t p = kv.first;
                            const auto &rec = kv.second;
                            if (p == job.pid || p < 60) continue;
                            const auto &e = rec.executable;
                            if (e == job.guestExecutable) continue;
                            if (e.find(".app/") != std::string::npos &&
                                e.find(".appex/") == std::string::npos) continue;
                            if (e.find("/launchd") != std::string::npos ||
                                e.find("/lsd") != std::string::npos ||
                                e.find("/logd") != std::string::npos ||
                                e.find("/cfprefsd") != std::string::npos ||
                                e.find("/notifyd") != std::string::npos ||
                                e.find("/distnoted") != std::string::npos ||
                                e.find("/runningboardd") != std::string::npos ||
                                e.find("/backboardd") != std::string::npos ||
                                e.find("/securityd") != std::string::npos ||
                                e.find("/containermanagerd") != std::string::npos ||
                                e.find("/pkd") != std::string::npos ||
                                e.find("assistivetouchd") != std::string::npos ||
                                e.find("iconservicesagent") != std::string::npos) continue;
                            if (rec.startedNs < oldestNs) {
                                oldestNs = rec.startedNs;
                                victimPid = p;
                                victimExe = e;
                            }
                        }
                    }
                }
                if (victimPid == 0) break;
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "VPM Jetsam evicting pid=%{public}u exe=%{public}s to free VA slot for pid=%{public}u exe=%{public}s",
                    victimPid, victimExe.c_str(), job.pid, job.guestExecutable.c_str());
                OnVpmKillProcess(victimPid, 9);
                for (int waitIdx = 0; waitIdx < 20; ++waitIdx) {
                    std::this_thread::sleep_for(std::chrono::milliseconds(25));
                    prepErr = owner->Prepare(desc, expectedBytes->data(), expectedBytes->size());
                    if (prepErr != "private-cache-reserve-alias") break;
                }
            }
        }
        if (!bypassPrepGate) {
            std::lock_guard<std::mutex> pLock(s_prepGateMutex);
            --s_prepInFlight;
            s_prepGateCv.notify_one();
        }
        expectedBytes.reset();
        if (!prepErr.empty()) {
            prewarmedSlot.pager.reset();
            if (prepErr == "private-cache-reserve-alias-fg-reserved") {
                static std::atomic<uint32_t> s_fgReserveLogs {0};
                if (s_fgReserveLogs.fetch_add(1, std::memory_order_relaxed) < 8) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                        "VPM background spawn deferred (fg-reserved) pid=%{public}u exe=%{public}s",
                        job.pid, job.guestExecutable.c_str());
                }
            } else {
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                    "VPM Prepare failed pid=%{public}u exe=%{public}s err=%{public}s",
                    job.pid, job.guestExecutable.c_str(), prepErr.c_str());
            }
            owner.reset();
            hm_vpm_mark_process_exited(job.pid, 126 << 8);
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.liveProcs.erase(job.pid);
            sim.recentExits.push_back({job.pid, job.guestExecutable, prepErr, 0, 0});
            if (sim.recentExits.size() > 24) sim.recentExits.pop_front();
            return;
        }
        const bool isSpringBoard =
            job.guestExecutable.find("SpringBoard") != std::string::npos ||
            job.guestExecutable.find("Carousel") != std::string::npos || IsTvLauncher(job.guestExecutable);
        const bool isBackboard = job.guestExecutable.find("backboardd") != std::string::npos;
        const bool isCriticalBoot =
            job.guestExecutable.find("/launchd") != std::string::npos ||
            isBackboard ||
            isSpringBoard ||
            isAssistiveTouch ||
            job.guestExecutable.find("runningboardd") != std::string::npos ||
            job.guestExecutable.find("/lsd") != std::string::npos ||
            job.guestExecutable.find("iconservicesagent") != std::string::npos ||
            job.guestExecutable.find("containermanagerd") != std::string::npos ||
            job.guestExecutable.find("/cfprefsd") != std::string::npos ||
            job.guestExecutable.find("coreservicesd") != std::string::npos ||
            job.guestExecutable.find("/profiled") != std::string::npos ||
            job.guestExecutable.find("/mobileactivationd") != std::string::npos;
        const bool isWallpaperService =
            isWallpaperPosterAppex ||
            job.guestExecutable.find("PosterBoard") != std::string::npos ||
            job.guestExecutable.find("/dasd") != std::string::npos ||
            job.guestExecutable.find("extensionkitservice") != std::string::npos ||
            job.guestExecutable.find("SBRendererService") != std::string::npos;
        const bool isHeavyDaemon =
            isCriticalBoot ||
            isWallpaperPosterAppex ||
            job.guestExecutable.find("/installd") != std::string::npos ||
            job.guestExecutable.find("/securityd") != std::string::npos ||
            job.guestExecutable.find("PosterBoard") != std::string::npos ||
            job.guestExecutable.find(".app/") != std::string::npos;
        const bool isChronod =
            job.guestExecutable.find("/chronod") != std::string::npos;
        const bool isDasd =
            job.guestExecutable.find("/dasd") != std::string::npos;
        const bool isSpotlight =
            job.guestExecutable.find("Spotlight.app/") != std::string::npos;
        const bool isForegroundApp =
            (job.guestExecutable.find(".app/") != std::string::npos) &&
            (job.guestExecutable.find(".appex/") == std::string::npos) &&
            (job.guestExecutable.find("PosterBoard") == std::string::npos) &&
            !isSpotlight;
        const bool isInteractiveUserApp = isForegroundApp;
        // Never raise guest threads to nice 0: out-prioritizing HarmonyOS
        // `com.ohos.sceneboard` / `render_service` under heavy boot load starves
        // system watchdogs (THREAD_BLOCK_6S) and triggers a SystemUI soft-reset.
        // Use 3 structural tiers here (no hardcoded daemon-name tables) and let
        // iOS's own `setpriority` (PRIO_DARWIN_THREAD / PRIO_PROCESS) dynamically
        // adjust threads at runtime:
        //   Tier 1 (nice +2, perf cores): launchd, backboardd, SpringBoard,
        //                                 foreground `.app/`, or XPC-promoted.
        //   Tier 2 (nice +5, all cores):  system daemons & xpcproxy.
        //   Tier 3 (nice +14, all cores): background `.appex/` extensions.
        const bool isLaunchd = (job.pid == 1) ||
            (job.guestExecutable.find("/launchd") != std::string::npos);
        const char *schedArg1 = (job.argv.size() >= 2) ? job.argv[1].c_str() : "";
        const bool isPromotedByXpc = hm_vpm_is_service_promoted(schedArg1, job.guestExecutable.c_str());
        const bool isUiAppLauncher = isXpcProxy && (job.argv.size() >= 2) &&
            (job.argv[1].rfind("UIKitApplication:", 0) == 0);
        const bool isBootCritical =
            !g_prewarmHomeReady.load(std::memory_order_acquire) && (
                isWallpaperOrWidget ||
                job.guestExecutable.find("runningboardd") != std::string::npos ||
                job.guestExecutable.find("/notifyd") != std::string::npos ||
                job.guestExecutable.find("/chronod") != std::string::npos ||
                job.guestExecutable.find("/dasd") != std::string::npos ||
                job.guestExecutable.find("/lsd") != std::string::npos ||
                job.guestExecutable.find("coreservicesd") != std::string::npos ||
                job.guestExecutable.find("containermanagerd") != std::string::npos ||
                job.guestExecutable.find("localizationswitcherd") != std::string::npos ||
                job.guestExecutable.find("iconservicesagent") != std::string::npos ||
                job.guestExecutable.find("PosterBoard") != std::string::npos ||
                (isXpcProxy && (
                    arg1.find("SpringBoard") != std::string::npos ||
                    (arg1.find("Carousel") != std::string::npos || IsTvLauncher(arg1)) ||
                    arg1.find("backboardd") != std::string::npos ||
                    arg1.find("assistivetouchd") != std::string::npos ||
                    arg1.find("runningboardd") != std::string::npos ||
                    arg1.find("notifyd") != std::string::npos ||
                    arg1.find("chronod") != std::string::npos ||
                    arg1.find("com.apple.lsd") != std::string::npos ||
                    arg1.find("coreservicesd") != std::string::npos ||
                    arg1.find("containermanagerd") != std::string::npos ||
                    arg1.find("dasd") != std::string::npos ||
                    arg1.find("localizationswitcherd") != std::string::npos ||
                    arg1.find("iconservices") != std::string::npos ||
                    arg1.find("PosterBoard") != std::string::npos)));
        auto pinCores = [](long startCore, long endCore) {
#if defined(__linux__) || defined(__OHOS__)
            const long ncpus = sysconf(_SC_NPROCESSORS_ONLN);
            if (ncpus >= 8 && startCore < endCore) {
                cpu_set_t cpuset;
                CPU_ZERO(&cpuset);
                for (long c = startCore; c < endCore && c < ncpus && c < CPU_SETSIZE; ++c) {
                    CPU_SET(static_cast<int>(c), &cpuset);
                }
                (void)sched_setaffinity(0, sizeof(cpuset), &cpuset);
            }
#else
            (void)startCore;
            (void)endCore;
#endif
        };
        if (isBackboard || isSpringBoard || isAssistiveTouch) {
            (void)setpriority(PRIO_PROCESS, 0, 1);
            pinCores(4, CPU_SETSIZE);
            // Match Metal/CADisplayLink threads (QOS_USER_INTERACTIVE=5) so
            // backboardd, SpringBoard, and assistivetouchd are never preempted
            // by background daemons or user-app animations.
            {
                using SetQosFn = int (*)(int);
                static SetQosFn s_setQos = []() -> SetQosFn {
                    if (void *lib = dlopen("libqos.so", RTLD_NOW | RTLD_LOCAL)) {
                        return reinterpret_cast<SetQosFn>(dlsym(lib, "OH_QoS_SetThreadQoS"));
                    }
                    return nullptr;
                }();
                if (s_setQos) {
                    (void)s_setQos(5);
                }
            }
        } else if (isLaunchd ||
            (isPromotedByXpc && !isSpotlight) || isBootCritical) {
            (void)setpriority(PRIO_PROCESS, 0, 2);
            pinCores(4, CPU_SETSIZE);
        } else if (isSpotlight) {
            // Spotlight runs background indexing at ~40% CPU; keep it on
            // efficiency cores below SpringBoard/backboardd so it never
            // steals perf cores during 120Hz animations.
            (void)setpriority(PRIO_PROCESS, 0, 10);
            pinCores(0, 4);
        } else if (isInteractiveUserApp || isUiAppLauncher) {
            // During home-screen launch animations (~450ms), run new user app
            // startup on efficiency cores at nice +8 so backboardd and
            // SpringBoard keep 100% uncontended perf cores for smooth zoom-in.
            // After the grace window, restore the app root thread to nice +3
            // across all cores for full foreground performance.
            const bool homeReady = g_prewarmHomeReady.load(std::memory_order_acquire);
            if (homeReady) {
                (void)setpriority(PRIO_PROCESS, 0, 8);
                pinCores(0, 4);
                if (isInteractiveUserApp) {
#if defined(__linux__) || defined(__OHOS__)
                    const pid_t appTid = static_cast<pid_t>(syscall(SYS_gettid));
                    const uint32_t appPid = job.pid;
                    const long ncpus = sysconf(_SC_NPROCESSORS_ONLN);
                    std::thread([&sim, appPid, appTid, ncpus]() {
                        std::this_thread::sleep_for(std::chrono::milliseconds(600));
                        {
                            std::lock_guard<std::mutex> lock(sim.mutex);
                            if (sim.liveProcs.find(appPid) == sim.liveProcs.end()) {
                                return;
                            }
                        }
                        (void)setpriority(PRIO_PROCESS, static_cast<id_t>(appTid), 2);
                        if (ncpus >= 8) {
                            cpu_set_t perfCores;
                            CPU_ZERO(&perfCores);
                            for (long c = 4; c < ncpus && c < CPU_SETSIZE; ++c) {
                                CPU_SET(static_cast<int>(c), &perfCores);
                            }
                            (void)sched_setaffinity(appTid, sizeof(perfCores), &perfCores);
                        }
                    }).detach();
#endif
                }
            } else {
                (void)setpriority(PRIO_PROCESS, 0, 4);
            }
        } else if (isWallpaperOrWidget) {
            (void)setpriority(PRIO_PROCESS, 0, 6);
            if (g_prewarmHomeReady.load(std::memory_order_acquire)) {
                pinCores(0, 4);
            }
        } else if (isAppex) {
            (void)setpriority(PRIO_PROCESS, 0, 14);
            pinCores(0, 4);
        } else {
            (void)setpriority(PRIO_PROCESS, 0, 5);
            if (g_prewarmHomeReady.load(std::memory_order_acquire)) {
                pinCores(0, 4);
            }
        }
        // Use configurable cluster size (default 128 pages = 2 MiB) for long-lived
        // processes to keep VMA count low, but use small 4-page (64 KiB) clusters
        // for transient xpcproxy / one-shot boot init helpers so they don't rebase
        // 60+ MiB of __DATA only to immediately execve/exit.
        const bool isTransientHelper = isXpcProxy ||
            job.guestExecutable.find("mobile_obliterator") != std::string::npos ||
            job.guestExecutable.find("launchd_cache_loader") != std::string::npos ||
            job.guestExecutable.find("xpcroleaccountd") != std::string::npos ||
            (job.argv.size() >= 2 && job.argv[1] == "--init");
        const bool isRunningboard =
            job.guestExecutable.find("runningboardd") != std::string::npos;
        const bool isFastMemfdApp =
            isSpringBoard || isBackboard || isAssistiveTouch || isLaunchd || isRunningboard ||
            isForegroundApp || isWallpaperPosterAppex ||
            job.guestExecutable.find("PosterBoard") != std::string::npos ||
            job.guestExecutable.find("WidgetRenderer") != std::string::npos ||
            job.guestExecutable.find("splashboardd") != std::string::npos ||
            job.guestExecutable.find("chronod") != std::string::npos ||
            job.guestExecutable.find("iconservicesagent") != std::string::npos ||
            job.guestExecutable.find("/lsd") != std::string::npos;
        // Keep 128 KiB (8-page) clusters for SpringBoard (hot-cluster recorder),
        // AssistiveTouch (latency-sensitive touch overlay), and prewarmed
        // foreground slots; use 256 KiB (16-page) for other boot-critical
        // daemons, 512 KiB (32-page) for fast memfd apps, and 1 MiB (64-page)
        // for background daemons to minimize mmap_lock contention and keep VMA
        // count well below vm.max_map_count (65530).
        const uint64_t cfgClusterPages =
            (usedPrewarmedSlot || isSpringBoard || isAssistiveTouch)
                ? 8ULL
                : (isTransientHelper ? 4ULL : 16ULL);
        if (usedPrewarmedSlot && prewarmedSlot.pager) {
            if (hm_cache_adopt_prewarmed_pager(owner->cache, std::move(prewarmedSlot.pager))) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "VPM adopted prewarmed fg slot pid=%{public}u exe=%{public}s warmedClusters=%{public}zu",
                    job.pid, job.guestExecutable.c_str(), prewarmedSlot.warmedClusters);
            }
        }
        hm_cache_set_data_cluster_pages(owner->cache, cfgClusterPages);
        hm_cache_set_data_ephemeral_anon(owner->cache, isTransientHelper && !usedPrewarmedSlot);
        hm_cache_set_data_foreground(owner->cache, isFastMemfdApp);
        if (job.pid == 1) {
            EnsurePrewarmThreadStarted(iosRoot);
        }
        if (isSpringBoard || isAssistiveTouch || isInteractiveUserApp) {
            hm_cache_set_record_hot_clusters(owner->cache, true);
            if (isSpringBoard) {
                EnsurePrewarmThreadStarted(iosRoot);
            }
        }

        uint64_t prepDoneNs = 0;
        hm_guest_clock(nullptr, 0, &prepDoneNs);
        const uint64_t prepMs = prepDoneNs > launchStartNs ? (prepDoneNs - launchStartNs) / 1000000ULL : 0;
        const uint64_t sinceBootMs = prepDoneNs > bootNs ? (prepDoneNs - bootNs) / 1000000ULL : 0;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "VPM ready pid=%{public}u exe=%{public}s prepMs=%{public}llu tMs=%{public}llu cacheBase=0x%{public}llx",
            job.pid, job.guestExecutable.c_str(),
            static_cast<unsigned long long>(prepMs),
            static_cast<unsigned long long>(sinceBootMs),
            static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(owner->cache.base)));

        owner->executable = job.guestExecutable;
        owner->sysroot = iosRoot;
        owner->cache.fullSimulatorRoot = true;
        owner->session.fullSimulatorProcess.store(true, std::memory_order_release);
        owner->session.headless.store(true, std::memory_order_release);
        owner->session.logicalPid = job.pid;
        owner->session.parentLogicalPid = job.ppid;
        owner->session.diagnosticTimeoutSeconds = 0;
        owner->session.customArgv = job.argv.empty()
            ? std::vector<std::string>{job.guestExecutable}
            : job.argv;
        owner->session.customEnvp = job.envp;
        // Disable bmalloc 16 GiB Gigacage and JSC RWX JIT in 39-bit VA / non-JIT host
        // so native WebKit ExtensionKit (com.apple.WebKit.WebContent) runs cleanly.
        auto ensureEnv = [&](const char *keyPrefix, const char *kv) {
            for (const auto &e : owner->session.customEnvp) {
                if (e.rfind(keyPrefix, 0) == 0) return;
            }
            owner->session.customEnvp.push_back(kv);
        };
        ensureEnv("GIGACAGE_ENABLED=", "GIGACAGE_ENABLED=0");
        ensureEnv("Malloc=", "Malloc=1");
        ensureEnv("JSC_useJIT=", "JSC_useJIT=0");
        static const bool s_enableOsActivityLog = []() {
            const char *v = std::getenv("HM_SIM_OS_ACTIVITY_DT_MODE");
            return v && v[0] == '1';
        }();
        if (s_enableOsActivityLog &&
            (job.guestExecutable.find("backboardd") != std::string::npos ||
             job.guestExecutable.find("SpringBoard") != std::string::npos ||
             job.guestExecutable.find("/lsd") != std::string::npos ||
             job.guestExecutable.find("/installd") != std::string::npos ||
             job.guestExecutable.find("coreservicesd") != std::string::npos)) {
            owner->session.customEnvp.push_back("OS_ACTIVITY_DT_MODE=1");
        }
        owner->session.profileFlags.store(profile.flags, std::memory_order_release);
        owner->session.isWidgetExtension.store(isAppex, std::memory_order_release);
        if (profile.has(hm::probe::kProfDisableIconGlass)) {
            // In iOS 27 IconServices (792.102), `isEnhancedGlassEnabled`,
            // `isSolariumEnabled`, and `isSolariumCornerRadiusEnabled` are
            // compiled to hardcoded `mov w0, #1; ret` (bypassing both
            // FeatureFlags plists and FEATUREFLAGS_DISABLED). Keep
            // FEATUREFLAGS_DISABLED for the segmentation/dimming flags that
            // still consult libsystem_featureflags.dylib, AND swizzle
            // ISDefaults/ISCompositor at iconservicesagent startup via
            // `simDisableIconGlass` in scene_guard.cpp so icon generation
            // avoids the multi-second CPU CoreImage/RenderBox glass path.
            owner->session.customEnvp.push_back(
                "FEATUREFLAGS_DISABLED=IconServices/EnhancedGlass:IconServices/OverrideSolarium:IconServices/SolariumCornerRadius:IconServices/dark_icon_segmentation:IconServices/dark_icon_segmentation_color_enhancement:IconServices/dim_dark_icons:IconServices/dim_dedicated_dark_assets:IconServices/icon_segmentation_analytics_for_all_icons:SwiftUI/Solarium");
            owner->session.simDisableIconGlass.store(true, std::memory_order_release);
        }
        if (profile.has(hm::probe::kProfNeedsMetalDevice) ||
            job.guestExecutable.find("/chronod") != std::string::npos) {
            owner->session.simNeedsMetalDevice.store(true, std::memory_order_release);
        }
        if (profile.has(hm::probe::kProfNeedsGlassAndCorners)) {
            owner->session.simEnableGlassAndCorners.store(true, std::memory_order_release);
        }
        if (isAssistiveTouch && !isXpcProxy) {
            owner->session.customEnvp.push_back(
                "FEATUREFLAGS_DISABLED=UIKit/Solarium:SwiftUI/Solarium");
        }
        // Trim idle workqueue worker counts to cut host thread stacks, guard
        // VMAs, and CPU contention while keeping every service deadlock-free.
        owner->session.workqueueWorkerCount.store(
            hm::probe::ComputeWorkerCount(profile, isHeavyDaemon, isWallpaperService),
            std::memory_order_release);
        owner->session.rootTid.store(static_cast<uint64_t>(gettid()), std::memory_order_release);
        {
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.activeOwnersByPid[job.pid] = owner.get();
        }

        owner->executionActive.store(true, std::memory_order_release);
        HmProbeResult res = hm_start_prepared_dyld(
            owner->cache,
            owner->descriptor.image,
            owner->executable,
            owner->sysroot,
            owner->session);
        owner->executionActive.store(false, std::memory_order_release);
        {
            std::lock_guard<std::mutex> lock(sim.mutex);
            auto oit = sim.activeOwnersByPid.find(job.pid);
            if (oit != sim.activeOwnersByPid.end() && oit->second == owner.get()) {
                sim.activeOwnersByPid.erase(oit);
            }
        }

        const bool execReplaced = owner->session.execReplaced;
        const std::string lastExcName = owner->session.lastExceptionName;
        const std::string lastExcReason = owner->session.lastExceptionReason;
        const int32_t waitStatus = (res.signal != 0 && res.status != "dyld-execution-cancelled")
            ? (res.signal & 0x7f)
            : 0;
        if (!execReplaced) {
            // Mark exited before tearing down `Process` / MachHub ports so
            // `launchd` waking from `PORT_DESTROYED`/`DEAD_NAME` sees `exited=true`.
            hm_vpm_mark_process_exited(job.pid, waitStatus);
        }
        // When `execReplaced` (e.g. `xpcproxy -> target`), keep `cacheView` alive
        // across setexec! First destroy `owner->cache` so `HmDataPager::Reset()`
        // restores every loaded __DATA page back to PROT_NONE while `cacheView`
        // is still mapped, then hand the 6.1 GiB VA slot + read-only/exec
        // cache segments directly to the exec'd target without 3.8 GiB unmap/remap.
        if (execReplaced && owner->cacheView.entry != nullptr) {
            if (owner->session.timeSharedSlot >= 0) {
                hm_timeshare_slot_detach(owner->session.timeSharedSlot,
                    &owner->session, owner->session.timeSharedPager);
                owner->session.timeSharedSlot = -1;
                owner->session.timeSharedPager = nullptr;
            }
            owner->cache = HmCacheImage{};
            reusedCacheView = std::move(owner->cacheView);
        }
        owner.reset();

        if (execReplaced) {
            SpawnJob nextJob;
            bool hasNext = false;
            {
                std::lock_guard<std::mutex> lock(sim.mutex);
                auto it = sim.pendingExecByPid.find(job.pid);
                if (it != sim.pendingExecByPid.end()) {
                    nextJob = std::move(it->second);
                    sim.pendingExecByPid.erase(it);
                    hasNext = true;
                    auto liveIt = sim.liveProcs.find(job.pid);
                    if (liveIt != sim.liveProcs.end()) {
                        liveIt->second.executable = nextJob.guestExecutable;
                        liveIt->second.soname = nextJob.targetSoname;
                        uint64_t execNowNs = 0;
                        hm_guest_clock(nullptr, 0, &execNowNs);
                        const std::string &e = nextJob.guestExecutable;
                        const bool isUserApp =
                            e.find(".appex/") == std::string::npos &&
                            (e.find("/Applications/") != std::string::npos ||
                             e.find("/Bundle/Application/") != std::string::npos) &&
                            !IsTvLauncher(e) &&
                            e.find("SpringBoard") == std::string::npos &&
                            e.find("AssistiveTouch") == std::string::npos &&
                            e.find("InputUI") == std::string::npos &&
                            e.find("Spotlight") == std::string::npos &&
                            e.find("PosterBoard") == std::string::npos &&
                            e.find("WidgetRenderer") == std::string::npos &&
                            e.find("ClockAngel") == std::string::npos;
                        if (isUserApp) {
                            const uint32_t prevFg = sim.foregroundAppPid;
                            if (prevFg != 0 && prevFg != job.pid) {
                                auto pit = sim.liveProcs.find(prevFg);
                                if (pit != sim.liveProcs.end() && pit->second.backgroundedNs == 0) {
                                    pit->second.backgroundedNs = execNowNs;
                                }
                                for (auto &kv : sim.liveProcs) {
                                    if (kv.second.ownerAppPid == prevFg && kv.second.backgroundedNs == 0) {
                                        kv.second.backgroundedNs = execNowNs;
                                    }
                                }
                            }
                            sim.foregroundAppPid = job.pid;
                            liveIt->second.backgroundedNs = 0;
                        } else if (e.find("com.apple.WebKit.") != std::string::npos) {
                            liveIt->second.ownerAppPid = sim.foregroundAppPid;
                            liveIt->second.backgroundedNs = 0;
                        }
                    }
                }
            }
            if (hasNext) {
                sim.totalExecHandoffs.fetch_add(1, std::memory_order_relaxed);
                job = std::move(nextJob);
                continue;
            }
        }

        if (res.signal != 0 && res.status != "dyld-execution-cancelled") {
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                "VPM fault pid=%{public}u exe=%{public}s status=%{public}s sig=%{public}d sys=%{public}lld exc=%{public}s reason=%{public}s detail=%{public}s",
                job.pid, job.guestExecutable.c_str(), res.status.c_str(),
                res.signal, (long long)res.syscall,
                lastExcName.c_str(), lastExcReason.c_str(),
                res.detail.c_str());
            if (!res.message.empty()) {
                constexpr size_t kChunk = 800;
                for (size_t off = 0, part = 0; off < res.message.size(); off += kChunk, ++part) {
                    const std::string slice = res.message.substr(off, kChunk);
                    OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                        "VPM fault console[%zu] pid=%{public}u exe=%{public}s: %{public}s",
                        part, job.pid, job.guestExecutable.c_str(), slice.c_str());
                }
            }
        } else {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "VPM exited pid=%{public}u exe=%{public}s status=%{public}s",
                job.pid, job.guestExecutable.c_str(), res.status.c_str());
        }

        if (owner) {
            hm::probe::UnregisterSimulatorWebViewSession(&owner->session);
        }
        {
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.liveProcs.erase(job.pid);
            sim.recentExits.push_back({
                job.pid, job.guestExecutable, res.status, res.signal, res.syscall
            });
            if (sim.recentExits.size() > 24) sim.recentExits.pop_front();
        }
        return;
    }
}


namespace {

bool IsHostFilesystemNoopBootTool(const std::string &exe)
{
    return exe == "/sbin/fsck" ||
           exe == "/sbin/fsck_apfs" ||
           exe == "/sbin/mount" ||
           exe == "/sbin/mount_apfs" ||
           exe == "/sbin/umount" ||
           exe == "/sbin/pfctl" ||
           exe == "/usr/libexec/cc_fips_test" ||
           exe == "/usr/libexec/dirs_cleaner" ||
           exe == "/usr/libexec/dirhelper" ||
           exe == "/usr/libexec/mobile_obliterator";
}


const char *DisabledFeatureNameForSpawn(
    const SimulatorState &sim,
    const std::string &rawExe,
    const std::vector<std::string> &argv)
{
    const std::string &arg1 = argv.size() > 1 ? argv[1] : std::string();
    auto matchesAny = [&](std::initializer_list<const char *> needles) {
        for (const char *n : needles) {
            if (rawExe.find(n) != std::string::npos || arg1.find(n) != std::string::npos) {
                return true;
            }
        }
        return false;
    };
    if (!sim.wallpaperEnabled && matchesAny({
            "PosterBoard",
            "MercuryPoster",
            "CollectionsPoster",
            "InfographPoster",
            "PhotosPoster",
            "LoadingPoster",
            "NullPoster",
            "LegacyPoster",
            "PosterPlatformSupportBundleService",
        })) {
        return "wallpaper";
    }
    if (!sim.widgetsEnabled && matchesAny({
            "/chronod",
            "com.apple.chronod",
            "WidgetRenderer",
            "WeatherWidget",
            "weather.widget",
            "CalendarWidgetExtension",
            "WidgetExtension",
        })) {
        return "widgets";
    }
    return nullptr;
}


} // namespace

std::string ResolveOverlayLibraryPath(const std::string &soname)
{
    if (soname.empty()) return {};
    const HmTargetDescriptor *desc = OpenBundleDescriptor(soname, RTLD_LAZY | RTLD_LOCAL);
    if (!desc) return soname;
    std::string resolved = soname;
    Dl_info info {};
    if (dladdr(desc, &info) && info.dli_fname && info.dli_fname[0]) {
        resolved = info.dli_fname;
    }
    return resolved;
}


} // namespace harmonios::vpm_sim

using namespace harmonios::vpm_sim;

extern "C" int32_t OnVpmFullSpawn(
    uint32_t pid,
    uint32_t ppid,
    bool setexec,
    bool startSuspended,
    uint32_t uid,
    uint32_t gid,
    const char *executable,
    const char * /*container*/,
    const char *argvJson,
    const char *envpJson)
{
    auto &sim = Sim();
    const std::string rawExe = executable ? executable : "";
    SpawnJob job;
    job.pid = pid;
    job.ppid = ppid;
    job.uid = uid;
    job.gid = gid;
    job.startSuspended = startSuspended;
    job.argv = ParseJsonStringArray(argvJson);
    job.envp = ParseJsonStringArray(envpJson);
    {
        bool hasHeartbeat = false;
        for (const auto &e : job.envp) {
            if (e.rfind("CA_HEARTBEAT_RATE=", 0) == 0) {
                hasHeartbeat = true;
                break;
            }
        }
        if (!hasHeartbeat) {
            const uint32_t hz = sim.config.refreshHz ? sim.config.refreshHz : 120u;
            job.envp.push_back("CA_HEARTBEAT_RATE=" + std::to_string(hz));
        }
    }

    {
        std::lock_guard<std::mutex> lock(sim.mutex);
        if (!sim.running) return 1; // EPERM
        if (const char *disabledFeature = DisabledFeatureNameForSpawn(sim, rawExe, job.argv)) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "[sim-feature-disabled:%{public}s] pid=%{public}u ppid=%{public}u setexec=%{public}d exe=%{public}s arg1=%{public}s -> exit(0)",
                disabledFeature, pid, ppid, setexec ? 1 : 0, rawExe.c_str(),
                job.argv.size() > 1 ? job.argv[1].c_str() : "");
            if (setexec) {
                auto &callerSession = hm::probe::CurrentSession();
                callerSession.stopRequested.store(true, std::memory_order_release);
                if (auto *proc = callerSession.g_activeProcess) {
                    hm_process_stop_threads(proc);
                }
            } else {
                try {
                    std::thread([pid]() {
                        std::this_thread::sleep_for(std::chrono::milliseconds(1));
                        hm_vpm_mark_process_exited(pid, 0);
                    }).detach();
                } catch (...) {
                    hm_vpm_mark_process_exited(pid, 0);
                }
            }
            return 0;
        }
        if (IsHostFilesystemNoopBootTool(rawExe) ||
            !ResolveSpawnTargetLocked(sim, rawExe, job.guestExecutable, job.hostExecutable, job.targetSoname)) {
            if (IsHostFilesystemNoopBootTool(rawExe)) {
                if (rawExe == "/usr/libexec/dirs_cleaner" && !sim.config.iosRoot.empty()) {
                    std::error_code ec;
                    std::filesystem::create_directories(sim.config.iosRoot + "/private/tmp", ec);
                    std::filesystem::create_directories(sim.config.iosRoot + "/private/var/run", ec);
                    std::filesystem::create_directories(sim.config.iosRoot + "/private/var/mobile/tmp", ec);
                    std::filesystem::create_directories(sim.config.iosRoot + "/private/var/boot", ec);
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "[sim-boot-noop] pid=%{public}u ppid=%{public}u setexec=%{public}d exe=%{public}s -> exit(0)",
                    pid, ppid, setexec ? 1 : 0, rawExe.c_str());
                if (setexec) {
                    auto &callerSession = hm::probe::CurrentSession();
                    callerSession.stopRequested.store(true, std::memory_order_release);
                    if (auto *proc = callerSession.g_activeProcess) {
                        hm_process_stop_threads(proc);
                    }
                } else {
                    try {
                        std::thread([pid]() {
                            std::this_thread::sleep_for(std::chrono::milliseconds(1));
                            hm_vpm_mark_process_exited(pid, 0);
                        }).detach();
                    } catch (const std::exception &e) {
                        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                            "OnVpmSpawnProcess noop thread failed pid=%{public}u err=%{public}s",
                            pid, e.what());
                        hm_vpm_mark_process_exited(pid, 0);
                    }
                }
                return 0;
            }
            if (std::find(sim.missingBinaries.begin(), sim.missingBinaries.end(), rawExe) ==
                sim.missingBinaries.end()) {
                sim.missingBinaries.push_back(rawExe);
                if (sim.missingBinaries.size() > 32) sim.missingBinaries.pop_front();
                OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
                    "[sim-spawn-miss] pid=%{public}u ppid=%{public}u setexec=%{public}d exe=%{public}s -> ENOENT",
                    pid, ppid, setexec ? 1 : 0, rawExe.c_str());
            }
            return 2; // Darwin ENOENT
        }
        if (setexec) {
            sim.pendingExecByPid[pid] = std::move(job);
            // Stop the pre-exec virtual process (e.g. `xpcproxy`) immediately so
            // `posix_spawn(POSIX_SPAWN_SETEXEC)` / `execve` unwinds on this syscall
            // return without ever returning to the caller's user space.
            auto &callerSession = hm::probe::CurrentSession();
            callerSession.stopRequested.store(true, std::memory_order_release);
            if (auto *proc = callerSession.g_activeProcess) {
                hm_process_stop_threads(proc);
            }
            return 0;
        }
    }

    sim.totalSpawns.fetch_add(1, std::memory_order_relaxed);
    try {
        std::thread(RunVirtualProcessThread, std::move(job)).detach();
    } catch (const std::exception &e) {
        OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
            "OnVpmSpawnProcess thread create failed pid=%{public}u exe=%{public}s err=%{public}s",
            pid, rawExe.c_str(), e.what());
        return 12; // Darwin ENOMEM
    }
    return 0;
}

extern "C" void OnVpmKillProcess(uint32_t pid, int32_t sig)
{
    auto &sim = Sim();
    std::lock_guard<std::mutex> lock(sim.mutex);
    auto it = sim.activeOwnersByPid.find(pid);
    if (it != sim.activeOwnersByPid.end() && it->second) {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
            "OnVpmKillProcess pid=%{public}u sig=%{public}d", pid, sig);
        it->second->session.stopRequested.store(true, std::memory_order_release);
        if (auto *proc = it->second->session.g_activeProcess) {
            hm_process_stop_threads(proc);
        }
    }
}

