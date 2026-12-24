#include "internal.h"

namespace hm::probe {
void AuditXpcServiceNames(const HmDarwinTrap &frame, bool dispatched)
{
    if (frame.number != -47 || !(frame.arguments[1] & 1)) return;
    const auto *request = inspectingUiSnapshot ? uiSnapshot.machSendRequest : machSendRequest;
    const auto size = inspectingUiSnapshot ? uiSnapshot.machSendRequestSize : machSendRequestSize;
    auto word = [&](size_t offset) {
        uint32_t value = 0;
        if (offset <= size && size - offset >= sizeof(value))
            std::memcpy(&value, request + offset, sizeof(value));
        return value;
    };
    size_t payload = 24;
    for (; payload + 12 <= size; payload += 4)
        if (word(payload) == 0x40585043 && word(payload + 4) == 5 &&
                word(payload + 8) == 0xf000) break;
    if (payload + 12 > size) return;
    for (size_t offset = payload + 20; offset + 16 <= size; offset += 4) {
        if (std::memcmp(request + offset, "name\0\0\0\0", 8) || word(offset + 8) != 0x9000) continue;
        const auto length = word(offset + 12);
        if (length < 5 || length > 256 || length > size - offset - 16) continue;
        const auto *name = request + offset + 16;
        if (std::memcmp(name, "com.", 4) || name[length - 1]) continue;
        bool valid = true;
        for (size_t i = 0; i + 1 < length; ++i) {
            const auto c = name[i];
            if (!((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                    (c >= '0' && c <= '9') || c == '.' || c == '-' || c == '_')) valid = false;
        }
        if (!valid) continue;
        size_t slot = 0;
        for (; slot < CurrentSession().xpcServiceNameCount; ++slot) {
            const auto &entry = CurrentSession().xpcServiceNames[slot];
            if (entry.inspector == inspectingUiSnapshot && entry.destination == uint32_t(frame.arguments[3]) &&
                    entry.dispatched == dispatched && entry.result == frame.result[0] &&
                    !std::strcmp(entry.name, reinterpret_cast<const char *>(name))) break;
        }
        if (slot == CurrentSession().xpcServiceNameCount) {
            if (slot == std::size(CurrentSession().xpcServiceNames)) { ++CurrentSession().xpcServiceNameDropped; continue; }
            ++CurrentSession().xpcServiceNameCount;
            auto &entry = CurrentSession().xpcServiceNames[slot];
            std::memcpy(entry.name, name, length);
            entry.fullSize = size;
            entry.capturedSize = size < sizeof(entry.request) ? size : sizeof(entry.request);
            std::memcpy(entry.request, request, entry.capturedSize);
            if (frame.arguments[1] & (1ULL << 32))
                hm_guest_copy_in(activeGuest, frame.arguments[0], entry.vectors, sizeof(entry.vectors));
            entry.destination = uint32_t(frame.arguments[3]);
            std::copy(std::begin(frame.arguments), std::end(frame.arguments), entry.arguments);
            entry.result = frame.result[0];
            entry.inspector = inspectingUiSnapshot;
            entry.dispatched = dispatched;
        }
        ++CurrentSession().xpcServiceNames[slot].calls;
    }
}
void AuditKeventChanges(const HmDarwinTrap &frame)
{
    if (!activeGuest || frame.arguments[2] > 64) return;
    for (size_t i = 0; i < frame.arguments[2]; ++i) {
        if (keventCallCount == std::size(keventCalls)) { ++keventCallDropped; continue; }
        KeventCallAudit record;
        record.workloop = frame.number == 375 ? frame.arguments[0] : 0;
        record.syscallFlags = frame.arguments[7];
        record.scene = inspectingUiSnapshot;
        if (!hm_guest_copy_in(activeGuest, frame.arguments[1] + i * 72,
                reinterpret_cast<uint8_t *>(record.words), sizeof(record.words)))
            keventCalls[keventCallCount++] = record;
    }
}

extern "C" void hm_guest_console(const void *, uint32_t fd, const uint8_t *bytes, size_t size)
{
    auto *output = inspectingUiSnapshot ? uiSnapshot.console : guestConsole;
    const size_t capacity = inspectingUiSnapshot ? sizeof(uiSnapshot.console) : sizeof(guestConsole);
    auto &used = inspectingUiSnapshot ? uiSnapshot.consoleSize : guestConsoleSize;
    if (!bytes || !size) return;
    if (memmem(bytes, size, "containerViewDrawRect", 21) != nullptr) {
        CurrentSession().g_swiftUIRedLayerReady.store(true, std::memory_order_release);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosScene",
            "Observed containerViewDrawRect in console! SwiftUI layout complete! Arming immediate scene snapshot!");
    }
    // Keep the complete existing recent-console capture below. Mirroring every
    // write into HiLog can produce tens of thousands of entries per second,
    // exhaust its process quota, and obscure the scene diagnostics themselves.
    // A bounded structured probe channel survives the startup-console cap.
    // This is diagnostic transport only; it does not schedule or render views.
    constexpr char probePrefix[] = "[HarmoniosProbe] ";
    constexpr char dualGuestPrefix[] = "DUAL_GUEST_JSON ";
    auto &probeMirrors = CurrentSession().probeConsoleMirrors;
    const auto *line = reinterpret_cast<const char *>(bytes);
    const auto *end = line + size;
    while (line < end && probeMirrors.load(std::memory_order_relaxed) < 128) {
        const auto *newline = static_cast<const char *>(std::memchr(line, '\n', end - line));
        if (!newline) break;
        const auto length = static_cast<size_t>(newline - line);
        constexpr size_t prefixLength = sizeof(probePrefix) - 1;
        const bool dualGuest = length > prefixLength + sizeof(dualGuestPrefix) - 1 &&
            !std::memcmp(line + prefixLength, dualGuestPrefix, sizeof(dualGuestPrefix) - 1);
        const size_t jsonOffset = prefixLength + (dualGuest ? sizeof(dualGuestPrefix) - 1 : 0);
        if (length > jsonOffset && length <= 2048 && line[jsonOffset] == '{' &&
                newline[-1] == '}' && !std::memcmp(line, probePrefix, prefixLength) &&
                probeMirrors.fetch_add(1, std::memory_order_relaxed) < 128) {
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosProbe",
                "%{public}.*s", static_cast<int>(length), line);
        }
        line = newline + 1;
    }
    const bool afterAppEntry = CurrentSession().appEntryNs.load(std::memory_order_relaxed) != 0;
    const auto mirror = CurrentSession().guestConsoleMirrors.fetch_add(1, std::memory_order_relaxed);
    const bool isEarlyVpmTrace = (fd == 2) && (
        memmem(bytes, size, "VPM ", 4) != nullptr ||
        memmem(bytes, size, "SimFB", 5) != nullptr ||
        memmem(bytes, size, "SimIOServiceOpen", 16) != nullptr ||
        memmem(bytes, size, "SimXpcWait", 10) != nullptr ||
        memmem(bytes, size, "SimSendFail", 11) != nullptr ||
        memmem(bytes, size, "backboardd[", 11) != nullptr ||
        memmem(bytes, size, "widgetkit", 9) != nullptr ||
        memmem(bytes, size, "WidgetArchive", 13) != nullptr);
    if (!afterAppEntry && !isEarlyVpmTrace) {
        if (mirror < 32) {
            OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                "guest %{public}s: %{public}.*s", fd == 2 ? "stderr" : "stdout",
                static_cast<int>(size), reinterpret_cast<const char *>(bytes));
        }
    } else {
        const auto *text = reinterpret_cast<const char *>(bytes);
        const bool isVpmTrace = (fd == 2) && (
            memmem(bytes, size, "VPM ", 4) != nullptr ||
            memmem(bytes, size, "SimFB", 5) != nullptr ||
            memmem(bytes, size, "SimIOServiceOpen", 16) != nullptr ||
            memmem(bytes, size, "SimXpcWait", 10) != nullptr ||
            memmem(bytes, size, "SimLaunchd", 10) != nullptr ||
            memmem(bytes, size, "SimBackboard", 12) != nullptr ||
            memmem(bytes, size, "SimSpringBoard", 14) != nullptr ||
            memmem(bytes, size, "backboardd[", 11) != nullptr ||
            memmem(bytes, size, "SpringBoard[", 12) != nullptr ||
            memmem(bytes, size, "widgetkit", 9) != nullptr ||
            memmem(bytes, size, "WidgetArchive", 13) != nullptr ||
            (memmem(bytes, size, "druid", 5) != nullptr && memmem(bytes, size, "CFPreferences", 13) == nullptr) ||
            memmem(bytes, size, "containermanagerd", 17) != nullptr);
        const bool isNoise = !isVpmTrace && (fd == 2) && (
            (size >= 15 && !std::memcmp(text, "[open-attempt] ", 15)) ||
            (size >= 14 && !std::memcmp(text, "[open failed] ", 14)) ||
            (size >= 7 && !std::memcmp(text, "[open] ", 7)) ||
            (size >= 8 && !std::memcmp(text, " -> err=", 8)) ||
            (size >= 9 && !std::memcmp(text, "xpc send:", 9)) ||
            (size >= 10 && !std::memcmp(text, "local XPC:", 10)) ||
            (size >= 25 && !std::memcmp(text, "bootstrap lookup request:", 25)) ||
            (size >= 26 && !std::memcmp(text, "SceneReceive undeliverable", 26)) ||
            (size == 1 && text[0] == '\n') ||
            (size > 0 && text[0] == '/'));
        const bool isHighPriority = (fd == 2) && !isNoise && (
            isVpmTrace ||
            memmem(bytes, size, "FATAL", 5) != nullptr ||
            memmem(bytes, size, "Check failed", 12) != nullptr ||
            memmem(bytes, size, "Impeller", 8) != nullptr ||
            memmem(bytes, size, "Assertion", 9) != nullptr ||
            memmem(bytes, size, "Terminating", 11) != nullptr ||
            memmem(bytes, size, "KV", 2) != nullptr);
        if (!isNoise || isHighPriority) {
            static std::atomic<uint64_t> postStdoutMirrors {0};
            static std::atomic<uint64_t> postStderrMirrors {0};
            static std::atomic<uint64_t> postHighMirrors {0};
            static std::atomic<uint64_t> postAppCache {0};
            const uint64_t cacheBase = CurrentSession().g_guestBegin;
            if (postAppCache.exchange(cacheBase, std::memory_order_relaxed) != cacheBase) {
                postStdoutMirrors.store(0, std::memory_order_relaxed);
                postStderrMirrors.store(0, std::memory_order_relaxed);
                postHighMirrors.store(0, std::memory_order_relaxed);
            }
            if (isHighPriority && postHighMirrors.fetch_add(1, std::memory_order_relaxed) < 2048) {
                OH_LOG_Print(LOG_APP, LOG_ERROR, 0x484d, "HarmoniosGuest",
                    "app stderr[fatal]: %{public}.*s", static_cast<int>(size), text);
            } else {
                auto &counter = (fd == 1) ? postStdoutMirrors : postStderrMirrors;
                const auto postCount = counter.fetch_add(1, std::memory_order_relaxed);
                if (postCount < 256) {
                    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosGuest",
                        "app %{public}s: %{public}.*s", fd == 2 ? "stderr" : "stdout",
                        static_cast<int>(size), text);
                } else if (postCount == 256) {
                    OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosGuest",
                        "App %{public}s mirror limit reached; recent bytes remain in the final report",
                        fd == 2 ? "stderr" : "stdout");
                }
            }
        }
    }
    const auto *rawText = reinterpret_cast<const char *>(bytes);
    const bool isOpenTrace = (fd == 2) && (
        (size >= 15 && !std::memcmp(rawText, "[open-attempt] ", 15)) ||
        (size >= 14 && !std::memcmp(rawText, "[open failed] ", 14)) ||
        (size >= 7 && !std::memcmp(rawText, "[open] ", 7)) ||
        (size >= 8 && !std::memcmp(rawText, " -> err=", 8)));
    if (isOpenTrace) {
        return;
    }
    const char prefix[] = "[guest stderr] ";
    const size_t prefixSize = fd == 2 ? sizeof(prefix) - 1 : 0;
    const size_t keep = std::min(size, capacity - 1 - prefixSize);
    const size_t needed = prefixSize + keep;
    // Keep the recent console tail: early logging-plist misses must not
    // crowd out a later UIKit exception or abort reason. Storage stays fixed.
    if (used + needed > capacity - 1) {
        const size_t drop = used + needed - (capacity - 1);
        std::memmove(output, output + drop, used - drop);
        used -= drop;
    }
    if (prefixSize) {
        std::memcpy(output + used, prefix, prefixSize);
        used += prefixSize;
    }
    for (size_t i = size - keep; i < size; ++i) {
        const char ch = static_cast<char>(bytes[i]);
        output[used++] = ch >= 32 || ch == '\n' || ch == '\t' ? ch : '?';
    }
    output[used] = 0;
}
void RecordTrap(uintptr_t pc, uintptr_t caller, const HmDarwinTrap &frame, bool dispatched,
    uint64_t indirect)
{
    // Keep both traces independent, including the ring cursor and budget.
    auto *records = inspectingUiSnapshot ? uiSnapshot.trace : trapTrace;
    const size_t capacity = inspectingUiSnapshot ? std::size(uiSnapshot.trace) : trapTraceCapacity;
    auto &count = inspectingUiSnapshot ? uiSnapshot.traceCount : trapTraceCount;
    auto &next = inspectingUiSnapshot ? uiSnapshot.traceNext : trapTraceNext;
    const size_t slot = count < capacity ? count++ : next;

    uint64_t tsUs = 0;
    struct timespec ts {};
    if (clock_gettime(CLOCK_MONOTONIC, &ts) == 0) {
        tsUs = static_cast<uint64_t>(ts.tv_sec) * 1000000ULL +
               static_cast<uint64_t>(ts.tv_nsec) / 1000ULL;
    }

    uint32_t remotePort = 0;
    uint32_t replyPort = 0;
    uint32_t msgId = 0;
    if (frame.number == -47) {
        // mach_msg2_trap(data, option64, msgh_bits_and_send_size,
        //                msgh_remote_and_local_port, msgh_voucher_and_id,
        //                desc_count_and_rcv_name, rcv_size_and_priority, timeout)
        remotePort = static_cast<uint32_t>(frame.arguments[3]);
        replyPort = static_cast<uint32_t>(frame.arguments[3] >> 32);
        msgId = static_cast<uint32_t>(frame.arguments[4] >> 32);
        const bool isRecv = (frame.arguments[1] & 2ULL) != 0;
        const bool isVector = (frame.arguments[1] & (1ULL << 32)) != 0;
        if (isRecv && !isVector && frame.result[0] == 0 && activeGuest &&
                frame.arguments[0] && remotePort == 0 && msgId == 0) {
            uint32_t hdr[6] {};
            if (hm_guest_copy_in(activeGuest, frame.arguments[0],
                    reinterpret_cast<uint8_t *>(hdr), sizeof(hdr)) == 0) {
                remotePort = hdr[2];
                replyPort = hdr[3];
                msgId = hdr[5];
            }
        }
        if (replyPort == 0 && isRecv) {
            replyPort = static_cast<uint32_t>(frame.arguments[5] >> 32);
        }
    } else if (frame.number == -31) {
        // mach_msg_trap(msg, option, send_size, rcv_size, rcv_name, timeout, notify)
        if (activeGuest && frame.arguments[0]) {
            uint32_t hdr[6] {};
            if (hm_guest_copy_in(activeGuest, frame.arguments[0],
                    reinterpret_cast<uint8_t *>(hdr), sizeof(hdr)) == 0) {
                remotePort = hdr[2];
                replyPort = hdr[3];
                msgId = hdr[5];
            }
        }
        if (replyPort == 0 && (frame.arguments[1] & 2ULL)) {
            replyPort = static_cast<uint32_t>(frame.arguments[4]);
        }
    }

    TrapRecord rec {};
    rec.sequence = static_cast<uint64_t>(trapCount + 1);
    rec.tsUs = tsUs;
    rec.number = frame.number;
    rec.pc = pc;
    rec.caller = caller;
    std::copy(std::begin(frame.arguments), std::end(frame.arguments), std::begin(rec.arguments));
    rec.indirect = indirect;
    rec.result[0] = frame.result[0];
    rec.result[1] = frame.result[1];
    rec.remotePort = remotePort;
    rec.replyPort = replyPort;
    rec.msgId = msgId;
    rec.dispatched = dispatched;
    records[slot] = rec;
    if (count == capacity) next = (slot + 1) % capacity;
}

} // namespace hm::probe
