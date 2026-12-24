#include "probe_agent.h"
#include "internal.h"
#include "scene.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <cctype>
#include <chrono>
#include <condition_variable>
#include <cstdarg>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <dlfcn.h>
#include <fcntl.h>
#include <mutex>
#include <sstream>
#include <string>
#include <sys/time.h>
#include <unordered_map>
#include <vector>

namespace hm::probe {
namespace {

constexpr size_t kMaxTrampolineSlots = 64;
constexpr size_t kMaxLogEntries = 512;
constexpr uint32_t kDefaultTimeoutMs = 3000;
constexpr size_t kMaxArgs = 6;
constexpr size_t kMaxPendingPids = 64;

// Lock-free fast-path atomic flags so DispatchDarwinTrapCore pays only one relaxed load.
std::atomic<uint32_t> g_globalPendingCount{0};
struct PendingPidSlot {
    std::atomic<uint32_t> pid{0};
    std::atomic<uint32_t> count{0};
};
std::array<PendingPidSlot, kMaxPendingPids> g_pendingPidSlots{};

void IncPendingPid(uint32_t pid) {
    g_globalPendingCount.fetch_add(1, std::memory_order_release);
    for (auto &slot : g_pendingPidSlots) {
        if (slot.pid.load(std::memory_order_relaxed) == pid) {
            slot.count.fetch_add(1, std::memory_order_release);
            return;
        }
    }
    for (auto &slot : g_pendingPidSlots) {
        uint32_t expected = 0;
        if (slot.pid.compare_exchange_strong(expected, pid, std::memory_order_acq_rel)) {
            slot.count.fetch_add(1, std::memory_order_release);
            return;
        }
    }
}

void DecPendingPid(uint32_t pid, uint32_t delta = 1) {
    for (uint32_t i = 0; i < delta; ++i) {
        uint32_t prev = g_globalPendingCount.load(std::memory_order_relaxed);
        while (prev > 0 && !g_globalPendingCount.compare_exchange_weak(
                               prev, prev - 1, std::memory_order_acq_rel)) {
        }
    }
    for (auto &slot : g_pendingPidSlots) {
        if (slot.pid.load(std::memory_order_relaxed) == pid) {
            uint32_t prev = slot.count.load(std::memory_order_relaxed);
            while (prev > 0) {
                uint32_t next = (prev > delta) ? (prev - delta) : 0;
                if (slot.count.compare_exchange_weak(prev, next, std::memory_order_acq_rel)) {
                    if (next == 0) {
                        slot.pid.store(0, std::memory_order_release);
                    }
                    break;
                }
            }
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// String / JSON / wildcard utilities
// ---------------------------------------------------------------------------

std::string JsonEscape(const std::string &s) {
    std::string out;
    out.reserve(s.size() + 8);
    for (unsigned char c : s) {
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
                    snprintf(buf, sizeof(buf), "\\u%04x", c);
                    out += buf;
                } else {
                    out.push_back(static_cast<char>(c));
                }
        }
    }
    return out;
}

std::string ToLower(std::string s) {
    for (char &c : s) c = static_cast<char>(std::tolower(static_cast<unsigned char>(c)));
    return s;
}

bool WildcardMatchCI(const char *pat, const char *str) {
    if (!pat || !*pat) return true;
    if (!str) return false;
    const char *p = pat;
    const char *s = str;
    const char *star = nullptr;
    const char *ss = nullptr;
    while (*s) {
        if (*p == '*') {
            star = p++;
            ss = s;
        } else if (*p == '?' || std::tolower(static_cast<unsigned char>(*p)) ==
                                    std::tolower(static_cast<unsigned char>(*s))) {
            ++p;
            ++s;
        } else if (star) {
            p = star + 1;
            s = ++ss;
        } else {
            return false;
        }
    }
    while (*p == '*') ++p;
    return *p == '\0';
}

bool PatternMatches(const std::string &pat, const std::string &str) {
    if (pat.empty()) return true;
    if (pat.find('*') != std::string::npos || pat.find('?') != std::string::npos) {
        return WildcardMatchCI(pat.c_str(), str.c_str());
    }
    return ToLower(str).find(ToLower(pat)) != std::string::npos;
}

size_t Levenshtein(const std::string &a, const std::string &b) {
    const size_t n = a.size(), m = b.size();
    if (n == 0) return m;
    if (m == 0) return n;
    std::vector<size_t> prev(m + 1), curr(m + 1);
    for (size_t j = 0; j <= m; ++j) prev[j] = j;
    for (size_t i = 1; i <= n; ++i) {
        curr[0] = i;
        for (size_t j = 1; j <= m; ++j) {
            size_t cost = (std::tolower(static_cast<unsigned char>(a[i - 1])) ==
                           std::tolower(static_cast<unsigned char>(b[j - 1])))
                              ? 0
                              : 1;
            curr[j] = std::min({prev[j] + 1, curr[j - 1] + 1, prev[j - 1] + cost});
        }
        prev.swap(curr);
    }
    return prev[m];
}

std::vector<std::string> SplitArgs(const char *cmdline) {
    std::vector<std::string> args;
    if (!cmdline) return args;
    const char *p = cmdline;
    while (*p) {
        while (*p && std::isspace(static_cast<unsigned char>(*p))) ++p;
        if (!*p) break;
        std::string tok;
        char quote = 0;
        while (*p) {
            if (quote) {
                if (*p == '\\' && p[1]) {
                    ++p;
                    tok.push_back(*p++);
                } else if (*p == quote) {
                    quote = 0;
                    ++p;
                } else {
                    tok.push_back(*p++);
                }
            } else {
                if (*p == '"' || *p == '\'') {
                    quote = *p++;
                } else if (*p == '\\' && p[1]) {
                    ++p;
                    tok.push_back(*p++);
                } else if (std::isspace(static_cast<unsigned char>(*p))) {
                    break;
                } else {
                    tok.push_back(*p++);
                }
            }
        }
        if (!tok.empty() || quote == 0) args.push_back(std::move(tok));
    }
    return args;
}

bool ParseHexOrDecU64(const std::string &s, uint64_t &out) {
    if (s.empty()) return false;
    char *end = nullptr;
    unsigned long long val = 0;
    if (s.rfind("0x", 0) == 0 || s.rfind("0X", 0) == 0) {
        val = std::strtoull(s.c_str() + 2, &end, 16);
    } else {
        val = std::strtoull(s.c_str(), &end, 0);
    }
    if (!end || *end != '\0') return false;
    out = static_cast<uint64_t>(val);
    return true;
}

uint64_t NowMs() {
    struct timeval tv{};
    gettimeofday(&tv, nullptr);
    return static_cast<uint64_t>(tv.tv_sec) * 1000ULL + static_cast<uint64_t>(tv.tv_usec / 1000);
}

// ---------------------------------------------------------------------------
// Ring-buffer log for trace/stub events
// ---------------------------------------------------------------------------

struct ProbeLogEntry {
    uint64_t seq = 0;
    uint64_t tsMs = 0;
    uint32_t hookId = 0;
    uint32_t pid = 0;
    std::string text;
};

std::mutex g_logMutex;
std::deque<ProbeLogEntry> g_logRing;
std::atomic<uint64_t> g_logSeq{0};

void AppendLog(uint32_t hookId, uint32_t pid, const std::string &text) {
    std::lock_guard<std::mutex> lock(g_logMutex);
    uint64_t seq = g_logSeq.fetch_add(1, std::memory_order_release) + 1;
    ProbeLogEntry entry;
    entry.seq = seq;
    entry.tsMs = NowMs();
    entry.hookId = hookId;
    entry.pid = pid;
    entry.text = text;
    g_logRing.push_back(std::move(entry));
    while (g_logRing.size() > kMaxLogEntries) {
        g_logRing.pop_front();
    }
}

// ---------------------------------------------------------------------------
// Safe memory read helper (/proc/self/mem)
// ---------------------------------------------------------------------------

// Safe memory read helper: on HarmonyOS SELinux blocks /proc/self/mem (EACCES),
// so use a sigsetjmp-guarded direct copy when inside our own address space.
ssize_t SafeReadMem(uint64_t addr, void *buf, size_t len) {
    if (!buf || len == 0 || addr < 0x1000) return -1;
    // Try /proc/self/mem first (never faults unmapped pages where permitted).
    int fd = open("/proc/self/mem", O_RDONLY | O_CLOEXEC);
    if (fd >= 0) {
        ssize_t n = pread(fd, buf, len, static_cast<off_t>(addr));
        close(fd);
        if (n > 0) return n;
    }
    // Fallback: direct read guarded by a local sigsetjmp so torn-down guest
    // addresses never take down the host process when activeProbe is unset.
    if (addr < 0x0000ffffffffffffULL) {
        sigjmp_buf jump {};
        auto *previous = activeProbe;
        if (sigsetjmp(jump, 1) == 0) {
            activeProbe = &jump;
            memcpy(buf, reinterpret_cast<const void *>(addr), len);
            activeProbe = previous;
            return static_cast<ssize_t>(len);
        }
        activeProbe = previous;
    }
    return -1;
}

std::string FormatSymbol(uint64_t addr) {
    char buf[256];
    Dl_info info{};
    if (dladdr(reinterpret_cast<const void *>(addr), &info) && info.dli_sname) {
        uint64_t off = addr - reinterpret_cast<uint64_t>(info.dli_saddr);
        const char *base = info.dli_fname ? strrchr(info.dli_fname, '/') : nullptr;
        base = base ? base + 1 : (info.dli_fname ? info.dli_fname : "?");
        snprintf(buf, sizeof(buf), "0x%llx %s!%s+0x%llx",
            static_cast<unsigned long long>(addr), base, info.dli_sname,
            static_cast<unsigned long long>(off));
        return buf;
    }
    if (info.dli_fname) {
        uint64_t off = addr - reinterpret_cast<uint64_t>(info.dli_fbase);
        const char *base = strrchr(info.dli_fname, '/');
        base = base ? base + 1 : info.dli_fname;
        snprintf(buf, sizeof(buf), "0x%llx %s+0x%llx",
            static_cast<unsigned long long>(addr), base,
            static_cast<unsigned long long>(off));
        return buf;
    }
    snprintf(buf, sizeof(buf), "0x%llx", static_cast<unsigned long long>(addr));
    return buf;
}

// ---------------------------------------------------------------------------
// Static template trampoline pool (64 slots, zero JIT / zero RWX)
// ---------------------------------------------------------------------------

struct HookSlot {
    std::atomic<bool> inUse{false};
    std::atomic<bool> active{false};
    uint32_t id = 0;
    uint32_t pid = 0;
    bool isStub = false;
    bool isClassMethod = false;
    bool printBt = false;
    bool once = false;
    uint32_t maxHits = 0;
    std::atomic<uint64_t> hits{0};
    std::string className;
    std::string selectorName;
    void *cls = nullptr;
    void *sel = nullptr;
    void *origImp = nullptr;      // PAC-signed IMP
    void *rawOrigImp = nullptr;   // Raw IMP for restore
    void *stubRetPtr = nullptr;
    bool stubIsFloat = false;
    double stubRetFloat = 0.0;
};

std::mutex g_hooksMutex;
std::array<HookSlot, kMaxTrampolineSlots> g_hookSlots{};
std::atomic<uint32_t> g_nextHookId{1};

using ObjcMethodFn = uint64_t (*)(void *, void *, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t, uint64_t);

std::string CaptureBacktrace(size_t maxFrames = 6) {
#if defined(__aarch64__)
    std::string bt;
    void *fp = __builtin_frame_address(0);
    for (size_t i = 0; i < maxFrames && fp; ++i) {
        uintptr_t frame[2]{};
        if (SafeReadMem(reinterpret_cast<uint64_t>(fp), frame, sizeof(frame)) != static_cast<ssize_t>(sizeof(frame))) {
            break;
        }
        uint64_t nextFp = frame[0];
        uint64_t lr = frame[1];
        if (!lr) break;
        if (!bt.empty()) bt += " <- ";
        bt += FormatSymbol(lr);
        if (nextFp <= reinterpret_cast<uint64_t>(fp) || (nextFp & 0x7) != 0) break;
        fp = reinterpret_cast<void *>(nextFp);
    }
    return bt;
#else
    (void)maxFrames;
    return "";
#endif
}

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
void RestoreHookSlotLocked(HookSlot &slot) {
    if (!slot.inUse.load(std::memory_order_relaxed)) return;
    slot.active.store(false, std::memory_order_release);
    if (slot.cls && slot.sel && slot.rawOrigImp) {
        using ClassGetInstMethod = void *(*)(void *, void *);
        using MethodSetImp = void *(*)(void *, void *);
        auto getM = reinterpret_cast<ClassGetInstMethod>(
            hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_class_getInstanceMethod"), 0, 0));
        auto setI = reinterpret_cast<MethodSetImp>(
            hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_setImplementation"), 0, 0));
        if (getM && setI) {
            SyncCurrentGuestX18();
            void *m = getM(slot.cls, slot.sel);
            if (m) {
                SyncCurrentGuestX18();
                setI(m, reinterpret_cast<void *>(hm_pac_sign_pointer(
                            reinterpret_cast<uint64_t>(slot.rawOrigImp), 0, 0)));
            }
        }
    }
    slot.cls = nullptr;
    slot.sel = nullptr;
    slot.origImp = nullptr;
    slot.rawOrigImp = nullptr;
    slot.inUse.store(false, std::memory_order_release);
}
#endif

uint64_t ProbeTrampolineDispatch(size_t idx, void *self, void *cmd,
                                 uint64_t a0, uint64_t a1, uint64_t a2,
                                 uint64_t a3, uint64_t a4, uint64_t a5) {
    if (idx >= kMaxTrampolineSlots) return 0;
    HookSlot &slot = g_hookSlots[idx];
    if (!slot.active.load(std::memory_order_acquire)) {
        if (slot.origImp) {
            return reinterpret_cast<ObjcMethodFn>(slot.origImp)(self, cmd, a0, a1, a2, a3, a4, a5);
        }
        return 0;
    }

    const uint64_t hit = slot.hits.fetch_add(1, std::memory_order_relaxed) + 1;
    const bool limitReached = (slot.once && hit >= 1) || (slot.maxHits > 0 && hit >= slot.maxHits);

    char header[256];
    snprintf(header, sizeof(header), "#%u pid=%u %c[%s %s] hit=%llu self=0x%llx a0=0x%llx a1=0x%llx",
        slot.id, slot.pid, slot.isClassMethod ? '+' : '-',
        slot.className.c_str(), slot.selectorName.c_str(),
        static_cast<unsigned long long>(hit),
        static_cast<unsigned long long>(reinterpret_cast<uintptr_t>(self)),
        static_cast<unsigned long long>(a0),
        static_cast<unsigned long long>(a1));

    if (slot.isStub) {
        std::string msg = std::string(header) + " [STUB]";
        if (slot.printBt) {
            std::string bt = CaptureBacktrace();
            if (!bt.empty()) msg += " bt: " + bt;
        }
        AppendLog(slot.id, slot.pid, msg);
        if (limitReached) slot.active.store(false, std::memory_order_release);
        return reinterpret_cast<uint64_t>(slot.stubRetPtr);
    }

    uint64_t ret = 0;
    if (slot.origImp) {
        ret = reinterpret_cast<ObjcMethodFn>(slot.origImp)(self, cmd, a0, a1, a2, a3, a4, a5);
    }
    char retBuf[64];
    snprintf(retBuf, sizeof(retBuf), " -> 0x%llx", static_cast<unsigned long long>(ret));
    std::string msg = std::string(header) + retBuf;
    if (slot.printBt) {
        std::string bt = CaptureBacktrace();
        if (!bt.empty()) msg += " bt: " + bt;
    }
    AppendLog(slot.id, slot.pid, msg);
    if (limitReached) slot.active.store(false, std::memory_order_release);
    return ret;
}

#define DEFINE_PROBE_TRAMP(N)                                                                    \
    static uint64_t ProbeTramp_##N(void *self, void *cmd, uint64_t a0, uint64_t a1,              \
                                   uint64_t a2, uint64_t a3, uint64_t a4, uint64_t a5) {         \
        return ProbeTrampolineDispatch(N, self, cmd, a0, a1, a2, a3, a4, a5);                    \
    }

DEFINE_PROBE_TRAMP(0)  DEFINE_PROBE_TRAMP(1)  DEFINE_PROBE_TRAMP(2)  DEFINE_PROBE_TRAMP(3)
DEFINE_PROBE_TRAMP(4)  DEFINE_PROBE_TRAMP(5)  DEFINE_PROBE_TRAMP(6)  DEFINE_PROBE_TRAMP(7)
DEFINE_PROBE_TRAMP(8)  DEFINE_PROBE_TRAMP(9)  DEFINE_PROBE_TRAMP(10) DEFINE_PROBE_TRAMP(11)
DEFINE_PROBE_TRAMP(12) DEFINE_PROBE_TRAMP(13) DEFINE_PROBE_TRAMP(14) DEFINE_PROBE_TRAMP(15)
DEFINE_PROBE_TRAMP(16) DEFINE_PROBE_TRAMP(17) DEFINE_PROBE_TRAMP(18) DEFINE_PROBE_TRAMP(19)
DEFINE_PROBE_TRAMP(20) DEFINE_PROBE_TRAMP(21) DEFINE_PROBE_TRAMP(22) DEFINE_PROBE_TRAMP(23)
DEFINE_PROBE_TRAMP(24) DEFINE_PROBE_TRAMP(25) DEFINE_PROBE_TRAMP(26) DEFINE_PROBE_TRAMP(27)
DEFINE_PROBE_TRAMP(28) DEFINE_PROBE_TRAMP(29) DEFINE_PROBE_TRAMP(30) DEFINE_PROBE_TRAMP(31)
DEFINE_PROBE_TRAMP(32) DEFINE_PROBE_TRAMP(33) DEFINE_PROBE_TRAMP(34) DEFINE_PROBE_TRAMP(35)
DEFINE_PROBE_TRAMP(36) DEFINE_PROBE_TRAMP(37) DEFINE_PROBE_TRAMP(38) DEFINE_PROBE_TRAMP(39)
DEFINE_PROBE_TRAMP(40) DEFINE_PROBE_TRAMP(41) DEFINE_PROBE_TRAMP(42) DEFINE_PROBE_TRAMP(43)
DEFINE_PROBE_TRAMP(44) DEFINE_PROBE_TRAMP(45) DEFINE_PROBE_TRAMP(46) DEFINE_PROBE_TRAMP(47)
DEFINE_PROBE_TRAMP(48) DEFINE_PROBE_TRAMP(49) DEFINE_PROBE_TRAMP(50) DEFINE_PROBE_TRAMP(51)
DEFINE_PROBE_TRAMP(52) DEFINE_PROBE_TRAMP(53) DEFINE_PROBE_TRAMP(54) DEFINE_PROBE_TRAMP(55)
DEFINE_PROBE_TRAMP(56) DEFINE_PROBE_TRAMP(57) DEFINE_PROBE_TRAMP(58) DEFINE_PROBE_TRAMP(59)
DEFINE_PROBE_TRAMP(60) DEFINE_PROBE_TRAMP(61) DEFINE_PROBE_TRAMP(62) DEFINE_PROBE_TRAMP(63)

const std::array<ObjcMethodFn, kMaxTrampolineSlots> kTrampolines = {
    ProbeTramp_0,  ProbeTramp_1,  ProbeTramp_2,  ProbeTramp_3,
    ProbeTramp_4,  ProbeTramp_5,  ProbeTramp_6,  ProbeTramp_7,
    ProbeTramp_8,  ProbeTramp_9,  ProbeTramp_10, ProbeTramp_11,
    ProbeTramp_12, ProbeTramp_13, ProbeTramp_14, ProbeTramp_15,
    ProbeTramp_16, ProbeTramp_17, ProbeTramp_18, ProbeTramp_19,
    ProbeTramp_20, ProbeTramp_21, ProbeTramp_22, ProbeTramp_23,
    ProbeTramp_24, ProbeTramp_25, ProbeTramp_26, ProbeTramp_27,
    ProbeTramp_28, ProbeTramp_29, ProbeTramp_30, ProbeTramp_31,
    ProbeTramp_32, ProbeTramp_33, ProbeTramp_34, ProbeTramp_35,
    ProbeTramp_36, ProbeTramp_37, ProbeTramp_38, ProbeTramp_39,
    ProbeTramp_40, ProbeTramp_41, ProbeTramp_42, ProbeTramp_43,
    ProbeTramp_44, ProbeTramp_45, ProbeTramp_46, ProbeTramp_47,
    ProbeTramp_48, ProbeTramp_49, ProbeTramp_50, ProbeTramp_51,
    ProbeTramp_52, ProbeTramp_53, ProbeTramp_54, ProbeTramp_55,
    ProbeTramp_56, ProbeTramp_57, ProbeTramp_58, ProbeTramp_59,
    ProbeTramp_60, ProbeTramp_61, ProbeTramp_62, ProbeTramp_63,
};

// ---------------------------------------------------------------------------
// Per-PID request queue
// ---------------------------------------------------------------------------

struct ProbeRequest {
    std::vector<std::string> args;
    bool json = false;
    std::mutex mutex;
    std::condition_variable cv;
    bool done = false;
    int status = 0;
    std::string output;
};

std::mutex g_queueMutex;
std::unordered_map<uint32_t, std::deque<std::shared_ptr<ProbeRequest>>> g_pidQueues;

// ---------------------------------------------------------------------------
// Guest-context ObjC helpers
// ---------------------------------------------------------------------------

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)

const char *SafeNSStringUTF8(const GuestSceneCalls &calls, void *str) {
    if (!str) return "";
    void *imp = calls.lookup(str, "UTF8String");
    if (!imp) return "";
    using Fn = const char *(*)(void *, void *);
    SyncCurrentGuestX18();
    const char *c = reinterpret_cast<Fn>(imp)(str, calls.selector("UTF8String"));
    return c ? c : "";
}

void *CreateNSString(const GuestSceneCalls &calls, const char *utf8) {
    void *cls = calls.getClass("NSString");
    if (!cls) return nullptr;
    void *meta = calls.getObjectClass(cls);
    void *sel = calls.selector("stringWithUTF8String:");
    void *imp = calls.lookupClassSelector(meta, sel);
    if (!imp) return nullptr;
    using Fn = void *(*)(void *, void *, const char *);
    SyncCurrentGuestX18();
    return reinterpret_cast<Fn>(imp)(cls, sel, utf8 ? utf8 : "");
}

bool IsKindOfClass(const GuestSceneCalls &calls, void *obj, const char *className) {
    if (!obj || !className) return false;
    void *targetCls = calls.getClass(className);
    if (!targetCls) return false;
    void *sel = calls.selector("isKindOfClass:");
    void *imp = calls.lookupSelector(obj, sel);
    if (!imp) return false;
    using Fn = bool (*)(void *, void *, void *);
    SyncCurrentGuestX18();
    return reinterpret_cast<Fn>(imp)(obj, sel, targetCls);
}

std::string FormatObjcValue(const GuestSceneCalls &calls, void *obj, int depth = 0) {
    if (!obj) return "nil";
    const uintptr_t addr = reinterpret_cast<uintptr_t>(obj);
    // Tagged pointers (arm64 ObjC tagged pointer bit 63) or low small ints.
    if (addr < 0x10000) {
        char buf[64];
        snprintf(buf, sizeof(buf), "%llu (0x%llx)",
            static_cast<unsigned long long>(addr), static_cast<unsigned long long>(addr));
        return buf;
    }
    if (depth > 2) {
        char buf[48];
        snprintf(buf, sizeof(buf), "<obj 0x%llx>", static_cast<unsigned long long>(addr));
        return buf;
    }
    void *cls = calls.getObjectClass(obj);
    const char *clsName = cls ? calls.getClassName(cls) : "?";
    if (IsKindOfClass(calls, obj, "NSString")) {
        return std::string("@\"") + SafeNSStringUTF8(calls, obj) + "\"";
    }
    if (IsKindOfClass(calls, obj, "NSNumber")) {
        void *desc = calls.callObject(obj, "description");
        return std::string(clsName) + "(" + SafeNSStringUTF8(calls, desc) + ")";
    }
    if (IsKindOfClass(calls, obj, "NSError")) {
        void *desc = calls.callObject(obj, "description");
        return std::string("NSError ") + SafeNSStringUTF8(calls, desc);
    }
    if (IsKindOfClass(calls, obj, "NSArray")) {
        unsigned long count = calls.callCount(obj, "count");
        std::string out = "NSArray[count=" + std::to_string(count) + "](";
        unsigned long limit = std::min<unsigned long>(count, 16);
        for (unsigned long i = 0; i < limit; ++i) {
            if (i) out += ", ";
            void *imp = calls.lookup(obj, "objectAtIndex:");
            if (imp) {
                using Fn = void *(*)(void *, void *, unsigned long);
                SyncCurrentGuestX18();
                void *item = reinterpret_cast<Fn>(imp)(obj, calls.selector("objectAtIndex:"), i);
                out += FormatObjcValue(calls, item, depth + 1);
            }
        }
        if (count > limit) out += ", ...";
        out += ")";
        return out;
    }
    if (IsKindOfClass(calls, obj, "NSDictionary")) {
        unsigned long count = calls.callCount(obj, "count");
        std::string out = "NSDictionary[count=" + std::to_string(count) + "]{";
        void *keys = calls.callObject(obj, "allKeys");
        if (keys) {
            unsigned long kcount = std::min<unsigned long>(calls.callCount(keys, "count"), 16);
            void *atImp = calls.lookup(keys, "objectAtIndex:");
            void *valImp = calls.lookup(obj, "objectForKey:");
            for (unsigned long i = 0; i < kcount && atImp && valImp; ++i) {
                if (i) out += ", ";
                using AtFn = void *(*)(void *, void *, unsigned long);
                using ValFn = void *(*)(void *, void *, void *);
                SyncCurrentGuestX18();
                void *k = reinterpret_cast<AtFn>(atImp)(keys, calls.selector("objectAtIndex:"), i);
                SyncCurrentGuestX18();
                void *v = reinterpret_cast<ValFn>(valImp)(obj, calls.selector("objectForKey:"), k);
                out += FormatObjcValue(calls, k, depth + 1) + ": " + FormatObjcValue(calls, v, depth + 1);
            }
            if (count > kcount) out += ", ...";
        }
        out += "}";
        return out;
    }
    void *desc = calls.callObject(obj, "description");
    const char *descStr = desc ? SafeNSStringUTF8(calls, desc) : "";
    char buf[128];
    snprintf(buf, sizeof(buf), "<%s 0x%llx>", clsName, static_cast<unsigned long long>(addr));
    if (descStr && *descStr) {
        return std::string(buf) + " " + descStr;
    }
    return buf;
}

std::vector<std::string> ListAllClassNames(const GuestSceneCalls &calls) {
    std::vector<std::string> names;
    using CopyClassList = void **(*)(unsigned int *);
    auto copyList = reinterpret_cast<CopyClassList>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_objc_copyClassList"), 0, 0));
    if (!copyList) return names;
    unsigned int count = 0;
    SyncCurrentGuestX18();
    void **list = copyList(&count);
    if (!list) return names;
    names.reserve(count);
    for (unsigned int i = 0; i < count; ++i) {
        if (!list[i]) continue;
        const char *n = calls.getClassName(list[i]);
        if (n && *n) names.emplace_back(n);
    }
    free(list);
    return names;
}

std::vector<std::string> SuggestSimilar(const std::string &target,
                                        const std::vector<std::string> &candidates,
                                        size_t limit = 5) {
    std::vector<std::pair<size_t, std::string>> scored;
    std::string low = ToLower(target);
    for (const auto &c : candidates) {
        if (ToLower(c).find(low) != std::string::npos || low.find(ToLower(c)) != std::string::npos) {
            scored.emplace_back(0, c);
        } else {
            size_t d = Levenshtein(low, ToLower(c));
            if (d <= std::max<size_t>(3, target.size() / 2)) {
                scored.emplace_back(d, c);
            }
        }
    }
    std::sort(scored.begin(), scored.end());
    std::vector<std::string> out;
    for (size_t i = 0; i < scored.size() && i < limit; ++i) {
        out.push_back(scored[i].second);
    }
    return out;
}

void *FindClassWithSuggestions(const GuestSceneCalls &calls, const std::string &name,
                               std::vector<std::string> &suggestions) {
    void *cls = calls.getClass(name.c_str());
    if (cls) return cls;
    auto all = ListAllClassNames(calls);
    suggestions = SuggestSimilar(name, all, 5);
    return nullptr;
}

struct ParsedTargetSpec {
    bool isClass = false;
    bool isInstancePtr = false;
    uint64_t instancePtr = 0;
    std::string className;
    std::string selectorName;
};

// Parse "-[Cls sel:]", "+[Cls sel:]", "[Cls sel:]", or "[0x1234 sel:]".
bool ParseBracketExpr(const std::string &raw, ParsedTargetSpec &out) {
    std::string s = raw;
    while (!s.empty() && std::isspace(static_cast<unsigned char>(s.front()))) s.erase(s.begin());
    while (!s.empty() && std::isspace(static_cast<unsigned char>(s.back()))) s.pop_back();
    if (!s.empty() && (s.front() == '-' || s.front() == '+')) {
        out.isClass = (s.front() == '+');
        s.erase(s.begin());
    }
    if (s.size() < 3 || s.front() != '[' || s.back() != ']') return false;
    std::string inner = s.substr(1, s.size() - 2);
    size_t sp = inner.find_first_of(" \t");
    if (sp == std::string::npos) return false;
    std::string recv = inner.substr(0, sp);
    std::string sel = inner.substr(sp + 1);
    while (!sel.empty() && std::isspace(static_cast<unsigned char>(sel.front()))) sel.erase(sel.begin());
    while (!sel.empty() && std::isspace(static_cast<unsigned char>(sel.back()))) sel.pop_back();
    if (recv.empty() || sel.empty()) return false;
    if (recv.rfind("0x", 0) == 0 || recv.rfind("0X", 0) == 0) {
        uint64_t ptr = 0;
        if (!ParseHexOrDecU64(recv, ptr)) return false;
        out.isInstancePtr = true;
        out.instancePtr = ptr;
    } else {
        out.className = recv;
    }
    out.selectorName = sel;
    return true;
}

uint64_t ParseTypedArg(const GuestSceneCalls &calls, const std::string &tok) {
    if (tok == "nil" || tok == "NULL" || tok == "null") return 0;
    if (tok.rfind("s:", 0) == 0) {
        return reinterpret_cast<uint64_t>(CreateNSString(calls, tok.c_str() + 2));
    }
    if (tok.rfind("i:", 0) == 0) {
        return static_cast<uint64_t>(std::strtoll(tok.c_str() + 2, nullptr, 0));
    }
    if (tok.rfind("u:", 0) == 0) {
        return static_cast<uint64_t>(std::strtoull(tok.c_str() + 2, nullptr, 0));
    }
    if (tok.rfind("b:", 0) == 0) {
        std::string v = ToLower(tok.substr(2));
        return (v == "1" || v == "true" || v == "yes") ? 1 : 0;
    }
    if (tok.rfind("p:", 0) == 0) {
        uint64_t ptr = 0;
        ParseHexOrDecU64(tok.substr(2), ptr);
        return ptr;
    }
    if (tok.rfind("d:", 0) == 0) {
        double d = std::strtod(tok.c_str() + 2, nullptr);
        uint64_t bits = 0;
        memcpy(&bits, &d, sizeof(bits));
        return bits;
    }
    uint64_t num = 0;
    if (ParseHexOrDecU64(tok, num)) return num;
    return reinterpret_cast<uint64_t>(CreateNSString(calls, tok.c_str()));
}

int ExecClassesOnGuest(const GuestSceneCalls &calls, const std::vector<std::string> &args,
                       bool json, std::string &out) {
    std::string pattern = args.size() >= 3 ? args[2] : "";
    auto all = ListAllClassNames(calls);
    std::vector<std::string> matched;
    for (const auto &n : all) {
        if (PatternMatches(pattern, n)) matched.push_back(n);
    }
    std::sort(matched.begin(), matched.end());
    const size_t total = matched.size();
    const size_t limit = std::min<size_t>(total, 200);
    if (json) {
        std::ostringstream oss;
        oss << "{\"total\":" << total << ",\"classes\":[";
        for (size_t i = 0; i < limit; ++i) {
            if (i) oss << ",";
            oss << "\"" << JsonEscape(matched[i]) << "\"";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    std::ostringstream oss;
    for (size_t i = 0; i < limit; ++i) oss << matched[i] << "\n";
    if (total > limit) oss << "... (" << (total - limit) << " more)\n";
    oss << "total=" << total << "\n";
    out = oss.str();
    return 0;
}

void CollectMethods(const GuestSceneCalls &calls, void *cls, bool isClass,
                    const std::string &pattern, std::vector<std::string> &out) {
    using CopyMethodList = void **(*)(void *, unsigned int *);
    using MethodGetName = void *(*)(void *);
    using SelGetName = const char *(*)(void *);
    auto copyM = reinterpret_cast<CopyMethodList>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_class_copyMethodList"), 0, 0));
    auto getN = reinterpret_cast<MethodGetName>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_getName"), 0, 0));
    auto selN = reinterpret_cast<SelGetName>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_sel_getName"), 0, 0));
    if (!copyM || !getN || !selN || !cls) return;
    unsigned int count = 0;
    SyncCurrentGuestX18();
    void **list = copyM(cls, &count);
    if (!list) return;
    for (unsigned int i = 0; i < count; ++i) {
        SyncCurrentGuestX18();
        void *sel = getN(list[i]);
        const char *name = sel ? selN(sel) : nullptr;
        if (!name || !*name) continue;
        if (PatternMatches(pattern, name)) {
            out.push_back(std::string(isClass ? "+" : "-") + name);
        }
    }
    free(list);
}

int ExecMethodsOnGuest(const GuestSceneCalls &calls, const std::vector<std::string> &args,
                       bool json, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe methods <target> <Class> [pattern]\n";
        return 1;
    }
    std::string className = args[2];
    std::string pattern = args.size() >= 4 ? args[3] : "";
    std::vector<std::string> suggestions;
    void *cls = FindClassWithSuggestions(calls, className, suggestions);
    if (!cls) {
        std::ostringstream oss;
        oss << "class not found: " << className;
        if (!suggestions.empty()) {
            oss << " (did you mean: ";
            for (size_t i = 0; i < suggestions.size(); ++i) {
                if (i) oss << ", ";
                oss << suggestions[i];
            }
            oss << ")";
        }
        oss << "\n";
        out = oss.str();
        return 1;
    }
    std::vector<std::string> methods;
    CollectMethods(calls, calls.getObjectClass(cls), true, pattern, methods);
    CollectMethods(calls, cls, false, pattern, methods);
    std::sort(methods.begin(), methods.end());
    if (json) {
        std::ostringstream oss;
        oss << "{\"class\":\"" << JsonEscape(className) << "\",\"count\":" << methods.size() << ",\"methods\":[";
        for (size_t i = 0; i < methods.size(); ++i) {
            if (i) oss << ",";
            oss << "\"" << JsonEscape(methods[i]) << "\"";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    std::ostringstream oss;
    for (const auto &m : methods) oss << m << "\n";
    oss << "total=" << methods.size() << "\n";
    out = oss.str();
    return 0;
}

int ExecIvarsOnGuest(const GuestSceneCalls &calls, const std::vector<std::string> &args,
                     bool json, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe ivars <target> <Class>\n";
        return 1;
    }
    std::string className = args[2];
    std::vector<std::string> suggestions;
    void *cls = FindClassWithSuggestions(calls, className, suggestions);
    if (!cls) {
        out = "class not found: " + className + "\n";
        return 1;
    }
    unsigned int count = 0;
    SyncCurrentGuestX18();
    void **ivars = calls.copyIvarList ? calls.copyIvarList(cls, &count) : nullptr;
    struct IvarInfo { std::string name; ptrdiff_t offset; };
    std::vector<IvarInfo> items;
    if (ivars) {
        for (unsigned int i = 0; i < count; ++i) {
            SyncCurrentGuestX18();
            const char *n = calls.ivarGetName ? calls.ivarGetName(ivars[i]) : "";
            SyncCurrentGuestX18();
            ptrdiff_t off = calls.ivarGetOffset ? calls.ivarGetOffset(ivars[i]) : 0;
            items.push_back({n ? n : "", off});
        }
        free(ivars);
    }
    if (json) {
        std::ostringstream oss;
        oss << "{\"class\":\"" << JsonEscape(className) << "\",\"ivars\":[";
        for (size_t i = 0; i < items.size(); ++i) {
            if (i) oss << ",";
            oss << "{\"name\":\"" << JsonEscape(items[i].name) << "\",\"offset\":" << items[i].offset << "}";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    std::ostringstream oss;
    for (const auto &it : items) {
        oss << "+0x" << std::hex << it.offset << std::dec << " " << it.name << "\n";
    }
    oss << "total=" << items.size() << "\n";
    out = oss.str();
    return 0;
}

int ExecPoOnGuest(const GuestSceneCalls &calls, const std::vector<std::string> &args,
                  bool json, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe po <target> \"[Class sel:]\" [s:str|i:N|u:N|d:N|b:1|p:0x...|nil ...]\n";
        return 1;
    }
    ParsedTargetSpec spec;
    if (!ParseBracketExpr(args[2], spec)) {
        out = "bad expression: " + args[2] + " (expected \"[Class sel]\" or \"[0xaddr sel]\")\n";
        return 1;
    }
    void *receiver = nullptr;
    void *targetCls = nullptr;
    if (spec.isInstancePtr) {
        receiver = reinterpret_cast<void *>(spec.instancePtr);
        targetCls = calls.getObjectClass(receiver);
    } else {
        std::vector<std::string> suggestions;
        void *cls = FindClassWithSuggestions(calls, spec.className, suggestions);
        if (!cls) {
            std::ostringstream oss;
            oss << "class not found: " << spec.className;
            if (!suggestions.empty()) {
                oss << " (did you mean: ";
                for (size_t i = 0; i < suggestions.size(); ++i) {
                    if (i) oss << ", ";
                    oss << suggestions[i];
                }
                oss << ")";
            }
            oss << "\n";
            out = oss.str();
            return 1;
        }
        receiver = cls;
        targetCls = calls.getObjectClass(cls);
    }
    void *sel = calls.selector(spec.selectorName.c_str());
    void *imp = calls.lookupClassSelector(targetCls, sel);
    if (!imp) {
        using ClassGetInstMethod = void *(*)(void *, void *);
        using MethodGetImp = void *(*)(void *);
        auto getM = reinterpret_cast<ClassGetInstMethod>(
            hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_class_getInstanceMethod"), 0, 0));
        auto getI = reinterpret_cast<MethodGetImp>(
            hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_getImplementation"), 0, 0));
        if (getM && getI && targetCls) {
            SyncCurrentGuestX18();
            void *m = getM(targetCls, sel);
            if (m) {
                SyncCurrentGuestX18();
                void *raw = getI(m);
                if (raw) {
                    imp = reinterpret_cast<void *>(hm_pac_sign_pointer(
                        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(raw)), 0, 0));
                }
            }
        }
    }
    if (!imp) {
        out = "selector not found: " + spec.selectorName + "\n";
        return 1;
    }
    uint64_t callArgs[kMaxArgs]{};
    size_t nArgs = 0;
    for (size_t i = 3; i < args.size() && nArgs < kMaxArgs; ++i) {
        callArgs[nArgs++] = ParseTypedArg(calls, args[i]);
    }
    SyncCurrentGuestX18();
    uint64_t rawRet = reinterpret_cast<ObjcMethodFn>(imp)(
        receiver, sel, callArgs[0], callArgs[1], callArgs[2], callArgs[3], callArgs[4], callArgs[5]);
    std::string formatted = FormatObjcValue(calls, reinterpret_cast<void *>(rawRet));
    if (json) {
        char buf[64];
        snprintf(buf, sizeof(buf), "0x%llx", static_cast<unsigned long long>(rawRet));
        out = std::string("{\"raw\":\"") + buf + "\",\"value\":\"" + JsonEscape(formatted) + "\"}\n";
        return 0;
    }
    char buf[64];
    snprintf(buf, sizeof(buf), "0x%llx", static_cast<unsigned long long>(rawRet));
    out = formatted + " (raw=" + buf + ")\n";
    return 0;
}

int ExecHookOnGuest(const GuestSceneCalls &calls, uint32_t pid,
                    const std::vector<std::string> &args, bool isStub,
                    bool json, std::string &out) {
    if (args.size() < 3) {
        out = isStub
                  ? "usage: probe stub <target> \"-[Cls sel:]\" --ret <val> [--once|-n N] [--bt]\n"
                  : "usage: probe trace <target> \"-[Cls sel:]\" [--once|-n N] [--bt]\n";
        return 1;
    }
    bool printBt = false;
    bool once = false;
    uint32_t maxHits = 0;
    std::string stubRetStr = "0";
    for (size_t i = 3; i < args.size(); ++i) {
        if (args[i] == "--bt") printBt = true;
        else if (args[i] == "--once") once = true;
        else if (args[i] == "-n" && i + 1 < args.size()) {
            maxHits = static_cast<uint32_t>(std::strtoul(args[++i].c_str(), nullptr, 10));
        } else if (args[i] == "--ret" && i + 1 < args.size()) {
            stubRetStr = args[++i];
        }
    }

    ParsedTargetSpec spec;
    if (!ParseBracketExpr(args[2], spec) || spec.isInstancePtr) {
        out = "bad target: " + args[2] + " (expected \"-[Class sel:]\" or \"+[Class sel:]\")\n";
        return 1;
    }

    using ClassGetInstMethod = void *(*)(void *, void *);
    using MethodGetImp = void *(*)(void *);
    using MethodSetImp = void *(*)(void *, void *);
    using CopyMethodList = void **(*)(void *, unsigned int *);
    using MethodGetName = void *(*)(void *);
    using SelGetName = const char *(*)(void *);
    auto getM = reinterpret_cast<ClassGetInstMethod>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_class_getInstanceMethod"), 0, 0));
    auto getI = reinterpret_cast<MethodGetImp>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_getImplementation"), 0, 0));
    auto setI = reinterpret_cast<MethodSetImp>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_setImplementation"), 0, 0));
    auto copyM = reinterpret_cast<CopyMethodList>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_class_copyMethodList"), 0, 0));
    auto getN = reinterpret_cast<MethodGetName>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_getName"), 0, 0));
    auto selN = reinterpret_cast<SelGetName>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_sel_getName"), 0, 0));
    if (!getM || !getI || !setI || !copyM || !getN || !selN) {
        out = "objc runtime symbols unavailable\n";
        return 1;
    }

    std::vector<std::string> suggestions;
    void *baseCls = FindClassWithSuggestions(calls, spec.className, suggestions);
    if (!baseCls) {
        std::ostringstream oss;
        oss << "class not found: " << spec.className;
        if (!suggestions.empty()) {
            oss << " (did you mean: ";
            for (size_t i = 0; i < suggestions.size(); ++i) {
                if (i) oss << ", ";
                oss << suggestions[i];
            }
            oss << ")";
        }
        oss << "\n";
        out = oss.str();
        return 1;
    }

    void *targetCls = spec.isClass ? calls.getObjectClass(baseCls) : baseCls;
    std::vector<std::string> selNames;
    if (spec.selectorName.find('*') != std::string::npos ||
        spec.selectorName.find('?') != std::string::npos) {
        unsigned int count = 0;
        SyncCurrentGuestX18();
        void **list = copyM(targetCls, &count);
        if (list) {
            for (unsigned int i = 0; i < count; ++i) {
                SyncCurrentGuestX18();
                void *s = getN(list[i]);
                const char *n = s ? selN(s) : nullptr;
                if (n && WildcardMatchCI(spec.selectorName.c_str(), n)) {
                    selNames.emplace_back(n);
                }
            }
            free(list);
        }
    } else {
        selNames.push_back(spec.selectorName);
    }

    if (selNames.empty()) {
        out = "no matching selectors for " + spec.selectorName + " on " + spec.className + "\n";
        return 1;
    }

    void *stubRetPtr = nullptr;
    if (isStub) {
        stubRetPtr = reinterpret_cast<void *>(ParseTypedArg(calls, stubRetStr));
    }

    std::vector<uint32_t> installedIds;
    std::vector<std::string> skippedHighArity;
    using MethodGetNumArgs = unsigned int (*)(void *);
    auto getNumArgs = reinterpret_cast<MethodGetNumArgs>(
        hm_pac_sign_pointer(GuestObjcRuntimeSymbol("_method_getNumberOfArguments"), 0, 0));
    std::lock_guard<std::mutex> lock(g_hooksMutex);
    for (const auto &sName : selNames) {
        void *sel = calls.selector(sName.c_str());
        SyncCurrentGuestX18();
        void *m = getM(targetCls, sel);
        if (!m) continue;
        if (getNumArgs) {
            SyncCurrentGuestX18();
            // Trampoline forwards x0..x7 (self, _cmd, and 6 args). Skip methods with
            // stack-packed Darwin args to avoid corrupting caller arguments.
            if (getNumArgs(m) > 8) {
                skippedHighArity.push_back(sName);
                continue;
            }
        }
        size_t freeIdx = kMaxTrampolineSlots;
        for (size_t i = 0; i < kMaxTrampolineSlots; ++i) {
            if (!g_hookSlots[i].inUse.load(std::memory_order_relaxed)) {
                freeIdx = i;
                break;
            }
        }
        if (freeIdx == kMaxTrampolineSlots) break;
        SyncCurrentGuestX18();
        void *oldImp = getI(m);
        uint64_t rawOld = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(oldImp));
        void *signedOld = reinterpret_cast<void *>(hm_pac_sign_pointer(rawOld, 0, 0));

        HookSlot &slot = g_hookSlots[freeIdx];
        slot.id = g_nextHookId.fetch_add(1, std::memory_order_relaxed);
        slot.pid = pid;
        slot.isStub = isStub;
        slot.isClassMethod = spec.isClass;
        slot.printBt = printBt;
        slot.once = once;
        slot.maxHits = maxHits;
        slot.hits.store(0, std::memory_order_relaxed);
        slot.className = spec.className;
        slot.selectorName = sName;
        slot.cls = targetCls;
        slot.sel = sel;
        slot.rawOrigImp = reinterpret_cast<void *>(rawOld);
        slot.origImp = signedOld;
        slot.stubRetPtr = stubRetPtr;
        slot.inUse.store(true, std::memory_order_release);
        slot.active.store(true, std::memory_order_release);

        void *signedTramp = reinterpret_cast<void *>(
            hm_pac_sign_pointer(reinterpret_cast<uint64_t>(kTrampolines[freeIdx]), 0, 0));
        SyncCurrentGuestX18();
        setI(m, signedTramp);
        installedIds.push_back(slot.id);
    }

    if (installedIds.empty()) {
        if (!skippedHighArity.empty()) {
            out = "skipped high-arity selector (>6 args, Darwin stack args unsupported): " +
                  skippedHighArity[0] + "\n";
        } else {
            out = "no hooks installed (selector missing or trampoline pool full)\n";
        }
        return 1;
    }

    if (json) {
        std::ostringstream oss;
        oss << "{\"installed\":[";
        for (size_t i = 0; i < installedIds.size(); ++i) {
            if (i) oss << ",";
            oss << installedIds[i];
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    std::ostringstream oss;
    oss << (isStub ? "stub" : "trace") << " installed id=";
    for (size_t i = 0; i < installedIds.size(); ++i) {
        if (i) oss << ",";
        oss << installedIds[i];
    }
    oss << " count=" << installedIds.size() << "\n";
    out = oss.str();
    return 0;
}

#endif // __aarch64__ && HM_HAS_AOT_TARGET

// ---------------------------------------------------------------------------
// Immediate (non-guest-thread) commands: sym, dump, list, rm, log, clear, help
// ---------------------------------------------------------------------------

int ExecHelp(std::string &out) {
    out =
        "probe - native dynamic ObjC debugger (zero JS / zero JIT)\n"
        "  probe ps [filter] [--json]\n"
        "  probe classes <target> [pattern] [--json]\n"
        "  probe methods <target> <Class> [pattern] [--json]\n"
        "  probe ivars <target> <Class> [--json]\n"
        "  probe po <target> \"[Class sel:]\" [s:str|i:N|u:N|d:N|b:1|p:0x...|nil]\n"
        "  probe trace <target> \"-[Cls sel:*]\" [--bt] [-n N] [--once]\n"
        "  probe stub <target> \"-[Cls sel:]\" --ret <val> [--bt] [-n N] [--once]\n"
        "  probe list [target] [--json] | probe rm <id|all> | probe log [id] [-n N] | probe clear\n"
        "  probe sym <target> <0xaddr|cache+0xoff> | probe dump <target> <0xaddr> [len]\n"
        "  probe watch <target> <0xaddr> [size] [max_hits] | probe unwatch <target> <0xaddr|all>\n";
    return 0;
}

int ExecWatch(uint32_t pid, const std::vector<std::string> &args, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe watch <target> <0xaddr> [size] [max_hits]\n";
        return 1;
    }
    uint64_t addr = 0;
    if (!ParseHexOrDecU64(args[2], addr)) {
        out = "bad address: " + args[2] + "\n";
        return 1;
    }
    size_t size = 8;
    if (args.size() >= 4) {
        uint64_t s = 8;
        if (ParseHexOrDecU64(args[3], s)) size = static_cast<size_t>(s);
    }
    uint32_t maxHits = 1;
    if (args.size() >= 5) {
        uint64_t m = 1;
        if (ParseHexOrDecU64(args[4], m)) maxHits = static_cast<uint32_t>(m);
    }
    return WatchpointAdd(pid, static_cast<uintptr_t>(addr), size, maxHits, out);
}

int ExecUnwatch(uint32_t pid, const std::vector<std::string> &args, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe unwatch <target> <0xaddr|all>\n";
        return 1;
    }
    if (args[2] == "all") {
        return WatchpointRemove(pid, 0, true, out);
    }
    uint64_t addr = 0;
    if (!ParseHexOrDecU64(args[2], addr)) {
        out = "bad address: " + args[2] + "\n";
        return 1;
    }
    return WatchpointRemove(pid, static_cast<uintptr_t>(addr), false, out);
}

int ExecWatches(uint32_t filterPid, bool json, std::string &out) {
    std::vector<WatchpointInfo> items;
    WatchpointList(filterPid, items);
    std::ostringstream oss;
    if (json) {
        oss << "{\"watchpoints\":[";
        for (size_t i = 0; i < items.size(); ++i) {
            if (i) oss << ",";
            const auto &w = items[i];
            char abuf[32], pbuf[32];
            snprintf(abuf, sizeof(abuf), "0x%llx", static_cast<unsigned long long>(w.startAddr));
            snprintf(pbuf, sizeof(pbuf), "0x%llx", static_cast<unsigned long long>(w.pageBase));
            oss << "{\"slot\":" << w.slot << ",\"pid\":" << w.pid
                << ",\"addr\":\"" << abuf << "\",\"size\":" << w.size
                << ",\"page\":\"" << pbuf << "\",\"pageLen\":" << w.pageLen
                << ",\"hits\":" << w.hitCount << ",\"maxHits\":" << w.maxHits << "}";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    if (items.empty()) {
        out = "(no active watchpoints)\n";
        return 0;
    }
    for (const auto &w : items) {
        char line[192];
        snprintf(line, sizeof(line),
            "#%u pid=%u addr=0x%llx size=%zu page=0x%llx+%zu hits=%u/%u\n",
            w.slot, w.pid, static_cast<unsigned long long>(w.startAddr), w.size,
            static_cast<unsigned long long>(w.pageBase), w.pageLen, w.hitCount, w.maxHits);
        oss << line;
    }
    out = oss.str();
    return 0;
}

int ExecDump(const std::vector<std::string> &args, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe dump <target> <0xaddr> [len]\n";
        return 1;
    }
    uint64_t addr = 0;
    if (!ParseHexOrDecU64(args[2], addr)) {
        out = "bad address: " + args[2] + "\n";
        return 1;
    }
    size_t len = 64;
    if (args.size() >= 4) {
        uint64_t l = 64;
        if (ParseHexOrDecU64(args[3], l)) len = std::clamp<size_t>(static_cast<size_t>(l), 1, 4096);
    }
    std::vector<uint8_t> buf(len);
    ssize_t n = SafeReadMem(addr, buf.data(), len);
    if (n <= 0) {
        out = "dump failed reading " + args[2] + "\n";
        return 1;
    }
    buf.resize(static_cast<size_t>(n));
    std::ostringstream oss;
    char line[128];
    for (size_t off = 0; off < buf.size(); off += 16) {
        int pos = snprintf(line, sizeof(line), "%016llx  ", static_cast<unsigned long long>(addr + off));
        for (size_t i = 0; i < 16; ++i) {
            if (off + i < buf.size()) pos += snprintf(line + pos, sizeof(line) - pos, "%02x ", buf[off + i]);
            else pos += snprintf(line + pos, sizeof(line) - pos, "   ");
        }
        pos += snprintf(line + pos, sizeof(line) - pos, " ");
        for (size_t i = 0; i < 16 && off + i < buf.size(); ++i) {
            unsigned char c = buf[off + i];
            line[pos++] = (c >= 32 && c < 127) ? static_cast<char>(c) : '.';
        }
        line[pos++] = '\n';
        line[pos] = '\0';
        oss << line;
    }
    out = oss.str();
    return 0;
}

int ExecSym(const std::vector<std::string> &args, bool json, std::string &out) {
    if (args.size() < 3) {
        out = "usage: probe sym <target> <0xaddr|cache+0xoff>\n";
        return 1;
    }
    uint64_t addr = 0;
    if (!ParseHexOrDecU64(args[2], addr)) {
        out = "bad address: " + args[2] + "\n";
        return 1;
    }
    std::string sym = FormatSymbol(addr);
    if (json) {
        char buf[32];
        snprintf(buf, sizeof(buf), "0x%llx", static_cast<unsigned long long>(addr));
        out = std::string("{\"addr\":\"") + buf + "\",\"symbol\":\"" + JsonEscape(sym) + "\"}\n";
    } else {
        out = sym + "\n";
    }
    return 0;
}

int ExecList(uint32_t filterPid, bool json, std::string &out) {
    std::lock_guard<std::mutex> lock(g_hooksMutex);
    std::ostringstream oss;
    if (json) {
        oss << "{\"hooks\":[";
        bool first = true;
        for (const auto &s : g_hookSlots) {
            if (!s.inUse.load(std::memory_order_relaxed)) continue;
            if (filterPid && s.pid != filterPid) continue;
            if (!first) oss << ",";
            first = false;
            oss << "{\"id\":" << s.id << ",\"pid\":" << s.pid
                << ",\"kind\":\"" << (s.isStub ? "stub" : "trace")
                << "\",\"active\":" << (s.active.load(std::memory_order_relaxed) ? "true" : "false")
                << ",\"hits\":" << s.hits.load(std::memory_order_relaxed)
                << ",\"target\":\"" << (s.isClassMethod ? "+" : "-") << "["
                << JsonEscape(s.className) << " " << JsonEscape(s.selectorName) << "]\"}";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    size_t count = 0;
    for (const auto &s : g_hookSlots) {
        if (!s.inUse.load(std::memory_order_relaxed)) continue;
        if (filterPid && s.pid != filterPid) continue;
        ++count;
        oss << "#" << s.id << " pid=" << s.pid
            << " " << (s.isStub ? "stub" : "trace")
            << " " << (s.active.load(std::memory_order_relaxed) ? "ON" : "DONE")
            << " hits=" << s.hits.load(std::memory_order_relaxed)
            << " " << (s.isClassMethod ? "+" : "-") << "[" << s.className << " " << s.selectorName << "]\n";
    }
    if (count == 0) oss << "(no active hooks)\n";
    out = oss.str();
    return 0;
}

int ExecRm(const std::vector<std::string> &args, std::string &out) {
    if (args.size() < 2) {
        out = "usage: probe rm <id|all>\n";
        return 1;
    }
    bool all = (args[1] == "all");
    uint32_t targetId = all ? 0 : static_cast<uint32_t>(std::strtoul(args[1].c_str(), nullptr, 10));
    std::lock_guard<std::mutex> lock(g_hooksMutex);
    size_t removed = 0;
    for (auto &s : g_hookSlots) {
        if (!s.inUse.load(std::memory_order_relaxed)) continue;
        if (!all && s.id != targetId) continue;
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
        RestoreHookSlotLocked(s);
#else
        s.active.store(false, std::memory_order_release);
        s.inUse.store(false, std::memory_order_release);
#endif
        ++removed;
    }
    out = "removed " + std::to_string(removed) + " hook(s)\n";
    return 0;
}

int ExecLog(const std::vector<std::string> &args, bool json, std::string &out) {
    uint32_t filterId = 0;
    size_t limit = 50;
    uint64_t sinceSeq = 0;
    for (size_t i = 1; i < args.size(); ++i) {
        if (args[i] == "-n" && i + 1 < args.size()) {
            limit = std::clamp<size_t>(std::strtoul(args[++i].c_str(), nullptr, 10), 1, kMaxLogEntries);
        } else if (args[i] == "--since" && i + 1 < args.size()) {
            sinceSeq = std::strtoull(args[++i].c_str(), nullptr, 10);
        } else if (std::isdigit(static_cast<unsigned char>(args[i][0]))) {
            filterId = static_cast<uint32_t>(std::strtoul(args[i].c_str(), nullptr, 10));
        }
    }
    std::lock_guard<std::mutex> lock(g_logMutex);
    std::vector<const ProbeLogEntry *> matched;
    for (const auto &e : g_logRing) {
        if (e.seq <= sinceSeq) continue;
        if (filterId && e.hookId != filterId) continue;
        matched.push_back(&e);
    }
    size_t start = matched.size() > limit ? matched.size() - limit : 0;
    if (json) {
        std::ostringstream oss;
        oss << "{\"entries\":[";
        for (size_t i = start; i < matched.size(); ++i) {
            if (i > start) oss << ",";
            oss << "{\"seq\":" << matched[i]->seq << ",\"ts\":" << matched[i]->tsMs
                << ",\"id\":" << matched[i]->hookId << ",\"pid\":" << matched[i]->pid
                << ",\"text\":\"" << JsonEscape(matched[i]->text) << "\"}";
        }
        oss << "]}\n";
        out = oss.str();
        return 0;
    }
    std::ostringstream oss;
    for (size_t i = start; i < matched.size(); ++i) {
        oss << matched[i]->text << "\n";
    }
    out = oss.str();
    return 0;
}

void WriteOut(char *out, size_t out_cap, const std::string &s) {
    if (!out || out_cap == 0) return;
    size_t n = std::min(s.size(), out_cap - 1);
    if (n > 0) memcpy(out, s.data(), n);
    out[n] = '\0';
}

} // namespace
} // namespace hm::probe

extern "C" {

bool hm_probe_has_pending_pid(uint32_t pid) {
    if (hm::probe::g_globalPendingCount.load(std::memory_order_relaxed) == 0) {
        return false;
    }
    for (const auto &slot : hm::probe::g_pendingPidSlots) {
        if (slot.pid.load(std::memory_order_relaxed) == pid &&
            slot.count.load(std::memory_order_relaxed) > 0) {
            return true;
        }
    }
    return false;
}

uint64_t hm_probe_log_seq(void) {
    return hm::probe::g_logSeq.load(std::memory_order_acquire);
}

void hm_probe_drain_pid(uint32_t pid) {
#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
    std::deque<std::shared_ptr<hm::probe::ProbeRequest>> batch;
    {
        std::lock_guard<std::mutex> lock(hm::probe::g_queueMutex);
        auto it = hm::probe::g_pidQueues.find(pid);
        if (it == hm::probe::g_pidQueues.end() || it->second.empty()) return;
        batch.swap(it->second);
    }
    hm::probe::DecPendingPid(pid, static_cast<uint32_t>(batch.size()));
    hm::probe::GuestSceneCalls calls;
    while (!batch.empty()) {
        auto req = std::move(batch.front());
        batch.pop_front();
        const std::string &cmd = req->args.empty() ? "" : req->args[0];
        std::string result;
        int status = 0;
        if (cmd == "classes") {
            status = hm::probe::ExecClassesOnGuest(calls, req->args, req->json, result);
        } else if (cmd == "methods") {
            status = hm::probe::ExecMethodsOnGuest(calls, req->args, req->json, result);
        } else if (cmd == "ivars") {
            status = hm::probe::ExecIvarsOnGuest(calls, req->args, req->json, result);
        } else if (cmd == "po") {
            status = hm::probe::ExecPoOnGuest(calls, req->args, req->json, result);
        } else if (cmd == "trace") {
            status = hm::probe::ExecHookOnGuest(calls, pid, req->args, false, req->json, result);
        } else if (cmd == "stub") {
            status = hm::probe::ExecHookOnGuest(calls, pid, req->args, true, req->json, result);
        } else {
            result = "unknown guest probe command: " + cmd + "\n";
            status = 1;
        }
        {
            std::lock_guard<std::mutex> lock(req->mutex);
            req->output = std::move(result);
            req->status = status;
            req->done = true;
        }
        req->cv.notify_one();
    }
#else
    (void)pid;
#endif
}

void hm_probe_cleanup_pid(uint32_t pid) {
    hm::probe::WatchpointCleanupPid(pid);
    {
        std::lock_guard<std::mutex> lock(hm::probe::g_hooksMutex);
        for (auto &s : hm::probe::g_hookSlots) {
            if (s.inUse.load(std::memory_order_relaxed) && s.pid == pid) {
                s.active.store(false, std::memory_order_release);
                s.inUse.store(false, std::memory_order_release);
                s.cls = nullptr;
                s.sel = nullptr;
                s.origImp = nullptr;
                s.rawOrigImp = nullptr;
            }
        }
    }
    std::deque<std::shared_ptr<hm::probe::ProbeRequest>> dropped;
    {
        std::lock_guard<std::mutex> lock(hm::probe::g_queueMutex);
        auto it = hm::probe::g_pidQueues.find(pid);
        if (it != hm::probe::g_pidQueues.end()) {
            dropped.swap(it->second);
            hm::probe::g_pidQueues.erase(it);
        }
    }
    if (!dropped.empty()) {
        hm::probe::DecPendingPid(pid, static_cast<uint32_t>(dropped.size()));
    }
    for (auto &req : dropped) {
        std::lock_guard<std::mutex> lock(req->mutex);
        req->output = "process exited before probe completed\n";
        req->status = 1;
        req->done = true;
        req->cv.notify_one();
    }
}

int hm_probe_exec(uint32_t pid, const char *cmdline, char *out, size_t out_cap) {
    auto rawArgs = hm::probe::SplitArgs(cmdline);
    bool json = false;
    std::vector<std::string> args;
    for (auto &a : rawArgs) {
        if (a == "--json") json = true;
        else args.push_back(std::move(a));
    }

    std::string result;
    if (args.empty() || args[0] == "help" || args[0] == "-h" || args[0] == "--help") {
        hm::probe::ExecHelp(result);
        hm::probe::WriteOut(out, out_cap, result);
        return 0;
    }

    const std::string &cmd = args[0];
    int status = 0;
    if (cmd == "dump") {
        status = hm::probe::ExecDump(args, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "watch") {
        status = hm::probe::ExecWatch(pid, args, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "unwatch") {
        status = hm::probe::ExecUnwatch(pid, args, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "watches") {
        status = hm::probe::ExecWatches(pid, json, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "sym") {
        status = hm::probe::ExecSym(args, json, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "list") {
        status = hm::probe::ExecList(pid, json, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "rm") {
        status = hm::probe::ExecRm(args, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "log") {
        status = hm::probe::ExecLog(args, json, result);
        hm::probe::WriteOut(out, out_cap, result);
        return status;
    }
    if (cmd == "clear") {
        std::lock_guard<std::mutex> lock(hm::probe::g_logMutex);
        hm::probe::g_logRing.clear();
        hm::probe::WriteOut(out, out_cap, "probe log cleared\n");
        return 0;
    }

    if (pid == 0) {
        hm::probe::WriteOut(out, out_cap, "target pid required for: " + cmd + "\n");
        return 1;
    }

    auto req = std::make_shared<hm::probe::ProbeRequest>();
    req->args = std::move(args);
    req->json = json;
    {
        std::lock_guard<std::mutex> lock(hm::probe::g_queueMutex);
        hm::probe::g_pidQueues[pid].push_back(req);
    }
    hm::probe::IncPendingPid(pid);

    std::unique_lock<std::mutex> lock(req->mutex);
    bool finished = req->cv.wait_for(
        lock, std::chrono::milliseconds(hm::probe::kDefaultTimeoutMs), [&] { return req->done; });
    if (!finished) {
        // Remove from queue if still pending.
        bool removed = false;
        {
            std::lock_guard<std::mutex> qlock(hm::probe::g_queueMutex);
            auto it = hm::probe::g_pidQueues.find(pid);
            if (it != hm::probe::g_pidQueues.end()) {
                auto &q = it->second;
                auto pos = std::find(q.begin(), q.end(), req);
                if (pos != q.end()) {
                    q.erase(pos);
                    removed = true;
                }
            }
        }
        if (removed) hm::probe::DecPendingPid(pid, 1);
        char msg[256];
        snprintf(msg, sizeof(msg),
            "timeout (%ums): pid=%u did not reach a guest syscall boundary (likely idle/blocked in mach_msg/kevent). Trigger activity in the app and retry, or use dump/sym for instant host reads.\n",
            hm::probe::kDefaultTimeoutMs, pid);
        hm::probe::WriteOut(out, out_cap, msg);
        return 1;
    }
    hm::probe::WriteOut(out, out_cap, req->output);
    return req->status;
}

} // extern "C"
