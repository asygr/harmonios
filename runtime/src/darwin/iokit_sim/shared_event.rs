//! Kernel-backed cross-process `MTLSharedEvent` table bridging
//! `HarmoniosMetalSharedEvent` and `IOMobileFramebufferShim` `SwapEnd` slots.

use super::*;

/// Kernel-backed cross-process `MTLSharedEvent` table used to bridge
/// `HarmoniosMetalSharedEvent.eventPort` with `IOMobileFramebufferShim` `SwapEnd`
/// wait/signal slots (matching `QuartzCore` `CA::shared_event_submit` and
/// `IOMobileFramebuffer` `kern_SwapSetEventWait`/`kern_SwapSetEventSignal`).
pub(super) struct SharedEventTable {
    pub(super) next_id: u64,
    pub(super) values: HashMap<u64, u64>,
    pub(super) pid_port_to_id: HashMap<(u32, u32), u64>,
    pub(super) port_to_id: HashMap<u32, u64>,
    pub(super) refcounts: HashMap<u64, u32>,
}

impl Default for SharedEventTable {
    fn default() -> Self {
        Self {
            next_id: 1,
            values: HashMap::new(),
            pid_port_to_id: HashMap::new(),
            port_to_id: HashMap::new(),
            refcounts: HashMap::new(),
        }
    }
}

pub(super) static SHARED_EVENT_TABLE: OnceLock<(Mutex<SharedEventTable>, Condvar)> = OnceLock::new();
pub(super) static SHARED_EVENT_SIGNAL_GEN: AtomicU64 = AtomicU64::new(0);

pub(super) fn shared_event_sync() -> &'static (Mutex<SharedEventTable>, Condvar) {
    SHARED_EVENT_TABLE.get_or_init(|| (Mutex::new(SharedEventTable::default()), Condvar::new()))
}

pub(super) const MAX_SHARED_EVENTS: usize = 4096;

/// Register a shared event for `(pid, port)`. When `port == 0`, allocates a
/// non-zero fallback port (`0x7f00_0000 | id`). Returns `(event_id, final_port)`.
pub fn register_shared_event(pid: u32, port: u32) -> (u64, u32) {
    let (mtx, _) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if table.values.len() >= MAX_SHARED_EVENTS {
        let mut ids: Vec<u64> = table.values.keys().copied().collect();
        ids.sort_unstable();
        let evict_count = ids.len() / 2;
        for stale_id in ids.into_iter().take(evict_count) {
            table.values.remove(&stale_id);
            table.refcounts.remove(&stale_id);
            table.pid_port_to_id.retain(|_, v| *v != stale_id);
            table.port_to_id.retain(|_, v| *v != stale_id);
        }
    }
    let id = table.next_id;
    table.next_id = table.next_id.wrapping_add(1).max(1);
    let final_port = if port != 0 {
        port
    } else {
        0x7f00_0000u32 | ((id as u32) & 0x00ff_ffff)
    };
    table.values.insert(id, 0);
    table.refcounts.insert(id, 1);
    table.pid_port_to_id.insert((pid, final_port), id);
    table.port_to_id.insert(final_port, id);
    (id, final_port)
}

pub(super) fn cleanup_shared_events_for_pid(pid: u32) {
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    let removed_ids: Vec<u64> = table
        .pid_port_to_id
        .iter()
        .filter_map(|(&(p, _), &id)| (p == pid).then_some(id))
        .collect();
    if removed_ids.is_empty() {
        return;
    }
    table.pid_port_to_id.retain(|&(p, _), _| p != pid);
    let mut dropped_any = false;
    for event_id in removed_ids {
        let remove_all = match table.refcounts.get_mut(&event_id) {
            Some(rc) if *rc > 1 => {
                *rc -= 1;
                false
            }
            _ => true,
        };
        if remove_all {
            table.refcounts.remove(&event_id);
            table.values.remove(&event_id);
            table.pid_port_to_id.retain(|_, v| *v != event_id);
            table.port_to_id.retain(|_, v| *v != event_id);
            dropped_any = true;
        }
    }
    if dropped_any {
        cvar.notify_all();
    }
}

/// Look up a shared event ID by `(pid, port)`, falling back to global `port`
/// lookup for cross-process port transfers.
pub fn lookup_shared_event(pid: u32, port: u32) -> u64 {
    if port == 0 {
        return 0;
    }
    let (mtx, _) = shared_event_sync();
    let table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    table
        .pid_port_to_id
        .get(&(pid, port))
        .copied()
        .or_else(|| table.port_to_id.get(&port).copied())
        .unwrap_or(0)
}

/// Bind an additional `(pid, port)` reference to an existing shared event ID.
pub fn retain_shared_event(event_id: u64, pid: u32, port: u32) -> bool {
    if event_id == 0 {
        return false;
    }
    let (mtx, _) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if !table.values.contains_key(&event_id) {
        return false;
    }
    *table.refcounts.entry(event_id).or_insert(0) += 1;
    if port != 0 {
        table.pid_port_to_id.insert((pid, port), event_id);
        table.port_to_id.entry(port).or_insert(event_id);
    }
    true
}

/// Advance a shared event's signaled value monotonically and wake waiters.
pub fn signal_shared_event(event_id: u64, value: u64) -> u64 {
    if event_id == 0 {
        return 0;
    }
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    let entry = table.values.entry(event_id).or_insert(0);
    if value > *entry {
        *entry = value;
        SHARED_EVENT_SIGNAL_GEN.fetch_add(1, Ordering::Release);
        cvar.notify_all();
    }
    *entry
}

/// Read the current signaled value of a shared event.
pub fn shared_event_value(event_id: u64) -> u64 {
    if event_id == 0 {
        return 0;
    }
    let (mtx, _) = shared_event_sync();
    let table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    table.values.get(&event_id).copied().unwrap_or(0)
}

/// Wait until a shared event reaches at least `value` or `timeout_ms` elapses.
pub fn wait_shared_event(event_id: u64, value: u64, timeout_ms: u64) -> bool {
    if event_id == 0 {
        return true;
    }
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if table.values.get(&event_id).copied().unwrap_or(0) >= value {
        return true;
    }
    if timeout_ms == 0 {
        return false;
    }
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if table.values.get(&event_id).copied().unwrap_or(0) >= value {
            return true;
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        let (next, res) = cvar
            .wait_timeout(table, deadline - now)
            .unwrap_or_else(|e| e.into_inner());
        table = next;
        if res.timed_out() {
            return table.values.get(&event_id).copied().unwrap_or(0) >= value;
        }
    }
}

/// Unregister a `(pid, port)` binding and drop the event when its last ref goes away.
pub fn unregister_shared_event(pid: u32, port: u32, event_id: u64) {
    let (mtx, cvar) = shared_event_sync();
    let mut table = mtx.lock().unwrap_or_else(|e| e.into_inner());
    if port != 0 && table.pid_port_to_id.get(&(pid, port)).copied() == Some(event_id) {
        table.pid_port_to_id.remove(&(pid, port));
    }
    if event_id == 0 {
        return;
    }
    let remove_all = match table.refcounts.get_mut(&event_id) {
        Some(rc) if *rc > 1 => {
            *rc -= 1;
            false
        }
        _ => true,
    };
    if remove_all {
        table.refcounts.remove(&event_id);
        table.values.remove(&event_id);
        table.pid_port_to_id.retain(|_, v| *v != event_id);
        table.port_to_id.retain(|_, v| *v != event_id);
        cvar.notify_all();
    }
}

/// Parse `IOMobileFramebuffer` `SwapEnd` (selector 5) wait and signal event slots.
/// Layout (matches iOS 27 `IOMobileFramebuffer.framework`:
/// - 5 slots, wait values at `0x50 + 8*slot` (`u64`), signal values at `0x78 + 8*slot` (`u64`)
/// - wait ports at `0x2a8 + 4*slot` (`u32`), signal ports at `0x2bc + 4*slot` (`u32`)
pub fn parse_swap_end_events(pid: u32, inband: &[u8]) -> (Vec<(u64, u64)>, Vec<(u64, u64)>) {
    let mut waits = Vec::new();
    let mut signals = Vec::new();
    let delta = tv_swap_delta(crate::darwin::sysctl::tv_guest(), inband.len());
    if inband.len() < 0x2d0 + delta {
        return (waits, signals);
    }
    for slot in 0..5usize {
        let wait_port = u32::from_le_bytes(
            inband[0x2a8 + delta + 4 * slot..0x2a8 + delta + 4 * slot + 4]
                .try_into()
                .unwrap(),
        );
        let sig_port = u32::from_le_bytes(
            inband[0x2bc + delta + 4 * slot..0x2bc + delta + 4 * slot + 4]
                .try_into()
                .unwrap(),
        );
        let wait_val = u64::from_le_bytes(
            inband[0x50 + 8 * slot..0x50 + 8 * slot + 8]
                .try_into()
                .unwrap(),
        );
        let sig_val = u64::from_le_bytes(
            inband[0x78 + 8 * slot..0x78 + 8 * slot + 8]
                .try_into()
                .unwrap(),
        );
        if wait_port != 0 {
            let ev_id = lookup_shared_event(pid, wait_port);
            if ev_id != 0 {
                waits.push((ev_id, wait_val));
            }
        }
        if sig_port != 0 {
            let ev_id = lookup_shared_event(pid, sig_port);
            if ev_id != 0 {
                signals.push((ev_id, sig_val));
            }
        }
    }
    (waits, signals)
}

