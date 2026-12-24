use super::Result;
use harmonios_format::cache::{CacheFile, CacheSet, CachedImage, Mapping};
use std::{
    collections::{BTreeSet, HashMap},
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

#[derive(Default)]
struct CacheMemo {
    uuid: String,
    files: HashMap<PathBuf, Arc<File>>,
    images: HashMap<u64, Arc<Image>>,
    export_tries: HashMap<(u64, usize), Arc<Vec<u8>>>,
}

static CACHE_MEMO: OnceLock<Mutex<CacheMemo>> = OnceLock::new();

/// Clear all process-wide cached `dyld_shared_cache` file descriptors, parsed
/// image metadata, and export tries so RAM is returned between IPSW phases.
pub fn clear_memo() {
    if let Some(lock) = CACHE_MEMO.get() {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.uuid.clear();
        guard.files.clear();
        guard.images.clear();
        guard.export_tries.clear();
        guard.files.shrink_to_fit();
        guard.images.shrink_to_fit();
        guard.export_tries.shrink_to_fit();
    }
}

fn cache_uuid(c: &CacheSet) -> &str {
    c.files.first().map(|f| f.uuid.as_str()).unwrap_or("")
}

fn with_memo<T>(c: &CacheSet, f: impl FnOnce(&mut CacheMemo) -> T) -> T {
    let lock = CACHE_MEMO.get_or_init(|| Mutex::new(CacheMemo::default()));
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let u = cache_uuid(c);
    if guard.uuid != u {
        guard.uuid = u.to_string();
        guard.files.clear();
        guard.images.clear();
        guard.export_tries.clear();
    }
    f(&mut guard)
}

fn open_cached_file(c: &CacheSet, path: &Path) -> Result<Arc<File>> {
    if let Some(f) = with_memo(c, |m| m.files.get(path).cloned()) {
        return Ok(f);
    }
    let opened = Arc::new(File::open(path).map_err(|e| e.to_string())?);
    with_memo(c, |m| {
        m.files.insert(path.to_path_buf(), Arc::clone(&opened));
    });
    Ok(opened)
}

fn elf_u16(bytes: &[u8], at: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(
        bytes
            .get(at..at + 2)
            .ok_or("truncated ELF field")?
            .try_into()
            .unwrap(),
    ))
}
fn elf_u32(bytes: &[u8], at: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        bytes
            .get(at..at + 4)
            .ok_or("truncated ELF field")?
            .try_into()
            .unwrap(),
    ))
}
fn elf_u64(bytes: &[u8], at: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        bytes
            .get(at..at + 8)
            .ok_or("truncated ELF field")?
            .try_into()
            .unwrap(),
    ))
}

fn hsp_mappings(
    bytes: &[u8],
    preferred_base: u64,
    file_size: u64,
    cache_base: u64,
) -> Result<Vec<Mapping>> {
    if bytes.len() < 64 || &bytes[..4] != b"\x7fELF" || bytes[4] != 2 || bytes[5] != 1 {
        return Err("HSP is not little-endian ELF64".into());
    }
    let phoff = elf_u64(bytes, 32)? as usize;
    let phentsize = elf_u16(bytes, 54)? as usize;
    let phnum = elf_u16(bytes, 56)? as usize;
    if phentsize != 56
        || phoff
            .checked_add(phnum.checked_mul(phentsize).ok_or("ELF PH overflow")?)
            .is_none_or(|end| end > bytes.len())
    {
        return Err("invalid HSP program-header table".into());
    }
    let mut mappings = Vec::new();
    for index in 0..phnum {
        let at = phoff + index * phentsize;
        if elf_u32(bytes, at)? != 1 {
            continue;
        }
        let offset = elf_u64(bytes, at + 8)?;
        let vaddr = elf_u64(bytes, at + 16)?;
        let size = elf_u64(bytes, at + 32)?;
        if vaddr < cache_base {
            continue;
        }
        if size == 0 {
            continue;
        }
        if offset.checked_add(size).is_none_or(|end| end > file_size) {
            return Err(format!("invalid HSP PT_LOAD mapping offset={offset:#x} vaddr={vaddr:#x} size={size:#x} fileSize={file_size:#x}"));
        }
        let protection = elf_u32(bytes, at + 4)?;
        mappings.push(Mapping {
            address: preferred_base
                .checked_add(vaddr - cache_base)
                .ok_or("cache mapping address overflow")?,
            size,
            file_offset: offset,
            max_protection: protection,
            protection,
            slide_info_offset: 0,
            slide_info_size: 0,
            flags: 0,
            slide_version: None,
        });
    }
    if mappings.is_empty() {
        return Err("HSP has no loadable cache mappings".into());
    }
    Ok(mappings)
}

fn hsp_cache_base(
    file: &mut File,
    header: &[u8],
    file_size: u64,
    expected_uuid: &str,
) -> Result<u64> {
    if header.len() < 64 || &header[..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return Err("HSP is not little-endian ELF64".into());
    }
    let phoff = elf_u64(header, 32)? as usize;
    let phentsize = elf_u16(header, 54)? as usize;
    let phnum = elf_u16(header, 56)? as usize;
    if phentsize != 56
        || phoff
            .checked_add(phnum.checked_mul(phentsize).ok_or("ELF PH overflow")?)
            .is_none_or(|end| end > header.len())
    {
        return Err("invalid HSP program-header table".into());
    }
    let mut found = None;
    for index in 0..phnum {
        let at = phoff + index * phentsize;
        if elf_u32(header, at)? != 1 || elf_u64(header, at + 32)? < 104 {
            continue;
        }
        let offset = elf_u64(header, at + 8)?;
        if offset.checked_add(104).is_none_or(|end| end > file_size) {
            return Err("invalid HSP mapping".into());
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut cache_header = [0u8; 104];
        file.read_exact(&mut cache_header)
            .map_err(|e| e.to_string())?;
        let uuid: String = cache_header[88..104]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if (&cache_header[..16] == b"dyld_v1  arm64e\0"
            || &cache_header[..16] == b"dyld_v1arm64ex1\0")
            && uuid == expected_uuid
            && found.replace(elf_u64(header, at + 16)?).is_some()
        {
            return Err("multiple cache base mappings".into());
        }
    }
    found.ok_or_else(|| "cache base mapping not found".into())
}

fn data_pack_mappings(path: &Path, preferred_base: u64) -> Result<Vec<Mapping>> {
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let file_size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut header = [0u8; 64];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if &header[..8] != b"HMDATA01" {
        return Err("invalid data pack magic".into());
    }
    let count = u64::from_le_bytes(header[40..48].try_into().unwrap()) as usize;
    if count > 16384
        || 64u64
            .checked_add(count as u64 * 80)
            .is_none_or(|end| end > file_size)
    {
        return Err("invalid data pack record count".into());
    }
    let mut records = vec![0u8; count * 80];
    file.read_exact(&mut records).map_err(|e| e.to_string())?;
    let mut mappings = Vec::new();
    for (index, record) in records.as_chunks::<80>().0.iter().enumerate() {
        let field = |at: usize| u64::from_le_bytes(record[at..at + 8].try_into().unwrap());
        let offset = field(0);
        let size = field(8);
        let position = field(16);
        let max = field(24) as u32;
        if offset % 0x4000 != 0
            || size == 0
            || size % 0x4000 != 0
            || position.checked_add(size).is_none_or(|end| end > file_size)
        {
            return Err(format!("invalid data pack mapping at record {index}: offset={offset:#x} size={size:#x} position={position:#x} fileSize={file_size:#x}"));
        }
        mappings.push(Mapping {
            address: preferred_base + offset,
            size,
            file_offset: position,
            max_protection: max & 0xff,
            protection: max >> 8,
            slide_info_offset: 0,
            slide_info_size: 0,
            flags: 0,
            slide_version: None,
        });
    }
    Ok(mappings)
}

fn load_hsp(path: &Path) -> Result<CacheSet> {
    let info_path = std::env::var_os("HM_CACHE_INFO")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| super::root().join("artifacts/cache-info-current.json"));
    let info = super::json(&info_path)?;
    let preferred_base = info["preferredBase"]
        .as_u64()
        .ok_or("cache-info preferredBase")?;
    let primary_uuid = info["files"][0]["uuid"]
        .as_str()
        .ok_or("cache-info primary UUID")?;
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let file_size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut bytes = Vec::new();
    (&mut file)
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let cache_base = hsp_cache_base(&mut file, &bytes, file_size, primary_uuid)?;
    let images = info["images"]
        .as_array()
        .ok_or("cache-info images")?
        .iter()
        .map(|image| CachedImage {
            address: image["address"].as_u64().unwrap_or(0),
            path: image["path"].as_str().unwrap_or("").to_owned(),
        })
        .collect();
    let mut files = vec![CacheFile {
        path: path.to_path_buf(),
        uuid: info["files"][0]["uuid"].as_str().unwrap_or("").to_owned(),
        size: file_size,
        mappings: hsp_mappings(&bytes, preferred_base, file_size, cache_base)?,
    }];
    let data_pack = std::env::var_os("HM_CACHE_DATA_PACK")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| super::root().join("artifacts/ios27-data/cache-data.pack"));
    if data_pack.is_file() {
        files.push(CacheFile {
            path: data_pack.clone(),
            uuid: info["files"][0]["uuid"].as_str().unwrap_or("").to_owned(),
            size: data_pack.metadata().map_err(|e| e.to_string())?.len(),
            mappings: data_pack_mappings(&data_pack, preferred_base)?,
        });
    }
    Ok(CacheSet {
        architecture: info["architecture"].as_str().unwrap_or("arm64e").to_owned(),
        platform: info["platform"].as_u64().unwrap_or(0) as u32,
        os_version: info["osVersion"].as_u64().unwrap_or(0) as u32,
        preferred_base,
        region_size: info["regionSize"].as_u64().unwrap_or(0),
        dyld_header_address: info["dyldHeaderAddress"].as_u64().unwrap_or(0),
        dyld_entry_address: info["dyldEntryAddress"].as_u64().unwrap_or(0),
        files,
        images,
    })
}

pub fn load(p: &Path) -> Result<CacheSet> {
    if p.extension().is_some_and(|ext| ext == "so") {
        return load_hsp(p);
    }
    match harmonios_format::cache::read(p) {
        Ok(cache) => Ok(cache),
        Err(original) => {
            let hsp = super::root().join("ioscache/build/default/intermediates/stripped_native_libs/default/arm64-v8a/libhm_ioscache.so");
            if hsp.is_file() {
                load_hsp(&hsp)
            } else {
                Err(original)
            }
        }
    }
}
pub fn location(c: &CacheSet, a: u64, n: u64) -> Result<(&CacheFile, &Mapping, u64)> {
    let end = a.checked_add(n).ok_or("cache range overflow")?;
    for f in &c.files {
        for m in &f.mappings {
            if m.address <= a && end <= m.address + m.size {
                return Ok((f, m, m.file_offset + a - m.address));
            }
        }
    }
    Err(format!("cache range outside mappings: {a:#x}+{n:#x}"))
}
pub fn vm(c: &CacheSet, a: u64, n: usize) -> Result<Vec<u8>> {
    if n > 64 * 1024 * 1024 {
        return Err("cache read too large".into());
    }
    let (f, _, o) = location(c, a, n as u64)?;
    let file = open_cached_file(c, &f.path)?;
    let mut b = vec![0; n];
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        file.read_exact_at(&mut b, o).map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    {
        let mut s = File::open(&f.path).map_err(|e| e.to_string())?;
        s.seek(SeekFrom::Start(o)).map_err(|e| e.to_string())?;
        s.read_exact(&mut b).map_err(|e| e.to_string())?;
    }
    Ok(b)
}
pub fn u32le(b: &[u8], p: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(
        b.get(p..p.checked_add(4).ok_or("offset overflow")?)
            .ok_or("truncated u32")?
            .try_into()
            .unwrap(),
    ))
}
pub fn u64le(b: &[u8], p: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(
        b.get(p..p.checked_add(8).ok_or("offset overflow")?)
            .ok_or("truncated u64")?
            .try_into()
            .unwrap(),
    ))
}
pub fn name(b: &[u8]) -> Result<String> {
    let n = b.iter().position(|v| *v == 0).unwrap_or(b.len());
    String::from_utf8(b[..n].to_vec()).map_err(|e| e.to_string())
}
#[derive(Clone)]
pub struct Section {
    pub segment: String,
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub flags: u32,
}
#[derive(Clone)]
#[allow(dead_code)]
pub struct Segment {
    pub name: String,
    pub address: u64,
    pub size: u64,
    pub protection: u32,
    pub file_offset: u64,
    pub file_size: u64,
}
pub struct Image {
    pub segments: Vec<Segment>,
    pub sections: Vec<Section>,
    pub dependencies: Vec<String>,
    pub reexports: Vec<String>,
    pub exports: Option<(u64, usize)>,
    pub function_starts: Option<(u64, usize)>,
}
pub fn image(c: &CacheSet, a: u64) -> Result<Image> {
    let h = vm(c, a, 32)?;
    let n = u32le(&h, 16)? as usize;
    let size = u32le(&h, 20)? as usize;
    if u32le(&h, 0)? != 0xfeedfacf
        || u32le(&h, 4)? != 0x100000c
        || n > 4096
        || size > 1024 * 1024
        || !matches!(u32le(&h, 12)?, 6 | 7)
    {
        return Err("invalid cached Mach-O header".into());
    }
    let b = vm(c, a + 32, size)?;
    let mut o = Image {
        segments: vec![],
        sections: vec![],
        dependencies: vec![],
        reexports: vec![],
        exports: None,
        function_starts: None,
    };
    let mut p = 0;
    let mut exp = None;
    let mut starts = None;
    for _ in 0..n {
        let cmd = u32le(&b, p)?;
        let len = u32le(&b, p + 4)? as usize;
        if len < 8 || !len.is_multiple_of(8) || p + len > b.len() {
            return Err("invalid cached load command".into());
        }
        let d = &b[p..p + len];
        match cmd {
            0x26 => {
                if len != 16 || starts.is_some() {
                    return Err("invalid function starts command".into());
                }
                starts = Some((u32le(d, 8)? as u64, u32le(d, 12)? as u64));
            }
            25 => {
                if len < 72 {
                    return Err("truncated segment".into());
                }
                let s = Segment {
                    name: name(&d[8..24])?,
                    address: u64le(d, 24)?,
                    size: u64le(d, 32)?,
                    file_offset: u64le(d, 40)?,
                    file_size: u64le(d, 48)?,
                    protection: u32le(d, 60)?,
                };
                let count = u32le(d, 64)? as usize;
                if s.file_size > s.size || count > (len - 72) / 80 {
                    return Err("invalid cached segment".into());
                }
                location(c, s.address, s.size)?;
                for i in 0..count {
                    let q = 72 + i * 80;
                    let sec = Section {
                        segment: s.name.clone(),
                        name: name(&d[q..q + 16])?,
                        address: u64le(d, q + 32)?,
                        size: u64le(d, q + 40)?,
                        flags: u32le(d, q + 64)?,
                    };
                    if sec.address < s.address
                        || sec
                            .address
                            .checked_add(sec.size)
                            .filter(|v| *v <= s.address + s.size)
                            .is_none()
                    {
                        return Err("section escapes segment".into());
                    }
                    o.sections.push(sec)
                }
                o.segments.push(s)
            }
            0x80000033 => {
                if len != 16 || exp.is_some() {
                    return Err("invalid export command".into());
                }
                exp = Some((u32le(d, 8)? as u64, u32le(d, 12)? as u64))
            }
            0xc | 0x80000018 | 0x8000001f | 0x80000023 => {
                let at = u32le(d, 8)? as usize;
                if at < 24 || at >= len || !d[at..].contains(&0) {
                    return Err("invalid dylib name".into());
                }
                let v = name(&d[at..])?;
                o.dependencies.push(v.clone());
                if cmd == 0x8000001f {
                    o.reexports.push(v)
                }
            }
            _ => (),
        };
        p += len;
    }
    if p != b.len() {
        return Err("cache command count mismatch".into());
    }
    if let Some((at, len)) = exp {
        if len > 0 {
            let s = o
                .segments
                .iter()
                .find(|s| {
                    s.name == "__LINKEDIT"
                        && s.file_offset <= at
                        && at + len <= s.file_offset + s.file_size
                })
                .ok_or("exports outside LINKEDIT")?;
            o.exports = Some((s.address + at - s.file_offset, len as usize))
        }
    }
    if let Some((at, len)) = starts {
        if len > 0 {
            let s = o
                .segments
                .iter()
                .find(|s| {
                    s.name == "__LINKEDIT"
                        && s.file_offset <= at
                        && at
                            .checked_add(len)
                            .is_some_and(|end| end <= s.file_offset + s.file_size)
                })
                .ok_or("function starts outside LINKEDIT")?;
            o.function_starts = Some((s.address + at - s.file_offset, len as usize));
        }
    }
    Ok(o)
}

pub(crate) fn uleb(b: &[u8], p: &mut usize) -> Result<u64> {
    let mut v = 0;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*p).ok_or("truncated ULEB")?;
        *p += 1;
        if shift == 63 && x > 1 {
            return Err("ULEB overflow".into());
        }
        v |= ((x & 127) as u64) << shift;
        if x < 128 {
            return Ok(v);
        }
    }
    Err("invalid ULEB".into())
}
#[derive(Clone, Debug)]
pub(crate) enum Export {
    Address(u64),
    Reexport(usize, String),
}
pub(crate) fn lookup(b: &[u8], symbol: &str) -> Result<Option<Export>> {
    let name = symbol.as_bytes();
    let (mut at, mut consumed) = (0, 0);
    let mut seen = BTreeSet::new();
    while seen.insert(at) && seen.len() <= name.len() + 1 {
        let mut p = at;
        let size = uleb(b, &mut p)? as usize;
        let end = p
            .checked_add(size)
            .filter(|e| *e < b.len())
            .ok_or("export terminal escapes data")?;
        if consumed == name.len() && size > 0 {
            let flags = uleb(b, &mut p)?;
            if flags & 8 != 0 {
                let ordinal = uleb(b, &mut p)? as usize;
                let t = &b[p..end];
                let n = t
                    .iter()
                    .position(|v| *v == 0)
                    .ok_or("unterminated reexport")?;
                return Ok(Some(Export::Reexport(
                    ordinal,
                    String::from_utf8(t[..n].to_vec()).map_err(|e| e.to_string())?,
                )));
            }
            if flags & !4 != 0 {
                return Err("export is not direct data".into());
            }
            let v = uleb(b, &mut p)?;
            if p > end {
                return Err("truncated export".into());
            }
            return Ok(Some(Export::Address(v)));
        }
        let count = b[end];
        p = end + 1;
        let mut found = None;
        for _ in 0..count {
            let n = b[p..]
                .iter()
                .position(|v| *v == 0)
                .ok_or("unterminated export edge")?;
            let edge = &b[p..p + n];
            p += n + 1;
            let child = uleb(b, &mut p)? as usize;
            if !edge.is_empty() && name[consumed..].starts_with(edge) {
                if found.is_some() {
                    return Err("ambiguous export edge".into());
                }
                found = Some((child, consumed + edge.len()))
            }
        }
        if let Some((a, n)) = found {
            at = a;
            consumed = n
        } else {
            return Ok(None);
        }
    }
    Err("export trie cycle".into())
}
pub fn export(c: &CacheSet, path: &str, name: &str, swift: bool) -> Result<u64> {
    let kind = if swift {
        ExportKind::SwiftDescriptor
    } else {
        ExportKind::ObjcData
    };
    resolve(c, path, name, kind, &mut BTreeSet::new())?
        .ok_or_else(|| format!("unresolved export: {path}: {name}"))
}
#[derive(Clone, Copy)]
enum ExportKind {
    SwiftDescriptor,
    ObjcData,
    Code,
}

pub fn code_export(c: &CacheSet, path: &str, name: &str) -> Result<u64> {
    resolve(c, path, name, ExportKind::Code, &mut BTreeSet::new())?
        .ok_or_else(|| format!("unresolved function export: {path}: {name}"))
}

fn image_cached(c: &CacheSet, a: u64) -> Result<Arc<Image>> {
    if let Some(img) = with_memo(c, |m| m.images.get(&a).cloned()) {
        return Ok(img);
    }
    let parsed = Arc::new(image(c, a)?);
    with_memo(c, |m| {
        m.images.insert(a, Arc::clone(&parsed));
    });
    Ok(parsed)
}

fn export_trie_cached(c: &CacheSet, a: u64, n: usize) -> Result<Arc<Vec<u8>>> {
    if let Some(buf) = with_memo(c, |m| m.export_tries.get(&(a, n)).cloned()) {
        return Ok(buf);
    }
    let bytes = Arc::new(vm(c, a, n)?);
    with_memo(c, |m| {
        m.export_tries.insert((a, n), Arc::clone(&bytes));
    });
    Ok(bytes)
}

pub fn value_witness_export(c: &CacheSet, path: &str, name: &str) -> Result<u64> {
    let offset = export(c, path, name, false)?;
    let address = c.preferred_base + offset;
    let owner = c
        .images
        .iter()
        .find(|i| i.path == path)
        .ok_or("missing witness library")?;
    let metadata = image_cached(c, owner.address)?;
    if !address.is_multiple_of(8)
        || !metadata.sections.iter().any(|s| {
            matches!(
                s.segment.as_str(),
                "__DATA_CONST" | "__AUTH_CONST" | "__TEXT"
            ) && s.name == "__const"
                && s.flags & 0x80000400 == 0
                && s.address <= address
                && address + 88 <= s.address + s.size
        })
    {
        return Err(format!(
            "value witness export escapes constant metadata: {name}"
        ));
    }
    location(c, address, 88)?;
    Ok(offset)
}
pub(crate) fn find_image<'a>(
    c: &'a CacheSet,
    path: &str,
) -> Option<&'a harmonios_format::cache::CachedImage> {
    if let Some(img) = c.images.iter().find(|i| i.path == path) {
        return Some(img);
    }
    if let Some(stem) = path
        .strip_prefix("/usr/lib/swift/libswift")
        .and_then(|s| s.strip_suffix(".dylib"))
    {
        let candidates = [
            format!("/System/Library/Frameworks/{stem}.framework/{stem}"),
            format!("/System/Library/PrivateFrameworks/{stem}.framework/{stem}"),
            match stem {
                "Dispatch" => "/usr/lib/system/libdispatch.dylib".to_string(),
                "ObjectiveC" => "/usr/lib/libobjc.A.dylib".to_string(),
                "Darwin" | "os" => "/usr/lib/libSystem.B.dylib".to_string(),
                "UIKit" => "/System/Library/PrivateFrameworks/UIKitCore.framework/UIKitCore".to_string(),
                _ => String::new(),
            },
        ];
        for cand in &candidates {
            if !cand.is_empty() {
                if let Some(img) = c.images.iter().find(|i| i.path == *cand) {
                    return Some(img);
                }
            }
        }
    }
    None
}

fn resolve(
    c: &CacheSet,
    path: &str,
    symbol: &str,
    kind: ExportKind,
    seen: &mut BTreeSet<(String, String)>,
) -> Result<Option<u64>> {
    if seen.len() > 256 {
        return Err("reexport graph too large".into());
    }
    if !seen.insert((path.into(), symbol.into())) {
        return Ok(None);
    }
    let header = find_image(c, path)
        .ok_or_else(|| format!("missing cache image: {path}"))?
        .address;
    let i = image_cached(c, header)?;
    if let Some((a, n)) = i.exports {
        let trie = export_trie_cached(c, a, n)?;
        if let Some(e) = lookup(&trie, symbol)? {
            match e {
                Export::Address(off) => {
                    let addr = header.checked_add(off).ok_or("export overflow")?;
                    if matches!(kind, ExportKind::SwiftDescriptor) {
                        if addr % 4 != 0
                            || !i.sections.iter().any(|s| {
                                s.segment == "__TEXT"
                                    && matches!(s.name.as_str(), "__const" | "__constg_swiftt")
                                    && s.address <= addr
                                    && addr + 16 <= s.address + s.size
                            })
                            || i.sections.iter().any(|s| {
                                s.flags & 0x80000400 != 0
                                    && s.address < addr + 16
                                    && addr < s.address + s.size
                            })
                            || location(c, addr, 16)?.1.protection & 2 != 0
                        {
                            return Err(format!(
                                "Swift descriptor export escapes immutable metadata: {symbol}"
                            ));
                        }
                    } else if matches!(kind, ExportKind::Code) {
                        if !addr.is_multiple_of(4)
                            || location(c, addr, 4)?.1.protection & 6 != 4
                            || !i.sections.iter().any(|s| {
                                s.flags & 0x80000400 != 0
                                    && s.address <= addr
                                    && addr + 4 <= s.address + s.size
                            })
                        {
                            return Err(format!(
                                "function export escapes executable code: {symbol}"
                            ));
                        }
                    } else if location(c, addr, 40)?.1.max_protection & 4 != 0 {
                        return Err("ObjC export points into code".into());
                    }
                    return Ok(Some(addr - c.preferred_base));
                }
                Export::Reexport(n, alias) => {
                    let dep = i
                        .dependencies
                        .get(n.checked_sub(1).ok_or("invalid reexport ordinal")?)
                        .ok_or("invalid reexport ordinal")?;
                    return resolve(
                        c,
                        dep,
                        if alias.is_empty() { symbol } else { &alias },
                        kind,
                        seen,
                    );
                }
            }
        }
    }
    let mut answer = None;
    for p in &i.reexports {
        if let Some(v) = resolve(c, p, symbol, kind, seen)? {
            if answer.is_some_and(|old| old != v) {
                return Err("ambiguous reexport target".into());
            }
            answer = Some(v)
        }
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn export_trie_rejects_cycles_truncation_and_ambiguous_edges() {
        assert!(lookup(&[0, 1, b'a', 0, 0], "aa").is_err());
        assert!(lookup(&[2, 0], "x").is_err());
        assert!(lookup(&[0, 2, b'a', 0, 8, b'a', 0, 8, 0, 0], "a").is_err());
    }
    #[test]
    fn export_trie_distinguishes_reexport_identity() {
        let b = [0, 1, b'a', 0, 5, 4, 8, 1, 0, 0, 0];
        match lookup(&b, "a").unwrap().unwrap() {
            Export::Reexport(1, name) => assert!(name.is_empty()),
            _ => panic!("wrong export kind"),
        }
    }

    #[test]
    fn hsp_pt_load_mapping_preserves_original_cache_addresses() {
        let mut bytes = vec![0u8; 64 + 56];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&1u16.to_le_bytes());
        bytes[64..68].copy_from_slice(&1u32.to_le_bytes());
        bytes[68..72].copy_from_slice(&5u32.to_le_bytes());
        bytes[72..80].copy_from_slice(&0x4000u64.to_le_bytes());
        bytes[80..88].copy_from_slice(&0x19000u64.to_le_bytes());
        bytes[96..104].copy_from_slice(&0x2000u64.to_le_bytes());
        let mappings = hsp_mappings(&bytes, 0x180000000, 0x8000, 0x18000).unwrap();
        assert_eq!(mappings.len(), 1);
        assert_eq!(mappings[0].address, 0x180001000);
        assert_eq!(mappings[0].file_offset, 0x4000);
        assert_eq!(mappings[0].size, 0x2000);
        assert_eq!(mappings[0].protection, 5);
        let shifted = hsp_mappings(&bytes, 0x180000000, 0x8000, 0x14000).unwrap();
        assert_eq!(shifted[0].address, 0x180005000);
    }

    #[test]
    fn hsp_cache_base_uses_primary_uuid_not_first_cache_magic() {
        let mut bytes = vec![0u8; 1024];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes[4] = 2;
        bytes[5] = 1;
        bytes[32..40].copy_from_slice(&64u64.to_le_bytes());
        bytes[54..56].copy_from_slice(&56u16.to_le_bytes());
        bytes[56..58].copy_from_slice(&2u16.to_le_bytes());
        for (index, offset, vaddr, uuid_byte) in
            [(0, 256u64, 0x14000u64, 0x11u8), (1, 512, 0x24000, 0x22)]
        {
            let ph = 64 + index * 56;
            bytes[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
            bytes[ph + 8..ph + 16].copy_from_slice(&offset.to_le_bytes());
            bytes[ph + 16..ph + 24].copy_from_slice(&vaddr.to_le_bytes());
            bytes[ph + 32..ph + 40].copy_from_slice(&104u64.to_le_bytes());
            let base = offset as usize;
            bytes[base..base + 16].copy_from_slice(b"dyld_v1  arm64e\0");
            bytes[base + 88..base + 104].fill(uuid_byte);
        }
        let path = std::env::temp_dir().join(format!("harmonios-hsp-base-{}", std::process::id()));
        std::fs::write(&path, &bytes).unwrap();
        let mut file = File::open(&path).unwrap();
        assert_eq!(
            hsp_cache_base(&mut file, &bytes, bytes.len() as u64, &"22".repeat(16)).unwrap(),
            0x24000
        );
        assert!(hsp_cache_base(&mut file, &bytes, bytes.len() as u64, &"33".repeat(16)).is_err());
        std::fs::remove_file(path).unwrap();
    }
}
