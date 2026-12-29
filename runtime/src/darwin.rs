//! Minimal process identity and Darwin ARM64 syscall ABI.
//!
//! Called on the synchronous trap path without allocation, locks or panic.
//! Native callbacks supply validated VM operations and the host random source.
//! Mach self ports identify real objects in this process model; IPC is separate.
use std::collections::HashMap;
use std::ffi::{c_char, c_void};
use std::mem::size_of;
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

use abi::{
    Arm64MachineOp, ClockKind, Errno, IdentityPort, KernReturn, MachPortRight, Syscall,
    ARM64_PAGE_MASK, AT_FDCWD, CARRY, FIRST_REGULAR_FD, MAX_PTHREAD_REG_LEN,
    MAX_PTHREAD_SIZE, MAX_SIGNAL_NUMBER, MAX_VOUCHER_RECIPE_SIZE, MIN_PTHREAD_REG_LEN,
    MIN_PTHREAD_SIZE, MPO_CONTEXT_AS_GUARD, MPO_INSERT_SEND_RIGHT,
    MPO_PORT_TYPE_MASK, MPO_QLIMIT, MPO_REPLY_PORT,
    MPO_STRICT, PTHREAD_FEATURE_BASE, PTHREAD_FEATURE_WORKLOOP, PTHREAD_REG_COPYIN_SIZE,
    STATFS64_SIZE, STDERR_FD, STDOUT_FD, VM_PROT_READ_WRITE,
};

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

impl Process {
    // libpthread/kern/kern_internal.h: packed registration data, size-versioned.
    // x6 is not a bsdthread_register argument. Modern TSD offsets come from
    // the copy-in structure at x3, not leftover values in that register.
    fn register_pthread(&self, frame: &TrapFrame) -> Result<(), Errno> {
        let size = frame.arguments[2];
        if frame.arguments[0] == 0
            || frame.arguments[1] == 0
            || !(MIN_PTHREAD_SIZE..=MAX_PTHREAD_SIZE).contains(&size)
        {
            return Err(Errno::Einval);
        }
        if self.wq_thread.load(Ordering::Acquire) != 0 {
            return Err(Errno::Einval);
        }
        let (mut tsd, mut mach_self) = (0, 0);
        let mut dispatch = frame.arguments[5];
        if frame.arguments[3] != 0 {
            let len = frame.arguments[4];
            if !(MIN_PTHREAD_REG_LEN..=MAX_PTHREAD_REG_LEN).contains(&len) {
                return Err(Errno::Einval);
            }
            let Some(read) = self.copy_in else {
                return Err(Errno::Efault);
            };
            let mut bytes = [0u8; PTHREAD_REG_COPYIN_SIZE];
            let copied = len.min(bytes.len() as u64) as usize;
            if unsafe {
                read(
                    self.host_context,
                    frame.arguments[3],
                    bytes.as_mut_ptr(),
                    copied,
                )
            } != 0
            {
                return Err(Errno::Efault);
            }
            if u64::from_le_bytes(bytes[..8].try_into().unwrap()) != len {
                return Err(Errno::Einval);
            }
            dispatch = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
            tsd = u32::from_le_bytes(bytes[24..28].try_into().unwrap()) as u64;
            mach_self = u32::from_le_bytes(bytes[32..36].try_into().unwrap());
            if tsd % 8 != 0
                || tsd > size - 8
                || !dispatch.is_multiple_of(8)
                || dispatch > size - tsd - 8
                || mach_self % 8 != 0
                || u64::from(mach_self) > size - tsd - 8
            {
                return Err(Errno::Einval);
            }
            // Populate `main_qos` (offset 16 in `pthread_registration_data`) with
            // `THREAD_QOS_LEGACY` (`_PTHREAD_PRIORITY_QOS_CLASS_DEFAULT | 0xff`) so
            // `qos_class_main()` returns `QOS_CLASS_DEFAULT` (0x15) instead of 0
            // (`QOS_CLASS_UNSPECIFIED`), preventing BoardServices/liveactivitiesd
            // `unknown qos=0` SIGTRAPs.
            if len >= 24 {
                if let Some(write) = self.copy_out {
                    let main_qos: u64 = (1u64 << (8 + 4 - 1)) | 0xff;
                    let _ = unsafe {
                        write(
                            self.host_context,
                            frame.arguments[3] + 16,
                            main_qos.to_le_bytes().as_ptr(),
                            8,
                        )
                    };
                }
            }
        }
        self.thread_start
            .store(frame.arguments[0], Ordering::Relaxed);
        self.dispatchqueue_offset.store(dispatch, Ordering::Relaxed);
        self.tsd_offset.store(tsd, Ordering::Relaxed);
        self.pthread_size.store(size as u32, Ordering::Relaxed);
        self.mach_thread_self_offset
            .store(mach_self, Ordering::Relaxed);
        self.wq_thread.store(frame.arguments[1], Ordering::Release);
        Ok(())
    }

    pub(crate) fn is_known_thread_port(&self, port: u32) -> bool {
        threads::port(self) == Some(port)
            || self
                .identity_ports
                .iter()
                .any(|&(trap, name)| trap == Syscall::ThreadSelf && name.raw() == port)
    }

    pub fn new(pid: u32, parent_pid: u32, thread_id: u64) -> Self {
        Self::new_with_hub(pid, parent_pid, thread_id, crate::mach_hub::MachHub::global())
    }

    /// Common post-release handling for the fast traps and their MIG equivalents.
    pub(crate) fn finish_send_release(&self, name: u32, result: u32) {
        if self.ports.has_send(name) {
            return;
        }
        if !self.ports.has_receive(name) {
            iokit_sim::remove_port(self.pid, name);
            self.mach_hub.unbind_deallocated_port(self.pid, name);
        } else if result == 0 {
            self.mach_hub.check_no_senders(self, name, 0);
        }
    }

    pub fn new_with_hub(
        pid: u32,
        parent_pid: u32,
        thread_id: u64,
        mach_hub: std::sync::Arc<crate::mach_hub::MachHub>,
    ) -> Self {
        Self {
            pid,
            parent_pid,
            thread_id,
            executable: std::ptr::null(),
            executable_len: 0,
            tsd_base: AtomicU64::new(0),
            stopping: std::sync::atomic::AtomicBool::new(false),
            wait_leave: None,
            wait_enter: None,
            thread_start: AtomicU64::new(0),
            wq_thread: AtomicU64::new(0),
            tsd_offset: AtomicU64::new(0),
            pthread_size: AtomicU32::new(0),
            mach_thread_self_offset: AtomicU32::new(0),
            dispatchqueue_offset: AtomicU64::new(0),
            signal_mask: AtomicU32::new(0),
            signal_pending: AtomicU32::new(0),
            event_pending: AtomicU32::new(0),
            touch_pending: std::sync::atomic::AtomicBool::new(false),
            timer_deliveries: AtomicU64::new(0),
            timer_arms: AtomicU64::new(0),
            timer_cancels_by_guest: AtomicU64::new(0),
            net_connects: AtomicU64::new(0),
            net_connect_ok: AtomicU64::new(0),
            net_connect_last_error: AtomicU64::new(0),
            net_connect_stage: AtomicU64::new(0),
            timer_cancels_after_delivery: AtomicU64::new(0),
            core_animation_reply_deliveries: AtomicU64::new(0),
            // Per-process Mach name space: index in the high bits, generation 3.
            // These rights refer to this task, its bootstrap thread and its host.
            identity_ports: [
                (Syscall::TaskSelf, IdentityPort::Task),
                (Syscall::ThreadSelf, IdentityPort::Thread),
                (Syscall::HostSelf, IdentityPort::Host),
            ],
            ports: crate::mach::Space::default(),
            mach_hub,
            vpm_inbox: std::sync::Arc::new(crate::mach_hub::ProcessInbox::new()),
            bootstrap_port: AtomicU32::new(0),
            registered_ports: [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)],
            exec_handoff: std::sync::atomic::AtomicBool::new(false),
            notification_center_port: AtomicU32::new(0),
            backboard_hid_services_port: AtomicU32::new(0),
            debug_control_port: AtomicU32::new(0),
            render_server_port: AtomicU32::new(0),
            task_special_port_requests: AtomicU64::new(0),
            io_main_port: AtomicU32::new(0),
            io_registry_port: AtomicU32::new(0),
            io_display_service_port: AtomicU32::new(0),
            iokit: iokit::State::default(),
            iokit_open_count: AtomicU32::new(0),
            special_reply_port: AtomicU32::new(0),
            clock_port: AtomicU32::new(0),
            semaphores: semaphore::State::default(),
            psynch: psynch::State::default(),
            pty: pty::State::default(),
            xpc: xpc::State::default(),
            restartable: restartable::Ranges::default(),
            mig: crate::mig::default_registry(),
            bootstrap_namespace: crate::services::default_bootstrap(),
            workqueue: kevent::State::default(),
            ordinary_kqueue: ordinary_kqueue::State::default(),
            necp: necp::State::default(),
            root_threads: workqueue::State::default(),
            thread_objects: threads::Objects::default(),
            fcntl_state: fcntl_ops::State::new(),
            posix_extras: posix_extras::State::new(),
            validate_dynamic_thread: None,
            vm_protect: None,
            get_entropy: None,
            copy_out: None,
            copy_in: None,
            shared_region_base: 0,
            stack_top: 0x1_7000_0000,
            stack_size: 8 * 1024 * 1024,
            // Host display configuration supplies screen dimensions. Do not
            // impersonate a particular phone when no display was configured.
            display_width: 0,
            display_height: 0,
            display_scale: 1.0,
            display_native_scale: 1.0,
            display_refresh_hz: 0,
            clock: None,
            console: None,
            vm_map: None,
            vm_remap: None,
            map_file: None,
            aot_map_file: None,
            fcntl: None,
            vm_deallocate: None,
            vm_reallocate: None,
            open: None,
            close: None,
            duplicate: None,
            file_stat: None,
            read_directory: None,
            xattr: None,
            file_read: None,
            file_read_into: None,
            file_write: None,
            file_mutate: None,
            file_readlink: None,
            file_sync: None,
            file_truncate: None,
            file_seek: None,
            net_socket: None,
            net_connect: None,
            net_send: None,
            net_receive: None,
            net_shutdown: None,
            net_fcntl: None,
            net_socket_error: None,
            net_poll: None,
            code_signature_blob: None,
            resolve_file_id: None,
            files: crate::vfs::Files::default(),
            host_context: std::ptr::null(),
            handled: AtomicU64::new(0),
            unsupported: AtomicU64::new(0),
            last_unsupported: AtomicI32::new(0),
        }
    }

    pub(crate) fn copy_in_cstr(
        process: &Process,
        address: u64,
        dst: &mut [u8],
    ) -> Result<usize, u32> {
        if dst.is_empty() {
            return Err(Errno::Efault.code());
        }
        let read = process.copy_in.ok_or_else(|| Errno::Efault.code())?;
        let mut copied = 0usize;
        while copied < dst.len() {
            let cur = address
                .checked_add(copied as u64)
                .ok_or_else(|| Errno::Efault.code())?;
            let page_rem = (4096 - (cur & 4095) as usize).max(1);
            let chunk = page_rem.min(256).min(dst.len() - copied);
            if unsafe {
                read(
                    process.host_context,
                    cur,
                    dst.as_mut_ptr().add(copied),
                    chunk,
                )
            } != 0
            {
                if chunk == 1 {
                    return Err(Errno::Efault.code());
                }
                while copied < dst.len() {
                    let byte_addr = address
                        .checked_add(copied as u64)
                        .ok_or_else(|| Errno::Efault.code())?;
                    if unsafe { read(process.host_context, byte_addr, dst.as_mut_ptr().add(copied), 1) } != 0 {
                        return Err(Errno::Efault.code());
                    }
                    if dst[copied] == 0 {
                        return Ok(copied);
                    }
                    copied += 1;
                }
                return Err(Errno::Enametoolong.code());
            }
            if let Some(rel) = dst[copied..copied + chunk].iter().position(|&b| b == 0) {
                return Ok(copied + rel);
            }
            copied += chunk;
        }
        Err(Errno::Enametoolong.code())
    }

    fn map_guest(
        &self,
        guest_address: u64,
        size: u64,
        mask: u64,
        flags: u32,
        protection: u32,
    ) -> Option<u64> {
        let map = self.vm_map?;
        let copy_in = self.copy_in?;
        let copy_out = self.copy_out?;
        let mut address = 0u64;
        let error = unsafe {
            copy_in(
                self.host_context,
                guest_address,
                (&mut address as *mut u64).cast::<u8>(),
                size_of::<u64>(),
            )
        };
        if error != 0 {
            return Some(error as u64);
        }
        let error = unsafe {
            map(
                self.host_context,
                &mut address,
                size,
                mask,
                flags,
                protection,
            )
        };
        if error != 0 {
            return Some(error as u64);
        }
        let error = unsafe {
            copy_out(
                self.host_context,
                guest_address,
                (&address as *const u64).cast::<u8>(),
                size_of::<u64>(),
            )
        };
        Some(error as u64)
    }

    fn complete_bsd_ok(&self, frame: &mut TrapFrame, value: u64) -> bool {
        frame.result = [value, 0];
        frame.nzcv &= !CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn complete_bsd_err(&self, frame: &mut TrapFrame, error: u32) -> bool {
        frame.result = [u64::from(error), 0];
        frame.nzcv |= CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn complete_bsd_errno(&self, frame: &mut TrapFrame, errno: Errno) -> bool {
        self.complete_bsd_err(frame, errno.code())
    }

    fn complete_bsd_status(&self, frame: &mut TrapFrame, error: u32) -> bool {
        if error == 0 {
            self.complete_bsd_ok(frame, 0)
        } else {
            self.complete_bsd_err(frame, error)
        }
    }

    fn complete_bsd_result(&self, frame: &mut TrapFrame, result: Result<u64, u32>) -> bool {
        match result {
            Ok(value) => self.complete_bsd_ok(frame, value),
            Err(error) => self.complete_bsd_err(frame, error),
        }
    }

    fn complete_mach(&self, frame: &mut TrapFrame, value: u64) -> bool {
        frame.result = [value, 0];
        frame.nzcv &= !CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    fn complete_mach_return(&self, frame: &mut TrapFrame, status: KernReturn) -> bool {
        self.complete_mach(frame, status.as_u64())
    }

    fn complete_unsupported(&self, frame: &mut TrapFrame, number: i32) -> bool {
        let count = self.unsupported.fetch_add(1, Ordering::Relaxed);
        self.last_unsupported.store(number, Ordering::Relaxed);
        if count < 32 {
            xpc::console_line(
                self,
                format_args!("Unsupported Darwin syscall number={number} a0=0x{:x} a1=0x{:x}", frame.arguments[0], frame.arguments[1]),
            );
        }
        // Mach returns a kern_return_t; BSD uses a positive errno and carry.
        if number < 0 {
            frame.result = [KernReturn::NotSupported.as_u64(), 0];
            frame.nzcv &= !CARRY;
        } else {
            frame.result = [Errno::Enosys.as_u64(), 0];
            frame.nzcv |= CARRY;
        }
        false
    }

    fn acquire_identity_port(&self, syscall: Syscall) -> Option<u64> {
        self.identity_ports
            .iter()
            .find(|(trap, _)| *trap == syscall)
            .and_then(|(_, port)| {
                let name = port.raw();
                self.ports.acquire_send(name).then_some(u64::from(name))
            })
    }

    fn dispatch_gettid(&self, frame: &mut TrapFrame) -> bool {
        let Some(copy_out) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let (uid_val, gid_val) = if let Some((u, g)) = vpm_proc::assumed_thread_ids(self) {
            (u, g)
        } else {
            // In XNU, gettid() returns ESRCH when the calling thread has NOT assumed a per-thread identity via settid().
            return self.complete_bsd_errno(frame, Errno::Esrch);
        };
        let uid = uid_val.to_le_bytes();
        let gid = gid_val.to_le_bytes();
        let error = if frame.arguments[0] == 0 || frame.arguments[1] == 0 {
            Errno::Efault.code()
        } else {
            let uid_error = unsafe {
                copy_out(
                    self.host_context,
                    frame.arguments[0],
                    uid.as_ptr(),
                    uid.len(),
                )
            };
            let gid_error = uid_error != 0
                || unsafe {
                    copy_out(
                        self.host_context,
                        frame.arguments[1],
                        gid.as_ptr(),
                        gid.len(),
                    )
                } != 0;
            if gid_error {
                Errno::Efault.code()
            } else {
                0
            }
        };
        self.complete_bsd_status(frame, error)
    }

    fn dispatch_write(&self, frame: &mut TrapFrame, syscall: Syscall) -> Option<bool> {
        if syscall == Syscall::Write {
            if self.ordinary_kqueue.contains(frame.arguments[0] as u32)
                || self.necp.contains(frame.arguments[0] as u32)
            {
                // XNU kqueueops/necp use fo_no_read/fo_no_write (ENXIO), not EBADF.
                return Some(self.complete_bsd_errno(frame, Errno::Enxio));
            }
            if let Some(result) = network::write(self, frame) {
                return Some(self.complete_bsd_result(frame, result));
            }
            if let (Some(read), Some(console)) = (self.copy_in, self.console) {
                let fd = frame.arguments[0] as u32;
                let length = frame.arguments[2] as usize;
                if matches!(fd, STDOUT_FD | STDERR_FD) && length <= 8192 {
                    let mut bytes = [0u8; 8192];
                    if unsafe {
                        read(
                            self.host_context,
                            frame.arguments[1],
                            bytes.as_mut_ptr(),
                            length,
                        )
                    } == 0
                    {
                        unsafe { console(self.host_context, fd, bytes.as_ptr(), length) };
                        return Some(self.complete_bsd_ok(frame, length as u64));
                    }
                }
            }
        }
        if frame.arguments[0] >= FIRST_REGULAR_FD {
            let shifted = if matches!(syscall, Syscall::GuardedWriteNp | Syscall::GuardedPwriteNp) {
                // guarded_write_np(fd, guard, buf, nbyte)
                // guarded_pwrite_np(fd, guard, buf, nbyte, offset)
                TrapFrame {
                    number: frame.number,
                    arguments: [
                        frame.arguments[0],
                        frame.arguments[2],
                        frame.arguments[3],
                        frame.arguments[4],
                        0,
                        0,
                        0,
                        0,
                    ],
                    ..Default::default()
                }
            } else {
                TrapFrame {
                    number: frame.number,
                    arguments: frame.arguments,
                    ..Default::default()
                }
            };
            let positioned = matches!(syscall, Syscall::Pwrite | Syscall::GuardedPwriteNp);
            if let Some(result) = files::write(self, &shifted, positioned) {
                if result.is_ok() {
                    self.fcntl_state.mark_dirty(frame.arguments[0] as u32);
                }
                return Some(self.complete_bsd_result(frame, result));
            }
        }
        None
    }

    fn dispatch_statfs(&self, frame: &mut TrapFrame, is_fd: bool) -> bool {
        // statfs64(path, buf) / fstatfs64(fd, buf): report a local APFS
        // filesystem so SQLite WAL / CoreData / Foundation volume queries succeed.
        let mut guest_path_buf = [0u8; 1024];
        let guest_path_opt: Option<String> = if is_fd {
            let fd = frame.arguments[0] as u32;
            if self.files.host(fd).is_none() {
                return self.complete_bsd_errno(frame, Errno::Ebadf);
            }
            self.files
                .path(fd, &mut guest_path_buf)
                .filter(|&n| n > 0)
                .map(|n| String::from_utf8_lossy(&guest_path_buf[..n - 1]).into_owned())
        } else {
            vpm_proc::copy_in_cstring(self, frame.arguments[0], 1024).ok()
        };
        let out_addr = frame.arguments[1];
        let mut buf = [0u8; STATFS64_SIZE];
        let m = vpm_proc::mount_for_guest_path(guest_path_opt.as_deref().unwrap_or("/"));
        vpm_proc::fill_statfs64_record(m, &mut buf);
        let err = self.copy_out.map_or(Errno::Efault.code(), |write| unsafe {
            if write(self.host_context, out_addr, buf.as_ptr(), buf.len()) == 0 {
                0
            } else {
                Errno::Efault.code()
            }
        });
        self.complete_bsd_status(frame, err)
    }

    fn dispatch_getfsstat64(&self, frame: &mut TrapFrame) -> bool {
        // getfsstat64(struct statfs64 *buf, int bufsize, int flags)
        let out_addr = frame.arguments[0];
        let bufsize = frame.arguments[1] as i32;
        let total = vpm_proc::IOS_MOUNTS.len();
        if out_addr == 0 {
            return self.complete_bsd_ok(frame, total as u64);
        }
        if bufsize < 0 {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        let cap = (bufsize as usize) / STATFS64_SIZE;
        let count = cap.min(total);
        let Some(write) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut rec = [0u8; STATFS64_SIZE];
        for (i, m) in vpm_proc::IOS_MOUNTS.iter().take(count).enumerate() {
            vpm_proc::fill_statfs64_record(m, &mut rec);
            if unsafe {
                write(
                    self.host_context,
                    out_addr + (i * STATFS64_SIZE) as u64,
                    rec.as_ptr(),
                    STATFS64_SIZE,
                )
            } != 0
            {
                return self.complete_bsd_errno(frame, Errno::Efault);
            }
        }
        self.complete_bsd_ok(frame, count as u64)
    }

    fn dispatch_sigaltstack(&self, frame: &mut TrapFrame) -> bool {
        // sigaltstack(const stack_t *ss, stack_t *oss): Darwin struct sigaltstack
        // is 24 bytes ({ void *ss_sp; size_t ss_size; int ss_flags; int pad; }).
        let oss = frame.arguments[1];
        if oss != 0 {
            const SS_DISABLE: i32 = 4;
            let mut old = [0u8; 24];
            old[16..20].copy_from_slice(&SS_DISABLE.to_le_bytes());
            let ok = self.copy_out.is_some_and(|write| unsafe {
                write(self.host_context, oss, old.as_ptr(), old.len()) == 0
            });
            if !ok {
                return self.complete_bsd_errno(frame, Errno::Efault);
            }
        }
        self.complete_bsd_ok(frame, 0)
    }

    fn dispatch_thread_selfcounts(&self, frame: &mut TrapFrame) -> bool {
        // thread_selfcounts(int type, void *buf, size_t nbytes):
        // THSC_CPI (1) = 16B, THSC_TIME_CPI (2) = 48B, THSC_TIME_ENERGY_CPI (3) = 56B.
        let kind = frame.arguments[0] as i32;
        let out_addr = frame.arguments[1];
        let nbytes = frame.arguments[2] as usize;
        if !(1..=3).contains(&kind) || out_addr == 0 || nbytes == 0 || nbytes > 64 {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        let zeros = [0u8; 64];
        let ok = self.copy_out.is_some_and(|write| unsafe {
            write(self.host_context, out_addr, zeros.as_ptr(), nbytes) == 0
        });
        if ok {
            self.complete_bsd_ok(frame, 0)
        } else {
            self.complete_bsd_errno(frame, Errno::Efault)
        }
    }

    fn dispatch_host_create_mach_voucher(&self, frame: &mut TrapFrame) -> Option<bool> {
        if frame.arguments[0] != IdentityPort::Host.as_u64() {
            return None;
        }
        // XNU mach_kernelrpc.c: host_create_mach_voucher_trap. The runtime
        // exposes a process-owned voucher port. Recipe bytes are validated
        // and retained only for this call; QoS recipe semantics are not yet
        // interpreted by this compatibility kernel.
        let size = frame.arguments[2] as i32;
        if !(0..=MAX_VOUCHER_RECIPE_SIZE).contains(&size) {
            return Some(self.complete_mach_return(frame, KernReturn::InvalidArgument));
        }
        if frame.arguments[3] == 0 {
            return Some(self.complete_mach_return(frame, KernReturn::InvalidAddress));
        }
        if let Some(read) = self.copy_in {
            let mut recipes = [0u8; MAX_VOUCHER_RECIPE_SIZE as usize];
            if size > 0
                && unsafe {
                    read(
                        self.host_context,
                        frame.arguments[1],
                        recipes.as_mut_ptr(),
                        size as usize,
                    )
                } != 0
            {
                return Some(self.complete_mach_return(frame, KernReturn::InvalidAddress));
            }
            {
                // Match XNU bank persona voucher semantics (`mach.cpp:283-327`):
                // ordinary QoS vouchers carry no bank attribute and return `MACH_PORT_NULL`
                // (avoiding Mach port exhaustion under heavy `libdispatch` traffic), while
                // bank persona recipes (`key == 3`) allocate a send-right voucher tagged
                // with its persona for `mach_voucher_attr_command(BANK_PERSONA_ID)`.
                const KEY_ALL: u32 = u32::MAX;
                const KEY_BANK: u32 = 3;
                const CMD_COPY: u32 = 1;
                const CMD_REMOVE: u32 = 2;
                const CMD_SEND_PREPROCESS: u32 = 5;
                const CMD_REDEEM: u32 = 10;
                const CMD_BANK_CREATE: u32 = 610;
                const CMD_MODIFY_PERSONA: u32 = 611;
                let total = size as usize;
                let mut off = 0usize;
                let mut persona = 0u32;
                let mut have_bank = false;
                while off + 16 <= total {
                    let key = u32::from_le_bytes(recipes[off..off + 4].try_into().unwrap());
                    let cmd = u32::from_le_bytes(recipes[off + 4..off + 8].try_into().unwrap());
                    let prev = u32::from_le_bytes(recipes[off + 8..off + 12].try_into().unwrap());
                    let csize =
                        u32::from_le_bytes(recipes[off + 12..off + 16].try_into().unwrap())
                            as usize;
                    if csize > total - off - 16 {
                        return Some(
                            self.complete_mach_return(frame, KernReturn::InvalidArgument),
                        );
                    }
                    let is_bank = key == KEY_BANK;
                    if (key == KEY_ALL && cmd == CMD_COPY)
                        || (is_bank && (cmd == CMD_COPY || cmd == CMD_REDEEM))
                    {
                        if prev != 0 {
                            if let Some(p) = self.ports.voucher_persona(prev) {
                                persona = p;
                                have_bank = true;
                            } else if is_bank && cmd == CMD_REDEEM {
                                return Some(
                                    self.complete_mach_return(frame, KernReturn::InvalidCapability),
                                );
                            }
                        } else if is_bank && cmd == CMD_REDEEM {
                            return Some(
                                self.complete_mach_return(frame, KernReturn::InvalidCapability),
                            );
                        }
                    } else if is_bank && cmd == CMD_BANK_CREATE {
                        let p = vpm_proc::persona_of_pid(self.pid);
                        persona = if p == vpm_proc::PERSONA_NONE {
                            vpm_proc::PERSONA_MOBILE_ID
                        } else {
                            p
                        };
                        have_bank = true;
                    } else if is_bank && cmd == CMD_SEND_PREPROCESS {
                        // no-op
                    } else if is_bank && cmd == CMD_MODIFY_PERSONA && csize >= 4 {
                        persona =
                            u32::from_le_bytes(recipes[off + 16..off + 20].try_into().unwrap());
                        have_bank = true;
                    } else if (is_bank || key == KEY_ALL) && cmd == CMD_REMOVE {
                        have_bank = false;
                    }
                    off += 16 + csize;
                }
                let Some(write) = self.copy_out else {
                    return Some(self.complete_mach_return(frame, KernReturn::InvalidAddress));
                };
                if !have_bank {
                    let err = unsafe {
                        write(
                            self.host_context,
                            frame.arguments[3],
                            0u32.to_le_bytes().as_ptr(),
                            size_of::<u32>(),
                        )
                    };
                    let st = if err == 0 {
                        KernReturn::Success
                    } else {
                        KernReturn::InvalidAddress
                    };
                    return Some(self.complete_mach_return(frame, st));
                }
                let Some(vname) = self.ports.construct_send() else {
                    return Some(self.complete_mach_return(frame, KernReturn::ResourceShortage));
                };
                self.ports.set_voucher_persona(vname, persona);
                let err = unsafe {
                    write(
                        self.host_context,
                        frame.arguments[3],
                        vname.to_le_bytes().as_ptr(),
                        size_of::<u32>(),
                    )
                };
                let st = if err == 0 {
                    KernReturn::Success
                } else {
                    let _ = self.ports.deallocate(vname);
                    KernReturn::InvalidAddress
                };
                return Some(self.complete_mach_return(frame, st));
            }
        }
        let name = self.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap_or(0);
        // Keep an extra kernel-owned send ref on the voucher port so shared
        // libdispatch/XPC threads carrying the same voucher port don't drop
        // its send right to 0 before sibling threads finish attaching it.
        if name != 0 {
            let _ = self.ports.acquire_send(name);
        }
        let status = if name == 0 {
            KernReturn::ResourceShortage
        } else if let Some(write) = self.copy_out {
            if unsafe {
                write(
                    self.host_context,
                    frame.arguments[3],
                    name.to_le_bytes().as_ptr(),
                    size_of::<u32>(),
                )
            } == 0
            {
                KernReturn::Success
            } else {
                self.ports.discard_unpublished(name);
                KernReturn::InvalidAddress
            }
        } else {
            self.ports.discard_unpublished(name);
            KernReturn::InvalidAddress
        };
        Some(self.complete_mach_return(frame, status))
    }

    fn dispatch_task_name_for_pid(&self, frame: &mut TrapFrame) -> bool {
        // task_name_for_pid(task, pid, &name) / task_for_pid(task, pid, &name).
        let task_port = self.identity_ports[0].1.raw();
        let req_pid = frame.arguments[1] as u32;
        if frame.arguments[0] != u64::from(task_port) {
            return self.complete_mach_return(frame, KernReturn::Failure);
        }
        if req_pid != self.pid {
            let Some(write) = self.copy_out else {
                return self.complete_mach_return(frame, KernReturn::MemoryError);
            };
            let Some(remote_port) = self.mach_hub.task_port_for_pid(self, req_pid) else {
                let _ = unsafe {
                    write(
                        self.host_context,
                        frame.arguments[2],
                        0u32.to_le_bytes().as_ptr(),
                        size_of::<u32>(),
                    )
                };
                return self.complete_mach_return(frame, KernReturn::Failure);
            };
            let err = unsafe {
                write(
                    self.host_context,
                    frame.arguments[2],
                    remote_port.to_le_bytes().as_ptr(),
                    size_of::<u32>(),
                )
            };
            let status = if err == 0 {
                KernReturn::Success
            } else {
                self.ports.deallocate(remote_port);
                KernReturn::MemoryError
            };
            return self.complete_mach_return(frame, status);
        }
        let status = if req_pid != self.pid {
            KernReturn::Failure
        } else if let Some(write) = self.copy_out {
            if !self.ports.acquire_send(task_port) {
                KernReturn::ResourceShortage
            } else {
                let error = unsafe {
                    write(
                        self.host_context,
                        frame.arguments[2],
                        task_port.to_le_bytes().as_ptr(),
                        size_of::<u32>(),
                    )
                };
                if error == 0 {
                    KernReturn::Success
                } else {
                    self.ports.deallocate(task_port);
                    KernReturn::MemoryError
                }
            }
        } else {
            KernReturn::MemoryError
        };
        self.complete_mach_return(frame, status)
    }

    fn dispatch_dyld_process_info_notify_get(&self, frame: &mut TrapFrame) -> bool {
        // task_dyld_process_info_notify_get_trap(names, &count).
        // This process model has no registered dyld notifier ports.
        let error = if frame.arguments[0] == 0 || frame.arguments[1] == 0 {
            KernReturn::InvalidArgument.code()
        } else if let (Some(read), Some(write)) = (self.copy_in, self.copy_out) {
            let mut capacity = [0u8; 4];
            let read_error = unsafe {
                read(
                    self.host_context,
                    frame.arguments[1],
                    capacity.as_mut_ptr(),
                    capacity.len(),
                )
            };
            if read_error != 0 {
                KernReturn::MemoryError.code()
            } else if u32::from_le_bytes(capacity) == 0 {
                KernReturn::ResourceShortage.code()
            } else {
                unsafe {
                    write(
                        self.host_context,
                        frame.arguments[1],
                        0u32.to_le_bytes().as_ptr(),
                        size_of::<u32>(),
                    )
                }
            }
        } else {
            KernReturn::MemoryError.code()
        };
        self.complete_mach(frame, u64::from(error))
    }

    fn dispatch_mach_port_construct(&self, frame: &mut TrapFrame) -> Option<bool> {
        if frame.arguments[0] != IdentityPort::Task.as_u64() {
            return None;
        }
        let (Some(read), Some(write)) = (self.copy_in, self.copy_out) else {
            return None;
        };
        let mut options = [0u8; 24];
        if frame.arguments[1] != 0 {
            let error = unsafe {
                read(
                    self.host_context,
                    frame.arguments[1],
                    options.as_mut_ptr(),
                    options.len(),
                )
            };
            if error != 0 {
                // If options sits near the end of a page and only the 8-byte
                // {flags, mpl} header is mapped, retry reading 8 bytes.
                if unsafe {
                    read(
                        self.host_context,
                        frame.arguments[1],
                        options.as_mut_ptr(),
                        8,
                    )
                } != 0
                {
                    return Some(self.complete_mach_return(frame, KernReturn::InvalidAddress));
                }
            }
        }
        let flags = u32::from_le_bytes(options[..4].try_into().unwrap());
        let port_type = flags & MPO_PORT_TYPE_MASK;
        let guard = flags & MPO_CONTEXT_AS_GUARD != 0;
        let strict = flags & MPO_STRICT != 0;
        let base_flags = if port_type == MPO_REPLY_PORT {
            MPO_REPLY_PORT
        } else if flags & MPO_INSERT_SEND_RIGHT != 0 {
            MPO_INSERT_SEND_RIGHT
        } else {
            0
        };
        let error = match self.ports.construct(base_flags) {
            Ok(name)
                if guard
                    && self.ports.apply_guard(name, frame.arguments[2], strict)
                        != KernReturn::Success.code() =>
            {
                self.ports.discard_unpublished(name);
                KernReturn::InvalidArgument.code()
            }
            Ok(name) => {
                if !guard && frame.arguments[2] != 0 {
                    let _ = self.ports.set_context(name, frame.arguments[2]);
                }
                if flags & MPO_QLIMIT != 0 {
                    let raw_limit = u32::from_le_bytes(options[4..8].try_into().unwrap());
                    let limit = raw_limit.min(1024);
                    if let Err(error) = self.ports.set_queue_limit(name, limit) {
                        self.ports.discard_unpublished(name);
                        return Some(self.complete_mach(frame, u64::from(error)));
                    }
                }
                let bytes = name.to_le_bytes();
                if unsafe {
                    write(
                        self.host_context,
                        frame.arguments[3],
                        bytes.as_ptr(),
                        bytes.len(),
                    )
                } != 0
                {
                    self.ports.discard_unpublished(name);
                    KernReturn::InvalidAddress.code()
                } else {
                    KernReturn::Success.code()
                }
            }
            Err(error) => error,
        };
        Some(self.complete_mach(frame, u64::from(error)))
    }

    fn dispatch_fsgetpath(&self, frame: &mut TrapFrame) -> Option<bool> {
        let (Some(read), Some(write)) = (self.copy_in, self.copy_out) else {
            return None;
        };
        let mut fsid = [0u8; 8];
        let mut path = [0u8; 1024];
        let mut size = path.len();
        let mut error = unsafe {
            read(
                self.host_context,
                frame.arguments[2],
                fsid.as_mut_ptr(),
                fsid.len(),
            )
        };
        if error == 0 {
            let fsid_val = i32::from_le_bytes(fsid[0..4].try_into().unwrap());
            let ino = frame.arguments[3];
            if let Some(cached) = files::lookup_inode_path(fsid_val, ino) {
                let bytes = cached.as_bytes();
                let need = bytes.len() + 1;
                if need <= path.len() {
                    path[..bytes.len()].copy_from_slice(bytes);
                    path[bytes.len()] = 0;
                    size = need;
                } else {
                    error = Errno::Enametoolong.code();
                }
            } else {
                let resolve = self.resolve_file_id?;
                error = unsafe {
                    resolve(
                        self.host_context,
                        u64::from_le_bytes(fsid),
                        ino,
                        path.as_mut_ptr(),
                        &mut size,
                    )
                };
            }
        }
        if error == 0 {
            if size > path.len() || size as u64 > frame.arguments[1] {
                error = Errno::Erange.code();
            } else {
                error = unsafe {
                    write(self.host_context, frame.arguments[0], path.as_ptr(), size)
                };
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, size as u64)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    fn dispatch_dup(&self, frame: &mut TrapFrame) -> Option<bool> {
        let (Some(duplicate), Some(close)) = (self.duplicate, self.close) else {
            return None;
        };
        let mut path = [0u8; 1024];
        let mut result = 0;
        let mut error = Errno::Ebadf.code();
        if let Some(lease) =
            self.files
                .lease(frame.arguments[0] as u32, self.host_context, Some(close))
        {
            if let Some(size) = self.files.path(frame.arguments[0] as u32, &mut path) {
                let src_fd = frame.arguments[0] as u32;
                let ofd_id = self.files.ofd_id(src_fd).unwrap_or(0);
                let mut cloned = -1;
                error = unsafe { duplicate(self.host_context, lease.host(), &mut cloned) };
                if error == 0 {
                    let inserted = if ofd_id != 0 {
                        self.files
                            .insert_from_with_ofd(3, cloned, &path[..size - 1], lease.kind(), ofd_id)
                    } else {
                        self.files
                            .insert_typed(cloned, &path[..size - 1], lease.kind())
                    };
                    if let Some(guest) = inserted {
                        self.fcntl_state.on_dup(src_fd, guest, false, false);
                        result = u64::from(guest);
                    } else {
                        if cloned >= 0 {
                            unsafe {
                                close(self.host_context, cloned);
                            }
                        }
                        error = Errno::Emfile.code();
                    }
                }
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, result)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    fn dispatch_fileport_makeport(&self, frame: &mut TrapFrame) -> bool {
        let (Some(duplicate), Some(close), Some(copy_out)) =
            (self.duplicate, self.close, self.copy_out)
        else {
            return self.complete_bsd_errno(frame, Errno::Enosys);
        };
        let guest_fd = frame.arguments[0] as u32;
        let out_ptr = frame.arguments[1];
        if out_ptr == 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        let mut path = [0u8; 1024];
        let Some(lease) = self.files.lease(guest_fd, self.host_context, Some(close)) else {
            return self.complete_bsd_errno(frame, Errno::Ebadf);
        };
        let path_slice = match self.files.path(guest_fd, &mut path) {
            Some(size) if size > 0 => &path[..size - 1],
            _ => b"/dev/fd",
        };
        let mut cloned = -1;
        let dup_err = unsafe { duplicate(self.host_context, lease.host(), &mut cloned) };
        if dup_err != 0 || cloned < 0 {
            return self.complete_bsd_err(frame, if dup_err != 0 { dup_err } else { Errno::Ebadf.code() });
        }
        let Some(port) = self
            .mach_hub
            .register_fileport(self, cloned, path_slice, lease.kind())
        else {
            unsafe {
                close(self.host_context, cloned);
            }
            return self.complete_bsd_errno(frame, Errno::Enomem);
        };
        let bytes = port.to_le_bytes();
        if unsafe { copy_out(self.host_context, out_ptr, bytes.as_ptr(), bytes.len()) } != 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        self.complete_bsd_ok(frame, 0)
    }

    fn dispatch_fileport_makefd(&self, frame: &mut TrapFrame) -> bool {
        let (Some(duplicate), Some(close)) = (self.duplicate, self.close) else {
            return self.complete_bsd_errno(frame, Errno::Enosys);
        };
        let port = frame.arguments[0] as u32;
        let Some((host_fd, path, kind)) = self.mach_hub.lookup_fileport(self.pid, port) else {
            return self.complete_bsd_errno(frame, Errno::Einval);
        };
        let mut cloned = -1;
        let dup_err = unsafe { duplicate(self.host_context, host_fd, &mut cloned) };
        if dup_err != 0 || cloned < 0 {
            return self.complete_bsd_err(frame, if dup_err != 0 { dup_err } else { Errno::Ebadf.code() });
        }
        let Some(guest_fd) = self.files.insert_typed(cloned, &path, kind) else {
            unsafe {
                close(self.host_context, cloned);
            }
            return self.complete_bsd_errno(frame, Errno::Emfile);
        };
        self.complete_bsd_ok(frame, u64::from(guest_fd))
    }

    fn dispatch_readv(&self, frame: &mut TrapFrame) -> bool {
        let fd = frame.arguments[0];
        let iov_ptr = frame.arguments[1];
        let iovcnt = frame.arguments[2] as i32;
        if !(0..=1024).contains(&iovcnt) {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        if iovcnt == 0 {
            return self.complete_bsd_ok(frame, 0);
        }
        let Some(copy_in) = self.copy_in else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut total = 0u64;
        for i in 0..(iovcnt as u64) {
            let mut iov = [0u8; 16];
            let err = unsafe { copy_in(self.host_context, iov_ptr + i * 16, iov.as_mut_ptr(), 16) };
            if err != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Efault)
                };
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            if len == 0 {
                continue;
            }
            let mut sub = *frame;
            sub.number = Syscall::Read.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = base;
            sub.arguments[2] = len;
            match files::read(self, &sub) {
                Some(Ok(n)) => {
                    total += n;
                    if n < len {
                        break;
                    }
                }
                Some(Err(e)) => {
                    return if total > 0 {
                        self.complete_bsd_ok(frame, total)
                    } else {
                        self.complete_bsd_err(frame, e)
                    };
                }
                None => return self.complete_bsd_errno(frame, Errno::Ebadf),
            }
        }
        self.complete_bsd_ok(frame, total)
    }

    fn dispatch_writev(&self, frame: &mut TrapFrame) -> bool {
        let fd = frame.arguments[0];
        let iov_ptr = frame.arguments[1];
        let iovcnt = frame.arguments[2] as i32;
        if !(0..=1024).contains(&iovcnt) {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        if iovcnt == 0 {
            return self.complete_bsd_ok(frame, 0);
        }
        let Some(copy_in) = self.copy_in else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut total = 0u64;
        for i in 0..(iovcnt as u64) {
            let mut iov = [0u8; 16];
            let err = unsafe { copy_in(self.host_context, iov_ptr + i * 16, iov.as_mut_ptr(), 16) };
            if err != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Efault)
                };
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            if len == 0 {
                continue;
            }
            let mut sub = *frame;
            sub.number = Syscall::Write.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = base;
            sub.arguments[2] = len;
            if self.dispatch_write(&mut sub, Syscall::Write).is_none() {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Ebadf)
                };
            }
            if (sub.nzcv & CARRY) != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_err(frame, sub.result[0] as u32)
                };
            }
            let n = sub.result[0];
            total += n;
            if n < len {
                break;
            }
        }
        self.complete_bsd_ok(frame, total)
    }

    fn dispatch_fcntl(&self, frame: &mut TrapFrame) -> Option<bool> {
        fcntl_ops::dispatch_fcntl(self, &self.fcntl_state, frame)
    }

    #[cfg(unix)]
    fn dispatch_socketpair(&self, frame: &mut TrapFrame) -> bool {
        // socketpair(domain, type, protocol, int sv[2])
        extern "C" {
            fn socketpair(domain: i32, ty: i32, protocol: i32, sv: *mut i32) -> i32;
            fn close(fd: i32) -> i32;
        }
        let domain = frame.arguments[0] as i32;
        let ty = (frame.arguments[1] as i32) & 0x0f; // strip flags, support SOCK_STREAM/SOCK_DGRAM
        let protocol = frame.arguments[2] as i32;
        let out_ptr = frame.arguments[3];
        if domain != 1 {
            // AF_UNIX == 1 on Darwin, Linux, and HarmonyOS
            return self.complete_bsd_errno(frame, Errno::Enotsup);
        }
        let Some(copy_out) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        if out_ptr == 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        let mut host_sv = [-1i32; 2];
        if unsafe { socketpair(1, ty, protocol, host_sv.as_mut_ptr()) } != 0 {
            return self.complete_bsd_errno(frame, Errno::Emfile);
        }
        if let Some(g0) = self.files.insert_socket(host_sv[0]) {
            if let Some(g1) = self.files.insert_socket(host_sv[1]) {
                let mut out_bytes = [0u8; 8];
                out_bytes[0..4].copy_from_slice(&g0.to_le_bytes());
                out_bytes[4..8].copy_from_slice(&g1.to_le_bytes());
                if unsafe { copy_out(self.host_context, out_ptr, out_bytes.as_ptr(), 8) } == 0 {
                    return self.complete_bsd_ok(frame, 0);
                }
                if let Some(close_cb) = self.close {
                    let _ = unsafe { self.files.close(g1, self.host_context, close_cb) };
                }
                host_sv[1] = -1;
            }
            if let Some(close_cb) = self.close {
                let _ = unsafe { self.files.close(g0, self.host_context, close_cb) };
            }
            host_sv[0] = -1;
        }
        unsafe {
            if host_sv[0] >= 0 {
                close(host_sv[0]);
            }
            if host_sv[1] >= 0 {
                close(host_sv[1]);
            }
        }
        self.complete_bsd_errno(frame, Errno::Efault)
    }

    #[cfg(not(unix))]
    fn dispatch_socketpair(&self, frame: &mut TrapFrame) -> bool {
        self.complete_bsd_errno(frame, Errno::Enosys)
    }

    #[cfg(unix)]
    fn dispatch_pipe(&self, frame: &mut TrapFrame) -> bool {
        // Darwin SYS_pipe(): returns [read_fd, write_fd] in x0, x1.
        extern "C" {
            fn pipe(fds: *mut i32) -> i32;
            fn close(fd: i32) -> i32;
        }
        let mut fds = [-1i32; 2];
        if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
            if let Some(rfd) = self.files.insert(fds[0]) {
                if let Some(wfd) = self.files.insert(fds[1]) {
                    frame.result = [u64::from(rfd), u64::from(wfd)];
                    frame.nzcv &= !CARRY;
                    self.handled.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                if let Some(close_cb) = self.close {
                    let _ = unsafe { self.files.close(rfd, self.host_context, close_cb) };
                }
            }
            unsafe {
                if fds[0] >= 0 {
                    close(fds[0]);
                }
                if fds[1] >= 0 {
                    close(fds[1]);
                }
            }
        }
        self.complete_bsd_errno(frame, Errno::Emfile)
    }

    #[cfg(not(unix))]
    fn dispatch_pipe(&self, frame: &mut TrapFrame) -> bool {
        self.complete_bsd_errno(frame, Errno::Enosys)
    }

    fn dispatch_open(&self, frame: &mut TrapFrame, syscall: Syscall) -> Option<bool> {
        let (Some(open), Some(close)) = (self.open, self.close) else {
            return None;
        };
        let is_at = matches!(syscall, Syscall::Openat | Syscall::OpenatDprotectedNp);
        let mut path = [0u8; 1024];
        let mut length = None;
        let address = frame.arguments[if is_at { 1 } else { 0 }];
        if self.copy_in.is_some() {
            match Self::copy_in_cstr(self, address, &mut path) {
                Ok(n) => length = Some(n),
                Err(code) if code == Errno::Enametoolong.code() => {}
                Err(code) => return Some(self.complete_bsd_err(frame, code)),
            }
        }
        let mut parent = -1;
        if let Some(count) = length {
            let cwd_relative = !is_at || (frame.arguments[0] as u32 as i32) == AT_FDCWD;
            if cwd_relative && count > 0 && path[0] != b'/' {
                let cwd = vpm_proc::cwd_of(self.pid);
                let base = cwd.trim_end_matches('/');
                let new_len = base.len() + 1 + count;
                if new_len >= path.len() {
                    return Some(self.complete_bsd_errno(frame, Errno::Enametoolong));
                }
                let mut combined = [0u8; 1024];
                combined[..base.len()].copy_from_slice(base.as_bytes());
                combined[base.len()] = b'/';
                combined[base.len() + 1..new_len].copy_from_slice(&path[..count]);
                path = combined;
                length = Some(new_len);
            }
        }
        if is_at && length.is_some() && path[0] != b'/' {
            let dir = frame.arguments[0] as u32 as i32;
            let mut combined = [0u8; 1024];
            let prefix = if dir == AT_FDCWD {
                combined[0] = b'/';
                1
            } else {
                let Some(fd) = self.files.host(dir as u32) else {
                    return Some(self.complete_bsd_errno(frame, Errno::Ebadf));
                };
                parent = fd;
                let Some(size) = self.files.path(dir as u32, &mut combined) else {
                    return Some(self.complete_bsd_errno(frame, Errno::Ebadf));
                };
                let mut size = size - 1;
                if size == 0 || combined[size - 1] != b'/' {
                    combined[size] = b'/';
                    size += 1;
                }
                size
            };
            let count = length.unwrap_or(0);
            if count == 0 {
                return Some(self.complete_bsd_errno(frame, Errno::Enoent));
            }
            if prefix + count >= path.len() {
                return Some(self.complete_bsd_errno(frame, Errno::Enametoolong));
            }
            combined[prefix..prefix + count].copy_from_slice(&path[..count]);
            path = combined;
            length = Some(prefix + count);
        }
        if let Some(count) = length {
            let p = &path[..count];
            if pty::is_ptmx_path(p) {
                return Some(match pty::open_ptmx(self) {
                    Ok(fd) => self.complete_bsd_ok(frame, u64::from(fd)),
                    Err(e) => self.complete_bsd_errno(frame, e),
                });
            }
            if pty::is_slave_tty_path(p) {
                return Some(match pty::open_slave(self, p) {
                    Ok(fd) => self.complete_bsd_ok(frame, u64::from(fd)),
                    Err(e) => self.complete_bsd_errno(frame, e),
                });
            }
        }
        let mut open_flags = 0u32;
        let mut host = -1;
        let mut error = if let Some(length) = length {
            let (flags_idx, mode_idx) = match syscall {
                Syscall::Open => (1, 2),
                Syscall::Openat => (2, 3),
                Syscall::OpenDprotectedNp => (1, 4),
                Syscall::OpenatDprotectedNp => (2, 5),
                // guarded_open_np(path, guard, guardflags, flags, mode)
                Syscall::GuardedOpenNp => (3, 4),
                // guarded_open_dprotected_np(path, guard, guardflags, flags, class, dpflags, mode)
                Syscall::GuardedOpenDprotectedNp => (3, 6),
                _ => unreachable!("non-open syscall routed to dispatch_open"),
            };
            open_flags = frame.arguments[flags_idx] as u32;
            unsafe {
                open(
                    self.host_context,
                    parent,
                    path.as_ptr(),
                    length,
                    open_flags,
                    frame.arguments[mode_idx] as u32,
                    &mut host,
                )
            }
        } else {
            Errno::Enametoolong.code()
        };
        let mut result = 0;
        if error == 0 {
            if let Some(guest) = self.files.insert_path(host, &path[..length.unwrap_or(0)]) {
                self.fcntl_state.on_open(guest, open_flags);
                result = u64::from(guest);
            } else {
                if host >= 0 {
                    unsafe {
                        close(self.host_context, host);
                    }
                }
                error = if host < 0 {
                    Errno::Eio.code()
                } else {
                    Errno::Emfile.code()
                };
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, result)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    fn dispatch_bsdthread_ctl(&self, frame: &mut TrapFrame) -> Option<bool> {
        let res = posix_extras::bsdthread_ctl(self, &self.posix_extras, frame)?;
        Some(self.complete_bsd_result(frame, res))
    }

    fn dispatch_work_interval_ctl(&self, frame: &mut TrapFrame) -> bool {
        let res = posix_extras::work_interval_ctl(self, &self.posix_extras, frame);
        self.complete_bsd_result(frame, res)
    }

    fn dispatch_workq_kernreturn(&self, frame: &mut TrapFrame) -> bool {
        let res = posix_extras::workq_kernreturn(self, &self.posix_extras, frame);
        self.complete_bsd_result(frame, res)
    }

    pub fn dispatch(&self, frame: &mut TrapFrame) -> bool {
        let mut raw_number = frame.number as i32;
        if raw_number == 0 && frame.arguments[0] != 0 {
            // Indirect BSD `SYS_syscall (0)`: real syscall number is in `x0`
            // and `x1..x7` shift into `arguments[0..7]`.
            raw_number = frame.arguments[0] as i32;
            frame.number = i64::from(raw_number);
            for i in 0..7 {
                frame.arguments[i] = frame.arguments[i + 1];
            }
            frame.arguments[7] = 0;
        }
        let Some(raw_syscall) = Syscall::from_raw(raw_number) else {
            return self.complete_unsupported(frame, raw_number);
        };
        let syscall = raw_syscall.normalize();

        match syscall {
            // Identity and workqueue queries used by Foundation and libdispatch.
            Syscall::Getuid => self.complete_bsd_ok(frame, u64::from(vpm_proc::cred_of(self).ruid)),
            Syscall::Geteuid => {
                self.complete_bsd_ok(frame, u64::from(vpm_proc::cred_of(self).euid))
            }
            Syscall::Getgid => self.complete_bsd_ok(frame, u64::from(vpm_proc::cred_of(self).rgid)),
            Syscall::Getegid => {
                self.complete_bsd_ok(frame, u64::from(vpm_proc::cred_of(self).egid))
            }
            Syscall::Issetugid | Syscall::WorkqOpen => self.complete_bsd_ok(frame, 0),
            Syscall::Getpid => self.complete_bsd_ok(frame, u64::from(self.pid)),
            Syscall::Getppid => {
                let ppid = vpm_proc::cred_of_pid(self.pid)
                    .map(|c| c.0)
                    .unwrap_or(self.parent_pid);
                self.complete_bsd_ok(frame, u64::from(ppid))
            }
            Syscall::Getrlimit => {
                // Darwin getrlimit(resource | _RLIMIT_POSIX_FLAG, struct rlimit *rlp).
                // libsystem_c fopen() queries RLIMIT_NOFILE (8 | 0x1000) before open().
                let Some(copy_out) = self.copy_out else {
                    return self.complete_unsupported(frame, syscall.raw());
                };
                let resource = (frame.arguments[0] as u32) & 0xFF;
                if resource > 8 {
                    return self.complete_bsd_errno(frame, Errno::Einval);
                }
                let out_ptr = frame.arguments[1];
                if out_ptr == 0 {
                    return self.complete_bsd_errno(frame, Errno::Efault);
                }
                const RLIM_INFINITY: u64 = 0x7fff_ffff_ffff_ffff;
                let (cur, max): (u64, u64) = match resource {
                    3 => (self.stack_size, 64 * 1024 * 1024), // RLIMIT_STACK
                    4 => (0, 0),                              // RLIMIT_CORE
                    8 => (10240, 10240),                      // RLIMIT_NOFILE
                    _ => (RLIM_INFINITY, RLIM_INFINITY),
                };
                let mut buf = [0u8; 16];
                buf[0..8].copy_from_slice(&cur.to_le_bytes());
                buf[8..16].copy_from_slice(&max.to_le_bytes());
                let err = unsafe { copy_out(self.host_context, out_ptr, buf.as_ptr(), buf.len()) };
                if err != 0 {
                    self.complete_bsd_errno(frame, Errno::Efault)
                } else {
                    self.complete_bsd_ok(frame, 0)
                }
            }
            Syscall::Setrlimit => self.complete_bsd_ok(frame, 0),
            Syscall::ThreadSelfid => self.complete_bsd_ok(frame, threads::id(self)),
            Syscall::Gettid => self.dispatch_gettid(frame),

            // File descriptors, writes, reads, seeks, and metadata.
            Syscall::Write
            | Syscall::Pwrite
            | Syscall::GuardedWriteNp
            | Syscall::GuardedPwriteNp => self
                .dispatch_write(frame, syscall)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::Read | Syscall::Pread | Syscall::ReadNocancel | Syscall::PreadNocancel => {
                if syscall == Syscall::Read
                    && (self.ordinary_kqueue.contains(frame.arguments[0] as u32)
                        || self.necp.contains(frame.arguments[0] as u32))
                {
                    // XNU kqueueops/necp use fo_no_read/fo_no_write (ENXIO), not EBADF.
                    return self.complete_bsd_errno(frame, Errno::Enxio);
                }
                let result = network::read(self, frame).or_else(|| files::read(self, frame));
                match result {
                    Some(res) => self.complete_bsd_result(frame, res),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::Lseek => match files::seek(self, frame) {
                Some(res) => self.complete_bsd_result(frame, res),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Open
            | Syscall::Openat
            | Syscall::OpenDprotectedNp
            | Syscall::OpenatDprotectedNp
            | Syscall::GuardedOpenNp
            | Syscall::GuardedOpenDprotectedNp => self
                .dispatch_open(frame, syscall)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::Close | Syscall::GuardedCloseNp => {
                if self.ordinary_kqueue.close(frame.arguments[0] as u32)
                    || self.necp.close(frame.arguments[0] as u32)
                {
                    return self.complete_bsd_ok(frame, 0);
                }
                if let (Some(_open), Some(close)) = (self.open, self.close) {
                    let close_fd = frame.arguments[0] as u32;
                    self.fcntl_state.on_close(close_fd);
                    network::on_close_fd(self, close_fd);
                    pty::on_close(self, close_fd);
                    #[cfg(unix)]
                    if let Some(hfd) = self.files.host(close_fd) {
                        sim_socket::on_close_host_fd(hfd);
                        files::on_close_host_fd(self.pid, hfd);
                    }
                    self.ordinary_kqueue.close_fd(close_fd);
                    let error = unsafe { self.files.close(close_fd, self.host_context, close) }
                        .unwrap_or(Errno::Ebadf.code());
                    self.complete_bsd_status(frame, error)
                } else {
                    self.complete_unsupported(frame, syscall.raw())
                }
            }

            Syscall::Ioctl => {
                #[cfg(unix)]
                if let Some(done) = sim_socket::try_ioctl(self, frame) {
                    return done;
                }
                pty::ioctl(self, frame)
            }
            Syscall::Chdir => vpm_proc::dispatch_chdir(self, frame),
            Syscall::Fchdir => vpm_proc::dispatch_fchdir(self, frame),
            Syscall::PosixSpawn => vpm_proc::dispatch_posix_spawn(self, frame),
            Syscall::Execve => vpm_proc::dispatch_execve(self, frame),
            Syscall::Fork | Syscall::Vfork => self.complete_bsd_errno(frame, Errno::Eperm),
            Syscall::Exit => vpm_proc::dispatch_exit(self, frame),
            Syscall::Wait4 => vpm_proc::dispatch_wait4(self, frame),
            Syscall::Waitid => vpm_proc::dispatch_waitid(self, frame),
            Syscall::Kill => vpm_proc::dispatch_kill(self, frame),
            Syscall::Ptrace => {
                if frame.arguments[0] == 31 {
                    self.complete_bsd_ok(frame, 0)
                } else {
                    self.complete_bsd_errno(frame, Errno::Eperm)
                }
            }

            Syscall::Link
            | Syscall::Unlink
            | Syscall::Symlink
            | Syscall::Rename
            | Syscall::Mkdir
            | Syscall::Rmdir
            | Syscall::Renameat
            | Syscall::Linkat
            | Syscall::Unlinkat
            | Syscall::Symlinkat
            | Syscall::Mkdirat
            | Syscall::RenameatxNp => match files::mutate(self, frame, syscall.raw()) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Readlink | Syscall::Readlinkat => {
                match files::readlink(self, frame, matches!(syscall, Syscall::Readlinkat)) {
                    Some(result) => self.complete_bsd_result(frame, result),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }

            Syscall::Fsync => match self.file_sync {
                Some(sync) => {
                    let error = u32::try_from(frame.arguments[0])
                        .ok()
                        .and_then(|fd| self.files.lease(fd, self.host_context, self.close))
                        .filter(|file| file.kind() == crate::vfs::DescriptorKind::File)
                        .map_or(Errno::Ebadf.code(), |file| unsafe {
                            sync(self.host_context, file.host())
                        });
                    self.complete_bsd_status(frame, error)
                }
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Ftruncate | Syscall::GuardedFtruncateNp => match self.file_truncate {
                Some(trunc) => {
                    let length = if syscall == Syscall::GuardedFtruncateNp {
                        frame.arguments[2]
                    } else {
                        frame.arguments[1]
                    };
                    let error = u32::try_from(frame.arguments[0])
                        .ok()
                        .and_then(|fd| self.files.lease(fd, self.host_context, self.close))
                        .filter(|file| file.kind() == crate::vfs::DescriptorKind::File)
                        .map_or(Errno::Ebadf.code(), |file| unsafe {
                            trunc(self.host_context, file.host(), length)
                        });
                    self.complete_bsd_status(frame, error)
                }
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::ChangeFdguardNp => {
                let error = u32::try_from(frame.arguments[0])
                    .ok()
                    .filter(|&fd| {
                        self.ordinary_kqueue.contains(fd)
                            || self.necp.contains(fd)
                            || self.files.host(fd).is_some()
                    })
                    .map_or(Errno::Ebadf.code(), |_| 0);
                self.complete_bsd_status(frame, error)
            }

            Syscall::Flock | Syscall::Fchown => {
                let error = u32::try_from(frame.arguments[0])
                    .ok()
                    .and_then(|fd| self.files.lease(fd, self.host_context, self.close))
                    .filter(|file| file.kind() == crate::vfs::DescriptorKind::File)
                    .map_or(Errno::Ebadf.code(), |_| 0);
                self.complete_bsd_status(frame, error)
            }

            Syscall::Getlogin => {
                let buf_ptr = frame.arguments[0];
                let cap = frame.arguments[1] as usize;
                if buf_ptr != 0 && cap > 0 {
                    let Some(write) = self.copy_out else {
                        return self.complete_bsd_errno(frame, Errno::Efault);
                    };
                    let login = if vpm_proc::effective_uid(self) == 0 {
                        &b"root\0"[..]
                    } else {
                        &b"mobile\0"[..]
                    };
                    let n = cap.min(login.len());
                    let mut tmp = [0u8; 8];
                    tmp[..n].copy_from_slice(&login[..n]);
                    tmp[n - 1] = 0;
                    if unsafe { write(self.host_context, buf_ptr, tmp.as_ptr(), n) } != 0 {
                        return self.complete_bsd_errno(frame, Errno::Efault);
                    }
                }
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::Setlogin
            | Syscall::Acct
            | Syscall::Revoke
            | Syscall::Chroot
            | Syscall::Mount
            | Syscall::Unmount
            | Syscall::Fmount => self.complete_bsd_ok(frame, 0),
            Syscall::Reboot => self.complete_bsd_errno(frame, Errno::Eperm),

            Syscall::Chmod
            | Syscall::Chown
            | Syscall::Lchown
            | Syscall::Fchmod
            | Syscall::Fchmodat
            | Syscall::Fchownat
            | Syscall::Chflags
            | Syscall::Fchflags
            | Syscall::Utimes
            | Syscall::Futimes
            | Syscall::ChmodExtended
            | Syscall::FchmodExtended
            | Syscall::Setattrlist
            | Syscall::Fsetattrlist
            | Syscall::Setattrlistat => self.complete_bsd_ok(frame, 0),

            // APFS/HFS-only fast-copy syscalls: report ENOTSUP (45) rather than
            // ENOSYS (78) so Darwin copyfile() / NSFileManager copyItemAtURL:
            // cleanly falls back to standard read/write copy.
            Syscall::Clonefileat | Syscall::Fclonefileat | Syscall::Copyfile => {
                self.complete_bsd_errno(frame, Errno::Enotsup)
            }
            Syscall::Fgetattrlist => match files::fgetattrlist(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_bsd_errno(frame, Errno::Enotsup),
            },
            Syscall::Getattrlistat => match files::getattrlistat(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_bsd_errno(frame, Errno::Enotsup),
            },
            Syscall::Getattrlistbulk => match files::getattrlistbulk(self, frame) {
                Some(Ok(count)) => self.complete_bsd_ok(frame, count),
                Some(Err(error)) => self.complete_bsd_status(frame, error),
                None => self.complete_bsd_errno(frame, Errno::Enotsup),
            },

            Syscall::Pathconf | Syscall::Fpathconf => {
                // Darwin _PC_* constants used by copyfile() and Foundation.
                match frame.arguments[1] {
                    4 => self.complete_bsd_ok(frame, 255),  // _PC_NAME_MAX
                    5 => self.complete_bsd_ok(frame, 1024), // _PC_PATH_MAX
                    6 => self.complete_bsd_ok(frame, 4096), // _PC_PIPE_BUF
                    27 => self.complete_bsd_errno(frame, Errno::Enotsup), // _PC_MIN_HOLE_SIZE
                    _ => self.complete_bsd_ok(frame, 0),
                }
            }

            Syscall::Getxattr => match files::xattr(self, frame, 0) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_errno(frame, Errno::Enoattr),
            },
            Syscall::Fgetxattr => match files::xattr(self, frame, 1) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_errno(frame, Errno::Enoattr),
            },
            Syscall::Setxattr => match files::xattr(self, frame, 2) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_ok(frame, 0),
            },
            Syscall::Fsetxattr => match files::xattr(self, frame, 3) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_ok(frame, 0),
            },
            Syscall::Removexattr => match files::xattr(self, frame, 4) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_ok(frame, 0),
            },
            Syscall::Fremovexattr => match files::xattr(self, frame, 5) {
                Some(Ok(n)) => self.complete_bsd_ok(frame, n),
                Some(Err(err)) => self.complete_bsd_status(frame, err),
                None => self.complete_bsd_ok(frame, 0),
            },
            Syscall::Listxattr | Syscall::Flistxattr => self.complete_bsd_ok(frame, 0),

            Syscall::Statfs | Syscall::Statfs64 => self.dispatch_statfs(frame, false),
            Syscall::Fstatfs | Syscall::Fstatfs64 => self.dispatch_statfs(frame, true),
            Syscall::Getfsstat | Syscall::Getfsstat64 => self.dispatch_getfsstat64(frame),
            Syscall::Sigaltstack => self.dispatch_sigaltstack(frame),
            Syscall::ThreadSelfcounts => self.dispatch_thread_selfcounts(frame),

            Syscall::Getattrlist => match files::getattrlist(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Fsgetpath => self
                .dispatch_fsgetpath(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::Dup => self
                .dispatch_dup(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::Dup2 | Syscall::Dup3 => {
                let old_fd = frame.arguments[0] as u32;
                let new_fd = frame.arguments[1] as u32;
                if old_fd == new_fd {
                    if self
                        .files
                        .lease(old_fd, self.host_context, self.close)
                        .is_some()
                    {
                        self.complete_bsd_ok(frame, u64::from(new_fd))
                    } else {
                        self.complete_bsd_errno(frame, Errno::Ebadf)
                    }
                } else if let (Some(duplicate), Some(close)) = (self.duplicate, self.close) {
                    let Some(lease) = self.files.lease(old_fd, self.host_context, Some(close))
                    else {
                        return self.complete_bsd_errno(frame, Errno::Ebadf);
                    };
                    let mut path = [0u8; 1024];
                    let path_slice = match self.files.path(old_fd, &mut path) {
                        Some(sz) if sz > 0 => &path[..sz - 1],
                        _ => b"",
                    };
                    let mut cloned = -1;
                    let err = unsafe { duplicate(self.host_context, lease.host(), &mut cloned) };
                    if err != 0 || cloned < 0 {
                        return self.complete_bsd_err(
                            frame,
                            if err != 0 { err } else { Errno::Ebadf.code() },
                        );
                    }
                    let old_ofd_id = self.files.ofd_id(old_fd).unwrap_or(0);
                    if unsafe {
                        self.files.insert_at_with_ofd(
                            new_fd,
                            cloned,
                            path_slice,
                            lease.kind(),
                            old_ofd_id,
                            self.host_context,
                            Some(close),
                        )
                    } {
                        let cloexec =
                            syscall == Syscall::Dup3 && (frame.arguments[2] & 0x0100_0000) != 0;
                        self.fcntl_state.on_dup(old_fd, new_fd, cloexec, false);
                        self.complete_bsd_ok(frame, u64::from(new_fd))
                    } else {
                        unsafe {
                            close(self.host_context, cloned);
                        }
                        self.complete_bsd_errno(frame, Errno::Ebadf)
                    }
                } else {
                    self.complete_unsupported(frame, syscall.raw())
                }
            }

            Syscall::Getdtablesize => self.complete_bsd_ok(frame, 10240),

            Syscall::Readv => self.dispatch_readv(frame),
            Syscall::Writev => self.dispatch_writev(frame),
            Syscall::GuardedWritevNp => {
                // guarded_writev_np(fd, guard, iov, iovcnt)
                let mut shifted = TrapFrame {
                    number: Syscall::Writev.raw() as i64,
                    arguments: [
                        frame.arguments[0],
                        frame.arguments[2],
                        frame.arguments[3],
                        0,
                        0,
                        0,
                        0,
                        0,
                    ],
                    ..Default::default()
                };
                let ok = self.dispatch_writev(&mut shifted);
                frame.result = shifted.result;
                frame.nzcv = shifted.nzcv;
                ok
            }

            Syscall::Pipe | Syscall::Pipe2 => self.dispatch_pipe(frame),

            Syscall::Fcntl => self
                .dispatch_fcntl(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::Access | Syscall::Faccessat => {
                match files::access(self, frame, syscall.raw()) {
                    Some(error) => self.complete_bsd_status(frame, error),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::AccessExtended => match files::access_extended(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Getdirentries64 => match files::directory(self, frame) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::Stat
            | Syscall::Fstat
            | Syscall::Lstat
            | Syscall::Fstatat
            | Syscall::Stat64
            | Syscall::Fstat64
            | Syscall::Lstat64
            | Syscall::Fstatat64
            | Syscall::StatExtended
            | Syscall::LstatExtended
            | Syscall::FstatExtended
            | Syscall::Stat64Extended
            | Syscall::Lstat64Extended
            | Syscall::Fstat64Extended => {
                match files::stat(self, frame, syscall.raw()) {
                    Some(error) => self.complete_bsd_status(frame, error),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }

            // Networking.
            Syscall::Recvmsg
            | Syscall::Sendmsg
            | Syscall::Recvfrom
            | Syscall::Accept
            | Syscall::Getpeername
            | Syscall::Getsockname
            | Syscall::Select
            | Syscall::Pselect
            | Syscall::Socket
            | Syscall::Connect
            | Syscall::Connectx
            | Syscall::Bind
            | Syscall::Setsockopt
            | Syscall::Listen
            | Syscall::Getsockopt
            | Syscall::Sendto
            | Syscall::Shutdown
            | Syscall::Poll
            | Syscall::Sendfile
            | Syscall::Disconnectx
            | Syscall::SocketDelegate
            | Syscall::NecpMatchPolicy
            | Syscall::RecvmsgX
            | Syscall::SendmsgX
            | Syscall::NetagentTrigger
            | Syscall::NetQosGuideline => match network::dispatch(self, frame, syscall.raw()) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            // Signals, proc_info, sysctl, csops, time, and VM.
            Syscall::Sigprocmask | Syscall::PthreadSigmask => match signals::mask(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Sigaction => {
                // Accept handler registration; guest signal delivery to registered
                // handlers is not wired yet, but reporting success lets libsystem
                // install its workqueue disposition.
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::PthreadKill => {
                let valid = frame.arguments[0] != 0 && frame.arguments[1] < MAX_SIGNAL_NUMBER;
                if valid {
                    self.complete_bsd_ok(frame, 0)
                } else {
                    self.complete_bsd_errno(frame, Errno::Esrch)
                }
            }
            Syscall::DisableThreadsignal => self.complete_bsd_ok(frame, 0),
            Syscall::MemorystatusAvailableMemory => {
                self.complete_bsd_ok(frame, 2 * 1024 * 1024 * 1024)
            }
            Syscall::ProcInfo => match proc_info::query(self, frame) {
                Some((0, result)) => self.complete_bsd_ok(frame, result),
                Some((error, _)) => self.complete_bsd_err(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::ProcInfoExtendedId => match proc_info::query_extended_id(self, frame) {
                Some((0, result)) => self.complete_bsd_ok(frame, result),
                Some((error, _)) => self.complete_bsd_err(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::ShmOpen
            | Syscall::ShmUnlink
            | Syscall::SemOpen
            | Syscall::SemClose
            | Syscall::SemUnlink
            | Syscall::SemWait
            | Syscall::SemTrywait
            | Syscall::SemPost => posix_shm::dispatch(self, frame, syscall),
            Syscall::SemWaitNocancel => unreachable!("normalized"),
            Syscall::MapWithLinkingNp => {
                // Standalone Apple dyld probes `map_with_linking_np(550)` as an optional
                // kernel fast-path and cleanly falls back to `mmap` + userland fixups on ENOSYS.
                self.complete_bsd_errno(frame, Errno::Enosys)
            }
            Syscall::Sysctl => match sysctl::query(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Sysctlbyname => match sysctl::query_by_name(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Csops | Syscall::CsopsAudittoken => match csops::csops(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Gettimeofday => match time::gettimeofday(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::SigsuspendNocancel => match semwait::suspend(self, frame) {
                Some(error) => self.complete_bsd_err(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::PthreadCanceled => {
                let res = posix_extras::pthread_canceled(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::PthreadMarkcancel => {
                let res = posix_extras::pthread_markcancel(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::SemwaitSignal | Syscall::SemwaitSignalNocancel => {
                match semwait::semwait(self, frame) {
                    Some(error) => self.complete_bsd_status(frame, error),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::Mprotect => match memory::protect(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Mmap => match memory::mmap(self, frame) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Munmap => match memory::unmap(self, frame) {
                Some(error) => self.complete_bsd_status(frame, error),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::MacSyscall => {
                // HarmonyOS has no XNU MAC policy module. Emulate only the container
                // discovery operations that Apple's libsystem needs during dyld
                // initialization; every other sandbox operation keeps ENOSYS.
                match sandbox::sandbox_ms(self, frame) {
                    Some(error) => self.complete_bsd_status(frame, error),
                    None => self.complete_bsd_errno(frame, Errno::Enosys),
                }
            }
            Syscall::SharedRegionCheckNp => {
                if frame.arguments[0] == u64::MAX {
                    return self.complete_bsd_ok(frame, 0);
                }
                if self.shared_region_base == 0 {
                    return self.complete_unsupported(frame, syscall.raw());
                }
                let Some(copy_out) = self.copy_out else {
                    return self.complete_unsupported(frame, syscall.raw());
                };
                let bytes = self.shared_region_base.to_le_bytes();
                let error = unsafe {
                    copy_out(
                        self.host_context,
                        frame.arguments[0],
                        bytes.as_ptr(),
                        bytes.len(),
                    )
                };
                self.complete_bsd_status(frame, error)
            }
            Syscall::Getentropy => match self.get_entropy {
                Some(get_entropy) => {
                    let error = unsafe {
                        get_entropy(self.host_context, frame.arguments[0], frame.arguments[1])
                    };
                    self.complete_bsd_status(frame, error)
                }
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::NecpOpen => necp::open(self, frame),
            Syscall::NecpClientAction => necp::client_action(self, frame),
            Syscall::NecpSessionOpen => necp::session_open(self, frame),
            Syscall::NecpSessionAction => necp::session_action(self, frame),
            Syscall::CrossarchTrap => {
                // This ARM64 host does not provide cross-architecture translation.
                // Namespace zero follows XNU's documented ENOTSUP result, including
                // BSD carry semantics, rather than pretending a translator exists.
                if frame.arguments[0] == 0 {
                    self.complete_bsd_errno(frame, Errno::Enotsup)
                } else {
                    self.complete_unsupported(frame, syscall.raw())
                }
            }

            // Threads, kqueues, synchronization, and telemetry.
            Syscall::BsdthreadCtl => self
                .dispatch_bsdthread_ctl(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::FileportMakeport => self.dispatch_fileport_makeport(frame),
            Syscall::FileportMakefd => self.dispatch_fileport_makefd(frame),

            Syscall::KeventQos => match kevent::qos(self, frame) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Kevent | Syscall::Kevent64 => match self.ordinary_kqueue.kevent(self, frame) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::KqueueWorkloopCtl => {
                let cmd = frame.arguments[0];
                let params = frame.arguments[2];
                let size = frame.arguments[3];
                if params == 0 || size < 16 || !matches!(cmd, 1 | 2) {
                    self.complete_bsd_errno(frame, Errno::Einval)
                } else {
                    self.complete_bsd_ok(frame, 0)
                }
            }
            Syscall::KeventId => match kevent::id(self, frame) {
                Some(result) => self.complete_bsd_result(frame, result),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::Kqueue | Syscall::GuardedKqueueNp => {
                let fd = self.ordinary_kqueue.create();
                if fd == 0 {
                    self.complete_bsd_errno(frame, Errno::Eagain)
                } else {
                    self.complete_bsd_ok(frame, u64::from(fd))
                }
            }
            Syscall::BsdthreadCreate => match threads::bsd_create(self, frame) {
                Ok(port) => self.complete_bsd_ok(frame, port),
                Err(error) => self.complete_bsd_err(frame, error),
            },
            Syscall::OsFaultWithPayload => {
                // Non-fatal XNU telemetry/diagnostic syscall (used by QuartzCore/SwiftUI).
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::WorkIntervalCtl => self.dispatch_work_interval_ctl(frame),
            Syscall::WorkqKernreturn => self.dispatch_workq_kernreturn(frame),
            Syscall::PsynchMutexwait
            | Syscall::PsynchMutexdrop
            | Syscall::PsynchCvbroad
            | Syscall::PsynchCvsignal
            | Syscall::PsynchCvwait
            | Syscall::PsynchCvclrprepost
            | Syscall::PsynchRwRdlock
            | Syscall::PsynchRwWrlock
            | Syscall::PsynchRwUnlock
            | Syscall::PsynchRwLongrdlock
            | Syscall::PsynchRwYieldwrlock
            | Syscall::PsynchRwDowngrade
            | Syscall::PsynchRwUpgrade
            | Syscall::PsynchRwUnlock2 => {
                psynch::dispatch(self, frame);
                self.handled.fetch_add(1, Ordering::Relaxed);
                true
            }
            Syscall::UlockWait | Syscall::UlockWake | Syscall::UlockWait2 => {
                let owner = self as *const Self as usize;
                let result = if syscall != Syscall::UlockWake {
                    ulock::wait_controlled(
                        self.copy_in,
                        self.host_context,
                        owner,
                        frame,
                        Some(ulock::WaitControl {
                            stopping: &self.stopping,
                            leave: self.wait_leave,
                            enter: self.wait_enter,
                        }),
                        self.clock,
                    )
                } else {
                    ulock::wake(owner, frame)
                };
                ulock::apply(frame, result, CARRY);
                self.handled.fetch_add(1, Ordering::Relaxed);
                true
            }
            Syscall::BsdthreadRegister => match self.register_pthread(frame) {
                Ok(()) => {
                    // A live native scheduler is required before libdispatch may
                    // install/use its workloop callback. Without bit 7 it
                    // leaves that callback null even if requests are issued.
                    let workloop = if self.wait_leave.is_some() && self.wait_enter.is_some() {
                        PTHREAD_FEATURE_WORKLOOP
                    } else {
                        0
                    };
                    self.complete_bsd_ok(frame, PTHREAD_FEATURE_BASE | workloop)
                }
                Err(errno) => self.complete_bsd_errno(frame, errno),
            },

            // ARM64 machine-dependent fast trap.
            Syscall::Arm64MachineTrap => match Arm64MachineOp::from_raw(frame.arguments[3]) {
                Some(Arm64MachineOp::IcacheFlush | Arm64MachineOp::DcacheFlush) => {
                    frame.result = [frame.arguments[0], frame.arguments[1]];
                    self.handled.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Some(Arm64MachineOp::ThreadFastSetCthreadSelf) => {
                    threads::set_tsd(self, frame.arguments[0]);
                    frame.result = [frame.arguments[0], frame.arguments[1]];
                    self.handled.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Some(Arm64MachineOp::ThreadFastGetCthreadSelf) => {
                    frame.result = [threads::tsd(self), frame.arguments[1]];
                    self.handled.fetch_add(1, Ordering::Relaxed);
                    true
                }
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            // Mach traps.
            Syscall::MachAbsoluteTime | Syscall::MachContinuousTime => {
                let kind = if syscall == Syscall::MachContinuousTime {
                    ClockKind::Continuous
                } else {
                    ClockKind::Monotonic
                };
                if let Some(clock) = self.clock {
                    let mut value = 0;
                    if unsafe { clock(self.host_context, kind.raw(), &mut value) } == 0 {
                        frame.result = [ns_to_mach_ticks(value), frame.arguments[1]];
                        self.handled.fetch_add(1, Ordering::Relaxed);
                        return true;
                    }
                }
                self.complete_unsupported(frame, syscall.raw())
            }
            Syscall::MachTimebaseInfo => {
                let Some(copy_out) = self.copy_out else {
                    return self.complete_unsupported(frame, syscall.raw());
                };
                // Apple A15/iOS arm64e standard 24 MHz Mach timebase (125/3 ns/tick).
                // Required by libswift_Concurrency (ContinuousClock / AsyncAlgorithmsInternal)
                // which hardcodes 24 MHz when converting Swift task deadlines to ticks.
                let mut value = [0u8; 8];
                value[..4].copy_from_slice(&125u32.to_le_bytes());
                value[4..].copy_from_slice(&3u32.to_le_bytes());
                let error = unsafe {
                    copy_out(
                        self.host_context,
                        frame.arguments[0],
                        value.as_ptr(),
                        value.len(),
                    )
                };
                self.complete_mach(frame, u64::from(error))
            }
            Syscall::MachWaitUntil => {
                let deadline_ns = mach_ticks_to_ns(frame.arguments[0]);
                if let Some(clock) = self.clock {
                    let mut now = 0u64;
                    if unsafe { clock(self.host_context, ClockKind::Monotonic.raw(), &mut now) } == 0
                        && deadline_ns > now
                    {
                        let wait_ns = (deadline_ns - now).min(60_000_000_000);
                        let hooks = self.wait_leave.zip(self.wait_enter);
                        if let Some((leave, _)) = hooks {
                            unsafe { leave() };
                        }
                        std::thread::sleep(std::time::Duration::from_nanos(wait_ns));
                        if let Some((_, enter)) = hooks {
                            unsafe { enter() };
                        }
                    }
                }
                self.complete_mach(frame, 0)
            }
            Syscall::HostCreateMachVoucher => self
                .dispatch_host_create_mach_voucher(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::ThreadGetSpecialReplyPort => {
                // XNU ipc_tt.c: rebinding a thread's special reply port only drops
                // the kernel's internal turnstile reference to the previous port;
                // userspace owns and destroys the Mach port name explicitly.
                let name = self.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap_or(0);
                let _ = threads::swap_reply(self, name);
                self.complete_mach(frame, u64::from(name))
            }
            Syscall::MachMsg | Syscall::MachMsgOverwrite => match ipc::message(self, frame) {
                Some(result) => self.complete_mach(frame, u64::from(result)),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::MachMsg2 => match ipc::message2(self, frame) {
                Some(result) => self.complete_mach(frame, u64::from(result)),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::TaskNameForPid | Syscall::TaskForPid => self.dispatch_task_name_for_pid(frame),
            Syscall::PidForTask => {
                let target_port = frame.arguments[0] as u32;
                let out_ptr = frame.arguments[1];
                let resolved_pid = if target_port == IdentityPort::Task.raw() {
                    Some(self.pid)
                } else {
                    self.mach_hub.pid_for_task_port(self.pid, target_port)
                };
                let Some(found_pid) = resolved_pid else {
                    return self.complete_mach(frame, KernReturn::Failure.as_u64());
                };
                if let Some(copy_out) = self.copy_out {
                    let pid_bytes = found_pid.to_le_bytes();
                    let err = unsafe {
                        copy_out(self.host_context, out_ptr, pid_bytes.as_ptr(), pid_bytes.len())
                    };
                    self.complete_mach(frame, u64::from(err))
                } else {
                    self.complete_mach(frame, KernReturn::Failure.as_u64())
                }
            }
            Syscall::MacxTriggers
            | Syscall::MacxBackingStoreSuspend
            | Syscall::MacxBackingStoreRecovery
            | Syscall::PfzExit
            | Syscall::MachVmReclaimUpdateKernelAccounting => self.complete_mach(frame, 0),
            Syscall::DebugControlPortForPid => {
                self.complete_mach_return(frame, KernReturn::Failure)
            }
            Syscall::ExclavesCtl
            | Syscall::MachVoucherExtractAttrRecipe
            | Syscall::ClockSleep
            | Syscall::MacxSwapon
            | Syscall::MacxSwapoff
            | Syscall::SemaphoreSignalThread => {
                self.complete_mach_return(frame, KernReturn::NotSupported)
            }
            Syscall::IokitUserClientTrap => {
                let connect_port = frame.arguments[0] as u32;
                let index = frame.arguments[1] as u32;
                let trap_args = [
                    frame.arguments[2],
                    frame.arguments[3],
                    frame.arguments[4],
                    frame.arguments[5],
                    frame.arguments[6],
                    frame.arguments[7],
                ];
                let res = iokit::user_client_trap(self, connect_port, index, &trap_args);
                self.complete_mach(frame, res)
            }
            Syscall::TaskDyldProcessInfoNotifyGet => {
                self.dispatch_dyld_process_info_notify_get(frame)
            }
            Syscall::MachPortConstruct => self
                .dispatch_mach_port_construct(frame)
                .unwrap_or_else(|| self.complete_unsupported(frame, syscall.raw())),

            Syscall::SemaphoreSignal
            | Syscall::SemaphoreSignalAll
            | Syscall::SemaphoreWait
            | Syscall::SemaphoreWaitSignal
            | Syscall::SemaphoreTimedwait
            | Syscall::SemaphoreTimedwaitSignal => match semaphore::dispatch(self, frame) {
                Some(result) => self.complete_mach(frame, u64::from(result)),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::MachPortAllocate
            | Syscall::MachPortInsertRight
            | Syscall::MachPortMoveMember
            | Syscall::MachPortInsertMember
            | Syscall::MachPortExtractMember
            | Syscall::MachPortDestruct
            | Syscall::MachPortGetAttributes
            | Syscall::MachPortGuard
            | Syscall::MachPortUnguard
            | Syscall::MachPortType
            | Syscall::SwtchPri
            | Syscall::Swtch
            | Syscall::ThreadSwitch
            | Syscall::MkTimerCreate
            | Syscall::MkTimerDestroy
            | Syscall::MkTimerArm
            | Syscall::MkTimerCancel
            | Syscall::MkTimerArmLeeway => match ports::dispatch(self, frame) {
                Some(result) => self.complete_mach(frame, u64::from(result)),
                None => self.complete_unsupported(frame, syscall.raw()),
            },

            Syscall::MachPortModRefs => {
                if let Some(result) = ports::dispatch(self, frame) {
                    return self.complete_mach(frame, u64::from(result));
                }
                if frame.arguments[0] == IdentityPort::Task.as_u64()
                    && frame.arguments[2] == MachPortRight::Send.raw()
                {
                    let result = self.ports.modify_send_refs(
                        frame.arguments[1] as u32,
                        frame.arguments[3] as u32 as i32,
                    );
                    self.iokit.reap(self);
                    self.complete_mach(frame, u64::from(result))
                } else {
                    self.complete_unsupported(frame, syscall.raw())
                }
            }

            Syscall::ThreadSelf => {
                let result = if let Some(port) = threads::port(self) {
                    self.ports.acquire_send(port).then_some(u64::from(port))
                } else {
                    self.acquire_identity_port(Syscall::ThreadSelf)
                };
                match result {
                    Some(port) => self.complete_mach(frame, port),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::TaskSelf | Syscall::HostSelf => match self.acquire_identity_port(syscall) {
                Some(port) => self.complete_mach(frame, port),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::MachReplyPort => {
                let name = self.ports.construct(MPO_REPLY_PORT).unwrap_or(0);
                self.complete_mach(frame, u64::from(name))
            }
            Syscall::MachVmDeallocate
                if frame.arguments[0] == IdentityPort::Task.as_u64() =>
            {
                match self.vm_deallocate {
                    Some(deallocate) => {
                        let result = unsafe {
                            deallocate(self.host_context, frame.arguments[1], frame.arguments[2])
                        };
                        self.complete_mach(frame, u64::from(result))
                    }
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::MachVmPurgableControl
                if frame.arguments[0] == IdentityPort::Task.as_u64() =>
            {
                // Recognize XNU's purge-control trap without claiming volatile
                // transitions or reclaim. An unsupported operation must return a
                // real Mach error, not terminate the calling workqueue upcall.
                self.complete_mach_return(frame, KernReturn::NotSupported)
            }
            Syscall::MachVmMap if frame.arguments[0] == IdentityPort::Task.as_u64() => {
                match self.map_guest(
                    frame.arguments[1],
                    frame.arguments[2],
                    frame.arguments[3],
                    frame.arguments[4] as u32,
                    frame.arguments[5] as u32,
                ) {
                    Some(result) => self.complete_mach(frame, result),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::MachVmAllocate if frame.arguments[0] == IdentityPort::Task.as_u64() => {
                match self.map_guest(
                    frame.arguments[1],
                    frame.arguments[2],
                    ARM64_PAGE_MASK,
                    frame.arguments[3] as u32,
                    VM_PROT_READ_WRITE,
                ) {
                    Some(result) => self.complete_mach(frame, result),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::MachPortRequestNotification
                if frame.arguments[0] == IdentityPort::Task.as_u64() =>
            {
                let target_name = frame.arguments[1] as u32;
                let msgid = frame.arguments[2] as u32;
                let sync = frame.arguments[3] as u32;
                let notify_name = frame.arguments[4] as u32;
                let notify_poly = frame.arguments[5] as u32;
                let result = xpc::request_notification_sim(
                    self,
                    target_name,
                    msgid,
                    sync,
                    notify_name,
                    notify_poly,
                );
                let out = match result {
                    Ok(previous) => self.copy_out.map(|write| unsafe {
                        u64::from(write(
                            self.host_context,
                            frame.arguments[6],
                            previous.to_le_bytes().as_ptr(),
                            size_of::<u32>(),
                        ))
                    }),
                    Err(error) => Some(u64::from(error)),
                };
                match out {
                    Some(value) => self.complete_mach(frame, value),
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::MachGenerateActivityId => match activity::generate(self, frame) {
                Some(result) => self.complete_mach(frame, u64::from(result)),
                None => self.complete_unsupported(frame, syscall.raw()),
            },
            Syscall::MachPortDeallocate
                if frame.arguments[0] == IdentityPort::Task.as_u64() =>
            {
                let name = frame.arguments[1] as u32;
                if name == 0 || name == u32::MAX {
                    return self.complete_mach(frame, 0);
                }
                if name == IdentityPort::Task.raw()
                    || name == IdentityPort::Thread.raw()
                    || name == IdentityPort::Host.raw()
                {
                    let _ = self.ports.deallocate(name);
                    if !self.ports.has_send(name) {
                        let _ = self.ports.acquire_send(name);
                    }
                    return self.complete_mach(frame, 0);
                }
                let result = if let Some(res) = xpc::drop_alias_or_external_send_once(self, name) {
                    res
                } else {
                    let r = self.ports.deallocate(name);
                    if r == KernReturn::InvalidRight.code() {
                        if let Some(res) = xpc::drop_self_send_once(self, name) {
                            res
                        } else {
                            let dr = self.ports.modify_dead_name_refs(name, -1);
                            if dr == KernReturn::Success.code() {
                                dr
                            } else {
                                r
                            }
                        }
                    } else {
                        r
                    }
                };
                self.finish_send_release(name, result);
                self.iokit.reap(self);
                self.complete_mach(frame, u64::from(result))
            }
            Syscall::MachVmProtect if frame.arguments[0] == IdentityPort::Task.as_u64() => {
                match self.vm_protect {
                    Some(protect) => {
                        let result = unsafe {
                            protect(
                                self.host_context,
                                frame.arguments[1],
                                frame.arguments[2],
                                frame.arguments[3] as u32,
                                frame.arguments[4] as u32,
                            )
                        };
                        self.complete_mach(frame, u64::from(result))
                    }
                    None => self.complete_unsupported(frame, syscall.raw()),
                }
            }
            Syscall::MachVmDeallocate
            | Syscall::MachVmPurgableControl
            | Syscall::MachVmMap
            | Syscall::MachVmAllocate
            | Syscall::MachPortRequestNotification
            | Syscall::MachPortDeallocate
            | Syscall::MachVmProtect => self.complete_unsupported(frame, syscall.raw()),

            // Additional Darwin BSD syscalls absorbed from XNU kernel audit.
            Syscall::KdebugTrace
            | Syscall::KdebugTrace64
            | Syscall::KdebugTraceString => self.complete_bsd_ok(frame, 0),
            Syscall::Iopolicysys => {
                // (cmd, struct _iopol_param_t { int iop_scope, iop_iotype, iop_policy }):
                // IOPOL_CMD_GET = 1, IOPOL_CMD_SET = 2; scope 0=PROCESS, 1=THREAD, 2=DARWIN_BG.
                // Needed by Foundation `NSFileCoordinator` (`IOPOL_TYPE_VFS_MATERIALIZE_DATALESS_FILES`).
                use std::cell::RefCell;
                thread_local! {
                    static THREAD_IOPOL: RefCell<[i32; 32]> = const { RefCell::new([0i32; 32]) };
                }
                let cmd = frame.arguments[0];
                let param_addr = frame.arguments[1];
                let (Some(read), Some(write)) = (self.copy_in, self.copy_out) else {
                    return self.complete_bsd_ok(frame, 0);
                };
                if param_addr == 0 {
                    return self.complete_bsd_errno(frame, Errno::Efault);
                }
                let mut raw = [0u8; 12];
                if unsafe { read(self.host_context, param_addr, raw.as_mut_ptr(), raw.len()) } != 0
                {
                    return self.complete_bsd_errno(frame, Errno::Efault);
                }
                let scope = i32::from_le_bytes(raw[0..4].try_into().unwrap());
                let iotype = i32::from_le_bytes(raw[4..8].try_into().unwrap());
                let policy = i32::from_le_bytes(raw[8..12].try_into().unwrap());
                if !(0..=2).contains(&scope) || !(0..32).contains(&iotype) {
                    return self.complete_bsd_errno(frame, Errno::Einval);
                }
                match cmd {
                    2 => {
                        // IOPOL_CMD_SET
                        if scope == 1 {
                            THREAD_IOPOL.with(|t| t.borrow_mut()[iotype as usize] = policy);
                        } else {
                            proc_iopol_map()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert((self.pid, scope, iotype), policy);
                        }
                        self.complete_bsd_ok(frame, 0)
                    }
                    1 => {
                        // IOPOL_CMD_GET
                        let val = if scope == 1 {
                            THREAD_IOPOL.with(|t| t.borrow()[iotype as usize])
                        } else {
                            *proc_iopol_map()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&(self.pid, scope, iotype))
                                .unwrap_or(&0)
                        };
                        let bytes = val.to_le_bytes();
                        if unsafe {
                            write(
                                self.host_context,
                                param_addr.wrapping_add(8),
                                bytes.as_ptr(),
                                bytes.len(),
                            )
                        } != 0
                        {
                            self.complete_bsd_errno(frame, Errno::Efault)
                        } else {
                            self.complete_bsd_ok(frame, 0)
                        }
                    }
                    _ => self.complete_bsd_errno(frame, Errno::Einval),
                }
            }
            Syscall::Madvise => {
                // Advisory hints MADV_NORMAL(0)..MADV_PAGEOUT(10), including
                // MADV_FREE_REUSABLE(7)/MADV_FREE_REUSE(8)/MADV_CAN_REUSE(9)
                // used by V8's DiscardSystemPages/SetPermissions and libmalloc,
                // do not guarantee immediate zeroing on Darwin and are valid
                // no-ops returning 0. MADV_ZERO(11) requires guaranteed zeroing
                // and remains ENOTSUP until backed by explicit zeroing.
                if frame.arguments[2] <= 10 {
                    self.complete_bsd_ok(frame, 0)
                } else {
                    self.complete_bsd_errno(frame, Errno::Enotsup)
                }
            }
            Syscall::KdebugTypefilter => self.complete_bsd_errno(frame, Errno::Einval),
            Syscall::Setuid
            | Syscall::Setgid
            | Syscall::Seteuid
            | Syscall::Setegid
            | Syscall::Setreuid
            | Syscall::Setregid => vpm_proc::dispatch_setcred(self, frame, syscall.raw()),
            Syscall::Settid => vpm_proc::dispatch_settid(self, frame, false),
            Syscall::SettidWithPid => vpm_proc::dispatch_settid(self, frame, true),
            Syscall::Setsid
            | Syscall::Getsid
            | Syscall::Getpgrp
            | Syscall::Getpgid
            | Syscall::Setpgid => vpm_proc::dispatch_session_pgrp(self, frame, syscall.raw()),
            Syscall::Persona => vpm_proc::dispatch_persona(self, frame),
            Syscall::Auditon
            | Syscall::GetauditAddr
            | Syscall::SetauditAddr
            | Syscall::AuditSessionSelf
            | Syscall::AuditSessionJoin
            | Syscall::AuditSessionPort => vpm_proc::dispatch_audit(self, frame, syscall.raw()),
            Syscall::PidSuspend => vpm_proc::dispatch_pid_suspend_resume(self, frame, true),
            Syscall::PidResume => vpm_proc::dispatch_pid_suspend_resume(self, frame, false),
            Syscall::Coalition => vpm_proc::dispatch_coalition(self, frame),
            Syscall::CoalitionInfo
            | Syscall::KasInfo
            | Syscall::StackSnapshotWithConfig
            | Syscall::Microstackshot
            | Syscall::GrabPgoData => self.complete_bsd_errno(frame, Errno::Enotsup),
            Syscall::Gethostuuid => vpm_proc::dispatch_gethostuuid(self, frame),
            Syscall::MemorystatusGetLevel => vpm_proc::dispatch_memorystatus_get_level(self, frame),
            Syscall::Csrctl => vpm_proc::dispatch_csrctl(self, frame),
            Syscall::Fsctl | Syscall::Ffsctl => vpm_proc::dispatch_fsctl(self, frame),
            Syscall::TerminateWithPayload => {
                vpm_proc::dispatch_terminate_with_payload(self, frame, false)
            }
            Syscall::AbortWithPayload => {
                vpm_proc::dispatch_terminate_with_payload(self, frame, true)
            }
            Syscall::TaskInspectForPid | Syscall::TaskReadForPid => {
                self.complete_bsd_errno(frame, Errno::Eperm)
            }
            Syscall::Umask | Syscall::UmaskExtended => {
                fcntl_ops::dispatch_umask(&self.fcntl_state, frame, false)
            }
            Syscall::Getumask => fcntl_ops::dispatch_umask(&self.fcntl_state, frame, true),
            Syscall::Getgroups => {
                let res = posix_extras::getgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Setgroups => {
                let res = posix_extras::setgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Setsgroups => {
                let res = posix_extras::setsgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Getsgroups => {
                let res = posix_extras::getsgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Setwgroups => {
                let res = posix_extras::setwgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Getwgroups => {
                let res = posix_extras::getwgroups(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Setpriority => {
                let res = posix_extras::setpriority(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Getpriority => {
                let res = posix_extras::getpriority(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Setitimer => {
                let res = posix_extras::setitimer(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Getitimer => {
                let res = posix_extras::getitimer(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Adjtime => {
                let res = posix_extras::adjtime(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::NtpAdjtime => {
                let res = posix_extras::ntp_adjtime(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::NtpGettime => {
                let res = posix_extras::ntp_gettime(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::MachBridgeRemoteTime => {
                let res = posix_extras::mach_bridge_remote_time(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::MachEventlinkSignal => {
                let res = posix_extras::mach_eventlink_signal(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::MachEventlinkWaitUntil => {
                let res = posix_extras::mach_eventlink_wait_until(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::MachEventlinkSignalWaitUntil => {
                let res =
                    posix_extras::mach_eventlink_signal_wait_until(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Shmget => {
                let res = posix_extras::shmget(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Shmat => {
                let res = posix_extras::shmat(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Shmctl => {
                let res = posix_extras::shmctl(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Shmdt => {
                let res = posix_extras::shmdt(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Shmsys => {
                let res = posix_extras::shmsys(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Semget => {
                let res = posix_extras::semget(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Semop => {
                let res = posix_extras::semop(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Semctl => {
                let res = posix_extras::semctl(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Semsys => {
                let res = posix_extras::semsys(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Msgget => {
                let res = posix_extras::msgget(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Msgsnd => {
                let res = posix_extras::msgsnd(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Msgrcv => {
                let res = posix_extras::msgrcv(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Msgctl => {
                let res = posix_extras::msgctl(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Msgsys => {
                let res = posix_extras::msgsys(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioRead => {
                let res = posix_extras::aio_read(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioWrite => {
                let res = posix_extras::aio_write(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioReadv => {
                let res = posix_extras::aio_readv(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioWritev => {
                let res = posix_extras::aio_writev(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioFsync => {
                let res = posix_extras::aio_fsync(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioError => {
                let res = posix_extras::aio_error(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioReturn => {
                let res = posix_extras::aio_return(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioCancel => {
                let res = posix_extras::aio_cancel(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::AioSuspend => {
                let res = posix_extras::aio_suspend(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::LioListio => {
                let res = posix_extras::lio_listio(self, &self.posix_extras, frame);
                self.complete_bsd_result(frame, res)
            }
            Syscall::Preadv => fcntl_ops::dispatch_preadv(self, frame),
            Syscall::Pwritev => fcntl_ops::dispatch_pwritev(self, frame),
            Syscall::Freadlink => fcntl_ops::dispatch_freadlink(self, frame),
            Syscall::Exchangedata => fcntl_ops::dispatch_exchangedata(self, frame),
            Syscall::FsgetpathExt => fcntl_ops::dispatch_fsgetpath_ext(self, frame),
            Syscall::Getdirentries => fcntl_ops::dispatch_getdirentries(self, frame),
            Syscall::OpenExtended => fcntl_ops::dispatch_open_extended(self, frame),
            Syscall::MkdirExtended => fcntl_ops::dispatch_mkdir_extended(self, frame),
            Syscall::Mkfifo => fcntl_ops::dispatch_mkfifo(self, frame),
            Syscall::MkfifoExtended => fcntl_ops::dispatch_mkfifo_extended(self, frame),
            Syscall::Mkfifoat => fcntl_ops::dispatch_mkfifoat(self, frame),
            Syscall::Mknod => fcntl_ops::dispatch_mknod(self, frame),
            Syscall::Mknodat => fcntl_ops::dispatch_mknodat(self, frame),
            Syscall::PthreadChdir => {
                fcntl_ops::dispatch_pthread_chdir(self, &self.fcntl_state, frame)
            }
            Syscall::PthreadFchdir => {
                fcntl_ops::dispatch_pthread_fchdir(self, &self.fcntl_state, frame)
            }
            Syscall::Sigpending => {
                let ptr = frame.arguments[0];
                if ptr != 0 {
                    if let Some(write) = self.copy_out {
                        if unsafe { write(self.host_context, ptr, 0u32.to_le_bytes().as_ptr(), 4) }
                            != 0
                        {
                            return self.complete_bsd_errno(frame, Errno::Efault);
                        }
                    }
                }
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::Getrusage => {
                let ptr = frame.arguments[1];
                if ptr != 0 {
                    if let Some(write) = self.copy_out {
                        let zeros = [0u8; 144];
                        if unsafe { write(self.host_context, ptr, zeros.as_ptr(), zeros.len()) }
                            != 0
                        {
                            return self.complete_bsd_errno(frame, Errno::Efault);
                        }
                    }
                }
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::Mincore => {
                let len = frame.arguments[1];
                let vec_ptr = frame.arguments[2];
                if len > 0 && vec_ptr != 0 {
                    let pages = len.div_ceil(16384).min(65536) as usize;
                    if let Some(write) = self.copy_out {
                        let ones = vec![1u8; pages];
                        if unsafe { write(self.host_context, vec_ptr, ones.as_ptr(), ones.len()) }
                            != 0
                        {
                            return self.complete_bsd_errno(frame, Errno::Efault);
                        }
                    }
                }
                self.complete_bsd_ok(frame, 0)
            }
            Syscall::Identitysvc => {
                if frame.arguments[0] == 2 {
                    // KAUTH_EXTLOOKUP_WORKER: park until process stops
                    while !self.stopping.load(Ordering::Acquire) {
                        let hooks = self.wait_leave.zip(self.wait_enter);
                        if let Some((leave, _)) = hooks {
                            unsafe { leave() };
                        }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        if let Some((_, enter)) = hooks {
                            unsafe { enter() };
                        }
                    }
                    self.complete_bsd_errno(frame, Errno::Eintr)
                } else {
                    self.complete_bsd_ok(frame, 0)
                }
            }
            Syscall::Sigwait => match semwait::sigwait_sim(self, frame) {
                Ok(()) => self.complete_bsd_ok(frame, 0),
                Err(err) => self.complete_bsd_err(frame, err),
            },
            Syscall::SigwaitNocancel => unreachable!("normalized"),
            Syscall::Msync
            | Syscall::Mlock
            | Syscall::Munlock
            | Syscall::Minherit
            | Syscall::Sync
            | Syscall::Initgroups
            | Syscall::ProcessPolicy
            | Syscall::MemorystatusControl
            | Syscall::Telemetry
            | Syscall::ProcUuidPolicy
            | Syscall::SystemOverride
            | Syscall::ObjcBpAssistCfgNp
            | Syscall::ThreadSelfusage
            | Syscall::Ledger
            | Syscall::PidHibernate
            | Syscall::PidShutdownSockets
            | Syscall::ProcRlimitControl
            | Syscall::Usrctl
            | Syscall::VfsPurge
            | Syscall::SfiCtl
            | Syscall::SfiPidctl
            | Syscall::CoalitionLedger
            | Syscall::CoalitionPolicySet
            | Syscall::CoalitionPolicyGet
            | Syscall::LogData
            | Syscall::RecordSystemEvent
            | Syscall::DebugSyscallReject
            | Syscall::DebugSyscallRejectConfig
            | Syscall::OslogCoprocReg
            | Syscall::OslogCoproc
            | Syscall::Setprivexec
            | Syscall::Fchflagsat
            | Syscall::VmPressureMonitor
            | Syscall::Mlockall
            | Syscall::Munlockall
            | Syscall::BsdthreadTerminate
            | Syscall::ProcTraceLog
            | Syscall::TrackerAction => self.complete_bsd_ok(frame, 0),
            Syscall::Swapon
            | Syscall::Settimeofday
            | Syscall::Nfssvc
            | Syscall::Getfh
            | Syscall::Funmount
            | Syscall::Quotactl
            | Syscall::Sigreturn
            | Syscall::PanicWithData
            | Syscall::Undelete
            | Syscall::Getdirentriesattr
            | Syscall::Searchfs
            | Syscall::Delete
            | Syscall::Fhopen
            | Syscall::Fsctlat
            | Syscall::Audit
            | Syscall::Getauid
            | Syscall::Setauid
            | Syscall::Auditctl
            | Syscall::MacExecve
            | Syscall::MacGetFile
            | Syscall::MacSetFile
            | Syscall::MacGetLink
            | Syscall::MacSetLink
            | Syscall::MacGetProc
            | Syscall::MacSetProc
            | Syscall::MacGetFd
            | Syscall::MacSetFd
            | Syscall::MacGetPid
            | Syscall::MacMount
            | Syscall::MacGetMount
            | Syscall::MacGetfsstat
            | Syscall::Peeloff
            | Syscall::OpenbyidNp
            | Syscall::MremapEncrypted
            | Syscall::NexusOpen
            | Syscall::NexusRegister
            | Syscall::NexusDeregister
            | Syscall::NexusCreate
            | Syscall::NexusDestroy
            | Syscall::NexusGetOpt
            | Syscall::NexusSetOpt
            | Syscall::ChannelOpen
            | Syscall::ChannelGetInfo
            | Syscall::ChannelSync
            | Syscall::ChannelGetOpt
            | Syscall::ChannelSetOpt
            | Syscall::FsSnapshot
            | Syscall::RegisterUexcHandler
            | Syscall::SharedRegionMapAndSlide2Np
            | Syscall::PivotRoot
            | Syscall::Graftdmg
            | Syscall::Ungraftdmg => self.complete_bsd_errno(frame, Errno::Enosys),
            Syscall::Socketpair => self.dispatch_socketpair(frame),
            Syscall::Truncate => self.complete_unsupported(frame, syscall.raw()),

            // Aliases collapsed by `Syscall::normalize` above.
            Syscall::WriteNocancel
            | Syscall::OpenNocancel
            | Syscall::CloseNocancel
            | Syscall::RecvfromNocancel
            | Syscall::AcceptNocancel
            | Syscall::FcntlNocancel
            | Syscall::SelectNocancel
            | Syscall::Fdatasync
            | Syscall::FsyncNocancel
            | Syscall::ConnectNocancel
            | Syscall::ReadvNocancel
            | Syscall::WritevNocancel
            | Syscall::SendtoNocancel
            | Syscall::PwriteNocancel
            | Syscall::PollNocancel
            | Syscall::OpenatNocancel
            | Syscall::Sigsuspend
            | Syscall::RecvmsgNocancel
            | Syscall::SendmsgNocancel
            | Syscall::Wait4Nocancel
            | Syscall::PselectNocancel
            | Syscall::MsyncNocancel
            | Syscall::WaitidNocancel
            | Syscall::MsgsndNocancel
            | Syscall::MsgrcvNocancel
            | Syscall::AioSuspendNocancel
            | Syscall::PreadvNocancel
            | Syscall::PwritevNocancel => unreachable!("normalized in Syscall::normalize"),
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.exec_handoff.load(Ordering::Acquire) {
            self.mach_hub.detach_process_for_exec(self.pid);
        } else {
            self.mach_hub.unregister_process(self.pid);
            cleanup_process_iopol(self.pid);
            files::cleanup_process(self.pid);
            self.posix_extras.apply_sysv_sem_undo_for_pid(self.pid);
        }
        network::on_process_exit(self);
        if let Some(close) = self.close {
            self.files.drain(|fd| unsafe {
                #[cfg(unix)]
                sim_socket::on_close_host_fd(fd);
                close(self.host_context, fd);
            });
        }
    }
}

#[no_mangle]
pub extern "C" fn hm_process_create(pid: u32, parent_pid: u32, thread_id: u64) -> *mut Process {
    let raw = Box::into_raw(Box::new(Process::new(pid, parent_pid, thread_id)));
    unsafe {
        (*raw).mach_hub.register_process(raw);
    }
    raw
}

pub type OnDemandDaemonSpawnFn = unsafe extern "C" fn(*const c_char) -> bool;
pub type OnDemandExecSpawnFn = unsafe extern "C" fn(*const c_char) -> u64;

/// Register a native C++ callback invoked when a virtual process looks up an
/// on-demand Apple daemon service via `bootstrap_look_up` (e.g. `druid`,
/// `chronod`, `pkd`, `lsd`).
#[no_mangle]
pub extern "C" fn hm_mach_hub_set_spawner(spawner: Option<OnDemandDaemonSpawnFn>) {
    let hub = crate::mach_hub::MachHub::global();
    match spawner {
        Some(func) => {
            hub.set_on_demand_spawner(Some(std::sync::Arc::new(move |name: &str| {
                let Ok(cstr) = std::ffi::CString::new(name) else {
                    return false;
                };
                unsafe { func(cstr.as_ptr()) }
            })));
        }
        None => hub.set_on_demand_spawner(None),
    }
}

/// Register a native C++ callback invoked by Darwin `posix_spawn` to start a
/// registered virtual daemon or `.appex` extension inside this host PID.
#[no_mangle]
pub extern "C" fn hm_mach_hub_set_exec_spawner(spawner: Option<OnDemandExecSpawnFn>) {
    let hub = crate::mach_hub::MachHub::global();
    match spawner {
        Some(func) => {
            hub.set_exec_spawner(Some(std::sync::Arc::new(move |path: &str| {
                let Ok(cstr) = std::ffi::CString::new(path) else {
                    return 0;
                };
                unsafe { func(cstr.as_ptr()) }
            })));
        }
        None => hub.set_exec_spawner(None),
    }
}

/// # Safety
/// `name` must be null or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn hm_mach_hub_abort_service_activation(name: *const std::ffi::c_char) {
    if name.is_null() {
        return;
    }
    if let Ok(service) = std::ffi::CStr::from_ptr(name).to_str() {
        crate::mach_hub::MachHub::global().abort_service_activation(service);
    }
}

/// # Safety
/// `process` must be a valid pointer returned by `hm_process_create`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_main_stack(
    process: *mut Process,
    stack_top: u64,
    stack_size: u64,
) {
    if let Some(process) = process.as_mut() {
        if stack_top != 0 {
            process.stack_top = stack_top;
        }
        if stack_size != 0 {
            process.stack_size = stack_size;
        }
    }
}

/// # Safety
/// `path` must remain valid for the lifetime of `process`; callers configure
/// this before guest execution.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_executable(
    process: *mut Process,
    path: *const c_char,
    length: usize,
) {
    if let Some(process) = process.as_mut() {
        process.executable = path;
        process.executable_len = length;
        if !path.is_null() && length > 0 {
            let _ = std::slice::from_raw_parts(path as *const u8, length);
        }
    }
}

/// # Safety
/// `process` is a live process context for the current guest thread.
#[no_mangle]
pub unsafe extern "C" fn hm_process_tsd_base(process: *const Process) -> u64 {
    process.as_ref().map_or(0, threads::tsd)
}

/// # Safety
/// `process` is null or the live context of the current guest thread. Called
/// before resuming guest execution after a synchronous signal/trap.
#[no_mangle]
pub unsafe extern "C" fn hm_process_resume_pc(process: *const Process, pc: u64) -> u64 {
    process.as_ref().map_or(pc, |p| p.restartable.resume_pc(pc))
}

/// # Safety
/// Configure only before guest execution. Callback/context remain valid for
/// this process and use only signal-safe host operations on the trap path.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_protect(
    process: *mut Process,
    callback: Option<VmProtect>,
    context: *const c_void,
) {
    if let Some(process) = process.as_mut() {
        process.vm_protect = callback;
        process.host_context = context;
    }
}

/// # Safety
/// Configure before guest execution with the same live context as VM protection.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_getentropy(
    process: *mut Process,
    callback: Option<GetEntropy>,
) {
    if let Some(process) = process.as_mut() {
        process.get_entropy = callback;
    }
}

/// Host address of the shared cache reservation, shared by every VPM process.
pub(crate) static SHARED_CACHE_BASE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// # Safety
/// Configure before guest execution with a live cache reservation and a
/// callback that checks every write against guest memory and current protections.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_memory(
    process: *mut Process,
    read: Option<CopyIn>,
    callback: Option<CopyOut>,
    cache_base: u64,
) {
    if let Some(process) = process.as_mut() {
        process.copy_out = callback;
        process.copy_in = read;
        process.shared_region_base = cache_base;
        if cache_base != 0 {
            SHARED_CACHE_BASE.store(cache_base, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// # Safety
/// Configure before guest execution. Console callback copies bounded bytes
/// into diagnostics storage and does not retain the input pointer.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_console(process: *mut Process, callback: Option<Console>) {
    if let Some(process) = process.as_mut() {
        process.console = callback;
    }
}

/// # Safety
/// Configure before guest execution. The values describe the default host
/// display in physical pixels and must be finite and positive.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_display(
    process: *mut Process,
    width: u32,
    height: u32,
    scale: f32,
    native_scale: f32,
) {
    if let Some(process) = process.as_mut() {
        if width != 0
            && height != 0
            && scale.is_finite()
            && scale > 0.0
            && native_scale.is_finite()
            && native_scale > 0.0
        {
            process.display_width = width;
            process.display_height = height;
            process.display_scale = scale;
            process.display_native_scale = native_scale;
        }
    }
}

/// # Safety
/// Configure before guest execution. A zero refresh rate indicates that
/// the host display service could not supply the rate.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_display_refresh_rate(process: *mut Process, hz: u32) {
    if let Some(process) = process.as_mut() {
        process.display_refresh_hz = hz;
    }
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_touch_pending(process: *mut Process, pending: bool) {
    if let Some(process) = process.as_ref() {
        process.touch_pending.store(pending, Ordering::Release);
        if pending {
            if let Ok(mut epoch) = process.xpc.epoch.lock() {
                *epoch = epoch.wrapping_add(1);
            }
            process.xpc.ready.notify_all();
        }
    }
}

/// Successful kernel timer receives, not a host frame clock or guest callback count.
#[no_mangle]
/// Record a receive that found no due timer, with the two values that decide it.
pub(crate) fn note_timer_probe(now: u64, deadline: Option<u64>) {
    TIMER_PROBE_NOW.store(now, Ordering::Release);
    TIMER_PROBE_DEADLINE.store(deadline.unwrap_or(0), Ordering::Release);
    TIMER_PROBE_VALID.store(1, Ordering::Release);
}

/// Guest-requested cancels and delivery-driven cancels, for the timer probe.
///
/// # Safety
/// `process` must be null or live; `out` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_cancels(process: *const Process, out: *mut u64,
    capacity: usize) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if out.is_null() || capacity < 2 {
        return false;
    }
    out.add(0).write(process.timer_cancels_by_guest.load(Ordering::Acquire));
    out.add(1).write(process.timer_cancels_after_delivery.load(Ordering::Acquire));
    true
}

/// Connect attempts, successes and the last errno, for the network question.
///
/// # Safety
/// `process` must be null or live; `out` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_net_stats(process: *const Process, out: *mut u64,
    capacity: usize) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if out.is_null() || capacity < 3 {
        return false;
    }
    out.add(0).write(process.net_connects.load(Ordering::Acquire));
    out.add(1).write(process.net_connect_ok.load(Ordering::Acquire));
    out.add(2).write(process.net_connect_last_error.load(Ordering::Acquire));
    true
}

/// Which stage the last connect reached, for the socket-versus-address question.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_net_stage(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.net_connect_stage.load(Ordering::Acquire))
}

pub(crate) static TIMER_PROBE_NOW: AtomicU64 = AtomicU64::new(0);
pub(crate) static TIMER_PROBE_DEADLINE: AtomicU64 = AtomicU64::new(0);
pub(crate) static TIMER_PROBE_VALID: AtomicU64 = AtomicU64::new(0);

/// Values from the last receive that found no due timer: host now, guest deadline.
///
/// # Safety
/// `out` must be null or writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_probe(out: *mut u64, capacity: usize) -> bool {
    if out.is_null() || capacity < 3 || TIMER_PROBE_VALID.load(Ordering::Acquire) == 0 {
        return false;
    }
    out.add(0).write(TIMER_PROBE_NOW.load(Ordering::Acquire));
    out.add(1).write(TIMER_PROBE_DEADLINE.load(Ordering::Acquire));
    out.add(2).write(1);
    true
}

/// How many times the guest asked the runtime to arm a timer.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_arm_count(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.timer_arms.load(Ordering::Acquire))
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_timer_delivery_count(process: *const Process) -> u64 {
    process.as_ref().map_or(0, |p| p.timer_deliveries.load(Ordering::Acquire))
}

/// Rewrite the guest app's Info.plist so UIKit and SwiftUI select the
/// pre-iOS 26 design (no Liquid Glass) per the host Settings switch.
/// The bundle reads the file once at launch, so the value must be in
/// place before dyld starts the executable. Idempotent; writes only when
/// the key would change. Returns zero on success or no-op.
///
/// # Safety
/// `executable` must be null or a valid NUL-terminated UTF-8 C string.
#[no_mangle]
pub unsafe extern "C" fn hm_guest_patch_design_compatibility(
    executable: *const std::ffi::c_char,
    glass_enabled: bool,
) -> i32 {
    if executable.is_null() {
        return 1;
    }
    let Ok(executable) = std::ffi::CStr::from_ptr(executable).to_str() else {
        return 1;
    };
    let Some(path) = std::path::Path::new(executable)
        .parent()
        .map(|parent| parent.join("Info.plist"))
    else {
        return 1;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return 1;
    };
    let Ok(mut value) = plist::from_bytes::<plist::Value>(&bytes) else {
        return 1;
    };
    let Some(dict) = value.as_dictionary_mut() else {
        return 1;
    };
    let changed = if glass_enabled {
        dict.remove("UIDesignRequiresCompatibility").is_some()
    } else if matches!(
        dict.get("UIDesignRequiresCompatibility"),
        Some(plist::Value::Boolean(true))
    ) {
        false
    } else {
        dict.insert(
            "UIDesignRequiresCompatibility".to_string(),
            plist::Value::Boolean(true),
        );
        true
    };
    if !changed {
        return 0;
    }
    if plist::to_file_binary(&path, &value).is_ok() { 0 } else { 2 }
}


/// Bind exactly one guest-owned receive port for native main-RunLoop events.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_register_scene_port(process: *const Process, port: u32) -> bool {
    process.as_ref().is_some_and(|p| xpc::register_scene_port(p, port))
}

/// Coalesce a wake without entering Apple code on the host UI thread.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_post_scene_event(process: *const Process) -> bool {
    process.as_ref().is_some_and(xpc::post_scene_event)
}

/// Read the posted and consumed generations for the guest scene port.
///
/// # Safety
/// `process` must be null or live; `output` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_scene_event_generations(
    process: *const Process,
    output: *mut u64,
    capacity: usize,
) -> bool {
    let Some(process) = process.as_ref() else { return false };
    if output.is_null() || capacity < 2 {
        return false;
    }
    output.copy_from_nonoverlapping(xpc::scene_event_generations(process).as_ptr(), 2);
    true
}

/// Return the task's bootstrap port name. libxpc caches it in its per-task
/// object; CARenderServerGetServerPort requires a live (non-null, non-dead)
/// value in that slot before it will look up "com.apple.CARenderServer".
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_bootstrap_port(process: *mut Process) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    ipc::bootstrap_service(process).unwrap_or(0)
}

/// Bit 0 = the name has a send right, bit 1 = a receive right in this
/// process's port table. Diagnostic for the libxpc lookup-connection study.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_port_rights(process: *mut Process, name: u32) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    u32::from(process.ports.has_send(name)) | (u32::from(process.ports.has_receive(name)) << 1)
}

/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_core_animation_port(process: *mut Process) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    let Some(service) = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server")
    else {
        return 0;
    };
    service.bootstrap_port(process).unwrap_or(0)
}

/// # Safety
/// `process` must be null or live; `output` must be writable for `capacity` `u64` entries.
#[no_mangle]
pub unsafe extern "C" fn hm_process_core_animation_diagnostics(
    process: *const Process,
    output: *mut u64,
    capacity: usize,
) -> usize {
    let Some(process) = process.as_ref() else { return 0 };
    if output.is_null() || capacity < 4 {
        return 0;
    }
    let mut counts = [0u64; 3];
    if let Some(service) = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server")
    {
        counts = service.mach_diagnostics(0x9d28);
    }
    output.copy_from_nonoverlapping(counts.as_ptr(), counts.len());
    *output.add(3) = process.core_animation_reply_deliveries.load(Ordering::Acquire);
    4
}

/// Bitmap of task special-port indices the guest has requested via
/// task_get_special_port (bit N set = index N requested). Used to identify the
/// CoreAnimation render-server special-port index for future render-server work.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_task_special_port_requests(process: *const Process) -> u64 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    process.task_special_port_requests.load(Ordering::Acquire)
}

/// Return the current guest display scale used to convert surface pixels to
/// UIKit points. A missing or invalid process configuration falls back to 1.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_display_scale(process: *const Process) -> f32 {
    process
        .as_ref()
        .map(|process| process.display_scale)
        .filter(|scale| scale.is_finite() && *scale > 0.0)
        .unwrap_or(1.0)
}

/// # Safety
/// Configure before guest execution. Clock callback is live and signal safe.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_clock(process: *mut Process, callback: Option<Clock>) {
    if let Some(process) = process.as_mut() {
        process.clock = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback validates an initial ARM64
/// PC/SP/PAC representation without starting or joining a host thread.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_dynamic_thread_validator(
    process: *mut Process,
    callback: Option<ValidateDynamicThread>,
) {
    if let Some(process) = process.as_mut() {
        process.validate_dynamic_thread = callback;
    }
}

/// # Safety
/// Configure before guest execution. Callback validates guest pointers and
/// owns every mapping it creates until this guest attempt is discarded.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_map(process: *mut Process, callback: Option<VmMap>) {
    if let Some(process) = process.as_mut() {
        process.vm_map = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback maps only a guest-owned host
/// descriptor and returns a Darwin errno without retaining path data.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_map_file(process: *mut Process, callback: Option<MapFile>) {
    if let Some(process) = process.as_mut() {
        process.map_file = callback;
    }
}

/// Register remapping of explicitly registered signed AOT trampoline pages.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_remap(process: *mut Process, callback: Option<VmRemap>) {
    if let Some(process) = process.as_mut() {
        process.vm_remap = callback;
    }
}

/// Register the native verifier for already signed, immutable AOT dylibs.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_aot_map_file(
    process: *mut Process,
    callback: Option<AotMapFile>,
) {
    if let Some(process) = process.as_mut() {
        process.aot_map_file = callback;
    }
}

/// Register descriptor-based code-signature/library-validation checks.
/// # Safety
/// The callback must remain valid until the process is destroyed.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_fcntl(process: *mut Process, callback: Option<Fcntl>) {
    if let Some(process) = process.as_mut() {
        process.fcntl = callback;
    }
}

/// # Safety
/// Configure before guest execution. Callback frees only guest-owned mappings.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_deallocate(
    process: *mut Process,
    callback: Option<VmDeallocate>,
) {
    if let Some(process) = process.as_mut() {
        process.vm_deallocate = callback;
    }
}

/// Register content-preserving VM reallocation for the same live cache context.
/// # Safety
/// Configure before guest execution. The callback must leave the old mapping
/// intact unless a replacement has been mapped and populated successfully.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_vm_reallocate(
    process: *mut Process,
    callback: Option<VmReallocate>,
) {
    if let Some(process) = process.as_mut() {
        process.vm_reallocate = callback;
    }
}

/// # Safety
/// Configure before guest execution. Both callbacks remain live until process
/// destruction, which closes every remaining guest-owned host descriptor.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_files(
    process: *mut Process,
    open: Option<Open>,
    close: Option<Close>,
    duplicate: Option<Duplicate>,
) {
    if let Some(process) = process.as_mut() {
        process.open = open;
        process.close = close;
        process.duplicate = duplicate;
    }
}

/// # Safety
/// Configure before guest execution. Callbacks operate only on registered
/// host descriptors; read writes at most the supplied buffer size.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_io(
    process: *mut Process,
    read: Option<FileRead>,
    seek: Option<FileSeek>,
) {
    if let Some(process) = process.as_mut() {
        process.file_read = read;
        process.file_seek = seek;
    }
}

/// # Safety
/// Configure before guest execution. The callback writes into guest memory
/// at the supplied address and must reject addresses it cannot write.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_read_into(
    process: *mut Process,
    read: Option<FileReadInto>,
) {
    if let Some(process) = process.as_mut() {
        process.file_read_into = read;
    }
}

/// # Safety
/// Configure before guest execution. Callbacks and their host context
/// must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_mutation(
    process: *mut Process,
    write: Option<FileWrite>,
    mutate: Option<FileMutate>,
    sync: Option<FileSync>,
) {
    if let Some(process) = process.as_mut() {
        process.file_write = write;
        process.file_mutate = mutate;
        process.file_sync = sync;
    }
}

/// # Safety
/// Configure before guest execution. Callback must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_readlink(
    process: *mut Process,
    readlink: Option<FileReadlink>,
) {
    if let Some(process) = process.as_mut() {
        process.file_readlink = readlink;
    }
}

/// # Safety
/// Configure before guest execution. Callback must remain valid for the life of the process.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_truncate(
    process: *mut Process,
    truncate: Option<FileTruncate>,
) {
    if let Some(process) = process.as_mut() {
        process.file_truncate = truncate;
    }
}

/// Register the host POSIX socket adapter. All callbacks use only host
/// descriptors owned by the guest table and return positive Darwin errno.
/// # Safety
/// Configure before guest execution. Callbacks and their shared host context
/// remain valid until process destruction; data pointers are valid only for
/// the duration of each call and must not be retained.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_network(
    process: *mut Process,
    socket: Option<NetSocketCreate>,
    connect: Option<NetConnect>,
    send: Option<NetSend>,
    receive: Option<NetReceive>,
    shutdown: Option<NetShutdown>,
    fcntl: Option<NetFcntl>,
) {
    if let Some(process) = process.as_mut() {
        process.net_socket = socket;
        process.net_connect = connect;
        process.net_send = send;
        process.net_receive = receive;
        process.net_shutdown = shutdown;
        process.net_fcntl = fcntl;
    }
}

/// Register nonblocking completion and readiness callbacks.
/// # Safety
/// Configure before guest execution with the same live host context as the
/// base network adapter. Poll records are borrowed only for each call.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_network_readiness(
    process: *mut Process,
    socket_error: Option<NetSocketError>,
    poll: Option<NetPoll>,
) {
    if let Some(process) = process.as_mut() {
        process.net_socket_error = socket_error;
        process.net_poll = poll;
    }
}

/// # Safety
/// Configure before guest execution; callback emits bounded Darwin direntries
/// from a registered host directory descriptor without allocating.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_directory_reader(
    process: *mut Process,
    read: Option<ReadDirectory>,
) {
    if let Some(process) = process.as_mut() {
        process.read_directory = read;
    }
}

/// # Safety
/// Configure before guest execution; callback performs extended attribute
/// queries and updates against resolved simulator paths or open host fds.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_xattr(process: *mut Process, callback: Option<Xattr>) {
    if let Some(process) = process.as_mut() {
        process.xattr = callback;
    }
}

/// # Safety
/// Configure before guest execution. The metadata callback resolves only
/// virtual guest paths and the host descriptors retained in `files`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_file_stat(
    process: *mut Process,
    callback: Option<FileStat>,
) {
    if let Some(process) = process.as_mut() {
        process.file_stat = callback;
    }
}

/// # Safety
/// Configure before guest execution. The callback copies only the signed
/// executable's prevalidated entitlement blobs into guest-owned memory.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_code_signature(
    process: *mut Process,
    callback: Option<CodeSignatureBlob>,
) {
    if let Some(process) = process.as_mut() {
        process.code_signature_blob = callback;
    }
}

/// # Safety
/// Configure before guest execution; callback returns only registered guest paths.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_resolve_file_id(
    process: *mut Process,
    callback: Option<ResolveFileId>,
) {
    if let Some(process) = process.as_mut() {
        process.resolve_file_id = callback;
    }
}

/// # Safety
/// `process` is null or an owned pointer from hm_process_create, unused by other calls.
#[no_mangle]
pub unsafe extern "C" fn hm_process_destroy(process: *mut Process) {
    if !process.is_null() {
        drop(Box::from_raw(process));
    }
}

/// # Safety
/// `process` is live for the call and `frame` points to an exclusively writable TrapFrame.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_dispatch(process: *const Process, frame: *mut TrapFrame) -> i32 {
    let (Some(process), Some(frame)) = (process.as_ref(), frame.as_mut()) else {
        return -1;
    };
    if process.dispatch(frame) {
        0
    } else {
        1
    }
}

/// # Safety
/// Configure on an owned process before guest threads start. The callbacks
/// release/reacquire the native execution gate around a real blocked wait.
#[no_mangle]
pub unsafe extern "C" fn hm_process_set_wait_hooks(
    process: *mut Process,
    leave: Option<unsafe extern "C" fn()>,
    enter: Option<unsafe extern "C" fn()>,
) {
    if let Some(process) = process.as_mut() {
        process.wait_leave = leave;
        process.wait_enter = enter;
    }
}

/// # Safety
/// The process is live. Cancellation is for shutdown, never a successful wake.
#[no_mangle]
pub unsafe extern "C" fn hm_process_stop_threads(process: *const Process) {
    if let Some(process) = process.as_ref() {
        process.stopping.store(true, Ordering::Release);
        process.xpc.notify();
        process.semaphores.notify_all();
        process.ordinary_kqueue.notify();
        process.thread_objects.notify_dynamic();
        process.workqueue.wake_all_workers();
    }
}

/// # Safety
/// Retrieves registered bsdthread entry points.
#[no_mangle]
pub unsafe extern "C" fn hm_process_get_bsdthread_registration(
    process: *const Process,
    thread_start: *mut u64,
    wq_thread: *mut u64,
    tsd_offset: *mut u64,
    dispatchqueue_offset: *mut u64,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    let ts = process.thread_start.load(Ordering::Acquire);
    let wq = process.wq_thread.load(Ordering::Acquire);
    if ts == 0 || wq == 0 {
        return false;
    }
    if !thread_start.is_null() {
        *thread_start = ts;
    }
    if !wq_thread.is_null() {
        *wq_thread = wq;
    }
    if !tsd_offset.is_null() {
        *tsd_offset = process.tsd_offset.load(Ordering::Acquire);
    }
    if !dispatchqueue_offset.is_null() {
        *dispatchqueue_offset = process.dispatchqueue_offset.load(Ordering::Acquire);
    }
    true
}

/// # Safety
/// `process` is live and `out` points to two writable u32 values.
#[no_mangle]
pub unsafe extern "C" fn hm_process_pthread_layout(process: *const Process, out: *mut u32) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    if out.is_null() || process.wq_thread.load(Ordering::Acquire) == 0 {
        return false;
    }
    *out = process.pthread_size.load(Ordering::Relaxed);
    *out.add(1) = process.mach_thread_self_offset.load(Ordering::Relaxed);
    true
}

/// Read-only diagnostics for an IOKit/Mach port in an active process.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_port(process: *const Process, port: u32) -> u64 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    u64::from(process.ports.has_send(port))
        | (u64::from(process.ports.has_receive(port)) << 1)
        | (u64::from(process.io_main_port.load(Ordering::Acquire)) << 32)
}

/// Read-only armed deadline of a timer in the specified port set.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_timer_deadline(
    process: *const Process,
    set: u32,
    timer: u32,
) -> u64 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    if process.ports.port_set_contains(set, timer) {
        process.ports.timer_deadline(timer).unwrap_or(0)
    } else {
        0
    }
}

/// Return whether this process has been requested to stop (`exit` / `POSIX_SPAWN_SETEXEC`).
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_process_is_stopping(process: *const Process) -> bool {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return false;
    };
    process.stopping.load(Ordering::Acquire)
}

/// Read-only count of IOServiceOpen requests reaching the IOKit dispatcher.
///
/// # Safety
/// `process` must be null or point to a live `Process`.
#[no_mangle]
pub unsafe extern "C" fn hm_darwin_debug_iokit_open(process: *const Process) -> u32 {
    let Some(process) = (unsafe { process.as_ref() }) else {
        return 0;
    };
    process.iokit_open_count.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn write_task_query(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if address != 32 || size != 4 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
        0
    }

    #[test]
    fn dyld_notifier_query_returns_an_empty_list() {
        unsafe extern "C" fn read(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            if address != 32 || size != 4 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(context.cast::<u8>().add(32), out, size);
            0
        }
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 32 || size != 4 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
            0
        }
        let mut memory = [0u8; 40];
        memory[32..36].copy_from_slice(&1000u32.to_le_bytes());
        let mut process = Process::new(1, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let mut frame = TrapFrame {
            number: -13,
            arguments: [16, 32, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 0);
        assert!(memory[16..32].iter().all(|&byte| byte == 0));

        memory[32..36].copy_from_slice(&0u32.to_le_bytes());
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [6, 0]);
        frame.arguments[0] = 0;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [4, 0]);
    }

    #[test]
    fn task_name_uses_the_current_guest_pid_and_returns_a_send_right() {
        let mut memory = [0u8; 40];
        let mut process = Process::new(1001, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write_task_query);
        let mut frame = TrapFrame {
            number: -44,
            arguments: [0x103, 1000, 32, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [5, 0]);
        assert_eq!(&memory[32..36], &[0; 4]);
        frame.arguments[1] = 1001;
        frame.arguments[2] = 36;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [10, 0]);
        frame.arguments[2] = 32;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(&memory[32..36], &0x103u32.to_le_bytes());
        assert_eq!(process.ports.modify_send_refs(0x103, -1), 0);
        assert_eq!(process.ports.modify_send_refs(0x103, -1), 17);
    }

    unsafe extern "C" fn test_fcntl(
        context: *const c_void,
        fd: i32,
        command: u32,
        argument: u64,
    ) -> u32 {
        let observed = &mut *(context as *mut [u64; 3]);
        *observed = [fd as u64, command as u64, argument];
        if argument == 0xbad {
            14
        } else {
            0
        }
    }

    #[test]
    fn unsupported_purge_control_returns_mach_error_without_writing_state() {
        let process = Process::new(91, 0, 2);
        let mut state = 0xaabbccddu32;
        for control in [0, 1, 2, 3, u32::MAX] {
            let mut frame = TrapFrame {
                number: -11,
                arguments: [0x103, 0x60000000, u64::from(control),
                    (&mut state as *mut u32) as u64, 0, 0, 0, 0],
                nzcv: CARRY,
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result, [KernReturn::NotSupported.as_u64(), 0]);
            assert_eq!(frame.nzcv & CARRY, 0);
            assert_eq!(state, 0xaabbccdd);
        }
        assert_eq!(process.unsupported.load(Ordering::Relaxed), 0);
        let mut next = TrapFrame { number: 20, ..Default::default() };
        assert!(process.dispatch(&mut next));
        assert_eq!(next.result[0], 91);
        let mut foreign = TrapFrame { number: -11,
            arguments: [0x203, 0, 1, 0, 0, 0, 0, 0], ..Default::default() };
        assert!(!process.dispatch(&mut foreign));
    }

    #[test]
    fn library_validation_uses_owned_host_descriptor_and_propagates_errno() {
        let mut process = Process::new(1, 0, 2);
        let mut observed = [0u64; 3];
        process.host_context = observed.as_mut_ptr().cast();
        process.fcntl = Some(test_fcntl);
        let fd = process.files.insert(91).unwrap();
        let mut frame = TrapFrame {
            number: 92,
            arguments: [fd as u64, 97, 0x1000, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(observed, [91, 97, 0x1000]);
        frame.arguments[2] = 0xbad;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [14, 0]);
        assert_ne!(frame.nzcv & CARRY, 0);
        frame.arguments[0] = 91;
        observed = [0; 3];
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [9, 0]);
        assert_eq!(observed, [0; 3]);
    }

    #[test]
    fn port_construction_copies_names_and_rolls_back_bad_output_memory() {
        unsafe extern "C" fn read(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            if address != 0 || size != 24 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(context.cast::<u8>(), out, size);
            0
        }
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 32 || size != 4 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
            0
        }
        let mut memory = [0u8; 64];
        memory[..4].copy_from_slice(&0x10u32.to_le_bytes());
        let mut process = Process::new(1, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let mut frame = TrapFrame {
            number: -24,
            arguments: [0x103, 0, 0, 999, 0, 0, 0, 0],
            nzcv: 0xf0000000,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 1);
        assert_eq!(frame.nzcv, 0xd0000000);
        frame.arguments[3] = 32;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let name = u32::from_le_bytes(memory[32..36].try_into().unwrap());
        assert_eq!(name >> 8, 4); // slot reused with a fresh generation
        assert!(process.ports.has_receive(name));
        assert_eq!(process.ports.modify_send_refs(name, -1), 0);
        memory[..4].copy_from_slice(&0x31u32.to_le_bytes());
        frame.arguments[2] = 0x71b75ace;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let guarded = u32::from_le_bytes(memory[32..36].try_into().unwrap());
        assert_eq!(process.ports.guard(guarded), Some(0x71b75ace));
        assert_eq!(process.ports.modify_send_refs(guarded, -1), 0);
        memory[..4].copy_from_slice(&0x28abu32.to_le_bytes());
        memory[8..16].copy_from_slice(&0xffff_fffeu64.to_le_bytes());
        frame.arguments[2] = 0x71b75ace;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let connection = u32::from_le_bytes(memory[32..36].try_into().unwrap());
        assert!(process.ports.has_receive(connection));
        assert_eq!(process.ports.guard(connection), Some(0x71b75ace));
        memory[..4].copy_from_slice(&0x283fu32.to_le_bytes());
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let sending = u32::from_le_bytes(memory[32..36].try_into().unwrap());
        assert_ne!(sending, connection);
        assert_eq!(process.ports.guard(sending), Some(0x71b75ace));
        assert_eq!(process.ports.modify_send_refs(sending, -1), 0);
        memory[..4].copy_from_slice(&1u32.to_le_bytes());
        assert!(!process.dispatch(&mut frame)); // a requested guard needs context
        assert_eq!(frame.result[0], 46);
    }

    #[test]
    fn port_notification_request_returns_the_previous_name() {
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 32 || size != 4 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(32), size);
            0
        }
        let mut memory = [0u8; 40];
        let mut process = Process::new(1, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        let target = process.ports.construct(0x10).unwrap();
        let notify = process.ports.construct(0x10).unwrap();
        let mut frame = TrapFrame {
            number: -77,
            arguments: [0x103, target as u64, 69, 0, notify as u64, 21, 32, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 0);
        assert!(process.dispatch(&mut frame));
        assert!(process.dispatch(&mut frame));
        assert_eq!(
            u32::from_le_bytes(memory[32..36].try_into().unwrap()),
            notify
        );
    }

    #[test]
    fn file_id_lookup_checks_identity_buffer_size_and_guest_memory() {
        unsafe extern "C" fn read(
            _: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            if address != 0x100 || size != 8 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(42u64.to_le_bytes().as_ptr(), out, size);
            0
        }
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 0x200 || size > 32 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, context as *mut u8, size);
            0
        }
        unsafe extern "C" fn resolve(
            _: *const c_void,
            device: u64,
            inode: u64,
            path: *mut u8,
            size: *mut usize,
        ) -> u32 {
            if device != 42 || inode != 7 {
                return 2;
            }
            let value = b"/cache\0";
            assert!(*size >= value.len());
            std::ptr::copy_nonoverlapping(value.as_ptr(), path, value.len());
            *size = value.len();
            0
        }
        let mut process = Process::new(1, 0, 2);
        let mut memory = [0xaau8; 32];
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.resolve_file_id = Some(resolve);
        let mut frame = TrapFrame {
            number: 427,
            arguments: [0x200, 6, 0x100, 7, 0, 0, 0, 0],
            nzcv: 0xf0000000,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 34);
        assert_eq!(memory, [0xaa; 32]);
        frame.arguments[1] = 32;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 7);
        assert_eq!(frame.nzcv, 0xd0000000);
        assert_eq!(&memory[..7], b"/cache\0");
        for (index, value, error) in [(3, 9, 2), (2, 0, 14), (0, 0, 14)] {
            let saved = frame.arguments[index];
            frame.arguments[index] = value;
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], error);
            assert_ne!(frame.nzcv & CARRY, 0);
            frame.arguments[index] = saved;
        }
    }

    #[test]
    fn fast_clock_preserves_64_bits_flags_and_w16_trap_encoding() {
        unsafe extern "C" fn clock(_: *const c_void, continuous: u32, out: *mut u64) -> u32 {
            *out = 0x1_23456789 + continuous as u64;
            0
        }
        let mut process = Process::new(1, 0, 2);
        process.clock = Some(clock);
        let mut frame = TrapFrame {
            number: 0xffff_fffd,
            nzcv: 0xf0000000,
            arguments: [0, 17, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0x1_23456789, 17]);
        assert_eq!(frame.nzcv, 0xf0000000);
        frame.number = -4;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0x1_2345678a);
        frame.number = 38;
        frame.nzcv = 0;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 45);
        assert_ne!(frame.nzcv & CARRY, 0);
        assert_eq!(process.unsupported.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn mach_timebase_matches_the_nanosecond_guest_clock() {
        unsafe extern "C" fn copy_out(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 8 || size != 8 {
                return 1;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(address as usize), size);
            0
        }
        let mut process = Process::new(1, 0, 2);
        let mut memory = [0u8; 16];
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(copy_out);
        let mut frame = TrapFrame {
            number: -89,
            arguments: [8, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        // Apple A15 24 MHz Mach timebase: numer=125, denom=3.
        assert_eq!(&memory[8..], &[125, 0, 0, 0, 3, 0, 0, 0]);
    }

    #[test]
    fn special_reply_port_is_rebound_with_receive_and_send_rights() {
        let process = Process::new(1, 0, 2);
        let mut first = TrapFrame {
            number: -50,
            ..Default::default()
        };
        assert!(process.dispatch(&mut first));
        let initial = first.result[0] as u32;
        assert_ne!(initial, 0);
        assert!(process.ports.has_receive(initial));
        assert!(process.ports.has_send(initial));
        let mut second = TrapFrame {
            number: -50,
            ..Default::default()
        };
        assert!(process.dispatch(&mut second));
        let replacement = second.result[0] as u32;
        assert_ne!(replacement, 0);
        assert_ne!(replacement, initial);
        assert!(process.ports.has_receive(initial));
        assert!(process.ports.has_send(initial));
        assert!(process.ports.has_receive(replacement));
        assert!(process.ports.has_send(replacement));
    }

    #[test]
    fn special_reply_port_rebind_does_not_clobber_recycled_guarded_port() {
        let process = Process::new(1, 0, 2);
        let mut first = TrapFrame {
            number: -50,
            ..Default::default()
        };
        assert!(process.dispatch(&mut first));
        let initial = first.result[0] as u32;
        assert_ne!(initial, 0);
        assert_eq!(process.ports.destroy_name(initial), 0);

        let mut recycled = 0u32;
        for _ in 0..63 {
            let candidate = process.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap();
            assert_eq!(process.ports.destroy_name(candidate), 0);
            recycled = process.ports.construct(MPO_INSERT_SEND_RIGHT).unwrap();
            if recycled == initial {
                break;
            }
            assert_eq!(process.ports.destroy_name(recycled), 0);
        }
        assert_eq!(recycled, initial);
        assert_eq!(process.ports.apply_guard(recycled, 0xdead_beef, false), 0);
        let port_set = process.ports.allocate_port_set().unwrap();

        let mut second = TrapFrame {
            number: -50,
            ..Default::default()
        };
        assert!(process.dispatch(&mut second));
        let replacement = second.result[0] as u32;
        assert_ne!(replacement, 0);
        assert_ne!(replacement, initial);
        assert!(process.ports.has_receive(initial));
        assert!(process.ports.has_send(initial));
        assert_eq!(process.ports.insert_member(initial, port_set), 0);
    }

    #[test]
    fn host_voucher_trap_returns_a_process_owned_port_and_validates_recipe() {
        unsafe extern "C" fn read(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            if address != 0 || size != 16 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(context.cast::<u8>().add(32), out, size);
            0
        }
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if address != 16 || size != 4 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(16), size);
            0
        }
        let mut memory = [0u8; 64];
        memory[32..48].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
        let mut process = Process::new(1, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let mut frame = TrapFrame {
            number: -70,
            arguments: [0x303, 0, 16, 16, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let voucher = u32::from_le_bytes(memory[16..20].try_into().unwrap());
        assert_ne!(voucher, 0);
        assert!(process.ports.has_receive(voucher));
        assert!(process.ports.has_send(voucher));
        frame.arguments[2] = 5121;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 4);
    }

    #[test]
    fn registration_reads_the_packed_abi_and_rejects_invalid_layouts() {
        unsafe extern "C" fn read(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            len: usize,
        ) -> u32 {
            if address != 0x1000 || len > 60 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(context as *const u8, out, len);
            0
        }
        let mut bytes = [0u8; 60];
        bytes[..8].copy_from_slice(&60u64.to_le_bytes());
        bytes[8..16].copy_from_slice(&160u64.to_le_bytes());
        bytes[24..28].copy_from_slice(&224u32.to_le_bytes());
        bytes[32..36].copy_from_slice(&24u32.to_le_bytes());
        let mut frame = TrapFrame {
            number: 366,
            arguments: [
                0xee001234,
                0xab005678,
                0x4000,
                0x1000,
                60,
                160,
                0x4f00000000,
                0,
            ],
            ..Default::default()
        };
        let mut process = Process::new(1, 0, 2);
        process.copy_in = Some(read);
        process.host_context = bytes.as_ptr().cast();
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0x4000001e);
        assert_eq!(process.tsd_offset.load(Ordering::Acquire), 224);
        assert_eq!(process.pthread_size.load(Ordering::Relaxed), 0x4000);
        assert_eq!(process.mach_thread_self_offset.load(Ordering::Relaxed), 24);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 22); // Duplicate registration.
        let mut invalid = Process::new(1, 0, 2);
        invalid.copy_in = Some(read);
        invalid.host_context = bytes.as_ptr().cast();
        bytes[24..28].copy_from_slice(&0x4000u32.to_le_bytes());
        assert!(invalid.dispatch(&mut frame));
        assert_eq!(frame.result[0], 22);
        assert_eq!(invalid.wq_thread.load(Ordering::Acquire), 0);
        bytes[24..28].copy_from_slice(&224u32.to_le_bytes());
        frame.arguments[3] = 0x2000;
        assert!(invalid.dispatch(&mut frame));
        assert_eq!(frame.result[0], 14);
    }

    #[test]
    fn workloop_feature_requires_a_native_scheduler() {
        unsafe extern "C" fn gate() {}
        let mut process = Process::new(1, 0, 2);
        let mut trap = TrapFrame {
            number: 366,
            arguments: [0x1000, 0x2000, 0x4000, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        process.wait_enter = Some(gate);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0] & 0x80, 0);
        let mut process = Process::new(1, 0, 2);
        process.wait_enter = Some(gate);
        process.wait_leave = Some(gate);
        assert!(process.dispatch(&mut trap));
        assert_eq!(trap.result[0], 0x4000009e);
    }

    #[test]
    fn attached_threads_have_independent_tsd_ids_and_reply_ports() {
        let process = Process::new(1, 0, 2);
        let address = &process as *const Process as usize;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (10..12)
            .map(|id| {
                let barrier = barrier.clone();
                std::thread::spawn(move || unsafe {
                    let process = &*(address as *const Process);
                    let port = threads::hm_process_attach_thread(process, id, id * 4096);
                    assert_ne!(port, 0);
                    barrier.wait();
                    assert_eq!(hm_process_tsd_base(process), id * 4096);
                    let mut trap = TrapFrame {
                        number: 372,
                        ..Default::default()
                    };
                    assert!(process.dispatch(&mut trap));
                    assert_eq!(trap.result[0], id);
                    trap.number = -27;
                    assert!(process.dispatch(&mut trap));
                    assert_eq!(trap.result[0], u64::from(port));
                    trap.number = -50;
                    assert!(process.dispatch(&mut trap));
                    let reply = trap.result[0];
                    barrier.wait();
                    assert!(process.ports.has_receive(reply as u32));
                    threads::hm_process_detach_thread(process);
                    assert_eq!(hm_process_tsd_base(process), 0);
                    (port, reply)
                })
            })
            .collect();
        barrier.wait();
        assert_eq!(unsafe { hm_process_tsd_base(&process) }, 0);
        barrier.wait();
        let first = workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .collect::<Vec<_>>();
        assert_ne!(first[0].0, first[1].0);
        assert_ne!(first[0].1, first[1].1);
    }

    #[test]
    fn platform_tsd_storage_is_isolated_and_preserves_flags() {
        let process = Process::new(100, 10, 101);
        let other = Process::new(200, 10, 201);
        let mut frame = TrapFrame {
            number: 0x80000000,
            arguments: [0x12345000, 9, 0, 2, 0, 0, 0, 0],
            nzcv: 0xf0000000,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0x12345000, 9]);
        assert_eq!(frame.nzcv, 0xf0000000);
        frame.arguments[3] = 3;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0x12345000);
        assert!(other.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
    }

    #[test]
    fn arm64_time_traps_return_absolute_and_continuous_clocks() {
        unsafe extern "C" fn clock(_: *const c_void, continuous: u32, out: *mut u64) -> u32 {
            *out = if continuous == 0 { 11 } else { 22 };
            0
        }
        let mut process = Process::new(1, 0, 2);
        process.clock = Some(clock);
        for (number, expected) in [(-3, 11), (-4, 22)] {
            let mut frame = TrapFrame {
                number,
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], expected);
        }
    }

    #[test]
    fn direct_vm_map_copies_the_host_result_to_guest_memory() {
        unsafe extern "C" fn map(
            _: *const c_void,
            address: *mut u64,
            size: u64,
            mask: u64,
            flags: u32,
            protection: u32,
        ) -> u32 {
            if size != 0x4000 || mask != 0x3fff || flags != 1 || protection != 3 {
                return 4;
            }
            if *address != 0x6000_0000 {
                return 1;
            }
            *address = 0x7000_0000;
            0
        }
        unsafe extern "C" fn copy_out(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            let memory = &mut *(context as *mut [u8; 32]);
            memory[address as usize..address as usize + size]
                .copy_from_slice(std::slice::from_raw_parts(data, size));
            0
        }
        unsafe extern "C" fn copy_in(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            let memory = &*(context as *const [u8; 32]);
            std::ptr::copy_nonoverlapping(memory.as_ptr().add(address as usize), out, size);
            0
        }

        let mut process = Process::new(1, 0, 2);
        let mut memory = [0u8; 32];
        memory[8..16].copy_from_slice(&0x6000_0000u64.to_le_bytes());
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(copy_in);
        process.copy_out = Some(copy_out);
        process.vm_map = Some(map);
        let mut frame = TrapFrame {
            number: -10,
            arguments: [0x103, 8, 0x4000, 1, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(
            u64::from_le_bytes(memory[8..16].try_into().unwrap()),
            0x7000_0000
        );
    }

    #[test]
    fn bootstrap_thread_id_and_reply_port_are_process_resources() {
        let process = Process::new(100, 10, 0x1_0000_0020);
        let mut frame = TrapFrame {
            number: 372,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0x1_0000_0020);
        frame.number = -26;
        assert!(process.dispatch(&mut frame));
        let first = frame.result[0];
        assert!(process.ports.has_receive(first as u32));
        assert!(process.dispatch(&mut frame));
        assert_ne!(first, frame.result[0]);
    }

    #[test]
    fn unix_success_clears_only_carry_and_preserves_arguments() {
        let process = Process::new(1729, 10, 1730);
        let mut frame = TrapFrame {
            number: 20,
            arguments: [0xfeed; 8],
            nzcv: 0xf000_0000,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [1729, 0]);
        assert_eq!(frame.nzcv, 0xd000_0000);
        assert_eq!(frame.arguments, [0xfeed; 8]);
        frame.number = 39;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 10);
    }

    #[test]
    fn unix_and_mach_failures_use_distinct_return_conventions() {
        let process = Process::new(1, 0, 2);
        let mut frame = TrapFrame {
            number: 0x7fff,
            ..Default::default()
        };
        assert!(!process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 78);
        assert_ne!(frame.nzcv & CARRY, 0);
        frame.number = -0x7fff;
        assert!(!process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 46);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(process.unsupported.load(Ordering::Relaxed), 2);
        assert_eq!(process.last_unsupported.load(Ordering::Relaxed), -0x7fff);
    }

    #[test]
    fn mach_port_deallocate_releases_only_a_published_send_right() {
        let process = Process::new(1, 0, 2);
        assert!(process.ports.acquire_send(0x303));
        let mut frame = TrapFrame {
            number: -18,
            arguments: [0x103, 0x303, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert!(!process.ports.has_send(0x303));
        assert!(process.ports.acquire_send(0x303));
        assert!(process.ports.has_send(0x303));
        assert_eq!(process.ports.deallocate(0x303), 0);
        frame.arguments[1] = 0x304;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 15);
    }

    #[test]
    fn bsdthread_max_parallelism_uses_host_capacity_and_validates_arguments() {
        let process = Process::new(1, 0, 2);
        let expected = std::thread::available_parallelism()
            .map(|count| count.get() as u64)
            .unwrap_or(1);
        let mut frame = TrapFrame {
            number: 478,
            arguments: [0x800, 4, 1, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [expected, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        frame.arguments = [0x800, 6, 1, 0, 0, 0, 0, 0];
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [expected, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        for arguments in [
            [0x800, 0, 1, 0, 0, 0, 0, 0],
            [0x800, 4, 4, 0, 0, 0, 0, 0],
            [0x800, 4, 1, 1, 0, 0, 0, 0],
            [0x800, 4, 2, 0, 0, 0, 0, 0],
        ] {
            frame.arguments = arguments;
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result, [22, 0]);
            assert_ne!(frame.nzcv & CARRY, 0);
        }
        frame.arguments = [0x800, 0, 2, 0, 0, 0, 0, 0];
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [expected, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        for op in [0x10u64, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400] {
            frame.arguments = [op, 0, 0, 0, 0, 0, 0, 0];
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result, [0, 0]);
            assert_eq!(frame.nzcv & CARRY, 0);
        }
    }

    #[test]
    fn thread_selfcounts_sigaltstack_and_getfsstat64_follow_darwin_abi() {
        let mut memory = vec![0xaau8; 4096];
        unsafe extern "C" fn write_vec(
            context: *const std::ffi::c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            let mem = &mut *(context as *mut Vec<u8>);
            let Some(end) = (address as usize).checked_add(size) else {
                return 14;
            };
            let Some(slice) = mem.get_mut(address as usize..end) else {
                return 14;
            };
            slice.copy_from_slice(std::slice::from_raw_parts(data, size));
            0
        }
        let mut process = Process::new(1, 0, 2);
        process.copy_out = Some(write_vec);
        process.host_context = (&mut memory as *mut Vec<u8>).cast();

        // thread_selfcounts(THSC_CPI=1, buf=64, nbytes=16) zero-fills buffer.
        let mut frame = TrapFrame {
            number: 186,
            arguments: [1, 64, 16, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(&memory[64..80], &[0u8; 16]);

        // sigaltstack(NULL, oss=128) reports SS_DISABLE (4) at offset 16..20.
        let mut frame = TrapFrame {
            number: 53,
            arguments: [0, 128, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(
            i32::from_le_bytes(memory[144..148].try_into().unwrap()),
            4
        );

        // getfsstat64(NULL, 0, MNT_NOWAIT) returns 1 mount.
        let mut frame = TrapFrame {
            number: 347,
            arguments: [0, 0, 2, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [1, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);

        // getfsstat64(buf=256, STATFS64_SIZE, MNT_NOWAIT) writes APFS root and returns 1.
        let mut frame = TrapFrame {
            number: 347,
            arguments: [256, STATFS64_SIZE as u64, 2, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [1, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(&memory[256 + 72..256 + 76], b"apfs");
    }

    #[test]
    fn sandbox_identity_and_workqueue_queries_are_consistent() {
        let mut process = Process::new(1, 0, 2);
        for (number, expected) in [
            (24, 2000),
            (25, 2000),
            (43, 20),
            (47, 20),
            (327, 0),
            (367, 0),
        ] {
            let mut frame = TrapFrame {
                number,
                nzcv: CARRY,
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], expected);
            assert_eq!(frame.nzcv & CARRY, 0);
        }

        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            if size != 4 || address != 16 && address != 32 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(address as usize), size);
            0
        }
        let mut memory = [0u8; 40];
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        let mut frame = TrapFrame {
            number: 286,
            arguments: [16, 32, 0, 0, 0, 0, 0, 0],
            nzcv: CARRY,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(u32::from_le_bytes(memory[16..20].try_into().unwrap()), 2000);
        assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 20);
    }

    #[test]
    fn pipe_fcntl_and_os_fault_with_payload_succeed() {
        extern "C" {
            fn close(fd: i32) -> i32;
        }
        unsafe extern "C" fn host_close(_: *const c_void, fd: i32) -> u32 {
            if close(fd) == 0 {
                0
            } else {
                9
            }
        }
        let mut process = Process::new(100, 1, 2);
        process.close = Some(host_close);
        let mut pipe_frame = TrapFrame {
            number: 42,
            ..Default::default()
        };
        assert!(process.dispatch(&mut pipe_frame));
        assert_eq!(pipe_frame.nzcv & CARRY, 0);
        let rfd = pipe_frame.result[0];
        let wfd = pipe_frame.result[1];
        assert!(rfd >= 3 && wfd >= 3 && rfd != wfd);

        // fcntl F_SETFD(FD_CLOEXEC) on pipe fd
        let mut setfd = TrapFrame {
            number: 92,
            arguments: [rfd, 2, 1, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut setfd));
        assert_eq!(setfd.nzcv & CARRY, 0);

        // Clean up both pipe fds via VFS close
        for fd in [rfd, wfd] {
            assert_eq!(
                unsafe { process.files.close(fd as u32, std::ptr::null(), host_close) },
                Some(0)
            );
        }

        // os_fault_with_payload (529) returns 0 non-fatally
        let mut fault_frame = TrapFrame {
            number: 529,
            ..Default::default()
        };
        assert!(process.dispatch(&mut fault_frame));
        assert_eq!(fault_frame.nzcv & CARRY, 0);
        assert_eq!(fault_frame.result[0], 0);
    }

    #[test]
    fn mach_identity_ports_are_stable_and_distinct_in_each_process() {
        let process = Process::new(1, 0, 2);
        for (number, port) in [(-28, 0x103), (-27, 0x203), (-29, 0x303)] {
            let mut frame = TrapFrame {
                number,
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], port);
        }
        assert_eq!(process.handled.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn work_interval_ctl_creates_queries_and_destroys_intervals() {
        unsafe extern "C" fn read(
            context: *const c_void,
            address: u64,
            out: *mut u8,
            size: usize,
        ) -> u32 {
            let offset = address as usize;
            if offset + size > 64 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(context.cast::<u8>().add(offset), out, size);
            0
        }
        unsafe extern "C" fn write(
            context: *const c_void,
            address: u64,
            data: *const u8,
            size: usize,
        ) -> u32 {
            let offset = address as usize;
            if offset + size > 64 {
                return 14;
            }
            std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(offset), size);
            0
        }

        let mut memory = [0u8; 64];
        let create_flags: u32 = 0x20001; // COREANIMATION | JOINABLE
        memory[28..32].copy_from_slice(&create_flags.to_le_bytes());

        let mut process = Process::new(1, 0, 2);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);

        // CREATE2 (op=4) at guest address 16
        let mut frame = TrapFrame {
            number: 499,
            arguments: [4, 0, 16, 16, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(frame.nzcv & CARRY, 0);
        let id = u64::from_le_bytes(memory[16..24].try_into().unwrap());
        let port = u32::from_le_bytes(memory[24..28].try_into().unwrap());
        let out_flags = u32::from_le_bytes(memory[28..32].try_into().unwrap());
        assert_ne!(id, 0);
        assert_ne!(port, 0);
        assert!(process.ports.has_send(port));
        assert_eq!(out_flags, create_flags);

        // GET_FLAGS_FROM_PORT (op=9) at guest address 32
        let mut frame = TrapFrame {
            number: 499,
            arguments: [9, u64::from(port), 32, 16, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(
            u32::from_le_bytes(memory[44..48].try_into().unwrap()),
            create_flags
        );

        // NOTIFY (op=3), JOIN (op=5), INSTANCE_UPDATE (op=8)
        for op in [3u64, 5, 8] {
            let mut frame = TrapFrame {
                number: 499,
                arguments: [op, id, 0, 0, 0, 0, 0, 0],
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert_eq!(frame.nzcv & CARRY, 0);
        }

        // Invalid length on CREATE2 returns EINVAL (22)
        let mut frame = TrapFrame {
            number: 499,
            arguments: [4, 0, 16, 8, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 22);
        assert_ne!(frame.nzcv & CARRY, 0);

        // DESTROY (op=2)
        let mut frame = TrapFrame {
            number: 499,
            arguments: [2, id, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(frame.nzcv & CARRY, 0);
        assert!(process.posix_extras.work_interval_lookup_by_id(id).is_none());
    }

    #[test]
    fn guarded_file_io_and_ofd_fcntl_succeed() {
        use std::ffi::c_void;
        unsafe extern "C" fn read(ctx: *const c_void, addr: u64, out: *mut u8, len: usize) -> u32 {
            let mem = &*(ctx as *const [u8; 128]);
            let Some(slice) = mem.get(addr as usize..addr as usize + len) else {
                return 14;
            };
            std::ptr::copy_nonoverlapping(slice.as_ptr(), out, len);
            0
        }
        unsafe extern "C" fn write(ctx: *const c_void, addr: u64, inp: *const u8, len: usize) -> u32 {
            let mem = &mut *(ctx as *mut [u8; 128]);
            let Some(slice) = mem.get_mut(addr as usize..addr as usize + len) else {
                return 14;
            };
            std::ptr::copy_nonoverlapping(inp, slice.as_mut_ptr(), len);
            0
        }
        unsafe extern "C" fn open(
            _ctx: *const c_void,
            _parent: i32,
            _path: *const u8,
            _len: usize,
            _flags: u32,
            _mode: u32,
            out: *mut i32,
        ) -> u32 {
            *out = 42;
            0
        }
        unsafe extern "C" fn close(_ctx: *const c_void, _fd: i32) -> u32 {
            0
        }
        unsafe extern "C" fn ftruncate(_ctx: *const c_void, _fd: i32, _len: u64) -> u32 {
            0
        }

        let mut mem = [0u8; 128];
        mem[0..10].copy_from_slice(b"/tmp/a.db\0");
        let mut process = Process::new(1, 0, 2);
        process.host_context = mem.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.open = Some(open);
        process.close = Some(close);
        process.file_truncate = Some(ftruncate);

        // guarded_open_np (441)
        let mut frame = TrapFrame {
            number: 441,
            arguments: [0, 0, 0x1f, 0x0900_0100, 0o600, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.nzcv & CARRY, 0);
        let fd = frame.result[0];
        assert!(fd >= 3);

        // fcntl F_OFD_SETLK (90) and F_OFD_GETLK (92)
        for cmd in [90u64, 91, 92, 93] {
            let mut f = TrapFrame {
                number: 92,
                arguments: [fd, cmd, 32, 0, 0, 0, 0, 0],
                ..Default::default()
            };
            assert!(process.dispatch(&mut f));
            assert_eq!(f.nzcv & CARRY, 0);
            assert_eq!(f.result[0], 0);
        }
        assert_eq!(i16::from_le_bytes(mem[52..54].try_into().unwrap()), 2);

        // guarded_ftruncate_np (352) & change_fdguard_np (444)
        let mut trunc = TrapFrame {
            number: 352,
            arguments: [fd, 0, 4096, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut trunc));
        assert_eq!(trunc.nzcv & CARRY, 0);

        let mut chg = TrapFrame {
            number: 444,
            arguments: [fd, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut chg));
        assert_eq!(chg.nzcv & CARRY, 0);

        // guarded_close_np (442)
        let mut cl = TrapFrame {
            number: 442,
            arguments: [fd, 0, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut cl));
        assert_eq!(cl.nzcv & CARRY, 0);
    }

    #[test]
    fn madvise_accepts_reusable_hints_and_rejects_madv_zero() {
        let process = Process::new(1000, 1, 1);
        for advice in [0u64, 4, 5, 7, 8, 9, 10] {
            let mut frame = TrapFrame {
                number: Syscall::Madvise as i64,
                arguments: [0x10000, 0x4000, advice, 0, 0, 0, 0, 0],
                ..Default::default()
            };
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.nzcv & CARRY, 0, "advice {advice} should succeed");
            assert_eq!(frame.result[0], 0);
        }
        let mut zero = TrapFrame {
            number: Syscall::Madvise as i64,
            arguments: [0x10000, 0x4000, 11, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut zero));
        assert_ne!(zero.nzcv & CARRY, 0);
        assert_eq!(zero.result[0], u64::from(Errno::Enotsup.code()));
    }

    #[test]
    fn copy_in_cstr_handles_page_boundaries_unmapped_tail_empty_and_too_long() {
        use std::cell::UnsafeCell;
        use std::ffi::c_void;

        struct TwoPageMem {
            page0: [u8; 4096],
            page1: [u8; 4096],
            page1_mapped: bool,
        }

        unsafe extern "C" fn read(ctx: *const c_void, addr: u64, out: *mut u8, len: usize) -> u32 {
            let mem = &*(*(ctx as *const UnsafeCell<TwoPageMem>)).get();
            for i in 0..len {
                let a = addr as usize + i;
                let byte = if a < 4096 {
                    mem.page0[a]
                } else if mem.page1_mapped && a < 8192 {
                    mem.page1[a - 4096]
                } else {
                    return 14;
                };
                *out.add(i) = byte;
            }
            0
        }

        let mem = UnsafeCell::new(TwoPageMem {
            page0: [0; 4096],
            page1: [0; 4096],
            page1_mapped: true,
        });
        unsafe {
            let m = &mut *mem.get();
            m.page0[100..112].copy_from_slice(b"/bin/launchd");
            m.page0[112] = 0;
            m.page0[4090..4096].copy_from_slice(b"/Syst/");
            m.page1[0..5].copy_from_slice(b"test\0");
            m.page0[200] = 0;
        }

        let mut process = Process::new(1, 0, 2);
        process.host_context = (&mem as *const UnsafeCell<TwoPageMem>).cast();
        process.copy_in = Some(read);

        let mut buf = [0u8; 32];
        assert_eq!(Process::copy_in_cstr(&process, 100, &mut buf), Ok(12));
        assert_eq!(&buf[..12], b"/bin/launchd");

        assert_eq!(Process::copy_in_cstr(&process, 4090, &mut buf), Ok(10));
        assert_eq!(&buf[..10], b"/Syst/test");

        assert_eq!(Process::copy_in_cstr(&process, 200, &mut buf), Ok(0));

        let mut small = [0u8; 4];
        assert_eq!(
            Process::copy_in_cstr(&process, 100, &mut small),
            Err(Errno::Enametoolong.code())
        );

        // Ending right before an unmapped page must not over-read page 1.
        unsafe {
            let m = &mut *mem.get();
            m.page1_mapped = false;
            m.page0[4088..4095].copy_from_slice(b"abc/def");
            m.page0[4095] = 0;
        }
        assert_eq!(Process::copy_in_cstr(&process, 4088, &mut buf), Ok(7));
        assert_eq!(&buf[..7], b"abc/def");

        // Crossing into unmapped page returns EFAULT.
        unsafe {
            (*mem.get()).page0[4095] = b'x';
        }
        assert_eq!(
            Process::copy_in_cstr(&process, 4088, &mut buf),
            Err(Errno::Efault.code())
        );
    }

    #[test]
    fn fcntl_f_rdadvise_and_access_extended_succeed() {
        use std::cell::UnsafeCell;
        use std::ffi::c_void;

        unsafe extern "C" fn stub_stat(
            _ctx: *const c_void,
            _fd: i32,
            path: *const u8,
            len: usize,
            _flags: u32,
            out: *mut u8,
            out_len: usize,
        ) -> u32 {
            assert!(out_len >= 144);
            let slice = std::slice::from_raw_parts(path, len);
            if slice == b"/var/ok" {
                let meta = std::slice::from_raw_parts_mut(out, out_len);
                meta.fill(0);
                meta[4..6].copy_from_slice(&0o755u16.to_le_bytes());
                0
            } else {
                Errno::Enoent.code()
            }
        }

        unsafe extern "C" fn stub_copy_in(
            ctx: *const c_void,
            addr: u64,
            out: *mut u8,
            len: usize,
        ) -> u32 {
            let buf = &*(*(ctx as *const UnsafeCell<Vec<u8>>)).get();
            let start = addr as usize;
            if start.checked_add(len).is_some_and(|e| e <= buf.len()) {
                std::ptr::copy_nonoverlapping(buf[start..start + len].as_ptr(), out, len);
                0
            } else {
                Errno::Efault.code()
            }
        }

        unsafe extern "C" fn stub_copy_out(
            ctx: *const c_void,
            addr: u64,
            src: *const u8,
            len: usize,
        ) -> u32 {
            let buf = &mut *(*(ctx as *const UnsafeCell<Vec<u8>>)).get();
            let start = addr as usize;
            if start.checked_add(len).is_some_and(|e| e <= buf.len()) {
                std::ptr::copy_nonoverlapping(src, buf[start..start + len].as_mut_ptr(), len);
                0
            } else {
                Errno::Efault.code()
            }
        }

        let mut process = Process::new(1000, 1, 1);
        let fd = process
            .files
            .insert_from(3, 42, b"/var/ok", crate::vfs::DescriptorKind::File)
            .expect("insert regular fd");
        let mut rdadvise = TrapFrame {
            number: Syscall::Fcntl as i64,
            arguments: [u64::from(fd), 44, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut rdadvise));
        assert_eq!(rdadvise.nzcv & CARRY, 0);
        assert_eq!(rdadvise.result[0], 0);

        let mut arena = vec![0u8; 512];
        // Build 3 descriptors at offset 16 (total 48 bytes), reusing path on descriptor 1.
        arena[16..20].copy_from_slice(&48u32.to_le_bytes()); // off 0 -> "/var/ok"
        arena[20..24].copy_from_slice(&4i32.to_le_bytes()); // R_OK
        arena[32..36].copy_from_slice(&0u32.to_le_bytes()); // reuse "/var/ok"
        arena[36..40].copy_from_slice(&1i32.to_le_bytes()); // X_OK
        arena[48..52].copy_from_slice(&72u32.to_le_bytes()); // off 2 -> "/var/missing"
        arena[52..56].copy_from_slice(&4i32.to_le_bytes()); // R_OK
        arena[64..72].copy_from_slice(b"/var/ok\0");
        arena[88..101].copy_from_slice(b"/var/missing\0");

        let mem = UnsafeCell::new(arena);
        process.host_context = (&mem as *const UnsafeCell<Vec<u8>>).cast();
        process.file_stat = Some(stub_stat);
        process.copy_in = Some(stub_copy_in);
        process.copy_out = Some(stub_copy_out);

        let mut frame = TrapFrame {
            number: Syscall::AccessExtended as i64,
            arguments: [16, 100, 256, 501, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.nzcv & CARRY, 0);
        assert_eq!(frame.result[0], 0);

        let out = unsafe { &*mem.get() };
        assert_eq!(i32::from_le_bytes(out[256..260].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(out[260..264].try_into().unwrap()), 0);
        assert_eq!(
            i32::from_le_bytes(out[264..268].try_into().unwrap()),
            Errno::Enoent.code() as i32
        );
    }
}
