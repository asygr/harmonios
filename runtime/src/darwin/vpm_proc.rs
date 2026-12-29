//! XNU Virtual Process Model (VPM) process table, credentials,
//! personas (`persona(494)`), audit sessions, coalitions, `posix_spawn`
//! (`POSIX_SPAWN_SETEXEC` / `POSIX_SPAWN_START_SUSPENDED` / port & file actions),
//! `wait4` / `EVFILT_PROC` (`NOTE_EXIT` / `NOTE_EXEC` / `NOTE_FORK`), and APFS mount table.

use super::abi::{Errno, SANDBOX_GID, SANDBOX_UID};
use super::{Process, TrapFrame};
use crate::mach_hub::GlobalPortId;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::{c_char, CStr};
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
    if cap.shared_text_active {
        return false;
    }
    let pressure_threshold = cap.max_slots.saturating_sub(3);
    cap.max_slots > 0 && cap.used_slots >= pressure_threshold
}

/// Returns `true` when a background daemon spawn is permitted at `live_count` active
/// guest processes.
/// - In Shared-TEXT mode: uncapped up to `effective_max_process_slots()` (100–512+ procs).
/// - In legacy mode: enforces the 55-slot ceiling to preserve foreground reserve slots.
#[inline]
pub fn can_spawn_background_daemon(live_count: u32) -> bool {
    let cap = va_slot_capacity();
    if cap.shared_text_active {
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
            e.exited = false;
            e.reaped = false;
        })
        .or_insert_with(|| VpmProcEntry::new(pid, ppid, cred, executable));
    k.proc_epoch.fetch_add(1, Ordering::AcqRel);
    k.proc_cv.notify_all();
}

fn dup_host_fd_for_spawn(process: &Process, host_fd: i32) -> Option<i32> {
    if host_fd < 0 {
        return None;
    }
    if let Some(dup_cb) = process.duplicate {
        let mut out_fd = -1i32;
        if unsafe { dup_cb(process.host_context, host_fd, &mut out_fd) } == 0 && out_fd >= 0 {
            return Some(out_fd);
        }
    }
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn dup(oldfd: i32) -> i32;
        }
        let d = dup(host_fd);
        if d >= 0 {
            return Some(d);
        }
    }
    None
}

fn prepare_spawn_file_state(
    process: &Process,
    setexec: bool,
    cloexec_default: bool,
    actions: &[VpmSpawnFileAction],
) -> (Vec<PendingSpawnFd>, Vec<VpmFileActionKind>) {
    let mut staged: BTreeMap<u32, PendingSpawnFd> = BTreeMap::new();
    let mut deferred_ops: Vec<VpmFileActionKind> = Vec::new();

    if !setexec && !cloexec_default {
        let mut pbuf = [0u8; 1024];
        for gfd in 3..64u32 {
            if let Some(hfd) = process.files.host(gfd) {
                let kind = process
                    .files
                    .kind(gfd)
                    .unwrap_or(crate::vfs::DescriptorKind::File);
                let path = if let Some(plen) = process.files.path(gfd, &mut pbuf) {
                    pbuf[..plen.saturating_sub(1)].to_vec()
                } else {
                    Vec::new()
                };
                if let Some(dup_fd) = dup_host_fd_for_spawn(process, hfd) {
                    staged.insert(
                        gfd,
                        PendingSpawnFd {
                            guest_fd: gfd,
                            host_fd: dup_fd,
                            kind,
                            path,
                        },
                    );
                }
            }
        }
    }

    let close_staged = |entry: PendingSpawnFd| {
        if let Some(close_cb) = process.close {
            unsafe {
                close_cb(process.host_context, entry.host_fd);
            }
        } else {
            #[cfg(unix)]
            unsafe {
                extern "C" {
                    fn close(fd: i32) -> i32;
                }
                let _ = close(entry.host_fd);
            }
        }
    };

    let mut pbuf = [0u8; 1024];
    for act in actions {
        match &act.kind {
            VpmFileActionKind::Inherit { fd } => {
                if *fd >= 3 {
                    let gfd = *fd as u32;
                    if let std::collections::btree_map::Entry::Vacant(slot) = staged.entry(gfd) {
                        if let Some(hfd) = process.files.host(gfd) {
                            let kind = process
                                .files
                                .kind(gfd)
                                .unwrap_or(crate::vfs::DescriptorKind::File);
                            let path = if let Some(plen) = process.files.path(gfd, &mut pbuf) {
                                pbuf[..plen.saturating_sub(1)].to_vec()
                            } else {
                                Vec::new()
                            };
                            if let Some(dup_fd) = dup_host_fd_for_spawn(process, hfd) {
                                slot.insert(PendingSpawnFd {
                                    guest_fd: gfd,
                                    host_fd: dup_fd,
                                    kind,
                                    path,
                                });
                            }
                        }
                    }
                }
            }
            VpmFileActionKind::Dup2 { fd, new_fd } => {
                if *fd >= 3 && *new_fd >= 3 {
                    let src_gfd = *fd as u32;
                    let dst_gfd = *new_fd as u32;
                    let src_info = if let Some(existing) = staged.get(&src_gfd) {
                        Some((existing.host_fd, existing.kind, existing.path.clone()))
                    } else if let Some(hfd) = process.files.host(src_gfd) {
                        let kind = process
                            .files
                            .kind(src_gfd)
                            .unwrap_or(crate::vfs::DescriptorKind::File);
                        let path = if let Some(plen) = process.files.path(src_gfd, &mut pbuf) {
                            pbuf[..plen.saturating_sub(1)].to_vec()
                        } else {
                            Vec::new()
                        };
                        Some((hfd, kind, path))
                    } else {
                        None
                    };
                    if let Some((src_hfd, kind, path)) = src_info {
                        if let Some(dup_fd) = dup_host_fd_for_spawn(process, src_hfd) {
                            if let Some(old) = staged.insert(
                                dst_gfd,
                                PendingSpawnFd {
                                    guest_fd: dst_gfd,
                                    host_fd: dup_fd,
                                    kind,
                                    path,
                                },
                            ) {
                                close_staged(old);
                            }
                        }
                    }
                }
            }
            VpmFileActionKind::FileportDup2 { fileport, new_fd } => {
                if *fileport != 0 && *new_fd >= 3 {
                    if let Some((fp_hfd, path, kind)) =
                        process.mach_hub.lookup_fileport(process.pid, *fileport)
                    {
                        if let Some(dup_fd) = dup_host_fd_for_spawn(process, fp_hfd) {
                            let dst_gfd = *new_fd as u32;
                            if let Some(old) = staged.insert(
                                dst_gfd,
                                PendingSpawnFd {
                                    guest_fd: dst_gfd,
                                    host_fd: dup_fd,
                                    kind,
                                    path,
                                },
                            ) {
                                close_staged(old);
                            }
                        }
                    }
                }
            }
            VpmFileActionKind::Close { fd } => {
                if *fd >= 3 {
                    if let Some(old) = staged.remove(&(*fd as u32)) {
                        close_staged(old);
                    }
                    if setexec && !cloexec_default {
                        deferred_ops.push(VpmFileActionKind::Close { fd: *fd });
                    }
                }
            }
            VpmFileActionKind::Open {
                fd,
                oflag,
                mode,
                path,
            } => {
                if *fd >= 3 {
                    if let Some(old) = staged.remove(&(*fd as u32)) {
                        close_staged(old);
                    }
                    deferred_ops.push(VpmFileActionKind::Open {
                        fd: *fd,
                        oflag: *oflag,
                        mode: *mode,
                        path: path.clone(),
                    });
                }
            }
            VpmFileActionKind::Chdir { path } => {
                deferred_ops.push(VpmFileActionKind::Chdir { path: path.clone() });
            }
        }
    }

    (staged.into_values().collect(), deferred_ops)
}

/// Stash `old_process`'s Mach `ipc_space` (`ports`), `vpm_inbox`, `identity_ports`,
/// and (when `!cloexec_default`) `files` right before `hm_process_destroy(old_process)`
/// during a `POSIX_SPAWN_SETEXEC` / `execve` replacement on the same logical PID.
pub fn stash_exec_handoff_state(old_process: &mut Process) -> bool {
    if !old_process.exec_handoff.load(Ordering::Acquire) {
        return false;
    }
    let pid = old_process.pid;
    let k = kernel();
    let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
    let cloexec_default = t.exec_cloexec.remove(&pid).unwrap_or(true);
    let ports = std::mem::take(&mut old_process.ports);
    let vpm_inbox = std::mem::replace(
        &mut old_process.vpm_inbox,
        std::sync::Arc::new(crate::mach_hub::ProcessInbox::new()),
    );
    let identity_ports = std::mem::replace(
        &mut old_process.identity_ports,
        [
            (crate::darwin::abi::Syscall::TaskSelf, crate::darwin::abi::IdentityPort::Task),
            (crate::darwin::abi::Syscall::ThreadSelf, crate::darwin::abi::IdentityPort::Thread),
            (crate::darwin::abi::Syscall::HostSelf, crate::darwin::abi::IdentityPort::Host),
        ],
    );
    let files = if !cloexec_default {
        Some(std::mem::take(&mut old_process.files))
    } else {
        None
    };
    t.exec_handoffs.insert(
        pid,
        ExecHandoffState {
            ports,
            vpm_inbox,
            identity_ports,
            files,
        },
    );
    true
}

/// Apply any `SETEXEC` Mach/FD state, `posix_spawn_file_actions_t`, `PSPA_SPECIAL`
/// (`TASK_BOOTSTRAP_PORT`), and `PSPA_REGISTERED_PORTS` queued for `process.pid`.
pub fn apply_pending_spawn_ports(process: &mut Process) {
    // Match XNU `exec_add_apple_strings` (`th_port=0x203` carries +1 send uref on main thread port).
    let _ = process
        .ports
        .acquire_send(crate::darwin::abi::IdentityPort::Thread.raw());
    let _ = process
        .ports
        .acquire_send(crate::darwin::abi::IdentityPort::Task.raw());
    let (handoff, staged_fds, file_ops, boot_gid, reg_gids) = {
        let mut t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let handoff = t.exec_handoffs.remove(&process.pid);
        let staged_fds = t.pending_fds.remove(&process.pid).unwrap_or_default();
        let file_ops = t.pending_file_ops.remove(&process.pid).unwrap_or_default();
        let (boot_gid, reg_gids) = if let Some(entry) = t.procs.get_mut(&process.pid) {
            (
                entry.pending_bootstrap_port.take(),
                std::mem::take(&mut entry.pending_registered_ports),
            )
        } else {
            (None, [None, None, None])
        };
        (handoff, staged_fds, file_ops, boot_gid, reg_gids)
    };

    if let Some(h) = handoff {
        process.ports = h.ports;
        process.vpm_inbox = h.vpm_inbox;
        process.identity_ports = h.identity_ports;
        if let Some(files) = h.files {
            process.files = files;
        }
        unsafe { process.mach_hub.register_process(process as *const Process) };
    }

    for item in staged_fds {
        if unsafe {
            !process.files.insert_at(
                item.guest_fd,
                item.host_fd,
                &item.path,
                item.kind,
                process.host_context,
                process.close,
            )
        } {
            if let Some(close_cb) = process.close {
                unsafe {
                    close_cb(process.host_context, item.host_fd);
                }
            }
        }
    }

    for op in file_ops {
        match op {
            VpmFileActionKind::Close { fd } => {
                if fd >= 3 {
                    if let Some(close_cb) = process.close {
                        let _ = unsafe { process.files.close(fd as u32, process.host_context, close_cb) };
                    }
                }
            }
            VpmFileActionKind::Open {
                fd,
                oflag,
                mode,
                path,
            } => {
                if fd >= 3 {
                    if let Some(open_cb) = process.open {
                        let mut host_fd = -1i32;
                        let rc = unsafe {
                            open_cb(
                                process.host_context,
                                -2,
                                path.as_ptr(),
                                path.len(),
                                oflag as u32,
                                mode as u32,
                                &mut host_fd,
                            )
                        };
                        if rc == 0
                            && host_fd >= 0
                            && unsafe {
                                !process.files.insert_at(
                                    fd as u32,
                                    host_fd,
                                    path.as_bytes(),
                                    crate::vfs::DescriptorKind::File,
                                    process.host_context,
                                    process.close,
                                )
                            }
                        {
                            if let Some(close_cb) = process.close {
                                unsafe {
                                    close_cb(process.host_context, host_fd);
                                }
                            }
                        }
                    }
                }
            }
            VpmFileActionKind::Chdir { path } => {
                let mut t = kernel()
                    .proc_table
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = t.procs.get_mut(&process.pid) {
                    entry.cwd = path;
                }
            }
            _ => {}
        }
    }

    if let Some(gid) = boot_gid.or_else(|| {
        (process.pid != 1 && process.bootstrap_port.load(Ordering::Acquire) == 0)
            .then(default_bootstrap_gid)
            .flatten()
    }) {
        if let Some(local) = process.mach_hub.import_port_from_spawn(process, gid) {
            process.bootstrap_port.store(local, Ordering::Release);
        }
    }
    for (idx, maybe_gid) in reg_gids.into_iter().enumerate() {
        if let Some(gid) = maybe_gid {
            if let Some(local) = process.mach_hub.import_port_from_spawn(process, gid) {
                process.registered_ports[idx].store(local, Ordering::Release);
            }
        }
    }
    if process.pid != 1 {
        let exe_path = snapshot_pid(process.pid)
            .map(|e| e.executable)
            .unwrap_or_default();
        if !exe_path.is_empty() && super::csops::has_embedded_sandbox_profile(process, &exe_path) {
            set_sandboxed(process.pid);
        }
    }
}

/// Block if `pid` was spawned with `POSIX_SPAWN_START_SUSPENDED` (`suspend_count > 0`)
/// until `pid_resume` / `task_resume` / `kill(SIGCONT)` decrements `suspend_count` to 0.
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
    super::posix_shm::cleanup_process(pid);
    super::cleanup_process_iopol(pid);
    super::files::cleanup_process(pid);
    let k = kernel();
    let mut ppid = 0u32;
    {
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = t.procs.get_mut(&pid) {
            ppid = entry.ppid;
            if !entry.exited {
                entry.exited = true;
                entry.exit_status = status;
                entry.suspend_count = 0;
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
    wanted_fflags: u32,
    seen_execs: &mut u32,
    seen_forks: &mut u32,
    delivered_exit: &mut bool,
) -> Option<(u32, i64)> {
    if *delivered_exit {
        return None;
    }
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let Some(entry) = t.procs.get(&target_pid) else {
        drop(t);
        #[cfg(unix)]
        if let Some(sock) = crate::mach_hub::hub_sock_path() {
            if hub_lookup_process_name(&sock, target_pid).is_some() {
                return None;
            }
        }
        *delivered_exit = true;
        return Some((NOTE_EXIT, 0));
    };
    let mut fired = 0u32;
    let mut data = 0i64;
    if (wanted_fflags & NOTE_EXEC) != 0 && entry.exec_count != *seen_execs {
        *seen_execs = entry.exec_count;
        fired |= NOTE_EXEC;
    }
    if (wanted_fflags & NOTE_FORK) != 0 && entry.fork_count != *seen_forks {
        *seen_forks = entry.fork_count;
        fired |= NOTE_FORK;
    }
    if entry.exited {
        *delivered_exit = true;
        fired |= NOTE_EXIT;
        if (wanted_fflags & NOTE_EXITSTATUS) != 0 {
            fired |= NOTE_EXITSTATUS;
            data = i64::from(entry.exit_status);
        }
    }
    (fired != 0).then_some((fired, data))
}

pub fn current_proc_counters(target_pid: u32) -> (u32, u32) {
    let t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    t.procs
        .get(&target_pid)
        .map(|e| (e.exec_count, e.fork_count))
        .unwrap_or((0, 0))
}

// ============================================================================
// Guest Memory Copy Helpers
// ============================================================================

fn copy_in_bytes(process: &Process, addr: u64, out: &mut [u8]) -> Result<(), Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let read = process.copy_in.ok_or(Errno::Efault)?;
    let rc = unsafe { read(process.host_context, addr, out.as_mut_ptr(), out.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault)
    }
}

fn copy_out_bytes(process: &Process, addr: u64, src: &[u8]) -> Result<(), Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let write = process.copy_out.ok_or(Errno::Efault)?;
    let rc = unsafe { write(process.host_context, addr, src.as_ptr(), src.len()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(Errno::Efault)
    }
}

pub(crate) fn copy_in_cstring(
    process: &Process,
    addr: u64,
    max_len: usize,
) -> Result<String, Errno> {
    if addr == 0 {
        return Err(Errno::Efault);
    }
    let read = process.copy_in.ok_or(Errno::Efault)?;
    let mut out = Vec::with_capacity(64);
    let mut scratch = [0u8; 256];
    let mut copied = 0usize;
    while copied < max_len {
        let cur = addr.wrapping_add(copied as u64);
        let page_rem = (4096 - (cur & 4095) as usize).max(1);
        let chunk = page_rem.min(scratch.len()).min(max_len - copied);
        let rc = unsafe { read(process.host_context, cur, scratch.as_mut_ptr(), chunk) };
        if rc != 0 {
            if chunk == 1 {
                return Err(Errno::Efault);
            }
            while copied < max_len {
                let byte_addr = addr.wrapping_add(copied as u64);
                let mut byte = 0u8;
                if unsafe { read(process.host_context, byte_addr, &mut byte, 1) } != 0 {
                    return Err(Errno::Efault);
                }
                if byte == 0 {
                    return Ok(String::from_utf8_lossy(&out).into_owned());
                }
                out.push(byte);
                copied += 1;
            }
            return Err(Errno::Enametoolong);
        }
        if let Some(rel) = scratch[..chunk].iter().position(|&b| b == 0) {
            out.extend_from_slice(&scratch[..rel]);
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        out.extend_from_slice(&scratch[..chunk]);
        copied += chunk;
    }
    Err(Errno::Enametoolong)
}

fn copy_in_string_array(process: &Process, arr_ptr: u64, max_items: usize) -> Result<Vec<String>, Errno> {
    if arr_ptr == 0 {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for i in 0..max_items {
        let mut ptr_buf = [0u8; 8];
        copy_in_bytes(process, arr_ptr + (i as u64) * 8, &mut ptr_buf)?;
        let str_ptr = u64::from_le_bytes(ptr_buf);
        if str_ptr == 0 {
            break;
        }
        items.push(copy_in_cstring(process, str_ptr, 4096)?);
    }
    Ok(items)
}

// ============================================================================
// Syscall Implementations
// ============================================================================

pub fn dispatch_setcred(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    const SYS_SETREUID: i32 = 126;
    const SYS_SETREGID: i32 = 127;
    const SYS_SETGID: i32 = 181;
    const SYS_SETEGID: i32 = 182;
    let a0 = frame.arguments[0] as u32;
    let a1 = frame.arguments[1] as u32;
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let entry = t.procs.entry(process.pid).or_insert_with(|| {
        let init = if process.pid == 1 {
            VpmCred::root()
        } else {
            VpmCred::mobile()
        };
        VpmProcEntry::new(process.pid, process.parent_pid, init, "guest")
    });
    let is_gid = matches!(syscall_num, SYS_SETGID | SYS_SETEGID | SYS_SETREGID);
    let is_root = entry.cred.euid == 0;
    let (r, e, sv) = if is_gid {
        (&mut entry.cred.rgid, &mut entry.cred.egid, &mut entry.cred.svgid)
    } else {
        (&mut entry.cred.ruid, &mut entry.cred.euid, &mut entry.cred.svuid)
    };
    let allowed = |v: u32, cur_r: u32, cur_sv: u32| is_root || v == cur_r || v == cur_sv;
    match syscall_num {
        SYS_SETREUID | SYS_SETREGID => {
            // setreuid / setregid
            if (a0 != u32::MAX && !allowed(a0, *r, *sv))
                || (a1 != u32::MAX && !allowed(a1, *r, *sv))
            {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            let old_r = *r;
            if a0 != u32::MAX {
                *r = a0;
            }
            if a1 != u32::MAX {
                *e = a1;
            }
            if a0 != u32::MAX || (a1 != u32::MAX && a1 != old_r) {
                *sv = *e;
            }
        }
        182 | 183 => {
            // setegid / seteuid
            if !allowed(a0, *r, *sv) {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            *e = a0;
        }
        23 | 181 => {
            // setuid / setgid
            if !allowed(a0, *r, *sv) {
                return process.complete_bsd_errno(frame, Errno::Eperm);
            }
            if is_root {
                *r = a0;
                *e = a0;
                *sv = a0;
            } else {
                *e = a0;
            }
        }
        _ => {}
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_settid(process: &Process, frame: &mut TrapFrame, with_pid: bool) -> bool {
    let my_cred = {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        t.procs
            .get(&process.pid)
            .map(|e| e.cred)
            .unwrap_or_else(|| {
                if process.pid == 1 {
                    VpmCred::root()
                } else {
                    VpmCred::mobile()
                }
            })
    };
    if my_cred.euid != 0 {
        return process.complete_bsd_errno(frame, Errno::Eperm);
    }
    let (uid, gid) = if with_pid {
        let target_pid = frame.arguments[0] as u32;
        let assume = frame.arguments[1];
        if assume == 0 {
            (AUTH_ID_NONE, AUTH_ID_NONE)
        } else {
            let t = kernel()
                .proc_table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let Some(other) = t.procs.get(&target_pid) else {
                return process.complete_bsd_errno(frame, Errno::Esrch);
            };
            (other.cred.euid, other.cred.egid)
        }
    } else {
        (frame.arguments[0] as u32, frame.arguments[1] as u32)
    };

    if uid == AUTH_ID_NONE {
        let was_assumed = ASSUMED_IDENTITY.with(|c| {
            let cur = c.get();
            if cur.is_some_and(|(p, _)| p == process.pid) {
                c.set(None);
                true
            } else {
                false
            }
        });
        return if was_assumed {
            process.complete_bsd_ok(frame, 0)
        } else {
            process.complete_bsd_errno(frame, Errno::Eperm)
        };
    }

    let ok = ASSUMED_IDENTITY.with(|c| {
        if c.get().is_some_and(|(p, _)| p == process.pid) {
            return false;
        }
        c.set(Some((
            process.pid,
            VpmCred {
                ruid: uid,
                euid: uid,
                svuid: uid,
                rgid: gid,
                egid: gid,
                svgid: gid,
            },
        )));
        true
    });
    if ok {
        process.complete_bsd_ok(frame, 0)
    } else {
        process.complete_bsd_errno(frame, Errno::Eperm)
    }
}

pub fn assumed_thread_ids(process: &Process) -> Option<(u32, u32)> {
    ASSUMED_IDENTITY.with(|c| {
        c.get()
            .filter(|(p, _)| *p == process.pid)
            .map(|(_, cr)| (cr.ruid, cr.rgid))
    })
}

#[cfg(unix)]
fn personas_ipc_path() -> Option<std::path::PathBuf> {
    crate::mach_hub::hub_sock_path()
        .and_then(|sock| sock.parent().map(|dir| dir.join("personas.bin")))
}

#[cfg(unix)]
fn sync_personas_from_ipc(table: &mut PersonaState) {
    static LAST_SYNC_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if table.entries.len() >= 2 {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let prev = LAST_SYNC_NS.load(Ordering::Relaxed);
        if now.saturating_sub(prev) < 2_000_000_000 {
            return;
        }
        LAST_SYNC_NS.store(now, Ordering::Relaxed);
    }
    let Some(path) = personas_ipc_path() else {
        return;
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return;
    };
    if bytes.len() < 4 || (bytes.len() - 4) % PERSONA_INFO_SIZE != 0 {
        return;
    }
    table.next_id = u32::from_le_bytes(bytes[0..4].try_into().unwrap());
    table.entries.clear();
    for chunk in bytes[4..].chunks_exact(PERSONA_INFO_SIZE) {
        let mut rec = [0u8; PERSONA_INFO_SIZE];
        rec.copy_from_slice(chunk);
        table.entries.push(rec);
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    LAST_SYNC_NS.store(now, Ordering::Relaxed);
}

#[cfg(unix)]
fn persist_personas_to_ipc(table: &PersonaState) {
    let Some(path) = personas_ipc_path() else {
        return;
    };
    let mut buf = Vec::with_capacity(4 + table.entries.len() * PERSONA_INFO_SIZE);
    buf.extend_from_slice(&table.next_id.to_le_bytes());
    for rec in &table.entries {
        buf.extend_from_slice(rec);
    }
    let tmp = path.with_extension(format!("bin.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

pub fn dispatch_persona(process: &Process, frame: &mut TrapFrame) -> bool {
    // persona(operation, flags, kpersona_info *info, uid_t *id, size_t *idlen, char *path)
    let op = frame.arguments[0] as u32;
    let info_ptr = frame.arguments[2];
    let id_ptr = frame.arguments[3];
    let idlen_ptr = frame.arguments[4];

    let mut about_pid = process.pid;
    if op == 6 && id_ptr != 0 {
        let mut buf = [0u8; 4];
        if copy_in_bytes(process, id_ptr, &mut buf).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        about_pid = u32::from_le_bytes(buf);
    } else if op == 10 && id_ptr != 0 {
        let mut buf = [0u8; 4];
        if copy_in_bytes(process, id_ptr + 20, &mut buf).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        about_pid = u32::from_le_bytes(buf);
    }
    let current_persona = persona_of_pid(about_pid);

    // Identity is loaded after kernel creation. tvOS usermanagerd allocates
    // all personas itself, including the system persona.
    let mut state = kernel().personas.lock().unwrap_or_else(|e| e.into_inner());
    let table = state.get_or_insert_with(|| {
        if super::sysctl::tv_guest().is_some() {
            PersonaState { next_id: 0, entries: Vec::new() }
        } else {
            PersonaState::default()
        }
    });
    #[cfg(unix)]
    sync_personas_from_ipc(table);
    // watchOS launchd spawns daemons without an explicit persona, yet system
    // daemons (containermanagerd, lsd, backboardd, pkd, bluetoothd) query the
    // caller's persona and abort on ESRCH. 
    if super::sysctl::is_watchos()
        && !table.entries.iter().any(|e| persona_id_of(e) == PERSONA_SYSTEM_ID)
    {
        table
            .entries
            .push(make_persona_record(PERSONA_SYSTEM_ID, 4, 0, "system"));
    }
    match op {
        1 | 2 => {
            // PERSONA_OP_ALLOC / PALLOC
            if info_ptr == 0 || table.entries.len() >= 64 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let mut info = [0u8; PERSONA_INFO_SIZE];
            if copy_in_bytes(process, info_ptr, &mut info).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let mut id = u32::from_le_bytes(info[4..8].try_into().unwrap());
            if id == 0 || id == u32::MAX {
                id = 1000 + table.next_id;
                table.next_id += 1;
            }
            info[4..8].copy_from_slice(&id.to_le_bytes());
            table.entries.push(info);
            #[cfg(unix)]
            persist_personas_to_ipc(table);
            if id_ptr != 0 && copy_out_bytes(process, id_ptr, &id.to_le_bytes()).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        3 => {
            // PERSONA_OP_DEALLOC
            let mut id_buf = [0u8; 4];
            if id_ptr != 0 && copy_in_bytes(process, id_ptr, &mut id_buf).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let id = u32::from_le_bytes(id_buf);
            if let Some(pos) = table.entries.iter().position(|e| persona_id_of(e) == id) {
                table.entries.remove(pos);
                #[cfg(unix)]
                persist_personas_to_ipc(table);
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        4 | 6 | 10 => {
            // GET / PIDINFO / PIDINFO_AUDIT
            if let Some(rec) = table
                .entries
                .iter()
                .find(|e| persona_id_of(e) == current_persona)
            {
                if op == 4 && id_ptr != 0 {
                    if copy_out_bytes(process, id_ptr, &current_persona.to_le_bytes()).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                } else if op != 4 && info_ptr != 0 && copy_out_bytes(process, info_ptr, rec).is_err()
                {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        5 => {
            // INFO
            let mut id = 0u32;
            if id_ptr != 0 {
                let mut buf = [0u8; 4];
                if copy_in_bytes(process, id_ptr, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                id = u32::from_le_bytes(buf);
            }
            if id == 0 {
                id = current_persona;
            }
            if let Some(rec) = table.entries.iter().find(|e| persona_id_of(e) == id) {
                if info_ptr != 0 && copy_out_bytes(process, info_ptr, rec).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        7 | 9 => {
            // FIND / FIND_BY_TYPE
            let mut want_type = -1i32;
            if op == 9 && info_ptr != 0 {
                let mut buf = [0u8; 4];
                if copy_in_bytes(process, info_ptr + 8, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                want_type = i32::from_le_bytes(buf);
            }
            let mut cap = 0u64;
            if idlen_ptr != 0 {
                let mut buf = [0u8; 8];
                if copy_in_bytes(process, idlen_ptr, &mut buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                cap = u64::from_le_bytes(buf);
            }
            let mut found = 0u64;
            for rec in &table.entries {
                if op == 9 && persona_type_of(rec) != want_type {
                    continue;
                }
                if id_ptr != 0 && found < cap {
                    let pid_val = persona_id_of(rec);
                    if copy_out_bytes(process, id_ptr + found * 4, &pid_val.to_le_bytes()).is_err()
                    {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                }
                found += 1;
            }
            if idlen_ptr != 0 && copy_out_bytes(process, idlen_ptr, &found.to_le_bytes()).is_err()
            {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        _ => process.complete_bsd_errno(frame, Errno::Enotsup),
    }
}

pub fn dispatch_audit(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    let write_audit_addr = |s: &AuditSession, dst: &mut [u8]| {
        dst.fill(0);
        let len = dst.len();
        if len >= 4 {
            dst[0..4].copy_from_slice(&s.auid.to_le_bytes());
        }
        if len >= 12 {
            dst[4..8].copy_from_slice(&s.mask_s.to_le_bytes());
            dst[8..12].copy_from_slice(&s.mask_f.to_le_bytes());
        }
        if len >= 36 {
            dst[12..36].copy_from_slice(&s.termid);
        }
        if len >= 40 {
            dst[36..40].copy_from_slice(&s.asid.to_le_bytes());
        }
        if len >= 48 {
            dst[40..48].copy_from_slice(&s.flags.to_le_bytes());
        }
    };

    match syscall_num {
        351 => {
            // auditon(cmd, data, length)
            let cmd = frame.arguments[0] as i32;
            let data_ptr = frame.arguments[1];
            let len = (frame.arguments[2] as usize).min(256);
            let mut audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
            let my_asid = asid_of_pid(process.pid);
            match cmd {
                32 => {
                    // A_GETSINFO_ADDR
                    if data_ptr == 0 || len < 48 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = vec![0u8; len];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let req = i32::from_le_bytes(buf[36..40].try_into().unwrap());
                    let target = if req != 0 { req } else { my_asid };
                    let Some(s) = audits.sessions.get(&target) else {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    };
                    write_audit_addr(s, &mut buf);
                    if copy_out_bytes(process, data_ptr, &buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                39 => {
                    // A_GETSFLAGS
                    if data_ptr == 0 || len < 8 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let fl = audits.sessions.get(&my_asid).map(|s| s.flags).unwrap_or(0);
                    if copy_out_bytes(process, data_ptr, &fl.to_le_bytes()).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                40 => {
                    // A_SETSFLAGS
                    if data_ptr == 0 || len < 8 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = [0u8; 8];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let fl = u64::from_le_bytes(buf);
                    let entry = audits.sessions.entry(my_asid).or_insert(AuditSession {
                        asid: my_asid,
                        auid: -1,
                        mask_s: 0,
                        mask_f: 0,
                        termid: [0u8; 24],
                        flags: 0,
                    });
                    entry.flags = fl;
                    process.complete_bsd_ok(frame, 0)
                }
                28 => {
                    // A_GETPINFO_ADDR
                    if data_ptr == 0 || len < 44 {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    }
                    let mut buf = vec![0u8; len];
                    if copy_in_bytes(process, data_ptr, &mut buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    let pid = u32::from_le_bytes(buf[0..4].try_into().unwrap());
                    let id = asid_of_pid(pid);
                    let Some(s) = audits.sessions.get(&id) else {
                        return process.complete_bsd_errno(frame, Errno::Einval);
                    };
                    write_audit_addr(s, &mut buf[4..]);
                    if copy_out_bytes(process, data_ptr, &buf).is_err() {
                        return process.complete_bsd_errno(frame, Errno::Efault);
                    }
                    process.complete_bsd_ok(frame, 0)
                }
                _ => process.complete_bsd_ok(frame, 0),
            }
        }
        357 => {
            // getaudit_addr(auditinfo_addr_t *, int length)
            let ptr = frame.arguments[0];
            let len = (frame.arguments[1] as usize).min(256);
            if ptr != 0 && len > 0 {
                let audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
                let my_asid = asid_of_pid(process.pid);
                let mut buf = vec![0u8; len];
                if let Some(s) = audits.sessions.get(&my_asid) {
                    write_audit_addr(s, &mut buf);
                } else if len >= 40 {
                    buf[36..40].copy_from_slice(&my_asid.to_le_bytes());
                }
                if copy_out_bytes(process, ptr, &buf).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
            }
            process.complete_bsd_ok(frame, 0)
        }
        358 => {
            // setaudit_addr(const auditinfo_addr_t *, int length)
            let ptr = frame.arguments[0];
            let len = frame.arguments[1] as usize;
            if ptr == 0 || len < 48 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let mut src = [0u8; 48];
            if copy_in_bytes(process, ptr, &mut src).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let auid = i32::from_le_bytes(src[0..4].try_into().unwrap());
            let ms = u32::from_le_bytes(src[4..8].try_into().unwrap());
            let mf = u32::from_le_bytes(src[8..12].try_into().unwrap());
            let req_asid = i32::from_le_bytes(src[36..40].try_into().unwrap());
            let flags = u64::from_le_bytes(src[40..48].try_into().unwrap());
            let mut termid = [0u8; 24];
            termid.copy_from_slice(&src[12..36]);

            let new_asid = {
                let mut audits = kernel().audits.lock().unwrap_or_else(|e| e.into_inner());
                let assigned = if req_asid == -1 {
                    let v = audits.next_asid;
                    audits.next_asid += 1;
                    v
                } else if req_asid == 0 {
                    asid_of_pid(process.pid)
                } else {
                    req_asid
                };
                audits.sessions.insert(
                    assigned,
                    AuditSession {
                        asid: assigned,
                        auid,
                        mask_s: ms,
                        mask_f: mf,
                        termid,
                        flags,
                    },
                );
                assigned
            };
            let mut t = kernel()
                .proc_table
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(e) = t.procs.get_mut(&process.pid) {
                e.asid = new_asid;
            }
            process.complete_bsd_ok(frame, 0)
        }
        428 => {
            // audit_session_self() -> mach_port_name_t
            let port = process.ports.construct_send().unwrap_or(0);
            process.complete_bsd_ok(frame, u64::from(port))
        }
        429 => {
            // audit_session_join(port) -> au_asid_t
            process.complete_bsd_ok(frame, asid_of_pid(process.pid) as u64)
        }
        432 => {
            // audit_session_port(asid, port_out*)
            let out_ptr = frame.arguments[1];
            if out_ptr == 0 {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            let port = process.ports.construct_send().unwrap_or(0);
            if copy_out_bytes(process, out_ptr, &port.to_le_bytes()).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            process.complete_bsd_ok(frame, 0)
        }
        _ => process.complete_bsd_errno(frame, Errno::Enotsup),
    }
}

pub(crate) fn suspend_resume(target_pid: u32, suspend: bool) -> Result<(), Errno> {
    let k = kernel();
    let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = t.procs.get_mut(&target_pid) else {
        return Err(Errno::Esrch);
    };
    if entry.exited {
        return Err(Errno::Esrch);
    }
    if suspend {
        entry.suspend_count = entry.suspend_count.saturating_add(1);
    } else if entry.suspend_count > 0 {
        entry.suspend_count -= 1;
        if entry.suspend_count == 0 {
            k.proc_cv.notify_all();
        }
    }
    Ok(())
}

pub fn dispatch_pid_suspend_resume(process: &Process, frame: &mut TrapFrame, suspend: bool) -> bool {
    let target_pid = frame.arguments[0] as u32;
    match suspend_resume(target_pid, suspend) {
        Ok(()) => process.complete_bsd_ok(frame, 0),
        Err(e) => process.complete_bsd_errno(frame, e),
    }
}

pub fn dispatch_session_pgrp(process: &Process, frame: &mut TrapFrame, syscall_num: i32) -> bool {
    let mut t = kernel()
        .proc_table
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    match syscall_num {
        147 => {
            // setsid()
            let entry = t.procs.entry(process.pid).or_insert_with(|| {
                VpmProcEntry::new(process.pid, process.parent_pid, VpmCred::mobile(), "guest")
            });
            entry.sid = process.pid;
            entry.pgid = process.pid;
            process.complete_bsd_ok(frame, u64::from(process.pid))
        }
        310 => {
            // getsid(pid)
            let req = frame.arguments[0] as i32;
            if req < 0 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let target = if req == 0 { process.pid } else { req as u32 };
            if let Some(e) = t.procs.get(&target).filter(|e| !e.exited) {
                process.complete_bsd_ok(frame, u64::from(e.sid.max(1)))
            } else if target == process.pid {
                process.complete_bsd_ok(frame, u64::from(process.pid))
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        81 | 151 => {
            // getpgrp() / getpgid(pid)
            let target = if syscall_num == 81 || frame.arguments[0] == 0 {
                process.pid
            } else {
                frame.arguments[0] as u32
            };
            if let Some(e) = t.procs.get(&target).filter(|e| !e.exited) {
                process.complete_bsd_ok(frame, u64::from(e.pgid.max(1)))
            } else if target == process.pid {
                process.complete_bsd_ok(frame, u64::from(process.pid))
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        82 => {
            // setpgid(pid, pgid)
            let req_pid = frame.arguments[0] as i32;
            let req_pgid = frame.arguments[1] as i32;
            if req_pid < 0 || req_pgid < 0 {
                return process.complete_bsd_errno(frame, Errno::Einval);
            }
            let target = if req_pid == 0 {
                process.pid
            } else {
                req_pid as u32
            };
            let new_pgid = if req_pgid == 0 {
                target
            } else {
                req_pgid as u32
            };
            if let Some(e) = t.procs.get_mut(&target).filter(|e| !e.exited) {
                e.pgid = new_pgid;
                process.complete_bsd_ok(frame, 0)
            } else if target == process.pid {
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            }
        }
        _ => process.complete_bsd_errno(frame, Errno::Einval),
    }
}

pub fn dispatch_coalition(process: &Process, frame: &mut TrapFrame) -> bool {
    // coalition(operation, uint64_t *cid, flags)
    let op = frame.arguments[0];
    let cid_ptr = frame.arguments[1];
    if op == 1 && cid_ptr != 0 {
        let id = kernel().next_coalition.fetch_add(1, Ordering::Relaxed);
        if copy_out_bytes(process, cid_ptr, &id.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn alloc_sandbox_extension_handle() -> i64 {
    kernel().next_sandbox_ext.fetch_add(1, Ordering::Relaxed) as i64
}

pub fn dispatch_gethostuuid(process: &Process, frame: &mut TrapFrame) -> bool {
    const UUID: [u8; 16] = [
        0x6B, 0x0E, 0x3C, 0x9A, 0x1D, 0x27, 0x4F, 0x2A, 0x9C, 0x11, 0xD2, 0x7A, 0x00, 0x00, 0x00,
        0x01,
    ];
    if copy_out_bytes(process, frame.arguments[0], &UUID).is_err() {
        return process.complete_bsd_errno(frame, Errno::Efault);
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_memorystatus_get_level(process: &Process, frame: &mut TrapFrame) -> bool {
    let ptr = frame.arguments[0];
    if ptr != 0 {
        let level: i32 = super::sysctl::host_memory_pressure_snapshot().memorystatus_level;
        if copy_out_bytes(process, ptr, &level.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_csrctl(process: &Process, frame: &mut TrapFrame) -> bool {
    let op = frame.arguments[0];
    let out_ptr = frame.arguments[1];
    let size = frame.arguments[2];
    if op == 1 && out_ptr != 0 && size >= 4 {
        if copy_out_bytes(process, out_ptr, &0u32.to_le_bytes()).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
        process.complete_bsd_ok(frame, 0)
    } else {
        process.complete_bsd_errno(frame, Errno::Eperm)
    }
}

pub fn dispatch_fsctl(process: &Process, frame: &mut TrapFrame) -> bool {
    let req = frame.arguments[1] as u32;
    let data_ptr = frame.arguments[2];
    let len = ((req >> 16) & 0x1fff) as usize;
    if (req & 0x4000_0000) != 0 && data_ptr != 0 && len > 0 {
        let zeros = vec![0u8; len];
        if copy_out_bytes(process, data_ptr, &zeros).is_err() {
            return process.complete_bsd_errno(frame, Errno::Efault);
        }
    }
    process.complete_bsd_ok(frame, 0)
}

pub fn dispatch_exit(process: &Process, frame: &mut TrapFrame) -> bool {
    let exit_code = (frame.arguments[0] as i32) & 0xff;
    mark_process_exited(process.pid, exit_code << 8);
    process.stopping.store(true, Ordering::Release);
    // Returning `false` instructs the native trap dispatcher to unwind the virtual
    // process root thread cleanly (`guest-exit`) WITHOUT terminating the HarmonyOS host PID!
    process.complete_bsd_ok(frame, 0);
    false
}

pub fn dispatch_terminate_with_payload(
    process: &Process,
    frame: &mut TrapFrame,
    is_abort: bool,
) -> bool {
    if !is_abort {
        let target_pid = frame.arguments[0] as u32;
        let ns = frame.arguments[1];
        let code = frame.arguments[2];
        let str_ptr = frame.arguments[5];
        let mut reason = String::new();
        if str_ptr != 0 {
            if let Some(read) = process.copy_in {
                let mut buf = [0u8; 256];
                if unsafe { read(process.host_context, str_ptr, buf.as_mut_ptr(), buf.len()) } == 0
                {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    reason = String::from_utf8_lossy(&buf[..end]).into_owned();
                }
            }
        }
        if target_pid != 0 && target_pid != process.pid {
            let target_exe = {
                let t = kernel()
                    .proc_table
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                t.procs
                    .get(&target_pid)
                    .map(|e| e.executable.clone())
                    .unwrap_or_default()
            };
            let is_boot_ui_helper = target_exe.contains("WidgetRenderer")
                || target_exe.contains("PosterBoard")
                || target_exe.contains("MercuryPoster")
                || target_exe.contains("CollectionsPoster")
                || target_exe.contains("DockFolderViewService")
                || target_exe.contains("Spotlight");
            let is_watchdog = code == 0x8bad_f00d || reason.contains("scene-create") || reason.contains("watchdog");
            if is_boot_ui_helper && is_watchdog {
                super::xpc::console_line(
                    process,
                    format_args!(
                        "SimTerminateWithPayload SUPPRESSED: caller={} target={}({}) ns=0x{ns:x} code=0x{code:x} reason={reason:?}",
                        process.pid, target_pid, target_exe
                    ),
                );
                return process.complete_bsd_ok(frame, 0);
            }
            super::xpc::console_line(
                process,
                format_args!(
                    "SimTerminateWithPayload: caller={} target={}({}) ns=0x{ns:x} code=0x{code:x} reason={reason:?}",
                    process.pid, target_pid, target_exe
                ),
            );
            notify_c_kill(target_pid, 9);
            mark_process_exited(target_pid, 9); // SIGKILL
            return process.complete_bsd_ok(frame, 0);
        }
    }
    if is_abort {
        let ns = frame.arguments[0];
        let code = frame.arguments[1];
        let str_ptr = frame.arguments[4];
        let mut reason = String::new();
        if str_ptr != 0 {
            if let Some(read) = process.copy_in {
                let mut buf = [0u8; 768];
                if unsafe { read(process.host_context, str_ptr, buf.as_mut_ptr(), buf.len()) } == 0
                {
                    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
                    reason = String::from_utf8_lossy(&buf[..end]).into_owned();
                }
            }
        }
        super::xpc::console_line(
            process,
            format_args!(
                "SimAbortWithPayload: pid={} ns=0x{ns:x} code=0x{code:x} len={}",
                process.pid,
                reason.len()
            ),
        );
        let bytes = reason.as_bytes();
        for (idx, chunk) in bytes.chunks(140).enumerate() {
            let text = String::from_utf8_lossy(chunk);
            super::xpc::console_line(
                process,
                format_args!("SimAbortWithPayload[{idx}]: {text:?}"),
            );
        }
    }
    mark_process_exited(process.pid, 6); // SIGABRT
    process.stopping.store(true, Ordering::Release);
    process.complete_bsd_ok(frame, 0);
    false
}

// ============================================================================
// Full XNU `posix_spawn(244)`, `execve(59)`, `wait4(7)`, and `kill(37)`
// ============================================================================

pub fn dispatch_posix_spawn(process: &Process, frame: &mut TrapFrame) -> bool {
    let pid_ptr = frame.arguments[0];
    let path_ptr = frame.arguments[1];
    let adesc_ptr = frame.arguments[2];
    let argv_ptr = frame.arguments[3];
    let envp_ptr = frame.arguments[4];

    let full_spawner = {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        t.full_spawner.clone()
    };

    // If no full VPM simulator spawner is registered, delegate to the existing
    // standalone daemon / PTY shell spawner so per-app mode works identically.
    let Some(spawner) = full_spawner else {
        return super::pty::posix_spawn(process, frame);
    };

    let Ok(gpath) = copy_in_cstring(process, path_ptr, 1024) else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };
    let argv = match copy_in_string_array(process, argv_ptr, 512) {
        Ok(v) if !v.is_empty() => v,
        Ok(_) => vec![gpath.clone()],
        Err(e) => return process.complete_bsd_errno(frame, e),
    };
    let mut envp = match copy_in_string_array(process, envp_ptr, 512) {
        Ok(v) => v,
        Err(e) => return process.complete_bsd_errno(frame, e),
    };
    for required in [
        "CA_DISABLE_PRECOMPILED_PIPELINES=1",
        "CA_DISABLE_COMPRESSED_CG_IMAGES=1",
        "CA_DISABLE_COMPUTE_BLUR=1",
        "CA_DISABLE_BACKDROP_COMPUTE=1",
        "CA_DISABLE_COMPUTE_COPY_BASE_MIP=1",
        "CA_DISABLE_COMPUTE_DOWNSAMPLE_BLUR=1",
        "CA_VIBRANT_CLAMP_LIMIT=1",
        "RB_DISABLE_GPU=1",
    ] {
        let key = required.split('=').next().unwrap_or(required);
        let prefix = format!("{key}=");
        if !envp.iter().any(|e| e.starts_with(&prefix)) {
            envp.push(required.to_string());
        }
    }

    if gpath == "/usr/sbin/bluetoothd" {
        const BT_KEY: &str = "BT_HCI_TRANSPORT=";
        if !envp.iter().any(|e| e.starts_with(BT_KEY)) {
            envp.push(super::devices::bluetooth::hci::BT_TRANSPORT_ENV.to_string());
        }
    }

    let mut flags: u16 = 0;
    let mut spawn_pgroup: i32 = 0;
    let mut have_persona = false;
    let mut persona_info = [0u32; 4];
    let mut spawn_sandbox = false;
    let mut spawn_container = String::new();
    let mut explicit_bootstrap = false;
    let inherited_bootstrap_gid: Option<GlobalPortId> = {
        let parent_boot = process.bootstrap_port.load(Ordering::Acquire);
        if parent_boot != 0 {
            process.mach_hub.export_port_for_spawn(process, parent_boot)
        } else {
            None
        }
    };
    let mut bootstrap_gid: Option<GlobalPortId> = inherited_bootstrap_gid;
    let mut registered_gids: [Option<GlobalPortId>; 3] = [None, None, None];
    for (idx, slot) in registered_gids.iter_mut().enumerate() {
        let cur_reg = process.registered_ports[idx].load(Ordering::Acquire);
        if cur_reg != 0 {
            *slot = process.mach_hub.export_port_for_spawn(process, cur_reg);
        }
    }
    let mut file_actions = Vec::new();

    if adesc_ptr != 0 {
        let mut desc_bytes = [0u8; 96];
        if copy_in_bytes(process, adesc_ptr, &mut desc_bytes).is_ok() {
            let read_u64 =
                |idx: usize| u64::from_le_bytes(desc_bytes[idx * 8..idx * 8 + 8].try_into().unwrap());
            let attr_ptr = read_u64(1);
            let fa_ptr = read_u64(3);
            let pa_ptr = read_u64(5);
            let mac_size = read_u64(6);
            let mac_ptr = read_u64(7);
            let persona_size = read_u64(10);
            let persona_ptr = read_u64(11);

            if attr_ptr != 0 {
                let mut attr_buf = [0u8; 16];
                if copy_in_bytes(process, attr_ptr, &mut attr_buf).is_ok() {
                    flags = u16::from_le_bytes([attr_buf[0], attr_buf[1]]);
                    spawn_pgroup = i32::from_le_bytes(attr_buf[12..16].try_into().unwrap());
                }
            }

            if persona_size >= 16 && persona_ptr != 0 {
                let mut pbuf = [0u8; 16];
                if copy_in_bytes(process, persona_ptr, &mut pbuf).is_ok() {
                    for i in 0..4 {
                        persona_info[i] = u32::from_le_bytes(pbuf[i * 4..i * 4 + 4].try_into().unwrap());
                    }
                    have_persona = true;
                }
            }

            if mac_size >= 8 && mac_ptr != 0 {
                let mut mhdr = [0u8; 8];
                if copy_in_bytes(process, mac_ptr, &mut mhdr).is_ok() {
                    let count = i32::from_le_bytes(mhdr[4..8].try_into().unwrap()).clamp(0, 16) as u64;
                    for i in 0..count {
                        let ent_addr = mac_ptr + 8 + i * 144;
                        if 8 + (i + 1) * 144 > mac_size {
                            break;
                        }
                        let mut ent = [0u8; 144];
                        if copy_in_bytes(process, ent_addr, &mut ent).is_ok()
                            && ent.starts_with(b"Sandbox\0")
                        {
                            spawn_sandbox = true;
                            let sdata = u64::from_le_bytes(ent[128..136].try_into().unwrap());
                            let slen = u64::from_le_bytes(ent[136..144].try_into().unwrap());
                            if sdata != 0 && slen > 0x50 {
                                if let Ok(cstr) = copy_in_cstring(process, sdata + 0x50, 512) {
                                    if cstr.starts_with('/') {
                                        spawn_container = cstr;
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if pa_ptr != 0 {
                let mut pahdr = [0u8; 8];
                if copy_in_bytes(process, pa_ptr, &mut pahdr).is_ok() {
                    let count =
                        i32::from_le_bytes(pahdr[4..8].try_into().unwrap()).clamp(0, 4096) as u64;
                    for i in 0..count {
                        let mut act = [0u8; 24];
                        if copy_in_bytes(process, pa_ptr + 8 + i * 24, &mut act).is_err() {
                            break;
                        }
                        let ptype = i32::from_le_bytes(act[0..4].try_into().unwrap());
                        let port = u32::from_le_bytes(act[8..12].try_into().unwrap());
                        let which = i32::from_le_bytes(act[20..24].try_into().unwrap());
                        if ptype == 0 && which == 4 {
                            // PSPA_SPECIAL + TASK_BOOTSTRAP_PORT (4)
                            explicit_bootstrap = true;
                            let exported = if port == 0 {
                                None
                            } else {
                                process.mach_hub.export_port_for_spawn(process, port)
                            };
                            if process.pid == 1 && exported.is_some() && default_bootstrap_gid().is_none() {
                                set_default_bootstrap_gid(exported);
                                #[cfg(unix)]
                                if let Some(transport) = crate::mach_hub::ipc_transport() {
                                    let _ = transport.register_service(
                                        1,
                                        "com.apple.xpc.launchd.bootstrap",
                                        &format!("port:{port:#x}"),
                                    );
                                }
                                if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
                                    eprintln!(
                                        "[vpm_proc] pid=1 exported default_bootstrap_gid port={port:#x} gid={exported:?}"
                                    );
                                }
                            }
                            bootstrap_gid = exported
                                .or(inherited_bootstrap_gid)
                                .or_else(default_bootstrap_gid);
                        } else if ptype == 4 && (0..3).contains(&which) {
                            // PSPA_REGISTERED_PORTS
                            registered_gids[which as usize] = if port == 0 {
                                None
                            } else {
                                process.mach_hub.export_port_for_spawn(process, port)
                            };
                        }
                    }
                }
            }

            if fa_ptr != 0 {
                let mut fahdr = [0u8; 8];
                if copy_in_bytes(process, fa_ptr, &mut fahdr).is_ok() {
                    let count = i32::from_le_bytes(fahdr[4..8].try_into().unwrap()).clamp(0, 64) as u64;
                    for i in 0..count {
                        let act_addr = fa_ptr + 8 + i * 1040;
                        let mut head = [0u8; 16];
                        if copy_in_bytes(process, act_addr, &mut head).is_err() {
                            break;
                        }
                        let ftype = i32::from_le_bytes(head[0..4].try_into().unwrap());
                        let fd = i32::from_le_bytes(head[4..8].try_into().unwrap());
                        match ftype {
                            0 => {
                                let oflag = i32::from_le_bytes(head[8..12].try_into().unwrap());
                                let mode = u16::from_le_bytes([head[12], head[13]]);
                                if let Ok(p) = copy_in_cstring(process, act_addr + 14, 1024) {
                                    file_actions.push(VpmSpawnFileAction {
                                        kind: VpmFileActionKind::Open {
                                            fd,
                                            oflag,
                                            mode,
                                            path: p,
                                        },
                                    });
                                }
                            }
                            1 => file_actions.push(VpmSpawnFileAction {
                                kind: VpmFileActionKind::Close { fd },
                            }),
                            2 => {
                                let new_fd = i32::from_le_bytes(head[8..12].try_into().unwrap());
                                file_actions.push(VpmSpawnFileAction {
                                    kind: VpmFileActionKind::Dup2 { fd, new_fd },
                                });
                            }
                            3 => {
                                file_actions.push(VpmSpawnFileAction {
                                    kind: VpmFileActionKind::Inherit { fd },
                                });
                            }
                            4 => {
                                let new_fd = i32::from_le_bytes(head[8..12].try_into().unwrap());
                                file_actions.push(VpmSpawnFileAction {
                                    kind: VpmFileActionKind::FileportDup2 {
                                        fileport: fd as u32,
                                        new_fd,
                                    },
                                });
                            }
                            5 => {
                                if let Ok(p) = copy_in_cstring(process, act_addr + 8, 1024) {
                                    file_actions.push(VpmSpawnFileAction {
                                        kind: VpmFileActionKind::Chdir { path: p },
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    if spawn_container.is_empty() {
        for kv in &envp {
            if let Some(val) = kv
                .strip_prefix("CFFIXED_USER_HOME=")
                .or_else(|| kv.strip_prefix("HOME="))
            {
                if val.starts_with("/private/var/mobile/Containers/Data/")
                    || val.starts_with("/var/mobile/Containers/Data/")
                    || val.starts_with("/private/var/containers/Data/")
                {
                    spawn_container = val.to_string();
                    break;
                }
            }
        }
    }

    // If the child inherits its parent's bootstrap port (when no explicit PSPA_SPECIAL was given),
    // export the parent's `bootstrap_port` so the child talks to `launchd`!
    if !explicit_bootstrap && bootstrap_gid.is_none() {
        bootstrap_gid = default_bootstrap_gid();
    }
    if process.pid == 1 && bootstrap_gid.is_some() {
        #[cfg(unix)]
        if let Some(transport) = crate::mach_hub::ipc_transport() {
            let _ = transport.register_service(
                1,
                "com.apple.xpc.launchd.bootstrap",
                &format!("gid:{bootstrap_gid:?}"),
            );
        }
    }

    let setexec = (flags & POSIX_SPAWN_SETEXEC) != 0;
    let start_suspended = (flags & POSIX_SPAWN_START_SUSPENDED) != 0;
    let cloexec_default = (flags & POSIX_SPAWN_CLOEXEC_DEFAULT) != 0;
    let (staged_fds, deferred_file_ops) =
        prepare_spawn_file_state(process, setexec, cloexec_default, &file_actions);

    let spec = {
        let k = kernel();
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        let parent_snap = t
            .procs
            .get(&process.pid)
            .cloned()
            .unwrap_or_else(|| {
                let c = if process.pid == 1 {
                    VpmCred::root()
                } else {
                    VpmCred::mobile()
                };
                VpmProcEntry::new(process.pid, process.parent_pid, c, "launchd")
            });

        let mut child_cred = parent_snap.cred;
        let mut child_persona = parent_snap.persona;
        if have_persona {
            child_persona = persona_info[0];
            if (persona_info[1] & 0x1_0000) != 0 {
                child_cred.ruid = persona_info[2];
                child_cred.euid = persona_info[2];
                child_cred.svuid = persona_info[2];
            }
            if (persona_info[1] & 0x2_0000) != 0 {
                child_cred.rgid = persona_info[3];
                child_cred.egid = persona_info[3];
                child_cred.svgid = persona_info[3];
            }
        }
        let child_container = if !spawn_container.is_empty() {
            spawn_container
        } else {
            parent_snap.container.clone()
        };

        let target_pid = if setexec {
            let entry = t
                .procs
                .entry(process.pid)
                .or_insert_with(|| parent_snap.clone());
            entry.executable = gpath.clone();
            set_comm_bytes(&mut entry.comm, &gpath);
            entry.cred = child_cred;
            entry.persona = child_persona;
            entry.sandboxed |= spawn_sandbox;
            entry.container = child_container.clone();
            entry.exec_count = entry.exec_count.wrapping_add(1);
            // Match XNU in-place exec behavior: `xpcproxy` was already resumed
            // by `launchd` before calling `posix_spawn(POSIX_SPAWN_SETEXEC)`, so an
            // in-place image replacement must enter `dyld` directly without re-parking.
            entry.suspend_count = 0;
            if (flags & POSIX_SPAWN_SETSID) != 0 {
                entry.sid = process.pid;
                entry.pgid = process.pid;
            } else if (flags & POSIX_SPAWN_SETPGROUP) != 0 {
                entry.pgid = if spawn_pgroup == 0 {
                    process.pid
                } else {
                    spawn_pgroup as u32
                };
            }
            entry.pending_bootstrap_port = bootstrap_gid;
            entry.pending_registered_ports = registered_gids;
            process.pid
        } else {
            let allocated_pid = t.next_pid;
            t.next_pid += 1;
            if let Some(p_entry) = t.procs.get_mut(&process.pid) {
                p_entry.fork_count = p_entry.fork_count.wrapping_add(1);
            }
            let mut child_entry =
                VpmProcEntry::new(allocated_pid, process.pid, child_cred, &gpath);
            child_entry.pgid = if (flags & POSIX_SPAWN_SETSID) != 0 {
                allocated_pid
            } else if (flags & POSIX_SPAWN_SETPGROUP) != 0 {
                if spawn_pgroup == 0 {
                    allocated_pid
                } else {
                    spawn_pgroup as u32
                }
            } else {
                parent_snap.pgid
            };
            child_entry.sid = if (flags & POSIX_SPAWN_SETSID) != 0 {
                allocated_pid
            } else {
                parent_snap.sid
            };
            child_entry.persona = child_persona;
            child_entry.asid = parent_snap.asid;
            child_entry.sandboxed = parent_snap.sandboxed || spawn_sandbox;
            child_entry.container = child_container.clone();
            child_entry.suspend_count = u32::from(start_suspended);
            child_entry.pending_bootstrap_port = bootstrap_gid;
            child_entry.pending_registered_ports = registered_gids;
            t.procs.insert(allocated_pid, child_entry);
            allocated_pid
        };

        if setexec {
            t.exec_cloexec.insert(target_pid, cloexec_default);
        }
        if !staged_fds.is_empty() {
            t.pending_fds.insert(target_pid, staged_fds);
        } else {
            t.pending_fds.remove(&target_pid);
        }
        if !deferred_file_ops.is_empty() {
            t.pending_file_ops.insert(target_pid, deferred_file_ops);
        } else {
            t.pending_file_ops.remove(&target_pid);
        }
        k.proc_epoch.fetch_add(1, Ordering::AcqRel);
        k.proc_cv.notify_all();

        VpmSpawnSpec {
            pid: target_pid,
            ppid: if setexec {
                parent_snap.ppid
            } else {
                process.pid
            },
            setexec,
            start_suspended,
            cloexec_default,
            executable: gpath,
            argv,
            envp,
            container: child_container,
            cred: child_cred,
            persona: child_persona,
            bootstrap_port: bootstrap_gid,
            registered_ports: registered_gids,
            file_actions,
        }
    };

    if setexec {
        process.exec_handoff.store(true, Ordering::Release);
    }

    match spawner(&spec) {
        Ok(spawned_pid) => {
            crate::mach_hub::MachHub::global().notify_process_state_change(spec.ppid, false);
            if setexec {
                // Unwind the old `xpcproxy` virtual process thread cleanly so its
                // `HmCacheImage` slot is freed while the new image continues under `spec.pid`.
                process.stopping.store(true, Ordering::Release);
                process.xpc.notify();
                process.complete_bsd_ok(frame, 0);
                false
            } else {
                if pid_ptr != 0
                    && copy_out_bytes(process, pid_ptr, &(spawned_pid as i32).to_le_bytes())
                        .is_err()
                {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
                process.complete_bsd_ok(frame, 0)
            }
        }
        Err(errno_code) => {
            if setexec {
                process.exec_handoff.store(false, Ordering::Release);
            }
            {
                let mut t = kernel()
                    .proc_table
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                t.exec_cloexec.remove(&spec.pid);
                if let Some(fds) = t.pending_fds.remove(&spec.pid) {
                    if let Some(close_cb) = process.close {
                        for item in fds {
                            unsafe {
                                close_cb(process.host_context, item.host_fd);
                            }
                        }
                    }
                }
                t.pending_file_ops.remove(&spec.pid);
                if !setexec {
                    t.procs.remove(&spec.pid);
                }
            }
            process.complete_bsd_err(frame, errno_code)
        }
    }
}

pub fn dispatch_execve(process: &Process, frame: &mut TrapFrame) -> bool {
    let full_spawner = {
        let t = kernel()
            .proc_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        t.full_spawner.clone()
    };
    let Some(spawner) = full_spawner else {
        return process.complete_bsd_errno(frame, Errno::Enosys);
    };
    let Ok(gpath) = copy_in_cstring(process, frame.arguments[0], 1024) else {
        return process.complete_bsd_errno(frame, Errno::Efault);
    };
    let argv = copy_in_string_array(process, frame.arguments[1], 512)
        .unwrap_or_else(|_| vec![gpath.clone()]);
    let envp = copy_in_string_array(process, frame.arguments[2], 512).unwrap_or_default();

    let boot_port = process.bootstrap_port.load(Ordering::Acquire);
    let bootstrap_gid = (boot_port != 0)
        .then(|| process.mach_hub.export_port_for_spawn(process, boot_port))
        .flatten()
        .or_else(default_bootstrap_gid);
    let mut registered_gids = [None, None, None];
    for (idx, slot) in registered_gids.iter_mut().enumerate() {
        let rp = process.registered_ports[idx].load(Ordering::Acquire);
        if rp != 0 {
            *slot = process.mach_hub.export_port_for_spawn(process, rp);
        }
    }

    let spec = {
        let k = kernel();
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        let entry = t.procs.entry(process.pid).or_insert_with(|| {
            VpmProcEntry::new(process.pid, process.parent_pid, VpmCred::mobile(), &gpath)
        });
        entry.executable = gpath.clone();
        set_comm_bytes(&mut entry.comm, &gpath);
        entry.exec_count = entry.exec_count.wrapping_add(1);
        entry.pending_bootstrap_port = bootstrap_gid;
        entry.pending_registered_ports = registered_gids;
        let snap = entry.clone();
        t.exec_cloexec.insert(process.pid, false);
        t.pending_fds.remove(&process.pid);
        t.pending_file_ops.remove(&process.pid);
        k.proc_epoch.fetch_add(1, Ordering::AcqRel);
        k.proc_cv.notify_all();
        VpmSpawnSpec {
            pid: process.pid,
            ppid: snap.ppid,
            setexec: true,
            start_suspended: false,
            cloexec_default: false,
            executable: gpath,
            argv,
            envp,
            container: snap.container,
            cred: snap.cred,
            persona: snap.persona,
            bootstrap_port: bootstrap_gid,
            registered_ports: registered_gids,
            file_actions: Vec::new(),
        }
    };

    process.exec_handoff.store(true, Ordering::Release);
    match spawner(&spec) {
        Ok(_) => {
            crate::mach_hub::MachHub::global().notify_process_state_change(spec.ppid, false);
            process.stopping.store(true, Ordering::Release);
            process.xpc.notify();
            process.complete_bsd_ok(frame, 0);
            false
        }
        Err(err) => {
            process.exec_handoff.store(false, Ordering::Release);
            process.complete_bsd_err(frame, err)
        }
    }
}

pub fn dispatch_wait4(process: &Process, frame: &mut TrapFrame) -> bool {
    const WNOHANG: u32 = 1;
    let target_pid = frame.arguments[0] as i32;
    let status_ptr = frame.arguments[1];
    let options = frame.arguments[2] as u32;
    let rusage_ptr = frame.arguments[3];

    let k = kernel();
    loop {
        let (reaped, has_matching_child) = {
            let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
            let mut any_child = false;
            let mut found: Option<(u32, i32)> = None;
            for entry in t.procs.values() {
                if entry.reaped || entry.ppid != process.pid {
                    continue;
                }
                if target_pid > 0 && entry.pid != target_pid as u32 {
                    continue;
                }
                any_child = true;
                if entry.exited {
                    found = Some((entry.pid, entry.exit_status));
                    break;
                }
            }
            if let Some((cpid, _)) = found {
                t.procs.remove(&cpid);
            }
            (found, any_child)
        };

        if let Some((cpid, st)) = reaped {
            if process.pid == 1 {
                static LAUNCHD_REAP_LOG_COUNT: std::sync::atomic::AtomicU32 =
                    std::sync::atomic::AtomicU32::new(0);
                if LAUNCHD_REAP_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 16 {
                    super::xpc::console_line(
                        process,
                        format_args!("SimLaunchdReap: cpid={cpid} status=0x{st:x}"),
                    );
                }
            }
            if status_ptr != 0 && copy_out_bytes(process, status_ptr, &st.to_le_bytes()).is_err() {
                return process.complete_bsd_errno(frame, Errno::Efault);
            }
            if rusage_ptr != 0 {
                let zeros = [0u8; 144];
                let _ = copy_out_bytes(process, rusage_ptr, &zeros);
            }
            return process.complete_bsd_ok(frame, u64::from(cpid));
        }

        if !has_matching_child {
            // Fall back to PTY shell children if any exist in standalone mode
            return super::pty::wait4(process, frame);
        }

        if (options & WNOHANG) != 0 {
            return process.complete_bsd_ok(frame, 0);
        }
        if process.stopping.load(Ordering::Acquire) {
            return process.complete_bsd_errno(frame, Errno::Eintr);
        }

        let hooks = process.wait_leave.zip(process.wait_enter);
        if let Some((leave, _)) = hooks {
            unsafe { leave() };
        }
        {
            let t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
            let _ = k.proc_cv.wait_timeout(t, std::time::Duration::from_millis(50));
        }
        if let Some((_, enter)) = hooks {
            unsafe { enter() };
        }
    }
}

pub fn dispatch_waitid(process: &Process, frame: &mut TrapFrame) -> bool {
    const P_ALL: u32 = 0;
    const P_PID: u32 = 1;
    const P_PGID: u32 = 2;
    const WNOHANG: u32 = 0x1;
    const WEXITED: u32 = 0x4;
    const WNOWAIT: u32 = 0x20;
    const SIGCHLD: i32 = 20;
    const CLD_EXITED: i32 = 1;
    const CLD_KILLED: i32 = 2;
    const CLD_DUMPED: i32 = 3;

    let idtype = frame.arguments[0] as u32;
    let id = frame.arguments[1] as u32;
    let infop = frame.arguments[2];
    let options = frame.arguments[3] as u32;

    if !matches!(idtype, P_ALL | P_PID | P_PGID) {
        return process.complete_bsd_errno(frame, Errno::Einval);
    }

    let k = kernel();
    loop {
        let (matched, has_matching_child) = {
            let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
            let mut any_child = false;
            let mut found: Option<(u32, u32, i32)> = None;
            for entry in t.procs.values() {
                if entry.reaped || entry.ppid != process.pid {
                    continue;
                }
                let id_ok = match idtype {
                    P_ALL => true,
                    P_PID => entry.pid == id,
                    P_PGID => entry.pgid == id,
                    _ => false,
                };
                if !id_ok {
                    continue;
                }
                any_child = true;
                if (options & WEXITED) != 0 && entry.exited {
                    found = Some((entry.pid, entry.cred.ruid, entry.exit_status));
                    break;
                }
            }
            if let Some((cpid, _, _)) = found {
                if (options & WNOWAIT) == 0 {
                    t.procs.remove(&cpid);
                }
            }
            (found, any_child)
        };

        if let Some((cpid, uid, st)) = matched {
            if process.pid == 1 {
                static LAUNCHD_WAITID_LOG_COUNT: std::sync::atomic::AtomicU32 =
                    std::sync::atomic::AtomicU32::new(0);
                if LAUNCHD_WAITID_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 16 {
                    super::xpc::console_line(
                        process,
                        format_args!(
                            "SimLaunchdReap(waitid): cpid={cpid} status=0x{st:x} opts=0x{options:x}"
                        ),
                    );
                }
            }
            if infop != 0 {
                // Darwin arm64 `siginfo_t` (104 bytes):
                //   0..4:   si_signo (SIGCHLD = 20)
                //   4..8:   si_errno (0)
                //   8..12:  si_code  (CLD_EXITED / CLD_KILLED / CLD_DUMPED)
                //   12..16: si_pid
                //   16..20: si_uid
                //   20..24: si_status (exit code or signal number)
                let mut si = [0u8; 104];
                let sig = st & 0x7f;
                let (si_code, si_status) = if sig == 0 {
                    (CLD_EXITED, (st >> 8) & 0xff)
                } else if (st & 0x80) != 0 {
                    (CLD_DUMPED, sig)
                } else {
                    (CLD_KILLED, sig)
                };
                si[0..4].copy_from_slice(&SIGCHLD.to_le_bytes());
                si[8..12].copy_from_slice(&si_code.to_le_bytes());
                si[12..16].copy_from_slice(&(cpid as i32).to_le_bytes());
                si[16..20].copy_from_slice(&uid.to_le_bytes());
                si[20..24].copy_from_slice(&si_status.to_le_bytes());
                if copy_out_bytes(process, infop, &si).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
            }
            return process.complete_bsd_ok(frame, 0);
        }

        if !has_matching_child {
            return process.complete_bsd_errno(frame, Errno::Echild);
        }

        if (options & WNOHANG) != 0 {
            if infop != 0 {
                let zeros = [0u8; 104];
                if copy_out_bytes(process, infop, &zeros).is_err() {
                    return process.complete_bsd_errno(frame, Errno::Efault);
                }
            }
            return process.complete_bsd_ok(frame, 0);
        }

        if process.stopping.load(Ordering::Acquire) {
            return process.complete_bsd_errno(frame, Errno::Eintr);
        }

        let hooks = process.wait_leave.zip(process.wait_enter);
        if let Some((leave, _)) = hooks {
            unsafe { leave() };
        }
        {
            let t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
            let _ = k.proc_cv.wait_timeout(t, std::time::Duration::from_millis(50));
        }
        if let Some((_, enter)) = hooks {
            unsafe { enter() };
        }
    }
}

pub fn dispatch_kill(process: &Process, frame: &mut TrapFrame) -> bool {
    let gpid = frame.arguments[0] as i32;
    let sig = frame.arguments[1] as i32;
    if gpid > 0 {
        let target = gpid as u32;
        if sig == 19 {
            // Darwin SIGCONT (19) also resumes POSIX_SPAWN_START_SUSPENDED
            let _ = suspend_resume(target, false);
            return process.complete_bsd_ok(frame, 0);
        }
        if sig == 9 || sig == 15 {
            notify_c_kill(target, sig);
            mark_process_exited(target, sig & 0x7f);
            return process.complete_bsd_ok(frame, 0);
        }
        if sig == 0 {
            let exists = pid_exists(target)
                || target == process.pid
                || process.mach_hub.is_process_live(target);
            return if exists {
                process.complete_bsd_ok(frame, 0)
            } else {
                process.complete_bsd_errno(frame, Errno::Esrch)
            };
        }
    }
    super::pty::kill(process, frame)
}

// ============================================================================
// APFS Mount Table (`statfs64` / `getfsstat64`) for Full iOS Simulator Mode
// ============================================================================

pub struct IosMountSpec {
    pub on: &'static str,
    pub fstype: &'static str,
    pub from: &'static str,
    pub flags: u32,
    pub fsid: i32,
}

pub const IOS_MOUNTS: &[IosMountSpec] = &[
    IosMountSpec {
        on: "/",
        fstype: "apfs",
        from: "com.apple.os.update-0000000000000000@/dev/disk0s1s1",
        flags: 0x1 | 0x1000 | 0x4000 | 0x8000 | 0x80_0000 | 0x4000_0000,
        fsid: 0x0100_0001,
    },
    IosMountSpec {
        on: "/dev",
        fstype: "devfs",
        from: "devfs",
        flags: 0x1000 | 0x10_0000,
        fsid: 0x0200_0002,
    },
    IosMountSpec {
        on: "/private/var",
        fstype: "apfs",
        from: "/dev/disk0s1s2",
        flags: 0x8 | 0x10 | 0x1000 | 0x8000 | 0x80_0000,
        fsid: 0x0100_0002,
    },
    IosMountSpec {
        on: "/private/preboot",
        fstype: "apfs",
        from: "/dev/disk0s1s3",
        flags: 0x8 | 0x10 | 0x1000 | 0x8000 | 0x80_0000,
        fsid: 0x0100_0003,
    },
    IosMountSpec {
        on: "/System/Cryptexes/OS",
        fstype: "apfs",
        from: "/dev/disk2s1",
        flags: 0x1 | 0x8 | 0x10 | 0x1000 | 0x8000 | 0x10_0000,
        fsid: 0x0100_0004,
    },
];

pub fn mount_for_guest_path(guest_path: &str) -> &'static IosMountSpec {
    let is_under = |prefix: &str| {
        guest_path == prefix
            || (guest_path.starts_with(prefix)
                && guest_path.as_bytes().get(prefix.len()) == Some(&b'/'))
    };
    let normalized = if is_under("/var")
        || is_under("/tmp")
        || is_under("/Library")
        || is_under("/Users")
    {
        "/private/var"
    } else {
        guest_path
    };
    let mut best = &IOS_MOUNTS[0];
    let mut best_len = 1usize;
    for m in IOS_MOUNTS {
        let n = m.on.len();
        if n > best_len
            && normalized.starts_with(m.on)
            && (normalized.len() == n || normalized.as_bytes().get(n) == Some(&b'/'))
        {
            best = m;
            best_len = n;
        }
    }
    best
}

pub fn fill_statfs64_record(m: &IosMountSpec, out: &mut [u8; 2168]) {
    out.fill(0);
    let bsize: u32 = 4096;
    let iosize: i32 = 1 << 20;
    let blocks: u64 = 33_554_432; // 128 GiB
    let bfree: u64 = 16_777_216;  // 64 GiB free
    let bavail: u64 = 16_777_216;
    let files: u64 = 4_000_000;
    let ffree: u64 = 3_000_000;
    let fstypenum: i32 = if m.fstype == "apfs" { 0x1a } else { 0x13 };

    out[0..4].copy_from_slice(&bsize.to_le_bytes());
    out[4..8].copy_from_slice(&iosize.to_le_bytes());
    out[8..16].copy_from_slice(&blocks.to_le_bytes());
    out[16..24].copy_from_slice(&bfree.to_le_bytes());
    out[24..32].copy_from_slice(&bavail.to_le_bytes());
    out[32..40].copy_from_slice(&files.to_le_bytes());
    out[40..48].copy_from_slice(&ffree.to_le_bytes());
    out[48..52].copy_from_slice(&m.fsid.to_le_bytes());
    out[52..56].copy_from_slice(&fstypenum.to_le_bytes());
    out[60..64].copy_from_slice(&(fstypenum as u32).to_le_bytes());
    out[64..68].copy_from_slice(&m.flags.to_le_bytes());

    let tb = m.fstype.as_bytes();
    out[72..72 + tb.len().min(15)].copy_from_slice(&tb[..tb.len().min(15)]);
    let ob = m.on.as_bytes();
    out[88..88 + ob.len().min(1023)].copy_from_slice(&ob[..ob.len().min(1023)]);
    let fb = m.from.as_bytes();
    out[1112..1112 + fb.len().min(1023)].copy_from_slice(&fb[..fb.len().min(1023)]);
}

// ============================================================================
// C-ABI Exports for Native VPM Simulator Host Launcher
// ============================================================================

#[no_mangle]
pub extern "C" fn hm_vpm_reset_for_boot() {
    reset_for_boot();
}

#[path = "vpm_seed.rs"]
mod vpm_seed;
pub use vpm_seed::seed_simulator_boot_preferences;

/// Prune `LaunchDaemons` entries from `<ios_root>/System/Library/xpc/launchd.plist`
/// whose executable is not present in `ios-system-targets.json` (preserving a full
/// backup at `launchd.plist.orig`) so `launchd` immediately answers
/// `BOOTSTRAP_UNKNOWN_SERVICE` for optional uncompiled helpers (like `logd_helper`)
/// instead of handing out dead-end on-demand Mach ports that stall `logd`/`backboardd`.
///
/// # Safety
/// `ios_root_c` must be a valid NUL-terminated C string or null.
static CAMERA_PROVIDER_ENABLED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn is_camera_provider_enabled() -> bool {
    CAMERA_PROVIDER_ENABLED.load(std::sync::atomic::Ordering::Relaxed)
}

#[no_mangle]
pub unsafe extern "C" fn hm_vpm_prune_uncompiled_launchd_jobs(ios_root_c: *const c_char) -> u32 {
    if ios_root_c.is_null() {
        return 0;
    }
    let Ok(ios_root_str) = CStr::from_ptr(ios_root_c).to_str() else {
        return 0;
    };
    let ios_root = std::path::Path::new(ios_root_str);
    seed_simulator_boot_preferences(ios_root);
    let manifest_path = ios_root.join("System/Library/Caches/harmonios/ios-system-targets.json");
    let xpc_dir = ios_root.join("System/Library/xpc");
    let cache_path = xpc_dir.join("launchd.plist");
    if !manifest_path.is_file() || !cache_path.is_file() {
        return 0;
    }
    let Ok(manifest_raw) = std::fs::read_to_string(&manifest_path) else {
        return 0;
    };
    let Ok(manifest_val) = serde_json::from_str::<serde_json::Value>(&manifest_raw) else {
        return 0;
    };
    let Some(targets_arr) = manifest_val.get("targets").and_then(|v| v.as_array()) else {
        return 0;
    };
    let mut allowed = std::collections::BTreeSet::<String>::new();
    for noop in [
        "/sbin/fsck",
        "/sbin/fsck_apfs",
        "/sbin/mount",
        "/sbin/mount_apfs",
        "/sbin/umount",
        "/sbin/pfctl",
        "/usr/libexec/cc_fips_test",
        "/usr/libexec/dirs_cleaner",
        "/usr/libexec/dirhelper",
    ] {
        allowed.insert(noop.to_string());
    }
    for item in targets_arr {
        if let Some(gp) = item.get("guestPath").and_then(|v| v.as_str()) {
            allowed.insert(gp.to_string());
            if let Some(rest) = gp.strip_prefix("/System/Cryptexes/OS") {
                allowed.insert(rest.to_string());
            } else if gp.starts_with("/System/") || gp.starts_with("/usr/") {
                allowed.insert(format!("/System/Cryptexes/OS{gp}"));
            }
            // On iOS, `/usr/libexec/containermanagerd_system` is a hardlink of
            // `/usr/libexec/containermanagerd` (`--runmode=privileged`); keep
            // `com.apple.containermanagerd.system` whenever `containermanagerd` is built.
            if gp == "/usr/libexec/containermanagerd" {
                allowed.insert("/usr/libexec/containermanagerd_system".to_string());
                allowed.insert("/System/Cryptexes/OS/usr/libexec/containermanagerd_system".to_string());
            }
        }
    }
    let pkd_daemon_ready = [
        "System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon",
        "System/Cryptexes/OS/System/Library/PrivateFrameworks/PlugInKitDaemon.framework/PlugInKitDaemon",
    ]
    .iter()
    .any(|rel| ios_root.join(rel).is_file());
    let (wallpaper_enabled, widgets_enabled) = {
        let cfg_path = ios_root.join("System/Library/Caches/harmonios/features.json");
        let parsed = std::fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        let wp = parsed
            .as_ref()
            .and_then(|v| v.get("wallpaperEnabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let wg = parsed
            .as_ref()
            .and_then(|v| v.get("widgetsEnabled"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        (wp, wg)
    };
    let camera_enabled = ios_root
        .join("System/Library/MediaCapture/ISP.mediacapture")
        .is_file();
    CAMERA_PROVIDER_ENABLED.store(camera_enabled, std::sync::atomic::Ordering::Relaxed);
    let tv_launcher = super::sysctl::tv_guest().map(|guest| guest.launcher());
    let stamp_path = xpc_dir.join(if tv_launcher.is_some() {
        ".launchd.compiled_only_tv1"
    } else {
        ".launchd.compiled_only_v80"
    });
    let cur_cache_len = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
    let mut native_profile = crate::services::profile::enabled_profile_summary();
    if super::sysctl::is_watchos() {
        // Re-prune existing Watch instances from launchd.plist.orig.
        native_profile.push_str(";watch_nfc=off");
    }
    let stamp_expected = format!(
        "targets={};cache_len={};pkd_ready={};assistive=1;wallpaper={};widgets={};camera={};boot_fast=8;native={}\n",
        targets_arr.len(),
        cur_cache_len,
        u8::from(pkd_daemon_ready),
        u8::from(wallpaper_enabled),
        u8::from(widgets_enabled),
        u8::from(camera_enabled),
        native_profile
    );
    if std::fs::read_to_string(&stamp_path)
        .map(|s| s == stamp_expected)
        .unwrap_or(false)
    {
        return 0;
    }
    let orig_path = xpc_dir.join("launchd.plist.orig");
    // If `prepareSimulator` refreshed `launchd.plist` with a larger unpruned copy,
    // refresh `launchd.plist.orig` as well so we prune from the latest firmware cache.
    let orig_len = std::fs::metadata(&orig_path).map(|m| m.len()).unwrap_or(0);
    if !orig_path.is_file() || cur_cache_len > orig_len {
        let _ = std::fs::copy(&cache_path, &orig_path);
    }
    // Re-read from `launchd.plist.orig` when available so updated pruning rules
    // apply cleanly without accumulating stale removals from older stamps.
    let source_path = if orig_path.is_file() {
        &orig_path
    } else {
        &cache_path
    };
    let Ok(val) = plist::Value::from_file(source_path) else {
        return 0;
    };
    let Some(mut doc) = val.into_dictionary() else {
        return 0;
    };
    // hardware drivers absent on non-Apple SoCs, Watch/Vision companion services, always-crashing
    // daemons, telemetry/proactive/Duet schedulers, and non-essential services that cause boot
    // storms and exhaust VPM VA slots. Daemons that live clients retry-loop on or that wallpaper /
    // widgets / Control Center / Settings depend on (`dasd`, `chronod`, `duetexpertd`,
    // `mobileassetd`, `siriactionsd`, `linkd`, `mediaremoted`, `donotdisturbd`,
    // `intelligentroutingd`, `generativeexperiencesd`, `assistantd`, `locationd`, `sharingd`,
    // `liveactivitiesd`, `nanoregistryd`, `videocodecd`, etc.) are intentionally NOT disabled and
    // stay on-demand (or eager in `EAGER_CORE_BOOT_LABELS`).
    const DISABLED_HARDWARE_OR_TELEMETRY_LABELS: &[&str] = &[
        // Absent SEP DRM, IOWatchdog, NVMe panic dump, CoreDevice TCP pairing.
        "com.apple.fairplayd.H2",
        "com.apple.fairplayd.A2",
        "com.apple.watchdogd",
        "com.apple.DumpPanic",
        "com.apple.dt.remotepairingdeviced",
        "com.apple.BlueTool",
        // Apple Watch / Vision / companion sync.
        "com.apple.nanoprefsyncd.2",
        "com.apple.wcd",
        "com.apple.pairedsyncd",
        "com.apple.bulletindistributord",
        "com.apple.brook.brookcompaniond",
        "com.apple.nanophone",
        "com.apple.magicswitchd.companion",
        "com.apple.companioninferenceserviced",
        "com.apple.replicatord",
        "com.apple.nanotimekitcompaniond",
        "com.apple.watchpresenced",
        "com.apple.visioncompaniond",
        // Hearing accessibility (spin-loops without Bluetooth/cloudpaird).
        "com.apple.accessibility.heard",
        // Hardware / firmware / accessory / UWB / NFC / camera ISP updaters.
        "com.apple.iomfb_bics_daemon",
        "com.apple.iomfb_fdr_loader",
        "com.apple.mtmergeprops",
        "com.apple.batterytrapd",
        "com.apple.peakpowermanagerd",
        "com.apple.accessoryupdaterd",
        "com.apple.driverkitd",
        "com.apple.appleh13camerad",
        "com.apple.dietappleh13camerad",
        "com.apple.uarpassetmanagerd",
        "com.apple.uarpd",
        "com.apple.uarphidd",
        "com.apple.uarppersonalizationd",
        "com.apple.usbsmartcardreaderd",
        "com.apple.retimerd",
        "com.apple.ioupsd",
        "com.apple.wifiFirmwareLoader",
        "com.apple.corerepaird",
        "com.apple.sensorkitd",
        "com.apple.SensorKitALSHelper",
        "com.apple.facemetricsd",
        "com.apple.nearbyd",
        "com.apple.wirelessinsightsd",
        "com.apple.accessoryd",
        "com.apple.caraccessoryd",
        "com.apple.dockaccessoryd",
        "com.apple.nfcd",
        "com.apple.ACCHWComponentAuthService",
        // Hardware-absent daemons on HarmonyOS (no FaceID/SEP/baseband/Apple BT/WiFi driver):
        // leaving `biometrickitd.pearl` registered stalls SpringBoard main thread on `com.apple.pearld`.
        "com.apple.biometrickitd.pearl",
        "com.apple.biometrickitd",
        // WirelessRadioManager and aonsensed stay enableds:
        // wifid storms on com.apple.aonsensed.xpc and defers scans without
        // the radio coex manager, leaving Settings' "Other Networks" empty.
        "com.apple.seld",
        "com.apple.PerfPowerServices",
        "com.apple.powerexceptionsd",
        "com.apple.dhcp6d",
        "com.apple.sntpd",
        "com.apple.ClarityBoard",
        "com.apple.checkerboard",
        "com.apple.devicerecoveryassistant",
        "com.apple.manageddeviced",
        "com.apple.sleepd",
        "com.apple.datamigrator",
        "com.apple.datamigratorhelper",
        "com.apple.misagent",
        "com.apple.DiskArbitration.diskarbitrationd",
        "com.apple.diskarbitrationd",
        "com.apple.audiomxd",
        "com.apple.locationd",
        "com.apple.geod",
        // Disabled until assistantd's libdispatch worker fault (c+0x2eb0c178) is resolved;
        // enabling assistantd currently deadlocks SpringBoard on com.apple.assistant.settings.
        "com.apple.assistantd",
        "com.apple.videocodecd",
        // OTA / crash reporters / setup buddy / iPad pointer UI.
        "com.apple.OTACrashCopier",
        "com.apple.mobile.softwareupdated",
        "com.apple.softwareupdateservicesd",
        "com.apple.DumpBasebandCrash",
        "com.apple.terminusd",
        "com.apple.purplebuddy.budd",
        "com.apple.PointerUI.pointeruid",
        // Pure telemetry, analytics, and diagnostic uploaders.
        "com.apple.osanalytics.osanalyticshelper",
        "com.apple.GSSCred",
        "com.apple.osanalytics.osanalyticshelper.agent",
        "com.apple.analyticsagent",
        "com.apple.audioanalyticsd",
        "com.apple.ecosystemanalyticsd",
        "com.apple.geoanalyticsd",
        "com.apple.inputanalyticsd",
        "com.apple.wifianalyticsd",
        "com.apple.cloudtelemetryd",
        "com.apple.hangtelemetryd",
        "com.apple.libsqlite3.dbtelemetryd",
        "com.apple.usbctelemetryd",
        "com.apple.rtcreportingd",
        "com.apple.diagnosticspushd",
        "com.apple.logd_reporter",
        "com.apple.signpost.signpost_reporter",
        "com.apple.systemstats.microstackshot_periodic",
        "com.apple.nand.aspcarry",
        "com.apple.proactiveeventtrackerd",
        "com.apple.Maps.geocorrectiond",
        "com.apple.ap.adprivacyd",
        // Background Duet / proactive / AI / Fitness+ schedulers that trigger boot storms.
        "com.apple.biomed",
        "com.apple.contextstored",
        "com.apple.coreduetd",
        "com.apple.suggestd",
        "com.apple.siriknowledged",
        "com.apple.modelcatalogd",
        "com.apple.modelmanagerd",
        "com.apple.visualintelligenced",
        "com.apple.spotlightknowledged",
        "com.apple.spotlightknowledged.updater",
        "com.apple.parsecd",
        "com.apple.triald",
        "com.apple.fitcore",
        "com.apple.fitcore.session",
        "com.apple.activityawardsd",
        "com.apple.activitysharingd",
        // HomeKit / Thread / Siri Speech / MicroLocation.
        "com.apple.homed",
        "com.apple.ThreadCommissionerService",
        "com.apple.sirittsd",
        "com.apple.corespeechd",
        "com.apple.ospredictiond",
        "com.apple.milod",
        // Cellular / Telephony / FaceTime / iMessage / Voicemail.
        "com.apple.CommCenter",
        "com.apple.CommCenterMobileHelper",
        "com.apple.telephonyutilities.callservicesd",
        "com.apple.callverificationd",
        "com.apple.voicemail.vmd",
        "com.apple.imagent",
        "com.apple.transparencyd",
        "com.apple.StatusKitAgent",
        "com.apple.sociallayerd",
        "com.apple.cmfsyncagent",
        // iCloud / Push / Store / TV / GameCenter / Wallet / Finance.
        "com.apple.backupd",
        "com.apple.ind",
        "com.apple.ndoagent",
        "com.apple.devicecheckd",
        "com.apple.amsengagementd",
        "com.apple.watchlistd",
        "com.apple.videosubscriptionsd",
        "com.apple.gamed",
        "com.apple.gamepolicyd",
        "com.apple.passd",
        "com.apple.seserviced",
        "com.apple.frauddefensed",
        // Routine / Maps Push / Health.
        "com.apple.routined",
        "com.apple.Maps.mapspushd",
        "com.apple.healthd",
        // Screen Time / Family Controls / MDM / Device Configuration.
        "com.apple.ScreenTimeSettingsAgent",
        "com.apple.UsageTrackingAgent",
        "com.apple.FamilyControlsAgent",
        "com.apple.ManagedSettingsAgent",
        "com.apple.familycircled",
        "com.apple.askpermissiond",
        "com.apple.deviceconfigurationd",
        "com.apple.DeviceConfigurationAgent",
        "com.apple.appmanagedfeaturesd",
        // Continuity / CarPlay / External Accessories / Telemetry / Indexers.
        "com.apple.rapportd",
        "com.apple.cloudpaird",
        "com.apple.coreservices.useractivityd",
        "com.apple.carkitd",
        "com.apple.deviceaccessd",
        "com.apple.bluetoothuserd",
        "com.apple.wifip2pd",
        "com.apple.MobileInternetSharing",
        "com.apple.analyticsd",
        "com.apple.privacyaccountingd",
        "com.apple.batteryintelligenced",
        "com.apple.powerexperienced",
        "com.apple.remoted",
        "com.apple.centaurid",
        "com.apple.networkserviceproxy",
        "com.apple.symptomsd",
        "com.apple.pfd",
        "com.apple.mediaanalysisd",
        // Spotlight / Accessibility / Background indexers.
        "com.apple.searchd",
        "com.apple.AccessibilityUIServer",
        "com.apple.accessibility.axassetsd",
        "com.apple.corespotlightservice",
        "com.apple.spotlight.IndexAgent",
        "com.apple.siriappintentsd",
        "com.apple.remoteappintentsd",
        "com.apple.contacts.postersyncd",
        "com.apple.contacts.donation-agent",
        "com.apple.assetsd.nebulad",
        "com.apple.uiintelligencesupport.agent",
        "com.apple.email.maild",
    ];
    // Strict allowlist of core boot daemons allowed to keep eager RunAtLoad/KeepAlive
    // at second 0. Every other compiled daemon stays on-demand via its MachServices,
    // keeping VMA count and RSS lean for 120 FPS single-process VPM.
    const EAGER_CORE_BOOT_LABELS: &[&str] = &[
        "com.apple.SpringBoard",
        "com.apple.Carousel",
        "com.apple.backboardd",
        "com.apple.runningboardd",
        "com.apple.containermanagerd",
        "com.apple.containermanagerd.system",
        "com.apple.mobile.keybagd",
        "com.apple.mobile.usermanagerd",
        "com.apple.lsd",
        "com.apple.cfprefsd.xpc.daemon",
        "com.apple.chronod",
        "com.apple.dasd",
        "com.apple.iconservices.iconservicesagent",
        "com.apple.pluginkit.pkd",
        // Guaranteed-every-boot SpringBoard sync-XPC dependencies: launch in
        // parallel at t=1.8s across all 12 cores instead of serially blocking
        // SpringBoard for ~15s (zero extra VA slots or RAM).
        "com.apple.PosterBoard",
        "com.apple.distnoted.xpc.daemon",
        "com.apple.powerd",
        "com.apple.configd",
        "com.apple.mobilegestalt.xpc",
        "com.apple.nehelper",
        "com.apple.localizationswitcherd",
        "com.apple.systemstatusd",
        "com.apple.mobileactivationd",
        "com.apple.accountsd",
        "com.apple.tccd",
        "com.apple.securityd",
        "com.apple.trustd",
        "com.apple.mDNSResponder.reloaded",
        "com.apple.usernotificationsd",
        "com.apple.managedconfiguration.profiled",
        "com.apple.coreservicesd",
        "com.apple.splashboard",
        "com.apple.TextInput.kbd",
        "com.apple.donotdisturbd",
        "com.apple.chronod",
    ];
    // Keep only guaranteed zero-delay SpringBoard/backboardd boot dependencies
    // in RunAtLoad so launchd does not flood t=0..5s with 29 concurrent spawns
    // (on-demand daemons like chronod, PosterBoard, kbd, securityd, tccd, and
    // profiled remain in launchd.plist and spawn lazily when first contacted).
    const FORCE_RUN_AT_LOAD_LABELS: &[&str] = &[
        "com.apple.lsd",
        "com.apple.iconservices.iconservicesagent",
        "com.apple.PosterBoard",
        "com.apple.distnoted.xpc.daemon",
        "com.apple.mobilegestalt.xpc",
        "com.apple.localizationswitcherd",
        "com.apple.systemstatusd",
        "com.apple.coreservicesd",
        "com.apple.splashboard",
        "com.apple.mDNSResponder.reloaded",
        "com.apple.trustd",
    ];
    let mut removed = 0u32;
    for section in ["LaunchDaemons", "LaunchAgents", "XPCServices"] {
        let Some(lds) = doc
            .get_mut(section)
            .and_then(plist::Value::as_dictionary_mut)
        else {
            continue;
        };
        let keys: Vec<String> = lds.keys().cloned().collect();
        for key in keys {
            let (should_remove, should_defer) = {
                let Some(job) = lds.get(&key).and_then(plist::Value::as_dictionary) else {
                    continue;
                };
                let label = job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let is_pkd = label == "com.apple.pluginkit.pkd"
                    || label == "com.apple.pkd"
                    || key.contains("com.apple.pluginkit.pkd");
                let is_wallpaper_job = label == "com.apple.PosterBoard"
                    || label.contains("PosterBoard")
                    || key.contains("PosterBoard")
                    || key.contains("MercuryPoster")
                    || key.contains("CollectionsPoster")
                    || key.contains("PosterPlatformSupportBundleService");
                let is_widget_job = label == "com.apple.chronod"
                    || label.contains("WidgetRenderer")
                    || key.contains("com.apple.chronod")
                    || key.contains("WidgetRenderer")
                    || key.contains("WeatherWidget")
                    || key.contains("CalendarWidgetExtension");
                let is_camera_job = label == "com.apple.cameracaptured"
                    || key.contains("com.apple.cameracaptured");
                let is_shared_text_blocked = false;
                let is_watch = super::sysctl::is_watchos();
                const WATCH_OWN_LABELS: &[&str] = &[
                    "com.apple.nanoprefsyncd.2",
                    "com.apple.wcd",
                    "com.apple.pairedsyncd",
                    "com.apple.bulletindistributord",
                    "com.apple.nanophone",
                    "com.apple.companioninferenceserviced",
                    "com.apple.nanotimekitcompaniond",
                    "com.apple.watchpresenced",
                ];
                // Mach timebase, locationd expects watch motion sensors not present in the
                // virtual registry, and passd/phone-only services are disabled on watchOS.
                const WATCH_DISABLED_LABELS: &[&str] = &[
                    "com.apple.deviceconfigurationd",
                    "com.apple.DeviceConfigurationAgent",
                    "com.apple.accessoryd",
                    "com.apple.biomed",
                    "com.apple.searchd",
                    "com.apple.spotlight.IndexAgent",
                    "com.apple.homed",
                    "com.apple.rapportd",
                    "com.apple.healthlited",
                    "com.apple.locationd",
                    "com.apple.passd",
                    // With nfcd and passd absent, the Watch wallet companion repeatedly
                    // traps and restarts when Carousel handles the side button.
                    "com.apple.nanopassd",
                    "com.apple.CommCenterGizmo",
                ];
                let bt_missing_firmware = label == "com.apple.bluetoothd"
                    && !ios_root
                        .join("usr/share/firmware/bluetooth")
                        .read_dir()
                        .ok()
                        .is_some_and(|mut d| d.next().is_some());
                let native_replaced =
                    crate::services::profile::is_launchd_label_replaced(label)
                        || crate::services::profile::is_launchd_label_replaced(key.as_str());
                let watch_disabled = is_watch && WATCH_DISABLED_LABELS.contains(&label);
                let label_disabled = native_replaced
                    || watch_disabled
                    || bt_missing_firmware
                    || (DISABLED_HARDWARE_OR_TELEMETRY_LABELS.contains(&label)
                        && !(is_watch && WATCH_OWN_LABELS.contains(&label)));
                let key_disabled = (!pkd_daemon_ready && is_pkd)
                    || (!wallpaper_enabled && is_wallpaper_job)
                    || (!widgets_enabled && is_widget_job)
                    || (!camera_enabled && is_camera_job)
                    || is_shared_text_blocked
                    || (section != "XPCServices" && label_disabled);
                if key_disabled {
                    (true, false)
                } else {
                    let prog = job
                        .get("Program")
                        .and_then(plist::Value::as_string)
                        .filter(|s| s.starts_with('/'))
                        .or_else(|| {
                            job.get("ProgramArguments")
                                .and_then(plist::Value::as_array)
                                .and_then(|a| a.first())
                                .and_then(plist::Value::as_string)
                                .filter(|s| s.starts_with('/'))
                        });
                    let remove = match prog {
                        Some(p) => {
                            if section == "XPCServices" {
                                !allowed.contains(p) && !p.starts_with("/Applications/")
                            } else {
                                !allowed.contains(p)
                            }
                        }
                        None => {
                            if section == "XPCServices" {
                                // `XPCServices` entries in `launchd.plist` are often keyed
                                // by bundle path (`/.../extensionkitservice.xpc`) with
                                // `_executablePath`, `BundleProgram`, or
                                // `_infoPlist.CFBundleExecutable` instead of `Program`.
                                let exec_hint = job
                                    .get("_executablePath")
                                    .and_then(plist::Value::as_string)
                                    .or_else(|| {
                                        job.get("BundleProgram").and_then(plist::Value::as_string)
                                    })
                                    .or_else(|| {
                                        job.get("_infoPlist")
                                            .and_then(plist::Value::as_dictionary)
                                            .and_then(|ip| ip.get("CFBundleExecutable"))
                                            .and_then(plist::Value::as_string)
                                    });
                                let keep_xpc = match exec_hint {
                                    Some(p) if p.starts_with('/') => {
                                        allowed.contains(p) || p.starts_with("/Applications/")
                                    }
                                    Some(rel) if !rel.is_empty() && key.starts_with('/') => {
                                        let joined =
                                            format!("{}/{}", key.trim_end_matches('/'), rel);
                                        allowed.contains(&joined)
                                            || key.starts_with("/Applications/")
                                    }
                                    _ => {
                                        let prefix = format!("{}/", key.trim_end_matches('/'));
                                        allowed.contains(&key)
                                            || key.starts_with("/Applications/")
                                            || (key.starts_with('/')
                                                && allowed.iter().any(|a| a.starts_with(&prefix)))
                                    }
                                };
                                !keep_xpc
                            } else {
                                job.get("BundleProgram").is_some()
                            }
                        }
                    };
                    let defer = section != "XPCServices"
                        && !remove
                        && tv_launcher != Some(label)
                        && !EAGER_CORE_BOOT_LABELS.contains(&label);
                    (remove, defer)
                }
            };
            if should_remove {
                lds.remove(&key);
                removed += 1;
            } else if let Some(job) = lds.get_mut(&key).and_then(plist::Value::as_dictionary_mut) {
                if should_defer {
                    job.remove("RunAtLoad");
                    job.remove("KeepAlive");
                    // On iOS, weatherd relies on XPC activity and background URL session
                    // LaunchEvents to wake and refresh WeatherKit data before Weather opens
                    let keep_launch_events = !super::sysctl::is_watchos()
                        && job.get("Label").and_then(plist::Value::as_string)
                            == Some("com.apple.weatherd");
                    if !keep_launch_events {
                        job.remove("LaunchEvents");
                    }
                    job.remove("StartInterval");
                    job.remove("StartCalendarInterval");
                } else if job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .is_some_and(|l| FORCE_RUN_AT_LOAD_LABELS.contains(&l))
                {
                    job.insert("RunAtLoad".to_string(), plist::Value::Boolean(true));
                }
                if job
                    .get("Label")
                    .and_then(plist::Value::as_string)
                    .is_some_and(|l| matches!(l, "com.apple.SpringBoard" | "com.apple.Carousel"))
                {
                    // Ensure launchd unconditionally respawns the system shell after
                    // backboardd restarts (e.g. iPhone Duo outer <-> inner display switch)
                    // instead of leaving the screen stuck on the spinner.
                    job.insert("KeepAlive".to_string(), plist::Value::Boolean(true));
                    job.insert("ThrottleInterval".to_string(), plist::Value::Integer(1.into()));
                }
                if job.get("Label").and_then(plist::Value::as_string) == Some("com.apple.configd")
                    && !allowed.contains("/System/Library/SystemConfiguration/IPMonitor.bundle/IPMonitor")
                    && !ios_root.join("System/Library/SystemConfiguration/IPMonitor.bundle").exists()
                {
                    if let Some(ms) = job.get_mut("MachServices").and_then(plist::Value::as_dictionary_mut) {
                        for svc in [
                            "com.apple.SystemConfiguration.NetworkInformation",
                            "com.apple.SystemConfiguration.DNSConfiguration",
                            "com.apple.SystemConfiguration.IPMonitorControl",
                            "com.apple.SystemConfiguration.NetworkCategoryManager",
                            "com.apple.SystemConfiguration.USBDeviceConfig",
                            "com.apple.network.IPConfiguration",
                            "com.apple.network.EAPOLController",
                        ] {
                            ms.remove(svc);
                        }
                    }
                }
            }
        }
    }
    // Prune uncompiled framework XPCServices inside `SystemLibraryTreeState`
    // (e.g. `com.apple.datamigrator`, `com.apple.MobileInstallationHelperService`,
    // `com.apple.ACCHWComponentAuthService`) so `launchd` immediately returns
    // `BOOTSTRAP_UNKNOWN_SERVICE` instead of stalling SpringBoard/installd/lsd
    // in 10-second ThrottleInterval loops on `posix_spawn -> ENOENT`.
    if let Some(tree) = doc
        .get_mut("SystemLibraryTreeState")
        .and_then(plist::Value::as_dictionary_mut)
    {
        for entry in tree.values_mut() {
            let Some(bundles) = entry
                .as_dictionary_mut()
                .and_then(|d| d.get_mut("_serviceBundles"))
                .and_then(plist::Value::as_array_mut)
            else {
                continue;
            };
            let before = bundles.len();
            bundles.retain(|b| {
                let Some(bd) = b.as_dictionary() else {
                    return false;
                };
                let exec = bd
                    .get("_executablePath")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let bundle_path = bd
                    .get("_bundlePath")
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                let bid = bd
                    .get("_infoPlist")
                    .and_then(plist::Value::as_dictionary)
                    .and_then(|ip| ip.get("CFBundleIdentifier"))
                    .and_then(plist::Value::as_string)
                    .unwrap_or("");
                if DISABLED_HARDWARE_OR_TELEMETRY_LABELS
                    .iter()
                    .any(|&d| bid == d || exec.contains(d))
                {
                    return false;
                }
                if exec.starts_with('/') {
                    allowed.contains(exec) || exec.starts_with("/Applications/")
                } else if !exec.is_empty() && bundle_path.starts_with('/') {
                    let joined = format!("{}/{}", bundle_path.trim_end_matches('/'), exec);
                    allowed.contains(&joined) || bundle_path.starts_with("/Applications/")
                } else {
                    false
                }
            });
            removed += (before - bundles.len()) as u32;
        }
    }
    // Prune heavy gallery poster & boot-time ControlCenter AppExtensions in
    // single-process VPM simulator mode: spawning 15+ UIKit poster `.appex`es
    // simultaneously during first boot exhausts Linux `vm.max_map_count`
    // (`cache-data-page-map-failed`) and adds 15-20s of CPU starvation on the
    // White Apple boot screen. Keep `CollectionsPoster.appex` and
    // `MercuryPosterExtension.appex` for the default iOS 27 wallpaper.
    // Keep PosterBoard's fallback/placeholder posters (`LegacyPoster`, `LoadingPoster`,
    // `NullPoster`) alongside `CollectionsPoster` / `MercuryPosterExtension`:
    // `PBFInitialPosterHelper` falls back to `LegacyPoster.appex` during first-boot
    // LockScreen setup before `CollectionsPoster` descriptors finish reloading, and
    // pruning it leaves `switcherConfiguration == nil` (triggering `brk #0` in
    // `-[PBFPosterExtensionDataStoreXPCServiceGlue posterExtensionDataStore:didInitializeWithSwitcherConfiguration:withChanges:]`).
    // Also keep the Control Center parity ControlWidget extensions (`CalculatorWidget`,
    // `WorldClockWidget`, `LauncherControlExtension`) listed in
    // `ControlCenterUI.framework/ModuleParityControlMigrationList.plist`.
    const KEPT_CONTROL_CENTER_APPEX_SUBSTRINGS: &[&str] = &[
        "CalculatorWidget.appex",
        "WorldClockWidget.appex",
        "LauncherControlExtension.appex",
        "BarcodeScannerWidgetExtension.appex",
        "WeatherWidget.appex",
    ];
    const PRUNED_BOOT_APPEX_SUBSTRINGS: &[&str] = &[
        "UnityPosterApp.app/Extensions/",
        "GradientPoster.app/Extensions/",
        "EmojiPoster.app/Extensions/",
        "KaleidoscopePosterApp.app/Extensions/",
        "PridePosterApp.app/Extensions/",
        "WeatherPosterApp.app/Extensions/",
        "ClockPosterExtension.appex",
        "PhotosPosterProvider.appex",
        "AmbientPhotoFramePosterProvider.appex",
        "AvatarPosterExtension.appex",
        "DynamicBackgroundPosterExtension.appex",
        "GradientBackgroundPosterExtension.appex",
        "PSECollectionExtension.appex",
        "MonogramPosterExtension.appex",
        "SimpleDigitalPosterExtension.appex",
        "SimpleClockPosterExtension.appex",
        "InfographPoster.appex",
        "PhotosMemoriesPoster.appex",
        "CalendarPosterExtension.appex",
        "ImagePlaygroundPosterExtension.appex",
        "PhotosClockPoster.appex",
        "WidgetFaceExtension.appex",
        "WeatherFace.appex",
        "AccessibilityControlsExtension.appex",
        "ToggleAirplaneModeExtension.appex",
        "MusicRecognitionControls.appex",
        "pivtoken.appex",
        "secelemtoken.appex",
        "Widget.appex",
        "Widgets.appex",
        "WidgetsExtension.appex",
        "WidgetExtension.appex",
        "WidgetPeople.appex",
        "NewsTag.appex",
    ];
    for ext_section in ["AppExtensions", "AppRemovalServices"] {
        if let Some(exts) = doc
            .get_mut(ext_section)
            .and_then(plist::Value::as_dictionary_mut)
        {
            let keys: Vec<String> = exts.keys().cloned().collect();
            for key in keys {
                let kept_cc = KEPT_CONTROL_CENTER_APPEX_SUBSTRINGS
                    .iter()
                    .any(|pat| key.contains(pat) && (widgets_enabled || *pat != "WeatherWidget.appex"));
                if !kept_cc
                    && PRUNED_BOOT_APPEX_SUBSTRINGS
                        .iter()
                        .any(|pat| key.contains(pat))
                {
                    exts.remove(&key);
                    removed += 1;
                    continue;
                }
                let keep = exts
                    .get(&key)
                    .and_then(plist::Value::as_dictionary)
                    .map(|d| {
                        let exec = d
                            .get("_executablePath")
                            .and_then(plist::Value::as_string)
                            .or_else(|| {
                                d.get("_infoPlist")
                                    .and_then(plist::Value::as_dictionary)
                                    .and_then(|ip| ip.get("CFBundleExecutable"))
                                    .and_then(plist::Value::as_string)
                            });
                        match exec {
                            Some(p) if p.starts_with('/') => {
                                allowed.contains(p) || p.starts_with("/Applications/")
                            }
                            Some(rel) if !rel.is_empty() => {
                                let joined = format!("{}/{}", key.trim_end_matches('/'), rel);
                                allowed.contains(&joined) || key.starts_with("/Applications/")
                            }
                            _ => false,
                        }
                    })
                    .unwrap_or(false);
                if !keep {
                    exts.remove(&key);
                    removed += 1;
                }
            }
        }
    }
    if plist::Value::Dictionary(doc)
        .to_file_binary(&cache_path)
        .is_ok()
    {
        let new_cache_len = std::fs::metadata(&cache_path).map(|m| m.len()).unwrap_or(0);
        let stamp_final = format!(
            "targets={};cache_len={};pkd_ready={};assistive=1;wallpaper={};widgets={};camera={};boot_fast=8;native={}\n",
            targets_arr.len(),
            new_cache_len,
            u8::from(pkd_daemon_ready),
            u8::from(wallpaper_enabled),
            u8::from(widgets_enabled),
            u8::from(camera_enabled),
            native_profile
        );
        let _ = std::fs::write(&stamp_path, stamp_final);
    }
    removed
}

/// # Safety
/// `executable` must be a valid NUL-terminated C string or null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_register_process(
    pid: u32,
    ppid: u32,
    uid: u32,
    gid: u32,
    executable: *const c_char,
) {
    let exe = if executable.is_null() {
        "guest"
    } else {
        CStr::from_ptr(executable).to_str().unwrap_or("guest")
    };
    register_process(pid, ppid, uid, gid, exe);
}

/// # Safety
/// `process` must point to a valid mutable `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_stash_exec_state(process: *mut Process) -> bool {
    if let Some(p) = process.as_mut() {
        stash_exec_handoff_state(p)
    } else {
        false
    }
}

/// # Safety
/// `process` must point to a valid mutable `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_apply_spawn_ports(process: *mut Process) {
    if let Some(p) = process.as_mut() {
        apply_pending_spawn_ports(p);
    }
}

/// # Safety
/// `process` must point to a valid `Process` or be null.
#[no_mangle]
pub unsafe extern "C" fn hm_vpm_wait_if_suspended(process: *const Process) {
    if let Some(p) = process.as_ref() {
        wait_if_suspended(p.pid, &p.stopping);
    }
}

#[no_mangle]
pub extern "C" fn hm_vpm_mark_process_exited(pid: u32, status: i32) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    unsafe {
        extern "C" {
            fn hm_probe_cleanup_pid(pid: u32);
        }
        hm_probe_cleanup_pid(pid);
    }
    mark_process_exited(pid, status);
}

pub type HmCFullSpawnCallback = unsafe extern "C" fn(
    pid: u32,
    ppid: u32,
    setexec: bool,
    start_suspended: bool,
    uid: u32,
    gid: u32,
    executable: *const c_char,
    container: *const c_char,
    argv_json: *const c_char,
    envp_json: *const c_char,
) -> i32;

static C_FULL_SPAWNER: AtomicU32 = AtomicU32::new(0);
static C_FULL_SPAWNER_FN: Mutex<Option<HmCFullSpawnCallback>> = Mutex::new(None);

pub fn spawn_direct_guest(executable: &str, argv: Vec<String>) -> Result<u32, String> {
    let k = kernel();
    let spawner = {
        let t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        t.full_spawner.clone()
    }
    .ok_or_else(|| "VPM full spawner not registered".to_string())?;

    let gpath = executable.to_string();
    let argv_final = if argv.is_empty() {
        vec![gpath.clone()]
    } else {
        argv
    };
    let spec = {
        let mut t = k.proc_table.lock().unwrap_or_else(|e| e.into_inner());
        let allocated_pid = t.next_pid;
        t.next_pid += 1;
        let cred = VpmCred::mobile();
        let mut child_entry = VpmProcEntry::new(allocated_pid, 1, cred, &gpath);
        child_entry.pgid = allocated_pid;
        child_entry.sid = allocated_pid;
        t.procs.insert(allocated_pid, child_entry);
        k.proc_epoch.fetch_add(1, Ordering::AcqRel);
        k.proc_cv.notify_all();
        VpmSpawnSpec {
            pid: allocated_pid,
            ppid: 1,
            setexec: false,
            start_suspended: false,
            cloexec_default: false,
            executable: gpath,
            argv: argv_final,
            envp: Vec::new(),
            container: String::new(),
            cred,
            persona: 0,
            bootstrap_port: None,
            registered_ports: [None, None, None],
            file_actions: Vec::new(),
        }
    };

    match spawner(&spec) {
        Ok(pid) => Ok(pid),
        Err(errno) => {
            mark_process_exited(spec.pid, -1);
            Err(format!("errno={errno}"))
        }
    }
}

#[no_mangle]
pub extern "C" fn hm_vpm_set_c_full_spawner(cb: Option<HmCFullSpawnCallback>) {
    {
        let mut slot = C_FULL_SPAWNER_FN.lock().unwrap_or_else(|e| e.into_inner());
        *slot = cb;
    }
    if cb.is_some() {
        C_FULL_SPAWNER.store(1, Ordering::Release);
        set_full_spawner(Some(Arc::new(|spec: &VpmSpawnSpec| -> Result<u32, u32> {
            let cb = {
                let slot = C_FULL_SPAWNER_FN.lock().unwrap_or_else(|e| e.into_inner());
                (*slot).ok_or(Errno::Enosys.code())?
            };
            let exe_c = std::ffi::CString::new(spec.executable.as_str()).unwrap_or_default();
            let cont_c = std::ffi::CString::new(spec.container.as_str()).unwrap_or_default();
            let argv_s = serde_json::to_string(&spec.argv).unwrap_or_else(|_| "[]".into());
            let envp_s = serde_json::to_string(&spec.envp).unwrap_or_else(|_| "[]".into());
            let argv_c = std::ffi::CString::new(argv_s).unwrap_or_default();
            let envp_c = std::ffi::CString::new(envp_s).unwrap_or_default();
            let rc = unsafe {
                cb(
                    spec.pid,
                    spec.ppid,
                    spec.setexec,
                    spec.start_suspended,
                    spec.cred.euid,
                    spec.cred.egid,
                    exe_c.as_ptr(),
                    cont_c.as_ptr(),
                    argv_c.as_ptr(),
                    envp_c.as_ptr(),
                )
            };
            if rc == 0 {
                Ok(spec.pid)
            } else {
                Err(rc.unsigned_abs())
            }
        })));
    } else {
        C_FULL_SPAWNER.store(0, Ordering::Release);
        set_full_spawner(None);
    }
}

pub type HmCKillCallback = unsafe extern "C" fn(pid: u32, sig: i32);

static C_KILL_FN: Mutex<Option<HmCKillCallback>> = Mutex::new(None);

#[no_mangle]
pub extern "C" fn hm_vpm_set_c_kill_handler(cb: Option<HmCKillCallback>) {
    let mut slot = C_KILL_FN.lock().unwrap_or_else(|e| e.into_inner());
    *slot = cb;
}

#[no_mangle]
pub extern "C" fn hm_vpm_set_va_slot_capacity(
    shared_text_active: bool,
    used_slots: u32,
    max_slots: u32,
) {
    set_va_slot_capacity(shared_text_active, used_slots, max_slots);
}

#[no_mangle]
pub extern "C" fn hm_vpm_is_shared_text_active() -> bool {
    is_shared_text_active()
}

#[no_mangle]
pub extern "C" fn hm_vpm_va_slots_used() -> u32 {
    va_slot_capacity().used_slots
}

#[no_mangle]
pub extern "C" fn hm_vpm_va_slots_max() -> u32 {
    va_slot_capacity().max_slots
}

fn notify_c_kill(pid: u32, sig: i32) {
    let cb = {
        let slot = C_KILL_FN.lock().unwrap_or_else(|e| e.into_inner());
        *slot
    };
    if let Some(f) = cb {
        unsafe { f(pid, sig) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_table_resolves_apfs_volumes_and_distinct_fsids() {
        assert_eq!(mount_for_guest_path("/sbin/launchd").fsid, 0x0100_0001);
        assert_eq!(mount_for_guest_path("/dev/null").fsid, 0x0200_0002);
        assert_eq!(
            mount_for_guest_path("/private/var/mobile/Library").fsid,
            0x0100_0002
        );
        assert_eq!(mount_for_guest_path("/var/mobile").fsid, 0x0100_0002);
        assert_eq!(
            mount_for_guest_path("/System/Cryptexes/OS/usr/lib").fsid,
            0x0100_0004
        );
    }

    #[test]
    fn proc_watch_emits_note_exec_and_note_exitstatus() {
        register_process(9001, 1, 0, 0, "/usr/libexec/xpcproxy");
        let (mut execs, mut forks) = current_proc_counters(9001);
        let mut exited = false;
        assert!(poll_proc_watch(
            9001,
            NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
            &mut execs,
            &mut forks,
            &mut exited
        )
        .is_none());

        {
            let mut t = kernel().proc_table.lock().unwrap();
            t.procs.get_mut(&9001).unwrap().exec_count += 1;
        }
        assert_eq!(
            poll_proc_watch(
                9001,
                NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
                &mut execs,
                &mut forks,
                &mut exited
            ),
            Some((NOTE_EXEC, 0))
        );

        mark_process_exited(9001, 0x0200);
        assert_eq!(
            poll_proc_watch(
                9001,
                NOTE_EXEC | NOTE_EXIT | NOTE_EXITSTATUS,
                &mut execs,
                &mut forks,
                &mut exited
            ),
            Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200))
        );

        let (mut execs2, mut forks2) = (0u32, 0u32);
        let mut exited2 = false;
        assert_eq!(
            poll_proc_watch(9001, 0, &mut execs2, &mut forks2, &mut exited2),
            Some((NOTE_EXIT, 0))
        );
        assert!(exited2);

        let mut exited3 = false;
        assert_eq!(
            poll_proc_watch(9001, NOTE_EXITSTATUS, &mut execs2, &mut forks2, &mut exited3),
            Some((NOTE_EXIT | NOTE_EXITSTATUS, 0x0200))
        );
        assert!(exited3);
    }

    #[test]
    fn launchd_prune_removes_uncompiled_app_jobs_and_configd_plugin_services() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "harmonios_launchd_prune_{}_{}",
            std::process::id(),
            nanos
        ));
        let caches_dir = root.join("System/Library/Caches/harmonios");
        let xpc_dir = root.join("System/Library/xpc");
        std::fs::create_dir_all(&caches_dir).unwrap();
        std::fs::create_dir_all(&xpc_dir).unwrap();
        std::fs::write(
            caches_dir.join("ios-system-targets.json"),
            r#"{"targets":[{"guestPath":"/usr/libexec/configd"},{"guestPath":"/Applications/PosterBoard.app/PosterBoard"}]}"#,
        )
        .unwrap();

        let mut configd_ms = plist::Dictionary::new();
        for svc in [
            "com.apple.SystemConfiguration.configd",
            "com.apple.networking.captivenetworksupport",
            "com.apple.SystemConfiguration.NetworkInformation",
            "com.apple.SystemConfiguration.DNSConfiguration",
        ] {
            configd_ms.insert(svc.into(), plist::Value::Boolean(true));
        }
        let mut configd = plist::Dictionary::new();
        configd.insert("Label".into(), plist::Value::String("com.apple.configd".into()));
        configd.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![plist::Value::String("/usr/libexec/configd".into())]),
        );
        configd.insert("MachServices".into(), plist::Value::Dictionary(configd_ms));

        let mut poster = plist::Dictionary::new();
        poster.insert("Label".into(), plist::Value::String("com.apple.PosterBoard".into()));
        poster.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![plist::Value::String("/Applications/PosterBoard.app/PosterBoard".into())]),
        );

        let mut uncompiled_app = plist::Dictionary::new();
        uncompiled_app.insert(
            "Label".into(),
            plist::Value::String("com.apple.systemvoiceassistant".into()),
        );
        uncompiled_app.insert(
            "ProgramArguments".into(),
            plist::Value::Array(vec![plist::Value::String(
                "/Applications/SystemVoiceAssistant.app/SystemVoiceAssistant".into(),
            )]),
        );

        let mut launch_daemons = plist::Dictionary::new();
        launch_daemons.insert("com.apple.configd".into(), plist::Value::Dictionary(configd));
        launch_daemons.insert("com.apple.PosterBoard".into(), plist::Value::Dictionary(poster));
        launch_daemons.insert(
            "com.apple.systemvoiceassistant".into(),
            plist::Value::Dictionary(uncompiled_app),
        );

        let mut doc = plist::Dictionary::new();
        doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(launch_daemons));
        plist::Value::Dictionary(doc)
            .to_file_binary(xpc_dir.join("launchd.plist"))
            .unwrap();

        let hm_cache_dir = root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&hm_cache_dir).unwrap();
        std::fs::write(
            hm_cache_dir.join("features.json"),
            r#"{"wallpaperEnabled":true,"widgetsEnabled":true}"#,
        )
        .unwrap();

        let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
        let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed, 2);

        let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        assert!(lds.contains_key("com.apple.PosterBoard"));
        assert!(!lds.contains_key("com.apple.systemvoiceassistant"));

        // Default (wallpaperEnabled=false) must prune PosterBoard when re-pruned from .orig.
        std::fs::remove_file(hm_cache_dir.join("features.json")).unwrap();
        let _ = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        let pruned_off = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let lds_off = pruned_off
            .get("LaunchDaemons")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert!(!lds_off.contains_key("com.apple.PosterBoard"));

        let cfg_ms = lds
            .get("com.apple.configd")
            .unwrap()
            .as_dictionary()
            .unwrap()
            .get("MachServices")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert!(cfg_ms.contains_key("com.apple.SystemConfiguration.configd"));
        assert!(cfg_ms.contains_key("com.apple.networking.captivenetworksupport"));
        assert!(!cfg_ms.contains_key("com.apple.SystemConfiguration.NetworkInformation"));
        assert!(!cfg_ms.contains_key("com.apple.SystemConfiguration.DNSConfiguration"));

        assert!(root.join("private/var/mobile/Library/DuetActivityScheduler").is_dir());
        assert!(root.join("private/var/mobile/Library/DuetExpertCenter").is_dir());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mount_for_guest_path_marks_library_and_tmp_writable() {
        assert_eq!(
            mount_for_guest_path("/Library/Keychains/keychain-2.db").flags & 0x1,
            0
        );
        assert_eq!(mount_for_guest_path("/tmp/test").flags & 0x1, 0);
        assert_eq!(mount_for_guest_path("/Users/mobile").flags & 0x1, 0);
        assert_eq!(mount_for_guest_path("/System/Library/CoreServices").flags & 0x1, 1);
    }

    #[test]
    fn prune_uncompiled_launchd_jobs_prunes_native_replaced_tier1_daemons() {
        let root = std::env::temp_dir().join(format!(
            "hm_vpm_tier1_native_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let xpc_dir = root.join("System/Library/xpc");
        let manifest_dir = root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&xpc_dir).unwrap();
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("ios-system-targets.json"),
            r#"{"targets":[
                {"guestPath":"/usr/libexec/logd"},
                {"guestPath":"/usr/sbin/notifyd"},
                {"guestPath":"/usr/sbin/cfprefsd"},
                {"guestPath":"/usr/libexec/timed"},
                {"guestPath":"/usr/libexec/lsd"}
            ]}"#,
        )
        .unwrap();

        let make_job = |label: &str, prog: &str, svc: &str| {
            let mut job = plist::Dictionary::new();
            job.insert("Label".into(), plist::Value::String(label.into()));
            job.insert("RunAtLoad".into(), plist::Value::Boolean(true));
            job.insert(
                "ProgramArguments".into(),
                plist::Value::Array(vec![plist::Value::String(prog.into())]),
            );
            let mut ms = plist::Dictionary::new();
            ms.insert(svc.into(), plist::Value::Boolean(true));
            job.insert("MachServices".into(), plist::Value::Dictionary(ms));
            plist::Value::Dictionary(job)
        };

        let mut launch_daemons = plist::Dictionary::new();
        launch_daemons.insert(
            "com.apple.logd".into(),
            make_job("com.apple.logd", "/usr/libexec/logd", "com.apple.logd"),
        );
        launch_daemons.insert(
            "com.apple.notifyd".into(),
            make_job(
                "com.apple.notifyd",
                "/usr/sbin/notifyd",
                "com.apple.system.notification_center",
            ),
        );
        launch_daemons.insert(
            "com.apple.cfprefsd.xpc.daemon.system".into(),
            make_job(
                "com.apple.cfprefsd.xpc.daemon.system",
                "/usr/sbin/cfprefsd",
                "com.apple.cfprefsd.daemon",
            ),
        );
        launch_daemons.insert(
            "com.apple.timed".into(),
            make_job("com.apple.timed", "/usr/libexec/timed", "com.apple.timed.xpc"),
        );
        launch_daemons.insert(
            "com.apple.lsd".into(),
            make_job("com.apple.lsd", "/usr/libexec/lsd", "com.apple.lsd.mapdb"),
        );

        let mut doc = plist::Dictionary::new();
        doc.insert(
            "LaunchDaemons".into(),
            plist::Value::Dictionary(launch_daemons),
        );
        plist::Value::Dictionary(doc)
            .to_file_binary(xpc_dir.join("launchd.plist"))
            .unwrap();

        let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
        let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed, 1);

        let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        // `com.apple.logd` stays enabled for libdispatch Firehose (`0x2d51`).
        assert!(lds.contains_key("com.apple.logd"));
        // `com.apple.notifyd` is controlled by `services::profile`.
        assert!(lds.contains_key("com.apple.notifyd"));
        // `com.apple.cfprefsd.*` stays enabled until shmem caching is implemented.
        assert!(lds.contains_key("com.apple.cfprefsd.xpc.daemon.system"));
        // `com.apple.timed` is served in-process by `NativeTimedEngine`.
        assert!(!lds.contains_key("com.apple.timed"));
        assert!(lds.contains_key("com.apple.lsd"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_uncompiled_launchd_jobs_retains_posterboard_deps_and_gates_pkd() {
        let root = std::env::temp_dir().join(format!(
            "hm_vpm_boot_opt_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let xpc_dir = root.join("System/Library/xpc");
        let manifest_dir = root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&xpc_dir).unwrap();
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("ios-system-targets.json"),
            r#"{"targets":[
                {"guestPath":"/usr/libexec/securityd"},
                {"guestPath":"/usr/libexec/mobileactivationd"},
                {"guestPath":"/usr/libexec/profiled"},
                {"guestPath":"/usr/libexec/dasd"},
                {"guestPath":"/usr/libexec/nanoregistryd"},
                {"guestPath":"/usr/libexec/nanoregistrylaunchd"},
                {"guestPath":"/usr/libexec/pkd"},
                {"guestPath":"/System/Library/PrivateFrameworks/PointerUIServices.framework/Support/pointeruid"}
            ]}"#,
        )
        .unwrap();

        let make_job = |label: &str, prog: &str| {
            let mut d = plist::Dictionary::new();
            d.insert("Label".into(), plist::Value::String(label.into()));
            d.insert(
                "ProgramArguments".into(),
                plist::Value::Array(vec![plist::Value::String(prog.into())]),
            );
            plist::Value::Dictionary(d)
        };

        let mut lds = plist::Dictionary::new();
        lds.insert(
            "com.apple.securityd".into(),
            make_job("com.apple.securityd", "/usr/libexec/securityd"),
        );
        lds.insert(
            "com.apple.mobileactivationd".into(),
            make_job("com.apple.mobileactivationd", "/usr/libexec/mobileactivationd"),
        );
        lds.insert(
            "com.apple.managedconfiguration.profiled".into(),
            make_job(
                "com.apple.managedconfiguration.profiled",
                "/usr/libexec/profiled",
            ),
        );
        lds.insert(
            "com.apple.dasd".into(),
            make_job("com.apple.dasd", "/usr/libexec/dasd"),
        );
        lds.insert(
            "com.apple.nanoregistryd".into(),
            make_job("com.apple.nanoregistryd", "/usr/libexec/nanoregistryd"),
        );
        lds.insert(
            "com.apple.nanoregistrylaunchd".into(),
            make_job(
                "com.apple.nanoregistrylaunchd",
                "/usr/libexec/nanoregistrylaunchd",
            ),
        );
        lds.insert(
            "com.apple.pluginkit.pkd".into(),
            make_job("com.apple.pluginkit.pkd", "/usr/libexec/pkd"),
        );
        lds.insert(
            "com.apple.PointerUI.pointeruid".into(),
            make_job(
                "com.apple.PointerUI.pointeruid",
                "/System/Library/PrivateFrameworks/PointerUIServices.framework/Support/pointeruid",
            ),
        );
        let mut doc = plist::Dictionary::new();
        doc.insert("LaunchDaemons".into(), plist::Value::Dictionary(lds));
        plist::Value::Dictionary(doc)
            .to_file_binary(xpc_dir.join("launchd.plist"))
            .unwrap();

        let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
        // Without PlugInKitDaemon on disk, pkd and pointeruid are pruned while
        // dasd + nanoregistryd + nanoregistrylaunchd stay enabled on-demand.
        let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed, 2);

        let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let lds = pruned.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        assert!(!lds.contains_key("com.apple.PointerUI.pointeruid"));
        assert!(!lds.contains_key("com.apple.pluginkit.pkd"));
        for label in [
            "com.apple.securityd",
            "com.apple.mobileactivationd",
            "com.apple.managedconfiguration.profiled",
            "com.apple.dasd",
            "com.apple.nanoregistryd",
            "com.apple.nanoregistrylaunchd",
        ] {
            let job = lds.get(label).expect(label).as_dictionary().unwrap();
            assert!(
                !job.contains_key("RunAtLoad"),
                "{label} stays on-demand so early boot stays uncontended"
            );
        }

        // Once PlugInKitDaemon.framework/PlugInKitDaemon is extracted on disk,
        // re-pruning from launchd.plist.orig automatically re-enables pkd.
        let pkd_fw = root.join("System/Library/PrivateFrameworks/PlugInKitDaemon.framework");
        std::fs::create_dir_all(&pkd_fw).unwrap();
        std::fs::write(pkd_fw.join("PlugInKitDaemon"), b"\xcf\xfa\xed\xfe").unwrap();
        let removed2 = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed2, 1);
        let pruned2 = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let lds2 = pruned2.get("LaunchDaemons").unwrap().as_dictionary().unwrap();
        assert!(lds2.contains_key("com.apple.pluginkit.pkd"));
        assert!(!lds2.contains_key("com.apple.PointerUI.pointeruid"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_uncompiled_launchd_jobs_keeps_poster_appextensions_with_relative_or_absolute_exec() {
        let root = std::env::temp_dir().join(format!(
            "hm_vpm_appex_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let xpc_dir = root.join("System/Library/xpc");
        let manifest_dir = root.join("System/Library/Caches/harmonios");
        std::fs::create_dir_all(&xpc_dir).unwrap();
        std::fs::create_dir_all(&manifest_dir).unwrap();
        std::fs::write(
            manifest_dir.join("ios-system-targets.json"),
            r#"{"targets":[
                {"guestPath":"/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex/CollectionsPoster"},
                {"guestPath":"/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex/MercuryPosterExtension"},
                {"guestPath":"/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex/PhotosPosterProvider"}
            ]}"#,
        )
        .unwrap();

        let mut appex = plist::Dictionary::new();
        // 1. Absolute _executablePath
        let mut abs_ext = plist::Dictionary::new();
        abs_ext.insert(
            "_executablePath".into(),
            plist::Value::String(
                "/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex/CollectionsPoster"
                    .into(),
            ),
        );
        appex.insert(
            "/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex".into(),
            plist::Value::Dictionary(abs_ext),
        );
        // 2. Relative _executablePath
        let mut rel_ext = plist::Dictionary::new();
        rel_ext.insert(
            "_executablePath".into(),
            plist::Value::String("MercuryPosterExtension".into()),
        );
        appex.insert(
            "/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex".into(),
            plist::Value::Dictionary(rel_ext),
        );
        // 3. Fallback via _infoPlist.CFBundleExecutable
        let mut info_ext = plist::Dictionary::new();
        let mut info_plist = plist::Dictionary::new();
        info_plist.insert(
            "CFBundleExecutable".into(),
            plist::Value::String("PhotosPosterProvider".into()),
        );
        info_ext.insert("_infoPlist".into(), plist::Value::Dictionary(info_plist));
        appex.insert(
            "/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex".into(),
            plist::Value::Dictionary(info_ext),
        );
        // 4. Uncompiled extension -> must be pruned
        let mut uncompiled = plist::Dictionary::new();
        uncompiled.insert(
            "_executablePath".into(),
            plist::Value::String("MissingPoster".into()),
        );
        appex.insert(
            "/System/Library/ExtensionKit/Extensions/MissingPoster.appex".into(),
            plist::Value::Dictionary(uncompiled),
        );

        let mut doc = plist::Dictionary::new();
        doc.insert("AppExtensions".into(), plist::Value::Dictionary(appex));
        plist::Value::Dictionary(doc)
            .to_file_binary(xpc_dir.join("launchd.plist"))
            .unwrap();

        let root_c = std::ffi::CString::new(root.to_string_lossy().as_bytes()).unwrap();
        let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed, 1);

        let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let got = pruned.get("AppExtensions").unwrap().as_dictionary().unwrap();
        assert!(got.contains_key("/System/Library/ExtensionKit/Extensions/CollectionsPoster.appex"));
        assert!(got.contains_key("/System/Library/ExtensionKit/Extensions/MercuryPosterExtension.appex"));
        assert!(!got.contains_key("/System/Library/ExtensionKit/Extensions/PhotosPosterProvider.appex"));
        assert!(!got.contains_key("/System/Library/ExtensionKit/Extensions/MissingPoster.appex"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn heal_simulator_data_volume_rebuilds_csstore_missing_poster_extensions() {
        let root = std::env::temp_dir().join(format!(
            "hm_heal_csstore_poster_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let poster_dir =
            root.join("System/Library/ExtensionKit/Extensions/CollectionsPoster.appex");
        let caches_dir = root.join(
            "private/var/mobile/Containers/Data/InternalDaemon/lsd-uuid/Library/Caches",
        );
        let installd_dir = root.join("private/var/installd/Library/MobileInstallation");
        std::fs::create_dir_all(&poster_dir).unwrap();
        std::fs::create_dir_all(&caches_dir).unwrap();
        std::fs::create_dir_all(&installd_dir).unwrap();

        let csstore = caches_dir.join("com.apple.LaunchServices-6059-v2.csstore");
        let last_build = installd_dir.join("LastBuildInfo.plist");
        // Stale .csstore from pre-ExtensionKit boot: has SpringBoard + posterkit.provider
        // string (e.g. from PosterBoard.app), but lacks CollectionsPoster extension itself.
        std::fs::write(
            &csstore,
            b"fake csstore com.apple.springboard com.apple.posterkit.provider only",
        )
        .unwrap();
        std::fs::write(&last_build, b"old").unwrap();
        // Also place a stale system-domain csstore and a disabled.plist with com.apple.dasd.
        let sys_caches = root.join("private/var/containers/Data/System/sys-lsd-uuid/Library/Caches");
        std::fs::create_dir_all(&sys_caches).unwrap();
        let sys_csstore = sys_caches.join("com.apple.LaunchServices-6059-v2.csstore");
        std::fs::write(&sys_csstore, b"stale system csstore com.apple.springboard").unwrap();
        let disabled_dir = root.join("private/var/db/com.apple.xpc.launchd");
        std::fs::create_dir_all(&disabled_dir).unwrap();
        let disabled_path = disabled_dir.join("disabled.plist");
        let mut dis = plist::Dictionary::new();
        dis.insert("com.apple.dasd".into(), plist::Value::Boolean(true));
        dis.insert("com.apple.seld".into(), plist::Value::Boolean(true));
        plist::Value::Dictionary(dis).to_file_xml(&disabled_path).unwrap();

        seed_simulator_boot_preferences(&root);
        assert!(
            !csstore.exists(),
            "stale .csstore without CollectionsPoster must be removed"
        );
        assert!(
            !sys_csstore.exists(),
            "stale system-domain .csstore without CollectionsPoster must be removed"
        );
        assert!(
            !last_build.exists(),
            "LastBuildInfo.plist must be removed alongside stale .csstore"
        );
        let dis_after = plist::Value::from_file(&disabled_path)
            .unwrap()
            .into_dictionary()
            .unwrap();
        assert!(!dis_after.contains_key("com.apple.dasd"));
        assert_eq!(
            dis_after.get("com.apple.seld").and_then(plist::Value::as_boolean),
            Some(true)
        );

        // Fresh .csstore with SpringBoard, posterkit.provider, and CollectionsPoster must be preserved
        std::fs::write(
            &csstore,
            b"fresh csstore com.apple.springboard com.apple.posterkit.provider CollectionsPoster",
        )
        .unwrap();
        std::fs::write(&last_build, b"new").unwrap();
        seed_simulator_boot_preferences(&root);
        assert!(
            csstore.exists(),
            "fresh .csstore with CollectionsPoster must be preserved"
        );
        assert!(
            last_build.exists(),
            "LastBuildInfo.plist must be preserved for fresh .csstore"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn seed_boot_preferences_heals_empty_control_center_page0_and_bloated_poster_store() {
        let root = std::env::temp_dir().join(format!(
            "hm_vpm_cc_poster_heal_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);

        // 1. Place poster appex + extensionkitservice on disk so PosterBoard healing is active.
        std::fs::create_dir_all(
            root.join("System/Library/ExtensionKit/Extensions/CollectionsPoster.appex"),
        )
        .unwrap();
        let exkit = root.join(
            "System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice",
        );
        std::fs::create_dir_all(exkit.parent().unwrap()).unwrap();
        std::fs::write(&exkit, b"stub").unwrap();

        // Create a bloated PRBPosterExtensionDataStore with 5 accumulated MercuryPoster configs.
        let prb_store = root.join("private/var/mobile/Library/Application Support/PRBPosterExtensionDataStore");
        let mercury_cfgs = prb_store.join("61/Extensions/com.apple.MercuryPoster/configurations");
        for i in 0..5 {
            std::fs::create_dir_all(mercury_cfgs.join(format!("UUID-{i}"))).unwrap();
        }
        let prb_defaults = root.join(
            "private/var/mobile/Library/Preferences/com.apple.PosterBoard.unprotectedUserDefaults.plist",
        );
        std::fs::create_dir_all(prb_defaults.parent().unwrap()).unwrap();
        std::fs::write(&prb_defaults, b"stale").unwrap();

        // 2. Create a ControlsIconState.plist whose Page 0 is EMPTY while Page 1 has a tile.
        let cc_dir = root.join("private/var/mobile/Library/ControlCenter");
        std::fs::create_dir_all(&cc_dir).unwrap();
        let cc_icon_state = cc_dir.join("ControlsIconState.plist");
        let cc_desired = cc_dir.join("ControlsDesiredIconState.plist");
        std::fs::write(&cc_desired, b"stale").unwrap();
        let mut stale_cc = plist::Dictionary::new();
        stale_cc.insert(
            "iconLists".into(),
            plist::Value::Array(vec![
                plist::Value::Array(vec![]),
                plist::Value::Array(vec![plist::Value::Dictionary(plist::Dictionary::new())]),
            ]),
        );
        plist::Value::Dictionary(stale_cc)
            .to_file_binary(&cc_icon_state)
            .unwrap();

        seed_simulator_boot_preferences(&root);

        // Bloated PRBPosterExtensionDataStore (>4 MercuryPoster configs) must be reset.
        assert!(!prb_store.exists(), "bloated PRBPosterExtensionDataStore must be removed");
        assert!(!prb_defaults.exists(), "stale PosterBoard defaults must be removed");

        // ControlsIconState.plist must now be seeded with a non-empty Page 0 + Pages 1 & 2,
        // and stale ControlsDesiredIconState.plist must be removed.
        assert!(!cc_desired.exists(), "stale ControlsDesiredIconState.plist must be removed");
        let seeded = plist::Value::from_file(&cc_icon_state)
            .unwrap()
            .into_dictionary()
            .unwrap();
        let pages = seeded
            .get("iconLists")
            .and_then(plist::Value::as_array)
            .unwrap();
        assert_eq!(pages.len(), 3);
        let page0 = pages[0].as_array().unwrap();
        assert!(
            page0.len() >= 10,
            "Page 0 (Favorites) must be seeded with native Control Center tiles, got {}",
            page0.len()
        );

        // Re-running with a half-baked PosterBoard store (config dir without `versions/`
        // or missing SQLite DB) must reset the store.
        std::fs::create_dir_all(mercury_cfgs.join("UUID-HALF")).unwrap();
        seed_simulator_boot_preferences(&root);
        assert!(
            !prb_store.exists(),
            "half-baked PRBPosterExtensionDataStore without versions/ or sqlite DB must be removed"
        );

        // Re-running with a valid Page 0 and healthy (<=4 configs + versions/ + sqlite DB)
        // PosterBoard store preserves both AND still writes IconServices FeatureFlags.
        std::fs::create_dir_all(mercury_cfgs.join("UUID-OK/versions/1")).unwrap();
        std::fs::write(prb_store.join("61/dataStore.sqlite3"), b"SQLite format 3\0").unwrap();
        let mut custom_cc = plist::Dictionary::new();
        custom_cc.insert(
            "iconLists".into(),
            plist::Value::Array(vec![plist::Value::Array(vec![plist::Value::String(
                "custom-marker".into(),
            )])]),
        );
        plist::Value::Dictionary(custom_cc)
            .to_file_binary(&cc_icon_state)
            .unwrap();
        let ff_path =
            root.join("private/var/preferences/FeatureFlags/Domain/IconServices.plist");
        let _ = std::fs::remove_file(&ff_path);
        seed_simulator_boot_preferences(&root);
        assert!(prb_store.exists(), "healthy PRBPosterExtensionDataStore must be preserved");
        assert!(
            ff_path.is_file(),
            "IconServices.plist FeatureFlag must be written even when ControlsIconState is already healthy"
        );
        assert!(
            cc_dir.join("ModuleConfiguration.plist").is_file(),
            "ModuleConfiguration.plist must be seeded"
        );
        let after = plist::Value::from_file(&cc_icon_state)
            .unwrap()
            .into_dictionary()
            .unwrap();
        let after_page0 = after
            .get("iconLists")
            .and_then(plist::Value::as_array)
            .unwrap()[0]
            .as_array()
            .unwrap();
        assert_eq!(after_page0.len(), 1);
        assert_eq!(after_page0[0].as_string(), Some("custom-marker"));

        // Degraded partial-migration ControlsIconState (only CC01000* control stubs, 0 modules)
        // must be healed back to the full 3-page layout.
        let mut degraded_elem = plist::Dictionary::new();
        degraded_elem.insert("elementType".into(), plist::Value::String("control".into()));
        let mut degraded_item = plist::Dictionary::new();
        degraded_item.insert(
            "displayIdentifier".into(),
            plist::Value::String("CC01000C-0000-4000-8000-00000000000C".into()),
        );
        degraded_item.insert(
            "elements".into(),
            plist::Value::Array(vec![plist::Value::Dictionary(degraded_elem)]),
        );
        let mut degraded_cc = plist::Dictionary::new();
        degraded_cc.insert(
            "iconLists".into(),
            plist::Value::Array(vec![plist::Value::Array(vec![plist::Value::Dictionary(
                degraded_item,
            )])]),
        );
        plist::Value::Dictionary(degraded_cc)
            .to_file_binary(&cc_icon_state)
            .unwrap();
        seed_simulator_boot_preferences(&root);
        let healed = plist::Value::from_file(&cc_icon_state)
            .unwrap()
            .into_dictionary()
            .unwrap();
        let healed_pages = healed
            .get("iconLists")
            .and_then(plist::Value::as_array)
            .unwrap();
        assert_eq!(healed_pages.len(), 3);
        assert!(healed_pages[0].as_array().unwrap().len() >= 10);
        let list_meta = healed
            .get("listMetadata")
            .and_then(plist::Value::as_dictionary)
            .expect("ControlsIconState.plist must include listMetadata");
        assert_eq!(list_meta.len(), 3);

        // Managed SpringBoard plist must enable SBEnableControlCenterPrototypeFeatures.
        let sb_managed = plist::Value::from_file(
            root.join("private/var/Managed Preferences/mobile/com.apple.springboard.plist"),
        )
        .unwrap()
        .into_dictionary()
        .unwrap();
        assert_eq!(
            sb_managed
                .get("SBEnableControlCenterPrototypeFeatures")
                .and_then(plist::Value::as_boolean),
            Some(true)
        );

        // MobileGestalt cache one-time invalidation (`.mg_cache_v4`): removes stale
        // cache once so MobileGestaltHelper rebuilds it with consistent sysctl +
        // IODeviceTree:/product identity, then preserves subsequent rebuilt caches.
        let mg_path = root.join(
            "private/var/containers/Shared/SystemGroup/systemgroup.com.apple.mobilegestaltcache/Library/Caches/com.apple.MobileGestalt.plist",
        );
        std::fs::create_dir_all(mg_path.parent().unwrap()).unwrap();
        let mut mg_extra = plist::Dictionary::new();
        mg_extra.insert(
            "+3Uf0Pm5F8Xy7Onyvko0vA".into(),
            plist::Value::String("iPhone".into()),
        );
        let mut mg_root = plist::Dictionary::new();
        mg_root.insert("CacheExtra".into(), plist::Value::Dictionary(mg_extra));
        plist::Value::Dictionary(mg_root.clone())
            .to_file_binary(&mg_path)
            .unwrap();
        seed_simulator_boot_preferences(&root);
        assert!(
            !mg_path.exists(),
            "stale MobileGestalt cache must be removed once on .mg_cache_v4"
        );
        assert!(
            root.join("private/var/.mg_cache_v4").is_file(),
            ".mg_cache_v4 stamp must be written"
        );
        // Re-creating MobileGestalt cache simulates MobileGestaltHelper rebuilding it;
        // subsequent boots must preserve it.
        plist::Value::Dictionary(mg_root)
            .to_file_binary(&mg_path)
            .unwrap();
        seed_simulator_boot_preferences(&root);
        assert!(
            mg_path.is_file(),
            "fresh MobileGestalt cache must be preserved after .mg_cache_v4 stamp exists"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_uncompiled_launchd_jobs_preserves_bundle_keyed_xpc_services() {
        let root = std::env::temp_dir().join(format!(
            "hm_vpm_xpc_services_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let cache_dir = root.join("System/Library/Caches/harmonios");
        let xpc_dir = root.join("System/Library/xpc");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&xpc_dir).unwrap();

        let manifest = r#"{"targets":[
            {"guestPath":"/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc/extensionkitservice"},
            {"guestPath":"/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc/SBRendererService"}
        ]}"#;
        std::fs::write(cache_dir.join("ios-system-targets.json"), manifest).unwrap();

        let mut xpc_services = plist::Dictionary::new();
        // 1. Bundle-keyed XPCService using relative `_executablePath`
        let mut exkit = plist::Dictionary::new();
        exkit.insert(
            "_executablePath".into(),
            plist::Value::String("extensionkitservice".into()),
        );
        xpc_services.insert(
            "/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc".into(),
            plist::Value::Dictionary(exkit),
        );
        // 2. Bundle-keyed XPCService using `_infoPlist.CFBundleExecutable`
        let mut sb_info = plist::Dictionary::new();
        sb_info.insert(
            "CFBundleExecutable".into(),
            plist::Value::String("SBRendererService".into()),
        );
        let mut sb_render = plist::Dictionary::new();
        sb_render.insert("_infoPlist".into(), plist::Value::Dictionary(sb_info));
        xpc_services.insert(
            "/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc".into(),
            plist::Value::Dictionary(sb_render),
        );
        // 3. `/Applications/` XPCService (PosterPlatformSupportBundleService)
        let mut pps = plist::Dictionary::new();
        pps.insert(
            "BundleProgram".into(),
            plist::Value::String("PosterPlatformSupportBundleService".into()),
        );
        xpc_services.insert(
            "/Applications/PosterBoard.app/XPCServices/PosterPlatformSupportBundleService.xpc".into(),
            plist::Value::Dictionary(pps),
        );
        // 4. Uncompiled XPCService must still be pruned
        let mut uncompiled = plist::Dictionary::new();
        uncompiled.insert(
            "_executablePath".into(),
            plist::Value::String("UncompiledHelper".into()),
        );
        xpc_services.insert(
            "/System/Library/PrivateFrameworks/Missing.framework/XPCServices/UncompiledHelper.xpc".into(),
            plist::Value::Dictionary(uncompiled),
        );

        let mut doc = plist::Dictionary::new();
        doc.insert("XPCServices".into(), plist::Value::Dictionary(xpc_services));
        plist::Value::Dictionary(doc)
            .to_file_binary(xpc_dir.join("launchd.plist"))
            .unwrap();

        let root_c = std::ffi::CString::new(root.to_str().unwrap()).unwrap();
        let removed = unsafe { hm_vpm_prune_uncompiled_launchd_jobs(root_c.as_ptr()) };
        assert_eq!(removed, 1, "only the uncompiled XPCService should be pruned");

        let pruned = plist::Value::from_file(xpc_dir.join("launchd.plist"))
            .unwrap()
            .into_dictionary()
            .unwrap();
        let got = pruned
            .get("XPCServices")
            .and_then(plist::Value::as_dictionary)
            .unwrap();
        assert!(got.contains_key(
            "/System/Library/Frameworks/ExtensionFoundation.framework/XPCServices/extensionkitservice.xpc"
        ));
        assert!(got.contains_key(
            "/System/Library/PrivateFrameworks/PaperBoardUI.framework/XPCServices/SBRendererService.xpc"
        ));
        assert!(got.contains_key(
            "/Applications/PosterBoard.app/XPCServices/PosterPlatformSupportBundleService.xpc"
        ));
        assert!(!got.contains_key(
            "/System/Library/PrivateFrameworks/Missing.framework/XPCServices/UncompiledHelper.xpc"
        ));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn va_slot_capacity_legacy_55_slot_cap_and_shared_text_100_plus_uncapping() {
        static CAP_LOCK: Mutex<()> = Mutex::new(());
        let _guard = CAP_LOCK.lock().unwrap();

        // 1. Legacy 55-slot cache mode
        hm_vpm_set_va_slot_capacity(false, 40, LEGACY_VA_SLOT_CAP);
        assert!(!hm_vpm_is_shared_text_active());
        assert_eq!(hm_vpm_va_slots_used(), 40);
        assert_eq!(hm_vpm_va_slots_max(), 55);
        assert!(!is_under_legacy_va_slot_pressure());
        assert!(can_spawn_background_daemon(54));
        assert!(!can_spawn_background_daemon(55));
        assert!(!can_spawn_background_daemon(100));

        // Legacy pressure kicks in at >= 52 / 55 slots
        hm_vpm_set_va_slot_capacity(false, 52, LEGACY_VA_SLOT_CAP);
        assert!(is_under_legacy_va_slot_pressure());

        // 2. Shared-TEXT mode active: lifts legacy 55-slot cap to 512 slots (100-250+ procs)
        hm_vpm_set_va_slot_capacity(true, 160, SHARED_TEXT_VA_SLOT_CAP);
        assert!(hm_vpm_is_shared_text_active());
        assert_eq!(hm_vpm_va_slots_used(), 160);
        assert_eq!(hm_vpm_va_slots_max(), 512);
        assert!(!is_under_legacy_va_slot_pressure());
        assert!(can_spawn_background_daemon(55));
        assert!(can_spawn_background_daemon(150));
        assert!(can_spawn_background_daemon(250));
        assert!(!can_spawn_background_daemon(512));

        // Zero max_slots defaults safely based on shared_text_active
        hm_vpm_set_va_slot_capacity(true, 120, 0);
        assert_eq!(effective_max_process_slots(), SHARED_TEXT_VA_SLOT_CAP);
        assert!(can_spawn_background_daemon(200));

        // Restore legacy default for other tests
        hm_vpm_set_va_slot_capacity(false, 0, LEGACY_VA_SLOT_CAP);
    }
}
