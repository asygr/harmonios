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

#[derive(Clone, Copy, Default)]
enum ReplySender {
    #[default]
    LocalProcess,
    // The compatibility kernel owns the guest's bootstrap namespace.
    Bootstrap,
    Kernel,
}

#[derive(Clone, Copy)]
struct PendingReply {
    bytes: [u8; MACH_SERVICE_REPLY_CAPACITY + MAX_TRAILER_SIZE],
    length: usize,
    port: u32,
    sender: ReplySender,
    out_of_line: Option<MachOutOfLine>,
}

impl Default for PendingReply {
    fn default() -> Self {
        Self {
            bytes: [0; MACH_SERVICE_REPLY_CAPACITY + MAX_TRAILER_SIZE],
            length: 0,
            port: 0,
            sender: ReplySender::LocalProcess,
            out_of_line: None,
        }
    }
}

// Ordinary local Mach messages (not XPC replies) have a separate FIFO. They
// share the bounded transport claim and notification epoch so a sender on one
// guest thread can wake a RunLoop receive on another without host allocation.
#[derive(Clone, Copy)]
struct LocalMessage {
    bytes: [u8; LOCAL_MESSAGE_BYTES],
    length: usize,
    port: u32,
    auxiliary: [u8; 128],
    auxiliary_length: usize,
    sender: ReplySender,
}

impl Default for LocalMessage {
    fn default() -> Self {
        Self {
            bytes: [0; LOCAL_MESSAGE_BYTES],
            length: 0,
            port: 0,
            auxiliary: [0; 128],
            auxiliary_length: 0,
            sender: ReplySender::LocalProcess,
        }
    }
}

struct Buffers {
    request: [u8; 4096],
    replies: [PendingReply; REPLY_CAPACITY],
    reply_count: usize,
    local_messages: [LocalMessage; LOCAL_MESSAGE_CAPACITY],
    local_head: usize,
    local_message_count: usize,
    connections: [u32; 64],
    /// The launchd-pipe endpoint handed to the guest after the "w00t"
    /// registration. Modern (launchd-managed) bootstrap lookups arrive here.
    pipe_port: u32,
}

fn current_thread_token() -> u64 {
    // Use pthread_self() directly (signal-handler safe, zero TLS lock/alloc).
    // Bit 0 ensures the token is always non-zero.
    #[cfg(unix)]
    {
        extern "C" {
            fn pthread_self() -> usize;
        }
        (unsafe { pthread_self() } as u64) | 1
    }
    #[cfg(not(unix))]
    {
        static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);
        thread_local! {
            static TOKEN: u64 = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        }
        TOKEN.with(|t| *t)
    }
}

pub(crate) struct State {
    owner_tid: AtomicU64,
    waiters: AtomicU32,
    lock_mu: Mutex<()>,
    lock_cv: Condvar,
    scene_port: AtomicU32,
    scene_sent: AtomicU64,
    scene_received: AtomicU64,
    buffers: UnsafeCell<Box<Buffers>>,
    pub(crate) ready: Condvar,
    pub(crate) epoch: Mutex<u64>,
}

impl Default for State {
    fn default() -> Self {
        // Heap-allocate Buffers directly via alloc_zeroed so Process::new never
        // places ~180 KB on a thread's stack (critical on 128 KB musl stacks).
        let layout = std::alloc::Layout::new::<Buffers>();
        let boxed = unsafe {
            let ptr = std::alloc::alloc_zeroed(layout) as *mut Buffers;
            if ptr.is_null() {
                std::alloc::handle_alloc_error(layout);
            }
            // Write valid default values for any non-all-zero fields (Option::None
            // with niche or enums) via raw pointers without materializing `&mut`
            // references over zeroed memory.
            let replies_ptr = std::ptr::addr_of_mut!((*ptr).replies).cast::<PendingReply>();
            for i in 0..REPLY_CAPACITY {
                std::ptr::write(replies_ptr.add(i), PendingReply::default());
            }
            let local_ptr = std::ptr::addr_of_mut!((*ptr).local_messages).cast::<LocalMessage>();
            for i in 0..LOCAL_MESSAGE_CAPACITY {
                std::ptr::write(local_ptr.add(i), LocalMessage::default());
            }
            Box::from_raw(ptr)
        };
        Self {
            owner_tid: AtomicU64::new(0),
            waiters: AtomicU32::new(0),
            lock_mu: Mutex::new(()),
            lock_cv: Condvar::new(),
            scene_port: AtomicU32::new(0),
            scene_sent: AtomicU64::new(0),
            scene_received: AtomicU64::new(0),
            ready: Condvar::new(),
            epoch: Mutex::new(0),
            buffers: UnsafeCell::new(boxed),
        }
    }
}

// Same-thread re-entrant access returns None (no deadlock), while concurrent
// sibling threads wait briefly instead of dropping XPC messages.
unsafe impl Sync for State {}
struct Claim<'a>(&'a State);
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.0.owner_tid.store(0, Ordering::SeqCst);
        if self.0.waiters.load(Ordering::SeqCst) > 0 {
            let _guard = self.0.lock_mu.lock().unwrap_or_else(|e| e.into_inner());
            self.0.lock_cv.notify_all();
        }
    }
}

impl State {
    pub(crate) fn notify(&self) {
        let mut epoch = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        *epoch = epoch.wrapping_add(1);
        self.ready.notify_all();
    }

    pub(super) fn notification_epoch(&self) -> u64 {
        *self.epoch.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn wait_for_notification(&self, observed: u64, timeout: Option<Duration>) -> u64 {
        let epoch = self.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if *epoch != observed {
            return *epoch;
        }
        let epoch = match timeout {
            Some(duration) => {
                self.ready
                    .wait_timeout(epoch, duration)
                    .unwrap_or_else(|e| e.into_inner())
                    .0
            }
            None => self.ready.wait(epoch).unwrap_or_else(|e| e.into_inner()),
        };
        *epoch
    }

    fn with<T>(&self, operation: impl FnOnce(&mut Buffers) -> T) -> Option<T> {
        let me = current_thread_token();
        match self
            .owner_tid
            .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {}
            Err(cur) if cur == me => return None,
            Err(_) => {
                self.waiters.fetch_add(1, Ordering::SeqCst);
                let mut guard = self.lock_mu.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    match self
                        .owner_tid
                        .compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst)
                    {
                        Ok(_) => break,
                        Err(cur) if cur == me => {
                            self.waiters.fetch_sub(1, Ordering::Release);
                            return None;
                        }
                        Err(_) => {
                            guard = self
                                .lock_cv
                                .wait_timeout(guard, Duration::from_millis(2))
                                .unwrap_or_else(|e| e.into_inner())
                                .0;
                        }
                    }
                }
                drop(guard);
                self.waiters.fetch_sub(1, Ordering::Release);
            }
        }
        let _claim = Claim(self);
        Some(operation(unsafe { &mut *self.buffers.get() }))
    }
}

impl Buffers {
    fn push_reply(
        &mut self,
        port: u32,
        sender: ReplySender,
        build: impl FnOnce(&mut [u8; 512]) -> usize,
    ) -> bool {
        self.push_mach_reply(port, sender, None, |bytes| {
            build(bytes.first_chunk_mut().unwrap())
        })
    }

    fn push_mach_reply(
        &mut self,
        port: u32,
        sender: ReplySender,
        out_of_line: Option<MachOutOfLine>,
        build: impl FnOnce(&mut [u8]) -> usize,
    ) -> bool {
        if self.reply_count == self.replies.len() {
            return false;
        }
        let reply = &mut self.replies[self.reply_count];
        reply.bytes.fill(0);
        reply.port = port;
        reply.sender = sender;
        reply.out_of_line = out_of_line;
        reply.length = build(&mut reply.bytes[..MACH_SERVICE_REPLY_CAPACITY]);
        self.reply_count += 1;
        true
    }

    fn remove_reply(&mut self, index: usize) {
        for position in index..self.reply_count - 1 {
            self.replies[position] = self.replies[position + 1];
        }
        self.reply_count -= 1;
        self.replies[self.reply_count] = PendingReply::default();
    }

    #[inline]
    fn local_slot_index(&self, logical_index: usize) -> usize {
        (self.local_head + logical_index) % LOCAL_MESSAGE_CAPACITY
    }

    #[inline]
    fn local_message_at(&self, logical_index: usize) -> &LocalMessage {
        &self.local_messages[self.local_slot_index(logical_index)]
    }

    #[inline]
    fn local_message_at_mut(&mut self, logical_index: usize) -> &mut LocalMessage {
        let phys = self.local_slot_index(logical_index);
        &mut self.local_messages[phys]
    }

    #[inline]
    fn local_push_slot(&mut self) -> Option<&mut LocalMessage> {
        if self.local_message_count == LOCAL_MESSAGE_CAPACITY {
            None
        } else {
            let phys = (self.local_head + self.local_message_count) % LOCAL_MESSAGE_CAPACITY;
            Some(&mut self.local_messages[phys])
        }
    }

    fn remove_local_message(&mut self, index: usize) {
        if index == 0 {
            self.local_messages[self.local_head] = LocalMessage::default();
            self.local_head = (self.local_head + 1) % LOCAL_MESSAGE_CAPACITY;
            self.local_message_count -= 1;
            return;
        }
        for position in index..self.local_message_count - 1 {
            let dst = self.local_slot_index(position);
            let src = self.local_slot_index(position + 1);
            self.local_messages[dst] = self.local_messages[src];
        }
        self.local_message_count -= 1;
        let last = self.local_slot_index(self.local_message_count);
        self.local_messages[last] = LocalMessage::default();
    }
}

#[inline]
pub(crate) fn word(bytes: &[u8], at: usize) -> Option<u32> {
    XpcDecoder::word(bytes, at)
}

#[inline]
pub(crate) fn put(bytes: &mut [u8], at: usize, value: u32) {
    XpcEncoder::put_word(bytes, at, value);
}

#[cfg(test)]
#[inline]
pub(crate) fn padded(size: usize) -> Option<usize> {
    XpcDecoder::padded(size)
}

#[cfg(test)]
#[inline]
pub(crate) fn value<'a>(
    bytes: &'a [u8],
    cursor: &mut usize,
    depth: u32,
    budget: &mut u32,
) -> Option<Value<'a>> {
    XpcDecoder::parse_value(bytes, cursor, depth, budget)
}

#[cfg(test)]
#[inline]
pub(crate) fn dictionary_get<'a>(dictionary: Value<'a>, name: &[u8]) -> Option<Value<'a>> {
    XpcDecoder::dictionary_get(dictionary, name)
}

#[cfg(test)]
#[inline]
pub(crate) fn integer(val: Value<'_>) -> Option<u64> {
    XpcDecoder::integer(val)
}

#[inline]
pub(super) fn bootstrap_lookup_name(bytes: &[u8]) -> Option<&[u8]> {
    XpcDecoder::bootstrap_lookup_name(bytes)
}

#[cfg(test)]
#[inline]
pub(crate) fn preferences_read(bytes: &[u8]) -> Option<u32> {
    CfprefsdService::parse_read_request(bytes)
}

#[cfg(test)]
#[inline]
pub(crate) fn rbs_message(bytes: &[u8]) -> Option<(RbsRequestKind, Option<Value<'_>>)> {
    RunningBoardService::parse_message(bytes)
}

#[inline]
fn bootstrap_service_reply(
    bytes: &mut [u8; 512],
    port: u32,
    service: u32,
    request_pid: u32,
    request_execcnt: u32,
) -> usize {
    XpcEncoder::build_bootstrap_service_reply(bytes, port, service, request_pid, request_execcnt)
}

#[inline]
fn bootstrap_checkin_reply(
    bytes: &mut [u8; 512],
    port: u32,
    service_recv_port: u32,
    request_pid: u32,
    request_execcnt: u32,
) -> usize {
    XpcEncoder::build_bootstrap_checkin_reply(
        bytes,
        port,
        service_recv_port,
        request_pid,
        request_execcnt,
    )
}

fn xpc_routine_field(payload: &[u8]) -> Option<u64> {
    let root = XpcDecoder::parse_root(payload)?;
    let val = XpcDecoder::dictionary_get(root, b"routine")?;
    XpcDecoder::integer(val)
}

#[inline]
fn bootstrap_lookup_error(bytes: &mut [u8; 512], port: u32, process: &Process) -> usize {
    XpcEncoder::build_bootstrap_lookup_error(bytes, port, process.pid, process.thread_id as u32)
}

#[cfg(test)]
#[inline]
fn rbs_unavailable_reply(bytes: &mut [u8; 512], port: u32) -> usize {
    XpcEncoder::build_rbs_unavailable_reply(bytes, port)
}

#[cfg(test)]
#[inline]
fn unavailable_reply(bytes: &mut [u8; 512], port: u32) -> usize {
    XpcEncoder::build_preferences_unavailable_reply(bytes, port)
}

pub(super) fn send(process: &Process, frame: &TrapFrame, address: u64, size: usize) -> Option<u32> {
    if !(24..=1_048_576).contains(&size) {
        return None;
    }
    // Cross-virtual-process (and Simulator Mode intra-process) Mach routing takes priority over local/mock dispatch.
    if let Some(routed) = process.mach_hub.try_route_send(process, address, size, &[]) {
        return Some(routed);
    }
    send_unrouted(process, frame, address, size)
}

pub(super) fn send_unrouted(
    process: &Process,
    frame: &TrapFrame,
    address: u64,
    size: usize,
) -> Option<u32> {
    if !(24..=1_048_576).contains(&size) {
        return None;
    }
    let remote = frame.arguments[3] as u32;
    if remote != 0 && process.ports.has_receive(remote) {
        return None;
    }
    // `/sbin/launchd`, `backboardd`, and all daemons are real: never intercept sends with mock services.
    let id = (frame.arguments[4] >> 32) as u32;
    if id == 0x7730_3074 || id == 0x7749_4e74 {
        let info = crate::mach_hub::MachHub::global().describe_port_target(process.pid, remote);
        console_line(
            process,
            format_args!(
                "SimSendFail(xpc-unrouted): pid={} id=0x{id:x} remote=0x{remote:x} ({info})",
                process.pid
            ),
        );
    }
    let _ = address;
    return Some(SEND_INVALID_DEST);
}

pub(super) fn local_message_waiting(process: &Process, port: u32) -> bool {
    let direct = process.ports.has_receive(port);
    let port_set = process.ports.has_port_set(port);
    if !direct && !port_set {
        return false;
    }
    process
        .xpc
        .with(|buffers| {
            (0..buffers.local_message_count).any(|index| {
                let member = buffers.local_message_at(index).port;
                (direct && member == port)
                    || (port_set && process.ports.port_set_contains(port, member))
            })
        })
        .unwrap_or(false)
}

/// Complete EVFILT_MACHPORT using the same local FIFO as mach_msg.
/// XNU ipc_pset.c:filt_machportprocess returns a receive result in fflags,
/// never the registration's MACH_RCV_* options. When the knote specifies no
/// receive buffer (ext[0]==0 && ext[1]==0) and the workqueue supplies a stack
/// data region (`data_bottom`, `data_size`), carve the message from the top of
/// that region (XNU KEVENT_FLAG_STACK_DATA) and report its address in ext[0].
pub(super) fn complete_machport_event_with_data(
    process: &Process,
    event: &mut [u8; 72],
    data_bottom: u64,
    data_size: u64,
    mut data_left: Option<&mut u64>,
) -> bool {
    let ident = u64::from_le_bytes(event[0..8].try_into().unwrap()) as u32;
    let options = u32::from_le_bytes(event[24..28].try_into().unwrap());
    let reg_address = u64::from_le_bytes(event[40..48].try_into().unwrap());
    let reg_capacity = u64::from_le_bytes(event[48..56].try_into().unwrap());
    let use_stack_data =
        reg_address == 0 && reg_capacity == 0 && data_bottom != 0 && data_size > 0;
    let effective_options = if use_stack_data {
        options | 0x4 | 0x8 // MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY (XNU ipc_pset.c:1087)
    } else {
        options
    };
    let local_delivered = process
        .xpc
        .with(|buffers| {
            let Some(index) = (0..buffers.local_message_count).find(|i| {
                let member = buffers.local_message_at(*i).port;
                member == ident || process.ports.port_set_contains(ident, member)
            }) else {
                return false;
            };
            let message = buffers.local_message_at_mut(index);
            if options & 2 == 0 {
                // XNU ipc_pset.c:filt_machportprocess: readiness-only EVFILT_MACHPORT
                // (e.g. launchd's MACH_RCV_SYNC_PEEK = 0x8000 without MACH_RCV_MSG = 0x2)
                // reports the ready member port in `data` and MUST clear `fflags` to 0
                // (leaving registration kn_sfflags=0x8000 in fflags trips libdispatch
                // `_dispatch_kev_mach_msg_recv` brk #1).
                event[24..28].fill(0);
                event[32..40].copy_from_slice(&u64::from(message.port).to_le_bytes());
                event[64..72].fill(0);
                return true;
            }
            let length = message.length;
            let trailer = requested_trailer(u64::from(effective_options));
            let mut result = RCV_TOO_LARGE;
            let mut received = false;
            let mut target_address = reg_address;
            if let Some(trailer) = trailer {
                let needed = length + trailer + message.auxiliary_length;
                let (addr, cap) = if use_stack_data {
                    if (needed as u64) <= data_size {
                        let dst = (data_bottom + data_size - needed as u64) & !7u64;
                        if dst >= data_bottom {
                            (dst, needed as u64)
                        } else {
                            (0, 0)
                        }
                    } else {
                        (0, 0)
                    }
                } else {
                    (reg_address, reg_capacity)
                };
                if addr != 0 && cap >= needed as u64 {
                    target_address = addr;
                    message.bytes[12..16].copy_from_slice(&message.port.to_le_bytes());
                    encode_trailer(process, &mut message.bytes, length, trailer, message.sender);
                    result = RCV_INVALID_DATA;
                    if let Some(write) = process.copy_out {
                        let body_ok = unsafe {
                            write(
                                process.host_context,
                                addr,
                                message.bytes.as_ptr(),
                                length + trailer,
                            )
                        } == 0;
                        let aux_ok = message.auxiliary_length == 0
                            || (body_ok
                                && unsafe {
                                    write(
                                        process.host_context,
                                        addr + (length + trailer) as u64,
                                        message.auxiliary.as_ptr(),
                                        message.auxiliary_length,
                                    )
                                } == 0);
                        if body_ok && aux_ok {
                            result = 0;
                            received = true;
                        }
                    }
                }
            } else {
                result = RCV_INVALID_DATA;
            }
            let size = if received {
                length + trailer.unwrap()
            } else if result == RCV_TOO_LARGE {
                length
            } else {
                0
            };
            let port = if result == RCV_TOO_LARGE && effective_options & 8 != 0 {
                message.port
            } else {
                0
            };
            if use_stack_data {
                if received {
                    event[40..48].copy_from_slice(&target_address.to_le_bytes());
                    if let Some(left) = data_left.as_deref_mut() {
                        *left = target_address - data_bottom;
                    }
                } else {
                    event[40..48].fill(0);
                }
            }
            event[24..28].copy_from_slice(&result.to_le_bytes());
            event[32..40].copy_from_slice(&u64::from(port).to_le_bytes());
            event[48..56].copy_from_slice(&(size as u64).to_le_bytes());
            event[56..64].fill(0); // No message QoS override in the local FIFO.
            event[64..72].copy_from_slice(&(message.auxiliary_length as u64).to_le_bytes());
            // XNU consumes a dequeued message even when copyout fails. A
            // too-small buffer is a peek and must leave it queued for retry.
            if received || result == RCV_INVALID_DATA {
                buffers.remove_local_message(index);
                process
                    .workqueue
                    .dispatch_manager_message_consumed(buffers.local_message_count == 0);
            }
            true
        })
        .unwrap_or(false);
    if local_delivered {
        return true;
    }
    complete_vpm_machport_event_with_data(process, event, data_bottom, data_size, data_left)
}

fn complete_vpm_machport_event_with_data(
    process: &Process,
    event: &mut [u8; 72],
    data_bottom: u64,
    data_size: u64,
    data_left: Option<&mut u64>,
) -> bool {
    let ident = u64::from_le_bytes(event[0..8].try_into().unwrap()) as u32;
    let options = u32::from_le_bytes(event[24..28].try_into().unwrap());
    let reg_address = u64::from_le_bytes(event[40..48].try_into().unwrap());
    let reg_capacity = u64::from_le_bytes(event[48..56].try_into().unwrap());
    let use_stack_data =
        reg_address == 0 && reg_capacity == 0 && data_bottom != 0 && data_size > 0;
    let effective_options = if use_stack_data {
        options | 0x4 | 0x8 // MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY (XNU ipc_pset.c:1087)
    } else {
        options
    };

    if options & 2 == 0 {
        let Some((dest_port, _, _)) = process.vpm_inbox.peek_matching(&process.ports, ident) else {
            return false;
        };
        if process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] pid=1 kevent peek ident={ident:#x} dest={dest_port:#x}");
        }
        event[24..28].fill(0);
        event[32..40].copy_from_slice(&u64::from(dest_port).to_le_bytes());
        event[64..72].fill(0);
        return true;
    }

    let Some(mut msg) = process.vpm_inbox.pop_matching(&process.ports, ident) else {
        return false;
    };
    let length = msg.bytes.len();
    let aux_len = msg.auxiliary.len();
    let trace_pid1 = process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some();
    let trace_from_pid = if trace_pid1 { msg.sender_pid } else { 0 };
    let trace_msg_id = if trace_pid1 { word(&msg.bytes, 20).unwrap_or(0) } else { 0 };
    let trace_loc = if trace_pid1 { word(&msg.bytes, 12).unwrap_or(0) } else { 0 };
    let trailer = requested_trailer(u64::from(effective_options));
    let mut result = RCV_TOO_LARGE;
    let mut received = false;
    let mut target_address = reg_address;
    let mut effective_cap = reg_capacity;

    if let Some(trailer) = trailer {
        let needed = length + trailer + aux_len;
        let (addr, cap) = if use_stack_data {
            if (needed as u64) <= data_size {
                let dst = (data_bottom + data_size - needed as u64) & !7u64;
                if dst >= data_bottom {
                    (dst, needed as u64)
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            }
        } else {
            (reg_address, reg_capacity)
        };
        effective_cap = cap;
        if addr != 0 && cap >= needed as u64 {
            target_address = addr;
            if let Some(write) = process.copy_out {
                match deliver_vpm_message_bytes(process, write, addr, &mut msg, trailer) {
                    Ok(()) => {
                        let aux_ok = aux_len == 0
                            || unsafe {
                                write(
                                    process.host_context,
                                    addr + (length + trailer) as u64,
                                    msg.auxiliary.as_ptr(),
                                    aux_len,
                                )
                            } == 0;
                        if aux_ok {
                            result = 0;
                            received = true;
                        } else {
                            result = RCV_INVALID_DATA;
                        }
                    }
                    Err(err) => result = err,
                }
            } else {
                result = RCV_INVALID_DATA;
            }
        }
    } else {
        result = RCV_INVALID_DATA;
    }

    let size = if received {
        length + trailer.unwrap()
    } else if result == RCV_TOO_LARGE {
        length
    } else {
        0
    };
    let port = if result == RCV_TOO_LARGE && effective_options & 8 != 0 {
        msg.dest_port
    } else {
        0
    };
    let msg_id = word(&msg.bytes, 20).unwrap_or(0);
    let msg_dest = msg.dest_port;
    if result == RCV_TOO_LARGE {
        // Peek failed due to insufficient buffer: leave message at front for retry.
        process.vpm_inbox.push_front(msg);
    }
    if trace_pid1 {
        eprintln!(
            "[xpc] pid=1 kevent deliver ident={ident:#x} dest={msg_dest:#x} from_pid={trace_from_pid} loc={trace_loc:#x} msg_id={trace_msg_id:#x} len={length} trailer={trailer:?} cap={effective_cap} result={result:#x} recv={received}"
        );
        if trace_msg_id == 0x4000_0388 && std::env::var_os("HM_TRACE_AFTER_388").is_some() {
            PID1_DELIVER_TRACE_LEFT.store(80, Ordering::Release);
        }
    }
    const LOG_VPM_IPC: bool = false;
    static VPM_RX_KEVENT_LOGS: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    if LOG_VPM_IPC && VPM_RX_KEVENT_LOGS.fetch_add(1, Ordering::Relaxed) < 64 {
        console_line(
            process,
            format_args!(
                "VPM rx kevent: pid={} ident=0x{:x} dest=0x{:x} id=0x{:x} len={} cap={} stack={} addr=0x{:x} res=0x{:x}",
                process.pid, ident, msg_dest, msg_id, length, effective_cap, use_stack_data as u8, target_address, result
            ),
        );
    }
    if use_stack_data {
        if received {
            event[40..48].copy_from_slice(&target_address.to_le_bytes());
            if let Some(left) = data_left {
                *left = target_address - data_bottom;
            }
        } else {
            event[40..48].fill(0);
        }
    }
    event[24..28].copy_from_slice(&result.to_le_bytes());
    event[32..40].copy_from_slice(&u64::from(port).to_le_bytes());
    event[48..56].copy_from_slice(&(size as u64).to_le_bytes());
    event[56..64].fill(0);
    event[64..72].copy_from_slice(&(aux_len as u64).to_le_bytes());
    true
}

/// Enqueue an ordinary send-only Mach message to a receive right owned by this
/// process. Known XPC services are attempted by the caller first; this FIFO is
/// for local producers such as libdispatch's main-queue RunLoop wakeup.
pub(super) fn send_local(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
) -> u32 {
    send_local_with_auxiliary(process, _frame, address, message_size, &[])
}

pub(super) fn send_local_unrouted(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
) -> u32 {
    send_local_unrouted_with_auxiliary(process, _frame, address, message_size, &[])
}

pub(super) fn send_local_with_auxiliary(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
    auxiliary: &[u8],
) -> u32 {
    if auxiliary.len() > 128 { return INVALID_DATA; }
    if let Some(routed) = process
        .mach_hub
        .try_route_send(process, address, message_size, auxiliary)
    {
        return routed;
    }
    send_local_unrouted_with_auxiliary(process, _frame, address, message_size, auxiliary)
}

pub(super) fn send_local_unrouted_with_auxiliary(
    process: &Process,
    _frame: &TrapFrame,
    address: u64,
    message_size: usize,
    auxiliary: &[u8],
) -> u32 {
    if auxiliary.len() > 128 { return INVALID_DATA; }
    let Some(read) = process.copy_in else {
        return INVALID_DATA;
    };
    if address == 0 || message_size < 24 {
        return INVALID_DATA;
    }
    // Read the message header first so the destination port comes from the
    // message itself, not from trap-specific register semantics (mach_msg vs
    // mach_msg2 disagree on which argument carries the remote port).
    let mut header = [0u8; 24];
    if unsafe {
        read(
            process.host_context,
            address,
            header.as_mut_ptr(),
            header.len(),
        )
    } != 0
    {
        return INVALID_DATA;
    }
    let Some(destination) = word(&header, 8) else {
        return INVALID_DATA;
    };
    let send_once = word(&header, 0).unwrap_or(0) & 255 == 18;
    let mut self_send_once = false;
    let port = if send_once {
        // Inline send-only messages. Descriptor/reply/voucher transfers need
        // their own copyin transaction, not a silently discarded header field.
        if word(&header, 0) != Some(18) || word(&header, 12) != Some(0) || word(&header, 16) != Some(0) {
            return INVALID_DATA;
        }
        if let Some(target) = process.ports.send_once_target(destination) {
            target
        } else if process.ports.has_receive(destination)
            && process.ports.self_send_once_refs(destination) > 0
        {
            self_send_once = true;
            destination
        } else {
            return SEND_INVALID_DEST;
        }
    } else { destination };
    if !process.ports.has_receive(port) {
        return SEND_INVALID_DEST;
    }
    if message_size > LOCAL_MESSAGE_BODY_CAPACITY {
        return INVALID_DATA;
    }
    let result = process.xpc.with(|buffers| {
        for index in (0..buffers.local_message_count).rev() {
            if !process
                .ports
                .has_receive(buffers.local_message_at(index).port)
            {
                buffers.remove_local_message(index);
            }
        }
        let Some(slot) = buffers.local_push_slot() else {
            return SEND_TIMED_OUT;
        };
        slot.bytes.fill(0);
        slot.length = message_size;
        slot.port = port;
        slot.auxiliary.fill(0);
        slot.auxiliary[..auxiliary.len()].copy_from_slice(auxiliary);
        slot.auxiliary_length = auxiliary.len();
        slot.sender = ReplySender::LocalProcess;
        if unsafe {
            read(
                process.host_context,
                address,
                slot.bytes.as_mut_ptr(),
                message_size,
            )
        } != 0
        {
            *slot = LocalMessage::default();
            return INVALID_DATA;
        }
        // Validate the destination port only. The header's msgh_size field may be
        // 0 for mach_msg2 messages (the real length comes from the trap's a[2]),
        // so comparing it against message_size would wrongly reject valid sends.
        if slot.bytes[..24] != header {
            *slot = LocalMessage::default();
            return SEND_INVALID_DEST;
        }
        if send_once {
            let consumed = if self_send_once {
                process.ports.consume_self_send_once(destination)
            } else {
                process.ports.consume_send_once(destination, port)
            };
            if !consumed {
                *slot = LocalMessage::default();
                return SEND_INVALID_DEST;
            }
            // Native Mach reference: consumed send-once destination is reported
            // as the receiver's local name with local disposition PORT_SEND_ONCE.
            put(&mut slot.bytes, 0, 18 << 8);
            put(&mut slot.bytes, 8, 0);
        }
        buffers.local_message_count += 1;
        0
    });
    if result == Some(0) {
        process.workqueue.machport_message_arrived(&process.ports, port);
        process.workqueue.dispatch_manager_message_arrived();
        process.xpc.notify();
    }
    // A nested/concurrent trap cannot safely alias the transport buffers. Do
    // not turn that temporary inability to enqueue into a successful send.
    result.unwrap_or(SEND_TIMED_OUT)
}

pub(crate) fn enqueue_kernel_notification(
    process: &Process,
    target: u32,
    msgid: u32,
    payload_u32: Option<u32>,
) -> bool {
    if target == 0 || target == u32::MAX || !process.ports.has_receive(target) {
        return false;
    }
    let size = if payload_u32.is_some() { 36 } else { 24 };
    let mut raw = vec![0u8; size];
    for (index, value) in [18 << 8, size as u32, 0, target, 0, msgid]
        .into_iter()
        .enumerate()
    {
        put(&mut raw, index * 4, value);
    }
    if let Some(val) = payload_u32 {
        raw[24..32].copy_from_slice(&[0, 0, 0, 0, 1, 0, 0, 0]);
        put(&mut raw, 32, val);
    }
    let ok = process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
        dest_port: target,
        bytes: raw,
        ool_segments: Vec::new(),
        auxiliary: Vec::new(),
        sender_pid: 0,
        sender_uid: 0,
        sender_tid: 0,
    });
    if ok {
        process.workqueue.machport_message_arrived(&process.ports, target);
        process.workqueue.dispatch_manager_message_arrived();
        process.xpc.notify();
    }
    ok
}

pub(crate) fn drop_alias_or_external_send_once(process: &Process, name: u32) -> Option<u32> {
    if let Some(res) = process.mach_hub.drop_external_send_once(process, name) {
        return Some(res);
    }
    let target = process.ports.send_once_object(name)?;
    if !process.ports.has_receive(target) {
        return Some(if process.ports.discard_send_once(name) { 0 } else { 15 });
    }
    if !process.ports.consume_send_once(name, target) {
        return Some(15);
    }
    let _ = enqueue_kernel_notification(process, target, 71, None);
    Some(0)
}

pub(crate) fn drop_self_send_once(process: &Process, name: u32) -> Option<u32> {
    if !process.ports.consume_self_send_once(name) {
        return None;
    }
    if process.ports.has_receive(name) {
        let _ = enqueue_kernel_notification(process, name, 71, None);
    }
    Some(0)
}

/// Dropping a live send-once right delivers MACH_NOTIFY_SEND_ONCE. Merely
/// clearing its name would lose a real notification on which clients can wait.
pub(crate) fn drop_send_once(process: &Process, name: u32) -> Option<u32> {
    drop_alias_or_external_send_once(process, name).or_else(|| drop_self_send_once(process, name))
}

/// fires `MACH_NOTIFY_DEAD_NAME` (72) for `SEND_POSSIBLE` on an already-dead name,
/// `MACH_NOTIFY_SEND_POSSIBLE` (66) immediately when `sync != 0`, and
/// `MACH_NOTIFY_SEND_ONCE` (71) if an error fails after consuming the notify right.
pub(crate) fn request_notification_sim(
    process: &Process,
    target_name: u32,
    msgid: u32,
    sync: u32,
    notify_name: u32,
    notify_poly: u32,
) -> Result<u32, u32> {
    use crate::darwin::abi::KernReturn;
    use crate::mig::PortDisposition;

    let disp = PortDisposition::from_raw(notify_poly);
    enum NotifyCopyin {
        None,
        LocalReceive(u32),
        LocalAlias(u32),
        SelfSendOnce(u32),
        ExternalSendOnce(u32),
    }

    let notify_copyin = if notify_name == 0 {
        NotifyCopyin::None
    } else if notify_name == u32::MAX {
        return Err(KernReturn::InvalidCapability.code());
    } else {
        match disp {
            Some(PortDisposition::MakeSendOnce) => {
                if !process.ports.has_receive(notify_name) && !process.ports.has_send(notify_name) {
                    return Err(KernReturn::InvalidRight.code());
                }
                NotifyCopyin::LocalReceive(notify_name)
            }
            Some(PortDisposition::MoveSendOnce) => {
                if let Some(target) = process.ports.send_once_target(notify_name) {
                    if !process.ports.consume_send_once(notify_name, target) {
                        return Err(KernReturn::InvalidRight.code());
                    }
                    NotifyCopyin::LocalAlias(target)
                } else if process.ports.consume_self_send_once(notify_name) {
                    NotifyCopyin::SelfSendOnce(notify_name)
                } else if process.mach_hub.is_remote_port(process.pid, notify_name) {
                    NotifyCopyin::ExternalSendOnce(notify_name)
                } else {
                    return Err(KernReturn::InvalidRight.code());
                }
            }
            _ => return Err(KernReturn::InvalidRight.code()),
        }
    };

    let notify_target = match notify_copyin {
        NotifyCopyin::None => 0,
        NotifyCopyin::LocalReceive(t)
        | NotifyCopyin::LocalAlias(t)
        | NotifyCopyin::SelfSendOnce(t) => t,
        NotifyCopyin::ExternalSendOnce(_) => 0,
    };

    let fail_notify = || match notify_copyin {
        NotifyCopyin::None => {}
        NotifyCopyin::LocalReceive(t)
        | NotifyCopyin::LocalAlias(t)
        | NotifyCopyin::SelfSendOnce(t) => {
            let _ = enqueue_kernel_notification(process, t, 71, None);
        }
        NotifyCopyin::ExternalSendOnce(n) => {
            let _ = process.mach_hub.drop_external_send_once(process, n);
        }
    };

    if target_name == 0 {
        fail_notify();
        return Err(KernReturn::InvalidArgument.code());
    }

    let is_already_dead = target_name == u32::MAX
        || process.ports.port_type(target_name) == Ok(1 << 20);
    if is_already_dead {
        if msgid == 72 {
            if notify_name != 0 {
                fail_notify();
                return Err(KernReturn::InvalidArgument.code());
            }
            return Ok(0);
        }
        if msgid == 66 {
            if notify_name != 0 {
                if target_name != u32::MAX {
                    let _ = process.ports.modify_dead_name_refs(target_name, 1);
                }
                if matches!(notify_copyin, NotifyCopyin::ExternalSendOnce(n) if n != 0) {
                    let _ = process.mach_hub.drop_external_send_once(process, notify_name);
                } else {
                    let _ = enqueue_kernel_notification(process, notify_target, 72, Some(target_name));
                }
            }
            return Ok(0);
        }
    }

    let store_notify = match notify_copyin {
        NotifyCopyin::None => 0,
        NotifyCopyin::LocalReceive(n)
        | NotifyCopyin::LocalAlias(n)
        | NotifyCopyin::SelfSendOnce(n) => n,
        NotifyCopyin::ExternalSendOnce(n) => n,
    };
    let store_poly = if matches!(
        notify_copyin,
        NotifyCopyin::LocalAlias(_) | NotifyCopyin::SelfSendOnce(_)
    ) {
        PortDisposition::MakeSendOnce as u32
    } else {
        notify_poly
    };

    let (swap_notify, swap_poly) = if msgid == 66 && sync != 0 && notify_name != 0 {
        (0, store_poly)
    } else {
        (store_notify, store_poly)
    };

    let mut previous = match process
        .ports
        .request_notification(target_name, msgid, swap_notify, swap_poly)
    {
        Ok(prev) => prev,
        Err(err) => {
            fail_notify();
            return Err(err);
        }
    };

    if msgid == 70 && swap_notify != 0 {
        process.mach_hub.check_no_senders(process, target_name, sync);
    } else if msgid == 69 {
        if let Some(hub_prev) = process.mach_hub.set_port_destroyed_notify(
            process,
            target_name,
            swap_notify,
            previous == 0,
        ) {
            previous = hub_prev;
        }
    } else if msgid == 66 && sync != 0 && notify_name != 0 {
        let _ = enqueue_kernel_notification(process, notify_target, 66, Some(target_name));
    }

    if previous != 0 && previous != u32::MAX && process.ports.has_receive(previous) {
        previous = process.ports.make_send_once(previous).unwrap_or(0);
    }
    Ok(previous)
}

fn encode_trailer(
    process: &Process,
    bytes: &mut [u8],
    length: usize,
    trailer: usize,
    sender: ReplySender,
) {
    bytes[length..length + trailer].fill(0);
    put(bytes, length + 4, trailer as u32);
    let dest_port = word(bytes, 12).unwrap_or(0);
    if trailer >= 60 && dest_port != 0 {
        if let Ok(ctx) = process.ports.get_context(dest_port) {
            bytes[length + 52..length + 60].copy_from_slice(&ctx.to_le_bytes());
        }
    }
    if matches!(sender, ReplySender::Kernel) {
        // XNU's kernel security token is {0,1}; its audit token is all zero.
        if trailer >= 20 {
            put(bytes, length + 16, 1);
        }
        return;
    }
    if trailer >= 20 {
        let (uid, pid) = match sender {
            ReplySender::LocalProcess => (super::vpm_proc::effective_uid(process), process.pid),
            ReplySender::Bootstrap => (0, 1),
            ReplySender::Kernel => (0, 0), // returned above
        };
        put(bytes, length + 12, uid);
        put(bytes, length + 16, uid);
        if trailer >= 52 {
            let (euid, egid, ruid, rgid, asid, pidver) =
                if let Some((_, euid, egid, ruid, rgid, asid)) = super::vpm_proc::cred_of_pid(pid) {
                    (euid, egid, ruid, rgid, asid, 1u32)
                } else {
                    (uid, uid, uid, uid, 100_000, 1)
                };
            put(bytes, length + 12, euid);
            put(bytes, length + 16, egid);
            for (field, value) in [u32::MAX, euid, egid, ruid, rgid, pid, asid, pidver]
                .into_iter()
                .enumerate()
            {
                put(bytes, length + 20 + field * 4, value);
            }
        }
    }
}

fn requested_trailer(options: u64) -> Option<usize> {
    match (options >> 24) & 0xff {
        0 => Some(8),  // MACH_RCV_TRAILER_NULL (format_0)
        1 => Some(12), // MACH_RCV_TRAILER_SEQNO
        2 => Some(20), // MACH_RCV_TRAILER_SENDER
        3 => Some(52), // MACH_RCV_TRAILER_AUDIT
        4 => Some(60), // MACH_RCV_TRAILER_CTX
        5 => Some(68), // MACH_RCV_TRAILER_AV (mach_msg_mac_trailer_t)
        6 => Some(68), // MACH_RCV_TRAILER_LABELS
        7 => Some(68), // MACH_RCV_TRAILER_FILTER
        _ => None,
    }
}

struct ReceiveLayout {
    address: u64,
    capacity: usize,
    auxiliary_address: u64,
    auxiliary_capacity: usize,
}

fn local_receive_layout(process: &Process, frame: &TrapFrame) -> Option<ReceiveLayout> {
    let a = frame.arguments;
    if a[1] & 0x1_0000_0000 == 0 {
        return Some(ReceiveLayout {
            address: a[0],
            capacity: a[6] as u32 as usize,
            auxiliary_address: 0,
            auxiliary_capacity: 0,
        });
    }
    let nvec = ((a[2] >> 32) as u32).max(a[6] as u32);
    if nvec != 1 && nvec != 2 {
        return None;
    }
    let read = process.copy_in?;
    let mut vectors = [0u8; 48];
    if unsafe {
        read(
            process.host_context,
            a[0],
            vectors.as_mut_ptr(),
            (nvec as usize) * 24,
        )
    } != 0
    {
        return None;
    }
    let (auxiliary_address, auxiliary_capacity) = if nvec == 2 {
        let auxiliary_data = u64::from_le_bytes(vectors[24..32].try_into().ok()?);
        let auxiliary_overwrite = u64::from_le_bytes(vectors[32..40].try_into().ok()?);
        let cap = word(&vectors, 44)? as usize;
        let addr = if auxiliary_overwrite != 0 {
            auxiliary_overwrite
        } else {
            auxiliary_data
        };
        if cap != 0 && (addr == 0 || cap < 8) {
            return None;
        }
        (addr, cap)
    } else {
        (0, 0)
    };
    let data = u64::from_le_bytes(vectors[..8].try_into().ok()?);
    let receive_address = u64::from_le_bytes(vectors[8..16].try_into().ok()?);
    Some(ReceiveLayout {
        // mach_msg_vector_t: data, rcv_addr, send_size, rcv_size.
        // A distinct overwrite buffer takes precedence over the send buffer.
        address: if receive_address != 0 {
            receive_address
        } else {
            data
        },
        capacity: word(&vectors, 20)? as usize,
        auxiliary_address,
        auxiliary_capacity,
    })
}

// One coalesced host-to-main event per guest, independent of ordinary FIFO
// capacity. Generations preserve an event posted while copyout is in progress.
const SCENE_EVENT_ID: u32 = 0x484d0001;

pub(super) fn register_scene_port(process: &Process, port: u32) -> bool {
    port != 0 && process.ports.has_receive(port) &&
        process.xpc.scene_port.compare_exchange(0, port, Ordering::AcqRel, Ordering::Acquire)
            .map_or_else(|existing| existing == port, |_| true)
}

pub(super) fn post_scene_event(process: &Process) -> bool {
    let port = process.xpc.scene_port.load(Ordering::Acquire);
    if process.stopping.load(Ordering::Acquire) || port == 0 || !process.ports.has_receive(port) {
        return false;
    }
    process.xpc.scene_sent.fetch_add(1, Ordering::AcqRel);
    process.xpc.notify();
    true
}

pub(super) fn scene_event_generations(process: &Process) -> [u64; 2] {
    // Sample consumption first so a concurrent producer cannot make the
    // reported consumed generation newer than the posted generation.
    let received = process.xpc.scene_received.load(Ordering::Acquire);
    let sent = process.xpc.scene_sent.load(Ordering::Acquire);
    [sent, received]
}

fn receive_scene_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let port = process.xpc.scene_port.load(Ordering::Acquire);
    let receiver = (frame.arguments[5] >> 32) as u32;
    let delivered = port != 0
        && process.ports.has_receive(port)
        && (receiver == port || process.ports.port_set_contains(receiver, port));
    if !delivered {
        // A posted event that no receive call can deliver is a stall, not an
        // idle poll. Record the receiver identity so the two causes separate:
        // no line at all means the guest stopped calling mach_msg.
        let sent = process.xpc.scene_sent.load(Ordering::Acquire);
        let received = process.xpc.scene_received.load(Ordering::Acquire);
        if sent != received {
            static FIRST_RECEIVER: AtomicU32 = AtomicU32::new(0);
            if FIRST_RECEIVER.compare_exchange(0, receiver, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                console_line(process, format_args!(
                    "SceneReceiver mismatch first receiver=0x{receiver:x} port=0x{port:x}"));
            }
            static UNDELIVERED: AtomicU32 = AtomicU32::new(0);
            if UNDELIVERED.fetch_add(1, Ordering::Relaxed) < 24 {
                console_line(process, format_args!(
                    "SceneReceive undeliverable receiver=0x{receiver:x} port=0x{port:x} sent={sent} received={received} hasReceive={} setHas={}",
                    process.ports.has_receive(port),
                    process.ports.port_set_contains(receiver, port)));
            }
        }
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    let trailer = requested_trailer(frame.arguments[1])?;
    let write = process.copy_out?;
    process.xpc.with(|_| {
        let sent = process.xpc.scene_sent.load(Ordering::Acquire);
        if sent == process.xpc.scene_received.load(Ordering::Acquire) {
            return None;
        }
        if layout.capacity < 24 + trailer { return Some(RCV_TOO_LARGE); }
        let mut message = [0u8; 24 + MAX_TRAILER_SIZE];
        for (index, value) in [17u32 << 8, 24, 0, port, 0, SCENE_EVENT_ID].into_iter().enumerate() {
            message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        encode_trailer(process, &mut message, 24, trailer, ReplySender::LocalProcess);
        if unsafe { write(process.host_context, layout.address, message.as_ptr(), 24 + trailer) } != 0 {
            return Some(RCV_INVALID_DATA);
        }
        process.xpc.scene_received.store(sent, Ordering::Release);
        Some(0)
    })?
}

fn receive_local_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let port = (a[5] >> 32) as u32;
    let direct = process.ports.has_receive(port);
    let port_set = process.ports.has_port_set(port);
    if !direct && !port_set {
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    if layout.address == 0 {
        return None;
    }
    let trailer = requested_trailer(a[1])?;
    let write = process.copy_out?;
    process.xpc.with(|buffers| {
        let index = (0..buffers.local_message_count).find(|index| {
            let member = buffers.local_message_at(*index).port;
            (direct && member == port)
                || (port_set && process.ports.port_set_contains(port, member))
        })?;
        let message = buffers.local_message_at_mut(index);
        let length = message.length;
        // Witness: deliveries to the launchd-pipe registration port show
        // whether the guest actually picks up the queued pipe endpoint.
        if message.length == 44 && word(&message.bytes, 20) == Some(0x7730_3074) {
            if let Some(console) = process.console {
                let mut writer = FixedWriter::<96>::new();
                let _ = writeln!(
                    writer,
                    "pipe endpoint delivered: recv=0x{:x} id=0x{:x}",
                    message.port,
                    word(&message.bytes, 20).unwrap_or(0)
                );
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
        // Mach delivery names the receiving port in msgh_local_port. CF's runloop
        // reads it back as livePort to recognise the main-queue dispatch wake;
        // without this it stays the sender's (NULL) reply port and the wake is
        // never serviced.
        message.bytes[12..16].copy_from_slice(&message.port.to_le_bytes());
        if layout.capacity < length + trailer {
            if a[1] & RCV_LARGE != 0 && layout.capacity >= 8 {
                if let Some(size_address) = layout.address.checked_add(4) {
                    let bytes = (length as u32).to_le_bytes();
                    let _ = unsafe { write(process.host_context, size_address, bytes.as_ptr(), 4) };
                }
                if a[1] & RCV_LARGE_IDENTITY != 0 && layout.capacity >= 16 {
                    if let Some(port_address) = layout.address.checked_add(12) {
                        let bytes = message.port.to_le_bytes();
                        let _ =
                            unsafe { write(process.host_context, port_address, bytes.as_ptr(), 4) };
                    }
                }
            }
            return Some(RCV_TOO_LARGE);
        }
        encode_trailer(
            process,
            &mut message.bytes,
            length,
            trailer,
            message.sender,
        );
        if unsafe {
            write(
                process.host_context,
                layout.address,
                message.bytes.as_ptr(),
                length + trailer,
            )
        } != 0
        {
            return Some(RCV_INVALID_DATA);
        }
        // XNU drops auxiliary data when a receiver supplies no room. With
        // room but no payload it writes the eight-byte EOF header instead.
        let empty_auxiliary = [0u8; 8];
        let auxiliary = if message.auxiliary_length == 0 {
            &empty_auxiliary[..]
        } else {
            &message.auxiliary[..message.auxiliary_length]
        };
        if layout.auxiliary_address != 0 && layout.auxiliary_capacity >= auxiliary.len() &&
            unsafe { write(process.host_context, layout.auxiliary_address, auxiliary.as_ptr(), auxiliary.len()) } != 0 {
            return Some(RCV_INVALID_DATA);
        }
        buffers.remove_local_message(index);
        process
            .workqueue
            .dispatch_manager_message_consumed(buffers.local_message_count == 0);
        Some(0)
    })?
}

fn receive_timer_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if a[1] & 3 != 2 {
        return None;
    }
    let receive_port = (a[5] >> 32) as u32;
    if !process.ports.has_receive(receive_port) && !process.ports.has_port_set(receive_port) {
        return None;
    }
    let clock = process.clock?;
    let mut now = 0u64;
    if unsafe { clock(process.host_context, 0, &mut now) } != 0 {
        return None;
    }
    // A timer that is armed and never fires is a comparison problem until proven
    // otherwise: the deadline comes from the guest and "now" from the host clock,
    // so they have to share a time base. Record both the first few times a receive
    // runs with no due timer, which is exactly the idle case.
    let port = match process.ports.expired_timer_for_receive(receive_port, now) {
        Some(port) => port,
        None => {
            {
                static NO_DUE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                if NO_DUE.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 3 {
                    crate::darwin::note_timer_probe(now, process.ports.earliest_timer_deadline(receive_port));
                }
            }
            return None;
        }
    };
    let layout = local_receive_layout(process, frame)?;
    let trailer = requested_trailer(a[1])?;
    if layout.capacity < 48 + trailer {
        return Some(RCV_TOO_LARGE);
    }
    let write = process.copy_out?;
    let mut message = [0u8; 48 + 68];
    for (index, value) in [17 << 8, 48, 0, port, 0, 0].into_iter().enumerate() {
        message[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    encode_trailer(process, &mut message, 48, trailer, ReplySender::Kernel);
    if unsafe {
        write(
            process.host_context,
            layout.address,
            message.as_ptr(),
            48 + trailer,
        )
    } != 0
    {
        return Some(RCV_INVALID_DATA);
    }
    process.ports.cancel_timer(port).ok()?;
    process.timer_cancels_after_delivery.fetch_add(1, Ordering::Release);
    process.timer_deliveries.fetch_add(1, Ordering::Release);
    Some(0)
}

pub static PID1_DELIVER_TRACE_LEFT: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn encode_trailer_explicit(
    bytes: &mut [u8],
    length: usize,
    trailer: usize,
    uid: u32,
    pid: u32,
    tid: u32,
    context: u64,
) {
    bytes[length..length + trailer].fill(0);
    put(bytes, length + 4, trailer as u32);
    if trailer >= 60 {
        bytes[length + 52..length + 60].copy_from_slice(&context.to_le_bytes());
    }
    if pid == 0 {
        // XNU kernel-originated notifications (`MACH_NOTIFY_PORT_DESTROYED`,
        // `MACH_NOTIFY_DEAD_NAME`, `MACH_NOTIFY_NO_SENDERS`, `MACH_NOTIFY_SEND_ONCE`)
        // carry `KERNEL_SECURITY_TOKEN = {0, 1}` and `KERNEL_AUDIT_TOKEN = {0; 8}`.
        // `launchd` validates `audit_token == KERNEL_AUDIT_TOKEN` before accepting
        // returned receive rights!
        if trailer >= 20 {
            put(bytes, length + 16, 1);
        }
        return;
    }
    if trailer >= 20 {
        put(bytes, length + 12, uid);
        put(bytes, length + 16, uid);
        if trailer >= 52 {
            let (euid, egid, ruid, rgid, asid, pidver) =
                if let Some((_, euid, egid, ruid, rgid, asid)) = super::vpm_proc::cred_of_pid(pid) {
                    (euid, egid, ruid, rgid, asid, 1u32)
                } else {
                    (uid, uid, uid, uid, 100_000, 1)
                };
            let _ = tid;
            put(bytes, length + 12, euid);
            put(bytes, length + 16, egid);
            for (field, value) in [u32::MAX, euid, egid, ruid, rgid, pid, asid, pidver]
                .into_iter()
                .enumerate()
            {
                put(bytes, length + 20 + field * 4, value);
            }
        }
    }
}

fn copy_out_of_line_sized(
    process: &Process,
    write: super::CopyOut,
    bytes: &[u8],
) -> Result<(u64, u64), u32> {
    if bytes.is_empty() {
        return Ok((0, 0));
    }
    let (Some(map), Some(deallocate)) = (process.vm_map, process.vm_deallocate) else {
        return Err(RCV_BODY_VM_SPACE);
    };
    let page = GUEST_PAGE_SIZE;
    let alloc_size = ((bytes.len() as u64) + page - 1) & !(page - 1);
    let mut address = 0;
    if unsafe { map(process.host_context, &mut address, alloc_size, page - 1, 1, 3) } != 0 {
        return Err(RCV_BODY_VM_SPACE);
    }
    let wrc = unsafe { write(process.host_context, address, bytes.as_ptr(), bytes.len()) };
    if wrc != 0 {
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] ool write FAIL pid={} addr={address:#x} len={} rc={wrc}", process.pid, bytes.len());
        }
        unsafe { deallocate(process.host_context, address, alloc_size) };
        return Err(RCV_INVALID_DATA);
    }
    Ok((address, alloc_size))
}

fn deliver_vpm_message_bytes(
    process: &Process,
    write: super::CopyOut,
    dest_address: u64,
    msg: &mut crate::mach_hub::DeliveredMessage,
    trailer: usize,
) -> Result<(), u32> {
    let mut mappings: Vec<(usize, u64, u64)> = Vec::new();
    for seg in &msg.ool_segments {
        match copy_out_of_line_sized(process, write, &seg.data) {
            Ok((addr, alloc_size)) => {
                let off = seg.descriptor_address_offset;
                if off + 8 <= msg.bytes.len() {
                    msg.bytes[off..off + 8].copy_from_slice(&addr.to_le_bytes());
                }
                if alloc_size > 0 {
                    mappings.push((off, addr, alloc_size));
                }
            }
            Err(err) => {
                if let Some(deallocate) = process.vm_deallocate {
                    for (_, addr, alloc_size) in mappings {
                        unsafe { deallocate(process.host_context, addr, alloc_size) };
                    }
                }
                return Err(err);
            }
        }
    }
    let body_len = msg.bytes.len();
    msg.bytes.resize(body_len + trailer, 0);
    let port_context = process.ports.get_context(msg.dest_port).unwrap_or(0);
    encode_trailer_explicit(
        &mut msg.bytes,
        body_len,
        trailer,
        msg.sender_uid,
        msg.sender_pid,
        msg.sender_tid,
        port_context,
    );
    let wrc = unsafe {
        write(
            process.host_context,
            dest_address,
            msg.bytes.as_ptr(),
            msg.bytes.len(),
        )
    };
    if wrc != 0 {
        if std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
            eprintln!("[xpc] msg write FAIL pid={} addr={dest_address:#x} len={} rc={wrc}", process.pid, msg.bytes.len());
        }
        if let Some(deallocate) = process.vm_deallocate {
            for (_, addr, alloc_size) in mappings {
                unsafe { deallocate(process.host_context, addr, alloc_size) };
            }
        }
        return Err(RCV_INVALID_DATA);
    }
    Ok(())
}

fn receive_vpm_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let port = (a[5] >> 32) as u32;
    if !process.ports.has_receive(port) && !process.ports.has_port_set(port) {
        return None;
    }
    let layout = local_receive_layout(process, frame)?;
    if layout.address == 0 {
        return None;
    }
    let trailer = requested_trailer(a[1])?;
    let write = process.copy_out?;
    let mut msg = process.vpm_inbox.pop_matching(&process.ports, port)?;
    if process.pid == 1 && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some() {
        let msg_id = word(&msg.bytes, 20).unwrap_or(0);
        let loc = word(&msg.bytes, 12).unwrap_or(0);
        eprintln!(
            "[xpc] pid=1 mach_msg pop port={port:#x} dest={:#x} from_pid={} loc={loc:#x} msg_id={msg_id:#x} len={}",
            msg.dest_port,
            msg.sender_pid,
            msg.bytes.len()
        );
    }
    let length = msg.bytes.len();
    if layout.capacity < length + trailer {
        let dest_port = msg.dest_port;
        process.vpm_inbox.push_front(msg);
        if a[1] & RCV_LARGE != 0 && a[1] & RCV_STACK == 0 && layout.capacity >= 8 {
            if let Some(size_addr) = layout.address.checked_add(4) {
                let bytes = (length as u32).to_le_bytes();
                let _ = unsafe { write(process.host_context, size_addr, bytes.as_ptr(), 4) };
            }
            if a[1] & RCV_LARGE_IDENTITY != 0 && layout.capacity >= 16 {
                if let Some(port_addr) = layout.address.checked_add(12) {
                    let bytes = dest_port.to_le_bytes();
                    let _ = unsafe { write(process.host_context, port_addr, bytes.as_ptr(), 4) };
                }
            }
        }
        return Some(RCV_TOO_LARGE);
    }
    let msg_id = word(&msg.bytes, 20).unwrap_or(0);
    let msg_dest = msg.dest_port;
    if let Err(err) = deliver_vpm_message_bytes(process, write, layout.address, &mut msg, trailer) {
        return Some(err);
    }
    const LOG_VPM_IPC: bool = false;
    if LOG_VPM_IPC {
        console_line(
            process,
            format_args!(
                "VPM rx mach_msg: pid={} port=0x{:x} dest=0x{:x} id=0x{:x} len={}",
                process.pid, port, msg_dest, msg_id, length
            ),
        );
    }
    let empty_aux = [0u8; 8];
    let aux = if msg.auxiliary.is_empty() {
        &empty_aux[..]
    } else {
        msg.auxiliary.as_slice()
    };
    if layout.auxiliary_address != 0
        && layout.auxiliary_capacity >= aux.len()
        && unsafe {
            write(
                process.host_context,
                layout.auxiliary_address,
                aux.as_ptr(),
                aux.len(),
            )
        } != 0
    {
        return Some(RCV_INVALID_DATA);
    }
    Some(0)
}

pub(super) fn receive_ready(process: &Process, frame: &TrapFrame, _vector: bool) -> Option<u32> {
    let receiver = (frame.arguments[5] >> 32) as u32;
    let start = process.ports.receive_cursor(receiver) % 5;
    // A busy scene source must not cancel a due gesture timer before it can
    // run. Likewise animation timers must not starve main-queue or cross-VPM messages.
    // Rotate only after real successful delivery; failed copyout leaves both
    // the queued event and its scheduling position intact.
    for offset in 0..5 {
        let source = (start + offset) % 5;
        let result = match source {
            0 => receive_scene_once(process, frame),
            1 => receive_timer_once(process, frame),
            2 => receive_once(process, frame),
            3 => receive_local_once(process, frame),
            4.. => receive_vpm_once(process, frame),
        };
        if let Some(result) = result {
            if result == 0 {
                process.ports.set_receive_cursor(receiver, (source + 1) % 5);
            }
            return Some(result);
        }
    }
    None
}

pub(super) fn receive(process: &Process, frame: &TrapFrame) -> Option<u32> {
    process.copy_out?;
    let a = frame.arguments;
    let vector = a[1] & 0x1_0000_0000 != 0;
    let nvec = if vector {
        ((a[2] >> 32) as u32).max(a[6] as u32)
    } else {
        0
    };
    // The scalar receive-only ABI ignores the packed send header. Libxpc
    // keeps those words when retrying a MACH_RCV_LARGE receive.
    if a[1] & 3 != 2 || (vector && nvec != 1 && nvec != 2) || requested_trailer(a[1]).is_none() {
        return None;
    }
    if vector && !local_receive_layout(process, frame).is_some_and(|layout| layout.address != 0) {
        return None;
    }
    let port = (a[5] >> 32) as u32;
    let (Some(leave), Some(enter)) = (process.wait_leave, process.wait_enter) else {
        return receive_ready(process, frame, vector);
    };
    let timed_wait = a[1] & 0x100 != 0;
    let started = std::time::Instant::now();
    let rcv_deadline = if timed_wait {
        let timeout_ms = a[7] as u32;
        if timeout_ms == 0 {
            return receive_ready(process, frame, vector);
        }
        Some(started + Duration::from_millis(u64::from(timeout_ms)))
    } else {
        None
    };
    let is_port_set = process.ports.has_port_set(port);
    let _is_scene_port = port != 0 && port == process.xpc.scene_port.load(Ordering::Acquire);
    let mut logged_sim_wait = false;
    let mut waited = false;
    loop {
        let observed = *process.xpc.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(result) = receive_ready(process, frame, vector) {
            return Some(result);
        }
        if let Some(deadline) = rcv_deadline {
            if std::time::Instant::now() >= deadline {
                return Some(0x1000_4003);
            }
        }
        if process.stopping.load(Ordering::Acquire) {
            return Some(0x10004005);
        }
        if process.touch_pending.load(Ordering::Acquire) {
            return Some(0x10004003);
        }
        if !process.ports.has_receive(port) && !process.ports.has_port_set(port) {
            if std::env::var_os("HM_TRACE_MACH").is_some() {
                eprintln!(
                    "[xpc] rcv port={port:#x} gone waited={waited} opts={:#x} a5={:#x}",
                    a[1], a[5]
                );
            }
            return Some(if waited {
                0x1000_4009 // MACH_RCV_PORT_DIED
            } else {
                0x10004002 // MACH_RCV_INVALID_NAME
            });
        }
        // Synchronous XPC/MIG waits (e.g. NSXPCConnection -> com.apple.lsd.advertisingidentifiers
        // or launchd 0x40000324 lookup for a disabled service) block on a single private reply
        // port, never a RunLoop port set or scene port. If the peer already destroyed its
        // send-once right (`holders=[]`, `self_so=0`) and no reply arrived within 500ms, return
        // MACH_RCV_PORT_DIED (0x10004006): iOS 27 libdispatch's
        // `_dispatch_mach_send_and_wait_for_reply` explicitly checks `w23 == 0x10004006` to
        // dispose the special reply port and return NULL (`XPC_ERROR_CONNECTION_INTERRUPTED`).
        if !is_port_set
            && !_is_scene_port
            && !timed_wait
            && started.elapsed() >= Duration::from_millis(500)
            && process.ports.self_send_once_refs(port) == 0
            && crate::mach_hub::MachHub::global().is_orphaned_reply_port(process.pid, port)
        {
            // Re-check inbox AFTER observing send_holders.is_empty(): a peer
            // delivering a reply consumes its send-once right in MachHub right
            // before enqueuing the reply into our inbox. Without this re-check,
            // a reply arriving >=500ms into a slow launchd SUBMIT_AND_START can
            // falsely return 0x10004006 and crash runningboardd.
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            std::thread::sleep(Duration::from_millis(5));
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            // Deliver a real XNU MACH_NOTIFY_SEND_ONCE (msgh_id=71) instead of
            // synthetic MACH_RCV_PORT_CHANGED (0x10004006): libdispatch's
            // `_dispatch_mach_send_and_wait_for_reply` skips `LIST_REMOVE(dmr)`
            // on 0x10004006 (assuming another thread already cancelled & unlinked
            // it), leaking a dangling stack `dmr` onto `dmr_reply_list`.
            let _ = enqueue_kernel_notification(process, port, 71, None);
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            return Some(0x1000_4006);
        }
        // Unconnected synchronous XPC waits (e.g. BiometricKitXPCClient ->
        // com.apple.biometrickitd, which is disabled in the simulator) allocate a
        // private special reply port (`local-only`, never bound in MachHub,
        // `self_so == 0`, `local_n == 0`) and block forever in libdispatch's
        // `_dispatch_mach_send_and_wait_for_reply` (`opts = 0x40700020e`,
        // `a6 = 0x4000`) while holding `@synchronized(self)`. That leaks 10-17
        // SpringBoard workers onto `objc_sync_enter` and eventually deadlocks
        // SpringBoard's main thread on the Apple logo. Unblock after 200ms with
        // real XNU MACH_NOTIFY_SEND_ONCE (msgh_id=71) so libdispatch cleanly
        // unlinks its stack `dmr`, returns XPC_ERROR_CONNECTION_INTERRUPTED, and
        // releases its lock without corrupting `dm_send_refs->dmr_reply_list`.
        if should_unblock_local_only_sync_reply_wait(
            process,
            port,
            &a,
            is_port_set,
            _is_scene_port,
            timed_wait,
            vector,
            started.elapsed(),
        ) {
            let _ = enqueue_kernel_notification(process, port, 71, None);
            if let Some(result) = receive_ready(process, frame, vector) {
                return Some(result);
            }
            return Some(0x1000_4006);
        }
        if !logged_sim_wait
            && process.pid == 43
            && started.elapsed() >= Duration::from_secs(3)
            && std::env::var_os("HM_TRACE_BOOTSTRAP").is_some()
        {
            logged_sim_wait = true;
            let (p_in, p_kq) =
                crate::mach_hub::MachHub::global().debug_process_ipc_state(process.pid);
            eprintln!(
                "[xpc] pid=43 wait >=3s is_ps={is_port_set} port={port:#x} opts={:#x} tid={} {p_in} {p_kq}",
                a[1],
                super::threads::id(process)
            );
            for line in process.vpm_inbox.debug_sample_messages(15) {
                eprintln!("[xpc]   inbox: {line}");
            }
        }
        if !is_port_set
            && !logged_sim_wait
            && started.elapsed() >= Duration::from_secs(3)
        {
            logged_sim_wait = true;
            let exe = super::vpm_proc::executable_of(process.pid);
            let owner_info = crate::mach_hub::MachHub::global().describe_port_target(process.pid, port);
            console_line(
                process,
                format_args!(
                    "SimXpcWait >=3s: pid={} exe={} port=0x{port:x} opts=0x{:x} ({owner_info})",
                    process.pid, exe, a[1]
                ),
            );
            if owner_info.contains("holders=[]") || owner_info == "local-only" {
                let (p_in, p_kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(process.pid);
                let local_n = process
                    .xpc
                    .with(|b| b.local_message_count)
                    .unwrap_or(usize::MAX);
                console_line(
                    process,
                    format_args!(
                        "SimXpcWaitEmpty pid={}: ptype={:?} self_so={} local_n={local_n} a2=0x{:x} a3=0x{:x} a4=0x{:x} a5=0x{:x} a6=0x{:x} a7=0x{:x} {p_in}",
                        process.pid,
                        process.ports.port_type(port),
                        process.ports.self_send_once_refs(port),
                        a[2], a[3], a[4], a[5], a[6], a[7]
                    ),
                );
                console_line(process, format_args!("SimXpcWaitEmpty pid={}: {p_kq}", process.pid));
            }
            static LAST_LAUNCHD_DIAG_MS: std::sync::atomic::AtomicU64 =
                std::sync::atomic::AtomicU64::new(0);
            static LAUNCHD_DIAG_COUNT: std::sync::atomic::AtomicU32 =
                std::sync::atomic::AtomicU32::new(0);
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let prev_ms = LAST_LAUNCHD_DIAG_MS.load(std::sync::atomic::Ordering::Relaxed);
            if (owner_info.contains("peer=1(/sbin/launchd)")
                || owner_info.contains("/backboardd)"))
                && LAUNCHD_DIAG_COUNT.load(std::sync::atomic::Ordering::Relaxed) < 8
                && now_ms.saturating_sub(prev_ms) >= 5000
                && LAST_LAUNCHD_DIAG_MS
                    .compare_exchange(
                        prev_ms,
                        now_ms,
                        std::sync::atomic::Ordering::AcqRel,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                    .is_ok()
            {
                let seq = LAUNCHD_DIAG_COUNT.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                let (l_in, l_kq) = crate::mach_hub::MachHub::global().debug_process_ipc_state(1);
                console_line(process, format_args!("SimLaunchdDiag#{seq}: {l_in}"));
                console_line(process, format_args!("SimLaunchdDiag#{seq}: {l_kq}"));
                for line in crate::mach_hub::MachHub::global().debug_launchd_inbox_lines(8) {
                    console_line(process, format_args!("SimLaunchdInbox#{seq}: {line}"));
                }
                if let Some(bb_pid) = super::vpm_proc::find_pid_by_exe_suffix("/backboardd") {
                    let (b_in, b_kq) =
                        crate::mach_hub::MachHub::global().debug_process_ipc_state(bb_pid);
                    console_line(process, format_args!("SimBackboardDiag#{seq}: {b_in}"));
                    console_line(process, format_args!("SimBackboardDiag#{seq}: {b_kq}"));
                }
                if let Some(sb_pid) = super::vpm_proc::find_pid_by_exe_suffix("/SpringBoard") {
                    let (s_in, s_kq) =
                        crate::mach_hub::MachHub::global().debug_process_ipc_state(sb_pid);
                    console_line(process, format_args!("SimSpringBoardDiag#{seq}: {s_in}"));
                    console_line(process, format_args!("SimSpringBoardDiag#{seq}: {s_kq}"));
                }
            }
        }
        let epoch = process.xpc.epoch.lock().unwrap_or_else(|e| e.into_inner());
        if *epoch != observed {
            continue;
        }
        // Wake near the earliest armed Mach timer on this port/set instead of
        // polling at a fixed 20ms quantum, while avoiding idle 50Hz wake storms
        // across dormant simulator daemon threads.
        let idle_fallback = if !is_port_set && !logged_sim_wait {
                Duration::from_secs(3)
                    .saturating_sub(started.elapsed())
                    .clamp(Duration::from_millis(20), Duration::from_millis(250))
            } else {
                Duration::from_millis(500)
            };
        let mut wait = match (process.clock, process.ports.earliest_timer_deadline(port)) {
            (Some(clock), Some(deadline)) => {
                let mut now = 0u64;
                if unsafe { clock(process.host_context, 0, &mut now) } == 0 {
                    Duration::from_nanos(deadline.saturating_sub(now))
                        .clamp(Duration::from_micros(250), Duration::from_millis(250))
                } else {
                    idle_fallback
                }
            }
            _ => idle_fallback,
        };
        if let Some(deadline) = rcv_deadline {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            if rem.is_zero() {
                drop(epoch);
                return receive_ready(process, frame, vector).or(Some(0x1000_4003));
            }
            wait = wait.min(rem);
        }
        // As with ulock, let another guest worker execute while the calling
        // thread waits for a real reply or local message. Never hold the
        // notification mutex while reacquiring the guest execution gate.
        waited = true;
        unsafe {
            leave();
        }
        let (epoch, _) = process
            .xpc
            .ready
            .wait_timeout(epoch, wait)
            .unwrap_or_else(|e| e.into_inner());
        drop(epoch);
        unsafe {
            enter();
        }
    }
}

fn copy_out_of_line(process: &Process, write: super::CopyOut, bytes: &[u8]) -> Result<u64, u32> {
    let (Some(map), Some(deallocate)) = (process.vm_map, process.vm_deallocate) else {
        return Err(RCV_BODY_VM_SPACE);
    };
    let mut address = 0;
    // Allocate in the recipient's own map. The guest can now release it using
    // its normal vm_deallocate call.
    if unsafe { map(process.host_context, &mut address, GUEST_PAGE_SIZE, GUEST_PAGE_SIZE - 1, 1, 3) } != 0 {
        return Err(RCV_BODY_VM_SPACE);
    }
    if unsafe { write(process.host_context, address, bytes.as_ptr(), bytes.len()) } != 0 {
        unsafe { deallocate(process.host_context, address, GUEST_PAGE_SIZE) };
        return Err(RCV_INVALID_DATA);
    }
    Ok(address)
}

fn receive_once(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    if a[1] & 3 != 2 {
        return None;
    }
    let vector = a[1] & 0x1_0000_0000 != 0;
    let layout = local_receive_layout(process, frame)?;
    if vector && layout.address == 0 {
        return None;
    }
    let port = (a[5] >> 32) as u32;
    let port_set = process.ports.has_port_set(port);
    let write = process.copy_out?;
    process.xpc.with(|buffers| {
        let index = (0..buffers.reply_count).find(|index| {
            let member = buffers.replies[*index].port;
            member == port || (port_set && process.ports.port_set_contains(port, member))
        })?;
        let trailer = requested_trailer(a[1])?;
        let length = buffers.replies[index].length;
        let reply_port = buffers.replies[index].port;
        let capacity = layout.capacity;
        if capacity < length + trailer {
            console_line(
                process,
                format_args!(
                    "XpcReceive RCV_TOO_LARGE pid={} port=0x{:x} cap={} need={} opt=0x{:x}",
                    process.pid,
                    reply_port,
                    capacity,
                    length + trailer,
                    a[1]
                ),
            );
            // XNU leaves the message queued with MACH_RCV_LARGE and writes
            // only the message size, excluding the requested trailer.
            if a[1] & RCV_LARGE != 0 && a[1] & RCV_STACK == 0 && capacity >= 16 {
                let Some(size_address) = layout.address.checked_add(4) else {
                    return Some(RCV_INVALID_DATA);
                };
                let bytes = (length as u32).to_le_bytes();
                if unsafe { write(process.host_context, size_address, bytes.as_ptr(), 4) } != 0 {
                    return Some(RCV_INVALID_DATA);
                }
                if a[1] & RCV_LARGE_IDENTITY != 0 {
                    let Some(port_address) = layout.address.checked_add(12) else {
                        return Some(RCV_INVALID_DATA);
                    };
                    let bytes = reply_port.to_le_bytes();
                    if unsafe { write(process.host_context, port_address, bytes.as_ptr(), 4) } != 0
                    {
                        return Some(RCV_INVALID_DATA);
                    }
                }
            }
            return Some(RCV_TOO_LARGE);
        }
        let reply = &mut buffers.replies[index];
        let mut mappings = [None; 2];
        let mut mapping_count = 0;
        if let Some(payload) = reply.out_of_line {
            for segment in payload.segments().iter().flatten() {
                match copy_out_of_line(process, write, segment.data.bytes()) {
                    Ok(address) => {
                        let field = segment.descriptor_address_offset;
                        reply.bytes[field..field + 8].copy_from_slice(&address.to_le_bytes());
                        mappings[mapping_count] = Some((field, address));
                        mapping_count += 1;
                    }
                    Err(error) => {
                        if let Some(deallocate) = process.vm_deallocate {
                            for (field, address) in mappings[..mapping_count].iter().flatten() {
                                unsafe {
                                    deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                                }
                                reply.bytes[*field..*field + 8].fill(0);
                            }
                        }
                        if error == RCV_BODY_VM_SPACE {
                            buffers.remove_reply(index);
                        }
                        return Some(error);
                    }
                }
            }
        }
        reply.bytes[12..16].copy_from_slice(&reply.port.to_le_bytes());
        encode_trailer(process, &mut reply.bytes, length, trailer, reply.sender);
        if unsafe {
            write(
                process.host_context,
                layout.address,
                reply.bytes.as_ptr(),
                length + trailer,
            )
        } != 0
        {
            if let Some(deallocate) = process.vm_deallocate {
                for (field, address) in mappings[..mapping_count].iter().flatten() {
                    unsafe {
                        deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                    }
                    reply.bytes[*field..*field + 8].fill(0);
                }
            }
            return Some(RCV_INVALID_DATA);
        }
        // Vectored mach_msg2 callers supply an auxiliary receive vector (e.g.
        // libxpc _xpc_pipe_mach_msg). Write the 8-byte empty auxiliary header
        // when space is provided, matching XNU and receive_local_once.
        let empty_auxiliary = [0u8; 8];
        if layout.auxiliary_address != 0
            && layout.auxiliary_capacity >= empty_auxiliary.len()
            && unsafe {
                write(
                    process.host_context,
                    layout.auxiliary_address,
                    empty_auxiliary.as_ptr(),
                    empty_auxiliary.len(),
                )
            } != 0
        {
            if let Some(deallocate) = process.vm_deallocate {
                for (field, address) in mappings[..mapping_count].iter().flatten() {
                    unsafe {
                        deallocate(process.host_context, *address, GUEST_PAGE_SIZE);
                    }
                    reply.bytes[*field..*field + 8].fill(0);
                }
            }
            return Some(RCV_INVALID_DATA);
        }
        if matches!(reply.sender, ReplySender::LocalProcess)
            && word(&reply.bytes, 20) == Some(0x9d8c)
        {
            process
                .core_animation_reply_deliveries
                .fetch_add(1, Ordering::AcqRel);
        }
        buffers.remove_reply(index);
        Some(0)
    })?
}

fn should_unblock_local_only_sync_reply_wait(
    process: &Process,
    port: u32,
    a: &[u64; 8],
    is_port_set: bool,
    is_scene_port: bool,
    timed_wait: bool,
    vector: bool,
    elapsed: Duration,
) -> bool {
    const SYNC_XPC_REPLY_OPTS_MASK: u64 = 0x4_0700_020e;
    if is_port_set
        || is_scene_port
        || timed_wait
        || vector
        || elapsed < Duration::from_millis(200)
        || (a[1] & SYNC_XPC_REPLY_OPTS_MASK) != SYNC_XPC_REPLY_OPTS_MASK
        || a[6] != 0x4000
    {
        return false;
    }
    // `MACH_RCV_SYNC_WAIT` (0x4000) is occasionally used for genuine
    // synchronous replies; only unblock those if they remain completely
    // orphaned (`local-only`, `self_so == 0`, `local_n == 0`) for >= 3s
    // (fixes `lsd` hanging all of SpringBoard at boot on iOS 27.3).
    if (a[1] & 0x4000) != 0 && elapsed < Duration::from_secs(3) {
        return false;
    }
    if process.ports.self_send_once_refs(port) != 0 {
        return false;
    }
    if process.xpc.with(|b| b.local_message_count).unwrap_or(1) != 0 {
        return false;
    }
    crate::mach_hub::MachHub::global().is_local_only_port(process.pid, port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_events_are_bounded_coalesced_and_guest_local() {
        let mut process = Process::new(42, 1, 99);
        let mut memory = [0u8; 8192];
        process.copy_out = Some(write);
        process.host_context = memory.as_mut_ptr().cast();
        let port = process.ports.construct(0x10).unwrap();
        let other = process.ports.construct(0x10).unwrap();
        let set = process.ports.allocate_port_set().unwrap();
        assert_eq!(process.ports.insert_member(port, set), 0);
        assert!(!register_scene_port(&process, 0));
        assert!(!post_scene_event(&process));
        assert!(register_scene_port(&process, port));
        assert!(register_scene_port(&process, port));
        assert!(!register_scene_port(&process, other));
        let mut frame = TrapFrame {
            arguments: [4096, 2, 0, 0, 0, u64::from(set) << 32, 512, 0],
            ..Default::default()
        };
        for _ in 0..10000 { assert!(post_scene_event(&process)); }
        frame.arguments[5] = u64::from(other) << 32;
        assert_eq!(receive_scene_once(&process, &frame), None);
        frame.arguments[5] = u64::from(set) << 32;
        frame.arguments[6] = 24; // needs the minimum 8-byte trailer too
        assert_eq!(receive_scene_once(&process, &frame), Some(RCV_TOO_LARGE));
        frame.arguments[6] = 512;
        frame.arguments[0] = 8190;
        assert_eq!(receive_scene_once(&process, &frame), Some(RCV_INVALID_DATA));
        assert_eq!(scene_event_generations(&process), [10000, 0]);
        frame.arguments[0] = 4096;
        assert_eq!(receive_scene_once(&process, &frame), Some(0));
        assert_eq!(scene_event_generations(&process), [10000, 10000]);
        assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
        assert_eq!(word(&memory[4096..], 4), Some(24));
        assert_eq!(word(&memory[4096..], 8), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(port));
        assert_eq!(word(&memory[4096..], 20), Some(SCENE_EVENT_ID));
        assert_eq!(receive_scene_once(&process, &frame), None);
        // Posting while ordinary transport is claimed must not lose the wake.
        process.xpc.with(|_| assert!(post_scene_event(&process))).unwrap();
        assert_eq!(receive_scene_once(&process, &frame), Some(0));
        assert_eq!(receive_scene_once(&process, &frame), None);
        let mut peer = Process::new(43, 1, 100);
        let mut peer_memory = [0u8; 8192];
        peer.copy_out = Some(write);
        peer.host_context = peer_memory.as_mut_ptr().cast();
        let peer_port = peer.ports.construct(0x10).unwrap();
        assert_eq!(peer_port, port); // names may match, namespaces must not
        assert!(register_scene_port(&peer, peer_port));
        assert!(post_scene_event(&process));
        frame.arguments[5] = u64::from(peer_port) << 32;
        assert_eq!(receive_scene_once(&peer, &frame), None);
        assert!(peer_memory.iter().all(|byte| *byte == 0));
        frame.arguments[5] = u64::from(set) << 32;
        assert_eq!(receive_scene_once(&process, &frame), Some(0));
        process.copy_in = Some(read);
        frame.arguments = [256, 2 | (1 << 32), 2 << 32, 0, 0, u64::from(set) << 32, 0, 0];
        memory[256..264].copy_from_slice(&1024u64.to_le_bytes());
        memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
        memory[276..280].copy_from_slice(&32u32.to_le_bytes());
        assert!(post_scene_event(&process));
        assert_eq!(receive(&process, &frame), Some(0));
        assert_eq!(word(&memory[4096..], 20), Some(SCENE_EVENT_ID));
        assert!(memory[1024..1056].iter().all(|byte| *byte == 0));
        assert_eq!(receive(&process, &frame), None);
        process.stopping.store(true, Ordering::Release);
        assert!(!post_scene_event(&process));
    }

    #[test]
    fn scene_event_copyout_preserves_a_concurrent_post() {
        struct Context {
            memory: [u8; 8192],
            process: *const Process,
            post_on_write: bool,
        }
        unsafe extern "C" fn write_and_post(
            context: *const c_void, address: u64, data: *const u8, size: usize,
        ) -> u32 {
            let context = &mut *(context as *mut Context);
            let result = write(context.memory.as_mut_ptr().cast(), address, data, size);
            if result == 0 && context.post_on_write {
                context.post_on_write = false;
                assert!(post_scene_event(&*context.process));
            }
            result
        }
        let mut process = Process::new(42, 1, 99);
        let mut context = Context { memory: [0; 8192], process: &process, post_on_write: true };
        process.copy_out = Some(write_and_post);
        process.host_context = (&mut context as *mut Context).cast();
        let port = process.ports.construct(0x10).unwrap();
        assert!(register_scene_port(&process, port));
        assert!(post_scene_event(&process));
        let frame = TrapFrame {
            arguments: [4096, 2, 0, 0, 0, u64::from(port) << 32, 512, 0],
            ..Default::default()
        };
        assert_eq!(receive_scene_once(&process, &frame), Some(0));
        assert_eq!(receive_scene_once(&process, &frame), Some(0));
        assert_eq!(receive_scene_once(&process, &frame), None);
    }

    /// Sanitized protocol test for the launchd pipe registration, built from
    /// the on-device wire capture (52 bytes, remote=0x1403, id "w00t").
    /// Locks the raw descriptor tail words so any future capture drift fails
    /// here instead of being mis-decoded. NOTE: under the XNU message.h
    /// layout (LP64 userspace port descriptor = 12 bytes: name, pad1,
    /// pad2:16, disposition@+10, type@+11): descriptor 1 =
    /// MOVE_RECEIVE(disposition 16) of the launchd-side request port,
    /// descriptor 2 = MAKE_SEND(disposition 20) of the client's receive
    /// port. Both are plain PORT type - no fileport anywhere. Earlier
    /// "fileport" and "unknown type 3" readings were hex-transcription
    /// errors, corrected by programmatic decode of the capture.
    #[test]
    fn pipe_registration_wire_capture_decode() {
        let msg = hex(concat!(
            "13001380340000000314000000000000030f00007430307702000000",
            "032500000000000000001000032400000000000000001400"
        ));
        assert_eq!(msg.len(), 52);
        assert_eq!(word(&msg, 4), Some(52)); // msgh_size
        assert_eq!(word(&msg, 8), Some(0x1403)); // remote
        assert_eq!(word(&msg, 12), Some(0)); // msgh_local (fire-and-forget)
        assert_eq!(word(&msg, 20), Some(0x7730_3074)); // "w00t"
        assert_eq!(word(&msg, 24), Some(2)); // descriptor count
                                             // Descriptor 1 @28 (12-byte slot, XNU message.h LP64 layout:
                                             // name u32, pad1 u32, pad2 u16 @+8, disposition u8 @+10, type u8 @+11).
        assert_eq!(word(&msg, 28), Some(0x2503)); // name
        let tail1 = word(&msg, 36).unwrap();
        assert_eq!(tail1, 0x0010_0000);
        assert_eq!(tail1 >> 16 & 0xff, 16); // disposition byte 38 = MOVE_RECEIVE
        assert_eq!(tail1 >> 24 & 0xff, 0x00); // type byte 39 = PORT
                                              // Descriptor 2 @40: MOVE_SEND of the client's receive port.
        assert_eq!(word(&msg, 40), Some(0x2403)); // name
        let tail2 = word(&msg, 48).unwrap();
        assert_eq!(tail2, 0x0014_0000);
        assert_eq!(tail2 >> 16 & 0xff, 20); // disposition byte 50 = MAKE_SEND
        assert_eq!(tail2 >> 24 & 0xff, 0x00); // type byte 51 = PORT
    }

    use std::ffi::c_void;
    use std::sync::atomic::AtomicU64;

    #[test]
    fn untimed_receive_waits_for_a_reply_and_cancels_with_balanced_gate_hooks() {
        use std::sync::atomic::AtomicUsize;
        static LEFT: AtomicUsize = AtomicUsize::new(0);
        static ENTERED: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn leave() {
            LEFT.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn enter() {
            ENTERED.fetch_add(1, Ordering::SeqCst);
        }
        let mut memory = Box::new([0u8; 8192]);
        let mut process = Box::new(Process::new(42, 1, 99));
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let port = process.ports.construct(0x1000).unwrap();
        let address = (&*process as *const Process) as usize;
        let start_receiver = || {
            std::thread::spawn(move || unsafe {
                receive(
                    &*(address as *const Process),
                    &TrapFrame {
                        number: -47,
                        arguments: [4096, 0x4_0700_020e, 0, 0, 0, u64::from(port) << 32, 512, 0],
                        ..Default::default()
                    },
                )
            })
        };
        let wait_until_left = |prior| {
            let deadline = std::time::Instant::now() + Duration::from_secs(1);
            while LEFT.load(Ordering::SeqCst) <= prior {
                assert!(
                    std::time::Instant::now() < deadline,
                    "receiver never released execution gate"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let receiver = start_receiver();
        wait_until_left(0);
        assert!(!receiver.is_finished());
        assert_eq!(
            process
                .xpc
                .with(|b| b.push_reply(
                    port,
                    ReplySender::LocalProcess,
                    |bytes| unavailable_reply(bytes, port)
                )),
            Some(true)
        );
        process.xpc.notify();
        assert_eq!(receiver.join().unwrap(), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(port));
        let prior = LEFT.load(Ordering::SeqCst);
        let receiver = start_receiver();
        wait_until_left(prior);
        process.stopping.store(true, Ordering::Release);
        process.xpc.notify();
        assert_eq!(receiver.join().unwrap(), Some(0x10004005));
        assert_eq!(LEFT.load(Ordering::SeqCst), ENTERED.load(Ordering::SeqCst));
    }

    #[test]
    fn unreplied_single_reply_port_returns_port_died() {
        unsafe extern "C" fn leave() {}
        unsafe extern "C" fn enter() {}
        let mut memory = vec![0u8; 32768];
        let mut process = Process::new(42, 1, 99);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let reply_port = process.ports.construct(0x1000).unwrap();
        let frame = TrapFrame {
            number: -47,
            arguments: [4096, 0x4_0700_020e, 0, 0, 0, u64::from(reply_port) << 32, 0x4000, 0],
            ..Default::default()
        };
        assert_eq!(receive(&process, &frame), Some(0));
        assert_eq!(word(&memory[4096..], 20), Some(71));
    }

    #[test]
    fn blocking_receive_wakes_near_short_timer_deadline() {
        use std::time::Instant;
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            let origin = ORIGIN.get_or_init(Instant::now);
            unsafe { *output = origin.elapsed().as_nanos() as u64 + 1_000_000 };
            0
        }
        unsafe extern "C" fn leave() {}
        unsafe extern "C" fn enter() {}
        let mut memory = [0u8; 8192];
        let mut process = Process::new(42, 1, 99);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        process.clock = Some(clock);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        let timer = process.ports.construct_timer().unwrap();
        let set = process.ports.allocate_port_set().unwrap();
        assert_eq!(process.ports.insert_member(timer, set), 0);
        let mut now = 0u64;
        assert_eq!(unsafe { clock(std::ptr::null(), 0, &mut now) }, 0);
        assert_eq!(process.ports.arm_timer(timer, now + 3_000_000), 0);
        let frame = TrapFrame {
            number: -47,
            arguments: [4096, 0x0700_420e, 0, 0, 0, u64::from(set) << 32, 512, 0],
            ..Default::default()
        };
        let started = Instant::now();
        assert_eq!(receive(&process, &frame), Some(0));
        assert!(started.elapsed() < Duration::from_millis(15));
    }

    #[test]
    fn ready_sources_are_fair_per_receiver_and_keep_failed_delivery() {
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            unsafe { *output = 100 }; 0
        }
        let mut memory = Box::new([0u8; 8192]);
        let mut process = Box::new(Process::new(42, 1, 99));
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.clock = Some(clock);
        let scene = process.ports.construct(0x10).unwrap();
        let timer = process.ports.construct_timer().unwrap();
        let local = process.ports.construct(0x10).unwrap();
        let set = process.ports.allocate_port_set().unwrap();
        for member in [scene, timer, local] { assert_eq!(process.ports.insert_member(member, set), 0); }
        assert!(register_scene_port(&process, scene));
        for (i, value) in [0x13, 24, local, 0, 0, 0x1234u32].into_iter().enumerate() {
            put(&mut memory[..], 512 + i * 4, value);
        }
        let mut frame = TrapFrame { number: -47,
            arguments: [8190, 0x102, 0, 0, 0, u64::from(set) << 32, 512, 0],
            ..Default::default() };
        assert!(post_scene_event(&process));
        assert_eq!(receive_ready(&process, &frame, false), Some(RCV_INVALID_DATA));
        assert_eq!(process.ports.receive_cursor(set), 0);
        frame.arguments[0] = 4096;
        assert_eq!(receive_ready(&process, &frame, false), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(scene));
        process.ports.arm_timer(timer, 100);
        assert!(post_scene_event(&process));
        let before_failure = process.ports.receive_cursor(set);
        frame.arguments[6] = 24;
        assert_eq!(receive_ready(&process, &frame, false), Some(RCV_TOO_LARGE));
        assert_eq!(process.ports.timer_deadline(timer), Some(100));
        assert_eq!(process.ports.receive_cursor(set), before_failure);
        frame.arguments[6] = 512;
        assert_eq!(receive_ready(&process, &frame, false), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(timer));
        // All three producers remain ready. A fixed scene-first or timer-first
        // policy starves another real source indefinitely in this replay.
        for _ in 0..3 {
            for expected in [local, scene, timer] {
                assert!(post_scene_event(&process));
                process.ports.arm_timer(timer, 100);
                if !local_message_waiting(&process, local) {
                    assert_eq!(send_local(&process, &frame, 512, 24), 0);
                }
                assert_eq!(receive_ready(&process, &frame, false), Some(0));
                assert_eq!(word(&memory[4096..], 12), Some(expected));
            }
        }
        let other = process.ports.allocate_port_set().unwrap();
        process.ports.set_receive_cursor(other, 3);
        assert_eq!(process.ports.receive_cursor(set), 2);
        process.ports.discard_unpublished(other);
        let replacement = process.ports.allocate_port_set().unwrap();
        assert_eq!(replacement >> 8, other >> 8);
        assert_ne!(replacement, other);
        assert_eq!(process.ports.receive_cursor(replacement), 0);
        process.ports.set_receive_cursor(other, 3);
        assert_eq!(process.ports.receive_cursor(replacement), 0);
    }

    #[test]
    fn mach_timer_expiry_is_delivered_once_and_disarmed_only_after_copyout() {
        static NOW: AtomicU64 = AtomicU64::new(0);
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            unsafe { *output = NOW.load(Ordering::SeqCst) };
            0
        }
        let mut memory = Box::new([0u8; 8192]);
        let mut process = Box::new(Process::new(42, 1, 99));
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_out = Some(write);
        process.clock = Some(clock);
        let timer = process.ports.construct_timer().unwrap();
        process.ports.arm_timer(timer, 100);
        let mut frame = TrapFrame {
            number: -47,
            arguments: [4096, 2, 0, 0, 0, u64::from(timer) << 32, 512, 0],
            ..Default::default()
        };
        NOW.store(99, Ordering::SeqCst);
        assert_eq!(receive_timer_once(&process, &frame), None);
        NOW.store(100, Ordering::SeqCst);
        assert_eq!(receive_timer_once(&process, &frame), Some(0));
        assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
        assert_eq!(word(&memory[4096..], 4), Some(48));
        assert_eq!(word(&memory[4096..], 8), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(timer));
        assert_eq!(word(&memory[4096..], 20), Some(0));
        assert_eq!(process.ports.timer_deadline(timer), None);
        assert_eq!(receive_timer_once(&process, &frame), None);
        process.ports.arm_timer(timer, 100);
        frame.arguments[6] = 47;
        assert_eq!(receive_timer_once(&process, &frame), Some(RCV_TOO_LARGE));
        assert_eq!(process.ports.timer_deadline(timer), Some(100));
    }

    #[test]
    fn mach_timer_port_set_delivery_preserves_members_and_overwrite_buffers() {
        unsafe extern "C" fn clock(_context: *const c_void, _kind: u32, output: *mut u64) -> u32 {
            unsafe { *output = 100 };
            0
        }
        let mut memory = Box::new([0u8; 8192]);
        let mut process = Box::new(Process::new(42, 1, 99));
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.clock = Some(clock);
        let timer = process.ports.construct_timer().unwrap();
        let unrelated = process.ports.construct_timer().unwrap();
        let set = process.ports.allocate_port_set().unwrap();
        let empty_set = process.ports.allocate_port_set().unwrap();
        assert_eq!(process.ports.insert_member(timer, set), 0);
        assert_eq!(process.ports.arm_timer(timer, 100), 0);
        assert_eq!(process.ports.arm_timer(unrelated, 1), 0);
        let mut frame = TrapFrame {
            number: -47,
            arguments: [4096, 2 | (3 << 24), 0, 0, 0, u64::from(set) << 32, 512, 0],
            ..Default::default()
        };
        assert_eq!(receive_ready(&process, &frame, false), Some(0));
        // XNU ipc_kmsg_copyout_header flips the send header's destination
        // into the receive header's local port, not its remote/reply port.
        assert_eq!(word(&memory[4096..], 0), Some(17 << 8));
        assert_eq!(word(&memory[4096..], 4), Some(48));
        assert_eq!(word(&memory[4096..], 8), Some(0));
        assert_eq!(word(&memory[4096..], 12), Some(timer));
        assert_eq!(word(&memory[4096..], 52), Some(52));
        assert_eq!(word(&memory[4096..], 64), Some(1)); // kernel security token {0,1}
        assert!(memory[4164..4196].iter().all(|byte| *byte == 0)); // kernel audit token
        assert_eq!(process.ports.timer_deadline(timer), None);
        assert_eq!(process.ports.timer_deadline(unrelated), Some(1));
        assert!(process.ports.port_set_contains(set, timer));
        assert_eq!(receive_ready(&process, &frame, false), None);
        frame.arguments[5] = u64::from(empty_set) << 32;
        assert_eq!(receive_ready(&process, &frame, false), None);

        process.ports.arm_timer(timer, 100);
        frame.arguments = [
            256,
            2 | (1 << 32),
            2 << 32,
            0,
            0,
            u64::from(set) << 32,
            0,
            0,
        ];
        memory[256..264].copy_from_slice(&1024u64.to_le_bytes());
        memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
        memory[276..280].copy_from_slice(&55u32.to_le_bytes());
        assert_eq!(receive_ready(&process, &frame, true), Some(RCV_TOO_LARGE));
        assert_eq!(process.ports.timer_deadline(timer), Some(100));
        memory[276..280].copy_from_slice(&56u32.to_le_bytes());
        memory[264..272].copy_from_slice(&8190u64.to_le_bytes());
        assert_eq!(
            receive_ready(&process, &frame, true),
            Some(RCV_INVALID_DATA)
        );
        assert_eq!(process.ports.timer_deadline(timer), Some(100));
        memory[264..272].copy_from_slice(&4096u64.to_le_bytes());
        assert_eq!(process.timer_deliveries.load(Ordering::Acquire), 1);
        assert_eq!(receive_ready(&process, &frame, true), Some(0));
        assert_eq!(process.timer_deliveries.load(Ordering::Acquire), 2);
        assert_eq!(word(&memory[4096..], 12), Some(timer));
        assert_eq!(word(&memory[4096..], 52), Some(8));
        assert!(memory[1024..1080].iter().all(|byte| *byte == 0));
        assert_eq!(receive_ready(&process, &frame, true), None);
    }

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
            super::super::ipc::message2(&process, &asynchronous),
            Some(0)
        );
        process.xpc.with(|buffers| {
            assert_eq!(buffers.reply_count, 0);
            assert_eq!(buffers.local_message_count, 0);
        });

        let reply_port = process.ports.construct(0x10).unwrap();
        let synchronous = vector(&mut memory, remote, reply_port, 0x1234, 0x1513, &[]);
        assert_eq!(super::super::ipc::message2(&process, &synchronous), Some(0));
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
        assert_eq!(super::super::ipc::message2(&process, &send), Some(0));
        let service = process.bootstrap_namespace
            .get_service_by_name("com.apple.coreanimation.render-server").unwrap();
        assert_eq!(service.mach_diagnostics(0x9d28), [1, 1, 1]);
        let receive = TrapFrame {
            number: -47,
            arguments: [4096, 2, 0, 0, 0, u64::from(reply_port) << 32, 1104, 0],
            ..Default::default()
        };
        assert_eq!(super::super::ipc::message2(&process, &receive), Some(0));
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
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(INVALID_DATA));
        put(&mut host.memory, 4, 0);
        let mut too_small = frame;
        too_small.arguments[6] = 63;
        assert_eq!(super::super::ipc::message2(&process, &too_small), Some(RCV_TOO_LARGE));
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
            assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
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
        let bootstrap = super::super::ipc::bootstrap_service(&process).unwrap();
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
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(INVALID_DATA));
        put(&mut memory, 40, 0);
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(RCV_TOO_LARGE));
        let required_size = word(&memory, 4).unwrap();
        assert_eq!(required_size, 60);
        assert_eq!(word(&memory, 20), Some(id));
        frame.arguments[1] = 0x4_0311_0202;
        frame.arguments[2] = (u64::from(required_size) << 32) | u64::from(bits);
        frame.arguments[6] = u64::from(required_size) + 52;
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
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
        let bootstrap = super::super::ipc::bootstrap_service(&process).unwrap();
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
            assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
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
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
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
        assert_eq!(super::super::ipc::message2(&process, &drain_frame), Some(0));
        assert_eq!(word(&memory[4096..], 20), Some(0x7730_3074));
        let frame = vector(&mut memory, peer, reply, 0x4000_0000, 0x1513, &batch(1));
        memory[24..32].copy_from_slice(&6000u64.to_le_bytes());
        put(&mut memory, 40, 40);
        put(&mut memory, 6000, 40);
        put(&mut memory, 6004, 1); // reserved auxiliary header must be zero
        assert_eq!(
            super::super::ipc::message2(&process, &frame),
            Some(INVALID_DATA)
        );
        put(&mut memory, 6004, 0);
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(0));
        let mut receive = TrapFrame {
            number: -47,
            arguments: [4096, 0x4_0700_420e, 0, 0, 0, u64::from(reply) << 32, 4, 0],
            ..Default::default()
        };
        assert_eq!(
            super::super::ipc::message2(&process, &receive),
            Some(RCV_TOO_LARGE)
        );
        receive.arguments[6] = 1024;
        receive.arguments[0] = 8192;
        assert_eq!(
            super::super::ipc::message2(&process, &receive),
            Some(RCV_INVALID_DATA)
        );
        receive.arguments[0] = 4096;
        receive.arguments[5] = u64::from(client) << 32;
        assert_eq!(
            super::super::ipc::message2(&process, &receive),
            Some(0x10004003)
        );
        receive.arguments[5] = u64::from(reply) << 32;
        assert_eq!(super::super::ipc::message2(&process, &receive), Some(0));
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
        assert_eq!(super::super::ipc::message2(&process, &receive), Some(0));
        assert_eq!(
            super::super::ipc::message2(&process, &receive),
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

        let bootstrap = super::super::ipc::bootstrap_service(&process).unwrap();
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
        assert_eq!(super::super::ipc::message2(&process, &frame), Some(RCV_TOO_LARGE));
        assert_eq!(word(&memory[msg_addr..], 4), Some(116));

        // Retry receive-only with vectors[0].rcv_size = 0xb8 (116 + 68).
        put(&mut memory[vec_addr..], 20, 0xb8);
        let mut retry = frame;
        retry.arguments[1] &= !1; // clear MACH_SEND_MSG
        assert_eq!(super::super::ipc::message2(&process, &retry), Some(0));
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

    #[test]
    fn trailer_ctx_populates_mach_port_context_and_guard() {
        let process = Process::new(1000, 1, 1);
        let guarded = process.ports.construct(0x10).unwrap();
        assert!(process.ports.set_guard(guarded, 0x0000_61a0_1234_5678));
        assert_eq!(
            process.ports.get_context(guarded),
            Ok(0x0000_61a0_1234_5678)
        );
        let mut msg = [0u8; 24 + 68];
        msg[12..16].copy_from_slice(&guarded.to_le_bytes());
        encode_trailer(&process, &mut msg, 24, 60, ReplySender::LocalProcess);
        assert_eq!(
            u64::from_le_bytes(msg[24 + 52..24 + 60].try_into().unwrap()),
            0x0000_61a0_1234_5678
        );

        let mut vpm = [0u8; 24 + 68];
        encode_trailer_explicit(&mut vpm, 24, 68, 501, 1001, 1001, 0x0000_61b0_cafe_babe);
        assert_eq!(
            u64::from_le_bytes(vpm[24 + 52..24 + 60].try_into().unwrap()),
            0x0000_61b0_cafe_babe
        );
    }

    #[test]
    fn requested_trailer_supports_all_mach_trailer_formats_zero_through_seven() {
        let expected = [
            (0u64, Some(8usize)),
            (1, Some(12)),
            (2, Some(20)),
            (3, Some(52)),
            (4, Some(60)),
            (5, Some(68)),
            (6, Some(68)),
            (7, Some(68)),
            (8, None),
            (255, None),
        ];
        for (format, size) in expected {
            assert_eq!(requested_trailer(format << 24), size, "format={format}");
        }
    }

    #[test]
    fn mach_rcv_timeout_with_nonzero_ms_waits_and_times_out_or_wakes_and_supports_one_vector() {
        unsafe extern "C" fn noop_gate() {}

        let mut memory = [0u8; 8192];
        let mut process = Process::new(1001, 1, 1);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        process.wait_leave = Some(noop_gate);
        process.wait_enter = Some(noop_gate);

        let recv_port = process.ports.construct(0x10).unwrap();
        // 1. Timed receive with 30ms timeout on empty port waits >=25ms and returns MACH_RCV_TIMED_OUT.
        let vec_addr = 512usize;
        let rx_buf = 1024usize;
        memory[vec_addr..vec_addr + 8].copy_from_slice(&(rx_buf as u64).to_le_bytes());
        memory[vec_addr + 8..vec_addr + 16].copy_from_slice(&0u64.to_le_bytes());
        put(&mut memory[vec_addr..], 16, 0);
        put(&mut memory[vec_addr..], 20, 256);

        let timed_vec_frame = TrapFrame {
            number: -47,
            arguments: [
                vec_addr as u64,
                0x1_0000_0102 | (7 << 24), // MACH64_MSG_VECTOR | MACH_RCV_MSG | MACH_RCV_TIMEOUT
                (1u64 << 32),              // nvec = 1
                0,
                0,
                u64::from(recv_port) << 32,
                1,
                30, // 30ms timeout
            ],
            ..Default::default()
        };
        let t0 = std::time::Instant::now();
        assert_eq!(receive(&process, &timed_vec_frame), Some(0x1000_4003));
        assert!(t0.elapsed() >= Duration::from_millis(20));

        // 2. Same 1-vector receive wakes immediately once a local message is queued.
        let send_buf = 2048usize;
        put(&mut memory[send_buf..], 0, 19); // COPY_SEND
        put(&mut memory[send_buf..], 4, 24);
        put(&mut memory[send_buf..], 8, recv_port);
        put(&mut memory[send_buf..], 20, 0x1234);
        assert_eq!(send_local(&process, &TrapFrame::default(), send_buf as u64, 24), 0);
        assert_eq!(receive(&process, &timed_vec_frame), Some(0));
        assert_eq!(word(&memory[rx_buf..], 20), Some(0x1234));
    }

    #[test]
    fn receive_vpm_once_writes_size_for_8_byte_rcv_large_probe_and_keeps_message() {
        let mut memory = [0u8; 8192];
        let mut process = Process::new(1002, 1, 1);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let recv_port = process.ports.construct(0x10).unwrap();

        let mut msg_bytes = vec![0u8; 64];
        put(&mut msg_bytes, 0, 0x1200);
        put(&mut msg_bytes, 4, 64);
        put(&mut msg_bytes, 12, recv_port);
        put(&mut msg_bytes, 20, 0x5678);
        assert!(process.vpm_inbox.push(crate::mach_hub::DeliveredMessage {
            dest_port: recv_port,
            bytes: msg_bytes,
            ool_segments: Vec::new(),
            auxiliary: Vec::new(),
            sender_pid: 1,
            sender_uid: 0,
            sender_tid: 1,
        }));

        let probe_addr = 1024u64;
        let probe_frame = TrapFrame {
            number: -47,
            arguments: [
                probe_addr,
                2 | RCV_LARGE | RCV_LARGE_IDENTITY | (7 << 24),
                0,
                0,
                0,
                u64::from(recv_port) << 32,
                8,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(receive_vpm_once(&process, &probe_frame), Some(RCV_TOO_LARGE));
        assert_eq!(word(&memory[probe_addr as usize..], 4), Some(64));

        let full_addr = 2048u64;
        let full_frame = TrapFrame {
            number: -47,
            arguments: [
                full_addr,
                2 | (7 << 24),
                0,
                0,
                0,
                u64::from(recv_port) << 32,
                256,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(receive_vpm_once(&process, &full_frame), Some(0));
        assert_eq!(word(&memory[full_addr as usize..], 20), Some(0x5678));
    }

    #[test]
    fn request_notification_sim_handles_send_possible_dead_name_and_error_send_once() {
        let mut memory = [0u8; 8192];
        let mut process = Process::new(1003, 1, 1);
        process.host_context = memory.as_mut_ptr().cast();
        process.copy_in = Some(read);
        process.copy_out = Some(write);
        let notify = process.ports.construct(0).unwrap();
        let target = process.ports.construct(0x10).unwrap();

        // 1. SEND_POSSIBLE (66) with sync=1 immediately enqueues MACH_NOTIFY_SEND_POSSIBLE (66).
        assert_eq!(
            request_notification_sim(&process, target, 66, 1, notify, 21),
            Ok(0)
        );
        let rx_frame = TrapFrame {
            number: -47,
            arguments: [
                2048,
                2 | (7 << 24),
                0,
                0,
                0,
                u64::from(notify) << 32,
                256,
                0,
            ],
            ..Default::default()
        };
        assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
        assert_eq!(word(&memory[2048..], 20), Some(66));
        assert_eq!(word(&memory[2048..], 32), Some(target));

        // 2. Kill target receive right leaving a DEAD_NAME slot, then request SEND_POSSIBLE (66):
        //    must increment dead_name refs and immediately enqueue MACH_NOTIFY_DEAD_NAME (72).
        assert_eq!(process.ports.destruct_relaxed_with_rescue(target, 0, false), 0);
        assert_eq!(process.ports.port_type(target), Ok(1 << 20));
        assert_eq!(
            process.ports.get_refs(target, super::super::abi::MachPortRight::DeadName),
            Ok(1)
        );
        assert_eq!(
            request_notification_sim(&process, target, 66, 0, notify, 21),
            Ok(0)
        );
        assert_eq!(
            process.ports.get_refs(target, super::super::abi::MachPortRight::DeadName),
            Ok(2)
        );
        assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
        assert_eq!(word(&memory[2048..], 20), Some(72));
        assert_eq!(word(&memory[2048..], 32), Some(target));

        // 3. DEAD_NAME (72) on an already-dead target returns InvalidArgument (4) AND fires
        //    MACH_NOTIFY_SEND_ONCE (71) onto notify.
        assert_eq!(
            request_notification_sim(&process, target, 72, 0, notify, 21),
            Err(4)
        );
        assert_eq!(receive_local_once(&process, &rx_frame), Some(0));
        assert_eq!(word(&memory[2048..], 20), Some(71));
    }

    #[test]
    fn local_only_sync_xpc_reply_wait_unblocks_only_matching_biometrickit_shape() {
        let process = Process::new(91042, 1, 1);
        let port = process.ports.construct(0x10).unwrap();
        let sync_reply_args = [
            0x7f00_1000,
            0x4_0700_020e,
            0,
            0,
            0,
            u64::from(port) << 32,
            0x4000,
            0,
        ];
        // Too early (< 200ms) -> keep waiting.
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            false,
            false,
            false,
            Duration::from_millis(199),
        ));
        // Exact `_dispatch_mach_send_and_wait_for_reply` local-only shape >= 200ms -> unblock.
        assert!(should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            false,
            false,
            false,
            Duration::from_millis(200),
        ));
        // Port set / scene port / timed wait / vector / wrong rcv_size -> never unblock.
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            true,
            false,
            false,
            false,
            Duration::from_secs(5),
        ));
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            true,
            false,
            false,
            Duration::from_secs(5),
        ));
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            false,
            true,
            false,
            Duration::from_secs(5),
        ));
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            false,
            false,
            true,
            Duration::from_secs(5),
        ));
        let mut wrong_size = sync_reply_args;
        wrong_size[6] = 0x1000;
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &wrong_size,
            false,
            false,
            false,
            false,
            Duration::from_secs(5),
        ));
        // If the port has a local send-once right, a local sender can still reply -> do not unblock.
        assert_eq!(process.ports.insert_send_once(port), 0);
        assert!(!should_unblock_local_only_sync_reply_wait(
            &process,
            port,
            &sync_reply_args,
            false,
            false,
            false,
            false,
            Duration::from_secs(5),
        ));
    }
}
