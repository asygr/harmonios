use super::inbox::MAX_PORT_INBOX_CAPACITY;
use super::*;
use crate::darwin::TrapFrame;
use std::ffi::c_void;

struct FakeVm {
    mem: Vec<u8>,
    next_alloc: u64,
}

impl FakeVm {
    fn new() -> Self {
        Self {
            mem: vec![0u8; 256 * 1024],
            next_alloc: 65536,
        }
    }
}

unsafe extern "C" fn copy_in(ctx: *const c_void, addr: u64, out: *mut u8, len: usize) -> u32 {
    let vm = &*(ctx as *const FakeVm);
    let a = addr as usize;
    if a + len > vm.mem.len() {
        return 14;
    }
    std::ptr::copy_nonoverlapping(vm.mem.as_ptr().add(a), out, len);
    0
}

unsafe extern "C" fn copy_out(ctx: *const c_void, addr: u64, data: *const u8, len: usize) -> u32 {
    let vm = &mut *(ctx as *mut FakeVm);
    let a = addr as usize;
    if a + len > vm.mem.len() {
        return 14;
    }
    std::ptr::copy_nonoverlapping(data, vm.mem.as_mut_ptr().add(a), len);
    0
}

unsafe extern "C" fn vm_map(
    ctx: *const c_void,
    addr_out: *mut u64,
    size: u64,
    _mask: u64,
    _flags: u32,
    _prot: u32,
) -> u32 {
    let vm = &mut *(ctx as *mut FakeVm);
    let aligned = (vm.next_alloc + 0x3fff) & !0x3fff;
    if (aligned + size) as usize > vm.mem.len() {
        return 3;
    }
    vm.next_alloc = aligned + size;
    *addr_out = aligned;
    0
}

unsafe extern "C" fn vm_dealloc(_ctx: *const c_void, _addr: u64, _size: u64) -> u32 {
    0
}

fn make_virtual_process(
    pid: u32,
    hub: Arc<MachHub>,
    vm: &mut FakeVm,
) -> Box<Process> {
    let mut p = Box::new(Process::new_with_hub(pid, 1, u64::from(pid) * 10, hub.clone()));
    p.host_context = (vm as *mut FakeVm).cast();
    p.copy_in = Some(copy_in);
    p.copy_out = Some(copy_out);
    p.vm_map = Some(vm_map);
    p.vm_deallocate = Some(vm_dealloc);
    unsafe { hub.register_process(&*p as *const Process) };
    p
}

#[test]
fn vpm_checkin_lookup_and_request_reply_roundtrip() {
    let hub = Arc::new(MachHub::new());
    let mut server_vm = FakeVm::new();
    let mut client_vm = FakeVm::new();
    let server = make_virtual_process(2001, hub.clone(), &mut server_vm);
    let client = make_virtual_process(2002, hub.clone(), &mut client_vm);

    // 1. Server (e.g. druid) checks in a Mach service.
    let server_recv = hub
        .check_in_service(&server, "com.apple.DragUI.druid.source")
        .expect("check_in");
    assert!(server.ports.has_receive(server_recv));

    // 2. Client (e.g. SpringBoardHome) looks up the service and receives a send right.
    let client_send = hub
        .lookup_service(&client, "com.apple.DragUI.druid.source")
        .expect("lookup");
    assert!(client.ports.has_send(client_send));
    assert!(hub.is_remote_port(client.pid, client_send));

    // 3. Client sends a Mach request with a MAKE_SEND_ONCE reply port + payload.
    let client_reply = client.ports.construct(0).expect("reply port");
    let req_addr = 4096usize;
    let payload = b"DRAG_BEGIN_HELLO";
    let req_len = 24 + payload.len();
    write_u32(&mut client_vm.mem, req_addr, 0x1513); // remote=COPY_SEND(19), local=MAKE_SEND_ONCE(21)
    write_u32(&mut client_vm.mem, req_addr + 4, req_len as u32);
    write_u32(&mut client_vm.mem, req_addr + 8, client_send);
    write_u32(&mut client_vm.mem, req_addr + 12, client_reply);
    write_u32(&mut client_vm.mem, req_addr + 20, 0x4000_0001);
    client_vm.mem[req_addr + 24..req_addr + req_len].copy_from_slice(payload);

    let routed = hub.try_route_send(&client, req_addr as u64, req_len, &[]);
    assert_eq!(routed, Some(0));

    // 4. Server receives the message via mach_msg2 receive path with audit trailer.
    let srv_buf = 8192u64;
    let mut rx_frame = TrapFrame {
        number: -47,
        arguments: [
            srv_buf,
            2 | (3u64 << 24) | 0x100, // MACH_RCV_MSG | TRAILER_AUDIT(3) | TIMEOUT
            0,
            0,
            0,
            u64::from(server_recv) << 32,
            512,
            0,
        ],
        ..Default::default()
    };
    assert!(server.dispatch(&mut rx_frame));
    assert_eq!(rx_frame.result[0], 0);
    let rx_bits = read_u32(&server_vm.mem, srv_buf as usize);
    let rx_reply_port = read_u32(&server_vm.mem, srv_buf as usize + 8);
    let rx_dest_port = read_u32(&server_vm.mem, srv_buf as usize + 12);
    let rx_id = read_u32(&server_vm.mem, srv_buf as usize + 20);
    assert_eq!(rx_bits, 0x1112); // local=MOVE_SEND(17), remote=MOVE_SEND_ONCE(18)
    assert_ne!(rx_reply_port, 0);
    assert_eq!(rx_dest_port, server_recv);
    assert_eq!(rx_id, 0x4000_0001);
    assert_eq!(
        &server_vm.mem[srv_buf as usize + 24..srv_buf as usize + req_len],
        payload
    );
    // Verify audit trailer stamped client's real virtual PID (2002)!
    let trailer_pid = read_u32(&server_vm.mem, srv_buf as usize + req_len + 40);
    assert_eq!(trailer_pid, 2002);

    // 5. Server sends reply back to the translated send-once reply port.
    let rep_addr = 12288usize;
    let rep_body = b"DRAG_ACCEPTED_OK";
    let rep_len = 24 + rep_body.len();
    write_u32(&mut server_vm.mem, rep_addr, 0x0012); // remote=MOVE_SEND_ONCE(18)
    write_u32(&mut server_vm.mem, rep_addr + 4, rep_len as u32);
    write_u32(&mut server_vm.mem, rep_addr + 8, rx_reply_port);
    write_u32(&mut server_vm.mem, rep_addr + 12, 0);
    write_u32(&mut server_vm.mem, rep_addr + 20, 0x3000_0000);
    server_vm.mem[rep_addr + 24..rep_addr + rep_len].copy_from_slice(rep_body);

    assert_eq!(hub.try_route_send(&server, rep_addr as u64, rep_len, &[]), Some(0));
    // Send-once right must be consumed after one reply!
    assert!(!hub.is_remote_port(server.pid, rx_reply_port));

    // 6. Client receives the reply on its original reply port with server's virtual PID (2001)!
    let cli_buf = 16384u64;
    let mut cli_rx = TrapFrame {
        number: -47,
        arguments: [
            cli_buf,
            2 | (3u64 << 24) | 0x100,
            0,
            0,
            0,
            u64::from(client_reply) << 32,
            512,
            0,
        ],
        ..Default::default()
    };
    assert!(client.dispatch(&mut cli_rx));
    assert_eq!(cli_rx.result[0], 0);
    assert_eq!(read_u32(&client_vm.mem, cli_buf as usize), 0x1200);
    assert_eq!(read_u32(&client_vm.mem, cli_buf as usize + 12), client_reply);
    assert_eq!(
        &client_vm.mem[cli_buf as usize + 24..cli_buf as usize + rep_len],
        rep_body
    );
    let rep_pid = read_u32(&client_vm.mem, cli_buf as usize + rep_len + 40);
    assert_eq!(rep_pid, 2001);
}

#[test]
fn vpm_xpc_w00t_move_receive_and_ool_transfer() {
    let hub = Arc::new(MachHub::new());
    let mut server_vm = FakeVm::new();
    let mut client_vm = FakeVm::new();
    let server = make_virtual_process(3001, hub.clone(), &mut server_vm);
    let client = make_virtual_process(3002, hub.clone(), &mut client_vm);

    let srv_service = hub.check_in_service(&server, "com.apple.chrono.test").unwrap();
    let cli_service = hub.lookup_service(&client, "com.apple.chrono.test").unwrap();

    // Client simulates libxpc "w00t" handshake:
    //   d0 = MOVE_RECEIVE(16) of peer_req (client keeps send ref!)
    //   d1 = MAKE_SEND(20) of peer_rep (client keeps receive right!)
    let peer_req = client.ports.construct(0x10).unwrap(); // RECEIVE + SEND
    let peer_rep = client.ports.construct(0).unwrap();    // RECEIVE only
    let woot_addr = 4096usize;
    write_u32(&mut client_vm.mem, woot_addr, 0x8000_0013); // COMPLEX | COPY_SEND
    write_u32(&mut client_vm.mem, woot_addr + 4, 52);
    write_u32(&mut client_vm.mem, woot_addr + 8, cli_service);
    write_u32(&mut client_vm.mem, woot_addr + 20, 0x7730_3074); // "w00t"
    write_u32(&mut client_vm.mem, woot_addr + 24, 2); // 2 descriptors
    // d0: MOVE_RECEIVE(16), type 0
    write_u32(&mut client_vm.mem, woot_addr + 28, peer_req);
    write_u32(&mut client_vm.mem, woot_addr + 36, 16 << 16);
    // d1: MAKE_SEND(20), type 0
    write_u32(&mut client_vm.mem, woot_addr + 40, peer_rep);
    write_u32(&mut client_vm.mem, woot_addr + 48, 20 << 16);

    assert_eq!(hub.try_route_send(&client, woot_addr as u64, 52, &[]), Some(0));
    // Client lost RECEIVE on peer_req, kept SEND, and it now routes to server!
    assert!(!client.ports.has_receive(peer_req));
    assert!(client.ports.has_send(peer_req));
    assert!(hub.is_remote_port(client.pid, peer_req));

    // Server receives "w00t" and gets the transferred receive right + peer send right!
    let srv_msg = server.vpm_inbox.pop_matching(&server.ports, srv_service).unwrap();
    let srv_peer_req = read_u32(&srv_msg.bytes, 28);
    let srv_peer_rep = read_u32(&srv_msg.bytes, 40);
    assert!(server.ports.has_receive(srv_peer_req));
    assert_eq!(srv_msg.bytes[38], 16); // MOVE_RECEIVE
    assert!(server.ports.has_send(srv_peer_rep));
    assert_eq!(srv_msg.bytes[50], 17); // MOVE_SEND

    // Now Client sends an OOL payload over the newly established per-client `peer_req`!
    let ool_src = 20000usize;
    let ool_payload = b"REAL_WIDGET_TIMELINE_DATA_1234567890";
    client_vm.mem[ool_src..ool_src + ool_payload.len()].copy_from_slice(ool_payload);
    let msg_addr = 8192usize;
    write_u32(&mut client_vm.mem, msg_addr, 0x8000_0013);
    write_u32(&mut client_vm.mem, msg_addr + 4, 44);
    write_u32(&mut client_vm.mem, msg_addr + 8, peer_req);
    write_u32(&mut client_vm.mem, msg_addr + 20, 0x4000_0000);
    write_u32(&mut client_vm.mem, msg_addr + 24, 1); // 1 OOL descriptor
    write_u64(&mut client_vm.mem, msg_addr + 28, ool_src as u64);
    client_vm.mem[msg_addr + 39] = MACH_MSG_OOL_DESCRIPTOR;
    write_u32(&mut client_vm.mem, msg_addr + 40, ool_payload.len() as u32);

    assert_eq!(hub.try_route_send(&client, msg_addr as u64, 44, &[]), Some(0));

    // Server receives OOL message via mach_msg2 -> OOL buffer is auto-mapped in server_vm!
    let rx_addr = 12288u64;
    let mut rx = TrapFrame {
        number: -47,
        arguments: [
            rx_addr,
            2 | 0x100,
            0,
            0,
            0,
            u64::from(srv_peer_req) << 32,
            512,
            0,
        ],
        ..Default::default()
    };
    assert!(server.dispatch(&mut rx));
    assert_eq!(rx.result[0], 0);
    let mapped_ool = read_u64(&server_vm.mem, rx_addr as usize + 28) as usize;
    assert!(mapped_ool >= 65536);
    assert_eq!(
        &server_vm.mem[mapped_ool..mapped_ool + ool_payload.len()],
        ool_payload
    );
}

#[test]
fn abort_service_activation_wakes_lookup_and_fails_fast_during_cooldown() {
    let hub = Arc::new(MachHub::new());
    let spawn_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let spawn_calls_clone = spawn_calls.clone();
    let hub_clone = hub.clone();
    hub.set_on_demand_spawner(Some(Arc::new(move |svc| {
        spawn_calls_clone.fetch_add(1, Ordering::SeqCst);
        let h = hub_clone.clone();
        let s = svc.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            h.abort_service_activation(&s);
        });
        true
    })));

    let client = Process::new(77, 1, 2);
    let t0 = Instant::now();
    assert_eq!(hub.lookup_service(&client, "com.apple.lsd.open"), None);
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "aborted daemon should wake lookup_service immediately, took {:?}",
        t0.elapsed()
    );
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 1);

    // Second lookup during cooldown must fail immediately without re-spawning or waiting 3.5s.
    let t1 = Instant::now();
    assert_eq!(hub.lookup_service(&client, "com.apple.lsd.open"), None);
    assert!(t1.elapsed() < Duration::from_millis(50));
    assert_eq!(spawn_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn move_receive_retranslates_queued_reply_and_drop_external_send_once_notifies_caller() {
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut client_vm = FakeVm::new();
    let mut daemon_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let client = make_virtual_process(27, hub.clone(), &mut client_vm);
    let daemon = make_virtual_process(42, hub.clone(), &mut daemon_vm);

    // 1. launchd creates an on-demand MachServices receive port and registers it.
    let svc_port_in_launchd = hub.check_in_service(&launchd, "com.apple.logd").unwrap();
    let daemon_ctrl_in_daemon = hub.check_in_service(&daemon, "com.test.daemon_checkin").unwrap();

    // 2. Client looks up com.apple.logd while launchd still owns its receive right,
    //    and sends a request carrying a MAKE_SEND_ONCE reply port!
    let client_svc_send = hub.lookup_service(&client, "com.apple.logd").unwrap();
    let client_reply_recv = client.ports.construct(0).unwrap();
    let req_addr = 0x1000usize;
    write_u32(
        &mut client_vm.mem,
        req_addr,
        (MACH_MSG_TYPE_MAKE_SEND_ONCE << 8) | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut client_vm.mem, req_addr + 4, 28);
    write_u32(&mut client_vm.mem, req_addr + 8, client_svc_send);
    write_u32(&mut client_vm.mem, req_addr + 12, client_reply_recv);
    write_u32(&mut client_vm.mem, req_addr + 20, 0x1234);
    write_u32(&mut client_vm.mem, req_addr + 24, 0xcafe_babe);
    assert_eq!(
        hub.try_route_send(&client, req_addr as u64, 28, &[]),
        Some(0)
    );
    assert_eq!(launchd.vpm_inbox.len(), 1);

    // 3. launchd transfers `svc_port_in_launchd` to `daemon` via MACH_MSG_TYPE_MOVE_RECEIVE
    //    (bootstrap_check_in). The queued client message must move into `daemon`'s inbox AND
    //    have its `msgh_remote_port` re-bound into `daemon`'s port table!
    let launchd_to_daemon = hub.lookup_service(&launchd, "com.test.daemon_checkin").unwrap();
    let xfer_addr = 0x2000usize;
    write_u32(
        &mut launchd_vm.mem,
        xfer_addr,
        MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut launchd_vm.mem, xfer_addr + 4, 40);
    write_u32(&mut launchd_vm.mem, xfer_addr + 8, launchd_to_daemon);
    write_u32(&mut launchd_vm.mem, xfer_addr + 12, 0);
    write_u32(&mut launchd_vm.mem, xfer_addr + 20, 0x4000_02ce);
    write_u32(&mut launchd_vm.mem, xfer_addr + 24, 1); // 1 descriptor
    write_u32(&mut launchd_vm.mem, xfer_addr + 28, svc_port_in_launchd);
    launchd_vm.mem[xfer_addr + 38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
    launchd_vm.mem[xfer_addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
    assert_eq!(
        hub.try_route_send(&launchd, xfer_addr as u64, 40, &[]),
        Some(0)
    );

    let checkin_msg = daemon
        .vpm_inbox
        .pop_matching(&daemon.ports, daemon_ctrl_in_daemon)
        .unwrap();
    let moved_svc_recv = read_u32(&checkin_msg.bytes, 28);
    assert!(daemon.ports.has_receive(moved_svc_recv));

    // Pop the pre-queued client message from `moved_svc_recv` in `daemon`!
    let queued_client_msg = daemon
        .vpm_inbox
        .pop_matching(&daemon.ports, moved_svc_recv)
        .unwrap();
    let daemon_reply_so = read_u32(&queued_client_msg.bytes, 8);
    assert_ne!(daemon_reply_so, 0);
    assert!(daemon.ports.has_send(daemon_reply_so));
    assert!(hub.is_remote_port(daemon.pid, daemon_reply_so));

    // 4. Daemon replies using `daemon_reply_so` -> must arrive at `client_reply_recv`!
    let rep_addr = 0x3000usize;
    write_u32(&mut daemon_vm.mem, rep_addr, MACH_MSG_TYPE_MOVE_SEND_ONCE);
    write_u32(&mut daemon_vm.mem, rep_addr + 4, 28);
    write_u32(&mut daemon_vm.mem, rep_addr + 8, daemon_reply_so);
    write_u32(&mut daemon_vm.mem, rep_addr + 20, 0x1234 + 100);
    write_u32(&mut daemon_vm.mem, rep_addr + 24, 0xfeed_face);
    assert_eq!(
        hub.try_route_send(&daemon, rep_addr as u64, 28, &[]),
        Some(0)
    );
    let got_reply = client
        .vpm_inbox
        .pop_matching(&client.ports, client_reply_recv)
        .unwrap();
    assert_eq!(read_u32(&got_reply.bytes, 24), 0xfeed_face);

    // 5. Also verify dropping an unused cross-process SEND_ONCE delivers MACH_NOTIFY_SEND_ONCE (71).
    write_u32(
        &mut client_vm.mem,
        req_addr,
        (MACH_MSG_TYPE_MAKE_SEND_ONCE << 8) | MACH_MSG_TYPE_COPY_SEND,
    );
    assert_eq!(
        hub.try_route_send(&client, req_addr as u64, 28, &[]),
        Some(0)
    );
    let msg2 = daemon
        .vpm_inbox
        .pop_matching(&daemon.ports, moved_svc_recv)
        .unwrap();
    let daemon_reply_so2 = read_u32(&msg2.bytes, 8);
    assert_eq!(hub.drop_external_send_once(&daemon, daemon_reply_so2), Some(0));
    let notify71 = client
        .vpm_inbox
        .pop_matching(&client.ports, client_reply_recv)
        .unwrap();
    assert_eq!(read_u32(&notify71.bytes, 0), 0x1200);
    assert_eq!(read_u32(&notify71.bytes, 20), 71);

    // 6. Verify unbind_deallocated_port on an external SEND_ONCE also delivers MACH_NOTIFY_SEND_ONCE (71).
    write_u32(
        &mut client_vm.mem,
        req_addr,
        (MACH_MSG_TYPE_MAKE_SEND_ONCE << 8) | MACH_MSG_TYPE_COPY_SEND,
    );
    assert_eq!(
        hub.try_route_send(&client, req_addr as u64, 28, &[]),
        Some(0)
    );
    let msg3 = daemon
        .vpm_inbox
        .pop_matching(&daemon.ports, moved_svc_recv)
        .unwrap();
    let daemon_reply_so3 = read_u32(&msg3.bytes, 8);
    let _ = daemon.ports.deallocate(daemon_reply_so3);
    hub.unbind_deallocated_port(daemon.pid, daemon_reply_so3);
    let notify71_unbind = client
        .vpm_inbox
        .pop_matching(&client.ports, client_reply_recv)
        .unwrap();
    assert_eq!(read_u32(&notify71_unbind.bytes, 0), 0x1200);
    assert_eq!(read_u32(&notify71_unbind.bytes, 20), 71);
}

#[test]
fn mach_port_dead_and_dead_name_descriptors_copyin_without_invalid_right() {
    let hub = Arc::new(MachHub::new());
    let mut sender_vm = FakeVm::new();
    let mut receiver_vm = FakeVm::new();
    let sender = make_virtual_process(1, hub.clone(), &mut sender_vm);
    let receiver = make_virtual_process(30, hub.clone(), &mut receiver_vm);

    let rx_port = hub.check_in_service(&receiver, "com.test.rx").unwrap();
    let tx_dest = hub.lookup_service(&sender, "com.test.rx").unwrap();
    let dead_name_port = sender.ports.allocate_dead_name().unwrap();

    let msg_addr = 0x1000usize;
    write_u32(
        &mut sender_vm.mem,
        msg_addr,
        MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut sender_vm.mem, msg_addr + 4, 52);
    write_u32(&mut sender_vm.mem, msg_addr + 8, tx_dest);
    write_u32(&mut sender_vm.mem, msg_addr + 20, 0x4000_02ce);
    write_u32(&mut sender_vm.mem, msg_addr + 24, 2);
    // Descriptor 0: explicit MACH_PORT_DEAD (u32::MAX) with MOVE_SEND (17)
    write_u32(&mut sender_vm.mem, msg_addr + 28, u32::MAX);
    sender_vm.mem[msg_addr + 38] = MACH_MSG_TYPE_MOVE_SEND as u8;
    sender_vm.mem[msg_addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
    // Descriptor 1: DEAD_NAME slot in sender's port table with COPY_SEND (19)
    write_u32(&mut sender_vm.mem, msg_addr + 40, dead_name_port);
    sender_vm.mem[msg_addr + 50] = MACH_MSG_TYPE_COPY_SEND as u8;
    sender_vm.mem[msg_addr + 51] = MACH_MSG_PORT_DESCRIPTOR;

    assert_eq!(
        hub.try_route_send(&sender, msg_addr as u64, 52, &[]),
        Some(0)
    );
    let got = receiver
        .vpm_inbox
        .pop_matching(&receiver.ports, rx_port)
        .unwrap();
    assert_eq!(read_u32(&got.bytes, 28), u32::MAX);
    assert_eq!(got.bytes[38], MACH_MSG_TYPE_MOVE_SEND as u8);
    assert_eq!(read_u32(&got.bytes, 40), u32::MAX);
    assert_eq!(got.bytes[50], MACH_MSG_TYPE_MOVE_SEND as u8);
}

#[test]
fn port_destroyed_notification_returns_receive_right_to_launchd_and_preserves_client_send_rights()
{
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut daemon_vm = FakeVm::new();
    let mut client_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let daemon = make_virtual_process(38, hub.clone(), &mut daemon_vm);
    let client = make_virtual_process(34, hub.clone(), &mut client_vm);

    // 1. launchd creates a MachServices port (RECEIVE | SEND) and arms
    //    MACH_NOTIFY_PORT_DESTROYED (69) pointing to `launchd_notify`.
    let svc_port_in_launchd = hub.check_in_service(&launchd, "com.apple.cm.test").unwrap();
    assert!(launchd.ports.acquire_send(svc_port_in_launchd));
    let launchd_notify = launchd.ports.construct(0x10).unwrap();
    assert_eq!(
        hub.set_port_destroyed_notify(&launchd, svc_port_in_launchd, launchd_notify, true),
        None
    );

    // 2. Client looks up the service and gets a SEND right.
    let client_svc_send = hub.lookup_service(&client, "com.apple.cm.test").unwrap();
    let daemon_ctrl = hub.check_in_service(&daemon, "com.test.cm.ctrl").unwrap();
    let launchd_to_daemon = hub.lookup_service(&launchd, "com.test.cm.ctrl").unwrap();

    // 3. launchd hands RECEIVE of svc_port_in_launchd to daemon via MOVE_RECEIVE
    //    (keeping its own SEND right on `svc_port_in_launchd`).
    let xfer_addr = 0x1000usize;
    write_u32(
        &mut launchd_vm.mem,
        xfer_addr,
        MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut launchd_vm.mem, xfer_addr + 4, 40);
    write_u32(&mut launchd_vm.mem, xfer_addr + 8, launchd_to_daemon);
    write_u32(&mut launchd_vm.mem, xfer_addr + 20, 0x4000_02ce);
    write_u32(&mut launchd_vm.mem, xfer_addr + 24, 1);
    write_u32(&mut launchd_vm.mem, xfer_addr + 28, svc_port_in_launchd);
    launchd_vm.mem[xfer_addr + 38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
    launchd_vm.mem[xfer_addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
    assert_eq!(
        hub.try_route_send(&launchd, xfer_addr as u64, 40, &[]),
        Some(0)
    );
    assert!(!launchd.ports.has_receive(svc_port_in_launchd));
    assert!(launchd.ports.has_send(svc_port_in_launchd));

    let checkin = daemon
        .vpm_inbox
        .pop_matching(&daemon.ports, daemon_ctrl)
        .unwrap();
    let daemon_svc_recv = read_u32(&checkin.bytes, 28);
    assert!(daemon.ports.has_receive(daemon_svc_recv));
    assert!(hub.has_port_destroyed_notify(daemon.pid, daemon_svc_recv));

    // 4. Client queues a request onto daemon's service port right before daemon exits.
    let req_addr = 0x2000usize;
    write_u32(&mut client_vm.mem, req_addr, MACH_MSG_TYPE_COPY_SEND);
    write_u32(&mut client_vm.mem, req_addr + 4, 28);
    write_u32(&mut client_vm.mem, req_addr + 8, client_svc_send);
    write_u32(&mut client_vm.mem, req_addr + 20, 0x7777);
    write_u32(&mut client_vm.mem, req_addr + 24, 0xdead_beef);
    assert_eq!(
        hub.try_route_send(&client, req_addr as u64, 28, &[]),
        Some(0)
    );

    // 5. Daemon exits cleanly (Process::drop -> unregister_process).
    drop(daemon);

    // 6. launchd receives MACH_NOTIFY_PORT_DESTROYED (69) carrying its ORIGINAL
    //    port name `svc_port_in_launchd`, upgraded back to RECEIVE | SEND!
    let pd_msg = launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, launchd_notify)
        .unwrap();
    assert_eq!(read_u32(&pd_msg.bytes, 0), MACH_MSGH_BITS_COMPLEX | 0x1200);
    assert_eq!(read_u32(&pd_msg.bytes, 4), 40);
    assert_eq!(read_u32(&pd_msg.bytes, 12), launchd_notify);
    assert_eq!(read_u32(&pd_msg.bytes, 20), 69);
    assert_eq!(read_u32(&pd_msg.bytes, 24), 1);
    assert_eq!(read_u32(&pd_msg.bytes, 28), svc_port_in_launchd);
    assert_eq!(pd_msg.bytes[38], MACH_MSG_TYPE_MOVE_RECEIVE as u8);
    assert_eq!(pd_msg.bytes[39], MACH_MSG_PORT_DESCRIPTOR);
    assert!(launchd.ports.has_receive(svc_port_in_launchd));
    assert!(launchd.ports.has_send(svc_port_in_launchd));

    // 7. The queued client request was preserved and moved back to launchd!
    let queued = launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, svc_port_in_launchd)
        .unwrap();
    assert_eq!(read_u32(&queued.bytes, 20), 0x7777);
    assert_eq!(read_u32(&queued.bytes, 24), 0xdead_beef);

    // 8. Client's send right is STILL live (NOT DEAD_NAME) and routes future messages!
    assert!(client.ports.has_send(client_svc_send));
    assert_eq!(
        hub.try_route_send(&client, req_addr as u64, 28, &[]),
        Some(0)
    );
    let second = launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, svc_port_in_launchd)
        .unwrap();
    assert_eq!(read_u32(&second.bytes, 20), 0x7777);
}

#[test]
fn null_port_descriptor_translates_copy_send_disposition_to_move_send() {
    let hub = Arc::new(MachHub::new());
    let mut client_vm = FakeVm::new();
    let mut server_vm = FakeVm::new();
    let client = make_virtual_process(26, hub.clone(), &mut client_vm);
    let server = make_virtual_process(34, hub.clone(), &mut server_vm);

    let srv_port = hub
        .check_in_service(&server, "com.apple.CARenderServer.test")
        .unwrap();
    let client_send = hub
        .lookup_service(&client, "com.apple.CARenderServer.test")
        .unwrap();

    // Build a complex message with 2 port descriptors:
    // desc 0: task_self (0x103) with COPY_SEND (19)
    // desc 1: MACH_PORT_NULL (0) with COPY_SEND (19)
    let addr = 0x100usize;
    let msg_size = 24 + 4 + 12 + 12;
    write_u32(&mut client_vm.mem, addr, MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND);
    write_u32(&mut client_vm.mem, addr + 4, msg_size as u32);
    write_u32(&mut client_vm.mem, addr + 8, client_send);
    write_u32(&mut client_vm.mem, addr + 20, 0x9d0a);
    write_u32(&mut client_vm.mem, addr + 24, 2);
    // desc 0: task_self
    write_u32(&mut client_vm.mem, addr + 28, 0x103);
    client_vm.mem[addr + 28 + 10] = MACH_MSG_TYPE_COPY_SEND as u8;
    client_vm.mem[addr + 28 + 11] = MACH_MSG_PORT_DESCRIPTOR;
    // desc 1: MACH_PORT_NULL
    write_u32(&mut client_vm.mem, addr + 40, 0);
    client_vm.mem[addr + 40 + 10] = MACH_MSG_TYPE_COPY_SEND as u8;
    client_vm.mem[addr + 40 + 11] = MACH_MSG_PORT_DESCRIPTOR;

    assert_eq!(hub.try_route_send(&client, addr as u64, msg_size, &[]), Some(0));

    let rx = server.vpm_inbox.pop_matching(&server.ports, srv_port).unwrap();
    let rx_task_port = read_u32(&rx.bytes, 28);
    assert_ne!(rx_task_port, 0);
    assert_eq!(rx.bytes[28 + 10], MACH_MSG_TYPE_MOVE_SEND as u8);
    assert_eq!(hub.pid_for_task_port(server.pid, rx_task_port), Some(client.pid));

    // Null port descriptor MUST have disposition translated 19 -> 17 (MOVE_SEND)
    // so MIG `_XRegisterClient` does not reject it with MIG_TYPE_ERROR (-300).
    assert_eq!(read_u32(&rx.bytes, 40), 0);
    assert_eq!(rx.bytes[40 + 10], MACH_MSG_TYPE_MOVE_SEND as u8);
}

#[test]
fn scalar_mach_msg2_register_header_override_routes_zeroed_user_header() {
    let hub = Arc::new(MachHub::new());
    let mut client_vm = FakeVm::new();
    let mut server_vm = FakeVm::new();
    let client = make_virtual_process(26, hub.clone(), &mut client_vm);
    let server = make_virtual_process(1, hub.clone(), &mut server_vm);

    let srv_port = hub
        .check_in_service(&server, "com.apple.scalar.test")
        .unwrap();
    let client_send = hub
        .lookup_service(&client, "com.apple.scalar.test")
        .unwrap();
    let client_reply = client.ports.construct(0).unwrap();

    let addr = 0x200usize;
    let msg_size = 32usize;
    // Leave user buffer header bytes 0..24 zeroed like scalar mach_msg2 callers can,
    // passing only body bytes and register header override.
    client_vm.mem[addr + 24..addr + msg_size].copy_from_slice(b"SCALAR!!");
    let override_hdr = [
        0x1513u32, // remote=COPY_SEND(19), local=MAKE_SEND_ONCE(21)
        msg_size as u32,
        client_send,
        client_reply,
        0,
        0x4000_0324,
    ];
    assert_eq!(
        hub.try_route_send_with_header(&client, addr as u64, msg_size, &[], Some(override_hdr)),
        Some(0)
    );
    let rx = server.vpm_inbox.pop_matching(&server.ports, srv_port).unwrap();
    assert_eq!(read_u32(&rx.bytes, 20), 0x4000_0324);
    assert_eq!(read_u32(&rx.bytes, 12), srv_port);
    assert_ne!(read_u32(&rx.bytes, 8), 0);
    assert_eq!(&rx.bytes[24..msg_size], b"SCALAR!!");
}

#[test]
fn local_send_once_alias_descriptor_routes_cross_process_and_replies() {
    let hub = Arc::new(MachHub::new());
    let mut client_vm = FakeVm::new();
    let mut server_vm = FakeVm::new();
    let client = make_virtual_process(38, hub.clone(), &mut client_vm);
    let server = make_virtual_process(26, hub.clone(), &mut server_vm);

    let srv_recv = hub.check_in_service(&server, "com.apple.chrono.test").unwrap();
    let client_to_srv = hub.lookup_service(&client, "com.apple.chrono.test").unwrap();
    let client_cb_recv = client.ports.construct(0).unwrap();
    let local_so_alias = client.ports.make_send_once(client_cb_recv).unwrap();

    let addr = 0x400usize;
    let msg_size = 40usize;
    write_u32(
        &mut client_vm.mem,
        addr,
        MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut client_vm.mem, addr + 4, msg_size as u32);
    write_u32(&mut client_vm.mem, addr + 8, client_to_srv);
    write_u32(&mut client_vm.mem, addr + 20, 0x2000_0000);
    write_u32(&mut client_vm.mem, addr + 24, 1);
    write_u32(&mut client_vm.mem, addr + 28, local_so_alias);
    client_vm.mem[addr + 28 + 10] = MACH_MSG_TYPE_MOVE_SEND_ONCE as u8;
    client_vm.mem[addr + 28 + 11] = MACH_MSG_PORT_DESCRIPTOR;

    assert_eq!(hub.try_route_send(&client, addr as u64, msg_size, &[]), Some(0));
    // Moved alias must be consumed cleanly WITHOUT generating a spurious drop notify (71).
    assert_eq!(client.ports.send_once_target(local_so_alias), None);
    assert!(client.vpm_inbox.pop_matching(&client.ports, client_cb_recv).is_none());

    let rx = server.vpm_inbox.pop_matching(&server.ports, srv_recv).unwrap();
    let server_so = read_u32(&rx.bytes, 28);
    assert_ne!(server_so, 0);
    assert_eq!(rx.bytes[28 + 10], MACH_MSG_TYPE_MOVE_SEND_ONCE as u8);

    // Server uses the translated SEND_ONCE descriptor to reply back to `client_cb_recv`.
    let rep_addr = 0x800usize;
    write_u32(&mut server_vm.mem, rep_addr, MACH_MSG_TYPE_MOVE_SEND_ONCE);
    write_u32(&mut server_vm.mem, rep_addr + 4, 28);
    write_u32(&mut server_vm.mem, rep_addr + 8, server_so);
    write_u32(&mut server_vm.mem, rep_addr + 20, 0x2000_0001);
    write_u32(&mut server_vm.mem, rep_addr + 24, 0xcafe_babe);
    assert_eq!(hub.try_route_send(&server, rep_addr as u64, 28, &[]), Some(0));

    let cb_msg = client
        .vpm_inbox
        .pop_matching(&client.ports, client_cb_recv)
        .unwrap();
    assert_eq!(read_u32(&cb_msg.bytes, 20), 0x2000_0001);
    assert_eq!(read_u32(&cb_msg.bytes, 24), 0xcafe_babe);
}

#[test]
fn woot_propagates_conn_service_name_when_parent_lookup_is_known() {
    let hub = Arc::new(MachHub::new());
    let mut client_vm = FakeVm::new();
    let mut server_vm = FakeVm::new();
    let client = make_virtual_process(38, hub.clone(), &mut client_vm);
    let server = make_virtual_process(26, hub.clone(), &mut server_vm);

    let srv_recv = hub.check_in_service(&server, "com.apple.SystemConfiguration.configd").unwrap();
    let client_to_srv = hub
        .lookup_service(&client, "com.apple.SystemConfiguration.configd")
        .unwrap();
    let client_conn_recv = client.ports.construct(0).unwrap();

    {
        let mut state = hub.inner.lock().unwrap();
        let srv_gid = state.bindings.get(&(server.pid, srv_recv)).unwrap().global_id;
        state
            .port_lookup_names
            .insert(srv_gid, "com.apple.SystemConfiguration.configd".to_string());
    }

    let addr = 0x500usize;
    let msg_size = 40usize;
    write_u32(
        &mut client_vm.mem,
        addr,
        MACH_MSGH_BITS_COMPLEX | MACH_MSG_TYPE_COPY_SEND,
    );
    write_u32(&mut client_vm.mem, addr + 4, msg_size as u32);
    write_u32(&mut client_vm.mem, addr + 8, client_to_srv);
    write_u32(&mut client_vm.mem, addr + 20, 0x7730_3074);
    write_u32(&mut client_vm.mem, addr + 24, 1);
    write_u32(&mut client_vm.mem, addr + 28, client_conn_recv);
    client_vm.mem[addr + 28 + 10] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
    client_vm.mem[addr + 28 + 11] = MACH_MSG_PORT_DESCRIPTOR;

    let routed = hub.try_route_send(&client, addr as u64, msg_size, &[]);
    assert_eq!(routed, Some(0));

    let rx = server.vpm_inbox.pop_matching(&server.ports, srv_recv).unwrap();
    let server_conn_recv = read_u32(&rx.bytes, 28);
    assert_ne!(server_conn_recv, 0);

    let state = hub.inner.lock().unwrap();
    let conn_gid = state
        .bindings
        .get(&(server.pid, server_conn_recv))
        .unwrap()
        .global_id;
    assert_eq!(
        state.port_lookup_names.get(&conn_gid).map(String::as_str),
        Some("conn:com.apple.SystemConfiguration.configd")
    );
}

#[test]
fn header_override_applies_only_when_in_memory_remote_port_is_zero() {
    let hub = Arc::new(MachHub::new());
    let mut client_vm = FakeVm::new();
    let mut server_vm = FakeVm::new();
    let client = make_virtual_process(38, hub.clone(), &mut client_vm);
    let server = make_virtual_process(26, hub.clone(), &mut server_vm);

    let srv_recv = hub.check_in_service(&server, "com.apple.test.hdr").unwrap();
    let client_to_srv = hub.lookup_service(&client, "com.apple.test.hdr").unwrap();

    // Case 1: in-memory header is zeroed; override supplies remote port and message id.
    let addr1 = 0x400usize;
    let hdr = [
        MACH_MSG_TYPE_COPY_SEND,
        24,
        client_to_srv,
        0,
        0,
        0x1234_5678,
    ];
    assert_eq!(
        hub.try_route_send_with_header(&client, addr1 as u64, 24, &[], Some(hdr)),
        Some(0)
    );
    let rx1 = server.vpm_inbox.pop_matching(&server.ports, srv_recv).unwrap();
    assert_eq!(read_u32(&rx1.bytes, 20), 0x1234_5678);

    // Case 2: in-memory header already has remote port; in-memory bits/id remain authoritative.
    let addr2 = 0x440usize;
    write_u32(&mut client_vm.mem, addr2, MACH_MSG_TYPE_COPY_SEND);
    write_u32(&mut client_vm.mem, addr2 + 4, 24);
    write_u32(&mut client_vm.mem, addr2 + 8, client_to_srv);
    write_u32(&mut client_vm.mem, addr2 + 20, 0xaaaa_bbbb);
    let bogus_override = [MACH_MSG_TYPE_COPY_SEND, 24, 0xdead_beef, 0, 0, 0x9999_0000];
    assert_eq!(
        hub.try_route_send_with_header(&client, addr2 as u64, 24, &[], Some(bogus_override)),
        Some(0)
    );
    let rx2 = server.vpm_inbox.pop_matching(&server.ports, srv_recv).unwrap();
    assert_eq!(read_u32(&rx2.bytes, 20), 0xaaaa_bbbb);
}

#[test]
fn process_inbox_per_port_cap_isolates_flooded_port() {
    let inbox = ProcessInbox::new();
    let make_msg = |dest_port: u32, tag: u8| DeliveredMessage {
        dest_port,
        bytes: vec![tag; 24],
        ool_segments: Vec::new(),
        auxiliary: Vec::new(),
        sender_pid: 26,
        sender_uid: 501,
        sender_tid: 1,
    };
    for i in 0..MAX_PORT_INBOX_CAPACITY {
        assert!(inbox.push(make_msg(0x1003, (i & 0xff) as u8)));
    }
    assert!(!inbox.push(make_msg(0x1003, 0xff)));
    assert!(inbox.push(make_msg(0x11db3, 0x42)));
}

#[test]
fn missing_sleepd_lookup_parks_and_handles_w00t_and_sync_rpc() {
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut sb_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let sb = make_virtual_process(26, hub.clone(), &mut sb_vm);

    let launchd_recv = hub
        .check_in_service(&launchd, "com.apple.xpc.launchd.test")
        .expect("launchd check_in");
    let sb_to_launchd = hub
        .lookup_service(&sb, "com.apple.xpc.launchd.test")
        .expect("sb->launchd lookup");

    // 1. Build XPC pipe bootstrap_look_up for `com.apple.sleepd.sleepserver`.
    let lookup_reply_port = sb.ports.construct(0).expect("lookup reply");
    let lookup_addr = 0x400usize;
    let mut req_buf = [0u8; 512];
    let mut b =
        crate::xpc::XpcReplyBuilder::new_simple(&mut req_buf, lookup_reply_port).unwrap();
    b.put_string(b"name", b"com.apple.sleepd.sleepserver").unwrap();
    b.put_uint64(b"routine", 207).unwrap();
    let req_len = b.finish().unwrap();
    write_u32(&mut req_buf, 0, 0x1513); // remote=COPY_SEND(19), local=MAKE_SEND_ONCE(21)
    write_u32(&mut req_buf, 8, sb_to_launchd);
    write_u32(&mut req_buf, 12, lookup_reply_port);
    write_u32(&mut req_buf, 20, 0x4000_0324);
    sb_vm.mem[lookup_addr..lookup_addr + req_len].copy_from_slice(&req_buf[..req_len]);

    assert_eq!(
        hub.try_route_send_with_mode(&sb, lookup_addr as u64, req_len, &[], None, true),
        Some(0)
    );
    // Must NOT wake launchd with an impossible sleepd lookup!
    assert!(launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, launchd_recv)
        .is_none());

    // SpringBoard receives parked send port in XPC_PIPE_REPLY (id=0x20000000).
    let reply = sb
        .vpm_inbox
        .pop_matching(&sb.ports, lookup_reply_port)
        .unwrap();
    assert_eq!(read_u32(&reply.bytes, 20), 0x2000_0000);
    assert_eq!(reply.sender_pid, 1, "bootstrap pipe replies must carry launchd pid=1");
    let parked_service_port = read_u32(&reply.bytes, 28);
    assert_ne!(parked_service_port, 0);
    assert!(sb.ports.has_send(parked_service_port));

    // 2. Client performs XPC w00t handshake moving `conn_port` receive right to server.
    let conn_port = sb.ports.construct(0x10).expect("conn_port"); // MPO_INSERT_SEND_RIGHT
    let client_event_recv = sb.ports.construct(0).expect("client_event");
    let w00t_addr = 0x800usize;
    write_u32(&mut sb_vm.mem, w00t_addr, 0x8000_0013);
    write_u32(&mut sb_vm.mem, w00t_addr + 4, 52);
    write_u32(&mut sb_vm.mem, w00t_addr + 8, parked_service_port);
    write_u32(&mut sb_vm.mem, w00t_addr + 20, 0x7730_3074);
    write_u32(&mut sb_vm.mem, w00t_addr + 24, 2);
    write_u32(&mut sb_vm.mem, w00t_addr + 28, conn_port);
    sb_vm.mem[w00t_addr + 38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
    sb_vm.mem[w00t_addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
    write_u32(&mut sb_vm.mem, w00t_addr + 40, client_event_recv);
    sb_vm.mem[w00t_addr + 50] = MACH_MSG_TYPE_MAKE_SEND as u8;
    sb_vm.mem[w00t_addr + 51] = MACH_MSG_PORT_DESCRIPTOR;

    assert_eq!(
        hub.try_route_send_with_mode(&sb, w00t_addr as u64, 52, &[], None, true),
        Some(0)
    );
    assert!(!sb.ports.has_receive(conn_port));
    assert!(sb.ports.has_send(conn_port));

    // 3. Subsequent sync XPC request on `conn_port` yields an empty XPC dict reply.
    let rpc_reply_port = sb.ports.construct(0).expect("rpc reply");
    let rpc_addr = 0xc00usize;
    let mut rpc_buf = [0u8; 64];
    let rpc_b = crate::xpc::XpcReplyBuilder::new_simple(&mut rpc_buf, rpc_reply_port).unwrap();
    let rpc_len = rpc_b.finish().unwrap();
    write_u32(&mut rpc_buf, 0, 0x1513);
    write_u32(&mut rpc_buf, 8, conn_port);
    write_u32(&mut rpc_buf, 12, rpc_reply_port);
    write_u32(&mut rpc_buf, 20, 0x1000_0000);
    sb_vm.mem[rpc_addr..rpc_addr + rpc_len].copy_from_slice(&rpc_buf[..rpc_len]);

    assert_eq!(
        hub.try_route_send_with_mode(&sb, rpc_addr as u64, rpc_len, &[], None, true),
        Some(0)
    );
    let rpc_reply = sb
        .vpm_inbox
        .pop_matching(&sb.ports, rpc_reply_port)
        .unwrap();
    assert_eq!(read_u32(&rpc_reply.bytes, 20), 0x2000_0000);
    assert!(launchd.ports.has_receive(launchd_recv));
}

#[test]
fn assistant_settings_domain_forwards_lookups_to_launchd() {
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut app_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let app = make_virtual_process(41, hub.clone(), &mut app_vm);
    let bootstrap = "com.apple.xpc.launchd.assistant_test";
    let recv = hub.check_in_service(&launchd, bootstrap).unwrap();
    let send = hub.lookup_service(&app, bootstrap).unwrap();

    for id in [0x4000_0324, 0x4000_00cf] {
        for (name, forward) in [
            ("com.apple.assistant.domain.system.settings.", true),
            ("com.apple.assistant.domain.system.settings.test", true),
            ("com.apple.assistant.domain.system.settings", false),
            ("com.apple.assistant.domain.system.settingsExtra", false),
            ("com.apple.assistant.settings", false),
        ] {
            let reply = app.ports.construct(0).unwrap();
            let mut bytes = [0u8; 512];
            let mut req = crate::xpc::XpcReplyBuilder::new_simple(&mut bytes, reply).unwrap();
            req.put_string(b"name", name.as_bytes()).unwrap();
            req.put_uint64(b"routine", 207).unwrap();
            let len = req.finish().unwrap();
            write_u32(&mut bytes, 0, 0x1513);
            write_u32(&mut bytes, 8, send);
            write_u32(&mut bytes, 12, reply);
            write_u32(&mut bytes, 20, id);
            app_vm.mem[0x400..0x400 + len].copy_from_slice(&bytes[..len]);
            assert_eq!(
                hub.try_route_send_with_mode(&app, 0x400, len, &[], None, true),
                Some(0)
            );

            let request = launchd.vpm_inbox.pop_matching(&launchd.ports, recv);
            let immediate = app.vpm_inbox.pop_matching(&app.ports, reply);
            if forward {
                assert!(immediate.is_none(), "unexpected parked reply for {name} ({id:#x})");
                let msg = request.expect("launchd should receive the settings lookup");
                assert_eq!(read_u32(&msg.bytes, 20), id);
                assert_eq!(MachHub::extract_bootstrap_lookup_name(&msg.bytes, false), Some(name));
            } else {
                assert!(request.is_none(), "unrelated lookup forwarded for {name} ({id:#x})");
                let msg = immediate.expect("other assistant lookups should still be parked");
                assert_eq!(read_u32(&msg.bytes, 20), 0x2000_0000);
            }
        }
    }
}

#[test]
fn dasd_0x4000_0324_lookup_forwards_to_real_launchd_without_intercept() {
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut chronod_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let chronod = make_virtual_process(41, hub.clone(), &mut chronod_vm);

    let launchd_recv = hub
        .check_in_service(&launchd, "com.apple.xpc.launchd.dasd_test")
        .expect("launchd check_in");
    let chronod_to_launchd = hub
        .lookup_service(&chronod, "com.apple.xpc.launchd.dasd_test")
        .expect("chronod->launchd lookup");

    let lookup_reply_port = chronod.ports.construct(0).expect("lookup reply");
    let lookup_addr = 0x400usize;
    let mut req_buf = [0u8; 512];
    let mut b =
        crate::xpc::XpcReplyBuilder::new_simple(&mut req_buf, lookup_reply_port).unwrap();
    b.put_uint64(b"handle", 0).unwrap();
    b.put_uint64(b"flags", 8).unwrap();
    b.put_string(b"name", b"com.apple.duetactivityscheduler").unwrap();
    b.put_uint64(b"type", 7).unwrap();
    b.put_uint64(b"lookup-handle", 0).unwrap();
    let req_len = b.finish().unwrap();
    write_u32(&mut req_buf, 0, 0x1513);
    write_u32(&mut req_buf, 8, chronod_to_launchd);
    write_u32(&mut req_buf, 12, lookup_reply_port);
    write_u32(&mut req_buf, 20, 0x4000_0324);
    chronod_vm.mem[lookup_addr..lookup_addr + req_len].copy_from_slice(&req_buf[..req_len]);

    assert_eq!(
        hub.try_route_send_with_mode(&chronod, lookup_addr as u64, req_len, &[], None, true),
        Some(0)
    );
    // Must forward directly to real launchd so launchd formats the authentic
    // 0x4000_0324 BOOTSTRAP_UNKNOWN_SERVICE reply without crashing chronod.
    assert!(chronod
        .vpm_inbox
        .pop_matching(&chronod.ports, lookup_reply_port)
        .is_none());
    let forwarded = launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, launchd_recv)
        .expect("launchd must receive 0x4000_0324 lookup for duetactivityscheduler");
    assert_eq!(read_u32(&forwarded.bytes, 20), 0x4000_0324);
}

#[test]
fn native_tier1_services_route_end_to_end_without_waking_launchd() {
    struct Tier1Guard(bool);
    impl Drop for Tier1Guard {
        fn drop(&mut self) {
            crate::services::profile::set_legacy_tier1_override(self.0);
        }
    }
    let _tier1_guard = {
        let prev = crate::services::profile::legacy_tier1_override();
        crate::services::profile::set_legacy_tier1_override(true);
        Tier1Guard(prev)
    };

    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut sb_vm = FakeVm::new();
    let mut app_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let sb = make_virtual_process(26, hub.clone(), &mut sb_vm);
    let app = make_virtual_process(60, hub.clone(), &mut app_vm);

    let launchd_recv = hub
        .check_in_service(&launchd, "com.apple.xpc.launchd.tier1_test")
        .expect("launchd check_in");
    let sb_to_launchd = hub
        .lookup_service(&sb, "com.apple.xpc.launchd.tier1_test")
        .expect("sb->launchd");
    let app_to_launchd = hub
        .lookup_service(&app, "com.apple.xpc.launchd.tier1_test")
        .expect("app->launchd");

    let lookup_service = |proc_: &Process,
                          vm: &mut FakeVm,
                          to_launchd: u32,
                          msg_id: u32,
                          svc: &str,
                          addr: usize|
     -> u32 {
        let reply_port = proc_.ports.construct(0).unwrap();
        let mut req_buf = [0u8; 512];
        let mut b = crate::xpc::XpcReplyBuilder::new_simple(&mut req_buf, reply_port).unwrap();
        b.put_string(b"name", svc.as_bytes()).unwrap();
        b.put_uint64(b"routine", 207).unwrap();
        let len = b.finish().unwrap();
        write_u32(&mut req_buf, 0, 0x1513);
        write_u32(&mut req_buf, 8, to_launchd);
        write_u32(&mut req_buf, 12, reply_port);
        write_u32(&mut req_buf, 20, msg_id);
        vm.mem[addr..addr + len].copy_from_slice(&req_buf[..len]);
        assert_eq!(
            hub.try_route_send_with_mode(proc_, addr as u64, len, &[], None, true),
            Some(0)
        );
        let reply = proc_
            .vpm_inbox
            .pop_matching(&proc_.ports, reply_port)
            .expect("bootstrap reply");
        assert_eq!(reply.sender_pid, 1);
        assert_eq!(read_u32(&reply.bytes, 20), 0x2000_0000);
        read_u32(&reply.bytes, 28)
    };

    let do_w00t = |proc_: &Process, vm: &mut FakeVm, svc_port: u32, addr: usize| -> u32 {
        let conn_port = proc_.ports.construct(0x10).unwrap();
        let client_ev = proc_.ports.construct(0).unwrap();
        write_u32(&mut vm.mem, addr, 0x8000_0013);
        write_u32(&mut vm.mem, addr + 4, 52);
        write_u32(&mut vm.mem, addr + 8, svc_port);
        write_u32(&mut vm.mem, addr + 20, 0x7730_3074);
        write_u32(&mut vm.mem, addr + 24, 2);
        write_u32(&mut vm.mem, addr + 28, conn_port);
        vm.mem[addr + 38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
        vm.mem[addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
        write_u32(&mut vm.mem, addr + 40, client_ev);
        vm.mem[addr + 50] = MACH_MSG_TYPE_MAKE_SEND as u8;
        vm.mem[addr + 51] = MACH_MSG_PORT_DESCRIPTOR;
        assert_eq!(
            hub.try_route_send_with_mode(proc_, addr as u64, 52, &[], None, true),
            Some(0)
        );
        conn_port
    };

    // 1. logd: lookup + w00t + fire-and-forget
    let logd_port = lookup_service(&sb, &mut sb_vm, sb_to_launchd, 0x4000_0324, "com.apple.logd", 0x400);
    let logd_conn = do_w00t(&sb, &mut sb_vm, logd_port, 0x600);
    let mut log_msg = [0u8; 64];
    let log_b = crate::xpc::XpcReplyBuilder::new_simple(&mut log_msg, 0).unwrap();
    let log_len = log_b.finish().unwrap();
    write_u32(&mut log_msg, 0, 0x0013);
    write_u32(&mut log_msg, 8, logd_conn);
    write_u32(&mut log_msg, 12, 0);
    write_u32(&mut log_msg, 20, 0x1000_0000);
    sb_vm.mem[0x800..0x800 + log_len].copy_from_slice(&log_msg[..log_len]);
    assert_eq!(
        hub.try_route_send_with_mode(&sb, 0x800, log_len, &[], None, true),
        Some(0)
    );
    assert_eq!(hub.native_logd().messages_received(), 1);

    // 2. timed: lookup + w00t + TMGetReferenceTime
    let timed_port = lookup_service(
        &sb,
        &mut sb_vm,
        sb_to_launchd,
        0x4000_0324,
        "com.apple.timed.xpc",
        0x900,
    );
    let timed_conn = do_w00t(&sb, &mut sb_vm, timed_port, 0xb00);
    let timed_reply_p = sb.ports.construct(0).unwrap();
    let mut tbuf = [0u8; 256];
    let mut tb = crate::xpc::XpcReplyBuilder::new_simple(&mut tbuf, timed_reply_p).unwrap();
    tb.put_string(b"TMCommand", b"TMGetReferenceTime").unwrap();
    let tlen = tb.finish().unwrap();
    write_u32(&mut tbuf, 0, 0x1513);
    write_u32(&mut tbuf, 8, timed_conn);
    write_u32(&mut tbuf, 12, timed_reply_p);
    write_u32(&mut tbuf, 20, 0x1000_0000);
    sb_vm.mem[0xd00..0xd00 + tlen].copy_from_slice(&tbuf[..tlen]);
    assert_eq!(
        hub.try_route_send_with_mode(&sb, 0xd00, tlen, &[], None, true),
        Some(0)
    );
    let timed_reply = sb
        .vpm_inbox
        .pop_matching(&sb.ports, timed_reply_p)
        .expect("timed reply");
    let timed_root = crate::xpc::XpcDecoder::parse_root(&timed_reply.bytes[24..]).unwrap();
    assert!(crate::xpc::XpcDecoder::dictionary_get(timed_root, b"TMCurrentTime").is_some());

    // 3. notifyd via 0x4000_00cf (bootstrap_look_up): cross-VPM common port delivery
    let sb_notify = lookup_service(
        &sb,
        &mut sb_vm,
        sb_to_launchd,
        0x4000_00cf,
        "com.apple.system.notification_center",
        0x1000,
    );
    let app_notify = lookup_service(
        &app,
        &mut app_vm,
        app_to_launchd,
        0x4000_00cf,
        "com.apple.system.notification_center",
        0x400,
    );

    // sb requests common port (1025)
    let cp_reply = sb.ports.construct(0).unwrap();
    write_u32(&mut sb_vm.mem, 0x1200, 0x1513);
    write_u32(&mut sb_vm.mem, 0x1204, 24);
    write_u32(&mut sb_vm.mem, 0x1208, sb_notify);
    write_u32(&mut sb_vm.mem, 0x120c, cp_reply);
    write_u32(&mut sb_vm.mem, 0x1214, 1025);
    assert_eq!(hub.try_route_send_with_mode(&sb, 0x1200, 24, &[], None, true), Some(0));
    let cp_msg = sb.vpm_inbox.pop_matching(&sb.ports, cp_reply).unwrap();
    let sb_common_port = read_u32(&cp_msg.bytes, 28);
    assert!(sb.ports.has_receive(sb_common_port));

    // sb registers token 11 for "com.test.ping" (1026)
    let name = b"com.test.ping\0\0\0"; // 16 bytes aligned
    let reg_len = 32 + 8 + name.len() + 4;
    write_u32(&mut sb_vm.mem, 0x1300, 0x0013);
    write_u32(&mut sb_vm.mem, 0x1304, reg_len as u32);
    write_u32(&mut sb_vm.mem, 0x1308, sb_notify);
    write_u32(&mut sb_vm.mem, 0x1314, 1026);
    sb_vm.mem[0x1318..0x1320].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
    write_u32(&mut sb_vm.mem, 0x1320, 0);
    write_u32(&mut sb_vm.mem, 0x1324, 14);
    sb_vm.mem[0x1328..0x1328 + name.len()].copy_from_slice(name);
    write_u32(&mut sb_vm.mem, 0x1328 + name.len(), 11);
    assert_eq!(
        hub.try_route_send_with_mode(&sb, 0x1300, reg_len, &[], None, true),
        Some(0)
    );

    // app posts "com.test.ping" (1010) -> sb receives Mach msg with msgh_id=11 on sb_common_port!
    let post_len = 32 + 8 + name.len() + 4;
    write_u32(&mut app_vm.mem, 0x700, 0x0013);
    write_u32(&mut app_vm.mem, 0x704, post_len as u32);
    write_u32(&mut app_vm.mem, 0x708, app_notify);
    write_u32(&mut app_vm.mem, 0x714, 1010);
    app_vm.mem[0x718..0x720].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
    write_u32(&mut app_vm.mem, 0x720, 0);
    write_u32(&mut app_vm.mem, 0x724, 14);
    app_vm.mem[0x728..0x728 + name.len()].copy_from_slice(name);
    write_u32(&mut app_vm.mem, 0x728 + name.len(), 0);
    assert_eq!(
        hub.try_route_send_with_mode(&app, 0x700, post_len, &[], None, true),
        Some(0)
    );
    let delivered = sb
        .vpm_inbox
        .pop_matching(&sb.ports, sb_common_port)
        .expect("sb must receive cross-VPM notify_post wakeup");
    assert_eq!(read_u32(&delivered.bytes, 20), 11);

    // launchd must never have been woken for any of these native lookups!
    assert!(launchd
        .vpm_inbox
        .pop_matching(&launchd.ports, launchd_recv)
        .is_none());
}

fn release_send(process: &Process, port: u32, mod_refs: bool) {
    let mut frame = TrapFrame {
        number: if mod_refs { -19 } else { -18 },
        arguments: [IdentityPort::Task.as_u64(), u64::from(port), 0, u64::MAX, 0, 0, 0, 0],
        ..Default::default()
    };
    assert!(process.dispatch(&mut frame));
    assert_eq!(frame.result[0], 0);
}

#[test]
fn no_senders_waits_for_last_peer_and_ignores_send_once() {
    let hub = Arc::new(MachHub::new());
    let (mut a, mut b, mut c) = (FakeVm::new(), FakeVm::new(), FakeVm::new());
    let owner = make_virtual_process(2011, hub.clone(), &mut a);
    let first = make_virtual_process(2012, hub.clone(), &mut b);
    let last = make_virtual_process(2013, hub.clone(), &mut c);
    let port = owner.ports.construct(0).unwrap();
    let notify = owner.ports.construct(0).unwrap();
    assert_eq!(owner.ports.insert_send(port, true), 0);
    let gid = hub.export_port_for_spawn(&owner, port).unwrap();
    let send1 = hub.import_port_from_spawn(&first, gid).unwrap();
    let send2 = hub.import_port_from_spawn(&last, gid).unwrap();
    assert_eq!(hub.import_port_from_spawn(&last, gid), Some(send2));
    {
        let mut state = hub.inner.lock().unwrap();
        hub.translate_port_right_locked(&mut state, &owner, &first, port, MACH_MSG_TYPE_MAKE_SEND_ONCE)
            .unwrap();
    }
    let request = crate::darwin::xpc::request_notification_sim;
    assert_eq!(request(&owner, port, 70, 0, notify, 21), Ok(0));
    release_send(&owner, port, false);
    release_send(&first, send1, true);
    release_send(&last, send2, false);
    assert!(hub.has_senders(&owner, port));
    assert!(owner.vpm_inbox.is_empty());
    release_send(&last, send2, false);
    assert!(!hub.has_senders(&owner, port));
    let msg = owner.vpm_inbox.pop_matching(&owner.ports, notify).unwrap();
    assert_eq!(msg.sender_pid, 0);
    assert_eq!(msg.bytes.len(), 36);
    assert_eq!(read_u32(&msg.bytes, 20), 70);
    assert_eq!(read_u32(&msg.bytes, 32), 1);
    assert_eq!(owner.ports.notification_info(port), None);
    assert_eq!(owner.ports.insert_send(port, true), 0);
    release_send(&owner, port, true);
    assert!(owner.vpm_inbox.is_empty());
}

#[test]
fn no_senders_honors_sync_cancellation_and_client_exit() {
    let hub = Arc::new(MachHub::new());
    let (mut a, mut b) = (FakeVm::new(), FakeVm::new());
    let owner = make_virtual_process(2021, hub.clone(), &mut a);
    let client = make_virtual_process(2022, hub.clone(), &mut b);
    let port = owner.ports.construct(0).unwrap();
    let notify = owner.ports.construct(0).unwrap();
    let request = crate::darwin::xpc::request_notification_sim;
    assert_eq!(request(&owner, port, 70, 1, notify, 21), Ok(0));
    assert!(owner.vpm_inbox.is_empty());
    assert_ne!(request(&owner, port, 70, 0, 0, 21).unwrap(), 0);
    assert_eq!(owner.ports.insert_send(port, true), 0);
    release_send(&owner, port, true);
    assert!(owner.vpm_inbox.is_empty());
    assert_eq!(request(&owner, port, 70, 1, notify, 21), Ok(0));
    assert!(owner.vpm_inbox.pop_matching(&owner.ports, notify).is_some());
    let gid = hub.export_port_for_spawn(&owner, port).unwrap();
    hub.import_port_from_spawn(&client, gid).unwrap();
    assert_eq!(request(&owner, port, 70, 0, notify, 21), Ok(0));
    assert!(owner.vpm_inbox.is_empty());
    hub.unregister_process(client.pid);
    assert!(owner.vpm_inbox.pop_matching(&owner.ports, notify).is_some());
}

#[test]
fn parked_service_interrupts_async_nsxpc_and_replies_to_mig() {
    let hub = Arc::new(MachHub::new());
    let mut launchd_vm = FakeVm::new();
    let mut client_vm = FakeVm::new();
    let launchd = make_virtual_process(1, hub.clone(), &mut launchd_vm);
    let client = make_virtual_process(49, hub.clone(), &mut client_vm);

    let _launchd_recv = hub
        .check_in_service(&launchd, "com.apple.xpc.launchd.parked_nsxpc_test")
        .expect("launchd check_in");
    let to_launchd = hub
        .lookup_service(&client, "com.apple.xpc.launchd.parked_nsxpc_test")
        .expect("client->launchd");

    // 1. Lookup a parked service (`com.apple.uiintelligencesupport.agent`).
    let lookup_reply = client.ports.construct(0).unwrap();
    let mut req_buf = [0u8; 256];
    let mut lb = crate::xpc::XpcReplyBuilder::new_simple(&mut req_buf, lookup_reply).unwrap();
    lb.put_string(b"name", b"com.apple.uiintelligencesupport.agent")
        .unwrap();
    lb.put_uint64(b"routine", 207).unwrap();
    let req_len = lb.finish().unwrap();
    write_u32(&mut req_buf, 0, 0x1513);
    write_u32(&mut req_buf, 8, to_launchd);
    write_u32(&mut req_buf, 12, lookup_reply);
    write_u32(&mut req_buf, 20, 0x4000_0324);
    client_vm.mem[0x200..0x200 + req_len].copy_from_slice(&req_buf[..req_len]);
    assert_eq!(
        hub.try_route_send_with_mode(&client, 0x200, req_len, &[], None, true),
        Some(0)
    );
    let reply = client
        .vpm_inbox
        .pop_matching(&client.ports, lookup_reply)
        .unwrap();
    let parked_svc = read_u32(&reply.bytes, 28);
    assert_ne!(parked_svc, 0);

    // 2. Perform `w00t` handshake with conn_port (desc 0) + client_event_recv (desc 1).
    let conn_port = client.ports.construct(0x10).unwrap();
    let client_event_recv = client.ports.construct(0).unwrap();
    let w00t_addr = 0x500usize;
    write_u32(&mut client_vm.mem, w00t_addr, 0x8000_0013);
    write_u32(&mut client_vm.mem, w00t_addr + 4, 52);
    write_u32(&mut client_vm.mem, w00t_addr + 8, parked_svc);
    write_u32(&mut client_vm.mem, w00t_addr + 20, 0x7730_3074);
    write_u32(&mut client_vm.mem, w00t_addr + 24, 2);
    write_u32(&mut client_vm.mem, w00t_addr + 28, conn_port);
    client_vm.mem[w00t_addr + 38] = MACH_MSG_TYPE_MOVE_RECEIVE as u8;
    client_vm.mem[w00t_addr + 39] = MACH_MSG_PORT_DESCRIPTOR;
    write_u32(&mut client_vm.mem, w00t_addr + 40, client_event_recv);
    client_vm.mem[w00t_addr + 50] = MACH_MSG_TYPE_MAKE_SEND as u8;
    client_vm.mem[w00t_addr + 51] = MACH_MSG_PORT_DESCRIPTOR;
    assert_eq!(
        hub.try_route_send_with_mode(&client, w00t_addr as u64, 52, &[], None, true),
        Some(0)
    );

    // 3. Send async NSXPC message (`reply_port == 0`, contains `proxynum`) -> must trigger
    //    `MACH_NOTIFY_NO_SENDERS` (70) on `client_event_recv`.
    let mut nsxpc_buf = [0u8; 128];
    let mut nb = crate::xpc::XpcReplyBuilder::new_simple(&mut nsxpc_buf, 0).unwrap();
    nb.put_uint64(b"f", 0x21).unwrap();
    nb.put_uint64(b"proxynum", 1).unwrap();
    nb.put_uint64(b"sequence", 1).unwrap();
    let nsxpc_len = nb.finish().unwrap();
    write_u32(&mut nsxpc_buf, 0, 0x0013);
    write_u32(&mut nsxpc_buf, 8, conn_port);
    write_u32(&mut nsxpc_buf, 12, 0);
    write_u32(&mut nsxpc_buf, 20, 0x1000_0000);
    client_vm.mem[0x700..0x700 + nsxpc_len].copy_from_slice(&nsxpc_buf[..nsxpc_len]);
    assert_eq!(
        hub.try_route_send_with_mode(&client, 0x700, nsxpc_len, &[], None, true),
        Some(0)
    );
    let ev_msg = client
        .vpm_inbox
        .pop_matching(&client.ports, client_event_recv)
        .expect("async NSXPC on parked service must deliver MACH_NOTIFY_NO_SENDERS");
    assert_eq!(read_u32(&ev_msg.bytes, 20), 70);

    // 4. Send sync MIG request (`msg_id = 1234`, `reply_port != 0`) -> must return 36-byte MIG error.
    let mig_reply_port = client.ports.construct(0).unwrap();
    let mig_addr = 0x900usize;
    write_u32(&mut client_vm.mem, mig_addr, 0x1513);
    write_u32(&mut client_vm.mem, mig_addr + 4, 24);
    write_u32(&mut client_vm.mem, mig_addr + 8, parked_svc);
    write_u32(&mut client_vm.mem, mig_addr + 12, mig_reply_port);
    write_u32(&mut client_vm.mem, mig_addr + 20, 1234);
    assert_eq!(
        hub.try_route_send_with_mode(&client, mig_addr as u64, 24, &[], None, true),
        Some(0)
    );
    let mig_reply = client
        .vpm_inbox
        .pop_matching(&client.ports, mig_reply_port)
        .expect("MIG request on parked service must receive MIG error reply");
    assert_eq!(mig_reply.bytes.len(), 36);
    assert_eq!(read_u32(&mig_reply.bytes, 20), 1334);
    assert_eq!(read_u32(&mig_reply.bytes, 32), 5);
}

#[test]
fn promoted_service_matches_xpcproxy_arg_token() {
    use std::ffi::CString;

    super::state::record_promoted_fg_service("com.apple.xpc.amsaccountsd");
    let matched = CString::new("com.apple.amsaccountsd").unwrap();
    let unrelated = CString::new("com.apple.unrelatedd").unwrap();
    let xpcproxy = CString::new("/usr/libexec/xpcproxy").unwrap();
    unsafe {
        assert!(hm_vpm_is_service_promoted(matched.as_ptr(), xpcproxy.as_ptr()));
        assert!(!hm_vpm_is_service_promoted(unrelated.as_ptr(), xpcproxy.as_ptr()));
    }
}
