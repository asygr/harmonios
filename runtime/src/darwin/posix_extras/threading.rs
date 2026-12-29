use super::{
    copy_in_bytes, copy_out_bytes, current_thread_key, host_parallelism, read_le_u32, read_le_u64,
    resolve_thread_key, State, ThreadQosState, WorkIntervalEntry, WorkIntervalInstance,
    WorkIntervalNotify, WorkqDispatchConfig,
};
use crate::darwin::abi::{
    BsdthreadCtlOp, Errno, WorkIntervalOp, WorkqOp, QOS_CLASS_MAX,
    QOS_MAX_PARALLELISM_FLAGS_MASK, QOS_PARALLELISM_REALTIME, WORK_INTERVAL_FLAG_JOINABLE,
};
use crate::darwin::{Process, TrapFrame};
use std::collections::HashMap;

// ============================================================================
// 1. __bsdthread_ctl (478) — all 13 BsdthreadCtlOp operations
// ============================================================================

pub(crate) fn bsdthread_ctl(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Option<Result<u64, u32>> {
    let op = BsdthreadCtlOp::from_raw(frame.arguments[0])?;
    let a = frame.arguments;
    let res = match op {
        BsdthreadCtlOp::SetQos => {
            let key = resolve_thread_key(process, a[1]);
            let qos = if a[2] == 0 {
                0
            } else if process.copy_in.is_some() {
                let mut buf = [0u8; 8];
                match copy_in_bytes(process, a[2], &mut buf) {
                    Ok(()) => u64::from_le_bytes(buf),
                    Err(e) => return Some(Err(e)),
                }
            } else {
                a[2]
            };
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            guard.threads.entry(key).or_default().qos = qos;
            Ok(0)
        }
        BsdthreadCtlOp::GetQos => {
            let key = resolve_thread_key(process, a[1]);
            let eff = {
                let guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
                guard
                    .threads
                    .get(&key)
                    .map_or(0, ThreadQosState::effective_qos)
            };
            if a[2] != 0 && process.copy_out.is_some() {
                if let Err(e) = copy_out_bytes(process, a[2], &eff.to_le_bytes()) {
                    return Some(Err(e));
                }
            }
            Ok(eff)
        }
        BsdthreadCtlOp::QosOverrideStart => {
            let key = resolve_thread_key(process, a[1]);
            let priority = a[2];
            let resource = a[3];
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            if priority != 0 || resource != 0 {
                guard
                    .threads
                    .entry(key)
                    .or_default()
                    .overrides
                    .push((resource, priority));
            }
            Ok(0)
        }
        BsdthreadCtlOp::QosOverrideEnd => {
            if a[3] != 0 {
                return Some(Err(Errno::Einval.code()));
            }
            let key = resolve_thread_key(process, a[1]);
            let resource = a[2];
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.threads.get_mut(&key) {
                if let Some(pos) = entry
                    .overrides
                    .iter()
                    .rposition(|&(res, _)| res == resource)
                {
                    entry.overrides.remove(pos);
                } else if resource == 0 {
                    entry.overrides.pop();
                }
            }
            Ok(0)
        }
        BsdthreadCtlOp::SetSelf => {
            let key = current_thread_key(process);
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.threads.entry(key).or_default();
            entry.qos = a[1];
            entry.voucher = a[2] as u32;
            entry.set_self_flags = a[3];
            Ok(0)
        }
        BsdthreadCtlOp::QosOverrideReset => {
            let key = current_thread_key(process);
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.threads.get_mut(&key) {
                entry.dispatch_override = 0;
                entry.overrides.clear();
            }
            Ok(0)
        }
        BsdthreadCtlOp::QosOverrideDispatch => {
            let key = resolve_thread_key(process, a[1]);
            let priority = a[2];
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.threads.entry(key).or_default();
            entry.dispatch_override = entry.dispatch_override.max(priority);
            Ok(0)
        }
        BsdthreadCtlOp::QosDispatchAsynchronousOverrideAdd => {
            let key = resolve_thread_key(process, a[1]);
            let priority = a[2];
            let resource = a[3];
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.threads.entry(key).or_default();
            let slot = entry.async_overrides.entry(resource).or_insert(0);
            *slot = (*slot).max(priority);
            Ok(0)
        }
        BsdthreadCtlOp::QosDispatchAsynchronousOverrideReset => {
            let reset_all = a[1] != 0;
            let resource = a[2];
            let key = current_thread_key(process);
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.threads.get_mut(&key) {
                if reset_all {
                    entry.async_overrides.clear();
                } else {
                    entry.async_overrides.remove(&resource);
                }
            }
            Ok(0)
        }
        BsdthreadCtlOp::QosMaxParallelism => {
            let qos = a[1] as u32;
            let flags = a[2];
            let invalid = a[3] != 0
                || flags & !QOS_MAX_PARALLELISM_FLAGS_MASK != 0
                || (flags & QOS_PARALLELISM_REALTIME != 0 && qos != 0)
                || (flags & QOS_PARALLELISM_REALTIME == 0 && (qos == 0 || qos >= QOS_CLASS_MAX));
            if invalid {
                Err(Errno::Einval.code())
            } else {
                Ok(host_parallelism())
            }
        }
        BsdthreadCtlOp::WorkqAllowKill => {
            if a[2] != 0 || a[3] != 0 {
                Err(Errno::Einval.code())
            } else {
                let key = current_thread_key(process);
                let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
                guard.threads.entry(key).or_default().workq_allow_kill = a[1] != 0;
                Ok(0)
            }
        }
        BsdthreadCtlOp::DispatchApplyAttr => {
            let key = current_thread_key(process);
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            guard.threads.entry(key).or_default().dispatch_apply_attr = a[1];
            Ok(0)
        }
        BsdthreadCtlOp::WorkqAllowSigmask => {
            let mut guard = state.bsdthread.lock().unwrap_or_else(|e| e.into_inner());
            guard.workq_allow_sigmask = a[1];
            Ok(0)
        }
    };
    Some(res)
}

// ============================================================================
// 2. __work_interval_ctl (499) — all 11 WorkIntervalOp operations
// ============================================================================

pub(crate) fn work_interval_ctl(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let Some(op) = WorkIntervalOp::from_raw(frame.arguments[0]) else {
        return Err(Errno::Einval.code());
    };
    let id_or_port = frame.arguments[1];
    let arg = frame.arguments[2];
    let len = frame.arguments[3];

    match op {
        WorkIntervalOp::Create => {
            if arg == 0 || len < 8 {
                return Err(Errno::Einval.code());
            }
            let id = {
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let id = guard.next_id;
                guard.next_id = guard.next_id.wrapping_add(1).max(1);
                guard.intervals.insert(
                    id,
                    WorkIntervalEntry {
                        id,
                        port: 0,
                        create_flags: 0,
                        name: String::new(),
                        workload_id: 0,
                        workload_flags: 0,
                        last_notify: None,
                        instances: HashMap::new(),
                    },
                );
                id
            };
            if let Err(e) = copy_out_bytes(process, arg, &id.to_le_bytes()) {
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.intervals.remove(&id);
                return Err(e);
            }
            Ok(0)
        }
        WorkIntervalOp::Create2 => {
            if arg == 0 || len < 16 {
                return Err(Errno::Einval.code());
            }
            let mut params = [0u8; 16];
            copy_in_bytes(process, arg, &mut params)?;
            let create_flags = read_le_u32(&params, 12);
            let joinable = (create_flags & WORK_INTERVAL_FLAG_JOINABLE) != 0;
            let port = if joinable {
                let Some(p) = process.ports.construct_send() else {
                    return Err(Errno::Enomem.code());
                };
                p
            } else {
                0
            };
            let id = {
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let id = guard.next_id;
                guard.next_id = guard.next_id.wrapping_add(1).max(1);
                guard.intervals.insert(
                    id,
                    WorkIntervalEntry {
                        id,
                        port,
                        create_flags,
                        name: String::new(),
                        workload_id: 0,
                        workload_flags: 0,
                        last_notify: None,
                        instances: HashMap::new(),
                    },
                );
                id
            };
            params[0..8].copy_from_slice(&id.to_le_bytes());
            params[8..12].copy_from_slice(&port.to_le_bytes());
            params[12..16].copy_from_slice(&create_flags.to_le_bytes());
            if let Err(e) = copy_out_bytes(process, arg, &params) {
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.intervals.remove(&id);
                return Err(e);
            }
            Ok(0)
        }
        WorkIntervalOp::Destroy => {
            let mut guard = state
                .work_intervals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.intervals.remove(&id_or_port);
            guard.joined.retain(|_, &mut v| v != id_or_port);
            Ok(0)
        }
        WorkIntervalOp::Notify => {
            if arg != 0 && len >= 40 {
                let mut buf = [0u8; 40];
                copy_in_bytes(process, arg, &mut buf)?;
                let notify = WorkIntervalNotify {
                    start: read_le_u64(&buf, 0),
                    finish: read_le_u64(&buf, 8),
                    deadline: read_le_u64(&buf, 16),
                    next_start: read_le_u64(&buf, 24),
                    notify_flags: read_le_u32(&buf, 32),
                    create_flags: read_le_u32(&buf, 36),
                };
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.intervals.get_mut(&id_or_port) {
                    entry.last_notify = Some(notify);
                }
            }
            Ok(0)
        }
        WorkIntervalOp::Join => {
            let thread_key = current_thread_key(process);
            let mut guard = state
                .work_intervals
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let target_port = if arg != 0 { arg as u32 } else { 0 };
            if id_or_port == 0 && target_port == 0 {
                guard.joined.remove(&thread_key);
            } else if target_port != 0 {
                let resolved = guard
                    .intervals
                    .values()
                    .find(|e| e.port == target_port)
                    .map(|e| e.id)
                    .unwrap_or(u64::from(target_port));
                guard.joined.insert(thread_key, resolved);
            } else {
                guard.joined.insert(thread_key, id_or_port);
            }
            Ok(0)
        }
        WorkIntervalOp::GetFlags | WorkIntervalOp::GetFlagsFromPort => {
            if arg == 0 || len < 4 {
                return Err(Errno::Einval.code());
            }
            let (id, port, flags) = {
                let guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if op == WorkIntervalOp::GetFlagsFromPort {
                    let target_port = id_or_port as u32;
                    guard
                        .intervals
                        .values()
                        .find(|e| e.port == target_port && target_port != 0)
                        .map(|e| (e.id, e.port, e.create_flags))
                        .unwrap_or((0, target_port, 0))
                } else {
                    guard
                        .intervals
                        .get(&id_or_port)
                        .map(|e| (e.id, e.port, e.create_flags))
                        .unwrap_or((id_or_port, 0, 0))
                }
            };
            if len >= 16 {
                let mut params = [0u8; 16];
                params[0..8].copy_from_slice(&id.to_le_bytes());
                params[8..12].copy_from_slice(&port.to_le_bytes());
                params[12..16].copy_from_slice(&flags.to_le_bytes());
                copy_out_bytes(process, arg, &params)?;
            } else {
                copy_out_bytes(process, arg, &flags.to_le_bytes())?;
            }
            Ok(0)
        }
        WorkIntervalOp::InstanceCreate => {
            let inst_id = {
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let inst_id = guard.next_instance_id;
                guard.next_instance_id = guard.next_instance_id.wrapping_add(1).max(1);
                if let Some(entry) = guard.intervals.get_mut(&id_or_port) {
                    entry.instances.insert(
                        inst_id,
                        WorkIntervalInstance {
                            id: inst_id,
                            ..Default::default()
                        },
                    );
                }
                inst_id
            };
            if arg != 0 && len >= 8 {
                copy_out_bytes(process, arg, &inst_id.to_le_bytes())?;
            }
            Ok(0)
        }
        WorkIntervalOp::InstanceUpdate => {
            if arg != 0 && len >= 8 {
                let copy_len = (len as usize).min(40);
                let mut buf = [0u8; 40];
                copy_in_bytes(process, arg, &mut buf[..copy_len])?;
                let inst_id = read_le_u64(&buf, 0);
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.intervals.get_mut(&id_or_port) {
                    let inst =
                        entry
                            .instances
                            .entry(inst_id)
                            .or_insert_with(|| WorkIntervalInstance {
                                id: inst_id,
                                ..Default::default()
                            });
                    if copy_len >= 16 {
                        inst.start = read_le_u64(&buf, 8);
                    }
                    if copy_len >= 24 {
                        inst.finish = read_le_u64(&buf, 16);
                    }
                    if copy_len >= 32 {
                        inst.deadline = read_le_u64(&buf, 24);
                    }
                    if copy_len >= 36 {
                        inst.flags = read_le_u32(&buf, 32);
                    }
                    if copy_len >= 40 {
                        inst.complexity = u64::from(read_le_u32(&buf, 36));
                    }
                }
            }
            Ok(0)
        }
        WorkIntervalOp::SetName => {
            if arg != 0 && len > 0 {
                let copy_len = (len as usize).min(32);
                let mut buf = [0u8; 32];
                copy_in_bytes(process, arg, &mut buf[..copy_len])?;
                let nul = buf[..copy_len]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(copy_len);
                let name = String::from_utf8_lossy(&buf[..nul]).into_owned();
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.intervals.get_mut(&id_or_port) {
                    entry.name = name;
                }
            }
            Ok(0)
        }
        WorkIntervalOp::SetWorkloadId => {
            if arg != 0 && len >= 8 {
                let copy_len = (len as usize).min(16);
                let mut buf = [0u8; 16];
                copy_in_bytes(process, arg, &mut buf[..copy_len])?;
                let workload_id = read_le_u64(&buf, 0);
                let workload_flags = if copy_len >= 12 {
                    read_le_u32(&buf, 8)
                } else {
                    0
                };
                let mut guard = state
                    .work_intervals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(entry) = guard.intervals.get_mut(&id_or_port) {
                    entry.workload_id = workload_id;
                    entry.workload_flags = workload_flags;
                }
            }
            Ok(0)
        }
    }
}

// ============================================================================
// 3. workq_kernreturn (368) — all 9 WorkqOp operations
// ============================================================================

pub(crate) fn workq_kernreturn(
    process: &Process,
    state: &State,
    frame: &TrapFrame,
) -> Result<u64, u32> {
    let Some(op) = WorkqOp::from_raw(frame.arguments[0]) else {
        return Err(Errno::Enotsup.code());
    };
    match op {
        WorkqOp::ThreadReturn | WorkqOp::ThreadKeventReturn | WorkqOp::ThreadWorkloopReturn => {
            let mut guard = state.workq.lock().unwrap_or_else(|e| e.into_inner());
            guard.return_count = guard.return_count.saturating_add(1);
            guard.active_workers = guard.active_workers.saturating_sub(1);
            Ok(0)
        }
        WorkqOp::QueueNewSpiSupp => Ok(0),
        WorkqOp::QueueReqThreads | WorkqOp::QueueReqThreads2 => {
            if process.wait_leave.is_some() && process.wait_enter.is_some() {
                let count = frame.arguments[2] as u32;
                let prio = frame.arguments[3] as u32;
                process.root_threads.request(count, prio)?;
                if count > 1 {
                    process.workqueue.wake_all_workers();
                } else {
                    process.workqueue.wake_workers();
                }
                let mut guard = state.workq.lock().unwrap_or_else(|e| e.into_inner());
                guard.active_workers = guard.active_workers.saturating_add(count);
                Ok(0)
            } else {
                Err(Errno::Enotsup.code())
            }
        }
        WorkqOp::SetEventManagerPriority => {
            let prio = if frame.arguments[2] != 0 {
                frame.arguments[2] as u32
            } else {
                frame.arguments[3] as u32
            };
            let mut guard = state.workq.lock().unwrap_or_else(|e| e.into_inner());
            guard.event_manager_priority = guard.event_manager_priority.max(prio);
            Ok(0)
        }
        WorkqOp::ShouldNarrow => {
            let guard = state.workq.lock().unwrap_or_else(|e| e.into_inner());
            let max_par = host_parallelism().min(u64::from(u32::MAX)) as u32;
            Ok(u64::from(guard.active_workers > max_par))
        }
        WorkqOp::SetupDispatch => {
            if process.copy_in.is_none() {
                return Err(Errno::Efault.code());
            }
            let size = frame.arguments[2].min(24) as usize;
            if size == 0 {
                return Err(Errno::Einval.code());
            }
            let mut config = [0u8; 24];
            copy_in_bytes(process, frame.arguments[1], &mut config[..size])?;
            let version = read_le_u32(&config, 0);
            let flags = read_le_u32(&config, 4);
            if version < 1 || flags != 0 {
                return Err(Errno::Enotsup.code());
            }
            let mut guard = state.workq.lock().unwrap_or_else(|e| e.into_inner());
            guard.dispatch_config = Some(WorkqDispatchConfig {
                version,
                flags,
                raw: config,
                len: size,
            });
            Ok(0)
        }
    }
}

