//! KYO-1025: the SSH host-key confirm step's user-facing text.

use super::super::plain_server_fn_message;
use leptos::prelude::ServerFnError;

#[test]
fn a_fetch_error_is_shown_without_the_framework_prefix() {
    let error = ServerFnError::new("SSH connection to bastion.example.com:22 failed: refused");
    assert_eq!(
        plain_server_fn_message(&error),
        "SSH connection to bastion.example.com:22 failed: refused"
    );
}
