use super::{
    copy_in_bytes, copy_out_bytes, read_le_i32, read_le_i64, read_le_u64, AioCompletion, State,
};
use crate::darwin::abi::Errno;
use crate::darwin::{Process, TrapFrame};
use crate::vfs::DescriptorKind;

// ============================================================================
// 10. POSIX AIO (246, 247, 313..=320)
// ============================================================================

pub(super) const AIO_ALLDONE: u64 = 1;
const AIO_CANCEL_ALL_NP: i32 = 0x8041_4c4c_u32 as i32;
const AIO_LISTIO_MAX: usize = 16;
const LIO_NOP: i32 = 0;
pub(super) const LIO_READ: i32 = 1;
const LIO_WRITE: i32 = 2;
const LIO_READV: i32 = 3;
const LIO_WRITEV: i32 = 4;
const LIO_NOWAIT: i32 = 1;
pub(super) const LIO_WAIT: i32 = 2;
pub(super) const DARWIN_O_SYNC: i32 = 0x0080;
const DARWIN_O_DSYNC: i32 = 0x40_0000;
const MAX_AIO_IOV: usize = 1024;
const AIO_CHUNK_SIZE: usize = 64 * 1024;

struct ParsedAiocb {
    fildes: i32,
    offset: i64,
    buf: u64,
    nbytes: u64,
    reqprio: i32,
    lio_opcode: i32,
}

fn read_aiocb(process: &Process, aiocbp: u64, with_opcode: bool) -> Result<ParsedAiocb, u32> {
    if aiocbp == 0 {
        return Err(Errno::Einval.code());
    }
    let mut raw = [0u8; 80];
    let len = if with_opcode { 80 } else { 40 };
    copy_in_bytes(process, aiocbp, &mut raw[..len])?;
    Ok(ParsedAiocb {
        fildes: read_le_i32(&raw, 0),
        offset: read_le_i64(&raw, 8),
        buf: read_le_u64(&raw, 16),
        nbytes: read_le_u64(&raw, 24),
        reqprio: read_le_i32(&raw, 32),
        lio_opcode: if with_opcode {
            read_le_i32(&raw, 72)
        } else {
            0
        },
    })
}

fn validate_aiocb_basic(cb: &ParsedAiocb) -> Result<u32, u32> {
    if cb.fildes < 0 {
        return Err(Errno::Ebadf.code());
    }
    if cb.offset < 0 || cb.reqprio < 0 {
        return Err(Errno::Einval.code());
    }
    Ok(cb.fildes as u32)
}

fn exec_pread_range(
    process: &Process,
    host_fd: i32,
    offset: i64,
    dst_addr: u64,
    nbytes: usize,
) -> (u32, usize) {
    let Some(read_fn) = process.file_read else {
        return (Errno::Enosys.code(), 0);
    };
    if nbytes == 0 {
        return (0, 0);
    }
    if dst_addr == 0 {
        return (Errno::Efault.code(), 0);
    }
    let mut total = 0usize;
    let mut scratch = vec![0u8; nbytes.min(AIO_CHUNK_SIZE)];
    while total < nbytes {
        let want = (nbytes - total).min(scratch.len());
        let mut got = 0usize;
        let rc = unsafe {
            read_fn(
                process.host_context,
                host_fd,
                scratch.as_mut_ptr(),
                want,
                offset.saturating_add(total as i64),
                &mut got,
            )
        };
        if rc != 0 {
            return if total > 0 { (0, total) } else { (rc, 0) };
        }
        if got == 0 {
            break;
        }
        if got > want {
            return if total > 0 {
                (0, total)
            } else {
                (Errno::Eio.code(), 0)
            };
        }
        if let Err(e) = copy_out_bytes(
            process,
            dst_addr.wrapping_add(total as u64),
            &scratch[..got],
        ) {
            return (e, total);
        }
        total += got;
        if got < want {
            break;
        }
    }
    (0, total)
}

fn exec_pwrite_range(
    process: &Process,
    host_fd: i32,
    offset: i64,
    src_addr: u64,
    nbytes: usize,
) -> (u32, usize) {
    let Some(write_fn) = process.file_write else {
        return (Errno::Enosys.code(), 0);
    };
    if nbytes == 0 {
        return (0, 0);
    }
    if src_addr == 0 {
        return (Errno::Efault.code(), 0);
    }
    let mut total = 0usize;
    let mut scratch = vec![0u8; nbytes.min(AIO_CHUNK_SIZE)];
    while total < nbytes {
        let want = (nbytes - total).min(scratch.len());
        if let Err(e) = copy_in_bytes(
            process,
            src_addr.wrapping_add(total as u64),
            &mut scratch[..want],
        ) {
            return (e, total);
        }
        let mut wrote = 0usize;
        let rc = unsafe {
            write_fn(
                process.host_context,
                host_fd,
                scratch.as_ptr(),
                want,
                offset.saturating_add(total as i64),
                &mut wrote,
            )
        };
        if rc != 0 {
            return if total > 0 { (0, total) } else { (rc, 0) };
        }
        if wrote > want {
            return if total > 0 {
                (0, total)
            } else {
                (Errno::Eio.code(), 0)
            };
        }
        total += wrote;
        if wrote == 0 || wrote < want {
            break;
        }
    }
    (0, total)
}

fn exec_aio_single(
    process: &Process,
    cb: &ParsedAiocb,
    is_write: bool,
) -> Result<AioCompletion, u32> {
    let guest_fd = validate_aiocb_basic(cb)?;
    let Some(lease) = process
        .files
        .lease(guest_fd, process.host_context, process.close)
    else {
        return Err(Errno::Ebadf.code());
    };
    if lease.kind() != DescriptorKind::File {
        return Err(Errno::Ebadf.code());
    }
    let nbytes = usize::try_from(cb.nbytes).map_err(|_| Errno::Einval.code())?;
    let (errno, bytes) = if is_write {
        exec_pwrite_range(process, lease.host(), cb.offset, cb.buf, nbytes)
    } else {
        exec_pread_range(process, lease.host(), cb.offset, cb.buf, nbytes)
    };
    Ok(AioCompletion {
        fd: cb.fildes,
        errno,
        bytes,
    })
}

fn exec_aio_vectored(
    process: &Process,
    cb: &ParsedAiocb,
    is_write: bool,
) -> Result<AioCompletion, u32> {
    let guest_fd = validate_aiocb_basic(cb)?;
    let iovcnt = usize::try_from(cb.nbytes).map_err(|_| Errno::Einval.code())?;
    if iovcnt == 0 || iovcnt > MAX_AIO_IOV {
        return Err(Errno::Einval.code());
    }
    let Some(lease) = process
        .files
        .lease(guest_fd, process.host_context, process.close)
    else {
        return Err(Errno::Ebadf.code());
    };
    if lease.kind() != DescriptorKind::File {
        return Err(Errno::Ebadf.code());
    }
    let mut raw_iov = vec![0u8; iovcnt * 16];
    copy_in_bytes(process, cb.buf, &mut raw_iov)?;

    let mut total = 0usize;
    let mut cur_off = cb.offset;
    for chunk in raw_iov.chunks_exact(16) {
        let base = read_le_u64(chunk, 0);
        let len = usize::try_from(read_le_u64(chunk, 8)).map_err(|_| Errno::Einval.code())?;
        if len == 0 {
            continue;
        }
        let (err, moved) = if is_write {
            exec_pwrite_range(process, lease.host(), cur_off, base, len)
        } else {
            exec_pread_range(process, lease.host(), cur_off, base, len)
        };
        total += moved;
        cur_off = cur_off.saturating_add(moved as i64);
        if err != 0 {
            return Ok(AioCompletion {
                fd: cb.fildes,
                errno: if total > 0 { 0 } else { err },
                bytes: total,
            });
        }
        if moved < len {
            break;
        }
    }
    Ok(AioCompletion {
        fd: cb.fildes,
        errno: 0,
        bytes: total,
    })
}

pub(crate) fn aio_read(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let cb = read_aiocb(process, aiocbp, false)?;
    let comp = exec_aio_single(process, &cb, false)?;
    state
        .aio
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(aiocbp, comp);
    Ok(0)
}

pub(crate) fn aio_write(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let cb = read_aiocb(process, aiocbp, false)?;
    let comp = exec_aio_single(process, &cb, true)?;
    state
        .aio
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(aiocbp, comp);
    Ok(0)
}

pub(crate) fn aio_readv(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let cb = read_aiocb(process, aiocbp, false)?;
    let comp = exec_aio_vectored(process, &cb, false)?;
    state
        .aio
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(aiocbp, comp);
    Ok(0)
}

pub(crate) fn aio_writev(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let cb = read_aiocb(process, aiocbp, false)?;
    let comp = exec_aio_vectored(process, &cb, true)?;
    state
        .aio
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(aiocbp, comp);
    Ok(0)
}

pub(crate) fn aio_fsync(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let op = frame.arguments[0] as i32;
    let aiocbp = frame.arguments[1];
    if op != DARWIN_O_SYNC && op != DARWIN_O_DSYNC && op != 0 {
        return Err(Errno::Einval.code());
    }
    let cb = read_aiocb(process, aiocbp, false)?;
    if cb.fildes < 0 {
        return Err(Errno::Ebadf.code());
    }
    let Some(lease) = process
        .files
        .lease(cb.fildes as u32, process.host_context, process.close)
    else {
        return Err(Errno::Ebadf.code());
    };
    if lease.kind() != DescriptorKind::File {
        return Err(Errno::Ebadf.code());
    }
    let err = if let Some(sync) = process.file_sync {
        unsafe { sync(process.host_context, lease.host()) }
    } else {
        0
    };
    state.aio.lock().unwrap_or_else(|e| e.into_inner()).insert(
        aiocbp,
        AioCompletion {
            fd: cb.fildes,
            errno: err,
            bytes: 0,
        },
    );
    Ok(0)
}

pub(crate) fn aio_error(_process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let guard = state.aio.lock().unwrap_or_else(|e| e.into_inner());
    let Some(entry) = guard.get(&aiocbp) else {
        return Err(Errno::Einval.code());
    };
    Ok(u64::from(entry.errno))
}

pub(crate) fn aio_return(_process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let aiocbp = frame.arguments[0];
    let Some(entry) = state
        .aio
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&aiocbp)
    else {
        return Err(Errno::Einval.code());
    };
    if entry.errno != 0 {
        Err(entry.errno)
    } else {
        Ok(entry.bytes as u64)
    }
}

pub(crate) fn aio_cancel(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let fd = frame.arguments[0] as i32;
    let aiocbp = frame.arguments[1];
    let guard = state.aio.lock().unwrap_or_else(|e| e.into_inner());
    if fd != AIO_CANCEL_ALL_NP {
        if fd < 0 {
            return Err(Errno::Ebadf.code());
        }
        let known_fd =
            process.files.host(fd as u32).is_some() || guard.values().any(|entry| entry.fd == fd);
        if !known_fd {
            return Err(Errno::Ebadf.code());
        }
    }
    if aiocbp != 0 {
        let Some(entry) = guard.get(&aiocbp) else {
            return Err(Errno::Einval.code());
        };
        if fd != AIO_CANCEL_ALL_NP && entry.fd != fd {
            return Err(Errno::Einval.code());
        }
    }
    // Operations execute to completion on submission, so all tracked ops are already done.
    Ok(AIO_ALLDONE)
}

pub(crate) fn aio_suspend(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let list_ptr = frame.arguments[0];
    let nent = frame.arguments[1] as i32;
    let timeout_ptr = frame.arguments[2];
    if nent < 0 || (nent as usize) > AIO_LISTIO_MAX * 64 {
        return Err(Errno::Einval.code());
    }
    if timeout_ptr != 0 {
        let mut ts = [0u8; 16];
        copy_in_bytes(process, timeout_ptr, &mut ts)?;
        let sec = read_le_i64(&ts, 0);
        let nsec = read_le_i64(&ts, 8);
        if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
            return Err(Errno::Einval.code());
        }
    }
    let count = nent as usize;
    if count == 0 {
        return Ok(0);
    }
    let mut raw_ptrs = vec![0u8; count * 8];
    copy_in_bytes(process, list_ptr, &mut raw_ptrs)?;
    let guard = state.aio.lock().unwrap_or_else(|e| e.into_inner());
    let mut saw_non_null = false;
    for chunk in raw_ptrs.chunks_exact(8) {
        let ptr = read_le_u64(chunk, 0);
        if ptr == 0 {
            continue;
        }
        saw_non_null = true;
        if guard.contains_key(&ptr) {
            return Ok(0);
        }
    }
    if !saw_non_null {
        Ok(0)
    } else {
        Err(Errno::Eagain.code())
    }
}

pub(crate) fn lio_listio(process: &Process, state: &State, frame: &TrapFrame) -> Result<u64, u32> {
    let mode = frame.arguments[0] as i32;
    let list_ptr = frame.arguments[1];
    let nent = frame.arguments[2] as i32;
    let _sigp = frame.arguments[3];
    if mode != LIO_WAIT && mode != LIO_NOWAIT {
        return Err(Errno::Einval.code());
    }
    if nent < 0 || (nent as usize) > AIO_LISTIO_MAX {
        return Err(Errno::Einval.code());
    }
    let count = nent as usize;
    if count == 0 {
        return Ok(0);
    }
    let mut raw_ptrs = vec![0u8; count * 8];
    copy_in_bytes(process, list_ptr, &mut raw_ptrs)?;

    let mut any_error = false;
    for chunk in raw_ptrs.chunks_exact(8) {
        let aiocbp = read_le_u64(chunk, 0);
        if aiocbp == 0 {
            continue;
        }
        let cb = match read_aiocb(process, aiocbp, true) {
            Ok(cb) => cb,
            Err(e) => {
                state.aio.lock().unwrap_or_else(|e| e.into_inner()).insert(
                    aiocbp,
                    AioCompletion {
                        fd: -1,
                        errno: e,
                        bytes: 0,
                    },
                );
                any_error = true;
                continue;
            }
        };
        let comp = match cb.lio_opcode {
            LIO_NOP => continue,
            LIO_READ => exec_aio_single(process, &cb, false),
            LIO_WRITE => exec_aio_single(process, &cb, true),
            LIO_READV => exec_aio_vectored(process, &cb, false),
            LIO_WRITEV => exec_aio_vectored(process, &cb, true),
            _ => Err(Errno::Einval.code()),
        };
        let entry = match comp {
            Ok(c) => {
                if c.errno != 0 {
                    any_error = true;
                }
                c
            }
            Err(e) => {
                any_error = true;
                AioCompletion {
                    fd: cb.fildes,
                    errno: e,
                    bytes: 0,
                }
            }
        };
        state
            .aio
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(aiocbp, entry);
    }
    if any_error {
        Err(Errno::Eio.code())
    } else {
        Ok(0)
    }
}

