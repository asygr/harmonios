use super::*;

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
pub(in crate::darwin) fn bootstrap_lookup_name(bytes: &[u8]) -> Option<&[u8]> {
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
pub(super) fn bootstrap_service_reply(
    bytes: &mut [u8; 512],
    port: u32,
    service: u32,
    request_pid: u32,
    request_execcnt: u32,
) -> usize {
    XpcEncoder::build_bootstrap_service_reply(bytes, port, service, request_pid, request_execcnt)
}

#[inline]
pub(super) fn bootstrap_checkin_reply(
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

pub(super) fn xpc_routine_field(payload: &[u8]) -> Option<u64> {
    let root = XpcDecoder::parse_root(payload)?;
    let val = XpcDecoder::dictionary_get(root, b"routine")?;
    XpcDecoder::integer(val)
}

#[inline]
pub(super) fn bootstrap_lookup_error(bytes: &mut [u8; 512], port: u32, process: &Process) -> usize {
    XpcEncoder::build_bootstrap_lookup_error(bytes, port, process.pid, process.thread_id as u32)
}

#[cfg(test)]
#[inline]
pub(super) fn rbs_unavailable_reply(bytes: &mut [u8; 512], port: u32) -> usize {
    XpcEncoder::build_rbs_unavailable_reply(bytes, port)
}

#[cfg(test)]
#[inline]
pub(super) fn unavailable_reply(bytes: &mut [u8; 512], port: u32) -> usize {
    XpcEncoder::build_preferences_unavailable_reply(bytes, port)
}

pub(in crate::darwin) fn send(process: &Process, frame: &TrapFrame, address: u64, size: usize) -> Option<u32> {
    if !(24..=1_048_576).contains(&size) {
        return None;
    }
    // Cross-virtual-process (and Simulator Mode intra-process) Mach routing takes priority over local/mock dispatch.
    if let Some(routed) = process.mach_hub.try_route_send(process, address, size, &[]) {
        return Some(routed);
    }
    send_unrouted(process, frame, address, size)
}

pub(in crate::darwin) fn send_unrouted(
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
