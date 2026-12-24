//! AOT Shared-`__TEXT` / Per-Process Private-`__DATA` binary rewriter & auditor.
//!
//! In single-host VPM mode on 39-bit ARM64 hosts (512 GiB VA), mapping a full
//! ~6.1 GiB `dyld_shared_cache` view per virtual process caps concurrency at
//! ~60 processes and ~50k VMAs. Because ~5 GiB of that span is immutable
//! `__TEXT`, rewriting `ADRP` instructions that target `__DATA`/`__DATA_CONST`
//! to add a per-process `data_delta` (read from the active virtual thread's
//! TLS slot) allows all virtual processes to share ONE `__TEXT` mapping while
//! keeping only compact private `__DATA` slices in a coalesced arena.

use serde::{Deserialize, Serialize};

/// Where the AOT stub reads the active virtual process's signed 64-bit
/// `data_delta = private_data_base - nominal_data_base`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedTextTlsSource {
    /// HarmonyOS / Linux ARM64 VPM: `x18` holds the active Darwin TSD base and
    /// `offset` (8-byte aligned, <= 32760) holds `data_delta`. (6 insns / 24 B)
    X18Offset(u16),
    /// macOS ARM64 host experiment: `tpidrro_el0 & ~7` holds pthread TSD slots
    /// and `slot` (0..4095) is the `pthread_key_t` holding `data_delta`.
    /// (8 insns / 32 B)
    AppleTpidrroSlot(u16),
}

/// Stub codegen mode controlling scratch register spill and TLS lookup overhead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SharedTextStubMode {
    /// Spills and restores `x16`/`x17` on the stack (`str`/`ldr`). 100% ABI-safe
    /// even if a compiler allocated `x16`/`x17` as a live GPR across `ADRP`.
    SafeSpill,
    /// Uses AAPCS64 intra-procedure scratch (`x16`/`x17`) directly without stack
    /// memory traffic: 4 insns (16 B) on OHOS/Linux, 6 insns (24 B) on macOS.
    FastScratch,
    /// Reads `data_delta` directly from a dedicated reserved register (e.g. x27)
    /// with zero memory loads and zero scratch registers: 3 insns (12 B).
    DedicatedReg(u8),
}

impl SharedTextTlsSource {
    pub const fn stub_bytes(self) -> usize {
        self.stub_bytes_for_mode(SharedTextStubMode::SafeSpill)
    }

    pub const fn stub_bytes_for_mode(self, mode: SharedTextStubMode) -> usize {
        match mode {
            SharedTextStubMode::DedicatedReg(_) => 12,
            SharedTextStubMode::FastScratch => match self {
                Self::X18Offset(_) => 16,
                Self::AppleTpidrroSlot(_) => 24,
            },
            SharedTextStubMode::SafeSpill => match self {
                Self::X18Offset(_) => 24,
                Self::AppleTpidrroSlot(_) => 32,
            },
        }
    }
}

/// Determine whether a read-only `__DATA_CONST` segment can stay in the
/// globally shared mapping (zero per-process copy, zero ADRP rewrites).
/// A `__DATA_CONST` segment is shareable when every rebase target inside it
/// resolves to `SharedText` (never pointing into per-process mutable `__DATA`).
pub fn is_data_const_shareable(
    data_const_range: (u64, u64),
    rebases_in_data_const: &[u64],
    text_ranges: &[(u64, u64)],
    mutable_data_ranges: &[(u64, u64)],
) -> bool {
    let _ = data_const_range;
    rebases_in_data_const.iter().all(|&target| {
        classify_relocation_target(target, text_ranges, mutable_data_ranges)
            == RelocationDomain::SharedText
    })
}

/// Static audit report for a `__TEXT` code section prior to Shared-TEXT AOT.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedTextAudit {
    pub total_instructions: usize,
    pub adrp_text_kept: usize,
    pub adrp_data_hits: usize,
    pub adr_data_hits: usize,
    pub ldr_literal_data_hits: usize,
    pub estimated_stub_bytes_ohos: usize,
    pub estimated_stub_bytes_macos: usize,
}

/// Result of in-place Shared-TEXT AOT rewriting on a `__TEXT` buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedTextRewriteOutput {
    pub stub_bytes: Vec<u8>,
    pub rewritten_adrp_count: usize,
    pub kept_text_adrp_count: usize,
    pub cross_segment_adr_count: usize,
    pub cross_segment_ldr_literal_count: usize,
}

/// Classification of pointer rebase targets when `__TEXT` is shared globally
/// and `__DATA` is instantiated per virtual process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelocationDomain {
    SharedText,
    PrivateData,
    External,
}

#[inline]
fn range_contains(ranges: &[(u64, u64)], addr: u64) -> bool {
    ranges.iter().any(|&(start, end)| addr >= start && addr < end)
}

/// Decode an ARM64 `ADRP Xd, #imm` instruction, returning `(rd, target_page)`.
#[inline]
pub fn decode_adrp(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x9000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as i64;
    let immhi = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 13) as i64;
    let imm21 = (immhi << 2) | immlo;
    let target_page = (pc & !0xfff).checked_add_signed(imm21 << 12)?;
    Some((rd, target_page))
}

/// Decode an ARM64 `ADR Xd, #imm` instruction, returning `(rd, target_addr)`.
#[inline]
pub fn decode_adr(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x1000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as i64;
    let immhi = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 13) as i64;
    let imm21 = (immhi << 2) | immlo;
    let target = pc.checked_add_signed(imm21)?;
    Some((rd, target))
}

/// Decode an ARM64 PC-relative literal load (`LDR Wt/Xt/St/Dt/Qt/SW, #imm`).
#[inline]
pub fn decode_ldr_literal(pc: u64, word: u32) -> Option<u64> {
    if word & 0x3b00_0000 != 0x1800_0000 || word & 0xc400_0000 == 0xc400_0000 {
        return None;
    }
    let displacement = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 11) as i64;
    pc.checked_add_signed(displacement)
}

/// Encode an ARM64 `ADRP Xd, #target_page` relative to `pc`.
#[inline]
pub fn encode_adrp(rd: u8, pc: u64, target_page: u64) -> Option<u32> {
    if rd >= 31 {
        return None;
    }
    let pc_page = (pc & !0xfff) as i128;
    let tgt_page = (target_page & !0xfff) as i128;
    let page_delta = (tgt_page - pc_page) >> 12;
    if !(-(1i128 << 20)..(1i128 << 20)).contains(&page_delta) {
        return None;
    }
    let immlo = (page_delta & 0x3) as u32;
    let immhi = ((page_delta >> 2) & 0x7ffff) as u32;
    Some(0x9000_0000 | (immlo << 29) | (immhi << 5) | (rd as u32))
}

/// Encode an ARM64 unconditional `B #to_pc` relative to `from_pc`.
#[inline]
pub fn encode_b(from_pc: u64, to_pc: u64) -> Option<u32> {
    let delta = (to_pc as i128) - (from_pc as i128);
    if delta & 3 != 0 || !(-(128 * 1024 * 1024)..=(128 * 1024 * 1024 - 4)).contains(&delta) {
        return None;
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Some(0x1400_0000 | imm26)
}

/// Audit an ARM64 `__TEXT` code buffer against `data_ranges` (half-open
/// `[start, end)` virtual address ranges of `__DATA`/`__DATA_CONST`).
pub fn audit_shared_text_code(
    text_bytes: &[u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
) -> SharedTextAudit {
    let mut report = SharedTextAudit {
        total_instructions: text_bytes.len() / 4,
        ..Default::default()
    };
    for (idx, chunk) in text_bytes.chunks_exact(4).enumerate() {
        let pc = text_vmaddr + (idx as u64) * 4;
        let word = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if let Some((_, tgt_page)) = decode_adrp(pc, word) {
            if range_contains(data_ranges, tgt_page) {
                report.adrp_data_hits += 1;
            } else {
                report.adrp_text_kept += 1;
            }
        } else if let Some((_, tgt)) = decode_adr(pc, word) {
            if range_contains(data_ranges, tgt) {
                report.adr_data_hits += 1;
            }
        } else if let Some(tgt) = decode_ldr_literal(pc, word) {
            if range_contains(data_ranges, tgt) {
                report.ldr_literal_data_hits += 1;
            }
        }
    }
    report.estimated_stub_bytes_ohos =
        report.adrp_data_hits * SharedTextTlsSource::X18Offset(0).stub_bytes();
    report.estimated_stub_bytes_macos =
        report.adrp_data_hits * SharedTextTlsSource::AppleTpidrroSlot(0).stub_bytes();
    report
}

/// Rewrite every `ADRP` in `text_bytes` whose target page falls in
/// `data_ranges` into an in-place `B stub` (default `SafeSpill` mode).
pub fn rewrite_text_for_shared_code(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
    stub_base_vmaddr: u64,
    tls_source: SharedTextTlsSource,
) -> Result<SharedTextRewriteOutput, String> {
    rewrite_text_for_shared_code_with_mode(
        text_bytes,
        text_vmaddr,
        data_ranges,
        stub_base_vmaddr,
        tls_source,
        SharedTextStubMode::SafeSpill,
    )
}

/// Rewrite every `ADRP` in `text_bytes` whose target page falls in
/// `data_ranges` into an in-place `B stub` with selectable `SharedTextStubMode`.
pub fn rewrite_text_for_shared_code_with_mode(
    text_bytes: &mut [u8],
    text_vmaddr: u64,
    data_ranges: &[(u64, u64)],
    stub_base_vmaddr: u64,
    tls_source: SharedTextTlsSource,
    stub_mode: SharedTextStubMode,
) -> Result<SharedTextRewriteOutput, String> {
    if text_vmaddr & 3 != 0 || stub_base_vmaddr & 3 != 0 {
        return Err("shared_text_aot: text_vmaddr and stub_base_vmaddr must be 4-byte aligned".into());
    }
    let (tls_slot_imm, is_macos) = match tls_source {
        SharedTextTlsSource::X18Offset(off) => {
            if off & 7 != 0 || off > 32760 {
                return Err(format!("shared_text_aot: invalid x18 offset {off} (must be 8-byte aligned <= 32760)"));
            }
            ((off / 8) as u32, false)
        }
        SharedTextTlsSource::AppleTpidrroSlot(slot) => {
            if slot >= 4096 {
                return Err(format!("shared_text_aot: invalid tpidrro slot {slot} (must be < 4096)"));
            }
            (slot as u32, true)
        }
    };

    let mut out = SharedTextRewriteOutput {
        stub_bytes: Vec::new(),
        rewritten_adrp_count: 0,
        kept_text_adrp_count: 0,
        cross_segment_adr_count: 0,
        cross_segment_ldr_literal_count: 0,
    };

    let insn_count = text_bytes.len() / 4;
    for idx in 0..insn_count {
        let off = idx * 4;
        let pc = text_vmaddr + off as u64;
        let word = u32::from_le_bytes([
            text_bytes[off],
            text_bytes[off + 1],
            text_bytes[off + 2],
            text_bytes[off + 3],
        ]);

        if let Some((rd, target_page)) = decode_adrp(pc, word) {
            if !range_contains(data_ranges, target_page) {
                out.kept_text_adrp_count += 1;
                continue;
            }
            if rd == 31 {
                // `ADRP xzr, ...` is a dead/nop write; keep untouched.
                out.kept_text_adrp_count += 1;
                continue;
            }

            let tmp: u32 = if rd == 17 { 16 } else { 17 };
            let rd32 = rd as u32;
            let stub_pc = stub_base_vmaddr + out.stub_bytes.len() as u64;
            let site_b = encode_b(pc, stub_pc).ok_or_else(|| {
                format!("shared_text_aot: stub at {stub_pc:#x} out of +-128MiB range from {pc:#x}")
            })?;
            let emit = |buf: &mut Vec<u8>, insn: u32| buf.extend_from_slice(&insn.to_le_bytes());

            match stub_mode {
                SharedTextStubMode::DedicatedReg(delta_reg) => {
                    if delta_reg >= 31 || delta_reg == rd {
                        return Err(format!(
                            "shared_text_aot: invalid DedicatedReg x{delta_reg} for ADRP x{rd}"
                        ));
                    }
                    let stub_adrp = encode_adrp(rd, stub_pc, target_page).ok_or_else(|| {
                        format!("shared_text_aot: target page {target_page:#x} out of +-4GiB range from stub {stub_pc:#x}")
                    })?;
                    let add_xd_delta = 0x8b00_0000 | ((delta_reg as u32) << 16) | (rd32 << 5) | rd32;
                    emit(&mut out.stub_bytes, stub_adrp);
                    emit(&mut out.stub_bytes, add_xd_delta);
                }
                SharedTextStubMode::SafeSpill | SharedTextStubMode::FastScratch => {
                    let spill = stub_mode == SharedTextStubMode::SafeSpill;
                    let adrp_pc = if spill { stub_pc + 4 } else { stub_pc };
                    let stub_adrp = encode_adrp(rd, adrp_pc, target_page).ok_or_else(|| {
                        format!("shared_text_aot: target page {target_page:#x} out of +-4GiB range from stub {stub_pc:#x}")
                    })?;
                    let str_tmp = 0xf81f_0fe0 | tmp;
                    let add_xd_tmp = 0x8b00_0000 | (tmp << 16) | (rd32 << 5) | rd32;
                    let ldr_tmp = 0xf841_07e0 | tmp;
                    if spill {
                        emit(&mut out.stub_bytes, str_tmp);
                    }
                    emit(&mut out.stub_bytes, stub_adrp);
                    if is_macos {
                        emit(&mut out.stub_bytes, 0xd53b_d060 | tmp);
                        emit(&mut out.stub_bytes, 0x927d_f000 | (tmp << 5) | tmp);
                        emit(&mut out.stub_bytes, 0xf940_0000 | (tls_slot_imm << 10) | (tmp << 5) | tmp);
                    } else {
                        emit(&mut out.stub_bytes, 0xf940_0000 | (tls_slot_imm << 10) | (18 << 5) | tmp);
                    }
                    emit(&mut out.stub_bytes, add_xd_tmp);
                    if spill {
                        emit(&mut out.stub_bytes, ldr_tmp);
                    }
                }
            }
            let ret_pc = stub_base_vmaddr + out.stub_bytes.len() as u64;
            let ret_b = encode_b(ret_pc, pc + 4).ok_or_else(|| {
                format!("shared_text_aot: return branch from {ret_pc:#x} to {:#x} out of range", pc + 4)
            })?;
            emit(&mut out.stub_bytes, ret_b);

            // Patch original ADRP in-place with `B stub_pc`
            text_bytes[off..off + 4].copy_from_slice(&site_b.to_le_bytes());
            out.rewritten_adrp_count += 1;
        } else if let Some((_, tgt)) = decode_adr(pc, word) {
            if range_contains(data_ranges, tgt) {
                out.cross_segment_adr_count += 1;
            }
        } else if let Some(tgt) = decode_ldr_literal(pc, word) {
            if range_contains(data_ranges, tgt) {
                out.cross_segment_ldr_literal_count += 1;
            }
        }
    }

    Ok(out)
}

/// Classify a Mach-O rebase target so shared `__TEXT` pointers and per-process
/// private `__DATA` pointers are relocated against their respective bases.
pub fn classify_relocation_target(
    raw_target: u64,
    text_ranges: &[(u64, u64)],
    data_ranges: &[(u64, u64)],
) -> RelocationDomain {
    if range_contains(text_ranges, raw_target) {
        RelocationDomain::SharedText
    } else if range_contains(data_ranges, raw_target) {
        RelocationDomain::PrivateData
    } else {
        RelocationDomain::External
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adrp_encode_decode_roundtrip_and_rewrite_ohos_and_macos() {
        let text_vm = 0x1_0000_0000u64;
        let data_vm = 0x1_0004_0000u64;
        let data_ranges = [(data_vm, data_vm + 0x20000)];
        let stub_base = text_vm + 0x1_0000;

        // 4 instructions:
        //  0: adrp x8, text_vm + 0x2000   (stays in __TEXT -> kept)
        //  1: adrp x9, data_vm + 0x4000   (in __DATA -> rewritten, tmp=x17)
        //  2: adrp x17, data_vm + 0x8000  (in __DATA & rd==x17 -> rewritten, tmp=x16)
        //  3: nop
        let i0 = encode_adrp(8, text_vm, text_vm + 0x2000).unwrap();
        let i1 = encode_adrp(9, text_vm + 4, data_vm + 0x4000).unwrap();
        let i2 = encode_adrp(17, text_vm + 8, data_vm + 0x8000).unwrap();
        let i3 = 0xd503_201fu32;

        assert_eq!(decode_adrp(text_vm, i0), Some((8, text_vm + 0x2000)));
        assert_eq!(decode_adrp(text_vm + 4, i1), Some((9, data_vm + 0x4000)));
        assert_eq!(decode_adrp(text_vm + 8, i2), Some((17, data_vm + 0x8000)));

        let mut code_ohos = Vec::new();
        for w in [i0, i1, i2, i3] {
            code_ohos.extend_from_slice(&w.to_le_bytes());
        }
        let audit = audit_shared_text_code(&code_ohos, text_vm, &data_ranges);
        assert_eq!(audit.total_instructions, 4);
        assert_eq!(audit.adrp_text_kept, 1);
        assert_eq!(audit.adrp_data_hits, 2);
        assert_eq!(audit.estimated_stub_bytes_ohos, 48);
        assert_eq!(audit.estimated_stub_bytes_macos, 64);

        let mut code_macos = code_ohos.clone();

        // OHOS x18 mode (24 bytes/stub)
        let out_ohos = rewrite_text_for_shared_code(
            &mut code_ohos,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(0x120),
        )
        .unwrap();
        assert_eq!(out_ohos.kept_text_adrp_count, 1);
        assert_eq!(out_ohos.rewritten_adrp_count, 2);
        assert_eq!(out_ohos.stub_bytes.len(), 48);

        // Instruction 0 untouched
        assert_eq!(u32::from_le_bytes(code_ohos[0..4].try_into().unwrap()), i0);
        // Instruction 1 patched to `b stub_base`
        assert_eq!(
            u32::from_le_bytes(code_ohos[4..8].try_into().unwrap()),
            encode_b(text_vm + 4, stub_base).unwrap()
        );
        // Instruction 2 patched to `b (stub_base + 24)`
        assert_eq!(
            u32::from_le_bytes(code_ohos[8..12].try_into().unwrap()),
            encode_b(text_vm + 8, stub_base + 24).unwrap()
        );
        // Second stub must use tmp=x16 because rd==x17 (str x16, [sp, #-16]!)
        let stub2_w0 = u32::from_le_bytes(out_ohos.stub_bytes[24..28].try_into().unwrap());
        assert_eq!(stub2_w0, 0xf81f_0fe0 | 16);
        // Second stub's ADRP must still resolve to data_vm + 0x8000
        let stub2_w1 = u32::from_le_bytes(out_ohos.stub_bytes[28..32].try_into().unwrap());
        assert_eq!(decode_adrp(stub_base + 28, stub2_w1), Some((17, data_vm + 0x8000)));

        // macOS tpidrro_el0 mode (32 bytes/stub SafeSpill)
        let mut code_fast = code_macos.clone();
        let out_macos = rewrite_text_for_shared_code(
            &mut code_macos,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::AppleTpidrroSlot(259),
        )
        .unwrap();
        assert_eq!(out_macos.rewritten_adrp_count, 2);
        assert_eq!(out_macos.stub_bytes.len(), 64);

        // OHOS FastScratch mode (16 bytes/stub, zero stack traffic)
        let mut code_ded = code_fast.clone();
        let out_fast = rewrite_text_for_shared_code_with_mode(
            &mut code_fast,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(0x120),
            SharedTextStubMode::FastScratch,
        )
        .unwrap();
        assert_eq!(out_fast.rewritten_adrp_count, 2);
        assert_eq!(out_fast.stub_bytes.len(), 32);
        let fast_stub1_adrp = u32::from_le_bytes(out_fast.stub_bytes[0..4].try_into().unwrap());
        assert_eq!(decode_adrp(stub_base, fast_stub1_adrp), Some((9, data_vm + 0x4000)));

        // DedicatedReg(x27) mode (12 bytes / 3 insns per stub, zero memory loads)
        let out_ded = rewrite_text_for_shared_code_with_mode(
            &mut code_ded,
            text_vm,
            &data_ranges,
            stub_base,
            SharedTextTlsSource::X18Offset(0x120),
            SharedTextStubMode::DedicatedReg(27),
        )
        .unwrap();
        assert_eq!(out_ded.rewritten_adrp_count, 2);
        assert_eq!(out_ded.stub_bytes.len(), 24);
        assert_eq!(
            u32::from_le_bytes(out_ded.stub_bytes[4..8].try_into().unwrap()),
            0x8b00_0000 | (27 << 16) | (9 << 5) | 9
        );
    }

    #[test]
    fn data_const_shareability_detection() {
        let text = [(0x18000_0000, 0x1a000_0000)];
        let mut_data = [(0x1e000_0000, 0x1f000_0000)];
        assert!(is_data_const_shareable(
            (0x1c000_0000, 0x1c004_0000),
            &[0x18000_0100, 0x18000_0200],
            &text,
            &mut_data
        ));
        assert!(!is_data_const_shareable(
            (0x1c000_0000, 0x1c004_0000),
            &[0x18000_0100, 0x1e000_0040],
            &text,
            &mut_data
        ));
    }

    #[test]
    fn relocation_domain_classification() {
        let text = [(0x18000_0000, 0x1a000_0000)];
        let data = [(0x1e000_0000, 0x1f000_0000)];
        assert_eq!(
            classify_relocation_target(0x18000_1234, &text, &data),
            RelocationDomain::SharedText
        );
        assert_eq!(
            classify_relocation_target(0x1e000_0080, &text, &data),
            RelocationDomain::PrivateData
        );
        assert_eq!(
            classify_relocation_target(0x20000_0000, &text, &data),
            RelocationDomain::External
        );
    }
}
