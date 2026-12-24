use crate::device::DeviceManager;
use std::io::{self, IsTerminal, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const REMOTE_IOS_TTY_PORT: u16 = 48492;

/// Execute a single non-interactive command in the guest shell and return its stdout.
pub fn exec_shell_capture(device_opt: Option<&str>, cmd: &str) -> Result<String, String> {
    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(device_opt)?;
    let local_port = pick_local_port(None)?;
    let _fport_guard = setup_fport(&device_mgr.hdc_path, &device, local_port, REMOTE_IOS_TTY_PORT)?;
    let mut stream = connect_with_retry(local_port)?;
    let single_line = cmd.replace(['\r', '\n'], "; ");
    stream
        .write_all(format!("EXEC {single_line}\n").as_bytes())
        .map_err(|e| format!("Failed to send command: {e}"))?;
    let _ = stream.flush();
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break,
            Err(e) => return Err(format!("Read from iOS shell failed: {e}")),
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

struct FportGuard {
    hdc: PathBuf,
    device: String,
    local_port: u16,
    remote_port: u16,
}

impl Drop for FportGuard {
    fn drop(&mut self) {
        let _ = Command::new(&self.hdc)
            .args([
                "-t",
                &self.device,
                "fport",
                "rm",
                &format!("tcp:{}", self.local_port),
                &format!("tcp:{}", self.remote_port),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

struct RawTtyGuard {
    saved: Option<String>,
}

impl RawTtyGuard {
    fn enter() -> Self {
        #[cfg(unix)]
        {
            let saved = Command::new("stty")
                .arg("-g")
                .stdin(Stdio::inherit())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .filter(|s| !s.is_empty());
            if saved.is_some() {
                let _ = Command::new("stty")
                    .args(["raw", "-echo"])
                    .stdin(Stdio::inherit())
                    .status();
            }
            Self { saved }
        }
        #[cfg(not(unix))]
        {
            Self { saved: None }
        }
    }
}

impl Drop for RawTtyGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(ref saved) = self.saved {
            let _ = Command::new("stty")
                .arg(saved)
                .stdin(Stdio::inherit())
                .status();
        }
    }
}

fn detect_terminal_size() -> (u16, u16) {
    #[cfg(unix)]
    if let Ok(out) = Command::new("stty")
        .arg("size")
        .stdin(Stdio::inherit())
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut parts = text.split_whitespace();
            if let (Some(r), Some(c)) = (
                parts.next().and_then(|s| s.parse::<u16>().ok()),
                parts.next().and_then(|s| s.parse::<u16>().ok()),
            ) {
                if c >= 20 && r >= 5 {
                    return (c, r);
                }
            }
        }
    }
    (80, 24)
}

fn pick_local_port(preferred: Option<u16>) -> Result<u16, String> {
    if let Some(p) = preferred {
        return Ok(p);
    }
    if let Ok(listener) = TcpListener::bind(("127.0.0.1", 0)) {
        if let Ok(addr) = listener.local_addr() {
            return Ok(addr.port());
        }
    }
    Ok(REMOTE_IOS_TTY_PORT)
}

fn setup_fport(
    hdc: &PathBuf,
    device: &str,
    local_port: u16,
    remote_port: u16,
) -> Result<FportGuard, String> {
    let out = Command::new(hdc)
        .args([
            "-t",
            device,
            "fport",
            &format!("tcp:{local_port}"),
            &format!("tcp:{remote_port}"),
        ])
        .output()
        .map_err(|e| format!("Failed to invoke hdc fport: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || stdout.contains("[Fail]") || stderr.contains("[Fail]") {
        return Err(format!(
            "hdc fport tcp:{local_port} tcp:{remote_port} failed: {} {}",
            stdout.trim(),
            stderr.trim()
        ));
    }
    Ok(FportGuard {
        hdc: hdc.clone(),
        device: device.to_string(),
        local_port,
        remote_port,
    })
}

fn connect_with_retry(local_port: u16) -> Result<TcpStream, String> {
    let addr = format!("127.0.0.1:{local_port}");
    let mut last_err = String::new();
    for _ in 0..15 {
        match TcpStream::connect_timeout(
            &addr.parse().map_err(|e| format!("bad addr: {e}"))?,
            Duration::from_millis(500),
        ) {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(e) => {
                last_err = e.to_string();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    Err(format!(
        "Could not connect to iOS TTY server on {addr} (remote tcp:{REMOTE_IOS_TTY_PORT}): {last_err}. \
         Make sure Harmonios is running on the device."
    ))
}

pub fn cmd_shell(args: &[String]) -> Result<(), String> {
    let mut device_opt: Option<String> = None;
    let mut local_port_opt: Option<u16> = None;
    let mut exec_cmd: Option<String> = None;
    let mut trailing: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: harmonios shell [--device <id>] [--port <local_port>] [-c <command> | <command...>]\n\n\
                     Connects to the in-process iOS Darwin TTY server (tcp:{REMOTE_IOS_TTY_PORT}) over hdc fport.\n\
                     Standard commands: open, simctl, xcrun simctl, uiopen, input <tap|swipe|longpress|keyevent>,\n\
                     log <show|stream|stats>, wm size, ps, pgrep, pkill, kill, killall, top, launchctl, sleep,\n\
                     free, vm_stat, vmmap, ls, cat, find, grep, wc, sort, uniq, cut, tr, sw_vers, sysctl."
                );
                return Ok(());
            }
            "--device" | "-d" => {
                if i + 1 >= args.len() {
                    return Err("--device requires a target id".into());
                }
                device_opt = Some(args[i + 1].clone());
                i += 2;
            }
            "--port" | "-p" => {
                if i + 1 >= args.len() {
                    return Err("--port requires a TCP port number".into());
                }
                local_port_opt = Some(
                    args[i + 1]
                        .parse::<u16>()
                        .map_err(|_| format!("invalid port: {}", args[i + 1]))?,
                );
                i += 2;
            }
            "-c" => {
                if i + 1 >= args.len() {
                    return Err("-c requires a command string".into());
                }
                exec_cmd = Some(args[i + 1..].join(" "));
                break;
            }
            "--" => {
                trailing.extend_from_slice(&args[i + 1..]);
                break;
            }
            other => {
                trailing.push(other.to_string());
                i += 1;
            }
        }
    }

    if exec_cmd.is_none() && !trailing.is_empty() {
        exec_cmd = Some(trailing.join(" "));
    }

    let device_mgr = DeviceManager::new()?;
    let device = device_mgr.resolve_device(device_opt.as_deref())?;
    let local_port = pick_local_port(local_port_opt)?;
    let _fport_guard = setup_fport(&device_mgr.hdc_path, &device, local_port, REMOTE_IOS_TTY_PORT)?;

    let mut stream = connect_with_retry(local_port)?;

    // Non-interactive single-command mode (`-c <cmd>` or trailing args)
    if let Some(cmd) = exec_cmd {
        let single_line = cmd.replace(['\r', '\n'], "; ");
        stream
            .write_all(format!("EXEC {single_line}\n").as_bytes())
            .map_err(|e| format!("Failed to send command: {e}"))?;
        let _ = stream.flush();
        let mut stdout = io::stdout().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    stdout
                        .write_all(&buf[..n])
                        .map_err(|e| format!("stdout write failed: {e}"))?;
                    let _ = stdout.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => break,
                Err(e) => return Err(format!("Read from iOS shell failed: {e}")),
            }
        }
        return Ok(());
    }

    // If stdin is piped (not a TTY), read commands from stdin and execute them non-interactively.
    if !io::stdin().is_terminal() {
        let mut input = String::new();
        io::stdin()
            .read_to_string(&mut input)
            .map_err(|e| format!("Failed to read stdin: {e}"))?;
        let single_line = input.trim().replace(['\r', '\n'], "; ");
        if single_line.is_empty() {
            return Ok(());
        }
        stream
            .write_all(format!("EXEC {single_line}\n").as_bytes())
            .map_err(|e| format!("Failed to send command: {e}"))?;
        let _ = stream.flush();
        let mut stdout = io::stdout().lock();
        io::copy(&mut stream, &mut stdout).map_err(|e| format!("I/O error: {e}"))?;
        let _ = stdout.flush();
        return Ok(());
    }

    // Interactive TTY mode
    let (cols, rows) = detect_terminal_size();
    let _raw_guard = RawTtyGuard::enter();
    stream
        .write_all(format!("TTY {cols} {rows}\n").as_bytes())
        .map_err(|e| format!("Failed to start TTY session: {e}"))?;
    let _ = stream.flush();

    let done = Arc::new(AtomicBool::new(false));
    let done_reader = Arc::clone(&done);
    let mut reader_stream = stream
        .try_clone()
        .map_err(|e| format!("Failed to clone socket: {e}"))?;

    let reader_handle = std::thread::spawn(move || {
        let mut stdout = io::stdout();
        let mut buf = [0u8; 4096];
        loop {
            match reader_stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    let _ = stdout.flush();
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        done_reader.store(true, Ordering::Release);
    });

    let mut stdin = io::stdin();
    let mut in_buf = [0u8; 1024];
    while !done.load(Ordering::Acquire) {
        match stdin.read(&mut in_buf) {
            Ok(0) => break,
            Ok(n) => {
                if stream.write_all(&in_buf[..n]).is_err() {
                    break;
                }
                let _ = stream.flush();
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = reader_handle.join();
    Ok(())
}
