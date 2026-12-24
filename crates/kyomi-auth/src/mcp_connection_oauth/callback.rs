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
/// Why a callback stored nothing.
#[derive(Debug)]
pub struct CallbackFailure {
    pub error: Error,
    /// Where the person was going back to. `Some` only when the callback was
    /// this person's own pending sign-in from the expected provider, which then
    /// refused it or did not complete it.
    pub return_to: Option<String>,
}
impl std::fmt::Display for CallbackFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}
impl From<Error> for CallbackFailure {
    fn from(error: Error) -> Self {
        Self {
            error,
            return_to: None,
        }
    }
}

/// A token response that passed the checks every grant shares.
pub(super) struct TokenGrant {
    pub(super) access_token: String,
    pub(super) refresh_token: Option<String>,
    /// The response's scopes, or `consented` when it names none.
    pub(super) scopes: Vec<String>,
    pub(super) expires_at: Option<i64>,
}
impl TokenGrant {
    pub(super) fn parse(body: &[u8], consented: &[String]) -> Result<Self> {
        let token: TokenResponse = serde_json::from_slice(body).map_err(|_| provider_error())?;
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
            .unwrap_or_else(|| consented.to_vec());
        if scopes.iter().any(|scope| !consented.contains(scope)) {
            return Err(invalid("Provider returned unconsented OAuth scopes"));
        }
        let expires_at = match token.expires_in {
            Some(value) if value > 0 && value <= 31_536_000 => {
                Some(chrono::Utc::now().timestamp() + value)
            }
            Some(_) => return Err(provider_error()),
            None => None,
        };
        Ok(Self {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            scopes,
            expires_at,
        })
    }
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
    ) -> std::result::Result<String, CallbackFailure> {
        // Outside the deadline, so that a sign-in that runs out of time at the
        // provider still returns to where it started.
        let mut return_to = None;
        self.bounded(self.callback_inner(pool, auth, query, key, &mut return_to))
            .await
            .map_err(|error| CallbackFailure { error, return_to })
    }

    async fn callback_inner(
        &self,
        pool: &DbPool,
        auth: &AuthUser,
        query: McpOAuthCallback,
        key: &[u8; 32],
        // Set while a failure should return the person there.
        failed_return: &mut Option<String>,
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
        let return_to = safe_return_path(&pending.return_to)?;
        *failed_return = Some(return_to.clone());
        let credential = self.exchange(query, &sign_in, pending).await?;
        *failed_return = None;
        let encoded = serde_json::to_string(&credential).map_err(|_| provider_error())?;
        let encrypted = crate::encryption::encrypt(&encoded, key)?;
        connections::complete_sign_in(pool, &sign_in, &auth.user_id, &hash, &encrypted).await?;
        Ok(return_to)
    }

    /// The provider's side of a claimed sign-in: its answer to the person, and
    /// the code exchange.
    async fn exchange(
        &self,
        query: McpOAuthCallback,
        sign_in: &PendingSignIn,
        pending: Pending,
    ) -> Result<Credential> {
        if query.error.is_some() {
            return Err(invalid(
                "OAuth authorization was denied; no account was connected",
            ));
        }
        let code = query
            .code
            .filter(|value| !value.is_empty() && value.len() <= 8192)
            .ok_or_else(|| invalid("OAuth callback is missing an authorization code"))?;
        let (body, authorization) = token_request(&pending, sign_in, &code)?;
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
        let token = TokenGrant::parse(&response.body, &pending.scopes)?;
        Ok(Credential {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            issuer: sign_in.issuer.clone(),
            resource: sign_in.resource.clone(),
            token_endpoint: pending.token_endpoint,
            client_id: pending.client_id,
            client_secret: pending.client_secret,
            auth_method: pending.auth_method,
            scopes: token.scopes,
            expires_at: token.expires_at,
        })
    }
}

/// The code exchange's form and `Authorization` header.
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
    let authorization = authenticate_client(
        &mut form,
        &pending.auth_method,
        &pending.client_id,
        pending.client_secret.as_deref(),
    )?;
    Ok((form.finish().into_bytes(), authorization))
}

/// Add the client's authentication to a token request: in the form, or as the
/// returned header. All form values are encoded once. Basic authentication also
/// applies the OAuth form encoding to each credential before base64, per
/// RFC6749 2.3.1.
pub(super) fn authenticate_client(
    form: &mut url::form_urlencoded::Serializer<'_, String>,
    auth_method: &str,
    client_id: &str,
    client_secret: Option<&str>,
) -> Result<Option<String>> {
    Ok(match auth_method {
        "none" => {
            form.append_pair("client_id", client_id);
            None
        }
        "client_secret_post" => {
            form.append_pair("client_id", client_id);
            form.append_pair("client_secret", client_secret.ok_or_else(provider_error)?);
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
                    encode(client_id),
                    encode(client_secret.ok_or_else(provider_error)?)
                ))
            ))
        }
        _ => return Err(provider_error()),
    })
}
