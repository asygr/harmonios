use super::abi::{
    Errno, Syscall, CARRY, MAX_SIGNAL_NUMBER, PTHREAD_FEATURE_BASE, PTHREAD_FEATURE_WORKLOOP,
};
#[cfg(unix)]
use super::sim_socket;
use super::{
    csops, fcntl_ops, files, kevent, memory, necp, network, posix_extras, posix_shm, proc_info,
    proc_iopol_map, psynch, pty, sandbox, semwait, signals, sysctl, threads, time, ulock, vpm_proc,
    Process, TrapFrame,
};
use std::sync::atomic::Ordering;

impl Process {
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

            Syscall::Arm64MachineTrap
            | Syscall::MachAbsoluteTime
            | Syscall::MachContinuousTime
            | Syscall::MachTimebaseInfo
            | Syscall::MachWaitUntil
            | Syscall::HostCreateMachVoucher
            | Syscall::ThreadGetSpecialReplyPort
            | Syscall::MachMsg
            | Syscall::MachMsgOverwrite
            | Syscall::MachMsg2
            | Syscall::TaskNameForPid
            | Syscall::TaskForPid
            | Syscall::PidForTask
            | Syscall::MacxTriggers
            | Syscall::MacxBackingStoreSuspend
            | Syscall::MacxBackingStoreRecovery
            | Syscall::PfzExit
            | Syscall::MachVmReclaimUpdateKernelAccounting
            | Syscall::DebugControlPortForPid
            | Syscall::ExclavesCtl
            | Syscall::MachVoucherExtractAttrRecipe
            | Syscall::ClockSleep
            | Syscall::MacxSwapon
            | Syscall::MacxSwapoff
            | Syscall::SemaphoreSignalThread
            | Syscall::IokitUserClientTrap
            | Syscall::TaskDyldProcessInfoNotifyGet
            | Syscall::MachPortConstruct
            | Syscall::SemaphoreSignal
            | Syscall::SemaphoreSignalAll
            | Syscall::SemaphoreWait
            | Syscall::SemaphoreWaitSignal
            | Syscall::SemaphoreTimedwait
            | Syscall::SemaphoreTimedwaitSignal
            | Syscall::MachPortAllocate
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
            | Syscall::MkTimerArmLeeway
            | Syscall::MachPortModRefs
            | Syscall::ThreadSelf
            | Syscall::TaskSelf
            | Syscall::HostSelf
            | Syscall::MachReplyPort
            | Syscall::MachVmDeallocate
            | Syscall::MachVmPurgableControl
            | Syscall::MachVmMap
            | Syscall::MachVmAllocate
            | Syscall::MachPortRequestNotification
            | Syscall::MachGenerateActivityId
            | Syscall::MachPortDeallocate
            | Syscall::MachVmProtect => self.dispatch_mach_trap(frame, syscall),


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


