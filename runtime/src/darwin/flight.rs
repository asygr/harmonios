//! Lightweight per-PID in-memory Flight Recorder for Mach/XPC/Workloop events.
//!
//! Zero heap allocation on `record()` after a PID's 128-entry ring buffer is
//! initialized. Intended for post-mortem crash dumps (`hm_flight_dump_pid`)
//! and live `harmonios shell` inspection (`flight <pid> [-n 64]`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::os::raw::c_char;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

pub const FLIGHT_RING_CAPACITY: usize = 128;
const SVC_NAME_CAP: usize = 48;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlightKind {
    MachSend = 0,
    ParkedXpc = 1,
    WlSyncWait = 2,
    WlSyncWake = 3,
    MachPortEv = 4,
}

impl FlightKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FlightKind::MachSend => "MachSend",
            FlightKind::ParkedXpc => "ParkedXpc",
            FlightKind::WlSyncWait => "WlSyncWait",
            FlightKind::WlSyncWake => "WlSyncWake",
            FlightKind::MachPortEv => "MachPortEv",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FlightEvent {
    pub ts_us: u64,
    pub tid: u64,
    pub kind: FlightKind,
    svc_buf: [u8; SVC_NAME_CAP],
    svc_len: u8,
    pub msg_id: u32,
    pub complex: bool,
    pub remote_port: u32,
    pub reply_port: u32,
    pub handled: bool,
    pub kr: u32,
    pub wl_id: u64,
    pub ident: u64,
    pub fflags: u32,
    pub err: i32,
}

impl Default for FlightEvent {
    fn default() -> Self {
        Self {
            ts_us: 0,
            tid: 0,
            kind: FlightKind::MachSend,
            svc_buf: [0u8; SVC_NAME_CAP],
            svc_len: 0,
            msg_id: 0,
            complex: false,
            remote_port: 0,
            reply_port: 0,
            handled: false,
            kr: 0,
            wl_id: 0,
            ident: 0,
            fflags: 0,
            err: 0,
        }
    }
}

impl FlightEvent {
    pub fn set_svc_name(&mut self, svc: Option<&str>) {
        self.svc_len = 0;
        let Some(s) = svc else {
            return;
        };
        let bytes = s.as_bytes();
        let copy_len = bytes.len().min(SVC_NAME_CAP);
        // Ensure we don't split a UTF-8 codepoint if truncated.
        let mut valid_len = copy_len;
        while valid_len > 0 && !s.is_char_boundary(valid_len) {
            valid_len -= 1;
        }
        self.svc_buf[..valid_len].copy_from_slice(&bytes[..valid_len]);
        self.svc_len = valid_len as u8;
    }

    pub fn svc_name(&self) -> &str {
        let len = usize::from(self.svc_len).min(SVC_NAME_CAP);
        std::str::from_utf8(&self.svc_buf[..len]).unwrap_or("")
    }
}

pub struct RingBuffer<T: Copy + Default, const N: usize> {
    slots: [T; N],
    head: usize,
    len: usize,
    total: u64,
}

impl<T: Copy + Default, const N: usize> RingBuffer<T, N> {
    pub fn new() -> Self {
        Self {
            slots: [T::default(); N],
            head: 0,
            len: 0,
            total: 0,
        }
    }

    #[inline]
    pub fn push(&mut self, item: T) {
        self.slots[self.head] = item;
        self.head = (self.head + 1) % N;
        if self.len < N {
            self.len += 1;
        }
        self.total = self.total.wrapping_add(1);
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn total(&self) -> u64 {
        self.total
    }

    /// Return up to `max_entries` most recent entries in oldest-to-newest order.
    pub fn snapshot_recent(&self, max_entries: usize) -> Vec<T> {
        let count = self.len.min(max_entries);
        let mut out = Vec::with_capacity(count);
        if count == 0 {
            return out;
        }
        let start = (self.head + N - count) % N;
        for i in 0..count {
            out.push(self.slots[(start + i) % N]);
        }
        out
    }
}

impl<T: Copy + Default, const N: usize> Default for RingBuffer<T, N> {
    fn default() -> Self {
        Self::new()
    }
}

type PidRing = Arc<Mutex<RingBuffer<FlightEvent, FLIGHT_RING_CAPACITY>>>;

fn epoch() -> &'static Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    EPOCH.get_or_init(Instant::now)
}

#[inline]
pub fn now_us() -> u64 {
    epoch().elapsed().as_micros() as u64
}

#[inline]
pub fn current_tid(process: &super::Process) -> u64 {
    super::threads::id(process)
}

fn rings() -> &'static RwLock<HashMap<u32, PidRing>> {
    static RINGS: OnceLock<RwLock<HashMap<u32, PidRing>>> = OnceLock::new();
    RINGS.get_or_init(|| RwLock::new(HashMap::new()))
}

fn ring_for_pid(pid: u32) -> PidRing {
    {
        let map = rings().read().unwrap_or_else(|e| e.into_inner());
        if let Some(ring) = map.get(&pid) {
            return Arc::clone(ring);
        }
    }
    let mut map = rings().write().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(pid)
            .or_insert_with(|| Arc::new(Mutex::new(RingBuffer::new()))),
    )
}

#[inline]
pub fn record(pid: u32, mut event: FlightEvent) {
    if event.ts_us == 0 {
        event.ts_us = now_us();
    }
    let ring = ring_for_pid(pid);
    let mut guard = ring.lock().unwrap_or_else(|e| e.into_inner());
    guard.push(event);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn record_mach_send(
    pid: u32,
    tid: u64,
    svc: Option<&str>,
    msg_id: u32,
    complex: bool,
    remote_port: u32,
    reply_port: u32,
    handled: bool,
    kr: u32,
) {
    let mut ev = FlightEvent {
        ts_us: now_us(),
        tid,
        kind: FlightKind::MachSend,
        msg_id,
        complex,
        remote_port,
        reply_port,
        handled,
        kr,
        ..Default::default()
    };
    ev.set_svc_name(svc);
    record(pid, ev);
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn record_parked_xpc(
    pid: u32,
    tid: u64,
    svc: Option<&str>,
    msg_id: u32,
    complex: bool,
    remote_port: u32,
    reply_port: u32,
    handled: bool,
    kr: u32,
) {
    let mut ev = FlightEvent {
        ts_us: now_us(),
        tid,
        kind: FlightKind::ParkedXpc,
        msg_id,
        complex,
        remote_port,
        reply_port,
        handled,
        kr,
        ..Default::default()
    };
    ev.set_svc_name(svc);
    record(pid, ev);
}

#[inline]
pub fn record_wl_sync(
    pid: u32,
    tid: u64,
    is_wake: bool,
    wl_id: u64,
    ident: u64,
    fflags: u32,
    err: i32,
) {
    let ev = FlightEvent {
        ts_us: now_us(),
        tid,
        kind: if is_wake {
            FlightKind::WlSyncWake
        } else {
            FlightKind::WlSyncWait
        },
        wl_id,
        ident,
        fflags,
        err,
        ..Default::default()
    };
    record(pid, ev);
}

#[inline]
pub fn record_machport_ev(pid: u32, tid: u64, wl_id: u64, ident: u64, fflags: u32, err: i32) {
    let ev = FlightEvent {
        ts_us: now_us(),
        tid,
        kind: FlightKind::MachPortEv,
        wl_id,
        ident,
        fflags,
        err,
        ..Default::default()
    };
    record(pid, ev);
}

pub fn snapshot_pid(pid: u32, max_entries: usize) -> (Vec<FlightEvent>, u64) {
    let ring = {
        let map = rings().read().unwrap_or_else(|e| e.into_inner());
        map.get(&pid).cloned()
    };
    let Some(ring) = ring else {
        return (Vec::new(), 0);
    };
    let guard = ring.lock().unwrap_or_else(|e| e.into_inner());
    let limit = if max_entries == 0 {
        FLIGHT_RING_CAPACITY
    } else {
        max_entries.min(FLIGHT_RING_CAPACITY)
    };
    (guard.snapshot_recent(limit), guard.total())
}

pub fn clear_pid(pid: u32) {
    let mut map = rings().write().unwrap_or_else(|e| e.into_inner());
    map.remove(&pid);
}

pub fn format_event_line(idx: usize, ev: &FlightEvent) -> String {
    let svc = ev.svc_name();
    let svc_disp = if svc.is_empty() { "-" } else { svc };
    match ev.kind {
        FlightKind::MachSend | FlightKind::ParkedXpc => format!(
            "#{idx:<3} ts={:>10}us tid={:<6} {:<10} svc={:<32} id={:#x} cplx={} rem={:#x} rep={:#x} ok={} kr={:#x}",
            ev.ts_us,
            ev.tid,
            ev.kind.as_str(),
            svc_disp,
            ev.msg_id,
            u8::from(ev.complex),
            ev.remote_port,
            ev.reply_port,
            u8::from(ev.handled),
            ev.kr,
        ),
        FlightKind::WlSyncWait | FlightKind::WlSyncWake | FlightKind::MachPortEv => format!(
            "#{idx:<3} ts={:>10}us tid={:<6} {:<10} wl={:#x} ident={:#x} fflags={:#x} err={}",
            ev.ts_us,
            ev.tid,
            ev.kind.as_str(),
            ev.wl_id,
            ev.ident,
            ev.fflags,
            ev.err,
        ),
    }
}

pub fn format_pid(pid: u32, max_entries: usize) -> String {
    let (events, total) = snapshot_pid(pid, max_entries);
    if events.is_empty() {
        return format!("flight: pid={pid} has no recorded events\n");
    }
    let mut out = String::with_capacity(events.len() * 96 + 64);
    let _ = writeln!(
        out,
        "flight: pid={pid} showing {}/{} recent events (total recorded={total})",
        events.len(),
        FLIGHT_RING_CAPACITY
    );
    for (i, ev) in events.iter().enumerate() {
        let _ = writeln!(out, "  {}", format_event_line(i, ev));
    }
    out
}

/// Dump the last `max_entries` Rust flight recorder events for `pid` to stderr,
/// one line per event so HarmonyOS hilog never truncates the dump.
#[no_mangle]
pub extern "C" fn hm_flight_dump_pid(pid: u32, max_entries: usize) {
    let limit = if max_entries == 0 { 64 } else { max_entries };
    let (events, total) = snapshot_pid(pid, limit);
    eprintln!(
        "[flight] dump pid={pid} count={} total={total}",
        events.len()
    );
    for (i, ev) in events.iter().enumerate() {
        eprintln!("[flight] pid={pid} {}", format_event_line(i, ev));
    }
}

/// Format the last `max_entries` Rust flight recorder events for `pid` into a
/// caller-provided NUL-terminated buffer. Returns bytes written (excluding NUL).
///
/// # Safety
/// `out` must point to `out_cap` writable bytes (or be null / `out_cap == 0`).
#[no_mangle]
pub unsafe extern "C" fn hm_flight_format_pid(
    pid: u32,
    max_entries: usize,
    out: *mut c_char,
    out_cap: usize,
) -> usize {
    if out.is_null() || out_cap == 0 {
        return 0;
    }
    let limit = if max_entries == 0 { 64 } else { max_entries };
    let text = format_pid(pid, limit);
    let bytes = text.as_bytes();
    let n = bytes.len().min(out_cap - 1);
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
    *(out.add(n) as *mut u8) = 0;
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_buffer_wraps_and_preserves_order() {
        let mut ring = RingBuffer::<FlightEvent, 128>::new();
        for i in 0..200u32 {
            let mut ev = FlightEvent {
                ts_us: u64::from(i) + 1,
                tid: 7,
                kind: FlightKind::MachSend,
                msg_id: i,
                ..Default::default()
            };
            ev.set_svc_name(Some("com.apple.containermanagerd.system"));
            ring.push(ev);
        }
        assert_eq!(ring.len(), 128);
        assert_eq!(ring.total(), 200);
        let recent = ring.snapshot_recent(5);
        assert_eq!(recent.len(), 5);
        let ids: Vec<u32> = recent.iter().map(|e| e.msg_id).collect();
        assert_eq!(ids, vec![195, 196, 197, 198, 199]);
        assert_eq!(recent[0].svc_name(), "com.apple.containermanagerd.system");
    }

    #[test]
    fn per_pid_recording_and_formatting() {
        let pid = 900_044;
        clear_pid(pid);
        record_mach_send(
            pid,
            101,
            Some("com.apple.lsd.mapdb"),
            0x4000_0000,
            true,
            0x1203,
            0x1303,
            true,
            0,
        );
        record_parked_xpc(
            pid,
            101,
            Some("com.apple.containermanagerd.system"),
            0x4000_0000,
            false,
            0x2203,
            0x2303,
            true,
            0,
        );
        record_wl_sync(pid, 102, false, 0x63d7_6b5798, 0x100, 0x4, 0);
        record_wl_sync(pid, 103, true, 0x63d7_6b5798, 0x100, 0x8, 70);
        record_machport_ev(pid, 104, 0x63d7_6b5798, 0x2203, 0x2, 0);

        let (events, total) = snapshot_pid(pid, 64);
        assert_eq!(total, 5);
        assert_eq!(events.len(), 5);
        assert_eq!(events[0].kind, FlightKind::MachSend);
        assert_eq!(events[1].kind, FlightKind::ParkedXpc);
        assert_eq!(events[2].kind, FlightKind::WlSyncWait);
        assert_eq!(events[3].kind, FlightKind::WlSyncWake);
        assert_eq!(events[3].err, 70);
        assert_eq!(events[4].kind, FlightKind::MachPortEv);

        let text = format_pid(pid, 3);
        assert!(text.contains("showing 3/128"));
        assert!(text.contains("WlSyncWait"));
        assert!(text.contains("WlSyncWake"));
        assert!(text.contains("MachPortEv"));

        let mut buf = [0u8; 512];
        let written = unsafe {
            hm_flight_format_pid(pid, 2, buf.as_mut_ptr() as *mut c_char, buf.len())
        };
        assert!(written > 0);
        let s = std::str::from_utf8(&buf[..written]).unwrap();
        assert!(s.contains("WlSyncWake"));
        assert!(s.contains("MachPortEv"));

        clear_pid(pid);
    }

    #[test]
    fn long_svc_name_truncates_cleanly() {
        let mut ev = FlightEvent::default();
        let long = "com.apple.very.long.service.name.that.exceeds.forty.eight.bytes.easily";
        ev.set_svc_name(Some(long));
        assert_eq!(ev.svc_name().len(), SVC_NAME_CAP);
        assert!(long.starts_with(ev.svc_name()));
    }
}
