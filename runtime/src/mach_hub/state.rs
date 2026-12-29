//! Core `MachHub` state, port registry structures, lock tracking, and constructors.

use super::memory_entry::{FileportEntry, MemoryEntry};
use super::{GlobalPortId, SharedSemaphore};
use crate::fast_hash::FxHashMap;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
pub(super) struct PortBinding {
    pub(super) global_id: GlobalPortId,
    pub(super) is_send_once: bool,
}

pub(super) struct PortObject {
    pub(super) owner_pid: u32,
    pub(super) owner_port: u32,
    pub(super) send_holders: Vec<(u32, u32)>,
    /// Global port ID armed via `mach_port_request_notification(..., MACH_NOTIFY_PORT_DESTROYED = 69)`.
    /// When the receive right would be destroyed (by task exit or `mach_port_destruct` /
    /// `mach_port_destroy` / `mach_port_mod_refs`), the receive right is transferred back to
    /// the notifier in a 40-byte complex `MACH_NOTIFY_PORT_DESTROYED` (69) Mach message instead
    /// of killing the port and invalidating client send rights (XNU `ipc_port_destroy`).
    pub(super) port_destroyed_notify: Option<GlobalPortId>,
}

/// Callback invoked when a virtual process looks up an on-demand Mach service
/// that has not yet checked in. Returns `true` if a daemon spawn was initiated.
pub type OnDemandSpawner = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Callback invoked by Darwin `posix_spawn` to launch a registered virtual
/// executable / `.appex` extension on a new thread inside this host PID.
/// Returns the virtual PID (`> 0`) or `0` if not registered.
pub type OnDemandExecSpawner = Arc<dyn Fn(&str) -> u64 + Send + Sync>;

pub(super) const ROLE_SYSTEM_STATUS: u8 = 1 << 0;
pub(super) const ROLE_SPRINGBOARD: u8 = 1 << 1;
pub(super) const ROLE_POSTERBOARD: u8 = 1 << 2;
pub(super) const ROLE_SECURITYD: u8 = 1 << 3;
pub(super) const ROLE_MOBILEACTIVATIOND: u8 = 1 << 4;
pub(super) const ROLE_CHECKED: u8 = 1 << 7;

/// Enables or disables legacy Tier-1 override (`logd`, `notifyd`, `cfprefsd`,
/// `containermanagerd`). Prefer per-service toggles in `services::profile`.
pub fn set_native_tier1_interception(enabled: bool) {
    crate::services::profile::set_legacy_tier1_override(enabled);
}

static PROMOTED_FG_SERVICES: OnceLock<Mutex<HashMap<String, std::time::Instant>>> =
    OnceLock::new();

pub(super) fn record_promoted_fg_service(name: &str) {
    if name.is_empty() || name.len() > 160 {
        return;
    }
    let map = PROMOTED_FG_SERVICES.get_or_init(|| Mutex::new(HashMap::new()));
    let now = std::time::Instant::now();
    let expiry = now + std::time::Duration::from_secs(120);
    let Ok(mut guard) = map.try_lock() else {
        return;
    };
    if guard.len() >= 128 {
        guard.retain(|_, exp| *exp > now);
    }
    guard.insert(name.to_string(), expiry);
}

fn is_generic_service_token(tok: &str) -> bool {
    matches!(
        tok,
        "com"
            | "apple"
            | "xpc"
            | "daemon"
            | "agent"
            | "service"
            | "server"
            | "system"
            | "private"
            | "mobile"
            | "internal"
            | "core"
            | "user"
            | "ios"
            | "ui"
            | "app"
            | "kit"
            | "helper"
            | "proxy"
    )
}

pub(super) fn is_promoted_service_exe(exe_str: &str) -> bool {
    let Some(map) = PROMOTED_FG_SERVICES.get() else {
        return false;
    };
    let exe_base = exe_str.rsplit('/').next().unwrap_or("");
    if exe_base.len() < 3 {
        return false;
    }
    let now = std::time::Instant::now();
    let Ok(guard) = map.try_lock() else {
        return false;
    };
    guard.iter().any(|(svc, exp)| {
        *exp > now
            && svc.split('.').any(|tok| {
                tok.len() >= 3
                    && !is_generic_service_token(tok)
                    && (exe_base.eq_ignore_ascii_case(tok)
                        || tok.eq_ignore_ascii_case(exe_base)
                        || exe_base
                            .to_ascii_lowercase()
                            .starts_with(&tok.to_ascii_lowercase()))
            })
    })
}

/// Returns true if `arg1` (launchd job label) or `exe` (guest executable path)
/// matches a MachService recently looked up by a foreground interactive process
/// (`SpringBoard`, `backboardd`, `InputUI`, `Spotlight`, `PosterBoard`, `.app/`).
///
/// # Safety
/// `arg1` and `exe` must be null or valid NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_is_service_promoted(
    arg1: *const std::ffi::c_char,
    exe: *const std::ffi::c_char,
) -> bool {
    let Some(map) = PROMOTED_FG_SERVICES.get() else {
        return false;
    };
    let arg1_str = if !arg1.is_null() {
        unsafe { std::ffi::CStr::from_ptr(arg1) }.to_str().unwrap_or("")
    } else {
        ""
    };
    let exe_str = if !exe.is_null() {
        unsafe { std::ffi::CStr::from_ptr(exe) }.to_str().unwrap_or("")
    } else {
        ""
    };
    if arg1_str.is_empty() && exe_str.is_empty() {
        return false;
    }
    let exe_base = exe_str.rsplit('/').next().unwrap_or("");
    let now = std::time::Instant::now();
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, exp| *exp > now);
    for svc in guard.keys() {
        if !arg1_str.is_empty() {
            if svc == arg1_str || svc.starts_with(arg1_str) || arg1_str.starts_with(svc.as_str()) {
                return true;
            }
            // Match `svc = "com.apple.xpc.<daemon>"` against xpcproxy's
            // `arg1 = "com.apple.<daemon>"` via shared non-generic label tokens.
            if arg1_str.split('.').any(|arg_tok| {
                arg_tok.len() >= 4
                    && !is_generic_service_token(arg_tok)
                    && svc.split('.').any(|svc_tok| svc_tok.eq_ignore_ascii_case(arg_tok))
            }) {
                return true;
            }
        }
        if exe_base.len() >= 3 {
            for tok in svc.split('.') {
                if tok.len() >= 3
                    && !is_generic_service_token(tok)
                    && tok.eq_ignore_ascii_case(exe_base)
                {
                    return true;
                }
            }
        }
    }
    false
}

/// `launchd` XPC dictionary `"routine"` IDs that claim/check in a service
/// rather than looking one up as a client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub(super) enum LaunchdXpcRoutine {
    BootstrapCheckIn = 206,
    DomainCheckIn = 805,
}

impl LaunchdXpcRoutine {
    const fn from_raw(raw: u64) -> Option<Self> {
        match raw {
            206 => Some(Self::BootstrapCheckIn),
            805 => Some(Self::DomainCheckIn),
            _ => None,
        }
    }

    const fn is_check_in(self) -> bool {
        matches!(self, Self::BootstrapCheckIn | Self::DomainCheckIn)
    }
}

pub(super) fn is_launchd_check_in_routine(routine: Option<u64>) -> bool {
    routine
        .and_then(LaunchdXpcRoutine::from_raw)
        .is_some_and(LaunchdXpcRoutine::is_check_in)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NativeServiceKind {
    Parked,
    FigXpc,
    Logd,
    Notifyd,
    Cfprefsd,
    Timed,
    Containermanagerd,
    Dnssd,
}

#[derive(Default)]
pub(super) struct HubState {
    /// Registered live virtual processes (`pid -> *const Process`).
    /// Every access to a peer `*const Process` occurs while holding `inner`
    /// so `unregister_process` in `Process::drop` is fully synchronized.
    pub(super) processes: FxHashMap<u32, usize>,
    /// Global Mach port objects indexed by `GlobalPortId`.
    pub(super) ports: FxHashMap<GlobalPortId, PortObject>,
    /// Per-process port-name bindings `(pid, local_port_name) -> PortBinding`.
    pub(super) bindings: FxHashMap<(u32, u32), PortBinding>,
    /// Shared `launchd` bootstrap service table `service_name -> GlobalPortId`.
    pub(super) services: HashMap<String, GlobalPortId>,
    /// Virtual kernel-parked services for optional daemons whose binary is
    /// absent on disk (e.g. `com.apple.sleepd.sleepserver`).
    pub(super) parked_services: HashMap<String, GlobalPortId>,
    /// Global port IDs backed by the kernel parked stub or a native in-process
    /// service replacement rather than a live virtual daemon.
    pub(super) parked_ports: HashSet<GlobalPortId>,
    /// Native in-process service handler kind associated with each parked/native port.
    pub(super) native_port_kinds: FxHashMap<GlobalPortId, NativeServiceKind>,
    /// Client-side event receive port (descriptor 1 of XPC `w00t` handshake) for
    /// parked connection ports, used to deliver `MACH_NOTIFY_NO_SENDERS` (70) when
    /// an async `NSXPCConnection` RPC (`reply_port == 0`) arrives so callers receive
    /// `XPC_ERROR_CONNECTION_INTERRUPTED` instead of hanging forever.
    pub(super) parked_client_event_ports: FxHashMap<GlobalPortId, u32>,
    /// Multi-process proxy ports resolved through `hub.sock`, mapping local
    /// `GlobalPortId` -> `(remote_pid, service_name)`.
    pub(super) remote_services: FxHashMap<GlobalPortId, (u32, String)>,
    /// Cross-process `MACH_NOTIFY_PORT_DESTROYED` rescue targets for ports
    /// received via `MOVE_RECEIVE` over `hub.sock`:
    /// `(owner_pid, owner_port) -> (notifier_pid, notify_port_hex, orig_port)`.
    pub(super) remote_pd_notify: FxHashMap<(u32, u32), (u32, String, u32)>,
    /// Optional on-demand daemon spawner hook (registered by native host).
    pub(super) spawner: Option<OnDemandSpawner>,
    /// Optional executable spawner hook for Darwin `posix_spawn`.
    pub(super) exec_spawner: Option<OnDemandExecSpawner>,
    /// Services currently being activated so concurrent lookups coalesce.
    pub(super) activating: HashMap<String, Instant>,
    /// Services whose on-demand daemon crashed or timed out recently; lookups
    /// return `None` immediately during cooldown instead of stalling the
    /// caller's main thread for 3.5 seconds per retry.
    pub(super) failed_services: HashMap<String, Instant>,
    /// Shared VM memory entries (`mach_make_memory_entry_64`) keyed by `GlobalPortId`
    /// so `CA::Render::Shmem` and `xpc_shmem_t` share live physical pages across VPM.
    pub(super) memory_entries: HashMap<GlobalPortId, MemoryEntry>,
    /// Client `firehose_buffer_t` shared-memory mappings `(src_addr, size)`
    /// registered via `logd` `0x2d50` so `NativeLogdEngine` can reclaim ring
    /// slots on `0x2d51`/`0x2d52` instead of stalling callers in
    /// `firehose_buffer_ring_wait`.
    pub(super) firehose_buffers: FxHashMap<GlobalPortId, (u64, u64)>,
    /// Kernel-owned Darwin fileports (`fileport_makeport` / `fileport_makefd`)
    /// keyed by `GlobalPortId` so `NSFileHandle` / `xpc_fd_t` transfers cleanly
    /// across virtual processes via `MACH_MSG_PORT_DESCRIPTOR`.
    pub(super) fileports: HashMap<GlobalPortId, FileportEntry>,
    /// Cross-process `IOSurface` Mach ports (`IOSurfaceCreateMachPort` /
    /// `IOSurfaceLookupFromMachPort`) keyed by `GlobalPortId -> surface_id`.
    pub(super) iosurface_ports: FxHashMap<GlobalPortId, u32>,
    /// Cross-process Mach semaphores (`semaphore_create`) keyed by `GlobalPortId`
    /// so WebKit's `IPC::StreamClientConnection` / `IPC::StreamServerConnection`
    /// (`WebContent` <-> `GPU`) can signal and wait across virtual processes.
    pub(super) semaphores: HashMap<GlobalPortId, Arc<SharedSemaphore>>,
    /// Remote task ports (`task_for_pid` / `task_name_for_pid` / `pid_for_task`)
    /// keyed by `target_pid -> GlobalPortId` and `GlobalPortId -> target_pid`.
    pub(super) task_ports_by_pid: FxHashMap<u32, GlobalPortId>,
    pub(super) task_pids_by_port: FxHashMap<GlobalPortId, u32>,
    /// Host special ports (`host_set_special_port` / `host_get_special_port`).
    pub(super) host_special_ports: FxHashMap<u32, GlobalPortId>,
    /// Diagnostic service names inferred from `launchd` `bootstrap_look_up` requests/replies.
    pub(super) pending_lookups: HashMap<GlobalPortId, String>,
    pub(super) port_lookup_names: HashMap<GlobalPortId, String>,
    /// Diagnostic last routed send summary keyed by `(sender_pid, reply_port)`.
    pub(super) last_reply_context: FxHashMap<(u32, u32), ReplyContext>,
    /// Bounded 2s hot-pair sampler for diagnosing simulator daemon loops.
    pub(super) hot_pair_window_start: Option<std::time::Instant>,
    pub(super) hot_pair_counts: FxHashMap<(u32, u32), u32>,
    pub(super) hot_pair_logged: u8,
    /// Cached per-PID process role bitmask so hot-path Mach sends avoid
    /// repeated `vpm_proc::executable_of` lock + `String` allocations.
    pub(super) process_roles: FxHashMap<u32, u8>,
    /// Generic sliding-window rate tracker for repeated `launchd` lookups of
    /// unregistered/pruned services: `(sender_pid, fnv1a(service_name)) -> (window_start, count)`.
    pub(super) absent_lookup_rates: FxHashMap<(u32, u64), (std::time::Instant, u32)>,
    pub(super) system_status_pid: u32,
    pub(super) springboard_pid: u32,
    pub(super) posterboard_pid: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ReplyContext {
    pub(super) dest_pid: u32,
    pub(super) dest_local_port: u32,
    pub(super) dest_global_id: GlobalPortId,
    pub(super) msg_id: u32,
}


pub(super) static HUB_LOCK_HOLDER_LINE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
pub(super) static HUB_LOCK_STAGE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);
pub(super) static HUB_LOCK_HOLDER_TID: AtomicU64 = AtomicU64::new(0);
pub(super) static HUB_LOCK_HELD_SINCE_MS: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(super) fn set_hub_lock_stage(stage: u32) {
    HUB_LOCK_STAGE.store(stage, Ordering::Relaxed);
}

#[inline]
pub(super) fn hub_now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[inline]
pub(super) fn hub_current_tid() -> u64 {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syscall(libc::SYS_gettid) as u64
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

pub(super) struct TrackedHubMutex<T>(Mutex<T>);

pub(super) struct TrackedHubGuard<'a, T> {
    pub(super) guard: Option<std::sync::MutexGuard<'a, T>>,
}

impl<'a, T> TrackedHubGuard<'a, T> {
    #[inline]
    pub(super) fn into_inner(mut self) -> std::sync::MutexGuard<'a, T> {
        HUB_LOCK_STAGE.store(0, Ordering::Relaxed);
        HUB_LOCK_HOLDER_LINE.store(0, Ordering::Release);
        HUB_LOCK_HOLDER_TID.store(0, Ordering::Release);
        HUB_LOCK_HELD_SINCE_MS.store(0, Ordering::Release);
        self.guard.take().expect("TrackedHubGuard taken twice")
    }
}

impl<T> std::ops::Deref for TrackedHubGuard<'_, T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        self.guard.as_ref().unwrap()
    }
}

impl<T> std::ops::DerefMut for TrackedHubGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_mut().unwrap()
    }
}

impl<T> Drop for TrackedHubGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        if self.guard.is_some() {
            HUB_LOCK_STAGE.store(0, Ordering::Relaxed);
            HUB_LOCK_HOLDER_LINE.store(0, Ordering::Release);
            HUB_LOCK_HOLDER_TID.store(0, Ordering::Release);
            HUB_LOCK_HELD_SINCE_MS.store(0, Ordering::Release);
        }
    }
}

impl<T> TrackedHubMutex<T> {
    pub(super) fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    #[track_caller]
    #[inline]
    pub(super) fn lock(&self) -> Result<TrackedHubGuard<'_, T>, std::sync::PoisonError<TrackedHubGuard<'_, T>>> {
        let line = std::panic::Location::caller().line();
        match self.0.lock() {
            Ok(guard) => {
                HUB_LOCK_STAGE.store(0, Ordering::Relaxed);
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line, Ordering::Release);
                Ok(TrackedHubGuard { guard: Some(guard) })
            }
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                HUB_LOCK_STAGE.store(0, Ordering::Relaxed);
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line, Ordering::Release);
                Ok(TrackedHubGuard { guard: Some(guard) })
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn hm_mach_hub_lock_stage() -> u32 {
    HUB_LOCK_STAGE.load(Ordering::Relaxed)
}

#[no_mangle]
pub extern "C" fn hm_mach_hub_lock_holder(
    out_line: *mut u32,
    out_tid: *mut u64,
    out_held_ms: *mut u64,
) -> i32 {
    let line = HUB_LOCK_HOLDER_LINE.load(Ordering::Acquire);
    if line == 0 {
        return 0;
    }
    let stage = HUB_LOCK_STAGE.load(Ordering::Relaxed);
    let tid = HUB_LOCK_HOLDER_TID.load(Ordering::Relaxed);
    let since = HUB_LOCK_HELD_SINCE_MS.load(Ordering::Relaxed);
    let held = hub_now_ms().saturating_sub(since);
    let encoded_line = if stage != 0 && line < 100_000 {
        stage.saturating_mul(100_000).saturating_add(line)
    } else {
        line
    };
    unsafe {
        if !out_line.is_null() {
            *out_line = encoded_line;
        }
        if !out_tid.is_null() {
            *out_tid = tid;
        }
        if !out_held_ms.is_null() {
            *out_held_ms = held;
        }
    }
    1
}

pub struct MachHub {
    pub(super) next_port_id: AtomicU64,
    pub(super) inner: TrackedHubMutex<HubState>,
    pub(super) service_ready: Condvar,
    pub(super) native_logd: crate::services::NativeLogdEngine,
    pub(super) native_notifyd: crate::services::NativeNotifydEngine,
    pub(super) native_cfprefsd: crate::services::NativeCfprefsdEngine,
    pub(super) native_timed: crate::services::NativeTimedEngine,
    pub(super) native_containermanager: crate::services::ContainerManagerService,
    pub(super) native_dnssd: Arc<crate::services::NativeDnssdEngine>,
}

unsafe impl Send for MachHub {}
unsafe impl Sync for MachHub {}

static GLOBAL_HUB: OnceLock<Arc<MachHub>> = OnceLock::new();

impl Default for MachHub {
    fn default() -> Self {
        Self::new()
    }
}


impl MachHub {
    pub fn global() -> Arc<Self> {
        GLOBAL_HUB
            .get_or_init(|| Arc::new(Self::new()))
            .clone()
    }

    pub fn new() -> Self {
        Self {
            next_port_id: AtomicU64::new(1),
            inner: TrackedHubMutex::new(HubState::default()),
            service_ready: Condvar::new(),
            native_logd: crate::services::NativeLogdEngine::new(),
            native_notifyd: crate::services::NativeNotifydEngine::new(),
            native_cfprefsd: crate::services::NativeCfprefsdEngine::new(),
            native_timed: crate::services::NativeTimedEngine::new(),
            native_containermanager: crate::services::ContainerManagerService::default(),
            native_dnssd: Arc::new(crate::services::NativeDnssdEngine::new()),
        }
    }

    pub fn native_logd(&self) -> &crate::services::NativeLogdEngine {
        &self.native_logd
    }

    pub fn native_notifyd(&self) -> &crate::services::NativeNotifydEngine {
        &self.native_notifyd
    }

    pub fn native_cfprefsd(&self) -> &crate::services::NativeCfprefsdEngine {
        &self.native_cfprefsd
    }

    pub fn native_timed(&self) -> &crate::services::NativeTimedEngine {
        &self.native_timed
    }

    pub fn native_dnssd(&self) -> &Arc<crate::services::NativeDnssdEngine> {
        &self.native_dnssd
    }

    pub(super) fn alloc_global_id(&self) -> GlobalPortId {
        GlobalPortId(self.next_port_id.fetch_add(1, Ordering::Relaxed))
    }

}
