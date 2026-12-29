use super::{
    copy_in_bytes, copy_out_bytes, read_le_i16, read_le_u16, read_le_u64, realtime_sec, IpcPerm,
    MsgQueue, SemEntry, SemSet, ShmAttachment, ShmSegment, State,
};
use crate::darwin::abi::{Errno, ARM64_PAGE_MASK};
use crate::darwin::{Process, TrapFrame};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::time::Duration;

// ============================================================================
// 9. SysV IPC (Shared Memory, Semaphores, Message Queues)
// ============================================================================

const IPC_PRIVATE: i32 = 0;
pub(super) const IPC_CREAT: u32 = 0o1000;
const IPC_EXCL: u32 = 0o2000;
pub(super) const IPC_NOWAIT: u32 = 0o4000;
pub(super) const IPC_RMID: i32 = 0;
const IPC_SET: i32 = 1;
pub(super) const IPC_STAT: i32 = 2;

const SHM_RDONLY: u32 = 0o10000;
const SHM_RND: u32 = 0o20000;
const MAX_SHM_SIZE: usize = 256 * 1024 * 1024;
const VM_FLAGS_ANYWHERE: u32 = 1;

const SEM_GETNCNT: i32 = 3;
const SEM_GETPID: i32 = 4;
pub(super) const SEM_GETVAL: i32 = 5;
const SEM_GETALL: i32 = 6;
const SEM_GETZCNT: i32 = 7;
pub(super) const SEM_SETVAL: i32 = 8;
const SEM_SETALL: i32 = 9;
const SEM_UNDO: i16 = 0o10000;
pub(super) const SEMVMX: i32 = 32767;
const MAX_NSEMS: usize = 250;
const MAX_NSOPS: usize = 32;

const MSG_NOERROR: u32 = 0o10000;
const DEFAULT_MSG_QBYTES: usize = 65536;
const MAX_MSG_SIZE: usize = 65536;

fn shift_sysv_frame(frame: &TrapFrame) -> TrapFrame {
    let mut shifted = *frame;
    shifted.arguments[..7].copy_from_slice(&frame.arguments[1..8]);
    shifted.arguments[7] = 0;
    shifted
}

// --- 9a. SysV Shared Memory ---

pub(crate) fn shmget(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let key = frame.arguments[0] as i32;
    let size = frame.arguments[1] as usize;
    let shmflg = frame.arguments[2] as u32;
    let now = realtime_sec(process);

    let mut table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
    if key != IPC_PRIVATE {
        if let Some(existing) = table
            .segments
            .values()
            .find(|s| s.key == key && !s.marked_rmid)
        {
            if (shmflg & (IPC_CREAT | IPC_EXCL)) == (IPC_CREAT | IPC_EXCL) {
                return Err(Errno::Eexist.code());
            }
            if size > existing.size {
                return Err(Errno::Einval.code());
            }
            return Ok(existing.id as u64);
        }
        if (shmflg & IPC_CREAT) == 0 {
            return Err(Errno::Enoent.code());
        }
    }

    if size == 0 {
        return Err(Errno::Einval.code());
    }
    if size > MAX_SHM_SIZE {
        return Err(Errno::Enomem.code());
    }

    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    let perm = IpcPerm::from_process(process, key, (shmflg & 0o777) as u16, id as u16);
    table.segments.insert(
        id,
        ShmSegment {
            id,
            key,
            perm,
            size,
            lpid: 0,
            cpid: process.pid,
            nattch: 0,
            atime: 0,
            dtime: 0,
            ctime: now,
            marked_rmid: false,
            backing: None,
        },
    );
    Ok(id as u64)
}

pub(crate) fn shmat(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let shmid = frame.arguments[0] as i32;
    let shmaddr = frame.arguments[1];
    let shmflg = frame.arguments[2] as u32;
    let now = realtime_sec(process);
    let prot = if (shmflg & SHM_RDONLY) != 0 {
        1u32
    } else {
        3u32
    };

    let mut table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
    let Some(seg) = table.segments.get_mut(&shmid) else {
        return Err(Errno::Einval.code());
    };

    let map_size = (seg.size as u64)
        .checked_add(ARM64_PAGE_MASK)
        .map(|n| n & !ARM64_PAGE_MASK)
        .ok_or(Errno::Enomem.code())?;

    let (addr, via_vm_map) = if let Some(vm_map) = process.vm_map {
        let mut target = if shmaddr != 0 && (shmflg & SHM_RND) != 0 {
            shmaddr & !ARM64_PAGE_MASK
        } else {
            shmaddr
        };
        if target != 0 && (target & ARM64_PAGE_MASK) != 0 {
            return Err(Errno::Einval.code());
        }
        let vm_flags = if target == 0 { VM_FLAGS_ANYWHERE } else { 0 };
        let rc = unsafe {
            vm_map(
                process.host_context,
                &mut target,
                map_size,
                ARM64_PAGE_MASK,
                vm_flags,
                prot,
            )
        };
        if rc != 0 {
            return Err(Errno::Enomem.code());
        }
        (target, true)
    } else {
        let backing = seg
            .backing
            .get_or_insert_with(|| vec![0u8; seg.size].into_boxed_slice());
        (backing.as_ptr() as u64, false)
    };

    seg.nattch = seg.nattch.saturating_add(1);
    seg.lpid = process.pid;
    seg.atime = now;
    table.attachments.insert(
        addr,
        ShmAttachment {
            shmid,
            size: map_size,
            via_vm_map,
        },
    );
    Ok(addr)
}

pub(crate) fn shmdt(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let addr = frame.arguments[0];
    let now = realtime_sec(process);
    let mut table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
    let Some(att) = table.attachments.remove(&addr) else {
        return Err(Errno::Einval.code());
    };
    if att.via_vm_map {
        if let Some(dealloc) = process.vm_deallocate {
            unsafe {
                let _ = dealloc(process.host_context, addr, att.size);
            }
        }
    }
    let remove_seg = if let Some(seg) = table.segments.get_mut(&att.shmid) {
        seg.nattch = seg.nattch.saturating_sub(1);
        seg.lpid = process.pid;
        seg.dtime = now;
        seg.marked_rmid && seg.nattch == 0
    } else {
        false
    };
    if remove_seg {
        table.segments.remove(&att.shmid);
    }
    Ok(0)
}

pub(crate) fn shmctl(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let shmid = frame.arguments[0] as i32;
    let cmd = frame.arguments[1] as i32;
    let buf_ptr = frame.arguments[2];
    let now = realtime_sec(process);

    match cmd {
        IPC_STAT => {
            let encoded = {
                let table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
                let Some(seg) = table.segments.get(&shmid) else {
                    return Err(Errno::Einval.code());
                };
                let mut out = [0u8; 76];
                out[0..24].copy_from_slice(&seg.perm.encode());
                out[24..32].copy_from_slice(&(seg.size as u64).to_le_bytes());
                out[32..36].copy_from_slice(&seg.lpid.to_le_bytes());
                out[36..40].copy_from_slice(&seg.cpid.to_le_bytes());
                out[40..42].copy_from_slice(&seg.nattch.to_le_bytes());
                out[44..52].copy_from_slice(&seg.atime.to_le_bytes());
                out[52..60].copy_from_slice(&seg.dtime.to_le_bytes());
                out[60..68].copy_from_slice(&seg.ctime.to_le_bytes());
                out
            };
            copy_out_bytes(process, buf_ptr, &encoded)?;
            Ok(0)
        }
        IPC_SET => {
            let mut raw = [0u8; 76];
            copy_in_bytes(process, buf_ptr, &mut raw)?;
            let mut table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
            let Some(seg) = table.segments.get_mut(&shmid) else {
                return Err(Errno::Einval.code());
            };
            seg.perm.apply_ipc_set(&raw[0..24]);
            seg.ctime = now;
            Ok(0)
        }
        IPC_RMID => {
            let mut table = state.sysv_shm.lock().unwrap_or_else(|e| e.into_inner());
            let Some(seg) = table.segments.get_mut(&shmid) else {
                return Err(Errno::Einval.code());
            };
            seg.marked_rmid = true;
            if seg.nattch == 0 {
                table.segments.remove(&shmid);
            }
            Ok(0)
        }
        _ => Err(Errno::Einval.code()),
    }
}

pub(crate) fn shmsys(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let shifted = shift_sysv_frame(frame);
    match frame.arguments[0] as u32 {
        0 => shmat(process, state, &shifted),
        1 | 4 => shmctl(process, state, &shifted),
        2 => shmdt(process, state, &shifted),
        3 => shmget(process, state, &shifted),
        _ => Err(Errno::Einval.code()),
    }
}

// --- 9b. SysV Semaphores ---

pub(crate) fn semget(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let key = frame.arguments[0] as i32;
    let nsems = frame.arguments[1] as i32;
    let semflg = frame.arguments[2] as u32;
    let now = realtime_sec(process);

    let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
    if key != IPC_PRIVATE {
        if let Some(existing) = table.sets.values().find(|s| s.key == key) {
            if (semflg & (IPC_CREAT | IPC_EXCL)) == (IPC_CREAT | IPC_EXCL) {
                return Err(Errno::Eexist.code());
            }
            if nsems < 0 || (nsems as usize) > existing.sems.len() {
                return Err(Errno::Einval.code());
            }
            return Ok(existing.id as u64);
        }
        if (semflg & IPC_CREAT) == 0 {
            return Err(Errno::Enoent.code());
        }
    }

    if nsems <= 0 || (nsems as usize) > MAX_NSEMS {
        return Err(Errno::Einval.code());
    }

    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    let perm = IpcPerm::from_process(process, key, (semflg & 0o777) as u16, id as u16);
    table.sets.insert(
        id,
        SemSet {
            id,
            key,
            perm,
            sems: vec![SemEntry::default(); nsems as usize],
            otime: 0,
            ctime: now,
            undo_adj: HashMap::new(),
        },
    );
    Ok(id as u64)
}

pub(crate) fn semop(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let semid = frame.arguments[0] as i32;
    let sops_ptr = frame.arguments[1];
    let nsops = frame.arguments[2] as usize;
    if nsops == 0 {
        return Ok(0);
    }
    if nsops > MAX_NSOPS {
        return Err(Errno::E2big.code());
    }

    let mut raw = vec![0u8; nsops * 6];
    copy_in_bytes(process, sops_ptr, &mut raw)?;
    let mut ops = Vec::with_capacity(nsops);
    for chunk in raw.chunks_exact(6) {
        ops.push((
            read_le_u16(chunk, 0) as usize,
            read_le_i16(chunk, 2),
            read_le_i16(chunk, 4),
        ));
    }

    let mut waited = false;
    loop {
        let now = realtime_sec(process);
        let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
        let Some(set) = table.sets.get_mut(&semid) else {
            return Err(if waited {
                Errno::Eidrm.code()
            } else {
                Errno::Einval.code()
            });
        };

        let mut trial: Vec<i32> = set.sems.iter().map(|s| i32::from(s.val)).collect();
        let mut block_target: Option<(usize, bool, bool)> = None; // (idx, is_zero, nowait)

        for &(num, op, flg) in &ops {
            if num >= trial.len() {
                return Err(Errno::Efbig.code());
            }
            let nowait = (flg as u32 & IPC_NOWAIT) != 0;
            if op > 0 {
                let next = trial[num] + i32::from(op);
                if next > SEMVMX {
                    return Err(Errno::Erange.code());
                }
                trial[num] = next;
            } else if op < 0 {
                let need = -i32::from(op);
                if trial[num] < need {
                    block_target = Some((num, false, nowait));
                    break;
                }
                trial[num] -= need;
            } else if trial[num] != 0 {
                block_target = Some((num, true, nowait));
                break;
            }
        }

        if let Some((idx, is_zero, nowait)) = block_target {
            if nowait {
                return Err(Errno::Eagain.code());
            }
            if process.stopping.load(Ordering::Acquire) {
                return Err(Errno::Eintr.code());
            }
            if is_zero {
                set.sems[idx].zcnt = set.sems[idx].zcnt.saturating_add(1);
            } else {
                set.sems[idx].ncnt = set.sems[idx].ncnt.saturating_add(1);
            }
            drop(table);

            let hooks = process.wait_leave.zip(process.wait_enter);
            if let Some((leave, _)) = hooks {
                unsafe { leave() };
            }
            let guard = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            let mut guard = state
                .sysv_sem_cv
                .wait_timeout(guard, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
            if let Some(set) = guard.sets.get_mut(&semid) {
                if let Some(sem) = set.sems.get_mut(idx) {
                    if is_zero {
                        sem.zcnt = sem.zcnt.saturating_sub(1);
                    } else {
                        sem.ncnt = sem.ncnt.saturating_sub(1);
                    }
                }
            }
            drop(guard);
            if let Some((_, enter)) = hooks {
                unsafe { enter() };
            }
            waited = true;
            continue;
        }

        // Commit all semaphore updates atomically.
        for (idx, val) in trial.into_iter().enumerate() {
            set.sems[idx].val = val as u16;
        }
        for &(num, op, flg) in &ops {
            set.sems[num].pid = process.pid;
            if (flg & SEM_UNDO) != 0 && op != 0 {
                let adj = set.undo_adj.entry((process.pid, num)).or_insert(0);
                *adj -= i32::from(op);
            }
        }
        set.otime = now;
        state.sysv_sem_cv.notify_all();
        return Ok(0);
    }
}

pub(crate) fn semctl(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let semid = frame.arguments[0] as i32;
    let semnum = frame.arguments[1] as i32;
    let cmd = frame.arguments[2] as i32;
    let arg = frame.arguments[3];
    let now = realtime_sec(process);

    match cmd {
        IPC_RMID => {
            let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            if table.sets.remove(&semid).is_none() {
                return Err(Errno::Einval.code());
            }
            state.sysv_sem_cv.notify_all();
            Ok(0)
        }
        IPC_STAT => {
            let encoded = {
                let table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
                let Some(set) = table.sets.get(&semid) else {
                    return Err(Errno::Einval.code());
                };
                let mut out = [0u8; 72];
                out[0..24].copy_from_slice(&set.perm.encode());
                out[28..30].copy_from_slice(&(set.sems.len() as u16).to_le_bytes());
                out[32..40].copy_from_slice(&set.otime.to_le_bytes());
                out[44..52].copy_from_slice(&set.ctime.to_le_bytes());
                out
            };
            copy_out_bytes(process, arg, &encoded)?;
            Ok(0)
        }
        IPC_SET => {
            let mut raw = [0u8; 72];
            copy_in_bytes(process, arg, &mut raw)?;
            let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = table.sets.get_mut(&semid) else {
                return Err(Errno::Einval.code());
            };
            set.perm.apply_ipc_set(&raw[0..24]);
            set.ctime = now;
            Ok(0)
        }
        SEM_GETVAL | SEM_GETPID | SEM_GETNCNT | SEM_GETZCNT => {
            let table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = table.sets.get(&semid) else {
                return Err(Errno::Einval.code());
            };
            if semnum < 0 || (semnum as usize) >= set.sems.len() {
                return Err(Errno::Einval.code());
            }
            let sem = set.sems[semnum as usize];
            Ok(match cmd {
                SEM_GETVAL => u64::from(sem.val),
                SEM_GETPID => u64::from(sem.pid),
                SEM_GETNCNT => u64::from(sem.ncnt),
                SEM_GETZCNT => u64::from(sem.zcnt),
                _ => unreachable!(),
            })
        }
        SEM_SETVAL => {
            let val = arg as i32;
            if !(0..=SEMVMX).contains(&val) {
                return Err(Errno::Erange.code());
            }
            let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = table.sets.get_mut(&semid) else {
                return Err(Errno::Einval.code());
            };
            if semnum < 0 || (semnum as usize) >= set.sems.len() {
                return Err(Errno::Einval.code());
            }
            let idx = semnum as usize;
            set.sems[idx].val = val as u16;
            set.sems[idx].pid = process.pid;
            set.undo_adj.retain(|&(_, s), _| s != idx);
            set.ctime = now;
            state.sysv_sem_cv.notify_all();
            Ok(0)
        }
        SEM_GETALL => {
            let bytes = {
                let table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
                let Some(set) = table.sets.get(&semid) else {
                    return Err(Errno::Einval.code());
                };
                let mut buf = Vec::with_capacity(set.sems.len() * 2);
                for sem in &set.sems {
                    buf.extend_from_slice(&sem.val.to_le_bytes());
                }
                buf
            };
            copy_out_bytes(process, arg, &bytes)?;
            Ok(0)
        }
        SEM_SETALL => {
            let count = {
                let table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
                let Some(set) = table.sets.get(&semid) else {
                    return Err(Errno::Einval.code());
                };
                set.sems.len()
            };
            let mut raw = vec![0u8; count * 2];
            copy_in_bytes(process, arg, &mut raw)?;
            let mut vals = Vec::with_capacity(count);
            for chunk in raw.chunks_exact(2) {
                let v = read_le_u16(chunk, 0);
                if i32::from(v) > SEMVMX {
                    return Err(Errno::Erange.code());
                }
                vals.push(v);
            }
            let mut table = state.sysv_sem.lock().unwrap_or_else(|e| e.into_inner());
            let Some(set) = table.sets.get_mut(&semid) else {
                return Err(Errno::Einval.code());
            };
            for (sem, v) in set.sems.iter_mut().zip(vals) {
                sem.val = v;
                sem.pid = process.pid;
            }
            set.undo_adj.clear();
            set.ctime = now;
            state.sysv_sem_cv.notify_all();
            Ok(0)
        }
        _ => Err(Errno::Einval.code()),
    }
}

pub(crate) fn semsys(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let shifted = shift_sysv_frame(frame);
    match frame.arguments[0] as u32 {
        0 => semctl(process, state, &shifted),
        1 => semget(process, state, &shifted),
        2 => semop(process, state, &shifted),
        _ => Err(Errno::Einval.code()),
    }
}

// --- 9c. SysV Message Queues ---

pub(crate) fn msgget(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let key = frame.arguments[0] as i32;
    let msgflg = frame.arguments[1] as u32;
    let now = realtime_sec(process);

    let mut table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
    if key != IPC_PRIVATE {
        if let Some(existing) = table.queues.values().find(|q| q.key == key) {
            if (msgflg & (IPC_CREAT | IPC_EXCL)) == (IPC_CREAT | IPC_EXCL) {
                return Err(Errno::Eexist.code());
            }
            return Ok(existing.id as u64);
        }
        if (msgflg & IPC_CREAT) == 0 {
            return Err(Errno::Enoent.code());
        }
    }

    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    let perm = IpcPerm::from_process(process, key, (msgflg & 0o777) as u16, id as u16);
    table.queues.insert(
        id,
        MsgQueue {
            id,
            key,
            perm,
            qbytes: DEFAULT_MSG_QBYTES,
            cbytes: 0,
            lspid: 0,
            lrpid: 0,
            stime: 0,
            rtime: 0,
            ctime: now,
            messages: VecDeque::new(),
        },
    );
    Ok(id as u64)
}

pub(crate) fn msgsnd(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let msqid = frame.arguments[0] as i32;
    let msgp = frame.arguments[1];
    let msgsz = frame.arguments[2] as usize;
    let msgflg = frame.arguments[3] as u32;
    if msgp == 0 {
        return Err(Errno::Efault.code());
    }
    if msgsz > MAX_MSG_SIZE {
        return Err(Errno::Einval.code());
    }

    let mut mtype_buf = [0u8; 8];
    copy_in_bytes(process, msgp, &mut mtype_buf)?;
    let mtype = i64::from_le_bytes(mtype_buf);
    if mtype <= 0 {
        return Err(Errno::Einval.code());
    }
    let mut payload = vec![0u8; msgsz];
    if msgsz > 0 {
        copy_in_bytes(process, msgp.wrapping_add(8), &mut payload)?;
    }

    let mut waited = false;
    loop {
        let now = realtime_sec(process);
        let mut table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
        let Some(q) = table.queues.get_mut(&msqid) else {
            return Err(if waited {
                Errno::Eidrm.code()
            } else {
                Errno::Einval.code()
            });
        };
        if q.cbytes.saturating_add(msgsz) <= q.qbytes {
            q.cbytes = q.cbytes.saturating_add(msgsz);
            q.lspid = process.pid;
            q.stime = now;
            q.messages.push_back((mtype, payload));
            state.sysv_msg_cv.notify_all();
            return Ok(0);
        }
        if (msgflg & IPC_NOWAIT) != 0 {
            return Err(Errno::Eagain.code());
        }
        if process.stopping.load(Ordering::Acquire) {
            return Err(Errno::Eintr.code());
        }
        drop(table);

        let hooks = process.wait_leave.zip(process.wait_enter);
        if let Some((leave, _)) = hooks {
            unsafe { leave() };
        }
        let guard = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
        let _ = state
            .sysv_msg_cv
            .wait_timeout(guard, Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, enter)) = hooks {
            unsafe { enter() };
        }
        waited = true;
    }
}

fn find_matching_msg(messages: &VecDeque<(i64, Vec<u8>)>, msgtyp: i64) -> Option<usize> {
    if msgtyp == 0 {
        return (!messages.is_empty()).then_some(0);
    }
    if msgtyp > 0 {
        return messages.iter().position(|(t, _)| *t == msgtyp);
    }
    let limit = msgtyp.unsigned_abs();
    let mut best: Option<(usize, i64)> = None;
    for (idx, (t, _)) in messages.iter().enumerate() {
        if *t > 0 && (*t as u64) <= limit && best.is_none_or(|(_, bt)| *t < bt) {
            best = Some((idx, *t));
        }
    }
    best.map(|(idx, _)| idx)
}

pub(crate) fn msgrcv(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let msqid = frame.arguments[0] as i32;
    let msgp = frame.arguments[1];
    let msgsz = frame.arguments[2] as usize;
    let msgtyp = frame.arguments[3] as i64;
    let msgflg = frame.arguments[4] as u32;
    if msgp == 0 {
        return Err(Errno::Efault.code());
    }

    let mut waited = false;
    loop {
        let now = realtime_sec(process);
        let mut table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
        let Some(q) = table.queues.get_mut(&msqid) else {
            return Err(if waited {
                Errno::Eidrm.code()
            } else {
                Errno::Einval.code()
            });
        };
        if let Some(idx) = find_matching_msg(&q.messages, msgtyp) {
            let msg_len = q.messages[idx].1.len();
            if msg_len > msgsz && (msgflg & MSG_NOERROR) == 0 {
                return Err(Errno::E2big.code());
            }
            let Some((mtype, payload)) = q.messages.remove(idx) else {
                continue;
            };
            q.cbytes = q.cbytes.saturating_sub(payload.len());
            q.lrpid = process.pid;
            q.rtime = now;
            state.sysv_msg_cv.notify_all();
            drop(table);

            let copy_len = payload.len().min(msgsz);
            copy_out_bytes(process, msgp, &mtype.to_le_bytes())?;
            if copy_len > 0 {
                copy_out_bytes(process, msgp.wrapping_add(8), &payload[..copy_len])?;
            }
            return Ok(copy_len as u64);
        }

        if (msgflg & IPC_NOWAIT) != 0 {
            return Err(Errno::Enomsg.code());
        }
        if process.stopping.load(Ordering::Acquire) {
            return Err(Errno::Eintr.code());
        }
        drop(table);

        let hooks = process.wait_leave.zip(process.wait_enter);
        if let Some((leave, _)) = hooks {
            unsafe { leave() };
        }
        let guard = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
        let _ = state
            .sysv_msg_cv
            .wait_timeout(guard, Duration::from_millis(50))
            .unwrap_or_else(|e| e.into_inner());
        if let Some((_, enter)) = hooks {
            unsafe { enter() };
        }
        waited = true;
    }
}

pub(crate) fn msgctl(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let msqid = frame.arguments[0] as i32;
    let cmd = frame.arguments[1] as i32;
    let buf_ptr = frame.arguments[2];
    let now = realtime_sec(process);

    match cmd {
        IPC_STAT => {
            let encoded = {
                let table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
                let Some(q) = table.queues.get(&msqid) else {
                    return Err(Errno::Einval.code());
                };
                let mut out = [0u8; 116];
                out[0..24].copy_from_slice(&q.perm.encode());
                out[32..40].copy_from_slice(&(q.cbytes as u64).to_le_bytes());
                out[40..48].copy_from_slice(&(q.messages.len() as u64).to_le_bytes());
                out[48..56].copy_from_slice(&(q.qbytes as u64).to_le_bytes());
                out[56..60].copy_from_slice(&q.lspid.to_le_bytes());
                out[60..64].copy_from_slice(&q.lrpid.to_le_bytes());
                out[64..72].copy_from_slice(&q.stime.to_le_bytes());
                out[76..84].copy_from_slice(&q.rtime.to_le_bytes());
                out[88..96].copy_from_slice(&q.ctime.to_le_bytes());
                out
            };
            copy_out_bytes(process, buf_ptr, &encoded)?;
            Ok(0)
        }
        IPC_SET => {
            let mut raw = [0u8; 116];
            copy_in_bytes(process, buf_ptr, &mut raw)?;
            let mut table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
            let Some(q) = table.queues.get_mut(&msqid) else {
                return Err(Errno::Einval.code());
            };
            q.perm.apply_ipc_set(&raw[0..24]);
            let new_qbytes = read_le_u64(&raw, 48) as usize;
            if new_qbytes > 0 {
                q.qbytes = new_qbytes.min(1024 * 1024);
            }
            q.ctime = now;
            state.sysv_msg_cv.notify_all();
            Ok(0)
        }
        IPC_RMID => {
            let mut table = state.sysv_msg.lock().unwrap_or_else(|e| e.into_inner());
            if table.queues.remove(&msqid).is_none() {
                return Err(Errno::Einval.code());
            }
            state.sysv_msg_cv.notify_all();
            Ok(0)
        }
        _ => Err(Errno::Einval.code()),
    }
}

pub(crate) fn msgsys(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let shifted = shift_sysv_frame(frame);
    match frame.arguments[0] as u32 {
        0 => msgctl(process, state, &shifted),
        1 => msgget(process, state, &shifted),
        2 => msgsnd(process, state, &shifted),
        3 => msgrcv(process, state, &shifted),
        _ => Err(Errno::Einval.code()),
    }
}

