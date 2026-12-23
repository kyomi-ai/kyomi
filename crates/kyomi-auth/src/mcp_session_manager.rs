// SPDX-License-Identifier: AGPL-3.0-or-later

//! MCP Streamable HTTP Session Manager (KVStore-backed).
//!
//! KVStore-backed session store for MCP Streamable HTTP (spec 2025-03-26).
//! Sessions are shared across all replicas via the KV store, ensuring clients can
//! talk to any pod after `initialize`.
//!
//! Two complementary mechanisms for tool list freshness:
//!
//! 1. **Server restart**: sessions persist in the KV store (with TTL), so clients
//!    continue seamlessly. Sessions expire after 24 hours.
//!
//! A request presenting an unknown, expired or invalidated session id is healed
//! (KYO-256) onto one session derived from the caller's workspace and that id, so
//! concurrent requests converge on it. What the client negotiated at `initialize`
//! (MCP Apps) is kept in its own 30-day record, refreshed whenever the session is used
//! and removed on the client's DELETE; a heal copies it onto the healed session. The
//! session record carries the same flag for the hot-path read.
//!
//! 2. **Runtime changes** (billing tier): pushes `notifications/tools/list_changed`
//!    via SSE to connected clients on this pod, then invalidates sessions in the KV
//!    store for all pods.

use std::sync::Arc;

use dashmap::DashMap;
use tokio::sync::mpsc;
use uuid::Uuid;

/// Session TTL in the KV store (24 hours).
const SESSION_TTL_SECS: u64 = 86400;

/// TTL of a session's capabilities record (30 days, refreshed on every use of the
/// session). It outlives the session so that a session healed after expiry or a
/// workspace invalidation can recover what the client negotiated at `initialize`.
const CAPABILITIES_TTL_SECS: u64 = 30 * 86400;

/// Namespace for the deterministic healed-session ids (UUIDv5).
const HEALED_SESSION_NAMESPACE: Uuid = Uuid::from_u128(0x6b1f_2c0e_8d3a_4f57_9a61_0c4e_7d2b_a915);

/// KV key prefix for individual session metadata.
/// Value: JSON `{ "workspace_id": "...", "supports_mcp_apps": false }`
fn session_key(session_id: &str) -> String {
    format!("mcp:session:{session_id}")
}

/// KV key for the JSON array of session IDs belonging to a workspace.
/// Used by `invalidate_workspace_sessions` to find all sessions to delete.
fn workspace_sessions_key(workspace_id: &str) -> String {
    format!("mcp:ws_sessions:{workspace_id}")
}

/// The id a stale `stale_id` presented by `workspace_id` is healed onto: derived, so
/// every concurrent request on the same stale id lands on the same session.
fn healed_session_id(workspace_id: &str, stale_id: &str) -> String {
    Uuid::new_v5(
        &HEALED_SESSION_NAMESPACE,
        format!("{workspace_id}\0{stale_id}").as_bytes(),
    )
    .to_string()
}

/// KV key for the capabilities a client negotiated at `initialize`.
/// Value: JSON `{ "workspace_id": "...", "supports_mcp_apps": false,
/// "healed_from": null | "<session id>" }`. Written for every session, including
/// when the flag is false; deleted only by the client's own DELETE.
fn capabilities_key(session_id: &str) -> String {
    format!("mcp:session_caps:{session_id}")
}

/// What a client negotiated at `initialize`, kept beyond the session itself.
#[derive(serde::Serialize, serde::Deserialize)]
struct SessionCapabilities {
    /// Only the workspace that negotiated them may inherit them in a heal.
    workspace_id: String,
    supports_mcp_apps: bool,
    /// The id the client presented when this session was healed from a stale one;
    /// `None` for a session created by `initialize`. A client DELETE follows it to
    /// clear the capabilities of the ids this session was healed from.
    #[serde(default)]
    healed_from: Option<String>,
}

/// How a request's `Mcp-Session-Id` was resolved.
pub enum ResolvedSession {
    /// The presented session is live and belongs to the caller's workspace.
    Live(String),
    /// The presented session was unknown, expired or invalidated (or another
    /// workspace's); the caller continues on this healed session.
    Healed(String),
}

impl ResolvedSession {
    /// The session id the request runs on.
    pub fn id(&self) -> &str {
        match self {
            Self::Live(id) | Self::Healed(id) => id,
        }
    }
}

/// Per-session metadata stored in the KV store.
#[derive(serde::Serialize, serde::Deserialize)]
struct SessionData {
    workspace_id: String,
    supports_mcp_apps: bool,
}

/// Manages MCP sessions for Streamable HTTP transport.
///
/// Session metadata is stored in the KV store (shared across replicas).
/// SSE sender channels are stored in a local DashMap (process-local).
///
/// Thread-safe and cheaply cloneable.
#[derive(Clone)]
pub struct MCPSessionManager {
    kv: kyomi_core::KVPool,
    /// Local SSE sender channels — only for clients connected to THIS pod.
    /// session_id → mpsc::Sender<String>
    local_sse_senders: Arc<DashMap<String, mpsc::Sender<String>>>,
}

impl MCPSessionManager {
    /// Create a new session manager backed by a KV store.
    pub fn new(kv: kyomi_core::KVPool) -> Self {
        Self {
            kv,
            local_sse_senders: Arc::new(DashMap::new()),
        }
    }

    /// Create a new session for a workspace. Returns the session ID (UUID v4).
    pub async fn create_session(&self, workspace_id: &str) -> String {
        let session_id = Uuid::new_v4().to_string();
        self.store_session(workspace_id, &session_id, false).await;
        session_id
    }

    /// Write a session record and register it for its workspace.
    async fn store_session(&self, workspace_id: &str, session_id: &str, supports_mcp_apps: bool) {
        let data = SessionData {
            workspace_id: workspace_id.to_string(),
            supports_mcp_apps,
        };

        let json = serde_json::to_string(&data).expect("SessionData is always serialisable");

        // Store session metadata with TTL
        if let Err(e) = self
            .kv
            .set(&session_key(session_id), &json, Some(SESSION_TTL_SECS))
            .await
        {
            tracing::error!(session_id = %session_id, error = %e, "Failed to store MCP session in KV store");
            // Return the session_id anyway — worst case it won't validate on another pod
        }

        // Add session ID to workspace session list (for bulk invalidation).
        // sadd is atomic — no read-modify-write race.
        let ws_key = workspace_sessions_key(workspace_id);
        if let Err(e) = self.kv.sadd(&ws_key, session_id).await {
            tracing::error!(workspace_id, error = %e, "Failed to add session to workspace set");
        }
        // Best-effort TTL on the workspace set: 2× session TTL so expired
        // session IDs don't accumulate indefinitely.
        if let Err(e) = self.kv.expire(&ws_key, SESSION_TTL_SECS * 2).await {
            tracing::debug!(workspace_id, error = %e, "Failed to set TTL on workspace session set");
        }

        tracing::info!(
            workspace_id,
            session_id = %session_id,
            "MCP session created"
        );
    }

    /// Resolve the `Mcp-Session-Id` a request presented (KYO-256 auto-heal).
    ///
    /// A live session of the caller's workspace is used as is. Anything else (unknown,
    /// expired, invalidated, or another workspace's) is healed onto one session whose id
    /// is derived from the caller's workspace and the presented id, so concurrent
    /// requests carrying the same stale id converge on one session instead of minting
    /// one each, and another workspace presenting the same id lands on its own.
    pub async fn resolve_session(&self, workspace_id: &str, presented: &str) -> ResolvedSession {
        if self.validate_session(presented).await.as_deref() == Some(workspace_id) {
            self.touch_capabilities(presented).await;
            return ResolvedSession::Live(presented.to_string());
        }
        ResolvedSession::Healed(self.heal_session(workspace_id, presented).await)
    }

    /// Every use of a live session keeps its capabilities record alive. (A no-op when
    /// there is none.)
    async fn touch_capabilities(&self, session_id: &str) {
        if let Err(e) = self.kv.expire(&capabilities_key(session_id), CAPABILITIES_TTL_SECS).await {
            tracing::debug!(session_id, error = %e, "Failed to refresh MCP session capabilities TTL");
        }
    }

    async fn heal_session(&self, workspace_id: &str, stale_id: &str) -> String {
        let healed_id = healed_session_id(workspace_id, stale_id);
        if self.validate_session(&healed_id).await.as_deref() == Some(workspace_id) {
            self.touch_capabilities(&healed_id).await;
            return healed_id;
        }

        // The capabilities the client negotiated live in their own long-lived record.
        // A client that keeps presenting the original id never refreshes that id's
        // record, so the healed id's own record (refreshed whenever the healed session
        // is used) is read first. A failed read is not "gone": the heal is then not
        // stored, so the next request heals again instead of persisting a guess.
        let (supports_mcp_apps, healed_from) = match self
            .stored_capabilities_record(workspace_id, &healed_id)
            .await
        {
            Ok(Some(existing)) => (
                existing.supports_mcp_apps,
                existing.healed_from.or_else(|| Some(stale_id.to_string())),
            ),
            Ok(None) => match self.stored_capabilities_record(workspace_id, stale_id).await {
                Ok(Some(record)) => (record.supports_mcp_apps, Some(stale_id.to_string())),
                // The record is gone (a session idle past `CAPABILITIES_TTL_SECS`, or
                // one created before the record existed): what the client negotiated
                // cannot be known, and the healed session starts without MCP Apps. The
                // owner chose this. It is the one place to change if that policy
                // changes. The parent id is still recorded so DELETE reaches the ids
                // this heal came from.
                Ok(None) => (false, Some(stale_id.to_string())),
                Err(()) => return healed_id,
            },
            Err(()) => return healed_id,
        };

        self.store_session(workspace_id, &healed_id, supports_mcp_apps).await;
        self.store_capabilities(
            workspace_id,
            &healed_id,
            supports_mcp_apps,
            healed_from.as_deref(),
        )
        .await;
        tracing::info!(
            workspace_id,
            old_session_id = stale_id,
            new_session_id = %healed_id,
            supports_mcp_apps,
            "MCP session auto-healed (stale session ID replaced)"
        );
        healed_id
    }

    async fn store_capabilities(
        &self,
        workspace_id: &str,
        session_id: &str,
        supports_mcp_apps: bool,
        healed_from: Option<&str>,
    ) {
        let json = serde_json::to_string(&SessionCapabilities {
            workspace_id: workspace_id.to_string(),
            supports_mcp_apps,
            healed_from: healed_from.map(str::to_string),
        })
            .expect("SessionCapabilities is always serialisable");
        if let Err(e) = self
            .kv
            .set(&capabilities_key(session_id), &json, Some(CAPABILITIES_TTL_SECS))
            .await
        {
            tracing::error!(session_id, error = %e, "Failed to store MCP session capabilities");
        }
    }

    /// `Ok(None)`: no record (or another workspace's). `Err`: the read failed or the
    /// record is malformed (logged).
    async fn stored_capabilities_record(
        &self,
        workspace_id: &str,
        session_id: &str,
    ) -> Result<Option<SessionCapabilities>, ()> {
        let Some(json) = self.kv.get(&capabilities_key(session_id)).await.map_err(|e| {
            tracing::error!(session_id, error = %e, "Failed to read MCP session capabilities");
        })?
        else {
            return Ok(None);
        };
        let capabilities = serde_json::from_str::<SessionCapabilities>(&json).map_err(|e| {
            tracing::error!(session_id, error = %e, "MCP session capabilities are malformed");
        })?;
        Ok((capabilities.workspace_id == workspace_id).then_some(capabilities))
    }

    async fn stored_capabilities(&self, workspace_id: &str, session_id: &str) -> Result<Option<bool>, ()> {
        Ok(self
            .stored_capabilities_record(workspace_id, session_id)
            .await?
            .map(|capabilities| capabilities.supports_mcp_apps))
    }

    /// The ids `session_id` was healed from, nearest first, from its capabilities
    /// record's `healed_from` chain. A client DELETE uses it to clear the whole
    /// conversation when it deletes an id it adopted after a heal.
    async fn healed_from_chain(&self, workspace_id: &str, session_id: &str) -> Vec<String> {
        let mut ancestors = Vec::new();
        let mut cursor = session_id.to_string();
        while let Ok(Some(record)) = self.stored_capabilities_record(workspace_id, &cursor).await {
            let Some(parent) = record.healed_from else {
                break;
            };
            if parent == cursor || parent == session_id || ancestors.contains(&parent) {
                break;
            }
            cursor = parent.clone();
            ancestors.push(parent);
        }
        ancestors
    }

    /// Validate a session ID. Returns the workspace_id if the session exists
    /// and its stored data parses cleanly. Returns `None` if the session is
    /// unknown or expired — but also, indistinguishably to the caller, if the
    /// KV store read failed or the stored payload was malformed. Both of
    /// those failure cases are logged at `error!` (never the session
    /// payload — it is auth material) so an outage or a bad deploy is
    /// distinguishable from a genuine expiry in the logs, even though the
    /// return value alone can't tell them apart.
    pub async fn validate_session(&self, session_id: &str) -> Option<String> {
        let value: Option<String> = self
            .kv
            .get(&session_key(session_id))
            .await
            .map_err(|e| {
                tracing::error!(session_id, error = %e, "Failed to read MCP session from KV store");
            })
            .ok()?;

        value.and_then(|json| {
            serde_json::from_str::<SessionData>(&json)
                .map_err(|e| {
                    tracing::error!(
                        session_id,
                        error = %e,
                        "MCP session data is malformed (not merely absent) — treating as invalid"
                    );
                })
                .ok()
                .map(|d| d.workspace_id)
        })
    }

    /// Remove a session on the client's DELETE, together with the ids it was healed
    /// from and the sessions healed from it (and from those): the client ended the
    /// conversation, so presenting an older or a healed id again must not resume it.
    /// A session of another workspace is left alone.
    pub async fn remove_session(&self, workspace_id: &str, session_id: &str) {
        // Clear the original (and intermediate) ids first: the client may DELETE the
        // healed id it was given instead of the id it initialized with.
        for ancestor in self.healed_from_chain(workspace_id, session_id).await {
            self.remove_one_session(workspace_id, &ancestor).await;
        }
        let mut id = session_id.to_string();
        while self.remove_one_session(workspace_id, &id).await {
            // Follow the chain while a healed session or its capabilities record is
            // left: the session expires after 24 h, the record only after 30 days.
            let healed = healed_session_id(workspace_id, &id);
            let session_left = self.validate_session(&healed).await.as_deref() == Some(workspace_id);
            let capabilities_left =
                matches!(self.stored_capabilities(workspace_id, &healed).await, Ok(Some(_)));
            if !session_left && !capabilities_left {
                break;
            }
            id = healed;
        }
    }

    /// Remove one session; `false` when it belongs to another workspace and was left alone.
    async fn remove_one_session(&self, caller_workspace_id: &str, session_id: &str) -> bool {
        // Get workspace_id first so we can clean up the workspace sessions list
        let workspace_id: Option<String> = self
            .kv
            .get(&session_key(session_id))
            .await
            .map_err(|e| {
                tracing::warn!(
                    session_id,
                    error = %e,
                    "Failed to read MCP session from KV store during removal"
                );
            })
            .ok()
            .and_then(|json: Option<String>| {
                json.and_then(|j| {
                    serde_json::from_str::<SessionData>(&j)
                        .map_err(|e| {
                            tracing::warn!(
                                session_id,
                                error = %e,
                                "MCP session data is malformed during removal"
                            );
                        })
                        .ok()
                        .map(|d| d.workspace_id)
                })
            });

        if workspace_id.as_deref().is_some_and(|owner| owner != caller_workspace_id) {
            tracing::warn!(session_id, "MCP session removal refused: the session belongs to another workspace");
            return false;
        }

        // The client ended the session itself, so its capabilities go too. With the
        // session record gone (invalidated, expired), only the caller's own record is
        // removed.
        let own_capabilities = workspace_id.is_some()
            || matches!(self.stored_capabilities(caller_workspace_id, session_id).await, Ok(Some(_)));
        if own_capabilities
            && let Err(e) = self.kv.del(&capabilities_key(session_id)).await
        {
            tracing::warn!(session_id, error = %e, "Failed to delete MCP session capabilities during removal");
        }

        // Delete session key
        if let Err(e) = self.kv.del(&session_key(session_id)).await {
            tracing::warn!(
                session_id,
                error = %e,
                "Failed to delete MCP session from KV store during removal — session stays live until TTL"
            );
        }

        // Remove from workspace sessions set (atomic).
        if let Some(ws_id) = &workspace_id {
            let ws_key = workspace_sessions_key(ws_id);
            if let Err(e) = self.kv.srem(&ws_key, session_id).await {
                tracing::debug!(
                    session_id,
                    workspace_id = %ws_id,
                    error = %e,
                    "Failed to remove session from workspace set"
                );
            }
        }

        // Remove local SSE sender
        self.local_sse_senders.remove(session_id);

        tracing::info!(
            session_id,
            workspace_id = workspace_id.as_deref().unwrap_or("unknown"),
            "MCP session removed by client"
        );
        true
    }

    /// Set the SSE sender channel for a session (called when client opens GET SSE stream).
    ///
    /// SSE channels are inherently process-local, so this is stored in-memory.
    pub fn set_sse_sender(&self, session_id: &str, sender: mpsc::Sender<String>) {
        self.local_sse_senders
            .insert(session_id.to_string(), sender);
        tracing::info!(session_id, "SSE sender set for MCP session");
    }

    /// Mark a session as supporting MCP Apps (interactive UI via iframes).
    pub async fn set_supports_mcp_apps(&self, session_id: &str, supports: bool) {
        let key = session_key(session_id);

        // NOTE: This is a read-modify-write (GET then SET_EX) which has a small race window.
        // This is pre-existing behaviour from the Redis implementation. The flag is typically
        // set once per session, making concurrent calls extremely rare in practice.
        let value: Option<String> = match self.kv.get(&key).await {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    session_id,
                    error = %e,
                    "Failed to read MCP session from KV store while setting MCP Apps support"
                );
                return;
            }
        };

        if let Some(json) = value
            && let Ok(mut data) = serde_json::from_str::<SessionData>(&json) {
                self.store_capabilities(&data.workspace_id, session_id, supports, None).await;
                data.supports_mcp_apps = supports;
                if let Ok(updated) = serde_json::to_string(&data)
                    && let Err(e) = self.kv.set(&key, &updated, Some(SESSION_TTL_SECS)).await {
                        tracing::warn!(
                            session_id,
                            error = %e,
                            "Failed to write MCP session back to KV store after setting MCP Apps support"
                        );
                    }
            }
    }

    /// Check if a session's client supports MCP Apps.
    pub async fn supports_mcp_apps(&self, session_id: &str) -> bool {
        let value: Option<String> = self
            .kv
            .get(&session_key(session_id))
            .await
            .map_err(|e| {
                tracing::warn!(
                    session_id,
                    error = %e,
                    "Failed to read MCP session from KV store while checking MCP Apps support"
                );
            })
            .ok()
            .flatten();

        value
            .and_then(|json| serde_json::from_str::<SessionData>(&json).ok())
            .map(|d| d.supports_mcp_apps)
            .unwrap_or(false)
    }

    /// Push `notifications/tools/list_changed` to SSE clients on THIS pod for a workspace.
    ///
    /// Dead connections (closed senders) are automatically cleaned up.
    /// This only reaches clients connected to this specific replica. Call
    /// `invalidate_workspace_sessions` separately to force clients on other
    /// pods to re-initialize on their next request.
    pub async fn notify_tools_changed(&self, workspace_id: &str) {
        // Find local SSE senders that belong to sessions in this workspace
        let mut senders: Vec<(String, mpsc::Sender<String>)> = Vec::new();

        for entry in self.local_sse_senders.iter() {
            let session_id = entry.key().clone();
            // Check if this session belongs to the workspace
            if let Some(ws_id) = self.validate_session(&session_id).await
                && ws_id == workspace_id {
                    senders.push((session_id, entry.value().clone()));
                }
        }

        if senders.is_empty() {
            tracing::debug!(
                workspace_id,
                "No local SSE connections for workspace, skipping notification"
            );
            return;
        }

        let notification =
            r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#.to_string();

        let mut dead_sessions = Vec::new();
        for (session_id, sender) in &senders {
            if sender.send(notification.clone()).await.is_err() {
                dead_sessions.push(session_id.clone());
            } else {
                tracing::info!(
                    workspace_id,
                    session_id = %session_id,
                    "Sent tools/list_changed notification via SSE"
                );
            }
        }

        // Clear dead SSE senders
        for session_id in &dead_sessions {
            self.local_sse_senders.remove(session_id);
        }
    }

    /// Invalidate all sessions for a workspace (billing tier changes, etc.).
    ///
    /// Removes the session records from the KV store; the capabilities records survive,
    /// so a request presenting one of these IDs is healed through `resolve_session` with
    /// what the client negotiated at `initialize` (KYO-256, KYO-1021).
    pub async fn invalidate_workspace_sessions(&self, workspace_id: &str) {
        let ws_key = workspace_sessions_key(workspace_id);

        // Get all session IDs for this workspace (atomic read from set).
        let session_ids = match self.kv.smembers(&ws_key).await {
            Ok(ids) if ids.is_empty() => return,
            Ok(ids) => ids,
            Err(e) => {
                tracing::error!(workspace_id, error = %e, "Failed to read workspace session set");
                return;
            }
        };

        // Delete each session key
        for session_id in &session_ids {
            if let Err(e) = self.kv.del(&session_key(session_id)).await {
                tracing::debug!(
                    session_id = %session_id,
                    workspace_id,
                    error = %e,
                    "Failed to delete session during workspace invalidation"
                );
            }
        }

        // Delete the workspace sessions set itself.
        if let Err(e) = self.kv.sdel(&ws_key).await {
            tracing::debug!(
                workspace_id,
                error = %e,
                "Failed to delete workspace session set"
            );
        }

        // Clean up local SSE senders for these sessions
        for session_id in &session_ids {
            self.local_sse_senders.remove(session_id);
        }

        tracing::info!(
            workspace_id,
            removed = session_ids.len(),
            "MCP sessions invalidated for workspace"
        );
    }

}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use kyomi_core::kv_store::KVStore;
    use tracing::Level;

    use kyomi_test_tracing::capture_tracing;

    use super::*;

    /// Minimal `KVStore` whose `get` and `del` always fail, to exercise the
    /// KV-outage paths in `validate_session`, `supports_mcp_apps`,
    /// `set_supports_mcp_apps`, and `remove_session` (KYO-243 extended this
    /// beyond the original KYO-216 `get`-only double to cover `del` too, so
    /// `remove_session`'s failed-delete `warn!` is reachable without a third
    /// test double). Every other method is still unreached by any test that
    /// uses this double, so they panic if called — a test that somehow hits
    /// them should fail loudly rather than silently succeed against
    /// unintended behaviour.
    struct FailingKVStore;

    #[async_trait::async_trait]
    impl KVStore for FailingKVStore {
        async fn set(&self, _key: &str, _value: &str, _ttl_secs: Option<u64>) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn get(&self, _key: &str) -> kyomi_core::Result<Option<String>> {
            Err(kyomi_core::Error::ServiceUnavailable(
                "simulated KV outage".to_string(),
            ))
        }

        async fn del(&self, _key: &str) -> kyomi_core::Result<()> {
            Err(kyomi_core::Error::ServiceUnavailable(
                "simulated KV outage".to_string(),
            ))
        }

        async fn getdel(&self, _key: &str) -> kyomi_core::Result<Option<String>> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn incr(&self, _key: &str) -> kyomi_core::Result<i64> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn expire(&self, _key: &str, _ttl_secs: u64) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn incr_with_expiry(
            &self,
            _key: &str,
            _ttl_secs: u64,
        ) -> kyomi_core::Result<kyomi_core::kv_store::ExpiringCount> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn decr_if_positive(&self, _key: &str) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn sadd(&self, _key: &str, _member: &str) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn srem(&self, _key: &str, _member: &str) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn smembers(&self, _key: &str) -> kyomi_core::Result<Vec<String>> {
            unimplemented!("not exercised by the KV-outage test")
        }

        async fn sdel(&self, _key: &str) -> kyomi_core::Result<()> {
            unimplemented!("not exercised by the KV-outage test")
        }
    }

    async fn test_manager() -> MCPSessionManager {
        let kv = kyomi_core::kv_store::create_kv_store(None)
            .await
            .expect("in-memory KV store should initialize");
        MCPSessionManager::new(kv)
    }

    /// Clean up test keys to avoid cross-test contamination.
    async fn cleanup(mgr: &MCPSessionManager, session_ids: &[&str], workspace_ids: &[&str]) {
        for sid in session_ids {
            let _ = mgr.kv.del(&session_key(sid)).await;
        }
        for wid in workspace_ids {
            // Workspace session lists are now stored as sets.
            let _ = mgr.kv.sdel(&workspace_sessions_key(wid)).await;
        }
    }

    // -----------------------------------------------------------------------
    // Healing a stale session (KYO-1021)
    // -----------------------------------------------------------------------

    /// A session whose client negotiated MCP Apps at initialize, as the handler does.
    async fn initialized_session(mgr: &MCPSessionManager, workspace_id: &str, apps: bool) -> String {
        let id = mgr.create_session(workspace_id).await;
        mgr.set_supports_mcp_apps(&id, apps).await;
        id
    }

    #[tokio::test]
    async fn live_session_of_the_callers_workspace_is_not_healed() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-live", true).await;
        match mgr.resolve_session("ws-live", &id).await {
            ResolvedSession::Live(live) => assert_eq!(live, id),
            ResolvedSession::Healed(_) => panic!("a live session must not be healed"),
        }
    }

    #[tokio::test]
    async fn concurrent_heals_of_one_stale_id_converge_on_one_session() {
        let mgr = test_manager().await;
        let calls = (0..16).map(|_| mgr.resolve_session("ws-heal", "stale-id"));
        let ids: std::collections::BTreeSet<String> = futures_util::future::join_all(calls)
            .await
            .into_iter()
            .map(|r| {
                assert!(matches!(r, ResolvedSession::Healed(_)));
                r.id().to_string()
            })
            .collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
        let healed = ids.into_iter().next().unwrap();
        assert_eq!(mgr.validate_session(&healed).await.as_deref(), Some("ws-heal"));
        // The healed session is itself live: the next request on it is not a heal.
        assert!(matches!(mgr.resolve_session("ws-heal", &healed).await, ResolvedSession::Live(_)));
    }

    #[tokio::test]
    async fn heal_after_workspace_invalidation_keeps_mcp_apps() {
        let mgr = test_manager().await;
        let with_apps = initialized_session(&mgr, "ws-inv", true).await;
        let without_apps = initialized_session(&mgr, "ws-inv", false).await;
        mgr.invalidate_workspace_sessions("ws-inv").await;
        assert!(mgr.validate_session(&with_apps).await.is_none());

        let healed = mgr.resolve_session("ws-inv", &with_apps).await;
        assert!(matches!(healed, ResolvedSession::Healed(_)));
        assert!(mgr.supports_mcp_apps(healed.id()).await, "negotiated MCP Apps survives the heal");
        let healed = mgr.resolve_session("ws-inv", &without_apps).await;
        assert!(!mgr.supports_mcp_apps(healed.id()).await);
    }

    #[tokio::test]
    async fn client_that_keeps_the_original_id_keeps_its_capabilities() {
        let mgr = test_manager().await;
        let original = initialized_session(&mgr, "ws-keep-id", true).await;
        mgr.invalidate_workspace_sessions("ws-keep-id").await;
        let healed = mgr.resolve_session("ws-keep-id", &original).await.id().to_string();
        // The original id's record is never refreshed again (here: gone), and the healed
        // session expires after its 24 h TTL; the client still presents the original id.
        mgr.kv.del(&capabilities_key(&original)).await.unwrap();
        mgr.kv.del(&session_key(&healed)).await.unwrap();
        let again = mgr.resolve_session("ws-keep-id", &original).await;
        assert!(matches!(again, ResolvedSession::Healed(_)));
        assert!(mgr.supports_mcp_apps(again.id()).await);
    }

    #[tokio::test]
    async fn delete_also_removes_the_sessions_healed_from_it() {
        let mgr = test_manager().await;
        let original = initialized_session(&mgr, "ws-chain-del", true).await;
        mgr.invalidate_workspace_sessions("ws-chain-del").await;
        let first = mgr.resolve_session("ws-chain-del", &original).await.id().to_string();
        // The client adopts `first`; it becomes stale and is healed onto `second`.
        mgr.invalidate_workspace_sessions("ws-chain-del").await;
        let second = mgr.resolve_session("ws-chain-del", &first).await.id().to_string();
        assert_ne!(second, first);
        // A request on the original id keeps `first` live alongside `second`.
        let live_first = mgr.resolve_session("ws-chain-del", &original).await.id().to_string();
        assert_eq!(live_first, first);
        assert!(mgr.validate_session(&first).await.is_some());
        assert!(mgr.validate_session(&second).await.is_some());

        mgr.remove_session("ws-chain-del", &original).await;
        assert!(mgr.validate_session(&first).await.is_none());
        assert!(mgr.validate_session(&second).await.is_none());
        assert_eq!(mgr.stored_capabilities("ws-chain-del", &original).await, Ok(None));
        assert_eq!(mgr.stored_capabilities("ws-chain-del", &first).await, Ok(None));
        assert_eq!(mgr.stored_capabilities("ws-chain-del", &second).await, Ok(None));
        // Presenting the deleted id again does not resume anything.
        let again = mgr.resolve_session("ws-chain-del", &original).await;
        assert!(!mgr.supports_mcp_apps(again.id()).await);
    }

    #[tokio::test]
    async fn delete_of_an_adopted_healed_session_clears_the_original_ids_capabilities() {
        let mgr = test_manager().await;
        let original = initialized_session(&mgr, "ws-adopted-del", true).await;
        mgr.invalidate_workspace_sessions("ws-adopted-del").await;
        let healed = mgr.resolve_session("ws-adopted-del", &original).await.id().to_string();
        // The client adopts the healed id and ends the conversation with DELETE on it.
        mgr.remove_session("ws-adopted-del", &healed).await;
        assert_eq!(mgr.stored_capabilities("ws-adopted-del", &original).await, Ok(None));
        assert_eq!(mgr.stored_capabilities("ws-adopted-del", &healed).await, Ok(None));
        let again = mgr.resolve_session("ws-adopted-del", &original).await;
        assert!(!mgr.supports_mcp_apps(again.id()).await, "a deleted conversation resumes without MCP Apps");
    }

    #[tokio::test]
    async fn delete_of_an_adopted_deep_healed_session_clears_every_earlier_id() {
        let mgr = test_manager().await;
        let original = initialized_session(&mgr, "ws-deep-del", true).await;
        mgr.invalidate_workspace_sessions("ws-deep-del").await;
        let first = mgr.resolve_session("ws-deep-del", &original).await.id().to_string();
        mgr.invalidate_workspace_sessions("ws-deep-del").await;
        let second = mgr.resolve_session("ws-deep-del", &first).await.id().to_string();
        assert_ne!(second, first);

        mgr.remove_session("ws-deep-del", &second).await;
        for id in [&original, &first, &second] {
            assert_eq!(mgr.stored_capabilities("ws-deep-del", id).await, Ok(None));
        }
        let again = mgr.resolve_session("ws-deep-del", &original).await;
        assert!(!mgr.supports_mcp_apps(again.id()).await, "every earlier id resumes without MCP Apps");
    }

    #[tokio::test]
    async fn delete_removes_the_capabilities_of_a_healed_session_that_already_expired() {
        let mgr = test_manager().await;
        let original = initialized_session(&mgr, "ws-expired-heal", true).await;
        mgr.invalidate_workspace_sessions("ws-expired-heal").await;
        let healed = mgr.resolve_session("ws-expired-heal", &original).await.id().to_string();
        // The healed session's 24 h TTL runs out; its 30-day capabilities record does not.
        mgr.kv.del(&session_key(&healed)).await.unwrap();

        mgr.remove_session("ws-expired-heal", &original).await;
        assert_eq!(mgr.stored_capabilities("ws-expired-heal", &healed).await, Ok(None));
        let again = mgr.resolve_session("ws-expired-heal", &original).await;
        assert!(!mgr.supports_mcp_apps(again.id()).await, "the deleted id does not resume MCP Apps");
    }

    #[tokio::test]
    async fn delete_from_another_workspace_is_refused() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-owner-del", true).await;
        mgr.remove_session("ws-intruder", &id).await;
        assert_eq!(mgr.validate_session(&id).await.as_deref(), Some("ws-owner-del"));
        assert_eq!(mgr.stored_capabilities("ws-owner-del", &id).await, Ok(Some(true)));
    }

    #[tokio::test]
    async fn delete_from_another_workspace_leaves_the_capabilities_of_an_invalidated_session() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-owner-gone", true).await;
        mgr.invalidate_workspace_sessions("ws-owner-gone").await;
        mgr.remove_session("ws-intruder", &id).await;
        assert_eq!(mgr.stored_capabilities("ws-owner-gone", &id).await, Ok(Some(true)));
        mgr.remove_session("ws-owner-gone", &id).await;
        assert_eq!(mgr.stored_capabilities("ws-owner-gone", &id).await, Ok(None));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn heal_is_not_stored_when_the_capabilities_read_fails() {
        let mgr = MCPSessionManager::new(Arc::new(FailingKVStore));
        // FailingKVStore panics on `set`: reaching it would fail this test.
        let healed = mgr.resolve_session("ws-blip", "stale").await;
        assert!(matches!(healed, ResolvedSession::Healed(_)));
    }

    #[tokio::test]
    async fn capabilities_survive_repeated_heals() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-chain", true).await;
        mgr.invalidate_workspace_sessions("ws-chain").await;
        let first = mgr.resolve_session("ws-chain", &id).await.id().to_string();
        mgr.invalidate_workspace_sessions("ws-chain").await;
        let second = mgr.resolve_session("ws-chain", &first).await;
        assert_ne!(first, second.id());
        assert!(mgr.supports_mcp_apps(second.id()).await);
    }

    #[tokio::test]
    async fn heal_without_a_capabilities_record_starts_without_mcp_apps() {
        let mgr = test_manager().await;
        let healed = mgr.resolve_session("ws-gone", "never-initialized").await;
        assert!(matches!(healed, ResolvedSession::Healed(_)));
        assert!(!mgr.supports_mcp_apps(healed.id()).await);
        // The healed session records the (false) capability like any other session.
        assert_eq!(mgr.stored_capabilities("ws-gone", healed.id()).await, Ok(Some(false)));
    }

    #[tokio::test]
    async fn client_delete_removes_the_capabilities_record() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-del", true).await;
        assert_eq!(mgr.stored_capabilities("ws-del", &id).await, Ok(Some(true)));
        mgr.remove_session("ws-del", &id).await;
        assert_eq!(mgr.stored_capabilities("ws-del", &id).await, Ok(None));
        let healed = mgr.resolve_session("ws-del", &id).await;
        assert!(!mgr.supports_mcp_apps(healed.id()).await, "a deleted session's capabilities are gone");
    }

    #[tokio::test]
    async fn invalidation_leaves_the_capabilities_record() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-keep", true).await;
        mgr.invalidate_workspace_sessions("ws-keep").await;
        assert_eq!(mgr.stored_capabilities("ws-keep", &id).await, Ok(Some(true)));
    }

    #[tokio::test]
    async fn another_workspace_presenting_the_same_id_gets_its_own_session() {
        let mgr = test_manager().await;
        let id = initialized_session(&mgr, "ws-owner", true).await;
        // The id is live, but for ws-owner: ws-other must not run on it.
        let other = mgr.resolve_session("ws-other", &id).await;
        assert!(matches!(other, ResolvedSession::Healed(_)));
        assert_ne!(other.id(), id);
        assert_eq!(mgr.validate_session(other.id()).await.as_deref(), Some("ws-other"));
        // The same stale id presented by two workspaces heals to two different sessions.
        let a = mgr.resolve_session("ws-a", "shared-stale").await;
        let b = mgr.resolve_session("ws-b", "shared-stale").await;
        assert_ne!(a.id(), b.id());
    }

    #[tokio::test]
    async fn new_manager_has_no_sessions() {
        let mgr = test_manager().await;
        assert!(mgr.validate_session("nonexistent").await.is_none());
    }

    #[tokio::test]
    async fn create_and_validate_session() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-1").await;

        let ws = mgr.validate_session(&session_id).await;
        assert_eq!(ws, Some("ws-test-1".to_string()));

        cleanup(&mgr, &[&session_id], &["ws-test-1"]).await;
    }

    /// The normal "no such session" path must stay silent. This is the load-
    /// bearing counterpart to the two tests below: without it, logging
    /// unconditionally on every `None` would pass those tests while making
    /// the ordinary "session expired" case as noisy as a real outage.
    #[tokio::test(flavor = "current_thread")]
    async fn validate_session_absent_does_not_log_error() {
        let mgr = test_manager().await;

        let logs = capture_tracing();

        let result = mgr.validate_session("nonexistent-session").await;

        assert!(result.is_none(), "an absent session should validate to None");

        let error_events = logs.events_at(Level::ERROR);
        assert!(
            error_events.is_empty(),
            "a merely-absent session must not log an error; captured: {:?}",
            logs.events()
        );
    }

    /// A malformed (but present) session payload must return `None` exactly
    /// like an absent session, but unlike the absent case it must log an
    /// `error!` that identifies the data as malformed — and must never leak
    /// the stored payload itself, since `SessionData` is auth material.
    #[tokio::test(flavor = "current_thread")]
    async fn validate_session_malformed_payload_logs_error() {
        let mgr = test_manager().await;
        let session_id = "malformed-session";
        let bogus_payload = r#"{"totally":"not-session-data","secret":"sh-should-not-leak"}"#;

        mgr.kv
            .set(&session_key(session_id), bogus_payload, Some(60))
            .await
            .expect("in-memory KV set should succeed");

        let logs = capture_tracing();

        let result = mgr.validate_session(session_id).await;

        assert!(
            result.is_none(),
            "malformed session data must be treated as invalid, not surfaced to the caller"
        );

        let error_events = logs.events_at(Level::ERROR);
        assert!(
            !error_events.is_empty(),
            "malformed session data must emit an error!-level log; captured: {:?}",
            logs.events()
        );
        assert!(
            error_events.iter().any(|(_, message)| message.contains("malformed")),
            "expected an error log identifying the data as malformed (not merely absent); \
             captured: {:?}",
            logs.events()
        );
        for (_, message) in &error_events {
            assert!(
                !message.contains(bogus_payload) && !message.contains("sh-should-not-leak"),
                "session-data error logs must never contain the stored payload \
                 (SessionData is auth material); got: {message}"
            );
        }

        cleanup(&mgr, &[session_id], &[]).await;
    }

    /// A KV store outage must return `None` — the safe, fail-closed
    /// direction — but must be logged at `error!` so it is distinguishable
    /// from a genuine session expiry. Without this test, a Redis blip would
    /// look identical to every client simply having an expired session, and
    /// nothing would tell an operator the store was unreachable.
    #[tokio::test(flavor = "current_thread")]
    async fn validate_session_kv_error_logs_error() {
        let mgr = MCPSessionManager::new(Arc::new(FailingKVStore));

        let logs = capture_tracing();

        let result = mgr.validate_session("any-session").await;

        assert!(
            result.is_none(),
            "a KV store error must deny access (fail closed), not surface to the caller"
        );

        let error_events = logs.events_at(Level::ERROR);
        assert!(
            !error_events.is_empty(),
            "a KV store error must emit an error!-level log; captured: {:?}",
            logs.events()
        );
    }

    #[tokio::test]
    async fn remove_session_invalidates_it() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-2").await;

        mgr.remove_session("ws-test-2", &session_id).await;
        assert!(mgr.validate_session(&session_id).await.is_none());

        cleanup(&mgr, &[&session_id], &["ws-test-2"]).await;
    }

    #[tokio::test]
    async fn remove_unknown_session_is_noop() {
        let mgr = test_manager().await;
        mgr.remove_session("ws-test", "nonexistent").await; // should not panic
    }

    /// KYO-243: `remove_session`'s `del` used to be `let _ = ...`, silently
    /// leaving a session the user explicitly closed live until TTL. It must
    /// now log a `warn!` when the delete fails — without changing the
    /// fire-and-forget behaviour (the function still returns `()` and does
    /// not panic or propagate the error).
    #[tokio::test(flavor = "current_thread")]
    async fn remove_session_kv_error_logs_warn_on_failed_del() {
        let mgr = MCPSessionManager::new(Arc::new(FailingKVStore));

        let logs = capture_tracing();

        mgr.remove_session("ws-test", "any-session").await; // should not panic

        assert!(
            logs.has_message_containing(Level::WARN, "Failed to delete"),
            "a failed delete during removal must emit a warn!-level log; captured: {:?}",
            logs.events()
        );
    }

    #[tokio::test]
    async fn invalidate_workspace_clears_all_workspace_sessions() {
        let mgr = test_manager().await;
        let s1 = mgr.create_session("ws-test-3").await;
        let s2 = mgr.create_session("ws-test-3").await;
        let s3 = mgr.create_session("ws-test-4").await;

        mgr.invalidate_workspace_sessions("ws-test-3").await;

        assert!(mgr.validate_session(&s1).await.is_none());
        assert!(mgr.validate_session(&s2).await.is_none());
        // Different workspace should be unaffected
        assert_eq!(mgr.validate_session(&s3).await, Some("ws-test-4".to_string()));

        cleanup(&mgr, &[&s1, &s2, &s3], &["ws-test-3", "ws-test-4"]).await;
    }

    #[tokio::test]
    async fn invalidate_empty_workspace_is_noop() {
        let mgr = test_manager().await;
        mgr.invalidate_workspace_sessions("ws-nonexistent").await; // should not panic
    }

    #[tokio::test]
    async fn clone_shares_state() {
        let mgr1 = test_manager().await;
        let mgr2 = mgr1.clone();

        let session_id = mgr1.create_session("ws-test-5").await;
        assert_eq!(
            mgr2.validate_session(&session_id).await,
            Some("ws-test-5".to_string())
        );

        cleanup(&mgr1, &[&session_id], &["ws-test-5"]).await;
    }

    #[tokio::test]
    async fn session_ids_are_unique() {
        let mgr = test_manager().await;
        let s1 = mgr.create_session("ws-test-6").await;
        let s2 = mgr.create_session("ws-test-6").await;
        assert_ne!(s1, s2);

        cleanup(&mgr, &[&s1, &s2], &["ws-test-6"]).await;
    }

    #[tokio::test]
    async fn mcp_apps_support_default_false() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-7").await;
        assert!(!mgr.supports_mcp_apps(&session_id).await);

        cleanup(&mgr, &[&session_id], &["ws-test-7"]).await;
    }

    #[tokio::test]
    async fn set_and_check_mcp_apps_support() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-8").await;

        mgr.set_supports_mcp_apps(&session_id, true).await;
        assert!(mgr.supports_mcp_apps(&session_id).await);

        cleanup(&mgr, &[&session_id], &["ws-test-8"]).await;
    }

    #[tokio::test]
    async fn mcp_apps_support_unknown_session_returns_false() {
        let mgr = test_manager().await;
        assert!(!mgr.supports_mcp_apps("nonexistent").await);
    }

    #[tokio::test]
    async fn set_mcp_apps_support_unknown_session_is_noop() {
        let mgr = test_manager().await;
        mgr.set_supports_mcp_apps("nonexistent", true).await; // should not panic
    }

    /// KYO-243: a KV store error is indistinguishable from "client doesn't
    /// support MCP Apps" by return value alone — `false` stays the correct
    /// fail-closed default, so a Redis blip must not flip this behaviour.
    /// But it must now be logged, so an operator can tell an outage apart
    /// from every client genuinely lacking the capability.
    #[tokio::test(flavor = "current_thread")]
    async fn supports_mcp_apps_kv_error_logs_warn_and_returns_false() {
        let mgr = MCPSessionManager::new(Arc::new(FailingKVStore));

        let logs = capture_tracing();

        let result = mgr.supports_mcp_apps("any-session").await;

        assert!(
            !result,
            "a KV store error must keep the fail-closed `false` default"
        );

        let warn_events = logs.events_at(Level::WARN);
        assert!(
            !warn_events.is_empty(),
            "a KV store error must emit a warn!-level log; captured: {:?}",
            logs.events()
        );
    }

    /// Load-bearing negative counterpart to the test above: a naive
    /// "log unconditionally on a `false`/`None` result" implementation
    /// would pass `supports_mcp_apps_kv_error_logs_warn_and_returns_false`
    /// but would also make the ordinary "session doesn't support MCP Apps"
    /// case as noisy as a real KV outage. Only a genuine store error may log.
    #[tokio::test(flavor = "current_thread")]
    async fn supports_mcp_apps_absent_session_does_not_log_warn() {
        let mgr = test_manager().await;

        let logs = capture_tracing();

        let result = mgr.supports_mcp_apps("nonexistent-session").await;

        assert!(!result, "an absent session does not support MCP Apps");

        let warn_events = logs.events_at(Level::WARN);
        assert!(
            warn_events.is_empty(),
            "a merely-absent session must not log a warning; captured: {:?}",
            logs.events()
        );
    }

    /// KYO-243: `set_supports_mcp_apps`'s initial read used to be
    /// `Err(_) => return`, silently giving up on recording the capability
    /// flag with no trace. It must now log a `warn!` on that read failure.
    #[tokio::test(flavor = "current_thread")]
    async fn set_supports_mcp_apps_kv_error_logs_warn() {
        let mgr = MCPSessionManager::new(Arc::new(FailingKVStore));

        let logs = capture_tracing();

        mgr.set_supports_mcp_apps("any-session", true).await; // should not panic

        let warn_events = logs.events_at(Level::WARN);
        assert!(
            !warn_events.is_empty(),
            "a KV store error while setting MCP Apps support must emit a warn!-level log; captured: {:?}",
            logs.events()
        );
    }

    #[tokio::test]
    async fn set_sse_sender_on_valid_session() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-9").await;

        let (tx, _rx) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&session_id, tx);

        // Session should still be valid
        assert_eq!(
            mgr.validate_session(&session_id).await,
            Some("ws-test-9".to_string())
        );

        cleanup(&mgr, &[&session_id], &["ws-test-9"]).await;
    }

    #[tokio::test]
    async fn set_sse_sender_on_unknown_session_is_noop() {
        let mgr = test_manager().await;
        let (tx, _rx) = mpsc::channel::<String>(8);
        mgr.set_sse_sender("nonexistent", tx); // should not panic
    }

    #[tokio::test]
    async fn notify_sends_to_sse_connections() {
        let mgr = test_manager().await;
        let s1 = mgr.create_session("ws-test-10").await;
        let s2 = mgr.create_session("ws-test-10").await;

        let (tx1, mut rx1) = mpsc::channel::<String>(8);
        let (tx2, mut rx2) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&s1, tx1);
        mgr.set_sse_sender(&s2, tx2);

        mgr.notify_tools_changed("ws-test-10").await;

        let msg1 = rx1.recv().await.expect("should receive notification");
        let msg2 = rx2.recv().await.expect("should receive notification");

        assert!(msg1.contains("notifications/tools/list_changed"));
        assert!(msg2.contains("notifications/tools/list_changed"));

        cleanup(&mgr, &[&s1, &s2], &["ws-test-10"]).await;
    }

    #[tokio::test]
    async fn notify_skips_sessions_without_sse() {
        let mgr = test_manager().await;
        let _s1 = mgr.create_session("ws-test-11").await; // No SSE sender
        let s2 = mgr.create_session("ws-test-11").await;

        let (tx2, mut rx2) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&s2, tx2);

        mgr.notify_tools_changed("ws-test-11").await;

        let msg = rx2.recv().await.expect("should receive notification");
        assert!(msg.contains("notifications/tools/list_changed"));

        cleanup(&mgr, &[&_s1, &s2], &["ws-test-11"]).await;
    }

    #[tokio::test]
    async fn notify_cleans_dead_sse_senders() {
        let mgr = test_manager().await;
        let s1 = mgr.create_session("ws-test-12").await;
        let s2 = mgr.create_session("ws-test-12").await;

        let (tx1, rx1) = mpsc::channel::<String>(8);
        let (tx2, _rx2) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&s1, tx1);
        mgr.set_sse_sender(&s2, tx2);

        // Drop rx1 — tx1 becomes a dead sender
        drop(rx1);

        mgr.notify_tools_changed("ws-test-12").await;

        // Session s1 should still exist in KV store (we only clear the local sender)
        assert!(mgr.validate_session(&s1).await.is_some());
        // Session s2 should still exist
        assert!(mgr.validate_session(&s2).await.is_some());

        cleanup(&mgr, &[&s1, &s2], &["ws-test-12"]).await;
    }

    #[tokio::test]
    async fn notify_no_connections_is_noop() {
        let mgr = test_manager().await;
        // Should not panic or error
        mgr.notify_tools_changed("ws-nonexistent").await;
    }

    #[tokio::test]
    async fn notify_valid_json_rpc() {
        let mgr = test_manager().await;
        let session_id = mgr.create_session("ws-test-13").await;

        let (tx, mut rx) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&session_id, tx);

        mgr.notify_tools_changed("ws-test-13").await;

        let msg = rx.recv().await.unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&msg).unwrap();

        assert_eq!(parsed["jsonrpc"], "2.0");
        assert_eq!(parsed["method"], "notifications/tools/list_changed");
        assert!(parsed.get("id").is_none());

        cleanup(&mgr, &[&session_id], &["ws-test-13"]).await;
    }

    #[tokio::test]
    async fn notify_does_not_affect_other_workspaces() {
        let mgr = test_manager().await;
        let s1 = mgr.create_session("ws-test-14").await;
        let s2 = mgr.create_session("ws-test-15").await;

        let (tx1, mut rx1) = mpsc::channel::<String>(8);
        let (tx2, mut rx2) = mpsc::channel::<String>(8);
        mgr.set_sse_sender(&s1, tx1);
        mgr.set_sse_sender(&s2, tx2);

        mgr.notify_tools_changed("ws-test-14").await;

        // ws-test-14 should receive notification
        let msg = rx1.recv().await.expect("ws-test-14 should receive notification");
        assert!(msg.contains("notifications/tools/list_changed"));

        // ws-test-15 should NOT receive anything
        assert!(
            rx2.try_recv().is_err(),
            "ws-test-15 should not receive notification"
        );

        cleanup(&mgr, &[&s1, &s2], &["ws-test-14", "ws-test-15"]).await;
    }
}
