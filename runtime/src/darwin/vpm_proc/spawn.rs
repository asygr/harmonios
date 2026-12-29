use super::super::abi::Errno;
use super::super::{csops, devices, pty, xpc, Process, TrapFrame};
use super::ffi::notify_c_kill;
use super::syscalls::{copy_in_bytes, copy_in_cstring, copy_in_string_array, copy_out_bytes};
use super::{
    default_bootstrap_gid, kernel, mark_process_exited, pid_exists, set_comm_bytes,
    set_default_bootstrap_gid, set_sandboxed, snapshot_pid, suspend_resume, ExecHandoffState,
    PendingSpawnFd, VpmCred, VpmFileActionKind, VpmProcEntry, VpmSpawnFileAction, VpmSpawnSpec,
    POSIX_SPAWN_CLOEXEC_DEFAULT, POSIX_SPAWN_SETEXEC, POSIX_SPAWN_SETPGROUP, POSIX_SPAWN_SETSID,
    POSIX_SPAWN_START_SUSPENDED,
};
use crate::mach_hub::GlobalPortId;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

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
        if !exe_path.is_empty() && csops::has_embedded_sandbox_profile(process, &exe_path) {
            set_sandboxed(process.pid);
        }
    }
}

/// Block if `pid` was spawned with `POSIX_SPAWN_START_SUSPENDED` (`suspend_count > 0`)
/// until `pid_resume` / `task_resume` / `kill(SIGCONT)` decrements `suspend_count` to 0.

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
        return pty::posix_spawn(process, frame);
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
            envp.push(devices::bluetooth::hci::BT_TRANSPORT_ENV.to_string());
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
                    xpc::console_line(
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
            return pty::wait4(process, frame);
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
                    xpc::console_line(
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
    pty::kill(process, frame)
}

