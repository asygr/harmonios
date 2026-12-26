use super::{cache, hash, json, pacstrip, run, write, write_json, Result};
use harmonios_format::cache::{slide, CacheSet};
use serde::{Deserialize, Serialize};
use serde_json::{json as j, Value};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt::Write as _,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
};
const PAGE: u64 = 0x4000;
const FAST_SVC_MAX_BRANCH_DIST: u64 = 120 * 1024 * 1024;
const FAST_SVC_COMMON_TRAMPOLINE: [u32; 6] = [
    0xa9bf_47f0, // stp  x16, x17, [sp, #-16]!
    0xd299_fe10, // movz x16, #0xcff0
    0xf2bf_fff0, // movk x16, #0xffff, lsl #16
    0xf2c0_01f0, // movk x16, #0x000f, lsl #32
    0xf940_0210, // ldr  x16, [x16]
    0xd61f_0200, // br   x16
];

fn encode_arm64_b(from_off: u64, to_off: u64) -> Option<u32> {
    let delta = (to_off as i128) - (from_off as i128);
    if delta & 3 != 0 || !(-(128 * 1024 * 1024)..=(128 * 1024 * 1024 - 4)).contains(&delta) {
        return None;
    }
    let imm26 = ((delta >> 2) as u32) & 0x03ff_ffff;
    Some(0x1400_0000 | imm26)
}

fn encode_arm64_adrp_x17(pc_off: u64, target_off: u64) -> Option<u32> {
    let pc_page = (pc_off & !0xfff) as i128;
    let target_page = (target_off & !0xfff) as i128;
    let page_delta = (target_page - pc_page) >> 12;
    if !(-(1i128 << 20)..(1i128 << 20)).contains(&page_delta) {
        return None;
    }
    let immlo = (page_delta & 0x3) as u32;
    let immhi = ((page_delta >> 2) & 0x7ffff) as u32;
    Some(0x9000_0000 | (immlo << 29) | (immhi << 5) | 17)
}

fn encode_arm64_add_x17_lo12(target_off: u64) -> u32 {
    let lo12 = (target_off & 0xfff) as u32;
    0x9100_0000 | (lo12 << 10) | (17 << 5) | 17
}

struct FastSvcStubPage {
    offset: u64,
    bytes: Vec<u8>,
    next_slot: usize,
}

impl FastSvcStubPage {
    fn new(offset: u64, size: u64) -> Self {
        let mut bytes = vec![0u8; size as usize];
        // Fill unused tail with NOP (0xd503201f) for clean disassembly.
        for chunk in bytes.chunks_exact_mut(4) {
            chunk.copy_from_slice(&0xd503_201fu32.to_le_bytes());
        }
        for (i, &insn) in FAST_SVC_COMMON_TRAMPOLINE.iter().enumerate() {
            bytes[i * 4..i * 4 + 4].copy_from_slice(&insn.to_le_bytes());
        }
        Self {
            offset,
            bytes,
            next_slot: FAST_SVC_COMMON_TRAMPOLINE.len() * 4,
        }
    }
}

struct FastSvcStubPool {
    free_gaps: Vec<(u64, u64)>,
    pages: Vec<FastSvcStubPage>,
    rewritten_sites: usize,
    max_pages: usize,
}

impl FastSvcStubPool {
    fn from_gaps(free_gaps: Vec<(u64, u64)>, max_pages: usize) -> Self {
        Self {
            free_gaps,
            pages: Vec::new(),
            rewritten_sites: 0,
            max_pages,
        }
    }

    fn new(c: &CacheSet, ranges: &[Range], max_pages: usize) -> Self {
        let limit = round(c.region_size).saturating_sub(PAGE);
        let mut occupied: Vec<(u64, u64)> = Vec::new();
        for r in ranges {
            occupied.push((r.offset & !(PAGE - 1), round(r.offset + r.size)));
        }
        for f in &c.files {
            for m in &f.mappings {
                if m.address >= c.preferred_base {
                    let s = (m.address - c.preferred_base) & !(PAGE - 1);
                    let e = round((m.address - c.preferred_base).saturating_add(m.size));
                    if e > s {
                        occupied.push((s, e));
                    }
                }
            }
        }
        occupied.sort();
        let mut merged: Vec<(u64, u64)> = Vec::new();
        for (s, e) in occupied {
            if let Some(last) = merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            merged.push((s, e));
        }
        let mut free_gaps = Vec::new();
        let mut cursor = PAGE;
        for (s, e) in merged {
            if s > cursor && s <= limit {
                let gap_end = s.min(limit);
                if gap_end - cursor >= PAGE {
                    free_gaps.push((cursor, gap_end));
                }
            }
            if e > cursor {
                cursor = e;
            }
        }
        if limit > cursor && limit - cursor >= PAGE {
            free_gaps.push((cursor, limit));
        }
        Self {
            free_gaps,
            pages: Vec::new(),
            rewritten_sites: 0,
            max_pages,
        }
    }

    fn alloc_stub_page_near(&mut self, site_off: u64, preferred_sizes: &[u64]) -> Option<usize> {
        for &sz in preferred_sizes {
            let mut best: Option<(usize, u64, u64)> = None;
            for (i, &(gs, ge)) in self.free_gaps.iter().enumerate() {
                if ge.saturating_sub(gs) < sz {
                    continue;
                }
                let cand = if site_off < gs {
                    gs
                } else if site_off >= ge {
                    ge - sz
                } else {
                    (site_off & !(PAGE - 1)).clamp(gs, ge - sz)
                };
                let dist = cand.abs_diff(site_off).max((cand + sz - 4).abs_diff(site_off));
                if dist <= FAST_SVC_MAX_BRANCH_DIST
                    && best.is_none_or(|(_, _, best_dist)| dist < best_dist)
                {
                    best = Some((i, cand, dist));
                }
            }
            if let Some((gap_i, page_off, _)) = best {
                let (gs, ge) = self.free_gaps.remove(gap_i);
                if page_off > gs {
                    self.free_gaps.push((gs, page_off));
                }
                if page_off + sz < ge {
                    self.free_gaps.push((page_off + sz, ge));
                }
                self.pages.push(FastSvcStubPage::new(page_off, sz));
                return Some(self.pages.len() - 1);
            }
        }
        None
    }

    fn alloc_stub(&mut self, site_off: u64) -> Option<(u32, u64)> {
        let ret_off = site_off.checked_add(4)?;
        // First try an existing stub page within +-120 MiB that has space for a 12-byte stub.
        let mut page_idx = self.pages.iter().position(|p| {
            p.next_slot + 12 <= p.bytes.len()
                && p.offset.abs_diff(site_off) <= FAST_SVC_MAX_BRANCH_DIST
                && (p.offset + p.next_slot as u64).abs_diff(site_off) <= FAST_SVC_MAX_BRANCH_DIST
        });
        // Reserve stub pages for FEAT_CSSC trampolines so early svc #0x80
        // sites cannot starve high-offset frameworks like CoreServicesStore.
        let cssc_reserve = 24usize.min(self.max_pages / 2);
        let svc_page_cap = self.max_pages.saturating_sub(cssc_reserve);
        if page_idx.is_none() && self.pages.len() < svc_page_cap {
            page_idx = self.alloc_stub_page_near(site_off, &[PAGE]);
        }
        let page = &mut self.pages[page_idx?];
        let stub_off = page.offset + page.next_slot as u64;
        let site_b = encode_arm64_b(site_off, stub_off)?;
        let adrp = encode_arm64_adrp_x17(stub_off, ret_off)?;
        let add = encode_arm64_add_x17_lo12(ret_off);
        let to_common = encode_arm64_b(stub_off + 8, page.offset)?;
        let slot = page.next_slot;
        page.bytes[slot..slot + 4].copy_from_slice(&adrp.to_le_bytes());
        page.bytes[slot + 4..slot + 8].copy_from_slice(&add.to_le_bytes());
        page.bytes[slot + 8..slot + 12].copy_from_slice(&to_common.to_le_bytes());
        page.next_slot += 12;
        self.rewritten_sites += 1;
        Some((site_b, stub_off))
    }

    fn alloc_cssc_stub(&mut self, site_off: u64, insn: u32) -> Option<(u32, u64)> {
        let is_reg = (insn & 0x7fe0_f000) == 0x1ac0_6000;
        let is_imm = (insn & 0x7ff0_0000) == 0x11c0_0000;
        let is_ctz = (insn & 0x7fff_fc00) == 0x5ac0_1800;
        let is_cnt = (insn & 0x7fff_fc00) == 0x5ac0_1c00;
        let is_abs = (insn & 0x7fff_fc00) == 0x5ac0_2000;
        if !is_reg && !is_imm && !is_ctz && !is_cnt && !is_abs {
            return None;
        }
        let sf = (insn >> 31) != 0;
        let rd = insn & 31;
        let rn = (insn >> 5) & 31;
        if rd == 31 || rn == 31 {
            return None;
        }
        if is_ctz {
            // CTZ <d>, <n> lowers directly to RBIT <d>, <n>; CLZ <d>, <d>; B ret
            // (3 words, zero stack, zero scratch regs, preserves NZCV).
            let stub_words = 3usize;
            let stub_bytes = stub_words * 4;
            let ret_off = site_off.checked_add(4)?;
            let mut page_idx = self.pages.iter().position(|p| {
                p.next_slot + stub_bytes <= p.bytes.len()
                    && (p.offset + p.next_slot as u64).abs_diff(site_off)
                        <= FAST_SVC_MAX_BRANCH_DIST
            });
            if page_idx.is_none() && self.pages.len() < self.max_pages {
                page_idx = self.alloc_stub_page_near(site_off, &[0x40_0000, 0x10_0000, 0x4_0000, 0x1_0000, PAGE]);
            }
            let page = &mut self.pages[page_idx?];
            let stub_off = page.offset + page.next_slot as u64;
            let site_b = encode_arm64_b(site_off, stub_off)?;
            let back_b = encode_arm64_b(stub_off + 8, ret_off)?;
            let rbit = (if sf { 0xdac0_0000u32 } else { 0x5ac0_0000u32 }) | (rn << 5) | rd;
            let clz = (if sf { 0xdac0_1000u32 } else { 0x5ac0_1000u32 }) | (rd << 5) | rd;
            let slot = page.next_slot;
            page.bytes[slot..slot + 4].copy_from_slice(&rbit.to_le_bytes());
            page.bytes[slot + 4..slot + 8].copy_from_slice(&clz.to_le_bytes());
            page.bytes[slot + 8..slot + 12].copy_from_slice(&back_b.to_le_bytes());
            page.next_slot += stub_bytes;
            self.rewritten_sites += 1;
            return Some((site_b, stub_off));
        }
        if is_cnt {
            // CNT <d>, <n> (scalar popcount) lowers to NEON CNT+ADDV preserving q16 & NZCV:
            //   sub sp, sp, #16; str q16, [sp]; fmov d16/s16, xN/wN;
            //   cnt v16.8b, v16.8b; addv b16, v16.8b; fmov wD, s16;
            //   ldr q16, [sp]; add sp, sp, #16; b ret
            let stub_words = 9usize;
            let stub_bytes = stub_words * 4;
            let ret_off = site_off.checked_add(4)?;
            let mut page_idx = self.pages.iter().position(|p| {
                p.next_slot + stub_bytes <= p.bytes.len()
                    && (p.offset + p.next_slot as u64).abs_diff(site_off)
                        <= FAST_SVC_MAX_BRANCH_DIST
            });
            if page_idx.is_none() && self.pages.len() < self.max_pages {
                page_idx = self.alloc_stub_page_near(site_off, &[0x40_0000, 0x10_0000, 0x4_0000, 0x1_0000, PAGE]);
            }
            let page = &mut self.pages[page_idx?];
            let stub_off = page.offset + page.next_slot as u64;
            let site_b = encode_arm64_b(site_off, stub_off)?;
            let back_b = encode_arm64_b(stub_off + 8 * 4, ret_off)?;
            let fmov_in = (if sf { 0x9e67_0010u32 } else { 0x1e27_0010u32 }) | (rn << 5);
            let words: [u32; 9] = [
                0xd100_43ff,       // sub sp, sp, #16
                0x3d80_03f0,       // str q16, [sp]
                fmov_in,           // fmov d16/s16, xN/wN
                0x0e20_5a10,       // cnt v16.8b, v16.8b
                0x0e31_ba10,       // addv b16, v16.8b
                0x1e26_0200 | rd,  // fmov wD, s16
                0x3dc0_03f0,       // ldr q16, [sp]
                0x9100_43ff,       // add sp, sp, #16
                back_b,            // b ret
            ];
            let slot = page.next_slot;
            for (i, w) in words.iter().enumerate() {
                page.bytes[slot + i * 4..slot + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
            }
            page.next_slot += stub_bytes;
            self.rewritten_sites += 1;
            return Some((site_b, stub_off));
        }
        if is_abs {
            // ABS <d>, <n> lowers to cmp <rn>, #0; csneg <rd>, <rn>, <rn>, pl (preserving NZCV).
            let stub_words = 11usize;
            let stub_bytes = stub_words * 4;
            let ret_off = site_off.checked_add(4)?;
            let mut page_idx = self.pages.iter().position(|p| {
                p.next_slot + stub_bytes <= p.bytes.len()
                    && (p.offset + p.next_slot as u64).abs_diff(site_off)
                        <= FAST_SVC_MAX_BRANCH_DIST
            });
            if page_idx.is_none() && self.pages.len() < self.max_pages {
                page_idx = self.alloc_stub_page_near(site_off, &[0x40_0000, 0x10_0000, 0x4_0000, 0x1_0000, PAGE]);
            }
            let page = &mut self.pages[page_idx?];
            let stub_off = page.offset + page.next_slot as u64;
            let site_b = encode_arm64_b(site_off, stub_off)?;
            let back_b = encode_arm64_b(stub_off + 10 * 4, ret_off)?;
            let mut t1 = 16u32;
            for r in [16u32, 17, 15, 14] {
                if r != rd && r != rn {
                    t1 = r;
                    break;
                }
            }
            let cmp0 = (if sf { 0xf100_001fu32 } else { 0x7100_001fu32 }) | (rn << 5);
            let csneg = (if sf { 0xda80_0400u32 } else { 0x5a80_0400u32 })
                | (rn << 16)
                | (5u32 << 12) // PL (N == 0, >= 0)
                | (rn << 5)
                | rd;
            let words: [u32; 11] = [
                0xd100_43ff,        // sub sp, sp, #16
                0xf900_03e0 | t1,   // str x<t1>, [sp]
                0xd53b_4200 | t1,   // mrs x<t1>, nzcv
                0xf900_07e0 | t1,   // str x<t1>, [sp, #8]
                cmp0,               // cmp <rn>, #0
                csneg,              // csneg <rd>, <rn>, <rn>, pl
                0xf940_07e0 | t1,   // ldr x<t1>, [sp, #8]
                0xd51b_4200 | t1,   // msr nzcv, x<t1>
                0xf940_03e0 | t1,   // ldr x<t1>, [sp]
                0x9100_43ff,        // add sp, sp, #16
                back_b,             // b ret
            ];
            let slot = page.next_slot;
            for (i, w) in words.iter().enumerate() {
                page.bytes[slot + i * 4..slot + (i + 1) * 4].copy_from_slice(&w.to_le_bytes());
            }
            page.next_slot += stub_bytes;
            self.rewritten_sites += 1;
            return Some((site_b, stub_off));
        }
        let (op, rm_opt, imm8_opt) = if is_reg {
            let rm = (insn >> 16) & 31;
            if rm == 31 {
                return None;
            }
            ((insn >> 10) & 3, Some(rm), None)
        } else {
            ((insn >> 18) & 3, None, Some((insn >> 10) & 0xff))
        };
        let cond: u32 = match op {
            0 => 12, // SMAX -> GT
            1 => 8,  // UMAX -> HI
            2 => 11, // SMIN -> LT
            _ => 3,  // UMIN -> LO
        };
        let stub_words: usize = if is_reg { 11 } else { 13 };
        let stub_bytes = stub_words * 4;
        let ret_off = site_off.checked_add(4)?;
        let mut page_idx = self.pages.iter().position(|p| {
            p.next_slot + stub_bytes <= p.bytes.len()
                && (p.offset + p.next_slot as u64).abs_diff(site_off) <= FAST_SVC_MAX_BRANCH_DIST
        });
        if page_idx.is_none() && self.pages.len() < self.max_pages {
            page_idx = self.alloc_stub_page_near(site_off, &[0x40_0000, 0x10_0000, 0x4_0000, 0x1_0000, PAGE]);
        }
        let page = &mut self.pages[page_idx?];
        let stub_off = page.offset + page.next_slot as u64;
        let site_b = encode_arm64_b(site_off, stub_off)?;
        let back_b = encode_arm64_b(stub_off + ((stub_words - 1) * 4) as u64, ret_off)?;
        let slot = page.next_slot;
        let mut emit = |idx: usize, w: u32| {
            let off = slot + idx * 4;
            page.bytes[off..off + 4].copy_from_slice(&w.to_le_bytes());
        };
        let pick_scratch = |used: &[u32]| -> u32 {
            for r in [16u32, 17, 15, 14, 13, 12] {
                if !used.contains(&r) {
                    return r;
                }
            }
            16
        };
        let cmp_base = if sf { 0xeb00_001fu32 } else { 0x6b00_001fu32 };
        let csel_base = if sf { 0x9a80_0000u32 } else { 0x1a80_0000u32 };
        if let Some(rm) = rm_opt {
            let t1 = pick_scratch(&[rd, rn, rm]);
            emit(0, 0xd100_43ff); // sub sp, sp, #16
            emit(1, 0xf900_03e0 | t1); // str x<t1>, [sp]
            emit(2, 0xd53b_4200 | t1); // mrs x<t1>, nzcv
            emit(3, 0xf900_07e0 | t1); // str x<t1>, [sp, #8]
            emit(4, cmp_base | (rm << 16) | (rn << 5)); // cmp <rn>, <rm>
            emit(5, csel_base | (rm << 16) | (cond << 12) | (rn << 5) | rd); // csel <rd>, <rn>, <rm>, <cond>
            emit(6, 0xf940_07e0 | t1); // ldr x<t1>, [sp, #8]
            emit(7, 0xd51b_4200 | t1); // msr nzcv, x<t1>
            emit(8, 0xf940_03e0 | t1); // ldr x<t1>, [sp]
            emit(9, 0x9100_43ff); // add sp, sp, #16
            emit(10, back_b);
        } else {
            let imm8 = imm8_opt?;
            let t1 = pick_scratch(&[rd, rn]);
            let t2 = pick_scratch(&[rd, rn, t1]);
            let is_signed = op == 0 || op == 2;
            let mov_imm = if is_signed && (imm8 as i8) < 0 {
                let sv = (imm8 as i8) as i64;
                let inv = (!sv as u64) & 0xffff;
                0x9280_0000u32 | ((inv as u32) << 5) | t2 // movn x<t2>, #(~sv)
            } else {
                0xd280_0000u32 | (imm8 << 5) | t2 // movz x<t2>, #imm8
            };
            emit(0, 0xd100_83ff); // sub sp, sp, #32
            emit(1, 0xa900_03e0 | (t2 << 10) | t1); // stp x<t1>, x<t2>, [sp]
            emit(2, 0xd53b_4200 | t1); // mrs x<t1>, nzcv
            emit(3, 0xf900_0be0 | t1); // str x<t1>, [sp, #16]
            emit(4, mov_imm);
            emit(5, cmp_base | (t2 << 16) | (rn << 5)); // cmp <rn>, <t2>
            emit(6, csel_base | (t2 << 16) | (cond << 12) | (rn << 5) | rd); // csel <rd>, <rn>, <t2>, <cond>
            emit(7, 0xf940_0be0 | t1); // ldr x<t1>, [sp, #16]
            emit(8, 0xd51b_4200 | t1); // msr nzcv, x<t1>
            emit(9, 0xa940_03e0 | (t2 << 10) | t1); // ldp x<t1>, x<t2>, [sp]
            emit(10, 0x9100_83ff); // add sp, sp, #32
            emit(11, 0xd503_201f); // nop (align back_b slot 12)
            emit(12, back_b);
        }
        page.next_slot += stub_bytes;
        self.rewritten_sites += 1;
        Some((site_b, stub_off))
    }
}
fn valid_cache_soname(name: &str) -> bool {
    name.starts_with("lib")
        && name.ends_with(".so")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.'))
}
fn literal_target(pc: u64, word: u32) -> Option<u64> {
    // Load-register literal encodings; V=1, opc=3 is reserved.
    if word & 0x3b00_0000 != 0x1800_0000 || word & 0xc400_0000 == 0xc400_0000 {
        return None;
    }
    let displacement = ((((word >> 5) & 0x7ffff) as i32) << 13 >> 11) as i64;
    pc.checked_add_signed(displacement)
}
fn initial_image_queue(
    dyld: u64,
    images: impl IntoIterator<Item = u64>,
    full: bool,
) -> VecDeque<(u64, usize)> {
    let mut queue = VecDeque::from([(dyld, 0)]);
    if full {
        queue.extend(images.into_iter().map(|address| (address, 0)));
    }
    queue
}
pub fn audit_full(primary: &Path) -> Result<Value> {
    let c = cache::load(primary)?;
    if !matches!(c.platform, 2 | 4) || c.os_version < 27 << 16 {
        return Err("expected iOS/watchOS 27+ device cache".into());
    }
    let mut failures = Vec::new();
    let mut code_sections = 0usize;
    let mut code_bytes = 0u64;
    let mut svc_count = 0u64;
    let mut pac_rewritable = 0u64;
    let mut pac_retained = 0u64;
    let mut pac_classes: BTreeMap<&str, u64> = BTreeMap::new();
    let mut pac_samples: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    let mut retained_sites = Vec::new();
    let mut literal_targets = BTreeMap::new();
    for image in &c.images {
        match cache::image(&c, image.address) {
            Ok(meta) => {
                for section in meta.sections {
                    if section.flags & 0x80000400 != 0 {
                        code_sections += 1;
                        code_bytes += section.size;
                        if section.size != 0 {
                            match cache::location(&c, section.address, section.size) {
                                Ok((_, mapping, _)) if mapping.max_protection & 4 != 0 => {
                                    if section.size % 4 != 0 || section.address % 4 != 0 {
                                        failures
                                            .push(j!({"path":image.path,"section":section.name,
                                            "error":"unaligned code section"}));
                                        continue;
                                    }
                                    let mut offset = 0u64;
                                    while offset < section.size {
                                        let len = (section.size - offset).min(1024 * 1024) as usize;
                                        let bytes = cache::vm(&c, section.address + offset, len)?;
                                        for (index, word) in bytes.as_chunks::<4>().0.iter().enumerate() {
                                            let word = u32::from_le_bytes(*word);
                                            let pc = section.address + offset + index as u64 * 4;
                                            // AArch64 LDR literal forms: imm19 is signed and scaled by four.
                                            // This identifies referenced words, not complete literal pools.
                                            if let Some(target) = literal_target(pc, word) {
                                                literal_targets.entry(target & !3).or_insert(pc);
                                            }
                                            if word == 0xd4001001 {
                                                svc_count += 1;
                                            }
                                            if pacstrip::may_contain_pac(word) {
                                                let (replacement, class) =
                                                    pacstrip::rewrite_word(word);
                                                if let Some(class) = class {
                                                    *pac_classes.entry(class).or_default() += 1;
                                                    let samples =
                                                        pac_samples.entry(class).or_default();
                                                    if samples.len() < 3 {
                                                        samples.push(j!({"image":image.path,"section":section.name,
                                                            "address":format!("{:#x}",section.address + offset + index as u64 * 4),
                                                            "word":format!("{word:#010x}")}));
                                                    }
                                                    if replacement.is_some()
                                                        && (!matches!(class, "LDRAA" | "LDRAB")
                                                            || pacstrip::ldra_whitelisted(
                                                                &image.path,
                                                            ))
                                                    {
                                                        pac_rewritable += 1;
                                                    } else {
                                                        pac_retained += 1;
                                                        if retained_sites.len() < 100 {
                                                            retained_sites.push(j!({"image":image.path,"section":section.name,
                                                                "address":format!("{:#x}",section.address + offset + index as u64 * 4),
                                                                "word":format!("{word:#010x}"),"class":class}));
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        offset += len as u64;
                                    }
                                }
                                Ok(_) => failures
                                    .push(j!({"path":image.path,"section":section.name,
                                    "error":"code section is not in an executable mapping"})),
                                Err(error) => failures
                                    .push(j!({"path":image.path,"section":section.name,
                                    "error":error})),
                            }
                        }
                    }
                }
            }
            Err(error) => failures.push(j!({"path": image.path, "error": error})),
        }
    }
    let mut literal_pac_overlaps = Vec::new();
    for (&target, &source) in &literal_targets {
        if let Ok(bytes) = cache::vm(&c, target, 4) {
            let word = u32::from_le_bytes(bytes[..4].try_into().unwrap());
            if let (_, Some(class)) = pacstrip::rewrite_word(word) {
                literal_pac_overlaps.push(
                    j!({"address":format!("{target:#x}"),"source":format!("{source:#x}"),
                    "word":format!("{word:#010x}"),"class":class}),
                );
            }
        }
    }
    Ok(j!({"primaryUUID":c.files[0].uuid,"images":c.images.len(),
        "codeSections":code_sections,"codeBytes":code_bytes,"svcInstructions":svc_count,
        "pacRewritableCandidates":pac_rewritable,"pacRetainedCandidates":pac_retained,
        "pacCandidateClasses":pac_classes,"pacCandidateSamples":pac_samples,"retainedSites":retained_sites,
        "literalTargetCandidates":literal_targets.len(),"literalTargetPacOverlaps":literal_pac_overlaps,
        "failures":failures}))
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Range {
    address: u64,
    offset: u64,
    size: u64,
    path: PathBuf,
    file_offset: u64,
    protection: u32,
    initial_protection: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_offset: Option<u64>,
    #[serde(default)]
    original_sha256: String,
    #[serde(default)]
    packed_sha256: String,
}
fn num(v: &Value) -> Result<u64> {
    if let Some(n) = v.as_u64() {
        Ok(n)
    } else {
        let s = v.as_str().ok_or("expected integer or hex string")?;
        if let Some(s) = s.strip_prefix("0x") {
            u64::from_str_radix(s, 16).map_err(|e| e.to_string())
        } else {
            s.parse::<u64>().map_err(|e| e.to_string())
        }
    }
}
fn round(a: u64) -> u64 {
    (a + PAGE - 1) & !(PAGE - 1)
}
fn merge(c: &CacheSet, spans: &[(u64, u64)], lazy: bool) -> Result<Vec<Range>> {
    let mut spans = spans.to_vec();
    spans.sort();
    let mut result: Vec<Range> = vec![];
    for (a, e) in spans {
        if e <= a || a % PAGE != 0 || e % PAGE != 0 {
            return Err("unaligned/empty cache selection".into());
        }
        let (f, m, o) = cache::location(c, a, e - a)?;
        let prot = m.max_protection;
        if prot & 6 == 6 {
            return Err("writable executable cache range".into());
        }
        if lazy && prot & 4 == 0 {
            continue;
        }
        if let Some(prev) = result.last_mut() {
            if a <= prev.address + prev.size {
                if prev.path == f.path
                    && prev.protection == prot
                    && prev.file_offset + a - prev.address == o
                {
                    prev.size = (prev.address + prev.size).max(e) - prev.address;
                    continue;
                } else if a < prev.address + prev.size {
                    return Err("conflicting cache ranges".into());
                }
            }
        }
        result.push(Range {
            address: a,
            offset: a - c.preferred_base,
            size: e - a,
            path: f.path.clone(),
            file_offset: o,
            protection: prot,
            initial_protection: m.protection,
            data_offset: None,
            original_sha256: String::new(),
            packed_sha256: String::new(),
        })
    }
    Ok(result)
}
fn coalesce(c: &CacheSet, mut ranges: Vec<Range>, maximum: usize) -> Result<Vec<Range>> {
    if ranges.len() <= maximum {
        return Ok(ranges);
    }
    let mut candidates = vec![];
    for (i, pair) in ranges.windows(2).enumerate() {
        let (l, r) = (&pair[0], &pair[1]);
        if l.protection != 5
            || r.protection != 5
            || r.address < l.address + l.size
            || l.path != r.path
            || l.file_offset + r.address - l.address != r.file_offset
        {
            continue;
        }
        if let Ok((f, m, o)) = cache::location(c, l.address, r.address + r.size - l.address) {
            if f.path == l.path && m.max_protection == 5 && o == l.file_offset {
                candidates.push((r.address - l.address - l.size, i))
            }
        }
    }
    let needed = ranges.len() - maximum;
    if candidates.len() < needed {
        return Err("cannot fit program headers within RX mappings".into());
    }
    candidates.sort();
    let joined = candidates[..needed]
        .iter()
        .map(|(_, i)| *i)
        .collect::<BTreeSet<_>>();
    let mut result: Vec<Range> = vec![];
    for (i, r) in ranges.drain(..).enumerate() {
        if i > 0 && joined.contains(&(i - 1)) {
            let p = result.last_mut().unwrap();
            p.size = r.address + r.size - p.address
        } else {
            result.push(r)
        }
    }
    Ok(result)
}
fn branch(pc: u64, w: u32) -> Option<u64> {
    if w & 0x7c000000 != 0x14000000 {
        return None;
    }
    let delta = (((w & 0x3ffffff) << 6) as i32 >> 6) as i64 * 4;
    pc.checked_add_signed(delta)
}
fn stubs(c: &CacheSet, instructions: &[(u64, u64)]) -> Result<Vec<(u64, u64)>> {
    let mut images = c.images.iter().collect::<Vec<_>>();
    images.sort_by_key(|i| i.address);
    let mut regions = vec![];
    let mut full_text_spans = vec![];
    for (idx, img) in images.iter().enumerate() {
        if let Some(shard) = img
            .path
            .strip_prefix("/usr/lib/objc/libobjcMsgSend")
            .and_then(|s| s.strip_suffix(".dylib"))
        {
            if shard.bytes().all(|b| b.is_ascii_digit()) {
                let start = img.address & !(PAGE - 1);
                let next_addr = images
                    .get(idx + 1)
                    .map(|n| n.address)
                    .unwrap_or(u64::MAX);
                if next_addr > img.address {
                    regions.push((img.address, next_addr));
                }
                // On iOS 27+, each `libobjcMsgSend*.dylib` Mach-O `__TEXT` load command
                // covers only ~4 KiB while dyld_shared_cache_builder places the full
                // ~4 MiB `objc_msgSend$` stub island immediately after it (up to the
                // next image or the end of the containing executable subcache mapping).
                // Include the entire executable stub island so indirect `BLR` calls
                // (e.g. from SpringBoard / assistivetouchd / configd) never fault on
                // unmapped shard pages.
                let next_rounded = next_addr
                    .checked_add(PAGE - 1)
                    .map(|v| v & !(PAGE - 1))
                    .unwrap_or(u64::MAX);
                for f in &c.files {
                    for m in &f.mappings {
                        if (m.protection & 4) == 0 || m.size == 0 {
                            continue;
                        }
                        let m_end = m.address.saturating_add(m.size);
                        if start >= m.address && start < m_end {
                            let island_end = next_rounded.min(m_end);
                            if island_end > start {
                                full_text_spans.push((start, island_end));
                            }
                            break;
                        }
                    }
                }
            }
        }
    }
    if !full_text_spans.is_empty() {
        return Ok(full_text_spans);
    }
    let page = |a| -> Option<u64> {
        if regions.iter().any(|&(s, e)| s <= a && a < e) {
            let p = a & !(PAGE - 1);
            cache::location(c, p, PAGE).ok().map(|_| p)
        } else {
            None
        }
    };
    let mut pages = BTreeSet::new();
    let mut todo = instructions.to_vec();
    while let Some((a, n)) = todo.pop() {
        let b = cache::vm(c, a, n as usize)?;
        for (i, w) in b.as_chunks::<4>().0.iter().enumerate() {
            if let Some(p) =
                branch(a + i as u64 * 4, u32::from_le_bytes(*w)).and_then(page)
            {
                if pages.insert(p) {
                    todo.push((p, PAGE))
                }
            }
        }
    }
    Ok(pages.into_iter().map(|a| (a, a + PAGE)).collect())
}
fn selectors(c: &CacheSet) -> Result<Vec<(u64, u64)>> {
    let base = c.preferred_base;
    let h = cache::vm(c, base, 480)?;
    let opts = cache::u64le(&h, 464)?;
    let n = cache::u64le(&h, 472)?;
    if n < 48 {
        return Err("missing ObjC optimization header".into());
    }
    let b = cache::vm(c, base + opts, 48)?;
    if !(1..=4).contains(&cache::u32le(&b, 0)?) {
        return Err("unsupported ObjC optimization version".into());
    }
    let mut spans = vec![(base + opts, n)];
    let mut names: BTreeMap<u64, (u64, u64, u64)> = BTreeMap::new();
    for field in [24, 32, 40] {
        let o = cache::u64le(&b, field)?;
        if o == 0 {
            continue;
        }
        let table = base + o;
        let t = cache::vm(c, table, 20)?;
        let (cap, occ, shift, mask) = (
            cache::u32le(&t, 4)? as u64,
            cache::u32le(&t, 8)? as u64,
            cache::u32le(&t, 12)? as u64,
            cache::u32le(&t, 16)? as u64,
        );
        if cache::u32le(&t, 0)? != 0
            || cap == 0
            || cap > 1 << 24
            || !cap.is_power_of_two()
            || occ > cap
            || shift > 64
            || mask >= 1 << 24
            || mask & (mask + 1) != 0
        {
            return Err("invalid ObjC string hash table".into());
        }
        let start = 32 + 256 * 4 + mask + 1 + cap;
        let mut size = start + cap * 4;
        let offsets = cache::vm(c, table + start, (cap * 4) as usize)?;
        if field != 24 {
            let o = size + cap * 8;
            let count = cache::u32le(&cache::vm(c, table + o, 4)?, 0)? as u64;
            if count > 1 << 24 {
                return Err("invalid duplicate object count".into());
            }
            size = o + 4 + count * 8
        }
        cache::location(c, table, size)?;
        spans.push((table, size));
        for w in offsets.as_chunks::<4>().0 {
            let rel = i32::from_le_bytes(*w);
            if rel == 0 {
                continue;
            }
            let a = table
                .checked_add_signed(rel as i64)
                .ok_or("selector offset overflow")?;
            let (_, m, _) = cache::location(c, a, 1)?;
            if m.protection & 1 == 0 || m.protection & 4 != 0 {
                return Err("selector name outside data".into());
            }
            names
                .entry(m.address)
                .and_modify(|v| {
                    v.0 = v.0.min(a);
                    v.1 = v.1.max(a)
                })
                .or_insert((a, a, m.address + m.size));
        }
    }
    for (field, size) in [(8, 24u64), (16, 8)] {
        let o = cache::u64le(&b, field)?;
        if o == 0 {
            continue;
        }
        let a = base + o;
        let h = cache::vm(c, a, 8)?;
        let count = cache::u32le(&h, 0)? as u64;
        if count > c.images.len() as u64 || cache::u32le(&h, 4)? as u64 != size {
            return Err("invalid ObjC header info".into());
        }
        let len = 8 + count * size;
        let data = cache::vm(c, a, len as usize)?;
        spans.push((a, len));
        if field == 8 {
            for i in 0..count {
                let slot = 8 + i * size + 8;
                let rel = cache::u64le(&data, slot as usize)? as i64;
                if rel != 0 {
                    let target = (a + slot)
                        .checked_add_signed(rel)
                        .ok_or("ObjC header info overflow")?;
                    cache::location(c, target, 8)?;
                    spans.push((target, 8));
                }
            }
        }
    }
    for (_, (first, last, end)) in names {
        let tail = cache::vm(c, last, (end - last).min(65536) as usize)?;
        let n = tail
            .iter()
            .position(|v| *v == 0)
            .ok_or("unterminated selector string")?;
        spans.push((first, last + n as u64 + 1 - first))
    }
    Ok(spans
        .into_iter()
        .map(|(a, n)| (a & !(PAGE - 1), round(a + n)))
        .collect())
}
fn deferred(s: &str) -> bool {
    matches!(s, "__LINKEDIT" | "__OBJC_RO" | "__OBJC_RW")
}
fn elf_verify(
    path: &Path,
    ranges: &[Range],
    start: u64,
    span: u64,
    blob: u64,
    max: Option<u64>,
) -> Result<()> {
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let mut h = [0; 64];
    f.read_exact(&mut h).map_err(|e| e.to_string())?;
    if &h[..6] != b"\x7fELF\x02\x01"
        || u16::from_le_bytes(h[16..18].try_into().unwrap()) != 3
        || u16::from_le_bytes(h[18..20].try_into().unwrap()) != 183
    {
        return Err("expected ARM64 ELF shared library".into());
    }
    let off = cache::u64le(&h, 32)?;
    let count = u16::from_le_bytes(h[56..58].try_into().unwrap()) as usize;
    if u16::from_le_bytes(h[54..56].try_into().unwrap()) != 56
        || !(1..=2048).contains(&count)
        || max.is_some_and(|m| off + count as u64 * 56 > m)
    {
        return Err("invalid/excessive program header table".into());
    }
    let mut table = vec![0; count * 56];
    f.seek(SeekFrom::Start(off))
        .and_then(|_| f.read_exact(&mut table))
        .map_err(|e| e.to_string())?;
    let mut loads = vec![];
    for b in table.as_chunks::<56>().0 {
        if cache::u32le(b, 0)? != 1 {
            continue;
        }
        let flags = cache::u32le(b, 4)?;
        let (fo, va, fs, ms, align) = (
            cache::u64le(b, 8)?,
            cache::u64le(b, 16)?,
            cache::u64le(b, 32)?,
            cache::u64le(b, 40)?,
            cache::u64le(b, 48)?,
        );
        if flags & 3 == 3 || fs > ms || align == 0 || fo % align != va % align {
            return Err("invalid ELF load".into());
        }
        loads.push((flags, fo, va, fs, ms))
    }
    if loads.iter().map(|p| p.2 + p.4).max().unwrap_or(0) < start + span {
        return Err("ELF does not reserve cache span".into());
    }
    use sha2::{Digest, Sha256};
    let mut block = vec![0; 8 * 1024 * 1024];
    let mut covered_by_load: std::collections::BTreeMap<usize, u64> =
        std::collections::BTreeMap::new();
    for r in ranges {
        let (prot, address) = if let Some(o) = r.data_offset {
            (4, blob + o)
        } else {
            (
                (if r.protection & 1 != 0 { 4 } else { 0 })
                    | (if r.protection & 2 != 0 { 2 } else { 0 })
                    | (if r.protection & 4 != 0 { 1 } else { 0 }),
                start + r.offset,
            )
        };
        let found = loads
            .iter()
            .enumerate()
            .filter(|(_, p)| {
                p.0 == prot
                    && p.2 <= address
                    && address + r.size <= p.2 + p.3
                    && (r.data_offset.is_some() || p.3 == p.4)
            })
            .collect::<Vec<_>>();
        if found.len() != 1 {
            return Err("linked cache mapping differs from plan".into());
        }
        let (load_idx, p) = found[0];
        if r.data_offset.is_none() {
            *covered_by_load.entry(load_idx).or_insert(0) += r.size;
        }
        f.seek(SeekFrom::Start(p.1 + address - p.2))
            .map_err(|e| e.to_string())?;
        let mut h = Sha256::new();
        let mut left = r.size;
        while left > 0 {
            let n = left.min(block.len() as u64) as usize;
            f.read_exact(&mut block[..n]).map_err(|e| e.to_string())?;
            h.update(&block[..n]);
            left -= n as u64
        }
        if format!("{:x}", h.finalize()) != r.packed_sha256 {
            return Err("linked cache bytes changed".into());
        }
    }
    // Every cache-region PT_LOAD (excluding the 16 KiB NOBITS reserve tail) must be
    // 100% accounted for by the planned non-data ranges (allows contiguous same-perm
    // coalescing without permitting stray unrequested bytes).
    for (idx, p) in loads.iter().enumerate() {
        if p.2 >= start && p.3 > 0 && covered_by_load.get(&idx).copied().unwrap_or(0) != p.3 {
            return Err("linked cache mapping differs from plan".into());
        }
    }
    Ok(())
}

pub fn verify_relinked_cache(library: &Path, manifest: &Path, llvm_nm: &Path) -> Result<Value> {
    let plan = json(manifest)?;
    let ranges: Vec<Range> =
        serde_json::from_value(plan["ranges"].clone()).map_err(|e| e.to_string())?;
    let span = plan["regionSize"]
        .as_u64()
        .ok_or("missing cache region size")?;
    let symbols = run(Command::new(llvm_nm)
        .args(["-D", "--defined-only"])
        .arg(library))?;
    let symbol = |name: &str| -> Result<u64> {
        symbols
            .lines()
            .find_map(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                if fields.last() == Some(&name) {
                    fields
                        .first()
                        .and_then(|value| u64::from_str_radix(value, 16).ok())
                } else {
                    None
                }
            })
            .ok_or_else(|| format!("missing cache symbol {name}"))
    };
    let start = symbol("hm_ios_cache_base")?;
    let blob = symbol("hm_ios_cache_data")?;
    elf_verify(library, &ranges, start, span, blob, None)?;
    Ok(
        j!({"verified":true,"ranges":ranges.len(),"cacheBase":format!("{start:#x}"),
        "primaryUUID":plan["primaryUUID"],"library":library}),
    )
}
pub use super::shared_text_aot::{
    SharedTextLayoutMetadata, SharedTextStubMode, SharedTextTlsSource,
};

/// Options controlling AOT Shared-`__TEXT` rewriting during `pack-cache`.
#[derive(Debug, Clone)]
pub struct SharedTextPackOptions {
    pub tls_source: SharedTextTlsSource,
    pub stub_mode: SharedTextStubMode,
}

impl Default for SharedTextPackOptions {
    fn default() -> Self {
        Self {
            tls_source: SharedTextTlsSource::X18Offset(
                super::shared_text_aot::DEFAULT_OHOS_X18_DATA_DELTA_OFFSET,
            ),
            stub_mode: SharedTextStubMode::SafeSpill,
        }
    }
}

/// Build the multi-segment Shared-TEXT vs Private-DATA domain layout for a
/// `dyld_shared_cache` by classifying all subcache mappings and per-16 KiB
/// `__DATA_CONST` / `__AUTH_CONST` slide-info rebase targets.
pub fn build_shared_text_domain_layout(
    c: &CacheSet,
) -> Result<super::shared_text_aot::SharedTextDomainLayout> {
    use super::shared_text_aot::{
        CacheSegmentKind, CacheSegmentSpan, SharedTextDomainLayout,
    };

    let mut segments: Vec<CacheSegmentSpan> = Vec::new();
    let mut data_const_rebases: Vec<(u64, u64)> = Vec::new();

    for f in &c.files {
        for m in &f.mappings {
            if m.size == 0 {
                continue;
            }
            let kind = CacheSegmentKind::from_mapping_flags(m.max_protection, m.flags);
            segments.push(CacheSegmentSpan {
                start: m.address,
                end: m.address + m.size,
                kind,
            });
            if kind.is_const_data() && m.slide_info_size > 0 {
                let _ = slide::walk_selected(f, m, c.preferred_base, None, |r| {
                    if r.target_offset < c.region_size {
                        data_const_rebases.push((
                            c.preferred_base + r.location_offset,
                            c.preferred_base + r.target_offset,
                        ));
                    }
                    Ok(())
                });
            }
        }
    }

    Ok(SharedTextDomainLayout::build_from_segments(
        c.preferred_base,
        &segments,
        &data_const_rebases,
        PAGE,
    ))
}

pub fn pack(
    primary: &Path,
    out: &Path,
    clang: &Path,
    config: Option<&Path>,
    full: bool,
    pac_mode: pacstrip::PacMode,
    soname: &str,
) -> Result<Value> {
    pack_with_shared_text(primary, out, clang, config, full, pac_mode, soname, None)
}

pub fn pack_with_shared_text(
    primary: &Path,
    out: &Path,
    clang: &Path,
    config: Option<&Path>,
    full: bool,
    pac_mode: pacstrip::PacMode,
    soname: &str,
    shared_text: Option<&SharedTextPackOptions>,
) -> Result<Value> {
    if !valid_cache_soname(soname) {
        return Err("invalid cache library SONAME".into());
    }
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let out = out.canonicalize().map_err(|e| e.to_string())?;
    let c = cache::load(primary)?;
    if !matches!(c.platform, 2 | 4) || c.os_version < 27 << 16 {
        return Err("expected iOS/watchOS 27+ device cache".into());
    }
    let demand = if let Some(p) = config {
        json(p)?
    } else {
        j!({})
    };
    if config.is_some() && demand["primaryUUID"] != c.files[0].uuid {
        return Err("cache demand UUID mismatch".into());
    }
    let yes = |k: &str| demand[k] == true;
    let lazy = yes("lazyData");
    let mut images = vec![];
    let mut spans = vec![];
    let mut code: Vec<(u64, u64, Option<String>)> = vec![];
    let mut allsegs = vec![];
    let mut queue = initial_image_queue(
        c.dyld_header_address,
        c.images.iter().map(|image| image.address),
        full,
    );
    let mut selected = BTreeSet::new();
    let mut explicit = BTreeSet::new();
    // Full mappings alone are not sufficient: the instruction conversion
    // below is driven by image code sections, not by the mapped ranges.
    let depth = if yes("dependencies") {
        usize::MAX
    } else {
        demand["dependencyDepth"].as_u64().unwrap_or(0) as usize
    };
    if depth != usize::MAX && depth > 64 {
        return Err("invalid dependency depth".into());
    }
    for p in demand["images"].as_array().into_iter().flatten() {
        let name = p.as_str().ok_or("invalid selected image")?;
        let image = c
            .images
            .iter()
            .find(|i| i.path == name)
            .ok_or_else(|| format!("missing selected image: {name}"))?;
        explicit.insert(name.to_owned());
        queue.push_back((image.address, 0));
    }
    while let Some((a, d)) = queue.pop_front() {
        if !selected.insert(a) {
            continue;
        }
        let meta = cache::image(&c, a)?;
        if a != c.dyld_header_address {
            let name = &c
                .images
                .iter()
                .find(|i| i.address == a)
                .ok_or("missing image header")?
                .path;
            images.push(j!({"path":name,"address":a,"closureDepth":d,"dependencies":meta.dependencies,"reexports":meta.reexports}));
            if d < depth {
                for dep in &meta.dependencies {
                    if let Some(i) = c.images.iter().find(|i| i.path == *dep) {
                        queue.push_back((i.address, d + 1))
                    }
                }
            }
            if yes("reexports") {
                for dep in &meta.reexports {
                    if let Some(i) = c.images.iter().find(|i| i.path == *dep) {
                        queue.push_back((i.address, d + 1))
                    }
                }
            }
        }
        if let Some((a, n)) = meta.exports {
            spans.push((a & !(PAGE - 1), round(a + n as u64)))
        }
        let image_path = c
            .images
            .iter()
            .find(|i| i.address == a)
            .map(|i| i.path.clone());
        for s in &meta.sections {
            if s.flags & 0x80000400 != 0 {
                code.push((s.address, s.size, image_path.clone()))
            }
        }
        allsegs.extend(meta.segments);
    }
    if full {
        for f in &c.files {
            for m in &f.mappings {
                spans.push((m.address, m.address + m.size))
            }
        }
    } else {
        for m in &c.files[0].mappings {
            spans.push((m.address, m.address + m.size))
        }
        for f in c.files.iter().skip(1) {
            for m in &f.mappings {
                if m.file_offset == 0 && m.size >= PAGE {
                    spans.push((m.address, m.address + PAGE))
                }
            }
        }
        for s in &allsegs {
            if !deferred(&s.name) {
                spans.push((s.address & !(PAGE - 1), round(s.address + s.size)))
            }
        }
    }
    if yes("stubs") {
        for f in &c.files {
            for m in &f.mappings {
                if m.flags & 8 != 0 {
                    spans.push((m.address, m.address + m.size));
                    let skip = if m.file_offset == 0 { PAGE } else { 0 };
                    if m.size > skip {
                        code.push((m.address + skip, m.size - skip, None))
                    }
                }
            }
        }
    }
    for p in demand["pages"].as_array().into_iter().flatten() {
        let p = num(p)?;
        if p % PAGE != 0 || p + PAGE > c.region_size {
            return Err("invalid demand page".into());
        }
        spans.push((c.preferred_base + p, c.preferred_base + p + PAGE));
    }
    for r in demand["ranges"].as_array().into_iter().flatten() {
        let (a, b) = (num(&r[0])?, num(&r[1])?);
        if a >= b || a % PAGE != 0 || b % PAGE != 0 || b > c.region_size {
            return Err("invalid demand range".into());
        }
        spans.push((c.preferred_base + a, c.preferred_base + b));
    }
    if yes("objcSelectors") {
        let plain_code: Vec<(u64, u64)> = code.iter().map(|&(a, n, _)| (a, n)).collect();
        spans.extend(stubs(&c, &plain_code)?);
        if !lazy {
            spans.extend(selectors(&c)?);
        }
    }
    if !lazy && (yes("headers") || yes("tlv")) {
        for i in &c.images {
            let meta = cache::image(&c, i.address)?;
            if yes("headers") {
                let n = cache::u32le(&cache::vm(&c, i.address, 32)?, 20)? as u64 + 32;
                spans.push((i.address & !(PAGE - 1), round(i.address + n)))
            }
            if yes("tlv") {
                for s in meta.sections {
                    if s.flags & 0xff == 0x13 && s.size > 0 {
                        if s.size % 24 != 0 || s.address % 8 != 0 {
                            return Err("invalid thread variable section".into());
                        }
                        spans.push((s.address & !(PAGE - 1), round(s.address + s.size)))
                    }
                }
            }
        }
    }
    let mut ranges = merge(&c, &spans, lazy)?;
    let limit = demand["maxProgramHeaderBytes"].as_u64();
    // The streaming ELF writer emits up to 7 non-range program headers
    // (metadata, dynamic, data, GNU stack, GNU relro, note, reserve) vs. 4 for the
    // clang/ld.lld linker script; reserve accordingly so the table fits the limit.
    let pure_rust_writer = clang.as_os_str().is_empty()
        || clang == Path::new("pure-rust")
        || !clang.is_file();
    let fixed_headers: u64 = if pure_rust_writer { 11 } else { 8 };
    if let Some(n) = limit {
        if !(4096..=65536).contains(&n) {
            return Err("invalid ELF program-header limit".into());
        }
        let max_ranges = ((n - 64) / 56 - fixed_headers) as usize;
        // Reserve PHDR slots for fast_svc + FEAT_CSSC trampoline stub pages (and
        // ~60-80 Shared-TEXT ADRP stub chunks while staying within HarmonyOS's
        // strict 16 KiB ELF program-header table limit).
        let stub_page_headroom: usize = if shared_text.is_some() { 120 } else { 48 };
        let target_ranges = max_ranges.saturating_sub(stub_page_headroom).max(140);
        ranges = match coalesce(&c, ranges.clone(), target_ranges) {
            Ok(r) => r,
            Err(_) => coalesce(&c, ranges, max_ranges)?,
        };
    }
    let mut ordered = c.images.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|i| i.address);
    let mut audited = BTreeSet::new();
    for r in &ranges {
        if r.protection & 4 == 0 {
            continue;
        }
        let first = ordered
            .partition_point(|i| i.address <= r.address)
            .saturating_sub(1);
        let last = ordered.partition_point(|i| i.address < r.address + r.size);
        for i in &ordered[first..last] {
            if audited.insert(i.path.clone()) {
                let path = Some(i.path.clone());
                code.extend(
                    cache::image(&c, i.address)?
                        .sections
                        .into_iter()
                        .filter(|s| s.flags & 0x80000400 != 0)
                        .map(|s| (s.address, s.size, path.clone())),
                )
            }
        }
    }
    for f in &c.files {
        for m in &f.mappings {
            if m.flags & 8 != 0 {
                let skip = if m.file_offset == 0 { PAGE } else { 0 };
                if m.size > skip {
                    code.push((m.address + skip, m.size - skip, None))
                }
            }
        }
    }
    code.sort();
    code.dedup();
    let mut data_size = 0;
    for r in &mut ranges {
        if r.protection & 4 == 0 {
            r.data_offset = Some(data_size);
            data_size += r.size;
        }
    }
    let selected = ranges
        .iter()
        .map(|r| r.offset..r.offset + r.size)
        .collect::<Vec<_>>();
    let mut records = vec![];
    let (mut locations, mut authenticated, mut outside) = (0u64, 0u64, 0u64);
    for f in &c.files {
        for m in &f.mappings {
            let summary = slide::walk_selected(f, m, c.preferred_base, Some(&selected), |r| {
                if r.target_offset >= c.region_size {
                    return Err("relocation target outside cache".into());
                }
                outside += !selected.iter().any(|v| v.contains(&r.target_offset)) as u64;
                let mut b = [0; 24];
                b[..8].copy_from_slice(&r.location_offset.to_le_bytes());
                b[8..16].copy_from_slice(&r.target_offset.to_le_bytes());
                b[20] = r.high8;
                if let Some(a) = &r.authentication {
                    b[16..18].copy_from_slice(&a.diversity.to_le_bytes());
                    b[18] = a.key;
                    b[19] = 1 | ((a.address_diversity as u8) << 1);
                }
                records.extend(b);
                Ok(())
            })?;
            locations += summary.locations;
            authenticated += summary.authenticated;
        }
    }
    let summary =
        j!({"locations":locations,"authenticated":authenticated,"targetsOutsideSelection":outside});
    write(&out.join("fixups.bin"), &records)?;
    write_json(
        &out.join("ranges.json"),
        &selected
            .iter()
            .map(|r| [r.start, r.end])
            .collect::<Vec<_>>(),
    )?;
    let mut patches = vec![];
    let mut custom = BTreeMap::new();
    for item in demand["instructionPatches"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let o = num(&item["offset"])?;
        let (e, r) = (num(&item["expected"])?, num(&item["replacement"])?);
        if o % 4 != 0
            || e > u32::MAX as u64
            || r > u32::MAX as u64
            || custom
                .insert(
                    c.preferred_base + o,
                    (e as u32, r as u32, item["reason"].clone()),
                )
                .is_some()
        {
            return Err("invalid/duplicate instruction patch".into());
        }
    }
    let mut used = BTreeSet::new();
    let mut pac_report = pacstrip::PacReport::default();
    let mut breaks = BTreeMap::new();
    for item in demand["breakpoints"].as_array().into_iter().flatten() {
        let o = num(&item["offset"])?;
        let im = if item.get("immediate").is_some() {
            num(&item["immediate"])?
        } else {
            0x484d
        };
        if o % 4 != 0 || im > 65535 {
            return Err("invalid breakpoint".into());
        }
        breaks.insert(c.preferred_base + o, im as u32);
    }
    let exec_range_count = ranges.iter().filter(|r| r.data_offset.is_none()).count();
    let max_fast_svc_pages = {
        let raw = limit
            .map(|m| ((m.saturating_sub(64) / 56) as usize).saturating_sub(exec_range_count + 7))
            .unwrap_or(32);
        if shared_text.is_some() {
            raw.min(16)
        } else {
            raw
        }
    };
    let mut fast_svc_pool = FastSvcStubPool::new(&c, &ranges, max_fast_svc_pages);
    let mut cssc_rewritten: usize = 0;
    let mut cssc_skipped: usize = 0;
    let mut piece_paths: Vec<PathBuf> = Vec::with_capacity(ranges.len() + 4);
    for (i, r) in ranges.iter_mut().enumerate() {
        let mut b = cache::vm(&c, r.address, r.size as usize).or_else(|_| {
            let mut f = File::open(&r.path).map_err(|e| e.to_string())?;
            f.seek(SeekFrom::Start(r.file_offset))
                .map_err(|e| e.to_string())?;
            let mut b = vec![0; r.size as usize];
            f.read_exact(&mut b).map_err(|e| e.to_string())?;
            Ok::<_, String>(b)
        })?;
        r.original_sha256 = hash(&b);
        if r.protection & 4 != 0 {
            for &(a, n, ref image) in &code {
                let start = a.max(r.address);
                let end = (a + n).min(r.address + r.size);
                if end <= start {
                    continue;
                }
                let ldra_allowed = image.as_deref().is_some_and(pacstrip::ldra_whitelisted);
                for at in (start..end).step_by(4) {
                    let p = (at - r.address) as usize;
                    let mut w = cache::u32le(&b, p)?;
                    let mut handled = false;
                    if let Some((expected, replace, reason)) = custom.get(&at) {
                        // Pristine arm64e caches carry `PACIBSP` (0xd503237f) at function
                        // entries where `cache-demand-overrides.json` expects post-PAC-strip
                        // `NOP` (0xd503201f), and undo-patches (e.g. restoring 0xd503201f)
                        // are already satisfied on a pristine cache once PAC-stripped.
                        let stripped_w = if pac_mode == pacstrip::PacMode::Strip {
                            pacstrip::rewrite_word(w).0.unwrap_or(w)
                        } else {
                            w
                        };
                        if w != *expected
                            && stripped_w != *expected
                            && w != *replace
                            && stripped_w != *replace
                        {
                            return Err(format!(
                                "instruction mismatch at {at:#x}: expected {expected:#010x}, found {w:#010x}"
                            ));
                        }
                        w = *replace;
                        b[p..p + 4].copy_from_slice(&w.to_le_bytes());
                        patches.push(j!({"offset":at-c.preferred_base,"original":format!("{expected:#010x}"),"replacement":format!("{replace:#010x}"),"reason":reason}));
                        used.insert(at);
                        handled = true;
                    }
                    if let Some(im) = breaks.get(&at) {
                        b[p..p + 4].copy_from_slice(&(0xd4400000 | im << 5).to_le_bytes());
                        patches.push(j!({"offset":at-c.preferred_base,"original":format!("{w:#010x}"),"replacement":format!("hlt #{im:#x}")}));
                        handled = true;
                    }
                    let replacement = if w == 0xd420_0020
                        && image.as_deref() == Some("/usr/lib/system/libdispatch.dylib")
                        && matches!(at - c.preferred_base, 0x2eb28e60 | 0x2eb28eb0 | 0x2eb28edc)
                    {
                        Some((0xd65f03c0, "dispatch-void-stub-brk".into(), "ret".into()))
                    } else if w == 0xd4001001 {
                        if let Some((branch_insn, stub_off)) =
                            fast_svc_pool.alloc_stub(at - c.preferred_base)
                        {
                            Some((
                                branch_insn,
                                "svc #0x80".into(),
                                format!("b fast_svc@{stub_off:#x}"),
                            ))
                        } else {
                            Some((0xd42909a0, "svc #0x80".into(), "brk #0x484d".into()))
                        }
                    } else if w & !31 == 0xd53bd060 {
                        let reg = w & 31;
                        Some((
                            0xaa1203e0 | reg,
                            format!("mrs x{reg}, tpidrro_el0"),
                            format!("mov x{reg}, x18"),
                        ))
                    } else if w & !31 == 0xd53bd040 {
                        // Darwin ARM64 stores the CPU/cluster number in TPIDR_EL0, whereas
                        // Linux/HarmonyOS stores the host musl pthread TLS pointer there.
                        // Rewriting universally to `mov xN, #0` (CPU 0) prevents libdispatch
                        // / libmalloc / libpthread from indexing per-CPU arrays with host
                        // TLS low bits on any IPSW build or iPhone model.
                        let reg = w & 31;
                        Some((
                            0xd280_0000 | reg,
                            format!("mrs x{reg}, tpidr_el0"),
                            format!("mov x{reg}, #0"),
                        ))
                    } else if shared_text.is_none()
                        && pac_mode == pacstrip::PacMode::Strip
                        && ((w & 0x7fe0_f000) == 0x1ac0_6000
                            || (w & 0x7ff0_0000) == 0x11c0_0000
                            || (w & 0x7fff_fc00) == 0x5ac0_1800
                            || (w & 0x7fff_fc00) == 0x5ac0_1c00
                            || (w & 0x7fff_fc00) == 0x5ac0_2000)
                    {
                        match fast_svc_pool.alloc_cssc_stub(at - c.preferred_base, w) {
                            Some((branch_insn, stub_off)) => {
                                cssc_rewritten += 1;
                                Some((
                                    branch_insn,
                                    format!("cssc {w:#010x}"),
                                    format!("b cssc@{stub_off:#x}"),
                                ))
                            }
                            None => {
                                cssc_skipped += 1;
                                None
                            }
                        }
                    } else {
                        None
                    };
                    if let Some((v, original, desc)) = replacement {
                        b[p..p + 4].copy_from_slice(&v.to_le_bytes());
                        patches.push(j!({"offset":at-c.preferred_base,"original":original,"replacement":desc}));
                        handled = true;
                    }
                    // Global PAC strip: dyld runs an arm64 main executable with
                    // signing keys off, so every authenticating instruction in
                    // the cached arm64e images must behave as its plain arm64
                    // equivalent. Rewrites are 4-for-4 and never move a branch.
                    if !handled
                        && pac_mode == pacstrip::PacMode::Strip
                        && pacstrip::may_contain_pac(w)
                    {
                        match pacstrip::rewrite_word(w) {
                            (Some(replacement), Some(class)) => {
                                let is_ldra = matches!(class, "LDRAA" | "LDRAB");
                                if !is_ldra || ldra_allowed {
                                    b[p..p + 4].copy_from_slice(&replacement.to_le_bytes());
                                    // PAC rewrites are deterministic from the source
                                    // instruction and code section. Keep class counts;
                                    // millions of JSON patch objects otherwise dwarf
                                    // the cache and exhaust the build host's memory.
                                    pac_report.rewrite(class);
                                } else {
                                    // Data-in-code that only looks like an
                                    // authenticated load must not be touched.
                                    pac_report.left.push((class, at - c.preferred_base));
                                }
                            }
                            (None, Some(class)) => {
                                pac_report.left.push((class, at - c.preferred_base));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        r.packed_sha256 = hash(&b);
        let piece = out.join(format!("pages-{i:03}.bin"));
        write(&piece, b)?;
        piece_paths.push(piece);
    }
    if used.len() != custom.len() {
        return Err("instruction patch outside selected code".into());
    }
    // Emit fast_svc RX trampoline stub pages and merge into `ranges` sorted by
    // cache offset so ELF PT_LOAD segments stay in ascending vaddr order.
    let fast_svc_page_count = fast_svc_pool.pages.len();
    let fast_svc_rewritten = fast_svc_pool.rewritten_sites;
    let remaining_gaps_after_fast_svc = fast_svc_pool.free_gaps.clone();
    eprintln!(
        "cache_pack stubs: execRanges={exec_range_count} maxPages={max_fast_svc_pages} usedPages={fast_svc_page_count} rewritten={fast_svc_rewritten} csscRewritten={cssc_rewritten} csscSkipped={cssc_skipped}"
    );
    let mut range_pieces: Vec<(Range, PathBuf)> =
        ranges.into_iter().zip(piece_paths).collect();

    // Optional Shared-TEXT AOT pass: classify segments, audit ObjC __objc_methlist
    // and Swift __swift5_* 32-bit relative pointers, rewrite ADRP instructions
    // targeting PrivateData into per-subcache +-128 MiB stub chunks, and emit
    // `sharedTextLayout` metadata in package.json.
    let shared_text_layout_meta = if let Some(st_opts) = shared_text {
        use super::shared_text_aot::{
            audit_objc_methlist_section, audit_swift5_section, rewrite_relptrs_chunked,
            rewrite_text_chunked, SharedTextFullAudit, SharedTextStubPool, StubChunkDescriptor,
        };

        let domain_layout = build_shared_text_domain_layout(&c)?;
        let mut st_audit = SharedTextFullAudit::default();

        // Audit ObjC __objc_methlist and Swift __swift5_* sections across all
        // audited images in the selected executable ranges.
        let mut audit_addrs: BTreeSet<u64> = BTreeSet::new();
        for img in &c.images {
            if audited.contains(&img.path) {
                audit_addrs.insert(img.address);
            }
        }
        for img_addr in audit_addrs {
            let Ok(meta) = cache::image(&c, img_addr) else {
                continue;
            };
            for s in &meta.sections {
                if s.size == 0 || s.size > 32 * 1024 * 1024 {
                    continue;
                }
                if s.name == "__objc_methlist" {
                    if let Ok(sec_bytes) = cache::vm(&c, s.address, s.size as usize) {
                        let rep = audit_objc_methlist_section(&sec_bytes, s.address, &domain_layout);
                        st_audit.objc_methlist.merge_from(&rep);
                    }
                } else if s.name.starts_with("__swift5_") {
                    if let Ok(sec_bytes) = cache::vm(&c, s.address, s.size as usize) {
                        let rep = audit_swift5_section(
                            &s.name,
                            &sec_bytes,
                            s.address,
                            &domain_layout,
                            |va, len| cache::vm(&c, va, len).ok(),
                        );
                        st_audit.swift_relative.merge_from(&rep);
                    }
                }
            }
        }

        // Compute available VA gaps in [PAGE, region_size - PAGE) for SharedTextStubPool.
        // Unlike FastSvcStubPool (which avoids every raw subcache mapping in c.files),
        // Shared-TEXT only maps selected `range_pieces`, `fast_svc` trampolines, and
        // `__DATA_CONST`/`__AUTH_CONST` RO-mirror ranges in the global view; unselected
        // `__TEXT` subcaches and private `__DATA` regions remain unmapped in the global
        // view and provide ample +-128 MiB VA space for ADRP stub chunks.
        let gap_limit = round(c.region_size).saturating_sub(PAGE);
        let mut st_occupied: Vec<(u64, u64)> = Vec::new();
        for (r, _) in &range_pieces {
            st_occupied.push((r.offset & !(PAGE - 1), round(r.offset + r.size)));
        }
        for p in &fast_svc_pool.pages {
            st_occupied.push((p.offset & !(PAGE - 1), round(p.offset + p.bytes.len() as u64)));
        }
        for &(s, e) in &domain_layout.all_data_const_va_ranges {
            if s >= c.preferred_base && e > s {
                st_occupied.push((
                    (s - c.preferred_base) & !(PAGE - 1),
                    round(e - c.preferred_base),
                ));
            }
        }
        st_occupied.sort();
        let mut st_merged: Vec<(u64, u64)> = Vec::new();
        for (s, e) in st_occupied {
            if let Some(last) = st_merged.last_mut() {
                if s <= last.1 {
                    last.1 = last.1.max(e);
                    continue;
                }
            }
            st_merged.push((s, e));
        }
        let mut va_gaps: Vec<(u64, u64)> = Vec::new();
        let mut gap_cursor = PAGE;
        for (s, e) in st_merged {
            if s > gap_cursor && s <= gap_limit {
                let gap_end = s.min(gap_limit);
                if gap_end - gap_cursor >= PAGE {
                    va_gaps.push((c.preferred_base + gap_cursor, c.preferred_base + gap_end));
                }
            }
            if e > gap_cursor {
                gap_cursor = e;
            }
        }
        if gap_limit > gap_cursor && gap_limit - gap_cursor >= PAGE {
            va_gaps.push((c.preferred_base + gap_cursor, c.preferred_base + gap_limit));
        }
        let _ = remaining_gaps_after_fast_svc;
        let max_st_chunks = if let Some(lim) = limit {
            ((lim.saturating_sub(64) / 56) as usize)
                .saturating_sub(exec_range_count + fast_svc_page_count + 12)
                .clamp(1, 512)
        } else {
            512
        };
        let mut st_pool =
            SharedTextStubPool::new(va_gaps, st_opts.tls_source, st_opts.stub_mode, max_st_chunks)?;

        // Collect __TEXT.__text ranges of Swift/ObjC runtime libraries so
        // 32-bit RelativeDirectPointer additions targeting PrivateData are
        // normalized from nominal 0x61... to per-process compact 0x62... pointers.
        let mut relptr_norm_ranges: Vec<(u64, u64)> = Vec::new();
        let mut objc_text_ranges: Vec<(u64, u64)> = Vec::new();
        for img in &c.images {
            let p = img.path.as_str();
            if p.ends_with("/libswiftCore.dylib")
                || p.ends_with("/libswift_Concurrency.dylib")
                || p.ends_with("/libswift_StringProcessing.dylib")
            {
                if let Ok(meta) = cache::image(&c, img.address) {
                    for s in &meta.sections {
                        if s.name == "__text" && s.size > 0 {
                            relptr_norm_ranges.push((s.address, s.address + s.size));
                        }
                    }
                }
            } else if p.ends_with("/libobjc.A.dylib") {
                if let Ok(meta) = cache::image(&c, img.address) {
                    for s in &meta.sections {
                        if s.name == "__text" && s.size > 0 {
                            objc_text_ranges.push((s.address, s.address + s.size));
                        }
                    }
                }
            }
        }
        let mut total_relptr_rewritten = 0usize;
        let mut total_relptr_skipped = 0usize;

        // Collect exported libdyld Swift conformance lookup entry points whose
        // `metadataType` (x1) must be normalized from compact `privateDataBase`
        // back to nominal `sharedTextBase + cacheOffset` so dyld's preoptimized
        // Swift metadata conformance hash table hits in O(1).
        let mut dyld_compact_arg_entries: Vec<(u64, u8)> = Vec::new();
        for sym in [
            "__dyld_find_protocol_conformance",
            "_dyld_find_protocol_conformance",
            "__dyld_find_protocol_conformance_on_disk",
            "_dyld_find_protocol_conformance_on_disk",
        ] {
            if let Ok(va) = cache::code_export(&c, "/usr/lib/system/libdyld.dylib", sym) {
                if !dyld_compact_arg_entries.iter().any(|&(v, _)| v == va) {
                    dyld_compact_arg_entries.push((va, 1));
                }
            }
        }
        let mut dyld_wrapped_count = 0usize;

        // Collect hot libswiftCore / libobjc entry points whose nominal `x0`/`x1`
        // PrivateData arguments caused ~90% of SpringBoard & daemon SIGSEGVs
        // (`swift_getTypeContextDescriptor`, `swift_conformsToProtocol2`,
        // `objc_retain`, `objc_release`, `objc_autorelease`). Wrapping them
        // with `alloc_nominal_arg_to_compact_stub` resolves nominal pointers in
        // ~5 ns (1 ns fast-path for already-compact/heap pointers) instead of
        // ~15 us SIGSEGV kernel roundtrips.
        let mut nominal_arg_entries: Vec<(u64, u8)> = Vec::new();
        for (dylib, sym, arg_reg) in [
            ("/usr/lib/swift/libswiftCore.dylib", "_swift_getTypeContextDescriptor", 0u8),
            ("/usr/lib/swift/libswiftCore.dylib", "_swift_conformsToProtocol2", 0u8),
            ("/usr/lib/swift/libswiftCore.dylib", "_swift_conformsToProtocol", 0u8),
            ("/usr/lib/swift/libswiftCore.dylib", "_swift_conformsToProtocolCommon", 0u8),
            ("/usr/lib/swift/libswiftCore.dylib", "_swift_checkMetadataState", 1u8),
            ("/usr/lib/libobjc.A.dylib", "_objc_retain", 0u8),
            ("/usr/lib/libobjc.A.dylib", "_objc_release", 0u8),
            ("/usr/lib/libobjc.A.dylib", "_objc_autorelease", 0u8),
        ] {
            if let Ok(va) = cache::code_export(&c, dylib, sym) {
                if !nominal_arg_entries.iter().any(|&(v, _)| v == va)
                    && !dyld_compact_arg_entries.iter().any(|&(v, _)| v == va)
                {
                    nominal_arg_entries.push((va, arg_reg));
                }
            }
        }
        let mut nominal_arg_wrapped_count = 0usize;

        for (r, piece) in &mut range_pieces {
            if r.protection & 4 == 0 || r.data_offset.is_some() {
                continue;
            }
            let mut b = std::fs::read(&*piece).map_err(|e| e.to_string())?;
            let mut modified = false;
            for &(a, n, _) in &code {
                let start = a.max(r.address);
                let end = (a + n).min(r.address + r.size);
                if end <= start {
                    continue;
                }
                let lo = (start - r.address) as usize;
                let hi = (end - r.address) as usize;
                let stats = rewrite_text_chunked(&mut b[lo..hi], start, &domain_layout, &mut st_pool)?;
                st_audit.total_instructions += stats.total_instructions;
                st_audit.adrp_text_kept += stats.kept_text_adrp_count;
                st_audit.adrp_data_rewritten += stats.rewritten_adrp_count;
                st_audit.adrp_data_skipped += stats.skipped_adrp_count;
                st_audit.adr_data_hits += stats.cross_segment_adr_count;
                st_audit.ldr_literal_data_hits += stats.cross_segment_ldr_literal_count;
                if stats.rewritten_adrp_count > 0 {
                    modified = true;
                }
            }
            for &(rn_start, rn_end) in &relptr_norm_ranges {
                let start = rn_start.max(r.address);
                let end = rn_end.min(r.address + r.size);
                if end <= start {
                    continue;
                }
                let lo = (start - r.address) as usize;
                let hi = (end - r.address) as usize;
                let (rw, sk) = rewrite_relptrs_chunked(&mut b[lo..hi], start, &mut st_pool)?;
                total_relptr_rewritten += rw;
                total_relptr_skipped += sk;
                if rw > 0 {
                    modified = true;
                }
            }
            for &(fn_va, arg_reg) in &dyld_compact_arg_entries {
                if fn_va >= r.address && fn_va + 4 <= r.address + r.size {
                    let off = (fn_va - r.address) as usize;
                    let orig_w = u32::from_le_bytes(b[off..off + 4].try_into().unwrap());
                    if let Ok((branch_w, _)) =
                        st_pool.alloc_compact_arg_normalize_stub(fn_va, orig_w, arg_reg)
                    {
                        b[off..off + 4].copy_from_slice(&branch_w.to_le_bytes());
                        modified = true;
                        dyld_wrapped_count += 1;
                    }
                }
            }
            for &(fn_va, arg_reg) in &nominal_arg_entries {
                if fn_va >= r.address && fn_va + 4 <= r.address + r.size {
                    let off = (fn_va - r.address) as usize;
                    let orig_w = u32::from_le_bytes(b[off..off + 4].try_into().unwrap());
                    if let Ok((branch_w, _)) =
                        st_pool.alloc_nominal_arg_to_compact_stub(fn_va, orig_w, arg_reg)
                    {
                        b[off..off + 4].copy_from_slice(&branch_w.to_le_bytes());
                        modified = true;
                        nominal_arg_wrapped_count += 1;
                    }
                }
            }
            // Pattern-matched internal libswiftCore metadata-reader hotspots
            // (version-independent, zero hardcoded offsets; account for ~75% of
            // all SpringBoard SIGSEGVs during Shared-TEXT boot):
            //   A: `mov x19, x8; ldr x8, [x0]` (`0xaa0803f3`, `0xf9400008`)
            //   B: `mov x19, x0; ldr x8, [x0]; sub x8, x8, #0x800`
            //      (`0xaa0003f3`, `0xf9400008`, `0xd1200108`)
            // Patch at the `mov x19, ...` instruction so `x0` is normalized to
            // compact BEFORE `x19` copies it (and before `ldr x8, [x0]`).
            for &(rn_start, rn_end) in &relptr_norm_ranges {
                let start = rn_start.max(r.address);
                let end = (rn_end).min(r.address + r.size);
                if end < start + 12 {
                    continue;
                }
                let lo = ((start - r.address) as usize) & !3;
                let hi = ((end - r.address) as usize) & !3;
                let mut pos = lo;
                while pos + 12 <= hi {
                    let w0 = u32::from_le_bytes(b[pos..pos + 4].try_into().unwrap());
                    let w1 = u32::from_le_bytes(b[pos + 4..pos + 8].try_into().unwrap());
                    let w2 = u32::from_le_bytes(b[pos + 8..pos + 12].try_into().unwrap());
                    let is_pat_a = w0 == 0xaa08_03f3 && w1 == 0xf940_0008;
                    let is_pat_b = w0 == 0xaa00_03f3 && w1 == 0xf940_0008 && w2 == 0xd120_0108;
                    // Pattern D (watchOS 27 libswiftCore Metadata::getKind:
                    // `mov x16, #0; ldr x8, [x0]; cmp x8, #0x7ff`, 6M+ Carousel SIGSEGVs)
                    // and Pattern E (`ldr x8, [x0]` followed by `cmp x8, #0x200` /
                    // `cmp x8, #0x7ff` / `sub x8, x8, #1; cmp x8, #0x7fe`).
                    let is_pat_d = w0 == 0xd280_0010 && w1 == 0xf940_0008 && w2 == 0xf11f_fd1f;
                    let is_pat_e = w0 == 0xf940_0008
                        && (w1 == 0xf108_011f
                            || w1 == 0xf11f_fd1f
                            || (w1 == 0xd100_0508 && w2 == 0xf11f_f91f));
                    if is_pat_a || is_pat_b || is_pat_d || is_pat_e {
                        let site_va = r.address + pos as u64;
                        if let Ok((branch_w, _)) =
                            st_pool.alloc_nominal_arg_to_compact_stub(site_va, w0, 0)
                        {
                            b[pos..pos + 4].copy_from_slice(&branch_w.to_le_bytes());
                            modified = true;
                            nominal_arg_wrapped_count += 1;
                            pos += if is_pat_e { 4 } else { 8 };
                            continue;
                        }
                    }
                    pos += 4;
                }
            }
            // Pattern C in libobjc.A.dylib (`add x8, x19, #0x18; cmp x0, #0;
            // csel x8, x8, x0, eq; ldr x8, [x8]` — ~15% of SpringBoard boot
            // SIGSEGVs). Patch `ldr x8, [x8]` with `arg_reg = 8` (flags are
            // immediately overwritten by the following `ands x19, x8, #~3`).
            for &(ob_start, ob_end) in &objc_text_ranges {
                let start = ob_start.max(r.address);
                let end = ob_end.min(r.address + r.size);
                if end < start + 16 {
                    continue;
                }
                let lo = ((start - r.address) as usize) & !3;
                let hi = ((end - r.address) as usize) & !3;
                let mut pos = lo;
                while pos + 16 <= hi {
                    let w0 = u32::from_le_bytes(b[pos..pos + 4].try_into().unwrap());
                    let w1 = u32::from_le_bytes(b[pos + 4..pos + 8].try_into().unwrap());
                    let w2 = u32::from_le_bytes(b[pos + 8..pos + 12].try_into().unwrap());
                    let w3 = u32::from_le_bytes(b[pos + 12..pos + 16].try_into().unwrap());
                    if w0 == 0x9100_6268
                        && w1 == 0xf100_001f
                        && w2 == 0x9a80_0108
                        && w3 == 0xf940_0108
                    {
                        let site_va = r.address + (pos + 12) as u64;
                        if let Ok((branch_w, _)) =
                            st_pool.alloc_nominal_arg_to_compact_stub(site_va, w3, 8)
                        {
                            b[pos + 12..pos + 16].copy_from_slice(&branch_w.to_le_bytes());
                            modified = true;
                            nominal_arg_wrapped_count += 1;
                            pos += 16;
                            continue;
                        }
                    }
                    pos += 4;
                }
            }
            if modified {
                r.packed_sha256 = hash(&b);
                write(piece, &b)?;
            }
        }
        eprintln!(
            "Shared-TEXT relptr normalization: ranges={} rewritten={} skipped_x30_live={} dyld_swift_wrapped={} nominal_arg_wrapped={}",
            relptr_norm_ranges.len(),
            total_relptr_rewritten,
            total_relptr_skipped,
            dyld_wrapped_count,
            nominal_arg_wrapped_count
        );

        st_audit.stub_bytes_total = st_pool.total_stub_bytes();
        st_pool.reclaim_unused_chunk_tails();
        // Capture the ~2.9 GB of remaining unmapped PrivateData VA gaps AFTER
        // `st_pool` finishes (already excluding all RX ranges, `fast_svc_pool`
        // pages, `all_data_const_va_ranges`, and `st_pool` chunks) so the
        // post-Shared-TEXT CSSC pass can place 4 MiB stub chunks within +-120 MiB
        // of EVERY subcache without ever overlapping.
        let cssc_gaps: Vec<(u64, u64)> = st_pool
            .remaining_free_gaps()
            .iter()
            .filter(|&&(s, e)| s >= c.preferred_base && e > s)
            .map(|&(s, e)| (s - c.preferred_base, e - c.preferred_base))
            .collect();
        let mut stub_chunks_meta = Vec::new();
        for (k, mut chunk) in st_pool.into_chunks().into_iter().enumerate() {
            if chunk.stub_count == 0 {
                continue;
            }
            let used_aligned = round(chunk.next_offset as u64) as usize;
            chunk.bytes.truncate(used_aligned);
            let cache_offset = chunk.vmaddr - c.preferred_base;
            let sha = hash(&chunk.bytes);
            let piece = out.join(format!("pages-sharedtext-stub-{k:02}.bin"));
            write(&piece, &chunk.bytes)?;
            stub_chunks_meta.push(StubChunkDescriptor {
                cache_offset,
                size: chunk.bytes.len() as u64,
                stub_count: chunk.stub_count,
            });
            range_pieces.push((
                Range {
                    address: chunk.vmaddr,
                    offset: cache_offset,
                    size: chunk.bytes.len() as u64,
                    path: PathBuf::from("<shared-text-adrp-stub>"),
                    file_offset: 0,
                    protection: 5,
                    initial_protection: 5,
                    data_offset: None,
                    original_sha256: sha.clone(),
                    packed_sha256: sha,
                },
                piece,
            ));
        }

        // Post-Shared-TEXT best-effort global FEAT_CSSC lowering pass: runs
        // AFTER `st_pool` so CSSC trampolines can never starve Shared-TEXT
        // ADRP stub gaps within +-127 MiB, while consuming leftover VA gaps
        // and PHDR slots to eliminate ARMv8.9 CSSC SIGILL traps on Kirin CPUs.
        if pac_mode == pacstrip::PacMode::Strip {
            let used_exec = range_pieces
                .iter()
                .filter(|(r, _)| r.data_offset.is_none())
                .count()
                + fast_svc_pool.pages.len();
            let max_cssc_pages = limit
                .map(|m| ((m.saturating_sub(64) / 56) as usize).saturating_sub(used_exec + 12))
                .unwrap_or(16);
            if max_cssc_pages > 0 {
                let mut cssc_pool = FastSvcStubPool::from_gaps(cssc_gaps, max_cssc_pages);
                let mut st_cssc_rewritten: usize = 0;
                let mut st_cssc_skipped: usize = 0;
                for (r, piece) in &mut range_pieces {
                    if r.protection & 4 == 0
                        || r.data_offset.is_some()
                        || r.path.to_str().is_some_and(|s| s.starts_with('<'))
                    {
                        continue;
                    }
                    let mut b = std::fs::read(&*piece).map_err(|e| e.to_string())?;
                    let mut modified = false;
                    for &(a, n, _) in &code {
                        let start = a.max(r.address);
                        let end = (a + n).min(r.address + r.size);
                        if end <= start {
                            continue;
                        }
                        let lo = ((start - r.address) as usize) & !3;
                        let hi = ((end - r.address) as usize) & !3;
                        let mut pos = lo;
                        while pos + 4 <= hi {
                            let w = u32::from_le_bytes(b[pos..pos + 4].try_into().unwrap());
                            if (w & 0x7fe0_f000) == 0x1ac0_6000
                                || (w & 0x7ff0_0000) == 0x11c0_0000
                                || (w & 0x7fff_fc00) == 0x5ac0_1800
                                || (w & 0x7fff_fc00) == 0x5ac0_1c00
                                || (w & 0x7fff_fc00) == 0x5ac0_2000
                            {
                                let site_off = (r.address + pos as u64) - c.preferred_base;
                                match cssc_pool.alloc_cssc_stub(site_off, w) {
                                    Some((branch_insn, _)) => {
                                        b[pos..pos + 4].copy_from_slice(&branch_insn.to_le_bytes());
                                        modified = true;
                                        st_cssc_rewritten += 1;
                                    }
                                    None => {
                                        st_cssc_skipped += 1;
                                    }
                                }
                            }
                            pos += 4;
                        }
                    }
                    if modified {
                        r.packed_sha256 = hash(&b);
                        write(piece, &b)?;
                    }
                }
                eprintln!(
                    "Shared-TEXT post-CSSC lowering: maxPages={max_cssc_pages} usedPages={} rewritten={st_cssc_rewritten} skipped={st_cssc_skipped}",
                    cssc_pool.pages.len()
                );
                for (k, mut p) in cssc_pool.pages.into_iter().enumerate() {
                    let used_aligned = round(p.next_slot as u64).max(PAGE) as usize;
                    p.bytes.truncate(used_aligned);
                    let sha = hash(&p.bytes);
                    let piece = out.join(format!("pages-post-cssc-{k:02}.bin"));
                    write(&piece, &p.bytes)?;
                    range_pieces.push((
                        Range {
                            address: c.preferred_base + p.offset,
                            offset: p.offset,
                            size: p.bytes.len() as u64,
                            path: PathBuf::from("<post-cssc-stub>"),
                            file_offset: 0,
                            protection: 5,
                            initial_protection: 5,
                            data_offset: None,
                            original_sha256: sha.clone(),
                            packed_sha256: sha,
                        },
                        piece,
                    ));
                }
            }
        }

        let tls_delta_x18_offset = match st_opts.tls_source {
            SharedTextTlsSource::X18Offset(off) => off,
            SharedTextTlsSource::AppleTpidrroSlot(slot) => slot,
        };
        let ro_const_mirror_required = st_audit.swift_relative.requires_ro_const_mirror
            || !domain_layout.all_data_const_va_ranges.is_empty();

        Some(SharedTextLayoutMetadata {
            enabled: true,
            version: 1,
            global_text_base: domain_layout.global_text_base,
            nominal_data_base: domain_layout.nominal_data_base,
            private_data_span: domain_layout.private_data_span,
            tls_delta_x18_offset,
            stub_mode: st_opts.stub_mode.as_metadata_str(),
            ro_const_mirror_required,
            private_data_ranges: domain_layout.private_data_ranges,
            shareable_data_const_ranges: domain_layout.shareable_data_const_ranges,
            stub_chunks: stub_chunks_meta,
            audit: st_audit,
        })
    } else {
        None
    };

    for (k, stub_page) in fast_svc_pool.pages.into_iter().enumerate() {
        let sha = hash(&stub_page.bytes);
        let piece = out.join(format!("pages-fastsvc-{k:02}.bin"));
        write(&piece, &stub_page.bytes)?;
        range_pieces.push((
            Range {
                address: c.preferred_base + stub_page.offset,
                offset: stub_page.offset,
                size: stub_page.bytes.len() as u64,
                path: PathBuf::from("<fast-svc-trampoline>"),
                file_offset: 0,
                protection: 5,
                initial_protection: 5,
                data_offset: None,
                original_sha256: sha.clone(),
                packed_sha256: sha,
            },
            piece,
        ));
    }
    range_pieces.sort_by_key(|(r, _)| r.offset);
    let (ranges, piece_paths): (Vec<Range>, Vec<PathBuf>) = range_pieces.into_iter().unzip();

    let version = if lazy { 3u64 } else { 2 };
    let mut descriptor = vec![];
    for w in [
        u64::from_le_bytes(*b"HMCACHE1"),
        version,
        c.preferred_base,
        c.region_size,
        c.dyld_header_address - c.preferred_base,
        c.dyld_entry_address - c.preferred_base,
        ranges.len() as u64,
        locations,
    ] {
        descriptor.extend(w.to_le_bytes())
    }
    for r in &ranges {
        for w in [
            r.offset,
            r.size,
            r.protection as u64,
            r.data_offset.unwrap_or(u64::MAX),
        ] {
            descriptor.extend(w.to_le_bytes())
        }
    }
    descriptor.extend(records);
    let desc = out.join("descriptor.bin");
    write(&desc, &descriptor)?;
    let mut asm=format!(".section .rodata.hm_cache_descriptor,\"a\",%progbits\n.p2align 3\n.global hm_ios_cache_descriptor\nhm_ios_cache_descriptor:\n.incbin \"{}\"\n.global hm_ios_cache_descriptor_end\nhm_ios_cache_descriptor_end:\n.section .rodata.hm_cache_data,\"a\",%progbits\n.p2align 14\n.global hm_ios_cache_data\nhm_ios_cache_data:\n",desc.display());
    writeln!(asm, ".section .rodata.hm_cache_pac,\"a\",%progbits\n.p2align 3\n.global hm_ios_cache_pac_mode\nhm_ios_cache_pac_mode:\n.quad {}", u64::from(pac_mode == pacstrip::PacMode::Strip)).unwrap();
    let mut ph = String::from(
        "PHDRS { metadata PT_LOAD FLAGS(4) FILEHDR PHDRS; dynamic PT_DYNAMIC FLAGS(4);\n",
    );
    let mut layout=String::from(".hash : { *(.hash) } :metadata\n.gnu.hash : { *(.gnu.hash) } :metadata\n.dynsym : { *(.dynsym) } :metadata\n.dynstr : { *(.dynstr) } :metadata\n.dynamic : { *(.dynamic) } :metadata :dynamic\n.rodata : { *(.rodata*) } :metadata\n");
    for (i, (r, piece)) in ranges.iter().zip(piece_paths.iter()).enumerate() {
        if r.data_offset.is_some() {
            writeln!(
                asm,
                ".section .rodata.hm_cache_data,\"a\",%progbits\n.incbin \"{}\"",
                piece.display()
            )
            .unwrap();
            continue;
        }
        let flags = if r.protection & 4 != 0 {
            "ax"
        } else if r.protection & 2 != 0 {
            "aw"
        } else {
            "a"
        };
        writeln!(
            asm,
            ".section .hm_cache_{i},\"{flags}\",%progbits\n.p2align 14"
        )
        .unwrap();
        if i == 0 {
            if r.offset != 0 {
                return Err("missing cache base".into());
            }
            asm.push_str(".global hm_ios_cache_base\nhm_ios_cache_base:\n")
        }
        writeln!(asm, ".incbin \"{}\"", piece.display()).unwrap();
        let flags = (if r.protection & 1 != 0 { 4 } else { 0 })
            | (if r.protection & 2 != 0 { 2 } else { 0 })
            | (if r.protection & 4 != 0 { 1 } else { 0 });
        writeln!(ph, "cache{i} PT_LOAD FLAGS({flags});").unwrap();
        writeln!(
            layout,
            ".hm_cache_{i} (HM_CACHE_START + {}) : {{ *(.hm_cache_{i}) }} :cache{i}",
            r.offset
        )
        .unwrap();
    }
    let tail = round(c.region_size) - PAGE;
    if ranges.iter().map(|r| r.offset + r.size).max().unwrap_or(0) <= tail {
        writeln!(
            asm,
            ".section .hm_cache_reserve,\"a\",%nobits\n.p2align 14\n.zero {PAGE}"
        )
        .unwrap();
        ph.push_str("reserve PT_LOAD FLAGS(4);\n");
        writeln!(layout,".hm_cache_reserve (HM_CACHE_START + {tail}) (NOLOAD) : {{ *(.hm_cache_reserve) }} :reserve").unwrap()
    }
    asm.push_str(".section .rodata.hm_cache_data,\"a\",%progbits\n.global hm_ios_cache_data_end\nhm_ios_cache_data_end:\n.section .note.GNU-stack,\"\",%progbits\n");
    ph.push_str("stack PT_GNU_STACK FLAGS(6); }\n");
    let header_bytes =
        64 + (ranges.iter().filter(|r| r.data_offset.is_none()).count() as u64 + 4) * 56;
    let start = round(header_bytes + descriptor.len() as u64 + data_size + 65536);
    let ld=format!("{ph}SECTIONS {{ . = SIZEOF_HEADERS;\nHM_CACHE_START = {start};\n{layout} /DISCARD/ : {{ *(.comment) *(.note*) }}\n}}\n");
    let library = out.join(soname);
    let use_pure_rust = clang.as_os_str().is_empty()
        || clang == Path::new("pure-rust")
        || !clang.is_file();
    if use_pure_rust {
        let mut data_blob = Vec::with_capacity(data_size as usize);
        let mut exec_pieces = Vec::new();
        for (r, piece) in ranges.iter().zip(piece_paths.iter()) {
            if r.data_offset.is_some() {
                let bytes = std::fs::read(piece).map_err(|e| e.to_string())?;
                data_blob.extend_from_slice(&bytes);
            } else {
                exec_pieces.push(super::elf_builder::CacheElfPiece {
                    cache_offset: r.offset,
                    size: r.size,
                    protection: u64::from(r.protection),
                    path: piece.clone(),
                });
            }
        }
        let summary = super::elf_builder::write_cache_elf(
            &library,
            soname,
            &descriptor,
            &data_blob,
            c.region_size,
            u64::from(pac_mode == pacstrip::PacMode::Strip),
            &exec_pieces,
        )?;
        elf_verify(
            &library,
            &ranges,
            summary.cache_start,
            c.region_size,
            summary.data_vaddr,
            limit,
        )?;
    } else {
        write(&out.join("cache.S"), asm)?;
        write(&out.join("cache.ld"), ld)?;
        let obj = out.join("cache.o");
        run(Command::new(clang)
            .arg("--target=aarch64-linux-ohos")
            .arg("-c")
            .arg(out.join("cache.S"))
            .arg("-o")
            .arg(&obj))?;
        let bin = clang.parent().ok_or("clang directory")?;
        run(Command::new(bin.join("ld.lld"))
            .args(["-shared", "--hash-style=both", "-soname", soname, "-T"])
            .arg(out.join("cache.ld"))
            .arg(&obj)
            .arg("-o")
            .arg(&library))?;
        let syms = run(Command::new(bin.join("llvm-nm"))
            .args(["-D", "--defined-only"])
            .arg(&library))?;
        let blob = syms
            .lines()
            .find_map(|s| {
                let p = s.split_whitespace().collect::<Vec<_>>();
                if p.last() == Some(&"hm_ios_cache_data") {
                    u64::from_str_radix(p[0], 16).ok()
                } else {
                    None
                }
            })
            .ok_or("missing cache data symbol")?;
        elf_verify(&library, &ranges, start, c.region_size, blob, limit)?;
    }
    let manifest = j!({"scope":if full{"full-cache"}else{"dyld-demand-pages"},"runtimeComplete":false,"primaryUUID":c.files[0].uuid,"regionSize":c.region_size,"ranges":ranges,"selectedBytes":ranges.iter().map(|r|r.size).sum::<u64>(),"demandImages":images,"demandPages":demand["pages"],"demandRanges":demand["ranges"],"dataBlobBytes":data_size,"descriptorVersion":version,"dataPaging":lazy,"cacheTextStubs":yes("stubs"),"cacheImageHeaders":yes("headers"),"cacheThreadVariables":yes("tlv"),"cacheObjCSelectors":yes("objcSelectors"),"instructionAuditImages":audited,"relocations":summary,"syscallPatches":patches,"pacMode":match pac_mode { pacstrip::PacMode::Strip => "strip", pacstrip::PacMode::None => "none" },"pacRewritten":pac_report.rewritten,"pacLeftUnrewritten":pac_report.left,"library":library});
    let mut manifest = manifest;
    manifest["pacTransformVersion"] = j!(pacstrip::TRANSFORM_VERSION);
    manifest["elfPacModeExport"] = j!(true);
    if let Some(st_meta) = shared_text_layout_meta {
        manifest["sharedTextLayout"] =
            serde_json::to_value(&st_meta).map_err(|e| e.to_string())?;
    }
    write_json(&out.join("package.json"), &manifest)?;
    Ok(manifest)
}

/// Images the guest loads through `dlopen`/XPC at runtime rather than through a
/// static `LC_LOAD_DYLIB` entry. UIKit's scene bring-up opens the BackBoard HID
/// delivery service through `BSServiceConnection`, so those frameworks are not
/// reachable from the App's own dependency walk and must be named here.
///
/// This list belongs to the toolchain, not to a hand-edited JSON demand file:
/// every entry is a private framework whose mach service UIKit looks up during
/// scene connection.
const RUNTIME_SERVICE_IMAGES: [&str; 64] = [
    // SFSymbols resolves UIImage(systemName:) for every SwiftUI icon; without
    // it mapped the resolve path returns nil and SwiftUICore asserts (BRK #1).
    "/System/Library/PrivateFrameworks/SFSymbols.framework/SFSymbols",
    "/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices",
    "/System/Library/PrivateFrameworks/BackBoardHIDEventFoundation.framework/BackBoardHIDEventFoundation",
    "/System/Library/PrivateFrameworks/BaseBoard.framework/BaseBoard",
    "/System/Library/PrivateFrameworks/BoardServices.framework/BoardServices",
    "/System/Library/PrivateFrameworks/FrontBoardServices.framework/FrontBoardServices",
    "/System/Library/PrivateFrameworks/GraphicsServices.framework/GraphicsServices",
    // FontServices and libGSFont provide system font catalog & discovery for CoreText/UIKit/SwiftUI.
    "/System/Library/PrivateFrameworks/FontServices.framework/libFontParser.dylib",
    "/System/Library/PrivateFrameworks/FontServices.framework/libGSFont.dylib",
    "/System/Library/PrivateFrameworks/FontServices.framework/libGSFontCache.dylib",
    "/System/Library/PrivateFrameworks/FontServices.framework/FontServices",
    // Core iOS system home, VPM daemon, drag-and-drop, WidgetKit/ExtensionKit,
    // and system app frameworks so daemons and system apps share one complete
    // ioscache without per-app cache overlays.
    "/System/Library/PrivateFrameworks/SpringBoard.framework/SpringBoard",
    "/System/Library/PrivateFrameworks/SpringBoardHome.framework/SpringBoardHome",
    "/System/Library/PrivateFrameworks/SpringBoardServices.framework/SpringBoardServices",
    "/System/Library/PrivateFrameworks/CoverSheet.framework/CoverSheet",
    "/System/Library/PrivateFrameworks/TraitsArbiter.framework/TraitsArbiter",
    "/System/Library/PrivateFrameworks/FrontBoard.framework/FrontBoard",
    "/System/Library/PrivateFrameworks/UnblockClient.framework/UnblockClient",
    "/System/Library/PrivateFrameworks/PosterBoard.framework/PosterBoard",
    "/System/Library/PrivateFrameworks/PosterKit.framework/PosterKit",
    "/System/Library/PrivateFrameworks/PosterUIFoundation.framework/PosterUIFoundation",
    "/System/Library/PrivateFrameworks/PosterBoardServices.framework/PosterBoardServices",
    "/System/Library/PrivateFrameworks/PaperBoardUI.framework/PaperBoardUI",
    "/System/Library/PrivateFrameworks/WallpaperKit.framework/WallpaperKit",
    "/System/Library/PrivateFrameworks/AmbientUI.framework/AmbientUI",
    "/System/Library/PrivateFrameworks/ControlCenterUI.framework/ControlCenterUI",
    "/System/Library/PrivateFrameworks/ControlCenterServices.framework/ControlCenterServices",
    "/System/Library/PrivateFrameworks/Preferences.framework/Preferences",
    "/System/Library/PrivateFrameworks/SpotlightUI.framework/SpotlightUI",
    "/System/Library/Frameworks/UserNotificationsUI.framework/UserNotificationsUI",
    "/System/Library/PrivateFrameworks/MediaControls.framework/MediaControls",
    "/System/Library/PrivateFrameworks/AXCoreUtilities.framework/AXCoreUtilities",
    "/System/Library/PrivateFrameworks/AccessibilityUI.framework/AccessibilityUI",
    "/System/Library/PrivateFrameworks/AccessibilityPhysicalInteraction.framework/AccessibilityPhysicalInteraction",
    "/System/Library/PrivateFrameworks/AssistiveTouchUI.framework/AssistiveTouchUI",
    "/System/Library/AccessibilityBundles/BackBoard.axbundle/BackBoard",
    "/System/Library/HIDPlugins/IOHIDEventProcessorFilter.plugin/IOHIDEventProcessorFilter",
    "/System/Library/HIDPlugins/IOHIDKeyboardFilter.plugin/IOHIDKeyboardFilter",
    "/System/Library/HIDPlugins/IOHIDPointerScrollFilter.plugin/IOHIDPointerScrollFilter",
    "/System/Library/PrivateFrameworks/VFX.framework/VFX",
    "/usr/lib/usd/libusd_ms.dylib",
    "/System/Library/PrivateFrameworks/DragUI.framework/DragUI",
    "/System/Library/PrivateFrameworks/ChronoCore.framework/ChronoCore",
    "/System/Library/PrivateFrameworks/ChronoServices.framework/ChronoServices",
    "/System/Library/Frameworks/WidgetKit.framework/WidgetKit",
    "/System/Library/Frameworks/ExtensionKit.framework/ExtensionKit",
    "/System/Library/Frameworks/ExtensionFoundation.framework/ExtensionFoundation",
    "/System/Library/PrivateFrameworks/RunningBoard.framework/RunningBoard",
    "/System/Library/PrivateFrameworks/RunningBoardServices.framework/RunningBoardServices",
    "/System/Library/PrivateFrameworks/PlugInKit.framework/PlugInKit",
    "/System/Library/PrivateFrameworks/Pasteboard.framework/Pasteboard",
    "/System/Library/PrivateFrameworks/PlatterKit.framework/PlatterKit",
    "/System/Library/PrivateFrameworks/BannerKit.framework/BannerKit",
    "/System/Library/PrivateFrameworks/NotesEditor.framework/NotesEditor",
    "/System/Library/PrivateFrameworks/NotesUI.framework/NotesUI",
    "/System/Library/PrivateFrameworks/NotesUIServices.framework/NotesUIServices",
    "/System/Library/PrivateFrameworks/WeatherCore.framework/WeatherCore",
    // ContainerManager, Dyld, and HID filter frameworks: must be explicitly in
    // demandImages so `stubs()` scans their `BL` targets into `libobjcMsgSend*.dylib`
    // (otherwise e.g. `-[MCMResultPromise initWithCompletion:]` gets stripped on
    // watchOS, causing `containermanagerd` to drop every client reply port).
    "/System/Library/PrivateFrameworks/ContainerManagerCommon.framework/ContainerManagerCommon",
    "/System/Library/PrivateFrameworks/ContainerManagerSystem.framework/ContainerManagerSystem",
    "/System/Library/PrivateFrameworks/ContainerManagerUser.framework/ContainerManagerUser",
    "/System/Library/PrivateFrameworks/MobileContainerManager.framework/MobileContainerManager",
    "/System/Library/PrivateFrameworks/Dyld.framework/Dyld",
    "/System/Library/PrivateFrameworks/HIDPreferences.framework/HIDPreferences",
    "/System/Library/HIDPlugins/AppleSPUHIDStatistics.plugin/AppleSPUHIDStatistics",
];

/// Build the cache demand from the App's own dependency closure.
///
/// `explicit` names every image that must be present regardless of what the App
/// links; `overrides` carries feature switches (`lazyData`, `headers`, ...) and
/// optional extra `pages`/`ranges`. Nothing here is hand-maintained per App: the
/// image list is derived from the Mach-O `LC_LOAD_DYLIB` commands plus the
/// runtime services UIKit opens lazily.
pub fn derive_demand(
    primary: &Path,
    app_executable: &Path,
    overrides: Option<&Path>,
) -> Result<Value> {
    let c = cache::load(primary)?;
    let bytes = super::read(app_executable)?;
    let image = harmonios_format::macho::parse(&bytes)?;
    let mut images: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for dependency in &image.dependencies {
        match c.images.iter().find(|i| i.path == dependency.path) {
            Some(_) => {
                if !images.iter().any(|p| p == &dependency.path) {
                    images.push(dependency.path.clone())
                }
            }
            None => missing.push(dependency.path.clone()),
        }
    }
    if images.is_empty() {
        return Err("App links no image present in the selected cache".into());
    }
    for service in RUNTIME_SERVICE_IMAGES {
        let present = c.images.iter().any(|i| i.path == service);
        if present && !images.iter().any(|p| p == service) {
            images.push(service.to_string())
        }
    }
    let base = overrides.map(json).transpose()?.unwrap_or_else(|| j!({}));
    Ok(build_demand(&c, images, missing, &base))
}

/// Framework closure shared by typical SwiftUI / UIKit apps. Used by the
/// desktop installer to build one device-wide `libhm_ioscache.so` straight
/// from the user's iOS image, before any specific App is known.
pub const STANDARD_APP_IMAGES: [&str; 21] = [
    "/usr/lib/libSystem.B.dylib",
    "/System/Library/Frameworks/Foundation.framework/Foundation",
    "/System/Library/Frameworks/SwiftUI.framework/SwiftUI",
    "/System/Library/Frameworks/UIKit.framework/UIKit",
    "/usr/lib/swift/libswiftCore.dylib",
    "/usr/lib/swift/libswiftCoreAudio.dylib",
    "/usr/lib/swift/libswiftCoreFoundation.dylib",
    "/usr/lib/swift/libswiftCoreImage.dylib",
    "/usr/lib/swift/libswiftCoreLocation.dylib",
    "/usr/lib/swift/libswiftDispatch.dylib",
    "/usr/lib/swift/libswiftMetal.dylib",
    "/usr/lib/swift/libswiftOSLog.dylib",
    "/usr/lib/swift/libswiftObjectiveC.dylib",
    "/usr/lib/swift/libswiftQuartzCore.dylib",
    "/usr/lib/swift/libswiftSpatial.dylib",
    "/usr/lib/swift/libswiftUniformTypeIdentifiers.dylib",
    "/usr/lib/swift/libswiftXPC.dylib",
    "/usr/lib/swift/libswift_Builtin_float.dylib",
    "/usr/lib/swift/libswift_DarwinFoundation2.dylib",
    "/usr/lib/swift/libswiftos.dylib",
    "/usr/lib/swift/libswiftsimd.dylib",
];

/// Build an App-independent cache demand from [`STANDARD_APP_IMAGES`] plus
/// the runtime services UIKit opens lazily. `overrides` carries the same
/// feature switches and optional build-specific extras as [`derive_demand`];
/// build-specific `pages` / `ranges` / `instructionPatches` / `breakpoints`
/// are only applied when `overrides.primaryUUID` is absent or matches.
pub fn derive_standard_demand(primary: &Path, overrides: Option<&Value>) -> Result<Value> {
    let c = cache::load(primary)?;
    if !matches!(c.platform, 2 | 4) || c.os_version < 27 << 16 {
        return Err("expected iOS/watchOS 27+ device cache".into());
    }
    let mut images: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for path in STANDARD_APP_IMAGES.iter().chain(RUNTIME_SERVICE_IMAGES.iter()) {
        if c.images.iter().any(|i| i.path == *path) {
            if !images.iter().any(|p| p == path) {
                images.push((*path).to_string());
            }
        } else {
            missing.push((*path).to_string());
        }
    }
    let is_watch_cache = c
        .images
        .iter()
        .any(|i| i.path == "/System/Library/PrivateFrameworks/Carousel.framework/Carousel");
    if is_watch_cache {
        // watchOS's entire dyld_shared_cache text is compact (~1.8-2.0 GiB, smaller
        // than iOS's 2.7 GiB standard demand). Include every image in the watchOS
        // cache so lazily dlopen()'d Carousel / NanoTimeKit / AlertProvider bundles
        // never hit stripped functions or stubs.
        let mut seen: std::collections::HashSet<String> = images.iter().cloned().collect();
        for img in &c.images {
            if seen.insert(img.path.clone()) {
                images.push(img.path.clone());
            }
        }
    } else {
        // Include all ControlCenter module bundles (~650 KiB total) so SpringBoard's
        // ControlCenterUI instantiates real modules without hitting stripped code,
        // and all PreferenceBundles (e.g. AirPortSettings, BluetoothSettings) so
        // Settings opens Wi-Fi / Bluetooth plugins without hitting stripped Swift
        // metadata accessors.
        for img in &c.images {
            if (img.path.starts_with("/System/Library/ControlCenter/Bundles/")
                || img.path.starts_with("/System/Library/PreferenceBundles/")
                || img.path.starts_with("/System/Library/HIDPlugins/")
                || img.path.contains("BackBoard")
                || img.path.contains("DisplayServices")
                || img.path.contains("CoreDisplay"))
                && !images.iter().any(|p| p == &img.path)
            {
                images.push(img.path.clone());
            }
        }
    }
    if images.is_empty() {
        return Err("selected cache carries none of the standard frameworks".into());
    }
    let mut base = overrides.cloned().unwrap_or_else(|| j!({}));
    let uuid_matches = base["primaryUUID"]
        .as_str()
        .is_none_or(|u| u.eq_ignore_ascii_case(&c.files[0].uuid));
    if !uuid_matches {
        if let Some(obj) = base.as_object_mut() {
            for key in ["pages", "ranges", "instructionPatches", "breakpoints"] {
                obj.remove(key);
            }
        }
    }
    let mut demand = build_demand(&c, images, missing, &base);
    demand["buildSpecificExtras"] = Value::Bool(uuid_matches);
    Ok(demand)
}

fn build_demand(c: &CacheSet, images: Vec<String>, missing: Vec<String>, base: &Value) -> Value {
    let mut demand = j!({
        "primaryUUID": &c.files[0].uuid,
        "dependencies": true,
        "lazyData": base["lazyData"].as_bool().unwrap_or(true),
        "maxProgramHeaderBytes": base["maxProgramHeaderBytes"].as_u64().unwrap_or(16384),
        "headers": base["headers"].as_bool().unwrap_or(true),
        "tlv": base["tlv"].as_bool().unwrap_or(true),
        "objcSelectors": base["objcSelectors"].as_bool().unwrap_or(true),
        "reexports": base["reexports"].as_bool().unwrap_or(true),
        "stubs": base["stubs"].as_bool().unwrap_or(true),
        "images": Value::Array(images.into_iter().map(Value::String).collect()),
        "missingDependencies": Value::Array(missing.into_iter().map(Value::String).collect()),
    });
    for key in ["pages", "ranges", "instructionPatches", "breakpoints"] {
        if let Some(value) = base.get(key) {
            demand[key] = value.clone();
        }
    }
    demand
}

/// Pure-Rust, clang-free build of the device-wide `libhm_ioscache.so` from an
/// iOS 27 `dyld_shared_cache_arm64e` extracted out of the user's IPSW.
/// Writes `<out>/demand.json`, `<out>/libhm_ioscache.so` and `<out>/package.json`.
pub fn build_standard_ioscache(primary: &Path, out: &Path, overrides: Option<&Value>) -> Result<Value> {
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let demand = derive_standard_demand(primary, overrides)?;
    let demand_path = out.join("demand.json");
    write_json(&demand_path, &demand)?;
    let enable_shared_text = overrides
        .and_then(|v| v.get("sharedText"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || std::env::var("HM_SHARED_TEXT_CACHE")
            .ok()
            .as_deref()
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let shared_opts = enable_shared_text.then(SharedTextPackOptions::default);
    pack_with_shared_text(
        primary,
        out,
        Path::new("pure-rust"),
        Some(&demand_path),
        false,
        pacstrip::PacMode::Strip,
        "libhm_ioscache.so",
        shared_opts.as_ref(),
    )
}

/// Read the primary cache UUID without building anything (used to decide
/// whether a previously generated ioscache still matches the selected image).
pub fn cache_primary_uuid(primary: &Path) -> Result<String> {
    Ok(cache::load(primary)?.files[0].uuid.clone())
}

/// Read the sorted, non-overlapping executable (`protection & 4 != 0`) cache
/// offset ranges `[start, end)` already mapped inside a packaged `libhm_ioscache.so`.
pub fn read_ioscache_rx_ranges(ioscache_so: &Path) -> Result<Vec<(u64, u64)>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(ioscache_so)
        .map_err(|e| format!("open ioscache {}: {e}", ioscache_so.display()))?;
    let mut ehdr = [0u8; 64];
    f.read_exact(&mut ehdr).map_err(|e| e.to_string())?;
    if &ehdr[0..4] != b"\x7fELF" || ehdr[4] != 2 {
        return Err("ioscache is not ELF64".into());
    }
    let shoff = u64::from_le_bytes(ehdr[40..48].try_into().unwrap());
    let shentsize = u16::from_le_bytes(ehdr[58..60].try_into().unwrap()) as u64;
    let shnum = u16::from_le_bytes(ehdr[60..62].try_into().unwrap()) as usize;
    if shoff == 0 || shentsize < 64 || shnum == 0 {
        return Err("ioscache missing section headers".into());
    }
    f.seek(SeekFrom::Start(shoff)).map_err(|e| e.to_string())?;
    let mut sh_buf = vec![0u8; (shentsize as usize) * shnum];
    f.read_exact(&mut sh_buf).map_err(|e| e.to_string())?;
    let mut desc_bytes = None;
    for i in 0..shnum {
        let off = i * (shentsize as usize);
        let sh_type = u32::from_le_bytes(sh_buf[off + 4..off + 8].try_into().unwrap());
        let sh_offset = u64::from_le_bytes(sh_buf[off + 24..off + 32].try_into().unwrap());
        let sh_size = u64::from_le_bytes(sh_buf[off + 32..off + 40].try_into().unwrap());
        if sh_type != 1 || !(64..=256 * 1024 * 1024).contains(&sh_size) {
            continue;
        }
        let mut magic = [0u8; 8];
        f.seek(SeekFrom::Start(sh_offset)).map_err(|e| e.to_string())?;
        if f.read_exact(&mut magic).is_ok() && &magic == b"HMCACHE1" {
            let mut raw = vec![0u8; sh_size as usize];
            f.seek(SeekFrom::Start(sh_offset)).map_err(|e| e.to_string())?;
            f.read_exact(&mut raw).map_err(|e| e.to_string())?;
            desc_bytes = Some(raw);
            break;
        }
    }
    let meta = desc_bytes.ok_or("HMCACHE1 descriptor section not found in libhm_ioscache.so")?;
    let count = u64::from_le_bytes(meta[48..56].try_into().unwrap()) as usize;
    if 64 + count * 32 > meta.len() {
        return Err("truncated HMCACHE1 range table".into());
    }
    let mut rx = Vec::new();
    for i in 0..count {
        let p = 64 + i * 32;
        let start = u64::from_le_bytes(meta[p..p + 8].try_into().unwrap());
        let size = u64::from_le_bytes(meta[p + 8..p + 16].try_into().unwrap());
        let prot = u64::from_le_bytes(meta[p + 16..p + 24].try_into().unwrap());
        if (prot & 4) != 0 && size > 0 {
            rx.push((start, start + size));
        }
    }
    rx.sort_unstable();
    Ok(rx)
}

/// Subtract sorted non-overlapping `covered` intervals from `[start, end)`.
fn subtract_intervals(start: u64, end: u64, covered: &[(u64, u64)], out: &mut Vec<(u64, u64)>) {
    let mut cur = start;
    let idx = covered.partition_point(|&(_, cend)| cend <= start);
    for &(cstart, cend) in &covered[idx..] {
        if cstart >= end {
            break;
        }
        if cstart > cur {
            out.push((cur, cstart.min(end)));
        }
        if cend >= end {
            return;
        }
        if cend > cur {
            cur = cend;
        }
    }
    if cur < end {
        out.push((cur, end));
    }
}

/// Compute PAC-stripped + TLS/syscall-rewritten executable cache overlay blocks
/// for all transitive `dyld_shared_cache` dependencies of `exec_path` that are
/// not already mapped executable inside `ioscache_so`.
pub fn compute_missing_cache_overlays(
    exec_path: &Path,
    full_cache_path: &Path,
    ioscache_so: &Path,
) -> Result<Vec<super::elf_builder::CacheOverlayData>> {
    compute_merged_missing_cache_overlays(&[exec_path.to_path_buf()], full_cache_path, ioscache_so)
}

/// Compute the deduplicated union of PAC-stripped + TLS/syscall-rewritten
/// executable cache overlay blocks across multiple iOS executables (`launchd`,
/// `backboardd`, `SpringBoard`, daemons) not already mapped RX in `ioscache_so`.
pub fn compute_merged_missing_cache_overlays(
    exec_paths: &[PathBuf],
    full_cache_path: &Path,
    ioscache_so: &Path,
) -> Result<Vec<super::elf_builder::CacheOverlayData>> {
    let existing_rx = read_ioscache_rx_ranges(ioscache_so)?;
    let c = cache::load(full_cache_path)?;
    let mut by_path: std::collections::HashMap<&str, u64> =
        std::collections::HashMap::with_capacity(c.images.len());
    for img in &c.images {
        by_path.insert(img.path.as_str(), img.address);
    }
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    for exec_path in exec_paths {
        let Ok(exec_bytes) = super::read(exec_path) else {
            continue;
        };
        let Ok(app_image) = harmonios_format::macho::parse(&exec_bytes) else {
            continue;
        };
        for dep in &app_image.dependencies {
            if let Some(&addr) = by_path.get(dep.path.as_str()) {
                queue.push_back(addr);
            }
        }
    }
    let mut missing_spans: Vec<(u64, u64)> = Vec::new();
    let mut code_sections: Vec<(u64, u64, String)> = Vec::new();
    while let Some(addr) = queue.pop_front() {
        if !visited.insert(addr) {
            continue;
        }
        let Ok(meta) = cache::image(&c, addr) else {
            continue;
        };
        let image_path = c
            .images
            .iter()
            .find(|i| i.address == addr)
            .map(|i| i.path.clone())
            .unwrap_or_default();
        for dep in meta.dependencies.iter().chain(meta.reexports.iter()) {
            if let Some(&dep_addr) = by_path.get(dep.as_str()) {
                if !visited.contains(&dep_addr) {
                    queue.push_back(dep_addr);
                }
            }
        }
        for s in &meta.sections {
            if (s.flags & 0x8000_0400) == 0 || s.size == 0 || s.address < c.preferred_base {
                continue;
            }
            let sec_off = s.address - c.preferred_base;
            let page_start = sec_off & !(PAGE - 1);
            let page_end = round(sec_off + s.size);
            let before = missing_spans.len();
            subtract_intervals(page_start, page_end, &existing_rx, &mut missing_spans);
            if missing_spans.len() > before {
                code_sections.push((sec_off, s.size, image_path.clone()));
            }
        }
    }
    if missing_spans.is_empty() {
        return Ok(Vec::new());
    }
    missing_spans.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (s, e) in missing_spans {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                last.1 = last.1.max(e);
                continue;
            }
        }
        merged.push((s, e));
    }
    let rewrite_overlay = |start: u64, bytes: &mut [u8]| {
        let end = start + bytes.len() as u64;
        for &(sec_off, sec_size, ref img_path) in &code_sections {
            let cs = sec_off.max(start);
            let ce = (sec_off + sec_size).min(end);
            if cs >= ce {
                continue;
            }
            let ldra_allowed = pacstrip::ldra_whitelisted(img_path);
            let mut p = ((cs - start) as usize) & !3;
            let p_end = ((ce - start) as usize) & !3;
            while p + 4 <= p_end {
                let w = u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]);
                let mut handled = false;
                if w == 0xd400_1001 {
                    bytes[p..p + 4].copy_from_slice(&0xd429_09a0u32.to_le_bytes());
                    handled = true;
                } else if (w & !31) == 0xd53b_d060 {
                    let reg = w & 31;
                    bytes[p..p + 4].copy_from_slice(&(0xaa12_03e0u32 | reg).to_le_bytes());
                    handled = true;
                } else if (w & !31) == 0xd53b_d040 {
                    let reg = w & 31;
                    bytes[p..p + 4].copy_from_slice(&(0xd280_0000u32 | reg).to_le_bytes());
                    handled = true;
                }
                if !handled && pacstrip::may_contain_pac(w) {
                    if let (Some(rep), Some(class)) = pacstrip::rewrite_word(w) {
                        let is_ldra = matches!(class, "LDRAA" | "LDRAB");
                        if !is_ldra || ldra_allowed {
                            bytes[p..p + 4].copy_from_slice(&rep.to_le_bytes());
                        }
                    }
                }
                p += 4;
            }
        }
    };
    // Split merged intervals at cache mapping boundaries so each `cache::read` succeeds.
    let mut overlays = Vec::with_capacity(merged.len());
    for (start, end) in merged {
        let size = end - start;
        let Ok(mut bytes) = cache::vm(&c, c.preferred_base + start, size as usize) else {
            // Fall back to page-by-page read if a span straddles an unmapped gap.
            let mut cur_start = None;
            let mut cur_bytes = Vec::new();
            let mut off = start;
            while off < end {
                if let Ok(page) = cache::vm(&c, c.preferred_base + off, PAGE as usize) {
                    if cur_start.is_none() {
                        cur_start = Some(off);
                    }
                    cur_bytes.extend_from_slice(&page);
                } else if let Some(cs) = cur_start.take() {
                    rewrite_overlay(cs, &mut cur_bytes);
                    overlays.push(super::elf_builder::CacheOverlayData {
                        cache_offset: cs,
                        bytes: std::mem::take(&mut cur_bytes),
                    });
                }
                off += PAGE;
            }
            if let Some(cs) = cur_start {
                rewrite_overlay(cs, &mut cur_bytes);
                overlays.push(super::elf_builder::CacheOverlayData {
                    cache_offset: cs,
                    bytes: cur_bytes,
                });
            }
            continue;
        };
        rewrite_overlay(start, &mut bytes);
        overlays.push(super::elf_builder::CacheOverlayData {
            cache_offset: start,
            bytes,
        });
    }
    Ok(overlays)
}

/// Extract 16 KiB-aligned, PAC-stripped + TLS/syscall-rewritten RX cache pages
/// containing the specified `(unslid_vm_addr, replacement_words)` patches so a
/// target `.so` (such as `libhm_sys_backboardd.so`) can override just those pages
/// via `MAP_PRIVATE | MAP_FIXED` without altering `libhm_ioscache.so` for apps.
pub fn extract_patched_cache_overlay_pages(
    full_cache_path: &Path,
    patches: &[(u64, Vec<u32>)],
) -> Result<Vec<super::elf_builder::CacheOverlayData>> {
    if patches.is_empty() {
        return Ok(Vec::new());
    }
    let c = cache::load(full_cache_path)?;
    let mut code_sections: Vec<(u64, u64, String)> = Vec::new();
    for img in &c.images {
        let Ok(meta) = cache::image(&c, img.address) else {
            continue;
        };
        for s in &meta.sections {
            if (s.flags & 0x8000_0400) != 0 && s.size > 0 && s.address >= c.preferred_base {
                code_sections.push((s.address - c.preferred_base, s.size, img.path.clone()));
            }
        }
    }

    let mut page_offsets = BTreeSet::new();
    for (addr, words) in patches {
        if *addr < c.preferred_base || words.is_empty() {
            return Err(format!("invalid cache patch address {addr:#x}"));
        }
        let rel = *addr - c.preferred_base;
        let end = rel + (words.len() as u64) * 4;
        let mut p = rel & !(PAGE - 1);
        while p < end {
            page_offsets.insert(p);
            p += PAGE;
        }
    }

    let mut out = Vec::with_capacity(page_offsets.len());
    for page_off in page_offsets {
        let mut bytes = cache::vm(&c, c.preferred_base + page_off, PAGE as usize)?;
        let end = page_off + PAGE;
        for &(sec_off, sec_size, ref img_path) in &code_sections {
            let cs = sec_off.max(page_off);
            let ce = (sec_off + sec_size).min(end);
            if cs >= ce {
                continue;
            }
            let ldra_allowed = pacstrip::ldra_whitelisted(img_path);
            let mut p = ((cs - page_off) as usize) & !3;
            let p_end = ((ce - page_off) as usize) & !3;
            while p + 4 <= p_end {
                let w = u32::from_le_bytes([bytes[p], bytes[p + 1], bytes[p + 2], bytes[p + 3]]);
                let mut handled = false;
                if w == 0xd400_1001 {
                    bytes[p..p + 4].copy_from_slice(&0xd429_09a0u32.to_le_bytes());
                    handled = true;
                } else if (w & !31) == 0xd53b_d060 {
                    let reg = w & 31;
                    bytes[p..p + 4].copy_from_slice(&(0xaa12_03e0u32 | reg).to_le_bytes());
                    handled = true;
                } else if (w & !31) == 0xd53b_d040 {
                    let reg = w & 31;
                    bytes[p..p + 4].copy_from_slice(&(0xd280_0000u32 | reg).to_le_bytes());
                    handled = true;
                }
                if !handled && pacstrip::may_contain_pac(w) {
                    if let (Some(rep), Some(class)) = pacstrip::rewrite_word(w) {
                        let is_ldra = matches!(class, "LDRAA" | "LDRAB");
                        if !is_ldra || ldra_allowed {
                            bytes[p..p + 4].copy_from_slice(&rep.to_le_bytes());
                        }
                    }
                }
                p += 4;
            }
        }
        // Apply caller patches onto this 16 KiB page
        for (addr, words) in patches {
            let rel = *addr - c.preferred_base;
            for (wi, &word) in words.iter().enumerate() {
                let woff = rel + (wi as u64) * 4;
                if woff >= page_off && woff + 4 <= page_off + PAGE {
                    let idx = (woff - page_off) as usize;
                    bytes[idx..idx + 4].copy_from_slice(&word.to_le_bytes());
                }
            }
        }
        out.push(super::elf_builder::CacheOverlayData {
            cache_offset: page_off,
            bytes,
        });
    }
    Ok(out)
}

/// Collect unique `/System/Library/PrivateFrameworks/<Fw>.framework` directory
/// paths referenced by `exec_path` in `full_cache_path`, ordered by BFS
/// proximity (direct dependencies first, then depth-1, etc.) so app-specific
/// PrivateFrameworks (`NotesShared`, `WeatherCore`, `PhotosUIPrivate`, etc.)
/// are always prioritized ahead of deep transitive system frameworks.
pub fn collect_app_framework_dirs(
    exec_path: &Path,
    full_cache_path: &Path,
) -> Result<Vec<String>> {
    let c = cache::load(full_cache_path)?;
    let mut by_path: std::collections::HashMap<&str, u64> =
        std::collections::HashMap::with_capacity(c.images.len());
    for img in &c.images {
        by_path.insert(img.path.as_str(), img.address);
    }
    let exec_bytes = super::read(exec_path)?;
    let app_image = harmonios_format::macho::parse(&exec_bytes)?;
    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut seen_dirs = BTreeSet::new();
    let mut fw_dirs = Vec::new();
    for dep in &app_image.dependencies {
        if let Some(&addr) = by_path.get(dep.path.as_str()) {
            queue.push_back((addr, 0u32));
        }
    }
    while let Some((addr, depth)) = queue.pop_front() {
        if !visited.insert(addr) {
            continue;
        }
        let Ok(meta) = cache::image(&c, addr) else {
            continue;
        };
        if let Some(img) = c.images.iter().find(|i| i.address == addr) {
            if img.path.starts_with("/System/Library/PrivateFrameworks/") {
                if let Some(idx) = img.path.find(".framework/") {
                    let dir = img.path[..idx + ".framework".len()].to_string();
                    if seen_dirs.insert(dir.clone()) {
                        fw_dirs.push(dir);
                    }
                }
            }
        }
        // Cap BFS depth at 3 so we include app-specific and immediate helper
        // PrivateFrameworks without pulling in 1,100 unrelated OS frameworks.
        if depth < 3 {
            for dep in meta.dependencies.iter().chain(meta.reexports.iter()) {
                if let Some(&dep_addr) = by_path.get(dep.as_str()) {
                    if !visited.contains(&dep_addr) {
                        queue.push_back((dep_addr, depth + 1));
                    }
                }
            }
        }
    }
    Ok(fw_dirs)
}

#[cfg(test)]
mod tests {
    #[test]
    fn derives_app_independent_standard_demand_from_real_ios27_cache() {
        let primary = super::super::root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e");
        if !primary.is_file() {
            return; // CI without an extracted iOS 27 image
        }
        let uuid = super::cache_primary_uuid(&primary).unwrap();
        let overrides = serde_json::json!({
            "primaryUUID": "00000000000000000000000000000000",
            "lazyData": true,
            "instructionPatches": [{"offset": "0x4", "expected": "0x0", "replacement": "0x0"}],
        });
        let demand = super::derive_standard_demand(&primary, Some(&overrides)).unwrap();
        assert_eq!(demand["primaryUUID"], uuid);
        assert_eq!(demand["dependencies"], true);
        // Build-specific extras are dropped for a different cache UUID
        assert_eq!(demand["buildSpecificExtras"], false);
        assert!(demand.get("instructionPatches").is_none());
        let images: Vec<&str> = demand["images"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        for required in [
            "/System/Library/Frameworks/UIKit.framework/UIKit",
            "/System/Library/Frameworks/SwiftUI.framework/SwiftUI",
            "/usr/lib/swift/libswiftCore.dylib",
        ] {
            assert!(images.contains(&required), "missing {required}");
        }
    }

    /// Heavy end-to-end check (~5 GB scratch, minutes): run with
    /// `cargo test --lib -- --ignored builds_standard_ioscache_pure_rust`.
    #[test]
    #[ignore]
    fn builds_standard_ioscache_pure_rust_from_real_ios27_cache() {
        let primary = super::super::root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e");
        if !primary.is_file() {
            return;
        }
        let out = std::env::temp_dir().join(format!("hm-ioscache-it-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        let mut overrides: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(super::super::root().join("tools/cache-demand-overrides.json")).unwrap(),
        )
        .unwrap();
        // The workspace copy of the cache has zeroed code pages (see development-state.md),
        // so build-specific instruction patches cannot be verified against it; set
        // HM_IOSCACHE_KEEP_PATCHES=1 when testing against a pristine IPSW extraction.
        if std::env::var_os("HM_IOSCACHE_KEEP_PATCHES").is_none() {
            overrides["primaryUUID"] = serde_json::json!("ffffffffffffffffffffffffffffffff");
        }
        let manifest = super::build_standard_ioscache(&primary, &out, Some(&overrides)).unwrap();
        let lib = out.join("libhm_ioscache.so");
        let size = std::fs::metadata(&lib).unwrap().len();
        println!("libhm_ioscache.so = {size} bytes, selectedBytes = {}", manifest["selectedBytes"]);
        assert!(size > 100 * 1024 * 1024);
        assert_eq!(&std::fs::read(&lib).unwrap()[..4], b"\x7fELF");
        let _ = std::fs::remove_dir_all(&out);
    }

    #[test]
    fn cache_soname_is_a_safe_library_basename() {
        assert!(super::valid_cache_soname("libhm_ioscache.so"));
        assert!(super::valid_cache_soname(
            "libhm_ioscache_full_experiment.so"
        ));
        for name in [
            "../libfoo.so",
            "libfoo.so/bar",
            "libfoo.so;id",
            "foo.so",
            "libfoo",
        ] {
            assert!(!super::valid_cache_soname(name));
        }
    }
    #[test]
    fn full_mode_scans_every_image_and_partial_starts_with_dyld() {
        let images = [0x2000, 0x3000, 0x4000];
        let full = super::initial_image_queue(0x1000, images, true);
        assert_eq!(
            full.into_iter()
                .map(|(address, _)| address)
                .collect::<Vec<_>>(),
            vec![0x1000, 0x2000, 0x3000, 0x4000]
        );
        let partial = super::initial_image_queue(0x1000, images, false);
        assert_eq!(partial.into_iter().collect::<Vec<_>>(), vec![(0x1000, 0)]);
    }
    #[test]
    fn literal_target_decodes_signed_offsets_and_rejects_reserved_form() {
        assert_eq!(super::literal_target(0x1000, 0x1c000100), Some(0x1020));
        assert_eq!(super::literal_target(0x2000, 0x18ffffe0), Some(0x1ffc));
        assert_eq!(super::literal_target(0x1000, 0xdcaf476d), None);
        assert_eq!(super::literal_target(0x1000, 0xd503237f), None);
    }
    use super::*;
    #[test]
    fn branch_targets_are_signed_and_only_direct() {
        assert_eq!(branch(0x1000, 0x17ffffff), Some(0xffc));
        assert_eq!(branch(0x1000, 0x94000004), Some(0x1010));
        assert_eq!(branch(0x1000, 0xd61f0200), None);
    }
    #[test]
    fn selection_cannot_merge_across_rx_mapping_boundaries() {
        let c = CacheSet {
            architecture: "arm64e".into(),
            platform: 2,
            os_version: 27 << 16,
            preferred_base: 0x180000000,
            region_size: 0x10000,
            dyld_header_address: 0,
            dyld_entry_address: 0,
            images: vec![],
            files: vec![harmonios_format::cache::CacheFile {
                path: PathBuf::from("cache"),
                uuid: String::new(),
                size: 0x10000,
                mappings: vec![
                    harmonios_format::cache::Mapping {
                        address: 0x180000000,
                        size: 0x8000,
                        file_offset: 0,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: 0x180008000,
                        size: 0x8000,
                        file_offset: 0x8000,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                ],
            }],
        };
        let ranges = merge(
            &c,
            &[(0x180000000, 0x180004000), (0x18000c000, 0x180010000)],
            true,
        )
        .unwrap();
        assert!(coalesce(&c, ranges, 1).is_err());
    }

    #[test]
    fn fast_svc_stub_encodings_roundtrip() {
        // Test forward and backward branches and ADRP+ADD page/lo12 reconstruction.
        let mut pool = FastSvcStubPool {
            free_gaps: vec![(0x0af7d8000, 0x0afb48000)],
            pages: Vec::new(),
            rewritten_sites: 0,
            max_pages: 4,
        };
        let site_off: u64 = 0x0b4012344;
        let (branch_insn, stub_off) = pool.alloc_stub(site_off).expect("alloc stub");
        assert_eq!(pool.rewritten_sites, 1);
        assert_eq!(pool.pages.len(), 1);
        let page = &pool.pages[0];
        // Decode `b` at site_off -> stub_off
        assert_eq!(branch_insn & 0xfc00_0000, 0x1400_0000);
        let imm26 = (((branch_insn & 0x03ff_ffff) as i32) << 6) >> 6;
        let decoded_target = (site_off as i64) + (imm26 as i64) * 4;
        assert_eq!(decoded_target as u64, stub_off);
        // Decode `adrp x17` + `add x17, x17, #lo12` at stub_off -> site_off + 4
        let slot = (stub_off - page.offset) as usize;
        let adrp = u32::from_le_bytes(page.bytes[slot..slot + 4].try_into().unwrap());
        let add = u32::from_le_bytes(page.bytes[slot + 4..slot + 8].try_into().unwrap());
        let to_common = u32::from_le_bytes(page.bytes[slot + 8..slot + 12].try_into().unwrap());
        assert_eq!(adrp & 0x9f00_001f, 0x9000_0011);
        let immlo = ((adrp >> 29) & 0x3) as i64;
        let immhi = (((((adrp >> 5) & 0x7ffff) as i32) << 13) >> 13) as i64;
        let page_delta = (immhi << 2) | immlo;
        let adrp_base = ((stub_off & !0xfff) as i64 + (page_delta << 12)) as u64;
        assert_eq!(add & 0xffc0_03ff, 0x9100_0231);
        let lo12 = ((add >> 10) & 0xfff) as u64;
        assert_eq!(adrp_base + lo12, site_off + 4);
        // Decode `b common_trampoline` at stub_off + 8 -> page.offset
        let imm26_c = (((to_common & 0x03ff_ffff) as i32) << 6) >> 6;
        assert_eq!(((stub_off + 8) as i64 + (imm26_c as i64) * 4) as u64, page.offset);
    }

    #[test]
    fn elf_verify_accepts_coalesced_same_perm_cache_pt_loads() {
        use sha2::{Digest, Sha256};

        let dir = std::env::temp_dir().join(format!(
            "hm_cache_elf_verify_coalesced_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let p0_bytes = vec![0x11u8; PAGE as usize];
        let p1_bytes = vec![0x22u8; PAGE as usize];
        let p2_bytes = vec![0x33u8; PAGE as usize];
        let p0_path = dir.join("p0.bin");
        let p1_path = dir.join("p1.bin");
        let p2_path = dir.join("p2.bin");
        std::fs::write(&p0_path, &p0_bytes).unwrap();
        std::fs::write(&p1_path, &p1_bytes).unwrap();
        std::fs::write(&p2_path, &p2_bytes).unwrap();

        let pieces = vec![
            super::super::elf_builder::CacheElfPiece {
                cache_offset: 0,
                size: PAGE,
                protection: 5, // R|X (contiguous with piece 1 -> merged into one PT_LOAD)
                path: p0_path,
            },
            super::super::elf_builder::CacheElfPiece {
                cache_offset: PAGE,
                size: PAGE,
                protection: 5, // R|X
                path: p1_path,
            },
            super::super::elf_builder::CacheElfPiece {
                cache_offset: PAGE * 3,
                size: PAGE,
                protection: 1, // R
                path: p2_path,
            },
        ];

        let lib = dir.join("libhm_ioscache.so");
        let region_size = PAGE * 8;
        let summary = super::super::elf_builder::write_cache_elf(
            &lib,
            "libhm_ioscache.so",
            b"HMCACHE1_TEST_DESC",
            b"",
            region_size,
            1,
            &pieces,
        )
        .expect("write_cache_elf must succeed");

        let sha = |b: &[u8]| format!("{:x}", Sha256::digest(b));
        let ranges = vec![
            Range {
                address: 0x180000000,
                offset: 0,
                size: PAGE,
                path: PathBuf::new(),
                file_offset: 0,
                protection: 5,
                initial_protection: 5,
                data_offset: None,
                original_sha256: sha(&p0_bytes),
                packed_sha256: sha(&p0_bytes),
            },
            Range {
                address: 0x180000000 + PAGE,
                offset: PAGE,
                size: PAGE,
                path: PathBuf::new(),
                file_offset: PAGE,
                protection: 5,
                initial_protection: 5,
                data_offset: None,
                original_sha256: sha(&p1_bytes),
                packed_sha256: sha(&p1_bytes),
            },
            Range {
                address: 0x180000000 + PAGE * 3,
                offset: PAGE * 3,
                size: PAGE,
                path: PathBuf::new(),
                file_offset: PAGE * 3,
                protection: 1,
                initial_protection: 1,
                data_offset: None,
                original_sha256: sha(&p2_bytes),
                packed_sha256: sha(&p2_bytes),
            },
        ];

        elf_verify(
            &lib,
            &ranges,
            summary.cache_start,
            region_size,
            summary.data_vaddr,
            None,
        )
        .expect("elf_verify must accept coalesced contiguous same-perm PT_LOADs");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_text_domain_layout_and_package_json_schema_match_ios27_contract() {
        let base = 0x1_8000_0000u64;
        let c = CacheSet {
            architecture: "arm64e".into(),
            platform: 2,
            os_version: 27 << 16,
            preferred_base: base,
            region_size: 0x1_0000_0000,
            dyld_header_address: base,
            dyld_entry_address: base + 0x1000,
            images: vec![],
            files: vec![harmonios_format::cache::CacheFile {
                path: PathBuf::from("cache"),
                uuid: "3530c0a00a3e381199eee499e34f2e4c".into(),
                size: 0x100000,
                mappings: vec![
                    harmonios_format::cache::Mapping {
                        address: base,
                        size: 0x07c0_0000, // 124 MiB __TEXT
                        file_offset: 0,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: base + 0x6000_0000,
                        size: 0x1_0000, // __DATA_CONST (flags=4, no slide info -> shareable)
                        file_offset: 0,
                        max_protection: 3,
                        protection: 3,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 4,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: base + 0x6001_0000,
                        size: 0x2_0000, // __DATA (flags=0 -> private)
                        file_offset: 0,
                        max_protection: 3,
                        protection: 3,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: base + 0xe800_0000,
                        size: 0x1_0000, // sparse Group 2 __AUTH (flags=1 -> private)
                        file_offset: 0,
                        max_protection: 3,
                        protection: 3,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 1,
                        slide_version: None,
                    },
                ],
            }],
        };

        let layout = build_shared_text_domain_layout(&c).unwrap();
        assert_eq!(layout.global_text_base, base);
        assert_eq!(layout.shareable_data_const_ranges.len(), 1);
        assert_eq!(layout.shareable_data_const_ranges[0].start, 0x6000_0000);
        assert_eq!(layout.shareable_data_const_ranges[0].end, 0x6001_0000);
        assert_eq!(layout.private_data_ranges.len(), 2);
        assert_eq!(layout.private_data_ranges[0].compact_offset, 0);
        assert_eq!(layout.private_data_ranges[1].compact_offset, 0x2_0000);
        assert_eq!(layout.private_data_span, 0x3_0000);

        let opts = SharedTextPackOptions::default();
        let meta = SharedTextLayoutMetadata {
            enabled: true,
            version: 1,
            global_text_base: layout.global_text_base,
            nominal_data_base: layout.nominal_data_base,
            private_data_span: layout.private_data_span,
            tls_delta_x18_offset: super::super::shared_text_aot::DEFAULT_OHOS_X18_DATA_DELTA_OFFSET,
            stub_mode: opts.stub_mode.as_metadata_str(),
            ro_const_mirror_required: true,
            private_data_ranges: layout.private_data_ranges,
            shareable_data_const_ranges: layout.shareable_data_const_ranges,
            stub_chunks: vec![],
            audit: Default::default(),
        };
        let v = serde_json::to_value(&meta).unwrap();
        assert_eq!(v["globalTextBase"], base);
        assert_eq!(v["nominalDataBase"], base + 0x6001_0000);
        assert_eq!(v["privateDataSpan"], 0x3_0000);
        assert_eq!(v["tlsDeltaX18Offset"], 0x0ff0);
        assert_eq!(v["stubMode"], "safe_spill");
        assert_eq!(v["roConstMirrorRequired"], true);
        assert_eq!(v["privateDataRanges"][1]["start"], 0xe800_0000u64);
        assert_eq!(v["privateDataRanges"][1]["compactOffset"], 0x2_0000u64);
        assert_eq!(v["shareableDataConstRanges"][0]["kind"], "data_const");
    }

    #[test]
    fn private_data_ranges_segment_granularity_avoids_swiss_cheese_holes() {
        use super::super::shared_text_aot::{
            CacheSegmentKind, CacheSegmentSpan, SharedTextDomainLayout,
        };
        let base = 0x1_8000_0000u64;
        let dc_va = base + 0x6000_0000;
        let data_va = base + 0x6001_0000;
        // 4 pages of __DATA_CONST where only page 0 and page 3 have private rebases
        // (pages 1 and 2 have no private rebases — old page-granularity logic split
        // this into Swiss-cheese holes!). Segment-granularity must keep the entire
        // 64 KiB __DATA_CONST contiguous in private_data_ranges.
        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x0100_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: dc_va,
                    end: dc_va + 4 * PAGE,
                    kind: CacheSegmentKind::DataConst,
                },
                CacheSegmentSpan {
                    start: data_va,
                    end: data_va + 2 * PAGE,
                    kind: CacheSegmentKind::Data,
                },
            ],
            &[
                (dc_va + 0x10, data_va + 0x100),
                (dc_va + 3 * PAGE + 0x20, data_va + 0x200),
            ],
            PAGE,
        );
        assert!(
            layout.shareable_data_const_ranges.is_empty(),
            "__DATA_CONST containing private rebases must not be split into Swiss-cheese shareable holes"
        );
        assert_eq!(layout.private_data_ranges.len(), 2);
        assert_eq!(layout.private_data_ranges[0].start, 0x6000_0000);
        assert_eq!(layout.private_data_ranges[0].end, 0x6001_0000);
        assert_eq!(layout.private_data_ranges[1].start, 0x6001_0000);
        assert_eq!(layout.private_data_ranges[1].end, 0x6001_8000);
        assert_eq!(layout.private_data_span, 6 * PAGE);
        // Every page inside __DATA_CONST must translate contiguously with identical delta
        let delta0 = layout.remap_private_target(dc_va).unwrap() as i64 - dc_va as i64;
        for p in 1..4u64 {
            let va = dc_va + p * PAGE;
            let remapped = layout.remap_private_target(va).unwrap();
            assert_eq!(remapped as i64 - va as i64, delta0);
        }
    }

    #[test]
    fn shared_text_stub_chunks_never_overlap_headers_text_or_data() {
        use super::super::shared_text_aot::{
            encode_adrp, rewrite_text_chunked, CacheSegmentKind, CacheSegmentSpan,
            SharedTextDomainLayout, SharedTextStubMode, SharedTextStubPool, SharedTextTlsSource,
            DEFAULT_OHOS_X18_DATA_DELTA_OFFSET,
        };
        let base = 0x1_8000_0000u64;
        let occupied: Vec<(u64, u64)> = vec![
            (base, base + 0x0002_0000),              // dyld cache header + dylib 0
            (base + 0x0010_0000, base + 0x0012_0000), // dylib 1
            (base + 0x0020_0000, base + 0x0022_0000), // dylib 2
            (base + 0x0100_0000, base + 0x0104_0000), // __DATA_CONST
            (base + 0x0104_0000, base + 0x0108_0000), // __DATA
        ];
        // Compute free gaps between occupied intervals (mirrors pack_with_shared_text)
        let mut gaps = Vec::new();
        let mut cur = base + PAGE;
        for &(s, e) in &occupied {
            if s > cur && s - cur >= PAGE {
                gaps.push((cur, s));
            }
            cur = cur.max(e);
        }
        let layout = SharedTextDomainLayout::build_from_segments(
            base,
            &[
                CacheSegmentSpan {
                    start: base,
                    end: base + 0x0030_0000,
                    kind: CacheSegmentKind::Text,
                },
                CacheSegmentSpan {
                    start: base + 0x0100_0000,
                    end: base + 0x0104_0000,
                    kind: CacheSegmentKind::DataConst,
                },
                CacheSegmentSpan {
                    start: base + 0x0104_0000,
                    end: base + 0x0108_0000,
                    kind: CacheSegmentKind::Data,
                },
            ],
            &[],
            PAGE,
        );
        let mut pool = SharedTextStubPool::new(
            gaps,
            SharedTextTlsSource::X18Offset(DEFAULT_OHOS_X18_DATA_DELTA_OFFSET),
            SharedTextStubMode::SafeSpill,
            16,
        )
        .unwrap();
        for &text_va in &[base + 0x0001_0000, base + 0x0010_0000, base + 0x0020_0000] {
            let mut code = encode_adrp(8, text_va, base + 0x0104_0000)
                .unwrap()
                .to_le_bytes()
                .to_vec();
            let stats = rewrite_text_chunked(&mut code, text_va, &layout, &mut pool).unwrap();
            assert_eq!(stats.rewritten_adrp_count, 1);
        }
        let chunks = pool.into_chunks();
        assert!(!chunks.is_empty());
        for c in &chunks {
            let cs = c.vmaddr;
            let ce = c.vmaddr + c.bytes.len() as u64;
            for &(os, oe) in &occupied {
                assert!(
                    ce <= os || cs >= oe,
                    "stub chunk [{cs:#x}..{ce:#x}) overlaps occupied [{os:#x}..{oe:#x})"
                );
            }
        }
    }

    #[test]
    fn libobjc_msgsend_stubs_retains_full_executable_stub_islands() {
        let base = 0x1_8000_0000u64;
        let c = CacheSet {
            architecture: "arm64e".into(),
            platform: 2,
            os_version: 27 << 16,
            preferred_base: base,
            region_size: 0x1_8000_0000,
            dyld_header_address: base,
            dyld_entry_address: base + 0x1000,
            images: vec![
                harmonios_format::cache::CachedImage {
                    address: base + 0x0800_0000,
                    path: "/usr/lib/objc/libobjcMsgSend.dylib".into(),
                },
                harmonios_format::cache::CachedImage {
                    address: base + 0x0840_4000,
                    path: "/System/Library/Frameworks/Foundation.framework/Foundation".into(),
                },
                // Shard at end of subcache 0 before a large non-exec __DATA gap
                harmonios_format::cache::CachedImage {
                    address: base + 0x6000_0000,
                    path: "/usr/lib/objc/libobjcMsgSend11.dylib".into(),
                },
                harmonios_format::cache::CachedImage {
                    address: base + 0x8040_4000,
                    path: "/System/Library/Frameworks/UIKit.framework/UIKit".into(),
                },
                // Shard matching iOS 27.3 SpringBoard indirect BLR target (+0xb7240)
                harmonios_format::cache::CachedImage {
                    address: base + 0xd000_0000,
                    path: "/usr/lib/objc/libobjcMsgSend21.dylib".into(),
                },
                harmonios_format::cache::CachedImage {
                    address: base + 0xd040_4000,
                    path: "/System/Library/Frameworks/Matter.framework/Matter".into(),
                },
                // Final image in cache (no following image)
                harmonios_format::cache::CachedImage {
                    address: base + 0x1_5800_0000,
                    path: "/usr/lib/objc/libobjcMsgSend35.dylib".into(),
                },
            ],
            files: vec![harmonios_format::cache::CacheFile {
                path: PathBuf::from("synthetic-cache"),
                uuid: "0123456789abcdef0123456789abcdef".into(),
                size: 0x10000,
                mappings: vec![
                    harmonios_format::cache::Mapping {
                        address: base,
                        size: 0x6040_4000, // ends right after libobjcMsgSend11 island
                        file_offset: 0,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: base + 0xd000_0000,
                        size: 0x0400_0000,
                        file_offset: 0,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                    harmonios_format::cache::Mapping {
                        address: base + 0x1_5800_0000,
                        size: 0x0040_4000,
                        file_offset: 0,
                        max_protection: 5,
                        protection: 5,
                        slide_info_offset: 0,
                        slide_info_size: 0,
                        flags: 0,
                        slide_version: None,
                    },
                ],
            }],
        };

        // Pass empty `instructions`: even with ZERO direct B/BL callers scanned,
        // every libobjcMsgSend shard's full executable stub island must be retained.
        let spans = stubs(&c, &[]).unwrap();
        assert_eq!(
            spans,
            vec![
                (base + 0x0800_0000, base + 0x0840_4000),
                // Must clamp to subcache mapping end (0x6040_4000), NOT 0x8040_4000!
                (base + 0x6000_0000, base + 0x6040_4000),
                // Must cover indirect BLR target base + 0xd00b_7240
                (base + 0xd000_0000, base + 0xd040_4000),
                // Must cover final shard even with no following image
                (base + 0x1_5800_0000, base + 0x1_5840_4000),
            ]
        );
        let springboard_target = base + 0xd00b_7240;
        assert!(
            spans
                .iter()
                .any(|&(s, e)| springboard_target >= s && springboard_target < e),
            "indirect BLR stub target must be covered by retained stub island"
        );
    }

    #[test]
    fn synthetic_cache_pack_with_shared_text_end_to_end_roundtrip() {
        use super::super::shared_text_aot::encode_adrp;
        let dir = std::env::temp_dir().join(format!(
            "hm_synthetic_shared_text_pack_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let base = 0x1_8000_0000u64;
        let text_va = base;
        let text_sz = 0x2_0000u64; // 128 KiB (__TEXT: cache header + synthetic dylib)
        let dylib_va = base + PAGE; // 0x1_8000_4000
        let dc_va = base + 0x0010_0000;
        let dc_sz = PAGE;
        let data_va = base + 0x0010_4000;
        let data_sz = PAGE;
        let file_total = (text_sz + dc_sz + data_sz) as usize;
        let mut img = vec![0u8; file_total];

        // 1. Minimal valid dyld_v1arm64e shared cache header at offset 0
        img[0..16].copy_from_slice(b"dyld_v1  arm64e\0");
        let mapping_off = 0x200u32;
        let mapping_cnt = 3u32;
        let images_off = 0x300u32;
        let images_cnt = 1u32;
        let path_off = 0x340u32;
        img[16..20].copy_from_slice(&mapping_off.to_le_bytes());
        img[20..24].copy_from_slice(&mapping_cnt.to_le_bytes());
        img[24..28].copy_from_slice(&images_off.to_le_bytes());
        img[28..32].copy_from_slice(&images_cnt.to_le_bytes());
        img[448..452].copy_from_slice(&images_off.to_le_bytes());
        img[452..456].copy_from_slice(&images_cnt.to_le_bytes());
        img[32..40].copy_from_slice(&base.to_le_bytes()); // dyldBaseAddress
        // uuid at +88..104
        img[88..104].copy_from_slice(&[0x42u8; 16]);
        // dyldInCacheMH (+120), dyldInCacheEntry (+128)
        img[120..128].copy_from_slice(&dylib_va.to_le_bytes());
        img[128..136].copy_from_slice(&(dylib_va + 0x1000).to_le_bytes());
        // platform = 2 (iOS) at +216
        img[216..220].copy_from_slice(&2u32.to_le_bytes());
        // sharedRegionStart (+224), sharedRegionSize (+232)
        img[224..232].copy_from_slice(&base.to_le_bytes());
        img[232..240].copy_from_slice(&(0x0020_0000u64).to_le_bytes());
        // os_version at +364, synthetic non-zero swiftOptsOffset/Size at +376..392
        img[364..368].copy_from_slice(&(27u32 << 16).to_le_bytes());
        img[376..384].copy_from_slice(&0x1000u64.to_le_bytes());
        img[384..392].copy_from_slice(&0x68u64.to_le_bytes());

        // 3 dyld_cache_mapping_info entries (32 bytes each) at mapping_off
        let mappings = [
            (text_va, text_sz, 0u64, 5u32, 5u32),
            (dc_va, dc_sz, text_sz, 3u32, 3u32),
            (data_va, data_sz, text_sz + dc_sz, 3u32, 3u32),
        ];
        for (i, &(addr, sz, foff, maxp, initp)) in mappings.iter().enumerate() {
            let o = mapping_off as usize + i * 32;
            img[o..o + 8].copy_from_slice(&addr.to_le_bytes());
            img[o + 8..o + 16].copy_from_slice(&sz.to_le_bytes());
            img[o + 16..o + 24].copy_from_slice(&foff.to_le_bytes());
            img[o + 24..o + 28].copy_from_slice(&maxp.to_le_bytes());
            img[o + 28..o + 32].copy_from_slice(&initp.to_le_bytes());
        }

        // 1 dyld_cache_image_info (32 bytes) at images_off
        img[images_off as usize..images_off as usize + 8].copy_from_slice(&dylib_va.to_le_bytes());
        img[images_off as usize + 24..images_off as usize + 28]
            .copy_from_slice(&path_off.to_le_bytes());
        let dylib_path = b"/usr/lib/dyld\0";
        img[path_off as usize..path_off as usize + dylib_path.len()].copy_from_slice(dylib_path);

        // 2. Minimal valid Mach-O 64-bit dylinker header at dylib_va (file offset PAGE)
        let mo = PAGE as usize;
        img[mo..mo + 4].copy_from_slice(&0xfeed_facfu32.to_le_bytes()); // MH_MAGIC_64
        img[mo + 4..mo + 8].copy_from_slice(&0x0100_000cu32.to_le_bytes()); // CPU_TYPE_ARM64
        img[mo + 8..mo + 12].copy_from_slice(&0x0000_0002u32.to_le_bytes()); // CPU_SUBTYPE_ARM64E
        img[mo + 12..mo + 16].copy_from_slice(&7u32.to_le_bytes()); // MH_DYLINKER
        img[mo + 16..mo + 20].copy_from_slice(&1u32.to_le_bytes()); // ncmds = 1
        let seg_cmd_size = (72 + 80) as u32; // LC_SEGMENT_64 + 1 section (__text)
        img[mo + 20..mo + 24].copy_from_slice(&seg_cmd_size.to_le_bytes());
        // LC_SEGMENT_64 __TEXT
        let lc = mo + 32;
        img[lc..lc + 4].copy_from_slice(&25u32.to_le_bytes()); // LC_SEGMENT_64
        img[lc + 4..lc + 8].copy_from_slice(&seg_cmd_size.to_le_bytes());
        img[lc + 8..lc + 14].copy_from_slice(b"__TEXT");
        img[lc + 24..lc + 32].copy_from_slice(&dylib_va.to_le_bytes());
        img[lc + 32..lc + 40].copy_from_slice(&PAGE.to_le_bytes());
        img[lc + 40..lc + 48].copy_from_slice(&PAGE.to_le_bytes());
        img[lc + 48..lc + 56].copy_from_slice(&PAGE.to_le_bytes());
        img[lc + 56..lc + 60].copy_from_slice(&5u32.to_le_bytes()); // maxprot
        img[lc + 60..lc + 64].copy_from_slice(&5u32.to_le_bytes()); // initprot
        img[lc + 64..lc + 68].copy_from_slice(&1u32.to_le_bytes()); // nsects = 1
        // Section __text at dylib_va + 0x1000, size 16 bytes
        let sc = lc + 72;
        img[sc..sc + 6].copy_from_slice(b"__text");
        img[sc + 16..sc + 22].copy_from_slice(b"__TEXT");
        img[sc + 32..sc + 40].copy_from_slice(&(dylib_va + 0x1000).to_le_bytes());
        img[sc + 40..sc + 48].copy_from_slice(&16u64.to_le_bytes());
        img[sc + 48..sc + 52].copy_from_slice(&((PAGE + 0x1000) as u32).to_le_bytes());
        img[sc + 64..sc + 68].copy_from_slice(&0x8000_0400u32.to_le_bytes()); // S_ATTR_PURE_INSTRUCTIONS

        // Code at dylib_va + 0x1000: ADRP x8, data_va; ADD x8, x8, #0x10; RET
        let code_va = dylib_va + 0x1000;
        let code_off = mo + 0x1000;
        let adrp = encode_adrp(8, code_va, data_va).unwrap();
        img[code_off..code_off + 4].copy_from_slice(&adrp.to_le_bytes());
        img[code_off + 4..code_off + 8].copy_from_slice(&0x9100_4108u32.to_le_bytes());
        img[code_off + 8..code_off + 12].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
        // Seed __DATA page with recognizable bytes
        img[(text_sz + dc_sz) as usize..(text_sz + dc_sz) as usize + 8]
            .copy_from_slice(b"SYNTHDAT");

        let cache_path = dir.join("dyld_shared_cache_arm64e");
        std::fs::write(&cache_path, &img).unwrap();

        let cfg_path = dir.join("demand.json");
        std::fs::write(
            &cfg_path,
            serde_json::json!({
                "primaryUUID": "42424242424242424242424242424242",
                "images": ["/usr/lib/dyld"],
                "lazyData": true,
                "objcSelectors": false,
                "stubs": false,
                "headers": false,
                "tlv": false,
                "maxProgramHeaderBytes": 16384
            })
            .to_string(),
        )
        .unwrap();

        let out_dir = dir.join("out");
        let manifest = pack_with_shared_text(
            &cache_path,
            &out_dir,
            Path::new("pure-rust"),
            Some(&cfg_path),
            false,
            pacstrip::PacMode::Strip,
            "libhm_ioscache.so",
            Some(&SharedTextPackOptions::default()),
        )
        .expect("synthetic pack_with_shared_text round-trip must succeed");

        assert!(out_dir.join("libhm_ioscache.so").is_file());
        assert!(out_dir.join("package.json").is_file());
        assert_eq!(manifest["dataPaging"], true);
        assert_eq!(manifest["sharedTextLayout"]["enabled"], true);
        assert!(
            manifest["sharedTextLayout"]["privateDataRanges"]
                .as_array()
                .map_or(false, |a| !a.is_empty()),
            "manifest must contain privateDataRanges"
        );
        assert!(
            manifest["sharedTextLayout"]["stubChunks"]
                .as_array()
                .map_or(false, |a| !a.is_empty()),
            "ADRP targeting __DATA must emit at least one stub chunk"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
