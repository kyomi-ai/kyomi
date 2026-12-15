// SPDX-License-Identifier: AGPL-3.0-or-later

//! Types shared by the desktop's local-agent support (KYO-1005).
//!
//! Later sub-issues add the agent, settings and permission views here.

/// HTTP header the MCP stdio bridge (`kyomi-desktop --mcp-stdio-bridge`) sends on
/// every `/mcp` request. Its value is the per-agent-process binding token that the
/// local-agent host maps back to a chat session id. Lower case: it is compared as a
/// header name.
pub const CHAT_BINDING_HEADER: &str = "x-kyomi-chat-binding";
