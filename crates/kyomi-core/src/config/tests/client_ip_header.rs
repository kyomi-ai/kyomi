// SPDX-License-Identifier: AGPL-3.0-or-later

//! `CLIENT_IP_HEADER` parsing and startup validation.

use axum::http::HeaderName;

use super::super::client_ip_header_from;
use super::SRC;

fn parse(value: Option<&str>) -> Option<HeaderName> {
    client_ip_header_from(|key| {
        if key.as_str() != "CLIENT_IP_HEADER" {
            return Err(std::env::VarError::NotPresent);
        }
        match value {
            Some(value) => Ok(value.to_string()),
            None => Err(std::env::VarError::NotPresent),
        }
    })
}

fn startup_error(value: &str) -> String {
    let panic = std::panic::catch_unwind(|| parse(Some(value)))
        .expect_err("an invalid header name must abort startup");
    panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default()
}

#[test]
fn unset_keeps_the_default_header_order() {
    assert_eq!(parse(None), None);
}

#[test]
fn a_valid_header_name_is_read_case_insensitively() {
    assert_eq!(
        parse(Some("CF-Connecting-IP")),
        Some(HeaderName::from_static("cf-connecting-ip"))
    );
    assert_eq!(
        parse(Some("X-Custom-IP")),
        Some(HeaderName::from_static("x-custom-ip"))
    );
}

#[test]
fn an_empty_value_is_invalid_not_unset() {
    for value in ["", "not a header", "bad:header", " CF-Connecting-IP"] {
        let message = startup_error(value);
        assert!(
            message.contains("CLIENT_IP_HEADER"),
            "the startup error must name the variable for {value:?}: {message}"
        );
        assert!(
            message.contains("valid HTTP header name"),
            "the startup error must say why for {value:?}: {message}"
        );
    }
}

#[test]
fn a_non_unicode_value_is_invalid_not_unset() {
    let panic = std::panic::catch_unwind(|| {
        client_ip_header_from(|key| {
            assert_eq!(key.as_str(), "CLIENT_IP_HEADER");
            Err::<String, _>(std::env::VarError::NotUnicode("bad".into()))
        })
    })
    .expect_err("a non-unicode header name must abort startup");
    let message = panic
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default();
    assert!(
        message.contains("CLIENT_IP_HEADER"),
        "the startup error must name the variable: {message}"
    );
    assert!(
        message.contains("valid HTTP header name"),
        "the startup error must say why: {message}"
    );
}

#[test]
fn config_from_env_reads_the_setting_through_the_parser() {
    assert_eq!(
        SRC.matches("client_ip_header: client_ip_header_from(").count(),
        1,
        "Config::from_env must parse CLIENT_IP_HEADER exactly once through \
         client_ip_header_from, so there is one validation rule"
    );
}
