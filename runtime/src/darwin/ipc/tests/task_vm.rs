use super::*;

#[test]
fn restartable_range_rpc_registers_regions_and_replies_with_kernel_errors() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (52 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            8000 << 32,
            (local as u64) << 32,
            44,
            0,
        ],
        ..Default::default()
    };
    fn encode(memory: &mut [u8; 128], local: u32, count: u32) {
        memory.fill(0);
        for (i, value) in [0x1513, 52, 0x103, local, 0, 8000, 0, 1, count]
            .into_iter()
            .enumerate()
        {
            memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        memory[36..44].copy_from_slice(&0x1000u64.to_le_bytes());
        memory[44..52].copy_from_slice(&((8u64 << 16) | 8).to_le_bytes());
    }
    encode(&mut memory, local, 2);
    assert_eq!(message2(&process, &frame), None); // Count doesn't fit message.
    assert_eq!(process.restartable.resume_pc(0x1004), 0x1004);
    encode(&mut memory, local, 1);
    frame.arguments[6] = 32;
    assert_eq!(message2(&process, &frame), Some(0x10004004));
    assert_eq!(process.restartable.resume_pc(0x1004), 0x1004);
    frame.arguments[6] = 44;
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (36, 8100, 0)
    );
    assert_eq!(process.restartable.resume_pc(0x1004), 0x1008);
    encode(&mut memory, local, 1);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 32), 46);
    encode(&mut memory, local, 1);
    memory[4..8].copy_from_slice(&24u32.to_le_bytes());
    memory[20..24].copy_from_slice(&8001u32.to_le_bytes());
    frame.arguments[2] = (24 << 32) | 0x1513;
    frame.arguments[4] = 8001 << 32;
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 20), word(&memory, 32)), (8101, 0));
}
unsafe extern "C" fn test_clock(_: *const c_void, _: u32, value: *mut u64) -> u32 {
    *value = 3_000_000_017;
    0
}

#[test]
fn host_clock_service_and_clock_time_round_trip_as_mach_messages() {
    let mut process = Process::new(1, 0, 2);
    process.clock = Some(test_clock);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x303));
    let reply_port = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (i, value) in [0x1513, 36, 0x303, reply_port, 0, 206, 0, 1, 0]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (36 << 32) | 0x1513,
            ((reply_port as u64) << 32) | 0x303,
            206 << 32,
            (reply_port as u64) << 32,
            64,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 4), word(&memory, 20)), (40, 306));
    assert_eq!(word(&memory, 0), 0x8000_1200);
    assert_eq!(word(&memory, 24), 1);
    assert_eq!(word(&memory, 36), 17 << 16);
    let service = word(&memory, 28);
    assert!(process.ports.has_send(service));

    let clock_reply = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (i, value) in [0x1513, 24, service, clock_reply, 0, 1000]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (24 << 32) | 0x1513,
            ((clock_reply as u64) << 32) | service as u64,
            1000 << 32,
            (clock_reply as u64) << 32,
            64,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 4), word(&memory, 20)), (44, 1100));
    assert_eq!(word(&memory, 32), 0);
    assert_eq!((word(&memory, 36), word(&memory, 40)), (3, 17));
}

#[test]
fn task_semaphore_create_returns_a_complex_port_reply() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    assert_eq!(process.ports.deallocate(0x103), 0);
    assert!(!process.ports.has_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    for (i, value) in [0x1513, 40, 0x103, local, 0, 3418, 0, 1, 0, 0]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (40 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            3418 << 32,
            (local as u64) << 32,
            64,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 4), word(&memory, 20)), (40, 3518));
    assert_eq!(word(&memory, 0), 0x8000_1200);
    assert_eq!(word(&memory, 24), 1);
    assert_eq!(word(&memory, 36), 17 << 16);
    let first = word(&memory, 28);
    assert!(process.ports.has_send(first));
    for (i, value) in [0x1513, 40, 0x103, local, 0, 3418, 0, 1, 0, 1]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    assert_eq!(message2(&process, &frame), Some(0));
    let second = word(&memory, 28);
    assert_ne!(first, second);
    let mut wait = TrapFrame {
        number: -36,
        arguments: [u64::from(second), 0, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut wait));
    assert_eq!(wait.result[0], 0); // Initial count from the actual MIG request.
    wait.arguments[0] = u64::from(first);
    assert!(!process.dispatch(&mut wait)); // First semaphore was not signaled.
}

unsafe extern "C" fn vm_map(
    _: *const c_void,
    address: *mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    protection: u32,
) -> u32 {
    if size != 0x41c000 || mask != 0 || flags != 0x0100_0001 || protection != 0 {
        return 4;
    }
    *address = 0x7000_0000;
    0
}

#[test]
fn kernelrpc_mach_vm_map_returns_the_allocated_address() {
    let mut process = Process::new(1, 0, 2);
    process.vm_map = Some(vm_map);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    memory.fill(0);
    for (i, value) in [0x8000_1513, 100, 0x103, local, 0, 4811]
        .into_iter()
        .enumerate()
    {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    memory[24..28].copy_from_slice(&1u32.to_le_bytes());
    memory[28..32].copy_from_slice(&0u32.to_le_bytes());
    memory[32..36].copy_from_slice(&(19u32 << 16).to_le_bytes());
    memory[40..48].copy_from_slice(&NDR);
    memory[56..64].copy_from_slice(&0x41c000u64.to_le_bytes());
    memory[72..76].copy_from_slice(&0x0100_0001u32.to_le_bytes());
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (100 << 32) | 0x8000_1513,
            ((local as u64) << 32) | 0x103,
            4811 << 32,
            ((local as u64) << 32) | 1,
            64,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 4), 44);
    assert_eq!(word(&memory, 20), 4911);
    assert_eq!(word(&memory, 32), 0);
    assert_eq!(quad(&memory, 36), 0x7000_0000);
}

unsafe extern "C" fn vm_reallocate(
    _: *const c_void,
    source: u64,
    source_size: u64,
    destination: *mut u64,
    destination_size: u64,
    mask: u64,
    options: u32,
    flags: u32,
) -> u32 {
    if source != 0x5f15c00000
        || source_size != 0x208000
        || *destination != source
        || destination_size != 0x20c000
        || mask != 0x3fffff
        || options != 0
        || flags != 0x03000001
    {
        return 4;
    }
    *destination = 0x71000000;
    0
}

#[test]
fn mach_vm_reallocate_decodes_the_4829_fields_and_returns_the_new_address() {
    let mut process = Process::new(1, 0, 2);
    process.vm_reallocate = Some(vm_reallocate);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut request = [0u8; 80];
    for (i, value) in [0x1513, 80, 0x103, local, 0, 4829].into_iter().enumerate() {
        request[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    request[24..32].copy_from_slice(&NDR);
    request[32..40].copy_from_slice(&0x5f15c00000u64.to_le_bytes());
    request[40..48].copy_from_slice(&0x208000u64.to_le_bytes());
    request[48..56].copy_from_slice(&0x5f15c00000u64.to_le_bytes());
    request[56..64].copy_from_slice(&0x20c000u64.to_le_bytes());
    request[64..72].copy_from_slice(&0x3fffffu64.to_le_bytes());
    request[76..80].copy_from_slice(&0x03000001u32.to_le_bytes());
    let mut frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (80 << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            4829 << 32,
            ((local as u64) << 32) | 1,
            64,
            0,
        ],
        ..Default::default()
    };
    memory[..80].copy_from_slice(&request);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(&memory[24..32], &NDR);
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (44, 4929, 0)
    );
    assert_eq!(quad(&memory, 36), 0x71000000);

    memory[..80].copy_from_slice(&request);
    memory[72..76].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 4), word(&memory, 32)), (36, 4));

    memory[..80].copy_from_slice(&request);
    memory[..4].copy_from_slice(&0x80001513u32.to_le_bytes());
    frame.arguments[2] = (80 << 32) | 0x80001513;
    assert_eq!(message2(&process, &frame), None);
}

unsafe extern "C" fn signed_aot_remap(
    _: *const c_void,
    address: *mut u64,
    size: u64,
    mask: u64,
    flags: u32,
    source: u64,
    copy: u32,
    current: *mut u32,
    maximum: *mut u32,
    inheritance: u32,
) -> u32 {
    if *address != 0x70004000
        || size != 0xc000
        || mask != 0
        || flags != 0x4000
        || source != 0x78000000
        || copy != 1
        || inheritance != 0
    {
        return 4;
    }
    *current = 5;
    *maximum = 5;
    0
}

#[test]
fn mach_vm_remap_validates_task_descriptor_and_returns_address_and_protections() {
    fn put(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    let mut process = Process::new(1, 0, 2);
    process.vm_remap = Some(signed_aot_remap);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let mut request = [0u8; 92];
    for (i, value) in [0x80001513, 92, 0x103, local, 0, 4813]
        .into_iter()
        .enumerate()
    {
        put(&mut request, i * 4, value);
    }
    put(&mut request, 24, 1);
    put(&mut request, 28, 0x103);
    put(&mut request, 36, 19 << 16);
    request[40..48].copy_from_slice(&NDR);
    request[48..56].copy_from_slice(&0x70004000u64.to_le_bytes());
    request[56..64].copy_from_slice(&0xc000u64.to_le_bytes());
    put(&mut request, 72, 0x4000);
    request[76..84].copy_from_slice(&0x78000000u64.to_le_bytes());
    put(&mut request, 84, 1);
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x200000003,
            (92 << 32) | 0x80001513,
            ((local as u64) << 32) | 0x103,
            4813 << 32,
            ((local as u64) << 32) | 1,
            60,
            0,
        ],
        ..Default::default()
    };
    memory[..92].copy_from_slice(&request);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(
        (word(&memory, 4), word(&memory, 20), word(&memory, 32)),
        (52, 4913, 0)
    );
    assert_eq!(
        (quad(&memory, 36), word(&memory, 44), word(&memory, 48)),
        (0x70004000, 5, 5)
    );
    memory[..92].copy_from_slice(&request);
    put(&mut memory, 28, 0x303);
    assert_eq!(message2(&process, &frame), None);
    memory[..92].copy_from_slice(&request);
    put(&mut memory, 84, 0);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!((word(&memory, 4), word(&memory, 32)), (36, 4));
}

#[test]
fn optional_deferred_reclamation_failure_is_delivered() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    assert!(process.ports.acquire_send(0x103));
    let local = process.ports.construct(0x1000).unwrap();
    let request_size = 40u64;
    for (i, value) in [0x1513, 40, 0x103, local, 0, 90].into_iter().enumerate() {
        memory[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            (request_size << 32) | 0x1513,
            ((local as u64) << 32) | 0x103,
            90 << 32,
            (local as u64) << 32,
            64,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(message2(&process, &frame), Some(46));
}

#[test]
fn malformed_requests_short_buffers_and_unsupported_queries_do_not_succeed() {
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 128];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.ports.acquire_send(0x303);
    let local = process.ports.construct(0x1000).unwrap();
    let mut frame = request(&mut memory, local, 8);
    frame.arguments[6] = 32;
    assert_eq!(message2(&process, &frame), Some(0x10004004));
    frame.arguments[6] = 128;
    frame.arguments[0] = 120;
    assert_eq!(message2(&process, &frame), Some(0x10000002));
    frame.arguments[0] = 0;
    memory[20..24].copy_from_slice(&201u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), Some(0x10000010));
    frame = request(&mut memory, local, 7);
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 4), 36);
    assert_eq!(word(&memory, 32), 5);
    frame = request(&mut memory, local, 8);
    memory[32..36].copy_from_slice(&99u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), None);
    // HOST_BASIC_INFO (flavor 1, 12 natural_t words = 48 bytes payload -> 88-byte MIG reply)
    frame = request(&mut memory, local, 12);
    memory[32..36].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 4), 88);
    assert_eq!(word(&memory, 32), 0);
    assert_eq!(word(&memory, 36), 12);
}

#[test]
fn task_exception_ports_get_set_and_swap_return_valid_mig_replies() {
    unsafe extern "C" fn read_1k(
        context: *const c_void,
        address: u64,
        out: *mut u8,
        size: usize,
    ) -> u32 {
        let memory = &*(context as *const [u8; 1024]);
        let Some(end) = (address as usize).checked_add(size) else {
            return 14;
        };
        let Some(bytes) = memory.get(address as usize..end) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, size);
        0
    }
    unsafe extern "C" fn write_1k(
        context: *const c_void,
        address: u64,
        data: *const u8,
        size: usize,
    ) -> u32 {
        let memory = &mut *(context as *mut [u8; 1024]);
        let Some(end) = (address as usize).checked_add(size) else {
            return 14;
        };
        let Some(bytes) = memory.get_mut(address as usize..end) else {
            return 14;
        };
        std::ptr::copy_nonoverlapping(data, bytes.as_mut_ptr(), size);
        0
    }
    let mut process = Process::new(1, 0, 2);
    let mut memory = [0u8; 1024];
    process.host_context = memory.as_mut_ptr().cast();
    process.copy_in = Some(read_1k);
    process.copy_out = Some(write_1k);
    process.ports.acquire_send(0x103);
    let local = process.ports.construct(0x1000).unwrap();

    // 1. task_get_exception_ports (id=3414, 36B simple request, 424B complex empty reply)
    memory.fill(0);
    for (offset, value) in [
        (0usize, 0x1513u32),
        (4, 36),
        (8, 0x103),
        (12, local),
        (20, 3414),
        (28, 1), // NDR
        (32, 0x3fe), // EXC_MASK_ALL
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let get_frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            0x1513 | (36u64 << 32),
            0x103 | (u64::from(local) << 32),
            3414u64 << 32,
            u64::from(local) << 32,
            816,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert_eq!(message2(&process, &get_frame), Some(0));
    assert_ne!(word(&memory, 0) & 0x8000_0000, 0); // MACH_MSGH_BITS_COMPLEX
    assert_eq!(word(&memory, 4), 424);
    assert_eq!(word(&memory, 20), 3514);
    assert_eq!(word(&memory, 24), 32); // msgh_descriptor_count
    assert_eq!(word(&memory, 416), 1); // NDR
    assert_eq!(word(&memory, 420), 0); // masksCnt == 0

    // 2. task_set_exception_ports (id=3413, 60B complex request, 36B KERN_SUCCESS reply)
    memory.fill(0);
    for (offset, value) in [
        (0usize, 0x8000_1513u32),
        (4, 60),
        (8, 0x103),
        (12, local),
        (20, 3413),
        (24, 1), // msgh_descriptor_count
        (44, 1), // NDR at offset 40
        (48, 0x3fe),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let set_frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            0x8000_1513 | (60u64 << 32),
            0x103 | (u64::from(local) << 32),
            3413u64 << 32,
            u64::from(local) << 32,
            64,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert_eq!(message2(&process, &set_frame), Some(0));
    assert_eq!(word(&memory, 4), 36);
    assert_eq!(word(&memory, 20), 3513);
    assert_eq!(word(&memory, 32), 0); // KERN_SUCCESS

    // 3. task_swap_exception_ports (id=3415, 60B complex request, 424B complex empty reply)
    memory.fill(0);
    for (offset, value) in [
        (0usize, 0x8000_1513u32),
        (4, 60),
        (8, 0x103),
        (12, local),
        (20, 3415),
        (24, 1),
        (44, 1),
        (48, 0x3fe),
    ] {
        memory[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
    let swap_frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x2_0000_0003,
            0x8000_1513 | (60u64 << 32),
            0x103 | (u64::from(local) << 32),
            3415u64 << 32,
            u64::from(local) << 32,
            816,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert_eq!(message2(&process, &swap_frame), Some(0));
    assert_ne!(word(&memory, 0) & 0x8000_0000, 0);
    assert_eq!(word(&memory, 4), 424);
    assert_eq!(word(&memory, 20), 3515);
    assert_eq!(word(&memory, 24), 32);
    assert_eq!(word(&memory, 420), 0);
}
