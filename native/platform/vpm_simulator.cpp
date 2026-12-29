#include "execution_probe/jsvm_bridge.h"
#include "execution_probe/process_profile.h"
#include "execution_probe/webkit_bridge.h"
#include "vpm_simulator.h"
#include "vpm_memory_pressure.h"
#include "../graphics/metal_objc_ffi.h"
#include "cache_image.h"
#include "data_pager.h"
#include "entry_prologue.h"
#include "execution_probe.h"
#include "guest_files.h"
#include "guest_registry.h"
#include "guest_session_owner.h"
#include "harmonios.h"
#include "harmony_surface.h"
#include "hm_log.h"
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(HM_HAS_AOT_TARGET)
#include "ios_boot_loader.h"
#endif
#include "mem_probe.h"
#include "objc_aot.h"
#include "rootfs_pack.h"
#include "system_library_name.h"
#include "target_image.h"
#include "vpm_hardware_bridge.h"
#include <algorithm>
#include <cmath>
#include <atomic>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <deque>
#include <dirent.h>
#include <dlfcn.h>
#include <fcntl.h>
#include <fstream>
#include <map>
#include <memory>
#include <mutex>
#include <signal.h>
#include <sstream>
#include <sys/resource.h>
#include <sys/stat.h>
#if defined(__linux__) || defined(__OHOS__)
#include <sched.h>
#include <sys/prctl.h>
#endif
#include <sys/syscall.h>
#include <thread>
#include <unistd.h>
#include <unordered_map>
#include <vector>

namespace hm::probe {
void InstallSampleSignalHandler();
}

extern "C" {
using HmCFullSpawnCallback = int32_t (*)(
    uint32_t pid,
    uint32_t ppid,
    bool setexec,
    bool start_suspended,
    uint32_t uid,
    uint32_t gid,
    const char *executable,
    const char *container,
    const char *argv_json,
    const char *envp_json);

using HmPresentSurfaceCallback = void (*)(
    uint32_t swap_id,
    uint32_t surface_id,
    uint32_t width,
    uint32_t height,
    uint32_t bytes_per_row,
    uint32_t pixel_format,
    const uint8_t *pixels,
    size_t byte_len);

using HmCKillCallback = void (*)(uint32_t pid, int32_t sig);
typedef bool (*HmPresentProjectedSurfaceCallback)(
    uint64_t windowId,
    uint64_t swapchainHandle,
    uint32_t swapId,
    uint32_t surfaceId,
    bool directScanout);

void hm_vpm_reset_for_boot();
int32_t hm_pac_strip_macho_bytes(uint8_t *data, size_t len);
uint32_t hm_vpm_prune_uncompiled_launchd_jobs(const char *iosRoot);
void hm_vpm_register_process(uint32_t pid, uint32_t ppid, uint32_t uid, uint32_t gid, const char *executable);
void hm_vpm_mark_process_exited(uint32_t pid, int32_t status);
bool hm_vpm_is_service_promoted(const char *arg1, const char *exe);
void hm_vpm_set_c_full_spawner(HmCFullSpawnCallback cb);
void hm_vpm_set_c_kill_handler(HmCKillCallback cb);
void OnVpmKillProcess(uint32_t pid, int32_t sig);
bool hm_vpm_attach_app_window(
    uint32_t pid,
    uint64_t windowId,
    uint64_t swapchainHandle,
    const char *bundleId,
    HmPresentProjectedSurfaceCallback cb);
bool hm_vpm_detach_app_window(uint32_t pid);
bool hm_vpm_lookup_app_window(uint32_t pid, uint64_t *outWindowId, uint64_t *outSwapchain);
void hm_set_shared_fd_dir(const char *dir);

void hm_iokit_set_root_and_panel(
    const char *root_ptr,
    size_t root_len,
    uint32_t width,
    uint32_t height,
    uint32_t ppi,
    uint32_t refresh_hz);
typedef bool (*HmPresentGpuSurfaceCallback)(
    uint32_t swapId, uint32_t baseSurfaceId,
    const uint32_t *overlaySurfaceIds, size_t overlayCount,
    bool directScanout);
void hm_iokit_set_present_callback(HmPresentSurfaceCallback cb);
void hm_iokit_set_gpu_present_callback(HmPresentGpuSurfaceCallback cb);
uint32_t hm_iokit_front_surface_id();
void hm_iokit_hid_touch(uint32_t finger, uint32_t phase, float x, float y, uint64_t time_ns);
void hm_iokit_hid_button(uint32_t usage_page, uint32_t usage, bool down, uint64_t time_ns);
void hm_iokit_hid_scroll(float dx, float dy, uint64_t time_ns);
int32_t hm_iokit_hid_orientation(uint32_t orientation, uint64_t time_ns,
                                 uint32_t *head_out, uint32_t *tail_out, uint32_t *pid_out);
void hm_iokit_hid_motion(double ax, double ay, double az, double gx, double gy, double gz, uint64_t time_ns);
void hm_iokit_set_battery(uint32_t percent, bool charging, bool external);
bool hm_metal_objc_swapchain_is_landscape();
}

namespace {
bool IsTvLauncher(const std::string &name)
{
    return name.find("PineBoard") != std::string::npos ||
           name.find("BreadBoard") != std::string::npos;
}

struct SpawnJob {
    uint32_t pid = 0;
    uint32_t ppid = 0;
    uint32_t uid = 0;
    uint32_t gid = 0;
    bool startSuspended = false;
    std::string guestExecutable;
    std::string hostExecutable;
    std::string targetSoname;
    std::vector<std::string> argv;
    std::vector<std::string> envp;
};

struct LiveProcRecord {
    uint32_t pid = 0;
    uint32_t ppid = 0;
    std::string executable;
    std::string soname;
    uint64_t startedNs = 0;
    uint32_t ownerAppPid = 0;
    uint64_t backgroundedNs = 0;
};

struct ExitRecord {
    uint32_t pid = 0;
    std::string executable;
    std::string status;
    int signal = 0;
    int64_t syscall = 0;
};

struct SimulatorState {
    std::mutex mutex;
    bool running = false;
    bool booting = false;
    bool wallpaperEnabled = false;
    bool widgetsEnabled = false;
    std::atomic<bool> unpackingRoot {false};
    std::atomic<uint64_t> unpackBytesDone {0};
    std::atomic<uint64_t> unpackBytesTotal {0};
    std::atomic<uint64_t> unpackEntries {0};
    HmIosSimulatorConfig config;
    std::string overlaySoname;
    std::unordered_map<std::string, std::string> targetByGuestPath;
    std::unordered_map<uint32_t, SpawnJob> pendingExecByPid;
    std::unordered_map<uint32_t, HmGuestSessionOwner *> activeOwnersByPid;
    std::map<uint32_t, LiveProcRecord> liveProcs;
    uint32_t foregroundAppPid = 0;
    uint64_t lifecycleEvictions = 0;
    std::deque<ExitRecord> recentExits;
    std::deque<std::string> missingBinaries;

    std::atomic<uint64_t> presentedFrames {0};
    std::atomic<uint64_t> lastPresentNs {0};
    std::atomic<uint32_t> frameWidth {0};
    std::atomic<uint32_t> frameHeight {0};
    std::atomic<uint32_t> frontSurfaceId {0};
    std::atomic<uint64_t> totalSpawns {0};
    std::atomic<uint64_t> totalExecHandoffs {0};
    std::atomic<uint64_t> bootStartNs {0};
    std::string bootError;
};

SimulatorState &Sim()
{
    static auto *s = new SimulatorState();
    return *s;
}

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

bool SkipWs(const std::string &s, size_t &i)
{
    while (i < s.size() && (s[i] == ' ' || s[i] == '\t' || s[i] == '\r' || s[i] == '\n')) ++i;
    return i < s.size();
}

bool ParseJsonStringAt(const std::string &s, size_t &i, std::string &out)
{
    out.clear();
    if (!SkipWs(s, i) || s[i] != '"') return false;
    ++i;
    while (i < s.size()) {
        const char ch = s[i++];
        if (ch == '"') return true;
        if (ch == '\\' && i < s.size()) {
            const char esc = s[i++];
            switch (esc) {
                case '"': out.push_back('"'); break;
                case '\\': out.push_back('\\'); break;
                case '/': out.push_back('/'); break;
                case 'b': out.push_back('\b'); break;
                case 'f': out.push_back('\f'); break;
                case 'n': out.push_back('\n'); break;
                case 'r': out.push_back('\r'); break;
                case 't': out.push_back('\t'); break;
                case 'u':
                    if (i + 4 <= s.size()) i += 4;
                    out.push_back('?');
                    break;
                default: out.push_back(esc); break;
            }
        } else {
            out.push_back(ch);
        }
    }
    return false;
}

std::vector<std::string> ParseJsonStringArray(const char *raw)
{
    std::vector<std::string> items;
    if (!raw || !raw[0]) return items;
    const std::string s(raw);
    size_t i = 0;
    if (!SkipWs(s, i) || s[i] != '[') return items;
    ++i;
    while (SkipWs(s, i) && s[i] != ']') {
        std::string val;
        if (!ParseJsonStringAt(s, i, val)) break;
        items.push_back(std::move(val));
        if (!SkipWs(s, i)) break;
        if (s[i] == ',') {
            ++i;
        } else if (s[i] == ']') {
            break;
        } else {
            break;
        }
    }
    return items;
}

std::string ExtractJsonField(const std::string &json, const std::string &key, size_t startPos = 0, size_t endLimit = std::string::npos)
{
    const std::string needle = "\"" + key + "\"";
    size_t pos = json.find(needle, startPos);
    if (pos == std::string::npos || (endLimit != std::string::npos && pos >= endLimit)) return {};
    pos = json.find(':', pos + needle.size());
    if (pos == std::string::npos || (endLimit != std::string::npos && pos >= endLimit)) return {};
    ++pos;
    std::string val;
    if (!ParseJsonStringAt(json, pos, val)) return {};
    return val;
}

void EnsureDirRecursive(const std::string &dirPath)
{
    if (dirPath.empty()) return;
    std::string acc;
    acc.reserve(dirPath.size());
    for (size_t i = 0; i < dirPath.size(); ++i) {
        acc.push_back(dirPath[i]);
        if (dirPath[i] == '/' && acc.size() > 1) {
            (void)mkdir(acc.c_str(), 0755);
        }
    }
    (void)mkdir(acc.c_str(), 0755);
}

uint64_t ParseOctalField(const char *buf, size_t len)
{
    uint64_t val = 0;
    size_t i = 0;
    while (i < len && (buf[i] == ' ' || buf[i] == '\0')) ++i;
    for (; i < len && buf[i] >= '0' && buf[i] <= '7'; ++i) {
        val = (val << 3) | static_cast<uint64_t>(buf[i] - '0');
    }
    return val;
}

bool IsSafeRelativeTarPath(const std::string &rel)
{
    if (rel.empty() || rel[0] == '/') return false;
    size_t pos = 0;
    while (pos < rel.size()) {
        const size_t slash = rel.find('/', pos);
        const std::string comp = slash == std::string::npos ? rel.substr(pos) : rel.substr(pos, slash - pos);
        if (comp == "..") return false;
        if (slash == std::string::npos) break;
        pos = slash + 1;
    }
    return true;
}

bool EnsureDirCached(const std::string &dirPath, std::string &lastDir)
{
    if (dirPath.empty() || dirPath == lastDir) return true;
    if (mkdir(dirPath.c_str(), 0755) == 0 || errno == EEXIST) {
        lastDir = dirPath;
        return true;
    }
    if (errno == ENOENT) {
        EnsureDirRecursive(dirPath);
        struct stat st {};
        if (stat(dirPath.c_str(), &st) == 0 && S_ISDIR(st.st_mode)) {
            lastDir = dirPath;
            return true;
        }
        return false;
    }
    return false;
}

class TarBufferedReader {
public:
    explicit TarBufferedReader(int fd, size_t bufSize = 4 * 1024 * 1024)
        : fd_(fd), buf_(bufSize) {}

    bool ReadExact(void *dst, size_t len)
    {
        auto *out = static_cast<uint8_t *>(dst);
        size_t remaining = len;
        while (remaining > 0) {
            if (pos_ < end_) {
                const size_t avail = end_ - pos_;
                const size_t take = std::min(avail, remaining);
                std::memcpy(out, buf_.data() + pos_, take);
                pos_ += take;
                out += take;
                remaining -= take;
                totalRead_ += take;
                continue;
            }
            if (remaining >= buf_.size()) {
                const ssize_t n = read(fd_, out, remaining);
                if (n <= 0) {
                    if (n < 0 && errno == EINTR) continue;
                    return false;
                }
                out += static_cast<size_t>(n);
                remaining -= static_cast<size_t>(n);
                totalRead_ += static_cast<uint64_t>(n);
                continue;
            }
            if (!Refill()) return false;
        }
        return true;
    }

    int ReadHeader(char (&hdr)[512])
    {
        size_t got = 0;
        while (got < 512) {
            if (pos_ < end_) {
                const size_t take = std::min(end_ - pos_, 512 - got);
                std::memcpy(hdr + got, buf_.data() + pos_, take);
                pos_ += take;
                got += take;
                totalRead_ += take;
                continue;
            }
            if (!Refill()) {
                return got == 0 ? 0 : -1;
            }
        }
        return 1;
    }

    bool CopyPayloadToFd(uint64_t len, int outFd)
    {
        uint64_t remaining = len;
        while (remaining > 0) {
            if (pos_ == end_) {
                if (!Refill()) return false;
            }
            const size_t avail = end_ - pos_;
            const size_t chunk = static_cast<size_t>(std::min<uint64_t>(avail, remaining));
            const uint8_t *ptr = buf_.data() + pos_;
            size_t written = 0;
            while (written < chunk) {
                const ssize_t w = write(outFd, ptr + written, chunk - written);
                if (w < 0) {
                    if (errno == EINTR) continue;
                    return false;
                }
                written += static_cast<size_t>(w);
            }
            pos_ += chunk;
            remaining -= chunk;
            totalRead_ += chunk;
        }
        return true;
    }

    bool Skip(uint64_t len)
    {
        uint64_t remaining = len;
        while (remaining > 0) {
            if (pos_ < end_) {
                const size_t take = static_cast<size_t>(std::min<uint64_t>(end_ - pos_, remaining));
                pos_ += take;
                remaining -= take;
                totalRead_ += take;
            } else {
                if (remaining >= buf_.size()) {
                    if (lseek(fd_, static_cast<off_t>(remaining), SEEK_CUR) >= 0) {
                        totalRead_ += remaining;
                        return true;
                    }
                }
                if (!Refill()) return false;
            }
        }
        return true;
    }

    uint64_t TotalRead() const { return totalRead_; }

private:
    bool Refill()
    {
        pos_ = 0;
        end_ = 0;
        for (;;) {
            const ssize_t n = read(fd_, buf_.data(), buf_.size());
            if (n < 0) {
                if (errno == EINTR) continue;
                return false;
            }
            if (n == 0) return false;
            end_ = static_cast<size_t>(n);
            return true;
        }
    }

    int fd_ = -1;
    std::vector<uint8_t> buf_;
    size_t pos_ = 0;
    size_t end_ = 0;
    uint64_t totalRead_ = 0;
};

bool UnpackPendingIosRootTar(
    const std::string &hostFilesDir,
    const std::string &iosRoot,
    std::string &error,
    SimulatorState *simState)
{
    if (hostFilesDir.empty()) return true;
    const std::string tarPath = hostFilesDir + "/ios-root.tar";
    struct stat st {};
    if (stat(tarPath.c_str(), &st) != 0 || !S_ISREG(st.st_mode)) {
        return true;
    }
    const uint64_t totalSize = static_cast<uint64_t>(st.st_size);
    if (simState) {
        simState->unpackBytesDone.store(0, std::memory_order_relaxed);
        simState->unpackBytesTotal.store(totalSize, std::memory_order_relaxed);
        simState->unpackEntries.store(0, std::memory_order_relaxed);
        simState->unpackingRoot.store(true, std::memory_order_release);
    }
    struct UnpackGuard {
        SimulatorState *s;
        ~UnpackGuard() {
            if (s) s->unpackingRoot.store(false, std::memory_order_release);
        }
    } guard{simState};

    const auto startTime = std::chrono::steady_clock::now();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
        "Unpacking pending ios-root.tar (%{public}llu bytes) into %{public}s...",
        static_cast<unsigned long long>(totalSize), iosRoot.c_str());

    const int tarFd = open(tarPath.c_str(), O_RDONLY);
    if (tarFd < 0) {
        error = "open-ios-root-tar-failed:" + tarPath;
        return false;
    }
    EnsureDirRecursive(iosRoot);

    TarBufferedReader reader(tarFd);
    std::string gnuLongName;
    std::string gnuLongLink;
    std::string lastDir;
    uint64_t extractedEntries = 0;

    for (;;) {
        char hdr[512];
        const int hr = reader.ReadHeader(hdr);
        if (hr == 0) break;
        if (hr < 0) {
            close(tarFd);
            error = "truncated-tar-header";
            return false;
        }
        bool allZero = true;
        for (char c : hdr) {
            if (c != 0) {
                allZero = false;
                break;
            }
        }
        if (allZero) continue;

        const uint64_t mode = ParseOctalField(hdr + 100, 8);
        const uint64_t size = ParseOctalField(hdr + 124, 12);
        const char typeFlag = hdr[156];

        if (typeFlag == 'L' || typeFlag == 'K') {
            std::string longStr;
            longStr.resize(static_cast<size_t>(size));
            if (size > 0 && !reader.ReadExact(longStr.data(), static_cast<size_t>(size))) {
                close(tarFd);
                error = "truncated-tar-gnu-long-entry";
                return false;
            }
            const uint64_t pad = (512 - (size % 512)) % 512;
            if (pad > 0 && !reader.Skip(pad)) {
                close(tarFd);
                error = "truncated-tar-gnu-long-pad";
                return false;
            }
            while (!longStr.empty() && longStr.back() == '\0') longStr.pop_back();
            if (typeFlag == 'L') {
                gnuLongName = std::move(longStr);
            } else {
                gnuLongLink = std::move(longStr);
            }
            continue;
        }

        std::string entryName;
        if (!gnuLongName.empty()) {
            entryName = std::move(gnuLongName);
            gnuLongName.clear();
        } else {
            const size_t nameLen = strnlen(hdr, 100);
            const size_t prefixLen = strnlen(hdr + 345, 155);
            if (prefixLen > 0 && std::memcmp(hdr + 257, "ustar", 5) == 0) {
                entryName.assign(hdr + 345, prefixLen);
                entryName.push_back('/');
                entryName.append(hdr, nameLen);
            } else {
                entryName.assign(hdr, nameLen);
            }
        }

        std::string linkTarget;
        if (!gnuLongLink.empty()) {
            linkTarget = std::move(gnuLongLink);
            gnuLongLink.clear();
        } else {
            linkTarget.assign(hdr + 157, strnlen(hdr + 157, 100));
        }

        while (entryName.rfind("./", 0) == 0) entryName.erase(0, 2);
        while (!entryName.empty() && entryName.back() == '/') entryName.pop_back();

        if (entryName.empty() || entryName == "." || !IsSafeRelativeTarPath(entryName)) {
            const uint64_t skip = size + ((512 - (size % 512)) % 512);
            if (skip > 0 && !reader.Skip(skip)) {
                close(tarFd);
                error = "truncated-tar-skip";
                return false;
            }
            continue;
        }

        const std::string destPath = iosRoot + "/" + entryName;
        const size_t lastSlash = destPath.rfind('/');
        if (lastSlash != std::string::npos && lastSlash > 0) {
            if (!EnsureDirCached(destPath.substr(0, lastSlash), lastDir)) {
                EnsureDirRecursive(destPath.substr(0, lastSlash));
            }
        }

        if (typeFlag == '5') {
            (void)EnsureDirCached(destPath, lastDir);
            if (size > 0) {
                const uint64_t skip = size + ((512 - (size % 512)) % 512);
                if (!reader.Skip(skip)) {
                    close(tarFd);
                    error = "truncated-tar-dir-skip";
                    return false;
                }
            }
            ++extractedEntries;
        } else if (typeFlag == '2') {
            (void)unlink(destPath.c_str());
            (void)hm_sim_create_symlink(destPath.c_str(), linkTarget.c_str(), false);
            if (size > 0) {
                const uint64_t skip = size + ((512 - (size % 512)) % 512);
                if (!reader.Skip(skip)) {
                    close(tarFd);
                    error = "truncated-tar-link-skip";
                    return false;
                }
            }
            ++extractedEntries;
        } else if (typeFlag == '0' || typeFlag == '\0') {
            const mode_t fileMode = (mode & 0111) ? 0755 : 0644;
            int outFd = open(destPath.c_str(), O_WRONLY | O_CREAT | O_EXCL, fileMode);
            if (outFd < 0 && errno == EEXIST) {
                (void)unlink(destPath.c_str());
                outFd = open(destPath.c_str(), O_WRONLY | O_CREAT | O_TRUNC, fileMode);
            }
            if (outFd < 0) {
                close(tarFd);
                error = "tar-write-failed:" + destPath + " errno=" + std::to_string(errno);
                return false;
            }
            if (size > 0 && !reader.CopyPayloadToFd(size, outFd)) {
                close(outFd);
                close(tarFd);
                error = "truncated-tar-payload:" + entryName;
                return false;
            }
            (void)fchmod(outFd, fileMode);
            close(outFd);
            const uint64_t pad = (512 - (size % 512)) % 512;
            if (pad > 0 && !reader.Skip(pad)) {
                close(tarFd);
                error = "truncated-tar-file-pad";
                return false;
            }
            ++extractedEntries;
        } else {
            const uint64_t skip = size + ((512 - (size % 512)) % 512);
            if (skip > 0 && !reader.Skip(skip)) {
                close(tarFd);
                error = "truncated-tar-other-skip";
                return false;
            }
        }

        if (simState && (extractedEntries & 0xFF) == 0) {
            simState->unpackBytesDone.store(reader.TotalRead(), std::memory_order_relaxed);
            simState->unpackEntries.store(extractedEntries, std::memory_order_relaxed);
        }
    }

    if (simState) {
        simState->unpackBytesDone.store(totalSize, std::memory_order_relaxed);
        simState->unpackEntries.store(extractedEntries, std::memory_order_relaxed);
    }
    close(tarFd);
    (void)unlink(tarPath.c_str());
    const auto elapsedMs = std::chrono::duration_cast<std::chrono::milliseconds>(
        std::chrono::steady_clock::now() - startTime).count();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
        "Unpacked ios-root.tar (%{public}llu entries, %{public}llu bytes) in %{public}lld ms and removed archive",
        static_cast<unsigned long long>(extractedEntries),
        static_cast<unsigned long long>(totalSize),
        static_cast<long long>(elapsedMs));
    return true;
}

bool IsSafeIanaZoneName(const std::string &zone)
{
    if (zone.empty() || zone.front() == '/' || zone.back() == '/' ||
        zone.find("..") != std::string::npos) {
        return false;
    }
    for (unsigned char c : zone) {
        if (!(std::isalnum(c) || c == '/' || c == '_' || c == '+' || c == '-')) {
            return false;
        }
    }
    return true;
}

std::string DetectHostIanaZone(const std::string &iosRoot)
{
    const std::string zoneRoot = iosRoot + "/usr/share/zoneinfo.default/";
    auto zoneExists = [&](const std::string &z) {
        if (!IsSafeIanaZoneName(z)) return false;
        struct stat zst {};
        return stat((zoneRoot + z).c_str(), &zst) == 0 && S_ISREG(zst.st_mode);
    };
    for (const char *envName : {"HM_TZ", "TZ"}) {
        if (const char *val = std::getenv(envName)) {
            std::string candidate(val);
            if (!candidate.empty() && candidate[0] == ':') {
                candidate.erase(candidate.begin());
            }
            if (zoneExists(candidate)) {
                return candidate;
            }
        }
    }
    const time_t now = std::time(nullptr);
    struct tm localTm {};
    if (localtime_r(&now, &localTm) != nullptr) {
        const long secs = localTm.tm_gmtoff;
        if (secs == 0) {
            return "UTC";
        }
        if (secs % 3600 == 0) {
            const long hours = secs / 3600;
            // IANA Etc/GMT uses POSIX inverted signs: UTC+8 == Etc/GMT-8.
            if (hours > 0 && hours <= 14) {
                const std::string z = "Etc/GMT-" + std::to_string(hours);
                if (zoneExists(z)) return z;
            } else if (hours < 0 && -hours <= 12) {
                const std::string z = "Etc/GMT+" + std::to_string(-hours);
                if (zoneExists(z)) return z;
            }
        }
    }
    return "UTC";
}

void SyncGuestTimeZone(const std::string &iosRoot)
{
    struct stat st {};
    EnsureDirRecursive(iosRoot + "/private/var/db/timezone");

    // `/usr/libexec/tzinit` normally creates `/private/var/db/timezone/zoneinfo` ->
    // `/usr/share/zoneinfo.default` at early boot, and `/usr/share/zoneinfo` ->
    // `/var/db/timezone/zoneinfo`. Recreate both as virtual symlinks when absent.
    const std::string tzZoneinfo = iosRoot + "/private/var/db/timezone/zoneinfo";
    if (lstat(tzZoneinfo.c_str(), &st) != 0) {
        (void)hm_sim_create_symlink(tzZoneinfo.c_str(), "/usr/share/zoneinfo.default", false);
    }
    const std::string usrZoneinfo = iosRoot + "/usr/share/zoneinfo";
    const std::string usrZoneinfoDefault = iosRoot + "/usr/share/zoneinfo.default";
    if (lstat(usrZoneinfo.c_str(), &st) != 0 && stat(usrZoneinfoDefault.c_str(), &st) == 0) {
        (void)hm_sim_create_symlink(usrZoneinfo.c_str(), "/var/db/timezone/zoneinfo", false);
    }

    // Point `/private/var/db/timezone/localtime` into `/var/db/timezone/zoneinfo/<zone>`
    // matching iOS Settings & CFTimeZoneCopySystem(), refreshing on every boot so stale
    // `/usr/share/zoneinfo.default/UTC` links or host timezone changes stay in sync.
    const std::string zone = DetectHostIanaZone(iosRoot);
    const std::string target = "/var/db/timezone/zoneinfo/" + zone;
    const std::string localtimeLink = iosRoot + "/private/var/db/timezone/localtime";
    (void)unlink(localtimeLink.c_str());
    (void)hm_sim_create_symlink(localtimeLink.c_str(), target.c_str(), false);
}

void EnsureCacheLinksInIosRoot(const std::string &iosRoot, const std::string &hostFilesDir)
{
    struct stat st {};

    // Ensure top-level POSIX `/var`, `/etc`, `/tmp` virtual symlinks exist
    // even on HarmonyOS filesystems where kernel `symlink()` is blocked by SELinux.
    const std::pair<const char *, const char *> guestLinks[] = {
        {"/var", "private/var"},
        {"/etc", "private/etc"},
        {"/tmp", "private/var/tmp"},
    };
    for (const auto &kv : guestLinks) {
        const std::string lp = iosRoot + kv.first;
        if (lstat(lp.c_str(), &st) != 0) {
            (void)hm_sim_create_symlink(lp.c_str(), kv.second, false);
        }
    }
    SyncGuestTimeZone(iosRoot);

    if (hostFilesDir.empty()) return;
    // Derive per-VM sysroot from `HM_IOSCACHE_MODULE` when running a secondary VM
    // instance (`sysroot-<cacheMod>`), so secondary instances never share
    // `cache-data.pack` or `dyld_shared_cache` with primary `<hostFilesDir>/sysroot`.
    std::string hostSysroot = hostFilesDir + "/sysroot";
    const char *envCacheMod = std::getenv("HM_IOSCACHE_MODULE");
    if (envCacheMod && envCacheMod[0] && std::string(envCacheMod) != "ioscache") {
        hostSysroot = hostFilesDir + "/sysroot-" + envCacheMod;
    } else if (iosRoot.find("/vms/") != std::string::npos) {
        const size_t slash = iosRoot.rfind('/');
        if (slash != std::string::npos) {
            hostSysroot = iosRoot.substr(0, slash) + "/sysroot";
        }
    }

    const std::string dstPack = iosRoot + "/cache-data.pack";
    const std::string srcPack = hostSysroot + "/cache-data.pack";
    if (lstat(dstPack.c_str(), &st) != 0 && stat(srcPack.c_str(), &st) == 0) {
        (void)hm_sim_create_symlink(dstPack.c_str(), srcPack.c_str(), true);
    }

    const std::string dyldDirRel = "/System/Cryptexes/OS/System/Library/Caches/com.apple.dyld";
    const std::string srcDyldCache = hostSysroot + dyldDirRel + "/dyld_shared_cache_arm64e";
    if (stat(srcDyldCache.c_str(), &st) == 0) {
        std::string cryptexOsDir;
        if (hm_sim_resolve_host_path(iosRoot.c_str(), "/System/Cryptexes/OS", cryptexOsDir)) {
            const std::string resolvedCacheDir = cryptexOsDir + "/System/Library/Caches/com.apple.dyld";
            const std::string dstResolvedCache = resolvedCacheDir + "/dyld_shared_cache_arm64e";
            if (lstat(dstResolvedCache.c_str(), &st) != 0) {
                EnsureDirRecursive(resolvedCacheDir);
                (void)hm_sim_create_symlink(dstResolvedCache.c_str(), srcDyldCache.c_str(), true);
            }
        }
        const std::string prebootCacheDir = iosRoot + "/private/preboot/Cryptexes/OS/System/Library/Caches/com.apple.dyld";
        const std::string dstPrebootCache = prebootCacheDir + "/dyld_shared_cache_arm64e";
        if (lstat(dstPrebootCache.c_str(), &st) != 0) {
            EnsureDirRecursive(prebootCacheDir);
            (void)hm_sim_create_symlink(dstPrebootCache.c_str(), srcDyldCache.c_str(), true);
        }
        const std::string plainDyldDirRel = "/System/Library/Caches/com.apple.dyld";
        const std::string dstPlainDyldCache = iosRoot + plainDyldDirRel + "/dyld_shared_cache_arm64e";
        if (lstat(dstPlainDyldCache.c_str(), &st) != 0) {
            EnsureDirRecursive(iosRoot + plainDyldDirRel);
            (void)hm_sim_create_symlink(dstPlainDyldCache.c_str(), srcDyldCache.c_str(), true);
        }
    }

    // Host-bind Fonts & ICU/zoneinfo/locale from shared sysroot when not extracted in ios-root
    const std::string dstFonts = iosRoot + "/System/Library/Fonts";
    const std::string srcFonts = hostSysroot + "/System/Library/Fonts";
    if (lstat(dstFonts.c_str(), &st) != 0 && stat(srcFonts.c_str(), &st) == 0) {
        EnsureDirRecursive(iosRoot + "/System/Library");
        (void)hm_sim_create_symlink(dstFonts.c_str(), srcFonts.c_str(), true);
    }
    const std::string dstShare = iosRoot + "/usr/share";
    const std::string srcShare = hostSysroot + "/usr/share";
    if (lstat(dstShare.c_str(), &st) != 0 && stat(srcShare.c_str(), &st) == 0) {
        EnsureDirRecursive(iosRoot + "/usr");
        (void)hm_sim_create_symlink(dstShare.c_str(), srcShare.c_str(), true);
    }

    // Place synthetic APFS disk0s1 at `${hostFilesDir}/disks/disk0s1` where `iokit_sim::resolve_disk_node` looks it up
    const std::string bundledDisk = iosRoot + "/.sim_disks/disk0s1";
    const std::string hostDiskDir = hostFilesDir + "/disks";
    const std::string hostDisk = hostDiskDir + "/disk0s1";
    if (stat(hostDisk.c_str(), &st) != 0 && stat(bundledDisk.c_str(), &st) == 0) {
        EnsureDirRecursive(hostDiskDir);
        std::ifstream src(bundledDisk, std::ios::binary);
        std::ofstream dst(hostDisk, std::ios::binary | std::ios::trunc);
        if (src && dst) {
            dst << src.rdbuf();
        }
    }

    EnsureDirRecursive(iosRoot + "/private/var/run");
    EnsureDirRecursive(iosRoot + "/private/var/tmp");
    EnsureDirRecursive(iosRoot + "/private/var/log");
    EnsureDirRecursive(iosRoot + "/private/var/db");
    auto touchMarker = [](const std::string &path) {
        struct stat markerSt {};
        if (stat(path.c_str(), &markerSt) != 0) {
            std::ofstream out(path, std::ios::binary | std::ios::trunc);
        }
    };
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics");
    (void)chmod((iosRoot + "/private/var/db/diagnostics").c_str(), 0751);
    touchMarker(iosRoot + "/private/var/db/diagnostics/.migrated");
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics/timesync");
    touchMarker(iosRoot + "/private/var/db/diagnostics/timesync/.migrated");
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics/Persist");
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics/Special");
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics/HighVolume");
    EnsureDirRecursive(iosRoot + "/private/var/db/diagnostics/Signpost");
    EnsureDirRecursive(iosRoot + "/private/var/db/uuidtext");
    touchMarker(iosRoot + "/private/var/db/uuidtext/.migrated");
    EnsureDirRecursive(iosRoot + "/private/var/preferences/Logging/Subsystems");
    EnsureDirRecursive(iosRoot + "/private/var/containers/Data/System");
    EnsureDirRecursive(iosRoot + "/private/var/containers/Shared/SystemGroup");
    EnsureDirRecursive(iosRoot + "/private/var/containers/Bundle/Application");
    EnsureDirRecursive(iosRoot + "/private/var/mobile/Containers/Data/Application");
    EnsureDirRecursive(iosRoot + "/private/var/mobile/Containers/Shared/AppGroup");
    EnsureDirRecursive(iosRoot + "/private/var/mobile/Library/Preferences");
    EnsureDirRecursive(iosRoot + "/private/var/mobile/Library/Caches");
    EnsureDirRecursive(iosRoot + "/private/var/root/Library/Preferences");
    EnsureDirRecursive(iosRoot + "/Applications");

    // On real iOS, `/usr/libexec/containermanagerd_system` is a hardlink of
    // `/usr/libexec/containermanagerd` invoked with `--runmode=privileged`.
    const std::string cmPath = iosRoot + "/usr/libexec/containermanagerd";
    const std::string cmSysPath = iosRoot + "/usr/libexec/containermanagerd_system";
    if (stat(cmSysPath.c_str(), &st) != 0 && stat(cmPath.c_str(), &st) == 0) {
        std::ifstream src(cmPath, std::ios::binary);
        std::ofstream dst(cmSysPath, std::ios::binary | std::ios::trunc);
        if (src && dst) {
            dst << src.rdbuf();
            dst.close();
            (void)chmod(cmSysPath.c_str(), 0755);
        }
    }
}

void RegisterTargetAliasesLocked(SimulatorState &sim, const std::string &guestPath, const std::string &soname)
{
    if (guestPath.empty() || soname.empty()) return;
    sim.targetByGuestPath[guestPath] = soname;
    if (guestPath.rfind("/private/var/", 0) == 0) {
        sim.targetByGuestPath[guestPath.substr(8)] = soname; // -> /var/...
    } else if (guestPath.rfind("/var/", 0) == 0) {
        sim.targetByGuestPath["/private" + guestPath] = soname;
    }
    if (guestPath.rfind("/System/Cryptexes/OS/", 0) == 0) {
        sim.targetByGuestPath[guestPath.substr(20)] = soname;
    } else if (guestPath.rfind("/System/", 0) == 0 || guestPath.rfind("/usr/", 0) == 0) {
        sim.targetByGuestPath["/System/Cryptexes/OS" + guestPath] = soname;
    }
    if (guestPath == "/usr/libexec/containermanagerd") {
        sim.targetByGuestPath["/usr/libexec/containermanagerd_system"] = soname;
        sim.targetByGuestPath["/System/Cryptexes/OS/usr/libexec/containermanagerd_system"] = soname;
    }
}

bool TryLazyLoadSystemAotBundle(const char *hostPath, int fd, HmLazyAotBundleResult &out);

bool LoadSystemTargetManifestLocked(SimulatorState &sim, std::string &error)
{
    const std::string manifestPath = sim.config.iosRoot + "/System/Library/Caches/harmonios/ios-system-targets.json";
    std::ifstream in(manifestPath);
    if (!in) {
        error = "missing-ios-system-targets-manifest:" + manifestPath;
        return false;
    }
    std::ostringstream ss;
    ss << in.rdbuf();
    const std::string content = ss.str();

    sim.overlaySoname = ExtractJsonField(content, "overlaySoname");
    const size_t targetsPos = content.find("\"targets\"");
    if (targetsPos == std::string::npos) {
        error = "invalid-ios-system-targets-manifest";
        return false;
    }
    size_t cursor = content.find('[', targetsPos);
    if (cursor == std::string::npos) {
        error = "invalid-ios-system-targets-array";
        return false;
    }
    while (cursor < content.size()) {
        const size_t objStart = content.find('{', cursor);
        if (objStart == std::string::npos) break;
        const size_t objEnd = content.find('}', objStart);
        if (objEnd == std::string::npos) break;
        const std::string guestPath = ExtractJsonField(content, "guestPath", objStart, objEnd);
        const std::string soname = ExtractJsonField(content, "soname", objStart, objEnd);
        if (!guestPath.empty() && !soname.empty()) {
            RegisterTargetAliasesLocked(sim, guestPath, soname);
        }
        cursor = objEnd + 1;
    }
    if (sim.targetByGuestPath.find("/sbin/launchd") == sim.targetByGuestPath.end()) {
        error = "launchd-target-missing-in-manifest";
        return false;
    }
    hm_objc_aot_set_lazy_bundle_resolver(&TryLazyLoadSystemAotBundle);
    return true;
}

std::string ExtractGuestModuleFromHostPath(const std::string &hostPath)
{
    const size_t hapsPos = hostPath.find("/haps/");
    if (hapsPos == std::string::npos) return {};
    const size_t modStart = hapsPos + 6;
    const size_t modEnd = hostPath.find('/', modStart);
    const std::string modName = (modEnd == std::string::npos)
        ? hostPath.substr(modStart)
        : hostPath.substr(modStart, modEnd - modStart);
    if (modName.rfind("guest_", 0) != 0) return {};
    return modName;
}

std::string ResolveGuestAppTargetSoname(const std::string &hostBundleDir, std::string *outExecutable)
{
    if (outExecutable) outExecutable->clear();
    std::string targetSo;
    const std::string manifestPath = hostBundleDir + "/manifest.json";
    std::ifstream mf(manifestPath);
    if (mf) {
        std::ostringstream ss;
        ss << mf.rdbuf();
        const std::string content = ss.str();
        if (outExecutable) {
            *outExecutable = ExtractJsonField(content, "executable");
        }
        targetSo = ExtractJsonField(content, "library");
        if (targetSo.empty()) {
            targetSo = ExtractJsonField(content, "soname");
        }
    }
    if (targetSo.empty()) {
        const std::string modName = ExtractGuestModuleFromHostPath(hostBundleDir);
        if (!modName.empty()) {
            targetSo = "libhm_target_" + modName + ".so";
        }
    }
    return targetSo;
}

void DiscoverInstalledGuestAppsLocked(SimulatorState &sim)
{
    const std::string bundleAppsDir = sim.config.iosRoot + "/private/var/containers/Bundle/Application";
    DIR *dir = opendir(bundleAppsDir.c_str());
    if (!dir) return;
    while (struct dirent *ent = readdir(dir)) {
        const std::string uuid = ent->d_name;
        if (uuid.empty() || uuid[0] == '.') continue;
        const std::string containerDir = bundleAppsDir + "/" + uuid;
        DIR *cdir = opendir(containerDir.c_str());
        if (!cdir) continue;
        while (struct dirent *appEnt = readdir(cdir)) {
            const std::string appName = appEnt->d_name;
            if (appName.empty() || appName[0] == '.') continue;
            if (appName == "HarmoniosHome.app") continue;
            if (appName.size() <= 4 || appName.substr(appName.size() - 4) != ".app") continue;

            const std::string guestBundleDir =
                "/private/var/containers/Bundle/Application/" + uuid + "/" + appName;
            std::string hostBundleDir;
            if (!hm_sim_resolve_host_path(sim.config.iosRoot.c_str(), guestBundleDir.c_str(), hostBundleDir)) {
                continue;
            }
            std::string executable;
            const std::string targetSo = ResolveGuestAppTargetSoname(hostBundleDir, &executable);
            if (executable.empty() || targetSo.empty()) continue;

            const std::string hostExe = hostBundleDir + "/" + executable;
            struct stat st {};
            if (stat(hostExe.c_str(), &st) != 0 || !S_ISREG(st.st_mode)) continue;

            const std::string guestExe = guestBundleDir + "/" + executable;
            if (sim.targetByGuestPath.find(guestExe) == sim.targetByGuestPath.end()) {
                RegisterTargetAliasesLocked(sim, guestExe, targetSo);
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Registered installed user app %{public}s -> %{public}s",
                    guestExe.c_str(), targetSo.c_str());
            }
        }
        closedir(cdir);
    }
    closedir(dir);
}

std::string ExpectedTargetBytes(const HmTargetDescriptor &d, const std::string &hostPath, std::vector<uint8_t> &expected)
{
    std::ifstream input(hostPath, std::ios::binary | std::ios::ate);
    if (!input || input.tellg() < 8 || input.tellg() > (512LL << 20)) return "sim-original-file:" + hostPath;
    expected.resize(static_cast<size_t>(input.tellg()));
    input.seekg(0);
    if (!input.read(reinterpret_cast<char *>(expected.data()), static_cast<std::streamsize>(expected.size()))) {
        return "sim-original-read:" + hostPath;
    }
    // Apply the same arm64e PAC stripping that `build_arm64e_system_target_elf_bytes`
    // applied when compiling `libhm_sys_*.so`, so raw arm64e binaries in RootFS
    // (such as `accountsd`) match their PAC-stripped AOT `.so` image.
    (void)hm_pac_strip_macho_bytes(expected.data(), expected.size());
    // Apply the same inline `svc #0x80` -> `brk` and `mrs xN, tpidrro_el0` -> `brk`
    // rewrites that `build_arm64e_system_target_elf_bytes` applied to executable
    // Mach-O sections when emitting `libhm_sys_*.so` (e.g. `/usr/libexec/logd`).
    if (expected.size() >= 32) {
        uint32_t magic = 0, ncmds = 0;
        std::memcpy(&magic, expected.data(), 4);
        std::memcpy(&ncmds, expected.data() + 16, 4);
        if (magic == 0xfeedfacfU && ncmds <= 256) {
            size_t cmdOff = 32;
            for (uint32_t ci = 0; ci < ncmds && cmdOff + 8 <= expected.size(); ++ci) {
                uint32_t cmd = 0, cmdSize = 0;
                std::memcpy(&cmd, expected.data() + cmdOff, 4);
                std::memcpy(&cmdSize, expected.data() + cmdOff + 4, 4);
                if (cmdSize < 8 || cmdOff + cmdSize > expected.size()) break;
                if (cmd == 0x19U && cmdSize >= 72) { // LC_SEGMENT_64
                    uint64_t segFileOff = 0, segFileSize = 0;
                    uint32_t initProt = 0, nsects = 0;
                    std::memcpy(&segFileOff, expected.data() + cmdOff + 40, 8);
                    std::memcpy(&segFileSize, expected.data() + cmdOff + 48, 8);
                    std::memcpy(&initProt, expected.data() + cmdOff + 60, 4);
                    std::memcpy(&nsects, expected.data() + cmdOff + 64, 4);
                    if ((initProt & 4U) != 0 && nsects <= 256) {
                        for (uint32_t si = 0; si < nsects; ++si) {
                            const size_t secMeta = cmdOff + 72 + static_cast<size_t>(si) * 80;
                            if (secMeta + 80 > cmdOff + cmdSize) break;
                            uint64_t secSize = 0;
                            uint32_t secOff = 0, secFlags = 0;
                            std::memcpy(&secSize, expected.data() + secMeta + 40, 8);
                            std::memcpy(&secOff, expected.data() + secMeta + 48, 4);
                            std::memcpy(&secFlags, expected.data() + secMeta + 64, 4);
                            if ((secFlags & 0x80000400U) == 0) continue;
                            if (secOff < segFileOff ||
                                static_cast<uint64_t>(secOff) + secSize > segFileOff + segFileSize ||
                                static_cast<uint64_t>(secOff) + secSize > expected.size()) {
                                continue;
                            }
                            const size_t endOff = static_cast<size_t>(secOff + secSize);
                            for (size_t at = secOff; at + 4 <= endOff; at += 4) {
                                uint32_t w = 0;
                                std::memcpy(&w, expected.data() + at, 4);
                                uint32_t repl = 0;
                                if (w == 0xd4001001U) {
                                    repl = 0xd42909a0U;
                                } else if ((w & ~31U) == 0xd53bd060U) {
                                    repl = 0xd4294000U | ((w & 31U) << 5);
                                } else if ((w & ~31U) == 0xd53bd040U) {
                                    repl = 0xd2800000U | (w & 31U);
                                }
                                if (repl != 0) {
                                    std::memcpy(expected.data() + at, &repl, 4);
                                }
                            }
                        }
                    }
                }
                cmdOff += cmdSize;
            }
        }
    }
    uint64_t previousPc = 0;
    const auto *sites = static_cast<const HmTargetSwiftVwtAddressSite *>(d.swiftVwtAddressSites);
    for (size_t i = 0; i < d.swiftVwtAddressSiteCount; ++i) {
        const auto &site = sites[i];
        if (site.pc <= previousPc || site.pc < 4 || site.pc > d.span - 4 ||
            site.fileOffset < 4 || site.fileOffset > expected.size() - 4) {
            return "sim-swift-site-range";
        }
        uint32_t words[2] {};
        std::memcpy(words, expected.data() + site.fileOffset - 4, sizeof(words));
        const auto table = site.metadataLoad & 31, metadata = (site.metadataLoad >> 5) & 31;
        if (words[0] != site.metadataLoad || words[1] != site.operation ||
            (site.metadataLoad & 0xffe00c00U) != 0xf8400000U || ((site.metadataLoad >> 12) & 0x1ff) != 0x1f8 ||
            (site.operation & 0xffc00000U) != 0x91000000U || ((site.operation >> 10) & 0xfff) != 64 ||
            ((site.operation >> 5) & 31) != table || table == 31 || metadata == 31 ||
            metadata == table || (site.operation & 31) == 31) {
            return "sim-swift-site-mismatch";
        }
        std::memcpy(expected.data() + site.fileOffset, &d.swiftVwtAddressBrk, 4);
        previousPc = site.pc;
    }
    if (d.entryOffset > expected.size() - 4) return "sim-entry-range";
    uint32_t word = 0;
    std::memcpy(&word, expected.data() + d.entryOffset, 4);
    if (word != d.entryOriginalWord || d.entryReplayKind != HmEntryReplayKindForInstruction(word)) {
        return "sim-entry-mismatch";
    }
    if (d.entryWitnessInstalled) {
        if (!HmEntryPrologueSupported(word)) return "sim-entry-unsupported";
        std::memcpy(expected.data() + d.entryOffset, &d.entryWitnessInstruction, 4);
    }
    return {};
}

bool ResolveSpawnTargetLocked(SimulatorState &sim, const std::string &rawGuestExe,
    std::string &outGuestExe, std::string &outHostExe, std::string &outSoname)
{
    if (rawGuestExe.empty()) return false;
    std::string normalized = rawGuestExe[0] == '/' ? rawGuestExe : ("/" + rawGuestExe);
    auto it = sim.targetByGuestPath.find(normalized);
    if (it == sim.targetByGuestPath.end()) {
        // Dynamically resolve user apps launched from
        // `/[private/]var/containers/Bundle/Application/<UUID>/<AppName>.app/<Executable>`.
        if (normalized.rfind("/private/var/containers/Bundle/Application/", 0) == 0 ||
            normalized.rfind("/var/containers/Bundle/Application/", 0) == 0) {
            const size_t appPos = normalized.find(".app/");
            if (appPos != std::string::npos) {
                const std::string guestBundleDir = normalized.substr(0, appPos + 4);
                std::string hostBundleDir;
                if (hm_sim_resolve_host_path(sim.config.iosRoot.c_str(), guestBundleDir.c_str(), hostBundleDir)) {
                    const std::string targetSo = ResolveGuestAppTargetSoname(hostBundleDir, nullptr);
                    if (!targetSo.empty()) {
                        RegisterTargetAliasesLocked(sim, normalized, targetSo);
                        it = sim.targetByGuestPath.find(normalized);
                    }
                }
            }
        }
    }
    if (it == sim.targetByGuestPath.end()) return false;

    std::string hostCandidate;
    if (!hm_sim_resolve_host_path(sim.config.iosRoot.c_str(), normalized.c_str(), hostCandidate)) {
        hostCandidate = sim.config.iosRoot + normalized;
    }
    struct stat st {};
    if (stat(hostCandidate.c_str(), &st) != 0 || !S_ISREG(st.st_mode)) {
        // Check `/System/Cryptexes/OS` fallback when symlink or cryptex tree houses the Mach-O.
        const std::string cryptexGuest = "/System/Cryptexes/OS" + normalized;
        if (!hm_sim_resolve_host_path(sim.config.iosRoot.c_str(), cryptexGuest.c_str(), hostCandidate)) {
            hostCandidate = sim.config.iosRoot + cryptexGuest;
        }
        if (stat(hostCandidate.c_str(), &st) != 0 || !S_ISREG(st.st_mode)) {
            return false;
        }
    }
    outGuestExe = normalized;
    outHostExe = hostCandidate;
    outSoname = it->second;
    return true;
}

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

namespace {
std::atomic<uint64_t> g_activeProjectedWindowHandle {0};
std::mutex g_pendingOpenAppMutex;
std::string g_pendingOpenAppBundleId;
std::atomic<uint64_t> g_pendingOpenAppSeq {0};
std::atomic<uint64_t> g_handledOpenAppSeq {0};
} // namespace

namespace {
std::mutex g_bootGateMutex;
std::condition_variable g_bootGateCv;

struct PrewarmedFgSlot {
    HmSignedGuestView cacheView;        // declared first -> destroyed second
    std::unique_ptr<HmDataPager> pager; // declared second -> destroyed first
    size_t warmedClusters = 0;
};

constexpr size_t kPrewarmPoolTarget = 2;
constexpr size_t kPrewarmBootPoolTarget = 5;
constexpr size_t kPrewarmMaxClusters = 1024;

std::mutex g_prewarmMutex;
std::condition_variable g_prewarmCv;
std::deque<PrewarmedFgSlot> g_prewarmPool;
std::atomic<bool> g_prewarmStarted {false};
std::atomic<bool> g_prewarmHomeReady {false};
std::atomic<uint64_t> g_prewarmDelayUntilMs {0};
std::atomic<bool> g_prewarmRefillThrottledLogged {false};

// Kirin 9010 / 16 GB devices can reach Home Screen with Unity and other host
// apps already using most of RAM. Keep the initial boot burst, but after Home
// Screen is ready stop refilling the foreground slot pool while the host has
// less than 3.5 GiB available. Already-prewarmed slots remain usable; the pool
// simply drains instead of continuously competing with the foreground app.
constexpr uint64_t kPrewarmRefillMinAvailKb = 3584ULL * 1024ULL;

uint64_t HostAvailableMemoryKbForPrewarm() {
#if defined(__linux__) || defined(__OHOS__)
    std::ifstream meminfo("/proc/meminfo");
    std::string line;
    while (std::getline(meminfo, line)) {
        if (line.rfind("MemAvailable:", 0) == 0) {
            return std::strtoull(line.c_str() + 13, nullptr, 10);
        }
    }
#endif
    // No usable signal: stay conservative and let the boot burst be one-shot.
    return 0;
}

bool PrewarmRefillAllowed() {
    if (!g_prewarmHomeReady.load(std::memory_order_acquire)) {
        return true;
    }
    const uint64_t availKb = HostAvailableMemoryKbForPrewarm();
    if (availKb < kPrewarmRefillMinAvailKb) {
        if (!g_prewarmRefillThrottledLogged.exchange(true, std::memory_order_acq_rel)) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "PrewarmRefillThrottled memAvailableKb=%{public}llu thresholdKb=%{public}llu",
                static_cast<unsigned long long>(availKb),
                static_cast<unsigned long long>(kPrewarmRefillMinAvailKb));
        }
        return false;
    }
    g_prewarmRefillThrottledLogged.store(false, std::memory_order_release);
    return true;
}

uint64_t PrewarmNowMs() {
    struct timespec ts {};
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return uint64_t(ts.tv_sec) * 1000ULL + uint64_t(ts.tv_nsec) / 1000000ULL;
}

bool TryPopPrewarmedFgSlot(PrewarmedFgSlot &out) {
    bool popped = false;
    {
        std::lock_guard<std::mutex> lock(g_prewarmMutex);
        if (!g_prewarmPool.empty()) {
            out = std::move(g_prewarmPool.front());
            g_prewarmPool.pop_front();
            popped = true;
        }
    }
    if (popped) {
        // During boot, replenish quickly (100 ms) so PosterBoard/WidgetRenderer/
        // MercuryPosterExtension all get hot slots; after Home Screen ready,
        // delay 1500 ms so replenishment never competes with an opening app.
        const uint64_t delayMs = g_prewarmHomeReady.load(std::memory_order_acquire) ? 4000ULL : 100ULL;
        g_prewarmDelayUntilMs.store(PrewarmNowMs() + delayMs, std::memory_order_release);
        g_prewarmCv.notify_one();
    }
    return popped;
}

void PrewarmSlotPoolLoop(std::string iosRoot, std::string hotClustersPath) {
    setpriority(PRIO_PROCESS, 0, 6);
#if defined(__linux__) || defined(__OHOS__)
    prctl(PR_SET_NAME, "hm_slot_prewarm", 0, 0, 0);
#endif
    bool loweredPriority = false;
    bool bootBurstDone = false;
    size_t savedCount = HmDataPager::RecordedHotClusterCount();

    for (;;) {
        if (!loweredPriority && g_prewarmHomeReady.load(std::memory_order_acquire)) {
            setpriority(PRIO_PROCESS, 0, 19);
            loweredPriority = true;
        }
        const size_t curRecorded = HmDataPager::RecordedHotClusterCount();
        if (!hotClustersPath.empty() && curRecorded >= 256 &&
            (savedCount == 0 || curRecorded >= savedCount + 128 ||
             (curRecorded == kPrewarmMaxClusters && savedCount < kPrewarmMaxClusters))) {
            if (HmDataPager::SaveHotClustersToDisk(hotClustersPath)) {
                savedCount = curRecorded;
            }
        }
        {
            std::unique_lock<std::mutex> lock(g_prewarmMutex);
            g_prewarmCv.wait(lock, [&]() {
                if (g_prewarmHomeReady.load(std::memory_order_acquire)) {
                    return g_prewarmPool.size() < kPrewarmPoolTarget;
                }
                // Build the initial boot burst (5 slots at t=0.0..0.5s), then
                // stay completely quiet until Home Screen ready so we never
                // contend on Linux mmap_lock while SpringBoard/backboardd boot.
                if (bootBurstDone) return false;
                return g_prewarmPool.size() < kPrewarmBootPoolTarget;
            });
        }
        const uint64_t delayUntil = g_prewarmDelayUntilMs.load(std::memory_order_acquire);
        const uint64_t nowMs = PrewarmNowMs();
        if (delayUntil > nowMs) {
            std::this_thread::sleep_for(std::chrono::milliseconds(delayUntil - nowMs));
        }
        if (g_prewarmHomeReady.load(std::memory_order_acquire) &&
            HmDataPager::IsInInteractionQuietWindow()) {
            std::this_thread::sleep_for(std::chrono::milliseconds(250));
            continue;
        }
        // Read /proc/meminfo outside g_prewarmMutex so a throttled refill never
        // delays TryPopPrewarmedFgSlot on the foreground launch path. Polling
        // also lets refills resume when a device recovers memory on its own.
        if (!PrewarmRefillAllowed()) {
            std::this_thread::sleep_for(std::chrono::milliseconds(1000));
            continue;
        }
        if (HmDataPager::RecordedHotClusterCount() < 64) {
            std::this_thread::sleep_for(std::chrono::milliseconds(250));
            continue;
        }
        if (HmDataPager::CachedSelfVmaCount() >= 50000) {
            std::this_thread::sleep_for(std::chrono::milliseconds(1000));
            continue;
        }
        PrewarmedFgSlot slot;
        bool ok = false;
        size_t warmedCount = 0;
        const uint64_t t0 = PrewarmNowMs();
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(HM_HAS_AOT_TARGET) && !defined(__ANDROID__)
        HmResolvedIosCache cacheSyms {};
        std::string cacheErr;
        if (hm_resolve_ios_cache(cacheSyms, cacheErr) && cacheSyms.base) {
            // Prewarmed slots are exclusively consumed by foreground .app/ launches
            // (and reclaimed on demand if Prepare() ever hits alias exhaustion), so
            // always permit foreground-reserved VA slots.
            const bool allowFgReserve = true;
            std::string mapErr = hm_map_signed_guest_view(
                cacheSyms.base, slot.cacheView, 0, {8ULL << 30, 1024, true, allowFgReserve});
            if (mapErr.empty()) {
                mapErr = hm_attach_ios_cache_ext_segments(slot.cacheView, cacheSyms);
            }
            if (mapErr.empty() && slot.cacheView.entry) {
                auto pager = hm_build_prewarmed_pager(
                    static_cast<uint8_t *>(slot.cacheView.entry),
                    iosRoot, true, kPrewarmMaxClusters, warmedCount);
                if (pager && pager->IsAttached()) {
                    slot.pager = std::move(pager);
                    slot.warmedClusters = warmedCount;
                    ok = true;
                }
            }
        }
#endif
        if (ok) {
            const uint64_t elapsedMs = PrewarmNowMs() - t0;
            size_t poolSz = 0;
            {
                std::lock_guard<std::mutex> lock(g_prewarmMutex);
                g_prewarmPool.push_back(std::move(slot));
                poolSz = g_prewarmPool.size();
            }
            if (!bootBurstDone && poolSz >= kPrewarmBootPoolTarget) {
                bootBurstDone = true;
            }
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "PrewarmFgSlot ready pool=%{public}zu/%{public}zu clusters=%{public}zu elapsedMs=%{public}llu recorded=%{public}zu",
                poolSz, kPrewarmPoolTarget, warmedCount,
                static_cast<unsigned long long>(elapsedMs),
                HmDataPager::RecordedHotClusterCount());
        } else {
            std::this_thread::sleep_for(std::chrono::milliseconds(1000));
        }
    }
}

void EnsurePrewarmThreadStarted(const std::string &iosRoot, const std::string &hotClustersPath = {}) {
    if (!iosRoot.empty() && !g_prewarmStarted.exchange(true, std::memory_order_acq_rel)) {
        std::thread(PrewarmSlotPoolLoop, iosRoot, hotClustersPath).detach();
    }
}

void NotifyBootHomeScreenReady() {
    g_bootGateCv.notify_all();
    g_prewarmHomeReady.store(true, std::memory_order_release);
    g_prewarmCv.notify_all();
}
} // namespace

extern "C" {
struct HmGpuTelemetry {
    uint32_t p50_us;
    uint32_t p95_us;
    uint32_t p99_us;
    uint32_t _pad;
    uint64_t total_draws;
    uint64_t total_passes;
    uint64_t total_glass_batches;
};
void hm_gpu_telemetry_snapshot(HmGpuTelemetry *out);
void hm_metal_objc_gpu_pid_stats_delta(char *buf, size_t cap);
void hm_metal_objc_gpu_hud_totals(
    uint64_t *outCommits, uint64_t *outPasses, uint64_t *outDraws, uint64_t *outWorkUs);
void hm_gpu_glass_clear_pid(uint32_t pid);
uint64_t hm_harmony_vsync_get_period_ns();
uint32_t hm_springboard_boot_flags(void);
}

static std::atomic<uint64_t> g_pendingTouchDownNs {0};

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

struct PendingTouchMove {
    bool pending = false;
    float x = 0.0f;
    float y = 0.0f;
    uint64_t ts = 0;
};
extern "C" void hm_iokit_hid_queue_state(uint32_t *out_head, uint32_t *out_tail);
std::mutex g_touchCoalesceMutex;
PendingTouchMove g_pendingMoves[5] {};
uint64_t g_lastMoveFlushNs = 0;

inline uint32_t HidQueueUnreadBytes(uint32_t head, uint32_t tail)
{
    constexpr uint32_t kQueueCap = 65536u - 12u - 28u;
    if (tail >= head) return tail - head;
    return (kQueueCap - head) + tail;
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
            const uint64_t emergencyRssThreshold =
                g_prewarmHomeReady.load(std::memory_order_acquire) ? 3800ULL : 4150ULL;
            if (rssMb > emergencyRssThreshold) {
                // Reclaim clean file-backed pages before killing live wallpaper/widget hosts.
                (void)HmDataPager::ReclaimRssEmergency(
                    g_prewarmHomeReady.load(std::memory_order_acquire) ? 2900ULL : 3300ULL);
                rssMb = HmDataPager::CurrentVmRssMb();
            }
            const uint64_t availMb = rssMb > emergencyRssThreshold ? HmDataPager::CurrentMemAvailMb() : UINT64_MAX;
            if (rssMb > emergencyRssThreshold) {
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
                }
                if (rssMb > emergencyRssThreshold) {
                    (void)HmDataPager::ReclaimRssEmergency(
                        g_prewarmHomeReady.load(std::memory_order_acquire) ? 2900ULL : 3300ULL);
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

extern "C" void hm_sim_set_display_render_scale(float scale_factor);
extern "C" float hm_sim_get_display_render_scale();

bool ParseJsonBoolField(const std::string &raw, const char *key, bool defaultVal)
{
    const std::string needle = std::string("\"") + key + "\"";
    const size_t pos = raw.find(needle);
    if (pos == std::string::npos) return defaultVal;
    const size_t colon = raw.find(':', pos + needle.size());
    if (colon == std::string::npos) return defaultVal;
    size_t valPos = colon + 1;
    while (valPos < raw.size() &&
           (raw[valPos] == ' ' || raw[valPos] == '\t' || raw[valPos] == '\n' || raw[valPos] == '\r')) {
        ++valPos;
    }
    if (raw.compare(valPos, 4, "true") == 0) return true;
    if (raw.compare(valPos, 5, "false") == 0) return false;
    return defaultVal;
}

float ParseJsonFloatField(const std::string &raw, const char *key, float defaultVal)
{
    const std::string needle = std::string("\"") + key + "\"";
    const size_t pos = raw.find(needle);
    if (pos == std::string::npos) return defaultVal;
    const size_t colon = raw.find(':', pos + needle.size());
    if (colon == std::string::npos) return defaultVal;
    size_t valPos = colon + 1;
    while (valPos < raw.size() &&
           (raw[valPos] == ' ' || raw[valPos] == '\t' || raw[valPos] == '\n' || raw[valPos] == '\r')) {
        ++valPos;
    }
    if (valPos >= raw.size()) return defaultVal;
    char *endPtr = nullptr;
    const float parsed = std::strtof(raw.c_str() + valPos, &endPtr);
    if (endPtr == raw.c_str() + valPos || !std::isfinite(parsed) || parsed <= 0.0f) {
        return defaultVal;
    }
    return parsed;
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

} // namespace

bool hm_ios_simulator_start(const HmIosSimulatorConfig &config, std::string &error)
{
    error.clear();
    if (config.iosRoot.empty()) {
        error = "simulator-ios-root-empty";
        return false;
    }
    HmIosSimulatorConfig cfg = config;
    while (cfg.iosRoot.size() > 1 && cfg.iosRoot.back() == '/') {
        cfg.iosRoot.pop_back();
    }
    auto &sim = Sim();
    {
        std::lock_guard<std::mutex> lock(sim.mutex);
        if (sim.running || sim.booting) {
            return true;
        }
        sim.config = cfg;
        sim.bootError.clear();
        sim.booting = true;
    }

    std::thread([cfg]() {
        // Reserve Darwin's fixed commpage addresses (0xfffffc000 / 0xfffff4000)
        // BEFORE V8 JSVM or CacheVaArena carves the 39-bit ARM64 VA space, so
        // pid=1 launchd never fails with darwin-commpage-address-unavailable.
        const std::string commpageErr = hm_prepare_commpage();
        if (!commpageErr.empty()) {
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosSim",
                "Early hm_prepare_commpage warning: %{public}s", commpageErr.c_str());
        }
        // Reserve HarmonyOS V8 JSVM's 4 GiB Oilpan CagedHeap before VPM carves
        // the 39-bit ARM64 VA space into 8 GiB guest slots.
        hm::probe::PrewarmJsvmHostRuntime();
        auto &sim = Sim();
        std::string bootErr;
        if (!UnpackPendingIosRootTar(cfg.hostFilesDir, cfg.iosRoot, bootErr, &sim)) {
            std::lock_guard<std::mutex> lock(sim.mutex);
            sim.bootError = bootErr;
            sim.booting = false;
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosSim",
                "Simulator unpack failed: %{public}s", bootErr.c_str());
            return;
        }

        SpawnJob launchdJob;
        std::string overlaySo;
        {
            std::lock_guard<std::mutex> lock(sim.mutex);
            if (sim.running) {
                sim.booting = false;
                return;
            }
            struct stat st {};
            if (stat(sim.config.iosRoot.c_str(), &st) != 0 || !S_ISDIR(st.st_mode)) {
                sim.bootError = "simulator-ios-root-not-found:" + sim.config.iosRoot;
                sim.booting = false;
                return;
            }
            EnsureCacheLinksInIosRoot(sim.config.iosRoot, sim.config.hostFilesDir);
            hm_vpm_hw_init();
            sim.targetByGuestPath.clear();
            if (!LoadSystemTargetManifestLocked(sim, bootErr)) {
                sim.bootError = bootErr;
                sim.booting = false;
                return;
            }
            const uint32_t earlyPanelW = sim.config.width ? sim.config.width : 1284;
            const uint32_t earlyPanelH = sim.config.height ? sim.config.height : 2778;
            const uint32_t earlyPanelPpi = sim.config.ppi ? sim.config.ppi : 458;
            const uint32_t earlyPanelHz = sim.config.refreshHz ? sim.config.refreshHz : 120;
            // Seed active panel geometry AND renderScale from features.json BEFORE
            // `hm_vpm_prune_uncompiled_launchd_jobs` runs `seed_simulator_boot_preferences`,
            // so `.mg_cache_mode_v1` reflects the actual scaled resolution and `@2x`/`@3x`
            // backing scale instead of defaulting to 1.0x @3x.
            hm_iokit_set_root_and_panel(
                sim.config.iosRoot.c_str(),
                sim.config.iosRoot.size(),
                earlyPanelW,
                earlyPanelH,
                earlyPanelPpi,
                earlyPanelHz);
            {
                float earlyRenderScale = 0.0f;
                std::ifstream featCfg(sim.config.iosRoot + "/System/Library/Caches/harmonios/features.json");
                if (featCfg.is_open()) {
                    std::string raw((std::istreambuf_iterator<char>(featCfg)), std::istreambuf_iterator<char>());
                    earlyRenderScale = ParseJsonFloatField(raw, "renderScale", 0.0f);
                }
                if ((earlyPanelW <= 512 && earlyPanelH <= 512) ||
                    (earlyPanelW == 1398 && earlyPanelH == 2034) ||
                    (earlyPanelW == 2853 && earlyPanelH == 2007)) {
                    earlyRenderScale = 1.0f;
                }
                hm_sim_set_display_render_scale(earlyRenderScale);
            }
            const uint32_t prunedJobs = hm_vpm_prune_uncompiled_launchd_jobs(sim.config.iosRoot.c_str());
            if (prunedJobs > 0) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Pruned %{public}u uncompiled LaunchDaemons from launchd.plist", prunedJobs);
            }
            DiscoverInstalledGuestAppsLocked(sim);
            if (!ResolveSpawnTargetLocked(sim, "/sbin/launchd",
                    launchdJob.guestExecutable, launchdJob.hostExecutable, launchdJob.targetSoname)) {
                sim.bootError = "simulator-launchd-binary-missing";
                sim.booting = false;
                return;
            }
            overlaySo = sim.overlaySoname;
            sim.bootError.clear();
            sim.running = true;
            sim.booting = false;
        }

        const std::string shmDir = (cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir) + "/sim-shm";
        EnsureDirRecursive(shmDir);
        hm_set_shared_fd_dir(shmDir.c_str());

        const std::string probeDir = cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir;
        HmDataPager::SetBackingDir(shmDir + "/pager_tmp");
        const std::string hotClustersPath = probeDir + "/hot_clusters.bin";
        HmDataPager::LoadHotClustersFromDisk(hotClustersPath);
        EnsurePrewarmThreadStarted(cfg.iosRoot, hotClustersPath);
        HmDataPager::LoadExperimentConfig(probeDir + "/pager_exp.cfg");
        // Clear any stale SpringBoard StatusBarOverrides.archive persisted by older
        // builds that injected a static domain-14 time override, so iOS's native
        // status bar clock updates live every minute.
        {
            const std::string staleSbOverride =
                cfg.iosRoot + "/private/var/mobile/Library/SpringBoard/StatusBarOverrides.archive";
            if (unlink(staleSbOverride.c_str()) == 0) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Removed stale StatusBarOverrides.archive for live native clock");
            }
        }
        HmDataPager::StartReclaimThread();
        const std::string probeTrigger = probeDir + "/run_mem_probe";
        if (access(probeTrigger.c_str(), F_OK) == 0) {
            std::string mode;
            {
                std::ifstream pf(probeTrigger);
                if (pf.is_open()) {
                    std::getline(pf, mode);
                }
            }
            unlink(probeTrigger.c_str());
            size_t probeMb = 64;
            if (auto pos = mode.find("mb="); pos != std::string::npos) {
                const unsigned long parsed = std::strtoul(mode.c_str() + pos + 3, nullptr, 10);
                if (parsed >= 16 && parsed <= 128) probeMb = parsed;
            }
            const bool probeOnly = (mode.find("only") != std::string::npos);
            const std::string reportPath = probeDir + "/mem_probe_report.txt";
            std::thread([shmDir, reportPath, probeMb]() {
                hm::RunNativeMemoryProbe(shmDir, reportPath, probeMb);
            }).detach();
            if (probeOnly) {
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                    "Native Memory Probe triggered (probe-only mode, %{public}zuMB); skipping launchd boot",
                    probeMb);
                return;
            }
        }

        const std::string vkCacheDir = (cfg.hostFilesDir.empty() ? cfg.iosRoot : cfg.hostFilesDir) + "/vk_cache";
        EnsureDirRecursive(vkCacheDir);
        hm_vulkan_set_cache_dir(vkCacheDir.c_str());

        const std::string overlayPath = ResolveOverlayLibraryPath(overlaySo);
        if (!overlayPath.empty()) {
            hm_set_shared_cache_overlay_library(overlayPath.c_str());
        }

        const uint32_t panelW = cfg.width ? cfg.width : 1284;
        const uint32_t panelH = cfg.height ? cfg.height : 2778;
        const uint32_t panelPpi = cfg.ppi ? cfg.ppi : 458;
        const uint32_t panelHz = cfg.refreshHz ? cfg.refreshHz : 120;

        hm_vpm_reset_for_boot();
        hm_iokit_set_root_and_panel(
            cfg.iosRoot.c_str(),
            cfg.iosRoot.size(),
            panelW,
            panelH,
            panelPpi,
            panelHz);
        hm_iokit_set_gpu_present_callback(&OnSimulatorPresentSurfaceGpu);
        hm_iokit_set_present_callback(&OnSimulatorPresentSurface);
        hm_harmony_vsync_start(panelHz, nullptr, nullptr);
        hm_vpm_set_c_full_spawner(&OnVpmFullSpawn);
        hm_vpm_set_c_kill_handler(&OnVpmKillProcess);

        launchdJob.pid = 1;
        launchdJob.ppid = 0;
        launchdJob.uid = 0;
        launchdJob.gid = 0;
        launchdJob.argv = {"/sbin/launchd"};
        const uint32_t heartbeatHz = sim.config.refreshHz ? sim.config.refreshHz : 120u;
        bool sileoBootEnabled = false;
        {
            std::ifstream jbCfg(cfg.iosRoot + "/System/Library/Caches/harmonios/jailbreak.json");
            if (jbCfg.is_open()) {
                std::string raw((std::istreambuf_iterator<char>(jbCfg)), std::istreambuf_iterator<char>());
                sileoBootEnabled = ParseJsonBoolField(raw, "sileoEnabled", false);
            }
        }
        bool wallpaperEnabled = false;
        bool widgetsEnabled = false;
        // Older profiles omit renderScale. Zero restores the runtime default
        // for this machine (native 1.0x for Duo / Watch, exact @2x 2/3 for
        // >=1080px phones), even after a previous override.
        float renderScale = 0.0f;
        {
            std::ifstream featCfg(cfg.iosRoot + "/System/Library/Caches/harmonios/features.json");
            if (featCfg.is_open()) {
                std::string raw((std::istreambuf_iterator<char>(featCfg)), std::istreambuf_iterator<char>());
                wallpaperEnabled = ParseJsonBoolField(raw, "wallpaperEnabled", false);
                widgetsEnabled = ParseJsonBoolField(raw, "widgetsEnabled", false);
                renderScale = ParseJsonFloatField(raw, "renderScale", 0.0f);
            }
        }
        if ((panelW <= 512 && panelH <= 512) ||
            (panelW == 1398 && panelH == 2034) ||
            (panelW == 2853 && panelH == 2007)) {
            renderScale = 1.0f;
        }
        hm_sim_set_display_render_scale(renderScale);
        renderScale = hm_sim_get_display_render_scale();
        sim.wallpaperEnabled = wallpaperEnabled;
        sim.widgetsEnabled = widgetsEnabled;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "SimFeatures: wallpaper=%{public}d widgets=%{public}d renderScale=%{public}.2f",
            wallpaperEnabled ? 1 : 0, widgetsEnabled ? 1 : 0, renderScale);
        launchdJob.envp = {
            sileoBootEnabled
                ? "PATH=/var/jb/usr/bin:/var/jb/bin:/var/jb/usr/sbin:/var/jb/sbin:/usr/sbin:/sbin:/usr/bin:/bin"
                : "PATH=/usr/sbin:/sbin:/usr/bin:/bin",
            "HOME=/var/root",
            "USER=root",
            "LOGNAME=root",
            "CA_HEARTBEAT_RATE=" + std::to_string(heartbeatHz),
        };
        if (sileoBootEnabled) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                "Jailbreak rootless PATH enabled for /sbin/launchd (/var/jb)");
        }
        hm_vpm_register_process(1, 0, 0, 0, "/sbin/launchd");
        sim.totalSpawns.store(1, std::memory_order_relaxed);
        // Pre-initialize shared Vulkan device & internal shaders in parallel
        // with early launchd helpers so SpringBoard doesn't pay ~360 ms on its
        // main thread.
        std::thread([]() {
#if defined(__linux__) || defined(__OHOS__)
            prctl(PR_SET_NAME, "hm:vk_prewarm", 0, 0, 0);
#endif
            if (auto device = hm_metal_objc_device_create()) {
                hm_metal_objc_device_release(device);
            }
        }).detach();
        std::thread(RunVirtualProcessThread, std::move(launchdJob)).detach();
        std::thread([]() {
            (void)setpriority(PRIO_PROCESS, 0, 19);
#if defined(__linux__) || defined(__OHOS__)
            prctl(PR_SET_NAME, "hm:simmon", 0, 0, 0);
#endif
            hm::probe::InstallSampleSignalHandler();
            for (int round = 1;; ++round) {
                std::this_thread::sleep_for(std::chrono::seconds(8));
                auto &s = Sim();
                size_t liveCount = 0;
                {
                    std::lock_guard<std::mutex> lock(s.mutex);
                    if (!s.running) return;
                    liveCount = s.liveProcs.size();
                }
                // Never hold Sim().mutex while reading /proc/self/smaps_rollup or /proc/self/maps!
                if ((round <= 20 || (round % 4) == 0) && !HmDataPager::IsInInteractionQuietWindow()) {
                    HmDataPager::LogGlobalMemStats(round, liveCount);
                    char stats[320] {};
                    if (hm_metal_pipeline_report(stats, sizeof(stats))) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                            "SimPipeline %{public}s", stats);
                    }
                }

                // Generic VPM Lifecycle Manager sweep:
                // 1) Deduplicate redundant .appex instances & excess WebContent (>2)
                // 2) Reclaim WebKit extensions belonging to backgrounded/exited apps
                // 3) Under RSS/VMA/slot pressure, proactively reclaim idle extensions / bg apps
                {
                    uint64_t fileMb = 0;
                    const uint64_t rssMb = HmDataPager::CurrentVmRssMb(&fileMb);
                    const size_t vmas = HmDataPager::CachedSelfVmaCount(rssMb < 3400);
                    uint64_t availMb =
                        (rssMb >= 3400 || hm::vpm::FileDominatedRss(rssMb, fileMb, vmas))
                        ? HmDataPager::CurrentMemAvailMb() : 0;
                    uint64_t nowNs = 0;
                    hm_guest_clock(nullptr, 0, &nowNs);
                    constexpr uint64_t kGraceNs = 15ULL * 1000000000ULL;
                    constexpr uint64_t kPosterWidgetDupGraceNs = 90ULL * 1000000000ULL;
                    constexpr uint64_t kBgWebKitGraceNs = 12ULL * 1000000000ULL;
                    constexpr uint64_t kOrphanWebKitGraceNs = 5ULL * 1000000000ULL;
                    auto isPosterOrWidgetAppex = [](const std::string &exe) {
                        return exe.find("Poster.appex") != std::string::npos ||
                               exe.find("PosterExtension.appex") != std::string::npos ||
                               exe.find("PosterProvider.appex") != std::string::npos ||
                               exe.find("MercuryPoster") != std::string::npos ||
                               exe.find("CollectionsPoster") != std::string::npos ||
                               exe.find("Widget.appex") != std::string::npos ||
                               exe.find("WidgetExtension.appex") != std::string::npos;
                    };

                    struct Victim {
                        uint32_t pid;
                        const char *reason;
                        std::string exe;
                    };
                    std::vector<Victim> victims;
                    auto alreadyPicked = [&](uint32_t p) {
                        for (const auto &v : victims) if (v.pid == p) return true;
                        return false;
                    };
                    {
                        std::lock_guard<std::mutex> lock(s.mutex);
                        if (!s.running) return;
                        const uint32_t fgPid = s.foregroundAppPid;

                        // Pass A: Duplicate non-WebKit .appex deduplication & excess WebContent (>2).
                        std::unordered_map<std::string, std::vector<std::pair<uint64_t, uint32_t>>> appexByExe;
                        std::vector<std::pair<uint64_t, uint32_t>> webContents;
                        for (const auto &[pid, rec] : s.liveProcs) {
                            if (pid <= 25) continue;
                            if (rec.executable.find("com.apple.WebKit.WebContent") != std::string::npos) {
                                webContents.emplace_back(rec.startedNs, pid);
                            } else if (rec.executable.find(".appex/") != std::string::npos &&
                                       rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                appexByExe[rec.executable].emplace_back(rec.startedNs, pid);
                            }
                        }
                        for (auto &[exe, list] : appexByExe) {
                            // PosterBoard runs up to 2 concurrent MercuryPoster/CollectionsPoster
                            // instances during snapshotting; capping at 2 avoids host LMKD OOM.
                            const bool posterOrWidget = isPosterOrWidgetAppex(exe);
                            const size_t keepCount = posterOrWidget ? 2 : 1;
                            const uint64_t dupGraceNs = posterOrWidget ? kPosterWidgetDupGraceNs : kGraceNs;
                            if (list.size() <= keepCount) continue;
                            std::sort(list.begin(), list.end());
                            for (size_t i = 0; i + keepCount < list.size() && victims.size() < 4; ++i) {
                                const uint64_t age = nowNs > list[i].first ? (nowNs - list[i].first) : 0;
                                if (age >= dupGraceNs && !alreadyPicked(list[i].second)) {
                                    victims.push_back({list[i].second, "dup-appex", exe});
                                }
                            }
                        }
                        if (webContents.size() > 2) {
                            std::sort(webContents.begin(), webContents.end());
                            for (size_t i = 0; i + 2 < webContents.size() && victims.size() < 4; ++i) {
                                const uint64_t age = nowNs > webContents[i].first ? (nowNs - webContents[i].first) : 0;
                                if (age >= kGraceNs && !alreadyPicked(webContents[i].second)) {
                                    auto it = s.liveProcs.find(webContents[i].second);
                                    if (it != s.liveProcs.end()) {
                                        victims.push_back({webContents[i].second, "excess-webcontent", it->second.executable});
                                    }
                                }
                            }
                        }

                        // Pass B: Reclaim WebKit extensions owned by exited or backgrounded apps.
                        for (const auto &[pid, rec] : s.liveProcs) {
                            if (victims.size() >= 4) break;
                            if (pid <= 25 || alreadyPicked(pid)) continue;
                            if (rec.executable.find("com.apple.WebKit.") == std::string::npos) continue;
                            if (rec.ownerAppPid == 0) continue;
                            const bool ownerAlive = s.liveProcs.find(rec.ownerAppPid) != s.liveProcs.end();
                            const uint64_t age = nowNs > rec.startedNs ? (nowNs - rec.startedNs) : 0;
                            if (!ownerAlive && age >= kOrphanWebKitGraceNs) {
                                victims.push_back({pid, "orphan-webkit", rec.executable});
                            } else if (rec.ownerAppPid != fgPid && rec.backgroundedNs != 0 &&
                                       nowNs > rec.backgroundedNs &&
                                       (nowNs - rec.backgroundedNs) >= kBgWebKitGraceNs) {
                                victims.push_back({pid, "bg-app-webkit", rec.executable});
                            }
                        }

                        // Pass C: Proactive pressure reclaim (RSS >= 3400MB, VMAs >= 46000, or legacy VA slots >= 52).
                        // When Shared-TEXT AOT private data slots are active, the 60-slot 39-bit VA
                        // ceiling no longer applies and eviction is driven strictly by RSS/VMA pressure.
                        const auto vaCap = hm_query_va_slot_capacity();
                        const bool legacySlotPressure = !vaCap.sharedTextActive && s.liveProcs.size() >= 52;
                        const bool underPressure = (rssMb >= 3400 || vmas >= 46000 || legacySlotPressure);
                        if (underPressure && availMb == 0) {
                            availMb = HmDataPager::CurrentMemAvailMb();
                        }
                        const bool deferApps = hm::vpm::CanDeferAppReclaim(vaCap, legacySlotPressure, availMb);
                        if (underPressure && victims.size() < 2) {
                            std::vector<std::tuple<int, uint64_t, uint32_t, const char *, std::string>> cands;
                            for (const auto &[pid, rec] : s.liveProcs) {
                                if (pid <= 25 || pid == fgPid || alreadyPicked(pid)) continue;
                                const uint64_t age = nowNs > rec.startedNs ? (nowNs - rec.startedNs) : 0;
                                if (age < kGraceNs) continue;
                                if (rec.executable.find("AssistiveTouch") != std::string::npos) continue;
                                if (rec.executable.find("ClockFace.app/ClockFace") != std::string::npos) continue;
                                if (rec.executable.find("Carousel.app/Carousel") != std::string::npos || IsTvLauncher(rec.executable)) continue;
                                if (rec.executable.find(".appex/") != std::string::npos &&
                                    rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                    const bool isActivePosterOrWidget =
                                        rec.executable.find("MercuryPoster") != std::string::npos ||
                                        rec.executable.find("Widget.appex") != std::string::npos ||
                                        rec.executable.find("WidgetExtension.appex") != std::string::npos ||
                                        rec.executable.find("CalendarWidget.framework/PlugIns/IntentsExtension.appex") != std::string::npos ||
                                        rec.executable.find("WeatherIntents.appex") != std::string::npos;
                                    if (isActivePosterOrWidget && vmas < 50000 && availMb >= 768) {
                                        continue;
                                    }
                                    cands.emplace_back(0, rec.startedNs, pid, "pressure-appex", rec.executable);
                                } else if (rec.backgroundedNs != 0 &&
                                           (legacySlotPressure ||
                                            vmas >= 56000 ||
                                            (availMb > 0 && availMb < 512 && rssMb >= hm::vpm::kBackgroundRssMb)) &&
                                           rec.executable.find("com.apple.WebKit.") == std::string::npos) {
                                    // Defer normal app lifecycle scheduling to native iOS
                                    // (runningboardd / Jetsam) + HmDataPager; only reclaim
                                    // background apps here under genuine host emergency.
                                    if (deferApps && rec.executable.find(".app/") != std::string::npos) {
                                        continue;
                                    }
                                    cands.emplace_back(1, rec.backgroundedNs, pid, "pressure-bg-app", rec.executable);
                                } else if ((rssMb >= 3700 || vmas >= 50000) &&
                                           (rec.executable.find("Spotlight") != std::string::npos ||
                                            rec.executable.find("ClockAngel") != std::string::npos)) {
                                    // Never evict PosterBoard or WidgetRenderer_Default: they are
                                    // persistent Home/Lock Screen system hosts and killing them
                                    // aborts wallpaper snapshotting and leaves widgets blank.
                                    cands.emplace_back(2, rec.startedNs, pid, "pressure-cold-ui", rec.executable);
                                }
                            }
                            std::sort(cands.begin(), cands.end());
                            for (size_t i = 0; i < cands.size() && victims.size() < 2; ++i) {
                                victims.push_back({std::get<2>(cands[i]), std::get<3>(cands[i]), std::get<4>(cands[i])});
                            }
                        }
                        s.lifecycleEvictions += victims.size();
                    }

                    for (const auto &v : victims) {
                        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                            "VPM Lifecycle[r=%{public}d]: evicting pid=%{public}u reason=%{public}s exe=%{public}s (rss=%{public}lluMB vmas=%{public}zu procs=%{public}zu)",
                            round, v.pid, v.reason, v.exe.c_str(),
                            static_cast<unsigned long long>(rssMb), vmas, liveCount);
                        OnVpmKillProcess(v.pid, 9);
                    }
                }
                if (round > 20 && (round % 4) != 0) continue;
                std::lock_guard<std::mutex> lock(s.mutex);
                if (!s.running) return;
                for (const auto &[pid, rec] : s.liveProcs) {
                    const bool interesting =
                        (round > 20)
                            ? (rec.executable.find("SpringBoard") != std::string::npos ||
                               (rec.executable.find("Carousel") != std::string::npos || IsTvLauncher(rec.executable)) ||
                               rec.executable.find("backboardd") != std::string::npos ||
                               pid == s.foregroundAppPid)
                            : (rec.executable.find("/launchd") != std::string::npos ||
                               rec.executable.find("backboardd") != std::string::npos ||
                               rec.executable.find("SpringBoard") != std::string::npos ||
                               (rec.executable.find("Carousel") != std::string::npos || IsTvLauncher(rec.executable)) ||
                               rec.executable.find("PosterBoard") != std::string::npos ||
                               rec.executable.find("/dasd") != std::string::npos ||
                               rec.executable.find("/configd") != std::string::npos ||
                               rec.executable.find("/securityd") != std::string::npos ||
                               rec.executable.find("/assistantd") != std::string::npos ||
                               rec.executable.find("audiomxd") != std::string::npos ||
                               rec.executable.find("powerd") != std::string::npos ||
                               rec.executable.find("chronod") != std::string::npos ||
                               rec.executable.find("iconservicesagent") != std::string::npos ||
                               rec.executable.find("runningboardd") != std::string::npos ||
                               rec.executable.find("InputUI") != std::string::npos ||
                               rec.executable.find("Spotlight") != std::string::npos ||
                               rec.executable.find("/Applications/") != std::string::npos ||
                               rec.executable.find("com.apple.WebKit.") != std::string::npos ||
                               rec.executable.find("MobileGestaltHelper") != std::string::npos ||
                               rec.executable.find("/wifid") != std::string::npos ||
                               rec.executable.find("/bluetoothd") != std::string::npos ||
                               rec.executable.find("/lsd") != std::string::npos);
                    if (!interesting) continue;
                    auto oit = s.activeOwnersByPid.find(pid);
                    if (oit == s.activeOwnersByPid.end() || !oit->second) continue;
                    auto &sess = oit->second->session;
                    const uint64_t base = sess.g_guestBegin;
                    const int64_t sys = sess.activeRootSyscall.load(std::memory_order_acquire);
                    const uint64_t pc = sess.activeRootPc.load(std::memory_order_relaxed);
                    const uint64_t lr = sess.activeRootLr.load(std::memory_order_relaxed);
                    const uint64_t fp0 = sess.activeRootFp.load(std::memory_order_relaxed);
                    const uint64_t a0 = sess.activeRootArg0.load(std::memory_order_relaxed);
                    const uint64_t a1 = sess.activeRootArg1.load(std::memory_order_relaxed);
                    auto fmtOff = [base](uint64_t addr) -> std::string {
                        char buf[40];
                        if (base && addr >= base && addr - base < (1ULL << 34)) {
                            std::snprintf(buf, sizeof(buf), "c+0x%llx", (unsigned long long)(addr - base));
                        } else {
                            std::snprintf(buf, sizeof(buf), "0x%llx", (unsigned long long)addr);
                        }
                        return buf;
                    };
                    auto walkBt = [&](uint64_t fp) -> std::string {
                        std::string out;
                        const auto *guest = sess.g_activeGuest;
                        for (int f = 0; f < 10 && guest && fp && (fp & 15ULL) == 0; ++f) {
                            uint64_t recFp[2] {};
                            if (hm_guest_copy_in(guest, fp, reinterpret_cast<uint8_t *>(recFp), sizeof(recFp)) != 0) break;
                            const uint64_t ret = recFp[1] & 0x0000ffffffffffffULL;
                            const uint64_t nextFp = recFp[0] & 0x0000ffffffffffffULL;
                            if (!ret) break;
                            if (!out.empty()) out += " <- ";
                            out += fmtOff(ret);
                            if (nextFp <= fp || nextFp - fp > (1ULL << 20)) break;
                            fp = nextFp;
                        }
                        return out;
                    };
                    const std::string bt = walkBt(fp0);
                    const uint64_t gateTid = sess.guestGateOwnerTid.load(std::memory_order_acquire);
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                        "SimRootState#%{public}d pid=%{public}u exe=%{public}s sys=%{public}lld pc=%{public}s lr=%{public}s a0=0x%{public}llx a1=0x%{public}llx gateTid=%{public}llu bt=[%{public}s]",
                        round, pid, rec.executable.c_str(), (long long)sys,
                        fmtOff(pc).c_str(), fmtOff(lr).c_str(),
                        (unsigned long long)a0, (unsigned long long)a1,
                        (unsigned long long)gateTid, bt.c_str());
                    if (rec.executable.find("SpringBoard") != std::string::npos && round >= 6 && sys == 0) {
                        const uint64_t rtid = sess.rootTid.load(std::memory_order_acquire);
                        if (rtid > 0) {
                            (void)syscall(SYS_tgkill, getpid(), static_cast<pid_t>(rtid), SIGUSR2);
                        }
                    }
                    if ((round >= 1 && (rec.executable.find("/launchd") != std::string::npos ||
                                        rec.executable.find("SpringBoard") != std::string::npos)) ||
                        (round >= 2 && (rec.executable.find("backboardd") != std::string::npos ||
                                        rec.executable.find("chronod") != std::string::npos ||
                                        rec.executable.find("MobileGestaltHelper") != std::string::npos ||
                                        rec.executable.find("iconservicesagent") != std::string::npos ||
                                        rec.executable.find("/dasd") != std::string::npos ||
                                        rec.executable.find("/lsd") != std::string::npos ||
                                        rec.executable.find("/installd") != std::string::npos ||
                                        rec.executable.find("/containermanagerd") != std::string::npos ||
                                        rec.executable.find("/configd") != std::string::npos ||
                                        rec.executable.find("/securityd") != std::string::npos ||
                                        rec.executable.find("/assistantd") != std::string::npos ||
                                        rec.executable.find("/wifid") != std::string::npos ||
                                        rec.executable.find("/bluetoothd") != std::string::npos ||
                                        rec.executable.find("InputUI") != std::string::npos ||
                                        rec.executable.find("Spotlight") != std::string::npos ||
                                        rec.executable.find("PosterBoard") != std::string::npos ||
                                        rec.executable.find("com.apple.WebKit.") != std::string::npos ||
                                        (rec.executable.find(".app/") != std::string::npos &&
                                         rec.executable.find(".appex/") == std::string::npos)))) {
                        for (uint32_t wi = 0; wi < std::size(sess.activeWorkers); ++wi) {
                            const int64_t wsys = sess.activeWorkers[wi].syscall.load(std::memory_order_acquire);
                            const uint64_t wwl = sess.activeWorkers[wi].workloop.load(std::memory_order_acquire);
                            if (!wsys && !wwl) continue;
                            const uint64_t wpc = sess.activeWorkers[wi].pc.load(std::memory_order_relaxed);
                            const uint64_t wlr = sess.activeWorkers[wi].lr.load(std::memory_order_relaxed);
                            const uint64_t wfp = sess.activeWorkers[wi].fp.load(std::memory_order_relaxed);
                            const std::string wbt = walkBt(wfp);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                                "SimWorkerState#%{public}d pid=%{public}u w=%{public}u wl=0x%{public}llx sys=%{public}lld pc=%{public}s lr=%{public}s bt=[%{public}s]",
                                round, pid, wi, (unsigned long long)wwl, (long long)wsys,
                                fmtOff(wpc).c_str(), fmtOff(wlr).c_str(), wbt.c_str());
                        }
                        for (uint32_t di = 0; di < 16; ++di) {
                            const int64_t dsys = sess.activeDynamic[di].syscall.load(std::memory_order_acquire);
                            if (!dsys) continue;
                            const uint64_t dport = sess.activeDynamic[di].workloop.load(std::memory_order_relaxed);
                            const uint64_t dpc = sess.activeDynamic[di].pc.load(std::memory_order_relaxed);
                            const uint64_t dlr = sess.activeDynamic[di].lr.load(std::memory_order_relaxed);
                            const uint64_t dfp = sess.activeDynamic[di].fp.load(std::memory_order_relaxed);
                            const std::string dbt = walkBt(dfp);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                                "SimDynState#%{public}d pid=%{public}u d=%{public}u a5hi=0x%{public}llx sys=%{public}lld pc=%{public}s lr=%{public}s bt=[%{public}s]",
                                round, pid, di, (unsigned long long)dport, (long long)dsys,
                                fmtOff(dpc).c_str(), fmtOff(dlr).c_str(), dbt.c_str());
                        }
                    }
                }
            }
        }).detach();

        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Started full iOS 27 simulator root=%{public}s panel=%{public}ux%{public}u@%{public}uHz/%{public}uppi overlay=%{public}s",
            cfg.iosRoot.c_str(), panelW, panelH, panelHz, panelPpi, overlayPath.c_str());
    }).detach();

    return true;
}

void hm_ios_simulator_stop()
{
    auto &sim = Sim();
    std::lock_guard<std::mutex> lock(sim.mutex);
    if (!sim.running) return;
    // Keep launchd + SpringBoard resident across surface detaches so switching back
    // to Simulator Mode resumes the live iOS desktop instantaneously.
}

void hm_ios_simulator_touch(uint32_t finger, uint32_t phase, float normX, float normY, uint64_t timeNs)
{
    uint64_t nowNs = 0;
    hm_guest_clock(nullptr, 0, &nowNs);
    uint64_t ts = nowNs;
    // Use the real HarmonyOS hardware touch timestamp (`TouchEvent.timestamp`,
    // CLOCK_MONOTONIC ns) when it is within 5s of `hm_guest_clock` so iOS
    // velocity estimation and scroll prediction stay jitter-free.
    if (timeNs != 0) {
        const uint64_t diff = timeNs > nowNs ? (timeNs - nowNs) : (nowNs - timeNs);
        if (diff < 5000000000ULL) {
            ts = timeNs;
        }
    }
    HmDataPager::NotifyUserInteraction(2500);
    if (phase == 0) {
        g_pendingTouchDownNs.store(nowNs, std::memory_order_release);
    }
    const float clampedX = std::max(0.0f, std::min(1.0f, normX));
    const float clampedY = std::max(0.0f, std::min(1.0f, normY));
    if (finger >= 5) {
        hm_iokit_hid_touch(finger, phase, clampedX, clampedY, ts);
        return;
    }
    if (phase == 0) {
        {
            std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
            g_pendingMoves[finger].pending = false;
            g_lastMoveFlushNs = 0;
        }
        hm_iokit_hid_touch(finger, 0, clampedX, clampedY, ts);
        return;
    }
    if (phase == 1) {
        PendingTouchMove batch[5] {};
        bool doFlush = false;
        uint32_t qh = 0, qt = 0;
        hm_iokit_hid_queue_state(&qh, &qt);
        const uint32_t unreadBytes = HidQueueUnreadBytes(qh, qt);
        {
            std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
            g_pendingMoves[finger] = PendingTouchMove {true, clampedX, clampedY, ts};
            const uint64_t vsyncNs = hm_harmony_vsync_get_period_ns();
            const uint64_t minGapNs = ((vsyncNs ? vsyncNs : 8333333ULL) * 75ULL) / 100ULL;
            const uint64_t elapsedNs = (g_lastMoveFlushNs == 0 || nowNs <= g_lastMoveFlushNs)
                ? minGapNs
                : (nowNs - g_lastMoveFlushNs);
            // Coalesce high-frequency host touch samples to display VSync cadence
            // (~120Hz) AND backpressure on backboardd's IOSharedDataQueue (at most
            // 1 unread event already in flight) so a slow render frame can never
            // build up a multi-second backlog of stale MOVE coordinates.
            if (elapsedNs >= minGapNs && unreadBytes <= 380u) {
                for (uint32_t f = 0; f < 5; ++f) {
                    if (g_pendingMoves[f].pending) {
                        batch[f] = g_pendingMoves[f];
                        g_pendingMoves[f].pending = false;
                        doFlush = true;
                    }
                }
                if (doFlush) {
                    g_lastMoveFlushNs = nowNs;
                }
            }
        }
        if (doFlush) {
            for (uint32_t f = 0; f < 5; ++f) {
                if (batch[f].pending) {
                    hm_iokit_hid_touch(f, 1, batch[f].x, batch[f].y, batch[f].ts);
                }
            }
        }
        return;
    }
    // phase == 2 (UP) or 3 (CANCEL): flush the latest coalesced MOVE first so
    // UIScrollView / UIPanGestureRecognizer sees the exact pre-lift velocity,
    // then deliver UP/CANCEL immediately with zero backlog.
    PendingTouchMove finalMove {};
    {
        std::lock_guard<std::mutex> lock(g_touchCoalesceMutex);
        finalMove = g_pendingMoves[finger];
        g_pendingMoves[finger].pending = false;
        g_lastMoveFlushNs = 0;
    }
    if (finalMove.pending &&
        (std::fabs(finalMove.x - clampedX) > 1e-4f ||
         std::fabs(finalMove.y - clampedY) > 1e-4f ||
         finalMove.ts < ts)) {
        hm_iokit_hid_touch(finger, 1, finalMove.x, finalMove.y, finalMove.ts);
    }
    hm_iokit_hid_touch(finger, phase, clampedX, clampedY, ts);
}

extern "C" void hm_ios_simulator_touch_c(uint32_t finger, uint32_t phase, float normX, float normY, uint64_t timeNs)
{
    hm_ios_simulator_touch(finger, phase, normX, normY, timeNs);
}

void hm_ios_simulator_button(uint32_t usagePage, uint32_t usage, bool down, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                 "SimHidButton page=0x%{public}x usage=0x%{public}x down=%{public}d",
                 usagePage, usage, down ? 1 : 0);
    hm_iokit_hid_button(usagePage, usage, down, ts);
}

void hm_ios_simulator_scroll(float dx, float dy, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    hm_iokit_hid_scroll(dx, dy, ts);
}

void hm_ios_simulator_orientation(uint32_t orientation, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    uint32_t qh = 0, qt = 0, qp = 0;
    int32_t status = hm_iokit_hid_orientation(orientation, ts, &qh, &qt, &qp);
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
                 "SimHidOrientation orient=%{public}u ts=%{public}llu status=%{public}d head=%{public}u tail=%{public}u pid=%{public}u",
                 orientation, static_cast<unsigned long long>(ts), status, qh, qt, qp);
}

void hm_ios_simulator_motion(double ax, double ay, double az, double gx, double gy, double gz, uint64_t timeNs)
{
    uint64_t ts = timeNs;
    if (ts == 0) {
        hm_guest_clock(nullptr, 0, &ts);
    }
    hm_iokit_hid_motion(ax, ay, az, gx, gy, gz, ts);
}

void hm_ios_simulator_set_battery(uint32_t percent, bool charging, bool external)
{
    hm_iokit_set_battery(percent, charging, external);
}

bool hm_ios_simulator_attach_app_window(uint32_t pid, uint64_t sessionHandle, const std::string &bundleId)
{
    if (pid == 0 || sessionHandle == 0) return false;
    return hm_vpm_attach_app_window(
        pid, sessionHandle, 0, bundleId.c_str(), &OnProjectedAppPresentSurface);
}

bool hm_ios_simulator_detach_app_window(uint32_t pid)
{
    return hm_vpm_detach_app_window(pid);
}

void hm_ios_simulator_set_active_projected_window(uint64_t sessionHandle)
{
    const uint64_t prev = g_activeProjectedWindowHandle.exchange(sessionHandle, std::memory_order_acq_rel);
    if (prev != sessionHandle) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Active projected window handle %{public}llu -> %{public}llu",
            static_cast<unsigned long long>(prev),
            static_cast<unsigned long long>(sessionHandle));
    }
}

void hm_ios_simulator_clear_active_projected_window(uint64_t sessionHandle)
{
    if (sessionHandle == 0) return;
    uint64_t expected = sessionHandle;
    if (g_activeProjectedWindowHandle.compare_exchange_strong(
            expected, 0, std::memory_order_acq_rel, std::memory_order_acquire)) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
            "Cleared active projected window handle=%{public}llu",
            static_cast<unsigned long long>(sessionHandle));
    }
}

bool hm_ios_simulator_open_app(const std::string &bundleId)
{
    if (bundleId.empty()) return false;
    {
        std::lock_guard<std::mutex> lock(g_pendingOpenAppMutex);
        g_pendingOpenAppBundleId = bundleId;
    }
    const uint64_t seq = g_pendingOpenAppSeq.fetch_add(1, std::memory_order_acq_rel) + 1;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosSim",
        "Queued VPM open_app bundleId=%{public}s seq=%{public}llu",
        bundleId.c_str(), static_cast<unsigned long long>(seq));
    return true;
}

extern "C" bool hm_ios_simulator_open_app_c(const char *bundleId)
{
    if (!bundleId || bundleId[0] == '\0') return false;
    return hm_ios_simulator_open_app(std::string(bundleId));
}

bool hm_ios_simulator_has_pending_open_app()
{
    return g_pendingOpenAppSeq.load(std::memory_order_acquire) !=
        g_handledOpenAppSeq.load(std::memory_order_acquire);
}

bool hm_ios_simulator_take_pending_open_app(std::string &outBundleId)
{
    const uint64_t pending = g_pendingOpenAppSeq.load(std::memory_order_acquire);
    const uint64_t handled = g_handledOpenAppSeq.load(std::memory_order_acquire);
    if (pending == handled) return false;
    // Wait until SpringBoard has finished initial Home Screen bring-up before
    // requesting FrontBoard/LaunchServices to open the target app.
    if (!g_prewarmHomeReady.load(std::memory_order_acquire) &&
        Sim().presentedFrames.load(std::memory_order_acquire) < 30) {
        return false;
    }
    std::lock_guard<std::mutex> lock(g_pendingOpenAppMutex);
    if (g_pendingOpenAppBundleId.empty()) {
        g_handledOpenAppSeq.store(pending, std::memory_order_release);
        return false;
    }
    outBundleId = g_pendingOpenAppBundleId;
    g_handledOpenAppSeq.store(pending, std::memory_order_release);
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
