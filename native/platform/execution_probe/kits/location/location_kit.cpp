#include "location_kit.h"

#include <atomic>
#include <cmath>
#include <cstdio>
#include <dlfcn.h>
#include <mutex>
#include <string>

#if defined(__aarch64__) && defined(HM_HAS_AOT_TARGET)
namespace hm::probe::kits {
namespace {

struct GeoCoord2D {
    double latitude;
    double longitude;
};

struct HostLocationSnapshot {
    bool hasFix = false;
    uint64_t seq = 0;
    double latitude = 39.9042;   // Beijing fallback when host location unavailable
    double longitude = 116.4074;
    double altitude = 43.0;
    double accuracy = 15.0;
    double speed = 0.0;
    double course = -1.0;
    int64_t timestampMs = 0;
    std::string city = "Beijing";
    std::string state = "Beijing";
    std::string country = "China";
    std::string countryCode = "CN";
    std::string subLocality;
    std::string street;
    std::string postalCode;
};

std::mutex gHostLocMutex;
HostLocationSnapshot gHostLoc;
std::atomic<uint64_t> gHostLocSeq {0};

HostLocationSnapshot SnapshotHostLocation()
{
    std::lock_guard<std::mutex> lock(gHostLocMutex);
    return gHostLoc;
}

struct LocationState {
    bool installed = false;
    GuestSceneCalls calls {};
    double latitude = 39.9042;
    double longitude = 116.4074;
    uint64_t cachedLocSeq = UINT64_MAX;
    uint64_t cachedGeoSeq = UINT64_MAX;
    void *cachedLocation = nullptr;
    void *cachedGeoMapItem = nullptr;
    void *clsHMGeoTicket = nullptr;
    std::mutex queueMutex;
    std::unordered_map<void *, void *> managerQueues;

    void *origInitBundleId = nullptr;
    void *origInitBundlePath = nullptr;
    void *origSetDelegate = nullptr;
    void *origReverseGeocode = nullptr;
    void *origReverseGeocodeLocale = nullptr;
    void *origTicketRevGeo = nullptr;
    void *origTicketFwdGeo = nullptr;
    void *origPerformRequests = nullptr;
    void *origFetchAvail = nullptr;
    void *origGenerateToken = nullptr;
    void *origDefaultCities = nullptr;
    void *origGeoTimezone = nullptr;
    void *origPlacemarkTimeZone = nullptr;
    const char *(*selGetName)(void *) = nullptr;
    void *(*guestDlsym)(void *, const char *) = nullptr;
    uint32_t authLogCount = 0;

    uint64_t (*dispatchTime)(uint64_t, int64_t) = nullptr;
    void (*dispatchAfterF)(uint64_t, void *, void *, void (*)(void *)) = nullptr;
    void *mainQueue = nullptr;
};

PerGuestState<LocationState> gLocState;
std::once_flag gInitOnce;
using IsLocatingEnabledFn = int32_t (*)(bool *enabled);
IsLocatingEnabledFn gIsLocatingEnabled = nullptr;

void EnsureLoaded()
{
    std::call_once(gInitOnce, []() {
        if (void *h = dlopen("liblocation_ndk.so", RTLD_LAZY | RTLD_LOCAL)) {
            gIsLocatingEnabled = reinterpret_cast<IsLocatingEnabledFn>(
                dlsym(h, "OH_Location_IsLocatingEnabled"));
        }
    });
}

void *ResolveGuestLocSym(LocationState &st, const char *name)
{
    if (!st.guestDlsym) {
        const auto addr = hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_dlsym"));
        st.guestDlsym = reinterpret_cast<decltype(st.guestDlsym)>(hm_pac_sign_pointer(addr, 0, 0));
    }
    if (!st.guestDlsym) return nullptr;
    SyncCurrentGuestX18();
    return st.guestDlsym(reinterpret_cast<void *>(static_cast<intptr_t>(-2)), name);
}

void EnsureDispatchSyms(LocationState &st)
{
    if (st.dispatchAfterF) return;
    if (void *s = ResolveGuestLocSym(st, "dispatch_time")) {
        const auto raw = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(s));
        st.dispatchTime = reinterpret_cast<decltype(st.dispatchTime)>(hm_pac_sign_pointer(raw, 0, 0));
    }
    if (void *s = ResolveGuestLocSym(st, "dispatch_after_f")) {
        const auto raw = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(s));
        st.dispatchAfterF = reinterpret_cast<decltype(st.dispatchAfterF)>(hm_pac_sign_pointer(raw, 0, 0));
    }
    st.mainQueue = ResolveGuestLocSym(st, "_dispatch_main_q");
}

void *GetOrCreateGuestLocation(LocationState &st)
{
    const uint64_t curSeq = gHostLocSeq.load(std::memory_order_acquire);
    if (st.cachedLocation && st.cachedLocSeq == curSeq) return st.cachedLocation;
    const HostLocationSnapshot snap = SnapshotHostLocation();
    st.latitude = snap.latitude;
    st.longitude = snap.longitude;
    void *clsLoc = st.calls.getClass("CLLocation");
    if (!clsLoc) return nullptr;
    void *alloced = st.calls.callObject(clsLoc, "alloc");
    if (!alloced) return nullptr;
    void *loc = nullptr;
    void *clsDate = st.calls.getClass("NSDate");
    void *nowDate = clsDate ? st.calls.callObject(clsDate, "date") : nullptr;
    if (nowDate) {
        if (void *impFull = st.calls.lookup(alloced, "initWithCoordinate:altitude:horizontalAccuracy:verticalAccuracy:timestamp:")) {
            SyncCurrentGuestX18();
            using FullInitFn = void *(*)(void *, void *, GeoCoord2D, double, double, double, void *);
            loc = reinterpret_cast<FullInitFn>(impFull)(
                alloced,
                st.calls.selector("initWithCoordinate:altitude:horizontalAccuracy:verticalAccuracy:timestamp:"),
                GeoCoord2D{snap.latitude, snap.longitude}, snap.altitude,
                snap.accuracy > 0.0 ? snap.accuracy : 15.0, 10.0, nowDate);
        }
    }
    if (!loc) {
        if (void *impInit = st.calls.lookup(alloced, "initWithLatitude:longitude:")) {
            SyncCurrentGuestX18();
            using InitFn = void *(*)(void *, void *, double, double);
            loc = reinterpret_cast<InitFn>(impInit)(
                alloced, st.calls.selector("initWithLatitude:longitude:"), snap.latitude, snap.longitude);
        }
    }
    if (loc) {
        if (st.cachedLocation) {
            st.calls.callObject(st.cachedLocation, "release");
        }
        st.cachedLocation = loc;
        st.cachedLocSeq = snap.seq;
        void *desc = st.calls.callObject(loc, "description");
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "CoreLocation: created CLLocation=%{public}p hostFix=%{public}d desc='%{public}s'",
            loc, snap.hasFix ? 1 : 0, desc ? GuestStringToUtf8(st.calls, desc).c_str() : "(null)");
    }
    return loc;
}

void *CreateHostPlacemark(LocationState &st, void *location)
{
    void *loc = location ? location : GetOrCreateGuestLocation(st);
    void *clsPlacemark = st.calls.getClass("CLPlacemark");
    if (!clsPlacemark || !loc) return nullptr;
    const HostLocationSnapshot snap = SnapshotHostLocation();
    std::string displayCity = snap.city;
    if (displayCity.empty()) displayCity = snap.state;
    if (displayCity.empty()) displayCity = snap.country;
    if (displayCity.empty()) {
        char buf[64] {};
        std::snprintf(buf, sizeof(buf), "%.2f, %.2f", snap.latitude, snap.longitude);
        displayCity = buf;
    }
    void *clsPostal = st.calls.getClass("CNMutablePostalAddress");
    void *postal = nullptr;
    if (clsPostal) {
        void *alloced = st.calls.callObject(clsPostal, "alloc");
        if (alloced) postal = st.calls.callObject(alloced, "init");
        if (postal) {
            auto setStr = [&](const char *setter, const std::string &val) {
                if (val.empty()) return;
                if (void *imp = st.calls.lookup(postal, setter)) {
                    void *ns = Utf8ToGuestString(st.calls, val.c_str());
                    if (ns) {
                        SyncCurrentGuestX18();
                        using Fn = void (*)(void *, void *, void *);
                        reinterpret_cast<Fn>(imp)(postal, st.calls.selector(setter), ns);
                    }
                }
            };
            setStr("setCity:", displayCity);
            setStr("setState:", snap.state.empty() ? displayCity : snap.state);
            setStr("setCountry:", snap.country);
            setStr("setISOCountryCode:", snap.countryCode);
            setStr("setSubLocality:", snap.subLocality);
            setStr("setStreet:", snap.street);
            setStr("setPostalCode:", snap.postalCode);
        }
    }
    if (void *impPm = st.calls.lookup(clsPlacemark, "placemarkWithLocation:name:postalAddress:")) {
        SyncCurrentGuestX18();
        using Fn = void *(*)(void *, void *, void *, void *, void *);
        void *pm = reinterpret_cast<Fn>(impPm)(
            clsPlacemark, st.calls.selector("placemarkWithLocation:name:postalAddress:"),
            loc, Utf8ToGuestString(st.calls, displayCity.c_str()), postal);
        if (pm) return pm;
    }
    return nullptr;
}

void *GetOrCreateHostGeoMapItem(LocationState &st)
{
    const uint64_t curSeq = gHostLocSeq.load(std::memory_order_acquire);
    if (st.cachedGeoMapItem && st.cachedGeoSeq == curSeq) return st.cachedGeoMapItem;
    const HostLocationSnapshot snap = SnapshotHostLocation();
    void *pm = CreateHostPlacemark(st, nullptr);
    void *item = pm ? st.calls.callObject(pm, "_geoMapItem") : nullptr;
    if (!item) {
        // Fallback: build MKPlacemark -> _geoMapItem
        if (void *clsMkPm = st.calls.getClass("MKPlacemark")) {
            void *alloced = st.calls.callObject(clsMkPm, "alloc");
            if (alloced) {
                if (void *impInit = st.calls.lookup(alloced, "initWithCoordinate:")) {
                    SyncCurrentGuestX18();
                    using Fn = void *(*)(void *, void *, GeoCoord2D);
                    void *mkPm = reinterpret_cast<Fn>(impInit)(
                        alloced, st.calls.selector("initWithCoordinate:"),
                        GeoCoord2D{snap.latitude, snap.longitude});
                    if (mkPm) item = st.calls.callObject(mkPm, "_geoMapItem");
                }
            }
        }
    }
    if (item) {
        st.calls.callObject(item, "retain");
        if (st.cachedGeoMapItem) {
            st.calls.callObject(st.cachedGeoMapItem, "release");
        }
        st.cachedGeoMapItem = item;
        st.cachedGeoSeq = snap.seq;
        void *wdName = st.calls.callObject(item, "weatherDisplayName");
        void *tzObj = st.calls.callObject(item, "timezone");
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "GeoServices: created GEOMapItem=%{public}p weatherDisplayName='%{public}s' tz=%{public}p",
            item, wdName ? GuestStringToUtf8(st.calls, wdName).c_str() : "(null)", tzObj);
    } else {
        OH_LOG_Print(LOG_APP, LOG_WARN, 0x484d, "HarmoniosKits",
            "GeoServices: failed to create GEOMapItem (pm=%{public}p)", pm);
    }
    return item;
}

void NotifyDelegateAuth(LocationState &st, void *manager, void *explicitDelegate = nullptr)
{
    if (!manager) return;
    void *delegate = explicitDelegate ? explicitDelegate : st.calls.callObject(manager, "delegate");
    if (!delegate) return;
    if (void *impDidChange = st.calls.lookup(delegate, "locationManagerDidChangeAuthorization:")) {
        SyncCurrentGuestX18();
        using Fn = void (*)(void *, void *, void *);
        reinterpret_cast<Fn>(impDidChange)(
            delegate, st.calls.selector("locationManagerDidChangeAuthorization:"), manager);
    } else if (void *impOld = st.calls.lookup(delegate, "locationManager:didChangeAuthorizationStatus:")) {
        SyncCurrentGuestX18();
        using Fn = void (*)(void *, void *, void *, int32_t);
        reinterpret_cast<Fn>(impOld)(
            delegate, st.calls.selector("locationManager:didChangeAuthorizationStatus:"), manager, 4);
    }
}

void DeliverLocationUpdate(LocationState &st, void *manager, void *explicitDelegate = nullptr)
{
    if (!manager) return;
    void *delegate = explicitDelegate ? explicitDelegate : st.calls.callObject(manager, "delegate");
    if (!delegate) return;
    void *loc = GetOrCreateGuestLocation(st);
    if (!loc) return;
    void *clsArr = st.calls.getClass("NSArray");
    if (!clsArr) return;
    void *impArr = st.calls.lookup(clsArr, "arrayWithObject:");
    if (!impArr) return;
    SyncCurrentGuestX18();
    using ArrFn = void *(*)(void *, void *, void *);
    void *arr = reinterpret_cast<ArrFn>(impArr)(clsArr, st.calls.selector("arrayWithObject:"), loc);
    if (!arr) return;
    if (void *impUpdate = st.calls.lookup(delegate, "locationManager:didUpdateLocations:")) {
        SyncCurrentGuestX18();
        using Fn = void (*)(void *, void *, void *, void *);
        reinterpret_cast<Fn>(impUpdate)(
            delegate, st.calls.selector("locationManager:didUpdateLocations:"), manager, arr);
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "CoreLocation: delivered CLLocation(%.4f, %.4f) to delegate=%{public}p",
            st.latitude, st.longitude, delegate);
    }
}

struct DeferredLocCtx {
    void *manager;
    void *delegate;
    bool deliverLoc;
    bool notifyAuth;
};

void DeferredDeliverCallback(void *rawCtx)
{
    GuestX18Guard guard;
    auto *ctx = static_cast<DeferredLocCtx *>(rawCtx);
    if (!ctx) return;
    void *manager = ctx->manager;
    void *delegate = ctx->delegate;
    bool deliverLoc = ctx->deliverLoc;
    const bool notifyAuth = ctx->notifyAuth;
    delete ctx;

    auto &st = gLocState.current();
    // Starting updates can be a direct consequence of the authorization
    // callback. Replaying authorization for each location request sends
    // clients such as Compass into a dispatch_after feedback loop.
    if (notifyAuth) NotifyDelegateAuth(st, manager, delegate);
    if (deliverLoc) {
        DeliverLocationUpdate(st, manager, delegate);
    }
    if (manager) st.calls.callObject(manager, "release");
}

void ScheduleDelivery(LocationState &st, void *manager, void *delegate, void *queue, bool deliverLoc, int64_t delayNs, bool notifyAuth = true)
{
    if (!manager) return;
    EnsureDispatchSyms(st);
    void *targetQ = queue;
    if (!targetQ) {
        std::lock_guard<std::mutex> lock(st.queueMutex);
        auto it = st.managerQueues.find(manager);
        if (it != st.managerQueues.end()) targetQ = it->second;
    }
    if (!targetQ) targetQ = st.mainQueue;
    if (!st.dispatchAfterF || !st.dispatchTime || !targetQ) return;
    st.calls.callObject(manager, "retain");
    auto *ctx = new DeferredLocCtx {manager, delegate, deliverLoc, notifyAuth};
    SyncCurrentGuestX18();
    const uint64_t when = st.dispatchTime(0ULL, delayNs);
    st.dispatchAfterF(when, targetQ, ctx, DeferredDeliverCallback);
}

bool HookLocationServicesEnabled(void *, void *)
{
    GuestX18Guard guard;
    return true;
}

int32_t HookLocationAuthStatus(void *self, void *sel)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    if (st.authLogCount < 8) {
        ++st.authLogCount;
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "CoreLocation: authStatus query self=%{public}p -> 4", self);
    }
    return 4; // kCLAuthorizationStatusAuthorizedWhenInUse
}

int32_t HookLocationAuthStatusForBundle(void *, void *, void *)
{
    GuestX18Guard guard;
    return 4;
}

int32_t HookLocationAuthStatusForBundleAndPath(void *, void *, void *, void *)
{
    GuestX18Guard guard;
    return 4;
}

int64_t HookAccuracyAuthorization(void *, void *)
{
    GuestX18Guard guard;
    return 0; // CLAccuracyAuthorizationFullAccuracy
}

bool HookAuthorizedForWidgetUpdates(void *, void *)
{
    GuestX18Guard guard;
    return true;
}

void *HookLocationGetter(void *, void *)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    return GetOrCreateGuestLocation(st);
}

void *HookInitWithEffectiveBundleId(void *self, void *sel, void *bundleId, void *delegate, void *queue)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    void *obj = self;
    if (st.origInitBundleId) {
        using Fn = void *(*)(void *, void *, void *, void *, void *);
        obj = reinterpret_cast<Fn>(st.origInitBundleId)(self, sel, bundleId, delegate, queue);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "CoreLocation: initWithEffectiveBundleIdentifier:'%{public}s' delegate=%{public}p queue=%{public}p",
        GuestStringToUtf8(st.calls, bundleId).c_str(), delegate, queue);
    if (obj && queue) {
        std::lock_guard<std::mutex> lock(st.queueMutex);
        st.managerQueues[obj] = queue;
    }
    if (obj && delegate) {
        ScheduleDelivery(st, obj, delegate, queue, true, 150LL * 1000LL * 1000LL);
    }
    return obj;
}

void *HookInitWithEffectiveBundlePath(void *self, void *sel, void *bundlePath, void *delegate, void *queue)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    void *obj = self;
    if (st.origInitBundlePath) {
        using Fn = void *(*)(void *, void *, void *, void *, void *);
        obj = reinterpret_cast<Fn>(st.origInitBundlePath)(self, sel, bundlePath, delegate, queue);
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "CoreLocation: initWithEffectiveBundlePath:'%{public}s' delegate=%{public}p queue=%{public}p",
        GuestStringToUtf8(st.calls, bundlePath).c_str(), delegate, queue);
    if (obj && queue) {
        std::lock_guard<std::mutex> lock(st.queueMutex);
        st.managerQueues[obj] = queue;
    }
    if (obj && delegate) {
        ScheduleDelivery(st, obj, delegate, queue, true, 150LL * 1000LL * 1000LL);
    }
    return obj;
}

void HookSetDelegate(void *self, void *sel, void *delegate)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    if (st.origSetDelegate) {
        using Fn = void (*)(void *, void *, void *);
        reinterpret_cast<Fn>(st.origSetDelegate)(self, sel, delegate);
    }
}

void HookRequestAuthorization(void *self, void *)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    ScheduleDelivery(st, self, nullptr, nullptr, false, 30LL * 1000LL * 1000LL);
}

void HookStartUpdatingLocation(void *self, void *)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    ScheduleDelivery(st, self, nullptr, nullptr, true, 30LL * 1000LL * 1000LL, false);
}

void HookReverseGeocode(void *self, void *, void *location, void *completion)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "CoreLocation: reverseGeocodeLocation called");
    if (!completion) return;
    void *pm = CreateHostPlacemark(st, location);
    if (pm) {
        void *clsArr = st.calls.getClass("NSArray");
        void *impArr = clsArr ? st.calls.lookup(clsArr, "arrayWithObject:") : nullptr;
        if (impArr) {
            SyncCurrentGuestX18();
            using ArrFn = void *(*)(void *, void *, void *);
            void *arr = reinterpret_cast<ArrFn>(impArr)(clsArr, st.calls.selector("arrayWithObject:"), pm);
            InvokeBlockTwoPtrs(completion, arr, nullptr);
            return;
        }
    }
    InvokeBlockTwoPtrs(completion, CreateGuestEmptyArray(st.calls), nullptr);
}

void HookReverseGeocodeLocale(void *self, void *, void *location, void *, void *completion)
{
    HookReverseGeocode(self, nullptr, location, completion);
}

// --- HMGeoTicket (implements GEOMapServiceTicket submission callbacks) ---
void DeliverGeoTicketHandler(LocationState &st, void *handler)
{
    if (!handler) return;
    void *item = GetOrCreateHostGeoMapItem(st);
    if (item) {
        void *clsArr = st.calls.getClass("NSArray");
        void *impArr = clsArr ? st.calls.lookup(clsArr, "arrayWithObject:") : nullptr;
        if (impArr) {
            SyncCurrentGuestX18();
            using ArrFn = void *(*)(void *, void *, void *);
            void *arr = reinterpret_cast<ArrFn>(impArr)(clsArr, st.calls.selector("arrayWithObject:"), item);
            InvokeBlockTwoPtrs(handler, arr, nullptr);
            OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
                "GeoServices: delivered GEOMapItem array=%{public}p to ticket handler", arr);
            return;
        }
    }
    InvokeBlockTwoPtrs(handler, CreateGuestEmptyArray(st.calls), nullptr);
}

void TicketSubmit5(void *, void *, void *handler, void *, int64_t, void *, void *)
{
    GuestX18Guard guard;
    DeliverGeoTicketHandler(gLocState.current(), handler);
}

void TicketSubmit2(void *, void *, void *handler, void *)
{
    GuestX18Guard guard;
    DeliverGeoTicketHandler(gLocState.current(), handler);
}

void TicketSubmit3(void *, void *, void *handler, int64_t, void *)
{
    GuestX18Guard guard;
    DeliverGeoTicketHandler(gLocState.current(), handler);
}

void TicketSubmitQueue3(void *, void *, void *handler, void *, void *)
{
    GuestX18Guard guard;
    DeliverGeoTicketHandler(gLocState.current(), handler);
}

void *EnsureHMGeoTicketClass(LocationState &st)
{
    if (st.clsHMGeoTicket) return st.clsHMGeoTicket;
    if (void *existing = st.calls.getClass("HMGeoTicket")) {
        st.clsHMGeoTicket = existing;
        return existing;
    }
    void *nsObject = st.calls.getClass("NSObject");
    if (!nsObject) return nullptr;
    using AllocPairFn = void *(*)(void *, const char *, size_t);
    using AddMethodFn = bool (*)(void *, void *, void *, const char *);
    using RegisterPairFn = void (*)(void *);
    auto allocPair = reinterpret_cast<AllocPairFn>(hm_pac_sign_pointer(
        hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_objc_allocateClassPair")), 0, 0));
    auto addMethod = reinterpret_cast<AddMethodFn>(hm_pac_sign_pointer(
        hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_class_addMethod")), 0, 0));
    auto regPair = reinterpret_cast<RegisterPairFn>(hm_pac_sign_pointer(
        hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_objc_registerClassPair")), 0, 0));
    if (!allocPair || !addMethod || !regPair) return nullptr;

    SyncCurrentGuestX18();
    void *cls = allocPair(nsObject, "HMGeoTicket", 0);
    if (!cls) return nullptr;
    addMethod(cls, st.calls.selector("submitWithHandler:auditToken:timeout:networkActivity:queue:"),
              reinterpret_cast<void *>(TicketSubmit5), "v@:@^v@q@@");
    addMethod(cls, st.calls.selector("submitWithHandler:networkActivity:"),
              reinterpret_cast<void *>(TicketSubmit2), "v@:@@");
    addMethod(cls, st.calls.selector("submitWithHandler:timeout:networkActivity:"),
              reinterpret_cast<void *>(TicketSubmit3), "v@:@q@");
    addMethod(cls, st.calls.selector("submitWithHandler:queue:networkActivity:"),
              reinterpret_cast<void *>(TicketSubmitQueue3), "v@:@@@");
    // Compass on iOS 27 also sends the reversed option order. Both variants
    // pass the handler first and share the existing synchronous delivery.
    addMethod(cls, st.calls.selector("submitWithHandler:networkActivity:queue:"),
              reinterpret_cast<void *>(TicketSubmitQueue3), "v@:@@@");
    addMethod(cls, st.calls.selector("cancel"),
              reinterpret_cast<void *>(HookNoopVoid), "v@:");
    regPair(cls);
    st.clsHMGeoTicket = cls;
    return cls;
}

void *CreateGeoTicket(LocationState &st)
{
    void *cls = EnsureHMGeoTicketClass(st);
    if (!cls) return nullptr;
    void *alloced = st.calls.callObject(cls, "alloc");
    if (!alloced) return nullptr;
    void *obj = st.calls.callObject(alloced, "init");
    if (!obj) return nullptr;
    return st.calls.callObject(obj, "autorelease");
}

void *HookTicketForReverseGeocodeAny(void *, void *sel)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    using SelNameFn = const char *(*)(void *);
    if (!st.selGetName) {
        st.selGetName = reinterpret_cast<SelNameFn>(hm_pac_sign_pointer(
            hm_pac_strip_instruction(GuestObjcRuntimeSymbol("_sel_getName")), 0, 0));
    }
    const char *sname = (sel && st.selGetName) ? st.selGetName(sel) : "?";
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "GeoServices: %{public}s -> HMGeoTicket(host)", sname ? sname : "?");
    return CreateGeoTicket(st);
}

void *HookTicketForReverseGeocode(void *, void *, GeoCoord2D coord, uint8_t, uint8_t, void *)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "GeoServices: ticketForReverseGeocodeCoordinate(%.4f, %.4f)", coord.latitude, coord.longitude);
    return CreateGeoTicket(st);
}

void *HookTicketForForwardGeocode(void *, void *, void *str, uint32_t, void *)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "GeoServices: ticketForForwardGeocodeString:'%{public}s'",
        GuestStringToUtf8(st.calls, str).c_str());
    return CreateGeoTicket(st);
}

bool HookLimitsPrecision(void *, void *)
{
    GuestX18Guard guard;
    return false;
}

bool HookIsLocationShiftRequired(void *, void *, GeoCoord2D)
{
    GuestX18Guard guard;
    return false;
}

void HookShiftCoordinate(void *, void *, GeoCoord2D coord, double accuracy, void *completion, void *, void *, void *)
{
    GuestX18Guard guard;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "GeoServices: shiftCoordinate(%.4f, %.4f) -> pass-through", coord.latitude, coord.longitude);
    if (!completion) return;
    auto *lit = static_cast<GuestBlockLiteral *>(completion);
    const uint64_t fnAddr = hm_pac_strip_instruction(reinterpret_cast<uint64_t>(lit->invoke));
    if (!fnAddr) return;
    SyncCurrentGuestX18();
    using Fn = void (*)(void *, GeoCoord2D, double);
    reinterpret_cast<Fn>(hm_pac_sign_pointer(fnAddr, 0, 0))(completion, coord, accuracy);
}

void *HookGeoTimezone(void *self, void *sel)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    if (st.origGeoTimezone) {
        SyncCurrentGuestX18();
        using Fn = void *(*)(void *, void *);
        if (void *tz = reinterpret_cast<Fn>(st.origGeoTimezone)(self, sel)) {
            return tz;
        }
    }
    if (void *clsTz = st.calls.getClass("NSTimeZone")) {
        return st.calls.callObject(clsTz, "localTimeZone");
    }
    return nullptr;
}

void *HookPlacemarkTimeZone(void *self, void *sel)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    if (st.origPlacemarkTimeZone) {
        SyncCurrentGuestX18();
        using Fn = void *(*)(void *, void *);
        if (void *tz = reinterpret_cast<Fn>(st.origPlacemarkTimeZone)(self, sel)) {
            return tz;
        }
    }
    if (void *clsTz = st.calls.getClass("NSTimeZone")) {
        return st.calls.callObject(clsTz, "localTimeZone");
    }
    return nullptr;
}

void HookPerformWeatherRequests(void *self, void *sel, void *req, void *completion)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "WeatherDaemon: performRequestsWith:%{public}p completion:%{public}p", req, completion);
    if (st.origPerformRequests) {
        using Fn = void (*)(void *, void *, void *, void *);
        reinterpret_cast<Fn>(st.origPerformRequests)(self, sel, req, completion);
    }
}

void HookFetchWeatherAvail(void *self, void *sel, void *req, void *completion)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "WeatherDaemon: fetchAvailableDataSetsWith:%{public}p completion:%{public}p", req, completion);
    if (st.origFetchAvail) {
        using Fn = void (*)(void *, void *, void *, void *);
        reinterpret_cast<Fn>(st.origFetchAvail)(self, sel, req, completion);
    }
}

void HookGenerateWeatherToken(void *self, void *sel, void *url, void *completion)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    std::string urlStr;
    if (url) {
        urlStr = GuestStringToUtf8(st.calls, st.calls.callObject(url, "absoluteString"));
    }
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "WeatherDaemon: generateTokenWithUrl:%{public}s completion:%{public}p",
        urlStr.empty() ? "(nil)" : urlStr.c_str(), completion);
    if (st.origGenerateToken) {
        using Fn = void (*)(void *, void *, void *, void *);
        reinterpret_cast<Fn>(st.origGenerateToken)(self, sel, url, completion);
    }
}

int64_t HookNWPathStatus(void *, void *)
{
    GuestX18Guard guard;
    return 1; // NWPathStatusSatisfied
}

bool HookNWPathUsesInterfaceType(void *, void *, int64_t ifaceType)
{
    GuestX18Guard guard;
    return ifaceType == 1; // NWInterfaceTypeWiFi
}

void *HookWCDefaultCities(void *self, void *sel)
{
    GuestX18Guard guard;
    auto &st = gLocState.current();
    void *res = nullptr;
    if (st.origDefaultCities) {
        using Fn = void *(*)(void *, void *);
        res = reinterpret_cast<Fn>(st.origDefaultCities)(self, sel);
    }
    unsigned long cnt = res ? st.calls.callCount(res, "count") : 0;
    OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
        "WeatherCore: WCDefaultCityManager.defaultCities -> count=%{public}lu", cnt);
    return res;
}

} // namespace

void ResetLocationKit() { gLocState.eraseCurrent(); }

bool InstallLocationKit(GuestSceneCalls &calls)
{
    EnsureLoaded();
    auto &st = gLocState.current();
    if (st.installed) return false;
    void *cls = calls.getClass("CLLocationManager");
    if (!cls) return false;
    st.calls = calls;
    SwizzleClassMethod(calls, cls, "locationServicesEnabled", reinterpret_cast<void *>(HookLocationServicesEnabled));
    SwizzleClassMethod(calls, cls, "authorizationStatus", reinterpret_cast<void *>(HookLocationAuthStatus));
    SwizzleClassMethod(calls, cls, "authorizationStatusForBundle:", reinterpret_cast<void *>(HookLocationAuthStatusForBundle));
    SwizzleClassMethod(calls, cls, "authorizationStatusForBundleIdentifier:", reinterpret_cast<void *>(HookLocationAuthStatusForBundle));
    SwizzleClassMethod(calls, cls, "authorizationStatusForBundlePath:", reinterpret_cast<void *>(HookLocationAuthStatusForBundle));
    SwizzleClassMethod(calls, cls, "_authorizationStatusForBundleIdentifier:bundlePath:", reinterpret_cast<void *>(HookLocationAuthStatusForBundleAndPath));
    SwizzleInstanceMethod(calls, cls, "authorizationStatus", reinterpret_cast<void *>(HookLocationAuthStatus));
    SwizzleInstanceMethod(calls, cls, "_authorizationStatus", reinterpret_cast<void *>(HookLocationAuthStatus));
    SwizzleInstanceMethod(calls, cls, "accuracyAuthorization", reinterpret_cast<void *>(HookAccuracyAuthorization));
    SwizzleInstanceMethod(calls, cls, "_limitsPrecision", reinterpret_cast<void *>(HookLimitsPrecision));
    SwizzleInstanceMethod(calls, cls, "isAuthorizedForWidgetUpdates", reinterpret_cast<void *>(HookAuthorizedForWidgetUpdates));
    SwizzleInstanceMethod(calls, cls, "authorizedForWidgetUpdates", reinterpret_cast<void *>(HookAuthorizedForWidgetUpdates));
    SwizzleInstanceMethod(calls, cls, "location", reinterpret_cast<void *>(HookLocationGetter));
    st.origInitBundleId = SwizzleInstanceMethod(calls, cls, "initWithEffectiveBundleIdentifier:delegate:onQueue:", reinterpret_cast<void *>(HookInitWithEffectiveBundleId));
    st.origInitBundlePath = SwizzleInstanceMethod(calls, cls, "initWithEffectiveBundlePath:delegate:onQueue:", reinterpret_cast<void *>(HookInitWithEffectiveBundlePath));
    st.origSetDelegate = SwizzleInstanceMethod(calls, cls, "setDelegate:", reinterpret_cast<void *>(HookSetDelegate));
    SwizzleInstanceMethod(calls, cls, "requestWhenInUseAuthorization", reinterpret_cast<void *>(HookRequestAuthorization));
    SwizzleInstanceMethod(calls, cls, "requestAlwaysAuthorization", reinterpret_cast<void *>(HookRequestAuthorization));
    SwizzleInstanceMethod(calls, cls, "startUpdatingLocation", reinterpret_cast<void *>(HookStartUpdatingLocation));
    SwizzleInstanceMethod(calls, cls, "requestLocation", reinterpret_cast<void *>(HookStartUpdatingLocation));
    SwizzleInstanceMethod(calls, cls, "stopUpdatingLocation", reinterpret_cast<void *>(HookNoopVoid));

    if (void *clsGeo = calls.getClass("CLGeocoder")) {
        st.origReverseGeocode = SwizzleInstanceMethod(calls, clsGeo, "reverseGeocodeLocation:completionHandler:", reinterpret_cast<void *>(HookReverseGeocode));
        st.origReverseGeocodeLocale = SwizzleInstanceMethod(calls, clsGeo, "reverseGeocodeLocation:preferredLocale:completionHandler:", reinterpret_cast<void *>(HookReverseGeocodeLocale));
    }
    if (void *clsPm = calls.getClass("CLPlacemark")) {
        st.origPlacemarkTimeZone = SwizzleInstanceMethod(calls, clsPm, "timeZone",
            reinterpret_cast<void *>(HookPlacemarkTimeZone));
    }
    for (const char *geoItemClsName : {"GEOMapItemStorage", "GEOBaseMapItem"}) {
        if (void *clsGeoItem = calls.getClass(geoItemClsName)) {
            void *orig = SwizzleInstanceMethod(calls, clsGeoItem, "timezone",
                reinterpret_cast<void *>(HookGeoTimezone));
            if (orig && !st.origGeoTimezone) st.origGeoTimezone = orig;
        }
    }

    if (void *clsGeoSvc = calls.getClass("GEOMapService")) {
        const char *revSels[] = {
            "ticketForReverseGeocodeCoordinate:shiftLocationsIfNeeded:preserveOriginalLocation:traits:",
            "ticketForReverseGeocodeCoordinate:shiftLocationsIfNeeded:traits:",
            "ticketForReverseGeocodeCoordinate:includeEntryPoints:shiftLocationsIfNeeded:traits:",
            "ticketForReverseGeocodeCoordinate:includeEntryPoints:shiftLocationsIfNeeded:preserveOriginalLocation:traits:",
            "ticketForReverseGeocodeCoordinate:floor:includeEntryPoints:shiftLocationsIfNeeded:preserveOriginalLocation:traits:",
            "ticketForReverseGeocodeLocation:traits:",
            "ticketForReverseGeocodeLocation:placeTypeLimit:traits:",
            "ticketForReverseGeocodeLocation:preserveOriginalLocation:placeTypeLimit:traits:",
            "_cl_ticketForReverseGeocodeLocation:traits:",
            "_searchable_ticketForReverseGeocodeCoordinate:includeEntryPoints:shiftLocationsIfNeeded:preserveOriginalLocation:traits:",
            "_searchable_ticketForReverseGeocodeCoordinate:floor:includeEntryPoints:shiftLocationsIfNeeded:preserveOriginalLocation:traits:",
        };
        int revCount = 0;
        for (const char *s : revSels) {
            if (SwizzleInstanceMethod(calls, clsGeoSvc, s, reinterpret_cast<void *>(HookTicketForReverseGeocodeAny))) {
                ++revCount;
            }
        }
        st.origTicketFwdGeo = SwizzleInstanceMethod(
            calls, clsGeoSvc,
            "ticketForForwardGeocodeString:maxResults:traits:",
            reinterpret_cast<void *>(HookTicketForForwardGeocode));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "GeoServices: swizzled GEOMapService revCount=%{public}d fwd=%{public}p",
            revCount, st.origTicketFwdGeo);
    }
    if (void *clsMkSvc = calls.getClass("MKMapService")) {
        SwizzleInstanceMethod(calls, clsMkSvc, "ticketForReverseGeocodeCoordinate:traits:",
            reinterpret_cast<void *>(HookTicketForReverseGeocodeAny));
        SwizzleInstanceMethod(calls, clsMkSvc, "ticketForReverseGeocodeLocation:traits:",
            reinterpret_cast<void *>(HookTicketForReverseGeocodeAny));
        SwizzleInstanceMethod(calls, clsMkSvc, "ticketForReverseGeocodeLocation:preserveOriginalLocation:traits:",
            reinterpret_cast<void *>(HookTicketForReverseGeocodeAny));
    }

    if (void *clsShifter = calls.getClass("GEOLocationShifter")) {
        SwizzleClassMethod(calls, clsShifter, "isLocationShiftRequiredForCoordinate:",
                           reinterpret_cast<void *>(HookIsLocationShiftRequired));
        SwizzleInstanceMethod(calls, clsShifter,
                              "shiftCoordinate:accuracy:withCompletionHandler:mustGoToNetworkCallback:errorHandler:callbackQueue:",
                              reinterpret_cast<void *>(HookShiftCoordinate));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "GeoServices: swizzled GEOLocationShifter");
    }

    if (void *clsProxy = calls.getClass("_TtC13WeatherDaemon23WeatherDataServiceProxy")) {
        st.origPerformRequests = SwizzleInstanceMethod(
            calls, clsProxy, "performRequestsWith:completion:",
            reinterpret_cast<void *>(HookPerformWeatherRequests));
        st.origFetchAvail = SwizzleInstanceMethod(
            calls, clsProxy, "fetchAvailableDataSetsWith:completion:",
            reinterpret_cast<void *>(HookFetchWeatherAvail));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "WeatherDaemon: swizzled WeatherDataServiceProxy orig=%{public}p avail=%{public}p",
            st.origPerformRequests, st.origFetchAvail);
    }
    if (void *clsJwt = calls.getClass("WeatherDaemon.WDSJWTAuthenticatorServiceListener")) {
        st.origGenerateToken = SwizzleInstanceMethod(
            calls, clsJwt, "generateTokenWithUrl:completion:",
            reinterpret_cast<void *>(HookGenerateWeatherToken));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "WeatherDaemon: swizzled WDSJWTAuthenticatorServiceListener orig=%{public}p",
            st.origGenerateToken);
    } else if (void *clsJwt2 = calls.getClass("_TtC13WeatherDaemon35WDSJWTAuthenticatorServiceListener")) {
        st.origGenerateToken = SwizzleInstanceMethod(
            calls, clsJwt2, "generateTokenWithUrl:completion:",
            reinterpret_cast<void *>(HookGenerateWeatherToken));
        OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
            "WeatherDaemon: swizzled _TtC13WeatherDaemon35WDSJWTAuthenticatorServiceListener orig=%{public}p",
            st.origGenerateToken);
    }

    if (void *clsNWPath = calls.getClass("NWPath")) {
        SwizzleInstanceMethod(calls, clsNWPath, "status", reinterpret_cast<void *>(HookNWPathStatus));
        SwizzleInstanceMethod(calls, clsNWPath, "isExpensive", reinterpret_cast<void *>(HookReturnFalse));
        SwizzleInstanceMethod(calls, clsNWPath, "isConstrained", reinterpret_cast<void *>(HookReturnFalse));
        SwizzleInstanceMethod(calls, clsNWPath, "usesInterfaceType:", reinterpret_cast<void *>(HookNWPathUsesInterfaceType));
    }
    if (void *clsDefCity = calls.getClass("WCDefaultCityManager")) {
        st.origDefaultCities = SwizzleInstanceMethod(calls, clsDefCity, "defaultCities",
                                                     reinterpret_cast<void *>(HookWCDefaultCities));
    }

    // For Weather.app, configure Apple's built-in WeatherCore/WeatherDaemon TeaSettings
    // so it uses the embedded default AppConfiguration (skipping remote config fetch),
    // loads default cities from AppSupport.framework/CityInfo.db, and requests JSON
    // rather than Flatbuffers over NSURLSession.
    if (void *clsBundle = calls.getClass("NSBundle")) {
        void *mainBundle = calls.callObject(clsBundle, "mainBundle");
        void *bidObj = mainBundle ? calls.callObject(mainBundle, "bundleIdentifier") : nullptr;
        const std::string bid = GuestStringToUtf8(calls, bidObj);
        if (bid == "com.apple.weather" || bid == "com.apple.weather.widget") {
            void *clsUd = calls.getClass("NSUserDefaults");
            void *clsNum = calls.getClass("NSNumber");
            if (clsUd && clsNum) {
                auto seedDefaults = [&](void *ud) {
                    if (!ud) return;
                    void *impSet = calls.lookup(ud, "setObject:forKey:");
                    void *impBool = calls.lookup(clsNum, "numberWithBool:");
                    if (!impSet || !impBool) return;
                    using SetFn = void (*)(void *, void *, void *, void *);
                    using BoolFn = void *(*)(void *, void *, bool);
                    auto setB = [&](const char *key, bool val) {
                        SyncCurrentGuestX18();
                        void *num = reinterpret_cast<BoolFn>(impBool)(clsNum, calls.selector("numberWithBool:"), val);
                        void *k = Utf8ToGuestString(calls, key);
                        if (num && k) {
                            SyncCurrentGuestX18();
                            reinterpret_cast<SetFn>(impSet)(ud, calls.selector("setObject:forKey:"), num, k);
                        }
                    };
                    setB("weatherdaemon.requestFlatbuffers", false);
                    setB("weatherdaemon.requestStatisticsFlatbuffers", false);
                };
                // Inside WidgetKit .appex early hooks (activeProbe != nullptr),
                // NSUserDefaults setObject:forKey: can trap via CFPreferences.
                if (!CurrentSession().isWidgetExtension.load(std::memory_order_acquire)) {
                    seedDefaults(calls.callObject(clsUd, "standardUserDefaults"));
                    const char *suites[] = {"group.com.apple.weather", "com.apple.weather.internal"};
                    for (const char *suite : suites) {
                        if (void *allocUd = calls.callObject(clsUd, "alloc")) {
                            void *suiteName = Utf8ToGuestString(calls, suite);
                            if (suiteName) {
                                if (void *impInit = calls.lookup(allocUd, "initWithSuiteName:")) {
                                    SyncCurrentGuestX18();
                                    using InitSuiteFn = void *(*)(void *, void *, void *);
                                    void *grpUd = reinterpret_cast<InitSuiteFn>(impInit)(
                                        allocUd, calls.selector("initWithSuiteName:"), suiteName);
                                    if (grpUd) {
                                        seedDefaults(grpUd);
                                        calls.callObject(grpUd, "release");
                                    }
                                }
                            }
                        }
                    }
                }
                OH_LOG_Print(LOG_APP, LOG_INFO, 0x484d, "HarmoniosKits",
                    "Weather: seeded TeaSettings defaults in group.com.apple.weather + com.apple.weather.internal");
            }
        }
    }

    st.installed = true;
    return true;
}

} // namespace hm::probe::kits

extern "C" void hm_ios_simulator_set_host_location(
    double latitude,
    double longitude,
    double altitude,
    double accuracy,
    double speed,
    double course,
    int64_t timestampMs,
    const char *city,
    const char *state,
    const char *country,
    const char *countryCode,
    const char *subLocality,
    const char *street,
    const char *postalCode)
{
    if (!std::isfinite(latitude) || !std::isfinite(longitude)) return;
    std::lock_guard<std::mutex> lock(hm::probe::kits::gHostLocMutex);
    auto &loc = hm::probe::kits::gHostLoc;
    loc.hasFix = true;
    loc.latitude = latitude;
    loc.longitude = longitude;
    loc.altitude = std::isfinite(altitude) ? altitude : 0.0;
    loc.accuracy = (std::isfinite(accuracy) && accuracy > 0.0) ? accuracy : 15.0;
    loc.speed = std::isfinite(speed) ? speed : 0.0;
    loc.course = std::isfinite(course) ? course : -1.0;
    loc.timestampMs = timestampMs;
    if (city && city[0]) loc.city = city;
    if (state && state[0]) loc.state = state;
    if (country && country[0]) loc.country = country;
    if (countryCode && countryCode[0]) loc.countryCode = countryCode;
    if (subLocality) loc.subLocality = subLocality;
    if (street) loc.street = street;
    if (postalCode) loc.postalCode = postalCode;
    loc.seq += 1;
    hm::probe::kits::gHostLocSeq.store(loc.seq, std::memory_order_release);
}
#else
extern "C" void hm_ios_simulator_set_host_location(
    double, double, double, double, double, double, int64_t,
    const char *, const char *, const char *, const char *,
    const char *, const char *, const char *)
{
}
#endif
