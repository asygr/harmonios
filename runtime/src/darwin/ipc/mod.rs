//! Synchronous messages to compatibility-kernel objects. This is not a daemon
//! registry: unknown RPCs remain unsupported until their object semantics exist.
use super::abi::{
    IdentityPort, KernReturn, MachMsgReturn, MigReturn, Syscall, MPO_INSERT_SEND_RIGHT,
};
use super::{Process, TrapFrame};
use crate::mig::ids::{
    BootstrapStatus, ClockRoutine, HostRoutine, IOKitRoutine, MachPortRoutine, MachVmRoutine,
    MachVoucherRoutine, MemoryEntryRoutine, MiscMachRoutine, TaskRoutine, ThreadActRoutine,
    VmMapRoutine,
};
use crate::mig::{MigEncoder, PortDisposition, NDR};


mod message;
mod message2;
mod vector;
#[cfg(test)]
mod tests;

pub(super) use message::message;
pub(super) use message2::message2;
fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn quad(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn service_port(process: &Process, port: &std::sync::atomic::AtomicU32) -> Option<u32> {
    let mut existing = port.load(std::sync::atomic::Ordering::Acquire);
    if existing != 0 && process.ports.has_receive(existing) {
        if process.ports.has_send(existing) || process.ports.acquire_send(existing) {
            return Some(existing);
        }
        return None;
    }
    let candidate = process.ports.construct(MPO_INSERT_SEND_RIGHT).ok()?;
    // A local service keeps one send reference for its own dispatch while the
    // MOVE_SEND descriptor gives the guest a separate user reference. Without
    // the service-owned ref, a normal guest deallocation would make later
    // synchronous calls appear to target a dead service.
    if !process.ports.acquire_send(candidate) {
        process.ports.discard_unpublished(candidate);
        return None;
    }
    loop {
        match port.compare_exchange(
            existing,
            candidate,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        ) {
            Ok(_) => return Some(candidate),
            Err(current) => {
                if current != 0 && process.ports.has_receive(current) {
                    process.ports.discard_unpublished(candidate);
                    if process.ports.has_send(current) || process.ports.acquire_send(current) {
                        return Some(current);
                    }
                    return None;
                }
                existing = current;
            }
        }
    }
}

pub(crate) fn bootstrap_service(process: &Process) -> Option<u32> {
    let existing = process
        .bootstrap_port
        .load(std::sync::atomic::Ordering::Acquire);
    if existing != 0
        && !process.ports.has_receive(existing)
        && process.ports.has_send(existing)
        && process.ports.acquire_send(existing)
    {
        return Some(existing);
    }
    service_port(process, &process.bootstrap_port)
}

pub(crate) fn clock_service(process: &Process) -> Option<u32> {
    service_port(process, &process.clock_port)
}

pub(crate) fn io_main_service(process: &Process) -> Option<u32> {
    service_port(process, &process.io_main_port)
}

pub(crate) fn io_registry_service(process: &Process) -> Option<u32> {
    service_port(process, &process.io_registry_port)
}

pub(crate) fn io_display_service(process: &Process) -> Option<u32> {
    service_port(process, &process.io_display_service_port)
}

fn write_value(reply: &mut [u8], at: usize, value: u32) {
    reply[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

const MACH64_MSG_VECTOR: u64 = 0x1_0000_0000;
const MACH64_SEND_KOBJECT_CALL: u64 = 0x2_0000_0000;
const MACH64_SEND_MQ_CALL: u64 = 0x4_0000_0000;
const MACH_SEND_MSG: u64 = 0x1;
const MACH_RCV_MSG: u64 = 0x2;
