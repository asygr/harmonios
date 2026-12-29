//! Asynchronous IOSurface swap presentation queue and display helpers.

use super::*;

pub(super) fn accepting_user_client(cls: &str) -> bool {
    matches!(
        cls,
        "AppleMobileFileIntegrity"
            | "IOKitDiagnostics"
            | "AppleSEPManager"
            | "AppleKeyStore"
            | "AppleCredentialManager"
            | "IOPMrootDomain"
            | "IOMobileFramebufferShim"
            | "IOHIDSystem"
            | "IONetworkStack"
            | "AppleARMBacklight"
            | "IOAudioEngine"
            | "IOAudioEngineInput"
            | "IOAudio2Device"
            | "AppleHDA"
            | "IOBluetoothHCIController"
            | "AppleBluetoothModule"
    )
}

pub(super) fn handle_home_button_method(
    process: &Process,
    connect_port: u32,
    selector: u32,
    scalars: &[u64],
    inband: &[u8],
) -> i32 {
    const HOME_REPORT_DESC: [u8; 25] = [
        0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01, 0x09, 0x40, 0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95,
        0x01, 0x81, 0x02, 0x75, 0x07, 0x95, 0x01, 0x81, 0x01, 0xc0,
    ];
    match selector {
        0 => {
            let Ok(props) = parse_os_prop(inband) else {
                return K_IO_RETURN_BAD_ARGUMENT;
            };
            let Some(OsValue::Data(desc)) = props.get("ReportDescriptor") else {
                return K_IO_RETURN_UNSUPPORTED;
            };
            if desc.as_slice() != HOME_REPORT_DESC {
                return K_IO_RETURN_UNSUPPORTED;
            }
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Connect { home_button, .. }) =
                map.get_mut(&(process.pid, connect_port))
            {
                *home_button = true;
            }
            0
        }
        1 => {
            let mut map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(IoHandle::Connect { home_button, .. }) =
                map.get_mut(&(process.pid, connect_port))
            {
                *home_button = false;
            }
            0
        }
        2 => {
            let is_hb = {
                let map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    map.get(&(process.pid, connect_port)),
                    Some(IoHandle::Connect {
                        home_button: true,
                        ..
                    })
                )
            };
            if !is_hb {
                return K_IO_RETURN_NO_DEVICE;
            }
            if inband.len() != 1 || scalars.len() != 1 {
                return K_IO_RETURN_BAD_ARGUMENT;
            }
            inject_hid_button(
                USAGE_PAGE_CONSUMER,
                0x40,
                (inband[0] & 1) != 0,
                scalars[0],
            );
            0
        }
        4 => {
            let is_hb = {
                let map = handles_lock().lock().unwrap_or_else(|e| e.into_inner());
                matches!(
                    map.get(&(process.pid, connect_port)),
                    Some(IoHandle::Connect {
                        home_button: true,
                        ..
                    })
                )
            };
            if is_hb {
                0
            } else {
                K_IO_RETURN_NO_DEVICE
            }
        }
        _ => K_IO_RETURN_UNSUPPORTED,
    }
}

pub(super) fn boost_thread_qos_interactive() {
    #[cfg(target_os = "linux")]
    {
        extern "C" {
            fn dlopen(filename: *const std::ffi::c_char, flags: std::ffi::c_int) -> *mut std::ffi::c_void;
            fn dlsym(handle: *mut std::ffi::c_void, symbol: *const std::ffi::c_char) -> *mut std::ffi::c_void;
        }
        thread_local! {
            static BOOSTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        }
        BOOSTED.with(|b| {
            if b.get() {
                return;
            }
            b.set(true);
            type SetQosFn = unsafe extern "C" fn(i32) -> i32;
            static QOS_FN: OnceLock<Option<SetQosFn>> = OnceLock::new();
            let func = *QOS_FN.get_or_init(|| unsafe {
                let lib = dlopen(
                    b"libqos.so\0".as_ptr() as *const std::ffi::c_char,
                    2, // RTLD_NOW | RTLD_LOCAL
                );
                if lib.is_null() {
                    return None;
                }
                let sym = dlsym(
                    lib,
                    b"OH_QoS_SetThreadQoS\0".as_ptr() as *const std::ffi::c_char,
                );
                if sym.is_null() {
                    None
                } else {
                    Some(std::mem::transmute::<*mut std::ffi::c_void, SetQosFn>(sym))
                }
            });
            if let Some(set_qos) = func {
                unsafe {
                    let _ = set_qos(5); // QOS_USER_INTERACTIVE
                }
            }
        });
    }
}

pub(super) struct PendingAsyncSwap {
    pub(super) swap_id: u32,
    pub(super) display: u8,
    pub(super) rotation_deg: u16,
    pub(super) layers: [u32; 4],
    pub(super) waits: Vec<(u64, u64)>,
    pub(super) signals: Vec<(u64, u64)>,
    pub(super) panel_w: u32,
    pub(super) panel_h: u32,
}

#[inline]
pub(super) fn is_active_duo_display(display: u8) -> bool {
    if !crate::darwin::sysctl::is_iphone_duo() {
        return true;
    }
    display == 0
}

pub(super) static ASYNC_SWAP_QUEUE: OnceLock<(Mutex<std::collections::VecDeque<PendingAsyncSwap>>, Condvar)> = OnceLock::new();

pub(super) fn enqueue_async_swap(swap: PendingAsyncSwap) {
    let pair = ASYNC_SWAP_QUEUE.get_or_init(|| {
        let q = (
            Mutex::new(std::collections::VecDeque::<PendingAsyncSwap>::with_capacity(4)),
            Condvar::new(),
        );
        let _ = std::thread::Builder::new()
            .name("hm-swap-worker".to_string())
            .spawn(|| {
                boost_thread_qos_interactive();
                let (lock, cv) = ASYNC_SWAP_QUEUE.get().expect("swap queue initialized");
                loop {
                    let item = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while guard.is_empty() {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        let popped = guard.pop_front().unwrap();
                        cv.notify_all();
                        popped
                    };
                    // On the unified FIFO Vulkan queue (`SHARED_QUEUE`), `OhosSwapchain`
                    // encodes a GPU-side copy(target -> staging[slot]) strictly ordered
                    // after `backboardd`'s render CB before returning, so CPU-waiting in
                    // `wait_shared_event` creates an unnecessary GPU->CPU->GPU pipeline
                    // bubble. Only wait on CPU when using the legacy CPU fallback path.
                    if PRESENT_GPU_CALLBACK.load(Ordering::Acquire) == 0 {
                        for (ev_id, wait_val) in &item.waits {
                            let _ = wait_shared_event(*ev_id, *wait_val, 1000);
                        }
                    }
                    record_duo_panel_surface(item.display, &item.layers);
                    if is_active_duo_display(item.display) {
                        #[cfg(all(feature = "metal-renderer", not(windows)))]
                        crate::ohos_swapchain::set_source_rotation_deg(u32::from(item.rotation_deg));
                        present_iosurface_layers(
                            None,
                            item.swap_id,
                            &item.layers,
                            item.panel_w,
                            item.panel_h,
                        );
                    }
                    for (ev_id, sig_val) in &item.signals {
                        let _ = signal_shared_event(*ev_id, *sig_val);
                    }
                }
            });
        q
    });
    let (lock, cv) = pair;
    let mut dropped_signals: Vec<(u64, u64)> = Vec::new();
    {
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Apply brief backpressure when `hm-swap-worker` is still submitting an
        // earlier frame so `backboardd` does not pile dozens of unpresented
        // 25-pass render CBs onto the single FIFO Vulkan queue (which starved
        // `sync_cmd.wait_until_scheduled()` up to 12.4 ms and wasted ~46% GPU
        // bandwidth on frames popped & discarded here during folder open).
        if !guard.is_empty() {
            let (g, _) = cv
                .wait_timeout_while(guard, std::time::Duration::from_millis(8), |q| {
                    !q.is_empty()
                })
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
        }
        while guard.len() >= 2 {
            if let Some(old) = guard.pop_front() {
                dropped_signals.extend(old.signals);
            }
        }
        guard.push_back(swap);
        cv.notify_one();
    }
    for (ev_id, sig_val) in dropped_signals {
        let _ = signal_shared_event(ev_id, sig_val);
    }
}

pub(super) fn present_iosurface_layers(
    process: Option<&Process>,
    swap_id: u32,
    layers: &[u32],
    panel_w: u32,
    panel_h: u32,
) {
    let Some(mode) = decide_scanout_mode(
        layers,
        SYSTEM_OVERLAY_COUNT.load(Ordering::Acquire),
        panel_w,
        panel_h,
    ) else {
        return;
    };

    let base_surface_id = match mode {
        ScanoutMode::DirectScanout { surface_id } => surface_id,
        ScanoutMode::GpuComposite {
            base_surface_id, ..
        } => base_surface_id,
        ScanoutMode::LegacyCpuFallback { surface_id } => surface_id,
    };
    FRONT_SURFACE_ID.store(base_surface_id, Ordering::Release);

    static SCANOUT_MODE_LOGS: AtomicU32 = AtomicU32::new(0);
    static LAST_SCANOUT_MODE_KIND: AtomicU32 = AtomicU32::new(0);
    let mode_kind = match mode {
        ScanoutMode::DirectScanout { .. } => 1,
        ScanoutMode::GpuComposite { .. } => 2,
        ScanoutMode::LegacyCpuFallback { .. } => 3,
    };
    let prev_kind = LAST_SCANOUT_MODE_KIND.swap(mode_kind, Ordering::AcqRel);
    if prev_kind != mode_kind || SCANOUT_MODE_LOGS.fetch_add(1, Ordering::Relaxed) < 8 {
        let tag = match mode {
            ScanoutMode::DirectScanout { .. } => "DirectScanout",
            ScanoutMode::GpuComposite { .. } => "GpuComposite",
            ScanoutMode::LegacyCpuFallback { .. } => "LegacyCpuFallback",
        };
        if let Some(proc_ref) = process {
            crate::darwin::xpc::console_line(
                proc_ref,
                format_args!(
                    "SimFB ScanoutMode: swap={swap_id} mode={tag} base_sid={base_surface_id} layers={layers:?} gpu_cb={}",
                    PRESENT_GPU_CALLBACK.load(Ordering::Relaxed) != 0
                ),
            );
        }
    }

    let direct_scanout = matches!(mode, ScanoutMode::DirectScanout { .. });
    if try_present_projected_surface(swap_id, base_surface_id, direct_scanout) {
        return;
    }

    // Zero-copy Vulkan GPU path first (Direct-Scanout bypass or GPU multi-layer composite).
    let raw_gpu_cb = PRESENT_GPU_CALLBACK.load(Ordering::Acquire);
    if raw_gpu_cb != 0 {
        let gpu_cb: PresentGpuSurfaceCallback = unsafe { std::mem::transmute(raw_gpu_cb) };
        match mode {
            ScanoutMode::DirectScanout { surface_id } => {
                if gpu_cb(swap_id, surface_id, std::ptr::null(), 0, true) {
                    return;
                }
            }
            ScanoutMode::GpuComposite {
                base_surface_id,
                overlay_surface_ids,
                overlay_count,
            } => {
                let ptr = if overlay_count > 0 {
                    overlay_surface_ids.as_ptr()
                } else {
                    std::ptr::null()
                };
                if gpu_cb(swap_id, base_surface_id, ptr, overlay_count, false) {
                    return;
                }
            }
            ScanoutMode::LegacyCpuFallback { .. } => {}
        }
    }

    present_iosurface_swap(swap_id, base_surface_id);
}

pub(super) fn present_iosurface_swap(swap_id: u32, surface_id: u32) {
    if surface_id == 0 {
        return;
    }
    FRONT_SURFACE_ID.store(surface_id, Ordering::Release);
    let raw_cb = PRESENT_CALLBACK.load(Ordering::Acquire);
    if raw_cb == 0 {
        return;
    }
    let cb: PresentSurfaceCallback = unsafe { std::mem::transmute(raw_cb) };
    let _ = crate::iosurface::table().with_surface_pixels(surface_id, |props, pixels| {
        #[cfg(all(feature = "metal-renderer", not(windows)))]
        crate::ohos_swapchain::record_source_orientation(props.width > props.height);
        cb(
            swap_id,
            surface_id,
            props.width as u32,
            props.height as u32,
            props.bytes_per_row as u32,
            props.pixel_format,
            pixels.as_ptr(),
            pixels.len(),
        );
    });
}

