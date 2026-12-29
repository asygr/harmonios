use super::*;
use crate::darwin::abi::KernReturn;
use crate::darwin::TrapFrame;
use super::aio::{AIO_ALLDONE, DARWIN_O_SYNC, LIO_READ, LIO_WAIT};
use std::time::Duration;
use super::sysv_ipc::{IPC_CREAT, IPC_NOWAIT, IPC_RMID, IPC_STAT, SEM_GETVAL, SEM_SETVAL};
use super::timers_sync::{
    EVENTLINK_SIGNAL_COUNT_MASK, EVENTLINK_SIGNAL_ERROR_SHIFT, MELSW_OPTION_NO_WAIT, MOD_TAI,
};
use std::ffi::c_void;

struct TestHost {
    memory: Vec<u8>,
    clock_mono_ns: u64,
    clock_real_ns: u64,
    file_data: Vec<u8>,
    synced_fds: Vec<i32>,
}

impl TestHost {
    fn new() -> Self {
        Self {
            memory: vec![0u8; 8192],
            clock_mono_ns: 10_000_000_000,
            clock_real_ns: 1_750_000_000_123_456_789,
            file_data: b"Hello Harmonios AIO world!".to_vec(),
            synced_fds: Vec::new(),
        }
    }
}

unsafe extern "C" fn host_copy_in(
    ctx: *const c_void,
    addr: u64,
    out: *mut u8,
    len: usize,
) -> u32 {
    let host = &*(ctx as *const TestHost);
    let Ok(start) = usize::try_from(addr) else {
        return Errno::Efault.code();
    };
    let Some(end) = start.checked_add(len) else {
        return Errno::Efault.code();
    };
    let Some(slice) = host.memory.get(start..end) else {
        return Errno::Efault.code();
    };
    std::ptr::copy_nonoverlapping(slice.as_ptr(), out, len);
    0
}

unsafe extern "C" fn host_copy_out(
    ctx: *const c_void,
    addr: u64,
    src: *const u8,
    len: usize,
) -> u32 {
    let host = &mut *(ctx as *mut TestHost);
    let Ok(start) = usize::try_from(addr) else {
        return Errno::Efault.code();
    };
    let Some(end) = start.checked_add(len) else {
        return Errno::Efault.code();
    };
    let Some(slice) = host.memory.get_mut(start..end) else {
        return Errno::Efault.code();
    };
    std::ptr::copy_nonoverlapping(src, slice.as_mut_ptr(), len);
    0
}

unsafe extern "C" fn host_clock(ctx: *const c_void, kind: u32, out: *mut u64) -> u32 {
    let host = &*(ctx as *const TestHost);
    *out = if kind == ClockKind::Realtime.raw() {
        host.clock_real_ns
    } else {
        host.clock_mono_ns
    };
    0
}

unsafe extern "C" fn host_file_read(
    ctx: *const c_void,
    _fd: i32,
    out: *mut u8,
    len: usize,
    offset: i64,
    got: *mut usize,
) -> u32 {
    let host = &*(ctx as *const TestHost);
    let off = offset.max(0) as usize;
    if off >= host.file_data.len() {
        *got = 0;
        return 0;
    }
    let avail = (host.file_data.len() - off).min(len);
    std::ptr::copy_nonoverlapping(host.file_data[off..].as_ptr(), out, avail);
    *got = avail;
    0
}

unsafe extern "C" fn host_file_write(
    ctx: *const c_void,
    _fd: i32,
    src: *const u8,
    len: usize,
    offset: i64,
    wrote: *mut usize,
) -> u32 {
    let host = &mut *(ctx as *mut TestHost);
    let off = offset.max(0) as usize;
    if off + len > host.file_data.len() {
        host.file_data.resize(off + len, 0);
    }
    let bytes = std::slice::from_raw_parts(src, len);
    host.file_data[off..off + len].copy_from_slice(bytes);
    *wrote = len;
    0
}

unsafe extern "C" fn host_file_sync(ctx: *const c_void, fd: i32) -> u32 {
    let host = &mut *(ctx as *mut TestHost);
    host.synced_fds.push(fd);
    0
}

fn make_process(host: &mut TestHost) -> Process {
    let mut p = Process::new(42, 1, 100);
    p.host_context = (host as *mut TestHost).cast();
    p.copy_in = Some(host_copy_in);
    p.copy_out = Some(host_copy_out);
    p.clock = Some(host_clock);
    p.file_read = Some(host_file_read);
    p.file_write = Some(host_file_write);
    p.file_sync = Some(host_file_sync);
    p
}

fn mkframe(args: &[u64]) -> TrapFrame {
    let mut f = TrapFrame::default();
    for (i, &v) in args.iter().enumerate().take(8) {
        f.arguments[i] = v;
    }
    f
}

#[test]
fn bsdthread_ctl_tracks_qos_overrides_async_overrides_and_flags() {
    let mut host = TestHost::new();
    host.memory[16..24].copy_from_slice(&0x15u64.to_le_bytes());
    let process = make_process(&mut host);
    let state = State::new();

    // SetQos via guest pointer
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x10, 0, 16, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 32, 0])),
        Some(Ok(0x15))
    );
    assert_eq!(read_le_u64(&host.memory, 32), 0x15);

    // QosOverrideStart raises effective QoS, QosOverrideEnd restores it
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x40, 0, 0x25, 0xaaa])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x25))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x80, 0, 0xaaa, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x15))
    );

    // Dispatch override + reset
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x400, 0, 0x31, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x31))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x200, 0, 0, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x15))
    );

    // Async override add & reset
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x401, 0, 0x41, 0xbbb])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x41))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x402, 0, 0xbbb, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x15))
    );

    // SetSelf, QosMaxParallelism, WorkqAllowKill, DispatchApplyAttr, WorkqAllowSigmask
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x100, 0x19, 0x503, 1])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x20, 0, 0, 0])),
        Some(Ok(0x19))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x800, 4, 1, 0])),
        Some(Ok(host_parallelism()))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x800, 4, 4, 0])),
        Some(Err(Errno::Einval.code()))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x1000, 1, 0, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x1000, 1, 1, 0])),
        Some(Err(Errno::Einval.code()))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x2000, 0x99, 0, 0])),
        Some(Ok(0))
    );
    assert_eq!(
        bsdthread_ctl(&process, &state, &mkframe(&[0x4000, 0x7, 0, 0])),
        Some(Ok(0))
    );
    assert_eq!(state.bsdthread.lock().unwrap().workq_allow_sigmask, 0x7);
}

#[test]
fn work_interval_ctl_tracks_create2_name_workload_notify_instances_and_flags() {
    let mut host = TestHost::new();
    let flags: u32 = 0x20001; // COREANIMATION | JOINABLE
    host.memory[28..32].copy_from_slice(&flags.to_le_bytes());
    host.memory[64..74].copy_from_slice(b"render_wi\0");
    host.memory[96..104].copy_from_slice(&0x1234_5678u64.to_le_bytes());
    host.memory[104..108].copy_from_slice(&0x5u32.to_le_bytes());
    let process = make_process(&mut host);
    let state = State::new();

    // Create2
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[4, 0, 16, 16])),
        Ok(0)
    );
    let id = read_le_u64(&host.memory, 16);
    let port = read_le_u32(&host.memory, 24);
    assert_ne!(id, 0);
    assert_ne!(port, 0);

    // SetName + SetWorkloadId
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[10, id, 64, 10])),
        Ok(0)
    );
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[11, id, 96, 12])),
        Ok(0)
    );
    let snap = state.work_interval_snapshot(id).unwrap();
    assert_eq!(
        snap,
        (port, flags, "render_wi".to_string(), 0x1234_5678, 0x5)
    );

    // GetFlags (4B) & GetFlagsFromPort (16B)
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[6, id, 128, 4])),
        Ok(0)
    );
    assert_eq!(read_le_u32(&host.memory, 128), flags);
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[9, u64::from(port), 144, 16])),
        Ok(0)
    );
    assert_eq!(read_le_u64(&host.memory, 144), id);
    assert_eq!(read_le_u32(&host.memory, 156), flags);

    // InstanceCreate + InstanceUpdate + Notify + Join + Destroy
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[7, id, 200, 8])),
        Ok(0)
    );
    let inst_id = read_le_u64(&host.memory, 200);
    assert_ne!(inst_id, 0);
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[8, id, 200, 8])),
        Ok(0)
    );
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[3, id, 0, 0])),
        Ok(0)
    );
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[5, id, u64::from(port), 0])),
        Ok(0)
    );
    assert_eq!(
        work_interval_ctl(&process, &state, &mkframe(&[2, id, 0, 0])),
        Ok(0)
    );
    assert!(state.work_interval_lookup_by_id(id).is_none());
}

#[test]
fn workq_kernreturn_tracks_event_manager_priority_dispatch_config_and_narrowing() {
    unsafe extern "C" fn noop() {}
    let mut host = TestHost::new();
    host.memory[16..20].copy_from_slice(&1u32.to_le_bytes());
    host.memory[20..24].copy_from_slice(&0u32.to_le_bytes());
    let mut process = make_process(&mut host);
    process.wait_leave = Some(noop);
    process.wait_enter = Some(noop);
    let state = State::new();

    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x400, 16, 24, 0])),
        Ok(0)
    );
    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x80, 0, 0x400, 0])),
        Ok(0)
    );
    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x80, 0, 0x200, 0])),
        Ok(0)
    );
    assert_eq!(state.workq.lock().unwrap().event_manager_priority, 0x400);
    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x200, 0, 0, 0])),
        Ok(0)
    );
    // Request more threads than host parallelism -> ShouldNarrow returns 1
    let many = host_parallelism() + 2;
    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x20, 0, many, 0x8ff])),
        Ok(0)
    );
    assert_eq!(
        workq_kernreturn(&process, &state, &mkframe(&[0x200, 0, 0, 0])),
        Ok(1)
    );
}

#[test]
fn setitimer_and_getitimer_compute_real_remaining_time_and_validate() {
    let mut host = TestHost::new();
    // interval = 0.5s, value = 2.0s (stored at non-zero guest address 16)
    host.memory[16..24].copy_from_slice(&0i64.to_le_bytes());
    host.memory[24..28].copy_from_slice(&500_000i32.to_le_bytes());
    host.memory[32..40].copy_from_slice(&2i64.to_le_bytes());
    host.memory[40..44].copy_from_slice(&0i32.to_le_bytes());
    let process = make_process(&mut host);
    let state = State::new();

    assert_eq!(setitimer(&process, &state, &mkframe(&[0, 16, 64])), Ok(0));
    // Advance monotonic clock by 0.75s -> 1.25s remaining
    host.clock_mono_ns += 750_000_000;
    assert_eq!(getitimer(&process, &state, &mkframe(&[0, 128])), Ok(0));
    assert_eq!(read_le_i64(&host.memory, 128), 0);
    assert_eq!(read_le_i32(&host.memory, 136), 500_000);
    assert_eq!(read_le_i64(&host.memory, 144), 1);
    assert_eq!(read_le_i32(&host.memory, 152), 250_000);

    // Invalid which
    assert_eq!(
        getitimer(&process, &state, &mkframe(&[3, 128])),
        Err(Errno::Einval.code())
    );
}

#[test]
fn pthread_cancel_state_machine_tracks_enable_disable_and_pending() {
    let process = Process::new(1, 0, 2);
    let state = State::new();
    let self_port = IdentityPort::Thread.as_u64();

    // Not canceled initially
    assert_eq!(pthread_canceled(&process, &state, &mkframe(&[0])), Ok(0));
    // Disable cancellation, then mark canceled
    assert_eq!(pthread_canceled(&process, &state, &mkframe(&[2])), Ok(0));
    assert_eq!(
        pthread_markcancel(&process, &state, &mkframe(&[self_port])),
        Ok(0)
    );
    // Still returns 0 while disabled
    assert_eq!(pthread_canceled(&process, &state, &mkframe(&[0])), Ok(0));
    // Re-enable -> checking pending returns ECANCELED and clears pending
    assert_eq!(pthread_canceled(&process, &state, &mkframe(&[1])), Ok(0));
    assert_eq!(
        pthread_canceled(&process, &state, &mkframe(&[0])),
        Err(Errno::Ecanceled.code())
    );
    assert_eq!(pthread_canceled(&process, &state, &mkframe(&[0])), Ok(0));
}

#[test]
fn mach_eventlink_signal_and_wait_until_wake_and_timeout() {
    let mut host = TestHost::new();
    let process = make_process(&mut host);
    let state = State::new();
    let port = 0x1203u64;

    // NO_WAIT when count == 0 and waiting for > 0 -> OperationTimedOut
    let timed = mach_eventlink_wait_until(
        &process,
        &state,
        &mkframe(&[port, 0, 0, 1, u64::from(MELSW_OPTION_NO_WAIT)]),
    )
    .unwrap();
    assert_eq!(
        (timed >> EVENTLINK_SIGNAL_ERROR_SHIFT) as u32,
        KernReturn::OperationTimedOut.code()
    );

    // Signal from another thread wakes blocked waiter
    std::thread::scope(|scope| {
        let s_ref = &state;
        let waiter = scope.spawn(move || {
            let waiter_proc = Process::new(42, 1, 101);
            mach_eventlink_wait_until(&waiter_proc, s_ref, &mkframe(&[port, 0, 0, 1, 0]))
                .unwrap()
        });
        std::thread::sleep(Duration::from_millis(10));
        let sig = mach_eventlink_signal(&process, s_ref, &mkframe(&[port, 5])).unwrap();
        assert_eq!(sig & EVENTLINK_SIGNAL_COUNT_MASK, 5);
        let woke = waiter.join().unwrap();
        assert_eq!(woke & EVENTLINK_SIGNAL_COUNT_MASK, 5);
        assert_eq!((woke >> EVENTLINK_SIGNAL_ERROR_SHIFT) as u32, 0);
    });

    // Combined signal_wait_until advances count and returns immediately when signal > wait
    let combined =
        mach_eventlink_signal_wait_until(&process, &state, &mkframe(&[port, 5, 8, 0, 1, 0]))
            .unwrap();
    assert_eq!(combined & EVENTLINK_SIGNAL_COUNT_MASK, 8);
    assert_eq!((combined >> EVENTLINK_SIGNAL_ERROR_SHIFT) as u32, 0);
}

#[test]
fn groups_priority_and_ntp_round_trip() {
    let mut host = TestHost::new();
    // Set groups [100, 200, 300] at non-zero guest address 16
    host.memory[16..20].copy_from_slice(&100u32.to_le_bytes());
    host.memory[20..24].copy_from_slice(&200u32.to_le_bytes());
    host.memory[24..28].copy_from_slice(&300u32.to_le_bytes());
    let process = make_process(&mut host);
    let state = State::new();

    assert_eq!(setgroups(&process, &state, &mkframe(&[3, 16])), Ok(0));
    assert_eq!(getgroups(&process, &state, &mkframe(&[0, 0])), Ok(3));
    assert_eq!(getgroups(&process, &state, &mkframe(&[3, 64])), Ok(3));
    assert_eq!(read_le_u32(&host.memory, 64), 100);
    assert_eq!(read_le_u32(&host.memory, 68), 200);
    assert_eq!(read_le_u32(&host.memory, 72), 300);

    // Groups: setsgroups/getsgroups & setwgroups/getwgroups
    let guid = [0xabu8; 16];
    host.memory[200..216].copy_from_slice(&guid);
    assert_eq!(setsgroups(&process, &state, &mkframe(&[16, 200])), Ok(0));
    host.memory[240..244].copy_from_slice(&32i32.to_le_bytes());
    assert_eq!(getsgroups(&process, &state, &mkframe(&[240, 256])), Ok(0));
    assert_eq!(read_le_i32(&host.memory, 240), 16);
    assert_eq!(&host.memory[256..272], &guid);

    let wguid = [0xcdu8; 16];
    host.memory[300..316].copy_from_slice(&wguid);
    assert_eq!(setwgroups(&process, &state, &mkframe(&[16, 300])), Ok(0));
    host.memory[340..344].copy_from_slice(&32i32.to_le_bytes());
    assert_eq!(getwgroups(&process, &state, &mkframe(&[340, 356])), Ok(0));
    assert_eq!(read_le_i32(&host.memory, 340), 16);
    assert_eq!(&host.memory[356..372], &wguid);

    // Priority clamped to [-20, 20]
    assert_eq!(
        setpriority(&process, &state, &mkframe(&[0, 0, (-50i32) as u64])),
        Ok(0)
    );
    assert_eq!(
        getpriority(&process, &state, &mkframe(&[0, 0])),
        Ok((-20i64) as u64)
    );

    // adjtime + ntp_adjtime + ntp_gettime + bridge remote time
    host.memory[400..408].copy_from_slice(&2i64.to_le_bytes());
    host.memory[408..412].copy_from_slice(&500i32.to_le_bytes());
    assert_eq!(adjtime(&process, &state, &mkframe(&[400, 420])), Ok(0));
    assert_eq!(adjtime(&process, &state, &mkframe(&[0, 420])), Ok(0));
    assert_eq!(read_le_i64(&host.memory, 420), 2);
    assert_eq!(read_le_i32(&host.memory, 428), 500);

    host.memory[500..504].copy_from_slice(&MOD_TAI.to_le_bytes());
    host.memory[548..556].copy_from_slice(&38i64.to_le_bytes());
    assert_eq!(ntp_adjtime(&process, &state, &mkframe(&[500])), Ok(0));

    assert_eq!(ntp_gettime(&process, &state, &mkframe(&[128])), Ok(0));
    assert_eq!(read_le_i64(&host.memory, 128), 1_750_000_000);
    assert_eq!(read_le_i64(&host.memory, 136), 123_456_789);
    assert_eq!(read_le_i64(&host.memory, 160), 38); // updated TAI
    assert_eq!(
        mach_bridge_remote_time(&process, &state, &mkframe(&[0x5555])),
        Ok(0x5555)
    );
}

#[test]
fn sysv_shm_sem_and_msg_round_trip() {
    let mut host = TestHost::new();
    let process = make_process(&mut host);
    let state = State::new();

    // SysV SHM: shmget -> shmat -> shmctl(IPC_STAT) -> shmdt -> shmctl(IPC_RMID)
    let shmid = shmget(
        &process,
        &state,
        &mkframe(&[0x1234, 4096, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    let addr = shmat(&process, &state, &mkframe(&[shmid, 0, 0])).unwrap();
    assert_ne!(addr, 0);
    assert_eq!(
        shmctl(&process, &state, &mkframe(&[shmid, IPC_STAT as u64, 256])),
        Ok(0)
    );
    assert_eq!(read_le_u64(&host.memory, 256 + 24), 4096);
    assert_eq!(read_le_u16(&host.memory, 256 + 40), 1); // nattch == 1
    assert_eq!(shmdt(&process, &state, &mkframe(&[addr])), Ok(0));
    assert_eq!(
        shmctl(&process, &state, &mkframe(&[shmid, IPC_RMID as u64, 0])),
        Ok(0)
    );

    // SysV SEM: semget -> semctl(SETVAL) -> semop(-1, +2) -> semctl(GETVAL)
    let semid = semget(
        &process,
        &state,
        &mkframe(&[0x2345, 2, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    assert_eq!(
        semctl(
            &process,
            &state,
            &mkframe(&[semid, 0, SEM_SETVAL as u64, 3])
        ),
        Ok(0)
    );
    // sembuf: sem_num=0, sem_op=-2, sem_flg=0
    host.memory[512..514].copy_from_slice(&0u16.to_le_bytes());
    host.memory[514..516].copy_from_slice(&(-2i16).to_le_bytes());
    host.memory[516..518].copy_from_slice(&0i16.to_le_bytes());
    assert_eq!(semop(&process, &state, &mkframe(&[semid, 512, 1])), Ok(0));
    assert_eq!(
        semctl(
            &process,
            &state,
            &mkframe(&[semid, 0, SEM_GETVAL as u64, 0])
        ),
        Ok(1)
    );
    // NOWAIT underflow returns EAGAIN
    assert_eq!(
        {
            host.memory[514..516].copy_from_slice(&(-5i16).to_le_bytes());
            host.memory[516..518].copy_from_slice(&(IPC_NOWAIT as i16).to_le_bytes());
            semop(&process, &state, &mkframe(&[semid, 512, 1]))
        },
        Err(Errno::Eagain.code())
    );

    // SysV MSG: msgget -> msgsnd(type=2, type=1) -> msgrcv(msgtyp=-2 picks lowest=1)
    let msqid = msgget(
        &process,
        &state,
        &mkframe(&[0x3456, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    host.memory[600..608].copy_from_slice(&2i64.to_le_bytes());
    host.memory[608..611].copy_from_slice(b"two");
    assert_eq!(
        msgsnd(&process, &state, &mkframe(&[msqid, 600, 3, 0])),
        Ok(0)
    );
    host.memory[640..648].copy_from_slice(&1i64.to_le_bytes());
    host.memory[648..651].copy_from_slice(b"one");
    assert_eq!(
        msgsnd(&process, &state, &mkframe(&[msqid, 640, 3, 0])),
        Ok(0)
    );
    let n = msgrcv(
        &process,
        &state,
        &mkframe(&[msqid, 700, 16, (-2i64) as u64, 0]),
    )
    .unwrap();
    assert_eq!(n, 3);
    assert_eq!(read_le_i64(&host.memory, 700), 1);
    assert_eq!(&host.memory[708..711], b"one");

    // Multiplexer dispatchers: shmsys(3=shmget), semsys(1=semget), msgsys(1=msgget)
    let shmid2 = shmsys(
        &process,
        &state,
        &mkframe(&[3, 0, 1024, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    assert_ne!(shmid2, 0);
    let semid2 = semsys(
        &process,
        &state,
        &mkframe(&[1, 0, 1, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    assert_ne!(semid2, 0);
    let msqid2 = msgsys(
        &process,
        &state,
        &mkframe(&[1, 0, u64::from(IPC_CREAT | 0o600)]),
    )
    .unwrap();
    assert_ne!(msqid2, 0);
}

#[test]
fn posix_aio_read_write_fsync_error_return_and_lio_listio() {
    let mut host = TestHost::new();
    let process = make_process(&mut host);
    let fd = process.files.insert(77).unwrap() as i32;
    let state = State::new();

    // Build aiocb at guest addr 1024: read 9 bytes at offset 6 into guest addr 1200
    let aiocb_read = 1024u64;
    host.memory[1024..1028].copy_from_slice(&fd.to_le_bytes());
    host.memory[1032..1040].copy_from_slice(&6i64.to_le_bytes());
    host.memory[1040..1048].copy_from_slice(&1200u64.to_le_bytes());
    host.memory[1048..1056].copy_from_slice(&9u64.to_le_bytes());

    assert_eq!(aio_read(&process, &state, &mkframe(&[aiocb_read])), Ok(0));
    assert_eq!(aio_error(&process, &state, &mkframe(&[aiocb_read])), Ok(0));
    assert_eq!(
        aio_cancel(&process, &state, &mkframe(&[fd as u64, aiocb_read])),
        Ok(AIO_ALLDONE)
    );
    assert_eq!(aio_return(&process, &state, &mkframe(&[aiocb_read])), Ok(9));
    assert_eq!(&host.memory[1200..1209], b"Harmonios");
    // Second aio_return on same aiocb returns EINVAL
    assert_eq!(
        aio_return(&process, &state, &mkframe(&[aiocb_read])),
        Err(Errno::Einval.code())
    );

    // aio_write at offset 0: write "Hi!!!" (5 bytes)
    let aiocb_write = 1400u64;
    host.memory[1500..1505].copy_from_slice(b"Hi!!!");
    host.memory[1400..1404].copy_from_slice(&fd.to_le_bytes());
    host.memory[1408..1416].copy_from_slice(&0i64.to_le_bytes());
    host.memory[1416..1424].copy_from_slice(&1500u64.to_le_bytes());
    host.memory[1424..1432].copy_from_slice(&5u64.to_le_bytes());
    assert_eq!(aio_write(&process, &state, &mkframe(&[aiocb_write])), Ok(0));
    assert_eq!(
        aio_return(&process, &state, &mkframe(&[aiocb_write])),
        Ok(5)
    );
    assert_eq!(&host.file_data[0..5], b"Hi!!!");

    // aio_fsync
    assert_eq!(
        aio_fsync(
            &process,
            &state,
            &mkframe(&[DARWIN_O_SYNC as u64, aiocb_write])
        ),
        Ok(0)
    );
    assert_eq!(
        aio_return(&process, &state, &mkframe(&[aiocb_write])),
        Ok(0)
    );
    assert_eq!(host.synced_fds, vec![77]);

    // lio_listio with LIO_READ at offset 0 (5 bytes -> "Hi!!!")
    let aiocb_lio = 2000u64;
    host.memory[2000..2004].copy_from_slice(&fd.to_le_bytes());
    host.memory[2008..2016].copy_from_slice(&0i64.to_le_bytes());
    host.memory[2016..2024].copy_from_slice(&2200u64.to_le_bytes());
    host.memory[2024..2032].copy_from_slice(&5u64.to_le_bytes());
    host.memory[2072..2076].copy_from_slice(&LIO_READ.to_le_bytes());
    host.memory[2100..2108].copy_from_slice(&aiocb_lio.to_le_bytes());
    assert_eq!(
        lio_listio(&process, &state, &mkframe(&[LIO_WAIT as u64, 2100, 1, 0])),
        Ok(0)
    );
    assert_eq!(aio_return(&process, &state, &mkframe(&[aiocb_lio])), Ok(5));
    assert_eq!(&host.memory[2200..2205], b"Hi!!!");

    // aio_readv with two iovecs (2 + 3 = 5 bytes from offset 0) + aio_suspend
    host.memory[2400..2408].copy_from_slice(&2600u64.to_le_bytes());
    host.memory[2408..2416].copy_from_slice(&2u64.to_le_bytes());
    host.memory[2416..2424].copy_from_slice(&2610u64.to_le_bytes());
    host.memory[2424..2432].copy_from_slice(&3u64.to_le_bytes());
    let aiocb_rv = 2500u64;
    host.memory[2500..2504].copy_from_slice(&fd.to_le_bytes());
    host.memory[2508..2516].copy_from_slice(&0i64.to_le_bytes());
    host.memory[2516..2524].copy_from_slice(&2400u64.to_le_bytes());
    host.memory[2524..2532].copy_from_slice(&2u64.to_le_bytes());
    assert_eq!(aio_readv(&process, &state, &mkframe(&[aiocb_rv])), Ok(0));
    host.memory[2700..2708].copy_from_slice(&aiocb_rv.to_le_bytes());
    assert_eq!(
        aio_suspend(&process, &state, &mkframe(&[2700, 1, 0])),
        Ok(0)
    );
    assert_eq!(aio_return(&process, &state, &mkframe(&[aiocb_rv])), Ok(5));
    assert_eq!(&host.memory[2600..2602], b"Hi");
    assert_eq!(&host.memory[2610..2613], b"!!!");
}
