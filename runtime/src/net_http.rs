//! High-performance async HTTP/2 + TLS + cached-DNS stack for guest NSURLSession.
//!
//! Replaces the legacy ArkTS `@kit.NetworkKit` + N-API JSON/Base64 polling bridge
//! with a direct in-process Tokio + reqwest/hyper (HTTP/2, rustls+ring, webpki-roots)
//! engine. Responses are pushed back via an immediate C callback with zero polling.

use std::collections::HashMap;
use std::ffi::c_char;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::header::{HOST, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method};

#[repr(C)]
pub struct HmHttpHeaderKV {
    pub name: *const c_char,
    pub name_len: usize,
    pub value: *const c_char,
    pub value_len: usize,
}

pub type HmHttpCompleteCb = extern "C" fn(
    request_id: u64,
    status_code: i32,
    headers_json: *const c_char,
    headers_json_len: usize,
    body: *const u8,
    body_len: usize,
    error_code: i32,
    error_msg: *const c_char,
    error_msg_len: usize,
);

/// In-memory TTL DNS cache to eliminate repeated `getaddrinfo` latency on hot API hosts.
struct CachedDnsResolver {
    cache: RwLock<HashMap<String, (Vec<SocketAddr>, Instant)>>,
}

impl CachedDnsResolver {
    fn new() -> Self {
        Self {
            cache: RwLock::new(HashMap::new()),
        }
    }
}

impl Resolve for CachedDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_ascii_lowercase();
        let now = Instant::now();
        if let Ok(guard) = self.cache.read() {
            if let Some((addrs, expires)) = guard.get(&host) {
                if *expires > now && !addrs.is_empty() {
                    let cloned = addrs.clone();
                    return Box::pin(async move {
                        let iter: Addrs = Box::new(cloned.into_iter());
                        Ok(iter)
                    });
                }
            }
        }
        let cache_ptr = &self.cache as *const RwLock<HashMap<String, (Vec<SocketAddr>, Instant)>> as usize;
        Box::pin(async move {
            let lookup_host = host.clone();
            let resolved: Vec<SocketAddr> = tokio::net::lookup_host((lookup_host.as_str(), 0))
                .await
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send + Sync>)?
                .collect();
            if !resolved.is_empty() {
                // SAFETY: CachedDnsResolver lives inside the global OnceLock<HttpEngine>
                // for the lifetime of the process.
                let cache = unsafe {
                    &*(cache_ptr as *const RwLock<HashMap<String, (Vec<SocketAddr>, Instant)>>)
                };
                if let Ok(mut guard) = cache.write() {
                    if guard.len() > 256 {
                        let t = Instant::now();
                        guard.retain(|_, (_, exp)| *exp > t);
                    }
                    guard.insert(host, (resolved.clone(), Instant::now() + Duration::from_secs(120)));
                }
            }
            let iter: Addrs = Box::new(resolved.into_iter());
            Ok(iter)
        })
    }
}

struct HttpEngine {
    rt: tokio::runtime::Runtime,
    client: Client,
    http1_client: Client,
    tls_cfg_h1: rustls::ClientConfig,
}

static HTTP_ENGINE: OnceLock<Option<HttpEngine>> = OnceLock::new();

fn build_tls_config(alpn: Vec<Vec<u8>>) -> Option<rustls::ClientConfig> {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut root_store = rustls::RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = alpn;
    Some(tls_cfg)
}

fn build_engine() -> Option<HttpEngine> {
    let tls_cfg = build_tls_config(vec![b"h2".to_vec(), b"http/1.1".to_vec()])?;
    let tls_cfg_h1 = build_tls_config(vec![b"http/1.1".to_vec()])?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("hm-http-io")
        .enable_all()
        .build()
        .ok()?;

    let dns = Arc::new(CachedDnsResolver::new());
    let client = Client::builder()
        .use_preconfigured_tls(tls_cfg)
        .dns_resolver(dns.clone())
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .http2_keep_alive_interval(Duration::from_secs(20))
        .http2_keep_alive_while_idle(true)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .ok()?;

    // Fallback HTTP/1.1 client for CDNs whose HTTP/2 stack trips hyper's strict
    // flow-control / stream-reset checks on large media/resource downloads.
    let http1_client = Client::builder()
        .use_preconfigured_tls(tls_cfg_h1)
        .dns_resolver(dns)
        .pool_max_idle_per_host(16)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(30))
        .connect_timeout(Duration::from_secs(15))
        .build()
        .ok()?;

    Some(HttpEngine {
        rt,
        client,
        http1_client,
        tls_cfg_h1: {
            let mut root_store = rustls::RootCertStore::empty();
            root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .ok()?
                .with_root_certificates(root_store)
                .with_no_client_auth();
            cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            cfg
        },
    })
}

/// Detect HTTPDNS requests targeting `https://<ip>[:port]/...` with a domain `Host:` header.
/// Returns `(rewritten_url, domain_host, target_socket_addr)` so `reqwest` validates TLS
/// against the real hostname while still connecting to the HTTPDNS IP.
fn rewrite_httpdns_target(url: &str, headers: &HeaderMap) -> Option<(String, String, SocketAddr)> {
    let rest = url.strip_prefix("https://")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let tail = &rest[auth_end..];
    let (ip_str, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let close = after_bracket.find(']')?;
        let ip_part = &after_bracket[..close];
        let port_part = &after_bracket[close + 1..];
        let port = if port_part.is_empty() {
            443u16
        } else {
            port_part.strip_prefix(':')?.parse::<u16>().ok()?
        };
        (ip_part, port)
    } else if let Some((h, p)) = authority.rsplit_once(':') {
        (h, p.parse::<u16>().ok()?)
    } else {
        (authority, 443u16)
    };
    let ip: IpAddr = ip_str.parse().ok()?;
    let host_val = headers.get(HOST)?.to_str().ok()?.trim();
    if host_val.is_empty() || host_val.contains(['/', ' ', '\t', '@']) {
        return None;
    }
    let domain = if let Some((d, _)) = host_val.rsplit_once(':') {
        d
    } else {
        host_val
    };
    if domain.is_empty() || domain.parse::<IpAddr>().is_ok() {
        return None;
    }
    let rewritten = if port == 443 {
        format!("https://{domain}{tail}")
    } else {
        format!("https://{domain}:{port}{tail}")
    };
    Some((rewritten, domain.to_string(), SocketAddr::new(ip, port)))
}

fn engine() -> Option<&'static HttpEngine> {
    HTTP_ENGINE.get_or_init(build_engine).as_ref()
}

fn format_reqwest_error(err: &reqwest::Error) -> String {
    use std::error::Error;
    let mut msg = err.to_string();
    let mut src = err.source();
    let mut depth = 0;
    while let Some(cause) = src {
        if depth >= 3 {
            break;
        }
        msg.push_str(" | cause: ");
        msg.push_str(&cause.to_string());
        src = cause.source();
        depth += 1;
    }
    msg
}

fn map_reqwest_error(err: &reqwest::Error) -> (i32, String) {
    let msg = format_reqwest_error(err);
    let code = if err.is_timeout() {
        -1001 // NSURLErrorTimedOut
    } else if err.is_connect() {
        if msg.contains("dns") || msg.contains("lookup") || msg.contains("resolve") {
            -1003 // NSURLErrorCannotFindHost
        } else {
            -1004 // NSURLErrorCannotConnectToHost
        }
    } else if msg.contains("tls") || msg.contains("certificate") || msg.contains("handshake") {
        -1200 // NSURLErrorSecureConnectionFailed
    } else if err.is_decode() {
        -1015 // NSURLErrorCannotDecodeRawData
    } else if err.is_body() {
        -1005 // NSURLErrorNetworkConnectionLost
    } else {
        -1009 // NSURLErrorNotConnectedToInternet
    };
    (code, msg)
}

fn headers_to_json(headers: &HeaderMap) -> String {
    let mut map = serde_json::Map::with_capacity(headers.len());
    for (k, v) in headers.iter() {
        if let Ok(val_str) = v.to_str() {
            let key = k.as_str().to_string();
            if let Some(serde_json::Value::String(existing)) = map.get_mut(&key) {
                existing.push_str(", ");
                existing.push_str(val_str);
            } else {
                map.insert(key, serde_json::Value::String(val_str.to_string()));
            }
        }
    }
    serde_json::Value::Object(map).to_string()
}

/// Submit an async HTTP/HTTPS request directly to the Rust Tokio + reqwest engine.
///
/// Copies all request parameters before returning, then invokes `on_complete`
/// on the Tokio worker thread as soon as the response or error arrives.
///
/// # Safety
/// Pointers must remain valid for the duration of this call only.
#[no_mangle]
pub unsafe extern "C" fn hm_rust_http_submit(
    request_id: u64,
    method: *const c_char,
    method_len: usize,
    url: *const c_char,
    url_len: usize,
    headers: *const HmHttpHeaderKV,
    header_count: usize,
    body: *const u8,
    body_len: usize,
    timeout_ms: u32,
    on_complete: Option<HmHttpCompleteCb>,
) -> bool {
    let Some(cb) = on_complete else {
        return false;
    };
    let Some(eng) = engine() else {
        return false;
    };
    if url.is_null() || url_len == 0 {
        return false;
    }

    let method_str = if !method.is_null() && method_len > 0 {
        String::from_utf8_lossy(std::slice::from_raw_parts(method as *const u8, method_len))
            .into_owned()
    } else {
        "GET".to_string()
    };
    let url_str = String::from_utf8_lossy(std::slice::from_raw_parts(url as *const u8, url_len))
        .into_owned();

    let mut hdr_map = HeaderMap::new();
    if !headers.is_null() && header_count > 0 {
        let slice = std::slice::from_raw_parts(headers, header_count.min(128));
        for kv in slice {
            if kv.name.is_null() || kv.name_len == 0 || kv.value.is_null() {
                continue;
            }
            let n = std::slice::from_raw_parts(kv.name as *const u8, kv.name_len);
            let v = std::slice::from_raw_parts(kv.value as *const u8, kv.value_len);
            if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(n), HeaderValue::from_bytes(v)) {
                hdr_map.append(hn, hv);
            }
        }
    }

    let body_vec = if !body.is_null() && body_len > 0 {
        std::slice::from_raw_parts(body, body_len).to_vec()
    } else {
        Vec::new()
    };

    let req_timeout = Duration::from_millis(if timeout_ms > 0 { timeout_ms as u64 } else { 30_000 });
    let client = eng.client.clone();
    let http1_client = eng.http1_client.clone();
    let httpdns = rewrite_httpdns_target(&url_str, &hdr_map);
    let tls_cfg_h1 = if httpdns.is_some() {
        Some(eng.tls_cfg_h1.clone())
    } else {
        None
    };

    eng.rt.spawn(async move {
        let parsed_method = Method::from_bytes(method_str.as_bytes()).unwrap_or(Method::GET);
        let can_retry_h1 = parsed_method == Method::GET || parsed_method == Method::HEAD;

        let (eff_url, eff_headers, httpdns_client) =
            if let (Some((rewritten, domain, addr)), Some(tls_cfg)) = (httpdns, tls_cfg_h1) {
                let mut h = hdr_map.clone();
                h.remove(HOST);
                let c = Client::builder()
                    .use_preconfigured_tls(tls_cfg)
                    .resolve(&domain, addr)
                    .tcp_nodelay(true)
                    .connect_timeout(Duration::from_secs(15))
                    .build()
                    .ok();
                if let Some(c) = c {
                    (rewritten, h, Some(c))
                } else {
                    (url_str, hdr_map, None)
                }
            } else {
                (url_str, hdr_map, None)
            };

        let exec_once = |c: &Client| {
            let mut builder = c
                .request(parsed_method.clone(), &eff_url)
                .headers(eff_headers.clone())
                .timeout(req_timeout);
            if !body_vec.is_empty() {
                builder = builder.body(body_vec.clone());
            }
            async move {
                let resp = builder.send().await?;
                let status = resp.status().as_u16() as i32;
                let hdrs_json = headers_to_json(resp.headers());
                let bytes = resp.bytes().await?;
                Ok::<_, reqwest::Error>((status, hdrs_json, bytes))
            }
        };

        let result = if let Some(ref pinned) = httpdns_client {
            exec_once(pinned).await
        } else {
            match exec_once(&client).await {
                Ok(ok) => Ok(ok),
                Err(e) if can_retry_h1 && (e.is_body() || e.is_decode()) => {
                    exec_once(&http1_client).await
                }
                Err(e) => Err(e),
            }
        };

        match result {
            Ok((status, hdrs_json, bytes)) => {
                cb(
                    request_id,
                    status,
                    hdrs_json.as_ptr() as *const c_char,
                    hdrs_json.len(),
                    bytes.as_ptr(),
                    bytes.len(),
                    0,
                    std::ptr::null(),
                    0,
                );
            }
            Err(e) => {
                let (code, msg) = map_reqwest_error(&e);
                cb(
                    request_id,
                    0,
                    b"{}".as_ptr() as *const c_char,
                    2,
                    std::ptr::null(),
                    0,
                    code,
                    msg.as_ptr() as *const c_char,
                    msg.len(),
                );
            }
        }
    });

    true
}
