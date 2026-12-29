// SPDX-License-Identifier: AGPL-3.0-or-later

//! Request-metadata extraction — client IP and device info.
//!
//! **Canonical.** These two functions used to be reimplemented once per
//! caller (three copies of `extract_device_info`, a fourth copy of
//! `extract_client_ip` in `kyomi-ui`) because the originals lived in
//! `apps/server`, a binary crate that `kyomi-ui` cannot depend on. The
//! copies diverged: the `kyomi-ui` copy dropped the `peer_addr` TCP-peer
//! fallback entirely, silently keying every rate-limit bucket to
//! `"unknown"` in local dev where the proxy header was absent. See KYO-194.
//!
//! Both functions now live here so every caller — REST route handlers in
//! `apps/server` and Leptos server functions in `kyomi-ui` — shares one
//! implementation. Every caller says where the connection came from
//! ([`peer_addr`]), so a server with no reverse proxy still knows its
//! visitors apart.
//!
//! The address source is configured once at startup with `CLIENT_IP_HEADER`
//! and passed to [`extract_client_ip_with_header`] and
//! [`extract_device_info`] by every caller. When no header is
//! configured, the default order is `X-Real-IP`, then the first
//! `X-Forwarded-For` entry, then the connection's address. When one is
//! configured, only that header is read.

use std::net::{IpAddr, SocketAddr};

use axum::extract::ConnectInfo;
use axum::http::{Extensions, HeaderMap, HeaderName};

use crate::token_service::DeviceInfo;

/// The address the request's connection came from, which the server puts in
/// the request's extensions.
pub fn peer_addr(extensions: &Extensions) -> Option<SocketAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0)
}

/// Extract device info (user agent, IP, country) from a request's headers and
/// connection address, using `client_ip_header` as configured by
/// `CLIENT_IP_HEADER` (see [`extract_client_ip_with_header`]).
///
/// Used by login and signup endpoints that need to record device info for
/// sessions. `oauth_client_id` is always `None` here — callers that need to
/// attach an OAuth client id (MCP token issuance) set it on the returned
/// `DeviceInfo` themselves rather than reimplementing extraction.
pub fn extract_device_info(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    client_ip_header: Option<&HeaderName>,
) -> DeviceInfo {
    let user_agent = headers
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    let ip_address = extract_client_ip_with_header(headers, peer_addr, client_ip_header);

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
/// Which headers are trusted is passed in `client_ip_header` from the
/// startup-validated `CLIENT_IP_HEADER`:
///
/// * **Configured header** — when set (for example `CF-Connecting-IP`), only
///   this header is read. It must appear once and hold one valid IPv4/IPv6
///   address after trimming. If it is missing, repeated, or invalid, the
///   connection's address is used; no other header is consulted, because a
///   visitor could set one themselves. The operator must name a header their
///   proxy always overwrites, or a visitor can set it and choose their address.
///
/// * **Default (no header configured)** —
///   1. **`X-Real-IP`** — a reverse proxy can set this from the actual TCP
///      connection source so a client cannot forge it when the proxy
///      overwrites any client-supplied value.
///   2. **`X-Forwarded-For`** (first entry) — a proxy usually appends to an
///      existing value, so a client can inject a fake first entry (e.g.
///      `X-Forwarded-For: 8.8.8.8`); acceptable as a fallback for development
///      without a proxy.
///   3. **Peer address** — the direct TCP socket address. Useful without a
///      reverse proxy; behind one it is the proxy's address.
///
/// All header-sourced values are validated with `IpAddr::parse()` to ensure only valid
/// IPv4/IPv6 addresses are accepted (defense-in-depth against malformed headers).
///
/// Returns `"unknown"` if no valid IP can be determined.
///
/// # Examples
///
/// ```
/// # use axum::http::{HeaderMap, HeaderName};
/// # use kyomi_auth::request_meta::extract_client_ip_with_header;
/// let mut headers = HeaderMap::new();
/// headers.insert("x-real-ip", "1.2.3.4".parse().unwrap());
/// headers.insert("x-forwarded-for", "8.8.8.8, 1.2.3.4".parse().unwrap());
/// // Unset (None) keeps the default order: X-Real-IP wins over XFF.
/// assert_eq!(extract_client_ip_with_header(&headers, None, None), "1.2.3.4");
///
/// // With a header configured, only that header is read.
/// headers.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
/// let cf = HeaderName::from_static("cf-connecting-ip");
/// assert_eq!(
///     extract_client_ip_with_header(&headers, None, Some(&cf)),
///     "203.0.113.7"
/// );
/// ```
pub fn extract_client_ip_with_header(
    headers: &HeaderMap,
    peer_addr: Option<SocketAddr>,
    client_ip_header: Option<&HeaderName>,
) -> String {
    if let Some(name) = client_ip_header {
        // Only the named header is trusted. A repeated header or a comma list
        // is not one address, so fall back to the connection, never another
        // header.
        let mut values = headers.get_all(name).iter();
        if let (Some(value), None) = (values.next(), values.next())
            && let Ok(text) = value.to_str()
            && let Ok(addr) = text.trim().parse::<IpAddr>()
        {
            return addr.to_string();
        }
        return peer_ip_or_unknown(peer_addr);
    }

    extract_client_ip(headers, peer_addr)
}

/// The unset-setting fallback order. Private so no caller outside this module
/// can extract an address without the configured header.
fn extract_client_ip(headers: &HeaderMap, peer_addr: Option<SocketAddr>) -> String {
    // 1. X-Real-IP — trustworthy when the reverse proxy overwrites it from the
    //    TCP peer address.
    if let Some(real_ip) = headers.get("x-real-ip").and_then(|v| v.to_str().ok()) {
        let ip = real_ip.trim();
        if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
            return ip.to_string();
        }
    }

    // 2. X-Forwarded-For — less reliable: a proxy appends but doesn't replace,
    //    so clients can inject fake first entries. Use first entry as fallback.
    if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok())
        && let Some(first_ip) = xff.split(',').next() {
            let ip = first_ip.trim();
            if !ip.is_empty() && ip.parse::<IpAddr>().is_ok() {
                return ip.to_string();
            }
        }

    // 3. TCP peer address — the direct connection.
    peer_ip_or_unknown(peer_addr)
}

fn peer_ip_or_unknown(peer_addr: Option<SocketAddr>) -> String {
    match peer_addr {
        Some(addr) => addr.ip().to_string(),
        None => "unknown".to_string(),
    }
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

    fn cloudflare() -> HeaderName {
        HeaderName::from_static("cf-connecting-ip")
    }

    fn peer_ip(last: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, last)), 12345)
    }

    fn extract_with_configured_header(headers: &HeaderMap, peer: Option<SocketAddr>) -> String {
        extract_client_ip_with_header(headers, peer, Some(&cloudflare()))
    }

    #[test]
    fn configured_header_wins_and_other_headers_are_ignored() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
        headers.insert("x-real-ip", "198.51.100.1".parse().unwrap());
        headers.insert("x-forwarded-for", "198.51.100.2".parse().unwrap());

        assert_eq!(extract_with_configured_header(&headers, None), "203.0.113.7");
    }

    #[test]
    fn configured_header_accepts_ipv6() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", "2001:db8::1".parse().unwrap());

        assert_eq!(extract_with_configured_header(&headers, None), "2001:db8::1");
    }

    #[test]
    fn configured_header_missing_uses_connection_and_never_another_header() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "198.51.100.1".parse().unwrap());
        headers.insert("x-forwarded-for", "198.51.100.2".parse().unwrap());

        assert_eq!(
            extract_with_configured_header(&headers, Some(peer_ip(42))),
            "192.168.1.42"
        );
    }

    #[test]
    fn configured_header_invalid_uses_connection() {
        for value in ["", "  ", "not-an-ip", "203.0.113.7, 203.0.113.8"] {
            let mut headers = HeaderMap::new();
            headers.insert("cf-connecting-ip", value.parse().unwrap());
            headers.insert("x-real-ip", "198.51.100.1".parse().unwrap());
            headers.insert("x-forwarded-for", "198.51.100.2".parse().unwrap());

            assert_eq!(
                extract_with_configured_header(&headers, Some(peer_ip(42))),
                "192.168.1.42",
                "value {value:?} is not one valid address"
            );
        }
    }

    #[test]
    fn configured_header_repeated_uses_connection() {
        let mut headers = HeaderMap::new();
        headers.append("cf-connecting-ip", "203.0.113.7".parse().unwrap());
        headers.append("cf-connecting-ip", "203.0.113.8".parse().unwrap());

        assert_eq!(
            extract_with_configured_header(&headers, Some(peer_ip(42))),
            "192.168.1.42"
        );
    }

    #[test]
    fn configured_header_missing_with_no_connection_returns_unknown() {
        let mut headers = HeaderMap::new();
        headers.insert("x-real-ip", "198.51.100.1".parse().unwrap());

        assert_eq!(extract_with_configured_header(&headers, None), "unknown");
    }

    #[test]
    fn configured_header_applies_to_device_info() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
        headers.insert("user-agent", "test-agent".parse().unwrap());

        let device =
            extract_device_info(&headers, None, Some(&cloudflare()));

        assert_eq!(device.ip_address.as_deref(), Some("203.0.113.7"));
        assert_eq!(device.user_agent.as_deref(), Some("test-agent"));
    }

    #[test]
    fn configured_header_is_ignored_when_no_header_is_configured() {
        let mut headers = HeaderMap::new();
        headers.insert("cf-connecting-ip", "203.0.113.7".parse().unwrap());
        headers.insert("x-real-ip", "198.51.100.1".parse().unwrap());

        assert_eq!(
            extract_client_ip_with_header(&headers, None, None),
            "198.51.100.1"
        );
    }
}
