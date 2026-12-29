//! Local XPC service for Apple's `com.apple.containermanagerd` and
//! `com.apple.containermanagerd.system`.
//!
//! Real iOS `libsystem_containermanager.dylib` (used by Foundation's
//! `NSFileManager`, `MobileContainerManager`, and first-party system apps)
//! queries this service over XPC for App, App Group (class 7), System
//! (class 12), and System Group (class 13) container paths.

use super::system_service::{MachServiceResult, SystemService};
use crate::darwin::xpc::{console_line, word};
use crate::darwin::Process;
use crate::xpc::{
    XpcArrayValueBuilder, XpcDecoder, XpcDictValueBuilder, XpcReplyBuilder, XPC_TYPE_ARRAY,
    XPC_TYPE_STRING,
};
use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::RwLock;

const XPC_PIPE_REQUEST: u32 = 0x4000_0000;
const XPC_PIPE_REPLY: u32 = 0x2000_0000;
const XPC_CONN_REPLY: u32 = 0x3000_0000;
const MAX_ENSURED_DIRS: usize = 1024;

#[derive(Debug, Default)]
pub struct ContainerManagerService {
    port: AtomicU32,
    ensured_dirs: RwLock<HashSet<Box<[u8]>>>,
}

struct ParsedContainerRequest<'a> {
    cmd: u64,
    class: u64,
    raw_id: &'a [u8],
    persona: &'a [u8],
}

impl ContainerManagerService {
    fn parse_request<'a>(root: crate::xpc::Value<'a>) -> ParsedContainerRequest<'a> {
        let mut cmd: u64 = 0;
        let mut class: u64 = 7;
        let mut id_direct: Option<&'a [u8]> = None;
        let mut id_arr: Option<crate::xpc::Value<'a>> = None;
        let mut group_arr: Option<crate::xpc::Value<'a>> = None;
        let mut persona_direct: Option<&'a [u8]> = None;
        let mut persona_arr: Option<crate::xpc::Value<'a>> = None;
        let mut query_dict: Option<crate::xpc::Value<'a>> = None;

        XpcDecoder::dictionary_for_each(root, |k, v| match k {
            b"Command" => {
                if let Some(n) = XpcDecoder::integer(v) {
                    cmd = n;
                }
            }
            b"ContainerClass" => {
                if let Some(n) = XpcDecoder::integer(v) {
                    class = n;
                }
            }
            b"Identifier" if v.kind == XPC_TYPE_STRING => {
                id_direct = Some(v.body.strip_suffix(b"\0").unwrap_or(v.body));
            }
            b"IdentifiersArray" if v.kind == XPC_TYPE_ARRAY => {
                id_arr = Some(v);
            }
            b"GroupIdentifiers" if v.kind == XPC_TYPE_ARRAY => {
                group_arr = Some(v);
            }
            b"PersonaUniqueString" | b"Persona" if v.kind == XPC_TYPE_STRING => {
                if persona_direct.is_none() {
                    persona_direct = Some(v.body.strip_suffix(b"\0").unwrap_or(v.body));
                }
            }
            b"PersonaUniqueStrings" if v.kind == XPC_TYPE_ARRAY => {
                persona_arr = Some(v);
            }
            b"Query" if v.kind == crate::xpc::XPC_TYPE_DICTIONARY => {
                query_dict = Some(v);
            }
            _ => {}
        });

        let first_str_in_arr = |arr: crate::xpc::Value<'a>| -> Option<&'a [u8]> {
            if arr.count == 0 {
                return None;
            }
            let mut cursor = 0;
            let first = XpcDecoder::parse_value_shallow(arr.body, &mut cursor)?;
            (first.kind == XPC_TYPE_STRING)
                .then(|| first.body.strip_suffix(b"\0").unwrap_or(first.body))
        };

        let raw_id = id_direct
            .or_else(|| id_arr.and_then(first_str_in_arr))
            .or_else(|| group_arr.and_then(first_str_in_arr))
            .or_else(|| {
                query_dict.and_then(|q| {
                    let nested = Self::extract_identifier_depth(q, 1);
                    (nested != b"default").then_some(nested)
                })
            })
            .unwrap_or(b"default");

        let persona = persona_direct
            .or_else(|| persona_arr.and_then(first_str_in_arr))
            .or_else(|| query_dict.and_then(|q| Self::extract_persona_depth(q, 1)))
            .filter(|&p| !p.is_empty() && p != b"com.apple.containermanager.all-personas")
            .unwrap_or_else(|| {
                if matches!(class, 1 | 2 | 4 | 7) {
                    b"FEEDEEEE-DDDD-CCCC-BBBB-0000000001F5"
                } else {
                    b""
                }
            });

        ParsedContainerRequest {
            cmd,
            class,
            raw_id,
            persona,
        }
    }

    fn ensure_container_dirs_cached(&self, process: &Process, base_dir: &[u8], full_path: &[u8]) {
        {
            let guard = self.ensured_dirs.read().unwrap_or_else(|e| e.into_inner());
            if guard.contains(full_path) {
                return;
            }
        }
        Self::ensure_container_dirs(process, base_dir, full_path);
        let mut guard = self.ensured_dirs.write().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= MAX_ENSURED_DIRS {
            guard.clear();
        }
        guard.insert(Box::from(full_path));
    }

    /// Handle an XPC request in-process from `MachHub` (slotless Rust mode)
    /// and return the serialized Mach reply message bytes.
    pub fn handle_in_process_xpc(
        &self,
        payload: &[u8],
        reply_port: u32,
        msg_id: u32,
        process: &Process,
    ) -> Option<Vec<u8>> {
        if reply_port == 0 {
            return None;
        }
        let root = XpcDecoder::parse_root(payload)?;
        let parsed = Self::parse_request(root);
        let mut safe_buf = [0u8; 128];
        let safe_len = Self::sanitize_identifier(parsed.raw_id, &mut safe_buf);
        let safe_id = &safe_buf[..safe_len];

        let mut path_buf = [0u8; 224];
        let (base_dir, full_path) = Self::container_path(parsed.class, safe_id, &mut path_buf);
        if !matches!(parsed.class, 1 | 14) {
            self.ensure_container_dirs_cached(process, base_dir, full_path);
        }

        let is_pipe = msg_id == XPC_PIPE_REQUEST;
        if parsed.class != 1 {
            let mut stack_buf = [0u8; 8192];
            if let Some(len) = Self::build_reply(
                &mut stack_buf,
                reply_port,
                is_pipe,
                parsed.cmd,
                parsed.class,
                parsed.raw_id,
                parsed.persona,
                full_path,
            ) {
                return Some(stack_buf[..len].to_vec());
            }
        }
        let mut reply_buf = vec![0u8; 32768];
        let len = Self::build_reply(
            &mut reply_buf,
            reply_port,
            is_pipe,
            parsed.cmd,
            parsed.class,
            parsed.raw_id,
            parsed.persona,
            full_path,
        )?;
        reply_buf.truncate(len);
        Some(reply_buf)
    }

    fn deterministic_uuid(class: u64, identifier: &[u8]) -> [u8; 16] {
        // FNV-1a 128-bit style deterministic RFC 4122 v4 UUID so each
        // (class, identifier) pair has a stable UUID across calls.
        let mut lo: u64 = 0xcbf2_9ce4_8422_2325 ^ class.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut hi: u64 = 0x8422_2325_cbf2_9ce4 ^ class.rotate_left(17);
        for &b in identifier {
            lo ^= b as u64;
            lo = lo.wrapping_mul(0x0000_0100_0000_01b3);
            hi ^= (b as u64).wrapping_mul(31);
            hi = hi.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let mut uuid = [0u8; 16];
        uuid[..8].copy_from_slice(&lo.to_le_bytes());
        uuid[8..].copy_from_slice(&hi.to_le_bytes());
        uuid[6] = (uuid[6] & 0x0f) | 0x40; // version 4
        uuid[8] = (uuid[8] & 0x3f) | 0x80; // variant 1
        uuid
    }

    fn format_uuid_component(uuid: &[u8; 16], out: &mut [u8; 36]) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        const UUID_DASH_BYTE_INDICES: [usize; 4] = [4, 6, 8, 10];
        let mut pos = 0;
        for (i, &b) in uuid.iter().enumerate() {
            if UUID_DASH_BYTE_INDICES.contains(&i) {
                out[pos] = b'-';
                pos += 1;
            }
            out[pos] = HEX[(b >> 4) as usize];
            out[pos + 1] = HEX[(b & 0x0f) as usize];
            pos += 2;
        }
    }

    fn sanitize_identifier(raw: &[u8], out: &mut [u8; 128]) -> usize {
        let trimmed = raw.strip_suffix(b"\0").unwrap_or(raw);
        let mut len = 0;
        for &b in trimmed.iter().take(out.len()) {
            let safe = matches!(b, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_');
            out[len] = if safe { b } else { b'_' };
            len += 1;
        }
        if len == 0 {
            out[..7].copy_from_slice(b"default");
            return 7;
        }
        len
    }

    fn mkdir_guest(process: &Process, path: &[u8]) {
        if let Some(mutate) = process.file_mutate {
            unsafe {
                let _ = mutate(
                    process.host_context,
                    136, // Darwin SYS_mkdir
                    path.as_ptr(),
                    path.len(),
                    std::ptr::null(),
                    0,
                    0o755,
                );
            }
        }
    }

    fn ensure_container_dirs(process: &Process, base_dir: &[u8], full_path: &[u8]) {
        const SUBDIRS: [&[u8]; 6] = [
            b"/Library",
            b"/Library/Caches",
            b"/Library/Preferences",
            b"/Documents",
            b"/tmp",
            b"/SystemData",
        ];
        let ios_root = crate::darwin::vpm_proc::ios_root();
        if !ios_root.is_empty() {
            if let Ok(guest_str) = std::str::from_utf8(full_path) {
                let rel = guest_str.trim_start_matches('/');
                let host_full = std::path::Path::new(&ios_root).join(rel);
                let _ = std::fs::create_dir_all(&host_full);
                for sub in SUBDIRS {
                    if let Ok(sub_str) = std::str::from_utf8(sub) {
                        let _ = std::fs::create_dir_all(
                            host_full.join(sub_str.trim_start_matches('/')),
                        );
                    }
                }
                return;
            }
        }
        Self::mkdir_guest(process, b"/HarmoniosData");
        if !base_dir.is_empty() {
            Self::mkdir_guest(process, base_dir);
        }
        Self::mkdir_guest(process, full_path);
        let mut buf = [0u8; 256];
        for sub in SUBDIRS {
            if full_path.len() + sub.len() <= buf.len() {
                buf[..full_path.len()].copy_from_slice(full_path);
                buf[full_path.len()..full_path.len() + sub.len()].copy_from_slice(sub);
                Self::mkdir_guest(process, &buf[..full_path.len() + sub.len()]);
            }
        }
    }

    fn container_path<'a>(
        class: u64,
        safe_id: &[u8],
        path_buf: &'a mut [u8; 224],
    ) -> (&'static [u8], &'a [u8]) {
        let full_sim = !crate::darwin::vpm_proc::ios_root().is_empty();
        let (base_dir, prefix): (&'static [u8], &'static [u8]) = if full_sim {
            match class {
                2 => (
                    b"/private/var/containers/Data/Application",
                    b"/private/var/containers/Data/Application/",
                ),
                4 => (
                    b"/private/var/containers/Data/PluginKitPlugin",
                    b"/private/var/containers/Data/PluginKitPlugin/",
                ),
                7 => (
                    b"/private/var/containers/Shared/AppGroup",
                    b"/private/var/containers/Shared/AppGroup/",
                ),
                10 => (
                    b"/private/var/containers/Data/InternalDaemon",
                    b"/private/var/containers/Data/InternalDaemon/",
                ),
                12 => (
                    b"/private/var/containers/Data/System",
                    b"/private/var/containers/Data/System/",
                ),
                13 => (
                    b"/private/var/containers/Shared/SystemGroup",
                    b"/private/var/containers/Shared/SystemGroup/",
                ),
                _ => (
                    b"/private/var/containers/Data/Other",
                    b"/private/var/containers/Data/Other/",
                ),
            }
        } else {
            match class {
                2 if safe_id == b"default" => (b"", b"/HarmoniosData"),
                2 => (
                    b"/HarmoniosData/AppData",
                    b"/HarmoniosData/AppData/",
                ),
                7 => (
                    b"/HarmoniosData/GroupContainers",
                    b"/HarmoniosData/GroupContainers/",
                ),
                10 => (
                    b"/HarmoniosData/DaemonContainers",
                    b"/HarmoniosData/DaemonContainers/",
                ),
                12 => (
                    b"/HarmoniosData/SystemContainers",
                    b"/HarmoniosData/SystemContainers/",
                ),
                13 => (
                    b"/HarmoniosData/SystemGroupContainers",
                    b"/HarmoniosData/SystemGroupContainers/",
                ),
                _ => (
                    b"/HarmoniosData/Containers",
                    b"/HarmoniosData/Containers/",
                ),
            }
        };
        if !full_sim && class == 2 && safe_id == b"default" {
            path_buf[..prefix.len()].copy_from_slice(prefix);
            return (base_dir, &path_buf[..prefix.len()]);
        }
        let copy_len = safe_id.len().min(path_buf.len().saturating_sub(prefix.len()));
        path_buf[..prefix.len()].copy_from_slice(prefix);
        path_buf[prefix.len()..prefix.len() + copy_len].copy_from_slice(&safe_id[..copy_len]);
        (base_dir, &path_buf[..prefix.len() + copy_len])
    }

    fn extract_persona_depth<'a>(root: crate::xpc::Value<'a>, depth: usize) -> Option<&'a [u8]> {
        for key in [b"PersonaUniqueString".as_slice(), b"Persona".as_slice()] {
            if let Some(val) = XpcDecoder::dictionary_get(root, key) {
                if val.kind == XPC_TYPE_STRING {
                    return Some(val.body.strip_suffix(b"\0").unwrap_or(val.body));
                }
            }
        }
        if let Some(arr) = XpcDecoder::dictionary_get(root, b"PersonaUniqueStrings") {
            if arr.kind == XPC_TYPE_ARRAY && arr.count > 0 {
                let mut cursor = 0;
                let mut budget = 32;
                if let Some(first) = XpcDecoder::parse_value(arr.body, &mut cursor, 0, &mut budget)
                {
                    if first.kind == XPC_TYPE_STRING {
                        return Some(first.body.strip_suffix(b"\0").unwrap_or(first.body));
                    }
                }
            }
        }
        if depth < 2 {
            if let Some(query) = XpcDecoder::dictionary_get(root, b"Query") {
                if query.kind == crate::xpc::XPC_TYPE_DICTIONARY {
                    if let Some(nested) = Self::extract_persona_depth(query, depth + 1) {
                        return Some(nested);
                    }
                }
            }
        }
        None
    }

    #[cfg(test)]
    fn extract_identifier<'a>(root: crate::xpc::Value<'a>) -> &'a [u8] {
        Self::extract_identifier_depth(root, 0)
    }

    fn extract_identifier_depth<'a>(root: crate::xpc::Value<'a>, depth: usize) -> &'a [u8] {
        if let Some(id_val) = XpcDecoder::dictionary_get(root, b"Identifier") {
            if id_val.kind == XPC_TYPE_STRING {
                return id_val.body.strip_suffix(b"\0").unwrap_or(id_val.body);
            }
        }
        for key in [b"IdentifiersArray".as_slice(), b"GroupIdentifiers".as_slice()] {
            if let Some(arr) = XpcDecoder::dictionary_get(root, key) {
                if arr.kind == XPC_TYPE_ARRAY && arr.count > 0 {
                    let mut cursor = 0;
                    let mut budget = 32;
                    if let Some(first) = XpcDecoder::parse_value(arr.body, &mut cursor, 0, &mut budget)
                    {
                        if first.kind == XPC_TYPE_STRING {
                            return first.body.strip_suffix(b"\0").unwrap_or(first.body);
                        }
                    }
                }
            }
        }
        if depth < 2 {
            if let Some(query) = XpcDecoder::dictionary_get(root, b"Query") {
                if query.kind == crate::xpc::XPC_TYPE_DICTIONARY {
                    let nested = Self::extract_identifier_depth(query, depth + 1);
                    if nested != b"default" {
                        return nested;
                    }
                }
            }
        }
        b"default"
    }

    fn xpc_payload(request: &[u8]) -> Option<&[u8]> {
        let bits = word(request, 0)?;
        let is_complex = (bits & 0x8000_0000) != 0;
        let payload_offset = if !is_complex {
            24
        } else {
            let desc_count = word(request, 24)? as usize;
            if desc_count > 16 {
                return None;
            }
            // Each Mach port / OOL descriptor in 64-bit Darwin IPC is 12 bytes
            // (or 16 bytes for OOL); locate XPC_MAGIC ("CPX@") after header.
            let mut off = 28;
            let limit = request.len().min(28 + desc_count * 16 + 16);
            while off + 4 <= limit {
                if word(request, off) == Some(crate::xpc::XPC_MAGIC) {
                    return request.get(off..);
                }
                off += 4;
            }
            return None;
        };
        request.get(payload_offset..)
    }

    fn parse_uuid_str(s: &str) -> Option<[u8; 16]> {
        let mut hex = [0u8; 32];
        let mut n = 0usize;
        for b in s.bytes() {
            if b == b'-' {
                continue;
            }
            if n >= 32 {
                return None;
            }
            hex[n] = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => return None,
            };
            n += 1;
        }
        if n != 32 {
            return None;
        }
        let mut out = [0u8; 16];
        for i in 0..16 {
            out[i] = (hex[i * 2] << 4) | hex[i * 2 + 1];
        }
        Some(out)
    }

    fn scan_user_bundle_containers(
        filter_id: &[u8],
    ) -> Vec<(String, String, [u8; 16], String, String)> {
        let ios_root = crate::darwin::vpm_proc::ios_root();
        if ios_root.is_empty() {
            return Vec::new();
        }
        let bundle_dir = std::path::Path::new(&ios_root)
            .join("private/var/containers/Bundle/Application");
        let Ok(entries) = std::fs::read_dir(&bundle_dir) else {
            return Vec::new();
        };
        let wildcard = filter_id.is_empty() || filter_id == b"default";
        let mut results = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(uuid_name) = entry.file_name().to_str().map(|s| s.to_string()) else {
                continue;
            };
            let meta_path = path.join(".com.apple.mobile_container_manager.metadata.plist");
            let mut bundle_id: Option<String> = None;
            let mut persona = "FEEDEEEE-DDDD-CCCC-BBBB-0000000001F5".to_string();
            if let Ok(plist::Value::Dictionary(dict)) = plist::Value::from_file(&meta_path) {
                if let Some(id) = dict
                    .get("MCMMetadataIdentifier")
                    .and_then(|v| v.as_string())
                {
                    bundle_id = Some(id.to_string());
                }
                if let Some(p) = dict
                    .get("MCMMetadataUserIdentity")
                    .and_then(|v| v.as_dictionary())
                    .and_then(|d| d.get("personaUniqueString"))
                    .and_then(|v| v.as_string())
                {
                    persona = p.to_string();
                }
            }
            if bundle_id.is_none() {
                if let Ok(sub) = std::fs::read_dir(&path) {
                    for item in sub.flatten() {
                        let p = item.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("app") {
                            let info = p.join("Info.plist");
                            if let Ok(plist::Value::Dictionary(d)) = plist::Value::from_file(&info)
                            {
                                if let Some(id) =
                                    d.get("CFBundleIdentifier").and_then(|v| v.as_string())
                                {
                                    bundle_id = Some(id.to_string());
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            let Some(id) = bundle_id else {
                continue;
            };
            if !wildcard && id.as_bytes() != filter_id {
                continue;
            }
            let uuid = Self::parse_uuid_str(&uuid_name)
                .unwrap_or_else(|| Self::deterministic_uuid(1, id.as_bytes()));
            let guest_path = format!("/private/var/containers/Bundle/Application/{uuid_name}");
            results.push((id, persona, uuid, uuid_name, guest_path));
        }
        results
    }

    fn build_container_set_entries(
        out: &mut [u8],
        class: u64,
        entries: &[(&[u8], &[u8], [u8; 16], &[u8], &[u8])],
    ) -> Option<usize> {
        // Binary `container_object_set_t` layout verified from iOS 27.3
        // `libsystem_containermanager.dylib` and `MIMCMContainer`:
        // - `0x00..0x18`: header (`count` at `0x08..0x0c`)
        // - `0x18..`: `count` entries of `0x34` bytes, padded to 8 bytes -> `table_off`
        //   - `entry[0x00..0x10]`: UUID
        //   - `entry[0x10]`: flags (`0x40` = existed | class bits 0..5)
        //   - `entry[0x11]`: null/deleted mask (`0x00` = all string slots present)
        //   - `entry[0x18..0x20]`: ContainerClass
        // - `table_off..table_off+0x18`: string table header (`flags=0` at +6,
        //   `bit_width=64` at +7, `string_count = count * 6` at +8..+12)
        // - `table_off+0x18..`: `count * 6` u64 LE offsets relative to `strings_data_off`
        //   - slot 0: identifier
        //   - slot 1: personaUniqueString
        //   - slot 2: uniquePathComponent (UUID string)
        //   - slot 3: path
        //   - slots 4..5: empty string
        // - `strings_data_off..`: NUL-terminated UTF-8 strings
        const HDR_LEN: usize = 0x18;
        const ENTRY_STRIDE: usize = 0x34;
        const STRINGS_HDR: usize = 0x18;
        const SLOTS_PER_ENTRY: usize = 6;

        let count = entries.len();
        let table_off = HDR_LEN + ((count * ENTRY_STRIDE + 7) & !7);
        let num_slots = count * SLOTS_PER_ENTRY;
        let strings_data_off = table_off + STRINGS_HDR + num_slots * 8;
        if strings_data_off + 1 > out.len() {
            return None;
        }
        out[..strings_data_off].fill(0);
        out[0x08..0x0c].copy_from_slice(&(count as u32).to_le_bytes());

        // Write string table header
        out[table_off + 0x06] = 0; // uncompressed raw offsets
        out[table_off + 0x07] = 64; // 64-bit offsets
        out[table_off + 0x08..table_off + 0x0c]
            .copy_from_slice(&(num_slots as u32).to_le_bytes());

        // Reserve offset 0 as shared empty string `""`
        let mut str_cursor = 1usize;
        out[strings_data_off] = 0;

        for (i, &(id, persona, uuid, uuid_str, path)) in entries.iter().enumerate() {
            let eoff = HDR_LEN + i * ENTRY_STRIDE;
            out[eoff..eoff + 16].copy_from_slice(&uuid);
            out[eoff + 0x10] = (class as u8) & 0x3f; // bit 6 (0x40) is transient; keep clear for permanent containers
            out[eoff + 0x11] = 0x00;
            out[eoff + 0x18..eoff + 0x20].copy_from_slice(&class.to_le_bytes());

            let append_str = |buf: &mut [u8], cursor: &mut usize, s: &[u8]| -> Option<usize> {
                if s.is_empty() {
                    return Some(0);
                }
                let start = *cursor;
                let end = start + s.len() + 1;
                if strings_data_off + end > buf.len() {
                    return None;
                }
                buf[strings_data_off + start..strings_data_off + start + s.len()]
                    .copy_from_slice(s);
                buf[strings_data_off + start + s.len()] = 0;
                *cursor = end;
                Some(start)
            };

            let id_off = append_str(out, &mut str_cursor, id)?;
            let persona_off = append_str(out, &mut str_cursor, persona)?;
            let uuid_off = append_str(out, &mut str_cursor, uuid_str)?;
            let path_off = append_str(out, &mut str_cursor, path)?;

            let slot_offsets = [id_off, persona_off, uuid_off, path_off, 0, 0];
            for (s, &off) in slot_offsets.iter().enumerate() {
                let pos = table_off + STRINGS_HDR + (i * SLOTS_PER_ENTRY + s) * 8;
                out[pos..pos + 8].copy_from_slice(&(off as u64).to_le_bytes());
            }
        }
        Some(strings_data_off + str_cursor)
    }

    fn format_sandbox_token_into<'a>(path: &[u8], buf: &'a mut [u8; 512]) -> &'a [u8] {
        const PREFIX: &[u8] = b"0000000000000000000000000000000000000000000000000000000000000000;00;00000000;00000000;00000000;000000000000001a;com.apple.app-sandbox.read-write;01;0;";
        let p_len = PREFIX.len();
        let copy_len = path.len().min(buf.len() - p_len);
        buf[..p_len].copy_from_slice(PREFIX);
        buf[p_len..p_len + copy_len].copy_from_slice(&path[..copy_len]);
        &buf[..p_len + copy_len]
    }

    pub fn build_reply(
        reply_buf: &mut [u8],
        reply_port: u32,
        is_pipe: bool,
        cmd: u64,
        class: u64,
        identifier: &[u8],
        persona: &[u8],
        path: &[u8],
    ) -> Option<usize> {
        let uuid = Self::deterministic_uuid(class, identifier);
        let mut uuid_str = [0u8; 36];
        Self::format_uuid_component(&uuid, &mut uuid_str);
        let mut token_buf = [0u8; 512];
        let sandbox_token = Self::format_sandbox_token_into(path, &mut token_buf);

        let mut builder = XpcReplyBuilder::new_simple(reply_buf, reply_port)?;
        builder.set_message_id(if is_pipe {
            XPC_PIPE_REPLY
        } else {
            XPC_CONN_REPLY
        });
        builder.put_bool(b"ReplySuccess", true)?;
        builder.put_bool(b"ReplyExisted", true)?;
        builder.put_string(b"ReplyPath", path)?;
        builder.put_uuid(b"UUID", &uuid)?;
        builder.put_string(b"ReplySandboxToken", sandbox_token)?;
        if cmd == 39 {
            // container_query_execute (Command 39) reads ReplyContainerSet as a
            // packed binary `xpc_data` (`container_object_set_t`), plus
            // ReplyContainerTokens (array of sandbox extension strings, one per
            // container entry), ReplyFlags, and ReplyGeneration.
            if class == 1 {
                let mut set_buf = [0u8; 6144];
                let found = Self::scan_user_bundle_containers(identifier);
                let refs: Vec<(&[u8], &[u8], [u8; 16], &[u8], &[u8])> = found
                    .iter()
                    .map(|(id, p, u, ustr, gpath)| {
                        (
                            id.as_bytes(),
                            p.as_bytes(),
                            *u,
                            ustr.as_bytes(),
                            gpath.as_bytes(),
                        )
                    })
                    .collect();
                let set_len = Self::build_container_set_entries(&mut set_buf, class, &refs)?;
                let mut tokens_buf = vec![0u8; 16384];
                let mut tokens_arr = XpcArrayValueBuilder::new(&mut tokens_buf)?;
                let mut tok_scratch = [0u8; 512];
                for (_, _, _, _, gpath) in &found {
                    let tok = Self::format_sandbox_token_into(gpath.as_bytes(), &mut tok_scratch);
                    tokens_arr.push_string(tok)?;
                }
                let tokens_len = tokens_arr.finish();
                builder.put_uint64(b"ReplyGeneration", 1)?;
                builder.put_uint64(b"ReplyFlags", 0)?;
                builder.put_data(b"ReplyContainerSet", &set_buf[..set_len])?;
                builder.put_raw_value(b"ReplyContainerTokens", &tokens_buf[..tokens_len])?;
            } else if class == 14 {
                let mut set_buf = [0u8; 128];
                let set_len = Self::build_container_set_entries(&mut set_buf, class, &[])?;
                let mut tokens_buf = [0u8; 32];
                let tokens_arr = XpcArrayValueBuilder::new(&mut tokens_buf)?;
                let tokens_len = tokens_arr.finish();
                builder.put_uint64(b"ReplyGeneration", 1)?;
                builder.put_uint64(b"ReplyFlags", 0)?;
                builder.put_data(b"ReplyContainerSet", &set_buf[..set_len])?;
                builder.put_raw_value(b"ReplyContainerTokens", &tokens_buf[..tokens_len])?;
            } else {
                // Fast zero-heap path for single container entry (App, AppGroup, System, etc.).
                let mut set_buf = [0u8; 1024];
                let set_len = Self::build_container_set_entries(
                    &mut set_buf,
                    class,
                    &[(identifier, persona, uuid, uuid_str.as_slice(), path)],
                )?;
                let mut tokens_buf = [0u8; 640];
                let mut tokens_arr = XpcArrayValueBuilder::new(&mut tokens_buf)?;
                tokens_arr.push_string(sandbox_token)?;
                let tokens_len = tokens_arr.finish();
                builder.put_uint64(b"ReplyGeneration", 1)?;
                builder.put_uint64(b"ReplyFlags", 0)?;
                builder.put_data(b"ReplyContainerSet", &set_buf[..set_len])?;
                builder.put_raw_value(b"ReplyContainerTokens", &tokens_buf[..tokens_len])?;
            }
        } else {
            // Top-level keys expected by `container_xpc_decode_container_object`
            // (used by `container_create_or_lookup_app_group_path_by_app_group_identifier`
            // and `container_create_or_lookup_for_current_user` on iOS 27.3).
            builder.put_uint64(b"ReplyClass", class)?;
            builder.put_string(b"ReplyIdentifier", identifier)?;
            builder.put_string(b"ReplyUniquePathComponent", &uuid_str)?;
            if !persona.is_empty() {
                builder.put_string(b"ReplyPersonaUniqueString", persona)?;
            }
            builder.put_uint64(b"ReplyUID", 501)?;
            builder.put_bool(b"ReplyTransient", false)?;
            builder.put_uint64(b"ContainerClass", class)?;
            builder.put_string(b"ContainerIdentifier", identifier)?;
            builder.put_uuid(b"ContainerUUID", &uuid)?;
            builder.put_string(b"ContainerUniquePathComponent", &uuid_str)?;
            if !persona.is_empty() {
                builder.put_string(b"ContainerPersonaUniqueString", persona)?;
            }
            builder.put_uint64(b"ContainerUID", 501)?;

            let mut meta_dict_buf = [0u8; 1024];
            let mut mdict = XpcDictValueBuilder::new(&mut meta_dict_buf)?;
            mdict.put_string(b"ContainerMetadataPath", path)?;
            mdict.put_bool(b"ContainerMetadataExisted", true)?;
            mdict.put_bool(b"ContainerMetadataTransient", false)?;
            mdict.put_string(b"ContainerMetadataSandboxToken", sandbox_token)?;
            let mdict_len = mdict.finish();

            let mut container_dict_buf = [0u8; 2560];
            let mut cdict = XpcDictValueBuilder::new(&mut container_dict_buf)?;
            cdict.put_uint64(b"ContainerClass", class)?;
            cdict.put_string(b"ContainerIdentifier", identifier)?;
            cdict.put_uuid(b"ContainerUUID", &uuid)?;
            cdict.put_string(b"ContainerUniquePathComponent", &uuid_str)?;
            if !persona.is_empty() {
                cdict.put_string(b"ContainerPersonaUniqueString", persona)?;
            }
            cdict.put_uint64(b"ContainerUID", 501)?;
            cdict.put_string(b"ContainerMetadataPath", path)?;
            cdict.put_bool(b"ContainerMetadataExisted", true)?;
            cdict.put_bool(b"ContainerMetadataTransient", false)?;
            cdict.put_string(b"ContainerMetadataSandboxToken", sandbox_token)?;
            cdict.put_raw_value(b"ContainerMetadata", &meta_dict_buf[..mdict_len])?;
            let cdict_len = cdict.finish();

            let mut arr_buf = [0u8; 2688];
            let mut arr = XpcArrayValueBuilder::new(&mut arr_buf)?;
            arr.push_raw_value(&container_dict_buf[..cdict_len])?;
            let arr_len = arr.finish();

            builder.put_raw_value(b"ContainerMetadata", &meta_dict_buf[..mdict_len])?;
            builder.put_raw_value(b"ReplyContainer", &container_dict_buf[..cdict_len])?;
            builder.put_raw_value(b"ReplyContainersArray", &arr_buf[..arr_len])?;
        }
        builder.finish()
    }
}

impl SystemService for ContainerManagerService {
    fn name(&self) -> &'static str {
        "com.apple.containermanagerd"
    }

    fn bootstrap_port(&self, process: &Process) -> Option<u32> {
        let existing = self.port.load(Ordering::Acquire);
        if existing != 0 && process.ports.has_receive(existing) {
            if process.ports.has_send(existing) || process.ports.acquire_send(existing) {
                console_line(
                    process,
                    format_args!("[containermanagerd] lookup reuse port=0x{:x}", existing),
                );
                return Some(existing);
            }
            return None;
        }
        let candidate = process.ports.construct(0x10).ok()?;
        match self.port.compare_exchange(
            0,
            candidate,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => {
                console_line(process, format_args!("[containermanagerd] lookup new port=0x{:x}", candidate));
                Some(candidate)
            }
            Err(existing) => {
                process.ports.discard_unpublished(candidate);
                (existing != 0 && process.ports.has_receive(existing)).then_some(existing)
            }
        }
    }

    fn handle_mach(
        &self,
        request: &[u8],
        remote_dest: u32,
        process: &Process,
        reply_buf: &mut [u8],
    ) -> Option<MachServiceResult> {
        let my_port = self.port.load(Ordering::Acquire);
        if remote_dest == 0 || my_port == 0 || remote_dest != my_port {
            return None;
        }
        let reply_port = word(request, 12)?;
        let id = word(request, 20)?;
        let bits = word(request, 0)?;
        console_line(
            process,
            format_args!(
                "[containermanagerd] handle_mach id=0x{:x} bits=0x{:x} len={} reply=0x{:x}",
                id, bits, request.len(), reply_port
            ),
        );
        if reply_port == 0 {
            return None;
        }
        let payload = Self::xpc_payload(request)?;
        let root = XpcDecoder::parse_root(payload)?;
        let parsed = Self::parse_request(root);
        let mut safe_buf = [0u8; 128];
        let safe_len = Self::sanitize_identifier(parsed.raw_id, &mut safe_buf);
        let safe_id = &safe_buf[..safe_len];

        let mut path_buf = [0u8; 224];
        let (base_dir, full_path) = Self::container_path(parsed.class, safe_id, &mut path_buf);
        if !matches!(parsed.class, 1 | 14) {
            self.ensure_container_dirs_cached(process, base_dir, full_path);
        }

        console_line(
            process,
            format_args!(
                "[containermanagerd] cmd={} class={} id={} -> {}",
                parsed.cmd,
                parsed.class,
                std::str::from_utf8(safe_id).unwrap_or("?"),
                std::str::from_utf8(full_path).unwrap_or("?"),
            ),
        );

        let is_pipe = id == XPC_PIPE_REQUEST;
        let len = Self::build_reply(
            reply_buf,
            reply_port,
            is_pipe,
            parsed.cmd,
            parsed.class,
            parsed.raw_id,
            parsed.persona,
            full_path,
        )?;
        Some(MachServiceResult::Reply(len))
    }

    fn can_handle_xpc(
        &self,
        payload: &[u8],
        remote_dest: u32,
        _process: &Process,
        connections: &[u32],
    ) -> bool {
        let my_port = self.port.load(Ordering::Acquire);
        let is_target =
            connections.contains(&remote_dest) || (my_port != 0 && remote_dest == my_port);
        if !is_target {
            return false;
        }
        let Some(root) = XpcDecoder::parse_root(payload) else {
            return false;
        };
        let mut has_cmd = false;
        let mut has_meta = false;
        XpcDecoder::dictionary_for_each(root, |k, _| match k {
            b"Command" => has_cmd = true,
            b"ContainerClass"
            | b"Identifier"
            | b"IdentifiersArray"
            | b"GroupIdentifiers"
            | b"Query" => has_meta = true,
            _ => {}
        });
        has_cmd && has_meta
    }

    fn handle_xpc(
        &self,
        payload: &[u8],
        reply_port: u32,
        _remote_dest: u32,
        process: &Process,
        reply_buf: &mut [u8],
    ) -> Option<usize> {
        let root = XpcDecoder::parse_root(payload)?;
        let parsed = Self::parse_request(root);
        let mut safe_buf = [0u8; 128];
        let safe_len = Self::sanitize_identifier(parsed.raw_id, &mut safe_buf);
        let safe_id = &safe_buf[..safe_len];

        let mut path_buf = [0u8; 224];
        let (base_dir, full_path) = Self::container_path(parsed.class, safe_id, &mut path_buf);
        if !matches!(parsed.class, 1 | 14) {
            self.ensure_container_dirs_cached(process, base_dir, full_path);
        }

        console_line(
            process,
            format_args!(
                "[containermanagerd] xpc cmd={} class={} id={} -> {}",
                parsed.cmd,
                parsed.class,
                std::str::from_utf8(safe_id).unwrap_or("?"),
                std::str::from_utf8(full_path).unwrap_or("?"),
            ),
        );

        Self::build_reply(
            reply_buf,
            reply_port,
            false,
            parsed.cmd,
            parsed.class,
            parsed.raw_id,
            parsed.persona,
            full_path,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containermanager_reply_round_trips_through_xpc_decoder() {
        let mut buf = [0u8; 4096];
        let len = ContainerManagerService::build_reply(
            &mut buf,
            0x1203,
            true,
            0,
            7,
            b"group.com.apple.notes",
            b"FEEDEEEE-DDDD-CCCC-BBBB-0000000001F5",
            b"/HarmoniosData/GroupContainers/group.com.apple.notes",
        )
        .expect("build_reply");
        assert!(len < buf.len());
        assert_eq!(word(&buf, 20), Some(XPC_PIPE_REPLY));

        let root = XpcDecoder::parse_root(&buf[24..len]).expect("parse_root");
        let path = XpcDecoder::dictionary_get(root, b"ReplyPath").expect("ReplyPath");
        assert_eq!(path.kind, XPC_TYPE_STRING);
        assert_eq!(
            path.body.strip_suffix(b"\0").unwrap(),
            b"/HarmoniosData/GroupContainers/group.com.apple.notes"
        );
        let top_meta = XpcDecoder::dictionary_get(root, b"ContainerMetadata")
            .expect("top-level ContainerMetadata");
        let top_meta_path = XpcDecoder::dictionary_get(top_meta, b"ContainerMetadataPath")
            .expect("ContainerMetadataPath");
        assert_eq!(
            top_meta_path.body.strip_suffix(b"\0").unwrap(),
            b"/HarmoniosData/GroupContainers/group.com.apple.notes"
        );
        let arr = XpcDecoder::dictionary_get(root, b"ReplyContainersArray")
            .expect("ReplyContainersArray");
        assert_eq!(arr.kind, XPC_TYPE_ARRAY);
        assert_eq!(arr.count, 1);

        let mut cursor = 0;
        let mut budget = 64;
        let entry = XpcDecoder::parse_value(arr.body, &mut cursor, 0, &mut budget).expect("entry");
        let cls = XpcDecoder::dictionary_get(entry, b"ContainerClass")
            .and_then(XpcDecoder::integer);
        assert_eq!(cls, Some(7));
        let mpath = XpcDecoder::dictionary_get(entry, b"ContainerMetadataPath").expect("mpath");
        assert_eq!(
            mpath.body.strip_suffix(b"\0").unwrap(),
            b"/HarmoniosData/GroupContainers/group.com.apple.notes"
        );
    }

    #[test]
    fn containermanager_cmd39_query_reply_round_trips_through_xpc_decoder() {
        let mut buf = [0u8; 4096];
        let len = ContainerManagerService::build_reply(
            &mut buf,
            0x1503,
            false,
            39,
            13,
            b"systemgroup.com.apple.lsd.iconscache",
            b"",
            b"/HarmoniosData/SystemGroupContainers/systemgroup.com.apple.lsd.iconscache",
        )
        .expect("build_reply cmd=39");
        assert!(len < buf.len());
        assert_eq!(word(&buf, 20), Some(XPC_CONN_REPLY));
        let root = XpcDecoder::parse_root(&buf[24..len]).expect("parse_root");
        let set = XpcDecoder::dictionary_get(root, b"ReplyContainerSet").expect("ReplyContainerSet");
        assert_eq!(set.kind, crate::xpc::XPC_TYPE_DATA);
        assert_eq!(word(set.body, 0x08), Some(1));
        assert_eq!(set.body[0x18 + 0x10], 13);

        let tokens = XpcDecoder::dictionary_get(root, b"ReplyContainerTokens")
            .expect("ReplyContainerTokens");
        assert_eq!(tokens.kind, XPC_TYPE_ARRAY);
        assert_eq!(tokens.count, 1);
        let mut cursor = 0;
        let mut budget = 64;
        let tok0 = XpcDecoder::parse_value(tokens.body, &mut cursor, 0, &mut budget).expect("tok0");
        assert_eq!(tok0.kind, XPC_TYPE_STRING);
        let tok_str = std::str::from_utf8(tok0.body.strip_suffix(b"\0").unwrap()).unwrap();
        assert!(tok_str.contains("com.apple.app-sandbox.read-write"));
        assert!(tok_str.ends_with("/HarmoniosData/SystemGroupContainers/systemgroup.com.apple.lsd.iconscache"));
    }

    #[test]
    fn extract_identifier_reads_nested_query_dictionary() {
        let mut q_buf = [0u8; 256];
        let mut q = XpcDictValueBuilder::new(&mut q_buf).expect("q dict");
        q.put_string(b"Identifier", b"com.apple.lsd").expect("put id");
        let q_len = q.finish();

        let mut req_buf = [0u8; 512];
        let mut b = XpcReplyBuilder::new_simple(&mut req_buf, 0x100).expect("builder");
        b.put_uint64(b"Command", 39).expect("put cmd");
        b.put_raw_value(b"Query", &q_buf[..q_len]).expect("put query");
        let req_len = b.finish().expect("finish");

        let root = XpcDecoder::parse_root(&req_buf[24..req_len]).expect("parse root");
        assert_eq!(
            ContainerManagerService::extract_identifier(root),
            b"com.apple.lsd"
        );
    }
}
