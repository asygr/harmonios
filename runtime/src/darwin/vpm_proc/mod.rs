//! XNU Virtual Process Model (VPM) process table, credentials,
//! personas (`persona(494)`), audit sessions, coalitions, `posix_spawn`
//! (`POSIX_SPAWN_SETEXEC` / `POSIX_SPAWN_START_SUSPENDED` / port & file actions),
//! `wait4` / `EVFILT_PROC` (`NOTE_EXIT` / `NOTE_EXEC` / `NOTE_FORK`), and APFS mount table.

use super::abi::{Errno, SANDBOX_GID, SANDBOX_UID};
use super::{Process, TrapFrame};
use crate::mach_hub::GlobalPortId;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub const PERSONA_NONE: u32 = u32::MAX;
pub const PERSONA_SYSTEM_ID: u32 = 99; // PERSONA_SYSTEM_UID (watchOS default system persona)
pub const PERSONA_MOBILE_ID: u32 = 1000;
pub const PERSONA_SYSPROXY_ID: u32 = 1001;
const PERSONA_INFO_SIZE: usize = 348;
const AUTH_ID_NONE: u32 = u32::MAX - 100; // KAUTH_UID_NONE (~(uid_t)0 - 100 = 0xffff_ff9b)
const DEFAULT_ASID: i32 = 100_000;

pub const NOTE_EXIT: u32 = 0x8000_0000;
pub const NOTE_FORK: u32 = 0x4000_0000;
pub const NOTE_EXEC: u32 = 0x2000_0000;
pub const NOTE_EXITSTATUS: u32 = 0x0400_0000;

const POSIX_SPAWN_SETPGROUP: u16 = 0x0002;
const POSIX_SPAWN_SETEXEC: u16 = 0x0040;
const POSIX_SPAWN_START_SUSPENDED: u16 = 0x0080;
const POSIX_SPAWN_SETSID: u16 = 0x0400;
const POSIX_SPAWN_CLOEXEC_DEFAULT: u16 = 0x4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VpmCred {
    pub ruid: u32,
    pub euid: u32,
    pub svuid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub svgid: u32,
}

impl VpmCred {
    pub const fn root() -> Self {
        Self {
            ruid: 0,
            euid: 0,
            svuid: 0,
            rgid: 0,
            egid: 0,
            svgid: 0,
        }
    }

    pub const fn mobile() -> Self {
        Self {
            ruid: 501,
            euid: 501,
            svuid: 501,
            rgid: 501,
            egid: 501,
            svgid: 501,
        }
    }

    pub const fn standalone_sandbox() -> Self {
        Self {
            ruid: SANDBOX_UID as u32,
            euid: SANDBOX_UID as u32,
            svuid: SANDBOX_UID as u32,
            rgid: SANDBOX_GID as u32,
            egid: SANDBOX_GID as u32,
            svgid: SANDBOX_GID as u32,
        }
    }
}

thread_local! {
    static ASSUMED_IDENTITY: Cell<Option<(u32, VpmCred)>> = const { Cell::new(None) };
}

/// Identity of a single local PID incarnation. A registered proc knote retains
/// this small terminal snapshot independently of the wait/reap lifetime.
#[derive(Clone, Debug, Default)]
pub struct ProcWatchIdentity(Arc<OnceLock<ProcExitSnapshot>>);

#[derive(Clone, Copy, Debug)]
struct ProcExitSnapshot {
    status: i32,
    exec_count: u32,
    fork_count: u32,
}

#[derive(Clone, Debug)]
pub struct VpmProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pgid: u32,
    pub sid: u32,
    pub cred: VpmCred,
    pub persona: u32,
    pub asid: i32,
    pub sandboxed: bool,
    pub container: String,
    pub executable: String,
    pub comm: [u8; 17],
    pub cwd: String,
    pub umask: u32,
    pub exited: bool,
    pub reaped: bool,
    pub exit_status: i32,
    watch_identity: ProcWatchIdentity,
    pub exec_count: u32,
    pub fork_count: u32,
    pub suspend_count: u32,
    pub pending_bootstrap_port: Option<GlobalPortId>,
    pub pending_registered_ports: [Option<GlobalPortId>; 3],
}

impl VpmProcEntry {
    fn new(pid: u32, ppid: u32, cred: VpmCred, executable: &str) -> Self {
        let mut comm = [0u8; 17];
        set_comm_bytes(&mut comm, executable);
        Self {
            pid,
            ppid,
            pgid: if pid == 1 { 1 } else { ppid.max(1) },
            sid: 1,
            cred,
            persona: PERSONA_NONE,
            asid: DEFAULT_ASID,
            sandboxed: false,
            container: String::new(),
            executable: executable.to_string(),
            comm,
            cwd: "/".into(),
            umask: 0o022,
            exited: false,
            reaped: false,
            exit_status: 0,
            watch_identity: ProcWatchIdentity::default(),
            exec_count: 0,
            fork_count: 0,
            suspend_count: 0,
            pending_bootstrap_port: None,
            pending_registered_ports: [None, None, None],
        }
    }
}

fn set_comm_bytes(comm: &mut [u8; 17], full_path: &str) {
    comm.fill(0);
    let base = full_path.rsplit('/').next().unwrap_or(full_path);
    let len = base.len().min(16);
    comm[..len].copy_from_slice(&base.as_bytes()[..len]);
}

#[derive(Clone, Debug)]
pub struct VpmSpawnFileAction {
    pub kind: VpmFileActionKind,
}

#[derive(Clone, Debug)]
pub enum VpmFileActionKind {
    Open {
        fd: i32,
        oflag: i32,
        mode: u16,
        path: String,
    },
    Close {
        fd: i32,
    },
    Dup2 {
        fd: i32,
        new_fd: i32,
    },
    Inherit {
        fd: i32,
    },
    FileportDup2 {
        fileport: u32,
        new_fd: i32,
    },
    Chdir {
        path: String,
    },
}

struct PendingSpawnFd {
    guest_fd: u32,
    host_fd: i32,
    kind: crate::vfs::DescriptorKind,
    path: Vec<u8>,
}

struct ExecHandoffState {
    ports: crate::mach::Space,
    vpm_inbox: std::sync::Arc<crate::mach_hub::ProcessInbox>,
    identity_ports: [(crate::darwin::abi::Syscall, super::IdentityPort); 3],
    files: Option<crate::vfs::Files>,
}

#[derive(Clone, Debug)]
pub struct VpmSpawnSpec {
    pub pid: u32,
    pub ppid: u32,
    pub setexec: bool,
    pub start_suspended: bool,
    pub cloexec_default: bool,
    pub executable: String,
    pub argv: Vec<String>,
    pub envp: Vec<String>,
    pub container: String,
    pub cred: VpmCred,
    pub persona: u32,
    pub bootstrap_port: Option<GlobalPortId>,
    pub registered_ports: [Option<GlobalPortId>; 3],
    pub file_actions: Vec<VpmSpawnFileAction>,
}

pub type VpmFullSpawner = Arc<dyn Fn(&VpmSpawnSpec) -> Result<u32, u32> + Send + Sync>;

struct PersonaState {
    next_id: u32,
    entries: Vec<[u8; PERSONA_INFO_SIZE]>,
}

impl Default for PersonaState {
    fn default() -> Self {
        let mut entries = Vec::with_capacity(8);
        // usermanagerd derives uid 501's personal persona unique string as this UUID and skips
        // kpersona_palloc when id 1000 already exists; containermanagerd validates queries by it.
        entries.push(make_persona_record(
            PERSONA_MOBILE_ID,
            5,
            501,
            "FEEDEEEE-DDDD-CCCC-BBBB-0000000001F5",
        ));
        entries.push(make_persona_record(PERSONA_SYSPROXY_ID, 6, 0, "systemproxy"));
        Self {
            next_id: 2,
            entries,
        }
    }
}

fn make_persona_record(id: u32, ptype: i32, uid: u32, name: &str) -> [u8; PERSONA_INFO_SIZE] {
    let mut info = [0u8; PERSONA_INFO_SIZE];
    info[0..4].copy_from_slice(&2u32.to_le_bytes()); // PERSONA_INFO_V2
    info[4..8].copy_from_slice(&id.to_le_bytes());
    info[8..12].copy_from_slice(&ptype.to_le_bytes());
    info[12..16].copy_from_slice(&uid.to_le_bytes()); // gid
    info[84..88].copy_from_slice(&uid.to_le_bytes()); // gmuid
    let nb = name.as_bytes();
    let copy_len = nb.len().min(255);
    info[88..88 + copy_len].copy_from_slice(&nb[..copy_len]);
    info[344..348].copy_from_slice(&uid.to_le_bytes()); // uid
    info
}

fn persona_id_of(rec: &[u8; PERSONA_INFO_SIZE]) -> u32 {
    u32::from_le_bytes(rec[4..8].try_into().unwrap())
}

fn persona_type_of(rec: &[u8; PERSONA_INFO_SIZE]) -> i32 {
    i32::from_le_bytes(rec[8..12].try_into().unwrap())
}

#[derive(Clone, Debug)]
struct AuditSession {
    asid: i32,
    auid: i32,
    mask_s: u32,
    mask_f: u32,
    termid: [u8; 24],
    flags: u64,
}

struct AuditState {
    next_asid: i32,
    sessions: BTreeMap<i32, AuditSession>,
}

impl Default for AuditState {
    fn default() -> Self {
        let mut sessions = BTreeMap::new();
        sessions.insert(
            DEFAULT_ASID,
            AuditSession {
                asid: DEFAULT_ASID,
                auid: -1,
                mask_s: 0,
                mask_f: 0,
                termid: [0u8; 24],
                flags: 1, // AU_SESSION_FLAG_IS_INITIAL
            },
        );
        Self {
            next_asid: DEFAULT_ASID + 1,
            sessions,
        }
    }
}

struct ProcTableState {
    next_pid: u32,
    procs: BTreeMap<u32, VpmProcEntry>,
    full_spawner: Option<VpmFullSpawner>,
    default_bootstrap_gid: Option<GlobalPortId>,
    exec_handoffs: BTreeMap<u32, ExecHandoffState>,
    exec_cloexec: BTreeMap<u32, bool>,
    pending_fds: BTreeMap<u32, Vec<PendingSpawnFd>>,
    pending_file_ops: BTreeMap<u32, Vec<VpmFileActionKind>>,
}

impl Default for ProcTableState {
    fn default() -> Self {
        Self {
            next_pid: 2,
            procs: BTreeMap::new(),
            full_spawner: None,
            default_bootstrap_gid: None,
            exec_handoffs: BTreeMap::new(),
            exec_cloexec: BTreeMap::new(),
            pending_fds: BTreeMap::new(),
            pending_file_ops: BTreeMap::new(),
        }
    }
}

pub struct VpmKernel {
    next_coalition: AtomicU64,
    next_sandbox_ext: AtomicU64,
    proc_epoch: AtomicU64,
    proc_table: Mutex<ProcTableState>,
    proc_cv: Condvar,
    personas: Mutex<Option<PersonaState>>,
    audits: Mutex<AuditState>,
}

static GLOBAL_VPM: OnceLock<VpmKernel> = OnceLock::new();

pub fn kernel() -> &'static VpmKernel {
    GLOBAL_VPM.get_or_init(|| VpmKernel {
        next_coalition: AtomicU64::new(100),
        next_sandbox_ext: AtomicU64::new(1),
        proc_epoch: AtomicU64::new(1),
        proc_table: Mutex::new(ProcTableState::default()),
        proc_cv: Condvar::new(),
        personas: Mutex::new(None),
        audits: Mutex::new(AuditState::default()),
    })
}

pub fn executable_of(pid: u32) -> String {
    let table = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    table
        .procs
        .get(&pid)
        .map(|p| p.executable.clone())
        .unwrap_or_else(|| "?".into())
}

pub fn find_pid_by_exe_suffix(suffix: &str) -> Option<u32> {
    let table = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    table
        .procs
        .iter()
        .find(|(_, p)| !p.exited && p.executable.ends_with(suffix))
        .map(|(&pid, _)| pid)
}

/// Default legacy 39-bit ARM64 VA slot capacity (55 usable slots after foreground reserve).
pub const LEGACY_VA_SLOT_CAP: u32 = 55;
/// Shared-TEXT mode VA slot capacity (compact private `__DATA` slots, 100–512+ processes).
pub const SHARED_TEXT_VA_SLOT_CAP: u32 = 512;

static VA_SHARED_TEXT_ACTIVE: AtomicBool = AtomicBool::new(false);
static VA_SLOTS_USED: AtomicU32 = AtomicU32::new(0);
static VA_SLOTS_MAX: AtomicU32 = AtomicU32::new(LEGACY_VA_SLOT_CAP);

/// Snapshot of live VPM virtual-address slot capacity synchronized from native
/// `hm_query_va_slot_capacity()`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VaSlotCapacity {
    pub shared_text_active: bool,
    pub used_slots: u32,
    pub max_slots: u32,
}

/// Update live VA slot capacity state from C++ (`vpm_simulator.cpp`).
/// Lock-free and safe to call on every process prepare, exit, or monitor tick.
pub fn set_va_slot_capacity(shared_text_active: bool, used_slots: u32, max_slots: u32) {
    let effective_max = if max_slots > 0 {
        max_slots
    } else if shared_text_active {
        SHARED_TEXT_VA_SLOT_CAP
    } else {
        LEGACY_VA_SLOT_CAP
    };
    VA_SLOTS_USED.store(used_slots, Ordering::Release);
    VA_SLOTS_MAX.store(effective_max, Ordering::Release);
    VA_SHARED_TEXT_ACTIVE.store(shared_text_active, Ordering::Release);
}

/// Query whether Shared-TEXT AOT mode is active (lifting the legacy 55/62-slot VA cap).
#[inline]
pub fn is_shared_text_active() -> bool {
    VA_SHARED_TEXT_ACTIVE.load(Ordering::Acquire)
}

/// Lock-free snapshot of the active VA slot capacity.
#[inline]
pub fn va_slot_capacity() -> VaSlotCapacity {
    let shared_text_active = VA_SHARED_TEXT_ACTIVE.load(Ordering::Acquire);
    let used_slots = VA_SLOTS_USED.load(Ordering::Acquire);
    let raw_max = VA_SLOTS_MAX.load(Ordering::Acquire);
    let max_slots = if raw_max > 0 {
        raw_max
    } else if shared_text_active {
        SHARED_TEXT_VA_SLOT_CAP
    } else {
        LEGACY_VA_SLOT_CAP
    };
    VaSlotCapacity {
        shared_text_active,
        used_slots,
        max_slots,
    }
}

/// Effective maximum concurrent guest processes supported by the active VA arena.
#[inline]
pub fn effective_max_process_slots() -> u32 {
    va_slot_capacity().max_slots
}

/// Returns `true` when the legacy 55-slot VA arena is near exhaustion and non-critical
/// background daemons should be throttled/deferred to protect foreground apps.
/// Always returns `false` when Shared-TEXT mode is active.
#[inline]
pub fn is_under_legacy_va_slot_pressure() -> bool {
    let cap = va_slot_capacity();
    if cap.shared_text_active || cap.max_slots > LEGACY_VA_SLOT_CAP {
        return false;
    }
    let pressure_threshold = cap.max_slots.saturating_sub(3);
    cap.max_slots > 0 && cap.used_slots >= pressure_threshold
}

/// Returns `true` when a background daemon spawn is permitted at `live_count` active
/// guest processes.
/// - In Shared-TEXT or Time-Shared mode: uncapped up to `effective_max_process_slots()` (100–512+ procs).
/// - In legacy mode: enforces the 55-slot ceiling to preserve foreground reserve slots.
#[inline]
pub fn can_spawn_background_daemon(live_count: u32) -> bool {
    let cap = va_slot_capacity();
    if cap.shared_text_active || cap.max_slots > LEGACY_VA_SLOT_CAP {
        live_count < cap.max_slots
    } else {
        live_count < cap.max_slots.min(LEGACY_VA_SLOT_CAP)
    }
}

/// Number of currently live (non-exited) guest processes registered in `VpmKernel`.
pub fn live_process_count() -> u32 {
    let table = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    table.procs.values().filter(|p| !p.exited).count() as u32
}

pub(crate) fn snapshot_processes() -> Vec<VpmProcEntry> {
    let table = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<VpmProcEntry> = table.procs.values().cloned().collect();
    list.sort_by_key(|p| p.pid);
    list
}

pub(crate) fn kill_guest_process(pid: u32, sig: i32) -> Result<(), String> {
    if pid <= 1 {
        return Err(format!("refusing to signal pid {pid}"));
    }
    let exists = {
        let table = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        table.procs.get(&pid).is_some_and(|p| !p.exited)
    };
    if !exists {
        return Err(format!("No such live process: {pid}"));
    }
    notify_c_kill(pid, sig);
    mark_process_exited(pid, sig & 0x7f);
    Ok(())
}

pub fn ios_root() -> String {
    super::iokit_sim::current_ios_root()
}

pub fn reset_for_boot() {
    *kernel().personas.lock().unwrap_or_else(|e| e.into_inner()) = None;
    static BOOT_RESET_ONCE: AtomicBool = AtomicBool::new(false);
    if !BOOT_RESET_ONCE.swap(true, Ordering::AcqRel) {
        super::posix_shm::reset_for_boot();
        super::sysctl::reset_for_boot();
        #[cfg(unix)]
        super::sim_socket::reset_for_boot(&ios_root());
        #[cfg(unix)]
        super::pty::start_ios_tty_server();
    }
}

pub fn set_default_bootstrap_gid(gid: Option<GlobalPortId>) {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.default_bootstrap_gid = gid;
}

pub fn default_bootstrap_gid() -> Option<GlobalPortId> {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.default_bootstrap_gid
}

pub fn set_pending_bootstrap_gid(target_pid: u32, gid: Option<GlobalPortId>) {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = t.procs.get_mut(&target_pid) {
        entry.pending_bootstrap_port = gid;
    }
}

pub fn set_full_spawner(spawner: Option<VpmFullSpawner>) {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.full_spawner = spawner;
}

pub fn register_process(pid: u32, ppid: u32, uid: u32, gid: u32, executable: &str) {
    let k = kernel();
    let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
    if pid >= t.next_pid {
        t.next_pid = pid + 1;
    }
    let cred = VpmCred {
        ruid: uid,
        euid: uid,
        svuid: uid,
        rgid: gid,
        egid: gid,
        svgid: gid,
    };
    t.procs
        .entry(pid)
        .and_modify(|e| {
            e.executable = executable.to_string();
            set_comm_bytes(&mut e.comm, executable);
            if e.exited {
                e.watch_identity = ProcWatchIdentity::default();
            }
            e.exited = false;
            e.reaped = false;
        })
        .or_insert_with(|| VpmProcEntry::new(pid, ppid, cred, executable));
    k.proc_epoch.fetch_add(1, Ordering::AcqRel);
    k.proc_cv.notify_all();
}


pub fn wait_if_suspended(pid: u32, stopping: &AtomicBool) {
    let k = kernel();
    let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
    while !stopping.load(Ordering::Acquire) {
        let suspended = t
            .procs
            .get(&pid)
            .is_some_and(|e| !e.exited && e.suspend_count > 0);
        if !suspended {
            break;
        }
        let (guard, _) = k
            .proc_cv
            .wait_timeout(t, std::time::Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        t = guard;
    }
}

pub fn mark_process_exited(pid: u32, status: i32) {
    mark_process_exited_with_cleanup(pid, status, |pid| {
        super::posix_shm::cleanup_process(pid);
        super::cleanup_process_iopol(pid);
        super::files::cleanup_process(pid);
    });
}

fn mark_process_exited_with_cleanup(pid: u32, status: i32, cleanup: impl FnOnce(u32)) {
    let k = kernel();
    let identity = {
        let t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        t.procs.get(&pid).map(|entry| entry.watch_identity.clone())
    };
    // Preserve old PID-keyed resource cleanup outside proc_table. Do not
    // subsequently publish against a new incarnation if the old one was
    // reaped and the numeric PID reused during cleanup.
    cleanup(pid);
    let mut ppid = 0u32;
    {
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        let current = t.procs.get_mut(&pid);
        let same_identity = match (identity.as_ref(), current.as_ref()) {
            (Some(old), Some(entry)) => Arc::ptr_eq(&old.0, &entry.watch_identity.0),
            (None, None) => true,
            _ => false,
        };
        if !same_identity {
            return;
        }
        if let Some(entry) = current {
            ppid = entry.ppid;
            if !entry.exited {
                entry.exited = true;
                entry.exit_status = status;
                entry.suspend_count = 0;
                // Publish while proc_table is locked, before wait4/waitid can
                // erase the entry, without calling any knote locks or callbacks.
                let _ = entry.watch_identity.0.set(ProcExitSnapshot {
                    status,
                    exec_count: entry.exec_count,
                    fork_count: entry.fork_count,
                });
            }
        }
        k.proc_epoch.fetch_add(1, Ordering::AcqRel);
        k.proc_cv.notify_all();
    }
    crate::mach_hub::MachHub::global().notify_process_state_change(ppid, true);
}

pub fn cwd_of(pid: u32) -> String {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .get(&pid)
        .map(|e| {
            if e.cwd.is_empty() {
                "/".to_string()
            } else {
                e.cwd.clone()
            }
        })
        .unwrap_or_else(|| "/".to_string())
}

pub fn dispatch_chdir(process: &Process, frame: &mut TrapFrame) -> bool {
    let Ok(raw) = copy_in_cstring(process, frame.arguments[0], 1024) else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };
    if raw.is_empty() {
        return process.complete_bsd_errno(frame, Errno::Enoent);
    }
    let resolved = if raw.starts_with('/') {
        raw
    } else {
        let cur = cwd_of(process.pid);
        if cur == "/" {
            format!("/{raw}")
        } else {
            format!("{}/{raw}", cur.trim_end_matches('/'))
        }
    };
    if let Some(stat_cb) = process.file_stat {
        let mut st = [0u8; 144];
        let err = unsafe {
            stat_cb(
                process.host_context,
                -1,
                resolved.as_ptr(),
                resolved.len(),
                0,
                st.as_mut_ptr(),
                st.len(),
            )
        };
        if err != 0 {
            return process.complete_bsd_err(frame, err);
        }
        let mode = u16::from_le_bytes([st[4], st[5]]);
        if (mode & 0o170000) != 0o040000 {
            return process.complete_bsd_err(frame, 20);
        }
    }
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = t.procs.get_mut(&process.pid) {
        entry.cwd = resolved;
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_fchdir(process: &Process, frame: &mut TrapFrame) -> bool {
    let Ok(gfd) = u32::try_from(frame.arguments[0]) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let mut pbuf = [0u8; 1024];
    let Some(plen) = process.files.path(gfd, &mut pbuf) else {
        return process.complete_bsd_errno(frame, Errno::Ebadf);
    };
    let mut path_bytes = &pbuf[..plen];
    while path_bytes.last() == Some(&0) {
        path_bytes = &path_bytes[..path_bytes.len() - 1];
    }
    let resolved = String::from_utf8_lossy(path_bytes).into_owned();
    if !resolved.is_empty() {
        let mut t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = t.procs.get_mut(&process.pid) {
            entry.cwd = resolved;
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn cred_of(process: &Process) -> VpmCred {
    if let Some((assumed_pid, cred)) = ASSUMED_IDENTITY.with(Cell::get) {
        if assumed_pid == process.pid {
            return cred;
        }
    }
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = t.procs.get(&process.pid) {
        return entry.cred;
    }
    if process.pid == 1 {
        VpmCred::root()
    } else {
        VpmCred::mobile()
    }
}

pub fn effective_uid(process: &Process) -> u32 {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((assumed_pid, cred)) = ASSUMED_IDENTITY.with(Cell::get) {
        if assumed_pid == process.pid {
            return cred.euid;
        }
    }
    if let Some(entry) = t.procs.get(&process.pid) {
        return entry.cred.euid;
    }
    if process.pid == 1 { 0 } else { 501 }
}

pub fn asid_of_pid(pid: u32) -> i32 {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .get(&pid)
        .map(|e| if e.asid != 0 { e.asid } else { DEFAULT_ASID })
        .unwrap_or(DEFAULT_ASID)
}

pub fn persona_of_pid(pid: u32) -> u32 {
    let persona = {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        t.procs
            .get(&pid)
            .map(|e| e.persona)
            .unwrap_or(PERSONA_NONE)
    };
    #[cfg(unix)]
    if persona == PERSONA_NONE {
        if let Some(sock) = crate::mach_hub::hub_sock_path() {
            if hub_lookup_process_name(&sock, pid).is_some() {
                return PERSONA_MOBILE_ID;
            }
        }
    }
    if persona == PERSONA_NONE && (super::sysctl::is_watchos() || super::sysctl::tv_guest().is_some()) {
        PERSONA_SYSTEM_ID
    } else {
        persona
    }
}

pub fn set_sandboxed(pid: u32) {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(e) = t.procs.get_mut(&pid) {
        e.sandboxed = true;
    }
}

pub fn is_sandboxed(pid: u32) -> bool {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs.get(&pid).is_some_and(|e| e.sandboxed)
}

pub fn set_container(pid: u32, path: &str) {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(e) = t.procs.get_mut(&pid) {
        e.container = path.to_string();
    }
}

pub fn container_of(pid: u32) -> Option<String> {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .get(&pid)
        .filter(|e| !e.container.is_empty())
        .map(|e| e.container.clone())
}

pub fn list_live_pids() -> Vec<u32> {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .values()
        .filter(|e| !e.reaped)
        .map(|e| e.pid)
        .collect()
}

#[cfg(unix)]
fn hub_lookup_process_name(sock: &std::path::Path, pid: u32) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static CACHE: OnceLock<Mutex<(Instant, Vec<(u32, String)>)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| {
        Mutex::new((
            Instant::now() - Duration::from_secs(10),
            Vec::new(),
        ))
    });
    let now = Instant::now();
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        let age = now.saturating_duration_since(guard.0);
        if age < Duration::from_millis(500) {
            if let Some((_, name)) = guard.1.iter().find(|(p, _)| *p == pid) {
                return Some(name.clone());
            }
            // Avoid hammering hub.sock for unknown pids within 20ms.
            if age < Duration::from_millis(20) {
                return None;
            }
        }
    }
    let client = crate::host::HubRelayClient::new(sock.to_path_buf());
    let entries = match client.call(&crate::host::HubRequest::ListProcesses).ok()? {
        crate::host::HubResponse::Processes { entries } => entries,
        _ => return None,
    };
    let found = entries
        .iter()
        .find(|(p, _)| *p == pid)
        .map(|(_, name)| name.clone());
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = (Instant::now(), entries);
    found
}

pub fn snapshot_pid(pid: u32) -> Option<VpmProcEntry> {
    {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = t.procs.get(&pid).filter(|e| !e.reaped).cloned() {
            return Some(entry);
        }
    }
    #[cfg(unix)]
    if let Some(sock) = crate::mach_hub::hub_sock_path() {
        let name = hub_lookup_process_name(&sock, pid)?;
        let base = name.strip_suffix("-exec").unwrap_or(name.as_str());
        let executable = match base {
            "SpringBoard" => "/System/Library/CoreServices/SpringBoard.app/SpringBoard".to_string(),
            "launchd" => "/sbin/launchd".to_string(),
            "notifyd" | "cfprefsd" | "distnoted" => format!("/usr/sbin/{base}"),
            other if other.starts_with('/') => other.to_string(),
            other => format!("/usr/libexec/{other}"),
        };
        let ppid = if pid == 1 { 0 } else { 1 };
        return Some(VpmProcEntry::new(pid, ppid, VpmCred::root(), &executable));
    }
    None
}

pub fn cred_of_pid(pid: u32) -> Option<(u32, u32, u32, u32, u32, u32)> {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs.get(&pid).filter(|e| !e.reaped).map(|e| {
        (
            e.ppid,
            e.cred.euid,
            e.cred.egid,
            e.cred.ruid,
            e.cred.rgid,
            e.asid as u32,
        )
    })
}

pub fn pid_exists(pid: u32) -> bool {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs.get(&pid).is_some_and(|e| !e.reaped)
}

/// Poll `EVFILT_PROC` state for `target_pid` against a watcher's last observed counters.
/// Updates `seen_execs`, `seen_forks`, and `delivered_exit` in-place when returning an event.
pub fn poll_proc_watch(
    target_pid: u32,
    identity: Option<&ProcWatchIdentity>,
    wanted_fflags: u32,
    seen_execs: &mut u32,
    seen_forks: &mut u32,
    delivered_exit: &mut bool,
) -> Option<(u32, i64)> {
    poll_proc_watch_with_remote(target_pid, identity, wanted_fflags, seen_execs, seen_forks,
        delivered_exit, |pid| {
            #[cfg(unix)]
            if let Some(sock) = crate::mach_hub::hub_sock_path() {
                return hub_lookup_process_name(&sock, pid).is_some();
            }
            false
        })
}

fn poll_proc_watch_with_remote(
    target_pid: u32,
    identity: Option<&ProcWatchIdentity>,
    wanted_fflags: u32,
    seen_execs: &mut u32,
    seen_forks: &mut u32,
    delivered_exit: &mut bool,
    remote_name_exists: impl FnOnce(u32) -> bool,
) -> Option<(u32, i64)> {
    if *delivered_exit {
        return None;
    }
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    // Local knotes retain a terminal snapshot even after a parent has reaped
    // the record. Never consult a replacement entry or the remote-name cache
    // for a known incarnation's terminal status.
    let snapshot = identity.and_then(|id| id.0.get().copied());
    let entry = t.procs.get(&target_pid).filter(|entry| {
        identity.is_none_or(|id| Arc::ptr_eq(&id.0, &entry.watch_identity.0))
    });
    let (exec_count, fork_count, exit_status) = if let Some(exit) = snapshot {
        (exit.exec_count, exit.fork_count, Some(exit.status))
    } else if let Some(entry) = entry {
        (entry.exec_count, entry.fork_count, entry.exited.then_some(entry.exit_status))
    } else {
        drop(t);
        if identity.is_none() && remote_name_exists(target_pid) {
            return None;
        }
        *delivered_exit = true;
        return Some((NOTE_EXIT, 0));
    };
    let mut fired = 0u32;
    let mut data = 0i64;
    if (wanted_fflags & NOTE_EXEC) != 0 && exec_count != *seen_execs {
        *seen_execs = exec_count;
        fired |= NOTE_EXEC;
    }
    if (wanted_fflags & NOTE_FORK) != 0 && fork_count != *seen_forks {
        *seen_forks = fork_count;
        fired |= NOTE_FORK;
    }
    if let Some(status) = exit_status {
        *delivered_exit = true;
        fired |= NOTE_EXIT;
        if (wanted_fflags & NOTE_EXITSTATUS) != 0 {
            fired |= NOTE_EXITSTATUS;
            data = i64::from(status);
        }
    }
    (fired != 0).then_some((fired, data))
}

pub fn current_proc_watch(target_pid: u32) -> (u32, u32, Option<ProcWatchIdentity>) {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .get(&target_pid)
        .map(|e| (e.exec_count, e.fork_count, Some(e.watch_identity.clone())))
        .unwrap_or((0, 0, None))
}



#[path = "../vpm_seed.rs"]
mod vpm_seed;
pub use vpm_seed::seed_simulator_boot_preferences;

mod ffi;
mod spawn;
mod syscalls;
#[cfg(test)]
mod tests;

pub use ffi::*;
use ffi::notify_c_kill;
pub use spawn::{
    apply_pending_spawn_ports, dispatch_execve, dispatch_kill, dispatch_posix_spawn,
    dispatch_wait4, dispatch_waitid, stash_exec_handoff_state,
};
pub use syscalls::{
    alloc_sandbox_extension_handle, assumed_thread_ids, dispatch_audit, dispatch_coalition,
    dispatch_csrctl, dispatch_exit, dispatch_fsctl, dispatch_gethostuuid,
    dispatch_memorystatus_get_level, dispatch_persona, dispatch_pid_suspend_resume,
    dispatch_session_pgrp, dispatch_setcred, dispatch_settid, dispatch_terminate_with_payload,
    fill_statfs64_record, mount_for_guest_path, IosMountSpec, IOS_MOUNTS,
};
pub(crate) use syscalls::{copy_in_cstring, suspend_resume};
