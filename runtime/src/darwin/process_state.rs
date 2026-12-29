use super::abi::{
    Errno, IdentityPort, KernReturn, Syscall, CARRY, MAX_PTHREAD_REG_LEN, MAX_PTHREAD_SIZE,
    MIN_PTHREAD_REG_LEN, MIN_PTHREAD_SIZE, PTHREAD_REG_COPYIN_SIZE,
};
use super::{
    cleanup_process_iopol, fcntl_ops, files, iokit, iokit_sim, kevent, necp, network,
    ordinary_kqueue, posix_extras, psynch, pty, restartable, semaphore, threads, workqueue, xpc,
    Process, TrapFrame,
};
#[cfg(unix)]
use super::sim_socket;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicU64, Ordering};

impl Process {
    // libpthread/kern/kern_internal.h: packed registration data, size-versioned.
    // x6 is not a bsdthread_register argument. Modern TSD offsets come from
    // the copy-in structure at x3, not leftover values in that register.
    pub(super) fn register_pthread(&self, frame: &TrapFrame) -> Result<(), Errno> {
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

    pub(super) fn map_guest(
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

    pub(super) fn complete_bsd_ok(&self, frame: &mut TrapFrame, value: u64) -> bool {
        frame.result = [value, 0];
        frame.nzcv &= !CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(super) fn complete_bsd_err(&self, frame: &mut TrapFrame, error: u32) -> bool {
        frame.result = [u64::from(error), 0];
        frame.nzcv |= CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(super) fn complete_bsd_errno(&self, frame: &mut TrapFrame, errno: Errno) -> bool {
        self.complete_bsd_err(frame, errno.code())
    }

    pub(super) fn complete_bsd_status(&self, frame: &mut TrapFrame, error: u32) -> bool {
        if error == 0 {
            self.complete_bsd_ok(frame, 0)
        } else {
            self.complete_bsd_err(frame, error)
        }
    }

    pub(super) fn complete_bsd_result(&self, frame: &mut TrapFrame, result: Result<u64, u32>) -> bool {
        match result {
            Ok(value) => self.complete_bsd_ok(frame, value),
            Err(error) => self.complete_bsd_err(frame, error),
        }
    }

    pub(super) fn complete_mach(&self, frame: &mut TrapFrame, value: u64) -> bool {
        frame.result = [value, 0];
        frame.nzcv &= !CARRY;
        self.handled.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub(super) fn complete_mach_return(&self, frame: &mut TrapFrame, status: KernReturn) -> bool {
        self.complete_mach(frame, status.as_u64())
    }

    pub(super) fn complete_unsupported(&self, frame: &mut TrapFrame, number: i32) -> bool {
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
