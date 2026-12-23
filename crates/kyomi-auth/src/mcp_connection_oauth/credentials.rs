// SPDX-License-Identifier: AGPL-3.0-or-later
//! Trusted persisted credential adapter; never a browser response or Debug field.
use super::*;
/// Persisted encrypted by the connection store, never returned to a browser.
#[derive(Serialize, Deserialize)]
pub(super) struct Credential {
    pub(super) access_token: String,
    pub(super) refresh_token: Option<String>,
    pub(super) issuer: String,
    pub(super) resource: String,
    pub(super) token_endpoint: String,
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
    pub(super) auth_method: String,
    pub(super) scopes: Vec<String>,
    pub(super) expires_at: Option<i64>,
}
pub(super) fn valid_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 16384
        && !token.chars().any(|c| c.is_whitespace() || c.is_control())
}
pub(super) fn has_passed(expires_at: Option<i64>) -> bool {
    expires_at.is_some_and(|at| at <= chrono::Utc::now().timestamp())
}
/// The header an outbound MCP call sends for a stored secret. Secret: never log
/// it or put it in a DTO.
pub fn authorization_from_secret(
    auth_kind: McpAuthKind,
    endpoint: &str,
    secret: Option<&McpSecret>,
) -> Result<Option<String>> {
    match auth_kind {
        McpAuthKind::None => Ok(None),
        McpAuthKind::Bearer => {
            let token = secret
                .ok_or_else(|| invalid("MCP bearer credential is missing"))?
                .expose();
            if !valid_token(token) {
                return Err(provider_error());
            }
            Ok(Some(format!("Bearer {token}")))
        }
        McpAuthKind::Oauth => {
            let credential: Credential = serde_json::from_str(
                secret
                    .ok_or_else(|| invalid("MCP OAuth credential is missing; reconnect"))?
                    .expose(),
            )
            .map_err(|_| provider_error())?;
            if credential.resource != endpoint || !valid_token(&credential.access_token) {
                return Err(invalid(
                    "MCP OAuth credential binding is invalid; reconnect",
                ));
            }
            if has_passed(credential.expires_at) {
                return Err(invalid("MCP OAuth token expired; reconnect"));
            }
            Ok(Some(format!("Bearer {}", credential.access_token)))
        }
    }
}
