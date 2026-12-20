// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat-side server functions for a local coding agent (KYO-1014, design
//! `ACP_DESKTOP_AGENTS.md` §4.4, §6.5).
//!
//! There is deliberately no `release_local_agent` server function: leaving a
//! chat page never stops its agent. Only Stop, deleting the chat, app quit and
//! Restart stop or replace a process (design §4.7).

use leptos::prelude::*;

#[cfg(feature = "ssr")]
use super::{AuthenticatedContext, IntoServerFnErrorCore};

/// The chat's local agent stopped unexpectedly. Stop any leftover process for
/// the chat, start a fresh agent process and ACP session, and report success or
/// the start error. The next turn uses the fresh agent.
///
/// Only the chat's owner may restart it, using the same ownership boundary as
/// `delete_chat_session` (owner and workspace). Unavailable in a build with no
/// local-agent host.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn restart_local_agent(session_id: String) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    let _session_lock = lock_owned_chat_session(&ac, &session_id).await?;
    host.restart(&session_id).await.into_sfn_core()?;
    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        "Restarted local agent for chat"
    );
    Ok(())
}

/// Run the agent's own sign-in method for a chat that answered `auth_required`.
///
/// Only the chat's owner may sign it in, using the same ownership boundary as
/// `delete_chat_session` (owner and workspace). Unavailable in a build with no
/// local-agent host.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn authenticate_local_agent(
    session_id: String,
    method_id: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    let _session_lock = lock_owned_chat_session(&ac, &session_id).await?;
    host.authenticate(&session_id, &method_id).await.into_sfn_core()?;
    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        "Authenticated local agent for chat"
    );
    Ok(())
}

/// The caller must own the current session row in their active workspace, and
/// the row must still be the one observed before waiting for its session lock.
/// Mirrors the ownership condition `chat_service::delete_session` applies
/// before deleting.
#[cfg(feature = "ssr")]
async fn lock_owned_chat_session(
    ac: &AuthenticatedContext,
    session_id: &str,
) -> Result<tokio::sync::OwnedMutexGuard<()>, ServerFnError> {
    let expected = kyomi_auth::chat_service::get_session_identity(ac.db(), session_id)
        .await
        .into_sfn_core()?
        .ok_or_else(|| ServerFnError::new("Session not found or access denied"))?;
    let session_lock = crate::server_fns::session_locks::lock(session_id).await;
    let current = kyomi_auth::chat_service::get_session_identity(ac.db(), session_id)
        .await
        .into_sfn_core()?;
    if current.as_ref() != Some(&expected) {
        return Err(ServerFnError::new("Session not found or access denied"));
    }
    let owned = kyomi_auth::chat_service::owned_chat_backend(
        ac.db(),
        &ac.auth.user_id,
        &ac.ws_id,
        session_id,
    )
    .await
    .into_sfn_core()?;
    if owned.is_none() {
        return Err(ServerFnError::new("Session not found or access denied"));
    }
    Ok(session_lock)
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    fn has_registered_path(paths: &[String], prefix: &str) -> bool {
        paths.iter().any(|path| {
            path.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
        })
    }

    #[test]
    fn only_restart_and_authenticate_are_registered_and_no_release_function_exists() {
        let paths: Vec<String> = leptos::server_fn::axum::server_fn_paths()
            .map(|(path, _method)| path.to_string())
            .collect();
        assert!(has_registered_path(&paths, "/leptos-api/restart_local_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/authenticate_local_agent"));
        assert!(!has_registered_path(&paths, "/leptos-api/release_local_agent"));
    }
}
