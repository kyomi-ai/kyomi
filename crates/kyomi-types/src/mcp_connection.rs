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

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMcpConnection {
    pub name: String,
    /// Generated from the name when omitted.
    pub slug: Option<String>,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
    pub credential_mode: McpCredentialMode,
}

/// A full edit. The credential mode has its own operation.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpConnectionUpdate {
    pub name: String,
    /// The stored slug is kept when omitted.
    pub slug: Option<String>,
    pub endpoint: String,
    pub auth_kind: McpAuthKind,
}
