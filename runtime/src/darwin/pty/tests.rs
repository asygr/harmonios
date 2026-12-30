use super::shell::write_all_fd;
use super::*;
use std::ffi::c_void;

unsafe extern "C" fn test_copy_in(
    _ctx: *const c_void,
    src: u64,
    dst: *mut u8,
    len: usize,
) -> u32 {
    std::ptr::copy_nonoverlapping(src as *const u8, dst, len);
    0
}

unsafe extern "C" fn test_copy_out(
    _ctx: *const c_void,
    dst: u64,
    src: *const u8,
    len: usize,
) -> u32 {
    std::ptr::copy_nonoverlapping(src, dst as *mut u8, len);
    0
}

#[test]
fn virtual_pty_open_ioctl_and_ios_shell_roundtrip() {
    let mut process = Process::new(1000, 1, 1);
    process.copy_in = Some(test_copy_in);
    process.copy_out = Some(test_copy_out);

    let master = open_ptmx(&process).expect("open_ptmx");
    let mut name_buf = [0u8; 128];
    let mut frame = TrapFrame {
        number: 54,
        arguments: [
            u64::from(master),
            u64::from(TIOCPTYGNAME),
            name_buf.as_mut_ptr() as u64,
            0,
            0,
            0,
            0,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert!(ioctl(&process, &mut frame));
    assert_eq!(frame.nzcv, 0);
    let name_end = name_buf.iter().position(|&b| b == 0).unwrap();
    assert_eq!(&name_buf[..name_end], b"/dev/ttys000");

    let slave = open_slave(&process, &name_buf[..name_end]).expect("open_slave");
    assert_ne!(master, slave);

    // Set & get window size
    let ws_in: [u16; 4] = [40, 100, 0, 0];
    let mut frame_sw = TrapFrame {
        number: 54,
        arguments: [
            u64::from(master),
            u64::from(TIOCSWINSZ),
            ws_in.as_ptr() as u64,
            0,
            0,
            0,
            0,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert!(ioctl(&process, &mut frame_sw));
    let mut ws_out = [0u16; 4];
    let mut frame_gw = TrapFrame {
        number: 54,
        arguments: [
            u64::from(slave),
            u64::from(TIOCGWINSZ),
            ws_out.as_mut_ptr() as u64,
            0,
            0,
            0,
            0,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert!(ioctl(&process, &mut frame_gw));
    assert_eq!(ws_out, ws_in);

    // Spawn iOS shell
    let mut child_pid = 0i32;
    let mut frame_sp = TrapFrame {
        number: 244,
        arguments: [&mut child_pid as *mut i32 as u64, 0, 0, 0, 0, 0, 0, 0],
        result: [0; 2],
        nzcv: 0,
    };
    assert!(posix_spawn(&process, &mut frame_sp));
    assert_eq!(frame_sp.nzcv, 0);
    assert!(child_pid >= 2000);

    let master_host = process.files.host(master).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(80));
    let _ = write_all_fd(
        master_host,
        b"sw_vers -productName\rstty size\recho ios_ok | grep ios_ok\rexit\r",
    );
    std::thread::sleep(std::time::Duration::from_millis(160));
    let mut collected = vec![0u8; 8192];
    let n = unsafe { read(master_host, collected.as_mut_ptr(), collected.len()) };
    assert!(n > 0);
    let text = String::from_utf8_lossy(&collected[..n as usize]);
    assert!(text.contains("Last login:"), "iOS login banner missing: {text}");
    assert!(text.contains("mobile% "), "iOS zsh prompt missing: {text}");
    assert!(text.contains("iPhone OS"), "sw_vers output missing: {text}");
    assert!(text.contains("40 100"), "stty size mismatch: {text}");
    assert!(text.contains("ios_ok"), "pipe output missing: {text}");

    // wait4 should reap the exited child
    let mut status = -1i32;
    let mut frame_w = TrapFrame {
        number: 7,
        arguments: [
            child_pid as u64,
            &mut status as *mut i32 as u64,
            u64::from(WNOHANG),
            0,
            0,
            0,
            0,
            0,
        ],
        result: [0; 2],
        nzcv: 0,
    };
    assert!(wait4(&process, &mut frame_w));
    assert_eq!(frame_w.result[0], child_pid as u64);
    assert_eq!(status, 0);

    on_close(&process, master);
}

fn make_test_shell() -> ShellState {
    let mut env = BTreeMap::new();
    env.insert("HOME".into(), "/var/mobile".into());
    env.insert("PWD".into(), "/var/mobile".into());
    ShellState {
        fs: DarwinFs::detect(),
        cwd: "/var/mobile".into(),
        home: "/var/mobile".into(),
        tty_short: "ttys000".into(),
        pid: 9001,
        winsize: Arc::new(Mutex::new([24, 80, 0, 0])),
        termios: Arc::new(Mutex::new(default_darwin_termios())),
        env,
        history: Vec::new(),
        last_status: 0,
    }
}

fn eval_to_string(st: &mut ShellState, line: &str) -> String {
    let mut out = String::new();
    eval_command_line(line, st, |s| out.push_str(s));
    out
}

#[test]
fn universal_automation_commands_and_shell_operators() {
    let mut st = make_test_shell();

    // Standard mobile input commands (adb shell input compatible)
    let tap = eval_to_string(&mut st, "input tap 0.5 0.5");
    assert_eq!(st.last_status, 0);
    assert!(tap.contains("tap (0.500, 0.500)"), "unexpected tap output: {tap}");

    let swipe = eval_to_string(&mut st, "input swipe 0.5 0.8 0.5 0.2 50");
    assert_eq!(st.last_status, 0);
    assert!(swipe.contains("swipe (0.500,0.800) -> (0.500,0.200)"), "{swipe}");

    let home = eval_to_string(&mut st, "input keyevent KEYCODE_HOME");
    assert_eq!(st.last_status, 0);
    assert!(home.contains("keyevent home"), "{home}");

    let text_err = eval_to_string(&mut st, "input text hello");
    assert_eq!(st.last_status, 1);
    assert!(text_err.contains("not yet supported"), "{text_err}");

    // Standard app launch commands (`open`, `simctl`, `xcrun simctl`, `uiopen`)
    let opened = eval_to_string(&mut st, "open -b com.apple.mobiletimer");
    assert_eq!(st.last_status, 0);
    assert!(opened.contains("opened com.apple.mobiletimer"), "{opened}");

    let launched = eval_to_string(&mut st, "xcrun simctl launch booted com.apple.Preferences");
    assert_eq!(st.last_status, 0);
    assert!(launched.contains("launched com.apple.Preferences"), "{launched}");

    let status = eval_to_string(&mut st, "simctl status");
    assert_eq!(st.last_status, 0);
    assert!(status.contains("display:") && status.contains("tty_port:"), "{status}");

    let wm = eval_to_string(&mut st, "wm size");
    assert_eq!(st.last_status, 0);
    assert!(wm.contains("Physical size:") && wm.contains("Logical size:"), "{wm}");

    // Standard memory/timing/process commands
    let free_out = eval_to_string(&mut st, "free -m");
    assert_eq!(st.last_status, 0);
    assert!(free_out.contains("Mem(MiB):"), "{free_out}");

    let vm_out = eval_to_string(&mut st, "vm_stat");
    assert_eq!(st.last_status, 0);
    assert!(vm_out.contains("Mach Virtual Memory Statistics"), "{vm_out}");

    let top_out = eval_to_string(&mut st, "top -l 1");
    assert_eq!(st.last_status, 0);
    assert!(top_out.contains("Processes:") && top_out.contains("PID"), "{top_out}");

    let _ = eval_to_string(&mut st, "sleep 0.01");
    assert_eq!(st.last_status, 0);

    // `||`, `&&`, `#` comments, and pipeline utilities (`grep -q/-c/-v`, `wc -l`, `sort`, `uniq`, `cut`, `tr`)
    let chain = eval_to_string(
        &mut st,
        "false || echo fallback_ok && echo and_ok # trailing comment",
    );
    assert_eq!(st.last_status, 0);
    assert_eq!(chain, "fallback_ok\nand_ok\n");

    let pipe = eval_to_string(
        &mut st,
        "printf 'b\\na\\nb\\nc\\n' | sort | uniq -c | grep -v c | wc -l",
    );
    assert_eq!(st.last_status, 0);
    assert_eq!(pipe.trim(), "2");

    let cut_tr = eval_to_string(&mut st, "echo 'foo:bar:baz' | cut -d: -f2 | tr 'a-z' 'A-Z'");
    assert_eq!(st.last_status, 0);
    assert_eq!(cut_tr.trim(), "BAR");

    let which_out = eval_to_string(&mut st, "which input open simctl wm pgrep log");
    assert_eq!(st.last_status, 0);
    assert!(which_out.contains("/usr/bin/input") && which_out.contains("/usr/bin/log"));

    // Standard macOS/iOS `log` command (`log show`, `log stats`, `log erase`)
    let _ = eval_to_string(&mut st, "log erase");
    crate::services::logd::record(
        64,
        crate::services::logd::LogLevel::Default,
        "SpringBoard",
        "com.apple.SpringBoard",
        "home screen ready",
    );
    crate::services::logd::record(
        89,
        crate::services::logd::LogLevel::Error,
        "MobileTimer",
        "os_log",
        "timer alarm failed",
    );
    let log_all = eval_to_string(&mut st, "log show --last 5m");
    assert_eq!(st.last_status, 0);
    assert!(log_all.contains("SpringBoard[64]") && log_all.contains("home screen ready"), "{log_all}");
    assert!(log_all.contains("MobileTimer[89]") && log_all.contains("timer alarm failed"), "{log_all}");

    let log_pred = eval_to_string(
        &mut st,
        "log show --predicate 'process == \"MobileTimer\" AND eventMessage CONTAINS \"alarm\"' --style syslog",
    );
    assert_eq!(st.last_status, 0);
    assert!(log_pred.contains("MobileTimer[89]") && !log_pred.contains("SpringBoard"), "{log_pred}");

    let log_stats = eval_to_string(&mut st, "log stats");
    assert_eq!(st.last_status, 0);
    assert!(log_stats.contains("logd ring buffer:") && log_stats.contains("error="), "{log_stats}");
}

#[test]
fn launchctl_extended_subcommands() {
    let mut st = make_test_shell();

    assert_eq!(eval_to_string(&mut st, "launchctl managerpid").trim(), "1");
    assert_eq!(eval_to_string(&mut st, "launchctl manageruid").trim(), "0");
    assert_eq!(eval_to_string(&mut st, "launchctl managername").trim(), "System");
    assert_eq!(eval_to_string(&mut st, "launchctl variant").trim(), "RELEASE");

    let ver = eval_to_string(&mut st, "launchctl version");
    assert_eq!(st.last_status, 0);
    assert!(ver.contains("Darwin Bootstrapper"), "{ver}");

    let help = eval_to_string(&mut st, "launchctl help");
    assert!(help.contains("bootstrap") && help.contains("dumpjpcategory") && help.contains("resolveport"), "{help}");
    let help_kill = eval_to_string(&mut st, "launchctl help kill");
    assert!(help_kill.contains("Usage: launchctl kill"), "{help_kill}");

    let err = eval_to_string(&mut st, "launchctl error 113");
    assert!(err.contains("Could not find specified service"), "{err}");

    let _ = eval_to_string(&mut st, "launchctl setenv HM_TEST_KEY hello_launchd");
    assert_eq!(st.last_status, 0);
    assert_eq!(eval_to_string(&mut st, "launchctl getenv HM_TEST_KEY").trim(), "hello_launchd");
    let _ = eval_to_string(&mut st, "launchctl unsetenv HM_TEST_KEY");
    let _ = eval_to_string(&mut st, "launchctl getenv HM_TEST_KEY");
    assert_eq!(st.last_status, 1);

    let _ = eval_to_string(&mut st, "launchctl disable system/com.example.demo");
    let pd = eval_to_string(&mut st, "launchctl print-disabled system");
    assert!(pd.contains("\"com.example.demo\" => disabled"), "{pd}");
    let _ = eval_to_string(&mut st, "launchctl enable system/com.example.demo");
    let pd2 = eval_to_string(&mut st, "launchctl print-disabled system");
    assert!(pd2.contains("\"com.example.demo\" => enabled"), "{pd2}");

    let lim = eval_to_string(&mut st, "launchctl limit maxfiles");
    assert!(lim.contains("maxfiles") && lim.contains("256"), "{lim}");
    let _ = eval_to_string(&mut st, "launchctl limit maxfiles 1024 4096");
    let lim2 = eval_to_string(&mut st, "launchctl limit maxfiles");
    assert!(lim2.contains("1024") && lim2.contains("4096"), "{lim2}");

    let _ = eval_to_string(&mut st, "launchctl config system umask 022");
    assert_eq!(eval_to_string(&mut st, "launchctl config system umask").trim(), "022");

    let host = eval_to_string(&mut st, "launchctl hostinfo");
    assert!(host.contains("va slots") && host.contains("global ports"), "{host}");

    let cache = eval_to_string(&mut st, "launchctl print-cache");
    assert!(cache.contains("registered services"), "{cache}");

    let xsc = eval_to_string(&mut st, "launchctl dump-xsc");
    assert!(xsc.contains("xpc string cache"), "{xsc}");

    let dump = eval_to_string(&mut st, "launchctl dumpstate");
    assert!(dump.contains("launchd state dump") && dump.contains("system = {"), "{dump}");

    let dom_print = eval_to_string(&mut st, "launchctl print system");
    assert!(dom_print.contains("system = {") && dom_print.contains("services = {"), "{dom_print}");

    let _ = eval_to_string(&mut st, "launchctl submit -l com.example.job -- /usr/bin/true");
    let job_print = eval_to_string(&mut st, "launchctl print system/com.example.job");
    assert!(job_print.contains("com.example.job"), "{job_print}");
    assert_eq!(eval_to_string(&mut st, "launchctl blame system/com.example.job").trim(), "submitted");
    let _ = eval_to_string(&mut st, "launchctl remove com.example.job");
    assert_eq!(st.last_status, 0);

    let bs = eval_to_string(&mut st, "launchctl bsexec 1 echo via_bsexec");
    assert_eq!(bs.trim(), "via_bsexec");
    let au = eval_to_string(&mut st, "launchctl asuser 501 echo via_asuser");
    assert_eq!(au.trim(), "via_asuser");
}
