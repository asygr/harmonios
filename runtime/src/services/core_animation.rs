use super::system_service::{
    MachOutOfLine, MachOutOfLineData, MachOutOfLineSegment, MachServiceResult, SystemService,
};
use crate::darwin::abi::{KernReturn, MigReturn};
use crate::darwin::Process;
use crate::mig::ids::MachMsgDescriptorType;
use crate::mig::{PortDisposition, NDR};
use std::io::Write;
use std::sync::atomic::{AtomicU32, Ordering};

const CAS_REGISTER_CLIENT: u32 = 0x9d0a;
const CAS_GET_DISPLAYS: u32 = 0x9d27;
const CAS_GET_DISPLAY_INFO: u32 = 0x9d28;
const MAIN_DISPLAY_ID: u32 = 1;
const CAS_REGISTER_CLIENT_REPLY_SIZE: usize = 80;
const CAS_DISPLAY_REPLY_SIZE: usize = 56;

static GLOBAL_CONTEXT_ID: AtomicU32 = AtomicU32::new(0x484d_0001);

pub fn alloc_global_context_id() -> u32 {
    GLOBAL_CONTEXT_ID.fetch_add(1, Ordering::Relaxed)
}

#[no_mangle]
pub extern "C" fn hm_rust_ca_context_alloc_id() -> u32 {
    alloc_global_context_id()
}
// The fixed portion is 520 bytes. The three optional strings are each
// encoded as one NUL byte padded to a four-byte boundary.
const DISPLAY_INFO_REPLY_SIZE: usize = 532;
const DISPLAY_INFO_STRING_PADDING: usize = 12;
const DISPLAY_LIST: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><array><dict>
<key>kCADisplayName</key><string>Internal</string>
<key>kCADisplayDeviceName</key><string>Harmonios Host Display</string>
<key>kCADisplayId</key><integer>1</integer>
</dict></array></plist>"#;
const EMPTY_DISPLAY_LIST: &[u8] = b"<?xml version=\"1.0\"?><plist version=\"1.0\"><array/></plist>";

/// Minimal CoreAnimation Mach transport boundary, not a renderer.
#[derive(Debug, Default)]
pub struct CoreAnimationRenderService {
    port: AtomicU32,
    display_info_requests: AtomicU32,
    display_info_replies: AtomicU32,
    display_info_queued: AtomicU32,
}

impl CoreAnimationRenderService {
    fn put(bytes: &mut [u8], at: usize, value: u32) {
        bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn word(bytes: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    }

    fn display_info(
        reply: &mut [u8],
        process: &Process,
        reply_bits: u32,
    ) -> Option<(usize, [u8; 8], [u8; 24])> {
        let (width, height, hz) = (
            process.display_width,
            process.display_height,
            process.display_refresh_hz,
        );
        if width == 0
            || height == 0
            || width > 0x3fff
            || height > 0x3fff
            || !(1..=255).contains(&hz)
        {
            return None;
        }
        let reply = reply.get_mut(..DISPLAY_INFO_REPLY_SIZE)?;
        reply.fill(0);
        Self::put(reply, 0, 0x8000_0000 | reply_bits);
        Self::put(reply, 4, DISPLAY_INFO_REPLY_SIZE as u32);
        Self::put(reply, 24, 6);
        // One available mode, four empty out-of-line descriptors, and
        // an empty timing port. Mach allocates a guest page for the OOL
        // address, but this descriptor's byte length remains eight.
        for offset in [36, 52, 68, 84, 112] {
            reply[offset..offset + 4].copy_from_slice(&[1, 1, 0, 1]);
        }
        Self::put(reply, 40, 8);
        let mut rates = [0; 24];
        Self::put(reply, 88, rates.len() as u32);
        reply[102] = PortDisposition::MoveSend.raw() as u8;
        reply[120..128].copy_from_slice(&NDR);
        for offset in [140, 152, 164] {
            Self::put(reply, offset, 1);
        }
        let tail = &mut reply[DISPLAY_INFO_STRING_PADDING..];
        Self::put(tail, 160, 8); // encoded mode word length
        Self::put(tail, 172, 1); // available mode count
        Self::put(tail, 300, rates.len() as u32); // matches descriptor 4
        Self::put(tail, 304, 1); // one rate record per available mode
                                 // CADisplayMode's width/height are fourteen bits each. The
                                 // fixed-rate SDR mode stores hertz in units of 1/256 Hz.
        let mode = 0x1080_0000_0000_0000_u64
            | u64::from(width)
            | (u64::from(height) << 14)
            | (u64::from(hz) << 37);
        for offset in [180, 188] {
            tail[offset..offset + 8].copy_from_slice(&mode.to_le_bytes());
        }
        // Screen bounds and the native scanout bounds are both in pixels.
        for offset in [216, 232] {
            Self::put(tail, offset, width);
            Self::put(tail, offset + 4, height);
        }
        for offset in [264, 268] {
            Self::put(tail, offset, process.display_scale.to_bits());
        }
        Self::put(tail, 280, process.display_scale.round() as u32);
        let interval = (1.0 / f64::from(hz)).to_le_bytes();
        for offset in [340, 348, 356] {
            tail[offset..offset + 8].copy_from_slice(&interval);
        }
        let line_time = (1.0 / (f64::from(height) * f64::from(hz))) as f32;
        rates[12..16].copy_from_slice(&line_time.to_le_bytes());
        let fixed_rate = hz << 16;
        rates[16..20].copy_from_slice(&fixed_rate.to_le_bytes());
        Some((reply.len(), mode.to_le_bytes(), rates))
    }

    fn log_async_request(process: &Process, id: u32, size: usize) {
        let Some(console) = process.console else {
            return;
        };
        let mut storage = [0u8; 160];
        let mut output = std::io::Cursor::new(&mut storage[..]);
        if writeln!(
            output,
            "CoreAnimation async Mach: id=0x{id:x} size={size}"
        )
        .is_err()
        {
            return;
        }
        let length = output.position() as usize;
        unsafe {
            console(process.host_context, 2, storage.as_ptr(), length);
        }
    }
}

impl SystemService for CoreAnimationRenderService {
    fn name(&self) -> &'static str {
        "com.apple.coreanimation.render-server"
    }

    fn bootstrap_port(&self, process: &Process) -> Option<u32> {
        let existing = self.port.load(Ordering::Acquire);
        if existing != 0 && process.ports.has_receive(existing) {
            return Some(existing);
        }
        let candidate = process.ports.construct(0x10).ok()?;
        match self
            .port
            .compare_exchange(0, candidate, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => Some(candidate),
            Err(existing) => {
                process.ports.discard_unpublished(candidate);
                (existing != 0 && process.ports.has_receive(existing)).then_some(existing)
            }
        }
    }

    fn mach_diagnostics(&self, message_id: u32) -> [u64; 3] {
        if message_id == CAS_GET_DISPLAY_INFO {
            [
                u64::from(self.display_info_requests.load(Ordering::Acquire)),
                u64::from(self.display_info_replies.load(Ordering::Acquire)),
                u64::from(self.display_info_queued.load(Ordering::Acquire)),
            ]
        } else {
            [0; 3]
        }
    }

    fn mach_reply_queued(&self, message_id: u32) {
        if message_id == CAS_GET_DISPLAY_INFO {
            self.display_info_queued.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn handle_mach(
        &self,
        request: &[u8],
        remote_dest: u32,
        process: &Process,
        reply_buf: &mut [u8],
    ) -> Option<MachServiceResult> {
        let port = self.port.load(Ordering::Acquire);
        if port == 0
            || port != remote_dest
            || request.len() < 24
            || reply_buf.len() < CAS_DISPLAY_REPLY_SIZE
        {
            return None;
        }
        let id = Self::word(request, 20)?;
        let reply_port = Self::word(request, 12)?;
        if id == CAS_GET_DISPLAY_INFO {
            self.display_info_requests.fetch_add(1, Ordering::AcqRel);
        }
        if reply_port == 0 {
            Self::log_async_request(process, id, request.len());
            // Transport acceptance only: no render success and no reply message.
            return Some(MachServiceResult::Accepted);
        }

        let bits = Self::word(request, 0)?;
        let reply_bits = match (bits >> 8) & 0xff {
            18 | 21 => 18 << 8, // MOVE_SEND_ONCE or MAKE_SEND_ONCE delivers PORT_SEND_ONCE
            _ => 17 << 8,
        };

        let status = if id == CAS_REGISTER_CLIENT {
            if reply_buf.len() >= CAS_REGISTER_CLIENT_REPLY_SIZE {
                reply_buf[..CAS_REGISTER_CLIENT_REPLY_SIZE].fill(0);
                let server_port = self.port.load(Ordering::Acquire);
                let aux_port = process.ports.construct(0x10).unwrap_or(server_port);
                if server_port != 0 {
                    process.ports.acquire_send(server_port);
                }
                let context_id = alloc_global_context_id();
                Self::put(reply_buf, 0, 0x8000_0000 | reply_bits);
                Self::put(reply_buf, 4, CAS_REGISTER_CLIENT_REPLY_SIZE as u32);
                Self::put(reply_buf, 8, 0);
                Self::put(reply_buf, 12, reply_port);
                Self::put(reply_buf, 20, id.wrapping_add(100));
                Self::put(reply_buf, 24, 2); // 2 port descriptors
                // Descriptor 0: server_port (MOVE_SEND = 17, PORT_DESCRIPTOR = 0)
                Self::put(reply_buf, 28, server_port);
                reply_buf[38] = PortDisposition::MoveSend.raw() as u8;
                reply_buf[39] = MachMsgDescriptorType::Port.raw() as u8;
                // Descriptor 1: client/aux port (MOVE_SEND = 17, PORT_DESCRIPTOR = 0)
                Self::put(reply_buf, 40, aux_port);
                reply_buf[50] = PortDisposition::MoveSend.raw() as u8;
                reply_buf[51] = MachMsgDescriptorType::Port.raw() as u8;
                // NDR + context_id + flags + options_len(0) + server_flags(0)
                reply_buf[52..60].copy_from_slice(&NDR);
                Self::put(reply_buf, 60, context_id);
                Self::put(reply_buf, 64, 0);
                Self::put(reply_buf, 72, 0);
                Self::put(reply_buf, 76, 0);
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "VPM CARenderServer RegisterClient: pid={} contextId=0x{:x}",
                        process.pid, context_id
                    ),
                );
                return Some(MachServiceResult::Reply(CAS_REGISTER_CLIENT_REPLY_SIZE));
            }
            KernReturn::Failure.code() as i32
        } else if id == CAS_GET_DISPLAYS
            || (id == CAS_GET_DISPLAY_INFO
                && bits & 0x8000_0000 == 0
                && request.len() == 36
                && Self::word(request, 32) == Some(0))
        {
            if bits & 0x8000_0000 == 0 && request.len() == 36 {
                if Self::word(request, 32)? == 0 {
                    // QuartzCore decodes a CF property list after receiving the
                    // OOL bytes. The display id is local to this render service.
                    let displays = if process.display_width != 0 && process.display_height != 0 {
                        DISPLAY_LIST
                    } else {
                        EMPTY_DISPLAY_LIST
                    };
                    reply_buf[..CAS_DISPLAY_REPLY_SIZE].fill(0);
                    Self::put(reply_buf, 0, 0x8000_0000 | reply_bits);
                    Self::put(reply_buf, 4, CAS_DISPLAY_REPLY_SIZE as u32);
                    Self::put(reply_buf, 12, reply_port);
                    Self::put(reply_buf, 20, id.wrapping_add(100));
                    Self::put(reply_buf, 24, 1);
                    reply_buf[36] = 1; // deallocate
                    reply_buf[37] = 1; // MACH_MSG_VIRTUAL_COPY
                    reply_buf[39] = MachMsgDescriptorType::Ool.raw() as u8;
                    Self::put(reply_buf, 40, displays.len() as u32);
                    reply_buf[44..52].copy_from_slice(&NDR);
                    Self::put(reply_buf, 52, displays.len() as u32);
                    return Some(MachServiceResult::ReplyWithOutOfLine(
                        CAS_DISPLAY_REPLY_SIZE,
                        MachOutOfLine::one(28, MachOutOfLineData::Static(displays)),
                    ));
                }
                KernReturn::Failure.code() as i32
            } else {
                MigReturn::BadArguments.as_i32()
            }
        } else if id == CAS_GET_DISPLAY_INFO || id == CAS_GET_DISPLAY_INFO + 1 {
            if bits & 0x8000_0000 != 0 || request.len() != 36 {
                MigReturn::BadArguments.as_i32()
            } else {
                let display_id = Self::word(request, 32)?;
                if display_id == MAIN_DISPLAY_ID {
                    if let Some((length, mode, rates)) =
                        Self::display_info(reply_buf, process, reply_bits)
                    {
                        Self::put(reply_buf, 12, reply_port);
                        Self::put(reply_buf, 20, id.wrapping_add(100));
                        self.display_info_replies.fetch_add(1, Ordering::AcqRel);
                        crate::darwin::xpc::console_line(process, format_args!(
                            "CoreAnimation DisplayInfo id={display_id} {}x{} scale={} hz={} size={length}",
                            process.display_width, process.display_height, process.display_scale,
                            process.display_refresh_hz,
                        ));
                        return Some(MachServiceResult::ReplyWithOutOfLine(
                            length,
                            MachOutOfLine::two(
                                MachOutOfLineSegment {
                                    descriptor_address_offset: 28,
                                    data: MachOutOfLineData::Word(mode),
                                },
                                MachOutOfLineSegment {
                                    descriptor_address_offset: 76,
                                    data: MachOutOfLineData::Bytes24(rates),
                                },
                            ),
                        ));
                    }
                }
                KernReturn::Failure.code() as i32
            }
        } else if id == CAS_GET_DISPLAY_INFO + 2 {
            // Standalone QuartzCore probe (id=0x9d2a) expects KERN_SUCCESS.
            0
        } else {
            MigReturn::BadId.as_i32()
        };
        if let Some(console) = process.console {
            let mut storage = [0u8; 112];
            let mut output = std::io::Cursor::new(&mut storage[..]);
            if writeln!(
                output,
                "CoreAnimation sync Mach: id=0x{id:x} size={} status={status}",
                request.len()
            )
            .is_ok()
            {
                let length = output.position() as usize;
                unsafe {
                    console(process.host_context, 2, storage.as_ptr(), length);
                }
            }
        }
        reply_buf[..36].fill(0);
        Self::put(reply_buf, 0, reply_bits);
        Self::put(reply_buf, 4, 36);
        Self::put(reply_buf, 12, reply_port);
        Self::put(reply_buf, 20, id.wrapping_add(100));
        reply_buf[24..32].copy_from_slice(&NDR);
        Self::put(reply_buf, 32, status as u32);
        Some(MachServiceResult::Reply(36))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_cas_request(id: u32, word32: u32) -> [u8; 36] {
        let mut req = [0u8; 36];
        req[0..4].copy_from_slice(&0x1513u32.to_le_bytes());
        req[4..8].copy_from_slice(&36u32.to_le_bytes());
        req[20..24].copy_from_slice(&id.to_le_bytes());
        req[32..36].copy_from_slice(&word32.to_le_bytes());
        req
    }

    #[test]
    fn cas_get_display_info_handles_zero_main_plus1_and_plus2() {
        let svc = CoreAnimationRenderService::default();
        let mut process = Process::new(1, 0, 1);
        process.display_width = 1260;
        process.display_height = 2720;
        process.display_scale = 3.25;
        process.display_refresh_hz = 120;
        let mut reply = [0u8; 256];

        // CAS_GET_DISPLAY_INFO with id=0 returns the display list OOL.
        let req_list = build_cas_request(CAS_GET_DISPLAY_INFO, 0);
        match svc.handle_mach(&req_list, 0x1103, &process, &mut reply) {
            Some(MachServiceResult::ReplyWithOutOfLine(len, _)) => {
                assert_eq!(len, CAS_DISPLAY_REPLY_SIZE);
            }
            other => panic!("unexpected result for display list: {other:?}"),
        }

        // CAS_GET_DISPLAY_INFO and +1 with MAIN_DISPLAY_ID return display_info OOL.
        for msg_id in [CAS_GET_DISPLAY_INFO, CAS_GET_DISPLAY_INFO + 1] {
            let req_info = build_cas_request(msg_id, MAIN_DISPLAY_ID);
            match svc.handle_mach(&req_info, 0x1103, &process, &mut reply) {
                Some(MachServiceResult::ReplyWithOutOfLine(len, _)) => assert!(len > 36),
                other => panic!("unexpected result for 0x{msg_id:x}: {other:?}"),
            }
        }

        // CAS_GET_DISPLAY_INFO + 2 returns KERN_SUCCESS (0).
        let req_probe = build_cas_request(CAS_GET_DISPLAY_INFO + 2, 0);
        assert_eq!(
            svc.handle_mach(&req_probe, 0x1103, &process, &mut reply),
            Some(MachServiceResult::Reply(36))
        );
        assert_eq!(u32::from_le_bytes(reply[32..36].try_into().unwrap()), 0);
    }
}
