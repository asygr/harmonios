//! Host Wi-Fi control-plane bridge (`Apple80211` ioctls and `PF_SYSTEM`
//! `SYSPROTO_EVENT` delivery) for Full iOS Simulator Mode.
//!
//! - Mirrors live host Wi-Fi state and nearby AP scan results supplied from
//!   HarmonyOS `@kit.ConnectivityKit` (`wifiManager`) over N-API.
//! - Answers `SIOCGA80211` (`0xc028_69c9`) and `SIOCSA80211` (`0x8028_69c8`)
//!   ioctls for `en0`.
//! - Synthesizes minimal valid IEEE 802.11 Information Elements (SSID, rates,
//!   RSN) when the host platform does not expose raw beacon IEs.
//! - Delivers Darwin `KEV_IEEE80211_CLASS` / `KEV_NETWORK_CLASS` kernel events
//!   to subscribed `PF_SYSTEM` (`SYSPROTO_EVENT`) sockets.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use crate::darwin::abi::Errno;
use crate::darwin::sim_socket::{copy_in_bytes, copy_out_bytes};
use crate::darwin::{Process, TrapFrame};

pub const SIOCGA80211: u32 = 0xc028_69c9;
pub const SIOCSA80211: u32 = 0x8028_69c8;
pub const SIOCSIFFLAGS: u32 = 0x8020_6910;
pub const SIOCAIFADDR: u32 = 0x8040_691a;
pub const SIOCAIFADDR_IN6: u32 = 0x8080_691a;

pub const MAX_SCAN_RESULTS: usize = 64;
const MAX_SCAN_CHANNELS: usize = 64;

// Darwin kernel event constants (sys/kern_event.h)
const KEV_VENDOR_APPLE: u32 = 1;
const KEV_CLASS_NETWORK: u32 = 1;
const KEV_CLASS_IEEE80211: u32 = 6;
const KEV_SUBCLASS_INET: u32 = 1;
const KEV_SUBCLASS_DL: u32 = 2;
const KEV_SUBCLASS_80211: u32 = 1;

const KEV_INET_NEW_ADDR: u32 = 1;
const KEV_INET_ADDR_DELETED: u32 = 3;
const KEV_DL_LINK_OFF: u32 = 12;
const KEV_DL_LINK_ON: u32 = 13;

// Apple80211 event codes
const EVT_POWER_CHANGED: u32 = 1;
const EVT_SSID_CHANGED: u32 = 2;
const EVT_BSSID_CHANGED: u32 = 3;
const EVT_LINK_CHANGED: u32 = 4;
const EVT_ASSOC_DONE: u32 = 9;
const EVT_SCAN_DONE: u32 = 10;

// Apple80211 channel flags
const CHAN_FLAG_20MHZ: u32 = 0x0002;
const CHAN_FLAG_2GHZ: u32 = 0x0008;
const CHAN_FLAG_5GHZ: u32 = 0x0010;
const CHAN_FLAG_ACTIVE: u32 = 0x0080;
const CHAN_FLAG_80MHZ: u32 = 0x0400;

pub const SEC_UNKNOWN: u8 = 0;
pub const SEC_OPEN: u8 = 1;
pub const SEC_WEP: u8 = 2;
pub const SEC_WPA2_PSK: u8 = 3;
pub const SEC_WPA3_SAE: u8 = 4;
pub const SEC_EAP: u8 = 5;

const SUPPORTED_FREQS: &[u16] = &[
    2412, 2417, 2422, 2427, 2432, 2437, 2442, 2447, 2452, 2457, 2462, 2467, 2472,
    5180, 5200, 5220, 5240, 5260, 5280, 5300, 5320,
    5500, 5520, 5540, 5560, 5580, 5600, 5620, 5640, 5660, 5680, 5700,
    5745, 5765, 5785, 5805, 5825,
];

/// Snapshot of the host's currently associated Wi-Fi link.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiReport {
    pub powered: bool,
    pub associated: bool,
    pub rssi: i32,
    pub frequency: u32,
    pub link_speed: u32,
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub security: u8,
}

/// One nearby AP discovered by the host Wi-Fi scanner.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WifiScanEntry {
    pub rssi: i32,
    pub frequency: u32,
    pub capability: u16,
    pub security: u8,
    pub ssid: Vec<u8>,
    pub bssid: [u8; 6],
    pub ies: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
struct KevSub {
    write_fd: i32,
    vendor: u32,
    kev_class: u32,
    kev_subclass: u32,
    filtered: bool,
}

#[derive(Default)]
struct WifiControlState {
    has_report: bool,
    guest_off: bool,
    report: WifiReport,
    latest_scans: Vec<WifiScanEntry>,
    active_scans: Vec<WifiScanEntry>,
    scan_enumerating: bool,
    scan_index: usize,
    scan_channels: Vec<u32>,
    kev_subs: HashMap<i32, KevSub>, // key = host_fd of guest's PF_SYSTEM socket
}

static ENABLED: AtomicBool = AtomicBool::new(true);
static SCAN_REQUEST_SEQ: AtomicU64 = AtomicU64::new(0);
static KEV_ID_COUNTER: AtomicU32 = AtomicU32::new(1);
static STATE: OnceLock<Mutex<WifiControlState>> = OnceLock::new();

fn state() -> &'static Mutex<WifiControlState> {
    STATE.get_or_init(|| Mutex::new(WifiControlState::default()))
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

/// Monotonic sequence incremented whenever the guest issues `SCAN_REQ` / `SCAN_REQ_MULTIPLE`.
pub fn scan_request_seq() -> u64 {
    SCAN_REQUEST_SEQ.load(Ordering::Acquire)
}

fn default_fallback_report() -> WifiReport {
    let info = super::current_info();
    WifiReport {
        powered: true,
        associated: info.online,
        rssi: -52,
        frequency: 5180,
        link_speed: 866,
        ssid: b"HarmonyOS Wi-Fi".to_vec(),
        bssid: [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x02],
        security: SEC_WPA2_PSK,
    }
}

fn effective_report(st: &WifiControlState) -> WifiReport {
    let mut r = if st.has_report {
        st.report.clone()
    } else {
        default_fallback_report()
    };
    if st.guest_off {
        r.powered = false;
        r.associated = false;
        r.ssid.clear();
        r.bssid = [0; 6];
        r.security = SEC_UNKNOWN;
    }
    r
}

/// Return the live host Wi-Fi report if HarmonyOS has delivered one.
pub fn current_host_report() -> Option<WifiReport> {
    let st = state().lock().unwrap_or_else(|e| e.into_inner());
    if st.has_report {
        Some(effective_report(&st))
    } else {
        None
    }
}

/// Convert Wi-Fi RSSI (dBm) to standard iOS status bar signal bars (`0..=3`).
pub fn rssi_to_wifi_bars(rssi: i32) -> i32 {
    if rssi >= -60 {
        3
    } else if rssi >= -75 {
        2
    } else if rssi >= -90 {
        1
    } else {
        0
    }
}

fn freq_to_channel(freq: u32) -> u32 {
    if freq == 2484 {
        return 14;
    }
    if (2412..=2472).contains(&freq) {
        return (freq - 2407) / 5;
    }
    if (5180..=5885).contains(&freq) {
        return (freq - 5000) / 5;
    }
    if (5955..=7115).contains(&freq) {
        return (freq - 5950) / 5;
    }
    36
}

fn encode_channel(freq: u32) -> [u8; 12] {
    let mut out = [0u8; 12];
    let ch = freq_to_channel(freq);
    let flags = if (2400..3000).contains(&freq) {
        CHAN_FLAG_2GHZ | CHAN_FLAG_20MHZ | CHAN_FLAG_ACTIVE
    } else {
        CHAN_FLAG_5GHZ | CHAN_FLAG_80MHZ | CHAN_FLAG_ACTIVE
    };
    out[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
    out[4..8].copy_from_slice(&ch.to_le_bytes());
    out[8..12].copy_from_slice(&flags.to_le_bytes());
    out
}

/// Builds minimal IEEE 802.11 Information Elements (SSID + Rates + optional RSN).
pub fn build_ies(ssid: &[u8], security: u8, cap: usize) -> Vec<u8> {
    let mut dst = Vec::with_capacity(64.min(cap));
    let mut push_ie = |id: u8, data: &[u8]| {
        if dst.len() + 2 + data.len() > cap || data.len() > 255 {
            return;
        }
        dst.push(id);
        dst.push(data.len() as u8);
        dst.extend_from_slice(data);
    };
    let slen = ssid.len().min(32);
    push_ie(0, &ssid[..slen]);
    const RATES: [u8; 8] = [0x82, 0x84, 0x8b, 0x96, 0x0c, 0x12, 0x18, 0x24];
    push_ie(1, &RATES);
    const EXT_RATES: [u8; 4] = [0x30, 0x48, 0x60, 0x6c];
    push_ie(50, &EXT_RATES);
    if security == SEC_WPA2_PSK || security == SEC_WPA3_SAE || security == SEC_EAP {
        let akm = match security {
            SEC_WPA3_SAE => 0x08u8,
            SEC_EAP => 0x01u8,
            _ => 0x02u8,
        };
        let rsn_cap_lo = if security == SEC_WPA3_SAE { 0xc0u8 } else { 0x00u8 };
        let rsn: [u8; 20] = [
            0x01, 0x00, // version 1
            0x00, 0x0f, 0xac, 0x04, // group cipher: CCMP
            0x01, 0x00, // pairwise count: 1
            0x00, 0x0f, 0xac, 0x04, // pairwise cipher: CCMP
            0x01, 0x00, // AKM count: 1
            0x00, 0x0f, 0xac, akm, // AKM: 802.1X / PSK / SAE
            rsn_cap_lo, 0x00, // RSN capabilities
        ];
        push_ie(48, &rsn);
    }
    dst
}

fn send_kev_raw(write_fd: i32, pkt: &[u8]) {
    #[cfg(unix)]
    unsafe {
        extern "C" {
            fn send(fd: i32, buf: *const u8, len: usize, flags: i32) -> isize;
        }
        const MSG_DONTWAIT: i32 = 0x40;
        #[cfg(target_os = "macos")]
        const MSG_NOSIGNAL: i32 = 0;
        #[cfg(not(target_os = "macos"))]
        const MSG_NOSIGNAL: i32 = 0x4000;
        let _ = send(write_fd, pkt.as_ptr(), pkt.len(), MSG_DONTWAIT | MSG_NOSIGNAL);
    }
}

fn make_kev_packet(kev_class: u32, kev_subclass: u32, event_code: u32, payload: &[u8]) -> Vec<u8> {
    let total = 24 + payload.len();
    let mut pkt = vec![0u8; total];
    let id = KEV_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    pkt[0..4].copy_from_slice(&(total as u32).to_le_bytes());
    pkt[4..8].copy_from_slice(&KEV_VENDOR_APPLE.to_le_bytes());
    pkt[8..12].copy_from_slice(&kev_class.to_le_bytes());
    pkt[12..16].copy_from_slice(&kev_subclass.to_le_bytes());
    pkt[16..20].copy_from_slice(&id.to_le_bytes());
    pkt[20..24].copy_from_slice(&event_code.to_le_bytes());
    pkt[24..].copy_from_slice(payload);
    pkt
}

fn deliver_event(subs: &[KevSub], kev_class: u32, kev_subclass: u32, event_code: u32, payload: &[u8]) {
    let pkt = make_kev_packet(kev_class, kev_subclass, event_code, payload);
    for s in subs {
        if !s.filtered {
            continue;
        }
        if s.vendor != 0 && s.vendor != KEV_VENDOR_APPLE {
            continue;
        }
        if s.kev_class != 0 && s.kev_class != kev_class {
            continue;
        }
        if s.kev_subclass != 0 && s.kev_subclass != kev_subclass {
            continue;
        }
        send_kev_raw(s.write_fd, &pkt);
    }
}

fn make_80211_payload(extra: &[u8]) -> Vec<u8> {
    let mut buf = vec![0u8; 16 + extra.len()];
    buf[0..3].copy_from_slice(b"en0");
    if !extra.is_empty() {
        buf[16..].copy_from_slice(extra);
    }
    buf
}

fn make_link_changed_data(r: &WifiReport) -> [u8; 32] {
    let assoc = r.powered && r.associated;
    let rssi = r.rssi.clamp(-100, -20);
    let noise: i16 = -95;
    let snr: u16 = (rssi + 95).max(0) as u16;
    let mut lc = [0u8; 32];
    lc[0] = if assoc { 0 } else { 1 }; // down
    lc[4..8].copy_from_slice(&rssi.to_le_bytes());
    lc[8..10].copy_from_slice(&snr.to_le_bytes());
    lc[10..12].copy_from_slice(&(noise as u16).to_le_bytes());
    lc
}

fn make_dl_payload() -> [u8; 24] {
    let mut d = [0u8; 24];
    d[0..4].copy_from_slice(&2u32.to_le_bytes()); // IFNET_FAMILY_ETHERNET
    d[4..8].copy_from_slice(&0u32.to_le_bytes()); // unit 0
    d[8..10].copy_from_slice(b"en");
    d
}

fn make_inet_payload(addr: [u8; 4], mask: [u8; 4]) -> [u8; 52] {
    let mut d = [0u8; 52];
    let m = if mask == [0; 4] { [255, 255, 255, 0] } else { mask };
    let a_h = u32::from_be_bytes(addr);
    let m_h = u32::from_be_bytes(m);
    let net_h = a_h & m_h;
    let bcast = [addr[0] | !m[0], addr[1] | !m[1], addr[2] | !m[2], addr[3] | !m[3]];
    d[0..4].copy_from_slice(&2u32.to_le_bytes()); // IFNET_FAMILY_ETHERNET
    d[4..8].copy_from_slice(&0u32.to_le_bytes()); // unit 0
    d[8..10].copy_from_slice(b"en");
    d[24..28].copy_from_slice(&addr); // network order
    d[28..32].copy_from_slice(&net_h.to_le_bytes());
    d[32..36].copy_from_slice(&m_h.to_le_bytes());
    d[36..40].copy_from_slice(&net_h.to_le_bytes());
    d[40..44].copy_from_slice(&m_h.to_le_bytes());
    d[44..48].copy_from_slice(&bcast); // network order
    d
}

fn make_assoc_done_payload(result: i32) -> Vec<u8> {
    let mut b = vec![0u8; 0x21c];
    b[0x214..0x218].copy_from_slice(&result.to_le_bytes());
    b[0x218..0x21c].copy_from_slice(&1u32.to_le_bytes()); // given = 1
    make_80211_payload(&b)
}

/// Register a newly opened `PF_SYSTEM` / `SYSPROTO_EVENT` socketpair.
pub fn register_kev_socket(read_host_fd: i32, write_host_fd: i32) {
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    st.kev_subs.insert(
        read_host_fd,
        KevSub {
            write_fd: write_host_fd,
            vendor: 0,
            kev_class: 0,
            kev_subclass: 0,
            filtered: false,
        },
    );
}

/// Remove a closed `PF_SYSTEM` / `SYSPROTO_EVENT` socket.
pub fn unregister_kev_socket(read_host_fd: i32) {
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    st.kev_subs.remove(&read_host_fd);
}

/// Configure `SIOCSKEVFILT` filter (`{ u32 vendor, u32 class, u32 subclass }`).
pub fn set_kev_filter(read_host_fd: i32, vendor: u32, kev_class: u32, kev_subclass: u32) {
    let (write_fd_opt, report_opt) = {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        let Some(sub) = st.kev_subs.get_mut(&read_host_fd) else {
            return;
        };
        sub.vendor = vendor;
        sub.kev_class = kev_class;
        sub.kev_subclass = kev_subclass;
        sub.filtered = true;
        let write_fd = sub.write_fd;
        let r = effective_report(&st);
        let up = r.powered && r.associated;
        let vendor_ok = vendor == 0 || vendor == KEV_VENDOR_APPLE;
        let class_ok = kev_class == 0 || kev_class == KEV_CLASS_IEEE80211;
        let subclass_ok = kev_subclass == 0 || kev_subclass == KEV_SUBCLASS_80211;
        let wfd = if up && vendor_ok && class_ok && subclass_ok {
            Some(write_fd)
        } else {
            None
        };
        (wfd, if wfd.is_some() { Some(r) } else { None })
    };
    if let (Some(wfd), Some(r)) = (write_fd_opt, report_opt) {
        let lc = make_link_changed_data(&r);
        let payload = make_80211_payload(&lc);
        let pkt = make_kev_packet(KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_LINK_CHANGED, &payload);
        send_kev_raw(wfd, &pkt);
    }
}

/// Update current connected Wi-Fi link snapshot from the host platform.
pub fn update_report(new_report: WifiReport) {
    let (events, subs) = {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        let first = !st.has_report;
        let prev = effective_report(&st);
        st.report = new_report;
        st.has_report = true;
        let now = effective_report(&st);
        let mut events: Vec<(u32, u32, u32, Vec<u8>)> = Vec::new();
        let prev_assoc = !first && prev.powered && prev.associated;
        let now_assoc = now.powered && now.associated;
        if first || prev.powered != now.powered {
            events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_POWER_CHANGED, make_80211_payload(&[])));
        }
        let rssi_changed = now_assoc
            && (prev.rssi.abs_diff(now.rssi) >= 3
                || rssi_to_wifi_bars(prev.rssi) != rssi_to_wifi_bars(now.rssi));
        let link_changed = first
            || prev_assoc != now_assoc
            || prev.ssid != now.ssid
            || prev.bssid != now.bssid
            || prev.security != now.security;
        if link_changed {
            let lc = make_link_changed_data(&now);
            events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_SSID_CHANGED, make_80211_payload(&[])));
            events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_BSSID_CHANGED, make_80211_payload(&[])));
            if now_assoc {
                events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_ASSOC_DONE, make_assoc_done_payload(1)));
            }
            events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_LINK_CHANGED, make_80211_payload(&lc)));
        } else if rssi_changed {
            let lc = make_link_changed_data(&now);
            events.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_LINK_CHANGED, make_80211_payload(&lc)));
        }
        if prev_assoc != now_assoc {
            events.push((
                KEV_CLASS_NETWORK,
                KEV_SUBCLASS_DL,
                if now_assoc { KEV_DL_LINK_ON } else { KEV_DL_LINK_OFF },
                make_dl_payload().to_vec(),
            ));
        }
        let subs: Vec<KevSub> = st.kev_subs.values().copied().collect();
        (events, subs)
    };
    for (cls, sub, code, payload) in events {
        deliver_event(&subs, cls, sub, code, &payload);
    }
}

/// Replace cached nearby AP scan results and emit `SCAN_DONE` if no enumeration is active.
pub fn update_scan_results(mut entries: Vec<WifiScanEntry>) {
    entries.truncate(MAX_SCAN_RESULTS);
    let (emit_scan_done, subs) = {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        let has_entries = !entries.is_empty();
        st.latest_scans = entries;
        let emit = if !st.scan_enumerating {
            st.active_scans = st.latest_scans.clone();
            st.scan_index = 0;
            has_entries && !st.guest_off
        } else {
            false
        };
        let subs: Vec<KevSub> = if emit {
            st.kev_subs.values().copied().collect()
        } else {
            Vec::new()
        };
        (emit, subs)
    };
    if emit_scan_done {
        deliver_event(&subs, KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_SCAN_DONE, &make_80211_payload(&[]));
    }
}

/// Encode an `apple80211_scan_result` (2280-byte iOS 27 layout, IE len at `+0x8a`, IEs at `+0x8c`).
pub fn encode_scan_entry(entry: &WifiScanEntry, req_len: usize, caller_ie_room: u16) -> Result<Vec<u8>, Errno> {
    if req_len < 0x90 {
        return Err(Errno::Einval);
    }
    let mut buf = vec![0u8; req_len];
    let mut max_ie = req_len.saturating_sub(0x8c).min(1024);
    if caller_ie_room > 0 && (caller_ie_room as usize) < max_ie {
        max_ie = caller_ie_room as usize;
    }

    let ver: u32 = 1;
    let ch = encode_channel(if entry.frequency != 0 { entry.frequency } else { 2437 });
    let noise_known: u16 = 1;
    let noise: i16 = -95;
    let rssi: i16 = entry.rssi.clamp(-100, -20) as i16;
    let snr: i16 = (rssi - noise).max(0);
    let beacon_iv: u16 = 100;
    let protected = entry.security >= SEC_WEP;
    let mut cap: u16 = if entry.capability != 0 {
        entry.capability
    } else if protected {
        0x0431
    } else {
        0x0421
    };
    if protected {
        cap |= 0x0010;
    } else {
        cap &= !0x0010;
    }
    let rate_count: u8 = 12;
    const RATES: [u32; 12] = [1, 2, 5, 11, 6, 9, 12, 18, 24, 36, 48, 54];
    let slen = entry.ssid.len().min(32);

    buf[0x00..0x04].copy_from_slice(&ver.to_le_bytes());
    buf[0x04..0x10].copy_from_slice(&ch);
    buf[0x10..0x12].copy_from_slice(&noise_known.to_le_bytes());
    buf[0x12..0x14].copy_from_slice(&noise.to_le_bytes());
    buf[0x14..0x16].copy_from_slice(&snr.to_le_bytes());
    buf[0x16..0x18].copy_from_slice(&rssi.to_le_bytes());
    buf[0x18..0x1a].copy_from_slice(&beacon_iv.to_le_bytes());
    buf[0x1a..0x1c].copy_from_slice(&cap.to_le_bytes());
    buf[0x1c..0x22].copy_from_slice(&entry.bssid);
    buf[0x22] = rate_count;
    for (i, r) in RATES.iter().enumerate() {
        let off = 0x24 + i * 4;
        buf[off..off + 4].copy_from_slice(&r.to_le_bytes());
    }
    buf[0x60] = slen as u8;
    if slen > 0 {
        buf[0x61..0x61 + slen].copy_from_slice(&entry.ssid[..slen]);
    }
    let ies = if max_ie > 0 {
        if !entry.ies.is_empty() {
            entry.ies[..entry.ies.len().min(max_ie)].to_vec()
        } else {
            build_ies(&entry.ssid, entry.security, max_ie)
        }
    } else {
        Vec::new()
    };
    buf[0x8a..0x8c].copy_from_slice(&(ies.len() as u16).to_le_bytes());
    if !ies.is_empty() {
        buf[0x8c..0x8c + ies.len()].copy_from_slice(&ies);
    }
    Ok(buf)
}

fn entry_from_report(r: &WifiReport) -> WifiScanEntry {
    WifiScanEntry {
        rssi: r.rssi,
        frequency: if r.frequency != 0 { r.frequency } else { 5180 },
        capability: 0,
        security: r.security,
        ssid: r.ssid.clone(),
        bssid: r.bssid,
        ies: Vec::new(),
    }
}

fn give_guest(process: &Process, req_data: u64, req_len: u32, src: &[u8]) -> Result<(), Errno> {
    if req_data == 0 || req_len == 0 {
        return Ok(());
    }
    let mut out = vec![0u8; req_len as usize];
    let n = out.len().min(src.len());
    out[..n].copy_from_slice(&src[..n]);
    copy_out_bytes(process, req_data, &out).map_err(|_| Errno::Efault)
}

fn write_req(process: &Process, arg: u64, req: &[u8; 40]) -> Result<(), Errno> {
    copy_out_bytes(process, arg, req).map_err(|_| Errno::Efault)
}

fn handle_get_a80211(process: &Process, arg: u64, req: &mut [u8; 40]) -> Result<(), Errno> {
    let req_type = i32::from_le_bytes(req[16..20].try_into().unwrap());
    let req_len = u32::from_le_bytes(req[24..28].try_into().unwrap());
    let req_data = u64::from_le_bytes(req[32..40].try_into().unwrap());

    let r = {
        let st = state().lock().unwrap_or_else(|e| e.into_inner());
        effective_report(&st)
    };
    let assoc = r.powered && r.associated;

    match req_type {
        12 => {
            // CARD_CAPABILITIES
            let mut bits = [0u8; 32];
            for bit in [2u8, 3, 6, 9, 10, 14, 17, 19, 20] {
                bits[(bit / 8) as usize] |= 1u8 << (bit % 8);
            }
            give_guest(process, req_data, req_len, &bits)
        }
        19 => {
            // POWER
            let mut ans = [0u8; 24];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes()); // version
            ans[4..8].copy_from_slice(&1u32.to_le_bytes()); // num_radios
            ans[8..12].copy_from_slice(&(if r.powered { 1u32 } else { 0u32 }).to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        15 => {
            // OP_MODE: STA = 1
            req[20..24].copy_from_slice(&1i32.to_le_bytes());
            write_req(process, arg, req)
        }
        5 | 18 | 96 | 57 => {
            // POWERSAVE / INT_MIT / VIRTUAL_IF_ROLE / WOW
            req[20..24].copy_from_slice(&0i32.to_le_bytes());
            write_req(process, arg, req)
        }
        97 => {
            // VIRTUAL_IF_PARENT
            let mut parent = [0u8; 16];
            parent[..3].copy_from_slice(b"en0");
            give_guest(process, req_data, req_len, &parent)
        }
        7 => {
            // TXPOWER
            req[20..24].copy_from_slice(&20i32.to_le_bytes());
            write_req(process, arg, req)
        }
        8 => {
            // RATE
            let rate = if assoc {
                (if r.link_speed != 0 { r.link_speed } else { 866 }) as i32
            } else {
                0
            };
            req[20..24].copy_from_slice(&rate.to_le_bytes());
            write_req(process, arg, req)
        }
        13 => {
            // STATE: 4 = RUN, 0 = INIT
            let st_val: i32 = if assoc { 4 } else { 0 };
            req[20..24].copy_from_slice(&st_val.to_le_bytes());
            write_req(process, arg, req)?;
            if req_data != 0 && req_len >= 8 {
                let mut ans = [0u8; 8];
                ans[0..4].copy_from_slice(&1i32.to_le_bytes());
                ans[4..8].copy_from_slice(&st_val.to_le_bytes());
                give_guest(process, req_data, req_len, &ans)?;
            }
            Ok(())
        }
        14 => {
            // PHY_MODE
            let active: u32 = if r.frequency < 4000 { 0x10 } else { 0x80 };
            let mut ans = [0u8; 12];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes());
            ans[4..8].copy_from_slice(&0x1ffu32.to_le_bytes());
            ans[8..12].copy_from_slice(&(if assoc { active } else { 0 }).to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        21 => {
            // ASSOCIATE_RESULT: 1 = success, 2 = failure
            req[20..24].copy_from_slice(&(if assoc { 1i32 } else { 2i32 }).to_le_bytes());
            write_req(process, arg, req)
        }
        28 => {
            // LOCALE: 1 = FCC/US
            req[20..24].copy_from_slice(&1i32.to_le_bytes());
            write_req(process, arg, req)
        }
        39 => {
            // TX_NSS
            req[20..24].copy_from_slice(&2i32.to_le_bytes());
            write_req(process, arg, req)
        }
        43 | 44 => {
            // DRIVER_VERSION / HARDWARE_VERSION
            let mut ver = [0u8; 256];
            let s = b"Harmonios Wi-Fi Bridge";
            ver[..s.len()].copy_from_slice(s);
            give_guest(process, req_data, req_len, &ver)
        }
        50 | 51 => {
            // COUNTRY_CODE
            let cc = b"US\0";
            give_guest(process, req_data, req_len, cc)?;
            req[24..28].copy_from_slice(&2u32.to_le_bytes());
            write_req(process, arg, req)
        }
        106 => {
            // RSSI_BOUNDS
            let mut ans = [0u8; 16];
            ans[0..4].copy_from_slice(&1i32.to_le_bytes());
            ans[4..8].copy_from_slice(&(-100i32).to_le_bytes());
            ans[8..12].copy_from_slice(&(-20i32).to_le_bytes());
            ans[12..16].copy_from_slice(&(-80i32).to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        207 => {
            // CHANNELS_INFO (10016 bytes)
            const INFO_SIZE: usize = 10016;
            if (req_len as usize) < INFO_SIZE {
                return Err(Errno::Einval);
            }
            let mut buf = vec![0u8; INFO_SIZE];
            let count = SUPPORTED_FREQS.len() as u16;
            buf[12..14].copy_from_slice(&count.to_le_bytes());
            for (i, &freq) in SUPPORTED_FREQS.iter().enumerate() {
                let ch = encode_channel(u32::from(freq));
                buf[0x32e + i] = ch[4]; // channel number
                buf[0x12d0 + i * 4..0x12d0 + i * 4 + 4].copy_from_slice(&ch[8..12]);
            }
            give_guest(process, req_data, req_len, &buf)
        }
        27 | 254 => {
            // SUPPORTED_CHANNELS / SUPPORTED_CHANNELS_EXT
            let mut buf = vec![0u8; 8 + SUPPORTED_FREQS.len() * 12];
            buf[0..4].copy_from_slice(&1u32.to_le_bytes());
            buf[4..8].copy_from_slice(&(SUPPORTED_FREQS.len() as u32).to_le_bytes());
            for (i, &freq) in SUPPORTED_FREQS.iter().enumerate() {
                let ch = encode_channel(u32::from(freq));
                buf[8 + i * 12..8 + i * 12 + 12].copy_from_slice(&ch);
            }
            give_guest(process, req_data, req_len, &buf)
        }
        1 => {
            // SSID
            if !assoc || r.ssid.is_empty() {
                return Err(Errno::Enxio);
            }
            let slen = r.ssid.len().min(32);
            give_guest(process, req_data, req_len, &r.ssid[..slen])?;
            req[24..28].copy_from_slice(&(slen as u32).to_le_bytes());
            write_req(process, arg, req)
        }
        2 => {
            // AUTH_TYPE
            if !assoc {
                return Err(Errno::Enxio);
            }
            let upper: u32 = match r.security {
                SEC_WPA2_PSK => 8,
                SEC_WPA3_SAE => 64,
                SEC_EAP => 4,
                _ => 0,
            };
            let mut ans = [0u8; 16];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes());
            ans[4..8].copy_from_slice(&1u32.to_le_bytes()); // OPEN
            ans[8..12].copy_from_slice(&upper.to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        4 => {
            // CHANNEL
            if !assoc {
                return Err(Errno::Enxio);
            }
            let mut ans = [0u8; 16];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes());
            ans[4..16].copy_from_slice(&encode_channel(if r.frequency != 0 { r.frequency } else { 5180 }));
            give_guest(process, req_data, req_len, &ans)
        }
        9 => {
            // BSSID
            if !assoc {
                return Err(Errno::Enxio);
            }
            give_guest(process, req_data, req_len, &r.bssid)
        }
        16 => {
            // RSSI (52 bytes)
            if !assoc {
                return Err(Errno::Enxio);
            }
            let v = r.rssi.clamp(-100, -20);
            let mut ans = [0u8; 52];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes());
            ans[4..8].copy_from_slice(&1u32.to_le_bytes());
            ans[12..16].copy_from_slice(&v.to_le_bytes());
            ans[28..32].copy_from_slice(&v.to_le_bytes());
            ans[32..36].copy_from_slice(&v.to_le_bytes());
            ans[48..52].copy_from_slice(&v.to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        17 => {
            // NOISE (52 bytes)
            if !assoc {
                return Err(Errno::Enxio);
            }
            let v: i32 = -95;
            let mut ans = [0u8; 52];
            ans[0..4].copy_from_slice(&1u32.to_le_bytes());
            ans[4..8].copy_from_slice(&1u32.to_le_bytes());
            ans[12..16].copy_from_slice(&v.to_le_bytes());
            ans[28..32].copy_from_slice(&v.to_le_bytes());
            ans[32..36].copy_from_slice(&v.to_le_bytes());
            ans[48..52].copy_from_slice(&v.to_le_bytes());
            give_guest(process, req_data, req_len, &ans)
        }
        11 => {
            // SCAN_RESULT
            if !r.powered {
                let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                st.scan_enumerating = false;
                return Err(Errno::Eio);
            }
            let next_entry = {
                let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                let mut found: Option<WifiScanEntry> = None;
                if !st.active_scans.is_empty() {
                    while st.scan_index < st.active_scans.len() {
                        let cand = st.active_scans[st.scan_index].clone();
                        st.scan_index += 1;
                        let ch = freq_to_channel(cand.frequency);
                        if st.scan_channels.is_empty() || st.scan_channels.contains(&ch) {
                            found = Some(cand);
                            break;
                        }
                    }
                } else {
                    let idx = st.scan_index;
                    st.scan_index += 1;
                    let cur = effective_report(&st);
                    let ch = freq_to_channel(cur.frequency);
                    if cur.powered
                        && cur.associated
                        && idx == 0
                        && (st.scan_channels.is_empty() || st.scan_channels.contains(&ch))
                    {
                        found = Some(entry_from_report(&cur));
                    }
                }
                st.scan_enumerating = found.is_some();
                found
            };
            let Some(entry) = next_entry else {
                return Err(Errno::Eio);
            };
            let mut ie_room_bytes = [0u8; 2];
            let caller_ie_room = if req_data != 0 && req_len >= 0x8c {
                if copy_in_bytes(process, req_data + 0x8a, &mut ie_room_bytes).is_ok() {
                    u16::from_le_bytes(ie_room_bytes)
                } else {
                    0
                }
            } else {
                0
            };
            let encoded = encode_scan_entry(&entry, req_len as usize, caller_ie_room)?;
            copy_out_bytes(process, req_data, &encoded).map_err(|_| Errno::Efault)
        }
        390 => Err(Errno::Eio), // BATCH_SCAN_RESULT end
        103 => {
            // CURRENT_NETWORK
            if !assoc {
                return Err(Errno::Enxio);
            }
            let mut ie_room_bytes = [0u8; 2];
            let caller_ie_room = if req_data != 0 && req_len >= 0x8c {
                if copy_in_bytes(process, req_data + 0x8a, &mut ie_room_bytes).is_ok() {
                    u16::from_le_bytes(ie_room_bytes)
                } else {
                    0
                }
            } else {
                0
            };
            let encoded = encode_scan_entry(&entry_from_report(&r), req_len as usize, caller_ie_room)?;
            copy_out_bytes(process, req_data, &encoded).map_err(|_| Errno::Efault)
        }
        80 => {
            // LINK_CHANGED_EVENT_DATA
            let lc = make_link_changed_data(&r);
            give_guest(process, req_data, req_len, &lc)
        }
        _ => Err(Errno::Enotsup),
    }
}

fn handle_set_a80211(process: &Process, req: &[u8; 40]) -> Result<(), Errno> {
    let req_type = i32::from_le_bytes(req[16..20].try_into().unwrap());
    let req_val = i32::from_le_bytes(req[20..24].try_into().unwrap());
    let req_len = u32::from_le_bytes(req[24..28].try_into().unwrap());
    let req_data = u64::from_le_bytes(req[32..40].try_into().unwrap());

    match req_type {
        10 | 86 => {
            // SCAN_REQ / SCAN_REQ_MULTIPLE
            let mut channels = Vec::new();
            if req_type == 10 && req_data != 0 && req_len >= 0x48 {
                let mut n_bytes = [0u8; 4];
                if copy_in_bytes(process, req_data + 0x44, &mut n_bytes).is_ok() {
                    let n = u32::from_le_bytes(n_bytes) as usize;
                    let avail = ((req_len as usize) - 0x48) / 12;
                    let count = n.min(avail).min(MAX_SCAN_CHANNELS);
                    for i in 0..count {
                        let mut ch_buf = [0u8; 12];
                        if copy_in_bytes(process, req_data + 0x48 + (i * 12) as u64, &mut ch_buf).is_ok() {
                            channels.push(u32::from_le_bytes(ch_buf[4..8].try_into().unwrap()));
                        }
                    }
                }
            }
            let (powered, subs) = {
                let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                let cur = effective_report(&st);
                if !cur.powered {
                    (false, Vec::new())
                } else {
                    st.active_scans = st.latest_scans.clone();
                    st.scan_index = 0;
                    st.scan_enumerating = true;
                    st.scan_channels = channels;
                    (true, st.kev_subs.values().copied().collect())
                }
            };
            if !powered {
                return Err(Errno::Enxio);
            }
            SCAN_REQUEST_SEQ.fetch_add(1, Ordering::Release);
            deliver_event(&subs, KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_SCAN_DONE, &make_80211_payload(&[]));
            Ok(())
        }
        19 => {
            // POWER
            let on = if req_data != 0 || req_len != 0 {
                if req_len < 12 {
                    return Err(Errno::Einval);
                }
                let mut st_bytes = [0u8; 4];
                copy_in_bytes(process, req_data + 8, &mut st_bytes).map_err(|_| Errno::Efault)?;
                u32::from_le_bytes(st_bytes) != 0
            } else {
                req_val != 0
            };
            let info = super::current_info();
            let (events, subs) = {
                let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
                let prev = effective_report(&st);
                st.guest_off = !on;
                let now = effective_report(&st);
                let mut evs = Vec::new();
                if prev.powered != now.powered {
                    evs.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_POWER_CHANGED, make_80211_payload(&[])));
                    let prev_assoc = prev.powered && prev.associated;
                    let now_assoc = now.powered && now.associated;
                    if prev_assoc != now_assoc {
                        let lc = make_link_changed_data(&now);
                        evs.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_SSID_CHANGED, make_80211_payload(&[])));
                        evs.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_BSSID_CHANGED, make_80211_payload(&[])));
                        if now_assoc {
                            evs.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_ASSOC_DONE, make_assoc_done_payload(1)));
                        }
                        evs.push((KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_LINK_CHANGED, make_80211_payload(&lc)));
                        evs.push((
                            KEV_CLASS_NETWORK,
                            KEV_SUBCLASS_DL,
                            if now_assoc { KEV_DL_LINK_ON } else { KEV_DL_LINK_OFF },
                            make_dl_payload().to_vec(),
                        ));
                        if info.online {
                            evs.push((
                                KEV_CLASS_NETWORK,
                                KEV_SUBCLASS_INET,
                                if now_assoc { KEV_INET_NEW_ADDR } else { KEV_INET_ADDR_DELETED },
                                make_inet_payload(info.ipv4_addr, info.ipv4_mask).to_vec(),
                            ));
                        }
                    }
                }
                let subs: Vec<KevSub> = st.kev_subs.values().copied().collect();
                (evs, subs)
            };
            for (cls, sub, code, payload) in events {
                deliver_event(&subs, cls, sub, code, &payload);
            }
            Ok(())
        }
        20 => {
            // ASSOCIATE
            let (cur, subs): (WifiReport, Vec<KevSub>) = {
                let st = state().lock().unwrap_or_else(|e| e.into_inner());
                (effective_report(&st), st.kev_subs.values().copied().collect())
            };
            if cur.powered && cur.associated {
                let lc = make_link_changed_data(&cur);
                deliver_event(&subs, KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_ASSOC_DONE, &make_assoc_done_payload(1));
                deliver_event(&subs, KEV_CLASS_IEEE80211, KEV_SUBCLASS_80211, EVT_LINK_CHANGED, &make_80211_payload(&lc));
                deliver_event(&subs, KEV_CLASS_NETWORK, KEV_SUBCLASS_DL, KEV_DL_LINK_ON, &make_dl_payload());
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// Intercept Apple80211 & interface write ioctls from `sim_socket::try_ioctl`.
pub fn try_ioctl(process: &Process, frame: &mut TrapFrame, req: u32, arg: u64) -> Option<bool> {
    if !is_enabled() {
        return None;
    }
    match req {
        SIOCGA80211 | SIOCSA80211 => {
            let mut buf = [0u8; 40];
            if arg == 0 || copy_in_bytes(process, arg, &mut buf).is_err() {
                return Some(process.complete_bsd_errno(frame, Errno::Efault));
            }
            let name_end = buf[..16].iter().position(|&b| b == 0).unwrap_or(16);
            if &buf[..name_end] != b"en0" {
                return Some(process.complete_bsd_errno(frame, Errno::Enxio));
            }
            let a_type = u32::from_le_bytes(buf[16..20].try_into().unwrap());
            let res = if req == SIOCGA80211 {
                handle_get_a80211(process, arg, &mut buf)
            } else {
                handle_set_a80211(process, &buf)
            };
            #[cfg(target_os = "linux")]
            {
                static A80211_LOG_COUNT: std::sync::atomic::AtomicU32 =
                    std::sync::atomic::AtomicU32::new(0);
                if A80211_LOG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
                    extern "C" {
                        fn hm_hw_log_str(msg: *const std::ffi::c_char);
                    }
                    let op = if req == SIOCGA80211 { "GET" } else { "SET" };
                    let line = format!(
                        "SimWifiIoctl: pid={} op={} type={} res={:?}",
                        process.pid, op, a_type, res
                    );
                    if let Ok(cs) = std::ffi::CString::new(line) {
                        unsafe { hm_hw_log_str(cs.as_ptr()); }
                    }
                }
            }
            match res {
                Ok(()) => Some(process.complete_bsd_ok(frame, 0)),
                Err(e) => Some(process.complete_bsd_errno(frame, e)),
            }
        }
        SIOCSIFFLAGS | SIOCAIFADDR | SIOCAIFADDR_IN6 => Some(process.complete_bsd_ok(frame, 0)),
        _ => None,
    }
}

/// FFI: update connected Wi-Fi report from native C++ / N-API.
#[no_mangle]
pub unsafe extern "C" fn hm_wifi_set_report(
    powered: bool,
    associated: bool,
    rssi: i32,
    frequency: u32,
    link_speed: u32,
    security: u8,
    ssid_ptr: *const u8,
    ssid_len: usize,
    bssid_ptr: *const u8,
) {
    let ssid = if !ssid_ptr.is_null() && ssid_len > 0 {
        std::slice::from_raw_parts(ssid_ptr, ssid_len.min(32)).to_vec()
    } else {
        Vec::new()
    };
    let mut bssid = [0u8; 6];
    if !bssid_ptr.is_null() {
        let src = std::slice::from_raw_parts(bssid_ptr, 6);
        bssid.copy_from_slice(src);
    }
    #[cfg(target_os = "linux")]
    {
        static WIFI_REP_LOG_COUNT: std::sync::atomic::AtomicU32 =
            std::sync::atomic::AtomicU32::new(0);
        if WIFI_REP_LOG_COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6 {
            extern "C" {
                fn hm_hw_log_str(msg: *const std::ffi::c_char);
            }
            let ssid_s = String::from_utf8_lossy(&ssid);
            let line = format!(
                "SimWifiReport: powered={} assoc={} rssi={} freq={} speed={} sec={} ssid={}",
                powered, associated, rssi, frequency, link_speed, security, ssid_s
            );
            if let Ok(cs) = std::ffi::CString::new(line) {
                unsafe { hm_hw_log_str(cs.as_ptr()); }
            }
        }
    }
    update_report(WifiReport {
        powered,
        associated,
        rssi,
        frequency,
        link_speed,
        ssid,
        bssid,
        security,
    });
}

/// FFI: update nearby Wi-Fi scan list from JSON array produced by ArkTS `wifiManager.getScanInfoList()`.
///
/// Format: each line is `rssi\tfrequency\tsecurity\tbssid_hex\tssid_utf8`.
/// Using a simple tab-delimited text format avoids adding JSON parsing dependencies on the hot path.
#[no_mangle]
pub unsafe extern "C" fn hm_wifi_set_scan_lines(ptr: *const u8, len: usize) {
    if ptr.is_null() || len == 0 {
        update_scan_results(Vec::new());
        return;
    }
    let bytes = std::slice::from_raw_parts(ptr, len);
    let Ok(text) = std::str::from_utf8(bytes) else {
        return;
    };
    let mut entries = Vec::new();
    for line in text.lines() {
        if entries.len() >= MAX_SCAN_RESULTS {
            break;
        }
        let mut parts = line.splitn(5, '\t');
        let (Some(rssi_s), Some(freq_s), Some(sec_s), Some(bssid_s), Some(ssid_s)) =
            (parts.next(), parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(rssi) = rssi_s.parse::<i32>() else { continue };
        let Ok(frequency) = freq_s.parse::<u32>() else { continue };
        let Ok(security) = sec_s.parse::<u8>() else { continue };
        let mut bssid = [0u8; 6];
        let mut hex_iter = bssid_s.split(':');
        for slot in &mut bssid {
            if let Some(h) = hex_iter.next() {
                if let Ok(v) = u8::from_str_radix(h, 16) {
                    *slot = v;
                }
            }
        }
        let ssid = ssid_s.as_bytes();
        if ssid.is_empty() {
            continue;
        }
        entries.push(WifiScanEntry {
            rssi,
            frequency,
            capability: 0,
            security,
            ssid: ssid[..ssid.len().min(32)].to_vec(),
            bssid,
            ies: Vec::new(),
        });
    }
    update_scan_results(entries);
}

#[no_mangle]
pub extern "C" fn hm_wifi_scan_request_seq() -> u64 {
    scan_request_seq()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_ies_includes_ssid_rates_and_rsn_for_wpa2() {
        let ies = build_ies(b"TestNet", SEC_WPA2_PSK, 256);
        assert_eq!(ies[0], 0); // SSID IE
        assert_eq!(ies[1], 7);
        assert_eq!(&ies[2..9], b"TestNet");
        // Must contain RSN IE (48)
        let mut pos = 0;
        let mut found_rsn = false;
        while pos + 2 <= ies.len() {
            let id = ies[pos];
            let elen = ies[pos + 1] as usize;
            if id == 48 {
                assert_eq!(elen, 20);
                found_rsn = true;
            }
            pos += 2 + elen;
        }
        assert!(found_rsn);
    }

    #[test]
    fn encode_scan_entry_matches_ios_2280_layout() {
        let entry = WifiScanEntry {
            rssi: -48,
            frequency: 5180,
            capability: 0,
            security: SEC_WPA2_PSK,
            ssid: b"Office5G".to_vec(),
            bssid: [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff],
            ies: Vec::new(),
        };
        let buf = encode_scan_entry(&entry, 2280, 0).expect("encode");
        assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(buf[8..12].try_into().unwrap()), 36); // 5180 MHz -> ch 36
        assert_eq!(i16::from_le_bytes(buf[0x16..0x18].try_into().unwrap()), -48);
        assert_eq!(&buf[0x1c..0x22], &[0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        assert_eq!(buf[0x60], 8);
        assert_eq!(&buf[0x61..0x69], b"Office5G");
        let ie_len = u16::from_le_bytes(buf[0x8a..0x8c].try_into().unwrap()) as usize;
        assert!(ie_len > 20);
        assert_eq!(buf[0x8c], 0); // SSID IE first
    }

    #[test]
    fn scan_lines_parser_handles_multiple_aps() {
        let sample = "-42\t5180\t3\taa:bb:cc:dd:ee:01\tHome_5G\n-67\t2437\t1\t11:22:33:44:55:66\tCafeOpen\n";
        unsafe {
            hm_wifi_set_scan_lines(sample.as_ptr(), sample.len());
        }
        let st = state().lock().unwrap();
        assert_eq!(st.latest_scans.len(), 2);
        assert_eq!(st.latest_scans[0].ssid, b"Home_5G");
        assert_eq!(st.latest_scans[0].frequency, 5180);
        assert_eq!(st.latest_scans[1].security, SEC_OPEN);
    }
}
