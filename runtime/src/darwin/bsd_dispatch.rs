use super::abi::{
    Errno, Syscall, AT_FDCWD, CARRY, FIRST_REGULAR_FD, STATFS64_SIZE, STDERR_FD, STDOUT_FD,
};
use super::{fcntl_ops, files, network, posix_extras, pty, vpm_proc, Process, TrapFrame};
use std::sync::atomic::Ordering;

impl Process {
    pub(super) fn dispatch_gettid(&self, frame: &mut TrapFrame) -> bool {
        let Some(copy_out) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let (uid_val, gid_val) = if let Some((u, g)) = vpm_proc::assumed_thread_ids(self) {
            (u, g)
        } else {
            // In XNU, gettid() returns ESRCH when the calling thread has NOT assumed a per-thread identity via settid().
            return self.complete_bsd_errno(frame, Errno::Esrch);
        };
        let uid = uid_val.to_le_bytes();
        let gid = gid_val.to_le_bytes();
        let error = if frame.arguments[0] == 0 || frame.arguments[1] == 0 {
            Errno::Efault.code()
        } else {
            let uid_error = unsafe {
                copy_out(
                    self.host_context,
                    frame.arguments[0],
                    uid.as_ptr(),
                    uid.len(),
                )
            };
            let gid_error = uid_error != 0
                || unsafe {
                    copy_out(
                        self.host_context,
                        frame.arguments[1],
                        gid.as_ptr(),
                        gid.len(),
                    )
                } != 0;
            if gid_error {
                Errno::Efault.code()
            } else {
                0
            }
        };
        self.complete_bsd_status(frame, error)
    }

    pub(super) fn dispatch_write(&self, frame: &mut TrapFrame, syscall: Syscall) -> Option<bool> {
        if syscall == Syscall::Write {
            if self.ordinary_kqueue.contains(frame.arguments[0] as u32)
                || self.necp.contains(frame.arguments[0] as u32)
            {
                // XNU kqueueops/necp use fo_no_read/fo_no_write (ENXIO), not EBADF.
                return Some(self.complete_bsd_errno(frame, Errno::Enxio));
            }
            if let Some(result) = network::write(self, frame) {
                return Some(self.complete_bsd_result(frame, result));
            }
            if let (Some(read), Some(console)) = (self.copy_in, self.console) {
                let fd = frame.arguments[0] as u32;
                let length = frame.arguments[2] as usize;
                if matches!(fd, STDOUT_FD | STDERR_FD) && length <= 8192 {
                    let mut bytes = [0u8; 8192];
                    if unsafe {
                        read(
                            self.host_context,
                            frame.arguments[1],
                            bytes.as_mut_ptr(),
                            length,
                        )
                    } == 0
                    {
                        unsafe { console(self.host_context, fd, bytes.as_ptr(), length) };
                        return Some(self.complete_bsd_ok(frame, length as u64));
                    }
                }
            }
        }
        if frame.arguments[0] >= FIRST_REGULAR_FD {
            let shifted = if matches!(syscall, Syscall::GuardedWriteNp | Syscall::GuardedPwriteNp) {
                // guarded_write_np(fd, guard, buf, nbyte)
                // guarded_pwrite_np(fd, guard, buf, nbyte, offset)
                TrapFrame {
                    number: frame.number,
                    arguments: [
                        frame.arguments[0],
                        frame.arguments[2],
                        frame.arguments[3],
                        frame.arguments[4],
                        0,
                        0,
                        0,
                        0,
                    ],
                    ..Default::default()
                }
            } else {
                TrapFrame {
                    number: frame.number,
                    arguments: frame.arguments,
                    ..Default::default()
                }
            };
            let positioned = matches!(syscall, Syscall::Pwrite | Syscall::GuardedPwriteNp);
            if let Some(result) = files::write(self, &shifted, positioned) {
                if result.is_ok() {
                    self.fcntl_state.mark_dirty(frame.arguments[0] as u32);
                }
                return Some(self.complete_bsd_result(frame, result));
            }
        }
        None
    }

    pub(super) fn dispatch_statfs(&self, frame: &mut TrapFrame, is_fd: bool) -> bool {
        // statfs64(path, buf) / fstatfs64(fd, buf): report a local APFS
        // filesystem so SQLite WAL / CoreData / Foundation volume queries succeed.
        let mut guest_path_buf = [0u8; 1024];
        let guest_path_opt: Option<String> = if is_fd {
            let fd = frame.arguments[0] as u32;
            if self.files.host(fd).is_none() {
                return self.complete_bsd_errno(frame, Errno::Ebadf);
            }
            self.files
                .path(fd, &mut guest_path_buf)
                .filter(|&n| n > 0)
                .map(|n| String::from_utf8_lossy(&guest_path_buf[..n - 1]).into_owned())
        } else {
            vpm_proc::copy_in_cstring(self, frame.arguments[0], 1024).ok()
        };
        let out_addr = frame.arguments[1];
        let mut buf = [0u8; STATFS64_SIZE];
        let m = vpm_proc::mount_for_guest_path(guest_path_opt.as_deref().unwrap_or("/"));
        vpm_proc::fill_statfs64_record(m, &mut buf);
        let err = self.copy_out.map_or(Errno::Efault.code(), |write| unsafe {
            if write(self.host_context, out_addr, buf.as_ptr(), buf.len()) == 0 {
                0
            } else {
                Errno::Efault.code()
            }
        });
        self.complete_bsd_status(frame, err)
    }

    pub(super) fn dispatch_getfsstat64(&self, frame: &mut TrapFrame) -> bool {
        // getfsstat64(struct statfs64 *buf, int bufsize, int flags)
        let out_addr = frame.arguments[0];
        let bufsize = frame.arguments[1] as i32;
        let total = vpm_proc::IOS_MOUNTS.len();
        if out_addr == 0 {
            return self.complete_bsd_ok(frame, total as u64);
        }
        if bufsize < 0 {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        let cap = (bufsize as usize) / STATFS64_SIZE;
        let count = cap.min(total);
        let Some(write) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut rec = [0u8; STATFS64_SIZE];
        for (i, m) in vpm_proc::IOS_MOUNTS.iter().take(count).enumerate() {
            vpm_proc::fill_statfs64_record(m, &mut rec);
            if unsafe {
                write(
                    self.host_context,
                    out_addr + (i * STATFS64_SIZE) as u64,
                    rec.as_ptr(),
                    STATFS64_SIZE,
                )
            } != 0
            {
                return self.complete_bsd_errno(frame, Errno::Efault);
            }
        }
        self.complete_bsd_ok(frame, count as u64)
    }

    pub(super) fn dispatch_sigaltstack(&self, frame: &mut TrapFrame) -> bool {
        // sigaltstack(const stack_t *ss, stack_t *oss): Darwin struct sigaltstack
        // is 24 bytes ({ void *ss_sp; size_t ss_size; int ss_flags; int pad; }).
        let oss = frame.arguments[1];
        if oss != 0 {
            const SS_DISABLE: i32 = 4;
            let mut old = [0u8; 24];
            old[16..20].copy_from_slice(&SS_DISABLE.to_le_bytes());
            let ok = self.copy_out.is_some_and(|write| unsafe {
                write(self.host_context, oss, old.as_ptr(), old.len()) == 0
            });
            if !ok {
                return self.complete_bsd_errno(frame, Errno::Efault);
            }
        }
        self.complete_bsd_ok(frame, 0)
    }

    pub(super) fn dispatch_thread_selfcounts(&self, frame: &mut TrapFrame) -> bool {
        // thread_selfcounts(int type, void *buf, size_t nbytes):
        // THSC_CPI (1) = 16B, THSC_TIME_CPI (2) = 48B, THSC_TIME_ENERGY_CPI (3) = 56B.
        let kind = frame.arguments[0] as i32;
        let out_addr = frame.arguments[1];
        let nbytes = frame.arguments[2] as usize;
        if !(1..=3).contains(&kind) || out_addr == 0 || nbytes == 0 || nbytes > 64 {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        let zeros = [0u8; 64];
        let ok = self.copy_out.is_some_and(|write| unsafe {
            write(self.host_context, out_addr, zeros.as_ptr(), nbytes) == 0
        });
        if ok {
            self.complete_bsd_ok(frame, 0)
        } else {
            self.complete_bsd_errno(frame, Errno::Efault)
        }
    }


    pub(super) fn dispatch_fsgetpath(&self, frame: &mut TrapFrame) -> Option<bool> {
        let (Some(read), Some(write)) = (self.copy_in, self.copy_out) else {
            return None;
        };
        let mut fsid = [0u8; 8];
        let mut path = [0u8; 1024];
        let mut size = path.len();
        let mut error = unsafe {
            read(
                self.host_context,
                frame.arguments[2],
                fsid.as_mut_ptr(),
                fsid.len(),
            )
        };
        if error == 0 {
            let fsid_val = i32::from_le_bytes(fsid[0..4].try_into().unwrap());
            let ino = frame.arguments[3];
            if let Some(cached) = files::lookup_inode_path(fsid_val, ino) {
                let bytes = cached.as_bytes();
                let need = bytes.len() + 1;
                if need <= path.len() {
                    path[..bytes.len()].copy_from_slice(bytes);
                    path[bytes.len()] = 0;
                    size = need;
                } else {
                    error = Errno::Enametoolong.code();
                }
            } else {
                let resolve = self.resolve_file_id?;
                error = unsafe {
                    resolve(
                        self.host_context,
                        u64::from_le_bytes(fsid),
                        ino,
                        path.as_mut_ptr(),
                        &mut size,
                    )
                };
            }
        }
        if error == 0 {
            if size > path.len() || size as u64 > frame.arguments[1] {
                error = Errno::Erange.code();
            } else {
                error = unsafe {
                    write(self.host_context, frame.arguments[0], path.as_ptr(), size)
                };
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, size as u64)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    pub(super) fn dispatch_dup(&self, frame: &mut TrapFrame) -> Option<bool> {
        let (Some(duplicate), Some(close)) = (self.duplicate, self.close) else {
            return None;
        };
        let mut path = [0u8; 1024];
        let mut result = 0;
        let mut error = Errno::Ebadf.code();
        if let Some(lease) =
            self.files
                .lease(frame.arguments[0] as u32, self.host_context, Some(close))
        {
            if let Some(size) = self.files.path(frame.arguments[0] as u32, &mut path) {
                let src_fd = frame.arguments[0] as u32;
                let ofd_id = self.files.ofd_id(src_fd).unwrap_or(0);
                let mut cloned = -1;
                error = unsafe { duplicate(self.host_context, lease.host(), &mut cloned) };
                if error == 0 {
                    let inserted = if ofd_id != 0 {
                        self.files
                            .insert_from_with_ofd(3, cloned, &path[..size - 1], lease.kind(), ofd_id)
                    } else {
                        self.files
                            .insert_typed(cloned, &path[..size - 1], lease.kind())
                    };
                    if let Some(guest) = inserted {
                        self.fcntl_state.on_dup(src_fd, guest, false, false);
                        result = u64::from(guest);
                    } else {
                        if cloned >= 0 {
                            unsafe {
                                close(self.host_context, cloned);
                            }
                        }
                        error = Errno::Emfile.code();
                    }
                }
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, result)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    pub(super) fn dispatch_fileport_makeport(&self, frame: &mut TrapFrame) -> bool {
        let (Some(duplicate), Some(close), Some(copy_out)) =
            (self.duplicate, self.close, self.copy_out)
        else {
            return self.complete_bsd_errno(frame, Errno::Enosys);
        };
        let guest_fd = frame.arguments[0] as u32;
        let out_ptr = frame.arguments[1];
        if out_ptr == 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        let mut path = [0u8; 1024];
        let Some(lease) = self.files.lease(guest_fd, self.host_context, Some(close)) else {
            return self.complete_bsd_errno(frame, Errno::Ebadf);
        };
        let path_slice = match self.files.path(guest_fd, &mut path) {
            Some(size) if size > 0 => &path[..size - 1],
            _ => b"/dev/fd",
        };
        let mut cloned = -1;
        let dup_err = unsafe { duplicate(self.host_context, lease.host(), &mut cloned) };
        if dup_err != 0 || cloned < 0 {
            return self.complete_bsd_err(frame, if dup_err != 0 { dup_err } else { Errno::Ebadf.code() });
        }
        let Some(port) = self
            .mach_hub
            .register_fileport(self, cloned, path_slice, lease.kind())
        else {
            unsafe {
                close(self.host_context, cloned);
            }
            return self.complete_bsd_errno(frame, Errno::Enomem);
        };
        let bytes = port.to_le_bytes();
        if unsafe { copy_out(self.host_context, out_ptr, bytes.as_ptr(), bytes.len()) } != 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        self.complete_bsd_ok(frame, 0)
    }

    pub(super) fn dispatch_fileport_makefd(&self, frame: &mut TrapFrame) -> bool {
        let (Some(duplicate), Some(close)) = (self.duplicate, self.close) else {
            return self.complete_bsd_errno(frame, Errno::Enosys);
        };
        let port = frame.arguments[0] as u32;
        let Some((host_fd, path, kind)) = self.mach_hub.lookup_fileport(self.pid, port) else {
            return self.complete_bsd_errno(frame, Errno::Einval);
        };
        let mut cloned = -1;
        let dup_err = unsafe { duplicate(self.host_context, host_fd, &mut cloned) };
        if dup_err != 0 || cloned < 0 {
            return self.complete_bsd_err(frame, if dup_err != 0 { dup_err } else { Errno::Ebadf.code() });
        }
        let Some(guest_fd) = self.files.insert_typed(cloned, &path, kind) else {
            unsafe {
                close(self.host_context, cloned);
            }
            return self.complete_bsd_errno(frame, Errno::Emfile);
        };
        self.complete_bsd_ok(frame, u64::from(guest_fd))
    }

    pub(super) fn dispatch_readv(&self, frame: &mut TrapFrame) -> bool {
        let fd = frame.arguments[0];
        let iov_ptr = frame.arguments[1];
        let iovcnt = frame.arguments[2] as i32;
        if !(0..=1024).contains(&iovcnt) {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        if iovcnt == 0 {
            return self.complete_bsd_ok(frame, 0);
        }
        let Some(copy_in) = self.copy_in else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut total = 0u64;
        for i in 0..(iovcnt as u64) {
            let mut iov = [0u8; 16];
            let err = unsafe { copy_in(self.host_context, iov_ptr + i * 16, iov.as_mut_ptr(), 16) };
            if err != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Efault)
                };
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            if len == 0 {
                continue;
            }
            let mut sub = *frame;
            sub.number = Syscall::Read.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = base;
            sub.arguments[2] = len;
            match files::read(self, &sub) {
                Some(Ok(n)) => {
                    total += n;
                    if n < len {
                        break;
                    }
                }
                Some(Err(e)) => {
                    return if total > 0 {
                        self.complete_bsd_ok(frame, total)
                    } else {
                        self.complete_bsd_err(frame, e)
                    };
                }
                None => return self.complete_bsd_errno(frame, Errno::Ebadf),
            }
        }
        self.complete_bsd_ok(frame, total)
    }

    pub(super) fn dispatch_writev(&self, frame: &mut TrapFrame) -> bool {
        let fd = frame.arguments[0];
        let iov_ptr = frame.arguments[1];
        let iovcnt = frame.arguments[2] as i32;
        if !(0..=1024).contains(&iovcnt) {
            return self.complete_bsd_errno(frame, Errno::Einval);
        }
        if iovcnt == 0 {
            return self.complete_bsd_ok(frame, 0);
        }
        let Some(copy_in) = self.copy_in else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        let mut total = 0u64;
        for i in 0..(iovcnt as u64) {
            let mut iov = [0u8; 16];
            let err = unsafe { copy_in(self.host_context, iov_ptr + i * 16, iov.as_mut_ptr(), 16) };
            if err != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Efault)
                };
            }
            let base = u64::from_le_bytes(iov[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov[8..16].try_into().unwrap());
            if len == 0 {
                continue;
            }
            let mut sub = *frame;
            sub.number = Syscall::Write.raw() as i64;
            sub.arguments[0] = fd;
            sub.arguments[1] = base;
            sub.arguments[2] = len;
            if self.dispatch_write(&mut sub, Syscall::Write).is_none() {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_errno(frame, Errno::Ebadf)
                };
            }
            if (sub.nzcv & CARRY) != 0 {
                return if total > 0 {
                    self.complete_bsd_ok(frame, total)
                } else {
                    self.complete_bsd_err(frame, sub.result[0] as u32)
                };
            }
            let n = sub.result[0];
            total += n;
            if n < len {
                break;
            }
        }
        self.complete_bsd_ok(frame, total)
    }

    pub(super) fn dispatch_fcntl(&self, frame: &mut TrapFrame) -> Option<bool> {
        fcntl_ops::dispatch_fcntl(self, &self.fcntl_state, frame)
    }

    #[cfg(unix)]
    pub(super) fn dispatch_socketpair(&self, frame: &mut TrapFrame) -> bool {
        // socketpair(domain, type, protocol, int sv[2])
        extern "C" {
            fn socketpair(domain: i32, ty: i32, protocol: i32, sv: *mut i32) -> i32;
            fn close(fd: i32) -> i32;
        }
        let domain = frame.arguments[0] as i32;
        let ty = (frame.arguments[1] as i32) & 0x0f; // strip flags, support SOCK_STREAM/SOCK_DGRAM
        let protocol = frame.arguments[2] as i32;
        let out_ptr = frame.arguments[3];
        if domain != 1 {
            // AF_UNIX == 1 on Darwin, Linux, and HarmonyOS
            return self.complete_bsd_errno(frame, Errno::Enotsup);
        }
        let Some(copy_out) = self.copy_out else {
            return self.complete_bsd_errno(frame, Errno::Efault);
        };
        if out_ptr == 0 {
            return self.complete_bsd_errno(frame, Errno::Efault);
        }
        let mut host_sv = [-1i32; 2];
        if unsafe { socketpair(1, ty, protocol, host_sv.as_mut_ptr()) } != 0 {
            return self.complete_bsd_errno(frame, Errno::Emfile);
        }
        if let Some(g0) = self.files.insert_socket(host_sv[0]) {
            if let Some(g1) = self.files.insert_socket(host_sv[1]) {
                let mut out_bytes = [0u8; 8];
                out_bytes[0..4].copy_from_slice(&g0.to_le_bytes());
                out_bytes[4..8].copy_from_slice(&g1.to_le_bytes());
                if unsafe { copy_out(self.host_context, out_ptr, out_bytes.as_ptr(), 8) } == 0 {
                    return self.complete_bsd_ok(frame, 0);
                }
                if let Some(close_cb) = self.close {
                    let _ = unsafe { self.files.close(g1, self.host_context, close_cb) };
                }
                host_sv[1] = -1;
            }
            if let Some(close_cb) = self.close {
                let _ = unsafe { self.files.close(g0, self.host_context, close_cb) };
            }
            host_sv[0] = -1;
        }
        unsafe {
            if host_sv[0] >= 0 {
                close(host_sv[0]);
            }
            if host_sv[1] >= 0 {
                close(host_sv[1]);
            }
        }
        self.complete_bsd_errno(frame, Errno::Efault)
    }

    #[cfg(not(unix))]
    pub(super) fn dispatch_socketpair(&self, frame: &mut TrapFrame) -> bool {
        self.complete_bsd_errno(frame, Errno::Enosys)
    }

    #[cfg(unix)]
    pub(super) fn dispatch_pipe(&self, frame: &mut TrapFrame) -> bool {
        // Darwin SYS_pipe(): returns [read_fd, write_fd] in x0, x1.
        extern "C" {
            fn pipe(fds: *mut i32) -> i32;
            fn close(fd: i32) -> i32;
        }
        let mut fds = [-1i32; 2];
        if unsafe { pipe(fds.as_mut_ptr()) } == 0 {
            if let Some(rfd) = self.files.insert(fds[0]) {
                if let Some(wfd) = self.files.insert(fds[1]) {
                    frame.result = [u64::from(rfd), u64::from(wfd)];
                    frame.nzcv &= !CARRY;
                    self.handled.fetch_add(1, Ordering::Relaxed);
                    return true;
                }
                if let Some(close_cb) = self.close {
                    let _ = unsafe { self.files.close(rfd, self.host_context, close_cb) };
                }
            }
            unsafe {
                if fds[0] >= 0 {
                    close(fds[0]);
                }
                if fds[1] >= 0 {
                    close(fds[1]);
                }
            }
        }
        self.complete_bsd_errno(frame, Errno::Emfile)
    }

    #[cfg(not(unix))]
    pub(super) fn dispatch_pipe(&self, frame: &mut TrapFrame) -> bool {
        self.complete_bsd_errno(frame, Errno::Enosys)
    }

    pub(super) fn dispatch_open(&self, frame: &mut TrapFrame, syscall: Syscall) -> Option<bool> {
        let (Some(open), Some(close)) = (self.open, self.close) else {
            return None;
        };
        let is_at = matches!(syscall, Syscall::Openat | Syscall::OpenatDprotectedNp);
        let mut path = [0u8; 1024];
        let mut length = None;
        let address = frame.arguments[if is_at { 1 } else { 0 }];
        if self.copy_in.is_some() {
            match Self::copy_in_cstr(self, address, &mut path) {
                Ok(n) => length = Some(n),
                Err(code) if code == Errno::Enametoolong.code() => {}
                Err(code) => return Some(self.complete_bsd_err(frame, code)),
            }
        }
        let mut parent = -1;
        if let Some(count) = length {
            let cwd_relative = !is_at || (frame.arguments[0] as u32 as i32) == AT_FDCWD;
            if cwd_relative && count > 0 && path[0] != b'/' {
                let cwd = vpm_proc::cwd_of(self.pid);
                let base = cwd.trim_end_matches('/');
                let new_len = base.len() + 1 + count;
                if new_len >= path.len() {
                    return Some(self.complete_bsd_errno(frame, Errno::Enametoolong));
                }
                let mut combined = [0u8; 1024];
                combined[..base.len()].copy_from_slice(base.as_bytes());
                combined[base.len()] = b'/';
                combined[base.len() + 1..new_len].copy_from_slice(&path[..count]);
                path = combined;
                length = Some(new_len);
            }
        }
        if is_at && length.is_some() && path[0] != b'/' {
            let dir = frame.arguments[0] as u32 as i32;
            let mut combined = [0u8; 1024];
            let prefix = if dir == AT_FDCWD {
                combined[0] = b'/';
                1
            } else {
                let Some(fd) = self.files.host(dir as u32) else {
                    return Some(self.complete_bsd_errno(frame, Errno::Ebadf));
                };
                parent = fd;
                let Some(size) = self.files.path(dir as u32, &mut combined) else {
                    return Some(self.complete_bsd_errno(frame, Errno::Ebadf));
                };
                let mut size = size - 1;
                if size == 0 || combined[size - 1] != b'/' {
                    combined[size] = b'/';
                    size += 1;
                }
                size
            };
            let count = length.unwrap_or(0);
            if count == 0 {
                return Some(self.complete_bsd_errno(frame, Errno::Enoent));
            }
            if prefix + count >= path.len() {
                return Some(self.complete_bsd_errno(frame, Errno::Enametoolong));
            }
            combined[prefix..prefix + count].copy_from_slice(&path[..count]);
            path = combined;
            length = Some(prefix + count);
        }
        if let Some(count) = length {
            let p = &path[..count];
            if pty::is_ptmx_path(p) {
                return Some(match pty::open_ptmx(self) {
                    Ok(fd) => self.complete_bsd_ok(frame, u64::from(fd)),
                    Err(e) => self.complete_bsd_errno(frame, e),
                });
            }
            if pty::is_slave_tty_path(p) {
                return Some(match pty::open_slave(self, p) {
                    Ok(fd) => self.complete_bsd_ok(frame, u64::from(fd)),
                    Err(e) => self.complete_bsd_errno(frame, e),
                });
            }
        }
        let mut open_flags = 0u32;
        let mut host = -1;
        let mut error = if let Some(length) = length {
            let (flags_idx, mode_idx) = match syscall {
                Syscall::Open => (1, 2),
                Syscall::Openat => (2, 3),
                Syscall::OpenDprotectedNp => (1, 4),
                Syscall::OpenatDprotectedNp => (2, 5),
                // guarded_open_np(path, guard, guardflags, flags, mode)
                Syscall::GuardedOpenNp => (3, 4),
                // guarded_open_dprotected_np(path, guard, guardflags, flags, class, dpflags, mode)
                Syscall::GuardedOpenDprotectedNp => (3, 6),
                _ => unreachable!("non-open syscall routed to dispatch_open"),
            };
            open_flags = frame.arguments[flags_idx] as u32;
            unsafe {
                open(
                    self.host_context,
                    parent,
                    path.as_ptr(),
                    length,
                    open_flags,
                    frame.arguments[mode_idx] as u32,
                    &mut host,
                )
            }
        } else {
            Errno::Enametoolong.code()
        };
        let mut result = 0;
        if error == 0 {
            if let Some(guest) = self.files.insert_path(host, &path[..length.unwrap_or(0)]) {
                self.fcntl_state.on_open(guest, open_flags);
                result = u64::from(guest);
            } else {
                if host >= 0 {
                    unsafe {
                        close(self.host_context, host);
                    }
                }
                error = if host < 0 {
                    Errno::Eio.code()
                } else {
                    Errno::Emfile.code()
                };
            }
        }
        Some(if error == 0 {
            self.complete_bsd_ok(frame, result)
        } else {
            self.complete_bsd_err(frame, error)
        })
    }

    pub(super) fn dispatch_bsdthread_ctl(&self, frame: &mut TrapFrame) -> Option<bool> {
        let res = posix_extras::bsdthread_ctl(self, &self.posix_extras, frame)?;
        Some(self.complete_bsd_result(frame, res))
    }

    pub(super) fn dispatch_work_interval_ctl(&self, frame: &mut TrapFrame) -> bool {
        let res = posix_extras::work_interval_ctl(self, &self.posix_extras, frame);
        self.complete_bsd_result(frame, res)
    }

    pub(super) fn dispatch_workq_kernreturn(&self, frame: &mut TrapFrame) -> bool {
        let res = posix_extras::workq_kernreturn(self, &self.posix_extras, frame);
        self.complete_bsd_result(frame, res)
    }

}
