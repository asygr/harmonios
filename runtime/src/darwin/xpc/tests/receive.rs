use super::*;

#[test]
fn scene_events_are_bounded_coalesced_and_guest_local() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let port = process.ports.construct(0x10).unwrap();
    let other = process.ports.construct(0x10).unwrap();
    let set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(port, set), 0);
    assert!(!register_scene_port(&process, 0));
    assert!(!post_scene_event(&process));
    assert!(register_scene_port(&process, port));
    assert!(register_scene_port(&process, port));
    assert!(!register_scene_port(&process, other));
    let mut frame = TrapFrame {
        arguments: [4096, 2, 0, 0, 0, u64::from(set) << 32, 512, 0],
        ..Default::default()
    };
    for _ in 0..10000 { assert!(post_scene_event(&process)); }
    frame.arguments[5] = u64::from(other) << 32;
    assert_eq!(receive_scene_once(&process, &frame), None);
    frame.arguments[5] = u64::from(set) << 32;
    frame.arguments[6] = 24; // needs the minimum 8-byte trailer too
    assert_eq!(receive_scene_once(&process, &frame), Some(RCV_TOO_LARGE));
    frame.arguments[6] = 512;
    frame.arguments[0] = 8190;
    assert_eq!(receive_scene_once(&process, &frame), Some(RCV_INVALID_DATA));
    assert_eq!(scene_event_generations(&process), [10000, 0]);
    frame.arguments[0] = 4096;
    assert_eq!(receive_scene_once(&process, &frame), Some(0));
    assert_eq!(scene_event_generations(&process), [10000, 10000]);
    assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
    assert_eq!(word(&memory[4096..], 4), Some(24));
    assert_eq!(word(&memory[4096..], 8), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(port));
    assert_eq!(word(&memory[4096..], 20), Some(SCENE_EVENT_ID));
    assert_eq!(receive_scene_once(&process, &frame), None);
    // Posting while ordinary transport is claimed must not lose the wake.
    process.xpc.with(|_| assert!(post_scene_event(&process))).unwrap();
    assert_eq!(receive_scene_once(&process, &frame), Some(0));
    assert_eq!(receive_scene_once(&process, &frame), None);
    let mut peer = Process::new(43, 1, 100);
    let mut peer_memory = [0u8; 8192];
    peer.copy_out = Some(write);
    peer.host_context = peer_memory.as_mut_ptr().cast();
    let peer_port = peer.ports.construct(0x10).unwrap();
    assert_eq!(peer_port, port); // names may match, namespaces must not
    assert!(register_scene_port(&peer, peer_port));
    assert!(post_scene_event(&process));
    frame.arguments[5] = u64::from(peer_port) << 32;
    assert_eq!(receive_scene_once(&peer, &frame), None);
    assert!(peer_memory.iter().all(|byte| *byte == 0));
    frame.arguments[5] = u64::from(set) << 32;
    assert_eq!(receive_scene_once(&process, &frame), Some(0));
    process.copy_in = Some(read);
    frame.arguments = [256, 2 | (1 << 32), 2 << 32, 0, 0, u64::from(set) << 32, 0, 0];
    memory[256..264].copy_from_slice(&1024u64.to_le_bytes());
    memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
    memory[276..280].copy_from_slice(&32u32.to_le_bytes());
    assert!(post_scene_event(&process));
    assert_eq!(receive(&process, &frame), Some(0));
    assert_eq!(word(&memory[4096..], 20), Some(SCENE_EVENT_ID));
    assert!(memory[1024..1056].iter().all(|byte| *byte == 0));
    assert_eq!(receive(&process, &frame), None);
    process.stopping.store(true, Ordering::Release);
    assert!(!post_scene_event(&process));
}

#[test]
fn scene_event_copyout_preserves_a_concurrent_post() {
    struct Context {
        memory: [u8; 8192],
        process: *const Process,
        post_on_write: bool,
    }
    unsafe extern "C" fn write_and_post(
        context: *const c_void, address: u64, data: *const u8, size: usize,
    ) -> u32 {
        let context = &mut *(context as *mut Context);
        let result = write(context.memory.as_mut_ptr().cast(), address, data, size);
        if result == 0 && context.post_on_write {
            context.post_on_write = false;
            assert!(post_scene_event(&*context.process));
        }
        result
    }
    let mut process = Process::new(42, 1, 99);
    let mut context = Context { memory: [0; 8192], process: &process, post_on_write: true };
    process.copy_out = Some(write_and_post);
    process.host_context = (&mut context as *mut Context).cast();
    let port = process.ports.construct(0x10).unwrap();
    assert!(register_scene_port(&process, port));
    assert!(post_scene_event(&process));
    let frame = TrapFrame {
        arguments: [4096, 2, 0, 0, 0, u64::from(port) << 32, 512, 0],
        ..Default::default()
    };
    assert_eq!(receive_scene_once(&process, &frame), Some(0));
    assert_eq!(receive_scene_once(&process, &frame), Some(0));
    assert_eq!(receive_scene_once(&process, &frame), None);
}

/// Sanitized protocol test for the launchd pipe registration, built from
/// the on-device wire capture (52 bytes, remote=0x1403, id "w00t").
/// Locks the raw descriptor tail words so any future capture drift fails
/// here instead of being mis-decoded. NOTE: under the XNU message.h
/// layout (LP64 userspace port descriptor = 12 bytes: name, pad1,
/// pad2:16, disposition@+10, type@+11): descriptor 1 =
/// MOVE_RECEIVE(disposition 16) of the launchd-side request port,
/// descriptor 2 = MAKE_SEND(disposition 20) of the client's receive
/// port. Both are plain PORT type - no fileport anywhere. Earlier
/// "fileport" and "unknown type 3" readings were hex-transcription
/// errors, corrected by programmatic decode of the capture.
#[test]
fn pipe_registration_wire_capture_decode() {
    let msg = hex(concat!(
        "13001380340000000314000000000000030f00007430307702000000",
        "032500000000000000001000032400000000000000001400"
    ));
    assert_eq!(msg.len(), 52);
    assert_eq!(word(&msg, 4), Some(52)); // msgh_size
    assert_eq!(word(&msg, 8), Some(0x1403)); // remote
    assert_eq!(word(&msg, 12), Some(0)); // msgh_local (fire-and-forget)
    assert_eq!(word(&msg, 20), Some(0x7730_3074)); // "w00t"
    assert_eq!(word(&msg, 24), Some(2)); // descriptor count
                                         // Descriptor 1 @28 (12-byte slot, XNU message.h LP64 layout:
                                         // name u32, pad1 u32, pad2 u16 @+8, disposition u8 @+10, type u8 @+11).
    assert_eq!(word(&msg, 28), Some(0x2503)); // name
    let tail1 = word(&msg, 36).unwrap();
    assert_eq!(tail1, 0x0010_0000);
    assert_eq!(tail1 >> 16 & 0xff, 16); // disposition byte 38 = MOVE_RECEIVE
    assert_eq!(tail1 >> 24 & 0xff, 0x00); // type byte 39 = PORT
                                          // Descriptor 2 @40: MOVE_SEND of the client's receive port.
    assert_eq!(word(&msg, 40), Some(0x2403)); // name
    let tail2 = word(&msg, 48).unwrap();
    assert_eq!(tail2, 0x0014_0000);
    assert_eq!(tail2 >> 16 & 0xff, 20); // disposition byte 50 = MAKE_SEND
    assert_eq!(tail2 >> 24 & 0xff, 0x00); // type byte 51 = PORT
}


#[test]
fn untimed_receive_waits_for_a_reply_and_cancels_with_balanced_gate_hooks() {
    use std::sync::atomic::AtomicUsize;
    static LEFT: AtomicUsize = AtomicUsize::new(0);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn leave() {
        LEFT.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn enter() {
        ENTERED.fetch_add(1, Ordering::SeqCst);
    }
    let mut memory = Box::new([0u8; 8192]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let port = process.ports.construct(0x1000).unwrap();
    let address = (&*process as *const Process) as usize;
    let start_receiver = || {
        std::thread::spawn(move || unsafe {
            receive(
                &*(address as *const Process),
                &TrapFrame {
                    number: -47,
                    arguments: [4096, 0x4_0700_020e, 0, 0, 0, u64::from(port) << 32, 512, 0],
                    ..Default::default()
                },
            )
        })
    };
    let wait_until_left = |prior| {
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while LEFT.load(Ordering::SeqCst) <= prior {
            assert!(
                std::time::Instant::now() < deadline,
                "receiver never released execution gate"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let receiver = start_receiver();
    wait_until_left(0);
    assert!(!receiver.is_finished());
    assert_eq!(
        process
            .xpc
            .with(|b| b.push_reply(
                port,
                ReplySender::LocalProcess,
                |bytes| unavailable_reply(bytes, port)
            )),
        Some(true)
    );
    process.xpc.notify();
    assert_eq!(receiver.join().unwrap(), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(port));
    let prior = LEFT.load(Ordering::SeqCst);
    let receiver = start_receiver();
    wait_until_left(prior);
    process.stopping.store(true, Ordering::Release);
    process.xpc.notify();
    assert_eq!(receiver.join().unwrap(), Some(0x10004005));
    assert_eq!(LEFT.load(Ordering::SeqCst), ENTERED.load(Ordering::SeqCst));
}

#[test]
fn unreplied_single_reply_port_returns_port_died() {
    unsafe extern "C" fn leave() {}
    unsafe extern "C" fn enter() {}
    let mut memory = vec![0u8; 32768];
    let mut process = Process::new(42, 1, 99);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let reply_port = process.ports.construct(0x1000).unwrap();
    let frame = TrapFrame {
        number: -47,
        arguments: [4096, 0x4_0700_020e, 0, 0, 0, u64::from(reply_port) << 32, 0x4000, 0],
        ..Default::default()
    };
    assert_eq!(receive(&process, &frame), Some(0));
    assert_eq!(word(&memory[4096..], 20), Some(71));
}

#[test]
fn blocking_receive_wakes_near_short_timer_deadline() {
    use std::time::Instant;
    static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        let origin = ORIGIN.get_or_init(Instant::now);
        unsafe { *output = origin.elapsed().as_nanos() as u64 + 1_000_000 };
        0
    }
    unsafe extern "C" fn leave() {}
    unsafe extern "C" fn enter() {}
    let mut memory = [0u8; 8192];
    let mut process = Process::new(42, 1, 99);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    process.clock = Some(clock);
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let timer = process.ports.construct_timer().unwrap();
    let set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(timer, set), 0);
    let mut now = 0u64;
    assert_eq!(unsafe { clock(std::ptr::null(), 0, &mut now) }, 0);
    assert_eq!(process.ports.arm_timer(timer, now + 3_000_000), 0);
    let frame = TrapFrame {
        number: -47,
        arguments: [4096, 0x0700_420e, 0, 0, 0, u64::from(set) << 32, 512, 0],
        ..Default::default()
    };
    let started = Instant::now();
    assert_eq!(receive(&process, &frame), Some(0));
    assert!(started.elapsed() < Duration::from_millis(15));
}

#[test]
fn ready_sources_are_fair_per_receiver_and_keep_failed_delivery() {
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        unsafe { *output = 100 }; 0
    }
    let mut memory = Box::new([0u8; 8192]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.clock = Some(clock);
    let scene = process.ports.construct(0x10).unwrap();
    let timer = process.ports.construct_timer().unwrap();
    let local = process.ports.construct(0x10).unwrap();
    let set = process.ports.allocate_port_set().unwrap();
    for member in [scene, timer, local] { assert_eq!(process.ports.insert_member(member, set), 0); }
    assert!(register_scene_port(&process, scene));
    for (i, value) in [0x13, 24, local, 0, 0, 0x1234u32].into_iter().enumerate() {
        put(&mut memory[..], 512 + i * 4, value);
    }
    let mut frame = TrapFrame { number: -47,
        arguments: [8190, 0x102, 0, 0, 0, u64::from(set) << 32, 512, 0],
        ..Default::default() };
    assert!(post_scene_event(&process));
    assert_eq!(receive_ready(&process, &frame, false), Some(RCV_INVALID_DATA));
    assert_eq!(process.ports.receive_cursor(set), 0);
    frame.arguments[0] = 4096;
    assert_eq!(receive_ready(&process, &frame, false), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(scene));
    process.ports.arm_timer(timer, 100);
    assert!(post_scene_event(&process));
    let before_failure = process.ports.receive_cursor(set);
    frame.arguments[6] = 24;
    assert_eq!(receive_ready(&process, &frame, false), Some(RCV_TOO_LARGE));
    assert_eq!(process.ports.timer_deadline(timer), Some(100));
    assert_eq!(process.ports.receive_cursor(set), before_failure);
    frame.arguments[6] = 512;
    assert_eq!(receive_ready(&process, &frame, false), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(timer));
    // All three producers remain ready. A fixed scene-first or timer-first
    // policy starves another real source indefinitely in this replay.
    for _ in 0..3 {
        for expected in [local, scene, timer] {
            assert!(post_scene_event(&process));
            process.ports.arm_timer(timer, 100);
            if !local_message_waiting(&process, local) {
                assert_eq!(send_local(&process, &frame, 512, 24), 0);
            }
            assert_eq!(receive_ready(&process, &frame, false), Some(0));
            assert_eq!(word(&memory[4096..], 12), Some(expected));
        }
    }
    let other = process.ports.allocate_port_set().unwrap();
    process.ports.set_receive_cursor(other, 3);
    assert_eq!(process.ports.receive_cursor(set), 2);
    process.ports.discard_unpublished(other);
    let replacement = process.ports.allocate_port_set().unwrap();
    assert_eq!(replacement >> 8, other >> 8);
    assert_ne!(replacement, other);
    assert_eq!(process.ports.receive_cursor(replacement), 0);
    process.ports.set_receive_cursor(other, 3);
    assert_eq!(process.ports.receive_cursor(replacement), 0);
}

#[test]
fn mach_timer_expiry_is_delivered_once_and_disarmed_only_after_copyout() {
    static NOW: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        unsafe { *output = NOW.load(Ordering::SeqCst) };
        0
    }
    let mut memory = Box::new([0u8; 8192]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_out = Some(write);
    process.clock = Some(clock);
    let timer = process.ports.construct_timer().unwrap();
    process.ports.arm_timer(timer, 100);
    let mut frame = TrapFrame {
        number: -47,
        arguments: [4096, 2, 0, 0, 0, u64::from(timer) << 32, 512, 0],
        ..Default::default()
    };
    NOW.store(99, Ordering::SeqCst);
    assert_eq!(receive_timer_once(&process, &frame), None);
    NOW.store(100, Ordering::SeqCst);
    assert_eq!(receive_timer_once(&process, &frame), Some(0));
    assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
    assert_eq!(word(&memory[4096..], 4), Some(48));
    assert_eq!(word(&memory[4096..], 8), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(timer));
    assert_eq!(word(&memory[4096..], 20), Some(0));
    assert_eq!(process.ports.timer_deadline(timer), None);
    assert_eq!(receive_timer_once(&process, &frame), None);
    process.ports.arm_timer(timer, 100);
    frame.arguments[6] = 47;
    assert_eq!(receive_timer_once(&process, &frame), Some(RCV_TOO_LARGE));
    assert_eq!(process.ports.timer_deadline(timer), Some(100));
}

#[test]
fn mach_timer_port_set_delivery_preserves_members_and_overwrite_buffers() {
    unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
        unsafe { *output = 100 };
        0
    }
    let mut memory = Box::new([0u8; 8192]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.clock = Some(clock);
    let timer = process.ports.construct_timer().unwrap();
    let unrelated = process.ports.construct_timer().unwrap();
    let set = process.ports.allocate_port_set().unwrap();
    let empty_set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(timer, set), 0);
    assert_eq!(process.ports.arm_timer(timer, 100), 0);
    assert_eq!(process.ports.arm_timer(unrelated, 1), 0);
    let mut frame = TrapFrame {
        number: -47,
        arguments: [4096, 2 | (3 << 24), 0, 0, 0, u64::from(set) << 32, 512, 0],
        ..Default::default()
    };
    assert_eq!(receive_ready(&process, &frame, false), Some(0));
    // XNU ipc_kmsg_copyout_header flips the send header's destination
    // into the receive header's local port, not its remote/reply port.
    assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
    assert_eq!(word(&memory[4096..], 4), Some(48));
    assert_eq!(word(&memory[4096..], 8), Some(0));
    assert_eq!(word(&memory[4096..], 12), Some(timer));
    assert_eq!(word(&memory[4096..], 52), Some(52));
    assert_eq!(word(&memory[4096..], 64), Some(1)); // kernel security token {0,1}
    assert!(memory[4164..4196].iter().all(|byte| *byte == 0)); // kernel audit token
    assert_eq!(process.ports.timer_deadline(timer), None);
    assert_eq!(process.ports.timer_deadline(unrelated), Some(1));
    assert!(process.ports.port_set_contains(set, timer));
    assert_eq!(receive_ready(&process, &frame, false), None);
    frame.arguments[5] = u64::from(empty_set) << 32;
    assert_eq!(receive_ready(&process, &frame, false), None);

    process.ports.arm_timer(timer, 100);
    frame.arguments = [
        256,
        2 | (1 << 32),
        2 << 32,
        0,
        0,
        u64::from(set) << 32,
        0,
        0,
    ];
    memory[256..264].copy_from_slice(&1024u64.to_le_bytes());
    memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
    memory[276..280].copy_from_slice(&55u32.to_le_bytes());
    assert_eq!(receive_ready(&process, &frame, true), Some(RCV_TOO_LARGE));
    assert_eq!(process.ports.timer_deadline(timer), Some(100));
    memory[276..280].copy_from_slice(&56u32.to_le_bytes());
    memory[264..272].copy_from_slice(&8190u64.to_le_bytes());
    assert_eq!(
        receive_ready(&process, &frame, true),
        Some(RCV_INVALID_DATA)
    );
    assert_eq!(process.ports.timer_deadline(timer), Some(100));
    memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
    assert_eq!(process.timer_deliveries.load(Ordering::Acquire), 1);
    assert_eq!(receive_ready(&process, &frame, true), Some(0));
    assert_eq!(process.timer_deliveries.load(Ordering::Acquire), 2);
    assert_eq!(word(&memory[4096..], 12), Some(timer));
    assert_eq!(word(&memory[4096..], 52), Some(8));
    assert!(memory[1024..1080].iter().all(|byte| *byte == 0));
    assert_eq!(receive_ready(&process, &frame, true), None);
}

#[test]
fn trailer_ctx_populates_mach_port_context_and_guard() {
    let process = Process::new(1000, 1, 1);
    let guarded = process.ports.construct(0x10).unwrap();
    assert!(process.ports.set_guard(guarded, 0x0000_61a0_1234_5678));
    assert_eq!(
        process.ports.get_context(guarded),
        Ok(0x0000_61a0_1234_5678)
    );
    let mut msg = [0u8; 24 + 68];
    msg[12..16].copy_from_slice(&guarded.to_le_bytes());
    encode_trailer(&process, &mut msg, 24, 60, ReplySender::LocalProcess);
    assert_eq!(
        u64::from_le_bytes(msg[24 + 52..24 + 60].try_into().unwrap()),
        0x0000_61a0_1234_5678
    );

    let mut vpm = [0u8; 24 + 68];
    encode_trailer_explicit(&mut vpm, 24, 68, 501, 1001, 1001, 0x0000_61b0_cafe_babe);
    assert_eq!(
        u64::from_le_bytes(vpm[24 + 52..24 + 60].try_into().unwrap()),
        0x0000_61b0_cafe_babe
    );
}

#[test]
fn requested_trailer_supports_all_mach_trailer_formats_zero_through_seven() {
    let expected = [
        (0u64, Some(8usize)),
        (1, Some(12)),
        (2, Some(20)),
        (3, Some(52)),
        (4, Some(60)),
        (5, Some(68)),
        (6, Some(68)),
        (7, Some(68)),
        (8, None),
        (255, None),
    ];
    for (format, size) in expected {
        assert_eq!(requested_trailer(format << 24), size, "format={format}");
    }
}

#[test]
fn mach_rcv_timeout_with_nonzero_ms_waits_and_times_out_or_wakes_and_supports_one_vector() {
    unsafe extern "C" fn noop_gate() {}

    let mut memory = [0u8; 8192];
    let mut process = Process::new(1001, 1, 1);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.wait_leave = Some(noop_gate);
    process.wait_enter = Some(noop_gate);

    let recv_port = process.ports.construct(0x10).unwrap();
    // 1. Timed receive with 30ms timeout on empty port waits >=25ms and returns MACH_RCV_TIMED_OUT.
    let vec_addr = 512usize;
    let rx_buf = 1024usize;
    memory[vec_addr..vec_addr + 8].copy_from_slice(&(rx_buf as u64).to_le_bytes());
    memory[vec_addr + 8..vec_addr + 16].copy_from_slice(&0u64.to_le_bytes());
    put(&mut memory[vec_addr..], 16, 0);
    put(&mut memory[vec_addr..], 20, 256);

    let timed_vec_frame = TrapFrame {
        number: -47,
        arguments: [
            vec_addr as u64,
            0x1_0000_0102 | (7 << 24), // MACH64_MSG_VECTOR | MACH_RCV_MSG | MACH_RCV_TIMEOUT
            (1u64 << 32),              // nvec = 1
            0,
            0,
            u64::from(recv_port) << 32,
            1,
            30, // 30ms timeout
        ],
        ..Default::default()
    };
    let t0 = std::time::Instant::now();
    assert_eq!(receive(&process, &timed_vec_frame), Some(0x1000_4003));
    assert!(t0.elapsed() >= Duration::from_millis(20));

    // 2. Same 1-vector receive wakes immediately once a local message is queued.
    let send_buf = 2048usize;
    put(&mut memory[send_buf..], 0, 19); // COPY_SEND
    put(&mut memory[send_buf..], 4, 24);
    put(&mut memory[send_buf..], 8, recv_port);
    put(&mut memory[send_buf..], 20, 0x1234);
    assert_eq!(send_local(&process, &TrapFrame::default(), send_buf as u64, 24), 0);
    assert_eq!(receive(&process, &timed_vec_frame), Some(0));
    assert_eq!(word(&memory[rx_buf..], 20), Some(0x1234));
}

#[test]
fn receive_vpm_once_writes_size_for_8_byte_rcv_large_probe_and_keeps_message() {
    let mut memory = [0u8; 8192];
    let mut process = Process::new(1002, 1, 1);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let recv_port = process.ports.construct(0x10).unwrap();

    let mut msg_bytes = vec![0u8; 64];
    put(&mut msg_bytes, 0, 0x1200);
    put(&mut msg_bytes, 4, 64);
    put(&mut msg_bytes, 12, recv_port);
    put(&mut msg_bytes, 20, 0x5678);
    assert!(process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
        dest_port: recv_port,
        bytes: msg_bytes,
        ool_segments: Vec::new(),
        auxiliary: Vec::new(),
        sender_pid: 1,
        sender_uid: 0,
        sender_tid: 1,
    }));

    let probe_addr = 1024u64;
    let probe_frame = TrapFrame {
        number: -47,
        arguments: [
            probe_addr,
            2 | RCV_LARGE | RCV_LARGE_IDENTITY | (7 << 24),
            0,
            0,
            0,
            u64::from(recv_port) << 32,
            8,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(receive_vpm_once(&process, &probe_frame), Some(RCV_TOO_LARGE));
    assert_eq!(word(&memory[probe_addr as usize..], 4), Some(64));

    let full_addr = 2048u64;
    let full_frame = TrapFrame {
        number: -47,
        arguments: [
            full_addr,
            2 | (7 << 24),
            0,
            0,
            0,
            u64::from(recv_port) << 32,
            256,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(receive_vpm_once(&process, &full_frame), Some(0));
    assert_eq!(word(&memory[full_addr as usize..], 20), Some(0x5678));
}

#[test]
fn request_notification_sim_handles_send_possible_dead_name_and_error_send_once() {
    let mut memory = [0u8; 8192];
    let mut process = Process::new(1003, 1, 1);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let notify = process.ports.construct(0).unwrap();
    let target = process.ports.construct(0x10).unwrap();

    // 1. SEND_POSSIBLE (66) with sync=1 immediately enqueues MACH_NOTIFY_SEND_POSSIBLE (66).
    assert_eq!(
        request_notification_sim(&process, target, 66, 1, notify, 21),
        Ok(0)
    );
    let rx_frame = TrapFrame {
        number: -47,
        arguments: [
            2048,
            2 | (7 << 24),
            0,
            0,
            0,
            u64::from(notify) << 32,
            256,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
    assert_eq!(word(&memory[2048..], 20), Some(66));
    assert_eq!(word(&memory[2048..], 32), Some(target));

    // 2. Kill target receive right leaving a DEAD_NAME slot, then request SEND_POSSIBLE (66):
    //    must increment dead_name refs and immediately enqueue MACH_NOTIFY_DEAD_NAME (72).
    assert_eq!(process.ports.destruct_relaxed_with_rescue(target, 0, false), 0);
    assert_eq!(process.ports.port_type(target), Ok(1 << 20));
    assert_eq!(
        process.ports.get_refs(target, crate::darwin::abi::MachPortRight::DeadName),
        Ok(1)
    );
    assert_eq!(
        request_notification_sim(&process, target, 66, 0, notify, 21),
        Ok(0)
    );
    assert_eq!(
        process.ports.get_refs(target, crate::darwin::abi::MachPortRight::DeadName),
        Ok(2)
    );
    assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
    assert_eq!(word(&memory[2048..], 20), Some(72));
    assert_eq!(word(&memory[2048..], 32), Some(target));

    // 3. DEAD_NAME (72) on an already-dead target returns InvalidArgument (4) AND fires
    //    MACH_NOTIFY_SEND_ONCE (71) onto notify.
    assert_eq!(
        request_notification_sim(&process, target, 72, 0, notify, 21),
        Err(4)
    );
    assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
    assert_eq!(word(&memory[2048..], 20), Some(71));
}

#[test]
fn local_only_sync_xpc_reply_wait_unblocks_only_matching_biometrickit_shape() {
    let process = Process::new(91042, 1, 1);
    let port = process.ports.construct(0x10).unwrap();
    let sync_reply_args = [
        0x7f00_1000,
        0x4_0700_020e,
        0,
        0,
        0,
        u64::from(port) << 32,
        0x4000,
        0,
    ];
    // Too early (< 200ms) -> keep waiting.
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        false,
        false,
        false,
        Duration::from_millis(199),
    ));
    // Exact `_dispatch_mach_send_and_wait_for_reply` local-only shape >= 200ms -> unblock.
    assert!(should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        false,
        false,
        false,
        Duration::from_millis(200),
    ));
    // Port set / scene port / timed wait / vector / wrong rcv_size -> never unblock.
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        true,
        false,
        false,
        false,
        Duration::from_secs(5),
    ));
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        true,
        false,
        false,
        Duration::from_secs(5),
    ));
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        false,
        true,
        false,
        Duration::from_secs(5),
    ));
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        false,
        false,
        true,
        Duration::from_secs(5),
    ));
    let mut wrong_size = sync_reply_args;
    wrong_size[6] = 0x1000;
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &wrong_size,
        false,
        false,
        false,
        false,
        Duration::from_secs(5),
    ));
    // If the port has a local send-once right, a local sender can still reply -> do not unblock.
    assert_eq!(process.ports.insert_send_once(port), 0);
    assert!(!should_unblock_local_only_sync_reply_wait(
        &process,
        port,
        &sync_reply_args,
        false,
        false,
        false,
        false,
        Duration::from_secs(5),
    ));
}
