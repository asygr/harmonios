use super::{JobInner, OhosInstallerEngine, MAX_LOGS};
use harmonios_converter::toolkit::CANCELLED_ERR;
use std::fs;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

impl OhosInstallerEngine {
    pub(super) fn is_hdc_session_dropped(err: &str) -> bool {
        let lower = err.to_ascii_lowercase();
        lower.contains("session not found")
            || lower.contains("connectkey not found")
            || lower.contains("no any connected target")
            || lower.contains("target not found")
            || lower.contains("device not found")
            || lower.contains("is not connected")
            || lower.contains("not connected")
            || lower.contains("connection refused")
            || lower.contains("send to daemon failed")
            || lower.contains("broken pipe")
            || lower.contains("connection reset")
            || lower.contains("unexpected eof")
            || lower.contains("early eof")
            || lower.contains("channel closed")
    }

    pub(super) fn run_hdc_once(
        hdc: &muka_hdc::EmbeddedHdc,
        target: Option<&str>,
        args: &[&str],
    ) -> Result<String, String> {
        let out = hdc.run(target, args)?;
        let trimmed = out.trim();
        if trimmed.starts_with("[Fail]") {
            return Err(trimmed.to_string());
        }
        Ok(out)
    }

    pub(super) fn run_hdc(&self, target: Option<&str>, args: &[&str]) -> Result<String, String> {
        let hdc = muka_hdc::EmbeddedHdc::global(Some(self.files_dir.join(".harmony")))?;
        match Self::run_hdc_once(&hdc, target, args) {
            Ok(out) => Ok(out),
            Err(first_err) => {
                let Some(addr) = target.map(str::trim).filter(|s| !s.is_empty()) else {
                    return Err(first_err);
                };
                if args.first().copied() == Some("tconn")
                    || !Self::is_hdc_session_dropped(&first_err)
                {
                    return Err(first_err);
                }

                // Wireless debugging TCP sessions can idle-timeout or drop during long
                // CPU-heavy compilation/signing phases (e.g. Pass 3 iossystm.hsp build).
                // Serialize reconnect attempts and transparently retry the command once.
                let _reconn_guard = self.hdc_reconnect_lock.lock().ok();
                // Another concurrent thread may have already reconnected while we waited.
                if let Ok(out) = Self::run_hdc_once(&hdc, Some(addr), args) {
                    return Ok(out);
                }

                self.push_log(format!(
                    "[HDC] 无线调试会话断开 ({first_err})，正在自动重连 {addr}..."
                ));
                let backoffs_ms = [300u64, 800, 1500];
                let mut reconnected = false;
                let mut last_reconn_err = String::new();
                for (attempt, delay_ms) in backoffs_ms.iter().enumerate() {
                    if self.job_cancel.load(Ordering::Relaxed) {
                        return Err(CANCELLED_ERR.to_string());
                    }
                    match Self::run_hdc_once(&hdc, None, &["tconn", addr]) {
                        Ok(_) => {
                            reconnected = true;
                            break;
                        }
                        Err(e) => {
                            last_reconn_err = e;
                            if attempt + 1 < backoffs_ms.len() {
                                std::thread::sleep(Duration::from_millis(*delay_ms));
                            }
                        }
                    }
                }
                if !reconnected {
                    if let Ok(mut d) = self.device.lock() {
                        d.connected = false;
                        d.last_error = format!("无线调试会话断开且自动重连失败: {last_reconn_err}");
                    }
                    return Err(format!(
                        "无线调试会话断开（{first_err}），自动重连 {addr} 失败（{last_reconn_err}），请检查系统「无线调试」开关与端口后重试"
                    ));
                }

                self.push_log(format!("[HDC] 自动重连 {addr} 成功，继续执行..."));
                Self::run_hdc_once(&hdc, Some(addr), args)
            }
        }
    }

    pub(super) fn push_log(&self, line: impl Into<String>) {
        if let Ok(mut job) = self.job.lock() {
            if job.logs.len() >= MAX_LOGS {
                job.logs.pop_front();
            }
            job.logs.push_back(line.into());
        }
    }

    pub(super) fn capture_cli_status(job: &JobInner) -> Option<serde_json::Value> {
        if job.cli_job_id.is_empty() {
            return None;
        }
        Some(serde_json::json!({
            "jobId": job.cli_job_id,
            "kind": job.kind,
            "running": job.running,
            "done": job.done,
            "ok": job.ok,
            "cancelled": job.cancelled,
            "progress": job.progress,
            "stage": job.stage,
            "error": job.error,
            "bundleId": job.bundle_id,
            "appName": job.app_name,
            "moduleName": job.module_name,
            "abilityName": job.ability_name,
        }))
    }

    pub(super) fn write_cli_status(&self, mut payload: serde_json::Value) {
        let updated_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let version_code = self
            .device
            .lock()
            .ok()
            .map(|d| d.version_code)
            .unwrap_or(0);
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("versionCode".into(), serde_json::json!(version_code));
            obj.insert("updatedAt".into(), serde_json::json!(updated_at));
        }
        let dst = self.files_dir.join("cli_status.json");
        let tmp = self.files_dir.join("cli_status.json.tmp");
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            if fs::write(&tmp, bytes).is_ok() {
                let _ = fs::rename(&tmp, &dst);
            }
        }
    }

    pub(super) fn is_repetitive_progress_line(line: &str) -> bool {
        line.contains("写入 RootFS (")
            || line.contains("解压 SystemOS (")
            || line.contains("解密 SystemOS (")
            || line.contains("解密 RootFS (")
    }

    pub(super) fn set_progress(&self, progress: u8, stage: impl Into<String>) {
        let s = stage.into();
        let cli_payload = if let Ok(mut job) = self.job.lock() {
            job.progress = progress.min(100);
            job.stage = s.clone();
            let entry = format!("[{progress}%] {s}");
            if Self::is_repetitive_progress_line(&entry)
                && job
                    .logs
                    .back()
                    .is_some_and(|prev| Self::is_repetitive_progress_line(prev))
            {
                if let Some(last) = job.logs.back_mut() {
                    *last = entry;
                }
            } else {
                if job.logs.len() >= MAX_LOGS {
                    job.logs.pop_front();
                }
                job.logs.push_back(entry);
            }
            Self::capture_cli_status(&job)
        } else {
            None
        };
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
    }

    pub(super) fn begin_job(&self, kind: &str, stage: &str) -> Result<(), String> {
        let job_id_path = self.files_dir.join("cli_job_id.txt");
        let cli_job_id = fs::read_to_string(&job_id_path)
            .ok()
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let _ = fs::remove_file(&job_id_path);
        let cli_payload = {
            let mut job = self.job.lock().map_err(|e| e.to_string())?;
            if job.running {
                return Err(format!("已有任务正在运行: {}", job.kind));
            }
            job.running = true;
            job.kind = kind.to_string();
            job.stage = stage.to_string();
            job.progress = 1;
            job.done = false;
            job.ok = false;
            job.cancelled = false;
            job.error.clear();
            job.logs.clear();
            job.logs.push_back(format!("[1%] {stage}"));
            job.cli_job_id = cli_job_id;
            job.bundle_id.clear();
            job.app_name.clear();
            job.module_name.clear();
            job.ability_name.clear();
            Self::capture_cli_status(&job)
        };
        self.job_cancel.store(false, Ordering::SeqCst);
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
        Ok(())
    }

    pub fn cancel_current_job(&self) {
        self.job_cancel.store(true, Ordering::SeqCst);
        self.huawei_cancel.store(true, Ordering::SeqCst);
        if let Ok(mut job) = self.job.lock() {
            if job.running {
                job.stage = "正在取消...".to_string();
                if job.logs.len() >= MAX_LOGS {
                    job.logs.pop_front();
                }
                job.logs.push_back("[CANCEL] 用户请求取消当前任务...".to_string());
            }
        }
    }

    pub(super) fn check_job_cancelled(&self) -> Result<(), String> {
        if self.job_cancel.load(Ordering::Relaxed) {
            Err(CANCELLED_ERR.to_string())
        } else {
            Ok(())
        }
    }

    pub(super) fn emit_hilog_event(status: &str, detail: &str) {
        #[cfg(target_env = "ohos")]
        {
            use std::ffi::CString;
            extern "C" {
                fn OH_LOG_Print(
                    log_type: u32,
                    level: u32,
                    domain: u32,
                    tag: *const std::os::raw::c_char,
                    fmt: *const std::os::raw::c_char,
                    ...
                ) -> std::os::raw::c_int;
            }
            let tag = CString::new("HarmoniosInstallerEvent").unwrap();
            let fmt = CString::new("status=%{public}s detail=%{public}s").unwrap();
            let st = CString::new(status.replace('\0', " ")).unwrap();
            let dt = CString::new(detail.replace('\0', " ").chars().take(400).collect::<String>()).unwrap();
            let level: u32 = if status == "failed" { 6 } else { 4 }; // LOG_ERROR=6, LOG_INFO=4
            unsafe {
                OH_LOG_Print(0, level, 0x484d, tag.as_ptr(), fmt.as_ptr(), st.as_ptr(), dt.as_ptr());
            }
        }
        #[cfg(not(target_env = "ohos"))]
        {
            let _ = (status, detail);
        }
    }

    pub(super) fn finish_job(&self, res: Result<String, String>) {
        let was_cancelled = self.job_cancel.load(Ordering::SeqCst);
        let cli_payload = if let Ok(mut job) = self.job.lock() {
            job.running = false;
            job.done = true;
            match res {
                Ok(msg) => {
                    job.ok = true;
                    job.cancelled = false;
                    job.progress = 100;
                    job.stage = msg.clone();
                    job.logs.push_back(format!("[100%] {msg}"));
                    Self::emit_hilog_event("done", &msg);
                }
                Err(err) if was_cancelled || err == CANCELLED_ERR || err.contains(CANCELLED_ERR) => {
                    job.ok = false;
                    job.cancelled = true;
                    job.error = CANCELLED_ERR.to_string();
                    job.stage = "已取消安装".to_string();
                    job.logs.push_back("[CANCELLED] 任务已取消".to_string());
                    Self::emit_hilog_event("cancelled", CANCELLED_ERR);
                }
                Err(err) => {
                    job.ok = false;
                    job.cancelled = false;
                    job.error = err.clone();
                    job.stage = format!("失败: {err}");
                    job.logs.push_back(format!("[ERROR] {err}"));
                    Self::emit_hilog_event("failed", &err);
                }
            }
            Self::capture_cli_status(&job)
        } else {
            None
        };
        if let Some(payload) = cli_payload {
            self.write_cli_status(payload);
        }
    }

    /// If `raw_addr` uses a local interface IP of this device (or `localhost`),
    /// transparently rewrite it to `127.0.0.1:<port>` so local debugging stays
    /// fast and survives Wi-Fi IP changes.
    pub(super) fn normalize_local_hdc_addr(raw_addr: &str) -> String {
        let trimmed = raw_addr.trim();
        let Some((host, port)) = trimmed.rsplit_once(':') else {
            return trimmed.to_string();
        };
        if port.is_empty() || !port.chars().all(|c| c.is_ascii_digit()) {
            return trimmed.to_string();
        }
        let host_clean = host.trim().trim_start_matches('[').trim_end_matches(']');
        if host_clean == "127.0.0.1" {
            return format!("127.0.0.1:{port}");
        }
        if host_clean.eq_ignore_ascii_case("localhost") || host_clean == "::1" {
            return format!("127.0.0.1:{port}");
        }
        if let Ok(ip) = host_clean.parse::<std::net::IpAddr>() {
            if ip.is_loopback() || std::net::UdpSocket::bind((ip, 0)).is_ok() {
                return format!("127.0.0.1:{port}");
            }
        }
        trimmed.to_string()
    }
}
