#include "guest_session_owner.h"
#include "data_pager.h"
#include "guest_files.h"
#include "execution_probe.h"
#include "../graphics/harmony_surface_state.h"
#include "target_image.h"
#include "objc_aot.h"
#include "harmonios.h"
#include <dlfcn.h>
#include <elf.h>
#include <mutex>
#include <sstream>
#include <signal.h>
#include <ucontext.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <unistd.h>
#include <cstring>
#include <cerrno>
namespace hm::probe {void ProbeSignal(int,siginfo_t *,void *);}
namespace {
std::atomic<HmGuestSessionOwner *> diagnosticOwner {nullptr};
int sampleSignal=0;
void SampleRoot(int,siginfo_t *,void *raw) {
#if defined(__aarch64__)
    if(!raw)return;
    auto &session=hm::probe::CurrentSession();
    if(session.rootTid.load(std::memory_order_relaxed)!=static_cast<uint64_t>(gettid()))return;
    const int savedErrno=errno;
    auto *context=static_cast<ucontext_t *>(raw);
    const auto &r=context->uc_mcontext;
    session.sampleSequence.fetch_add(1,std::memory_order_acq_rel);
    session.samplePc.store(r.pc,std::memory_order_relaxed);session.sampleLr.store(r.regs[30],std::memory_order_relaxed);
    session.sampleSp.store(r.sp,std::memory_order_relaxed);session.sampleFp.store(r.regs[29],std::memory_order_relaxed);
    uint64_t mask=0;std::memcpy(&mask,&context->uc_sigmask,sizeof(mask));session.sampleMask.store(mask,std::memory_order_relaxed);
    // Read the bounded native/guest FP chain through the kernel. Guest memory
    // helpers may take locks held by the interrupted thread.
    uint64_t fp=r.regs[29]&0x0000ffffffffffffULL;
    unsigned count=0;
    for(;count<std::size(session.sampleFrames);++count) {
        if((fp&15)||fp<r.sp||fp-r.sp>(1ULL<<20))break;
        uint64_t record[2] {};
        iovec local {record,sizeof(record)},remote {reinterpret_cast<void *>(fp),sizeof(record)};
        if(syscall(SYS_process_vm_readv,getpid(),&local,1,&remote,1,0)!=sizeof(record))break;
        session.sampleFrames[count].store(record[1]&0x0000ffffffffffffULL,std::memory_order_relaxed);
        const uint64_t next=record[0]&0x0000ffffffffffffULL;
        if(next<=fp){++count;break;}
        fp=next;
    }
    session.sampleFrameCount.store(count,std::memory_order_relaxed);
    session.sampleCount.fetch_add(1,std::memory_order_release);
    session.sampleSequence.fetch_add(1,std::memory_order_release);
    errno=savedErrno;
#endif
}
void InstallSamplingSignal() {
    static std::once_flag once;
    std::call_once(once,[] {
    Dl_info info {};
    if(!dladdr(reinterpret_cast<void *>(SampleRoot),&info)||!info.dli_fname||
        !dlopen(info.dli_fname,RTLD_NOW|RTLD_NOLOAD))return;
    for(int number=SIGRTMAX-2;number>SIGRTMIN+8;--number) {
        struct sigaction old {};if(sigaction(number,nullptr,&old)||old.sa_handler!=SIG_DFL)continue;
        struct sigaction action {};action.sa_sigaction=SampleRoot;action.sa_flags=SA_SIGINFO|SA_RESTART;sigemptyset(&action.sa_mask);
        if(!sigaction(number,&action,nullptr)){sampleSignal=number;return;}
    }
    });
}
}
int hm_request_guest_root_sample(hm::probe::GuestSessionState &session) {
    InstallSamplingSignal();
    if(!sampleSignal)return ENOTSUP;
    struct sigaction action {};
    if(sigaction(sampleSignal,nullptr,&action))return errno;
    if(!(action.sa_flags&SA_SIGINFO)||action.sa_sigaction!=SampleRoot)return EBUSY;
    const auto tid=session.rootTid.load();if(!tid)return ESRCH;
    return syscall(SYS_tgkill,getpid(),tid,sampleSignal)==0?0:errno;
}
extern "C" uint64_t hm_pac_strip_instruction(uint64_t);

#include "hm_log.h"
#if defined(__ANDROID__)
#include "android_wx_loader.h"
#endif
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(HM_HAS_AOT_TARGET)
#include "ios_boot_loader.h"
#endif
HmGuestSessionOwner::~HmGuestSessionOwner() {
    if (session.timeSharedSlot >= 0) {
        hm_timeshare_slot_detach(session.timeSharedSlot, &session, session.timeSharedPager);
        session.timeSharedSlot = -1;
        session.timeSharedPager = nullptr;
    }
}

std::string HmGuestSessionOwner::Pin(const void *anchor) {
    Dl_info info {};
    if(!anchor||!dladdr(anchor,&info)||!info.dli_fname)return "guest-library-origin";
    void *handle=dlopen(info.dli_fname,RTLD_NOW|RTLD_NOLOAD);
    if(!handle)return "guest-library-pin";
    libraries.emplace_back(handle,[](void *p){dlclose(p);});return {};
}
std::string HmGuestSessionOwner::Prepare(const HmTargetDescriptor *target,const uint8_t *expected,size_t expectedSize) {
#if defined(__aarch64__) && defined(HM_HAS_IOS_CACHE) && (defined(HM_HAS_BOOT_DYLD) || defined(HM_HAS_DYNAMIC_IOS_BOOT)) && defined(HM_HAS_AOT_TARGET)
    if(!hm_target_descriptor_valid(target)||!expected||!expectedSize||expectedSize>(512ULL<<20))return "private-target-input";
    bool wxTargetLoaded = false;
    bool wxCacheLoaded = false;
    const uint8_t *cacheAnchor = nullptr;
#if defined(__ANDROID__)
    wxTargetLoaded = hm_android_lookup_wx_target(target->image, targetView);
    HmAndroidIosCacheSymbols cacheSyms {};
    std::string cacheErr;
    if (!hm_android_resolve_ios_cache(cacheSyms, cacheErr)) {
        return "private-cache-" + (cacheErr.empty() ? std::string("missing") : cacheErr);
    }
    cacheAnchor = cacheSyms.base;
    if (cacheSyms.isWxLazy) {
        wxCacheLoaded = hm_android_populate_wx_cache_view(cacheView);
    }
#else
    HmResolvedIosCache cacheSyms {};
    std::string cacheErr;
    if (!hm_resolve_ios_cache(cacheSyms, cacheErr)) {
        return "private-cache-" + (cacheErr.empty() ? std::string("missing") : cacheErr);
    }
    cacheAnchor = cacheSyms.base;
#endif
    std::string bootErr;
    const HmResolvedIosBoot *boot = hm_resolve_ios_boot(bootErr);
    if (!boot) {
        return "private-bootstrap-" + (bootErr.empty() ? std::string("missing") : bootErr);
    }
    for(auto *anchor:{cacheAnchor,boot->dyldImage,target->image}) {
        if (wxTargetLoaded && anchor == target->image) continue;
        if (wxCacheLoaded && anchor == cacheAnchor) continue;
        auto error=Pin(anchor);if(!error.empty())return error;
    }
    std::string error;
    if (!wxCacheLoaded) {
        if (cacheView.entry != nullptr && cacheView.originalEntry == cacheAnchor) {
            if (!cacheViewPrewarmed) {
                error = hm_reset_signed_guest_view_writable_segments(cacheAnchor, cacheView, 0);
                if (!error.empty()) {
                    // Fallback to full map if incremental reset fails for any reason.
                    cacheView.Clear();
                    error = hm_map_signed_guest_view(cacheAnchor, cacheView, 0, {8ULL << 30, 1024, true, foregroundPriority});
#if !defined(__ANDROID__)
                    if (error.empty()) {
                        error = hm_attach_ios_cache_ext_segments(cacheView, cacheSyms);
                    }
#endif
                }
            }
        } else {
            error = hm_map_signed_guest_view(cacheAnchor, cacheView, 0, {8ULL << 30, 1024, true, foregroundPriority});
#if !defined(__ANDROID__)
            if (error.empty()) {
                error = hm_attach_ios_cache_ext_segments(cacheView, cacheSyms);
            }
#endif
        }
        if(!error.empty())return "private-cache-"+error;
        // Detect whether ControlCenter/Bundles (e.g. AirPlayMirroringModule at
        // cache+0xc303cd54) are compiled into the loaded ioscache.
        constexpr uint64_t kCcProbeOff = 0xc303cd54ULL;
        bool ccExec = false;
        for (const auto &seg : cacheView.lazyExecSegments) {
            if (kCcProbeOff >= seg.offset && kCcProbeOff < seg.offset + seg.size) {
                ccExec = true;
                break;
            }
        }
        if (!ccExec && cacheView.entry) {
            ccExec = cacheView.Contains(reinterpret_cast<uintptr_t>(cacheView.entry) + kCcProbeOff, 4, PF_X);
        }
        hm_guest_files_set_cc_bundles_exec(ccExec);
    }
    error=hm_map_signed_guest_view(boot->dyldImage,runtimeView,0,{256ULL<<20,1024});
    if(!error.empty())return "private-runtime-"+error;
    if (!wxTargetLoaded) {
        error=hm_map_signed_guest_view(target->image,targetView,0,{3072ULL<<20,1024});
        if(!error.empty())return "private-target-"+error;
    }
    descriptor={};
    std::memcpy(&descriptor,target,std::min<size_t>(target->structSize,sizeof(descriptor)));
    descriptor.image=static_cast<uint8_t *>(targetView.entry);
    const auto *segments=static_cast<const HmTargetSegment *>(target->segments);
    for(size_t i=0;i<target->segmentCount;++i) {
        auto &s=segments[i];auto at=reinterpret_cast<uintptr_t>(descriptor.image)+s.offset;
        uint32_t flags=(s.protection&1?PF_R:0)|(s.protection&2?PF_W:0)|(s.protection&4?PF_X:0);
        if(!targetView.Contains(at,s.size,flags))return "private-target-envelope";
    }
    if(hm_reset_app_data(expected,expectedSize,const_cast<uint8_t *>(descriptor.image),descriptor.span))return "private-target-data-reset";
    uint64_t entry=0;
    const int32_t valRc = hm_validate_aot_image(expected,expectedSize,descriptor.image,descriptor.span,&entry);
    if(valRc || entry!=descriptor.entryOffset) {
        std::ostringstream os;
        os << "private-target-byte-validation(rc=" << valRc
           << ",entry=0x" << std::hex << entry
           << ",desc=0x" << descriptor.entryOffset
           << ",span=0x" << descriptor.span
           << ",exp=0x" << expectedSize << ")";
        return os.str();
    }
    auto *bootstrap=static_cast<uint8_t *>(runtimeView.entry);
    for(const auto &s:boot->dyldSegments) {
        uint32_t flags=(s.protection&1?PF_R:0)|(s.protection&2?PF_W:0)|(s.protection&4?PF_X:0);
        if(!runtimeView.Contains(reinterpret_cast<uintptr_t>(bootstrap)+s.offset,s.size,flags))return "private-bootstrap-envelope";
    }
    HmObjcAotMapping objc;
    if (descriptor.structSize >= sizeof(HmTargetDescriptor) && descriptor.embeddedDylibs && descriptor.embeddedDylibCount) {
        const auto *dylibs = static_cast<const HmEmbeddedDylibDescriptor *>(descriptor.embeddedDylibs);
        for (size_t i = 0; i < descriptor.embeddedDylibCount; ++i) {
            const auto &d = dylibs[i];
            if (!d.image || !d.span || !d.relativePath) continue;
            auto *aliased = targetView.Alias(d.image);
            if (!aliased) return "private-embedded-dylib-anchor";
            HmEmbeddedDylibView ev;
            ev.relativePath = d.relativePath;
            ev.image = aliased;
            ev.span = d.span;
            ev.fileSize = d.fileSize;
            ev.sliceOffset = d.sliceOffset;
            ev.signatureOffset = d.signatureOffset;
            ev.signatureSize = d.signatureSize;
            ev.codeEnd = d.codeEnd;
            if (d.segments && d.segmentCount) {
                ev.segments.assign(d.segments, d.segments + d.segmentCount);
                for (const auto &s : ev.segments) {
                    const uint32_t flags = (s.protection & 1 ? PF_R : 0) | (s.protection & 2 ? PF_W : 0) | (s.protection & 4 ? PF_X : 0);
                    if (!targetView.Contains(reinterpret_cast<uintptr_t>(aliased) + s.vmOffset, s.vmSize, flags)) {
                        return "private-embedded-dylib-envelope";
                    }
                }
            }
            objc.embedded.push_back(std::move(ev));
        }
    }
#if defined(HM_HAS_OBJC_AOT) || defined(HM_HAS_DYNAMIC_IOS_BOOT)
    objc.image=runtimeView.Alias(boot->objcImage);
    if(!objc.image)return "private-objc-anchor";
    for(size_t page=0;page<boot->objcSpan;page+=0x4000)
        if(!runtimeView.Contains(reinterpret_cast<uintptr_t>(objc.image)+page,0x4000,PF_R))return "private-objc-image-envelope";
    for(auto *original:boot->objcPools) {
        auto *pool=runtimeView.Alias(original);
        if(!pool || !runtimeView.Contains(reinterpret_cast<uintptr_t>(pool),0x4000,PF_R|PF_W) ||
            !runtimeView.Contains(reinterpret_cast<uintptr_t>(pool)+0x4000,static_cast<size_t>(boot->objcTextSize),PF_R|PF_X))return "private-objc-pool-envelope";
        objc.pools.push_back(pool);
    }
#endif
    if (cacheView.timeSharedSlot >= 0) {
        session.timeSharedSlot = cacheView.timeSharedSlot;
        hm_timeshare_slot_acquire(cacheView.timeSharedSlot, &session, nullptr);
        if (session.timeSharedPager) {
            hm_timeshare_slot_bind_pager(cacheView.timeSharedSlot, &session, nullptr);
            session.timeSharedPager->WipeSlot();
            session.timeSharedPager = nullptr;
        }
    }
    const bool isTimeShared = cacheView.timeSharedSlot >= 0;
    cache=hm_prepare_cache_view(static_cast<uint8_t *>(cacheView.entry),bootstrap,&descriptor,&objc,
        cacheView.lazyExecSegments.data(),cacheView.lazyExecSegments.size(), isTimeShared);
    if (isTimeShared) {
        cache.timeSharedWritables.reserve(cacheView.timeSharedWritableSegments.size());
        for (const auto &ws : cacheView.timeSharedWritableSegments) {
            cache.timeSharedWritables.push_back({ws.offset, ws.size, ws.fileOffset, ws.filesz, ws.prot, ws.fd});
        }
        hm_timeshare_slot_release(cacheView.timeSharedSlot);
    }
    if(!cache.error.empty())return cache.error;
    auto &host=hm::probe::LegacySession();
    session.g_safeTop=host.g_safeTop.load();session.g_safeLeft=host.g_safeLeft.load();
    session.g_safeBottom=host.g_safeBottom.load();session.g_safeRight=host.g_safeRight.load();
    session.hostSurfacePixelRatio=host.hostSurfacePixelRatio.load();
    session.interfaceStyle.store(host.interfaceStyle.load(std::memory_order_acquire), std::memory_order_relaxed);
    {
        std::lock_guard<std::mutex> lock(host.surface->mutex);
        session.surface->window=host.surface->window;
        session.surface->width=host.surface->width;session.surface->height=host.surface->height;
        session.surface->visible=host.surface->visible;
    }
    OH_LOG_Print(LOG_APP,LOG_INFO,0x484d,"Harmonios",
        "Private guest prepared graphicsAbi=elf-raw-v1 cache=%{public}p originalCache=%{public}p bootstrap=%{public}p originalBootstrap=%{public}p target=%{public}p originalTarget=%{public}p",
        cache.base,cacheAnchor,cache.bootstrapBase,boot->dyldImage,cache.targetBase,target->image);
    return {};
#else
    return "private-guest-not-packaged";
#endif
}
HmProbeResult hm_start_private_dyld(const HmTargetDescriptor *target,const uint8_t *expected,size_t size,
    const std::string &executable,const std::string &sysroot) {
    // First full private UIKit experiment. Keep its address space resident until
    // process exit because its diagnostic sampler holds a raw owner pointer.
    // Managed Apps use guest_registry.cpp instead of this legacy experiment.
    static std::mutex mutex;std::lock_guard<std::mutex> lock(mutex);
    static std::shared_ptr<HmGuestSessionOwner> retained;
    HmProbeResult result;result.mode="apple-dyld-private-session";
    if(retained){result.status="private-session-already-created";return result;}
    auto owner=std::make_shared<HmGuestSessionOwner>();
    result.status=owner->Prepare(target,expected,size);
    if(!result.status.empty()) {
        OH_LOG_Print(LOG_APP,LOG_ERROR,0x484d,"Harmonios","Private guest preparation failed: %{public}s",result.status.c_str());return result;
    }
    owner->executable=executable;owner->sysroot=sysroot;retained=owner;
    owner->session.rootTid.store(gettid());InstallSamplingSignal();
    diagnosticOwner.store(owner.get(),std::memory_order_release);
    owner->executionActive.store(true);
    result=hm_start_prepared_dyld(owner->cache,owner->descriptor.image,owner->executable,owner->sysroot,owner->session);
    owner->executionActive.store(false);
    result.mode="apple-dyld-private-session";return result;
}

std::string hm_private_guest_diagnostic_state() {
    auto *owner=diagnosticOwner.load(std::memory_order_acquire);
    if(!owner)return "{\"prepared\":false}";
    auto &session=owner->session;std::ostringstream out;
    if(sampleSignal && owner->executionActive.load())syscall(SYS_tgkill,getpid(),session.rootTid.load(),sampleSignal);
    struct sigaction action {};sigaction(SIGSEGV,nullptr,&action);
    Dl_info handlerInfo {};dladdr(reinterpret_cast<void *>(action.sa_sigaction),&handlerInfo);
    const bool ours=action.sa_sigaction==hm::probe::ProbeSignal;
    const auto sampledPc=session.samplePc.load();Dl_info sampleInfo {};dladdr(reinterpret_cast<void *>(sampledPc),&sampleInfo);
    out<<"{\"prepared\":true,\"running\":"<<(owner->executionActive.load()?"true":"false")<<",\"segvHandlerOurs\":"<<(ours?"true":"false")
       <<",\"segvHandlerModule\":\""<<(handlerInfo.dli_fname?handlerInfo.dli_fname:"")<<"\""
       <<",\"legacySignals\":"<<hm::probe::LegacySession().signalCount.load()
       <<",\"lastFaultLoaded\":"<<session.lastFaultLoaded.load()
       <<",\"pagerError\":\""<<session.lastPagerError.load()<<"\",\"signals\":"<<session.signalCount.load()
       <<",\"number\":"<<session.lastSignalNumber.load()<<",\"pc\":\"0x"<<std::hex<<session.lastSignalPc.load()
       <<"\",\"lr\":\"0x"<<session.lastSignalLr.load()<<"\",\"address\":\"0x"<<session.lastSignalAddress.load()
       <<"\",\"cache\":\"0x"<<reinterpret_cast<uintptr_t>(owner->cache.base)
       <<"\",\"nativeRuntime\":\"0x"<<reinterpret_cast<uintptr_t>(owner->runtimeView.originalBase)<<"\""
       <<",\"samples\":"<<std::dec<<session.sampleCount.load(std::memory_order_acquire)
       <<",\"sampleModule\":\""<<(sampleInfo.dli_fname?sampleInfo.dli_fname:"")<<"\",\"sampleOffset\":\"0x"<<std::hex<<(sampleInfo.dli_fbase?sampledPc-reinterpret_cast<uintptr_t>(sampleInfo.dli_fbase):0)<<"\""
       <<",\"samplePc\":\"0x"<<std::hex<<session.samplePc.load()<<"\",\"sampleLr\":\"0x"<<session.sampleLr.load()
       <<"\",\"sampleSp\":\"0x"<<session.sampleSp.load()<<"\",\"sampleFp\":\"0x"<<session.sampleFp.load()
       <<"\",\"sampleMask\":\"0x"<<session.sampleMask.load()<<"\",\"stack\":[";
    uint64_t fp=session.sampleFp.load();bool first=true;
    for(size_t i=0;i<8 && fp && !(fp&7);++i) {
        uint64_t words[2] {};iovec local{words,sizeof(words)},remote{reinterpret_cast<void *>(fp),sizeof(words)};
        if(syscall(SYS_process_vm_readv,getpid(),&local,1,&remote,1,0)!=sizeof(words))break;
        const auto pc=hm_pac_strip_instruction(words[1]);Dl_info symbol {};dladdr(reinterpret_cast<void *>(pc),&symbol);
        if(!first)out<<',';first=false;
        out<<"{\"pc\":\"0x"<<pc<<"\",\"module\":\""<<(symbol.dli_fname?symbol.dli_fname:"")
           <<"\",\"offset\":\"0x"<<(symbol.dli_fbase?pc-reinterpret_cast<uintptr_t>(symbol.dli_fbase):0)<<"\"}";
        if(words[0]<=fp || words[0]-fp>(1ULL<<20))break;fp=words[0];
    }
    out<<"]}";return out.str();
}
