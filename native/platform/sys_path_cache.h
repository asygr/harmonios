#pragma once

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string>
#include <string_view>

namespace hm {

// Lock-free direct-mapped cache for immutable iOS system paths (/System, /usr,
// /bin, /sbin).
// Eliminates repeated host lstat() syscalls during cold launch and framework
// probing while staying completely contention-free across concurrent guest
// threads (busy slots simply fall through to the normal resolver).
class SysPathCache {
public:
    static constexpr size_t kSlots = 4096;
    static constexpr size_t kMaxGuestLen = 255;
    static constexpr size_t kMaxHostLen = 383;

    static bool HasPathPrefix(std::string_view path, std::string_view prefix) {
        if (path.size() < prefix.size()) return false;
        if (path.compare(0, prefix.size(), prefix) != 0) return false;
        return path.size() == prefix.size() || path[prefix.size()] == '/';
    }

    static bool IsCacheableSystemPath(std::string_view guestPath) {
        if (guestPath.size() < 4 || guestPath.size() > kMaxGuestLen || guestPath[0] != '/') {
            return false;
        }
        if (guestPath.find("//") != std::string_view::npos ||
            guestPath.find("/.") != std::string_view::npos) {
            return false;
        }
        if (HasPathPrefix(guestPath, "/System")) {
            if (HasPathPrefix(guestPath, "/System/Library/Caches")) return false;
            if (HasPathPrefix(guestPath, "/System/Volumes")) return false;
            return true;
        }
        if (HasPathPrefix(guestPath, "/usr")) {
            if (HasPathPrefix(guestPath, "/usr/local")) return false;
            return true;
        }
        return HasPathPrefix(guestPath, "/bin") || HasPathPrefix(guestPath, "/sbin");
    }

    bool Lookup(std::string_view root, std::string_view guestPath,
                std::string &hostPathOut, std::string &canonicalGuestOut) {
        if (root.empty() || !IsCacheableSystemPath(guestPath)) return false;
        const uint64_t h = HashKey(root, guestPath);
        const uint32_t gen = generation_.load(std::memory_order_acquire);
        Slot &slot = slots_[h & (kSlots - 1)];
        if (slot.busy.test_and_set(std::memory_order_acquire)) return false;
        bool hit = false;
        if (slot.valid && slot.gen == gen && slot.hash == h &&
            slot.guestLen == guestPath.size() &&
            std::memcmp(slot.guest, guestPath.data(), guestPath.size()) == 0 &&
            slot.hostLen >= root.size() &&
            std::memcmp(slot.host, root.data(), root.size()) == 0) {
            hostPathOut.assign(slot.host, slot.hostLen);
            canonicalGuestOut.assign(slot.guest, slot.guestLen);
            hit = true;
        }
        slot.busy.clear(std::memory_order_release);
        return hit;
    }

    void Store(std::string_view root, std::string_view guestPath,
               std::string_view hostPath) {
        if (root.empty() || !IsCacheableSystemPath(guestPath)) return;
        if (hostPath.empty() || hostPath.size() > kMaxHostLen) return;
        if (hostPath.size() < root.size() ||
            std::memcmp(hostPath.data(), root.data(), root.size()) != 0) {
            return;
        }
        const uint64_t h = HashKey(root, guestPath);
        const uint32_t gen = generation_.load(std::memory_order_acquire);
        Slot &slot = slots_[h & (kSlots - 1)];
        if (slot.busy.test_and_set(std::memory_order_acquire)) return;
        slot.valid = 1;
        slot.gen = gen;
        slot.hash = h;
        slot.guestLen = static_cast<uint16_t>(guestPath.size());
        slot.hostLen = static_cast<uint16_t>(hostPath.size());
        std::memcpy(slot.guest, guestPath.data(), guestPath.size());
        std::memcpy(slot.host, hostPath.data(), hostPath.size());
        slot.busy.clear(std::memory_order_release);
    }

    void InvalidateAll() {
        generation_.fetch_add(1, std::memory_order_acq_rel);
    }

    void InvalidateIfCacheable(std::string_view guestPath) {
        if (IsCacheableSystemPath(guestPath)) {
            InvalidateAll();
        }
    }

    uint32_t Generation() const {
        return generation_.load(std::memory_order_acquire);
    }

private:
    struct alignas(64) Slot {
        std::atomic_flag busy = ATOMIC_FLAG_INIT;
        uint8_t valid = 0;
        uint16_t guestLen = 0;
        uint16_t hostLen = 0;
        uint32_t gen = 0;
        uint64_t hash = 0;
        char guest[kMaxGuestLen + 1];
        char host[kMaxHostLen + 1];
    };

    static uint64_t HashKey(std::string_view root, std::string_view guest) {
        uint64_t h = 14695981039346656037ULL;
        for (unsigned char c : root) {
            h ^= c;
            h *= 1099511628211ULL;
        }
        h ^= 0xFFU;
        h *= 1099511628211ULL;
        for (unsigned char c : guest) {
            h ^= c;
            h *= 1099511628211ULL;
        }
        return h;
    }

    std::atomic<uint32_t> generation_{1};
    Slot slots_[kSlots];
};

inline SysPathCache &GlobalSysPathCache() {
    static SysPathCache instance;
    return instance;
}

} // namespace hm
