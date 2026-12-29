#include "urlsession_kit.h"
#include "weatherkit_bridge.h"

#include "../../session_state.h"

#include <atomic>
#include <cstdio>
#include <cstring>
#include <deque>
#include <mutex>
#include <string>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
extern "C" {
struct HmHttpHeaderKV {
    const char *name;
    size_t name_len;
    const char *value;
    size_t value_len;
};
using HmHttpCompleteCb = void (*)(
    uint64_t request_id,
    int32_t status_code,
    const char *headers_json,
    size_t headers_json_len,
    const uint8_t *body,
    size_t body_len,
    int32_t error_code,
    const char *error_msg,
    size_t error_msg_len);
bool hm_rust_http_submit(
    uint64_t request_id,
    const char *method,
    size_t method_len,
    const char *url,
    size_t url_len,
    const HmHttpHeaderKV *headers,
    size_t header_count,
    const uint8_t *body,
    size_t body_len,
    uint32_t timeout_ms,
    HmHttpCompleteCb on_complete);
bool hm_urlsession_post_response(
    uint64_t handle,
    uint64_t requestId,
    int32_t statusCode,
    const char *headersJson,
    const uint8_t *body,
    size_t bodyLen,
    int32_t errorCode,
    const char *errorMsg);
}

namespace hm::probe::kits {
namespace {

void OnRustHttpComplete(
    uint64_t requestId,
    int32_t statusCode,
    const char *headersJson,
    size_t headersJsonLen,
    const uint8_t *body,
    size_t bodyLen,
    int32_t errorCode,
    const char *errorMsg,
    size_t errorMsgLen)
{
    const std::string hdrs = (headersJson && headersJsonLen > 0)
        ? std::string(headersJson, headersJsonLen)
        : std::string("{}");
    const std::string err = (errorMsg && errorMsgLen > 0)
        ? std::string(errorMsg, errorMsgLen)
        : std::string();
    hm_urlsession_post_response(
        0, requestId, statusCode, hdrs.c_str(), body, bodyLen, errorCode, err.c_str());
}

struct PendingHttpRequest {
    uint64_t requestId = 0;
    uint64_t handle = 0;
    bool fromHeadlessVpm = false;
    std::string url;
    std::string method;
    std::vector<std::pair<std::string, std::string>> headers;
    std::vector<uint8_t> body;
    uint32_t timeoutMs = 30000;
};

struct LiveUrlTask {
    uint64_t requestId = 0;
    uint64_t handle = 0;
    void *session = nullptr;         // retained NSURLSession*
    void *task = nullptr;            // retained NSURLSessionTask*
    void *request = nullptr;         // retained NSURLRequest*
    void *uploadData = nullptr;      // retained NSData* (optional)
    void *completionBlock = nullptr; // copied ObjC block (optional)
    void *response = nullptr;        // retained NSHTTPURLResponse* once received
    void *error = nullptr;           // retained NSError* once received
    int64_t state = 1;               // 0=Running, 1=Suspended, 2=Canceling, 3=Completed
    bool resumed = false;
    bool cancelled = false;
    bool isDownload = false;
};

struct PendingHttpResponse {
    uint64_t requestId = 0;
    int32_t statusCode = 0;
    std::string headersJson;
    std::vector<uint8_t> body;
    int32_t errorCode = 0;
    std::string errorMsg;
};

struct GlobalDispositionBlockDesc {
    unsigned long reserved;
    unsigned long size;
};

struct GlobalDispositionBlock {
    void *isa;
    int flags;
    int reserved;
    void (*invoke)(void *, int64_t);
    GlobalDispositionBlockDesc *descriptor;
};

struct DispositionBlockBox {
    void *isa;
    int flags;
    int reserved;
    void (*invoke)(void *, int64_t);
    GlobalDispositionBlockDesc *descriptor;
    uint64_t pendingId;
};

struct PendingDispositionDelivery {
    LiveUrlTask live;
    void *delegate = nullptr;
    void *nsData = nullptr;
    size_t bodySize = 0;
};

void NoopDispositionInvoke(void *, int64_t) {}

GlobalDispositionBlockDesc gDispositionBlockDesc {0, sizeof(GlobalDispositionBlock)};
GlobalDispositionBlockDesc gAsyncDispositionBlockDesc {0, sizeof(DispositionBlockBox)};

struct UrlSessionGuestState {
    bool installed = false;
    std::atomic<bool> cfTimerInstalled {false};
    std::atomic<bool> cfTimerFired {false};
    std::atomic<bool> headlessPumpRunning {false};
    uint64_t (*dispatchTime)(uint64_t, int64_t) = nullptr;
    void (*dispatchAfterF)(uint64_t, void *, void *, void (*)(void *)) = nullptr;
    void *(*dispatchGetGlobalQueue)(long, unsigned long) = nullptr;
    void *origDataTaskReq = nullptr;
    std::unordered_map<void *, void *> origLocalDataTaskReqByCls;
    void *origDataTaskReqUid = nullptr;
    void *origDataTaskReqDel = nullptr;
    void *origDataTaskReqCb = nullptr;
    void *origDataTaskUrl = nullptr;
    void *origDataTaskUrlCb = nullptr;
    void *origUploadTaskReqData = nullptr;
    void *origUploadTaskReqDataCb = nullptr;
    void *origDownloadTaskReq = nullptr;
    void *origDownloadTaskReqCb = nullptr;
    void *origDownloadTaskUrl = nullptr;
    void *origDownloadTaskUrlCb = nullptr;
    void *blockCopyFn = nullptr;
    void *blockReleaseFn = nullptr;
    GlobalDispositionBlock dispositionBlock {
        nullptr,
        (1 << 28), // BLOCK_IS_GLOBAL
        0,
        NoopDispositionInvoke,
        &gDispositionBlockDesc,
    };
    std::unordered_map<void *, void *> origTaskResumeByCls;
    std::unordered_map<void *, void *> origTaskCancelByCls;
    std::unordered_map<void *, void *> origTaskResponseByCls;
    std::unordered_map<void *, void *> origTaskErrorByCls;
    std::unordered_map<void *, void *> origTaskStateByCls;
};
PerGuestState<UrlSessionGuestState> gUrlSessionGuest;
std::mutex gHttpMutex;
std::atomic<uint64_t> gNextReqId {1};

std::unordered_map<void *, void *> gTaskResponseByPtr;
std::unordered_map<void *, void *> gTaskErrorByPtr;
std::unordered_map<void *, int64_t> gTaskStateByPtr;

std::unordered_map<void *, uint64_t> gReqIdByTaskPtr;
std::unordered_map<uint64_t, LiveUrlTask> gLiveTasks;
std::unordered_map<uint64_t, PendingDispositionDelivery> gAwaitingDisposition;
std::deque<std::unique_ptr<DispositionBlockBox>> gDispositionBoxes;
std::atomic<uint64_t> gNextDispositionId {1};
std::unordered_map<uint64_t, WeatherKitRequestMeta> gWeatherKitReqs;
std::deque<PendingHttpResponse> gPendingResps;
std::atomic<uint32_t> gPendingRespCount {0};

void ScheduleHeadlessUrlPumpIfNeeded();

void *CopyGuestBlock(void *block)
{
    if (!block) return nullptr;
    using CopyFn = void *(*)(const void *);
    auto &gs = gUrlSessionGuest.current();
    if (!gs.blockCopyFn) {
        gs.blockCopyFn = reinterpret_cast<void *>(GuestObjcRuntimeSymbol("__Block_copy"));
        if (!gs.blockCopyFn) gs.blockCopyFn = reinterpret_cast<void *>(GuestObjcRuntimeSymbol("_Block_copy"));
    }
    auto fn = reinterpret_cast<CopyFn>(gs.blockCopyFn);
    return fn ? fn(block) : block;
}

void ReleaseGuestBlock(void *block)
{
    if (!block) return;
    using RelFn = void (*)(const void *);
    auto &gs = gUrlSessionGuest.current();
    if (!gs.blockReleaseFn) {
        gs.blockReleaseFn = reinterpret_cast<void *>(GuestObjcRuntimeSymbol("__Block_release"));
        if (!gs.blockReleaseFn) gs.blockReleaseFn = reinterpret_cast<void *>(GuestObjcRuntimeSymbol("_Block_release"));
    }
    auto fn = reinterpret_cast<RelFn>(gs.blockReleaseFn);
    if (fn) fn(block);
}

void RetainGuestObj(GuestSceneCalls &calls, void *obj)
{
    if (obj) calls.callObject(obj, "retain");
}

void ReleaseGuestObj(GuestSceneCalls &calls, void *obj)
{
    if (obj) calls.callObject(obj, "release");
}

std::string EscapeJson(const std::string &in)
{
    std::string out;
    out.reserve(in.size() + 8);
    for (unsigned char c : in) {
        if (c == '\\') out += "\\\\";
        else if (c == '"') out += "\\\"";
        else if (c == '\n') out += "\\n";
        else if (c == '\r') out += "\\r";
        else if (c == '\t') out += "\\t";
        else if (c < 0x20) continue;
        else out.push_back(static_cast<char>(c));
    }
    return out;
}

void CollectHeadersFromDict(
    GuestSceneCalls &calls,
    void *dict,
    std::unordered_map<std::string, std::string> &out)
{
    if (!dict) return;
    void *keys = calls.callObject(dict, "allKeys");
    if (!keys) return;
    const uint64_t count = calls.callCount(keys, "count");
    void *atIdxImp = calls.lookup(keys, "objectAtIndex:");
    if (!atIdxImp) return;
    using AtIdxFn = void *(*)(void *, void *, uint64_t);
    for (uint64_t i = 0; i < count && i < 64; ++i) {
        void *kObj = reinterpret_cast<AtIdxFn>(atIdxImp)(keys, calls.selector("objectAtIndex:"), i);
        if (!kObj) continue;
        void *vObj = calls.callObjects(dict, "objectForKey:", kObj);
        if (!vObj) continue;
        const std::string k = GuestStringToUtf8(calls, kObj);
        const std::string v = GuestStringToUtf8(calls, vObj);
        if (!k.empty()) out[k] = v;
    }
}

void ExtractBytesFromNSData(GuestSceneCalls &calls, void *dataObj, std::vector<uint8_t> &out)
{
    if (!dataObj) return;
    const uint64_t len = calls.callCount(dataObj, "length");
    if (len == 0 || len > 16 * 1024 * 1024) return;
    const auto *bytes = reinterpret_cast<const uint8_t *>(calls.callObject(dataObj, "bytes"));
    if (bytes) {
        out.assign(bytes, bytes + len);
    }
}

std::string PreviewBodyForTrace(const std::vector<uint8_t> &body, bool &isBinary, size_t maxBytes = 1024)
{
    isBinary = false;
    if (body.empty()) return {};
    const size_t n = body.size() < maxBytes ? body.size() : maxBytes;
    bool hasInvalidUtf8 = false;
    if (body.size() >= 2 && body[0] == 0x1f && body[1] == 0x8b) {
        isBinary = true; // gzip
    } else {
        size_t nonPrint = 0;
        size_t i = 0;
        while (i < n) {
            const uint8_t b = body[i];
            if (b == 0) {
                isBinary = true;
                break;
            }
            if (b < 0x20) {
                if (b != '\n' && b != '\r' && b != '\t') ++nonPrint;
                ++i;
            } else if (b < 0x80) {
                ++i;
            } else if ((b & 0xe0) == 0xc0 && i + 1 < n && (body[i + 1] & 0xc0) == 0x80) {
                i += 2;
            } else if ((b & 0xf0) == 0xe0 && i + 2 < n && (body[i + 1] & 0xc0) == 0x80 && (body[i + 2] & 0xc0) == 0x80) {
                i += 3;
            } else if ((b & 0xf8) == 0xf0 && i + 3 < n && (body[i + 1] & 0xc0) == 0x80 && (body[i + 2] & 0xc0) == 0x80 && (body[i + 3] & 0xc0) == 0x80) {
                i += 4;
            } else {
                hasInvalidUtf8 = true;
                break;
            }
        }
        if (hasInvalidUtf8 || nonPrint * 20 > n) {
            isBinary = true;
        }
    }
    if (isBinary) {
        static constexpr char kHex[] = "0123456789abcdef";
        const size_t hn = body.size() < 96 ? body.size() : 96;
        std::string out;
        out.reserve(hn * 3 + 32);
        char prefix[48];
        std::snprintf(prefix, sizeof(prefix), "[binary %zu B] ", body.size());
        out += prefix;
        for (size_t i = 0; i < hn; ++i) {
            if (i > 0) out.push_back(' ');
            out.push_back(kHex[body[i] >> 4]);
            out.push_back(kHex[body[i] & 0xf]);
        }
        if (body.size() > hn) out += " ...";
        return out;
    }
    std::string text(reinterpret_cast<const char *>(body.data()), n);
    if (body.size() > n) text += "\n... (truncated)";
    return text;
}

void EmitReqTraceLog(const PendingHttpRequest &pending)
{
    bool isBin = false;
    const std::string bodyPreview = PreviewBodyForTrace(pending.body, isBin, 1024);
    std::string j = "{\"ev\":\"req\",\"id\":" + std::to_string(pending.requestId) +
        ",\"method\":\"" + EscapeJson(pending.method) +
        "\",\"url\":\"" + EscapeJson(pending.url) +
        "\",\"reqSize\":" + std::to_string(pending.body.size()) +
        ",\"reqBodyBinary\":" + std::string(isBin ? "true" : "false") +
        ",\"reqHeaders\":{";
    size_t hdrBytes = 0;
    bool first = true;
    for (const auto &kv : pending.headers) {
        if (hdrBytes > 1000) break;
        if (!first) j.push_back(',');
        first = false;
        const std::string ek = EscapeJson(kv.first);
        const std::string ev = EscapeJson(kv.second);
        j += "\"" + ek + "\":\"" + ev + "\"";
        hdrBytes += ek.size() + ev.size() + 6;
    }
    j += "},\"reqBody\":\"" + EscapeJson(bodyPreview) + "\"}";
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNetTrace", "%{public}s", j.c_str());
}

void EmitRespTraceLog(const PendingHttpResponse &resp)
{
    bool isBin = false;
    const std::string bodyPreview = PreviewBodyForTrace(resp.body, isBin, 1200);
    std::string hdrs = resp.headersJson.empty() ? "{}" : resp.headersJson;
    if (hdrs.size() > 1100) hdrs = "{}";
    std::string j = "{\"ev\":\"resp\",\"id\":" + std::to_string(resp.requestId) +
        ",\"status\":" + std::to_string(resp.statusCode) +
        ",\"respSize\":" + std::to_string(resp.body.size()) +
        ",\"err\":" + std::to_string(resp.errorCode) +
        ",\"errMsg\":\"" + EscapeJson(resp.errorMsg) +
        "\",\"respBodyBinary\":" + std::string(isBin ? "true" : "false") +
        ",\"respHeaders\":" + hdrs +
        ",\"respBody\":\"" + EscapeJson(bodyPreview) + "\"}";
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNetTrace", "%{public}s", j.c_str());
}

void WakeGuestScene()
{
    auto &session = CurrentSession();
    std::lock_guard<std::mutex> lock(session.sceneEventMutex);
    if (session.g_activeProcess && session.sceneEventSourceReady.load(std::memory_order_acquire)) {
        hm_process_post_scene_event(session.g_activeProcess);
    }
}

void HookTaskResume(void *self, void *cmd);
void HookTaskCancel(void *self, void *cmd);
void *HookTaskResponse(void *self, void *cmd);
void *HookTaskError(void *self, void *cmd);
int64_t HookTaskState(void *self, void *cmd);

void SwizzleTaskSelectorOnce(
    GuestSceneCalls &calls,
    void *cls,
    const char *selName,
    void *hookFn,
    std::unordered_map<void *, void *> &origByCls)
{
    if (!cls || !selName || !hookFn) return;
    if (origByCls.find(cls) != origByCls.end()) return;
    using GetSuperFn = void *(*)(void *);
    const auto getSuper = reinterpret_cast<GetSuperFn>(GuestObjcRuntimeSymbol("_class_getSuperclass"));
    // Check if this class already inherits our hook from a previously swizzled superclass.
    void *curImp = calls.lookup(cls, selName);
    if (curImp && hm_pac_strip_instruction(reinterpret_cast<uint64_t>(curImp)) ==
                  hm_pac_strip_instruction(reinterpret_cast<uint64_t>(hookFn))) {
        // Walk ONLY this class's own superclass chain (never pick an unrelated sibling class
        // such as NWURLSessionTask for __NSCFLocalDataTask).
        void *superOrig = nullptr;
        if (getSuper) {
            for (void *sup = getSuper(cls); sup; sup = getSuper(sup)) {
                auto it = origByCls.find(sup);
                if (it != origByCls.end() && it->second && it->second != hookFn) {
                    superOrig = it->second;
                    break;
                }
            }
        }
        origByCls[cls] = superOrig;
        return;
    }
    void *orig = SwizzleInstanceMethod(calls, cls, selName, hookFn);
    if (orig && hm_pac_strip_instruction(reinterpret_cast<uint64_t>(orig)) ==
                hm_pac_strip_instruction(reinterpret_cast<uint64_t>(hookFn))) {
        orig = nullptr;
    }
    origByCls[cls] = orig;
}

void EnsureTaskClassSwizzled(GuestSceneCalls &calls, void *task)
{
    if (!task) return;
    void *cls = calls.getObjectClass(task);
    if (!cls) return;
    auto &gs = gUrlSessionGuest.current();
    std::lock_guard<std::mutex> lock(gHttpMutex);
    if (gs.origTaskResumeByCls.find(cls) != gs.origTaskResumeByCls.end()) return;
    SwizzleTaskSelectorOnce(calls, cls, "resume", reinterpret_cast<void *>(HookTaskResume), gs.origTaskResumeByCls);
    SwizzleTaskSelectorOnce(calls, cls, "cancel", reinterpret_cast<void *>(HookTaskCancel), gs.origTaskCancelByCls);
    SwizzleTaskSelectorOnce(calls, cls, "response", reinterpret_cast<void *>(HookTaskResponse), gs.origTaskResponseByCls);
    SwizzleTaskSelectorOnce(calls, cls, "error", reinterpret_cast<void *>(HookTaskError), gs.origTaskErrorByCls);
    SwizzleTaskSelectorOnce(calls, cls, "state", reinterpret_cast<void *>(HookTaskState), gs.origTaskStateByCls);
}

void *LookupOrigTaskImpLocked(
    const std::unordered_map<void *, void *> &origByCls,
    void *cls,
    void *hookFn)
{
    using GetSuperFn = void *(*)(void *);
    const auto getSuper = reinterpret_cast<GetSuperFn>(GuestObjcRuntimeSymbol("_class_getSuperclass"));
    for (void *c = cls; c; c = getSuper ? getSuper(c) : nullptr) {
        auto it = origByCls.find(c);
        if (it != origByCls.end() && it->second && it->second != hookFn) {
            return it->second;
        }
    }
    return nullptr;
}

void *HookTaskResponse(void *self, void *cmd)
{
    GuestX18Guard guard;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gTaskResponseByPtr.find(self);
        if (it != gTaskResponseByPtr.end()) return it->second;
    }
    GuestSceneCalls calls;
    auto &gs = gUrlSessionGuest.current();
    void *orig = nullptr;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        orig = LookupOrigTaskImpLocked(gs.origTaskResponseByCls, calls.getObjectClass(self), reinterpret_cast<void *>(HookTaskResponse));
    }
    if (orig) {
        using OrigFn = void *(*)(void *, void *);
        return reinterpret_cast<OrigFn>(orig)(self, cmd);
    }
    return nullptr;
}

void *HookTaskError(void *self, void *cmd)
{
    GuestX18Guard guard;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gTaskErrorByPtr.find(self);
        if (it != gTaskErrorByPtr.end()) return it->second;
    }
    GuestSceneCalls calls;
    auto &gs = gUrlSessionGuest.current();
    void *orig = nullptr;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        orig = LookupOrigTaskImpLocked(gs.origTaskErrorByCls, calls.getObjectClass(self), reinterpret_cast<void *>(HookTaskError));
    }
    if (orig) {
        using OrigFn = void *(*)(void *, void *);
        return reinterpret_cast<OrigFn>(orig)(self, cmd);
    }
    return nullptr;
}

int64_t HookTaskState(void *self, void *cmd)
{
    GuestX18Guard guard;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gTaskStateByPtr.find(self);
        if (it != gTaskStateByPtr.end()) return it->second;
    }
    GuestSceneCalls calls;
    auto &gs = gUrlSessionGuest.current();
    void *orig = nullptr;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        orig = LookupOrigTaskImpLocked(gs.origTaskStateByCls, calls.getObjectClass(self), reinterpret_cast<void *>(HookTaskState));
    }
    if (orig) {
        using OrigFn = int64_t (*)(void *, void *);
        return reinterpret_cast<OrigFn>(orig)(self, cmd);
    }
    return 1;
}

void RegisterLiveTask(
    GuestSceneCalls &calls,
    void *session,
    void *task,
    void *req,
    void *uploadData,
    void *completionBlock,
    bool isDownload = false)
{
    if (!task || !req) return;
    void *urlObj = calls.callObject(req, "URL");
    void *absObj = urlObj ? calls.callObject(urlObj, "absoluteString") : nullptr;
    const std::string url = GuestStringToUtf8(calls, absObj);
    if (url.rfind("http://", 0) != 0 && url.rfind("https://", 0) != 0) {
        return; // Let CFNetwork handle non-HTTP schemes (e.g. file://, data:)
    }
    EnsureTaskClassSwizzled(calls, task);

    LiveUrlTask live;
    live.requestId = gNextReqId.fetch_add(1, std::memory_order_relaxed);
    live.handle = CurrentSession().logicalPid;
    live.session = session;
    live.task = task;
    live.request = req;
    live.uploadData = uploadData;
    live.completionBlock = CopyGuestBlock(completionBlock);
    live.isDownload = isDownload;
    RetainGuestObj(calls, live.session);
    RetainGuestObj(calls, live.task);
    RetainGuestObj(calls, live.request);
    RetainGuestObj(calls, live.uploadData);

    std::lock_guard<std::mutex> lock(gHttpMutex);
    gReqIdByTaskPtr[task] = live.requestId;
    gTaskStateByPtr[task] = 1; // Suspended
    gLiveTasks[live.requestId] = live;
}

void HookTaskResume(void *self, void *cmd)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    uint64_t reqId = 0;
    void *sessionObj = nullptr;
    void *reqObj = nullptr;
    void *uploadDataObj = nullptr;
    uint64_t handle = 0;
    bool intercepted = false;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gReqIdByTaskPtr.find(self);
        if (it != gReqIdByTaskPtr.end()) {
            auto tit = gLiveTasks.find(it->second);
            if (tit != gLiveTasks.end() && !tit->second.resumed && !tit->second.cancelled) {
                tit->second.resumed = true;
                tit->second.state = 0;
                gTaskStateByPtr[self] = 0; // Running
                reqId = tit->second.requestId;
                handle = tit->second.handle;
                sessionObj = tit->second.session;
                reqObj = tit->second.request;
                uploadDataObj = tit->second.uploadData;
                intercepted = true;
            } else if (tit != gLiveTasks.end()) {
                return; // already resumed or cancelled
            }
        }
    }
    if (!intercepted) {
        // Fallback for tasks created via concrete CFNetwork factories
        // (__NSURLSessionLocal, Swift URLSession async data(for:), etc.) that bypassed
        // the NSURLSession base-class factory swizzles.
        void *req = calls.lookup(self, "currentRequest") ? calls.callObject(self, "currentRequest") : nullptr;
        if (!req && calls.lookup(self, "originalRequest")) req = calls.callObject(self, "originalRequest");
        void *urlObj = req ? calls.callObject(req, "URL") : nullptr;
        void *absObj = urlObj ? calls.callObject(urlObj, "absoluteString") : nullptr;
        const std::string fallbackUrl = GuestStringToUtf8(calls, absObj);
        if (fallbackUrl.rfind("http://", 0) == 0 || fallbackUrl.rfind("https://", 0) == 0) {
            void *sess = calls.lookup(self, "session") ? calls.callObject(self, "session") : nullptr;
            if (!sess && calls.lookup(self, "_session")) sess = calls.callObject(self, "_session");
            const char *tcls = calls.getClassName(calls.getObjectClass(self));
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
                "NSURLSession fallback resume intercept cls=%{public}s sess=%{public}p url=%{public}s",
                tcls ? tcls : "?", sess, fallbackUrl.c_str());
            RegisterLiveTask(calls, sess, self, req, nullptr, nullptr,
                tcls && std::strstr(tcls, "Download") != nullptr);
            std::lock_guard<std::mutex> lock(gHttpMutex);
            auto it = gReqIdByTaskPtr.find(self);
            if (it != gReqIdByTaskPtr.end()) {
                auto tit = gLiveTasks.find(it->second);
                if (tit != gLiveTasks.end() && !tit->second.resumed && !tit->second.cancelled) {
                    tit->second.resumed = true;
                    tit->second.state = 0;
                    gTaskStateByPtr[self] = 0;
                    reqId = tit->second.requestId;
                    handle = tit->second.handle;
                    sessionObj = tit->second.session;
                    reqObj = tit->second.request;
                    uploadDataObj = tit->second.uploadData;
                    intercepted = true;
                }
            }
        }
    }
    if (!intercepted) {
        auto &gs = gUrlSessionGuest.current();
        void *orig = nullptr;
        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            orig = LookupOrigTaskImpLocked(gs.origTaskResumeByCls, calls.getObjectClass(self), reinterpret_cast<void *>(HookTaskResume));
        }
        if (orig) {
            using OrigFn = void (*)(void *, void *);
            reinterpret_cast<OrigFn>(orig)(self, cmd);
        }
        return;
    }

    PendingHttpRequest pending;
    pending.requestId = reqId;
    pending.handle = handle;
    pending.fromHeadlessVpm =
        CurrentSession().isWidgetExtension.load(std::memory_order_acquire) ||
        CurrentSession().fullSimulatorProcess.load(std::memory_order_acquire);
    void *urlObj = calls.callObject(reqObj, "URL");
    void *absObj = urlObj ? calls.callObject(urlObj, "absoluteString") : nullptr;
    pending.url = GuestStringToUtf8(calls, absObj);
    void *methodObj = calls.callObject(reqObj, "HTTPMethod");
    pending.method = GuestStringToUtf8(calls, methodObj);
    if (pending.method.empty()) pending.method = "GET";

    std::unordered_map<std::string, std::string> hdrMap;
    if (sessionObj) {
        void *cfg = calls.callObject(sessionObj, "configuration");
        if (cfg) {
            void *addHdrs = calls.callObject(cfg, "HTTPAdditionalHeaders");
            CollectHeadersFromDict(calls, addHdrs, hdrMap);
        }
    }
    void *reqHdrs = calls.callObject(reqObj, "allHTTPHeaderFields");
    CollectHeadersFromDict(calls, reqHdrs, hdrMap);
    for (auto &kv : hdrMap) {
        pending.headers.emplace_back(std::move(kv.first), std::move(kv.second));
    }

    if (uploadDataObj) {
        ExtractBytesFromNSData(calls, uploadDataObj, pending.body);
    } else {
        void *bodyObj = calls.callObject(reqObj, "HTTPBody");
        ExtractBytesFromNSData(calls, bodyObj, pending.body);
    }

    using TimeoutFn = double (*)(void *, void *);
    if (void *imp = calls.lookup(reqObj, "timeoutInterval")) {
        const double t = reinterpret_cast<TimeoutFn>(imp)(reqObj, calls.selector("timeoutInterval"));
        if (t > 1.0 && t < 120.0) {
            pending.timeoutMs = static_cast<uint32_t>(t * 1000.0);
        }
    }

    // Live WeatherKit v2 <-> Open-Meteo bridge:
    // 1) Serve /availability immediately so WeatherDaemon knows currentWeather,
    //    forecastHourly, and forecastDaily are available.
    // 2) Rewrite Apple WeatherKit /weather/{lang}/{lat}/{lon} requests to live
    //    Open-Meteo and translate the live JSON response back into Apple
    //    WeatherKit v2 JSON in hm_urlsession_post_response.
    if (IsWeatherKitAvailabilityUrl(pending.url)) {
        static const char kAvail[] = "[\"currentWeather\",\"forecastDaily\",\"forecastHourly\"]";
        PendingHttpResponse resp;
        resp.requestId = pending.requestId;
        resp.statusCode = 200;
        resp.headersJson = "{\"Content-Type\":\"application/json\"}";
        resp.body.assign(reinterpret_cast<const uint8_t *>(kAvail),
                         reinterpret_cast<const uint8_t *>(kAvail) + sizeof(kAvail) - 1);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
            "WeatherKit availability synthetic 200 id=%{public}llu url=%{public}s",
            static_cast<unsigned long long>(pending.requestId), pending.url.c_str());
        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gPendingResps.push_back(std::move(resp));
            gPendingRespCount.store(static_cast<uint32_t>(gPendingResps.size()), std::memory_order_release);
        }
        WakeGuestScene();
        ScheduleHeadlessUrlPumpIfNeeded();
        return;
    }
    WeatherKitRequestMeta wkMeta {};
    if (ParseWeatherKitWeatherUrl(pending.url, wkMeta)) {
        const std::string omUrl = BuildOpenMeteoUrl(wkMeta.lat, wkMeta.lon);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
            "WeatherKit -> Open-Meteo id=%{public}llu (%.4f,%.4f) orig=%{public}s",
            static_cast<unsigned long long>(pending.requestId),
            wkMeta.lat, wkMeta.lon, pending.url.c_str());
        pending.url = omUrl;
        pending.method = "GET";
        pending.headers.clear();
        pending.headers.emplace_back("Accept", "application/json");
        pending.body.clear();
        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gWeatherKitReqs[pending.requestId] = wkMeta;
        }
    }

    if (pending.url.rfind("http://0.0.0.0", 0) == 0 ||
        pending.url.rfind("https://0.0.0.0", 0) == 0) {
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
            "HTTP fast-fail unroutable host id=%{public}llu %{public}s",
            static_cast<unsigned long long>(pending.requestId), pending.url.c_str());
        PendingHttpResponse resp;
        resp.requestId = pending.requestId;
        resp.errorCode = -1004;
        resp.errorMsg = "Cannot connect to 0.0.0.0";
        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gPendingResps.push_back(std::move(resp));
            gPendingRespCount.store(static_cast<uint32_t>(gPendingResps.size()), std::memory_order_release);
        }
        WakeGuestScene();
        ScheduleHeadlessUrlPumpIfNeeded();
        return;
    }

    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
        "HTTP enqueue(rust) id=%{public}llu %{public}s %{public}s body=%{public}zu hdrs=%{public}zu",
        static_cast<unsigned long long>(pending.requestId),
        pending.method.c_str(), pending.url.c_str(),
        pending.body.size(), pending.headers.size());
    EmitReqTraceLog(pending);

    ScheduleHeadlessUrlPumpIfNeeded();

    std::vector<HmHttpHeaderKV> hdrKvs;
    hdrKvs.reserve(pending.headers.size());
    for (const auto &kv : pending.headers) {
        hdrKvs.push_back(HmHttpHeaderKV {
            kv.first.data(), kv.first.size(),
            kv.second.data(), kv.second.size(),
        });
    }
    const bool submitted = hm_rust_http_submit(
        pending.requestId,
        pending.method.data(), pending.method.size(),
        pending.url.data(), pending.url.size(),
        hdrKvs.empty() ? nullptr : hdrKvs.data(), hdrKvs.size(),
        pending.body.empty() ? nullptr : pending.body.data(), pending.body.size(),
        pending.timeoutMs,
        &OnRustHttpComplete);
    if (!submitted) {
        OnRustHttpComplete(pending.requestId, 0, "{}", 2, nullptr, 0, -1009, "rust-http-init-failed", 21);
    }
}

void UrlSessionRunLoopTimerCb(void *, void *)
{
    gUrlSessionGuest.current().cfTimerFired.store(true, std::memory_order_release);
    if (gPendingRespCount.load(std::memory_order_acquire) == 0) return;
    GuestX18Guard guard;
    GuestSceneCalls calls;
    hm::probe::kits::DispatchUrlSessionEvents(calls);
}

void HeadlessUrlPumpTick(void *)
{
    auto &gs = gUrlSessionGuest.current();
    if (gs.cfTimerFired.load(std::memory_order_acquire)) {
        gs.headlessPumpRunning.store(false, std::memory_order_release);
        return;
    }
    GuestX18Guard guard;
    GuestSceneCalls calls;
    hm::probe::kits::DispatchUrlSessionEvents(calls);
    const uint64_t myHandle = CurrentSession().logicalPid;
    bool hasMore = false;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        for (const auto &kv : gLiveTasks) {
            if (kv.second.handle == myHandle) {
                hasMore = true;
                break;
            }
        }
        if (!hasMore) {
            for (const auto &r : gPendingResps) {
                auto it = gLiveTasks.find(r.requestId);
                if (it != gLiveTasks.end() && it->second.handle == myHandle) {
                    hasMore = true;
                    break;
                }
            }
        }
    }
    if (hasMore && !gs.cfTimerFired.load(std::memory_order_acquire)
        && gs.dispatchTime && gs.dispatchAfterF && gs.dispatchGetGlobalQueue) {
        SyncCurrentGuestX18();
        void *q = gs.dispatchGetGlobalQueue(0, 0);
        if (q) {
            const auto signedTick = reinterpret_cast<void (*)(void *)>(hm_pac_sign_pointer(
                reinterpret_cast<uint64_t>(&HeadlessUrlPumpTick), 0, 0));
            SyncCurrentGuestX18();
            uint64_t when = gs.dispatchTime(0ULL, 40LL * 1000LL * 1000LL);
            SyncCurrentGuestX18();
            gs.dispatchAfterF(when, q, nullptr, signedTick);
            return;
        }
    }
    gs.headlessPumpRunning.store(false, std::memory_order_release);
}

void ScheduleHeadlessUrlPumpIfNeeded()
{
    auto &gs = gUrlSessionGuest.current();
    // Primary path for UI apps: repeating 16ms CFRunLoopTimer on CFRunLoopGetMain().
    // Headless / dispatch_main() daemons (e.g. weatherd) never run CFRunLoopRun(),
    // so cfTimerFired stays false and we also arm HeadlessUrlPumpTick on libdispatch's
    // global queue until either CFRunLoopTimer fires once or all tasks complete.
    if (!gs.cfTimerInstalled.load(std::memory_order_acquire)) {
        using DlsymFn = void *(*)(void *, const char *);
        const auto dlsymAddr = hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_dlsym"));
        if (dlsymAddr) {
            auto dlsymFn = reinterpret_cast<DlsymFn>(hm_pac_sign_pointer(dlsymAddr, 0, 0));
            void *rtldDefault = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
            auto sym = [&](const char *name) -> void * {
                SyncCurrentGuestX18();
                return dlsymFn(rtldDefault, name);
            };
            using GetLoopFn = void *(*)();
            using GetTimeFn = double (*)();
            using TimerCb = void (*)(void *, void *);
            using CreateTimerFn = void *(*)(void *, double, double, uint64_t, int64_t, TimerCb, void *);
            using AddTimerFn = void (*)(void *, void *, void *);
            const auto getMain = reinterpret_cast<GetLoopFn>(sym("CFRunLoopGetMain"));
            const auto getTime = reinterpret_cast<GetTimeFn>(sym("CFAbsoluteTimeGetCurrent"));
            const auto createTimer = reinterpret_cast<CreateTimerFn>(sym("CFRunLoopTimerCreate"));
            const auto addTimer = reinterpret_cast<AddTimerFn>(sym("CFRunLoopAddTimer"));
            auto *commonModes = static_cast<void **>(sym("kCFRunLoopCommonModes"));
            if (getMain && getTime && createTimer && addTimer && commonModes && *commonModes) {
                if (!gs.cfTimerInstalled.exchange(true, std::memory_order_acq_rel)) {
                    SyncCurrentGuestX18();
                    void *mainLoop = getMain();
                    if (mainLoop) {
                        SyncCurrentGuestX18();
                        const double now = getTime();
                        const auto signedCb = reinterpret_cast<TimerCb>(hm_pac_sign_pointer(
                            reinterpret_cast<uint64_t>(&UrlSessionRunLoopTimerCb), 0, 0));
                        SyncCurrentGuestX18();
                        void *timer = createTimer(nullptr, now + 0.016, 0.016, 0, 0, signedCb, nullptr);
                        if (timer) {
                            SyncCurrentGuestX18();
                            addTimer(mainLoop, timer, *commonModes);
                            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
                                "Installed CFRunLoopTimer HTTP pump pid=%{public}llu",
                                static_cast<unsigned long long>(CurrentSession().logicalPid));
                        } else {
                            gs.cfTimerInstalled.store(false, std::memory_order_release);
                        }
                    } else {
                        gs.cfTimerInstalled.store(false, std::memory_order_release);
                    }
                }
            }
        }
    }
    if (gs.cfTimerFired.load(std::memory_order_acquire)) {
        return;
    }
    if (!gs.dispatchAfterF) {
        using DlsymFn = void *(*)(void *, const char *);
        const auto dlsymAddr = hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_dlsym"));
        if (dlsymAddr) {
            auto dlsymFn = reinterpret_cast<DlsymFn>(hm_pac_sign_pointer(dlsymAddr, 0, 0));
            void *rtldDefault = reinterpret_cast<void *>(static_cast<intptr_t>(-2));
            SyncCurrentGuestX18();
            if (void *s = dlsymFn(rtldDefault, "dispatch_time")) {
                gs.dispatchTime = reinterpret_cast<decltype(gs.dispatchTime)>(
                    hm_pac_sign_pointer(hm_pac_strip_instruction(reinterpret_cast<uint64_t>(s)), 0, 0));
            }
            SyncCurrentGuestX18();
            if (void *s = dlsymFn(rtldDefault, "dispatch_after_f")) {
                gs.dispatchAfterF = reinterpret_cast<decltype(gs.dispatchAfterF)>(
                    hm_pac_sign_pointer(hm_pac_strip_instruction(reinterpret_cast<uint64_t>(s)), 0, 0));
            }
            SyncCurrentGuestX18();
            if (void *s = dlsymFn(rtldDefault, "dispatch_get_global_queue")) {
                gs.dispatchGetGlobalQueue = reinterpret_cast<decltype(gs.dispatchGetGlobalQueue)>(
                    hm_pac_sign_pointer(hm_pac_strip_instruction(reinterpret_cast<uint64_t>(s)), 0, 0));
            }
        }
    }
    if (!gs.dispatchTime || !gs.dispatchAfterF || !gs.dispatchGetGlobalQueue) return;
    if (gs.headlessPumpRunning.exchange(true, std::memory_order_acq_rel)) return;
    SyncCurrentGuestX18();
    void *q = gs.dispatchGetGlobalQueue(0, 0);
    if (!q) {
        gs.headlessPumpRunning.store(false, std::memory_order_release);
        return;
    }
    const auto signedTick = reinterpret_cast<void (*)(void *)>(hm_pac_sign_pointer(
        reinterpret_cast<uint64_t>(&HeadlessUrlPumpTick), 0, 0));
    SyncCurrentGuestX18();
    uint64_t when = gs.dispatchTime(0ULL, 30LL * 1000LL * 1000LL);
    SyncCurrentGuestX18();
    gs.dispatchAfterF(when, q, nullptr, signedTick);
}

void HookTaskCancel(void *self, void *cmd)
{
    GuestX18Guard guard;
    uint64_t reqId = 0;
    bool wasResumed = false;
    bool intercepted = false;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gReqIdByTaskPtr.find(self);
        if (it != gReqIdByTaskPtr.end()) {
            auto tit = gLiveTasks.find(it->second);
            if (tit != gLiveTasks.end()) {
                tit->second.cancelled = true;
                reqId = tit->second.requestId;
                wasResumed = tit->second.resumed;
                intercepted = true;
            }
        }
    }
    if (intercepted) {
        if (wasResumed) {
            PendingHttpResponse resp;
            resp.requestId = reqId;
            resp.errorCode = -999; // NSURLErrorCancelled
            resp.errorMsg = "cancelled";
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gPendingResps.push_back(std::move(resp));
            gPendingRespCount.store(static_cast<uint32_t>(gPendingResps.size()), std::memory_order_release);
            WakeGuestScene();
        }
        return;
    }
    GuestSceneCalls calls;
    auto &gs = gUrlSessionGuest.current();
    void *orig = nullptr;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        orig = LookupOrigTaskImpLocked(gs.origTaskCancelByCls, calls.getObjectClass(self), reinterpret_cast<void *>(HookTaskCancel));
    }
    if (orig) {
        using OrigFn = void (*)(void *, void *);
        reinterpret_cast<OrigFn>(orig)(self, cmd);
    }
}

void *HookLocalDataTaskReq(void *self, void *cmd, void *req)
{
    GuestX18Guard guard;
    GuestSceneCalls calls;
    auto &gs = gUrlSessionGuest.current();
    void *cls = calls.getObjectClass(self);
    void *orig = nullptr;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gs.origLocalDataTaskReqByCls.find(cls);
        if (it != gs.origLocalDataTaskReqByCls.end()) orig = it->second;
    }
    if (!orig) orig = gs.origDataTaskReq;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req);
    if (task && req) {
        RegisterLiveTask(calls, self, task, req, nullptr, nullptr);
    }
    return task;
}

void *HookDataTaskReqUid(void *self, void *cmd, void *req, void *uid)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskReqUid;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, uid);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, nullptr);
    }
    return task;
}

void *HookDataTaskReqDel(void *self, void *cmd, void *req, void *del)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskReqDel;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, del);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, nullptr);
    }
    return task;
}

void *HookDataTaskReq(void *self, void *cmd, void *req)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskReq;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, nullptr);
    }
    return task;
}

void *HookDataTaskReqCb(void *self, void *cmd, void *req, void *cb)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskReqCb;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, cb);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, cb);
    }
    return task;
}

void *HookDataTaskUrl(void *self, void *cmd, void *url)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskUrl;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, url);
    if (task && url) {
        GuestSceneCalls calls;
        void *reqCls = calls.getClass("NSURLRequest");
        void *req = reqCls ? calls.callObjects(reqCls, "requestWithURL:", url) : nullptr;
        if (req) RegisterLiveTask(calls, self, task, req, nullptr, nullptr);
    }
    return task;
}

void *HookDataTaskUrlCb(void *self, void *cmd, void *url, void *cb)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDataTaskUrlCb;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, url, cb);
    if (task && url) {
        GuestSceneCalls calls;
        void *reqCls = calls.getClass("NSURLRequest");
        void *req = reqCls ? calls.callObjects(reqCls, "requestWithURL:", url) : nullptr;
        if (req) RegisterLiveTask(calls, self, task, req, nullptr, cb);
    }
    return task;
}

void *HookUploadTaskReqData(void *self, void *cmd, void *req, void *bodyData)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origUploadTaskReqData;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, bodyData);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, bodyData, nullptr);
    }
    return task;
}

void *HookUploadTaskReqDataCb(void *self, void *cmd, void *req, void *bodyData, void *cb)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origUploadTaskReqDataCb;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, bodyData, cb);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, bodyData, cb);
    }
    return task;
}

void *HookDownloadTaskReq(void *self, void *cmd, void *req)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDownloadTaskReq;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, nullptr, true);
    }
    return task;
}

void *HookDownloadTaskReqCb(void *self, void *cmd, void *req, void *cb)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDownloadTaskReqCb;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, req, cb);
    if (task && req) {
        GuestSceneCalls calls;
        RegisterLiveTask(calls, self, task, req, nullptr, cb, true);
    }
    return task;
}

void *HookDownloadTaskUrl(void *self, void *cmd, void *url)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDownloadTaskUrl;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, url);
    if (task && url) {
        GuestSceneCalls calls;
        void *reqCls = calls.getClass("NSURLRequest");
        void *req = reqCls ? calls.callObjects(reqCls, "requestWithURL:", url) : nullptr;
        if (req) RegisterLiveTask(calls, self, task, req, nullptr, nullptr, true);
    }
    return task;
}

void *HookDownloadTaskUrlCb(void *self, void *cmd, void *url, void *cb)
{
    GuestX18Guard guard;
    void *orig = gUrlSessionGuest.current().origDownloadTaskUrlCb;
    if (!orig) return nullptr;
    using OrigFn = void *(*)(void *, void *, void *, void *);
    void *task = reinterpret_cast<OrigFn>(orig)(self, cmd, url, cb);
    if (task && url) {
        GuestSceneCalls calls;
        void *reqCls = calls.getClass("NSURLRequest");
        void *req = reqCls ? calls.callObjects(reqCls, "requestWithURL:", url) : nullptr;
        if (req) RegisterLiveTask(calls, self, task, req, nullptr, cb, true);
    }
    return task;
}

void *WriteDownloadTempFileUrl(GuestSceneCalls &calls, uint64_t reqId, void *nsData)
{
    if (!nsData) return nullptr;
    void *fmCls = calls.getClass("NSFileManager");
    void *fm = fmCls ? calls.callObject(fmCls, "defaultManager") : nullptr;
    void *tmpDirUrl = (fm && calls.lookup(fm, "temporaryDirectory"))
        ? calls.callObject(fm, "temporaryDirectory") : nullptr;
    std::string fname = "hm_dl_" + std::to_string(reqId) + ".tmp";
    void *nameStr = Utf8ToGuestString(calls, fname.c_str());
    void *fileUrl = (tmpDirUrl && nameStr)
        ? calls.callObjects(tmpDirUrl, "URLByAppendingPathComponent:", nameStr) : nullptr;
    if (!fileUrl) return nullptr;
    if (void *writeImp = calls.lookup(nsData, "writeToURL:atomically:")) {
        using WriteFn = bool (*)(void *, void *, void *, bool);
        reinterpret_cast<WriteFn>(writeImp)(nsData, calls.selector("writeToURL:atomically:"), fileUrl, true);
    }
    return fileUrl;
}

void *MakeGuestNSData(GuestSceneCalls &calls, const std::vector<uint8_t> &bytes)
{
    void *cls = calls.getClass("NSData");
    if (!cls) return nullptr;
    if (bytes.empty()) {
        return calls.callObject(cls, "data");
    }
    void *imp = calls.lookup(cls, "dataWithBytes:length:");
    if (!imp) return calls.callObject(cls, "data");
    using DataFn = void *(*)(void *, void *, const void *, uint64_t);
    return reinterpret_cast<DataFn>(imp)(cls, calls.selector("dataWithBytes:length:"), bytes.data(), bytes.size());
}

void *ParseHeadersJsonToDict(GuestSceneCalls &calls, const std::string &headersJson, bool bodyIsGzip)
{
    void *dictCls = calls.getClass("NSMutableDictionary");
    if (!dictCls) return nullptr;
    void *out = calls.callObject(dictCls, "dictionary");
    if (!out || headersJson.empty() || headersJson == "{}") return out;
    void *jsonCls = calls.getClass("NSJSONSerialization");
    void *dataCls = calls.getClass("NSData");
    if (!jsonCls || !dataCls) return out;
    void *dataImp = calls.lookup(dataCls, "dataWithBytes:length:");
    void *jsonImp = calls.lookup(jsonCls, "JSONObjectWithData:options:error:");
    if (!dataImp || !jsonImp) return out;
    using DataFn = void *(*)(void *, void *, const void *, uint64_t);
    using JsonFn = void *(*)(void *, void *, void *, uint64_t, void *);
    void *jsonData = reinterpret_cast<DataFn>(dataImp)(
        dataCls, calls.selector("dataWithBytes:length:"), headersJson.data(), headersJson.size());
    void *parsed = jsonData ? reinterpret_cast<JsonFn>(jsonImp)(
        jsonCls, calls.selector("JSONObjectWithData:options:error:"), jsonData, 0, nullptr) : nullptr;
    void *nsDictCls = calls.getClass("NSDictionary");
    void *nsStrCls = calls.getClass("NSString");
    if (!parsed || !nsDictCls || !nsStrCls) return out;
    using IsKindFn = bool (*)(void *, void *, void *);
    void *isKindImp = calls.lookup(parsed, "isKindOfClass:");
    if (!isKindImp || !reinterpret_cast<IsKindFn>(isKindImp)(parsed, calls.selector("isKindOfClass:"), nsDictCls)) {
        return out;
    }
    void *keys = calls.callObject(parsed, "allKeys");
    if (!keys) return out;
    const uint64_t count = calls.callCount(keys, "count");
    void *atIdxImp = calls.lookup(keys, "objectAtIndex:");
    if (!atIdxImp) return out;
    using AtIdxFn = void *(*)(void *, void *, uint64_t);
    for (uint64_t i = 0; i < count; ++i) {
        void *k = reinterpret_cast<AtIdxFn>(atIdxImp)(keys, calls.selector("objectAtIndex:"), i);
        if (!k) continue;
        if (!bodyIsGzip) {
            std::string ks = GuestStringToUtf8(calls, k);
            for (char &ch : ks) if (ch >= 'A' && ch <= 'Z') ch = static_cast<char>(ch - 'A' + 'a');
            if (ks == "content-encoding" || ks == "content-length") continue;
        }
        void *v = calls.callObjects(parsed, "objectForKey:", k);
        if (!v) continue;
        void *vStr = v;
        if (void *vIsKind = calls.lookup(v, "isKindOfClass:")) {
            if (!reinterpret_cast<IsKindFn>(vIsKind)(v, calls.selector("isKindOfClass:"), nsStrCls)) {
                vStr = calls.callObject(v, "description");
            }
        }
        if (vStr) {
            calls.callObjects(out, "setObject:forKey:", vStr, k);
        }
    }
    return out;
}

void *MakeGuestHttpResponse(GuestSceneCalls &calls, void *urlObj, int32_t statusCode, const std::string &headersJson, bool bodyIsGzip)
{
    void *respCls = calls.getClass("NSHTTPURLResponse");
    if (!respCls || !urlObj) return nullptr;
    void *alloc = calls.callObject(respCls, "alloc");
    if (!alloc) return nullptr;
    void *imp = calls.lookup(alloc, "initWithURL:statusCode:HTTPVersion:headerFields:");
    if (!imp) return nullptr;
    void *ver = Utf8ToGuestString(calls, "HTTP/1.1");
    void *hdrs = ParseHeadersJsonToDict(calls, headersJson, bodyIsGzip);
    using InitFn = void *(*)(void *, void *, void *, int64_t, void *, void *);
    void *resp = reinterpret_cast<InitFn>(imp)(
        alloc, calls.selector("initWithURL:statusCode:HTTPVersion:headerFields:"),
        urlObj, static_cast<int64_t>(statusCode), ver, hdrs);
    if (resp) calls.callObject(resp, "autorelease");
    return resp;
}

void *MakeGuestUrlError(GuestSceneCalls &calls, int32_t code, const std::string &msg)
{
    void *errCls = calls.getClass("NSError");
    if (!errCls) return nullptr;
    void *domain = Utf8ToGuestString(calls, "NSURLErrorDomain");
    void *dictCls = calls.getClass("NSDictionary");
    void *key = Utf8ToGuestString(calls, "NSLocalizedDescription");
    void *val = Utf8ToGuestString(calls, msg.empty() ? "Network request failed" : msg.c_str());
    void *userInfo = (dictCls && key && val)
        ? calls.callObjects(dictCls, "dictionaryWithObject:forKey:", val, key)
        : nullptr;
    void *imp = calls.lookup(errCls, "errorWithDomain:code:userInfo:");
    if (!imp) return nullptr;
    using ErrFn = void *(*)(void *, void *, void *, int64_t, void *);
    return reinterpret_cast<ErrFn>(imp)(
        errCls, calls.selector("errorWithDomain:code:userInfo:"),
        domain, static_cast<int64_t>(code), userInfo);
}

bool GuestRespondsTo(GuestSceneCalls &calls, void *obj, const char *selName)
{
    if (!obj || !selName) return false;
    void *imp = calls.lookup(obj, "respondsToSelector:");
    if (!imp) return false;
    using Fn = bool (*)(void *, void *, void *);
    return reinterpret_cast<Fn>(imp)(obj, calls.selector("respondsToSelector:"), calls.selector(selName));
}

} // namespace

void ResetUrlSessionKit()
{
    const uint64_t myHandle = CurrentSession().logicalPid;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        if (myHandle != 0) {
            std::unordered_set<uint64_t> removedReqIds;
            for (auto it = gLiveTasks.begin(); it != gLiveTasks.end(); ) {
                if (it->second.handle == myHandle) {
                    removedReqIds.insert(it->first);
                    gReqIdByTaskPtr.erase(it->second.task);
                    gTaskResponseByPtr.erase(it->second.task);
                    gTaskErrorByPtr.erase(it->second.task);
                    gTaskStateByPtr.erase(it->second.task);
                    it = gLiveTasks.erase(it);
                } else {
                    ++it;
                }
            }
            for (uint64_t reqId : removedReqIds) {
                gWeatherKitReqs.erase(reqId);
            }
            if (!removedReqIds.empty()) {
                gPendingResps.erase(
                    std::remove_if(gPendingResps.begin(), gPendingResps.end(),
                        [&removedReqIds](const PendingHttpResponse &r) {
                            return removedReqIds.count(r.requestId) != 0;
                        }),
                    gPendingResps.end());
                gPendingRespCount.store(static_cast<uint32_t>(gPendingResps.size()), std::memory_order_release);
            }
        }
    }
    gUrlSessionGuest.eraseCurrent();
}

bool InstallUrlSessionKit(GuestSceneCalls &calls)
{
    // Use Apple's native CFNetwork + com.apple.nsurlsessiond + trustd/securityd
    // over real BSD sockets by default. Keep the NSURLSession Rust-HTTP shim
    // available as an explicit opt-in via HM_URLSESSION_KIT=1.
    const char *env = std::getenv("HM_URLSESSION_KIT");
    if (!env || env[0] != '1' || env[1] != '\0') {
        return false;
    }
    auto &gs = gUrlSessionGuest.current();
    if (gs.installed) return false;
    void *sessCls = calls.getClass("NSURLSession");
    if (!sessCls) return false;
    gs.dispositionBlock.isa = calls.getClass("__NSGlobalBlock__");
    gs.origDataTaskReq = SwizzleInstanceMethod(calls, sessCls,
        "dataTaskWithRequest:", reinterpret_cast<void *>(HookDataTaskReq));
    gs.origDataTaskReqUid = SwizzleInstanceMethod(calls, sessCls,
        "dataTaskWithRequest:uniqueIdentifier:", reinterpret_cast<void *>(HookDataTaskReqUid));
    gs.origDataTaskReqDel = SwizzleInstanceMethod(calls, sessCls,
        "_dataTaskWithRequest:delegate:", reinterpret_cast<void *>(HookDataTaskReqDel));
    gs.origDataTaskReqCb = SwizzleInstanceMethod(calls, sessCls,
        "dataTaskWithRequest:completionHandler:", reinterpret_cast<void *>(HookDataTaskReqCb));
    gs.origDataTaskUrl = SwizzleInstanceMethod(calls, sessCls,
        "dataTaskWithURL:", reinterpret_cast<void *>(HookDataTaskUrl));
    gs.origDataTaskUrlCb = SwizzleInstanceMethod(calls, sessCls,
        "dataTaskWithURL:completionHandler:", reinterpret_cast<void *>(HookDataTaskUrlCb));
    gs.origUploadTaskReqData = SwizzleInstanceMethod(calls, sessCls,
        "uploadTaskWithRequest:fromData:", reinterpret_cast<void *>(HookUploadTaskReqData));
    gs.origUploadTaskReqDataCb = SwizzleInstanceMethod(calls, sessCls,
        "uploadTaskWithRequest:fromData:completionHandler:", reinterpret_cast<void *>(HookUploadTaskReqDataCb));
    gs.origDownloadTaskReq = SwizzleInstanceMethod(calls, sessCls,
        "downloadTaskWithRequest:", reinterpret_cast<void *>(HookDownloadTaskReq));
    gs.origDownloadTaskReqCb = SwizzleInstanceMethod(calls, sessCls,
        "downloadTaskWithRequest:completionHandler:", reinterpret_cast<void *>(HookDownloadTaskReqCb));
    gs.origDownloadTaskUrl = SwizzleInstanceMethod(calls, sessCls,
        "downloadTaskWithURL:", reinterpret_cast<void *>(HookDownloadTaskUrl));
    gs.origDownloadTaskUrlCb = SwizzleInstanceMethod(calls, sessCls,
        "downloadTaskWithURL:completionHandler:", reinterpret_cast<void *>(HookDownloadTaskUrlCb));
    // Also swizzle concrete CFNetwork / Network.framework session & task-group classes
    // used by iOS 27 WebKit.Networking (NWURLSession, __NSURLSessionLocal, etc.).
    const char *extraSessClasses[] = {
        "NWURLSession",
        "__NSURLSessionLocal",
        "__NSURLSessionTaskGroupForConfiguration",
    };
    for (const char *sc : extraSessClasses) {
        if (void *c = calls.getClass(sc)) {
            void *orig = SwizzleInstanceMethod(calls, c, "dataTaskWithRequest:", reinterpret_cast<void *>(HookLocalDataTaskReq));
            if (orig && hm_pac_strip_instruction(reinterpret_cast<uint64_t>(orig)) !=
                        hm_pac_strip_instruction(reinterpret_cast<uint64_t>(HookLocalDataTaskReq))) {
                std::lock_guard<std::mutex> lock(gHttpMutex);
                gs.origLocalDataTaskReqByCls[c] = orig;
            }
        }
    }
    // Also proactively swizzle concrete CFNetwork & Network.framework (NWURLSession*) task
    // classes so tasks created through private factories or NWURLSession are intercepted on -resume.
    const char *taskClasses[] = {
        "NSURLSessionTask",
        "NSURLSessionDataTask",
        "NWURLSessionTask",
        "NWURLSessionDataTask",
        "NWURLSessionUploadTask",
        "NWURLSessionDownloadTask",
        "__NSCFLocalSessionTask",
        "__NSCFLocalDataTask",
        "__NSCFLocalUploadTask",
        "__NSCFLocalDownloadTask",
        "__NSCFBackgroundSessionTask",
        "__NSCFBackgroundDataTask",
    };
    int swizzledTasks = 0;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        for (const char *tc : taskClasses) {
            if (void *cls = calls.getClass(tc)) {
                SwizzleTaskSelectorOnce(calls, cls, "resume", reinterpret_cast<void *>(HookTaskResume), gs.origTaskResumeByCls);
                SwizzleTaskSelectorOnce(calls, cls, "cancel", reinterpret_cast<void *>(HookTaskCancel), gs.origTaskCancelByCls);
                SwizzleTaskSelectorOnce(calls, cls, "response", reinterpret_cast<void *>(HookTaskResponse), gs.origTaskResponseByCls);
                SwizzleTaskSelectorOnce(calls, cls, "error", reinterpret_cast<void *>(HookTaskError), gs.origTaskErrorByCls);
                SwizzleTaskSelectorOnce(calls, cls, "state", reinterpret_cast<void *>(HookTaskState), gs.origTaskStateByCls);
                ++swizzledTasks;
            }
        }
    }
    gs.installed = true;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
        "Installed NSURLSession -> HarmonyOS NetworkKit bridge (taskClasses=%{public}d)", swizzledTasks);
    return true;
}

void AsyncDispositionInvoke(void *rawBlock, int64_t disposition)
{
    if (!rawBlock) return;
    GuestX18Guard guard;
    auto *box = reinterpret_cast<DispositionBlockBox *>(rawBlock);
    const uint64_t dispId = box->pendingId;
    PendingDispositionDelivery item;
    bool found = false;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        auto it = gAwaitingDisposition.find(dispId);
        if (it != gAwaitingDisposition.end()) {
            item = std::move(it->second);
            gAwaitingDisposition.erase(it);
            found = true;
        }
    }
    if (!found) return;

    GuestSceneCalls calls;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
        "HTTP disposition id=%{public}llu disp=%{public}lld bytes=%{public}zu",
        static_cast<unsigned long long>(item.live.requestId),
        static_cast<long long>(disposition),
        item.bodySize);

    if (item.delegate) {
        if (disposition != 0) {
            if (item.nsData && item.bodySize > 0 &&
                GuestRespondsTo(calls, item.delegate, "URLSession:dataTask:didReceiveData:")) {
                calls.callObjects(item.delegate, "URLSession:dataTask:didReceiveData:",
                    item.live.session, item.live.task, item.nsData);
            }
            if (GuestRespondsTo(calls, item.delegate, "URLSession:task:didCompleteWithError:")) {
                calls.callObjects(item.delegate, "URLSession:task:didCompleteWithError:",
                    item.live.session, item.live.task, nullptr);
            }
        } else {
            void *cancelErr = MakeGuestUrlError(calls, -999, "cancelled");
            if (GuestRespondsTo(calls, item.delegate, "URLSession:task:didCompleteWithError:")) {
                calls.callObjects(item.delegate, "URLSession:task:didCompleteWithError:",
                    item.live.session, item.live.task, cancelErr);
            }
        }
    }

    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        gTaskResponseByPtr.erase(item.live.task);
        gTaskErrorByPtr.erase(item.live.task);
        gTaskStateByPtr.erase(item.live.task);
    }
    ReleaseGuestObj(calls, item.nsData);
    ReleaseGuestObj(calls, item.delegate);
    ReleaseGuestObj(calls, item.live.uploadData);
    ReleaseGuestObj(calls, item.live.request);
    ReleaseGuestObj(calls, item.live.task);
    ReleaseGuestObj(calls, item.live.session);
}

bool DispatchUrlSessionEvents(GuestSceneCalls &calls)
{
    const uint64_t myHandle = CurrentSession().logicalPid;
    std::vector<std::pair<LiveUrlTask, PendingHttpResponse>> ready;
    {
        std::lock_guard<std::mutex> lock(gHttpMutex);
        if (gPendingResps.empty()) return false;
        std::deque<PendingHttpResponse> remaining;
        while (!gPendingResps.empty()) {
            PendingHttpResponse resp = std::move(gPendingResps.front());
            gPendingResps.pop_front();
            auto it = gLiveTasks.find(resp.requestId);
            if (it == gLiveTasks.end()) continue;
            if (myHandle != 0 && it->second.handle != 0 && it->second.handle != myHandle) {
                remaining.push_back(std::move(resp));
                continue;
            }
            LiveUrlTask live = it->second;
            gReqIdByTaskPtr.erase(live.task);
            gLiveTasks.erase(it);
            ready.emplace_back(std::move(live), std::move(resp));
        }
        gPendingResps.swap(remaining);
        gPendingRespCount.store(static_cast<uint32_t>(gPendingResps.size()), std::memory_order_release);
    }
    bool delivered = false;
    for (const auto &entry : ready) {
        const auto &live = entry.first;
        const auto &resp = entry.second;

        void *urlObj = live.request ? calls.callObject(live.request, "URL") : nullptr;
        const bool bodyIsGzip = resp.body.size() >= 2 && resp.body[0] == 0x1f && resp.body[1] == 0x8b;
        void *nsResp = (resp.errorCode == 0)
            ? MakeGuestHttpResponse(calls, urlObj, resp.statusCode, resp.headersJson, bodyIsGzip)
            : nullptr;
        void *nsData = (resp.errorCode == 0)
            ? MakeGuestNSData(calls, resp.body)
            : nullptr;
        void *nsErr = (resp.errorCode != 0)
            ? MakeGuestUrlError(calls, resp.errorCode, resp.errorMsg)
            : nullptr;

        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
            "HTTP deliver id=%{public}llu status=%{public}d bytes=%{public}zu err=%{public}d cb=%{public}d",
            static_cast<unsigned long long>(resp.requestId),
            resp.statusCode, resp.body.size(), resp.errorCode,
            live.completionBlock ? 1 : 0);
        EmitRespTraceLog(resp);

        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gTaskResponseByPtr[live.task] = nsResp;
            gTaskErrorByPtr[live.task] = nsErr;
            gTaskStateByPtr[live.task] = 3; // Completed
        }

        void *dlFileUrl = (live.isDownload && resp.errorCode == 0 && nsData)
            ? WriteDownloadTempFileUrl(calls, resp.requestId, nsData)
            : nullptr;

        if (live.completionBlock) {
            auto *lit = reinterpret_cast<GuestBlockLiteral *>(live.completionBlock);
            const uint64_t fnAddr = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(lit->invoke));
            if (fnAddr) {
                using CbFn = void (*)(void *, void *, void *, void *);
                reinterpret_cast<CbFn>(fnAddr)(live.completionBlock, live.isDownload ? dlFileUrl : nsData, nsResp, nsErr);
            }
            ReleaseGuestBlock(live.completionBlock);
        } else if (live.session || live.task) {
            void *del = (live.task && calls.lookup(live.task, "delegate"))
                ? calls.callObject(live.task, "delegate") : nullptr;
            if (!del && live.session) del = calls.callObject(live.session, "delegate");
            if (del) {
                if (resp.errorCode == 0) {
                    if (live.isDownload) {
                        if (!resp.body.empty() &&
                            GuestRespondsTo(calls, del, "URLSession:downloadTask:didWriteData:totalBytesWritten:totalBytesExpectedToWrite:")) {
                            void *imp = calls.lookup(del, "URLSession:downloadTask:didWriteData:totalBytesWritten:totalBytesExpectedToWrite:");
                            if (imp) {
                                using ProgFn = void (*)(void *, void *, void *, void *, int64_t, int64_t, int64_t);
                                const int64_t sz = static_cast<int64_t>(resp.body.size());
                                reinterpret_cast<ProgFn>(imp)(
                                    del, calls.selector("URLSession:downloadTask:didWriteData:totalBytesWritten:totalBytesExpectedToWrite:"),
                                    live.session, live.task, sz, sz, sz);
                            }
                        }
                        if (dlFileUrl &&
                            GuestRespondsTo(calls, del, "URLSession:downloadTask:didFinishDownloadingToURL:")) {
                            calls.callObjects(del, "URLSession:downloadTask:didFinishDownloadingToURL:",
                                live.session, live.task, dlFileUrl);
                        }
                    } else {
                        if (nsResp && GuestRespondsTo(calls, del, "URLSession:dataTask:didReceiveResponse:completionHandler:")) {
                            void *imp = calls.lookup(del, "URLSession:dataTask:didReceiveResponse:completionHandler:");
                            if (imp) {
                                auto &gs = gUrlSessionGuest.current();
                                if (!gs.dispositionBlock.isa) {
                                    gs.dispositionBlock.isa = calls.getClass("__NSGlobalBlock__");
                                }
                                const uint64_t dispId = gNextDispositionId.fetch_add(1, std::memory_order_relaxed);
                                RetainGuestObj(calls, del);
                                RetainGuestObj(calls, nsData);
                                auto box = std::make_unique<DispositionBlockBox>(DispositionBlockBox {
                                    gs.dispositionBlock.isa,
                                    (1 << 28), // BLOCK_IS_GLOBAL
                                    0,
                                    AsyncDispositionInvoke,
                                    &gAsyncDispositionBlockDesc,
                                    dispId,
                                });
                                DispositionBlockBox *boxPtr = box.get();
                                {
                                    std::lock_guard<std::mutex> lock(gHttpMutex);
                                    PendingDispositionDelivery pendingDel;
                                    pendingDel.live = live;
                                    pendingDel.delegate = del;
                                    pendingDel.nsData = nsData;
                                    pendingDel.bodySize = resp.body.size();
                                    gAwaitingDisposition[dispId] = std::move(pendingDel);
                                    gDispositionBoxes.push_back(std::move(box));
                                    if (gDispositionBoxes.size() > 512) {
                                        gDispositionBoxes.pop_front();
                                    }
                                }
                                using RecvRespFn = void (*)(void *, void *, void *, void *, void *, void *);
                                reinterpret_cast<RecvRespFn>(imp)(
                                    del, calls.selector("URLSession:dataTask:didReceiveResponse:completionHandler:"),
                                    live.session, live.task, nsResp, boxPtr);
                                // Remaining delivery (didReceiveData + didCompleteWithError + release)
                                // is owned by AsyncDispositionInvoke once the delegate calls completionHandler.
                                delivered = true;
                                continue;
                            }
                        }
                        if (nsData && !resp.body.empty() &&
                            GuestRespondsTo(calls, del, "URLSession:dataTask:didReceiveData:")) {
                            calls.callObjects(del, "URLSession:dataTask:didReceiveData:",
                                live.session, live.task, nsData);
                        }
                    }
                    if (GuestRespondsTo(calls, del, "URLSession:task:didCompleteWithError:")) {
                        calls.callObjects(del, "URLSession:task:didCompleteWithError:",
                            live.session, live.task, nullptr);
                    }
                } else {
                    if (GuestRespondsTo(calls, del, "URLSession:task:didCompleteWithError:")) {
                        calls.callObjects(del, "URLSession:task:didCompleteWithError:",
                            live.session, live.task, nsErr);
                    }
                }
            }
        }

        {
            std::lock_guard<std::mutex> lock(gHttpMutex);
            gTaskResponseByPtr.erase(live.task);
            gTaskErrorByPtr.erase(live.task);
            gTaskStateByPtr.erase(live.task);
        }

        ReleaseGuestObj(calls, live.uploadData);
        ReleaseGuestObj(calls, live.request);
        ReleaseGuestObj(calls, live.task);
        ReleaseGuestObj(calls, live.session);
        delivered = true;
    }
    if (delivered) {
        auto &session = CurrentSession();
        session.sceneNeedsFrame.store(true, std::memory_order_release);
        hm_frame_schedule_arm_settle(session.frameSchedule);
    }
    return delivered;
}

} // namespace hm::probe::kits

extern "C" size_t hm_urlsession_poll_requests(uint64_t, char *outJson, size_t capacity)
{
    if (outJson && capacity > 0) outJson[0] = '\0';
    return 0;
}

extern "C" bool hm_urlsession_post_response(
    uint64_t,
    uint64_t requestId,
    int32_t statusCode,
    const char *headersJson,
    const uint8_t *body,
    size_t bodyLen,
    int32_t errorCode,
    const char *errorMsg)
{
    hm::probe::kits::PendingHttpResponse resp;
    resp.requestId = requestId;
    resp.statusCode = statusCode;
    if (headersJson) resp.headersJson = headersJson;
    if (body && bodyLen > 0) resp.body.assign(body, body + bodyLen);
    resp.errorCode = errorCode;
    if (errorMsg) resp.errorMsg = errorMsg;

    hm::probe::kits::WeatherKitRequestMeta wkMeta {};
    bool isWeatherKit = false;
    {
        std::lock_guard<std::mutex> lock(hm::probe::kits::gHttpMutex);
        auto it = hm::probe::kits::gWeatherKitReqs.find(requestId);
        if (it != hm::probe::kits::gWeatherKitReqs.end()) {
            wkMeta = it->second;
            hm::probe::kits::gWeatherKitReqs.erase(it);
            isWeatherKit = true;
        }
    }
    if (isWeatherKit && resp.errorCode == 0 && !resp.body.empty()) {
        const std::string omJson(reinterpret_cast<const char *>(resp.body.data()), resp.body.size());
        const std::string wkJson = hm::probe::kits::TranslateOpenMeteoToWeatherKitV2(omJson, wkMeta);
        if (!wkJson.empty()) {
            resp.statusCode = 200;
            resp.headersJson = "{\"Content-Type\":\"application/json\"}";
            resp.body.assign(wkJson.begin(), wkJson.end());
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosNet",
                "WeatherKit <- Open-Meteo translated id=%{public}llu bytes=%{public}zu",
                static_cast<unsigned long long>(requestId), resp.body.size());
        }
    }

    {
        std::lock_guard<std::mutex> lock(hm::probe::kits::gHttpMutex);
        hm::probe::kits::gPendingResps.push_back(std::move(resp));
        hm::probe::kits::gPendingRespCount.store(
            static_cast<uint32_t>(hm::probe::kits::gPendingResps.size()), std::memory_order_release);
    }
    hm::probe::kits::WakeGuestScene();
    return true;
}
#else
namespace hm::probe::kits {
void ResetUrlSessionKit() {}
bool InstallUrlSessionKit(GuestSceneCalls &) { return false; }
bool DispatchUrlSessionEvents(GuestSceneCalls &) { return false; }
}
extern "C" size_t hm_urlsession_poll_requests(uint64_t, char *outJson, size_t)
{
    if (outJson) outJson[0] = '\0';
    return 0;
}
extern "C" bool hm_urlsession_post_response(uint64_t, uint64_t, int32_t, const char *, const uint8_t *, size_t, int32_t, const char *)
{
    return false;
}
#endif
