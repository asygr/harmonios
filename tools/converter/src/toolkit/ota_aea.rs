// SPDX-License-Identifier: GPL-3.0-or-later
//! Native Apple TV 4K (tvOS 27+) full OTA `.aea` archive unpacker.
//!
//! Apple publishes no IPSW for `AppleTV14,1` (tvOS 27+), only full OTA `.aea`
//! updates. Inside the AEA1 container is an outer Apple Archive (`AA01`/`YAA1`)
//! of extract segments (`YOP == 'E'`) whose concatenated `DAT` blobs form an
//! inner Apple Archive containing:
//! - `AssetData/boot/Firmware/all_flash/DeviceTree.*.im4p`
//! - `AssetData/payloadv2/payload.NNN` (`pbzm` LZRaven-compressed AA streams)
//! - `AssetData/payloadv2/links.txt` (hardlink manifest: `=src` / `+dst`)
//!

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use super::aea_decrypt::AeaRandomAccess;
use super::lzraven;

const OTA_DEVICE_TREE_DIR: &str = "AssetData/boot/Firmware/all_flash/";
const OTA_LINKS_PATH: &str = "AssetData/payloadv2/links.txt";
const MAX_PBZ_BLOCK: usize = 64 << 20;

/// Returns true if `path` starts with the 4-byte `AEA1` magic.
/// Works on both regular paths and `/proc/self/fd/N` paths.
pub fn is_aea_file(path: &Path) -> bool {
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).is_ok() && &magic == b"AEA1"
}

/// Sequential `Read` adapter over `AeaRandomAccess`.
pub struct AeaSeqReader {
    aea: AeaRandomAccess,
    pos: u64,
}

impl AeaSeqReader {
    pub fn open(aea_path: &Path, fcs_cache_dir: &Path) -> Result<Self, String> {
        let file = File::open(aea_path)
            .map_err(|e| format!("无法打开 AEA 固件 {}: {e}", aea_path.display()))?;
        let len = file
            .metadata()
            .map_err(|e| format!("读取 AEA 大小失败: {e}"))?
            .len();
        let aea = AeaRandomAccess::open_subfile(file, 0, len, fcs_cache_dir)?;
        Ok(Self { aea, pos: 0 })
    }

    pub fn total_len(&self) -> u64 {
        self.aea.len()
    }

    pub fn position(&self) -> u64 {
        self.pos
    }
}

impl Read for AeaSeqReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.pos >= self.aea.len() {
            return Ok(0);
        }
        let avail = (self.aea.len() - self.pos).min(buf.len() as u64) as usize;
        self.aea
            .read_into(self.pos, &mut buf[..avail])
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        self.pos += avail as u64;
        Ok(avail)
    }
}

#[derive(Debug, Clone)]
pub struct AaBlob {
    pub key: [u8; 3],
    pub size: u64,
}

#[derive(Debug, Clone, Default)]
pub struct AaEntry {
    pub typ: u8,
    pub op: u8,
    pub path: String,
    pub link: String,
    pub label: String,
    pub mode: u32,
    pub has_mode: bool,
    pub blobs: Vec<AaBlob>,
}

impl AaEntry {
    pub fn blob_size(&self, key: &[u8; 3]) -> u64 {
        self.blobs
            .iter()
            .find(|b| &b.key == key)
            .map(|b| b.size)
            .unwrap_or(0)
    }
}

/// Streaming Apple Archive (`AA01` / `YAA1`) reader.
pub struct AaReader<R: Read> {
    r: BufReader<R>,
    entry: Option<AaEntry>,
    next_blob: usize,
    left: u64,
    scratch: Vec<u8>,
}

impl<R: Read> AaReader<R> {
    pub fn new(r: R) -> Self {
        Self {
            r: BufReader::with_capacity(1 << 20, r),
            entry: None,
            next_blob: 0,
            left: 0,
            scratch: Vec::new(),
        }
    }

    pub fn next_entry(&mut self) -> Result<Option<AaEntry>, String> {
        self.skip_blobs()?;
        let mut head = [0u8; 6];
        match read_exact_or_eof(&mut self.r, &mut head)? {
            false => return Ok(None),
            true => {}
        }
        if &head[0..4] != b"AA01" && &head[0..4] != b"YAA1" {
            return Err(format!(
                "archive: bad magic {:?}",
                String::from_utf8_lossy(&head[0..4])
            ));
        }
        let size = u16::from_le_bytes([head[4], head[5]]) as usize;
        if size < 6 {
            return Err(format!("archive: invalid header size {size}"));
        }
        let body_len = size - 6;
        if self.scratch.len() < body_len {
            self.scratch.resize(body_len, 0);
        }
        self.r
            .read_exact(&mut self.scratch[..body_len])
            .map_err(|e| format!("archive: truncated header: {e}"))?;
        let e = parse_aa_header(&self.scratch[..body_len])?;
        self.next_blob = 0;
        self.left = e.blobs.first().map(|b| b.size).unwrap_or(0);
        self.entry = Some(e.clone());
        Ok(Some(e))
    }

    /// Position the reader at the blob named `key` (e.g. `b"DAT"`) of the current entry.
    pub fn open_blob<'a>(&'a mut self, key: &[u8; 3]) -> Result<(AaBlobReader<'a, R>, u64), String> {
        let blobs_len = self.entry.as_ref().map(|e| e.blobs.len()).unwrap_or(0);
        let entry_path = self
            .entry
            .as_ref()
            .map(|e| e.path.clone())
            .unwrap_or_default();
        while self.next_blob < blobs_len {
            let cur_key = self.entry.as_ref().unwrap().blobs[self.next_blob].key;
            if &cur_key == key {
                let sz = self.left;
                return Ok((AaBlobReader { a: self }, sz));
            }
            discard_exact(&mut self.r, self.left)
                .map_err(|e| format!("archive: {entry_path}: {e}"))?;
            self.next_blob += 1;
            self.left = if self.next_blob < blobs_len {
                self.entry.as_ref().unwrap().blobs[self.next_blob].size
            } else {
                0
            };
        }
        Err(format!(
            "archive: {entry_path} has no {}",
            String::from_utf8_lossy(key)
        ))
    }

    fn skip_blobs(&mut self) -> Result<(), String> {
        let Some(e) = self.entry.take() else {
            return Ok(());
        };
        while self.next_blob < e.blobs.len() {
            discard_exact(&mut self.r, self.left)
                .map_err(|err| format!("archive: {}: {err}", e.path))?;
            self.next_blob += 1;
            self.left = if self.next_blob < e.blobs.len() {
                e.blobs[self.next_blob].size
            } else {
                0
            };
        }
        self.left = 0;
        Ok(())
    }
}

pub struct AaBlobReader<'a, R: Read> {
    a: &'a mut AaReader<R>,
}

impl<R: Read> Read for AaBlobReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.a.left == 0 {
            return Ok(0);
        }
        let max_len = (buf.len() as u64).min(self.a.left) as usize;
        let n = self.a.r.read(&mut buf[..max_len])?;
        self.a.left -= n as u64;
        if n == 0 && self.a.left > 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated AA blob",
            ));
        }
        Ok(n)
    }
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<bool, String> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = r
            .read(&mut buf[filled..])
            .map_err(|e| format!("archive: read error: {e}"))?;
        if n == 0 {
            if filled == 0 {
                return Ok(false);
            }
            return Err("archive: truncated header".into());
        }
        filled += n;
    }
    Ok(true)
}

fn discard_exact<R: Read>(r: &mut R, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    while n > 0 {
        let want = (n as usize).min(buf.len());
        let got = r.read(&mut buf[..want])?;
        if got == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF while skipping blob",
            ));
        }
        n -= got as u64;
    }
    Ok(())
}

fn read_le_uint(b: &[u8]) -> u64 {
    let mut v = 0u64;
    for &byte in b.iter().rev() {
        v = (v << 8) | (byte as u64);
    }
    v
}

fn parse_aa_header(mut h: &[u8]) -> Result<AaEntry, String> {
    let mut e = AaEntry::default();
    while !h.is_empty() {
        if h.len() < 4 {
            return Err("archive: truncated field".into());
        }
        let key: [u8; 3] = [h[0], h[1], h[2]];
        let kind = h[3];
        h = &h[4..];
        let n: usize = match kind {
            b'*' => 0,
            b'1'..=b'8' => (kind - b'0') as usize,
            b'P' => {
                if h.len() < 2 {
                    return Err(format!(
                        "archive: truncated {}",
                        String::from_utf8_lossy(&key)
                    ));
                }
                let l = u16::from_le_bytes([h[0], h[1]]) as usize;
                if h.len() < 2 + l {
                    return Err(format!(
                        "archive: truncated {}",
                        String::from_utf8_lossy(&key)
                    ));
                }
                let s = String::from_utf8_lossy(&h[2..2 + l]).into_owned();
                match &key {
                    b"PAT" => e.path = s,
                    b"LNK" => e.link = s,
                    b"LBL" => e.label = s,
                    _ => {}
                }
                h = &h[2 + l..];
                continue;
            }
            b'A' | b'B' | b'C' => {
                let sz_len = match kind {
                    b'A' => 2,
                    b'B' => 4,
                    _ => 8,
                };
                if h.len() < sz_len {
                    return Err(format!(
                        "archive: truncated {}",
                        String::from_utf8_lossy(&key)
                    ));
                }
                let sz = read_le_uint(&h[..sz_len]);
                e.blobs.push(AaBlob { key, size: sz });
                h = &h[sz_len..];
                continue;
            }
            b'S' => 8,
            b'T' => 12,
            b'F' => 4,
            b'G' => 20,
            b'H' => 32,
            b'I' => 48,
            b'J' => 64,
            _ => {
                return Err(format!(
                    "archive: field {} of unknown type {:?}",
                    String::from_utf8_lossy(&key),
                    kind as char
                ));
            }
        };
        if h.len() < n {
            return Err(format!(
                "archive: truncated {}",
                String::from_utf8_lossy(&key)
            ));
        }
        if (b'1'..=b'8').contains(&kind) {
            let v = read_le_uint(&h[..n]);
            match &key {
                b"TYP" => e.typ = v as u8,
                b"YOP" => e.op = v as u8,
                b"MOD" => {
                    e.mode = v as u32;
                    e.has_mode = true;
                }
                _ => {}
            }
        }
        h = &h[n..];
    }
    Ok(e)
}

/// Reads the concatenated `DAT` blobs of all `YOP == 'E'` extract segments
/// from the outer Apple Archive of an OTA `.aea`.
struct OtaSegmentsReader<R: Read> {
    outer: AaReader<R>,
    in_blob: bool,
}

impl<R: Read> OtaSegmentsReader<R> {
    fn new(r: R) -> Self {
        Self {
            outer: AaReader::new(r),
            in_blob: false,
        }
    }
}

impl<R: Read> Read for OtaSegmentsReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.in_blob {
                let mut br = AaBlobReader { a: &mut self.outer };
                let n = br.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.in_blob = false;
            }
            let next = self
                .outer
                .next_entry()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            let Some(e) = next else {
                return Ok(0);
            };
            if e.op != b'E' || e.blob_size(b"DAT") == 0 {
                continue;
            }
            let (_, sz) = self
                .outer
                .open_blob(b"DAT")
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if sz > 0 {
                self.in_blob = true;
            }
        }
    }
}

/// Streaming `pbz<algo>` block reader (supports `pbzm` LZRaven & uncompressed blocks).
pub struct PbzReader<R: Read> {
    r: R,
    algo: u8,
    cur: Vec<u8>,
    cur_pos: usize,
    eof: bool,
}

impl<R: Read> PbzReader<R> {
    pub fn new(mut r: R) -> Result<Self, String> {
        let mut head = [0u8; 12];
        r.read_exact(&mut head)
            .map_err(|e| format!("pbz: failed to read header: {e}"))?;
        if &head[0..3] != b"pbz" {
            return Err(format!(
                "pbz: bad magic {:?}",
                String::from_utf8_lossy(&head[0..4])
            ));
        }
        Ok(Self {
            r,
            algo: head[3],
            cur: Vec::new(),
            cur_pos: 0,
            eof: false,
        })
    }

    fn refill(&mut self) -> io::Result<()> {
        self.cur.clear();
        self.cur_pos = 0;
        let mut hdr = [0u8; 16];
        let mut filled = 0usize;
        while filled < hdr.len() {
            let n = self.r.read(&mut hdr[filled..])?;
            if n == 0 {
                if filled == 0 {
                    self.eof = true;
                    return Ok(());
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "pbz: truncated block header",
                ));
            }
            filled += n;
        }
        let unpacked = u64::from_be_bytes(hdr[0..8].try_into().unwrap()) as usize;
        let stored = u64::from_be_bytes(hdr[8..16].try_into().unwrap()) as usize;
        if unpacked > MAX_PBZ_BLOCK || stored > MAX_PBZ_BLOCK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("pbz: block too large ({unpacked} / {stored})"),
            ));
        }
        let mut src = vec![0u8; stored];
        self.r.read_exact(&mut src)?;
        if stored == unpacked {
            self.cur = src;
            return Ok(());
        }
        match self.algo {
            b'm' => {
                let mut dst = vec![0u8; unpacked];
                let got = lzraven::decode(&mut dst, &src)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                if got != unpacked {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("pbzm: decoded {got} bytes of {unpacked}"),
                    ));
                }
                self.cur = dst;
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("pbz{}: unsupported compression", other as char),
                ));
            }
        }
        Ok(())
    }
}

impl<R: Read> Read for PbzReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.cur_pos >= self.cur.len() {
            if self.eof {
                return Ok(0);
            }
            self.refill()?;
        }
        let avail = (self.cur.len() - self.cur_pos).min(buf.len());
        buf[..avail].copy_from_slice(&self.cur[self.cur_pos..self.cur_pos + avail]);
        self.cur_pos += avail;
        Ok(avail)
    }
}

fn is_ota_payload_path(path: &str) -> bool {
    let Some(suffix) = path.strip_prefix("AssetData/payloadv2/payload.") else {
        return false;
    };
    suffix.len() == 3 && suffix.bytes().all(|b| b.is_ascii_digit())
}

/// Sanitize a relative path from an Apple Archive entry, rejecting traversal.
pub fn sanitize_aa_rel(p: &str) -> Option<&str> {
    if p.is_empty() || p.starts_with('/') || p.contains('\0') {
        return None;
    }
    let trimmed = p.trim_start_matches("./");
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    for comp in trimmed.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." {
            return None;
        }
    }
    Some(trimmed)
}

/// Parse `AssetData/payloadv2/links.txt` into `(source_rel, target_rel)` hardlink pairs.
pub fn parse_ota_links(data: &[u8]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut current_src: Option<String> = None;
    for raw_line in data.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.len() < 2 {
            continue;
        }
        let Ok(rel_raw) = std::str::from_utf8(&line[1..]) else {
            continue;
        };
        let Some(rel) = sanitize_aa_rel(rel_raw) else {
            continue;
        };
        match line[0] {
            b'=' => current_src = Some(rel.to_string()),
            b'+' => {
                if let Some(ref src) = current_src {
                    pairs.push((src.clone(), rel.to_string()));
                }
            }
            _ => {}
        }
    }
    pairs
}

/// Quickly locate and extract `AssetData/boot/Firmware/all_flash/DeviceTree.*.im4p`
/// from an Apple TV full OTA `.aea` without decompressing any `payload.NNN` blocks.
pub fn extract_device_tree_from_ota_aea(
    aea_path: &Path,
    fcs_cache_dir: &Path,
) -> Result<(String, Vec<u8>), String> {
    let seq = AeaSeqReader::open(aea_path, fcs_cache_dir)?;
    let segs = OtaSegmentsReader::new(seq);
    let mut inner = AaReader::new(segs);
    let mut fallback: Option<(String, Vec<u8>)> = None;

    while let Some(e) = inner.next_entry()? {
        super::check_cancelled()?;
        if e.typ != b'F' {
            continue;
        }
        let Some(name) = e.path.strip_prefix(OTA_DEVICE_TREE_DIR) else {
            continue;
        };
        if !name.starts_with("DeviceTree.") || !name.ends_with(".im4p") {
            continue;
        }
        let (mut br, sz) = inner.open_blob(b"DAT")?;
        let mut bytes = Vec::with_capacity(sz as usize);
        br.read_to_end(&mut bytes)
            .map_err(|err| format!("读取 OTA DeviceTree {name} 失败: {err}"))?;
        if name.to_ascii_lowercase().contains("j255ap") {
            return Ok((name.to_string(), bytes));
        }
        if fallback.is_none() {
            fallback = Some((name.to_string(), bytes));
        }
    }
    fallback.ok_or_else(|| "OTA 固件中未找到 DeviceTree.*.im4p".into())
}

pub enum OtaEntryData<'a> {
    Dir,
    Symlink(&'a str),
    File(&'a mut dyn Read, u64),
}

pub struct OtaExtractSummary {
    pub device_tree_name: String,
    pub device_tree_bytes: Vec<u8>,
    pub links_txt: Vec<u8>,
    pub payload_count: usize,
    pub files_seen: usize,
}

/// Stream-extract an Apple TV full OTA `.aea` in a single pass.
/// Calls `on_entry` for every sanitized entry inside `AssetData/payloadv2/payload.NNN`.
pub fn stream_ota_aea<F>(
    aea_path: &Path,
    fcs_cache_dir: &Path,
    mut on_entry: F,
) -> Result<OtaExtractSummary, String>
where
    F: FnMut(&str, u32, OtaEntryData<'_>) -> Result<(), String>,
{
    let seq = AeaSeqReader::open(aea_path, fcs_cache_dir)?;
    let segs = OtaSegmentsReader::new(seq);
    let mut inner = AaReader::new(segs);

    let mut device_tree: Option<(String, Vec<u8>)> = None;
    let mut links_txt: Vec<u8> = Vec::new();
    let mut payload_count = 0usize;
    let mut files_seen = 0usize;

    while let Some(e) = inner.next_entry()? {
        super::check_cancelled()?;
        if e.typ != b'F' {
            continue;
        }
        if let Some(name) = e.path.strip_prefix(OTA_DEVICE_TREE_DIR) {
            if name.starts_with("DeviceTree.") && name.ends_with(".im4p") {
                let (mut br, sz) = inner.open_blob(b"DAT")?;
                let mut bytes = Vec::with_capacity(sz as usize);
                br.read_to_end(&mut bytes)
                    .map_err(|err| format!("读取 OTA DeviceTree {name} 失败: {err}"))?;
                let prefer = name.to_ascii_lowercase().contains("j255ap");
                if prefer || device_tree.is_none() {
                    device_tree = Some((name.to_string(), bytes));
                }
            }
            continue;
        }
        if e.path == OTA_LINKS_PATH {
            let (mut br, sz) = inner.open_blob(b"DAT")?;
            links_txt.clear();
            links_txt.reserve(sz as usize);
            br.read_to_end(&mut links_txt)
                .map_err(|err| format!("读取 OTA links.txt 失败: {err}"))?;
            continue;
        }
        if is_ota_payload_path(&e.path) {
            let (br, _sz) = inner.open_blob(b"DAT")?;
            let pbz = PbzReader::new(br)?;
            let mut aa = AaReader::new(pbz);
            while let Some(fe) = aa.next_entry()? {
                super::check_cancelled()?;
                let Some(rel) = sanitize_aa_rel(&fe.path) else {
                    continue;
                };
                if rel == ".file" {
                    continue;
                }
                let mode = if fe.has_mode {
                    fe.mode
                } else if fe.typ == b'D' {
                    0o755
                } else {
                    0o644
                };
                match fe.typ {
                    b'D' => on_entry(rel, mode, OtaEntryData::Dir)?,
                    b'L' => on_entry(rel, mode, OtaEntryData::Symlink(&fe.link))?,
                    b'F' => {
                        files_seen += 1;
                        let sz = fe.blob_size(b"DAT");
                        if sz > 0 {
                            let (mut fbr, _) = aa.open_blob(b"DAT")?;
                            on_entry(rel, mode, OtaEntryData::File(&mut fbr, sz))?;
                        } else {
                            let mut empty = io::empty();
                            on_entry(rel, mode, OtaEntryData::File(&mut empty, 0))?;
                        }
                    }
                    _ => {}
                }
            }
            payload_count += 1;
        }
    }

    let (dt_name, dt_bytes) =
        device_tree.ok_or_else(|| "OTA 固件缺少 DeviceTree.*.im4p".to_string())?;
    if payload_count == 0 {
        return Err("OTA 固件缺少 AssetData/payloadv2/payload.NNN（请确认使用的是完整 OTA 而非增量更新）".into());
    }
    Ok(OtaExtractSummary {
        device_tree_name: dt_name,
        device_tree_bytes: dt_bytes,
        links_txt,
        payload_count,
        files_seen,
    })
}

/// Extract only the dyld shared cache files + boot binaries (`usr/lib/dyld`,
/// `usr/lib/libobjc-trampolines.dylib`) from an Apple TV full OTA `.aea`.
pub fn extract_cache_from_ota_aea(
    aea_path: &Path,
    out_dir: &Path,
    fcs_cache_dir: &Path,
) -> Result<HashMap<String, PathBuf>, String> {
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut extracted = HashMap::new();
    stream_ota_aea(aea_path, fcs_cache_dir, |rel, _mode, data| {
        let want_cache = rel.starts_with("System/Library/Caches/com.apple.dyld/dyld_shared_cache_");
        let want_boot = rel == "usr/lib/dyld" || rel == "usr/lib/libobjc-trampolines.dylib";
        if !want_cache && !want_boot {
            return Ok(());
        }
        if let OtaEntryData::File(reader, _sz) = data {
            let dst = if want_cache {
                let leaf = Path::new(rel)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("dyld_shared_cache_arm64e");
                out_dir.join(leaf)
            } else {
                out_dir.join(rel)
            };
            if let Some(parent) = dst.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = File::create(&dst).map_err(|e| e.to_string())?;
            io::copy(reader, &mut out).map_err(|e| e.to_string())?;
            if want_cache {
                if let Some(leaf) = dst.file_name().and_then(|n| n.to_str()) {
                    extracted.insert(leaf.to_string(), dst);
                }
            }
        }
        Ok(())
    })?;
    if extracted.is_empty() {
        return Err("OTA 固件中未找到 dyld_shared_cache_arm64e".into());
    }
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_aa_entry(typ: u8, op: Option<u8>, path: &str, link: Option<&str>, dat: Option<&[u8]>) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(b"TYP1");
        body.push(typ);
        if let Some(o) = op {
            body.extend_from_slice(b"YOP1");
            body.push(o);
        }
        if !path.is_empty() {
            body.extend_from_slice(b"PATP");
            body.extend_from_slice(&(path.len() as u16).to_le_bytes());
            body.extend_from_slice(path.as_bytes());
        }
        if let Some(l) = link {
            body.extend_from_slice(b"LNKP");
            body.extend_from_slice(&(l.len() as u16).to_le_bytes());
            body.extend_from_slice(l.as_bytes());
        }
        if let Some(d) = dat {
            body.extend_from_slice(b"DATB");
            body.extend_from_slice(&(d.len() as u32).to_le_bytes());
        }
        let total = (6 + body.len()) as u16;
        let mut out = Vec::with_capacity(total as usize + dat.map(|d| d.len()).unwrap_or(0));
        out.extend_from_slice(b"YAA1");
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&body);
        if let Some(d) = dat {
            out.extend_from_slice(d);
        }
        out
    }

    fn wrap_pbz_uncompressed(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"pbzm");
        out.extend_from_slice(&(65536u64).to_be_bytes());
        out.extend_from_slice(&(data.len() as u64).to_be_bytes());
        out.extend_from_slice(&(data.len() as u64).to_be_bytes());
        out.extend_from_slice(data);
        out
    }

    #[test]
    fn aa_reader_and_pbz_roundtrip_entries() {
        let mut inner_payload = Vec::new();
        inner_payload.extend_from_slice(&make_aa_entry(b'D', None, "System/Library", None, None));
        inner_payload.extend_from_slice(&make_aa_entry(
            b'F',
            None,
            "System/Library/hello.txt",
            None,
            Some(b"hello tvos"),
        ));
        inner_payload.extend_from_slice(&make_aa_entry(
            b'L',
            None,
            "System/Library/link.txt",
            Some("hello.txt"),
            None,
        ));

        let pbz_bytes = wrap_pbz_uncompressed(&inner_payload);
        let pbz = PbzReader::new(Cursor::new(pbz_bytes)).expect("pbz open");
        let mut aa = AaReader::new(pbz);

        let e1 = aa.next_entry().unwrap().unwrap();
        assert_eq!(e1.typ, b'D');
        assert_eq!(e1.path, "System/Library");

        let e2 = aa.next_entry().unwrap().unwrap();
        assert_eq!(e2.typ, b'F');
        assert_eq!(e2.path, "System/Library/hello.txt");
        let (mut br, sz) = aa.open_blob(b"DAT").unwrap();
        assert_eq!(sz, 10);
        let mut got = Vec::new();
        br.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"hello tvos");

        let e3 = aa.next_entry().unwrap().unwrap();
        assert_eq!(e3.typ, b'L');
        assert_eq!(e3.link, "hello.txt");
        assert!(aa.next_entry().unwrap().is_none());
    }

    #[test]
    fn ota_links_parser_handles_hardlinks_and_rejects_traversal() {
        let txt = b"=usr/bin/a\n+usr/bin/b\n+../escape\n=sbin/x\n+sbin/y\n";
        let pairs = parse_ota_links(txt);
        assert_eq!(
            pairs,
            vec![
                ("usr/bin/a".to_string(), "usr/bin/b".to_string()),
                ("sbin/x".to_string(), "sbin/y".to_string()),
            ]
        );
    }

    #[test]
    fn ota_segments_reader_concatenates_extract_segments() {
        let mut outer = Vec::new();
        outer.extend_from_slice(&make_aa_entry(b'M', Some(b'P'), "", None, Some(b"ignored")));
        outer.extend_from_slice(&make_aa_entry(b'M', Some(b'E'), "", None, Some(b"part1-")));
        outer.extend_from_slice(&make_aa_entry(b'M', Some(b'E'), "", None, Some(b"part2")));
        let mut r = OtaSegmentsReader::new(Cursor::new(outer));
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, b"part1-part2");
    }
}
