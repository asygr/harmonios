use super::*;

#[test]
fn validates_read_batches_and_rejects_truncation_and_other_operations() {
    let good = batch(1);
    assert_eq!(preferences_read(&good), Some(1));
    let mut single = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    single.extend(dict(&[
        ("CFPreferencesOperation", number(1)),
        ("CFPreferencesDomain", text("app.test")),
    ]));
    assert_eq!(preferences_read(&single), Some(1));
    for end in 0..single.len() {
        assert_eq!(preferences_read(&single[..end]), None);
    }
    for end in 0..good.len() {
        assert_eq!(preferences_read(&good[..end]), None);
    }
    assert_eq!(preferences_read(&batch(2)), None);
    for at in 0..good.len() {
        let mut malformed = good.clone();
        malformed[at] ^= 0xff;
        let _ = preferences_read(&malformed);
    }
    let mut trailing = good.clone();
    trailing.push(0);
    assert_eq!(preferences_read(&trailing), None);
    let mut nested = 0x1000u32.to_le_bytes().to_vec();
    for _ in 0..12 {
        nested = container(0xe000, 1, nested);
    }
    assert!(value(&nested, &mut 0, 0, &mut 256).is_none());
    let duplicate = dict(&[("op", number(1)), ("op", number(2))]);
    let root = value(&duplicate, &mut 0, 0, &mut 256).unwrap();
    assert!(dictionary_get(root, b"op").is_none());
}

#[test]
#[ignore = "requires a local, uncommitted device capture"]
fn private_device_preferences_capture_is_a_valid_read_batch() {
    let bytes = std::fs::read(std::env::var("HARMONIOS_XPC_CAPTURE").unwrap()).unwrap();
    let expected = std::env::var("HARMONIOS_XPC_READS")
        .unwrap_or("7".into())
        .parse()
        .unwrap();
    assert_eq!(preferences_read(&bytes[24..]), Some(expected));
}

#[test]
fn maximum_mach_service_reply_survives_a_short_receive() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let port = process.ports.construct(0x10).unwrap();
    let length = MACH_SERVICE_REPLY_CAPACITY;
    assert_eq!(
        process.xpc.with(|buffers| {
            buffers.push_mach_reply(port, ReplySender::LocalProcess, None, |reply| {
                put(reply, 4, length as u32);
                put(reply, 12, port);
                put(reply, 20, 0x9d8c);
                reply[length - 4..].copy_from_slice(b"tail");
                length
            })
        }),
        Some(true)
    );

    let mut receive = TrapFrame {
        arguments: [
            4096, 2 | RCV_LARGE | (7 << 24), 0, 0, 0, u64::from(port) << 32, 512, 0,
        ],
        ..Default::default()
    };
    assert_eq!(receive_once(&process, &receive), Some(RCV_TOO_LARGE));
    assert_eq!(word(&memory[4096..], 4), Some(length as u32));
    receive.arguments[6] = (length + MAX_TRAILER_SIZE) as u64;
    assert_eq!(receive_once(&process, &receive), Some(0));
    let message = &memory[4096..];
    assert_eq!(word(message, 20), Some(0x9d8c));
    assert_eq!(&message[length - 4..length], b"tail");
    assert_eq!(word(message, length + 4), Some(MAX_TRAILER_SIZE as u32));
    assert_eq!(receive_once(&process, &receive), None);
}

#[test]
fn core_animation_transport_accepts_async_and_rejects_unknown_sync() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.host_context = memory.as_mut_ptr().cast();
    let service = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server")
        .unwrap();
    let remote = service.bootstrap_port(&process).unwrap();
    let asynchronous = vector(&mut memory, remote, 0, 0x1234, 0x1513, &[]);
    assert_eq!(
        crate::darwin::ipc::message2(&process, &asynchronous),
        Some(0)
    );
    process.xpc.with(|buffers| {
        assert_eq!(buffers.reply_count, 0);
        assert_eq!(buffers.local_message_count, 0);
    });

    let reply_port = process.ports.construct(0x10).unwrap();
    let synchronous = vector(&mut memory, remote, reply_port, 0x1234, 0x1513, &[]);
    assert_eq!(crate::darwin::ipc::message2(&process, &synchronous), Some(0));
    process.xpc.with(|buffers| {
        assert_eq!(buffers.reply_count, 1);
        let reply = &buffers.replies[0];
        assert_eq!(reply.port, reply_port);
        assert_eq!(word(&reply.bytes, 20), Some(0x1234 + 100));
        assert_eq!(word(&reply.bytes, 32), Some((-303i32) as u32));
    });
}

#[test]
fn render_server_delivers_host_display_info() {
    static MAP_CALLS: AtomicU64 = AtomicU64::new(0);
    unsafe extern "C" fn map_mode(
        _context: *const c_void, address: *mut u64, size: u64, mask: u64,
        flags: u32, protection: u32,
    ) -> u32 {
        assert_eq!((size, mask, flags, protection), (0x4000, 0x3fff, 1, 3));
        *address = match MAP_CALLS.fetch_add(1, Ordering::SeqCst) {
            0 => 6000,
            1 => 7000,
            _ => return 1,
        };
        0
    }
    unsafe extern "C" fn unmap_mode(
        _context: *const c_void, _address: u64, _size: u64,
    ) -> u32 {
        0
    }
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.vm_map = Some(map_mode);
    process.vm_deallocate = Some(unmap_mode);
    process.host_context = memory.as_mut_ptr().cast();
    process.display_width = 1272;
    process.display_height = 2860;
    process.display_scale = 3.5;
    process.display_refresh_hz = 120;
    MAP_CALLS.store(0, Ordering::SeqCst);
    let server = process.bootstrap_namespace
        .get_service_by_name("com.apple.CARenderServer").unwrap()
        .bootstrap_port(&process).unwrap();
    let reply_port = process.ports.construct(0x1000).unwrap();

    let mut request = [0; 12];
    put(&mut request, 8, 1);
    let send = vector(&mut memory, server, reply_port, 0x9d28, 0x1513, &request);
    assert_eq!(crate::darwin::ipc::message2(&process, &send), Some(0));
    let service = process.bootstrap_namespace
        .get_service_by_name("com.apple.coreanimation.render-server").unwrap();
    assert_eq!(service.mach_diagnostics(0x9d28), [1, 1, 1]);
    let receive = TrapFrame {
        number: -47,
        arguments: [4096, 2, 0, 0, 0, u64::from(reply_port) << 32, 1104, 0],
        ..Default::default()
    };
    assert_eq!(crate::darwin::ipc::message2(&process, &receive), Some(0));
    let reply = &memory[4096..];
    assert_eq!(word(reply, 0), Some(0x8000_1200));
    assert_eq!(word(reply, 4), Some(532));
    assert_eq!(word(reply, 20), Some(0x9d8c));
    assert_eq!(process.core_animation_reply_deliveries.load(Ordering::Acquire), 1);
    assert_eq!(word(reply, 24), Some(6));
    assert_eq!([reply[39], reply[55], reply[71], reply[87], reply[115]], [1; 5]);
    assert_eq!(reply[102], 17);
    assert_eq!(word(reply, 28), Some(6000));
    assert_eq!(word(reply, 40), Some(8));
    assert_eq!(word(reply, 76), Some(7000));
    assert_eq!(word(reply, 88), Some(24));
    assert_eq!(word(reply, 312), word(reply, 88));
    assert_eq!(word(reply, 316), Some(1));
    assert_eq!(reply[102..104], [17, 0]);
    assert_eq!([word(reply, 140), word(reply, 152), word(reply, 164)], [Some(1); 3]);
    let mode = u64::from_le_bytes(reply[192..200].try_into().unwrap());
    assert_eq!(&memory[6000..6008], &mode.to_le_bytes());
    assert_eq!(word(&memory, 7016), Some(120 << 16));
    let line_time = f32::from_le_bytes(memory[7012..7016].try_into().unwrap());
    assert!((line_time - 1.0 / (2860.0 * 120.0)).abs() < 1e-9);
    assert_eq!(word(reply, 172), Some(8));
    assert_eq!(word(reply, 184), Some(1));
    assert_eq!(mode & 0x3fff, 1272);
    assert_eq!((mode >> 14) & 0x3fff, 2860);
    assert_eq!((mode >> 29) & 0xffff, 120 * 256);
    assert_eq!(word(reply, 228), Some(1272));
    assert_eq!(word(reply, 232), Some(2860));
    assert_eq!(word(reply, 276), Some(3.5f32.to_bits()));
    assert_eq!(f64::from_le_bytes(reply[352..360].try_into().unwrap()), 1.0 / 120.0);
    assert_eq!(word(reply, 536), Some(8));
}

#[test]
fn render_server_receives_a_scalar_request_with_zero_header_size() {
    #[repr(C)]
    struct Host {
        memory: [u8; 8192],
        maps: u32,
        unmaps: u32,
    }
    unsafe extern "C" fn map(
        context: *const c_void, address: *mut u64, size: u64, mask: u64,
        flags: u32, protection: u32,
    ) -> u32 {
        assert_eq!((size, mask, flags, protection), (0x4000, 0x3fff, 1, 3));
        (*(context as *mut Host)).maps += 1;
        *address = 0x4000;
        0
    }
    unsafe extern "C" fn deallocate(context: *const c_void, address: u64, size: u64) -> u32 {
        assert_eq!((address, size), (0x4000, 0x4000));
        (*(context as *mut Host)).unmaps += 1;
        0
    }
    unsafe extern "C" fn write_mapped(
        context: *const c_void, address: u64, data: *const u8, size: usize,
    ) -> u32 {
        write(context, if address == 0x4000 { 4096 } else { address }, data, size)
    }
    let mut process = Process::new(42, 1, 99);
    let mut host = Host { memory: [0; 8192], maps: 0, unmaps: 0 };
    process.copy_in = Some(read);
    process.copy_out = Some(write_mapped);
    process.vm_map = Some(map);
    process.vm_deallocate = Some(deallocate);
    process.host_context = (&mut host as *mut Host).cast();
    process.display_width = 1272;
    process.display_height = 2860;
    let render_server = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.CARenderServer")
        .unwrap()
        .bootstrap_port(&process)
        .unwrap();
    let reply_port = process.ports.construct(0x1000).unwrap();
    let voucher = process.ports.construct(0x10).unwrap();
    let id = 0x9d27; // QuartzCore CASGetDisplays
    let bits = 0x131513;
    for (i, word) in [bits, 0, render_server, reply_port, voucher, id].into_iter().enumerate() {
        put(&mut host.memory, i * 4, word);
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x4_0000_0003,
            (36 << 32) | u64::from(bits),
            (u64::from(reply_port) << 32) | u64::from(render_server),
            (u64::from(id) << 32) | u64::from(voucher),
            u64::from(reply_port) << 32,
            64,
            0,
        ],
        ..Default::default()
    };
    // A different nonzero header size still fails before the service.
    put(&mut host.memory, 4, 40);
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(INVALID_DATA));
    put(&mut host.memory, 4, 0);
    let mut too_small = frame;
    too_small.arguments[6] = 63;
    assert_eq!(crate::darwin::ipc::message2(&process, &too_small), Some(RCV_TOO_LARGE));
    assert_eq!(host.maps, 0);

    let mut receive = too_small;
    receive.arguments[1] = 2;
    receive.arguments[2] = 0;
    receive.arguments[6] = 64;
    receive.arguments[0] = 8190;
    assert_eq!(receive_once(&process, &receive), Some(RCV_INVALID_DATA));
    assert_eq!((host.maps, host.unmaps), (1, 1));
    receive.arguments[0] = 0;
    assert_eq!(receive_once(&process, &receive), Some(0));
    assert_eq!((host.maps, host.unmaps), (2, 1));
    assert_eq!(receive_once(&process, &receive), None);
    let memory = &host.memory;
    assert_eq!(word(memory, 0), Some(0x8000_1200));
    assert_eq!(word(memory, 4), Some(56));
    assert_eq!(word(memory, 12), Some(reply_port));
    assert_eq!(word(memory, 20), Some(id + 100));
    assert_eq!(word(memory, 24), Some(1));
    assert_eq!(u64::from_le_bytes(memory[28..36].try_into().unwrap()), 0x4000);
    assert_eq!(&memory[36..40], &[1, 1, 0, 1]);
    assert_eq!(word(memory, 40), word(memory, 52));
    assert_eq!(word(memory, 60), Some(8));
    let length = word(memory, 40).unwrap() as usize;
    let payload = std::str::from_utf8(&memory[4096..4096 + length]).unwrap();
    assert!(payload.contains("<key>kCADisplayName</key><string>Internal</string>"));
    assert!(payload.contains("<key>kCADisplayId</key><integer>1</integer>"));
}

#[test]
fn notification_center_mig_checkin_preserves_the_service_port() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let service = process.bootstrap_namespace
        .get_service_by_name("com.apple.system.notification_center")
        .unwrap();
    let remote = service.bootstrap_port(&process).unwrap();
    let reply = process.ports.construct(0x1000).unwrap();
    let voucher = process.ports.construct(0x10).unwrap();
    let bits = 0x131513;
    for (id, request_length, expected_status) in [
        (1023, 24, 0), (1028, 24, 0), (1023, 28, -304i32), (1012, 24, -303),
    ] {
        for (index, word) in [bits, 0, remote, reply, voucher, id].into_iter().enumerate() {
            put(&mut memory, index * 4, word);
        }
        let frame = TrapFrame {
            number: -47,
            arguments: [
                0,
                0x4_0031_4003,
                (request_length << 32) | u64::from(bits),
                (u64::from(reply) << 32) | u64::from(remote),
                (u64::from(id) << 32) | u64::from(voucher),
                u64::from(reply) << 32,
                56,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
        assert_eq!(word(&memory, 0), Some(0x1200));
        assert_eq!(word(&memory, 12), Some(reply));
        assert_eq!(word(&memory, 20), Some(id + 100));
        assert_eq!(word(&memory, 32), Some(expected_status as u32));
        if expected_status == 0 {
            assert_eq!(word(&memory, 4), Some(48));
            assert_eq!(word(&memory, 36), Some(3));
            assert_eq!(word(&memory, 40), Some(0));
            assert_eq!(word(&memory, 44), Some(0));
        } else {
            assert_eq!(word(&memory, 4), Some(36));
        }
        assert!(process.ports.has_send(remote));
    }
}

#[test]
fn bootstrap_user_sessions_reply_keeps_the_pipe_alive() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let bootstrap = crate::darwin::ipc::bootstrap_service(&process).unwrap();
    let reply = process.ports.construct(0x1000).unwrap();
    let voucher = process.ports.construct(0x10).unwrap();
    let bits = 0x13_1513;
    let id = 0x4000_0388;
    for (index, value) in [
        bits, 44, bootstrap, reply, voucher, id, 0x4058_5043, 5, 0xf000, 4, 0,
    ].into_iter().enumerate() {
        put(&mut memory, index * 4, value);
    }
    let mut frame = TrapFrame {
        number: -47,
        arguments: [
            0,
            0x4_0311_4207,
            (44 << 32) | u64::from(bits),
            (u64::from(reply) << 32) | u64::from(bootstrap),
            (u64::from(id) << 32) | u64::from(voucher),
            u64::from(reply) << 32,
            44,
            0,
        ],
        ..Default::default()
    };
    // Malformed dictionaries must not be treated as the observed query.
    put(&mut memory, 40, 1);
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(INVALID_DATA));
    put(&mut memory, 40, 0);
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(RCV_TOO_LARGE));
    let required_size = word(&memory, 4).unwrap();
    assert_eq!(required_size, 60);
    assert_eq!(word(&memory, 20), Some(id));
    frame.arguments[1] = 0x4_0311_0202;
    frame.arguments[2] = (u64::from(required_size) << 32) | u64::from(bits);
    frame.arguments[6] = u64::from(required_size) + 52;
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
    assert_eq!(word(&memory, 12), Some(reply));
    assert_eq!(word(&memory, 20), Some(0x2000_0000));
    let length = word(&memory, 4).unwrap() as usize;
    let dictionary = XpcDecoder::parse_root(&memory[24..length]).unwrap();
    let enabled = dictionary_get(dictionary, b"enabled").unwrap();
    assert_eq!((enabled.kind, enabled.body), (0x2000, &[0; 4][..]));
    assert_eq!(word(&memory, length + 40), Some(1)); // launchd audit PID
}

#[test]
fn xpc_bootstrap_pipe_returns_native_reply_id() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let reply_port = process.ports.construct(0x1000).unwrap();
    let service = process
        .bootstrap_namespace
        .get_service_by_name("com.apple.CARenderServer")
        .unwrap();
    let service_port = service.bootstrap_port(&process).unwrap();
    let bootstrap = crate::darwin::ipc::bootstrap_service(&process).unwrap();
    for (name, id, expected_id, lookup_succeeds) in [
        ("com.apple.CARenderServer", 0x4000_00cf, 0x2000_0000, true),
        ("missing.service", 0x4000_00cf, 0x2000_0000, false),
        ("com.apple.CARenderServer", 207, 0x3000_0000, true),
    ] {
        let mut payload = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
        payload.extend(dict(&[("name", text(name)), ("flags", number(0))]));
        let bits = 0x1513;
        let request_size = 24 + payload.len();
        for (index, value) in [bits, 0, bootstrap, reply_port, 0, id].into_iter().enumerate() {
            put(&mut memory, index * 4, value);
        }
        memory[24..request_size].copy_from_slice(&payload);
        let frame = TrapFrame {
            number: -47,
            arguments: [
                0,
                0x4_0300_4207,
                ((request_size as u64) << 32) | u64::from(bits),
                (u64::from(reply_port) << 32) | u64::from(bootstrap),
                u64::from(id) << 32,
                u64::from(reply_port) << 32,
                256,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
        assert_eq!(word(&memory, 12), Some(reply_port));
        assert_eq!(word(&memory, 20), Some(expected_id));
        let length = word(&memory, 4).unwrap() as usize;
        assert_eq!(word(&memory, length + 4), Some(52));
        if lookup_succeeds {
            assert_eq!(word(&memory, 24), Some(1));
            assert_eq!(word(&memory, 28), Some(service_port));
            assert_eq!(word(&memory, 36), Some(17 << 16));
        } else {
            let reply = value(&memory[..length], &mut 32, 0, &mut 256).unwrap();
            assert_eq!(integer(dictionary_get(reply, b"error").unwrap()), Some(3));
        }
    }
}

#[test]
fn local_transport_preserves_pending_errors_until_successful_copyout() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();
    let listener = process.ports.construct(0x10).unwrap();
    let peer = process.ports.construct(0x10).unwrap();
    let client = process.ports.construct(0x10).unwrap();
    let reply = process.ports.construct(0x10).unwrap();
    let mut checkin = [0u8; 28];
    for (index, value) in [2, peer, 0, 16 << 16, client, 0, 20 << 16]
        .into_iter()
        .enumerate()
    {
        put(&mut checkin, index * 4, value);
    }
    let frame = vector(&mut memory, listener, 0, 0x7730_3074, 0x8000_0013, &checkin);
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
    // The accepted registration queues the pipe endpoint (44B, id
    // "w00t") to the client's receive port (descriptor 2 target); drain
    // and verify it so the rest of the sequence sees an empty queue.
    let drain_frame = TrapFrame {
        number: -47,
        arguments: [
            4096,
            0x4_0700_420e,
            0,
            0,
            0,
            u64::from(client) << 32,
            1024,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(crate::darwin::ipc::message2(&process, &drain_frame), Some(0));
    assert_eq!(word(&memory[4096..], 20), Some(0x7730_3074));
    let frame = vector(&mut memory, peer, reply, 0x4000_0000, 0x1513, &batch(1));
    memory[24..32].copy_from_slice(&6000u64.to_le_bytes());
    put(&mut memory, 40, 40);
    put(&mut memory, 6000, 40);
    put(&mut memory, 6004, 1); // reserved auxiliary header must be zero
    assert_eq!(
        crate::darwin::ipc::message2(&process, &frame),
        Some(INVALID_DATA)
    );
    put(&mut memory, 6004, 0);
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(0));
    let mut receive = TrapFrame {
        number: -47,
        arguments: [4096, 0x4_0700_420e, 0, 0, 0, u64::from(reply) << 32, 4, 0],
        ..Default::default()
    };
    assert_eq!(
        crate::darwin::ipc::message2(&process, &receive),
        Some(RCV_TOO_LARGE)
    );
    receive.arguments[6] = 1024;
    receive.arguments[0] = 8192;
    assert_eq!(
        crate::darwin::ipc::message2(&process, &receive),
        Some(RCV_INVALID_DATA)
    );
    receive.arguments[0] = 4096;
    receive.arguments[5] = u64::from(client) << 32;
    assert_eq!(
        crate::darwin::ipc::message2(&process, &receive),
        Some(0x10004003)
    );
    receive.arguments[5] = u64::from(reply) << 32;
    assert_eq!(crate::darwin::ipc::message2(&process, &receive), Some(0));
    let output = &memory[4096..];
    let size = word(output, 4).unwrap() as usize;
    assert_eq!(word(output, 12), Some(reply));
    assert_eq!(word(output, 20), Some(0x3000_0000));
    assert_eq!(word(output, size + 4), Some(68));
    assert_eq!(word(output, size + 40), Some(42)); // peer is this local process
    let mut at = 32;
    let dictionary = value(output, &mut at, 0, &mut 256).unwrap();
    assert_eq!(
        integer(dictionary_get(dictionary, b"CFPreferencesErrorType").unwrap()),
        Some(0)
    );
    assert!(dictionary_get(dictionary, b"CFPreferencesMessages").is_none());
    assert_eq!(crate::darwin::ipc::message2(&process, &receive), Some(0));
    assert_eq!(
        crate::darwin::ipc::message2(&process, &receive),
        Some(0x10004003)
    );
    process
        .xpc
        .with(|_| assert!(process.xpc.with(|_| ()).is_none()));
}

#[test]
fn notification_center_bootstrap_lookup_returns_an_inline_send_right() {
    let mut lookup = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    lookup.extend(dict(&[
        ("name", text("com.apple.system.notification_center")),
        ("flags", number(0x8000)),
    ]));
    assert_eq!(
        bootstrap_lookup_name(&lookup),
        Some(b"com.apple.system.notification_center\0".as_slice())
    );

    let mut reply = [0u8; 512];
    let length = bootstrap_service_reply(&mut reply, 0x1234, 0xb03, 77, 99);
    assert_eq!(word(&reply, 0), Some(0x8000_1200));
    assert_eq!(word(&reply, 4), Some(length as u32));
    assert_eq!(word(&reply, 8), Some(0));
    assert_eq!(word(&reply, 12), Some(0x1234));
    assert_eq!(word(&reply, 20), Some(0x3000_0000));
    let mut cursor = 48;
    let root = value(&reply, &mut cursor, 0, &mut 256).unwrap();
    let port = dictionary_get(root, b"port").unwrap();
    assert_eq!(port.kind, 0xd000);
    assert!(port.body.is_empty());
    assert_eq!(length, 116); // Native XPC v5 notification-center reply size.
    assert_eq!(integer(dictionary_get(root, b"req_pid").unwrap()), Some(77));
    assert_eq!(
        integer(dictionary_get(root, b"rec_execcnt").unwrap()),
        Some(99)
    );
    assert_eq!(cursor, length);
    assert_eq!(word(&reply, 24), Some(1));
    assert_eq!(word(&reply, 28), Some(0xb03));
    assert_eq!(word(&reply, 36), Some(17 << 16));
}

#[test]
fn captured_notification_center_lookup_accepts_uuid_values() {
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
    assert_eq!(
        bootstrap_lookup_name(&request[24..]),
        Some(b"com.apple.system.notification_center\0".as_slice())
    );
}

#[test]
fn rbs_handshake_and_assertion_messages_are_identified_and_replied_with_domain_error() {
    let handshake_dict = dict(&[
        ("rbs_selector", text("handshakeWithRequest:")),
        ("rbs_argument_0", number(42)),
    ]);
    let mut hs_msg = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    hs_msg.extend(handshake_dict);
    let parsed = rbs_message(&hs_msg);
    assert_eq!(parsed.map(|(k, _)| k), Some(RbsRequestKind::Handshake));

    let assertion_dict = dict(&[
        ("rbs_selector", text("acquireAssertion:error:")),
        ("rbs_argument_0", number(100)),
    ]);
    let mut as_msg = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    as_msg.extend(assertion_dict);
    let parsed_as = rbs_message(&as_msg);
    assert_eq!(parsed_as.map(|(k, _)| k), Some(RbsRequestKind::Assertion));

    let mut reply_buf = [0u8; 512];
    let reply_len = rbs_unavailable_reply(&mut reply_buf, 0x1234);
    assert!(reply_len > 44);
    assert_eq!(word(&reply_buf, 0), Some(0x1200));
    assert_eq!(word(&reply_buf, 12), Some(0x1234));
    assert_eq!(word(&reply_buf, 20), Some(0x3000_0000));
    assert_eq!(word(&reply_buf, 24), Some(0x4058_5043));
    let mut cursor = 32;
    let root = value(&reply_buf, &mut cursor, 0, &mut 256).unwrap();
    assert_eq!(root.kind, 0xf000);
    assert_eq!(
        integer(dictionary_get(root, b"__RBSXPCError__").unwrap()),
        Some(1)
    );
}

#[test]
fn vectored_mach_msg2_delivers_queued_xpc_bootstrap_reply_and_handles_rcv_too_large() {
    let mut process = Process::new(42, 1, 99);
    let mut memory = [0u8; 8192];
    process.copy_in = Some(read);
    process.copy_out = Some(write);
    process.host_context = memory.as_mut_ptr().cast();

    let bootstrap = crate::darwin::ipc::bootstrap_service(&process).unwrap();
    let reply_port = process.ports.construct(0x10).unwrap();

    let mut payload = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    payload.extend(dict(&[
        ("handle", number(0)),
        ("flags", number(0)),
        ("name", text("com.apple.containermanagerd.system")),
        ("type", number(7)),
        ("lookup-handle", number(0)),
    ]));
    let send_size = 24 + payload.len();
    assert_eq!(send_size, 0xb8);

    let msg_addr = 1024usize;
    let aux_addr = 2048usize;
    let vec_addr = 256usize;
    put(&mut memory[msg_addr..], 0, 0x1513);
    put(&mut memory[msg_addr..], 4, send_size as u32);
    put(&mut memory[msg_addr..], 8, bootstrap);
    put(&mut memory[msg_addr..], 12, reply_port);
    put(&mut memory[msg_addr..], 16, 0);
    put(&mut memory[msg_addr..], 20, DOMAIN_LOOKUP_ENDPOINT_PIPE_REQUEST);
    memory[msg_addr + 24..msg_addr + send_size].copy_from_slice(&payload);

    // Auxiliary send vector (40-byte opaque activity header).
    put(&mut memory[aux_addr..], 0, 0x28);
    put(&mut memory[aux_addr..], 4, 0);
    memory[aux_addr + 8..aux_addr + 0x28].fill(0xaa);

    // First test RCV_TOO_LARGE on a too-small vectored receive buffer, then retry.
    memory[vec_addr..vec_addr + 8].copy_from_slice(&(msg_addr as u64).to_le_bytes());
    memory[vec_addr + 8..vec_addr + 16].copy_from_slice(&0u64.to_le_bytes());
    put(&mut memory[vec_addr..], 16, send_size as u32);
    put(&mut memory[vec_addr..], 20, 64); // smaller than 116 + 68 = 184
    memory[vec_addr + 24..vec_addr + 32].copy_from_slice(&(aux_addr as u64).to_le_bytes());
    memory[vec_addr + 32..vec_addr + 40].copy_from_slice(&0u64.to_le_bytes());
    put(&mut memory[vec_addr..], 40, 0x28);
    put(&mut memory[vec_addr..], 44, 0x80);

    let frame = TrapFrame {
        number: -47,
        arguments: [
            vec_addr as u64,
            0x5_0000_0003 | RCV_LARGE | (7 << 24),
            (2u64 << 32) | 0x1513,
            (u64::from(reply_port) << 32) | u64::from(bootstrap),
            u64::from(DOMAIN_LOOKUP_ENDPOINT_PIPE_REQUEST) << 32,
            u64::from(reply_port) << 32,
            0,
            0,
        ],
        ..Default::default()
    };
    assert_eq!(crate::darwin::ipc::message2(&process, &frame), Some(RCV_TOO_LARGE));
    assert_eq!(word(&memory[msg_addr..], 4), Some(116));

    // Retry receive-only with vectors[0].rcv_size = 0xb8 (116 + 68).
    put(&mut memory[vec_addr..], 20, 0xb8);
    let mut retry = frame;
    retry.arguments[1] &= !1; // clear MACH_SEND_MSG
    assert_eq!(crate::darwin::ipc::message2(&process, &retry), Some(0));
    assert_eq!(word(&memory[msg_addr..], 0), Some(0x8000_1200));
    assert_eq!(word(&memory[msg_addr..], 4), Some(116));
    assert_eq!(word(&memory[msg_addr..], 12), Some(reply_port));
    assert_eq!(word(&memory[msg_addr..], 20), Some(XPC_PIPE_REPLY));
    let service_port = word(&memory[msg_addr..], 28).unwrap();
    assert!(service_port != 0 && process.ports.has_send(service_port));
    // Empty 8-byte auxiliary EOF header written to vectors[1].
    assert_eq!(&memory[aux_addr..aux_addr + 8], &[0u8; 8]);
    // No stale reply remains queued on reply_port for a subsequent scalar receive.
    let scalar_check = TrapFrame {
        number: -47,
        arguments: [4096, 2 | (7 << 24), 0, 0, 0, u64::from(reply_port) << 32, 512, 0],
        ..Default::default()
    };
    assert_eq!(receive_once(&process, &scalar_check), None);
}

