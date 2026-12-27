// SPDX-License-Identifier: AGPL-3.0-or-later

//! Secret-free contracts for MCP connections a workspace admin defines.
//! Tokens are write-only arguments and never appear in these types.
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpAuthKind {
    None,
    Bearer,
    Oauth,
}
impl McpAuthKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Bearer => "bearer",
            Self::Oauth => "oauth",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "none" => Some(Self::None),
            "bearer" => Some(Self::Bearer),
            "oauth" => Some(Self::Oauth),
            _ => None,
        }
    }
}

/// Whether everyone uses one credential or each person supplies their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpCredentialMode {
    Shared,
    Private,
}
impl McpCredentialMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Private => "private",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "shared" => Some(Self::Shared),
            "private" => Some(Self::Private),
            _ => None,
        }
    }
}

/// The page of one connection in Settings, where a person signs in to it.
pub fn mcp_settings_path(slug: &str) -> String {
    format!("/settings/mcp?open={slug}")
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpConnection {
    pub connection_id: String,
    pub workspace_id: String,
    pub name: String,
    pub slug: String,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMcpConnection {
    pub name: String,
    /// Generated from the name when omitted.
    pub slug: Option<String>,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
}

/// What a connection's stored sign-ins belong to: changing any of it clears them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConnectionSettings {
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
}

impl McpConnection {
    pub fn settings(&self) -> McpConnectionSettings {
        McpConnectionSettings {
            endpoint: self.endpoint.clone(),
            auth_kind: self.auth_kind,
            credential_mode: self.credential_mode,
        }
    }
}

/// A full edit.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConnectionUpdate {
    pub name: String,
    /// The stored slug is kept when omitted.
    pub slug: Option<String>,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
    /// The settings the editor was opened on. The edit is refused if the stored
    /// ones differ, so an old form cannot put back what someone else changed.
    pub loaded: McpConnectionSettings,
}
