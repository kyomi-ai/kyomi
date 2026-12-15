// SPDX-License-Identifier: AGPL-3.0-or-later

//! The seam between Kyomi's server code and the desktop-only host that runs the
//! user's own coding agents over the Agent Client Protocol (KYO-1005).
//!
//! Server builds never implement this trait: they carry `None` where a
//! `dyn LocalAgentHost` could go. Only the desktop binary supplies one.

use async_trait::async_trait;

/// Host of the user's local agent processes.
///
/// Object-safe and `Send + Sync`; held as `Arc<dyn LocalAgentHost>`.
#[async_trait]
pub trait LocalAgentHost: Send + Sync {
    /// Map the binding token an agent's MCP bridge presents to the chat
    /// `session_id` it was minted for. `None` for an unknown or revoked token.
    fn resolve_chat_binding(&self, token: &str) -> Option<String>;
}
