use super::cache::{self, u32le, u64le};
use super::{hash, read, root, write, write_json, Result};
const VWT_ADDRESS_BRK: u32 = 0xd42a0020;
use harmonios_format::{
    cache::CacheSet,
    macho::{
        self,
        fixups::{Fixup, Plan, Target},
        Image,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
    path::Path,
};
fn span(a: u64, n: u64, b: u64, len: u64) -> bool {
    a >= b
        && a.checked_add(n)
            .zip(b.checked_add(len))
            .is_some_and(|(e, l)| e <= l)
}
fn section<'a>(m: &'a Image, a: u64, n: u64, name: &str) -> Option<&'a macho::Section> {
    m.sections.iter().find(|s| {
        (s.segment_name == "__TEXT" || s.segment_name == "__RODATA")
            && (s.name == name || (name == "__constg_swiftt" && s.name == "__const"))
            && span(a, n, s.vm_address, s.size)
    })
}
fn bytes<'a>(b: &'a [u8], m: &Image, a: u64, n: usize, name: &str) -> Result<&'a [u8]> {
    let s = section(m, a, n as u64, name)
        .ok_or_else(|| format!("Swift reference outside {name}: {a:#x}"))?;
    let off = m.slice_offset + s.file_offset as usize + (a - s.vm_address) as usize;
    b.get(off..off + n)
        .ok_or_else(|| "truncated Swift section".into())
}
fn words(b: &[u8], m: &Image, a: u64, n: usize, name: &str) -> Result<Vec<u32>> {
    bytes(b, m, a, n * 4, name)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|x| u32le(x, 0))
        .collect()
}
fn signed(x: u32, bits: u32) -> i64 {
    ((x << (32 - bits)) as i32 >> (32 - bits)) as i64
}
fn adrp(w: u32, a: u64, r: u32) -> Option<u64> {
    if w & 0x9f00001f != 0x90000000 | r {
        return None;
    }
    let imm = ((w >> 5) & 0x7ffff) << 2 | ((w >> 29) & 3);
    (a & !4095).checked_add_signed(signed(imm, 21) * 4096)
}
fn build_fixup_index(f: &Plan) -> HashMap<u64, &Fixup> {
    let mut map = HashMap::with_capacity(f.fixups.len());
    for fixup in &f.fixups {
        map.entry(fixup.vm_offset).or_insert(fixup);
    }
    map
}
fn binding_indexed<'a>(
    f: &'a Plan,
    index: &HashMap<u64, &'a Fixup>,
    slot: u64,
) -> Option<(&'a Fixup, &'a macho::fixups::Import)> {
    let b = *index.get(&slot)?;
    if let Target::Bind { import, .. } = b.target {
        Some((b, f.imports.get(import)?))
    } else {
        None
    }
}
fn rebase_indexed(index: &HashMap<u64, &Fixup>, o: u64) -> Result<Option<u64>> {
    if let Some(&b) = index.get(&o) {
        if let Target::Rebase { offset, high8 } = b.target {
            if b.authentication.is_some() {
                return Ok(None);
            }
            if high8 != 0 {
                return Err("expected unsigned ObjC rebase".into());
            }
            return Ok(Some(offset));
        }
    }
    Ok(None)
}
fn checked_library_with_weak<'a>(
    m: &'a Image,
    b: &Fixup,
    i: &macho::fixups::Import,
    allow_weak: bool,
) -> Result<&'a str> {
    if (!allow_weak && i.weak)
        || i.addend != 0
        || b.authentication.is_some()
        || !matches!(b.target, Target::Bind { addend: 0, .. })
        || i.library_ordinal <= 0
    {
        return Err(format!(
            "unsupported unsigned Swift binding: {} weak={} ordinal={} slotvm={:#x} auth={:?} addend={}",
            i.name, i.weak, i.library_ordinal, b.vm_offset, b.authentication, i.addend
        ));
    }
    m.dependencies
        .get(i.library_ordinal as usize - 1)
        .map(|d| d.path.as_str())
        .ok_or_else(|| "invalid Swift library ordinal".into())
}
fn normalize_swift_cache_library(lib: &str) -> std::borrow::Cow<'_, str> {
    if let Some(name) = lib.strip_prefix("@rpath/") {
        if name.starts_with("libswift") && name.ends_with(".dylib") {
            return std::borrow::Cow::Owned(format!("/usr/lib/swift/{name}"));
        }
    }
    std::borrow::Cow::Borrowed(lib)
}

fn checked_library<'a>(m: &'a Image, b: &Fixup, i: &macho::fixups::Import) -> Result<&'a str> {
    checked_library_with_weak(m, b, i, false)
}
fn data(m: &Image, base: u64, o: u64, n: u64, writable: bool) -> bool {
    base.checked_add(o).is_some_and(|a| {
        m.segments.iter().any(|s| {
            s.protection & (if writable { 2 } else { 1 }) != 0
                && s.protection & 4 == 0
                && span(a, n, s.vm_address, s.vm_size)
        })
    })
}
#[derive(Default)]
struct Swift {
    opaque: Vec<(u64, u64, u64)>,
    local: Vec<(u64, u64, u64)>,
    vwt: Vec<(u64, u32, u32)>,
    witness: Vec<(u64, u64, String, String, bool)>,
    protocols: Vec<(u64, String, String, u64)>,
    weak_protocols: Vec<(u64, String, String, u64)>,
    types: Vec<(u64, u64, u64, u64)>,
    nominal: Vec<(u64, u64, u64)>,
    local_vwt: Vec<(u64, u64, u64, u64, Vec<u64>)>,
    addresses: Vec<(u64, u64, u32, u32)>,
}
fn audit(b: &[u8], m: &Image, f: &Plan) -> Result<Swift> {
    let base = f.preferred_base;
    let fixup_index = build_fixup_index(f);
    let mut out = Swift::default();
    let mut local_types = BTreeMap::new();
    for sec in m
        .sections
        .iter()
        .filter(|s| s.segment_name == "__TEXT" && s.name == "__swift5_types")
    {
        if sec.vm_address % 4 != 0 || sec.size % 4 != 0 {
            return Err("unaligned Swift type records".into());
        }
        for at in (sec.vm_address..sec.vm_address + sec.size).step_by(4) {
            let relative = u32le(bytes(b, m, at, 4, "__swift5_types")?, 0)?;
            if relative == 0 || relative & 3 != 0 {
                continue;
            }
            let target = at
                .checked_add_signed(relative as i32 as i64)
                .ok_or("type reference overflow")?;
            let h = bytes(b, m, target, 16, "__constg_swiftt")?;
            if !(16..=18).contains(&(u32le(h, 0)? & 31))
                || !m
                    .segments
                    .iter()
                    .any(|s| s.protection & 7 == 5 && span(target, 16, s.vm_address, s.vm_size))
            {
                return Err("type record does not identify immutable nominal descriptor".into());
            }
            local_types.insert(target - base, (u64le(h, 0)?, u64le(h, 8)?));
        }
    }
    for fixup in &f.fixups {
        if let Target::Rebase { offset, high8: 0 } = fixup.target {
            if let Some(&(first, second)) = local_types.get(&offset) {
                if fixup.authentication.is_none()
                    && fixup.vm_offset % 8 == 0
                    && data(m, base, fixup.vm_offset, 8, true)
                {
                    out.types.push((fixup.vm_offset, offset, first, second));
                }
            }
        }
    }
    for fixup in &f.fixups {
        let Target::Rebase {
            offset: table,
            high8: 0,
        } = fixup.target
        else {
            continue;
        };
        let slot = fixup.vm_offset;
        if fixup.authentication.is_some() || slot % 8 != 0 || !data(m, base, slot, 24, true) {
            continue;
        }
        let kind = u64le(b, m.slice_offset + fixup.file_offset as usize + 8)?;
        if !matches!(kind, 0x200 | 0x201) {
            continue;
        }
        let Some(descriptor) = rebase_indexed(&fixup_index, slot + 16)? else {
            continue;
        };
        if !local_types.contains_key(&descriptor) {
            continue;
        }
        if table % 8 != 0 || !data(m, base, table, 88, true) {
            return Err("local value witness table escapes App data".into());
        }
        let mut functions = vec![];
        for index in 0..8 {
            let function = rebase_indexed(&fixup_index, table + index * 8)?
                .ok_or("local value witness lacks a function rebase")?;
            if function % 4 != 0
                || section(m, base + function, 4, "__text").is_none()
                || !m.segments.iter().any(|s| {
                    s.protection & 7 == 5 && span(base + function, 4, s.vm_address, s.vm_size)
                })
            {
                return Err("local value witness function escapes immutable App code".into());
            }
            functions.push(function);
        }
        out.local_vwt
            .push((slot, table, kind, descriptor, functions));
    }
    out.nominal = local_types
        .into_iter()
        .map(|(offset, (first, second))| (offset, first, second))
        .collect();
    for s in &m.sections {
        if s.segment_name != "__TEXT" {
            continue;
        }
        if s.name == "__swift5_proto" {
            if s.vm_address % 4 != 0 || s.size % 4 != 0 {
                return Err("unaligned conformance list".into());
            }
            for a in (s.vm_address..s.vm_address + s.size).step_by(4) {
                let rel = u32le(bytes(b, m, a, 4, "__swift5_proto")?, 0)? as i32;
                let target = a
                    .checked_add_signed(rel as i64)
                    .ok_or("conformance overflow")?;
                if rel == 0 || target % 4 != 0 {
                    return Err("invalid conformance reference".into());
                }
                let h = bytes(b, m, target, 16, "__const")?;
                if !m.segments.iter().any(|s| {
                    (s.protection & 7 == 5 || s.name == "__RODATA")
                        && span(target, 16, s.vm_address, s.vm_size)
                }) {
                    return Err("writable conformance descriptor".into());
                }
                out.local.push((target - base, u64le(h, 0)?, u64le(h, 8)?))
            }
        }
        if s.name != "__text" {
            continue;
        }
        if s.size % 4 != 0 {
            return Err("unaligned code section".into());
        }
        let text_off = m.slice_offset + s.file_offset as usize;
        let text_len = s.size as usize;
        let text_slice = b
            .get(text_off..text_off + text_len)
            .ok_or("truncated __text section")?;
        let is_exec_rx = s.flags & 0x80000000 != 0
            && m.segments
                .iter()
                .any(|seg| seg.protection & 7 == 5 && span(s.vm_address, s.size, seg.vm_address, seg.vm_size));
        let word_at = |byte_off: usize| -> u32 {
            u32::from_le_bytes(text_slice[byte_off..byte_off + 4].try_into().unwrap())
        };
        for off in (0..text_len).step_by(4) {
            let a = s.vm_address + off as u64;
            let w0 = word_at(off);
            if off + 8 <= text_len {
                let w1 = word_at(off + 4);
                if is_exec_rx
                    && (w0 & 0xffe00c00) == 0xf8400000
                    && ((w0 >> 12) & 0x1ff) == 0x1f8
                {
                    let (t, r) = (w0 & 31, (w0 >> 5) & 31);
                    if t != 31 && r != 31 && t != r && ((w1 >> 5) & 31) == t {
                        let field = ((w1 >> 10) & 0xfff) * 8;
                        if (w1 & 0xffc00000) == 0xf9400000 && matches!(field, 64 | 72 | 80) {
                            out.vwt.push((a + 4 - base, w0, w1));
                        }
                        if (w1 & 0xffc00000) == 0x91000000
                            && ((w1 >> 10) & 0xfff) == 64
                            && (w1 & 31) != 31
                        {
                            out.addresses.push((
                                a + 4 - base,
                                m.slice_offset as u64 + s.file_offset as u64 + off as u64 + 4,
                                w0,
                                w1,
                            ));
                        }
                    }
                }
            }
            if off + 16 <= text_len {
                if let Some(page) = adrp(w0, a, 1) {
                    let w1 = word_at(off + 4);
                    let w2 = word_at(off + 8);
                    let w3 = word_at(off + 12);
                    if w1 & 0xffc003ff == 0x91000021
                        && w2 == 0x52800022
                        && w3 & 0xfc000000 == 0x14000000
                    {
                        let stub = (a + 12)
                            .checked_add_signed(signed(w3 & 0x3ffffff, 26) * 4)
                            .ok_or("stub overflow")?;
                        if section(m, stub, 12, "__stubs").is_some() {
                            let st = words(b, m, stub, 3, "__stubs")?;
                            if let Some(p) = adrp(st[0], stub, 16) {
                                if st[1] & 0xffc003ff == 0xf9400210 && st[2] == 0xd61f0200 {
                                    let slot = p + ((st[1] >> 10) & 0xfff) as u64 * 8 - base;
                                    if let Some((bf, i)) = binding_indexed(f, &fixup_index, slot) {
                                        if i.name == "_swift_getOpaqueTypeConformance2" {
                                            if bf.authentication.is_some() {
                                                continue;
                                            }
                                            if normalize_swift_cache_library(checked_library(m, bf, i)?)
                                                != "/usr/lib/swift/libswiftCore.dylib"
                                            {
                                                return Err("unexpected opaque runtime".into());
                                            }
                                            let d = page + ((w1 >> 10) & 0xfff) as u64;
                                            if !d.is_multiple_of(4) {
                                                return Err("unaligned opaque descriptor".into());
                                            }
                                            let h = bytes(b, m, d, 8, "__constg_swiftt")?;
                                            let flags = u32le(h, 0)?;
                                            let parent = (d + 4)
                                                .checked_add_signed(u32le(h, 4)? as i32 as i64)
                                                .ok_or("opaque parent overflow")?;
                                            if flags & 31 != 4
                                                || !(1..=64).contains(&(flags >> 16))
                                                || parent == d
                                            {
                                                return Err("invalid opaque descriptor".into());
                                            }
                                            bytes(b, m, parent, 8, "__constg_swiftt")?;
                                            out.opaque.push((d - base, u64le(h, 0)?, a - base))
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if off + 12 > text_len {
                continue;
            }
            let Some(page) = adrp(w0, a, 0) else {
                continue;
            };
            let w1 = word_at(off + 4);
            let w2 = word_at(off + 8);
            if w1 & 0xffc003ff != 0xf9400000 || w2 & 0xfc000000 != 0x94000000 {
                continue;
            }
            let stub = (a + 8)
                .checked_add_signed(signed(w2 & 0x3ffffff, 26) * 4)
                .ok_or("stub overflow")?;
            if section(m, stub, 12, "__stubs").is_none() {
                continue;
            }
            let st = words(b, m, stub, 3, "__stubs")?;
            let Some(sp) = adrp(st[0], stub, 16) else {
                continue;
            };
            if st[1] & 0xffc003ff != 0xf9400210 || st[2] != 0xd61f0200 {
                continue;
            }
            let fs = sp + ((st[1] >> 10) & 0xfff) as u64 * 8 - base;
            let ds = page + ((w1 >> 10) & 0xfff) as u64 * 8 - base;
            if let (Some((bf, fi)), Some((bd, di))) = (
                binding_indexed(f, &fixup_index, fs),
                binding_indexed(f, &fixup_index, ds),
            ) {
                if fi.name != "_swift_getWitnessTable"
                    || !di.name.starts_with("_$s")
                    || !di.name.ends_with("Mc")
                {
                    continue;
                }
                if bf.authentication.is_some() || bd.authentication.is_some() {
                    continue;
                }
                if normalize_swift_cache_library(checked_library(m, bf, fi)?)
                    != "/usr/lib/swift/libswiftCore.dylib"
                    || !data(m, base, ds, 8, true)
                {
                    return Err("invalid Swift witness call".into());
                }
                out.witness.push((
                    ds,
                    a + 12 - base,
                    checked_library_with_weak(m, bd, di, true)?.into(),
                    di.name.clone(),
                    di.weak,
                ))
            }
        }
    }
    for bf in &f.fixups {
        let Target::Bind { import, .. } = bf.target else {
            continue;
        };
        let i = &f.imports[import];
        let diversity = if i.name.ends_with("Mp") || i.name.ends_with("Mn") {
            0xae86
        } else if i.name.ends_with("Tn") || i.name.ends_with("Tl") || i.name.ends_with("Tq") {
            0x7d4c
        } else if i.name.ends_with("Mc") {
            0xc6eb
        } else if i.name.ends_with("WV") {
            0x2e3f
        } else {
            continue;
        };
        if i.name.starts_with("_$s") {
            if bf.authentication.is_some() {
                // arm64e binaries already carry PAC-authenticated chained fixups on Swift metadata.
                continue;
            }
            // Weak Swift bindings (e.g. iOS 26 GlassEffectContainer or optional
            // Playgrounds descriptors) resolve to a null slot when absent; record
            // them in weak_protocols so pack_macho signs them when present in the
            // target cache and skips them cleanly when absent.
            if i.weak {
                if let Ok(lib) = checked_library_with_weak(m, bf, i, true) {
                    if bf.vm_offset % 8 == 0 && data(m, base, bf.vm_offset, 8, true) {
                        out.weak_protocols
                            .push((bf.vm_offset, lib.into(), i.name.clone(), diversity));
                    }
                }
                continue;
            }
            let lib = checked_library(m, bf, i)?;
            if bf.vm_offset % 8 != 0 || !data(m, base, bf.vm_offset, 8, true) {
                return Err("protocol import escapes App data".into());
            }
            out.protocols
                .push((bf.vm_offset, lib.into(), i.name.clone(), diversity))
        }
    }
    out.opaque.sort();
    out.opaque.dedup();
    out.local.sort();
    out.local.dedup();
    out.vwt.sort();
    out.vwt.dedup();
    out.witness.sort();
    out.witness.dedup();
    out.protocols.sort();
    out.protocols.dedup();
    out.weak_protocols.sort();
    out.weak_protocols.dedup();
    out.addresses.sort();
    out.addresses.dedup();
    Ok(out)
}
fn objc(m: &Image, f: &Plan, c: &CacheSet) -> Result<Vec<(u64, u64, u64, u64)>> {
    let base = f.preferred_base;
    let fixup_index = build_fixup_index(f);
    let mut pending = vec![];
    for s in &m.sections {
        if s.name == "__objc_classlist" {
            let o = s.vm_address - base;
            if !o.is_multiple_of(8)
                || s.size % 8 != 0
                || s.size > 524288
                || !data(m, base, o, s.size, false)
            {
                return Err("invalid ObjC class list".into());
            }
            for slot in (o..o + s.size).step_by(8) {
                pending.push(
                    rebase_indexed(&fixup_index, slot)?.ok_or("class list is not local rebase")?,
                )
            }
        }
    }
    let mut classes = BTreeSet::new();
    let mut result = vec![];
    while let Some(o) = pending.pop() {
        if !classes.insert(o) {
            continue;
        }
        if classes.len() > 131072 || o % 8 != 0 || !data(m, base, o, 40, true) {
            return Err("class escapes App data".into());
        }
        if let Some(&b) = fixup_index.get(&(o + 32)) {
            if b.authentication.is_some() {
                // arm64e binaries already carry PAC-authenticated class_ro_t fixups.
                if let Some(isa) = rebase_indexed(&fixup_index, o)? {
                    pending.push(isa)
                }
                continue;
            }
        }
        let ro = rebase_indexed(&fixup_index, o + 32)?.ok_or("missing class RO")?;
        if !data(m, base, ro & !7, 72, false) {
            return Err("RO outside metadata".into());
        }
        result.push((o + 32, ro, 0x61f8, 0));
        if let Some(isa) = rebase_indexed(&fixup_index, o)? {
            pending.push(isa)
        }
    }
    for &o in &classes {
        for (field, div) in [(0, 0x6ae1), (8, 0xb5ab)] {
            if let Some(&b) = fixup_index.get(&(o + field)) {
                if b.authentication.is_some() {
                    // arm64e binaries already have authenticated ObjC isa/superclass fixups.
                    continue;
                }
                match b.target {
                    Target::Rebase { offset, high8: 0 } if classes.contains(&offset) => {
                        result.push((o + field, offset, div, 0))
                    }
                    Target::Bind { import, addend: 0 } => {
                        let i = &f.imports[import];
                        if !i.name.starts_with("_OBJC_") && !i.name.starts_with("_$s") {
                            return Err("invalid class import".into());
                        }
                        let lib = checked_library_with_weak(m, b, i, true)?;
                        if lib.starts_with("@rpath/")
                            || lib.starts_with("@executable_path/")
                            || lib.starts_with("@loader_path/")
                        {
                            continue;
                        }
                        match cache::export(c, lib, &i.name, false) {
                            Ok(off) => result.push((o + field, off, div, 1)),
                            Err(_) if i.weak => continue,
                            Err(err) => return Err(err),
                        }
                    }
                    _ => return Err("unsupported class relationship".into()),
                }
            }
        }
    }
    result.sort();
    Ok(result)
}
fn array(h: &mut String, name: &str, decl: &str, rows: Vec<String>, empty: &str) {
    let symbol = match name {
        "HM_TARGET_SWIFT_OPAQUE" => name.to_string(),
        "HM_TARGET_SWIFT_WITNESS" => format!("{name}ES"),
        _ => format!("{name}S"),
    };
    writeln!(
        h,
        "{decl}\n#define {name}_COUNT {}\nstatic constexpr {} {symbol}[] = {{",
        rows.len(),
        decl.split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(';')
    )
    .unwrap();
    for r in &rows {
        writeln!(h, "{r},").unwrap()
    }
    if rows.is_empty() {
        writeln!(h, "{empty},").unwrap()
    }
    h.push_str("};\n")
}
fn collect_runloop_extents(c: &CacheSet) -> Result<Vec<(u64, u64)>> {
    let owner = c
        .images
        .iter()
        .find(|i| i.path == "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
        .ok_or("missing CoreFoundation")?;
    let img = cache::image(c, owner.address)?;
    let (exp_a, exp_n) = img.exports.ok_or("missing CF exports")?;
    let exp_bytes = cache::vm(c, exp_a, exp_n)?;
    let (u_a, u_n) = img.function_starts.ok_or("missing function starts")?;
    let u_bytes = cache::vm(c, u_a, u_n)?;
    let mut p = 0;
    let mut current = owner.address;
    let mut funcs = vec![];
    while p < u_bytes.len() {
        let delta = cache::uleb(&u_bytes, &mut p)?;
        if delta == 0 {
            break;
        }
        current += delta;
        funcs.push(current);
    }
    let find_extent = |addr: u64| -> Option<(u64, u64)> {
        let idx = funcs.partition_point(|&f| f <= addr);
        if idx == 0 || idx >= funcs.len() {
            return None;
        }
        Some((
            funcs[idx - 1] - c.preferred_base,
            funcs[idx] - c.preferred_base,
        ))
    };

    let mut queue = std::collections::VecDeque::new();
    let mut visited = std::collections::BTreeSet::new();
    for symbol in [
        "_CFRunLoopRunSpecific",
        "_CFRunLoopRun",
        "_CFRunLoopRunInMode",
    ] {
        if let Ok(Some(cache::Export::Address(offset))) = cache::lookup(&exp_bytes, symbol) {
            queue.push_back((owner.address + offset, 0));
        }
    }

    while let Some((addr, depth)) = queue.pop_front() {
        if let Some((begin, end)) = find_extent(addr) {
            if !visited.insert((begin, end)) {
                continue;
            }
            if depth < 2 {
                if let Ok(code) = cache::vm(c, c.preferred_base + begin, (end - begin) as usize) {
                    for (i, w) in code.as_chunks::<4>().0.iter().enumerate() {
                        let word = u32::from_le_bytes(*w);
                        let pc = c.preferred_base + begin + i as u64 * 4;
                        if (word & 0x7c000000) == 0x14000000 {
                            let imm26 = (word & 0x03ffffff) as i32;
                            let signed_imm = ((imm26 << 6) >> 6) as i64 * 4;
                            let target = (pc as i64 + signed_imm) as u64;
                            if target >= owner.address && target < owner.address + 0x1000000 {
                                queue.push_back((target, depth + 1));
                            }
                        }
                    }
                }
            }
        }
    }
    let mut out: Vec<(u64, u64)> = visited.into_iter().collect();
    out.sort();
    Ok(out)
}

fn entry_replay_kind(instruction: u32) -> u32 {
    match instruction {
        0xa9bf7bfd => 1, // stp x29, x30, [sp, #-16]!
        0xa9be4ff4 => 2, // stp x20, x19, [sp, #-32]!
        0x14000001 => 3, // b +4; handler advances PC without side effects
        word if word & 0xff8003ff == 0xd10003ff => 4, // sub sp, sp, #imm{, lsl #12}
        _ => 0,
    }
}

pub fn audit_arm64e_target(input: &Path) -> Result<serde_json::Value> {
    let original = read(input)?;
    let image = macho::parse(&original)?;
    if image.file_type != 2 || !is_arm64e_subtype(image.cpu_subtype) || image.encrypted {
        return Err("expected an unencrypted arm64e executable".into());
    }
    let fixups = macho::fixups::parse(&original, &image)?;
    let mut transformed = original.clone();
    let pac = super::pacstrip::strip_macho_code(&mut transformed)?;
    let changes: Vec<_> = original
        .as_chunks::<4>()
        .0
        .iter()
        .zip(transformed.as_chunks::<4>().0.iter())
        .enumerate()
        .filter_map(|(index, (before, after))| {
            if before == after {
                None
            } else {
                Some(serde_json::json!({"fileOffset":index * 4,
                    "before":format!("{:#010x}",u32::from_le_bytes(*before)),
                    "after":format!("{:#010x}",u32::from_le_bytes(*after))}))
            }
        })
        .collect();
    Ok(
        serde_json::json!({"sha256":hash(&original),"cpuSubtype":image.cpu_subtype,
        "platform":image.platform,"entryFileOffset":image.entry_file_offset,
        "pacRewritten":pac.rewritten,"pacUnrewritable":pac.left,"changes":changes,
        "fixups":fixups,"note":"Offline audit only; no runnable image produced"}),
    )
}

pub fn prepare_arm64e_experiment(input: &Path, output: &Path) -> Result<serde_json::Value> {
    if output.exists() {
        return Err("refusing to overwrite an existing experimental image".into());
    }
    let original = read(input)?;
    let image = macho::parse(&original)?;
    if image.file_type != 2
        || !is_arm64e_subtype(image.cpu_subtype)
        || !matches!(image.platform, Some(2) | Some(4))
        || image.encrypted
        || image.slice_offset != 0
    {
        return Err("expected a thin unencrypted iOS arm64e executable".into());
    }
    // Require the original chained fixups to parse before producing anything.
    let fixups = macho::fixups::parse(&original, &image)?;
    let mut transformed = original.clone();
    let pac = super::pacstrip::strip_macho_code(&mut transformed)?;
    if !pac.left.is_empty() {
        return Err("unrewritable PAC instructions remain in target".into());
    }
    // Experimental keys-off main executable: retain the original file size,
    // fixup chains and load commands. The original signature no longer matches.
    transformed[8..12].copy_from_slice(&0u32.to_le_bytes());
    let candidate = macho::parse(&transformed)?;
    let candidate_fixups = macho::fixups::parse(&transformed, &candidate)?;
    if candidate.cpu_subtype != 0 || candidate_fixups.fixups.len() != fixups.fixups.len() {
        return Err("experimental target identity or fixups changed unexpectedly".into());
    }
    write(output, &transformed)?;
    Ok(
        serde_json::json!({"originalSha256":hash(&original),"candidateSha256":hash(&transformed),
        "pacRewritten":pac.rewritten,"fixupCount":fixups.fixups.len(),"output":output,
        "warning":"Experimental image has an invalidated Apple code signature; dyld binding and execution are unverified"}),
    )
}

const DARWIN_SVC_80: u32 = 0xd4001001;
const HARMONIOS_SVC_BRK: u32 = 0xd42909a0;

fn parse_dylib_signature(b: &[u8], slice_offset: usize, slice_size: usize) -> (u32, u32, u64) {
    let default_end = ((slice_size as u64) + 0x3fff) & !0x3fff;
    let slice = match b.get(slice_offset..slice_offset + slice_size) {
        Some(s) if s.len() >= 32 => s,
        _ => return (0, 0, default_end),
    };
    let ncmds = u32le(slice, 16).unwrap_or(0);
    let cmd_bytes = u32le(slice, 20).unwrap_or(0) as usize;
    let end = 32usize.saturating_add(cmd_bytes).min(slice.len());
    let mut at = 32usize;
    let mut sig_off = 0u32;
    let mut sig_sz = 0u32;
    for _ in 0..ncmds {
        if at + 8 > end {
            break;
        }
        let cmd = u32le(slice, at).unwrap_or(0);
        let sz = u32le(slice, at + 4).unwrap_or(0) as usize;
        if sz < 8 || at + sz > end {
            break;
        }
        if cmd == 0x1d && sz >= 16 {
            sig_off = u32le(slice, at + 8).unwrap_or(0);
            sig_sz = u32le(slice, at + 12).unwrap_or(0);
            break;
        }
        at += sz;
    }
    if sig_off == 0 || sig_sz < 12 || (sig_off as usize) + (sig_sz as usize) > slice.len() {
        return (0, 0, default_end);
    }
    let off = sig_off as usize;
    let be32 = |p: usize| -> Option<u32> {
        Some(u32::from_be_bytes(slice.get(p..p + 4)?.try_into().ok()?))
    };
    let mut code_end = ((sig_off as u64) + 0xfff) & !0xfff;
    if be32(off) == Some(0xfade0cc0) {
        let sb_len = be32(off + 4).unwrap_or(0) as usize;
        let slots = be32(off + 8).unwrap_or(0) as usize;
        if sb_len <= sig_sz as usize && slots <= 64 && 12 + slots * 8 <= sb_len {
            for i in 0..slots {
                let kind = be32(off + 12 + i * 8).unwrap_or(u32::MAX);
                let rel = be32(off + 16 + i * 8).unwrap_or(0) as usize;
                if kind == 0 && rel + 44 <= sb_len {
                    let cd = off + rel;
                    if be32(cd) == Some(0xfade0c02) {
                        let limit = be32(cd + 32).unwrap_or(sig_off) as u64;
                        let shift = slice[cd + 39];
                        if shift <= 16 {
                            let page = 1u64 << shift;
                            code_end = (limit + page - 1) & !(page - 1);
                        }
                    }
                }
            }
        }
    }
    (sig_off, sig_sz, code_end)
}

fn collect_framework_candidates(bundle_dir: &Path) -> Vec<(String, std::path::PathBuf)> {
    let fw_dir = bundle_dir.join("Frameworks");
    let Ok(entries) = std::fs::read_dir(&fw_dir) else {
        return vec![];
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if p.is_file() {
            // Accept both *.dylib and extensionless MH_DYLIB binaries (e.g., Gecko's Frameworks/XUL);
            // downstream callers verify Mach-O arm64 MH_DYLIB before signing or packing.
            found.push((format!("Frameworks/{name}"), p));
        } else if p.is_dir() && name.ends_with(".framework") {
            let stem = name.trim_end_matches(".framework");
            let direct = p.join(stem);
            if direct.is_file() {
                found.push((format!("Frameworks/{name}/{stem}"), direct));
            } else {
                let ver_a = p.join("Versions/A").join(stem);
                if ver_a.is_file() {
                    found.push((format!("Frameworks/{name}/Versions/A/{stem}"), ver_a));
                }
            }
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

pub fn ensure_embedded_dylibs_signed(bundle_dir: &Path) {
    #[cfg(target_os = "macos")]
    {
        for (_, raw_path) in collect_framework_candidates(bundle_dir) {
            let Ok(canon) = raw_path.canonicalize() else {
                continue;
            };
            let Ok(bytes) = read(&canon) else {
                continue;
            };
            let Ok(m) = macho::parse(&bytes) else {
                continue;
            };
            if m.architecture != "arm64" || m.encrypted || m.file_type != 6 {
                continue;
            }
            let slice_size = bytes.len().saturating_sub(m.slice_offset);
            let (sig_off, sig_sz, _) = parse_dylib_signature(&bytes, m.slice_offset, slice_size);
            if sig_off == 0 && sig_sz == 0 {
                if let Ok(meta) = std::fs::metadata(&canon) {
                    let mut perms = meta.permissions();
                    if perms.readonly() {
                        #[allow(clippy::permissions_set_readonly_false)]
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(&canon, perms);
                    }
                }
                let _ = std::process::Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--timestamp=none"])
                    .arg(&canon)
                    .output();
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle_dir;
    }
}

fn emit_embedded_dylibs(
    target_exe: &Path,
    asm: &mut String,
    ld: &mut String,
    h: &mut String,
) -> Result<()> {
    h.push_str(
        "#ifndef HM_EMBEDDED_DYLIB_TYPES_DEFINED\n#define HM_EMBEDDED_DYLIB_TYPES_DEFINED\n\
         struct HmEmbeddedDylibSegment { uint64_t vmOffset, vmSize, fileOffset, fileSize; uint32_t protection, reserved; };\n\
         struct HmEmbeddedDylibDescriptor { const char *relativePath; const uint8_t *image; uint64_t span, fileSize, sliceOffset; uint32_t signatureOffset, signatureSize; uint64_t codeEnd; const HmEmbeddedDylibSegment *segments; uint64_t segmentCount; };\n\
         #endif\n",
    );
    let Some(bundle_dir) = target_exe.parent().map(|p| p.join("bundle")) else {
        h.push_str("#define HM_TARGET_EMBEDDED_DYLIB_COUNT 0U\nstatic constexpr HmEmbeddedDylibDescriptor HM_TARGET_EMBEDDED_DYLIBS[] = {{nullptr,nullptr,0,0,0,0,0,0,nullptr,0}};\n");
        return Ok(());
    };
    let candidates = collect_framework_candidates(&bundle_dir);
    let mut rows = Vec::new();
    let mut total_bytes = 0u64;
    for (rel, raw_path) in candidates {
        let Ok(canon) = raw_path.canonicalize() else {
            continue;
        };
        #[allow(unused_mut)]
        let Ok(mut bytes) = read(&canon) else {
            continue;
        };
        #[allow(unused_mut)]
        let Ok(mut m) = macho::parse(&bytes) else {
            continue;
        };
        if m.architecture != "arm64" || m.encrypted || !matches!(m.file_type, 6 | 8) {
            continue;
        }
        let slice_size = bytes.len().saturating_sub(m.slice_offset);
        #[allow(unused_mut)]
        let (mut sig_off, mut sig_sz, mut code_end) =
            parse_dylib_signature(&bytes, m.slice_offset, slice_size);
        if sig_off == 0 && sig_sz == 0 {
            #[cfg(target_os = "macos")]
            {
                if let Ok(meta) = std::fs::metadata(&canon) {
                    let mut perms = meta.permissions();
                    if perms.readonly() {
                        #[allow(clippy::permissions_set_readonly_false)]
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(&canon, perms);
                    }
                }
                let signed = std::process::Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--timestamp=none"])
                    .arg(&canon)
                    .output();
                if let Ok(out) = signed {
                    if out.status.success() {
                        if let Ok(reloaded) = read(&canon) {
                            if let Ok(reparsed) = macho::parse(&reloaded) {
                                bytes = reloaded;
                                m = reparsed;
                                let new_slice = bytes.len().saturating_sub(m.slice_offset);
                                (sig_off, sig_sz, code_end) =
                                    parse_dylib_signature(&bytes, m.slice_offset, new_slice);
                            }
                        }
                    }
                }
            }
        }
        let mut segs: Vec<_> = m
            .segments
            .iter()
            .filter(|s| s.protection != 0 && s.vm_size != 0 && (s.protection & 6) != 6)
            .collect();
        segs.sort_by_key(|s| s.vm_address);
        let Some(text) = segs.first() else {
            continue;
        };
        if text.name != "__TEXT" || text.file_offset != 0 {
            continue;
        }
        let dylib_base = text.vm_address;
        let dylib_end = segs
            .iter()
            .map(|s| s.vm_address + s.vm_size)
            .max()
            .unwrap_or(dylib_base);
        let span = (dylib_end - dylib_base + 0x3fff) & !0x3fff;
        if span == 0 || span > 512 * 1024 * 1024 || total_bytes + span > 2048 * 1024 * 1024 {
            continue;
        }
        total_bytes += span;
        let k = rows.len();
        let quoted = canon
            .to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        writeln!(h, "extern \"C\" const uint8_t hm_dylib_{k}_image[];").unwrap();
        writeln!(
            h,
            "static constexpr HmEmbeddedDylibSegment HM_TARGET_EMBEDDED_DYLIB_SEGMENTS_{k}[] = {{"
        )
        .unwrap();
        for (i, s) in segs.iter().enumerate() {
            let flags = if s.protection & 4 != 0 {
                "ax"
            } else if s.protection & 2 != 0 {
                "aw"
            } else {
                "a"
            };
            writeln!(
                asm,
                ".section .hm_dylib_{k}_{i},\"{flags}\",%progbits\n.p2align 2"
            )
            .unwrap();
            if i == 0 {
                writeln!(
                    asm,
                    ".global hm_dylib_{k}_image\n.hidden hm_dylib_{k}_image\nhm_dylib_{k}_image:"
                )
                .unwrap();
            }
            if s.file_size > 0 {
                let start = m.slice_offset as u64 + s.file_offset;
                let end = start + s.file_size;
                if (s.protection & 4) != 0 {
                    // Rewrite any direct `svc #0x80` instructions in executable segments
                    // to `brk #0x484d` so they trap cleanly into Harmonios Darwin dispatch.
                    let mut at = start;
                    let mut scan = start as usize;
                    let scan_end = (end as usize).min(bytes.len());
                    while scan + 4 <= scan_end {
                        if u32::from_le_bytes(bytes[scan..scan + 4].try_into().unwrap())
                            == DARWIN_SVC_80
                        {
                            let off = scan as u64;
                            if off > at {
                                writeln!(asm, ".incbin \"{quoted}\", {at}, {}", off - at).unwrap();
                            }
                            writeln!(asm, ".word {HARMONIOS_SVC_BRK:#x}").unwrap();
                            at = off + 4;
                        }
                        scan += 4;
                    }
                    if at < end {
                        writeln!(asm, ".incbin \"{quoted}\", {at}, {}", end - at).unwrap();
                    }
                } else {
                    writeln!(asm, ".incbin \"{quoted}\", {start}, {}", s.file_size).unwrap();
                }
            }
            if s.vm_size > s.file_size {
                writeln!(asm, ".zero {}", s.vm_size - s.file_size).unwrap();
            }
            let placement = if i == 0 {
                "ALIGN(0x4000)".to_string()
            } else {
                format!("(ADDR(.hm_dylib_{k}_0) + {})", s.vm_address - dylib_base)
            };
            writeln!(
                ld,
                "  .hm_dylib_{k}_{i} {placement} : {{ KEEP(*(.hm_dylib_{k}_{i})) }}"
            )
            .unwrap();
            writeln!(
                h,
                "  {{{}ULL, {}ULL, {}ULL, {}ULL, {}U, 0U}},",
                s.vm_address - dylib_base,
                s.vm_size,
                s.file_offset,
                s.file_size,
                s.protection
            )
            .unwrap();
        }
        h.push_str("};\n");
        let rel_escaped = rel.replace('\\', "\\\\").replace('"', "\\\"");
        rows.push(format!(
            "  {{\"{rel_escaped}\", hm_dylib_{k}_image, {span}ULL, {}ULL, {}ULL, {sig_off}U, {sig_sz}U, {code_end}ULL, HM_TARGET_EMBEDDED_DYLIB_SEGMENTS_{k}, {}U}},",
            bytes.len(),
            m.slice_offset,
            segs.len()
        ));
    }
    writeln!(h, "#define HM_TARGET_EMBEDDED_DYLIB_COUNT {}U", rows.len()).unwrap();
    h.push_str("static constexpr HmEmbeddedDylibDescriptor HM_TARGET_EMBEDDED_DYLIBS[] = {\n");
    if rows.is_empty() {
        h.push_str("  {nullptr, nullptr, 0, 0, 0, 0, 0, 0, nullptr, 0},\n");
    } else {
        for r in rows {
            writeln!(h, "{r}").unwrap();
        }
    }
    h.push_str("};\n");
    Ok(())
}

fn find_standalone_system_dylib(
    abs_dep_path: &str,
    target_exe: Option<&Path>,
) -> Option<std::path::PathBuf> {
    let rel = abs_dep_path.strip_prefix('/')?;
    if rel.is_empty() || rel.contains("..") {
        return None;
    }
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    if let Some(exe) = target_exe {
        for ancestor in exe.ancestors().skip(1) {
            let candidate = ancestor.join(rel);
            if let Some(resolved) = super::ipsw_fs::resolve_virtual_file(ancestor, &candidate) {
                return Some(resolved);
            }
        }
    }
    if let Ok(env_root) = std::env::var("HARMONIOS_IOS_ROOTFS") {
        if !env_root.is_empty() {
            roots.push(std::path::PathBuf::from(env_root));
        }
    }
    roots.push(std::path::PathBuf::from("/data/storage/el2/base/files/ios-root"));
    roots.push(std::path::PathBuf::from("/Volumes/Rave24A437.D28OS"));
    roots.push(std::path::PathBuf::from("/Volumes/Rave24A437.D28SystemCryptex"));
    roots.push(std::path::PathBuf::from("/data/storage/el2/base/files/sysroot"));
    roots.push(std::path::PathBuf::from("/data/storage/el2/base/files/work/sysroot"));
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd.join("artifacts/ios27-system/sysroot"));
    }
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.join("System/Library/PrivateFrameworks").is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    for root in roots {
        let candidate = root.join(rel);
        if let Some(resolved) = super::ipsw_fs::resolve_virtual_file(&root, &candidate) {
            return Some(resolved);
        }
    }
    None
}

fn collect_embedded_dylibs_for_elf(
    target_exe: &Path,
) -> Vec<super::elf_builder::EmbeddedDylibData> {
    let Some(parent) = target_exe.parent() else {
        return Vec::new();
    };
    let bundle_dir = if parent.join("Frameworks").is_dir() {
        Some(parent.to_path_buf())
    } else if parent.join("bundle").join("Frameworks").is_dir() {
        Some(parent.join("bundle"))
    } else {
        None
    };
    let mut candidates = bundle_dir
        .as_deref()
        .map(collect_framework_candidates)
        .unwrap_or_default();
    // Prioritize directly/transitively linked @rpath frameworks first, then
    // core top-level tool frameworks, and cap total PT_LOAD segments to stay
    // safely within OHOS ld-musl / CODE_SIGN program-header limits (apps like
    // CodeApp ship 394 frameworks / ~1500 PT_LOADs, which causes dlopen EACCES).
    // Also discover non-cache standalone system dylibs (e.g. PlugInKitDaemon)
    // referenced via absolute paths so daemons like pkd pass F_ADDFILESIGS_RETURN.
    let mut linked_rels: BTreeSet<String> = BTreeSet::new();
    {
        let mut by_rel: std::collections::HashMap<String, std::path::PathBuf> =
            candidates.iter().cloned().collect();
        let mut queue: std::collections::VecDeque<std::path::PathBuf> =
            std::collections::VecDeque::new();
        queue.push_back(target_exe.to_path_buf());
        if target_exe.file_name().and_then(|n| n.to_str()) == Some("backboardd") {
            const BACKBOARDD_HID_PLUGINS: &[&str] = &[
                "/System/Library/HIDPlugins/ServicePlugins/IOHIDEventServicePlugin.plugin/IOHIDEventServicePlugin",
                "/System/Library/HIDPlugins/IOHIDKeyboardFilter.plugin/IOHIDKeyboardFilter",
                "/System/Library/HIDPlugins/IOHIDEventProcessorFilter.plugin/IOHIDEventProcessorFilter",
                "/System/Library/HIDPlugins/IOHIDPointerScrollFilter.plugin/IOHIDPointerScrollFilter",
            ];
            for &plugin_abs in BACKBOARDD_HID_PLUGINS {
                let rel = plugin_abs.trim_start_matches('/').to_string();
                if !by_rel.contains_key(&rel) {
                    if let Some(sys_path) =
                        find_standalone_system_dylib(plugin_abs, Some(target_exe))
                    {
                        by_rel.insert(rel.clone(), sys_path.clone());
                        candidates.push((rel.clone(), sys_path.clone()));
                        if linked_rels.insert(rel) {
                            queue.push_back(sys_path);
                        }
                    }
                }
            }
        }
        let mut seen_paths: BTreeSet<std::path::PathBuf> = BTreeSet::new();
        while let Some(cur_path) = queue.pop_front() {
            if !seen_paths.insert(cur_path.clone()) {
                continue;
            }
            let Ok(b) = read(&cur_path) else {
                continue;
            };
            let Ok(parsed) = macho::parse(&b) else {
                continue;
            };
            for dep in &parsed.dependencies {
                if let Some(rest) = dep.path.strip_prefix("@rpath/") {
                    let rel = format!("Frameworks/{rest}");
                    if let Some(dep_path) = by_rel.get(&rel) {
                        if linked_rels.insert(rel) {
                            queue.push_back(dep_path.clone());
                        }
                    }
                } else if dep.path.starts_with('/') {
                    let rel = dep.path.trim_start_matches('/').to_string();
                    if !by_rel.contains_key(&rel) {
                        if let Some(sys_path) =
                            find_standalone_system_dylib(&dep.path, Some(target_exe))
                        {
                            by_rel.insert(rel.clone(), sys_path.clone());
                            candidates.push((rel.clone(), sys_path.clone()));
                            if linked_rels.insert(rel) {
                                queue.push_back(sys_path);
                            }
                        }
                    }
                }
            }
        }
        let _ = &mut by_rel;
    }
    candidates.sort_by(|(rel_a, _), (rel_b, _)| {
        let prio = |rel: &str| -> u8 {
            if linked_rels.contains(rel) {
                0
            } else if rel.contains("/python3_ios-") || rel.contains("/pythonA-") {
                2
            } else {
                1
            }
        };
        prio(rel_a).cmp(&prio(rel_b)).then_with(|| rel_a.cmp(rel_b))
    });
    const MAX_EMBEDDED_PT_LOADS: usize = 220;
    let mut total_embedded_segs = 0usize;
    let mut out = Vec::new();
    let mut total_bytes = 0u64;
    for (rel, raw_path) in candidates {
        let is_required = linked_rels.contains(&rel);
        if !is_required && total_embedded_segs >= MAX_EMBEDDED_PT_LOADS {
            continue;
        }
        let Ok(canon) = raw_path.canonicalize() else {
            continue;
        };
        #[allow(unused_mut)]
        let Ok(mut bytes) = read(&canon) else {
            continue;
        };
        #[allow(unused_mut)]
        let Ok(mut m) = macho::parse(&bytes) else {
            continue;
        };
        if m.architecture != "arm64" || m.encrypted || !matches!(m.file_type, 6 | 8) {
            continue;
        }
        let slice_size = bytes.len().saturating_sub(m.slice_offset);
        #[allow(unused_mut)]
        let (mut sig_off, mut sig_sz, mut code_end) =
            parse_dylib_signature(&bytes, m.slice_offset, slice_size);
        if sig_off == 0 && sig_sz == 0 {
            #[cfg(target_os = "macos")]
            {
                if let Ok(meta) = std::fs::metadata(&canon) {
                    let mut perms = meta.permissions();
                    if perms.readonly() {
                        #[allow(clippy::permissions_set_readonly_false)]
                        perms.set_readonly(false);
                        let _ = std::fs::set_permissions(&canon, perms);
                    }
                }
                if let Ok(signed) = std::process::Command::new("/usr/bin/codesign")
                    .args(["--force", "--sign", "-", "--timestamp=none"])
                    .arg(&canon)
                    .output()
                {
                    if signed.status.success() {
                        if let Ok(reloaded) = read(&canon) {
                            if let Ok(reparsed) = macho::parse(&reloaded) {
                                bytes = reloaded;
                                m = reparsed;
                                let new_slice = bytes.len().saturating_sub(m.slice_offset);
                                (sig_off, sig_sz, code_end) =
                                    parse_dylib_signature(&bytes, m.slice_offset, new_slice);
                            }
                        }
                    }
                }
            }
        }
        let mut segs: Vec<_> = m
            .segments
            .iter()
            .filter(|s| s.protection != 0 && s.vm_size != 0 && (s.protection & 6) != 6)
            .collect();
        segs.sort_by_key(|s| s.vm_address);
        let Some(text) = segs.first() else {
            continue;
        };
        if text.name != "__TEXT" || text.file_offset != 0 {
            continue;
        }
        let dylib_base = text.vm_address;
        let dylib_end = segs
            .iter()
            .map(|s| s.vm_address + s.vm_size)
            .max()
            .unwrap_or(dylib_base);
        let span = (dylib_end - dylib_base + 0x3fff) & !0x3fff;
        if span == 0 || span > 512 * 1024 * 1024 || total_bytes + span > 2048 * 1024 * 1024 {
            continue;
        }
        total_bytes += span;
        let is_arm64e_dylib = is_arm64e_subtype(m.cpu_subtype);
        let mut elf_segs = Vec::with_capacity(segs.len());
        for s in &segs {
            let mut seg_bytes = if s.file_size > 0 {
                let start = (m.slice_offset as u64 + s.file_offset) as usize;
                let max_len = (s.file_size.min(s.vm_size)) as usize;
                let end = start.saturating_add(max_len).min(bytes.len());
                if start < end {
                    bytes[start..end].to_vec()
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            if is_arm64e_dylib && s.file_offset == 0 && seg_bytes.len() >= 12 {
                // Normalize embedded arm64e dylib subtype to arm64 for keys-off execution.
                seg_bytes[8..12].copy_from_slice(&0u32.to_le_bytes());
            }
            if (s.protection & 4) != 0 {
                let code_ranges: Vec<(usize, usize)> = m
                    .sections
                    .iter()
                    .filter(|sec| {
                        let off = u64::from(sec.file_offset);
                        (sec.flags & 0x8000_0400) != 0
                            && off >= s.file_offset
                            && off + sec.size <= s.file_offset + s.file_size
                    })
                    .map(|sec| {
                        let rel_start = (u64::from(sec.file_offset) - s.file_offset) as usize;
                        let rel_end = rel_start.saturating_add(sec.size as usize).min(seg_bytes.len());
                        (rel_start, rel_end)
                    })
                    .collect();
                let ranges: Vec<(usize, usize)> = if code_ranges.is_empty() {
                    vec![(0, seg_bytes.len())]
                } else {
                    code_ranges
                };
                for (r_start, r_end) in ranges {
                    let mut scan = r_start;
                    while scan + 4 <= r_end {
                        let w = u32::from_le_bytes(seg_bytes[scan..scan + 4].try_into().unwrap());
                        let replacement = if w == DARWIN_SVC_80 {
                            Some(HARMONIOS_SVC_BRK)
                        } else if (w & !31) == 0xd53b_d060 {
                            // Rewrite `mrs xN, TPIDRRO_EL0` -> `mov xN, x18` (orr xN, xzr, x18)
                            // so embedded frameworks (e.g. UnityFramework) read guest Darwin TLS
                            // in a single cycle without SIGTRAP overhead.
                            Some(0xaa12_03e0 | (w & 31))
                        } else if (w & !31) == 0xd53b_d040 {
                            // Rewrite `mrs xN, TPIDR_EL0` -> `mov xN, #0` (Darwin CPU number).
                            Some(0xd280_0000 | (w & 31))
                        } else if is_arm64e_dylib {
                            super::pacstrip::rewrite_word(w).0
                        } else {
                            None
                        };
                        if let Some(v) = replacement {
                            seg_bytes[scan..scan + 4].copy_from_slice(&v.to_le_bytes());
                        }
                        scan += 4;
                    }
                }
            }
            elf_segs.push(super::elf_builder::EmbeddedDylibSegmentData {
                vm_offset: s.vm_address - dylib_base,
                vm_size: s.vm_size,
                file_offset: s.file_offset,
                file_size: s.file_size,
                protection: s.protection,
                bytes: seg_bytes,
            });
        }
        total_embedded_segs += elf_segs.len();
        out.push(super::elf_builder::EmbeddedDylibData {
            relative_path: rel,
            span,
            file_size: bytes.len() as u64,
            slice_offset: m.slice_offset as u64,
            signature_offset: sig_off,
            signature_size: sig_sz,
            code_end,
            segments: elf_segs,
        });
    }
    out
}

pub(crate) fn is_arm64e_subtype(cpu_subtype: u32) -> bool {
    let base = cpu_subtype & 0x00ff_ffff;
    base == 2 || (cpu_subtype & 0x8000_0000) != 0
}

pub fn pack(input: &Path, out: &Path, role: &str) -> Result<()> {
    if !matches!(role, "target" | "bootstrap" | "dyld") {
        return Err("invalid Mach-O role".into());
    }
    let path = input.canonicalize().map_err(|e| e.to_string())?;
    let mut b = read(&path)?;
    let mut m = macho::parse(&b)?;
    let is_arm64e = is_arm64e_subtype(m.cpu_subtype);
    if m.architecture != "arm64"
        || m.encrypted
        || !matches!(m.file_type, 2 | 7)
        || (role == "target" && (m.file_type != 2 || (!is_arm64e && (m.cpu_subtype & 0x00ff_ffff) != 0)))
    {
        return Err("AOT requires ARM64/ARM64e executable or bootstrap dyld".into());
    }
    if role == "target" && is_arm64e {
        // Strip PAC instructions for keys-off runtime execution and normalize subtype to arm64.
        let pac = super::pacstrip::strip_macho_code(&mut b)?;
        if !pac.left.is_empty() {
            return Err(format!(
                "unrewritable PAC instructions remain in arm64e target ({} sites)",
                pac.left.len()
            ));
        }
        let subtype_off = m.slice_offset + 8;
        if subtype_off + 4 <= b.len() {
            b[subtype_off..subtype_off + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        m = macho::parse(&b)?;
    }
    let target_plan = if role == "target" {
        let fixups = macho::fixups::parse(&b, &m)?;
        let swift = audit(&b, &m, &fixups)?;
        Some((fixups, swift))
    } else {
        None
    };
    let mut segs = m
        .segments
        .iter()
        .filter(|s| s.protection != 0 && s.vm_size != 0)
        .collect::<Vec<_>>();
    segs.sort_by_key(|s| s.vm_address);
    let text = segs.first().ok_or("missing segments")?;
    if text.name != "__TEXT" || text.file_offset != 0 {
        return Err("expected __TEXT first at file zero".into());
    }
    let base = text.vm_address;
    let end = segs.iter().map(|s| s.vm_address + s.vm_size).max().unwrap();
    if end - base > 512 * 1024 * 1024 || m.entry_vm_address.is_none() {
        return Err("unsupported span or entry".into());
    }
    let quoted = path
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    let entry_offset = m.entry_vm_address.unwrap() - base;
    let entry_original_word =
        if role == "target" && (entry_offset as usize) <= b.len().saturating_sub(4) {
            cache::u32le(&b, entry_offset as usize)?
        } else {
            0
        };
    let replay_kind = entry_replay_kind(entry_original_word);
    let entry_witness_installed = role == "target"
        && replay_kind != 0
        && entry_offset >= m.slice_offset as u64 + text.file_offset
        && entry_offset + 4 <= m.slice_offset as u64 + text.file_offset + text.file_size
        && !target_plan.as_ref().is_some_and(|(_, swift)| {
            swift
                .addresses
                .iter()
                .any(|(_, file, _, _)| *file == entry_offset)
        });
    let mut asm = String::from("// Generated by hm-tools; original Mach-O segment bytes.\n");
    let mut ld = String::from("SECTIONS {\n");
    let mut h=format!("#pragma once\n#include <stdint.h>\nextern \"C\" const uint8_t hm_{role}_image[];\n#define HM_{}_SPAN {}ULL\n#define HM_{}_ENTRY_OFFSET {}ULL\n",role.to_uppercase(),end-base,role.to_uppercase(),entry_offset);
    if role == "target" {
        writeln!(
            h,
            "#define HM_TARGET_ENTRY_ORIGINAL_WORD {entry_original_word:#x}U"
        )
        .unwrap();
        writeln!(h, "#define HM_TARGET_ENTRY_REPLAY_KIND {replay_kind}U").unwrap();
        writeln!(
            h,
            "#define HM_TARGET_ENTRY_WITNESS_INSTALLED {}U",
            if entry_witness_installed { 1 } else { 0 }
        )
        .unwrap();
        h.push_str("#define HM_TARGET_ENTRY_WITNESS_INSTRUCTION 0xd43fffc0U\n");
    }
    for (i, s) in segs.iter().enumerate() {
        if s.protection & 6 == 6 {
            return Err("writable executable segment".into());
        }
        let flags = if s.protection & 4 != 0 {
            "ax"
        } else if s.protection & 2 != 0 {
            "aw"
        } else {
            "a"
        };
        writeln!(
            asm,
            ".section .hm_{role}_{i},\"{flags}\",%progbits\n.p2align 2"
        )
        .unwrap();
        if i == 0 {
            writeln!(
                asm,
                ".global hm_{role}_image\n.hidden hm_{role}_image\nhm_{role}_image:"
            )
            .unwrap()
        }
        if s.file_size > 0 {
            let mut at = m.slice_offset as u64 + s.file_offset;
            let end = at + s.file_size;
            if let Some((_, swift)) = &target_plan {
                let mut patches: Vec<(u64, u32)> = swift
                    .addresses
                    .iter()
                    .filter(|&&(_, file, _, _)| file >= at && file + 4 <= end)
                    .map(|&(_, file, _, _)| (file, VWT_ADDRESS_BRK))
                    .collect();
                if i == 0 && role == "target" && entry_witness_installed {
                    let entry = entry_offset;
                    // Observe only exact prologues that native can replay
                    // losslessly. Other entry instructions remain unchanged.
                    if entry < at
                        || entry + 4 > end
                        || cache::u32le(&b, entry as usize)? != entry_original_word
                        || patches.iter().any(|&(off, _)| off == entry)
                    {
                        return Err(
                            "entry witness metadata does not match its emission site".into()
                        );
                    }
                    patches.push((entry, 0xd43fffc0));
                }
                patches.sort_unstable_by_key(|&(off, _)| off);
                for (off, word) in patches {
                    if off < at || off + 4 > end {
                        return Err(
                            "overlapping target patch site during Mach-O emission".into()
                        );
                    }
                    if off > at {
                        writeln!(asm, ".incbin \"{quoted}\", {at}, {}", off - at).unwrap();
                    }
                    writeln!(asm, ".word {word:#x}").unwrap();
                    at = off + 4;
                }
            }
            if at < end {
                writeln!(asm, ".incbin \"{quoted}\", {at}, {}", end - at).unwrap()
            }
        }
        writeln!(asm, ".zero {}", s.vm_size - s.file_size).unwrap();
        let a = if i == 0 {
            "ALIGN(0x4000)".into()
        } else {
            format!("(ADDR(.hm_{role}_0) + {})", s.vm_address - base)
        };
        writeln!(ld, "  .hm_{role}_{i} {a} : {{ KEEP(*(.hm_{role}_{i})) }}").unwrap()
    }
    if role == "target" {
        h.push_str("struct HmTargetSegment { uint64_t offset, size, protection; };\nstatic constexpr HmTargetSegment HM_TARGET_SEGMENTS[] = {\n");
        for s in &segs {
            writeln!(
                h,
                "{{{}ULL, {}ULL, {}ULL}},",
                s.vm_address - base,
                s.vm_size,
                s.protection
            )
            .unwrap()
        }
        h.push_str("};\n");
        let (f, s) = target_plan.as_ref().unwrap();
        let cache_path = std::env::var_os("HARMONIOS_IOS_CACHE_PATH")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| {
                root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e")
            });
        let c = cache::load(&cache_path)?;
        let ob = objc(&m, f, &c)?;
        writeln!(
            h,
            "#define HM_TARGET_SWIFT_VWT_ADDRESS_BRK {VWT_ADDRESS_BRK}U"
        )
        .unwrap();
        array(&mut h,"HM_TARGET_SWIFT_VWT_ADDRESS_SITE",
            "struct HmTargetSwiftVwtAddressSite { uint64_t pc, fileOffset; uint32_t metadataLoad, operation; };",
            s.addresses.iter().map(|(pc,file,load,op)|format!("{{{pc}ULL,{file}ULL,{load}U,{op}U}}" )).collect(),"{0,0,0,0}");
        array(
            &mut h,
            "HM_TARGET_SWIFT_LOCAL_TYPE",
            "struct HmTargetSwiftLocalType { uint64_t offset, first, second; };",
            s.nominal
                .iter()
                .map(|(o, a, b)| format!("{{{o}ULL,{a}ULL,{b}ULL}}"))
                .collect(),
            "{0,0,0}",
        );
        array(
            &mut h,
            "HM_TARGET_SWIFT_LOCAL_CONFORMANCE",
            "struct HmTargetSwiftLocalConformance { uint64_t offset, first, second; };",
            s.local
                .iter()
                .map(|(a, b, c)| format!("{{{a}ULL, {b}ULL, {c}ULL}}"))
                .collect(),
            "{0,0,0}",
        );
        array(&mut h,"HM_TARGET_SWIFT_VALUE_WITNESS_LOAD","struct HmTargetSwiftValueWitnessLoad { uint64_t pc; uint32_t metadataLoad, layoutLoad; };",s.vwt.iter().map(|(a,b,c)|format!("{{{a}ULL, {b}U, {c}U}}" )).collect(),"{0,0,0}");
        array(
            &mut h,
            "HM_TARGET_SWIFT_OPAQUE",
            "struct HmTargetSwiftOpaque { uint64_t offset, header, accessor; };",
            s.opaque
                .iter()
                .map(|(a, b, c)| format!("{{{a}ULL, {b}ULL, {c}ULL}}"))
                .collect(),
            "{0,0,0}",
        );
        let mut wit = vec![];
        for (slot, caller, lib, name, weak) in &s.witness {
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            match cache::export(&c, lib, name, true) {
                Ok(t) => wit.push(format!("{{{slot}ULL, {t}ULL, {caller}ULL}}")),
                Err(_) if *weak => continue,
                Err(err) => return Err(err),
            }
        }
        array(
            &mut h,
            "HM_TARGET_SWIFT_WITNESS",
            "struct HmTargetSwiftWitness { uint64_t slot, target, caller; };",
            wit,
            "{0,0,0}",
        );
        let mut pro = vec![];
        let mut plan = vec![];
        let mut resolved_libs = BTreeSet::new();
        for (slot, lib, name, diversity) in &s.protocols {
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            let t = if *diversity == 0x2e3f {
                cache::value_witness_export(&c, lib, name)?
            } else {
                cache::export(&c, lib, name, true)?
            };
            resolved_libs.insert(lib.clone());
            pro.push(format!(
                "{{{slot}ULL, {t}ULL,1ULL,0ULL,0ULL,{diversity}ULL}}"
            ));
            plan.push(serde_json::json!({"slot":slot,"target":t,"library":lib,"symbol":name,"key":"DA","diversity":diversity}))
        }
        for (slot, lib, name, diversity) in &s.weak_protocols {
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            let resolved = if *diversity == 0x2e3f {
                cache::value_witness_export(&c, lib, name)
            } else {
                cache::export(&c, lib, name, true)
            };
            if let Ok(t) = resolved {
                resolved_libs.insert(lib.clone());
                pro.push(format!(
                    "{{{slot}ULL, {t}ULL,1ULL,0ULL,0ULL,{diversity}ULL}}"
                ));
                plan.push(serde_json::json!({"slot":slot,"target":t,"library":lib,"symbol":name,"key":"DA","diversity":diversity}));
            }
        }
        for (slot, target, first, second) in &s.types {
            pro.push(format!(
                "{{{slot}ULL,{target}ULL,0ULL,{first}ULL,{second}ULL,44678ULL}}"
            ));
            plan.push(serde_json::json!({"slot":slot,"target":target,"local":true,"header":[first,second],"key":"DA","diversity":0xae86}));
        }
        for (slot, target, kind, descriptor, functions) in &s.local_vwt {
            pro.push(format!(
                "{{{slot}ULL,{target}ULL,2ULL,{kind}ULL,{descriptor}ULL,11839ULL}}"
            ));
            plan.push(serde_json::json!({"slot":slot,"target":target,"localValueWitnessTable":true,"metadataKind":kind,"typeDescriptor":descriptor,"functions":functions,"key":"DA","diversity":0x2e3f}));
        }
        array(
            &mut h,
            "HM_TARGET_SWIFT_ABI_REFERENCE",
            "struct HmTargetSwiftAbiReference { uint64_t slot, target, cacheTarget, first, second, diversity; };",
            pro,
            "{0,0,0,0,0,0}",
        );
        let mut libraries = resolved_libs;
        libraries.insert("/usr/lib/swift/libswiftCore.dylib".into());
        let selected_path = root().join("artifacts/ios27-aot/package.json");
        if selected_path.is_file() {
            let selected = super::json(&selected_path)?;
            if selected["primaryUUID"] != c.files[0].uuid {
                return Err("selected code belongs to a different cache".into());
            }
            for image in selected["demandImages"].as_array().into_iter().flatten() {
                if let Some(path) = image["path"].as_str() {
                    libraries.insert(path.to_owned());
                }
            }
        }
        let mut auth_sites = vec![];
        for library in libraries {
            let Some(image) = cache::find_image(&c, &library) else {
                continue;
            };
            let Ok(img) = cache::image(&c, image.address) else {
                continue;
            };
            for sec in img.sections {
                if sec.flags & 0x80000400 == 0 {
                    continue;
                }
                for offset in (0..sec.size).step_by(16 * 1024 * 1024) {
                    let start = offset.saturating_sub(12);
                    let end = (offset + 16 * 1024 * 1024 + 16).min(sec.size);
                    let Ok(code) = cache::vm(&c, sec.address + start, (end - start) as usize) else {
                        continue;
                    };
                    for at in (12..code.len().saturating_sub(15)).step_by(4) {
                        let checked = u32le(&code, at + 4)? == 0xaa1003f1
                            && u32le(&code, at + 8)? == 0xdac147f1
                            && u32le(&code, at + 12)? == 0xeb11021f;
                        let witness = u32le(&code, at - 4)? == 0xf2e5c7f1;
                        if u32le(&code, at)? == 0xdac11a30 && (checked || witness) {
                            auth_sites.push((
                                sec.address + start + at as u64 - c.preferred_base,
                                u64le(&code, at - 12)?,
                                u64le(&code, at - 4)?,
                            ));
                        }
                    }
                }
            }
        }
        auth_sites.sort();
        auth_sites.dedup();
        let mut objc_runtime = vec![];
        for name in [
            "_objc_getClass",
            "_objc_allocateClassPair",
            "_objc_registerClassPair",
            "_class_addMethod",
            "_object_getClass",
            "_class_getName",
            "_class_copyIvarList",
            "_ivar_getName",
            "_ivar_getOffset",
            "_ivar_getTypeEncoding",
            "_sel_registerName",
            "_sel_getName",
            "_class_addProtocol",
            "_class_conformsToProtocol",
            "_objc_getProtocol",
            "_protocol_getName",
            "_class_getMethodImplementation",
            "_class_respondsToSelector",
            "_class_copyMethodList",
            "_method_getName",
            "_method_getImplementation",
            "_method_getTypeEncoding",
            "_class_getSuperclass",
            "_class_getInstanceMethod",
            "_objc_copyProtocolList",
            "_protocol_getMethodDescription",
            "_objc_setExceptionPreprocessor",
        ] {
            let offset = cache::code_export(&c, "/usr/lib/libobjc.A.dylib", name)?;
            if cache::location(&c, c.preferred_base + offset, 4)?
                .1
                .protection
                & 4
                == 0
            {
                return Err(format!("ObjC runtime symbol is not executable: {name}"));
            }
            objc_runtime.push(format!("{{\"{name}\",{offset}ULL}}"));
        }
        let free = cache::code_export(&c, "/usr/lib/system/libsystem_malloc.dylib", "_free")?;
        objc_runtime.push(format!("{{\"_free\",{free}ULL}}"));
        let dlopen = cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlopen")?;
        objc_runtime.push(format!("{{\"_dlopen\",{dlopen}ULL}}"));
        let dlsym = cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlsym")?;
        objc_runtime.push(format!("{{\"_dlsym\",{dlsym}ULL}}"));
        array(
            &mut h,
            "HM_TARGET_OBJC_RUNTIME_SYMBOL",
            "struct HmTargetObjcRuntimeSymbol { const char *name; uint64_t offset; };",
            objc_runtime,
            "{nullptr,0}",
        );
        let idle_ranges = collect_runloop_extents(&c)?;
        array(
            &mut h,
            "HM_TARGET_SCENE_IDLE_RANGE",
            "struct HmTargetSceneIdleRange { uint64_t begin, end; };",
            idle_ranges
                .iter()
                .map(|(begin, end)| format!("{{{begin}ULL,{end}ULL}}"))
                .collect(),
            "{0,0}",
        );
        array(
            &mut h,
            "HM_TARGET_SWIFT_ABI_AUTH_SITE",
            "struct HmTargetSwiftAbiAuthSite { uint64_t pc, first, second; };",
            auth_sites
                .iter()
                .map(|(pc, a, b)| format!("{{{pc}ULL,{a}ULL,{b}ULL}}"))
                .collect(),
            "{0,0,0}",
        );
        let uuid = &c.files[0].uuid;
        let u = (0..uuid.len())
            .step_by(2)
            .map(|i| {
                u8::from_str_radix(&uuid[i..i + 2], 16)
                    .map(|v| v.to_string())
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>>>()?;
        writeln!(
            h,
            "static constexpr uint8_t HM_TARGET_OBJC_CACHE_UUID[] = {{{}}};",
            u.join(",")
        )
        .unwrap();
        array(
            &mut h,
            "HM_TARGET_OBJC_POINTER",
            "struct HmTargetObjcPointer { uint64_t slot, target, diversity, cacheTarget; };",
            ob.iter()
                .map(|(a, b, c, d)| format!("{{{a}ULL, {b}ULL, {c}ULL, {d}ULL}}"))
                .collect(),
            "{0,0,0,0}",
        );
        emit_embedded_dylibs(&path, &mut asm, &mut ld, &mut h)?;
        write_json(
            &out.join("abi-plan.json"),
            &serde_json::json!({"imageSHA256":hash(&b),"cacheUUID":uuid,"entryOffset":entry_offset,"entryOriginalWord":format!("{entry_original_word:#010x}"),"entryReplayKind":replay_kind,"entryWitnessInstalled":entry_witness_installed,"entryWitnessInstruction":"0xd43fffc0","abiDataReferences":plan,"abiDataAuthSites":auth_sites,"sceneIdleRanges":idle_ranges,"localTypes":s.nominal,"localConformances":s.local,"valueWitnessLoads":s.vwt,"valueWitnessAddressBridges":s.addresses,"bridgeInstruction":VWT_ADDRESS_BRK,"opaqueThunks":s.opaque,"objcPointers":ob}),
        )?;
    }
    if role != "target" {
        writeln!(asm,".section .rodata.hm_{role}_original,\"a\",%progbits\n.p2align 3\n.global hm_{role}_original\n.hidden hm_{role}_original\nhm_{role}_original:\n.incbin \"{quoted}\"").unwrap();
        writeln!(
            h,
            "extern \"C\" const uint8_t hm_{role}_original[];\n#define HM_{}_ORIGINAL_SIZE {}ULL",
            role.to_uppercase(),
            b.len()
        )
        .unwrap()
    }
    if role == "dyld" {
        h.push_str("struct HmDyldSegment { uint64_t offset, size, protection; };\nstatic constexpr HmDyldSegment HM_DYLD_SEGMENTS[] = {\n");
        for s in &segs {
            writeln!(
                h,
                "{{{}ULL,{}ULL,{}ULL}},",
                s.vm_address - base,
                s.vm_size,
                s.protection
            )
            .unwrap()
        }
        h.push_str("};\n")
    }
    asm.push_str(".section .note.GNU-stack,\"\",%progbits\n");
    ld.push_str("} INSERT BEFORE .data;\n");
    write(&out.join(format!("packed_{role}.S")), asm)?;
    write(&out.join(format!("packed_{role}.h")), h)?;
    write(&out.join(format!("packed_{role}.ld")), ld)?;
    write_json(&out.join("layout.json"), &m)
}

/// Directly compile a Mach-O ARM64 executable into a HarmonyOS AArch64 ELF64
/// shared library (`libhm_target_<module>.so`) in memory without writing an
/// intermediate `.so` to disk.
pub fn build_target_elf_bytes(
    input: &Path,
    cache_path: &Path,
    soname: &str,
) -> Result<(Vec<u8>, serde_json::Value)> {
    let path = input.canonicalize().map_err(|e| e.to_string())?;
    let mut b = read(&path)?;
    let mut m = macho::parse(&b)?;
    let is_arm64e = is_arm64e_subtype(m.cpu_subtype);
    let is_executable = m.file_type == 2;
    let is_loadable_image = matches!(m.file_type, 2 | 6 | 8); // MH_EXECUTE | MH_DYLIB | MH_BUNDLE
    if m.architecture != "arm64"
        || m.encrypted
        || !is_loadable_image
        || (!is_arm64e && (m.cpu_subtype & 0x00ff_ffff) != 0)
    {
        return Err(format!(
            "AOT target ELF requires unencrypted ARM64/ARM64e Mach-O executable/dylib/bundle (type={})",
            m.file_type
        ));
    }
    if is_arm64e {
        // Strip PAC instructions for keys-off runtime execution and normalize subtype to arm64.
        let pac = super::pacstrip::strip_macho_code(&mut b)?;
        if !pac.left.is_empty() {
            return Err(format!(
                "unrewritable PAC instructions remain in arm64e target ({} sites)",
                pac.left.len()
            ));
        }
        let subtype_off = m.slice_offset + 8;
        if subtype_off + 4 <= b.len() {
            b[subtype_off..subtype_off + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        m = macho::parse(&b)?;
    }
    let f = macho::fixups::parse(&b, &m)?;
    let s = audit(&b, &m, &f)?;
    let mut segs = m
        .segments
        .iter()
        .filter(|seg| seg.protection != 0 && seg.vm_size != 0)
        .collect::<Vec<_>>();
    segs.sort_by_key(|seg| seg.vm_address);
    let text = segs.first().ok_or("missing segments")?;
    if text.name != "__TEXT" || text.file_offset != 0 {
        return Err("expected __TEXT first at file zero".into());
    }
    let base = text.vm_address;
    let end = segs.iter().map(|seg| seg.vm_address + seg.vm_size).max().unwrap();
    if end - base > 512 * 1024 * 1024 || (is_executable && m.entry_vm_address.is_none()) {
        return Err("unsupported span or entry".into());
    }
    let entry_offset = m.entry_vm_address.map(|e| e.saturating_sub(base)).unwrap_or(0);
    let entry_original_word = if is_executable && (entry_offset as usize) <= b.len().saturating_sub(4) {
        cache::u32le(&b, entry_offset as usize)?
    } else {
        0
    };
    let replay_kind = if is_executable {
        entry_replay_kind(entry_original_word)
    } else {
        0
    };
    let entry_witness_installed = is_executable
        && replay_kind != 0
        && entry_offset >= m.slice_offset as u64 + text.file_offset
        && entry_offset + 4 <= m.slice_offset as u64 + text.file_offset + text.file_size
        && !s.addresses.iter().any(|(_, file, _, _)| *file == entry_offset);

    let mut elf_segments = Vec::with_capacity(segs.len());
    for (i, seg) in segs.iter().enumerate() {
        if seg.protection & 6 == 6 {
            return Err("writable executable segment".into());
        }
        let mut seg_bytes = vec![0u8; seg.vm_size as usize];
        if seg.file_size > 0 {
            let src_start = m.slice_offset + seg.file_offset as usize;
            let src_end = src_start + seg.file_size as usize;
            let src = b
                .get(src_start..src_end)
                .ok_or("truncated Mach-O segment bytes")?;
            seg_bytes[..src.len()].copy_from_slice(src);

            if (seg.protection & 4) != 0 {
                let code_ranges: Vec<(usize, usize)> = m
                    .sections
                    .iter()
                    .filter(|sec| {
                        let off = u64::from(sec.file_offset);
                        (sec.flags & 0x8000_0400) != 0
                            && off >= seg.file_offset
                            && off + sec.size <= seg.file_offset + seg.file_size
                    })
                    .map(|sec| {
                        let rel_start = (u64::from(sec.file_offset) - seg.file_offset) as usize;
                        let rel_end = rel_start.saturating_add(sec.size as usize).min(src.len());
                        (rel_start, rel_end)
                    })
                    .collect();
                for (r_start, r_end) in code_ranges {
                    let mut scan = r_start;
                    while scan + 4 <= r_end {
                        let w = u32::from_le_bytes(seg_bytes[scan..scan + 4].try_into().unwrap());
                        let replacement = if w == DARWIN_SVC_80 {
                            Some(HARMONIOS_SVC_BRK)
                        } else if (w & !31) == 0xd53b_d060 {
                            Some(0xd429_4000 | ((w & 31) << 5))
                        } else if (w & !31) == 0xd53b_d040 {
                            Some(0xd280_0000 | (w & 31))
                        } else {
                            None
                        };
                        if let Some(v) = replacement {
                            seg_bytes[scan..scan + 4].copy_from_slice(&v.to_le_bytes());
                        }
                        scan += 4;
                    }
                }
            }

            let seg_file_start = m.slice_offset as u64 + seg.file_offset;
            let seg_file_end = seg_file_start + seg.file_size;
            for &(_, file, _, _) in &s.addresses {
                if file >= seg_file_start && file + 4 <= seg_file_end {
                    let rel = (file - seg_file_start) as usize;
                    seg_bytes[rel..rel + 4].copy_from_slice(&VWT_ADDRESS_BRK.to_le_bytes());
                }
            }
            if i == 0 && entry_witness_installed {
                if entry_offset < seg_file_start || entry_offset + 4 > seg_file_end {
                    return Err("entry witness site outside __TEXT".into());
                }
                let rel = (entry_offset - seg_file_start) as usize;
                seg_bytes[rel..rel + 4].copy_from_slice(&0xd43f_ffc0u32.to_le_bytes());
            }
        }
        elf_segments.push(super::elf_builder::TargetSegmentData {
            offset: seg.vm_address - base,
            vm_size: seg.vm_size,
            protection: u64::from(seg.protection),
            bytes: seg_bytes,
        });
    }

    let c = cache::load(cache_path)?;
    // Native arm64e binaries (Apple system apps) already carry exact arm64e
    // PAC-authenticated chained fixups on every ObjC/Swift slot that requires
    // signing; skip arm64->arm64e synthetic PAC-upgrade cache lookups.
    let mut ob = Vec::new();
    let mut witnesses = Vec::new();
    let mut abi_refs = Vec::new();
    let mut resolved_libs = BTreeSet::new();
    if !is_arm64e {
        ob = objc(&m, &f, &c)?;

        witnesses.reserve(s.witness.len());
        for (slot, caller, lib, name, weak) in &s.witness {
            let lib = normalize_swift_cache_library(lib);
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            match cache::export(&c, &lib, name, true) {
                Ok(t) => witnesses.push((*slot, t, *caller)),
                Err(_) if *weak => continue,
                Err(err) => return Err(err),
            }
        }

        for (slot, lib, name, diversity) in &s.protocols {
            let lib = normalize_swift_cache_library(lib);
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            let t = if *diversity == 0x2e3f {
                cache::value_witness_export(&c, &lib, name)?
            } else {
                cache::export(&c, &lib, name, true)?
            };
            resolved_libs.insert(lib.into_owned());
            abi_refs.push((*slot, t, 1u64, 0u64, 0u64, *diversity));
        }
        for (slot, lib, name, diversity) in &s.weak_protocols {
            let lib = normalize_swift_cache_library(lib);
            if lib.starts_with("@rpath/")
                || lib.starts_with("@executable_path/")
                || lib.starts_with("@loader_path/")
            {
                continue;
            }
            let resolved = if *diversity == 0x2e3f {
                cache::value_witness_export(&c, &lib, name)
            } else {
                cache::export(&c, &lib, name, true)
            };
            if let Ok(t) = resolved {
                resolved_libs.insert(lib.into_owned());
                abi_refs.push((*slot, t, 1u64, 0u64, 0u64, *diversity));
            }
        }
    }
    for &(slot, target, first, second) in &s.types {
        abi_refs.push((slot, target, 0u64, first, second, 44678u64));
    }
    for (slot, target, kind, descriptor, _) in &s.local_vwt {
        abi_refs.push((*slot, *target, 2u64, *kind, *descriptor, 11839u64));
    }

    let mut libraries = resolved_libs;
    libraries.insert("/usr/lib/swift/libswiftCore.dylib".into());
    let selected_path = root().join("artifacts/ios27-aot/package.json");
    if selected_path.is_file() {
        if let Ok(selected) = super::json(&selected_path) {
            if selected["primaryUUID"] == c.files[0].uuid {
                for image in selected["demandImages"].as_array().into_iter().flatten() {
                    if let Some(p) = image["path"].as_str() {
                        libraries.insert(p.to_owned());
                    }
                }
            }
        }
    }
    let mut auth_sites = vec![];
    for library in libraries {
        let Some(image) = cache::find_image(&c, &library) else {
            continue;
        };
        for sec in cache::image(&c, image.address)?.sections {
            if sec.flags & 0x80000400 == 0 {
                continue;
            }
            for offset in (0..sec.size).step_by(16 * 1024 * 1024) {
                let start = offset.saturating_sub(12);
                let end_s = (offset + 16 * 1024 * 1024 + 16).min(sec.size);
                let Ok(code) = cache::vm(&c, sec.address + start, (end_s - start) as usize) else {
                    continue;
                };
                for at in (12..code.len().saturating_sub(15)).step_by(4) {
                    let checked = u32le(&code, at + 4)? == 0xaa1003f1
                        && u32le(&code, at + 8)? == 0xdac147f1
                        && u32le(&code, at + 12)? == 0xeb11021f;
                    let witness = u32le(&code, at - 4)? == 0xf2e5c7f1;
                    if u32le(&code, at)? == 0xdac11a30 && (checked || witness) {
                        auth_sites.push((
                            sec.address + start + at as u64 - c.preferred_base,
                            u64le(&code, at - 12)?,
                            u64le(&code, at - 4)?,
                        ));
                    }
                }
            }
        }
    }
    auth_sites.sort();
    auth_sites.dedup();

    let mut objc_runtime_symbols = Vec::new();
    for name in [
        "_objc_getClass",
        "_objc_allocateClassPair",
        "_objc_registerClassPair",
        "_class_addMethod",
        "_object_getClass",
        "_class_getName",
        "_class_copyIvarList",
        "_ivar_getName",
        "_ivar_getOffset",
        "_ivar_getTypeEncoding",
        "_sel_registerName",
        "_sel_getName",
        "_class_addProtocol",
        "_class_conformsToProtocol",
        "_objc_getProtocol",
        "_protocol_getName",
        "_class_getMethodImplementation",
        "_class_respondsToSelector",
        "_class_copyMethodList",
        "_method_getName",
        "_method_getImplementation",
        "_method_getTypeEncoding",
        "_class_getSuperclass",
        "_class_getInstanceMethod",
        "_objc_copyProtocolList",
        "_protocol_getMethodDescription",
        "_objc_setExceptionPreprocessor",
    ] {
        let offset = cache::code_export(&c, "/usr/lib/libobjc.A.dylib", name)?;
        objc_runtime_symbols.push((name.to_string(), offset));
    }
    objc_runtime_symbols.push((
        "_free".to_string(),
        cache::code_export(&c, "/usr/lib/system/libsystem_malloc.dylib", "_free")?,
    ));
    objc_runtime_symbols.push((
        "_dlopen".to_string(),
        cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlopen")?,
    ));
    objc_runtime_symbols.push((
        "_dlsym".to_string(),
        cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlsym")?,
    ));

    let idle_ranges = collect_runloop_extents(&c)?;
    let uuid_hex = &c.files[0].uuid;
    let mut uuid_bytes = [0u8; 16];
    if uuid_hex.len() == 32 {
        for i in 0..16 {
            uuid_bytes[i] =
                u8::from_str_radix(&uuid_hex[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
        }
    }

    let embedded_dylibs = collect_embedded_dylibs_for_elf(&path);
    let embedded_dylib_count = embedded_dylibs.len();

    let cache_overlays = if is_arm64e {
        if let Some(ioscache_so) = std::env::var_os("HM_IOSCACHE_SO_FOR_OVERLAY") {
            let ioscache_so = std::path::PathBuf::from(ioscache_so);
            if ioscache_so.is_file() {
                let ovs = super::cache_pack::compute_missing_cache_overlays(
                    &path,
                    cache_path,
                    &ioscache_so,
                )?;
                let total_mb: f64 =
                    ovs.iter().map(|o| o.bytes.len()).sum::<usize>() as f64 / (1024.0 * 1024.0);
                eprintln!(
                    "==> computed {} missing PrivateFramework cache overlays ({:.2} MiB)",
                    ovs.len(),
                    total_mb
                );
                ovs
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let cache_overlay_count = cache_overlays.len();

    let elf_input = super::elf_builder::TargetElfInput {
        span: end - base,
        entry_offset,
        entry_original_word,
        entry_replay_kind: replay_kind,
        entry_witness_installed: u32::from(entry_witness_installed),
        entry_witness_instruction: 0xd43f_ffc0,
        swift_vwt_address_brk: VWT_ADDRESS_BRK,
        segments: elf_segments,
        swift_vwt_address_sites: s.addresses.clone(),
        swift_local_types: s.nominal.clone(),
        swift_local_conformances: s.local.clone(),
        swift_value_witness_loads: s.vwt.clone(),
        swift_opaques: s.opaque.clone(),
        swift_witnesses: witnesses,
        swift_abi_references: abi_refs,
        objc_runtime_symbols,
        scene_idle_ranges: idle_ranges,
        swift_abi_auth_sites: auth_sites,
        objc_cache_uuid: uuid_bytes,
        objc_pointers: ob,
        embedded_dylibs,
        cache_overlays,
    };

    let elf_bytes = super::elf_builder::build_target_elf(soname, &elf_input)?;
    let info = serde_json::json!({
        "soname": soname,
        "elfBytes": elf_bytes.len(),
        "imageSHA256": hash(&b),
        "cacheUUID": uuid_hex,
        "span": end - base,
        "entryOffset": entry_offset,
        "entryWitnessInstalled": entry_witness_installed,
        "embeddedDylibCount": embedded_dylib_count,
        "cacheOverlayCount": cache_overlay_count,
        "pureRustElf": true,
    });
    Ok((elf_bytes, info))
}

/// Preloaded shared-cache metadata for fast batch compilation of multiple
/// `arm64e` iOS system binaries (`launchd`, `backboardd`, `SpringBoard`, daemons)
/// without reloading `dyld_shared_cache` or re-scanning Swift auth sites per binary.
pub struct PreloadedArm64eCacheContext {
    pub cache_uuid_hex: String,
    pub objc_cache_uuid: [u8; 16],
    pub objc_runtime_symbols: Vec<(String, u64)>,
    pub scene_idle_ranges: Vec<(u64, u64)>,
    pub swift_abi_auth_sites: Vec<(u64, u64, u64)>,
}

impl PreloadedArm64eCacheContext {
    pub fn load(cache_path: &Path) -> Result<Self> {
        let c = cache::load(cache_path)?;
        let mut libraries = BTreeSet::new();
        libraries.insert("/usr/lib/swift/libswiftCore.dylib".to_string());
        let selected_path = root().join("artifacts/ios27-aot/package.json");
        if selected_path.is_file() {
            if let Ok(selected) = super::json(&selected_path) {
                if selected["primaryUUID"] == c.files[0].uuid {
                    for image in selected["demandImages"].as_array().into_iter().flatten() {
                        if let Some(p) = image["path"].as_str() {
                            libraries.insert(p.to_owned());
                        }
                    }
                }
            }
        }
        let mut auth_sites = Vec::new();
        for library in libraries {
            let Some(image) = cache::find_image(&c, &library) else {
                continue;
            };
            let Ok(meta) = cache::image(&c, image.address) else {
                continue;
            };
            for sec in meta.sections {
                if sec.flags & 0x8000_0400 == 0 {
                    continue;
                }
                for offset in (0..sec.size).step_by(16 * 1024 * 1024) {
                    let start = offset.saturating_sub(12);
                    let end_s = (offset + 16 * 1024 * 1024 + 16).min(sec.size);
                    let Ok(code) = cache::vm(&c, sec.address + start, (end_s - start) as usize) else {
                        continue;
                    };
                    for at in (12..code.len().saturating_sub(15)).step_by(4) {
                        let checked = u32le(&code, at + 4)? == 0xaa10_03f1
                            && u32le(&code, at + 8)? == 0xdac1_47f1
                            && u32le(&code, at + 12)? == 0xeb11_021f;
                        let witness = u32le(&code, at - 4)? == 0xf2e5_c7f1;
                        if u32le(&code, at)? == 0xdac1_1a30 && (checked || witness) {
                            auth_sites.push((
                                sec.address + start + at as u64 - c.preferred_base,
                                u64le(&code, at - 12)?,
                                u64le(&code, at - 4)?,
                            ));
                        }
                    }
                }
            }
        }
        auth_sites.sort();
        auth_sites.dedup();

        let mut objc_runtime_symbols = Vec::new();
        for name in [
            "_objc_getClass",
            "_objc_allocateClassPair",
            "_objc_registerClassPair",
            "_class_addMethod",
            "_object_getClass",
            "_class_getName",
            "_class_copyIvarList",
            "_ivar_getName",
            "_ivar_getOffset",
            "_ivar_getTypeEncoding",
            "_sel_registerName",
            "_sel_getName",
            "_class_addProtocol",
            "_class_conformsToProtocol",
            "_objc_getProtocol",
            "_protocol_getName",
            "_class_getMethodImplementation",
            "_class_respondsToSelector",
            "_class_copyMethodList",
            "_method_getName",
            "_method_getImplementation",
            "_method_getTypeEncoding",
            "_class_getSuperclass",
            "_class_getInstanceMethod",
            "_objc_copyProtocolList",
            "_protocol_getMethodDescription",
            "_objc_setExceptionPreprocessor",
        ] {
            let offset = cache::code_export(&c, "/usr/lib/libobjc.A.dylib", name)?;
            objc_runtime_symbols.push((name.to_string(), offset));
        }
        objc_runtime_symbols.push((
            "_free".to_string(),
            cache::code_export(&c, "/usr/lib/system/libsystem_malloc.dylib", "_free")?,
        ));
        objc_runtime_symbols.push((
            "_dlopen".to_string(),
            cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlopen")?,
        ));
        objc_runtime_symbols.push((
            "_dlsym".to_string(),
            cache::code_export(&c, "/usr/lib/system/libdyld.dylib", "_dlsym")?,
        ));

        let scene_idle_ranges = collect_runloop_extents(&c)?;
        let uuid_hex = c.files[0].uuid.clone();
        let mut objc_cache_uuid = [0u8; 16];
        if uuid_hex.len() == 32 {
            for i in 0..16 {
                objc_cache_uuid[i] =
                    u8::from_str_radix(&uuid_hex[i * 2..i * 2 + 2], 16).map_err(|e| e.to_string())?;
            }
        }
        Ok(Self {
            cache_uuid_hex: uuid_hex,
            objc_cache_uuid,
            objc_runtime_symbols,
            scene_idle_ranges,
            swift_abi_auth_sites: auth_sites,
        })
    }
}

/// Fast batch builder for `arm64e` iOS system executables using a preloaded cache
/// context and caller-supplied `cache_overlays` (also returns the PAC-stripped,
/// `arm64`-normalized Mach-O bytes to write back to `ios-root/`).
pub fn build_arm64e_system_target_elf_bytes(
    input: &Path,
    ctx: &PreloadedArm64eCacheContext,
    soname: &str,
    cache_overlays: Vec<super::elf_builder::CacheOverlayData>,
) -> Result<(Vec<u8>, Vec<u8>, serde_json::Value)> {
    let path = input.canonicalize().map_err(|e| e.to_string())?;
    let mut b = read(&path)?;
    let mut m = macho::parse(&b)?;
    let is_arm64e = is_arm64e_subtype(m.cpu_subtype);
    let is_executable = m.file_type == 2;
    let is_loadable_image = matches!(m.file_type, 2 | 6 | 8); // MH_EXECUTE | MH_DYLIB | MH_BUNDLE
    if m.architecture != "arm64"
        || m.encrypted
        || !is_loadable_image
        || (!is_arm64e && (m.cpu_subtype & 0x00ff_ffff) != 0)
    {
        return Err(format!(
            "{}: expected unencrypted ARM64/ARM64e Mach-O executable/dylib/bundle (type={})",
            input.display(),
            m.file_type
        ));
    }
    if is_arm64e {
        let pac = super::pacstrip::strip_macho_code(&mut b)?;
        if !pac.left.is_empty() {
            return Err(format!(
                "{}: unrewritable PAC instructions remain ({} sites)",
                input.display(),
                pac.left.len()
            ));
        }
        let subtype_off = m.slice_offset + 8;
        if subtype_off + 4 <= b.len() {
            b[subtype_off..subtype_off + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        m = macho::parse(&b)?;
    }
    let f = macho::fixups::parse(&b, &m)?;
    let s = audit(&b, &m, &f)?;
    let mut segs = m
        .segments
        .iter()
        .filter(|seg| seg.protection != 0 && seg.vm_size != 0)
        .collect::<Vec<_>>();
    segs.sort_by_key(|seg| seg.vm_address);
    let text = segs.first().ok_or("missing segments")?;
    if text.name != "__TEXT" || text.file_offset != 0 {
        return Err("expected __TEXT first at file zero".into());
    }
    let base = text.vm_address;
    let end = segs.iter().map(|seg| seg.vm_address + seg.vm_size).max().unwrap();
    if end - base > 512 * 1024 * 1024 || (is_executable && m.entry_vm_address.is_none()) {
        return Err("unsupported span or entry".into());
    }
    let entry_offset = m.entry_vm_address.map(|e| e.saturating_sub(base)).unwrap_or(0);
    let entry_original_word = if is_executable && (entry_offset as usize) <= b.len().saturating_sub(4) {
        cache::u32le(&b, entry_offset as usize)?
    } else {
        0
    };
    let replay_kind = if is_executable {
        entry_replay_kind(entry_original_word)
    } else {
        0
    };
    let entry_witness_installed = is_executable
        && replay_kind != 0
        && entry_offset >= m.slice_offset as u64 + text.file_offset
        && entry_offset + 4 <= m.slice_offset as u64 + text.file_offset + text.file_size
        && !s.addresses.iter().any(|(_, file, _, _)| *file == entry_offset);

    let mut elf_segments = Vec::with_capacity(segs.len());
    for (i, seg) in segs.iter().enumerate() {
        if seg.protection & 6 == 6 {
            return Err("writable executable segment".into());
        }
        let mut seg_bytes = vec![0u8; seg.vm_size as usize];
        if seg.file_size > 0 {
            let src_start = m.slice_offset + seg.file_offset as usize;
            let src_end = src_start + seg.file_size as usize;
            let src = b
                .get(src_start..src_end)
                .ok_or("truncated Mach-O segment bytes")?;
            seg_bytes[..src.len()].copy_from_slice(src);

            if (seg.protection & 4) != 0 {
                let code_ranges: Vec<(usize, usize)> = m
                    .sections
                    .iter()
                    .filter(|sec| {
                        let off = u64::from(sec.file_offset);
                        (sec.flags & 0x8000_0400) != 0
                            && off >= seg.file_offset
                            && off + sec.size <= seg.file_offset + seg.file_size
                    })
                    .map(|sec| {
                        let rel_start = (u64::from(sec.file_offset) - seg.file_offset) as usize;
                        let rel_end = rel_start.saturating_add(sec.size as usize).min(src.len());
                        (rel_start, rel_end)
                    })
                    .collect();
                for (r_start, r_end) in code_ranges {
                    let mut scan = r_start;
                    while scan + 4 <= r_end {
                        let w = u32::from_le_bytes(seg_bytes[scan..scan + 4].try_into().unwrap());
                        let replacement = if w == DARWIN_SVC_80 {
                            Some(HARMONIOS_SVC_BRK)
                        } else if (w & !31) == 0xd53b_d060 {
                            Some(0xd429_4000 | ((w & 31) << 5))
                        } else if (w & !31) == 0xd53b_d040 {
                            Some(0xd280_0000 | (w & 31))
                        } else {
                            None
                        };
                        if let Some(v) = replacement {
                            seg_bytes[scan..scan + 4].copy_from_slice(&v.to_le_bytes());
                            let b_at = src_start + scan;
                            if b_at + 4 <= b.len() {
                                b[b_at..b_at + 4].copy_from_slice(&v.to_le_bytes());
                            }
                        }
                        scan += 4;
                    }
                }
            }

            let seg_file_start = m.slice_offset as u64 + seg.file_offset;
            let seg_file_end = seg_file_start + seg.file_size;
            for &(_, file, _, _) in &s.addresses {
                if file >= seg_file_start && file + 4 <= seg_file_end {
                    let rel = (file - seg_file_start) as usize;
                    seg_bytes[rel..rel + 4].copy_from_slice(&VWT_ADDRESS_BRK.to_le_bytes());
                }
            }
            if i == 0 && entry_witness_installed {
                if entry_offset < seg_file_start || entry_offset + 4 > seg_file_end {
                    return Err("entry witness site outside __TEXT".into());
                }
                let rel = (entry_offset - seg_file_start) as usize;
                seg_bytes[rel..rel + 4].copy_from_slice(&0xd43f_ffc0u32.to_le_bytes());
            }
        }
        elf_segments.push(super::elf_builder::TargetSegmentData {
            offset: seg.vm_address - base,
            vm_size: seg.vm_size,
            protection: u64::from(seg.protection),
            bytes: seg_bytes,
        });
    }

    let embedded_dylibs = collect_embedded_dylibs_for_elf(&path);
    let embedded_dylib_count = embedded_dylibs.len();
    let cache_overlay_count = cache_overlays.len();

    let elf_input = super::elf_builder::TargetElfInput {
        span: end - base,
        entry_offset,
        entry_original_word,
        entry_replay_kind: replay_kind,
        entry_witness_installed: u32::from(entry_witness_installed),
        entry_witness_instruction: 0xd43f_ffc0,
        swift_vwt_address_brk: VWT_ADDRESS_BRK,
        segments: elf_segments,
        swift_vwt_address_sites: s.addresses,
        swift_local_types: s.nominal,
        swift_local_conformances: s.local,
        swift_value_witness_loads: s.vwt,
        swift_opaques: s.opaque,
        swift_witnesses: Vec::new(),
        swift_abi_references: Vec::new(),
        objc_runtime_symbols: ctx.objc_runtime_symbols.clone(),
        scene_idle_ranges: ctx.scene_idle_ranges.clone(),
        swift_abi_auth_sites: ctx.swift_abi_auth_sites.clone(),
        objc_cache_uuid: ctx.objc_cache_uuid,
        objc_pointers: Vec::new(),
        embedded_dylibs,
        cache_overlays,
    };

    let elf_bytes = super::elf_builder::build_target_elf(soname, &elf_input)?;
    let info = serde_json::json!({
        "soname": soname,
        "elfBytes": elf_bytes.len(),
        "imageSHA256": hash(&b),
        "cacheUUID": ctx.cache_uuid_hex,
        "span": end - base,
        "entryOffset": entry_offset,
        "entryWitnessInstalled": entry_witness_installed,
        "embeddedDylibCount": embedded_dylib_count,
        "cacheOverlayCount": cache_overlay_count,
        "pureRustElf": true,
    });
    Ok((elf_bytes, b, info))
}

/// Directly compile a Mach-O ARM64 executable into a HarmonyOS AArch64 ELF64
/// shared library (`libhm_target_<module>.so`) using the ELF builder
/// — zero `clang`, zero `ld.lld`, zero intermediate `.S`/`.h`/`.ld` files.
pub fn build_target_elf_file(
    input: &Path,
    cache_path: &Path,
    soname: &str,
    out_so: &Path,
) -> Result<serde_json::Value> {
    let (elf_bytes, mut info) = build_target_elf_bytes(input, cache_path, soname)?;
    write(out_so, &elf_bytes)?;
    info["output"] = serde_json::json!(out_so);
    Ok(info)
}

/// Directly compile a standalone ARM64/ARM64e Mach-O dylib/bundle (such as
/// `ISP.mediacapture`) into a HarmonyOS AArch64 ELF64 shared library without
/// requiring a `dyld_shared_cache` or `cache-info-current.json`.
pub fn build_standalone_dylib_elf_file(
    input: &Path,
    soname: &str,
    out_so: &Path,
) -> Result<serde_json::Value> {
    let path = input.canonicalize().map_err(|e| e.to_string())?;
    let mut b = read(&path)?;
    let mut m = macho::parse(&b)?;
    let is_arm64e = is_arm64e_subtype(m.cpu_subtype);
    if m.architecture != "arm64" || m.encrypted || !matches!(m.file_type, 6 | 8) {
        return Err(format!(
            "standalone dylib ELF requires unencrypted ARM64/ARM64e MH_DYLIB/MH_BUNDLE (type={})",
            m.file_type
        ));
    }
    let mut pac_sites = 0u64;
    if is_arm64e {
        let pac = super::pacstrip::strip_macho_code(&mut b)?;
        if !pac.left.is_empty() {
            return Err(format!(
                "unrewritable PAC instructions remain in arm64e dylib ({} sites)",
                pac.left.len()
            ));
        }
        pac_sites = pac.rewritten.values().sum();
        let subtype_off = m.slice_offset + 8;
        if subtype_off + 4 <= b.len() {
            b[subtype_off..subtype_off + 4].copy_from_slice(&0u32.to_le_bytes());
        }
        m = macho::parse(&b)?;
    }
    let mut segs = m
        .segments
        .iter()
        .filter(|seg| seg.protection != 0 && seg.vm_size != 0)
        .collect::<Vec<_>>();
    segs.sort_by_key(|seg| seg.vm_address);
    let text = segs.first().ok_or("missing segments")?;
    if text.name != "__TEXT" || text.file_offset != 0 {
        return Err("expected __TEXT first at file zero".into());
    }
    let base = text.vm_address;
    let end = segs
        .iter()
        .map(|seg| seg.vm_address + seg.vm_size)
        .max()
        .unwrap();
    let mut elf_segments = Vec::with_capacity(segs.len());
    for seg in &segs {
        let start = m.slice_offset + seg.file_offset as usize;
        let len = seg.file_size as usize;
        let bytes = if len > 0 {
            b.get(start..start + len)
                .ok_or_else(|| format!("segment {} exceeds file size", seg.name))?
                .to_vec()
        } else {
            Vec::new()
        };
        elf_segments.push(super::elf_builder::TargetSegmentData {
            offset: seg.vm_address - base,
            vm_size: seg.vm_size,
            protection: u64::from(seg.protection),
            bytes,
        });
    }
    let elf_input = super::elf_builder::TargetElfInput {
        span: end - base,
        entry_offset: 0,
        entry_original_word: 0,
        entry_replay_kind: 0,
        entry_witness_installed: 0,
        entry_witness_instruction: 0xd43f_ffc0,
        swift_vwt_address_brk: VWT_ADDRESS_BRK,
        segments: elf_segments,
        swift_vwt_address_sites: Vec::new(),
        swift_local_types: Vec::new(),
        swift_local_conformances: Vec::new(),
        swift_value_witness_loads: Vec::new(),
        swift_opaques: Vec::new(),
        swift_witnesses: Vec::new(),
        swift_abi_references: Vec::new(),
        objc_runtime_symbols: Vec::new(),
        scene_idle_ranges: Vec::new(),
        swift_abi_auth_sites: Vec::new(),
        objc_cache_uuid: [0u8; 16],
        objc_pointers: Vec::new(),
        embedded_dylibs: Vec::new(),
        cache_overlays: Vec::new(),
    };
    let elf_bytes = super::elf_builder::build_target_elf(soname, &elf_input)?;
    write(out_so, &elf_bytes)?;
    Ok(serde_json::json!({
        "soname": soname,
        "output": out_so,
        "elfBytes": elf_bytes.len(),
        "imageSHA256": hash(&b),
        "span": end - base,
        "pacSitesRewritten": pac_sites,
    }))
}
pub(super) fn uuid(b: &[u8]) -> Result<String> {
    let n = u32le(b, 16)?;
    let mut p = 32;
    for _ in 0..n {
        let cmd = u32le(b, p)?;
        let len = u32le(b, p + 4)? as usize;
        if len < 8 || p + len > b.len() {
            return Err("invalid UUID command".into());
        }
        if cmd == 0x1b && len == 24 {
            return Ok(b[p + 8..p + 24]
                .iter()
                .map(|v| format!("{v:02x}"))
                .collect());
        }
        p += len
    }
    Err("missing UUID".into())
}
pub fn bootstrap(input: &Path, primary: &Path, out: &Path) -> Result<()> {
    let b = read(input)?;
    let c = cache::load(primary)?;
    let id = uuid(&b)?;
    if id != uuid(&cache::vm(&c, c.dyld_header_address, 65536)?)? {
        return Err("dyld UUID does not match cache".into());
    }
    let m = macho::parse(&b)?;
    if m.file_type != 7 || !matches!(m.platform, Some(2) | Some(4)) || !m.dependencies.is_empty() || !m.chained_fixups
    {
        return Err("invalid standalone dyld".into());
    }
    let mut patched = b.clone();
    let mut changes = vec![];
    for s in &m.sections {
        if s.flags & 0x80000400 == 0 {
            continue;
        }
        if s.size % 4 != 0 {
            return Err("invalid dyld code section".into());
        }
        for p in (s.file_offset as usize..s.file_offset as usize + s.size as usize).step_by(4) {
            let w = u32le(&b, p)?;
            let v = if w == 0xd4001001 {
                Some(0xd42909a0)
            } else if w & !31 == 0xd53bd060 {
                Some(0xd4294000 | ((w & 31) << 5))
            } else if w & !31 == 0xd53bd040 {
                Some(0xd280_0000 | (w & 31))
            } else {
                None
            };
            if let Some(v) = v {
                patched[p..p + 4].copy_from_slice(&v.to_le_bytes());
                changes
                    .push(serde_json::json!({"fileOffset":p,"originalWord":w,"replacementWord":v}))
            }
        }
    }
    let bridged = out.join("dyld.bridged");
    let pac_mode = super::pacstrip::configured_mode()?;
    let pac = if pac_mode == super::pacstrip::PacMode::Strip {
        super::pacstrip::strip_macho_code(&mut patched)?
    } else {
        super::pacstrip::PacReport::default()
    };
    write(&bridged, &patched)?;
    pack(&bridged, out, "dyld")?;
    let f = macho::fixups::parse(&b, &m)?;
    let con = m
        .segments
        .iter()
        .find(|s| s.name == "__DATA_CONST")
        .ok_or("no dyld data const")?;
    let witness = f
        .fixups
        .iter()
        .find(|b| {
            b.authentication.is_none()
                && matches!(b.target, Target::Rebase { high8: 0, .. })
                && span(
                    f.preferred_base + b.vm_offset,
                    8,
                    con.vm_address,
                    con.vm_size,
                )
        })
        .ok_or("no rebase witness")?;
    let Target::Rebase { offset, .. } = witness.target else {
        unreachable!()
    };
    let hp = out.join("packed_dyld.h");
    let mut h = String::from_utf8(read(&hp)?).map_err(|e| e.to_string())?;
    writeln!(
        h,
        "#define HM_DYLD_WITNESS_LOCATION {}ULL\n#define HM_DYLD_WITNESS_TARGET {offset}ULL",
        witness.vm_offset
    )
    .unwrap();
    write(&hp, h)?;
    write_json(
        &out.join("bridge.json"),
        &serde_json::json!({"uuid":id,"source":input.canonicalize().map_err(|e|e.to_string())?,"originalSha256":hash(&b),"bridgedSha256":hash(&patched),"patches":changes,"pacMode":if pac_mode == super::pacstrip::PacMode::Strip { "strip" } else { "none" },"pacRewritten":pac.rewritten,"rebaseWitness":witness,"selfRebase":"Apple dyld performs its own chained fixups at startup"}),
    )
}

/// Pure-Rust, clang-free builder for `libhm_iosboot.so` directly on device (or host)
/// from `/usr/lib/dyld` and `/usr/lib/libobjc-trampolines.dylib`.
pub fn build_iosboot_so(
    dyld_path: &Path,
    objc_path: &Path,
    out_so: &Path,
    pac_strip: bool,
    pools: usize,
) -> Result<()> {
    const PAGE16K: u64 = 0x4000;
    let b = read(dyld_path)?;
    let m = macho::parse(&b)?;
    if m.file_type != 7 || !matches!(m.platform, Some(2) | Some(4)) || !m.dependencies.is_empty() || !m.chained_fixups {
        return Err("invalid standalone dyld for libhm_iosboot.so".into());
    }
    let entry_vm = m
        .entry_vm_address
        .ok_or("dyld missing LC_MAIN / LC_UNIXTHREAD entry")?;

    let mut patched_dyld = b.clone();
    for s in &m.sections {
        if s.flags & 0x8000_0400 == 0 {
            continue;
        }
        if s.size % 4 != 0 {
            return Err("invalid dyld code section".into());
        }
        let start = (m.slice_offset as u64 + s.file_offset as u64) as usize;
        let end = start + s.size as usize;
        for p in (start..end).step_by(4) {
            let w = u32le(&b, p)?;
            let v = if w == 0xd400_1001 {
                Some(0xd429_09a0)
            } else if w & !31 == 0xd53b_d060 {
                Some(0xd429_4000 | ((w & 31) << 5))
            } else if w & !31 == 0xd53b_d040 {
                Some(0xd280_0000 | (w & 31))
            } else {
                None
            };
            if let Some(v) = v {
                patched_dyld[p..p + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
    }
    if pac_strip {
        let _ = super::pacstrip::strip_macho_code(&mut patched_dyld)?;
    }

    let f = macho::fixups::parse(&b, &m)?;
    let con = m
        .segments
        .iter()
        .find(|s| s.name == "__DATA_CONST")
        .ok_or("no dyld __DATA_CONST segment")?;
    let witness = f
        .fixups
        .iter()
        .find(|fx| {
            fx.authentication.is_none()
                && matches!(fx.target, Target::Rebase { high8: 0, .. })
                && span(
                    f.preferred_base + fx.vm_offset,
                    8,
                    con.vm_address,
                    con.vm_size,
                )
        })
        .ok_or("no dyld rebase witness")?;
    let Target::Rebase { offset: witness_target, .. } = witness.target else {
        unreachable!()
    };

    let mut segs = m
        .segments
        .iter()
        .filter(|s| s.protection != 0 && s.vm_size != 0)
        .collect::<Vec<_>>();
    segs.sort_by_key(|s| s.vm_address);
    let text = segs.first().ok_or("missing dyld segments")?;
    if text.name != "__TEXT" || text.file_offset != 0 {
        return Err("expected dyld __TEXT first at file zero".into());
    }
    let base = text.vm_address;
    let max_end = segs.iter().map(|s| s.vm_address + s.vm_size).max().unwrap();
    let dyld_span = ((max_end - base) + (PAGE16K - 1)) & !(PAGE16K - 1);
    let dyld_entry_offset = entry_vm - base;

    let mut dyld_segments = Vec::with_capacity(segs.len());
    for s in segs {
        let off = s.vm_address - base;
        let vm_size = (s.vm_size + (PAGE16K - 1)) & !(PAGE16K - 1);
        let mut seg_bytes = vec![0u8; vm_size as usize];
        if s.file_size > 0 {
            let fstart = (m.slice_offset as u64 + s.file_offset) as usize;
            let fend = fstart + s.file_size as usize;
            let copy_len = s.file_size.min(vm_size) as usize;
            if fend > patched_dyld.len() {
                return Err("dyld segment extends past file end".into());
            }
            seg_bytes[..copy_len].copy_from_slice(&patched_dyld[fstart..fstart + copy_len]);
        }
        dyld_segments.push(super::elf_builder::IosBootSegmentData {
            offset: off,
            vm_size,
            protection: s.protection as u64,
            bytes: seg_bytes,
        });
    }

    let objc_source = read(objc_path)?;
    let objc_meta = super::objc::inspect(&objc_source)?;
    let mut patched_objc = objc_source.clone();
    if pac_strip {
        let _ = super::pacstrip::strip_macho_code(&mut patched_objc)?;
    }
    let objc_file_size = objc_meta["fileSize"].as_u64().ok_or("objc fileSize")?;
    let objc_text_size = objc_meta["textSize"].as_u64().ok_or("objc textSize")?;
    let objc_span = objc_meta["span"].as_u64().ok_or("objc span")?;
    let objc_signature_offset = objc_meta["signatureOffset"].as_u64().ok_or("objc signatureOffset")?;
    let objc_signature_size = objc_meta["signatureSize"].as_u64().ok_or("objc signatureSize")?;
    let objc_code_end = objc_meta["codeEnd"].as_u64().ok_or("objc codeEnd")?;

    let objc_text = patched_objc[..objc_text_size as usize].to_vec();
    let linkedit_size = (objc_span - objc_text_size) as usize;
    let mut objc_linkedit = vec![0u8; linkedit_size];
    let tail_slice = &patched_objc[objc_text_size as usize..];
    let copy_tail = tail_slice.len().min(linkedit_size);
    objc_linkedit[..copy_tail].copy_from_slice(&tail_slice[..copy_tail]);

    let input = super::elf_builder::IosBootElfInput {
        dyld_span,
        dyld_entry_offset,
        dyld_witness_location: witness.vm_offset,
        dyld_witness_target: witness_target,
        dyld_original: patched_dyld,
        dyld_segments,
        objc_source,
        objc_text,
        objc_linkedit,
        objc_file_size,
        objc_text_size,
        objc_span,
        objc_signature_offset,
        objc_signature_size,
        objc_code_end,
        objc_pool_count: pools,
    };
    let elf = super::elf_builder::build_iosboot_elf("libhm_iosboot.so", &input)?;
    write(out_so, &elf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entry_replay_kind_is_limited_to_exact_native_replays() {
        assert_eq!(entry_replay_kind(0xa9bf7bfd), 1);
        assert_eq!(entry_replay_kind(0xa9be4ff4), 2);
        assert_eq!(entry_replay_kind(0x14000001), 3);
        assert_eq!(entry_replay_kind(0xd10103ff), 4);
        assert_eq!(entry_replay_kind(0xd14007ff), 4);
        for word in [
            0, 0x14000000, 0x14000002, 0xa9bd7bfd, 0xa9be4ff5, 0xd43fffc0, 0xd503201f,
            0xd101001f, 0xd10103e0, 0xf10103ff, 0x910103ff,
        ] {
            assert_eq!(entry_replay_kind(word), 0);
        }
    }

    #[test]
    fn witness_address_bridge_requires_immutable_matching_instruction_pair() {
        let (mut b, mut m, f) = metadata_fixture();
        m.sections.push(macho::Section {
            name: "__text".into(),
            segment_name: "__TEXT".into(),
            vm_address: f.preferred_base + 0x1000,
            size: 8,
            file_offset: 0x1000,
            flags: 0x80000400,
        });
        let load = 0xf85f8008u32;
        let add = 0x91010108u32;
        b[0x1000..0x1004].copy_from_slice(&load.to_le_bytes());
        b[0x1004..0x1008].copy_from_slice(&add.to_le_bytes());
        assert_eq!(
            audit(&b, &m, &f).unwrap().addresses,
            vec![(0x1004, 0x1004, load, add)]
        );
        for (first, second) in [
            (load, 0x91008108),
            (load, 0x9101011f),
            (0xf85f8000, 0x91010000),
            (0xf85f8c08, add),
        ] {
            b[0x1000..0x1004].copy_from_slice(&first.to_le_bytes());
            b[0x1004..0x1008].copy_from_slice(&second.to_le_bytes());
            assert!(audit(&b, &m, &f).unwrap().addresses.is_empty());
        }
        b[0x1000..0x1004].copy_from_slice(&load.to_le_bytes());
        b[0x1004..0x1008].copy_from_slice(&add.to_le_bytes());
        m.segments[0].protection = 7;
        assert!(audit(&b, &m, &f).unwrap().addresses.is_empty());
    }
    fn metadata_fixture() -> (Vec<u8>, Image, Plan) {
        let base = 0x100000000;
        let mut b = super::super::fixtures::probe(&[0xc0, 3, 0x5f, 0xd6]);
        b.resize(0x5000, 0);
        let mut m = macho::parse(&b).unwrap();
        m.segments.push(macho::Segment {
            name: "__DATA_CONST".into(),
            vm_address: base + 0x40000,
            vm_size: 0x4000,
            file_offset: 0x4000,
            file_size: 0x1000,
            protection: 3,
        });
        let f = Plan {
            preferred_base: base,
            imports: vec![macho::fixups::Import {
                library_ordinal: 1,
                name: "_$s7SwiftUI3AppMp".into(),
                weak: false,
                addend: 0,
            }],
            fixups: vec![Fixup {
                vm_offset: 0x40df0,
                file_offset: 0x4df0,
                original: 0,
                target: Target::Bind {
                    import: 0,
                    addend: 0,
                },
                authentication: None,
            }],
            ..Plan::default()
        };
        m.dependencies.push(macho::Dependency {
            path: "/System/Library/Frameworks/SwiftUI.framework/SwiftUI".into(),
            weak: false,
            reexport: false,
        });
        (b, m, f)
    }
    #[test]
    fn protocol_plan_uses_actual_macho_data_and_binding() {
        let (b, m, mut f) = metadata_fixture();
        let r = audit(&b, &m, &f).unwrap();
        assert_eq!(
            r.protocols,
            vec![(
                0x40df0,
                m.dependencies[0].path.clone(),
                "_$s7SwiftUI3AppMp".into(),
                0xae86
            )]
        );
        for offset in [0x8000, 0x44000, 0x40df4] {
            f.fixups[0].vm_offset = offset;
            assert!(audit(&b, &m, &f).is_err());
        }
    }
    #[test]
    fn protocol_plan_skips_weak_and_rejects_invalid_imports() {
        let (b, mut m, mut f) = metadata_fixture();
        f.imports[0].weak = true;
        // Weak Swift bindings follow dyld's tolerate-if-missing rule: they
        // are skipped instead of failing the whole audit.
        assert!(audit(&b, &m, &f).unwrap().protocols.is_empty());
        f.imports[0].weak = false;
        f.imports[0].addend = 1;
        assert!(audit(&b, &m, &f).is_err());
        f.imports[0].addend = 0;
        f.imports[0].library_ordinal = 0;
        assert!(audit(&b, &m, &f).is_err());
        f.imports[0].library_ordinal = 1;
        m.segments[1].protection = 7;
        assert!(audit(&b, &m, &f).is_err());
    }
    #[test]
    fn exported_header_uses_native_contract_names() {
        let mut h = String::new();
        array(
            &mut h,
            "HM_TARGET_SWIFT_WITNESS",
            "struct HmTargetSwiftWitness { uint64_t slot, target, caller; };",
            vec![],
            "{0,0,0}",
        );
        array(
            &mut h,
            "HM_TARGET_SWIFT_OPAQUE",
            "struct HmTargetSwiftOpaque { uint64_t offset, header, accessor; };",
            vec![],
            "{0,0,0}",
        );
        assert!(h.contains("HM_TARGET_SWIFT_WITNESSES[]"));
        assert!(h.contains("HM_TARGET_SWIFT_OPAQUE[]"));
    }
    #[test]
    #[ignore = "requires a locally extracted iOS 27 dyld shared cache"]
    fn runloop_extents_discover_corefoundation_frames() {
        let c = cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
        let bbs = c.images.iter().find(|i| i.path == "/System/Library/PrivateFrameworks/BackBoardServices.framework/BackBoardServices").unwrap();
        let bbs_img = cache::image(&c, bbs.address).unwrap();
        for s in &bbs_img.sections {
            eprintln!("BBS section: {} size={}", s.name, s.size);
        }
    }
}

#[cfg(test)]
fn zz_symbolicate_report_pcs_for_debug() {
    let set =
        super::cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
    let report_base: u64 = 407976640512;
    let slide = report_base.wrapping_sub(set.preferred_base);
    eprintln!("slide={:#x}", slide);
    let pcs: &[u64] = &[
        0x5efdb1c590,
        0x5efdb0d7e0,
        0x5efdb0e7f4,
        0x5fa81d0f24,
        0x5f01dec1cc,
        0x5f07ddb404,
        0x5f07dd4b50,
        0x5f07dd4a10,
        0x607cb4dd40,
        0x5efd95f5b8,
        0x5f05b2f2f0,
        0x5f05b2f270,
        0x5f2bfff220,
        0x5f2bfc9c48,
    ];
    for &pc in pcs {
        let preferred = pc.wrapping_sub(slide);
        let hit = set.images.iter().find(|i| {
            super::cache::image(&set, i.address)
                .map(|m| {
                    m.segments.iter().any(|s| {
                        s.protection & 4 != 0
                            && preferred >= s.address
                            && preferred < s.address + s.size.max(1)
                    })
                })
                .unwrap_or_default()
        });
        match hit {
            Some(img) => {
                let m = super::cache::image(&set, img.address).unwrap();
                let text = m.segments.iter().find(|s| s.protection & 4 != 0).unwrap();
                eprintln!(
                    "pc={:#x} -> {} +{:#x}",
                    pc,
                    img.path,
                    preferred - text.address
                );
            }
            None => eprintln!("pc={:#x} -> (no image, preferred={:#x})", pc, preferred),
        }
    }
}
#[test]
#[ignore = "requires a locally extracted iOS 27 dyld shared cache"]
fn zz_symbolicate_report_pcs_run() {
    zz_symbolicate_report_pcs_for_debug()
}

#[cfg(test)]
fn zz_trie_symbols_for_tests(path: &str, query_pc: u64) {
    let set =
        super::cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
    let img = set.images.iter().find(|i| i.path == path).unwrap();
    let m = super::cache::image(&set, img.address).unwrap();
    let (trie_addr, trie_len) = m.exports.unwrap();
    let trie = super::cache::vm(&set, trie_addr, trie_len).unwrap();
    fn uleb(b: &[u8], p: &mut usize) -> u64 {
        let mut v = 0u64;
        let mut s = 0;
        loop {
            let byte = b[*p];
            *p += 1;
            v |= u64::from(byte & 0x7f) << s;
            if byte & 0x80 == 0 {
                break;
            }
            s += 7;
        }
        v
    }
    let base = m
        .segments
        .iter()
        .find(|s| s.name == "__TEXT")
        .map(|s| s.address)
        .unwrap();
    let mut out: Vec<(String, u64)> = vec![];
    fn walk(
        b: &[u8],
        base: u64,
        at: usize,
        prefix: &str,
        out: &mut Vec<(String, u64)>,
        depth: u32,
    ) {
        if depth > 4096 || at >= b.len() {
            return;
        }
        let mut p = at;
        let size = uleb(b, &mut p);
        if size != 0 {
            let _flags = uleb(b, &mut p);
            let addr = uleb(b, &mut p);
            out.push((prefix.to_string(), base + addr));
            return;
        }
        let children = b[p] as usize;
        p += 1;
        for _ in 0..children {
            let start = p;
            while b[p] != 0 {
                p += 1;
            }
            let edge = unsafe { std::str::from_utf8_unchecked(&b[start..p]) };
            p += 1;
            let off = uleb(b, &mut p) as usize;
            let child_prefix = format!("{}{}", prefix, edge);
            walk(b, base, off, &child_prefix, out, depth + 1);
        }
    }
    walk(&trie, base, 0, "", &mut out, 0);
    out.sort_by_key(|(_, a)| *a);
    let idx = out
        .partition_point(|(_, a)| *a <= query_pc)
        .saturating_sub(1);
    eprintln!("exports={} for {}", out.len(), path);
    for (name, addr) in &out[idx.saturating_sub(2)..(idx + 3).min(out.len())] {
        eprintln!(
            "  {:#x} (pc-off {:#x})  {}",
            addr,
            query_pc.wrapping_sub(*addr),
            name
        );
    }
}
#[test]
#[ignore = "requires a locally extracted iOS 27 dyld shared cache"]
fn zz_list_sf_images() {
    let set =
        super::cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
    for i in &set.images {
        if i.path.contains("SFSymbol")
            || i.path.contains("/Symbols.framework")
            || i.path.contains("CoreUI")
        {
            eprintln!("img: {:#x} {}", i.address, i.path);
        }
    }
}
#[test]
#[ignore = "requires a locally extracted iOS 27 dyld shared cache"]
fn zz_trie_swiftuicore_run() {
    let set2 =
        super::cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
    let slide = 408008097792u64.wrapping_sub(set2.preferred_base);
    let preferred = 0x5f0792f2f0u64.wrapping_sub(slide);
    let lr = 0x5f0792f270u64.wrapping_sub(slide);
    eprintln!("preferred pc={:#x} lr={:#x}", preferred, lr);
    zz_trie_symbols_for_tests(
        "/System/Library/Frameworks/SwiftUICore.framework/SwiftUICore",
        preferred,
    );
    zz_trie_symbols_for_tests(
        "/System/Library/Frameworks/SwiftUICore.framework/SwiftUICore",
        lr,
    );
}

#[cfg(test)]
fn zz_dump_region_for_tests(path: &str, off: u64, len: usize) {
    let set =
        super::cache::load(&root().join("artifacts/ios27-system/cache/dyld_shared_cache_arm64e"))
            .unwrap();
    let img = set.images.iter().find(|i| i.path == path).unwrap();
    let m = super::cache::image(&set, img.address).unwrap();
    let text = m.segments.iter().find(|s| s.name == "__TEXT").unwrap();
    let b = super::cache::vm(&set, text.address + off, len).unwrap();
    print!(".word ");
    for w in b.chunks(4) {
        print!("0x{:02x}{:02x}{:02x}{:02x}, ", w[3], w[2], w[1], w[0]);
    }
    println!();
}
#[test]
#[ignore = "requires a locally extracted iOS 27 dyld shared cache"]
fn zz_dump_swiftuicore_assert() {
    zz_dump_region_for_tests(
        "/System/Library/Frameworks/SwiftUICore.framework/SwiftUICore",
        0x253270,
        0x84,
    );
}
