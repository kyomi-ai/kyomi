// SPDX-License-Identifier: AGPL-3.0-or-later

//! `CLIENT_IP_HEADER` is read and validated once at startup, before the server
//! touches the database. An empty or non-text value is not "unset": it is an
//! invalid header name and must refuse to start with a message naming the
//! variable.

use std::process::Command;

fn kyomi_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kyomi"));
    command
        .env_clear()
        .env("DATABASE_URL", "postgres://unused:unused@127.0.0.1:1/unused")
        .env("ENCRYPTION_KEY", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
        .env("JWT_SECRET_KEY", "test-jwt-secret-not-real-0123456789abcdef")
        .env("SELF_HOSTED", "true")
        .env("RUST_LOG", "off");
    command
}

fn kyomi(envs: &[(&str, &str)]) -> std::process::Output {
    let mut command = kyomi_command();
    command.envs(envs.iter().copied());
    command.output().expect("run the kyomi binary")
}

#[test]
fn an_empty_header_name_refuses_startup_and_names_the_variable() {
    let output = kyomi(&[("CLIENT_IP_HEADER", "")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("CLIENT_IP_HEADER"),
        "the startup error must name the setting: {stderr}"
    );
    assert!(
        stderr.contains("valid HTTP header name"),
        "the startup error must say why: {stderr}"
    );
}

#[test]
fn a_malformed_header_name_refuses_startup_and_names_the_variable() {
    for value in ["not a header", "bad:header", " CF-Connecting-IP"] {
        let output = kyomi(&[("CLIENT_IP_HEADER", value)]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{value:?} stderr: {stderr}");
        assert!(
            stderr.contains("CLIENT_IP_HEADER"),
            "{value:?}: the startup error must name the setting: {stderr}"
        );
        assert!(
            stderr.contains("valid HTTP header name"),
            "{value:?}: the startup error must say why: {stderr}"
        );
    }
}

#[cfg(unix)]
#[test]
fn a_non_unicode_header_name_refuses_startup_and_names_the_variable() {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut command = kyomi_command();
    command.env("CLIENT_IP_HEADER", OsString::from_vec(vec![0xff]));
    let output = command.output().expect("run the kyomi binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("CLIENT_IP_HEADER"),
        "the startup error must name the setting: {stderr}"
    );
    assert!(
        stderr.contains("valid HTTP header name"),
        "the startup error must say why: {stderr}"
    );
}

#[test]
fn a_valid_header_name_is_accepted_and_startup_continues() {
    let output = kyomi(&[("CLIENT_IP_HEADER", "CF-Connecting-IP")]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("CLIENT_IP_HEADER"),
        "a valid header name must not be reported as a configuration error: {stderr}"
    );
    assert!(
        stderr.contains("failed to connect to database"),
        "startup must continue past configuration validation: {stderr}"
    );
}
