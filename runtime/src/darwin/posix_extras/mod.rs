//! Stateful Darwin concurrency, timer, process, SysV IPC, and POSIX AIO syscalls.
//!
//! Covers:
//! - All 13 `BsdthreadCtlOp` operations (`__bsdthread_ctl`, 478)
//! - All 11 `WorkIntervalOp` operations (`__work_interval_ctl`, 499)
//! - All 9 `WorkqOp` operations (`workq_kernreturn`, 368)
//! - Interval timers (`setitimer` 83, `getitimer` 86)
//! - Pthread cancellation (`__pthread_markcancel` 332, `__pthread_canceled` 333)
//! - Mach eventlink (`mach_eventlink_signal` 496, `mach_eventlink_wait_until` 497,
//!   `mach_eventlink_signal_wait_until` 498)
//! - Supplementary groups (`getgroups` 79, `setgroups` 80, `setsgroups` 287,
//!   `getsgroups` 288, `setwgroups` 289, `getwgroups` 290) and priority
//!   (`setpriority` 96, `getpriority` 100)
//! - Clock / NTP / bridge time (`adjtime` 140, `ntp_adjtime` 527, `ntp_gettime` 528,
//!   `__mach_bridge_remote_time` 531)
//! - SysV IPC: shared memory (`shmget`/`shmat`/`shmdt`/`shmctl`/`shmsys`),
//!   semaphores (`semget`/`semop`/`semctl`/`semsys`), and message queues
//!   (`msgget`/`msgsnd`/`msgrcv`/`msgctl`/`msgsys`)
//! - POSIX AIO (`aio_read`/`aio_write`/`aio_readv`/`aio_writev`/`aio_fsync`/
//!   `aio_error`/`aio_return`/`aio_cancel`/`aio_suspend`/`lio_listio`)

use super::abi::{ClockKind, Errno, IdentityPort};
use super::{threads, vpm_proc, Process};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

mod aio;
mod sysv_ipc;
#[cfg(test)]
mod tests;
mod threading;
mod timers_sync;

pub(crate) use aio::{
    aio_cancel, aio_error, aio_fsync, aio_read, aio_readv, aio_return, aio_suspend, aio_write,
    aio_writev, lio_listio,
};
pub(crate) use sysv_ipc::{
    msgctl, msgget, msgrcv, msgsnd, msgsys, semctl, semget, semop, semsys, shmat, shmctl, shmdt,
    shmget, shmsys,
};
pub(crate) use threading::{bsdthread_ctl, work_interval_ctl, workq_kernreturn};
pub(crate) use timers_sync::{
    adjtime, getgroups, getitimer, getpriority, getsgroups, getwgroups, mach_bridge_remote_time,
    mach_eventlink_signal, mach_eventlink_signal_wait_until, mach_eventlink_wait_until,
    ntp_adjtime, ntp_gettime, pthread_canceled, pthread_markcancel, setgroups, setitimer,
    setpriority, setsgroups, setwgroups,
};

// ============================================================================
// Common helpers
// ============================================================================

pub(super) fn host_parallelism() -> u64 {
    static PARALLELISM: OnceLock<u64> = OnceLock::new();
    *PARALLELISM.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|count| count.get() as u64)
            .unwrap_or(1)
    })
}

pub(super) fn current_thread_key(process: &Process) -> u64 {
    threads::port(process)
        .map(u64::from)
        .unwrap_or_else(|| IdentityPort::Thread.as_u64())
}

pub(super) fn resolve_thread_key(process: &Process, port_arg: u64) -> u64 {
    if port_arg != 0 {
        port_arg
    } else {
        current_thread_key(process)
    }
}

pub(super) fn copy_in_bytes(process: &Process, addr: u64, dst: &mut [u8]) -> Result<(), u32> {
    if dst.is_empty() {
        return Ok(());
    }
    if addr == 0 {
        return Err(Errno::Efault.code());
    }
    let Some(read) = process.copy_in else {
        return Err(Errno::Efault.code());
    };
    if unsafe { read(process.host_context, addr, dst.as_mut_ptr(), dst.len()) } != 0 {
        Err(Errno::Efault.code())
    } else {
        Ok(())
    }
}

pub(super) fn copy_out_bytes(process: &Process, addr: u64, src: &[u8]) -> Result<(), u32> {
    if src.is_empty() {
        return Ok(());
    }
    if addr == 0 {
        return Err(Errno::Efault.code());
    }
    let Some(write) = process.copy_out else {
        return Err(Errno::Efault.code());
    };
    if unsafe { write(process.host_context, addr, src.as_ptr(), src.len()) } != 0 {
        Err(Errno::Efault.code())
    } else {
        Ok(())
    }
}

pub(super) fn read_clock_ns(process: &Process, kind: ClockKind) -> u64 {
    if let Some(clock) = process.clock {
        let mut value = 0u64;
        if unsafe { clock(process.host_context, kind.raw(), &mut value) } == 0 {
            return value;
        }
    }
    match kind {
        ClockKind::Realtime => SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64,
        ClockKind::Monotonic | ClockKind::Continuous => {
            static EPOCH: OnceLock<Instant> = OnceLock::new();
            let start = EPOCH.get_or_init(Instant::now);
            start.elapsed().as_nanos() as u64
        }
    }
}

pub(super) fn realtime_sec(process: &Process) -> i64 {
    (read_clock_ns(process, ClockKind::Realtime) / 1_000_000_000) as i64
}

pub(super) fn read_le_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

pub(super) fn read_le_i16(buf: &[u8], off: usize) -> i16 {
    i16::from_le_bytes([buf[off], buf[off + 1]])
}

pub(super) fn read_le_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

pub(super) fn read_le_i32(buf: &[u8], off: usize) -> i32 {
    i32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

pub(super) fn read_le_u64(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

pub(super) fn read_le_i64(buf: &[u8], off: usize) -> i64 {
    i64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

// ============================================================================
// Per-process state container
// ============================================================================

#[derive(Default)]
#[allow(dead_code)]
pub(super) struct ThreadQosState {
    pub(super) qos: u64,
    pub(super) voucher: u32,
    pub(super) set_self_flags: u64,
    pub(super) overrides: Vec<(u64, u64)>, // (resource, priority)
    pub(super) dispatch_override: u64,
    pub(super) async_overrides: HashMap<u64, u64>, // resource -> priority
    pub(super) workq_allow_kill: bool,
    pub(super) dispatch_apply_attr: u64,
}

impl ThreadQosState {
    fn effective_qos(&self) -> u64 {
        let mut eff = self.qos.max(self.dispatch_override);
        for &(_, prio) in &self.overrides {
            eff = eff.max(prio);
        }
        for &prio in self.async_overrides.values() {
            eff = eff.max(prio);
        }
        eff
    }
}

#[derive(Default)]
#[allow(dead_code)]
pub(super) struct BsdthreadState {
    pub(super) threads: HashMap<u64, ThreadQosState>,
    pub(super) workq_allow_sigmask: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(super) struct WorkIntervalNotify {
    pub(super) start: u64,
    pub(super) finish: u64,
    pub(super) deadline: u64,
    pub(super) next_start: u64,
    pub(super) notify_flags: u32,
    pub(super) create_flags: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(super) struct WorkIntervalInstance {
    pub(super) id: u64,
    pub(super) start: u64,
    pub(super) finish: u64,
    pub(super) deadline: u64,
    pub(super) complexity: u64,
    pub(super) flags: u32,
}

#[allow(dead_code)]
pub(super) struct WorkIntervalEntry {
    pub(super) id: u64,
    pub(super) port: u32,
    pub(super) create_flags: u32,
    pub(super) name: String,
    pub(super) workload_id: u64,
    pub(super) workload_flags: u32,
    pub(super) last_notify: Option<WorkIntervalNotify>,
    pub(super) instances: HashMap<u64, WorkIntervalInstance>,
}

pub(super) struct WorkIntervalState {
    pub(super) next_id: u64,
    pub(super) next_instance_id: u64,
    pub(super) intervals: HashMap<u64, WorkIntervalEntry>,
    pub(super) joined: HashMap<u64, u64>, // thread_key -> interval_id
}

impl Default for WorkIntervalState {
    fn default() -> Self {
        Self {
            next_id: 1,
            next_instance_id: 1,
            intervals: HashMap::new(),
            joined: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[allow(dead_code)]
pub(super) struct WorkqDispatchConfig {
    pub(super) version: u32,
    pub(super) flags: u32,
    pub(super) raw: [u8; 24],
    pub(super) len: usize,
}

#[derive(Default)]
#[allow(dead_code)]
pub(super) struct WorkqState {
    pub(super) event_manager_priority: u32,
    pub(super) dispatch_config: Option<WorkqDispatchConfig>,
    pub(super) active_workers: u32,
    pub(super) return_count: u64,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ItimerSlot {
    pub(super) interval_us: u64,
    pub(super) deadline_ns: u64,
}

#[derive(Clone, Copy)]
#[allow(dead_code)]
pub(super) struct CancelState {
    pub(super) enabled: bool,
    pub(super) async_mode: bool,
    pub(super) pending: bool,
}

impl Default for CancelState {
    fn default() -> Self {
        Self {
            enabled: true,
            async_mode: false,
            pending: false,
        }
    }
}

#[derive(Default)]
pub(super) struct EventlinkEntry {
    pub(super) signal_count: u64,
}

#[derive(Default)]
pub(super) struct GroupState {
    pub(super) groups: Option<Vec<u32>>,
    pub(super) sgroups: Vec<u8>,
    pub(super) wgroups: Vec<u8>,
}

pub(super) struct NtpState {
    pub(super) adj_sec: i64,
    pub(super) adj_usec: i32,
    pub(super) offset: i64,
    pub(super) freq: i64,
    pub(super) maxerror: i64,
    pub(super) esterror: i64,
    pub(super) status: i32,
    pub(super) constant: i64,
    pub(super) tai: i64,
}

impl Default for NtpState {
    fn default() -> Self {
        Self {
            adj_sec: 0,
            adj_usec: 0,
            offset: 0,
            freq: 0,
            maxerror: 500_000,
            esterror: 16_000,
            status: 0,
            constant: 2,
            tai: 37,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct IpcPerm {
    pub(super) uid: u32,
    pub(super) gid: u32,
    pub(super) cuid: u32,
    pub(super) cgid: u32,
    pub(super) mode: u16,
    pub(super) seq: u16,
    pub(super) key: i32,
}

impl IpcPerm {
    fn from_process(process: &Process, key: i32, mode: u16, seq: u16) -> Self {
        let cred = vpm_proc::cred_of(process);
        Self {
            uid: cred.euid,
            gid: cred.egid,
            cuid: cred.euid,
            cgid: cred.egid,
            mode: mode & 0o777,
            seq,
            key,
        }
    }

    fn encode(&self) -> [u8; 24] {
        let mut out = [0u8; 24];
        out[0..4].copy_from_slice(&self.uid.to_le_bytes());
        out[4..8].copy_from_slice(&self.gid.to_le_bytes());
        out[8..12].copy_from_slice(&self.cuid.to_le_bytes());
        out[12..16].copy_from_slice(&self.cgid.to_le_bytes());
        out[16..18].copy_from_slice(&self.mode.to_le_bytes());
        out[18..20].copy_from_slice(&self.seq.to_le_bytes());
        out[20..24].copy_from_slice(&self.key.to_le_bytes());
        out
    }

    fn apply_ipc_set(&mut self, bytes: &[u8]) {
        self.uid = read_le_u32(bytes, 0);
        self.gid = read_le_u32(bytes, 4);
        self.mode = read_le_u16(bytes, 16) & 0o777;
    }
}

pub(super) struct ShmSegment {
    pub(super) id: i32,
    pub(super) key: i32,
    pub(super) perm: IpcPerm,
    pub(super) size: usize,
    pub(super) lpid: u32,
    pub(super) cpid: u32,
    pub(super) nattch: u16,
    pub(super) atime: i64,
    pub(super) dtime: i64,
    pub(super) ctime: i64,
    pub(super) marked_rmid: bool,
    pub(super) backing: Option<Box<[u8]>>,
}

pub(super) struct ShmAttachment {
    pub(super) shmid: i32,
    pub(super) size: u64,
    pub(super) via_vm_map: bool,
}

pub(super) struct SysvShmTable {
    pub(super) next_id: i32,
    pub(super) segments: HashMap<i32, ShmSegment>,
    pub(super) attachments: HashMap<u64, ShmAttachment>,
}

impl Default for SysvShmTable {
    fn default() -> Self {
        Self {
            next_id: 1,
            segments: HashMap::new(),
            attachments: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct SemEntry {
    pub(super) val: u16,
    pub(super) pid: u32,
    pub(super) ncnt: u16,
    pub(super) zcnt: u16,
}

pub(super) struct SemSet {
    pub(super) id: i32,
    pub(super) key: i32,
    pub(super) perm: IpcPerm,
    pub(super) sems: Vec<SemEntry>,
    pub(super) otime: i64,
    pub(super) ctime: i64,
    pub(super) undo_adj: HashMap<(u32, usize), i32>,
}

pub(super) struct SysvSemTable {
    pub(super) next_id: i32,
    pub(super) sets: HashMap<i32, SemSet>,
}

impl Default for SysvSemTable {
    fn default() -> Self {
        Self {
            next_id: 1,
            sets: HashMap::new(),
        }
    }
}

pub(super) struct MsgQueue {
    pub(super) id: i32,
    pub(super) key: i32,
    pub(super) perm: IpcPerm,
    pub(super) qbytes: usize,
    pub(super) cbytes: usize,
    pub(super) lspid: u32,
    pub(super) lrpid: u32,
    pub(super) stime: i64,
    pub(super) rtime: i64,
    pub(super) ctime: i64,
    pub(super) messages: VecDeque<(i64, Vec<u8>)>,
}

pub(super) struct SysvMsgTable {
    pub(super) next_id: i32,
    pub(super) queues: HashMap<i32, MsgQueue>,
}

impl Default for SysvMsgTable {
    fn default() -> Self {
        Self {
            next_id: 1,
            queues: HashMap::new(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct AioCompletion {
    pub(super) fd: i32,
    pub(super) errno: u32,
    pub(super) bytes: usize,
}

/// Thread-safe per-process state for extended Darwin/POSIX syscalls.
pub(crate) struct State {
    pub(super) bsdthread: Mutex<BsdthreadState>,
    pub(super) work_intervals: Mutex<WorkIntervalState>,
    pub(super) workq: Mutex<WorkqState>,
    pub(super) itimers: Mutex<[ItimerSlot; 3]>,
    pub(super) cancels: Mutex<HashMap<u64, CancelState>>,
    pub(super) eventlinks: Mutex<HashMap<u32, Arc<(Mutex<EventlinkEntry>, Condvar)>>>,
    pub(super) groups: Mutex<GroupState>,
    pub(super) priorities: Mutex<HashMap<(i32, u64), i32>>,
    pub(super) ntp: Mutex<NtpState>,
    pub(super) sysv_shm: Mutex<SysvShmTable>,
    pub(super) sysv_sem: Mutex<SysvSemTable>,
    pub(super) sysv_sem_cv: Condvar,
    pub(super) sysv_msg: Mutex<SysvMsgTable>,
    pub(super) sysv_msg_cv: Condvar,
    pub(super) aio: Mutex<HashMap<u64, AioCompletion>>,
}

impl Default for State {
    fn default() -> Self {
        Self::new()
    }
}

impl State {
    pub(crate) fn new() -> Self {
        Self {
            bsdthread: Mutex::new(BsdthreadState::default()),
            work_intervals: Mutex::new(WorkIntervalState::default()),
            workq: Mutex::new(WorkqState::default()),
            itimers: Mutex::new([ItimerSlot::default(); 3]),
            cancels: Mutex::new(HashMap::new()),
            eventlinks: Mutex::new(HashMap::new()),
            groups: Mutex::new(GroupState::default()),
            priorities: Mutex::new(HashMap::new()),
            ntp: Mutex::new(NtpState::default()),
            sysv_shm: Mutex::new(SysvShmTable::default()),
            sysv_sem: Mutex::new(SysvSemTable::default()),
            sysv_sem_cv: Condvar::new(),
            sysv_msg: Mutex::new(SysvMsgTable::default()),
            sysv_msg_cv: Condvar::new(),
            aio: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(super) fn work_interval_snapshot(&self, id: u64) -> Option<(u32, u32, String, u64, u32)> {
        let guard = self
            .work_intervals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.intervals.get(&id).map(|e| {
            (
                e.port,
                e.create_flags,
                e.name.clone(),
                e.workload_id,
                e.workload_flags,
            )
        })
    }

    #[allow(dead_code)]
    pub(crate) fn work_interval_lookup_by_id(&self, id: u64) -> Option<(u64, u32, u32)> {
        if id == 0 {
            return None;
        }
        let guard = self
            .work_intervals
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .intervals
            .get(&id)
            .map(|e| (e.id, e.port, e.create_flags))
    }

    #[allow(dead_code)]
    pub(crate) fn apply_sysv_sem_undo_for_pid(&self, pid: u32) {
        let mut table = self.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for set in table.sets.values_mut() {
            let keys: Vec<(u32, usize)> = set
                .undo_adj
                .keys()
                .copied()
                .filter(|&(p, _)| p == pid)
                .collect();
            for key in keys {
                if let Some(adj) = set.undo_adj.remove(&key) {
                    if let Some(sem) = set.sems.get_mut(key.1) {
                        let next = (i32::from(sem.val) + adj).clamp(0, sysv_ipc::SEMVMX);
                        sem.val = next as u16;
                        changed = true;
                    }
                }
            }
        }
        if changed {
            self.sysv_sem_cv.notify_all();
        }
    }
}

