//! AppleKeyStore (AKS) stand-in for a device with no passcode set.
//!
//! - Persistent per-installation 32-byte master key (`<root_parent>/aks.key`, mode 0600,
//!   stored outside the guest rootfs).
//! - Selectors 10 & 11 (`aks_wrap_key` / `aks_unwrap_key`): RFC 3394 AES-256 Key Wrap
//!   (exact +8 bytes for 8-byte-aligned keys >= 16 bytes) and RFC 5649 AES-256 KWP,
//!   binding `(keybag_handle, key_class)` via HMAC-SHA256 KEK derivation, with backward
//!   compatibility for legacy plaintext `'IDKW'` / `WRAPPED_KEY_MAGIC` envelopes.
//! - Selector 43 (`0x2b`, `aks_ref_key_*` multiplexer): canonical ASN.1 DER codec,
//!   ACL policy enforcement (refusing `key_class_akpu = 12` and passcode/biometry/
//!   user-presence constraints), and ChaCha20-Poly1305 AEAD payload sealing binding
//!   `(keybag_handle, key_class, key_id, external_data/ACL)` as AAD.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;

// AppleKeyStore / IOKit return codes (matching securityd's error mapping).
pub const K_RETURN_SUCCESS: i32 = 0;
pub const K_RETURN_ERROR: i32 = 0xe000_02bcu32 as i32;
pub const K_RETURN_BAD_ARGUMENT: i32 = 0xe000_02c2u32 as i32;
pub const K_RETURN_UNSUPPORTED: i32 = 0xe000_02c7u32 as i32;
pub const K_RETURN_NOT_FOUND: i32 = 0xe000_02f0u32 as i32;
pub const K_RETURN_POLICY_ERROR: i32 = 0xe007_c008u32 as i32;
pub const K_RETURN_POLICY_INVALID: i32 = 0xe007_c009u32 as i32;
pub const K_RETURN_DECODE_ERROR: i32 = 0xe007_c013u32 as i32;

// Protection class WhenPasscodeSetThisDeviceOnly (key_class_akpu): unavailable without a passcode.
const K_KEY_CLASS_AKPU: u32 = 12;
// Only symmetric ref-keys (key_type_sym = 0) are modeled without SEP hardware.
const K_KEY_TYPE_SYM: i64 = 0;

// Envelope markers
const K_WRAPPED_KEY_MAGIC_LEGACY: u32 = 0x574b_4449; // 'IDKW'
const K_WRAPPED_KEY_MAGIC_HM: u32 = 0x484d_4b57; // 'HMKW' (Harmonios legacy plaintext wrap)
const K_REF_KEY_MAGIC: u32 = 0x4b52_4449; // 'IDRK'
const K_REF_CIPHER_MAGIC_LEGACY: u32 = 0x4352_4449; // 'IDRC'
const K_REF_CIPHER_MAGIC: u32 = 0x3252_4449; // 'IDR2' (ChaCha20-Poly1305 AEAD)

pub const K_MASTER_KEY_SIZE: usize = 32;
const K_REF_KEY_ID_SIZE: usize = 16;
const K_REF_KEY_ID_FIELD_SIZE: usize = 4 + K_REF_KEY_ID_SIZE;
const K_LEGACY_CIPHER_HEADER_SIZE: usize = 4 + 4 + K_REF_KEY_ID_SIZE;
const K_REF_NONCE_SIZE: usize = 12;
const K_REF_TAG_SIZE: usize = 16;
const K_CIPHER_HEADER_SIZE: usize = 4 + 4 + K_REF_KEY_ID_SIZE + K_REF_NONCE_SIZE;
const K_CIPHER_OVERHEAD: usize = K_CIPHER_HEADER_SIZE + K_REF_TAG_SIZE;

static MASTER_KEY: Mutex<Option<[u8; K_MASTER_KEY_SIZE]>> = Mutex::new(None);

fn is_nonzero_key(key: &[u8; K_MASTER_KEY_SIZE]) -> bool {
    key.iter().fold(0u8, |acc, &b| acc | b) != 0
}

fn fill_random(dst: &mut [u8]) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let mut done = 0usize;
        while done < dst.len() {
            let n = unsafe {
                libc::syscall(
                    libc::SYS_getrandom,
                    dst.as_mut_ptr().add(done),
                    dst.len() - done,
                    0usize,
                )
            };
            if n < 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EINTR) {
                    continue;
                }
                break;
            }
            if n == 0 {
                break;
            }
            done += n as usize;
        }
        if done == dst.len() {
            return true;
        }
    }
    if let Ok(mut f) = OpenOptions::new().read(true).open("/dev/urandom") {
        if f.read_exact(dst).is_ok() {
            return true;
        }
    }
    false
}

/// Initialize (load or create) the per-installation 32-byte AKS master key at
/// `<ios_root>/../aks.key` (mode 0600, outside the guest rootfs).
pub fn init_master_key(ios_root: &Path) -> bool {
    let mut guard = MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return true;
    }
    let home = ios_root.parent().unwrap_or(ios_root);
    let key_path = home.join("aks.key");

    // 1. Try reading existing key.
    if let Ok(bytes) = fs::read(&key_path) {
        if bytes.len() == K_MASTER_KEY_SIZE {
            let mut k = [0u8; K_MASTER_KEY_SIZE];
            k.copy_from_slice(&bytes);
            if is_nonzero_key(&k) {
                *guard = Some(k);
                return true;
            }
        }
    }

    // 2. Generate a new key and persist atomically with mode 0600.
    let mut k = [0u8; K_MASTER_KEY_SIZE];
    if !fill_random(&mut k) || !is_nonzero_key(&k) {
        return false;
    }
    let tmp_path = home.join(format!(".aks.key.tmp.{}", std::process::id()));
    let persisted = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(&k)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp_path, &key_path)?;
        Ok(())
    })();
    if persisted.is_err() {
        let _ = fs::remove_file(&tmp_path);
        // Fall back to in-memory ephemeral key if parent directory is read-only.
    }
    *guard = Some(k);
    true
}

fn active_master_key(explicit: Option<&[u8; K_MASTER_KEY_SIZE]>) -> Option<[u8; K_MASTER_KEY_SIZE]> {
    if let Some(k) = explicit {
        return is_nonzero_key(k).then_some(*k);
    }
    let mut guard = MASTER_KEY.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(k) = *guard {
        return Some(k);
    }
    // Lazy fallback if init_master_key was not called yet.
    let mut k = [0u8; K_MASTER_KEY_SIZE];
    if fill_random(&mut k) && is_nonzero_key(&k) {
        *guard = Some(k);
        return Some(k);
    }
    None
}

// ============================================================================
// Pure-Rust Crypto Primitives (SHA-256, HMAC-SHA256, AES-256-KW/KWP, ChaCha20-Poly1305)
// ============================================================================

mod crypto {
    const SHA256_K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];

    pub fn sha256(data: &[u8]) -> [u8; 32] {
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
            0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
        ];
        let bit_len = (data.len() as u64) * 8;
        let mut padded = Vec::with_capacity(((data.len() + 9 + 63) / 64) * 64);
        padded.extend_from_slice(data);
        padded.push(0x80);
        while (padded.len() % 64) != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in padded.chunks_exact(64) {
            let mut w = [0u32; 64];
            for i in 0..16 {
                w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA256_K[i]).wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(t1);
                d = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
            h[5] = h[5].wrapping_add(f);
            h[6] = h[6].wrapping_add(g);
            h[7] = h[7].wrapping_add(hh);
        }
        let mut out = [0u8; 32];
        for i in 0..8 {
            out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
        }
        out
    }

    pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
        let mut k = [0u8; 64];
        if key.len() > 64 {
            k[..32].copy_from_slice(&sha256(key));
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        let mut inner = Vec::with_capacity(64 + msg.len());
        for &b in &k {
            inner.push(b ^ 0x36);
        }
        inner.extend_from_slice(msg);
        let ih = sha256(&inner);
        let mut outer = [0u8; 96];
        for i in 0..64 {
            outer[i] = k[i] ^ 0x5c;
        }
        outer[64..96].copy_from_slice(&ih);
        sha256(&outer)
    }

    pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (&x, &y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
    }

    // ---- AES-256 (FIPS 197) + RFC 3394 KW + RFC 5649 KWP ----

    const SBOX: [u8; 256] = [
        0x63,0x7c,0x77,0x7b,0xf2,0x6b,0x6f,0xc5,0x30,0x01,0x67,0x2b,0xfe,0xd7,0xab,0x76,
        0xca,0x82,0xc9,0x7d,0xfa,0x59,0x47,0xf0,0xad,0xd4,0xa2,0xaf,0x9c,0xa4,0x72,0xc0,
        0xb7,0xfd,0x93,0x26,0x36,0x3f,0xf7,0xcc,0x34,0xa5,0xe5,0xf1,0x71,0xd8,0x31,0x15,
        0x04,0xc7,0x23,0xc3,0x18,0x96,0x05,0x9a,0x07,0x12,0x80,0xe2,0xeb,0x27,0xb2,0x75,
        0x09,0x83,0x2c,0x1a,0x1b,0x6e,0x5a,0xa0,0x52,0x3b,0xd6,0xb3,0x29,0xe3,0x2f,0x84,
        0x53,0xd1,0x00,0xed,0x20,0xfc,0xb1,0x5b,0x6a,0xcb,0xbe,0x39,0x4a,0x4c,0x58,0xcf,
        0xd0,0xef,0xaa,0xfb,0x43,0x4d,0x33,0x85,0x45,0xf9,0x02,0x7f,0x50,0x3c,0x9f,0xa8,
        0x51,0xa3,0x40,0x8f,0x92,0x9d,0x38,0xf5,0xbc,0xb6,0xda,0x21,0x10,0xff,0xf3,0xd2,
        0xcd,0x0c,0x13,0xec,0x5f,0x97,0x44,0x17,0xc4,0xa7,0x7e,0x3d,0x64,0x5d,0x19,0x73,
        0x60,0x81,0x4f,0xdc,0x22,0x2a,0x90,0x88,0x46,0xee,0xb8,0x14,0xde,0x5e,0x0b,0xdb,
        0xe0,0x32,0x3a,0x0a,0x49,0x06,0x24,0x5c,0xc2,0xd3,0xac,0x62,0x91,0x95,0xe4,0x79,
        0xe7,0xc8,0x37,0x6d,0x8d,0xd5,0x4e,0xa9,0x6c,0x56,0xf4,0xea,0x65,0x7a,0xae,0x08,
        0xba,0x78,0x25,0x2e,0x1c,0xa6,0xb4,0xc6,0xe8,0xdd,0x74,0x1f,0x4b,0xbd,0x8b,0x8a,
        0x70,0x3e,0xb5,0x66,0x48,0x03,0xf6,0x0e,0x61,0x35,0x57,0xb9,0x86,0xc1,0x1d,0x9e,
        0xe1,0xf8,0x98,0x11,0x69,0xd9,0x8e,0x94,0x9b,0x1e,0x87,0xe9,0xce,0x55,0x28,0xdf,
        0x8c,0xa1,0x89,0x0d,0xbf,0xe6,0x42,0x68,0x41,0x99,0x2d,0x0f,0xb0,0x54,0xbb,0x16,
    ];

    const INV_SBOX: [u8; 256] = [
        0x52,0x09,0x6a,0xd5,0x30,0x36,0xa5,0x38,0xbf,0x40,0xa3,0x9e,0x81,0xf3,0xd7,0xfb,
        0x7c,0xe3,0x39,0x82,0x9b,0x2f,0xff,0x87,0x34,0x8e,0x43,0x44,0xc4,0xde,0xe9,0xcb,
        0x54,0x7b,0x94,0x32,0xa6,0xc2,0x23,0x3d,0xee,0x4c,0x95,0x0b,0x42,0xfa,0xc3,0x4e,
        0x08,0x2e,0xa1,0x66,0x28,0xd9,0x24,0xb2,0x76,0x5b,0xa2,0x49,0x6d,0x8b,0xd1,0x25,
        0x72,0xf8,0xf6,0x64,0x86,0x68,0x98,0x16,0xd4,0xa4,0x5c,0xcc,0x5d,0x65,0xb6,0x92,
        0x6c,0x70,0x48,0x50,0xfd,0xed,0xb9,0xda,0x5e,0x15,0x46,0x57,0xa7,0x8d,0x9d,0x84,
        0x90,0xd8,0xab,0x00,0x8c,0xbc,0xd3,0x0a,0xf7,0xe4,0x58,0x05,0xb8,0xb3,0x45,0x06,
        0xd0,0x2c,0x1e,0x8f,0xca,0x3f,0x0f,0x02,0xc1,0xaf,0xbd,0x03,0x01,0x13,0x8a,0x6b,
        0x3a,0x91,0x11,0x41,0x4f,0x67,0xdc,0xea,0x97,0xf2,0xcf,0xce,0xf0,0xb4,0xe6,0x73,
        0x96,0xac,0x74,0x22,0xe7,0xad,0x35,0x85,0xe2,0xf9,0x37,0xe8,0x1c,0x75,0xdf,0x6e,
        0x47,0xf1,0x1a,0x71,0x1d,0x29,0xc5,0x89,0x6f,0xb7,0x62,0x0e,0xaa,0x18,0xbe,0x1b,
        0xfc,0x56,0x3e,0x4b,0xc6,0xd2,0x79,0x20,0x9a,0xdb,0xc0,0xfe,0x78,0xcd,0x5a,0xf4,
        0x1f,0xdd,0xa8,0x33,0x88,0x07,0xc7,0x31,0xb1,0x12,0x10,0x59,0x27,0x80,0xec,0x5f,
        0x60,0x51,0x7f,0xa9,0x19,0xb5,0x4a,0x0d,0x2d,0xe5,0x7a,0x9f,0x93,0xc9,0x9c,0xef,
        0xa0,0xe0,0x3b,0x4d,0xae,0x2a,0xf5,0xb0,0xc8,0xeb,0xbb,0x3c,0x83,0x53,0x99,0x61,
        0x17,0x2b,0x04,0x7e,0xba,0x77,0xd6,0x26,0xe1,0x69,0x14,0x63,0x55,0x21,0x0c,0x7d,
    ];

    fn xtime(x: u8) -> u8 {
        (x << 1) ^ if (x & 0x80) != 0 { 0x1b } else { 0 }
    }

    fn gmul(mut a: u8, mut b: u8) -> u8 {
        let mut p = 0u8;
        for _ in 0..8 {
            if (b & 1) != 0 {
                p ^= a;
            }
            a = xtime(a);
            b >>= 1;
        }
        p
    }

    struct Aes256 {
        rk: [u32; 60],
    }

    impl Aes256 {
        fn new(key: &[u8; 32]) -> Self {
            const RCON: [u32; 8] = [0x0100_0000, 0x0200_0000, 0x0400_0000, 0x0800_0000, 0x1000_0000, 0x2000_0000, 0x4000_0000, 0x8000_0000];
            let mut rk = [0u32; 60];
            for i in 0..8 {
                rk[i] = u32::from_be_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
            }
            let sub_word = |w: u32| -> u32 {
                ((SBOX[((w >> 24) & 0xff) as usize] as u32) << 24)
                    | ((SBOX[((w >> 16) & 0xff) as usize] as u32) << 16)
                    | ((SBOX[((w >> 8) & 0xff) as usize] as u32) << 8)
                    | (SBOX[(w & 0xff) as usize] as u32)
            };
            for i in 8..60 {
                let mut t = rk[i - 1];
                if i % 8 == 0 {
                    t = sub_word(t.rotate_left(8)) ^ RCON[(i / 8) - 1];
                } else if i % 8 == 4 {
                    t = sub_word(t);
                }
                rk[i] = rk[i - 8] ^ t;
            }
            Self { rk }
        }

        fn add_round_key(&self, s: &mut [u8; 16], round: usize) {
            for col in 0..4 {
                let k = self.rk[round * 4 + col].to_be_bytes();
                for row in 0..4 {
                    s[col * 4 + row] ^= k[row];
                }
            }
        }

        fn encrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
            let mut s = *input;
            self.add_round_key(&mut s, 0);
            for round in 1..=14 {
                for b in &mut s {
                    *b = SBOX[*b as usize];
                }
                // ShiftRows
                let t = s;
                s[1] = t[5];  s[5] = t[9];  s[9] = t[13]; s[13] = t[1];
                s[2] = t[10]; s[6] = t[14]; s[10] = t[2]; s[14] = t[6];
                s[3] = t[15]; s[7] = t[3];  s[11] = t[7]; s[15] = t[11];
                if round < 14 {
                    for col in 0..4 {
                        let i = col * 4;
                        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                        let xr = a0 ^ a1 ^ a2 ^ a3;
                        s[i]     = a0 ^ xr ^ xtime(a0 ^ a1);
                        s[i + 1] = a1 ^ xr ^ xtime(a1 ^ a2);
                        s[i + 2] = a2 ^ xr ^ xtime(a2 ^ a3);
                        s[i + 3] = a3 ^ xr ^ xtime(a3 ^ a0);
                    }
                }
                self.add_round_key(&mut s, round);
            }
            s
        }

        fn decrypt_block(&self, input: &[u8; 16]) -> [u8; 16] {
            let mut s = *input;
            self.add_round_key(&mut s, 14);
            for round in (0..14).rev() {
                // InvShiftRows
                let t = s;
                s[1] = t[13]; s[5] = t[1];  s[9] = t[5];  s[13] = t[9];
                s[2] = t[10]; s[6] = t[14]; s[10] = t[2]; s[14] = t[6];
                s[3] = t[7];  s[7] = t[11]; s[11] = t[15]; s[15] = t[3];
                for b in &mut s {
                    *b = INV_SBOX[*b as usize];
                }
                self.add_round_key(&mut s, round);
                if round > 0 {
                    for col in 0..4 {
                        let i = col * 4;
                        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
                        s[i]     = gmul(a0, 14) ^ gmul(a1, 11) ^ gmul(a2, 13) ^ gmul(a3, 9);
                        s[i + 1] = gmul(a0, 9)  ^ gmul(a1, 14) ^ gmul(a2, 11) ^ gmul(a3, 13);
                        s[i + 2] = gmul(a0, 13) ^ gmul(a1, 9)  ^ gmul(a2, 14) ^ gmul(a3, 11);
                        s[i + 3] = gmul(a0, 11) ^ gmul(a1, 13) ^ gmul(a2, 9)  ^ gmul(a3, 14);
                    }
                }
            }
            s
        }
    }

    fn kw_wrap_with_iv(kek: &[u8; 32], iv: u64, plain: &[u8]) -> Option<Vec<u8>> {
        if plain.len() < 16 || (plain.len() % 8) != 0 {
            return None;
        }
        let aes = Aes256::new(kek);
        let n = plain.len() / 8;
        let mut a = iv;
        let mut r: Vec<[u8; 8]> = plain
            .chunks_exact(8)
            .map(|c| c.try_into().unwrap())
            .collect();
        for j in 0..6u64 {
            for i in 0..n {
                let mut blk = [0u8; 16];
                blk[..8].copy_from_slice(&a.to_be_bytes());
                blk[8..].copy_from_slice(&r[i]);
                let b = aes.encrypt_block(&blk);
                let t = n as u64 * j + (i as u64 + 1);
                a = u64::from_be_bytes(b[..8].try_into().unwrap()) ^ t;
                r[i].copy_from_slice(&b[8..]);
            }
        }
        let mut out = Vec::with_capacity(8 + plain.len());
        out.extend_from_slice(&a.to_be_bytes());
        for block in r {
            out.extend_from_slice(&block);
        }
        Some(out)
    }

    fn kw_unwrap_with_iv(kek: &[u8; 32], wrapped: &[u8]) -> Option<(u64, Vec<u8>)> {
        if wrapped.len() < 24 || (wrapped.len() % 8) != 0 {
            return None;
        }
        let aes = Aes256::new(kek);
        let n = (wrapped.len() / 8) - 1;
        let mut a = u64::from_be_bytes(wrapped[..8].try_into().unwrap());
        let mut r: Vec<[u8; 8]> = wrapped[8..]
            .chunks_exact(8)
            .map(|c| c.try_into().unwrap())
            .collect();
        for j in (0..6u64).rev() {
            for i in (0..n).rev() {
                let t = n as u64 * j + (i as u64 + 1);
                let mut blk = [0u8; 16];
                blk[..8].copy_from_slice(&(a ^ t).to_be_bytes());
                blk[8..].copy_from_slice(&r[i]);
                let b = aes.decrypt_block(&blk);
                a = u64::from_be_bytes(b[..8].try_into().unwrap());
                r[i].copy_from_slice(&b[8..]);
            }
        }
        let mut plain = Vec::with_capacity(n * 8);
        for block in r {
            plain.extend_from_slice(&block);
        }
        Some((a, plain))
    }

    pub fn aes256_kw_wrap(kek: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
        kw_wrap_with_iv(kek, 0xa6a6_a6a6_a6a6_a6a6, plain)
    }

    pub fn aes256_kw_unwrap(kek: &[u8; 32], wrapped: &[u8]) -> Option<Vec<u8>> {
        let (a, plain) = kw_unwrap_with_iv(kek, wrapped)?;
        if a == 0xa6a6_a6a6_a6a6_a6a6 {
            Some(plain)
        } else {
            None
        }
    }

    pub fn aes256_kwp_wrap(kek: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
        if plain.is_empty() || plain.len() > u32::MAX as usize {
            return None;
        }
        let aiv = (0xa659_59a6u64 << 32) | (plain.len() as u64);
        let pad_len = (8 - (plain.len() % 8)) % 8;
        let mut padded = Vec::with_capacity(plain.len() + pad_len);
        padded.extend_from_slice(plain);
        padded.resize(plain.len() + pad_len, 0);
        if padded.len() == 8 {
            let aes = Aes256::new(kek);
            let mut blk = [0u8; 16];
            blk[..8].copy_from_slice(&aiv.to_be_bytes());
            blk[8..].copy_from_slice(&padded);
            return Some(aes.encrypt_block(&blk).to_vec());
        }
        kw_wrap_with_iv(kek, aiv, &padded)
    }

    pub fn aes256_kwp_unwrap(kek: &[u8; 32], wrapped: &[u8]) -> Option<Vec<u8>> {
        if wrapped.len() < 16 || (wrapped.len() % 8) != 0 {
            return None;
        }
        let (a, mut plain) = if wrapped.len() == 16 {
            let aes = Aes256::new(kek);
            let b = aes.decrypt_block(wrapped.try_into().ok()?);
            (u64::from_be_bytes(b[..8].try_into().unwrap()), b[8..].to_vec())
        } else {
            kw_unwrap_with_iv(kek, wrapped)?
        };
        if (a >> 32) != 0xa659_59a6 {
            return None;
        }
        let mlen = (a & 0xffff_ffff) as usize;
        let n = plain.len();
        if mlen == 0 || mlen > n || (n - mlen) >= 8 {
            return None;
        }
        if plain[mlen..].iter().any(|&b| b != 0) {
            return None;
        }
        plain.truncate(mlen);
        Some(plain)
    }

    // ---- ChaCha20-Poly1305 (RFC 8439) ----

    fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
        let mut state = [
            0x6170_7865u32, 0x3320_646e, 0x7962_2d32, 0x6b20_6574,
            u32::from_le_bytes(key[0..4].try_into().unwrap()),
            u32::from_le_bytes(key[4..8].try_into().unwrap()),
            u32::from_le_bytes(key[8..12].try_into().unwrap()),
            u32::from_le_bytes(key[12..16].try_into().unwrap()),
            u32::from_le_bytes(key[16..20].try_into().unwrap()),
            u32::from_le_bytes(key[20..24].try_into().unwrap()),
            u32::from_le_bytes(key[24..28].try_into().unwrap()),
            u32::from_le_bytes(key[28..32].try_into().unwrap()),
            counter,
            u32::from_le_bytes(nonce[0..4].try_into().unwrap()),
            u32::from_le_bytes(nonce[4..8].try_into().unwrap()),
            u32::from_le_bytes(nonce[8..12].try_into().unwrap()),
        ];
        let initial = state;
        macro_rules! qr {
            ($a:expr, $b:expr, $c:expr, $d:expr) => {
                state[$a] = state[$a].wrapping_add(state[$b]); state[$d] ^= state[$a]; state[$d] = state[$d].rotate_left(16);
                state[$c] = state[$c].wrapping_add(state[$d]); state[$b] ^= state[$c]; state[$b] = state[$b].rotate_left(12);
                state[$a] = state[$a].wrapping_add(state[$b]); state[$d] ^= state[$a]; state[$d] = state[$d].rotate_left(8);
                state[$c] = state[$c].wrapping_add(state[$d]); state[$b] ^= state[$c]; state[$b] = state[$b].rotate_left(7);
            };
        }
        for _ in 0..10 {
            qr!(0, 4, 8, 12); qr!(1, 5, 9, 13); qr!(2, 6, 10, 14); qr!(3, 7, 11, 15);
            qr!(0, 5, 10, 15); qr!(1, 6, 11, 12); qr!(2, 7, 8, 13); qr!(3, 4, 9, 14);
        }
        let mut out = [0u8; 64];
        for i in 0..16 {
            let v = state[i].wrapping_add(initial[i]);
            out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
        }
        out
    }

    fn chacha20_xor(key: &[u8; 32], counter: u32, nonce: &[u8; 12], src: &[u8], dst: &mut [u8]) {
        for (i, (s, d)) in src.chunks(64).zip(dst.chunks_mut(64)).enumerate() {
            let ks = chacha20_block(key, counter.wrapping_add(i as u32), nonce);
            for j in 0..s.len() {
                d[j] = s[j] ^ ks[j];
            }
        }
    }

    fn poly1305_mac(otk: &[u8; 32], aad: &[u8], ct: &[u8]) -> [u8; 16] {
        // 26-bit limb Poly1305 (RFC 8439)
        let r0 = u32::from_le_bytes(otk[0..4].try_into().unwrap()) & 0x03ff_ffff;
        let r1 = (u32::from_le_bytes(otk[3..7].try_into().unwrap()) >> 2) & 0x03ff_ff03;
        let r2 = (u32::from_le_bytes(otk[6..10].try_into().unwrap()) >> 4) & 0x03ff_c0ff;
        let r3 = (u32::from_le_bytes(otk[9..13].try_into().unwrap()) >> 6) & 0x03f0_3fff;
        let r4 = (u32::from_le_bytes(otk[12..16].try_into().unwrap()) >> 8) & 0x000f_ffff;
        let (s1, s2, s3, s4) = (r1 * 5, r2 * 5, r3 * 5, r4 * 5);
        let (mut h0, mut h1, mut h2, mut h3, mut h4) = (0u32, 0u32, 0u32, 0u32, 0u32);

        let mut feed_block = |blk: &[u8]| {
            let mut b = [0u8; 17];
            b[..blk.len()].copy_from_slice(blk);
            b[blk.len()] = 1;
            h0 = h0.wrapping_add(u32::from_le_bytes(b[0..4].try_into().unwrap()) & 0x03ff_ffff);
            h1 = h1.wrapping_add((u32::from_le_bytes(b[3..7].try_into().unwrap()) >> 2) & 0x03ff_ffff);
            h2 = h2.wrapping_add((u32::from_le_bytes(b[6..10].try_into().unwrap()) >> 4) & 0x03ff_ffff);
            h3 = h3.wrapping_add((u32::from_le_bytes(b[9..13].try_into().unwrap()) >> 6) & 0x03ff_ffff);
            h4 = h4.wrapping_add((u32::from_le_bytes(b[12..16].try_into().unwrap()) >> 8) | ((b[16] as u32) << 24));

            let d0 = (h0 as u64) * (r0 as u64) + (h1 as u64) * (s4 as u64) + (h2 as u64) * (s3 as u64) + (h3 as u64) * (s2 as u64) + (h4 as u64) * (s1 as u64);
            let mut d1 = (h0 as u64) * (r1 as u64) + (h1 as u64) * (r0 as u64) + (h2 as u64) * (s4 as u64) + (h3 as u64) * (s3 as u64) + (h4 as u64) * (s2 as u64);
            let mut d2 = (h0 as u64) * (r2 as u64) + (h1 as u64) * (r1 as u64) + (h2 as u64) * (r0 as u64) + (h3 as u64) * (s4 as u64) + (h4 as u64) * (s3 as u64);
            let mut d3 = (h0 as u64) * (r3 as u64) + (h1 as u64) * (r2 as u64) + (h2 as u64) * (r1 as u64) + (h3 as u64) * (r0 as u64) + (h4 as u64) * (s4 as u64);
            let mut d4 = (h0 as u64) * (r4 as u64) + (h1 as u64) * (r3 as u64) + (h2 as u64) * (r2 as u64) + (h3 as u64) * (r1 as u64) + (h4 as u64) * (r0 as u64);

            let mut c = (d0 >> 26) as u32; h0 = (d0 as u32) & 0x03ff_ffff;
            d1 += c as u64; c = (d1 >> 26) as u32; h1 = (d1 as u32) & 0x03ff_ffff;
            d2 += c as u64; c = (d2 >> 26) as u32; h2 = (d2 as u32) & 0x03ff_ffff;
            d3 += c as u64; c = (d3 >> 26) as u32; h3 = (d3 as u32) & 0x03ff_ffff;
            d4 += c as u64; c = (d4 >> 26) as u32; h4 = (d4 as u32) & 0x03ff_ffff;
            h0 += c * 5; c = h0 >> 26; h0 &= 0x03ff_ffff; h1 += c;
        };

        let mut feed_padded = |data: &[u8]| {
            for chunk in data.chunks(16) {
                if chunk.len() == 16 {
                    feed_block(chunk);
                } else {
                    let mut pad = [0u8; 16];
                    pad[..chunk.len()].copy_from_slice(chunk);
                    feed_block(&pad);
                }
            }
        };
        feed_padded(aad);
        feed_padded(ct);
        let mut lens = [0u8; 16];
        lens[0..8].copy_from_slice(&(aad.len() as u64).to_le_bytes());
        lens[8..16].copy_from_slice(&(ct.len() as u64).to_le_bytes());
        feed_block(&lens);

        let mut c = h1 >> 26; h1 &= 0x03ff_ffff;
        h2 += c; c = h2 >> 26; h2 &= 0x03ff_ffff;
        h3 += c; c = h3 >> 26; h3 &= 0x03ff_ffff;
        h4 += c; c = h4 >> 26; h4 &= 0x03ff_ffff;
        h0 += c * 5; c = h0 >> 26; h0 &= 0x03ff_ffff;
        h1 += c;

        let mut g0 = h0.wrapping_add(5); c = g0 >> 26; g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(c); c = g1 >> 26; g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(c); c = g2 >> 26; g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(c); c = g3 >> 26; g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);
        let mask = (g4 >> 31).wrapping_sub(1);
        h0 = (h0 & !mask) | (g0 & mask);
        h1 = (h1 & !mask) | (g1 & mask);
        h2 = (h2 & !mask) | (g2 & mask);
        h3 = (h3 & !mask) | (g3 & mask);
        h4 = (h4 & !mask) | (g4 & mask);

        let mut f = ((h0 | (h1 << 26)) as u64) + (u32::from_le_bytes(otk[16..20].try_into().unwrap()) as u64);
        let w0 = f as u32;
        f = (((h1 >> 6) | (h2 << 20)) as u64) + (u32::from_le_bytes(otk[20..24].try_into().unwrap()) as u64) + (f >> 32);
        let w1 = f as u32;
        f = (((h2 >> 12) | (h3 << 14)) as u64) + (u32::from_le_bytes(otk[24..28].try_into().unwrap()) as u64) + (f >> 32);
        let w2 = f as u32;
        f = (((h3 >> 18) | (h4 << 8)) as u64) + (u32::from_le_bytes(otk[28..32].try_into().unwrap()) as u64) + (f >> 32);
        let w3 = f as u32;

        let mut tag = [0u8; 16];
        tag[0..4].copy_from_slice(&w0.to_le_bytes());
        tag[4..8].copy_from_slice(&w1.to_le_bytes());
        tag[8..12].copy_from_slice(&w2.to_le_bytes());
        tag[12..16].copy_from_slice(&w3.to_le_bytes());
        tag
    }

    pub fn chacha20_poly1305_seal(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        plain: &[u8],
    ) -> (Vec<u8>, [u8; 16]) {
        let blk0 = chacha20_block(key, 0, nonce);
        let otk: [u8; 32] = blk0[..32].try_into().unwrap();
        let mut ct = vec![0u8; plain.len()];
        chacha20_xor(key, 1, nonce, plain, &mut ct);
        let tag = poly1305_mac(&otk, aad, &ct);
        (ct, tag)
    }

    pub fn chacha20_poly1305_open(
        key: &[u8; 32],
        nonce: &[u8; 12],
        aad: &[u8],
        ct: &[u8],
        tag: &[u8; 16],
    ) -> Option<Vec<u8>> {
        let blk0 = chacha20_block(key, 0, nonce);
        let otk: [u8; 32] = blk0[..32].try_into().unwrap();
        let expected = poly1305_mac(&otk, aad, ct);
        if !ct_eq(&expected, tag) {
            return None;
        }
        let mut plain = vec![0u8; ct.len()];
        chacha20_xor(key, 1, nonce, ct, &mut plain);
        Some(plain)
    }
}

// ============================================================================
// Minimal Canonical ASN.1 DER Codec
// ============================================================================

const TAG_BOOL: u8 = 0x01;
const TAG_INT: u8 = 0x02;
const TAG_OCTET: u8 = 0x04;
const TAG_UTF8: u8 = 0x0c;
const TAG_SEQ: u8 = 0x30;
const TAG_SET: u8 = 0x31;
const MAX_DICT_ENTRIES: usize = 64;

fn read_tlv(input: &[u8]) -> Option<(u8, &[u8], usize)> {
    if input.len() < 2 {
        return None;
    }
    let tag = input[0];
    let mut off = 2usize;
    let mut body = input[1] as usize;
    if (body & 0x80) != 0 {
        let n = body & 0x7f;
        if n == 0 || n > 4 || input.len() < 2 + n || input[2] == 0 {
            return None;
        }
        body = 0;
        for i in 0..n {
            body = (body << 8) | (input[2 + i] as usize);
        }
        if body < 0x80 {
            return None;
        }
        off = 2 + n;
    }
    if body > input.len() - off {
        return None;
    }
    Some((tag, &input[off..off + body], off + body))
}

fn read_exact_tlv(input: &[u8], expected_tag: u8) -> Option<&[u8]> {
    let (tag, val, elem_len) = read_tlv(input)?;
    (tag == expected_tag && elem_len == input.len()).then_some(val)
}

fn read_bool(input: &[u8]) -> Option<bool> {
    let val = read_exact_tlv(input, TAG_BOOL)?;
    if val.len() != 1 {
        return None;
    }
    match val[0] {
        0x00 => Some(false),
        0xff | 0x01 => Some(true),
        _ => None,
    }
}

fn read_int(input: &[u8]) -> Option<i64> {
    let val = read_exact_tlv(input, TAG_INT)?;
    if val.is_empty() || val.len() > 8 {
        return None;
    }
    if val.len() > 1 {
        let redundant_zero = val[0] == 0x00 && (val[1] & 0x80) == 0;
        let redundant_ones = val[0] == 0xff && (val[1] & 0x80) != 0;
        if redundant_zero || redundant_ones {
            return None;
        }
    }
    let mut acc: u64 = if (val[0] & 0x80) != 0 { !0u64 } else { 0 };
    for &b in val {
        acc = (acc << 8) | (b as u64);
    }
    Some(acc as i64)
}

fn dict_walk<'a, F>(dict: &'a [u8], mut f: F) -> bool
where
    F: FnMut(&'a [u8], &'a [u8]) -> bool,
{
    let Some(body) = read_exact_tlv(dict, TAG_SET) else {
        return false;
    };
    let mut seen: [&[u8]; MAX_DICT_ENTRIES] = [&[]; MAX_DICT_ENTRIES];
    let mut seen_count = 0usize;
    let mut at = 0usize;
    while at < body.len() {
        let Some((entry_tag, entry_body, entry_len)) = read_tlv(&body[at..]) else {
            return false;
        };
        if entry_tag != TAG_SEQ {
            return false;
        }
        let Some((key_tag, key_str, key_len)) = read_tlv(entry_body) else {
            return false;
        };
        if key_tag != TAG_UTF8 || seen_count >= MAX_DICT_ENTRIES {
            return false;
        }
        if seen[..seen_count].iter().any(|&k| k == key_str) {
            return false;
        }
        seen[seen_count] = key_str;
        seen_count += 1;
        let val_slice = &entry_body[key_len..];
        let Some((_, _, val_len)) = read_tlv(val_slice) else {
            return false;
        };
        if key_len + val_len != entry_body.len() {
            return false;
        }
        if !f(key_str, &val_slice[..val_len]) {
            return false;
        }
        at += entry_len;
    }
    true
}

fn dict_validate(dict: &[u8]) -> bool {
    dict_walk(dict, |_, _| true)
}

fn dict_find<'a>(dict: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    let mut found = None;
    let valid = dict_walk(dict, |k, v| {
        if found.is_none() && k == key {
            found = Some(v);
        }
        true
    });
    if valid { found } else { None }
}

fn write_tlv(out: &mut Vec<u8>, tag: u8, data: &[u8]) {
    out.push(tag);
    let len = data.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let mut buf = [0u8; 8];
        let mut n = 0usize;
        let mut tmp = len;
        while tmp > 0 {
            buf[n] = (tmp & 0xff) as u8;
            n += 1;
            tmp >>= 8;
        }
        out.push(0x80 | (n as u8));
        while n > 0 {
            n -= 1;
            out.push(buf[n]);
        }
    }
    out.extend_from_slice(data);
}

fn write_int(out: &mut Vec<u8>, mut v: i64) {
    let mut buf = [0u8; 8];
    for i in (0..8).rev() {
        buf[i] = (v & 0xff) as u8;
        v >>= 8;
    }
    let mut start = 0usize;
    while start < 7 {
        let drop_zero = buf[start] == 0x00 && (buf[start + 1] & 0x80) == 0;
        let drop_ones = buf[start] == 0xff && (buf[start + 1] & 0x80) != 0;
        if !drop_zero && !drop_ones {
            break;
        }
        start += 1;
    }
    write_tlv(out, TAG_INT, &buf[start..]);
}

fn make_dict_entry(key: &[u8], val_der: &[u8]) -> Vec<u8> {
    let mut pair = Vec::with_capacity(key.len() + val_der.len() + 4);
    write_tlv(&mut pair, TAG_UTF8, key);
    pair.extend_from_slice(val_der);
    let mut seq = Vec::with_capacity(pair.len() + 4);
    write_tlv(&mut seq, TAG_SEQ, &pair);
    seq
}

fn write_dict(out: &mut Vec<u8>, mut entries: Vec<Vec<u8>>) {
    entries.sort();
    let total: usize = entries.iter().map(Vec::len).sum();
    let mut body = Vec::with_capacity(total);
    for e in entries {
        body.extend_from_slice(&e);
    }
    write_tlv(out, TAG_SET, &body);
}

// ============================================================================
// ACL Policy & Key Class Checks
// ============================================================================

fn check_key_class(key_class: i64, range_err: i32) -> i32 {
    if key_class < 0 || key_class > u32::MAX as i64 {
        return range_err;
    }
    if ((key_class as u32) & 0x1f) == K_KEY_CLASS_AKPU {
        return K_RETURN_NOT_FOUND;
    }
    K_RETURN_SUCCESS
}

fn find_external_data<'a>(dict: &'a [u8]) -> Result<Option<&'a [u8]>, ()> {
    let ed = dict_find(dict, b"ed");
    let ad = dict_find(dict, b"ad");
    if ed.is_some() && ad.is_some() {
        return Err(());
    }
    Ok(ed.or(ad))
}

fn check_acl(ed: Option<&[u8]>, op: Option<&[u8]>) -> i32 {
    let Some(ed) = ed else {
        return K_RETURN_SUCCESS;
    };
    let dict = if ed.len() >= 2 && ed[0] == TAG_OCTET {
        let Some(inner) = read_exact_tlv(ed, TAG_OCTET) else {
            return K_RETURN_POLICY_INVALID;
        };
        if inner.is_empty() {
            return K_RETURN_SUCCESS;
        }
        inner
    } else {
        ed
    };
    if !dict_validate(dict) {
        return K_RETURN_POLICY_INVALID;
    }
    let Some(acl) = dict_find(dict, b"acl") else {
        return K_RETURN_SUCCESS;
    };
    if !dict_validate(acl) {
        return K_RETURN_POLICY_INVALID;
    }

    let mut has_prp = false;
    let mut has_prp_true = false;
    let mut bad_prp = false;
    let mut has_unsupported_or_false = false;
    let mut op_entries = 0usize;
    let mut op_constraint: Option<&[u8]> = None;
    let mut dacl_constraint: Option<&[u8]> = None;

    dict_walk(acl, |k, v| {
        if k == b"prp" {
            has_prp = true;
            match read_bool(v) {
                Some(true) => has_prp_true = true,
                Some(false) => {}
                None => bad_prp = true,
            }
            return true;
        }
        op_entries += 1;
        let supported = matches!(k, b"dacl" | b"oe" | b"od" | b"odel");
        if !supported {
            has_unsupported_or_false = true;
            return true;
        }
        if read_bool(v) != Some(true) {
            has_unsupported_or_false = true;
        }
        if op == Some(k) {
            op_constraint = Some(v);
        }
        if k == b"dacl" {
            dacl_constraint = Some(v);
        }
        true
    });

    if bad_prp {
        return K_RETURN_POLICY_INVALID;
    }
    if has_prp_true || has_unsupported_or_false {
        return K_RETURN_POLICY_ERROR;
    }
    if op_entries == 0 {
        return if has_prp { K_RETURN_POLICY_ERROR } else { K_RETURN_SUCCESS };
    }
    if op.is_none() {
        return K_RETURN_SUCCESS;
    }
    let chosen = op_constraint.or(dacl_constraint);
    if chosen.and_then(read_bool) != Some(true) {
        return K_RETURN_POLICY_ERROR;
    }
    K_RETURN_SUCCESS
}

// ============================================================================
// Selectors 10 & 11 (aks_wrap_key / aks_unwrap_key)
// ============================================================================

fn derive_wrap_kek(master_key: &[u8; K_MASTER_KEY_SIZE], keybag_handle: i32, key_class: u32) -> [u8; 32] {
    const LABEL: &[u8] = b"harmonios-aks-wrap-v1";
    let mut msg = [0u8; LABEL.len() + 8];
    msg[..LABEL.len()].copy_from_slice(LABEL);
    msg[LABEL.len()..LABEL.len() + 4].copy_from_slice(&(keybag_handle as u32).to_le_bytes());
    msg[LABEL.len() + 4..].copy_from_slice(&key_class.to_le_bytes());
    crypto::hmac_sha256(master_key, &msg)
}

pub fn wrap_key(keybag_handle: i32, key_class: u32, key: &[u8]) -> Result<Vec<u8>, i32> {
    wrap_key_with_master(keybag_handle, key_class, key, None)
}

fn wrap_key_with_master(
    keybag_handle: i32,
    key_class: u32,
    key: &[u8],
    explicit_master: Option<&[u8; K_MASTER_KEY_SIZE]>,
) -> Result<Vec<u8>, i32> {
    if key.is_empty() || key.len() > 64 {
        return Err(K_RETURN_BAD_ARGUMENT);
    }
    let r = check_key_class(key_class as i64, K_RETURN_BAD_ARGUMENT);
    if r != K_RETURN_SUCCESS {
        return Err(r);
    }
    let mk = active_master_key(explicit_master).ok_or(K_RETURN_ERROR)?;
    let kek = derive_wrap_kek(&mk, keybag_handle, key_class);
    let wrapped = if key.len() >= 16 && (key.len() % 8) == 0 {
        crypto::aes256_kw_wrap(&kek, key)
    } else {
        crypto::aes256_kwp_wrap(&kek, key)
    };
    wrapped.ok_or(K_RETURN_ERROR)
}

pub fn unwrap_key(keybag_handle: i32, key_class: u32, wrapped: &[u8]) -> Result<Vec<u8>, i32> {
    unwrap_key_with_master(keybag_handle, key_class, wrapped, None)
}

fn unwrap_key_with_master(
    keybag_handle: i32,
    key_class: u32,
    wrapped: &[u8],
    explicit_master: Option<&[u8; K_MASTER_KEY_SIZE]>,
) -> Result<Vec<u8>, i32> {
    if wrapped.is_empty() || wrapped.len() > 72 {
        return Err(K_RETURN_BAD_ARGUMENT);
    }
    let r = check_key_class(key_class as i64, K_RETURN_BAD_ARGUMENT);
    if r != K_RETURN_SUCCESS {
        return Err(r);
    }
    if let Some(mk) = active_master_key(explicit_master) {
        let kek = derive_wrap_kek(&mk, keybag_handle, key_class);
        if wrapped.len() >= 24 && (wrapped.len() % 8) == 0 {
            if let Some(plain) = crypto::aes256_kw_unwrap(&kek, wrapped) {
                if plain.len() <= 64 {
                    return Ok(plain);
                }
            }
        }
        if wrapped.len() >= 16 && (wrapped.len() % 8) == 0 {
            if let Some(plain) = crypto::aes256_kwp_unwrap(&kek, wrapped) {
                if plain.len() <= 64 {
                    return Ok(plain);
                }
            }
        }
    }
    // Backward compatibility with legacy plaintext envelopes ('IDKW' and Harmonios 'HMKW').
    if wrapped.len() > 8 && wrapped.len() - 8 <= 64 {
        let magic = u32::from_le_bytes(wrapped[0..4].try_into().unwrap());
        let have_cls = u32::from_le_bytes(wrapped[4..8].try_into().unwrap());
        if (magic == K_WRAPPED_KEY_MAGIC_LEGACY || magic == K_WRAPPED_KEY_MAGIC_HM)
            && have_cls == key_class
        {
            return Ok(wrapped[8..].to_vec());
        }
    }
    Err(K_RETURN_BAD_ARGUMENT)
}

// ============================================================================
// Selector 43 (0x2b, aks_ref_key_* multiplexer)
// ============================================================================

struct ParsedRefKey<'a> {
    key_class: i64,
    key_id: [u8; K_REF_KEY_ID_SIZE],
    ed: Option<&'a [u8]>,
}

fn parse_ref_key_blob<'a>(blob: &'a [u8]) -> Result<ParsedRefKey<'a>, i32> {
    if !dict_validate(blob) {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let inner_rk = dict_find(blob, b"rk").ok_or(K_RETURN_DECODE_ERROR)?;
    if !dict_validate(inner_rk) {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let key_class = dict_find(inner_rk, b"bc")
        .and_then(read_int)
        .ok_or(K_RETURN_DECODE_ERROR)?;
    let key_type = dict_find(inner_rk, b"kt")
        .and_then(read_int)
        .ok_or(K_RETURN_DECODE_ERROR)?;
    let kv = dict_find(inner_rk, b"kv")
        .and_then(read_int)
        .ok_or(K_RETURN_DECODE_ERROR)?;
    if kv != 1 {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let id_bytes = dict_find(inner_rk, b"id")
        .and_then(|v| read_exact_tlv(v, TAG_OCTET))
        .ok_or(K_RETURN_DECODE_ERROR)?;
    if id_bytes.len() != K_REF_KEY_ID_FIELD_SIZE {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let magic = u32::from_le_bytes(id_bytes[0..4].try_into().unwrap());
    if magic != K_REF_KEY_MAGIC {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let mut key_id = [0u8; K_REF_KEY_ID_SIZE];
    key_id.copy_from_slice(&id_bytes[4..]);

    let ed = find_external_data(blob).map_err(|_| K_RETURN_DECODE_ERROR)?;
    if key_type != K_KEY_TYPE_SYM {
        return Err(K_RETURN_UNSUPPORTED);
    }
    let r = check_key_class(key_class, K_RETURN_DECODE_ERROR);
    if r != K_RETURN_SUCCESS {
        return Err(r);
    }
    Ok(ParsedRefKey {
        key_class,
        key_id,
        ed,
    })
}

fn build_ref_key_blob(
    key_class: i64,
    key_type: i64,
    ed: Option<&[u8]>,
) -> Result<([u8; K_REF_KEY_ID_SIZE], Vec<u8>), i32> {
    if key_type != K_KEY_TYPE_SYM {
        return Err(K_RETURN_UNSUPPORTED);
    }
    let r = check_key_class(key_class, K_RETURN_BAD_ARGUMENT);
    if r != K_RETURN_SUCCESS {
        return Err(r);
    }
    let r = check_acl(ed, None);
    if r != K_RETURN_SUCCESS {
        return Err(r);
    }
    let mut key_id = [0u8; K_REF_KEY_ID_SIZE];
    if !fill_random(&mut key_id) {
        return Err(K_RETURN_ERROR);
    }
    let mut id_buf = [0u8; K_REF_KEY_ID_FIELD_SIZE];
    id_buf[0..4].copy_from_slice(&K_REF_KEY_MAGIC.to_le_bytes());
    id_buf[4..].copy_from_slice(&key_id);

    let (mut bc_der, mut kt_der, mut kv_der, mut id_der) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    write_int(&mut bc_der, key_class);
    write_int(&mut kt_der, key_type);
    write_int(&mut kv_der, 1);
    write_tlv(&mut id_der, TAG_OCTET, &id_buf);

    let mut inner_rk = Vec::new();
    write_dict(
        &mut inner_rk,
        vec![
            make_dict_entry(b"bc", &bc_der),
            make_dict_entry(b"kt", &kt_der),
            make_dict_entry(b"kv", &kv_der),
            make_dict_entry(b"id", &id_der),
        ],
    );

    let mut outer_entries = vec![make_dict_entry(b"rk", &inner_rk)];
    if let Some(ed_bytes) = ed {
        outer_entries.push(make_dict_entry(b"ed", ed_bytes));
    }
    let mut blob = Vec::new();
    write_dict(&mut blob, outer_entries);
    Ok((key_id, blob))
}

fn derive_ref_key(
    master_key: &[u8; K_MASTER_KEY_SIZE],
    keybag_handle: i32,
    key_class: u32,
    key_id: &[u8; K_REF_KEY_ID_SIZE],
) -> [u8; 32] {
    const LABEL: &[u8] = b"harmonios-aks-refkey-v1";
    let mut msg = [0u8; LABEL.len() + 8 + K_REF_KEY_ID_SIZE];
    msg[..LABEL.len()].copy_from_slice(LABEL);
    msg[LABEL.len()..LABEL.len() + 4].copy_from_slice(&(keybag_handle as u32).to_le_bytes());
    msg[LABEL.len() + 4..LABEL.len() + 8].copy_from_slice(&key_class.to_le_bytes());
    msg[LABEL.len() + 8..].copy_from_slice(key_id);
    crypto::hmac_sha256(master_key, &msg)
}

fn build_ref_aad(
    keybag_handle: i32,
    key_class: u32,
    key_id: &[u8; K_REF_KEY_ID_SIZE],
    ed: Option<&[u8]>,
) -> Vec<u8> {
    let ed_slice = ed.unwrap_or(&[]);
    let mut aad = Vec::with_capacity(4 + 4 + 4 + K_REF_KEY_ID_SIZE + 4 + ed_slice.len());
    aad.extend_from_slice(&K_REF_CIPHER_MAGIC.to_le_bytes());
    aad.extend_from_slice(&(keybag_handle as u32).to_le_bytes());
    aad.extend_from_slice(&key_class.to_le_bytes());
    aad.extend_from_slice(key_id);
    aad.extend_from_slice(&(ed_slice.len() as u32).to_le_bytes());
    aad.extend_from_slice(ed_slice);
    aad
}

fn seal_payload(
    keybag_handle: i32,
    key_class: i64,
    key_id: &[u8; K_REF_KEY_ID_SIZE],
    ed: Option<&[u8]>,
    plain: &[u8],
    explicit_master: Option<&[u8; K_MASTER_KEY_SIZE]>,
) -> Result<Vec<u8>, i32> {
    let mk = active_master_key(explicit_master).ok_or(K_RETURN_ERROR)?;
    let mut nonce = [0u8; K_REF_NONCE_SIZE];
    if !fill_random(&mut nonce) {
        return Err(K_RETURN_ERROR);
    }
    let cls32 = key_class as u32;
    let subkey = derive_ref_key(&mk, keybag_handle, cls32, key_id);
    let aad = build_ref_aad(keybag_handle, cls32, key_id, ed);
    let (ct, tag) = crypto::chacha20_poly1305_seal(&subkey, &nonce, &aad, plain);

    let mut env = Vec::with_capacity(K_CIPHER_OVERHEAD + plain.len());
    env.extend_from_slice(&K_REF_CIPHER_MAGIC.to_le_bytes());
    env.extend_from_slice(&cls32.to_le_bytes());
    env.extend_from_slice(key_id);
    env.extend_from_slice(&nonce);
    env.extend_from_slice(&ct);
    env.extend_from_slice(&tag);

    let mut cipher_der = Vec::with_capacity(env.len() + 6);
    write_tlv(&mut cipher_der, TAG_OCTET, &env);
    Ok(cipher_der)
}

fn unseal_payload(
    keybag_handle: i32,
    rk: &ParsedRefKey<'_>,
    cipher_der: &[u8],
    explicit_master: Option<&[u8; K_MASTER_KEY_SIZE]>,
) -> Result<Vec<u8>, i32> {
    let env = read_exact_tlv(cipher_der, TAG_OCTET).ok_or(K_RETURN_DECODE_ERROR)?;
    if env.len() < K_LEGACY_CIPHER_HEADER_SIZE {
        return Err(K_RETURN_DECODE_ERROR);
    }
    let magic = u32::from_le_bytes(env[0..4].try_into().unwrap());
    let cls32 = u32::from_le_bytes(env[4..8].try_into().unwrap());
    if cls32 != rk.key_class as u32 || env[8..8 + K_REF_KEY_ID_SIZE] != rk.key_id {
        return Err(K_RETURN_DECODE_ERROR);
    }
    if magic == K_REF_CIPHER_MAGIC {
        if env.len() < K_CIPHER_OVERHEAD {
            return Err(K_RETURN_DECODE_ERROR);
        }
        let mk = active_master_key(explicit_master).ok_or(K_RETURN_ERROR)?;
        let nonce: [u8; K_REF_NONCE_SIZE] = env[8 + K_REF_KEY_ID_SIZE..K_CIPHER_HEADER_SIZE]
            .try_into()
            .unwrap();
        let plain_len = env.len() - K_CIPHER_OVERHEAD;
        let ct = &env[K_CIPHER_HEADER_SIZE..K_CIPHER_HEADER_SIZE + plain_len];
        let tag: [u8; K_REF_TAG_SIZE] = env[K_CIPHER_HEADER_SIZE + plain_len..].try_into().unwrap();
        let subkey = derive_ref_key(&mk, keybag_handle, cls32, &rk.key_id);
        let aad = build_ref_aad(keybag_handle, cls32, &rk.key_id, rk.ed);
        let plain = crypto::chacha20_poly1305_open(&subkey, &nonce, &aad, ct, &tag)
            .ok_or(K_RETURN_DECODE_ERROR)?;
        let mut plain_der = Vec::with_capacity(plain.len() + 6);
        write_tlv(&mut plain_der, TAG_OCTET, &plain);
        return Ok(plain_der);
    }
    if magic == K_REF_CIPHER_MAGIC_LEGACY {
        let mut plain_der = Vec::new();
        write_tlv(&mut plain_der, TAG_OCTET, &env[K_LEGACY_CIPHER_HEADER_SIZE..]);
        return Ok(plain_der);
    }
    Err(K_RETURN_DECODE_ERROR)
}

/// Handle `AppleKeyStore` selector 43 (`0x2b`, `aks_ref_key_*` multiplexer).
pub fn ref_key_method(keybag_handle: i32, input: &[u8]) -> Result<Vec<u8>, i32> {
    ref_key_method_with_master(keybag_handle, input, None)
}

fn ref_key_method_with_master(
    keybag_handle: i32,
    input: &[u8],
    explicit_master: Option<&[u8; K_MASTER_KEY_SIZE]>,
) -> Result<Vec<u8>, i32> {
    if !dict_validate(input) {
        return Err(K_RETURN_BAD_ARGUMENT);
    }
    let op = dict_find(input, b"o")
        .and_then(|v| read_exact_tlv(v, TAG_UTF8))
        .ok_or(K_RETURN_BAD_ARGUMENT)?;

    match op {
        b"oc" => {
            let key_class = dict_find(input, b"bc")
                .and_then(read_int)
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let key_type = dict_find(input, b"kt")
                .and_then(read_int)
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let ed = find_external_data(input).map_err(|_| K_RETURN_BAD_ARGUMENT)?;
            let (_, blob) = build_ref_key_blob(key_class, key_type, ed)?;
            Ok(blob)
        }
        b"oe" | b"ow" => {
            let rk_der = dict_find(input, b"rk").ok_or(K_RETURN_BAD_ARGUMENT)?;
            let plain = dict_find(input, b"d")
                .and_then(|v| read_exact_tlv(v, TAG_OCTET))
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let rk = parse_ref_key_blob(rk_der)?;
            let r = check_acl(rk.ed, Some(b"oe"));
            if r != K_RETURN_SUCCESS {
                return Err(r);
            }
            seal_payload(keybag_handle, rk.key_class, &rk.key_id, rk.ed, plain, explicit_master)
        }
        b"od" | b"ouw" => {
            let rk_der = dict_find(input, b"rk").ok_or(K_RETURN_BAD_ARGUMENT)?;
            let data_der = dict_find(input, b"d").ok_or(K_RETURN_BAD_ARGUMENT)?;
            let rk = parse_ref_key_blob(rk_der)?;
            let r = check_acl(rk.ed, Some(b"od"));
            if r != K_RETURN_SUCCESS {
                return Err(r);
            }
            unseal_payload(keybag_handle, &rk, data_der, explicit_master)
        }
        b"ocwe" | b"ocww" => {
            let key_class = dict_find(input, b"bc")
                .and_then(read_int)
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let key_type = dict_find(input, b"kt")
                .and_then(read_int)
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let plain = dict_find(input, b"d")
                .and_then(|v| read_exact_tlv(v, TAG_OCTET))
                .ok_or(K_RETURN_BAD_ARGUMENT)?;
            let ed = find_external_data(input).map_err(|_| K_RETURN_BAD_ARGUMENT)?;
            if key_type != K_KEY_TYPE_SYM {
                return Err(K_RETURN_UNSUPPORTED);
            }
            let r = check_acl(ed, Some(b"oe"));
            if r != K_RETURN_SUCCESS {
                return Err(r);
            }
            let (key_id, blob_der) = build_ref_key_blob(key_class, key_type, ed)?;
            let cipher_der = seal_payload(
                keybag_handle,
                key_class,
                &key_id,
                ed,
                plain,
                explicit_master,
            )?;
            let mut body = Vec::with_capacity(cipher_der.len() + blob_der.len() + 12);
            write_tlv(&mut body, TAG_OCTET, &cipher_der);
            write_tlv(&mut body, TAG_OCTET, &blob_der);
            let mut out = Vec::with_capacity(body.len() + 6);
            write_tlv(&mut out, TAG_SEQ, &body);
            Ok(out)
        }
        b"odel" => {
            let rk_der = dict_find(input, b"rk").ok_or(K_RETURN_BAD_ARGUMENT)?;
            let rk = parse_ref_key_blob(rk_der)?;
            let r = check_acl(rk.ed, Some(b"odel"));
            if r != K_RETURN_SUCCESS {
                return Err(r);
            }
            Ok(Vec::new())
        }
        _ => Err(K_RETURN_UNSUPPORTED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_MK: [u8; 32] = [0x42; 32];

    #[test]
    fn wrap_and_unwrap_rfc3394_and_rfc5649() {
        // 32-byte key -> RFC 3394 KW (+8 bytes = 40 bytes)
        let key32 = [0x11u8; 32];
        let wrapped32 = wrap_key_with_master(0, 6, &key32, Some(&TEST_MK)).unwrap();
        assert_eq!(wrapped32.len(), 40);
        assert_eq!(
            unwrap_key_with_master(0, 6, &wrapped32, Some(&TEST_MK)).unwrap(),
            key32
        );
        // Wrong class must fail
        assert!(unwrap_key_with_master(0, 7, &wrapped32, Some(&TEST_MK)).is_err());

        // 13-byte key -> RFC 5649 KWP (padded to 16 + 8 = 24 bytes)
        let key13 = b"hello-aks-kwp";
        let wrapped13 = wrap_key_with_master(0, 6, key13, Some(&TEST_MK)).unwrap();
        assert_eq!(
            unwrap_key_with_master(0, 6, &wrapped13, Some(&TEST_MK)).unwrap(),
            key13
        );

        // Class akpu (12) must be refused
        assert_eq!(
            wrap_key_with_master(0, 12, &key32, Some(&TEST_MK)),
            Err(K_RETURN_NOT_FOUND)
        );
    }

    #[test]
    fn ref_key_create_encrypt_decrypt_roundtrip() {
        let mut op_der = Vec::new();
        write_tlv(&mut op_der, TAG_UTF8, b"oc");
        let mut bc_der = Vec::new();
        write_int(&mut bc_der, 6);
        let mut kt_der = Vec::new();
        write_int(&mut kt_der, 0);
        let mut req = Vec::new();
        write_dict(
            &mut req,
            vec![
                make_dict_entry(b"o", &op_der),
                make_dict_entry(b"bc", &bc_der),
                make_dict_entry(b"kt", &kt_der),
            ],
        );
        let rk_blob = ref_key_method_with_master(0, &req, Some(&TEST_MK)).unwrap();

        // Encrypt
        let mut oe_op = Vec::new();
        write_tlv(&mut oe_op, TAG_UTF8, b"oe");
        let mut d_der = Vec::new();
        write_tlv(&mut d_der, TAG_OCTET, b"super-secret-keychain-item");
        let mut enc_req = Vec::new();
        write_dict(
            &mut enc_req,
            vec![
                make_dict_entry(b"o", &oe_op),
                make_dict_entry(b"rk", &rk_blob),
                make_dict_entry(b"d", &d_der),
            ],
        );
        let cipher_der = ref_key_method_with_master(0, &enc_req, Some(&TEST_MK)).unwrap();

        // Decrypt
        let mut od_op = Vec::new();
        write_tlv(&mut od_op, TAG_UTF8, b"od");
        let mut dec_req = Vec::new();
        write_dict(
            &mut dec_req,
            vec![
                make_dict_entry(b"o", &od_op),
                make_dict_entry(b"rk", &rk_blob),
                make_dict_entry(b"d", &cipher_der),
            ],
        );
        let plain_der = ref_key_method_with_master(0, &dec_req, Some(&TEST_MK)).unwrap();
        let plain = read_exact_tlv(&plain_der, TAG_OCTET).unwrap();
        assert_eq!(plain, b"super-secret-keychain-item");
    }

    #[test]
    fn ref_key_create_and_encrypt_roundtrip() {
        let mut op_der = Vec::new();
        write_tlv(&mut op_der, TAG_UTF8, b"ocwe");
        let mut bc_der = Vec::new();
        write_int(&mut bc_der, 6);
        let mut kt_der = Vec::new();
        write_int(&mut kt_der, 0);
        let mut d_der = Vec::new();
        write_tlv(&mut d_der, TAG_OCTET, b"keychain-v7-blob");
        let mut req = Vec::new();
        write_dict(
            &mut req,
            vec![
                make_dict_entry(b"o", &op_der),
                make_dict_entry(b"bc", &bc_der),
                make_dict_entry(b"kt", &kt_der),
                make_dict_entry(b"d", &d_der),
            ],
        );
        let seq_der = ref_key_method_with_master(0, &req, Some(&TEST_MK)).unwrap();
        let body = read_exact_tlv(&seq_der, TAG_SEQ).unwrap();
        let (t1, cipher_der, l1) = read_tlv(body).unwrap();
        assert_eq!(t1, TAG_OCTET);
        let (t2, rk_blob, l2) = read_tlv(&body[l1..]).unwrap();
        assert_eq!(t2, TAG_OCTET);
        assert_eq!(l1 + l2, body.len());

        let mut od_op = Vec::new();
        write_tlv(&mut od_op, TAG_UTF8, b"od");
        let mut dec_req = Vec::new();
        write_dict(
            &mut dec_req,
            vec![
                make_dict_entry(b"o", &od_op),
                make_dict_entry(b"rk", rk_blob),
                make_dict_entry(b"d", cipher_der),
            ],
        );
        let plain_der = ref_key_method_with_master(0, &dec_req, Some(&TEST_MK)).unwrap();
        assert_eq!(read_exact_tlv(&plain_der, TAG_OCTET).unwrap(), b"keychain-v7-blob");
    }
}
