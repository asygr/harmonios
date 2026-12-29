use super::*;
use super::receive::{receive_once, should_unblock_local_only_sync_reply_wait};
use super::receive_sources::{
    encode_trailer, encode_trailer_explicit, receive_local_once, receive_scene_once,
    receive_timer_once, receive_vpm_once, requested_trailer, SCENE_EVENT_ID,
};
use super::state::ReplySender;
use super::wire::{bootstrap_service_reply, rbs_unavailable_reply, unavailable_reply};
use std::ffi::c_void;
use std::sync::atomic::AtomicU64;

mod receive;
mod wire_services;

fn number(n: u64) -> Vec<u8> {
    let mut bytes = 0x3000u32.to_le_bytes().to_vec();
    bytes.extend(n.to_le_bytes());
    bytes
}

fn text(s: &str) -> Vec<u8> {
    let mut bytes = 0x9000u32.to_le_bytes().to_vec();
    bytes.extend((s.len() as u32 + 1).to_le_bytes());
    bytes.extend(s.as_bytes());
    bytes.push(0);
    bytes.resize(padded(bytes.len()).unwrap(), 0);
    bytes
}

fn hex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2));
    (0..s.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&s[at..at + 2], 16).unwrap())
        .collect()
}

fn container(kind: u32, count: u32, content: Vec<u8>) -> Vec<u8> {
    let mut bytes = kind.to_le_bytes().to_vec();
    bytes.extend((content.len() as u32 + 4).to_le_bytes());
    bytes.extend(count.to_le_bytes());
    bytes.extend(content);
    bytes
}

fn dict(fields: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut content = Vec::new();
    for (name, value) in fields {
        content.extend(name.as_bytes());
        content.push(0);
        content.resize(padded(content.len()).unwrap(), 0);
        content.extend(value);
    }
    container(0xf000, fields.len() as u32, content)
}

fn batch(operation: u64) -> Vec<u8> {
    let read = dict(&[
        ("CFPreferencesOperation", number(operation)),
        ("CFPreferencesDomain", text("app.test")),
    ]);
    let array = container(0xe000, 2, [read, 0x1000u32.to_le_bytes().to_vec()].concat());
    let mut bytes = [0x4058_5043u32.to_le_bytes(), 5u32.to_le_bytes()].concat();
    bytes.extend(dict(&[
        ("CFPreferencesOperation", number(5)),
        ("CFPreferencesMessages", array),
    ]));
    bytes
}

unsafe extern "C" fn read(
    context: *const c_void,
    address: u64,
    out: *mut u8,
    size: usize,
) -> u32 {
    let bytes = &*(context as *const [u8; 8192]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(part) = bytes.get(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(part.as_ptr(), out, size);
    0
}

unsafe extern "C" fn write(
    context: *const c_void,
    address: u64,
    data: *const u8,
    size: usize,
) -> u32 {
    let bytes = &mut *(context as *mut [u8; 8192]);
    let Some(end) = (address as usize).checked_add(size) else {
        return 14;
    };
    let Some(part) = bytes.get_mut(address as usize..end) else {
        return 14;
    };
    std::ptr::copy_nonoverlapping(data, part.as_mut_ptr(), size);
    0
}

fn vector(
    memory: &mut [u8; 8192],
    remote: u32,
    local: u32,
    id: u32,
    bits: u32,
    body: &[u8],
) -> TrapFrame {
    let size = 24 + body.len();
    memory[..48].fill(0);
    memory[..8].copy_from_slice(&256u64.to_le_bytes());
    put(memory, 16, size as u32);
    for (index, value) in [bits, size as u32, remote, local, 0, id]
        .into_iter()
        .enumerate()
    {
        put(memory, 256 + index * 4, value);
    }
    memory[280..280 + body.len()].copy_from_slice(body);
    TrapFrame {
        number: -47,
        arguments: [
            0,
            0x5_0000_0001,
            (2 << 32) | u64::from(bits),
            u64::from(remote) | (u64::from(local) << 32),
            u64::from(id) << 32,
            0,
            0,
            0,
        ],
        ..Default::default()
    }
}

