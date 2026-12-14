// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 CrabIndex contributors

//! Client network context: who is the TCP peer, who is the (possibly proxied) client.
//!
//! Proxy headers (`X-Forwarded-For`, `X-Forwarded-Proto`, and — only when explicitly configured
//! via `clientIpHeader` — `X-Real-IP` or `CF-Connecting-IP`) are trusted only when the TCP peer
//! is loopback or matches `trustedProxies`. Untrusted peers cannot rewrite the client IP.

use axum::http::{header, HeaderMap};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

use crate::waf::domains::normalize_host;
use crate::waf::net::IpNet;

/// Which header from a trusted reverse proxy carries the client IP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClientIpHeader {
    /// Right-most untrusted entry in `X-Forwarded-For` (default; safe behind nginx/Caddy/Traefik).
    #[default]
    Xff,
    /// `X-Real-IP` (falls back to `X-Forwarded-For`).
    XRealIp,
    /// `CF-Connecting-IP` (Cloudflare / `cloudflared`; falls back to `X-Forwarded-For`).
    Cloudflare,
}

impl ClientIpHeader {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "x-real-ip" | "xrealip" | "real-ip" => Self::XRealIp,
            "cloudflare" | "cf-connecting-ip" | "cf" => Self::Cloudflare,
            _ => Self::Xff,
        }
    }
}

/// Trusted reverse-proxy settings evaluated per request.
#[derive(Clone, Debug, Default)]
pub struct ProxyTrust {
    pub trusted_proxies: Vec<IpNet>,
    pub client_ip_header: ClientIpHeader,
}

impl ProxyTrust {
    pub fn from_config(conf: &crab_core::config::AppOptions) -> Self {
        let trusted_proxies = conf
            .trustedProxies
            .iter()
            .filter_map(|s| IpNet::parse(s))
            .collect();
        ProxyTrust {
            trusted_proxies,
            client_ip_header: ClientIpHeader::parse(&conf.clientIpHeader),
        }
    }

    pub fn is_trusted_proxy(&self, peer: Option<IpAddr>) -> bool {
        let Some(ip) = peer.map(unmap) else {
            return false;
        };
        is_loopback(Some(ip)) || self.trusted_proxies.iter().any(|n| n.contains(ip))
    }
}

/// Per-request network facts, stored in request extensions by the capture middleware.
#[derive(Clone, Debug)]
pub struct RequestNetwork {
    /// Original TCP peer address.
    pub peer_ip: Option<IpAddr>,
    /// Resolved client IP after applying trusted proxy headers (equals `peer_ip` if untrusted).
    pub remote_ip: Option<IpAddr>,
    /// Request scheme after applying `X-Forwarded-Proto` (only from a trusted proxy).
    pub scheme: String,
    /// Whether the TCP peer is a trusted reverse proxy.
    pub is_trusted_proxy: bool,
}

impl RequestNetwork {
    /// Build from the TCP peer, request headers and active application configuration.
    pub fn capture(peer: Option<IpAddr>, headers: &HeaderMap) -> Self {
        let conf = crate::conf();
        let trust = ProxyTrust::from_config(&conf);
        Self::capture_with(peer, headers, &trust)
    }

    /// Build from the TCP peer, request headers and explicit proxy trust settings.
    pub fn capture_with(peer: Option<IpAddr>, headers: &HeaderMap, trust: &ProxyTrust) -> Self {
        let mut remote_ip = peer.map(unmap);
        let mut scheme = "http".to_string();
        let trusted = trust.is_trusted_proxy(peer);
        if trusted {
            let xff_ip = header_values(headers, "x-forwarded-for")
                .into_iter()
                .rev()
                .filter_map(|v| parse_ip_lenient(&v).map(unmap))
                .find(|ip| !trust.is_trusted_proxy(Some(*ip)))
                .or_else(|| {
                    header_values(headers, "x-forwarded-for")
                        .into_iter()
                        .rev()
                        .find_map(|v| parse_ip_lenient(&v).map(unmap))
                });
            let resolved = match trust.client_ip_header {
                ClientIpHeader::Cloudflare => {
                    try_parse_header_ip(headers, "cf-connecting-ip").or(xff_ip)
                }
                ClientIpHeader::XRealIp => try_parse_header_ip(headers, "x-real-ip").or(xff_ip),
                ClientIpHeader::Xff => xff_ip,
            };
            if let Some(ip) = resolved {
                remote_ip = Some(ip);
            }
            if let Some(p) = header_values(headers, "x-forwarded-proto").last() {
                if !p.is_empty() {
                    scheme = p.to_ascii_lowercase();
                }
            }
        }
        RequestNetwork {
            peer_ip: peer.map(unmap),
            remote_ip,
            scheme,
            is_trusted_proxy: trusted,
        }
    }

    /// Context without any proxy processing (peer = remote).
    pub fn direct(peer: Option<IpAddr>) -> Self {
        let peer = peer.map(unmap);
        RequestNetwork {
            peer_ip: peer,
            remote_ip: peer,
            scheme: "http".into(),
            is_trusted_proxy: is_loopback(peer),
        }
    }
}

/// Every comma separated value of a (possibly repeated) header, trimmed.
fn header_values(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

/// Accepts `1.2.3.4`, `1.2.3.4:5678`, `::1`, `[::1]:80`.
fn parse_ip_lenient(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if let Ok(ip) = s.parse::<IpAddr>() {
        return Some(ip);
    }
    if let Ok(sa) = s.parse::<SocketAddr>() {
        return Some(sa.ip());
    }
    s.strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .and_then(|x| x.parse::<IpAddr>().ok())
}

fn unmap(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

pub fn is_loopback(ip: Option<IpAddr>) -> bool {
    match ip.map(unmap) {
        None => false,
        Some(IpAddr::V4(v4)) => v4.octets()[0] == 127,
        Some(IpAddr::V6(v6)) => v6 == Ipv6Addr::LOCALHOST,
    }
}

/// Loopback, RFC1918, IPv6 link-local (fe80::/10) and unique-local (fc00::/7).
pub fn is_local_or_private(ip: Option<IpAddr>) -> bool {
    match ip.map(unmap) {
        None => false,
        Some(IpAddr::V4(v4)) => {
            let b = v4.octets();
            b[0] == 127
                || b[0] == 10
                || (b[0] == 172 && (16..=31).contains(&b[1]))
                || (b[0] == 192 && b[1] == 168)
        }
        Some(IpAddr::V6(v6)) => {
            let b = v6.octets();
            v6 == Ipv6Addr::LOCALHOST
                || (b[0] == 0xfe && (b[1] & 0xc0) == 0x80)
                || (b[0] & 0xfe) == 0xfc
        }
    }
}

fn try_parse_header_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    let v = headers.get(name)?.to_str().ok()?;
    if v.trim().is_empty() {
        return None;
    }
    parse_ip_lenient(v.split(',').next()?.trim()).map(unmap)
}

/// Resolved view used by the access evaluator.
#[derive(Clone, Debug)]
#[cfg_attr(not(test), allow(dead_code))]
pub struct ClientNetworkContext {
    pub client_ip: Option<IpAddr>,
    pub peer_ip: Option<IpAddr>,
    pub is_direct_local_client: bool,
    pub is_via_local_peer: bool,
    /// Loopback or configured trusted reverse proxy.
    pub is_same_host_reverse_proxy: bool,
    #[allow(dead_code)]
    pub is_trusted_context: bool,
}

impl ClientNetworkContext {
    pub fn from_request(net: &RequestNetwork, _headers: &HeaderMap) -> Self {
        let client_ip = net.remote_ip;
        let peer_ip = net.peer_ip;
        let is_direct_local_client = is_local_or_private(client_ip);
        let is_via_local_peer = is_local_or_private(peer_ip);
        ClientNetworkContext {
            client_ip,
            peer_ip,
            is_direct_local_client,
            is_via_local_peer,
            is_same_host_reverse_proxy: net.is_trusted_proxy,
            is_trusted_context: is_direct_local_client || is_via_local_peer,
        }
    }
}

/// True when browser fetch-metadata or `Origin` indicates a cross-origin request.
/// Requests without `Sec-Fetch-Site` and `Origin` (curl, cron, CLI) return `false`.
pub fn is_cross_origin_browser_request(headers: &HeaderMap) -> bool {
    if let Some(site) = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
    {
        if site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site") {
            return true;
        }
    }
    if let Some(origin_raw) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let origin_raw = origin_raw.trim();
        if origin_raw.eq_ignore_ascii_case("null") {
            return true;
        }
        let Some(origin_host) = normalize_host(origin_raw) else {
            return true;
        };
        let Some(req_host) = headers
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .and_then(normalize_host)
        else {
            return true;
        };
        if origin_host != req_host {
            return true;
        }
        // Also compare ports when Origin specifies one explicitly or differs from Host.
        if let Ok(u) = url::Url::parse(origin_raw) {
            let origin_port = u.port_or_known_default();
            let host_str = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .trim();
            let host_port = host_port_of(host_str).or_else(|| match u.scheme() {
                "https" => Some(443),
                "http" => Some(80),
                _ => None,
            });
            if origin_port != host_port {
                return true;
            }
        }
    }
    false
}

fn host_port_of(host: &str) -> Option<u16> {
    if let Some(rest) = host.strip_prefix('[') {
        rest.split_once("]:")?.1.parse().ok()
    } else {
        host.rsplit_once(':')?.1.parse().ok()
    }
}

/// Headers that indicate the request was forwarded by a reverse proxy / tunnel.
pub fn has_proxy_client_identity_headers(headers: &HeaderMap) -> bool {
    [
        "cf-connecting-ip",
        "cf-ray",
        "x-forwarded-for",
        "x-real-ip",
        // Traefik/nginx/Caddy often set these even when client IP headers vary.
        "x-forwarded-host",
        "x-forwarded-proto",
        "forwarded",
    ]
    .iter()
    .any(|h| headers.contains_key(*h))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::http::{HeaderName, HeaderValue};

    pub(crate) fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        h
    }

    fn ctx(peer: &str, pairs: &[(&str, &str)]) -> ClientNetworkContext {
        let h = headers(pairs);
        ClientNetworkContext::from_request(&RequestNetwork::direct(Some(peer.parse().unwrap())), &h)
    }

    fn ip(s: &str) -> Option<IpAddr> {
        Some(s.parse().unwrap())
    }

    #[test]
    fn public_peer_ignores_spoofed_cf_connecting_ip() {
        let n = ctx("203.0.113.10", &[("CF-Connecting-IP", "127.0.0.1")]);
        assert_eq!(n.client_ip, ip("203.0.113.10"));
        assert_eq!(n.peer_ip, ip("203.0.113.10"));
        assert!(!n.is_direct_local_client);
        assert!(!n.is_same_host_reverse_proxy);
    }

    #[test]
    fn public_peer_ignores_spoofed_x_real_ip() {
        let n = ctx("203.0.113.10", &[("X-Real-IP", "192.168.1.1")]);
        assert_eq!(n.client_ip, ip("203.0.113.10"));
        assert!(!n.is_direct_local_client);
    }

    #[test]
    fn loopback_peer_ignores_spoofed_cf_connecting_ip_by_default() {
        let h = headers(&[
            ("X-Forwarded-For", "203.0.113.55"),
            ("CF-Connecting-IP", "127.0.0.1"),
        ]);
        let n = RequestNetwork::capture_with(ip("127.0.0.1"), &h, &ProxyTrust::default());
        let c = ClientNetworkContext::from_request(&n, &h);
        assert_eq!(c.client_ip, ip("203.0.113.55"));
        assert!(!c.is_direct_local_client);
    }

    #[test]
    fn cloudflare_mode_trusts_cf_connecting_ip() {
        let h = headers(&[("CF-Connecting-IP", "8.8.8.8")]);
        let trust = ProxyTrust {
            trusted_proxies: vec![],
            client_ip_header: ClientIpHeader::Cloudflare,
        };
        let n = RequestNetwork::capture_with(ip("127.0.0.1"), &h, &trust);
        let c = ClientNetworkContext::from_request(&n, &h);
        assert_eq!(c.client_ip, ip("8.8.8.8"));
        assert_eq!(c.peer_ip, ip("127.0.0.1"));
        assert!(!c.is_direct_local_client);
        assert!(c.is_same_host_reverse_proxy);
    }

    #[test]
    fn configured_docker_trusted_proxy_applies_xff_and_proto() {
        let h = headers(&[
            ("X-Forwarded-For", "198.51.100.42, 172.18.0.2"),
            ("X-Forwarded-Proto", "https"),
        ]);
        let trust = ProxyTrust {
            trusted_proxies: vec![IpNet::parse("172.16.0.0/12").unwrap()],
            client_ip_header: ClientIpHeader::Xff,
        };
        let n = RequestNetwork::capture_with(ip("172.18.0.2"), &h, &trust);
        assert_eq!(n.remote_ip, ip("198.51.100.42"));
        assert_eq!(n.scheme, "https");
        assert!(n.is_trusted_proxy);
    }

    #[test]
    fn cross_origin_browser_detection() {
        assert!(!is_cross_origin_browser_request(&headers(&[])));
        assert!(is_cross_origin_browser_request(&headers(&[(
            "Sec-Fetch-Site",
            "cross-site"
        )])));
        assert!(is_cross_origin_browser_request(&headers(&[(
            "Sec-Fetch-Site",
            "same-site"
        )])));
        assert!(!is_cross_origin_browser_request(&headers(&[(
            "Sec-Fetch-Site",
            "same-origin"
        )])));
        assert!(is_cross_origin_browser_request(&headers(&[
            ("Origin", "https://evil.com"),
            ("Host", "127.0.0.1:9117"),
        ])));
        assert!(is_cross_origin_browser_request(&headers(&[
            ("Origin", "http://127.0.0.1:8080"),
            ("Host", "127.0.0.1:9117"),
        ])));
        assert!(!is_cross_origin_browser_request(&headers(&[
            ("Origin", "http://127.0.0.1:9117"),
            ("Host", "127.0.0.1:9117"),
        ])));
        assert!(is_cross_origin_browser_request(&headers(&[(
            "Origin",
            "null"
        )])));
    }

    #[test]
    fn direct_loopback_without_headers_is_local_client() {
        let n = ctx("127.0.0.1", &[]);
        assert_eq!(n.client_ip, ip("127.0.0.1"));
        assert!(n.is_direct_local_client);
        assert!(n.is_same_host_reverse_proxy);
    }

    #[test]
    fn direct_lan_without_headers_is_local_client() {
        let n = ctx("192.168.1.50", &[]);
        assert_eq!(n.client_ip, ip("192.168.1.50"));
        assert!(n.is_direct_local_client);
        assert!(!n.is_same_host_reverse_proxy);
    }

    #[test]
    fn xff_applied_only_from_loopback_peer() {
        let h = headers(&[
            ("X-Forwarded-For", "10.0.0.1, 8.8.4.4"),
            ("X-Forwarded-Proto", "https"),
        ]);
        let n = RequestNetwork::capture(ip("127.0.0.1"), &h);
        assert_eq!(n.remote_ip, ip("8.8.4.4"));
        assert_eq!(n.scheme, "https");
        let ctx = ClientNetworkContext::from_request(&n, &h);
        assert_eq!(ctx.client_ip, ip("8.8.4.4"));
        assert!(!ctx.is_direct_local_client);

        let n = RequestNetwork::capture(ip("192.168.1.2"), &h);
        assert_eq!(n.remote_ip, ip("192.168.1.2"));
        assert_eq!(n.scheme, "http");
    }

    #[test]
    fn ipv4_mapped_and_v6_ranges() {
        assert!(is_loopback(ip("::ffff:127.0.0.1")));
        assert!(is_local_or_private(ip("::ffff:10.1.2.3")));
        assert!(is_local_or_private(ip("fe80::1")));
        assert!(is_local_or_private(ip("fd00::1")));
        assert!(!is_local_or_private(ip("2001:db8::1")));
        assert!(!is_local_or_private(ip("172.32.0.1")));
        assert!(is_local_or_private(ip("172.31.0.1")));
    }
}
