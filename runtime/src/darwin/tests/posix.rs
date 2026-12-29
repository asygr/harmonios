use super::super::abi::STATFS64_SIZE;
use super::*;

#[test]
fn bootstrap_thread_id_and_reply_port_are_process_resources() {
    let process = Process::new(100, 10, 0x1_0000_0020);
    let mut frame = TrapFrame {
        number: 372,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0x1_0000_0020);
    frame.number = -26;
    assert!(process.dispatch(&mut frame));
    let first = frame.result[0];
    assert!(process.ports.has_receive(first as u32));
    assert!(process.dispatch(&mut frame));
    assert_ne!(first, frame.result[0]);
}

#[test]
fn unix_success_clears_only_carry_and_preserves_arguments() {
    let process = Process::new(1729, 10, 1730);
    let mut frame = TrapFrame {
        number: 20,
        arguments: [0xfeed; 8],
        nzcv: 0xf000_0000,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [1729, 0]);
    assert_eq!(frame.nzcv, 0xd000_0000);
    assert_eq!(frame.arguments, [0xfeed; 8]);
    frame.number = 39;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 10);
}

#[test]
fn unix_and_mach_failures_use_distinct_return_conventions() {
    let process = Process::new(1, 0, 2);
    let mut frame = TrapFrame {
        number: 0x7fff,
        ..Default::default()
    };
    assert!(!process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 78);
    assert_ne!(frame.nzcv & CARRY, 0);
    frame.number = -0x7fff;
    assert!(!process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 46);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(process.unsupported.load(Ordering::Relaxed), 2);
    assert_eq!(process.last_unsupported.load(Ordering::Relaxed), -0x7fff);
}

#[test]
fn mach_port_deallocate_releases_only_a_published_send_right() {
    let process = Process::new(1, 0, 2);
    assert!(process.ports.acquire_send(0x303));
    let mut frame = TrapFrame {
        number: -18,
        arguments: [0x103, 0x303, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert!(!process.ports.has_send(0x303));
    assert!(process.ports.acquire_send(0x303));
    assert!(process.ports.has_send(0x303));
    assert_eq!(process.ports.deallocate(0x303), 0);
    frame.arguments[1] = 0x304;
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 15);
}

#[test]
fn bsdthread_max_parallelism_uses_host_capacity_and_validates_arguments() {
    let process = Process::new(1, 0, 2);
    let expected = std::thread::available_parallelism()
        .map(|count| count.get() as u64)
        .unwrap_or(1);
    let mut frame = TrapFrame {
        number: 478,
        arguments: [0x800, 4, 1, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [expected, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    frame.arguments = [0x800, 6, 1, 0, 0, 0, 0, 0];
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [expected, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    for arguments in [
        [0x800, 0, 1, 0, 0, 0, 0, 0],
        [0x800, 4, 4, 0, 0, 0, 0, 0],
        [0x800, 4, 1, 1, 0, 0, 0, 0],
        [0x800, 4, 2, 0, 0, 0, 0, 0],
    ] {
        frame.arguments = arguments;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [22, 0]);
        assert_ne!(frame.nzcv & CARRY, 0);
    }
    frame.arguments = [0x800, 0, 2, 0, 0, 0, 0, 0];
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [expected, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    for op in [0x10u64, 0x20, 0x40, 0x80, 0x100, 0x200, 0x400] {
        frame.arguments = [op, 0, 0, 0, 0, 0, 0, 0];
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result, [0, 0]);
        assert_eq!(frame.nzcv & CARRY, 0);
    }
}

#[test]
fn thread_selfcounts_sigaltstack_and_getfsstat64_follow_darwin_abi() {
    let mut memory = vec![0xaau8; 4096];
    unsafe extern "C" fn write_vec(
        context: *const std::ffi::c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        let mem = &mut *(context as *mut Vec<u8>);
        let Some(end) = (address as usize).checked_add(size) else {
            return 14;
        };
        let Some(slice) = mem.get_mut(address as usize..end) else {
            return 14;
        };
        slice.copy_from_slice(std::slice::from_raw_parts(data, size));
        0
    }
    let mut process = Process::new(1, 0, 2);
    process.copy_out = Some(write_vec);
    process.host_context = (&mut memory as *mut Vec<u8>).cast();

    // thread_selfcounts(THSC_CPI=1, buf=64, nbytes=16) zero-fills buffer.
    let mut frame = TrapFrame {
        number: 186,
        arguments: [1, 64, 16, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(&memory[64..80], &[0u8; 16]);

    // sigaltstack(NULL, oss=128) reports SS_DISABLE (4) at offset 16..20.
    let mut frame = TrapFrame {
        number: 53,
        arguments: [0, 128, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [0, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(
        i32::from_le_bytes(memory[144..148].try_into().unwrap()),
        4
    );

    // getfsstat64(NULL, 0, MNT_NOWAIT) returns 1 mount.
    let mut frame = TrapFrame {
        number: 347,
        arguments: [0, 0, 2, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [1, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);

    // getfsstat64(buf=256, STATFS64_SIZE, MNT_NOWAIT) writes APFS root and returns 1.
    let mut frame = TrapFrame {
        number: 347,
        arguments: [256, STATFS64_SIZE as u64, 2, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result, [1, 0]);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(&memory[256 + 72..256 + 76], b"apfs");
}

#[test]
fn sandbox_identity_and_workqueue_queries_are_consistent() {
    let mut process = Process::new(1, 0, 2);
    for (number, expected) in [
        (24, 2000),
        (25, 2000),
        (43, 20),
        (47, 20),
        (327, 0),
        (367, 0),
    ] {
        let mut frame = TrapFrame {
            number,
            nzcv: CARRY,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], expected);
        assert_eq!(frame.nzcv & CARRY, 0);
    }

    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        if size != 4 || address != 16 && address != 32 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(address as usize), size);
        0
    }
    let mut memory = [0u8; 40];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    let mut frame = TrapFrame {
        number: 286,
        arguments: [16, 32, 0, 0, 0, 0, 0, 0],
        nzcv: CARRY,
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(u32::from_le_bytes(memory[16..20].try_into().unwrap()), 2000);
    assert_eq!(u32::from_le_bytes(memory[32..36].try_into().unwrap()), 20);
}

#[test]
fn pipe_fcntl_and_os_fault_with_payload_succeed() {
    extern "C" {
        fn close(fd: i32) -> i32;
    }
    unsafe extern "C" fn host_close(_: *const c_void, fd: i32) -> u32 {
        if close(fd) == 0 {
            0
        } else {
            9
        }
    }
    let mut process = Process::new(100, 1, 2);
    process.close = Some(host_close);
    let mut pipe_frame = TrapFrame {
        number: 42,
        ..Default::default()
    };
    assert!(process.dispatch(&mut pipe_frame));
    assert_eq!(pipe_frame.nzcv & CARRY, 0);
    let rfd = pipe_frame.result[0];
    let wfd = pipe_frame.result[1];
    assert!(rfd >= 3 && wfd >= 3 && rfd != wfd);

    // fcntl F_SETFD(FD_CLOEXEC) on pipe fd
    let mut setfd = TrapFrame {
        number: 92,
        arguments: [rfd, 2, 1, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut setfd));
    assert_eq!(setfd.nzcv & CARRY, 0);

    // Clean up both pipe fds via VFS close
    for fd in [rfd, wfd] {
        assert_eq!(
            unsafe { process.files.close(fd as u32, std::ptr::null(), host_close) },
            Some(0)
        );
    }

    // os_fault_with_payload (529) returns 0 non-fatally
    let mut fault_frame = TrapFrame {
        number: 529,
        ..Default::default()
    };
    assert!(process.dispatch(&mut fault_frame));
    assert_eq!(fault_frame.nzcv & CARRY, 0);
    assert_eq!(fault_frame.result[0], 0);
}

#[test]
fn mach_identity_ports_are_stable_and_distinct_in_each_process() {
    let process = Process::new(1, 0, 2);
    for (number, port) in [(-28, 0x103), (-27, 0x203), (-29, 0x303)] {
        let mut frame = TrapFrame {
            number,
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], port);
    }
    assert_eq!(process.handled.load(Ordering::Relaxed), 3);
}

#[test]
fn work_interval_ctl_creates_queries_and_destroys_intervals() {
    unsafe extern "C" fn read(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        let offset = address as usize;
        if offset + size > 64 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(context.cast::<u8>().add(offset), out, size);
        0
    }
    unsafe extern "C" fn write(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        let offset = address as usize;
        if offset + size > 64 {
            return 14;
        }
        std::ptr::copy_nonoverlapping(data, (context as *mut u8).add(offset), size);
        0
    }

    let mut memory = [0u8; 64];
    let create_flags: u32 = 0x20001; // COREANIMATION | JOINABLE
    memory[28..32].copy_from_slice(&create_flags.to_le_bytes());

    let mut process = Process::new(1, 0, 2);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);

    // CREATE2 (op=4) at guest address 16
    let mut frame = TrapFrame {
        number: 499,
        arguments: [4, 0, 16, 16, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(frame.nzcv & CARRY, 0);
    let id = u64::from_le_bytes(memory[16..24].try_into().unwrap());
    let port = u32::from_le_bytes(memory[24..28].try_into().unwrap());
    let out_flags = u32::from_le_bytes(memory[28..32].try_into().unwrap());
    assert_ne!(id, 0);
    assert_ne!(port, 0);
    assert!(process.ports.has_send(port));
    assert_eq!(out_flags, create_flags);

    // GET_FLAGS_FROM_PORT (op=9) at guest address 32
    let mut frame = TrapFrame {
        number: 499,
        arguments: [9, u64::from(port), 32, 16, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(
        u32::from_le_bytes(memory[44..48].try_into().unwrap()),
        create_flags
    );

    // NOTIFY (op=3), JOIN (op=5), INSTANCE_UPDATE (op=8)
    for op in [3u64, 5, 8] {
        let mut frame = TrapFrame {
            number: 499,
            arguments: [op, id, 0, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(frame.nzcv & CARRY, 0);
    }

    // Invalid length on CREATE2 returns EINVAL (22)
    let mut frame = TrapFrame {
        number: 499,
        arguments: [4, 0, 16, 8, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 22);
    assert_ne!(frame.nzcv & CARRY, 0);

    // DESTROY (op=2)
    let mut frame = TrapFrame {
        number: 499,
        arguments: [2, id, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
    assert_eq!(frame.nzcv & CARRY, 0);
    assert!(process.posix_extras.work_interval_lookup_by_id(id).is_none());
}

#[test]
fn guarded_file_io_and_ofd_fcntl_succeed() {
    use std::ffi::c_void;
    unsafe extern "C" fn read(ctx: *const c_void, addr: u64, out: *mut u8, len: usize) -> u32 {
        let mem = &*(ctx as *const [u8; 128]);
        let Some(slice) = mem.get(addr as usize..addr as usize + len) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(slice.as_ptr(), out, len);
        0
    }
    unsafe extern "C" fn write(ctx: *const c_void, addr: u64, inp: *const u8, len: usize) -> u32 {
        let mem = &mut *(ctx as *mut [u8; 128]);
        let Some(slice) = mem.get_mut(addr as usize..addr as usize + len) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(inp, slice.as_mut_ptr(), len);
        0
    }
    unsafe extern "C" fn open(
        _ctx: *const c_void,
        _parent: i32,
        _path: *const u8,
        _len: usize,
        _flags: u32,
        _mode: u32,
        out: *mut i32,
    ) -> u32 {
        *out = 42;
        0
    }
    unsafe extern "C" fn close(_ctx: *const c_void, _fd: i32) -> u32 {
        0
    }
    unsafe extern "C" fn ftruncate(_ctx: *const c_void, _fd: i32, _len: u64) -> u32 {
        0
    }

    let mut mem = [0u8; 128];
    mem[0..10].copy_from_slice(b"/tmp/a.db\0");
    let mut process = Process::new(1, 0, 2);
    process.host_context = mem.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.open = Some(open);
    process.close = Some(close);
    process.file_truncate = Some(ftruncate);

    // guarded_open_np (441)
    let mut frame = TrapFrame {
        number: 441,
        arguments: [0, 0, 0x1f, 0x0900_0100, 0o600, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.nzcv & CARRY, 0);
    let fd = frame.result[0];
    assert!(fd >= 3);

    // fcntl F_OFD_SETLK (90) and F_OFD_GETLK (92)
    for cmd in [90u64, 91, 92, 93] {
        let mut f = TrapFrame {
            number: 92,
            arguments: [fd, cmd, 32, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut f));
        assert_eq!(f.nzcv & CARRY, 0);
        assert_eq!(f.result[0], 0);
    }
    assert_eq!(i16::from_le_bytes(mem[52..54].try_into().unwrap()), 2);

    // guarded_ftruncate_np (352) & change_fdguard_np (444)
    let mut trunc = TrapFrame {
        number: 352,
        arguments: [fd, 0, 4096, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut trunc));
    assert_eq!(trunc.nzcv & CARRY, 0);

    let mut chg = TrapFrame {
        number: 444,
        arguments: [fd, 0, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut chg));
    assert_eq!(chg.nzcv & CARRY, 0);

    // guarded_close_np (442)
    let mut cl = TrapFrame {
        number: 442,
        arguments: [fd, 0, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut cl));
    assert_eq!(cl.nzcv & CARRY, 0);
}

#[test]
fn madvise_accepts_reusable_hints_and_rejects_madv_zero() {
    let process = Process::new(1000, 1, 1);
    for advice in [0u64, 4, 5, 7, 8, 9, 10] {
        let mut frame = TrapFrame {
            number: Syscall::Madvise as i64,
            arguments: [0x10000, 0x4000, advice, 0, 0, 0, 0, 0],
            ..Default::default()
        };
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.nzcv & CARRY, 0, "advice {advice} should succeed");
        assert_eq!(frame.result[0], 0);
    }
    let mut zero = TrapFrame {
        number: Syscall::Madvise as i64,
        arguments: [0x10000, 0x4000, 11, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut zero));
    assert_ne!(zero.nzcv & CARRY, 0);
    assert_eq!(zero.result[0], u64::from(Errno::Enotsup.code()));
}

#[test]
fn copy_in_cstr_handles_page_boundaries_unmapped_tail_empty_and_too_long() {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;

    struct TwoPageMem {
        page0: [u8; 4096],
        page1: [u8; 4096],
        page1_mapped: bool,
    }

    unsafe extern "C" fn read(ctx: *const c_void, addr: u64, out: *mut u8, len: usize) -> u32 {
        let mem = &*(*(ctx as *const UnsafeCell<TwoPageMem>)).get();
        for i in 0..len {
            let a = addr as usize + i;
            let byte = if a < 4096 {
                mem.page0[a]
            } else if mem.page1_mapped && a < 8192 {
                mem.page1[a - 4096]
            } else {
                return 14;
            };
            *out.add(i) = byte;
        }
        0
    }

    let mem = UnsafeCell::new(TwoPageMem {
        page0: [0; 4096],
        page1: [0; 4096],
        page1_mapped: true,
    });
    unsafe {
        let m = &mut *mem.get();
        m.page0[100..112].copy_from_slice(b"/bin/launchd");
        m.page0[112] = 0;
        m.page0[4090..4096].copy_from_slice(b"/Syst/");
        m.page1[0..5].copy_from_slice(b"test\0");
        m.page0[200] = 0;
    }

    let mut process = Process::new(1, 0, 2);
    process.host_context = (&mem as *const UnsafeCell<TwoPageMem>).cast();
    process.copy_in = Some(read);

    let mut buf = [0u8; 32];
    assert_eq!(Process::copy_in_cstr(&process, 100, &mut buf), Ok(12));
    assert_eq!(&buf[..12], b"/bin/launchd");

    assert_eq!(Process::copy_in_cstr(&process, 4090, &mut buf), Ok(10));
    assert_eq!(&buf[..10], b"/Syst/test");

    assert_eq!(Process::copy_in_cstr(&process, 200, &mut buf), Ok(0));

    let mut small = [0u8; 4];
    assert_eq!(
        Process::copy_in_cstr(&process, 100, &mut small),
        Err(Errno::Enametoolong.code())
    );

    // Ending right before an unmapped page must not over-read page 1.
    unsafe {
        let m = &mut *mem.get();
        m.page1_mapped = false;
        m.page0[4088..4095].copy_from_slice(b"abc/def");
        m.page0[4095] = 0;
    }
    assert_eq!(Process::copy_in_cstr(&process, 4088, &mut buf), Ok(7));
    assert_eq!(&buf[..7], b"abc/def");

    // Crossing into unmapped page returns EFAULT.
    unsafe {
        (*mem.get()).page0[4095] = b'x';
    }
    assert_eq!(
        Process::copy_in_cstr(&process, 4088, &mut buf),
        Err(Errno::Efault.code())
    );
}

#[test]
fn fcntl_f_rdadvise_and_access_extended_succeed() {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;

    unsafe extern "C" fn stub_stat(
        _ctx: *const c_void,
        _fd: i32,
        path: *const u8,
        len: usize,
        _flags: u32,
        out: *mut u8,
        out_len: usize,
    ) -> u32 {
        assert!(out_len >= 144);
        let slice = std::slice::from_raw_parts(path, len);
        if slice == b"/var/ok" {
            let meta = std::slice::from_raw_parts_mut(out, out_len);
            meta.fill(0);
            meta[4..6].copy_from_slice(&0o755u16.to_le_bytes());
            0
        } else {
            Errno::Enoent.code()
        }
    }

    unsafe extern "C" fn stub_copy_in(
        ctx: *const c_void,
        addr: u64,
        out: *mut u8,
        len: usize,
    ) -> u32 {
        let buf = &*(*(ctx as *const UnsafeCell<Vec<u8>>)).get();
        let start = addr as usize;
        if start.checked_add(len).is_some_and(|e| e <= buf.len()) {
            std::ptr::copy_nonoverlapping(buf[start..start + len].as_ptr(), out, len);
            0
        } else {
            Errno::Efault.code()
        }
    }

    unsafe extern "C" fn stub_copy_out(
        ctx: *const c_void,
        addr: u64,
        src: *const u8,
        len: usize,
    ) -> u32 {
        let buf = &mut *(*(ctx as *const UnsafeCell<Vec<u8>>)).get();
        let start = addr as usize;
        if start.checked_add(len).is_some_and(|e| e <= buf.len()) {
            std::ptr::copy_nonoverlapping(src, buf[start..start + len].as_mut_ptr(), len);
            0
        } else {
            Errno::Efault.code()
        }
    }

    let mut process = Process::new(1000, 1, 1);
    let fd = process
        .files
        .insert_from(3, 42, b"/var/ok", crate::vfs::DescriptorKind::File)
        .expect("insert regular fd");
    let mut rdadvise = TrapFrame {
        number: Syscall::Fcntl as i64,
        arguments: [u64::from(fd), 44, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut rdadvise));
    assert_eq!(rdadvise.nzcv & CARRY, 0);
    assert_eq!(rdadvise.result[0], 0);

    let mut arena = vec![0u8; 512];
    // Build 3 descriptors at offset 16 (total 48 bytes), reusing path on descriptor 1.
    arena[16..20].copy_from_slice(&48u32.to_le_bytes()); // off 0 -> "/var/ok"
    arena[20..24].copy_from_slice(&4i32.to_le_bytes()); // R_OK
    arena[32..36].copy_from_slice(&0u32.to_le_bytes()); // reuse "/var/ok"
    arena[36..40].copy_from_slice(&1i32.to_le_bytes()); // X_OK
    arena[48..52].copy_from_slice(&72u32.to_le_bytes()); // off 2 -> "/var/missing"
    arena[52..56].copy_from_slice(&4i32.to_le_bytes()); // R_OK
    arena[64..72].copy_from_slice(b"/var/ok\0");
    arena[88..101].copy_from_slice(b"/var/missing\0");

    let mem = UnsafeCell::new(arena);
    process.host_context = (&mem as *const UnsafeCell<Vec<u8>>).cast();
    process.file_stat = Some(stub_stat);
    process.copy_in = Some(stub_copy_in);
    process.copy_out = Some(stub_copy_out);

    let mut frame = TrapFrame {
        number: Syscall::AccessExtended as i64,
        arguments: [16, 100, 256, 501, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.nzcv & CARRY, 0);
    assert_eq!(frame.result[0], 0);

    let out = unsafe { &*mem.get() };
    assert_eq!(i32::from_le_bytes(out[256..260].try_into().unwrap()), 0);
    assert_eq!(i32::from_le_bytes(out[260..264].try_into().unwrap()), 0);
    assert_eq!(
        i32::from_le_bytes(out[264..268].try_into().unwrap()),
        Errno::Enoent.code() as i32
    );
}
