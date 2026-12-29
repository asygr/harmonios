//! Guest thread state follows the host thread without replacing host TLS.
use super::abi::{IdentityPort, KernReturn};
use super::{Process, TrapFrame};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DynamicThreadState {
    pub x: [u64; 29],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    pub pc: u64,
    pub cpsr: u32,
    pub flags: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DynamicThreadStart {
    pub id: u64,
    pub port: u32,
    pub slot: u32,
    pub state: DynamicThreadState,
}

pub const BSD_THREAD_SLOT: u32 = 0x8000_0000;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ThreadExceptionEntry {
    pub mask: u32,
    pub port: u32,
    pub behavior: u32,
    pub flavor: u32,
}

#[derive(Clone, Debug)]
pub(crate) struct ThreadPolicyState {
    pub policy: u32,
    pub base: Vec<u32>,
    pub limit: Vec<u32>,
}

impl Default for ThreadPolicyState {
    fn default() -> Self {
        Self {
            policy: 1, // POLICY_TIMESHARE
            base: Vec::new(),
            limit: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ThreadExtendedState {
    pub neon_state64: [u8; 528],
    pub debug_state64: [u8; 520],
    pub debug_state64_len: usize,
    pub exception_state64: [u8; 16],
    pub exception_state64_v2: [u8; 24],
    pub exception_state64_v2_len: usize,
    pub special_ports: HashMap<u32, u32>,
    pub voucher_port: u32,
    pub exception_ports: Vec<ThreadExceptionEntry>,
    pub policy: ThreadPolicyState,
}

impl Default for ThreadExtendedState {
    fn default() -> Self {
        Self {
            neon_state64: [0u8; 528],
            debug_state64: [0u8; 520],
            debug_state64_len: 0,
            exception_state64: [0u8; 16],
            exception_state64_v2: [0u8; 24],
            exception_state64_v2_len: 0,
            special_ports: HashMap::new(),
            voucher_port: 0,
            exception_ports: Vec::new(),
            policy: ThreadPolicyState::default(),
        }
    }
}

pub(crate) struct Objects {
    ports: [AtomicU32; 96],
    records: [Mutex<DynamicThreadStart>; 96],
    main_state: Mutex<DynamicThreadState>,
    extended: Mutex<HashMap<u32, ThreadExtendedState>>,
    dynamic_wait: (Mutex<u64>, Condvar),
}

impl Default for Objects {
    fn default() -> Self {
        Self {
            ports: std::array::from_fn(|_| AtomicU32::new(0)),
            records: std::array::from_fn(|_| Mutex::new(DynamicThreadStart::default())),
            main_state: Mutex::new(DynamicThreadState::default()),
            extended: Mutex::new(HashMap::new()),
            dynamic_wait: (Mutex::new(0), Condvar::new()),
        }
    }
}

impl Objects {
    const TERMINATED: u32 = 0x8000_0000;
    const QUEUED: u32 = 0x4000_0000;
    const RUNNING: u32 = 0x2000_0000;
    const INITIALIZING: u32 = 0x1000_0000;
    const ATTACHED: u32 = 0x0800_0000;
    const SELF_REF: u32 = 0x0400_0000;
    const FLAGS: u32 = Self::TERMINATED
        | Self::QUEUED
        | Self::RUNNING
        | Self::INITIALIZING
        | Self::ATTACHED
        | Self::SELF_REF;
    const EXECUTING: u32 = Self::QUEUED | Self::RUNNING | Self::ATTACHED;

    fn name(value: u32) -> u32 {
        value & !Self::FLAGS
    }

    pub(crate) fn create(&self, process: &Process) -> Option<u32> {
        let port = process.ports.construct_send()?;
        for slot in &self.ports {
            if slot
                .compare_exchange(0, port, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(port);
            }
        }
        process.ports.deallocate(port);
        None
    }

    pub(crate) fn create_running(
        &self,
        process: &Process,
        state: DynamicThreadState,
    ) -> Option<u32> {
        self.create_running_kind(process, state, false)
    }

    fn create_running_kind(
        &self,
        process: &Process,
        state: DynamicThreadState,
        bsd: bool,
    ) -> Option<u32> {
        let port = process.ports.construct_send()?;
        if !process.ports.acquire_send(port) {
            process.ports.deallocate(port);
            return None;
        }
        for (index, slot) in self.ports.iter().enumerate() {
            let current = slot.load(Ordering::Acquire);
            let reclaim = current == 0
                || (current & Self::TERMINATED != 0
                    && !process.ports.has_send(Self::name(current)));
            if reclaim
                && slot
                    .compare_exchange(
                        current,
                        port | Self::INITIALIZING | Self::SELF_REF,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                let mut state = state;
                let id = process.thread_id + index as u64 + 1;
                let slot_id = if bsd {
                    state.x[1] = u64::from(port); // _pthread_start kport
                    index as u32 | BSD_THREAD_SLOT
                } else {
                    index as u32
                };
                let record = DynamicThreadStart {
                    id,
                    port,
                    slot: slot_id,
                    state,
                };
                *self.records[index].lock().unwrap_or_else(|e| e.into_inner()) = record;
                return Some(port);
            }
        }
        process.ports.deallocate(port); // self ref
        process.ports.deallocate(port); // caller ref
        None
    }

    pub(crate) fn state_for_port(&self, port: u32) -> Option<DynamicThreadState> {
        if port == 0 {
            return None;
        }
        if port == IdentityPort::Thread.raw() {
            return Some(*self.main_state.lock().unwrap_or_else(|e| e.into_inner()));
        }
        for (index, slot) in self.ports.iter().enumerate() {
            let current = slot.load(Ordering::Acquire);
            if Self::name(current) == port && current & Self::INITIALIZING == 0 {
                let record = *self.records[index].lock().unwrap_or_else(|e| e.into_inner());
                return Some(record.state);
            }
        }
        None
    }

    pub(crate) fn set_state_for_port(&self, port: u32, state: DynamicThreadState) -> bool {
        if port == 0 {
            return false;
        }
        if port == IdentityPort::Thread.raw() {
            *self.main_state.lock().unwrap_or_else(|e| e.into_inner()) = state;
            return true;
        }
        for (index, slot) in self.ports.iter().enumerate() {
            let current = slot.load(Ordering::Acquire);
            if Self::name(current) == port && current & Self::TERMINATED == 0 {
                let mut record = self.records[index].lock().unwrap_or_else(|e| e.into_inner());
                record.state = state;
                return true;
            }
        }
        false
    }

    pub(crate) fn thread_id_for_port(&self, port: u32) -> Option<u64> {
        if port == 0 {
            return None;
        }
        for (index, slot) in self.ports.iter().enumerate() {
            let current = slot.load(Ordering::Acquire);
            if Self::name(current) == port && current & Self::INITIALIZING == 0 {
                let record = *self.records[index].lock().unwrap_or_else(|e| e.into_inner());
                if record.id != 0 {
                    return Some(record.id);
                }
            }
        }
        None
    }

    pub(crate) fn update_state_for_port(&self, port: u32, state: DynamicThreadState) {
        if port == 0 || port == IdentityPort::Thread.raw() {
            *self.main_state.lock().unwrap_or_else(|e| e.into_inner()) = state;
            return;
        }
        for (index, slot) in self.ports.iter().enumerate() {
            let current = slot.load(Ordering::Acquire);
            if Self::name(current) == port && current & Self::INITIALIZING == 0 {
                self.records[index]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .state = state;
                return;
            }
        }
    }

    pub(crate) fn with_extended<R>(
        &self,
        port: u32,
        f: impl FnOnce(&ThreadExtendedState) -> R,
    ) -> R {
        let map = self.extended.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = map.get(&port) {
            f(state)
        } else {
            let default_state = ThreadExtendedState::default();
            f(&default_state)
        }
    }

    pub(crate) fn with_extended_mut<R>(
        &self,
        port: u32,
        f: impl FnOnce(&mut ThreadExtendedState) -> R,
    ) -> R {
        let mut map = self.extended.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(port).or_default();
        f(entry)
    }

    fn clear_extended(&self, port: u32) {
        if port != 0 && port != IdentityPort::Thread.raw() {
            self.extended
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&port);
        }
    }

    pub(crate) fn set_exception_ports(
        &self,
        thread_port: u32,
        mask: u32,
        handler_port: u32,
        behavior: u32,
        flavor: u32,
    ) {
        self.with_extended_mut(thread_port, |ext| {
            for entry in &mut ext.exception_ports {
                entry.mask &= !mask;
            }
            ext.exception_ports.retain(|e| e.mask != 0);
            if handler_port != 0 && mask != 0 {
                if let Some(existing) = ext.exception_ports.iter_mut().find(|e| {
                    e.port == handler_port && e.behavior == behavior && e.flavor == flavor
                }) {
                    existing.mask |= mask;
                } else if ext.exception_ports.len() < 32 {
                    ext.exception_ports.push(ThreadExceptionEntry {
                        mask,
                        port: handler_port,
                        behavior,
                        flavor,
                    });
                }
            }
        });
    }

    pub(crate) fn get_exception_ports(&self, thread_port: u32, mask: u32) -> Vec<ThreadExceptionEntry> {
        self.with_extended(thread_port, |ext| {
            ext.exception_ports
                .iter()
                .filter_map(|e| {
                    let matched = e.mask & mask;
                    (matched != 0).then_some(ThreadExceptionEntry {
                        mask: matched,
                        port: e.port,
                        behavior: e.behavior,
                        flavor: e.flavor,
                    })
                })
                .take(32)
                .collect()
        })
    }

    pub(crate) fn swap_exception_ports(
        &self,
        thread_port: u32,
        mask: u32,
        handler_port: u32,
        behavior: u32,
        flavor: u32,
    ) -> Vec<ThreadExceptionEntry> {
        self.with_extended_mut(thread_port, |ext| {
            let old: Vec<ThreadExceptionEntry> = ext
                .exception_ports
                .iter()
                .filter_map(|e| {
                    let matched = e.mask & mask;
                    (matched != 0).then_some(ThreadExceptionEntry {
                        mask: matched,
                        port: e.port,
                        behavior: e.behavior,
                        flavor: e.flavor,
                    })
                })
                .take(32)
                .collect();
            for entry in &mut ext.exception_ports {
                entry.mask &= !mask;
            }
            ext.exception_ports.retain(|e| e.mask != 0);
            if handler_port != 0 && mask != 0 {
                if let Some(existing) = ext.exception_ports.iter_mut().find(|e| {
                    e.port == handler_port && e.behavior == behavior && e.flavor == flavor
                }) {
                    existing.mask |= mask;
                } else if ext.exception_ports.len() < 32 {
                    ext.exception_ports.push(ThreadExceptionEntry {
                        mask,
                        port: handler_port,
                        behavior,
                        flavor,
                    });
                }
            }
            old
        })
    }

    pub(crate) fn publish(&self, port: u32) -> bool {
        let published = self.ports.iter().any(|slot| {
            slot.compare_exchange(
                port | Self::INITIALIZING | Self::SELF_REF,
                port | Self::QUEUED | Self::SELF_REF,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        });
        if published {
            let (lock, cv) = &self.dynamic_wait;
            let mut gen = lock.lock().unwrap_or_else(|e| e.into_inner());
            *gen = gen.wrapping_add(1);
            cv.notify_all();
        }
        published
    }

    pub(crate) fn notify_dynamic(&self) {
        let (lock, cv) = &self.dynamic_wait;
        let mut gen = lock.lock().unwrap_or_else(|e| e.into_inner());
        *gen = gen.wrapping_add(1);
        cv.notify_all();
    }

    pub(crate) fn wait_dynamic(&self, stopping: &AtomicBool, timeout_ms: u32) {
        let has_queued = || {
            stopping.load(Ordering::Acquire)
                || self
                    .ports
                    .iter()
                    .any(|slot| slot.load(Ordering::Acquire) & Self::QUEUED != 0)
        };
        if has_queued() {
            return;
        }
        let (lock, cv) = &self.dynamic_wait;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if has_queued() {
            return;
        }
        let _ = cv.wait_timeout(guard, Duration::from_millis(u64::from(timeout_ms)));
    }

    pub(crate) fn contains(&self, port: u32) -> bool {
        port != 0
            && self
                .ports
                .iter()
                .any(|slot| Self::name(slot.load(Ordering::Acquire)) == port)
    }

    pub(crate) fn is_live(&self, port: u32) -> bool {
        port != 0
            && self.ports.iter().any(|slot| {
                let value = slot.load(Ordering::Acquire);
                Self::name(value) == port && value & Self::TERMINATED == 0
            })
    }

    pub(crate) fn abandon(&self, process: &Process, port: u32) {
        for slot in &self.ports {
            let value = slot.load(Ordering::Acquire);
            if Self::name(value) != port
                || value & Self::TERMINATED != 0
                || value & Self::EXECUTING != 0
            {
                continue;
            }
            if slot
                .compare_exchange(value, 0, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.clear_extended(port);
                if value & Self::SELF_REF != 0 {
                    process.ports.deallocate(port);
                }
                process.ports.deallocate(port);
                return;
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn count(&self) -> usize {
        self.ports
            .iter()
            .filter(|slot| slot.load(Ordering::Acquire) != 0)
            .count()
    }

    pub(crate) fn terminate(&self, process: &Process, port: u32) -> u32 {
        for slot in &self.ports {
            let value = slot.load(Ordering::Acquire);
            if Self::name(value) != port {
                continue;
            }
            if value & Self::TERMINATED != 0 {
                return KernReturn::Terminated.code();
            }
            if value & Self::EXECUTING != 0 {
                return KernReturn::NotSupported.code(); // Running cancellation needs a real runner stop path.
            }
            if slot
                .compare_exchange(
                    value,
                    port | Self::TERMINATED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                let result = process.ports.deallocate(port);
                if result != KernReturn::Success.code() {
                    let _ = slot.compare_exchange(
                        port | Self::TERMINATED,
                        value,
                        Ordering::Release,
                        Ordering::Relaxed,
                    );
                    return result;
                }
                if !process.ports.has_send(port) {
                    let _ = slot.compare_exchange(
                        port | Self::TERMINATED,
                        0,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                self.clear_extended(port);
                return KernReturn::Success.code();
            }
        }
        KernReturn::InvalidName.code()
    }

    fn pop(&self, index: usize, out: *mut DynamicThreadStart) -> bool {
        let Some(slot) = self.ports.get(index) else {
            return false;
        };
        let Some(record) = self.records.get(index) else {
            return false;
        };
        let port = Self::name(slot.load(Ordering::Acquire));
        if port == 0 || out.is_null() {
            return false;
        }
        if slot
            .compare_exchange(
                port | Self::QUEUED | Self::SELF_REF,
                port | Self::RUNNING | Self::SELF_REF,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return false;
        }
        let snapshot = *record.lock().unwrap_or_else(|e| e.into_inner());
        unsafe { out.write(snapshot) };
        true
    }

    fn attach(&self, process: &Process, index: usize, tsd: u64) -> u32 {
        let Some(slot) = self.ports.get(index) else {
            return 0;
        };
        let Some(record) = self.records.get(index) else {
            return 0;
        };
        if CURRENT.get().owner != 0 {
            return 0;
        }
        let value = slot.load(Ordering::Acquire);
        let port = Self::name(value);
        if value != port | Self::RUNNING | Self::SELF_REF {
            return 0;
        }
        let record_id = record.lock().unwrap_or_else(|e| e.into_inner()).id;
        CURRENT.set(Current {
            owner: process as *const Process as usize,
            id: record_id,
            port,
            tsd,
            reply: 0,
            mask: 0,
        });
        slot.store(port | Self::ATTACHED | Self::SELF_REF, Ordering::Release);
        port
    }

    fn finish(&self, process: &Process, index: usize) {
        let Some(slot) = self.ports.get(index) else {
            return;
        };
        let value = slot.load(Ordering::Acquire);
        let port = Self::name(value);
        if port == 0 || value & (Self::RUNNING | Self::ATTACHED) == 0 {
            return;
        }
        if slot
            .compare_exchange(
                value,
                port | Self::TERMINATED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        if let Some(current) = get(process) {
            if current.port == port {
                CURRENT.set(Current::default());
            }
        }
        self.clear_extended(port);
        if value & Self::SELF_REF != 0 {
            process.ports.deallocate(port);
        }
        if !process.ports.has_send(port) {
            let _ = slot.compare_exchange(
                port | Self::TERMINATED,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
    }
}

pub(super) fn bsd_create(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    const PTHREAD_START_TSD_BASE_SET: u64 = 0x1000_0000;
    let a = frame.arguments;
    let pc = process.thread_start.load(Ordering::Acquire);
    if pc == 0 {
        return Err(78); // No bsdthread_register thread_start routine.
    }
    let mut state = DynamicThreadState {
        sp: a[2],
        pc,
        ..DynamicThreadState::default()
    };
    state.x[0] = a[3]; // pthread self / TSD base
    state.x[2] = a[0]; // user function
    state.x[3] = a[1]; // user function argument
    state.x[4] = a[2]; // user stack (unused by _pthread_start)
    state.x[5] = a[4] | PTHREAD_START_TSD_BASE_SET;
    let Some(validate) = process.validate_dynamic_thread else {
        return Err(78);
    };
    let error = unsafe { validate(process.host_context, state.pc, state.sp, state.flags) };
    if error != 0 {
        return Err(error);
    }
    let Some(port) = process
        .thread_objects
        .create_running_kind(process, state, true)
    else {
        return Err(35); // EAGAIN: no object, runner slot or send right.
    };
    let offset = process
        .tsd_offset
        .load(Ordering::Acquire)
        .checked_add(u64::from(
            process.mach_thread_self_offset.load(Ordering::Acquire),
        ))
        .ok_or(22u32)?;
    let Some(write) = process.copy_out else {
        process.thread_objects.abandon(process, port);
        return Err(14);
    };
    if offset > u64::from(process.pthread_size.load(Ordering::Acquire)).saturating_sub(4)
        || unsafe {
            write(
                process.host_context,
                a[3].checked_add(offset).ok_or(22u32)?,
                port.to_le_bytes().as_ptr(),
                4,
            )
        } != 0
    {
        process.thread_objects.abandon(process, port);
        return Err(14);
    }
    if !process.thread_objects.publish(port) {
        process.thread_objects.abandon(process, port);
        return Err(35);
    }
    if let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) {
        unsafe { leave() };
        std::thread::yield_now();
        unsafe { enter() };
    }
    Ok(u64::from(port))
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_pop_dynamic_thread(
    process: *const Process,
    slot: u32,
    out: *mut DynamicThreadStart,
) -> bool {
    let Some(process) = process.as_ref() else {
        return false;
    };
    process.thread_objects.pop(slot as usize, out)
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_wait_dynamic_thread(
    process: *const Process,
    timeout_ms: u32,
) {
    if let Some(process) = process.as_ref() {
        process
            .thread_objects
            .wait_dynamic(&process.stopping, timeout_ms);
    }
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_attach_dynamic_thread(
    process: *const Process,
    slot: u32,
    tsd: u64,
) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    let port = process.thread_objects.attach(process, slot as usize, tsd);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if port != 0 {
        let eff_tsd = if tsd != 0 {
            tsd
        } else {
            process.tsd_base.load(Ordering::Acquire)
        };
        crate::host::cache::set_host_guest_tsd(eff_tsd);
    }
    port
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_finish_dynamic_thread(process: *const Process, slot: u32) {
    let Some(process) = process.as_ref() else {
        return;
    };
    process.thread_objects.finish(process, slot as usize);
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_save_current_thread_state(
    process: *const Process,
    state: *const DynamicThreadState,
) {
    let (Some(process), Some(state)) = (process.as_ref(), state.as_ref()) else {
        return;
    };
    let current_port = port(process).unwrap_or(IdentityPort::Thread.raw());
    process.thread_objects.update_state_for_port(current_port, *state);
}

#[no_mangle]
pub unsafe extern "C" fn hm_process_finish_bsdthread(
    process: *const Process,
    slot: u32,
    stack_addr: u64,
    free_size: u64,
    kport: u32,
    sem: u32,
) {
    let Some(process) = process.as_ref() else {
        return;
    };
    if sem != 0 {
        process.semaphores.signal(sem);
        process.xpc.notify();
    }
    if kport != 0 {
        process.ports.deallocate(kport);
    }
    process.thread_objects.finish(process, slot as usize);
    if stack_addr != 0 && free_size != 0 {
        if let Some(deallocate) = process.vm_deallocate {
            let _ = deallocate(process.host_context, stack_addr, free_size);
        }
    }
}

#[derive(Clone, Copy, Default)]
struct Current {
    owner: usize,
    id: u64,
    port: u32,
    tsd: u64,
    reply: u32,
    mask: u32,
}

thread_local! {
    static CURRENT: Cell<Current> = const { Cell::new(Current { owner: 0, id: 0, port: 0, tsd: 0, reply: 0, mask: 0 }) };
}

fn get(process: &Process) -> Option<Current> {
    let current = CURRENT.get();
    (current.owner == process as *const Process as usize).then_some(current)
}

pub(super) fn tsd(process: &Process) -> u64 {
    get(process).map_or_else(
        || process.tsd_base.load(Ordering::Acquire),
        |state| state.tsd,
    )
}

pub(super) fn set_tsd(process: &Process, tsd: u64) {
    if let Some(mut state) = get(process) {
        state.tsd = tsd;
        CURRENT.set(state);
    } else {
        process.tsd_base.store(tsd, Ordering::Release);
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    crate::host::cache::set_host_guest_tsd(tsd);
}

pub(super) fn id(process: &Process) -> u64 {
    get(process).map_or(process.thread_id, |state| state.id)
}

pub(super) fn port(process: &Process) -> Option<u32> {
    get(process).map(|state| state.port)
}

pub(super) fn mask(process: &Process) -> Option<u32> {
    get(process).map(|state| state.mask)
}
pub(super) fn set_mask(process: &Process, mask: u32) {
    if let Some(mut state) = get(process) {
        state.mask = mask;
        CURRENT.set(state);
    }
}

pub(super) fn swap_reply(process: &Process, reply: u32) -> u32 {
    if let Some(mut state) = get(process) {
        let old = state.reply;
        state.reply = reply;
        CURRENT.set(state);
        old
    } else {
        process.special_reply_port.swap(reply, Ordering::AcqRel)
    }
}

/// # Safety
/// The process must outlive this thread's attachment. Call only outside guest
/// execution; one attachment per host thread, detached before process teardown.
#[no_mangle]
pub unsafe extern "C" fn hm_process_attach_thread(
    process: *const Process,
    id: u64,
    tsd: u64,
) -> u32 {
    let Some(process) = process.as_ref() else {
        return 0;
    };
    if CURRENT.get().owner != 0 || id == 0 {
        return 0;
    }
    let Ok(port) = process.ports.construct(0x10) else {
        return 0;
    };
    CURRENT.set(Current {
        owner: process as *const Process as usize,
        id,
        port,
        tsd,
        reply: 0,
        mask: 0,
    });
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    crate::host::cache::set_host_guest_tsd(tsd);
    port
}

/// # Safety
/// The attached process must still be live; no guest code may run after detach.
#[no_mangle]
pub unsafe extern "C" fn hm_process_detach_thread(process: *const Process) {
    let Some(process) = process.as_ref() else {
        return;
    };
    if get(process).is_some() {
        // The pthread's port and any special reply port may have published send
        // refs, so leave those names owned by the process until explicit teardown
        // rather than recycling them on detach.
        CURRENT.set(Current::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn accept_bsd_state(
        _context: *const std::ffi::c_void,
        pc: u64,
        sp: u64,
        flags: u32,
    ) -> u32 {
        if pc == 0x2000 && sp == 0x8000 && flags == 0 {
            0
        } else {
            4
        }
    }

    unsafe extern "C" fn write_memory(
        _context: *const std::ffi::c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        std::ptr::copy_nonoverlapping(data, address as *mut u8, size);
        0
    }

    #[test]
    fn bsdthread_create_uses_the_pthread_start_abi_and_finishes() {
        let mut process = Process::new(1, 0, 2);
        process.thread_start.store(0x2000, Ordering::Release);
        process.validate_dynamic_thread = Some(accept_bsd_state);
        process.tsd_offset.store(224, Ordering::Release);
        process.mach_thread_self_offset.store(24, Ordering::Release);
        process.pthread_size.store(16384, Ordering::Release);
        process.copy_out = Some(write_memory);
        let mut memory = [0u8; 16384];
        let pthread = memory.as_mut_ptr() as u64;
        let frame = TrapFrame {
            number: 360,
            arguments: [0x1000, 0x1234, 0x8000, pthread, 0, 0, 0, 0],
            ..Default::default()
        };
        let port = bsd_create(&process, &frame).unwrap() as u32;
        let mut start = DynamicThreadStart::default();
        assert!(unsafe { hm_process_pop_dynamic_thread(&process, 0, &mut start) });
        assert_eq!(start.slot & BSD_THREAD_SLOT, BSD_THREAD_SLOT);
        assert_eq!(start.id & (1 << 63), 0);
        assert_eq!(start.state.pc, 0x2000);
        assert_eq!(start.state.sp, 0x8000);
        assert_eq!(start.state.x[0], pthread);
        assert_eq!(start.state.x[1], u64::from(port));
        assert_eq!(
            u32::from_le_bytes(memory[248..252].try_into().unwrap()),
            port
        );
        assert_eq!(start.state.x[2], 0x1000);
        assert_eq!(start.state.x[3], 0x1234);
        assert_eq!(start.state.x[5], 0x1000_0000);
        assert_eq!(
            unsafe { hm_process_attach_dynamic_thread(&process, 0, start.state.x[0]) },
            port
        );
        assert_eq!(tsd(&process), pthread);
        unsafe { hm_process_finish_dynamic_thread(&process, 0) };
        assert!(!process.thread_objects.is_live(port));
        assert_eq!(process.ports.deallocate(port), 0);
    }
}
