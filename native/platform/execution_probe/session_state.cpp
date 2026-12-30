#include "session_state.h"
#include "../signed_guest_view.h"
#include "../execution/core/code_registry.h"
#include "../../graphics/ca_renderer_state.h"
#include "../../graphics/harmony_surface_state.h"
#include <unistd.h>
#if defined(__APPLE__)
#include <pthread.h>
#endif
namespace hm::probe {
namespace {
uint64_t CurrentHostTid()
{
#if defined(__APPLE__)
    uint64_t tid = 0;
    pthread_threadid_np(nullptr, &tid);
    return tid;
#else
    return static_cast<uint64_t>(gettid());
#endif
}
GuestSessionState legacySession;
thread_local GuestSessionState *selectedSession=nullptr;
thread_local pthread_mutex_t *heldGate=nullptr;
thread_local uint32_t darwinWaitReleaseDepth=0;
}
thread_local bool guestGateHeld=false;
GuestSessionState::GuestSessionState()
    : renderer(std::make_unique<hm::graphics::RendererSessionState>()),
      surface(std::make_unique<hm::graphics::GuestSurfaceState>()),
      interpRegistry(std::make_unique<hm::exec::InterpretedCodeRegistry>()),
      frameSchedule(hm_frame_schedule_create()), guestTouchQueue(hm_touch_queue_create()) {}
GuestSessionState::~GuestSessionState() {
    hm_touch_queue_destroy(guestTouchQueue);
    hm_frame_schedule_destroy(frameSchedule);
    pthread_mutex_destroy(&guestGate);
}
GuestSessionState &LegacySession() noexcept { return legacySession; }
GuestSessionState &CurrentSession() noexcept { return selectedSession ? *selectedSession : legacySession; }
GuestSessionScope::GuestSessionScope(GuestSessionState &session) noexcept : previous_(selectedSession) { selectedSession=&session; }
GuestSessionScope::~GuestSessionScope() { selectedSession=previous_; }
void SetSessionProcess(HmProcess *process) {
    auto &session=CurrentSession();
    std::lock_guard<std::mutex> lock(session.sceneEventMutex);
    session.g_activeProcess=process;
}
extern "C" void GuestWaitLeave() {
    if (guestGateHeld) {
        auto &sess = CurrentSession();
        sess.guestGateOwnerTid.store(0, std::memory_order_release);
        guestGateHeld=false;
        auto *gate=heldGate;heldGate=nullptr;
        pthread_mutex_unlock(gate);
        if (sess.timeSharedSlot >= 0) {
            hm_timeshare_slot_release(sess.timeSharedSlot);
        }
    }
}
extern "C" void GuestWaitEnter() {
    if (!guestGateHeld) {
        auto &sess = CurrentSession();
        if (sess.timeSharedSlot >= 0) {
            hm_timeshare_slot_acquire(sess.timeSharedSlot, &sess, sess.timeSharedPager);
        }
        auto *gate=&sess.guestGate;
        pthread_mutex_lock(gate);
        heldGate=gate;
        guestGateHeld=true;
        sess.guestGateOwnerTid.store(CurrentHostTid(), std::memory_order_release);
    }
}
extern "C" void DarwinWaitLeave() {
    if (guestGateHeld) {
        ++darwinWaitReleaseDepth;
        GuestWaitLeave();
    }
}
extern "C" void DarwinWaitEnter() {
    if (darwinWaitReleaseDepth > 0) {
        --darwinWaitReleaseDepth;
        GuestWaitEnter();
    }
}
} // namespace hm::probe
