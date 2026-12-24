//! Real host Wi-Fi / network interface probing and Darwin ARM64 `CTL_NET`
//! routing/interface MIB builders for Full iOS Simulator Mode.
//!
//! Exposes `lo0` (index 1) and `en0` (index 2, `IFRTYPE_FUNCTIONAL_WIFI_INFRA = 3`)
//! consistently across:
//! - `necp.rs` (`necp_client_action` result TLVs & `COPY_INTERFACE`)
//! - `sim_socket.rs` (`SIOCGIF*`, `SIOCGCONNINFO64`, `SO_OUTIF`)
//! - `sysctl.rs` (`CTL_NET` / `PF_ROUTE` `NET_RT_IFLIST[2]` / `NET_RT_DUMP[2]`
//!   and `PF_LINK` `IFMIB_*`)
//! - Guest `/private/etc/resolv.conf` seeding at simulator boot.

#[path = "wifi_control.rs"]
pub mod control;

use std::ffi::c_int;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Darwin interface index for loopback (`lo0`).
pub const LO0_IF_INDEX: u32 = 1;
/// Darwin interface index for primary Wi-Fi (`en0`).
pub const EN0_IF_INDEX: u32 = 2;
/// Locally administered Ethernet/Wi-Fi MAC matching `iokit_sim.rs` `IOEthernetInterface`.
pub const EN0_MAC: [u8; 6] = [0x02, 0xd2, 0x7a, 0x00, 0x00, 0x01];

/// XNU `bsd/net/if.h` `IFRTYPE_FUNCTIONAL_*` constants.
pub const IFRTYPE_FUNCTIONAL_LOOPBACK: u32 = 1;
pub const IFRTYPE_FUNCTIONAL_WIFI_INFRA: u32 = 3;

/// Cached host network probe TTL so high-frequency NECP/ioctl/sysctl queries stay O(1).
const PROBE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Snapshot of the host's active IPv4 network interface mapped to Darwin `en0`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WifiInterfaceInfo {
    /// IPv4 address in network byte order (`[a, b, c, d]`), `[0, 0, 0, 0]` if offline.
    pub ipv4_addr: [u8; 4],
    /// IPv4 netmask in network byte order, e.g. `[255, 255, 255, 0]`.
    pub ipv4_mask: [u8; 4],
    /// IPv4 broadcast address (`addr | !mask`).
    pub ipv4_broadcast: [u8; 4],
    /// Default IPv4 gateway in network byte order (`[0, 0, 0, 0]` if direct/unknown).
    pub ipv4_gateway: [u8; 4],
    /// Whether a default IPv4 route exists on the host.
    pub has_default_route: bool,
    /// Whether `en0` has an active non-zero IPv4 address.
    pub online: bool,
    /// Interface MTU (standard 1500 for Wi-Fi).
    pub mtu: u32,
    /// Host IPv4 DNS nameservers (network byte order).
    pub dns_servers: Vec<[u8; 4]>,
}

impl WifiInterfaceInfo {
    /// Construct a `WifiInterfaceInfo` from explicit IPv4 parameters (also used in tests).
    pub fn from_ipv4(
        ipv4_addr: [u8; 4],
        ipv4_mask: [u8; 4],
        ipv4_gateway: [u8; 4],
        has_default_route: bool,
        dns_servers: Vec<[u8; 4]>,
    ) -> Self {
        let online = ipv4_addr != [0, 0, 0, 0];
        let ipv4_broadcast = [
            ipv4_addr[0] | !ipv4_mask[0],
            ipv4_addr[1] | !ipv4_mask[1],
            ipv4_addr[2] | !ipv4_mask[2],
            ipv4_addr[3] | !ipv4_mask[3],
        ];
        Self {
            ipv4_addr,
            ipv4_mask,
            ipv4_broadcast,
            ipv4_gateway,
            has_default_route: online && has_default_route,
            online,
            mtu: 1500,
            dns_servers,
        }
    }

    /// Offline interface snapshot (`en0` present but down / no IPv4).
    pub fn offline() -> Self {
        Self {
            ipv4_addr: [0, 0, 0, 0],
            ipv4_mask: [0, 0, 0, 0],
            ipv4_broadcast: [0, 0, 0, 0],
            ipv4_gateway: [0, 0, 0, 0],
            has_default_route: false,
            online: false,
            mtu: 1500,
            dns_servers: default_dns_servers(),
        }
    }

    /// Darwin `IFF_*` flags for `en0`.
    /// Online: `IFF_UP | IFF_BROADCAST | IFF_RUNNING | IFF_SIMPLEX | IFF_MULTICAST` (`0x8863`).
    /// Offline: `IFF_BROADCAST | IFF_SIMPLEX | IFF_MULTICAST` (`0x8822`).
    pub fn darwin_flags(&self) -> u32 {
        if self.online {
            0x8863
        } else {
            0x8822
        }
    }

    /// IPv4 netmask as a little-endian `u32` (matching raw network-order bytes in `in_addr`).
    pub fn mask_u32_raw(&self) -> u32 {
        u32::from_ne_bytes(self.ipv4_mask)
    }

    /// IPv4 broadcast as a little-endian `u32` (matching raw network-order bytes in `in_addr`).
    pub fn broadcast_u32_raw(&self) -> u32 {
        u32::from_ne_bytes(self.ipv4_broadcast)
    }
}

fn default_dns_servers() -> Vec<[u8; 4]> {
    vec![[223, 5, 5, 5], [8, 8, 8, 8]]
}

static PROBE_CACHE: OnceLock<Mutex<Option<(Instant, WifiInterfaceInfo)>>> = OnceLock::new();

/// Return the cached host Wi-Fi interface snapshot (refreshed every 2 seconds).
pub fn current_info() -> WifiInterfaceInfo {
    let cache = PROBE_CACHE.get_or_init(|| Mutex::new(None));
    {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ts, ref info)) = *guard {
            if ts.elapsed() < PROBE_CACHE_TTL {
                return info.clone();
            }
        }
    }
    let fresh = probe_host_wifi_info();
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((Instant::now(), fresh.clone()));
    fresh
}

/// Probe the host's default IPv4 route & source address without transmitting any packets.
///
/// Uses a UDP `connect(192.0.2.1:80)` + `getsockname()`,
/// then queries netmask/gateway/DNS from the host OS.
pub fn probe_host_wifi_info() -> WifiInterfaceInfo {
    let Some(ipv4_addr) = probe_default_ipv4_source() else {
        return WifiInterfaceInfo::offline();
    };
    let ipv4_mask = probe_netmask_for_ipv4(ipv4_addr).unwrap_or([255, 255, 255, 0]);
    let ipv4_gateway = probe_default_gateway().unwrap_or_else(|| {
        // Synthesize standard `.1` gateway in the same subnet if `/proc/net/route` is restricted.
        [
            ipv4_addr[0] & ipv4_mask[0],
            ipv4_addr[1] & ipv4_mask[1],
            ipv4_addr[2] & ipv4_mask[2],
            (ipv4_addr[3] & ipv4_mask[3]) | 1,
        ]
    });
    let dns_servers = probe_host_dns_servers();
    WifiInterfaceInfo::from_ipv4(ipv4_addr, ipv4_mask, ipv4_gateway, true, dns_servers)
}

#[cfg(unix)]
fn probe_default_ipv4_source() -> Option<[u8; 4]> {
    extern "C" {
        fn socket(domain: c_int, ty: c_int, protocol: c_int) -> c_int;
        fn connect(fd: c_int, addr: *const u8, len: u32) -> c_int;
        fn getsockname(fd: c_int, addr: *mut u8, len: *mut u32) -> c_int;
        fn close(fd: c_int) -> c_int;
    }
    #[cfg(target_os = "macos")]
    const SOCK_DGRAM_FLAGS: c_int = 2;
    #[cfg(not(target_os = "macos"))]
    const SOCK_DGRAM_FLAGS: c_int = 2 | 0o2000000; // SOCK_DGRAM | SOCK_CLOEXEC

    let fd = unsafe { socket(2 /* AF_INET */, SOCK_DGRAM_FLAGS, 0) };
    if fd < 0 {
        return None;
    }
    // 192.0.2.1:80 (TEST-NET-1) — UDP connect only performs a kernel route lookup, zero packets sent.
    let mut dst = [0u8; 16];
    if cfg!(target_os = "macos") {
        dst[0] = 16;
        dst[1] = 2;
    } else {
        dst[0] = 2;
        dst[1] = 0;
    }
    dst[2..4].copy_from_slice(&80u16.to_be_bytes());
    dst[4..8].copy_from_slice(&[192, 0, 2, 1]);

    let mut src = [0u8; 16];
    let mut src_len: u32 = src.len() as u32;
    let ok = unsafe {
        connect(fd, dst.as_ptr(), dst.len() as u32) == 0
            && getsockname(fd, src.as_mut_ptr(), &mut src_len) == 0
    };
    unsafe {
        let _ = close(fd);
    }
    if !ok || src_len < 8 {
        return None;
    }
    let ip = [src[4], src[5], src[6], src[7]];
    if ip == [0, 0, 0, 0] || ip[0] == 127 {
        return None;
    }
    Some(ip)
}

#[cfg(not(unix))]
fn probe_default_ipv4_source() -> Option<[u8; 4]> {
    None
}

#[cfg(unix)]
fn probe_netmask_for_ipv4(target_ip: [u8; 4]) -> Option<[u8; 4]> {
    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *const u8,
        ifa_flags: u32,
        ifa_addr: *const u8,
        ifa_netmask: *const u8,
    }
    extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }
    let mut list: *mut IfAddrs = std::ptr::null_mut();
    if unsafe { getifaddrs(&mut list) } != 0 || list.is_null() {
        return None;
    }
    let mut found = None;
    let mut cur = list;
    while !cur.is_null() {
        let entry = unsafe { &*cur };
        if !entry.ifa_addr.is_null() && !entry.ifa_netmask.is_null() {
            #[cfg(target_os = "macos")]
            {
                // BSD `sockaddr` begins with `[sa_len: u8, sa_family: u8]`.
                // Check `sa_len` before reading past the header; BSD compressed
                // `ifa_netmask` structs are often shorter than 8 bytes with
                // implicit trailing zero octets.
                let sa_len = unsafe { *entry.ifa_addr } as usize;
                let sa_family = if sa_len >= 2 {
                    unsafe { *entry.ifa_addr.add(1) }
                } else {
                    0
                };
                if sa_family == 2 && sa_len >= 8 {
                    let sa = unsafe { std::slice::from_raw_parts(entry.ifa_addr, 8) };
                    if sa[4..8] == target_ip {
                        let mask_len = unsafe { *entry.ifa_netmask } as usize;
                        let mask_family = if mask_len >= 2 {
                            unsafe { *entry.ifa_netmask.add(1) }
                        } else {
                            0
                        };
                        if mask_len == 0 || mask_family == 0 || mask_family == 2 {
                            let avail = mask_len.min(8);
                            let mut mask = [0u8; 4];
                            if avail > 4 {
                                let mask_sa =
                                    unsafe { std::slice::from_raw_parts(entry.ifa_netmask, avail) };
                                let n = avail - 4;
                                mask[..n].copy_from_slice(&mask_sa[4..avail]);
                            }
                            found = Some(mask);
                            break;
                        }
                    }
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let fam_bytes = unsafe { std::slice::from_raw_parts(entry.ifa_addr, 2) };
                let is_v4 = u16::from_ne_bytes([fam_bytes[0], fam_bytes[1]]) == 2;
                if is_v4 {
                    let sa = unsafe { std::slice::from_raw_parts(entry.ifa_addr, 8) };
                    if sa[4..8] == target_ip {
                        let mask_fam_bytes =
                            unsafe { std::slice::from_raw_parts(entry.ifa_netmask, 2) };
                        let mask_fam = u16::from_ne_bytes([mask_fam_bytes[0], mask_fam_bytes[1]]);
                        if mask_fam == 2 || mask_fam == 0 {
                            let mask_sa =
                                unsafe { std::slice::from_raw_parts(entry.ifa_netmask, 8) };
                            found = Some([mask_sa[4], mask_sa[5], mask_sa[6], mask_sa[7]]);
                            break;
                        }
                    }
                }
            }
        }
        cur = entry.ifa_next;
    }
    unsafe {
        freeifaddrs(list);
    }
    found
}

#[cfg(not(unix))]
fn probe_netmask_for_ipv4(_target_ip: [u8; 4]) -> Option<[u8; 4]> {
    None
}

/// Parse default IPv4 gateway from Linux/OpenHarmony `/proc/net/route`.
fn probe_default_gateway() -> Option<[u8; 4]> {
    let text = std::fs::read_to_string("/proc/net/route").ok()?;
    parse_proc_net_route_gateway(&text)
}

fn parse_proc_net_route_gateway(text: &str) -> Option<[u8; 4]> {
    for line in text.lines().skip(1) {
        let mut cols = line.split_whitespace();
        let _iface = cols.next()?;
        let dest = cols.next()?;
        let gw_hex = cols.next()?;
        let flags_hex = cols.next()?;
        if dest != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(flags_hex, 16).unwrap_or(0);
        // RTF_UP (0x1) | RTF_GATEWAY (0x2)
        if (flags & 0x3) != 0x3 {
            continue;
        }
        if let Ok(raw) = u32::from_str_radix(gw_hex, 16) {
            let bytes = raw.to_ne_bytes();
            if bytes != [0, 0, 0, 0] {
                return Some(bytes);
            }
        }
    }
    None
}

/// Parse IPv4 nameservers from host `/etc/resolv.conf` (falling back to public DNS).
fn probe_host_dns_servers() -> Vec<[u8; 4]> {
    if let Ok(text) = std::fs::read_to_string("/etc/resolv.conf") {
        let parsed = parse_resolv_conf_v4(&text);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    default_dns_servers()
}

fn parse_resolv_conf_v4(text: &str) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        if parts.next() != Some("nameserver") {
            continue;
        }
        if let Some(ip_str) = parts.next() {
            if let Ok(v4) = ip_str.parse::<std::net::Ipv4Addr>() {
                let octets = v4.octets();
                if octets != [0, 0, 0, 0] && !out.contains(&octets) {
                    out.push(octets);
                    if out.len() >= 4 {
                        break;
                    }
                }
            }
        }
    }
    out
}

/// Seed `${ios_root}/private/etc/resolv.conf` and `${ios_root}/private/var/run/resolv.conf`
/// at simulator boot so iOS `libresolv`, `mDNSResponder`, and `configd` have valid IPv4 DNS servers.
pub fn ensure_guest_resolv_conf(ios_root: &str) {
    if ios_root.is_empty() {
        return;
    }
    let info = current_info();
    let servers = if info.dns_servers.is_empty() {
        default_dns_servers()
    } else {
        info.dns_servers
    };
    let mut content = String::from("# Generated by Harmonios Wi-Fi bringup\n");
    for s in &servers {
        content.push_str(&format!("nameserver {}.{}.{}.{}\n", s[0], s[1], s[2], s[3]));
    }
    for rel in ["private/etc/resolv.conf", "private/var/run/resolv.conf"] {
        let path = Path::new(ios_root).join(rel);
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&path, content.as_bytes());
    }
}

fn put_darwin_sockaddr_in(dst: &mut [u8], ip: [u8; 4]) {
    dst[..16].fill(0);
    dst[0] = 16;
    dst[1] = 2; // Darwin AF_INET
    dst[4..8].copy_from_slice(&ip);
}

/// Build Darwin ARM64 `NET_RT_IFLIST` (`op == 3`) or `NET_RT_IFLIST2` (`op == 6`)
/// for `getifaddrs()`, `if_nameindex()`, `configd`, and `mDNSResponder`.
pub(crate) fn build_net_rt_iflist(
    info: &WifiInterfaceInfo,
    af: u32,
    op: u32,
    idx_filter: u32,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    let v2 = op == 6;

    let mut append_if = |index: u16,
                         ifname: &[u8],
                         iftype: u8,
                         flags: i32,
                         mtu: u32,
                         mac: Option<&[u8]>,
                         has_ipv4: bool,
                         ip: [u8; 4],
                         mask: [u8; 4],
                         brd: [u8; 4]| {
        if idx_filter != 0 && idx_filter != u32::from(index) {
            return;
        }
        // Darwin ARM64 ABI: `if_msghdr` (112B) or `if_msghdr2` (160B) + 24B `sockaddr_dl`.
        let hdr_len = if v2 { 160usize } else { 112usize };
        let sdl_len = 24usize;
        let msg_len = hdr_len + sdl_len;
        let base = out.len();
        out.resize(base + msg_len, 0);
        let m = &mut out[base..base + msg_len];
        m[0..2].copy_from_slice(&(msg_len as u16).to_le_bytes());
        m[2] = 5; // RTM_VERSION
        m[3] = if v2 { 0x12 } else { 0x0e }; // RTM_IFINFO2 / RTM_IFINFO
        m[4..8].copy_from_slice(&0x10i32.to_le_bytes()); // RTA_IFP
        m[8..12].copy_from_slice(&flags.to_le_bytes());
        m[12..14].copy_from_slice(&index.to_le_bytes());

        let mac_len = mac.map_or(0u8, |b| b.len() as u8);
        let id_off = if v2 { 32 } else { 16 };
        m[id_off] = iftype; // ifi_type
        m[id_off + 3] = mac_len; // ifi_addrlen
        m[id_off + 4] = if mac_len != 0 { 14 } else { 0 }; // ifi_hdrlen
        m[id_off + 8..id_off + 12].copy_from_slice(&mtu.to_le_bytes()); // ifi_mtu

        // sockaddr_dl (AF_LINK = 18), 24 bytes
        let sdl = &mut m[hdr_len..hdr_len + sdl_len];
        sdl[0] = sdl_len as u8;
        sdl[1] = 18; // AF_LINK
        sdl[2..4].copy_from_slice(&index.to_le_bytes());
        sdl[4] = iftype;
        sdl[5] = ifname.len() as u8;
        sdl[6] = mac_len;
        sdl[7] = 0;
        sdl[8..8 + ifname.len()].copy_from_slice(ifname);
        if let Some(mac_bytes) = mac {
            sdl[8 + ifname.len()..8 + ifname.len() + mac_bytes.len()].copy_from_slice(mac_bytes);
        }

        if has_ipv4 && (af == 0 || af == 2) {
            // RTM_NEWADDR: 20B `ifa_msghdr` + 3 * 16B `sockaddr_in` (NETMASK, IFA, BRD)
            const AMSG_LEN: usize = 20 + 3 * 16;
            let abase = out.len();
            out.resize(abase + AMSG_LEN, 0);
            let a = &mut out[abase..abase + AMSG_LEN];
            a[0..2].copy_from_slice(&(AMSG_LEN as u16).to_le_bytes());
            a[2] = 5; // RTM_VERSION
            a[3] = 0x0c; // RTM_NEWADDR
            let aaddrs: i32 = 0x04 | 0x20 | 0x80; // RTA_NETMASK | RTA_IFA | RTA_BRD
            a[4..8].copy_from_slice(&aaddrs.to_le_bytes());
            a[12..14].copy_from_slice(&index.to_le_bytes());
            put_darwin_sockaddr_in(&mut a[20..36], mask);
            put_darwin_sockaddr_in(&mut a[36..52], ip);
            put_darwin_sockaddr_in(&mut a[52..68], brd);
        }
    };

    append_if(
        LO0_IF_INDEX as u16,
        b"lo0",
        0x18, // IFT_LOOP
        0x8049,
        16384,
        None,
        true,
        [127, 0, 0, 1],
        [255, 0, 0, 0],
        [127, 0, 0, 1],
    );
    append_if(
        EN0_IF_INDEX as u16,
        b"en0",
        0x06, // IFT_ETHER
        info.darwin_flags() as i32,
        info.mtu,
        Some(&EN0_MAC),
        info.online,
        info.ipv4_addr,
        info.ipv4_mask,
        info.ipv4_broadcast,
    );
    out
}

/// Build Darwin ARM64 `NET_RT_DUMP` (`1`), `NET_RT_FLAGS` (`2`), `NET_RT_DUMP2` (`7`),
/// and `NET_RT_FLAGS_PRIV` (`10`) routing table dump so `SCNetworkReachability` and
/// `configd` observe a default IPv4 route via `en0`.
pub(crate) fn build_net_rt_dump(
    info: &WifiInterfaceInfo,
    af: u32,
    op: u32,
    flags_arg: u32,
) -> Vec<u8> {
    let mut out = Vec::new();
    let has_gw = info.ipv4_gateway != [0, 0, 0, 0];
    // RTF_UP (0x1) | RTF_DONE (0x40) | RTF_STATIC (0x800) | [RTF_GATEWAY (0x2)]
    let flags: u32 = 0x1 | 0x40 | 0x800 | if has_gw { 0x2 } else { 0 };
    let want_flags = (op != 2 && op != 10) || (flags & flags_arg) != 0;
    if want_flags && info.online && info.has_default_route && (af == 0 || af == 2) {
        let v2 = op == 7;
        const HDR_LEN: usize = 92;
        let gw_len = if has_gw { 16usize } else { 20usize };
        let msg_len = HDR_LEN + 16 + gw_len + 16;
        out.resize(msg_len, 0);
        out[0..2].copy_from_slice(&(msg_len as u16).to_le_bytes());
        out[2] = 5; // RTM_VERSION
        out[3] = if v2 { 0x14 } else { 0x04 }; // RTM_GET2 / RTM_GET
        out[4..6].copy_from_slice(&(EN0_IF_INDEX as u16).to_le_bytes());
        out[8..12].copy_from_slice(&(flags as i32).to_le_bytes());
        let addrs: i32 = 0x1 | 0x2 | 0x4; // RTA_DST | RTA_GATEWAY | RTA_NETMASK
        out[12..16].copy_from_slice(&addrs.to_le_bytes());
        if v2 {
            out[16..20].copy_from_slice(&1i32.to_le_bytes()); // refcnt
        }
        put_darwin_sockaddr_in(&mut out[HDR_LEN..HDR_LEN + 16], [0, 0, 0, 0]);
        let gw_off = HDR_LEN + 16;
        if has_gw {
            put_darwin_sockaddr_in(&mut out[gw_off..gw_off + 16], info.ipv4_gateway);
        } else {
            out[gw_off] = gw_len as u8;
            out[gw_off + 1] = 18; // AF_LINK
            out[gw_off + 2..gw_off + 4].copy_from_slice(&(EN0_IF_INDEX as u16).to_le_bytes());
            out[gw_off + 4] = 6; // IFT_ETHER
        }
        put_darwin_sockaddr_in(
            &mut out[gw_off + gw_len..gw_off + gw_len + 16],
            [0, 0, 0, 0],
        );
    }
    out
}

/// Build Darwin ARM64 `CTL_NET (4) / PF_LINK (18) / NETLINK_GENERIC (0)` IFMIB response.
/// Returns `Err(2)` (`ENOENT`) for unsupported OIDs or unknown interface indices.
pub(crate) fn build_net_if_mib(info: &WifiInterfaceInfo, oids: &[u32]) -> Result<Vec<u8>, u32> {
    if oids.len() < 5 || oids[2] != 0 {
        return Err(2); // ENOENT
    }
    // net.link.generic.system.ifcount (IFMIB_SYSTEM=1, IFMIB_IFCOUNT=1)
    if oids.len() == 5 && oids[3] == 1 && oids[4] == 1 {
        return Ok((EN0_IF_INDEX as i32).to_le_bytes().to_vec());
    }
    let append_mib = |dst: &mut Vec<u8>, idx: u32| {
        // Darwin arm64 `struct ifmibdata`: 52B header + 128B pack(4) `if_data64` = 180B.
        const SIZE: usize = 180;
        let base = dst.len();
        dst.resize(base + SIZE, 0);
        let p = &mut dst[base..base + SIZE];
        let is_lo = idx == LO0_IF_INDEX;
        let ifn: &[u8] = if is_lo { b"lo0" } else { b"en0" };
        p[..ifn.len()].copy_from_slice(ifn);
        let flags: u32 = if is_lo { 0x8049 } else { info.darwin_flags() };
        p[20..24].copy_from_slice(&flags.to_le_bytes());
        let d = &mut p[52..];
        d[0] = if is_lo { 0x18 } else { 0x06 }; // ifi_type
        d[3] = if is_lo { 0 } else { 6 }; // ifi_addrlen
        d[4] = if is_lo { 0 } else { 14 }; // ifi_hdrlen
        let mtu: u32 = if is_lo { 16384 } else { info.mtu };
        d[8..12].copy_from_slice(&mtu.to_le_bytes());
    };
    // IFMIB_IFDATA (2), idx, IFDATA_GENERAL (1)
    if oids.len() == 6 && oids[3] == 2 && oids[5] == 1 {
        if oids[4] != LO0_IF_INDEX && oids[4] != EN0_IF_INDEX {
            return Err(2);
        }
        let mut out = Vec::with_capacity(180);
        append_mib(&mut out, oids[4]);
        return Ok(out);
    }
    // IFMIB_IFALLDATA (3), 0, IFDATA_GENERAL (1)
    if oids.len() == 6 && oids[3] == 3 && oids[4] == 0 && oids[5] == 1 {
        let mut out = Vec::with_capacity(360);
        append_mib(&mut out, LO0_IF_INDEX);
        append_mib(&mut out, EN0_IF_INDEX);
        return Ok(out);
    }
    Err(2)
}

/// XNU `bsd/sys/socket.h` `NET_RT_*` routing table MIB operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
enum NetRtOp {
    Dump = 1,
    Flags = 2,
    IfList = 3,
    IfList2 = 6,
    Dump2 = 7,
    Trashed = 10,
}

impl NetRtOp {
    const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1 => Some(Self::Dump),
            2 => Some(Self::Flags),
            3 => Some(Self::IfList),
            6 => Some(Self::IfList2),
            7 => Some(Self::Dump2),
            10 => Some(Self::Trashed),
            _ => None,
        }
    }
}

/// Top-level `CTL_NET (4)` MIB dispatcher for `sysctl.rs`.
/// Returns `Ok(bytes)` for handled `PF_ROUTE (17)` / `PF_LINK (18)` queries, or `Err(errno)`.
pub(crate) fn query_ctl_net_mib(oids: &[u32]) -> Result<Vec<u8>, u32> {
    const CTL_NET: u32 = 4;
    const PF_ROUTE: u32 = 17;
    const PF_LINK: u32 = 18;
    if oids.len() < 2 || oids[0] != CTL_NET {
        return Err(2);
    }
    let info = current_info();
    if oids.len() == 6 && oids[1] == PF_ROUTE && oids[2] == 0 {
        let (af, op, arg) = (oids[3], oids[4], oids[5]);
        if let Some(rt_op) = NetRtOp::from_raw(op) {
            return Ok(match rt_op {
                NetRtOp::IfList | NetRtOp::IfList2 => build_net_rt_iflist(&info, af, op, arg),
                NetRtOp::Dump | NetRtOp::Flags | NetRtOp::Dump2 | NetRtOp::Trashed => {
                    build_net_rt_dump(&info, af, op, arg)
                }
            });
        }
    }
    if oids.len() >= 5 && oids[1] == PF_LINK {
        return build_net_if_mib(&info, oids);
    }
    Err(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_online_wifi() -> WifiInterfaceInfo {
        WifiInterfaceInfo::from_ipv4(
            [192, 168, 1, 42],
            [255, 255, 255, 0],
            [192, 168, 1, 1],
            true,
            vec![[223, 5, 5, 5], [8, 8, 8, 8]],
        )
    }

    #[test]
    fn parses_proc_net_route_and_resolv_conf() {
        let route_table = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\tMTU\tWindow\tIRTT
wlan0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0
wlan0\t0001A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\t0\t0\t0
";
        let gw = parse_proc_net_route_gateway(route_table).expect("parse default gw");
        if cfg!(target_endian = "little") {
            assert_eq!(gw, [192, 168, 1, 1]);
        }

        let resolv = "\
# comment
nameserver 223.5.5.5
nameserver 2001:4860:4860::8888
nameserver 8.8.8.8
nameserver 223.5.5.5
";
        assert_eq!(
            parse_resolv_conf_v4(resolv),
            vec![[223, 5, 5, 5], [8, 8, 8, 8]]
        );
    }

    #[test]
    fn net_rt_iflist_and_dump_encode_lo0_and_en0_wifi() {
        let info = sample_online_wifi();
        assert_eq!(info.ipv4_broadcast, [192, 168, 1, 255]);
        assert_eq!(info.darwin_flags(), 0x8863);

        // NET_RT_IFLIST (op=3): lo0 (136+68=204B) + en0 (136+68=204B) = 408B
        let iflist = build_net_rt_iflist(&info, 0, 3, 0);
        assert_eq!(iflist.len(), 408);
        // First message: lo0 RTM_IFINFO (0x0e), index 1
        assert_eq!(u16::from_le_bytes([iflist[0], iflist[1]]), 136);
        assert_eq!(iflist[3], 0x0e);
        assert_eq!(u16::from_le_bytes([iflist[12], iflist[13]]), 1);
        assert_eq!(&iflist[112 + 8..112 + 11], b"lo0");
        // Second interface starts at offset 204: en0 RTM_IFINFO, index 2
        assert_eq!(u16::from_le_bytes([iflist[204], iflist[205]]), 136);
        assert_eq!(iflist[204 + 3], 0x0e);
        assert_eq!(
            u16::from_le_bytes([iflist[204 + 12], iflist[204 + 13]]),
            EN0_IF_INDEX as u16
        );
        assert_eq!(&iflist[204 + 112 + 8..204 + 112 + 11], b"en0");
        // en0 RTM_NEWADDR IPv4 address at 204 + 136 + 36 + 4
        assert_eq!(&iflist[204 + 136 + 40..204 + 136 + 44], &[192, 168, 1, 42]);

        // NET_RT_DUMP (op=1): 92B hdr + 16B dst + 16B gw + 16B mask = 140B
        let dump = build_net_rt_dump(&info, 2, 1, 0);
        assert_eq!(dump.len(), 140);
        assert_eq!(u16::from_le_bytes([dump[4], dump[5]]), EN0_IF_INDEX as u16);
        assert_eq!(&dump[92 + 16 + 4..92 + 16 + 8], &[192, 168, 1, 1]);
    }

    #[test]
    fn net_if_mib_reports_ifcount_and_en0_details() {
        let info = sample_online_wifi();
        let count = build_net_if_mib(&info, &[4, 18, 0, 1, 1]).expect("ifcount");
        assert_eq!(i32::from_le_bytes(count.try_into().unwrap()), 2);

        let en0_mib = build_net_if_mib(&info, &[4, 18, 0, 2, EN0_IF_INDEX, 1]).expect("en0 mib");
        assert_eq!(en0_mib.len(), 180);
        assert_eq!(&en0_mib[..4], b"en0\0");
        assert_eq!(
            u32::from_le_bytes(en0_mib[20..24].try_into().unwrap()),
            0x8863
        );

        let all = build_net_if_mib(&info, &[4, 18, 0, 3, 0, 1]).expect("all mib");
        assert_eq!(all.len(), 360);
        assert_eq!(&all[..4], b"lo0\0");
        assert_eq!(&all[180..184], b"en0\0");

        // Unknown interface index -> ENOENT (2)
        assert_eq!(build_net_if_mib(&info, &[4, 18, 0, 2, 99, 1]), Err(2));
    }

    #[test]
    fn ensure_guest_resolv_conf_writes_nameservers() {
        let tmp = std::env::temp_dir().join(format!("hm_wifi_resolv_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        ensure_guest_resolv_conf(tmp.to_str().unwrap());
        let text = std::fs::read_to_string(tmp.join("private/etc/resolv.conf")).unwrap();
        assert!(text.contains("nameserver "));
        let run_text = std::fs::read_to_string(tmp.join("private/var/run/resolv.conf")).unwrap();
        assert_eq!(text, run_text);
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
