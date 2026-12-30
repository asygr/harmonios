#pragma once
#include "cache_image.h"
#include "signed_guest_view.h"
#include "target_descriptor.h"
#include "execution_probe/session_state.h"
#include <memory>
// Owns a guest's mapped address space. The caller must finish/join execution
// before destruction. Original libraries outlive descriptors and mapped views.
struct HmGuestSessionOwner {
    std::vector<std::shared_ptr<void>> libraries;
    HmSignedGuestView cacheView,runtimeView,targetView;
    HmTargetDescriptor descriptor {};
    std::string executable,sysroot;
    bool foregroundPriority = false;
    bool cacheViewPrewarmed = false;
    std::atomic<bool> executionActive {false};
    HmCacheImage cache;
    hm::probe::GuestSessionState session;
    ~HmGuestSessionOwner();
    std::string Prepare(const HmTargetDescriptor *,const uint8_t *expected,size_t expectedSize);
private:
    std::string Pin(const void *anchor);
};
// Nonblocking diagnostic request. Samples are owned by the selected guest;
// no raw owner pointer is retained by the process-wide signal handler.
int hm_request_guest_root_sample(hm::probe::GuestSessionState &);
