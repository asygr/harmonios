#include "vpm_simulator_internal.h"
#include "cache_image.h"
#include "entry_prologue.h"
#include "execution_probe.h"
#include "guest_files.h"
#include "hm_log.h"
#include "rootfs_pack.h"
#include "system_library_name.h"
#include <algorithm>
#include <cctype>
#include <cerrno>
#include <chrono>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <dirent.h>
#include <fcntl.h>
#include <fstream>
#include <sstream>
#include <sys/resource.h>
#include <sys/stat.h>
#if defined(__linux__) || defined(__OHOS__)
#include <sys/prctl.h>
#endif
#include <thread>
#include <unistd.h>

namespace harmonios::vpm_sim {

std::mutex g_bootGateMutex;
std::condition_variable g_bootGateCv;
std::atomic<bool> g_prewarmHomeReady {false};

namespace {

constexpr size_t kPrewarmPoolTarget = 2;
constexpr size_t kPrewarmBootPoolTarget = 5;
constexpr size_t kPrewarmMaxClusters = 1024;

std::mutex g_prewarmMutex;
std::condition_variable g_prewarmCv;
std::deque<PrewarmedFgSlot> g_prewarmPool;
std::atomic<bool> g_prewarmStarted {false};
std::atomic<uint64_t> g_prewarmDelayUntilMs {0};
std::atomic<bool> g_prewarmRefillThrottledLogged {false};

// Kirin 9010 / 16 GB devices can reach Home Screen with Unity and other host
// apps already using most of RAM. Keep the initial boot burst, but after Home
// Screen is ready stop refilling the foreground slot pool while the host has
// less than 3.5 GiB available. Already-prewarmed slots remain usable; the pool
// simply drains instead of continuously competing with the foreground app.
constexpr uint64_t kPrewarmRefillMinAvailKb = 3584ULL * 1024ULL;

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


} // namespace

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

std::string ExtractJsonField(const std::string &json, const std::string &key, size_t startPos, size_t endLimit)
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

uint32_t ParseJsonUintField(const std::string &raw, const char *key, uint32_t defaultVal)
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
    if (valPos >= raw.size() || raw[valPos] == '-') return defaultVal;
    char *endPtr = nullptr;
    const unsigned long parsed = std::strtoul(raw.c_str() + valPos, &endPtr, 10);
    if (endPtr == raw.c_str() + valPos || parsed == 0 || parsed > 65535UL) {
        return defaultVal;
    }
    return static_cast<uint32_t>(parsed);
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

namespace {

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


} // namespace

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


namespace {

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


} // namespace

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


namespace {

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


} // namespace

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


namespace {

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


} // namespace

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
                const std::string relInApp = normalized.substr(appPos + 5);
                // Only map the main app executable to its guest target `.so`; embedded
                // extensions/XPC services inside `.app/PlugIns/` or `.appex/`/`.xpc/` have
                // separate Mach-O images and must not reuse the main app descriptor.
                const bool isNestedExtension =
                    relInApp.find(".appex/") != std::string::npos ||
                    relInApp.find(".xpc/") != std::string::npos ||
                    relInApp.rfind("PlugIns/", 0) == 0 ||
                    relInApp.rfind("XPCServices/", 0) == 0 ||
                    relInApp.rfind("Extensions/", 0) == 0;
                if (isNestedExtension) {
                    return false;
                }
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


namespace {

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


} // namespace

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


namespace {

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


} // namespace

void EnsurePrewarmThreadStarted(const std::string &iosRoot, const std::string &hotClustersPath) {
    if (!iosRoot.empty() && !g_prewarmStarted.exchange(true, std::memory_order_acq_rel)) {
        std::thread(PrewarmSlotPoolLoop, iosRoot, hotClustersPath).detach();
    }
}

void NotifyBootHomeScreenReady() {
    g_bootGateCv.notify_all();
    g_prewarmHomeReady.store(true, std::memory_order_release);
    g_prewarmCv.notify_all();
}

} // namespace harmonios::vpm_sim
