// SPDX-License-Identifier: AGPL-3.0-or-later
//! Public outbound OAuth contracts. Credentials and PKCE material never enter these DTOs.
use crate::mcp_connection::McpCredentialMode;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpAuthorizationRequired {
    Reconnect,
    StepUp { scopes: Vec<String> },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpOAuthDiscovery {
    pub issuer: String,
    pub resource: String,
    pub scopes: Vec<String>,
    pub registration: String,
}

#[derive(Deserialize)]
pub struct StartMcpOAuth {
    /// The MCP server the consent was given for, as returned by discovery.
    pub resource: String,
    pub issuer: String,
    pub scopes: Vec<String>,
    /// Whether the consent was for the shared sign-in or the person's own.
    pub credential_mode: McpCredentialMode,
    pub consent: bool,
    pub return_to: String,
}

/// Contains an opaque, short-lived state in the authorization URL. Never cache or log.
#[derive(Serialize, Deserialize)]
pub struct McpOAuthStarted {
    pub authorization_url: String,
}

/// Callback parameters are intentionally neither Debug nor Serialize.
#[derive(Deserialize, Default)]
pub struct McpOAuthCallback {
    pub state: String,
    pub code: Option<String>,
    pub iss: Option<String>,
    pub error: Option<String>,
}
