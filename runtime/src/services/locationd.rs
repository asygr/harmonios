//! Native Rust replacement for iOS `locationd`'s device-orientation duty.
//!
//! The real `locationd` reads the AOP orientation HID service, works out which way up the
//! phone is held and hands it to `backboardd`, which publishes it to every UIKit client as
//! Darwin notifications (`com.apple.backboardd.*Orientation`). The stock `locationd` never
//! becomes ready here (its HID client sees no services), so it is disabled and this engine
//! publishes the same notification state and posts directly to the active `notifyd`
//! (either the guest `notifyd` daemon via `com.apple.system.notification_center` or the
//! in-process `NativeNotifydEngine` when tier-1 interception is enabled).
//!
//! The orientation itself still comes from the host's accelerometer (native `libohsensor`
//! bridge in C++), and iOS decides the interface orientation from it.

use crate::mach_hub::MachHub;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

/// Notification names `backboardd` publishes the device orientation under.
const RAW_ORIENTATION: &str = "com.apple.backboardd.rawOrientation";
const UNAMBIGUOUS_ORIENTATION: &str = "com.apple.backboardd.unambiguousOrientation";
const ORIENTATION: &str = "com.apple.backboardd.orientation";

const NOTIFY_SERVICE_NAME: &str = "com.apple.system.notification_center";
const NDR: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];

/// `com.apple.system.notification_center` MIG routine IDs observed/sent by `locationd`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
#[repr(u32)]
pub enum NotifyRoutine {
    Post2 = 1008,
    Post4 = 1010,
    RegisterPlain2 = 1011,
    RegisterCheck2 = 1012,
    RegisterSignal2 = 1013,
    RegisterFd2 = 1014,
    RegisterMachPort2 = 1015,
    SetState2 = 1019,
    RegisterCommonPort = 1026,
    RegisterMachPort3 = 1027,
    FilteredPost = 1029,
    Post2Reply = 1108,
    RegisterCheck2Reply = 1112,
}

impl NotifyRoutine {
    pub const fn from_raw(raw: u32) -> Option<Self> {
        match raw {
            1008 => Some(Self::Post2),
            1010 => Some(Self::Post4),
            1011 => Some(Self::RegisterPlain2),
            1012 => Some(Self::RegisterCheck2),
            1013 => Some(Self::RegisterSignal2),
            1014 => Some(Self::RegisterFd2),
            1015 => Some(Self::RegisterMachPort2),
            1019 => Some(Self::SetState2),
            1026 => Some(Self::RegisterCommonPort),
            1027 => Some(Self::RegisterMachPort3),
            1029 => Some(Self::FilteredPost),
            1108 => Some(Self::Post2Reply),
            1112 => Some(Self::RegisterCheck2Reply),
            _ => None,
        }
    }

    pub const fn raw(self) -> u32 {
        self as u32
    }

    /// Whether `MachHub` should forward this routine to `observe_notifyd_ipc`.
    pub const fn is_observed(self) -> bool {
        !matches!(self, Self::SetState2)
    }

    /// Reply routines carry the `name_id` correlation port on the destination local port.
    pub const fn is_reply(self) -> bool {
        matches!(self, Self::Post2Reply | Self::RegisterCheck2Reply)
    }

    pub const fn is_register_with_id(self) -> bool {
        matches!(self, Self::RegisterCheck2 | Self::Post2)
    }

    pub const fn is_other_register(self) -> bool {
        matches!(
            self,
            Self::RegisterPlain2
                | Self::RegisterSignal2
                | Self::RegisterFd2
                | Self::RegisterMachPort2
                | Self::RegisterCommonPort
                | Self::RegisterMachPort3
        )
    }
}

impl TryFrom<u32> for NotifyRoutine {
    type Error = ();

    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        Self::from_raw(raw).ok_or(())
    }
}

static LAST_PUBLISHED: AtomicU32 = AtomicU32::new(0);
static LAST_SENT: AtomicU32 = AtomicU32::new(0);
static SEEN_MASK: AtomicU32 = AtomicU32::new(0);
static ID_MASK: AtomicU32 = AtomicU32::new(0);
static NOTIFYD_TARGET: AtomicU64 = AtomicU64::new(0);
static SPRINGBOARD_BOOT_FLAGS: AtomicU32 = AtomicU32::new(0);

#[derive(Default)]
struct NotifyNameTable {
    /// Pending `notify_register_check_2` reply `GlobalPortId` -> orientation name.
    pending_regs: HashMap<u64, &'static str>,
    /// Resolved guest `notifyd` `name_id` for each orientation notification.
    name_ids: HashMap<&'static str, u64>,
    /// Pending `notify_register_check_2` reply `GlobalPortId` -> boot-complete bit.
    pending_boot_regs: HashMap<u64, u32>,
    /// Resolved guest `notifyd` `name_id` -> boot-complete bit.
    boot_name_ids: HashMap<u64, u32>,
}

fn name_table() -> &'static Mutex<NotifyNameTable> {
    static TABLE: OnceLock<Mutex<NotifyNameTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(NotifyNameTable::default()))
}

#[inline]
pub(crate) fn match_springboard_boot_name(name: &str) -> Option<u32> {
    // Fast length + first-byte pre-filter so unrelated notifications bail in ~2 ns.
    let bytes = name.as_bytes();
    if bytes.len() < 28 {
        return None;
    }
    match bytes[0] {
        b'S' => (name == "SBSpringBoardDidLaunchNotification").then_some(1 << 0),
        b'c' => match name {
            "com.apple.springboard.finishedstartup" => Some(1 << 1),
            "com.apple.springboard.lockstate" => Some(1 << 2),
            "com.apple.springboard.hasBlankedScreen" => Some(1 << 3),
            "com.apple.springboard.booted" => Some(1 << 4),
            "com.apple.carousel.finishedstartup" => Some(1 << 5),
            "com.apple.carousel.lockstate" => Some(1 << 6),
            "com.apple.springboard.lockcomplete" => Some(1 << 7),
            "com.apple.springboard.screenchanged" => Some(1 << 8),
            _ => None,
        },
        _ => None,
    }
}

#[inline]
pub(crate) fn record_springboard_boot_bit(bit: u32) {
    if bit != 0 {
        // Avoid atomic RMW cache-line bouncing once the bit is already latched.
        if (SPRINGBOARD_BOOT_FLAGS.load(Ordering::Relaxed) & bit) == 0 {
            SPRINGBOARD_BOOT_FLAGS.fetch_or(bit, Ordering::Release);
        }
    }
}

pub fn springboard_boot_flags() -> u32 {
    SPRINGBOARD_BOOT_FLAGS.load(Ordering::Acquire)
}

/// Called directly by `NativeNotifydEngine` whenever a Darwin notification is
/// posted in-process so `BOOT_READY` / `springBoardReady` flags fire without
/// relying on a separate guest `notifyd` daemon process.
#[inline]
pub fn observe_native_notify_post(name: &str) {
    if let Some(bit) = match_springboard_boot_name(name) {
        record_springboard_boot_bit(bit);
    }
}

#[inline]
fn match_orientation_name(name: &str) -> Option<(&'static str, u32)> {
    if !name.starts_with("com.apple.backboardd.") {
        return None;
    }
    match name {
        RAW_ORIENTATION => Some((RAW_ORIENTATION, 1 << 0)),
        ORIENTATION => Some((ORIENTATION, 1 << 1)),
        UNAMBIGUOUS_ORIENTATION => Some((UNAMBIGUOUS_ORIENTATION, 1 << 2)),
        _ => None,
    }
}

fn read_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn read_u64(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}

fn parse_notify_name(bytes: &[u8]) -> Option<&str> {
    let bits = read_u32(bytes, 0)?;
    let ndr_off = if (bits & 0x8000_0000) != 0 {
        let desc_count = read_u32(bytes, 24)? as usize;
        28usize.checked_add(desc_count.checked_mul(12)?)?
    } else {
        24
    };
    // NDR(8) + offset(4) + count(4) + cstring
    let count = read_u32(bytes, ndr_off + 12)? as usize;
    let raw = bytes.get(ndr_off + 16..ndr_off + 16 + count)?;
    let trimmed = raw
        .iter()
        .position(|&b| b == 0)
        .map(|p| &raw[..p])
        .unwrap_or(raw);
    std::str::from_utf8(trimmed).ok()
}

/// Observe guest `notifyd` register/post requests and replies solely to learn the
/// guest `name_id` assigned to the three `com.apple.backboardd.*Orientation` names so we
/// can send `notify_set_state_2` + `notify_post_4` directly to the real `notifyd`.
pub fn observe_notifyd_ipc(
    routine: NotifyRoutine,
    reply_global_id: u64,
    dest_pid: u32,
    dest_port: u32,
    bytes: &[u8],
) {
    let is_reg_with_id = routine.is_register_with_id();
    let is_any_reg = routine.is_other_register();
    if is_reg_with_id || is_any_reg {
        let Some(name) = parse_notify_name(bytes) else {
            return;
        };
        if let Some(boot_bit) = match_springboard_boot_name(name) {
            if routine == NotifyRoutine::Post2 {
                record_springboard_boot_bit(boot_bit);
            }
            if is_reg_with_id && reply_global_id != 0 {
                if let Ok(mut tbl) = name_table().lock() {
                    tbl.pending_boot_regs.insert(reply_global_id, boot_bit);
                }
            }
        }
        if let Some((canon, bit)) = match_orientation_name(name) {
            if dest_pid != 0 && dest_port != 0 {
                NOTIFYD_TARGET.store(
                    (u64::from(dest_pid) << 32) | u64::from(dest_port),
                    Ordering::Release,
                );
            }
            SEEN_MASK.fetch_or(bit, Ordering::Release);
            if is_reg_with_id && reply_global_id != 0 {
                if let Ok(mut tbl) = name_table().lock() {
                    tbl.pending_regs.insert(reply_global_id, canon);
                }
            }
        }
    } else if matches!(routine, NotifyRoutine::Post4 | NotifyRoutine::FilteredPost) {
        if let Some(name) = parse_notify_name(bytes) {
            if let Some(boot_bit) = match_springboard_boot_name(name) {
                record_springboard_boot_bit(boot_bit);
            }
        }
    } else if routine.is_reply() && reply_global_id != 0 {
        let name_id_off = if routine == NotifyRoutine::Post2Reply {
            36
        } else {
            44
        };
        let name_id = read_u64(bytes, name_id_off).unwrap_or(0);
        let mut learned_orient_bit = 0u32;
        if let Ok(mut tbl) = name_table().lock() {
            let canon = tbl.pending_regs.remove(&reply_global_id);
            let boot_bit = tbl.pending_boot_regs.remove(&reply_global_id);
            if name_id != 0 {
                if let Some(bit) = boot_bit {
                    tbl.boot_name_ids.insert(name_id, bit);
                }
                if let Some(canon) = canon {
                    if let Some((_, bit)) = match_orientation_name(canon) {
                        learned_orient_bit = bit;
                    }
                    tbl.name_ids.insert(canon, name_id);
                }
            }
        }
        if learned_orient_bit != 0 {
            ID_MASK.fetch_or(learned_orient_bit, Ordering::Release);
        }
    }
}

/// Build a `notify_ipc` `ROUTINE_SET_STATE_2` (1019) MIG message matching Apple's 52-byte layout.
fn build_set_state_2_msg(name_id: u64, value: u64) -> Vec<u8> {
    let mut msg = vec![0u8; 52];
    msg[0..4].copy_from_slice(&0x0000_1100u32.to_le_bytes()); // post-delivery local=MOVE_SEND
    msg[4..8].copy_from_slice(&52u32.to_le_bytes());
    msg[20..24].copy_from_slice(&NotifyRoutine::SetState2.raw().to_le_bytes());
    msg[24..32].copy_from_slice(&NDR);
    msg[32..40].copy_from_slice(&name_id.to_le_bytes());
    msg[40..48].copy_from_slice(&value.to_le_bytes());
    msg
}

/// Build a `notify_ipc` `ROUTINE_POST_4` (1010) MIG message matching `backboardd`'s `0x3f2` layout.
fn build_post_4_msg(name: &str) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let count = name_bytes.len() + 1;
    let aligned_name = (count + 3) & !3;
    let total_len = 24 + 8 + 8 + aligned_name + 4;
    let mut msg = vec![0u8; total_len];
    msg[0..4].copy_from_slice(&0x0000_1100u32.to_le_bytes());
    msg[4..8].copy_from_slice(&(total_len as u32).to_le_bytes());
    msg[20..24].copy_from_slice(&NotifyRoutine::Post4.raw().to_le_bytes());
    msg[24..32].copy_from_slice(&NDR);
    msg[32..36].copy_from_slice(&0u32.to_le_bytes()); // offset
    msg[36..40].copy_from_slice(&(count as u32).to_le_bytes());
    msg[40..40 + name_bytes.len()].copy_from_slice(name_bytes);
    msg
}

/// Publish a `UIDeviceOrientation` (1 portrait, 2 upside down, 3 landscape left,
/// 4 landscape right, 5 face up, 6 face down) as `locationd` + `backboardd` would.
pub fn publish_device_orientation(orientation: u32) -> usize {
    let orient = orientation.clamp(1, 6);
    LAST_PUBLISHED.store(orient, Ordering::Release);
    let hub = MachHub::global();
    let value = u64::from(orient);

    // 1. Send to the live guest `notifyd` daemon (default when tier-1 interception is off).
    let mut sent = 0usize;
    let targets: &[&'static str] = if (1..=4).contains(&orient) {
        &[RAW_ORIENTATION, ORIENTATION, UNAMBIGUOUS_ORIENTATION]
    } else {
        &[RAW_ORIENTATION, ORIENTATION]
    };
    let ids: Vec<(&'static str, Option<u64>)> = name_table()
        .lock()
        .map(|tbl| {
            targets
                .iter()
                .map(|&name| (name, tbl.name_ids.get(name).copied()))
                .collect()
        })
        .unwrap_or_default();
    let packed = NOTIFYD_TARGET.load(Ordering::Acquire);
    let notifyd_pid = (packed >> 32) as u32;
    let notifyd_port = (packed & 0xffff_ffff) as u32;
    let send_to_notifyd = |mut msg: Vec<u8>| -> bool {
        if notifyd_pid != 0 && notifyd_port != 0 {
            if msg.len() >= 24 {
                msg[12..16].copy_from_slice(&notifyd_port.to_le_bytes());
            }
            hub.send_kernel_notification(notifyd_pid, notifyd_port, msg)
        } else {
            hub.send_to_registered_service(NOTIFY_SERVICE_NAME, msg)
        }
    };
    for (name, maybe_id) in ids {
        if let Some(name_id) = maybe_id {
            if send_to_notifyd(build_set_state_2_msg(name_id, value)) {
                sent += 1;
            }
        }
        if send_to_notifyd(build_post_4_msg(name)) {
            sent += 1;
        }
    }

    // 2. Also keep the in-process `NativeNotifydEngine` updated if tier-1 interception is enabled.
    let mut deliveries = hub.native_notifyd().host_set_state_and_post(RAW_ORIENTATION, value);
    deliveries.extend(hub.native_notifyd().host_set_state_and_post(ORIENTATION, value));
    if (1..=4).contains(&orient) {
        deliveries.extend(
            hub.native_notifyd()
                .host_set_state_and_post(UNAMBIGUOUS_ORIENTATION, value),
        );
    }
    for delivery in deliveries {
        let msg = crate::services::NativeNotifydEngine::build_delivery_message(delivery);
        if hub.send_kernel_notification(delivery.target_pid, delivery.target_port, msg) {
            sent += 1;
        }
    }
    LAST_SENT.store(sent as u32, Ordering::Release);
    sent
}

/// Compact diagnostic bitmask: bits 0..2 = learned `name_id`, bits 4..6 = seen request,
/// bits 8..15 = last `sent` count.
pub fn diag_bits() -> u32 {
    let ids = ID_MASK.load(Ordering::Acquire) & 0x7;
    let seen = (SEEN_MASK.load(Ordering::Acquire) & 0x7) << 4;
    let sent = (LAST_SENT.load(Ordering::Acquire) & 0xff) << 8;
    ids | seen | sent
}

/// Last orientation published (0 before the first sample).
pub fn last_published_orientation() -> u32 {
    LAST_PUBLISHED.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_register_check_2(name: &str, complex: bool) -> Vec<u8> {
        let name_bytes = name.as_bytes();
        let count = name_bytes.len() + 1;
        let aligned = (count + 3) & !3;
        let desc_bytes = if complex { 16 } else { 0 };
        let total = 24 + desc_bytes + 8 + 8 + aligned;
        let mut msg = vec![0u8; total];
        let bits = if complex { 0x8000_1100u32 } else { 0x0000_1100u32 };
        msg[0..4].copy_from_slice(&bits.to_le_bytes());
        msg[4..8].copy_from_slice(&(total as u32).to_le_bytes());
        msg[20..24].copy_from_slice(&NotifyRoutine::RegisterCheck2.raw().to_le_bytes());
        let ndr_off = 24 + desc_bytes;
        if complex {
            msg[24..28].copy_from_slice(&1u32.to_le_bytes());
        }
        msg[ndr_off..ndr_off + 8].copy_from_slice(&NDR);
        msg[ndr_off + 12..ndr_off + 16].copy_from_slice(&(count as u32).to_le_bytes());
        msg[ndr_off + 16..ndr_off + 16 + name_bytes.len()].copy_from_slice(name_bytes);
        msg
    }

    #[test]
    fn parses_simple_and_complex_notify_names() {
        let simple = build_register_check_2(RAW_ORIENTATION, false);
        assert_eq!(parse_notify_name(&simple), Some(RAW_ORIENTATION));
        let complex = build_register_check_2(UNAMBIGUOUS_ORIENTATION, true);
        assert_eq!(parse_notify_name(&complex), Some(UNAMBIGUOUS_ORIENTATION));
    }

    #[test]
    fn builds_expected_set_state_2_and_post_4_layouts() {
        let set_msg = build_set_state_2_msg(0x1234_5678, 3);
        assert_eq!(set_msg.len(), 52);
        assert_eq!(read_u32(&set_msg, 0), Some(0x0000_1100));
        assert_eq!(read_u32(&set_msg, 4), Some(52));
        assert_eq!(read_u32(&set_msg, 20), Some(NotifyRoutine::SetState2.raw()));
        assert_eq!(read_u64(&set_msg, 32), Some(0x1234_5678));
        assert_eq!(read_u64(&set_msg, 40), Some(3));

        let post_msg = build_post_4_msg(ORIENTATION);
        assert_eq!(read_u32(&post_msg, 0), Some(0x0000_1100));
        assert_eq!(read_u32(&post_msg, 4), Some(post_msg.len() as u32));
        assert_eq!(read_u32(&post_msg, 20), Some(NotifyRoutine::Post4.raw()));
        assert_eq!(parse_notify_name(&post_msg), Some(ORIENTATION));
    }

    #[test]
    fn observes_post_4_springboard_boot_notification() {
        let before = springboard_boot_flags();
        let launch_msg = build_post_4_msg("SBSpringBoardDidLaunchNotification");
        observe_notifyd_ipc(NotifyRoutine::Post4, 0, 54, 0x1a03, &launch_msg);
        assert_ne!(springboard_boot_flags() & (1 << 0), 0);
        SPRINGBOARD_BOOT_FLAGS.store(before, Ordering::Release);

        let post_msg = build_post_4_msg("com.apple.springboard.finishedstartup");
        observe_notifyd_ipc(NotifyRoutine::Post4, 0, 54, 0x1a03, &post_msg);
        assert_ne!(springboard_boot_flags() & (1 << 1), 0);
        SPRINGBOARD_BOOT_FLAGS.store(before, Ordering::Release);
    }

    #[test]
    fn observes_register_check_reply_and_captures_notifyd_endpoint() {
        let req = build_register_check_2(RAW_ORIENTATION, false);
        observe_notifyd_ipc(NotifyRoutine::RegisterCheck2, 999_001, 54, 0x1a03, &req);
        let mut reply = vec![0u8; 56];
        reply[20..24].copy_from_slice(&NotifyRoutine::RegisterCheck2Reply.raw().to_le_bytes());
        reply[44..52].copy_from_slice(&0x42u64.to_le_bytes());
        observe_notifyd_ipc(NotifyRoutine::RegisterCheck2Reply, 999_001, 25, 0x2b03, &reply);
        assert_eq!(NOTIFYD_TARGET.load(Ordering::Acquire), (54u64 << 32) | 0x1a03);
        let bits = diag_bits();
        assert_ne!(bits & 0x1, 0);
        assert_ne!(bits & (0x1 << 4), 0);
    }
}
