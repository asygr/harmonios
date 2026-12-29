use super::*;

#[test]
fn extracted_send_once_is_owned_consumed_and_delivered_like_native_mach() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let receive = process.ports.construct(0).unwrap();
    let local = process.ports.construct(0x1000).unwrap();
    let alias = extract_once(&process, &mut memory, receive, local);
    assert_ne!(alias, receive);
    assert_eq!(process.ports.port_type(alias), Ok(1 << 18));
    assert!(!process.ports.has_send(receive) && !process.ports.has_send(alias));
    assert!(!process.ports.acquire_send(alias));
    let other = Process::new(2, 0, 3);
    assert_eq!(other.ports.send_once_target(alias), None);
    memory.fill(0);
    for (at, value) in [(0, 18u32), (4, 24), (8, alias), (20, 123)] {
        memory[64 + at..68 + at].copy_from_slice(&value.to_le_bytes());
    }
    let send = TrapFrame {
        number: -47,
        arguments: [
            64,
            0x4_0000_0001,
            (24 << 32) | 18,
            u64::from(alias),
            123 << 32,
            0,
            0,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &send), Some(0));
    assert_eq!(process.ports.port_type(alias), Err(15));
    assert_eq!(message2(&process, &send), Some(0x10000003));
    let recv = TrapFrame {
        number: -47,
        arguments: [64, 0x102, 0, 0, 0, u64::from(receive) << 32, 128, 0],
        ..Default::default()
    };
    assert_eq!(message2(&process, &recv), Some(0));
    assert_eq!(
        (
            word(&memory[64..], 0),
            word(&memory[64..], 8),
            word(&memory[64..], 12),
            word(&memory[64..], 20)
        ),
        (18 << 8, 0, receive, 123)
    );
    let alias = process.ports.make_send_once(receive).unwrap();
    assert_eq!(crate::darwin::xpc::drop_send_once(&process, alias), Some(0));
    assert_eq!(message2(&process, &recv), Some(0));
    assert_eq!(
        (
            word(&memory[64..], 4),
            word(&memory[64..], 12),
            word(&memory[64..], 20)
        ),
        (24, receive, 71)
    );
    let alias = process.ports.make_send_once(receive).unwrap();
    assert_eq!(process.ports.destroy(receive), 0);
    assert_eq!(process.ports.port_type(alias), Ok(1 << 20));
    assert_eq!(crate::darwin::xpc::drop_send_once(&process, alias), Some(0));
    assert_eq!(process.ports.port_type(alias), Err(15));
}

#[test]
fn send_once_failed_copyin_and_full_queue_do_not_consume_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let receive = process.ports.construct(0).unwrap();
    for index in 0..=crate::darwin::xpc::LOCAL_MESSAGE_CAPACITY {
        let alias = process.ports.make_send_once(receive).unwrap();
        memory.fill(0);
        for (at, value) in [(0, 18u32), (4, 24), (8, alias), (20, 123)] {
            memory[64 + at..68 + at].copy_from_slice(&value.to_le_bytes());
        }
        let send = TrapFrame {
            number: -47,
            arguments: [
                64,
                0x4_0000_0001,
                (24 << 32) | 18,
                u64::from(alias),
                123 << 32,
                0,
                0,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(
            crate::darwin::xpc::send_local(&process, &send, 120, 24),
            0x10000002
        );
        assert_eq!(process.ports.send_once_target(alias), Some(receive));
        if index < crate::darwin::xpc::LOCAL_MESSAGE_CAPACITY {
            assert_eq!(message2(&process, &send), Some(0));
        } else {
            assert_eq!(message2(&process, &send), Some(0x10000004));
            assert_eq!(process.ports.send_once_target(alias), Some(receive));
            let recv = TrapFrame {
                number: -47,
                arguments: [96, 0x102, 0, 0, 0, u64::from(receive) << 32, 32, 0],
                ..Default::default()
            };
            assert_eq!(message2(&process, &recv), Some(0));
            assert_eq!(message2(&process, &send), Some(0));
            assert_eq!(process.ports.port_type(alias), Err(15));
        }
    }
}

#[test]
fn extract_send_once_copyout_failure_rolls_back_name() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write_failure);
    process.ports.acquire_send(0x103);
    let receive = process.ports.construct(0).unwrap();
    let local = process.ports.construct(0x1000).unwrap();
    let mut frame = request(&mut memory, local, 0);
    memory[8..12].copy_from_slice(&0x103u32.to_le_bytes());
    memory[20..24].copy_from_slice(&3215u32.to_le_bytes());
    memory[32..36].copy_from_slice(&receive.to_le_bytes());
    memory[36..40].copy_from_slice(&21u32.to_le_bytes());
    frame.arguments[3] = (u64::from(local) << 32) | 0x103;
    frame.arguments[4] = 3215 << 32;
    assert_eq!(message2(&process, &frame), Some(0x10004008));
    let mut available = 0;
    while process.ports.allocate_receive().is_some() {
        available += 1;
    }
    assert_eq!(available, crate::mach::CAPACITY - 5); // CAPACITY minus three reserved and two owned.
}

#[test]
fn set_port_limits_rpc_updates_state_and_reports_kernel_errors() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let port = process.ports.construct(0x10).unwrap();
    for (name, flavor, count, limit, expected) in [
        (port, 1, 1, 16, 0),
        (port, 1, 1, 1024, 0),
        (port, 1, 1, 1025, 18),
        (port, 2, 1, 5, 4),
        (port, 1, 0, 5, 5),
        (0xbeef, 1, 1, 5, 15),
        (0x103, 1, 1, 5, 17),
    ] {
        memory.fill(0);
        for (offset, value) in [
            (0, 0x1513u32),
            (4, 48),
            (8, 0x103),
            (12, local),
            (20, 3218),
            (32, name),
            (36, flavor),
            (40, count),
            (44, limit),
        ] {
            memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        }
        let send_size = 44 + count * 4;
        memory[4..8].copy_from_slice(&send_size.to_le_bytes());
        memory[24..32].copy_from_slice(&NDR);
        let frame = TrapFrame {
            number: -47,
            arguments: [
                0,
                0x2_0000_0003,
                u64::from(send_size) << 32 | 0x1513,
                (u64::from(local) << 32) | 0x103,
                3218 << 32,
                u64::from(local) << 32,
                128,
                0,
            ],
            ..Default::default()
        };
        let old_limit = process.ports.queue_limit(port).unwrap();
        assert_eq!(message2(&process, &frame), Some(0));
        assert_eq!(word(&memory, 20), 3318);
        assert_eq!(word(&memory, 32), expected);
        assert_eq!(word(&memory, 4), 36);
        assert_eq!(word(&memory, 12), local);
        assert_eq!(
            process.ports.queue_limit(port).unwrap(),
            if expected == 0 { limit } else { old_limit }
        );
    }
}

#[test]
fn host_privileged_rpc_returns_the_existing_host_port() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x303));
    let local = process.ports.construct(0x1000).unwrap();
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 40),
        (8, 0x303),
        (12, local),
        (20, 412),
        (28, 1),
        (32, u32::MAX),
        (36, 1),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (40 << 32) | 0x1513,
            ((local as u64) << 32) | 0x303,
            412 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 0), word(&memory, 4)), (0x8000_1200, 40));
    assert_eq!((word(&memory, 24), word(&memory, 28)), (1, 0x303));
    assert_eq!(word(&memory, 36), 19 << 16);
}

fn write_main_queue_message(memory: &mut [u8; 4096], address: usize, port: u32, id: u32) {
    for (index, value) in [0x13, 24, port, 0, 0, id].into_iter().enumerate() {
        memory[address + index * 4..address + index * 4 + 4]
            .copy_from_slice(&value.to_le_bytes());
    }
}

fn main_queue_send(address: u64, port: u32, id: u32) -> TrapFrame {
    TrapFrame {
        number: -47,
        arguments: [
            address,
            0x4_0000_0011,
            24 << 32 | 0x13,
            u64::from(port),
            u64::from(id) << 32,
            0,
            0,
            0,
        ],
        ..Default::default()
    }
}

fn main_queue_vector_receive(
    memory: &mut [u8; 4096],
    output: u64,
    port: u32,
    options: u64,
) -> TrapFrame {
    memory[..48].fill(0);
    memory[..8].copy_from_slice(&output.to_le_bytes());
    memory[20..24].copy_from_slice(&512u32.to_le_bytes());
    TrapFrame {
        number: -47,
        arguments: [0, options, 2 << 32, 0, 0, u64::from(port) << 32, 2, 0],
        ..Default::default()
    }
}

#[test]
fn legacy_main_queue_wakeup_uses_the_same_local_fifo() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    write_main_queue_message(&mut memory, 256, port, 0);
    let mut expected = memory[256..280].to_vec();
    expected[12..16].copy_from_slice(&port.to_le_bytes());
    let send = TrapFrame {
        number: -31,
        arguments: [256, 0x11, 24, 0, 0, u64::from(port), 0, 0],
        ..Default::default()
    };
    assert_eq!(message(&process, &send), Some(0));
    let receive = TrapFrame {
        number: -31,
        arguments: [1024, 0x102, 0, 128, u64::from(port), 0, 0, 0],
        ..Default::default()
    };
    assert_eq!(message(&process, &receive), Some(0));
    assert_eq!(&memory[1024..1048], expected.as_slice());
    assert_eq!(message(&process, &receive), Some(0x1000_4003));
}

#[test]
fn main_queue_send_only_message_is_received_before_a_timeout() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    process
        .workqueue
        .present
        .store(true, std::sync::atomic::Ordering::Release);
    process
        .workqueue
        .enabled
        .store(true, std::sync::atomic::Ordering::Release);
    write_main_queue_message(&mut memory, 256, port, 78);
    let mut expected = memory[256..280].to_vec();
    expected[12..16].copy_from_slice(&port.to_le_bytes());
    unsafe {
        assert!(!crate::darwin::kevent::hm_process_next_manager_event(
            &process
        ))
    };
    assert_eq!(message2(&process, &main_queue_send(256, port, 78)), Some(0));
    unsafe {
        assert!(crate::darwin::kevent::hm_process_next_manager_event(
            &process
        ))
    };
    let mut receive = TrapFrame {
        number: -47,
        arguments: [1024, 0x4_0000_0102, 0, 0, 0, u64::from(port) << 32, 24, 0],
        ..Default::default()
    };
    assert_eq!(message2(&process, &receive), Some(0x1000_4004));
    receive.arguments[6] = 128;
    assert_eq!(message2(&process, &receive), Some(0));
    unsafe {
        assert!(!crate::darwin::kevent::hm_process_next_manager_event(
            &process
        ))
    };
    assert_eq!(&memory[1024..1048], expected.as_slice());
    assert_eq!(word(&memory[1024..], 4 + 24), 8);
    assert_eq!(message2(&process, &receive), Some(0x1000_4003));
    // Corrupt the message header's remote port; the destination now comes
    // from the header, so this must be rejected as an invalid destination.
    memory[256 + 8..256 + 12].copy_from_slice(&0x2204u32.to_le_bytes());
    let invalid = main_queue_send(256, port, 78);
    assert_eq!(message2(&process, &invalid), Some(0x1000_0003));
}

#[test]
fn main_queue_vector_send_and_receive_preserve_the_actual_message() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    write_main_queue_message(&mut memory, 512, port, 79);
    let mut expected = memory[512..536].to_vec();
    expected[12..16].copy_from_slice(&port.to_le_bytes());
    memory[..48].fill(0);
    memory[..8].copy_from_slice(&512u64.to_le_bytes());
    memory[16..20].copy_from_slice(&24u32.to_le_bytes());
    let send = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x5_0000_0001,
            (2 << 32) | 0x13,
            u64::from(port),
            79 << 32,
            0,
            0,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &send), Some(0));
    let receive = main_queue_vector_receive(&mut memory, 2048, port, 0x5_0700_0806);
    assert_eq!(message2(&process, &receive), Some(0));
    assert_eq!(&memory[2048..2072], expected.as_slice());
    assert_eq!(word(&memory[2048..], 4 + 24), 68);
    let timed = main_queue_vector_receive(&mut memory, 2048, port, 0x5_0700_0906);
    assert_eq!(message2(&process, &timed), Some(0x1000_4003));
    let no_name = TrapFrame {
        arguments: [0, 0x5_0700_0906, 2 << 32, 0, 0, 0, 2, 0],
        ..timed
    };
    assert_eq!(message2(&process, &no_name), Some(0x1000_4002));
}

#[test]
fn runloop_vector_wakeup_preserves_auxiliary_and_failed_receive() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    write_main_queue_message(&mut memory, 512, port, 0);
    memory[..8].copy_from_slice(&512u64.to_le_bytes());
    memory[16..20].copy_from_slice(&24u32.to_le_bytes());
    memory[24..32].copy_from_slice(&1024u64.to_le_bytes());
    memory[40..44].copy_from_slice(&40u32.to_le_bytes());
    memory[1024..1064].fill(0x6a);
    memory[1024..1028].copy_from_slice(&40u32.to_le_bytes());
    memory[1028..1032].fill(0);
    let auxiliary = memory[1024..1064].to_vec();
    let send = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x5_0000_0011,
            (2 << 32) | 0x13,
            u64::from(port),
            0,
            0,
            2,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &send), Some(0));
    let mut peer = Process::new(2, 0, 3);
    let mut peer_memory = [0u8; 4096];
    peer.host_context = peer_memory.as_mut_ptr().cast();
    peer.copy_in = Some(read_send_memory);
    peer.copy_out = Some(write_send_memory);
    let peer_port = peer.ports.construct(0x10).unwrap();
    assert_eq!(peer_port, port); // names may coincide across guests
    let peer_receive = TrapFrame {
        arguments: [2048, 0x102, 0, 0, 0, u64::from(peer_port) << 32, 128, 0],
        ..Default::default()
    };
    assert_eq!(message2(&peer, &peer_receive), Some(0x10004003));
    let receive = main_queue_vector_receive(&mut memory, 2048, port, 0x5_0700_0906);
    memory[24..32].copy_from_slice(&4090u64.to_le_bytes());
    memory[44..48].copy_from_slice(&128u32.to_le_bytes());
    assert_eq!(message2(&process, &receive), Some(0x10004008));
    memory[24..32].copy_from_slice(&3072u64.to_le_bytes());
    assert_eq!(message2(&process, &receive), Some(0));
    assert_eq!(&memory[3072..3112], auxiliary.as_slice());
    assert_eq!(word(&memory[2048..], 20), 0);
    assert_eq!(message2(&process, &receive), Some(0x10004003));
    // A scalar receiver has no auxiliary buffer: XNU discards the opaque
    // activity vector while still delivering the ordinary message.
    memory[..8].copy_from_slice(&512u64.to_le_bytes());
    memory[16..20].copy_from_slice(&24u32.to_le_bytes());
    memory[24..32].copy_from_slice(&1024u64.to_le_bytes());
    memory[40..44].copy_from_slice(&40u32.to_le_bytes());
    assert_eq!(message2(&process, &send), Some(0));
    let scalar = TrapFrame {
        arguments: [2048, 0x102, 0, 0, 0, u64::from(port) << 32, 128, 0],
        ..Default::default()
    };
    assert_eq!(message2(&process, &scalar), Some(0));
    assert_eq!(message2(&process, &scalar), Some(0x10004003));
}

#[test]
fn main_queue_vector_receive_honors_the_overwrite_address() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    write_main_queue_message(&mut memory, 512, port, 80);
    let mut expected = memory[512..536].to_vec();
    expected[12..16].copy_from_slice(&port.to_le_bytes());
    assert_eq!(message2(&process, &main_queue_send(512, port, 80)), Some(0));
    let receive = main_queue_vector_receive(&mut memory, 2048, port, 0x5_0700_0806);
    memory[8..16].copy_from_slice(&3072u64.to_le_bytes());
    assert_eq!(message2(&process, &receive), Some(0));
    assert_eq!(&memory[3072..3096], expected.as_slice());
    assert_ne!(&memory[2048..2072], expected.as_slice());
}

#[test]
fn local_message_queue_is_bounded_and_preserves_fifo_order() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let port = process.ports.construct(0x10).unwrap();
    let cap = crate::darwin::xpc::LOCAL_MESSAGE_CAPACITY as u32;
    for id in 0..cap {
        write_main_queue_message(&mut memory, 256, port, id);
        assert_eq!(message2(&process, &main_queue_send(256, port, id)), Some(0));
    }
    assert_eq!(
        message2(&process, &main_queue_send(256, port, cap)),
        Some(0x1000_0004)
    );
    for id in 0..cap {
        let receive = TrapFrame {
            number: -47,
            arguments: [1024, 0x4_0000_0102, 0, 0, 0, u64::from(port) << 32, 128, 0],
            ..Default::default()
        };
        assert_eq!(message2(&process, &receive), Some(0));
        assert_eq!(word(&memory[1024..], 20), id);
    }
}

#[test]
fn local_vector_receive_wakes_a_blocked_thread_with_balanced_gate_hooks() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LEFT: AtomicUsize = AtomicUsize::new(0);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn leave() {
        LEFT.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn enter() {
        ENTERED.fetch_add(1, Ordering::SeqCst);
    }
    let mut memory = Box::new([0u8; 4096]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let port = process.ports.construct(0x10).unwrap();
    let process_address = (&*process as *const Process) as usize;
    for id in 100..132 {
        write_main_queue_message(&mut memory, 512, port, id);
        let send = main_queue_send(512, port, id);
        let receive = main_queue_vector_receive(&mut memory, 2048, port, 0x5_0700_0806);
        let prior = LEFT.load(Ordering::SeqCst);
        let receiver = std::thread::spawn(move || unsafe {
            message2(&*(process_address as *const Process), &receive)
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while LEFT.load(Ordering::SeqCst) <= prior {
            assert!(
                std::time::Instant::now() < deadline,
                "local receiver never released the execution gate"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!receiver.is_finished());
        assert_eq!(message2(&process, &send), Some(0));
        assert_eq!(receiver.join().unwrap(), Some(0));
        assert_eq!(word(&memory[2048..], 20), id);
        assert_eq!(LEFT.load(Ordering::SeqCst), ENTERED.load(Ordering::SeqCst));
    }
}

#[test]
fn port_set_scalar_receive_consumes_only_member_messages() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let member = process.ports.construct(0x10).unwrap();
    let nonmember = process.ports.construct(0x10).unwrap();
    let port_set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(member, port_set), 0);
    let receive_set = TrapFrame {
        number: -47,
        arguments: [
            1024,
            0x4_0000_0102,
            0,
            0,
            0,
            u64::from(port_set) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &receive_set), Some(0x1000_4003));
    let invalid = TrapFrame {
        arguments: [
            1024,
            0x4_0000_0102,
            0,
            0,
            0,
            u64::from(port_set ^ 1) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &invalid), Some(0x1000_4002));

    write_main_queue_message(&mut memory, 256, member, 201);
    let mut expected = memory[256..280].to_vec();
    expected[12..16].copy_from_slice(&member.to_le_bytes());
    assert_eq!(
        message2(&process, &main_queue_send(256, member, 201)),
        Some(0)
    );
    assert_eq!(message2(&process, &receive_set), Some(0));
    assert_eq!(&memory[1024..1048], expected.as_slice());
    assert_eq!(word(&memory[1024..], 8), member);

    write_main_queue_message(&mut memory, 256, nonmember, 202);
    assert_eq!(
        message2(&process, &main_queue_send(256, nonmember, 202)),
        Some(0)
    );
    assert_eq!(message2(&process, &receive_set), Some(0x1000_4003));
    let receive_nonmember = TrapFrame {
        arguments: [
            1024,
            0x4_0000_0102,
            0,
            0,
            0,
            u64::from(nonmember) << 32,
            128,
            0,
        ],
        ..receive_set
    };
    assert_eq!(message2(&process, &receive_nonmember), Some(0));
    assert_eq!(word(&memory[1024..], 8), nonmember);
    assert_eq!(word(&memory[1024..], 20), 202);
}

#[test]
fn port_set_vector_receive_preserves_the_member_remote_port() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let member = process.ports.construct(0x10).unwrap();
    let port_set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(member, port_set), 0);
    write_main_queue_message(&mut memory, 512, member, 203);
    let mut expected = memory[512..536].to_vec();
    expected[12..16].copy_from_slice(&member.to_le_bytes());
    assert_eq!(
        message2(&process, &main_queue_send(512, member, 203)),
        Some(0)
    );
    let receive = main_queue_vector_receive(&mut memory, 2048, port_set, 0x5_0700_0806);
    assert_eq!(message2(&process, &receive), Some(0));
    assert_eq!(&memory[2048..2072], expected.as_slice());
    assert_eq!(word(&memory[2048..], 8), member);
    let timed = main_queue_vector_receive(&mut memory, 2048, port_set, 0x5_0700_0906);
    assert_eq!(message2(&process, &timed), Some(0x1000_4003));
}

#[test]
fn port_set_blocking_receive_wakes_on_member_send_with_balanced_gate_hooks() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static LEFT: AtomicUsize = AtomicUsize::new(0);
    static ENTERED: AtomicUsize = AtomicUsize::new(0);
    unsafe extern "C" fn leave() {
        LEFT.fetch_add(1, Ordering::SeqCst);
    }
    unsafe extern "C" fn enter() {
        ENTERED.fetch_add(1, Ordering::SeqCst);
    }
    let mut memory = Box::new([0u8; 4096]);
    let mut process = Box::new(Process::new(42, 1, 99));
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    process.wait_leave = Some(leave);
    process.wait_enter = Some(enter);
    let member = process.ports.construct(0x10).unwrap();
    let port_set = process.ports.allocate_port_set().unwrap();
    assert_eq!(process.ports.insert_member(member, port_set), 0);
    write_main_queue_message(&mut memory, 512, member, 204);
    let send = main_queue_send(512, member, 204);
    let receive = main_queue_vector_receive(&mut memory, 2048, port_set, 0x5_0700_0806);
    let process_address = (&*process as *const Process) as usize;
    let receiver = std::thread::spawn(move || unsafe {
        message2(&*(process_address as *const Process), &receive)
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    while LEFT.load(Ordering::SeqCst) == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "port-set receiver never released the execution gate"
        );
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert!(!receiver.is_finished());
    assert_eq!(message2(&process, &send), Some(0));
    assert_eq!(receiver.join().unwrap(), Some(0));
    assert_eq!(word(&memory[2048..], 8), member);
    assert_eq!(word(&memory[2048..], 20), 204);
    assert_eq!(LEFT.load(Ordering::SeqCst), ENTERED.load(Ordering::SeqCst));
}

#[test]
fn notification_center_send_receive_message_queue_uses_local_xpc_reply() {
    let mut process = Process::new(77, 1, 2);
    let mut memory = Box::new([0u8; 4096]);
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    let bootstrap = bootstrap_service(&process).unwrap();
    let reply = process.ports.construct(0x1000).unwrap();

    let request = hex(concat!(
        "13151300d8000000030b0000030d0000030e0000cf000040",
        "435058400500000000f00000b000000006000000",
        "68616e646c650000004000000000000000000000",
        "696e7374616e63650000000000a0000000000000000000000000000000000000",
        "666c616773000000004000000800000000000000",
        "6e616d65000000000090000025000000636f6d2e6170706c652e73797374656d2e",
        "6e6f74696669636174696f6e5f63656e74657200000000",
        "7479706500000000004000000700000000000000",
        "746172676574706964000000003000000000000000000000"
    ));
    assert_eq!(request.len(), 216);
    let mut request = request;
    request[8..12].copy_from_slice(&bootstrap.to_le_bytes());
    request[12..16].copy_from_slice(&reply.to_le_bytes());
    request[16..20].fill(0);
    let message_address = 64usize;
    memory[message_address..message_address + request.len()].copy_from_slice(&request);

    let frame = TrapFrame {
        number: -47,
        arguments: [
            message_address as u64,
            0x4_0311_4207,
            (request.len() as u64) << 32 | 0x13_1513,
            u64::from(reply) << 32 | u64::from(bootstrap),
            0x4000_00cf << 32,
            u64::from(reply) << 32,
            216,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(
        crate::darwin::xpc::bootstrap_lookup_name(&request[24..]),
        Some(b"com.apple.system.notification_center\0".as_slice())
    );
    let mut copied = [0u8; 216];
    assert_eq!(
        unsafe {
            process.copy_in.unwrap()(
                process.host_context,
                message_address as u64,
                copied.as_mut_ptr(),
                copied.len(),
            )
        },
        0
    );
    assert_eq!(copied.as_slice(), request.as_slice());
    assert_eq!(word(&copied, 8), bootstrap);
    assert_eq!(word(&copied, 12), reply);
    // A missing service must leave launchd's shared pipe usable for the
    // next lookup. Keep the wire envelope identical to the captured call.
    let service_at = request.windows(6).position(|v| v == b"system").unwrap();
    memory[message_address + service_at..message_address + service_at + 6]
        .copy_from_slice(b"absent");
    assert_eq!(message2(&process, &frame), Some(0));
    let failed = &memory[message_address..];
    assert_eq!(word(failed, 0), 0x1200);
    assert_eq!(word(failed, 20), 0x2000_0000);
    assert_eq!(&failed[44..50], b"error\0");
    assert_eq!(word(failed, 52), 0x3000); // signed int64 ESRCH
    assert_eq!(quad(failed, 56), 3);
    let failed_size = word(failed, 4) as usize;
    assert_eq!(word(failed, failed_size + 40), 1); // bootstrap audit pid
    memory[message_address..message_address + request.len()].copy_from_slice(&request);
    assert_eq!(message2(&process, &frame), Some(0));
    let result = &memory[message_address..];
    let size = word(result, 4) as usize;
    assert_eq!(word(result, 12), reply);
    assert_eq!(word(result, 20), 0x2000_0000);
    assert_eq!(word(result, 24), 1); // complex Mach body, one descriptor
    assert!(process.ports.has_send(word(result, 28)));
    assert_eq!(word(result, 36), 17 << 16);
    assert_eq!(word(result, 40), 0x4058_5043);
    assert_eq!(word(result, size + 4), 52); // requested audit trailer
    assert_eq!(word(result, size + 24), 0); // bootstrap effective uid
    assert_eq!(word(result, size + 40), 1); // bootstrap sender, not client pid 77
    let receive = TrapFrame {
        number: -47,
        arguments: [
            message_address as u64,
            0x4_0700_420e,
            0,
            0,
            0,
            u64::from(reply) << 32,
            512,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(
        message2(&process, &receive),
        Some(0x10004003),
        "combined call must not leave a stale reply"
    );
}

