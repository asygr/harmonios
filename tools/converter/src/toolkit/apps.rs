//! App-oriented frontend for independently installed guest HAP modules.
use super::{device, fixtures, json, root, write, write_json, Result};
use serde_json::{json as j, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const HOST_BUNDLE: &str = "fun.oboard.harmonios";
const INSTALLER_BUNDLE: &str = "fun.oboard.harmonios.installer";
const INSTALLER_ABILITY: &str = "InstallerAbility";

/// Single-line POSIX sh script executed inside `hdc shell -b <host-bundle>` to reset
/// mutable iOS user data, installed user app containers, preferences, launchd/lsd/biome
/// caches, and runtime scratch while preserving `sysroot/` and read-only OS trees.
/// Must remain single-line because `hdc shell -b` strips/mangles literal newlines.
pub const FACTORY_RESET_SANDBOX_SCRIPT: &str = concat!(
    "F=data/storage/el2/base/files; R=ios-root; ",
    "if [ -f \"$F/active_vm.json\" ]; then ",
    "RD=$(sed -n 's/.*\"rootDir\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$F/active_vm.json\" | head -n 1); ",
    "if [ -n \"$RD\" ] && [ -d \"$F/$RD\" ]; then R=\"$RD\"; fi; ",
    "fi; ",
    "if [ ! -d \"$F/$R\" ]; then echo FACTORY_RESET_NO_IOS_ROOT; exit 1; fi; ",
    "V=\"$F/$R/private/var\"; ",
    "for p in ",
    "\"$V/mobile\" \"$V/containers/Data\" \"$V/containers/Bundle/Application\" ",
    "\"$V/containers/Shared\" \"$V/Keychains\" \"$V/keybags\" \"$V/tmp\" \"$V/log\" ",
    "\"$V/logs\" \"$V/Caches\" $V/Application?Support \"$V/OOPJit\" \"$V/.fseventsd\" ",
    "\"$V/.guest_apps_stamp\" \"$V/.mg_cache_v4\" \"$V/db/launchd.db\" ",
    "\"$V/db/com.apple.xpc.launchd\" \"$V/db/lsd\" \"$V/db/biome\" \"$V/db/CoreDuet\" ",
    "\"$F/$R/HarmoniosData\" \"$F/$R/private/preboot/DiagnosticsSupport\" ",
    "\"$F/guest-data\" \"$F/guest-icons\" \"$F/crash-logs\" \"$F/crashes\" \"$F/sim-shm\"; ",
    "do rm -rf \"$p\" 2>/dev/null || true; done; ",
    "rm -rf \"$V/run\"/* 2>/dev/null || true; ",
    "rm -f \"$V/db\"/.launchd.compiled_only_* \"$F\"/.iosroot-ctr-* \"$F\"/.vpm-stage-* 2>/dev/null || true; ",
    "set -e; ",
    "mkdir -p ",
    "\"$V/mobile/Library/Preferences\" \"$V/mobile/Library/Caches\" \"$V/mobile/Documents\" ",
    "\"$V/mobile/Containers/Data/Application\" \"$V/mobile/Containers/Shared/AppGroup\" ",
    "\"$V/containers/Bundle/Application\" \"$V/containers/Data/Application\" ",
    "\"$V/containers/Data/System\" \"$V/containers/Data/InternalDaemon\" ",
    "\"$V/containers/Data/Temp\" \"$V/containers/Shared/SystemGroup\" ",
    "\"$V/Keychains\" \"$V/keybags\" \"$V/tmp\" \"$V/log\" \"$V/run\" \"$V/Caches\"; ",
    "echo FACTORY_RESET_OK"
);

/// Build the single-line factory-reset shell script for either the active VM
/// (`root_rel == None`, resolved via `active_vm.json` on device) or a specific
/// VM root relative to `data/storage/el2/base/files` (e.g. `"ios-root"` or
/// `"vms/ios-my5bjd92/ios-root"`).
pub fn factory_reset_sandbox_script(root_rel: Option<&str>) -> String {
    let Some(rel) = root_rel.map(str::trim).filter(|s| !s.is_empty()) else {
        return FACTORY_RESET_SANDBOX_SCRIPT.to_string();
    };
    let rel = rel.trim_start_matches('/');
    FACTORY_RESET_SANDBOX_SCRIPT.replacen(
        "R=ios-root; if [ -f \"$F/active_vm.json\" ]; then RD=$(sed -n 's/.*\"rootDir\"[[:space:]]*:[[:space:]]*\"\\([^\"]*\\)\".*/\\1/p' \"$F/active_vm.json\" | head -n 1); if [ -n \"$RD\" ] && [ -d \"$F/$RD\" ]; then R=\"$RD\"; fi; fi;",
        &format!("R='{rel}';"),
        1,
    )
}

const HELP: &str = "harmonios install <App.ipa|App.tipa|App.deb|App.app> [--device ID] [--launch] [--via-installer|--local]\nharmonios install --selected-ipa <bundle-id> [--device ID] [--launch]\nharmonios installer <status|update-runtime|factory-reset|deploy> [--device ID] [--timeout SECONDS]\nharmonios factory-reset [--device ID] [--bundle HOST_ID] [--launch]\nharmonios setup runtime|ioscache [--device ID] [--output DIR] [--force]\nharmonios run <bundle-id> [--device ID] [--fast]\nharmonios debug <bundle-id> [run|collect|logs|status|threads|memory|crashes|screenshot|report|frames|analyze|stop]\nharmonios apps\n\nOptions: --device ID --bundle HOST_ID --output DIR --timeout SECONDS --pid PID --no-screenshot\n         --via-installer / --installer: delegate installation to on-device fun.oboard.harmonios.installer (auto when installed)\n         --local: force legacy desktop hvigor/DevEco guest HAP build & sign\n         --fast: directly launch the registered independent guest HAP\n         --no-launch: install only (default); --launch: install/reset and launch\n\nDebug defaults to run, saving the report, screenshot and timeout evidence (240s default).\ndebug collect captures the current independent HAP without launching it.\nreport/analyze use the latest local report; logs/status/screenshot/stop use HDC.\nThe bundle-id is the guest's CFBundleIdentifier; --bundle is the Harmony host.";

#[derive(Default, Debug)]
struct Options {
    device: Option<String>,
    host: Option<String>,
    output: Option<String>,
    timeout: Option<String>,
    pid: Option<u64>,
    fast: bool,
    rebuild: bool,
    launch: bool,
    no_launch: bool,
    guest_only: bool,
    force: bool,
    no_screenshot: bool,
    via_installer: bool,
    local: bool,
}
impl Options {
    fn parse(args: &[String]) -> Result<Self> {
        let mut o = Self::default();
        let mut i = 0;
        while i < args.len() {
            let key = args[i].as_str();
            match key {
                "--device" | "--bundle" | "--output" | "--timeout" => {
                    i += 1;
                    let value = args
                        .get(i)
                        .filter(|v| !v.starts_with('-') && !v.is_empty())
                        .ok_or_else(|| format!("{key} requires a value"))?
                        .clone();
                    match key {
                        "--device" => o.device = Some(value),
                        "--bundle" => {
                            valid_id(&value)?;
                            o.host = Some(value);
                        }
                        "--output" => o.output = Some(value),
                        _ => {
                            let seconds = value.parse::<f64>().map_err(|_| "invalid --timeout")?;
                            if !seconds.is_finite() || seconds <= 0.0 || seconds > 86400.0 {
                                return Err("--timeout must be in (0, 86400] seconds".into());
                            }
                            o.timeout = Some(value);
                        }
                    }
                }
                "--pid" => {
                    i += 1;
                    let value = args.get(i).ok_or("--pid requires a value")?;
                    let pid = value.parse::<u64>().map_err(|_| "invalid --pid")?;
                    if pid == 0 {
                        return Err("--pid must be positive".into());
                    }
                    o.pid = Some(pid);
                }
                "--fast" => o.fast = true,
                "--rebuild" => o.rebuild = true,
                "--launch" => o.launch = true,
                "--no-launch" => o.no_launch = true,
                "--guest-only" => o.guest_only = true,
                "--force" => o.force = true,
                "--no-screenshot" => o.no_screenshot = true,
                "--via-installer" | "--installer" => o.via_installer = true,
                "--local" => o.local = true,
                _ => return Err(format!("unknown option: {key}\n{HELP}")),
            }
            i += 1;
        }
        if o.fast && o.rebuild {
            return Err("--fast conflicts with --rebuild".into());
        }
        if o.launch && o.no_launch {
            return Err("--launch conflicts with --no-launch".into());
        }
        if o.via_installer && o.local {
            return Err("--via-installer conflicts with --local".into());
        }
        Ok(o)
    }
    fn device_args(&self, output: &Path) -> Vec<String> {
        let mut a = vec![
            "--output".into(),
            output.to_string_lossy().into_owned(),
            "--ability".into(),
            "HarmoniosSpecifiedAbility".into(),
        ];
        for (key, value) in [
            ("--device", &self.device),
            ("--bundle", &self.host),
            ("--timeout", &self.timeout),
        ] {
            if let Some(v) = value {
                a.extend([key.into(), v.clone()]);
            }
        }
        if self.no_screenshot {
            a.push("--no-screenshot".into());
        }
        a
    }
}

fn debug_timeout(o: &Options) -> Result<Duration> {
    let seconds = o
        .timeout
        .as_deref()
        // The guest's own diagnostic window is 180s and the report lands only
        // after it closes; polling must outlive that window plus report write
        // time or every debug run ends in a stale-report timeout.
        .unwrap_or("240")
        .parse::<f64>()
        .map_err(|_| "invalid --timeout")?;
    Ok(Duration::from_secs_f64(seconds))
}

fn valid_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 255
        || id.starts_with('.')
        || id.ends_with('.')
        || id.contains("..")
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    {
        return Err(format!("invalid bundle identifier: {id}"));
    }
    Ok(())
}
fn manifest() -> PathBuf {
    root().join("harmonios/src/main/resources/rawfile/target/manifest.json")
}
fn registry_path() -> PathBuf {
    root().join("artifacts/cli/apps.json")
}
fn load_registry() -> Result<Value> {
    let p = registry_path();
    if !p.exists() {
        return Ok(j!({"schemaVersion":1,"apps":{}}));
    }
    let v = json(&p)?;
    if v["schemaVersion"] != 1 || !v["apps"].is_object() {
        return Err("invalid CLI app registry".into());
    }
    Ok(v)
}
fn save_registry(v: &Value) -> Result<()> {
    let path = registry_path();
    let temp = path.with_extension("json.tmp");
    write_json(&temp, v)?;
    fs::rename(temp, path).map_err(|e| e.to_string())
}
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to).map_err(|e| e.to_string())?;
    for entry in fs::read_dir(from).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let ty = entry.file_type().map_err(|e| e.to_string())?;
        // Prepared bundles have already passed the importer's path/link checks.
        if ty.is_symlink() {
            return Err("unexpected symlink in prepared bundle".into());
        }
        if ty.is_dir() {
            copy_tree(&entry.path(), &to.join(entry.file_name()))?;
        } else {
            fs::copy(entry.path(), to.join(entry.file_name())).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
fn cache_app(m: &Value) -> Result<PathBuf> {
    let id = m["bundleId"].as_str().ok_or("manifest missing bundleId")?;
    valid_id(id)?;
    let dir = m["bundleDirectory"]
        .as_str()
        .ok_or("manifest missing bundleDirectory")?;
    if dir.contains(['/', '\\']) || !dir.ends_with(".app") || dir == ".." {
        return Err("invalid bundleDirectory".into());
    }
    let parent = root().join("artifacts/cli/apps").join(id);
    let temp = parent.join("incoming").join(dir);
    if parent.join("incoming").exists() {
        fs::remove_dir_all(parent.join("incoming")).map_err(|e| e.to_string())?;
    }
    copy_tree(&root().join("artifacts/imported").join(dir), &temp)?;
    let cached = parent.join(dir);
    if cached.exists() {
        fs::remove_dir_all(&cached).map_err(|e| e.to_string())?;
    }
    fs::rename(&temp, &cached).map_err(|e| e.to_string())?;
    Ok(cached)
}
fn output_dir(o: &Options, id: &str) -> Result<PathBuf> {
    if let Some(path) = &o.output {
        return std::path::absolute(path).map_err(|e| e.to_string());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis();
    Ok(root()
        .join("artifacts/debug")
        .join(id)
        .join(format!("{now}-{}", std::process::id())))
}

fn required_string(value: &Value, key: &str) -> Result<String> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| format!("guest HAP metadata missing {key}"))
}

fn valid_module_name(module: &str) -> bool {
    module.len() <= 54
        && module.starts_with("guest_")
        && module
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn guest_launch_args(entry: &Value, device: Option<&str>) -> Result<[Vec<String>; 2]> {
    let module = required_string(entry, "moduleName")?;
    let ability = required_string(entry, "abilityName")?;
    let host = required_string(entry, "hostBundle")?;
    if !valid_module_name(&module) {
        return Err(format!("invalid registered guest moduleName: {module}"));
    }
    valid_id(&ability)?;
    valid_id(&host)?;
    let mut prefix = vec!["hdc".to_string()];
    if let Some(device) = device {
        prefix.extend(["-t".into(), device.into()]);
    }
    let mut stop = prefix.clone();
    // Starting one singleton guest must preserve every other guest process.
    stop.extend(["shell".into(), "power-shell".into(), "wakeup".into()]);
    let mut start = prefix;
    start.extend([
        "shell".into(),
        "aa".into(),
        "start".into(),
        "-b".into(),
        host,
        "-m".into(),
        module,
        "-a".into(),
        ability,
    ]);
    Ok([stop, start])
}

fn launch_registered_guest_output(entry: &Value, device: Option<&str>) -> Result<String> {
    let [stop, start] = guest_launch_args(entry, device)?;
    let hdc = crate::device::DeviceManager::new()?.hdc_path;
    let stopped = super::run(Command::new(&hdc).args(&stop[1..]))?;
    let output = super::run(Command::new(&hdc).args(&start[1..]))?;
    if !output.contains("start ability successfully") {
        return Err(format!("guest ability launch failed: {output}"));
    }
    Ok(format!("{stopped}{output}"))
}

fn launch_registered_guest(entry: &Value, device: Option<&str>) -> Result<()> {
    launch_registered_guest_output(entry, device).map(|_| ())
}

fn hdc_args(device: Option<&str>, args: &[&str]) -> Vec<String> {
    let mut result = vec!["hdc".to_string()];
    if let Some(device) = device {
        result.extend(["-t".into(), device.into()]);
    }
    result.extend(args.iter().map(|arg| (*arg).into()));
    result
}

fn hdc_call(device: Option<&str>, args: &[&str]) -> Result<String> {
    let args = hdc_args(device, args);
    let hdc = crate::device::DeviceManager::new()?.hdc_path;
    let output = Command::new(hdc)
        .args(&args[1..])
        .output()
        .map_err(|error| format!("could not run hdc: {error}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if !output.status.success() || text.contains("[Fail]") || text.contains("Permission denied") {
        return Err(format!("HDC command failed: {text}"));
    }
    Ok(text)
}

fn guest_report_remote(entry: &Value) -> Result<String> {
    let module = required_string(entry, "moduleName")?;
    if !valid_module_name(&module) {
        return Err(format!("invalid registered guest moduleName: {module}"));
    }
    Ok(format!(
        "data/storage/el2/base/haps/{module}/files/compat-report.json"
    ))
}

fn debug_report_ready(report: &Value, guest: &str, started_ms: u64, collect_only: bool) -> bool {
    report["target"]["bundleId"] == guest
        && report["dyldBootstrap"]["status"]
            .as_str()
            .is_some_and(|status| !status.is_empty())
        && (collect_only
            || report["timestamp"]
                .as_u64()
                .is_some_and(|timestamp| timestamp >= started_ms))
}

fn debug_target_image_error(
    report: &Value,
    guest: &str,
    started_ms: u64,
    collect_only: bool,
) -> Option<String> {
    let current = report["target"]["bundleId"] == guest
        && (collect_only
            || report["timestamp"]
                .as_u64()
                .is_some_and(|timestamp| timestamp >= started_ms));
    if current && report["targetImage"]["status"] == "layout-mismatch" {
        return Some(format!(
            "guest AOT target layout-mismatch for {guest}; reinstall its App.app with harmonios install before debugging"
        ));
    }
    None
}

fn device_time(device: Option<&str>) -> u64 {
    hdc_call(device, &["shell", "date", "+%s%3N"])
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
        })
}

fn capture_debug_screenshot(device: Option<&str>, out: &Path) -> Result<()> {
    let remote = format!("/data/local/tmp/harmonios-shot-{}.jpeg", std::process::id());
    let local = out.join("harmonios-latest.jpeg");
    if local.exists() {
        fs::remove_file(&local).map_err(|error| error.to_string())?;
    }
    hdc_call(device, &["shell", "snapshot_display", "-f", &remote])?;
    let local_arg = local.to_string_lossy().into_owned();
    let received = hdc_call(device, &["file", "recv", &remote, &local_arg]);
    let _ = hdc_call(device, &["shell", "rm", "-f", &remote]);
    received?;
    let bytes = fs::read(&local).map_err(|error| error.to_string())?;
    if !bytes.starts_with(&[0xff, 0xd8]) || !bytes.ends_with(&[0xff, 0xd9]) {
        return Err(format!("incomplete JPEG screenshot: {}", local.display()));
    }
    Ok(())
}

fn save_debug_evidence(
    device: Option<&str>,
    out: &Path,
    no_screenshot: bool,
    pid: Option<u64>,
) -> Result<()> {
    let host_pid = match pid {
        Some(pid) => pid.to_string(),
        None => hdc_call(device, &["shell", "pidof", HOST_BUNDLE])?.trim().to_string(),
    };
    let runtime = hdc_call(
        device,
        &["shell", "hilog", "-x", "-P", &host_pid],
    )
    .unwrap_or_else(|error| error);
    write(&out.join("runtime.log"), runtime)?;
    let records = hdc_call(device, &["shell", "hilog", "-x", "-P", &host_pid, "-T", "HarmoniosReport"])
        .unwrap_or_else(|error| error);
    write(&out.join("report-device.log"), records)?;
    let system = hdc_call(device, &["shell", "hilog", "-x"]).unwrap_or_else(|error| error);
    write(&out.join("system.log"), system)?;

    let mut screenshot_error = None;
    let captured = if no_screenshot {
        false
    } else {
        match capture_debug_screenshot(device, out) {
            Ok(()) => true,
            Err(error) => {
                screenshot_error = Some(error);
                false
            }
        }
    };
    let reason = if no_screenshot {
        "disabled by caller".to_string()
    } else if captured {
        "captured after independent HAP diagnostics".to_string()
    } else {
        screenshot_error
            .clone()
            .unwrap_or_else(|| "screenshot unavailable".into())
    };
    write_json(
        &out.join("screenshot-state.json"),
        &j!({"captured":captured,"reason":reason}),
    )?;
    if let Some(error) = screenshot_error {
        return Err(error);
    }
    Ok(())
}

// Managed sessions do not write the legacy synchronous compat-report.json.
// Bind native state to current host PID, guest bundle, module and Mach-O UUID;
// matching an executable UUID alone is insufficient for ComponentMatrix apps.
fn managed_state(log: &str, id: &str, module: &str, uuid: &str, pid: u64) -> Option<Value> {
    let prefix = format!("guest={id} module={module} state=");
    let mut state = None;
    for line in log.lines() {
        if line.split_whitespace().nth(2).and_then(|x| x.parse::<u64>().ok()) != Some(pid) { continue; }
        let Some((_, tail)) = line.split_once("ManagedGuestState:") else { continue; };
        let Some(raw) = tail.trim().strip_prefix(&prefix) else { continue; };
        let Ok(value) = serde_json::from_str::<Value>(raw) else { continue; };
        if value["found"] == true && value["hostPid"] == pid && value["sourceImageUuid"] == uuid
            && value["handle"].as_u64().is_some_and(|n| n > 0) { state = Some(value); }
    }
    state
}

fn managed_report_from_state(log: &str, id: &str, module: &str, uuid: &str, pid: u64, state: &Value) -> Option<Value> {
    let count = state["validFrameCount"].as_u64().unwrap_or(0);
    if count == 0 && state["finished"] != true { return None; }
    let mut frames = j!({"recentFrames":[],"nativeValidFrameCount":count});
    let frame_prefix = format!("guest={id} frames=");
    for line in log.lines() {
        if line.split_whitespace().nth(2).and_then(|x| x.parse::<u64>().ok()) != Some(pid) { continue; }
        let Some((_, tail)) = line.split_once("RecoveryFrames:") else { continue; };
        let Some(raw) = tail.trim().strip_prefix(&frame_prefix) else { continue; };
        let Ok(value) = serde_json::from_str::<Value>(raw) else { continue; };
        if value["recentFrames"].as_array().is_some_and(|rows| !rows.is_empty() &&
            rows.iter().all(|row| row["guestSessionId"] == state["handle"])) {
            frames = value;
            frames["nativeValidFrameCount"] = j!(count);
        }
    }
    Some(j!({"mode":"managed", "target":{"bundleId":id,"moduleName":module,"imageUuid":uuid},
        "hostPid":pid,"managedGuestState":state,
        "preflight":{"appExecuted":state["appExecuted"]},
        "dyldBootstrap":{"status":state["status"],"signal":state["terminalSignal"],
            "detail":state["terminalDetail"],
            "faultPc":state["terminalFaultPc"],"faultAddress":state["terminalFaultAddress"]},
        "runtimeVerification":{"appExecuted":state["appExecuted"],"signal":state["terminalSignal"]},
        "frameDiagnostics":frames,
        "evidenceScope":"Native managed state and recorded frames; no legacy completion or input acceptance inferred"}))
}

fn managed_startup_error(log: &str, module: &str, pid: u64, started_ms: u64) -> Option<String> {
    let prefix = format!("module={module} event=");
    let event = log.lines().rev().find_map(|line| {
        if line.split_whitespace().nth(2)?.parse::<u64>().ok()? != pid {
            return None;
        }
        let (_, tail) = line.split_once("ManagedGuestStartup:")?;
        let raw = tail.trim().strip_prefix(&prefix)?;
        let event = serde_json::from_str::<Value>(raw).ok()?;
        let timestamp = event["deviceMillis"].as_u64()?;
        (timestamp >= started_ms).then_some(event)
    })?;
    if event["phase"] != "failed" {
        return None;
    }
    let reason = event["reason"].as_str()?;
    Some(if reason == "guest-session-capacity" {
        "the host already holds two guest sessions; restart Harmonios before opening another app".into()
    } else {
        reason.into()
    })
}

fn poll_independent_report(
    id: &str,
    entry: &Value,
    o: &Options,
    out: &Path,
    started_ms: u64,
    collect_only: bool,
) -> Result<()> {
    let host = required_string(entry, "hostBundle")?;
    valid_id(&host)?;
    let remote = guest_report_remote(entry)?;
    let timeout = debug_timeout(o)?;
    let deadline = Instant::now() + timeout;
    let partial = out.join("device-report.partial.json");
    let partial_arg = partial.to_string_lossy().into_owned();
    let report_path = out.join("device-compat-report.json");
    let mut last_error;
    let mut last_managed_progress = None;
    let module = required_string(entry,"moduleName")?;
    if !collect_only && o.pid.is_some() {
        return Err("--pid is valid only for debug collect".into());
    }
    // A legacy report remains collectable even when its original local bundle
    // is unavailable. Managed collection requires the stronger UUID binding.
    let uuid = entry["cachedApp"].as_str().zip(entry["manifest"]["executable"].as_str())
        .and_then(|(app, executable)| fs::read(Path::new(app).join(executable)).ok())
        .and_then(|bytes| super::macho::uuid(&bytes).ok());
    loop {
        if let Ok(raw_pid) = hdc_call(o.device.as_deref(), &["shell", "pidof", &host]) {
            if let Ok(pid) = raw_pid.trim().parse::<u64>() {
                if o.pid.is_some_and(|expected| expected != pid) {
                    // The legacy report fallback below preserves its own error.
                } else if let Ok(log) = hdc_call(o.device.as_deref(), &["shell","hilog","-x","-P",&pid.to_string(),"-T","ManagedGuestState,ManagedGuestStartup,RecoveryFrames"]) {
                    write(&out.join("managed-device.log"), &log)?;
                    if let Some(reason) = managed_startup_error(&log, &module, pid, started_ms) {
                        return Err(format!("could not start {id}: {reason}"));
                    }
                    if let Some(uuid) = uuid.as_deref() {
                        if let Some(state) = managed_state(&log, id, &module, uuid, pid) {
                            if let Some(report) = managed_report_from_state(&log, id, &module, uuid, pid, &state) {
                                write_json(&report_path, &report)?;
                                return Ok(());
                            }
                            last_managed_progress = Some(state);
                        }
                    }
                }
            }
        }
        match hdc_call(
            o.device.as_deref(),
            &["file", "recv", "-b", &host, &remote, &partial_arg],
        ) {
            Ok(_) => match json(&partial) {
                Ok(report) if debug_report_ready(&report, id, started_ms, collect_only) => {
                    write_json(&report_path, &report)?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&j!({
                            "report":report_path,
                            "status":report["dyldBootstrap"]["status"],
                            "traps":report["dyldBootstrap"]["traps"],
                            "signal":report["dyldBootstrap"]["signal"],
                            "appExecuted":report["preflight"]["appExecuted"],
                            "detail":report["dyldBootstrap"]["detail"],
                            "frameDiagnostics":report["frameDiagnostics"]
                        }))
                        .unwrap()
                    );
                    return Ok(());
                }
                Ok(report) => {
                    if let Some(error) =
                        debug_target_image_error(&report, id, started_ms, collect_only)
                    {
                        return Err(error);
                    }
                    last_error = "report is stale, belongs to another guest, or has no dyld status".into()
                }
                Err(error) => last_error = format!("invalid report JSON: {error}"),
            },
            Err(error) => last_error = error,
        }
        if Instant::now() >= deadline {
            if let Some(state) = last_managed_progress {
                write_json(&out.join("last-managed-snapshot.json"), &state)?;
                return Err(format!(
                    "diagnostic timeout after {} seconds waiting for {id} to present a valid frame or finish; last managed snapshot recorded host PID {}, guest handle {}, status {}, app entry observed {}, valid frames {}",
                    timeout.as_secs_f64(), state["hostPid"], state["handle"], state["status"],
                    state["appExecuted"], state["validFrameCount"]
                ));
            }
            return Err(format!(
                "diagnostic timeout after {} seconds waiting for {remote}: {last_error}",
                timeout.as_secs_f64()
            ));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn debug_independent_guest(
    action: &str,
    id: &str,
    entry: &Value,
    o: &Options,
    out: &Path,
) -> Result<()> {
    fs::create_dir_all(out).map_err(|error| error.to_string())?;
    for name in [
        "device-compat-report.json",
        "device-report.partial.json",
        "harmonios-latest.jpeg",
        "debug-observation.json",
        "last-managed-snapshot.json",
    ] {
        let path = out.join(name);
        if path.exists() {
            fs::remove_file(path).map_err(|error| error.to_string())?;
        }
    }
    let collect_only = action == "collect";
    let started_ms = if collect_only {
        0
    } else {
        device_time(o.device.as_deref())
    };
    write_json(
        &out.join("debug-request.json"),
        &j!({"action":action,"guest":id,"moduleName":entry["moduleName"],
            "abilityName":entry["abilityName"],"startedDeviceMillis":started_ms,
            "timeoutSeconds":debug_timeout(o)?.as_secs_f64()}),
    )?;

    let mut started = Instant::now();
    let mut result = if collect_only {
        Ok(())
    } else {
        // Explicit debug-run keeps its cold-start contract. Normal run and
        // launcher activation never stop the bundle; collect is non-disruptive.
        let host = required_string(entry, "hostBundle")?;
        hdc_call(o.device.as_deref(), &["shell", "aa", "force-stop", &host])?;
        started = Instant::now();
        match launch_registered_guest_output(entry, o.device.as_deref()) {
            Ok(log) => {
                write(&out.join("launch.log"), log)?;
                Ok(())
            }
            Err(error) => {
                write(&out.join("launch.log"), &error)?;
                Err(error)
            }
        }
    };
    if result.is_ok() {
        result = poll_independent_report(id, entry, o, out, started_ms, collect_only);
    }
    let observation = j!({
        "guest": id,
        "from": if collect_only { "collection-start" } else { "launch-request" },
        "to": if result.is_ok() { "report-observed" } else { "error-observed" },
        "elapsedMs": started.elapsed().as_millis(),
    });
    let timing = write_json(&out.join("debug-observation.json"), &observation);
    let evidence = save_debug_evidence(o.device.as_deref(), out, o.no_screenshot, o.pid);
    match (result, evidence.and(timing)) {
        (Ok(()), Ok(())) => {
            println!("==> evidence: {}", out.display());
            Ok(())
        }
        (Err(primary), Ok(())) => Err(format!("{primary}; evidence: {}", out.display())),
        (Ok(()), Err(evidence)) => Err(format!(
            "debug evidence capture failed: {evidence}; evidence: {}",
            out.display()
        )),
        (Err(primary), Err(evidence)) => Err(format!(
            "{primary}; evidence capture also failed: {evidence}; evidence: {}",
            out.display()
        )),
    }
}
pub(super) fn execute(args: &[String]) -> Result<()> {
    if args.iter().any(|s| s == "--help" || s == "-h") {
        println!("{HELP}");
        return Ok(());
    }
    let mut registry = load_registry()?;
    let command = args.first().map(String::as_str).ok_or("missing command")?;
    if command == "apps" {
        if args.len() != 1 {
            return Err("apps takes no options".into());
        }
        println!("{}", serde_json::to_string_pretty(&registry).unwrap());
        return Ok(());
    }
    if command == "installer" {
        let sub = args.get(1).map(String::as_str).unwrap_or("status");
        let (extra_arg, opt_slice) = if sub == "import-ipsw"
            && args.get(2).is_some_and(|s| !s.starts_with('-'))
        {
            (Some(args[2].as_str()), &args[3..])
        } else {
            (None, if args.len() > 2 { &args[2..] } else { &[] })
        };
        let o = Options::parse(opt_slice)?;
        return run_installer_command(sub, extra_arg, &o);
    }
    if command == "factory-reset" {
        let opt_slice = if args.len() > 1 { &args[1..] } else { &[] };
        let o = Options::parse(opt_slice)?;
        return run_factory_reset(&o);
    }
    let selected_ipa = if command == "install"
        && args.get(1).is_some_and(|argument| argument == "--selected-ipa")
    {
        let id = args.get(2).ok_or("--selected-ipa requires a bundle identifier")?;
        valid_id(id)?;
        Some(id.clone())
    } else {
        None
    };
    let input = if selected_ipa.is_some() {
        "--selected-ipa"
    } else {
        args.get(1).ok_or(HELP)?.as_str()
    };
    let mut offset = if selected_ipa.is_some() { 3 } else { 2 };
    let action = if command == "debug" && args.get(2).is_some_and(|s| !s.starts_with('-')) {
        offset = 3;
        args[2].as_str()
    } else {
        "run"
    };
    let o = Options::parse(&args[offset..])?;
    // Read-only tools remain usable while a long build/run holds selection.
    let _selection_lock = if command == "install" || matches!(action, "run" | "collect") {
        let lock_path = root().join("artifacts/cli/apps.lock");
        fs::create_dir_all(lock_path.parent().unwrap()).map_err(|e| e.to_string())?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)
            .map_err(|e| e.to_string())?;
        lock.try_lock().map_err(|_| {
            "another app selection/build/run is active; logs/status/threads remain available"
        })?;
        registry = load_registry()?;
        Some(lock)
    } else {
        None
    };
    if command == "setup" {
        if o.fast
            || o.rebuild
            || o.launch
            || o.no_launch
            || o.guest_only
            || o.no_screenshot
            || o.host.is_some()
            || o.timeout.is_some()
        {
            return Err("setup accepts only --device, --output and --force".into());
        }
        let output = output_dir(&o, input)?;
        super::native_install::component(input)?;
        let device = crate::device::DeviceManager::new()?.resolve_deployment_device(o.device.as_deref())?;
        let result = super::native_install::setup(input, &device, &output, o.force)?;
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
        return Ok(());
    }
    if command == "install" {
        if o.force {
            return Err("--force applies only to setup".into());
        }
        if o.fast || o.rebuild {
            return Err(
                "install uses a fresh preparation; --fast/--rebuild are run/debug options".into(),
            );
        }
        if o.guest_only {
            return Err("--guest-only is not supported; use harmonios install <App.ipa|App.tipa|App.app> to build and install an independent guest HAP".into());
        }
        if o.host.as_deref().is_some_and(|host| host != HOST_BUNDLE) {
            return Err(format!(
                "independent guest HAP installation currently requires --bundle {HOST_BUNDLE}"
            ));
        }
        let source = if let Some(id) = selected_ipa.as_deref() {
            let device = crate::device::DeviceManager::new()?
                .resolve_deployment_device(o.device.as_deref())?;
            let directory = output_dir(&o, id)?.join("selected-ipa");
            fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
            let source = directory.join("App.ipa");
            let hdc = crate::device::DeviceManager::new()?.hdc_path;
            super::run(Command::new(&hdc).args([
                "-t", &device, "file", "recv", "-b", HOST_BUNDLE,
                "data/storage/el2/base/haps/harmonios/files/ipa-inspection/selected/App.ipa",
            ]).arg(&source)).map_err(|error| format!(
                "could not retrieve the IPA selected on the phone: {error}"
            ))?;
            println!("==> retrieved phone-selected IPA {}", source.display());
            source
        } else {
            Path::new(input)
                .canonicalize()
                .map_err(|e| format!("{input}: {e}"))?
        };
        let ext = source
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        enum InstallSourceKind {
            App,
            Ipa,
            Deb,
        }
        let source_kind = match (ext.as_deref(), source.is_dir(), source.is_file()) {
            (Some("app"), true, _) => InstallSourceKind::App,
            (Some("ipa" | "tipa"), _, true) => InstallSourceKind::Ipa,
            (Some("deb"), _, true) => InstallSourceKind::Deb,
            _ => return Err("install requires an .ipa/.tipa/.deb file or .app directory".into()),
        };
        let device_mgr = crate::device::DeviceManager::new()?;
        let device = device_mgr.resolve_deployment_device(o.device.as_deref())?;
        let installer_present = is_on_device_installer_present(&device_mgr.hdc_path, &device);
        let use_installer = if o.local {
            false
        } else if o.via_installer {
            if !installer_present {
                return Err(format!(
                    "on-device installer ({INSTALLER_BUNDLE}) is not installed on {device}; deploy it first with 'harmonios installer deploy --device {device}' or './ohos-installer/scripts/package_installer.sh --sign --install {device}'"
                ));
            }
            true
        } else {
            installer_present
        };
        if use_installer {
            let timeout = o
                .timeout
                .as_deref()
                .map(|v| {
                    v.parse::<f64>()
                        .map(Duration::from_secs_f64)
                        .map_err(|_| "invalid --timeout".to_string())
                })
                .transpose()?
                .unwrap_or_else(|| Duration::from_secs(300));
            let status = install_via_on_device_installer(
                &device_mgr.hdc_path,
                &device,
                &source,
                o.launch,
                timeout,
            )?;
            let bundle_id = status["bundleId"].as_str().unwrap_or("").to_string();
            let app_name = status["appName"].as_str().unwrap_or("").to_string();
            let module_name = status["moduleName"].as_str().unwrap_or("").to_string();
            let ability_name = status["abilityName"].as_str().unwrap_or("").to_string();
            if !bundle_id.is_empty() {
                let previous_report = registry["apps"][&bundle_id]["latestOutput"].clone();
                registry["apps"][&bundle_id] = j!({
                    "source": source,
                    "installed": true,
                    "viaInstaller": true,
                    "moduleName": module_name,
                    "abilityName": ability_name,
                    "hostBundle": HOST_BUNDLE,
                    "appName": app_name,
                    "latestOutput": previous_report,
                });
                save_registry(&registry)?;
            }
            println!(
                "==> installed {} ({}) on {device} via {INSTALLER_BUNDLE}",
                if app_name.is_empty() { "app" } else { &app_name },
                if bundle_id.is_empty() { &module_name } else { &bundle_id }
            );
            if !o.launch && !bundle_id.is_empty() {
                println!("==> open with: harmonios run {bundle_id} --device {device}");
            }
            return Ok(());
        }
        println!("==> preparing {} for {device}", source.display());
        let prepared = match source_kind {
            InstallSourceKind::App => fixtures::prepare_app(&source),
            InstallSourceKind::Ipa => fixtures::prepare_ipa(Some(&source)),
            InstallSourceKind::Deb => fixtures::prepare_deb(&source),
        };
        prepared.map_err(|error| format!("could not prepare {}: {error}", source.display()))?;
        let staged_manifest = manifest();
        let m = json(&staged_manifest)?;
        let id = m["bundleId"].as_str().ok_or("manifest missing bundleId")?;
        if selected_ipa.as_deref().is_some_and(|selected| selected != id) {
            return Err(format!(
                "the phone-selected IPA contains {id}, not the requested application"
            ));
        }
        let cached = cache_app(&m)?;
        let out = output_dir(&o, id)?;
        // A failed deployment leaves detailed logs but must never erase the
        // last known launchable guest from the local registry.
        println!("==> building and installing {id}; logs: {}", out.display());
        let deployment = super::native_install::install(&device, staged_manifest.parent().unwrap(), &out)
            .map_err(|error| format!("installation of {id} on {device} failed: {error}; logs: {}", out.display()))?;
        let previous_report = registry["apps"][id]["latestOutput"].clone();
        registry["apps"][id] = j!({"source":source,"cachedApp":cached,"manifest":m,"installed":true,"latestOperationOutput":out,"latestOutput":previous_report});
        for key in ["moduleName", "abilityName", "hostBundle", "hap"] {
            registry["apps"][id][key] = deployment[key].clone();
        }
        save_registry(&registry)?;
        println!("==> installed {id} on {device}");
        if o.launch {
            let result = launch_registered_guest_output(&registry["apps"][id], Some(&device));
            let log = out.join("launch.log");
            write(&log, result.as_ref().unwrap_or_else(|error| error))?;
            result.map_err(|error| format!(
                "{id} is installed, but opening failed: {error}; retry with 'harmonios run {id} --device {device}'; log: {}",
                log.display()
            ))?;
            println!("==> device accepted opening {id}; inspect with: harmonios debug {id} collect --device {device}");
        } else {
            println!("==> open with: harmonios run {id} --device {device}");
        }
        return Ok(());
    }
    valid_id(input)?;
    if !matches!(
        action,
        "run"
            | "collect"
            | "logs"
            | "status"
            | "threads"
            | "memory"
            | "crashes"
            | "screenshot"
            | "report"
            | "frames"
            | "analyze"
            | "stop"
    ) {
        return Err(format!("unknown debug action: {action}\n{HELP}"));
    }
    if action != "run" && (o.fast || o.rebuild) {
        return Err("--fast/--rebuild apply only to run/debug run".into());
    }
    if o.guest_only || o.launch || o.no_launch {
        return Err("--guest-only/--launch/--no-launch are install options".into());
    }
    if o.force {
        return Err("--force applies only to setup".into());
    }
    if action == "run" && o.rebuild {
        return Err("--rebuild is not supported for independent guest HAPs; reinstall with harmonios install <App.ipa|App.tipa|App.app>".into());
    }
    let entry = registry["apps"]
        .get(input)
        .ok_or_else(|| {
            format!("unknown app {input}; use harmonios install <App.ipa|App.tipa|App.app> first")
        })?
        .clone();
    if matches!(action, "report" | "frames" | "analyze") {
        let out = o
            .output
            .as_deref()
            .or_else(|| entry["latestOutput"].as_str())
            .ok_or("no previous debug output")?;
        let report = Path::new(out).join("device-compat-report.json");
        let data = json(&report)?;
        verify_report_target(&data, input)?;
        let result = match action {
            "frames" => data["frameDiagnostics"].clone(),
            "report" => data,
            _ => match super::reports::fault(&report) {
                Ok(v) => v,
                Err(error) => j!({"symbolicationAvailable":false,"symbolicationError":error,
                    "target":data["target"]["bundleId"],"status":data["dyldBootstrap"]["status"],
                    "signal":data["dyldBootstrap"]["signal"],"faultPc":data["dyldBootstrap"]["faultPc"],
                    "faultAddress":data["dyldBootstrap"]["faultAddress"],
                    "scene":data["dyldBootstrap"]["scene"],"detail":data["dyldBootstrap"]["detail"],
                    "frameDiagnostics":data["frameDiagnostics"]}),
            },
        };
        println!("{}", serde_json::to_string_pretty(&result).unwrap());
        return Ok(());
    }
    let out = output_dir(&o, input)?;
    let mut a = o.device_args(&out);
    a.extend([String::from("--guest-id"), input.to_string()]);
    if action != "run" && action != "collect" {
        return device::app_debug_action(action, input, &a, &out);
    }
    if action == "run" && command == "run" {
        // Plain run intentionally returns after launch. Use debug run to wait
        // for diagnostics and preserve report/screenshot/log evidence.
        let result = launch_registered_guest(&entry, o.device.as_deref());
        registry["apps"][input]["latestOperationOutput"] = j!(out);
        save_registry(&registry)?;
        result?;
        println!("==> launched independent guest HAP {input}");
        return Ok(());
    }
    let result = debug_independent_guest(action, input, &entry, &o, &out);
    registry["apps"][input]["latestOperationOutput"] = j!(out);
    registry["apps"][input]["latestOutput"] = j!(out);
    save_registry(&registry)?;
    result?;
    let report = json(&out.join("device-compat-report.json"))?;
    verify_report_target(&report, input)?;
    let first_frame = summarize_debug_report(&report, input, &out)?;
    verify_report_fault(&report)?;
    verify_guest_frame(&report, first_frame)?;
    Ok(())
}

/// Reduce the collected device report to the launch verdicts that matter:
/// whether the guest produced a real first frame (which is exactly what
/// dismisses the AppRunner "正在启动" overlay) and where the boot stopped.
fn summarize_debug_report(report: &Value, guest: &str, out: &std::path::Path) -> Result<bool> {
    let rv = &report["runtimeVerification"];
    let frames = report["frameDiagnostics"]["recentFrames"].as_array();
    let valid: Vec<&Value> = frames.map(|list| list.iter().filter(|f| {
        matches!(f["source"].as_str(), Some("apple-transaction" | "guest-layer-snapshot"))
            && f["nonBlackPixels"].as_u64().is_some_and(|n| n > 0)
            && f["nonTransparentPixels"].as_u64().is_some_and(|n| n > 0)
    }).collect()).unwrap_or_default();
    // Any valid guest frame dismisses the AppRunner overlay; color counters
    // stay informational (their thresholds do not match every SwiftUI color,
    // e.g. Color.blue's green channel exceeds the blue-pixel cutoff).
    let red_pixels = valid.iter().filter_map(|f| f["redPixels"].as_u64()).max().unwrap_or(0);
    let blue_pixels = valid.iter().filter_map(|f| f["bluePixels"].as_u64()).max().unwrap_or(0);
    let native_valid = report["frameDiagnostics"]["nativeValidFrameCount"].as_u64().unwrap_or(0);
    let first_frame = !valid.is_empty() || (report["mode"] == "managed" && native_valid > 0);
    let summary = j!({
        "guest": guest,
        "firstFrame": first_frame,
        "redPixels": red_pixels,
        "bluePixels": blue_pixels,
        "validFrames": valid.len(),
        "nativeValidFrameCount": native_valid,
        "firstFrameEvidence": if !valid.is_empty() { "recorded pixels" } else if first_frame { "native managed valid-frame count" } else { "none" },
        "launchOverlayDismissed": first_frame,
        "status": report["dyldBootstrap"]["status"],
        "lifecycleStage": rv["lifecycleStage"],
        "appExecuted": rv["appExecuted"],
        "entryWitnessExecuted": rv["entryWitnessExecuted"],
        "sceneCreated": rv["sceneCreated"],
        "windowCreated": rv["windowCreated"],
        "diagnosticTimedOut": rv["diagnosticTimedOut"],
        "signal": rv["signal"],
    });
    println!("==> launch verdict: {}", serde_json::to_string(&summary).unwrap());
    write(&out.join("verdict.json"), serde_json::to_string_pretty(&summary).unwrap())?;
    Ok(first_frame)
}

fn verify_report_target(report: &Value, expected: &str) -> Result<()> {
    if report["target"]["bundleId"] != expected {
        return Err(format!(
            "collected report belongs to {}, requested {expected}; evidence retained",
            report["target"]["bundleId"]
        ));
    }
    Ok(())
}

fn verify_report_fault(report: &Value) -> Result<()> {
    let bootstrap = &report["dyldBootstrap"];
    if bootstrap["signal"].as_u64().is_some_and(|s| s != 0) || bootstrap["scene"]["faulted"] == true
    {
        return Err(format!(
            "guest fault captured: status={}, signal={}; evidence retained",
            bootstrap["status"], bootstrap["signal"]
        ));
    }
    if report["managedGuestState"]["finished"] == true {
        return Err(format!(
            "guest terminated: status={}, signal={}; evidence retained",
            bootstrap["status"], bootstrap["signal"]
        ));
    }
    Ok(())
}

fn verify_guest_frame(report: &Value, first_frame: bool) -> Result<()> {
    if first_frame {
        return Ok(());
    }
    Err(format!(
        "guest did not present a valid frame: status={}; evidence retained",
        report["dyldBootstrap"]["status"]
    ))
}

fn is_on_device_installer_present(hdc: &Path, device: &str) -> bool {
    let Ok(output) = Command::new(hdc)
        .args(["-t", device, "shell", "bm", "dump", "-n", INSTALLER_BUNDLE])
        .output()
    else {
        return false;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let lower = text.to_ascii_lowercase();
    text.contains(INSTALLER_BUNDLE)
        && !lower.contains("error:")
        && !lower.contains("not found")
        && !lower.contains("failed to get")
}

fn zip_app_dir_to_temp_ipa(app_dir: &Path) -> Result<PathBuf> {
    use std::io::Write;
    let app_name = app_dir
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("invalid .app directory name")?;
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let out_path = std::env::temp_dir().join(format!("harmonios-cli-{ts}.ipa"));
    let file = fs::File::create(&out_path).map_err(|e| format!("create temp ipa: {e}"))?;
    let mut zip = zip::ZipWriter::new(std::io::BufWriter::with_capacity(4 * 1024 * 1024, file));
    let opts = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);

    fn walk(
        base: &Path,
        dir: &Path,
        prefix: &str,
        zip: &mut zip::ZipWriter<std::io::BufWriter<fs::File>>,
        opts: zip::write::FileOptions,
    ) -> Result<()> {
        for entry in fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))? {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            let member = format!("{prefix}/{rel}");
            if path.is_dir() {
                walk(base, &path, prefix, zip, opts)?;
            } else if path.is_file() {
                zip.start_file(&member, opts).map_err(|e| e.to_string())?;
                let bytes = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
                zip.write_all(&bytes).map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }

    walk(app_dir, app_dir, &format!("Payload/{app_name}"), &mut zip, opts)?;
    zip.finish().map_err(|e| e.to_string())?;
    Ok(out_path)
}

fn read_installer_cli_status(hdc: &Path, device: &str) -> Option<Value> {
    let output = Command::new(hdc)
        .args([
            "-t",
            device,
            "shell",
            "-b",
            INSTALLER_BUNDLE,
            "cat",
            "data/storage/el2/base/files/cli_status.json",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str::<Value>(trimmed).ok()
}

fn poll_installer_cli_job(
    hdc: &Path,
    device: &str,
    job_id: &str,
    timeout: Duration,
) -> Result<Value> {
    let start = Instant::now();
    let mut last_line = String::new();
    while start.elapsed() < timeout {
        if let Some(status) = read_installer_cli_status(hdc, device) {
            if status["jobId"].as_str() == Some(job_id) {
                let pct = status["progress"].as_u64().unwrap_or(0);
                let stage = status["stage"].as_str().unwrap_or("");
                let line = format!("[{pct}%] {stage}");
                if line != last_line && !stage.is_empty() {
                    println!("    {line}");
                    last_line = line;
                }
                if status["done"].as_bool() == Some(true) {
                    if status["ok"].as_bool() == Some(true) {
                        return Ok(status);
                    }
                    let err = status["error"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .or_else(|| status["stage"].as_str())
                        .unwrap_or("on-device installer job failed");
                    return Err(err.to_string());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Err(format!(
        "timed out after {}s waiting for {INSTALLER_BUNDLE} job {job_id}",
        timeout.as_secs()
    ))
}

fn install_via_on_device_installer(
    hdc: &Path,
    device: &str,
    source: &Path,
    launch: bool,
    timeout: Duration,
) -> Result<Value> {
    let (pkg_to_send, cleanup_temp, ext) = if source.is_dir() {
        println!("==> packing {} for on-device installer...", source.display());
        let tmp = zip_app_dir_to_temp_ipa(source)?;
        (tmp, true, ".ipa".to_string())
    } else {
        let ext = source
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_ascii_lowercase()))
            .unwrap_or_else(|| ".ipa".to_string());
        (source.to_path_buf(), false, ext)
    };

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let job_id = format!("cli-{ts}");
    let remote_rel = format!("data/storage/el2/base/files/work/{job_id}{ext}");
    let remote_abs = format!("/data/storage/el2/base/files/work/{job_id}{ext}");

    let _ = Command::new(hdc)
        .args([
            "-t",
            device,
            "shell",
            "-b",
            INSTALLER_BUNDLE,
            "mkdir",
            "-p",
            "data/storage/el2/base/files/work",
        ])
        .output();

    println!(
        "==> pushing {} to {INSTALLER_BUNDLE} on {device}...",
        source.display()
    );
    let send_res = super::run(
        Command::new(hdc)
            .args(["-t", device, "file", "send", "-b", INSTALLER_BUNDLE])
            .arg(&pkg_to_send)
            .arg(&remote_rel),
    );
    if cleanup_temp {
        let _ = fs::remove_file(&pkg_to_send);
    }
    send_res.map_err(|e| format!("failed to push package to {INSTALLER_BUNDLE}: {e}"))?;

    println!("==> triggering {INSTALLER_BUNDLE} (job {job_id})...");
    super::run(Command::new(hdc).args([
        "-t",
        device,
        "shell",
        "aa",
        "start",
        "-a",
        INSTALLER_ABILITY,
        "-b",
        INSTALLER_BUNDLE,
        "--ps",
        "autoInstallIpa",
        &remote_abs,
        "--ps",
        "cliJobId",
        &job_id,
        "--ps",
        "autoInstallLaunch",
        if launch { "true" } else { "false" },
    ]))
    .map_err(|e| format!("failed to launch {INSTALLER_BUNDLE}: {e}"))?;

    poll_installer_cli_job(hdc, device, &job_id, timeout)
}

fn run_installer_command(sub: &str, extra_arg: Option<&str>, o: &Options) -> Result<()> {
    let device_mgr = crate::device::DeviceManager::new()?;
    let device = device_mgr.resolve_deployment_device(o.device.as_deref())?;
    let hdc = &device_mgr.hdc_path;
    match sub {
        "status" => {
            let present = is_on_device_installer_present(hdc, &device);
            let last = if present {
                read_installer_cli_status(hdc, &device)
            } else {
                None
            };
            let out = j!({
                "device": device,
                "bundle": INSTALLER_BUNDLE,
                "installed": present,
                "lastJob": last,
            });
            println!("{}", serde_json::to_string_pretty(&out).unwrap());
            Ok(())
        }
        "deploy" => {
            let dist_dir = root().join("ohos-installer/dist");
            let mut versioned: Vec<(u64, std::path::PathBuf)> = fs::read_dir(&dist_dir)
                .ok()
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|e| {
                    let path = e.path();
                    let name = path.file_name()?.to_str()?;
                    let vcode = name
                        .strip_prefix("Installer-")?
                        .strip_suffix("-signed.hap")?
                        .parse::<u64>()
                        .ok()?;
                    Some((vcode, path))
                })
                .collect();
            versioned.sort_by_key(|(v, _)| *v);
            let hap = versioned
                .pop()
                .map(|(_, p)| p)
                .unwrap_or_else(|| dist_dir.join("Harmonios-Installer-ohos-signed.hap"));
            if !hap.is_file() {
                return Err(format!(
                    "signed installer HAP not found in {}; build it first with './ohos-installer/scripts/package_installer.sh --sign'",
                    dist_dir.display()
                ));
            }
            println!("==> deploying {} to {device}...", hap.display());
            let out = super::run(Command::new(hdc).args(["-t", &device, "install", "-r"]).arg(&hap))?;
            println!("{}", out.trim());
            Ok(())
        }
        "update-runtime" => {
            if !is_on_device_installer_present(hdc, &device) {
                return Err(format!(
                    "{INSTALLER_BUNDLE} is not installed on {device}; run 'harmonios installer deploy --device {device}' first"
                ));
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let job_id = format!("cli-{ts}");
            let timeout = o
                .timeout
                .as_deref()
                .map(|v| {
                    v.parse::<f64>()
                        .map(Duration::from_secs_f64)
                        .map_err(|_| "invalid --timeout".to_string())
                })
                .transpose()?
                .unwrap_or_else(|| Duration::from_secs(300));
            println!("==> triggering runtime update via {INSTALLER_BUNDLE} on {device} (job {job_id})...");
            super::run(Command::new(hdc).args([
                "-t",
                &device,
                "shell",
                "aa",
                "start",
                "-a",
                INSTALLER_ABILITY,
                "-b",
                INSTALLER_BUNDLE,
                "--ps",
                "cliAction",
                "updateRuntime",
                "--ps",
                "cliJobId",
                &job_id,
            ]))
            .map_err(|e| format!("failed to launch {INSTALLER_BUNDLE}: {e}"))?;
            let status = poll_installer_cli_job(hdc, &device, &job_id, timeout)?;
            println!(
                "==> runtime update finished on {device}: {}",
                status["stage"].as_str().unwrap_or("ok")
            );
            Ok(())
        }
        "import-ipsw" => {
            if !is_on_device_installer_present(hdc, &device) {
                return Err(format!(
                    "{INSTALLER_BUNDLE} is not installed on {device}; run 'harmonios installer deploy --device {device}' first"
                ));
            }
            let device_ipsw = extra_arg.ok_or(
                "import-ipsw requires the on-device .ipsw path (e.g. /storage/media/100/local/files/Docs/Download/com.huawei.hmos.browser/iPhone14,8_27.0_24A437_Restore.ipsw)",
            )?;
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let job_id = format!("cli-{ts}");
            let timeout = o
                .timeout
                .as_deref()
                .map(|v| {
                    v.parse::<f64>()
                        .map(Duration::from_secs_f64)
                        .map_err(|_| "invalid --timeout".to_string())
                })
                .transpose()?
                .unwrap_or_else(|| Duration::from_secs(1800));
            let sandbox_ipsw = if device_ipsw.starts_with("/data/storage/el2/base/") {
                device_ipsw.to_string()
            } else {
                let rel = format!("data/storage/el2/base/files/work/{job_id}.ipsw");
                let abs = format!("/data/storage/el2/base/files/work/{job_id}.ipsw");
                println!("==> staging on-device IPSW into {INSTALLER_BUNDLE} sandbox...");
                super::run(Command::new(hdc).args([
                    "-t",
                    &device,
                    "shell",
                    "-b",
                    INSTALLER_BUNDLE,
                    &format!("mkdir -p data/storage/el2/base/files/work && cp '{device_ipsw}' '{rel}' && chmod 666 '{rel}'"),
                ]))
                .map_err(|e| format!("failed to stage on-device IPSW: {e}"))?;
                abs
            };
            println!(
                "==> triggering on-device IPSW import & base-env upgrade on {device} (job {job_id})..."
            );
            super::run(Command::new(hdc).args([
                "-t",
                &device,
                "shell",
                "aa",
                "start",
                "-a",
                INSTALLER_ABILITY,
                "-b",
                INSTALLER_BUNDLE,
                "--ps",
                "cliAction",
                "importIpsw",
                "--ps",
                "autoInstallIpa",
                &sandbox_ipsw,
                "--ps",
                "cliJobId",
                &job_id,
            ]))
            .map_err(|e| format!("failed to launch {INSTALLER_BUNDLE}: {e}"))?;
            let status = poll_installer_cli_job(hdc, &device, &job_id, timeout)?;
            println!(
                "==> on-device IPSW import finished on {device}: {}",
                status["stage"].as_str().unwrap_or("ok")
            );
            Ok(())
        }
        "install-env" => {
            if !is_on_device_installer_present(hdc, &device) {
                return Err(format!(
                    "{INSTALLER_BUNDLE} is not installed on {device}; run 'harmonios installer deploy --device {device}' first"
                ));
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let job_id = format!("cli-{ts}");
            let timeout = o
                .timeout
                .as_deref()
                .map(|v| {
                    v.parse::<f64>()
                        .map(Duration::from_secs_f64)
                        .map_err(|_| "invalid --timeout".to_string())
                })
                .transpose()?
                .unwrap_or_else(|| Duration::from_secs(600));
            println!(
                "==> triggering base-env reinstall via {INSTALLER_BUNDLE} on {device} (job {job_id})..."
            );
            super::run(Command::new(hdc).args([
                "-t",
                &device,
                "shell",
                "aa",
                "start",
                "-a",
                INSTALLER_ABILITY,
                "-b",
                INSTALLER_BUNDLE,
                "--ps",
                "cliAction",
                "installEnv",
                "--ps",
                "cliJobId",
                &job_id,
            ]))
            .map_err(|e| format!("failed to launch {INSTALLER_BUNDLE}: {e}"))?;
            let status = poll_installer_cli_job(hdc, &device, &job_id, timeout)?;
            println!(
                "==> base-env install finished on {device}: {}",
                status["stage"].as_str().unwrap_or("ok")
            );
            Ok(())
        }
        "factory-reset" => {
            if !is_on_device_installer_present(hdc, &device) {
                return Err(format!(
                    "{INSTALLER_BUNDLE} is not installed on {device}; run 'harmonios installer deploy --device {device}' first (or use 'harmonios factory-reset --device {device}' directly)"
                ));
            }
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let job_id = format!("cli-{ts}");
            let timeout = o
                .timeout
                .as_deref()
                .map(|v| {
                    v.parse::<f64>()
                        .map(Duration::from_secs_f64)
                        .map_err(|_| "invalid --timeout".to_string())
                })
                .transpose()?
                .unwrap_or_else(|| Duration::from_secs(120));
            println!(
                "==> triggering factory reset via {INSTALLER_BUNDLE} on {device} (job {job_id})..."
            );
            super::run(Command::new(hdc).args([
                "-t",
                &device,
                "shell",
                "aa",
                "start",
                "-a",
                INSTALLER_ABILITY,
                "-b",
                INSTALLER_BUNDLE,
                "--ps",
                "cliAction",
                "factoryReset",
                "--ps",
                "cliJobId",
                &job_id,
            ]))
            .map_err(|e| format!("failed to launch {INSTALLER_BUNDLE}: {e}"))?;
            let status = poll_installer_cli_job(hdc, &device, &job_id, timeout)?;
            println!(
                "==> factory reset finished on {device}: {}",
                status["stage"].as_str().unwrap_or("ok")
            );
            Ok(())
        }
        _ => Err(format!(
            "unknown installer subcommand: {sub} (expected status, update-runtime, factory-reset, import-ipsw, install-env, or deploy)\n{HELP}"
        )),
    }
}

fn run_factory_reset(o: &Options) -> Result<()> {
    let device_mgr = crate::device::DeviceManager::new()?;
    let device = device_mgr.resolve_deployment_device(o.device.as_deref())?;
    let hdc = &device_mgr.hdc_path;
    let host = o.host.as_deref().unwrap_or(HOST_BUNDLE);

    println!("==> stopping {host} on {device}...");
    let _ = Command::new(hdc)
        .args(["-t", &device, "shell", "aa", "force-stop", host])
        .output();
    std::thread::sleep(Duration::from_millis(400));

    println!("==> resetting iOS mutable data & caches in {host} sandbox on {device}...");
    let out = super::run(Command::new(hdc).args([
        "-t",
        &device,
        "shell",
        "-b",
        host,
        FACTORY_RESET_SANDBOX_SCRIPT,
    ]))?;
    if out.contains("FACTORY_RESET_NO_IOS_ROOT") {
        return Err(format!(
            "ios-root not found in {host} sandbox on {device}; install the iOS environment first"
        ));
    }
    if !out.contains("FACTORY_RESET_OK") {
        return Err(format!("factory reset failed on {device}: {}", out.trim()));
    }
    println!("==> factory reset completed on {device} (sysroot and OS firmware preserved).");

    if o.launch {
        println!("==> launching HarmoniosAbility on {device}...");
        super::run(Command::new(hdc).args([
            "-t",
            &device,
            "shell",
            "aa",
            "start",
            "-a",
            "HarmoniosAbility",
            "-b",
            host,
        ]))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_failures_belong_to_the_latest_matching_attempt() {
        let failed = "11-27 00:00:00.000 17 17 E domain/ManagedGuestStartup: module=guest_a event={\"phase\":\"failed\",\"reason\":\"guest-session-capacity\",\"deviceMillis\":100}";
        let retry = "11-27 00:00:01.000 17 17 I domain/ManagedGuestStartup: module=guest_a event={\"phase\":\"begin\",\"deviceMillis\":200}";
        assert!(managed_startup_error(failed, "guest_a", 17, 100).unwrap().contains("two guest sessions"));
        assert!(managed_startup_error(failed, "guest_b", 17, 0).is_none());
        assert!(managed_startup_error(failed, "guest_a", 18, 0).is_none());
        assert!(managed_startup_error(failed, "guest_a", 17, 101).is_none());
        assert!(managed_startup_error(&format!("{failed}\n{retry}"), "guest_a", 17, 0).is_none());
    }

    #[test]
    fn a_bootstrap_report_without_guest_pixels_is_a_failure() {
        let report = j!({"dyldBootstrap": {"status": "code-signature-entitlements-missing",
                                            "signal": 0}});
        verify_report_fault(&report).unwrap();
        assert!(verify_guest_frame(&report, false).unwrap_err().contains("code-signature-entitlements-missing"));
        assert!(verify_guest_frame(&report, true).is_ok());
    }

    fn options(s: &[&str]) -> Result<Options> {
        Options::parse(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn factory_reset_script_preserves_sysroot_and_wipes_mutable_state() {
        assert!(!FACTORY_RESET_SANDBOX_SCRIPT.contains("sysroot"));
        assert!(!FACTORY_RESET_SANDBOX_SCRIPT.contains("ios-root/System"));
        assert!(!FACTORY_RESET_SANDBOX_SCRIPT.contains("Application Support"));
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$V/mobile"));
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$V/containers/Data"));
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$V/containers/Bundle/Application"));
        assert!(
            !FACTORY_RESET_SANDBOX_SCRIPT.contains("$F/vk_cache"),
            "factory-reset preserves compiled Vulkan pipeline cache to avoid first-boot shader stalls"
        );
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("FACTORY_RESET_OK"));
        assert!(
            !FACTORY_RESET_SANDBOX_SCRIPT.contains('\n'),
            "hdc shell -b mangles multiline scripts; keep factory reset single-line"
        );
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$V/db/biome"));
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$V/db/CoreDuet"));
        assert!(FACTORY_RESET_SANDBOX_SCRIPT.contains("$F/crashes"));
        let custom = factory_reset_sandbox_script(Some("vms/ios-my5bjd92/ios-root"));
        assert!(custom.contains("R='vms/ios-my5bjd92/ios-root';"));
        assert!(!custom.contains('\n'));
        assert!(!custom.contains("active_vm.json"));
        let parsed = options(&["--device", "10.0.0.140:37269", "--launch"]).unwrap();
        assert_eq!(parsed.device.as_deref(), Some("10.0.0.140:37269"));
        assert!(parsed.launch);
    }
    #[test]
    fn managed_debug_rejects_foreign_or_stale_identity_and_preserves_faults() {
        let row = j!({"found":true,"hostPid":7,"handle":1000,"sourceImageUuid":"abc",
            "validFrameCount":1,"running":true,"finished":false,"appExecuted":true,
            "status":"running","terminalSignal":0});
        let line = format!("11-20 00:01:02.123 7 8 I domain/ManagedGuestState: guest=org.example.a module=guest_a state={row}");
        let state = managed_state(&line, "org.example.a", "guest_a", "abc", 7).unwrap();
        let report = managed_report_from_state(&line, "org.example.a", "guest_a", "abc", 7, &state).unwrap();
        assert_eq!(report["frameDiagnostics"]["nativeValidFrameCount"],1);
        assert!(verify_report_fault(&report).is_ok());
        assert!(managed_state(&line,"org.example.b","guest_a","abc",7).is_none());
        assert!(managed_state(&line,"org.example.a","guest_b","abc",7).is_none());
        assert!(managed_state(&line,"org.example.a","guest_a","other",7).is_none());
        assert!(managed_state(&line,"org.example.a","guest_a","abc",9).is_none());
        let mut fault=row.clone();fault["finished"]=j!(true);fault["terminalSignal"]=j!(5);
        let line=format!("{line}\n11-20 00:01:03.123 7 8 I domain/ManagedGuestState: guest=org.example.a module=guest_a state={fault}");
        let state = managed_state(&line, "org.example.a", "guest_a", "abc", 7).unwrap();
        let report = managed_report_from_state(&line, "org.example.a", "guest_a", "abc", 7, &state).unwrap();
        assert!(verify_report_fault(&report).is_err());
    }
    #[test]
    fn forwards_screenshot_suppression_to_device_collection() {
        let options = options(&["--no-screenshot"]).unwrap();
        assert!(options
            .device_args(Path::new("evidence"))
            .iter()
            .any(|a| a == "--no-screenshot"));
    }
    #[test]
    fn captured_guest_fault_is_not_a_success_exit() {
        assert!(verify_report_fault(&j!({"dyldBootstrap":{"signal":5}})).is_err());
        assert!(
            verify_report_fault(&j!({"dyldBootstrap":{"signal":0,"scene":{"faulted":true}}}))
                .is_err()
        );
        assert!(verify_report_fault(&j!({
            "dyldBootstrap":{"signal":0},
            "managedGuestState":{"finished":true}
        })).is_err());
        assert!(verify_report_fault(&j!({"dyldBootstrap":{"signal":0}})).is_ok());
    }
    #[test]
    fn report_must_belong_to_requested_app() {
        let report = j!({"target":{"bundleId":"org.example.a"}});
        assert!(verify_report_target(&report, "org.example.a").is_ok());
        assert!(verify_report_target(&report, "org.example.b").is_err());
        assert!(verify_report_target(&j!({}), "org.example.a").is_err());
    }
    #[test]
    fn rejects_unsafe_ids() {
        for id in ["", "../app", "a/b", "a;id", "a..b", ".a", "a."] {
            assert!(valid_id(id).is_err(), "{id}");
        }
        assert!(valid_id("org.harmonios.contentmatrix.b").is_ok());
    }
    #[test]
    fn rejects_ambiguous_or_incomplete_options() {
        for a in [
            vec!["--device"],
            vec!["--output", "--fast"],
            vec!["--fast", "--rebuild"],
            vec!["--launch", "--no-launch"],
            vec!["--via-installer", "--local"],
            vec!["--unknown"],
            vec!["--timeout", "NaN"],
            vec!["--timeout", "0"],
        ] {
            assert!(options(&a).is_err(), "{a:?}");
        }
    }
    #[test]
    fn forwards_device_selection_and_output() {
        let o = options(&[
            "--device",
            "phone",
            "--bundle",
            "my.host",
            "--timeout",
            "12",
            "--fast",
        ])
        .unwrap();
        let args = o.device_args(Path::new("evidence"));
        assert!(args.windows(2).any(|w| w == ["--device", "phone"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--ability", "HarmoniosSpecifiedAbility"]));
        assert!(o.fast);
    }

    #[test]
    fn registered_guest_launch_preserves_other_processes() {
        let deployment = j!({"moduleName":"guest_demo_12345678","abilityName":"GuestAbility","hostBundle":HOST_BUNDLE,"hap":"/tmp/guest.hap"});
        let [stop, start] = guest_launch_args(&deployment, Some("phone")).unwrap();
        assert_eq!(
            stop,
            [
                "hdc",
                "-t",
                "phone",
                "shell",
                "power-shell",
                "wakeup"
            ]
        );
        assert_eq!(
            start,
            [
                "hdc",
                "-t",
                "phone",
                "shell",
                "aa",
                "start",
                "-b",
                HOST_BUNDLE,
                "-m",
                "guest_demo_12345678",
                "-a",
                "GuestAbility",
            ]
        );
    }

    #[test]
    fn native_setup_accepts_only_supported_components() {
        assert_eq!(
            super::super::native_install::component("ioscache").unwrap(),
            "ioscache"
        );
        assert!(super::super::native_install::component("launcher").is_err());
    }

    #[test]
    fn setup_options_keep_device_output_and_force() {
        let o = options(&["--device", "phone", "--output", "setup-evidence", "--force"]).unwrap();
        assert_eq!(o.device.as_deref(), Some("phone"));
        assert_eq!(o.output.as_deref(), Some("setup-evidence"));
        assert!(o.force);
    }

    #[test]
    fn independent_debug_defaults_to_240_seconds_and_allows_override() {
        assert_eq!(debug_timeout(&Options::default()).unwrap(), Duration::from_secs(240));
        let o = options(&["--timeout", "12.5"]).unwrap();
        assert_eq!(debug_timeout(&o).unwrap(), Duration::from_secs_f64(12.5));
    }

    #[test]
    fn debug_collect_can_pin_the_launching_host_process() {
        let o = options(&["--pid", "18361"]).unwrap();
        assert_eq!(o.pid, Some(18361));
        assert!(options(&["--pid", "0"]).is_err());
    }

    #[test]
    fn independent_report_path_uses_registered_module() {
        let entry = j!({"moduleName":"guest_demo_12345678"});
        assert_eq!(
            guest_report_remote(&entry).unwrap(),
            "data/storage/el2/base/haps/guest_demo_12345678/files/compat-report.json"
        );
        assert!(guest_report_remote(&j!({"moduleName":"harmonios"})).is_err());
    }

    #[test]
    fn debug_run_rejects_stale_reports_but_collect_accepts_current_guest() {
        let report = j!({"timestamp":100,"target":{"bundleId":"org.example.app"},
            "dyldBootstrap":{"status":"completed"}});
        assert!(debug_report_ready(&report, "org.example.app", 100, false));
        assert!(!debug_report_ready(&report, "org.example.app", 101, false));
        assert!(debug_report_ready(&report, "org.example.app", 101, true));
        let without_timestamp = j!({"target":{"bundleId":"org.example.app"},
            "dyldBootstrap":{"status":"completed"}});
        assert!(debug_report_ready(&without_timestamp, "org.example.app", 101, true));
        assert!(!debug_report_ready(&without_timestamp, "org.example.app", 101, false));
        assert!(!debug_report_ready(&report, "org.example.other", 100, true));
        assert!(!debug_report_ready(
            &j!({"timestamp":100,"target":{"bundleId":"org.example.app"},
                "dyldBootstrap":{"status":""}}),
            "org.example.app",
            100,
            true
        ));
    }

    #[test]
    fn debug_run_fails_fast_on_current_layout_mismatch() {
        let report = j!({"timestamp":100,"target":{"bundleId":"org.example.app"},
            "targetImage":{"status":"layout-mismatch"},"dyldBootstrap":{"status":""}});
        assert!(debug_target_image_error(&report, "org.example.app", 100, false).is_some());
        assert!(debug_target_image_error(&report, "org.example.app", 101, false).is_none());
        assert!(debug_target_image_error(&report, "org.example.other", 100, true).is_none());
        assert!(debug_target_image_error(&report, "org.example.app", 101, true).is_some());
    }
}
