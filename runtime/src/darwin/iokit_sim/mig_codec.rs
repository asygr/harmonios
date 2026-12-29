//! IOKit MIG request/reply wire codec and `mach_msg2` entry point.

use super::*;

// ---- MIG Request & Reply Wire Helpers ----

#[inline]
pub(super) fn read_u32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

#[inline]
pub(super) fn read_u64(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

pub(super) struct ParsedMigRequest<'a> {
    pub(super) id: u32,
    pub(super) remote: u32,
    pub(super) local: u32,
    pub(super) ports: [u32; 8],
    pub(super) nports: usize,
    pub(super) ool_addr: u64,
    pub(super) ool_size: u32,
    pub(super) has_ool: bool,
    pub(super) data: &'a [u8],
}

impl<'a> ParsedMigRequest<'a> {
    pub(super) fn parse(raw: &'a [u8]) -> Option<Self> {
        if raw.len() < 24 {
            return None;
        }
        let bits = read_u32(raw, 0)?;
        let remote = read_u32(raw, 8)?;
        let local = read_u32(raw, 12)?;
        let id = read_u32(raw, 20)?;
        let mut pos = 24usize;
        let mut ports = [0u32; 8];
        let mut nports = 0usize;
        let mut ool_addr = 0u64;
        let mut ool_size = 0u32;
        let mut has_ool = false;

        if (bits & 0x8000_0000) != 0 {
            let count = read_u32(raw, pos)? as usize;
            pos += 4;
            if count > 64 {
                return None;
            }
            for _ in 0..count {
                if pos + 12 > raw.len() {
                    return None;
                }
                let dtype = raw[pos + 11];
                if dtype == 0 {
                    // MACH_MSG_PORT_DESCRIPTOR (12 bytes)
                    if nports < ports.len() {
                        ports[nports] = read_u32(raw, pos)?;
                        nports += 1;
                    }
                    pos += 12;
                } else {
                    // OOL / OOL_PORTS / GUARDED_PORT (16 bytes)
                    if pos + 16 > raw.len() {
                        return None;
                    }
                    if dtype == 1 && !has_ool {
                        ool_addr = read_u64(raw, pos)?;
                        ool_size = read_u32(raw, pos + 12)?;
                        has_ool = true;
                    }
                    pos += 16;
                }
            }
        }
        let data = if raw.len() >= pos + 8 {
            &raw[pos + 8..]
        } else {
            &raw[raw.len()..]
        };
        Some(Self {
            id,
            remote,
            local,
            ports,
            nports,
            ool_addr,
            ool_size,
            has_ool,
            data,
        })
    }
}

pub(super) struct InlineReader<'a> {
    pub(super) buf: &'a [u8],
    pub(super) pos: usize,
}

impl<'a> InlineReader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(super) fn u32(&mut self) -> Option<u32> {
        let v = read_u32(self.buf, self.pos)?;
        self.pos += 4;
        Some(v)
    }

    pub(super) fn u64(&mut self) -> Option<u64> {
        let v = read_u64(self.buf, self.pos)?;
        self.pos += 8;
        Some(v)
    }

    pub(super) fn cstr(&mut self) -> Option<String> {
        let _offset = self.u32()?;
        let n = self.u32()? as usize;
        let padded = (n.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos = self.pos.checked_add(padded)?;
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        Some(String::from_utf8_lossy(&slice[..end]).into_owned())
    }

    pub(super) fn inband(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        let padded = (n.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos = self.pos.checked_add(padded)?;
        Some(slice.to_vec())
    }

    pub(super) fn scalars(&mut self) -> Option<Vec<u64>> {
        let n = self.u32()? as usize;
        if n > 64 {
            return None;
        }
        let mut out = Vec::with_capacity(n);
        for _ in 0..n {
            out.push(self.u64()?);
        }
        Some(out)
    }

    pub(super) fn interest(&mut self, wide: bool) -> Option<(String, [u64; 8])> {
        let offset = self.u32()?;
        let size = self.u32()? as usize;
        if offset != 0 || size == 0 {
            return None;
        }
        let padded = (size.checked_add(3)?) & !3;
        let slice = self.buf.get(self.pos..self.pos.checked_add(size)?)?;
        if slice.last() != Some(&0) {
            return None;
        }
        self.pos = self.pos.checked_add(padded)?;
        let kind = String::from_utf8_lossy(&slice[..size - 1]).into_owned();
        let count = self.u32()? as usize;
        if count > 8 {
            return None;
        }
        let mut refs = [0u64; 8];
        for slot in refs.iter_mut().take(count) {
            *slot = if wide {
                self.u64()?
            } else {
                self.u32()? as u64
            };
        }
        Some((kind, refs))
    }
}

pub(super) struct ReplySpec {
    pub(super) ret: i32,
    pub(super) ports: Vec<u32>,
    pub(super) port_disposition: u32,
    pub(super) has_ool: bool,
    pub(super) ool_bytes: Vec<u8>,
    pub(super) payload: Vec<u8>,
}

impl Default for ReplySpec {
    fn default() -> Self {
        Self {
            ret: K_IO_RETURN_SUCCESS,
            ports: Vec::new(),
            port_disposition: 17, // MACH_MSG_TYPE_MOVE_SEND
            has_ool: false,
            ool_bytes: Vec::new(),
            payload: Vec::new(),
        }
    }
}

impl ReplySpec {
    pub(super) fn push_u32(&mut self, v: u32) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn push_u64(&mut self, v: u64) {
        self.payload.extend_from_slice(&v.to_le_bytes());
    }

    pub(super) fn pad4(&mut self) {
        while (self.payload.len() & 3) != 0 {
            self.payload.push(0);
        }
    }

    pub(super) fn push_cstr(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let n = bytes.len() + 1;
        self.push_u32(0);
        self.push_u32(n as u32);
        self.payload.extend_from_slice(bytes);
        self.payload.push(0);
        self.pad4();
    }

    pub(super) fn push_inband(&mut self, bytes: &[u8]) {
        self.push_u32(bytes.len() as u32);
        self.payload.extend_from_slice(bytes);
        self.pad4();
    }

    pub(super) fn set_ool(&mut self, bytes: Vec<u8>) {
        self.has_ool = true;
        self.ool_bytes = bytes;
    }

    pub(super) fn encode(self, process: &Process, id: u32, local_reply_port: u32, trailer_len: usize) -> Result<Vec<u8>, u32> {
        let complex = self.ret == 0 && (!self.ports.is_empty() || self.has_ool);
        let mut out = Vec::with_capacity(128 + self.payload.len() + trailer_len);
        let bits: u32 = (18u32 << 8) | if complex { 0x8000_0000 } else { 0 };
        out.extend_from_slice(&bits.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // patched below
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&local_reply_port.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(id + 100).to_le_bytes());

        if !complex {
            out.extend_from_slice(&NDR);
            out.extend_from_slice(&(self.ret as u32).to_le_bytes());
            out.extend_from_slice(&self.payload);
        } else {
            let desc_count = self.ports.len() as u32 + u32::from(self.has_ool);
            out.extend_from_slice(&desc_count.to_le_bytes());
            for port_name in self.ports {
                out.extend_from_slice(&port_name.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
                let desc_bits = self.port_disposition << 16;
                out.extend_from_slice(&desc_bits.to_le_bytes());
            }
            if self.has_ool {
                let ool_len = self.ool_bytes.len() as u32;
                let mut guest_addr = 0u64;
                if ool_len > 0 {
                    let Some(vm_map) = process.vm_map else {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    };
                    let Some(write_cb) = process.copy_out else {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    };
                    let rounded = ((ool_len as u64) + 0x3fff) & !0x3fff;
                    let kr = unsafe {
                        vm_map(
                            process.host_context,
                            &mut guest_addr,
                            rounded,
                            ARM64_PAGE_MASK,
                            1, // VM_FLAGS_ANYWHERE
                            3, // PROT_READ | PROT_WRITE
                        )
                    };
                    if kr != KernReturn::Success.code() || guest_addr == 0 {
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    }
                    if unsafe {
                        write_cb(
                            process.host_context,
                            guest_addr,
                            self.ool_bytes.as_ptr(),
                            self.ool_bytes.len(),
                        )
                    } != 0
                    {
                        if let Some(dealloc) = process.vm_deallocate {
                            unsafe {
                                let _ = dealloc(process.host_context, guest_addr, rounded);
                            }
                        }
                        return Err(MachMsgReturn::RcvInvalidData.code());
                    }
                }
                let mut d = [0u8; 16];
                d[0..8].copy_from_slice(&guest_addr.to_le_bytes());
                d[8] = 1; // deallocate = true (receiver owns VM copy)
                d[9] = 0; // physical/virtual copy
                d[11] = 1; // MACH_MSG_OOL_DESCRIPTOR
                d[12..16].copy_from_slice(&ool_len.to_le_bytes());
                out.extend_from_slice(&d);
            }
            if !self.payload.is_empty() {
                out.extend_from_slice(&NDR);
                out.extend_from_slice(&self.payload);
            }
        }

        let msg_size = out.len() as u32;
        out[4..8].copy_from_slice(&msg_size.to_le_bytes());

        // Append requested Mach receive trailer (`format 0`, kernel sender `{0, 1}`).
        let t_len = trailer_len.max(8);
        let base = out.len();
        out.resize(base + t_len, 0);
        out[base + 4..base + 8].copy_from_slice(&(t_len as u32).to_le_bytes());
        if t_len >= 20 {
            out[base + 16..base + 20].copy_from_slice(&1u32.to_le_bytes());
        }
        if t_len >= 60 && local_reply_port != 0 {
            if let Ok(ctx) = process.ports.get_context(local_reply_port) {
                out[base + 52..base + 60].copy_from_slice(&ctx.to_le_bytes());
            }
        }
        Ok(out)
    }
}

pub(super) fn requested_trailer_len(options: u64) -> usize {
    match (options >> 24) & 0xff {
        0 => 8,
        1 => 12,
        2 => 20,
        3 => 52,
        4 => 60,
        5..=7 => 68,
        _ => 8,
    }
}

pub(super) fn prop_raw_bytes(v: &OsValue) -> Option<Vec<u8>> {
    match v {
        OsValue::Data(b) => Some(b.clone()),
        OsValue::String(s) => {
            let mut b = s.as_bytes().to_vec();
            b.push(0);
            Some(b)
        }
        OsValue::Number { bits, raw } => {
            if *bits <= 32 {
                Some((*raw as u32).to_le_bytes().to_vec())
            } else {
                Some(raw.to_le_bytes().to_vec())
            }
        }
        OsValue::Bool(flag) => {
            if *flag {
                Some(b"Yes\0".to_vec())
            } else {
                Some(b"No\0".to_vec())
            }
        }
        _ => None,
    }
}


/// Synchronous `mach_msg2` entry point for Simulator Mode IOKit RPCs (`2800..2895`).
pub(crate) fn message2(process: &Process, frame: &TrapFrame) -> Option<u32> {
    let a = frame.arguments;
    let options = a[1];
    // Require SEND+RCV synchronous RPC.
    if (options & 0x3) != 0x3 {
        return None;
    }
    let id = (a[4] >> 32) as u32;
    let mut remote = a[3] as u32;
    if !(2800..=2899).contains(&id) && IOKitRoutine::from_raw(id).is_none() {
        return None;
    }
    let (read_cb, write_cb) = (process.copy_in?, process.copy_out?);

    let (send_addr, rcv_addr, send_size, rcv_cap) = if (options & 0x1_0000_0000) != 0 {
        // MACH64_MSG_VECTOR
        let mut v0 = [0u8; 24];
        if unsafe { read_cb(process.host_context, a[0], v0.as_mut_ptr(), 24) } != 0 {
            return Some(MachMsgReturn::SendInvalidData.code());
        }
        let data = read_u64(&v0, 0)?;
        let rcv_override = read_u64(&v0, 8)?;
        let s_sz = read_u32(&v0, 16)? as usize;
        let r_sz = read_u32(&v0, 20)? as usize;
        (
            data,
            if rcv_override != 0 { rcv_override } else { data },
            s_sz,
            r_sz,
        )
    } else {
        let hi = (a[2] >> 32) as usize;
        let lo = (a[2] & 0xffff_ffff) as usize;
        let s_sz = if (24..=16384).contains(&hi) { hi } else { lo };
        (a[0], a[0], s_sz, (a[6] as u32) as usize)
    };

    if remote == 0 && (24..=16384).contains(&send_size) {
        let mut hdr = [0u8; 16];
        if unsafe { read_cb(process.host_context, send_addr, hdr.as_mut_ptr(), hdr.len()) } == 0 {
            let hdr_remote = read_u32(&hdr, 8).unwrap_or(0);
            if hdr_remote != 0 {
                remote = hdr_remote;
            }
        }
    }
    if remote == 0 {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let Some(handle) = lookup_handle(process, remote) else {
        static MISS_LOGS: AtomicU32 = AtomicU32::new(0);
        if MISS_LOGS.fetch_add(1, Ordering::Relaxed) < 32 {
            crate::darwin::xpc::console_line(
                process,
                format_args!(
                    "SimIOKitMiss: pid={} id={id} remote=0x{remote:x} opts=0x{options:x}",
                    process.pid
                ),
            );
        }
        return None;
    };

    if !(24..=16384).contains(&send_size) {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    if !process.ports.has_send(remote) && !process.ports.acquire_send(remote) {
        return Some(MachMsgReturn::SendInvalidDest.code());
    }
    let local = (a[3] >> 32) as u32;
    let rcv_name = (a[5] >> 32) as u32;
    if local == 0 || (rcv_name != 0 && local != rcv_name) || !process.ports.is_reply(local) {
        return Some(MachMsgReturn::RcvInvalidName.code());
    }

    let mut req_buf = vec![0u8; send_size];
    if unsafe { read_cb(process.host_context, send_addr, req_buf.as_mut_ptr(), send_size) } != 0 {
        return Some(MachMsgReturn::SendInvalidData.code());
    }
    req_buf[4..8].copy_from_slice(&(send_size as u32).to_le_bytes());
    let Some(parsed) = ParsedMigRequest::parse(&req_buf) else {
        return Some(MachMsgReturn::SendInvalidData.code());
    };
    if parsed.id != id || parsed.remote != remote || parsed.local != local {
        return Some(MachMsgReturn::SendInvalidData.code());
    }

    let t0 = std::time::Instant::now();
    let spec = serve_iokit_request(process, handle, &parsed)?;
    let elapsed_ms = t0.elapsed().as_millis();
    if elapsed_ms >= 500 {
        crate::darwin::xpc::console_line(
            process,
            format_args!(
                "SimIOKitSlow: pid={} id={id} remote=0x{remote:x} ms={elapsed_ms}",
                process.pid
            ),
        );
    }
    let trailer_len = requested_trailer_len(options);
    let reply_bytes = match spec.encode(process, id, local, trailer_len) {
        Ok(b) => b,
        Err(code) => return Some(code),
    };
    if reply_bytes.len() > rcv_cap {
        return Some(MachMsgReturn::RcvTooLarge.code());
    }
    if unsafe {
        write_cb(
            process.host_context,
            rcv_addr,
            reply_bytes.as_ptr(),
            reply_bytes.len(),
        )
    } != 0
    {
        return Some(MachMsgReturn::RcvInvalidData.code());
    }
    Some(MachMsgReturn::Success.code())
}

// ---- C-ABI Exports for Native VPM Simulator & ArkTS XComponent Bridge ----

