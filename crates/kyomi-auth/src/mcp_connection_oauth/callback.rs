// SPDX-License-Identifier: AGPL-3.0-or-later
//! Single-use callback consumption and code exchange. No database lock crosses HTTP.
use super::*;

#[derive(Serialize, Deserialize)]
pub(super) struct Pending {
    pub(super) verifier: String,
    pub(super) token_endpoint: String,
    pub(super) client_id: String,
    pub(super) client_secret: Option<String>,
    pub(super) auth_method: String,
    pub(super) return_to: String,
    pub(super) scopes: Vec<String>,
}
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
    scope: Option<String>,
    expires_in: Option<i64>,
}

impl OAuthService {
    /// Signed-in user + opaque state select the persisted sign-in. No browser
    /// issuer or resource is trusted to construct the token exchange.
    pub async fn callback(
        &self,
        pool: &DbPool,
        auth: &AuthUser,
        query: McpOAuthCallback,
        key: &[u8; 32],
    ) -> Result<String> {
        self.bounded(self.callback_inner(pool, auth, query, key))
            .await
    }

    async fn callback_inner(
        &self,
        pool: &DbPool,
        auth: &AuthUser,
        query: McpOAuthCallback,
        key: &[u8; 32],
    ) -> Result<String> {
        let expired = || invalid("OAuth state is invalid or expired; reconnect");
        if query.state.len() < 32 || query.state.len() > 1024 {
            return Err(expired());
        }
        let hash = state_hash(&query.state);
        let workspace_id = connections::workspace(auth)?;
        connections::require_active_member(pool, workspace_id, &auth.user_id).await?;
        let sign_in = connections::pending_sign_in(pool, workspace_id, &auth.user_id, &hash)
            .await?
            .ok_or_else(expired)?;
        // Mandatory even for error responses: a malicious issuer may pair an
        // honest authorization endpoint with its own token endpoint to steal
        // the code AND PKCE verifier.
        if query.iss.as_deref() != Some(sign_in.issuer.as_str())
            || sign_in.redirect_uri != self.settings.redirect_uri()
        {
            return Err(invalid("OAuth callback issuer mismatch"));
        }
        if sign_in.credential_mode == McpCredentialMode::Shared.as_str() {
            connections::require_manage(auth)?;
        }
        let pending: Pending = serde_json::from_str(&crate::encryption::decrypt(
            &sign_in.encrypted_payload,
            key,
        )?)
        .map_err(|_| provider_error())?;
        if !connections::claim_sign_in(pool, &hash).await? {
            return Err(expired());
        }
        if query.error.is_some() {
            return Err(invalid(
                "OAuth authorization was denied; no account was connected",
            ));
        }
        let code = query
            .code
            .filter(|value| !value.is_empty() && value.len() <= 8192)
            .ok_or_else(|| invalid("OAuth callback is missing an authorization code"))?;
        let (body, authorization) = token_request(&pending, &sign_in, &code)?;
        let response = self
            .request(
                reqwest::Method::POST,
                &pending.token_endpoint,
                body,
                Some("application/x-www-form-urlencoded"),
                authorization,
            )
            .await?;
        if response.status != 200 {
            return Err(invalid(
                "OAuth code exchange was rejected; reconnect explicitly",
            ));
        }
        let token: TokenResponse =
            serde_json::from_slice(&response.body).map_err(|_| provider_error())?;
        if !token.token_type.eq_ignore_ascii_case("bearer")
            || !valid_token(&token.access_token)
            || token
                .refresh_token
                .as_ref()
                .is_some_and(|value| !valid_token(value))
        {
            return Err(provider_error());
        }
        let scopes = token
            .scope
            .as_deref()
            .map(|value| {
                value
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or(pending.scopes.clone());
        if scopes.iter().any(|scope| !pending.scopes.contains(scope)) {
            return Err(invalid("Provider returned unconsented OAuth scopes"));
        }
        let expires_at = match token.expires_in {
            Some(value) if value > 0 && value <= 31_536_000 => {
                Some(chrono::Utc::now().timestamp() + value)
            }
            Some(_) => return Err(provider_error()),
            None => None,
        };
        let credential = Credential {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            issuer: sign_in.issuer.clone(),
            resource: sign_in.resource.clone(),
            token_endpoint: pending.token_endpoint,
            client_id: pending.client_id,
            client_secret: pending.client_secret,
            auth_method: pending.auth_method,
            scopes,
            expires_at,
        };
        let encoded = serde_json::to_string(&credential).map_err(|_| provider_error())?;
        let encrypted = crate::encryption::encrypt(&encoded, key)?;
        connections::complete_sign_in(pool, &sign_in, &auth.user_id, &hash, &encrypted).await?;
        safe_return_path(&pending.return_to)
    }
}

/// All form values are encoded once. Basic authentication also applies the
/// OAuth form encoding to each credential before base64, per RFC6749 2.3.1.
fn token_request(
    pending: &Pending,
    sign_in: &PendingSignIn,
    code: &str,
) -> Result<(Vec<u8>, Option<String>)> {
    let mut form = url::form_urlencoded::Serializer::new(String::new());
    form.extend_pairs([
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", &sign_in.redirect_uri),
        ("code_verifier", &pending.verifier),
        ("resource", &sign_in.resource),
    ]);
    let authorization = match pending.auth_method.as_str() {
        "none" => {
            form.append_pair("client_id", &pending.client_id);
            None
        }
        "client_secret_post" => {
            form.append_pair("client_id", &pending.client_id);
            form.append_pair(
                "client_secret",
                pending
                    .client_secret
                    .as_deref()
                    .ok_or_else(provider_error)?,
            );
            None
        }
        "client_secret_basic" => {
            use base64::engine::general_purpose::STANDARD;
            let encode = |value: &str| {
                url::form_urlencoded::Serializer::new(String::new())
                    .append_pair("", value)
                    .finish()
                    .trim_start_matches('=')
                    .to_owned()
            };
            Some(format!(
                "Basic {}",
                STANDARD.encode(format!(
                    "{}:{}",
                    encode(&pending.client_id),
                    encode(
                        pending
                            .client_secret
                            .as_deref()
                            .ok_or_else(provider_error)?
                    )
                ))
            ))
        }
        _ => return Err(provider_error()),
    };
    Ok((form.finish().into_bytes(), authorization))
}
