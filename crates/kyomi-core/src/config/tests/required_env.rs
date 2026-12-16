// SPDX-License-Identifier: AGPL-3.0-or-later

//! `require_non_empty`: a required variable must be set and non-empty.

use super::super::require_non_empty;

#[test]
fn returns_a_set_value() {
    assert_eq!(require_non_empty("JWT_SECRET_KEY", Some("s3cret".into())), "s3cret");
}

#[test]
#[should_panic(expected = "JWT_SECRET_KEY environment variable is required")]
fn rejects_a_missing_value() {
    require_non_empty("JWT_SECRET_KEY", None);
}

/// jsonwebtoken 12 refuses an empty HMAC secret, so an empty `JWT_SECRET_KEY`
/// would make every login fail at runtime. It must stop the server at boot.
#[test]
#[should_panic(expected = "JWT_SECRET_KEY environment variable must not be empty")]
fn rejects_an_empty_value() {
    require_non_empty("JWT_SECRET_KEY", Some(String::new()));
}
