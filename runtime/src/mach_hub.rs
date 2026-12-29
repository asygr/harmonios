//! Virtual Process Model (VPM) cross-process Mach IPC hub.
//!
//! All logical Darwin `Process`es running on threads inside the same host OS
//! process share a `MachHub` that owns:
//!   1. Global Mach port objects (`GlobalPortId`) with single-owner receive
//!      rights and multi-holder send / send-once rights.
//!   2. The shared `launchd` bootstrap service registry (`bootstrap_check_in`
//!      and `bootstrap_look_up`) with optional on-demand daemon activation.
//!   3. Zero-copy in-memory `mach_msg` / `mach_msg2` routing with full XNU
//!      header swap, port-right translation (`MOVE_RECEIVE`, `MAKE_SEND`,
//!      `COPY_SEND`, `MOVE_SEND`, `MAKE_SEND_ONCE`, `MOVE_SEND_ONCE`), OOL
//!      memory / OOL port-array descriptors, audit trailers, and both
//!      `mach_msg` + `kevent(EVFILT_MACHPORT)` wakeups.

use crate::darwin::abi::{IdentityPort, MachNotifyId};
use crate::darwin::Process;
use crate::fast_hash::FxHashMap;
use crate::mig::ids::MiscMachRoutine;
use crate::services::locationd::NotifyRoutine;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

// Mach message header & descriptor constants (XNU osfmk/mach/message.h, LP64)
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_TYPE_MOVE_RECEIVE: u32 = 16;
const MACH_MSG_TYPE_MOVE_SEND: u32 = 17;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSG_TYPE_DISPOSE_RECEIVE: u32 = 24;
const MACH_MSG_TYPE_DISPOSE_SEND: u32 = 25;
const MACH_MSG_TYPE_DISPOSE_SEND_ONCE: u32 = 26;
const MACH_PORT_TYPE_DEAD_NAME: u32 = 1 << 20;

fn copyin_result_disposition(disp: u32) -> Option<u32> {
    match disp {
        0 => Some(0),
        MACH_MSG_TYPE_MOVE_RECEIVE => Some(MACH_MSG_TYPE_MOVE_RECEIVE),
        MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND => {
            Some(MACH_MSG_TYPE_MOVE_SEND)
        }
        MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSG_TYPE_MAKE_SEND_ONCE => {
            Some(MACH_MSG_TYPE_MOVE_SEND_ONCE)
        }
        MACH_MSG_TYPE_DISPOSE_RECEIVE
        | MACH_MSG_TYPE_DISPOSE_SEND
        | MACH_MSG_TYPE_DISPOSE_SEND_ONCE => Some(0),
        _ => None,
    }
}

const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_OOL_VOLATILE_DESCRIPTOR: u8 = 3;
const MACH_MSG_GUARDED_PORT_DESCRIPTOR: u8 = 4;

const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_INVALID_DATA: u32 = 0x1000_0002;
const MACH_SEND_INVALID_RIGHT: u32 = 0x1000_000a;
const MAX_VPM_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_VPM_OOL_BYTES: usize = 64 * 1024 * 1024;

mod inbox;
mod semaphore;

pub use inbox::{DeliveredMessage, DeliveredOolSegment, GlobalPortId, ProcessInbox};
pub use semaphore::SharedSemaphore;

#[derive(Clone, Copy, Debug)]
struct PortBinding {
    global_id: GlobalPortId,
    is_send_once: bool,
}

struct PortObject {
    owner_pid: u32,
    owner_port: u32,
    send_holders: Vec<(u32, u32)>,
    /// Global port ID armed via `mach_port_request_notification(..., MACH_NOTIFY_PORT_DESTROYED = 69)`.
    /// When the receive right would be destroyed (by task exit or `mach_port_destruct` /
    /// `mach_port_destroy` / `mach_port_mod_refs`), the receive right is transferred back to
    /// the notifier in a 40-byte complex `MACH_NOTIFY_PORT_DESTROYED` (69) Mach message instead
    /// of killing the port and invalidating client send rights (XNU `ipc_port_destroy`).
    port_destroyed_notify: Option<GlobalPortId>,
}

/// Callback invoked when a virtual process looks up an on-demand Mach service
/// that has not yet checked in. Returns `true` if a daemon spawn was initiated.
pub type OnDemandSpawner = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Callback invoked by Darwin `posix_spawn` to launch a registered virtual
/// executable / `.appex` extension on a new thread inside this host PID.
/// Returns the virtual PID (`> 0`) or `0` if not registered.
pub type OnDemandExecSpawner = Arc<dyn Fn(&str) -> u64 + Send + Sync>;

const ROLE_SYSTEM_STATUS: u8 = 1 << 0;
const ROLE_SPRINGBOARD: u8 = 1 << 1;
const ROLE_POSTERBOARD: u8 = 1 << 2;
const ROLE_SECURITYD: u8 = 1 << 3;
const ROLE_MOBILEACTIVATIOND: u8 = 1 << 4;
const ROLE_CHECKED: u8 = 1 << 7;

/// Enables or disables legacy Tier-1 override (`logd`, `notifyd`, `cfprefsd`,
/// `containermanagerd`). Prefer per-service toggles in `services::profile`.
pub fn set_native_tier1_interception(enabled: bool) {
    crate::services::profile::set_legacy_tier1_override(enabled);
}

static PROMOTED_FG_SERVICES: OnceLock<Mutex<HashMap<String, std::time::Instant>>> =
    OnceLock::new();

fn record_promoted_fg_service(name: &str) {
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

fn is_promoted_service_exe(exe_str: &str) -> bool {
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
        if !arg1_str.is_empty()
            && (svc == arg1_str || svc.starts_with(arg1_str) || arg1_str.starts_with(svc.as_str()))
        {
            return true;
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
enum LaunchdXpcRoutine {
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

fn is_launchd_check_in_routine(routine: Option<u64>) -> bool {
    routine
        .and_then(LaunchdXpcRoutine::from_raw)
        .is_some_and(LaunchdXpcRoutine::is_check_in)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeServiceKind {
    Parked,
    FigXpc,
    Logd,
    Notifyd,
    Cfprefsd,
    Timed,
    Containermanagerd,
}

#[derive(Default)]
struct HubState {
    /// Registered live virtual processes (`pid -> *const Process`).
    /// Every access to a peer `*const Process` occurs while holding `inner`
    /// so `unregister_process` in `Process::drop` is fully synchronized.
    processes: FxHashMap<u32, usize>,
    /// Global Mach port objects indexed by `GlobalPortId`.
    ports: FxHashMap<GlobalPortId, PortObject>,
    /// Per-process port-name bindings `(pid, local_port_name) -> PortBinding`.
    bindings: FxHashMap<(u32, u32), PortBinding>,
    /// Shared `launchd` bootstrap service table `service_name -> GlobalPortId`.
    services: HashMap<String, GlobalPortId>,
    /// Virtual kernel-parked services for optional daemons whose binary is
    /// absent on disk (e.g. `com.apple.sleepd.sleepserver`).
    parked_services: HashMap<String, GlobalPortId>,
    /// Global port IDs backed by the kernel parked stub or a native in-process
    /// service replacement rather than a live virtual daemon.
    parked_ports: HashSet<GlobalPortId>,
    /// Native in-process service handler kind associated with each parked/native port.
    native_port_kinds: FxHashMap<GlobalPortId, NativeServiceKind>,
    /// Client-side event receive port (descriptor 1 of XPC `w00t` handshake) for
    /// parked connection ports, used to deliver `MACH_NOTIFY_NO_SENDERS` (70) when
    /// an async `NSXPCConnection` RPC (`reply_port == 0`) arrives so callers receive
    /// `XPC_ERROR_CONNECTION_INTERRUPTED` instead of hanging forever.
    parked_client_event_ports: FxHashMap<GlobalPortId, u32>,
    /// Multi-process proxy ports resolved through `hub.sock`, mapping local
    /// `GlobalPortId` -> `(remote_pid, service_name)`.
    remote_services: FxHashMap<GlobalPortId, (u32, String)>,
    /// Cross-process `MACH_NOTIFY_PORT_DESTROYED` rescue targets for ports
    /// received via `MOVE_RECEIVE` over `hub.sock`:
    /// `(owner_pid, owner_port) -> (notifier_pid, notify_port_hex, orig_port)`.
    remote_pd_notify: FxHashMap<(u32, u32), (u32, String, u32)>,
    /// Optional on-demand daemon spawner hook (registered by native host).
    spawner: Option<OnDemandSpawner>,
    /// Optional executable spawner hook for Darwin `posix_spawn`.
    exec_spawner: Option<OnDemandExecSpawner>,
    /// Services currently being activated so concurrent lookups coalesce.
    activating: HashMap<String, Instant>,
    /// Services whose on-demand daemon crashed or timed out recently; lookups
    /// return `None` immediately during cooldown instead of stalling the
    /// caller's main thread for 3.5 seconds per retry.
    failed_services: HashMap<String, Instant>,
    /// Shared VM memory entries (`mach_make_memory_entry_64`) keyed by `GlobalPortId`
    /// so `CA::Render::Shmem` and `xpc_shmem_t` share live physical pages across VPM.
    memory_entries: HashMap<GlobalPortId, MemoryEntry>,
    /// Client `firehose_buffer_t` shared-memory mappings `(src_addr, size)`
    /// registered via `logd` `0x2d50` so `NativeLogdEngine` can reclaim ring
    /// slots on `0x2d51`/`0x2d52` instead of stalling callers in
    /// `firehose_buffer_ring_wait`.
    firehose_buffers: FxHashMap<GlobalPortId, (u64, u64)>,
    /// Kernel-owned Darwin fileports (`fileport_makeport` / `fileport_makefd`)
    /// keyed by `GlobalPortId` so `NSFileHandle` / `xpc_fd_t` transfers cleanly
    /// across virtual processes via `MACH_MSG_PORT_DESCRIPTOR`.
    fileports: HashMap<GlobalPortId, FileportEntry>,
    /// Cross-process `IOSurface` Mach ports (`IOSurfaceCreateMachPort` /
    /// `IOSurfaceLookupFromMachPort`) keyed by `GlobalPortId -> surface_id`.
    iosurface_ports: FxHashMap<GlobalPortId, u32>,
    /// Cross-process Mach semaphores (`semaphore_create`) keyed by `GlobalPortId`
    /// so WebKit's `IPC::StreamClientConnection` / `IPC::StreamServerConnection`
    /// (`WebContent` <-> `GPU`) can signal and wait across virtual processes.
    semaphores: HashMap<GlobalPortId, Arc<SharedSemaphore>>,
    /// Remote task ports (`task_for_pid` / `task_name_for_pid` / `pid_for_task`)
    /// keyed by `target_pid -> GlobalPortId` and `GlobalPortId -> target_pid`.
    task_ports_by_pid: FxHashMap<u32, GlobalPortId>,
    task_pids_by_port: FxHashMap<GlobalPortId, u32>,
    /// Host special ports (`host_set_special_port` / `host_get_special_port`).
    host_special_ports: FxHashMap<u32, GlobalPortId>,
    /// Diagnostic service names inferred from `launchd` `bootstrap_look_up` requests/replies.
    pending_lookups: HashMap<GlobalPortId, String>,
    port_lookup_names: HashMap<GlobalPortId, String>,
    /// Diagnostic last routed send summary keyed by `(sender_pid, reply_port)`.
    last_reply_context: FxHashMap<(u32, u32), ReplyContext>,
    /// Bounded 2s hot-pair sampler for diagnosing simulator daemon loops.
    hot_pair_window_start: Option<std::time::Instant>,
    hot_pair_counts: FxHashMap<(u32, u32), u32>,
    hot_pair_logged: u8,
    /// Cached per-PID process role bitmask so hot-path Mach sends avoid
    /// repeated `vpm_proc::executable_of` lock + `String` allocations.
    process_roles: FxHashMap<u32, u8>,
    /// Generic sliding-window rate tracker for repeated `launchd` lookups of
    /// unregistered/pruned services: `(sender_pid, fnv1a(service_name)) -> (window_start, count)`.
    absent_lookup_rates: FxHashMap<(u32, u64), (std::time::Instant, u32)>,
    system_status_pid: u32,
    springboard_pid: u32,
    posterboard_pid: u32,
}

#[derive(Clone, Copy, Debug)]
struct ReplyContext {
    dest_pid: u32,
    dest_local_port: u32,
    dest_global_id: GlobalPortId,
    msg_id: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct MemoryEntryInfo {
    pub fd: i32,
    pub src_addr: u64,
    pub size: u64,
    pub base_offset: u64,
    pub immutable: bool,
}

struct MemoryEntry {
    fd: i32,
    owns_fd: bool,
    src_addr: u64,
    size: u64,
    base_offset: u64,
    immutable: bool,
    #[cfg(unix)]
    shm_path: Option<String>,
    #[cfg(target_os = "macos")]
    owns_shm_path: bool,
}

impl Drop for MemoryEntry {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.owns_fd && self.fd >= 0 {
            unsafe {
                host_close_fd(self.fd);
            }
        }
        self.fd = -1;
        #[cfg(target_os = "macos")]
        if self.owns_shm_path {
            if let Some(path) = self.shm_path.take() {
                defer_unlink_mem_entry_shm(path);
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn deferred_mem_entry_unlink_queue() -> &'static Mutex<VecDeque<(Instant, String)>> {
    static QUEUE: OnceLock<Mutex<VecDeque<(Instant, String)>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(target_os = "macos")]
fn created_mem_entry_ring() -> &'static Mutex<VecDeque<(Instant, String)>> {
    static RING: OnceLock<Mutex<VecDeque<(Instant, String)>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::new()))
}

#[cfg(target_os = "macos")]
fn prune_deferred_mem_entry_shms() {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut q) = deferred_mem_entry_unlink_queue().lock() {
        while q.len() > 16
            || q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(5))
        {
            if let Some((_, old)) = q.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(target_os = "macos")]
fn defer_unlink_mem_entry_shm(path: String) {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut q) = deferred_mem_entry_unlink_queue().lock() {
        q.push_back((now, path));
        while q.len() > 16
            || q.front()
                .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(5))
        {
            if let Some((_, old)) = q.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

#[cfg(target_os = "macos")]
fn track_created_mem_entry_shm(path: String) {
    let now = Instant::now();
    let mut to_remove = Vec::new();
    if let Ok(mut ring) = created_mem_entry_ring().lock() {
        ring.push_back((now, path));
        // Unlinking an already-opened/mmapped .shm file on macOS keeps existing
        // fds & mappings valid while guaranteeing disk space is freed as soon as
        // holders close it, even if a daemon leaks Mach port references.
        while ring.len() > 48
            || (ring.len() > 16
                && ring
                    .front()
                    .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(20)))
        {
            if let Some((_, old)) = ring.pop_front() {
                to_remove.push(old);
            }
        }
    }
    for old in to_remove {
        let _ = std::fs::remove_file(old);
    }
}

struct FileportEntry {
    host_fd: i32,
    path: Vec<u8>,
    kind: crate::vfs::DescriptorKind,
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "close"]
    fn host_close_fd(fd: i32) -> i32;
}

#[cfg(unix)]
fn create_cross_process_mem_entry_fd(alloc_len: u64) -> Option<(i32, String)> {
    #[cfg(target_os = "macos")]
    prune_deferred_mem_entry_shms();
    let sock_path = hub_sock_path()?;
    let dir = std::path::Path::new(&sock_path)
        .parent()?
        .join("mem_entries");
    let _ = std::fs::create_dir_all(&dir);
    static NEXT_MEM_ENTRY_ID: AtomicU64 = AtomicU64::new(1);
    let seq = NEXT_MEM_ENTRY_ID.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("me_{}_{}.shm", std::process::id(), seq));
    let path_str = path.to_string_lossy().into_owned();
    let c_path = std::ffi::CString::new(path_str.as_bytes()).ok()?;
    unsafe extern "C" {
        fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
        fn ftruncate(fd: i32, length: i64) -> i32;
    }
    #[cfg(target_os = "macos")]
    const O_CREAT_TRUNC_RDWR: i32 = 0x0002 | 0x0200 | 0x0400; // O_RDWR | O_CREAT | O_TRUNC
    #[cfg(not(target_os = "macos"))]
    const O_CREAT_TRUNC_RDWR: i32 = 0x0002 | 0x0040 | 0x0200; // O_RDWR | O_CREAT | O_TRUNC
    let fd = unsafe { open(c_path.as_ptr(), O_CREAT_TRUNC_RDWR, 0o600u32) };
    if fd < 0 {
        return None;
    }
    if unsafe { ftruncate(fd, alloc_len as i64) } != 0 {
        unsafe {
            host_close_fd(fd);
        }
        #[cfg(target_os = "macos")]
        let _ = std::fs::remove_file(&path);
        return None;
    }
    #[cfg(target_os = "macos")]
    track_created_mem_entry_shm(path_str.clone());
    Some((fd, path_str))
}

#[cfg(unix)]
fn open_cross_process_fd(path: &str, read_only: bool) -> i32 {
    let Ok(c_path) = std::ffi::CString::new(path.as_bytes()) else {
        return -1;
    };
    unsafe extern "C" {
        fn open(path: *const std::ffi::c_char, oflag: i32, ...) -> i32;
    }
    const O_RDONLY: i32 = 0;
    const O_RDWR: i32 = 2;
    if read_only {
        return unsafe { open(c_path.as_ptr(), O_RDONLY, 0u32) };
    }
    let fd = unsafe { open(c_path.as_ptr(), O_RDWR, 0u32) };
    if fd >= 0 {
        fd
    } else {
        unsafe { open(c_path.as_ptr(), O_RDONLY, 0u32) }
    }
}

#[cfg(unix)]
fn host_fd_to_path(fd: i32) -> Option<String> {
    if fd < 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        }
        const F_GETPATH: i32 = 50;
        let mut buf = [0u8; 1024];
        if unsafe { fcntl(fd, F_GETPATH, buf.as_mut_ptr()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if end > 0 {
                return std::str::from_utf8(&buf[..end]).ok().map(|s| s.to_string());
            }
        }
        None
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = fd;
        None
    }
}

impl Drop for FileportEntry {
    fn drop(&mut self) {
        #[cfg(unix)]
        if self.host_fd >= 0 {
            unsafe {
                host_close_fd(self.host_fd);
            }
            self.host_fd = -1;
        }
    }
}

static HUB_LOCK_HOLDER_LINE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static HUB_LOCK_HOLDER_TID: AtomicU64 = AtomicU64::new(0);
static HUB_LOCK_HELD_SINCE_MS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn hub_now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[inline]
fn hub_current_tid() -> u64 {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::syscall(libc::SYS_gettid) as u64
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

struct TrackedHubMutex<T>(Mutex<T>);

struct TrackedHubGuard<'a, T> {
    guard: Option<std::sync::MutexGuard<'a, T>>,
}

impl<'a, T> TrackedHubGuard<'a, T> {
    #[inline]
    fn into_inner(mut self) -> std::sync::MutexGuard<'a, T> {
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
            HUB_LOCK_HOLDER_LINE.store(0, Ordering::Release);
            HUB_LOCK_HOLDER_TID.store(0, Ordering::Release);
            HUB_LOCK_HELD_SINCE_MS.store(0, Ordering::Release);
        }
    }
}

impl<T> TrackedHubMutex<T> {
    fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    #[track_caller]
    #[inline]
    fn lock(&self) -> Result<TrackedHubGuard<'_, T>, std::sync::PoisonError<TrackedHubGuard<'_, T>>> {
        let line = std::panic::Location::caller().line();
        match self.0.lock() {
            Ok(guard) => {
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line, Ordering::Release);
                Ok(TrackedHubGuard { guard: Some(guard) })
            }
            Err(poisoned) => {
                let guard = poisoned.into_inner();
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line, Ordering::Release);
                Ok(TrackedHubGuard { guard: Some(guard) })
            }
        }
    }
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
    let tid = HUB_LOCK_HOLDER_TID.load(Ordering::Relaxed);
    let since = HUB_LOCK_HELD_SINCE_MS.load(Ordering::Relaxed);
    let held = hub_now_ms().saturating_sub(since);
    unsafe {
        if !out_line.is_null() {
            *out_line = line;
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
    next_port_id: AtomicU64,
    inner: TrackedHubMutex<HubState>,
    service_ready: Condvar,
    native_logd: crate::services::NativeLogdEngine,
    native_notifyd: crate::services::NativeNotifydEngine,
    native_cfprefsd: crate::services::NativeCfprefsdEngine,
    native_timed: crate::services::NativeTimedEngine,
    native_containermanager: crate::services::ContainerManagerService,
}

unsafe impl Send for MachHub {}
unsafe impl Sync for MachHub {}

static GLOBAL_HUB: OnceLock<Arc<MachHub>> = OnceLock::new();

impl Default for MachHub {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(unix)]
static IPC_TRANSPORT: OnceLock<Mutex<Option<Arc<dyn crate::host::IpcTransport>>>> =
    OnceLock::new();

#[cfg(unix)]
pub fn set_ipc_transport(transport: Option<Arc<dyn crate::host::IpcTransport>>) {
    let lock = IPC_TRANSPORT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = transport;
    }
}

#[cfg(unix)]
pub fn ipc_transport() -> Option<Arc<dyn crate::host::IpcTransport>> {
    IPC_TRANSPORT
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

#[cfg(unix)]
static PENDING_SVC_BY_REPLY: OnceLock<Mutex<HashMap<(u32, u32), (bool, String)>>> =
    OnceLock::new();

#[cfg(unix)]
fn record_pending_svc_reply(pid: u32, reply_port: u32, is_checkin: bool, name: String) {
    if reply_port == 0 || name.is_empty() {
        return;
    }
    let map = PENDING_SVC_BY_REPLY.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(mut guard) = map.lock() {
        guard.insert((pid, reply_port), (is_checkin, name));
    }
}

#[cfg(unix)]
fn take_pending_svc_reply(pid: u32, reply_port: u32) -> Option<(bool, String)> {
    PENDING_SVC_BY_REPLY
        .get()
        .and_then(|map| map.lock().ok())
        .and_then(|mut guard| guard.remove(&(pid, reply_port)))
}

#[cfg(unix)]
static HUB_SOCK_PATH: OnceLock<Mutex<Option<std::path::PathBuf>>> = OnceLock::new();

#[cfg(unix)]
pub fn set_hub_sock_path(path: Option<std::path::PathBuf>) {
    let lock = HUB_SOCK_PATH.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = lock.lock() {
        *guard = path.clone();
    }
    let transport = path.map(|p| -> Arc<dyn crate::host::IpcTransport> {
        Arc::new(crate::host::HubRelayClient::new(p))
    });
    set_ipc_transport(transport);
}

#[cfg(unix)]
pub fn hub_sock_path() -> Option<std::path::PathBuf> {
    HUB_SOCK_PATH
        .get()
        .and_then(|lock| lock.lock().ok())
        .and_then(|guard| guard.clone())
}

/// Start a lightweight background receive pump that polls the installed
/// [`crate::host::IpcTransport`] mailbox for `pid` and delivers incoming
/// cross-process Mach messages into `vpm_inbox`.
///
/// No-op in single-process mode when `ipc_transport()` is `None`.
#[cfg(unix)]
pub fn start_ipc_poll_pump(
    hub: Arc<MachHub>,
    process_addr: usize,
    pid: u32,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Option<std::thread::JoinHandle<()>> {
    let transport = ipc_transport()?;
    if process_addr == 0 || pid == 0 {
        return None;
    }
    std::thread::Builder::new()
        .name(format!("hm-ipc-pump-{pid}"))
        .spawn(move || {
            let mut last_active = std::time::Instant::now();
            while !stop.load(Ordering::Acquire) {
                let messages = match transport.poll_mach_msgs(pid, 64) {
                    Ok(list) => list,
                    Err(e) => {
                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            eprintln!("[mach_hub] relay poll ERR pid={pid}: {e}");
                        }
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };
                if messages.is_empty() {
                    let sleep_dur = if last_active.elapsed() < Duration::from_millis(250) {
                        Duration::from_micros(150)
                    } else {
                        Duration::from_millis(5)
                    };
                    std::thread::sleep(sleep_dur);
                    continue;
                }
                last_active = std::time::Instant::now();
                for msg in messages {
                    let owner = unsafe { &*(process_addr as *const Process) };
                    if let Some(rest) = msg.service.strip_prefix("pd_rescue:") {
                        if let Some((notify_hex, orig_hex)) = rest.split_once(':') {
                            let notify_port = u32::from_str_radix(
                                notify_hex.strip_prefix("0x").unwrap_or(notify_hex),
                                16,
                            )
                            .unwrap_or(0);
                            let orig_port = u32::from_str_radix(
                                orig_hex.strip_prefix("0x").unwrap_or(orig_hex),
                                16,
                            )
                            .unwrap_or(0);
                            if notify_port != 0 && orig_port != 0 {
                                if !owner.ports.has_receive(orig_port) {
                                    let _ = owner.ports.grant_receive_on_existing_send(orig_port);
                                }
                                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                    eprintln!(
                                        "[mach_hub] pd_rescue pid={pid} notify={notify_port:#x} orig={orig_port:#x} has_recv={}",
                                        owner.ports.has_receive(orig_port)
                                    );
                                }
                                MachHub::enqueue_port_destroyed_notification(
                                    process_addr,
                                    notify_port,
                                    orig_port,
                                );
                            }
                        }
                        continue;
                    }
                    let is_reply = msg.service.starts_with("reply:");
                    let is_migrated = msg.service.starts_with("migrated:");
                    let (dest_port, desc_from_pid) =
                        if let Some(rest) = msg
                            .service
                            .strip_prefix("migrated:")
                            .or_else(|| msg.service.strip_prefix("moved:"))
                        {
                            let (key, owner_pid_num) =
                                if let Some((owner_pid, hex)) = rest.split_once(':') {
                                    (
                                        format!("port_owner:{owner_pid}:{hex}"),
                                        if is_migrated {
                                            owner_pid.parse::<u32>().unwrap_or(msg.from_pid)
                                        } else {
                                            msg.from_pid
                                        },
                                    )
                                } else {
                                    (format!("port_owner:{}:{rest}", msg.from_pid), msg.from_pid)
                                };
                            let mut resolved_owner: Option<(u32, String)> = None;
                            if let Some(t) = ipc_transport() {
                                let attempts = if is_migrated { 1 } else { 25 };
                                for i in 0..attempts {
                                    if let Ok(Some(found)) = t.lookup_service(&key) {
                                        resolved_owner = Some(found);
                                        break;
                                    }
                                    if i + 1 < attempts {
                                        std::thread::sleep(std::time::Duration::from_millis(2));
                                    }
                                }
                            }
                            if let Some((owner_p, ref val)) = resolved_owner {
                                if owner_p != pid && !is_migrated {
                                    if let Some(t) = ipc_transport() {
                                        let trimmed = val.strip_prefix("0x").unwrap_or(val);
                                        if let Ok(port_num) = u32::from_str_radix(trimmed, 16) {
                                            let fwd_svc = format!("port:{port_num:#x}");
                                            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                                eprintln!(
                                                    "[mach_hub] relay fwd-moved pid={pid} from={} svc={} -> {owner_p}:{fwd_svc} msg_id={:#x}",
                                                    msg.from_pid, msg.service, msg.msg_id
                                                );
                                            }
                                            let _ = t.send_mach_msg_with_ool(
                                                msg.from_pid,
                                                owner_p,
                                                &fwd_svc,
                                                msg.msg_id,
                                                msg.bytes,
                                                msg.ool_segments,
                                            );
                                            continue;
                                        }
                                    }
                                }
                            }
                            let p = resolved_owner
                                .and_then(|(_, v)| {
                                    let trimmed = v.strip_prefix("0x").unwrap_or(&v);
                                    u32::from_str_radix(trimmed, 16).ok()
                                })
                                .unwrap_or(0);
                            (p, owner_pid_num)
                        } else if let Some(hex) = msg
                            .service
                            .strip_prefix("reply:")
                            .or_else(|| msg.service.strip_prefix("port:"))
                        {
                            let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
                            (u32::from_str_radix(trimmed, 16).unwrap_or(0), msg.from_pid)
                        } else {
                            let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                            let p = state
                                .services
                                .get(&msg.service)
                                .copied()
                                .or_else(|| {
                                    (msg.service == "com.apple.xpc.launchd.bootstrap")
                                        .then(crate::darwin::vpm_proc::default_bootstrap_gid)
                                        .flatten()
                                })
                                .and_then(|gid| state.ports.get(&gid))
                                .map(|obj| obj.owner_port)
                                .unwrap_or(0);
                            (p, msg.from_pid)
                        };
                    if dest_port != 0 && !is_reply && !is_migrated {
                        let moved_fwd = {
                            let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                            state
                                .bindings
                                .get(&(pid, dest_port))
                                .and_then(|b| state.remote_services.get(&b.global_id))
                                .filter(|(np, ns)| *np != pid && ns.starts_with("moved:"))
                                .cloned()
                        };
                        if let Some((new_pid, new_svc)) = moved_fwd {
                            if let Some(t) = ipc_transport() {
                                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                    eprintln!(
                                        "[mach_hub] relay fwd-port pid={pid} from={} dest={dest_port:#x} -> {new_pid}:{new_svc} msg_id={:#x}",
                                        msg.from_pid, msg.msg_id
                                    );
                                }
                                let _ = t.send_mach_msg_with_ool(
                                    msg.from_pid,
                                    new_pid,
                                    &new_svc,
                                    msg.msg_id,
                                    msg.bytes,
                                    msg.ool_segments,
                                );
                                continue;
                            }
                        }
                    }
                    if dest_port == 0 || !owner.ports.has_receive(dest_port) {
                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            eprintln!(
                                "[mach_hub] relay drop pid={pid} from={} svc={} dest={dest_port:#x} has_recv={}",
                                msg.from_pid,
                                msg.service,
                                dest_port != 0 && owner.ports.has_receive(dest_port)
                            );
                        }
                        continue;
                    }
                    let mut bytes = msg.bytes;
                    if is_migrated && bytes.len() >= 24 {
                        // Migrated messages were already copyout-swapped when the previous
                        // owner received them: `msgh_remote_port` is the reply port (in
                        // `desc_from_pid`'s namespace) and `msgh_local_port` is the old
                        // receive port. Do NOT swap them a second time.
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_remote = read_u32(&bytes, 8);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let orig_local_disp = (orig_bits >> 8) & 0x1f;
                        let mut rx_remote_port = 0u32;
                        let mut rx_remote_disp = 0u32;
                        if orig_remote != 0 && orig_remote_disp != 0 {
                            let target = ipc_transport()
                                .and_then(|t| {
                                    t.lookup_service(&format!(
                                        "reply_owner:{desc_from_pid}:{orig_remote:#x}"
                                    ))
                                    .ok()
                                    .flatten()
                                    .or_else(|| {
                                        t.lookup_service(&format!(
                                            "port_owner:{desc_from_pid}:{orig_remote:#x}"
                                        ))
                                        .ok()
                                        .flatten()
                                        .map(|(p, h)| (p, format!("port:{h}")))
                                    })
                                })
                                .unwrap_or((desc_from_pid, format!("port:{orig_remote:#x}")));
                            if let Some(proxy_reply) = owner.ports.construct_send() {
                                let gid = hub.alloc_global_id();
                                let mut state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                state.ports.insert(
                                    gid,
                                    PortObject {
                                        owner_pid: target.0,
                                        owner_port: orig_remote,
                                        send_holders: vec![(pid, proxy_reply)],
                                        port_destroyed_notify: None,
                                    },
                                );
                                state.bindings.insert(
                                    (pid, proxy_reply),
                                    PortBinding {
                                        global_id: gid,
                                        is_send_once: orig_remote_disp == 21
                                            || orig_remote_disp == 18,
                                    },
                                );
                                state.remote_services.insert(gid, target);
                                rx_remote_port = proxy_reply;
                                rx_remote_disp = match orig_remote_disp {
                                    21 | 18 => 18u32,
                                    20 | 17 | 19 => 17u32,
                                    other => other,
                                };
                            }
                        }
                        let new_bits = (orig_bits & 0x8000_0000)
                            | (orig_local_disp << 8)
                            | (rx_remote_disp & 0x1f);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, rx_remote_port);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if !is_reply && bytes.len() >= 24 {
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_local = read_u32(&bytes, 12);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let orig_local_disp = (orig_bits >> 8) & 0x1f;
                        let rx_local_disp = match orig_remote_disp {
                            21 | 18 => 18u32,
                            20 | 17 | 19 => 17u32,
                            other => other,
                        };
                        let mut rx_remote_disp = 0u32;
                        let mut rx_remote_port = 0u32;
                        if orig_local != 0 && orig_local_disp != 0 {
                            if let Some(proxy_reply) = owner.ports.construct_send() {
                                let gid = hub.alloc_global_id();
                                let mut state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                state.ports.insert(
                                    gid,
                                    PortObject {
                                        owner_pid: msg.from_pid,
                                        owner_port: orig_local,
                                        send_holders: vec![(pid, proxy_reply)],
                                        port_destroyed_notify: None,
                                    },
                                );
                                state.bindings.insert(
                                    (pid, proxy_reply),
                                    PortBinding {
                                        global_id: gid,
                                        is_send_once: orig_local_disp == 21 || orig_local_disp == 18,
                                    },
                                );
                                state.remote_services.insert(
                                    gid,
                                    (msg.from_pid, format!("reply:{orig_local:#x}")),
                                );
                                rx_remote_port = proxy_reply;
                                rx_remote_disp = match orig_local_disp {
                                    21 | 18 => 18u32,
                                    20 | 17 | 19 => 17u32,
                                    other => other,
                                };
                            }
                        }
                        // XNU `ipc_kmsg_copyout_header`: swap remote/local ports & dispositions.
                        // Receiver sees `dest_port` in `msgh_local_port` (offset 12) and the
                        // reply right in `msgh_remote_port` (offset 8). Clear foreign voucher.
                        let new_bits = (orig_bits & 0x8000_0000)
                            | (rx_local_disp << 8)
                            | (rx_remote_disp & 0x1f);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, rx_remote_port);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if is_reply && bytes.len() >= 24 {
                        let orig_bits = read_u32(&bytes, 0);
                        let orig_remote_disp = orig_bits & 0x1f;
                        let rx_local_disp = match orig_remote_disp {
                            21 | 18 => 18u32,
                            20 | 17 | 19 => 17u32,
                            other => other,
                        };
                        let new_bits = (orig_bits & 0x8000_0000) | (rx_local_disp << 8);
                        write_u32(&mut bytes, 0, new_bits);
                        write_u32(&mut bytes, 8, 0);
                        write_u32(&mut bytes, 12, dest_port);
                        write_u32(&mut bytes, 16, 0);
                    } else if bytes.len() >= 12 {
                        write_u32(&mut bytes, 12, dest_port);
                    }
                    // Translate complex Mach port descriptor dispositions & names
                    // (e.g. `launchd` -> `xpcproxy` `0x400002bc` job payload).
                    let reply_svc = if is_reply {
                        take_pending_svc_reply(pid, dest_port)
                    } else {
                        None
                    };
                    let mut ool_segments: Vec<DeliveredOolSegment> = msg
                        .ool_segments
                        .into_iter()
                        .map(|s| DeliveredOolSegment {
                            descriptor_address_offset: s.descriptor_address_offset,
                            data: s.data,
                        })
                        .collect();
                    if bytes.len() >= 28 && (read_u32(&bytes, 0) & 0x8000_0000) != 0 {
                        let desc_count = read_u32(&bytes, 24) as usize;
                        let mut off = 28usize;
                        for idx in 0..desc_count.min(64) {
                            if off + 12 > bytes.len() {
                                break;
                            }
                            let desc_type = bytes[off + 11];
                            match desc_type {
                                0 | 4 => {
                                    // MACH_MSG_PORT_DESCRIPTOR (12B, name@+0) or
                                    // MACH_MSG_GUARDED_PORT_DESCRIPTOR (16B, name@+12).
                                    let is_guarded = desc_type == 4;
                                    if is_guarded && off + 16 > bytes.len() {
                                        break;
                                    }
                                    let name_off = if is_guarded { off + 12 } else { off };
                                    let orig_name = read_u32(&bytes, name_off);
                                    let orig_disp = bytes[off + 10];
                                    let rx_disp = match orig_disp {
                                        21 | 18 => 18u8,
                                        20 | 17 | 19 => 17u8,
                                        16 => 16u8,
                                        other => other,
                                    };
                                    bytes[off + 10] = rx_disp;
                                    if orig_name != 0 {
                                        let new_name = if rx_disp == 16 {
                                            owner.ports.allocate_receive().unwrap_or(0)
                                        } else {
                                            owner.ports.construct_send().unwrap_or(0)
                                        };
                                        if new_name != 0 {
                                            let gid = hub.alloc_global_id();
                                            let (target_pid, target_svc) = if rx_disp == 16 {
                                                // MOVE_RECEIVE: this process now owns the receive right.
                                                if let Some(transport) = ipc_transport() {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}",
                                                    );
                                                    let _ = transport.register_service(
                                                        pid,
                                                        &key,
                                                        &format!("{new_name:#x}"),
                                                    );
                                                    if let Some((true, ref svc_name)) = reply_svc {
                                                        let svc_key =
                                                            format!("svc_owner:{svc_name}");
                                                        let _ = transport.register_service(
                                                            pid,
                                                            &svc_key,
                                                            &format!("{new_name:#x}"),
                                                        );
                                                        if std::env::var_os("HM_TRACE_BOOTSTRAP")
                                                            .is_some()
                                                        {
                                                            eprintln!(
                                                                "[mach_hub] svc_owner register {svc_name} -> {pid}:{new_name:#x}"
                                                            );
                                                        }
                                                    }
                                                }
                                                (pid, format!("port:{new_name:#x}"))
                                            } else {
                                                // SEND / SEND_ONCE: check if checked-in service or receive right moved.
                                                let moved_by_svc = if let Some((false, ref svc_name)) =
                                                    reply_svc
                                                {
                                                    ipc_transport().and_then(|t| {
                                                        t.lookup_service(&format!(
                                                            "svc_owner:{svc_name}"
                                                        ))
                                                        .ok()
                                                        .flatten()
                                                    })
                                                } else {
                                                    None
                                                };
                                                let moved = moved_by_svc.or_else(|| {
                                                    ipc_transport().and_then(|t| {
                                                        let key = format!(
                                                            "port_owner:{desc_from_pid}:{orig_name:#x}",
                                                        );
                                                        t.lookup_service(&key).ok().flatten()
                                                    })
                                                });
                                                if let Some((owner_pid, owner_port_hex)) = moved {
                                                    (owner_pid, format!("port:{owner_port_hex}"))
                                                } else {
                                                    (desc_from_pid, format!("port:{orig_name:#x}"))
                                                }
                                            };
                                            let mut state =
                                                hub.inner.lock().unwrap_or_else(|e| e.into_inner());
                                            state.ports.insert(
                                                gid,
                                                PortObject {
                                                    owner_pid: target_pid,
                                                    owner_port: if rx_disp == 16 {
                                                        new_name
                                                    } else {
                                                        orig_name
                                                    },
                                                    send_holders: if rx_disp == 16 {
                                                        Vec::new()
                                                    } else {
                                                        vec![(pid, new_name)]
                                                    },
                                                    port_destroyed_notify: None,
                                                },
                                            );
                                            if rx_disp == 16 {
                                                let pd_key = format!(
                                                    "pd_notify:{desc_from_pid}:{orig_name:#x}"
                                                );
                                                drop(state);
                                                let pd_target = ipc_transport().and_then(|t| {
                                                    t.lookup_service(&pd_key).ok().flatten()
                                                });
                                                if let Some((npid, nport_hex)) = pd_target {
                                                    let mut st = hub
                                                        .inner
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner());
                                                    st.remote_pd_notify.insert(
                                                        (pid, new_name),
                                                        (npid, nport_hex, orig_name),
                                                    );
                                                }
                                            } else {
                                                state.bindings.insert(
                                                    (pid, new_name),
                                                    PortBinding {
                                                        global_id: gid,
                                                        is_send_once: rx_disp == 18,
                                                    },
                                                );
                                                state
                                                    .remote_services
                                                    .insert(gid, (target_pid, target_svc.clone()));
                                                drop(state);
                                                #[cfg(unix)]
                                                if let Some(transport) = ipc_transport() {
                                                    #[cfg(target_os = "macos")]
                                                    let resolved_task_pid = if orig_name == 0x103 {
                                                        Some(desc_from_pid)
                                                    } else {
                                                        transport
                                                            .lookup_service(&format!(
                                                                "task_port:{desc_from_pid}:{orig_name:#x}"
                                                            ))
                                                            .ok()
                                                            .flatten()
                                                            .and_then(|(_, val)| val.parse::<u32>().ok())
                                                    };
                                                    #[cfg(target_os = "macos")]
                                                    if let Some(tpid) = resolved_task_pid {
                                                        let mut st = hub
                                                            .inner
                                                            .lock()
                                                            .unwrap_or_else(|e| e.into_inner());
                                                        st.task_pids_by_port.insert(gid, tpid);
                                                        st.task_ports_by_pid
                                                            .entry(tpid)
                                                            .or_insert(gid);
                                                        st.remote_services.remove(&gid);
                                                        drop(st);
                                                        let _ = transport.register_service(
                                                            pid,
                                                            &format!("task_port:{pid}:{new_name:#x}"),
                                                            &tpid.to_string(),
                                                        );
                                                    }
                                                    let me_key = format!(
                                                        "mem_entry:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    if let Ok(Some((_, val))) =
                                                        transport.lookup_service(&me_key)
                                                    {
                                                        let parts: Vec<&str> =
                                                            val.splitn(4, ':').collect();
                                                        if parts.len() == 4 {
                                                            let size = parts[0]
                                                                .parse::<u64>()
                                                                .unwrap_or(0);
                                                            let base_offset = parts[1]
                                                                .parse::<u64>()
                                                                .unwrap_or(0);
                                                            let immutable = parts[2] == "1";
                                                            let shm_path = parts[3].to_string();
                                                            let fd = open_cross_process_fd(
                                                                &shm_path, immutable,
                                                            );
                                                            if fd >= 0 && size > 0 {
                                                                let mut st = hub
                                                                    .inner
                                                                    .lock()
                                                                    .unwrap_or_else(|e| {
                                                                        e.into_inner()
                                                                    });
                                                                st.memory_entries.insert(
                                                                    gid,
                                                                    MemoryEntry {
                                                                        fd,
                                                                        owns_fd: true,
                                                                        src_addr: 0,
                                                                        size,
                                                                        base_offset,
                                                                        immutable,
                                                                        shm_path: Some(shm_path),
                                                                        #[cfg(target_os = "macos")]
                                                                        owns_shm_path: false,
                                                                    },
                                                                );
                                                                drop(st);
                                                                let _ = transport.register_service(
                                                                    pid,
                                                                    &format!(
                                                                        "mem_entry:{pid}:{new_name:#x}"
                                                                    ),
                                                                    &val,
                                                                );
                                                            }
                                                        }
                                                    } else if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "iosurf_port:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        if let Ok(surface_id) = val.parse::<u32>() {
                                                            let mut st = hub
                                                                .inner
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            st.iosurface_ports
                                                                .insert(gid, surface_id);
                                                            drop(st);
                                                            let _ = transport.register_service(
                                                                pid,
                                                                &format!(
                                                                    "iosurf_port:{pid}:{new_name:#x}"
                                                                ),
                                                                &val,
                                                            );
                                                        }
                                                    } else if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "fileport:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        let parts: Vec<&str> =
                                                            val.splitn(3, '\t').collect();
                                                        if parts.len() == 3 {
                                                            let kind = if parts[0] == "1" {
                                                                crate::vfs::DescriptorKind::Socket
                                                            } else {
                                                                crate::vfs::DescriptorKind::File
                                                            };
                                                            let guest_path =
                                                                parts[1].as_bytes().to_vec();
                                                            let host_path = parts[2];
                                                            let fd = open_cross_process_fd(
                                                                host_path, false,
                                                            );
                                                            if fd >= 0 {
                                                                let mut st = hub
                                                                    .inner
                                                                    .lock()
                                                                    .unwrap_or_else(|e| {
                                                                        e.into_inner()
                                                                    });
                                                                st.fileports.insert(
                                                                    gid,
                                                                    FileportEntry {
                                                                        host_fd: fd,
                                                                        path: guest_path,
                                                                        kind,
                                                                    },
                                                                );
                                                                drop(st);
                                                                let _ = transport.register_service(
                                                                    pid,
                                                                    &format!(
                                                                        "fileport:{pid}:{new_name:#x}"
                                                                    ),
                                                                    &val,
                                                                );
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            write_u32(&mut bytes, name_off, new_name);
                                            if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                                eprintln!(
                                                    "[mach_hub] relay desc[{idx}] pid={pid} type={desc_type} port {orig_name:#x}->{new_name:#x} disp {orig_disp}->{rx_disp} target={target_pid}:{target_svc}"
                                                );
                                            }
                                        }
                                    }
                                    off += if is_guarded { 16 } else { 12 };
                                }
                                1 | 3 => off += 16, // OOL / OOL_VOLATILE
                                2 => {
                                    // MACH_MSG_OOL_PORTS_DESCRIPTOR (16 bytes)
                                    if off + 16 > bytes.len() {
                                        break;
                                    }
                                    let orig_disp = bytes[off + 10];
                                    let rx_disp = match orig_disp {
                                        21 | 18 => 18u8,
                                        20 | 17 | 19 => 17u8,
                                        16 => 16u8,
                                        other => other,
                                    };
                                    bytes[off + 10] = rx_disp;
                                    if let Some(seg) = ool_segments
                                        .iter_mut()
                                        .find(|s| s.descriptor_address_offset == off)
                                    {
                                        let count = seg.data.len() / 4;
                                        for pi in 0..count {
                                            let p_off = pi * 4;
                                            let orig_name = u32::from_le_bytes([
                                                seg.data[p_off],
                                                seg.data[p_off + 1],
                                                seg.data[p_off + 2],
                                                seg.data[p_off + 3],
                                            ]);
                                            if orig_name == 0 {
                                                continue;
                                            }
                                            let new_name = if rx_disp == 16 {
                                                owner.ports.allocate_receive().unwrap_or(0)
                                            } else {
                                                owner.ports.construct_send().unwrap_or(0)
                                            };
                                            if new_name == 0 {
                                                continue;
                                            }
                                            let gid = hub.alloc_global_id();
                                            let (target_pid, target_svc) = if rx_disp == 16 {
                                                if let Some(transport) = ipc_transport() {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    let _ = transport.register_service(
                                                        pid,
                                                        &key,
                                                        &format!("{new_name:#x}"),
                                                    );
                                                }
                                                (pid, format!("port:{new_name:#x}"))
                                            } else {
                                                let moved = ipc_transport().and_then(|t| {
                                                    let key = format!(
                                                        "port_owner:{desc_from_pid}:{orig_name:#x}"
                                                    );
                                                    t.lookup_service(&key).ok().flatten()
                                                });
                                                if let Some((owner_pid, owner_port_hex)) = moved {
                                                    (owner_pid, format!("port:{owner_port_hex}"))
                                                } else {
                                                    (desc_from_pid, format!("port:{orig_name:#x}"))
                                                }
                                            };
                                            {
                                                let mut state = hub
                                                    .inner
                                                    .lock()
                                                    .unwrap_or_else(|e| e.into_inner());
                                                state.ports.insert(
                                                    gid,
                                                    PortObject {
                                                        owner_pid: target_pid,
                                                        owner_port: if rx_disp == 16 {
                                                            new_name
                                                        } else {
                                                            orig_name
                                                        },
                                                        send_holders: if rx_disp == 16 {
                                                            Vec::new()
                                                        } else {
                                                            vec![(pid, new_name)]
                                                        },
                                                        port_destroyed_notify: None,
                                                    },
                                                );
                                                if rx_disp != 16 {
                                                    state.bindings.insert(
                                                        (pid, new_name),
                                                        PortBinding {
                                                            global_id: gid,
                                                            is_send_once: rx_disp == 18,
                                                        },
                                                    );
                                                    state
                                                        .remote_services
                                                        .insert(gid, (target_pid, target_svc));
                                                }
                                            }
                                            #[cfg(unix)]
                                            if rx_disp != 16 {
                                                if let Some(transport) = ipc_transport() {
                                                    if let Ok(Some((_, val))) = transport
                                                        .lookup_service(&format!(
                                                            "iosurf_port:{desc_from_pid}:{orig_name:#x}"
                                                        ))
                                                    {
                                                        if let Ok(surface_id) = val.parse::<u32>() {
                                                            let mut st = hub
                                                                .inner
                                                                .lock()
                                                                .unwrap_or_else(|e| e.into_inner());
                                                            st.iosurface_ports
                                                                .insert(gid, surface_id);
                                                            drop(st);
                                                            let _ = transport.register_service(
                                                                pid,
                                                                &format!(
                                                                    "iosurf_port:{pid}:{new_name:#x}"
                                                                ),
                                                                &val,
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            seg.data[p_off..p_off + 4]
                                                .copy_from_slice(&new_name.to_le_bytes());
                                        }
                                    }
                                    off += 16;
                                }
                                _ => break,
                            }
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if bytes.len() >= 24 && std::env::var_os("HM_TRACE_CARENDER").is_some() {
                        let mid = read_u32(&bytes, 20);
                        if (0x9c00..=0x9dff).contains(&mid) {
                            let ret = if bytes.len() >= 36 {
                                read_u32(&bytes, 32) as i32
                            } else {
                                0
                            };
                            eprintln!(
                                "[ca_trace] RECV pid={pid} from={} svc={} dest={dest_port:#x} id={mid:#x} len={} ool={} ret={ret}",
                                msg.from_pid,
                                msg.service,
                                bytes.len(),
                                ool_segments.len()
                            );
                        }
                    }
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        let msg_id = if bytes.len() >= 24 {
                            read_u32(&bytes, 20)
                        } else {
                            0
                        };
                        let bits = if bytes.len() >= 4 {
                            read_u32(&bytes, 0)
                        } else {
                            0
                        };
                        let loc = if bytes.len() >= 16 {
                            read_u32(&bytes, 12)
                        } else {
                            0
                        };
                        eprintln!(
                            "[mach_hub] relay recv pid={pid} from={} svc={} dest={dest_port:#x} bits={bits:#x} loc={loc:#x} msg_id={msg_id:#x} len={}",
                            msg.from_pid,
                            msg.service,
                            bytes.len()
                        );
                        if bytes.len() > 24 {
                            let preview: String = bytes[24..]
                                .iter()
                                .map(|&b| if (0x20..0x7f).contains(&b) { b as char } else { '.' })
                                .collect();
                            let err_note = bytes
                                .windows(6)
                                .position(|w| w == b"error\0")
                                .and_then(|pos| {
                                    let val_off = (pos + 6 + 3) & !3;
                                    // 4-byte XPC type tag + 8-byte i64 value
                                    if val_off + 12 <= bytes.len() {
                                        let v = i64::from_le_bytes(
                                            bytes[val_off + 4..val_off + 12].try_into().ok()?,
                                        );
                                        Some(format!(" [xpc_error={v}]"))
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or_default();
                            let mut xpc_fields = String::new();
                            if msg_id == 0x4000_0324 || msg_id == 0x4000_0325 {
                                if let Some(payload) = MachHub::extract_xpc_payload(&bytes, (bits & 0x8000_0000) != 0) {
                                    if let Some(root) = crate::xpc::XpcDecoder::parse_root(payload) {
                                        let h = crate::xpc::XpcDecoder::dictionary_get(root, b"handle")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let t = crate::xpc::XpcDecoder::dictionary_get(root, b"type")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let f = crate::xpc::XpcDecoder::dictionary_get(root, b"flags")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let lh = crate::xpc::XpcDecoder::dictionary_get(root, b"lookup-handle")
                                            .and_then(|v| crate::xpc::XpcDecoder::uint64(v).or_else(|| crate::xpc::XpcDecoder::integer(v).map(|x| x as u64)));
                                        let nm = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
                                            .and_then(crate::xpc::XpcDecoder::string)
                                            .unwrap_or("?");
                                        xpc_fields = format!(" [xpc name={nm} handle={h:?} type={t:?} flags={f:#x?} lh={lh:?}]");
                                    }
                                }
                            }
                            eprintln!("[mach_hub] relay body: {preview}{err_note}{xpc_fields}");
                        }
                    }
                    let pushed = owner.vpm_inbox.push(DeliveredMessage {
                        dest_port,
                        bytes,
                        ool_segments,
                        auxiliary: Vec::new(),
                        sender_pid: msg.from_pid,
                        sender_uid: 0,
                        sender_tid: 1,
                    });
                    if pushed {
                        owner
                            .workqueue
                            .machport_message_arrived(&owner.ports, dest_port);
                        owner.xpc.notify();
                    }
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[mach_hub] relay pushed pid={pid} dest={dest_port:#x} ok={pushed}"
                        );
                    }
                }
            }
        })
        .ok()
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

    fn alloc_global_id(&self) -> GlobalPortId {
        GlobalPortId(self.next_port_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Register a live virtual `Process` by its Darwin PID so other virtual
    /// processes can route Mach messages directly to it.
    ///
    /// # Safety
    /// `process` must be null or point to a valid, pinned `Process` whose lifetime
    /// exceeds its registration until `unregister_process` or `detach_process_for_exec`.
    pub unsafe fn register_process(&self, process: *const Process) {
        if process.is_null() {
            return;
        }
        let pid = (*process).pid;
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.processes.insert(pid, process as usize);
    }

    /// Detach a virtual `Process` pointer prior to `Process::drop` during an in-place
    /// `POSIX_SPAWN_SETEXEC` / `execve` replacement, preserving all Mach ports and
    /// service registrations while ensuring no peer dereferences the old `Process`.
    pub fn detach_process_for_exec(&self, pid: u32) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = state.processes.get_mut(&pid) {
            *slot = 0;
        }
    }

    /// Returns true when `(pid, local_port)` is a private reply port previously
    /// sent to a peer (`last_reply_context` present) whose peer has already
    /// consumed/destroyed its send-once right (`send_holders.is_empty()`),
    /// meaning no peer can ever deliver a reply on this port.
    pub fn is_orphaned_reply_port(&self, pid: u32, local_port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, local_port)) else {
            return false;
        };
        let Some(obj) = state.ports.get(&binding.global_id) else {
            return false;
        };
        obj.owner_pid == pid
            && obj.owner_port == local_port
            && obj.send_holders.is_empty()
            && state.last_reply_context.contains_key(&(pid, local_port))
    }

    /// Returns true when `(pid, local_port)` has never been bound into
    /// `MachHub` (no cross-process peer holds a send/send-once right to it).
    pub fn is_local_only_port(&self, pid: u32, local_port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !state.bindings.contains_key(&(pid, local_port))
    }

    /// Describe who owns or holds send/send-once rights to `(pid, local_port)` for
    /// non-intrusive Simulator IPC wait diagnostics.
    pub fn describe_port_target(&self, pid: u32, local_port: u32) -> String {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, local_port)) else {
            return "local-only".into();
        };
        let gid = binding.global_id;
        let Some(obj) = state.ports.get(&gid) else {
            return format!("gid={} unmapped", gid.0);
        };
        let mut peers = Vec::new();
        for &(hpid, hport) in &obj.send_holders {
            if hpid == pid {
                peers.push(format!("self@0x{hport:x}"));
            } else {
                let exe = crate::darwin::vpm_proc::executable_of(hpid);
                peers.push(format!("peer={hpid}({exe})@0x{hport:x}"));
            }
        }
        let mut svc_suffix = String::new();
        if let Some(svc) = state
            .port_lookup_names
            .get(&gid)
            .or_else(|| state.pending_lookups.get(&gid))
        {
            svc_suffix = format!(" svc={svc}");
        }
        let mut ctx_suffix = String::new();
        if let Some(&ctx) = state.last_reply_context.get(&(pid, local_port)) {
            let dst_exe = crate::darwin::vpm_proc::executable_of(ctx.dest_pid);
            let short_dst = dst_exe.rsplit('/').next().unwrap_or(&dst_exe);
            let svc = state
                .port_lookup_names
                .get(&ctx.dest_global_id)
                .or_else(|| state.pending_lookups.get(&ctx.dest_global_id))
                .map(String::as_str)
                .unwrap_or("?");
            ctx_suffix = format!(
                " last=to={}({short_dst})@0x{:x}/svc={svc}/id=0x{:x}",
                ctx.dest_pid, ctx.dest_local_port, ctx.msg_id
            );
        }
        format!(
            "gid={} owner={}@0x{:x} holders=[{}]{svc_suffix}{ctx_suffix}",
            gid.0,
            obj.owner_pid,
            obj.owner_port,
            peers.join(",")
        )
    }

    /// Compact per-entry listing of messages queued in `launchd` (`pid=1`) with resolved
    /// service names so `hilog` never truncates them.
    pub fn debug_launchd_inbox_lines(&self, limit: usize) -> Vec<String> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&proc_addr) = state.processes.get(&1) else {
            return Vec::new();
        };
        if proc_addr == 0 {
            return Vec::new();
        }
        let proc_ref = unsafe { &*(proc_addr as *const Process) };
        let ordered = {
            let inner = proc_ref.vpm_inbox.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut items: Vec<(u64, u32, u32, u32)> = inner
                .buckets
                .values()
                .flat_map(|q| {
                    q.iter().map(|(seq, m)| {
                        let id = if m.bytes.len() >= 24 {
                            read_u32(&m.bytes, 20)
                        } else {
                            0
                        };
                        (*seq, m.dest_port, m.sender_pid, id)
                    })
                })
                .collect();
            items.sort_by_key(|(seq, _, _, _)| *seq);
            items.truncate(limit);
            items
        };
        let mut lines = Vec::new();
        for (_, dest_port, sender_pid, id) in ordered {
            let gid = state
                .bindings
                .get(&(1, dest_port))
                .map(|b| b.global_id)
                .unwrap_or(GlobalPortId(0));
            let svc = state
                .port_lookup_names
                .get(&gid)
                .map(String::as_str)
                .or_else(|| {
                    state
                        .services
                        .iter()
                        .find(|(_, &g)| g == gid)
                        .map(|(k, _)| k.as_str())
                })
                .unwrap_or("?");
            let exe = crate::darwin::vpm_proc::executable_of(sender_pid);
            let short_exe = exe.rsplit('/').next().unwrap_or(&exe);
            lines.push(format!(
                "port=0x{:x} gid={} svc={svc} id=0x{id:x} from={}({short_exe})",
                dest_port, gid.0, sender_pid
            ));
        }
        lines
    }

    /// Compact diagnostic snapshot of a peer process's VPM inbox and kevent state.
    pub fn debug_process_ipc_state(&self, target_pid: u32) -> (String, String) {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&proc_addr) = state.processes.get(&target_pid) else {
            return (format!("pid={target_pid} not-registered"), String::new());
        };
        if proc_addr == 0 {
            return (format!("pid={target_pid} detached-for-exec"), String::new());
        }
        let proc_ref = unsafe { &*(proc_addr as *const Process) };
        let inbox = proc_ref.vpm_inbox.debug_summary();
        let kq = proc_ref.workqueue.debug_summary(proc_ref);
        let mut port_names = String::new();
        if target_pid == 1 {
            let mut seen = Vec::new();
            for item in proc_ref.vpm_inbox.peek_ports_and_senders(8) {
                if seen.contains(&item.0) {
                    continue;
                }
                seen.push(item.0);
                let gid = state
                    .bindings
                    .get(&(target_pid, item.0))
                    .map(|b| b.global_id)
                    .unwrap_or(GlobalPortId(0));
                let svc = state
                    .services
                    .iter()
                    .find(|(_, &g)| g == gid)
                    .map(|(k, _)| k.as_str())
                    .unwrap_or("?");
                let exe = crate::darwin::vpm_proc::executable_of(item.1);
                if !port_names.is_empty() {
                    port_names.push(',');
                }
                port_names.push_str(&format!("0x{:x}=gid{}({svc},from={}={exe})", item.0, gid.0, item.1));
            }
        }
        (
            format!("pid={target_pid} inbox=({inbox}) ports=[{port_names}]"),
            format!("pid={target_pid} kq=({kq})"),
        )
    }

    /// Arm or clear a hub-level `MACH_NOTIFY_PORT_DESTROYED` (69) notification on
    /// `target_port` (owned by `process`). Survives `MACH_MSG_TYPE_MOVE_RECEIVE` so
    /// when a daemon that checked in a `MachServices` port exits, `launchd` receives
    /// the receive right back intact instead of destroying the service port.
    ///
    /// Returns `Some(previous_notify_port)` if a previous hub-level notification was
    /// replaced (expressed as a fresh external `SEND_ONCE` right in `process`), or
    /// `None` if no hub-level notification was previously armed.
    pub fn set_port_destroyed_notify(
        &self,
        process: &Process,
        target_port: u32,
        notify_port: u32,
        want_previous: bool,
    ) -> Option<u32> {
        if target_port == 0 || target_port == u32::MAX || !process.ports.has_receive(target_port) {
            return None;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        let Ok(target_gid) = self.ensure_global_port_locked(&mut state, process, target_port) else {
            return None;
        };
        let new_notify_gid = if notify_port == 0 || notify_port == u32::MAX {
            None
        } else {
            self.ensure_global_port_locked(&mut state, process, notify_port)
                .ok()
        };
        let prev_gid = state
            .ports
            .get_mut(&target_gid)
            .and_then(|obj| std::mem::replace(&mut obj.port_destroyed_notify, new_notify_gid));
        if !want_previous {
            return None;
        }
        let prev_gid = prev_gid?;
        if !state.ports.contains_key(&prev_gid) {
            return None;
        }
        let prev_so = process.ports.allocate_external_send_once()?;
        if let Some(prev_obj) = state.ports.get_mut(&prev_gid) {
            prev_obj.send_holders.push((process.pid, prev_so));
        }
        state.bindings.insert(
            (process.pid, prev_so),
            PortBinding {
                global_id: prev_gid,
                is_send_once: true,
            },
        );
        Some(prev_so)
    }

    /// Return whether `(pid, port)` has a live hub-level `MACH_NOTIFY_PORT_DESTROYED` (69)
    /// notification armed (even if armed by a prior owner before `MOVE_RECEIVE`).
    pub fn has_port_destroyed_notify(&self, pid: u32, port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if state.remote_pd_notify.contains_key(&(pid, port)) {
            return true;
        }
        let Some(binding) = state.bindings.get(&(pid, port)) else {
            return false;
        };
        let Some(obj) = state.ports.get(&binding.global_id) else {
            return false;
        };
        obj.port_destroyed_notify
            .is_some_and(|ngid| state.ports.contains_key(&ngid))
    }

    /// Allocate a receive right in `receiver` for `global_id`, or upgrade an
    /// existing non-send-once `SEND` right that `receiver` already holds for
    /// `global_id` in-place to `RECEIVE | SEND` (matching XNU `ipc_right_copyout`
    /// so `launchd` gets back the exact original port name on `PORT_DESTROYED`).
    fn allocate_or_upgrade_receive_locked(
        state: &mut HubState,
        global_id: GlobalPortId,
        receiver: &Process,
    ) -> Option<u32> {
        let existing_send = state.ports.get(&global_id).and_then(|obj| {
            obj.send_holders
                .iter()
                .find(|&&(p, n)| {
                    p == receiver.pid
                        && state
                            .bindings
                            .get(&(p, n))
                            .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                        && receiver.ports.has_send(n)
                        && !receiver.ports.has_receive(n)
                })
                .map(|&(_, n)| n)
        });
        if let Some(existing) = existing_send {
            if receiver.ports.grant_receive_on_existing_send(existing) {
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.send_holders
                        .retain(|&(p, n)| !(p == receiver.pid && n == existing));
                }
                state.bindings.insert(
                    (receiver.pid, existing),
                    PortBinding {
                        global_id,
                        is_send_once: false,
                    },
                );
                return Some(existing);
            }
        }
        let new_recv = receiver.ports.allocate_receive()?;
        crate::darwin::iokit_sim::remove_port(receiver.pid, new_recv);
        state.bindings.insert(
            (receiver.pid, new_recv),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(new_recv)
    }

    fn enqueue_port_destroyed_notification(
        notifier_addr: usize,
        notify_port: u32,
        moved_recv_port: u32,
    ) {
        if notifier_addr == 0 || notify_port == 0 || moved_recv_port == 0 {
            return;
        }
        let notifier = unsafe { &*(notifier_addr as *const Process) };
        if !notifier.ports.has_receive(notify_port) {
            return;
        }
        // XNU mach_port_destroyed_notification_t (LP64, 40 bytes):
        //   0..24:  mach_msg_header_t (bits=COMPLEX | (MOVE_SEND_ONCE<<8), size=40, local=notify_port, id=69)
        //   24..28: mach_msg_body_t (msgh_descriptor_count=1)
        //   28..40: mach_msg_port_descriptor_t (name=moved_recv_port, disposition=MOVE_RECEIVE(16), type=0)
        let mut msg = vec![0u8; 40];
        write_u32(
            &mut msg,
            0,
            MACH_MSGH_BITS_COMPLEX | (MACH_MSG_TYPE_MOVE_SEND_ONCE << 8),
        );
        write_u32(&mut msg, 4, 40);
        write_u32(&mut msg, 8, 0);
        write_u32(&mut msg, 12, notify_port);
        write_u32(&mut msg, 16, 0);
        write_u32(&mut msg, 20, 69);
        write_u32(&mut msg, 24, 1);
        write_u32(&mut msg, 28, moved_recv_port);
        msg[38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
        msg[39] = MACH_MSG_PORT_DESCRIPTOR;
        if notifier.vpm_inbox.push(DeliveredMessage {
            dest_port: notify_port,
            bytes: msg,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        }) {
            notifier.workqueue.machport_message_arrived(&notifier.ports, notify_port);
            notifier.workqueue.dispatch_manager_message_arrived();
            notifier.xpc.notify();
        }
    }

    /// Unregister a virtual `Process` on exit/drop, returning any ports armed
    /// with `MACH_NOTIFY_PORT_DESTROYED` (69) back to their notifier (e.g.
    /// `launchd`), removing remaining services, firing `MACH_NOTIFY_DEAD_NAME`
    /// (72) on peer send rights, and releasing cross-process bindings.
    pub fn unregister_process(&self, pid: u32) {
        self.native_notifyd.unregister_pid(pid);
        crate::iosurface::table().cleanup_process(pid, None);
        crate::darwin::iokit_sim::cleanup_process(pid);
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let dying_proc_ptr = state.processes.remove(&pid).unwrap_or(0);
        if let Some(tport_gid) = state.task_ports_by_pid.remove(&pid) {
            state.task_pids_by_port.remove(&tport_gid);
        }
        let owned_ids: Vec<GlobalPortId> = state
            .ports
            .iter()
            .filter_map(|(id, obj)| (obj.owner_pid == pid).then_some(*id))
            .collect();

        let mut destroyed_ids: Vec<GlobalPortId> = Vec::new();
        let mut pd_notifications: Vec<(usize, u32, u32)> = Vec::new();
        let mut rescued_wakes: Vec<(usize, u32)> = Vec::new();

        for id in owned_ids {
            let rescue_target = state.ports.get(&id).and_then(|obj| {
                let notify_gid = obj.port_destroyed_notify?;
                if notify_gid == id {
                    return None;
                }
                let notify_obj = state.ports.get(&notify_gid)?;
                if notify_obj.owner_pid == 0
                    || notify_obj.owner_pid == pid
                    || notify_obj.owner_port == 0
                {
                    return None;
                }
                let &notifier_addr = state.processes.get(&notify_obj.owner_pid)?;
                (notifier_addr != 0).then_some((
                    notify_obj.owner_pid,
                    notify_obj.owner_port,
                    notifier_addr,
                    obj.owner_port,
                ))
            });

            if let Some((notifier_pid, notify_port, notifier_addr, old_port)) = rescue_target {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if let Some(obj) = state.ports.get_mut(&id) {
                    obj.port_destroyed_notify = None;
                }
                if let Some(new_recv) =
                    Self::allocate_or_upgrade_receive_locked(&mut state, id, notifier)
                {
                    state.bindings.remove(&(pid, old_port));
                    if let Some(obj) = state.ports.get_mut(&id) {
                        obj.owner_pid = notifier_pid;
                        obj.owner_port = new_recv;
                        obj.send_holders.retain(|&(p, _)| p != pid);
                    }
                    if dying_proc_ptr != 0 {
                        let dying_proc = unsafe { &*(dying_proc_ptr as *const Process) };
                        let drained = dying_proc.vpm_inbox.drain_for_port(old_port);
                        let had_queued = !drained.is_empty();
                        for mut queued in drained {
                            self.retranslate_queued_message_locked(
                                &mut state,
                                dying_proc,
                                notifier,
                                &mut queued,
                                new_recv,
                            );
                            let _ = notifier.vpm_inbox.push(queued);
                        }
                        if had_queued {
                            rescued_wakes.push((notifier_addr, new_recv));
                        }
                    }
                    pd_notifications.push((notifier_addr, notify_port, new_recv));
                    continue;
                }
            }
            destroyed_ids.push(id);
        }

        let destroyed_set: HashSet<GlobalPortId> = destroyed_ids.iter().copied().collect();
        state.services.retain(|_, id| !destroyed_set.contains(id));
        state
            .host_special_ports
            .retain(|_, id| !destroyed_set.contains(id));
        for id in &destroyed_ids {
            state.pending_lookups.remove(id);
            state.port_lookup_names.remove(id);
        }
        state.process_roles.remove(&pid);
        if state.system_status_pid == pid {
            state.system_status_pid = 0;
        }
        if state.springboard_pid == pid {
            state.springboard_pid = 0;
        }
        if state.posterboard_pid == pid {
            state.posterboard_pid = 0;
        }
        state.last_reply_context.retain(|&(p, _), ctx| {
            p != pid && ctx.dest_pid != pid && !destroyed_set.contains(&ctx.dest_global_id)
        });

        // Also collect any unused cross-process SEND_ONCE rights held by `pid` so
        // waiting callers receive `MACH_NOTIFY_SEND_ONCE` (71) instead of hanging.
        let mut released = HashSet::new();
        let mut send_once_notifications: Vec<(usize, u32)> = Vec::new();
        for (&(holder_pid, _), binding) in &state.bindings {
            if holder_pid == pid && !binding.is_send_once && !destroyed_set.contains(&binding.global_id) {
                released.insert(binding.global_id);
            }
            if holder_pid == pid
                && binding.is_send_once
                && !destroyed_set.contains(&binding.global_id)
            {
                if let Some(obj) = state.ports.get(&binding.global_id) {
                    if obj.owner_pid != 0 && obj.owner_pid != pid && obj.owner_port != 0 {
                        if let Some(&owner_addr) = state.processes.get(&obj.owner_pid) {
                            if owner_addr != 0 {
                                send_once_notifications.push((owner_addr, obj.owner_port));
                            }
                        }
                    }
                }
            }
        }

        // Notify live peers holding send rights to any truly destroyed port owned by `pid`
        // (`MACH_NOTIFY_DEAD_NAME = 72` for `launchd` / `runningboardd` / `libxpc` / `backboardd`!).
        let mut dead_notifications: Vec<(usize, u32, u32)> = Vec::new();
        for id in &destroyed_ids {
            if let Some(obj) = state.ports.remove(id) {
                for (holder_pid, holder_port) in obj.send_holders {
                    if holder_pid != pid {
                        if let Some(&proc_addr) = state.processes.get(&holder_pid) {
                            if proc_addr != 0 {
                                dead_notifications.push((proc_addr, holder_port, pid));
                            }
                        }
                    }
                }
            }
        }
        for (notifier_addr, notify_port, new_recv) in pd_notifications {
            static PORT_DESTROYED_LOG_COUNT: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            if notifier_addr != 0 {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if notifier.pid == 1 && PORT_DESTROYED_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 32
                {
                    crate::darwin::xpc::console_line(
                        notifier,
                        format_args!(
                            "SimPortDestroyed: dead_pid={pid} -> notifier=1 notify_port=0x{notify_port:x} recv_port=0x{new_recv:x}"
                        ),
                    );
                }
            }
            Self::enqueue_port_destroyed_notification(notifier_addr, notify_port, new_recv);
        }
        for (notifier_addr, new_recv) in rescued_wakes {
            let notifier = unsafe { &*(notifier_addr as *const Process) };
            notifier.workqueue.machport_message_arrived(&notifier.ports, new_recv);
            notifier.workqueue.dispatch_manager_message_arrived();
            notifier.xpc.notify();
        }
        for (proc_addr, dead_port, _dead_pid) in dead_notifications {
            let holder = unsafe { &*(proc_addr as *const Process) };
            if let Some(notify_port) = holder.ports.mark_remote_dead(dead_port) {
                let mut msg = vec![0u8; 36];
                // mach_dead_name_notification_t: local bits=0x1200 (SEND_ONCE<<8), size=36, local=notify_port, id=72
                write_u32(&mut msg, 0, 0x1200);
                write_u32(&mut msg, 4, 36);
                write_u32(&mut msg, 8, 0);
                write_u32(&mut msg, 12, notify_port);
                write_u32(&mut msg, 16, 0);
                write_u32(&mut msg, 20, 72);
                msg[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]); // NDR
                write_u32(&mut msg, 32, dead_port);
                let _ = holder.vpm_inbox.push(DeliveredMessage {
                    dest_port: notify_port,
                    bytes: msg,
                    ool_segments: Vec::new(),
                    auxiliary: Vec::new(),
                    sender_pid: 0,
                    sender_uid: 0,
                    sender_tid: 0,
                });
                holder.workqueue.machport_message_arrived(&holder.ports, notify_port);
                holder.workqueue.dispatch_manager_message_arrived();
                holder.xpc.notify();
            }
        }
        for (owner_addr, owner_port) in send_once_notifications {
            Self::enqueue_send_once_notification(owner_addr, owner_port);
        }

        state.bindings.retain(|(p, _), binding| {
            *p != pid && !destroyed_set.contains(&binding.global_id)
        });
        for obj in state.ports.values_mut() {
            obj.send_holders.retain(|(p, _)| *p != pid);
        }
        for gid in released {
            Self::check_owner_no_senders(&state, gid);
        }
        let orphan_kobjects: Vec<GlobalPortId> = state
            .ports
            .iter()
            .filter_map(|(id, obj)| {
                (obj.owner_pid == 0 && obj.send_holders.is_empty()).then_some(*id)
            })
            .collect();
        let mut released_surfaces: Vec<u32> = Vec::new();
        for id in orphan_kobjects {
            state.ports.remove(&id);
            state.fileports.remove(&id);
            state.memory_entries.remove(&id);
            state.parked_ports.remove(&id);
            state.native_port_kinds.remove(&id);
            state.parked_client_event_ports.remove(&id);
            state.parked_services.retain(|_, v| *v != id);
            if let Some(surf_id) = state.iosurface_ports.remove(&id) {
                released_surfaces.push(surf_id);
            }
            if let Some(sem) = state.semaphores.remove(&id) {
                sem.destroy();
            }
        }
        drop(state);
        for surf_id in released_surfaces {
            crate::iosurface::table().release_global(surf_id);
        }
        self.service_ready.notify_all();
    }

    fn enqueue_send_once_notification(owner_addr: usize, owner_port: u32) {
        if owner_addr == 0 || owner_port == 0 {
            return;
        }
        let owner = unsafe { &*(owner_addr as *const Process) };
        if !owner.ports.has_receive(owner_port) {
            return;
        }
        let mut msg = vec![0u8; 24];
        // mach_send_once_notification_t: bare 24-byte header, local bits=0x1200 (MOVE_SEND_ONCE<<8), local=owner_port, id=71
        write_u32(&mut msg, 0, 0x1200);
        write_u32(&mut msg, 4, 24);
        write_u32(&mut msg, 8, 0);
        write_u32(&mut msg, 12, owner_port);
        write_u32(&mut msg, 16, 0);
        write_u32(&mut msg, 20, 71);
        if owner.vpm_inbox.push(DeliveredMessage {
            dest_port: owner_port,
            bytes: msg,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        }) {
            owner.workqueue.machport_message_arrived(&owner.ports, owner_port);
            owner.xpc.notify();
        }
    }

    // SEND_ONCE rights are independent of the ordinary send rights counted by
    // MACH_PORT_RECEIVE_STATUS and MACH_NOTIFY_NO_SENDERS.
    fn has_remote_senders(state: &HubState, owner: &Process, port: u32) -> bool {
        let Some(binding) = state.bindings.get(&(owner.pid, port)) else {
            return false;
        };
        state.ports.get(&binding.global_id).is_some_and(|obj| {
            obj.send_holders.iter().any(|&(pid, name)| {
                pid != owner.pid && state.bindings.get(&(pid, name)).is_some_and(|right| {
                    !right.is_send_once && right.global_id == binding.global_id
                })
            })
        })
    }

    pub(crate) fn has_senders(&self, owner: &Process, port: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        owner.ports.has_send(port) || Self::has_remote_senders(&state, owner, port)
    }

    fn check_no_senders_locked(state: &HubState, owner: &Process, port: u32, sync: u32) {
        let Some((id, notify)) = owner.ports.notification_info(port) else { return };
        if id != MachNotifyId::NoSenders as u32
            || owner.ports.has_send(port)
            || Self::has_remote_senders(state, owner, port)
            || ipc_transport().is_some()
        {
            return;
        }
        let count = owner.ports.mscount(port).unwrap_or(0);
        if count >= sync && owner.ports.take_no_senders(port, notify) {
            crate::darwin::xpc::enqueue_kernel_notification(owner, notify, id, Some(count));
        }
    }

    pub(crate) fn check_no_senders(&self, owner: &Process, port: u32, sync: u32) {
        if !matches!(owner.ports.notification_info(port),
            Some((id, _)) if id == MachNotifyId::NoSenders as u32)
        {
            return;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::check_no_senders_locked(&state, owner, port, sync);
    }

    fn check_owner_no_senders(state: &HubState, gid: GlobalPortId) {
        let Some(obj) = state.ports.get(&gid) else { return };
        let Some(&addr) = state.processes.get(&obj.owner_pid) else { return };
        if addr != 0 {
            // Registration pins the process while the hub lock is held.
            let owner = unsafe { &*(addr as *const Process) };
            if owner.ports.has_receive(obj.owner_port) {
                Self::check_no_senders_locked(state, owner, obj.owner_port, 0);
            }
        }
    }

    /// Clean up stale `MachHub` send/binding entries when a process releases its
    /// last right on `port` so recycled `PortTable` names never collide with old
    /// `iokit_sim` or XPC bindings.
    pub fn unbind_deallocated_port(&self, pid: u32, port: u32) {
        if port == 0 || port == u32::MAX {
            return;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, port)).copied() else {
            return;
        };
        let mut notify_target = None;
        if let Some(obj) = state.ports.get_mut(&binding.global_id) {
            if obj.owner_pid == pid && obj.owner_port == port {
                return;
            }
            obj.send_holders.retain(|&(p, n)| !(p == pid && n == port));
            if binding.is_send_once && obj.owner_pid != 0 && obj.owner_port != 0 {
                notify_target = Some((obj.owner_pid, obj.owner_port));
            }
        }
        state.bindings.remove(&(pid, port));
        if !binding.is_send_once {
            Self::check_owner_no_senders(&state, binding.global_id);
        }
        if let Some((owner_pid, owner_port)) = notify_target {
            if let Some(&owner_addr) = state.processes.get(&owner_pid) {
                if owner_addr != 0 {
                    Self::enqueue_send_once_notification(owner_addr, owner_port);
                }
            }
        }
    }

    /// Release an unused cross-process `SEND_ONCE` right `(process.pid, name)` and
    /// deliver `MACH_NOTIFY_SEND_ONCE` (71) to the peer receive owner.
    pub fn drop_external_send_once(&self, process: &Process, name: u32) -> Option<u32> {
        if name == 0 || name == u32::MAX {
            return None;
        }
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let binding = state.bindings.get(&(process.pid, name)).copied()?;
            if !binding.is_send_once {
                return None;
            }
            state.bindings.remove(&(process.pid, name));
            let mut owner_target = None;
            if let Some(obj) = state.ports.get_mut(&binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == process.pid && n == name));
                if obj.owner_pid != 0 && obj.owner_port != 0 {
                    owner_target = Some((obj.owner_pid, obj.owner_port));
                }
            }
            if let Some((owner_pid, owner_port)) = owner_target {
                if let Some(&owner_addr) = state.processes.get(&owner_pid) {
                    if owner_addr != 0 {
                        Self::enqueue_send_once_notification(owner_addr, owner_port);
                    }
                }
            }
        }
        let _ = process.ports.deallocate(name);
        Some(0)
    }

    /// Handle teardown of a single receive port `(pid, port)` (`mach_port_destruct` /
    /// `mach_port_destroy` / `mach_port_mod_refs(MACH_PORT_RIGHT_RECEIVE, -1)`).
    ///
    /// If `MACH_NOTIFY_PORT_DESTROYED` (69) is armed on this port pointing to a live
    /// notifier, rescues the port by transferring its receive right to the notifier
    /// (preserving `GlobalPortId`, service bindings, queued messages, and all client
    /// send rights) and returns `true`. Otherwise destroys the port, fires
    /// `MACH_NOTIFY_DEAD_NAME` (72) and `MACH_NOTIFY_SEND_ONCE` (71), and returns
    /// `false`.
    pub fn notify_receive_port_destroyed(
        &self,
        pid: u32,
        port: u32,
        keep_caller_send: bool,
    ) -> bool {
        if port == 0 || port == u32::MAX {
            return false;
        }
        let mut dead_notifications: Vec<(usize, u32, u32)> = Vec::new();
        let mut send_once_notifications: Vec<(usize, u32)> = Vec::new();
        {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((notifier_pid, notify_port_hex, orig_port)) =
                state.remote_pd_notify.remove(&(pid, port))
            {
                drop(state);
                if let Some(transport) = ipc_transport() {
                    let svc = format!("pd_rescue:{notify_port_hex}:{orig_port:#x}");
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[mach_hub] remote pd_rescue send from={pid}:{port:#x} to={notifier_pid} {svc}"
                        );
                    }
                    let _ = transport.send_mach_msg(0, notifier_pid, &svc, 69, Vec::new());
                }
                return true;
            }
            let Some(binding) = state.bindings.get(&(pid, port)).copied() else {
                return false;
            };
            let is_owner = state
                .ports
                .get(&binding.global_id)
                .is_some_and(|obj| obj.owner_pid == pid && obj.owner_port == port);
            if !is_owner {
                return false;
            }
            let owner_proc_ptr = state.processes.get(&pid).copied().unwrap_or(0);
            let gid = binding.global_id;

            let rescue_target = state.ports.get(&gid).and_then(|obj| {
                let notify_gid = obj.port_destroyed_notify?;
                if notify_gid == gid {
                    return None;
                }
                let notify_obj = state.ports.get(&notify_gid)?;
                if notify_obj.owner_pid == 0 || notify_obj.owner_port == 0 {
                    return None;
                }
                let &notifier_addr = state.processes.get(&notify_obj.owner_pid)?;
                (notifier_addr != 0).then_some((
                    notify_obj.owner_pid,
                    notify_obj.owner_port,
                    notifier_addr,
                ))
            });

            if let Some((notifier_pid, notify_port, notifier_addr)) = rescue_target {
                let notifier = unsafe { &*(notifier_addr as *const Process) };
                if let Some(obj) = state.ports.get_mut(&gid) {
                    obj.port_destroyed_notify = None;
                }
                if let Some(new_recv) =
                    Self::allocate_or_upgrade_receive_locked(&mut state, gid, notifier)
                {
                    if !keep_caller_send {
                        state.bindings.remove(&(pid, port));
                    }
                    if let Some(obj) = state.ports.get_mut(&gid) {
                        obj.owner_pid = notifier_pid;
                        obj.owner_port = new_recv;
                        if keep_caller_send
                            && notifier_pid != pid
                            && !obj.send_holders.contains(&(pid, port))
                        {
                            obj.send_holders.push((pid, port));
                        }
                    }
                    let mut had_queued = false;
                    if owner_proc_ptr != 0 {
                        let owner_proc = unsafe { &*(owner_proc_ptr as *const Process) };
                        let drained = owner_proc.vpm_inbox.drain_for_port(port);
                        had_queued = !drained.is_empty();
                        for mut queued in drained {
                            if notifier_pid == pid {
                                queued.dest_port = new_recv;
                            } else {
                                self.retranslate_queued_message_locked(
                                    &mut state,
                                    owner_proc,
                                    notifier,
                                    &mut queued,
                                    new_recv,
                                );
                            }
                            let _ = notifier.vpm_inbox.push(queued);
                        }
                    }
                    Self::enqueue_port_destroyed_notification(
                        notifier_addr,
                        notify_port,
                        new_recv,
                    );
                    if had_queued {
                        notifier.workqueue.machport_message_arrived(&notifier.ports, new_recv);
                        notifier.workqueue.dispatch_manager_message_arrived();
                        notifier.xpc.notify();
                    }
                    return true;
                }
            }

            state.bindings.remove(&(pid, port));
            state.services.retain(|_, id| *id != gid);
            state.host_special_ports.retain(|_, id| *id != gid);
            if let Some(obj) = state.ports.remove(&gid) {
                for (holder_pid, holder_port) in obj.send_holders {
                    if holder_pid != pid {
                        if let Some(&proc_addr) = state.processes.get(&holder_pid) {
                            if proc_addr != 0 {
                                dead_notifications.push((proc_addr, holder_port, pid));
                            }
                        }
                    }
                    state.bindings.remove(&(holder_pid, holder_port));
                }
            }
            if owner_proc_ptr != 0 {
                let owner_proc = unsafe { &*(owner_proc_ptr as *const Process) };
                for queued in owner_proc.vpm_inbox.drain_for_port(port) {
                    if queued.bytes.len() >= 24 {
                        let qbits = read_u32(&queued.bytes, 0);
                        let rdisp = qbits & 0x1f;
                        let rport = read_u32(&queued.bytes, 8);
                        if rdisp == MACH_MSG_TYPE_MOVE_SEND_ONCE && rport != 0 {
                            if let Some(rb) = state.bindings.remove(&(pid, rport)) {
                                let mut notify_owner = None;
                                if let Some(ro) = state.ports.get_mut(&rb.global_id) {
                                    ro.send_holders.retain(|&(p, n)| !(p == pid && n == rport));
                                    if ro.owner_pid != 0 && ro.owner_port != 0 {
                                        notify_owner = Some((ro.owner_pid, ro.owner_port));
                                    }
                                }
                                if let Some((opid, oport)) = notify_owner {
                                    if let Some(&oaddr) = state.processes.get(&opid) {
                                        if oaddr != 0 {
                                            send_once_notifications.push((oaddr, oport));
                                        }
                                    }
                                }
                            }
                            let _ = owner_proc.ports.deallocate(rport);
                        }
                    }
                }
            }
            for (proc_addr, dead_port, _dead_pid) in dead_notifications {
                let holder = unsafe { &*(proc_addr as *const Process) };
                if let Some(notify_port) = holder.ports.mark_remote_dead(dead_port) {
                    let mut msg = vec![0u8; 36];
                    write_u32(&mut msg, 0, 0x1200);
                    write_u32(&mut msg, 4, 36);
                    write_u32(&mut msg, 8, 0);
                    write_u32(&mut msg, 12, notify_port);
                    write_u32(&mut msg, 16, 0);
                    write_u32(&mut msg, 20, 72);
                    msg[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
                    write_u32(&mut msg, 32, dead_port);
                    let _ = holder.vpm_inbox.push(DeliveredMessage {
                        dest_port: notify_port,
                        bytes: msg,
                        ool_segments: Vec::new(),
                        auxiliary: Vec::new(),
                        sender_pid: 0,
                        sender_uid: 0,
                        sender_tid: 0,
                    });
                    holder.workqueue.machport_message_arrived(&holder.ports, notify_port);
                    holder.workqueue.dispatch_manager_message_arrived();
                    holder.xpc.notify();
                }
            }
            for (owner_addr, owner_port) in send_once_notifications {
                Self::enqueue_send_once_notification(owner_addr, owner_port);
            }
        }
        false
    }

    pub fn set_on_demand_spawner(&self, spawner: Option<OnDemandSpawner>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.spawner = spawner;
    }

    pub fn set_exec_spawner(&self, spawner: Option<OnDemandExecSpawner>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.exec_spawner = spawner;
    }

    pub fn spawn_executable(&self, path: &str) -> Option<u32> {
        let spawner = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.exec_spawner.clone()?
        };
        let handle = spawner(path);
        (handle != 0).then_some(handle as u32)
    }

    pub fn is_process_live(&self, pid: u32) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.processes.contains_key(&pid)
    }

    /// Export a Mach send or receive right from `owner` (`PSPA_SPECIAL` /
    /// `PSPA_REGISTERED_PORTS` / inherited `bootstrap_port`) as a `GlobalPortId`
    /// that can be imported into the spawned/execed child `Process`.
    pub fn export_port_for_spawn(&self, owner: &Process, local_port: u32) -> Option<GlobalPortId> {
        if local_port == 0 {
            return None;
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(owner.pid)
            .or_insert(owner as *const Process as usize);
        self.ensure_global_port_locked(&mut state, owner, local_port).ok()
    }

    /// Import a `GlobalPortId` exported during `posix_spawn` into `child` as a
    /// local Mach send right.
    pub fn import_port_from_spawn(&self, child: &Process, global_id: GlobalPortId) -> Option<u32> {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .insert(child.pid, child as *const Process as usize);
        let HubState {
            ref mut ports,
            ref mut bindings,
            ..
        } = *state;
        let obj = ports.get_mut(&global_id)?;
        if obj.owner_pid == child.pid && child.ports.has_receive(obj.owner_port) {
            let p = obj.owner_port;
            child.ports.acquire_send(p);
            return Some(p);
        }
        if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
            p == child.pid
                && bindings
                    .get(&(p, n))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && child.ports.has_send(n)
        }) {
            child.ports.acquire_send(existing);
            return Some(existing);
        }
        let new_send = child.ports.construct_send()?;
        obj.send_holders.push((child.pid, new_send));
        bindings.insert(
            (child.pid, new_send),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(new_send)
    }

    /// Resolve a `GlobalPortId` in the spawning process into a cross-process
    /// hub target `(owner_pid, service_name)` so a forked child can send
    /// bootstrap messages to the exact per-job port `launchd` assigned it.
    pub fn remote_target_for_global_id(&self, global_id: GlobalPortId) -> Option<(u32, String)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((pid, svc)) = state.remote_services.get(&global_id) {
            return Some((*pid, svc.clone()));
        }
        let obj = state.ports.get(&global_id)?;
        if obj.owner_pid != 0 && obj.owner_port != 0 {
            return Some((obj.owner_pid, format!("port:{:#x}", obj.owner_port)));
        }
        None
    }

    /// Bind a forked child's `TASK_BOOTSTRAP_PORT` directly to a cross-process
    /// hub target `(target_pid, service_name)` (e.g. `launchd`'s per-job
    /// bootstrap port `port:0xXXXX`).
    pub fn bind_remote_bootstrap_port(
        &self,
        child: &Process,
        target_pid: u32,
        service_name: &str,
    ) -> Option<u32> {
        let local = child.ports.construct_send()?;
        let gid = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .insert(child.pid, child as *const Process as usize);
        state.ports.insert(
            gid,
            PortObject {
                owner_pid: target_pid,
                owner_port: 0,
                send_holders: vec![(child.pid, local)],
                port_destroyed_notify: None,
            },
        );
        state
            .remote_services
            .insert(gid, (target_pid, service_name.to_string()));
        state.bindings.insert(
            (child.pid, local),
            PortBinding {
                global_id: gid,
                is_send_once: false,
            },
        );
        drop(state);
        child.bootstrap_port.store(local, Ordering::Release);
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!(
                "[mach_hub] pid={} bound remote bootstrap -> target={target_pid}:{service_name} local={local:#x}",
                child.pid
            );
        }
        Some(local)
    }

    /// Rebind `pid` to a freshly constructed `Process` across `POSIX_SPAWN_SETEXEC`
    /// (`xpcproxy` -> target daemon/app), clearing stale pre-exec port-name bindings
    /// from `xpcproxy` while preserving `pid` in `MachHub`.
    ///
    /// # Safety
    /// `new_process` must be null or point to a valid, pinned `Process` whose lifetime
    /// exceeds its registration until `unregister_process` or `detach_process_for_exec`.
    pub unsafe fn rebind_process_after_exec(&self, new_process: *const Process) {
        if new_process.is_null() {
            return;
        }
        let pid = (*new_process).pid;
        crate::iosurface::table().cleanup_process(pid, None);
        crate::darwin::iokit_sim::cleanup_process(pid);
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.bindings.retain(|(p, _), _| *p != pid);
        for obj in state.ports.values_mut() {
            obj.send_holders.retain(|(p, _)| *p != pid);
        }
        state.processes.insert(pid, new_process as usize);
    }

    /// Register or create a `mach_make_memory_entry_64` shared memory object in `MachHub`
    /// backed by an anonymous shared FD (when `process.map_file.is_some()` or `MAP_MEM_NAMED_CREATE`),
    /// returning `(entry_port, rounded_size)`.
    pub fn create_memory_entry_full(
        &self,
        process: &Process,
        req_size: u64,
        req_offset: u64,
        permission: u32,
        parent_port: u32,
    ) -> Option<(u32, u64)> {
        if req_size == 0 || req_size > (1u64 << 31) {
            return None;
        }
        let rounded_size = (req_size.checked_add(0x3fff)?) & !0x3fff;

        // Sub-range of an existing parent memory entry
        if parent_port != 0 {
            let parent_info = self.lookup_memory_entry_info(process.pid, parent_port)?;
            let dup_fd = if parent_info.fd >= 0 {
                #[cfg(unix)]
                unsafe {
                    extern "C" {
                        fn dup(fd: i32) -> i32;
                    }
                    dup(parent_info.fd)
                }
                #[cfg(not(unix))]
                {
                    -1
                }
            } else {
                -1
            };
            let port = process.ports.construct_send()?;
            let global_id = self.alloc_global_id();
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state
                .processes
                .entry(process.pid)
                .or_insert(process as *const Process as usize);
            state.ports.insert(
                global_id,
                PortObject {
                    owner_pid: 0,
                    owner_port: 0,
                    send_holders: vec![(process.pid, port)],
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (process.pid, port),
                PortBinding {
                    global_id,
                    is_send_once: false,
                },
            );
            #[cfg(unix)]
            let parent_shm_path = state
                .bindings
                .get(&(process.pid, parent_port))
                .and_then(|b| state.memory_entries.get(&b.global_id))
                .and_then(|e| e.shm_path.clone());
            let new_base_offset = parent_info.base_offset.saturating_add(req_offset);
            state.memory_entries.insert(
                global_id,
                MemoryEntry {
                    fd: dup_fd,
                    owns_fd: dup_fd >= 0,
                    src_addr: if parent_info.src_addr != 0 {
                        parent_info.src_addr.saturating_add(req_offset)
                    } else {
                        0
                    },
                    size: rounded_size,
                    base_offset: new_base_offset,
                    immutable: parent_info.immutable,
                    #[cfg(unix)]
                    shm_path: parent_shm_path.clone(),
                    #[cfg(target_os = "macos")]
                    owns_shm_path: false,
                },
            );
            drop(state);
            #[cfg(unix)]
            if let (Some(t), Some(path)) = (ipc_transport(), parent_shm_path) {
                let imm = if parent_info.immutable { 1 } else { 0 };
                let _ = t.register_service(
                    process.pid,
                    &format!("mem_entry:{}:{port:#x}", process.pid),
                    &format!("{rounded_size}:{new_base_offset}:{imm}:{path}"),
                );
            }
            return Some((port, rounded_size));
        }

        const MAX_MEMORY_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
        let named_create = (permission & 0x02_0000) != 0; // MAP_MEM_NAMED_CREATE
        let want_copy = (permission & 0x20_0000) != 0; // MAP_MEM_VM_COPY
        let page_offset = if named_create { 0 } else { req_offset & 0x3fff };
        let aligned_addr = if named_create { 0 } else { req_offset & !0x3fff };
        let alloc_len = req_size
            .checked_add(page_offset)
            .and_then(|v| v.checked_add(0x3fff))
            .map(|v| v & !0x3fff)?;
        if alloc_len == 0 || alloc_len > MAX_MEMORY_ENTRY_BYTES {
            return None;
        }

        // Allocate shared backing FD whenever either `MAP_MEM_NAMED_CREATE` is requested
        // or `process` uses real host VM mappings (`process.map_file.is_some()`).
        let use_shared_fd = named_create || process.map_file.is_some();
        let mut backing_fd = -1i32;
        #[cfg(unix)]
        let mut backing_shm_path: Option<String> = None;
        if use_shared_fd {
            #[cfg(unix)]
            let created_fd = if let Some((x_fd, x_path)) = create_cross_process_mem_entry_fd(alloc_len)
            {
                backing_shm_path = Some(x_path);
                Some(x_fd)
            } else {
                crate::iosurface::create_shared_fd(alloc_len)
            };
            #[cfg(not(unix))]
            let created_fd = crate::iosurface::create_shared_fd(alloc_len);
            if let Some(fd) = created_fd {
                if !named_create
                    && aligned_addr >= 0x4000
                    && aligned_addr.checked_add(alloc_len).is_some()
                {
                    #[cfg(unix)]
                    unsafe {
                        extern "C" {
                            fn mmap(
                                addr: *mut std::ffi::c_void,
                                len: usize,
                                prot: i32,
                                flags: i32,
                                fd: i32,
                                off: i64,
                            ) -> *mut std::ffi::c_void;
                            fn pwrite(
                                fd: i32,
                                buf: *const std::ffi::c_void,
                                count: usize,
                                offset: i64,
                            ) -> isize;
                        }
                        let mut all_pages_valid = false;
                        let mut pwrite_failed = false;
                        let mut active_fd = fd;
                        let mut retried_disk = false;
                        if let Some(read_cb) = process.copy_in {
                            // Copy through a 16 KiB bounce buffer + pwrite() instead of
                            // memcpy'ing directly into a lazy-backed memfd mmap: on ENOSPC
                            // (tmpfs/memfd pressure), a direct memcpy crashes inside
                            // libharmonios.so!hm_guest_copy_in with SIGSEGV/SIGBUS.
                            // Heap-allocate the 16 KiB bounce buffer so `create_memory_entry_full`
                            // never overflows the signal handler's `sigaltstack` when entered via
                            // `brk #0x484d` (`ProbeSignal`).
                            let mut bounce = vec![0u8; 0x4000];
                            loop {
                                all_pages_valid = true;
                                pwrite_failed = false;
                                let mut hit_enospc = false;
                                let mut off = 0u64;
                                while off < alloc_len {
                                    let rc = read_cb(
                                        process.host_context,
                                        aligned_addr + off,
                                        bounce.as_mut_ptr(),
                                        bounce.len(),
                                    );
                                    if rc != 0 {
                                        all_pages_valid = false;
                                        off += 0x4000;
                                        continue;
                                    }
                                    let mut written = 0usize;
                                    while written < bounce.len() {
                                        let n = pwrite(
                                            active_fd,
                                            bounce.as_ptr().add(written).cast(),
                                            bounce.len() - written,
                                            (off + written as u64) as i64,
                                        );
                                        if n <= 0 {
                                            if n < 0 {
                                                let err = std::io::Error::last_os_error();
                                                if err.kind() == std::io::ErrorKind::Interrupted {
                                                    continue;
                                                }
                                                if err.raw_os_error() == Some(28) {
                                                    hit_enospc = true;
                                                } else {
                                                    crate::darwin::xpc::console_line(
                                                        process,
                                                        format_args!(
                                                            "MachHub: pwrite failed off={off:#x} len={alloc_len:#x} err={err}"
                                                        ),
                                                    );
                                                }
                                            }
                                            all_pages_valid = false;
                                            pwrite_failed = true;
                                            break;
                                        }
                                        written += n as usize;
                                    }
                                    if pwrite_failed {
                                        break;
                                    }
                                    off += 0x4000;
                                }
                                if pwrite_failed && hit_enospc && !retried_disk {
                                    if let Some(disk_fd) =
                                        crate::iosurface::create_shared_fd_disk(alloc_len)
                                    {
                                        host_close_fd(active_fd);
                                        active_fd = disk_fd;
                                        retried_disk = true;
                                        continue;
                                    }
                                }
                                break;
                            }
                        }
                        if pwrite_failed {
                            host_close_fd(active_fd);
                            backing_fd = -1;
                            #[cfg(target_os = "macos")]
                            if let Some(path) = backing_shm_path.take() {
                                let _ = std::fs::remove_file(path);
                            }
                        } else {
                            // For live shared entries (`CA::Render::Shmem` / `VM_SHARE`, which
                            // often pass `VM_PROT_READ` for the peer while the creator keeps
                            // writing to its own anonymous pages), remap the creator's own pages
                            // `MAP_SHARED | MAP_FIXED` onto `active_fd` ONLY when outside the
                            // `dyld_shared_cache` slot and every page in
                            // `aligned_addr..aligned_addr + alloc_len` was validated as readable
                            // guest memory. Remapping inside `dyld_shared_cache` would clobber
                            // executable `r-x` code pages (e.g. libmalloc/libdispatch) with `rw-s`.
                            let in_shared_region = process.shared_region_base != 0
                                && aligned_addr >= process.shared_region_base
                                && aligned_addr
                                    < process.shared_region_base.saturating_add(0x1_8000_0000);
                            if !want_copy
                                && !in_shared_region
                                && all_pages_valid
                                && process.map_file.is_some()
                            {
                                const PROT_RW: i32 = 0x1 | 0x2;
                                const MAP_SHARED_FIXED: i32 = 0x01 | 0x10;
                                let mapped = mmap(
                                    aligned_addr as *mut std::ffi::c_void,
                                    alloc_len as usize,
                                    PROT_RW,
                                    MAP_SHARED_FIXED,
                                    active_fd,
                                    0,
                                );
                                if mapped.is_null() || (mapped as isize) == -1 {
                                    crate::darwin::xpc::console_line(
                                        process,
                                        format_args!(
                                            "MachHub: MAP_FIXED failed at {aligned_addr:#x} len={alloc_len:#x}"
                                        ),
                                    );
                                }
                            }
                            backing_fd = active_fd;
                        }
                    }
                } else {
                    backing_fd = fd;
                }
            }
        }

        let port = match process.ports.construct_send() {
            Some(p) => p,
            None => {
                #[cfg(unix)]
                if backing_fd >= 0 {
                    unsafe {
                        host_close_fd(backing_fd);
                    }
                }
                #[cfg(target_os = "macos")]
                if let Some(path) = backing_shm_path.take() {
                    let _ = std::fs::remove_file(path);
                }
                return None;
            }
        };
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        let immutable = !named_create && want_copy;
        state.memory_entries.insert(
            global_id,
            MemoryEntry {
                fd: backing_fd,
                owns_fd: backing_fd >= 0,
                src_addr: if named_create { 0 } else { req_offset },
                size: rounded_size,
                base_offset: page_offset,
                immutable,
                #[cfg(unix)]
                shm_path: backing_shm_path.clone(),
                #[cfg(target_os = "macos")]
                owns_shm_path: backing_shm_path.is_some(),
            },
        );
        drop(state);
        #[cfg(unix)]
        if backing_fd >= 0 {
            if let (Some(t), Some(path)) = (ipc_transport(), backing_shm_path) {
                let imm = if immutable { 1 } else { 0 };
                let _ = t.register_service(
                    process.pid,
                    &format!("mem_entry:{}:{port:#x}", process.pid),
                    &format!("{rounded_size}:{page_offset}:{imm}:{path}"),
                );
            }
        }
        Some((port, rounded_size))
    }

    /// Backwards-compatible helper used by unit tests.
    pub fn register_memory_entry(&self, process: &Process, addr: u64, size: u64) -> Option<u32> {
        let perm = if addr == 0 { 0x02_0003 } else { 0x3 };
        self.create_memory_entry_full(process, size, addr, perm, 0)
            .map(|(port, _)| port)
    }

    /// Look up `(source_addr, size)` for a Mach memory entry port in `pid`.
    pub fn lookup_memory_entry(&self, pid: u32, port: u32) -> Option<(u64, u64)> {
        let info = self.lookup_memory_entry_info(pid, port)?;
        Some((info.src_addr, info.size))
    }

    pub fn lookup_memory_entry_info(&self, pid: u32, port: u32) -> Option<MemoryEntryInfo> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        let e = state.memory_entries.get(&binding.global_id)?;
        Some(MemoryEntryInfo {
            fd: e.fd,
            src_addr: e.src_addr,
            size: e.size,
            base_offset: e.base_offset,
            immutable: e.immutable,
        })
    }

    /// Populate a Mach memory entry referenced by `global_id` directly from a
    /// host file (used by macOS `hm-emulator`'s `launchd_cache_loader` handler).
    pub fn write_memory_entry_from_file(
        &self,
        global_id: GlobalPortId,
        path: &std::path::Path,
    ) -> Result<usize, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let (src_addr, fd, base_offset, size) = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = state
                .memory_entries
                .get(&global_id)
                .ok_or_else(|| format!("missing memory entry {global_id:?}"))?;
            (entry.src_addr, entry.fd, entry.base_offset, entry.size)
        };
        if bytes.len() as u64 > size {
            return Err(format!("file {} exceeds memory entry size {size}", bytes.len()));
        }
        if src_addr != 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), src_addr as *mut u8, bytes.len());
            }
            return Ok(bytes.len());
        }
        #[cfg(unix)]
        if fd >= 0 {
            let n = unsafe {
                libc::pwrite(
                    fd,
                    bytes.as_ptr() as *const libc::c_void,
                    bytes.len(),
                    base_offset as i64,
                )
            };
            if n == bytes.len() as isize {
                return Ok(bytes.len());
            }
            return Err(format!("pwrite returned {n}"));
        }
        Err("memory entry has no writable backing".into())
    }

    /// Register a cross-process `IOSurface` Mach port (`IOSurfaceCreateMachPort`).
    pub fn register_iosurface_port(&self, process: &Process, surface_id: u32) -> Option<u32> {
        let port = process.ports.construct_send()?;
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.iosurface_ports.insert(global_id, surface_id);
        drop(state);
        #[cfg(unix)]
        if let Some(t) = ipc_transport() {
            let _ = t.register_service(
                process.pid,
                &format!("iosurf_port:{}:{port:#x}", process.pid),
                &surface_id.to_string(),
            );
        }
        Some(port)
    }

    /// Look up `surface_id` from a Mach port in `pid` (`IOSurfaceLookupFromMachPort`).
    pub fn lookup_iosurface_port(&self, pid: u32, port: u32) -> Option<u32> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        state.iosurface_ports.get(&binding.global_id).copied()
    }

    /// Register a cross-process Mach semaphore (`semaphore_create`) on an existing send port.
    /// Returns `None` for standalone single-process test fixtures not registered in VPM `MachHub`.
    pub fn register_semaphore(
        &self,
        process: &Process,
        port: u32,
        initial_count: u32,
    ) -> Option<Arc<SharedSemaphore>> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !state.processes.contains_key(&process.pid) {
            return None;
        }
        drop(state);
        let sem = Arc::new(SharedSemaphore::new(initial_count));
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.semaphores.insert(global_id, Arc::clone(&sem));
        Some(sem)
    }

    /// Look up a cross-process Mach semaphore by `(pid, port)`.
    pub fn lookup_semaphore(&self, pid: u32, port: u32) -> Option<Arc<SharedSemaphore>> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        state.semaphores.get(&binding.global_id).cloned()
    }

    /// Destroy a cross-process Mach semaphore (wakes all waiters with `KERN_TERMINATED` / 42).
    pub fn destroy_semaphore(&self, pid: u32, port: u32) {
        let sem = {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let gid = state.bindings.get(&(pid, port)).map(|b| b.global_id);
            gid.and_then(|id| state.semaphores.remove(&id))
        };
        if let Some(sem) = sem {
            sem.destroy();
        }
    }

    /// Obtain a send right in `caller` naming `target_pid`'s task (`task_for_pid` / `task_name_for_pid`).
    /// When `target_pid` exits, `unregister_process(target_pid)` fires `MACH_NOTIFY_DEAD_NAME` on it!
    pub fn task_port_for_pid(&self, caller: &Process, target_pid: u32) -> Option<u32> {
        if caller.pid == target_pid {
            caller.ports.acquire_send(0x103);
            return Some(0x103);
        }
        #[cfg(unix)]
        let remote_alive = hub_sock_path().is_some_and(|sock| {
            let client = crate::host::HubRelayClient::new(sock);
            matches!(
                client.call(&crate::host::HubRequest::ListProcesses),
                Ok(crate::host::HubResponse::Processes { entries })
                    if entries.iter().any(|(p, _)| *p == target_pid)
            )
        });
        #[cfg(not(unix))]
        let remote_alive = false;
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target_alive = remote_alive
            || state.processes.contains_key(&target_pid)
            || crate::darwin::vpm_proc::snapshot_pid(target_pid).is_some_and(|e| !e.exited);
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!(
                "[task_port] caller={} target={target_pid} remote_alive={remote_alive} target_alive={target_alive}",
                caller.pid
            );
        }
        if !target_alive {
            return None;
        }
        state
            .processes
            .entry(caller.pid)
            .or_insert(caller as *const Process as usize);
        let global_id = if let Some(&gid) = state.task_ports_by_pid.get(&target_pid) {
            gid
        } else {
            let gid = self.alloc_global_id();
            state.ports.insert(
                gid,
                PortObject {
                    owner_pid: target_pid,
                    owner_port: 0x103, // IdentityPort::Task
                    send_holders: Vec::new(),
                    port_destroyed_notify: None,
                },
            );
            state.task_ports_by_pid.insert(target_pid, gid);
            state.task_pids_by_port.insert(gid, target_pid);
            gid
        };
        let HubState {
            ref mut ports,
            ref mut bindings,
            ..
        } = *state;
        let obj = ports.get_mut(&global_id)?;
        if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
            p == caller.pid
                && bindings
                    .get(&(p, n))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && caller.ports.has_send(n)
        }) {
            caller.ports.acquire_send(existing);
            return Some(existing);
        }
        let send_name = caller.ports.construct_send()?;
        obj.send_holders.push((caller.pid, send_name));
        bindings.insert(
            (caller.pid, send_name),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        #[cfg(target_os = "macos")]
        {
            let caller_pid = caller.pid;
            drop(state);
            if let Some(t) = ipc_transport() {
                let _ = t.register_service(
                    caller_pid,
                    &format!("task_port:{caller_pid}:{send_name:#x}"),
                    &target_pid.to_string(),
                );
            }
        }
        Some(send_name)
    }

    /// Resolve `target_pid` from a remote task port in `caller_pid` (`pid_for_task` / `task_info`).
    pub fn pid_for_task_port(&self, caller_pid: u32, port: u32) -> Option<u32> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(caller_pid, port))?;
        state.task_pids_by_port.get(&binding.global_id).copied()
    }

    /// Store a global host special port (`host_set_special_port`).
    pub fn set_host_special_port(&self, caller: &Process, which: u32, local_port: u32) -> bool {
        if local_port == 0 {
            let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            state.host_special_ports.remove(&which);
            return true;
        }
        let Some(gid) = self.export_port_for_spawn(caller, local_port) else {
            return false;
        };
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.host_special_ports.insert(which, gid);
        true
    }

    /// Look up a global host special port (`host_get_special_port`) into `caller`.
    pub fn get_host_special_port(&self, caller: &Process, which: u32) -> Option<u32> {
        let gid = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            *state.host_special_ports.get(&which)?
        };
        self.import_port_from_spawn(caller, gid)
    }

    /// Register a Darwin fileport (`fileport_makeport`) backed by a duplicated
    /// host OS fd and return a send-right Mach port name in `process`.
    /// Ownership of `host_fd` transfers to `MachHub` (closed when all holders exit).
    pub fn register_fileport(
        &self,
        process: &Process,
        host_fd: i32,
        path: &[u8],
        kind: crate::vfs::DescriptorKind,
    ) -> Option<u32> {
        let port = process.ports.construct_send()?;
        let global_id = self.alloc_global_id();
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: 0,
                owner_port: 0,
                send_holders: vec![(process.pid, port)],
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.fileports.insert(
            global_id,
            FileportEntry {
                host_fd,
                path: path.to_vec(),
                kind,
            },
        );
        drop(state);
        #[cfg(unix)]
        if let Some(t) = ipc_transport() {
            if let Some(host_path) = host_fd_to_path(host_fd) {
                let kind_num = match kind {
                    crate::vfs::DescriptorKind::Socket => 1,
                    crate::vfs::DescriptorKind::File => 0,
                };
                let guest_str = String::from_utf8_lossy(path);
                let _ = t.register_service(
                    process.pid,
                    &format!("fileport:{}:{port:#x}", process.pid),
                    &format!("{kind_num}\t{guest_str}\t{host_path}"),
                );
            }
        }
        Some(port)
    }

    /// Look up the host OS fd, guest path, and kind for a Darwin fileport
    /// (`fileport_makefd`) in `pid`.
    pub fn lookup_fileport(
        &self,
        pid: u32,
        port: u32,
    ) -> Option<(i32, Vec<u8>, crate::vfs::DescriptorKind)> {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let binding = state.bindings.get(&(pid, port))?;
        let entry = state.fileports.get(&binding.global_id)?;
        Some((entry.host_fd, entry.path.clone(), entry.kind))
    }

    /// Check in a Mach service on behalf of a virtual daemon process
    /// (`bootstrap_check_in` / `xpc_connection_create_mach_service(..., LISTENER)`).
    /// Returns the newly allocated receive right in `process`'s port space.
    pub fn check_in_service(&self, process: &Process, name: &str) -> Result<u32, u32> {
        if crate::darwin::trace_ctl::bootstrap_enabled(process.pid, Some(name)) {
            eprintln!("[mach_hub] pid={} check_in_service({name})", process.pid);
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Auto-register the calling process if not yet registered.
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);

        // If an earlier live owner already holds this service, reject duplicate check-in.
        if let Some(&existing_id) = state.services.get(name) {
            if let Some(obj) = state.ports.get(&existing_id) {
                if obj.owner_pid == process.pid {
                    return Ok(obj.owner_port);
                }
                if state.processes.contains_key(&obj.owner_pid) {
                    return Err(1103); // BOOTSTRAP_SERVICE_ACTIVE
                }
            }
        }

        let recv_port = process.ports.allocate_receive().ok_or(6u32)?;
        let global_id = self.alloc_global_id();
        state.ports.insert(
            global_id,
            PortObject {
                owner_pid: process.pid,
                owner_port: recv_port,
                send_holders: Vec::new(),
                port_destroyed_notify: None,
            },
        );
        state.bindings.insert(
            (process.pid, recv_port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        state.services.insert(name.to_string(), global_id);
        state.activating.remove(name);
        state.failed_services.remove(name);
        self.service_ready.notify_all();
        drop(state);
        #[cfg(unix)]
        if let Some(transport) = ipc_transport() {
            let _ = transport.register_service(process.pid, name, &format!("port:{recv_port:#x}"));
        }
        Ok(recv_port)
    }

    /// Record that the on-demand daemon backing `name` exited before checking in
    /// so any waiter in `lookup_service` wakes up immediately and subsequent
    /// retries fail fast during the cooldown window.
    pub fn abort_service_activation(&self, name: &str) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state.activating.remove(name);
        state.failed_services.insert(name.to_string(), Instant::now());
        self.service_ready.notify_all();
    }

    /// Returns true if a live virtual process has checked in `name`.
    pub fn has_service(&self, name: &str) -> bool {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .services
            .get(name)
            .and_then(|id| state.ports.get(id))
            .is_some_and(|obj| state.processes.contains_key(&obj.owner_pid))
    }

    /// Look up a Mach service checked in by another virtual process
    /// (`bootstrap_look_up`). Grants a send right in `process`'s port space
    /// bound to the owning daemon's `GlobalPortId`.
    pub fn lookup_service(&self, process: &Process, name: &str) -> Option<u32> {
        if crate::darwin::trace_ctl::bootstrap_enabled(process.pid, Some(name)) {
            eprintln!("[mach_hub] pid={} lookup_service({name})", process.pid);
        }
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(process.pid)
            .or_insert(process as *const Process as usize);

        if let Some(port) = Self::grant_service_send_locked(&mut state, process, name) {
            return Some(port);
        }

        // In multi-process mode, consult the supervisor's `hub.sock` relay
        // after releasing `MachHub::inner` so peer OS processes can discover
        // each other's checked-in bootstrap services.
        #[cfg(unix)]
        if let Some(transport) = ipc_transport() {
            drop(state);
            if let Ok(Some((remote_pid, _endpoint))) = transport.lookup_service(name) {
                if remote_pid != 0 && remote_pid != process.pid {
                    let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    let global_id = match state.services.get(name).copied() {
                        Some(gid) => gid,
                        None => {
                            let gid = self.alloc_global_id();
                            state.ports.insert(
                                gid,
                                PortObject {
                                    owner_pid: remote_pid,
                                    owner_port: 0,
                                    send_holders: Vec::new(),
                                    port_destroyed_notify: None,
                                },
                            );
                            state.services.insert(name.to_string(), gid);
                            state
                                .remote_services
                                .insert(gid, (remote_pid, name.to_string()));
                            gid
                        }
                    };
                    if let Some(proxy_port) =
                        Self::grant_global_send_locked(&mut state, process, global_id)
                    {
                        return Some(proxy_port);
                    }
                }
            }
            state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(port) = Self::grant_service_send_locked(&mut state, process, name) {
                return Some(port);
            }
        }

        // Fail fast if this service's virtual daemon recently crashed or timed out.
        if state
            .failed_services
            .get(name)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
        {
            return None;
        }

        // If an on-demand daemon spawner is installed, trigger it once and wait
        // briefly for the virtual daemon to call `bootstrap_check_in`.
        // `xpc::send` releases `process.xpc.buffers` before invoking
        // `lookup_service`, so it is safe to release `guestGate` (`wait_leave`)
        // across the spawn and condvar wait.
        // CRITICAL: `_wait_guard` MUST be dropped ONLY AFTER `self.inner` lock
        // is dropped (never acquire `guestGate` while holding `MachHub::inner`,
        // which would AB-BA deadlock with sibling threads holding `guestGate`).
        struct WaitLeaveGuard<'a>(&'a Process, bool);
        impl Drop for WaitLeaveGuard<'_> {
            fn drop(&mut self) {
                if self.1 {
                    if let Some(enter) = self.0.wait_enter {
                        unsafe { enter() };
                    }
                }
            }
        }
        let spawner = state.spawner.clone()?;
        let should_spawn = state
            .activating
            .get(name)
            .is_none_or(|t| t.elapsed() > Duration::from_secs(3));
        if should_spawn {
            state.activating.insert(name.to_string(), Instant::now());
        }
        drop(state);

        let left_gate = if let Some(leave) = process.wait_leave {
            unsafe { leave() };
            true
        } else {
            false
        };
        let _wait_guard = WaitLeaveGuard(process, left_gate);

        // Inner block guarantees `inner_state` (MachHub::inner) is ALWAYS
        // dropped before `_wait_guard` calls `process.wait_enter()`!
        {
            let mut inner_state = if should_spawn {
                let started = spawner(name);
                let mut s = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if !started {
                    s.activating.remove(name);
                    return None;
                }
                s
            } else {
                self.inner.lock().unwrap_or_else(|e| e.into_inner())
            };

            let timeout = if name.starts_with("com.harmonios.widgetkit.") {
                Duration::from_secs(20)
            } else {
                Duration::from_millis(3500)
            };
            let deadline = Instant::now() + timeout;
            loop {
                if let Some(port) = Self::grant_service_send_locked(&mut inner_state, process, name)
                {
                    drop(inner_state);
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "VPM MachHub lookup ready: pid={} service={} port=0x{:x}",
                            process.pid, name, port
                        ),
                    );
                    return Some(port);
                }
                if inner_state
                    .failed_services
                    .get(name)
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
                {
                    return None;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() || process.stopping.load(Ordering::Acquire) {
                    inner_state.activating.remove(name);
                    if remaining.is_zero() {
                        inner_state
                            .failed_services
                            .insert(name.to_string(), Instant::now());
                    }
                    return None;
                }
                let (guard, _) = self
                    .service_ready
                    .wait_timeout(inner_state.into_inner(), remaining.min(Duration::from_millis(50)))
                    .unwrap_or_else(|e| e.into_inner());
                HUB_LOCK_HOLDER_TID.store(hub_current_tid(), Ordering::Relaxed);
                HUB_LOCK_HELD_SINCE_MS.store(hub_now_ms(), Ordering::Relaxed);
                HUB_LOCK_HOLDER_LINE.store(line!(), Ordering::Release);
                inner_state = TrackedHubGuard { guard: Some(guard) };
            }
        }
    }

    fn grant_global_send_locked(
        state: &mut HubState,
        process: &Process,
        global_id: GlobalPortId,
    ) -> Option<u32> {
        let is_parked = state.parked_ports.contains(&global_id);
        let is_remote = state.remote_services.contains_key(&global_id);
        let obj = state.ports.get_mut(&global_id)?;
        if !is_parked && !is_remote && !state.processes.contains_key(&obj.owner_pid) {
            return None;
        }
        // If caller owns the receive right itself, acquire a send ref on its own port.
        if !is_parked && obj.owner_pid == process.pid {
            let local_port = obj.owner_port;
            process.ports.acquire_send(local_port);
            return Some(local_port);
        }
        // Reuse existing non-send-once send binding in caller if still valid.
        if let Some(&(_, existing_port)) = obj.send_holders.iter().find(|&&(p, local)| {
            p == process.pid
                && state
                    .bindings
                    .get(&(p, local))
                    .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                && process.ports.has_send(local)
        }) {
            process.ports.acquire_send(existing_port);
            return Some(existing_port);
        }
        let send_port = process.ports.construct_send()?;
        obj.send_holders.push((process.pid, send_port));
        state.bindings.insert(
            (process.pid, send_port),
            PortBinding {
                global_id,
                is_send_once: false,
            },
        );
        Some(send_port)
    }

    fn grant_service_send_locked(
        state: &mut HubState,
        process: &Process,
        name: &str,
    ) -> Option<u32> {
        let global_id = *state.services.get(name)?;
        Self::grant_global_send_locked(state, process, global_id)
    }

    fn cached_process_role_locked(state: &mut HubState, pid: u32) -> u8 {
        if pid <= 1 {
            return 0;
        }
        if let Some(&role) = state.process_roles.get(&pid) {
            return role;
        }
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        if exe.is_empty() || exe.ends_with("/xpcproxy") {
            return 0;
        }
        let mut role = ROLE_CHECKED;
        if exe.ends_with("/systemstatusd") {
            role |= ROLE_SYSTEM_STATUS;
            state.system_status_pid = pid;
        } else if exe.ends_with("/SpringBoard") || exe.ends_with("/Carousel") || exe.ends_with("/PineBoard") || exe.ends_with("/BreadBoard") {
            role |= ROLE_SPRINGBOARD;
            state.springboard_pid = pid;
        } else if exe.ends_with("/PosterBoard") {
            role |= ROLE_POSTERBOARD;
            state.posterboard_pid = pid;
        } else if exe.ends_with("/securityd") {
            role |= ROLE_SECURITYD;
        } else if exe.ends_with("/mobileactivationd") {
            role |= ROLE_MOBILEACTIVATIOND;
        }
        state.process_roles.insert(pid, role);
        role
    }

    fn extract_xpc_payload(bytes: &[u8], complex: bool) -> Option<&[u8]> {
        if !complex {
            return bytes.get(24..);
        }
        let mut off = 28usize;
        let limit = bytes.len().min(28 + 16 * 16 + 16);
        while off + 4 <= limit {
            if read_u32(bytes, off) == crate::xpc::XPC_MAGIC {
                return bytes.get(off..);
            }
            off += 4;
        }
        None
    }

    fn extract_bootstrap_lookup_name(bytes: &[u8], complex: bool) -> Option<&str> {
        let payload = Self::extract_xpc_payload(bytes, complex)?;
        let root = crate::xpc::XpcDecoder::parse_root(payload)?;
        let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
            .and_then(crate::xpc::XpcDecoder::integer);
        if is_launchd_check_in_routine(routine) {
            return None;
        }
        let name = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
            .and_then(crate::xpc::XpcDecoder::string)?
            .trim_end_matches('\0');
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    }

    fn is_foreground_requester_pid(pid: u32) -> bool {
        if pid <= 1 {
            return false;
        }
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        if exe.is_empty() {
            return false;
        }
        exe.ends_with("/SpringBoard")
            || exe.ends_with("/Carousel") || exe.ends_with("/PineBoard") || exe.ends_with("/BreadBoard")
            || exe.ends_with("/backboardd")
            || exe.ends_with("/PosterBoard")
            || exe.contains("InputUI")
            || exe.contains("Spotlight.app/")
            || (exe.contains(".app/") && !exe.contains(".appex/"))
            || is_promoted_service_exe(&exe)
    }

    fn parked_bootstrap_lookup_service(
        bytes: &[u8],
        complex: bool,
    ) -> Option<(String, NativeServiceKind)> {
        let payload = Self::extract_xpc_payload(bytes, complex)?;
        let root = crate::xpc::XpcDecoder::parse_root(payload)?;
        let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
            .and_then(crate::xpc::XpcDecoder::integer);
        if is_launchd_check_in_routine(routine) {
            return None;
        }
        let name = crate::xpc::XpcDecoder::dictionary_get(root, b"name")
            .and_then(crate::xpc::XpcDecoder::string)?
            .trim_end_matches('\0');
        // First consult the centralized NativeServiceProfile registry (single
        // source of truth shared with `vpm_proc::hm_vpm_prune_uncompiled_launchd_jobs`).
        if let Some((canonical, route)) = crate::services::profile::resolve_mach_service(name) {
            let kind = match route {
                crate::services::profile::NativeServiceRoute::Timed => NativeServiceKind::Timed,
                crate::services::profile::NativeServiceRoute::Notifyd => NativeServiceKind::Notifyd,
                crate::services::profile::NativeServiceRoute::Cfprefsd => {
                    NativeServiceKind::Cfprefsd
                }
                crate::services::profile::NativeServiceRoute::Logd => NativeServiceKind::Logd,
                crate::services::profile::NativeServiceRoute::Containermanagerd => {
                    NativeServiceKind::Containermanagerd
                }
                crate::services::profile::NativeServiceRoute::Parked => NativeServiceKind::Parked,
            };
            return Some((canonical.to_string(), kind));
        }
        match name {
            "com.apple.DeviceAccess.xpc" => Some((
                "com.apple.DeviceAccess.xpc".to_string(),
                NativeServiceKind::Parked,
            )),
            // Disabled/absent hardware & telemetry services: park them so
            // `SpringBoard`, `powerd`, `backboardd`, `chronod`, `dasd`,
            // `profiled`, and `WeatherWidget` never enter
            // `BOOTSTRAP_UNKNOWN_SERVICE` / `SimAbsentStorm` 200ms sleep
            // cascades during boot or touch.
            "com.apple.sleepd.sleepserver"
            | "com.apple.pearld"
            | "com.apple.PerfPowerTelemetryClientRegistrationService"
            | "com.apple.manageddeviced"
            | "com.apple.replicatorservices"
            | "com.apple.locationd.synchronous"
            | "com.apple.NeighborhoodActivityConduitService"
            | "com.apple.geod"
            | "com.apple.kvsd"
            | "com.apple.spotlight.IndexAgent"
            | "com.apple.uiintelligencesupport.agent"
            | "com.apple.email.maild"
            | "com.apple.wirelessperception.session"
            | "com.apple.MobileInstallationHelperService"
            | "com.apple.security.octagon"
            | "com.apple.wifianalyticsd"
            | "com.apple.WirelessCoexManager" => Some((
                name.to_string(),
                NativeServiceKind::Parked,
            )),
            // SVAS preference requests require a value or an error. The generic
            // parked reply supplies neither, trapping the Settings continuation.
            // Let launchd resolve this domain or report an unavailable service.
            _ if name.starts_with("com.apple.assistant.domain.system.settings.") => None,
            _ if name.starts_with("com.apple.assistant.") => {
                Some((name.to_string(), NativeServiceKind::Parked))
            }
            _ if name.starts_with("com.apple.coremedia.") => {
                let is_cam_service = matches!(
                    name,
                    "com.apple.coremedia.cameraviewfinder"
                        | "com.apple.coremedia.capturesession"
                        | "com.apple.coremedia.capturesource"
                        | "com.apple.coremedia.flashlight"
                        | "com.apple.coremedia.capture.deferred.containermanager.xpc"
                        | "com.apple.coremedia.externalstoragedevicemanager.xpc"
                        | "com.apple.coremedia.figvirtualcapturecard.xpc"
                        | "com.apple.coremedia.sandboxserver.xpc"
                );
                if is_cam_service && crate::darwin::vpm_proc::is_camera_provider_enabled() {
                    return None;
                }
                Some((name.to_string(), NativeServiceKind::FigXpc))
            }
            _ => None,
        }
    }

    fn consume_sender_send_once_locked(
        state: &mut HubState,
        sender: &Process,
        remote_port: u32,
        remote_binding: PortBinding,
        remote_disp: u32,
    ) {
        if !(remote_binding.is_send_once || remote_disp == MACH_MSG_TYPE_MOVE_SEND_ONCE) {
            return;
        }
        if sender.ports.send_once_target(remote_port).is_some() {
            state.bindings.remove(&(sender.pid, remote_port));
            if let Some(obj) = state.ports.get_mut(&remote_binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == sender.pid && n == remote_port));
            }
            let _ = sender.ports.discard_send_once(remote_port);
        } else if sender.ports.has_receive(remote_port) && !remote_binding.is_send_once {
            let _ = sender.ports.consume_self_send_once(remote_port);
        } else {
            state.bindings.remove(&(sender.pid, remote_port));
            if let Some(obj) = state.ports.get_mut(&remote_binding.global_id) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == sender.pid && n == remote_port));
            }
            let _ = sender.ports.deallocate(remote_port);
        }
    }

    fn dealloc_sender_ool(sender: &Process, sender_deallocs: &[(u64, u64)]) {
        if sender_deallocs.is_empty() {
            return;
        }
        if let Some(dealloc) = sender.vm_deallocate {
            for &(addr, sz) in sender_deallocs {
                unsafe {
                    dealloc(sender.host_context, addr, sz);
                }
            }
        }
    }

    fn queue_parked_xpc_reply(
        sender: &Process,
        reply_port: u32,
        reply_bytes: Vec<u8>,
        reply_sender_pid: u32,
    ) -> bool {
        let delivered = DeliveredMessage {
            dest_port: reply_port,
            bytes: reply_bytes,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: reply_sender_pid,
            sender_uid: 0,
            sender_tid: if reply_sender_pid == 1 { 1 } else { 0 },
        };
        if !sender.vpm_inbox.push(delivered) {
            return false;
        }
        sender.workqueue.machport_message_arrived(&sender.ports, reply_port);
        sender.workqueue.dispatch_manager_message_arrived();
        sender.xpc.notify();
        true
    }

    /// Enqueue a kernel-originated notification (e.g. `IOSharedDataQueue` HID wakeup)
    /// directly into `target_pid`'s `dest_local_port` and wake its `EVFILT_MACHPORT` workloop.
    pub fn send_kernel_notification(
        &self,
        target_pid: u32,
        dest_local_port: u32,
        msg_bytes: Vec<u8>,
    ) -> bool {
        if dest_local_port == 0 || msg_bytes.len() < 24 {
            return false;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(&receiver_addr) = state.processes.get(&target_pid) else {
            return false;
        };
        if receiver_addr == 0 {
            return false;
        }
        let receiver: &Process = unsafe { &*(receiver_addr as *const Process) };
        if !receiver.ports.has_receive(dest_local_port) {
            return false;
        }
        let ok = receiver.vpm_inbox.push(DeliveredMessage {
            dest_port: dest_local_port,
            bytes: msg_bytes,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 0,
            sender_uid: 0,
            sender_tid: 0,
        });
        if ok {
            receiver.workqueue.machport_message_arrived(&receiver.ports, dest_local_port);
            receiver.workqueue.dispatch_manager_message_arrived();
            receiver.xpc.notify();
        }
        ok
    }

    /// Send a kernel-originated Mach message directly to a registered guest Mach service
    /// (e.g. `com.apple.system.notification_center`), patching `msgh_local_port` to the
    /// service owner's receive port.
    pub fn send_to_registered_service(&self, name: &str, mut msg_bytes: Vec<u8>) -> bool {
        if msg_bytes.len() < 24 {
            return false;
        }
        let target = {
            let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&gid) = state.services.get(name) else {
                return false;
            };
            let Some(obj) = state.ports.get(&gid) else {
                return false;
            };
            (obj.owner_pid, obj.owner_port)
        };
        if target.0 == 0 || target.1 == 0 {
            return false;
        }
        write_u32(&mut msg_bytes, 12, target.1);
        self.send_kernel_notification(target.0, target.1, msg_bytes)
    }

    /// Quick check whether `(pid, local_port)` is a cross-virtual-process port
    /// whose receive owner is another live virtual process.
    pub fn is_remote_port(&self, pid: u32, local_port: u32) -> bool {
        if local_port == 0 {
            return false;
        }
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(binding) = state.bindings.get(&(pid, local_port)) else {
            return false;
        };
        if state.task_pids_by_port.contains_key(&binding.global_id)
            || state.memory_entries.contains_key(&binding.global_id)
            || state.iosurface_ports.contains_key(&binding.global_id)
            || state.fileports.contains_key(&binding.global_id)
            || state.semaphores.contains_key(&binding.global_id)
        {
            return false;
        }
        state
            .ports
            .get(&binding.global_id)
            .is_some_and(|obj| obj.owner_pid != 0 && obj.owner_pid != pid)
    }

    /// Attempt to route a Mach send (`mach_msg` / `mach_msg2`) from `sender`
    /// to another virtual process in the hub.
    ///
    /// Returns:
    /// - `None` if `remote_port` is NOT a cross-process port (caller proceeds
    ///   with normal local/service handling).
    /// - `Some(0)` if delivered to the peer virtual process.
    /// - `Some(mach_err)` if `remote_port` was a cross-process port but the
    ///   send failed (e.g. dead peer or invalid descriptor/memory).
    pub fn try_route_send(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
    ) -> Option<u32> {
        self.try_route_send_with_header(sender, msg_address, msg_size, auxiliary, None)
    }

    pub fn try_route_send_with_header(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
        header_override: Option<[u32; 6]>,
    ) -> Option<u32> {
        self.try_route_send_with_mode(
            sender,
            msg_address,
            msg_size,
            auxiliary,
            header_override,
            true,
        )
    }

    fn try_route_send_with_mode(
        &self,
        sender: &Process,
        msg_address: u64,
        msg_size: usize,
        auxiliary: &[u8],
        header_override: Option<[u32; 6]>,
        sim_mode: bool,
    ) -> Option<u32> {
        if msg_address == 0 || !(24..=MAX_VPM_MESSAGE_BYTES).contains(&msg_size) {
            return None;
        }
        let read = sender.copy_in?;
        let mut header = [0u8; 24];
        if unsafe {
            read(
                sender.host_context,
                msg_address,
                header.as_mut_ptr(),
                header.len(),
            )
        } != 0
        {
            return None;
        }
        let mem_remote = read_u32(&header, 8);
        let apply_override = header_override.filter(|hdr| mem_remote == 0 && hdr[2] != 0);
        let remote_port = match apply_override {
            Some(hdr) => hdr[2],
            None => mem_remote,
        };
        if remote_port == 0 {
            return None;
        }
        if !sim_mode {
            // Fast check without copying full body if not a cross-process port.
            if !self.is_remote_port(sender.pid, remote_port) {
                return None;
            }
        } else {
            // Exclude kernel identity / MIG / IOKit service ports so synchronous kernel RPCs
            // never get routed into user message queues. Check live `state.bindings` BEFORE
            // `is_iokit_port` so a recycled port slot previously used as an IOKit handle can
            // never shadow a bound cross-VPM Mach service port.
            if IdentityPort::from_raw(remote_port).is_some()
                || remote_port == sender.clock_port.load(Ordering::Acquire)
                || remote_port == sender.io_main_port.load(Ordering::Acquire)
                || remote_port == sender.io_registry_port.load(Ordering::Acquire)
                || remote_port == sender.io_display_service_port.load(Ordering::Acquire)
                || sender.thread_objects.is_live(remote_port)
                || sender.is_known_thread_port(remote_port)
            {
                return None;
            }
            enum SimPortCheck {
                NotRoutable,
                BoundOk,
                Unbound,
            }
            let check = {
                let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(b) = state.bindings.get(&(sender.pid, remote_port)) {
                    if state.task_pids_by_port.contains_key(&b.global_id)
                        || state.memory_entries.contains_key(&b.global_id)
                        || state.iosurface_ports.contains_key(&b.global_id)
                        || state.fileports.contains_key(&b.global_id)
                        || state.semaphores.contains_key(&b.global_id)
                    {
                        SimPortCheck::NotRoutable
                    } else {
                        let ok = state.parked_ports.contains(&b.global_id)
                            || state
                                .ports
                                .get(&b.global_id)
                                .is_some_and(|o| o.owner_pid != 0);
                        if !ok && sim_mode {
                            let msg_id = match apply_override {
                                Some(hdr) if hdr[0] != 0 => hdr[5],
                                _ => read_u32(&header, 20),
                            };
                            if msg_id == 0x7730_3074 || msg_id == 0x7749_4e74 {
                                let svc = state
                                    .port_lookup_names
                                    .get(&b.global_id)
                                    .map(String::as_str)
                                    .unwrap_or("?");
                                crate::darwin::xpc::console_line(
                                    sender,
                                    format_args!(
                                        "SimSendFail(hub-dead): pid={} id=0x{msg_id:x} remote=0x{remote_port:x} gid={} svc={svc}",
                                        sender.pid, b.global_id.0
                                    ),
                                );
                            }
                        }
                        if ok {
                            SimPortCheck::BoundOk
                        } else {
                            SimPortCheck::NotRoutable
                        }
                    }
                } else {
                    SimPortCheck::Unbound
                }
            };
            // Release `self.inner` BEFORE calling into `iokit_sim` to preserve
            // strict lock ordering and prevent 3-thread RWLock AB-BA deadlocks.
            match check {
                SimPortCheck::NotRoutable => return None,
                SimPortCheck::BoundOk => {}
                SimPortCheck::Unbound => {
                    if crate::darwin::iokit_sim::is_iokit_port(sender, remote_port) {
                        return None;
                    }
                    if !(sender.ports.has_receive(remote_port)
                        || sender.ports.send_once_target(remote_port).is_some())
                    {
                        return None;
                    }
                }
            }
        }

        // Copy full inline message bytes from sender memory.
        let mut bytes = vec![0u8; msg_size];
        if unsafe {
            read(
                sender.host_context,
                msg_address,
                bytes.as_mut_ptr(),
                msg_size,
            )
        } != 0
        {
            return Some(MACH_SEND_INVALID_DATA);
        }
        // Normalize msgh_size (and apply scalar mach_msg2 register header overrides
        // matching XNU mach_msg2_trap ONLY when the user buffer header has
        // zero msgh_remote_port, keeping populated in-memory headers authoritative).
        if let Some(hdr) = apply_override {
            if hdr[0] != 0 {
                write_u32(&mut bytes, 0, hdr[0]);
                write_u32(
                    &mut bytes,
                    4,
                    if hdr[1] != 0 { hdr[1] } else { msg_size as u32 },
                );
                write_u32(&mut bytes, 8, hdr[2]);
                write_u32(&mut bytes, 12, hdr[3]);
                write_u32(&mut bytes, 16, hdr[4]);
                write_u32(&mut bytes, 20, hdr[5]);
            }
        }
        write_u32(&mut bytes, 4, msg_size as u32);

        // Pre-copy OOL buffers from sender address space BEFORE acquiring `self.inner`
        // so copying up to 4 MiB OOL payloads never blocks other virtual processes.
        let orig_bits = read_u32(&bytes, 0);
        let complex = orig_bits & MACH_MSGH_BITS_COMPLEX != 0;
        let mut pre_ool_payloads: VecDeque<Vec<u8>> = VecDeque::new();
        let mut sender_deallocs: Vec<(u64, u64)> = Vec::new();
        if complex {
            if bytes.len() < 28 {
                return Some(MACH_SEND_INVALID_DATA);
            }
            let desc_count = read_u32(&bytes, 24) as usize;
            let mut offset = 28usize;
            for _ in 0..desc_count {
                if offset + 12 > bytes.len() {
                    return Some(MACH_SEND_INVALID_DATA);
                }
                let desc_type = bytes[offset + 11];
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => {
                        offset += 12;
                    }
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        offset += 16;
                    }
                    MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let ool_addr = read_u64(&bytes, offset);
                        let ool_dealloc = bytes[offset + 8] != 0;
                        let mut ool_size = read_u32(&bytes, offset + 12) as usize;
                        // Some iOS 27 MIG servers (notably wifid reply 0x110a2 for 0x1103e)
                        // zero `ool.address` when returning no payload but leave `ool.size`
                        // at MIG's 0xAAAAAAAA fill pattern. Normalize it to an empty OOL
                        // descriptor instead of failing mach_msg2_trap with
                        // MACH_SEND_INVALID_DATA (which aborts _dispatch_mach_mig_demux).
                        if ool_addr == 0 && ool_size == 0xaaaa_aaaa {
                            write_u32(&mut bytes, offset + 12, 0);
                            ool_size = 0;
                        }
                        if ool_size > MAX_VPM_OOL_BYTES {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let mut ool_data = vec![0u8; ool_size];
                        if ool_size > 0 {
                            let rc = if ool_addr == 0 {
                                0xffff
                            } else {
                                unsafe {
                                    read(
                                        sender.host_context,
                                        ool_addr,
                                        ool_data.as_mut_ptr(),
                                        ool_size,
                                    )
                                }
                            };
                            if rc != 0 {
                                return Some(MACH_SEND_INVALID_DATA);
                            }
                            if ool_dealloc {
                                sender_deallocs.push((ool_addr, ool_size as u64));
                            }
                        }
                        pre_ool_payloads.push_back(ool_data);
                        offset += 16;
                    }
                    MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                        if offset + 16 > bytes.len() {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let ool_addr = read_u64(&bytes, offset);
                        let ool_dealloc = bytes[offset + 8] != 0;
                        let count = read_u32(&bytes, offset + 12) as usize;
                        let byte_len = count.saturating_mul(4);
                        if byte_len > MAX_VPM_OOL_BYTES {
                            return Some(MACH_SEND_INVALID_DATA);
                        }
                        let mut raw_ports = vec![0u8; byte_len];
                        if byte_len > 0 {
                            let rc = if ool_addr == 0 {
                                0xffff
                            } else {
                                unsafe {
                                    read(
                                        sender.host_context,
                                        ool_addr,
                                        raw_ports.as_mut_ptr(),
                                        byte_len,
                                    )
                                }
                            };
                            if rc != 0 {
                                return Some(MACH_SEND_INVALID_DATA);
                            }
                            if ool_dealloc {
                                sender_deallocs.push((ool_addr, byte_len as u64));
                            }
                        }
                        pre_ool_payloads.push_back(raw_ports);
                        offset += 16;
                    }
                    _ => {
                        return Some(MACH_SEND_INVALID_DATA);
                    }
                }
            }
        }

        // Pre-evaluate parked bootstrap lookup (which may check `sleepd` on disk)
        // BEFORE acquiring `self.inner` so no filesystem syscalls run under the global lock.
        let pre_local_disp = (orig_bits >> 8) & 0x1f;
        let pre_local_port = read_u32(&bytes, 12);
        let pre_msg_id = read_u32(&bytes, 20);
        let pre_parked_lookup = if sim_mode
            && (pre_msg_id == 0x4000_0324 || pre_msg_id == 0x4000_00cf)
            && pre_local_port != 0
            && pre_local_disp != 0
        {
            let parked = Self::parked_bootstrap_lookup_service(&bytes, complex);
            if parked.is_none() {
                // Dynamic XPC-dependency-aware VA slot promotion: when a foreground
                // interactive process (SpringBoard, backboardd, InputUI, Spotlight,
                // PosterBoard, or any .app/) looks up a MachService, promote that
                // service for 20s so `fg-reserved` cannot deadlock the UI thread.
                if let Some(svc_name) = Self::extract_bootstrap_lookup_name(&bytes, complex) {
                    if Self::is_foreground_requester_pid(sender.pid) {
                        record_promoted_fg_service(svc_name);
                    }
                }
            }
            parked
        } else {
            None
        };

        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        state
            .processes
            .entry(sender.pid)
            .or_insert(sender as *const Process as usize);

        let remote_binding = if let Some(&b) = state.bindings.get(&(sender.pid, remote_port)) {
            b
        } else if sim_mode {
            if sender.pid == 1 && pre_msg_id == 0x2000_0000 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                eprintln!(
                    "[mach_hub] pid=1 send_msg reply remote={remote_port:#x} NOT in bindings (has_recv={} send_once={:?})",
                    sender.ports.has_receive(remote_port),
                    sender.ports.send_once_target(remote_port),
                );
            }
            if let Some(target) = sender.ports.send_once_target(remote_port) {
                let Ok(gid) = self.ensure_global_port_locked(&mut state, sender, target) else {
                    return Some(MACH_SEND_INVALID_DEST);
                };
                if let Some(obj) = state.ports.get_mut(&gid) {
                    obj.send_holders.push((sender.pid, remote_port));
                }
                let b = PortBinding {
                    global_id: gid,
                    is_send_once: true,
                };
                state.bindings.insert((sender.pid, remote_port), b);
                b
            } else if sender.ports.has_receive(remote_port) {
                let Ok(gid) = self.ensure_global_port_locked(&mut state, sender, remote_port)
                else {
                    return Some(MACH_SEND_INVALID_DEST);
                };
                PortBinding {
                    global_id: gid,
                    is_send_once: false,
                }
            } else {
                return Some(MACH_SEND_INVALID_DEST);
            }
        } else {
            return Some(MACH_SEND_INVALID_DEST);
        };
        if (pre_msg_id == 0x2d51 || pre_msg_id == 0x2d52)
            && crate::darwin::trace_ctl::bootstrap_enabled(sender.pid, None)
        {
            eprintln!(
                "[mach_hub] trace 0x{pre_msg_id:x} pid={} remote={remote_port:#x} local={pre_local_port:#x} complex={complex} parked={} gid={}",
                sender.pid,
                state.parked_ports.contains(&remote_binding.global_id),
                remote_binding.global_id.0
            );
        }
        #[cfg(unix)]
        if let Some((target_pid, service_name)) =
            state.remote_services.get(&remote_binding.global_id).cloned()
        {
            // Intercept built-in pure-Rust system services (logd, notifyd, cfprefsd,
            // timed, etc.) locally instead of forwarding their lookup to a remote
            // launchd that hasn't spawned xpcproxy for them.
            let intercept_native_lookup =
                sim_mode && target_pid == 1 && pre_parked_lookup.is_some();
            if intercept_native_lookup
                && crate::darwin::trace_ctl::bootstrap_enabled(
                    sender.pid,
                    pre_parked_lookup.as_ref().map(|(s, _)| s.as_str()),
                )
            {
                if let Some((ref svc, ref kind)) = pre_parked_lookup {
                    eprintln!(
                        "[mach_hub] intercept_native_lookup from={} svc={svc} kind={kind:?}",
                        sender.pid
                    );
                }
            }
            if !intercept_native_lookup {
                if let Some(transport) = ipc_transport() {
                    // Break `backboardd` self-deadlock: during early startup, `BKSHIDServices`
                    // inside `backboardd` looks up `com.apple.backboard.hid.services` before
                    // `backboardd` itself has checked it in; sending `0x5b8d92` to launchd's
                    // un-checked-in port stalls `backboardd` before it can check in
                    // `com.apple.backboard.display.services` and `com.apple.backboard.hid.services`.
                    if target_pid == 1
                        && pre_msg_id == 0x4000_00cf
                        && pre_local_port != 0
                        && pre_local_disp != 0
                        && Self::extract_bootstrap_lookup_name(&bytes, complex)
                            .as_deref()
                            == Some("com.apple.backboard.hid.services")
                        && crate::darwin::vpm_proc::snapshot_pid(sender.pid)
                            .is_some_and(|e| e.executable.ends_with("/backboardd"))
                        && transport
                            .lookup_service("svc_owner:com.apple.backboard.hid.services")
                            .ok()
                            .flatten()
                            .is_none()
                    {
                        let mut reply_buf = [0u8; 512];
                        let len = crate::xpc::XpcEncoder::build_bootstrap_lookup_error(
                            &mut reply_buf,
                            pre_local_port,
                            sender.pid,
                            1,
                        );
                        write_u32(&mut reply_buf, 20, 0x2000_0000);
                        Self::consume_sender_send_once_locked(
                            &mut state,
                            sender,
                            remote_port,
                            remote_binding,
                            orig_bits & 0x1f,
                        );
                        if Self::queue_parked_xpc_reply(
                            sender,
                            pre_local_port,
                            reply_buf[..len].to_vec(),
                            1,
                        ) {
                            drop(state);
                            Self::dealloc_sender_ool(sender, &sender_deallocs);
                            return Some(0);
                        }
                    }
                    let (mut target_pid, mut service_name) = (target_pid, service_name);
                    let chain_start = if let Some(hex) = service_name.strip_prefix("port:") {
                        let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
                        u32::from_str_radix(trimmed, 16)
                            .ok()
                            .map(|p| (target_pid, p, false))
                    } else if let Some(rest) = service_name.strip_prefix("moved:") {
                        rest.split_once(':').and_then(|(op, hex)| {
                            let op_pid = op.parse::<u32>().ok()?;
                            let trimmed = hex.strip_prefix("0x").unwrap_or(hex);
                            let op_port = u32::from_str_radix(trimmed, 16).ok()?;
                            Some((op_pid, op_port, true))
                        })
                    } else {
                        None
                    };
                    if let Some((start_pid, start_port, is_moved)) = chain_start {
                        let mut cur_pid = start_pid;
                        let mut cur_port = start_port;
                        let mut hopped = false;
                        for _ in 0..4 {
                            let key = format!("port_owner:{cur_pid}:{cur_port:#x}");
                            let Some((next_pid, next_val)) =
                                transport.lookup_service(&key).ok().flatten()
                            else {
                                break;
                            };
                            let next_trimmed = next_val.strip_prefix("0x").unwrap_or(&next_val);
                            let Ok(next_port) = u32::from_str_radix(next_trimmed, 16) else {
                                break;
                            };
                            if (next_pid, next_port) == (cur_pid, cur_port) {
                                break;
                            }
                            cur_pid = next_pid;
                            cur_port = next_port;
                            hopped = true;
                        }
                        if hopped
                            || (!is_moved
                                && (cur_pid != target_pid
                                    || format!("port:{cur_port:#x}") != service_name))
                        {
                            target_pid = cur_pid;
                            service_name = format!("port:{cur_port:#x}");
                        }
                    }
                    let remote_disp = orig_bits & 0x1f;
                    let msg_id = read_u32(&bytes, 20);
                    Self::consume_sender_send_once_locked(
                        &mut state,
                        sender,
                        remote_port,
                        remote_binding,
                        remote_disp,
                    );
                    let payload = bytes.clone();
                    let mut relay_ool: Vec<crate::host::hub_relay::RelayedOol> = Vec::new();
                    if complex && payload.len() >= 28 {
                        let desc_count = read_u32(&payload, 24) as usize;
                        let mut off = 28usize;
                        let mut ool_iter = pre_ool_payloads;
                        for _ in 0..desc_count {
                            if off + 12 > payload.len() {
                                break;
                            }
                            let desc_type = payload[off + 11];
                            match desc_type {
                                MACH_MSG_PORT_DESCRIPTOR => {
                                    #[cfg(target_os = "macos")]
                                    {
                                        let port_name = read_u32(&payload, off);
                                        if port_name != 0 {
                                            let task_pid = if port_name == 0x103 {
                                                Some(sender.pid)
                                            } else {
                                                state
                                                    .bindings
                                                    .get(&(sender.pid, port_name))
                                                    .and_then(|b| {
                                                        state.task_pids_by_port.get(&b.global_id)
                                                    })
                                                    .copied()
                                            };
                                            if let Some(tpid) = task_pid {
                                                let _ = transport.register_service(
                                                    sender.pid,
                                                    &format!(
                                                        "task_port:{}:{port_name:#x}",
                                                        sender.pid
                                                    ),
                                                    &tpid.to_string(),
                                                );
                                            }
                                        }
                                    }
                                    off += 12;
                                }
                                MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                                    if off + 16 > payload.len() {
                                        break;
                                    }
                                    #[cfg(target_os = "macos")]
                                    {
                                        let port_name = read_u32(&payload, off + 12);
                                        if port_name != 0 {
                                            let task_pid = if port_name == 0x103 {
                                                Some(sender.pid)
                                            } else {
                                                state
                                                    .bindings
                                                    .get(&(sender.pid, port_name))
                                                    .and_then(|b| {
                                                        state.task_pids_by_port.get(&b.global_id)
                                                    })
                                                    .copied()
                                            };
                                            if let Some(tpid) = task_pid {
                                                let _ = transport.register_service(
                                                    sender.pid,
                                                    &format!(
                                                        "task_port:{}:{port_name:#x}",
                                                        sender.pid
                                                    ),
                                                    &tpid.to_string(),
                                                );
                                            }
                                        }
                                    }
                                    off += 16;
                                }
                                MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                                    if off + 16 > payload.len() {
                                        break;
                                    }
                                    if let Some(data) = ool_iter.pop_front() {
                                        relay_ool.push(crate::host::hub_relay::RelayedOol {
                                            descriptor_address_offset: off,
                                            data,
                                        });
                                    }
                                    off += 16;
                                }
                                MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                                    if off + 16 > payload.len() {
                                        break;
                                    }
                                    if let Some(data) = ool_iter.pop_front() {
                                        #[cfg(unix)]
                                        {
                                            let count = data.len() / 4;
                                            for pi in 0..count {
                                                let p_off = pi * 4;
                                                let port_name = u32::from_le_bytes([
                                                    data[p_off],
                                                    data[p_off + 1],
                                                    data[p_off + 2],
                                                    data[p_off + 3],
                                                ]);
                                                if port_name == 0 {
                                                    continue;
                                                }
                                                let surf_id = state
                                                    .bindings
                                                    .get(&(sender.pid, port_name))
                                                    .and_then(|b| {
                                                        state.iosurface_ports.get(&b.global_id)
                                                    })
                                                    .copied();
                                                if let Some(sid) = surf_id {
                                                    let _ = transport.register_service(
                                                        sender.pid,
                                                        &format!(
                                                            "iosurf_port:{}:{port_name:#x}",
                                                            sender.pid
                                                        ),
                                                        &sid.to_string(),
                                                    );
                                                }
                                            }
                                        }
                                        relay_ool.push(crate::host::hub_relay::RelayedOol {
                                            descriptor_address_offset: off,
                                            data,
                                        });
                                    }
                                    off += 16;
                                }
                                _ => break,
                            }
                        }
                    }
                    let from_pid = sender.pid;
                    if target_pid == 1
                        && matches!(
                            msg_id,
                            0x4000_00ce
                                | 0x4000_0320
                                | 0x4000_0325
                                | 0x4000_00cf
                                | 0x4000_0324
                        )
                    {
                        if let Some(svc_name) = Self::extract_bootstrap_lookup_name(&payload, complex)
                        {
                            let is_checkin =
                                matches!(msg_id, 0x4000_00ce | 0x4000_0320 | 0x4000_0325);
                            record_pending_svc_reply(
                                from_pid,
                                pre_local_port,
                                is_checkin,
                                svc_name.to_string(),
                            );
                        }
                    }
                    drop(state);
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                        eprintln!(
                            "[mach_hub] relay send from={from_pid} to={target_pid} svc={service_name} msg_id={msg_id:#x} len={} ool={}",
                            payload.len(),
                            relay_ool.len()
                        );
                        if msg_id == 0x11170 && payload.len() >= 28 {
                            eprintln!(
                                "[mach_hub]   0x11170 orig_bits={:#x} rem={:#x} loc={:#x} vouch={:#x} dcnt={}",
                                read_u32(&payload, 0),
                                read_u32(&payload, 8),
                                read_u32(&payload, 12),
                                read_u32(&payload, 16),
                                read_u32(&payload, 24),
                            );
                        }
                        if from_pid == 1 && complex && payload.len() >= 40 && payload[39] == 0 {
                            let d0 = read_u32(&payload, 28);
                            let d0_disp = payload[38];
                            eprintln!(
                                "[mach_hub]   pid=1 reply desc[0]={d0:#x} disp={d0_disp} has_recv={} has_so={}",
                                sender.ports.has_receive(d0),
                                sender.ports.send_once_target(d0).is_some()
                            );
                        }
                    }
                    let move_recv_port = if complex && payload.len() >= 40 && payload[38] == 16 {
                        if payload[39] == 0 {
                            Some(read_u32(&payload, 28))
                        } else if payload[39] == 4 && payload.len() >= 44 {
                            Some(read_u32(&payload, 40))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some(d0) = move_recv_port {
                        let pd_info = {
                            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            st.bindings
                                .get(&(from_pid, d0))
                                .and_then(|b| st.ports.get(&b.global_id))
                                .and_then(|obj| obj.port_destroyed_notify)
                                .and_then(|ngid| st.ports.get(&ngid))
                                .filter(|nobj| nobj.owner_pid != 0 && nobj.owner_port != 0)
                                .map(|nobj| (nobj.owner_pid, nobj.owner_port))
                        }
                        .or_else(|| {
                            sender.ports.notification_info(d0).and_then(|(nid, nport)| {
                                (nid == 69 && nport != 0).then_some((from_pid, nport))
                            })
                        });
                        if let Some((npid, nport)) = pd_info {
                            let pd_key = format!("pd_notify:{from_pid}:{d0:#x}");
                            let _ = transport.register_service(npid, &pd_key, &format!("{nport:#x}"));
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if (0x9c00..=0x9dff).contains(&msg_id)
                        && std::env::var_os("HM_TRACE_CARENDER").is_some()
                    {
                        let ret = if payload.len() >= 36 {
                            read_u32(&payload, 32) as i32
                        } else {
                            0
                        };
                        eprintln!(
                            "[ca_trace] SEND from={from_pid} to={target_pid} svc={service_name} id={msg_id:#x} len={} ool={} complex={} ret={ret}",
                            payload.len(),
                            relay_ool.len(),
                            complex
                        );
                    }
                    match transport.send_mach_msg_with_ool(
                        from_pid,
                        target_pid,
                        &service_name,
                        msg_id,
                        payload,
                        relay_ool,
                    ) {
                        Err(_err) => {
                            #[cfg(target_os = "macos")]
                            eprintln!(
                                "[mach_hub] relay send ERR from={from_pid} to={target_pid} svc={service_name} msg_id={msg_id:#x}: {_err}"
                            );
                        }
                        Ok(()) => {
                        if let Some(d0) = move_recv_port {
                            // Recursively migrate queued messages for `d0` and any nested
                            // `MOVE_RECEIVE` (`disp == 16`) ports carried inside those queued
                            // messages (e.g. `w00t` carrying a new XPC connection port that
                            // already has the client's first RPC queued on it).
                            let mut pending_ports = std::collections::VecDeque::from([d0]);
                            let mut visited_ports = std::collections::HashSet::from([d0]);
                            while let Some(cur_port) = pending_ports.pop_front() {
                                // If this process still holds a send right to `cur_port`, route
                                // future sends directly to `target_pid` in FIFO order behind
                                // this MOVE_RECEIVE message via `moved:{from_pid}:{cur_port:#x}`
                                // so sends issued before `target_pid` registers `port_owner`
                                // never race.
                                let mut st =
                                    self.inner.lock().unwrap_or_else(|e| e.into_inner());
                                if let Some(b) = st.bindings.get(&(from_pid, cur_port)).copied() {
                                    st.remote_services.insert(
                                        b.global_id,
                                        (target_pid, format!("moved:{from_pid}:{cur_port:#x}")),
                                    );
                                }
                                drop(st);
                                let migrated = sender.vpm_inbox.drain_port(cur_port);
                                for dm in migrated {
                                    let mid = if dm.bytes.len() >= 24 {
                                        read_u32(&dm.bytes, 20)
                                    } else {
                                        0
                                    };
                                    let mool: Vec<crate::host::hub_relay::RelayedOol> = dm
                                        .ool_segments
                                        .into_iter()
                                        .map(|s| crate::host::hub_relay::RelayedOol {
                                            descriptor_address_offset: s.descriptor_address_offset,
                                            data: s.data,
                                        })
                                        .collect();
                                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                        eprintln!(
                                            "[mach_hub] migrate MOVE_RECEIVE from={from_pid}:{cur_port:#x} to={target_pid} msg_id={mid:#x} len={}",
                                            dm.bytes.len()
                                        );
                                    }
                                    // Preserve the already-swapped reply port (`msgh_remote_port`)
                                    // of this migrated message so the new owner replies directly
                                    // to the original client rather than `from_pid`'s stale alias.
                                    if dm.bytes.len() >= 24 {
                                        let hdr_remote = read_u32(&dm.bytes, 8);
                                        if hdr_remote != 0 {
                                            let st = self
                                                .inner
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner());
                                            if let Some(b) =
                                                st.bindings.get(&(from_pid, hdr_remote))
                                            {
                                                if let Some((tp, tsvc)) =
                                                    st.remote_services.get(&b.global_id)
                                                {
                                                    let key = format!(
                                                        "reply_owner:{from_pid}:{hdr_remote:#x}"
                                                    );
                                                    let _ =
                                                        transport.register_service(*tp, &key, tsvc);
                                                }
                                            }
                                            drop(st);
                                        }
                                    }
                                    if dm.bytes.len() >= 28
                                        && (read_u32(&dm.bytes, 0) & 0x8000_0000) != 0
                                    {
                                        let dc = read_u32(&dm.bytes, 24) as usize;
                                        let mut off = 28usize;
                                        let st = self
                                            .inner
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner());
                                        for _ in 0..dc.min(32) {
                                            if off + 12 > dm.bytes.len() {
                                                break;
                                            }
                                            match dm.bytes[off + 11] {
                                                0 => {
                                                    let p = read_u32(&dm.bytes, off);
                                                    let disp = dm.bytes[off + 10];
                                                    if p != 0 && disp == 16 {
                                                        if visited_ports.insert(p) {
                                                            pending_ports.push_back(p);
                                                        }
                                                    } else if p != 0 && disp != 16 {
                                                        if let Some(b) =
                                                            st.bindings.get(&(from_pid, p))
                                                        {
                                                            if let Some((tp, tsvc)) =
                                                                st.remote_services.get(&b.global_id)
                                                            {
                                                                if let Some(hex) =
                                                                    tsvc.strip_prefix("port:")
                                                                {
                                                                    let key = format!(
                                                                        "port_owner:{from_pid}:{p:#x}"
                                                                    );
                                                                    let _ = transport
                                                                        .register_service(
                                                                            *tp, &key, hex,
                                                                        );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    off += 12;
                                                }
                                                1 | 2 => off += 16,
                                                _ => break,
                                            }
                                        }
                                        drop(st);
                                    }
                                    let orig_sender = if dm.sender_pid != 0 {
                                        dm.sender_pid
                                    } else {
                                        from_pid
                                    };
                                    let _ = transport.send_mach_msg_with_ool(
                                        orig_sender,
                                        target_pid,
                                        &format!("migrated:{from_pid}:{cur_port:#x}"),
                                        mid,
                                        dm.bytes,
                                        mool,
                                    );
                                }
                            }
                        }
                        return Some(0);
                        }
                    }
                    return Some(MACH_SEND_INVALID_DEST);
                }
            }
        }
        if state.parked_ports.contains(&remote_binding.global_id) {
            let svc_kind = state
                .native_port_kinds
                .get(&remote_binding.global_id)
                .copied()
                .unwrap_or(NativeServiceKind::Parked);
            let parked_svc_name = state
                .port_lookup_names
                .get(&remote_binding.global_id)
                .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
                .cloned();
            let remote_disp = orig_bits & 0x1f;
            let local_disp = (orig_bits >> 8) & 0x1f;
            let orig_local_port = read_u32(&bytes, 12);
            let msg_id = read_u32(&bytes, 20);
            Self::consume_sender_send_once_locked(
                &mut state,
                sender,
                remote_port,
                remote_binding,
                remote_disp,
            );
            if (msg_id == 0x7730_3074
                || msg_id == 0x7749_4e74
                || (msg_id == 0x2d50 && svc_kind == NativeServiceKind::Logd))
                && complex
                && bytes.len() >= 40
            {
                let desc_count = read_u32(&bytes, 24).min(8) as usize;
                let mut off = 28usize;
                let mut fh_mem: Option<(u64, u64)> = None;
                let mut created_conn_gid: Option<GlobalPortId> = None;
                let mut client_event_port: u32 = 0;
                for di in 0..desc_count {
                    if off + 12 > bytes.len() {
                        break;
                    }
                    let desc_type = bytes[off + 11];
                    let desc_disp = bytes[off + 10] as u32;
                    let conn_port = read_u32(&bytes, off);
                    if msg_id == 0x2d50 && di == 0 && conn_port != 0 {
                        fh_mem = state
                            .bindings
                            .get(&(sender.pid, conn_port))
                            .and_then(|b| state.memory_entries.get(&b.global_id))
                            .filter(|e| e.src_addr != 0 && e.size >= 0x1000)
                            .map(|e| (e.src_addr, e.size));
                    }
                    if desc_type == MACH_MSG_PORT_DESCRIPTOR
                        && desc_disp == MACH_MSG_TYPE_MOVE_RECEIVE
                        && conn_port != 0
                    {
                        if sender.ports.has_send(conn_port) {
                            let _ = sender.ports.revoke_receive_keep_send(conn_port);
                        }
                        let conn_gid = self.alloc_global_id();
                        created_conn_gid = Some(conn_gid);
                        let kept_send = sender.ports.has_send(conn_port);
                        state.ports.insert(
                            conn_gid,
                            PortObject {
                                owner_pid: 0,
                                owner_port: 0,
                                send_holders: if kept_send {
                                    vec![(sender.pid, conn_port)]
                                } else {
                                    Vec::new()
                                },
                                port_destroyed_notify: None,
                            },
                        );
                        state.parked_ports.insert(conn_gid);
                        state.native_port_kinds.insert(conn_gid, svc_kind);
                        if msg_id == 0x2d50 {
                            if let Some(mem) = fh_mem {
                                state.firehose_buffers.insert(conn_gid, mem);
                            }
                        }
                        if let Some(svc_name) = state
                            .port_lookup_names
                            .get(&remote_binding.global_id)
                            .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
                            .cloned()
                        {
                            state
                                .port_lookup_names
                                .insert(conn_gid, format!("conn:{}", svc_name));
                        }
                        if kept_send {
                            state.bindings.insert(
                                (sender.pid, conn_port),
                                PortBinding {
                                    global_id: conn_gid,
                                    is_send_once: false,
                                },
                            );
                        }
                    } else if (msg_id == 0x7730_3074 || msg_id == 0x7749_4e74)
                        && desc_type == MACH_MSG_PORT_DESCRIPTOR
                        && matches!(
                            desc_disp,
                            MACH_MSG_TYPE_MAKE_SEND
                                | MACH_MSG_TYPE_COPY_SEND
                                | MACH_MSG_TYPE_MOVE_SEND
                        )
                        && conn_port != 0
                        && client_event_port == 0
                        && sender.ports.has_receive(conn_port)
                    {
                        client_event_port = conn_port;
                    }
                    match desc_type {
                        MACH_MSG_PORT_DESCRIPTOR => off += 12,
                        MACH_MSG_GUARDED_PORT_DESCRIPTOR
                        | MACH_MSG_OOL_DESCRIPTOR
                        | MACH_MSG_OOL_VOLATILE_DESCRIPTOR
                        | MACH_MSG_OOL_PORTS_DESCRIPTOR => off += 16,
                        _ => break,
                    }
                }
                if svc_kind == NativeServiceKind::Parked && client_event_port != 0 {
                    if let Some(conn_gid) = created_conn_gid {
                        state
                            .parked_client_event_ports
                            .insert(conn_gid, client_event_port);
                    }
                }
                drop(state);
                Self::dealloc_sender_ool(sender, &sender_deallocs);
                return Some(0);
            }
            // Drop `HubState` lock before invoking native service engines so
            // disk-backed services (cfprefsd) and cross-process fanout (notifyd)
            // never contend with or deadlock on `self.inner`.
            drop(state);

            let reply_port = if orig_local_port != 0 && local_disp != 0 {
                orig_local_port
            } else {
                0
            };
            match svc_kind {
                NativeServiceKind::Logd => {
                    let req_id = if bytes.len() >= 24 {
                        u32::from_le_bytes(bytes[20..24].try_into().unwrap_or([0; 4]))
                    } else {
                        0x1000_0000
                    };
                    if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
                        && (req_id != 0x1000_0000 || complex)
                    {
                        eprintln!(
                            "[mach_hub] NativeLogd pid={} remote={remote_port:#x} id={req_id:#x} reply={reply_port:#x} complex={complex} len={}",
                            sender.pid,
                            bytes.len()
                        );
                    }
                    let payload = Self::extract_xpc_payload(&bytes, complex);
                    let mut reply = self
                        .native_logd
                        .handle_message_with_id(payload, req_id, reply_port);
                    if req_id == 0x2d51 || req_id == 0x2d52 {
                        let fh_mem = {
                            let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                            st.firehose_buffers.get(&remote_binding.global_id).copied()
                        };
                        if let Some((buf_addr, buf_size)) = fh_mem {
                            if buf_addr != 0 && buf_size >= 0x2000 && (buf_addr & 7) == 0 {
                                use std::sync::atomic::AtomicU16;
                                let ring_ptr = buf_addr as *const AtomicU16;
                                let state_word = unsafe { ((buf_addr + 0x100) as *const u64).read_volatile() };
                                let old0 = unsafe { ((buf_addr + 0x1d0) as *const u64).read_volatile() };
                                let old1 = unsafe { ((buf_addr + 0x1e8) as *const u64).read_volatile() };
                                let mem_head = ((state_word >> 16) & 0xffff) as usize;
                                let io_head = ((state_word >> 48) & 0xffff) as usize;
                                // Advance each bank's reclaimed cursor strictly by the
                                // contiguous slots starting at `mem_head`/`io_head` that
                                // the client actually populated (`cid != 0`). Never modify
                                // ring entries or overshoot past an empty slot.
                                let mut ready = [0u64; 2];
                                for (bank, head) in [(0usize, mem_head), (1usize, io_head)] {
                                    let base_slot = bank * 64;
                                    for step in 0..64usize {
                                        let slot = base_slot + ((head + step) & 0x3f);
                                        let val = unsafe { (*ring_ptr.add(slot)).load(Ordering::Acquire) };
                                        if (val & 0x3f) == 0 {
                                            break;
                                        }
                                        ready[bank] += 1;
                                    }
                                }
                                if let Some(ref mut r) = reply {
                                    if r.len() >= 56 {
                                        let new0 = old0.wrapping_add(ready[0]);
                                        let new1 = old1.wrapping_add(ready[1]);
                                        static FH_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                                        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
                                            && FH_LOG.fetch_add(1, Ordering::Relaxed) < 16
                                        {
                                            eprintln!(
                                                "[mach_hub] fh-reclaim pid={} state={state_word:#x} old=({old0},{old1}) ready=({},{}) new=({new0},{new1})",
                                                sender.pid,
                                                ready[0],
                                                ready[1],
                                            );
                                        }
                                        r[36..44].copy_from_slice(&new0.to_le_bytes());
                                        r[44..52].copy_from_slice(&new1.to_le_bytes());
                                    }
                                }
                            }
                        } else if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                            static FH_MISS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                            if FH_MISS.fetch_add(1, Ordering::Relaxed) < 6 {
                                eprintln!(
                                    "[mach_hub] fh-reclaim MISS pid={} gid={}",
                                    sender.pid, remote_binding.global_id.0
                                );
                            }
                        }
                    }
                    if let Some(reply) = reply {
                        Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                    }
                }
                NativeServiceKind::Timed => {
                    let payload = Self::extract_xpc_payload(&bytes, complex);
                    if let Some(reply) = self.native_timed.handle_message(payload, reply_port) {
                        Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                    }
                }
                NativeServiceKind::Cfprefsd => {
                    let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                    let ool_payload = if inline_payload.is_none() {
                        pre_ool_payloads.iter().find(|buf| {
                            buf.len() >= 4
                                && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                        })
                    } else {
                        None
                    };
                    let payload = inline_payload.or_else(|| ool_payload.map(|v| v.as_slice()));
                    if let Some(reply) = self.native_cfprefsd.handle_message(payload, reply_port) {
                        Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                    }
                }
                NativeServiceKind::Containermanagerd => {
                    if reply_port != 0 {
                        let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                        let ool_payload = if inline_payload.is_none() {
                            pre_ool_payloads.iter().find(|buf| {
                                buf.len() >= 4
                                    && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                            })
                        } else {
                            None
                        };
                        let payload_opt: Option<&[u8]> =
                            inline_payload.or_else(|| ool_payload.map(|v| v.as_slice()));
                        let mut handled = false;
                        if let Some(payload) = payload_opt {
                            if let Some(reply) = self
                                .native_containermanager
                                .handle_in_process_xpc(payload, reply_port, msg_id, sender)
                            {
                                handled = true;
                                Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                            }
                        }
                        if !handled {
                            let _ = crate::darwin::xpc::enqueue_kernel_notification(
                                sender,
                                reply_port,
                                71,
                                None,
                            );
                        }
                    }
                }
                NativeServiceKind::Notifyd => {
                    let outcome = self.native_notifyd.handle_mig(sender, &bytes);
                    if let Some(reply) = outcome.reply {
                        if reply_port != 0 {
                            Self::queue_parked_xpc_reply(sender, reply_port, reply, 0);
                        }
                    }
                    for delivery in outcome.deliveries {
                        let msg = crate::services::NativeNotifydEngine::build_delivery_message(
                            delivery,
                        );
                        self.send_kernel_notification(
                            delivery.target_pid,
                            delivery.target_port,
                            msg,
                        );
                    }
                }
                NativeServiceKind::FigXpc => {
                    if reply_port != 0 {
                        let op = Self::extract_xpc_payload(&bytes, complex)
                            .and_then(crate::xpc::XpcDecoder::parse_root)
                            .and_then(|root| {
                                crate::xpc::XpcDecoder::dictionary_get(root, b".Operation")
                            })
                            .and_then(crate::xpc::XpcDecoder::integer)
                            .unwrap_or(0);
                        let is_ping = op == 0x2e70_6e67; // FourCC '.png' handshake
                        let is_cre8 = op == 0x6372_6538; // FourCC 'cre8' client create
                        static FIG_LOG_CNT: std::sync::atomic::AtomicU32 =
                            std::sync::atomic::AtomicU32::new(0);
                        if !is_ping
                            && sender.pid != 25
                            && sender.pid != 33
                            && sender.pid != 61
                            && sender.pid != 62
                            && sender.pid != 71
                            && sender.pid != 72
                            && FIG_LOG_CNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 40
                        {
                            let b = (op as u32).to_be_bytes();
                            let c = |x: u8| {
                                if x.is_ascii_graphic() {
                                    x as char
                                } else {
                                    '.'
                                }
                            };
                            crate::darwin::xpc::console_line(
                                sender,
                                format_args!(
                                    "FIG_XPC: pid={} svc={} op=0x{:x} ({}{}{}{}) len={}",
                                    sender.pid,
                                    parked_svc_name.as_deref().unwrap_or("?"),
                                    op,
                                    c(b[0]),
                                    c(b[1]),
                                    c(b[2]),
                                    c(b[3]),
                                    bytes.len(),
                                ),
                            );
                        }
                        let mut reply_buf = [0u8; 256];
                        if let Some(mut builder) =
                            crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                        {
                            builder.set_message_id(0x2000_0000);
                            // FigXPCRemoteClient validates `.ServerCapabilities` bit 0
                            // to skip secondary server-endpoint setup, reads `.Token`,
                            // and returns `.ErrorReturn`. Succeed on '.png' handshake
                            // and 'cre8' client create so clients proceed instead of
                            // aborting early with -12780.
                            let _ = builder.put_uint64(b".ServerCapabilities", 1);
                            let _ = builder.put_int64(b".Token", 1);
                            let _ = builder.put_int64(
                                b".ErrorReturn",
                                if is_ping || is_cre8 { 0 } else { -12780 },
                            );
                            if let Some(len) = builder.finish() {
                                Self::queue_parked_xpc_reply(
                                    sender,
                                    reply_port,
                                    reply_buf[..len].to_vec(),
                                    0,
                                );
                            }
                        }
                    }
                }
                NativeServiceKind::Parked => {
                    let is_cm = parked_svc_name
                        .as_deref()
                        .is_some_and(|s| s.contains("containermanagerd"));
                    if is_cm && reply_port != 0 {
                        let mut cm_handled = false;
                        let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                        let ool_payload = if inline_payload.is_none() {
                            pre_ool_payloads.iter().find(|buf| {
                                buf.len() >= 4
                                    && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                            })
                        } else {
                            None
                        };
                        let payload_opt: Option<&[u8]> = inline_payload
                            .or_else(|| ool_payload.map(|v| v.as_slice()));
                        if let Some(payload) = payload_opt {
                            use crate::services::SystemService;
                            let mut reply_buf = [0u8; 8192];
                            let handled = crate::services::ContainerManagerService::default()
                                .handle_xpc(payload, reply_port, remote_port, sender, &mut reply_buf);
                            if let Some(len) = handled {
                                cm_handled = true;
                                if msg_id == 0x4000_0000 && len >= 24 {
                                    reply_buf[20..24].copy_from_slice(&0x2000_0000u32.to_le_bytes());
                                }
                                Self::queue_parked_xpc_reply(
                                    sender,
                                    reply_port,
                                    reply_buf[..len].to_vec(),
                                    0,
                                );
                            }
                        }
                        if !cm_handled {
                            eprintln!(
                                "[containermanagerd] DROPPED pid={} id={msg_id:#x} cplx={} len={} ools={} rep={reply_port:#x}",
                                sender.pid,
                                u8::from(complex),
                                bytes.len(),
                                pre_ool_payloads.len(),
                            );
                            let _ = crate::darwin::xpc::enqueue_kernel_notification(
                                sender,
                                reply_port,
                                71,
                                None,
                            );
                        }
                        crate::darwin::flight::record_parked_xpc(
                            sender.pid,
                            crate::darwin::flight::current_tid(sender),
                            parked_svc_name.as_deref(),
                            msg_id,
                            complex,
                            remote_port,
                            reply_port,
                            cm_handled,
                            0,
                        );
                        if crate::darwin::trace_ctl::container_enabled(
                            sender.pid,
                            parked_svc_name.as_deref(),
                        ) {
                            eprintln!(
                                "[mach_hub] parked containermanagerd pid={} svc={} id={msg_id:#x} cplx={} rem={remote_port:#x} rep={reply_port:#x} handled={cm_handled}",
                                sender.pid,
                                parked_svc_name.as_deref().unwrap_or("?"),
                                u8::from(complex),
                            );
                        }
                        Self::dealloc_sender_ool(sender, &sender_deallocs);
                        return Some(0);
                    }
                    let is_wp = parked_svc_name
                        .as_deref()
                        .is_some_and(|s| s.contains("wirelessperception"));
                    let is_mg = parked_svc_name
                        .as_deref()
                        .is_some_and(|s| s.contains("mobilegestalt"));
                    let mut parked_handled = false;
                    if (is_wp || is_mg) && msg_id == 0x4000_0000 && reply_port != 0 {
                        let req_root = Self::extract_xpc_payload(&bytes, complex)
                            .and_then(crate::xpc::XpcDecoder::parse_root);
                        let req_f = req_root
                            .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"f"))
                            .and_then(crate::xpc::XpcDecoder::uint64)
                            .unwrap_or(0);
                        let seq = req_root
                            .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"sequence"))
                            .and_then(crate::xpc::XpcDecoder::uint64)
                            .unwrap_or(1);
                        let proxy = req_root
                            .and_then(|r| crate::xpc::XpcDecoder::dictionary_get(r, b"proxynum"))
                            .and_then(crate::xpc::XpcDecoder::uint64)
                            .unwrap_or(1);
                        if crate::darwin::trace_ctl::bootstrap_enabled(
                            sender.pid,
                            parked_svc_name.as_deref(),
                        ) {
                            eprintln!(
                                "[mach_hub] NSXPC reply svc={} f={req_f:#x}->0x22 proxy={proxy} seq={seq} reply_port={reply_port:#x}",
                                parked_svc_name.as_deref().unwrap_or("?")
                            );
                        }
                        let push_cstr = |v: &mut Vec<u8>, s: &[u8]| {
                            if s.len() < 15 {
                                v.push(0x70 | (s.len() as u8));
                            } else {
                                v.push(0x7f);
                                v.push(0x11);
                                v.push(s.len() as u8);
                            }
                            v.extend_from_slice(s);
                        };
                        let push_data = |v: &mut Vec<u8>, d: &[u8]| {
                            if d.len() < 15 {
                                v.push(0x40 | (d.len() as u8));
                            } else {
                                v.push(0x4f);
                                v.push(0x11);
                                v.push(d.len() as u8);
                            }
                            v.extend_from_slice(d);
                        };
                        let mut bplist = Vec::with_capacity(192);
                        bplist.extend_from_slice(b"bplist17");
                        let outer_end_pos = bplist.len() + 1;
                        bplist.push(0xa0); // outer array
                        bplist.extend_from_slice(&0u64.to_le_bytes());
                        bplist.push(0xe0); // null selector (reply)
                        if is_wp {
                            push_cstr(&mut bplist, b"v@?@@\0");
                            let args_end_pos = bplist.len() + 1;
                            bplist.push(0xa0); // arguments array
                            bplist.extend_from_slice(&0u64.to_le_bytes());
                            let dict_end_pos = bplist.len() + 1;
                            bplist.push(0xd0); // envelope dict
                            bplist.extend_from_slice(&0u64.to_le_bytes());
                            push_cstr(&mut bplist, b"$class\0");
                            push_cstr(
                                &mut bplist,
                                b"WirelessPerceptionRuntime.WirelessPerceptionOneShotResultXPCEnvelope\0",
                            );
                            push_cstr(&mut bplist, b"_result\0");
                            push_data(&mut bplist, br#"{"result":{"nilResponse":{}}}"#);
                            let dict_end = (bplist.len() - 1) as u64;
                            bplist[dict_end_pos..dict_end_pos + 8]
                                .copy_from_slice(&dict_end.to_le_bytes());
                            bplist.push(0xe0); // null error
                            let total_end = (bplist.len() - 1) as u64;
                            bplist[args_end_pos..args_end_pos + 8]
                                .copy_from_slice(&total_end.to_le_bytes());
                            bplist[outer_end_pos..outer_end_pos + 8]
                                .copy_from_slice(&total_end.to_le_bytes());
                        } else {
                            // com.apple.mobilegestalt.xpc: `v16@?0@"NSDictionary"8`
                            push_cstr(&mut bplist, b"v@?@\0");
                            let args_end_pos = bplist.len() + 1;
                            bplist.push(0xa0); // arguments array
                            bplist.extend_from_slice(&0u64.to_le_bytes());
                            let dict_end_pos = bplist.len() + 1;
                            bplist.push(0xd0); // empty NSDictionary
                            bplist.extend_from_slice(&0u64.to_le_bytes());
                            push_cstr(&mut bplist, b"$class\0");
                            push_cstr(&mut bplist, b"NSDictionary\0");
                            let dict_end = (bplist.len() - 1) as u64;
                            bplist[dict_end_pos..dict_end_pos + 8]
                                .copy_from_slice(&dict_end.to_le_bytes());
                            let total_end = dict_end;
                            bplist[args_end_pos..args_end_pos + 8]
                                .copy_from_slice(&total_end.to_le_bytes());
                            bplist[outer_end_pos..outer_end_pos + 8]
                                .copy_from_slice(&total_end.to_le_bytes());
                        }
                        let mut reply_buf = [0u8; 512];
                        if let Some(mut builder) =
                            crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                        {
                            builder.set_message_id(0x2000_0000);
                            let _ = builder.put_uint64(b"f", 0x22);
                            let _ = builder.put_uint64(b"proxynum", proxy);
                            let _ = builder.put_uint64(b"sequence", seq);
                            let _ = builder.put_data(b"root", &bplist);
                            if let Some(len) = builder.finish() {
                                parked_handled = true;
                                Self::queue_parked_xpc_reply(
                                    sender,
                                    reply_port,
                                    reply_buf[..len].to_vec(),
                                    0,
                                );
                            }
                        }
                    } else {
                        let inline_payload = Self::extract_xpc_payload(&bytes, complex);
                        let ool_payload = if inline_payload.is_none() {
                            pre_ool_payloads.iter().find(|buf| {
                                buf.len() >= 4
                                    && read_u32(buf, 0) == crate::xpc::XPC_MAGIC
                            })
                        } else {
                            None
                        };
                        let xpc_payload = inline_payload
                            .or_else(|| ool_payload.map(|v| v.as_slice()));
                        let is_nsxpc = xpc_payload
                            .and_then(crate::xpc::XpcDecoder::parse_root)
                            .is_some_and(|r| {
                                crate::xpc::XpcDecoder::dictionary_get(r, b"proxynum").is_some()
                                    || crate::xpc::XpcDecoder::dictionary_get(r, b"root").is_some()
                            });
                        if reply_port != 0 {
                            if is_nsxpc {
                                // NSXPCConnection expects a `root` bplist17 payload; replying with
                                // an empty XPC dict `{}` causes `-[NSXPCDecoder beginReadingFromXPCObject:]`
                                // to throw `NSInvalidArgumentException`. Sending `MACH_NOTIFY_SEND_ONCE`
                                // delivers a clean `NSXPCConnectionInterrupted` error instead.
                                let _ = crate::darwin::xpc::enqueue_kernel_notification(
                                    sender,
                                    reply_port,
                                    71,
                                    None,
                                );
                                parked_handled = true;
                            } else if msg_id != 0 && msg_id < 0x1000_0000 {
                                // Synchronous MIG RPC (e.g. `com.apple.FSEvents` or
                                // `com.apple.PowerManagement.control`): return a 36-byte MIG
                                // error reply (`RetCode = KERN_FAILURE`) rather than a bogus
                                // `0x2000_0000` XPC dictionary.
                                let mut mig_reply = [0u8; 36];
                                mig_reply[0..4].copy_from_slice(&0x1200u32.to_le_bytes());
                                mig_reply[4..8].copy_from_slice(&36u32.to_le_bytes());
                                mig_reply[12..16].copy_from_slice(&reply_port.to_le_bytes());
                                mig_reply[20..24]
                                    .copy_from_slice(&msg_id.wrapping_add(100).to_le_bytes());
                                mig_reply[24..32].copy_from_slice(&[0, 0, 0, 1, 0, 0, 0, 0]);
                                mig_reply[32..36].copy_from_slice(&5u32.to_le_bytes());
                                parked_handled = Self::queue_parked_xpc_reply(
                                    sender,
                                    reply_port,
                                    mig_reply.to_vec(),
                                    0,
                                );
                            } else {
                                let mut reply_buf = [0u8; 128];
                                if let Some(mut builder) =
                                    crate::xpc::XpcReplyBuilder::new_simple(&mut reply_buf, reply_port)
                                {
                                    builder.set_message_id(0x2000_0000);
                                    if let Some(len) = builder.finish() {
                                        parked_handled = true;
                                        Self::queue_parked_xpc_reply(
                                            sender,
                                            reply_port,
                                            reply_buf[..len].to_vec(),
                                            0,
                                        );
                                    }
                                }
                            }
                        } else if is_nsxpc {
                            // Async `NSXPCConnection` calls carry `reply_port == 0` and wait
                            // for a peer reply on `client_event_recv` (or connection interruption).
                            // Deliver `MACH_NOTIFY_NO_SENDERS` (70) to the connection's client
                            // event receive port so `libxpc` raises `XPC_ERROR_CONNECTION_INTERRUPTED`
                            // and unblocks pending reply/error handlers instead of hanging forever.
                            let client_ev = {
                                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                                st.parked_client_event_ports
                                    .remove(&remote_binding.global_id)
                            };
                            if let Some(ev_port) = client_ev {
                                let count = sender.ports.mscount(ev_port).unwrap_or(1).max(1);
                                let _ = sender.ports.take_no_senders(ev_port, ev_port);
                                parked_handled = crate::darwin::xpc::enqueue_kernel_notification(
                                    sender,
                                    ev_port,
                                    70,
                                    Some(count),
                                );
                            }
                        }
                    }
                    crate::darwin::flight::record_parked_xpc(
                        sender.pid,
                        crate::darwin::flight::current_tid(sender),
                        parked_svc_name.as_deref(),
                        msg_id,
                        complex,
                        remote_port,
                        reply_port,
                        parked_handled,
                        0,
                    );
                }
            }
            Self::dealloc_sender_ool(sender, &sender_deallocs);
            return Some(0);
        }

        let Some((dest_pid, dest_local_port)) = state
            .ports
            .get(&remote_binding.global_id)
            .map(|o| (o.owner_pid, o.owner_port))
        else {
            return Some(MACH_SEND_INVALID_DEST);
        };
        if !sim_mode && dest_pid == sender.pid {
            return None;
        }
        let remote_disp = orig_bits & 0x1f;
        let local_disp = (orig_bits >> 8) & 0x1f;
        let orig_local_port = read_u32(&bytes, 12);
        let msg_id = read_u32(&bytes, 20);

        if sim_mode
            && dest_pid == 1
            && (msg_id == 0x4000_0324 || msg_id == 0x4000_00cf)
            && orig_local_port != 0
            && local_disp != 0
        {
            if let Some((parked_name, svc_kind)) = pre_parked_lookup {
                if !state.services.contains_key(parked_name.as_str()) {
                    let parked_gid =
                        if let Some(&gid) = state.parked_services.get(parked_name.as_str()) {
                            gid
                        } else {
                            let gid = self.alloc_global_id();
                            state.ports.insert(
                                gid,
                                PortObject {
                                    owner_pid: 0,
                                    owner_port: 0,
                                    send_holders: Vec::new(),
                                    port_destroyed_notify: None,
                                },
                            );
                            state.parked_ports.insert(gid);
                            state.native_port_kinds.insert(gid, svc_kind);
                            state.port_lookup_names.insert(gid, parked_name.clone());
                            state.parked_services.insert(parked_name, gid);
                        gid
                    };
                    if let Some(send_port) =
                        Self::grant_global_send_locked(&mut state, sender, parked_gid)
                    {
                        Self::consume_sender_send_once_locked(
                            &mut state,
                            sender,
                            remote_port,
                            remote_binding,
                            remote_disp,
                        );
                        let mut reply_buf = [0u8; 512];
                        // In simulator mode both `TASK_AUDIT_TOKEN` and
                        // `encode_trailer_explicit` report `pidversion = 1`.
                        // Passing `sender.thread_id` causes `libxpc` to abort
                        // with "request originated from a different execcnt".
                        let len = crate::xpc::XpcEncoder::build_bootstrap_service_reply(
                            &mut reply_buf,
                            orig_local_port,
                            send_port,
                            sender.pid,
                            1,
                        );
                        write_u32(&mut reply_buf, 20, 0x2000_0000);
                        // Spoof `launchd` (pid=1) in the audit trailer so privileged
                        // `libxpc` bootstrap pipes (`_xpc_pipe_routine_with_flags`)
                        // accept the reply instead of trapping with SIGTRAP.
                        if Self::queue_parked_xpc_reply(
                            sender,
                            orig_local_port,
                            reply_buf[..len].to_vec(),
                            1,
                        ) {
                            drop(state);
                            Self::dealloc_sender_ool(sender, &sender_deallocs);
                            return Some(0);
                        }
                    }
                }
            }
        }

        let receiver: &Process = if dest_pid == sender.pid {
            sender
        } else {
            let Some(&receiver_addr) = state.processes.get(&dest_pid) else {
                return Some(MACH_SEND_INVALID_DEST);
            };
            if receiver_addr == 0 {
                return Some(MACH_SEND_INVALID_DEST);
            }
            // SAFETY: `receiver_addr` is live and non-null for the entire duration we hold `state`.
            unsafe { &*(receiver_addr as *const Process) }
        };

        // 1. Translate sender's reply port (`msgh_local_port`) into receiver's
        //    `msgh_remote_port` per XNU `ipc_kmsg_copyout_header`.
        if orig_local_port != 0 && local_disp != 0 && sim_mode {
            if state.last_reply_context.len() >= 4096 {
                state.last_reply_context.clear();
            }
            state.last_reply_context.insert(
                (sender.pid, orig_local_port),
                ReplyContext {
                    dest_pid,
                    dest_local_port,
                    dest_global_id: remote_binding.global_id,
                    msg_id,
                },
            );
        }
        let mut rollback_ports: Vec<(GlobalPortId, u32)> = Vec::new();
        let (rx_remote_port, rx_remote_disp) = if orig_local_port != 0 && local_disp != 0 {
            match self.translate_port_right_locked_tracked(
                &mut state,
                sender,
                receiver,
                orig_local_port,
                local_disp,
                &mut rollback_ports,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    Self::rollback_translated_ports_locked(&mut state, receiver, &rollback_ports);
                    return Some(err);
                }
            }
        } else {
            (0, 0)
        };

        let rx_local_disp = match remote_disp {
            MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSG_TYPE_MAKE_SEND_ONCE => {
                MACH_MSG_TYPE_MOVE_SEND_ONCE
            }
            _ => MACH_MSG_TYPE_MOVE_SEND,
        };

        // Rewrite Mach header with swapped remote/local ports & dispositions.
        let new_bits = (orig_bits & MACH_MSGH_BITS_COMPLEX)
            | (rx_local_disp << 8)
            | (rx_remote_disp & 0x1f);
        write_u32(&mut bytes, 0, new_bits);
        write_u32(&mut bytes, 8, rx_remote_port);
        write_u32(&mut bytes, 12, dest_local_port);

        // 2. Translate complex descriptors (ports, pre-copied OOL buffers, OOL port arrays).
        let mut ool_segments = Vec::new();
        let mut first_translated_rx_port = 0u32;
        if complex {
            let desc_count = read_u32(&bytes, 24) as usize;
            let mut offset = 28usize;
            for _ in 0..desc_count {
                let desc_type = bytes[offset + 11];
                match desc_type {
                    MACH_MSG_PORT_DESCRIPTOR => {
                        let p_name = read_u32(&bytes, offset);
                        let p_disp = u32::from(bytes[offset + 10]);
                        match self.translate_port_right_locked_tracked(
                            &mut state,
                            sender,
                            receiver,
                            p_name,
                            p_disp,
                            &mut rollback_ports,
                        ) {
                            Ok((new_name, new_disp)) => {
                                if first_translated_rx_port == 0 && new_name != 0 {
                                    first_translated_rx_port = new_name;
                                }
                                write_u32(&mut bytes, offset, new_name);
                                bytes[offset + 10] = new_disp as u8;
                            }
                            Err(err) => {
                                Self::rollback_translated_ports_locked(
                                    &mut state,
                                    receiver,
                                    &rollback_ports,
                                );
                                return Some(err);
                            }
                        }
                        offset += 12;
                    }
                    MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                        let p_name = read_u32(&bytes, offset + 12);
                        let p_disp = u32::from(bytes[offset + 10]);
                        match self.translate_port_right_locked_tracked(
                            &mut state,
                            sender,
                            receiver,
                            p_name,
                            p_disp,
                            &mut rollback_ports,
                        ) {
                            Ok((new_name, new_disp)) => {
                                write_u32(&mut bytes, offset + 12, new_name);
                                bytes[offset + 10] = new_disp as u8;
                            }
                            Err(err) => {
                                Self::rollback_translated_ports_locked(
                                    &mut state,
                                    receiver,
                                    &rollback_ports,
                                );
                                return Some(err);
                            }
                        }
                        offset += 16;
                    }
                    MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                        let ool_copy = bytes[offset + 9];
                        let ool_data = pre_ool_payloads.pop_front().unwrap_or_default();
                        // Receiver owns virtual-copy OOL pages mapped at copyout.
                        bytes[offset + 8] = u8::from(ool_copy == 1);
                        write_u64(&mut bytes, offset, 0);
                        ool_segments.push(DeliveredOolSegment {
                            descriptor_address_offset: offset,
                            data: ool_data,
                        });
                        offset += 16;
                    }
                    MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                        let p_disp = u32::from(bytes[offset + 10]);
                        let count = read_u32(&bytes, offset + 12) as usize;
                        let mut raw_ports = pre_ool_payloads.pop_front().unwrap_or_default();
                        let mut out_disp = copyin_result_disposition(p_disp).unwrap_or(p_disp);
                        for i in 0..count {
                            let p_name = read_u32(&raw_ports, i * 4);
                            match self.translate_port_right_locked_tracked(
                                &mut state,
                                sender,
                                receiver,
                                p_name,
                                p_disp,
                                &mut rollback_ports,
                            ) {
                                Ok((new_name, new_disp)) => {
                                    write_u32(&mut raw_ports, i * 4, new_name);
                                    if p_name != 0 {
                                        out_disp = new_disp;
                                    }
                                }
                                Err(err) => {
                                    Self::rollback_translated_ports_locked(
                                        &mut state,
                                        receiver,
                                        &rollback_ports,
                                    );
                                    return Some(err);
                                }
                            }
                        }
                        bytes[offset + 10] = out_disp as u8;
                        write_u64(&mut bytes, offset, 0);
                        ool_segments.push(DeliveredOolSegment {
                            descriptor_address_offset: offset,
                            data: raw_ports,
                        });
                        offset += 16;
                    }
                    _ => {
                        Self::rollback_translated_ports_locked(
                            &mut state,
                            receiver,
                            &rollback_ports,
                        );
                        return Some(MACH_SEND_INVALID_DATA);
                    }
                }
            }
        }

        // 3. Consume sender's send-once right if this was a one-shot reply.
        Self::consume_sender_send_once_locked(
            &mut state,
            sender,
            remote_port,
            remote_binding,
            remote_disp,
        );

        // 4. Deliver into receiver's VPM inbox and wake receiver's mach_msg +
        //    kevent(EVFILT_MACHPORT) workloop!
        const LOG_VPM_IPC: bool = false;
        static ROUTE_LOG_COUNT: AtomicU64 = AtomicU64::new(0);
        if LOG_VPM_IPC && ROUTE_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 60 {
            let msg_id = read_u32(&bytes, 20);
            let msg_bits = read_u32(&bytes, 0);
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "VPM route: pid={} -> pid={} id=0x{:x} bits=0x{:x} size={} dest=0x{:x} reply=0x{:x}",
                    sender.pid,
                    dest_pid,
                    msg_id,
                    msg_bits,
                    bytes.len(),
                    dest_local_port,
                    rx_remote_port,
                ),
            );
        }
        let sender_role = Self::cached_process_role_locked(&mut state, sender.pid);
        let dest_role = Self::cached_process_role_locked(&mut state, dest_pid);
        {
            let msg_id = read_u32(&bytes, 20);
            // Track launchd XPC lookup/checkin service names only on bootstrap lookup/checkin requests.
            if dest_pid == 1
                && rx_remote_port != 0
                && (msg_id == 0x4000_0324 || msg_id == 0x4000_0327)
                && state.pending_lookups.len() < 512
            {
                let name_hint = bytes
                    .windows(5)
                    .position(|w| w == b"name\0")
                    .and_then(|p| {
                        let tail = &bytes[p + 5..];
                        tail.windows(10).position(|w| w == b"com.apple.").map(|q| &tail[q..])
                    })
                    .or_else(|| {
                        bytes
                            .windows(10)
                            .position(|w| w == b"com.apple.")
                            .map(|q| &bytes[q..])
                    })
                    .map(|slice| {
                        let end = slice
                            .iter()
                            .position(|&b| !(0x21..=0x7e).contains(&b))
                            .unwrap_or(slice.len())
                            .min(64);
                        String::from_utf8_lossy(&slice[..end]).into_owned()
                    });
                if let Some(svc) = name_hint {
                    if let Some(gid) = state.bindings.get(&(1, rx_remote_port)).map(|b| b.global_id) {
                        state.pending_lookups.insert(gid, svc);
                    }
                }
            } else if sender.pid == 1 {
                if let Some(svc) = state.pending_lookups.remove(&remote_binding.global_id) {
                    let mut svc_hash: u64 = 0xcbf2_9ce4_8422_2325;
                    for &b in svc.as_bytes() {
                        svc_hash ^= u64::from(b);
                        svc_hash = svc_hash.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    if first_translated_rx_port != 0 {
                        state.absent_lookup_rates.remove(&(dest_pid, svc_hash));
                        if state.port_lookup_names.len() < 4096 {
                            if let Some(gid) = state
                                .bindings
                                .get(&(dest_pid, first_translated_rx_port))
                                .map(|b| b.global_id)
                            {
                                state.port_lookup_names.insert(gid, svc);
                            }
                        }
                    } else {
                        let has_error = Self::extract_xpc_payload(&bytes, complex)
                            .and_then(crate::xpc::XpcDecoder::parse_root)
                            .and_then(|root| {
                                crate::xpc::XpcDecoder::dictionary_get(root, b"error")
                            })
                            .and_then(crate::xpc::XpcDecoder::integer)
                            .is_some_and(|e| e != 0);
                        if has_error {
                            let now = std::time::Instant::now();
                            if state.absent_lookup_rates.len() > 1024 {
                                state
                                    .absent_lookup_rates
                                    .retain(|_, (t, _)| now.duration_since(*t).as_secs() < 5);
                            }
                            let entry = state
                                .absent_lookup_rates
                                .entry((dest_pid, svc_hash))
                                .or_insert((now, 0));
                            if now.duration_since(entry.0).as_secs() >= 2 {
                                entry.0 = now;
                                entry.1 = 1;
                            } else {
                                entry.1 = entry.1.saturating_add(1);
                            }
                        }
                    }
                }
            }
            if state.hot_pair_logged < 8 {
                let now = std::time::Instant::now();
                let expired = state
                    .hot_pair_window_start
                    .is_none_or(|t| now.duration_since(t) >= std::time::Duration::from_secs(2));
                if expired {
                    state.hot_pair_window_start = Some(now);
                    state.hot_pair_counts.clear();
                }
                let cnt = state
                    .hot_pair_counts
                    .entry((sender.pid, dest_pid))
                    .or_insert(0);
                *cnt = cnt.saturating_add(1);
                if *cnt == 300 {
                    state.hot_pair_logged = state.hot_pair_logged.saturating_add(1);
                    let src_exe = crate::darwin::vpm_proc::executable_of(sender.pid);
                    let dst_exe = crate::darwin::vpm_proc::executable_of(dest_pid);
                    let svc = state
                        .port_lookup_names
                        .get(&remote_binding.global_id)
                        .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
                        .map(String::as_str)
                        .unwrap_or("?");
                    let end = bytes.len().min(192);
                    let mut ascii = String::with_capacity(end.saturating_sub(24));
                    for &b in bytes.get(24..end).unwrap_or(&[]) {
                        ascii.push(if (0x20..=0x7e).contains(&b) {
                            b as char
                        } else {
                            '.'
                        });
                    }
                    crate::darwin::xpc::console_line(
                        sender,
                        format_args!(
                            "SimMachHotPair: pid={}({}) -> pid={}({}) id=0x{:x} port=0x{:x} svc={} len={} ascii={}",
                            sender.pid,
                            src_exe.rsplit('/').next().unwrap_or(&src_exe),
                            dest_pid,
                            dst_exe.rsplit('/').next().unwrap_or(&dst_exe),
                            msg_id,
                            dest_local_port,
                            svc,
                            bytes.len(),
                            ascii
                        ),
                    );
                }
            }
            if (msg_id == 0x7730_3074 || msg_id == 0x7749_4e74) && first_translated_rx_port != 0 {
                Self::propagate_conn_service_name_locked(
                    &mut state,
                    remote_binding.global_id,
                    dest_pid,
                    first_translated_rx_port,
                );
            }
            if (0x9d6c..=0x9dce).contains(&msg_id) && bytes.len() >= 36 {
                let retcode = read_u32(&bytes, 32) as i32;
                if retcode != 0 {
                    crate::darwin::xpc::console_line(
                        sender,
                        format_args!(
                            "SimCARenderReply err: pid={} -> pid={} id=0x{:x} ret={} len={}",
                            sender.pid, dest_pid, msg_id, retcode, bytes.len()
                        ),
                    );
                }
            }
        }
        if dest_pid == 1 && sender.pid > 1 {
            static TO_L_CNT: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            let n = TO_L_CNT.fetch_add(1, Ordering::Relaxed);
            if n >= 2000 && n % 2000 == 0 {
                let msg_id = read_u32(&bytes, 20);
                let svc = bytes
                    .windows(10)
                    .position(|w| w == b"com.apple.")
                    .map(|p| {
                        let slice = &bytes[p..bytes.len().min(p + 64)];
                        let end = slice
                            .iter()
                            .position(|&b| !(0x21..=0x7e).contains(&b))
                            .unwrap_or(slice.len());
                        String::from_utf8_lossy(&slice[..end]).into_owned()
                    })
                    .unwrap_or_else(|| "?".to_string());
                crate::darwin::xpc::console_line(
                    sender,
                    format_args!(
                        "SimToLaunchd pid={} n={} id=0x{:x} len={} svc={}",
                        sender.pid,
                        n,
                        msg_id,
                        bytes.len(),
                        svc
                    ),
                );
            }
        }
        // Generic absent-service storm controller (zero hardcoded service/process
        // names): only throttle lookups for services where `launchd` itself
        // returned `error != 0` with no port > 8 times within a 2s window.
        // Live services (which resolve to a port) always have 0ms delay.
        let (absent_storm_sleep_ms, absent_storm_log): (u64, Option<(String, u32)>) = if dest_pid
            == 1
            && sender.pid > 1
            && bytes.len() >= 48
            && read_u32(&bytes, 20) == MiscMachRoutine::DomainLookupEndpointPipe.raw()
        {
            let maybe_name = Self::extract_xpc_payload(&bytes, complex)
                .and_then(crate::xpc::XpcDecoder::parse_root)
                .and_then(|root| {
                    let routine = crate::xpc::XpcDecoder::dictionary_get(root, b"routine")
                        .and_then(crate::xpc::XpcDecoder::integer);
                    if is_launchd_check_in_routine(routine) {
                        return None;
                    }
                    crate::xpc::XpcDecoder::dictionary_get(root, b"name")
                        .and_then(crate::xpc::XpcDecoder::string)
                        .map(|s| s.trim_end_matches('\0'))
                })
                .filter(|name| !name.is_empty());
            if let Some(svc_name) = maybe_name {
                let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                for &b in svc_name.as_bytes() {
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                let now = std::time::Instant::now();
                if let Some(&(t, cnt)) = state.absent_lookup_rates.get(&(sender.pid, h)) {
                    if now.duration_since(t).as_secs() < 2 && cnt > 8 {
                        let log = if cnt == 9 || cnt % 50 == 9 {
                            Some((svc_name.to_string(), cnt))
                        } else {
                            None
                        };
                        (200, log)
                    } else {
                        (0, None)
                    }
                } else {
                    (0, None)
                }
            } else {
                (0, None)
            }
        } else {
            (0, None)
        };
        let secd_log_snapshot = if !bytes.is_empty()
            && (sender_role & ROLE_SECURITYD) != 0
            && (dest_role & ROLE_MOBILEACTIVATIOND) != 0
        {
            static SECD_REPLY_LOG_COUNT: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            if SECD_REPLY_LOG_COUNT.load(Ordering::Relaxed) < 8
                && bytes.windows(b"error".len()).any(|w| w == b"error")
                && SECD_REPLY_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 8
            {
                let msg_id = read_u32(&bytes, 20);
                let start = bytes
                    .windows(b"NSDescription".len())
                    .position(|w| w == b"NSDescription")
                    .unwrap_or_else(|| bytes.len().min(24));
                let end = bytes.len().min(start + 180);
                Some((msg_id, bytes.len(), bytes[start..end].to_vec()))
            } else {
                None
            }
        } else {
            None
        };
        let obs_msg_id = read_u32(&bytes, 20);
        if let Some(obs_routine) =
            NotifyRoutine::from_raw(obs_msg_id).filter(|r| r.is_observed())
        {
            let obs_port = if obs_routine.is_reply() {
                dest_local_port
            } else {
                read_u32(&bytes, 8)
            };
            let obs_gid = if obs_port != 0 {
                state
                    .bindings
                    .get(&(dest_pid, obs_port))
                    .map(|b| b.global_id.0)
                    .unwrap_or(0)
            } else {
                0
            };
            crate::services::locationd::observe_notifyd_ipc(
                obs_routine,
                obs_gid,
                dest_pid,
                dest_local_port,
                &bytes,
            );
        }
        let flight_svc = state
            .port_lookup_names
            .get(&remote_binding.global_id)
            .or_else(|| state.pending_lookups.get(&remote_binding.global_id))
            .map(String::as_str);
        let delivered = DeliveredMessage {
            dest_port: dest_local_port,
            bytes,
            ool_segments,
            auxiliary: auxiliary.to_vec(),
            sender_pid: sender.pid,
            sender_uid: crate::darwin::vpm_proc::effective_uid(sender),
            sender_tid: sender.thread_id as u32,
        };
        if !receiver.vpm_inbox.push(delivered) {
            crate::darwin::flight::record_mach_send(
                sender.pid,
                crate::darwin::flight::current_tid(sender),
                flight_svc,
                obs_msg_id,
                complex,
                remote_port,
                orig_local_port,
                false,
                0x1000_0004,
            );
            Self::rollback_translated_ports_locked(&mut state, receiver, &rollback_ports);
            return Some(0x1000_0004); // MACH_SEND_TIMED_OUT (queue full)
        }
        crate::darwin::flight::record_mach_send(
            sender.pid,
            crate::darwin::flight::current_tid(sender),
            flight_svc,
            obs_msg_id,
            complex,
            remote_port,
            orig_local_port,
            true,
            0,
        );
        if crate::darwin::trace_ctl::enabled(
            crate::darwin::trace_ctl::TRACE_MACH,
            sender.pid,
            flight_svc,
        ) {
            eprintln!(
                "[mach_hub] send pid={}->{} svc={} id={obs_msg_id:#x} cplx={} rem={remote_port:#x} rep={orig_local_port:#x}",
                sender.pid,
                dest_pid,
                flight_svc.unwrap_or("-"),
                u8::from(complex),
            );
        }
        receiver.workqueue.machport_message_arrived(&receiver.ports, dest_local_port);
        receiver.workqueue.dispatch_manager_message_arrived();
        receiver.xpc.notify();
        drop(state);
        if let Some((svc_name, cnt)) = absent_storm_log {
            let exe = crate::darwin::vpm_proc::executable_of(sender.pid);
            let short_exe = exe.rsplit('/').next().unwrap_or(&exe);
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimAbsentStorm: pid={}({short_exe}) svc={svc_name} count={cnt} sleepMs={absent_storm_sleep_ms}",
                    sender.pid
                ),
            );
        }
        if absent_storm_sleep_ms > 0 {
            if let (Some(leave), Some(enter)) = (sender.wait_leave, sender.wait_enter) {
                unsafe { leave() };
                std::thread::sleep(std::time::Duration::from_millis(absent_storm_sleep_ms));
                unsafe { enter() };
            } else {
                std::thread::sleep(std::time::Duration::from_millis(absent_storm_sleep_ms));
            }
        }
        if let Some((msg_id, total_len, tail_bytes)) = secd_log_snapshot {
            let mut ascii = String::with_capacity(tail_bytes.len());
            for b in tail_bytes {
                ascii.push(if (0x20..=0x7e).contains(&b) {
                    b as char
                } else {
                    '.'
                });
            }
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimSecdReply: pid={} -> pid={} id=0x{:x} len={} tail={}",
                    sender.pid, dest_pid, msg_id, total_len, ascii
                ),
            );
        }
        Self::dealloc_sender_ool(sender, &sender_deallocs);
        Some(0)
    }

    /// Wake `EVFILT_PROC` / signal waiters across live virtual processes when a
    /// virtual process forks, execs, or exits (`parent_pid` receives `SIGCHLD` on exit).
    pub fn notify_process_state_change(&self, parent_pid: u32, is_exit: bool) {
        let state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (&pid, &ptr) in &state.processes {
            if ptr == 0 {
                continue;
            }
            let proc_ref = unsafe { &*(ptr as *const Process) };
            proc_ref.workqueue.dispatch_manager_message_arrived();
            proc_ref.workqueue.wake_workers();
            if is_exit && parent_pid != 0 && pid == parent_pid {
                proc_ref.workqueue.deliver_signal(20); // SIGCHLD
                crate::darwin::semwait::notify_signal(proc_ref);
            } else {
                proc_ref.xpc.notify();
            }
        }
    }

    fn ensure_global_port_locked(
        &self,
        state: &mut HubState,
        owner: &Process,
        local_port: u32,
    ) -> Result<GlobalPortId, u32> {
        if let Some(binding) = state.bindings.get(&(owner.pid, local_port)) {
            return Ok(binding.global_id);
        }
        if local_port == 0x103 {
            // IdentityPort::Task — bind to the process's canonical task port so
            // cross-VPM `CARenderServer` `_XRegisterClient` transfers resolve via
            // `pid_for_task` and fire `MACH_NOTIFY_DEAD_NAME` when the client exits.
            let id = if let Some(&existing) = state.task_ports_by_pid.get(&owner.pid) {
                existing
            } else {
                let id = self.alloc_global_id();
                state.ports.insert(
                    id,
                    PortObject {
                        owner_pid: owner.pid,
                        owner_port: 0x103,
                        send_holders: vec![(owner.pid, 0x103)],
                        port_destroyed_notify: None,
                    },
                );
                state.task_ports_by_pid.insert(owner.pid, id);
                state.task_pids_by_port.insert(id, owner.pid);
                id
            };
            state
                .bindings
                .entry((owner.pid, 0x103))
                .or_insert(PortBinding {
                    global_id: id,
                    is_send_once: false,
                });
            if let Some(obj) = state.ports.get_mut(&id) {
                if !obj.send_holders.contains(&(owner.pid, 0x103)) {
                    obj.send_holders.push((owner.pid, 0x103));
                }
            }
            return Ok(id);
        }
        if owner.ports.has_receive(local_port) {
            let id = self.alloc_global_id();
            state.ports.insert(
                id,
                PortObject {
                    owner_pid: owner.pid,
                    owner_port: local_port,
                    send_holders: Vec::new(),
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (owner.pid, local_port),
                PortBinding {
                    global_id: id,
                    is_send_once: false,
                },
            );
            return Ok(id);
        }
        // Kernel/service send rights (e.g. Host, Task, IOKit object ports) have
        // `has_send` without a local receive right; promote them into a kernel-owned
        // global port object so passing them across XPC/MIG never fails with
        // `MACH_SEND_INVALID_RIGHT` (0x1000000a).
        if owner.ports.has_send(local_port) {
            let id = self.alloc_global_id();
            state.ports.insert(
                id,
                PortObject {
                    owner_pid: 0,
                    owner_port: 0,
                    send_holders: vec![(owner.pid, local_port)],
                    port_destroyed_notify: None,
                },
            );
            state.bindings.insert(
                (owner.pid, local_port),
                PortBinding {
                    global_id: id,
                    is_send_once: false,
                },
            );
            return Ok(id);
        }
        if let Some(target) = owner.ports.send_once_target(local_port) {
            return self.ensure_global_port_locked(state, owner, target);
        }
        Err(MACH_SEND_INVALID_RIGHT)
    }

    fn rollback_translated_ports_locked(
        state: &mut HubState,
        receiver: &Process,
        created: &[(GlobalPortId, u32)],
    ) {
        for &(gid, port) in created.iter().rev() {
            state.bindings.remove(&(receiver.pid, port));
            if let Some(obj) = state.ports.get_mut(&gid) {
                obj.send_holders
                    .retain(|&(p, n)| !(p == receiver.pid && n == port));
            }
            if !receiver.ports.discard_send_once(port) {
                let _ = receiver.ports.deallocate(port);
            }
        }
    }

    fn translate_port_right_locked_tracked(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
        rollback: &mut Vec<(GlobalPortId, u32)>,
    ) -> Result<(u32, u32), u32> {
        self.translate_port_right_locked_impl(
            state,
            sender,
            receiver,
            sender_port,
            disposition,
            Some(rollback),
        )
    }

    fn translate_port_right_locked(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
    ) -> Result<(u32, u32), u32> {
        self.translate_port_right_locked_impl(state, sender, receiver, sender_port, disposition, None)
    }

    fn translate_port_right_locked_impl(
        &self,
        state: &mut HubState,
        sender: &Process,
        receiver: &Process,
        sender_port: u32,
        disposition: u32,
        mut created_rx: Option<&mut Vec<(GlobalPortId, u32)>>,
    ) -> Result<(u32, u32), u32> {
        // XNU `ipc_kmsg_copyin_port_descriptor`: `!MACH_PORT_VALID(name)`
        // (`MACH_PORT_NULL = 0` and `MACH_PORT_DEAD = 0xffff_ffff`) bypasses
        // `ipc_object_copyin` and passes straight through with `copyin_type(disp)`.
        if sender_port == 0 {
            return Ok((0, copyin_result_disposition(disposition).unwrap_or(0)));
        }
        if sender_port == u32::MAX {
            let out_disp =
                copyin_result_disposition(disposition).ok_or(MACH_SEND_INVALID_RIGHT)?;
            return Ok((if out_disp == 0 { 0 } else { u32::MAX }, out_disp));
        }
        // XNU `MACH_MSG_TYPE_DISPOSE_*`: consume sender's right and deliver NULL.
        if matches!(
            disposition,
            MACH_MSG_TYPE_DISPOSE_RECEIVE
                | MACH_MSG_TYPE_DISPOSE_SEND
                | MACH_MSG_TYPE_DISPOSE_SEND_ONCE
        ) {
            match disposition {
                MACH_MSG_TYPE_DISPOSE_RECEIVE => {
                    let _ = sender.ports.destroy(sender_port);
                }
                MACH_MSG_TYPE_DISPOSE_SEND => {
                    let _ = sender.ports.deallocate(sender_port);
                }
                MACH_MSG_TYPE_DISPOSE_SEND_ONCE => {
                    let _ = sender.ports.deallocate(sender_port);
                }
                _ => {}
            }
            return Ok((0, 0));
        }
        // XNU `ipc_object_copyin` (`IPC_OBJECT_COPYIN_FLAGS_DEADOK`): sending a
        // `DEAD_NAME` entry with `COPY_SEND`, `MOVE_SEND`, or `MOVE_SEND_ONCE`
        // succeeds and copies out to the receiver as `MACH_PORT_DEAD` (`u32::MAX`).
        if matches!(
            disposition,
            MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_MOVE_SEND_ONCE
        ) && sender.ports.port_type(sender_port) == Ok(MACH_PORT_TYPE_DEAD_NAME)
        {
            if matches!(
                disposition,
                MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_MOVE_SEND_ONCE
            ) {
                let _ = sender.ports.modify_dead_name_refs(sender_port, -1);
            }
            let out_disp = copyin_result_disposition(disposition).unwrap_or(MACH_MSG_TYPE_MOVE_SEND);
            return Ok((u32::MAX, out_disp));
        }
        let res = match disposition {
            MACH_MSG_TYPE_MOVE_RECEIVE => {
                if !sender.ports.has_receive(sender_port) {
                    return Err(MACH_SEND_INVALID_RIGHT);
                }
                if sender.pid == receiver.pid {
                    let _ = self.ensure_global_port_locked(state, sender, sender_port)?;
                    return Ok((sender_port, MACH_MSG_TYPE_MOVE_RECEIVE));
                }
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let new_recv = Self::allocate_or_upgrade_receive_locked(state, global_id, receiver)
                    .ok_or(MACH_SEND_INVALID_DEST)?;
                // Transfer receive ownership to receiver. If sender still holds
                // send refs to this port, keep its binding pointing to `global_id`
                // so future sends route to the new owner!
                sender.ports.revoke_receive_keep_send(sender_port);
                let sender_kept_send = sender.ports.has_send(sender_port);
                if !sender_kept_send {
                    state.bindings.remove(&(sender.pid, sender_port));
                }
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.owner_pid = receiver.pid;
                    obj.owner_port = new_recv;
                    if sender_kept_send
                        && !obj.send_holders.contains(&(sender.pid, sender_port))
                    {
                        obj.send_holders.push((sender.pid, sender_port));
                    }
                }
                // Drain already-queued VPM messages before modifying bindings, re-translate
                // every embedded reply/descriptor port right from `sender` (e.g. `launchd`)
                // into `receiver` (e.g. checked-in daemon), and wake `receiver`!
                let drained = sender.vpm_inbox.drain_for_port(sender_port);
                let had_queued = !drained.is_empty();
                for mut queued in drained {
                    self.retranslate_queued_message_locked(
                        state,
                        sender,
                        receiver,
                        &mut queued,
                        new_recv,
                    );
                    let _ = receiver.vpm_inbox.push(queued);
                }
                if had_queued {
                    receiver.workqueue.machport_message_arrived(&receiver.ports, new_recv);
                    receiver.xpc.notify();
                }
                Ok((new_recv, MACH_MSG_TYPE_MOVE_RECEIVE))
            }
            MACH_MSG_TYPE_MAKE_SEND | MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MOVE_SEND => {
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let Some(obj) = state.ports.get_mut(&global_id) else {
                    return Err(MACH_SEND_INVALID_RIGHT);
                };
                let target_port = if obj.owner_pid == receiver.pid {
                    let p = obj.owner_port;
                    receiver.ports.acquire_send(p);
                    p
                } else if let Some(&(_, existing)) = obj.send_holders.iter().find(|&&(p, n)| {
                    p == receiver.pid
                        && state
                            .bindings
                            .get(&(p, n))
                            .is_some_and(|b| b.global_id == global_id && !b.is_send_once)
                        && receiver.ports.has_send(n)
                }) {
                    receiver.ports.acquire_send(existing);
                    existing
                } else {
                    let new_send = receiver
                        .ports
                        .construct_send()
                        .ok_or(MACH_SEND_INVALID_DEST)?;
                    crate::darwin::iokit_sim::remove_port(receiver.pid, new_send);
                    obj.send_holders.push((receiver.pid, new_send));
                    state.bindings.insert(
                        (receiver.pid, new_send),
                        PortBinding {
                            global_id,
                            is_send_once: false,
                        },
                    );
                    if let Some(ref mut list) = created_rx {
                        list.push((global_id, new_send));
                    }
                    new_send
                };
                if disposition == MACH_MSG_TYPE_MAKE_SEND {
                    sender.ports.note_make_send(sender_port);
                }
                if disposition == MACH_MSG_TYPE_MOVE_SEND {
                    let _ = sender.ports.deallocate(sender_port);
                    if !sender.ports.has_send(sender_port) {
                        if !sender.ports.has_receive(sender_port) {
                            state.bindings.remove(&(sender.pid, sender_port));
                            if let Some(o) = state.ports.get_mut(&global_id) {
                                o.send_holders
                                    .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                            }
                        } else {
                            Self::check_no_senders_locked(state, sender, sender_port, 0);
                        }
                    }
                }
                Ok((target_port, MACH_MSG_TYPE_MOVE_SEND))
            }
            MACH_MSG_TYPE_MAKE_SEND_ONCE | MACH_MSG_TYPE_MOVE_SEND_ONCE => {
                let global_id = self.ensure_global_port_locked(state, sender, sender_port)?;
                let new_so = receiver
                    .ports
                    .allocate_external_send_once()
                    .ok_or(MACH_SEND_INVALID_DEST)?;
                crate::darwin::iokit_sim::remove_port(receiver.pid, new_so);
                if let Some(obj) = state.ports.get_mut(&global_id) {
                    obj.send_holders.push((receiver.pid, new_so));
                }
                state.bindings.insert(
                    (receiver.pid, new_so),
                    PortBinding {
                        global_id,
                        is_send_once: true,
                    },
                );
                if let Some(ref mut list) = created_rx {
                    list.push((global_id, new_so));
                }
                if disposition == MACH_MSG_TYPE_MOVE_SEND_ONCE {
                    if sender.ports.send_once_target(sender_port).is_some() {
                        state.bindings.remove(&(sender.pid, sender_port));
                        if let Some(o) = state.ports.get_mut(&global_id) {
                            o.send_holders
                                .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                        }
                        let _ = sender.ports.discard_send_once(sender_port);
                    } else if sender.ports.has_receive(sender_port)
                        && state
                            .bindings
                            .get(&(sender.pid, sender_port))
                            .is_none_or(|b| !b.is_send_once)
                    {
                        let _ = sender.ports.consume_self_send_once(sender_port);
                    } else {
                        state.bindings.remove(&(sender.pid, sender_port));
                        if let Some(o) = state.ports.get_mut(&global_id) {
                            o.send_holders
                                .retain(|&(p, n)| !(p == sender.pid && n == sender_port));
                        }
                        let _ = sender.ports.deallocate(sender_port);
                    }
                }
                Ok((new_so, MACH_MSG_TYPE_MOVE_SEND_ONCE))
            }
            _ => Err(MACH_SEND_INVALID_RIGHT),
        };
        if let Err(err) = res {
            crate::darwin::xpc::console_line(
                sender,
                format_args!(
                    "SimMachRightErr: pid={} -> pid={} port=0x{:x} disp={} ptype={:?} err=0x{:x}",
                    sender.pid,
                    receiver.pid,
                    sender_port,
                    disposition,
                    sender.ports.port_type(sender_port),
                    err
                ),
            );
        }
        res
    }

    fn propagate_conn_service_name_locked(
        state: &mut HubState,
        parent_gid: GlobalPortId,
        dest_pid: u32,
        child_rx_port: u32,
    ) {
        if let Some(parent_svc) = state.port_lookup_names.get(&parent_gid).cloned() {
            let child_gid = state
                .bindings
                .get(&(dest_pid, child_rx_port))
                .map(|b| b.global_id)
                .or_else(|| {
                    state.ports.iter().find_map(|(&gid, obj)| {
                        (obj.owner_pid == dest_pid && obj.owner_port == child_rx_port)
                            .then_some(gid)
                    })
                });
            if let Some(child_gid) = child_gid {
                state
                    .port_lookup_names
                    .entry(child_gid)
                    .or_insert_with(|| format!("conn:{parent_svc}"));
            }
        }
    }

    fn retranslate_queued_message_locked(
        &self,
        state: &mut HubState,
        old_owner: &Process,
        new_owner: &Process,
        queued: &mut DeliveredMessage,
        new_recv: u32,
    ) {
        queued.dest_port = new_recv;
        if queued.bytes.len() < 24 {
            return;
        }
        write_u32(&mut queued.bytes, 12, new_recv);
        let bits = read_u32(&queued.bytes, 0);
        let remote_disp = bits & 0x1f;
        let complex = bits & MACH_MSGH_BITS_COMPLEX != 0;
        let remote_port = read_u32(&queued.bytes, 8);
        if remote_port != 0 && remote_disp != 0 {
            match self.translate_port_right_locked(
                state,
                old_owner,
                new_owner,
                remote_port,
                remote_disp,
            ) {
                Ok((new_remote, new_disp)) => {
                    let updated_bits = (bits & !0x1f) | (new_disp & 0x1f);
                    write_u32(&mut queued.bytes, 0, updated_bits);
                    write_u32(&mut queued.bytes, 8, new_remote);
                }
                Err(_) => {
                    write_u32(&mut queued.bytes, 0, bits & !0x1f);
                    write_u32(&mut queued.bytes, 8, 0);
                }
            }
        }
        if !complex || queued.bytes.len() < 28 {
            return;
        }
        let desc_count = read_u32(&queued.bytes, 24) as usize;
        let mut offset = 28usize;
        for _ in 0..desc_count {
            if offset + 12 > queued.bytes.len() {
                break;
            }
            let desc_type = queued.bytes[offset + 11];
            match desc_type {
                MACH_MSG_PORT_DESCRIPTOR => {
                    let p_name = read_u32(&queued.bytes, offset);
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    if p_name != 0 && p_disp != 0 {
                        if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                            state, old_owner, new_owner, p_name, p_disp,
                        ) {
                            write_u32(&mut queued.bytes, offset, new_name);
                            queued.bytes[offset + 10] = new_disp as u8;
                        } else {
                            write_u32(&mut queued.bytes, offset, 0);
                        }
                    }
                    offset += 12;
                }
                MACH_MSG_GUARDED_PORT_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    let p_name = read_u32(&queued.bytes, offset + 12);
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    if p_name != 0 && p_disp != 0 {
                        if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                            state, old_owner, new_owner, p_name, p_disp,
                        ) {
                            write_u32(&mut queued.bytes, offset + 12, new_name);
                            queued.bytes[offset + 10] = new_disp as u8;
                        } else {
                            write_u32(&mut queued.bytes, offset + 12, 0);
                        }
                    }
                    offset += 16;
                }
                MACH_MSG_OOL_DESCRIPTOR | MACH_MSG_OOL_VOLATILE_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    offset += 16;
                }
                MACH_MSG_OOL_PORTS_DESCRIPTOR => {
                    if offset + 16 > queued.bytes.len() {
                        break;
                    }
                    let p_disp = u32::from(queued.bytes[offset + 10]);
                    let count = read_u32(&queued.bytes, offset + 12) as usize;
                    if let Some(seg_idx) = queued
                        .ool_segments
                        .iter()
                        .position(|s| s.descriptor_address_offset == offset)
                    {
                        let mut out_disp = p_disp;
                        for i in 0..count {
                            if (i + 1) * 4 > queued.ool_segments[seg_idx].data.len() {
                                break;
                            }
                            let p_name = read_u32(&queued.ool_segments[seg_idx].data, i * 4);
                            if p_name != 0 && p_disp != 0 {
                                if let Ok((new_name, new_disp)) = self.translate_port_right_locked(
                                    state, old_owner, new_owner, p_name, p_disp,
                                ) {
                                    write_u32(&mut queued.ool_segments[seg_idx].data, i * 4, new_name);
                                    out_disp = new_disp;
                                } else {
                                    write_u32(&mut queued.ool_segments[seg_idx].data, i * 4, 0);
                                }
                            }
                        }
                        queued.bytes[offset + 10] = out_disp as u8;
                    }
                    offset += 16;
                }
                _ => break,
            }
        }
    }
}

#[inline]
fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]))
}

#[inline]
fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]))
}

#[inline]
fn write_u32(bytes: &mut [u8], at: usize, val: u32) {
    if at + 4 <= bytes.len() {
        bytes[at..at + 4].copy_from_slice(&val.to_le_bytes());
    }
}

#[inline]
fn write_u64(bytes: &mut [u8], at: usize, val: u64) {
    if at + 8 <= bytes.len() {
        bytes[at..at + 8].copy_from_slice(&val.to_le_bytes());
    }
}

pub(crate) fn format_services_report(filter: Option<&str>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut rows: Vec<(String, u32, String)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (gid, name) in &state.port_lookup_names {
        if let Some(f) = filter {
            if !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let owner_pid = state.ports.get(gid).map(|p| p.owner_pid).unwrap_or(0);
        let kind = if let Some(nk) = state.native_port_kinds.get(gid) {
            format!("native:{nk:?}")
        } else if state.parked_ports.contains(gid) {
            "parked".to_string()
        } else {
            "live".to_string()
        };
        rows.push((name.clone(), owner_pid, kind));
    }
    for (name, gid) in &state.parked_services {
        if let Some(f) = filter {
            if !name.contains(f) {
                continue;
            }
        }
        if !seen.insert(name.clone()) {
            continue;
        }
        let kind = state
            .native_port_kinds
            .get(gid)
            .map(|nk| format!("native:{nk:?}"))
            .unwrap_or_else(|| "parked".to_string());
        rows.push((name.clone(), 0, kind));
    }
    drop(state);
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = format!("{:<6} {:<16} {}\n", "PID", "KIND", "SERVICE");
    for (name, pid, kind) in &rows {
        let exe = if *pid > 0 {
            let e = crate::darwin::vpm_proc::executable_of(*pid);
            let leaf = e.rsplit('/').next().unwrap_or(&e);
            format!("{kind}({leaf})")
        } else {
            kind.clone()
        };
        out.push_str(&format!("{:<6} {:<24} {}\n", pid, exe, name));
    }
    out.push_str(&format!("Total: {} services\n", rows.len()));
    out
}

pub(crate) fn format_ports_report(pid_filter: Option<u32>) -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let mut by_pid: std::collections::BTreeMap<u32, (usize, usize)> =
        std::collections::BTreeMap::new();
    for port in state.ports.values() {
        by_pid.entry(port.owner_pid).or_default().0 += 1;
        for &(holder_pid, _) in &port.send_holders {
            by_pid.entry(holder_pid).or_default().1 += 1;
        }
    }
    let pending: Vec<(u64, String)> = state
        .pending_lookups
        .iter()
        .map(|(&gid, name)| (gid.0, name.clone()))
        .collect();
    let mut detail_ports: Vec<(u64, u32, usize, String)> = Vec::new();
    if let Some(pid) = pid_filter {
        for (&gid, port) in &state.ports {
            if port.owner_pid == pid {
                let svc = state
                    .port_lookup_names
                    .get(&gid)
                    .cloned()
                    .unwrap_or_default();
                detail_ports.push((gid.0, port.owner_port, port.send_holders.len(), svc));
            }
        }
        detail_ports.sort_by_key(|x| x.1);
    }
    let total_ports = state.ports.len();
    let total_bindings = state.bindings.len();
    drop(state);

    let mut out = String::new();
    if let Some(pid) = pid_filter {
        let exe = crate::darwin::vpm_proc::executable_of(pid);
        out.push_str(&format!(
            "PID {pid} ({exe}): {} owned receive ports\n",
            detail_ports.len()
        ));
        out.push_str(&format!(
            "{:<10} {:<10} {:<8} {}\n",
            "LOCAL", "GLOBAL", "SENDERS", "SERVICE"
        ));
        for (gid, local, senders, svc) in detail_ports.iter().take(64) {
            out.push_str(&format!(
                "0x{:<8x} 0x{:<8x} {:<8} {}\n",
                local, gid, senders, svc
            ));
        }
        if detail_ports.len() > 64 {
            out.push_str(&format!("... ({} more)\n", detail_ports.len() - 64));
        }
    } else {
        out.push_str(&format!(
            "MachHub: {} global ports, {} bindings, {} pending lookups\n",
            total_ports,
            total_bindings,
            pending.len()
        ));
        out.push_str(&format!("{:<6} {:<8} {:<8} {}\n", "PID", "RX", "TX", "EXE"));
        for (pid, (rx, tx)) in &by_pid {
            let exe = if *pid == 0 {
                "<kernel>".to_string()
            } else {
                let e = crate::darwin::vpm_proc::executable_of(*pid);
                e.rsplit('/').next().unwrap_or(&e).to_string()
            };
            out.push_str(&format!("{:<6} {:<8} {:<8} {}\n", pid, rx, tx, exe));
        }
        if !pending.is_empty() {
            out.push_str("\nPending launchd lookups:\n");
            for (gid, name) in pending.iter().take(20) {
                out.push_str(&format!("  reply_gid=0x{gid:x} {name}\n"));
            }
        }
    }
    out
}

pub(crate) fn format_storms_report() -> String {
    let hub = MachHub::global();
    let state = hub.inner.lock().unwrap_or_else(|e| e.into_inner());
    let now = std::time::Instant::now();
    let mut rows: Vec<(u32, u64, u32, u128)> = state
        .absent_lookup_rates
        .iter()
        .map(|(&(pid, hash), &(started, count))| {
            (pid, hash, count, now.saturating_duration_since(started).as_millis())
        })
        .collect();
    drop(state);
    rows.sort_by(|a, b| b.2.cmp(&a.2));
    if rows.is_empty() {
        return "No absent-service lookup storms recorded.\n".to_string();
    }
    let mut out = format!("{:<6} {:<8} {:<10} {:<18} {}\n", "PID", "COUNT", "AGE_MS", "HASH", "EXE");
    for (pid, hash, count, age_ms) in rows.iter().take(40) {
        let exe = crate::darwin::vpm_proc::executable_of(*pid);
        let leaf = exe.rsplit('/').next().unwrap_or(&exe);
        out.push_str(&format!(
            "{:<6} {:<8} {:<10} 0x{:016x} {}\n",
            pid, count, age_ms, hash, leaf
        ));
    }
    out
}

#[cfg(test)]
#[cfg(test)]
mod tests;
