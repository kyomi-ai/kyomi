// SPDX-License-Identifier: AGPL-3.0-or-later

//! Server functions for the chat system.
//!
//! Provides session CRUD, message retrieval, AI message sending, and
//! collaboration features (sharing, pinning, read status). Each function
//! calls directly into `kyomi_auth::chat_service` — the REST handlers that
//! predated this module were deleted wholesale in the React→Leptos
//! migration (KYO-73, #183).
//!
//! ## Endpoints
//!
//! ### Session CRUD (Task 3.1)
//! - `get_session_messages`  — get messages for a session
//! - `update_session_title`  — rename a session
//! - `delete_chat_session`   — delete a session
//! - `bulk_delete_sessions`  — bulk delete sessions
//! - `search_chat_messages`  — search sessions by title
//!
//! ### Message Sending (Task 3.2)
//! - `send_chat_message`     — send user message + spawn AI agent
//!
//! ### Collaboration (Task 3.3)
//! - `share_session`         — share session with workspace
//! - `unshare_session`       — make session private
//! - `mark_session_read`     — mark session as read
//! - `toggle_message_pin`    — toggle message pin status
//! - `update_message_content` — edit message content
//!
//! ### WebSocket Config (existing)
//! - `get_websocket_config`  — obtain WebSocket auth token

#[cfg(feature = "ssr")]
use kyomi_types::local_agent::ChatBackend;
use kyomi_types::local_agent::AgentChoicesFor;
use leptos::prelude::*;
use serde::{Deserialize, Serialize};

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

/// WebSocket configuration returned to the client for establishing a connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WebSocketConfig {
    pub token: String,
    pub user_id: String,
    pub workspace_id: String,
}

/// A user who created/sent something (session owner or message sender).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionUser {
    pub user_id: String,
    pub display_name: String,
}

/// A chat session in a list/search result.
///
/// Maps from `chat_service::SessionListItem`, with timestamps as RFC 3339 strings.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChatSessionItem {
    pub session_id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub session_type: Option<String>,
    #[serde(default)]
    pub shared: bool,
    pub shared_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub message_count: i64,
    #[serde(default)]
    pub pinned_count: i64,
    #[serde(default)]
    pub unread_count: i64,
    pub created_by: Option<SessionUser>,
    pub slack_channel_id: Option<String>,
    /// The local agent that answers this chat (desktop app only); `None` for
    /// Kyomi's own backend.
    #[serde(default)]
    pub chat_backend: Option<String>,
}

/// A single chat message for display in the UI.
///
/// Maps from `chat_service::MessageItem`. Encrypted content is decrypted by
/// the service layer before reaching this struct.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ChatMessageItem {
    pub message_id: String,
    pub message_type: String,
    pub content: String,
    pub timestamp: String,
    pub pinned: bool,
    /// Lifecycle of the row — one of the `chat_messages.status` CHECK values
    /// (`kyomi_auth::chat_service::MessageStatus::as_str`). The UI keys the
    /// interrupted affordance off `"interrupted"` (KYO-493).
    pub status: String,
    pub sent_by: Option<SessionUser>,
    pub thinking_events: Vec<serde_json::Value>,
    pub token_usage: Option<serde_json::Value>,
    /// Why a local-agent turn failed, read from the message's stored metadata.
    /// Drives the Restart and Sign-in buttons; `None` for every other message.
    #[serde(default)]
    pub local_agent_error: Option<kyomi_types::local_agent::LocalAgentErrorKind>,
}

/// Session metadata returned alongside messages.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionDetail {
    pub title: Option<String>,
    pub shared: bool,
    pub created_by: Option<SessionUser>,
    pub slack_channel_id: Option<String>,
    /// The local agent that answers this chat; `None` for Kyomi's own backend.
    #[serde(default)]
    pub chat_backend: Option<String>,
}

/// Combined response for get_session_messages: messages + session metadata.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionMessagesResponse {
    pub messages: Vec<ChatMessageItem>,
    pub session: SessionDetail,
}

/// Response from sending a chat message.
///
/// The AI response is delivered asynchronously as a complete WebSocket event.
/// This response contains durable run and message identities for tracking.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub session_id: String,
    pub user_message_id: String,
    pub assistant_message_id: String,
    #[serde(default)]
    pub run_id: Option<String>,
    pub status: String,
    pub thinking_events: Vec<serde_json::Value>,
    pub token_usage: Option<serde_json::Value>,
    pub skip_ai: bool,
    /// The backend that answers this chat (`None` for Kyomi's own backend),
    /// so the chat footer can label a newly created local-agent chat at once.
    #[serde(default)]
    pub chat_backend: Option<String>,
}

/// Chart context stored by the MCP chart tool for "Continue in Kyomi" deep-links.
///
/// The MCP chart app stores `{ spec, title, chartMarkdown }` in KV with key
/// `chart:context:<id>`. This struct maps the camelCase JSON fields to Rust.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChartContext {
    pub title: String,
    #[serde(rename = "chartMarkdown")]
    pub chart_markdown: String,
    pub spec: serde_json::Value,
}

// ─────────────────────────────────────────────────────────────────────────────
// MCP Deep-Link: Chart Context
// ─────────────────────────────────────────────────────────────────────────────

/// Fetch a stored chart context for "Continue in Kyomi" deep-links.
///
/// When a user clicks "Continue in Kyomi" in the MCP chart app (Claude.ai),
/// they are directed to `/chat?chart=<id>`. This function retrieves the
/// chart context stored by `kyomi-agent/src/tools/chart.rs::store_chart_context`.
///
/// Returns `None` if the context has expired (TTL) or the ID is invalid.
///
/// Mirrors `GET /api/v1/chart-context/:id` in the REST API.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_chart_context(chart_id: String) -> Result<Option<ChartContext>, ServerFnError> {
    let _auth = super::extract_auth().await?;
    let ctx = super::extract_context()?;

    let kv = ctx
        .kv
        .clone()
        .ok_or_else(|| ServerFnError::new("KV store not available"))?;

    let kv_key = format!("chart:context:{chart_id}");

    match kv.get(&kv_key).await {
        Ok(Some(json_str)) => {
            let chart_ctx: ChartContext = serde_json::from_str(&json_str)
                .map_err(|e| ServerFnError::new(format!("Invalid chart context data: {e}")))?;
            Ok(Some(chart_ctx))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            tracing::warn!(error = %e, key = %kv_key, "Failed to fetch chart context from KV");
            Ok(None)
        }
    }
}

/// Store chart YAML from a dashboard widget so the user can ask about it in chat.
///
/// The "Ask about this chart" button in the dashboard viewer calls this to write
/// the raw ChartML markdown into KV with a fresh UUID key, then navigates to
/// `/chat?chart=<uuid>`. The chat page's existing `get_chart_context` call then
/// finds the entry by UUID and injects it as context — exactly the same path
/// used by MCP "Continue in Kyomi" deep-links.
///
/// Uses a 30-day TTL matching `CHART_CONTEXT_TTL_SECS` in `kyomi-agent`.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn store_chart_context_for_ask(
    chart_markdown: String,
    title: String,
) -> Result<String, ServerFnError> {
    let _auth = super::extract_auth().await?;
    let ctx = super::extract_context()?;

    let kv = ctx
        .kv
        .clone()
        .ok_or_else(|| ServerFnError::new("KV store not available"))?;

    let chart_context_id = uuid::Uuid::new_v4().to_string();

    let context = ChartContext {
        title,
        chart_markdown,
        spec: serde_json::Value::Null,
    };

    let context_json = serde_json::to_string(&context)
        .map_err(|e| ServerFnError::new(format!("Failed to serialize chart context: {e}")))?;

    let kv_key = format!("chart:context:{chart_context_id}");
    // 30-day TTL — same as CHART_CONTEXT_TTL_SECS in kyomi-agent
    kv.set(&kv_key, &context_json, Some(30 * 24 * 60 * 60))
        .await
        // user_message() (KYO-448) — Display would leak the variant tag
        // (kv.set() surfaces a Redis outage as kyomi_core::Error::ServiceUnavailable).
        .map_err(|e| ServerFnError::new(format!("Failed to store chart context: {}", e.user_message())))?;

    Ok(chart_context_id)
}

// ─────────────────────────────────────────────────────────────────────────────
// WebSocket Config (existing)
// ─────────────────────────────────────────────────────────────────────────────

/// Obtain a WebSocket authentication token for the current user.
///
/// Generates a short-lived JWT (15 minutes) signed with the app's JWT secret,
/// matching the token format produced by `GET /api/v1/auth/websocket-token`.
/// The client uses this token to authenticate the WebSocket upgrade request.
///
/// Deliberately allowlisted for the KYO-805 billing gate
/// (`AuthenticatedContext::extract_allow_lapsed`, not `extract`) — KYO-833.
/// `apps/server/src/routes/websocket.rs`'s `ws_handler`/`handle_authenticated_ws`
/// never checks billing status when accepting the upgrade (it only validates
/// the JWT, matches the path user id, and checks `user.active`); the gate on a
/// lapsed workspace is enforced per-message, inside `handle_client_message`,
/// by `refuse_if_billing_gate_blocks` — called once each from
/// `handle_sync_bootstrap` and `handle_sync_delta` against a live DB read, not
/// against anything carried in the token. So a token minted here for a lapsed
/// workspace grants its holder nothing beyond "can open the socket and send
/// messages" — every other REST/server-fn endpoint the client would need to
/// actually read or mutate data still re-checks the workspace's *current*
/// billing state through its own `AuthenticatedContext::extract()` (or
/// doesn't, and is on the small named allowlist for its own KYO-805 reason),
/// independent of how the caller authenticated. Gating this call was the
/// KYO-833 bug: `crate::components::chat::websocket_client`'s `connect()`
/// calls this on every connect *and* reconnect, so a lapsed workspace could
/// never obtain a socket at all — not on first load after lapsing, and not
/// when reconnecting — which cut it off from the one channel
/// (`billing_status_changed`, see `cache::sync_engine`) a tab needs to learn
/// it has been unlocked without a manual reload.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_websocket_config() -> Result<WebSocketConfig, ServerFnError> {
    let ac = AuthenticatedContext::extract_allow_lapsed().await?;

    let mut extra = std::collections::HashMap::new();
    extra.insert("user_id".into(), serde_json::json!(ac.auth.user_id));
    extra.insert("email".into(), serde_json::json!(ac.auth.email));
    extra.insert("name".into(), serde_json::json!(ac.auth.name));
    extra.insert("roles".into(), serde_json::json!(ac.auth.roles));

    // Short-lived token (15 minutes) — matches the standard access-token
    // expiry used elsewhere (see `jwt.access_token_expire_minutes`).
    let token = kyomi_auth::session::create_user_access_token(
        &ac.ctx.db,
        &ac.auth.user_id,
        &ac.ctx.config.jwt_secret,
        15,
        extra,
    )
    .await
    // user_message() (KYO-448) — Display would leak the variant tag
    // (jwt encode failures surface as kyomi_core::Error::Internal).
    .map_err(|e| ServerFnError::new(format!("Failed to create WebSocket token: {}", e.user_message())))?;

    Ok(WebSocketConfig {
        token,
        user_id: ac.auth.user_id.clone(),
        workspace_id: ac.ws_id.clone(),
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 3.1: Session CRUD Server Functions
// ─────────────────────────────────────────────────────────────────────────────

/// Get messages for a chat session, including session metadata.
///
/// Verifies the user has access (owner or shared in workspace) before
/// returning messages. Returns up to 200 messages, oldest first.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_session_messages(
    session_id: String,
) -> Result<SessionMessagesResponse, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    // Permission check: user must own or have shared access.
    let session = kyomi_auth::chat_service::get_session_info(
        ac.db(),
        &ac.auth.user_id,
        &session_id,
        Some(&ac.ws_id),
    )
    .await
    .into_sfn_core()?
    .ok_or_else(|| ServerFnError::new("Session not found or access denied"))?;

    let encryption_key = ac.encryption_key()?;

    let messages = kyomi_auth::chat_service::get_authorized_session_messages(
        ac.db(),
        &encryption_key,
        &session_id,
        &ac.auth.user_id,
        &ac.ws_id,
        200, // limit
    )
    .await
    .into_sfn_core()?;

    Ok(SessionMessagesResponse {
        messages: messages
            .into_iter()
            .map(message_item_to_chat_message_item)
            .collect(),
        session: session_detail_to_session_detail(&session),
    })
}

/// Update a session's title.
///
/// Only the session owner can update the title. Returns an error if the
/// session is not found, access is denied, or the user is not the owner.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn update_session_title(
    session_id: String,
    title: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    // Verify ownership (only owner can update title).
    let session = kyomi_auth::chat_service::get_session_info(
        ac.db(),
        &ac.auth.user_id,
        &session_id,
        Some(&ac.ws_id),
    )
    .await
    .into_sfn_core()?;

    match session {
        Some(s) if s.user_id == ac.auth.user_id => {}
        Some(_) => {
            return Err(ServerFnError::new(
                "Only the session owner can update the title",
            ));
        }
        None => {
            return Err(ServerFnError::new("Session not found or access denied"));
        }
    }

    let updated =
        kyomi_auth::chat_service::update_session_title(ac.db(), &session_id, &title)
            .await
            .into_sfn_core()?;

    if !updated {
        return Err(ServerFnError::new("Session not found"));
    }

    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        "Updated session title"
    );

    Ok(())
}

/// Delete a chat session and all its messages.
///
/// Only the session owner can delete. Returns an error if the session is
/// not found or the user is not the owner.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn delete_chat_session(session_id: String) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    // Run the delete to completion in a task that owns the release holds: if
    // the HTTP/server-fn future is cancelled or disconnects after the row
    // delete commits, the task still removes the work dir and finishes the
    // release fence instead of dropping the holds mid-way.
    tokio::spawn(async move { delete_chat_session_inner(ac, session_id).await })
        .await
        .map_err(|error| ServerFnError::new(format!("delete chat task failed: {error}")))?
}

#[cfg(feature = "ssr")]
async fn delete_chat_session_inner(
    ac: AuthenticatedContext,
    session_id: String,
) -> Result<(), ServerFnError> {
    let expected = kyomi_auth::chat_service::get_session_identity(ac.db(), &session_id)
        .await
        .into_sfn_core()?
        .ok_or_else(|| ServerFnError::new("Session not found or access denied"))?;
    let _session_lock = crate::server_fns::session_locks::lock(&session_id).await;
    let current = kyomi_auth::chat_service::get_session_identity(ac.db(), &session_id)
        .await
        .into_sfn_core()?;
    if current.as_ref() != Some(&expected) {
        return Err(ServerFnError::new("Session not found or access denied"));
    }

    // Deleting a local-agent chat stops its running turn and agent process
    // before the session row (which release needs to find the run) is gone.
    // Kyomi-backend chats have no agent process and take the unchanged path.
    let local_agent_host = match ac.ctx.local_agents.as_ref() {
        Some(_) if owned_local_agent_chat(&ac, &session_id).await? => ac.ctx.local_agents.clone(),
        _ => None,
    };
    let hold = match &local_agent_host {
        Some(host) => Some(
            host.release(&session_id, &expected)
                .await
                .into_sfn_core()?,
        ),
        None => None,
    };

    let outcome = kyomi_auth::chat_service::delete_session_if_identity(
        ac.db(),
        &ac.auth.user_id,
        &session_id,
        Some(&ac.ws_id),
        &expected,
    )
    .await;
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => return Err(error).into_sfn_core().map(|_: kyomi_auth::chat_service::SessionDeleteOutcome| ()),
    };

    let deleted = match outcome {
        kyomi_auth::chat_service::SessionDeleteOutcome::Deleted => true,
        kyomi_auth::chat_service::SessionDeleteOutcome::NotFound => false,
        kyomi_auth::chat_service::SessionDeleteOutcome::Changed => {
            // The id now belongs to a different row (for example a new chat
            // reusing a deleted id). The held guard rolls its fence back on
            // drop and the new chat is left untouched.
            return Err(ServerFnError::new("Session not found or access denied"));
        }
    };

    // The DB row and sync log are already committed: tell clients before
    // finishing work-dir removal so a cleanup error cannot leave the UI
    // showing an already-deleted chat.
    if deleted {
        tracing::info!(
            session_id = %session_id,
            user_id = %ac.auth.user_id,
            "Deleted chat session"
        );
        if let Some(ws_manager) = &ac.ctx.ws_manager {
            kyomi_auth::websocket::helpers::broadcast_entity_delete(
                ws_manager, kyomi_types::sync::entity_types::CHAT_SESSION,
                &session_id, &ac.ws_id,
            ).await;
        }
    }
    if let (Some(host), Some(hold)) = (&local_agent_host, hold) {
        let result = host.commit_release(hold).await;
        if !deleted {
            if let Err(error) = result {
                tracing::warn!(%error, session_id, "could not remove the work dir of a vanished chat");
            }
        } else {
            result.into_sfn_core()?;
        }
    }
    if !deleted {
        return Err(ServerFnError::new("Session not found or access denied"));
    }
    Ok(())
}

/// Bulk delete multiple sessions at once.
///
/// Validates that the list is non-empty and capped at 100. Only deletes
/// sessions owned by the current user in the current workspace.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn bulk_delete_sessions(session_ids: Vec<String>) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    tokio::spawn(async move { bulk_delete_sessions_inner(ac, session_ids).await })
        .await
        .map_err(|error| ServerFnError::new(format!("bulk delete chat task failed: {error}")))?
}

#[cfg(feature = "ssr")]
async fn bulk_delete_sessions_inner(
    ac: AuthenticatedContext,
    session_ids: Vec<String>,
) -> Result<(), ServerFnError> {
    if session_ids.is_empty() {
        return Err(ServerFnError::new("session_ids cannot be empty"));
    }

    if session_ids.len() > 100 {
        return Err(ServerFnError::new(
            "Cannot delete more than 100 sessions at once",
        ));
    }

    // Bind the request to the rows that exist before waiting for the session
    // locks. A row created or replaced while this request waits is a different
    // identity and is excluded from the delete below.
    let expected = kyomi_auth::chat_service::get_session_identities(ac.db(), &session_ids)
        .await
        .into_sfn_core()?;
    let _session_locks = crate::server_fns::session_locks::lock_many(&session_ids).await;
    let current = kyomi_auth::chat_service::get_session_identities(ac.db(), &session_ids)
        .await
        .into_sfn_core()?;
    let stable_ids: Vec<String> = session_ids
        .iter()
        .filter(|session_id| match (expected.get(*session_id), current.get(*session_id)) {
            (Some(expected_identity), Some(current_identity)) => {
                expected_identity == current_identity
            }
            _ => false,
        })
        .cloned()
        .collect();

    // Stop every owned local-agent chat before deleting (release needs the
    // run row). Kyomi-backend chats and other users' chats are left alone.
    let local_agent_sessions: Vec<(String, kyomi_auth::chat_service::SessionIdentity)> =
        if ac.ctx.local_agents.is_some() && !stable_ids.is_empty() {
            kyomi_auth::chat_service::owned_chat_backends(
                ac.db(),
                &ac.auth.user_id,
                &ac.ws_id,
                &stable_ids,
            )
            .await
            .into_sfn_core()?
            .into_iter()
            .filter_map(|(session_id, backend)| {
                if !matches!(
                    ChatBackend::from_stored(backend.as_deref()),
                    ChatBackend::LocalAgent(_)
                ) {
                    return None;
                }
                expected.get(&session_id).cloned().map(|identity| (session_id, identity))
            })
            .collect()
        } else {
            Vec::new()
        };
    let mut local_agent_holds = Vec::new();
    if let Some(host) = &ac.ctx.local_agents {
        for (id, identity) in &local_agent_sessions {
            let hold = host.release(id, identity).await.into_sfn_core()?;
            local_agent_holds.push((id.clone(), hold));
        }
    }

    let identities: Vec<kyomi_auth::chat_service::SessionIdentity> = stable_ids
        .iter()
        .filter_map(|id| expected.get(id).cloned())
        .collect();
    let outcome_result = if identities.is_empty() {
        Ok(kyomi_auth::chat_service::BulkDeleteOutcome::default())
    } else {
        kyomi_auth::chat_service::bulk_delete_sessions_if_identities(
            ac.db(),
            &ac.auth.user_id,
            &ac.ws_id,
            &identities,
        )
        .await
    };
    let outcome = match outcome_result {
        Ok(outcome) => outcome,
        Err(error) => {
            // Dropping the holds rolls back this request's release fence.
            drop(local_agent_holds);
            return Err(error)
                .into_sfn_core()
                .map(|_: kyomi_auth::chat_service::BulkDeleteOutcome| ());
        }
    };
    let deleted_count = outcome.deleted_ids.len() as i64;
    let deleted_ids = outcome.deleted_ids;
    let changed: std::collections::HashSet<String> = outcome.changed_ids.into_iter().collect();
    let host_for_commit = ac.ctx.local_agents.clone();

    // The rows and sync log are already committed: notify clients before the
    // work-dir cleanup result is awaited, so a cleanup failure cannot leave
    // the UI showing already-deleted chats.
    tracing::info!(
        deleted_count = deleted_count,
        user_id = %ac.auth.user_id,
        "Bulk deleted chat sessions"
    );
    if let Some(ws_manager) = &ac.ctx.ws_manager {
        for id in &deleted_ids {
            kyomi_auth::websocket::helpers::broadcast_entity_delete(
                ws_manager, kyomi_types::sync::entity_types::CHAT_SESSION,
                id, &ac.ws_id,
            ).await;
        }
    }

    // Finish work-dir removal for every released local-agent row this call
    // deleted (or whose old row is gone). A row whose id now belongs to a new
    // chat is rolled back instead, leaving the new chat alone. The commit loop
    // runs in a detached task that owns all holds, so cancelling this request
    // cannot drop uncommitted holds after the rows were deleted.
    let commit_task = tokio::spawn(async move {
        let mut first_error = None;
        for (id, hold) in local_agent_holds {
            if changed.contains(&id) {
                drop(hold);
                continue;
            }
            if let Some(host) = &host_for_commit
                && let Err(error) = host.commit_release(hold).await
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error
    });
    match commit_task.await {
        Ok(Some(error)) => Err(error).into_sfn_core().map(|_: ()| ()),
        Ok(None) => Ok(()),
        Err(error) => Err(ServerFnError::new(format!(
            "bulk delete cleanup task failed: {error}"
        ))),
    }
}

/// Search chat sessions by title.
///
/// Returns sessions (owned + shared) whose title matches the query (ILIKE).
/// Returns an empty list when the query is empty.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn search_chat_messages(query: String) -> Result<Vec<ChatSessionItem>, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    if query.is_empty() {
        return Ok(Vec::new());
    }

    let sessions = kyomi_auth::chat_service::search_sessions(
        ac.db(),
        &ac.auth.user_id,
        &ac.ws_id,
        &query,
        50, // limit (matches default_search_limit)
    )
    .await
    .into_sfn_core()?;

    Ok(sessions
        .into_iter()
        .map(session_list_item_to_chat_session_item)
        .collect())
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 3.2: Message Send Server Function
// ─────────────────────────────────────────────────────────────────────────────

/// Which model a sent message is for.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TurnModels {
    /// The Kyomi backend's model.
    pub model: Option<String>,
    /// A local agent's model and effort: all of a new chat's, or the pick an
    /// existing chat's agent has not answered.
    pub agent_choices: Option<AgentChoicesFor>,
}

/// Send a user message and trigger AI agent execution.
///
/// The service atomically accepts a durable turn. Startup workers discover
/// committed work independently of this request and deliver complete responses.
/// This function supplies authenticated execution context and handles skip_ai.
#[cfg(feature = "ssr")]
struct SendChatMessageInput {
    message: String,
    session_id: String,
    is_new_session: bool,
    current_time_user_tz: Option<String>,
    skip_ai: bool,
    models: Option<TurnModels>,
    client_msg_id: Option<String>,
}

#[cfg(feature = "ssr")]
async fn send_chat_message_inner(
    input: SendChatMessageInput,
    setup_try: bool,
) -> Result<SendMessageResponse, ServerFnError> {
    let SendChatMessageInput {
        message,
        session_id,
        is_new_session,
        current_time_user_tz,
        skip_ai,
        client_msg_id,
        models,
    } = input;
    let TurnModels {
        model,
        agent_choices,
    } = models.unwrap_or_default();

        // lint-allow: server-fn-callouts=cancelled/success/error match arms are mutually exclusive — count inflated by branching, not complexity
        let ac = AuthenticatedContext::extract().await?;

        // 1. Validate message.
        if message.trim().is_empty() {
            return Err(ServerFnError::new("Message content cannot be empty"));
        }
        if message.len() > 100_000 {
            return Err(ServerFnError::new(
                "Message content exceeds maximum length",
            ));
        }

        // A new chat reusing a deleted chat's client-supplied id must not insert
        // while a deletion/restart/sign-in for that id is in flight (and vice versa).
        let _new_chat_lock = if is_new_session {
            Some(crate::server_fns::session_locks::lock(&session_id).await)
        } else {
            None
        };

        // 2. Which backend answers this chat. A chat that already exists keeps the
        // backend it was created with (this also makes a retry of a new-chat request
        // identical to the original). Otherwise a new chat uses the selected backend:
        // Kyomi's own unless the desktop app's host says otherwise.
        let backend = match kyomi_auth::chat_service::get_chat_backend(
            ac.db(),
            &ac.auth.user_id,
            &ac.ws_id,
            &session_id,
        )
        .await
        .into_sfn_core()?
        {
            Some(stored) => stored,
            None if is_new_session => ac
                .ctx
                .local_agents
                .as_ref()
                .map_or(ChatBackend::Kyomi, |host| host.selected_backend()),
            None => ChatBackend::Kyomi,
        };

        // Gate: Kyomi's LLM must be configured for a Kyomi-backend turn. A local
        // agent runs on the user's own subscription, so it does not need one.
        if backend.runs_on_kyomi_llm() && !ac.ctx.config.llm_configured() {
            return Err(ServerFnError::new(
                "No LLM provider configured. Add ANTHROPIC_API_KEY or LLM_API_KEY to your environment.",
            ));
        }

        let encryption_key = ac.encryption_key()?;

        let user_display_name = ac.auth
            .name
            .as_deref()
            .unwrap_or(&ac.auth.email)
            .to_string();

        // This server fn is the web chat surface — the one place
        // `prepare_chat_dispatch` and the agent's `AgentExecutionConfig` (below)
        // must agree on where the message came from (KYO-506): the stored
        // `message_source` column and the live `[source: ...]` annotation
        // `agent.chat()` builds for this turn must be the identical string, or a
        // later turn's reconstructed context (`db_message_to_agent_message`)
        // would silently disagree with what the model actually saw.
        const MESSAGE_SOURCE: &str = "web";

        let mut execution_context = serde_json::json!({
            "model_name": model,
            "workspace_roles": ac.auth.workspace.workspace_roles,
            "user_display_name": user_display_name,
            "setup_try": setup_try,
        });
        // The local agent's model and effort the client sends with the turn: all
        // of a new chat's, or the pick an existing chat's agent has not answered.
        if let Some(sent) = &agent_choices {
            sent.write_into_context(&mut execution_context);
        }

        // 3–5. Find/create session, handle skip_ai, broadcast user message.
        // Callout 1 of 3.
        let outcome = kyomi_auth::chat_service::prepare_chat_dispatch(
            kyomi_auth::chat_service::ChatDispatchParams {
                db: ac.db(),
                encryption_key: &encryption_key,
                ws_manager: ac.ctx.ws_manager.as_ref(),
                user_id: &ac.auth.user_id,
                workspace_id: &ac.ws_id,
                user_display_name: &user_display_name,
                session_id: &session_id,
                is_new_session,
                message: &message,
                current_time_user_tz: current_time_user_tz.as_deref(),
                message_source: Some(MESSAGE_SOURCE),
                skip_ai,
                client_msg_id: client_msg_id.as_deref(),
                owner_instance: &ac.ctx.process_instance,
                execution_context: Some(&execution_context),
                chat_backend: backend.stored(),
            },
        )
        .await
        .into_sfn_core()?;

        // A new local-agent chat may reuse the client-supplied id of a deleted
        // chat whose release fence is terminal. Reopen the id only after dispatch
        // actually created this chat, so a request naming an existing chat (even
        // one deleted between the earlier lookup and the INSERT) never clears the
        // wrong chat's fence and a newly created chat is never left fenced.
        // Reopening waits for any in-flight delete to finish removing the old work
        // directory before clearing the fence.
        if is_new_session
            && !backend.runs_on_kyomi_llm()
            && let Some(host) = ac.ctx.local_agents.as_ref()
        {
            let created = match &outcome {
                kyomi_auth::chat_service::ChatDispatchOutcome::SkippedAi { .. } => true,
                kyomi_auth::chat_service::ChatDispatchOutcome::Ready { duplicate, .. } => !*duplicate,
            };
            if created {
                host.reopen_for_new_chat(&session_id).await;
            }
        }

        // Early return for skip_ai path (service handled storage).
        let (session_id, is_new_session, user_message_id, assistant_message_id, run_id, duplicate) =
            match outcome {
                kyomi_auth::chat_service::ChatDispatchOutcome::SkippedAi {
                    session_id,
                    user_message_id,
                } => {
                    return Ok(SendMessageResponse {
                        session_id,
                        user_message_id,
                        assistant_message_id: String::new(),
                        run_id: None,
                        status: "skipped".to_string(),
                        thinking_events: Vec::new(),
                        token_usage: None,
                        skip_ai: true,
                        chat_backend: backend.stored().map(str::to_owned),
                    });
                }
                kyomi_auth::chat_service::ChatDispatchOutcome::Ready {
                    session_id,
                    is_new_session,
                    user_message_id,
                    assistant_message_id,
                    run_id,
                    duplicate,
                    ..
                } => (session_id, is_new_session, user_message_id, assistant_message_id, run_id, duplicate),
            };

        // The startup worker discovers the committed queue independently of this
        // handler. A successful submission never depends on spawning an execution task.

        // 8. Fire-and-forget title generation for new sessions. The spawned task
        // loads WorkspaceAiConfig (Kyomi or BYOK) and logs a warning on failure;
        // no server-side config guard is needed — gating on
        // `resolve_provider_config` would silently skip titles for BYOK-only
        // deployments that never set server Kyomi keys.
        if should_generate_title(is_new_session, duplicate, &backend)
            && let Some(ref ws_mgr) = ac.ctx.ws_manager
        {
            kyomi_agent::generate_session_title(
                ac.ctx.db.clone(),
                ws_mgr.clone(),
                session_id.clone(),
                ac.auth.user_id.clone(),
                ac.ws_id.clone(),
                message.clone(),
                ac.ctx.config.clone(),
            );
        }

        tracing::info!(
            session_id = %session_id,
            user_message_id = %user_message_id,
            "Dispatched AI processing for chat message"
        );

        // 9. Return immediately with IDs and status.
        Ok(SendMessageResponse {
            session_id,
            user_message_id,
            assistant_message_id,
            run_id: Some(run_id),
            status: "queued".to_string(),
            thinking_events: Vec::new(),
            token_usage: None,
            skip_ai: false,
            chat_backend: backend.stored().map(str::to_owned),
        })
}

#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn send_chat_message(
    message: String,
    session_id: String,
    is_new_session: bool,
    current_time_user_tz: Option<String>,
    skip_ai: bool,
    client_msg_id: Option<String>,
    models: Option<TurnModels>,
) -> Result<SendMessageResponse, ServerFnError> {
    send_chat_message_inner(
        SendChatMessageInput {
            message,
            session_id,
            is_new_session,
            current_time_user_tz,
            skip_ai,
            client_msg_id,
            models,
        },
        false,
    )
    .await
}

/// Send the setup checklist's Try-it starter message. Identical to
/// [`send_chat_message`], except its execution context marks the turn so a
/// completed answer can mark personal setup completed.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn send_setup_try_chat_message(
    message: String,
    session_id: String,
    is_new_session: bool,
    current_time_user_tz: Option<String>,
    skip_ai: bool,
    client_msg_id: Option<String>,
    models: Option<TurnModels>,
) -> Result<SendMessageResponse, ServerFnError> {
    send_chat_message_inner(
        SendChatMessageInput {
            message,
            session_id,
            is_new_session,
            current_time_user_tz,
            skip_ai,
            client_msg_id,
            models,
        },
        true,
    )
    .await
}

// ─────────────────────────────────────────────────────────────────────────────
// Task 3.3: Collaboration Server Functions
// ─────────────────────────────────────────────────────────────────────────────

/// Share a session with the workspace (makes it visible to all members).
///
/// Only the session owner can share. Sets `shared = true` and records
/// `shared_at` timestamp via `chat_service::set_session_shared`, which also
/// persists the visibility transition to `sync_log` so an offline
/// workspace member converges on their next delta sync.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn share_session(session_id: String) -> Result<(), ServerFnError> {
    let auth = extract_auth().await?;
    let ctx = extract_context()?;

    // Load session and verify ownership.
    #[derive(sqlx::FromRow)]
    struct ShareRow {
        user_id: String,
    }
    let row = kyomi_core::db_fetch_optional!(
        &ctx.db,
        ShareRow,
        "SELECT user_id FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .into_sfn_sqlx()?
    .ok_or_else(|| ServerFnError::new("Session not found"))?;

    if row.user_id != auth.user_id {
        return Err(ServerFnError::new(
            "Only the owner can share this conversation",
        ));
    }

    let shared = kyomi_auth::chat_service::set_session_shared(&ctx.db, &session_id, true)
        .await
        .into_sfn_core()?;

    // KYO-270: the ownership SELECT above and this UPDATE are not atomic —
    // the session can be deleted in between (e.g. by its owner in another
    // tab). `set_session_shared` returns `Ok(false)` when the UPDATE
    // matched zero rows; without this check that was indistinguishable
    // from a real share, so we'd log success and broadcast a sync action
    // for a row that no longer exists. Surface the same "not found" error
    // the ownership check above uses, and skip the log/broadcast entirely.
    if !shared {
        return Err(ServerFnError::new("Session not found"));
    }

    tracing::info!(
        session_id = %session_id,
        user_id = %auth.user_id,
        "Session shared"
    );

    if let Some(ws_manager) = &ctx.ws_manager {
        let ws_id = super::workspace_id(&auth)?;
        kyomi_auth::websocket::helpers::broadcast_chat_session_sync(
            &ctx.db, ws_manager, &session_id, ws_id,
            kyomi_types::sync::SyncActionType::Update,
            &auth.user_id,
        ).await;
    }

    Ok(())
}

/// Make a session private (removes workspace-wide visibility).
///
/// Only the session owner can unshare. Blocks unsharing Slack channel
/// conversations (they're visible on the platform). Delegates the
/// `shared` flip and matching `sync_log` write to
/// `chat_service::set_session_shared`.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn unshare_session(session_id: String) -> Result<(), ServerFnError> {
    let auth = extract_auth().await?;
    let ctx = extract_context()?;

    #[derive(sqlx::FromRow)]
    struct UnshareRow {
        user_id: String,
        platform_type: Option<String>,
        platform_thread_key: Option<String>,
    }
    let row = kyomi_core::db_fetch_optional!(
        &ctx.db,
        UnshareRow,
        "SELECT user_id, platform_type, platform_thread_key FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .into_sfn_sqlx()?
    .ok_or_else(|| ServerFnError::new("Session not found"))?;

    if row.user_id != auth.user_id {
        return Err(ServerFnError::new(
            "Only the owner can unshare this conversation",
        ));
    }

    // Block unsharing platform channel/group conversations.
    if let Some(ref platform) = row.platform_type
        && platform == "slack"
    {
        let channel_id = row
            .platform_thread_key
            .as_deref()
            .and_then(|k| k.split(':').next())
            .unwrap_or("");
        if !channel_id.starts_with('D') {
            return Err(ServerFnError::new(
                "Slack channel conversations cannot be unshared because they're \
                 visible to your team in Slack. To have a private conversation, \
                 start a new chat in Kyomi.",
            ));
        }
    }

    let unshared = kyomi_auth::chat_service::set_session_shared(&ctx.db, &session_id, false)
        .await
        .into_sfn_core()?;

    // KYO-270: same race as `share_session` — the ownership SELECT (and the
    // Slack-channel guard above, which reads only from that same row) can
    // both pass and then the session gets deleted before this UPDATE runs.
    // `set_session_shared` returns `Ok(false)` for a zero-row UPDATE; treat
    // it as the existing "not found" error instead of logging success and
    // broadcasting an unshare for a session that's already gone.
    if !unshared {
        return Err(ServerFnError::new("Session not found"));
    }

    tracing::info!(
        session_id = %session_id,
        user_id = %auth.user_id,
        "Session unshared"
    );

    if let Some(ws_manager) = &ctx.ws_manager {
        let ws_id = super::workspace_id(&auth)?;
        kyomi_auth::websocket::helpers::broadcast_chat_session_unshare(
            &ctx.db, ws_manager, &session_id, ws_id, &auth.user_id,
        ).await;
    }

    Ok(())
}

/// Mark a session as read up to the specified message (or the latest message).
///
/// Upserts into `conversation_read_status` to track the user's read position.
/// Used for computing `unread_count` in session listings.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn mark_session_read(
    session_id: String,
    last_message_id: Option<String>,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    // Permission check: user must own or have shared access.
    let session = kyomi_auth::chat_service::get_session_info(
        ac.db(),
        &ac.auth.user_id,
        &session_id,
        Some(&ac.ws_id),
    )
    .await
    .into_sfn_core()?;

    if session.is_none() {
        return Err(ServerFnError::new(
            "Access denied: you do not have permission to mark this conversation as read",
        ));
    }

    // Resolve message_id: use provided ID or fall back to latest message.
    let message_id = if let Some(mid) = last_message_id {
        Some(mid)
    } else {
        #[derive(sqlx::FromRow)]
        struct MsgIdRow {
            message_id: String,
        }
        let latest = kyomi_core::db_fetch_optional!(
            ac.db(),
            MsgIdRow,
            "SELECT message_id FROM chat_messages \
             WHERE session_id = $1 \
             ORDER BY created_at DESC LIMIT 1",
            &session_id
        )
        .into_sfn_sqlx()?;

        latest.map(|r| r.message_id)
    };

    let now = chrono::Utc::now();
    let now_str = now.to_rfc3339();

    kyomi_core::db_execute!(
        ac.db(),
        "INSERT INTO conversation_read_status \
         (session_id, user_id, last_read_at, last_read_message_id) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (session_id, user_id) \
         DO UPDATE SET last_read_at = $3, last_read_message_id = $4",
        &session_id,
        &ac.auth.user_id,
        &now_str,
        message_id.as_deref()
    )
    .into_sfn_sqlx()?;

    tracing::info!(
        session_id = %session_id,
        user_id = %ac.auth.user_id,
        message_id = ?message_id,
        "Marked session as read"
    );

    Ok(())
}

/// Toggle the pinned status of a message.
///
/// Requires access to the session (owner or shared in workspace).
/// Returns `true` if the toggle was successful (message found), `false`
/// otherwise.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn toggle_message_pin(
    session_id: String,
    message_id: String,
) -> Result<bool, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    let success = kyomi_auth::chat_service::toggle_message_pin(
        ac.db(),
        &session_id,
        &message_id,
        &ac.auth.user_id,
        Some(&ac.ws_id),
    )
    .await
    .into_sfn_core()?;

    if success {
        tracing::info!(
            session_id = %session_id,
            message_id = %message_id,
            "Toggled pin status"
        );
    }

    Ok(success)
}

/// Update the content of a message.
///
/// Only the session owner can edit messages. Re-encrypts the content before
/// storing. Thin wrapper around `chat_service::update_message_content_owned`.
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn update_message_content(
    session_id: String,
    message_id: String,
    content: String,
) -> Result<(), ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;

    if content.len() > 100_000 {
        return Err(ServerFnError::new(
            "Message content exceeds maximum length",
        ));
    }

    let encryption_key = ac.encryption_key()?;

    // Verify ownership, verify message membership, re-encrypt, and persist.
    kyomi_auth::chat_service::update_message_content_owned(
        ac.db(),
        &encryption_key,
        &ac.auth.user_id,
        &ac.ws_id,
        &session_id,
        &message_id,
        &content,
    )
    .await
    .into_sfn_core()?;

    tracing::info!(
        session_id = %session_id,
        message_id = %message_id,
        user_id = %ac.auth.user_id,
        "Updated message content"
    );

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Thinking event details (full reasoning text on demand)
// ─────────────────────────────────────────────────────────────────────────────

/// Fetch the full untruncated reasoning text for a thinking event.
///
/// Returns `None` if no full text was stored (the event was short enough to
/// fit within the 200-char display limit).
#[server(prefix = "/leptos-api", client = crate::server_fns::paywall_client::PaywallAwareClient)]
pub async fn get_thinking_event_detail(
    message_id: String,
    event_id: String,
) -> Result<Option<String>, ServerFnError> {
    let ac = AuthenticatedContext::extract().await?;
    let encryption_key = ac.encryption_key()?;

    let text = kyomi_auth::chat_service::get_thinking_event_detail(
        ac.db(),
        &encryption_key,
        &message_id,
        &event_id,
        &ac.auth.user_id,
        &ac.ws_id,
    )
    .await
    .into_sfn_core()?;

    Ok(text)
}

// ─────────────────────────────────────────────────────────────────────────────
// Helpers — delegate to shared extractors in parent module
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "ssr")]
use super::{
    extract_auth, extract_context, AuthenticatedContext, IntoServerFnErrorCore,
    IntoServerFnErrorSqlx,
};

/// Whether the authenticated caller owns a chat whose backend is a local agent.
///
/// Uses the same owner + workspace boundary as `delete_session`, so deleting
/// another user's shared local-agent chat never releases or restarts their
/// agent. Queries fail closed (an error aborts before delete).
#[cfg(feature = "ssr")]
async fn owned_local_agent_chat(
    ac: &AuthenticatedContext,
    session_id: &str,
) -> Result<bool, ServerFnError> {
    let backend = kyomi_auth::chat_service::owned_chat_backend(
        ac.db(),
        &ac.auth.user_id,
        &ac.ws_id,
        session_id,
    )
    .await
    .into_sfn_core()?;
    Ok(matches!(backend, Some(ChatBackend::LocalAgent(_))))
}

/// Convert a `chat_service::SessionListItem` to our `ChatSessionItem`.
#[cfg(feature = "ssr")]
fn session_list_item_to_chat_session_item(
    s: kyomi_auth::chat_service::SessionListItem,
) -> ChatSessionItem {
    // Determine Slack channel ID. The service layer stores `platform_type = "slack"`
    // and `platform_thread_key = "{channel_id}:{thread_ts}"`. The React frontend
    // uses `slack_channel_id` to show the Slack icon — for list items we use a
    // sentinel value since `SessionListItem` doesn't carry `platform_thread_key`.
    // The actual channel ID is only needed for deep-linking, which uses SessionDetail.
    let slack_channel_id = if s.platform_type.as_deref() == Some("slack") {
        // Use platform_type as a truthy marker — the UI only checks Some vs None
        // for showing the Slack badge on list items.
        Some("slack".to_string())
    } else {
        None
    };

    ChatSessionItem {
        session_id: s.session_id,
        title: s.title,
        model: s.model,
        session_type: Some(s.session_type),
        shared: s.shared,
        shared_at: s.shared_at,
        created_at: s.created_at.unwrap_or_default(),
        updated_at: s.updated_at.unwrap_or_default(),
        message_count: s.message_count,
        pinned_count: s.pinned_count,
        unread_count: s.unread_count,
        created_by: s.created_by.map(|cb| SessionUser {
            user_id: cb.user_id,
            display_name: cb.display_name.unwrap_or_default(),
        }),
        slack_channel_id,
        chat_backend: s.chat_backend,
    }
}

/// Whether a just-accepted turn gets a generated chat title: only the first turn of
/// a new chat, and not for a local-agent chat (a title would spend Kyomi's LLM on
/// the user's own agent's chat).
#[cfg(feature = "ssr")]
fn should_generate_title(is_new_session: bool, duplicate: bool, backend: &ChatBackend) -> bool {
    is_new_session && !duplicate && backend.runs_on_kyomi_llm()
}

/// The `local_agent_error` stored in a message's metadata, if any. A value that
/// cannot be read is logged, not shown: the message itself is still displayed.
#[cfg(feature = "ssr")]
fn local_agent_error_from_metadata(
    metadata: &serde_json::Value,
) -> Option<kyomi_types::local_agent::LocalAgentErrorKind> {
    match kyomi_types::local_agent::LocalAgentErrorKind::from_metadata(metadata) {
        Ok(kind) => kind,
        Err(error) => {
            tracing::warn!(%error, "unreadable local_agent_error in message metadata");
            None
        }
    }
}

/// Convert a `chat_service::MessageItem` to our `ChatMessageItem`.
#[cfg(feature = "ssr")]
fn message_item_to_chat_message_item(
    m: kyomi_auth::chat_service::MessageItem,
) -> ChatMessageItem {
    ChatMessageItem {
        message_id: m.message_id,
        message_type: m.message_type,
        content: m.content,
        timestamp: m.timestamp.unwrap_or_default(),
        pinned: m.pinned,
        status: m.status,
        sent_by: m.sent_by.map(|cb| SessionUser {
            user_id: cb.user_id,
            display_name: cb.display_name.unwrap_or_default(),
        }),
        thinking_events: m.thinking_events,
        token_usage: m.token_usage,
        local_agent_error: local_agent_error_from_metadata(&m.metadata),
    }
}

/// Convert a `chat_service::SessionMetadata` to our `SessionDetail`.
#[cfg(feature = "ssr")]
fn session_detail_to_session_detail(
    s: &kyomi_auth::chat_service::SessionMetadata,
) -> SessionDetail {
    SessionDetail {
        title: s.title.clone(),
        shared: s.shared,
        created_by: s.created_by.as_ref().map(|cb| SessionUser {
            user_id: cb.user_id.clone(),
            display_name: cb.display_name.clone().unwrap_or_default(),
        }),
        // Use platform_type as a truthy marker for Slack sessions.
        // SessionDetail doesn't carry platform_thread_key either.
        slack_channel_id: if s.platform_type.as_deref() == Some("slack") {
            Some("slack".to_string())
        } else {
            None
        },
        chat_backend: s.chat_backend.clone(),
    }
}

// KYO-498: end-to-end regression coverage for the new-session live-insert
// path — see the module doc comment for the full context.
#[cfg(all(test, feature = "ssr"))]
mod new_session_live_insert_tests;

#[cfg(all(test, feature = "ssr"))]
mod tests {
    //! `share_session` / `unshare_session` run inside `extract_auth()` /
    //! `extract_context()`, which need a real Leptos/Axum request context
    //! (see `server_fns/analytics.rs`'s `mod tests` for the precedent and
    //! why that can't be faked in a plain unit test). So, following that
    //! same source-assertion technique, this test locks in the specific
    //! regression KYO-270 fixed: both functions called
    //! `chat_service::set_session_shared(...)` and discarded the returned
    //! `bool` — the `UPDATE`'s "did this actually match a row?" signal —
    //! so a session deleted between the ownership check and the `UPDATE`
    //! (rows_affected == 0) still produced a success log and a sync
    //! broadcast for a row that no longer exists. The fix added an early
    //! return on `Ok(false)` *before* both the log and the broadcast; this
    //! test pins that ordering so a regression that re-adds the guard only
    //! after the broadcast (which "fixes" nothing) is caught too.

    const SRC: &str = include_str!("chat.rs");

    /// Returns the source slice from the first occurrence of `start` up to
    /// (but not including) the first occurrence of `end` that follows it.
    fn extract_between<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
        let start_pos = src
            .find(start)
            .unwrap_or_else(|| panic!("marker not found in server_fns/chat.rs: {start:?}"));
        let end_pos = src[start_pos..]
            .find(end)
            .map(|i| start_pos + i)
            .unwrap_or_else(|| {
                panic!("end marker not found after {start:?} in server_fns/chat.rs: {end:?}")
            });
        &src[start_pos..end_pos]
    }

    /// The marker that opens this very `mod tests` block — slicing `SRC` up
    /// to this marker yields only production code, so this test's own
    /// source text (the string literals below) can never accidentally
    /// satisfy its own assertion.
    const MOD_TESTS_MARKER: &str = "#[cfg(all(test, feature = \"ssr\"))]\nmod tests {";

    fn production_src() -> &'static str {
        SRC.split(MOD_TESTS_MARKER)
            .next()
            .expect("MOD_TESTS_MARKER must appear in server_fns/chat.rs")
    }

    /// `share_session` must return the zero-rows "Session not found" error
    /// *before* logging success and broadcasting the sync update — a guard
    /// that exists but runs after either of those has already fired the
    /// bug KYO-270 exists to close.
    #[test]
    fn share_session_zero_rows_guard_precedes_log_and_broadcast() {
        let fn_body = extract_between(
            production_src(),
            "pub async fn share_session(session_id: String) -> Result<(), ServerFnError> {",
            "\n/// Make a session private (removes workspace-wide visibility).",
        );

        let guard_pos = fn_body.find("if !shared {").unwrap_or_else(|| {
            panic!(
                "share_session must check the bool set_session_shared returns and \
                 early-return \"Session not found\" on Ok(false) (KYO-270) — without it, a \
                 session deleted between the ownership check and the UPDATE still gets \
                 logged as shared and broadcast to the workspace as if the row existed"
            )
        });
        let log_pos = fn_body.find("\"Session shared\"").unwrap_or_else(|| {
            panic!("expected the \"Session shared\" success log in share_session's body")
        });
        let broadcast_pos = fn_body
            .find("broadcast_chat_session_sync(")
            .unwrap_or_else(|| {
                panic!("expected a broadcast_chat_session_sync(...) call in share_session's body")
            });

        assert!(
            guard_pos < log_pos,
            "KYO-270: the zero-rows guard (`if !shared`) must precede the \"Session shared\" \
             log, or a session deleted mid-request still gets logged as successfully shared \
             — found guard at byte {guard_pos}, log at byte {log_pos}"
        );
        assert!(
            log_pos < broadcast_pos,
            "KYO-270: the zero-rows guard must precede the sync broadcast — a guard placed \
             after broadcast_chat_session_sync would still push a sync action for a session \
             row that no longer exists, which is the exact defect this ticket closed — found \
             log at byte {log_pos}, broadcast at byte {broadcast_pos}"
        );
    }

    /// `unshare_session` likewise: the zero-rows guard must precede both
    /// the success log and the unshare broadcast, and must not disturb the
    /// pre-existing Slack-channel guard that runs earlier in the function.
    #[test]
    fn unshare_session_zero_rows_guard_precedes_log_and_broadcast() {
        let fn_body = extract_between(
            production_src(),
            "pub async fn unshare_session(session_id: String) -> Result<(), ServerFnError> {",
            "\n/// Mark a session as read up to the specified message",
        );

        let slack_guard_pos = fn_body
            .find("Slack channel conversations cannot be unshared")
            .expect("expected the Slack-channel guard in unshare_session's body");
        let guard_pos = fn_body.find("if !unshared {").unwrap_or_else(|| {
            panic!(
                "unshare_session must check the bool set_session_shared returns and \
                 early-return \"Session not found\" on Ok(false) (KYO-270) — without it, a \
                 session deleted between the ownership check and the UPDATE still gets \
                 logged as unshared and broadcast to the workspace as if the row existed"
            )
        });
        let log_pos = fn_body.find("\"Session unshared\"").unwrap_or_else(|| {
            panic!("expected the \"Session unshared\" success log in unshare_session's body")
        });
        let broadcast_pos = fn_body
            .find("broadcast_chat_session_unshare(")
            .unwrap_or_else(|| {
                panic!(
                    "expected a broadcast_chat_session_unshare(...) call in unshare_session's \
                     body"
                )
            });

        assert!(
            slack_guard_pos < guard_pos,
            "the pre-existing Slack-channel guard must still run before the zero-rows check \
             — found Slack guard at byte {slack_guard_pos}, zero-rows guard at byte {guard_pos}"
        );
        assert!(
            guard_pos < log_pos,
            "KYO-270: the zero-rows guard (`if !unshared`) must precede the \"Session \
             unshared\" log, or a session deleted mid-request still gets logged as \
             successfully unshared — found guard at byte {guard_pos}, log at byte {log_pos}"
        );
        assert!(
            log_pos < broadcast_pos,
            "KYO-270: the zero-rows guard must precede the unshare broadcast — a guard \
             placed after broadcast_chat_session_unshare would still push a sync action for \
             a session row that no longer exists, which is the exact defect this ticket \
             closed — found log at byte {log_pos}, broadcast at byte {broadcast_pos}"
        );
    }
}

#[cfg(all(test, feature = "ssr"))]
mod local_agent_error_tests {
    use super::*;
    use kyomi_types::local_agent::{AuthMethodKind, AuthMethodView, LocalAgentErrorKind};

    fn stored_message(metadata: serde_json::Value) -> kyomi_auth::chat_service::MessageItem {
        kyomi_auth::chat_service::MessageItem {
            message_id: "m-1".into(),
            message_type: "assistant".into(),
            content: "Sign in to Agent A".into(),
            timestamp: None,
            model: None,
            pinned: false,
            metadata,
            status: "error".into(),
            thinking_events: Vec::new(),
            token_usage: None,
            current_time_user_tz: None,
            sent_by_user_id: None,
            sent_by: None,
        }
    }

    #[test]
    fn a_stored_local_agent_error_reaches_the_message_and_round_trips() {
        let kind = LocalAgentErrorKind::AuthRequired {
            methods: vec![AuthMethodView {
                id: "login".into(),
                name: "Log in".into(),
                description: Some("Opens your browser".into()),
                kind: AuthMethodKind::Agent,
            }],
        };
        let metadata = serde_json::json!({
            "component": "local_agent",
            "local_agent_error": serde_json::to_value(&kind).unwrap(),
        });

        let item = message_item_to_chat_message_item(stored_message(metadata));
        assert_eq!(item.local_agent_error, Some(kind));

        let wire = serde_json::to_string(&item).unwrap();
        let back: ChatMessageItem = serde_json::from_str(&wire).unwrap();
        assert_eq!(back, item);
    }

    #[test]
    fn a_message_without_a_stored_error_has_none_and_old_payloads_still_load() {
        let item = message_item_to_chat_message_item(stored_message(serde_json::json!({})));
        assert_eq!(item.local_agent_error, None);

        let mut wire = serde_json::to_value(&item).unwrap();
        wire.as_object_mut().unwrap().remove("local_agent_error");
        let old: ChatMessageItem = serde_json::from_value(wire).unwrap();
        assert_eq!(old.local_agent_error, None);
    }

    #[test]
    fn an_unreadable_stored_error_is_dropped_not_fatal() {
        let item = message_item_to_chat_message_item(stored_message(
            serde_json::json!({"local_agent_error": {"kind": "no_such_kind"}}),
        ));
        assert_eq!(item.local_agent_error, None);
    }

    #[test]
    fn only_the_first_turn_of_a_new_kyomi_chat_gets_a_generated_title() {
        let agent = ChatBackend::LocalAgent("agent-a".into());
        assert!(should_generate_title(true, false, &ChatBackend::Kyomi));
        assert!(!should_generate_title(true, false, &agent), "no title for an agent chat");
        assert!(!should_generate_title(true, true, &ChatBackend::Kyomi), "not on a duplicate submit");
        assert!(!should_generate_title(false, false, &ChatBackend::Kyomi), "not on a later turn");
    }
}
