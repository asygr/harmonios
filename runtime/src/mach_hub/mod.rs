//! Virtual Process Model (VPM) cross-process Mach IPC hub.
//!
//! All logical Darwin `Process`es running on threads inside the same host OS
//! process share a `MachHub` that owns:
//!   1. Global Mach port objects (`GlobalPortId`) with single-owner receive
//!      rights and multi-holder send / send-once rights.
//!   2. The shared `launchd` bootstrap service registry (`bootstrap_check_in`
//!      and `bootstrap_look_up`) with optional on-demand daemon activation.
//!   3. Zero-copy in-memory `mach_msg` / `mach_msg2` routing with full XNU
//!      header swap, port-right translation (`MOVE_RECEIVE`, `MAKE_SEND`,
//!      `COPY_SEND`, `MOVE_SEND`, `MAKE_SEND_ONCE`, `MOVE_SEND_ONCE`), OOL
//!      memory / OOL port-array descriptors, audit trailers, and both
//!      `mach_msg` + `kevent(EVFILT_MACHPORT)` wakeups.


mod inbox;
mod lifecycle;
mod memory_entry;
mod port_transfer;
#[cfg(unix)]
mod relay;
mod report;
mod route;
mod route_parked;
#[cfg(unix)]
mod route_remote;
mod semaphore;
mod services;
mod state;
#[cfg(test)]
use crate::darwin::abi::IdentityPort;
#[cfg(test)]
use crate::darwin::Process;
#[cfg(test)]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::Arc;
#[cfg(test)]
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

pub use inbox::{DeliveredMessage, DeliveredOolSegment, GlobalPortId, ProcessInbox};
pub use memory_entry::MemoryEntryInfo;
#[cfg(unix)]
pub use relay::{
    hub_sock_path, ipc_transport, set_hub_sock_path, set_ipc_transport, start_ipc_poll_pump,
};
pub(crate) use report::{
    format_launchctl_list, format_launchd_cache_report, format_launchd_domain_print,
    format_launchd_service_print, format_launchd_xsc_report, format_ports_report,
    format_services_report, format_storms_report, lookup_service_info, resolve_port_for_pid,
    resolve_service_pid, launchd_hub_stats,
};
pub use semaphore::SharedSemaphore;
pub use state::{
    hm_mach_hub_lock_holder, hm_vpm_is_service_promoted, set_native_tier1_interception, MachHub,
    OnDemandExecSpawner, OnDemandSpawner,
};

// Mach message header & descriptor constants (XNU osfmk/mach/message.h, LP64)
const MACH_MSGH_BITS_COMPLEX: u32 = 0x8000_0000;
const MACH_MSG_TYPE_MOVE_RECEIVE: u32 = 16;
const MACH_MSG_TYPE_MOVE_SEND: u32 = 17;
const MACH_MSG_TYPE_MOVE_SEND_ONCE: u32 = 18;
const MACH_MSG_TYPE_COPY_SEND: u32 = 19;
const MACH_MSG_TYPE_MAKE_SEND: u32 = 20;
const MACH_MSG_TYPE_MAKE_SEND_ONCE: u32 = 21;
const MACH_MSG_TYPE_DISPOSE_RECEIVE: u32 = 24;
const MACH_MSG_TYPE_DISPOSE_SEND: u32 = 25;
const MACH_MSG_TYPE_DISPOSE_SEND_ONCE: u32 = 26;
const MACH_PORT_TYPE_DEAD_NAME: u32 = 1 << 20;

fn copyin_result_disposition(disp: u32) -> Option<u32> {
    match disp {
        0 => Some(0),
        MACH_MSG_TYPE_MOVE_RECEIVE => Some(MACH_MSG_TYPE_MOVE_RECEIVE),
        MACH_MSG_TYPE_MOVE_SEND | MACH_MSG_TYPE_COPY_SEND | MACH_MSG_TYPE_MAKE_SEND => {
            Some(MACH_MSG_TYPE_MOVE_SEND)
        }
        MACH_MSG_TYPE_MOVE_SEND_ONCE | MACH_MSG_TYPE_MAKE_SEND_ONCE => {
            Some(MACH_MSG_TYPE_MOVE_SEND_ONCE)
        }
        MACH_MSG_TYPE_DISPOSE_RECEIVE
        | MACH_MSG_TYPE_DISPOSE_SEND
        | MACH_MSG_TYPE_DISPOSE_SEND_ONCE => Some(0),
        _ => None,
    }
}

const MACH_MSG_PORT_DESCRIPTOR: u8 = 0;
const MACH_MSG_OOL_DESCRIPTOR: u8 = 1;
const MACH_MSG_OOL_PORTS_DESCRIPTOR: u8 = 2;
const MACH_MSG_OOL_VOLATILE_DESCRIPTOR: u8 = 3;
const MACH_MSG_GUARDED_PORT_DESCRIPTOR: u8 = 4;

const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_INVALID_DATA: u32 = 0x1000_0002;
const MACH_SEND_INVALID_RIGHT: u32 = 0x1000_000a;
const MAX_VPM_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_VPM_OOL_BYTES: usize = 64 * 1024 * 1024;

#[inline]
fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap_or([0; 4]))
}

#[inline]
fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap_or([0; 8]))
}

#[inline]
fn write_u32(bytes: &mut [u8], at: usize, val: u32) {
    if at + 4 <= bytes.len() {
        bytes[at..at + 4].copy_from_slice(&val.to_le_bytes());
    }
}

#[inline]
fn write_u64(bytes: &mut [u8], at: usize, val: u64) {
    if at + 8 <= bytes.len() {
        bytes[at..at + 8].copy_from_slice(&val.to_le_bytes());
    }
}

