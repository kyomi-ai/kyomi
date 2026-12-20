// SPDX-License-Identifier: AGPL-3.0-or-later

//! The seam between Kyomi's server code and the desktop-only host that runs the
//! user's own coding agents over the Agent Client Protocol (KYO-1005).
//!
//! Server builds never implement this trait: they carry `None` where a
//! `dyn LocalAgentHost` could go. Only the desktop binary supplies one.

use std::time::Duration;

use async_trait::async_trait;
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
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

    /// The backend a new chat is created with.
    fn selected_backend(&self) -> ChatBackend;

    /// Cancel a running turn and stop the chat's agent process, returning once
    /// the process tree is gone. Used by chat deletion (design §4.7). Release
    /// is terminal for the chat: no new process starts for that session id
    /// afterwards unless the deletion failed or a new chat reuses the id, in
    /// which case [`Self::clear_release`] reopens it.
    async fn release(&self, session_id: &str);

    /// Clear a chat's release fence when deletion did not delete its session
    /// row (a retryable error, or the row was already gone) or when a new chat
    /// reuses a deleted chat's client-supplied id. Does not start a process.
    fn clear_release(&self, session_id: &str);

    /// Stop whatever is left for the chat and start a fresh agent process and
    /// ACP session. Refused while a turn is running (design §4.4).
    async fn restart(&self, session_id: &str) -> kyomi_core::Result<()>;

    /// Remove the chat's work directory after its session row has been deleted
    /// (design §3.4, §4.7). The process must already be stopped ([`Self::release`]).
    async fn remove_work_dir(&self, session_id: &str);

    /// Run the agent's ACP `authenticate` for `method_id`, spawning a process
    /// when none is live (design §3.5, §6.5).
    async fn authenticate(&self, session_id: &str, method_id: &str) -> kyomi_core::Result<()>;

    /// Stop every agent process of this host, giving each stop until
    /// `deadline` elapses in total (desktop exit, design §4.5).
    async fn shutdown(&self, deadline: Duration);
}
