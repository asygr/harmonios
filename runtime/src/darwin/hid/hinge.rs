//! Built-in hinge sensor + Apple CLAVPMonitor (`{0xff61, 0x5b}`) hinge relay.
//!
//! Wire formats match:
//! - `IOHIDEventCreateHingeAngleEvent` (type 44, `{0x20, 0xe4}`)
//! - `IOHIDEventCreateVendorDefinedEvent` (type 1, `{0xff61, 0x5b}`) carrying
//!   `IOCFSerialize` XML plist dictionaries for `locationd`'s `CMDeviceStateRelayManager`
//!   (`source="hinge-slider-control"` / `"orientation-picker-control"`), matching `x86sim/hinge.h`.
use super::{HidEventHeader, HidUsage, HidWirePacket};

pub const USAGE: HidUsage = HidUsage::new(0x20, 0xe4);
pub const EVENT_TYPE: u32 = 44;

/// `CLAVPMonitor` virtual HID service usage (`x86sim/host/indigohid/hinge.h`).
pub const AVP_RELAY_USAGE: HidUsage = HidUsage::new(0xff61, 0x5b);
pub const VENDOR_DEFINED_EVENT_TYPE: u32 = 1;

#[repr(C, packed)]
#[derive(Clone, Copy)]
pub struct HingeEvent {
    header: HidEventHeader,
    size: u32,
    kind: u32,
    options: u32,
    depth_and_reserved: u32,
    angle: f64,
    mechanical_angle: f64,
    velocity: f64,
    state: u8,
    reserved: [u8; 7],
}

const _: [(); 76] = [(); std::mem::size_of::<HingeEvent>()];
unsafe impl HidWirePacket for HingeEvent {}

pub fn sample(timestamp: u64, sender: u64, angle: f64, velocity: f64) -> HingeEvent {
    HingeEvent {
        header: HidEventHeader::new(timestamp, sender, 1),
        size: 48,
        kind: EVENT_TYPE,
        options: 0,
        depth_and_reserved: 0,
        angle,
        mechanical_angle: angle,
        velocity,
        state: if angle <= 1.0 { 1 } else { 2 },
        reserved: [0; 7],
    }
}

/// Build an `IOHIDEventCreateVendorDefinedEvent` wire packet (`kIOHIDEventTypeVendorDefined = 1`)
/// matching `IOHIDEventData` layout:
///   header (28 bytes) + size (u32) + type=1 (u32) + options (u32) + depth (u32)
///   + usagePage (u16) + usage (u16) + version (u32) + length (u32) + data[length]
fn build_vendor_defined_packet(
    timestamp: u64,
    sender: u64,
    usage_page: u16,
    usage: u16,
    payload: &[u8],
) -> Vec<u8> {
    let header = HidEventHeader::new(timestamp, sender, 1);
    let header_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            &header as *const HidEventHeader as *const u8,
            std::mem::size_of::<HidEventHeader>(),
        )
    };
    let event_size = (28 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(header_bytes.len() + event_size as usize);
    buf.extend_from_slice(header_bytes);
    buf.extend_from_slice(&event_size.to_le_bytes());
    buf.extend_from_slice(&VENDOR_DEFINED_EVENT_TYPE.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // options
    buf.extend_from_slice(&0u32.to_le_bytes()); // depth
    buf.extend_from_slice(&usage_page.to_le_bytes());
    buf.extend_from_slice(&usage.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes()); // version
    buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    buf.extend_from_slice(payload);
    buf
}

/// `IOCFSerialize`-compatible XML dictionary for `CLAVPMonitor` hinge slider angle (degrees).
pub fn avp_hinge_sample(timestamp: u64, sender: u64, angle_deg: f64) -> Vec<u8> {
    let deg = angle_deg.clamp(0.0, 180.0).round() as i64;
    let xml = format!(
        "<dict><key>source</key><string>hinge-slider-control</string>\
         <key>type</key><string>range</string>\
         <key>value</key><integer size=\"64\">{deg}</integer></dict>\0"
    );
    build_vendor_defined_packet(
        timestamp,
        sender,
        AVP_RELAY_USAGE.page as u16,
        AVP_RELAY_USAGE.usage as u16,
        xml.as_bytes(),
    )
}

/// `IOCFSerialize`-compatible XML dictionary for `CLAVPMonitor` orientation picker enum.
pub fn avp_orientation_sample(timestamp: u64, sender: u64, orientation: u32) -> Vec<u8> {
    let name = match orientation {
        3 => "landscape-left",
        4 => "landscape-right",
        5 => "faceup",
        6 => "facedown",
        _ => "portrait",
    };
    let xml = format!(
        "<dict><key>source</key><string>orientation-picker-control</string>\
         <key>type</key><string>enum</string>\
         <key>value</key><string>{name}</string></dict>\0"
    );
    build_vendor_defined_packet(
        timestamp,
        sender,
        AVP_RELAY_USAGE.page as u16,
        AVP_RELAY_USAGE.usage as u16,
        xml.as_bytes(),
    )
}

#[test]
fn hinge_packet_matches_iokit_layout() {
    let p = sample(12345, 42, 90.0, -12.5);
    let b = p.as_wire_bytes();
    assert_eq!(&b[28..36], &[48, 0, 0, 0, 44, 0, 0, 0]);
    assert_eq!(&b[44..52], &90.0_f64.to_le_bytes());
    assert_eq!(&b[52..60], &90.0_f64.to_le_bytes());
    assert_eq!(&b[60..68], &(-12.5_f64).to_le_bytes());
    assert_eq!(b[68], 2);
    assert_eq!(sample(0, 0, 0.0, 0.0).as_wire_bytes()[68], 1);
}

#[test]
fn avp_hinge_vendor_packet_encodes_clavp_relay() {
    let pkt = avp_hinge_sample(999, 77, 138.2);
    assert_eq!(u32::from_le_bytes(pkt[32..36].try_into().unwrap()), 1);
    assert_eq!(u16::from_le_bytes(pkt[44..46].try_into().unwrap()), 0xff61);
    assert_eq!(u16::from_le_bytes(pkt[46..48].try_into().unwrap()), 0x5b);
    let payload = std::str::from_utf8(&pkt[56..]).unwrap();
    assert!(payload.contains("hinge-slider-control"));
    assert!(payload.contains(">138<"));
}
