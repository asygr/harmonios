//! In-process slotless Rust replacement for iOS `mDNSResponder`
//! (`com.apple.dnssd.service`).
//!
//! Serves `Network.framework` / `libsystem_dnssd` XPC `getaddrinfo` and `stop`
//! commands directly via the host OS resolver (`std::net::ToSocketAddrs`),
//! eliminating the virtual `mDNSResponder` process and reclaiming its VA slot,
//! VMAs, and RSS.
//!
//! Wire format matches Apple's XPC DNS-SD protocol (same protocol spoken by
//! `com.apple.dnssd.service` on iOS 26/27):
//! - Request dict:
//!   - `"command"`: `"getaddrinfo"` | `"stop"`
//!   - `"id"`: `uint64`
//!   - `"params"`: dict containing `"hostname"` (string), optional `"service_scheme"`
//! - Immediate reply dict (on `reply_port`):
//!   - `"error"`: `int64` (`0` for accepted `getaddrinfo`/`stop`, `-65544` otherwise)
//! - Async result event dict (on connection's `client_event_port`):
//!   - `"id"`: `uint64`
//!   - `"results"`: array of dicts with keys `flags`, `rclass`,
//!     `interface_index`, `error`, `rdata`, `rtype`, `rname`, `rprotocol`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::xpc::{XpcArrayValueBuilder, XpcDecoder, XpcDictValueBuilder, XpcReplyBuilder};

const K_TYPE_A: u64 = 1;
const K_TYPE_AAAA: u64 = 28;
const K_TYPE_HTTPS: u64 = 65;
const K_CLASS_IN: u64 = 1;
const K_DNS_ERR_NO_ERROR: i64 = 0;
const K_DNS_ERR_NO_SUCH_RECORD: i64 = -65554;
const K_DNS_ERR_UNSUPPORTED: i64 = -65544;
const K_RPROTOCOL_UDP: u64 = 1;
const K_FLAGS_ADD: u64 = 2;

const MAX_HOSTNAME_BYTES: usize = 254;
const MAX_RNAME_BYTES: usize = MAX_HOSTNAME_BYTES + 1; // optional added trailing dot
const MAX_ADDRESSES_PER_FAMILY: usize = 16;
const RECORD_BUFFER_BYTES: usize = 512;
const ARRAY_HEADER_BYTES: usize = 12;

/// Parsed DNS-SD `getaddrinfo` lookup request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnssdLookupRequest {
    pub req_id: u64,
    pub hostname: String,
    pub rname: String,
    pub want_svcb: bool,
    pub is_localhost: bool,
}

/// Result of synchronously parsing and acknowledging a `com.apple.dnssd.service` XPC request.
#[derive(Debug)]
pub struct DnssdHandleOutcome {
    /// Immediate XPC reply message bytes for `reply_port` (if `reply_port != 0`).
    pub reply: Option<Vec<u8>>,
    /// Async lookup to resolve off-thread and deliver to `client_event_port`.
    pub lookup: Option<DnssdLookupRequest>,
}

/// In-process Rust DNS-SD engine.
#[derive(Debug, Default)]
pub struct NativeDnssdEngine {
    queries_total: AtomicU64,
    queries_resolved: AtomicU64,
    queries_failed: AtomicU64,
}

impl NativeDnssdEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stats(&self) -> (u64, u64, u64) {
        (
            self.queries_total.load(Ordering::Relaxed),
            self.queries_resolved.load(Ordering::Relaxed),
            self.queries_failed.load(Ordering::Relaxed),
        )
    }

    /// RFC 6761: `localhost` and `*.localhost` resolve locally to loopback.
    pub fn is_localhost_name(name: &str) -> bool {
        let trimmed = name.strip_suffix('.').unwrap_or(name);
        if trimmed.contains('\\') || trimmed.len() < "localhost".len() {
            return false;
        }
        let start = trimmed.len() - "localhost".len();
        (start == 0 || trimmed.as_bytes()[start - 1] == b'.')
            && trimmed[start..].eq_ignore_ascii_case("localhost")
    }

    /// Parse an incoming XPC message for `com.apple.dnssd.service` and build
    /// the immediate acknowledgement reply.
    pub fn handle_message(&self, payload: Option<&[u8]>, reply_port: u32) -> DnssdHandleOutcome {
        let root = payload.and_then(XpcDecoder::parse_root);
        let command = root
            .and_then(|r| XpcDecoder::dictionary_get(r, b"command"))
            .and_then(XpcDecoder::string)
            .map(|s| s.trim_end_matches('\0'));

        let mut lookup: Option<DnssdLookupRequest> = None;
        let err_code = match command {
            Some("getaddrinfo") => {
                let req_id = root
                    .and_then(|r| XpcDecoder::dictionary_get(r, b"id"))
                    .and_then(XpcDecoder::uint64)
                    .unwrap_or(0);
                let params = root.and_then(|r| XpcDecoder::dictionary_get(r, b"params"));
                let host = params
                    .and_then(|p| XpcDecoder::dictionary_get(p, b"hostname"))
                    .and_then(XpcDecoder::string)
                    .map(|s| s.trim_end_matches('\0'));
                if let Some(host) = host.filter(|h| !h.is_empty() && h.len() <= MAX_HOSTNAME_BYTES)
                {
                    let rname = if host.ends_with('.') {
                        host.to_string()
                    } else {
                        format!("{host}.")
                    };
                    let want_svcb = params
                        .and_then(|p| XpcDecoder::dictionary_get(p, b"service_scheme"))
                        .is_some();
                    self.queries_total.fetch_add(1, Ordering::Relaxed);
                    lookup = Some(DnssdLookupRequest {
                        req_id,
                        hostname: host.to_string(),
                        rname,
                        want_svcb,
                        is_localhost: Self::is_localhost_name(host),
                    });
                    K_DNS_ERR_NO_ERROR
                } else {
                    K_DNS_ERR_UNSUPPORTED
                }
            }
            Some("stop") => K_DNS_ERR_NO_ERROR,
            _ => K_DNS_ERR_UNSUPPORTED,
        };

        let reply = if reply_port != 0 {
            let mut buf = [0u8; 256];
            let len = XpcReplyBuilder::new_simple(&mut buf, reply_port).and_then(|mut b| {
                b.set_message_id(0x2000_0000);
                b.put_int64(b"error", err_code)?;
                b.finish()
            });
            len.map(|n| buf[..n].to_vec())
        } else {
            None
        };

        DnssdHandleOutcome { reply, lookup }
    }

    /// Resolve a hostname to IPv4 and IPv6 addresses via the host OS resolver.
    pub fn resolve_addresses(&self, req: &DnssdLookupRequest) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
        if req.is_localhost {
            self.queries_resolved.fetch_add(1, Ordering::Relaxed);
            return (vec![Ipv4Addr::LOCALHOST], vec![Ipv6Addr::LOCALHOST]);
        }
        let lookup_name = req.hostname.strip_suffix('.').unwrap_or(&req.hostname);
        if let Ok(ip) = lookup_name.parse::<IpAddr>() {
            self.queries_resolved.fetch_add(1, Ordering::Relaxed);
            return match ip {
                IpAddr::V4(v4) => (vec![v4], Vec::new()),
                IpAddr::V6(v6) => (Vec::new(), vec![v6]),
            };
        }

        let mut v4 = Vec::new();
        let mut v6 = Vec::new();
        if let Ok(iter) = (lookup_name, 0u16).to_socket_addrs() {
            for sa in iter {
                match sa.ip() {
                    IpAddr::V4(addr)
                        if !v4.contains(&addr) && v4.len() < MAX_ADDRESSES_PER_FAMILY =>
                    {
                        v4.push(addr)
                    }
                    IpAddr::V6(addr)
                        if !v6.contains(&addr) && v6.len() < MAX_ADDRESSES_PER_FAMILY =>
                    {
                        v6.push(addr)
                    }
                    _ => {}
                }
            }
        }
        if v4.is_empty() && v6.is_empty() {
            self.queries_failed.fetch_add(1, Ordering::Relaxed);
        } else {
            self.queries_resolved.fetch_add(1, Ordering::Relaxed);
        }
        (v4, v6)
    }

    fn push_record(
        arr: &mut XpcArrayValueBuilder<'_>,
        rname: &[u8],
        rtype: u64,
        rdata: Option<&[u8]>,
    ) -> Option<()> {
        let mut dict_buf = [0u8; RECORD_BUFFER_BYTES];
        let mut d = XpcDictValueBuilder::new(&mut dict_buf)?;
        d.put_uint64(b"flags", K_FLAGS_ADD)?;
        d.put_uint64(b"rclass", K_CLASS_IN)?;
        d.put_uint64(b"interface_index", 0)?;
        if let Some(bytes) = rdata {
            d.put_int64(b"error", K_DNS_ERR_NO_ERROR)?;
            d.put_data(b"rdata", bytes)?;
        } else {
            d.put_int64(b"error", K_DNS_ERR_NO_SUCH_RECORD)?;
            d.put_data(b"rdata", &[])?;
        }
        d.put_uint64(b"rtype", rtype)?;
        d.put_string(b"rname", rname)?;
        d.put_uint64(b"rprotocol", K_RPROTOCOL_UDP)?;
        let len = d.finish();
        arr.push_raw_value(&dict_buf[..len])
    }

    /// Encode the async `com.apple.dnssd.service` XPC event message containing
    /// `{"id": req_id, "results": [...]}` ready to deliver to `client_event_port`.
    pub fn build_results_event(
        req: &DnssdLookupRequest,
        v4: &[Ipv4Addr],
        v6: &[Ipv6Addr],
        dest_port: u32,
    ) -> Option<Vec<u8>> {
        // Each family contributes at least one record (including a negative
        // result), and HTTPS adds one more when requested. A record can contain
        // the full rname, so 8 KiB is insufficient for the resolver's existing
        // maximum of 16 addresses per family.
        if req.rname.len() > MAX_RNAME_BYTES
            || v4.len() > MAX_ADDRESSES_PER_FAMILY
            || v6.len() > MAX_ADDRESSES_PER_FAMILY
        {
            return None;
        }
        let count = v4.len().max(1) + v6.len().max(1) + usize::from(req.want_svcb);
        let capacity = ARRAY_HEADER_BYTES + count * RECORD_BUFFER_BYTES;
        let mut arr_buf = vec![0u8; capacity];
        let arr_len = {
            let mut arr = XpcArrayValueBuilder::new(&mut arr_buf)?;
            let rname_bytes = req.rname.as_bytes();
            if req.want_svcb {
                Self::push_record(&mut arr, rname_bytes, K_TYPE_HTTPS, None)?;
            }
            if v6.is_empty() {
                Self::push_record(&mut arr, rname_bytes, K_TYPE_AAAA, None)?;
            } else {
                for addr in v6 {
                    let octets = addr.octets();
                    Self::push_record(&mut arr, rname_bytes, K_TYPE_AAAA, Some(&octets))?;
                }
            }
            if v4.is_empty() {
                Self::push_record(&mut arr, rname_bytes, K_TYPE_A, None)?;
            } else {
                for addr in v4 {
                    let octets = addr.octets();
                    Self::push_record(&mut arr, rname_bytes, K_TYPE_A, Some(&octets))?;
                }
            }
            arr.finish()
        };

        let mut msg_buf = vec![0u8; arr_len + 256];
        let mut b = XpcReplyBuilder::new_simple(&mut msg_buf, dest_port)?;
        b.set_message_id(0x1000_0000);
        b.put_uint64(b"id", req.req_id)?;
        b.put_raw_value(b"results", &arr_buf[..arr_len])?;
        let total = b.finish()?;
        msg_buf.truncate(total);
        Some(msg_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_getaddrinfo_payload(req_id: u64, host: &str, with_scheme: bool) -> Vec<u8> {
        let mut params_buf = [0u8; 512];
        let mut params = XpcDictValueBuilder::new(&mut params_buf).unwrap();
        params.put_string(b"hostname", host.as_bytes()).unwrap();
        if with_scheme {
            params.put_string(b"service_scheme", b"https").unwrap();
        }
        let params_len = params.finish();

        let mut msg = [0u8; 1024];
        let mut b = XpcReplyBuilder::new_simple(&mut msg, 0x1234).unwrap();
        b.put_string(b"command", b"getaddrinfo").unwrap();
        b.put_uint64(b"id", req_id).unwrap();
        b.put_raw_value(b"params", &params_buf[..params_len])
            .unwrap();
        let total = b.finish().unwrap();
        // Return XPC payload starting right after 24-byte Mach header.
        msg[24..total].to_vec()
    }

    #[test]
    fn localhost_detection_matches_rfc6761() {
        assert!(NativeDnssdEngine::is_localhost_name("localhost"));
        assert!(NativeDnssdEngine::is_localhost_name("localhost."));
        assert!(NativeDnssdEngine::is_localhost_name("LOCALHOST"));
        assert!(NativeDnssdEngine::is_localhost_name("api.localhost"));
        assert!(!NativeDnssdEngine::is_localhost_name("notlocalhost"));
        assert!(!NativeDnssdEngine::is_localhost_name("example.com"));
        assert!(!NativeDnssdEngine::is_localhost_name("a\\b.localhost"));
    }

    #[test]
    fn getaddrinfo_reply_and_localhost_results_encode_cleanly() {
        let engine = NativeDnssdEngine::new();
        let payload = build_getaddrinfo_payload(42, "localhost", true);
        let outcome = engine.handle_message(Some(&payload), 0x5678);

        let reply = outcome.reply.expect("expected immediate reply");
        let reply_root = XpcDecoder::parse_root(&reply[24..]).expect("valid reply XPC");
        assert_eq!(
            XpcDecoder::dictionary_get(reply_root, b"error").and_then(XpcDecoder::int64),
            Some(0)
        );

        let req = outcome.lookup.expect("expected lookup request");
        assert_eq!(req.req_id, 42);
        assert_eq!(req.rname, "localhost.");
        assert!(req.want_svcb);
        assert!(req.is_localhost);

        let (v4, v6) = engine.resolve_addresses(&req);
        assert_eq!(v4, vec![Ipv4Addr::LOCALHOST]);
        assert_eq!(v6, vec![Ipv6Addr::LOCALHOST]);

        let event = NativeDnssdEngine::build_results_event(&req, &v4, &v6, 0x9abc)
            .expect("valid results event");
        let ev_root = XpcDecoder::parse_root(&event[24..]).expect("valid event XPC");
        assert_eq!(
            XpcDecoder::dictionary_get(ev_root, b"id").and_then(XpcDecoder::uint64),
            Some(42)
        );
        let results = XpcDecoder::dictionary_get(ev_root, b"results").expect("results array");
        assert!(XpcDecoder::array_get(results, 0).is_some()); // HTTPS
        assert!(XpcDecoder::array_get(results, 1).is_some()); // AAAA
        assert!(XpcDecoder::array_get(results, 2).is_some()); // A
        assert!(XpcDecoder::array_get(results, 3).is_none());
    }

    #[test]
    fn bounded_maximum_dual_stack_results_survive_encoding() {
        // A 253-byte conventional DNS name; no OS resolver call.
        let host = format!(
            "{}.{}.{}.{}",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(61)
        );
        assert_eq!(host.len(), 253);
        let req = NativeDnssdEngine::new()
            .handle_message(Some(&build_getaddrinfo_payload(101, &host, true)), 1)
            .lookup
            .unwrap();
        let v4: Vec<_> = (1..=16).map(|i| Ipv4Addr::new(192, 0, 2, i)).collect();
        let v6: Vec<_> = (1..=16)
            .map(|i| Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, i))
            .collect();
        let message = NativeDnssdEngine::build_results_event(&req, &v4, &v6, 2)
            .expect("accepted bounded response must have an async event");
        assert!(message.len() > 8192);
        let root = XpcDecoder::parse_root(&message[24..]).unwrap();
        let records = XpcDecoder::dictionary_get(root, b"results").unwrap();
        assert_eq!(
            XpcDecoder::dictionary_get(root, b"id").and_then(XpcDecoder::uint64),
            Some(101)
        );
        for (index, (rtype, expected)) in std::iter::once((K_TYPE_HTTPS, None))
            .chain(
                v6.iter()
                    .map(|ip| (K_TYPE_AAAA, Some(ip.octets().to_vec()))),
            )
            .chain(v4.iter().map(|ip| (K_TYPE_A, Some(ip.octets().to_vec()))))
            .enumerate()
        {
            let rec = XpcDecoder::array_get(records, index as u32).unwrap();
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"rtype").and_then(XpcDecoder::uint64),
                Some(rtype)
            );
            let name = XpcDecoder::dictionary_get(rec, b"rname")
                .and_then(XpcDecoder::string)
                .unwrap();
            assert_eq!(name.trim_end_matches('\0'), req.rname);
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"error").and_then(XpcDecoder::int64),
                Some(if expected.is_some() {
                    K_DNS_ERR_NO_ERROR
                } else {
                    K_DNS_ERR_NO_SUCH_RECORD
                })
            );
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"rdata").and_then(XpcDecoder::data),
                Some(expected.as_deref().unwrap_or(&[]))
            );
        }
        assert!(XpcDecoder::array_get(records, 33).is_none());
    }

    #[test]
    fn max_admitted_name_and_both_address_families_fit_with_or_without_https() {
        // handle_message admits 254 bytes without a trailing dot.
        let host = format!(
            "{}.{}.{}.{}",
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(62)
        );
        assert_eq!(host.len(), MAX_HOSTNAME_BYTES);
        let v4 = vec![Ipv4Addr::LOCALHOST; MAX_ADDRESSES_PER_FAMILY];
        let v6 = vec![Ipv6Addr::LOCALHOST; MAX_ADDRESSES_PER_FAMILY];
        for with_scheme in [false, true] {
            let req = NativeDnssdEngine::new()
                .handle_message(Some(&build_getaddrinfo_payload(102, &host, with_scheme)), 1)
                .lookup
                .unwrap();
            assert_eq!(req.rname.len(), MAX_RNAME_BYTES);
            let msg = NativeDnssdEngine::build_results_event(&req, &v4, &v6, 2).unwrap();
            assert!(
                msg.len()
                    <= ARRAY_HEADER_BYTES
                        + (2 * MAX_ADDRESSES_PER_FAMILY + 1) * RECORD_BUFFER_BYTES
                        + 256
            );
            let root = XpcDecoder::parse_root(&msg[24..]).unwrap();
            let records = XpcDecoder::dictionary_get(root, b"results").unwrap();
            let count = (2 * MAX_ADDRESSES_PER_FAMILY + usize::from(with_scheme)) as u32;
            assert!(XpcDecoder::array_get(records, count - 1).is_some());
            assert!(XpcDecoder::array_get(records, count).is_none());
        }
    }

    #[test]
    fn oversized_direct_encoder_inputs_rejected_without_allocation() {
        let mut req = NativeDnssdEngine::new()
            .handle_message(Some(&build_getaddrinfo_payload(103, "localhost", false)), 1)
            .lookup
            .unwrap();
        let oversized_v4 = vec![Ipv4Addr::LOCALHOST; MAX_ADDRESSES_PER_FAMILY + 1];
        let oversized_v6 = vec![Ipv6Addr::LOCALHOST; MAX_ADDRESSES_PER_FAMILY + 1];
        assert!(NativeDnssdEngine::build_results_event(&req, &oversized_v4, &[], 2).is_none());
        assert!(NativeDnssdEngine::build_results_event(&req, &[], &oversized_v6, 2).is_none());
        req.rname = "a".repeat(MAX_RNAME_BYTES + 1);
        assert!(NativeDnssdEngine::build_results_event(&req, &[], &[], 2).is_none());
    }

    #[test]
    fn empty_families_encode_negative_records_without_resolver_access() {
        let req = NativeDnssdEngine::new()
            .handle_message(Some(&build_getaddrinfo_payload(104, "localhost", false)), 1)
            .lookup
            .unwrap();
        let msg = NativeDnssdEngine::build_results_event(&req, &[], &[], 2).unwrap();
        let root = XpcDecoder::parse_root(&msg[24..]).unwrap();
        let records = XpcDecoder::dictionary_get(root, b"results").unwrap();
        for (index, rtype) in [K_TYPE_AAAA, K_TYPE_A].into_iter().enumerate() {
            let rec = XpcDecoder::array_get(records, index as u32).unwrap();
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"rtype").and_then(XpcDecoder::uint64),
                Some(rtype)
            );
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"error").and_then(XpcDecoder::int64),
                Some(K_DNS_ERR_NO_SUCH_RECORD)
            );
            assert_eq!(
                XpcDecoder::dictionary_get(rec, b"rdata").and_then(XpcDecoder::data),
                Some(&[][..])
            );
        }
        assert!(XpcDecoder::array_get(records, 2).is_none());
    }

    #[test]
    fn unsupported_command_returns_error() {
        let engine = NativeDnssdEngine::new();
        let mut msg = [0u8; 256];
        let mut b = XpcReplyBuilder::new_simple(&mut msg, 0x1111).unwrap();
        b.put_string(b"command", b"bogus").unwrap();
        let total = b.finish().unwrap();
        let outcome = engine.handle_message(Some(&msg[24..total]), 0x2222);
        assert!(outcome.lookup.is_none());
        let reply = outcome.reply.unwrap();
        let root = XpcDecoder::parse_root(&reply[24..]).unwrap();
        assert_eq!(
            XpcDecoder::dictionary_get(root, b"error").and_then(XpcDecoder::int64),
            Some(-65544)
        );
    }
}
