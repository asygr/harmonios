//! Bounded chained-pointer decoding and relocation planning for dyld bootstrap.
//! No dependency loading or Objective-C/Swift initialization occurs here.
use super::{range, string, u32le, u64le, DyldInfoData, Image};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Upper bound on fixup/import counts to reject malformed or looping chains
/// while accommodating large C++/Unity/app binaries (e.g. Minecraft has
/// >1,030,000 chained fixups; QQMusic 20.2.1 has >4,910,000 legacy fixups).
const MAX_FIXUP_LOCATIONS: usize = 16_000_000;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Import {
    pub library_ordinal: i32,
    pub name: String,
    pub weak: bool,
    pub addend: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Authentication {
    pub key: u8,
    pub diversity: u16,
    pub address_diversity: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Target {
    Rebase { offset: u64, high8: u8 },
    Bind { import: usize, addend: i64 },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Fixup {
    pub vm_offset: u64,
    pub file_offset: u64,
    pub original: u64,
    pub target: Target,
    pub authentication: Option<Authentication>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub preferred_base: u64,
    pub imports: Vec<Import>,
    pub fixups: Vec<Fixup>,
    pub pointer_formats: BTreeSet<u16>,
}

fn u16le(b: &[u8], at: usize) -> Result<u16, String> {
    Ok(u16::from_le_bytes(range(b, at, 2)?.try_into().unwrap()))
}

fn import_ordinal(value: u32, bits: u32) -> i32 {
    if value > ((1 << bits) - 16) {
        ((value << (32 - bits)) as i32) >> (32 - bits)
    } else {
        value as i32
    }
}

fn read_imports(payload: &[u8], image: &Image) -> Result<Vec<Import>, String> {
    let offset = u32le(payload, 8)? as usize;
    let symbols_offset = u32le(payload, 12)? as usize;
    let count = u32le(payload, 16)? as usize;
    let format = u32le(payload, 20)?;
    if u32le(payload, 24)? != 0 {
        return Err("compressed chained symbols are not supported".into());
    }
    let size = match format {
        1 => 4,
        2 => 8,
        3 => 16,
        _ => return Err("unsupported chained import format".into()),
    };
    if offset < 28 || symbols_offset < 28 || count > MAX_FIXUP_LOCATIONS {
        return Err("invalid chained import table".into());
    }
    let entries = range(
        payload,
        offset,
        count.checked_mul(size).ok_or("import size overflow")?,
    )?;
    let symbols = payload
        .get(symbols_offset..)
        .ok_or("symbols outside fixups payload")?;
    let mut imports = Vec::with_capacity(count);
    for entry in entries.chunks_exact(size) {
        let (ordinal, name, weak, addend) = if format == 3 {
            let value = u64le(entry, 0)?;
            if (value >> 17) & 0x7fff != 0 {
                return Err("reserved import bits are nonzero".into());
            }
            (
                import_ordinal(value as u32 & 0xffff, 16),
                (value >> 32) as usize,
                value & (1 << 16) != 0,
                u64le(entry, 8)? as i64,
            )
        } else {
            let value = u32le(entry, 0)?;
            (
                import_ordinal(value & 255, 8),
                (value >> 9) as usize,
                value & (1 << 8) != 0,
                if format == 2 {
                    u32le(entry, 4)? as i32 as i64
                } else {
                    0
                },
            )
        };
        if ordinal > image.dependencies.len() as i32 || ordinal < -3 {
            return Err("chained import has invalid library ordinal".into());
        }
        let name = string(symbols, name)?;
        if name.is_empty() {
            return Err("empty chained import name".into());
        }
        imports.push(Import {
            library_ordinal: ordinal,
            name,
            weak,
            addend,
        });
    }
    Ok(imports)
}

fn decode_pointer(
    raw: u64,
    format: u16,
    base: u64,
) -> Result<(Target, Option<Authentication>, u64), String> {
    match format {
        2 | 6 => {
            let next = ((raw >> 51) & 0xfff) * 4;
            if raw >> 63 != 0 {
                if (raw >> 32) & 0x7ffff != 0 {
                    return Err("reserved bind bits are nonzero".into());
                }
                Ok((
                    Target::Bind {
                        import: (raw & 0xffffff) as usize,
                        addend: ((raw >> 24) & 255) as i64,
                    },
                    None,
                    next,
                ))
            } else {
                if (raw >> 44) & 0x7f != 0 {
                    return Err("reserved rebase bits are nonzero".into());
                }
                let value = raw & ((1 << 36) - 1);
                let offset = if format == 2 {
                    value.checked_sub(base).ok_or("rebase target below image")?
                } else {
                    value
                };
                Ok((
                    Target::Rebase {
                        offset,
                        high8: ((raw >> 36) & 255) as u8,
                    },
                    None,
                    next,
                ))
            }
        }
        1 | 9 | 12 => {
            let next = ((raw >> 51) & 0x7ff) * 8;
            let auth = raw >> 63 != 0;
            let bind = (raw >> 62) & 1 != 0;
            let authentication = auth.then_some(Authentication {
                diversity: (raw >> 32) as u16,
                address_diversity: raw & (1 << 48) != 0,
                key: ((raw >> 49) & 3) as u8,
            });
            if bind {
                let width = if format == 12 { 24 } else { 16 };
                let ordinal = (raw & ((1 << width) - 1)) as usize;
                if raw & ((0xffff_ffffu64) ^ ((1 << width) - 1)) != 0 {
                    return Err("reserved ARM64e bind bits are nonzero".into());
                }
                let addend = if auth { 0 } else { ((raw << 13) as i64) >> 45 };
                Ok((
                    Target::Bind {
                        import: ordinal,
                        addend,
                    },
                    authentication,
                    next,
                ))
            } else {
                let value = raw & if auth { 0xffff_ffff } else { (1 << 43) - 1 };
                let offset = if format == 1 && !auth {
                    value.checked_sub(base).ok_or("ARM64e target below image")?
                } else {
                    value
                };
                let high8 = if auth { 0 } else { ((raw >> 43) & 255) as u8 };
                Ok((Target::Rebase { offset, high8 }, authentication, next))
            }
        }
        _ => Err(format!("unsupported chained pointer format {format}")),
    }
}

pub fn parse(bytes: &[u8], image: &Image) -> Result<Plan, String> {
    let base = image
        .segments
        .iter()
        .find(|s| s.name == "__TEXT")
        .ok_or("fixups require __TEXT")?
        .vm_address;
    let mut plan = Plan {
        preferred_base: base,
        ..Default::default()
    };
    let Some(command) = &image.chained_fixups_data else {
        if let Some(dyld_info) = &image.legacy_dyld_info_data {
            return parse_legacy_dyld_info(bytes, image, dyld_info, base);
        }
        return Ok(plan);
    };
    let file = range(bytes, image.slice_offset, image.slice_size)?;
    let payload = range(file, command.file_offset as usize, command.size as usize)?;
    range(payload, 0, 28)?;
    if u32le(payload, 0)? != 0 {
        return Err("unsupported chained fixup version".into());
    }
    plan.imports = read_imports(payload, image)?;
    let starts = u32le(payload, 4)? as usize;
    if starts < 28 {
        return Err("chained starts overlap fixup header".into());
    }
    let count = u32le(payload, starts)? as usize;
    if count > image.segments.len() {
        return Err("chained segment count exceeds load commands".into());
    }
    range(payload, starts + 4, count * 4)?;
    let est_pages: usize = image
        .segments
        .iter()
        .take(count)
        .map(|s| (s.file_size / 0x4000) as usize)
        .sum();
    let mut visited = HashSet::with_capacity((est_pages * 16).clamp(64, 65_536));
    for (index, segment) in image.segments.iter().take(count).enumerate() {
        let relative = u32le(payload, starts + 4 + index * 4)? as usize;
        if relative == 0 {
            continue;
        }
        if relative < 4 + count * 4 {
            return Err("chained segment starts overlap offset table".into());
        }
        let at = starts
            .checked_add(relative)
            .ok_or("chained starts overflow")?;
        let size = u32le(payload, at)? as usize;
        let data = range(payload, at, size)?;
        range(data, 0, 22)?;
        let page_size = u16le(data, 4)? as usize;
        let format = u16le(data, 6)?;
        let segment_offset = u64le(data, 8)?;
        let pages = u16le(data, 20)? as usize;
        if !matches!(page_size, 0x1000 | 0x4000) || !matches!(format, 1 | 2 | 6 | 9 | 12) {
            return Err("unsupported chained page or pointer format".into());
        }
        if segment.vm_address.checked_sub(base) != Some(segment_offset)
            || segment.protection & 2 == 0
            || pages > segment.vm_size.div_ceil(page_size as u64) as usize
        {
            return Err("invalid chained segment VM layout".into());
        }
        range(data, 22, pages * 2)?;
        plan.pointer_formats.insert(format);
        for page in 0..pages {
            let value = u16le(data, 22 + page * 2)?;
            if value == 0xffff {
                continue;
            }
            let mut chains = vec![];
            if value & 0x8000 != 0 {
                let mut overflow = (value & 0x7fff) as usize;
                if overflow < pages {
                    return Err("multi-start chain overlaps page table".into());
                }
                loop {
                    let start = u16le(data, 22 + overflow * 2)?;
                    chains.push(start & 0x7fff);
                    overflow += 1;
                    if start & 0x8000 != 0 {
                        break;
                    }
                }
            } else {
                chains.push(value);
            }
            for start in chains {
                let mut offset = start as u64;
                loop {
                    if offset & 3 != 0 || offset + 8 > page_size as u64 {
                        return Err("fixup chain escapes page".into());
                    }
                    let within = page as u64 * page_size as u64 + offset;
                    if within + 8 > segment.file_size {
                        return Err("fixup escapes segment file bytes".into());
                    }
                    let vm_offset = segment_offset + within;
                    if plan.fixups.len() >= MAX_FIXUP_LOCATIONS || !visited.insert(vm_offset) {
                        return Err("duplicate or excessive fixup locations".into());
                    }
                    let file_offset = segment.file_offset + within;
                    let raw = u64le(file, file_offset as usize)?;
                    let (target, authentication, next) = decode_pointer(raw, format, base)?;
                    match target {
                        Target::Bind { import, .. } if import >= plan.imports.len() => {
                            return Err("fixup bind ordinal outside import table".into())
                        }
                        Target::Rebase { offset, .. } => {
                            let _ = base.checked_add(offset).ok_or("rebase address overflow")?;
                            // Match Apple dyld: chained rebase entries apply `*slot = base + slide + offset`
                            // without requiring the unslid target to fall inside mapped segments.
                            // System daemons such as adid and fairplaydeviceidentityd store non-segment
                            // arithmetic offsets in __DATA_CONST chained rebase slots.
                        }
                        _ => {}
                    }
                    plan.fixups.push(Fixup {
                        vm_offset,
                        file_offset,
                        original: raw,
                        target,
                        authentication,
                    });
                    if next == 0 {
                        break;
                    }
                    offset += next;
                }
            }
        }
    }
    Ok(plan)
}

fn read_uleb128(data: &[u8], pos: &mut usize) -> Result<u64, String> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos).ok_or("truncated uleb128")?;
        *pos += 1;
        let slice = (byte & 0x7f) as u64;
        if shift >= 64 || (shift == 63 && slice > 1) {
            return Err("uleb128 overflow".into());
        }
        result |= slice << shift;
        if byte & 0x80 == 0 {
            return Ok(result);
        }
        shift += 7;
    }
}

fn read_sleb128(data: &[u8], pos: &mut usize) -> Result<i64, String> {
    let mut result = 0i64;
    let mut shift = 0u32;
    let mut byte;
    loop {
        byte = *data.get(*pos).ok_or("truncated sleb128")?;
        *pos += 1;
        if shift >= 64 {
            return Err("sleb128 overflow".into());
        }
        result |= ((byte & 0x7f) as i64) << shift;
        shift += 7;
        if byte & 0x80 == 0 {
            break;
        }
    }
    if shift < 64 && (byte & 0x40) != 0 {
        result |= !0i64 << shift;
    }
    Ok(result)
}

fn read_cstr(data: &[u8], pos: &mut usize) -> Result<String, String> {
    let tail = data.get(*pos..).ok_or("truncated bind symbol")?;
    let end = tail
        .iter()
        .position(|&b| b == 0)
        .ok_or("unterminated bind symbol")?;
    let s = String::from_utf8(tail[..end].to_vec()).map_err(|_| "invalid UTF-8 bind symbol")?;
    *pos += end + 1;
    Ok(s)
}

fn parse_legacy_dyld_info(
    bytes: &[u8],
    image: &Image,
    info: &DyldInfoData,
    base: u64,
) -> Result<Plan, String> {
    let file = range(bytes, image.slice_offset, image.slice_size)?;
    let mut plan = Plan {
        preferred_base: base,
        ..Default::default()
    };
    let mut slot_index: HashMap<u64, usize> = HashMap::new();
    let mut import_index: BTreeMap<(i32, String, bool), usize> = BTreeMap::new();

    let mut intern_import = |plan: &mut Plan, ordinal: i32, name: String, weak: bool| -> Result<usize, String> {
        if ordinal > image.dependencies.len() as i32 || ordinal < -3 {
            return Err(format!("legacy bind has invalid library ordinal {ordinal}"));
        }
        let key = (ordinal, name, weak);
        if let Some(&idx) = import_index.get(&key) {
            return Ok(idx);
        }
        let idx = plan.imports.len();
        plan.imports.push(Import {
            library_ordinal: key.0,
            name: key.1.clone(),
            weak: key.2,
            addend: 0,
        });
        import_index.insert(key, idx);
        Ok(idx)
    };

    // 1. Decode REBASE opcodes
    if info.rebase.size > 0 {
        let stream = range(file, info.rebase.file_offset as usize, info.rebase.size as usize)?;
        let mut pos = 0usize;
        let mut kind = 0u8;
        let mut seg_idx = 0usize;
        let mut seg_off = 0u64;
        let mut emit_rebase = |seg_idx: usize, seg_off: u64, kind: u8| -> Result<(), String> {
            if kind != 1 {
                return Err(format!("unsupported legacy rebase type {kind}"));
            }
            let seg = image
                .segments
                .get(seg_idx)
                .ok_or("legacy rebase segment out of range")?;
            if seg_off.checked_add(8).filter(|&e| e <= seg.file_size).is_none() {
                return Err("legacy rebase escapes segment file bytes".into());
            }
            let vm_offset = seg
                .vm_address
                .checked_sub(base)
                .and_then(|s| s.checked_add(seg_off))
                .ok_or("legacy rebase vm_offset overflow")?;
            let file_offset = seg.file_offset + seg_off;
            let raw = u64le(file, file_offset as usize)?;
            let high8 = (raw >> 56) as u8;
            let addr = raw & 0x00ff_ffff_ffff_ffff;
            let offset = addr
                .checked_sub(base)
                .ok_or("legacy rebase target below image")?;
            // Match Apple dyld: legacy REBASE_TYPE_POINTER applies `*slot += slide`
            // without requiring the unslid target to fall inside mapped segments.
            // Some commercial/obfuscated binaries (e.g. iBox Player, AliyunPlayer)
            // contain such rebase entries.
            let fixup = Fixup {
                vm_offset,
                file_offset,
                original: raw,
                target: Target::Rebase { offset, high8 },
                authentication: None,
            };
            if let Some(&idx) = slot_index.get(&vm_offset) {
                plan.fixups[idx] = fixup;
            } else {
                if plan.fixups.len() >= MAX_FIXUP_LOCATIONS {
                    return Err("excessive legacy fixup locations".into());
                }
                let idx = plan.fixups.len();
                plan.fixups.push(fixup);
                slot_index.insert(vm_offset, idx);
            }
            Ok(())
        };

        while pos < stream.len() {
            let b = stream[pos];
            pos += 1;
            let op = b & 0xf0;
            let imm = b & 0x0f;
            match op {
                0x00 => break,
                0x10 => kind = imm,
                0x20 => {
                    seg_idx = imm as usize;
                    seg_off = read_uleb128(stream, &mut pos)?;
                }
                0x30 => seg_off = seg_off.wrapping_add(read_uleb128(stream, &mut pos)?),
                0x40 => seg_off = seg_off.wrapping_add((imm as u64) * 8),
                0x50 => {
                    for _ in 0..imm {
                        emit_rebase(seg_idx, seg_off, kind)?;
                        seg_off = seg_off.wrapping_add(8);
                    }
                }
                0x60 => {
                    let count = read_uleb128(stream, &mut pos)?;
                    if count > MAX_FIXUP_LOCATIONS as u64 {
                        return Err("excessive legacy rebase repeat count".into());
                    }
                    for _ in 0..count {
                        emit_rebase(seg_idx, seg_off, kind)?;
                        seg_off = seg_off.wrapping_add(8);
                    }
                }
                0x70 => {
                    emit_rebase(seg_idx, seg_off, kind)?;
                    let skip = read_uleb128(stream, &mut pos)?;
                    seg_off = seg_off.wrapping_add(8).wrapping_add(skip);
                }
                0x80 => {
                    let count = read_uleb128(stream, &mut pos)?;
                    let skip = read_uleb128(stream, &mut pos)?;
                    if count > MAX_FIXUP_LOCATIONS as u64 {
                        return Err("excessive legacy rebase stride count".into());
                    }
                    for _ in 0..count {
                        emit_rebase(seg_idx, seg_off, kind)?;
                        seg_off = seg_off
                            .checked_add(8)
                            .and_then(|v| v.checked_add(skip))
                            .ok_or("legacy rebase stride overflow")?;
                    }
                }
                _ => return Err(format!("unsupported legacy rebase opcode {op:#x}")),
            }
        }
    }

    // 2. Decode BIND and LAZY_BIND opcodes
    for (region, is_lazy) in [(&info.bind, false), (&info.lazy_bind, true)] {
        if region.size == 0 {
            continue;
        }
        let stream = range(file, region.file_offset as usize, region.size as usize)?;
        let mut pos = 0usize;
        let mut ordinal = 0i32;
        let mut symbol = String::new();
        let mut weak = false;
        let mut kind = 1u8;
        let mut addend = 0i64;
        let mut seg_idx = 0usize;
        let mut seg_off = 0u64;

        while pos < stream.len() {
            let b = stream[pos];
            pos += 1;
            let op = b & 0xf0;
            let imm = b & 0x0f;
            let mut do_bind = |plan: &mut Plan, seg_idx: usize, seg_off: u64| -> Result<(), String> {
                if kind != 1 {
                    return Err(format!("unsupported legacy bind type {kind}"));
                }
                let seg = image
                    .segments
                    .get(seg_idx)
                    .ok_or("legacy bind segment out of range")?;
                if seg_off.checked_add(8).filter(|&e| e <= seg.file_size).is_none() {
                    return Err("legacy bind escapes segment file bytes".into());
                }
                let vm_offset = seg
                    .vm_address
                    .checked_sub(base)
                    .and_then(|s| s.checked_add(seg_off))
                    .ok_or("legacy bind vm_offset overflow")?;
                let file_offset = seg.file_offset + seg_off;
                let raw = u64le(file, file_offset as usize)?;
                let import = intern_import(plan, ordinal, symbol.clone(), weak)?;
                let fixup = Fixup {
                    vm_offset,
                    file_offset,
                    original: raw,
                    target: Target::Bind { import, addend },
                    authentication: None,
                };
                if let Some(&idx) = slot_index.get(&vm_offset) {
                    plan.fixups[idx] = fixup;
                } else {
                    if plan.fixups.len() >= MAX_FIXUP_LOCATIONS {
                        return Err("excessive legacy fixup locations".into());
                    }
                    let idx = plan.fixups.len();
                    plan.fixups.push(fixup);
                    slot_index.insert(vm_offset, idx);
                }
                Ok(())
            };

            match op {
                0x00 => {
                    if !is_lazy {
                        break;
                    }
                    ordinal = 0;
                    symbol.clear();
                    weak = false;
                    kind = 1;
                    addend = 0;
                }
                0x10 => ordinal = imm as i32,
                0x20 => ordinal = read_uleb128(stream, &mut pos)? as i32,
                0x30 => {
                    ordinal = if imm == 0 {
                        0
                    } else {
                        ((0xf0u8 | imm) as i8) as i32
                    };
                }
                0x40 => {
                    weak = (imm & 1) != 0;
                    symbol = read_cstr(stream, &mut pos)?;
                }
                0x50 => kind = imm,
                0x60 => addend = read_sleb128(stream, &mut pos)?,
                0x70 => {
                    seg_idx = imm as usize;
                    seg_off = read_uleb128(stream, &mut pos)?;
                }
                0x80 => seg_off = seg_off.wrapping_add(read_uleb128(stream, &mut pos)?),
                0x90 => {
                    do_bind(&mut plan, seg_idx, seg_off)?;
                    seg_off = seg_off.wrapping_add(8);
                }
                0xa0 => {
                    do_bind(&mut plan, seg_idx, seg_off)?;
                    let skip = read_uleb128(stream, &mut pos)?;
                    seg_off = seg_off.wrapping_add(8).wrapping_add(skip);
                }
                0xb0 => {
                    do_bind(&mut plan, seg_idx, seg_off)?;
                    seg_off = seg_off.wrapping_add(8 + (imm as u64) * 8);
                }
                0xc0 => {
                    let count = read_uleb128(stream, &mut pos)?;
                    let skip = read_uleb128(stream, &mut pos)?;
                    if count > MAX_FIXUP_LOCATIONS as u64 {
                        return Err("excessive legacy bind stride count".into());
                    }
                    for _ in 0..count {
                        do_bind(&mut plan, seg_idx, seg_off)?;
                        seg_off = seg_off
                            .checked_add(8)
                            .and_then(|v| v.checked_add(skip))
                            .ok_or("legacy bind stride overflow")?;
                    }
                }
                _ => return Err(format!("unsupported legacy bind opcode {op:#x}")),
            }
        }
    }

    Ok(plan)
}

impl Plan {
    /// Resolve all pointers before any writes. Missing imports and PAC support fail atomically.
    pub fn resolve(
        &self,
        mapped_base: u64,
        bindings: &[Option<u64>],
        mut sign: impl FnMut(u64, u64, &Authentication) -> Result<u64, String>,
    ) -> Result<Vec<(u64, u64)>, String> {
        let mut writes = Vec::with_capacity(self.fixups.len());
        for fixup in &self.fixups {
            let value = match fixup.target {
                Target::Rebase { offset, high8 } => {
                    mapped_base
                        .checked_add(offset)
                        .ok_or("relocated target overflow")?
                        | ((high8 as u64) << 56)
                }
                Target::Bind { import, addend } => {
                    let dependency = self
                        .imports
                        .get(import)
                        .ok_or("bind refers to absent import")?;
                    let target = match bindings.get(import).copied().flatten() {
                        Some(value) => value,
                        None if dependency.weak => 0,
                        None => return Err(format!("unresolved import {}", dependency.name)),
                    };
                    target
                        .checked_add_signed(dependency.addend)
                        .and_then(|v| v.checked_add_signed(addend))
                        .ok_or("bound symbol addend overflow")?
                }
            };
            let location = mapped_base
                .checked_add(fixup.vm_offset)
                .ok_or("fixup location overflow")?;
            let value = if let Some(authentication) = &fixup.authentication {
                if value == 0 {
                    0
                } else {
                    sign(value, location, authentication)?
                }
            } else {
                value
            };
            writes.push((fixup.vm_offset, value));
        }
        Ok(writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macho::{DyldInfoData, Image, LinkeditData, Segment};

    #[test]
    fn legacy_dyld_info_decodes_rebase_bind_and_lazy_bind() {
        // Synthetic image with __TEXT (0x1_0000_0000..0x1_0000_4000) and
        // __DATA (0x1_0000_4000..0x1_0000_8000), plus __LINKEDIT opcodes.
        let mut file = vec![0u8; 0x9000];
        let base = 0x1_0000_0000u64;
        // Put two raw pointers in __DATA at offset 0x4000 and 0x4008 for rebase.
        file[0x4000..0x4008].copy_from_slice(&(base + 0x1234).to_le_bytes());
        file[0x4008..0x4010].copy_from_slice(&((0xab_u64 << 56) | (base + 0x2000)).to_le_bytes());

        // Rebase opcodes at file offset 0x8000:
        // SET_TYPE_IMM(POINTER=1), SET_SEGMENT_AND_OFFSET_ULEB(seg=1, off=0),
        // DO_REBASE_IMM_TIMES(2), DONE
        let rebase_ops: &[u8] = &[0x11, 0x21, 0x00, 0x52, 0x00];
        file[0x8000..0x8000 + rebase_ops.len()].copy_from_slice(rebase_ops);

        // Bind opcodes at file offset 0x8100:
        // SET_DYLIB_ORDINAL_IMM(1), SET_SYMBOL_TRAILING_FLAGS_IMM(0, "_objc_msgSend\0"),
        // SET_TYPE_IMM(1), SET_SEGMENT_AND_OFFSET_ULEB(seg=1, off=0x10),
        // DO_BIND, DONE
        let mut bind_ops = vec![0x11, 0x40];
        bind_ops.extend_from_slice(b"_objc_msgSend\0");
        bind_ops.extend_from_slice(&[0x51, 0x71, 0x10, 0x90, 0x00]);
        file[0x8100..0x8100 + bind_ops.len()].copy_from_slice(&bind_ops);

        // Lazy bind opcodes at file offset 0x8200:
        // SET_SEGMENT_AND_OFFSET_ULEB(seg=1, off=0x18), SET_DYLIB_ORDINAL_IMM(2),
        // SET_SYMBOL_TRAILING_FLAGS_IMM(0, "_malloc\0"), DO_BIND, DONE
        let mut lazy_ops = vec![0x71, 0x18, 0x12, 0x40];
        lazy_ops.extend_from_slice(b"_malloc\0");
        lazy_ops.extend_from_slice(&[0x90, 0x00]);
        file[0x8200..0x8200 + lazy_ops.len()].copy_from_slice(&lazy_ops);

        let image = Image {
            architecture: "arm64",
            cpu_subtype: 0,
            file_type: 2,
            slice_offset: 0,
            slice_size: file.len(),
            entry_file_offset: Some(0x1000),
            entry_vm_address: Some(base + 0x1000),
            entry_command: Some("LC_MAIN"),
            flags: 0,
            mapped_vm_span: 0x8000,
            interpreter: None,
            minimum_os: Some("12.0.0".into()),
            platform: Some(2),
            encrypted: false,
            chained_fixups: false,
            chained_fixups_data: None,
            exports_trie: false,
            legacy_dyld_info: true,
            legacy_dyld_info_data: Some(DyldInfoData {
                rebase: LinkeditData {
                    file_offset: 0x8000,
                    size: rebase_ops.len() as u32,
                },
                bind: LinkeditData {
                    file_offset: 0x8100,
                    size: bind_ops.len() as u32,
                },
                weak_bind: LinkeditData {
                    file_offset: 0,
                    size: 0,
                },
                lazy_bind: LinkeditData {
                    file_offset: 0x8200,
                    size: lazy_ops.len() as u32,
                },
                export: LinkeditData {
                    file_offset: 0,
                    size: 0,
                },
            }),
            segments: vec![
                Segment {
                    name: "__TEXT".into(),
                    vm_address: base,
                    vm_size: 0x4000,
                    file_offset: 0,
                    file_size: 0x4000,
                    protection: 5,
                },
                Segment {
                    name: "__DATA".into(),
                    vm_address: base + 0x4000,
                    vm_size: 0x4000,
                    file_offset: 0x4000,
                    file_size: 0x4000,
                    protection: 3,
                },
            ],
            sections: vec![],
            dependencies: vec![
                crate::macho::Dependency {
                    path: "/usr/lib/libobjc.A.dylib".into(),
                    weak: false,
                    reexport: false,
                },
                crate::macho::Dependency {
                    path: "/usr/lib/libSystem.B.dylib".into(),
                    weak: false,
                    reexport: false,
                },
            ],
            rpaths: vec![],
            undefined_symbols: vec![],
        };

        let plan = parse(&file, &image).expect("legacy dyld info should parse");
        assert_eq!(plan.preferred_base, base);
        assert_eq!(plan.imports.len(), 2);
        assert_eq!(plan.imports[0].name, "_objc_msgSend");
        assert_eq!(plan.imports[0].library_ordinal, 1);
        assert_eq!(plan.imports[1].name, "_malloc");
        assert_eq!(plan.imports[1].library_ordinal, 2);
        assert_eq!(plan.fixups.len(), 4);

        assert_eq!(plan.fixups[0].vm_offset, 0x4000);
        assert!(matches!(
            plan.fixups[0].target,
            Target::Rebase {
                offset: 0x1234,
                high8: 0
            }
        ));
        assert_eq!(plan.fixups[1].vm_offset, 0x4008);
        assert!(matches!(
            plan.fixups[1].target,
            Target::Rebase {
                offset: 0x2000,
                high8: 0xab
            }
        ));
        assert_eq!(plan.fixups[2].vm_offset, 0x4010);
        assert!(matches!(
            plan.fixups[2].target,
            Target::Bind {
                import: 0,
                addend: 0
            }
        ));
        assert_eq!(plan.fixups[3].vm_offset, 0x4018);
        assert!(matches!(
            plan.fixups[3].target,
            Target::Bind {
                import: 1,
                addend: 0
            }
        ));
    }

    #[test]
    fn rejects_legacy_bind_wrapping_skip_dos() {
        let base = 0x1_0000_0000u64;
        let mut file = vec![0u8; 0x9000];
        let mut bind_ops = vec![0x11, 0x40];
        bind_ops.extend_from_slice(b"_sym\0");
        bind_ops.extend_from_slice(&[0x71, 0x00, 0xc0, 100]);
        let mut v = u64::MAX - 7;
        loop {
            let byte = (v & 0x7f) as u8;
            v >>= 7;
            bind_ops.push(if v != 0 { byte | 0x80 } else { byte });
            if v == 0 {
                break;
            }
        }
        bind_ops.push(0x00);
        file[0x8000..0x8000 + bind_ops.len()].copy_from_slice(&bind_ops);

        let image = Image {
            architecture: "arm64",
            cpu_subtype: 0,
            file_type: 2,
            slice_offset: 0,
            slice_size: file.len(),
            entry_file_offset: Some(0x1000),
            entry_vm_address: Some(base + 0x1000),
            entry_command: Some("LC_MAIN"),
            flags: 0,
            mapped_vm_span: 0x8000,
            interpreter: None,
            minimum_os: Some("12.0.0".into()),
            platform: Some(2),
            encrypted: false,
            chained_fixups: false,
            chained_fixups_data: None,
            exports_trie: false,
            legacy_dyld_info: true,
            legacy_dyld_info_data: Some(DyldInfoData {
                rebase: crate::macho::LinkeditData { file_offset: 0, size: 0 },
                bind: crate::macho::LinkeditData {
                    file_offset: 0x8000,
                    size: bind_ops.len() as u32,
                },
                weak_bind: crate::macho::LinkeditData { file_offset: 0, size: 0 },
                lazy_bind: crate::macho::LinkeditData { file_offset: 0, size: 0 },
                export: crate::macho::LinkeditData { file_offset: 0, size: 0 },
            }),
            segments: vec![
                crate::macho::Segment {
                    name: "__TEXT".into(),
                    vm_address: base,
                    vm_size: 0x4000,
                    file_offset: 0,
                    file_size: 0x4000,
                    protection: 5,
                },
                crate::macho::Segment {
                    name: "__DATA".into(),
                    vm_address: base + 0x4000,
                    vm_size: 0x4000,
                    file_offset: 0x4000,
                    file_size: 0x4000,
                    protection: 3,
                },
            ],
            sections: vec![],
            dependencies: vec![crate::macho::Dependency {
                path: "/usr/lib/libSystem.B.dylib".into(),
                weak: false,
                reexport: false,
            }],
            rpaths: vec![],
            undefined_symbols: vec![],
        };
        let err = parse(&file, &image).unwrap_err();
        assert!(err.contains("overflow"), "unexpected error: {err}");
    }
}
