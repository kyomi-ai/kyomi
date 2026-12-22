// SPDX-License-Identifier: AGPL-3.0-or-later

//! The seam between Kyomi's server code and the desktop-only host that runs the
//! user's own coding agents over the Agent Client Protocol (KYO-1005).
//!
//! Server builds never implement this trait: they carry `None` where a
//! `dyn LocalAgentHost` could go. Only the desktop binary supplies one.

use std::time::Duration;

use async_trait::async_trait;
pub use kyomi_auth::chat_service::SessionIdentity;
use kyomi_types::local_agent::{
    AgentChoices, AgentOptionKind, AgentOptionsView, ChatBackend, LocalAgentCheckResult, LocalAgentErrorKind, LocalAgentSettings,
    LocalAgentSettingsUpdate, PermissionRequestView,
};
use tokio_util::sync::CancellationToken;

use crate::thinking::AgentThinkingTrackerConfig;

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
