// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat-side server functions for a local coding agent (KYO-1014, design
//! `ACP_DESKTOP_AGENTS.md` §4.4, §6.5).
//!
//! There is deliberately no `release_local_agent` server function: leaving a
//! chat page never stops its agent. Only Stop, deleting the chat, app quit and
//! Restart stop or replace a process (design §4.7).

use kyomi_types::local_agent::{
    AgentChoices, AgentOptionKind, AgentOptionsView, ChatBackend, CustomAgentInput, LocalAgentCheckResult, LocalAgentSettings,
    PermissionRequestView,
};
#[cfg(feature = "ssr")]
use kyomi_types::local_agent::LocalAgentSettingsUpdate;
use leptos::prelude::*;
#[cfg(feature = "ssr")]
use kyomi_types::Permission;

#[cfg(feature = "ssr")]
use super::{AuthenticatedContext, IntoServerFnErrorCore};

/// The chat backend selection, discovered presets/custom agents and any
/// shell-environment capture error for Settings → AI (design §3.2, §3.3, §7).
///
/// Requires `Permission::ManageAiConfig`. Returns `Ok(None)` in a build with
/// no local-agent host (hosted, Docker, standalone server, and the web app),
/// so the card stays absent there.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_local_agent_settings(
) -> Result<Option<LocalAgentSettings>, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let Some(host) = ac.ctx.local_agents.as_ref() else {
        return Ok(None);
    };
    host.settings().await.into_sfn_core().map(Some)
}

/// Choose which backend answers new chats: Kyomi's own or a preset/custom
/// agent (design §7). Requires `Permission::ManageAiConfig`; unavailable in a
/// build with no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn select_chat_backend(backend: ChatBackend) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let host = super::local_agents_host(&ac.ctx)?;
    let selected = backend.stored().unwrap_or("kyomi").to_string();
    host.update_settings(LocalAgentSettingsUpdate::Select(backend))
        .await
        .into_sfn_core()?;
    tracing::info!(
        user_id = %ac.auth.user_id,
        selected = %selected,
        "Selected chat backend"
    );
    Ok(())
}

/// Add a custom agent (`input.id == None`) or save an edit to one
/// (`input.id == Some(id)`), keeping any masked environment value left
/// unchanged (design §3.1, §3.3, §7). Requires `Permission::ManageAiConfig`;
/// unavailable in a build with no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn save_custom_agent(input: CustomAgentInput) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let host = super::local_agents_host(&ac.ctx)?;
    let agent_id = input.id.clone();
    host.update_settings(LocalAgentSettingsUpdate::SaveCustomAgent(input))
        .await
        .into_sfn_core()?;
    tracing::info!(
        user_id = %ac.auth.user_id,
        agent_id = agent_id.as_deref().unwrap_or("new"),
        "Saved custom local agent"
    );
    Ok(())
}

/// Delete a custom agent (design §3.1, §3.3, §7). If it was selected, new
/// chats return to Kyomi's backend. Requires `Permission::ManageAiConfig`;
/// unavailable in a build with no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn delete_custom_agent(id: String) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let host = super::local_agents_host(&ac.ctx)?;
    host.update_settings(LocalAgentSettingsUpdate::DeleteCustomAgent(id.clone()))
        .await
        .into_sfn_core()?;
    tracing::info!(
        user_id = %ac.auth.user_id,
        agent_id = %id,
        "Deleted custom local agent"
    );
    Ok(())
}

/// Run the guided-setup "Check" for one agent without a chat: resolve, spawn,
/// `initialize`, `session/new` in a scratch directory, then shut the process
/// down and remove the directory. Re-captures the login-shell environment so a
/// freshly installed agent is seen without restarting the app. Requires
/// `Permission::ManageAiConfig`; unavailable in a build with no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn check_local_agent(agent_id: String) -> Result<LocalAgentCheckResult, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let host = super::local_agents_host(&ac.ctx)?;
    let result = host
        .check_agent(&agent_id, true)
        .await
        .into_sfn_core()?;
    tracing::info!(
        user_id = %ac.auth.user_id,
        agent_id = %agent_id,
        passed = result.passed,
        "Checked local agent"
    );
    Ok(result)
}

/// Run an agent-type sign-in method returned by [`check_local_agent`]. Only
/// agent-type methods are accepted; terminal-type methods are shown as a
/// copyable command. Requires `Permission::ManageAiConfig`; unavailable in a
/// build with no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn authenticate_local_agent_check(
    agent_id: String,
    method_id: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    ac.require(Permission::ManageAiConfig, "Workspace admin access required")?;
    let host = super::local_agents_host(&ac.ctx)?;
    host.authenticate_agent(&agent_id, &method_id)
        .await
        .into_sfn_core()?;
    tracing::info!(
        user_id = %ac.auth.user_id,
        agent_id = %agent_id,
        method_id = %method_id,
        "Authenticated local agent from setup check"
    );
    Ok(())
}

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
    let (expected, session_lock) = owned_chat_identity(&ac, &session_id).await?;
    drop(session_lock);
    host.restart(&session_id, &expected).await.into_sfn_core()?;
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
    let (expected, session_lock) = owned_chat_identity(&ac, &session_id).await?;
    drop(session_lock);
    host.authenticate(&session_id, &expected, &method_id)
        .await
        .into_sfn_core()?;
    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        "Authenticated local agent for chat"
    );
    Ok(())
}

/// Answer one pending permission request with one of the agent's own option
/// ids (design §6.4). The option id reaches the agent unchanged; Kyomi adds
/// no other options, defaults, timeouts or remembered answers.
///
/// Only the chat's owner may answer, using the same ownership boundary as
/// `delete_chat_session` (owner and workspace). Unavailable in a build with
/// no local-agent host.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn answer_local_agent_permission(
    session_id: String,
    request_id: String,
    option_id: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    // Keep the session lock across the short host answer so a concurrent
    // delete + reuse of this session id cannot route an old answer to a new
    // chat's request with the same request id.
    let (_expected, _session_lock) = owned_chat_identity(&ac, &session_id).await?;
    host.answer_permission(&session_id, &request_id, &option_id)
        .await
        .into_sfn_core()?;
    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        request_id = %request_id,
        "Answered local agent permission request"
    );
    Ok(())
}

/// List the chat's still-pending permission requests (design §6.4, §4.7), so
/// a request raised while the user was elsewhere, or before a reload, is
/// shown when the chat page mounts.
///
/// Only the chat's owner may list them, using the same ownership boundary as
/// `delete_chat_session`. Unavailable in a build with no local-agent host.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn list_local_agent_permissions(
    session_id: String,
) -> Result<Vec<PermissionRequestView>, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    let (_expected, _session_lock) = owned_chat_identity(&ac, &session_id).await?;
    Ok(host.pending_permissions(&session_id))
}

/// The model and effort of a chat answered by a local agent (design §4.8,
/// §7.1). Opens the agent's session, without a prompt, when the chat has none
/// and either nothing is recorded for it or `start` is set (the user opened the
/// control). `agent_id` and `held` are used only for a chat with no row yet.
///
/// An existing chat may only be read by its owner. Unavailable in a build with
/// no local-agent host.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_local_agent_options(
    session_id: String,
    agent_id: String,
    held: AgentChoices,
    start: bool,
) -> Result<AgentOptionsView, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    let request = agent_options_request(&ac, session_id, agent_id, held).await?;
    host.agent_options(request, start).await.into_sfn_core()
}

/// Set the model or the effort of a chat's local agent. No other option of the
/// agent can be set. A value the agent rejects comes back as the message of the
/// returned view, beside what is actually in use.
#[server(prefix = "/leptos-api", input = server_fn::codec::Json, client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn set_local_agent_option(
    session_id: String,
    agent_id: String,
    held: AgentChoices,
    which: AgentOptionKind,
    value: String,
) -> Result<AgentOptionsView, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let host = super::local_agents_host(&ac.ctx)?;
    let request = agent_options_request(&ac, session_id, agent_id, held).await?;
    host.set_agent_option(request, which, value)
        .await
        .into_sfn_core()
}

/// A chat that exists must be the caller's own; an id with no row is a new chat
/// of theirs. The lock is not held while the agent starts, as for Restart.
#[cfg(feature = "ssr")]
async fn agent_options_request(
    ac: &AuthenticatedContext,
    session_id: String,
    agent_id: String,
    held: AgentChoices,
) -> Result<kyomi_agent::local_agent::AgentOptionsRequest, ServerFnError> {
    let exists = kyomi_auth::chat_service::get_session_identity(ac.db(), &session_id)
        .await
        .into_sfn_core()?
        .is_some();
    if exists {
        let (_expected, _session_lock) = owned_chat_identity(ac, &session_id).await?;
    } else {
        kyomi_auth::chat_service::validate_client_session_id(&session_id).into_sfn_core()?;
    }
    Ok(kyomi_agent::local_agent::AgentOptionsRequest {
        session_id,
        user_id: ac.auth.user_id.clone(),
        workspace_id: ac.ws_id.clone(),
        agent_id,
        held,
    })
}

/// The caller must own one stable session row in their active workspace.
/// Captures its identity under the short-lived per-session lock (so the
/// ownership+identity read is not torn by a concurrent delete/reuse) and
/// returns the lock still held plus the captured identity. Callers awaiting a
/// long host operation (restart/sign-in) drop the lock first and let the host
/// revalidate the identity; short permission calls keep it held and check
/// that no delete/reuse can interleave.
#[cfg(feature = "ssr")]
async fn owned_chat_identity(
    ac: &AuthenticatedContext,
    session_id: &str,
) -> Result<
    (
        kyomi_auth::chat_service::SessionIdentity,
        tokio::sync::OwnedMutexGuard<()>,
    ),
    ServerFnError,
> {
    // Bind to the row the request observed before waiting for the lock, so a
    // request queued behind a delete+reuse cannot act on the new row.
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
    Ok((expected, session_lock))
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
    fn only_the_expected_local_agent_functions_are_registered_and_no_release_function_exists() {
        let paths: Vec<String> = leptos::server_fn::axum::server_fn_paths()
            .map(|(path, _method)| path.to_string())
            .collect();
        assert!(has_registered_path(&paths, "/leptos-api/restart_local_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/authenticate_local_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/answer_local_agent_permission"));
        assert!(has_registered_path(&paths, "/leptos-api/list_local_agent_permissions"));
        assert!(has_registered_path(&paths, "/leptos-api/get_local_agent_settings"));
        assert!(has_registered_path(&paths, "/leptos-api/select_chat_backend"));
        assert!(has_registered_path(&paths, "/leptos-api/save_custom_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/delete_custom_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/check_local_agent"));
        assert!(has_registered_path(&paths, "/leptos-api/authenticate_local_agent_check"));
        assert!(has_registered_path(&paths, "/leptos-api/get_local_agent_options"));
        assert!(has_registered_path(&paths, "/leptos-api/set_local_agent_option"));
        assert!(!has_registered_path(&paths, "/leptos-api/release_local_agent"));
    }

    #[test]
    fn settings_inputs_decode_as_json_not_form_urlencoded() {
        use super::{AuthenticateLocalAgentCheck, CheckLocalAgent, DeleteCustomAgent, SaveCustomAgent, SelectChatBackend};
        use crate::server_fns::test_support::assert_json_input_codec;
        // These inputs carry nested structures (ChatBackend, CustomAgentInput
        // with Vec args and EnvValueInput) that the default PostUrl codec
        // cannot represent faithfully; JSON is their wire contract.
        assert_json_input_codec::<SelectChatBackend>(
            "select_chat_backend takes ChatBackend (a nested enum) as its input",
        );
        assert_json_input_codec::<SaveCustomAgent>(
            "save_custom_agent takes CustomAgentInput (args and env lists) as its input",
        );
        assert_json_input_codec::<DeleteCustomAgent>(
            "delete_custom_agent keeps its JSON input codec consistent with the other settings mutations",
        );
        assert_json_input_codec::<CheckLocalAgent>(
            "check_local_agent takes an agent id",
        );
        assert_json_input_codec::<AuthenticateLocalAgentCheck>(
            "authenticate_local_agent_check takes agent id and method id",
        );
    }
}
