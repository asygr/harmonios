//! arm64e → arm64 PAC stripping, shared by the device pipeline and the macOS
//! emulator.
//!
//! Apple's own dyld implements the `keysOff` behaviour for an `arm64` main
//! executable (see `DyldProcessConfig.cpp`: an `arm64` main executable always runs
//! with signing keys off, and `ptrauth_disabled=1` forces it for any
//! architecture). XNU advertises that state through the `ptrauth_disabled=1`
//! apple parameter on the initial stack. Reproducing it needs both halves:
//!
//! * the process advertises `ptrauth_disabled=1` on its boot stack, and
//! * every executable page has its PAC instructions rewritten to their
//!   non-authenticating equivalents.
//!
//! Encodings and classes mirror Bergamota's
//! `tools/renegade-rs/src/pacstrip.rs` (`rewrite_word`), itself the Rust port of
//! `pacstrip.py`. Every rewrite is 4 bytes for 4 bytes, so no branch target,
//! unwind entry or chained fixup moves.
//!
//! This module lives in the runtime rather than the converter because two
//! callers need the *same* table: the AOT cache packer on the device path and the
//! macOS emulator when it maps an `arm64e` image. A second copy would drift, and a
//! drifted PAC table produces crashes that look like guest bugs.

/// Leave executable bytes untouched (diagnostic-only runs), or rewrite PAC
/// instructions to plain arm64 equivalents. `Strip` is what the device pipeline
/// uses and what matches dyld's keys-off process semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PacMode {
    None,
    #[default]
    Strip,
}

impl PacMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" | "off" | "0" => Some(Self::None),
            "strip" | "keysoff" | "keys-off" | "1" => Some(Self::Strip),
            _ => None,
        }
    }
}

pub const NOP: u32 = 0xD503_201F;
pub const RET: u32 = 0xD65F_03C0;
/// Bumped whenever the table below changes shape, so cached packages built by an
/// older transformation are invalidated instead of silently reused.
pub const TRANSFORM_VERSION: u64 = 5;

/// Cheap pre-filter: only these top bytes can start a PAC-related encoding.
#[inline]
pub fn may_contain_pac(word: u32) -> bool {
    matches!(word >> 24, 0x55 | 0x9A | 0x9B | 0xD5 | 0xD6 | 0xD7 | 0xDA | 0xF3 | 0xF8)
}

/// `(Some(new), class)` for a rewrite, `(None, Some(class))` for a reported word
/// that must stay, `(None, None)` for everything else.
pub fn rewrite_word(word: u32) -> (Option<u32>, Option<&'static str>) {
    match word >> 24 {
        // ARMv9.5 FEAT_PAuth_LR (Apple A20 / iPhone19,4 arm64e):
        // RETAASPPC <label> (0x5500_001F | imm16<<5)
        // RETABSPPC <label> (0x5520_001F | imm16<<5)
        0x55 => {
            if word & 0xFFE0_001F == 0x5500_001F {
                return (Some(RET), Some("RETAASPPC"));
            }
            if word & 0xFFE0_001F == 0x5520_001F {
                return (Some(RET), Some("RETABSPPC"));
            }
            (None, None)
        }
        // Bergamota leaves these HINTs because its target has no PAuth. Harmony
        // hardware and Apple silicon both do have PAuth: leaving PACIBSP while
        // replacing RETAB with RET would branch to a signed return address.
        0xD5 => {
            let class = match word {
                0xd503211f => "PACIA1716", 0xd503215f => "PACIB1716",
                0xd503219f => "AUTIA1716", 0xd50321df => "AUTIB1716",
                0xd503231f => "PACIAZ", 0xd503233f => "PACIASP",
                0xd503235f => "PACIBZ", 0xd503237f => "PACIBSP",
                0xd503239f => "AUTIAZ", 0xd50323bf => "AUTIASP",
                0xd50323df => "AUTIBZ", 0xd50323ff => "AUTIBSP",
                0xd50320ff => "XPACLRI",
                0xd50324ff => "PACM",
                _ => return (None, None),
            };
            (Some(NOP), Some(class))
        }
        0xD6 | 0xD7 => {
            if word == 0xD65F_0BFF {
                return (Some(RET), Some("RETAA"));
            }
            if word == 0xD65F_0FFF {
                return (Some(RET), Some("RETAB"));
            }
            // RETAASPPCR / RETABSPPCR
            if word & 0xFFFF_FBE0 == 0xD65F_0BE0 {
                return (
                    Some(RET),
                    Some(if word & 0x400 != 0 {
                        "RETABSPPCR"
                    } else {
                        "RETAASPPCR"
                    }),
                );
            }
            let rn = (word >> 5) & 31;
            let b = word & 0x400 != 0;
            let z = word & 0x0100_0000 == 0;
            if word & 0xFEFF_F800 == 0xD61F_0800 {
                let class = match (b, z) {
                    (false, false) => "BRAA",
                    (false, true) => "BRAAZ",
                    (true, false) => "BRAB",
                    (true, true) => "BRABZ",
                };
                return (Some(0xD61F_0000 | rn << 5), Some(class));
            }
            if word & 0xFEFF_F800 == 0xD63F_0800 {
                let class = match (b, z) {
                    (false, false) => "BLRAA",
                    (false, true) => "BLRAAZ",
                    (true, false) => "BLRAB",
                    (true, true) => "BLRABZ",
                };
                return (Some(0xD63F_0000 | rn << 5), Some(class));
            }
            if word & 0xFFFF_F800 == 0xD69F_0800 {
                return (None, Some("ERETA"));
            }
            (None, None)
        }
        0xDA => {
            if word & 0xFFFF_C000 == 0xDAC1_0000 {
                const NAMES: [&str; 16] = [
                    "PACIA", "PACIB", "PACDA", "PACDB", "AUTIA", "AUTIB", "AUTDA", "AUTDB", "PACIAZ",
                    "PACIBZ", "PACDAZ", "PACDBZ", "AUTIAZ", "AUTIBZ", "AUTDAZ", "AUTDBZ",
                ];
                let index = ((word >> 10) & 7) as usize + if word & 0x2000 != 0 { 8 } else { 0 };
                return (Some(NOP), Some(NAMES[index]));
            }
            if word & 0xFFFF_FBE0 == 0xDAC1_43E0 {
                return (
                    Some(NOP),
                    Some(if word & 0x400 != 0 { "XPACD" } else { "XPACI" }),
                );
            }
            // ARMv9.5 FEAT_PAuth_LR (Apple A20 / iPhone19,4 arm64e):
            // PACIASPPC (0xDAC1_A3FE) / PACIBSPPC (0xDAC1_A7FE) / 0xDAC1_BFFE / 0xDAC1_BBFE
            if word == 0xDAC1_A3FE {
                return (Some(NOP), Some("PACIASPPC"));
            }
            if word == 0xDAC1_A7FE {
                return (Some(NOP), Some("PACIBSPPC"));
            }
            if word == 0xDAC1_BFFE || word == 0xDAC1_BBFE {
                return (Some(NOP), Some("PACIBSPPCR"));
            }
            // ARMv9.5 FEAT_CPA (Apple A20 / iPhone19,4 arm64e):
            // SUBPT <Xd|SP>, <Xn|SP>, <Xm>{, LSL #<imm3>}
            if word & 0xFFE0_E000 == 0xDA00_2000 {
                let imm3 = (word >> 10) & 7;
                let (rd, rn, rm) = (word & 31, (word >> 5) & 31, (word >> 16) & 31);
                if imm3 <= 4 {
                    // SUB <Xd|SP>, <Xn|SP>, <Xm>, UXTX #<imm3>
                    return (
                        Some(0xCB20_6000 | (rm << 16) | (imm3 << 10) | (rn << 5) | rd),
                        Some("SUBPT"),
                    );
                }
                if rd != 31 && rn != 31 {
                    // SUB <Xd>, <Xn>, <Xm>, LSL #<imm3> (shifted register supports imm6=0..63)
                    return (
                        Some(0xCB00_0000 | (rm << 16) | (imm3 << 10) | (rn << 5) | rd),
                        Some("SUBPT"),
                    );
                }
                return (None, Some("SUBPT"));
            }
            (None, None)
        }
        0x9A => {
            if word & 0xFFE0_FC00 == 0x9AC0_3000 {
                let (rd, rn, rm) = (word & 31, (word >> 5) & 31, (word >> 16) & 31);
                if rm == 31 {
                    // MOV Xd, Xn
                    return (Some(0xAA00_03E0 | rn << 16 | rd), Some("PACGA"));
                }
                // EOR Xd, Xn, Xm, ROR #13
                let k = 13;
                return (
                    Some(0xCA00_0000 | 3 << 22 | rm << 16 | k << 10 | rn << 5 | rd),
                    Some("PACGA"),
                );
            }
            // ARMv9.5 FEAT_CPA (Apple A20 / iPhone19,4 arm64e):
            // ADDPT <Xd|SP>, <Xn|SP>, <Xm>{, LSL #<imm3>}
            if word & 0xFFE0_E000 == 0x9A00_2000 {
                let imm3 = (word >> 10) & 7;
                let (rd, rn, rm) = (word & 31, (word >> 5) & 31, (word >> 16) & 31);
                if imm3 <= 4 {
                    // ADD <Xd|SP>, <Xn|SP>, <Xm>, UXTX #<imm3>
                    return (
                        Some(0x8B20_6000 | (rm << 16) | (imm3 << 10) | (rn << 5) | rd),
                        Some("ADDPT"),
                    );
                }
                if rd != 31 && rn != 31 {
                    // ADD <Xd>, <Xn>, <Xm>, LSL #<imm3> (shifted register supports imm6=0..63)
                    return (
                        Some(0x8B00_0000 | (rm << 16) | (imm3 << 10) | (rn << 5) | rd),
                        Some("ADDPT"),
                    );
                }
                return (None, Some("ADDPT"));
            }
            (None, None)
        }
        0x9B => {
            // ARMv9.5 FEAT_CPA (Apple A20 / iPhone19,4 arm64e):
            // MADDPT (o0=0) -> MADD (0x9B00_0000 | rest)
            // MSUBPT (o0=1) -> MSUB (0x9B00_8000 | rest)
            if word & 0xFFE0_0000 == 0x9B60_0000 {
                let is_sub = (word & 0x8000) != 0;
                return (
                    Some(0x9B00_0000 | (word & 0x001F_FFFF)),
                    Some(if is_sub { "MSUBPT" } else { "MADDPT" }),
                );
            }
            (None, None)
        }
        0xF3 => {
            // ARMv9.5 FEAT_PAuth_LR (Apple A20 / iPhone19,4 arm64e):
            // AUTIASPPC <label> (0xF380_001F | imm16<<5)
            // AUTIBSPPC <label> (0xF3A0_001F | imm16<<5)
            if word & 0xFFE0_001F == 0xF380_001F {
                return (Some(NOP), Some("AUTIASPPC"));
            }
            if word & 0xFFE0_001F == 0xF3A0_001F {
                return (Some(NOP), Some("AUTIBSPPC"));
            }
            (None, None)
        }
        0xF8 => {
            if word & 0xFF20_0400 == 0xF820_0400 {
                let m = (word >> 23) & 1;
                let s = (word >> 22) & 1;
                let imm9 = (word >> 12) & 0x1FF;
                let writeback = (word >> 11) & 1;
                let (rn, rt) = ((word >> 5) & 31, word & 31);
                let imm = (((s << 9) | imm9) as i32 - if s != 0 { 1 << 10 } else { 0 }) * 8;
                let name = if m != 0 { "LDRAB" } else { "LDRAA" };
                if writeback != 0 {
                    if (-256..=255).contains(&imm) {
                        return (
                            Some(0xF840_0C00 | ((imm as u32) & 0x1FF) << 12 | rn << 5 | rt),
                            Some(name),
                        );
                    }
                } else if imm >= 0 {
                    return (
                        Some(0xF940_0000 | ((imm / 8) as u32) << 10 | rn << 5 | rt),
                        Some(name),
                    );
                } else if imm >= -256 {
                    return (
                        Some(0xF840_0000 | ((imm as u32) & 0x1FF) << 12 | rn << 5 | rt),
                        Some(name),
                    );
                }
                return (None, Some(if m != 0 { "LDRAB" } else { "LDRAA" }));
            }
            (None, None)
        }
        _ => (None, None),
    }
}

/// Images whose code genuinely contains `LDRAA`/`LDRAB` loads. The dyld shared
/// cache builder drops `LC_DATA_IN_CODE`, so jump tables and literals can hold
/// words that decode as `LDRAA`; rewriting those would corrupt data. Every other
/// image only receives the branch/`AUT`/`PAC` rewrites.
const LDRA_WHITELIST: [&str; 8] = [
    "libc++abi",
    "libobjc.A",
    "libc++.1",
    "libdispatch",
    "libsystem_",
    "libdyld",
    "dyld",
    "libswiftCore",
];

pub fn ldra_whitelisted(image_path: &str) -> bool {
    LDRA_WHITELIST
        .iter()
        .any(|needle| image_path.contains(needle))
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PacReport {
    /// PAC class -> number of rewritten instructions.
    pub rewritten: std::collections::BTreeMap<&'static str, u64>,
    /// Words that look PAC-related but cannot be rewritten in place.
    pub left: Vec<(&'static str, u64)>,
    /// Total executable bytes scanned.
    pub scanned: u64,
}

impl PacReport {
    pub fn record(&mut self, word: u32, offset: u64) {
        if !may_contain_pac(word) {
            return;
        }
        match rewrite_word(word) {
            (Some(_), Some(class)) => self.rewrite(class),
            (None, Some(class)) => self.left.push((class, offset)),
            _ => {}
        }
    }

    pub fn total_rewritten(&self) -> u64 {
        self.rewritten.values().sum()
    }

    pub fn rewrite(&mut self, class: &'static str) {
        *self.rewritten.entry(class).or_default() += 1;
    }
}

/// Transform only instruction sections of a standalone Mach-O. Literal ranges in
/// `LC_DATA_IN_CODE` are excluded, even when they decode as PAC instructions.
///
/// `LDRAA`/`LDRAB` are rewritten unconditionally, which is what the device
/// pipeline has always done. Do not tighten this: the AOT packer converts App
/// binaries and trampolines through this entry point, and a stricter rule here
/// would change device output.
pub fn strip_macho_code(bytes: &mut [u8]) -> Result<PacReport, String> {
    strip_macho_code_with(bytes, true)
}

/// The same pass with the shared-cache `LDRAA`/`LDRAB` whitelist applied. A
/// shared cache omits `LC_DATA_IN_CODE`, so its jump tables and literals can hold
/// words that decode as `LDRAA`; rewriting those would corrupt data. The cache
/// builder applies this per image, and the emulator uses it for standalone images
/// whose provenance is not known to be pure code.
pub fn strip_macho_code_for_image(
    bytes: &mut [u8],
    image_path: &str,
) -> Result<PacReport, String> {
    strip_macho_code_with(bytes, ldra_whitelisted(image_path))
}

fn strip_macho_code_with(bytes: &mut [u8], allow_ldra: bool) -> Result<PacReport, String> {
    let image = crate::macho::parse(bytes)?;
    let base = image.slice_offset;
    let mut data = Vec::new();
    let mut command = base + 32;
    for _ in 0..u32le(bytes, base + 16)? {
        let kind = u32le(bytes, command)?;
        let size = u32le(bytes, command + 4)? as usize;
        if kind == 0x29 {
            let start = base + u32le(bytes, command + 8)? as usize;
            let len = u32le(bytes, command + 12)? as usize;
            if !len.is_multiple_of(8) || start.checked_add(len).is_none_or(|end| end > bytes.len()) {
                return Err("invalid LC_DATA_IN_CODE".into());
            }
            for at in (start..start + len).step_by(8) {
                let low = base + u32le(bytes, at)? as usize;
                let len = u16::from_le_bytes(
                    bytes
                        .get(at + 4..at + 6)
                        .ok_or("truncated LC_DATA_IN_CODE entry")?
                        .try_into()
                        .unwrap(),
                ) as usize;
                let high = low
                    .checked_add(len)
                    .filter(|end| *end <= bytes.len())
                    .ok_or("data-in-code range outside Mach-O")?;
                data.push((low, high));
            }
        }
        command += size;
    }
    data.sort_unstable();
    let mut coalesced: Vec<(usize, usize)> = Vec::with_capacity(data.len());
    for (a, b) in data {
        if let Some(last) = coalesced.last_mut() {
            if a <= last.1 {
                last.1 = last.1.max(b);
                continue;
            }
        }
        coalesced.push((a, b));
    }
    let mut report = PacReport::default();
    for section in image.sections.iter().filter(|s| s.flags & 0x80000400 != 0) {
        let low = base + section.file_offset as usize;
        let high = low
            .checked_add(section.size as usize)
            .filter(|end| *end <= bytes.len())
            .ok_or("instruction section outside Mach-O")?;
        if !(high - low).is_multiple_of(4) {
            return Err("unaligned instruction section".into());
        }
        report.scanned += (high - low) as u64;
        let mut data_idx = coalesced.partition_point(|&(_, b)| b <= low);
        for at in (low..high).step_by(4) {
            while data_idx < coalesced.len() && coalesced[data_idx].1 <= at {
                data_idx += 1;
            }
            if data_idx < coalesced.len() && coalesced[data_idx].0 < at + 4 {
                continue;
            }
            let word = u32le(bytes, at)?;
            if !may_contain_pac(word) {
                continue;
            }
            match rewrite_word(word) {
                (Some(after), Some(class)) => {
                    // An LDRAA/LDRAB in an image without the whitelist is very
                    // likely a literal that happens to decode as one.
                    if !allow_ldra && matches!(class, "LDRAA" | "LDRAB") {
                        report.left.push((class, at as u64));
                        continue;
                    }
                    bytes[at..at + 4].copy_from_slice(&after.to_le_bytes());
                    report.rewrite(class);
                }
                (None, Some(class)) => report.left.push((class, at as u64)),
                _ => {}
            }
        }
    }
    Ok(report)
}

fn u32le(bytes: &[u8], at: usize) -> Result<u32, String> {
    bytes
        .get(at..at + 4)
        .map(|slice| u32::from_le_bytes(slice.try_into().unwrap()))
        .ok_or_else(|| format!("truncated Mach-O at {at:#x}"))
}

impl PacReport {
    /// Bytes that still decode as a strippable PAC encoding. The device packer
    /// uses this to prove a pass actually landed; the emulator uses the same
    /// question because an arm64 host executes PAC as a no-op, so "the guest ran"
    /// proves nothing about the bytes.
    pub fn remaining(bytes: &[u8], code: &[(usize, usize)]) -> Vec<(&'static str, u64)> {
        let mut left = Vec::new();
        for &(low, high) in code {
            let end = high.min(bytes.len());
            let mut at = low;
            while at + 4 <= end {
                if let Ok(word) = u32le(bytes, at) {
                    if may_contain_pac(word) {
                        if let (Some(_), Some(class)) = rewrite_word(word) {
                            left.push((class, at as u64));
                        }
                    }
                }
                at += 4;
            }
        }
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_pac_hints_are_stripped_but_bti_is_preserved() {
        for word in [
            0xd503211f, 0xd503215f, 0xd503219f, 0xd50321df, 0xd503231f, 0xd503233f, 0xd503235f,
            0xd503237f, 0xd503239f, 0xd50323bf, 0xd50323df, 0xd50323ff, 0xd50320ff,
        ] {
            assert!(may_contain_pac(word));
            assert_eq!(rewrite_word(word).0, Some(NOP));
        }
        assert_eq!(rewrite_word(0xd503245f).0, None); // BTI c
    }

    #[test]
    fn authenticating_returns_become_plain_ret() {
        assert_eq!(rewrite_word(0xD65F_0BFF).0, Some(RET)); // RETAA
        assert_eq!(rewrite_word(0xD65F_0FFF).0, Some(RET)); // RETAB
    }

    #[test]
    fn authenticated_branches_drop_their_key() {
        assert_eq!(rewrite_word(0xD71F_0910).0, Some(0xD61F_0100)); // BRAA x8 -> BR x8
        assert_eq!(rewrite_word(0xD73F_0930).0, Some(0xD63F_0120)); // BLRAA x9 -> BLR x9
    }

    #[test]
    fn pac_and_aut_instructions_become_nop() {
        for word in [0xDAC1_0830u32, 0xDAC1_0BF0, 0xDAC1_43E0, 0xDAC1_47E0] {
            assert_eq!(rewrite_word(word).0, Some(NOP), "{word:#010x}");
        }
    }

    #[test]
    fn pacga_becomes_plain_data_operation() {
        let (rewritten, class) = rewrite_word(0x9AC0_3000 | 8 << 16 | 1 << 5 | 2);
        assert_eq!(class, Some("PACGA"));
        assert!(rewritten.is_some());
    }

    #[test]
    fn ldraa_becomes_plain_ldr() {
        let word = 0xF820_1420u32;
        let (rewritten, class) = rewrite_word(word);
        assert_eq!(class, Some("LDRAA"));
        assert_eq!(rewritten, Some(0xF940_0420));
    }

    #[test]
    fn unrelated_instructions_are_untouched() {
        for word in [0xD503_201Fu32, 0xD65F_03C0, 0xA9BF_7BFD, 0xF940_0000] {
            assert_eq!(rewrite_word(word), (None, None), "{word:#010x}");
        }
    }

    #[test]
    fn report_counts_and_classifies() {
        let mut report = PacReport::default();
        report.record(0xDAC1_0830, 0); // PACIA -> rewritten
        report.record(0x9AC0_3000, 4); // PACGA -> rewritten
        report.record(0xF940_0000, 8); // unrelated
        assert_eq!(report.total_rewritten(), 2);
        assert!(report.left.is_empty());
    }

    #[test]
    fn mode_parsing_is_explicit() {
        assert_eq!(PacMode::parse("strip"), Some(PacMode::Strip));
        assert_eq!(PacMode::parse("keysoff"), Some(PacMode::Strip));
        assert_eq!(PacMode::parse("none"), Some(PacMode::None));
        assert_eq!(PacMode::parse("bogus"), None);
    }

    #[test]
    fn the_hardened_entry_point_refuses_an_unlisted_ldraa() {
        // The device entry point rewrites LDRAA unconditionally (unchanged
        // behaviour); the per-image entry point only does so for images the cache
        // builder trusts, because a literal can decode as LDRAA.
        let word = 0xF820_1420u32; // LDRAA x0, [x1, #8]
        let mut bytes = synthetic_image(&[word, 0xd65f03c0]);
        let report = strip_macho_code(&mut bytes).unwrap();
        assert_eq!(report.rewritten["LDRAA"], 1);
        assert_eq!(report.total_rewritten(), 1);

        let mut bytes = synthetic_image(&[word, 0xd65f03c0]);
        let report = strip_macho_code_for_image(&mut bytes, "/usr/lib/swift/libswiftCore.dylib")
            .unwrap();
        assert_eq!(report.rewritten["LDRAA"], 1, "whitelisted images keep the rewrite");

        let mut bytes = synthetic_image(&[word, 0xd65f03c0]);
        let report =
            strip_macho_code_for_image(&mut bytes, "/System/Library/Frameworks/UIKit").unwrap();
        assert_eq!(report.total_rewritten(), 0);
        assert_eq!(report.left.len(), 1);
    }

    #[test]
    fn a_rewritten_word_keeps_its_geometry() {
        let mut bytes = synthetic_image(&[0xd65f_0bff, 0xd65f03c0]);
        let before = bytes.clone();
        let report = strip_macho_code(&mut bytes).unwrap();
        // 0xD65F_0BFF is RETAA; RETAB is 0xD65F_0FFF.
        assert_eq!(report.rewritten["RETAA"], 1);
        assert_eq!(bytes.len(), before.len());
        // Every changed byte must lie inside the single rewritten instruction:
        // 0xD65F_0BFF -> 0xD65F_03C0 happens to differ in only two bytes, so the
        // assertion is on the range, not on the count.
        let base = 0x1000usize; // the synthetic __text file offset
        for (index, (old, new)) in before.iter().zip(&bytes).enumerate() {
            if old != new {
                assert!(
                    (base..base + 4).contains(&index),
                    "byte {index:#x} outside the rewritten instruction changed"
                );
            }
        }
        assert_eq!(&bytes[base..base + 4], &RET.to_le_bytes());
    }

    #[test]
    fn remaining_reports_surviving_strippable_words() {
        let bytes = synthetic_image(&[0xd65f_0bff, 0xd65f03c0]); // RETAA, ret
        let left = PacReport::remaining(&bytes, &[(0x1000, 0x1008)]);
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].0, "RETAA");
        // After stripping, nothing strippable is left in the same range.
        let mut stripped = bytes.clone();
        strip_macho_code(&mut stripped).unwrap();
        assert!(PacReport::remaining(&stripped, &[(0x1000, 0x1008)]).is_empty());
    }

    #[test]
    fn rewrites_armv95_maddpt_and_retabsppcr() {
        // Real word from iPhone19,4 iOS 27.3 cache+0x1ca40b4:
        // MADDPT x9, x10, x11, x9 -> MADD x9, x10, x11, x9
        assert_eq!(rewrite_word(0x9B6B_2549), (Some(0x9B0B_2549), Some("MADDPT")));
        // MSUBPT x9, x10, x11, x9 -> MSUB x9, x10, x11, x9
        assert_eq!(rewrite_word(0x9B6B_A549), (Some(0x9B0B_A549), Some("MSUBPT")));
        // Real word from iPhone19,4 iOS 27.3 assetsubscriptiond cache+0x2212a4c:
        assert_eq!(rewrite_word(0xD65F_0FF0), (Some(RET), Some("RETABSPPCR")));
        // Real word from iPhone19,4 iOS 27.3 powerd/localizationswitcherd cache+0x14e4f3578:
        assert_eq!(rewrite_word(0xDAC1_BFFE), (Some(NOP), Some("PACIBSPPCR")));
    }

    #[test]
    fn rewrites_armv95_autiasppc_and_autibsppc() {
        // Real word from iPhone19,4 iOS 27.3 dyld bootstrap+0xa784:
        // AUTIBSPPC #label -> NOP
        assert_eq!(rewrite_word(0xF3A0_00FF), (Some(NOP), Some("AUTIBSPPC")));
        assert_eq!(rewrite_word(0xF3A0_001F), (Some(NOP), Some("AUTIBSPPC")));
        // AUTIASPPC #label -> NOP
        assert_eq!(rewrite_word(0xF380_001F), (Some(NOP), Some("AUTIASPPC")));
        assert_eq!(rewrite_word(0xF380_123F), (Some(NOP), Some("AUTIASPPC")));
        assert!(may_contain_pac(0xF3A0_00FF));
    }

    #[test]
    fn rewrites_armv95_addpt_and_subpt() {
        // Real word from iPhone19,4 iOS 27.3 dyld bootstrap+0x37dc:
        // ADDPT x9, x10, x8 -> ADD x9, x10, x8, UXTX #0
        assert_eq!(rewrite_word(0x9A08_2149), (Some(0x8B28_6149), Some("ADDPT")));
        // ADDPT sp, sp, x1, LSL #3 -> ADD sp, sp, x1, UXTX #3
        assert_eq!(rewrite_word(0x9A01_2FFF), (Some(0x8B21_6FFF), Some("ADDPT")));
        // SUBPT x2, x3, x4, LSL #2 -> SUB x2, x3, x4, UXTX #2
        assert_eq!(rewrite_word(0xDA04_2862), (Some(0xCB24_6862), Some("SUBPT")));
        // Shift imm3 = 5..7 on non-SP registers lowers to shifted-register ADD/SUB.
        assert_eq!(rewrite_word(0x9A0A_352B), (Some(0x8B0A_152B), Some("ADDPT")));
        assert_eq!(rewrite_word(0x9A09_3915), (Some(0x8B09_1915), Some("ADDPT")));
        assert_eq!(rewrite_word(0xDA08_3549), (Some(0xCB08_1549), Some("SUBPT")));
        // Out-of-range shift imm3 > 4 with SP is reported, not rewritten.
        assert_eq!(rewrite_word(0x9A08_355F), (None, Some("ADDPT")));
        assert_eq!(rewrite_word(0xDA08_37E9), (None, Some("SUBPT")));
    }

    /// __TEXT with one `__text` instruction section and no LC_DATA_IN_CODE.
    pub(super) fn synthetic_image(code: &[u32]) -> Vec<u8> {
        let text_size = 0x4000u64;
        let code_offset = 0x1000usize;
        let mut commands = Vec::new();
        // LC_SEGMENT_64 __TEXT with one section, 152-byte command.
        commands.extend(0x19u32.to_le_bytes());
        commands.extend(152u32.to_le_bytes());
        let mut name = [0u8; 16];
        name[..6].copy_from_slice(b"__TEXT");
        commands.extend(name);
        commands.extend(0x1_0000_0000u64.to_le_bytes()); // vmaddr
        commands.extend(text_size.to_le_bytes()); // vmsize
        commands.extend(0u64.to_le_bytes()); // fileoff
        commands.extend(text_size.to_le_bytes()); // filesize
        commands.extend(5u32.to_le_bytes()); // maxprot
        commands.extend(5u32.to_le_bytes()); // initprot
        commands.extend(1u32.to_le_bytes()); // nsects
        commands.extend(0u32.to_le_bytes()); // flags
        let mut section = [0u8; 16];
        section[..6].copy_from_slice(b"__text");
        commands.extend(section);
        let mut segname = [0u8; 16];
        segname[..6].copy_from_slice(b"__TEXT");
        commands.extend(segname);
        commands.extend(0x1_0000_1000u64.to_le_bytes()); // addr
        commands.extend((code.len() as u64 * 4).to_le_bytes()); // size
        commands.extend((code_offset as u32).to_le_bytes()); // offset
        commands.extend(4u32.to_le_bytes()); // align
        commands.extend(0u32.to_le_bytes()); // reloff
        commands.extend(0u32.to_le_bytes()); // nreloc
        commands.extend(0x8000_0400u32.to_le_bytes()); // S_ATTR_PURE_INSTRUCTIONS|S_ATTR_SOME_INSTRUCTIONS
        commands.extend(0u32.to_le_bytes());
        commands.extend(0u32.to_le_bytes());
        commands.extend(0u32.to_le_bytes());

        let mut bytes = vec![0u8; code_offset];
        bytes[0..4].copy_from_slice(&0xfeed_facfu32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0x0100_000cu32.to_le_bytes());
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes()); // CPU_SUBTYPE_ARM64E
        bytes[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        bytes[16..20].copy_from_slice(&1u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&(commands.len() as u32).to_le_bytes());
        bytes[32..32 + commands.len()].copy_from_slice(&commands);
        for word in code {
            bytes.extend(word.to_le_bytes());
        }
        bytes.resize(text_size as usize, 0);
        bytes
    }
}
