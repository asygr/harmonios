//! One-click HarmonyOS debug auto-signing via Huawei Account OAuth + AGC IDE APIs.
//!
//! Mirrors the official DevEco Studio automatic-signing flow (also documented in
//! community open-source tools like `guantw/HapSign`):
//! 1. Bind a temporary `127.0.0.1:<port>` loopback HTTP callback server
//!    (handling CORS + Chrome/Edge Private Network Access preflight).
//! 2. Open the user's system browser to Huawei's DevEco IDE OAuth page:
//!    `https://devecostudio.huawei.com/console/DevEcoIDE/apply?port=<port>&appid=1007&code=<csrf>`
//! 3. Receive `tempToken` + `siteId` on the loopback callback, verify CSRF `code`,
//!    and redirect browser to `loginSuccess`.
//! 4. Exchange `tempToken -> jwtToken -> accessToken + uid + userName` and cache locally.
//! 5. Using the user's local EC P-256 `.p12` + `.csr`:
//!    - Query `teamId` & best-effort sign personal developer agreement
//!    - Upload CSR to `cert/add` and download `.cer` via `objects/url/reapply`
//!    - Register the connected device's UDID (`device/add`) & look up `deviceId`
//!    - Request an IDE debug test profile (`ide/test/provision/add`) — requires ZERO manual
//!      AGC app creation — download `.p7b` via `reapply`, and delete the temporary remote
//!      profile entry so the account's remote quota stays clean.

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DEFAULT_AUTH_BASE_URL: &str = "https://devecostudio.huawei.com";
pub const DEFAULT_CLOUD_BASE_URL: &str = "https://connect-api.cloud.huawei.com";

const LOGIN_AUTH_PATH: &str = "/console/DevEcoIDE/apply";
const LOGIN_SUCCESS_PATH: &str = "/console/DevEcoIDE/loginSuccess";
const TEMP_TOKEN_CHECK_PATH: &str = "/authrouter/auth/api/temptoken/check";
const JWT_TOKEN_CHECK_PATH: &str = "/authrouter/auth/api/jwToken/check";
const API_AGREEMENT: &str = "/authrouter/unrealname/agreement";

const API_USER_TEAM: &str = "/api/ups/user-permission-service/v1/user-team-list";
const API_CERT_LIST: &str = "/api/cps/harmony-cert-manage/v1/cert/list";
const API_CERT_ADD: &str = "/api/cps/harmony-cert-manage/v1/cert/add";
const API_CERT_DELETE: &str = "/api/cps/harmony-cert-manage/v1/cert/delete";
const API_DEVICE_LIST: &str = "/api/cps/device-manage/v1/device/list";
const API_DEVICE_ADD: &str = "/api/cps/device-manage/v1/device/add";
const API_PROVISION_LIST: &str = "/api/cps/provision-manage/v1/provision/list";
const API_TEST_PROVISION_ADD: &str = "/api/cps/provision-manage/v1/ide/test/provision/add";
const API_PROVISION_DELETE: &str = "/api/cps/provision-manage/v1/provision/delete";
const API_REAPPLY_URL: &str = "/api/amis/app-manage/v1/objects/url/reapply";

const APP_ID: &str = "1007";
const LOGIN_PROTOCOL_VERSION: &str = "5.0.5";
const USER_AGENT: &str = "Chrome/49.0.2623.75";
const ACCEPT_LANGUAGE: &str = "zh-CN";

const ERR_TOKEN_INVALID: i64 = 4000;
const ERR_CERT_EXCEED_LIMIT: &str = "205389872";
const ERR_DEVICE_DUPLICATE: &str = "205389857";
const ERR_DEVICE_UDID_DUPLICATE: &str = "205389858";
const ERR_PROVISION_EXCEED_LIMIT_1: &str = "205389938";
const ERR_PROVISION_EXCEED_LIMIT_2: &str = "205389845";

const MAX_CALLBACK_BODY_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug)]
pub struct HuaweiEndpoints {
    pub auth_base_url: String,
    pub cloud_base_url: String,
}

impl HuaweiEndpoints {
    pub fn production() -> Self {
        Self {
            auth_base_url: DEFAULT_AUTH_BASE_URL.to_string(),
            cloud_base_url: DEFAULT_CLOUD_BASE_URL.to_string(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuaweiTokenCache {
    pub access_token: String,
    pub refresh_token: String,
    pub jwt_token: String,
    pub user_id: String,
    pub user_name: String,
    pub national_code: String,
    pub real_name: bool,
    pub site: String,
    pub updated_at_epoch: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HuaweiAuthStatus {
    pub authenticated: bool,
    pub user_name: String,
    pub user_id: String,
    pub real_name: bool,
    pub site: String,
    pub updated_at_epoch: u64,
}

impl HuaweiAuthStatus {
    pub fn logged_out() -> Self {
        Self {
            authenticated: false,
            user_name: String::new(),
            user_id: String::new(),
            real_name: false,
            site: String::new(),
            updated_at_epoch: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoopbackCallbackResult {
    pub temp_token: String,
    pub site: String,
}

#[derive(Clone, Debug)]
pub struct AutoSignResult {
    pub cer_path: PathBuf,
    pub p7b_path: PathBuf,
    pub team_id: String,
    pub cert_id: String,
    pub device_id: String,
    pub user_name: String,
    pub user_id: String,
    pub reused_cached_auth: bool,
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn generate_csrf_code() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id() as u128;
    // Mix timestamp, PID, and stack pointer address for a 32-hex CSRF token
    let ptr = (&nanos as *const u128) as usize as u128;
    let hi = nanos.wrapping_mul(6364136223846793005).wrapping_add(pid);
    let lo = (nanos ^ (ptr << 17)).wrapping_mul(1442695040888963407);
    format!("{:016x}{:016x}", hi as u64, lo as u64)
}

pub fn map_site_id(site_id: &str) -> String {
    match site_id.trim() {
        "5" | "SG" => "SG".into(),
        "7" | "DE" => "DE".into(),
        "8" | "RU" => "RU".into(),
        _ => "CN".into(),
    }
}

pub fn load_token_cache(path: &Path) -> Option<HuaweiTokenCache> {
    let raw = fs::read_to_string(path).ok()?;
    let cache: HuaweiTokenCache = serde_json::from_str(&raw).ok()?;
    if cache.access_token.is_empty() || cache.jwt_token.is_empty() || cache.user_id.is_empty() {
        return None;
    }
    Some(cache)
}

pub fn save_token_cache(path: &Path, cache: &HuaweiTokenCache) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建认证缓存目录失败: {e}"))?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_string_pretty(cache).map_err(|e| e.to_string())?;
    fs::write(&tmp, data).map_err(|e| format!("写入认证缓存失败: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| format!("保存认证缓存失败: {e}"))?;
    Ok(())
}

pub fn clear_token_cache(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn auth_status_from_cache(path: &Path) -> HuaweiAuthStatus {
    match load_token_cache(path) {
        Some(c) => HuaweiAuthStatus {
            authenticated: true,
            user_name: c.user_name,
            user_id: c.user_id,
            real_name: c.real_name,
            site: c.site,
            updated_at_epoch: c.updated_at_epoch,
        },
        None => HuaweiAuthStatus::logged_out(),
    }
}

/// Dual-stack loopback HTTP server bound to `127.0.0.1:<port>` and (best-effort) `[::1]:<port>`.
/// Binding both IPv4 and IPv6 ensures `http://localhost:<port>/callback` succeeds on Windows/macOS
/// regardless of whether the browser resolves `localhost` to `127.0.0.1` or `::1`.
pub struct LoopbackOAuthServer {
    ipv4: TcpListener,
    ipv6: Option<TcpListener>,
    port: u16,
}

impl LoopbackOAuthServer {
    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn has_ipv6(&self) -> bool {
        self.ipv6.is_some()
    }
}

/// Bind a dual-stack loopback HTTP server on `127.0.0.1:<port>` (+ `[::1]:<port>` when available)
/// and return `(server, auth_url, csrf_code)`.
pub fn bind_loopback_oauth(
    endpoints: &HuaweiEndpoints,
) -> Result<(LoopbackOAuthServer, String, String), String> {
    let mut chosen: Option<(TcpListener, Option<TcpListener>, u16)> = None;
    for _ in 0..6 {
        let v4 = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .map_err(|e| format!("无法绑定本机 OAuth 回调端口: {e}"))?;
        let port = v4
            .local_addr()
            .map_err(|e| format!("读取本地回调端口失败: {e}"))?
            .port();
        if let Ok(v6) = TcpListener::bind((std::net::Ipv6Addr::LOCALHOST, port)) {
            chosen = Some((v4, Some(v6), port));
            break;
        }
        if chosen.is_none() {
            chosen = Some((v4, None, port));
        }
    }
    let (ipv4, ipv6, port) = chosen.ok_or_else(|| "无法绑定本机 OAuth 回调端口".to_string())?;
    let csrf = generate_csrf_code();
    let auth_url = format!(
        "{}{}?port={}&appid={}&code={}",
        endpoints.auth_base_url.trim_end_matches('/'),
        LOGIN_AUTH_PATH,
        port,
        APP_ID,
        csrf
    );
    Ok((LoopbackOAuthServer { ipv4, ipv6, port }, auth_url, csrf))
}

/// Wait for Huawei OAuth callback on `server` (accepting both IPv4 `127.0.0.1` and IPv6 `[::1]`),
/// supporting CORS/PNA preflight, GET query params, and POST form/JSON/multipart bodies.
pub fn wait_for_loopback_callback(
    server: LoopbackOAuthServer,
    endpoints: &HuaweiEndpoints,
    expected_code: &str,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<LoopbackCallbackResult, String> {
    server
        .ipv4
        .set_nonblocking(true)
        .map_err(|e| format!("配置 IPv4 回调监听失败: {e}"))?;
    if let Some(ref v6) = server.ipv6 {
        let _ = v6.set_nonblocking(true);
    }
    let deadline = Instant::now() + timeout;
    let success_url = format!(
        "{}{}",
        endpoints.auth_base_url.trim_end_matches('/'),
        LOGIN_SUCCESS_PATH
    );

    let accept_one = |listener: &TcpListener| -> Result<Option<TcpStream>, String> {
        match listener.accept() {
            Ok((stream, _)) => Ok(Some(stream)),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(format!("接收登录回调失败: {e}")),
        }
    };

    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("已取消华为账号登录".into());
        }
        if Instant::now() >= deadline {
            return Err("等待华为账号登录超时，请重试".into());
        }

        let mut accepted = accept_one(&server.ipv4)?;
        if accepted.is_none() {
            if let Some(ref v6) = server.ipv6 {
                if let Ok(Some(s)) = accept_one(v6) {
                    accepted = Some(s);
                }
            }
        }

        if let Some(mut stream) = accepted {
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
            match handle_callback_connection(&mut stream, expected_code, &success_url) {
                CallbackOutcome::Completed(res) => return Ok(res),
                CallbackOutcome::Cancelled(msg) => return Err(msg),
                CallbackOutcome::Continue => {}
            }
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

enum CallbackOutcome {
    Completed(LoopbackCallbackResult),
    Cancelled(String),
    Continue,
}

fn handle_callback_connection(
    stream: &mut TcpStream,
    expected_code: &str,
    success_url: &str,
) -> CallbackOutcome {
    let mut reader = BufReader::new(match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return CallbackOutcome::Continue,
    });
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return CallbackOutcome::Continue;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("/");

    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
        }
    }

    let origin = headers.get("origin").map(String::as_str).unwrap_or("");
    let req_headers = headers
        .get("access-control-request-headers")
        .map(String::as_str)
        .unwrap_or("Content-Type");

    if method == "OPTIONS" {
        let _ = write_http_response(stream, 204, "No Content", "text/plain", "", origin, req_headers, None);
        return CallbackOutcome::Continue;
    }

    // Parse query parameters from target
    let mut params: HashMap<String, String> = HashMap::new();
    if let Some((_, query)) = target.split_once('?') {
        parse_urlencoded_into(query, &mut params);
    }

    if method == "POST" {
        let content_len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if content_len > MAX_CALLBACK_BODY_BYTES {
            let _ = write_http_response(
                stream,
                413,
                "Payload Too Large",
                "text/plain",
                "request body too large",
                origin,
                req_headers,
                None,
            );
            return CallbackOutcome::Continue;
        }
        let mut body = vec![0u8; content_len];
        if content_len > 0 && reader.read_exact(&mut body).is_err() {
            return CallbackOutcome::Continue;
        }
        let content_type = headers
            .get("content-type")
            .map(String::as_str)
            .unwrap_or("");
        decode_callback_body(&body, content_type, &mut params);
    } else if method != "GET" {
        let _ = write_http_response(
            stream,
            405,
            "Method Not Allowed",
            "text/plain",
            "method not allowed",
            origin,
            req_headers,
            None,
        );
        return CallbackOutcome::Continue;
    }

    // Ignore browser favicon/health probes without callback fields
    if !params.contains_key("code") && !params.contains_key("tempToken") && !params.contains_key("quit") {
        let _ = write_http_response(
            stream,
            200,
            "OK",
            "text/plain",
            "Harmonios Installer OAuth callback ready",
            origin,
            req_headers,
            None,
        );
        return CallbackOutcome::Continue;
    }

    let received_code = params.get("code").map(String::as_str).unwrap_or("");
    if !constant_time_eq(received_code.as_bytes(), expected_code.as_bytes()) {
        let _ = write_http_response(
            stream,
            400,
            "Bad Request",
            "text/plain",
            "invalid csrf code",
            origin,
            req_headers,
            None,
        );
        return CallbackOutcome::Continue;
    }

    let temp_token = params
        .get("tempToken")
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if temp_token.is_empty() {
        let denied = params.get("quit").map(String::as_str).unwrap_or("");
        let msg = if denied == "quit" || denied == "access_denied" {
            "用户取消了华为账号授权"
        } else {
            "登录回调缺少 tempToken"
        };
        let _ = write_http_response(stream, 400, "Bad Request", "text/html", msg, origin, req_headers, None);
        return CallbackOutcome::Cancelled(msg.to_string());
    }

    let site = map_site_id(params.get("siteId").map(String::as_str).unwrap_or("1"));
    let _ = write_http_response(
        stream,
        302,
        "Found",
        "text/plain",
        "",
        origin,
        req_headers,
        Some(success_url),
    );
    CallbackOutcome::Completed(LoopbackCallbackResult { temp_token, site })
}

fn write_http_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &str,
    origin: &str,
    req_headers: &str,
    location: Option<&str>,
) -> std::io::Result<()> {
    let allow_origin = if origin.is_empty() { "*" } else { origin };
    let mut resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}; charset=utf-8\r\n\
         Access-Control-Allow-Origin: {allow_origin}\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: {req_headers}\r\n\
         Access-Control-Allow-Private-Network: true\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n",
        body.len()
    );
    if !origin.is_empty() {
        resp.push_str("Access-Control-Allow-Credentials: true\r\nVary: Origin\r\n");
    }
    if let Some(loc) = location {
        resp.push_str(&format!("Location: {loc}\r\n"));
    }
    resp.push_str("\r\n");
    resp.push_str(body);
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn url_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                    if let Ok(v) = u8::from_str_radix(hex, 16) {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                }
                out.push(b'%');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_urlencoded_into(input: &str, out: &mut HashMap<String, String>) {
    for pair in input.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = url_decode(k);
        if !key.is_empty() {
            out.insert(key, url_decode(v));
        }
    }
}

fn decode_callback_body(body: &[u8], content_type: &str, out: &mut HashMap<String, String>) {
    let ct_lower = content_type.to_ascii_lowercase();
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();

    if ct_lower.contains("application/json") || trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            for (k, v) in map {
                let s = match v {
                    Value::String(s) => s,
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => continue,
                };
                out.insert(k, s);
            }
            return;
        }
    }

    if ct_lower.contains("multipart/form-data") {
        if let Some(boundary) = extract_multipart_boundary(content_type) {
            parse_multipart_into(trimmed, &boundary, out);
            return;
        }
    }

    parse_urlencoded_into(trimmed, out);
}

fn extract_multipart_boundary(content_type: &str) -> Option<String> {
    for part in content_type.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("boundary=").or_else(|| p.strip_prefix("BOUNDARY=")) {
            let b = rest.trim().trim_matches('"');
            if !b.is_empty() {
                return Some(b.to_string());
            }
        }
    }
    None
}

fn parse_multipart_into(body: &str, boundary: &str, out: &mut HashMap<String, String>) {
    let delim = format!("--{boundary}");
    for chunk in body.split(&delim) {
        let chunk = chunk.trim_start_matches("\r\n").trim_start_matches('\n');
        if chunk.is_empty() || chunk.starts_with("--") {
            continue;
        }
        let (hdr, val) = if let Some(pair) = chunk.split_once("\r\n\r\n") {
            pair
        } else if let Some(pair) = chunk.split_once("\n\n") {
            pair
        } else {
            continue;
        };
        let mut field_name = None;
        for line in hdr.lines() {
            if line.to_ascii_lowercase().starts_with("content-disposition:") {
                if let Some(idx) = line.find("name=\"") {
                    let rest = &line[idx + 6..];
                    if let Some(end) = rest.find('"') {
                        field_name = Some(rest[..end].to_string());
                    }
                }
            }
        }
        if let Some(name) = field_name {
            let clean_val = val.trim_end_matches("\r\n").trim_end_matches('\n').to_string();
            out.insert(name, clean_val);
        }
    }
}

fn sanitize_malformed_json_escapes(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() + 16);
    let mut in_string = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if !in_string {
            out.push(ch);
            if ch == '"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            out.push('"');
            in_string = false;
            i += 1;
        } else if ch == '\\' {
            if i + 1 < chars.len() {
                let next = chars[i + 1];
                if matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                    out.push('\\');
                    out.push(next);
                    i += 2;
                } else if next == 'u' {
                    let valid_hex = i + 5 < chars.len()
                        && chars[i + 2..i + 6].iter().all(|c| c.is_ascii_hexdigit());
                    if valid_hex {
                        let hex_str: String = chars[i + 2..i + 6].iter().collect();
                        let code = u16::from_str_radix(&hex_str, 16).unwrap_or(0);
                        if (0xD800..=0xDBFF).contains(&code) {
                            // High surrogate: only valid if immediately followed by `\uDC00..\uDFFF`
                            let has_low = i + 11 < chars.len()
                                && chars[i + 6] == '\\'
                                && chars[i + 7] == 'u'
                                && chars[i + 8..i + 12].iter().all(|c| c.is_ascii_hexdigit())
                                && {
                                    let low_str: String = chars[i + 8..i + 12].iter().collect();
                                    let low = u16::from_str_radix(&low_str, 16).unwrap_or(0);
                                    (0xDC00..=0xDFFF).contains(&low)
                                };
                            if has_low {
                                for &c in &chars[i..i + 12] {
                                    out.push(c);
                                }
                                i += 12;
                            } else {
                                out.push_str("\\ufffd");
                                i += 6;
                            }
                        } else if (0xDC00..=0xDFFF).contains(&code) {
                            // Lone low surrogate
                            out.push_str("\\ufffd");
                            i += 6;
                        } else {
                            out.push('\\');
                            out.push('u');
                            for &h in &chars[i + 2..i + 6] {
                                out.push(h);
                            }
                            i += 6;
                        }
                    } else {
                        // Unescaped literal `\u` (e.g. in Huawei userName/nickName) triggers
                        // serde_json `unexpected end of hex escape`; escape the backslash.
                        out.push_str("\\\\");
                        i += 1;
                    }
                } else {
                    out.push_str("\\\\");
                    i += 1;
                }
            } else {
                out.push_str("\\\\");
                i += 1;
            }
        } else if (ch as u32) < 0x20 {
            use std::fmt::Write as _;
            let _ = write!(out, "\\u{:04x}", ch as u32);
            i += 1;
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

fn redact_sensitive_json_preview(text: &str) -> String {
    let mut preview: String = text.chars().take(200).collect();
    for key in ["\"accessToken\"", "\"refreshToken\"", "\"jwtToken\""] {
        if let Some(pos) = preview.find(key) {
            if let Some(colon) = preview[pos + key.len()..].find(':') {
                let after = pos + key.len() + colon + 1;
                if let Some(q1) = preview[after..].find('"') {
                    let start = after + q1 + 1;
                    let end = preview[start..]
                        .find('"')
                        .map(|o| start + o)
                        .unwrap_or(preview.len());
                    preview.replace_range(start..end, "***");
                }
            }
        }
    }
    preview
}

fn parse_huawei_json_lenient(text: &str) -> Result<Value, String> {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        return Ok(val);
    }
    let sanitized = sanitize_malformed_json_escapes(text);
    serde_json::from_str::<Value>(&sanitized).map_err(|e| {
        let preview = redact_sensitive_json_preview(text);
        format!("{e} (preview: {preview})")
    })
}

fn decode_jwt_user_info(jwt: &str) -> Result<(String, String), String> {
    let payload_b64 = jwt
        .split('.')
        .nth(1)
        .ok_or("JWT 格式无效（缺少载荷段）")?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .map_err(|e| format!("JWT 载荷 Base64 解码失败: {e}"))?;
    let text = String::from_utf8_lossy(&bytes);
    let val: Value = parse_huawei_json_lenient(&text)
        .map_err(|e| format!("JWT 载荷 JSON 解析失败: {e}"))?;
    let user_id = val["userId"].as_str().unwrap_or("").to_string();
    let user_name = val["userName"].as_str().unwrap_or("").to_string();
    if user_id.is_empty() {
        return Err("JWT 载荷缺少 userId".into());
    }
    Ok((user_id, user_name))
}

#[derive(Debug)]
enum ApiError {
    TokenExpired(String),
    Other(String),
}

impl ApiError {
    fn into_string(self) -> String {
        match self {
            ApiError::TokenExpired(s) | ApiError::Other(s) => s,
        }
    }
}

fn check_token_expired_json(val: &Value) -> Option<String> {
    if val.get("code").and_then(Value::as_i64) == Some(ERR_TOKEN_INVALID) {
        return Some(
            val.get("message")
                .and_then(Value::as_str)
                .unwrap_or("Token 失效 (code=4000)")
                .to_string(),
        );
    }
    if val
        .get("ret")
        .and_then(|r| r.get("code"))
        .and_then(Value::as_i64)
        == Some(ERR_TOKEN_INVALID)
    {
        return Some(
            val["ret"]["msg"]
                .as_str()
                .unwrap_or("Token 失效 (ret.code=4000)")
                .to_string(),
        );
    }
    None
}

fn build_http_agent() -> ureq::Agent {
    #[cfg(feature = "rustls-tls")]
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::Rustls)
        .root_certs(ureq::tls::RootCerts::WebPki)
        .build();
    #[cfg(not(feature = "rustls-tls"))]
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    let config = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(Some(Duration::from_secs(30)))
        .tls_config(tls)
        .build();
    ureq::Agent::new_with_config(config)
}

pub fn exchange_temp_token(
    endpoints: &HuaweiEndpoints,
    temp_token: &str,
    site: &str,
) -> Result<String, String> {
    let agent = build_http_agent();
    let url = format!(
        "{}{}",
        endpoints.auth_base_url.trim_end_matches('/'),
        TEMP_TOKEN_CHECK_PATH
    );
    let mut resp = agent
        .get(&url)
        .query("tempToken", temp_token)
        .query("site", site)
        .query("version", LOGIN_PROTOCOL_VERSION)
        .query("appid", APP_ID)
        .call()
        .map_err(|e| format!("换取华为 jwtToken 失败: {e}"))?;
    let status = resp.status().as_u16();
    let jwt = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取 jwtToken 响应失败: {e}"))?;
    if status < 200 || status >= 300 {
        return Err(format!("换取华为 jwtToken 返回 HTTP {status}: {jwt}"));
    }
    let trimmed = jwt.trim().to_string();
    if trimmed.split('.').count() < 2 {
        return Err(format!(
            "华为返回的 jwtToken 格式异常: {}",
            &trimmed[..trimmed.len().min(120)]
        ));
    }
    Ok(trimmed)
}

pub fn fetch_access_token(
    endpoints: &HuaweiEndpoints,
    jwt_token: &str,
    site: &str,
    refresh: bool,
) -> Result<HuaweiTokenCache, String> {
    let agent = build_http_agent();
    let url = format!(
        "{}{}",
        endpoints.auth_base_url.trim_end_matches('/'),
        JWT_TOKEN_CHECK_PATH
    );
    let mut resp = agent
        .get(&url)
        .header("jwtToken", jwt_token)
        .header("refresh", if refresh { "true" } else { "false" })
        .call()
        .map_err(|e| format!("获取华为 accessToken 失败: {e}"))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("读取 accessToken 响应失败: {e}"))?;
    if status < 200 || status >= 300 {
        return Err(format!("获取华为 accessToken 返回 HTTP {status}: {text}"));
    }
    let val: Value = parse_huawei_json_lenient(&text)
        .map_err(|e| format!("解析 accessToken 响应 JSON 失败: {e}"))?;
    if !val["status"].as_bool().unwrap_or(false) {
        return Err(format!("华为账号令牌校验失败: {val}"));
    }
    let ui = &val["userInfo"];
    let access_token = ui["accessToken"].as_str().unwrap_or("").to_string();
    if access_token.is_empty() {
        return Err("华为账号响应缺少 accessToken".into());
    }
    let (user_id, user_name) = decode_jwt_user_info(jwt_token)?;
    Ok(HuaweiTokenCache {
        access_token,
        refresh_token: ui["refreshToken"].as_str().unwrap_or("").to_string(),
        jwt_token: jwt_token.to_string(),
        user_id,
        user_name,
        national_code: ui["nationalCode"].as_str().unwrap_or("").to_string(),
        real_name: ui["realName"].as_bool().unwrap_or(false),
        site: site.to_string(),
        updated_at_epoch: now_epoch_secs(),
    })
}

pub struct HuaweiSignClient {
    endpoints: HuaweiEndpoints,
    agent: ureq::Agent,
    token: Mutex<HuaweiTokenCache>,
    cache_path: PathBuf,
}

impl HuaweiSignClient {
    pub fn new(endpoints: HuaweiEndpoints, token: HuaweiTokenCache, cache_path: PathBuf) -> Self {
        Self {
            endpoints,
            agent: build_http_agent(),
            token: Mutex::new(token),
            cache_path,
        }
    }

    pub fn current_token(&self) -> HuaweiTokenCache {
        self.token.lock().unwrap().clone()
    }

    fn url_for(&self, path: &str) -> String {
        if path.starts_with("http://") || path.starts_with("https://") {
            return path.to_string();
        }
        if path.starts_with("/authrouter/") {
            format!("{}{}", self.endpoints.auth_base_url.trim_end_matches('/'), path)
        } else {
            format!("{}{}", self.endpoints.cloud_base_url.trim_end_matches('/'), path)
        }
    }

    fn apply_auth_headers<B>(
        &self,
        req: ureq::RequestBuilder<B>,
        team_id: Option<&str>,
    ) -> ureq::RequestBuilder<B> {
        let tok = self.current_token();
        let mut r = req
            .header("oauth2Token", &tok.access_token)
            .header("uid", &tok.user_id)
            .header("User-Agent", USER_AGENT)
            .header("Accept-Language", ACCEPT_LANGUAGE);
        if let Some(tid) = team_id {
            r = r.header("teamId", tid);
        }
        r
    }

    fn refresh_token_once(&self) -> Result<(), String> {
        let cur = self.current_token();
        let refreshed = fetch_access_token(&self.endpoints, &cur.jwt_token, &cur.site, true)?;
        *self.token.lock().unwrap() = refreshed.clone();
        let _ = save_token_cache(&self.cache_path, &refreshed);
        Ok(())
    }

    fn with_refresh<T, F>(&self, mut op: F) -> Result<T, String>
    where
        F: FnMut() -> Result<T, ApiError>,
    {
        match op() {
            Ok(v) => Ok(v),
            Err(ApiError::TokenExpired(_)) => {
                self.refresh_token_once()?;
                op().map_err(ApiError::into_string)
            }
            Err(e) => Err(e.into_string()),
        }
    }

    fn call_text(
        &self,
        res: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    ) -> Result<String, ApiError> {
        match res {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let text = resp
                    .body_mut()
                    .read_to_string()
                    .map_err(|e| ApiError::Other(format!("读取响应失败: {e}")))?;
                if status == 401 {
                    return Err(ApiError::TokenExpired(format!("HTTP 401: {text}")));
                }
                if status < 200 || status >= 300 {
                    return Err(ApiError::Other(format!("HTTP {status}: {text}")));
                }
                if let Ok(val) = serde_json::from_str::<Value>(&text) {
                    if let Some(msg) = check_token_expired_json(&val) {
                        return Err(ApiError::TokenExpired(msg));
                    }
                }
                Ok(text)
            }
            Err(e) => Err(ApiError::Other(format!("网络请求失败: {e}"))),
        }
    }

    fn get_json(
        &self,
        path: &str,
        team_id: Option<&str>,
        query: &[(&str, &str)],
    ) -> Result<Value, ApiError> {
        let mut req = self.apply_auth_headers(self.agent.get(&self.url_for(path)), team_id);
        for &(k, v) in query {
            req = req.query(k, v);
        }
        let text = self.call_text(req.call())?;
        serde_json::from_str(&text)
            .map_err(|e| ApiError::Other(format!("解析 {path} JSON 失败: {e} (raw={text})")))
    }

    fn post_form_text(
        &self,
        path: &str,
        team_id: Option<&str>,
        form: &[(&str, &str)],
    ) -> Result<String, ApiError> {
        let req = self.apply_auth_headers(self.agent.post(&self.url_for(path)), team_id);
        self.call_text(req.send_form(form.iter().copied()))
    }

    fn post_json_text(
        &self,
        path: &str,
        team_id: Option<&str>,
        body: &Value,
    ) -> Result<String, ApiError> {
        let req = self.apply_auth_headers(self.agent.post(&self.url_for(path)), team_id);
        self.call_text(req.send_json(body))
    }

    fn delete_json_text(
        &self,
        path: &str,
        team_id: Option<&str>,
        query: &[(&str, &str)],
        body: &Value,
    ) -> Result<String, ApiError> {
        let mut req = self.apply_auth_headers(self.agent.delete(&self.url_for(path)), team_id);
        for &(k, v) in query {
            req = req.query(k, v);
        }
        self.call_text(req.force_send_body().send_json(body))
    }

    pub fn get_team_id(&self) -> Result<String, String> {
        self.with_refresh(|| {
            let val = self.get_json(API_USER_TEAM, None, &[])?;
            let id = val["teams"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|t| {
                    t["id"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| t["id"].as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            if id.is_empty() {
                return Err(ApiError::Other(format!(
                    "该华为账号未开通开发者团队（teams 为空，请确认账号已完成实名认证）: {val}"
                )));
            }
            Ok(id)
        })
    }

    pub fn sign_agreement_best_effort(&self) {
        let _ = self.with_refresh(|| {
            let tok = self.current_token();
            let req = self
                .agent
                .post(&self.url_for(API_AGREEMENT))
                .header("accessToken", &tok.access_token)
                .header("User-Agent", USER_AGENT)
                .header("Accept-Language", ACCEPT_LANGUAGE);
            let _ = self.call_text(req.send_empty())?;
            Ok(())
        });
    }

    pub fn list_certs(&self, team_id: &str) -> Result<Vec<Value>, String> {
        self.with_refresh(|| {
            let val = self.get_json(API_CERT_LIST, Some(team_id), &[])?;
            Ok(val["certList"].as_array().cloned().unwrap_or_default())
        })
    }

    pub fn delete_cert(&self, team_id: &str, cert_id: &str) -> Result<bool, String> {
        self.with_refresh(|| {
            let text = self.delete_json_text(
                API_CERT_DELETE,
                Some(team_id),
                &[],
                &json!({ "certIds": [cert_id] }),
            )?;
            Ok(is_code_zero(&text))
        })
    }

    pub fn download_via_reapply(
        &self,
        source_url: &str,
        team_id: &str,
        dest: &Path,
    ) -> Result<(), String> {
        let new_url = self.with_refresh(|| {
            let text =
                self.post_form_text(API_REAPPLY_URL, Some(team_id), &[("sourceUrls", source_url)])?;
            let val: Value = serde_json::from_str(&text)
                .map_err(|e| ApiError::Other(format!("解析 reapply 响应失败: {e}")))?;
            let url = val["urlsInfo"]
                .as_array()
                .and_then(|a| a.first())
                .and_then(|u| u["newUrl"].as_str())
                .unwrap_or("")
                .to_string();
            if url.is_empty() {
                return Err(ApiError::Other(format!("获取证书下载地址失败: {val}")));
            }
            Ok(url)
        })?;

        let mut resp = self
            .agent
            .get(&new_url)
            .call()
            .map_err(|e| format!("下载签名文件失败: {e}"))?;
        let status = resp.status().as_u16();
        if status < 200 || status >= 300 {
            return Err(format!("下载签名文件返回 HTTP {status}"));
        }
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(8 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| format!("读取签名文件内容失败: {e}"))?;
        if bytes.is_empty() {
            return Err("下载的签名文件内容为空".into());
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(dest, bytes).map_err(|e| format!("保存签名文件失败: {e}"))?;
        Ok(())
    }

    /// Upload CSR to Huawei AGC, handle existing cert name / quota limit, and download `.cer`.
    /// Returns `(cert_id, cert_object_id)`.
    pub fn issue_and_download_debug_cert(
        &self,
        csr_content: &str,
        team_id: &str,
        cer_out: &Path,
    ) -> Result<(String, String), String> {
        let cert_name = format!("auto_debug_{team_id}.cer");

        // Remove stale same-name auto_debug cert before adding
        if let Ok(certs) = self.list_certs(team_id) {
            if let Some(old) = certs.iter().find(|c| c["certName"].as_str() == Some(&cert_name)) {
                let old_id = json_id_str(&old["id"]);
                if !old_id.is_empty() {
                    let _ = self.delete_cert(team_id, &old_id);
                }
            }
        }

        let add_once = || {
            self.with_refresh(|| {
                let text = self.post_form_text(
                    API_CERT_ADD,
                    Some(team_id),
                    &[
                        ("csr", csr_content),
                        ("certName", &cert_name),
                        ("certType", "1"),
                    ],
                )?;
                if is_code_zero(&text) {
                    Ok(())
                } else {
                    Err(ApiError::Other(text))
                }
            })
        };

        if let Err(err) = add_once() {
            if err.contains(ERR_CERT_EXCEED_LIMIT) {
                // Free one auto_debug debug cert slot if quota (usually 2 debug certs) is full
                if let Ok(certs) = self.list_certs(team_id) {
                    let victim = certs
                        .iter()
                        .find(|c| {
                            c["certName"]
                                .as_str()
                                .unwrap_or("")
                                .starts_with("auto_debug_")
                        })
                        .or_else(|| {
                            certs
                                .iter()
                                .find(|c| c["certType"].as_i64() == Some(1) || c["certType"].as_str() == Some("1"))
                        });
                    if let Some(v) = victim {
                        let vid = json_id_str(&v["id"]);
                        if !vid.is_empty() {
                            let _ = self.delete_cert(team_id, &vid);
                        }
                    }
                }
                add_once().map_err(|e2| format!("申请调试证书失败（调试证书配额已满，请在华为 AGC 清理旧调试证书后重试）: {e2}"))?;
            } else {
                return Err(format!("向华为申请调试证书失败: {err}"));
            }
        }

        let certs = self.list_certs(team_id)?;
        let cert = certs
            .iter()
            .find(|c| c["certName"].as_str() == Some(&cert_name))
            .ok_or_else(|| format!("申请证书后未在证书列表中找到 {cert_name}"))?;
        let cert_id = json_id_str(&cert["id"]);
        let cert_obj = cert["certObjectId"].as_str().unwrap_or("").to_string();
        if cert_id.is_empty() || cert_obj.is_empty() {
            return Err(format!("证书信息缺少 id 或 certObjectId: {cert}"));
        }

        self.download_via_reapply(&cert_obj, team_id, cer_out)?;
        Ok((cert_id, cert_obj))
    }

    pub fn register_and_find_device(
        &self,
        udid: &str,
        device_type: &str,
        team_id: &str,
    ) -> Result<String, String> {
        let dev_name = format!("harmonios_{}", now_epoch_secs());
        let _ = self.with_refresh(|| {
            match self.post_form_text(
                API_DEVICE_ADD,
                Some(team_id),
                &[
                    ("deviceName", &dev_name),
                    ("udid", udid),
                    ("deviceType", device_type),
                ],
            ) {
                Ok(text) => {
                    if is_code_zero(&text)
                        || text.contains(ERR_DEVICE_DUPLICATE)
                        || text.contains(ERR_DEVICE_UDID_DUPLICATE)
                    {
                        Ok(())
                    } else {
                        Err(ApiError::Other(format!("注册调试设备失败: {text}")))
                    }
                }
                Err(ApiError::Other(msg))
                    if msg.contains(ERR_DEVICE_DUPLICATE)
                        || msg.contains(ERR_DEVICE_UDID_DUPLICATE) =>
                {
                    Ok(())
                }
                Err(e) => Err(e),
            }
        })?;

        let devices = self.with_refresh(|| {
            let val = self.get_json(
                API_DEVICE_LIST,
                Some(team_id),
                &[("encodeFlag", "0"), ("start", "1"), ("pageSize", "100")],
            )?;
            Ok(val["list"].as_array().cloned().unwrap_or_default())
        })?;

        for d in &devices {
            if d["udid"]
                .as_str()
                .is_some_and(|u| u.eq_ignore_ascii_case(udid.trim()))
            {
                let id = json_id_str(&d["id"]);
                if !id.is_empty() {
                    return Ok(id);
                }
            }
        }
        Err(format!("已注册设备但在华为设备列表中未找到 UDID={udid}"))
    }

    pub fn list_provisions(&self, team_id: &str) -> Result<Vec<Value>, String> {
        self.with_refresh(|| {
            let val = self.get_json(
                API_PROVISION_LIST,
                Some(team_id),
                &[("encodeFlag", "0"), ("start", "1"), ("pageSize", "100")],
            )?;
            Ok(val["list"].as_array().cloned().unwrap_or_default())
        })
    }

    pub fn delete_provision(&self, team_id: &str, provision_id: &str) -> Result<bool, String> {
        if provision_id.is_empty() {
            return Ok(true);
        }
        self.with_refresh(|| {
            let text = self.delete_json_text(
                API_PROVISION_DELETE,
                Some(team_id),
                &[("id", provision_id)],
                &json!({}),
            )?;
            Ok(is_code_zero(&text))
        })
    }

    pub fn create_and_download_test_provision(
        &self,
        team_id: &str,
        bundle_name: &str,
        cert_id: &str,
        device_id: &str,
        p7b_out: &Path,
    ) -> Result<(), String> {
        let body = json!({
            "certList": [cert_id],
            "packageName": bundle_name,
            "deviceList": [device_id],
            "provisionName": bundle_name,
            "aclPermissionList": [],
        });

        let add_once = || -> Result<(String, String), String> {
            self.with_refresh(|| {
                let text = self.post_json_text(API_TEST_PROVISION_ADD, Some(team_id), &body)?;
                if !is_code_zero(&text) {
                    return Err(ApiError::Other(text));
                }
                let val: Value = serde_json::from_str(&text)
                    .map_err(|e| ApiError::Other(format!("解析 provision 响应 JSON 失败: {e}")))?;
                let target = val.get("provisionInfo").unwrap_or(&val);
                let url = target["provisionFileUrl"].as_str().unwrap_or("").to_string();
                let pid = json_id_str(&target["id"]);
                if url.is_empty() {
                    return Err(ApiError::Other(format!(
                        "provision 响应缺少 provisionFileUrl: {val}"
                    )));
                }
                Ok((url, pid))
            })
        };

        let (provision_url, provision_id) = match add_once() {
            Ok(v) => v,
            Err(err)
                if err.contains(ERR_PROVISION_EXCEED_LIMIT_1)
                    || err.contains(ERR_PROVISION_EXCEED_LIMIT_2) =>
            {
                // Clean up matching or oldest provision entry and retry once
                if let Ok(list) = self.list_provisions(team_id) {
                    let victim = list
                        .iter()
                        .find(|p| p["provisionName"].as_str() == Some(bundle_name))
                        .or_else(|| list.last());
                    if let Some(v) = victim {
                        let vid = json_id_str(&v["id"]);
                        let _ = self.delete_provision(team_id, &vid);
                    }
                }
                add_once().map_err(|e2| format!("申请调试 Profile 失败: {e2}"))?
            }
            Err(err) => return Err(format!("向华为申请调试 Profile 失败: {err}")),
        };

        self.download_via_reapply(&provision_url, team_id, p7b_out)?;

        // Match DevEco Studio behavior: remove remote temporary test profile after downloading `.p7b`
        let _ = self.delete_provision(team_id, &provision_id);
        Ok(())
    }
}

fn is_code_zero(text: &str) -> bool {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if val.get("code").and_then(Value::as_i64) == Some(0) {
            return true;
        }
        if val
            .get("ret")
            .and_then(|r| r.get("code"))
            .and_then(Value::as_i64)
            == Some(0)
        {
            return true;
        }
    }
    text.contains("\"code\":0") || text.contains("\"code\": 0")
}

fn json_id_str(v: &Value) -> String {
    v.as_str()
        .map(str::to_string)
        .or_else(|| v.as_i64().map(|n| n.to_string()))
        .or_else(|| v.as_u64().map(|n| n.to_string()))
        .unwrap_or_default()
}

/// Complete end-to-end auto-signing orchestrator:
/// - Reuses cached Huawei token unless `force_relogin` or expired
/// - Otherwise starts loopback OAuth callback, invokes `open_auth_url(&url)`, waits for token
/// - Calls `generate_csr` to produce the local `.p12` + `.csr` content
/// - Issues & downloads `.cer`, registers `udid`, issues & downloads `.p7b`
pub fn execute_huawei_auto_sign<FOpen, FCsr, FProgress>(
    endpoints: &HuaweiEndpoints,
    signing_dir: &Path,
    udid: &str,
    bundle_name: &str,
    force_relogin: bool,
    timeout: Duration,
    cancel: &AtomicBool,
    mut open_auth_url: FOpen,
    mut generate_csr: FCsr,
    mut on_progress: FProgress,
) -> Result<AutoSignResult, String>
where
    FOpen: FnMut(&str) -> Result<(), String>,
    FCsr: FnMut() -> Result<String, String>,
    FProgress: FnMut(&str, u8),
{
    if udid.trim().is_empty() {
        return Err("未获取到设备 UDID，请先连接鸿蒙手机".into());
    }
    fs::create_dir_all(signing_dir).map_err(|e| format!("创建签名目录失败: {e}"))?;
    let token_cache_path = signing_dir.join("huawei-auth.json");
    if force_relogin {
        clear_token_cache(&token_cache_path);
    }

    let mut reused_cached_auth = false;
    let token = if let Some(cached) = load_token_cache(&token_cache_path) {
        reused_cached_auth = true;
        on_progress(&format!("已复用华为账号登录态（{}）", cached.user_name), 22);
        cached
    } else {
        let (listener, auth_url, csrf) = bind_loopback_oauth(endpoints)?;
        on_progress(
            &format!(
                "已启动本地回调服务 (localhost:{}, IPv6={})，正在打开浏览器登录华为账号...",
                listener.port(),
                if listener.has_ipv6() { "开启" } else { "关闭" }
            ),
            12,
        );
        open_auth_url(&auth_url)?;
        let cb = wait_for_loopback_callback(listener, endpoints, &csrf, timeout, cancel)?;
        on_progress("登录成功，正在换取华为开发者令牌...", 28);
        let jwt = exchange_temp_token(endpoints, &cb.temp_token, &cb.site)?;
        let tok = fetch_access_token(endpoints, &jwt, &cb.site, false)?;
        let _ = save_token_cache(&token_cache_path, &tok);
        tok
    };

    if cancel.load(Ordering::Relaxed) {
        return Err("已取消自动签名".into());
    }

    let client = HuaweiSignClient::new(endpoints.clone(), token, token_cache_path.clone());

    // Validate token & fetch teamId (if cached token is dead even after refresh, clear it and tell caller clearly)
    on_progress("正在验证华为开发者团队与协议...", 40);
    let team_id = match client.get_team_id() {
        Ok(id) => id,
        Err(e) if reused_cached_auth => {
            // Cached JWT itself expired; fall back seamlessly to fresh browser login!
            clear_token_cache(&token_cache_path);
            let (listener, auth_url, csrf) = bind_loopback_oauth(endpoints)?;
            on_progress("华为登录态已过期，请在浏览器重新登录...", 15);
            open_auth_url(&auth_url)?;
            let cb = wait_for_loopback_callback(listener, endpoints, &csrf, timeout, cancel)?;
            on_progress("重新登录成功，正在换取令牌...", 30);
            let jwt = exchange_temp_token(endpoints, &cb.temp_token, &cb.site)?;
            let fresh_tok = fetch_access_token(endpoints, &jwt, &cb.site, false)?;
            let _ = save_token_cache(&token_cache_path, &fresh_tok);
            *client.token.lock().unwrap() = fresh_tok;
            reused_cached_auth = false;
            client.get_team_id().map_err(|e2| format!("{e2} (前次错误: {e})"))?
        }
        Err(e) => return Err(e),
    };
    client.sign_agreement_best_effort();

    if cancel.load(Ordering::Relaxed) {
        return Err("已取消自动签名".into());
    }

    on_progress("正在生成本地 EC P-256 密钥与证书请求...", 54);
    let csr_content = generate_csr()?;

    on_progress("正在向华为云申请并下载调试证书 (.cer)...", 68);
    let cer_path = signing_dir.join("harmonios-debug.cer");
    let (cert_id, _cert_obj) =
        client.issue_and_download_debug_cert(&csr_content, &team_id, &cer_path)?;

    if cancel.load(Ordering::Relaxed) {
        return Err("已取消自动签名".into());
    }

    on_progress("正在自动注册当前手机 UDID...", 80);
    let device_id = client.register_and_find_device(udid.trim(), "4", &team_id)?;

    on_progress("正在申请并下载调试 Profile (.p7b)...", 92);
    let p7b_path = signing_dir.join("harmonios-debug.p7b");
    client.create_and_download_test_provision(
        &team_id,
        bundle_name,
        &cert_id,
        &device_id,
        &p7b_path,
    )?;

    let final_tok = client.current_token();
    on_progress("华为账号自动签名已就绪！", 100);
    Ok(AutoSignResult {
        cer_path,
        p7b_path,
        team_id,
        cert_id,
        device_id,
        user_name: final_tok.user_name,
        user_id: final_tok.user_id,
        reused_cached_auth,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    fn make_fake_jwt(user_id: &str, user_name: &str) -> String {
        let hdr = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(r#"{"alg":"HS256","typ":"JWT"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
            json!({ "userId": user_id, "userName": user_name }).to_string(),
        );
        format!("{hdr}.{payload}.sig")
    }

    struct MockHuaweiState {
        token_expired_once: AtomicBool,
        refresh_calls: AtomicUsize,
        cert_quota_once: AtomicBool,
        provision_quota_once: AtomicBool,
        deleted_certs: Mutex<Vec<String>>,
        deleted_provisions: Mutex<Vec<String>>,
        uploaded_csr: Mutex<String>,
        registered_udids: Mutex<Vec<String>>,
    }

    impl MockHuaweiState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                token_expired_once: AtomicBool::new(false),
                refresh_calls: AtomicUsize::new(0),
                cert_quota_once: AtomicBool::new(false),
                provision_quota_once: AtomicBool::new(true),
                deleted_certs: Mutex::new(Vec::new()),
                deleted_provisions: Mutex::new(Vec::new()),
                uploaded_csr: Mutex::new(String::new()),
                registered_udids: Mutex::new(Vec::new()),
            })
        }
    }

    /// Minimal HTTP/1.1 mock server implementing all Huawei Auth + AGC Cloud endpoints
    /// used by `execute_huawei_auto_sign`.
    fn spawn_mock_huawei_server(state: Arc<MockHuaweiState>) -> (String, Arc<AtomicBool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base_url = format!("http://127.0.0.1:{port}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let base_for_bg = base_url.clone();

        std::thread::spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
                        handle_mock_huawei_req(&mut stream, &base_for_bg, &state);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        (base_url, stop)
    }

    fn handle_mock_huawei_req(stream: &mut TcpStream, base_url: &str, state: &MockHuaweiState) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut req_line = String::new();
        if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
            return;
        }
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("");
        let target = parts.next().unwrap_or("/");
        let (path, query) = target.split_once('?').unwrap_or((target, ""));

        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let t = line.trim();
            if t.is_empty() {
                break;
            }
            if let Some((k, v)) = t.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let clen: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; clen];
        if clen > 0 {
            let _ = reader.read_exact(&mut body);
        }
        let body_str = String::from_utf8_lossy(&body).into_owned();

        let send = |stream: &mut TcpStream, status: u16, ct: &str, payload: &[u8]| {
            let hdr = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let _ = stream.write_all(hdr.as_bytes());
            let _ = stream.write_all(payload);
            let _ = stream.flush();
        };

        // Auth endpoints
        if path == TEMP_TOKEN_CHECK_PATH {
            let jwt = make_fake_jwt("UID-888888", "tester@huawei");
            send(stream, 200, "text/plain", jwt.as_bytes());
            return;
        }
        if path == JWT_TOKEN_CHECK_PATH {
            let is_refresh = headers.get("refresh").map(String::as_str) == Some("true");
            if is_refresh {
                state.refresh_calls.fetch_add(1, Ordering::Relaxed);
            }
            let tok = if is_refresh { "FRESH_ACCESS_TOKEN" } else { "INIT_ACCESS_TOKEN" };
            let resp = json!({
                "status": true,
                "userInfo": {
                    "accessToken": tok,
                    "refreshToken": "REF_TOK",
                    "nationalCode": "CN",
                    "realName": true
                }
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }
        if path == API_AGREEMENT {
            send(stream, 200, "application/json", br#"{"code":0}"#);
            return;
        }

        // Simulate expired token once when requested by test
        if path == API_USER_TEAM
            && state.token_expired_once.swap(false, Ordering::Relaxed)
        {
            send(
                stream,
                200,
                "application/json",
                br#"{"ret":{"code":4000,"msg":"token expired"}}"#,
            );
            return;
        }

        if path == API_USER_TEAM {
            send(stream, 200, "application/json", br#"{"teams":[{"id":"TEAM-1001"}]}"#);
            return;
        }

        if path == API_CERT_LIST {
            let resp = json!({
                "certList": [
                    {
                        "id": "CERT-42",
                        "certName": "auto_debug_TEAM-1001.cer",
                        "certObjectId": "OBJ-CERT-42",
                        "certType": 1
                    }
                ]
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }

        if path == API_CERT_DELETE && method == "DELETE" {
            state.deleted_certs.lock().unwrap().push(body_str);
            send(stream, 200, "application/json", br#"{"ret":{"code":0}}"#);
            return;
        }

        if path == API_CERT_ADD && method == "POST" {
            if state.cert_quota_once.swap(false, Ordering::Relaxed) {
                send(
                    stream,
                    200,
                    "application/json",
                    br#"{"ret":{"code":205389872,"msg":"cert exceed limit"}}"#,
                );
                return;
            }
            let mut form = HashMap::new();
            parse_urlencoded_into(&body_str, &mut form);
            *state.uploaded_csr.lock().unwrap() = form.get("csr").cloned().unwrap_or_default();
            send(stream, 200, "application/json", br#"{"ret":{"code":0}}"#);
            return;
        }

        if path == API_DEVICE_ADD && method == "POST" {
            let mut form = HashMap::new();
            parse_urlencoded_into(&body_str, &mut form);
            if let Some(u) = form.get("udid") {
                state.registered_udids.lock().unwrap().push(u.clone());
            }
            // Return "UDID already exists" to prove idempotent handling
            send(
                stream,
                200,
                "application/json",
                br#"{"ret":{"code":205389858,"msg":"udid already exists"}}"#,
            );
            return;
        }

        if path == API_DEVICE_LIST {
            let resp = json!({
                "list": [
                    {
                        "id": "DEV-77",
                        "udid": "A003778CEF02B61234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12",
                        "deviceName": "MRT-AL10",
                        "deviceType": "4"
                    }
                ]
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }

        if path == API_TEST_PROVISION_ADD && method == "POST" {
            if state.provision_quota_once.swap(false, Ordering::Relaxed) {
                send(
                    stream,
                    200,
                    "application/json",
                    br#"{"ret":{"code":205389938,"msg":"provision exceed limit"}}"#,
                );
                return;
            }
            let resp = json!({
                "ret": { "code": 0 },
                "id": "PROV-99",
                "provisionFileUrl": "OBJ-P7B-99"
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }

        if path == API_PROVISION_LIST {
            let resp = json!({
                "list": [
                    { "id": "PROV-OLD-1", "provisionName": "fun.oboard.harmonios" }
                ]
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }

        if path == API_PROVISION_DELETE && method == "DELETE" {
            let mut q = HashMap::new();
            parse_urlencoded_into(query, &mut q);
            state
                .deleted_provisions
                .lock()
                .unwrap()
                .push(q.get("id").cloned().unwrap_or_default());
            send(stream, 200, "application/json", br#"{"ret":{"code":0}}"#);
            return;
        }

        if path == API_REAPPLY_URL && method == "POST" {
            let mut form = HashMap::new();
            parse_urlencoded_into(&body_str, &mut form);
            let src = form.get("sourceUrls").map(String::as_str).unwrap_or("");
            let dl_path = if src == "OBJ-CERT-42" {
                "/dl/debug.cer"
            } else {
                "/dl/debug.p7b"
            };
            let resp = json!({
                "urlsInfo": [{ "newUrl": format!("{base_url}{dl_path}") }]
            })
            .to_string();
            send(stream, 200, "application/json", resp.as_bytes());
            return;
        }

        if path == "/dl/debug.cer" {
            send(
                stream,
                200,
                "application/x-x509-ca-cert",
                b"-----BEGIN CERTIFICATE-----\nMOCKCERT\n-----END CERTIFICATE-----\n",
            );
            return;
        }

        if path == "/dl/debug.p7b" {
            let fake_p7b = br#"DER{"type":"debug","bundle-info":{"bundle-name":"fun.oboard.harmonios"},"debug-info":{"device-ids":["A003778CEF02B61234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12"]}}"#;
            send(stream, 200, "application/octet-stream", fake_p7b);
            return;
        }

        send(stream, 404, "text/plain", b"not found");
    }

    #[test]
    fn loopback_oauth_handles_pna_preflight_csrf_rejection_and_post_callback() {
        let ep = HuaweiEndpoints {
            auth_base_url: "https://devecostudio.huawei.com".into(),
            cloud_base_url: "https://connect-api.cloud.huawei.com".into(),
        };
        let (listener, auth_url, csrf) = bind_loopback_oauth(&ep).unwrap();
        assert!(auth_url.contains("appid=1007"));
        assert!(auth_url.contains(&format!("code={csrf}")));
        let port = listener.port();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = cancel.clone();
        let csrf_for_client = csrf.clone();

        let client_handle = std::thread::spawn(move || {
            let agent = build_http_agent();
            // 1. OPTIONS PNA preflight
            let opt = agent
                .options(&format!("http://127.0.0.1:{port}/callback"))
                .header("Origin", "https://devecostudio.huawei.com")
                .header("Access-Control-Request-Headers", "Content-Type")
                .call()
                .unwrap();
            assert_eq!(opt.status().as_u16(), 204);
            assert_eq!(
                opt.headers()
                    .get("Access-Control-Allow-Private-Network")
                    .and_then(|v| v.to_str().ok()),
                Some("true")
            );

            // 2. Wrong CSRF must return 400 and keep server alive
            let bad = agent
                .post(&format!("http://127.0.0.1:{port}/callback"))
                .send_form([("code", "WRONG"), ("tempToken", "T1"), ("siteId", "1")])
                .unwrap();
            assert_eq!(bad.status().as_u16(), 400);

            // 3. Valid JSON POST callback succeeds and returns 302 loginSuccess
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let body = json!({
                "code": csrf_for_client,
                "tempToken": "TEMP-TOK-XYZ",
                "siteId": "5"
            })
            .to_string();
            let req = format!(
                "POST /callback HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            s.write_all(req.as_bytes()).unwrap();
            let mut raw = String::new();
            s.read_to_string(&mut raw).unwrap();
            assert!(raw.starts_with("HTTP/1.1 302"), "raw={raw}");
            assert!(raw.contains("/console/DevEcoIDE/loginSuccess"), "raw={raw}");
        });

        let res = wait_for_loopback_callback(
            listener,
            &ep,
            &csrf,
            Duration::from_secs(5),
            &cancel_bg,
        )
        .unwrap();
        client_handle.join().unwrap();
        assert_eq!(res.temp_token, "TEMP-TOK-XYZ");
        assert_eq!(res.site, "SG");
    }

    #[test]
    fn end_to_end_auto_sign_oauth_quota_retry_and_cached_token_refresh() {
        let state = MockHuaweiState::new();
        let (base_url, stop) = spawn_mock_huawei_server(state.clone());
        let ep = HuaweiEndpoints {
            auth_base_url: base_url.clone(),
            cloud_base_url: base_url,
        };
        let dir = std::env::temp_dir().join(format!(
            "hm-huawei-autosign-it-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        let udid = "A003778CEF02B61234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12";
        let cancel = AtomicBool::new(false);

        // Run 1: Fresh OAuth login via loopback -> full cert/device/provision flow with quota recovery
        let browser_opens = AtomicUsize::new(0);
        let res1 = execute_huawei_auto_sign(
            &ep,
            &dir,
            udid,
            "fun.oboard.harmonios",
            false,
            Duration::from_secs(5),
            &cancel,
            |auth_url| {
                browser_opens.fetch_add(1, Ordering::Relaxed);
                // Extract port and code from auth_url and simulate browser POST callback
                let query = auth_url.split_once('?').unwrap().1;
                let mut q = HashMap::new();
                parse_urlencoded_into(query, &mut q);
                let port: u16 = q["port"].parse().unwrap();
                let code = q["code"].clone();
                std::thread::spawn(move || {
                    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    let form = format!("tempToken=TEMP-ABC-123&siteId=1&code={code}");
                    let req = format!(
                        "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        form.len(),
                        form
                    );
                    let _ = s.write_all(req.as_bytes());
                });
                Ok(())
            },
            || Ok("-----BEGIN CERTIFICATE REQUEST-----\nMOCKCSR\n-----END CERTIFICATE REQUEST-----\n".into()),
            |_, _| {},
        )
        .unwrap();

        assert_eq!(browser_opens.load(Ordering::Relaxed), 1);
        assert!(!res1.reused_cached_auth);
        assert_eq!(res1.team_id, "TEAM-1001");
        assert_eq!(res1.cert_id, "CERT-42");
        assert_eq!(res1.device_id, "DEV-77");
        assert_eq!(res1.user_name, "tester@huawei");
        assert!(res1.cer_path.is_file());
        assert!(res1.p7b_path.is_file());
        assert!(fs::read_to_string(&res1.cer_path).unwrap().contains("MOCKCERT"));
        assert!(state.uploaded_csr.lock().unwrap().contains("MOCKCSR"));
        assert_eq!(state.registered_udids.lock().unwrap().as_slice(), &[udid]);
        // Provision quota exceeded on 1st try -> deleted PROV-OLD-1 -> succeeded -> cleaned up PROV-99
        assert_eq!(
            state.deleted_provisions.lock().unwrap().as_slice(),
            &["PROV-OLD-1".to_string(), "PROV-99".to_string()]
        );

        // Run 2: Reuse cached token, simulate code=4000 expired once -> auto refresh WITHOUT browser!
        state.token_expired_once.store(true, Ordering::Relaxed);
        let res2 = execute_huawei_auto_sign(
            &ep,
            &dir,
            udid,
            "fun.oboard.harmonios",
            false,
            Duration::from_secs(5),
            &cancel,
            |_auth_url| Err("should not open browser when cached token refreshes cleanly".into()),
            || Ok("-----BEGIN CERTIFICATE REQUEST-----\nMOCKCSR2\n-----END CERTIFICATE REQUEST-----\n".into()),
            |_, _| {},
        )
        .unwrap();

        assert!(res2.reused_cached_auth);
        assert_eq!(state.refresh_calls.load(Ordering::Relaxed), 1);
        assert_eq!(auth_status_from_cache(&dir.join("huawei-auth.json")).user_name, "tester@huawei");

        stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loopback_oauth_handles_multipart_get_and_user_cancellation() {
        let ep = HuaweiEndpoints::production();

        // 1. Multipart form-data callback
        let (server, _, csrf) = bind_loopback_oauth(&ep).unwrap();
        let port = server.port();
        let cancel = AtomicBool::new(false);
        let csrf_c = csrf.clone();
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
            let boundary = "----WebKitFormBoundaryHmTest";
            let body = format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"code\"\r\n\r\n{csrf_c}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"tempToken\"\r\n\r\nMP-TOK-99\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"siteId\"\r\n\r\n7\r\n\
                 --{boundary}--\r\n"
            );
            let req = format!(
                "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: multipart/form-data; boundary={boundary}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = s.write_all(req.as_bytes());
        });
        let res = wait_for_loopback_callback(server, &ep, &csrf, Duration::from_secs(5), &cancel).unwrap();
        assert_eq!(res.temp_token, "MP-TOK-99");
        assert_eq!(res.site, "DE");

        // 2. GET query callback with user cancellation (`quit=quit`)
        let (server2, _, csrf2) = bind_loopback_oauth(&ep).unwrap();
        let port2 = server2.port();
        let csrf2_c = csrf2.clone();
        std::thread::spawn(move || {
            let mut s = TcpStream::connect(("127.0.0.1", port2)).unwrap();
            let req = format!(
                "GET /callback?code={csrf2_c}&quit=quit HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(req.as_bytes());
        });
        let err = wait_for_loopback_callback(server2, &ep, &csrf2, Duration::from_secs(5), &cancel)
            .unwrap_err();
        assert!(err.contains("取消"), "unexpected error: {err}");

        // 3. IPv6 `[::1]` localhost callback (Windows Edge/Chrome often resolves `localhost` to ::1)
        let (server3, _, csrf3) = bind_loopback_oauth(&ep).unwrap();
        if server3.has_ipv6() {
            let port3 = server3.port();
            let csrf3_c = csrf3.clone();
            std::thread::spawn(move || {
                let mut s = TcpStream::connect((std::net::Ipv6Addr::LOCALHOST, port3)).unwrap();
                let req = format!(
                    "GET /callback?code={csrf3_c}&tempToken=IPV6-TOK-77&siteId=1 HTTP/1.1\r\nHost: localhost:{port3}\r\nConnection: close\r\n\r\n"
                );
                let _ = s.write_all(req.as_bytes());
            });
            let res3 =
                wait_for_loopback_callback(server3, &ep, &csrf3, Duration::from_secs(5), &cancel)
                    .unwrap();
            assert_eq!(res3.temp_token, "IPV6-TOK-77");
            assert_eq!(res3.site, "CN");
        }
    }

    #[test]
    fn end_to_end_auto_sign_with_native_csr_and_p7b_inspection() {

        let state = MockHuaweiState::new();
        let (base_url, stop) = spawn_mock_huawei_server(state.clone());
        let ep = HuaweiEndpoints {
            auth_base_url: base_url.clone(),
            cloud_base_url: base_url,
        };
        let dir = std::env::temp_dir().join(format!(
            "hm-huawei-realcsr-it-{}-{}",
            std::process::id(),
            now_epoch_secs()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let udid = "A003778CEF02B61234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12";
        let cancel = AtomicBool::new(false);
        let dir_for_csr = dir.clone();

        let res = execute_huawei_auto_sign(
            &ep,
            &dir,
            udid,
            "fun.oboard.harmonios",
            true,
            Duration::from_secs(10),
            &cancel,
            |auth_url| {
                let query = auth_url.split_once('?').unwrap().1;
                let mut q = HashMap::new();
                parse_urlencoded_into(query, &mut q);
                let port: u16 = q["port"].parse().unwrap();
                let code = q["code"].clone();
                std::thread::spawn(move || {
                    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    let req = format!(
                        "GET /?tempToken=REAL-CSR-TEMP&siteId=1&code={code} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
                    );
                    let _ = s.write_all(req.as_bytes());
                });
                Ok(())
            },
            move || {
                let p12 = dir_for_csr.join("real.p12");
                let csr = dir_for_csr.join("real.csr");
                crate::native_sign::generate_keystore_and_csr(
                    &p12,
                    &csr,
                    "harmonios_debug_key",
                    "TestPwd123!",
                    "C=CN,O=Harmonios,OU=Harmonios,CN=Harmonios IT",
                )?;
                fs::read_to_string(&csr).map_err(|e| e.to_string())
            },
            |_, _| {},
        )
        .unwrap();

        let uploaded = state.uploaded_csr.lock().unwrap().clone();
        assert!(
            uploaded.contains("BEGIN NEW CERTIFICATE REQUEST")
                || uploaded.contains("BEGIN CERTIFICATE REQUEST"),
            "csr={uploaded}"
        );
        let inspected =
            harmonios_converter::toolkit::hap_repack::inspect_p7b_profile(&res.p7b_path, Some(udid))
                .unwrap();
        assert_eq!(inspected.bundle_name, "fun.oboard.harmonios");
        assert_eq!(inspected.device_authorized, Some(true));

        stop.store(true, Ordering::Relaxed);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lenient_json_parser_recovers_malformed_hex_escape_in_access_token_response() {
        // Reproduces serde_json `unexpected end of hex escape` when Huawei's JSON string
        // contains an unescaped `\u` (e.g. in userName/nickName or truncated escape).
        let broken = r#"{"status":true,"userInfo":{"userName":"abc\user","accessToken":"tok_123","refreshToken":"ref_456","nationalCode":"CN","realName":true}}"#;
        assert!(serde_json::from_str::<Value>(broken).is_err());
        let parsed = parse_huawei_json_lenient(broken).expect("lenient parser must recover");
        assert_eq!(parsed["status"].as_bool(), Some(true));
        assert_eq!(parsed["userInfo"]["accessToken"].as_str(), Some("tok_123"));
        assert_eq!(parsed["userInfo"]["userName"].as_str(), Some(r"abc\user"));

        // Valid `\uXXXX` escapes (including full surrogate pairs like 𝓗𝓒𝓜) must remain intact
        let valid_unicode = r#"{"status":true,"userInfo":{"userName":"\u534e\u4e3a","nickName":"\uD835\uDCD7\uD835\uDCD2\uD835\uDCDC","accessToken":"tok_ok"}}"#;
        let parsed_ok = parse_huawei_json_lenient(valid_unicode).unwrap();
        assert_eq!(parsed_ok["userInfo"]["userName"].as_str(), Some("华为"));
        assert_eq!(parsed_ok["userInfo"]["nickName"].as_str(), Some("𝓗𝓒𝓜"));

        // Truncated/masked UTF-16 surrogate pair from Huawei server (e.g. 𝓗𝓒𝓜 cut mid-surrogate)
        let lone_surrogate = r#"{"status":true,"userInfo":{"name":"\uD835***\uDCDC","accessToken":"tok_hcm"}}"#;
        assert!(serde_json::from_str::<Value>(lone_surrogate).is_err());
        let parsed_hcm = parse_huawei_json_lenient(lone_surrogate).expect("lone surrogate must recover");
        assert_eq!(parsed_hcm["userInfo"]["accessToken"].as_str(), Some("tok_hcm"));

        // Redaction hides tokens in error previews
        let redacted = redact_sensitive_json_preview(r#"{"accessToken":"secret_tok","bad":"#);
        assert!(!redacted.contains("secret_tok"));
        assert!(redacted.contains("***"));
    }
}
