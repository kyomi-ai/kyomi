// SPDX-License-Identifier: AGPL-3.0-or-later

//! Convenience functions for sending typed WebSocket messages.
//!
//! One function per message type — constructs `WebSocketMessage` with the correct
//! `MessageType` and data payload, then calls `send_to_user` or `broadcast_to_workspace`.
//! User-targeted workspace helpers require `manager.for_workspace(workspace_id)`
//! so their origin survives user-wide local and Redis fan-out. Invitation and
//! removal notices deliberately remain account-scoped.

use kyomi_core::{MessageType, WebSocketMessage};

use super::WebSocketManager;
use super::manager::WorkspaceMessageContext;

// ---------------------------------------------------------------------------
// Chat streaming
// ---------------------------------------------------------------------------

/// Send a chat_stream chunk to a user.
pub async fn send_chat_stream(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    message_id: &str,
    content: &str,
    content_offset: usize,
    context_type: Option<&str>,
) {
    let mut data = serde_json::json!({
        "content": content,
        "content_offset": content_offset,
    });
    if let Some(ct) = context_type {
        data["context_type"] = serde_json::Value::String(ct.to_string());
    }

    let msg = WebSocketMessage::new(MessageType::ChatStream)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(data);

    manager.send_to_user(user_id, msg).await;
}

/// Parameters for [`send_chat_complete`].
pub struct ChatCompleteParams<'a> {
    pub manager: WorkspaceMessageContext<'a>,
    pub user_id: &'a str,
    pub session_id: &'a str,
    pub message_id: &'a str,
    pub full_content: &'a str,
    pub model: &'a str,
    pub usage_stats: Option<serde_json::Value>,
    pub context_type: Option<&'a str>,
    /// Why a local-agent turn failed, so the chat can offer Restart or Sign in.
    pub local_agent_error: Option<&'a kyomi_types::local_agent::LocalAgentErrorKind>,
}

/// Send a chat_complete message when AI response is finished.
pub async fn send_chat_complete(params: ChatCompleteParams<'_>) {
    let ChatCompleteParams {
        manager,
        user_id,
        session_id,
        message_id,
        full_content,
        model,
        usage_stats,
        context_type,
        local_agent_error,
    } = params;

    let mut data = serde_json::json!({
        "full_content": full_content,
        "model": model,
    });
    if let Some(stats) = usage_stats {
        data["usage_stats"] = stats;
    }
    if let Some(ct) = context_type {
        data["context_type"] = serde_json::Value::String(ct.to_string());
    }
    if let Some(kind) = local_agent_error {
        data["local_agent_error"] = serde_json::json!(kind);
    }

    let msg = WebSocketMessage::new(MessageType::ChatComplete)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(data);

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Session events
// ---------------------------------------------------------------------------

/// Send the local-agent permission request/removal for a chat to its user.
pub async fn send_local_agent_permission(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    message_id: Option<&str>,
    permission: &kyomi_types::local_agent::LocalAgentPermissionEvent,
) {
    let data = match serde_json::to_value(permission) {
        Ok(data) => data,
        Err(error) => {
            tracing::warn!(%error, "could not serialize local agent permission event");
            return;
        }
    };
    let mut msg = WebSocketMessage::new(MessageType::LocalAgentPermission)
        .with_session(session_id)
        .with_data(data);
    if let Some(message_id) = message_id {
        msg = msg.with_message_id(message_id);
    }
    manager.send_to_user(user_id, msg).await;
}

/// Send a chat's local-agent model and effort, or a notice, to its user.
pub async fn send_local_agent_options(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    event: &kyomi_types::local_agent::LocalAgentOptionsEvent,
) {
    let data = match serde_json::to_value(event) {
        Ok(data) => data,
        Err(error) => {
            tracing::warn!(%error, "could not serialize local agent options event");
            return;
        }
    };
    let msg = WebSocketMessage::new(MessageType::LocalAgentOptions)
        .with_session(&event.session_id)
        .with_data(data);
    manager.send_to_user(user_id, msg).await;
}

/// Send a session_created notification.
pub async fn send_session_created(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    session_data: serde_json::Value,
) {
    let msg = WebSocketMessage::new(MessageType::SessionCreated)
        .with_session(session_id)
        .with_data(session_data);

    manager.send_to_user(user_id, msg).await;
}

/// Send a title_update notification.
pub async fn send_title_update(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    title: &str,
) {
    let msg = WebSocketMessage::new(MessageType::TitleUpdate)
        .with_session(session_id)
        .with_data(serde_json::json!({"title": title}));

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Agent thinking / token usage
// ---------------------------------------------------------------------------

/// Send an agent_thinking event.
pub async fn send_agent_thinking(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    thinking_event: serde_json::Value,
    message_id: Option<&str>,
) {
    let mut msg = WebSocketMessage::new(MessageType::AgentThinking)
        .with_session(session_id)
        .with_data(thinking_event);
    if let Some(mid) = message_id {
        msg = msg.with_message_id(mid);
    }

    manager.send_to_user(user_id, msg).await;
}

/// Send a token_usage_update.
pub async fn send_token_usage_update(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    token_usage: serde_json::Value,
    message_id: Option<&str>,
) {
    let mut msg = WebSocketMessage::new(MessageType::TokenUsageUpdate)
        .with_session(session_id)
        .with_data(token_usage);
    if let Some(mid) = message_id {
        msg = msg.with_message_id(mid);
    }

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Error
// ---------------------------------------------------------------------------

/// Send an error message to a user.
pub async fn send_error(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: Option<&str>,
    error_message: &str,
    error_code: Option<&str>,
    context_type: Option<&str>,
) {
    let mut data = serde_json::json!({
        "error": error_message,
    });
    if let Some(code) = error_code {
        data["error_code"] = serde_json::Value::String(code.to_string());
    }
    if let Some(ct) = context_type {
        data["context_type"] = serde_json::Value::String(ct.to_string());
    }

    let mut msg = WebSocketMessage::new(MessageType::Error).with_data(data);
    if let Some(sid) = session_id {
        msg = msg.with_session(sid);
    }

    manager.send_to_user(user_id, msg).await;
}

/// Send a request_cancelled event to a user.
pub async fn send_request_cancelled(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    message_id: &str,
    context_type: Option<&str>,
) {
    let mut data = serde_json::json!({});
    if let Some(ct) = context_type {
        data["context_type"] = serde_json::Value::String(ct.to_string());
    }

    let msg = WebSocketMessage::new(MessageType::RequestCancelled)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(data);

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// OAuth
// ---------------------------------------------------------------------------

/// Send an oauth_reconnect_required notification.
pub async fn send_oauth_reconnect_required(
    manager: &WebSocketManager,
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
    state_id: &str,
    service: &str,
    message: &str,
) {
    let msg = WebSocketMessage::new(MessageType::OauthReconnectRequired)
        .with_session(session_id)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
            "state_id": state_id,
            "service": service,
            "message": message,
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Workspace events
// ---------------------------------------------------------------------------

/// Parameters for [`send_workspace_invitation`].
pub struct WorkspaceInvitationParams<'a> {
    pub manager: &'a WebSocketManager,
    pub user_id: &'a str,
    pub invitation_id: &'a str,
    pub workspace_id: &'a str,
    pub workspace_name: &'a str,
    pub invited_by_name: &'a str,
    pub role: &'a str,
    pub message: &'a str,
}

/// Send a workspace_invitation notification to an invitee.
pub async fn send_workspace_invitation(params: WorkspaceInvitationParams<'_>) {
    let WorkspaceInvitationParams {
        manager,
        user_id,
        invitation_id,
        workspace_id,
        workspace_name,
        invited_by_name,
        role,
        message,
    } = params;

    let msg = WebSocketMessage::new(MessageType::WorkspaceInvitation)
        .with_data(serde_json::json!({
            "invitation_id": invitation_id,
            "workspace_id": workspace_id,
            "workspace_name": workspace_name,
            "invited_by_name": invited_by_name,
            "role": role,
            "message": message,
        }));

    manager.send_to_user(user_id, msg).await;
}

/// Send a workspace_removed notification to a removed user.
pub async fn send_workspace_removed(
    manager: &WebSocketManager,
    user_id: &str,
    workspace_id: &str,
    workspace_name: &str,
    message: &str,
) {
    let msg = WebSocketMessage::new(MessageType::WorkspaceRemoved)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
            "workspace_name": workspace_name,
            "message": message,
        }));

    manager.send_to_user(user_id, msg).await;
}

/// Send an ownership_transfer_offered notification.
pub async fn send_ownership_transfer_offered(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    transfer_id: &str,
    workspace_name: &str,
    from_user_email: &str,
) {
    let msg = WebSocketMessage::new(MessageType::OwnershipTransferOffered)
        .with_data(serde_json::json!({
            "transfer_id": transfer_id,
            "workspace_name": workspace_name,
            "from_user_email": from_user_email,
        }));

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Watch alerts
// ---------------------------------------------------------------------------

/// Send a watch_alert notification.
pub async fn send_watch_alert(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    watch_id: &str,
    watch_name: &str,
    execution_id: &str,
    message: &str,
    summary: &str,
) {
    let msg = WebSocketMessage::new(MessageType::WatchAlert)
        .with_data(serde_json::json!({
            "watch_id": watch_id,
            "watch_name": watch_name,
            "execution_id": execution_id,
            "message": message,
            "summary": summary,
        }));

    manager.send_to_user(user_id, msg).await;
}

/// Send a watch_state_update notification.
///
/// Sent at key points during watch execution to update the frontend's watch list
/// in real-time. Status values: `"running"`, `"waiting_batch"`, `"success"`, `"no_alert"`, `"error"`.
pub async fn send_watch_state_update(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    watch_id: &str,
    status: &str,
) {
    let msg = WebSocketMessage::new(MessageType::WatchStateUpdate)
        .with_data(serde_json::json!({
            "watch_id": watch_id,
            "status": status,
        }));

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Credential + catalog status
// ---------------------------------------------------------------------------

/// Send a credential_status_changed notification.
pub async fn send_credential_status_changed(
    manager: &WebSocketManager,
    user_id: &str,
    workspace_id: &str,
    datasource_slug: &str,
    status: &str,
    datasource_type: &str,
) {
    let msg = WebSocketMessage::new(MessageType::CredentialStatusChanged)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
            "datasource_slug": datasource_slug,
            "status": status,
            "datasource_type": datasource_type,
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

/// Broadcast a catalog_status_update to all workspace members.
pub async fn send_catalog_status_update(
    manager: &WebSocketManager,
    workspace_id: &str,
    status: &str,
    progress: Option<f64>,
    datasource_slug: &str,
    datasource_name: &str,
    datasource_type: &str,
) {
    let mut data = serde_json::json!({
        "status": status,
        "datasource_slug": datasource_slug,
        "datasource_name": datasource_name,
        "datasource_type": datasource_type,
    });
    if let Some(p) = progress {
        data["progress"] = serde_json::json!(p);
    }

    let msg = WebSocketMessage::new(MessageType::CatalogStatusUpdate)
        .with_data(data);

    manager.broadcast_to_workspace(workspace_id, msg, None).await;
}

// ---------------------------------------------------------------------------
// AI usage
// ---------------------------------------------------------------------------

/// Send an ai_usage_update notification.
pub async fn send_ai_usage_update(
    manager: &WebSocketManager,
    user_id: &str,
    workspace_id: &str,
) {
    let msg = WebSocketMessage::new(MessageType::AiUsageUpdate)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Shared conversations
// ---------------------------------------------------------------------------

/// Broadcast shared_conversation_activity to workspace members.
pub async fn send_shared_conversation_activity(
    manager: &WebSocketManager,
    workspace_id: &str,
    session_id: &str,
    message_preview: &str,
    sent_by_user: &str,
) {
    let msg = WebSocketMessage::new(MessageType::SharedConversationActivity)
        .with_session(session_id)
        .with_data(serde_json::json!({
            "message_preview": message_preview,
            "sent_by_user": sent_by_user,
        }));

    manager.broadcast_to_workspace(workspace_id, msg, None).await;
}

/// Broadcast a shared_chat_message to workspace members.
#[allow(clippy::too_many_arguments)]
pub async fn send_shared_chat_message(
    manager: &WebSocketManager,
    workspace_id: &str,
    session_id: &str,
    message_id: &str,
    message_type: &str,
    content: &str,
    timestamp: &str,
    sent_by_user: Option<&str>,
    exclude_user_id: Option<&str>,
    client_msg_id: Option<&str>,
) {
    let mut data = serde_json::json!({
        "type": message_type,
        "content": content,
        "timestamp": timestamp,
    });
    if let Some(user) = sent_by_user {
        data["sent_by"] = serde_json::Value::String(user.to_string());
    }
    if let Some(cid) = client_msg_id {
        data["client_msg_id"] = serde_json::Value::String(cid.to_string());
    }

    let msg = WebSocketMessage::new(MessageType::SharedChatMessage)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(data);

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

/// Send a user's own message echo back to themselves.
pub async fn send_user_message_to_self(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    session_id: &str,
    message_id: &str,
    content: &str,
    timestamp: &str,
    user_display_name: &str,
) {
    let msg = WebSocketMessage::new(MessageType::SharedChatMessage)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(serde_json::json!({
            "type": "user",
            "content": content,
            "timestamp": timestamp,
            "sent_by": user_display_name,
        }));

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Broadcast variants (for shared conversation viewers)
// ---------------------------------------------------------------------------

/// Broadcast agent_thinking to workspace members viewing a shared session.
pub async fn broadcast_agent_thinking(
    manager: &WebSocketManager,
    workspace_id: &str,
    session_id: &str,
    thinking_event: serde_json::Value,
    message_id: Option<&str>,
    exclude_user_id: Option<&str>,
) {
    let mut msg = WebSocketMessage::new(MessageType::AgentThinking)
        .with_session(session_id)
        .with_data(thinking_event);
    if let Some(mid) = message_id {
        msg = msg.with_message_id(mid);
    }

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

/// Parameters for [`broadcast_chat_complete`].
pub struct BroadcastChatCompleteParams<'a> {
    pub manager: &'a WebSocketManager,
    pub workspace_id: &'a str,
    pub session_id: &'a str,
    pub message_id: &'a str,
    pub full_content: &'a str,
    pub model: &'a str,
    pub usage_stats: Option<serde_json::Value>,
    pub exclude_user_id: Option<&'a str>,
}

/// Broadcast chat_complete to workspace members viewing a shared session.
pub async fn broadcast_chat_complete(params: BroadcastChatCompleteParams<'_>) {
    let BroadcastChatCompleteParams {
        manager,
        workspace_id,
        session_id,
        message_id,
        full_content,
        model,
        usage_stats,
        exclude_user_id,
    } = params;

    let mut data = serde_json::json!({
        "full_content": full_content,
        "model": model,
    });
    if let Some(stats) = usage_stats {
        data["usage_stats"] = stats;
    }

    let msg = WebSocketMessage::new(MessageType::ChatComplete)
        .with_session(session_id)
        .with_message_id(message_id)
        .with_data(data);

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

/// Broadcast token_usage_update to workspace members viewing a shared session.
pub async fn broadcast_token_usage_update(
    manager: &WebSocketManager,
    workspace_id: &str,
    session_id: &str,
    token_usage: serde_json::Value,
    message_id: Option<&str>,
    exclude_user_id: Option<&str>,
) {
    let mut msg = WebSocketMessage::new(MessageType::TokenUsageUpdate)
        .with_session(session_id)
        .with_data(token_usage);
    if let Some(mid) = message_id {
        msg = msg.with_message_id(mid);
    }

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

// ---------------------------------------------------------------------------
// Dashboard
// ---------------------------------------------------------------------------

/// Send a member_role_changed notification to the affected member.
pub async fn send_member_role_changed(
    manager: &WebSocketManager,
    user_id: &str,
    workspace_id: &str,
    workspace_name: &str,
    new_role: &str,
) {
    let msg = WebSocketMessage::new(MessageType::MemberRoleChanged)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
            "workspace_name": workspace_name,
            "new_role": new_role,
            "message": format!("Your role has been changed to {new_role}"),
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

/// Broadcast a member_joined notification to all workspace members.
pub async fn send_member_joined(
    manager: &WebSocketManager,
    workspace_id: &str,
    user_name: &str,
    role: &str,
) {
    let msg = WebSocketMessage::new(MessageType::MemberJoined)
        .with_data(serde_json::json!({
            "workspace_id": workspace_id,
            "user_name": user_name,
            "role": role,
            "message": format!("{user_name} joined the workspace"),
        }));

    manager.broadcast_to_workspace(workspace_id, msg, None).await;
}

/// Send an ownership_transfer_completed notification to the previous owner.
pub async fn send_ownership_transfer_completed(
    manager: &WebSocketManager,
    user_id: &str,
    transfer_id: &str,
    workspace_id: &str,
    workspace_name: &str,
    new_owner_name: &str,
) {
    let msg = WebSocketMessage::new(MessageType::OwnershipTransferCompleted)
        .with_data(serde_json::json!({
            "transfer_id": transfer_id,
            "workspace_id": workspace_id,
            "workspace_name": workspace_name,
            "new_owner_name": new_owner_name,
            "message": format!("{new_owner_name} accepted ownership of {workspace_name}"),
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

/// Send an ownership_transfer_declined notification to the original owner.
pub async fn send_ownership_transfer_declined(
    manager: &WebSocketManager,
    user_id: &str,
    transfer_id: &str,
    workspace_id: &str,
    workspace_name: &str,
    declined_by_name: &str,
) {
    let msg = WebSocketMessage::new(MessageType::OwnershipTransferDeclined)
        .with_data(serde_json::json!({
            "transfer_id": transfer_id,
            "workspace_id": workspace_id,
            "workspace_name": workspace_name,
            "declined_by_name": declined_by_name,
            "message": format!("{declined_by_name} declined ownership of {workspace_name}"),
        }));

    manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Dashboard CRUD events
// ---------------------------------------------------------------------------

/// Broadcast a dashboard_update to all workspace members (except the author).
pub async fn send_dashboard_update(
    manager: &WebSocketManager,
    workspace_id: &str,
    dashboard_id: &str,
    action: &str,
    changed_by: &str,
    changed_by_name: &str,
    exclude_user_id: Option<&str>,
) {
    let msg = WebSocketMessage::new(MessageType::DashboardUpdate)
        .with_data(serde_json::json!({
            "action": action,
            "dashboard_id": dashboard_id,
            "changed_by": changed_by,
            "changed_by_name": changed_by_name,
        }));

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

// ---------------------------------------------------------------------------
// Datasource CRUD events
// ---------------------------------------------------------------------------

/// Tell every member that the workspace's datasources changed. The message
/// says nothing else: each tab refetches what its own user may see.
pub async fn send_datasource_update(manager: &WebSocketManager, workspace_id: &str) {
    send_change_notice(manager, workspace_id, MessageType::DatasourceUpdate).await;
}

// ---------------------------------------------------------------------------
// MCP connection events
// ---------------------------------------------------------------------------

/// Tell every member that the workspace's MCP connections changed, which can
/// open or close chat for them (KYO-1061).
pub async fn send_mcp_connection_update(manager: &WebSocketManager, workspace_id: &str) {
    send_change_notice(manager, workspace_id, MessageType::McpConnectionUpdate).await;
}

/// A notice with no data. The browser drops a message whose type, workspace,
/// id and data it has seen before, so each notice needs an id of its own.
async fn send_change_notice(
    manager: &WebSocketManager,
    workspace_id: &str,
    message_type: MessageType,
) {
    let msg = WebSocketMessage::new(message_type).with_message_id(uuid::Uuid::new_v4().to_string());
    manager.broadcast_to_workspace(workspace_id, msg, None).await;
}

// ---------------------------------------------------------------------------
// Live sync broadcasts
// ---------------------------------------------------------------------------

/// Broadcast a SyncAction to all connected workspace members.
/// Used for live sync — clients receive these to update their local cache.
pub async fn send_sync_action(
    manager: &WebSocketManager,
    workspace_id: &str,
    sync_action: &kyomi_types::sync::SyncAction,
    exclude_user_id: Option<&str>,
) {
    let msg = WebSocketMessage::new(MessageType::SyncAction)
        .with_data(serde_json::to_value(sync_action).unwrap_or_default());

    manager
        .broadcast_to_workspace(workspace_id, msg, exclude_user_id)
        .await;
}

/// Broadcast a dashboard or knowledge doc mutation to all workspace members.
///
/// Fetches the full entity snapshot from the database and resolves the correct
/// `entity_type` (dashboard vs knowledge) from the stored `doc_type`. For
/// delete actions the row is already gone, so it cannot be re-read from the
/// database — the caller must say what it was via `delete_entity_type`
/// (`entity_types::DASHBOARD` or `entity_types::KNOWLEDGE`). It is ignored on
/// every other action: Insert/Update always resolve `entity_type` from the
/// snapshot's `doc_type`, never from this parameter, so a caller cannot
/// override what the database actually says the row is. A `Delete` call that
/// passes `None` gets no default — see below (KYO-262).
///
/// Routes on visibility: public docs broadcast to the whole workspace,
/// private docs go only to the owner via `manager.send_to_user`. If the
/// visibility read itself fails, this does **not** fall back to either
/// routing (KYO-354) — a mis-routed broadcast would silently drop a public
/// doc's update for every non-owner, which is worse than skipping the
/// broadcast outright. On a failed read it logs and returns without
/// broadcasting; the matching `sync_log` write still lets the client
/// converge on its next delta.
pub async fn broadcast_dashboard_sync(
    db: &kyomi_core::DbPool,
    manager: &WebSocketManager,
    dashboard_id: &str,
    workspace_id: &str,
    action: kyomi_types::sync::SyncActionType,
    user_id: &str,
    delete_entity_type: Option<&str>,
) {
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};

    let (entity_type, data) = if matches!(action, SyncActionType::Delete) {
        // The row is already gone — `entity_type` cannot be resolved from a
        // snapshot the way Insert/Update do below, so the caller must supply
        // it. Defaulting a missing value to `DASHBOARD` here is exactly the
        // KYO-262 bug (a knowledge-doc delete silently routed as a dashboard
        // delete on every client): treat a caller that got this wrong the
        // same way every other unusable-state branch in this function does
        // — log loudly and skip the broadcast, never guess.
        let Some(entity_type) = delete_entity_type else {
            tracing::error!(
                dashboard_id,
                "dashboard sync: Delete broadcast requires delete_entity_type; the row is \
                 already gone so it cannot be resolved from a snapshot; skipping broadcast \
                 rather than defaulting to \"dashboard\" (KYO-262)"
            );
            return;
        };
        (entity_type.to_string(), None)
    } else {
        match crate::dashboard_service::fetch_dashboard_snapshot(db, dashboard_id, user_id).await {
            Ok(Some(snapshot)) => {
                let et = snapshot
                    .get("doc_type")
                    .and_then(|v| v.as_str())
                    .unwrap_or(entity_types::DASHBOARD)
                    .to_string();
                (et, Some(snapshot))
            }
            Ok(None) => {
                tracing::warn!(
                    dashboard_id,
                    "dashboard sync: snapshot unavailable; skipping broadcast"
                );
                return;
            }
            Err(e) => {
                tracing::error!(
                    dashboard_id,
                    error = %e,
                    "dashboard sync: fetch failed; skipping broadcast"
                );
                return;
            }
        }
    };

    let sync_action = SyncAction {
        sync_id: 0,
        entity_type,
        entity_id: dashboard_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action,
        data,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    // Route based on visibility: public docs go to all workspace members;
    // private docs go only to the document owner. A failed read must not be
    // guessed into either route (KYO-354) — skip the broadcast entirely,
    // matching the `fetch_dashboard_snapshot` Err arm above.
    let is_public = match crate::dashboard_service::is_doc_publicly_visible(db, dashboard_id).await
    {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(
                dashboard_id,
                error = %e,
                "dashboard sync: visibility read failed; skipping broadcast"
            );
            return;
        }
    };
    if is_public {
        send_sync_action(manager, workspace_id, &sync_action, None).await;
    } else {
        let msg = WebSocketMessage::new(MessageType::SyncAction)
            .with_data(serde_json::to_value(&sync_action).unwrap_or_default());
        manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
    }
}

/// Broadcast a dashboard/knowledge doc's visibility transition caused by a
/// collection-membership change or a collection's `is_public` flip — not a
/// content edit. `now_public` is the visibility *after* the transition.
///
/// - Going public (`now_public = true`): sends an `Update` with the fresh
///   snapshot to every workspace member **except** the owner, who already
///   has it.
/// - Going private (`now_public = false`): sends a `Delete` to every
///   workspace member **except** the owner (so non-owners evict their
///   cached copy) and a separate `Update` with the fresh snapshot **to**
///   the owner (so they keep it, now correctly scoped as private) —
///   mirrors [`broadcast_chat_session_unshare`].
///
/// Fetches the snapshot with `owner_user_id` as the requesting user, which
/// always satisfies `dashboard_service::visibility_predicate` regardless of
/// collection state (the owner clause is unconditional). If the row is
/// genuinely gone (deleted mid-transition) or the fetch itself fails, no
/// sync action is emitted at all — distinguished in logs via
/// [`dashboard_service::fetch_dashboard_snapshot`]'s `Result` (KYO-245).
/// That's recoverable either way: the caller's matching `sync_log` write
/// (see `collection_service::write_visibility_sync_log`) still lets an
/// offline member converge on their next delta sync. Emitting a
/// non-`Delete` action with `data: None` is not recoverable the same way
/// (KYO-218), so this never does that.
pub async fn broadcast_dashboard_visibility_change(
    db: &kyomi_core::DbPool,
    manager: &WebSocketManager,
    dashboard_id: &str,
    workspace_id: &str,
    owner_user_id: &str,
    now_public: bool,
) {
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};

    let snapshot = match crate::dashboard_service::fetch_dashboard_snapshot(
        db,
        dashboard_id,
        owner_user_id,
    )
    .await
    {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => {
            tracing::warn!(
                dashboard_id,
                now_public,
                "dashboard visibility broadcast: snapshot unavailable; skipping broadcast"
            );
            return;
        }
        Err(e) => {
            tracing::error!(
                dashboard_id,
                now_public,
                error = %e,
                "dashboard visibility broadcast: fetch failed; skipping broadcast"
            );
            return;
        }
    };

    let entity_type = snapshot
        .get("doc_type")
        .and_then(|v| v.as_str())
        .unwrap_or(entity_types::DASHBOARD)
        .to_string();

    if !now_public {
        // Evict from every non-owner's cache immediately.
        let delete_action = SyncAction {
            sync_id: 0,
            entity_type: entity_type.clone(),
            entity_id: dashboard_id.to_string(),
            workspace_id: workspace_id.to_string(),
            action: SyncActionType::Delete,
            data: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        send_sync_action(manager, workspace_id, &delete_action, Some(owner_user_id)).await;
    }

    let update_action = SyncAction {
        sync_id: 0,
        entity_type,
        entity_id: dashboard_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action: SyncActionType::Update,
        data: Some(snapshot),
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    if now_public {
        // Owner already has it — push the newly-visible snapshot to everyone else.
        send_sync_action(manager, workspace_id, &update_action, Some(owner_user_id)).await;
    } else {
        // Owner keeps it, now correctly scoped as private.
        let msg = WebSocketMessage::new(MessageType::SyncAction)
            .with_data(serde_json::to_value(&update_action).unwrap_or_default());
        manager.for_workspace(workspace_id).send_to_user(owner_user_id, msg).await;
    }
}

/// Broadcast a watch mutation to its owner only.
///
/// Fetches the watch from the database and serializes the full model so the
/// client sync engine can deserialize it as `WatchListItem`. For delete
/// actions the snapshot is skipped.
///
/// Watches and their alert history have no sharing model — they are strictly
/// private to their creator — so unlike [`broadcast_dashboard_sync`] there is
/// no public/private branch: this always routes to `owner_user_id` via
/// `send_to_user`, never a workspace-wide broadcast.
pub async fn broadcast_watch_sync(
    db: &kyomi_core::DbPool,
    manager: &WebSocketManager,
    watch_id: &str,
    workspace_id: &str,
    action: kyomi_types::sync::SyncActionType,
    owner_user_id: &str,
) {
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};

    let data = if matches!(action, SyncActionType::Delete) {
        None
    } else {
        match crate::watch_service::get_watch(db, watch_id, workspace_id, owner_user_id).await {
            Ok(Some(watch)) => match serde_json::to_value(&watch) {
                Ok(v) => Some(v),
                Err(e) => {
                    tracing::error!(
                        %watch_id,
                        error = %e,
                        "watch sync: failed to serialize watch; skipping broadcast"
                    );
                    return;
                }
            },
            Ok(None) => {
                tracing::warn!(%watch_id, "watch sync: watch not found; skipping broadcast");
                return;
            }
            Err(e) => {
                tracing::error!(%watch_id, error = %e, "watch sync: fetch failed; skipping broadcast");
                return;
            }
        }
    };

    let sync_action = SyncAction {
        sync_id: 0,
        entity_type: entity_types::WATCH.to_string(),
        entity_id: watch_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action,
        data,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    let msg = WebSocketMessage::new(MessageType::SyncAction)
        .with_data(serde_json::to_value(&sync_action).unwrap_or_default());
    manager.for_workspace(workspace_id).send_to_user(owner_user_id, msg).await;
}

/// Broadcast a chat session mutation to workspace members.
///
/// For shared sessions the sync action is broadcast to all workspace members.
/// For private (unshared) sessions the action is sent only to the session
/// owner, matching the visibility routing used by [`broadcast_dashboard_sync`].
pub async fn broadcast_chat_session_sync(
    db: &kyomi_core::DbPool,
    manager: &WebSocketManager,
    session_id: &str,
    workspace_id: &str,
    action: kyomi_types::sync::SyncActionType,
    user_id: &str,
) {
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};

    let (data, is_shared) = if matches!(action, SyncActionType::Delete) {
        (None, false)
    } else {
        match crate::chat_service::fetch_session_snapshot(db, session_id).await {
            Ok(Some((_ws_id, snapshot))) => {
                let shared = snapshot
                    .get("shared")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                (Some(snapshot), shared)
            }
            Ok(None) => {
                tracing::warn!(
                    session_id,
                    "chat session sync broadcast: snapshot unavailable; skipping broadcast"
                );
                return;
            }
            Err(e) => {
                tracing::error!(
                    session_id,
                    error = %e,
                    "chat session sync broadcast: snapshot fetch failed; skipping broadcast"
                );
                return;
            }
        }
    };

    let sync_action = SyncAction {
        sync_id: 0,
        entity_type: entity_types::CHAT_SESSION.to_string(),
        entity_id: session_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action,
        data,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    if is_shared {
        send_sync_action(manager, workspace_id, &sync_action, None).await;
    } else {
        let msg = WebSocketMessage::new(MessageType::SyncAction)
            .with_data(serde_json::to_value(&sync_action).unwrap_or_default());
        manager.for_workspace(workspace_id).send_to_user(user_id, msg).await;
    }
}

/// Broadcast the unshare (privatization) of a chat session.
///
/// Sends a `Delete` sync action to all workspace members except the owner
/// (so non-owners remove it from their cache) and an `Update` with the
/// latest snapshot to the owner (so they keep it with updated visibility).
pub async fn broadcast_chat_session_unshare(
    db: &kyomi_core::DbPool,
    manager: &WebSocketManager,
    session_id: &str,
    workspace_id: &str,
    owner_user_id: &str,
) {
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};

    let delete_action = SyncAction {
        sync_id: 0,
        entity_type: entity_types::CHAT_SESSION.to_string(),
        entity_id: session_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action: SyncActionType::Delete,
        data: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };

    // Send delete to all except owner so non-owners remove the session.
    send_sync_action(manager, workspace_id, &delete_action, Some(owner_user_id)).await;

    // Send update to owner with latest snapshot so they keep it.
    match crate::chat_service::fetch_session_snapshot(db, session_id).await {
        Ok(Some((_ws, snapshot))) => {
            let update_action = SyncAction {
                sync_id: 0,
                entity_type: entity_types::CHAT_SESSION.to_string(),
                entity_id: session_id.to_string(),
                workspace_id: workspace_id.to_string(),
                action: SyncActionType::Update,
                data: Some(snapshot),
                timestamp: chrono::Utc::now().to_rfc3339(),
            };
            let msg = WebSocketMessage::new(MessageType::SyncAction)
                .with_data(serde_json::to_value(&update_action).unwrap_or_default());
            manager.for_workspace(workspace_id).send_to_user(owner_user_id, msg).await;
        }
        Ok(None) => {
            tracing::warn!(
                session_id,
                "chat session unshare broadcast: snapshot unavailable; skipping owner update"
            );
        }
        Err(e) => {
            tracing::error!(
                session_id,
                error = %e,
                "chat session unshare broadcast: snapshot fetch failed; skipping owner update"
            );
        }
    }
}

/// Broadcast an entity deletion to all workspace members.
///
/// Generic helper for any entity type — no snapshot needed since the entity
/// is already gone from the database.
pub async fn broadcast_entity_delete(
    manager: &WebSocketManager,
    entity_type: &str,
    entity_id: &str,
    workspace_id: &str,
) {
    let sync_action = kyomi_types::sync::SyncAction {
        sync_id: 0,
        entity_type: entity_type.to_string(),
        entity_id: entity_id.to_string(),
        workspace_id: workspace_id.to_string(),
        action: kyomi_types::sync::SyncActionType::Delete,
        data: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
    };
    send_sync_action(manager, workspace_id, &sync_action, None).await;
}

/// Send a dashboard_summary_ready notification.
pub async fn send_dashboard_summary_ready(
    manager: WorkspaceMessageContext<'_>,
    user_id: &str,
    dashboard_id: &str,
    summary: &str,
    content: &str,
) {
    let msg = WebSocketMessage::new(MessageType::DashboardUpdate)
        .with_data(serde_json::json!({
            "dashboard_id": dashboard_id,
            "summary": summary,
            "content": content,
            "context_type": "dashboard_summary_ready",
        }));

    manager.send_to_user(user_id, msg).await;
}

// ---------------------------------------------------------------------------
// Billing (KYO-807)
// ---------------------------------------------------------------------------

/// Broadcast a workspace-scoped `billing_status_changed` event.
///
/// The ONE emitter of this event — every billing-state writer in
/// `crate::subscription_service` and `crate::billing_webhook` calls this
/// (never constructs the message itself) after its `UPDATE` actually changed
/// the row, so a broadcast fires exactly once per real change and never for
/// a no-op write. Carries no status beyond `workspace_id`: the client always
/// refetches `get_sidebar_user`/`get_user_context` on receipt rather than
/// trusting a status embedded in the push, so the database stays the single
/// source of truth (see `crates/kyomi-ui/src/utils/billing_lapse.rs`'s
/// `refetch_billing_state`, the client-side counterpart this event drives).
/// Each broadcast has a distinct message ID so the client does not discard a
/// later state change with the same workspace payload as a duplicate.
///
/// Reaches a currently-lapsed workspace's members too — `connect` is never
/// billing-gated (only `sync_bootstrap`/`sync_delta` are, in
/// `apps/server/src/routes/websocket.rs`'s `refuse_if_billing_gate_blocks`)
/// — which is exactly how a lapsed workspace's open tabs learn they've been
/// unlocked without a reload.
pub async fn broadcast_billing_status_changed(manager: &WebSocketManager, workspace_id: &str) {
    let msg = WebSocketMessage::new(MessageType::BillingStatusChanged)
        .with_message_id(uuid::Uuid::new_v4().to_string())
        .with_data(serde_json::json!({ "workspace_id": workspace_id }));
    manager.broadcast_to_workspace(workspace_id, msg, None).await;
}

// ─── Tests ───────────────────────────────────────────────────────────────────
//
// KYO-329: this module had zero tests despite owning the routing logic that
// decides who is told about a state change and what payload they receive.
// The dangerous failure mode (KYO-218) is a non-`Delete` `SyncAction` with
// `data: None` — that's the wire protocol's Delete signal, so a mistake here
// tells every connected client to evict an entity that's still there.
//
// These are real integration tests against an in-memory SQLite pool (with
// migrations applied) and a real `WebSocketManager` in single-instance mode
// (no Redis) — messages are delivered synchronously into the connection's
// `mpsc::Receiver`, so no sleeps/polling are needed to observe them.
#[cfg(test)]
mod tests {
    use super::*;
    use kyomi_core::DbPool;
    use kyomi_types::sync::{SyncAction, SyncActionType, entity_types};
    use tokio::sync::mpsc;

    use crate::test_support::{seed_membership, seed_user, seed_workspace, sqlite_pool, test_pool};

    // ── Fixture setup ────────────────────────────────────────────────────

    async fn seed_dashboard(
        sq: &sqlx::SqlitePool,
        dashboard_id: &str,
        user_id: &str,
        workspace_id: &str,
        title: &str,
    ) {
        sqlx::query(
            "INSERT INTO dashboards \
             (dashboard_id, user_id, workspace_id, title, content, doc_type) \
             VALUES ($1, $2, $3, $4, '# content', 'dashboard')",
        )
        .bind(dashboard_id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(title)
        .execute(sq)
        .await
        .expect("insert dashboard");
    }

    async fn seed_knowledge_doc(
        sq: &sqlx::SqlitePool,
        dashboard_id: &str,
        user_id: &str,
        workspace_id: &str,
        title: &str,
    ) {
        sqlx::query(
            "INSERT INTO dashboards \
             (dashboard_id, user_id, workspace_id, title, content, doc_type) \
             VALUES ($1, $2, $3, $4, '# content', 'knowledge')",
        )
        .bind(dashboard_id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(title)
        .execute(sq)
        .await
        .expect("insert knowledge doc");
    }

    async fn seed_public_collection(
        sq: &sqlx::SqlitePool,
        collection_id: &str,
        workspace_id: &str,
        created_by: &str,
    ) {
        sqlx::query(
            "INSERT INTO collections (id, workspace_id, name, is_public, created_by) \
             VALUES ($1, $2, $3, 1, $4)",
        )
        .bind(collection_id)
        .bind(workspace_id)
        .bind(format!("Public collection {collection_id}"))
        .bind(created_by)
        .execute(sq)
        .await
        .expect("insert public collection");
    }

    async fn link_dashboard_to_collection(
        sq: &sqlx::SqlitePool,
        collection_id: &str,
        dashboard_id: &str,
    ) {
        sqlx::query(
            "INSERT INTO collection_dashboards (collection_id, dashboard_id) VALUES ($1, $2)",
        )
        .bind(collection_id)
        .bind(dashboard_id)
        .execute(sq)
        .await
        .expect("insert collection_dashboards");
    }

    async fn seed_watch(
        sq: &sqlx::SqlitePool,
        watch_id: &str,
        workspace_id: &str,
        created_by: &str,
        name: &str,
    ) {
        sqlx::query(
            "INSERT INTO watches (watch_id, workspace_id, created_by, name, prompt, schedule) \
             VALUES ($1, $2, $3, $4, 'Check something', '0 9 * * *')",
        )
        .bind(watch_id)
        .bind(workspace_id)
        .bind(created_by)
        .bind(name)
        .execute(sq)
        .await
        .expect("insert watch");
    }

    async fn seed_chat_session(
        sq: &sqlx::SqlitePool,
        session_id: &str,
        user_id: &str,
        workspace_id: &str,
        title: &str,
        shared: bool,
    ) {
        sqlx::query(
            "INSERT INTO chat_sessions \
             (session_id, user_id, workspace_id, title, model, session_type, shared) \
             VALUES ($1, $2, $3, $4, 'test-model', 'chat', $5)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(title)
        .bind(shared)
        .execute(sq)
        .await
        .expect("insert chat session");
    }

    /// Seeds `owner` + `other` as members of `ws-1`, then connects both to a
    /// fresh single-instance `WebSocketManager`, draining the initial
    /// heartbeat each `connect()` sends. Shared by every test below so the
    /// fixture setup isn't duplicated six times over.
    async fn setup_workspace_and_connections(
        db: &DbPool,
    ) -> (WebSocketManager, mpsc::Receiver<String>, mpsc::Receiver<String>) {
        let sq = sqlite_pool(db);
        seed_user(sq, "owner", "owner@test.local").await;
        seed_user(sq, "other", "other@test.local").await;
        seed_workspace(sq, "ws-1", "owner").await;
        seed_membership(sq, "ws-1", "owner", "user", true).await;
        seed_membership(sq, "ws-1", "other", "user", true).await;

        let manager = WebSocketManager::new(None, db.clone());
        let (_owner_conn, mut rx_owner) = manager.connect("owner").expect("connect owner");
        let (_other_conn, mut rx_other) = manager.connect("other").expect("connect other");
        assert!(
            rx_owner
                .try_recv()
                .expect("connect() must send an immediate heartbeat")
                .contains("heartbeat")
        );
        assert!(
            rx_other
                .try_recv()
                .expect("connect() must send an immediate heartbeat")
                .contains("heartbeat")
        );
        (manager, rx_owner, rx_other)
    }

    /// Drain every currently-buffered message on `rx`, parse each as a
    /// `WebSocketMessage`, and return only the `SyncAction` payloads.
    /// `connect()` sends an immediate Heartbeat and other message types can
    /// share a receiver, so callers must never assume the next message is a
    /// sync action.
    fn drain_sync_actions(rx: &mut mpsc::Receiver<String>) -> Vec<SyncAction> {
        let mut actions = Vec::new();
        while let Ok(raw) = rx.try_recv() {
            let envelope: WebSocketMessage = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("invalid WebSocketMessage JSON: {e}: {raw}"));
            if envelope.message_type != MessageType::SyncAction {
                continue;
            }
            let data = envelope
                .data
                .expect("a sync_action message must carry a `data` field");
            let action: SyncAction = serde_json::from_value(data)
                .expect("sync_action `data` must deserialize as a SyncAction");
            actions.push(action);
        }
        actions
    }

    fn assert_no_sync_action(rx: &mut mpsc::Receiver<String>, context: &str) {
        let actions = drain_sync_actions(rx);
        assert!(
            actions.is_empty(),
            "{context}: expected no sync action, got {actions:?}"
        );
    }

    fn expect_single_sync_action(rx: &mut mpsc::Receiver<String>, context: &str) -> SyncAction {
        let mut actions = drain_sync_actions(rx);
        assert_eq!(
            actions.len(),
            1,
            "{context}: expected exactly one sync action, got {actions:?}"
        );
        actions.remove(0)
    }

    // ── Source change notices (KYO-1061) ────────────────────────────────

    /// Each member receives one message of `kind`, with no data: it names no
    /// datasource or connection. Returns its id.
    fn assert_bare_notice(rx: &mut mpsc::Receiver<String>, kind: MessageType) -> String {
        let raw = rx.try_recv().expect("a member must receive the notice");
        let envelope: WebSocketMessage = serde_json::from_str(&raw)
            .unwrap_or_else(|e| panic!("invalid WebSocketMessage JSON: {e}: {raw}"));
        assert_eq!(envelope.message_type, kind);
        assert_eq!(envelope.data, None);
        assert!(rx.try_recv().is_err(), "exactly one notice");
        envelope.message_id.expect("a notice has an id")
    }

    #[tokio::test]
    async fn datasource_update_reaches_every_member_and_says_nothing_else() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        send_datasource_update(&manager, "ws-1").await;
        let first = assert_bare_notice(&mut rx_owner, MessageType::DatasourceUpdate);
        assert_bare_notice(&mut rx_other, MessageType::DatasourceUpdate);

        // The browser would drop a second notice that looked like the first.
        send_datasource_update(&manager, "ws-1").await;
        let second = assert_bare_notice(&mut rx_owner, MessageType::DatasourceUpdate);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn mcp_connection_update_reaches_every_member() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        send_mcp_connection_update(&manager, "ws-1").await;
        let first = assert_bare_notice(&mut rx_owner, MessageType::McpConnectionUpdate);
        assert_bare_notice(&mut rx_other, MessageType::McpConnectionUpdate);

        send_mcp_connection_update(&manager, "ws-1").await;
        let second = assert_bare_notice(&mut rx_owner, MessageType::McpConnectionUpdate);
        assert_ne!(first, second);
    }

    // ── KYO-218 invariant: every helper in this module, exercised together ──

    /// The highest-value single test in this module: drives every
    /// `SyncAction`-emitting helper — across both `Delete` and non-`Delete`
    /// actions, and across every routing branch — and asserts the invariant
    /// that actually matters (KYO-218): a non-`Delete` `SyncAction` must
    /// never carry `data: None`, because that's indistinguishable on the
    /// wire from a Delete and tells the client to evict an entity that's
    /// still there.
    #[tokio::test]
    async fn no_broadcast_helper_ever_emits_a_non_delete_sync_action_with_data_none() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);

        seed_dashboard(sq, "dash-1", "owner", "ws-1", "Dash One").await;
        seed_public_collection(sq, "col-public", "ws-1", "owner").await;
        link_dashboard_to_collection(sq, "col-public", "dash-1").await;

        seed_watch(sq, "watch-1", "ws-1", "owner", "Watch One").await;
        seed_chat_session(sq, "sess-shared", "owner", "ws-1", "Shared", true).await;
        seed_chat_session(sq, "sess-private", "owner", "ws-1", "Private", false).await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-1",
            "ws-1",
            SyncActionType::Update,
            "owner",
            None,
        )
        .await;
        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-1",
            "ws-1",
            SyncActionType::Delete,
            "owner",
            Some(entity_types::DASHBOARD),
        )
        .await;
        broadcast_dashboard_visibility_change(&db, &manager, "dash-1", "ws-1", "owner", true)
            .await;
        broadcast_dashboard_visibility_change(&db, &manager, "dash-1", "ws-1", "owner", false)
            .await;
        broadcast_watch_sync(&db, &manager, "watch-1", "ws-1", SyncActionType::Update, "owner")
            .await;
        broadcast_watch_sync(&db, &manager, "watch-1", "ws-1", SyncActionType::Delete, "owner")
            .await;
        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-shared",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;
        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-private",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;
        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-private",
            "ws-1",
            SyncActionType::Delete,
            "owner",
        )
        .await;
        broadcast_chat_session_unshare(&db, &manager, "sess-shared", "ws-1", "owner").await;
        broadcast_entity_delete(&manager, "dashboard", "dash-1", "ws-1").await;

        let manual = SyncAction {
            sync_id: 0,
            entity_type: "dashboard".to_string(),
            entity_id: "dash-manual".to_string(),
            workspace_id: "ws-1".to_string(),
            action: SyncActionType::Update,
            data: Some(serde_json::json!({"ok": true})),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        send_sync_action(&manager, "ws-1", &manual, None).await;

        let mut all_actions = drain_sync_actions(&mut rx_owner);
        all_actions.extend(drain_sync_actions(&mut rx_other));

        assert!(
            !all_actions.is_empty(),
            "the fixture must actually produce sync actions for this test to mean anything"
        );

        for action in &all_actions {
            if !matches!(action.action, SyncActionType::Delete) {
                assert!(
                    action.data.is_some(),
                    "a non-Delete SyncAction must never carry data: None — that's the wire \
                     protocol's Delete signal (KYO-218) and tells every client to evict an \
                     entity that's still there: {action:?}"
                );
            }
        }
    }

    // ── Routing: who actually receives each action ───────────────────────

    #[tokio::test]
    async fn broadcast_dashboard_sync_routes_public_to_workspace_private_to_owner_only() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);

        seed_dashboard(sq, "dash-public", "owner", "ws-1", "Public Dash").await;
        seed_public_collection(sq, "col-public", "ws-1", "owner").await;
        link_dashboard_to_collection(sq, "col-public", "dash-public").await;
        seed_dashboard(sq, "dash-private", "owner", "ws-1", "Private Dash").await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-public",
            "ws-1",
            SyncActionType::Update,
            "owner",
            None,
        )
        .await;
        let owner_public = expect_single_sync_action(&mut rx_owner, "public dash, owner");
        let other_public = expect_single_sync_action(&mut rx_other, "public dash, non-owner");
        assert_eq!(owner_public.entity_id, "dash-public");
        assert_eq!(other_public.entity_id, "dash-public");

        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-private",
            "ws-1",
            SyncActionType::Update,
            "owner",
            None,
        )
        .await;
        let owner_private = expect_single_sync_action(&mut rx_owner, "private dash, owner");
        assert_eq!(owner_private.entity_id, "dash-private");
        assert_no_sync_action(&mut rx_other, "private dash must not reach a non-owner");
    }

    // ── KYO-262: Delete must route on the caller-supplied entity_type ────

    /// The client dispatches `SyncActionType::Delete` on `entity_type`
    /// (`crates/kyomi-ui/src/cache/sync_engine.rs`: `DASHBOARD` ->
    /// `remove_dashboard`, `KNOWLEDGE` -> `remove_knowledge_doc`). Before the
    /// fix, `broadcast_dashboard_sync` hardcoded `entity_types::DASHBOARD` on
    /// every Delete regardless of what was actually deleted, so a knowledge
    /// doc's delete would tell the client to call `remove_dashboard` instead
    /// of `remove_knowledge_doc`, leaving the deleted doc visible in the
    /// client cache until a full re-bootstrap. This asserts the broadcast
    /// for a knowledge-doc delete carries `entity_type: "knowledge"`.
    #[tokio::test]
    async fn broadcast_dashboard_sync_delete_uses_caller_supplied_entity_type_for_knowledge_doc()
    {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_knowledge_doc(sq, "doc-1", "owner", "ws-1", "Owner's Knowledge Doc").await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "doc-1",
            "ws-1",
            SyncActionType::Delete,
            "owner",
            Some(entity_types::KNOWLEDGE),
        )
        .await;

        let owner_action = expect_single_sync_action(&mut rx_owner, "knowledge doc delete, owner");
        assert_eq!(
            owner_action.entity_type,
            entity_types::KNOWLEDGE,
            "a knowledge doc's Delete broadcast must carry entity_type: \"knowledge\", not \
             \"dashboard\", or the client routes it to remove_dashboard instead of \
             remove_knowledge_doc: {owner_action:?}"
        );
        assert!(matches!(owner_action.action, SyncActionType::Delete));
        assert!(owner_action.data.is_none());
        assert_eq!(owner_action.entity_id, "doc-1");
        assert_no_sync_action(&mut rx_other, "private doc must not reach a non-owner");
    }

    /// A `Delete` call that supplies no `delete_entity_type` must not
    /// silently default to `entity_types::DASHBOARD` — that is the exact
    /// KYO-262 bug reinstated behind an `Option`. It must skip the broadcast
    /// loudly instead (logged, not silent) rather than guess.
    #[tokio::test]
    async fn broadcast_dashboard_sync_delete_without_entity_type_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_knowledge_doc(sq, "doc-1", "owner", "ws-1", "Owner's Knowledge Doc").await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "doc-1",
            "ws-1",
            SyncActionType::Delete,
            "owner",
            None,
        )
        .await;

        assert_no_sync_action(
            &mut rx_owner,
            "Delete without delete_entity_type must skip the broadcast, not default to dashboard",
        );
        assert_no_sync_action(&mut rx_other, "Delete without delete_entity_type must skip (other)");
    }

    #[tokio::test]
    async fn broadcast_watch_sync_never_broadcasts_to_workspace_only_owner() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_watch(sq, "watch-1", "ws-1", "owner", "Owner's Watch").await;

        broadcast_watch_sync(&db, &manager, "watch-1", "ws-1", SyncActionType::Update, "owner")
            .await;

        let owner_action = expect_single_sync_action(&mut rx_owner, "watch, owner");
        assert_eq!(owner_action.entity_id, "watch-1");
        assert_no_sync_action(
            &mut rx_other,
            "watches have no sharing model — must never reach a non-owner",
        );
    }

    #[tokio::test]
    async fn broadcast_chat_session_sync_routes_shared_to_workspace_private_to_owner_only() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(sq, "sess-shared", "owner", "ws-1", "Shared", true).await;
        seed_chat_session(sq, "sess-private", "owner", "ws-1", "Private", false).await;

        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-shared",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;
        expect_single_sync_action(&mut rx_owner, "shared session, owner");
        expect_single_sync_action(&mut rx_other, "shared session, non-owner");

        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-private",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;
        expect_single_sync_action(&mut rx_owner, "private session, owner");
        assert_no_sync_action(&mut rx_other, "private session must not reach a non-owner");
    }

    #[tokio::test]
    async fn broadcast_dashboard_visibility_change_going_private_deletes_non_owner_updates_owner()
    {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_dashboard(sq, "dash-1", "owner", "ws-1", "Dash One").await;

        broadcast_dashboard_visibility_change(&db, &manager, "dash-1", "ws-1", "owner", false)
            .await;

        let other_action = expect_single_sync_action(&mut rx_other, "going private, non-owner");
        assert!(matches!(other_action.action, SyncActionType::Delete));
        assert!(other_action.data.is_none());

        let owner_action = expect_single_sync_action(&mut rx_owner, "going private, owner");
        assert!(matches!(owner_action.action, SyncActionType::Update));
        assert!(
            owner_action.data.is_some(),
            "owner keeps the doc and must receive the refreshed snapshot: {owner_action:?}"
        );
    }

    #[tokio::test]
    async fn broadcast_dashboard_visibility_change_going_public_updates_non_owner_excludes_owner()
    {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_dashboard(sq, "dash-1", "owner", "ws-1", "Dash One").await;

        broadcast_dashboard_visibility_change(&db, &manager, "dash-1", "ws-1", "owner", true)
            .await;

        let other_action = expect_single_sync_action(&mut rx_other, "going public, non-owner");
        assert!(matches!(other_action.action, SyncActionType::Update));
        assert!(other_action.data.is_some());

        assert_no_sync_action(
            &mut rx_owner,
            "owner already has it — must not receive an extra broadcast",
        );
    }

    #[tokio::test]
    async fn broadcast_chat_session_unshare_deletes_non_owner_updates_owner_with_snapshot() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(sq, "sess-1", "owner", "ws-1", "Shared", true).await;

        broadcast_chat_session_unshare(&db, &manager, "sess-1", "ws-1", "owner").await;

        let other_action = expect_single_sync_action(&mut rx_other, "unshare, non-owner");
        assert!(matches!(other_action.action, SyncActionType::Delete));
        assert!(other_action.data.is_none());

        let owner_action = expect_single_sync_action(&mut rx_owner, "unshare, owner");
        assert!(matches!(owner_action.action, SyncActionType::Update));
        assert!(
            owner_action.data.is_some(),
            "owner keeps the session and must receive the refreshed snapshot: {owner_action:?}"
        );
    }

    #[tokio::test]
    async fn broadcast_entity_delete_reaches_every_workspace_member() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_entity_delete(&manager, "watch", "watch-1", "ws-1").await;

        for (rx, who) in [(&mut rx_owner, "owner"), (&mut rx_other, "other")] {
            let action = expect_single_sync_action(rx, who);
            assert!(matches!(action.action, SyncActionType::Delete));
            assert!(action.data.is_none());
            assert_eq!(action.entity_id, "watch-1");
        }
    }

    #[tokio::test]
    async fn send_sync_action_respects_exclude_user_id() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        let action = SyncAction {
            sync_id: 0,
            entity_type: "dashboard".to_string(),
            entity_id: "dash-1".to_string(),
            workspace_id: "ws-1".to_string(),
            action: SyncActionType::Update,
            data: Some(serde_json::json!({"ok": true})),
            timestamp: chrono::Utc::now().to_rfc3339(),
        };
        send_sync_action(&manager, "ws-1", &action, Some("owner")).await;

        assert_no_sync_action(&mut rx_owner, "excluded user must not receive the broadcast");
        expect_single_sync_action(&mut rx_other, "non-excluded user must receive the broadcast");
    }

    // ── Skip paths: snapshot-absent and snapshot-failed ──────────────────

    #[tokio::test]
    async fn broadcast_dashboard_sync_snapshot_absent_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-does-not-exist",
            "ws-1",
            SyncActionType::Update,
            "owner",
            None,
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "snapshot-absent must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "snapshot-absent must skip the broadcast (other)");
    }

    #[tokio::test]
    async fn broadcast_dashboard_sync_fetch_failed_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_dashboard(sq, "dash-1", "owner", "ws-1", "Dash One").await;

        // Force a real sqlx query failure (not a mock): closing the pool
        // makes every subsequent query return `sqlx::Error::PoolClosed`,
        // exercising the actual failure path a saturated/dropped pool would
        // hit in production (same technique as KYO-269 in chat_service.rs).
        sq.close().await;

        broadcast_dashboard_sync(
            &db,
            &manager,
            "dash-1",
            "ws-1",
            SyncActionType::Update,
            "owner",
            None,
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "fetch-failed must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "fetch-failed must skip the broadcast (other)");
    }

    #[tokio::test]
    async fn broadcast_dashboard_visibility_change_snapshot_absent_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_dashboard_visibility_change(
            &db,
            &manager,
            "dash-does-not-exist",
            "ws-1",
            "owner",
            false,
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "snapshot-absent must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "snapshot-absent must skip the broadcast (other)");
    }

    #[tokio::test]
    async fn broadcast_dashboard_visibility_change_fetch_failed_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_dashboard(sq, "dash-1", "owner", "ws-1", "Dash One").await;

        sq.close().await;

        broadcast_dashboard_visibility_change(&db, &manager, "dash-1", "ws-1", "owner", false)
            .await;

        assert_no_sync_action(&mut rx_owner, "fetch-failed must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "fetch-failed must skip the broadcast (other)");
    }

    #[tokio::test]
    async fn broadcast_watch_sync_not_found_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, _rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_watch_sync(
            &db,
            &manager,
            "watch-does-not-exist",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "not-found must skip the broadcast");
    }

    #[tokio::test]
    async fn broadcast_watch_sync_fetch_failed_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, _rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_watch(sq, "watch-1", "ws-1", "owner", "Owner's Watch").await;

        sq.close().await;

        broadcast_watch_sync(&db, &manager, "watch-1", "ws-1", SyncActionType::Update, "owner")
            .await;

        assert_no_sync_action(&mut rx_owner, "fetch-failed must skip the broadcast");
    }

    #[tokio::test]
    async fn broadcast_chat_session_sync_snapshot_absent_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-does-not-exist",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "snapshot-absent must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "snapshot-absent must skip the broadcast (other)");
    }

    #[tokio::test]
    async fn broadcast_chat_session_sync_fetch_failed_skips_broadcast() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(sq, "sess-1", "owner", "ws-1", "Shared", true).await;

        sq.close().await;

        broadcast_chat_session_sync(
            &db,
            &manager,
            "sess-1",
            "ws-1",
            SyncActionType::Update,
            "owner",
        )
        .await;

        assert_no_sync_action(&mut rx_owner, "fetch-failed must skip the broadcast (owner)");
        assert_no_sync_action(&mut rx_other, "fetch-failed must skip the broadcast (other)");
    }

    /// KYO-329 criterion 3: for `broadcast_chat_session_unshare` specifically,
    /// a snapshot-absent owner-update fetch must NOT suppress the Delete to
    /// non-owners — only the owner's restoring Update is skipped. See the
    /// function's own doc comment for why: the Delete is unconditional.
    #[tokio::test]
    async fn broadcast_chat_session_unshare_snapshot_absent_skips_owner_update_sends_delete() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_chat_session_unshare(&db, &manager, "sess-does-not-exist", "ws-1", "owner")
            .await;

        let other_action = expect_single_sync_action(&mut rx_other, "unshare, non-owner");
        assert!(matches!(other_action.action, SyncActionType::Delete));
        assert!(other_action.data.is_none());

        assert_no_sync_action(
            &mut rx_owner,
            "owner update must be skipped when the snapshot is absent",
        );
    }

    /// Same as above but for a real sqlx query failure rather than a
    /// genuine miss. Uses two independent pools: `manager`'s own pool (which
    /// `broadcast_to_workspace` queries for `workspace_users`) stays open,
    /// while the separate `db` argument passed to the function under test is
    /// closed — isolating exactly the owner-update snapshot fetch as the
    /// failing query, the way one flaky connection would in production,
    /// without a mock and without also killing the Delete broadcast's own
    /// (unrelated) query.
    #[tokio::test]
    async fn broadcast_chat_session_unshare_fetch_failed_skips_owner_update_sends_delete() {
        let manager_db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) =
            setup_workspace_and_connections(&manager_db).await;

        let snapshot_db = test_pool().await;
        let sq_snapshot = sqlite_pool(&snapshot_db);
        seed_user(sq_snapshot, "owner", "owner@test.local").await;
        seed_workspace(sq_snapshot, "ws-1", "owner").await;
        seed_chat_session(sq_snapshot, "sess-1", "owner", "ws-1", "Shared", true).await;
        sq_snapshot.close().await;

        broadcast_chat_session_unshare(&snapshot_db, &manager, "sess-1", "ws-1", "owner").await;

        let other_action = expect_single_sync_action(&mut rx_other, "unshare, non-owner");
        assert!(matches!(other_action.action, SyncActionType::Delete));
        assert!(other_action.data.is_none());

        assert_no_sync_action(
            &mut rx_owner,
            "owner update must be skipped when the snapshot fetch fails",
        );
    }

    // ── broadcast_billing_status_changed (KYO-807) ───────────────────────

    #[tokio::test]
    async fn broadcast_billing_status_changed_reaches_every_workspace_member() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_billing_status_changed(&manager, "ws-1").await;

        for rx in [&mut rx_owner, &mut rx_other] {
            let raw = rx
                .try_recv()
                .expect("billing_status_changed must be delivered to every workspace member");
            let envelope: WebSocketMessage =
                serde_json::from_str(&raw).expect("valid WebSocketMessage JSON");
            assert_eq!(envelope.message_type, MessageType::BillingStatusChanged);
            let data = envelope
                .data
                .expect("billing_status_changed must carry a `data` field");
            assert_eq!(
                data.get("workspace_id").and_then(|v| v.as_str()),
                Some("ws-1")
            );
        }
    }

    #[tokio::test]
    async fn successive_billing_changes_have_distinct_ids_shared_by_recipients() {
        let db = test_pool().await;
        let (manager, mut rx_owner, mut rx_other) = setup_workspace_and_connections(&db).await;

        broadcast_billing_status_changed(&manager, "ws-1").await;
        broadcast_billing_status_changed(&manager, "ws-1").await;

        let receive_pair = |rx: &mut mpsc::Receiver<String>| {
            let first: WebSocketMessage =
                serde_json::from_str(&rx.try_recv().expect("first billing event")).unwrap();
            let second: WebSocketMessage =
                serde_json::from_str(&rx.try_recv().expect("second billing event")).unwrap();
            (first, second)
        };
        let (owner_first, owner_second) = receive_pair(&mut rx_owner);
        let (other_first, other_second) = receive_pair(&mut rx_other);

        assert_eq!(owner_first.message_type, MessageType::BillingStatusChanged);
        assert_eq!(owner_second.message_type, MessageType::BillingStatusChanged);
        assert_eq!(owner_first.data, owner_second.data);
        assert_eq!(owner_first.message_id, other_first.message_id);
        assert_eq!(owner_second.message_id, other_second.message_id);
        assert!(owner_first.message_id.is_some());
        assert_ne!(owner_first.message_id, owner_second.message_id);
    }

    #[tokio::test]
    async fn broadcast_billing_status_changed_does_not_reach_another_workspace() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "owner", "owner@test.local").await;
        seed_user(sq, "outsider", "outsider@test.local").await;
        seed_workspace(sq, "ws-1", "owner").await;
        seed_workspace(sq, "ws-2", "outsider").await;
        seed_membership(sq, "ws-1", "owner", "user", true).await;
        seed_membership(sq, "ws-2", "outsider", "user", true).await;

        let manager = WebSocketManager::new(None, db.clone());
        let (_owner_conn, mut rx_owner) = manager.connect("owner").expect("connect owner");
        let (_outsider_conn, mut rx_outsider) =
            manager.connect("outsider").expect("connect outsider");
        rx_owner.try_recv().expect("connect() heartbeat for owner");
        rx_outsider.try_recv().expect("connect() heartbeat for outsider");

        broadcast_billing_status_changed(&manager, "ws-1").await;

        assert!(
            rx_owner.try_recv().is_ok(),
            "ws-1 member must receive the broadcast"
        );
        assert!(
            rx_outsider.try_recv().is_err(),
            "ws-2 member must not receive ws-1's billing_status_changed"
        );
    }

    /// Cross-replica delivery (KYO-807): two independent `WebSocketManager`
    /// instances — standing in for two server pods — sharing one Redis.
    /// Connect the user on manager B only, broadcast from manager A only,
    /// and confirm B's local connection receives it via Redis PUBLISH/
    /// SUBSCRIBE, not any in-process shortcut (the two managers share
    /// nothing but the Redis URL).
    ///
    /// CI has no Redis, so this is `#[ignore]`d and gated on
    /// `KYOMI_TEST_REDIS_URL` (fails loudly, not silently skipped, if the
    /// env var is unset when explicitly run with `--ignored`). A local
    /// Redis is expected at `redis://localhost:6380/1` — DB index 1, not
    /// the dev server's own index 0, and user/workspace ids are timestamp-
    /// suffixed so a run never collides with real dev-server data on the
    /// same Redis instance.
    ///
    /// Run with:
    /// `KYOMI_TEST_REDIS_URL=redis://localhost:6380/1 cargo test --locked -p kyomi-auth \
    ///   broadcast_billing_status_changed_cross_replica_via_redis -- --ignored`
    #[tokio::test]
    #[ignore = "requires Redis — set KYOMI_TEST_REDIS_URL, e.g. redis://localhost:6380/1"]
    async fn broadcast_billing_status_changed_cross_replica_via_redis() {
        let redis_url = kyomi_core::env_vars::var(kyomi_core::env_name!("KYOMI_TEST_REDIS_URL")).expect(
            "KYOMI_TEST_REDIS_URL must be set to run this ignored test, e.g. \
             redis://localhost:6380/1",
        );

        // Timestamp-suffixed ids so concurrent/repeated runs against the
        // same shared local Redis never collide with each other or with
        // real dev-server data.
        let suffix = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let user_id = format!("kyo807-redis-user-{suffix}");
        let workspace_id = format!("kyo807-redis-ws-{suffix}");

        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, &user_id, &format!("{user_id}@test.local")).await;
        seed_workspace(sq, &workspace_id, &user_id).await;
        seed_membership(sq, &workspace_id, &user_id, "workspace_admin", true).await;

        let pool_a = kyomi_core::redis::create_pool(&redis_url)
            .await
            .expect("connect Redis pool for manager A");
        let pool_b = kyomi_core::redis::create_pool(&redis_url)
            .await
            .expect("connect Redis pool for manager B");

        let manager_a = WebSocketManager::new(Some((pool_a, redis_url.clone())), db.clone());
        let manager_b = WebSocketManager::new(Some((pool_b.clone(), redis_url.clone())), db.clone());

        // Only manager B has a local connection for this user — any
        // message it receives came over Redis, not local delivery.
        let (_conn_id, mut rx) = manager_b.connect(&user_id).expect("connect on manager B");
        rx.try_recv()
            .expect("connect() must send an immediate heartbeat");

        // `connect()` spawns manager B's Redis subscriber task
        // asynchronously — poll PUBSUB NUMSUB on the channel until it
        // reports at least one subscriber, bounded so a genuine failure to
        // subscribe fails the test instead of hanging.
        let channel = format!("ws:user:{user_id}");
        let mut subscriber_live = false;
        for _ in 0..50 {
            let numsub: Vec<redis::Value> = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(&channel)
                .query_async(&mut pool_b.clone())
                .await
                .expect("PUBSUB NUMSUB");
            if let Some(redis::Value::Int(n)) = numsub.get(1)
                && *n >= 1
            {
                subscriber_live = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            subscriber_live,
            "manager B's Redis subscriber for {channel} never became live within the timeout"
        );

        broadcast_billing_status_changed(&manager_a, &workspace_id).await;

        // Poll for the message to traverse Redis PUBLISH -> manager B's
        // subscriber task -> the local mpsc channel.
        let mut received: Option<String> = None;
        for _ in 0..50 {
            if let Ok(raw) = rx.try_recv() {
                received = Some(raw);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let raw = received.expect(
            "manager B never received the billing_status_changed broadcast published by manager A",
        );
        let envelope: WebSocketMessage =
            serde_json::from_str(&raw).expect("valid WebSocketMessage JSON");
        assert_eq!(envelope.message_type, MessageType::BillingStatusChanged);
        let data = envelope
            .data
            .expect("billing_status_changed must carry data");
        assert_eq!(
            data.get("workspace_id").and_then(|v| v.as_str()),
            Some(workspace_id.as_str())
        );
    }

    async fn pubsub_numsub(redis_url: &str, channel: &str) -> i64 {
        let Ok(client) = redis::Client::open(redis_url) else {
            return 0;
        };
        let probe = tokio::time::timeout(std::time::Duration::from_secs(1), async {
            let mut conn = client
                .get_multiplexed_async_connection_with_config(
                    &redis::AsyncConnectionConfig::new()
                        .set_connection_timeout(std::time::Duration::from_millis(500)),
                )
                .await?;
            let counts: Vec<redis::Value> = redis::cmd("PUBSUB")
                .arg("NUMSUB")
                .arg(channel)
                .query_async(&mut conn)
                .await?;
            Ok::<_, redis::RedisError>(counts)
        })
        .await;
        match probe {
            Ok(Ok(counts)) => match counts.get(1) {
                Some(redis::Value::Int(n)) => *n,
                _ => 0,
            },
            _ => 0,
        }
    }

    /// Live updates over Redis pub/sub must stay up across healthy heartbeats,
    /// resume on the existing WebSocketManager connection after Redis restarts,
    /// and detect a silently frozen connection by heartbeat before reconnecting
    /// to a replacement Redis at the same address (KYO-1084). The subscriber
    /// task must handle all of this by itself; the client does not reconnect
    /// and the server is not restarted.
    #[tokio::test]
    #[ignore = "requires a real Redis container; set KYOMI_TEST_REDIS_URL and KYOMI_TEST_REDIS_CONTAINER"]
    async fn redis_restart_restores_live_updates_on_existing_connection() {
        use kyomi_core::test_redis::{
            RedisContainer, downtime_secs, redis_port, redis_url, wait_until_redis_accepts,
        };

        let redis_url = redis_url();
        let mut container = RedisContainer::from_env();
        let image = container.image();
        let port = redis_port(&redis_url);
        let downtime = std::time::Duration::from_secs(downtime_secs());

        let suffix = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let user_id = format!("kyo1084-ws-user-{suffix}");
        let workspace_id = format!("kyo1084-ws-{suffix}");
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, &user_id, &format!("{user_id}@test.local")).await;
        seed_workspace(sq, &workspace_id, &user_id).await;
        seed_membership(sq, &workspace_id, &user_id, "workspace_admin", true).await;

        let pool_a = kyomi_core::redis::create_pool(&redis_url)
            .await
            .expect("manager A pool");
        let pool_b = kyomi_core::redis::create_pool(&redis_url)
            .await
            .expect("manager B pool");
        let manager_a = WebSocketManager::new(
            Some((pool_a.clone(), redis_url.clone())),
            db.clone(),
        );
        let manager_b = WebSocketManager::new(
            Some((pool_b.clone(), redis_url.clone())),
            db.clone(),
        );

        let (_conn_id, mut rx) = manager_b.connect(&user_id).expect("connect on manager B");
        rx.try_recv().expect("connect() sends an immediate heartbeat");

        let channel = format!("ws:user:{user_id}");
        let mut live = false;
        for _ in 0..100 {
            if pubsub_numsub(&redis_url, &channel).await >= 1 {
                live = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(live, "manager B's subscriber never became live before the restart");

        // Stop Redis long enough that the old subscriber task exits and a
        // reconnect attempt has to run while Redis is still away.
        container.stop();
        tokio::time::sleep(downtime).await;
        container.start();
        wait_until_redis_accepts(&redis_url).await;

        // The existing subscriber must re-subscribe by itself within 5s of
        // Redis accepting connections again.
        let accepted_at = tokio::time::Instant::now();
        let mut resubscribed = false;
        while accepted_at.elapsed() < std::time::Duration::from_secs(5) {
            if pubsub_numsub(&redis_url, &channel).await >= 1 {
                resubscribed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            resubscribed,
            "manager B's existing subscriber did not resubscribe within 5s of Redis recovering"
        );

        // Publisher pool A also recovers on its own, then its message must
        // reach manager B's existing local connection.
        let mut publish_ready = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if kyomi_core::redis::ping(&mut pool_a.clone()).await.is_ok() {
                publish_ready = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(publish_ready, "publisher pool A did not recover within 5s");

        let marker = format!("after-restart-{suffix}");
        manager_a
            .try_send_to_user(
                &user_id,
                WebSocketMessage::new(MessageType::BillingStatusChanged)
                    .with_workspace(&workspace_id)
                    .with_data(serde_json::json!({ "marker": marker })),
            )
            .await
            .expect("publish after restart");

        let mut received = None;
        for _ in 0..100 {
            if let Ok(raw) = rx.try_recv() {
                received = Some(raw);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let raw = received.expect(
            "existing connection did not receive the live update published after Redis recovered",
        );
        assert!(
            raw.contains(marker.as_str()),
            "live update after restart did not carry the expected payload: {raw}"
        );

        // A healthy idle subscriber must survive at least one heartbeat; a
        // misparsed PONG would drop and resubscribe it every 5s.
        let monitor_start = tokio::time::Instant::now();
        while monitor_start.elapsed() < std::time::Duration::from_secs(6) {
            assert!(
                pubsub_numsub(&redis_url, &channel).await >= 1,
                "subscriber dropped during a healthy heartbeat"
            );
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }

        // Freeze Redis without closing the socket. The heartbeat PING must
        // detect the silent death, discard the connection and reconnect to a
        // fresh Redis at the same address.
        container.pause();
        tokio::time::sleep(std::time::Duration::from_secs(9)).await;
        container.replace_at_same_address(&image, port);
        let replaced_at = wait_until_redis_accepts(&redis_url).await;
        let mut resubscribed = false;
        while replaced_at.elapsed() < std::time::Duration::from_secs(5) {
            if pubsub_numsub(&redis_url, &channel).await >= 1 {
                resubscribed = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(
            resubscribed,
            "subscriber did not reconnect and resubscribe within 5s of the frozen Redis being replaced"
        );

        let publisher_pool = kyomi_core::redis::create_pool(&redis_url)
            .await
            .expect("fresh publisher pool");
        let publisher = WebSocketManager::new(
            Some((publisher_pool, redis_url.clone())),
            db.clone(),
        );
        let marker = format!("after-freeze-{suffix}");
        publisher
            .try_send_to_user(
                &user_id,
                WebSocketMessage::new(MessageType::BillingStatusChanged)
                    .with_workspace(&workspace_id)
                    .with_data(serde_json::json!({ "marker": marker })),
            )
            .await
            .expect("publish after frozen replacement");
        let mut received = None;
        for _ in 0..100 {
            if let Ok(raw) = rx.try_recv() {
                received = Some(raw);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let raw = received.expect(
            "existing connection did not receive the live update published after frozen replacement",
        );
        assert!(
            raw.contains(marker.as_str()),
            "live update after frozen replacement did not carry the expected payload: {raw}"
        );
    }
}
