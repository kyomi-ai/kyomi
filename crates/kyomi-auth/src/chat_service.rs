// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat service — CRUD operations for chat sessions, messages, query cache, and charts.
//!
//! Wire-compatible with Python's `PostgreSQLChatHistoryStore` and the chat router.
//! All functions are stateless and take a DB pool reference (and encryption key
//! where encrypted fields are involved).
//!
//! Encrypted fields: `chat_messages.content` and `chat_messages.extra_metadata`
//! are stored as AES-256-GCM ciphertext in the DB. This service encrypts on
//! write and decrypts on read using the functions from `crate::encryption`.

use chrono::Utc;
use kyomi_core::DbPool;
use kyomi_core::db::in_clause_placeholders;
use kyomi_core::models::Chart;
use serde::{Deserialize, Serialize};

use crate::encryption;
use crate::sync_log_service;
use kyomi_types::CreatedBy;
use kyomi_types::local_agent::ChatBackend;
use kyomi_types::sync::{SyncActionType, entity_types};

// ---------------------------------------------------------------------------
// Message status (KYO-493)
// ---------------------------------------------------------------------------

/// Lifecycle of a `chat_messages` row.
///
/// Matches the `chat_messages.status` CHECK constraint exactly (see the
/// KYO-493 migration) and follows the same explicit-mapping pattern as
/// [`crate::workspace_ai_config::WorkspaceAiProvider`] — an `as_str`/
/// `FromStr` pair, never a free string, at every call site that reads or
/// writes this column.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    /// The agent turn that will fill this row is still running. Only ever
    /// set for the assistant placeholder [`prepare_chat_dispatch`] writes
    /// before the agent is spawned — never for a `user`/`tool` row.
    InProgress,
    /// The row holds its final content — a normal completed turn, or any
    /// row written before this column existed (the migration's default).
    Complete,
    /// The turn that would have filled this row failed — either before the
    /// agent loop started ([`save_agent_error`]) or during it
    /// (`kyomi_agent::execution::execute_agent_chat`'s in-loop failure
    /// path). The row's content is the user-facing error text.
    Error,
    /// The turn was cancelled before producing a final answer. The row's
    /// content is the cancellation notice.
    Cancelled,
    /// Written by the stuck-row sweep ([`sweep_interrupted_rows`], KYO-493
    /// Phase 4): an `in_progress` row whose `owner_instance` process is no
    /// longer running — or which sat `in_progress` past
    /// [`IN_PROGRESS_HARD_TIMEOUT`] — so no run is left that could ever
    /// finalize it. The row keeps whatever partial content the incremental
    /// flushes managed to write.
    Interrupted,
}

impl MessageStatus {
    /// Canonical string form stored in the `status` column. Matches the
    /// CHECK constraint values exactly.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Complete => "complete",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }
}

impl std::str::FromStr for MessageStatus {
    type Err = kyomi_core::Error;

    /// Parse a status string. Matching is case-sensitive — values come from
    /// the DB's own CHECK-constrained column, never user free-text.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "in_progress" => Ok(Self::InProgress),
            "complete" => Ok(Self::Complete),
            "error" => Ok(Self::Error),
            "cancelled" => Ok(Self::Cancelled),
            "interrupted" => Ok(Self::Interrupted),
            other => Err(kyomi_core::Error::Internal(format!(
                "invalid chat_messages.status value: {other:?}"
            ))),
        }
    }
}

// ---------------------------------------------------------------------------
// Response structs
// ---------------------------------------------------------------------------

/// Summary of a session for list endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionListItem {
    pub session_id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub session_type: String,
    pub shared: bool,
    pub shared_at: Option<String>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub message_count: i64,
    pub pinned_count: i64,
    pub unread_count: i64,
    pub created_by: Option<CreatedBy>,
    pub platform_type: Option<String>,
    /// The local agent that answers this chat; `None` for Kyomi's own backend.
    pub chat_backend: Option<String>,
}

/// Full session detail (for get_session / get_session_info).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: String,
    pub title: Option<String>,
    pub model: Option<String>,
    pub shared: bool,
    pub shared_at: Option<String>,
    pub created_by: Option<CreatedBy>,
    pub created_at: Option<String>,
    pub updated_at: Option<String>,
    pub config: Option<serde_json::Value>,
    pub platform_type: Option<String>,
    pub platform_thread_key: Option<String>,
}

/// A UI-visible message (user or final assistant).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageItem {
    pub message_id: String,
    #[serde(rename = "type")]
    pub message_type: String,
    pub content: String,
    pub timestamp: Option<String>,
    pub model: Option<String>,
    pub pinned: bool,
    pub metadata: serde_json::Value,
    pub status: String,
    pub thinking_events: Vec<serde_json::Value>,
    pub token_usage: Option<serde_json::Value>,
    pub current_time_user_tz: Option<String>,
    pub sent_by_user_id: Option<String>,
    pub sent_by: Option<CreatedBy>,
}

// ---------------------------------------------------------------------------
// Internal row types for joined queries
// ---------------------------------------------------------------------------

/// Session row joined with user info (for created_by).
#[derive(Debug, sqlx::FromRow)]
struct SessionWithUserRow {
    // session fields
    session_id: String,
    user_id: String,
    workspace_id: String,
    title: Option<String>,
    model: Option<String>,
    session_type: String,
    #[sqlx(default)]
    shared: bool,
    shared_at: Option<chrono::DateTime<chrono::Utc>>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    config: Option<serde_json::Value>,
    platform_type: Option<String>,
    platform_thread_key: Option<String>,
    chat_backend: Option<String>,
    // joined user fields
    owner_user_id: String,
    owner_display_name: String,
}

/// Aggregate counts row for batch message/pinned counts.
#[derive(Debug, sqlx::FromRow)]
struct SessionCountRow {
    session_id: String,
    message_count: i64,
    pinned_count: i64,
}

/// Message row joined with sender user info.
#[derive(Debug, sqlx::FromRow)]
struct MessageWithSenderRow {
    message_id: String,
    role: String,
    content: String,
    #[sqlx(default)]
    pinned: bool,
    created_at: chrono::DateTime<chrono::Utc>,
    current_time_user_tz: Option<String>,
    extra_metadata: Option<String>,
    sent_by_user_id: Option<String>,
    status: String,
    // Joined sender fields (nullable because assistant msgs have no sender).
    sender_name: Option<String>,
    sender_email: Option<String>,
}

/// Row for unread count calculation.
#[derive(Debug, sqlx::FromRow)]
struct ReadStatusRow {
    session_id: String,
    last_read_message_id: Option<String>,
}

/// Row for last-read timestamp lookup.
#[derive(Debug, sqlx::FromRow)]
struct MessageTimestampRow {
    message_id: String,
    created_at: chrono::DateTime<chrono::Utc>,
}

/// Row for unread count result.
#[derive(Debug, sqlx::FromRow)]
struct UnreadCountRow {
    session_id: Option<String>,
    unread_count: i64,
}

/// Row for owner-scoped session backend lookups.
#[derive(Debug, sqlx::FromRow)]
struct SessionBackendRow {
    session_id: String,
    chat_backend: Option<String>,
}

/// Row for query cache SQL value.
#[derive(Debug, sqlx::FromRow)]
struct QueryCacheRow {
    sql: String,
}

/// Row for scalar created_at timestamp.
#[derive(Debug, sqlx::FromRow)]
struct CreatedAtRow {
    created_at: chrono::DateTime<chrono::Utc>,
}

// Called inside the same transaction that moves a placeholder to the end of
// the conversation. The extra microsecond gives the final answer a strict
// position after all tool rows, even when the clock and DB timestamps tie.
macro_rules! next_terminal_created_at {
    ($tx:ident, $message_id:expr) => {{
        let latest: Option<chrono::DateTime<Utc>> = sqlx::query_scalar(
            "SELECT MAX(created_at) FROM chat_messages \
             WHERE session_id = (SELECT session_id FROM chat_messages WHERE message_id = $1) \
               AND message_id <> $1",
        )
        .bind($message_id)
        .fetch_one(&mut *$tx)
        .await?;
        let now = Utc::now();
        latest.map_or(now, |at| now.max(at + chrono::Duration::microseconds(1)))
    }};
}

// ─── Sync snapshot helpers ────────────────────────────────────────────────────

/// Row shared by every chat-session snapshot query — [`fetch_session_snapshot`]
/// (live broadcast) and [`list_sessions_for_sync`] (bootstrap) — feeding the
/// single [`session_snapshot_json`] builder (KYO-491).
///
/// Timestamps decode straight into `chrono::DateTime<Utc>` rather than via
/// `CAST(... AS TEXT)`: a `CAST` renders differently on Postgres
/// (`2026-08-23 10:15:00+00`) than on SQLite (`2026-08-23 10:15:00.000000`),
/// which is itself a second format divergence, independent of the RFC3339
/// vs. `CAST` divergence between producers that KYO-491 fixes. Decoding to
/// `DateTime<Utc>` and formatting with `.to_rfc3339()` in
/// [`session_snapshot_json`] is backend-independent by construction, and
/// matches the pattern [`SessionWithUserRow`] already uses.
#[derive(Debug, sqlx::FromRow)]
pub(crate) struct SessionSnapshotRow {
    session_id: String,
    pub(crate) user_id: String,
    pub(crate) workspace_id: String,
    title: Option<String>,
    model: Option<String>,
    session_type: String,
    #[sqlx(default)]
    pub(crate) shared: bool,
    shared_at: Option<chrono::DateTime<chrono::Utc>>,
    updated_at: chrono::DateTime<chrono::Utc>,
    created_at: chrono::DateTime<chrono::Utc>,
    display_name: String,
    chat_backend: Option<String>,
}

/// Real, session-level message/pinned counts for a snapshot, from
/// [`fetch_session_counts`].
///
/// `unread_count` is deliberately **not** part of this struct — see the doc
/// comment on [`session_snapshot_json`] for why it can't be.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SessionCounts {
    pub(crate) message_count: i64,
    pub(crate) pinned_count: i64,
}

/// The single JSON shape every chat-session snapshot producer emits
/// (KYO-491): [`write_new_session_sync_entry`]'s `sync_log` write, [`fetch_session_snapshot`]'s
/// live broadcast, and [`list_sessions_for_sync`]'s bootstrap all build their
/// output by calling this function on the same row shape, so the three can
/// no longer drift on field names, timestamp format, or hardcoded values.
///
/// `message_count` / `pinned_count` are real, session-level facts (not
/// per-viewer) and are always taken from `counts`.
///
/// `unread_count` is always emitted as `0` here — it is a property of a
/// *(session, viewer)* pair, not of the session row alone, and none of the
/// three producers know "the viewer" in the general case:
/// `fetch_session_snapshot` broadcasts to a potentially multi-member
/// workspace with no single recipient in mind, and `write_new_session_sync_entry`'s
/// own write is for the creator (for whom `0` is genuinely correct — a session
/// you just created has nothing unread). Computing a real per-viewer value
/// for `list_sessions_for_sync`'s bootstrap (which does have a `user_id`) is
/// left for a follow-up — see this ticket's PR description — so all three
/// stay consistent for now. `SyncStore::upsert_chat_session` (kyomi-ui)
/// preserves an existing session's `unread_count` across updates instead of
/// trusting this field, which is the fallback the ticket allows.
pub(crate) fn session_snapshot_json(row: &SessionSnapshotRow, counts: &SessionCounts) -> serde_json::Value {
    serde_json::json!({
        "session_id": row.session_id,
        "title": row.title,
        "model": row.model,
        "session_type": row.session_type,
        "shared": row.shared,
        "shared_at": row.shared_at.map(|dt| dt.to_rfc3339()),
        "created_at": row.created_at.to_rfc3339(),
        "updated_at": row.updated_at.to_rfc3339(),
        "message_count": counts.message_count,
        "pinned_count": counts.pinned_count,
        "unread_count": 0,
        "created_by": {
            "user_id": row.user_id,
            "display_name": row.display_name,
        },
        "slack_channel_id": null,
        "chat_backend": row.chat_backend,
    })
}

pub(crate) fn session_snapshot_query(is_pg: bool) -> String {
    let bf = kyomi_core::sql_compat::bool_false(is_pg);
    format!(
        r#"SELECT cs.session_id, cs.user_id, cs.workspace_id, cs.title,
                  cs.model, cs.session_type,
                  COALESCE(cs.shared, {bf}) AS shared,
                  cs.shared_at,
                  cs.updated_at,
                  cs.created_at,
                  COALESCE(u.name, u.email, 'Unknown') AS display_name,
                  cs.chat_backend
           FROM chat_sessions cs
           LEFT JOIN users u ON cs.user_id = u.user_id
           WHERE cs.session_id = $1 AND cs.session_type = 'chat'"#
    )
}

/// Build a JSON snapshot for the sync log from a live session row.
///
/// Returns `Ok(Some((workspace_id, snapshot_json)))` if the session exists
/// (and is `session_type = 'chat'`). Returns `Ok(None)` if there is
/// genuinely no such row — a real miss, not a failure. Returns `Err` if the
/// query itself failed (pool exhaustion, dropped connection, decode error,
/// ...). Callers must not collapse `Ok(None)` and `Err` into the same
/// branch: an `Err` means the session may well still be there and the
/// failure is transient and worth logging loudly, while `Ok(None)`
/// verifiably means it is not (KYO-269).
///
/// # Scoping invariant (KYO-202 audit)
///
/// This query is **not** scoped to a requesting user — it trusts `session_id`
/// outright. That is safe only because every current caller supplies a
/// `session_id` that was already verified to belong to (or be shared with)
/// the acting user *before* calling this function — never a raw,
/// unauthorized caller-supplied ID passed straight through:
/// - [`write_new_session_sync_entry`] / [`add_message`] / [`update_session`] are only ever
///   invoked with a `session_id` that is either freshly generated by the
///   callee (a new session/watch-execution session it just created) or was
///   resolved via [`get_session_info`]'s owner-or-shared check earlier in
///   the same request (see `prepare_chat_dispatch`,
///   `copilot_service::prepare_copilot_message`).
/// - `websocket::helpers::broadcast_chat_session_sync` /
///   `broadcast_chat_session_unshare` are only called after the caller
///   (e.g. `share_session` / `unshare_session` server fns) has independently
///   confirmed `chat_sessions.user_id == auth.user_id` for that `session_id`.
///
/// If a new caller is added, it MUST perform an equivalent ownership/sharing
/// check before passing a `session_id` here — this function does not do it
/// for you.
pub async fn fetch_session_snapshot(
    db: &DbPool,
    session_id: &str,
) -> kyomi_core::Result<Option<(String, serde_json::Value)>> {
    let sql = session_snapshot_query(db.is_postgres());

    let row =
        kyomi_core::db_fetch_optional!(db, SessionSnapshotRow, sqlx::AssertSqlSafe(sql), session_id).map_err(|e| {
            kyomi_core::Error::Internal(format!("failed to fetch session snapshot: {e}"))
        })?;

    let Some(row) = row else {
        return Ok(None);
    };

    let counts = fetch_session_counts(db, std::slice::from_ref(&row.session_id))
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to fetch session counts: {e}")))?
        .into_iter()
        .next()
        .map(|c| SessionCounts {
            message_count: c.message_count,
            pinned_count: c.pinned_count,
        })
        .unwrap_or_default();

    let workspace_id = row.workspace_id.clone();
    let json = session_snapshot_json(&row, &counts);
    Ok(Some((workspace_id, json)))
}

/// Fetch the current snapshot for `session_id` via [`fetch_session_snapshot`]
/// and write it to `sync_log` as `action`.
///
/// Shared by every caller that persists a `chat_session` sync_log row
/// derived from live DB state — [`write_new_session_sync_entry`] (`Insert`,
/// the new-session path), [`add_message`] and [`update_session`]
/// (`Update`) — so a delta replay and a bootstrap always see the
/// identical, real snapshot (KYO-491). Best-effort: a
/// fetch/write failure is logged and swallowed rather than surfaced,
/// because a missing sync_log row means "not converged yet" for an offline
/// peer, not a user-visible failure — the same reasoning
/// [`write_shared_sync_log`] documents for the share/unshare transition.
async fn write_session_metadata_sync_log(
    db: &DbPool,
    session_id: &str,
    action: SyncActionType,
    log_context: &str,
) {
    match fetch_session_snapshot(db, session_id).await {
        Ok(Some((workspace_id, snapshot))) => {
            let is_shared = snapshot.get("shared").and_then(|v| v.as_bool()).unwrap_or(false);
            let session_owner = snapshot
                .get("created_by")
                .and_then(|cb| cb.get("user_id"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if let Err(e) = sync_log_service::write_sync_entry(
                db,
                sync_log_service::SyncEntryParams {
                    entity_type: entity_types::CHAT_SESSION,
                    entity_id: session_id,
                    workspace_id: &workspace_id,
                    action,
                    data: Some(snapshot),
                    owner_user_id: session_owner.as_deref(),
                    is_workspace_visible: is_shared,
                },
            )
            .await
            {
                tracing::warn!(
                    error = %e, session_id = %session_id, log_context,
                    "failed to write sync log entry"
                );
            }
        }
        Ok(None) => {
            tracing::warn!(session_id, log_context, "snapshot unavailable; skipping sync log write");
        }
        Err(e) => {
            tracing::error!(
                session_id, error = %e, log_context,
                "snapshot fetch failed; skipping sync log write"
            );
        }
    }
}

/// Fetch session counts for a list of session IDs.
///
/// Uses `= ANY($1)` on Postgres and individual placeholders on SQLite.
async fn fetch_session_counts(
    db: &DbPool,
    session_ids: &[String],
) -> Result<Vec<SessionCountRow>, sqlx::Error> {
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }

    match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            // Postgres: use = ANY($1) with array bind, and FILTER for pinned count
            sqlx::query_as::<_, SessionCountRow>(
                "SELECT \
                   cm.session_id, \
                   COUNT(cm.message_id) AS message_count, \
                   COUNT(cm.message_id) FILTER (WHERE cm.pinned = true) AS pinned_count \
                 FROM chat_messages cm \
                 WHERE cm.session_id = ANY($1) \
                 GROUP BY cm.session_id",
            )
            .bind(session_ids)
            .fetch_all(pg)
            .await
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            // SQLite: use IN clause with individual binds, SUM(CASE) for pinned count
            let (in_clause, _) = in_clause_placeholders(session_ids.len(), 1);
            let sql = format!(
                "SELECT \
                   cm.session_id, \
                   COUNT(cm.message_id) AS message_count, \
                   SUM(CASE WHEN cm.pinned = 1 THEN 1 ELSE 0 END) AS pinned_count \
                 FROM chat_messages cm \
                 WHERE cm.session_id IN {in_clause} \
                 GROUP BY cm.session_id"
            );
            let mut query = sqlx::query_as::<_, SessionCountRow>(sqlx::AssertSqlSafe(sql));
            for sid in session_ids {
                query = query.bind(sid);
            }
            query.fetch_all(sq).await
        }
    }
}

/// Fetch message timestamps for a list of message IDs.
async fn fetch_message_timestamps(
    db: &DbPool,
    message_ids: &[String],
) -> Result<Vec<MessageTimestampRow>, sqlx::Error> {
    if message_ids.is_empty() {
        return Ok(Vec::new());
    }

    match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query_as::<_, MessageTimestampRow>(
                "SELECT message_id, created_at FROM chat_messages WHERE message_id = ANY($1)",
            )
            .bind(message_ids)
            .fetch_all(pg)
            .await
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            let (in_clause, _) = in_clause_placeholders(message_ids.len(), 1);
            let sql = format!(
                "SELECT message_id, created_at FROM chat_messages WHERE message_id IN {in_clause}"
            );
            let mut query = sqlx::query_as::<_, MessageTimestampRow>(sqlx::AssertSqlSafe(sql));
            for mid in message_ids {
                query = query.bind(mid);
            }
            query.fetch_all(sq).await
        }
    }
}

// ---------------------------------------------------------------------------
// Session management
// ---------------------------------------------------------------------------

/// Resolve the LLM model to use for a new session.
///
/// Fallback chain: explicit caller value → `LLM_MODEL` env var → `"unknown"`.
fn resolve_model(model: Option<&str>) -> String {
    model
        .map(|s| s.to_string())
        .or_else(|| kyomi_core::env_vars::var(kyomi_core::env_name!("LLM_MODEL")).ok())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Write a sync-log INSERT entry for a newly created `chat`-type session.
///
/// As of KYO-494, this has exactly one caller: `prepare_chat_dispatch`'s
/// client-generated-id path, right after `create_session_with_id` creates
/// the row. (Before KYO-494, chat sessions were created by a now-deleted
/// `create_session(db, user_id, workspace_id, model) -> Result<String>`
/// that generated its own UUID; this helper was factored out of it and
/// still does the identical INSERT-then-log sequence, just against a
/// caller-supplied id instead of a freshly minted one.)
///
/// This does *not* apply to [`create_session_with_id`]'s other callers
/// (watch executions, copilot sessions), which have never written a sync
/// entry and are left as-is here to avoid changing behavior nobody asked
/// to change.
///
/// As of KYO-491, this routes through [`write_session_metadata_sync_log`] —
/// the same shared builder [`add_message`] and [`update_session`] use —
/// instead of hand-building a partial snapshot. The old inline snapshot
/// carried `user_id`/`workspace_id` (not `ChatSessionItem` fields) and RFC
/// 3339 timestamps, but omitted `model`/`session_type`/`shared`/
/// `message_count`/`pinned_count`/`unread_count`/`created_by`/
/// `slack_channel_id` entirely, so a delta-replayed brand-new session
/// disagreed with `fetch_session_snapshot`'s live broadcast and
/// `list_sessions_for_sync`'s bootstrap on both shape and timestamp format.
/// Re-reading the row this function's caller just inserted (rather than
/// trusting the caller's own timestamp) is what makes the three producers
/// converge on byte-identical output — see
/// `all_three_snapshot_producers_emit_byte_identical_json_for_the_same_session`.
async fn write_new_session_sync_entry(db: &DbPool, session_id: &str) {
    write_session_metadata_sync_log(
        db,
        session_id,
        SyncActionType::Insert,
        "write_new_session_sync_entry",
    )
    .await;
}

/// Validate a client-supplied session id.
///
/// `chat_sessions.session_id` is a free-text primary key, so an arbitrary
/// client string would otherwise become a permanent row identity. Requiring
/// exactly the UUID v4 shape the client is supposed to send (KYO-494) keeps
/// the id space predictable and rejects garbage outright instead of
/// accepting it.
fn validate_client_session_id(id: &str) -> kyomi_core::Result<()> {
    uuid::Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| kyomi_core::Error::BadRequest(format!("Invalid session id: {id}")))
}

/// Create a session with caller-provided ID, title, and session_type.
///
/// Pass `None` for `model` to use the `LLM_MODEL` env var (or the built-in default).
///
/// Uses a plain `INSERT` — never `ON CONFLICT` / upsert. If `session_id`
/// already names a row (whether it belongs to this user, another user, or
/// came from a genuine UUID collision), the primary-key violation below is
/// turned into [`kyomi_core::Error::Conflict`] and the caller must treat
/// that as a hard rejection. Silently overwriting an existing session would
/// be a cross-user session-hijack vector — see KYO-494's `should_handle`
/// fix, which this exists to support: the client-generated session id this
/// function accepts must never be allowed to take over a session it didn't
/// create.
pub async fn create_session_with_id(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
    title: Option<&str>,
    session_type: &str,
    model: Option<&str>,
) -> kyomi_core::Result<()> {
    insert_session(
        db,
        &NewSession {
            user_id,
            workspace_id,
            session_id,
            title,
            session_type,
            model,
            chat_backend: None,
        },
    )
    .await
}

/// [`create_session_with_id`] for a main-chat session that records which backend
/// answers it (`chat_backend`: the local agent's id, `None` for Kyomi's own backend).
pub async fn create_chat_session_with_backend(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
    chat_backend: Option<&str>,
) -> kyomi_core::Result<()> {
    insert_session(
        db,
        &NewSession {
            user_id,
            workspace_id,
            session_id,
            title: None,
            session_type: "chat",
            model: None,
            chat_backend,
        },
    )
    .await
}

struct NewSession<'a> {
    user_id: &'a str,
    workspace_id: &'a str,
    session_id: &'a str,
    title: Option<&'a str>,
    session_type: &'a str,
    model: Option<&'a str>,
    chat_backend: Option<&'a str>,
}

async fn insert_session(db: &DbPool, new: &NewSession<'_>) -> kyomi_core::Result<()> {
    let NewSession {
        user_id,
        workspace_id,
        session_id,
        title,
        session_type,
        model,
        chat_backend,
    } = *new;
    let now = Utc::now();
    let empty_config = serde_json::json!({});
    let model = resolve_model(model);
    let instance_id = uuid::Uuid::new_v4().to_string();

    kyomi_core::db_execute!(
        db,
        "INSERT INTO chat_sessions \
         (session_id, user_id, workspace_id, title, model, session_type, \
          shared, created_at, updated_at, config, chat_backend, session_instance_id) \
         VALUES ($1, $2, $3, $4, $5, $6, \
                 false, $7, $8, $9, $10, $11)",
        session_id,
        user_id,
        workspace_id,
        title,
        &model,
        session_type,
        now,
        now,
        empty_config,
        chat_backend,
        &instance_id
    )
    .map_err(|e| {
        if e.as_database_error().is_some_and(|de| de.is_unique_violation()) {
            kyomi_core::Error::Conflict(format!("session id {session_id} already exists"))
        } else {
            kyomi_core::Error::Internal(format!("failed to create session: {e}"))
        }
    })?;

    Ok(())
}

/// The backend recorded for a chat the user can see (their own, or one shared in
/// the workspace). `None` when there is no such chat: the session does not exist or
/// belongs to someone else, which callers must treat alike so the answer reveals
/// nothing about other users' chats.
pub async fn get_chat_backend(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
) -> kyomi_core::Result<Option<ChatBackend>> {
    let is_pg = db.is_postgres();
    let shared = kyomi_core::sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT chat_backend FROM chat_sessions \
         WHERE session_id = $1 AND workspace_id = $2 \
           AND (user_id = $3 OR shared = {shared})"
    );
    let row = kyomi_core::db_fetch_optional!(
        db,
        (Option<String>,),
        sqlx::AssertSqlSafe(sql),
        session_id,
        workspace_id,
        user_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to read chat backend: {e}")))?;
    Ok(row.map(|(stored,)| ChatBackend::from_stored(stored.as_deref())))
}

/// List sessions for a user, including shared sessions from workspace members.
///
/// Uses batch queries for message/pinned counts to avoid N+1.
/// For shared sessions owned by others, calculates `unread_count` from
/// `conversation_read_status`.
pub async fn get_user_sessions(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    limit: i64,
    offset: i64,
    pinned_only: bool,
    session_type: &str,
) -> kyomi_core::Result<Vec<SessionListItem>> {
    let is_pg = db.is_postgres();
    let bool_true_val = kyomi_core::sql_compat::bool_true(is_pg);

    // Step 1: Fetch sessions (own + shared in workspace), joined with user for created_by.
    let sql = format!(
        r#"SELECT
           cs.session_id, cs.user_id, cs.workspace_id, cs.title, cs.model,
           cs.session_type,
           cs.shared,
           cs.shared_at, cs.created_at, cs.updated_at,
           cs.config, cs.platform_type, cs.platform_thread_key, cs.chat_backend,
           u.user_id AS owner_user_id,
           COALESCE(u.name, u.email) AS owner_display_name
         FROM chat_sessions cs
         JOIN users u ON cs.user_id = u.user_id
         WHERE cs.session_type = $1
           AND (cs.user_id = $2 OR (cs.shared = {bool_true_val} AND cs.workspace_id = $3))
         ORDER BY cs.updated_at DESC
         LIMIT $4 OFFSET $5"#
    );

    let sessions = kyomi_core::db_fetch_all!(
        db,
        SessionWithUserRow,
        sqlx::AssertSqlSafe(sql),
        session_type,
        user_id,
        workspace_id,
        limit,
        offset
    )?;

    if sessions.is_empty() {
        return Ok(Vec::new());
    }

    let session_ids: Vec<String> = sessions.iter().map(|s| s.session_id.clone()).collect();

    // Step 2: Batch query message + pinned counts.
    let counts = fetch_session_counts(db, &session_ids).await?;

    let count_map: std::collections::HashMap<&str, (i64, i64)> = counts
        .iter()
        .map(|c| (c.session_id.as_str(), (c.message_count, c.pinned_count)))
        .collect();

    // Step 3: Load conversation read status for this user (for unread counts).
    let read_statuses = kyomi_core::db_fetch_all!(
        db,
        ReadStatusRow,
        "SELECT session_id, last_read_message_id \
         FROM conversation_read_status \
         WHERE user_id = $1",
        user_id
    )?;

    let read_status_map: std::collections::HashMap<&str, Option<&str>> = read_statuses
        .iter()
        .map(|r| (r.session_id.as_str(), r.last_read_message_id.as_deref()))
        .collect();

    // Step 4: Pre-compute last-read timestamps for unread count calculation.
    let last_read_msg_ids: Vec<String> = read_statuses
        .iter()
        .filter_map(|r| r.last_read_message_id.clone())
        .collect();

    let last_read_timestamps = fetch_message_timestamps(db, &last_read_msg_ids).await?;

    let timestamp_map: std::collections::HashMap<&str, chrono::DateTime<chrono::Utc>> =
        last_read_timestamps
            .iter()
            .map(|t| (t.message_id.as_str(), t.created_at))
            .collect();

    // Step 5: For shared sessions with a last_read timestamp, calculate unread counts.
    let mut unread_queries: Vec<(&str, chrono::DateTime<chrono::Utc>)> = Vec::new();
    let mut never_read_sessions: std::collections::HashSet<&str> = std::collections::HashSet::new();

    for s in &sessions {
        if s.shared && s.user_id != user_id {
            if let Some(last_read_msg_id) = read_status_map
                .get(s.session_id.as_str())
                .copied()
                .flatten()
            {
                if let Some(&ts) = timestamp_map.get(last_read_msg_id) {
                    unread_queries.push((s.session_id.as_str(), ts));
                }
            } else {
                never_read_sessions.insert(s.session_id.as_str());
            }
        }
    }

    // Compute unread counts.
    let mut unread_map: std::collections::HashMap<String, i64> = std::collections::HashMap::new();

    if !unread_queries.is_empty() {
        // For each (session_id, cutoff_ts), count messages created after the cutoff.
        // Postgres can use UNNEST for a single query; SQLite does individual queries.
        match db {
            kyomi_core::db::DbPool::Postgres(pg) => {
                let sids: Vec<String> = unread_queries
                    .iter()
                    .map(|(sid, _)| sid.to_string())
                    .collect();
                let cutoffs: Vec<chrono::DateTime<chrono::Utc>> =
                    unread_queries.iter().map(|(_, ts)| *ts).collect();

                let rows = sqlx::query_as::<_, UnreadCountRow>(
                    "SELECT u.session_id, COUNT(cm.message_id) AS unread_count \
                     FROM UNNEST($1::text[], $2::timestamptz[]) AS u(session_id, cutoff) \
                     JOIN chat_messages cm ON cm.session_id = u.session_id AND cm.created_at > u.cutoff \
                     GROUP BY u.session_id",
                )
                .bind(&sids)
                .bind(&cutoffs)
                .fetch_all(pg)
                .await?;

                for row in rows {
                    if let Some(sid) = row.session_id {
                        unread_map.insert(sid, row.unread_count);
                    }
                }
            }
            kyomi_core::db::DbPool::Sqlite(sq) => {
                // SQLite: individual queries per session (N queries, but N is small)
                for (sid, cutoff) in &unread_queries {
                    let count: i64 = sqlx::query_scalar::<_, i64>(
                        "SELECT COUNT(*) FROM chat_messages \
                         WHERE session_id = $1 AND created_at > $2",
                    )
                    .bind(sid)
                    .bind(cutoff)
                    .fetch_one(sq)
                    .await
                    .unwrap_or(0);
                    if count > 0 {
                        unread_map.insert(sid.to_string(), count);
                    }
                }
            }
        }
    }

    // Step 6: Build result.
    let mut result = Vec::with_capacity(sessions.len());
    for s in &sessions {
        let (message_count, pinned_count) = count_map
            .get(s.session_id.as_str())
            .copied()
            .unwrap_or((0, 0));

        // Skip if pinned_only and no pinned messages.
        if pinned_only && pinned_count == 0 {
            continue;
        }

        let unread_count = if never_read_sessions.contains(s.session_id.as_str()) {
            message_count
        } else {
            unread_map.get(s.session_id.as_str()).copied().unwrap_or(0)
        };

        result.push(SessionListItem {
            session_id: s.session_id.clone(),
            title: s.title.clone(),
            model: s.model.clone(),
            session_type: s.session_type.clone(),
            shared: s.shared,
            shared_at: s.shared_at.map(|dt| dt.to_rfc3339()),
            created_at: Some(s.created_at.to_rfc3339()),
            updated_at: Some(s.updated_at.to_rfc3339()),
            message_count,
            pinned_count,
            unread_count,
            created_by: Some(CreatedBy {
                user_id: s.owner_user_id.clone(),
                display_name: Some(s.owner_display_name.clone()),
                ..Default::default()
            }),
            platform_type: s.platform_type.clone(),
            chat_backend: s.chat_backend.clone(),
        });
    }

    Ok(result)
}

/// Get a single session with user info (for `created_by`).
pub async fn get_session(
    db: &DbPool,
    session_id: &str,
) -> kyomi_core::Result<Option<SessionMetadata>> {
    let row = kyomi_core::db_fetch_optional!(
        db,
        SessionWithUserRow,
        r#"SELECT
           cs.session_id, cs.user_id, cs.workspace_id, cs.title, cs.model,
           cs.session_type,
           cs.shared,
           cs.shared_at, cs.created_at, cs.updated_at,
           cs.config, cs.platform_type, cs.platform_thread_key, cs.chat_backend,
           u.user_id AS owner_user_id,
           COALESCE(u.name, u.email) AS owner_display_name
         FROM chat_sessions cs
         JOIN users u ON cs.user_id = u.user_id
         WHERE cs.session_id = $1"#,
        session_id
    )?;

    Ok(row.map(session_row_to_detail))
}

/// Whether a durable conversation run still exists for its chat. Deleting a
/// chat cascades its run rows away, so a worker still holding a deleted chat's
/// run can tell it must not start an agent for a reused id.
pub async fn conversation_run_exists(
    db: &DbPool,
    session_id: &str,
    run_id: &str,
) -> kyomi_core::Result<bool> {
    let row = kyomi_core::db_fetch_optional!(
        db,
        (String,),
        "SELECT run_id FROM conversation_runs WHERE run_id = $1 AND session_id = $2",
        run_id,
        session_id
    )?;
    Ok(row.is_some())
}

/// Get session with permission check: owner OR shared-in-workspace.
pub async fn get_session_info(
    db: &DbPool,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
) -> kyomi_core::Result<Option<SessionMetadata>> {
    let detail = match get_session(db, session_id).await? {
        Some(d) => d,
        None => return Ok(None),
    };

    match crate::personal_mcp_privacy::authorize_private_read(db, user_id, session_id).await {
        Ok(()) => {},
        Err(kyomi_core::Error::Forbidden(_)) => return Ok(None),
        Err(error) => return Err(error),
    }
    let is_owner = detail.user_id == user_id;
    let is_shared_in_workspace = workspace_id
        .map(|wid| detail.workspace_id == wid && detail.shared)
        .unwrap_or(false);

    if is_owner || is_shared_in_workspace {
        Ok(Some(detail))
    } else {
        Ok(None)
    }
}

/// Get UI-visible messages: user messages + final assistant messages (no tool_calls).
///
/// Decrypts `content` and `extra_metadata`.
pub async fn get_session_messages(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    limit: i64,
) -> kyomi_core::Result<Vec<MessageItem>> {
    // Fetch user messages and assistant messages WITHOUT tool_calls (final responses).
    // tool_calls IS NULL filters out intermediate assistant messages that have tool calls.
    let rows = kyomi_core::db_fetch_all!(
        db,
        MessageWithSenderRow,
        r#"SELECT
           cm.message_id, cm.role, cm.content,
           cm.pinned,
           cm.created_at,
           cm.current_time_user_tz, cm.extra_metadata, cm.sent_by_user_id,
           cm.status,
           u.name AS sender_name, u.email AS sender_email
         FROM chat_messages cm
         LEFT JOIN users u ON cm.sent_by_user_id = u.user_id
         WHERE cm.session_id = $1
           AND (cm.role = 'user' OR (cm.role = 'assistant' AND cm.tool_calls IS NULL))
         ORDER BY cm.created_at ASC
         LIMIT $2"#,
        session_id,
        limit
    )?;

    decode_session_messages(rows, encryption_key)
}

/// Read the chat's messages *before* a turn's run for its prior transcript
/// (KYO-1013, design §4.1).
///
/// Resolves the current run by its assistant placeholder
/// (`current_assistant_message_id`) and returns the earlier user messages and
/// final assistant answers (assistant rows with no tool calls), ordered by
/// `(created_at, message_id)` like the conversation reads. A row is kept only
/// when either:
///
/// - it belongs to an earlier terminal run (submitted before this run by
///   `(queued_at, run_id)` order), regardless of where that run's projection
///   time left it in `created_at` — finishing a turn moves its answer after
///   later turns' placeholders, and a prior answer that finished after this
///   turn was queued is still prior history; or
/// - it belongs to no run at all (a legacy message or a skip-AI user message)
///   and was stored before this run's submission boundary, the current
///   assistant placeholder's original `created_at`.
///
/// The current run's own rows, later-submitted runs' rows in any state (a
/// later queued turn that was cancelled or interrupted still belongs after
/// this run), rows of any other queued/running run, and non-run rows written
/// after this run was submitted (a skip-AI message posted while this turn was
/// queued or starting) are left out. Assistant rows with no text content
/// (empty placeholders and blocks-only rows) are also dropped.
///
/// Content decoding matches [`get_session_messages`]: legacy user metadata
/// prefixes are stripped and a corrupt unrelated row is skipped with a warning
/// instead of failing the whole read. Returns an empty vector when the session
/// has no run matching `current_assistant_message_id` or its placeholder row is
/// gone.
///
/// Call this while the turn's run is active (as `run_turn` does before sending
/// its prompt): the unowned-row boundary is the placeholder's submission-time
/// `created_at`, and a terminal write moves that timestamp forward.
pub async fn get_prior_session_messages(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    current_assistant_message_id: &str,
    limit: i64,
) -> kyomi_core::Result<Vec<MessageItem>> {
    #[derive(sqlx::FromRow)]
    struct CurrentRunRow {
        run_id: String,
        queued_at: Option<i64>,
        boundary: Option<chrono::DateTime<chrono::Utc>>,
    }

    // The placeholder keeps its submission-time `created_at` while the run is
    // active (only a terminal write moves it): it is the stable boundary
    // before which non-run rows belong to earlier history.
    let current = kyomi_core::db_fetch_optional!(
        db,
        CurrentRunRow,
        "SELECT r.run_id, r.queued_at, cm.created_at AS boundary \
         FROM conversation_runs r \
         LEFT JOIN chat_messages cm ON cm.message_id = r.assistant_message_id AND cm.session_id = r.session_id \
         WHERE r.session_id = $1 AND r.assistant_message_id = $2 AND r.request_id IS NOT NULL",
        session_id,
        current_assistant_message_id
    )?;
    let Some(CurrentRunRow {
        run_id,
        queued_at: Some(queued_at),
        boundary: Some(boundary),
    }) = current
    else {
        return Ok(Vec::new());
    };

    let rows = kyomi_core::db_fetch_all!(
        db,
        MessageWithSenderRow,
        r#"SELECT
             cm.message_id, cm.role, cm.content,
             cm.pinned,
             cm.created_at,
             cm.current_time_user_tz, cm.extra_metadata, cm.sent_by_user_id,
             cm.status,
             u.name AS sender_name, u.email AS sender_email
           FROM chat_messages cm
           LEFT JOIN users u ON cm.sent_by_user_id = u.user_id
           WHERE cm.session_id = $1
             AND (cm.role = 'user' OR (cm.role = 'assistant' AND cm.tool_calls IS NULL))
             AND (
               EXISTS (
                 SELECT 1 FROM conversation_runs owner
                  WHERE owner.session_id = $1
                    AND owner.request_id IS NOT NULL
                    AND (owner.user_message_id = cm.message_id OR owner.assistant_message_id = cm.message_id)
                    AND owner.run_id <> $2
                    AND (owner.queued_at < $3 OR (owner.queued_at = $3 AND owner.run_id < $2))
                    AND owner.state NOT IN ('queued', 'running')
               )
               OR (
                 cm.created_at < $4
                 AND NOT EXISTS (
                   SELECT 1 FROM conversation_runs owner
                    WHERE owner.session_id = $1
                      AND owner.request_id IS NOT NULL
                      AND (owner.user_message_id = cm.message_id OR owner.assistant_message_id = cm.message_id)
                 )
               )
             )
           ORDER BY cm.created_at ASC, cm.message_id ASC
           LIMIT $5"#,
        session_id,
        run_id,
        queued_at,
        boundary,
        limit
    )?;

    let messages = decode_session_messages(rows, encryption_key)?;
    Ok(messages
        .into_iter()
        .filter(|message| {
            message.message_type != "assistant" || !message.content.trim().is_empty()
        })
        .collect())
}

/// Server history/export read: permission and content share one statement snapshot.
/// A previously authorized shared reader cannot observe later private output after
/// unsharing/admission. The browser path must not use the trusted-worker reader.
pub async fn get_authorized_session_messages(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    actor: &str,
    workspace: &str,
    limit: i64,
) -> kyomi_core::Result<Vec<MessageItem>> {
    let rows = kyomi_core::db_fetch_all!(db, MessageWithSenderRow,
        "SELECT cm.message_id,cm.role,cm.content,cm.pinned,cm.created_at,cm.current_time_user_tz,cm.extra_metadata,cm.sent_by_user_id,cm.status,u.name AS sender_name,u.email AS sender_email FROM chat_messages cm LEFT JOIN users u ON u.user_id=cm.sent_by_user_id JOIN chat_sessions cs ON cs.session_id=cm.session_id WHERE cm.session_id=$1 AND cs.workspace_id=$3 AND (cs.user_id=$2 OR (COALESCE(cs.shared,FALSE) AND cs.personal_data_owner_id IS NULL)) AND EXISTS (SELECT 1 FROM workspace_users wu JOIN users actor ON actor.user_id=wu.user_id WHERE wu.workspace_id=$3 AND wu.user_id=$2 AND wu.active=TRUE AND actor.active=TRUE) AND (cm.role='user' OR (cm.role='assistant' AND cm.tool_calls IS NULL)) ORDER BY cm.created_at ASC LIMIT $4",
        session_id,actor,workspace,limit)?;
    decode_session_messages(rows, encryption_key)
}

fn decode_session_messages(rows: Vec<MessageWithSenderRow>, encryption_key: &[u8; 32]) -> kyomi_core::Result<Vec<MessageItem>> {
    let mut result = Vec::with_capacity(rows.len());

    for row in rows {
        // Decrypt content — skip messages with corrupt ciphertext rather than
        // failing the entire session load.
        let content = match encryption::decrypt(&row.content, encryption_key) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    message_id = %row.message_id,
                    "Skipping message with corrupt content: {e}"
                );
                continue;
            }
        };

        // Decrypt extra_metadata to JSON (if present).
        let metadata: serde_json::Value = match &row.extra_metadata {
            Some(enc_meta) => match encryption::decrypt_json(enc_meta, encryption_key) {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(
                        message_id = %row.message_id,
                        "Skipping message with corrupt metadata: {e}"
                    );
                    continue;
                }
            },
            None => serde_json::Value::Object(serde_json::Map::new()),
        };

        // Extract fields from metadata.
        let model = metadata
            .get("model")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let thinking_events = metadata
            .get("thinking_events")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let token_usage = metadata.get("token_usage").cloned();

        let sent_by = if let Some(ref sender_user_id) = row.sent_by_user_id {
            let display_name = row
                .sender_name
                .clone()
                .unwrap_or_else(|| row.sender_email.clone().unwrap_or_default());
            Some(CreatedBy {
                user_id: sender_user_id.clone(),
                display_name: Some(display_name),
                ..Default::default()
            })
        } else {
            None
        };

        // Strip the metadata prefix from user messages for UI display.
        // The DB stores the decorated content (e.g. "[source: web, user_local_time: ...] actual message")
        // to preserve LLM prompt cache hits. The UI should see only the raw message.
        let display_content = if row.role == "user" && content.starts_with('[') {
            if let Some(pos) = content.find("] ") {
                // Verify it looks like our metadata prefix (starts with "[source:" or "[user_local_time:")
                let prefix = &content[1..pos];
                if prefix.contains("source:") || prefix.contains("user_local_time:") {
                    content[pos + 2..].to_string()
                } else {
                    content
                }
            } else {
                content
            }
        } else {
            content
        };

        result.push(MessageItem {
            message_id: row.message_id,
            message_type: row.role,
            content: display_content,
            timestamp: Some(row.created_at.to_rfc3339()),
            model,
            pinned: row.pinned,
            metadata,
            status: row.status,
            thinking_events,
            token_usage,
            current_time_user_tz: row.current_time_user_tz,
            sent_by_user_id: row.sent_by_user_id,
            sent_by,
        });
    }

    Ok(result)
}

/// The values of one `chat_messages` INSERT; see [`insert_message_row!`].
struct MessageRow<'a> {
    message_id: &'a str,
    session_id: &'a str,
    role: &'a str,
    encrypted_content: &'a str,
    sent_by_user_id: Option<&'a str>,
    created_at: chrono::DateTime<Utc>,
    current_time_user_tz: Option<&'a str>,
    message_source: Option<&'a str>,
    encrypted_metadata: Option<&'a str>,
    tool_call_id: Option<&'a str>,
    tool_name: Option<&'a str>,
    tool_calls: Option<&'a serde_json::Value>,
    status: &'a str,
}

/// The one `chat_messages` INSERT, run on any sqlx executor — a pool
/// ([`add_message`]) or an open transaction
/// ([`add_assistant_message_with_thinking_details`]).
macro_rules! insert_message_row {
    ($executor:expr, $row:expr) => {{
        let row = &$row;
        sqlx::query(
            "INSERT INTO chat_messages \
             (message_id, session_id, role, content, sent_by_user_id, pinned, \
              created_at, current_time_user_tz, message_source, extra_metadata, \
              tool_call_id, tool_name, tool_calls, status) \
             VALUES ($1, $2, $3, $4, $5, false, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(row.message_id)
        .bind(row.session_id)
        .bind(row.role)
        .bind(row.encrypted_content)
        .bind(row.sent_by_user_id)
        .bind(row.created_at)
        .bind(row.current_time_user_tz)
        .bind(row.message_source)
        .bind(row.encrypted_metadata)
        .bind(row.tool_call_id)
        .bind(row.tool_name)
        .bind(row.tool_calls as Option<&serde_json::Value>)
        .bind(row.status)
        .execute($executor)
        .await
    }};
}

/// Add a message to a session. Encrypts content and metadata before storage.
///
/// `message_source` (`"web"`, `"slack"`, `"mcp"`, `"Kyomi Watch"`, ...) is
/// stored alongside `current_time_user_tz` so `get_agent_messages` can hand
/// both back to `kyomi_agent::adapter::db_message_to_agent_message`, which
/// reconstructs the `[source: X, user_local_time: Y]` prefix
/// `agent.chat()`'s `build_metadata_prefix` builds for the live LLM call
/// (KYO-506). Pass `None` when the caller has no source to record — in
/// particular, `ChatAgentAdapter::persist_after_chat` must keep passing
/// `None` here: its stored `content` already carries the prefix as literal
/// text (baked in by `agent.chat()` before persistence), so reconstructing
/// on top of that would double it.
///
/// `status` is written at INSERT time — see [`MessageStatus`]. Every caller
/// must pass one explicitly (no default): almost always
/// [`MessageStatus::Complete`], since almost every `add_message` call is
/// writing a row that's already finished (a stored user turn, a completed
/// assistant/tool message from `persist_after_chat`, a watch's logged
/// prompt/response, ...). The one exception is an error-fallback INSERT
/// (`save_agent_error`, `copilot_service::handle_copilot_agent_error`) —
/// those pass [`MessageStatus::Error`], so a pre-loop failure that reaches
/// this INSERT (because no placeholder existed to UPDATE instead) is never
/// left mislabeled `complete`. Passing `status` here — rather than
/// INSERTing and then issuing a second `update_message` call to correct
/// it — avoids exactly the extra write (and the window where a concurrent
/// reader could see the wrong status) that this alternative would
/// otherwise require.
///
/// Returns the message_id. A thin wrapper over [`insert_message`] for callers
/// that pass the fields one by one.
#[allow(clippy::too_many_arguments)]
pub async fn add_message(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    role: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    message_id: Option<&str>,
    current_time_user_tz: Option<&str>,
    message_source: Option<&str>,
    sent_by_user_id: Option<&str>,
    tool_call_id: Option<&str>,
    tool_name: Option<&str>,
    tool_calls: Option<&serde_json::Value>,
    status: MessageStatus,
) -> kyomi_core::Result<String> {
    let message = NewMessage {
        role,
        content,
        metadata,
        message_id,
        current_time_user_tz,
        message_source,
        sent_by_user_id,
        tool_call_id,
        tool_name,
        tool_calls,
        status,
    };
    insert_message(db, encryption_key, session_id, &message, None).await
}

/// A message to insert; the fields of [`add_message`].
pub struct NewMessage<'a> {
    pub role: &'a str,
    pub content: &'a str,
    pub metadata: Option<&'a serde_json::Value>,
    pub message_id: Option<&'a str>,
    pub current_time_user_tz: Option<&'a str>,
    pub message_source: Option<&'a str>,
    pub sent_by_user_id: Option<&'a str>,
    pub tool_call_id: Option<&'a str>,
    pub tool_name: Option<&'a str>,
    pub tool_calls: Option<&'a serde_json::Value>,
    pub status: MessageStatus,
}

/// Insert a message, with the provider's verbatim blocks for it (KYO-969) in the
/// same transaction when given, so a message never exists with half of its replay
/// state. Returns the message id.
pub async fn insert_message(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    message: &NewMessage<'_>,
    provider_content: Option<&serde_json::Value>,
) -> kyomi_core::Result<String> {
    let NewMessage {
        role, content, metadata, message_id, current_time_user_tz, message_source, sent_by_user_id,
        tool_call_id, tool_name, tool_calls, status,
    } = *message;
    let msg_id = message_id
        .map(|s| s.to_string())
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let now = Utc::now();

    // Encrypt content.
    let encrypted_content = encryption::encrypt(content, encryption_key)?;

    // Encrypt metadata (if present).
    let encrypted_metadata: Option<String> = match metadata {
        Some(m) => Some(encryption::encrypt_json(m, encryption_key)?),
        None => None,
    };

    // Insert the message and its provider blocks in one transaction.
    let row = MessageRow {
        message_id: &msg_id,
        session_id,
        role,
        encrypted_content: &encrypted_content,
        sent_by_user_id,
        created_at: now,
        current_time_user_tz,
        message_source,
        encrypted_metadata: encrypted_metadata.as_deref(),
        tool_call_id,
        tool_name,
        tool_calls,
        status: status.as_str(),
    };
    let protected = provider_content
        .map(|blocks| encryption::protect_json_field(blocks, encryption_key))
        .transpose()?;
    macro_rules! insert_in_transaction {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            insert_message_row!(&mut *tx, row)?;
            if let Some(protected) = &protected {
                sqlx::query(PROVIDER_CONTENT_UPSERT_SQL)
                    .bind(&msg_id)
                    .bind(protected)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok::<(), sqlx::Error>(())
        }};
    }
    match db {
        DbPool::Postgres(pool) => insert_in_transaction!(pool),
        DbPool::Sqlite(pool) => insert_in_transaction!(pool),
    }
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to add message: {e}")))?;

    touch_session_after_message(db, session_id, now).await?;

    Ok(msg_id)
}

/// Bump the session's `updated_at` and write its sync-log entry after a
/// message was added (shared by [`add_message`] and
/// [`add_assistant_message_with_thinking_details`]).
async fn touch_session_after_message(
    db: &DbPool,
    session_id: &str,
    now: chrono::DateTime<Utc>,
) -> kyomi_core::Result<()> {
    kyomi_core::db_execute!(
        db,
        "UPDATE chat_sessions SET updated_at = $1 WHERE session_id = $2",
        now,
        session_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to update session timestamp: {e}")))?;

    // Sync log for the session metadata update — real counts, RFC3339
    // timestamps, populated created_by (KYO-491).
    write_session_metadata_sync_log(db, session_id, SyncActionType::Update, "add_message").await;
    Ok(())
}

/// Update message content, metadata, and/or status (re-encrypts content and
/// metadata; `status` is stored in the clear — see [`MessageStatus`]).
///
/// `status` is the terminal-state writer for the assistant placeholder
/// [`prepare_chat_dispatch`] pre-inserts (KYO-493) — `execute_agent_chat`
/// calls this with `Some(MessageStatus::Complete/Error/Cancelled)` once a
/// turn's outcome is known, and [`save_agent_error`] calls it with
/// `Some(MessageStatus::Error)` for a pre-loop failure. Every other caller
/// (metadata attachment, user content edits) passes `None`, leaving
/// whatever status the row already has untouched.
pub async fn update_message(
    db: &DbPool,
    encryption_key: &[u8; 32],
    message_id: &str,
    content: Option<&str>,
    metadata: Option<&serde_json::Value>,
    status: Option<MessageStatus>,
) -> kyomi_core::Result<bool> {
    // Dynamic SQL — cannot use dispatch macros
    let mut set_parts: Vec<String> = Vec::new();
    let mut param_idx = 2u32; // $1 = message_id

    if content.is_some() {
        set_parts.push(format!("content = ${param_idx}"));
        param_idx += 1;
    }
    if metadata.is_some() {
        set_parts.push(format!("extra_metadata = ${param_idx}"));
        param_idx += 1;
    }
    if status.is_some() {
        set_parts.push(format!("status = ${param_idx}"));
        param_idx += 1;
    }
    let move_terminal_assistant = status.is_some_and(|s| s != MessageStatus::InProgress);
    if move_terminal_assistant {
        // Only the first terminal transition moves a dispatch-time assistant
        // placeholder. A repeated status write must not reorder old history.
        set_parts.push(format!(
            "created_at = CASE WHEN role = 'assistant' AND status = 'in_progress' \
             THEN ${param_idx} ELSE created_at END"
        ));
    }

    if set_parts.is_empty() {
        return Ok(false);
    }

    let sql = format!(
        "UPDATE chat_messages SET {} WHERE message_id = $1 AND NOT EXISTS (SELECT 1 FROM conversation_runs r WHERE r.assistant_message_id=chat_messages.message_id AND r.request_id IS NOT NULL)",
        set_parts.join(", ")
    );

    // Dynamic SQL — encrypt fields before binding so both arms are identical.
    let encrypted_content: Option<String> = match content {
        Some(c) => Some(encryption::encrypt(c, encryption_key)?),
        None => None,
    };
    let encrypted_metadata_dyn: Option<String> = match metadata {
        Some(m) => Some(encryption::encrypt_json(m, encryption_key)?),
        None => None,
    };
    let status_str: Option<&'static str> = status.map(|s| s.as_str());
    // Text rewritten outside a successful completion (a user edit, or an error /
    // cancel notice on the placeholder) invalidates the provider blocks stored for
    // the old text: they would override the new text on replay (KYO-969). The
    // delete is in the update's own transaction, so a failure cannot leave the new
    // text with the old blocks.
    let clear_blocks = content.is_some() && status != Some(MessageStatus::Complete);
    macro_rules! update_in_transaction {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let created_at = if move_terminal_assistant {
                Some(next_terminal_created_at!(tx, message_id))
            } else {
                None
            };
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(message_id);
            if let Some(ref enc) = encrypted_content {
                query = query.bind(enc);
            }
            if let Some(ref enc) = encrypted_metadata_dyn {
                query = query.bind(enc);
            }
            if let Some(s) = status_str {
                query = query.bind(s);
            }
            if let Some(at) = created_at {
                query = query.bind(at);
            }
            let rows = query.execute(&mut *tx).await?.rows_affected();
            if rows > 0 && clear_blocks {
                sqlx::query(PROVIDER_CONTENT_DELETE_SQL).bind(message_id).execute(&mut *tx).await?;
            }
            tx.commit().await?;
            Ok::<u64, sqlx::Error>(rows)
        }};
    }
    let rows_affected = match db {
        DbPool::Postgres(pool) => update_in_transaction!(pool),
        DbPool::Sqlite(pool) => update_in_transaction!(pool),
    }
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to update message: {e}")))?;
    Ok(rows_affected > 0)
}

/// Row shape for [`get_message_status`].
#[derive(Debug, sqlx::FromRow)]
struct MessageStatusRow {
    status: String,
    owner_instance: Option<String>,
}

/// Read a message's `status` and `owner_instance` columns (KYO-493).
///
/// Returns `None` if no row exists for `message_id`. Used by this module's
/// own tests to confirm what the placeholder-insert and terminal-state
/// writers actually persisted; the eventual stuck-row sweep (KYO-493 Phase
/// 4) needs the same read for `status = 'in_progress'` rows.
pub async fn get_message_status(
    db: &DbPool,
    message_id: &str,
) -> kyomi_core::Result<Option<(MessageStatus, Option<String>)>> {
    let row = kyomi_core::db_fetch_optional!(
        db,
        MessageStatusRow,
        "SELECT status, owner_instance FROM chat_messages WHERE message_id = $1",
        message_id
    )?;
    match row {
        Some(r) => {
            let status = r.status.parse::<MessageStatus>()?;
            Ok(Some((status, r.owner_instance)))
        }
        None => Ok(None),
    }
}

/// Hard-timeout age bound for `in_progress` rows (the "hard-timeout age
/// bound" half of KYO-493 Phase 4 — see the KYO-493 migration's column
/// comment).
///
/// Every agent run already hard-times-out on its own well under this bound
/// (`max_duration`: 15 minutes for chat
/// (`crates/kyomi-ui/src/server_fns/chat.rs`'s `AgentExecutionConfig`),
/// 10 for Slack, 3 for copilot). A row still `in_progress` this long
/// after creation is therefore treated as dead: its run was stopped at
/// that ceiling and failed to write its terminal status, its process died
/// under it, or the run wedged past every iteration check and this age
/// bound is the hard timeout that finally cuts it off. (The ceiling is
/// checked between iterations rather than imposed as a hard timer, so a
/// single wedged call can outlive it — the age bound is what caps that
/// case too.) One hour keeps a 4x margin over the longest ceiling so the
/// bound can never race a slow but legitimate final write.
pub const IN_PROGRESS_HARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Sweep `in_progress` rows that can no longer be live and reclassify them
/// `interrupted` (KYO-493 Phase 4 — the stuck-row sweep the KYO-493
/// migration reserved [`MessageStatus::Interrupted`] for).
///
/// Two clauses, matching the migration's spec:
///
/// * **This instance's own rows** (`owner_instance = $owner_instance`):
///   rows left behind by this process's own previous incarnation (startup
///   sweep) or by runs this process is being shut down on (graceful-shutdown
///   sweep). Deliberately no age test on this clause — but the premise
///   behind that ("nothing this identity owns can still be running") is
///   discharged at the call sites, not enforced here: `apps/server`'s
///   startup sweep runs only after its listener has bound, so the previous
///   incarnation of its `"{HOSTNAME}:{PORT}"` identity (see
///   [`kyomi_core::resolve_process_instance`]) is already gone and this one
///   is not yet serving, and its shutdown sweep runs after serving has
///   stopped and the schedulers drained. What this function does enforce is
///   the identity boundary: one local instance's sweep never touches
///   another's rows — a worktree server booting on `:3100` only ever sweeps
///   rows stamped `"{HOSTNAME}:3100"`, never dev.kyomi.ai's. The one
///   identity whose exclusivity this crate cannot see is `"desktop"`: it
///   assumes a single personal-mode process at a time (see
///   [`kyomi_core::resolve_process_instance`]), which no code here
///   enforces — two concurrent desktop processes sharing a `DATA_DIR`
///   would let the second one's sweep interrupt the first one's live
///   rows.
/// * **Rows past the hard-timeout age bound** (`created_at` older than
///   `hard_timeout`, any owner): a row whose owning process died without
///   ever restarting is observable only through age. The bound
///   ([`IN_PROGRESS_HARD_TIMEOUT`] at every production call site) is
///   chosen to never race a live run — see that constant's doc.
///
/// Rows already in a terminal status (`complete` / `error` / `cancelled` /
/// `interrupted`) are never touched, whatever their age. Returns how many
/// rows were reclassified.
///
/// Call sites: `apps/server/src/main.rs` and `apps/desktop/src/main.rs`,
/// each once at startup and once during graceful shutdown, always with
/// this process's own `process_instance` identity. Best-effort at those
/// call sites by design — a sweep failure must not take the server down;
/// the next boot or the age bound catches whatever was missed.
pub async fn sweep_interrupted_rows(
    db: &DbPool,
    owner_instance: &str,
    hard_timeout: std::time::Duration,
) -> kyomi_core::Result<u64> {
    let cutoff = Utc::now()
        - chrono::Duration::from_std(hard_timeout)
            .map_err(|e| kyomi_core::Error::Internal(format!("invalid hard timeout: {e}")))?;
    let rows = kyomi_core::db_execute!(
        db,
        "UPDATE chat_messages SET status = $1 \
         WHERE status = 'in_progress' \
           AND NOT EXISTS (SELECT 1 FROM conversation_runs r WHERE r.assistant_message_id=chat_messages.message_id AND r.request_id IS NOT NULL) \
           AND (owner_instance = $2 OR created_at < $3)",
        MessageStatus::Interrupted.as_str(),
        owner_instance,
        cutoff
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to sweep interrupted rows: {e}")))?;
    Ok(rows.rows_affected())
}

/// Update session title, model, and/or config.
pub async fn update_session(
    db: &DbPool,
    session_id: &str,
    title: Option<&str>,
    model: Option<&str>,
    config: Option<&serde_json::Value>,
) -> kyomi_core::Result<bool> {
    // Dynamic SQL — cannot use dispatch macros
    let now = Utc::now();
    let mut set_parts: Vec<String> = Vec::new();
    let mut param_idx = 2u32; // $1 = session_id

    if title.is_some() {
        set_parts.push(format!("title = ${param_idx}"));
        param_idx += 1;
    }
    if model.is_some() {
        set_parts.push(format!("model = ${param_idx}"));
        param_idx += 1;
    }
    if config.is_some() {
        set_parts.push(format!("config = ${param_idx}"));
        param_idx += 1;
    }

    set_parts.push(format!("updated_at = ${param_idx}"));

    let sql = format!(
        "UPDATE chat_sessions SET {} WHERE session_id = $1",
        set_parts.join(", ")
    );

    let rows_affected = kyomi_core::db_with_pool!(db, |p| {
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(session_id);
        if let Some(t) = title {
            query = query.bind(t);
        }
        if let Some(m) = model {
            query = query.bind(m);
        }
        if let Some(c) = config {
            query = query.bind(c);
        }
        query = query.bind(now);
        query.execute(p).await.map(|r| r.rows_affected())
    })
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to update session: {e}")))?;

    // Sync log — real counts, RFC3339 timestamps, populated created_by (KYO-491).
    if rows_affected > 0 {
        write_session_metadata_sync_log(db, session_id, SyncActionType::Update, "update_session")
            .await;
    }

    Ok(rows_affected > 0)
}

/// Convenience: update session title only.
pub async fn update_session_title(
    db: &DbPool,
    session_id: &str,
    title: &str,
) -> kyomi_core::Result<bool> {
    update_session(db, session_id, Some(title), None, None).await
}

/// Flip a chat session's `shared` flag and persist the matching `sync_log`
/// entry/entries (see [`write_shared_sync_log`]) so an offline workspace
/// member converges to the new visibility state on their next delta sync
/// even when the live broadcast
/// (`websocket::helpers::broadcast_chat_session_sync` /
/// `broadcast_chat_session_unshare`) never reaches them.
///
/// Callers (`share_session` / `unshare_session` server fns) keep their own
/// ownership check and, for unshare, the Slack-channel guard — this
/// function owns only the `UPDATE` statement (both directions, including
/// `shared_at`) and the sync_log write. Returns whether a row was actually
/// updated.
pub async fn set_session_shared(
    db: &DbPool,
    session_id: &str,
    shared: bool,
) -> kyomi_core::Result<bool> {
    let is_pg = db.is_postgres();

    let rows_affected = if shared {
        let true_lit = kyomi_core::sql_compat::bool_true(is_pg);
        let now = Utc::now();
        let sql = format!(
            "UPDATE chat_sessions SET shared = {true_lit}, shared_at = $1 WHERE session_id = $2 AND personal_data_owner_id IS NULL"
        );
        kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), now, session_id)
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to share session: {e}")))?
            .rows_affected()
    } else {
        let false_lit = kyomi_core::sql_compat::bool_false(is_pg);
        let sql = format!(
            "UPDATE chat_sessions SET shared = {false_lit}, shared_at = NULL WHERE session_id = $1"
        );
        kyomi_core::db_execute!(db, sqlx::AssertSqlSafe(sql), session_id)
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to unshare session: {e}")))?
            .rows_affected()
    };

    if rows_affected == 0 {
        return Ok(false);
    }

    write_shared_sync_log(db, session_id, shared).await;

    Ok(true)
}

/// Persist the `sync_log` row(s) for a chat session share/unshare
/// transition, so an offline workspace member converges to the
/// post-transition visibility on their next delta sync
/// (`sync_log_service::get_entries_since`) even though the live broadcast
/// never reached them.
///
/// Mirrors `collection_service::write_visibility_sync_log` (KYO-238),
/// which solved the identical shape for dashboards — see that function's
/// doc comment for the full rationale behind the `is_workspace_visible`
/// values below; the same reasoning applies verbatim to chat sessions.
///
/// Sharing (`shared = true`) writes one `Update` row, fresh snapshot,
/// `is_workspace_visible: true` — every member's delta picks it up,
/// including the owner's own (a harmless idempotent re-apply of a
/// snapshot they already have).
///
/// Unsharing (`shared = false`) writes two rows, **atomically, in one
/// transaction** (via `sync_log_service::write_sync_entries_in_transaction`),
/// in order:
/// 1. `Delete`, `data: None`, `is_workspace_visible: true`. `true` is not
///    a mistake for a row about to go private: it is the row's OLD
///    (pre-transition) state, and `get_entries_since` only admits a row
///    when `is_workspace_visible = TRUE OR owner_user_id = requester` — a
///    `false` row here would be invisible to every non-owner and the
///    eviction would never reach an offline member.
/// 2. `Update`, `data: Some(fresh snapshot)`, `is_workspace_visible:
///    false`, scoped to the owner via `owner_user_id`. Applied *after*
///    the Delete in `sync_id` order, so the owner's own delta ends with
///    the session intact instead of self-evicted by row 1.
///
/// The transaction matters because these two rows are not independently
/// self-consistent: if only the `Delete` half landed (a transient error
/// between the two sequential inserts is entirely plausible), that row
/// alone is workspace-visible and would evict the *owner's own* cache on
/// their own next delta, with no compensating `Update` ever arriving.
/// Wrapping both in one transaction restores the ordinary, recoverable
/// failure mode: no rows at all means "not converged yet", not "converged
/// to the wrong state".
///
/// Never writes an `Update`/`Insert`-type row with `data: None` — that is
/// the wire protocol's Delete signal (KYO-218/KYO-245). If the snapshot
/// can't be fetched, the write is skipped entirely and logged — `warn` for
/// a genuine miss, `error` for a query failure (KYO-269) — since either way
/// a missing sync_log row means "not converged yet", which is the only safe
/// failure mode here.
async fn write_shared_sync_log(db: &DbPool, session_id: &str, shared: bool) {
    let snapshot_result = fetch_session_snapshot(db, session_id).await;
    let (workspace_id, snapshot) = match snapshot_result {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            tracing::warn!(
                session_id,
                "chat session visibility sync log: snapshot unavailable; skipping write"
            );
            return;
        }
        Err(e) => {
            tracing::error!(
                session_id,
                error = %e,
                "chat session visibility sync log: snapshot fetch failed; skipping write"
            );
            return;
        }
    };

    let owner_user_id = snapshot
        .get("created_by")
        .and_then(|cb| cb.get("user_id"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    let Some(owner_user_id) = owner_user_id else {
        tracing::warn!(
            session_id,
            "chat session visibility sync log: snapshot missing owner user id; skipping write"
        );
        return;
    };

    let update_entry = sync_log_service::SyncEntryParams {
        entity_type: entity_types::CHAT_SESSION,
        entity_id: session_id,
        workspace_id: &workspace_id,
        action: SyncActionType::Update,
        data: Some(snapshot),
        owner_user_id: Some(&owner_user_id),
        is_workspace_visible: shared,
    };

    let result = if shared {
        sync_log_service::write_sync_entries_in_transaction(db, std::slice::from_ref(&update_entry))
            .await
    } else {
        let delete_entry = sync_log_service::SyncEntryParams {
            entity_type: entity_types::CHAT_SESSION,
            entity_id: session_id,
            workspace_id: &workspace_id,
            action: SyncActionType::Delete,
            data: None,
            owner_user_id: Some(&owner_user_id),
            is_workspace_visible: true,
        };
        sync_log_service::write_sync_entries_in_transaction(db, &[delete_entry, update_entry])
            .await
    };

    if let Err(e) = result {
        tracing::warn!(
            error = %e, session_id,
            "failed to write chat session visibility sync log entries"
        );
    }
}

/// Delete a session (owner + optional workspace check, cascades messages).
/// Identity of one `chat_sessions` row. `instance_id` is generated when the
/// row is created and never changes, so deletion can target the exact row its
/// caller observed even if a new chat later reuses the session id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionIdentity {
    pub session_id: String,
    pub instance_id: String,
}

/// Outcome of a delete bound to a [`SessionIdentity`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeleteOutcome {
    Deleted,
    /// No row with that id currently exists for this owner/workspace.
    NotFound,
    /// The id exists but now belongs to a different row instance.
    Changed,
}

/// Read one chat row's identity, globally (no owner filter), or `None` when no
/// row has that id.
pub async fn get_session_identity(
    db: &DbPool,
    session_id: &str,
) -> kyomi_core::Result<Option<SessionIdentity>> {
    let row: Option<(String, String)> = kyomi_core::db_fetch_optional!(
        db,
        (String, String),
        "SELECT session_id, session_instance_id FROM chat_sessions WHERE session_id = $1",
        session_id
    )?;
    Ok(row.map(|(session_id, instance_id)| SessionIdentity {
        session_id,
        instance_id,
    }))
}

/// Read the identities of the subset of `session_ids` that currently exist,
/// globally, in one query.
pub async fn get_session_identities(
    db: &DbPool,
    session_ids: &[String],
) -> kyomi_core::Result<std::collections::HashMap<String, SessionIdentity>> {
    if session_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let rows: Vec<(String, String)> = match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query_as(
                "SELECT session_id, session_instance_id FROM chat_sessions \
                 WHERE session_id = ANY($1)",
            )
            .bind(session_ids)
            .fetch_all(pg)
            .await?
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            let (in_clause, _) = in_clause_placeholders(session_ids.len(), 1);
            let sql = format!(
                "SELECT session_id, session_instance_id FROM chat_sessions \
                 WHERE session_id IN {in_clause}"
            );
            let mut query = sqlx::query_as::<_, (String, String)>(sqlx::AssertSqlSafe(sql));
            for sid in session_ids {
                query = query.bind(sid);
            }
            query.fetch_all(sq).await?
        }
    };
    Ok(rows
        .into_iter()
        .map(|(session_id, instance_id)| {
            (
                session_id.clone(),
                SessionIdentity {
                    session_id,
                    instance_id,
                },
            )
        })
        .collect())
}

/// Delete a chat session and its messages if it is still owned by `user_id`
/// in `workspace_id` (the caller's ownership check). Returns whether a row was
/// deleted.
pub async fn delete_session(
    db: &DbPool,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
) -> kyomi_core::Result<bool> {
    Ok(delete_session_inner(db, user_id, session_id, workspace_id, None).await?
        == SessionDeleteOutcome::Deleted)
}

/// Delete the exact chat row captured in `expected`, and its messages. If the
/// same session id now belongs to a different row instance, nothing of the new
/// row is touched and [`SessionDeleteOutcome::Changed`] is returned.
pub async fn delete_session_if_identity(
    db: &DbPool,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
    expected: &SessionIdentity,
) -> kyomi_core::Result<SessionDeleteOutcome> {
    if expected.session_id != session_id {
        return Err(kyomi_core::Error::Internal(
            "session identity does not match the requested session id".to_string(),
        ));
    }
    delete_session_inner(db, user_id, session_id, workspace_id, Some(expected)).await
}

async fn delete_session_inner(
    db: &DbPool,
    user_id: &str,
    session_id: &str,
    workspace_id: Option<&str>,
    expected: Option<&SessionIdentity>,
) -> kyomi_core::Result<SessionDeleteOutcome> {
    // Verify ownership before deleting, and compare the row identity when the
    // caller supplied one.
    let session_row: Option<(String, String)> = if let Some(wid) = workspace_id {
        kyomi_core::db_fetch_optional!(
            db,
            (String, String),
            "SELECT session_id, session_instance_id FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2 AND workspace_id = $3",
            session_id,
            user_id,
            wid
        )?
    } else {
        kyomi_core::db_fetch_optional!(
            db,
            (String, String),
            "SELECT session_id, session_instance_id FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2",
            session_id,
            user_id
        )?
    };

    let Some((_, current_instance_id)) = session_row else {
        return Ok(SessionDeleteOutcome::NotFound);
    };
    if let Some(expected) = expected
        && expected.instance_id != current_instance_id
    {
        return Ok(SessionDeleteOutcome::Changed);
    }

    // Resolve workspace_id BEFORE deletion so the sync log entry has it even
    // when the caller passes workspace_id=None. Only `workspace_id` itself is
    // needed here (KYO-381), and an error must propagate as retryable before
    // any destructive statement runs.
    let resolved_wid: Option<String> = match workspace_id {
        Some(w) => Some(w.to_string()),
        None => kyomi_core::db_fetch_optional!(
            db,
            (String,),
            "SELECT workspace_id FROM chat_sessions WHERE session_id = $1",
            session_id
        )?
        .map(|(wid,)| wid),
    };

    // Capture visibility before EITHER delete (KYO-313 / KYO-354): the session
    // row is gone after DELETE, so `shared` is unrecoverable, and a failed read
    // must abort before the message delete.
    let is_pg = db.is_postgres();
    let bf = kyomi_core::sql_compat::bool_false(is_pg);
    let shared_sql = format!(
        "SELECT COALESCE(shared, {bf}) AS shared FROM chat_sessions WHERE session_id = $1"
    );
    let was_shared: bool = kyomi_core::db_fetch_optional!(db, (bool,), sqlx::AssertSqlSafe(shared_sql), session_id)?
        .map(|(s,)| s)
        .unwrap_or(false);

    // Delete messages first (explicit cascade for safety, matching Python).
    // With a bound identity, the condition means a new row reusing the id is
    // never touched.
    match expected {
        None => {
            kyomi_core::db_execute!(
                db,
                "DELETE FROM chat_messages WHERE session_id = $1",
                session_id
            )
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to delete messages: {e}")))?;
        }
        Some(SessionIdentity { instance_id, .. }) => {
            kyomi_core::db_execute!(
                db,
                "DELETE FROM chat_messages WHERE session_id = $1 \
                 AND EXISTS (SELECT 1 FROM chat_sessions \
                             WHERE session_id = $1 AND session_instance_id = $2)",
                session_id,
                instance_id
            )
            .map_err(|e| kyomi_core::Error::Internal(format!("failed to delete messages: {e}")))?;
        }
    }

    // Delete the session, still bound to the expected row instance.
    let result = match (workspace_id, expected) {
        (Some(wid), None) => kyomi_core::db_execute!(
            db,
            "DELETE FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2 AND workspace_id = $3",
            session_id,
            user_id,
            wid
        ),
        (None, None) => kyomi_core::db_execute!(
            db,
            "DELETE FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2",
            session_id,
            user_id
        ),
        (Some(wid), Some(SessionIdentity { instance_id, .. })) => kyomi_core::db_execute!(
            db,
            "DELETE FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2 AND workspace_id = $3 \
               AND session_instance_id = $4",
            session_id,
            user_id,
            wid,
            instance_id
        ),
        (None, Some(SessionIdentity { instance_id, .. })) => kyomi_core::db_execute!(
            db,
            "DELETE FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2 AND session_instance_id = $3",
            session_id,
            user_id,
            instance_id
        ),
    }
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to delete session: {e}")))?;

    if result.rows_affected() > 0 {
        if let Some(wid) = &resolved_wid {
            if let Err(e) = sync_log_service::write_sync_entry(
                db,
                sync_log_service::SyncEntryParams {
                    entity_type: entity_types::CHAT_SESSION,
                    entity_id: session_id,
                    workspace_id: wid,
                    action: SyncActionType::Delete,
                    data: None,
                    owner_user_id: Some(user_id),
                    is_workspace_visible: was_shared,
                },
            )
            .await
            {
                tracing::warn!(error = %e, session_id = %session_id, "Failed to write sync log entry");
            }
        } else {
            tracing::warn!(session_id = %session_id, "Skipped sync log entry: workspace_id unknown");
        }
        return Ok(SessionDeleteOutcome::Deleted);
    }

    if expected.is_some() {
        match get_session_identity(db, session_id).await? {
            None => return Ok(SessionDeleteOutcome::NotFound),
            Some(current) => {
                if expected == Some(&current) {
                    return Ok(SessionDeleteOutcome::NotFound);
                }
                return Ok(SessionDeleteOutcome::Changed);
            }
        }
    }
    Ok(SessionDeleteOutcome::NotFound)
}

/// The backends of the sessions owned by `user_id` in `workspace_id` among
/// `session_ids` (the same owner + workspace boundary `delete_session` and
/// `bulk_delete_sessions` enforce). Shared sessions of other users are excluded:
/// deleting a chat is owner-only, so their agents are never released.
pub async fn owned_chat_backends(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    session_ids: &[String],
) -> kyomi_core::Result<Vec<(String, Option<String>)>> {
    if session_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<SessionBackendRow> = match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query_as::<_, SessionBackendRow>(
                "SELECT session_id, chat_backend FROM chat_sessions \
                 WHERE session_id = ANY($1) AND user_id = $2 AND workspace_id = $3",
            )
            .bind(session_ids)
            .bind(user_id)
            .bind(workspace_id)
            .fetch_all(pg)
            .await?
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            let (in_clause, _) = in_clause_placeholders(session_ids.len(), 3);
            let sql = format!(
                "SELECT session_id, chat_backend FROM chat_sessions \
                 WHERE user_id = $1 AND workspace_id = $2 AND session_id IN {in_clause}"
            );
            let mut query = sqlx::query_as::<_, SessionBackendRow>(sqlx::AssertSqlSafe(sql))
                .bind(user_id)
                .bind(workspace_id);
            for sid in session_ids {
                query = query.bind(sid);
            }
            query.fetch_all(sq).await?
        }
    };
    Ok(rows
        .into_iter()
        .map(|row| (row.session_id, row.chat_backend))
        .collect())
}

/// The backend of one session owned by `user_id` in `workspace_id`, or `None`
/// when the session does not exist, belongs to someone else, or is outside the
/// workspace. Single-session form of [`owned_chat_backends`].
pub async fn owned_chat_backend(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
) -> kyomi_core::Result<Option<ChatBackend>> {
    let rows = owned_chat_backends(
        db,
        user_id,
        workspace_id,
        &[session_id.to_string()],
    )
    .await?;
    Ok(rows
        .into_iter()
        .next()
        .map(|(_, backend)| ChatBackend::from_stored(backend.as_deref())))
}

/// Bulk delete sessions (owner + workspace check).
///
/// Returns count of sessions deleted.
pub async fn bulk_delete_sessions(
    db: &DbPool,
    user_id: &str,
    session_ids: &[String],
    workspace_id: &str,
) -> kyomi_core::Result<i64> {
    if session_ids.is_empty() {
        return Ok(0);
    }

    // Find sessions owned by this user in this workspace.
    let owned = owned_chat_backends(db, user_id, workspace_id, session_ids).await?;

    if owned.is_empty() {
        return Ok(0);
    }

    let owned_ids: Vec<String> = owned.into_iter().map(|(session_id, _)| session_id).collect();

    // Capture visibility before the DELETEs — this ordering is load-bearing
    // (KYO-313), for the same reason as `delete_session` above: the
    // `chat_sessions` rows are gone afterwards and `shared` is unrecoverable,
    // so this map is the only input the `Delete` rows below have. Building it
    // after the deletes yields an empty map, and the `unwrap_or(false)` lookup
    // would then stamp every row owner-only — silently stripping shared-session
    // deletions from non-owners' deltas. Guarded by
    // `bulk_delete_sessions_scopes_delete_rows_per_session_visibility`.
    //
    // Propagate on error rather than defaulting to an empty map (KYO-354): an
    // empty map has the exact same failure shape described above — every
    // lookup below falls through to `unwrap_or(false)` and silently strips
    // shared-session deletions from non-owners' deltas. This read runs before
    // either DELETE, so an `Err` here aborts with nothing done yet.
    let shared_map: std::collections::HashMap<String, bool> = match db {
        kyomi_core::db::DbPool::Postgres(pg) => sqlx::query_as::<_, (String, bool)>(
            "SELECT session_id, COALESCE(shared, false) FROM chat_sessions \
                 WHERE session_id = ANY($1)",
        )
        .bind(&owned_ids)
        .fetch_all(pg)
        .await?
        .into_iter()
        .collect(),
        kyomi_core::db::DbPool::Sqlite(sq) => {
            let (in_clause, _) = in_clause_placeholders(owned_ids.len(), 1);
            let sql = format!(
                "SELECT session_id, COALESCE(shared, 0) FROM chat_sessions \
                 WHERE session_id IN {in_clause}"
            );
            let mut query = sqlx::query_as::<_, (String, bool)>(sqlx::AssertSqlSafe(sql));
            for sid in &owned_ids {
                query = query.bind(sid);
            }
            query.fetch_all(sq).await?.into_iter().collect()
        }
    };

    // Delete messages first, then sessions using match blocks for array binds.
    let deleted_count = match db {
        kyomi_core::db::DbPool::Postgres(pg) => {
            sqlx::query("DELETE FROM chat_messages WHERE session_id = ANY($1)")
                .bind(&owned_ids)
                .execute(pg)
                .await?;

            let result = sqlx::query("DELETE FROM chat_sessions WHERE session_id = ANY($1)")
                .bind(&owned_ids)
                .execute(pg)
                .await?;

            result.rows_affected() as i64
        }
        kyomi_core::db::DbPool::Sqlite(sq) => {
            let (in_clause, _) = in_clause_placeholders(owned_ids.len(), 1);

            let del_msgs_sql = format!("DELETE FROM chat_messages WHERE session_id IN {in_clause}");
            let mut query = sqlx::query(sqlx::AssertSqlSafe(del_msgs_sql));
            for sid in &owned_ids {
                query = query.bind(sid);
            }
            query.execute(sq).await?;

            let del_sessions_sql =
                format!("DELETE FROM chat_sessions WHERE session_id IN {in_clause}");
            let mut query = sqlx::query(sqlx::AssertSqlSafe(del_sessions_sql));
            for sid in &owned_ids {
                query = query.bind(sid);
            }
            let result = query.execute(sq).await?;

            result.rows_affected() as i64
        }
    };

    // Sync log — one Delete entry per removed session, best-effort.
    for sid in &owned_ids {
        // Not an error swallow (KYO-354): `shared_map` was built with `?`
        // above, so a query failure already returned early — every `sid` here
        // came from `owned_ids`, which was read from the same `chat_sessions`
        // table the map query just succeeded against. A missing entry means
        // the row vanished between the two queries, which only happens if
        // another delete path (e.g. a concurrent `delete_session`) already
        // raced it out and wrote its own correct `Delete` row for it.
        let was_shared = shared_map.get(sid).copied().unwrap_or(false);
        if let Err(e) = sync_log_service::write_sync_entry(
            db,
            sync_log_service::SyncEntryParams {
                entity_type: entity_types::CHAT_SESSION,
                entity_id: sid,
                workspace_id,
                action: SyncActionType::Delete,
                data: None,
                owner_user_id: Some(user_id),
                is_workspace_visible: was_shared,
            },
        )
        .await
        {
            tracing::warn!(error = %e, session_id = %sid, "Failed to write sync log entry");
        }
    }

    Ok(deleted_count)
}

/// Result of an identity-bound bulk chat deletion.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BulkDeleteOutcome {
    /// Session ids whose row this call deleted (their messages were deleted too).
    pub deleted_ids: Vec<String>,
    /// Session ids that now belong to a different row instance and were left
    /// untouched.
    pub changed_ids: Vec<String>,
}

/// Delete the exact chat rows captured in `identities`, each still bounded to
/// the caller's owner + workspace, in one transaction. A row replaced by a new
/// chat with the same id is skipped and reported in `changed_ids`.
pub async fn bulk_delete_sessions_if_identities(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    identities: &[SessionIdentity],
) -> kyomi_core::Result<BulkDeleteOutcome> {
    if identities.is_empty() {
        return Ok(BulkDeleteOutcome::default());
    }
    let expected: std::collections::HashMap<&str, &str> = identities
        .iter()
        .map(|identity| {
            (
                identity.session_id.as_str(),
                identity.instance_id.as_str(),
            )
        })
        .collect();
    let ids: Vec<String> = identities
        .iter()
        .map(|identity| identity.session_id.clone())
        .collect();
    let is_pg = db.is_postgres();
    let bf = kyomi_core::sql_compat::bool_false(is_pg);
    let placeholders: Vec<String> = (0..ids.len())
        .map(|index| format!("${}", index + 3))
        .collect();
    let select_sql = format!(
        "SELECT session_id, session_instance_id, COALESCE(shared, {bf}) AS shared \
         FROM chat_sessions \
         WHERE user_id = $1 AND workspace_id = $2 \
           AND session_id IN ({})",
        placeholders.join(", ")
    );
    macro_rules! delete_in_transaction {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let mut query = sqlx::query_as::<_, (String, String, bool)>(sqlx::AssertSqlSafe(
                select_sql.clone(),
            ))
            .bind(user_id)
            .bind(workspace_id);
            for id in &ids {
                query = query.bind(id);
            }
            let rows = query.fetch_all(&mut *tx).await?;
            let mut deleted: Vec<(String, bool)> = Vec::new();
            let mut changed_ids: Vec<String> = Vec::new();
            for (session_id, instance_id, was_shared) in rows {
                match expected.get(session_id.as_str()) {
                    Some(expected_instance) if *expected_instance == instance_id.as_str() => {}
                    Some(_) => {
                        changed_ids.push(session_id);
                        continue;
                    }
                    None => continue,
                }
                sqlx::query(
                    "DELETE FROM chat_messages WHERE session_id = $1 \
                     AND EXISTS (SELECT 1 FROM chat_sessions \
                                 WHERE session_id = $1 AND session_instance_id = $2)",
                )
                .bind(&session_id)
                .bind(&instance_id)
                .execute(&mut *tx)
                .await?;
                let affected = sqlx::query(
                    "DELETE FROM chat_sessions \
                     WHERE session_id = $1 AND user_id = $2 AND workspace_id = $3 \
                       AND session_instance_id = $4",
                )
                .bind(&session_id)
                .bind(user_id)
                .bind(workspace_id)
                .bind(&instance_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if affected > 0 {
                    deleted.push((session_id, was_shared));
                }
            }
            tx.commit().await?;
            Ok::<(Vec<(String, bool)>, Vec<String>), sqlx::Error>((deleted, changed_ids))
        }};
    }
    let (deleted, changed_ids) = match db {
        kyomi_core::db::DbPool::Postgres(pool) => delete_in_transaction!(pool),
        kyomi_core::db::DbPool::Sqlite(pool) => delete_in_transaction!(pool),
    }
    .map_err(|error| {
        kyomi_core::Error::Internal(format!("failed to bulk delete sessions: {error}"))
    })?;

    for (session_id, was_shared) in &deleted {
        if let Err(error) = sync_log_service::write_sync_entry(
            db,
            sync_log_service::SyncEntryParams {
                entity_type: entity_types::CHAT_SESSION,
                entity_id: session_id,
                workspace_id,
                action: SyncActionType::Delete,
                data: None,
                owner_user_id: Some(user_id),
                is_workspace_visible: *was_shared,
            },
        )
        .await
        {
            tracing::warn!(error = %error, session_id = %session_id, "Failed to write sync log entry");
        }
    }
    Ok(BulkDeleteOutcome {
        deleted_ids: deleted.into_iter().map(|(id, _)| id).collect(),
        changed_ids,
    })
}

/// Toggle the pinned flag on a message (with session ownership check).
pub async fn toggle_message_pin(
    db: &DbPool,
    session_id: &str,
    message_id: &str,
    user_id: &str,
    workspace_id: Option<&str>,
) -> kyomi_core::Result<bool> {
    let is_pg = db.is_postgres();
    let bool_true_val = kyomi_core::sql_compat::bool_true(is_pg);

    // Verify session access (owner or shared in workspace).
    let session_access = if let Some(wid) = workspace_id {
        let sql = format!(
            "SELECT session_id FROM chat_sessions \
             WHERE session_id = $1 \
               AND (user_id = $2 OR (shared = {bool_true_val} AND workspace_id = $3))"
        );
        kyomi_core::db_fetch_optional!(db, (String,), sqlx::AssertSqlSafe(sql), session_id, user_id, wid)?
    } else {
        kyomi_core::db_fetch_optional!(
            db,
            (String,),
            "SELECT session_id FROM chat_sessions \
             WHERE session_id = $1 AND user_id = $2",
            session_id,
            user_id
        )?
    };

    if session_access.is_none() {
        return Ok(false);
    }

    // Toggle pinned status.
    let result = kyomi_core::db_execute!(
        db,
        "UPDATE chat_messages \
         SET pinned = NOT pinned \
         WHERE message_id = $1 AND session_id = $2",
        message_id,
        session_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to toggle pin: {e}")))?;

    Ok(result.rows_affected() > 0)
}

/// Search sessions by title (ILIKE). Returns owned + shared sessions.
pub async fn search_sessions(
    db: &DbPool,
    user_id: &str,
    workspace_id: &str,
    query: &str,
    limit: i64,
) -> kyomi_core::Result<Vec<SessionListItem>> {
    let pattern = format!("%{query}%");
    let is_pg = db.is_postgres();
    let bool_true_val = kyomi_core::sql_compat::bool_true(is_pg);
    let ilike_expr = kyomi_core::sql_compat::ilike(is_pg, "cs.title", "$3");

    let sql = format!(
        r#"SELECT
           cs.session_id, cs.user_id, cs.workspace_id, cs.title, cs.model,
           cs.session_type,
           cs.shared,
           cs.shared_at, cs.created_at, cs.updated_at,
           cs.config, cs.platform_type, cs.platform_thread_key, cs.chat_backend,
           u.user_id AS owner_user_id,
           COALESCE(u.name, u.email) AS owner_display_name
         FROM chat_sessions cs
         JOIN users u ON cs.user_id = u.user_id
         WHERE (cs.user_id = $1 OR (cs.shared = {bool_true_val} AND cs.workspace_id = $2))
           AND cs.session_type = 'chat'
           AND {ilike_expr}
         ORDER BY cs.updated_at DESC
         LIMIT $4"#,
    );

    let sessions = kyomi_core::db_fetch_all!(
        db,
        SessionWithUserRow,
        sqlx::AssertSqlSafe(sql),
        user_id,
        workspace_id,
        &pattern,
        limit
    )?;

    if sessions.is_empty() {
        return Ok(Vec::new());
    }

    let session_ids: Vec<String> = sessions.iter().map(|s| s.session_id.clone()).collect();

    // Batch counts.
    let counts = fetch_session_counts(db, &session_ids).await?;

    let count_map: std::collections::HashMap<&str, (i64, i64)> = counts
        .iter()
        .map(|c| (c.session_id.as_str(), (c.message_count, c.pinned_count)))
        .collect();

    let result = sessions
        .iter()
        .map(|s| {
            let (message_count, pinned_count) = count_map
                .get(s.session_id.as_str())
                .copied()
                .unwrap_or((0, 0));

            SessionListItem {
                session_id: s.session_id.clone(),
                title: s.title.clone(),
                model: s.model.clone(),
                session_type: s.session_type.clone(),
                shared: s.shared,
                shared_at: s.shared_at.map(|dt| dt.to_rfc3339()),
                created_at: Some(s.created_at.to_rfc3339()),
                updated_at: Some(s.updated_at.to_rfc3339()),
                message_count,
                pinned_count,
                unread_count: 0, // Search results don't compute unread for simplicity
                created_by: Some(CreatedBy {
                    user_id: s.owner_user_id.clone(),
                    display_name: Some(s.owner_display_name.clone()),
                    ..Default::default()
                }),
                platform_type: s.platform_type.clone(),
                chat_backend: s.chat_backend.clone(),
            }
        })
        .collect();

    Ok(result)
}

// ---------------------------------------------------------------------------
// Query cache
// ---------------------------------------------------------------------------

/// Store/upsert a query in the cache.
pub async fn store_query(db: &DbPool, query_id: &str, sql: &str) -> kyomi_core::Result<()> {
    let now = Utc::now();

    kyomi_core::db_execute!(
        db,
        "INSERT INTO query_cache (query_id, sql, last_accessed_at, created_at) \
         VALUES ($1, $2, $3, $4) \
         ON CONFLICT (query_id) DO UPDATE SET last_accessed_at = $3",
        query_id,
        sql,
        now,
        now
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to store query: {e}")))?;

    Ok(())
}

/// Get a cached query by ID. Updates `last_accessed_at`.
pub async fn get_query(db: &DbPool, query_id: &str) -> kyomi_core::Result<Option<String>> {
    let now = Utc::now();

    let row = kyomi_core::db_fetch_optional!(
        db,
        QueryCacheRow,
        "UPDATE query_cache SET last_accessed_at = $2 \
         WHERE query_id = $1 \
         RETURNING sql",
        query_id,
        now
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to get query: {e}")))?;

    Ok(row.map(|r| r.sql))
}

// ---------------------------------------------------------------------------
// Charts
// ---------------------------------------------------------------------------

/// Get a chart by ID.
pub async fn get_chart(db: &DbPool, chart_id: &str) -> kyomi_core::Result<Option<Chart>> {
    let chart = kyomi_core::db_fetch_optional!(
        db,
        Chart,
        "SELECT chart_id, message_id, chart_data, created_at, updated_at \
         FROM charts \
         WHERE chart_id = $1",
        chart_id
    )?;

    Ok(chart)
}

/// Update chart data. Returns true if a row was updated.
pub async fn update_chart(
    db: &DbPool,
    chart_id: &str,
    chart_data: &serde_json::Value,
) -> kyomi_core::Result<bool> {
    let now = Utc::now();

    let result = kyomi_core::db_execute!(
        db,
        "UPDATE charts SET chart_data = $1, updated_at = $2 \
         WHERE chart_id = $3",
        chart_data,
        now,
        chart_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to update chart: {e}")))?;

    Ok(result.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Agent message loading
// ---------------------------------------------------------------------------

/// Agent message for context restoration.
///
/// Contains all message data needed by the agent, including tool call
/// metadata that is excluded from UI-facing `get_session_messages`.
#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct AgentMessage {
    pub message_id: String,
    pub role: String,
    pub content: String,
    pub tool_calls: Option<serde_json::Value>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    /// User ID of the sender (for user messages in shared conversations).
    pub sent_by_user_id: Option<String>,
    /// User's local time at the moment this message was sent, ISO format
    /// with offset. `None` for non-user roles and for rows written before
    /// this column existed.
    pub current_time_user_tz: Option<String>,
    /// Where this message originated ("web", "slack", "mcp", "Kyomi Watch",
    /// ...). `None` for non-user roles, for rows written before this column
    /// existed (KYO-506), and for any write site that still never captures
    /// a source (e.g. watch execution's own pre-persisted user row —
    /// `copilot_service::prepare_copilot_message` captures `"web"` since
    /// KYO-554).
    ///
    /// Paired with `current_time_user_tz` by
    /// `kyomi_agent::adapter::db_message_to_agent_message`, which
    /// reconstructs the `[source: X, user_local_time: Y]` prefix
    /// `agent.chat()`'s `build_metadata_prefix` builds for the live LLM
    /// call — degrading to a time-only (or empty) annotation rather than
    /// ever fabricating a source, since `build_metadata_prefix` already
    /// omits whichever part is absent.
    pub message_source: Option<String>,
    /// The provider's verbatim assistant content blocks (KYO-969), if stored for
    /// this message. Encrypted in the row; the loaders decrypt it.
    pub provider_content: Option<serde_json::Value>,
}

/// Upsert of one message's provider blocks (KYO-969); `$2` is the encrypted
/// envelope. Shared by every write path so they cannot drift.
pub(crate) const PROVIDER_CONTENT_UPSERT_SQL: &str = "INSERT INTO chat_message_provider_content (message_id, blocks) VALUES ($1, $2) \
     ON CONFLICT (message_id) DO UPDATE SET blocks = EXCLUDED.blocks";

/// Reads one message's stored (encrypted) provider blocks; `$1` is the message id.
pub(crate) const PROVIDER_CONTENT_SELECT_SQL: &str = "SELECT blocks FROM chat_message_provider_content WHERE message_id = $1";

/// Removes one message's stored provider blocks; `$1` is the message id.
pub(crate) const PROVIDER_CONTENT_DELETE_SQL: &str = "DELETE FROM chat_message_provider_content WHERE message_id = $1";

/// The column every agent-history query selects so no loader can forget the
/// stored provider blocks. Expands to a string literal for `concat!`.
macro_rules! provider_content_columns {
    () => {
        "(SELECT p.blocks FROM chat_message_provider_content p WHERE p.message_id = chat_messages.message_id) AS provider_content"
    };
}
pub(crate) use provider_content_columns;

/// Row type for agent message queries.
#[derive(Debug, sqlx::FromRow)]
struct AgentMessageRow {
    message_id: String,
    role: String,
    content: String,
    tool_calls: Option<serde_json::Value>,
    tool_call_id: Option<String>,
    tool_name: Option<String>,
    sent_by_user_id: Option<String>,
    current_time_user_tz: Option<String>,
    message_source: Option<String>,
    provider_content: Option<serde_json::Value>,
}

/// Decrypt a message's stored provider blocks (KYO-969). `None` when the message
/// has none; a stored row that cannot be decrypted or is not an array of blocks is
/// an error, not a silent change of what the model sees.
pub(crate) fn restore_provider_content(
    message_id: &str,
    stored: Option<&serde_json::Value>,
    encryption_key: &[u8; 32],
) -> kyomi_core::Result<Option<serde_json::Value>> {
    let Some(stored) = stored else { return Ok(None) };
    let blocks = encryption::restore_json_field(stored, encryption_key).map_err(|error| {
        kyomi_core::Error::Internal(format!("stored provider content of message {message_id} is unreadable: {error}"))
    })?;
    if blocks.as_array().is_none() {
        return Err(kyomi_core::Error::Internal(format!(
            "stored provider content of message {message_id} is not an array of blocks"
        )));
    }
    Ok(Some(blocks))
}

/// Get ALL messages for agent context restoration (including tool calls and tool results).
///
/// Unlike `get_session_messages` (which filters to user + final assistant only),
/// this returns every message in chronological order so the agent can rebuild
/// its full conversation state.
///
/// Decrypts `content`. Skips empty assistant placeholders (no content AND no tool_calls).
///
/// If `after_message_id` is provided, returns messages after that row in
/// `(created_at, message_id)` order, including later rows at the same time.
pub async fn get_agent_messages(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    after_message_id: Option<&str>,
) -> kyomi_core::Result<Vec<AgentMessage>> {
    let rows = if let Some(after_id) = after_message_id {
        // Get the timestamp of the reference message.
        let cutoff_row = kyomi_core::db_fetch_optional!(
            db,
            CreatedAtRow,
            "SELECT created_at FROM chat_messages WHERE message_id = $1",
            after_id
        )?;

        let Some(cutoff_row) = cutoff_row else {
            // Reference message not found, return empty.
            return Ok(Vec::new());
        };

        kyomi_core::db_fetch_all!(
            db,
            AgentMessageRow,
            concat!("SELECT message_id, role, content, tool_calls, tool_call_id, tool_name, \
              sent_by_user_id, current_time_user_tz, message_source, ", provider_content_columns!(), " \
             FROM chat_messages \
             WHERE session_id = $1 AND NOT EXISTS (SELECT 1 FROM conversation_runs r WHERE r.user_message_id=chat_messages.message_id AND r.state='queued' AND r.request_id IS NOT NULL AND EXISTS (SELECT 1 FROM conversation_runs active WHERE active.session_id=r.session_id AND active.state='running')) AND (created_at > $2 OR (created_at = $2 AND message_id > $3)) \
             ORDER BY created_at ASC, message_id ASC"),
            session_id,
            cutoff_row.created_at,
            after_id
        )?
    } else {
        kyomi_core::db_fetch_all!(
            db,
            AgentMessageRow,
            concat!("SELECT message_id, role, content, tool_calls, tool_call_id, tool_name, \
              sent_by_user_id, current_time_user_tz, message_source, ", provider_content_columns!(), " \
             FROM chat_messages \
             WHERE session_id = $1 AND NOT EXISTS (SELECT 1 FROM conversation_runs r WHERE r.user_message_id=chat_messages.message_id AND r.state='queued' AND r.request_id IS NOT NULL AND EXISTS (SELECT 1 FROM conversation_runs active WHERE active.session_id=r.session_id AND active.state='running')) \
             ORDER BY created_at ASC, message_id ASC"),
            session_id
        )?
    };

    let mut result = Vec::with_capacity(rows.len());

    for row in rows {
        // Decrypt content.
        let content = match encryption::decrypt(&row.content, encryption_key) {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    message_id = %row.message_id,
                    "Skipping agent message with corrupt content: {e}"
                );
                continue;
            }
        };

        let provider_content = restore_provider_content(&row.message_id, row.provider_content.as_ref(), encryption_key)?;

        // Skip empty assistant placeholders (no content, no tool_calls, no stored
        // provider blocks): a row that carries blocks is part of the history.
        if row.role == "assistant" && content.trim().is_empty() && row.tool_calls.is_none() && provider_content.is_none() {
            continue;
        }

        result.push(AgentMessage {
            message_id: row.message_id,
            role: row.role,
            content,
            tool_calls: row.tool_calls.as_ref().map(|value| encryption::restore_json_field(value, encryption_key)).transpose()?,
            tool_call_id: row.tool_call_id,
            tool_name: row.tool_name,
            sent_by_user_id: row.sent_by_user_id,
            current_time_user_tz: row.current_time_user_tz,
            message_source: row.message_source,
            provider_content,
        });
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Orchestration — send_chat_message dispatch
// ---------------------------------------------------------------------------

/// Outcome returned by [`prepare_chat_dispatch`].
///
/// Both variants mean the user message has already been durably stored —
/// KYO-492: the write happens inside `prepare_chat_dispatch` itself, before
/// either variant is returned, so the message survives even if the caller
/// navigates away before the agent loop (for `Ready`) ever completes.
/// `SkippedAi` means no AI agent should be spawned; `Ready` means the caller
/// should build an [`AgentExecutionConfig`] and spawn the agent.
#[derive(Debug)]
pub enum ChatDispatchOutcome {
    /// AI was skipped (`skip_ai = true`). The user message has been stored.
    SkippedAi {
        session_id: String,
        user_message_id: String,
    },
    /// AI agent spawn is required. The user message has already been stored
    /// (see the enum-level doc) — the caller must pass `user_message_id`
    /// to the agent executor as `UserMessagePersistence::CallerPersisted`
    /// so it is neither re-loaded into context nor written a second time.
    /// Shared-session user message broadcast has already been sent.
    Ready {
        session_id: String,
        is_new_session: bool,
        user_message_id: String,
        assistant_message_id: String,
        is_shared: bool,
        run_id: String,
        duplicate: bool,
    },
}

/// Parameters for [`prepare_chat_dispatch`].
pub struct ChatDispatchParams<'a> {
    pub db: &'a DbPool,
    pub encryption_key: &'a [u8; 32],
    /// `None` when WebSocket is not configured (standalone mode without WS).
    pub ws_manager: Option<&'a crate::websocket::WebSocketManager>,
    pub user_id: &'a str,
    pub workspace_id: &'a str,
    /// Display name used for shared-session user broadcast.
    pub user_display_name: &'a str,
    /// The session this message belongs to. Always a real id, never a
    /// placeholder — KYO-494: for a brand-new chat this is a client-
    /// generated candidate id (see `is_new_session`), because the WS event
    /// filter (`ChatEngine::should_handle`, kyomi-ui) needs a real session
    /// identity from the client's very first frame. A server-assigned id
    /// the client only learns about after the round trip leaves a window
    /// where the client has no identity to filter on — historically papered
    /// over with a "no id yet, admit everything" wildcard that leaked one
    /// session's stream into another session's empty chat window.
    pub session_id: &'a str,
    /// `true` when `session_id` is a client-generated candidate for a
    /// session that does not exist yet and must be created. `false` when
    /// `session_id` names a session that must already exist and be owned by
    /// `user_id` — the normal continued-conversation case.
    pub is_new_session: bool,
    pub message: &'a str,
    pub current_time_user_tz: Option<&'a str>,
    /// Where this message originated ("web", "slack", "mcp", "Kyomi Watch",
    /// ...), stored alongside `current_time_user_tz` so a later
    /// `get_agent_messages` load can reconstruct the same annotation
    /// `agent.chat()` builds for the live LLM call (KYO-506). `send_chat_message`
    /// (the only production caller) always passes `Some("web")`.
    pub message_source: Option<&'a str>,
    pub skip_ai: bool,
    /// Optimistic client message ID for deduplication.
    pub client_msg_id: Option<&'a str>,
    /// Accepted execution inputs persisted with the durable submission.
    pub execution_context: Option<&'a serde_json::Value>,
    /// The backend a NEW chat is created with (KYO-1005): the local agent's id,
    /// `None` for Kyomi's own backend. Recorded on the session and carried in the
    /// turn's execution context for the worker. Ignored for an existing session,
    /// whose stored backend is used.
    pub chat_backend: Option<&'a str>,
    /// Legacy process identity retained for callers using non-durable dispatch.
    pub owner_instance: &'a str,
}

/// Find-or-create session, store the user message, and optionally broadcast
/// it to shared-session observers.
///
/// KYO-492: the user message is written here — before this function
/// returns, on both the `skip_ai` and AI paths — rather than deferred to
/// the agent executor's post-loop persistence. Without that, a client that
/// navigates away while the agent is still working finds its own message
/// gone on return, because nothing about the turn was durable yet.
///
/// On success returns [`ChatDispatchOutcome`] describing what the caller should
/// do next.
///
/// This consolidates the pre-spawn orchestration from `send_chat_message` so
/// the server_fn remains a thin wrapper.
pub async fn prepare_chat_dispatch(
    p: ChatDispatchParams<'_>,
) -> kyomi_core::Result<ChatDispatchOutcome> {
    if !p.skip_ai {
        use agent_runtime::{
            ActorIdentity, AppendCommand, ConversationId, DetailId, EventId, IdempotencyKey,
            MessageId, Payload, PublicPayload, RunId, SubmitCommand, Text, VERSION,
        };
        let request_id = p
            .client_msg_id
            .map(str::to_owned)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut context = p
            .execution_context
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        context["current_time_user_tz"] = serde_json::json!(p.current_time_user_tz);
        // A new chat takes the backend it is being created with; every later turn
        // runs on the backend the chat was created with, whatever the caller passes.
        let backend = if p.is_new_session {
            ChatBackend::from_stored(p.chat_backend)
        } else {
            get_chat_backend(p.db, p.user_id, p.workspace_id, p.session_id)
                .await?
                .unwrap_or(ChatBackend::Kyomi)
        };
        backend.write_into_context(&mut context);
        let detail = if p.message.chars().count() > 8000 {
            Some(DetailId(uuid::Uuid::new_v4().to_string()))
        } else {
            None
        };
        let body = detail.as_ref().map(|_| p.message.to_string());
        let command = SubmitCommand {
            submitted: AppendCommand {
                version: VERSION,
                conversation_id: ConversationId(p.session_id.into()),
                run_id: RunId(uuid::Uuid::new_v4().to_string()),
                event_id: EventId(uuid::Uuid::new_v4().to_string()),
                idempotency_key: IdempotencyKey(uuid::Uuid::new_v4().to_string()),
                payload: Payload::Public(PublicPayload::Submitted {
                    message_id: MessageId(uuid::Uuid::new_v4().to_string()),
                    text: Text {
                        preview: p.message.chars().take(8000).collect(),
                        detail,
                    },
                }),
                detail: body,
            },
            assistant_message_id: MessageId(uuid::Uuid::new_v4().to_string()),
            request_id: IdempotencyKey(request_id),
            context,
            actor: ActorIdentity {
                actor_id: p.user_id.into(),
                source: p.message_source.unwrap_or("web").into(),
            },
            submitted_at: Utc::now().timestamp_millis(),
            new_conversation: p.is_new_session,
        };
        let store = crate::conversation_events::ConversationStore::new(
            p.db,
            p.encryption_key,
            p.user_id,
            p.workspace_id,
        );
        let receipt = store.submit(&command).await.map_err(|e| {
            kyomi_core::Error::Internal(format!("Failed to accept durable turn: {e}"))
        })?;
        let info = get_session_info(p.db, p.user_id, p.session_id, Some(p.workspace_id))
            .await?
            .ok_or_else(|| kyomi_core::Error::Internal("Accepted session missing".into()))?;
        if !receipt.duplicate {
            if info.shared
                && let Some(manager) = p.ws_manager
            {
                crate::websocket::helpers::send_shared_chat_message(
                    manager,
                    p.workspace_id,
                    p.session_id,
                    receipt.user_message_id.as_str(),
                    "user",
                    p.message,
                    &Utc::now().to_rfc3339(),
                    Some(p.user_display_name),
                    Some(p.user_id),
                    p.client_msg_id,
                )
                .await;
            }
            if p.is_new_session
                && let Some(manager) = p.ws_manager
            {
                if let Ok(data) = serde_json::to_value(&info) {
                    crate::websocket::helpers::send_session_created(
                        manager.for_workspace(p.workspace_id),
                        p.user_id,
                        p.session_id,
                        data,
                    )
                    .await;
                }
                crate::websocket::helpers::broadcast_chat_session_sync(
                    p.db,
                    manager,
                    p.session_id,
                    p.workspace_id,
                    kyomi_types::sync::SyncActionType::Insert,
                    p.user_id,
                )
                .await;
            }
        }
        return Ok(ChatDispatchOutcome::Ready {
            session_id: p.session_id.into(),
            is_new_session: p.is_new_session,
            user_message_id: receipt.user_message_id.0,
            assistant_message_id: receipt.assistant_message_id.0,
            is_shared: info.shared,
            run_id: receipt.run_id.0,
            duplicate: receipt.duplicate,
        });
    }
    // ── Find or create session ─────────────────────────────────────────────
    let is_new_session = p.is_new_session;
    let (session_id, _is_shared) = if is_new_session {
        // KYO-494: `p.session_id` is a client-generated candidate for a
        // session that must not already exist. Validate its shape, then
        // create it with a plain INSERT — `create_session_with_id` turns a
        // primary-key collision into `Error::Conflict` rather than
        // upserting, so a client that (deliberately or by chance) sends an
        // id belonging to another user's session is rejected, never allowed
        // to take it over.
        validate_client_session_id(p.session_id)?;
        create_chat_session_with_backend(
            p.db,
            p.user_id,
            p.workspace_id,
            p.session_id,
            p.chat_backend,
        )
        .await?;
        write_new_session_sync_entry(p.db, p.session_id).await;

        // Notify the frontend so the sidebar updates immediately.
        if let Some(ws_manager) = p.ws_manager {
            if let Ok(Some(session_info)) =
                get_session_info(p.db, p.user_id, p.session_id, Some(p.workspace_id)).await
                && let Ok(data) = serde_json::to_value(&session_info)
            {
                crate::websocket::helpers::send_session_created(
                    ws_manager.for_workspace(p.workspace_id), p.user_id, p.session_id, data,
                )
                .await;
            }
            crate::websocket::helpers::broadcast_chat_session_sync(
                p.db, ws_manager, p.session_id, p.workspace_id,
                kyomi_types::sync::SyncActionType::Insert,
                p.user_id,
            )
            .await;
        }

        (p.session_id.to_string(), false) // New sessions are always private
    } else {
        let session = get_session_info(p.db, p.user_id, p.session_id, Some(p.workspace_id)).await?;
        match session {
            Some(s) => (p.session_id.to_string(), s.shared),
            None => {
                return Err(kyomi_core::Error::Internal(
                    "Session not found or access denied".to_string(),
                ));
            }
        }
    };

    // ── Generate message IDs ───────────────────────────────────────────────
    let user_message_id = uuid::Uuid::new_v4().to_string();

    // ── Persist the user message ───────────────────────────────────────────
    // KYO-492: runs on both the skip_ai and AI paths, before either
    // ChatDispatchOutcome variant is returned. Previously the AI path left
    // this to `ChatAgentAdapter::persist_after_chat`, which only ran after
    // the whole agent loop finished — so a client that navigated away
    // mid-turn found its own message gone on return. This also changes
    // what gets stored on the AI path: the DB now holds the raw message
    // instead of the metadata-prefixed content `agent.chat()` builds for
    // the LLM (`build_metadata_prefix`) — matching what the skip_ai path
    // has always stored. Display is unaffected: `get_session_messages`
    // strips the prefix before the UI ever sees it, and must keep doing so
    // for pre-existing rows that still carry it. KYO-506 closed the
    // consequence this left open: `get_agent_messages`, the LLM-context
    // path, doesn't strip a baked-in prefix either, but there is none to
    // strip here any more — `current_time_user_tz` and `message_source` are
    // recorded in their own columns instead, and
    // `kyomi_agent::adapter::db_message_to_agent_message` reconstructs the
    // same prefix from them when rebuilding context for a later turn.
    let saved_id = add_message(
        p.db,
        p.encryption_key,
        &session_id,
        "user",
        p.message,
        None,
        Some(&user_message_id),
        p.current_time_user_tz,
        p.message_source,
        Some(p.user_id),
        None,
        None,
        None,
        MessageStatus::Complete,
    )
    .await
    .map_err(|e| kyomi_core::Error::Internal(format!("Failed to store message: {e}")))?;

    // ── skip_ai fast path ──────────────────────────────────────────────────
    if p.skip_ai {
        tracing::info!(
            session_id = %session_id,
            message_id = %saved_id,
            "Stored user message (skip_ai=true)"
        );

        return Ok(ChatDispatchOutcome::SkippedAi {
            session_id,
            user_message_id: saved_id,
        });
    }

    Ok(ChatDispatchOutcome::SkippedAi {
        session_id,
        user_message_id: saved_id,
    })
}

/// Insert an empty, `in_progress` assistant placeholder row (KYO-493).
///
/// Written only by [`prepare_chat_dispatch`]'s AI path, before the agent is
/// spawned. Deliberately does not update `chat_sessions.updated_at` or
/// write a sync-log entry — the user-message insert immediately above it
/// in `prepare_chat_dispatch` already did both for this dispatch, and an
/// empty placeholder has no content a sync client needs to know about yet.
#[cfg(test)]
async fn insert_in_progress_assistant_placeholder(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    message_id: &str,
    owner_instance: &str,
) -> kyomi_core::Result<()> {
    let encrypted_content = encryption::encrypt("", encryption_key)?;
    let now = Utc::now();
    kyomi_core::db_execute!(
        db,
        "INSERT INTO chat_messages \
         (message_id, session_id, role, content, pinned, created_at, status, owner_instance) \
         VALUES ($1, $2, 'assistant', $3, false, $4, $5, $6)",
        message_id,
        session_id,
        &encrypted_content,
        now,
        MessageStatus::InProgress.as_str(),
        owner_instance
    )
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to insert assistant placeholder: {e}"))
    })?;
    Ok(())
}

/// What [`finalize_assistant_placeholder`] writes into the placeholder.
#[derive(Clone, Copy)]
pub struct PlaceholderResult<'a> {
    pub content: &'a str,
    pub tool_call_id: Option<&'a str>,
    pub tool_name: Option<&'a str>,
    pub tool_calls: Option<&'a serde_json::Value>,
    /// The provider's verbatim blocks for the text, written in the same
    /// transaction (KYO-969).
    pub provider_content: Option<&'a serde_json::Value>,
}

/// Finalize a pre-inserted assistant placeholder row with the agent's real
/// first-class message fields (KYO-493).
///
/// Used only by `kyomi_agent::adapter::ChatAgentAdapter::persist_after_chat`,
/// when it reaches the message tagged with an
/// `AssistantMessagePersistence::CallerPreInserted` id — UPDATEs the row
/// [`prepare_chat_dispatch`] pre-inserted instead of INSERTing a second row
/// under the same primary key (the exact collision KYO-572 fixed for
/// copilot, which is why copilot's placeholder-less path must never reach
/// this function — see that type's doc).
///
/// Moves `created_at` beyond the tool rows already persisted for this turn,
/// so the next `get_agent_messages` load sees tool calls/results before the
/// final answer. Deliberately does not touch `status`: `kyomi_agent::execution::execute_agent_chat`
/// is the single place that knows the turn's true terminal outcome
/// (complete / error / cancelled, via `classify_agent_failure`) and
/// finalizes `status` itself — through [`update_message`] — after this call
/// returns. Returns whether a row was actually updated, mirroring
/// [`update_message`]'s return contract.
pub async fn finalize_assistant_placeholder(
    db: &DbPool,
    encryption_key: &[u8; 32],
    message_id: &str,
    result: &PlaceholderResult<'_>,
) -> kyomi_core::Result<bool> {
    let PlaceholderResult { content, tool_call_id, tool_name, tool_calls, provider_content } = *result;
    let encrypted_content = encryption::encrypt(content, encryption_key)?;
    let protected_blocks = provider_content
        .map(|blocks| encryption::protect_json_field(blocks, encryption_key))
        .transpose()?;
    macro_rules! finalize_in_transaction {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let created_at = next_terminal_created_at!(tx, message_id);
            let rows = sqlx::query(
                "UPDATE chat_messages SET content = $2, tool_call_id = $3, tool_name = $4, \
                 tool_calls = $5, created_at = CASE WHEN status = 'in_progress' \
                 THEN $6 ELSE created_at END WHERE message_id = $1 AND NOT EXISTS (SELECT 1 FROM conversation_runs r WHERE r.assistant_message_id=chat_messages.message_id AND r.request_id IS NOT NULL)",
            )
            .bind(message_id)
            .bind(&encrypted_content)
            .bind(tool_call_id)
            .bind(tool_name)
            .bind(tool_calls)
            .bind(created_at)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            // The blocks belong to the text just written: same transaction, and
            // only when that text was (KYO-969).
            if let (true, Some(protected)) = (rows > 0, &protected_blocks) {
                sqlx::query(PROVIDER_CONTENT_UPSERT_SQL)
                    .bind(message_id)
                    .bind(protected)
                    .execute(&mut *tx)
                    .await?;
            }
            tx.commit().await?;
            Ok::<u64, sqlx::Error>(rows)
        }};
    }
    let rows_affected = match db {
        DbPool::Postgres(pool) => finalize_in_transaction!(pool),
        DbPool::Sqlite(pool) => finalize_in_transaction!(pool),
    }
    .map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to finalize assistant placeholder: {e}"))
    })?;
    Ok(rows_affected > 0)
}

// ---------------------------------------------------------------------------
// Orchestration — agent error persistence
// ---------------------------------------------------------------------------

/// Parameters for `save_agent_error`.
pub struct SaveAgentErrorParams<'a> {
    pub db: &'a DbPool,
    pub encryption_key: &'a [u8; 32],
    pub workspace_id: &'a str,
    pub ws_manager: &'a crate::websocket::WebSocketManager,
    pub session_id: &'a str,
    pub user_id: &'a str,
    pub assistant_message_id: &'a str,
    pub context_type: &'a str,
    pub error: &'a str,
}

/// Store an agent execution error as an assistant message and send a WebSocket
/// error notification.
///
/// Tries to update the existing placeholder message first. If no placeholder
/// exists (e.g. agent crashed before persisting), inserts a new one. Always
/// sends a `send_error` WebSocket event to the user.
///
/// This consolidates the error-handling block inside the `tokio::spawn` in
/// `send_chat_message` so the spawn closure remains a thin wrapper.
pub async fn save_agent_error(params: SaveAgentErrorParams<'_>) {
    let SaveAgentErrorParams {
        workspace_id,
        db,
        encryption_key,
        ws_manager,
        session_id,
        user_id,
        assistant_message_id,
        context_type,
        error,
    } = params;
    let error_text = format!("I encountered an error while processing your request: {error}");
    let error_metadata = serde_json::json!({
        "status": "error",
        "error": error,
    });

    // Try update first — as of KYO-493, `prepare_chat_dispatch`'s AI path
    // always pre-inserts this row (status='in_progress'), so this is the
    // normal case for a pre-loop failure: finalize the placeholder with the
    // error text and status='error' instead of leaving it stuck in_progress.
    let updated = update_message(
        db,
        encryption_key,
        assistant_message_id,
        Some(&error_text),
        Some(&error_metadata),
        Some(MessageStatus::Error),
    )
    .await
    .unwrap_or(false);

    // If no placeholder existed, insert a new message so the user sees the
    // error in the conversation. status=Error at INSERT time (KYO-493 code
    // review) — not INSERT-then-UPDATE — so there is no window where this
    // row reads as the 'complete' default despite holding error content.
    if !updated
        && let Err(e) = add_message(
            db,
            encryption_key,
            session_id,
            "assistant",
            &error_text,
            Some(&error_metadata),
            Some(assistant_message_id),
            None, // current_time_user_tz
            None, // message_source
            None,
            None,
            None,
            None,
            MessageStatus::Error,
        )
        .await
    {
        tracing::error!(
            session_id,
            assistant_message_id,
            error = %e,
            "Failed to insert fallback error message after update no-ops"
        );
    }

    crate::websocket::helpers::send_error(
        ws_manager.for_workspace(workspace_id),
        user_id,
        Some(session_id),
        &format!("AI processing failed: {error}"),
        Some("agent_error"),
        Some(context_type),
    )
    .await;
}

// ---------------------------------------------------------------------------
// Orchestration — update_message_content
// ---------------------------------------------------------------------------

/// Verify session ownership, verify message membership, re-encrypt, and
/// persist updated content.
///
/// Returns `Err` if the session is not found, the caller is not the owner,
/// or the message does not belong to the session.
///
/// This consolidates the orchestration from `update_message_content` server_fn.
pub async fn update_message_content_owned(
    db: &DbPool,
    encryption_key: &[u8; 32],
    user_id: &str,
    workspace_id: &str,
    session_id: &str,
    message_id: &str,
    content: &str,
) -> kyomi_core::Result<()> {
    // Verify session ownership (only owner can edit messages).
    let session = get_session_info(db, user_id, session_id, Some(workspace_id)).await?;
    match session {
        Some(ref s) if s.user_id == user_id => {}
        Some(_) => {
            return Err(kyomi_core::Error::Internal(
                "Only the session owner can edit messages".to_string(),
            ));
        }
        None => {
            return Err(kyomi_core::Error::Internal(
                "Session not found or access denied".to_string(),
            ));
        }
    }

    // Verify the message belongs to this session.
    let msg_exists = kyomi_core::db_fetch_optional!(
        db,
        ExistsRow,
        "SELECT 1 as _n FROM chat_messages \
         WHERE message_id = $1 AND session_id = $2",
        message_id,
        session_id
    )?;

    if msg_exists.is_none() {
        return Err(kyomi_core::Error::Internal("Message not found".to_string()));
    }

    // Update and re-encrypt.
    let updated =
        update_message(db, encryption_key, message_id, Some(content), None, None).await?;
    if !updated {
        return Err(kyomi_core::Error::Internal("Message not found".to_string()));
    }

    Ok(())
}

/// Minimal row for existence checks.
#[derive(Debug, sqlx::FromRow)]
struct ExistsRow {
    _n: i32,
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ─── Sync helpers ─────────────────────────────────────────────────────────────

/// List all chat sessions for a workspace, returning list-level metadata
/// as JSON values for the sync bootstrap protocol.
///
/// Built from the same [`SessionSnapshotRow`] / [`session_snapshot_json`]
/// pair [`fetch_session_snapshot`] and [`write_new_session_sync_entry`] use, so a
/// bootstrap and a live delta converge on byte-identical session state
/// (KYO-491).
pub async fn list_sessions_for_sync(
    db: &kyomi_core::DbPool,
    workspace_id: &str,
    user_id: &str,
) -> kyomi_core::Result<Vec<serde_json::Value>> {
    let is_pg = db.is_postgres();
    let bf = kyomi_core::sql_compat::bool_false(is_pg);
    let where_clause = sessions_for_sync_where(is_pg);
    let sql = format!(
        r#"SELECT cs.session_id, cs.user_id, cs.workspace_id, cs.title,
                  cs.model, cs.session_type,
                  COALESCE(cs.shared, {bf}) AS shared,
                  cs.shared_at,
                  cs.updated_at,
                  cs.created_at,
                  COALESCE(u.name, u.email, 'Unknown') AS display_name,
                  cs.chat_backend
           FROM chat_sessions cs
           LEFT JOIN users u ON cs.user_id = u.user_id
           {where_clause}
           ORDER BY cs.updated_at DESC"#
    );

    let rows: Vec<SessionSnapshotRow> =
        kyomi_core::db_fetch_all!(db, SessionSnapshotRow, sqlx::AssertSqlSafe(sql), workspace_id, user_id).map_err(
            |e| kyomi_core::Error::Internal(format!("failed to list sessions for sync: {e}")),
        )?;

    let session_ids: Vec<String> = rows.iter().map(|r| r.session_id.clone()).collect();
    let count_rows = fetch_session_counts(db, &session_ids)
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to fetch session counts: {e}")))?;
    let counts_by_id: std::collections::HashMap<&str, SessionCounts> = count_rows
        .iter()
        .map(|c| {
            (
                c.session_id.as_str(),
                SessionCounts {
                    message_count: c.message_count,
                    pinned_count: c.pinned_count,
                },
            )
        })
        .collect();

    let values = rows
        .iter()
        .map(|row| {
            let counts = counts_by_id
                .get(row.session_id.as_str())
                .copied()
                .unwrap_or_default();
            session_snapshot_json(row, &counts)
        })
        .collect();

    Ok(values)
}

/// Shared `WHERE` fragment scoping `chat_sessions` rows to what `user_id`
/// may see via the sync protocol: `session_type = 'chat'`, and either owned
/// by `user_id` or shared to the whole workspace.
///
/// Used by both [`list_sessions_for_sync`] and [`count_sessions_for_sync`]
/// (KYO-480) so the two queries cannot silently drift apart — if they ever
/// disagreed, the count-reconciliation check built on `count_sessions_for_sync`
/// would be comparing against a wrong ground truth (see
/// `docs/standards/code-organization/propagate-predicate-changes-to-every-copy.md`).
///
/// Assumes the caller aliases `chat_sessions` as `cs` and binds
/// `workspace_id` at `$1`, `user_id` at `$2`.
fn sessions_for_sync_where(is_pg: bool) -> String {
    let bt = kyomi_core::sql_compat::bool_true(is_pg);
    format!(
        "WHERE cs.workspace_id = $1 AND cs.session_type = 'chat' \
         AND (cs.user_id = $2 OR cs.shared = {bt})"
    )
}

/// Count chat sessions visible to `user_id` within a workspace — the same
/// scope as [`list_sessions_for_sync`], just `COUNT(*)` instead of the full
/// rows (both share [`sessions_for_sync_where`], so this can't drift from
/// the list's visibility rule).
///
/// Used by the sync protocol's per-entity-type count reconciliation
/// (KYO-480) so a client can detect a diverged local cache without a full
/// re-bootstrap. Index coverage: `idx_chat_sessions_workspace(workspace_id)`
/// and `idx_chat_sessions_type(session_type)` can be combined via a bitmap
/// AND scan, and the `shared` branch of the `OR` is additionally covered by
/// the partial index `idx_chat_sessions_shared(workspace_id, shared) WHERE
/// shared = true`. There is no single composite index over the exact
/// predicate `(workspace_id, session_type, user_id)` — worth revisiting if
/// this ever shows up as a hot query, but not added here.
pub async fn count_sessions_for_sync(
    db: &kyomi_core::DbPool,
    workspace_id: &str,
    user_id: &str,
) -> kyomi_core::Result<i64> {
    let is_pg = db.is_postgres();
    let where_clause = sessions_for_sync_where(is_pg);
    let sql = format!("SELECT COUNT(*) FROM chat_sessions cs {where_clause}");
    kyomi_core::db_fetch_scalar!(db, i64, sqlx::AssertSqlSafe(sql), workspace_id, user_id)
        .map_err(|e| kyomi_core::Error::Internal(format!("failed to count sessions for sync: {e}")))
}

/// Convert a `SessionWithUserRow` into a `SessionMetadata`.
fn session_row_to_detail(row: SessionWithUserRow) -> SessionMetadata {
    SessionMetadata {
        session_id: row.session_id,
        user_id: row.user_id,
        workspace_id: row.workspace_id,
        title: row.title,
        model: row.model,
        shared: row.shared,
        shared_at: row.shared_at.map(|dt| dt.to_rfc3339()),
        created_by: Some(CreatedBy {
            user_id: row.owner_user_id,
            display_name: Some(row.owner_display_name),
            ..Default::default()
        }),
        created_at: Some(row.created_at.to_rfc3339()),
        updated_at: Some(row.updated_at.to_rfc3339()),
        config: row.config,
        platform_type: row.platform_type,
        platform_thread_key: row.platform_thread_key,
    }
}

// ---------------------------------------------------------------------------
// Thinking event details (full untruncated reasoning text)
// ---------------------------------------------------------------------------

/// Batch-insert full reasoning texts for thinking events that exceeded the
/// 200-char display limit. Each entry is encrypted with AES-256-GCM.
pub async fn store_thinking_event_details(
    db: &DbPool,
    encryption_key: &[u8; 32],
    message_id: &str,
    full_texts: &std::collections::HashMap<String, String>,
) -> kyomi_core::Result<()> {
    if full_texts.is_empty() {
        return Ok(());
    }
    for (event_id, full_text) in full_texts {
        let id = uuid::Uuid::new_v4().to_string();
        let encrypted = match encryption::encrypt(full_text, encryption_key) {
            Ok(enc) => enc,
            Err(e) => {
                tracing::warn!(
                    message_id = %message_id,
                    event_id = %event_id,
                    "Failed to encrypt thinking event detail: {e}"
                );
                continue;
            }
        };
        if let Err(e) = kyomi_core::db_execute!(
            db,
            "INSERT INTO thinking_event_details (id, message_id, event_id, full_text) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (message_id, event_id) DO NOTHING",
            &id,
            message_id,
            event_id.as_str(),
            &encrypted
        ) {
            tracing::warn!(
                message_id = %message_id,
                event_id = %event_id,
                "Failed to store thinking event detail: {e}"
            );
        }
    }
    Ok(())
}

/// Retrieve the full untruncated reasoning text for a single thinking event.
///
/// Authorization: joins through `chat_messages` and `chat_sessions` to verify
/// the requesting user owns (or has shared access to) the session.
pub async fn get_thinking_event_detail(
    db: &DbPool,
    encryption_key: &[u8; 32],
    message_id: &str,
    event_id: &str,
    user_id: &str,
    workspace_id: &str,
) -> kyomi_core::Result<Option<String>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        full_text: String,
    }
    let row = kyomi_core::db_fetch_optional!(
        db,
        Row,
        "SELECT ted.full_text FROM thinking_event_details ted \
         JOIN chat_messages cm ON cm.message_id = ted.message_id \
         JOIN chat_sessions cs ON cs.session_id = cm.session_id \
         WHERE ted.message_id = $1 AND ted.event_id = $2 \
           AND cs.user_id = $3 AND cs.workspace_id = $4",
        message_id,
        event_id,
        user_id,
        workspace_id
    )
    .map_err(|e| kyomi_core::Error::Internal(format!("failed to fetch thinking detail: {e}")))?;

    match row {
        Some(r) => {
            let decrypted = encryption::decrypt(&r.full_text, encryption_key)?;
            Ok(Some(decrypted))
        }
        None => Ok(None),
    }
}

/// Insert a completed assistant message and, in the same transaction, copy
/// every stored full-text reasoning row of `copy_details_from` onto it
/// (KYO-976, "Continue in Chat"). The text is copied as ciphertext: both
/// messages belong to one workspace and so share one encryption key. If any
/// row fails to copy the transaction rolls back and no message is created, so
/// a trace can never exist with only some of its full texts.
pub async fn add_assistant_message_with_thinking_details(
    db: &DbPool,
    encryption_key: &[u8; 32],
    session_id: &str,
    message_id: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    copy_details_from: Option<&str>,
) -> kyomi_core::Result<()> {
    let now = Utc::now();
    let encrypted_content = encryption::encrypt(content, encryption_key)?;
    let encrypted_metadata: Option<String> = match metadata {
        Some(m) => Some(encryption::encrypt_json(m, encryption_key)?),
        None => None,
    };

    let row = MessageRow {
        message_id,
        session_id,
        role: "assistant",
        encrypted_content: &encrypted_content,
        sent_by_user_id: None,
        created_at: now,
        current_time_user_tz: None,
        message_source: None,
        encrypted_metadata: encrypted_metadata.as_deref(),
        tool_call_id: None,
        tool_name: None,
        tool_calls: None,
        status: MessageStatus::Complete.as_str(),
    };

    let result = kyomi_core::db_with_pool!(db, |pool| async {
        let mut tx = pool.begin().await?;
        insert_message_row!(&mut *tx, row)?;
        if let Some(source) = copy_details_from {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT event_id, full_text FROM thinking_event_details WHERE message_id = $1",
            )
            .bind(source)
            .fetch_all(&mut *tx)
            .await?;
            for (event_id, full_text) in rows {
                sqlx::query(
                    "INSERT INTO thinking_event_details (id, message_id, event_id, full_text) \
                     VALUES ($1, $2, $3, $4)",
                )
                .bind(uuid::Uuid::new_v4().to_string())
                .bind(message_id)
                .bind(event_id)
                .bind(full_text)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok::<(), sqlx::Error>(())
    }
    .await);
    result.map_err(|e| {
        kyomi_core::Error::Internal(format!("failed to add assistant message with thinking details: {e}"))
    })?;

    touch_session_after_message(db, session_id, now).await
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use tracing::Level;

    use kyomi_test_tracing::capture_tracing;

    // Regression coverage for KYO-200: `thinking_event_details` existed only
    // as a Postgres migration (20260608000000_create_thinking_event_details.sql)
    // with no SQLite counterpart until migrations-sqlite/00027. Before that
    // migration existed, `store_thinking_event_details` failed with
    // "no such table: thinking_event_details" on every self-hosted agent run.

    use crate::test_support::{
        seed_two_users_one_workspace, seed_user, seed_workspace, sqlite_pool, test_key, test_pool,
    };

    /// Parameters for [`seed_chat_session`].
    ///
    /// Use [`SeedSession::new`] for the common `chat`, non-shared case, and
    /// the builder methods to override `session_type` / `shared` for the
    /// handful of tests that need something else.
    struct SeedSession<'a> {
        session_id: &'a str,
        user_id: &'a str,
        workspace_id: &'a str,
        session_type: &'a str,
        shared: bool,
        title: &'a str,
    }

    impl<'a> SeedSession<'a> {
        fn new(
            session_id: &'a str,
            user_id: &'a str,
            workspace_id: &'a str,
            title: &'a str,
        ) -> Self {
            Self {
                session_id,
                user_id,
                workspace_id,
                session_type: "chat",
                shared: false,
                title,
            }
        }

        fn shared(mut self, shared: bool) -> Self {
            self.shared = shared;
            self
        }

        fn session_type(mut self, session_type: &'a str) -> Self {
            self.session_type = session_type;
            self
        }
    }

    /// Seed a `chat_sessions` row directly (no encryption/service-layer
    /// dependency needed for most tests in this module).
    async fn seed_chat_session(sq: &sqlx::SqlitePool, s: SeedSession<'_>) {
        sqlx::query(
            "INSERT INTO chat_sessions \
             (session_id, user_id, workspace_id, title, model, session_type, shared) \
             VALUES ($1, $2, $3, $4, 'test-model', $5, $6)",
        )
        .bind(s.session_id)
        .bind(s.user_id)
        .bind(s.workspace_id)
        .bind(s.title)
        .bind(s.session_type)
        .bind(s.shared)
        .execute(sq)
        .await
        .expect("insert chat session");
    }

    /// Seed a `chat_messages` row, with control over `pinned` and
    /// `created_at` for tests that need to construct a specific message
    /// ordering (e.g. unread-count cutoff calculations). Pass `None` for
    /// `created_at` to let it default to "now".
    async fn seed_chat_message(
        sq: &sqlx::SqlitePool,
        message_id: &str,
        session_id: &str,
        pinned: bool,
        created_at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        let created_at = created_at.unwrap_or_else(Utc::now);
        sqlx::query(
            "INSERT INTO chat_messages (message_id, session_id, role, content, pinned, created_at) \
             VALUES ($1, $2, 'assistant', '', $3, $4)",
        )
        .bind(message_id)
        .bind(session_id)
        .bind(pinned)
        .bind(created_at)
        .execute(sq)
        .await
        .expect("insert chat message");
    }

    /// Seed a `conversation_read_status` row (the id column is
    /// autoincrement/`nextval`-defaulted on both backends, so it is omitted
    /// here). Pass `None` for `last_read_message_id` to cover the
    /// never-read branch of the unread-count calculation.
    async fn seed_read_status(
        sq: &sqlx::SqlitePool,
        session_id: &str,
        user_id: &str,
        last_read_message_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO conversation_read_status (session_id, user_id, last_read_message_id) \
             VALUES ($1, $2, $3)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(last_read_message_id)
        .execute(sq)
        .await
        .expect("insert conversation_read_status");
    }

    #[tokio::test]
    async fn store_and_fetch_thinking_event_detail_roundtrip_on_sqlite() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();

        seed_user(sq, "user-1", "user1@example.com").await;
        seed_workspace(sq, "ws-1", "user-1").await;
        seed_chat_session(
            sq,
            SeedSession::new("session-1", "user-1", "ws-1", "Test session"),
        )
        .await;
        seed_chat_message(sq, "message-1", "session-1", false, None).await;

        let mut full_texts = std::collections::HashMap::new();
        full_texts.insert(
            "event-1".to_string(),
            "the full untruncated reasoning text".to_string(),
        );

        store_thinking_event_details(&db, &key, "message-1", &full_texts)
            .await
            .expect("store thinking event details on sqlite");

        let fetched =
            get_thinking_event_detail(&db, &key, "message-1", "event-1", "user-1", "ws-1")
                .await
                .expect("fetch thinking event detail on sqlite");

        assert_eq!(
            fetched,
            Some("the full untruncated reasoning text".to_string())
        );

        // Wrong workspace must not see the detail (authorization join clause).
        let wrong_workspace =
            get_thinking_event_detail(&db, &key, "message-1", "event-1", "user-1", "ws-2")
                .await
                .expect("query with wrong workspace should not error");
        assert_eq!(wrong_workspace, None);
    }

    // ── Part B.1: owner-or-shared visibility predicate (get_session_info) ──

    #[tokio::test]
    async fn get_session_info_owner_can_see_own_private_session() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Private")).await;

        let result = get_session_info(&db, "user-a", "sess-1", Some("ws-1"))
            .await
            .expect("get_session_info query should succeed");
        assert!(result.is_some(), "owner must see their own private session");
    }

    #[tokio::test]
    async fn get_session_info_hides_another_users_private_session() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Private")).await;

        // user-b is a different user in the same workspace, but the session
        // is not shared — must NOT be visible to them.
        let result = get_session_info(&db, "user-b", "sess-1", Some("ws-1"))
            .await
            .expect("get_session_info query should succeed");
        assert!(
            result.is_none(),
            "user A's private session must not be returned to user B"
        );
    }

    #[tokio::test]
    async fn get_session_info_shared_session_is_visible_to_other_workspace_members() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-1", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        let result = get_session_info(&db, "user-b", "sess-1", Some("ws-1"))
            .await
            .expect("get_session_info query should succeed");
        assert!(
            result.is_some(),
            "a session explicitly marked shared=true IS returned to other workspace members"
        );
    }

    #[tokio::test]
    async fn get_session_info_shared_session_outside_the_workspace_is_hidden() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_workspace(sq, "ws-2", "user-b").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-1", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        // user-b is asking from a different workspace context (ws-2) — the
        // shared flag only grants visibility within the session's own workspace.
        let result = get_session_info(&db, "user-b", "sess-1", Some("ws-2"))
            .await
            .expect("get_session_info query should succeed");
        assert!(
            result.is_none(),
            "shared session must not leak across workspace boundaries"
        );
    }

    #[tokio::test]
    async fn get_session_info_own_session_returned_regardless_of_shared_flag() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-b").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-b", "ws-1", "Mine")).await;

        let result = get_session_info(&db, "user-b", "sess-1", Some("ws-1"))
            .await
            .expect("get_session_info query should succeed");
        assert!(result.is_some(), "B's own session must be visible to B");
    }

    // ── KYO-494: client-generated session id ────────────────────────────────
    //
    // Chat stream leaked across sessions because `ChatEngine::should_handle`
    // (kyomi-ui) treated "no session id yet" as "admit everything." The fix
    // is for the client to mint a session id up front and send it with the
    // first message, so it never has to filter on `None`. These tests cover
    // the server half: the id must be validated, and a collision with an
    // existing session (accidental or an attempted hijack) must be rejected
    // outright — never upserted.

    #[test]
    fn validate_client_session_id_accepts_well_formed_uuid() {
        let id = uuid::Uuid::new_v4().to_string();
        assert!(validate_client_session_id(&id).is_ok());
    }

    #[test]
    fn validate_client_session_id_rejects_malformed_input() {
        assert!(
            matches!(
                validate_client_session_id("not-a-uuid"),
                Err(kyomi_core::Error::BadRequest(_))
            ),
            "a non-UUID string must be rejected as BadRequest"
        );
        assert!(validate_client_session_id("").is_err());
        assert!(validate_client_session_id("'; DROP TABLE chat_sessions; --").is_err());
    }

    #[tokio::test]
    async fn create_session_with_id_rejects_collision_instead_of_upserting() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_workspace(sq, "ws-2", "user-b").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-collide", "user-a", "ws-1", "A's session"),
        )
        .await;

        // user-b attempts to create a brand-new session reusing user-a's
        // existing id — this must fail, not silently take the row over.
        let result =
            create_session_with_id(&db, "user-b", "ws-2", "sess-collide", None, "chat", None)
                .await;

        assert!(
            matches!(result, Err(kyomi_core::Error::Conflict(_))),
            "a colliding session id must be rejected, not upserted: {result:?}"
        );

        // The original row must be completely untouched.
        let untouched = get_session_info(&db, "user-a", "sess-collide", Some("ws-1"))
            .await
            .expect("get_session_info should succeed")
            .expect("user-a's session must still exist");
        assert_eq!(
            untouched.user_id, "user-a",
            "collision must not overwrite the original owner"
        );
    }

    #[tokio::test]
    async fn prepare_chat_dispatch_ready_persists_user_message_before_agent_runs() {
        // KYO-492: before the fix, the `skip_ai=false` (AI) path returned
        // `Ready` without writing anything — the write was deferred to
        // `ChatAgentAdapter::persist_after_chat`, which only ran once the
        // whole agent loop finished. Because `prepare_chat_dispatch`
        // returns before the agent is even spawned, this return point IS
        // the "agent still running" window the bug describes — a faithful
        // and much cheaper equivalent of stubbing a blocking agent. On
        // unfixed code the assertions below fail: `get_session_messages`
        // returns an empty list, because nothing has been written yet.
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;

        let manager = crate::websocket::WebSocketManager::new(None, db.clone());
        let (_, mut receiver) = manager.connect("user-a").expect("notification receiver");
        let client_sid = uuid::Uuid::new_v4().to_string();
        let outcome = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: Some(&manager),
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id: &client_sid,
            is_new_session: true,
            message: "what was Q4 revenue",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: false,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "test-instance",
        })
        .await
        .expect("prepare_chat_dispatch should succeed for the AI path");

        let ChatDispatchOutcome::Ready { user_message_id, .. } = outcome else {
            panic!("skip_ai=false must return Ready");
        };

        let mut created = None;
        while let Ok(frame) = receiver.try_recv() {
            let frame: kyomi_core::WebSocketMessage = serde_json::from_str(&frame).expect("notification JSON");
            if frame.message_type == kyomi_core::MessageType::SessionCreated {
                created = Some(frame);
            }
        }
        let created = created.expect("durable new-session dispatch emits session_created");
        assert_eq!(created.workspace_id.as_deref(), Some("ws-1"));
        assert_eq!(created.session_id.as_deref(), Some(client_sid.as_str()));

        let messages = get_session_messages(&db, &key, &client_sid, 100)
            .await
            .expect("get_session_messages should succeed");

        // KYO-493: the AI path now also pre-inserts an assistant
        // placeholder alongside the user message (see
        // prepare_chat_dispatch_ready_preinserts_in_progress_assistant_placeholder
        // below) — filter to the user row this test is actually about, so
        // that addition doesn't weaken the guarantee this test predates.
        let user_messages: Vec<_> =
            messages.iter().filter(|m| m.message_type == "user").collect();

        assert_eq!(
            user_messages.len(),
            1,
            "the user's message must be durable the instant prepare_chat_dispatch \
             returns Ready, before the agent loop is even spawned — not deferred to \
             ChatAgentAdapter::persist_after_chat, which only runs after the whole \
             agent loop finishes"
        );
        assert_eq!(
            user_messages[0].message_id, user_message_id,
            "the stored row must carry the same id returned in the Ready outcome, \
             so the persisted id matches the id streamed to the client"
        );
        assert_eq!(
            user_messages[0].content, "what was Q4 revenue",
            "the stored content must be the raw message the user sent, not the \
             metadata-prefixed form agent.chat() builds for the LLM via \
             build_metadata_prefix"
        );
    }

    // ── KYO-493: assistant placeholder pre-inserted at dispatch ────────────
    //
    // Failure scenario from the ticket: re-enter a chat that is mid-response
    // and there is nothing durable for it — not even an empty row — until
    // the agent loop finishes. This test reproduces the exact reproduction
    // steps: dispatch a turn, then (before any agent code runs — this
    // function returns before the agent is even spawned) read the
    // session's state back and assert an assistant row already exists.
    //
    // On unfixed code this fails: `get_message_status` returns `None` for
    // `assistant_message_id` (no row exists yet), and `get_session_messages`
    // returns only the one user row.

    #[tokio::test]
    async fn prepare_chat_dispatch_ready_preinserts_in_progress_assistant_placeholder() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;

        let client_sid = uuid::Uuid::new_v4().to_string();
        let outcome = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id: &client_sid,
            is_new_session: true,
            message: "what was Q4 revenue",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: false,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "kyomi-api-7f8b9-x2k4p",
        })
        .await
        .expect("prepare_chat_dispatch should succeed for the AI path");

        let ChatDispatchOutcome::Ready { assistant_message_id, .. } = outcome else {
            panic!("skip_ai=false must return Ready");
        };

        let status = get_message_status(&db, &assistant_message_id)
            .await
            .expect("get_message_status should succeed")
            .expect(
                "an assistant row for the dispatched assistant_message_id must exist \
                 before the agent is even spawned",
            );
        assert_eq!(
            status.0,
            MessageStatus::InProgress,
            "the pre-inserted placeholder must be status=in_progress, not the \
             complete-by-default the migration gives every other row"
        );
        assert_eq!(
            status.1.as_deref(),
            None,
            "queued acceptance has no execution owner until a worker claims it"
        );

        // Also visible through the normal read path — get_session_messages
        // does not filter out an empty-content assistant row the way
        // get_agent_messages does (that filter exists precisely so this
        // placeholder is never fed back into the LLM's context).
        let messages = get_session_messages(&db, &key, &client_sid, 100)
            .await
            .expect("get_session_messages should succeed");
        let assistant_row = messages
            .iter()
            .find(|m| m.message_id == assistant_message_id)
            .expect("the placeholder row must be readable through get_session_messages too");
        assert_eq!(assistant_row.message_type, "assistant");
        assert_eq!(assistant_row.content, "", "the placeholder starts with no content");
    }

    #[tokio::test]
    async fn prepare_chat_dispatch_skip_ai_stores_exactly_one_user_message() {
        // Regression guard: hoisting the write out of the `skip_ai` branch
        // (KYO-492) must not change this path's behaviour at all.
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;

        let client_sid = uuid::Uuid::new_v4().to_string();
        let outcome = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id: &client_sid,
            is_new_session: true,
            message: "log this only",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: true,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "test-instance",
        })
        .await
        .expect("prepare_chat_dispatch should succeed for the skip_ai path");

        let ChatDispatchOutcome::SkippedAi { user_message_id, .. } = outcome else {
            panic!("skip_ai=true must return SkippedAi");
        };

        let messages = get_session_messages(&db, &key, &client_sid, 100)
            .await
            .expect("get_session_messages should succeed");

        assert_eq!(
            messages.len(),
            1,
            "the skip_ai path must still store exactly one user message, unchanged \
             by hoisting the write above the skip_ai branch"
        );
        assert_eq!(messages[0].message_id, user_message_id);
        assert_eq!(messages[0].content, "log this only");
    }

    #[tokio::test]
    async fn prepare_chat_dispatch_creates_session_with_client_supplied_id() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;

        let client_sid = uuid::Uuid::new_v4().to_string();
        let outcome = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id: &client_sid,
            is_new_session: true,
            message: "hello",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: true,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "test-instance",
        })
        .await
        .expect("prepare_chat_dispatch should succeed for a fresh client id");

        let ChatDispatchOutcome::SkippedAi { session_id, .. } = outcome else {
            panic!("skip_ai=true must return SkippedAi");
        };
        assert_eq!(
            session_id, client_sid,
            "server must use the client-supplied id verbatim, never generate its own"
        );

        let stored = get_session_info(&db, "user-a", &client_sid, Some("ws-1"))
            .await
            .expect("get_session_info should succeed")
            .expect("session must have been created under the client's id");
        assert_eq!(stored.session_id, client_sid);
    }

    #[tokio::test]
    async fn prepare_chat_dispatch_rejects_malformed_client_session_id() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;

        let result = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id: "not-a-real-uuid",
            is_new_session: true,
            message: "hello",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: true,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "test-instance",
        })
        .await;

        assert!(
            matches!(result, Err(kyomi_core::Error::BadRequest(_))),
            "a malformed client session id must be rejected: {result:?}"
        );
    }

    #[tokio::test]
    async fn prepare_chat_dispatch_rejects_client_id_colliding_with_another_users_session() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;
        seed_workspace(sq, "ws-2", "user-b").await;
        let victim_sid = uuid::Uuid::new_v4().to_string();
        seed_chat_session(
            sq,
            SeedSession::new(&victim_sid, "user-a", "ws-1", "A's private chat"),
        )
        .await;

        // user-b's client claims user-a's real (well-formed) session id is a
        // brand-new session it is creating — whether by accident or as a
        // deliberate hijack attempt, this must never succeed.
        let result = prepare_chat_dispatch(ChatDispatchParams {
            db: &db,
            encryption_key: &key,
            ws_manager: None,
            user_id: "user-b",
            workspace_id: "ws-2",
            user_display_name: "User B",
            session_id: &victim_sid,
            is_new_session: true,
            message: "hijack attempt",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai: true,
            client_msg_id: None,
            execution_context: None, chat_backend: None,
            owner_instance: "test-instance",
        })
        .await;

        assert!(
            matches!(result, Err(kyomi_core::Error::Conflict(_))),
            "a client-supplied id colliding with an existing session must be rejected: {result:?}"
        );

        // user-a's session must be completely unaffected.
        let untouched = get_session_info(&db, "user-a", &victim_sid, Some("ws-1"))
            .await
            .expect("get_session_info should succeed")
            .expect("user-a's session must still exist, untouched");
        assert_eq!(untouched.user_id, "user-a");
    }

    // ── Part B.2: list_sessions_for_sync (post-KYO-174 sync path) ──────────

    #[tokio::test]
    async fn list_sessions_for_sync_excludes_other_users_private_sessions() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-a-private", "user-a", "ws-1", "A private"),
        )
        .await;

        let synced = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync should succeed");
        let ids: Vec<&str> = synced
            .iter()
            .filter_map(|v| v.get("session_id").and_then(|s| s.as_str()))
            .collect();
        assert!(
            !ids.contains(&"sess-a-private"),
            "sync list for user-b must not include user-a's private session; got {ids:?}"
        );
    }

    #[tokio::test]
    async fn list_sessions_for_sync_includes_shared_sessions_from_other_users() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-a-shared", "user-a", "ws-1", "A shared").shared(true),
        )
        .await;

        let synced = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync should succeed");
        let ids: Vec<&str> = synced
            .iter()
            .filter_map(|v| v.get("session_id").and_then(|s| s.as_str()))
            .collect();
        assert!(
            ids.contains(&"sess-a-shared"),
            "sync list for user-b must include user-a's shared session; got {ids:?}"
        );
    }

    #[tokio::test]
    async fn list_sessions_for_sync_includes_own_private_sessions() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-b").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-b-own", "user-b", "ws-1", "B's own"),
        )
        .await;

        let synced = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync should succeed");
        let ids: Vec<&str> = synced
            .iter()
            .filter_map(|v| v.get("session_id").and_then(|s| s.as_str()))
            .collect();
        assert!(
            ids.contains(&"sess-b-own"),
            "sync list for user-b must include user-b's own session; got {ids:?}"
        );
    }

    #[tokio::test]
    async fn list_sessions_for_sync_excludes_non_chat_session_types() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-b").await;
        // A watch_execution session owned by user-b, in their own workspace —
        // must still be excluded because the sync path is chat-sessions-only
        // (see docs/SYNC_ENGINE_ARCHITECTURE.md: `session_type = 'chat'` filter).
        seed_chat_session(
            sq,
            SeedSession::new("sess-watch-exec", "user-b", "ws-1", "Watch run")
                .session_type("watch_execution"),
        )
        .await;

        let synced = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync should succeed");
        let ids: Vec<&str> = synced
            .iter()
            .filter_map(|v| v.get("session_id").and_then(|s| s.as_str()))
            .collect();
        assert!(
            !ids.contains(&"sess-watch-exec"),
            "non-chat session_type must never appear in the sync list; got {ids:?}"
        );
    }

    #[tokio::test]
    async fn list_sessions_for_sync_excludes_sessions_from_other_workspaces() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-b").await;
        seed_workspace(sq, "ws-2", "user-b").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-other-ws", "user-b", "ws-2", "Other ws"),
        )
        .await;

        let synced = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync should succeed");
        let ids: Vec<&str> = synced
            .iter()
            .filter_map(|v| v.get("session_id").and_then(|s| s.as_str()))
            .collect();
        assert!(
            !ids.contains(&"sess-other-ws"),
            "sync list scoped to ws-1 must not include a session from ws-2; got {ids:?}"
        );
    }

    /// KYO-480: `count_sessions_for_sync` must apply the exact same
    /// `session_type = 'chat' AND (user_id = $2 OR shared = true)` scoping
    /// as `list_sessions_for_sync` — a leaked or under-counted total here
    /// would give the client's sync-reconciliation check a wrong ground
    /// truth to compare against, defeating the point of KYO-480.
    #[tokio::test]
    async fn count_sessions_for_sync_matches_list_scoping() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_user(sq, "user-b", "user-b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;

        seed_chat_session(
            sq,
            SeedSession::new("sess-a-private", "user-a", "ws-1", "A private"),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-a-shared", "user-a", "ws-1", "A shared").shared(true),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-b-own", "user-b", "ws-1", "B's own"),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-watch-exec", "user-b", "ws-1", "Watch run")
                .session_type("watch_execution"),
        )
        .await;

        let bs_count = count_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("count_sessions_for_sync for user-b");
        let bs_list = list_sessions_for_sync(&db, "ws-1", "user-b")
            .await
            .expect("list_sessions_for_sync for user-b");

        // user-b should see: their own session + user-a's shared session.
        // Excluded: user-a's private session (not shared, not user-b's), and
        // the non-chat session_type row regardless of owner.
        assert_eq!(bs_count, 2, "count must include B's own session and A's shared session only");
        assert_eq!(
            bs_count as usize,
            bs_list.len(),
            "count and list must agree — they are the same visibility scope over the same rows"
        );
    }

    // ── KYO-491: the three snapshot producers must emit identical JSON ─────

    /// The core invariant of KYO-491: `write_new_session_sync_entry`'s own
    /// `sync_log` write (the new-session path — the standalone
    /// `create_session` this test used to exercise directly was removed by
    /// KYO-494/#402 in favor of client-generated session ids), `fetch_session_snapshot`'s
    /// live broadcast, and `list_sessions_for_sync`'s bootstrap all build
    /// their JSON through the same [`session_snapshot_json`] function, so
    /// for a given session row they cannot drift on field names, timestamp
    /// format, or hardcoded placeholder values — the exact bug this ticket
    /// fixes (three independent implementations disagreeing on shape and
    /// on `CAST(... AS TEXT)` vs. RFC3339 timestamps).
    ///
    /// Pins the actual `sync_log.data` row `write_new_session_sync_entry`
    /// wrote — not a re-derived call to `fetch_session_snapshot` — so a
    /// regression that makes it go back to hand-building a partial
    /// snapshot would be caught even though `fetch_session_snapshot` itself
    /// still works correctly.
    #[tokio::test]
    async fn all_three_snapshot_producers_emit_byte_identical_json_for_the_same_session() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;

        // Producer 1: write_new_session_sync_entry's sync_log Insert — the
        // real new-session flow (validate_client_session_id +
        // create_session_with_id + write_new_session_sync_entry), since
        // KYO-494/#402 removed the standalone create_session this test used
        // to call directly.
        let session_id = uuid::Uuid::new_v4().to_string();
        create_session_with_id(&db, "user-a", "ws-1", &session_id, None, "chat", None)
            .await
            .expect("create_session_with_id should succeed");
        write_new_session_sync_entry(&db, &session_id).await;

        let entries = sync_log_service::get_entries_since(&db, "ws-1", 0, "user-a", 50)
            .await
            .expect("get_entries_since should succeed");
        let insert_entry = entries
            .iter()
            .find(|e| e.entity_id == session_id)
            .expect("write_new_session_sync_entry must write a sync_log entry for the new session");
        let insert_snapshot = insert_entry
            .data
            .clone()
            .expect("write_new_session_sync_entry's sync_log entry must carry a full snapshot, not a Delete");

        // Producer 2: fetch_session_snapshot (live broadcast path).
        let (_, broadcast_snapshot) = fetch_session_snapshot(&db, &session_id)
            .await
            .expect("fetch_session_snapshot should succeed")
            .expect("the session must exist");

        // Producer 3: list_sessions_for_sync (bootstrap path).
        let synced = list_sessions_for_sync(&db, "ws-1", "user-a")
            .await
            .expect("list_sessions_for_sync should succeed");
        let bootstrap_snapshot = synced
            .into_iter()
            .find(|v| v.get("session_id").and_then(|s| s.as_str()) == Some(session_id.as_str()))
            .expect("bootstrap list must include the freshly created session");

        assert_eq!(
            insert_snapshot, broadcast_snapshot,
            "write_new_session_sync_entry's sync_log snapshot must match \
             fetch_session_snapshot's — a delta replay of the Insert and a live broadcast \
             must converge on identical session state"
        );
        assert_eq!(
            broadcast_snapshot, bootstrap_snapshot,
            "fetch_session_snapshot and list_sessions_for_sync must emit identical JSON for \
             the same row — a live update and a bootstrap must converge on identical session \
             state"
        );

        // The shared shape itself: RFC3339 timestamps, no user_id/workspace_id
        // leaking to the top level, created_by populated, real (zero) counts.
        assert!(
            broadcast_snapshot.get("user_id").is_none(),
            "user_id is not a ChatSessionItem field and must not appear in the snapshot"
        );
        assert!(
            broadcast_snapshot.get("workspace_id").is_none(),
            "workspace_id is not a ChatSessionItem field and must not appear in the snapshot"
        );
        let created_by = broadcast_snapshot
            .get("created_by")
            .expect("created_by must be populated on every path");
        assert_eq!(
            created_by.get("user_id").and_then(|v| v.as_str()),
            Some("user-a"),
        );
        assert_eq!(broadcast_snapshot["message_count"], 0);
        assert_eq!(broadcast_snapshot["pinned_count"], 0);
        let created_at = broadcast_snapshot["created_at"]
            .as_str()
            .expect("created_at must be a string");
        chrono::DateTime::parse_from_rfc3339(created_at)
            .unwrap_or_else(|e| panic!("created_at {created_at:?} must be RFC3339: {e}"));
        let updated_at = broadcast_snapshot["updated_at"]
            .as_str()
            .expect("updated_at must be a string");
        chrono::DateTime::parse_from_rfc3339(updated_at)
            .unwrap_or_else(|e| panic!("updated_at {updated_at:?} must be RFC3339: {e}"));
    }

    /// `add_message` and `update_session` route their sync_log write through
    /// the same builder — this pins that a session with real messages/pins
    /// reports real, non-hardcoded counts (not `fetch_session_snapshot`'s
    /// pre-KYO-491 `message_count: 0, pinned_count: 0` regardless of
    /// content).
    #[tokio::test]
    async fn fetch_session_snapshot_reports_real_message_and_pinned_counts() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Title")).await;
        seed_chat_message(sq, "msg-1", "sess-1", true, None).await;
        seed_chat_message(sq, "msg-2", "sess-1", false, None).await;

        let (_, snapshot) = fetch_session_snapshot(&db, "sess-1")
            .await
            .expect("fetch_session_snapshot should succeed")
            .expect("session must exist");

        assert_eq!(
            snapshot["message_count"], 2,
            "message_count must reflect the real row count, not a hardcoded 0: {snapshot}"
        );
        assert_eq!(
            snapshot["pinned_count"], 1,
            "pinned_count must reflect the real pinned row count, not a hardcoded 0: {snapshot}"
        );
    }

    // ── KYO-258: set_session_shared persists sync_log for offline members ──

    #[tokio::test]
    async fn offline_non_owner_converges_via_delta_after_session_shared() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_two_users_one_workspace(sq, "user-a@test.local", "user-b@test.local").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Private")).await;

        // user-b's last-synced cursor, captured before the transition —
        // simulates being offline while it happens.
        let cursor = sync_log_service::get_latest_sync_id(&db, "ws-1")
            .await
            .expect("cursor");

        let updated = set_session_shared(&db, "sess-1", true)
            .await
            .expect("set_session_shared(true) should succeed");
        assert!(updated, "sharing an existing session must report a row updated");
        // Deliberately no call to broadcast_chat_session_sync — user-b was
        // offline and never received a live push.

        let entries = sync_log_service::get_entries_since(&db, "ws-1", cursor, "user-b", 50)
            .await
            .expect("get_entries_since for user-b");

        let entry = entries
            .iter()
            .find(|e| e.entity_id == "sess-1")
            .expect("offline non-owner's delta must include the newly-shared session");
        assert!(matches!(entry.action, SyncActionType::Update));
        assert!(
            entry.data.is_some(),
            "delta entry must carry the snapshot so the client can render it: {entry:?}"
        );
    }

    #[tokio::test]
    async fn offline_members_converge_via_delta_after_session_unshared() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_two_users_one_workspace(sq, "user-a@test.local", "user-b@test.local").await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-1", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        let cursor = sync_log_service::get_latest_sync_id(&db, "ws-1")
            .await
            .expect("cursor");

        let updated = set_session_shared(&db, "sess-1", false)
            .await
            .expect("set_session_shared(false) should succeed");
        assert!(updated, "unsharing an existing session must report a row updated");
        // No live broadcast fired — both members were offline.

        let non_owner_entries =
            sync_log_service::get_entries_since(&db, "ws-1", cursor, "user-b", 50)
                .await
                .expect("get_entries_since for user-b");
        assert_eq!(
            non_owner_entries.len(),
            1,
            "offline non-owner must see exactly the eviction, nothing else: {non_owner_entries:?}"
        );
        assert!(matches!(non_owner_entries[0].action, SyncActionType::Delete));
        assert_eq!(non_owner_entries[0].entity_id, "sess-1");

        let owner_entries = sync_log_service::get_entries_since(&db, "ws-1", cursor, "user-a", 50)
            .await
            .expect("get_entries_since for user-a");
        assert_eq!(
            owner_entries.len(),
            2,
            "offline owner's delta must contain both the eviction row and the \
             follow-up snapshot that restores it: {owner_entries:?}"
        );
        assert!(matches!(owner_entries[0].action, SyncActionType::Delete));
        assert!(matches!(owner_entries[1].action, SyncActionType::Update));
        assert!(
            owner_entries[1].data.is_some(),
            "owner's restoring update must carry the fresh snapshot: {owner_entries:?}"
        );
        assert!(
            owner_entries[0].sync_id < owner_entries[1].sync_id,
            "Delete must be applied before Update, or the owner ends up evicted too"
        );
    }

    // ── KYO-270: set_session_shared must report `Ok(false)` — not swallow
    //    the miss — when the UPDATE matches zero rows, in both directions.
    //    This pins the contract `share_session` / `unshare_session`
    //    (crates/kyomi-ui/src/server_fns/chat.rs) depend on to distinguish
    //    a real share/unshare from a session that vanished between their
    //    ownership SELECT and this UPDATE (e.g. deleted concurrently). The
    //    service already returns `Ok(false)` for the zero-row case today —
    //    these tests do not exercise the caller-side bug (the callers used
    //    to discard the bool entirely); see the server_fns for that fix.

    #[tokio::test]
    async fn set_session_shared_true_reports_no_row_updated_for_unknown_session() {
        let db = test_pool().await;

        let updated = set_session_shared(&db, "does-not-exist", true)
            .await
            .expect("set_session_shared(true) must not error on a missing session");
        assert!(
            !updated,
            "sharing a session that doesn't exist must report no row updated, \
             not be indistinguishable from a real share"
        );
    }

    #[tokio::test]
    async fn set_session_shared_false_reports_no_row_updated_for_unknown_session() {
        let db = test_pool().await;

        let updated = set_session_shared(&db, "does-not-exist", false)
            .await
            .expect("set_session_shared(false) must not error on a missing session");
        assert!(
            !updated,
            "unsharing a session that doesn't exist must report no row updated, \
             not be indistinguishable from a real unshare"
        );
    }

    // ── KYO-269: fetch_session_snapshot must not collapse "absent" and
    //    "query failed" into the same `None` ──

    #[tokio::test]
    async fn fetch_session_snapshot_returns_snapshot_for_existing_chat_session() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Title")).await;

        let (workspace_id, snapshot) = fetch_session_snapshot(&db, "sess-1")
            .await
            .expect("query must succeed")
            .expect("existing chat session must yield Some");
        assert_eq!(workspace_id, "ws-1");
        assert_eq!(snapshot.get("session_id").and_then(|v| v.as_str()), Some("sess-1"));
    }

    #[tokio::test]
    async fn fetch_session_snapshot_missing_session_is_ok_none_not_err() {
        let db = test_pool().await;

        let result = fetch_session_snapshot(&db, "does-not-exist")
            .await
            .expect("a genuinely-missing session must be Ok(None), never Err");
        assert!(
            result.is_none(),
            "a session_id with no matching row must yield Ok(None): {result:?}"
        );
    }

    #[tokio::test]
    async fn fetch_session_snapshot_non_chat_session_type_is_ok_none() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        // The row exists but isn't session_type='chat' — the sync path's
        // "absent" case includes this, not just a missing row entirely.
        seed_chat_session(
            sq,
            SeedSession::new("sess-watch-exec", "user-a", "ws-1", "Watch run")
                .session_type("watch_execution"),
        )
        .await;

        let result = fetch_session_snapshot(&db, "sess-watch-exec")
            .await
            .expect("query must succeed even though the row is the wrong session_type");
        assert!(
            result.is_none(),
            "a non-chat session_type row must yield Ok(None), not Some: {result:?}"
        );
    }

    #[tokio::test]
    async fn fetch_session_snapshot_query_failure_is_err_not_ok_none() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Title")).await;

        // Force a real sqlx query failure (not a mock): closing the pool
        // makes every subsequent query return `sqlx::Error::PoolClosed`,
        // exercising the actual failure path a saturated/dropped pool would
        // hit in production — not something asserted about our own fake.
        sq.close().await;

        let result = fetch_session_snapshot(&db, "sess-1").await;
        assert!(
            result.is_err(),
            "a query failure against a session that still exists must surface as \
             Err, not silently collapse into the same Ok(None) as a genuine miss: {result:?}"
        );
    }

    // ── Delete-row visibility (KYO-313) ──────────────────────────────────
    //
    // Both delete paths read `shared` *before* the `DELETE`, because the
    // `chat_sessions` row is gone afterwards: nothing can recompute the
    // value, and a deleted entity is never mutated again, so a wrong
    // `is_workspace_visible` on the `Delete` row is permanent. These tests
    // drive the real delete functions and assert through the real
    // `get_entries_since` filter, so moving those reads after the `DELETE`
    // (or hardcoding the flag) fails them.

    /// Seeds `ws-1` with two members: `user-a` (workspace owner) and
    /// `user-b`, who owns nothing and is shown nothing by default.
    async fn seed_two_member_workspace(db: &DbPool) {
        let sq = sqlite_pool(db);
        seed_user(sq, "user-a", "a@test.local").await;
        seed_user(sq, "user-b", "b@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
    }

    /// The sync delta `user_id` would receive from a cold start.
    async fn delta_for(db: &DbPool, user_id: &str) -> Vec<kyomi_types::sync::SyncAction> {
        crate::sync_log_service::get_entries_since(db, "ws-1", 0, user_id, 100)
            .await
            .expect("read sync delta")
    }

    fn delete_rows_for<'a>(
        delta: &'a [kyomi_types::sync::SyncAction],
        entity_id: &str,
    ) -> Vec<&'a kyomi_types::sync::SyncAction> {
        delta
            .iter()
            .filter(|a| a.entity_id == entity_id && matches!(a.action, SyncActionType::Delete))
            .collect()
    }

    #[tokio::test]
    async fn delete_of_shared_session_reaches_non_owners() {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        seed_chat_session(
            sqlite_pool(&db),
            SeedSession::new("sess-shared", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        assert!(
            delete_session(&db, "user-a", "sess-shared", Some("ws-1"))
                .await
                .expect("delete shared session"),
            "the seeded session should have been deleted"
        );

        let delta_b = delta_for(&db, "user-b").await;
        let deletes = delete_rows_for(&delta_b, "sess-shared");
        assert_eq!(
            deletes.len(),
            1,
            "non-owner must receive exactly one Delete row for a shared \
             session, got delta: {delta_b:?}"
        );
        assert_eq!(deletes[0].entity_type, entity_types::CHAT_SESSION);
    }

    #[tokio::test]
    async fn delete_of_private_session_stays_hidden_from_non_owners() {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-private", "user-a", "ws-1", "Private"),
        )
        .await;
        // A shared session, also deleted, so user-b's delta is non-empty and
        // the "no rows for sess-private" assertion is a real filter result
        // rather than an empty query.
        seed_chat_session(
            sq,
            SeedSession::new("sess-shared", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        for sid in ["sess-private", "sess-shared"] {
            assert!(
                delete_session(&db, "user-a", sid, Some("ws-1"))
                    .await
                    .expect("delete session"),
                "the seeded session {sid} should have been deleted"
            );
        }

        let delta_b = delta_for(&db, "user-b").await;
        assert_eq!(
            delete_rows_for(&delta_b, "sess-shared").len(),
            1,
            "control: the shared session's Delete must reach user-b, otherwise \
             the assertion below proves nothing"
        );
        assert!(
            delta_b.iter().all(|a| a.entity_id != "sess-private"),
            "a member who could never see the session must not learn of its \
             existence from its deletion; got delta: {delta_b:?}"
        );

        // The owner still needs the Delete to evict their own cached copy.
        let delta_a = delta_for(&db, "user-a").await;
        let owner_deletes = delete_rows_for(&delta_a, "sess-private");
        assert_eq!(
            owner_deletes.len(),
            1,
            "owner must receive the Delete row for their own private session, \
             got delta: {delta_a:?}"
        );
        assert_eq!(owner_deletes[0].entity_type, entity_types::CHAT_SESSION);
    }

    #[tokio::test]
    async fn bulk_delete_sessions_scopes_delete_rows_per_session_visibility() {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-private", "user-a", "ws-1", "Private"),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-shared", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;

        // Both ids in one call: the write site looks each one up in a map
        // built before the deletes, so a single collapsed value would show up
        // as one of the two assertions below failing.
        let deleted = bulk_delete_sessions(
            &db,
            "user-a",
            &["sess-private".to_string(), "sess-shared".to_string()],
            "ws-1",
        )
        .await
        .expect("bulk delete sessions");
        assert_eq!(deleted, 2, "both seeded sessions should have been deleted");

        let delta_b = delta_for(&db, "user-b").await;
        let shared_deletes = delete_rows_for(&delta_b, "sess-shared");
        assert_eq!(
            shared_deletes.len(),
            1,
            "non-owner must receive the shared session's Delete row, got \
             delta: {delta_b:?}"
        );
        assert_eq!(shared_deletes[0].entity_type, entity_types::CHAT_SESSION);
        assert!(
            delta_b.iter().all(|a| a.entity_id != "sess-private"),
            "the non-shared session must stay invisible to a non-owner even in \
             a bulk delete; got delta: {delta_b:?}"
        );

        let delta_a = delta_for(&db, "user-a").await;
        assert_eq!(
            delete_rows_for(&delta_a, "sess-private").len(),
            1,
            "owner must receive the Delete row for their own private session, \
             got delta: {delta_a:?}"
        );
    }

    // ── Visibility-read failure must not write a wrong Delete row (KYO-354) ─
    //
    // Before this fix, the `shared` read in both delete paths swallowed its
    // own query error via `.ok().flatten()` and defaulted to `false`. A
    // transient DB error on that read therefore collapsed into "private" and
    // let the DELETE(s) proceed, permanently stranding the session in
    // non-owners' caches. `delete_session`'s read also moved earlier in this
    // change -- ahead of the `chat_messages` DELETE, not just the
    // `chat_sessions` DELETE -- so its test additionally asserts the
    // messages survive, which is what proves the reordering rather than just
    // the error propagation.
    //
    // These break only the visibility read by dropping the `shared` column
    // itself (SQLite >= 3.35 `ALTER TABLE ... DROP COLUMN`, confirmed against
    // this crate's bundled libsqlite3-sys 0.30.1). No other query in either
    // function references `shared`, so the ownership lookups and the
    // `owned_ids` query in `bulk_delete_sessions` are unaffected -- a pass
    // here isolates the fix under test rather than a broader outage.
    //
    // SQLite refuses to drop a column referenced by an index or trigger.
    // Remove those prerequisites only in this isolated fixture so dropping
    // `shared` still injects a failure in the production visibility SELECT.
    // The privacy triggers reference NEW.shared on INSERT/UPDATE; neither
    // trigger protects DELETE or substitutes for the error propagation tested.
    async fn break_session_visibility_read(sq: &sqlx::SqlitePool) {
        sqlx::query("DROP INDEX idx_chat_sessions_shared")
            .execute(sq)
            .await
            .expect("drop shared index");
        for trigger in [
            "personal_mcp_private_session",
            "personal_mcp_private_session_insert",
        ] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DROP TRIGGER {trigger}")))
                .execute(sq)
                .await
                .expect("drop fixture privacy trigger referencing shared");
        }
        sqlx::query("ALTER TABLE chat_sessions DROP COLUMN shared")
            .execute(sq)
            .await
            .expect("drop shared column");
    }

    #[tokio::test]
    async fn delete_session_propagates_visibility_read_failure_instead_of_writing_wrong_delete()
    {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-shared", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;
        seed_chat_message(sq, "msg-1", "sess-shared", false, None).await;

        break_session_visibility_read(sq).await;

        let result = delete_session(&db, "user-a", "sess-shared", Some("ws-1")).await;
        assert!(
            result.is_err(),
            "a failed visibility read must propagate as an error, not \
             collapse into a successful delete: {result:?}"
        );

        let session_still_exists: Option<(String,)> =
            sqlx::query_as("SELECT session_id FROM chat_sessions WHERE session_id = $1")
                .bind("sess-shared")
                .fetch_optional(sq)
                .await
                .expect("query chat_sessions");
        assert!(
            session_still_exists.is_some(),
            "the session row must survive a failed visibility read -- the \
             DELETE must not run when the read ahead of it fails"
        );

        let messages_still_exist: Vec<(String,)> =
            sqlx::query_as("SELECT message_id FROM chat_messages WHERE session_id = $1")
                .bind("sess-shared")
                .fetch_all(sq)
                .await
                .expect("query chat_messages");
        assert_eq!(
            messages_still_exist.len(),
            1,
            "the messages must survive too -- this is what proves the \
             visibility read now runs ahead of the message DELETE, not just \
             the session DELETE"
        );

        let delta_b = delta_for(&db, "user-b").await;
        assert!(
            delete_rows_for(&delta_b, "sess-shared").is_empty(),
            "non-owner delta must carry no Delete row for a delete that \
             never happened, got delta: {delta_b:?}"
        );
    }

    // ── workspace_id resolution failure must not write a wrong Delete row
    //    (KYO-381) ───────────────────────────────────────────────────────
    //
    // When the caller omits workspace_id, delete_session resolves it itself
    // by reading it back from the row before deleting. Before this fix, a
    // failed read there was swallowed via `.ok().flatten()` into `None`,
    // which (a) let both deletes proceed anyway and (b) then hit the
    // `resolved_wid.is_none()` branch below, which only logs a `warn!` and
    // skips the sync_log write entirely -- for every workspace member,
    // including the owner. A deleted entity is never mutated again, so a
    // missing Delete row here is never corrected: the session stays cached
    // forever on every client.
    //
    // This test drops the `workspace_id` column itself (after seeding, so
    // the insert still succeeds) rather than a column from the earlier
    // ownership-verification query. That query, for the `workspace_id: None`
    // path exercised here, is `SELECT session_id FROM chat_sessions WHERE
    // session_id = $1 AND user_id = $2` -- it selects and filters on neither
    // `workspace_id` nor any other droppable column, so it is unaffected by
    // this drop. The resolution query under test is the only one in this
    // path that reads `workspace_id`, so a pass here isolates its failure
    // rather than exercising a broader outage.
    //
    // SQLite refuses to drop a column referenced by an index (same
    // constraint the KYO-354 tests above hit for `shared`), and
    // `workspace_id` is referenced by two: the partial `idx_chat_sessions_shared`
    // (whose leading column is `workspace_id`, not just its WHERE clause)
    // and `idx_chat_sessions_workspace` -- both have to go first, verified
    // empirically the same way the KYO-354 tests were.

    #[tokio::test]
    async fn delete_session_propagates_workspace_id_resolution_failure_instead_of_writing_wrong_delete()
    {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-unresolved", "user-a", "ws-1", "Unresolved").shared(true),
        )
        .await;
        seed_chat_message(sq, "msg-1", "sess-unresolved", false, None).await;

        sqlx::query("DROP INDEX idx_chat_sessions_shared")
            .execute(sq)
            .await
            .expect("drop shared index");
        sqlx::query("DROP INDEX idx_chat_sessions_workspace")
            .execute(sq)
            .await
            .expect("drop workspace index");
        sqlx::query("ALTER TABLE chat_sessions DROP COLUMN workspace_id")
            .execute(sq)
            .await
            .expect("drop workspace_id column");

        // workspace_id: None is required -- the Some(w) branch never reaches
        // the resolution query under test.
        let result = delete_session(&db, "user-a", "sess-unresolved", None).await;
        assert!(
            result.is_err(),
            "a failed workspace_id resolution must propagate as an error, \
             not collapse into a successful delete: {result:?}"
        );

        let session_still_exists: Option<(String,)> =
            sqlx::query_as("SELECT session_id FROM chat_sessions WHERE session_id = $1")
                .bind("sess-unresolved")
                .fetch_optional(sq)
                .await
                .expect("query chat_sessions");
        assert!(
            session_still_exists.is_some(),
            "the session row must survive a failed workspace_id resolution \
             -- the DELETE must not run when the read ahead of it fails"
        );

        let messages_still_exist: Vec<(String,)> =
            sqlx::query_as("SELECT message_id FROM chat_messages WHERE session_id = $1")
                .bind("sess-unresolved")
                .fetch_all(sq)
                .await
                .expect("query chat_messages");
        assert_eq!(
            messages_still_exist.len(),
            1,
            "the messages must survive too -- the resolution read runs ahead \
             of the message DELETE"
        );

        let delta_owner = delta_for(&db, "user-a").await;
        assert!(
            delete_rows_for(&delta_owner, "sess-unresolved").is_empty(),
            "the owner must not receive a Delete row for a delete that never \
             happened, got delta: {delta_owner:?}"
        );
    }

    // ── workspace_id resolution success must actually write the Delete row
    //    (KYO-381 healthy path) ────────────────────────────────────────────
    //
    // The failure-path test above proves a broken resolution read aborts the
    // delete. It does not prove a *healthy* read ever worked -- and before
    // this fix it never did: `SessionSnapshotRow` (11 fields, only `shared`
    // marked `#[sqlx(default)]`) was decoded against a 7-column SELECT, so
    // the query returned `Err(ColumnNotFound("model"))` on every single
    // call, swallowed by `.ok().flatten()` into `None`. `delete_session(...,
    // None)` therefore never wrote a `Delete` sync_log row for anyone, ever
    // -- not on transient failure, unconditionally. This test drives the
    // healthy path end to end against a real, unmodified schema and asserts
    // the row that was previously never written, including that its
    // `workspace_id` is the one actually resolved from the row rather than
    // a placeholder.

    #[tokio::test]
    async fn delete_session_with_none_workspace_id_writes_delete_row_with_resolved_workspace_id()
    {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-resolved", "user-a", "ws-1", "Resolved").shared(true),
        )
        .await;
        seed_chat_message(sq, "msg-1", "sess-resolved", false, None).await;

        // workspace_id: None is required -- the Some(w) branch never reaches
        // the resolution query under test.
        let result = delete_session(&db, "user-a", "sess-resolved", None).await;
        assert!(
            result.is_ok(),
            "a healthy workspace_id resolution must let the delete succeed: {result:?}"
        );
        assert!(
            result.expect("checked Ok above"),
            "the seeded session should have been deleted"
        );

        let session_gone: Option<(String,)> =
            sqlx::query_as("SELECT session_id FROM chat_sessions WHERE session_id = $1")
                .bind("sess-resolved")
                .fetch_optional(sq)
                .await
                .expect("query chat_sessions");
        assert!(
            session_gone.is_none(),
            "the session row must actually be deleted on the healthy path"
        );

        let messages_gone: Vec<(String,)> =
            sqlx::query_as("SELECT message_id FROM chat_messages WHERE session_id = $1")
                .bind("sess-resolved")
                .fetch_all(sq)
                .await
                .expect("query chat_messages");
        assert!(
            messages_gone.is_empty(),
            "the messages must actually be deleted on the healthy path"
        );

        // This is the assertion that fails before the fix: the resolution
        // read errored on every call, so no Delete row was ever written.
        let delta_owner = delta_for(&db, "user-a").await;
        let owner_deletes = delete_rows_for(&delta_owner, "sess-resolved");
        assert_eq!(
            owner_deletes.len(),
            1,
            "the owner must receive exactly one Delete row for a session              deleted via workspace_id: None, got delta: {delta_owner:?}"
        );
        assert_eq!(
            owner_deletes[0].workspace_id, "ws-1",
            "the Delete row must carry the workspace_id resolved from the              row itself, not a placeholder, got: {:?}",
            owner_deletes[0]
        );
    }

    #[tokio::test]
    async fn bulk_delete_sessions_propagates_visibility_read_failure_instead_of_writing_wrong_delete()
     {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);
        seed_chat_session(
            sq,
            SeedSession::new("sess-private", "user-a", "ws-1", "Private"),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-shared", "user-a", "ws-1", "Shared").shared(true),
        )
        .await;
        seed_chat_message(sq, "msg-private", "sess-private", false, None).await;
        seed_chat_message(sq, "msg-shared", "sess-shared", false, None).await;

        break_session_visibility_read(sq).await;

        let result = bulk_delete_sessions(
            &db,
            "user-a",
            &["sess-private".to_string(), "sess-shared".to_string()],
            "ws-1",
        )
        .await;
        assert!(
            result.is_err(),
            "a failed visibility read must propagate as an error, not \
             collapse into a successful bulk delete: {result:?}"
        );

        let remaining_sessions: Vec<(String,)> =
            sqlx::query_as("SELECT session_id FROM chat_sessions ORDER BY session_id")
                .fetch_all(sq)
                .await
                .expect("query chat_sessions");
        assert_eq!(
            remaining_sessions.len(),
            2,
            "both session rows must survive a failed visibility read, got: \
             {remaining_sessions:?}"
        );

        let remaining_messages: Vec<(String,)> =
            sqlx::query_as("SELECT message_id FROM chat_messages ORDER BY message_id")
                .fetch_all(sq)
                .await
                .expect("query chat_messages");
        assert_eq!(
            remaining_messages.len(),
            2,
            "both messages must survive a failed visibility read, got: \
             {remaining_messages:?}"
        );

        let delta_b = delta_for(&db, "user-b").await;
        assert!(
            delete_rows_for(&delta_b, "sess-shared").is_empty(),
            "non-owner delta must carry no Delete row for a bulk delete that \
             never happened, got delta: {delta_b:?}"
        );
    }

    // ─── KYO-342: get_user_sessions / search_sessions coverage ─────────────
    //
    // `get_user_sessions` and `search_sessions` had zero tests on either
    // backend before this. The highest-value gap is the unread-count
    // calculation (`chat_service.rs:583-630`): a dual-backend code path
    // (Postgres UNNEST-join vs. SQLite N-query loop) that KYO-292 did not
    // touch, reachable only for a shared session owned by a *different*
    // user than the one listing sessions.

    #[tokio::test]
    async fn get_user_sessions_computes_unread_counts_for_shared_sessions_on_sqlite() {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);

        // user-a owns all three sessions; user-b is the viewer whose unread
        // counts get computed. All three are shared so the unread-count
        // path in `get_user_sessions` is reached at all.
        seed_chat_session(
            sq,
            SeedSession::new("sess-unread", "user-a", "ws-1", "Unread").shared(true),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-read", "user-a", "ws-1", "Read").shared(true),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-never", "user-a", "ws-1", "Never").shared(true),
        )
        .await;

        // Out-of-scope rows the WHERE clause (`cs.session_type = $1 AND
        // (cs.user_id = $2 OR (cs.shared = true AND cs.workspace_id = $3))`)
        // must exclude, so the `len() == 3` assertion below is load-bearing
        // rather than vacuous — see docs/CODING_STANDARDS.md "A test that
        // reads back only its own seeded rows cannot catch a widened
        // filter". Without rows like these, an `AND` -> `OR` widening of
        // that clause has nothing to leak and every assertion still passes.
        seed_user(sq, "user-c", "c@test.local").await;
        seed_workspace(sq, "ws-other", "user-c").await;

        // Different workspace, shared -- excluded by `cs.workspace_id = $3`.
        seed_chat_session(
            sq,
            SeedSession::new(
                "sess-other-workspace",
                "user-c",
                "ws-other",
                "Other Workspace Shared",
            )
            .shared(true),
        )
        .await;
        seed_chat_message(
            sq,
            "other-workspace-m1",
            "sess-other-workspace",
            false,
            None,
        )
        .await;

        // Same workspace, another user's private (non-shared) session --
        // excluded because it satisfies neither `cs.user_id = $2` (the
        // viewer is user-b) nor the shared-in-workspace branch.
        seed_chat_session(
            sq,
            SeedSession::new(
                "sess-other-user-private",
                "user-c",
                "ws-1",
                "Other User Private",
            ),
        )
        .await;
        seed_chat_message(
            sq,
            "other-user-private-m1",
            "sess-other-user-private",
            false,
            None,
        )
        .await;

        let t1 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 5, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 10, 0).unwrap();

        // sess-unread: 3 messages (1 pinned), viewer has read through m2 ->
        // m3 is the only unread message.
        seed_chat_message(sq, "unread-m1", "sess-unread", true, Some(t1)).await;
        seed_chat_message(sq, "unread-m2", "sess-unread", false, Some(t2)).await;
        seed_chat_message(sq, "unread-m3", "sess-unread", false, Some(t3)).await;
        seed_read_status(sq, "sess-unread", "user-b", Some("unread-m2")).await;

        // sess-read: 2 messages, viewer's last-read message is the newest
        // one -> zero messages are strictly newer than the cutoff.
        seed_chat_message(sq, "read-m1", "sess-read", false, Some(t1)).await;
        seed_chat_message(sq, "read-m2", "sess-read", false, Some(t2)).await;
        seed_read_status(sq, "sess-read", "user-b", Some("read-m2")).await;

        // sess-never: 2 messages, no conversation_read_status row for the
        // viewer at all -> falls into never_read_sessions.
        seed_chat_message(sq, "never-m1", "sess-never", false, Some(t1)).await;
        seed_chat_message(sq, "never-m2", "sess-never", false, Some(t2)).await;

        let sessions = get_user_sessions(&db, "user-b", "ws-1", 50, 0, false, "chat")
            .await
            .expect("get_user_sessions must succeed on sqlite");

        assert_eq!(
            sessions.len(),
            3,
            "exactly the 3 seeded sessions must come back — a weakened WHERE clause \
             (e.g. AND turned to OR) would leak sess-other-workspace (a different \
             workspace's shared session) or sess-other-user-private (another user's \
             private session in this workspace) into this result: {sessions:?}"
        );

        let by_id: std::collections::HashMap<&str, &SessionListItem> =
            sessions.iter().map(|s| (s.session_id.as_str(), s)).collect();

        assert!(
            !by_id.contains_key("sess-other-workspace"),
            "a shared session belonging to a different workspace must be excluded; \
             got sessions: {sessions:?}"
        );
        assert!(
            !by_id.contains_key("sess-other-user-private"),
            "another user's private (non-shared) session in this workspace must be \
             excluded; got sessions: {sessions:?}"
        );

        let unread = by_id
            .get("sess-unread")
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(
            unread.message_count, 3,
            "fetch_session_counts regression: expected 3 messages, got {unread:?}"
        );
        assert_eq!(
            unread.pinned_count, 1,
            "fetch_session_counts regression: expected 1 pinned message, got {unread:?}"
        );
        assert_eq!(
            unread.unread_count, 1,
            "the SQLite N-query unread arm must count only messages strictly newer than \
             the viewer's last-read message (created_at > cutoff); got {unread:?}"
        );

        let read = by_id
            .get("sess-read")
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(read.message_count, 2, "got {read:?}");
        assert_eq!(read.pinned_count, 0, "got {read:?}");
        assert_eq!(
            read.unread_count, 0,
            "a fully-read shared session (cutoff == newest message) must report zero \
             unread messages; got {read:?}"
        );

        let never = by_id
            .get("sess-never")
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(never.message_count, 2, "got {never:?}");
        assert_eq!(never.pinned_count, 0, "got {never:?}");
        assert_eq!(
            never.unread_count, never.message_count,
            "a session with no conversation_read_status row for the viewer must fall into \
             never_read_sessions and report the full message_count as unread; got {never:?}"
        );
    }

    #[tokio::test]
    async fn search_sessions_filters_by_title_match_and_hardcoded_chat_session_type_on_sqlite() {
        let db = test_pool().await;
        seed_two_member_workspace(&db).await;
        let sq = sqlite_pool(&db);

        seed_chat_session(
            sq,
            SeedSession::new("sess-match", "user-a", "ws-1", "Quarterly Revenue Report"),
        )
        .await;
        seed_chat_session(
            sq,
            SeedSession::new("sess-nomatch", "user-a", "ws-1", "Random Notes"),
        )
        .await;
        // Title matches the query, but session_type is not 'chat' —
        // search_sessions hardcodes that filter, so this must be excluded.
        seed_chat_session(
            sq,
            SeedSession::new("sess-wrong-type", "user-a", "ws-1", "Revenue Watch Alert")
                .session_type("watch"),
        )
        .await;

        // Out-of-scope rows the WHERE clause (`(cs.user_id = $1 OR
        // (cs.shared = true AND cs.workspace_id = $2)) AND cs.session_type
        // = 'chat' AND {ilike_expr}`) must exclude, so the `len() == 1`
        // assertion below is load-bearing rather than vacuous — see
        // docs/CODING_STANDARDS.md "A test that reads back only its own
        // seeded rows cannot catch a widened filter". Both titles match the
        // "Revenue" query, so an `AND` -> `OR` widening of the scoping
        // clause (not the title filter) is what these catch.
        seed_user(sq, "user-c", "c@test.local").await;
        seed_workspace(sq, "ws-other", "user-c").await;

        // Different workspace, shared -- excluded by `cs.workspace_id = $2`.
        seed_chat_session(
            sq,
            SeedSession::new(
                "sess-other-workspace",
                "user-c",
                "ws-other",
                "Revenue Forecast Shared",
            )
            .shared(true),
        )
        .await;
        seed_chat_message(
            sq,
            "other-workspace-m1",
            "sess-other-workspace",
            false,
            None,
        )
        .await;

        // Same workspace, another user's private (non-shared) session --
        // excluded because it satisfies neither `cs.user_id = $1` (the
        // caller is user-a) nor the shared-in-workspace branch.
        seed_chat_session(
            sq,
            SeedSession::new(
                "sess-other-user-private",
                "user-c",
                "ws-1",
                "Revenue Notes Private",
            ),
        )
        .await;
        seed_chat_message(
            sq,
            "other-user-private-m1",
            "sess-other-user-private",
            false,
            None,
        )
        .await;

        seed_chat_message(sq, "match-m1", "sess-match", true, None).await;
        seed_chat_message(sq, "match-m2", "sess-match", false, None).await;

        let results = search_sessions(&db, "user-a", "ws-1", "Revenue", 50)
            .await
            .expect("search_sessions must succeed on sqlite");

        assert_eq!(
            results.len(),
            1,
            "exactly the 1 title-matching chat session must come back — a weakened WHERE \
             clause (e.g. AND turned to OR) would leak the non-matching or wrong-session-type \
             sessions, or sess-other-workspace (a different workspace's shared session, also \
             title-matching) or sess-other-user-private (another user's private session in \
             this workspace, also title-matching) into this result: {results:?}"
        );

        let by_id: std::collections::HashMap<&str, &SessionListItem> =
            results.iter().map(|s| (s.session_id.as_str(), s)).collect();

        let matched = by_id
            .get("sess-match")
            .expect("a chat session whose title contains the query must be returned");
        assert_eq!(
            matched.message_count, 2,
            "got {matched:?}, results: {results:?}"
        );
        assert_eq!(
            matched.pinned_count, 1,
            "got {matched:?}, results: {results:?}"
        );

        assert!(
            !by_id.contains_key("sess-nomatch"),
            "a session whose title does not contain the query must be excluded; \
             got results: {results:?}"
        );
        assert!(
            !by_id.contains_key("sess-wrong-type"),
            "search_sessions hardcodes session_type = 'chat'; a title match on a \
             non-chat session must still be excluded; got results: {results:?}"
        );
        assert!(
            !by_id.contains_key("sess-other-workspace"),
            "a title-matching shared session belonging to a different workspace must be \
             excluded; got results: {results:?}"
        );
        assert!(
            !by_id.contains_key("sess-other-user-private"),
            "a title-matching private (non-shared) session owned by another user in this \
             workspace must be excluded; got results: {results:?}"
        );
    }

    // ─── Postgres coverage (KYO-292) ───────────────────────────────────────
    //
    // Every test above runs against `sqlite::memory:`, so `fetch_session_counts`
    // and `fetch_message_timestamps`'s Postgres arms (`= ANY($1)` + array
    // bind) are type-checked but never executed by this crate's test suite.
    // These tests run the same functions against a real per-worktree
    // Postgres database (see `crate::test_pg`) and skip cleanly — with a
    // visible `SKIP:` line — when Postgres isn't reachable, so
    // `cargo test -p kyomi-auth` with no Postgres available still passes.

    async fn seed_chat_session_pg(
        pg: &sqlx::PgPool,
        session_id: &str,
        user_id: &str,
        workspace_id: &str,
        shared: bool,
    ) {
        sqlx::query(
            "INSERT INTO chat_sessions \
             (session_id, user_id, workspace_id, title, model, session_type, shared) \
             VALUES ($1, $2, $3, 'Title', 'test-model', 'chat', $4)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(workspace_id)
        .bind(shared)
        .execute(pg)
        .await
        .expect("insert chat session (postgres)");
    }

    /// Seed a `conversation_read_status` row (the `id` column is
    /// `nextval`-defaulted on Postgres, so it is omitted here). Pass `None`
    /// for `last_read_message_id` to cover the never-read branch of the
    /// unread-count calculation.
    async fn seed_read_status_pg(
        pg: &sqlx::PgPool,
        session_id: &str,
        user_id: &str,
        last_read_message_id: Option<&str>,
    ) {
        sqlx::query(
            "INSERT INTO conversation_read_status (session_id, user_id, last_read_message_id) \
             VALUES ($1, $2, $3)",
        )
        .bind(session_id)
        .bind(user_id)
        .bind(last_read_message_id)
        .execute(pg)
        .await
        .expect("insert conversation_read_status (postgres)");
    }

    async fn seed_chat_message_pg(
        pg: &sqlx::PgPool,
        message_id: &str,
        session_id: &str,
        pinned: bool,
        created_at: Option<chrono::DateTime<chrono::Utc>>,
    ) {
        sqlx::query(
            "INSERT INTO chat_messages (message_id, session_id, role, content, pinned, created_at) \
             VALUES ($1, $2, 'assistant', '', $3, COALESCE($4, now()))",
        )
        .bind(message_id)
        .bind(session_id)
        .bind(pinned)
        .bind(created_at)
        .execute(pg)
        .await
        .expect("insert chat message (postgres)");
    }

    /// Delete everything a Postgres test in this module inserted, scoped by
    /// `workspace_id`, so repeated local runs against this worktree's
    /// persistent test database don't accumulate rows. Takes a slice of
    /// user ids because the unread-count fixtures need both an owner and a
    /// viewer. FK order: read_status/messages -> sessions -> workspace ->
    /// users.
    async fn cleanup_pg(pg: &sqlx::PgPool, workspace_id: &str, user_ids: &[&str]) {
        sqlx::query(
            "DELETE FROM conversation_read_status WHERE session_id IN \
             (SELECT session_id FROM chat_sessions WHERE workspace_id = $1)",
        )
        .bind(workspace_id)
        .execute(pg)
        .await
        .expect("cleanup conversation_read_status (postgres)");
        sqlx::query(
            "DELETE FROM chat_messages WHERE session_id IN \
             (SELECT session_id FROM chat_sessions WHERE workspace_id = $1)",
        )
        .bind(workspace_id)
        .execute(pg)
        .await
        .expect("cleanup chat_messages (postgres)");
        sqlx::query("DELETE FROM chat_sessions WHERE workspace_id = $1")
            .bind(workspace_id)
            .execute(pg)
            .await
            .expect("cleanup chat_sessions (postgres)");
        crate::test_pg::cleanup_workspace_and_users_pg(pg, workspace_id, user_ids).await;
    }

    #[tokio::test]
    async fn postgres_fetch_session_counts_counts_messages_and_pinned() {
        let test_name = "postgres_fetch_session_counts_counts_messages_and_pinned";
        let Some(db) = crate::test_pg::postgres_test_pool_or_skip(test_name).await else {
            return;
        };
        let pg = crate::test_pg::postgres_pool(&db);

        let workspace_id = crate::test_pg::unique_test_id("ws");
        let user_id = crate::test_pg::unique_test_id("user");
        let session_a = crate::test_pg::unique_test_id("sess-a");
        let session_b = crate::test_pg::unique_test_id("sess-b");

        crate::test_pg::seed_user_pg(pg, &user_id, &format!("{user_id}@test.local")).await;
        crate::test_pg::seed_workspace_pg(pg, &workspace_id, &user_id).await;
        seed_chat_session_pg(pg, &session_a, &user_id, &workspace_id, false).await;
        seed_chat_session_pg(pg, &session_b, &user_id, &workspace_id, false).await;

        // session_a: 3 messages, 1 pinned. session_b: 2 messages, 0 pinned.
        seed_chat_message_pg(pg, &format!("{session_a}-m1"), &session_a, true, None).await;
        seed_chat_message_pg(pg, &format!("{session_a}-m2"), &session_a, false, None).await;
        seed_chat_message_pg(pg, &format!("{session_a}-m3"), &session_a, false, None).await;
        seed_chat_message_pg(pg, &format!("{session_b}-m1"), &session_b, false, None).await;
        seed_chat_message_pg(pg, &format!("{session_b}-m2"), &session_b, false, None).await;

        let session_ids = vec![session_a.clone(), session_b.clone()];
        let counts = fetch_session_counts(&db, &session_ids)
            .await
            .expect("fetch_session_counts must succeed against a real Postgres pool");

        assert_eq!(
            counts.len(),
            2,
            "exactly the 2 seeded sessions must come back — a weakened WHERE clause \
             (e.g. AND turned to OR) would leak other sessions' rows into this result: {counts:?}"
        );

        let by_id: std::collections::HashMap<&str, &SessionCountRow> =
            counts.iter().map(|c| (c.session_id.as_str(), c)).collect();

        let a = by_id
            .get(session_a.as_str())
            .expect("session_a must have a count row");
        assert_eq!(a.message_count, 3);
        assert_eq!(a.pinned_count, 1);

        let b = by_id
            .get(session_b.as_str())
            .expect("session_b must have a count row");
        assert_eq!(b.message_count, 2);
        assert_eq!(b.pinned_count, 0);

        cleanup_pg(pg, &workspace_id, &[&user_id]).await;
    }

    #[tokio::test]
    async fn postgres_fetch_message_timestamps_returns_created_at_for_requested_ids() {
        let test_name = "postgres_fetch_message_timestamps_returns_created_at_for_requested_ids";
        let Some(db) = crate::test_pg::postgres_test_pool_or_skip(test_name).await else {
            return;
        };
        let pg = crate::test_pg::postgres_pool(&db);

        let workspace_id = crate::test_pg::unique_test_id("ws");
        let user_id = crate::test_pg::unique_test_id("user");
        let session_id = crate::test_pg::unique_test_id("sess");
        let message_wanted = format!("{session_id}-wanted");
        let message_unwanted = format!("{session_id}-unwanted");

        let wanted_created_at = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 30, 0).unwrap();

        crate::test_pg::seed_user_pg(pg, &user_id, &format!("{user_id}@test.local")).await;
        crate::test_pg::seed_workspace_pg(pg, &workspace_id, &user_id).await;
        seed_chat_session_pg(pg, &session_id, &user_id, &workspace_id, false).await;
        seed_chat_message_pg(
            pg,
            &message_wanted,
            &session_id,
            false,
            Some(wanted_created_at),
        )
        .await;
        // Not in the requested id list — must not appear in the result.
        seed_chat_message_pg(pg, &message_unwanted, &session_id, false, None).await;

        let timestamps = fetch_message_timestamps(&db, std::slice::from_ref(&message_wanted))
            .await
            .expect("fetch_message_timestamps must succeed against a real Postgres pool");

        assert_eq!(timestamps.len(), 1, "only the requested message id must be returned");
        assert_eq!(timestamps[0].message_id, message_wanted);
        assert_eq!(timestamps[0].created_at, wanted_created_at);

        cleanup_pg(pg, &workspace_id, &[&user_id]).await;
    }

    #[tokio::test]
    async fn postgres_get_user_sessions_computes_unread_counts_for_shared_sessions() {
        let test_name = "postgres_get_user_sessions_computes_unread_counts_for_shared_sessions";
        let Some(db) = crate::test_pg::postgres_test_pool_or_skip(test_name).await else {
            return;
        };
        let pg = crate::test_pg::postgres_pool(&db);

        let workspace_id = crate::test_pg::unique_test_id("ws");
        let owner_id = crate::test_pg::unique_test_id("owner");
        let viewer_id = crate::test_pg::unique_test_id("viewer");
        let sess_unread = crate::test_pg::unique_test_id("sess-u");
        let sess_read = crate::test_pg::unique_test_id("sess-r");
        let sess_never = crate::test_pg::unique_test_id("sess-n");

        crate::test_pg::seed_user_pg(pg, &owner_id, &format!("{owner_id}@test.local")).await;
        crate::test_pg::seed_user_pg(pg, &viewer_id, &format!("{viewer_id}@test.local")).await;
        crate::test_pg::seed_workspace_pg(pg, &workspace_id, &owner_id).await;

        // All three sessions are owned by `owner_id` and shared, and listed
        // by `viewer_id` — the only combination that reaches the unread-count
        // calculation (`s.shared && s.user_id != user_id`).
        seed_chat_session_pg(pg, &sess_unread, &owner_id, &workspace_id, true).await;
        seed_chat_session_pg(pg, &sess_read, &owner_id, &workspace_id, true).await;
        seed_chat_session_pg(pg, &sess_never, &owner_id, &workspace_id, true).await;

        let t1 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 0, 0).unwrap();
        let t2 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 5, 0).unwrap();
        let t3 = chrono::Utc.with_ymd_and_hms(2026, 3, 15, 9, 10, 0).unwrap();

        // sess_unread: 3 messages (1 pinned), viewer has read through m2 ->
        // m3 (created after the cutoff) is the only unread message. This
        // session and sess_read both land in `unread_queries`, so a swapped
        // sids/cutoffs bind order in the UNNEST query would cross-assign
        // their cutoffs and flip both results.
        let unread_m1 = format!("{sess_unread}-m1");
        let unread_m2 = format!("{sess_unread}-m2");
        let unread_m3 = format!("{sess_unread}-m3");
        seed_chat_message_pg(pg, &unread_m1, &sess_unread, true, Some(t1)).await;
        seed_chat_message_pg(pg, &unread_m2, &sess_unread, false, Some(t2)).await;
        seed_chat_message_pg(pg, &unread_m3, &sess_unread, false, Some(t3)).await;
        seed_read_status_pg(pg, &sess_unread, &viewer_id, Some(&unread_m2)).await;

        // sess_read: 2 messages, viewer's last-read message is the newest
        // one -> the UNNEST join produces no row for this session, so
        // unread_map misses and unread_count falls back to 0.
        let read_m1 = format!("{sess_read}-m1");
        let read_m2 = format!("{sess_read}-m2");
        seed_chat_message_pg(pg, &read_m1, &sess_read, false, Some(t1)).await;
        seed_chat_message_pg(pg, &read_m2, &sess_read, false, Some(t2)).await;
        seed_read_status_pg(pg, &sess_read, &viewer_id, Some(&read_m2)).await;

        // sess_never: 2 messages, no conversation_read_status row for the
        // viewer at all -> falls into never_read_sessions.
        let never_m1 = format!("{sess_never}-m1");
        let never_m2 = format!("{sess_never}-m2");
        seed_chat_message_pg(pg, &never_m1, &sess_never, false, Some(t1)).await;
        seed_chat_message_pg(pg, &never_m2, &sess_never, false, Some(t2)).await;

        let sessions = get_user_sessions(&db, &viewer_id, &workspace_id, 50, 0, false, "chat")
            .await
            .expect("get_user_sessions must succeed against a real Postgres pool");

        assert_eq!(
            sessions.len(),
            3,
            "exactly the 3 seeded sessions must come back — a weakened WHERE clause \
             (e.g. AND turned to OR) would leak other workspaces' or users' sessions into \
             this result: {sessions:?}"
        );

        let by_id: std::collections::HashMap<&str, &SessionListItem> =
            sessions.iter().map(|s| (s.session_id.as_str(), s)).collect();

        let unread = by_id
            .get(sess_unread.as_str())
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(
            unread.message_count, 3,
            "fetch_session_counts regression: expected 3 messages, got {unread:?}"
        );
        assert_eq!(
            unread.pinned_count, 1,
            "fetch_session_counts regression: expected 1 pinned message, got {unread:?}"
        );
        assert_eq!(
            unread.unread_count, 1,
            "the Postgres UNNEST unread arm must count only messages strictly newer than \
             the viewer's last-read message — a swapped sids/cutoffs bind order or a wrong \
             ::text[]/::timestamptz[] cast would misreport this; got {unread:?}"
        );

        let read = by_id
            .get(sess_read.as_str())
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(read.message_count, 2, "got {read:?}");
        assert_eq!(read.pinned_count, 0, "got {read:?}");
        assert_eq!(
            read.unread_count, 0,
            "a fully-read shared session (cutoff == newest message) must report zero \
             unread messages; got {read:?}"
        );

        let never = by_id
            .get(sess_never.as_str())
            .expect("a shared session owned by another user must be listed for the viewer");
        assert_eq!(never.message_count, 2, "got {never:?}");
        assert_eq!(never.pinned_count, 0, "got {never:?}");
        assert_eq!(
            never.unread_count, never.message_count,
            "a session with no conversation_read_status row for the viewer must fall into \
             never_read_sessions and report the full message_count as unread; got {never:?}"
        );

        cleanup_pg(pg, &workspace_id, &[&owner_id, &viewer_id]).await;
    }

    // KYO-579: `save_agent_error`'s fallback `add_message` call used to
    // discard its `Result` (`let _ = add_message(...).await;`), so a failure
    // of the fallback INSERT was silently swallowed with no log trace.
    //
    // Drive the fallback-insert-fails branch with a *real* constraint
    // violation instead of a mock: `chat_messages.session_id` carries a
    // genuine FOREIGN KEY to `chat_sessions(session_id)` in both backends
    // (apps/server/migrations-sqlite/00001_baseline.sql and the Postgres
    // baseline), and this module's `test_pool()` already runs with
    // `PRAGMA foreign_keys=ON` against the real migrations, so the
    // constraint is genuinely enforced here — no mocking required.
    //
    // Pointing `save_agent_error` at a `session_id` that was never seeded
    // into `chat_sessions` makes `update_message` no-op (`Ok(false)` — no
    // row with that `message_id`), so `!updated` is true, and the fallback
    // `add_message` INSERT then hits a genuine FK violation.
    #[tokio::test]
    async fn save_agent_error_survives_a_genuine_fk_violation_on_the_fallback_insert() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        let key = test_key();

        let session_id = "sess-never-seeded";
        let assistant_message_id = "msg-fk-violation";
        let manager = crate::websocket::WebSocketManager::new(None, db.clone());

        // Install the capture *before* the call under test — save_agent_error
        // must not merely survive the FK violation without panicking, it must
        // log it. The pre-fix code (`let _ = add_message(...).await;`)
        // survives identically but emits nothing, which is exactly the bug
        // KYO-579 fixes; the row-count assertion below can't distinguish the
        // two, so this is the assertion that actually pins the fix.
        let logs = capture_tracing();

        save_agent_error(SaveAgentErrorParams {
            workspace_id: "ws-1",
            db: &db,
            encryption_key: &key,
            ws_manager: &manager,
            session_id,
            user_id: "user-does-not-matter-here",
            assistant_message_id,
            context_type: "chat",
            error: "boom",
        })
        .await;

        let count: i64 = sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM chat_messages WHERE message_id = $1",
        )
        .bind(assistant_message_id)
        .fetch_one(sq)
        .await
        .expect("count query must succeed");

        assert_eq!(
            count, 0,
            "the fallback INSERT must have failed on the FK violation against \
             chat_sessions (session_id was never seeded) — a row here would mean \
             either the FK wasn't actually enforced, or the test's own setup is \
             wrong, not that the fix under test worked"
        );

        let error_events = logs.events_at(Level::ERROR);
        assert!(
            !error_events.is_empty(),
            "save_agent_error must log an error! when the fallback add_message \
             INSERT fails, instead of discarding the Result; captured: {:?}",
            logs.events()
        );
        assert!(
            error_events
                .iter()
                .any(|(_, message)| message.contains(session_id)
                    && message.contains(assistant_message_id)),
            "expected an error log carrying both session_id ({session_id}) and \
             assistant_message_id ({assistant_message_id}); captured: {:?}",
            logs.events()
        );
    }

    // KYO-493: the pre-loop `Err` path (`execute_agent_chat` fails before
    // the agent loop even starts — e.g. resolving workspace AI config) goes
    // through `save_agent_error` directly, never through
    // `execute_agent_chat`'s own step-14 finalization. Since
    // `prepare_chat_dispatch`'s AI path now always pre-inserts the
    // placeholder, `save_agent_error`'s "try update first" branch is the
    // normal case in production — this pins that it actually finalizes the
    // placeholder with status='error', not just content.
    #[tokio::test]
    async fn save_agent_error_finalizes_a_preinserted_placeholder_with_error_status() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Test")).await;

        let assistant_message_id = "msg-placeholder-1";
        insert_in_progress_assistant_placeholder(
            &db,
            &key,
            "sess-1",
            assistant_message_id,
            "kyomi-api-abc123",
        )
        .await
        .expect("seed the placeholder exactly as prepare_chat_dispatch does");

        let manager = crate::websocket::WebSocketManager::new(None, db.clone());
        save_agent_error(SaveAgentErrorParams {
            workspace_id: "ws-1",
            db: &db,
            encryption_key: &key,
            ws_manager: &manager,
            session_id: "sess-1",
            user_id: "user-a",
            assistant_message_id,
            context_type: "chat",
            error: "workspace AI config could not be loaded",
        })
        .await;

        let (status, _owner) = get_message_status(&db, assistant_message_id)
            .await
            .expect("get_message_status should succeed")
            .expect("the placeholder row must still exist");
        assert_eq!(
            status,
            MessageStatus::Error,
            "a pre-loop failure must finalize the placeholder as status=error, not \
             leave it stuck in_progress"
        );

        let messages = get_session_messages(&db, &key, "sess-1", 100)
            .await
            .expect("get_session_messages should succeed");
        assert_eq!(
            messages.len(),
            1,
            "the UPDATE must not have produced a second row alongside the placeholder"
        );
        assert!(
            messages[0].content.contains("workspace AI config could not be loaded"),
            "the error text must be persisted into the placeholder's content; got {:?}",
            messages[0].content
        );
    }

    #[tokio::test]
    async fn terminal_placeholder_follows_tool_history_on_the_next_turn() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "history-user", "history-user@test.local").await;
        seed_workspace(sq, "history-ws", "history-user").await;

        for (case, terminal_status) in [
            ("complete", MessageStatus::Complete),
            ("error", MessageStatus::Error),
            ("cancelled", MessageStatus::Cancelled),
        ] {
            let session_id = format!("history-{case}");
            let user_id = format!("user-{case}");
            let placeholder_id = format!("final-{case}");
            let tool_call_id = format!("call-{case}");
            let tool_assistant_id = format!("tool-assistant-{case}");
            let tool_result_id = format!("tool-result-{case}");
            let next_user_id = format!("next-user-{case}");
            seed_chat_session(
                sq, SeedSession::new(&session_id, "history-user", "history-ws", "History"),
            ).await;
            add_message(
                &db, &key, &session_id, "user", "first question", None, Some(&user_id),
                None, None, Some("history-user"), None, None, None, MessageStatus::Complete,
            ).await.expect("first user turn");
            insert_in_progress_assistant_placeholder(
                &db, &key, &session_id, &placeholder_id, "dev:3000",
            ).await.expect("dispatch placeholder");
            let calls = serde_json::json!([{"id": tool_call_id, "name": "lookup"}]);
            add_message(
                &db, &key, &session_id, "assistant", "", None,
                Some(&tool_assistant_id), None, None, None, None, None,
                Some(&calls), MessageStatus::Complete,
            ).await.expect("tool-call assistant row");
            add_message(
                &db, &key, &session_id, "tool", "tool result", None,
                Some(&tool_result_id), None, None, None, Some(&tool_call_id),
                Some("lookup"), None, MessageStatus::Complete,
            ).await.expect("tool result row");

            // Force a timestamp later than wall-clock time, with a tool-row
            // tie. This proves finalization uses the DB's latest row rather
            // than merely Utc::now(), and the query has a stable tie-break.
            let tool_time = Utc::now() + chrono::Duration::seconds(2);
            for id in [&tool_assistant_id, &tool_result_id] {
                sqlx::query("UPDATE chat_messages SET created_at = $1 WHERE message_id = $2")
                    .bind(tool_time)
                    .bind(id)
                    .execute(sq)
                    .await
                    .expect("set tied tool timestamp");
            }
            let final_content = format!("{case} answer");
            if terminal_status == MessageStatus::Complete {
                finalize_assistant_placeholder(
                    &db, &key, &placeholder_id,
                    &PlaceholderResult { content: &final_content, tool_call_id: None, tool_name: None, tool_calls: None, provider_content: None },
                ).await.expect("persist final answer");
                let visible_time: chrono::DateTime<Utc> = sqlx::query_scalar(
                    "SELECT created_at FROM chat_messages WHERE message_id = $1",
                ).bind(&placeholder_id).fetch_one(sq).await.expect("visible answer timestamp");
                assert!(visible_time > tool_time, "visible final content must already follow tools");
            }
            update_message(
                &db, &key, &placeholder_id,
                (terminal_status != MessageStatus::Complete).then_some(final_content.as_str()),
                None, Some(terminal_status),
            ).await.expect("terminal status");

            let final_time: chrono::DateTime<Utc> =
                sqlx::query_scalar("SELECT created_at FROM chat_messages WHERE message_id = $1")
                    .bind(&placeholder_id)
                    .fetch_one(sq)
                    .await
                    .expect("final timestamp");
            assert!(
                final_time > tool_time,
                "{case} final row must follow tool rows"
            );
            update_message(
                &db,
                &key,
                &placeholder_id,
                None,
                None,
                Some(terminal_status),
            )
            .await
            .expect("repeat terminal status");
            let repeated_time: chrono::DateTime<Utc> =
                sqlx::query_scalar("SELECT created_at FROM chat_messages WHERE message_id = $1")
                    .bind(&placeholder_id)
                    .fetch_one(sq)
                    .await
                    .expect("repeated timestamp");
            assert_eq!(
                repeated_time, final_time,
                "repeat status cannot reorder history"
            );
            add_message(
                &db, &key, &session_id, "user", "next question", None,
                Some(&next_user_id), None, None, Some("history-user"), None,
                None, None, MessageStatus::Complete,
            ).await.expect("next user turn");
            sqlx::query("UPDATE chat_messages SET created_at = $1 WHERE message_id = $2")
                .bind(final_time + chrono::Duration::microseconds(1))
                .bind(&next_user_id)
                .execute(sq)
                .await
                .expect("place next turn after answer");

            let expected = vec![
                user_id.clone(), tool_assistant_id.clone(), tool_result_id.clone(),
                placeholder_id.clone(), next_user_id.clone(),
            ];
            let history = get_agent_messages(&db, &key, &session_id, None)
                .await.expect("next-turn history");
            assert_eq!(history.iter().map(|m| m.message_id.clone()).collect::<Vec<_>>(), expected);
            assert_eq!(history[1].role, "assistant");
            assert!(history[1].tool_calls.is_some());
            assert_eq!(history[2].role, "tool");
            assert_eq!(history[2].tool_call_id.as_deref(), Some(tool_call_id.as_str()));
            assert_eq!(history[3].content, final_content);
            let after_first = get_agent_messages(&db, &key, &session_id, Some(&user_id))
                .await.expect("history after first user turn");
            assert_eq!(
                after_first.iter().map(|m| m.message_id.clone()).collect::<Vec<_>>(),
                expected[1..],
            );
        }
    }

    // -- Contract: KYO-493 Phase 4 stuck-row sweep --------------------------
    //
    // `sweep_interrupted_rows` is the only writer of
    // `MessageStatus::Interrupted`. Its two clauses answer "which
    // in_progress rows can no longer be live?": this instance's own rows
    // (its previous incarnation died mid-turn, or it is shutting down on
    // them) and any row past the hard-timeout age bound. The first test
    // pins the boundary the migration comment calls out explicitly — one
    // local instance's sweep must never interrupt another local instance's
    // live runs — as a named assertion, not a side effect of a count.

    #[tokio::test]
    async fn sweep_interrupts_this_instances_own_rows_and_leaves_other_instances_live_runs_alone() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Test")).await;

        // A previous incarnation of this instance (`dev:3000`) died mid-turn.
        insert_in_progress_assistant_placeholder(&db, &key, "sess-1", "msg-own", "dev:3000")
            .await
            .expect("seed this instance's stranded placeholder");
        // Two live runs on the same host under different identities: a
        // worktree verifier server on another port, and the desktop app in
        // personal mode. Neither may be swept by `dev:3000`'s startup or
        // shutdown sweep — their runs are still going.
        insert_in_progress_assistant_placeholder(&db, &key, "sess-1", "msg-other-port", "dev:3100")
            .await
            .expect("seed another server instance's placeholder");
        insert_in_progress_assistant_placeholder(&db, &key, "sess-1", "msg-desktop", "desktop")
            .await
            .expect("seed the desktop instance's placeholder");

        let swept = sweep_interrupted_rows(&db, "dev:3000", IN_PROGRESS_HARD_TIMEOUT)
            .await
            .expect("sweep should succeed");
        assert_eq!(
            swept, 1,
            "only the row this instance owns may be swept by identity; the age bound must not fire on rows younger than the hard timeout"
        );

        let (status, owner) = get_message_status(&db, "msg-own")
            .await
            .expect("read should succeed")
            .expect("the row must still exist");
        assert_eq!(
            status,
            MessageStatus::Interrupted,
            "a row owned by a dead incarnation of this instance must be reclassified"
        );
        assert_eq!(
            owner.as_deref(),
            Some("dev:3000"),
            "the sweep reclassifies a row; it must not erase who owned it"
        );

        for other in ["msg-other-port", "msg-desktop"] {
            let (status, _) = get_message_status(&db, other)
                .await
                .expect("read should succeed")
                .expect("the row must still exist");
            assert_eq!(
                status,
                MessageStatus::InProgress,
                "{other} is another local instance's live run and must survive this instance's sweep untouched"
            );
        }
    }

    #[tokio::test]
    async fn sweep_interrupts_in_progress_rows_past_the_hard_timeout_whatever_owner() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Test")).await;

        // Two stranded rows past the age bound: one from another instance
        // that will never restart (so no startup sweep will ever claim it),
        // one with no recorded owner at all. Plus one live young row.
        insert_in_progress_assistant_placeholder(
            &db,
            &key,
            "sess-1",
            "msg-stuck-other",
            "dev:3100",
        )
        .await
        .expect("seed the stranded row");
        insert_in_progress_assistant_placeholder(
            &db,
            &key,
            "sess-1",
            "msg-stuck-no-owner",
            "desktop",
        )
        .await
        .expect("seed the ownerless row");
        insert_in_progress_assistant_placeholder(&db, &key, "sess-1", "msg-live-other", "dev:3100")
            .await
            .expect("seed the live row");

        let two_hours_ago = chrono::Utc::now() - chrono::TimeDelta::hours(2);
        kyomi_core::db_execute!(
            &db,
            "UPDATE chat_messages SET created_at = $1 WHERE message_id = $2",
            two_hours_ago,
            "msg-stuck-other"
        )
        .expect("backdate the stranded row");
        kyomi_core::db_execute!(
            &db,
            "UPDATE chat_messages SET created_at = $1, owner_instance = NULL \
             WHERE message_id = $2",
            two_hours_ago,
            "msg-stuck-no-owner"
        )
        .expect("backdate the ownerless row and drop its owner");

        let swept = sweep_interrupted_rows(&db, "dev:3000", IN_PROGRESS_HARD_TIMEOUT)
            .await
            .expect("sweep should succeed");
        assert_eq!(
            swept, 2,
            "age is the only remaining evidence for a row whose owner never returned, so the hard-timeout clause must sweep it"
        );

        for stale in ["msg-stuck-other", "msg-stuck-no-owner"] {
            let (status, _) = get_message_status(&db, stale)
                .await
                .expect("read should succeed")
                .expect("the row must still exist");
            assert_eq!(
                status,
                MessageStatus::Interrupted,
                "{stale} is past the hard-timeout age bound and must be interrupted"
            );
        }
        let (status, _) = get_message_status(&db, "msg-live-other")
            .await
            .expect("read should succeed")
            .expect("the row must still exist");
        assert_eq!(
            status,
            MessageStatus::InProgress,
            "a young row owned by another instance may still be mid-run and must not be swept"
        );
    }

    #[tokio::test]
    async fn sweep_never_rewrites_rows_already_in_a_terminal_status() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Test")).await;

        let terminal = [
            ("msg-complete", MessageStatus::Complete),
            ("msg-error", MessageStatus::Error),
            ("msg-cancelled", MessageStatus::Cancelled),
            ("msg-interrupted", MessageStatus::Interrupted),
        ];
        for (msg_id, status) in terminal {
            insert_in_progress_assistant_placeholder(&db, &key, "sess-1", msg_id, "dev:3000")
                .await
                .expect("seed the placeholder");
            kyomi_core::db_execute!(
                &db,
                "UPDATE chat_messages SET created_at = $1, status = $2 WHERE message_id = $3",
                chrono::Utc::now() - chrono::TimeDelta::hours(2),
                status.as_str(),
                msg_id
            )
            .expect("finalize and backdate the row");
        }

        // Both clauses fire on this fixture's age and owner; the status
        // filter is the only thing protecting these rows.
        let swept = sweep_interrupted_rows(&db, "dev:3000", IN_PROGRESS_HARD_TIMEOUT)
            .await
            .expect("sweep should succeed");
        assert_eq!(
            swept, 0,
            "a finished row is history — neither clause may rewrite its status"
        );
        for (msg_id, expected) in terminal {
            let (status, _) = get_message_status(&db, msg_id)
                .await
                .expect("read should succeed")
                .expect("the row must still exist");
            assert_eq!(status, expected, "{msg_id} must keep its terminal status");
        }
    }

    // KYO-493: `get_session_messages` used to hand the UI a hardcoded
    // "completed" — a string that matches no `status` CHECK value — for
    // every row. The interrupted affordance keys off the real column, so
    // the read path must report what each row actually holds: the
    // placeholder while its turn is still running, and the same row after
    // the stuck-row sweep has reclassified it.
    #[tokio::test]
    async fn get_session_messages_reports_each_rows_real_status() {
        let db = test_pool().await;
        let key = test_key();
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        seed_chat_session(sq, SeedSession::new("sess-1", "user-a", "ws-1", "Test")).await;

        add_message(
            &db,
            &key,
            "sess-1",
            "user",
            "hello",
            None,
            Some("msg-user"),
            None,
            None,
            Some("user-a"),
            None,
            None,
            None,
            MessageStatus::Complete,
        )
        .await
        .expect("seed the user row");
        insert_in_progress_assistant_placeholder(&db, &key, "sess-1", "msg-streaming", "dev:3000")
            .await
            .expect("seed the in-flight placeholder");
        add_message(
            &db,
            &key,
            "sess-1",
            "assistant",
            "a finished answer",
            None,
            Some("msg-done"),
            None,
            None,
            None,
            None,
            None,
            None,
            MessageStatus::Complete,
        )
        .await
        .expect("seed the finished assistant row");

        let status_of = |messages: &[MessageItem], id: &str| {
            messages
                .iter()
                .find(|m| m.message_id == id)
                .unwrap_or_else(|| panic!("{id} must be listed"))
                .status
                .clone()
        };

        let before = get_session_messages(&db, &key, "sess-1", 100)
            .await
            .expect("get_session_messages should succeed");
        assert_eq!(status_of(&before, "msg-user"), MessageStatus::Complete.as_str());
        assert_eq!(
            status_of(&before, "msg-streaming"),
            MessageStatus::InProgress.as_str(),
            "a mid-run placeholder must load back as in_progress, not as some hardcoded terminal value"
        );
        assert_eq!(status_of(&before, "msg-done"), MessageStatus::Complete.as_str());

        let swept = sweep_interrupted_rows(&db, "dev:3000", IN_PROGRESS_HARD_TIMEOUT)
            .await
            .expect("sweep should succeed");
        assert_eq!(swept, 1, "only the placeholder is stranded");

        let after = get_session_messages(&db, &key, "sess-1", 100)
            .await
            .expect("get_session_messages should succeed");
        assert_eq!(
            status_of(&after, "msg-streaming"),
            MessageStatus::Interrupted.as_str(),
            "the sweep's reclassification must be what the UI reads back — that is the entire signal the interrupted affordance has"
        );
        assert_eq!(status_of(&after, "msg-user"), MessageStatus::Complete.as_str());
        assert_eq!(status_of(&after, "msg-done"), MessageStatus::Complete.as_str());
    }

    // ── KYO-1009: a chat records which backend answers it ───────────────────

    async fn seeded_user_workspace(db: &DbPool) {
        let sq = sqlite_pool(db);
        seed_user(sq, "user-a", "user-a@test.local").await;
        seed_workspace(sq, "ws-1", "user-a").await;
        crate::test_support::seed_membership(sq, "ws-1", "user-a", "member", true).await;
    }

    fn backend_of(snapshot: &serde_json::Value) -> Option<&str> {
        snapshot.get("chat_backend").and_then(|v| v.as_str())
    }

    #[tokio::test]
    async fn a_session_created_with_a_backend_stores_it_and_every_producer_carries_it() {
        let db = test_pool().await;
        seeded_user_workspace(&db).await;
        create_chat_session_with_backend(&db, "user-a", "ws-1", "agent-chat", Some("agent-a"))
            .await
            .expect("create");
        create_session_with_id(&db, "user-a", "ws-1", "kyomi-chat", None, "chat", None)
            .await
            .expect("create");

        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", "agent-chat").await.unwrap(),
            Some(ChatBackend::LocalAgent("agent-a".into()))
        );
        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", "kyomi-chat").await.unwrap(),
            Some(ChatBackend::Kyomi)
        );
        assert_eq!(get_chat_backend(&db, "user-a", "ws-1", "no-such-chat").await.unwrap(), None);
        assert_eq!(
            get_chat_backend(&db, "user-b", "ws-1", "agent-chat").await.unwrap(),
            None,
            "another user's chat looks like no chat"
        );

        // Live snapshot.
        let (_, live) = fetch_session_snapshot(&db, "agent-chat").await.unwrap().unwrap();
        assert_eq!(backend_of(&live), Some("agent-a"));
        let (_, live) = fetch_session_snapshot(&db, "kyomi-chat").await.unwrap().unwrap();
        assert!(live.get("chat_backend").is_some_and(|v| v.is_null()));

        // Bootstrap.
        let listed = list_sessions_for_sync(&db, "ws-1", "user-a").await.unwrap();
        let bootstrap = |id: &str| {
            listed
                .iter()
                .find(|v| v["session_id"] == id)
                .cloned()
                .expect("listed")
        };
        assert_eq!(backend_of(&bootstrap("agent-chat")), Some("agent-a"));
        assert_eq!(backend_of(&bootstrap("kyomi-chat")), None);

        // Delta (the sync_log row a metadata write produces).
        write_session_metadata_sync_log(&db, "agent-chat", SyncActionType::Update, "test").await;
        let logged: (String,) = kyomi_core::db_fetch_one!(
            &db,
            (String,),
            "SELECT data FROM sync_log WHERE entity_id = $1 ORDER BY sync_id DESC LIMIT 1",
            "agent-chat"
        )
        .expect("sync_log row");
        let logged: serde_json::Value = serde_json::from_str(&logged.0).unwrap();
        assert_eq!(backend_of(&logged), Some("agent-a"));

        // The list endpoints.
        let sessions = get_user_sessions(&db, "user-a", "ws-1", 50, 0, false, "chat")
            .await
            .unwrap();
        let backend_in_list = |id: &str| {
            sessions
                .iter()
                .find(|s| s.session_id == id)
                .and_then(|s| s.chat_backend.clone())
        };
        assert_eq!(backend_in_list("agent-chat").as_deref(), Some("agent-a"));
        assert_eq!(backend_in_list("kyomi-chat"), None);
    }

    fn dispatch_params<'a>(
        db: &'a DbPool,
        key: &'a [u8; 32],
        session_id: &'a str,
        skip_ai: bool,
        chat_backend: Option<&'a str>,
    ) -> ChatDispatchParams<'a> {
        ChatDispatchParams {
            db,
            encryption_key: key,
            ws_manager: None,
            user_id: "user-a",
            workspace_id: "ws-1",
            user_display_name: "User A",
            session_id,
            is_new_session: true,
            message: "hello",
            current_time_user_tz: None,
            message_source: Some("web"),
            skip_ai,
            client_msg_id: None,
            execution_context: None,
            chat_backend,
            owner_instance: "test",
        }
    }

    #[tokio::test]
    async fn a_new_chat_turn_stores_the_backend_in_the_durable_submission_insert() {
        let db = test_pool().await;
        seeded_user_workspace(&db).await;
        let key = test_key();
        let session = uuid::Uuid::new_v4().to_string();

        prepare_chat_dispatch(dispatch_params(&db, &key, &session, false, Some("agent-a")))
            .await
            .expect("dispatch");

        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", &session).await.unwrap(),
            Some(ChatBackend::LocalAgent("agent-a".into()))
        );
        // The sync entry written in the same transaction carries it.
        let logged: (String,) = kyomi_core::db_fetch_one!(
            &db,
            (String,),
            "SELECT data FROM sync_log WHERE entity_id = $1 AND entity_type = 'chat_session' ORDER BY sync_id DESC LIMIT 1",
            &session
        )
        .expect("sync_log row");
        let logged: serde_json::Value = serde_json::from_str(&logged.0).unwrap();
        assert_eq!(backend_of(&logged), Some("agent-a"));
    }

    #[tokio::test]
    async fn a_new_chat_without_a_backend_stays_a_kyomi_chat() {
        let db = test_pool().await;
        seeded_user_workspace(&db).await;
        let key = test_key();
        let session = uuid::Uuid::new_v4().to_string();

        prepare_chat_dispatch(dispatch_params(&db, &key, &session, false, None))
            .await
            .expect("dispatch");

        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", &session).await.unwrap(),
            Some(ChatBackend::Kyomi)
        );
    }

    #[tokio::test]
    async fn a_skip_ai_new_chat_stores_the_backend_through_create_chat_session() {
        let db = test_pool().await;
        seeded_user_workspace(&db).await;
        let key = test_key();
        let session = uuid::Uuid::new_v4().to_string();

        prepare_chat_dispatch(dispatch_params(&db, &key, &session, true, Some("agent-a")))
            .await
            .expect("dispatch");

        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", &session).await.unwrap(),
            Some(ChatBackend::LocalAgent("agent-a".into()))
        );
    }

    #[tokio::test]
    async fn a_later_turn_never_rewrites_the_stored_backend() {
        let db = test_pool().await;
        seeded_user_workspace(&db).await;
        let key = test_key();
        let session = uuid::Uuid::new_v4().to_string();
        prepare_chat_dispatch(dispatch_params(&db, &key, &session, false, Some("agent-a")))
            .await
            .expect("first turn");
        // The first turn must finish before the next is accepted: complete it.
        kyomi_core::db_execute!(
            &db,
            "UPDATE conversation_runs SET state = 'completed' WHERE session_id = $1",
            &session
        )
        .expect("finish run");

        let mut second = dispatch_params(&db, &key, &session, false, Some("agent-b"));
        second.is_new_session = false;
        second.client_msg_id = Some("second-turn");
        prepare_chat_dispatch(second).await.expect("second turn");

        // The second turn runs on the stored backend, whatever its caller passed.
        let submissions: Vec<(String,)> = kyomi_core::db_fetch_all!(
            &db,
            (String,),
            "SELECT encrypted_submission FROM conversation_runs WHERE session_id = $1 ORDER BY queued_at",
            &session
        )
        .expect("runs");
        assert_eq!(submissions.len(), 2);
        for (encrypted,) in submissions {
            let json = crate::encryption::decrypt(&encrypted, &key).expect("decrypt");
            let submission: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                ChatBackend::from_context(&submission["context"]).unwrap(),
                ChatBackend::LocalAgent("agent-a".into())
            );
        }

        assert_eq!(
            get_chat_backend(&db, "user-a", "ws-1", &session).await.unwrap(),
            Some(ChatBackend::LocalAgent("agent-a".into())),
            "a chat keeps the backend it was created with"
        );
    }
}
