mod machport;
mod workloop;

use super::*;
use std::ffi::c_void;

const BASE: u64 = 0x1000;

struct Memory(Vec<u8>);

unsafe extern "C" fn copy_in(
    context: *const c_void,
    address: u64,
    output: *mut u8,
    size: usize,
) -> u32 {
    let memory = &*(context as *const Memory);
    let Ok(offset) = usize::try_from(address.wrapping_sub(BASE)) else {
        return EFAULT;
    };
    let Some(bytes) = memory.0.get(offset..offset.saturating_add(size)) else {
        return EFAULT;
    };
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), output, size);
    0
}

unsafe extern "C" fn copy_out(
    context: *const c_void,
    address: u64,
    input: *const u8,
    size: usize,
) -> u32 {
    let memory = &mut *(context as *mut Memory);
    let Ok(offset) = usize::try_from(address.wrapping_sub(BASE)) else {
        return EFAULT;
    };
    let Some(bytes) = memory.0.get_mut(offset..offset.saturating_add(size)) else {
        return EFAULT;
    };
    std::ptr::copy_nonoverlapping(input, bytes.as_mut_ptr(), size);
    0
}

fn process(memory: &mut Memory) -> Process {
    let mut process = Process::new(1, 0, 2);
    process.host_context = memory as *mut Memory as *const c_void;
    process.copy_in = Some(copy_in);
    process.copy_out = Some(copy_out);
    process
}

fn write_event(memory: &mut Memory, offset: usize, note: UserNote) {
    let event = &mut memory.0[offset..offset + KEVENT_QOS_SIZE];
    write_u64(event, 0, note.ident);
    event[8..10].copy_from_slice(&note.filter.to_le_bytes());
    event[10..12].copy_from_slice(&note.flags.to_le_bytes());
    write_u64(event, 16, note.udata);
    event[24..28].copy_from_slice(&note.fflags.to_le_bytes());
    write_u64(event, 32, note.data);
}

fn frame(changes: u64, nchanges: u64, events: u64, nevents: u64, flags: u64) -> TrapFrame {
    TrapFrame {
        number: 374,
        arguments: [
            -1i64 as u64,
            changes,
            nchanges,
            events,
            nevents,
            0,
            0,
            flags,
        ],
        ..Default::default()
    }
}

fn manager_note(flags: u16, fflags: u32) -> UserNote {
    UserNote {
        ident: 1,
        filter: EVFILT_USER,
        flags,
        fflags,
        data: 0,
        udata: !7,
    }
}

fn register_manager(process: &Process, memory: &mut Memory, flags: u16, fflags: u32) {
    let note = manager_note(flags, fflags);
    write_event(memory, 0, note);
    memory.0[12..16].copy_from_slice(&0x21ffu32.to_le_bytes());
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x23);
    assert!(process.dispatch(&mut trap));
    assert_eq!(trap.result, [0, 0]);
}

fn register_machport(
    process: &Process,
    memory: &mut Memory,
    workloop: u64,
    port: u32,
    flags: u16,
) -> TrapFrame {
    let mut note = manager_note(flags, 0);
    note.filter = EVFILT_MACHPORT;
    note.ident = port as u64;
    write_event(memory, 0, note);
    let mut trap = frame(BASE, 1, BASE + 0x100, 1, 0x403);
    trap.number = 375;
    trap.arguments[0] = workloop;
    assert!(process.dispatch(&mut trap));
    trap
}

fn send_local_message(process: &Process, memory: &mut Memory, port: u32, id: u32) -> u32 {
    for (index, value) in [0x13, 24, port, 0, 0, id].into_iter().enumerate() {
        memory.0[0x200 + index * 4..0x200 + index * 4 + 4]
            .copy_from_slice(&value.to_le_bytes());
    }
    let frame = TrapFrame {
        number: -47,
        arguments: [
            BASE + 0x200,
            0x4_0000_0011,
            (24 << 32) | 0x13,
            port as u64,
            (id as u64) << 32,
            0,
            0,
            0,
        ],
        ..Default::default()
    };
    crate::darwin::xpc::send_local(process, &frame, BASE + 0x200, 24)
}

