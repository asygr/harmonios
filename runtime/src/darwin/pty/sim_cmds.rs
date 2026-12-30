use super::parse_clap;
use super::shell::ShellState;
use super::IOS_TTY_SERVER_PORT;
use clap::{Parser, Subcommand};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

fn sim_send_touch(finger: u32, phase: u32, x: f32, y: f32) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_touch_c(
                finger: u32,
                phase: u32,
                norm_x: f32,
                norm_y: f32,
                time_ns: u64,
            );
        }
        unsafe {
            hm_ios_simulator_touch_c(finger, phase, x, y, 0);
        }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        crate::darwin::iokit_sim::inject_hid_touch(finger, phase, x, y, 0);
    }
}

fn sim_now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}

fn sim_normalize_coord(v: f32, max_px: u32) -> f32 {
    if v > 1.0 {
        (v / max_px.max(1) as f32).clamp(0.0, 1.0)
    } else {
        v.clamp(0.0, 1.0)
    }
}

fn sim_swipe(x1: f32, y1: f32, x2: f32, y2: f32, dur_ms: u64, hold_end_ms: u64) {
    let steps = (dur_ms / 8).clamp(4, 150);
    let step_ms = (dur_ms / steps).max(1);
    sim_send_touch(0, 0, x1, y1);
    for s in 1..steps {
        std::thread::sleep(std::time::Duration::from_millis(step_ms));
        let t = s as f32 / steps as f32;
        sim_send_touch(0, 1, x1 + (x2 - x1) * t, y1 + (y2 - y1) * t);
    }
    std::thread::sleep(std::time::Duration::from_millis(step_ms));
    sim_send_touch(0, 1, x2, y2);
    if hold_end_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(hold_end_ms));
    }
    sim_send_touch(0, 2, x2, y2);
}

fn sim_open_app_bundle(bundle_id: &str) -> bool {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_open_app_c(bundle_id: *const std::ffi::c_char) -> bool;
        }
        let Ok(cstr) = std::ffi::CString::new(bundle_id) else {
            return false;
        };
        unsafe { hm_ios_simulator_open_app_c(cstr.as_ptr()) }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        !bundle_id.is_empty()
    }
}

fn sim_set_location(lat: f64, lon: f64) {
    #[cfg(any(target_env = "ohos", target_os = "android"))]
    {
        extern "C" {
            fn hm_ios_simulator_set_host_location(
                latitude: f64,
                longitude: f64,
                altitude: f64,
                accuracy: f64,
                speed: f64,
                course: f64,
                timestamp_ms: i64,
                city: *const std::ffi::c_char,
                state: *const std::ffi::c_char,
                country: *const std::ffi::c_char,
                country_code: *const std::ffi::c_char,
                sub_locality: *const std::ffi::c_char,
                street: *const std::ffi::c_char,
                postal_code: *const std::ffi::c_char,
            );
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        unsafe {
            hm_ios_simulator_set_host_location(
                lat,
                lon,
                0.0,
                10.0,
                0.0,
                -1.0,
                ts_ms,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            );
        }
    }
    #[cfg(not(any(target_env = "ohos", target_os = "android")))]
    {
        let _ = (lat, lon);
    }
}

// ArkUI consumes the latest requested angle and drives its normal hinge animation.
// Keep geometry, touch mapping and the 3D shell on the same path as manual folds.
static PENDING_HINGE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

#[no_mangle]
pub extern "C" fn hm_sim_take_hinge_angle() -> i32 {
    PENDING_HINGE.swap(-1, std::sync::atomic::Ordering::AcqRel)
}

#[derive(Parser)]
#[command(
    name = "input",
    about = "Inject touch, gesture, key, and hinge events into the iOS simulator",
    disable_version_flag = true,
    subcommand_required = true,
    override_usage = "input <hinge 0..180 | tap x y | doubletap x y | longpress x y [ms] | swipe x1 y1 x2 y2 [ms] | drag x1 y1 x2 y2 [ms] | keyevent <key>>"
)]
struct InputCli {
    #[command(subcommand)]
    command: InputCmd,
}

#[derive(Subcommand)]
enum InputCmd {
    /// Set Duo hinge angle in degrees (0..180).
    Hinge {
        #[arg(allow_hyphen_values = true)]
        angle: Option<String>,
    },
    /// Tap at normalized (0..1) or pixel coordinates.
    Tap {
        #[arg(allow_hyphen_values = true)]
        x: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y: Option<String>,
    },
    /// Double-tap at normalized (0..1) or pixel coordinates.
    Doubletap {
        #[arg(allow_hyphen_values = true)]
        x: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y: Option<String>,
    },
    /// Long-press at normalized (0..1) or pixel coordinates.
    Longpress {
        #[arg(allow_hyphen_values = true)]
        x: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y: Option<String>,
        #[arg(allow_hyphen_values = true)]
        ms: Option<String>,
    },
    /// Swipe from (x1, y1) to (x2, y2).
    Swipe {
        #[arg(allow_hyphen_values = true)]
        x1: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y1: Option<String>,
        #[arg(allow_hyphen_values = true)]
        x2: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y2: Option<String>,
        #[arg(allow_hyphen_values = true)]
        ms: Option<String>,
    },
    /// Drag and drop from (x1, y1) to (x2, y2).
    #[command(alias = "draganddrop")]
    Drag {
        #[arg(allow_hyphen_values = true)]
        x1: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y1: Option<String>,
        #[arg(allow_hyphen_values = true)]
        x2: Option<String>,
        #[arg(allow_hyphen_values = true)]
        y2: Option<String>,
        #[arg(allow_hyphen_values = true)]
        ms: Option<String>,
    },
    /// Send a hardware button or system gesture keyevent.
    #[command(alias = "key")]
    Keyevent {
        #[arg(allow_hyphen_values = true)]
        key: Option<String>,
    },
    /// Hardware keyboard text injection (not yet supported).
    Text {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _text: Vec<String>,
    },
}

#[derive(Parser)]
#[command(
    about = "Open an iOS app by bundle ID, name, or URL",
    disable_version_flag = true,
    override_usage = "open [--list | -b <bundle-id> | -a <app-name> | --url <url> | <bundle-id|name|url>]"
)]
struct OpenCli {
    /// List installed apps.
    #[arg(short = 'l', long = "list")]
    list: bool,
    /// Open app by bundle identifier.
    #[arg(short = 'b')]
    bundle: Option<String>,
    /// Open app by display name.
    #[arg(short = 'a')]
    app: Option<String>,
    /// Open a URL scheme.
    #[arg(short = 'u', long = "url")]
    url: Option<String>,
    /// Bundle ID, app name, or URL.
    target: Option<String>,
}

#[derive(Parser)]
#[command(
    name = "simctl",
    about = "Control the Harmonios iOS simulator",
    disable_version_flag = true,
    subcommand_required = true,
    override_usage = "simctl <list|listapps|launch|terminate|spawn|openurl|get_app_container|status|location> ..."
)]
struct SimctlCli {
    #[command(subcommand)]
    command: SimctlCmd,
}

#[derive(Subcommand)]
enum SimctlCmd {
    /// List devices or installed apps.
    List {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// List installed apps.
    Listapps {
        #[arg(trailing_var_arg = true)]
        _args: Vec<String>,
    },
    /// Open a URL in the simulator.
    Openurl {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Print an app's bundle or data container path.
    #[command(name = "get_app_container")]
    GetAppContainer {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Spawn a guest executable directly.
    Spawn {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Launch an app by bundle ID or name.
    Launch {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Terminate a running app by bundle ID or name.
    Terminate {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// Print simulator status, display geometry, and memory info.
    Status,
    /// Set the simulated host location.
    Location {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

pub(super) fn cmd_input(args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<InputCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    let dm = crate::darwin::iokit_sim::render_display_metrics();
    let (w, h) = (dm.native_width, dm.native_height);

    match cli.command {
        InputCmd::Hinge { angle } => {
            let Some(deg) = angle
                .as_deref()
                .and_then(|s| s.parse::<i32>().ok())
                .filter(|angle| (0..=180).contains(angle))
            else {
                st.last_status = 1;
                return (true, "usage: input hinge <0..180>\n".into());
            };
            if !crate::darwin::sysctl::is_iphone_duo() {
                st.last_status = 1;
                return (true, "input hinge requires a Duo display\n".into());
            }
            PENDING_HINGE.store(deg, std::sync::atomic::Ordering::Release);
            (true, format!("hinge queued {deg} degrees\n"))
        }
        InputCmd::Tap { x, y } => {
            let (Some(x_s), Some(y_s)) = (x, y) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: input tap <x> <y> (normalized 0..1 or pixels)\n".to_string(),
                );
            };
            let x = x_s.parse::<f32>().unwrap_or(-1.0);
            let y = y_s.parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (
                    true,
                    "usage: input tap <x> <y> (normalized 0..1 or pixels)\n".to_string(),
                );
            }
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            let (mut h0, mut t0) = (0u32, 0u32);
            unsafe { crate::darwin::iokit_sim::hm_iokit_hid_queue_state(&mut h0, &mut t0) };
            sim_send_touch(0, 0, nx, ny);
            std::thread::sleep(std::time::Duration::from_millis(50));
            sim_send_touch(0, 2, nx, ny);
            let (mut h1, mut t1) = (0u32, 0u32);
            unsafe { crate::darwin::iokit_sim::hm_iokit_hid_queue_state(&mut h1, &mut t1) };
            (true, format!("tap ({nx:.3}, {ny:.3}) q=({h0},{t0})->({h1},{t1})\n"))
        }
        InputCmd::Doubletap { x, y } => {
            let (Some(x_s), Some(y_s)) = (x, y) else {
                st.last_status = 1;
                return (true, "usage: input doubletap <x> <y>\n".to_string());
            };
            let x = x_s.parse::<f32>().unwrap_or(-1.0);
            let y = y_s.parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (true, "usage: input doubletap <x> <y>\n".to_string());
            }
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            for i in 0..2 {
                sim_send_touch(0, 0, nx, ny);
                std::thread::sleep(std::time::Duration::from_millis(40));
                sim_send_touch(0, 2, nx, ny);
                if i == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(70));
                }
            }
            (true, format!("doubletap ({nx:.3}, {ny:.3})\n"))
        }
        InputCmd::Longpress { x, y, ms } => {
            let (Some(x_s), Some(y_s)) = (x, y) else {
                st.last_status = 1;
                return (true, "usage: input longpress <x> <y> [ms]\n".to_string());
            };
            let x = x_s.parse::<f32>().unwrap_or(-1.0);
            let y = y_s.parse::<f32>().unwrap_or(-1.0);
            if x < 0.0 || y < 0.0 {
                st.last_status = 1;
                return (true, "usage: input longpress <x> <y> [ms]\n".to_string());
            }
            let dur_ms = ms
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(600)
                .clamp(100, 5000);
            let nx = sim_normalize_coord(x, w);
            let ny = sim_normalize_coord(y, h);
            sim_send_touch(0, 0, nx, ny);
            std::thread::sleep(std::time::Duration::from_millis(dur_ms));
            sim_send_touch(0, 2, nx, ny);
            (true, format!("longpress ({nx:.3}, {ny:.3}) {dur_ms}ms\n"))
        }
        InputCmd::Swipe { x1, y1, x2, y2, ms } => {
            let (Some(x1_s), Some(y1_s), Some(x2_s), Some(y2_s)) = (x1, y1, x2, y2) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: input swipe <x1> <y1> <x2> <y2> [ms]\n".to_string(),
                );
            };
            let x1 = x1_s.parse::<f32>().unwrap_or(0.5);
            let y1 = y1_s.parse::<f32>().unwrap_or(0.5);
            let x2 = x2_s.parse::<f32>().unwrap_or(0.5);
            let y2 = y2_s.parse::<f32>().unwrap_or(0.5);
            let dur_ms = ms
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(200)
                .clamp(40, 2000);
            let (nx1, ny1, nx2, ny2) = (
                sim_normalize_coord(x1, w),
                sim_normalize_coord(y1, h),
                sim_normalize_coord(x2, w),
                sim_normalize_coord(y2, h),
            );
            sim_swipe(nx1, ny1, nx2, ny2, dur_ms, 0);
            (
                true,
                format!("swipe ({nx1:.3},{ny1:.3}) -> ({nx2:.3},{ny2:.3}) {dur_ms}ms\n"),
            )
        }
        InputCmd::Drag { x1, y1, x2, y2, ms } => {
            let (Some(x1_s), Some(y1_s), Some(x2_s), Some(y2_s)) = (x1, y1, x2, y2) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: input drag <x1> <y1> <x2> <y2> [ms]\n".to_string(),
                );
            };
            let x1 = x1_s.parse::<f32>().unwrap_or(0.5);
            let y1 = y1_s.parse::<f32>().unwrap_or(0.5);
            let x2 = x2_s.parse::<f32>().unwrap_or(0.5);
            let y2 = y2_s.parse::<f32>().unwrap_or(0.5);
            let dur_ms = ms
                .as_deref()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(500)
                .clamp(100, 3000);
            let (nx1, ny1, nx2, ny2) = (
                sim_normalize_coord(x1, w),
                sim_normalize_coord(y1, h),
                sim_normalize_coord(x2, w),
                sim_normalize_coord(y2, h),
            );
            sim_send_touch(0, 0, nx1, ny1);
            std::thread::sleep(std::time::Duration::from_millis(300));
            let steps = (dur_ms / 10).clamp(6, 150);
            let step_ms = (dur_ms / steps).max(1);
            for s in 1..=steps {
                std::thread::sleep(std::time::Duration::from_millis(step_ms));
                let t = s as f32 / steps as f32;
                sim_send_touch(0, 1, nx1 + (nx2 - nx1) * t, ny1 + (ny2 - ny1) * t);
            }
            sim_send_touch(0, 2, nx2, ny2);
            (
                true,
                format!("drag ({nx1:.3},{ny1:.3}) -> ({nx2:.3},{ny2:.3}) {dur_ms}ms\n"),
            )
        }
        InputCmd::Keyevent { key } => {
            let Some(raw_key) = key else {
                st.last_status = 1;
                return (true, "usage: input keyevent <key>\n".to_string());
            };
            let key = raw_key.to_ascii_lowercase();
            match key.as_str() {
                "home" | "keycode_home" | "3" => {
                    sim_swipe(0.5, 0.99, 0.5, 0.65, 144, 0);
                    (true, "keyevent home\n".to_string())
                }
                "back" | "keycode_back" | "4" => {
                    sim_swipe(0.02, 0.50, 0.65, 0.50, 180, 0);
                    (true, "keyevent back\n".to_string())
                }
                "app_switch" | "recents" | "switcher" | "keycode_app_switch" | "187" => {
                    sim_swipe(0.5, 0.99, 0.5, 0.68, 220, 260);
                    (true, "keyevent app_switch\n".to_string())
                }
                "spotlight" | "search" | "keycode_search" | "84" => {
                    sim_swipe(0.5, 0.35, 0.5, 0.68, 180, 0);
                    (true, "keyevent spotlight\n".to_string())
                }
                "control_center" => {
                    sim_swipe(0.88, 0.02, 0.88, 0.40, 180, 0);
                    (true, "keyevent control_center\n".to_string())
                }
                "notification" | "notifications" => {
                    sim_swipe(0.25, 0.02, 0.25, 0.65, 200, 0);
                    (true, "keyevent notification\n".to_string())
                }
                "power" | "lock" | "side" | "keycode_power" | "26" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(80));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, false, sim_now_ns());
                    (true, "keyevent power\n".to_string())
                }
                "sidelong" | "powerlong" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(1200));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x30, false, sim_now_ns());
                    (true, "keyevent sidelong\n".to_string())
                }
                "crown" | "menu" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crown\n".to_string())
                }
                "crown2" | "crown_double" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(90));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crown2\n".to_string())
                }
                "crownlong" | "siri" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(1100));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0x40, false, sim_now_ns());
                    (true, "keyevent crownlong\n".to_string())
                }
                "volup" | "volume_up" | "keycode_volume_up" | "24" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0xE9, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0xE9, false, sim_now_ns());
                    (true, "keyevent volume_up\n".to_string())
                }
                "voldown" | "volume_down" | "keycode_volume_down" | "25" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0xEA, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    crate::darwin::iokit_sim::inject_hid_button(0x0C, 0xEA, false, sim_now_ns());
                    (true, "keyevent volume_down\n".to_string())
                }
                "mute" | "ringer" | "keycode_mute" | "164" => {
                    crate::darwin::iokit_sim::inject_hid_button(0x0B, 0x2F, true, sim_now_ns());
                    std::thread::sleep(std::time::Duration::from_millis(60));
                    crate::darwin::iokit_sim::inject_hid_button(0x0B, 0x2F, false, sim_now_ns());
                    (true, "keyevent mute\n".to_string())
                }
                _ => {
                    st.last_status = 1;
                    (
                        true,
                        format!(
                            "input keyevent: unknown key '{key}'\n\
                             supported: home, back, app_switch, power, volume_up, volume_down, mute, spotlight, control_center, notification\n"
                        ),
                    )
                }
            }
        }
        InputCmd::Text { .. } => {
            st.last_status = 1;
            (
                true,
                "input text: hardware keyboard HID injection is not yet supported; use `input tap` on the on-screen keyboard\n"
                    .to_string(),
            )
        }
    }
}

fn format_installed_apps_list() -> String {
    let root = crate::darwin::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    let mut out = format!("{:<38} {}\n", "BUNDLE_ID", "NAME");
    for app in &apps {
        out.push_str(&format!("{:<38} {}\n", app.bundle_id, app.name));
    }
    out.push_str(&format!("Total: {} apps\n", apps.len()));
    out
}

fn resolve_app_bundle(target: &str) -> Option<(String, String)> {
    let root = crate::darwin::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    if let Some(app) = apps.iter().find(|a| {
        a.bundle_id.eq_ignore_ascii_case(target) || a.name.eq_ignore_ascii_case(target)
    }) {
        return Some((app.bundle_id.clone(), app.name.clone()));
    }
    // Allow launching a raw bundle identifier (e.g. `com.apple.mobiletimer`) directly.
    if target.contains('.') && !target.contains('/') && !target.contains(' ') {
        return Some((target.to_string(), target.to_string()));
    }
    None
}

pub(super) fn cmd_open_app(cmd: &str, args: &[String], st: &mut ShellState) -> (bool, String) {
    let cli = match parse_clap::<OpenCli>(args, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    if cli.list || (cmd == "uiopen" && args.len() < 2) {
        return (true, format_installed_apps_list());
    }
    let target = cli.url.or(cli.bundle).or(cli.app).or(cli.target);
    let Some(target) = target else {
        st.last_status = 1;
        return (
            true,
            format!("usage: {cmd} [--list | -b <bundle-id> | -a <app-name> | --url <url> | <bundle-id|name|url>]\n"),
        );
    };
    if target.contains("://") {
        return if sim_open_app_bundle(&target) {
            (true, format!("opened url {target}\n"))
        } else {
            st.last_status = 1;
            (true, format!("{cmd}: failed to queue url {target}\n"))
        };
    }
    let Some((bundle_id, display_name)) = resolve_app_bundle(&target) else {
        st.last_status = 1;
        return (true, format!("{cmd}: app not found: {target}\n"));
    };
    if sim_open_app_bundle(&bundle_id) {
        (true, format!("opened {bundle_id} ({display_name})\n"))
    } else {
        st.last_status = 1;
        (true, format!("{cmd}: failed to queue launch for {bundle_id}\n"))
    }
}

pub(super) fn cmd_simctl(args: &[String], st: &mut ShellState) -> (bool, String) {
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push("simctl".to_string());
    argv.extend_from_slice(args);
    let cli = match parse_clap::<SimctlCli>(&argv, st) {
        Ok(c) => c,
        Err(msg) => return (true, msg),
    };
    // Standard `simctl <subcmd> [booted] ...` ignores optional device selector `booted`.
    fn strip_booted(slice: &[String]) -> &[String] {
        if slice
            .first()
            .is_some_and(|s| s.eq_ignore_ascii_case("booted"))
        {
            &slice[1..]
        } else {
            slice
        }
    }

    match cli.command {
        SimctlCmd::List { args: rest } => {
            if rest
                .first()
                .is_some_and(|s| s.eq_ignore_ascii_case("devices"))
            {
                let os_ver = crate::darwin::sysctl::current_os_version();
                let machine = crate::darwin::sysctl::current_machine();
                (
                    true,
                    format!("== Devices ==\n-- iOS {os_ver} --\n    iPhone ({machine}) (Booted)\n"),
                )
            } else {
                (true, format_installed_apps_list())
            }
        }
        SimctlCmd::Listapps { .. } => (true, format_installed_apps_list()),
        SimctlCmd::Openurl { args: rest } => {
            let tail = strip_booted(&rest);
            let Some(url) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl openurl [booted] <url>\n".to_string(),
                );
            };
            if !url.contains("://") {
                st.last_status = 1;
                return (true, format!("simctl openurl: invalid url: {url}\n"));
            }
            if sim_open_app_bundle(url) {
                (true, format!("opened url {url}\n"))
            } else {
                st.last_status = 1;
                (true, format!("simctl openurl: failed to queue {url}\n"))
            }
        }
        SimctlCmd::GetAppContainer { args: rest } => {
            let tail = strip_booted(&rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl get_app_container [booted] <bundle-id> [app|data]\n".to_string(),
                );
            };
            let kind = tail.get(1).map(|s| s.as_str()).unwrap_or("app");
            let bundle_id = resolve_app_bundle(target)
                .map(|(bid, _)| bid)
                .unwrap_or_else(|| target.to_string());
            let found = if kind.eq_ignore_ascii_case("data") {
                find_app_data_container(&bundle_id)
            } else {
                find_app_bundle_container(&bundle_id)
            };
            match found {
                Some(path) => (true, format!("{path}\n")),
                None => {
                    st.last_status = 1;
                    (
                        true,
                        format!("simctl get_app_container: container not found for {bundle_id} ({kind})\n"),
                    )
                }
            }
        }
        SimctlCmd::Spawn { args: rest } => {
            let tail = strip_booted(&rest);
            let Some(path) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl spawn [booted] <executable-path>\n".to_string(),
                );
            };
            match crate::darwin::vpm_proc::spawn_direct_guest(path, tail.iter().cloned().collect()) {
                Ok(pid) => (true, format!("spawned {path} pid={pid}\n")),
                Err(e) => {
                    st.last_status = 1;
                    (true, format!("simctl spawn: failed to spawn {path}: {e}\n"))
                }
            }
        }
        SimctlCmd::Launch { args: rest } => {
            let tail = strip_booted(&rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl launch [booted] <bundle-id|app-name>\n".to_string(),
                );
            };
            let Some((bundle_id, display_name)) = resolve_app_bundle(target) else {
                st.last_status = 1;
                return (true, format!("simctl launch: app not found: {target}\n"));
            };
            if sim_open_app_bundle(&bundle_id) {
                (true, format!("launched {bundle_id} ({display_name})\n"))
            } else {
                st.last_status = 1;
                (true, format!("simctl launch: failed to queue {bundle_id}\n"))
            }
        }
        SimctlCmd::Terminate { args: rest } => {
            let tail = strip_booted(&rest);
            let Some(target) = tail.first().map(|s| s.as_str()) else {
                st.last_status = 1;
                return (
                    true,
                    "usage: simctl terminate [booted] <bundle-id|app-name>\n".to_string(),
                );
            };
            let needle = resolve_app_bundle(target)
                .map(|(_, name)| name)
                .unwrap_or_else(|| target.to_string());
            let needle_lc = needle.to_ascii_lowercase();
            let target_lc = target.to_ascii_lowercase();
            let procs = crate::darwin::vpm_proc::snapshot_processes();
            let mut killed = 0usize;
            let mut out = String::new();
            for p in &procs {
                if p.exited || p.pid <= 1 {
                    continue;
                }
                let exec_lc = p.executable.to_ascii_lowercase();
                let leaf = p.executable.rsplit('/').next().unwrap_or(&p.executable);
                if exec_lc.contains(&target_lc) || exec_lc.contains(&needle_lc) {
                    match crate::darwin::vpm_proc::kill_guest_process(p.pid, 15) {
                        Ok(()) => {
                            killed += 1;
                            out.push_str(&format!("terminated {} (pid {})\n", leaf, p.pid));
                        }
                        Err(e) => out.push_str(&format!("simctl terminate: {e}\n")),
                    }
                }
            }
            if killed == 0 {
                st.last_status = 1;
                out.push_str(&format!("simctl terminate: no running process for '{target}'\n"));
            }
            (true, out)
        }
        SimctlCmd::Status => {
            let procs = crate::darwin::vpm_proc::snapshot_processes();
            let live_procs = procs.iter().filter(|p| !p.exited).count();
            let mem = crate::darwin::sysctl::host_memory_pressure_snapshot();
            let dm = crate::darwin::iokit_sim::render_display_metrics();
            let ios_root = crate::darwin::vpm_proc::ios_root();
            let os_ver = crate::darwin::sysctl::current_os_version();
            let machine = crate::darwin::sysctl::current_machine();
            (
                true,
                format!(
                    "device:         iPhone (iOS {os_ver} / {machine})\n\
                     display:        {}x{} px (render {}x{}, @{}x, {} ppi)\n\
                     ios_root:       {}\n\
                     live_procs:     {}\n\
                     host_vmas:      {} / 65530\n\
                     mem_avail_mb:   {} / {}\n\
                     memorystatus:   {}% (pressure={})\n\
                     tty_port:       127.0.0.1:{}\n",
                    dm.native_width,
                    dm.native_height,
                    dm.render_width,
                    dm.render_height,
                    dm.display_scale,
                    dm.effective_ppi,
                    ios_root,
                    live_procs,
                    mem.vma_count,
                    mem.mem_avail_kb / 1024,
                    mem.mem_total_kb / 1024,
                    mem.memorystatus_level,
                    mem.pressure_level,
                    IOS_TTY_SERVER_PORT
                ),
            )
        }
        SimctlCmd::Location { args: rest } => {
            let tail = strip_booted(&rest);
            if tail.first().map(|s| s.as_str()) == Some("set") && tail.len() >= 3 {
                let Ok(lat) = tail[1].parse::<f64>() else {
                    st.last_status = 1;
                    return (true, "simctl location: invalid latitude\n".to_string());
                };
                let Ok(lon) = tail[2].parse::<f64>() else {
                    st.last_status = 1;
                    return (true, "simctl location: invalid longitude\n".to_string());
                };
                sim_set_location(lat, lon);
                (true, format!("location set to {lat:.6}, {lon:.6}\n"))
            } else {
                st.last_status = 1;
                (true, "usage: simctl location [booted] set <lat> <lon>\n".to_string())
            }
        }
    }
}

fn find_app_bundle_container(bundle_id: &str) -> Option<String> {
    let root = crate::darwin::vpm_proc::ios_root();
    let apps = crate::ios_apps::scan_ios_root_apps(Path::new(&root), None);
    let app = apps
        .into_iter()
        .find(|a| a.bundle_id.eq_ignore_ascii_case(bundle_id))?;
    let rel = app
        .app_path
        .strip_prefix(&root)
        .unwrap_or(&app.app_path);
    let guest = rel.strip_prefix("/private").unwrap_or(rel);
    Some(if guest.starts_with('/') {
        guest.to_string()
    } else {
        format!("/{guest}")
    })
}

fn find_app_data_container(bundle_id: &str) -> Option<String> {
    let root = crate::darwin::vpm_proc::ios_root();
    let host_dir = format!("{root}/private/var/mobile/Containers/Data/Application");
    let Ok(entries) = std::fs::read_dir(&host_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let meta = path.join(".com.apple.mobile_container_manager.metadata.plist");
        if let Ok(bytes) = std::fs::read(&meta) {
            if bytes
                .windows(bundle_id.len())
                .any(|w| w.eq_ignore_ascii_case(bundle_id.as_bytes()))
            {
                let uuid = path.file_name()?.to_string_lossy();
                return Some(format!("/var/mobile/Containers/Data/Application/{uuid}"));
            }
        }
    }
    None
}

