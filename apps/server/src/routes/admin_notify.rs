// SPDX-License-Identifier: AGPL-3.0-or-later

//! Admin notification helpers for the REST server.
//!
//! Delegates to `kyomi_auth::notifications` (shared service layer) so that
//! both REST routes and Leptos server functions use the same logic.

use crate::state::AppState;

/// Send Slack + email notifications for a new user signup.
///
/// Fire-and-forget — call via `tokio::spawn`.
pub async fn notify_signup(state: &AppState, email: &str, name: &str, user_id: &str) {
    kyomi_auth::notifications::notify_signup(
        &kyomi_auth::notifications::AdminNoticeRoute::from_config(&state.config),
        &kyomi_auth::email_service::EmailService::from_env(),
        email,
        name,
        user_id,
    )
    .await;
}
