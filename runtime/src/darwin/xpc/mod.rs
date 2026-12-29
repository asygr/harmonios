#![allow(dead_code)]
//! Bounded local XPC transport for Darwin compatibility.
//! No allocation or blocking host locks on the synchronous trap path.
//! System services are resolved through `BootstrapNamespace` and `SystemService`.

use super::{Process, TrapFrame};
#[cfg(test)]
use crate::services::runningboard::RbsRequestKind;
use crate::services::system_service::MachOutOfLine;
#[cfg(test)]
use crate::services::CfprefsdService;
#[cfg(test)]
use crate::services::RunningBoardService;
#[cfg(test)]
use crate::xpc::Value;
use crate::mig::ids::MiscMachRoutine;
use crate::xpc::{XpcDecoder, XpcEncoder};
use std::cell::UnsafeCell;
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

mod local;
mod machport;
mod receive;
mod receive_sources;
mod state;
mod wire;
#[cfg(test)]
mod tests;

pub(crate) use local::{
    drop_alias_or_external_send_once, drop_self_send_once, drop_send_once,
    enqueue_kernel_notification, request_notification_sim,
};
#[allow(unused_imports)]
pub(super) use local::{
    send_local, send_local_unrouted, send_local_unrouted_with_auxiliary,
    send_local_with_auxiliary,
};
pub(super) use machport::{complete_machport_event_with_data, local_message_waiting};
#[allow(unused_imports)]
pub(super) use receive::{receive, receive_ready};
pub use receive_sources::PID1_DELIVER_TRACE_LEFT;
pub(super) use receive_sources::{
    post_scene_event, register_scene_port, scene_event_generations,
};
pub(crate) use state::State;
#[allow(unused_imports)]
pub(super) use wire::{bootstrap_lookup_name, send, send_unrouted};
pub(crate) use wire::{put, word};
#[cfg(test)]
pub(crate) use wire::{dictionary_get, integer, padded, preferences_read, rbs_message, value};

const INVALID_DATA: u32 = 0x10000002;
const SEND_INVALID_DEST: u32 = 0x10000003;
const SEND_TIMED_OUT: u32 = 0x10000004;
const RCV_TOO_LARGE: u32 = 0x10004004;
const RCV_INVALID_DATA: u32 = 0x10004008;
const RCV_BODY_VM_SPACE: u32 = 0x1000400c | 0x1000;
const RCV_LARGE: u64 = 0x4;
const RCV_LARGE_IDENTITY: u64 = 0x8;
const RCV_STACK: u64 = 0x2000;
const GUEST_PAGE_SIZE: u64 = 0x4000;
const BOOTSTRAP_REGISTER_PIPE_REQUEST: u32 = MiscMachRoutine::BootstrapRegisterPipe.raw();
const BOOTSTRAP_CHECK_IN_PIPE_REQUEST: u32 = MiscMachRoutine::BootstrapCheckInPipe.raw();
const BOOTSTRAP_LOOKUP_PIPE_REQUEST: u32 = MiscMachRoutine::BootstrapLookupPipe.raw();
const DOMAIN_LOOKUP_PIPE_REQUEST: u32 = MiscMachRoutine::DomainLookupPipe.raw();
const DOMAIN_LOOKUP_ENDPOINT_PIPE_REQUEST: u32 = MiscMachRoutine::DomainLookupEndpointPipe.raw();
const DOMAIN_CHECK_IN_PIPE_REQUEST: u32 = MiscMachRoutine::DomainCheckInPipe.raw();
const BOOTSTRAP_USER_SESSIONS_REQUEST: u32 = MiscMachRoutine::BootstrapUserSessions.raw();
const XPC_PIPE_REPLY: u32 = MiscMachRoutine::XpcPipeReply.raw();
const REPLY_CAPACITY: usize = 32;
// QuartzCore's DisplayInfo MIG reply has a 1096-byte maximum body.
const MACH_SERVICE_REPLY_CAPACITY: usize = 1096;
pub(crate) const LOCAL_MESSAGE_CAPACITY: usize = 64;
// iOS 27 `UIStatusBarServer` MIG messages carry a 4,184-byte `UIStatusBarData`
// payload (4,216–4,252 bytes total), which exceeded the old 4,096-byte cap.
const LOCAL_MESSAGE_BODY_CAPACITY: usize = 6144;
const MAX_TRAILER_SIZE: usize = 68;
const LOCAL_MESSAGE_BYTES: usize = LOCAL_MESSAGE_BODY_CAPACITY + MAX_TRAILER_SIZE;

/// Zero-allocation bounded stack buffer for logging on the trap hot-path.
pub(crate) struct FixedWriter<const N: usize> {
    buf: [u8; N],
    len: usize,
}

/// One-line guest-stderr diagnostic used by trap-path witnesses.
pub(crate) fn console_line(process: &Process, line: std::fmt::Arguments<'_>) {
    let mut writer = FixedWriter::<256>::new();
    let _ = std::io::Write::write_fmt(&mut writer, line);
    if let Ok(msg) = std::str::from_utf8(writer.as_bytes()) {
        let lvl = if msg.contains("ERROR")
            || msg.contains("error")
            || msg.contains("FAIL")
            || msg.contains("SIG")
            || msg.contains("fault")
        {
            crate::services::logd::LogLevel::Error
        } else {
            crate::services::logd::LogLevel::Default
        };
        crate::services::logd::record(process.pid, lvl, "", "runtime", msg);
    }
    if let Some(console) = process.console {
        let _ = std::io::Write::write_all(&mut writer, b"\n");
        unsafe {
            console(
                process.host_context,
                2,
                writer.as_bytes().as_ptr(),
                writer.as_bytes().len(),
            );
        }
    }
}

impl<const N: usize> FixedWriter<N> {
    pub(crate) fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Write for FixedWriter<N> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let remaining = self.buf.len().saturating_sub(self.len);
        let to_copy = data.len().min(remaining);
        self.buf[self.len..self.len + to_copy].copy_from_slice(&data[..to_copy]);
        self.len += to_copy;
        Ok(to_copy)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

