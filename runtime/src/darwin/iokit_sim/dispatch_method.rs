//! `io_connect_method` / `io_connect_async_method` (MIG 2865/2866/2872)
//! external method dispatch for IOSurface, IOMobileFramebuffer, IOHID,
//! AppleKeyStore, AppleCredentialManager, AppleARMBacklight, and audio/BT.

use super::*;

pub(super) fn serve_connect_method(
    process: &Process,
    handle: IoHandle,
    rq: &ParsedMigRequest<'_>,
    mut rd: InlineReader<'_>,
    mut out: ReplySpec,
) -> Option<ReplySpec> {
    // io_connect_method, io_connect_async_method, io_connect_method_var_output
    let IoHandle::Connect {
        node,
        connect_type,
        fast_path_addr,
        ..
    } = handle
    else {
        out.ret = K_IO_RETURN_BAD_ARGUMENT;
        return Some(out);
    };
    let is_async = rq.id == 2866;
    let is_var_output = rq.id == 2872;
    if is_async {
        let nref = rd.u32()?;
        for _ in 0..nref.min(8) {
            let _ = rd.u64()?;
        }
    }
    let selector = rd.u32()?;
    let scalars = rd.scalars()?;
    let mut inband = rd.inband()?;
    let ool_in = rd.u64()?;
    let ool_in_size = rd.u64()?;
    if ool_in != 0 && ool_in_size != 0 && ool_in_size <= (64 << 20) {
        let read_cb = process.copy_in?;
        let mut buf = vec![0u8; ool_in_size as usize];
        if unsafe {
            read_cb(
                process.host_context,
                ool_in,
                buf.as_mut_ptr(),
                buf.len(),
            )
        } != 0
        {
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            return Some(out);
        }
        inband = buf;
    }
    let mut inband_out = rd.u32()? as usize;
    let scalar_out = (rd.u32()? as usize).min(16);
    let (ool_out_addr, ool_out_cap) = if is_var_output {
        (0u64, 0u64)
    } else {
        (rd.u64()?, rd.u64()?)
    };

    let (cls, conforms_smc, conforms_hid_ev, primary_page, primary_usage, node_id, fb_panel) = {
        let reg = registry_lock().read().unwrap_or_else(|e| e.into_inner());
        let Some(n) = reg.nodes.get(node) else {
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            return Some(out);
        };
        let page = n
            .props
            .get("PrimaryUsagePage")
            .and_then(|v| v.integer())
            .unwrap_or(0) as u32;
        let usage = n
            .props
            .get("PrimaryUsage")
            .and_then(|v| v.integer())
            .unwrap_or(0) as u32;
        (
            n.cls.clone(),
            node_conforms(n, "AppleSMC"),
            node_conforms(n, "IOHIDEventService"),
            page,
            usage,
            n.id,
            reg.duo_panels.and_then(|ps| ps.into_iter().find(|p| p.node == node)),
        )
    };

    if !is_var_output && inband_out > 4096 {
        inband_out = 4096;
    }
    struct InbandReply {
        stack: [u8; 512],
        stack_len: usize,
        heap: Option<Vec<u8>>,
    }
    impl InbandReply {
        fn with_len(len: usize) -> Self {
            if len <= 512 {
                Self {
                    stack: [0u8; 512],
                    stack_len: len,
                    heap: None,
                }
            } else {
                Self {
                    stack: [0u8; 512],
                    stack_len: 0,
                    heap: Some(vec![0u8; len]),
                }
            }
        }
        fn clear(&mut self) {
            self.stack_len = 0;
            if let Some(v) = &mut self.heap {
                v.clear();
            }
        }
        fn resize(&mut self, len: usize, val: u8) {
            if let Some(v) = &mut self.heap {
                v.resize(len, val);
            } else if len <= 512 {
                if len > self.stack_len {
                    self.stack[self.stack_len..len].fill(val);
                }
                self.stack_len = len;
            } else {
                let mut v = Vec::with_capacity(len);
                v.extend_from_slice(&self.stack[..self.stack_len]);
                v.resize(len, val);
                self.stack_len = 0;
                self.heap = Some(v);
            }
        }
        fn truncate(&mut self, len: usize) {
            if let Some(v) = &mut self.heap {
                v.truncate(len);
            } else {
                self.stack_len = self.stack_len.min(len);
            }
        }
        fn set_from_vec(&mut self, data: Vec<u8>) {
            if data.len() <= 512 {
                self.stack[..data.len()].copy_from_slice(&data);
                self.stack_len = data.len();
                self.heap = None;
            } else {
                self.stack_len = 0;
                self.heap = Some(data);
            }
        }
        fn set_from_slice(&mut self, data: &[u8]) {
            if data.len() <= 512 {
                self.stack[..data.len()].copy_from_slice(data);
                self.stack_len = data.len();
                self.heap = None;
            } else {
                self.stack_len = 0;
                self.heap = Some(data.to_vec());
            }
        }
    }
    impl std::ops::Deref for InbandReply {
        type Target = [u8];
        fn deref(&self) -> &[u8] {
            match &self.heap {
                Some(v) => v,
                None => &self.stack[..self.stack_len],
            }
        }
    }
    impl std::ops::DerefMut for InbandReply {
        fn deref_mut(&mut self) -> &mut [u8] {
            match &mut self.heap {
                Some(v) => v,
                None => &mut self.stack[..self.stack_len],
            }
        }
    }
    let mut obytes = InbandReply::with_len(inband_out.min(4096));
    let mut oscal_buf = [0u64; 16];
    let oscal = &mut oscal_buf[..scalar_out];
    let mut ool_written = 0u64;
    let mut var_ool_reply: Option<Vec<u8>> = None;

    if cls == "IOHIDResource" {
        out.ret = if is_async {
            K_IO_RETURN_UNSUPPORTED
        } else {
            handle_home_button_method(process, rq.remote, selector, &scalars, &inband)
        };
        if out.ret != 0 {
            return Some(out);
        }
    } else if cls == "AppleAPFSContainer" && selector == 0 && inband_out == 4
        && crate::darwin::sysctl::tv_guest() == Some(TvGuest::HomeView)
    {
        let mut reg = registry_lock().write().unwrap_or_else(|e| e.into_inner());
        match create_homeview_volume(&mut reg, &inband) {
            Ok(index) => obytes[..4].copy_from_slice(&index.to_le_bytes()),
            Err(code) => {
                out.ret = code;
                return Some(out);
            }
        }
    } else if cls == "AppleAPFSContainer"
        && selector == 9
        && inband.len() >= 4
        && inband_out >= 2
    {
        let idx = u32::from_le_bytes(inband[0..4].try_into().unwrap()) as usize;
        const ROLES: [u16; 8] = [0x1, 0x40, 0x10, 0x8, 0xC0, 0x100, 0x140, 2];
        if idx >= ROLES.len() || (idx == 7 && crate::darwin::sysctl::tv_guest() != Some(TvGuest::HomeView)) {
            out.ret = K_IO_RETURN_NOT_FOUND;
            return Some(out);
        }
        obytes[0..2].copy_from_slice(&ROLES[idx].to_le_bytes());
    } else if connect_type == HID_FAST_PATH_CLIENT_TYPE {
        if selector > 2 {
            out.ret = K_IO_RETURN_UNSUPPORTED;
            return Some(out);
        }
        if selector == 2 && fast_path_addr != 0 {
            if let Some(write_cb) = process.copy_out {
                let now_ns = monotonic_now_ns();
                let latest = hid::device_motion::latest_event();
                unsafe {
                    if latest.0 != 0 && now_ns.saturating_sub(latest.0) < 250_000_000 {
                        let ev_bytes = latest.1.as_wire_bytes();
                        let _ = write_cb(
                            process.host_context,
                            fast_path_addr + 4,
                            ev_bytes.as_ptr(),
                            ev_bytes.len(),
                        );
                        let sz_bytes = (ev_bytes.len() as u32).to_le_bytes();
                        let _ = write_cb(
                            process.host_context,
                            fast_path_addr,
                            sz_bytes.as_ptr(),
                            4,
                        );
                    } else {
                        let zero = 0u32.to_le_bytes();
                        let _ = write_cb(
                            process.host_context,
                            fast_path_addr,
                            zero.as_ptr(),
                            4,
                        );
                    }
                }
            }
        }
    } else if (cls == "IOSurfaceRoot" || cls == "IOCoreSurfaceRoot") && is_async {
        // Async surface notifications accepted silently.
    } else if cls == "IOSurfaceRoot" || cls == "IOCoreSurfaceRoot" {
        let (r, ret_scalars, mut so) =
            crate::iosurface::table().method(process, selector, &scalars, &inband);
        if r != 0 {
            out.ret = r;
            return Some(out);
        }
        for (i, &val) in ret_scalars.iter().enumerate() {
            if i < oscal.len() {
                oscal[i] = val;
            }
        }
        if is_var_output && so.len() > 4096 {
            var_ool_reply = Some(so);
            inband_out = 0;
            obytes.clear();
        } else if ool_out_addr != 0 && ool_out_cap > 0 {
            if (so.len() as u64) > ool_out_cap {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            }
            if !so.is_empty() {
                let write_cb = process.copy_out?;
                if unsafe {
                    write_cb(process.host_context, ool_out_addr, so.as_ptr(), so.len())
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
            }
            ool_written = so.len() as u64;
            inband_out = 0;
            obytes.clear();
        } else {
            if so.len() > inband_out {
                so.truncate(inband_out);
            }
            const IOSURFACE_SEL_CREATE: u32 = 0;
            const IOSURFACE_SEL_LOOKUP_BY_ID: u32 = 4;
            const IOSURFACE_SEL_GET_LIMITS: u32 = 13;
            const IOSURFACE_SEL_LOOKUP_FROM_MACH_PORT: u32 = 34;
            if !so.is_empty()
                || matches!(
                    selector,
                    IOSURFACE_SEL_CREATE
                        | IOSURFACE_SEL_LOOKUP_BY_ID
                        | IOSURFACE_SEL_GET_LIMITS
                        | IOSURFACE_SEL_LOOKUP_FROM_MACH_PORT
                )
            {
                inband_out = so.len();
                obytes.set_from_vec(so);
            }
        }
    } else if cls == "IOMobileFramebufferShim" {
        static FB_LOG_COUNT: AtomicU32 = AtomicU32::new(0);
        if selector != 4
            && selector != 5
            && selector != 6
            && FB_LOG_COUNT.fetch_add(1, Ordering::Relaxed) < 32
        {
            crate::darwin::xpc::console_line(
                process,
                format_args!(
                    "SimFB method: pid={} sel={} in_s={} in_b={} out_s={} out_b={}",
                    process.pid,
                    selector,
                    scalars.len(),
                    inband.len(),
                    scalar_out,
                    inband_out
                ),
            );
        }
        let metrics = render_display_metrics();
        let (pw, ph) = fb_panel.map(|p| (p.width, p.height))
            .unwrap_or((metrics.render_width, metrics.render_height));
        let display = fb_panel.map(|p| p.index).unwrap_or(0);
        let rotation_deg = fb_panel.map(|p| p.rotation as u16).unwrap_or(0);
        let panel_on = if display == 1 { &INNER_PANEL_ON } else { &PANEL_ON };
        if fb_panel.is_some() && matches!(selector, 8 | 12 | 25) {
            crate::darwin::xpc::console_line(process, format_args!(
                "SimFB panel pid={} display={display} {pw}x{ph} selector={selector} input={:?}",
                process.pid, scalars.first()));
        }
        let ppi = metrics.effective_ppi;
        if selector == 8 && scalar_out >= 2 {
            oscal[0] = pw as u64;
            oscal[1] = ph as u64;
        } else if selector == 28 && scalar_out >= 1 {
            oscal[0] = ppi as u64;
        } else if selector == 29 && inband_out >= 8 {
            let w_mm = (pw as f32) * 25.4 / (ppi as f32);
            let h_mm = (ph as f32) * 25.4 / (ppi as f32);
            obytes[0..4].copy_from_slice(&w_mm.to_le_bytes());
            obytes[4..8].copy_from_slice(&h_mm.to_le_bytes());
        } else if selector == 12 && !scalars.is_empty() {
            panel_on.store(scalars[0] != 0, Ordering::Release);
        } else if selector == 18 && scalar_out >= 1 {
            oscal[0] = 1;
        } else if selector == 19 && scalar_out >= 1 {
            // Wait/query real 120Hz OH_NativeVSync timestamp (24 MHz Mach ticks).
            // Release guestGate across the VSync wait so backboardd's HID touch
            // thread is never blocked while CARenderServer waits for VSync.
            let (_, ts) = if let (Some(leave), Some(enter)) =
                (process.wait_leave, process.wait_enter)
            {
                unsafe { leave() };
                let r = wait_next_vsync(20);
                unsafe { enter() };
                r
            } else {
                wait_next_vsync(20)
            };
            let ts_ns = if ts != 0 { ts } else { monotonic_now_ns() };
            oscal[0] = crate::darwin::ns_to_mach_ticks(ts_ns);
            if scalar_out >= 2 {
                oscal[1] = crate::darwin::ns_to_mach_ticks(VSYNC_PERIOD_NS.load(Ordering::Acquire));
            }
        } else if selector == 20 && scalar_out >= 1 {
            oscal[0] = crate::darwin::ns_to_mach_ticks(VSYNC_PERIOD_NS.load(Ordering::Acquire));
        } else if selector == 25 && scalar_out >= 1 {
            oscal[0] = u64::from(panel_on.load(Ordering::Acquire));
        } else if selector == 4 && scalar_out >= 1 {
            let sid = SWAP_COUNTER
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            if sid <= 5 {
                crate::darwin::xpc::console_line(
                    process,
                    format_args!("SimFB SwapBegin: pid={} sid={sid}", process.pid),
                );
            }
            oscal[0] = sid as u64;
        } else if selector == 5 {
            static SWAP_END_LOGS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];
            if inband.len() >= 0xac {
                let mut base_off = 0x98 + tv_swap_delta(crate::darwin::sysctl::tv_guest(), inband.len());
                let mut swap_id =
                    u32::from_le_bytes(inband[base_off..base_off + 4].try_into().unwrap());
                let mut layers = [0u32; 4];
                for (idx, layer) in (1..=4usize).enumerate() {
                    let off = base_off + layer * 4;
                    layers[idx] =
                        u32::from_le_bytes(inband[off..off + 4].try_into().unwrap());
                }
                // iOS 27.3 (24C69) shifts IOMobileFramebuffer SwapEnd swap_id/layers
                // by +0x40 (from 0x98 to 0xd8) inside the 2096-byte struct.
                if base_off == 0x98 && swap_id == 0 && layers == [0; 4] && inband.len() >= 0xec {
                    let alt_off = 0xd8usize;
                    let alt_swap_id = u32::from_le_bytes(
                        inband[alt_off..alt_off + 4].try_into().unwrap(),
                    );
                    let mut alt_layers = [0u32; 4];
                    for (idx, layer) in (1..=4usize).enumerate() {
                        let off = alt_off + layer * 4;
                        alt_layers[idx] =
                            u32::from_le_bytes(inband[off..off + 4].try_into().unwrap());
                    }
                    if alt_swap_id != 0 || alt_layers != [0; 4] {
                        base_off = alt_off;
                        swap_id = alt_swap_id;
                        layers = alt_layers;
                    }
                }
                let (waits, signals) = parse_swap_end_events(process.pid, &inband);
                if SWAP_END_LOGS[display].fetch_add(1, Ordering::Relaxed) < 8 {
                    let mode_dbg = decide_scanout_mode(
                        &layers,
                        SYSTEM_OVERLAY_COUNT.load(Ordering::Acquire),
                        pw,
                        ph,
                    );
                    let mode_str = match mode_dbg {
                        Some(ScanoutMode::DirectScanout { surface_id }) => {
                            format!("Direct({surface_id})")
                        }
                        Some(ScanoutMode::GpuComposite {
                            base_surface_id,
                            overlay_count,
                            ..
                        }) => format!("GpuComp({base_surface_id}+{overlay_count})"),
                        Some(ScanoutMode::LegacyCpuFallback { surface_id }) => {
                            format!("CpuFallback({surface_id})")
                        }
                        None => "None".to_string(),
                    };
                    crate::darwin::xpc::console_line(
                        process,
                        format_args!(
                            "SimFB SwapEnd: pid={} display={display} swap={swap_id} off={base_off:#x} in_b={} layers={:?} mode={mode_str} waits={} signals={}",
                            process.pid,
                            inband.len(),
                            layers,
                            waits.len(),
                            signals.len(),
                        ),
                    );
                }
                boost_thread_qos_interactive();
                if PRESENT_GPU_CALLBACK.load(Ordering::Acquire) != 0 {
                    enqueue_async_swap(PendingAsyncSwap {
                        swap_id,
                        display: display as u8,
                        rotation_deg,
                        layers,
                        waits,
                        signals,
                        panel_w: pw,
                        panel_h: ph,
                    });
                } else {
                    for (ev_id, wait_val) in waits {
                        let _ = wait_shared_event(ev_id, wait_val, 1000);
                    }
                    if is_active_duo_display(display as u8) {
                        #[cfg(all(feature = "metal-renderer", not(windows)))]
                        crate::ohos_swapchain::set_source_rotation_deg(u32::from(rotation_deg));
                        present_iosurface_layers(Some(process), swap_id, &layers, pw, ph);
                    }
                    for (ev_id, sig_val) in signals {
                        let _ = signal_shared_event(ev_id, sig_val);
                    }
                }
            } else if SWAP_END_LOGS[display].fetch_add(1, Ordering::Relaxed) < 8 {
                crate::darwin::xpc::console_line(
                    process,
                    format_args!(
                        "SimFB SwapEnd short: pid={} in_b={} in_s={}",
                        process.pid,
                        inband.len(),
                        scalars.len()
                    ),
                );
            }
        }
    } else if cls == "AppleARMBacklight" {
        match selector {
            0 => {
                // Set display brightness via scalar (0..=0x10000 or f32 bits) or 4-byte f32 inband
                let norm = if !scalars.is_empty() {
                    let raw = scalars[0];
                    if raw <= 0x10000 {
                        (raw as f32 / 65536.0).clamp(0.0, 1.0)
                    } else {
                        let f = f32::from_bits(raw as u32);
                        if f.is_finite() {
                            f.clamp(0.0, 1.0)
                        } else {
                            0.5
                        }
                    }
                } else if inband.len() >= 4 {
                    let f = f32::from_le_bytes(inband[..4].try_into().unwrap());
                    if f.is_finite() {
                        f.clamp(0.0, 1.0)
                    } else {
                        0.5
                    }
                } else {
                    display_brightness()
                };
                set_display_brightness(norm, true);
            }
            1 => {
                // Get display brightness
                let b = display_brightness();
                if scalar_out >= 1 {
                    oscal[0] = (b * 65536.0).round() as u64;
                }
                if scalar_out >= 2 {
                    oscal[1] = u64::from(b.to_bits());
                }
            }
            _ => {}
        }
    } else if matches!(
        cls.as_str(),
        "IOAudioEngine" | "IOAudioEngineInput" | "IOAudio2Device" | "AppleHDA"
    ) {
        let is_input = cls == "IOAudioEngineInput";
        match selector {
            0 => {
                // Start audio output or microphone input
                let rate = scalars.first().copied().unwrap_or(48_000) as u32;
                let ch = scalars
                    .get(1)
                    .copied()
                    .unwrap_or(if is_input { 1 } else { 2 })
                    as u32;
                let ret = if is_input {
                    audio_input_control(true, rate, ch)
                } else {
                    audio_output_control(true, rate, ch)
                };
                if ret != 0 {
                    out.ret = ret;
                    return Some(out);
                }
            }
            1 => {
                // Stop audio output or microphone input
                let rate = crate::darwin::devices::audio::sample_rate();
                let ch = if is_input {
                    crate::darwin::devices::audio::input_channels()
                } else {
                    crate::darwin::devices::audio::output_channels()
                };
                let _ = if is_input {
                    audio_input_control(false, rate, ch)
                } else {
                    audio_output_control(false, rate, ch)
                };
            }
            2 => {
                // Write PCM S16LE output samples
                let rate = scalars
                    .first()
                    .copied()
                    .unwrap_or(u64::from(crate::darwin::devices::audio::sample_rate()))
                    as u32;
                let ch = scalars
                    .get(1)
                    .copied()
                    .unwrap_or(u64::from(crate::darwin::devices::audio::output_channels()))
                    as u32;
                let written = audio_output_write(&inband, rate, ch);
                if written < 0 {
                    out.ret = written;
                    return Some(out);
                }
                if scalar_out >= 1 {
                    oscal[0] = written as u64;
                }
            }
            3 => {
                // Read captured microphone PCM S16LE samples
                if !is_mic_permission_granted() {
                    out.ret = K_IO_RETURN_NOT_PERMITTED;
                    return Some(out);
                }
                if ool_out_addr != 0 && ool_out_cap > 0 {
                    let cap = (ool_out_cap as usize).min(65536);
                    let mut buf = vec![0u8; cap];
                    let n = audio_input_read(&mut buf);
                    if n < 0 {
                        out.ret = n;
                        return Some(out);
                    }
                    let n_usize = (n as usize).min(cap);
                    if n_usize > 0 {
                        let write_cb = process.copy_out?;
                        if unsafe {
                            write_cb(
                                process.host_context,
                                ool_out_addr,
                                buf.as_ptr(),
                                n_usize,
                            )
                        } != 0
                        {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                    }
                    ool_written = n_usize as u64;
                    inband_out = 0;
                    obytes.clear();
                    if scalar_out >= 1 {
                        oscal[0] = ool_written;
                    }
                } else {
                    let n = audio_input_read(&mut obytes);
                    if n < 0 {
                        out.ret = n;
                        return Some(out);
                    }
                    inband_out = (n as usize).min(obytes.len());
                    if scalar_out >= 1 {
                        oscal[0] = inband_out as u64;
                    }
                }
            }
            4 => {
                // Set/get output volume
                if let Some(&raw) = scalars.first() {
                    let vol = if raw <= 0x10000 {
                        (raw as f32 / 65536.0).clamp(0.0, 1.0)
                    } else {
                        f32::from_bits(raw as u32).clamp(0.0, 1.0)
                    };
                    set_audio_volume(vol);
                }
                if scalar_out >= 1 {
                    oscal[0] = (audio_volume() * 65536.0).round() as u64;
                }
            }
            5 => {
                // Query audio engine status
                let running = if is_input {
                    crate::darwin::devices::audio::input_running()
                } else {
                    crate::darwin::devices::audio::output_running()
                };
                if scalar_out >= 1 {
                    oscal[0] = u64::from(running);
                }
                if scalar_out >= 2 {
                    oscal[1] = u64::from(crate::darwin::devices::audio::sample_rate());
                }
                if scalar_out >= 3 {
                    oscal[2] = u64::from(if is_input {
                        crate::darwin::devices::audio::input_channels()
                    } else {
                        crate::darwin::devices::audio::output_channels()
                    });
                }
                if scalar_out >= 4 {
                    oscal[3] = u64::from(is_mic_permission_granted());
                }
            }
            _ => {}
        }
    } else if cls == "IOBluetoothHCIController" || cls == "AppleBluetoothModule" {
        match selector {
            0 => {
                // Query CoreBluetooth CBManagerState & powered_on
                if scalar_out >= 1 {
                    oscal[0] = u64::from(bluetooth_state());
                }
                if scalar_out >= 2 {
                    oscal[1] = u64::from(bluetooth_powered_on());
                }
            }
            1 => {
                // Set Bluetooth power state
                let on = scalars.first().copied().unwrap_or(1) != 0;
                let st = if on {
                    CB_MANAGER_STATE_POWERED_ON
                } else {
                    CB_MANAGER_STATE_POWERED_OFF
                };
                set_bluetooth_state(st, on);
            }
            2 => {
                // Read local 6-byte Bluetooth MAC address
                if inband_out >= BT_LOCAL_MAC_ADDR.len() {
                    obytes[..BT_LOCAL_MAC_ADDR.len()].copy_from_slice(&BT_LOCAL_MAC_ADDR);
                    inband_out = BT_LOCAL_MAC_ADDR.len();
                }
            }
            3 => {
                // Toggle BLE/classic scan state
                let scanning = scalars.first().copied().unwrap_or(0) != 0;
                crate::darwin::devices::bluetooth::set_bluetooth_scanning(scanning);
                if scalar_out >= 1 {
                    oscal[0] = u64::from(scanning);
                }
            }
            _ => {}
        }
    } else if conforms_smc {
        const SMC_BLOCK: usize = 0xa8;
        const SMC_RESULT: usize = 0x28;
        const SMC_COMMAND: usize = 0x2a;
        const SMC_GET_KEY_FROM_INDEX: u8 = 8;
        const SMC_KEY_NOT_FOUND: u8 = 0x84;
        const SMC_KEY_INDEX_RANGE_ERROR: u8 = 0xb8;
        if selector > 2 {
            out.ret = K_IO_RETURN_UNSUPPORTED;
            return Some(out);
        }
        if selector == 2 {
            if inband.len() < SMC_BLOCK || inband_out < SMC_BLOCK {
                out.ret = K_IO_RETURN_BAD_ARGUMENT;
                return Some(out);
            }
            inband_out = SMC_BLOCK;
            obytes.resize(SMC_BLOCK, 0);
            obytes.copy_from_slice(&inband[..SMC_BLOCK]);
            obytes[SMC_RESULT] = if inband[SMC_COMMAND] == SMC_GET_KEY_FROM_INDEX {
                SMC_KEY_INDEX_RANGE_ERROR
            } else {
                SMC_KEY_NOT_FOUND
            };
        }
    } else if cls == "AppleKeyStore" && selector == 7 && scalar_out >= 1 {
        // `aks_get_lock_state`: no passcode (2) | unlocked since boot (4).
        oscal[0] = 2 | 4;
    } else if cls == "AppleKeyStore" && selector == 10 {
        // `aks_wrap_key(handle, class, [flags]; inband=key) -> wrapped key, class`
        // RFC 3394 AES-256-KW / RFC 5649 AES-256-KWP bound to (handle, class).
        let handle = scalars.first().copied().unwrap_or(0) as i32;
        let key_cls = scalars.get(1).copied().unwrap_or(0) as u32;
        match crate::darwin::aks::wrap_key(handle, key_cls, &inband) {
            Ok(wrapped) => {
                if inband_out < wrapped.len() {
                    out.ret = K_IO_RETURN_NO_SPACE;
                    return Some(out);
                }
                inband_out = wrapped.len();
                obytes.set_from_slice(&wrapped);
                if scalar_out >= 1 {
                    oscal[0] = key_cls as u64;
                }
            }
            Err(code) => {
                out.ret = code;
                return Some(out);
            }
        }
    } else if cls == "AppleKeyStore" && selector == 11 {
        // `aks_unwrap_key(handle, class; inband=wrapped) -> key`
        let handle = scalars.first().copied().unwrap_or(0) as i32;
        let wanted_cls = scalars.get(1).copied().unwrap_or(0) as u32;
        match crate::darwin::aks::unwrap_key(handle, wanted_cls, &inband) {
            Ok(plain) => {
                if inband_out < plain.len() {
                    out.ret = K_IO_RETURN_NO_SPACE;
                    return Some(out);
                }
                inband_out = plain.len();
                obytes.set_from_slice(&plain);
            }
            Err(code) => {
                out.ret = code;
                return Some(out);
            }
        }
    } else if cls == "AppleKeyStore" && (selector == 17 || selector == 35) {
        // `aks_get_device_state` (17) / `aks_get_extended_device_state` (35):
        // DER SET of key/value SEQUENCEs with `sls` = 3 (no passcode / unlocked).
        const AKS_UNLOCKED_STATE: [u8; 12] = [
            0x31, 10, 0x30, 8, 0x0c, 3, b's', b'l', b's', 0x02, 1, 3,
        ];
        if scalars.len() != 1 || !inband.is_empty() || scalar_out != 0 {
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            return Some(out);
        }
        if inband_out < AKS_UNLOCKED_STATE.len() {
            out.ret = K_IO_RETURN_NO_SPACE;
            return Some(out);
        }
        inband_out = AKS_UNLOCKED_STATE.len();
        obytes.set_from_slice(&AKS_UNLOCKED_STATE);
    } else if cls == "AppleKeyStore" && selector == 43 {
        // `aks_ref_key_*` multiplexer (0x2b): scalar[0] = keybag handle,
        // inband = DER dict with operation "o", output = DER reply (usually 32 KiB OOL).
        if is_async {
            out.ret = K_IO_RETURN_UNSUPPORTED;
            return Some(out);
        }
        if scalars.len() != 1 || inband.is_empty() || scalar_out != 0 {
            out.ret = K_IO_RETURN_BAD_ARGUMENT;
            return Some(out);
        }
        let handle = scalars[0] as i32;
        match crate::darwin::aks::ref_key_method(handle, &inband) {
            Ok(resp) => {
                if ool_out_cap > 0 {
                    if ool_out_addr == 0 {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    if (resp.len() as u64) > ool_out_cap {
                        out.ret = K_IO_RETURN_NO_SPACE;
                        return Some(out);
                    }
                    if !resp.is_empty() {
                        let Some(write_cb) = process.copy_out else {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        };
                        if unsafe {
                            write_cb(process.host_context, ool_out_addr, resp.as_ptr(), resp.len())
                        } != 0
                        {
                            out.ret = K_IO_RETURN_BAD_ARGUMENT;
                            return Some(out);
                        }
                    }
                    ool_written = resp.len() as u64;
                    inband_out = 0;
                    obytes.clear();
                } else {
                    if inband_out < resp.len() {
                        out.ret = K_IO_RETURN_NO_SPACE;
                        return Some(out);
                    }
                    inband_out = resp.len();
                    obytes.set_from_slice(&resp);
                }
            }
            Err(code) => {
                out.ret = code;
                return Some(out);
            }
        }
    } else if cls == "AppleCredentialManager" {
        // ACMKernelControl's command dispatcher ('DRCS' magic at +0, cmd id at +4).
        if selector == 2 && scalar_out >= 1 {
            // updateLogLevelFromKext: log level 0.
            oscal[0] = 0;
            inband_out = 0;
            obytes.clear();
        } else if selector == 0 {
            match crate::darwin::acm::handle_drcs(&inband, inband_out) {
                Ok(resp) => {
                    inband_out = resp.len();
                    obytes.set_from_slice(&resp);
                }
                Err(code) => {
                    out.ret = code;
                    return Some(out);
                }
            }
        } else {
            out.ret = K_IO_RETURN_UNSUPPORTED;
            return Some(out);
        }
    } else if cls == "IOPMrootDomain" && selector == 17 && scalar_out >= 1 {
        // `kPMRequestIdleSleepRevert` -> 1 (system awake)
        oscal[0] = 1;
    } else if conforms_hid_ev {
        if selector == 2 {
            let hinge = hid::hinge::USAGE.matches(primary_page, primary_usage)
                && scalars.first().copied() == Some(u64::from(hid::hinge::EVENT_TYPE));
            let orientation = primary_page == USAGE_PAGE_SENSOR
                && primary_usage == USAGE_DEVICE_ORIENTATION
                && scalars.first().copied() == Some(10);
            if hinge || orientation {
                let ts = crate::darwin::ns_to_mach_ticks(monotonic_now_ns());
                let (hinge_pkt, orient_pkt);
                let raw = if hinge {
                    let angle = f64::from(DUO_HINGE_ANGLE_MILLIDEG.load(Ordering::Acquire)) / 1000.;
                    hinge_pkt = hid::hinge::sample(ts, node_id, angle, 0.);
                    hinge_pkt.as_wire_bytes()
                } else {
                    orient_pkt = hid::orientation::build_element(
                        ts, node_id, CURRENT_ORIENTATION.load(Ordering::Acquire),
                    );
                    orient_pkt.as_wire_bytes()
                };
                let elem_size = raw.len();
                if ool_out_addr != 0 && ool_out_cap > 0 {
                    if ool_out_cap < elem_size as u64 {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    let write_cb = process.copy_out?;
                    if unsafe {
                        write_cb(
                            process.host_context,
                            ool_out_addr,
                            raw.as_ptr(),
                            elem_size,
                        )
                    } != 0
                    {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    ool_written = elem_size as u64;
                    inband_out = 0;
                    obytes.clear();
                } else {
                    if inband_out < elem_size {
                        out.ret = K_IO_RETURN_BAD_ARGUMENT;
                        return Some(out);
                    }
                    inband_out = elem_size;
                    obytes.set_from_slice(raw);
                }
            } else {
            let elem_size = std::mem::size_of::<HidKeyboardElement>();
            let mut match_ev = HidKeyboardEventData::default();
            if inband.len() >= elem_size {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        inband.as_ptr().add(std::mem::size_of::<HidEventHeader>()),
                        (&mut match_ev as *mut HidKeyboardEventData).cast::<u8>(),
                        std::mem::size_of::<HidKeyboardEventData>(),
                    );
                }
            }
            if primary_page != USAGE_PAGE_TELEPHONY
                || primary_usage != USAGE_TELEPHONY_PHONE
                || scalars.first().copied() != Some(3)
                || match_ev.usage_page as u32 != USAGE_PAGE_TELEPHONY
                || match_ev.usage as u32 != USAGE_RINGER
            {
                out.ret = K_IO_RETURN_UNSUPPORTED;
                return Some(out);
            }
            let elem = HidKeyboardElement {
                h: HidEventHeader {
                    timestamp: crate::darwin::ns_to_mach_ticks(monotonic_now_ns()),
                    sender: node_id,
                    options: 1,
                    attribute_length: 0,
                    event_count: 1,
                },
                e: HidKeyboardEventData {
                    size: std::mem::size_of::<HidKeyboardEventData>() as u32,
                    event_type: 3,
                    options: 1,
                    depth: 0,
                    reserved: [0; 3],
                    usage_page: USAGE_PAGE_TELEPHONY as u16,
                    usage: USAGE_RINGER as u16,
                    down: u32::from(RINGER_ON.load(Ordering::Acquire)),
                    flags: 0,
                    press_count: 0,
                },
            };
            let raw = unsafe {
                std::slice::from_raw_parts(
                    (&elem as *const HidKeyboardElement).cast::<u8>(),
                    elem_size,
                )
            };
            if ool_out_addr != 0 && ool_out_cap > 0 {
                if ool_out_cap < elem_size as u64 {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                let write_cb = process.copy_out?;
                if unsafe {
                    write_cb(process.host_context, ool_out_addr, raw.as_ptr(), elem_size)
                } != 0
                {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                ool_written = elem_size as u64;
                inband_out = 0;
                obytes.clear();
            } else {
                if inband_out < elem_size {
                    out.ret = K_IO_RETURN_BAD_ARGUMENT;
                    return Some(out);
                }
                inband_out = elem_size;
                obytes.set_from_slice(raw);
            }
            }
        } else if selector > 1 {
            out.ret = K_IO_RETURN_UNSUPPORTED;
            return Some(out);
        }
    } else if !accepting_user_client(&cls) {
        out.ret = K_IO_RETURN_UNSUPPORTED;
        return Some(out);
    }

    if let Some(var_bytes) = var_ool_reply {
        let var_len = var_bytes.len() as u32;
        out.set_ool(var_bytes);
        out.push_inband(&[]);
        out.push_u32(var_len); // var_outputCnt
        out.push_u32(oscal.len() as u32);
        for &s in oscal.iter() {
            out.push_u64(s);
        }
    } else {
        obytes.truncate(inband_out);
        out.push_inband(&obytes);
        if is_var_output {
            out.set_ool(Vec::new());
            out.push_u32(0); // var_outputCnt
        }
        out.push_u32(oscal.len() as u32);
        for &s in oscal.iter() {
            out.push_u64(s);
        }
        if !is_var_output {
            out.push_u64(ool_written);
        }
    }
    Some(out)
}
