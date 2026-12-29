//! Minimal process identity and Darwin ARM64 syscall ABI.
//!
//! Called on the synchronous trap path without allocation, locks or panic.
//! Native callbacks supply validated VM operations and the host random source.
//! Mach self ports identify real objects in this process model; IPC is separate.
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

type IopolKey = (u32, i32, i32);

fn proc_iopol_map() -> &'static Mutex<HashMap<IopolKey, i32>> {
    static PROC_IOPOL: OnceLock<Mutex<HashMap<IopolKey, i32>>> = OnceLock::new();
    PROC_IOPOL.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn cleanup_process_iopol(pid: u32) {
    let mut map = proc_iopol_map().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|&(p, _, _), _| p != pid);
}
pub(crate) mod abi;
mod activity;
pub mod acm;
pub mod aks;
mod csops;
mod display;
mod fcntl_ops;
mod files;
pub mod flight;
pub mod devices;
pub mod hid;
mod iokit;
pub mod iokit_sim;
pub(crate) mod ipc;
mod kevent;
mod memory;
mod necp;
mod network;
mod ordinary_kqueue;
mod ports;
mod posix_extras;
mod posix_shm;
mod proc_info;
mod psynch;
mod pty;
mod restartable;
mod sandbox;
pub(crate) mod semaphore;
pub(crate) mod semwait;
mod signals;
#[cfg(unix)]
mod sim_socket;
pub mod sysctl;
pub(crate) mod threads;
mod time;
pub mod trace_ctl;
pub use threads::{
    hm_process_attach_thread, hm_process_detach_thread, DynamicThreadStart, DynamicThreadState,
};
mod ulock;
pub mod vpm_proc;
pub(crate) mod wifi;
mod workloop_sync;
mod workqueue;
pub mod xpc;


mod bsd_dispatch;
mod dispatch;
mod ffi;
mod mach_traps;
mod process_state;
#[cfg(test)]
mod tests;

pub use ffi::*;
pub(crate) use ffi::{note_timer_probe, SHARED_CACHE_BASE};

pub type VmProtect = unsafe extern "C" fn(*const c_void, u64, u64, u32, u32) -> u32;
pub type GetEntropy = unsafe extern "C" fn(*const c_void, u64, u64) -> u32;
pub type CopyOut = unsafe extern "C" fn(*const c_void, u64, *const u8, usize) -> u32;
pub type CopyIn = unsafe extern "C" fn(*const c_void, u64, *mut u8, usize) -> u32;
// Clock kind: 0 = monotonic, 1 = continuous, 2 = Unix calendar time.
// Internal host clock returns nanoseconds; Darwin ABI boundary converts to/from
// Apple A15 24 MHz Mach ticks (timebase 125/3 ns/tick).
pub type Clock = unsafe extern "C" fn(*const c_void, u32, *mut u64) -> u32;

#[inline]
pub(crate) fn ns_to_mach_ticks(ns: u64) -> u64 {
    ((ns as u128).saturating_mul(3) / 125) as u64
}

#[inline]
pub(crate) fn mach_ticks_to_ns(ticks: u64) -> u64 {
    ((ticks as u128).saturating_mul(125) / 3).min(u64::MAX as u128) as u64
}
pub type Console = unsafe extern "C" fn(*const c_void, u32, *const u8, usize);
pub type VmMap = unsafe extern "C" fn(*const c_void, *mut u64, u64, u64, u32, u32) -> u32;
pub type MapFile = unsafe extern "C" fn(*const c_void, *mut u64, u64, u32, u32, i32, u64) -> u32;
pub type AotMapFile = unsafe extern "C" fn(*const c_void, *mut u64, u64, u32, u32, i32, u64) -> u32;
pub type Fcntl = unsafe extern "C" fn(*const c_void, i32, u32, u64) -> u32;
pub type VmRemap = unsafe extern "C" fn(
    *const c_void,
    *mut u64,
    u64,
    u64,
    u32,
    u64,
    u32,
    *mut u32,
    *mut u32,
    u32,
) -> u32;
pub type VmDeallocate = unsafe extern "C" fn(*const c_void, u64, u64) -> u32;
pub type VmReallocate =
    unsafe extern "C" fn(*const c_void, u64, u64, *mut u64, u64, u64, u32, u32) -> u32;
pub type Open =
    unsafe extern "C" fn(*const c_void, i32, *const u8, usize, u32, u32, *mut i32) -> u32;
pub type Close = unsafe extern "C" fn(*const c_void, i32) -> u32;
pub type Duplicate = unsafe extern "C" fn(*const c_void, i32, *mut i32) -> u32;
pub type ReadDirectory =
    unsafe extern "C" fn(*const c_void, i32, *mut u8, usize, *mut usize, *mut i64) -> u32;
pub type FileRead =
    unsafe extern "C" fn(*const c_void, i32, *mut u8, usize, i64, *mut usize) -> u32;
pub type FileReadInto =
    unsafe extern "C" fn(*const c_void, i32, u64, usize, i64, *mut usize) -> u32;
pub type FileWrite =
    unsafe extern "C" fn(*const c_void, i32, *const u8, usize, i64, *mut usize) -> u32;
pub type FileMutate =
    unsafe extern "C" fn(*const c_void, u32, *const u8, usize, *const u8, usize, u32) -> u32;
pub type FileReadlink =
    unsafe extern "C" fn(*const c_void, *const u8, usize, *mut u8, usize, *mut usize) -> u32;
pub type FileSync = unsafe extern "C" fn(*const c_void, i32) -> u32;
pub type FileTruncate = unsafe extern "C" fn(*const c_void, i32, u64) -> u32;
pub type FileSeek = unsafe extern "C" fn(*const c_void, i32, i64, u32, *mut i64) -> u32;
pub type FileStat =
    unsafe extern "C" fn(*const c_void, i32, *const u8, usize, u32, *mut u8, usize) -> u32;
pub type CodeSignatureBlob = unsafe extern "C" fn(*const c_void, u32, u64, u64) -> u32;
pub type ResolveFileId = unsafe extern "C" fn(*const c_void, u64, u64, *mut u8, *mut usize) -> u32;
pub type Xattr = unsafe extern "C" fn(
    *const c_void,
    u32,
    i32,
    *const u8,
    usize,
    *const u8,
    usize,
    *mut u8,
    usize,
    u32,
    *mut usize,
) -> u32;
pub type ValidateDynamicThread = unsafe extern "C" fn(*const c_void, u64, u64, u32) -> u32;
pub use network::{
    HmNetAddress, HmNetPollFd, NetConnect, NetFcntl, NetPoll, NetReceive, NetSend, NetShutdown,
    NetSocketCreate, NetSocketError,
};

use abi::{Errno, IdentityPort, Syscall, CARRY};

const DARWIN_ENOSYS: u64 = Errno::Enosys.as_u64();

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TrapFrame {
    pub number: i64,
    pub arguments: [u64; 8],
    pub result: [u64; 2],
    pub nzcv: u64,
}

pub struct Process {
    pub(crate) pid: u32,
    pub(crate) parent_pid: u32,
    pub(crate) thread_id: u64,
    pub(crate) executable: *const c_char,
    pub(crate) executable_len: usize,
    pub(crate) tsd_base: AtomicU64,
    pub(crate) stopping: std::sync::atomic::AtomicBool,
    pub(crate) wait_leave: Option<unsafe extern "C" fn()>,
    pub(crate) wait_enter: Option<unsafe extern "C" fn()>,
    pub(crate) thread_start: AtomicU64,
    pub(crate) wq_thread: AtomicU64,
    pub(crate) tsd_offset: AtomicU64,
    pub(crate) pthread_size: AtomicU32,
    pub(crate) mach_thread_self_offset: AtomicU32,
    pub(crate) dispatchqueue_offset: AtomicU64,
    pub(crate) signal_mask: AtomicU32,
    pub(crate) signal_pending: AtomicU32,
    pub(crate) event_pending: AtomicU32,
    pub(crate) touch_pending: std::sync::atomic::AtomicBool,
    pub(crate) timer_deliveries: AtomicU64,
    /// Times the guest asked for a timer. Compared with deliveries, this says
    /// whether a timer that stopped firing was never re-armed or was armed and
    /// then not delivered - two different bugs with two different fixes.
    pub(crate) timer_arms: AtomicU64,
    /// Cancels the guest asked for itself, and cancels this runtime did after a
    /// delivery. If the first is large the guest is disarming its own timers; if
    /// the second is large without deliveries, a delivery path is clearing the
    /// deadline and losing the message.
    pub(crate) timer_cancels_by_guest: AtomicU64,
    /// Connect attempts, successes, and the last error code. The counter fixture
    /// shows every request failing while the device itself reaches the network,
    /// so the question is whether the callback refuses, errors, or never runs.
    pub(crate) net_connects: AtomicU64,
    pub(crate) net_connect_ok: AtomicU64,
    pub(crate) net_connect_last_error: AtomicU64,
    /// Which check a connect stopped at: 1 socket lease, 2 address, 3 reached the
    /// callback. Tells a refused socket apart from a bad address.
    pub(crate) net_connect_stage: AtomicU64,
    pub(crate) timer_cancels_after_delivery: AtomicU64,
    pub(crate) core_animation_reply_deliveries: AtomicU64,
    pub(crate) identity_ports: [(Syscall, IdentityPort); 3],
    pub(crate) ports: crate::mach::Space,
    pub(crate) mach_hub: std::sync::Arc<crate::mach_hub::MachHub>,
    pub(crate) vpm_inbox: std::sync::Arc<crate::mach_hub::ProcessInbox>,
    pub(crate) bootstrap_port: AtomicU32,
    pub(crate) registered_ports: [AtomicU32; 3],
    pub(crate) exec_handoff: std::sync::atomic::AtomicBool,
    pub(crate) notification_center_port: AtomicU32,
    pub(crate) backboard_hid_services_port: AtomicU32,
    pub(crate) debug_control_port: AtomicU32,
    pub(crate) render_server_port: AtomicU32,
    pub(crate) task_special_port_requests: AtomicU64,
    pub(crate) io_main_port: AtomicU32,
    pub(crate) io_registry_port: AtomicU32,
    pub(crate) io_display_service_port: AtomicU32,
    pub(crate) iokit: iokit::State,
    pub(crate) iokit_open_count: AtomicU32,
    pub(crate) special_reply_port: AtomicU32,
    pub(crate) clock_port: AtomicU32,
    pub(crate) semaphores: semaphore::State,
    psynch: psynch::State,
    pub(crate) pty: pty::State,
    pub(crate) xpc: xpc::State,
    pub(crate) restartable: restartable::Ranges,
    pub(crate) mig: crate::mig::MigRegistry,
    pub(crate) bootstrap_namespace: crate::services::BootstrapNamespace,
    pub(crate) workqueue: kevent::State,
    pub(crate) ordinary_kqueue: ordinary_kqueue::State,
    pub(crate) necp: necp::State,
    pub(crate) root_threads: workqueue::State,
    pub(crate) thread_objects: threads::Objects,
    pub(crate) fcntl_state: fcntl_ops::State,
    pub(crate) posix_extras: posix_extras::State,
    pub(crate) validate_dynamic_thread: Option<ValidateDynamicThread>,
    pub(crate) vm_protect: Option<VmProtect>,
    pub(crate) get_entropy: Option<GetEntropy>,
    pub(crate) copy_out: Option<CopyOut>,
    pub(crate) copy_in: Option<CopyIn>,
    pub(crate) shared_region_base: u64,
    pub(crate) stack_top: u64,
    pub(crate) stack_size: u64,
    pub(crate) display_width: u32,
    pub(crate) display_height: u32,
    pub(crate) display_scale: f32,
    pub(crate) display_native_scale: f32,
    pub(crate) display_refresh_hz: u32,
    pub(crate) clock: Option<Clock>,
    pub(crate) console: Option<Console>,
    pub(crate) vm_map: Option<VmMap>,
    pub(crate) vm_remap: Option<VmRemap>,
    pub(crate) map_file: Option<MapFile>,
    pub(crate) aot_map_file: Option<AotMapFile>,
    pub(crate) fcntl: Option<Fcntl>,
    pub(crate) vm_deallocate: Option<VmDeallocate>,
    pub(crate) vm_reallocate: Option<VmReallocate>,
    pub(crate) open: Option<Open>,
    pub(crate) close: Option<Close>,
    pub(crate) duplicate: Option<Duplicate>,
    pub(crate) file_stat: Option<FileStat>,
    pub(crate) read_directory: Option<ReadDirectory>,
    pub(crate) xattr: Option<Xattr>,
    pub(crate) file_read: Option<FileRead>,
    pub(crate) file_read_into: Option<FileReadInto>,
    pub(crate) file_write: Option<FileWrite>,
    pub(crate) file_mutate: Option<FileMutate>,
    pub(crate) file_readlink: Option<FileReadlink>,
    file_sync: Option<FileSync>,
    file_truncate: Option<FileTruncate>,
    pub(crate) file_seek: Option<FileSeek>,
    pub(crate) net_socket: Option<NetSocketCreate>,
    pub(crate) net_connect: Option<NetConnect>,
    pub(crate) net_send: Option<NetSend>,
    pub(crate) net_receive: Option<NetReceive>,
    pub(crate) net_shutdown: Option<NetShutdown>,
    pub(crate) net_fcntl: Option<NetFcntl>,
    pub(crate) net_socket_error: Option<NetSocketError>,
    pub(crate) net_poll: Option<NetPoll>,
    pub(crate) code_signature_blob: Option<CodeSignatureBlob>,
    pub(crate) resolve_file_id: Option<ResolveFileId>,
    pub(crate) files: crate::vfs::Files,
    pub(crate) host_context: *const c_void,
    pub handled: AtomicU64,
    pub unsupported: AtomicU64,
    pub last_unsupported: AtomicI32,
}

