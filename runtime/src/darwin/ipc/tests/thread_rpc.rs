use super::*;

#[test]
fn host_priority_rpc_returns_a_real_kernel_reply_without_leaking_rights() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x303));
    let local = process.ports.construct(0x1000).unwrap();
    let frame = request(&mut memory, local, 8);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 4), 72);
    assert_eq!(word(&memory, 12), local);
    assert_eq!(word(&memory, 20), 300);
    assert_eq!(word(&memory, 32), 0);
    assert_eq!(word(&memory, 36), 8);
    assert_eq!((word(&memory, 52), word(&memory, 68)), (31, 79));
    assert!(process.ports.is_reply(local));
    assert_eq!(process.ports.modify_send_refs(local, -1), 17);
    assert_eq!(process.ports.modify_send_refs(0x303, -1), 0);
    assert!(!process.ports.has_send(0x303));
}

fn set_special_port_request(memory: &mut [u8; 128], local: u32, port: u32) -> TrapFrame {
    memory.fill(0);
    for (offset, value) in [
        (0, 0x8000_1513u32),
        (4, 52),
        (8, 0x103),
        (12, local),
        (20, 3410),
        (24, 1),
        (28, port),
        (36, 19 << 16),
        (44, 1),
        (48, 10),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (52 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            3410 << 32,
            ((local as u64) << 32) | 1,
            128,
            0,
        ],
        ..Default::default()
    }
}

fn bootstrap_request(memory: &mut [u8; 128], local: u32) -> TrapFrame {
    let mut frame = request(memory, local, 8);
    for (offset, value) in [(4, 36u32), (8, 0x103), (20, 3409), (32, 4)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    frame.arguments[2] = (36 << 32) | 0x1513;
    frame.arguments[3] = ((local as u64) << 32) | 0x103;
    frame.arguments[4] = 3409 << 32;
    frame
}

#[test]
fn mig_bootstrap_lookup_returns_the_core_animation_send_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    super::bootstrap_service(&process).unwrap();
    let local = process.ports.construct(0x1000).unwrap();
    assert!(process.ports.acquire_send(0x303));
    let name = b"com.apple.coreanimation.render-server\0";
    let size = 152usize;
    for (index, value) in [0x1513, size as u32, 0x303, local, 0, 207]
        .into_iter()
        .enumerate()
    {
        memory[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..24 + name.len()].copy_from_slice(name);
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            ((size as u64) << 32) | 0x1513,
            ((local as u64) << 32) | 0x303,
            207 << 32,
            (local as u64) << 32,
            4096,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 4), 52);
    assert_eq!(word(&memory, 12), local);
    assert_eq!(word(&memory, 20), 307);
    assert_eq!(word(&memory, 24), 1);
    assert_eq!(word(&memory, 48), 0);
    assert!(process.ports.has_receive(word(&memory, 28)));
}

#[test]
fn task_bootstrap_port_query_returns_a_process_owned_send_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    for _ in 0..2 {
        let frame = bootstrap_request(&mut memory, local);
        assert_eq!(message2(&process, &frame), Some(0));
        assert_eq!(word(&memory, 0), 0x8000_1200);
        assert_eq!(
            (word(&memory, 4), word(&memory, 12), word(&memory, 20)),
            (40, local, 3509)
        );
        let service = word(&memory, 28);
        assert_eq!(word(&memory, 24), 1);
        assert_ne!(service, 0);
        assert!(process.ports.has_receive(service));
        assert!(process.ports.has_send(service));
        assert_eq!((word(&memory, 32), word(&memory, 36)), (0, 17 << 16));
    }
    assert_eq!(process.ports.modify_send_refs(0x103, -1), 0);
    assert!(!process.ports.has_send(0x103));
    assert_eq!(process.ports.modify_send_refs(local, -1), 17);
}

#[test]
fn task_identity_token_returns_a_transferable_send_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    for (offset, value) in [(0, 0x1513u32), (4, 24), (8, 0x103), (12, local), (20, 3457)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (24 << 32) | 0x1513,
            (u64::from(local) << 32) | 0x103,
            3457 << 32,
            u64::from(local) << 32,
            48,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    let token = word(&memory, 28);
    assert_eq!(
        (
            word(&memory, 0),
            word(&memory, 4),
            word(&memory, 12),
            word(&memory, 20)
        ),
        (0x8000_1200, 40, local, 3557)
    );
    assert_eq!(
        (word(&memory, 24), word(&memory, 36), frame.result[0]),
        (1, 17 << 16, 0)
    );
    assert!(process.ports.has_send(token));
    let reply = process.ports.construct(0x1000).unwrap();
    for (offset, value) in [(0, 0x1513u32), (4, 36), (8, token), (12, reply), (20, 3458)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&crate::mig::NDR);
    memory[32..36].copy_from_slice(&0u32.to_le_bytes());
    let mut frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (36 << 32) | 0x1513,
            (u64::from(reply) << 32) | u64::from(token),
            3458 << 32,
            u64::from(reply) << 32,
            48,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 28)),
        (40, 3558, 0x103)
    );
    assert!(process.ports.has_send(0x103));
    memory[4..8].copy_from_slice(&25u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), Some(0x10000010));
    assert!(process.ports.has_send(token));
    memory[4..8].copy_from_slice(&36u32.to_le_bytes());
    memory[8..12].copy_from_slice(&0x777u32.to_le_bytes());
    frame.arguments[3] = (u64::from(reply) << 32) | 0x777;
    assert_eq!(message2(&process, &frame), None);
}

#[test]
fn identity_token_copyout_failure_rolls_back_transferable_rights() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write_failure);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    for (offset, value) in [(0, 0x1513u32), (4, 24), (8, 0x103), (12, local), (20, 3457)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (24 << 32) | 0x1513,
            (u64::from(local) << 32) | 0x103,
            3457 << 32,
            u64::from(local) << 32,
            48,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0x10004008));
    assert_eq!(process.ports.allocate_receive(), Some(0x507));
    process.ports.deallocate(0x507); // The rolled-back token released slot 0x200.

    process.copy_out = Some(write);
    assert_eq!(message2(&process, &frame), Some(0));
    let token = word(&memory, 28);
    let reply = process.ports.construct(0x1000).unwrap();
    for (offset, value) in [(0, 0x1513u32), (4, 36), (8, token), (12, reply), (20, 3458)] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&crate::mig::NDR);
    memory[32..36].copy_from_slice(&0u32.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (36 << 32) | 0x1513,
            (u64::from(reply) << 32) | u64::from(token),
            3458 << 32,
            u64::from(reply) << 32,
            48,
            0,
        ],
        ..Default::default()
    };
    process.copy_out = Some(write_failure);
    assert_eq!(message2(&process, &frame), Some(0x10004008));
    assert_eq!(process.ports.modify_send_refs(0x103, -1), 0);
    assert!(!process.ports.has_send(0x103));
}

#[test]
fn compact_debug_control_query_returns_the_installed_send_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let debug = process.ports.construct(0x10).unwrap();
    process
        .debug_control_port
        .store(debug, std::sync::atomic::Ordering::Release);
    for (offset, value) in [
        (0, 0x1513u32),
        (4, 36),
        (8, 0x103),
        (12, local),
        (20, 3409),
        (24, 1),
        (28, 10),
        (32, 0),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (36 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            3409 << 32,
            (local as u64) << 32,
            128,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 0), 0x8000_1200);
    assert_eq!((word(&memory, 4), word(&memory, 20)), (40, 3509));
    assert_eq!((word(&memory, 24), word(&memory, 28)), (1, debug));
    assert_eq!(word(&memory, 36), 17 << 16);
    assert!(process.ports.has_send(debug));
}

#[test]
fn task_set_special_port_accepts_a_copy_send_debug_control_right() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let debug = process.ports.construct(0x10).unwrap();
    let frame = set_special_port_request(&mut memory, local, debug);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 0), 0x1200);
    assert_eq!(
        (word(&memory, 4), word(&memory, 12), word(&memory, 20)),
        (36, local, 3510)
    );
    assert_eq!((word(&memory, 24), word(&memory, 28)), (0, 1));
    assert_eq!(
        process
            .debug_control_port
            .load(std::sync::atomic::Ordering::Acquire),
        debug
    );
    let mut bad = set_special_port_request(&mut memory, local, debug);
    bad.arguments[6] = 35;
    assert_eq!(message2(&process, &bad), Some(0x10004004));
    assert_eq!(process.ports.modify_send_refs(debug, -1), 0);
}

#[test]
fn thread_create_and_terminate_manage_only_registered_thread_objects() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut create = request(&mut memory, local, 8);
    memory[4..8].copy_from_slice(&24u32.to_le_bytes());
    memory[8..12].copy_from_slice(&0x103u32.to_le_bytes());
    memory[20..24].copy_from_slice(&3411u32.to_le_bytes());
    create.arguments[2] = (24 << 32) | 0x1513;
    create.arguments[3] = ((local as u64) << 32) | 0x103;
    create.arguments[4] = 3411 << 32;
    assert_eq!(message2(&process, &create), Some(0));
    assert_eq!(word(&memory, 24), 1);
    let thread = word(&memory, 28);
    assert_eq!(word(&memory, 36), 17 << 16);
    assert!(process.thread_objects.contains(thread));
    assert!(process.ports.acquire_send(thread)); // One extra ref survives termination.
    let mut terminate = request(&mut memory, local, 8);
    memory[0..4].copy_from_slice(&0x1511u32.to_le_bytes()); // MOVE_SEND remote
    memory[4..8].copy_from_slice(&24u32.to_le_bytes());
    memory[8..12].copy_from_slice(&thread.to_le_bytes());
    memory[20..24].copy_from_slice(&3600u32.to_le_bytes());
    terminate.arguments[2] = (24 << 32) | 0x1511;
    terminate.arguments[3] = ((local as u64) << 32) | u64::from(thread);
    terminate.arguments[4] = 3600 << 32;
    terminate.arguments[6] = 35;
    assert_eq!(message2(&process, &terminate), Some(0x10004004));
    assert!(process.thread_objects.is_live(thread));
    assert!(process.ports.has_send(thread));
    terminate.arguments[6] = 128;
    assert_eq!(message2(&process, &terminate), Some(0));
    assert_eq!(word(&memory, 32), 0);
    assert!(process.thread_objects.contains(thread));
    assert!(!process.thread_objects.is_live(thread));
    assert!(process.ports.has_send(thread));
    terminate = request(&mut memory, local, 8);
    memory[0..4].copy_from_slice(&0x1511u32.to_le_bytes());
    memory[4..8].copy_from_slice(&24u32.to_le_bytes());
    memory[8..12].copy_from_slice(&thread.to_le_bytes());
    memory[20..24].copy_from_slice(&3600u32.to_le_bytes());
    terminate.arguments[2] = (24 << 32) | 0x1511;
    terminate.arguments[3] = ((local as u64) << 32) | u64::from(thread);
    terminate.arguments[4] = 3600 << 32;
    assert_eq!(message2(&process, &terminate), Some(0));
    assert_eq!(word(&memory, 32), 37);
    assert_eq!(process.ports.deallocate(thread), 0);
}

#[test]
fn thread_policy_get_reports_unsupported_for_owned_threads_only() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let thread = unsafe { crate::darwin::threads::hm_process_attach_thread(&process, 1, 0) };
    assert_ne!(thread, 0);
    let local = process.ports.construct(0x1000).unwrap();
    let make = |memory: &mut [u8; 128]| {
        let mut frame = request(memory, local, 8);
        memory[4..8].copy_from_slice(&44u32.to_le_bytes());
        memory[8..12].copy_from_slice(&thread.to_le_bytes());
        memory[20..24].copy_from_slice(&3618u32.to_le_bytes());
        memory[24..32].copy_from_slice(&crate::mig::message::NDR);
        memory[32..36].copy_from_slice(&4u32.to_le_bytes());
        memory[36..40].copy_from_slice(&4u32.to_le_bytes());
        memory[40..44].copy_from_slice(&0u32.to_le_bytes());
        frame.arguments[2] = (44 << 32) | 0x1513;
        frame.arguments[3] = ((local as u64) << 32) | u64::from(thread);
        frame.arguments[4] = 3618 << 32;
        frame
    };
    let mut frame = make(&mut memory);
    frame.arguments[6] = 35;
    assert_eq!(message2(&process, &frame), Some(0x10004004));
    frame = make(&mut memory);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (36, 3718, 46)
    );
    frame = make(&mut memory);
    memory[28] = 0; // Reject an invalid NDR without fabricating policy data.
    assert_eq!(message2(&process, &frame), None);
    frame = make(&mut memory);
    memory[36..40].copy_from_slice(&1025u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), None);
    let other = Process::new(2, 0, 3);
    assert_eq!(message2(&other, &frame), None);
    unsafe { crate::darwin::threads::hm_process_detach_thread(&process) };
    frame = make(&mut memory);
    assert_eq!(message2(&process, &frame), None);
    // The ordinary root uses Process's existing mach_thread_self identity
    // without a dynamic TLS attachment. Exercise that production path too.
    let mut identity = TrapFrame {
        number: -27,
        ..Default::default()
    };
    assert!(process.dispatch(&mut identity));
    let root = identity.result[0] as u32;
    frame = make(&mut memory);
    memory[8..12].copy_from_slice(&root.to_le_bytes());
    frame.arguments[3] = ((local as u64) << 32) | u64::from(root);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 32), 46);
}

#[test]
fn legacy_thread_policy_rejects_changes_without_fabricating_priority() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let mut identity = TrapFrame {
        number: -27,
        ..Default::default()
    };
    assert!(process.dispatch(&mut identity));
    let thread = identity.result[0] as u32;
    let local = process.ports.construct(0x1000).unwrap();
    let make = |memory: &mut [u8; 128]| {
        let mut f = request(memory, local, 8);
        for (at, value) in [
            (4, 48u32),
            (8, thread),
            (20, 3616),
            (32, 1),
            (36, 1),
            (40, 53),
            (44, 1),
        ] {
            memory[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        memory[24..32].copy_from_slice(&crate::mig::message::NDR);
        f.arguments[2] = (48 << 32) | 0x1513;
        f.arguments[3] = ((local as u64) << 32) | u64::from(thread);
        f.arguments[4] = 3616 << 32;
        f
    };
    let f = make(&mut memory);
    assert_eq!(message2(&process, &f), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (36, 3716, 46)
    );
    let f = make(&mut memory);
    memory[36..40].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(message2(&process, &f), None);
    let f = make(&mut memory);
    memory[44..48].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(message2(&process, &f), None);
    let mut f = make(&mut memory);
    f.arguments[6] = 35;
    assert_eq!(message2(&process, &f), Some(0x10004004));
}

#[test]
fn thread_policy_set_reports_unsupported_for_real_wire_request() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    let thread = process.thread_objects.create(&process).unwrap();
    let local = process.ports.construct(0x1000).unwrap();
    let mut frame = request(&mut memory, local, 8);
    // Actual AnimationKit producer request, with its owned names replaced.
    let bytes=hex("131500002c000000170e00000344000000000000210e00000000000001000000010000000100000000000000");
    memory[..bytes.len()].copy_from_slice(&bytes);
    memory[8..12].copy_from_slice(&thread.to_le_bytes());
    memory[12..16].copy_from_slice(&local.to_le_bytes());
    frame.arguments[2] = (44 << 32) | 0x1513;
    frame.arguments[3] = ((local as u64) << 32) | u64::from(thread);
    frame.arguments[4] = 3617 << 32;
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (36, 3717, 46)
    );
    memory[..bytes.len()].copy_from_slice(&bytes);
    memory[8..12].copy_from_slice(&thread.to_le_bytes());
    memory[12..16].copy_from_slice(&local.to_le_bytes());
    memory[36..40].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), None);
}

#[test]
fn thread_create_copyout_failure_rolls_back_the_unpublished_object() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write_failure);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut create = request(&mut memory, local, 8);
    memory[4..8].copy_from_slice(&24u32.to_le_bytes());
    memory[8..12].copy_from_slice(&0x103u32.to_le_bytes());
    memory[20..24].copy_from_slice(&3411u32.to_le_bytes());
    create.arguments[2] = (24 << 32) | 0x1513;
    create.arguments[3] = ((local as u64) << 32) | 0x103;
    create.arguments[4] = 3411 << 32;
    assert_eq!(message2(&process, &create), Some(0x10004008));
    assert_eq!(process.thread_objects.count(), 0);
}

fn thread_running_request(
    memory: &mut [u8; 4096],
    local: u32,
    pc: u64,
    sp: u64,
    flags: u32,
) -> TrapFrame {
    memory.fill(0);
    for (index, value) in [0x1513, 312, 0x103, local, 0, 3412].into_iter().enumerate() {
        memory[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..32].copy_from_slice(&NDR);
    memory[32..36].copy_from_slice(&6u32.to_le_bytes());
    memory[36..40].copy_from_slice(&68u32.to_le_bytes());
    memory[288..296].copy_from_slice(&sp.to_le_bytes());
    memory[296..304].copy_from_slice(&pc.to_le_bytes());
    memory[308..312].copy_from_slice(&flags.to_le_bytes());
    TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (312 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            3412 << 32,
            (local as u64) << 32,
            512,
            0,
        ],
        ..Default::default()
    }
}

unsafe extern "C" fn accept_dynamic_state(
    _context: *const c_void,
    pc: u64,
    sp: u64,
    flags: u32,
) -> u32 {
    if pc == 0x1000 && sp == 0x8000 && flags == 1 {
        0
    } else {
        22
    }
}

#[test]
fn thread_create_running_queues_attaches_and_finishes_a_real_start_record() {
    assert_eq!(
        std::mem::size_of::<crate::darwin::DynamicThreadState>(),
        272
    );
    assert_eq!(
        std::mem::size_of::<crate::darwin::DynamicThreadStart>(),
        288
    );
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    process.validate_dynamic_thread = Some(accept_dynamic_state);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let frame = thread_running_request(&mut memory, local, 0x1000, 0x8000, 1);
    assert_eq!(message2(&process, &frame), Some(0));
    let thread = word(&memory, 28);
    assert!(process.thread_objects.contains(thread));
    let mut start = crate::darwin::DynamicThreadStart::default();
    assert!(unsafe {
        crate::darwin::threads::hm_process_pop_dynamic_thread(&process, 0, &mut start)
    });
    assert_eq!(start.port, thread);
    assert_eq!(start.state.pc, 0x1000);
    assert_eq!(start.state.sp, 0x8000);
    assert!(!unsafe {
        crate::darwin::threads::hm_process_pop_dynamic_thread(&process, 0, &mut start)
    });
    assert_eq!(process.thread_objects.terminate(&process, thread), 46);
    assert_eq!(
        unsafe {
            crate::darwin::threads::hm_process_attach_dynamic_thread(&process, 0, 0x5000)
        },
        thread
    );
    unsafe { crate::darwin::threads::hm_process_finish_dynamic_thread(&process, 0) };
    assert!(!process.thread_objects.is_live(thread));
    assert!(process.ports.has_send(thread)); // caller right; self ref was dropped
    assert_eq!(process.ports.deallocate(thread), 0);
}

#[test]
fn thread_create_running_requires_validation_and_rolls_back_copyout_failure() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 4096];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_send_memory);
    process.copy_out = Some(write_send_memory);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let frame = thread_running_request(&mut memory, local, 0x1000, 0x8000, 1);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 32), 46);
    assert_eq!(process.thread_objects.count(), 0);
    process.validate_dynamic_thread = Some(accept_dynamic_state);
    process.copy_out = Some(write_failure);
    let frame = thread_running_request(&mut memory, local, 0x1000, 0x8000, 1);
    assert_eq!(message2(&process, &frame), Some(0x10004008));
    assert_eq!(process.thread_objects.count(), 0);
}

#[test]
fn task_bootstrap_query_rejects_malformed_or_unimplemented_special_ports() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut frame = bootstrap_request(&mut memory, local);
    frame.arguments[6] = 39;
    let before = memory;
    assert_eq!(message2(&process, &frame), Some(0x10004004));
    assert_eq!(memory, before);
    frame = bootstrap_request(&mut memory, local);
    memory[28] = 2; // Only the native little-endian NDR is accepted.
    assert_eq!(message2(&process, &frame), None);
    frame = bootstrap_request(&mut memory, local);
    memory[0..4].copy_from_slice(&0x8000_1513u32.to_le_bytes());
    frame.arguments[2] |= 0x8000_0000;
    assert_eq!(message2(&process, &frame), None);
    frame = bootstrap_request(&mut memory, local);
    memory[32..36].copy_from_slice(&99u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), None);
    // TASK_KERNEL_PORT (1) returns a send right to the self-task port (0x103).
    frame = bootstrap_request(&mut memory, local);
    memory[32..36].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 28), 0x103);
}
