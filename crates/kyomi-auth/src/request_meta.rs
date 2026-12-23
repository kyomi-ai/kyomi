// SPDX-License-Identifier: AGPL-3.0-or-later

//! Request-metadata extraction — client IP and device info.
//!
//! **Canonical.** These two functions used to be reimplemented once per
//! caller (three copies of `extract_device_info`, a fourth copy of
//! `extract_client_ip` in `kyomi-ui`) because the originals lived in
//! `apps/server`, a binary crate that `kyomi-ui` cannot depend on. The
//! copies diverged: the `kyomi-ui` copy dropped the `peer_addr` TCP-peer
//! fallback entirely, silently keying every rate-limit bucket to
//! `"unknown"` in local dev (behind nginx in production, `X-Real-IP` is
//! always set, so this was invisible there). See KYO-194.
//!
//! Both functions now live here so every caller — REST route handlers in
//! `apps/server` and Leptos server functions in `kyomi-ui` — shares one
//! implementation. Every caller says where the connection came from
//! ([`peer_addr`]), so a server with no reverse proxy still knows its
//! visitors apart.

use std::net::{IpAddr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap};

use crate::token_service::DeviceInfo;

/// The address the request's connection came from, which the server puts in
/// the request's extensions.
pub fn peer_addr(extensions: &Extensions) -> Option<SocketAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0)
}

/// Extract device info (user agent, IP, country) from a request's headers and
/// connection address.
///
/// Used by login and signup endpoints that need to record device info for
/// sessions. `oauth_client_id` is always `None` here — callers that need to
/// attach an OAuth client id (MCP token issuance) set it on the returned
/// `DeviceInfo` themselves rather than reimplementing extraction.
pub fn extract_device_info(headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> DeviceInfo {
    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let ip_address = extract_client_ip(headers, peer_addr);

    let country_code = headers
        .get("cf-ipcountry")
        .and_then(|v| v.to_str().ok())
        .filter(|s| *s != "XX")
        .map(|s| s.to_uppercase());

    DeviceInfo {
        user_agent,
        ip_address: Some(ip_address),
        country_code,
        oauth_client_id: None,
    }
}

/// Extract client IP from request headers with optional TCP peer address fallback.
///
/// **Trust model** (behind nginx reverse proxy):
///
/// 1. **`X-Real-IP`** (preferred) — nginx sets this from `$remote_addr`, the actual TCP
///    connection source. It **cannot** be spoofed by the client because nginx overwrites
///    any client-supplied value.
///
/// 2. **`X-Forwarded-For`** (fallback, first entry) — nginx **appends** to any existing
///    value via `$proxy_add_x_forwarded_for`. A client can inject a fake first entry
///    (e.g. `X-Forwarded-For: 8.8.8.8`), so this is less reliable. Acceptable as a
///    fallback for dev environments without nginx.
///
/// 3. **Peer address** — the direct TCP socket address. Only useful in local dev without
///    a reverse proxy (in production, this is always the nginx pod IP).
///
/// All header-sourced values are validated with `IpAddr::parse()` to ensure only valid
/// IPv4/IPv6 addresses are accepted (defense-in-depth against malformed headers).
///
/// Returns `"unknown"` if no valid IP can be determined.
///
/// # Examples
///
/// ```
/// # use axum::http::HeaderMap;
/// # use kyomi_auth::request_meta::extract_client_ip;
/// let mut headers = HeaderMap::new();
/// headers.insert("x-real-ip", "1.2.3.4".parse().unwrap());
/// headers.insert("x-forwarded-for", "8.8.8.8, 1.2.3.4".parse().unwrap());
/// // X-Real-IP wins even though XFF is also present:
/// assert_eq!(extract_client_ip(&headers, None), "1.2.3.4");
/// ```
pub fn extract_client_ip(headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> String {
    // 1. X-Real-IP — trustworthy: set by nginx from TCP peer ($remote_addr).
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let ip = real_ip.trim();
        if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
            return ip.to_string();
        }
    }

    // 2. X-Forwarded-For — less reliable: nginx appends but doesn't replace,
    //    so clients can inject fake first entries. Use first entry as fallback.
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first_ip) = xff.split(',').next() {
            let ip = first_ip.trim();
            if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
                return ip.to_string();
            }
        }

    // 3. TCP peer address — direct connection (local dev without reverse proxy).
    if let Some(addr) = peer_addr {
        return addr.ip().to_string();
    }

    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn prefers_x_real_ip_over_xff() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "10.0.0.1".parse().unwrap());
        headers.insert("x-forwarded-for", "8.8.8.8, 10.0.0.1".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "10.0.0.1");
    }

    #[test]
    fn falls_back_to_xff_when_no_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "1.2.3.4, 5.6.7.8".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "1.2.3.4");
    }

    #[test]
    fn falls_back_to_peer_addr() {
        let headers = HeaderMap::new();
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 12345);

        assert_eq!(extract_client_ip(&headers, Some(peer)), "192.168.1.42");
    }

    #[test]
    fn returns_unknown_when_nothing_available() {
        let headers = HeaderMap::new();
        assert_eq!(extract_client_ip(&headers, None), "unknown");
    }

    #[test]
    fn ignores_empty_x_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "  ".parse().unwrap());
        headers.insert("x-forwarded-for", "1.2.3.4".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "1.2.3.4");
    }

    #[test]
    fn trims_whitespace_from_xff() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", " 1.2.3.4 , 5.6.7.8".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "1.2.3.4");
    }

    #[test]
    fn ignores_empty_xff() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "  ".parse().unwrap());
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), 8080);

        assert_eq!(extract_client_ip(&headers, Some(peer)), "127.0.0.1");
    }

    #[test]
    fn rejects_non_ip_x_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "not-an-ip".parse().unwrap());
        headers.insert("x-forwarded-for", "1.2.3.4".parse().unwrap());

        // Falls through to XFF because X-Real-IP is not a valid IP
        assert_eq!(extract_client_ip(&headers, None), "1.2.3.4");
    }

    #[test]
    fn rejects_non_ip_xff() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", "malicious-string, 1.2.3.4".parse().unwrap());
        let peer = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 8080);

        // First XFF entry is not a valid IP, falls through to peer
        assert_eq!(extract_client_ip(&headers, Some(peer)), "10.0.0.1");
    }

    #[test]
    fn accepts_ipv6_x_real_ip() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "2001:db8::1".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "2001:db8::1");
    }

    #[test]
    fn rejects_all_invalid_returns_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "garbage".parse().unwrap());
        headers.insert("x-forwarded-for", "also-garbage".parse().unwrap());

        assert_eq!(extract_client_ip(&headers, None), "unknown");
    }
}
