pub mod backboard_hid;
pub mod bootstrap;
pub mod cfprefsd;
pub mod containermanager;
pub mod core_animation;
pub mod dnssd;
pub mod locationd;
pub mod logd;
pub mod mobilegestalt;
pub mod notification_center;
pub mod profile;
pub mod runningboard;
pub mod system_service;
pub mod timed;

pub use backboard_hid::BackBoardHidService;
pub use bootstrap::{BootstrapNamespace, ServiceName};
pub use cfprefsd::{CfprefsdService, NativeCfprefsdEngine};
pub use containermanager::ContainerManagerService;
pub use core_animation::CoreAnimationRenderService;
pub use dnssd::NativeDnssdEngine;
pub use logd::{LogdService, NativeLogdEngine};
pub use mobilegestalt::MobileGestaltService;
pub use notification_center::{
    NativeNotifydEngine, NotificationCenterService, NotifyDelivery, NotifydDispatchOutcome,
};
pub use runningboard::RunningBoardService;
pub use system_service::{SystemService, XpcMessage};
pub use timed::{NativeTimedEngine, TimedService};

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

/// Persistent Mach service endpoint fallback that keeps `NSXPCConnection` /
/// `libxpc` clients (such as `druid`'s `DRSystemConnection` to
/// `com.apple.DragUI.druid.system`) connected when no virtual process has
/// checked in that Mach service yet. Whenever a real virtual process checks in
/// the same name via `MachHub`, `MachHub::lookup_service` takes priority.
#[derive(Debug)]
struct KeepAliveMachService {
    service_name: &'static str,
    port: AtomicU32,
}

impl KeepAliveMachService {
    fn new(service_name: &'static str) -> Self {
        Self {
            service_name,
            port: AtomicU32::new(0),
        }
    }
}

impl SystemService for KeepAliveMachService {
    fn name(&self) -> &'static str {
        self.service_name
    }

    fn bootstrap_port(&self, process: &crate::darwin::Process) -> Option<u32> {
        let existing = self.port.load(Ordering::Acquire);
        if existing != 0 && process.ports.has_receive(existing) {
            return Some(existing);
        }
        let candidate = process.ports.construct(0x10).ok()?;
        match self
            .port
            .compare_exchange(0, candidate, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(candidate),
            Err(existing) => {
                process.ports.discard_unpublished(candidate);
                (existing != 0 && process.ports.has_receive(existing)).then_some(existing)
            }
        }
    }

    fn handle(&self, _request: &XpcMessage) -> Option<XpcMessage> {
        None
    }
}

pub fn default_bootstrap() -> BootstrapNamespace {
    let bs = BootstrapNamespace::new();
    bs.register_service(Arc::new(NotificationCenterService));
    bs.register_service(Arc::new(RunningBoardService));
    bs.register_service(Arc::new(CfprefsdService));
    bs.register_service(Arc::new(BackBoardHidService));
    bs.register_service(Arc::new(MobileGestaltService::default()));
    bs.register_service(Arc::new(KeepAliveMachService::new(
        "com.apple.DragUI.druid.system",
    )));
    let containermanager = Arc::new(ContainerManagerService::default());
    bs.register_service(containermanager.clone());
    bs.register_service_alias("com.apple.containermanagerd.system", containermanager);
    let core_animation = Arc::new(CoreAnimationRenderService::default());
    bs.register_service(core_animation.clone());
    bs.register_service_alias("com.apple.CARenderServer", core_animation);
    bs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_bootstrap_registers_standard_services() {
        let bs = default_bootstrap();
        assert!(bs.is_registered("com.apple.system.notification_center"));
        assert!(bs.is_registered("com.apple.runningboard"));
        assert!(bs.is_registered("com.apple.cfprefsd.daemon"));
        assert!(bs.is_registered("com.apple.coreanimation.render-server"));
        assert!(bs.is_registered("com.apple.CARenderServer"));
        assert!(!bs.is_registered("com.apple.unknown.service"));
    }
}
