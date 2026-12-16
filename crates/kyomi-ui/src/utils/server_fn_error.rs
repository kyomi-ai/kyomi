// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server-function errors as text a user can read.

use leptos::prelude::ServerFnError;

/// A server-function error as plain text for the user: without the
/// "error running server function: " prefix the framework adds.
pub fn plain_server_fn_message(error: &ServerFnError) -> String {
    let message = error.to_string();
    message
        .strip_prefix("error running server function: ")
        .unwrap_or(&message)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_framework_prefix_is_removed() {
        let error = ServerFnError::new("SSH host key not confirmed: fetch it first");
        assert_eq!(
            plain_server_fn_message(&error),
            "SSH host key not confirmed: fetch it first"
        );
    }

    #[test]
    fn a_message_without_the_prefix_is_unchanged() {
        let error = ServerFnError::Args("bad args".into());
        assert_eq!(plain_server_fn_message(&error), error.to_string());
    }
}
