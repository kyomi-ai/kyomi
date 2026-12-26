// SPDX-License-Identifier: AGPL-3.0-or-later

//! The seam between Kyomi's server code and the desktop-only host that runs the
//! user's own coding agents over the Agent Client Protocol (KYO-1005).
//!
//! Server builds never implement this trait: they carry `None` where a
//! `dyn LocalAgentHost` could go. Only the desktop binary supplies one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use agent_runtime::{ConversationId, Lease, LifecycleError, RunId};
use async_trait::async_trait;
use kyomi_auth::chat_service;
pub use kyomi_auth::chat_service::SessionIdentity;
use kyomi_auth::conversation_events::{ConversationStore, EventStoreError};
use kyomi_auth::websocket::WebSocketManager;
use kyomi_core::DbPool;
use kyomi_types::local_agent::{
    AgentChoices, AgentOptionKind, AgentOptionsView, ChatBackend, LocalAgentCheckResult, LocalAgentErrorKind, LocalAgentSettings,
    LocalAgentSettingsUpdate, PermissionRequestView,
};
use tokio_util::sync::CancellationToken;

use crate::thinking::{AgentThinkingTracker, AgentThinkingTrackerConfig, thinking_frame};

/// Timeline outcome of a permission request that was cancelled, not answered.
pub const CANCELLED_OUTCOME_LABEL: &str = "Cancelled";

/// Marks the `data` of a permission request's step as answered with `outcome`.
pub fn resolve_permission_data(data: &mut serde_json::Value, outcome: &str) {
    data["status"] = serde_json::Value::from("resolved");
    data["outcome"] = serde_json::Value::from(outcome);
}

/// Stores one thought's full text. `false`, with the failure logged, if it
/// could not be stored.
pub async fn store_thought_full_text(
    db: &DbPool,
    encryption_key: &[u8; 32],
    assistant_message_id: &str,
    event_id: &str,
    text: String,
) -> bool {
    let full_text = HashMap::from([(event_id.to_string(), text)]);
    let stored = chat_service::store_thinking_event_details(
        db,
        encryption_key,
        assistant_message_id,
        &full_text,
    )
    .await;
    if let Err(error) = &stored {
        tracing::warn!(%error, "could not store thinking event details");
    }
    stored.is_ok()
}

/// One chat turn handed to a local agent.
pub struct LocalAgentTurn {
    pub session_id: String,
    pub run_id: String,
    pub assistant_message_id: String,
    pub user_id: String,
    pub workspace_id: String,
    /// The agent the chat is bound to.
    pub agent_id: String,
    pub user_text: String,
    /// Cancelled when the user stops the run.
    pub cancel: CancellationToken,
    /// How to build the thinking tracker that streams the turn's timeline.
    pub tracker: AgentThinkingTrackerConfig,
    /// Where the turn's steps are saved while it runs.
    pub steps: TurnSteps,
}

/// The steps of one local-agent turn, saved while it runs so a reload shows them
/// (KYO-1053).
///
/// The host [records](Self::record) its tracker after every change to the steps
/// and [saves](Self::save) at step boundaries. When the user stops the turn the
/// host's future, and the tracker in it, are dropped: the worker then reads the
/// record back with [`Self::stopped`].
///
/// [`Self::default`] records without saving, for a turn with no durable run.
#[derive(Clone, Default)]
pub struct TurnSteps {
    run: Option<Arc<TurnRun>>,
    latest: Arc<Mutex<Option<RecordedTurn>>>,
}

/// The durable run whose assistant message the steps are saved on.
pub struct TurnRun {
    pub db: DbPool,
    pub encryption_key: Arc<[u8; 32]>,
    pub conversation_id: ConversationId,
    pub run_id: RunId,
    pub lease: Lease,
    pub user_id: String,
    pub workspace_id: String,
    pub assistant_message_id: String,
    /// Reaches the chat that started the turn.
    pub ws_manager: WebSocketManager,
}

/// What the host last recorded.
#[derive(Clone)]
pub struct RecordedTurn {
    pub agent_id: String,
    pub agent_name: String,
    pub thinking_events: Vec<serde_json::Value>,
    unstored_full_texts: HashMap<String, String>,
}

impl TurnSteps {
    pub fn new(run: TurnRun) -> Self {
        Self {
            run: Some(Arc::new(run)),
            latest: Arc::default(),
        }
    }

    fn latest(&self) -> MutexGuard<'_, Option<RecordedTurn>> {
        self.latest.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take the tracker's whole list of steps as the latest.
    pub fn record(&self, agent_id: &str, agent_name: &str, tracker: &AgentThinkingTracker) {
        *self.latest() = Some(RecordedTurn {
            agent_id: agent_id.to_string(),
            agent_name: agent_name.to_string(),
            thinking_events: tracker.get_events_for_storage(),
            unstored_full_texts: tracker.unstored_full_texts(),
        });
    }

    /// Write the recorded steps to the running turn's message. A failure is
    /// logged and does not end the turn: the final write carries every step.
    pub async fn save(&self) {
        let Some(run) = self.run.clone() else { return };
        let Some(events) = self.latest().as_ref().map(|turn| turn.thinking_events.clone()) else {
            return;
        };
        // In its own task: stopping the turn drops the caller, and a transaction
        // dropped part-way leaves its rollback queued on the connection.
        let write = tokio::spawn(async move {
            ConversationStore::new(&run.db, &run.encryption_key, &run.user_id, &run.workspace_id)
                .fenced_thinking_events(
                    &run.conversation_id,
                    &run.run_id,
                    &run.lease,
                    chrono::Utc::now().timestamp_millis(),
                    &events,
                )
                .await
        });
        match write.await {
            Ok(Ok(())) => {}
            // Refused because the run has ended or changed hands: whoever
            // ended it keeps the message as it should be.
            Ok(Err(error @ EventStoreError::Lifecycle(LifecycleError::StaleLease))) => {
                tracing::debug!(%error, "did not save the turn's steps");
            }
            Ok(Err(error)) => tracing::error!(%error, "could not save the turn's steps"),
            Err(error) => tracing::error!(%error, "the task saving the turn's steps failed"),
        }
    }

    /// The record of a turn whose host future was dropped, finished as far as
    /// the dropped host would have: a permission request still waiting is
    /// cancelled, and the full text of any thought not yet stored (the one
    /// being written) is stored. Each step changed here is also shown to the
    /// open chat, which has to happen before it hears of the cancellation.
    /// `None` if nothing was recorded.
    pub async fn stopped(&self) -> Option<RecordedTurn> {
        let mut turn = self.latest().clone()?;
        let mut changed = Vec::new();
        for (index, event) in turn.thinking_events.iter_mut().enumerate() {
            if event["data"]["status"] == "pending" {
                resolve_permission_data(&mut event["data"], CANCELLED_OUTCOME_LABEL);
                event["description"] = serde_json::Value::from(CANCELLED_OUTCOME_LABEL);
                changed.push(index);
            }
        }
        let Some(run) = &self.run else { return Some(turn) };
        for (event_id, text) in std::mem::take(&mut turn.unstored_full_texts) {
            let stored = store_thought_full_text(
                &run.db,
                &run.encryption_key,
                &run.assistant_message_id,
                &event_id,
                text,
            )
            .await;
            if !stored {
                continue;
            }
            for (index, event) in turn.thinking_events.iter_mut().enumerate() {
                if event["event_id"] == event_id.as_str() {
                    event["has_full_text"] = serde_json::Value::Bool(true);
                    changed.push(index);
                }
            }
        }
        for index in changed {
            run.show(&turn.thinking_events[index]).await;
        }
        Some(turn)
    }
}

impl TurnRun {
    /// Sends a changed step to the chat that started the turn.
    async fn show(&self, step: &serde_json::Value) {
        let mut update = step.clone();
        update["is_update"] = serde_json::Value::Bool(true);
        update["context_type"] = serde_json::Value::from("chat");
        let frame = thinking_frame(
            &self.workspace_id,
            self.conversation_id.as_str(),
            &self.assistant_message_id,
            update,
        );
        if let Err(error) = self.ws_manager.try_send_to_user(&self.user_id, frame).await {
            tracing::warn!(%error, "could not show a stopped turn's step");
        }
    }
}

/// The chat whose model and effort are asked for or set (design §4.8). The caller
/// has checked that the user may use it.
pub struct AgentOptionsRequest {
    pub session_id: String,
    pub user_id: String,
    pub workspace_id: String,
    /// The agent of a chat that has no row yet; otherwise the row decides.
    pub agent_id: String,
    /// The values the client holds for a chat that has no row yet.
    pub held: AgentChoices,
}

/// A turn the agent finished.
#[derive(Debug)]
pub struct LocalAgentTurnResult {
    /// The assistant message.
    pub content: String,
    /// The ACP `stopReason` as sent on the wire (for example `end_turn`).
    pub stop_reason: String,
    pub agent_name: String,
    pub thinking_events: Vec<serde_json::Value>,
}

/// A turn that did not finish.
#[derive(Debug)]
pub struct LocalAgentFailure {
    pub kind: LocalAgentErrorKind,
    /// Shown to the user in the error bubble.
    pub message: String,
    pub agent_name: String,
    pub thinking_events: Vec<serde_json::Value>,
}

/// RAII hold on a chat deletion's release fence. Dropping an unresolved hold
/// (including when the deleting future is cancelled or panics) resolves only
/// this attempt's hold. [`LocalAgentHost::commit_release`] consumes the hold
/// and disarms it internally once the commit has resolved; host implementations
/// use [`ReleaseHold::disarm`] for that transition.
type ReleaseCleanup = Box<dyn FnOnce(&str, u64) + Send>;

pub struct ReleaseHold {
    session_id: String,
    release_id: u64,
    cleanup: Option<ReleaseCleanup>,
}

impl ReleaseHold {
    pub fn new(
        session_id: impl Into<String>,
        release_id: u64,
        cleanup: impl FnOnce(&str, u64) + Send + 'static,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            release_id,
            cleanup: Some(Box::new(cleanup)),
        }
    }

    /// A hold for hosts with no release fence to clear, such as server-build
    /// test doubles and hosts that never spawn agents.
    pub fn noop(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            release_id: 0,
            cleanup: None,
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn release_id(&self) -> u64 {
        self.release_id
    }

    /// Disarm the rollback callback after the hold was resolved by a commit.
    pub fn disarm(&mut self) {
        self.cleanup = None;
    }
}

impl Drop for ReleaseHold {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup(&self.session_id, self.release_id);
        }
    }
}

/// Host of the user's local agent processes.
///
/// Object-safe and `Send + Sync`; held as `Arc<dyn LocalAgentHost>`.
#[async_trait]
pub trait LocalAgentHost: Send + Sync {
    /// Map the binding token an agent's MCP bridge presents to the chat
    /// `session_id` it was minted for. `None` for an unknown or revoked token.
    fn resolve_chat_binding(&self, token: &str) -> Option<String>;

    /// Run one chat turn on the chat's agent.
    ///
    /// The returned future is **dropped**, not polled further, when the user stops
    /// the run or the worker loses its lease: `turn.cancel` is cancelled at that
    /// moment, but nothing waits for the future to react. Stopping the agent's turn
    /// (and answering `StoppedByKyomi` to whoever waits) must therefore be done by a
    /// `Drop` guard the future holds, or by a task it spawned, never by a branch
    /// that waits for `turn.cancel` inside the future.
    async fn run_turn(&self, turn: LocalAgentTurn)
    -> Result<LocalAgentTurnResult, LocalAgentFailure>;

    /// The chat's model and effort. Opens the agent's session, without a prompt,
    /// when there is none and either `start` is set or nothing is recorded for
    /// the chat.
    async fn agent_options(
        &self,
        request: AgentOptionsRequest,
        start: bool,
    ) -> kyomi_core::Result<AgentOptionsView>;

    /// Set the model or the effort of the chat's agent, opening its session first
    /// if needed. A value the agent rejects is reported in the returned view.
    async fn set_agent_option(
        &self,
        request: AgentOptionsRequest,
        kind: AgentOptionKind,
        value: String,
    ) -> kyomi_core::Result<AgentOptionsView>;

    /// The backend a new chat is created with.
    fn selected_backend(&self) -> ChatBackend;

    /// Discovery of every preset and custom agent, the selection and any
    /// shell-environment capture error, for Settings → AI (design §3.2, §3.3,
    /// §7). A configuration file that cannot be read or validated is an error,
    /// never silently replaced.
    async fn settings(&self) -> kyomi_core::Result<LocalAgentSettings>;

    /// Change the selected backend or add/edit/delete a custom agent in
    /// `agents.json` (design §3.3, §7).
    async fn update_settings(&self, update: LocalAgentSettingsUpdate) -> kyomi_core::Result<()>;

    /// Run the guided-setup Check for one agent without a chat: resolve,
    /// spawn, `initialize`, `session/new` in a scratch directory, then stop the
    /// process and remove the directory. When `recapture_env` is true the
    /// login-shell environment is re-captured and replaces the cached one.
    async fn check_agent(
        &self,
        agent_id: &str,
        recapture_env: bool,
    ) -> kyomi_core::Result<LocalAgentCheckResult>;

    /// Run an agent-type sign-in method (`authenticate`) for the guided-setup
    /// Check, without a chat session. Only agent-type methods are accepted;
    /// terminal-type methods are shown as a copyable command instead.
    async fn authenticate_agent(
        &self,
        agent_id: &str,
        method_id: &str,
    ) -> kyomi_core::Result<()>;

    /// Cancel a running turn and stop the chat's agent process, returning once
    /// the process tree is gone. Used by chat deletion (design §4.7).
    ///
    /// Places a release fence hold on `session_id` only while the current row
    /// still matches `expected`; a delayed call after the id was reused leaves
    /// the new chat alone. The returned [`ReleaseHold`] clears the hold on drop
    /// unless the caller resolves it with [`Self::commit_release`]. While a
    /// hold is active, or after a successful delete commits it, no turn,
    /// Restart or Sign-in may start a process for that session id. Returns an
    /// error without authorizing deletion if the row identity could not be
    /// verified; a verified mismatch skips stopping the new row and returns a
    /// hold the caller discards/rolls back.
    async fn release(
        &self,
        session_id: &str,
        expected: &SessionIdentity,
    ) -> kyomi_core::Result<ReleaseHold>;

    /// Finalize a successful deletion: remove the chat's work directory while
    /// this hold keeps the release fence in place, then resolve the hold and
    /// keep the fence terminal until a new chat reuses the id (design §3.4,
    /// §4.7). Returns an error if the work directory could not be removed; the
    /// hold is cleared either way. A host may finish the removal in a task that
    /// owns the hold, so the fence stays until removal completes even if the
    /// caller drops this future after it starts. Callers that delete a chat
    /// keep the hold in the task doing that delete (the chat server fns do) so
    /// cancellation does not drop an unresolved hold after the row committed.
    async fn commit_release(&self, hold: ReleaseHold) -> kyomi_core::Result<()>;

    /// Reopen a deleted chat's id for a new chat reusing its client-supplied
    /// id: wait until in-flight deletions have finished removing the old work
    /// directory, then clear the terminal fence. Does not start a process.
    async fn reopen_for_new_chat(&self, session_id: &str);

    /// Stop whatever is left for the chat and start a fresh agent process and
    /// ACP session. Refused while a turn is running (design §4.4). Only acts
    /// while the chat row still matches `expected`.
    async fn restart(
        &self,
        session_id: &str,
        expected: &SessionIdentity,
    ) -> kyomi_core::Result<()>;

    /// Run the agent's ACP `authenticate` for `method_id`, spawning a process
    /// when none is live (design §3.5, §6.5). Only acts while the chat row
    /// still matches `expected`.
    async fn authenticate(
        &self,
        session_id: &str,
        expected: &SessionIdentity,
        method_id: &str,
    ) -> kyomi_core::Result<()>;

    /// The chat's unanswered permission requests, in the order the agent
    /// asked them. Empty when the chat has no live agent or nothing is waiting.
    /// Read-only: listing never answers, defaults or expires a request (§6.4).
    fn pending_permissions(&self, session_id: &str) -> Vec<PermissionRequestView>;

    /// Answer one pending permission request with exactly one of the option
    /// ids the agent offered. Any other option id is refused. The chosen
    /// option is sent to the agent unchanged and the request is removed.
    async fn answer_permission(
        &self,
        session_id: &str,
        request_id: &str,
        option_id: &str,
    ) -> kyomi_core::Result<()>;

    /// Stop every agent process of this host, giving each stop until
    /// `deadline` elapses in total (desktop exit, design §4.5).
    async fn shutdown(&self, deadline: Duration);
}
