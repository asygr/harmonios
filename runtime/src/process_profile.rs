//! Single source of truth for structural guest process classification and
//! runtime policy flags.
//!
//! Replaces the C++ classification logic in
//! `native/platform/execution_probe/process_profile.h`.

use std::ffi::{c_char, CStr};

pub const PROF_NONE: u32 = 0;
pub const PROF_LAUNCHD: u32 = 1 << 0;
pub const PROF_XPC_PROXY: u32 = 1 << 1;
pub const PROF_SPRINGBOARD: u32 = 1 << 2;
pub const PROF_BACKBOARD: u32 = 1 << 3;
pub const PROF_RUNNINGBOARD: u32 = 1 << 4;
pub const PROF_ICON_SERVICES: u32 = 1 << 5;
pub const PROF_WEBKIT_EXT: u32 = 1 << 6;
pub const PROF_WEBKIT_NETWORKING: u32 = 1 << 7;
pub const PROF_WEBKIT_WEB_CONTENT: u32 = 1 << 8;
pub const PROF_POSTER_BOARD: u32 = 1 << 9;
pub const PROF_WALLPAPER_POSTER_APPEX: u32 = 1 << 10;
pub const PROF_CONTROL_CENTER: u32 = 1 << 11;
pub const PROF_WEATHER_WIDGET_OR_DAEMON: u32 = 1 << 12;
pub const PROF_SPOTLIGHT: u32 = 1 << 13;
pub const PROF_USER_APP: u32 = 1 << 14;
pub const PROF_FOREGROUND_APP: u32 = 1 << 15;
pub const PROF_DASD: u32 = 1 << 16;
pub const PROF_CHRONOD: u32 = 1 << 17;
pub const PROF_LSD_CORE: u32 = 1 << 18;
pub const PROF_RADIO_DAEMON: u32 = 1 << 19;
pub const PROF_BOOT_CORE_SERVICE: u32 = 1 << 20;
pub const PROF_NEEDS_METAL_DEVICE: u32 = 1 << 21;
pub const PROF_NEEDS_GLASS_AND_CORNERS: u32 = 1 << 22;
pub const PROF_DISABLE_ICON_GLASS: u32 = 1 << 23;
pub const PROF_IDLE_KIT_TRIGGER: u32 = 1 << 24;
pub const PROF_FOREGROUND_PRIORITY: u32 = 1 << 25;
pub const PROF_ASSISTIVE_TOUCH: u32 = 1 << 26;

const BOOT_CORE_EXE_SUBSTRS: &[&str] = &[
    "/launchd",
    "SpringBoard",
    "Carousel",
    "PineBoard",
    "BreadBoard",
    "backboardd",
    "assistivetouchd",
    "AssistiveTouch.app/",
    "runningboardd",
    "splashboard",
    "fontservicesd",
    "iconservicesagent",
    "calaccessd",
    "remindd",
    "/chronod",
    "WidgetRenderer_Default",
    "liveactivitiesd",
    "donotdisturbd",
    "coreauthd",
    "AppSSODaemon",
    "/profiled",
    "/dasd",
    "InputUI",
    "/TextInput/",
    "/pasted",
    "Spotlight.app/",
    "/assistantd",
    "com.apple.WebKit.",
    "WeatherWidget.appex/",
    "CalendarWidgetExtension.appex/",
];

const BOOT_CORE_ARG1_SUBSTRS: &[&str] = &[
    "SpringBoard",
    "Carousel",
    "PineBoard",
    "BreadBoard",
    "backboardd",
    "runningboardd",
    "UIKitApplication:",
    "profiled",
    "InputUI",
    "TextInput",
    "pasteboard",
    "Spotlight",
    "assistantd",
    "splashboard",
    "fontservicesd",
    "iconservices",
    "calaccessd",
    "remindd",
    "com.apple.chronod",
    "WidgetRenderer",
    "liveactivitiesd",
    "donotdisturbd",
    "CoreAuthentication",
    "AppSSO",
    "com.apple.dasd",
    "assistivetouchd",
    "PosterBoard",
    "CollectionsPoster",
    "MercuryPoster",
    "InfographPoster",
    "PhotosPoster",
    "LoadingPoster",
    "NullPoster",
    "weather.widget",
    "WeatherWidget",
    "com.apple.WebKit.",
    "CalendarWidgetExtension",
];

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    !haystack.is_empty() && needles.iter().any(|n| haystack.contains(n))
}

pub fn classify_process(
    exe: &str,
    arg1: &str,
    pid: u32,
    is_wallpaper_poster_appex: bool,
    is_control_center: bool,
) -> u32 {
    let mut f = PROF_NONE;
    let has_app_bundle =
        exe.contains(".app/") && !exe.contains(".appex/") && !exe.contains(".framework/");
    let basename = exe.rsplit('/').next().unwrap_or(exe);

    if pid == 1 || basename == "launchd" {
        f |= PROF_LAUNCHD;
    }
    if basename == "xpcproxy" {
        f |= PROF_XPC_PROXY;
    }
    if matches!(basename, "SpringBoard" | "Carousel" | "PineBoard" | "BreadBoard") {
        f |= PROF_SPRINGBOARD;
    }
    if basename == "backboardd" {
        f |= PROF_BACKBOARD;
    }
    if matches!(basename, "assistivetouchd" | "AssistiveTouch") {
        f |= PROF_ASSISTIVE_TOUCH;
    }
    if basename == "runningboardd" {
        f |= PROF_RUNNINGBOARD;
    }
    if basename == "iconservicesagent" {
        f |= PROF_ICON_SERVICES;
    }
    if basename.starts_with("com.apple.WebKit.") {
        f |= PROF_WEBKIT_EXT;
    }
    if basename == "com.apple.WebKit.Networking" {
        f |= PROF_WEBKIT_NETWORKING;
    }
    if basename == "com.apple.WebKit.WebContent" {
        f |= PROF_WEBKIT_WEB_CONTENT;
    }
    if basename == "PosterBoard" {
        f |= PROF_POSTER_BOARD;
    }
    if is_wallpaper_poster_appex {
        f |= PROF_WALLPAPER_POSTER_APPEX;
    }
    if is_control_center {
        f |= PROF_CONTROL_CENTER;
    }
    if basename == "Spotlight" {
        f |= PROF_SPOTLIGHT;
    }
    if basename == "dasd" {
        f |= PROF_DASD;
    }
    if exe.contains("/chronod") {
        f |= PROF_CHRONOD;
    }

    if exe.contains("/lsd")
        || exe.contains("coreservicesd")
        || exe.contains("containermanagerd")
    {
        f |= PROF_LSD_CORE;
    }
    if matches!(
        exe,
        "/usr/sbin/wifid" | "/usr/sbin/bluetoothd" | "/usr/libexec/securityd"
    ) {
        f |= PROF_RADIO_DAEMON;
    }
    if exe.contains("WeatherWidget.appex/")
        || exe.contains("/weatherd")
        || (f & PROF_WEBKIT_WEB_CONTENT) != 0
    {
        f |= PROF_WEATHER_WIDGET_OR_DAEMON;
    }

    if has_app_bundle && (f & (PROF_SPRINGBOARD | PROF_ASSISTIVE_TOUCH)) == 0 {
        f |= PROF_USER_APP;
        if (f & (PROF_POSTER_BOARD | PROF_SPOTLIGHT)) == 0 {
            f |= PROF_FOREGROUND_APP;
        }
    }

    let is_boot_core = pid == 1
        || is_wallpaper_poster_appex
        || has_app_bundle
        || contains_any(exe, BOOT_CORE_EXE_SUBSTRS)
        || contains_any(arg1, BOOT_CORE_ARG1_SUBSTRS);
    if is_boot_core {
        f |= PROF_BOOT_CORE_SERVICE | PROF_FOREGROUND_PRIORITY;
    }

    if (f & PROF_ICON_SERVICES) != 0 {
        f |= PROF_DISABLE_ICON_GLASS;
    }
    if (f & (PROF_BACKBOARD
        | PROF_SPRINGBOARD
        | PROF_ASSISTIVE_TOUCH
        | PROF_ICON_SERVICES
        | PROF_WALLPAPER_POSTER_APPEX
        | PROF_CONTROL_CENTER
        | PROF_WEBKIT_EXT))
        != 0
        || exe.contains(".app/")
        || exe.contains("SBRendererService")
        || exe.contains("/weatherd")
    {
        f |= PROF_NEEDS_METAL_DEVICE;
    }
    if (f & (PROF_SPRINGBOARD | PROF_CONTROL_CENTER)) != 0 || exe.contains(".app/") {
        f |= PROF_NEEDS_GLASS_AND_CORNERS;
    }
    if (f & (PROF_WEBKIT_EXT | PROF_USER_APP | PROF_ICON_SERVICES | PROF_ASSISTIVE_TOUCH)) != 0 {
        f |= PROF_IDLE_KIT_TRIGGER;
    }

    f
}

pub fn compute_worker_count(flags: u32, is_heavy_daemon: bool, is_wallpaper_service: bool) -> u32 {
    if (flags & PROF_XPC_PROXY) != 0 {
        return 1;
    }
    if (flags & (PROF_SPRINGBOARD | PROF_BACKBOARD | PROF_ASSISTIVE_TOUCH)) != 0 {
        return 24;
    }
    if (flags
        & (PROF_LAUNCHD
            | PROF_CHRONOD
            | PROF_DASD
            | PROF_RUNNINGBOARD
            | PROF_POSTER_BOARD
            | PROF_RADIO_DAEMON))
        != 0
    {
        return 16;
    }
    if (flags & PROF_USER_APP) != 0 {
        return 32;
    }
    if (flags & (PROF_FOREGROUND_APP | PROF_LSD_CORE | PROF_ICON_SERVICES)) != 0 {
        return 12;
    }
    if is_heavy_daemon || is_wallpaper_service {
        return 8;
    }
    6
}

/// # Safety
/// `exe` and `arg1` must be null or valid NUL-terminated UTF-8 strings.
#[no_mangle]
pub unsafe extern "C" fn hm_rust_classify_process(
    exe: *const c_char,
    arg1: *const c_char,
    pid: u32,
    is_wallpaper_poster_appex: bool,
    is_control_center: bool,
) -> u32 {
    let exe_str = if exe.is_null() {
        ""
    } else {
        CStr::from_ptr(exe).to_str().unwrap_or("")
    };
    let arg1_str = if arg1.is_null() {
        ""
    } else {
        CStr::from_ptr(arg1).to_str().unwrap_or("")
    };
    classify_process(
        exe_str,
        arg1_str,
        pid,
        is_wallpaper_poster_appex,
        is_control_center,
    )
}

#[no_mangle]
pub extern "C" fn hm_rust_compute_worker_count(
    flags: u32,
    is_heavy_daemon: bool,
    is_wallpaper_service: bool,
) -> u32 {
    compute_worker_count(flags, is_heavy_daemon, is_wallpaper_service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_key_system_and_user_processes() {
        let sb = classify_process("/System/Library/CoreServices/SpringBoard.app/SpringBoard", "", 43, false, false);
        assert_ne!(sb & PROF_SPRINGBOARD, 0);
        assert_ne!(sb & PROF_BOOT_CORE_SERVICE, 0);
        assert_eq!(sb & PROF_USER_APP, 0);
        assert_eq!(compute_worker_count(sb, false, false), 24);

        for board in ["PineBoard", "BreadBoard"] {
            let exe = format!("/System/Library/CoreServices/{board}.app/{board}");
            assert_eq!(classify_process(&exe, "", 44, false, false), sb);
        }

        let icon = classify_process("/System/Library/CoreServices/iconservicesagent", "", 40, false, false);
        assert_ne!(icon & PROF_DISABLE_ICON_GLASS, 0);
        assert_ne!(icon & PROF_IDLE_KIT_TRIGGER, 0);
        assert_eq!(compute_worker_count(icon, false, false), 12);

        let app = classify_process("/Applications/Camera.app/Camera", "", 87, false, false);
        assert_ne!(app & PROF_USER_APP, 0);
        assert_ne!(app & PROF_FOREGROUND_APP, 0);
        assert_ne!(app & PROF_NEEDS_METAL_DEVICE, 0);
        assert_eq!(compute_worker_count(app, false, false), 32);

        let proxy = classify_process("/usr/libexec/xpcproxy", "com.apple.liveactivitiesd", 12, false, false);
        assert_ne!(proxy & PROF_XPC_PROXY, 0);
        assert_ne!(proxy & PROF_FOREGROUND_PRIORITY, 0);
        assert_eq!(compute_worker_count(proxy, false, false), 1);

        let radio = classify_process("/usr/sbin/wifid", "", 55, false, false);
        assert_ne!(radio & PROF_RADIO_DAEMON, 0);
        assert_eq!(compute_worker_count(radio, false, false), 16);
    }

    #[test]
    fn xpcproxy_springboard_respawn_is_foreground_priority() {
        for arg1 in ["com.apple.SpringBoard", "com.apple.backboardd", "com.apple.Carousel", "com.apple.PineBoard", "com.apple.BreadBoard", "com.apple.assistivetouchd"] {
            let f = classify_process("/usr/libexec/xpcproxy", arg1, 95, false, false);
            assert_ne!(f & PROF_XPC_PROXY, 0);
            assert_ne!(f & PROF_BOOT_CORE_SERVICE, 0);
            assert_ne!(f & PROF_FOREGROUND_PRIORITY, 0);
            assert_eq!(compute_worker_count(f, false, false), 1);
        }
    }

    #[test]
    fn assistivetouch_has_highest_system_priority_profile() {
        let at = classify_process(
            "/System/Library/CoreServices/AssistiveTouch.app/assistivetouchd",
            "",
            34,
            false,
            false,
        );
        assert_ne!(at & PROF_ASSISTIVE_TOUCH, 0);
        assert_ne!(at & PROF_BOOT_CORE_SERVICE, 0);
        assert_ne!(at & PROF_FOREGROUND_PRIORITY, 0);
        assert_ne!(at & PROF_NEEDS_METAL_DEVICE, 0);
        assert_eq!(at & PROF_USER_APP, 0);
        assert_eq!(compute_worker_count(at, false, false), 24);
    }
}
