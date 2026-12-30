//! Per-installation persistent device identity stored inside the writable
//! guest Data volume so every installation exposes consistent serial, MLB,
//! platform UUID, ECID, and locally administered unicast MAC addresses across
//! updates and registry rebuilds.

use super::{dict_set, OsValue, SimRegistry};
use std::fs;
use std::io::Read;
use std::path::Path;

const IDENTITY_REL_PATH: &str = "private/var/db/harmonios/device-identity";
const SERIAL_FIRST_ALPHABET: &[u8] = b"CDFGHJKMNP";
const SERIAL_ALPHABET: &[u8] = b"0123456789ACDEFGHJKLMNPQRTUVWXYZ";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DeviceIdentity {
    pub(super) serial: String,
    pub(super) mlb: String,
    pub(super) uuid: String,
    pub(super) ecid: u64,
    pub(super) mac_wifi: [u8; 6],
    pub(super) mac_bt: [u8; 6],
    pub(super) mac_eth: [u8; 6],
}

fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    let mut f = fs::File::open("/dev/urandom").map_err(|e| format!("open /dev/urandom: {e}"))?;
    f.read_exact(buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))
}

fn random_byte(alphabet: &[u8]) -> Result<u8, String> {
    let len = alphabet.len();
    let limit = 256 - (256 % len);
    let mut b = [0u8; 1];
    loop {
        fill_random(&mut b)?;
        if usize::from(b[0]) < limit {
            return Ok(alphabet[usize::from(b[0]) % len]);
        }
    }
}

fn generate_code(length: usize) -> Result<String, String> {
    let mut out = Vec::with_capacity(length);
    out.push(random_byte(SERIAL_FIRST_ALPHABET)?);
    for _ in 1..length {
        out.push(random_byte(SERIAL_ALPHABET)?);
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn generate_uuid_v4() -> Result<String, String> {
    let mut b = [0u8; 16];
    fill_random(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    Ok(format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    ))
}

fn generate_mac() -> Result<[u8; 6], String> {
    let mut mac = [0u8; 6];
    fill_random(&mut mac)?;
    // Set locally administered + unicast bits.
    mac[0] = (mac[0] & 0xfc) | 0x02;
    Ok(mac)
}

fn format_mac(mac: &[u8; 6]) -> String {
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

fn parse_mac(s: &str) -> Option<[u8; 6]> {
    let mut out = [0u8; 6];
    let mut iter = s.split(':');
    for slot in &mut out {
        *slot = u8::from_str_radix(iter.next()?, 16).ok()?;
    }
    if iter.next().is_some() {
        return None;
    }
    Some(out)
}

impl DeviceIdentity {
    fn generate() -> Result<Self, String> {
        let mut ecid_bytes = [0u8; 8];
        fill_random(&mut ecid_bytes)?;
        let ecid = u64::from_le_bytes(ecid_bytes) | 1;
        Ok(Self {
            serial: generate_code(12)?,
            mlb: generate_code(17)?,
            uuid: generate_uuid_v4()?,
            ecid,
            mac_wifi: generate_mac()?,
            mac_bt: generate_mac()?,
            mac_eth: generate_mac()?,
        })
    }

    fn marshal(&self) -> String {
        format!(
            "serial={}\nmlb={}\nuuid={}\necid={:016x}\nmac_wifi={}\nmac_bt={}\nmac_eth={}\n",
            self.serial,
            self.mlb,
            self.uuid,
            self.ecid,
            format_mac(&self.mac_wifi),
            format_mac(&self.mac_bt),
            format_mac(&self.mac_eth),
        )
    }

    fn parse(text: &str) -> Option<Self> {
        let mut serial = None;
        let mut mlb = None;
        let mut uuid = None;
        let mut ecid = None;
        let mut mac_wifi = None;
        let mut mac_bt = None;
        let mut mac_eth = None;
        for line in text.lines() {
            let Some((k, v)) = line.trim().split_once('=') else {
                continue;
            };
            match k {
                "serial" if v.len() >= 10 => serial = Some(v.to_string()),
                "mlb" if v.len() >= 13 => mlb = Some(v.to_string()),
                "uuid" if v.len() == 36 => uuid = Some(v.to_string()),
                "ecid" => ecid = u64::from_str_radix(v, 16).ok().filter(|&x| x != 0),
                "mac_wifi" => mac_wifi = parse_mac(v),
                "mac_bt" => mac_bt = parse_mac(v),
                "mac_eth" => mac_eth = parse_mac(v),
                _ => {}
            }
        }
        Some(Self {
            serial: serial?,
            mlb: mlb?,
            uuid: uuid?,
            ecid: ecid?,
            mac_wifi: mac_wifi?,
            mac_bt: mac_bt?,
            mac_eth: mac_eth?,
        })
    }
}

pub(super) fn ensure_device_identity(ios_root: &Path) -> Option<DeviceIdentity> {
    let path = ios_root.join(IDENTITY_REL_PATH);
    if let Ok(text) = fs::read_to_string(&path) {
        if let Some(id) = DeviceIdentity::parse(&text) {
            return Some(id);
        }
    }
    let id = DeviceIdentity::generate().ok()?;
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, id.marshal()).is_ok() {
        let _ = fs::rename(&tmp, &path);
    }
    Some(id)
}

pub(super) fn apply_device_identity(reg: &mut SimRegistry) {
    let Some(root) = reg.ios_root.as_deref() else {
        return;
    };
    let Some(id) = ensure_device_identity(root) else {
        return;
    };
    let mut serial_bytes = id.serial.as_bytes().to_vec();
    serial_bytes.push(0);
    let mut mlb_bytes = id.mlb.as_bytes().to_vec();
    mlb_bytes.push(0);
    let mut uuid_bytes = id.uuid.as_bytes().to_vec();
    uuid_bytes.push(0);
    let ecid_le = id.ecid.to_le_bytes().to_vec();

    for n in &mut reg.nodes {
        let Some(d) = n.props.as_dict_mut() else {
            continue;
        };
        if n.cls == "AppleARMPE" {
            dict_set(d, "IOPlatformSerialNumber", OsValue::str(&id.serial));
            dict_set(d, "IOPlatformUUID", OsValue::str(&id.uuid));
            dict_set(d, "serial-number", OsValue::data(serial_bytes.clone()));
            dict_set(d, "mlb-serial-number", OsValue::data(mlb_bytes.clone()));
        } else if n.name == "device-tree" {
            dict_set(d, "serial-number", OsValue::data(serial_bytes.clone()));
            dict_set(d, "mlb-serial-number", OsValue::data(mlb_bytes.clone()));
            dict_set(d, "platform-uuid", OsValue::data(uuid_bytes.clone()));
        } else if n.name == "chosen" {
            dict_set(d, "unique-chip-id", OsValue::data(ecid_le.clone()));
            dict_set(d, "die-id", OsValue::data(ecid_le.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_identity_persists_and_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "hm_dev_id_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let first = ensure_device_identity(&dir).expect("generate identity");
        let second = ensure_device_identity(&dir).expect("reload identity");
        assert_eq!(first, second);
        assert_eq!(first.serial.len(), 12);
        assert_eq!(first.mlb.len(), 17);
        assert_eq!(first.uuid.len(), 36);
        assert_ne!(first.ecid, 0);
        assert_eq!(first.mac_wifi[0] & 0x03, 0x02);
        assert_eq!(first.mac_bt[0] & 0x03, 0x02);
        assert_eq!(first.mac_eth[0] & 0x03, 0x02);
        let parsed = DeviceIdentity::parse(&first.marshal()).expect("parse identity");
        assert_eq!(parsed, first);
        let _ = fs::remove_dir_all(&dir);
    }
}
