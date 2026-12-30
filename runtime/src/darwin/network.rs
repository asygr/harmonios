//! Darwin BSD socket ABI adapter.
//!
//! The guest descriptor table owns every host socket. Native callbacks receive
//! only registered host descriptors and platform-neutral addresses; guest
//! pointers are always accessed through the checked copy-in/copy-out boundary.
use super::{Process, TrapFrame};
use crate::vfs::{DescriptorKind, DescriptorLease};

mod readiness;
pub(crate) use readiness::{socket_readiness, POLLERR, POLLHUP, POLLIN, POLLOUT};
pub use readiness::{HmNetPollFd, NetPoll, NetSocketError};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Clone, Copy, Debug, Default)]
struct SocketFcntlState {
    host_fd: i32,
    fd_flags: u32,
    owner_pid: i32,
    nosigpipe: bool,
    confined: bool,
    status_flags: u64,
}

static SOCKET_FCNTL_MAP: OnceLock<Mutex<HashMap<(usize, u32), SocketFcntlState>>> = OnceLock::new();

fn socket_fcntl_map() -> &'static Mutex<HashMap<(usize, u32), SocketFcntlState>> {
    SOCKET_FCNTL_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn process_key(process: &Process) -> usize {
    Arc::as_ptr(&process.vpm_inbox) as usize
}

pub(crate) fn on_close_fd(process: &Process, guest: u32) {
    if let Some(map) = SOCKET_FCNTL_MAP.get() {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(process_key(process), guest));
    }
}

pub(crate) fn on_process_exit(process: &Process) {
    if let Some(map) = SOCKET_FCNTL_MAP.get() {
        let key = process_key(process);
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|&(proc_key, _), _| proc_key != key);
    }
}

fn reset_socket_fcntl_state(process: &Process, guest: u32, host_fd: i32) {
    let mut map = socket_fcntl_map().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(
        (process_key(process), guest),
        SocketFcntlState {
            host_fd,
            ..Default::default()
        },
    );
}

const IO_CAPACITY: usize = 4096;
const EFAULT: u32 = 14;
const EINVAL: u32 = 22;
const EMFILE: u32 = 24;
const ESPIPE: u32 = 29;
const ENOTSOCK: u32 = 38;
const EPROTOTYPE: u32 = 41;
const EPROTONOSUPPORT: u32 = 43;
const ENOTSUP: u32 = 45;
const EAFNOSUPPORT: u32 = 47;
const ENOSYS: u32 = 78;
const EBADF: u32 = 9;
const EIO: u32 = 5;

/// Stable C ABI address. `port` is in host byte order; address bytes remain in
/// network order. Family values are Darwin's stable AF_INET/AF_INET6 values.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HmNetAddress {
    pub family: u8,
    pub address: [u8; 16],
    pub port: u16,
    pub scope_id: u32,
}

pub type NetSocketCreate = unsafe extern "C" fn(*const c_void, u32, u32, u32, *mut i32) -> u32;
pub type NetConnect = unsafe extern "C" fn(*const c_void, i32, *const HmNetAddress) -> u32;
pub type NetSend = unsafe extern "C" fn(
    *const c_void,
    i32,
    *const u8,
    usize,
    u32,
    *const HmNetAddress,
    *mut usize,
) -> u32;
pub type NetReceive = unsafe extern "C" fn(
    *const c_void,
    i32,
    *mut u8,
    usize,
    u32,
    *mut HmNetAddress,
    *mut usize,
) -> u32;
// NetSend/NetReceive report one host POSIX operation. On a nonzero errno the
// callback must leave count=0; POSIX cannot report error+progress through this
// ABI, so the adapter never discards an advertised partial count.
pub type NetShutdown = unsafe extern "C" fn(*const c_void, i32, u32) -> u32;
pub type NetFcntl = unsafe extern "C" fn(*const c_void, i32, u32, u64, *mut u64) -> u32;

struct HostGate {
    enter: Option<unsafe extern "C" fn()>,
}

impl HostGate {
    fn new(process: &Process) -> Self {
        let (leave, enter) = (process.wait_leave, process.wait_enter);
        if let (Some(leave), Some(_)) = (leave, enter) {
            unsafe { leave() };
            Self { enter }
        } else {
            Self { enter: None }
        }
    }
}

impl Drop for HostGate {
    fn drop(&mut self) {
        if let Some(enter) = self.enter {
            unsafe { enter() };
        }
    }
}

fn copy_in(process: &Process, address: u64, output: &mut [u8]) -> Result<(), u32> {
    if output.is_empty() {
        return Ok(());
    }
    if address == 0 || address.checked_add(output.len() as u64).is_none() {
        return Err(EFAULT);
    }
    let read = process.copy_in.ok_or(EFAULT)?;
    if unsafe {
        read(
            process.host_context,
            address,
            output.as_mut_ptr(),
            output.len(),
        )
    } == 0
    {
        Ok(())
    } else {
        Err(EFAULT)
    }
}

fn copy_out(process: &Process, address: u64, input: &[u8]) -> Result<(), u32> {
    if input.is_empty() {
        return Ok(());
    }
    if address == 0 || address.checked_add(input.len() as u64).is_none() {
        return Err(EFAULT);
    }
    let write = process.copy_out.ok_or(EFAULT)?;
    if unsafe { write(process.host_context, address, input.as_ptr(), input.len()) } == 0 {
        Ok(())
    } else {
        Err(EFAULT)
    }
}

fn host_socket<'a>(process: &'a Process, raw: u64) -> Result<DescriptorLease<'a>, u32> {
    let guest = u32::try_from(raw).map_err(|_| EBADF)?;
    let close = process.close.ok_or(ENOSYS)?;
    let lease = process
        .files
        .lease(guest, process.host_context, Some(close))
        .ok_or(EBADF)?;
    if lease.kind() != DescriptorKind::Socket {
        return Err(ENOTSOCK);
    }
    Ok(lease)
}

fn read_address(process: &Process, pointer: u64, length: u64) -> Result<HmNetAddress, u32> {
    // XNU sockaddr_in is 16 bytes; sockaddr_in6 is 28 bytes.
    if pointer == 0 {
        return Err(EINVAL);
    }
    if length == 28 {
        let mut bytes = [0u8; 28];
        copy_in(process, pointer, &mut bytes)?;
        if bytes[1] != 30 {
            return Err(EAFNOSUPPORT);
        }
        let mut address = HmNetAddress {
            family: 30,
            address: [0; 16],
            port: u16::from_be_bytes([bytes[2], bytes[3]]),
            scope_id: u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]),
        };
        address.address.copy_from_slice(&bytes[8..24]);
        return Ok(address);
    }
    if length != 16 {
        return Err(if length > 128 { 63 } else { EINVAL });
    }
    let mut bytes = [0u8; 16];
    copy_in(process, pointer, &mut bytes)?;
    // Stream sockets translate legacy AF_UNSPEC to AF_INET in XNU. Other
    // families are rejected before any host sockaddr is constructed.
    if bytes[1] != 0 && bytes[1] != 2 {
        return Err(EAFNOSUPPORT);
    }
    let mut address = HmNetAddress {
        family: 2,
        port: u16::from_be_bytes([bytes[2], bytes[3]]),
        ..Default::default()
    };
    address.address[..4].copy_from_slice(&bytes[4..8]);
    Ok(address)
}

fn darwin_address(address: &HmNetAddress) -> Result<[u8; 16], u32> {
    if address.family != 2 {
        return Err(EAFNOSUPPORT);
    }
    let mut bytes = [0u8; 16];
    bytes[0] = 16;
    bytes[1] = 2;
    bytes[2..4].copy_from_slice(&address.port.to_be_bytes());
    bytes[4..8].copy_from_slice(&address.address[..4]);
    Ok(bytes)
}

fn create(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_create(process, frame) {
        return res;
    }
    let (domain, kind, protocol) = (
        frame.arguments[0] as u32,
        frame.arguments[1] as u32,
        frame.arguments[2] as u32,
    );
    if domain != 2 && domain != 30 {
        return Err(EAFNOSUPPORT);
    }
    match kind {
        1 => {
            if protocol != 0 && protocol != 6 {
                return Err(EPROTONOSUPPORT);
            }
        }
        2 => {
            let valid_dgram_proto = protocol == 0
                || protocol == 17
                || (domain == 2 && protocol == 1)
                || (domain == 30 && protocol == 58);
            if !valid_dgram_proto {
                return Err(EPROTONOSUPPORT);
            }
        }
        _ => return Err(EPROTOTYPE),
    }
    let callback = process.net_socket.ok_or(ENOSYS)?;
    // Socket creation requires the common close ABI so insertion failure and
    // process destruction can never leak an owned host descriptor.
    let close = process.close.ok_or(ENOSYS)?;
    let mut host = -1;
    let _gate = HostGate::new(process);
    let error = unsafe { callback(process.host_context, domain, kind, protocol, &mut host) };
    drop(_gate);
    if error != 0 {
        return Err(error);
    }
    if host < 0 {
        return Err(EIO);
    }
    if let Some(guest) = process.files.insert_socket(host) {
        reset_socket_fcntl_state(process, guest, host);
        return Ok(u64::from(guest));
    }
    unsafe { close(process.host_context, host) };
    Err(EMFILE)
}

fn is_loopback_address(addr: &HmNetAddress) -> bool {
    match addr.family {
        2 => addr.address[0] == 127,
        30 => addr.address[..15].iter().all(|&b| b == 0) && addr.address[15] == 1,
        _ => true,
    }
}

fn connect(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_connect(process, frame) {
        return res;
    }
    // A guest that asks for a socket, then for a connect, and produces no
    // delivery counter at all never reaches the callback: the lease or the
    // address conversion refused first. Record which, since EBADF, ENOTSOCK and
    // a bad address all look the same from outside.
    let host = match host_socket(process, frame.arguments[0]) {
        Ok(host) => host,
        Err(error) => {
            process
                .net_connect_stage
                .store(1, std::sync::atomic::Ordering::Release);
            process
                .net_connect_last_error
                .store(u64::from(error), std::sync::atomic::Ordering::Release);
            return Err(error);
        }
    };
    let address = match read_address(process, frame.arguments[1], frame.arguments[2]) {
        Ok(address) => address,
        Err(error) => {
            process
                .net_connect_stage
                .store(2, std::sync::atomic::Ordering::Release);
            process
                .net_connect_last_error
                .store(u64::from(error), std::sync::atomic::Ordering::Release);
            return Err(error);
        }
    };
    if !is_loopback_address(&address) && !super::iokit_sim::external_network_allowed() {
        return Err(51); // Darwin ENETUNREACH (simulator external network switched off)
    }
    process
        .net_connect_stage
        .store(3, std::sync::atomic::Ordering::Release);
    let Some(callback) = process.net_connect else {
        return Err(ENOSYS);
    };
    let _gate = HostGate::new(process);
    let error = unsafe { callback(process.host_context, host.host(), &address) };
    process
        .net_connects
        .fetch_add(1, std::sync::atomic::Ordering::Release);
    if error == 0 {
        process
            .net_connect_ok
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        Ok(0)
    } else {
        process
            .net_connect_last_error
            .store(u64::from(error), std::sync::atomic::Ordering::Release);
        Err(error)
    }
}

fn send(process: &Process, frame: &TrapFrame, socket_call: bool) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_send(process, frame, socket_call) {
        return res;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let address = if socket_call && frame.arguments[4] != 0 {
        Some(read_address(
            process,
            frame.arguments[4],
            frame.arguments[5],
        )?)
    } else {
        None
    };
    let length = frame.arguments[2];
    if length > i64::MAX as u64 {
        return Err(EINVAL);
    }
    let size = length.min(IO_CAPACITY as u64) as usize;
    let mut bytes = [0u8; IO_CAPACITY];
    copy_in(process, frame.arguments[1], &mut bytes[..size])?;
    let flags = if socket_call {
        frame.arguments[3] as u32
    } else {
        0
    };
    if let Some(ref dest) = address {
        if !is_loopback_address(dest) && !super::iokit_sim::external_network_allowed() {
            return Err(51); // Darwin ENETUNREACH (simulator external network switched off)
        }
    }
    let callback = process.net_send.ok_or(ENOSYS)?;
    let mut count = 0usize;
    let _gate = HostGate::new(process);
    let error = unsafe {
        callback(
            process.host_context,
            host.host(),
            bytes.as_ptr(),
            size,
            flags,
            address.as_ref().map_or(std::ptr::null(), |value| value),
            &mut count,
        )
    };
    if error != 0 {
        return Err(error);
    }
    if count > size {
        return Err(EIO);
    }
    Ok(count as u64)
}

fn receive(process: &Process, frame: &TrapFrame, socket_call: bool) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_receive(process, frame, socket_call) {
        return res;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let source_pointer = if socket_call { frame.arguments[4] } else { 0 };
    let source_length_pointer = if socket_call { frame.arguments[5] } else { 0 };
    let mut source_capacity = 0u32;
    if source_length_pointer != 0 {
        let mut bytes = [0u8; 4];
        copy_in(process, source_length_pointer, &mut bytes)?;
        source_capacity = u32::from_le_bytes(bytes);
    }
    let length = frame.arguments[2];
    if length > i64::MAX as u64 {
        return Err(EINVAL);
    }
    let size = length.min(IO_CAPACITY as u64) as usize;
    let mut bytes = [0u8; IO_CAPACITY];
    let mut source = HmNetAddress::default();
    let flags = if socket_call {
        frame.arguments[3] as u32
    } else {
        0
    };
    if flags & 0x40 != 0 && length > IO_CAPACITY as u64 {
        // TODO: segment MSG_WAITALL requests larger than the trap-safe staging
        // buffer. Do not silently turn a full-wait request into a short read.
        return Err(ENOTSUP);
    }
    let callback = process.net_receive.ok_or(ENOSYS)?;
    let mut count = 0usize;
    let _gate = HostGate::new(process);
    let error = unsafe {
        callback(
            process.host_context,
            host.host(),
            bytes.as_mut_ptr(),
            size,
            flags,
            if source_pointer == 0 {
                std::ptr::null_mut()
            } else {
                &mut source
            },
            &mut count,
        )
    };
    drop(_gate);
    if error != 0 {
        return Err(error);
    }
    if count > size {
        return Err(EIO);
    }
    copy_out(process, frame.arguments[1], &bytes[..count])?;
    if source_pointer != 0 {
        let actual_length = if source.family == 0 || source_capacity == 0 {
            0usize
        } else {
            let mut address = [0u8; 28];
            let address_len = darwin_address_any(&source, &mut address)?;
            let copied = (source_capacity as usize).min(address_len);
            copy_out(process, source_pointer, &address[..copied])?;
            address_len
        };
        if source_length_pointer != 0 {
            copy_out(
                process,
                source_length_pointer,
                &(actual_length as u32).to_le_bytes(),
            )?;
        }
    }
    Ok(count as u64)
}

fn shutdown(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_shutdown(process, frame) {
        return res;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let how = frame.arguments[1] as u32;
    if how > 2 {
        return Err(EINVAL);
    }
    let callback = process.net_shutdown.ok_or(ENOSYS)?;
    let _gate = HostGate::new(process);
    let error = unsafe { callback(process.host_context, host.host(), how) };
    if error == 0 {
        Ok(0)
    } else {
        Err(error)
    }
}

fn host_errno_to_darwin(errno: i32) -> u32 {
    if cfg!(target_os = "macos") {
        return errno.max(1) as u32;
    }
    match errno {
        11 => 35,  // EAGAIN / EWOULDBLOCK
        13 => 13,  // EACCES
        22 => 22,  // EINVAL
        24 => 24,  // EMFILE
        88 => 38,  // ENOTSOCK
        95 => 45,  // EOPNOTSUPP
        97 => 47,  // EAFNOSUPPORT
        98 => 48,  // EADDRINUSE
        99 => 49,  // EADDRNOTAVAIL
        103 => 53, // ECONNABORTED
        104 => 54, // ECONNRESET
        106 => 56, // EISCONN
        107 => 57, // ENOTCONN
        111 => 61, // ECONNREFUSED
        115 => 36, // EINPROGRESS
        other if other > 0 => other as u32,
        _ => EIO,
    }
}

fn host_sockaddr_in(address: &HmNetAddress) -> [u8; 16] {
    let mut sa = [0u8; 16];
    if cfg!(target_os = "macos") {
        sa[0] = 16;
        sa[1] = 2; // AF_INET
    } else {
        // Linux / HarmonyOS: u16 sin_family = AF_INET (2) in little-endian.
        sa[0] = 2;
        sa[1] = 0;
    }
    sa[2..4].copy_from_slice(&address.port.to_be_bytes());
    sa[4..8].copy_from_slice(&address.address[..4]);
    sa
}

fn host_sockaddr_in6(address: &HmNetAddress) -> [u8; 28] {
    let mut sa = [0u8; 28];
    if cfg!(target_os = "macos") {
        sa[0] = 28;
        sa[1] = 30; // Darwin AF_INET6
    } else {
        // Linux / HarmonyOS: u16 sin6_family = AF_INET6 (10) in little-endian.
        sa[0] = 10;
        sa[1] = 0;
    }
    sa[2..4].copy_from_slice(&address.port.to_be_bytes());
    sa[8..24].copy_from_slice(&address.address);
    sa[24..28].copy_from_slice(&address.scope_id.to_le_bytes());
    sa
}

fn host_sockaddr_to_darwin(host_addr: &[u8], out: &mut [u8; 28]) -> usize {
    let is_v6 = if cfg!(target_os = "macos") {
        host_addr.len() >= 28 && host_addr[1] == 30
    } else {
        host_addr.len() >= 28 && u16::from_le_bytes([host_addr[0], host_addr[1]]) == 10
    };
    if is_v6 {
        out.fill(0);
        out[0] = 28;
        out[1] = 30; // Darwin AF_INET6
        out[2..28].copy_from_slice(&host_addr[2..28]);
        28
    } else {
        out.fill(0);
        out[0] = 16;
        out[1] = 2; // Darwin AF_INET
        let avail = host_addr.len().min(8);
        if avail > 2 {
            out[2..avail].copy_from_slice(&host_addr[2..avail]);
        }
        16
    }
}

fn bind_socket(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_bind(process, frame) {
        return res;
    }
    extern "C" {
        fn bind(fd: i32, addr: *const u8, len: u32) -> i32;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let address = read_address(process, frame.arguments[1], frame.arguments[2])?;
    let _gate = HostGate::new(process);
    let rc = if address.family == 30 {
        let sa = host_sockaddr_in6(&address);
        unsafe { bind(host.host(), sa.as_ptr(), sa.len() as u32) }
    } else {
        let sa = host_sockaddr_in(&address);
        unsafe { bind(host.host(), sa.as_ptr(), sa.len() as u32) }
    };
    if rc == 0 {
        Ok(0)
    } else {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(5);
        Err(host_errno_to_darwin(err))
    }
}

fn listen_socket(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_listen(process, frame) {
        return res;
    }
    extern "C" {
        fn listen(fd: i32, backlog: i32) -> i32;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let backlog = frame.arguments[1] as i32;
    let _gate = HostGate::new(process);
    let rc = unsafe { listen(host.host(), backlog) };
    if rc == 0 {
        Ok(0)
    } else {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(5);
        Err(host_errno_to_darwin(err))
    }
}

fn accept_socket(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_accept(process, frame) {
        return res;
    }
    extern "C" {
        fn accept(fd: i32, addr: *mut u8, len: *mut u32) -> i32;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let close = process.close.ok_or(ENOSYS)?;
    let addr_ptr = frame.arguments[1];
    let len_ptr = frame.arguments[2];
    let mut guest_cap = 0usize;
    if addr_ptr != 0 && len_ptr != 0 {
        let mut len_bytes = [0u8; 4];
        copy_in(process, len_ptr, &mut len_bytes)?;
        guest_cap = u32::from_le_bytes(len_bytes) as usize;
    }
    let mut host_addr = [0u8; 128];
    let mut host_len: u32 = host_addr.len() as u32;
    let _gate = HostGate::new(process);
    let accepted = unsafe {
        if addr_ptr != 0 && len_ptr != 0 {
            accept(host.host(), host_addr.as_mut_ptr(), &mut host_len)
        } else {
            accept(host.host(), std::ptr::null_mut(), std::ptr::null_mut())
        }
    };
    drop(_gate);
    if accepted < 0 {
        let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(5);
        return Err(host_errno_to_darwin(err));
    }
    let Some(guest) = process.files.insert_socket(accepted) else {
        unsafe { close(process.host_context, accepted) };
        return Err(EMFILE);
    };
    reset_socket_fcntl_state(process, guest, accepted);
    if addr_ptr != 0 && len_ptr != 0 {
        let mut darwin_sa = [0u8; 28];
        let clamped_len = (host_len as usize).min(host_addr.len());
        let sa_len = host_sockaddr_to_darwin(&host_addr[..clamped_len], &mut darwin_sa);
        let write_len = guest_cap.min(sa_len);
        copy_out(process, addr_ptr, &darwin_sa[..write_len])?;
        copy_out(process, len_ptr, &(sa_len as u32).to_le_bytes())?;
    }
    Ok(u64::from(guest))
}

fn setsockopt(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_setsockopt(process, frame) {
        return res;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let level = frame.arguments[1] as u32;
    let optname = frame.arguments[2] as u32;
    // Forward SO_REUSEADDR (Darwin SOL_SOCKET=0xffff, SO_REUSEADDR=0x0004) and
    // IPV6_V6ONLY (Darwin IPPROTO_IPV6=41, IPV6_V6ONLY=27) so dual-stack local
    // servers (e.g. GCDWebServer) can bind IPv4 + IPv6 on the same port.
    let forwarded = if level == 0xffff && optname == 0x0004 {
        Some(if cfg!(target_os = "macos") {
            (0xffff_i32, 0x0004_i32)
        } else {
            (1_i32, 2_i32) // Linux SOL_SOCKET=1, SO_REUSEADDR=2
        })
    } else if level == 41 && optname == 27 {
        Some(if cfg!(target_os = "macos") {
            (41_i32, 27_i32)
        } else {
            (41_i32, 26_i32) // Linux IPPROTO_IPV6=41, IPV6_V6ONLY=26
        })
    } else {
        None
    };
    if let Some((host_level, host_opt)) = forwarded {
        if frame.arguments[3] != 0 && frame.arguments[4] >= 4 {
            let mut val = [0u8; 4];
            if copy_in(process, frame.arguments[3], &mut val).is_ok() {
                extern "C" {
                    fn setsockopt(
                        fd: i32,
                        level: i32,
                        optname: i32,
                        optval: *const u8,
                        optlen: u32,
                    ) -> i32;
                }
                unsafe {
                    setsockopt(host.host(), host_level, host_opt, val.as_ptr(), 4);
                }
            }
        }
    }
    // Accept common socket configuration options (SO_NOSIGPIPE, TCP_NODELAY,
    // SO_KEEPALIVE, buffer sizes, etc.). Host sends already use MSG_NOSIGNAL.
    Ok(0)
}

fn sock_endpoint_name(process: &Process, frame: &TrapFrame, peer: bool) -> Result<u64, u32> {
    #[cfg(unix)]
    if let Some(res) = super::sim_socket::try_endpoint_name(process, frame, peer) {
        return res;
    }
    extern "C" {
        fn getsockname(fd: i32, addr: *mut u8, len: *mut u32) -> i32;
        fn getpeername(fd: i32, addr: *mut u8, len: *mut u32) -> i32;
    }
    let host = host_socket(process, frame.arguments[0])?;
    let addr_ptr = frame.arguments[1];
    let len_ptr = frame.arguments[2];
    if addr_ptr == 0 || len_ptr == 0 {
        return Err(EFAULT);
    }
    let mut len_bytes = [0u8; 4];
    copy_in(process, len_ptr, &mut len_bytes)?;
    let guest_cap = u32::from_le_bytes(len_bytes) as usize;

    let mut host_addr = [0u8; 128];
    let mut host_len: u32 = host_addr.len() as u32;
    let rc = unsafe {
        if peer {
            getpeername(host.host(), host_addr.as_mut_ptr(), &mut host_len)
        } else {
            getsockname(host.host(), host_addr.as_mut_ptr(), &mut host_len)
        }
    };
    if rc != 0 {
        return Err(57); // ENOTCONN
    }
    let mut darwin_sa = [0u8; 28];
    let clamped_len = (host_len as usize).min(host_addr.len());
    let sa_len = host_sockaddr_to_darwin(&host_addr[..clamped_len], &mut darwin_sa);
    let write_len = guest_cap.min(sa_len);
    copy_out(process, addr_ptr, &darwin_sa[..write_len])?;
    copy_out(process, len_ptr, &(sa_len as u32).to_le_bytes())?;
    Ok(0)
}

fn send_once_to_socket(
    process: &Process,
    host_fd: i32,
    data: &[u8],
    flags: u32,
    address: Option<&HmNetAddress>,
) -> Result<usize, u32> {
    if let Some(ref dest) = address {
        if !is_loopback_address(dest) && !super::iokit_sim::external_network_allowed() {
            return Err(51); // Darwin ENETUNREACH (simulator external network switched off)
        }
    }
    let callback = process.net_send.ok_or(ENOSYS)?;
    let mut count = 0usize;
    let _gate = HostGate::new(process);
    let error = unsafe {
        callback(
            process.host_context,
            host_fd,
            data.as_ptr(),
            data.len(),
            flags,
            address.map_or(std::ptr::null(), |value| value),
            &mut count,
        )
    };
    drop(_gate);
    if error != 0 {
        return Err(error);
    }
    if count > data.len() {
        return Err(EIO);
    }
    Ok(count)
}

fn send_slice_to_socket(
    process: &Process,
    host_fd: i32,
    mut data: &[u8],
    flags: u32,
) -> (usize, Option<u32>) {
    let mut total = 0usize;
    while !data.is_empty() {
        let chunk = &data[..data.len().min(IO_CAPACITY)];
        match send_once_to_socket(process, host_fd, chunk, flags, None) {
            Ok(0) => break,
            Ok(n) => {
                total += n;
                data = &data[n..];
            }
            Err(err) => return (total, Some(err)),
        }
    }
    (total, None)
}

fn recv_once_from_socket(
    process: &Process,
    host_fd: i32,
    output: &mut [u8],
    flags: u32,
    want_source: bool,
) -> Result<(usize, Option<HmNetAddress>), u32> {
    let callback = process.net_receive.ok_or(ENOSYS)?;
    let mut source = HmNetAddress::default();
    let mut count = 0usize;
    let _gate = HostGate::new(process);
    let error = unsafe {
        callback(
            process.host_context,
            host_fd,
            output.as_mut_ptr(),
            output.len(),
            flags,
            if want_source {
                &mut source
            } else {
                std::ptr::null_mut()
            },
            &mut count,
        )
    };
    drop(_gate);
    if error != 0 {
        return Err(error);
    }
    if count > output.len() {
        return Err(EIO);
    }
    let src = (want_source && source.family != 0).then_some(source);
    Ok((count, src))
}

fn darwin_address_any(address: &HmNetAddress, out: &mut [u8; 28]) -> Result<usize, u32> {
    if address.family == 30 {
        out.fill(0);
        out[0] = 28;
        out[1] = 30;
        out[2..4].copy_from_slice(&address.port.to_be_bytes());
        out[8..24].copy_from_slice(&address.address);
        out[24..28].copy_from_slice(&address.scope_id.to_le_bytes());
        Ok(28)
    } else {
        let v4 = darwin_address(address)?;
        out[..16].copy_from_slice(&v4);
        Ok(16)
    }
}

pub(super) fn recvmsg_x(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    const MSGHDR_X_SIZE: usize = 56;
    const MAX_MSGS: u32 = 1024;
    const MAX_IOV: i32 = 1024;
    const MAX_MSG_BYTES: usize = 65536;

    let host = host_socket(process, frame.arguments[0])?;
    let msgp = frame.arguments[1];
    let cnt = frame.arguments[2] as u32;
    let flags = frame.arguments[3] as u32;
    if cnt == 0 {
        return Ok(0);
    }
    if cnt > MAX_MSGS {
        return Err(EINVAL);
    }
    if msgp == 0 {
        return Err(EFAULT);
    }

    let mut processed = 0u64;
    for idx in 0..cnt {
        let entry_addr = msgp
            .checked_add(u64::from(idx) * MSGHDR_X_SIZE as u64)
            .ok_or(EFAULT)?;
        let mut raw = [0u8; MSGHDR_X_SIZE];
        copy_in(process, entry_addr, &mut raw)?;

        let msg_name = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let msg_namelen = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let msg_iov = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        let msg_iovlen = i32::from_le_bytes(raw[24..28].try_into().unwrap());
        let msg_control = u64::from_le_bytes(raw[32..40].try_into().unwrap());
        if !(0..=MAX_IOV).contains(&msg_iovlen) {
            if processed > 0 {
                break;
            }
            return Err(EINVAL);
        }

        let mut iovs = Vec::with_capacity(msg_iovlen as usize);
        let mut total_cap = 0usize;
        for j in 0..(msg_iovlen as usize) {
            let iov_addr = msg_iov.checked_add((j as u64) * 16).ok_or(EFAULT)?;
            let mut iov_raw = [0u8; 16];
            copy_in(process, iov_addr, &mut iov_raw)?;
            let base = u64::from_le_bytes(iov_raw[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov_raw[8..16].try_into().unwrap()) as usize;
            if len > 0 && base == 0 {
                return Err(EFAULT);
            }
            iovs.push((base, len));
            total_cap = total_cap.saturating_add(len).min(MAX_MSG_BYTES);
        }

        let want_source = msg_name != 0 && msg_namelen > 0;
        let mut buf = vec![0u8; total_cap];
        let (count, source) =
            match recv_once_from_socket(process, host.host(), &mut buf, flags, want_source) {
                Ok(res) => res,
                Err(err) => {
                    if processed > 0 {
                        break;
                    }
                    return Err(err);
                }
            };
        if count == 0 && processed > 0 {
            break;
        }

        let mut remaining = &buf[..count];
        for (base, len) in iovs {
            if remaining.is_empty() {
                break;
            }
            let take = remaining.len().min(len);
            if take > 0 {
                copy_out(process, base, &remaining[..take])?;
                remaining = &remaining[take..];
            }
        }

        if want_source {
            let actual_len = if let Some(src) = source {
                let mut sa = [0u8; 28];
                let sa_len = darwin_address_any(&src, &mut sa)?;
                let write_len = (msg_namelen as usize).min(sa_len);
                copy_out(process, msg_name, &sa[..write_len])?;
                sa_len as u32
            } else {
                0u32
            };
            copy_out(process, entry_addr + 8, &actual_len.to_le_bytes())?;
        }
        if msg_control != 0 {
            copy_out(process, entry_addr + 40, &0u32.to_le_bytes())?;
        }
        copy_out(process, entry_addr + 44, &0u32.to_le_bytes())?;
        copy_out(process, entry_addr + 48, &(count as u64).to_le_bytes())?;
        processed += 1;
        if count == 0 {
            break;
        }
    }
    Ok(processed)
}

pub(super) fn sendmsg_x(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    const MSGHDR_X_SIZE: usize = 56;
    const MAX_MSGS: u32 = 1024;
    const MAX_IOV: i32 = 1024;
    const MAX_MSG_BYTES: usize = 1024 * 1024;

    let host = host_socket(process, frame.arguments[0])?;
    let msgp = frame.arguments[1];
    let cnt = frame.arguments[2] as u32;
    let flags = frame.arguments[3] as u32;
    if cnt == 0 {
        return Ok(0);
    }
    if cnt > MAX_MSGS {
        return Err(EINVAL);
    }
    if msgp == 0 {
        return Err(EFAULT);
    }

    let mut processed = 0u64;
    for idx in 0..cnt {
        let entry_addr = msgp
            .checked_add(u64::from(idx) * MSGHDR_X_SIZE as u64)
            .ok_or(EFAULT)?;
        let mut raw = [0u8; MSGHDR_X_SIZE];
        copy_in(process, entry_addr, &mut raw)?;

        let msg_name = u64::from_le_bytes(raw[0..8].try_into().unwrap());
        let msg_namelen = u32::from_le_bytes(raw[8..12].try_into().unwrap());
        let msg_iov = u64::from_le_bytes(raw[16..24].try_into().unwrap());
        let msg_iovlen = i32::from_le_bytes(raw[24..28].try_into().unwrap());
        let msg_flags = u32::from_le_bytes(raw[44..48].try_into().unwrap());
        if !(0..=MAX_IOV).contains(&msg_iovlen) {
            if processed > 0 {
                break;
            }
            return Err(EINVAL);
        }

        let destination = if msg_name != 0 && msg_namelen > 0 {
            Some(read_address(process, msg_name, u64::from(msg_namelen))?)
        } else {
            None
        };

        let mut payload = Vec::new();
        for j in 0..(msg_iovlen as usize) {
            let iov_addr = msg_iov.checked_add((j as u64) * 16).ok_or(EFAULT)?;
            let mut iov_raw = [0u8; 16];
            copy_in(process, iov_addr, &mut iov_raw)?;
            let base = u64::from_le_bytes(iov_raw[0..8].try_into().unwrap());
            let len = u64::from_le_bytes(iov_raw[8..16].try_into().unwrap()) as usize;
            if payload.len().saturating_add(len) > MAX_MSG_BYTES {
                return Err(EINVAL);
            }
            if len > 0 {
                let start = payload.len();
                payload.resize(start + len, 0);
                copy_in(process, base, &mut payload[start..])?;
            }
        }

        let sent = match send_once_to_socket(
            process,
            host.host(),
            &payload,
            flags | msg_flags,
            destination.as_ref(),
        ) {
            Ok(n) => n,
            Err(err) => {
                if processed > 0 {
                    break;
                }
                return Err(err);
            }
        };
        copy_out(process, entry_addr + 44, &0u32.to_le_bytes())?;
        copy_out(process, entry_addr + 48, &(sent as u64).to_le_bytes())?;
        processed += 1;
    }
    Ok(processed)
}

pub(super) fn sendfile(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    let file_guest = u32::try_from(frame.arguments[0]).map_err(|_| EBADF)?;
    let sock_lease = host_socket(process, frame.arguments[1])?;
    let offset = frame.arguments[2] as i64;
    let len_ptr = frame.arguments[3];
    let hdtr_ptr = frame.arguments[4];
    let _flags = frame.arguments[5] as u32;

    if offset < 0 || len_ptr == 0 {
        return Err(EINVAL);
    }
    let mut len_bytes = [0u8; 8];
    copy_in(process, len_ptr, &mut len_bytes)?;
    let requested_len = i64::from_le_bytes(len_bytes);
    if requested_len < 0 {
        return Err(EINVAL);
    }

    let close = process.close.ok_or(ENOSYS)?;
    let file_lease = process
        .files
        .lease(file_guest, process.host_context, Some(close))
        .ok_or(EBADF)?;
    if file_lease.kind() != DescriptorKind::File {
        return Err(EINVAL);
    }
    let file_read = process.file_read.ok_or(ENOSYS)?;

    let (headers_ptr, hdr_cnt, trailers_ptr, trl_cnt) = if hdtr_ptr != 0 {
        let mut hdtr_raw = [0u8; 32];
        copy_in(process, hdtr_ptr, &mut hdtr_raw)?;
        let hp = u64::from_le_bytes(hdtr_raw[0..8].try_into().unwrap());
        let hc = i32::from_le_bytes(hdtr_raw[8..12].try_into().unwrap());
        let tp = u64::from_le_bytes(hdtr_raw[16..24].try_into().unwrap());
        let tc = i32::from_le_bytes(hdtr_raw[24..28].try_into().unwrap());
        if !(0..=1024).contains(&hc) || !(0..=1024).contains(&tc) {
            return Err(EINVAL);
        }
        (hp, hc as usize, tp, tc as usize)
    } else {
        (0, 0, 0, 0)
    };

    let mut total_sent = 0u64;
    let mut staging = [0u8; IO_CAPACITY];

    // 1. Optional sf_hdtr headers
    for i in 0..hdr_cnt {
        let iov_addr = headers_ptr.checked_add((i as u64) * 16).ok_or(EFAULT)?;
        let mut iov_raw = [0u8; 16];
        copy_in(process, iov_addr, &mut iov_raw)?;
        let base = u64::from_le_bytes(iov_raw[0..8].try_into().unwrap());
        let mut rem = u64::from_le_bytes(iov_raw[8..16].try_into().unwrap());
        let mut off = 0u64;
        while rem > 0 {
            let chunk = rem.min(IO_CAPACITY as u64) as usize;
            copy_in(process, base.checked_add(off).ok_or(EFAULT)?, &mut staging[..chunk])?;
            let (sent, err) = send_slice_to_socket(process, sock_lease.host(), &staging[..chunk], 0);
            total_sent = total_sent.saturating_add(sent as u64);
            if let Some(e) = err {
                let _ = copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes());
                return Err(e);
            }
            if sent < chunk {
                copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes())?;
                return Ok(0);
            }
            off += chunk as u64;
            rem -= chunk as u64;
        }
    }

    // 2. File bytes starting at `offset` (up to `*len`, or until EOF if `*len == 0`)
    let file_limit = if requested_len == 0 {
        u64::MAX
    } else {
        requested_len as u64
    };
    let mut file_sent = 0u64;
    let mut cur_offset = offset;
    while file_sent < file_limit {
        let want = (file_limit - file_sent).min(IO_CAPACITY as u64) as usize;
        let mut read_count = 0usize;
        let gate = HostGate::new(process);
        let err = unsafe {
            file_read(
                process.host_context,
                file_lease.host(),
                staging.as_mut_ptr(),
                want,
                cur_offset,
                &mut read_count,
            )
        };
        drop(gate);
        if err != 0 {
            let _ = copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes());
            return Err(err);
        }
        if read_count == 0 {
            break;
        }
        if read_count > want {
            let _ = copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes());
            return Err(EIO);
        }
        let (sent, send_err) =
            send_slice_to_socket(process, sock_lease.host(), &staging[..read_count], 0);
        total_sent = total_sent.saturating_add(sent as u64);
        file_sent = file_sent.saturating_add(sent as u64);
        cur_offset = cur_offset.saturating_add(sent as i64);
        if let Some(e) = send_err {
            let _ = copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes());
            return Err(e);
        }
        if sent < read_count {
            copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes())?;
            return Ok(0);
        }
    }

    // 3. Optional sf_hdtr trailers
    for i in 0..trl_cnt {
        let iov_addr = trailers_ptr.checked_add((i as u64) * 16).ok_or(EFAULT)?;
        let mut iov_raw = [0u8; 16];
        copy_in(process, iov_addr, &mut iov_raw)?;
        let base = u64::from_le_bytes(iov_raw[0..8].try_into().unwrap());
        let mut rem = u64::from_le_bytes(iov_raw[8..16].try_into().unwrap());
        let mut off = 0u64;
        while rem > 0 {
            let chunk = rem.min(IO_CAPACITY as u64) as usize;
            copy_in(process, base.checked_add(off).ok_or(EFAULT)?, &mut staging[..chunk])?;
            let (sent, err) = send_slice_to_socket(process, sock_lease.host(), &staging[..chunk], 0);
            total_sent = total_sent.saturating_add(sent as u64);
            if let Some(e) = err {
                let _ = copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes());
                return Err(e);
            }
            if sent < chunk {
                copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes())?;
                return Ok(0);
            }
            off += chunk as u64;
            rem -= chunk as u64;
        }
    }

    copy_out(process, len_ptr, &(total_sent as i64).to_le_bytes())?;
    Ok(0)
}

pub(super) fn disconnectx(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    let shut_frame = TrapFrame {
        number: 134,
        arguments: [frame.arguments[0], 2, 0, 0, 0, 0, 0, 0],
        ..Default::default()
    };
    shutdown(process, &shut_frame)
}

pub(super) fn socket_delegate(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    create(process, frame)
}

pub(super) fn necp_match_policy(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    const NECP_KERNEL_POLICY_RESULT_PASS: u32 = 1;
    let params_ptr = frame.arguments[0];
    let params_size = frame.arguments[1];
    let out_ptr = frame.arguments[2];
    if out_ptr == 0 || params_size > 4096 {
        return Err(EINVAL);
    }
    if params_size > 0 {
        let mut params = vec![0u8; params_size as usize];
        copy_in(process, params_ptr, &mut params)?;
    }
    // struct necp_aggregate_result (40 bytes):
    // routing_result=NECP_KERNEL_POLICY_RESULT_PASS(1), policy_id=1.
    let mut result = [0u8; 40];
    result[0..4].copy_from_slice(&NECP_KERNEL_POLICY_RESULT_PASS.to_le_bytes());
    result[24..28].copy_from_slice(&1u32.to_le_bytes());
    copy_out(process, out_ptr, &result)?;
    Ok(0)
}

pub(super) fn netagent_trigger(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    let uuid_ptr = frame.arguments[0];
    let uuid_len = frame.arguments[1];
    if uuid_len != 16 {
        return Err(EINVAL);
    }
    let mut uuid = [0u8; 16];
    copy_in(process, uuid_ptr, &mut uuid)?;
    Ok(0)
}

pub(super) fn net_qos_guideline(process: &Process, frame: &TrapFrame) -> Result<u64, u32> {
    let param_ptr = frame.arguments[0];
    let out_ptr = frame.arguments[1];
    if out_ptr == 0 {
        return Err(EINVAL);
    }
    if param_ptr != 0 {
        let mut probe = [0u8; 4];
        copy_in(process, param_ptr, &mut probe)?;
    }
    // struct net_qos_guideline (16B): version=1, flags=0, dscp=0 (BE), service_class=0 (SO_TC_BE).
    let mut guideline = [0u8; 16];
    guideline[0..4].copy_from_slice(&1u32.to_le_bytes());
    copy_out(process, out_ptr, &guideline)?;
    Ok(0)
}

pub(super) fn dispatch(
    process: &Process,
    frame: &TrapFrame,
    number: i32,
) -> Option<Result<u64, u32>> {
    match number {
        #[cfg(unix)]
        27 => Some(super::sim_socket::dispatch_socket_msg(process, frame, true)),
        #[cfg(unix)]
        28 => Some(super::sim_socket::dispatch_socket_msg(process, frame, false)),
        30 => Some(accept_socket(process, frame)),
        31 => Some(sock_endpoint_name(process, frame, true)),
        32 => Some(sock_endpoint_name(process, frame, false)),
        97 => Some(create(process, frame)),
        98 => Some(connect(process, frame)),
        104 => Some(bind_socket(process, frame)),
        105 => Some(setsockopt(process, frame)),
        106 => Some(listen_socket(process, frame)),
        133 => Some(send(process, frame, true)),
        29 => Some(receive(process, frame, true)),
        134 => Some(shutdown(process, frame)),
        337 => Some(sendfile(process, frame)),
        118 => {
            #[cfg(unix)]
            if let Some(res) = super::sim_socket::try_getsockopt(process, frame) {
                return Some(res);
            }
            readiness::dispatch(process, frame, number)
        }
        93 | 230 => readiness::dispatch(process, frame, number),
        #[cfg(unix)]
        447 => Some(super::sim_socket::dispatch_connectx(process, frame)),
        448 => Some(disconnectx(process, frame)),
        450 => Some(socket_delegate(process, frame)),
        460 => Some(necp_match_policy(process, frame)),
        480 => Some(recvmsg_x(process, frame)),
        481 => Some(sendmsg_x(process, frame)),
        490 => Some(netagent_trigger(process, frame)),
        525 => Some(net_qos_guideline(process, frame)),
        _ => None,
    }
}

pub(super) fn read(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let guest = u32::try_from(frame.arguments[0]).ok()?;
    if process.files.kind(guest) != Some(DescriptorKind::Socket) {
        return None;
    }
    if matches!(
        super::abi::Syscall::from_raw(frame.number as i32),
        Some(super::abi::Syscall::Pread | super::abi::Syscall::PreadNocancel)
    ) {
        return Some(Err(ESPIPE));
    }
    Some(receive(process, frame, false))
}

pub(super) fn write(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let guest = u32::try_from(frame.arguments[0]).ok()?;
    match process.files.kind(guest) {
        Some(DescriptorKind::Socket) => Some(send(process, frame, false)),
        Some(DescriptorKind::File) => None,
        // stdout/stderr stay on the existing console path. Every other absent
        // or already closed descriptor is a real EBADF, not an unknown syscall.
        None if guest >= 3 => Some(Err(EBADF)),
        None => None,
    }
}

pub(super) fn fcntl(process: &Process, frame: &TrapFrame) -> Option<Result<u64, u32>> {
    let guest = u32::try_from(frame.arguments[0]).ok()?;
    if process.ordinary_kqueue.contains(guest) {
        return None;
    }
    match process.files.kind(guest) {
        Some(DescriptorKind::Socket) => {
            #[cfg(unix)]
            if let Some(res) = super::sim_socket::try_fcntl(process, frame) {
                return Some(res);
            }
        }
        Some(DescriptorKind::File) => return None,
        None => return Some(Err(EBADF)),
    }
    let command = frame.arguments[1] as u32;
    let arg = frame.arguments[2];
    let host = match host_socket(process, frame.arguments[0]) {
        Ok(host) => host,
        Err(error) => return Some(Err(error)),
    };
    let host_fd = host.host();
    let key = (process_key(process), guest);

    let with_state = |f: &dyn Fn(&mut SocketFcntlState) -> u64| -> u64 {
        let mut map = socket_fcntl_map().lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(key).or_insert(SocketFcntlState {
            host_fd,
            ..Default::default()
        });
        if entry.host_fd != host_fd {
            *entry = SocketFcntlState {
                host_fd,
                ..Default::default()
            };
        }
        f(entry)
    };

    match command {
        1 => return Some(Ok(with_state(&|s| u64::from(s.fd_flags)))), // F_GETFD
        2 => {
            // F_SETFD (FD_CLOEXEC=1 | FD_CLOFORK=2)
            with_state(&|s| {
                s.fd_flags = (arg as u32) & 0x3;
                0
            });
            return Some(Ok(0));
        }
        5 => return Some(Ok(with_state(&|s| s.owner_pid as i64 as u64))), // F_GETOWN
        6 => {
            // F_SETOWN
            with_state(&|s| {
                s.owner_pid = arg as i32;
                0
            });
            return Some(Ok(0));
        }
        73 => {
            // F_SETNOSIGPIPE
            with_state(&|s| {
                s.nosigpipe = arg != 0;
                0
            });
            return Some(Ok(0));
        }
        74 => return Some(Ok(with_state(&|s| u64::from(s.nosigpipe)))), // F_GETNOSIGPIPE
        95 => {
            // F_SETCONFINED
            with_state(&|s| {
                s.confined = arg != 0;
                0
            });
            return Some(Ok(0));
        }
        96 => return Some(Ok(with_state(&|s| u64::from(s.confined)))), // F_GETCONFINED
        3 | 4 => {}
        _ => return Some(Err(ENOTSUP)),
    }

    let Some(callback) = process.net_fcntl else {
        return Some(Ok(match command {
            3 => with_state(&|s| s.status_flags),
            4 => {
                with_state(&|s| {
                    s.status_flags = arg;
                    0
                });
                0
            }
            _ => unreachable!(),
        }));
    };
    let mut result = 0u64;
    let _gate = HostGate::new(process);
    let error = unsafe {
        callback(
            process.host_context,
            host_fd,
            command,
            arg,
            &mut result,
        )
    };
    drop(_gate);
    if error != 0 {
        return Some(Err(error));
    }
    if command == 4 {
        with_state(&|s| {
            s.status_flags = arg;
            0
        });
        Some(Ok(result))
    } else {
        let extra = with_state(&|s| s.status_flags & !4);
        Some(Ok(result | extra))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    const BUFFER: u64 = 0x1000;
    const SOCKADDR: u64 = 0x100;
    const ADDRLEN: u64 = 0x200;

    thread_local! {
        static GATE: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    }

    unsafe extern "C" fn leave() {
        GATE.with(|gate| gate.set((gate.get().0 + 1, gate.get().1)));
    }
    unsafe extern "C" fn enter() {
        GATE.with(|gate| gate.set((gate.get().0, gate.get().1 + 1)));
    }

    struct Host {
        memory: Vec<u8>,
        closed: Vec<i32>,
        connected: Option<HmNetAddress>,
        destination: Option<HmNetAddress>,
        source: HmNetAddress,
        provide_source: bool,
        sent: Vec<u8>,
        received: Vec<u8>,
        send_limit: usize,
        receive_limit: usize,
        connect_error: u32,
        send_error: u32,
        receive_error: u32,
        flags: u64,
        last_flags: u32,
        last_fd: i32,
        connect_calls: usize,
        send_calls: usize,
        receive_calls: usize,
        shutdown_calls: usize,
        socket_error: i32,
        poll_revents: u32,
        poll_error: u32,
        available: i64,
        poll_calls: u32,
        now: u64,
        clock_step: u64,
    }

    impl Host {
        fn new() -> Self {
            let mut source = HmNetAddress {
                family: 2,
                port: 9000,
                ..Default::default()
            };
            source.address[..4].copy_from_slice(&[127, 0, 0, 1]);
            Self {
                memory: vec![0xa5; 0x4000],
                closed: vec![],
                connected: None,
                destination: None,
                source,
                provide_source: true,
                sent: vec![],
                received: b"echo".to_vec(),
                send_limit: usize::MAX,
                receive_limit: usize::MAX,
                connect_error: 0,
                send_error: 0,
                receive_error: 0,
                flags: 0,
                last_flags: 0,
                last_fd: -1,
                connect_calls: 0,
                send_calls: 0,
                receive_calls: 0,
                shutdown_calls: 0,
                socket_error: 0,
                poll_revents: 0,
                poll_error: 0,
                available: 0,
                poll_calls: 0,
                now: 1_000_000,
                clock_step: 0,
            }
        }
    }

    unsafe extern "C" fn copy_guest_in(
        context: *const c_void,
        address: u64,
        output: *mut u8,
        size: usize,
    ) -> u32 {
        let host = &*(context as *const Host);
        let start = address as usize;
        let Some(end) = start.checked_add(size) else {
            return EFAULT;
        };
        let Some(input) = host.memory.get(start..end) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(input.as_ptr(), output, size);
        0
    }

    unsafe extern "C" fn copy_guest_out(
        context: *const c_void,
        address: u64,
        input: *const u8,
        size: usize,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        let start = address as usize;
        let Some(end) = start.checked_add(size) else {
            return EFAULT;
        };
        let Some(output) = host.memory.get_mut(start..end) else {
            return EFAULT;
        };
        std::ptr::copy_nonoverlapping(input, output.as_mut_ptr(), size);
        0
    }

    unsafe extern "C" fn create_socket(
        _: *const c_void,
        domain: u32,
        kind: u32,
        protocol: u32,
        output: *mut i32,
    ) -> u32 {
        assert_eq!((domain, kind, protocol), (2, 1, 0));
        *output = 91;
        0
    }

    unsafe extern "C" fn open_file(
        _: *const c_void,
        _: i32,
        _: *const u8,
        _: usize,
        _: u32,
        _: u32,
        _: *mut i32,
    ) -> u32 {
        ENOSYS
    }

    unsafe extern "C" fn close(context: *const c_void, descriptor: i32) -> u32 {
        // The context is checked by the process-lifetime test below without
        // relying on a guest-provided host descriptor number.
        let host = &mut *(context as *mut Host);
        host.closed.push(descriptor);
        0
    }

    unsafe extern "C" fn duplicate(_: *const c_void, descriptor: i32, output: *mut i32) -> u32 {
        assert_eq!(descriptor, 91);
        *output = 105;
        0
    }

    unsafe extern "C" fn connect_socket(
        context: *const c_void,
        descriptor: i32,
        address: *const HmNetAddress,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        host.connect_calls += 1;
        if host.connect_error != 0 {
            return host.connect_error;
        }
        host.connected = Some(*address);
        0
    }

    unsafe extern "C" fn send_socket(
        context: *const c_void,
        descriptor: i32,
        data: *const u8,
        size: usize,
        flags: u32,
        destination: *const HmNetAddress,
        count: *mut usize,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        host.last_flags = flags;
        host.send_calls += 1;
        *count = 0;
        if host.send_error != 0 {
            return host.send_error;
        }
        let count_value = size.min(host.send_limit);
        let bytes = std::slice::from_raw_parts(data, size);
        host.sent = bytes[..count_value].to_vec();
        host.destination = if destination.is_null() {
            None
        } else {
            Some(*destination)
        };
        *count = count_value;
        0
    }

    unsafe extern "C" fn receive_socket(
        context: *const c_void,
        descriptor: i32,
        output: *mut u8,
        size: usize,
        flags: u32,
        source: *mut HmNetAddress,
        count: *mut usize,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        host.last_flags = flags;
        host.receive_calls += 1;
        *count = 0;
        if host.receive_error != 0 {
            return host.receive_error;
        }
        let count_value = size.min(host.receive_limit).min(host.received.len());
        std::ptr::copy_nonoverlapping(host.received.as_ptr(), output, count_value);
        if !source.is_null() && host.provide_source {
            *source = host.source;
        }
        *count = count_value;
        0
    }

    unsafe extern "C" fn shutdown_socket(context: *const c_void, descriptor: i32, how: u32) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        host.shutdown_calls += 1;
        assert!(how <= 2);
        0
    }

    unsafe extern "C" fn fcntl_socket(
        context: *const c_void,
        descriptor: i32,
        command: u32,
        argument: u64,
        result: *mut u64,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        match command {
            3 => *result = host.flags,
            4 => {
                host.flags = argument & 4;
                *result = 0;
            }
            _ => return ENOTSUP,
        }
        0
    }

    unsafe extern "C" fn socket_error_callback(
        context: *const c_void,
        descriptor: i32,
        output: *mut i32,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        host.last_fd = descriptor;
        *output = host.socket_error;
        host.socket_error = 0;
        0
    }

    unsafe extern "C" fn poll_callback(
        context: *const c_void,
        records: *mut HmNetPollFd,
        count: usize,
        timeout: i32,
        ready: *mut u32,
    ) -> u32 {
        let host = &mut *(context as *mut Host);
        assert_eq!(timeout, 0);
        host.poll_calls += 1;
        *ready = 0;
        if host.poll_error != 0 {
            return host.poll_error;
        }
        for record in std::slice::from_raw_parts_mut(records, count) {
            if record.descriptor < 0 {
                record.revents = 0;
                continue;
            }
            record.revents = host.poll_revents;
            record.data = host.available;
            if record.revents != 0 {
                *ready += 1;
            }
        }
        0
    }

    unsafe extern "C" fn clock(context: *const c_void, kind: u32, output: *mut u64) -> u32 {
        assert_eq!(kind, 0);
        let host = &mut *(context as *mut Host);
        *output = host.now;
        host.now = host.now.saturating_add(host.clock_step);
        0
    }

    fn process(host: &mut Host) -> Process {
        GATE.with(|gate| gate.set((0, 0)));
        let mut process = Process::new(1, 0, 2);
        process.host_context = (host as *mut Host).cast();
        process.copy_in = Some(copy_guest_in);
        process.copy_out = Some(copy_guest_out);
        process.open = Some(open_file);
        process.close = Some(close);
        process.duplicate = Some(duplicate);
        process.net_socket = Some(create_socket);
        process.net_connect = Some(connect_socket);
        process.net_send = Some(send_socket);
        process.net_receive = Some(receive_socket);
        process.net_shutdown = Some(shutdown_socket);
        process.net_fcntl = Some(fcntl_socket);
        process.net_socket_error = Some(socket_error_callback);
        process.net_poll = Some(poll_callback);
        process.clock = Some(clock);
        process.wait_leave = Some(leave);
        process.wait_enter = Some(enter);
        process
    }

    fn trap(number: i64, arguments: [u64; 8]) -> TrapFrame {
        TrapFrame {
            number,
            arguments,
            nzcv: super::super::CARRY,
            ..Default::default()
        }
    }

    fn put_pollfd(host: &mut Host, address: u64, descriptor: i32, events: i16) {
        let memory = &mut host.memory[address as usize..address as usize + 8];
        memory[..4].copy_from_slice(&descriptor.to_le_bytes());
        memory[4..6].copy_from_slice(&events.to_le_bytes());
        memory[6..8].copy_from_slice(&0i16.to_le_bytes());
    }

    fn revents(host: &Host, address: u64) -> i16 {
        i16::from_le_bytes(
            host.memory[address as usize + 6..address as usize + 8]
                .try_into()
                .unwrap(),
        )
    }

    fn put_address(host: &mut Host, port: u16) {
        let memory = &mut host.memory[SOCKADDR as usize..SOCKADDR as usize + 16];
        memory.fill(0);
        memory[0] = 16;
        memory[1] = 2;
        memory[2..4].copy_from_slice(&port.to_be_bytes());
        memory[4..8].copy_from_slice(&[10, 0, 0, 2]);
    }

    fn socket(process: &Process) -> u32 {
        let mut frame = trap(97, [2, 1, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.nzcv & super::super::CARRY, 0);
        frame.result[0] as u32
    }

    #[test]
    fn neutral_address_matches_the_public_c_layout() {
        assert_eq!(std::mem::size_of::<HmNetAddress>(), 24);
        assert_eq!(std::mem::offset_of!(HmNetAddress, address), 1);
        assert_eq!(std::mem::offset_of!(HmNetAddress, port), 18);
        assert_eq!(std::mem::offset_of!(HmNetAddress, scope_id), 20);
    }

    #[test]
    fn socket_creation_requires_the_common_close_owner() {
        let mut host = Host::new();
        let mut process = process(&mut host);
        process.close = None;
        let mut frame = trap(97, [2, 1, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], ENOSYS as u64);
        assert!(process.files.host(3).is_none());
        assert!(host.closed.is_empty());
    }

    #[test]
    fn socket_creation_close_and_drop_use_the_existing_owned_fd_table() {
        let mut host = Host::new();
        {
            let process = process(&mut host);
            let guest = socket(&process);
            assert_eq!(guest, 3);
            assert_eq!(process.files.host(guest), Some(91));
            assert_eq!(process.files.kind(guest), Some(DescriptorKind::Socket));
            assert_eq!(process.files.host(91), None);
            let mut frame = trap(399, [guest as u64, 0, 0, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert_eq!(host.closed, [91]);
            frame.number = 6;
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], EBADF as u64);
            assert_eq!(host.closed, [91]);
            assert_eq!(socket(&process), 3);
        }
        assert_eq!(host.closed, [91, 91]);
    }

    #[test]
    fn connect_decodes_ipv4_and_preserves_darwin_errors() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        put_address(&mut host, 5000);
        for number in [98, 409] {
            let mut frame = trap(number, [guest as u64, SOCKADDR, 16, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert_eq!(host.last_fd, 91);
            let address = host.connected.unwrap();
            assert_eq!(address.family, 2);
            assert_eq!(address.port, 5000);
            assert_eq!(&address.address[..4], &[10, 0, 0, 2]);
        }
        host.memory[SOCKADDR as usize] = 0;
        host.memory[SOCKADDR as usize + 1] = 0;
        let mut legacy = trap(98, [guest as u64, SOCKADDR, 16, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut legacy));
        assert_eq!(legacy.result[0], 0);
        host.memory[SOCKADDR as usize + 1] = 2;
        host.connect_error = 61;
        let mut frame = trap(98, [guest as u64, SOCKADDR, 16, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 61);
        assert_ne!(frame.nzcv & super::super::CARRY, 0);
        host.memory[SOCKADDR as usize + 1] = 30;
        let calls = host.connect_calls;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EAFNOSUPPORT as u64);
        assert_eq!(host.connect_calls, calls);
        host.memory[SOCKADDR as usize + 1] = 2;
        frame.arguments[2] = 8;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EINVAL as u64);
    }

    #[test]
    fn sendto_recvfrom_preserve_partial_counts_flags_and_address_lengths() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        put_address(&mut host, 9000);
        host.memory[BUFFER as usize..BUFFER as usize + 9].copy_from_slice(b"harmonios");
        host.send_limit = 4;
        let mut frame = trap(413, [guest as u64, BUFFER, 9, 0x80080, SOCKADDR, 16, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 4);
        assert_eq!(host.sent, b"harm");
        assert_eq!(host.last_flags, 0x80080);
        assert_eq!(host.destination.unwrap().port, 9000);
        assert_eq!(&host.destination.unwrap().address[..4], &[10, 0, 0, 2]);

        host.receive_limit = 2;
        host.memory[BUFFER as usize..BUFFER as usize + 9].fill(0xa5);
        host.memory[ADDRLEN as usize..ADDRLEN as usize + 4].copy_from_slice(&4u32.to_le_bytes());
        let mut frame = trap(29, [guest as u64, BUFFER, 9, 0x40, SOCKADDR, ADDRLEN, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 2);
        assert_eq!(&host.memory[BUFFER as usize..BUFFER as usize + 2], b"ec");
        assert_eq!(host.memory[BUFFER as usize + 2], 0xa5);
        let source = &host.memory[SOCKADDR as usize..SOCKADDR as usize + 4];
        assert_eq!(source, &[16, 2, 0x23, 0x28]);
        assert_eq!(
            u32::from_le_bytes(
                host.memory[ADDRLEN as usize..ADDRLEN as usize + 4]
                    .try_into()
                    .unwrap()
            ),
            16
        );
        assert_eq!(host.last_flags, 0x40);
    }

    #[test]
    fn recvfrom_writes_darwin_ipv6_source_and_truncates_to_guest_capacity() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        host.source = HmNetAddress {
            family: 30,
            address: [0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42],
            port: 0x1234,
            scope_id: 7,
        };
        let expected = [
            28, 30, 0x12, 0x34, 0, 0, 0, 0,
            0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x42,
            7, 0, 0, 0,
        ];
        for capacity in [4u32, 16, 28, 32] {
            host.memory[SOCKADDR as usize..SOCKADDR as usize + 32].fill(0xa5);
            host.memory[ADDRLEN as usize..ADDRLEN as usize + 4]
                .copy_from_slice(&capacity.to_le_bytes());
            let mut frame = trap(29, [guest as u64, BUFFER, 9, 0, SOCKADDR, ADDRLEN, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(
                frame.result[0], 4,
                "IPv6 source must not reject a successful receive"
            );
            assert_eq!(frame.nzcv & super::super::CARRY, 0);
            assert_eq!(&host.memory[BUFFER as usize..BUFFER as usize + 4], b"echo");
            let copied = (capacity as usize).min(expected.len());
            assert_eq!(
                &host.memory[SOCKADDR as usize..SOCKADDR as usize + copied],
                &expected[..copied]
            );
            assert!(host.memory[SOCKADDR as usize + copied..SOCKADDR as usize + 32]
                .iter()
                .all(|&b| b == 0xa5));
            assert_eq!(
                &host.memory[ADDRLEN as usize..ADDRLEN as usize + 4],
                &28u32.to_le_bytes()
            );
        }
    }

    #[test]
    fn recvfrom_without_a_source_or_capacity_returns_data_and_zero_length() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        host.receive_limit = 2;
        host.provide_source = false;
        host.memory[ADDRLEN as usize..ADDRLEN as usize + 4].copy_from_slice(&16u32.to_le_bytes());
        let mut frame = trap(29, [guest as u64, BUFFER, 4, 0, SOCKADDR, ADDRLEN, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 2);
        assert_eq!(&host.memory[BUFFER as usize..BUFFER as usize + 2], b"ec");
        assert_eq!(
            u32::from_le_bytes(
                host.memory[ADDRLEN as usize..ADDRLEN as usize + 4]
                    .try_into()
                    .unwrap()
            ),
            0
        );
        assert_eq!(host.memory[SOCKADDR as usize], 0xa5);

        host.provide_source = true;
        host.memory[ADDRLEN as usize..ADDRLEN as usize + 4].copy_from_slice(&0u32.to_le_bytes());
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 2);
        assert_eq!(
            u32::from_le_bytes(
                host.memory[ADDRLEN as usize..ADDRLEN as usize + 4]
                    .try_into()
                    .unwrap()
            ),
            0
        );
        assert_eq!(host.memory[SOCKADDR as usize], 0xa5);
    }

    #[test]
    fn socket_read_write_and_nocancel_share_the_same_host_socket() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        host.memory[BUFFER as usize..BUFFER as usize + 4].copy_from_slice(b"ping");
        for number in [4, 397] {
            let mut frame = trap(number, [guest as u64, BUFFER, 4, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 4);
            assert_eq!(host.sent, b"ping");
            assert_eq!(host.last_flags, 0);
            assert_eq!(host.last_fd, 91);
        }
        for number in [3, 396] {
            let mut frame = trap(number, [guest as u64, BUFFER, 4, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 4);
            assert_eq!(&host.memory[BUFFER as usize..BUFFER as usize + 4], b"echo");
            assert_eq!(host.last_flags, 0);
        }
        let calls = host.receive_calls;
        let mut frame = trap(153, [guest as u64, BUFFER, 4, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], ESPIPE as u64);
        assert_eq!(host.receive_calls, calls);
    }

    #[test]
    fn closed_socket_write_and_fcntl_return_ebadf_not_enosys() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        let mut frame = trap(6, [guest as u64, 0, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let mut frame = trap(4, [guest as u64, BUFFER, 1, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EBADF as u64);
        let mut frame = trap(92, [guest as u64, 3, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EBADF as u64);
        assert_eq!(host.closed, [91]);
    }

    #[test]
    fn nonblocking_fcntl_connect_and_io_errors_remain_distinct() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        put_address(&mut host, 9000);
        for number in [92, 406] {
            let mut frame = trap(number, [guest as u64, 4, 4, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert_eq!(host.flags, 4);
            frame.arguments[1] = 3;
            frame.arguments[2] = 0;
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 4);
            assert_eq!(frame.nzcv & super::super::CARRY, 0);
        }
        host.connect_error = 36;
        let mut frame = trap(98, [guest as u64, SOCKADDR, 16, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 36);
        host.receive_error = 35;
        let mut frame = trap(29, [guest as u64, BUFFER, 4, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 35);
        host.send_error = 4;
        let mut frame = trap(133, [guest as u64, BUFFER, 1, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 4);
    }

    #[test]
    fn dup_preserves_socket_type_and_closes_each_owned_host_handle() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        let mut frame = trap(41, [guest as u64, 0, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        let cloned = frame.result[0] as u32;
        assert_eq!(cloned, 4);
        assert_eq!(process.files.kind(cloned), Some(DescriptorKind::Socket));
        assert_eq!(process.files.host(cloned), Some(105));
        host.memory[BUFFER as usize] = b'x';
        let mut frame = trap(4, [cloned as u64, BUFFER, 1, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 1);
        assert_eq!(host.last_fd, 105);
        for descriptor in [cloned, guest] {
            let mut frame = trap(6, [descriptor as u64, 0, 0, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
        }
        assert_eq!(host.closed, [105, 91]);
    }

    #[test]
    fn bad_guest_memory_returns_efault_and_does_not_call_host_send() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        let mut frame = trap(98, [guest as u64, 0xdead, 16, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EFAULT as u64);
        assert_eq!(host.connect_calls, 0);
        let mut frame = trap(98, [guest as u64, 0, 16, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EINVAL as u64);
        frame.arguments[1] = SOCKADDR;
        frame.arguments[2] = 129;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 63);
        let mut frame = trap(133, [guest as u64, 0, 1, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EFAULT as u64);
        assert_eq!(host.send_calls, 0);
        let mut frame = trap(29, [guest as u64, 0, 1, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EFAULT as u64);
        assert_eq!(host.receive_calls, 1);
        let mut frame = trap(29, [guest as u64, BUFFER, 1, 0, 0, 0xdead, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EFAULT as u64);
        assert_eq!(host.receive_calls, 1);
    }

    #[test]
    fn socket_error_is_returned_and_cleared_without_failing_getsockopt() {
        assert_eq!(std::mem::size_of::<HmNetPollFd>(), 24);
        assert_eq!(std::mem::offset_of!(HmNetPollFd, data), 16);
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        host.socket_error = 61;
        host.memory[0x3004..0x3008].copy_from_slice(&4u32.to_le_bytes());
        for expected in [61, 0] {
            let mut frame = trap(118, [guest as u64, 0xffff, 0x1007, 0x3000, 0x3004, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 0);
            assert_eq!(
                i32::from_le_bytes(host.memory[0x3000..0x3004].try_into().unwrap()),
                expected
            );
            assert_eq!(
                u32::from_le_bytes(host.memory[0x3004..0x3008].try_into().unwrap()),
                4
            );
            assert_eq!(host.last_fd, 91);
        }
        host.socket_error = 61;
        host.memory[0x3004..0x3008].copy_from_slice(&2u32.to_le_bytes());
        let mut frame = trap(118, [guest as u64, 0xffff, 0x1007, 0x3000, 0x3004, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EINVAL as u64);
        frame.arguments[2] = 1;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 42);
    }

    #[test]
    fn poll_and_nocancel_preserve_revents_invalid_fds_and_errors() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        host.poll_revents = readiness::POLLIN;
        for number in [230, 417] {
            put_pollfd(&mut host, 0x3000, guest as i32, 1);
            put_pollfd(&mut host, 0x3008, -1, 4);
            put_pollfd(&mut host, 0x3010, 91, 1);
            let mut frame = trap(number, [0x3000, 3, 0, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 2);
            assert_eq!(revents(&host, 0x3000), 1);
            assert_eq!(revents(&host, 0x3008), 0);
            assert_eq!(revents(&host, 0x3010), 32);
        }
        put_pollfd(&mut host, 0x3000, guest as i32, 1);
        let original = host.memory[0x3000..0x3008].to_vec();
        host.poll_error = 4;
        let mut frame = trap(230, [0x3000, 1, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 4);
        assert_eq!(&host.memory[0x3000..0x3008], original.as_slice());
    }

    #[test]
    fn select_and_nocancel_use_32bit_sets_count_each_set_and_ebadf() {
        let mut host = Host::new();
        let process = process(&mut host);
        let _ = socket(&process);
        host.poll_revents = readiness::POLLIN | readiness::POLLOUT;
        for number in [93, 407] {
            host.memory[0x3100..0x3104].copy_from_slice(&8u32.to_le_bytes());
            host.memory[0x3104..0x3108].copy_from_slice(&8u32.to_le_bytes());
            host.memory[0x3108..0x310c].copy_from_slice(&0u32.to_le_bytes());
            host.memory[0x3110..0x3118].copy_from_slice(&0i64.to_le_bytes());
            host.memory[0x3118..0x311c].copy_from_slice(&1i32.to_le_bytes());
            host.memory[0x311c..0x3120].copy_from_slice(&u32::MAX.to_le_bytes());
            let mut frame = trap(number, [4, 0x3100, 0x3104, 0x3108, 0x3110, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(frame.result[0], 2);
            assert_eq!(
                u32::from_le_bytes(host.memory[0x3100..0x3104].try_into().unwrap()),
                8
            );
            assert_eq!(
                u32::from_le_bytes(host.memory[0x3104..0x3108].try_into().unwrap()),
                8
            );
            assert_eq!(
                u32::from_le_bytes(host.memory[0x3108..0x310c].try_into().unwrap()),
                0
            );
        }
        host.memory[0x3100..0x3104].copy_from_slice(&0x18u32.to_le_bytes());
        let original_write = u32::from_le_bytes(host.memory[0x3104..0x3108].try_into().unwrap());
        let mut frame = trap(93, [5, 0x3100, 0x3104, 0x3108, 0x3110, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EBADF as u64);
        assert_eq!(
            u32::from_le_bytes(host.memory[0x3104..0x3108].try_into().unwrap()),
            original_write
        );
    }

    #[test]
    fn raw_host_and_regular_file_descriptors_are_not_accepted_as_sockets() {
        let mut host = Host::new();
        let process = process(&mut host);
        assert_eq!(process.files.insert(17), Some(3));
        for descriptor in [3, 91] {
            let mut frame = trap(98, [descriptor, SOCKADDR, 16, 0, 0, 0, 0, 0]);
            assert!(process.dispatch(&mut frame));
            assert_eq!(
                frame.result[0],
                if descriptor == 3 { ENOTSOCK } else { EBADF } as u64
            );
        }
        assert_eq!(host.connect_calls, 0);
        // XNU marks the historical send/recv slots as nosys. They must not be
        // repurposed as new Harmonios syscall numbers.
        for number in [101, 102] {
            let mut frame = trap(number, [0; 8]);
            assert!(!process.dispatch(&mut frame));
            assert_eq!(frame.result[0], ENOSYS as u64);
        }
    }

    #[test]
    fn shutdown_validates_how_and_balances_the_guest_gate() {
        let mut host = Host::new();
        let process = process(&mut host);
        let guest = socket(&process);
        let mut frame = trap(134, [guest as u64, 2, 0, 0, 0, 0, 0, 0]);
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        assert_eq!(host.shutdown_calls, 1);
        frame.arguments[1] = 3;
        assert!(process.dispatch(&mut frame));
        assert_eq!(frame.result[0], EINVAL as u64);
        assert_eq!(host.shutdown_calls, 1);
        GATE.with(|gate| assert_eq!(gate.get(), (2, 2)));
    }

    #[test]
    fn dgram_udp_and_icmp_sockets_are_accepted() {
        unsafe extern "C" fn create_any_socket(
            _: *const c_void,
            _domain: u32,
            _kind: u32,
            _protocol: u32,
            output: *mut i32,
        ) -> u32 {
            *output = 92;
            0
        }
        let mut host = Host::new();
        let mut proc = process(&mut host);
        proc.net_socket = Some(create_any_socket);
        // AF_INET + SOCK_DGRAM + IPPROTO_ICMP (Unity Ping)
        let mut icmp = trap(97, [2, 2, 1, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut icmp));
        assert_eq!(icmp.nzcv & super::super::CARRY, 0);
        // AF_INET + SOCK_DGRAM + IPPROTO_UDP
        let mut udp = trap(97, [2, 2, 17, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut udp));
        assert_eq!(udp.nzcv & super::super::CARRY, 0);
        // Invalid protocol for SOCK_DGRAM still fails with EPROTONOSUPPORT
        let mut bad = trap(97, [2, 2, 6, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut bad));
        assert_eq!(bad.result[0], EPROTONOSUPPORT as u64);
    }

    #[test]
    fn socket_fcntl_persists_fd_flags_owner_nosigpipe_confined_and_status_flags() {
        let mut host = Host::new();
        let proc = process(&mut host);
        let guest = socket(&proc);

        // F_SETFD / F_GETFD (FD_CLOEXEC=1 | FD_CLOFORK=2)
        let mut frame = trap(92, [guest as u64, 2, 3, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut frame));
        assert_eq!(frame.result[0], 0);
        let mut get_fd = trap(92, [guest as u64, 1, 0, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut get_fd));
        assert_eq!(get_fd.result[0], 3);

        // F_SETOWN / F_GETOWN
        let mut set_own = trap(92, [guest as u64, 6, 4242, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut set_own));
        assert_eq!(set_own.result[0], 0);
        let mut get_own = trap(92, [guest as u64, 5, 0, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut get_own));
        assert_eq!(get_own.result[0], 4242);

        // F_SETNOSIGPIPE / F_GETNOSIGPIPE
        let mut set_nsp = trap(92, [guest as u64, 73, 1, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut set_nsp));
        let mut get_nsp = trap(92, [guest as u64, 74, 0, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut get_nsp));
        assert_eq!(get_nsp.result[0], 1);

        // F_SETCONFINED / F_GETCONFINED
        let mut set_conf = trap(92, [guest as u64, 95, 1, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut set_conf));
        let mut get_conf = trap(92, [guest as u64, 96, 0, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut get_conf));
        assert_eq!(get_conf.result[0], 1);

        // F_SETFL / F_GETFL preserves both O_NONBLOCK (4) and O_ASYNC (0x40)
        let mut set_fl = trap(92, [guest as u64, 4, 0x44, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut set_fl));
        let mut get_fl = trap(92, [guest as u64, 3, 0, 0, 0, 0, 0, 0]);
        assert!(proc.dispatch(&mut get_fl));
        assert_eq!(get_fl.result[0], 0x44);
    }

    #[test]
    fn sendmsg_x_and_recvmsg_x_process_msghdr_x_arrays_and_update_lengths() {
        let mut host = Host::new();
        let proc = process(&mut host);
        let guest = socket(&proc);
        put_address(&mut host, 8080);

        // Place two payload buffers and two iovecs in guest memory
        host.memory[0x1000..0x1005].copy_from_slice(b"hello");
        host.memory[0x1010..0x1016].copy_from_slice(b"_world");
        // iov0 at 0x1100: (0x1000, 5), iov1 at 0x1110: (0x1010, 6)
        host.memory[0x1100..0x1108].copy_from_slice(&0x1000u64.to_le_bytes());
        host.memory[0x1108..0x1110].copy_from_slice(&5u64.to_le_bytes());
        host.memory[0x1110..0x1118].copy_from_slice(&0x1010u64.to_le_bytes());
        host.memory[0x1118..0x1120].copy_from_slice(&6u64.to_le_bytes());

        // Build 2 msghdr_x entries (56 bytes each) at 0x1200
        host.memory[0x1200..0x1270].fill(0);
        // Entry 0: 2 iovecs -> "hello_world" (11 bytes) with dest SOCKADDR
        host.memory[0x1200..0x1208].copy_from_slice(&SOCKADDR.to_le_bytes());
        host.memory[0x1208..0x120c].copy_from_slice(&16u32.to_le_bytes());
        host.memory[0x1210..0x1218].copy_from_slice(&0x1100u64.to_le_bytes());
        host.memory[0x1218..0x121c].copy_from_slice(&2i32.to_le_bytes());
        // Entry 1: 1 iovec -> "hello" (5 bytes)
        host.memory[0x1238 + 16..0x1238 + 24].copy_from_slice(&0x1100u64.to_le_bytes());
        host.memory[0x1238 + 24..0x1238 + 28].copy_from_slice(&1i32.to_le_bytes());

        let send_frame = trap(481, [guest as u64, 0x1200, 2, 0, 0, 0, 0, 0]);
        assert_eq!(sendmsg_x(&proc, &send_frame), Ok(2));
        assert_eq!(host.send_calls, 2);
        assert_eq!(host.sent, b"hello"); // second send
        assert_eq!(
            u64::from_le_bytes(host.memory[0x1200 + 48..0x1200 + 56].try_into().unwrap()),
            11
        );
        assert_eq!(
            u64::from_le_bytes(host.memory[0x1238 + 48..0x1238 + 56].try_into().unwrap()),
            5
        );

        // Now test recvmsg_x scattering "echo" across 2 iovecs (2 + 2 bytes)
        host.received = b"echo".to_vec();
        host.memory[0x2000..0x2020].fill(0);
        host.memory[0x2100..0x2108].copy_from_slice(&0x2000u64.to_le_bytes());
        host.memory[0x2108..0x2110].copy_from_slice(&2u64.to_le_bytes());
        host.memory[0x2110..0x2118].copy_from_slice(&0x2010u64.to_le_bytes());
        host.memory[0x2118..0x2120].copy_from_slice(&4u64.to_le_bytes());
        host.memory[0x2200..0x2238].fill(0);
        host.memory[0x2200..0x2208].copy_from_slice(&SOCKADDR.to_le_bytes());
        host.memory[0x2208..0x220c].copy_from_slice(&16u32.to_le_bytes());
        host.memory[0x2210..0x2218].copy_from_slice(&0x2100u64.to_le_bytes());
        host.memory[0x2218..0x221c].copy_from_slice(&2i32.to_le_bytes());

        let recv_frame = trap(480, [guest as u64, 0x2200, 1, 0, 0, 0, 0, 0]);
        assert_eq!(recvmsg_x(&proc, &recv_frame), Ok(1));
        assert_eq!(&host.memory[0x2000..0x2002], b"ec");
        assert_eq!(&host.memory[0x2010..0x2012], b"ho");
        assert_eq!(
            u64::from_le_bytes(host.memory[0x2200 + 48..0x2200 + 56].try_into().unwrap()),
            4
        );
        assert_eq!(
            u32::from_le_bytes(host.memory[0x2200 + 8..0x2200 + 12].try_into().unwrap()),
            16
        );
    }

    #[test]
    fn sendfile_streams_headers_file_bytes_and_trailers_and_writes_len() {
        unsafe extern "C" fn mock_file_read(
            _ctx: *const c_void,
            descriptor: i32,
            out: *mut u8,
            size: usize,
            offset: i64,
            count: *mut usize,
        ) -> u32 {
            assert_eq!(descriptor, 77);
            let content = b"0123456789ABCDEF";
            let start = (offset as usize).min(content.len());
            let avail = &content[start..];
            let take = avail.len().min(size);
            std::ptr::copy_nonoverlapping(avail.as_ptr(), out, take);
            *count = take;
            0
        }

        unsafe extern "C" fn append_send_socket(
            context: *const c_void,
            descriptor: i32,
            data: *const u8,
            size: usize,
            _flags: u32,
            _destination: *const HmNetAddress,
            count: *mut usize,
        ) -> u32 {
            let host = &mut *(context as *mut Host);
            host.last_fd = descriptor;
            host.send_calls += 1;
            let bytes = std::slice::from_raw_parts(data, size);
            host.sent.extend_from_slice(bytes);
            *count = size;
            0
        }

        let mut host = Host::new();
        let mut proc = process(&mut host);
        proc.file_read = Some(mock_file_read);
        proc.net_send = Some(append_send_socket);
        let sock_fd = socket(&proc);
        let file_fd = proc.files.insert(77).unwrap();

        // Header "HDR:", Trailer ":TRL"
        host.memory[0x1000..0x1004].copy_from_slice(b"HDR:");
        host.memory[0x1010..0x1014].copy_from_slice(b":TRL");
        // hdr iov at 0x1100, trl iov at 0x1110
        host.memory[0x1100..0x1108].copy_from_slice(&0x1000u64.to_le_bytes());
        host.memory[0x1108..0x1110].copy_from_slice(&4u64.to_le_bytes());
        host.memory[0x1110..0x1118].copy_from_slice(&0x1010u64.to_le_bytes());
        host.memory[0x1118..0x1120].copy_from_slice(&4u64.to_le_bytes());
        // sf_hdtr (32B) at 0x1140
        host.memory[0x1140..0x1160].fill(0);
        host.memory[0x1140..0x1148].copy_from_slice(&0x1100u64.to_le_bytes());
        host.memory[0x1148..0x114c].copy_from_slice(&1i32.to_le_bytes());
        host.memory[0x1150..0x1158].copy_from_slice(&0x1110u64.to_le_bytes());
        host.memory[0x1158..0x115c].copy_from_slice(&1i32.to_le_bytes());
        // *len = 6 bytes from offset 4 ("456789")
        host.memory[0x1180..0x1188].copy_from_slice(&6i64.to_le_bytes());

        let sf_frame = trap(
            337,
            [file_fd as u64, sock_fd as u64, 4, 0x1180, 0x1140, 0, 0, 0],
        );
        assert_eq!(sendfile(&proc, &sf_frame), Ok(0));
        assert_eq!(host.sent, b"HDR:456789:TRL");
        assert_eq!(
            i64::from_le_bytes(host.memory[0x1180..0x1188].try_into().unwrap()),
            14
        );

        // Also test *len == 0 (read until EOF) from offset 10 ("ABCDEF")
        host.sent.clear();
        host.memory[0x1180..0x1188].copy_from_slice(&0i64.to_le_bytes());
        let sf_eof = trap(337, [file_fd as u64, sock_fd as u64, 10, 0x1180, 0, 0, 0, 0]);
        assert_eq!(sendfile(&proc, &sf_eof), Ok(0));
        assert_eq!(host.sent, b"ABCDEF");
        assert_eq!(
            i64::from_le_bytes(host.memory[0x1180..0x1188].try_into().unwrap()),
            6
        );
    }

    #[test]
    fn disconnectx_socket_delegate_necp_match_netagent_and_qos_guideline_work() {
        let mut host = Host::new();
        let proc = process(&mut host);

        // socket_delegate (450)
        let del_frame = trap(450, [2, 1, 0, 100, 0, 0, 0, 0]);
        let sock_fd = socket_delegate(&proc, &del_frame).unwrap();
        assert_eq!(proc.files.kind(sock_fd as u32), Some(DescriptorKind::Socket));

        // disconnectx (448) shuts down socket
        let disc_frame = trap(448, [sock_fd, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(disconnectx(&proc, &disc_frame), Ok(0));
        assert_eq!(host.shutdown_calls, 1);

        // necp_match_policy (460) writes NECP_KERNEL_POLICY_RESULT_PASS (1)
        host.memory[0x2000..0x2028].fill(0);
        let necp_frame = trap(460, [0, 0, 0x2000, 0, 0, 0, 0, 0]);
        assert_eq!(necp_match_policy(&proc, &necp_frame), Ok(0));
        assert_eq!(
            u32::from_le_bytes(host.memory[0x2000..0x2004].try_into().unwrap()),
            1
        );

        // netagent_trigger (490) validates 16-byte UUID
        host.memory[0x2100..0x2110].copy_from_slice(&[0xab; 16]);
        let agent_frame = trap(490, [0x2100, 16, 0, 0, 0, 0, 0, 0]);
        assert_eq!(netagent_trigger(&proc, &agent_frame), Ok(0));
        let bad_agent = trap(490, [0x2100, 8, 0, 0, 0, 0, 0, 0]);
        assert_eq!(netagent_trigger(&proc, &bad_agent), Err(EINVAL));

        // net_qos_guideline (525) writes valid guideline struct (version=1)
        host.memory[0x2200..0x2210].fill(0);
        let qos_frame = trap(525, [0, 0x2200, 0, 0, 0, 0, 0, 0]);
        assert_eq!(net_qos_guideline(&proc, &qos_frame), Ok(0));
        assert_eq!(
            u32::from_le_bytes(host.memory[0x2200..0x2204].try_into().unwrap()),
            1
        );
    }
}
