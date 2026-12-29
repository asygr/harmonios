use super::abi::{
    Arm64MachineOp, ClockKind, IdentityPort, KernReturn, MachPortRight, Syscall, ARM64_PAGE_MASK,
    MAX_VOUCHER_RECIPE_SIZE, MPO_CONTEXT_AS_GUARD, MPO_INSERT_SEND_RIGHT, MPO_PORT_TYPE_MASK,
    MPO_QLIMIT, MPO_REPLY_PORT, MPO_STRICT, VM_PROT_READ_WRITE,
};
use super::{
    activity, iokit, ipc, mach_ticks_to_ns, ns_to_mach_ticks, ports, semaphore, threads, vpm_proc,
    xpc, Process, TrapFrame,
};
use std::mem::size_of;
use std::sync::atomic::Ordering;

impl Process {
    pub(super) fn acquire_identity_port(&self, syscall: Syscall) -> Option<u64> {
        self.identity_ports
            .iter()
            .find(|(trap, _)| *trap == syscall)
            .and_then(|(_, port)| {
                let name = port.raw();
                self.ports.acquire_send(name).then_some(u64::from(name))
            })
    }


    pub(super) fn dispatch_host_create_mach_voucher(&self, frame: &mut TrapFrame) -> Option<bool> {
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

    pub(super) fn dispatch_task_name_for_pid(&self, frame: &mut TrapFrame) -> bool {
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

    pub(super) fn dispatch_dyld_process_info_notify_get(&self, frame: &mut TrapFrame) -> bool {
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

    pub(super) fn dispatch_mach_port_construct(&self, frame: &mut TrapFrame) -> Option<bool> {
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


    pub(super) fn dispatch_mach_trap(&self, frame: &mut TrapFrame, syscall: Syscall) -> bool {
        match syscall {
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
            _ => unreachable!("non-mach syscall routed to dispatch_mach_trap"),
        }
    }
}
