#include "guest_files.h"
#include "rootfs_pack.h"
#include "sys_path_cache.h"
#include "city_info_db.h"
#include "cache_image.h"
#include "darwin_errno.h"
#include <array>
#include <atomic>
#include <shared_mutex>
#include <cerrno>
#include <cstring>
#include <fcntl.h>
#include <mutex>
#include <shared_mutex>
#include <unordered_map>
#include <unistd.h>
#include <sys/stat.h>
#include <sys/xattr.h>
#include <dirent.h>
#include <deque>
#include <sys/file.h>
#include <memory>
#include <new>
#include <cstdio>
#include <string_view>
#if !defined(__APPLE__)
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#else
extern "C" ssize_t __getdirentries64(int, char *, size_t, off_t *);
#endif
#if defined(__OHOS__)
#include "hm_log.h"
#endif

extern "C" void hm_guest_console(const void *, uint32_t, const uint8_t *, size_t);
extern "C" bool hm_iokit_resolve_disk_node(const char *dev_name_ptr, bool *out_raw,
    uint32_t *out_rdev, uint8_t *out_image_buf, size_t image_buf_cap);

namespace {
// Preserve the existing file-backend call sites while sharing the complete
// host-to-Darwin mapping with the network backend.
uint32_t DarwinError(int error)
{
    return HmDarwinError(error);
}

template <typename T>
void Store(uint8_t *output, size_t at, T value)
{
    std::memcpy(output + at, &value, sizeof(value));
}

int CachedRootDirFd(const char *root)
{
    static std::shared_mutex cacheMutex;
    static std::unordered_map<std::string, int> cache;
    {
        std::shared_lock<std::shared_mutex> lock(cacheMutex);
        auto it = cache.find(root);
        if (it != cache.end()) return it->second;
    }
    const int dirFlags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW;
    const int opened = open(root, dirFlags);
    if (opened < 0) return -1;
    std::unique_lock<std::shared_mutex> lock(cacheMutex);
    auto [it, inserted] = cache.emplace(root, opened);
    if (!inserted) {
        close(opened);
        return it->second;
    }
    // Keep cache bounded; guests only ever have ~4 roots (bundle, .hm_sysroot, dataRoot, sysroot).
    if (cache.size() > 64) {
        // Leave existing entries open until process exit; avoid closing in-use FDs.
    }
    return opened;
}

// Bounded thread-safe cache of verified intermediate directory FDs (opened
// with O_DIRECTORY | O_NOFOLLOW via component walk beneath cachedRoot).
// Reduces deep bundle/LevelDB opens on OHOS (where SYS_openat2 is blocked by
// seccomp) from ~15 syscalls down to 1 openat() syscall.
struct ParentDirCache {
    static constexpr size_t kMaxEntries = 512;
    std::shared_mutex mutex;
    std::unordered_map<std::string, int> entries;
    std::vector<std::string> order;
    size_t cursor = 0;
    std::atomic<uint64_t> hits {0}, misses {0}, evicts {0};

    int TryOpenLeaf(const std::string &key, const char *leaf, int flags, mode_t mode, int &outErr) {
        std::shared_lock<std::shared_mutex> lock(mutex);
        auto it = entries.find(key);
        if (it == entries.end()) {
            misses.fetch_add(1, std::memory_order_relaxed);
            return -2;
        }
        const uint64_t h = hits.fetch_add(1, std::memory_order_relaxed) + 1;
        (void)h;
#if defined(__OHOS__)
        if ((h & 16383ULL) == 0) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosFiles",
                "ParentDirCache hits=%{public}llu misses=%{public}llu evicts=%{public}llu size=%{public}zu",
                (unsigned long long)h,
                (unsigned long long)misses.load(std::memory_order_relaxed),
                (unsigned long long)evicts.load(std::memory_order_relaxed),
                entries.size());
        }
#endif
        const int res = openat(it->second, leaf, flags, mode);
        if (res >= 0) return res;
        outErr = errno;
        return -1;
    }

    void Insert(const std::string &key, int dirFd) {
        if (dirFd < 0) return;
        std::unique_lock<std::shared_mutex> lock(mutex);
        if (entries.find(key) != entries.end()) {
            close(dirFd);
            return;
        }
        if (entries.size() >= kMaxEntries && !order.empty()) {
            evicts.fetch_add(1, std::memory_order_relaxed);
            const size_t victim = cursor % order.size();
            cursor = victim + 1;
            auto it = entries.find(order[victim]);
            if (it != entries.end()) {
                close(it->second);
                entries.erase(it);
            }
            order[victim] = key;
            entries.emplace(key, dirFd);
        } else {
            order.push_back(key);
            entries.emplace(key, dirFd);
        }
    }

    void InvalidateAll() {
        std::unique_lock<std::shared_mutex> lock(mutex);
        for (auto &kv : entries) close(kv.second);
        entries.clear();
        order.clear();
        cursor = 0;
    }
};

ParentDirCache &GetParentDirCache() {
    static ParentDirCache cache;
    return cache;
}

uint32_t OpenBelow(const char *root, const char *relative, int flags, int *descriptor, mode_t mode = 0)
{
    std::vector<std::string_view> parts;
    bool trailingDot = false;
    const char *part = relative;
    while (*part) {
        while (*part == '/') ++part;
        if (!*part) break;
        const char *end = part;
        while (*end && *end != '/') ++end;
        const size_t count = end - part;
        if (count == 1 && part[0] == '.') {
            trailingDot = true;
            part = end;
            continue;
        }
        if (count == 2 && part[0] == '.' && part[1] == '.') {
            if (parts.empty()) return 13; // Cannot escape above confined root.
            parts.pop_back();
            trailingDot = true;
            part = end;
            continue;
        }
        trailingDot = false;
        parts.emplace_back(part, count);
        part = end;
    }
    if (trailingDot && (flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC))) {
        return 21; // EISDIR
    }
    const int cachedRoot = CachedRootDirFd(root);
    if (cachedRoot < 0) return DarwinError(errno);
    if (parts.empty()) {
        const int duped = openat(cachedRoot, ".", flags, mode);
        if (duped < 0) return DarwinError(errno == ELOOP ? EACCES : errno);
        *descriptor = duped;
        return 0;
    }
    // Fast path for nested paths (parts.size() >= 2): look up the verified
    // parent directory FD in ParentDirCache -> 1 openat() syscall instead of
    // walking every intermediate directory component.
    std::string parentKey;
    const bool useParentCache = parts.size() >= 2 && parts.back().size() < 1024;
    if (useParentCache) {
        const size_t rootLen = std::strlen(root);
        size_t keyLen = rootLen + 1;
        for (size_t i = 0; i + 1 < parts.size(); ++i) keyLen += parts[i].size() + 1;
        parentKey.reserve(keyLen);
        parentKey.append(root, rootLen);
        for (size_t i = 0; i + 1 < parts.size(); ++i) {
            parentKey.push_back('/');
            parentKey.append(parts[i].data(), parts[i].size());
        }
        char leafBuf[1024] {};
        std::memcpy(leafBuf, parts.back().data(), parts.back().size());
        int cachedErr = 0;
        const int hit = GetParentDirCache().TryOpenLeaf(parentKey, leafBuf, flags, mode, cachedErr);
        if (hit >= 0) {
            *descriptor = hit;
            return 0;
        }
        if (hit == -1 && cachedErr != ESTALE && cachedErr != ENOTDIR && cachedErr != EBADF) {
            return DarwinError(cachedErr == ELOOP ? EACCES : cachedErr);
        }
    }
#if defined(__linux__) && !defined(__OHOS__)
    // HarmonyOS appspawn seccomp terminates processes with SIGSYS(31) on SYS_openat2(437).
    static std::atomic<bool> sOpenat2Available {true};
    if (sOpenat2Available.load(std::memory_order_relaxed)) {
        char joined[1024];
        size_t pos = 0;
        bool tooLong = false;
        for (size_t i = 0; i < parts.size(); ++i) {
            if (i > 0) {
                if (pos + 1 >= sizeof(joined)) { tooLong = true; break; }
                joined[pos++] = '/';
            }
            if (parts[i].size() >= 1024 || pos + parts[i].size() >= sizeof(joined)) {
                tooLong = true;
                break;
            }
            std::memcpy(joined + pos, parts[i].data(), parts[i].size());
            pos += parts[i].size();
        }
        if (tooLong) return 63; // ENAMETOOLONG
        joined[pos] = '\0';
        struct HmOpenHow {
            uint64_t flags;
            uint64_t mode;
            uint64_t resolve;
        };
        constexpr uint64_t kResolveNoSymlinks = 0x04ULL;
        constexpr uint64_t kResolveBeneath = 0x08ULL;
        HmOpenHow how {};
        how.flags = static_cast<uint64_t>(static_cast<uint32_t>(flags));
        how.mode = (flags & O_CREAT) ? static_cast<uint64_t>(mode & 07777U) : 0ULL;
        how.resolve = kResolveBeneath | kResolveNoSymlinks;
#ifndef SYS_openat2
        constexpr long kSysOpenat2 = 437;
#else
        constexpr long kSysOpenat2 = SYS_openat2;
#endif
        const long res = syscall(kSysOpenat2, cachedRoot, joined, &how, sizeof(how));
        if (res >= 0) {
            *descriptor = static_cast<int>(res);
            return 0;
        }
        const int err = errno;
        if (err == ENOSYS || err == EPERM) {
            sOpenat2Available.store(false, std::memory_order_relaxed);
        } else {
            return DarwinError((err == ELOOP || err == EXDEV) ? EACCES : err);
        }
    }
#endif
    int fd = cachedRoot;
    bool ownsFd = false;
    for (size_t i = 0; i < parts.size(); ++i) {
        const auto &seg = parts[i];
        if (seg.size() >= 1024) {
            if (ownsFd) close(fd);
            return 63; // ENAMETOOLONG
        }
        char component[1024] {};
        std::memcpy(component, seg.data(), seg.size());
        const bool isLast = (i + 1 == parts.size());
        const bool isParentOfLeaf = useParentCache && (i + 2 == parts.size());
#if defined(O_PATH)
        constexpr int kDirOpenFlags = O_PATH | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW;
#else
        constexpr int kDirOpenFlags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW;
#endif
        const int next = openat(fd, component, !isLast ? kDirOpenFlags : flags, mode);
        const int error = errno;
        if (ownsFd) close(fd);
        if (next < 0) return DarwinError(error == ELOOP ? EACCES : error);
        if (isParentOfLeaf) {
            const int dupParent = fcntl(next, F_DUPFD_CLOEXEC, 3);
            if (dupParent >= 0) GetParentDirCache().Insert(parentKey, dupParent);
        }
        fd = next;
        ownsFd = true;
    }
    *descriptor = fd;
    return 0;
}

constexpr std::string_view kMobileHomes[] = {
    "/HarmoniosData",
    "/var/mobile",
    "/private/var/mobile",
    "/var/jb",
    "/private/var/jb",
};

const char *DataRelative(const HmCacheImage *image, const char *path)
{
    if (!image || image->dataRoot.empty()) return nullptr;
    const std::string_view guest(path);
    for (const auto prefix : kMobileHomes) {
        if (guest == prefix) return path + prefix.size();
        if (guest.size() > prefix.size() &&
            guest.substr(0, prefix.size()) == prefix &&
            guest[prefix.size()] == '/') {
            return path + prefix.size() + 1;
        }
    }
    return nullptr;
}

uint32_t OpenDataParent(const HmCacheImage &image, std::string relative, int &parent, std::string &leaf)
{
    const bool trailingSlash = !relative.empty() && relative.back() == '/';
    while (!relative.empty() && relative.back() == '/') relative.pop_back();
    const auto slash = relative.rfind('/');
    leaf = slash == std::string::npos ? relative : relative.substr(slash + 1);
    if (leaf.empty() || leaf == "." || leaf == "..") return 13;
    if (trailingSlash) leaf += '/';
    const auto directory = slash == std::string::npos ? std::string{} : relative.substr(0, slash);
    return OpenBelow(image.dataRoot.c_str(), directory.c_str(),
        O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW, &parent);
}

bool ResolveDataSymlink(const HmCacheImage *image, const char *guestPath, const char *relative, std::string &resolved)
{
    if (!image || !relative || !*relative) return false;
    int parent = -1;
    std::string leaf;
    if (OpenDataParent(*image, relative, parent, leaf) != 0) return false;
    char target[1024] {};
    const ssize_t n = readlinkat(parent, leaf.c_str(), target, sizeof(target) - 1);
    close(parent);
    if (n <= 0) return false;
    if (target[0] == '/') {
        resolved.assign(target, static_cast<size_t>(n));
    } else {
        std::string base(guestPath);
        const auto slash = base.rfind('/');
        if (slash != std::string::npos) {
            base.resize(slash + 1);
        } else {
            base = "/";
        }
        resolved = base + std::string(target, static_cast<size_t>(n));
    }
    return true;
}

void WriteSyntheticFileIfChanged(const std::string &path, const char *content)
{
    const size_t len = std::strlen(content);
    struct stat st {};
    if (stat(path.c_str(), &st) == 0 && static_cast<size_t>(st.st_size) == len) {
        int rfd = open(path.c_str(), O_RDONLY | O_CLOEXEC);
        if (rfd >= 0) {
            std::string existing(len, '\0');
            const ssize_t n = read(rfd, existing.data(), len);
            close(rfd);
            if (n == static_cast<ssize_t>(len) && std::memcmp(existing.data(), content, len) == 0)
                return;
        }
    }
    int fd = open(path.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (fd >= 0) {
        (void)write(fd, content, len);
        close(fd);
    }
}

void EnsureSyntheticSystemResources(const HmCacheImage *image)
{
    if (!image || image->dataRoot.empty()) return;
    const std::string sysDir = image->dataRoot + "/.hm_sys";
    const std::string ffDir = sysDir + "/FeatureFlags";
    const std::string ffDomainDir = ffDir + "/Domain";
    const std::string cmDir = sysDir + "/CoreMaterial.framework";
    const std::string metalDir = sysDir + "/Metal.framework";
    mkdir(sysDir.c_str(), 0755);
    mkdir(ffDir.c_str(), 0755);
    mkdir(ffDomainDir.c_str(), 0755);
    mkdir(cmDir.c_str(), 0755);
    mkdir(metalDir.c_str(), 0755);

    // Pre-create writable rootless APT/dpkg hierarchy for package managers (e.g. Sileo).
    const char *const jbDirs[] = {
        "/etc", "/etc/apt", "/etc/apt/sources.list.d", "/etc/apt/sileo.list.d", "/etc/apt/apt.conf.d",
        "/var", "/var/lib", "/var/lib/apt", "/var/lib/apt/lists", "/var/lib/apt/lists/partial",
        "/var/lib/apt/sileolists",
        "/var/lib/dpkg", "/var/lib/dpkg/info",
        "/var/cache", "/var/cache/apt", "/var/cache/apt/archives", "/var/cache/apt/archives/partial",
    };
    for (const char *rel : jbDirs) {
        mkdir((image->dataRoot + rel).c_str(), 0755);
    }
    const char *const jbMarkerFiles[] = {
        "/var/lib/dpkg/status",
        "/.procursus_strapped",
    };
    for (const char *rel : jbMarkerFiles) {
        const std::string p = image->dataRoot + rel;
        struct stat st {};
        if (stat(p.c_str(), &st) != 0) {
            if (int fd = open(p.c_str(), O_WRONLY | O_CREAT | O_CLOEXEC, 0644); fd >= 0) {
                close(fd);
            }
        }
    }

    const char *solBool = image->liquidGlassEnabled ? "<true/>" : "<false/>";
    std::string swiftuiFf =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>Solarium</key><dict><key>Enabled</key>";
    swiftuiFf += solBool;
    swiftuiFf += "</dict>\n  <key>SolariumQFA</key><dict><key>Enabled</key>";
    swiftuiFf += solBool;
    swiftuiFf += "</dict>\n  <key>Calistoga</key><dict><key>Enabled</key>";
    swiftuiFf += solBool;
    swiftuiFf += "</dict>\n  <key>containerContextStylingEnabled</key><dict><key>Enabled</key>";
    swiftuiFf += solBool;
    swiftuiFf += "</dict>\n  <key>gestureContainer</key><dict><key>Enabled</key><true/></dict>\n"
        "  <key>StackLayoutOptimizations</key><dict><key>Enabled</key><true/></dict>\n"
        "</dict></plist>\n";

    std::string uikitFf =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>Solarium</key><dict><key>Enabled</key>";
    uikitFf += solBool;
    uikitFf += "</dict>\n  <key>chromeless_bars</key><dict><key>Enabled</key><true/></dict>\n"
        "  <key>uip_floating_tab_bar</key><dict><key>Enabled</key>";
    uikitFf += solBool;
    uikitFf += "</dict>\n  <key>keyboard_solarium_feedback</key><dict><key>Enabled</key>";
    uikitFf += solBool;
    uikitFf += "</dict>\n</dict></plist>\n";

    std::string globalFf =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>SwiftUI</key><dict>\n"
        "    <key>Solarium</key><dict><key>Enabled</key>";
    globalFf += solBool;
    globalFf += "</dict>\n    <key>SolariumQFA</key><dict><key>Enabled</key>";
    globalFf += solBool;
    globalFf += "</dict>\n    <key>Calistoga</key><dict><key>Enabled</key>";
    globalFf += solBool;
    globalFf += "</dict>\n    <key>containerContextStylingEnabled</key><dict><key>Enabled</key>";
    globalFf += solBool;
    globalFf += "</dict>\n  </dict>\n"
        "  <key>UIKit</key><dict>\n"
        "    <key>Solarium</key><dict><key>Enabled</key>";
    globalFf += solBool;
    globalFf += "</dict>\n    <key>chromeless_bars</key><dict><key>Enabled</key><true/></dict>\n"
        "  </dict>\n</dict></plist>\n";

    static const char kDisclosures[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>11ef4753-6bf4-a9ca-3916-08c28d4daa2d</key><dict><key>Disclosed</key><true/></dict>\n"
        "  <key>97e5ff41-d710-2584-bf1f-c6124b9435e5</key><dict><key>Disclosed</key><true/></dict>\n"
        "</dict></plist>\n";

    WriteSyntheticFileIfChanged(ffDir + "/Global.plist", globalFf.c_str());
    WriteSyntheticFileIfChanged(ffDir + "/GlobalDisclosures.plist", kDisclosures);
    WriteSyntheticFileIfChanged(ffDomainDir + "/SwiftUI.plist", swiftuiFf.c_str());
    WriteSyntheticFileIfChanged(ffDomainDir + "/UIKit.plist", uikitFf.c_str());

    static const char kCmInfo[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>CFBundleIdentifier</key><string>com.apple.CoreMaterial</string>\n"
        "  <key>CFBundleName</key><string>CoreMaterial</string>\n"
        "  <key>CFBundlePackageType</key><string>FMWK</string>\n"
        "  <key>CFBundleShortVersionString</key><string>1.0</string>\n"
        "  <key>CFBundleVersion</key><string>1</string>\n"
        "</dict></plist>\n";
    WriteSyntheticFileIfChanged(cmDir + "/Info.plist", kCmInfo);

    static const char kMetalInfo[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>CFBundleIdentifier</key><string>com.apple.Metal</string>\n"
        "  <key>CFBundleName</key><string>Metal</string>\n"
        "  <key>CFBundleExecutable</key><string>Metal</string>\n"
        "  <key>CFBundlePackageType</key><string>FMWK</string>\n"
        "  <key>CFBundleShortVersionString</key><string>1.0</string>\n"
        "  <key>CFBundleVersion</key><string>1</string>\n"
        "</dict></plist>\n";
    WriteSyntheticFileIfChanged(metalDir + "/Info.plist", kMetalInfo);

    static const char kLightRecipe[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>materialSettingsVersion</key><integer>2</integer>\n"
        "  <key>baseMaterial</key><dict>\n"
        "    <key>tinting</key><dict>\n"
        "      <key>tintAlpha</key><real>0.72</real>\n"
        "      <key>tintColor</key><dict><key>red</key><real>0.96</real><key>green</key><real>0.96</real><key>blue</key><real>0.97</real><key>alpha</key><real>1.0</real></dict>\n"
        "    </dict>\n"
        "  </dict>\n"
        "</dict></plist>\n";
    static const char kDarkRecipe[] =
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
        "<plist version=\"1.0\"><dict>\n"
        "  <key>materialSettingsVersion</key><integer>2</integer>\n"
        "  <key>baseMaterial</key><dict>\n"
        "    <key>tinting</key><dict>\n"
        "      <key>tintAlpha</key><real>0.78</real>\n"
        "      <key>tintColor</key><dict><key>red</key><real>0.15</real><key>green</key><real>0.15</real><key>blue</key><real>0.16</real><key>alpha</key><real>1.0</real></dict>\n"
        "    </dict>\n"
        "  </dict>\n"
        "</dict></plist>\n";
    static const char *const kLightRecipes[] = {
        "platformContentUltraThinLight.materialrecipe",
        "platformContentThinLight.materialrecipe",
        "platformContentLight.materialrecipe",
        "platformContentThickLight.materialrecipe",
        "platformChromeLight.materialrecipe",
        "platformContentGlassLighter.materialrecipe",
        "platters.materialrecipe",
    };
    static const char *const kDarkRecipes[] = {
        "platformContentUltraThinDark.materialrecipe",
        "platformContentThinDark.materialrecipe",
        "platformContentDark.materialrecipe",
        "platformContentThickDark.materialrecipe",
        "platformChromeDark.materialrecipe",
        "platformContentGlass.materialrecipe",
        "platformContentGlassDarker.materialrecipe",
        "platformContentGlassUltraDarker.materialrecipe",
        "plattersDark.materialrecipe",
    };
    for (const char *name : kLightRecipes) WriteSyntheticFileIfChanged(cmDir + "/" + name, kLightRecipe);
    for (const char *name : kDarkRecipes) WriteSyntheticFileIfChanged(cmDir + "/" + name, kDarkRecipe);
}

extern "C" int hm_bt_hci_open_endpoint(bool commands, int flags);
extern "C" int hm_camera_open_stream(int kind, int flags);
extern "C" int hm_camera_open_encoder(int flags);
extern "C" void hm_hw_log_str(const char *msg);

static int CameraStreamKindForPath(std::string_view path)
{
    if (path == "/dev/harmonios-camera-stream") return 5;
    if (path == "/dev/harmonios-camera-ultrawide-stream") return 6;
    if (path == "/dev/harmonios-camera-front-stream") return 7;
    if (path == "/dev/harmonios-camera-encoder") return 8;
    return 0;
}

uint32_t OpenConfined(const HmCacheImage *image, const char *guest, int flags, int *descriptor)
{
    if (!std::strcmp(guest, "/dev/harmonios-hci-in") || !std::strcmp(guest, "/dev/harmonios-hci-out")) {
        const bool isCommands = !std::strcmp(guest, "/dev/harmonios-hci-in");
        const int fd = hm_bt_hci_open_endpoint(isCommands, flags);
        if (fd < 0) return DarwinError(errno ? errno : ENXIO);
        *descriptor = fd;
        return 0;
    }
    if (!std::strncmp(guest, "/dev/", 5) &&
            (std::strstr(guest, "bt") || std::strstr(guest, "hci") || std::strstr(guest, "uart") || std::strstr(guest, "cu.") || std::strstr(guest, "tty"))) {
        char msg[192];
        std::snprintf(msg, sizeof(msg), "[BT_DEV] open attempt path=%.140s flags=0x%x", guest, flags);
        hm_hw_log_str(msg);
    }
    if (std::strstr(guest, "SystemConfiguration") || std::strstr(guest, "syscfg") || std::strstr(guest, "bluetooth") || std::strstr(guest, "MobileBluetooth") || std::strstr(guest, "com.apple.wifi")) {
        static std::atomic<int> sLogCnt{0};
        if (sLogCnt.fetch_add(1, std::memory_order_relaxed) < 80) {
            char msg[256];
            std::snprintf(msg, sizeof(msg), "[GF_RADIO] open path=%.200s flags=0x%x", guest, flags);
            hm_hw_log_str(msg);
        }
    }
    if (!std::strcmp(guest, "/dev/urandom") || !std::strcmp(guest, "/dev/random") || !std::strcmp(guest, "/dev/null")) {
        const char *dev = !std::strcmp(guest, "/dev/null") ? "/dev/null" : "/dev/urandom";
        const int fd = open(dev, O_RDONLY | O_CLOEXEC);
        if (fd < 0) return DarwinError(errno);
        *descriptor = fd;
        return 0;
    }
    if (const char *relative = DataRelative(image, guest)) {
        return OpenBelow(image->dataRoot.c_str(), relative, flags | O_NONBLOCK, descriptor);
    }
    if (!image || !image->executable || !image->sysroot || guest[0] != '/') return 2;
    if (!image->dataRoot.empty()) {
        constexpr std::string_view kFfPrefix = "/System/Library/FeatureFlags";
        constexpr std::string_view kPrefFfPrefix = "/Library/Preferences/FeatureFlags";
        constexpr std::string_view kCmPrefix = "/System/Library/PrivateFrameworks/CoreMaterial.framework";
        constexpr std::string_view kMetalFwPrefix = "/System/Library/Frameworks/Metal.framework";
        constexpr std::string_view kAppSupportPrefix = "/System/Library/PrivateFrameworks/AppSupport.framework";
        const std::string_view gv(guest);
        if (gv == "/etc" || gv == "/etc/" || gv == "/private/etc" || gv == "/private/etc/" ||
                gv == "/etc/passwd" || gv == "/private/etc/passwd" ||
                gv == "/etc/master.passwd" || gv == "/private/etc/master.passwd" ||
                gv == "/etc/group" || gv == "/private/etc/group") {
            EnsureSyntheticSystemResources(image);
            const std::string etcDir = image->dataRoot + "/.hm_sys/etc";
            (void)mkdir(etcDir.c_str(), 0755);
            WriteSyntheticFileIfChanged(etcDir + "/passwd",
                "root:*:0:0:System Administrator:/var/root:/bin/sh\n"
                "mobile:*:501:501:Mobile User:/var/mobile:/bin/sh\n"
                "mobile:*:2000:2000:Mobile User:/var/mobile:/bin/sh\n"
                "nobody:*:-2:-2:Unprivileged User:/var/empty:/usr/bin/false\n");
            WriteSyntheticFileIfChanged(etcDir + "/master.passwd",
                "root:*:0:0::0:0:System Administrator:/var/root:/bin/sh\n"
                "mobile:*:501:501::0:0:Mobile User:/var/mobile:/bin/sh\n"
                "mobile:*:2000:2000::0:0:Mobile User:/var/mobile:/bin/sh\n"
                "nobody:*:-2:-2::0:0:Unprivileged User:/var/empty:/usr/bin/false\n");
            WriteSyntheticFileIfChanged(etcDir + "/group",
                "wheel:*:0:root\n"
                "staff:*:20:root,mobile\n"
                "mobile:*:501:mobile\n"
                "mobile:*:2000:mobile\n"
                "nobody:*:-2:\n");
            if (gv == "/etc/passwd" || gv == "/private/etc/passwd") {
                return OpenBelow(image->dataRoot.c_str(), ".hm_sys/etc/passwd", flags, descriptor);
            }
            if (gv == "/etc/master.passwd" || gv == "/private/etc/master.passwd") {
                return OpenBelow(image->dataRoot.c_str(), ".hm_sys/etc/master.passwd", flags, descriptor);
            }
            if (gv == "/etc/group" || gv == "/private/etc/group") {
                return OpenBelow(image->dataRoot.c_str(), ".hm_sys/etc/group", flags, descriptor);
            }
            return OpenBelow(image->dataRoot.c_str(), ".hm_sys/etc", flags, descriptor);
        }
        if (gv == "/var" || gv == "/var/" || gv == "/private" || gv == "/private/" ||
                gv == "/private/var" || gv == "/private/var/") {
            EnsureSyntheticSystemResources(image);
            const std::string stub = image->dataRoot + "/.hm_sys/var_stub";
            (void)mkdir(stub.c_str(), 0755);
            return OpenBelow(image->dataRoot.c_str(), ".hm_sys/var_stub", flags, descriptor);
        }
        if (gv == "/usr/share/locale" || gv == "/usr/share/locale/" ||
                gv.rfind("/usr/share/locale/", 0) == 0) {
            EnsureSyntheticSystemResources(image);
            const std::string locDir = image->dataRoot + "/.hm_sys/locale_stub";
            (void)mkdir(locDir.c_str(), 0755);
            for (const char *loc : {"C", "POSIX", "UTF-8", "en_US.UTF-8", "zh_CN.UTF-8"}) {
                const std::string sub = locDir + "/" + loc;
                (void)mkdir(sub.c_str(), 0755);
            }
            std::string_view suffix = (gv.size() > 17) ? gv.substr(17) : std::string_view();
            while (!suffix.empty() && suffix.back() == '/') suffix.remove_suffix(1);
            const std::string rel = ".hm_sys/locale_stub" + std::string(suffix);
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
        if (gv == kFfPrefix || (gv.size() > kFfPrefix.size() && gv.substr(0, kFfPrefix.size()) == kFfPrefix && gv[kFfPrefix.size()] == '/')) {
            EnsureSyntheticSystemResources(image);
            const std::string rel = ".hm_sys/FeatureFlags" + std::string(gv.substr(kFfPrefix.size()));
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
        if (gv == kPrefFfPrefix || (gv.size() > kPrefFfPrefix.size() && gv.substr(0, kPrefFfPrefix.size()) == kPrefFfPrefix && gv[kPrefFfPrefix.size()] == '/')) {
            EnsureSyntheticSystemResources(image);
            const std::string rel = ".hm_sys/FeatureFlags" + std::string(gv.substr(kPrefFfPrefix.size()));
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
        if (gv == kCmPrefix || (gv.size() > kCmPrefix.size() && gv.substr(0, kCmPrefix.size()) == kCmPrefix && gv[kCmPrefix.size()] == '/')) {
            EnsureSyntheticSystemResources(image);
            const std::string rel = ".hm_sys/CoreMaterial.framework" + std::string(gv.substr(kCmPrefix.size()));
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
        if (gv == kMetalFwPrefix || (gv.size() > kMetalFwPrefix.size() && gv.substr(0, kMetalFwPrefix.size()) == kMetalFwPrefix && gv[kMetalFwPrefix.size()] == '/')) {
            EnsureSyntheticSystemResources(image);
            const std::string rel = ".hm_sys/Metal.framework" + std::string(gv.substr(kMetalFwPrefix.size()));
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
        if (!image->fullSimulatorRoot &&
                (gv == kAppSupportPrefix || (gv.size() > kAppSupportPrefix.size() && gv.substr(0, kAppSupportPrefix.size()) == kAppSupportPrefix && gv[kAppSupportPrefix.size()] == '/'))) {
            EnsureSyntheticSystemResources(image);
            const std::string asDir = image->dataRoot + "/.hm_sys/AppSupport.framework";
            (void)mkdir(asDir.c_str(), 0755);
            const std::string dbPath = asDir + "/CityInfo.db";
            struct stat st {};
            if (stat(dbPath.c_str(), &st) != 0 || static_cast<size_t>(st.st_size) != hm::sysdata::kCityInfoDbSize) {
                const int wfd = open(dbPath.c_str(), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
                if (wfd >= 0) {
                    const uint8_t *ptr = hm::sysdata::kCityInfoDb;
                    size_t rem = hm::sysdata::kCityInfoDbSize;
                    while (rem > 0) {
                        const ssize_t n = write(wfd, ptr, rem);
                        if (n <= 0) break;
                        ptr += n;
                        rem -= static_cast<size_t>(n);
                    }
                    close(wfd);
                }
            }
            WriteSyntheticFileIfChanged(asDir + "/Info.plist",
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
                "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
                "<plist version=\"1.0\"><dict>"
                "<key>CFBundleIdentifier</key><string>com.apple.AppSupport</string>"
                "<key>CFBundleName</key><string>AppSupport</string>"
                "</dict></plist>\n");
            const std::string rel = ".hm_sys/AppSupport.framework" + std::string(gv.substr(kAppSupportPrefix.size()));
            return OpenBelow(image->dataRoot.c_str(), rel.c_str(), flags, descriptor);
        }
    }
    if (!std::strcmp(guest, image->executable)) {
        const int fd = open(guest, flags);
        if (fd < 0) return DarwinError(errno);
        *descriptor = fd;
        return 0;
    }

    const char *slash = std::strrchr(image->executable, '/');
    if (!slash) return 2;
    const size_t bundleLength = static_cast<size_t>(slash - image->executable);
    if (bundleLength && bundleLength < 1024 &&
        !std::strncmp(guest, image->executable, bundleLength) &&
        (guest[bundleLength] == '\0' || guest[bundleLength] == '/')) {
        char bundle[1024] {};
        std::memcpy(bundle, image->executable, bundleLength);
        return OpenBelow(bundle, guest + bundleLength + (guest[bundleLength] == '/'),
            flags, descriptor);
    }
    char bundleSysroot[1048] {};
    if (bundleLength && bundleLength + 13 < sizeof(bundleSysroot)) {
        std::memcpy(bundleSysroot, image->executable, bundleLength);
        std::memcpy(bundleSysroot + bundleLength, "/.hm_sysroot", 13);
        const uint32_t ovErr = OpenBelow(bundleSysroot, guest + 1, flags, descriptor);
        if (ovErr == 0) return 0;
    }
    uint32_t err = OpenBelow(image->sysroot, guest + 1, flags, descriptor);
    if (err == 2 && !std::strncmp(guest, "/usr/share/icu/", 15) && guest[15] != '\0') {
        err = OpenBelow(image->sysroot, guest + 15, flags, descriptor);
    }
    return err;
}

void FillDarwinStat(const struct stat &info, uint8_t *output)
{
    std::memset(output, 0, 144);
    uint16_t mode = static_cast<uint16_t>(info.st_mode);
    static const uid_t hostUid = getuid();
    static const gid_t hostGid = getgid();
    const bool ownedByHostApp = (info.st_uid == hostUid);
    // Align HarmonyOS app-owned files (uid 2002xxxx, mode 0660) with Darwin's
    // sandbox uid/gid (501/501) and world-readable bundle permissions (0644/0755),
    // so guest permission checks (e.g. std::filesystem::status / st_uid == getuid())
    // treat extracted bundle/data files as readable.
    if (ownedByHostApp && (mode & 0400)) {
        mode |= 0044;
        if (S_ISDIR(info.st_mode) && (mode & 0100)) {
            mode |= 0011;
        }
    }
    const uint32_t darwinUid = ownedByHostApp ? 2000U : static_cast<uint32_t>(info.st_uid);
    const uint32_t darwinGid = (info.st_gid == hostGid) ? 2000U : static_cast<uint32_t>(info.st_gid);
    Store<uint32_t>(output, 0, static_cast<uint32_t>(info.st_dev));
    Store<uint16_t>(output, 4, mode);
    Store<uint16_t>(output, 6, static_cast<uint16_t>(info.st_nlink));
    Store<uint64_t>(output, 8, static_cast<uint64_t>(info.st_ino));
    Store<uint32_t>(output, 16, darwinUid);
    Store<uint32_t>(output, 20, darwinGid);
    Store<uint32_t>(output, 24, static_cast<uint32_t>(info.st_rdev));
    // OHOS uses 64-bit seconds. Nanoseconds remain zero unless its stat ABI
    // provides a portable field across every supported host.
    Store<int64_t>(output, 32, static_cast<int64_t>(info.st_atime));
    Store<int64_t>(output, 48, static_cast<int64_t>(info.st_mtime));
    Store<int64_t>(output, 64, static_cast<int64_t>(info.st_ctime));
    Store<int64_t>(output, 80, static_cast<int64_t>(info.st_ctime));
    Store<int64_t>(output, 96, static_cast<int64_t>(info.st_size));
    Store<int64_t>(output, 104, static_cast<int64_t>(info.st_blocks));
    Store<int32_t>(output, 112, static_cast<int32_t>(info.st_blksize));
}

constexpr char kHmSymlinkMagic[12] = {'\x7f', 'H', 'M', 'S', 'Y', 'M', 'L', 'I', 'N', 'K', '1', '\n'};
constexpr char kHmHostLinkMagic[12] = {'\x7f', 'H', 'M', 'H', 'O', 'S', 'T', 'L', 'I', 'N', 'K', '\n'};
std::atomic<bool> g_ccBundlesExec{false};

enum class SimLinkKind {
    None,
    GuestSymlink,
    HostBind,
};

struct SimLinkCacheEntry {
    int64_t size = 0;
    int64_t mtimeSec = 0;
    int64_t mtimeNsec = 0;
    SimLinkKind kind = SimLinkKind::None;
    std::string target;
};

struct SimLinkCacheShard {
    std::shared_mutex mutex;
    std::unordered_map<uint64_t, SimLinkCacheEntry> entries;
};

constexpr size_t kSimLinkCacheShards = 16;
std::array<SimLinkCacheShard, kSimLinkCacheShards> &SimLinkCache()
{
    static std::array<SimLinkCacheShard, kSimLinkCacheShards> shards;
    return shards;
}

uint64_t SimLinkCacheKey(const struct stat &st)
{
    return (static_cast<uint64_t>(st.st_dev) * 0x9e3779b97f4a7c15ULL) ^
           static_cast<uint64_t>(st.st_ino);
}

SimLinkKind InspectSimLinkAtFd(int dirFd, const char *pathOrName, const struct stat &st, std::string &outTarget)
{
    if (S_ISLNK(st.st_mode)) {
        char buf[1024] {};
        const ssize_t n = dirFd >= 0
            ? readlinkat(dirFd, pathOrName, buf, sizeof(buf) - 1)
            : readlink(pathOrName, buf, sizeof(buf) - 1);
        if (n >= 0) {
            outTarget.assign(buf, static_cast<size_t>(n));
            return SimLinkKind::GuestSymlink;
        }
        return SimLinkKind::None;
    }
    if (!S_ISREG(st.st_mode) || st.st_size < 12 || st.st_size > 2048) {
        return SimLinkKind::None;
    }
    const uint64_t key = SimLinkCacheKey(st);
    auto &shard = SimLinkCache()[key & (kSimLinkCacheShards - 1)];
    const int64_t fSize = static_cast<int64_t>(st.st_size);
#if defined(__APPLE__)
    const int64_t mSec = static_cast<int64_t>(st.st_mtimespec.tv_sec);
    const int64_t mNsec = static_cast<int64_t>(st.st_mtimespec.tv_nsec);
#else
    const int64_t mSec = static_cast<int64_t>(st.st_mtim.tv_sec);
    const int64_t mNsec = static_cast<int64_t>(st.st_mtim.tv_nsec);
#endif
    {
        std::shared_lock<std::shared_mutex> rlock(shard.mutex);
        auto it = shard.entries.find(key);
        if (it != shard.entries.end() &&
            it->second.size == fSize &&
            it->second.mtimeSec == mSec &&
            it->second.mtimeNsec == mNsec) {
            if (it->second.kind != SimLinkKind::None) {
                outTarget = it->second.target;
            }
            return it->second.kind;
        }
    }
    const int fd = dirFd >= 0
        ? openat(dirFd, pathOrName, O_RDONLY | O_CLOEXEC | O_NOFOLLOW)
        : open(pathOrName, O_RDONLY | O_CLOEXEC | O_NOFOLLOW);
    if (fd < 0) return SimLinkKind::None;
    char hdr[12];
    const ssize_t hn = read(fd, hdr, sizeof(hdr));
    SimLinkKind kind = SimLinkKind::None;
    std::string target;
    if (hn == 12) {
        const bool isSym = (std::memcmp(hdr, kHmSymlinkMagic, 12) == 0);
        const bool isHost = !isSym && (std::memcmp(hdr, kHmHostLinkMagic, 12) == 0);
        if (isSym || isHost) {
            const size_t rem = static_cast<size_t>(st.st_size - 12);
            if (rem > 0 && rem <= 2036) {
                target.resize(rem);
                const ssize_t tn = read(fd, target.data(), rem);
                if (tn > 0) {
                    target.resize(static_cast<size_t>(tn));
                    kind = isSym ? SimLinkKind::GuestSymlink : SimLinkKind::HostBind;
                } else {
                    target.clear();
                }
            }
        }
    }
    close(fd);
    {
        std::unique_lock<std::shared_mutex> wlock(shard.mutex);
        if (shard.entries.size() > 4096) {
            shard.entries.clear();
        }
        shard.entries[key] = SimLinkCacheEntry{fSize, mSec, mNsec, kind, target};
    }
    if (kind != SimLinkKind::None) {
        outTarget = std::move(target);
    }
    return kind;
}

struct SimResolvedPath {
    enum class Kind {
        Normal,
        HostDevice,
        DiskNode,
    };
    Kind kind = Kind::Normal;
    std::string canonicalGuest;
    std::string hostPath;
    bool diskIsRaw = false;
    uint32_t diskRdev = 0;
    bool isVirtualSymlink = false;
    std::string virtualSymlinkTarget;
};

void PushPathSegments(std::string_view input, std::deque<std::string> &queue, bool front)
{
    std::vector<std::string> parsed;
    size_t i = 0;
    while (i < input.size()) {
        while (i < input.size() && input[i] == '/') ++i;
        if (i >= input.size()) break;
        const size_t start = i;
        while (i < input.size() && input[i] != '/') ++i;
        parsed.emplace_back(input.substr(start, i - start));
    }
    if (front) {
        for (auto it = parsed.rbegin(); it != parsed.rend(); ++it) {
            queue.push_front(std::move(*it));
        }
    } else {
        for (auto &seg : parsed) {
            queue.push_back(std::move(seg));
        }
    }
}

std::string JoinCanonicalGuest(const std::vector<std::string> &segs)
{
    if (segs.empty()) return "/";
    std::string out;
    for (const auto &s : segs) {
        out.push_back('/');
        out.append(s);
    }
    return out;
}

bool MatchSimDevNode(const std::vector<std::string> &segs, SimResolvedPath &out)
{
    if (segs.size() != 2 || segs[0] != "dev") return false;
    const std::string &leaf = segs[1];
    if (leaf == "null" || leaf == "fsevents" || leaf == "dtracehelper" ||
        leaf == "autofs_nowait" || leaf == "console" || leaf == "tty") {
        out.kind = SimResolvedPath::Kind::HostDevice;
        out.hostPath = "/dev/null";
        return true;
    }
    if (leaf == "zero") {
        out.kind = SimResolvedPath::Kind::HostDevice;
        out.hostPath = "/dev/zero";
        return true;
    }
    if (leaf == "random" || leaf == "urandom") {
        out.kind = SimResolvedPath::Kind::HostDevice;
        out.hostPath = "/dev/urandom";
        return true;
    }
    if (leaf.rfind("disk", 0) == 0 || leaf.rfind("rdisk", 0) == 0) {
        bool isRaw = false;
        uint32_t rdev = 0;
        uint8_t imgBuf[1024] {};
        if (hm_iokit_resolve_disk_node(leaf.c_str(), &isRaw, &rdev, imgBuf, sizeof(imgBuf))) {
            out.kind = SimResolvedPath::Kind::DiskNode;
            out.diskIsRaw = isRaw;
            out.diskRdev = rdev;
            out.hostPath = imgBuf[0] ? reinterpret_cast<const char *>(imgBuf) : "/dev/null";
            return true;
        }
    }
    return false;
}

uint32_t ResolveSimPathRoot(std::string root, std::string_view guestPath,
    bool followFinalSymlink, SimResolvedPath &out)
{
    if (root.empty()) return 2;
    // Hide stripped AccessibilityBundles (.axbundle) whose binaries live in stripped
    // dyld_shared_cache subcaches: loading them in SpringBoard causes 131+ subcache
    // faults followed by an infinite objc_msgSend loop in UIAccessibility.framework+0xd158
    // that permanently freezes SpringBoard's main thread. Keep BackBoard.axbundle visible
    // (included in ioscache) so backboardd loads AXBackBoardServer / AXEventTapManager
    // and delivers taps/drags to assistivetouchd.
    if (guestPath.find(".axbundle") != std::string_view::npos &&
        guestPath.find("BackBoard.axbundle") == std::string_view::npos) {
        return 2; // ENOENT
    }
    while (root.size() > 1 && root.back() == '/') root.pop_back();

    out = SimResolvedPath {};
    // Lock-free direct-mapped cache for immutable iOS system prefixes
    // (/System, /usr, /bin, /sbin).
    // Avoids host lstat() syscalls on repeated framework/bundle probes.
    if (guestPath.size() > 1 && guestPath[0] == '/') {
        std::string_view lookupGuest = guestPath;
        if (lookupGuest.size() > 1 && lookupGuest.back() == '/') {
            lookupGuest.remove_suffix(1);
        }
        if (hm::GlobalSysPathCache().Lookup(root, lookupGuest, out.hostPath, out.canonicalGuest)) {
            return 0;
        }
    }
    // Fast path: for clean absolute paths under canonical non-symlink prefixes
    // (/System/Library/, /private/, /usr/, /Applications/), a single lstat()
    // verifies that no ancestor is a HostBind or virtual symlink (which would
    // fail with ENOTDIR) and avoids 6-10 per-segment lstat() syscalls.
    if (guestPath.size() > 1 && guestPath[0] == '/' &&
        guestPath.find("//") == std::string::npos &&
        guestPath.find("/.") == std::string::npos &&
        (guestPath.rfind("/System/Library/", 0) == 0 ||
         guestPath.rfind("/private/", 0) == 0 ||
         guestPath.rfind("/usr/", 0) == 0 ||
         guestPath.rfind("/Applications/", 0) == 0)) {
        std::string fastHost;
        fastHost.reserve(root.size() + guestPath.size());
        fastHost.append(root);
        fastHost.append(guestPath);
        if (fastHost.size() > 1 && fastHost.back() == '/') {
            fastHost.pop_back();
        }
        struct stat fst {};
        if (lstat(fastHost.c_str(), &fst) == 0 && !S_ISLNK(fst.st_mode)) {
            bool isPlain = S_ISDIR(fst.st_mode);
            if (!isPlain && S_ISREG(fst.st_mode)) {
                std::string dummyTarget;
                isPlain = (InspectSimLinkAtFd(-1, fastHost.c_str(), fst, dummyTarget) == SimLinkKind::None);
            }
            if (isPlain) {
                out.hostPath = std::move(fastHost);
                out.canonicalGuest = guestPath;
                if (out.canonicalGuest.size() > 1 && out.canonicalGuest.back() == '/') {
                    out.canonicalGuest.pop_back();
                }
                hm::GlobalSysPathCache().Store(root, out.canonicalGuest, out.hostPath);
                return 0;
            }
        }
    }

    std::deque<std::string> pending;
    PushPathSegments(guestPath, pending, false);

    std::vector<std::string> canonical;
    size_t activeBindDepth = 0;
    std::string activeBindHost;

    auto buildHostForCanonical = [&]() -> std::string {
        if (activeBindDepth > 0 && canonical.size() >= activeBindDepth) {
            std::string h = activeBindHost;
            for (size_t idx = activeBindDepth; idx < canonical.size(); ++idx) {
                h.push_back('/');
                h.append(canonical[idx]);
            }
            return h;
        }
        return canonical.empty() ? root : (root + JoinCanonicalGuest(canonical));
    };

    unsigned symlinkHops = 0;
    while (!pending.empty()) {
        std::string seg = std::move(pending.front());
        pending.pop_front();
        if (seg.empty() || seg == ".") continue;
        if (seg == "..") {
            if (!canonical.empty()) canonical.pop_back();
            if (canonical.size() < activeBindDepth) {
                activeBindDepth = 0;
                activeBindHost.clear();
            }
            continue;
        }
        canonical.push_back(std::move(seg));
        const bool isFinal = pending.empty();

        // Short-circuit virtual `/dev/*` nodes before touching the host filesystem.
        if (isFinal && MatchSimDevNode(canonical, out)) {
            out.canonicalGuest = JoinCanonicalGuest(canonical);
            return 0;
        }

        const std::string candidateHost = buildHostForCanonical();
        struct stat st {};
        if (lstat(candidateHost.c_str(), &st) == 0) {
            std::string linkTarget;
            const SimLinkKind lk = InspectSimLinkAtFd(-1, candidateHost.c_str(), st, linkTarget);
            if (lk == SimLinkKind::HostBind) {
                // Transparent host mount bind (e.g. shared sysroot Fonts/cache-data.pack or installed guest .app)
                while (linkTarget.size() > 1 && linkTarget.back() == '/') linkTarget.pop_back();
                activeBindDepth = canonical.size();
                activeBindHost = std::move(linkTarget);
            } else if (lk == SimLinkKind::GuestSymlink) {
                if (!isFinal || followFinalSymlink) {
                    if (++symlinkHops > 32) return 62; // Darwin ELOOP
                    canonical.pop_back();
                    if (canonical.size() < activeBindDepth) {
                        activeBindDepth = 0;
                        activeBindHost.clear();
                    }
                    if (!linkTarget.empty() && linkTarget[0] == '/') {
                        canonical.clear();
                        activeBindDepth = 0;
                        activeBindHost.clear();
                    }
                    PushPathSegments(linkTarget, pending, true);
                } else {
                    out.isVirtualSymlink = !S_ISLNK(st.st_mode);
                    out.virtualSymlinkTarget = std::move(linkTarget);
                }
            }
        } else if (!isFinal && errno == ENOENT) {
            // Normalize remaining segments lexically so open(O_CREAT)/mkdir on
            // a missing path returns ENOENT cleanly at the syscall site.
            while (!pending.empty()) {
                std::string rem = std::move(pending.front());
                pending.pop_front();
                if (rem.empty() || rem == ".") continue;
                if (rem == "..") {
                    if (!canonical.empty()) canonical.pop_back();
                    if (canonical.size() < activeBindDepth) {
                        activeBindDepth = 0;
                        activeBindHost.clear();
                    }
                } else {
                    canonical.push_back(std::move(rem));
                }
            }
            break;
        }
    }

    out.canonicalGuest = JoinCanonicalGuest(canonical);
    {
        constexpr std::string_view kCcPrefix = "/System/Library/ControlCenter/Bundles";
        if (!g_ccBundlesExec.load(std::memory_order_acquire) &&
            (out.canonicalGuest == kCcPrefix ||
             (out.canonicalGuest.size() > kCcPrefix.size() &&
              out.canonicalGuest.compare(0, kCcPrefix.size(), kCcPrefix) == 0 &&
              out.canonicalGuest[kCcPrefix.size()] == '/'))) {
            return 2; // Darwin ENOENT: ControlCenter bundles not compiled into this ioscache
        }
    }
    if (MatchSimDevNode(canonical, out)) {
        return 0;
    }
    out.kind = SimResolvedPath::Kind::Normal;
    out.hostPath = buildHostForCanonical();
    return 0;
}

static bool TryFallbackCMCaptureModelPlist(const char *sysroot, std::string_view guestPath, SimResolvedPath &out)
{
    static constexpr std::string_view kPrefix = "/System/Library/PrivateFrameworks/CMCapture.framework/";
    if (guestPath.size() <= kPrefix.size()) return false;
    if (guestPath.substr(0, kPrefix.size()) != kPrefix) return false;
    std::string_view rest = guestPath.substr(kPrefix.size());
    const size_t slash = rest.find('/');
    const std::string_view model = (slash == std::string_view::npos) ? rest : rest.substr(0, slash);
    const std::string_view tail = (slash == std::string_view::npos) ? std::string_view{} : rest.substr(slash);
    // Match board/target model dirs like D27, D28, D74, D84, D94, J310 (3-5 alnum starting with D/J/N/V/K).
    if (model.size() < 3 || model.size() > 5) return false;
    const char c0 = model[0];
    if (c0 != 'D' && c0 != 'J' && c0 != 'N' && c0 != 'V' && c0 != 'K') return false;
    for (size_t i = 1; i < model.size(); ++i) {
        if (!std::isdigit(static_cast<unsigned char>(model[i]))) return false;
    }
    struct stat st {};
    if (lstat(out.hostPath.c_str(), &st) == 0) return false;
    static const char *const kFallbackModels[] = { "D28", "D27", "D74", "D84", "D94", "J310" };
    for (const char *m : kFallbackModels) {
        std::string cand = std::string(sysroot) + std::string(kPrefix) + m + std::string(tail);
        if (lstat(cand.c_str(), &st) == 0) {
            out.hostPath = std::move(cand);
            return true;
        }
    }
    return false;
}

uint32_t ResolveSimPath(const HmCacheImage *image, std::string_view guestPath,
    bool followFinalSymlink, SimResolvedPath &out)
{
    if (!image || !image->sysroot || !image->sysroot[0]) return 2;
    const uint32_t err = ResolveSimPathRoot(image->sysroot, guestPath, followFinalSymlink, out);
    if (err == 0) {
        TryFallbackCMCaptureModelPlist(image->sysroot, guestPath, out);
    }
    return err;
}

bool HasGuestPrefix(std::string_view path, std::string_view prefix)
{
    return path == prefix ||
        (path.size() > prefix.size() &&
         path.substr(0, prefix.size()) == prefix &&
         path[prefix.size()] == '/');
}

bool IsSimReadOnlyGuestPath(std::string_view canonicalGuest)
{
    return HasGuestPrefix(canonicalGuest, "/System") ||
        HasGuestPrefix(canonicalGuest, "/usr") ||
        HasGuestPrefix(canonicalGuest, "/bin") ||
        HasGuestPrefix(canonicalGuest, "/sbin");
}

bool IsSimMobileOwnedPath(std::string_view canonicalGuest)
{
    return HasGuestPrefix(canonicalGuest, "/private/var/mobile") ||
        HasGuestPrefix(canonicalGuest, "/var/mobile") ||
        HasGuestPrefix(canonicalGuest, "/private/var/containers") ||
        HasGuestPrefix(canonicalGuest, "/var/containers") ||
        HasGuestPrefix(canonicalGuest, "/Users/mobile");
}

bool IsSimLogdOwnedPath(std::string_view canonicalGuest)
{
    return HasGuestPrefix(canonicalGuest, "/private/var/db/diagnostics") ||
        HasGuestPrefix(canonicalGuest, "/var/db/diagnostics") ||
        HasGuestPrefix(canonicalGuest, "/private/var/db/uuidtext") ||
        HasGuestPrefix(canonicalGuest, "/var/db/uuidtext");
}

bool IsSimInstalldOwnedPath(std::string_view canonicalGuest)
{
    return HasGuestPrefix(canonicalGuest, "/private/var/installd") ||
        HasGuestPrefix(canonicalGuest, "/var/installd");
}

bool IsSimSecuritydOwnedPath(std::string_view canonicalGuest)
{
    return HasGuestPrefix(canonicalGuest, "/private/var/Keychains") ||
        HasGuestPrefix(canonicalGuest, "/var/Keychains") ||
        HasGuestPrefix(canonicalGuest, "/Library/Keychains");
}

std::string CanonicalGuestPathFromFd(const HmCacheImage *image, int fd)
{
    if (!image || !image->sysroot || !image->sysroot[0] || fd < 0) return "/";
    char linkPath[64] {};
    std::snprintf(linkPath, sizeof(linkPath), "/proc/self/fd/%d", fd);
    char target[4096] {};
    const ssize_t n = readlink(linkPath, target, sizeof(target) - 1);
    if (n <= 0) return "/";
    target[n] = '\0';
    std::string_view hostPath(target, static_cast<size_t>(n));
    std::string_view root(image->sysroot);
    while (root.size() > 1 && root.back() == '/') root.remove_suffix(1);
    if (hostPath == root) return "/";
    if (hostPath.size() > root.size() &&
        hostPath.substr(0, root.size()) == root &&
        hostPath[root.size()] == '/') {
        return std::string(hostPath.substr(root.size()));
    }
    return "/";
}

void FillDarwinStatSim(const struct stat &info, std::string_view canonicalGuest, uint8_t *output)
{
    std::memset(output, 0, 144);
    uint16_t mode = static_cast<uint16_t>(info.st_mode);
    const bool logdOwned = IsSimLogdOwnedPath(canonicalGuest);
    const bool installdOwned = !logdOwned && IsSimInstalldOwnedPath(canonicalGuest);
    const bool securitydOwned =
        !logdOwned && !installdOwned && IsSimSecuritydOwnedPath(canonicalGuest);
    const bool exactDiagnosticsRoot =
        canonicalGuest == "/private/var/db/diagnostics" ||
        canonicalGuest == "/var/db/diagnostics";
    if (exactDiagnosticsRoot && S_ISDIR(info.st_mode)) {
        // logd validates `/private/var/db/diagnostics` is owned by _logd (272:272)
        // with exact mode 0751; otherwise it calls uncompiled logd_helper and traps.
        mode = static_cast<uint16_t>((info.st_mode & S_IFMT) | 0751U);
    } else if ((logdOwned || installdOwned || securitydOwned) && S_ISDIR(info.st_mode)) {
        mode = static_cast<uint16_t>((info.st_mode & S_IFMT) | 0755U);
    } else if (mode & 0400) {
        mode |= 0044;
        if (S_ISDIR(info.st_mode) && (mode & 0100)) {
            mode |= 0011;
        }
    }
    const bool mobileOwned =
        !logdOwned && !installdOwned && !securitydOwned && IsSimMobileOwnedPath(canonicalGuest);
    if (!mobileOwned && !logdOwned && !installdOwned && !securitydOwned && !S_ISLNK(info.st_mode)) {
        // launchd strictly rejects LaunchDaemons/LaunchAgents/etc plists that are
        // group- or world-writable or not owned by root (uid 0).
        mode &= static_cast<uint16_t>(~0022U);
    }
    const uint32_t darwinUid = logdOwned
        ? 272U
        : (installdOwned ? 33U : (securitydOwned ? 64U : (mobileOwned ? 501U : 0U)));
    const uint32_t darwinGid = logdOwned
        ? 272U
        : (installdOwned ? 33U : (securitydOwned ? 64U : (mobileOwned ? 501U : 0U)));
    Store<uint32_t>(output, 0, static_cast<uint32_t>(info.st_dev));
    Store<uint16_t>(output, 4, mode);
    Store<uint16_t>(output, 6, static_cast<uint16_t>(info.st_nlink));
    Store<uint64_t>(output, 8, static_cast<uint64_t>(info.st_ino));
    Store<uint32_t>(output, 16, darwinUid);
    Store<uint32_t>(output, 20, darwinGid);
    Store<uint32_t>(output, 24, static_cast<uint32_t>(info.st_rdev));
    Store<int64_t>(output, 32, static_cast<int64_t>(info.st_atime));
    Store<int64_t>(output, 48, static_cast<int64_t>(info.st_mtime));
    Store<int64_t>(output, 64, static_cast<int64_t>(info.st_ctime));
    Store<int64_t>(output, 80, static_cast<int64_t>(info.st_ctime));
    Store<int64_t>(output, 96, static_cast<int64_t>(info.st_size));
    Store<int64_t>(output, 104, static_cast<int64_t>(info.st_blocks));
    Store<int32_t>(output, 112, static_cast<int32_t>(info.st_blksize));
}
}

extern "C" uint32_t hm_guest_open(const void *context, int32_t parent, const uint8_t *bytes, size_t length,
    uint32_t flags, uint32_t mode, int32_t *descriptor)
{
    const auto *image = static_cast<const HmCacheImage *>(context);
    char path[1024] {};
    if (length >= sizeof(path)) return 63;
    if (!descriptor || !bytes || std::memchr(bytes, 0, length)) return 22;
    if (!length) return 2;
    if (length) std::memcpy(path, bytes, length);
    if (!image || !image->executable) return 2;
    if (image->fullSimulatorRoot) {
        if ((flags & 3U) == 3U) return 22; // EINVAL
        if (const int camKind = CameraStreamKindForPath(path); camKind != 0) {
            const int fd = (camKind == 8)
                ? hm_camera_open_encoder(static_cast<int>(flags))
                : hm_camera_open_stream(camKind, static_cast<int>(flags));
            if (fd < 0) return DarwinError(errno ? errno : ENODEV);
            *descriptor = fd;
            return 0;
        }
        if (!std::strcmp(path, "/dev/harmonios-hci-in") || !std::strcmp(path, "/dev/harmonios-hci-out")) {
            const bool isCommands = !std::strcmp(path, "/dev/harmonios-hci-in");
            const int fd = hm_bt_hci_open_endpoint(isCommands, static_cast<int>(flags));
            if (fd < 0) return DarwinError(errno ? errno : ENXIO);
            *descriptor = fd;
            return 0;
        }
        if (!std::strncmp(path, "/dev/", 5) &&
            std::strcmp(path, "/dev/null") && std::strcmp(path, "/dev/urandom") && std::strcmp(path, "/dev/random")) {
            char msg[192];
            std::snprintf(msg, sizeof(msg), "[BT_DEV] sim_open path=%.140s flags=0x%x", path, flags);
            hm_hw_log_str(msg);
        }
        if (!std::strstr(path, ".bundle") && !std::strstr(path, "Logging/Subsystems") &&
            (std::strstr(path, "SystemConfiguration") || std::strstr(path, "syscfg") ||
             std::strstr(path, "bluetooth") || std::strstr(path, "MobileBluetooth") ||
             std::strstr(path, "com.apple.wifi"))) {
            static std::atomic<int> sSimRadioCnt{0};
            if (sSimRadioCnt.fetch_add(1, std::memory_order_relaxed) < 80) {
                char msg[256];
                std::snprintf(msg, sizeof(msg), "[GF_RADIO] sim_open path=%.200s flags=0x%x", path, flags);
                hm_hw_log_str(msg);
            }
        }
        const bool isKeychain =
            std::string_view(path, length).find("Keychains") != std::string_view::npos;
        static std::atomic<int> kKeychainLogCount {0};
        auto logKeychain = [&](uint32_t rErr, const char *canon, const char *hostP, uint32_t outErr) {
            if (!isKeychain || outErr == 0 || outErr == 21) return;
            if (kKeychainLogCount.load(std::memory_order_relaxed) >= 8) return;
            if (kKeychainLogCount.fetch_add(1, std::memory_order_relaxed) >= 8) return;
#if defined(__OHOS__)
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                "SimKeychainOpen: guest=%{public}s flags=0x%{public}x rErr=%{public}u canon=%{public}s host=%{public}s err=%{public}u",
                path, flags, rErr, canon, hostP, outErr);
#else
            std::fprintf(stderr,
                "SimKeychainOpen: guest=%s flags=0x%x rErr=%u canon=%s host=%s err=%u\n",
                path, flags, rErr, canon, hostP, outErr);
#endif
        };
        const bool wantsWrite = (flags & 3U) != 0 || (flags & (0x0200U | 0x0400U)) != 0;
        const bool openSymlink = (flags & 0x00200000U) != 0; // Darwin O_SYMLINK
        const bool noFollow = openSymlink || (flags & (0x0100U | 0x20000000U)) != 0 ||
            ((flags & (0x0200U | 0x0800U)) == (0x0200U | 0x0800U));
        SimResolvedPath resolved {};
        if (const uint32_t rErr = ResolveSimPath(image, std::string_view(path, length), !noFollow, resolved)) {
            logKeychain(rErr, "", "", rErr);
            return rErr;
        }
        if (resolved.isVirtualSymlink && !openSymlink) {
            logKeychain(0, resolved.canonicalGuest.c_str(), resolved.hostPath.c_str(), 62);
            return 62; // Darwin ELOOP for O_NOFOLLOW on virtual symlink
        }
        if (resolved.kind == SimResolvedPath::Kind::Normal && wantsWrite &&
            IsSimReadOnlyGuestPath(resolved.canonicalGuest)) {
            logKeychain(0, resolved.canonicalGuest.c_str(), resolved.hostPath.c_str(), 30);
            return 30; // Darwin EROFS
        }
        int native = O_CLOEXEC;
        if (openSymlink) {
#if defined(O_PATH)
            native |= O_PATH | O_NOFOLLOW;
#else
            native |= O_RDONLY | O_NOFOLLOW;
#endif
        } else {
            if (resolved.kind == SimResolvedPath::Kind::DiskNode && (flags & 3U) != 0 &&
                resolved.hostPath == "/dev/null") {
                native |= (flags & 3U) == 1 ? O_WRONLY : O_RDWR;
            } else {
                native |= (flags & 3U) == 1 ? O_WRONLY : (flags & 3U) == 2 ? O_RDWR : O_RDONLY;
            }
            if (flags & 0x0004U) native |= O_NONBLOCK;
            if (flags & 0x0008U) native |= O_APPEND;
            if (noFollow && resolved.kind == SimResolvedPath::Kind::Normal) native |= O_NOFOLLOW;
            if (resolved.kind == SimResolvedPath::Kind::Normal) {
                if (flags & 0x0200U) native |= O_CREAT;
                if (flags & 0x0400U) native |= O_TRUNC;
                if (flags & 0x0800U) native |= O_EXCL;
                if (flags & 0x00100000U) native |= O_DIRECTORY;
            }
        }
        mode_t hostMode = static_cast<mode_t>(mode & 07777U);
        if ((native & O_CREAT) && (hostMode & 0600) == 0) hostMode |= 0600;
        const bool hasPack = image->sysroot && hm_rootfs_pack_ensure_mounted(image->sysroot);
        // When `rootfs.pack` is mounted and opening a directory read-only, prefer a
        // merged pack+host directory descriptor so `readdir` sees both upperdir and lowerdir.
        if (hasPack && !wantsWrite && resolved.kind == SimResolvedPath::Kind::Normal && !openSymlink) {
            struct stat hst {};
            const bool hostExists = (stat(resolved.hostPath.c_str(), &hst) == 0);
            if (hostExists && S_ISDIR(hst.st_mode)) {
                int32_t packFd = -1;
                if (hm_rootfs_pack_open(
                        image->sysroot, resolved.canonicalGuest, flags,
                        resolved.hostPath.c_str(), &packFd) == 0) {
                    *descriptor = packFd;
                    return 0;
                }
            } else if (!hostExists) {
                int32_t packFd = -1;
                const uint32_t pErr = hm_rootfs_pack_open(
                    image->sysroot, resolved.canonicalGuest, flags, nullptr, &packFd);
                if (pErr == 0) {
                    *descriptor = packFd;
                    return 0;
                }
            }
        } else if (hasPack && wantsWrite && resolved.kind == SimResolvedPath::Kind::Normal) {
            struct stat hst {};
            if (stat(resolved.hostPath.c_str(), &hst) != 0) {
                (void)hm_rootfs_pack_materialize(
                    image->sysroot, resolved.canonicalGuest, resolved.hostPath);
            }
        }
        const int fd = open(resolved.hostPath.c_str(), native, hostMode);
        if (fd < 0) {
            const int err = errno;
            const uint32_t dErr = (err == ELOOP && (flags & 0x0100U)) ? 62U : DarwinError(err);
            logKeychain(0, resolved.canonicalGuest.c_str(), resolved.hostPath.c_str(), dErr);
            return dErr;
        }
        if (!openSymlink && (flags & 0x0030U) != 0) {
            int lockOp = (flags & 0x0020U) ? LOCK_EX : LOCK_SH;
            if (flags & 0x0004U) lockOp |= LOCK_NB;
            if (flock(fd, lockOp) != 0) {
                const int lerr = errno;
                const uint32_t dErr = DarwinError(lerr);
                close(fd);
                logKeychain(0, resolved.canonicalGuest.c_str(), resolved.hostPath.c_str(), dErr);
                return dErr;
            }
        }
        logKeychain(0, resolved.canonicalGuest.c_str(), resolved.hostPath.c_str(), 0);
        *descriptor = fd;
        return 0;
    }
    if (parent >= 0) {
        struct stat info {};
        if (fstat(parent, &info)) return DarwinError(errno);
        if (!S_ISDIR(info.st_mode)) return 20;
    }
    if (const char *relative = DataRelative(image, path)) {
        constexpr uint32_t commonFlags = 0x29528134U;
        constexpr uint32_t mutationFlags = 0x00000e0bU;
        if ((flags & ~(commonFlags | mutationFlags)) || (flags & 3) == 3) {
#if defined(__OHOS__)
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                "[data-open-reject] %{public}s flags=0x%{public}x", path, flags);
#endif
            return 45;
        }
        if (relative[strspn(relative, "/")] == '\0' && (flags & mutationFlags)) return 21;
        int native = O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
        native |= (flags & 3) == 1 ? O_WRONLY : (flags & 3) == 2 ? O_RDWR : O_RDONLY;
        if (flags & 0x0008) native |= O_APPEND;
        if (flags & 0x0200) native |= O_CREAT;
        if (flags & 0x0400) native |= O_TRUNC;
        if (flags & 0x0800) native |= O_EXCL;
        if (flags & 0x00100000) native |= O_DIRECTORY;
        const uint32_t openErr = OpenBelow(image->dataRoot.c_str(), relative, native, descriptor, mode & 0700);
        if (openErr == 13 && (flags & 0x0100U) == 0) {
            static thread_local int symlinkDepth = 0;
            if (symlinkDepth < 8) {
                std::string resolved;
                if (ResolveDataSymlink(image, path, relative, resolved)) {
                    ++symlinkDepth;
                    const uint32_t targetErr = hm_guest_open(
                        context, -1, reinterpret_cast<const uint8_t *>(resolved.data()),
                        resolved.size(), flags, mode, descriptor);
                    --symlinkDepth;
                    return targetErr;
                }
            }
        }
        if (openErr && (flags & mutationFlags)) {
#if defined(__OHOS__)
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                "[data-open-err] %{public}s flags=0x%{public}x mode=0%{public}o -> err=%{public}u",
                path, flags, mode, openErr);
#endif
        } else if (openErr && (std::strstr(path, "prop") || std::strstr(path, "res_output"))) {
#if defined(__OHOS__)
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                "[data-open-miss] %{public}s flags=0x%{public}x -> err=%{public}u",
                path, flags, openErr);
#endif
        }
        return openErr;
    }
    // O_CLOEXEC, O_CLOFORK, O_NOFOLLOW_ANY, O_DIRECTORY, O_NOFOLLOW, O_NONBLOCK,
    // O_EVTONLY, O_NOCTTY, O_DSYNC and advisory lock flags are compatible with
    // this read-only, confined mount.
    if (flags & ~0x29528134U) {
#if defined(__OHOS__)
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
            "[ro-open-reject] %{public}s flags=0x%{public}x", path, flags);
#endif
        return 45;
    }
    int nativeFlags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW;
    if (flags & 0x00100000U) nativeFlags |= O_DIRECTORY;
    int fd = -1;
    const uint32_t error = OpenConfined(image, path, nativeFlags, &fd);
    static std::atomic<uint32_t> sOpenAttemptLogs {0};
    if (sOpenAttemptLogs.load(std::memory_order_relaxed) < 64 &&
        sOpenAttemptLogs.fetch_add(1, std::memory_order_relaxed) < 64) {
        const char tag[] = "[open-attempt] ";
        hm_guest_console(context, 2, reinterpret_cast<const uint8_t *>(tag), sizeof(tag) - 1);
        hm_guest_console(context, 2, reinterpret_cast<const uint8_t *>(path), std::strlen(path));
        char errBuf[32];
        int errLen = snprintf(errBuf, sizeof(errBuf), " -> err=%u\n", error);
        hm_guest_console(context, 2, reinterpret_cast<const uint8_t *>(errBuf), errLen);
    }
    if (error) {
        return error;
    }
    *descriptor = fd;
    return 0;
}

extern "C" uint32_t hm_guest_close(const void *, int32_t descriptor)
{
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_close(descriptor);
    }
    return close(descriptor) ? DarwinError(errno) : 0;
}

extern "C" uint32_t hm_guest_duplicate(const void *, int32_t descriptor, int32_t *output)
{
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_dup(descriptor, output);
    }
    const int fd = fcntl(descriptor, F_DUPFD_CLOEXEC, 0);
    if (fd < 0) return DarwinError(errno);
    *output = fd;
    return 0;
}

extern "C" uint32_t hm_guest_file_stat(const void *context, int32_t parent,
    const uint8_t *bytes, size_t length, uint32_t flags, uint8_t *output, size_t outputSize)
{
    const auto *image = static_cast<const HmCacheImage *>(context);
    if (!output || outputSize < 144) return 14;
    if (image && image->fullSimulatorRoot) {
        if (flags & ~1U) return 22;
        struct stat info {};
        if (!bytes || length == 0) {
            if (parent < 0) return 9;
            if (hm_rootfs_pack_is_fd(parent)) {
                std::string guestPath;
                if (const uint32_t pErr = hm_rootfs_pack_fstat(parent, info, guestPath)) {
                    return pErr;
                }
                FillDarwinStatSim(info, guestPath, output);
                return 0;
            }
            if (fstat(parent, &info)) return DarwinError(errno);
            const std::string guestPath = CanonicalGuestPathFromFd(image, parent);
            FillDarwinStatSim(info, guestPath, output);
            return 0;
        }
        if (length >= 1024) return 63;
        std::string_view sv(reinterpret_cast<const char *>(bytes), length);
        if (CameraStreamKindForPath(sv) != 0) {
            std::memset(&info, 0, sizeof(info));
            info.st_mode = static_cast<mode_t>(S_IFCHR | 0666);
            info.st_nlink = 1;
            info.st_blksize = 4096;
            FillDarwinStatSim(info, std::string(sv), output);
            return 0;
        }
        if (sv == "/dev/harmonios-hci-in" || sv == "/dev/harmonios-hci-out") {
            std::memset(&info, 0, sizeof(info));
            info.st_mode = static_cast<mode_t>(S_IFCHR | 0666);
            info.st_nlink = 1;
            info.st_blksize = 4096;
            FillDarwinStatSim(info, std::string(sv), output);
            return 0;
        }
        if (sv.size() >= 5 && sv.substr(0, 5) == "/dev/" &&
            sv != "/dev/null" && sv != "/dev/urandom" && sv != "/dev/random" &&
            sv != "/dev/console" && sv != "/dev/oslog" && sv != "/dev/fsevents") {
            char msg[192];
            std::snprintf(msg, sizeof(msg), "[BT_DEV] sim_stat path=%.*s",
                static_cast<int>(sv.size()), sv.data());
            hm_hw_log_str(msg);
        }
        SimResolvedPath resolved {};
        const bool followFinal = (flags & 1U) == 0;
        if (const uint32_t rErr = ResolveSimPath(
                image, std::string_view(reinterpret_cast<const char *>(bytes), length),
                followFinal, resolved)) {
            return rErr;
        }
        if (resolved.kind == SimResolvedPath::Kind::DiskNode) {
            std::memset(&info, 0, sizeof(info));
            if (resolved.hostPath != "/dev/null") {
                (void)stat(resolved.hostPath.c_str(), &info);
            }
            info.st_mode = static_cast<mode_t>((resolved.diskIsRaw ? S_IFCHR : S_IFBLK) | 0660);
            info.st_nlink = 1;
            info.st_rdev = resolved.diskRdev;
            info.st_blksize = 4096;
            FillDarwinStatSim(info, resolved.canonicalGuest, output);
            return 0;
        }
        const int rc = followFinal
            ? stat(resolved.hostPath.c_str(), &info)
            : lstat(resolved.hostPath.c_str(), &info);
        if (rc != 0) {
            if (errno == ENOENT && image->sysroot && hm_rootfs_pack_ensure_mounted(image->sysroot)) {
                std::string packCanon;
                if (hm_rootfs_pack_stat(image->sysroot, resolved.canonicalGuest, followFinal, info, packCanon) == 0) {
                    FillDarwinStatSim(info, packCanon, output);
                    return 0;
                }
            }
            return DarwinError(errno);
        }
        if (!followFinal && resolved.isVirtualSymlink) {
            info.st_mode = static_cast<mode_t>(S_IFLNK | 0777);
            info.st_size = static_cast<off_t>(resolved.virtualSymlinkTarget.size());
        }
        FillDarwinStatSim(info, resolved.canonicalGuest, output);
        return 0;
    }
    if (flags) return 22;
    struct stat info {};
    if (!bytes || length == 0) {
        if (parent < 0) return 9;
        return fstat(parent, &info) ? DarwinError(errno) : (FillDarwinStat(info, output), 0);
    }
    if (length >= 1024 || !image || !image->executable) return length >= 1024 ? 63 : 2;
    char guest[1024] {};
    std::memcpy(guest, bytes, length);
    int descriptor = -1;
#if defined(O_PATH)
    const int statOpenFlags = O_PATH | O_CLOEXEC | O_NOFOLLOW;
#else
    const int statOpenFlags = O_RDONLY | O_CLOEXEC | O_NOFOLLOW;
#endif
    uint32_t error = OpenConfined(image, guest, statOpenFlags, &descriptor);
    bool gotStat = false;
    if (!error) {
        const int result = fstat(descriptor, &info);
        const int statError = errno;
        close(descriptor);
        descriptor = -1;
        if (result) return DarwinError(statError);
        if (S_ISLNK(info.st_mode)) {
            error = 13;
        } else {
            gotStat = true;
        }
    }
    if (error == 13) {
        if (const char *relative = DataRelative(image, guest)) {
            static thread_local int statSymlinkDepth = 0;
            if (statSymlinkDepth < 8) {
                std::string resolved;
                if (ResolveDataSymlink(image, guest, relative, resolved)) {
                    ++statSymlinkDepth;
                    const uint32_t targetErr = hm_guest_file_stat(
                        context, -1, reinterpret_cast<const uint8_t *>(resolved.data()),
                        resolved.size(), flags, output, outputSize);
                    --statSymlinkDepth;
                    return targetErr;
                }
            }
        }
    }

    if (error || !gotStat) return error ? error : 13;
    FillDarwinStat(info, output);
    return 0;
}

extern "C" uint32_t hm_guest_file_read(const void *, int32_t descriptor,
    uint8_t *output, size_t size, int64_t offset, size_t *count)
{
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_read(descriptor, output, size, offset, count);
    }
    if (!count || (!output && size)) return 14;
    if (offset < -1) return 22;
    const ssize_t result = offset == -1 ? read(descriptor, output, size) :
        pread(descriptor, output, size, static_cast<off_t>(offset));
    if (result < 0) return DarwinError(errno);
    *count = static_cast<size_t>(result);
    return 0;
}

extern "C" uint32_t hm_guest_file_read_into(const void *context, int32_t descriptor,
    uint64_t address, size_t size, int64_t offset, size_t *count)
{
    if (!count || (!address && size)) return 14;
    if (offset < -1) return 22;
    if (size > (1u << 30)) return 22;
    // A guest buffer may end inside a mapping or cover a range that the
    // guest view cannot write as one block. Darwin read() reports the bytes
    // it could store and stops there, so shorten the request instead of
    // failing the call.
    while (size && !hm_guest_range_writable(context, address, size)) {
        size /= 2;
    }
    if (!size) return 14;
    auto *output = reinterpret_cast<uint8_t *>(address);
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_read(descriptor, output, size, offset, count);
    }
    const ssize_t result = offset == -1 ? read(descriptor, output, size) :
        pread(descriptor, output, size, static_cast<off_t>(offset));
    if (result < 0) return DarwinError(errno);
    *count = static_cast<size_t>(result);
    return 0;
}

extern "C" uint32_t hm_guest_file_write(const void *, int32_t descriptor,
    const uint8_t *input, size_t size, int64_t offset, size_t *count)
{
    if (hm_rootfs_pack_is_fd(descriptor)) return 30; // EROFS
    if (!count || (!input && size)) return 14;
    if (offset < -1) return 22;
    const ssize_t result = offset == -1 ? write(descriptor, input, size) :
        pwrite(descriptor, input, size, static_cast<off_t>(offset));
    if (result < 0) return DarwinError(errno);
    *count = static_cast<size_t>(result);
    return 0;
}

extern "C" uint32_t hm_guest_file_sync(const void *context, int32_t descriptor)
{
    if (hm_rootfs_pack_is_fd(descriptor)) return 0;
    const auto *image = static_cast<const HmCacheImage *>(context);
    if (image && image->fullSimulatorRoot) {
        // Validate descriptor without blocking on F2FS/UFS write barriers:
        // Linux page cache guarantees immediate read-after-write visibility
        // across all virtual processes and flushes asynchronously to disk.
        if (descriptor < 0 || fcntl(descriptor, F_GETFD) < 0) {
            return DarwinError(errno);
        }
        return 0;
    }
    return fsync(descriptor) ? DarwinError(errno) : 0;
}

extern "C" uint32_t hm_guest_file_truncate(const void *, int32_t descriptor, uint64_t length)
{
    if (length > static_cast<uint64_t>(INT64_MAX)) return 22;
    return ftruncate(descriptor, static_cast<off_t>(length)) ? DarwinError(errno) : 0;
}

extern "C" uint32_t hm_guest_file_mutate(const void *context, uint32_t operation,
    const uint8_t *from, size_t fromSize, const uint8_t *to, size_t toSize, uint32_t argument)
{
    if (!from || !fromSize || fromSize >= 1024 || std::memchr(from, 0, fromSize) ||
        toSize >= 1024 || (toSize && (!to || std::memchr(to, 0, toSize)))) return 22;
    const auto *image = static_cast<const HmCacheImage *>(context);
    const std::string source(reinterpret_cast<const char *>(from), fromSize);
    if (image && image->fullSimulatorRoot) {
        SimResolvedPath srcResolved {};
        if (const uint32_t rErr = ResolveSimPath(image, source, operation == 33, srcResolved)) {
            return rErr;
        }
        if (srcResolved.kind != SimResolvedPath::Kind::Normal) return 13;
        if (IsSimReadOnlyGuestPath(srcResolved.canonicalGuest)) return 30; // EROFS
        if (operation == 33) return 0;
        hm::GlobalSysPathCache().InvalidateIfCacheable(srcResolved.canonicalGuest);
        if (operation == 136) {
            mode_t m = static_cast<mode_t>(argument & 07777U);
            if ((m & 0700) == 0) m |= 0700;
            return mkdir(srcResolved.hostPath.c_str(), m) ? DarwinError(errno) : 0;
        }
        if (operation == 57 && toSize) {
            const std::string target(reinterpret_cast<const char *>(to), toSize);
            return hm_sim_create_symlink(srcResolved.hostPath.c_str(), target.c_str(), false)
                ? DarwinError(errno) : 0;
        }
        if (operation == 9 && toSize) {
            const std::string existing(reinterpret_cast<const char *>(to), toSize);
            SimResolvedPath dstResolved {};
            if (const uint32_t dErr = ResolveSimPath(image, existing, false, dstResolved)) return dErr;
            if (dstResolved.kind != SimResolvedPath::Kind::Normal) return 18;
            return link(dstResolved.hostPath.c_str(), srcResolved.hostPath.c_str())
                ? DarwinError(errno) : 0;
        }
        if (operation == 10 && !(argument & ~0x80U)) {
            const int rc = argument
                ? rmdir(srcResolved.hostPath.c_str())
                : unlink(srcResolved.hostPath.c_str());
            return rc ? DarwinError(errno) : 0;
        }
        if (operation == 128 && toSize) {
            const std::string destination(reinterpret_cast<const char *>(to), toSize);
            SimResolvedPath dstResolved {};
            if (const uint32_t dErr = ResolveSimPath(image, destination, false, dstResolved)) return dErr;
            if (dstResolved.kind != SimResolvedPath::Kind::Normal) return 13;
            if (IsSimReadOnlyGuestPath(dstResolved.canonicalGuest)) return 30;
            hm::GlobalSysPathCache().InvalidateIfCacheable(dstResolved.canonicalGuest);
            if (argument & 0x2U) {
#ifdef SYS_renameat2
                if (syscall(SYS_renameat2, AT_FDCWD, srcResolved.hostPath.c_str(),
                        AT_FDCWD, dstResolved.hostPath.c_str(), 2U) == 0) {
                    return 0;
                }
#endif
                static std::atomic<uint64_t> simSwapSeq {0};
                const std::string tmpPath = dstResolved.hostPath + ".hm_swap_" +
                    std::to_string(simSwapSeq.fetch_add(1, std::memory_order_relaxed));
                if (rename(dstResolved.hostPath.c_str(), tmpPath.c_str()) != 0) return DarwinError(errno);
                if (rename(srcResolved.hostPath.c_str(), dstResolved.hostPath.c_str()) != 0) {
                    const int err = errno;
                    (void)rename(tmpPath.c_str(), dstResolved.hostPath.c_str());
                    return DarwinError(err);
                }
                if (rename(tmpPath.c_str(), srcResolved.hostPath.c_str()) != 0) return DarwinError(errno);
                return 0;
            }
            if (argument & 0x4U) {
                struct stat dstSt {};
                if (lstat(dstResolved.hostPath.c_str(), &dstSt) == 0) return 17; // EEXIST
            }
            return rename(srcResolved.hostPath.c_str(), dstResolved.hostPath.c_str())
                ? DarwinError(errno) : 0;
        }
        return 22;
    }
    const char *sourceRelative = DataRelative(image, source.c_str());
    if (!sourceRelative) return 13;
    if (operation == 33) return 0; // Rust has already verified existence through confined stat.

    int sourceParent = -1;
    std::string sourceLeaf;
    if (const auto error = OpenDataParent(*image, sourceRelative, sourceParent, sourceLeaf)) return error;
    uint32_t result = 22;
    if (operation == 136) {
        result = mkdirat(sourceParent, sourceLeaf.c_str(), argument & 0700) ? DarwinError(errno) : 0;
    } else if (operation == 57 && toSize) {
        const std::string target(reinterpret_cast<const char *>(to), toSize);
        result = symlinkat(target.c_str(), sourceParent, sourceLeaf.c_str()) ? DarwinError(errno) : 0;
    } else if (operation == 9 && toSize) {
        const std::string existing(reinterpret_cast<const char *>(to), toSize);
        if (const char *existingRelative = DataRelative(image, existing.c_str())) {
            int existingParent = -1;
            std::string existingLeaf;
            result = OpenDataParent(*image, existingRelative, existingParent, existingLeaf);
            if (!result) {
                result = linkat(existingParent, existingLeaf.c_str(), sourceParent,
                    sourceLeaf.c_str(), 0) ? DarwinError(errno) : 0;
                close(existingParent);
            }
        } else {
            result = 18; // Darwin EXDEV
        }
    } else if (operation == 10 && !(argument & ~0x80U)) {
        result = unlinkat(sourceParent, sourceLeaf.c_str(), argument ? AT_REMOVEDIR : 0) ? DarwinError(errno) : 0;
    } else if (operation == 128 && toSize) {
        const std::string destination(reinterpret_cast<const char *>(to), toSize);
        if (const char *destinationRelative = DataRelative(image, destination.c_str())) {
            int destinationParent = -1;
            std::string destinationLeaf;
            result = OpenDataParent(*image, destinationRelative, destinationParent, destinationLeaf);
            if (!result) {
                if (argument & 0x2U) {
                    // Darwin RENAME_SWAP: atomically exchange source and destination.
                    // Try Linux renameat2(RENAME_EXCHANGE=2) first, fallback to 3-step swap.
#ifdef SYS_renameat2
                    if (syscall(SYS_renameat2, sourceParent, sourceLeaf.c_str(),
                            destinationParent, destinationLeaf.c_str(), 2U) == 0) {
                        result = 0;
                    } else
#endif
                    {
                        static std::atomic<uint64_t> swapSeq {0};
                        const std::string tmpLeaf = ".hm_swap_" +
                            std::to_string(swapSeq.fetch_add(1, std::memory_order_relaxed));
                        if (renameat(destinationParent, destinationLeaf.c_str(),
                                destinationParent, tmpLeaf.c_str()) != 0) {
                            result = DarwinError(errno);
                        } else if (renameat(sourceParent, sourceLeaf.c_str(),
                                destinationParent, destinationLeaf.c_str()) != 0) {
                            result = DarwinError(errno);
                            (void)renameat(destinationParent, tmpLeaf.c_str(),
                                destinationParent, destinationLeaf.c_str());
                        } else if (renameat(destinationParent, tmpLeaf.c_str(),
                                sourceParent, sourceLeaf.c_str()) != 0) {
                            result = DarwinError(errno);
                        } else {
                            result = 0;
                        }
                    }
                } else if (argument & 0x4U) {
                    // Darwin RENAME_EXCL: fail with EEXIST if destination already exists.
                    struct stat dstSt {};
                    if (fstatat(destinationParent, destinationLeaf.c_str(), &dstSt, AT_SYMLINK_NOFOLLOW) == 0) {
                        result = 17; // EEXIST
                    } else {
                        result = renameat(sourceParent, sourceLeaf.c_str(), destinationParent,
                            destinationLeaf.c_str()) ? DarwinError(errno) : 0;
                    }
                } else {
                    result = renameat(sourceParent, sourceLeaf.c_str(), destinationParent,
                        destinationLeaf.c_str()) ? DarwinError(errno) : 0;
                }
                close(destinationParent);
            }
        } else {
            result = 13;
        }
    }
    close(sourceParent);
    if (!result && ((operation == 10 && argument != 0) || operation == 128)) {
        // Directory removal (rmdir) or rename can relocate cached parent dirs.
        GetParentDirCache().InvalidateAll();
    }
    if (result) {
#if defined(__OHOS__)
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
            "[data-mutate-err] op=%{public}u from=%{public}s arg=0x%{public}x -> err=%{public}u",
            operation, source.c_str(), argument, result);
#endif
    }
    return result;
}

extern "C" uint32_t hm_guest_file_readlink(const void *context, const uint8_t *path, size_t pathSize,
    uint8_t *output, size_t capacity, size_t *count)
{
    if (!path || !pathSize || pathSize >= 1024 || std::memchr(path, 0, pathSize) || !output || !count) {
        return 22;
    }
    const auto *image = static_cast<const HmCacheImage *>(context);
    const std::string guest(reinterpret_cast<const char *>(path), pathSize);
    if (image && image->fullSimulatorRoot) {
        SimResolvedPath resolved {};
        if (const uint32_t rErr = ResolveSimPath(image, guest, false, resolved)) return rErr;
        if (resolved.kind != SimResolvedPath::Kind::Normal) return 22;
        if (resolved.isVirtualSymlink) {
            const size_t copyLen = std::min(capacity, resolved.virtualSymlinkTarget.size());
            if (copyLen > 0) {
                std::memcpy(output, resolved.virtualSymlinkTarget.data(), copyLen);
            }
            *count = copyLen;
            return 0;
        }
        const ssize_t n = readlink(resolved.hostPath.c_str(), reinterpret_cast<char *>(output), capacity);
        if (n < 0) {
            if (errno == ENOENT && image->sysroot && hm_rootfs_pack_ensure_mounted(image->sysroot)) {
                std::string target;
                const uint32_t pErr = hm_rootfs_pack_readlink(image->sysroot, resolved.canonicalGuest, target);
                if (pErr == 0) {
                    const size_t copyLen = std::min(capacity, target.size());
                    if (copyLen > 0) std::memcpy(output, target.data(), copyLen);
                    *count = copyLen;
                    return 0;
                }
                return pErr;
            }
            return DarwinError(errno);
        }
        *count = static_cast<size_t>(n);
        return 0;
    }
    const char *relative = DataRelative(image, guest.c_str());
    if (!relative) return 22; // EINVAL (not a symlink)
    int parent = -1;
    std::string leaf;
    if (const auto error = OpenDataParent(*image, relative, parent, leaf)) return error;
    const ssize_t n = readlinkat(parent, leaf.c_str(), reinterpret_cast<char *>(output), capacity);
    const int err = errno;
    close(parent);
    if (n < 0) return DarwinError(err);
    *count = static_cast<size_t>(n);
    return 0;
}

extern "C" uint32_t hm_guest_file_seek(const void *, int32_t descriptor,
    int64_t offset, uint32_t whence, int64_t *position)
{
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_seek(descriptor, offset, whence, position);
    }
    if (!position) return 14;
    if (whence > 2) return 22;
    const off_t result = lseek(descriptor, static_cast<off_t>(offset), static_cast<int>(whence));
    if (result < 0) return DarwinError(errno);
    *position = static_cast<int64_t>(result);
    return 0;
}

extern "C" uint32_t hm_convert_linux_dirents(const uint8_t *input, size_t inputSize,
    uint8_t *output, size_t capacity, size_t *count, int64_t *cookie)
{
    *count = 0;
    for (size_t at = 0; at < inputSize;) {
        if (inputSize - at < 20) return 5;
        uint16_t length;
        std::memcpy(&length, input + at + 16, 2);
        if (length < 20 || length > inputSize - at) return 5;
        const auto *name = input + at + 19;
        const auto *end = static_cast<const uint8_t *>(std::memchr(name, 0, length - 19));
        if (!end || end - name > 1023) return 5;
        const size_t nameSize = end - name;
        // XNU DIRENT64_LEN includes the structure's tail padding.
        const size_t recordSize = (25 + nameSize + 7) & ~size_t(7);
        if (recordSize > capacity - *count) return *count ? 0 : 22;
        uint64_t inode;
        int64_t next;
        std::memcpy(&inode, input + at, 8);
        std::memcpy(&next, input + at + 8, 8);
        uint8_t *entry = output + *count;
        std::memset(entry, 0, recordSize);
        Store<uint64_t>(entry, 0, inode);
        Store<int64_t>(entry, 8, next);
        Store<uint16_t>(entry, 16, static_cast<uint16_t>(recordSize));
        Store<uint16_t>(entry, 18, static_cast<uint16_t>(nameSize));
        entry[20] = input[at + 18];
        std::memcpy(entry + 21, name, nameSize);
        *cookie = next;
        *count += recordSize;
        at += length;
    }
    return 0;
}

extern "C" uint32_t hm_guest_read_directory(const void *context, int32_t descriptor,
    uint8_t *output, size_t size, size_t *count, int64_t *position)
{
    if (hm_rootfs_pack_is_fd(descriptor)) {
        return hm_rootfs_pack_readdir(descriptor, output, size, count, position);
    }
    const auto *image = static_cast<const HmCacheImage *>(context);
    const bool isSim = image && image->fullSimulatorRoot;
    (void)isSim;
    if (!count || !position || (!output && size)) return 14;
    if (size < 32) return 22;
    struct stat info {};
    if (fstat(descriptor, &info)) return DarwinError(errno);
    if (!S_ISDIR(info.st_mode)) return 20;
#if defined(__APPLE__)
    off_t base = 0;
    const auto result = __getdirentries64(descriptor, reinterpret_cast<char *>(output), size, &base);
    if (result < 0) return DarwinError(errno);
    *count = static_cast<size_t>(result);
    *position = base;
    return 0;
#else
    const off_t rawBase = lseek(descriptor, 0, SEEK_CUR);
    const int64_t base = rawBase < 0 ? 0 : static_cast<int64_t>(rawBase);
    // Trap callbacks can execute on the host's small alternate signal stack.
    // Keep directory scratch storage off that stack, as in the Rust caller.
    // Cap getdents64 inputSize so Darwin dirent64 expansion (~4/3x worst case)
    // fits within `size` without needing lseek(cookie) — F2FS directory hash
    // cookies can have bit 63 set, causing lseek(SEEK_SET) to fail with EINVAL.
    const size_t inputSize = std::min<size_t>(std::max<size_t>((size * 2) / 3, 256), 16384);
    std::unique_ptr<uint8_t[]> input(new (std::nothrow) uint8_t[inputSize]);
    if (!input) return 12; // Darwin ENOMEM
    const long result = syscall(SYS_getdents64, descriptor, input.get(), inputSize);
    if (result < 0) return DarwinError(errno);
    int64_t cookie = base;
    size_t consumed = 0;
    uint32_t error = 0;
    *count = 0;
    for (size_t at = 0; at < static_cast<size_t>(result);) {
        if (static_cast<size_t>(result) - at < 20) { error = 5; break; }
        uint16_t length;
        std::memcpy(&length, input.get() + at + 16, 2);
        if (length < 20 || length > static_cast<size_t>(result) - at) { error = 5; break; }
        const auto *name = input.get() + at + 19;
        const auto *end = static_cast<const uint8_t *>(std::memchr(name, 0, length - 19));
        if (!end || end - name > 1023) { error = 5; break; }
        const size_t nameSize = end - name;
        const size_t recordSize = (25 + nameSize + 7) & ~size_t(7);
        if (recordSize > size - *count) {
            if (!*count) error = 22;
            break;
        }
        uint64_t inode;
        int64_t next;
        std::memcpy(&inode, input.get() + at, 8);
        std::memcpy(&next, input.get() + at + 8, 8);
        uint8_t *entry = output + *count;
        std::memset(entry, 0, recordSize);
        Store<uint64_t>(entry, 0, inode);
        Store<int64_t>(entry, 8, next);
        Store<uint16_t>(entry, 16, static_cast<uint16_t>(recordSize));
        Store<uint16_t>(entry, 18, static_cast<uint16_t>(nameSize));
        uint8_t dtype = input.get()[at + 18];
        if (isSim && (dtype == 8 || dtype == 0) && !(nameSize == 10 && std::memcmp(name, ".sim_disks", 10) == 0)) {
            struct stat entSt {};
            if (fstatat(descriptor, reinterpret_cast<const char *>(name), &entSt, AT_SYMLINK_NOFOLLOW) == 0) {
                std::string linkTarget;
                const SimLinkKind lk = InspectSimLinkAtFd(descriptor, reinterpret_cast<const char *>(name), entSt, linkTarget);
                if (lk == SimLinkKind::GuestSymlink) {
                    dtype = 10; // DT_LNK
                } else if (lk == SimLinkKind::HostBind) {
                    struct stat bindSt {};
                    if (stat(linkTarget.c_str(), &bindSt) == 0) {
                        dtype = S_ISDIR(bindSt.st_mode) ? 4 : 8;
                    }
                }
            }
        }
        entry[20] = dtype;
        std::memcpy(entry + 21, name, nameSize);
        cookie = next;
        *count += recordSize;
        at += length;
        consumed = at;
    }
    if (error || consumed < static_cast<size_t>(result)) {
        const off_t target = static_cast<off_t>(error ? base : cookie);
        if (lseek(descriptor, target, SEEK_SET) < 0) {
#if defined(__OHOS__)
            OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                "[readdir-lseek-err] fd=%{public}d target=%{public}lld consumed=%{public}zu/%{public}ld errno=%{public}d",
                descriptor, (long long)target, consumed, result, errno);
#endif
            if (error) return error;
        }
    }
    *position = base;
    return error;
#endif
}

extern "C" uint32_t hm_guest_xattr(const void *context, uint32_t op, int32_t descriptor,
    const uint8_t *path, size_t pathSize, const uint8_t *name, size_t nameSize,
    uint8_t *value, size_t valueSize, uint32_t options, size_t *outSize)
{
    if (outSize) *outSize = 0;
    const auto *image = static_cast<const HmCacheImage *>(context);
    const bool isPathOp = (op == 0 || op == 2 || op == 4);
    const bool isFdOp = (op == 1 || op == 3 || op == 5);
    if (!isPathOp && !isFdOp) return 22; // EINVAL
    if (!name || nameSize == 0 || nameSize > 240) return 22; // EINVAL
    if (isPathOp && (!path || pathSize == 0)) return 22;
    if (isFdOp && descriptor < 0) return 9; // EBADF

    std::string hostPath;
    if (isPathOp) {
        if (!image || !image->fullSimulatorRoot) {
            return (op == 2) ? 0 : 93; // ENOATTR on get/remove, ok on set outside sim
        }
        SimResolvedPath resolved {};
        const bool followSymlinks = (options & 1U) == 0;
        if (const uint32_t rErr = ResolveSimPath(
                image,
                std::string_view(reinterpret_cast<const char *>(path), pathSize),
                followSymlinks,
                resolved)) {
            return rErr;
        }
        if ((op == 2 || op == 4) && resolved.kind == SimResolvedPath::Kind::Normal &&
            IsSimReadOnlyGuestPath(resolved.canonicalGuest)) {
            return 30; // EROFS
        }
        hostPath = std::move(resolved.hostPath);
    }

    char attrName[256];
#if defined(__APPLE__)
    if (nameSize >= sizeof(attrName)) return 63; // ENAMETOOLONG
    std::memcpy(attrName, name, nameSize);
    attrName[nameSize] = '\0';
#else
    if (5 + nameSize >= sizeof(attrName)) return 63; // ENAMETOOLONG
    std::memcpy(attrName, "user.", 5);
    std::memcpy(attrName + 5, name, nameSize);
    attrName[5 + nameSize] = '\0';
#endif

    const bool noFollow = (options & 1U) != 0;
    if (op == 0 || op == 1) {
        // getxattr / fgetxattr
        void *dst = valueSize > 0 ? static_cast<void *>(value) : nullptr;
        size_t cap = valueSize > 0 ? valueSize : 0;
        ssize_t r = -1;
#if defined(__APPLE__)
        const int appleOpts = noFollow ? XATTR_NOFOLLOW : 0;
        r = (op == 1)
            ? fgetxattr(descriptor, attrName, dst, cap, 0, appleOpts)
            : getxattr(hostPath.c_str(), attrName, dst, cap, 0, appleOpts);
#else
        r = (op == 1)
            ? fgetxattr(descriptor, attrName, dst, cap)
            : (noFollow ? lgetxattr(hostPath.c_str(), attrName, dst, cap)
                        : getxattr(hostPath.c_str(), attrName, dst, cap));
#endif
        if (r < 0) {
            const int err = errno;
            if (err == ENODATA || err == ENOTSUP || err == EOPNOTSUPP
#if defined(ENOATTR)
                || err == ENOATTR
#endif
            ) {
                return 93; // Darwin ENOATTR
            }
            return DarwinError(err);
        }
        if (outSize) *outSize = static_cast<size_t>(r);
        return 0;
    }

    if (op == 2 || op == 3) {
        // setxattr / fsetxattr
        int setFlags = 0;
        if (options & 2U) setFlags |= XATTR_CREATE;
        if (options & 4U) setFlags |= XATTR_REPLACE;
        int r = -1;
#if defined(__APPLE__)
        if (noFollow) setFlags |= XATTR_NOFOLLOW;
        r = (op == 3)
            ? fsetxattr(descriptor, attrName, value, valueSize, 0, setFlags)
            : setxattr(hostPath.c_str(), attrName, value, valueSize, 0, setFlags);
#else
        r = (op == 3)
            ? fsetxattr(descriptor, attrName, value, valueSize, setFlags)
            : (noFollow ? lsetxattr(hostPath.c_str(), attrName, value, valueSize, setFlags)
                        : setxattr(hostPath.c_str(), attrName, value, valueSize, setFlags));
#endif
        if (r < 0) {
            const int err = errno;
            if (err == ENOTSUP || err == EOPNOTSUPP) {
#if defined(__OHOS__)
                static std::atomic<int> s_notsupLogs{0};
                if (s_notsupLogs.fetch_add(1, std::memory_order_relaxed) < 5) {
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosFiles",
                        "[xattr-notsup] op=%{public}u name=%{public}s path=%{public}s errno=%{public}d",
                        op, attrName, hostPath.c_str(), err);
                }
#endif
                return 0;
            }
            return DarwinError(err);
        }
        return 0;
    }

    // op == 4 || op == 5: removexattr / fremovexattr
    int r = -1;
#if defined(__APPLE__)
    const int appleOpts = noFollow ? XATTR_NOFOLLOW : 0;
    r = (op == 5)
        ? fremovexattr(descriptor, attrName, appleOpts)
        : removexattr(hostPath.c_str(), attrName, appleOpts);
#else
    r = (op == 5)
        ? fremovexattr(descriptor, attrName)
        : (noFollow ? lremovexattr(hostPath.c_str(), attrName)
                    : removexattr(hostPath.c_str(), attrName));
#endif
    if (r < 0) {
        const int err = errno;
        if (err == ENODATA || err == ENOTSUP || err == EOPNOTSUPP
#if defined(ENOATTR)
            || err == ENOATTR
#endif
        ) {
            return 93; // Darwin ENOATTR
        }
        return DarwinError(err);
    }
    return 0;
}

extern "C" uint32_t hm_guest_code_signature_blob(const void *context, uint32_t type,
    uint64_t output, uint64_t outputSize)
{
    const auto *image = static_cast<const HmCacheImage *>(context);
    if (!image) return 14;
    const std::vector<uint8_t> *blob = nullptr;
    if (type == 5) blob = &image->entitlementsXml;
    else if (type == 7) blob = &image->entitlementsDer;
    else return 22;
    if (!blob || blob->empty()) return 85; // Darwin EBADEXEC
    if (outputSize < 8) return 34; // Darwin ERANGE
    if (outputSize < blob->size()) {
        uint8_t header[8] {};
        const uint32_t length = static_cast<uint32_t>(blob->size());
        header[4] = static_cast<uint8_t>(length >> 24);
        header[5] = static_cast<uint8_t>(length >> 16);
        header[6] = static_cast<uint8_t>(length >> 8);
        header[7] = static_cast<uint8_t>(length);
        if (hm_guest_copy_out(context, output, header, sizeof(header)) != 0) return 14;
        return 34;
    }
    if (hm_guest_copy_out(context, output, blob->data(), blob->size()) != 0) return 14;
    return 0;
}

int hm_sim_create_symlink(const char *linkPath, const char *target, bool hostBind)
{
    if (!linkPath || !linkPath[0] || !target) {
        errno = EINVAL;
        return -1;
    }
    struct stat st {};
    if (lstat(linkPath, &st) == 0) {
        errno = EEXIST;
        return -1;
    }
    if (!hostBind) {
        if (symlink(target, linkPath) == 0) {
            return 0;
        }
        if (errno != EPERM && errno != EACCES && errno != ENOSYS && errno != EOPNOTSUPP) {
            return -1;
        }
    }
    const int fd = open(linkPath, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0644);
    if (fd < 0) {
        return -1;
    }
    const char *magic = hostBind ? kHmHostLinkMagic : kHmSymlinkMagic;
    const size_t tlen = std::strlen(target);
    std::string payload;
    payload.reserve(12 + tlen);
    payload.append(magic, 12);
    payload.append(target, tlen);
    const ssize_t written = write(fd, payload.data(), payload.size());
    const int werr = errno;
    close(fd);
    if (written != static_cast<ssize_t>(payload.size())) {
        (void)unlink(linkPath);
        errno = werr ? werr : EIO;
        return -1;
    }
    return 0;
}

bool hm_sim_resolve_host_path(const char *iosRoot, const char *guestPath, std::string &outHostPath)
{
    if (!iosRoot || !iosRoot[0] || !guestPath || !guestPath[0]) return false;
    SimResolvedPath resolved {};
    if (ResolveSimPathRoot(iosRoot, guestPath, true, resolved) != 0) return false;
    outHostPath = std::move(resolved.hostPath);
    return true;
}

extern "C" void hm_guest_files_set_cc_bundles_exec(bool executable)
{
    g_ccBundlesExec.store(executable, std::memory_order_release);
}
