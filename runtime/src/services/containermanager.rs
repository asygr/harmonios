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
use std::sync::atomic::{AtomicU32, Ordering};

const XPC_PIPE_REQUEST: u32 = 0x4000_0000;
const XPC_PIPE_REPLY: u32 = 0x2000_0000;
const XPC_CONN_REPLY: u32 = 0x3000_0000;

#[derive(Debug, Default)]
pub struct ContainerManagerService {
    port: AtomicU32,
}

impl ContainerManagerService {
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
        if !base_dir.is_empty() {
            Self::mkdir_guest(process, base_dir);
        }
        Self::mkdir_guest(process, full_path);
        const SUBDIRS: [&[u8]; 5] = [
            b"/Library",
            b"/Library/Caches",
            b"/Library/Preferences",
            b"/Documents",
            b"/tmp",
        ];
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
        let (base_dir, prefix): (&'static [u8], &'static [u8]) = match class {
            2 => (b"", b"/HarmoniosData"),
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
        };
        if class == 2 {
            path_buf[..prefix.len()].copy_from_slice(prefix);
            return (base_dir, &path_buf[..prefix.len()]);
        }
        let copy_len = safe_id.len().min(path_buf.len().saturating_sub(prefix.len()));
        path_buf[..prefix.len()].copy_from_slice(prefix);
        path_buf[prefix.len()..prefix.len() + copy_len].copy_from_slice(&safe_id[..copy_len]);
        (base_dir, &path_buf[..prefix.len() + copy_len])
    }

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

    fn build_container_set_data(
        out: &mut [u8],
        class: u64,
        identifier: &[u8],
        path: &[u8],
        uuid: &[u8; 16],
        uuid_str: &[u8; 36],
    ) -> Option<usize> {
        // Binary `container_object_set_t` layout verified from iOS 27.3
        // `libsystem_containermanager.dylib` (`0x20a48da1c`, `0x20a491d8c`,
        // `0x20a48d7a4`, `0x20a495764`):
        // - `0x00..0x18`: header (`count = 1` at `0x08..0x0c`)
        // - `0x18..0x4c`: 1 entry of 0x34 bytes (padded to 0x38 -> table at 0x50)
        //   - `entry[0x00..0x10]`: UUID
        //   - `entry[0x10]`: flags (`0x40` = existed)
        //   - `entry[0x11]`: null/deleted mask (`0x00` = all string slots present)
        //   - `entry[0x18..0x20]`: ContainerClass
        // - `0x50..0x68`: string table header (`flags = 0` at +0x06,
        //   `bit_width = 64` at +0x07, `string_count = 6` at +0x08..0x0c)
        // - `0x68..0x98`: 6 * u64 LE offsets relative to `0x98`
        //   - slot 0: identifier
        //   - slot 1: path
        //   - slot 2: unique path component (UUID string)
        //   - slots 3..5: empty string
        // - `0x98..`: NUL-terminated UTF-8 strings
        const HDR_LEN: usize = 0x18;
        const ENTRY_STRIDE: usize = 0x34;
        const TABLE_OFF: usize = HDR_LEN + ((ENTRY_STRIDE + 7) & !7); // 0x50
        const STRINGS_HDR: usize = 0x18;
        const NUM_SLOTS: usize = 6;
        const STRINGS_DATA_OFF: usize = TABLE_OFF + STRINGS_HDR + NUM_SLOTS * 8; // 0x98

        let id_off = 0usize;
        let path_off = id_off + identifier.len() + 1;
        let uuid_off = path_off + path.len() + 1;
        let empty_off = uuid_off + uuid_str.len() + 1;
        let total_len = STRINGS_DATA_OFF + empty_off + 1;
        if total_len > out.len() {
            return None;
        }
        out[..total_len].fill(0);
        // Set header
        out[0x08..0x0c].copy_from_slice(&1u32.to_le_bytes());
        // Entry 0
        out[HDR_LEN..HDR_LEN + 16].copy_from_slice(uuid);
        out[HDR_LEN + 0x10] = 0x40 | ((class as u8) & 0x3f); // existed (bit 6) | class (bits 0..5)
        out[HDR_LEN + 0x11] = 0x00; // no deleted/missing string slots
        out[HDR_LEN + 0x18..HDR_LEN + 0x20].copy_from_slice(&class.to_le_bytes());
        // String table header
        out[TABLE_OFF + 0x06] = 0; // uncompressed raw offsets
        out[TABLE_OFF + 0x07] = 64; // 64-bit offsets
        out[TABLE_OFF + 0x08..TABLE_OFF + 0x0c].copy_from_slice(&(NUM_SLOTS as u32).to_le_bytes());
        let offsets = [id_off, path_off, uuid_off, path_off, empty_off, empty_off];
        for (i, &off) in offsets.iter().enumerate() {
            let pos = TABLE_OFF + STRINGS_HDR + i * 8;
            out[pos..pos + 8].copy_from_slice(&(off as u64).to_le_bytes());
        }
        out[STRINGS_DATA_OFF + id_off..STRINGS_DATA_OFF + id_off + identifier.len()]
            .copy_from_slice(identifier);
        out[STRINGS_DATA_OFF + path_off..STRINGS_DATA_OFF + path_off + path.len()]
            .copy_from_slice(path);
        out[STRINGS_DATA_OFF + uuid_off..STRINGS_DATA_OFF + uuid_off + uuid_str.len()]
            .copy_from_slice(uuid_str);
        Some(total_len)
    }

    pub fn build_reply(
        reply_buf: &mut [u8],
        reply_port: u32,
        is_pipe: bool,
        cmd: u64,
        class: u64,
        identifier: &[u8],
        path: &[u8],
    ) -> Option<usize> {
        let uuid = Self::deterministic_uuid(class, identifier);
        let mut uuid_str = [0u8; 36];
        Self::format_uuid_component(&uuid, &mut uuid_str);

        let mut meta_dict_buf = [0u8; 384];
        let mut mdict = XpcDictValueBuilder::new(&mut meta_dict_buf)?;
        mdict.put_string(b"ContainerMetadataPath", path)?;
        mdict.put_bool(b"ContainerMetadataExisted", true)?;
        mdict.put_bool(b"ContainerMetadataTransient", false)?;
        mdict.put_string(b"ContainerMetadataSandboxToken", b"")?;
        let mdict_len = mdict.finish();

        let mut container_dict_buf = [0u8; 896];
        let mut cdict = XpcDictValueBuilder::new(&mut container_dict_buf)?;
        cdict.put_uint64(b"ContainerClass", class)?;
        cdict.put_string(b"ContainerIdentifier", identifier)?;
        cdict.put_uuid(b"ContainerUUID", &uuid)?;
        cdict.put_string(b"ContainerUniquePathComponent", &uuid_str)?;
        cdict.put_uint64(b"ContainerUID", 501)?;
        cdict.put_string(b"ContainerMetadataPath", path)?;
        cdict.put_bool(b"ContainerMetadataExisted", true)?;
        cdict.put_bool(b"ContainerMetadataTransient", false)?;
        cdict.put_string(b"ContainerMetadataSandboxToken", b"")?;
        cdict.put_raw_value(b"ContainerMetadata", &meta_dict_buf[..mdict_len])?;
        let cdict_len = cdict.finish();

        let mut arr_buf = [0u8; 960];
        let mut arr = XpcArrayValueBuilder::new(&mut arr_buf)?;
        arr.push_raw_value(&container_dict_buf[..cdict_len])?;
        let arr_len = arr.finish();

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
        builder.put_string(b"ReplySandboxToken", b"")?;
        if cmd == 39 {
            // container_query_execute (Command 39) reads ReplyContainerSet as a
            // packed binary `xpc_data` (`container_object_set_t`), plus
            // ReplyFlags and ReplyGeneration.
            let mut set_buf = [0u8; 512];
            let set_len = Self::build_container_set_data(
                &mut set_buf,
                class,
                identifier,
                path,
                &uuid,
                &uuid_str,
            )?;
            builder.put_uint64(b"ReplyGeneration", 1)?;
            builder.put_uint64(b"ReplyFlags", 0)?;
            builder.put_data(b"ReplyContainerSet", &set_buf[..set_len])?;
        } else {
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

        let cmd = XpcDecoder::dictionary_get(root, b"Command")
            .and_then(XpcDecoder::integer)
            .unwrap_or(0);
        let class = XpcDecoder::dictionary_get(root, b"ContainerClass")
            .and_then(XpcDecoder::integer)
            .unwrap_or(7);
        let raw_id = Self::extract_identifier(root);
        let mut safe_buf = [0u8; 128];
        let safe_len = Self::sanitize_identifier(raw_id, &mut safe_buf);
        let safe_id = &safe_buf[..safe_len];

        let mut path_buf = [0u8; 224];
        let (base_dir, full_path) = Self::container_path(class, safe_id, &mut path_buf);
        Self::ensure_container_dirs(process, base_dir, full_path);

        console_line(
            process,
            format_args!(
                "[containermanagerd] cmd={} class={} id={} -> {}",
                cmd,
                class,
                std::str::from_utf8(safe_id).unwrap_or("?"),
                std::str::from_utf8(full_path).unwrap_or("?"),
            ),
        );

        let is_pipe = id == XPC_PIPE_REQUEST;
        let len = Self::build_reply(reply_buf, reply_port, is_pipe, cmd, class, raw_id, full_path)?;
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
        XpcDecoder::dictionary_get(root, b"Command").is_some()
            && (XpcDecoder::dictionary_get(root, b"ContainerClass").is_some()
                || XpcDecoder::dictionary_get(root, b"Identifier").is_some()
                || XpcDecoder::dictionary_get(root, b"IdentifiersArray").is_some()
                || XpcDecoder::dictionary_get(root, b"GroupIdentifiers").is_some()
                || XpcDecoder::dictionary_get(root, b"Query").is_some())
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
        let cmd = XpcDecoder::dictionary_get(root, b"Command")
            .and_then(XpcDecoder::integer)
            .unwrap_or(0);
        let class = XpcDecoder::dictionary_get(root, b"ContainerClass")
            .and_then(XpcDecoder::integer)
            .unwrap_or(7);
        let raw_id = Self::extract_identifier(root);
        let mut safe_buf = [0u8; 128];
        let safe_len = Self::sanitize_identifier(raw_id, &mut safe_buf);
        let safe_id = &safe_buf[..safe_len];

        let mut path_buf = [0u8; 224];
        let (base_dir, full_path) = Self::container_path(class, safe_id, &mut path_buf);
        Self::ensure_container_dirs(process, base_dir, full_path);

        console_line(
            process,
            format_args!(
                "[containermanagerd] xpc cmd={} class={} id={} -> {}",
                cmd,
                class,
                std::str::from_utf8(safe_id).unwrap_or("?"),
                std::str::from_utf8(full_path).unwrap_or("?"),
            ),
        );

        Self::build_reply(reply_buf, reply_port, false, cmd, class, raw_id, full_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containermanager_reply_round_trips_through_xpc_decoder() {
        let mut buf = [0u8; 1096];
        let len = ContainerManagerService::build_reply(
            &mut buf,
            0x1203,
            true,
            0,
            7,
            b"group.com.apple.notes",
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
        let mut buf = [0u8; 1096];
        let len = ContainerManagerService::build_reply(
            &mut buf,
            0x1503,
            false,
            39,
            13,
            b"systemgroup.com.apple.lsd.iconscache",
            b"/HarmoniosData/SystemGroupContainers/systemgroup.com.apple.lsd.iconscache",
        )
        .expect("build_reply cmd=39");
        assert!(len < buf.len());
        assert_eq!(word(&buf, 20), Some(XPC_CONN_REPLY));
        let root = XpcDecoder::parse_root(&buf[24..len]).expect("parse_root");
        let set = XpcDecoder::dictionary_get(root, b"ReplyContainerSet").expect("ReplyContainerSet");
        assert_eq!(set.kind, crate::xpc::XPC_TYPE_DATA);
        assert_eq!(word(set.body, 0x08), Some(1));
        assert_eq!(set.body[0x18 + 0x10], 0x40 | 13);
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
