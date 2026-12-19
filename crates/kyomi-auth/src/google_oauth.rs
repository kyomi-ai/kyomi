// SPDX-License-Identifier: AGPL-3.0-or-later

//! Google OAuth service — authorization URL construction, token exchange, user info.
//!
//! Wire-compatible with Python's `GoogleOAuthService`.
//! Uses direct HTTP calls (reqwest) instead of a Google SDK.

use serde::{Deserialize, Serialize};

use crate::datasource_oauth::TokenResponse;

// ---------------------------------------------------------------------------
// Google API endpoints
// ---------------------------------------------------------------------------

pub const GOOGLE_AUTH_URI: &str = "https://accounts.google.com/o/oauth2/auth";
pub const GOOGLE_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
pub const GOOGLE_USER_INFO_URI: &str = "https://www.googleapis.com/oauth2/v2/userinfo";
pub const GOOGLE_PROJECTS_URI: &str =
    "https://cloudresourcemanager.googleapis.com/v1/projects";
pub const GOOGLE_REVOKE_URI: &str = "https://oauth2.googleapis.com/revoke";

// ---------------------------------------------------------------------------
// Scopes
// ---------------------------------------------------------------------------

/// Minimal scopes for login (identify the user).
pub const LOGIN_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

/// Full scopes for BigQuery access (connect flow).
pub const BIGQUERY_SCOPES: &[&str] = &[
    "https://www.googleapis.com/auth/bigquery.readonly",
    "https://www.googleapis.com/auth/cloudplatformprojects.readonly",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
];

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Google userinfo response.
#[derive(Debug, Deserialize)]
pub struct GoogleUserInfo {
    pub id: String,
    pub email: String,
    pub name: Option<String>,
    pub picture: Option<String>,
    pub verified_email: Option<bool>,
}

/// Structured OAuth data stored encrypted in `users.oauth_data`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OAuthData {
    pub google_id: Option<String>,
    pub oauth_provider: Option<String>,
    pub picture: Option<String>,
    pub last_oauth_login: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub google_oauth_tokens: Option<GoogleOAuthTokens>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_reconnect_cancelled: Option<bool>,
}

/// Google OAuth tokens stored for BigQuery access.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoogleOAuthTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub token_type: String,
    pub scope: String,
    pub expires_in: Option<i64>,
    pub expires_at: Option<String>,
    pub email: Option<String>,
    pub name: Option<String>,
}

// ---------------------------------------------------------------------------
// Authorization URL
// ---------------------------------------------------------------------------

/// Build a Google OAuth authorization URL.
///
/// - `login` flow: minimal scopes, no offline access, optional consent prompt
/// - `bigquery` flow: full scopes, offline access, forced consent
///
/// `include_granted_scopes` must be set per call site, not assumed `true`:
/// Google's `include_granted_scopes=true` hands back **every** scope ever
/// granted to this OAuth client for the user, not just the ones requested in
/// this authorization. That's exactly what the `bigquery` connect flow wants
/// (a user can connect BigQuery, then later re-consent to add another
/// datasource without losing the first grant) — but it's the opposite of
/// what the plain `login` flow wants: after a user disconnects BigQuery
/// (KYO-700, `google_oauth_disconnect_service`, which revokes the grant at
/// Google), the very next sign-in must not silently hand the BigQuery scopes
/// back by requesting the union of everything the client was ever granted.
pub fn build_authorization_url(
    client_id: &str,
    redirect_uri: &str,
    state: &str,
    scopes: &[&str],
    force_consent: bool,
    offline_access: bool,
    include_granted_scopes: bool,
) -> String {
    let scope = scopes.join(" ");

    let mut params = url::form_urlencoded::Serializer::new(String::new());
    params
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", &scope)
        .append_pair("state", state);

    if include_granted_scopes {
        params.append_pair("include_granted_scopes", "true");
    }

    if offline_access {
        params.append_pair("access_type", "offline");
    }

    if force_consent {
        params.append_pair("prompt", "consent");
    }

    format!("{GOOGLE_AUTH_URI}?{}", params.finish())
}

// ---------------------------------------------------------------------------
// Token exchange
// ---------------------------------------------------------------------------

/// Exchange an authorization code for tokens.
pub async fn exchange_code_for_tokens(
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> kyomi_core::Result<TokenResponse> {
    let client = crate::http_client()?;

    let resp = client
        .post(GOOGLE_TOKEN_URI)
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect_uri),
        ])
        .send()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Google token exchange failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(kyomi_core::Error::BadRequest(format!(
            "Google token exchange failed ({status}): {body}"
        )));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Failed to parse token response: {e}")))
}

// ---------------------------------------------------------------------------
// Token refresh
// ---------------------------------------------------------------------------

/// Refresh a Google OAuth access token using the application's credentials.
///
/// This is for the `kyomi_oauth` auth mode where the user connected via the
/// app's own Google OAuth client. The caller supplies that client's id and
/// secret (from `Config` for background jobs), not per-datasource credentials.
///
/// Matches Python's `credentials.refresh(request)` in `get_oauth_credentials()`.
pub async fn refresh_access_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> kyomi_core::Result<TokenResponse> {
    let client = crate::http_client()?;

    let resp = client
        .post(GOOGLE_TOKEN_URI)
        .form(&[
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ])
        .send()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Google token refresh failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(kyomi_core::Error::Internal(format!(
            "Google token refresh failed ({status}): {body}"
        )));
    }

    resp.json::<TokenResponse>()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Failed to parse refresh response: {e}")))
}

/// Check if a `GoogleOAuthTokens` access token is expired or about to expire.
///
/// Uses a 300-second (5-minute) buffer matching the Python implementation.
/// Returns `true` if expired, about to expire, or if no expiry info is available.
pub fn is_token_expired(tokens: &GoogleOAuthTokens) -> bool {
    const BUFFER_SECS: i64 = 300;

    if let Some(ref expires_at_str) = tokens.expires_at {
        let s = expires_at_str.trim();
        if s.is_empty() {
            return true;
        }

        // Try RFC 3339 (e.g., "2025-06-15T12:00:00+00:00" or "2025-06-15T12:00:00Z")
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
            let now = chrono::Utc::now();
            let buffer = chrono::Duration::seconds(BUFFER_SECS);
            return now >= dt.with_timezone(&chrono::Utc) - buffer;
        }

        // Try ISO 8601 without timezone (assume UTC)
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S") {
            let now = chrono::Utc::now();
            let buffer = chrono::Duration::seconds(BUFFER_SECS);
            return now >= naive.and_utc() - buffer;
        }

        // Try with fractional seconds
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
            let now = chrono::Utc::now();
            let buffer = chrono::Duration::seconds(BUFFER_SECS);
            return now >= naive.and_utc() - buffer;
        }
    }

    // No expiry info or unparseable — assume expired (safe default)
    true
}

// ---------------------------------------------------------------------------
// Token revocation (KYO-700)
// ---------------------------------------------------------------------------

/// Outcome of asking Google to revoke a token via `GOOGLE_REVOKE_URI`.
///
/// Both variants mean the grant is gone at Google and it is safe for the
/// caller to clear its own local copy of the tokens. They're kept distinct
/// (rather than collapsed to `()`) so callers can log which case happened,
/// and so tests can assert on the exact classification instead of just
/// "did not error".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoogleRevokeOutcome {
    /// Google confirmed the token was live and has now revoked it (and its
    /// paired token — revoking either an access or refresh token revokes
    /// the whole grant).
    Revoked,
    /// Google returned HTTP 400, meaning the token was already
    /// invalid/expired. The grant is already gone, so this counts as
    /// success rather than a failure to disconnect.
    AlreadyInvalid,
}

/// Choose which stored token to send to `/revoke`.
///
/// Prefers the refresh token: it's the longer-lived credential, and the
/// BigQuery connect flow always requests `access_type=offline`, so a
/// refresh token is expected to be present. Falls back to the access token
/// for any tokens obtained before that was true. Google's revoke endpoint
/// accepts either kind and revoking either one revokes the whole grant, so
/// this preference is about picking the more durable credential to send —
/// not about one kind being able to revoke more than the other.
fn select_revocation_token(tokens: &GoogleOAuthTokens) -> &str {
    tokens
        .refresh_token
        .as_deref()
        .unwrap_or(&tokens.access_token)
}

/// Which Google grant a revocation request is about, so the failure text
/// names the thing the user actually tried to disconnect (KYO-714).
///
/// The revocation path was written for KYO-700's single call site — the
/// user's own Google account link — and hardcoded "Your Google account is
/// still connected". The per-datasource BigQuery Enterprise disconnect now
/// shares the same code, and there that sentence reads as the user's Kyomi
/// login rather than the datasource's grant. The noun is a parameter rather
/// than a second copy of the function so the 400-means-already-invalid rule
/// stays in exactly one place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GoogleGrantSubject {
    /// The user's own Google account link — KYO-700's
    /// `google_oauth_disconnect_service`.
    SignInAccount,

    /// One datasource's stored Google OAuth grant — KYO-714's
    /// `crate::datasource_oauth::datasource_oauth_disconnect_service`.
    Datasource,
}

impl GoogleGrantSubject {
    /// Build the user-facing error for a revocation that did not definitely
    /// succeed. `detail` says what went wrong (a status, a transport error).
    ///
    /// `SignInAccount`'s wording is KYO-700's, preserved verbatim.
    fn revocation_failure(self, detail: &str) -> kyomi_core::Error {
        kyomi_core::Error::Internal(match self {
            Self::SignInAccount => format!(
                "Google did not confirm the account was disconnected ({detail}). Your \
                 Google account is still connected — please try again."
            ),
            Self::Datasource => format!(
                "Google did not confirm the datasource was disconnected ({detail}). This \
                 datasource is still connected to Google — please try again."
            ),
        })
    }
}

/// Map a `/revoke` response status to an outcome, or an error for anything
/// that isn't a definite "the grant is gone" answer.
///
/// Split out as a pure function (no I/O) so the success/failure decision can
/// be unit tested without a live call to Google — see `mod tests` below.
/// `subject` only selects the wording of the failure; the classification
/// itself is identical for every caller.
fn classify_revoke_status(
    status: reqwest::StatusCode,
    subject: GoogleGrantSubject,
) -> kyomi_core::Result<GoogleRevokeOutcome> {
    if status.is_success() {
        Ok(GoogleRevokeOutcome::Revoked)
    } else if status == reqwest::StatusCode::BAD_REQUEST {
        // Google's documented shape for "this token is already
        // invalid/expired" — the grant is already gone, so this is the
        // desired end state, not a failure.
        Ok(GoogleRevokeOutcome::AlreadyInvalid)
    } else {
        Err(subject.revocation_failure(&format!("revocation failed with status {status}")))
    }
}

/// Revoke a single Google OAuth token **string** at the given `/revoke`
/// endpoint.
///
/// This is the HTTP call itself, split out from [`revoke_google_token_at`]
/// (KYO-714) so a caller that holds a bare token string rather than a
/// [`GoogleOAuthTokens`] can reuse it. The per-datasource BigQuery
/// Enterprise disconnect path is exactly that caller: its tokens come out of
/// an encrypted `user_datasource_credentials.credentials` JSON blob as two
/// loose strings — see
/// `crate::datasource_oauth::datasource_oauth_disconnect_service`.
///
/// Google-specific by design, not merely by name: the 400-means-already-
/// invalid rule encoded in [`classify_revoke_status`] and the user-facing
/// wording are Google's, and both of this function's callers are revoking a
/// Google grant. A provider with different revocation semantics needs its
/// own function, not a caller of this one.
///
/// `revoke_uri` is a parameter so `mod tests` can point it at a local
/// `wiremock::MockServer` and exercise the real HTTP path (status handling,
/// transport failures) without ever reaching Google. `subject` names which
/// grant is being revoked, so the two call sites do not describe each
/// other's failure — see [`GoogleGrantSubject`].
pub(crate) async fn revoke_google_token_string_at(
    revoke_uri: &str,
    token: &str,
    subject: GoogleGrantSubject,
) -> kyomi_core::Result<GoogleRevokeOutcome> {
    let client = crate::http_client()?;

    let resp = client
        .post(revoke_uri)
        .form(&[("token", token)])
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| subject.revocation_failure(&format!("revocation request failed: {e}")))?;

    classify_revoke_status(resp.status(), subject)
}

/// Revoke a Google OAuth grant at the given `/revoke` endpoint.
///
/// Internal seam so `mod tests` can point this at a local
/// `wiremock::MockServer` and exercise the real HTTP path without ever
/// reaching Google. Production code should call [`revoke_google_token`], not
/// this directly.
async fn revoke_google_token_at(
    revoke_uri: &str,
    tokens: &GoogleOAuthTokens,
) -> kyomi_core::Result<GoogleRevokeOutcome> {
    revoke_google_token_string_at(
        revoke_uri,
        select_revocation_token(tokens),
        GoogleGrantSubject::SignInAccount,
    )
    .await
}

/// Revoke a Google OAuth grant.
///
/// Calls `POST {GOOGLE_REVOKE_URI}` with the token chosen by
/// [`select_revocation_token`]. A 400 response means the token was already
/// invalid — that's treated as success, since the grant is already gone.
///
/// Any other failure (network error, timeout, non-400 status) is returned as
/// an `Err`, and **the caller must not clear local state in that case**. If
/// local state were cleared while revocation is unconfirmed, Kyomi would
/// discard the only copy of the token it holds — the grant would stay live
/// at Google, and Kyomi would have no way to ever revoke it again. Failing
/// the disconnect instead keeps the token so the user can retry. See
/// `google_oauth_disconnect_service`, the only caller.
pub async fn revoke_google_token(
    tokens: &GoogleOAuthTokens,
) -> kyomi_core::Result<GoogleRevokeOutcome> {
    revoke_google_token_at(GOOGLE_REVOKE_URI, tokens).await
}

// ---------------------------------------------------------------------------
// Centralized token resolution — THE single entry point
// ---------------------------------------------------------------------------

/// Get a valid Google OAuth access token for the given user.
///
/// This is the **single centralized method** for obtaining Google OAuth tokens.
/// It mirrors Python's `GoogleOAuthService.get_oauth_credentials()`:
///
/// 1. Reads the user's encrypted `oauth_data` from the database
/// 2. Checks if the access token is expired (300s buffer)
/// 3. If expired, refreshes using the app's Google OAuth client credentials
/// 4. Persists the refreshed tokens back to the database
/// 5. Returns the valid `GoogleOAuthTokens`
///
/// **All code paths that need a Google access token MUST use this function.**
/// Do NOT read `oauth_data` and extract `access_token` directly — that bypasses
/// refresh and will break when tokens expire.
pub async fn ensure_valid_google_token(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
    client_id: &str,
    client_secret: &str,
) -> kyomi_core::Result<GoogleOAuthTokens> {
    // 1. Read user from DB
    let db_user = crate::user_service::get_user_by_id(db, user_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("User not found".into()))?;

    // 2. Decrypt and parse oauth_data
    let mut oauth_data = parse_oauth_data(db_user.oauth_data.as_deref(), encryption_key)?
        .ok_or_else(|| {
            kyomi_core::Error::BadRequest(
                "No Google OAuth data found. Please connect your Google account first.".into(),
            )
        })?;

    let mut tokens = oauth_data.google_oauth_tokens.take().ok_or_else(|| {
        kyomi_core::Error::BadRequest(
            "No BigQuery tokens found. Please connect with BigQuery scopes.".into(),
        )
    })?;

    // 3. Check expiry and refresh if needed
    if is_token_expired(&tokens) {
        if let Some(ref refresh_token) = tokens.refresh_token {
            tracing::info!(user_id = %user_id, "Google OAuth token expired, refreshing");

            let refreshed = refresh_access_token(client_id, client_secret, refresh_token).await?;

            // Update tokens with refreshed values
            tokens.access_token = refreshed.access_token;
            if let Some(expires_in) = refreshed.expires_in {
                let expires_at = chrono::Utc::now() + chrono::Duration::seconds(expires_in);
                tokens.expires_at = Some(expires_at.to_rfc3339());
                tokens.expires_in = Some(expires_in);
            }
            if let Some(new_refresh) = refreshed.refresh_token {
                tokens.refresh_token = Some(new_refresh);
            }

            // 4. Persist refreshed tokens back to DB
            oauth_data.google_oauth_tokens = Some(tokens.clone());
            let encrypted = build_oauth_data(&oauth_data, encryption_key)?;
            crate::user_service::update_user_oauth_data(db, user_id, Some(&encrypted)).await?;

            tracing::info!(user_id = %user_id, "Google OAuth token refreshed and persisted");
        } else {
            return Err(kyomi_core::Error::BadRequest(
                "Google OAuth token expired and no refresh token available. \
                 Please reconnect your Google account."
                    .into(),
            ));
        }
    }

    // 5. Return valid tokens
    Ok(tokens)
}

// ---------------------------------------------------------------------------
// Datasource provider helpers
// ---------------------------------------------------------------------------

/// The `oauth_data` a datasource provider gets for `kyomi_oauth`: the user's
/// Google tokens plus the OAuth client that issued them, so a long query or
/// stream can renew its access token itself instead of failing when the token
/// expires (the provider renews through the shared cache in kyomi-datasource).
///
/// The client fields are added to the value handed to the provider only. They
/// are not part of [`OAuthData`], which is what `users.oauth_data` stores, so
/// the client secret is never written to the database. The key names are
/// kyomi-datasource's own constants. Nothing may log or `Debug`-print this
/// value: it holds the user's tokens and the client secret
/// (`UserContext`'s `Debug` redacts it).
pub(crate) fn datasource_oauth_data(
    tokens: GoogleOAuthTokens,
    client_id: &str,
    client_secret: &str,
) -> serde_json::Value {
    use kyomi_datasource_server::{OAUTH_DATA_CLIENT_ID, OAUTH_DATA_CLIENT_SECRET};
    // `OAuthData` always serializes to a JSON object, so adding keys to it
    // cannot fail.
    let mut value = serde_json::json!(OAuthData {
        google_oauth_tokens: Some(tokens),
        ..Default::default()
    });
    value[OAUTH_DATA_CLIENT_ID] = client_id.into();
    value[OAUTH_DATA_CLIENT_SECRET] = client_secret.into();
    value
}

/// Build a `UserContext` for datasource provider creation (Google OAuth path).
///
/// Loads the user's Google OAuth tokens from the DB, refreshes if expired, and
/// returns a populated `UserContext`. If Google OAuth is not configured
/// (`client_id` / `client_secret` are `None`) or the user has no tokens, the
/// `oauth_data` field is `None` — providers that support multiple auth modes
/// (e.g. BigQuery with service-account auth) will fall back automatically.
///
/// # Parameters
///
/// - `db` — database pool
/// - `user_id` — user whose OAuth tokens to resolve
/// - `encryption_key` — key used to decrypt stored OAuth data; only consulted
///   when `google_client_id` and `google_client_secret` are both `Some`.
///   Pass `None` in environments where the key is not configured — the function
///   returns an error only if the key is needed but absent.
/// - `google_client_id` / `google_client_secret` — OAuth app credentials; both
///   must be `Some` for token resolution to proceed
/// - `user_email` — passed through verbatim into `UserContext`
/// - `workspace_id` — passed through verbatim into `UserContext`
pub async fn build_datasource_user_context(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: Option<&[u8; 32]>,
    google_client_id: Option<&str>,
    google_client_secret: Option<&str>,
    user_email: String,
    workspace_id: String,
) -> kyomi_core::Result<Option<kyomi_datasource_server::UserContext>> {
    let oauth_data = if let (Some(client_id), Some(client_secret)) =
        (google_client_id, google_client_secret)
    {
        let key = encryption_key.ok_or_else(|| {
            kyomi_core::Error::Internal("Encryption key not configured".into())
        })?;
        match ensure_valid_google_token(db, user_id, key, client_id, client_secret).await {
            Ok(tokens) => Some(datasource_oauth_data(tokens, client_id, client_secret)),
            Err(_) => None,
        }
    } else {
        None
    };

    Ok(Some(kyomi_datasource_server::UserContext {
        oauth_data,
        user_email,
        workspace_id,
    }))
}

/// Build the [`kyomi_datasource_server::UserContext`] for a caller that
/// requires the user's Google tokens to load and refresh successfully
/// (`kyomi_oauth` BigQuery catalog indexing, KYO-1028).
///
/// Unlike [`build_datasource_user_context`], which turns a missing or
/// unrefreshable `oauth_data` into the `None` a multi-mode provider falls back
/// from, this returns the error from [`ensure_valid_google_token`] so the
/// caller can record why the run could not get a token. The returned context
/// carries the OAuth client under the provider-only keys of
/// [`datasource_oauth_data`]; the client secret is never written to
/// `users.oauth_data`.
pub async fn build_required_datasource_user_context(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
    google_client_id: &str,
    google_client_secret: &str,
    user_email: String,
    workspace_id: String,
) -> kyomi_core::Result<kyomi_datasource_server::UserContext> {
    let tokens = ensure_valid_google_token(
        db,
        user_id,
        encryption_key,
        google_client_id,
        google_client_secret,
    )
    .await?;
    let oauth_data = datasource_oauth_data(tokens, google_client_id, google_client_secret);
    Ok(kyomi_datasource_server::UserContext {
        oauth_data: Some(oauth_data),
        user_email,
        workspace_id,
    })
}

// ---------------------------------------------------------------------------
// User info
// ---------------------------------------------------------------------------

/// Fetch user info from Google using an access token.
pub async fn get_user_info(access_token: &str) -> kyomi_core::Result<GoogleUserInfo> {
    let client = crate::http_client()?;

    let resp = client
        .get(GOOGLE_USER_INFO_URI)
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Google userinfo request failed: {e}")))?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(kyomi_core::Error::BadRequest(format!(
            "Google userinfo request failed ({status}): {body}"
        )));
    }

    resp.json::<GoogleUserInfo>()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Failed to parse userinfo: {e}")))
}

// ---------------------------------------------------------------------------
// OAuth data helpers
// ---------------------------------------------------------------------------

/// Decrypt and parse `users.oauth_data` from the database.
pub fn parse_oauth_data(
    encrypted: Option<&str>,
    key: &[u8; 32],
) -> kyomi_core::Result<Option<OAuthData>> {
    let Some(encrypted) = encrypted else {
        return Ok(None);
    };

    if encrypted.is_empty() {
        return Ok(None);
    }

    let json_str = crate::encryption::decrypt(encrypted, key)?;
    let data: OAuthData = serde_json::from_str(&json_str)?;
    Ok(Some(data))
}

/// Serialize and encrypt `OAuthData` for storage in `users.oauth_data`.
pub fn build_oauth_data(
    data: &OAuthData,
    key: &[u8; 32],
) -> kyomi_core::Result<String> {
    let json_str = serde_json::to_string(data)?;
    crate::encryption::encrypt(&json_str, key)
}

// ---------------------------------------------------------------------------
// Scope checking
// ---------------------------------------------------------------------------

/// Check if the stored scopes include BigQuery access.
pub fn has_bigquery_scopes(scopes_str: &str) -> bool {
    scopes_str.contains("bigquery") || scopes_str.contains("cloud-platform")
}

/// Determine BigQuery access level from scopes.
pub fn bigquery_access_level(scopes_str: &str) -> &'static str {
    if scopes_str.contains("cloud-platform") {
        "full"
    } else if scopes_str.contains("bigquery") {
        "readonly"
    } else {
        "none"
    }
}

// ---------------------------------------------------------------------------
// Service functions — business logic extracted for reuse by server_fns
// ---------------------------------------------------------------------------

/// Result of `google_oauth_status_service`.
///
/// Defined in `kyomi_types` as `GoogleOAuthStatus` (the canonical wire name)
/// because it also crosses into the WASM client as a server_fn response —
/// see `kyomi_types::datasource_contracts`. Re-exported under this
/// service-return name so existing call sites keep compiling unchanged.
pub use kyomi_types::GoogleOAuthStatus as GoogleOAuthStatusResult;

/// Get the current Google OAuth connection status for a user.
///
/// Reads the user's encrypted `oauth_data` from the database and returns
/// the connection status without making any external API calls.
///
/// Mirrors the logic from `apps/server/src/routes/auth_google_oauth.rs::google_oauth_status`.
pub async fn google_oauth_status_service(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
) -> kyomi_core::Result<GoogleOAuthStatusResult> {
    let db_user = crate::user_service::get_user_by_id(db, user_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("User not found".into()))?;

    let oauth_data = parse_oauth_data(db_user.oauth_data.as_deref(), encryption_key)?;
    let tokens = oauth_data
        .as_ref()
        .and_then(|o| o.google_oauth_tokens.as_ref());

    match tokens {
        None => Ok(GoogleOAuthStatusResult {
            connected: false,
            google_email: None,
            has_bigquery_scopes: false,
            needs_bigquery_connect: true,
            token_expired: false,
            has_refresh_token: false,
        }),
        Some(t) => {
            let has_bq_scopes = has_bigquery_scopes(&t.scope);
            let has_refresh = t.refresh_token.is_some();
            let token_expired = t
                .expires_at
                .as_deref()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|exp| exp.with_timezone(&chrono::Utc) < chrono::Utc::now())
                .unwrap_or(false);
            // Only report expired if no refresh token to auto-refresh
            let effectively_expired = token_expired && !has_refresh;
            let needs_connect = !has_bq_scopes || effectively_expired;

            Ok(GoogleOAuthStatusResult {
                connected: true,
                google_email: t.email.clone(),
                has_bigquery_scopes: has_bq_scopes,
                needs_bigquery_connect: needs_connect,
                token_expired: effectively_expired,
                has_refresh_token: has_refresh,
            })
        }
    }
}

/// Result of `google_oauth_disconnect_service`.
///
/// Defined in `kyomi_types` because it also crosses into the WASM client as
/// a server_fn response — see `kyomi_types::datasource_contracts`.
pub use kyomi_types::GoogleOAuthDisconnectResult;

/// Disconnect Google OAuth from a user account.
///
/// Revokes the grant with Google *before* touching local state, then clears the
/// stored tokens from the user's `oauth_data` and removes the `google_oauth`
/// auth method entry. If revocation is not confirmed, the disconnect fails and
/// local state is left intact — see `google_oauth_disconnect_service_at` below
/// for why that direction is the safe one.
///
/// Both entrypoints delegate here: the Leptos `disconnect_google_oauth` server
/// fn, and the REST route
/// `apps/server/src/routes/auth_google_oauth.rs::google_oauth_disconnect`.
pub async fn google_oauth_disconnect_service(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
) -> kyomi_core::Result<GoogleOAuthDisconnectResult> {
    google_oauth_disconnect_service_at(GOOGLE_REVOKE_URI, db, user_id, encryption_key).await
}

/// Test seam for [`google_oauth_disconnect_service`]: identical behavior
/// with an injectable revoke endpoint, so `mod tests` below can point it at
/// a local `wiremock::MockServer` and prove the fail-closed revocation
/// policy end-to-end (DB state included) without ever reaching Google.
async fn google_oauth_disconnect_service_at(
    revoke_uri: &str,
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
) -> kyomi_core::Result<GoogleOAuthDisconnectResult> {
    let db_user = crate::user_service::get_user_by_id(db, user_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("User not found".into()))?;

    let existing_oauth = parse_oauth_data(db_user.oauth_data.as_deref(), encryption_key)?;

    let tokens = existing_oauth
        .as_ref()
        .and_then(|o| o.google_oauth_tokens.as_ref());

    let Some(tokens) = tokens else {
        return Ok(GoogleOAuthDisconnectResult {
            success: true,
            already_disconnected: true,
            disconnected_email: None,
        });
    };

    // Refuse *before* revoking anything if disconnecting would strand the
    // user with no way to sign in (KYO-701) — reuses the exact predicate
    // `remove_auth_method` enforces below, so the two can never disagree.
    // This has to run before `revoke_google_token_at`: that call revokes the
    // grant at Google and `update_user_oauth_data` below clears our only
    // copy of the tokens, both irreversible. If the guard only fired inside
    // `remove_auth_method`, a blocked disconnect would still have revoked
    // the grant and wiped the local tokens before telling the user no —
    // locking them out anyway, just with extra, unrecoverable damage done
    // first.
    crate::user_service::guard_last_sign_in_method(db, user_id, "google_oauth").await?;

    // Revoke the grant at Google *before* clearing our only copy of the
    // token. A failure here (network error, timeout, non-400 status) must
    // abort the disconnect and leave local state untouched — see
    // `revoke_google_token`'s doc comment for why clearing on an unconfirmed
    // revocation would permanently strand the grant at Google.
    match revoke_google_token_at(revoke_uri, tokens).await {
        Ok(outcome) => {
            tracing::info!(user_id = %user_id, outcome = ?outcome, "Google OAuth grant revoked");
        }
        Err(e) => {
            tracing::warn!(
                user_id = %user_id,
                error = %e,
                "Google OAuth revocation failed; disconnect aborted, local tokens preserved"
            );
            return Err(e);
        }
    }

    let disconnected_email = tokens.email.clone();

    // Clear OAuth tokens but keep picture
    let cleared_oauth = OAuthData {
        picture: existing_oauth.and_then(|o| o.picture),
        ..Default::default()
    };

    let encrypted = build_oauth_data(&cleared_oauth, encryption_key)?;
    crate::user_service::update_user_oauth_data(db, user_id, Some(&encrypted)).await?;
    crate::user_service::remove_auth_method(db, user_id, "google_oauth").await?;

    Ok(GoogleOAuthDisconnectResult {
        success: true,
        already_disconnected: false,
        disconnected_email,
    })
}

/// A single Google Cloud project.
///
/// Defined in `kyomi_types` because it also crosses into the WASM client as
/// a server_fn response — see `kyomi_types::datasource_contracts`.
pub use kyomi_types::GoogleProject;

/// Result of `google_oauth_projects_service`.
///
/// Defined in `kyomi_types` because it also crosses into the WASM client as
/// a server_fn response — see `kyomi_types::datasource_contracts`.
pub use kyomi_types::GoogleOAuthProjectsResult;

/// List active GCP projects visible to a resolved Google OAuth access
/// token, via the Cloud Resource Manager API.
///
/// Split out of `google_oauth_projects_service` (KYO-444) so a caller that
/// has already resolved an access token through some *other* path can reuse
/// the Resource Manager call instead of re-implementing it. The BigQuery
/// catalog indexer is exactly that caller: it gets a token for each request
/// from kyomi-datasource's shared token cache through the
/// `resolve_bigquery_access` wrapper, in every `auth_mode` (`kyomi_oauth` /
/// `enterprise_oauth` / `service_account` / `adc`). The token resolution
/// `google_oauth_projects_service` performs below is `kyomi_oauth`-specific
/// and would be the wrong call for the other modes.
///
/// A `resourcemanager.projects.list` permission denial (common for service
/// accounts scoped only to e.g. "BigQuery Job User") surfaces as an `Err`
/// here — callers decide how to degrade (see
/// `kyomi_agent::catalog::indexers::bigquery`, which turns it into a
/// recorded `"failed"` status rather than a silent skip).
///
/// Takes the resolved [`GoogleAccessToken`] rather than a bare string so an
/// `adc` token's `quota_project` is sent as `x-goog-user-project` (KYO-1019);
/// every existing mode's token has no quota project, so its requests are
/// unchanged.
pub async fn list_active_google_projects(
    access_token: &kyomi_datasource_server::GoogleAccessToken,
) -> kyomi_core::Result<Vec<GoogleProject>> {
    let client = crate::http_client()?;
    let resp = access_token
        .authorize(client.get(GOOGLE_PROJECTS_URI))
        .query(&[("filter", "lifecycleState:ACTIVE")])
        .send()
        .await
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("Google projects request failed: {e}"))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if let Some(error) =
            crate::catalog::indexers::bigquery_rest::google_adc_rejection(access_token, status, &body)
        {
            return Err(error);
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(kyomi_core::Error::Unauthorized(
                "Google OAuth token expired or revoked".into(),
            ));
        }
        return Err(kyomi_core::Error::Internal(format!(
            "Google projects request failed ({status}): {body}"
        )));
    }

    let body: serde_json::Value = resp.json().await.map_err(|e| {
        kyomi_core::Error::Internal(format!("Failed to parse projects response: {e}"))
    })?;

    let mut projects: Vec<GoogleProject> = body["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let project_id = p["projectId"].as_str().unwrap_or("").to_string();
            let name = p["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(&project_id)
                .to_string();
            GoogleProject { project_id, name }
        })
        .collect();

    projects.sort_by_key(|a| a.name.to_lowercase());

    Ok(projects)
}

/// List Google Cloud projects accessible to the authenticated user.
///
/// Resolves the user's Google OAuth token (refreshing if needed), then
/// calls the Google Cloud Resource Manager API to list active projects.
///
/// Mirrors the logic from `apps/server/src/routes/auth_google_oauth.rs::google_oauth_projects`.
pub async fn google_oauth_projects_service(
    db: &kyomi_core::DbPool,
    user_id: &str,
    encryption_key: &[u8; 32],
    client_id: &str,
    client_secret: &str,
) -> kyomi_core::Result<GoogleOAuthProjectsResult> {
    let tokens = ensure_valid_google_token(db, user_id, encryption_key, client_id, client_secret)
        .await?;

    let access = kyomi_datasource_server::GoogleAccessToken::without_quota_project(
        tokens.access_token,
    );
    let projects = list_active_google_projects(&access).await?;

    Ok(GoogleOAuthProjectsResult {
        projects,
        message: None,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{seed_user, sqlite_pool, test_key, test_pool};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn tokens_with(refresh: Option<&str>, access: &str) -> GoogleOAuthTokens {
        GoogleOAuthTokens {
            access_token: access.to_string(),
            refresh_token: refresh.map(str::to_string),
            token_type: "Bearer".to_string(),
            scope: "https://www.googleapis.com/auth/bigquery.readonly".to_string(),
            expires_in: Some(3600),
            expires_at: None,
            email: Some("user@example.com".to_string()),
            name: None,
        }
    }

    // ── select_revocation_token ─────────────────────────────────────────

    #[test]
    fn select_revocation_token_prefers_refresh_token() {
        let tokens = tokens_with(Some("refresh-abc"), "access-xyz");
        assert_eq!(select_revocation_token(&tokens), "refresh-abc");
    }

    #[test]
    fn select_revocation_token_falls_back_to_access_token() {
        let tokens = tokens_with(None, "access-xyz");
        assert_eq!(select_revocation_token(&tokens), "access-xyz");
    }

    // ── classify_revoke_status ───────────────────────────────────────────

    #[test]
    fn classify_2xx_is_revoked() {
        let outcome =
            classify_revoke_status(reqwest::StatusCode::OK, GoogleGrantSubject::SignInAccount)
                .unwrap();
        assert_eq!(outcome, GoogleRevokeOutcome::Revoked);
    }

    #[test]
    fn classify_400_is_already_invalid_not_an_error() {
        let outcome = classify_revoke_status(
            reqwest::StatusCode::BAD_REQUEST,
            GoogleGrantSubject::SignInAccount,
        )
        .unwrap();
        assert_eq!(outcome, GoogleRevokeOutcome::AlreadyInvalid);
    }

    #[test]
    fn classify_500_is_err() {
        let result = classify_revoke_status(
            reqwest::StatusCode::INTERNAL_SERVER_ERROR,
            GoogleGrantSubject::SignInAccount,
        );
        assert!(
            result.is_err(),
            "a 500 must not be treated as a successful revocation"
        );
    }

    #[test]
    fn classify_401_is_err_not_already_invalid() {
        // A 401 means the caller isn't authorized to revoke — it does NOT
        // mean the token itself is already invalid. Only 400 gets the
        // "already gone" treatment; every other non-2xx status is a real
        // failure that must block clearing local state.
        let result = classify_revoke_status(
            reqwest::StatusCode::UNAUTHORIZED,
            GoogleGrantSubject::SignInAccount,
        );
        assert!(result.is_err());
    }

    /// KYO-714 gave the revocation path a second caller — a BigQuery
    /// *datasource* — so the failure text can no longer assume it is talking
    /// about the user's own Google account link. Each subject must name its
    /// own grant, and KYO-700's original sentence must survive verbatim on
    /// its original path.
    #[test]
    fn revocation_failure_names_the_grant_it_was_asked_about() {
        let status = reqwest::StatusCode::INTERNAL_SERVER_ERROR;

        let sign_in = classify_revoke_status(status, GoogleGrantSubject::SignInAccount)
            .expect_err("a 500 is a failure");
        assert_eq!(
            sign_in.user_message(),
            format!(
                "Google did not confirm the account was disconnected (revocation failed \
                 with status {status}). Your Google account is still connected — please \
                 try again."
            ),
            "KYO-700's wording must not regress on its own path"
        );

        let datasource = classify_revoke_status(status, GoogleGrantSubject::Datasource)
            .expect_err("a 500 is a failure");
        let message = datasource.user_message();
        assert!(
            !message.contains("Your Google account"),
            "a datasource revocation failure must not tell the user their Kyomi \
             sign-in account is still connected: {message}"
        );
        assert!(
            message.contains("datasource"),
            "the message must name the datasource grant it is about: {message}"
        );
    }

    // ── revoke_google_token_at — real HTTP boundary via wiremock ─────────

    #[tokio::test]
    async fn revoke_at_200_sends_the_preferred_token_and_returns_revoked() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;

        let tokens = tokens_with(Some("refresh-abc"), "access-xyz");
        let revoke_uri = format!("{}/revoke", mock_server.uri());
        let outcome = revoke_google_token_at(&revoke_uri, &tokens).await.unwrap();

        assert_eq!(outcome, GoogleRevokeOutcome::Revoked);

        let requests = mock_server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(requests.len(), 1);
        let body = String::from_utf8(requests[0].body.clone()).unwrap();
        assert!(
            body.contains("refresh-abc"),
            "must send the refresh token, not the access token, when both are present: {body}"
        );
        assert!(!body.contains("access-xyz"));
    }

    #[tokio::test]
    async fn revoke_at_400_is_ok_already_invalid() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&mock_server)
            .await;

        let tokens = tokens_with(None, "access-xyz");
        let revoke_uri = format!("{}/revoke", mock_server.uri());
        let outcome = revoke_google_token_at(&revoke_uri, &tokens).await.unwrap();

        assert_eq!(outcome, GoogleRevokeOutcome::AlreadyInvalid);
    }

    #[tokio::test]
    async fn revoke_at_500_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let tokens = tokens_with(None, "access-xyz");
        let revoke_uri = format!("{}/revoke", mock_server.uri());
        let result = revoke_google_token_at(&revoke_uri, &tokens).await;

        assert!(
            result.is_err(),
            "a 500 must fail closed, not be treated as revoked"
        );
    }

    #[tokio::test]
    async fn revoke_at_transport_failure_is_err() {
        // Nothing is listening on this address — a genuine connection
        // failure, not a mocked status code. Proves the fail-closed policy
        // covers transport errors, not just bad HTTP statuses.
        let tokens = tokens_with(None, "access-xyz");
        let result = revoke_google_token_at("http://127.0.0.1:1/revoke", &tokens).await;

        assert!(
            result.is_err(),
            "a transport failure must fail closed exactly like a bad HTTP status"
        );
    }

    // ── google_oauth_disconnect_service_at — DB state under each outcome ─

    #[tokio::test]
    async fn disconnect_clears_local_state_when_revocation_succeeds() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();

        let data = OAuthData {
            google_oauth_tokens: Some(tokens_with(Some("refresh-abc"), "access-xyz")),
            ..Default::default()
        };
        let encrypted = build_oauth_data(&data, &key).unwrap();
        crate::user_service::update_user_oauth_data(&db, "u1", Some(&encrypted))
            .await
            .unwrap();
        crate::user_service::upsert_auth_method(&db, "u1", "google_oauth", &serde_json::json!({}))
            .await
            .unwrap();
        // KYO-701: also give this user a password, so disconnecting Google
        // doesn't strand them — this test is about the revocation/clear
        // path, not the last-sign-in-method guard (covered separately by
        // `disconnect_refuses_and_never_calls_google_when_it_is_the_only_sign_in_method`).
        crate::user_service::upsert_auth_method(&db, "u1", "password", &serde_json::json!({"hash": "x"}))
            .await
            .unwrap();

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;
        let revoke_uri = format!("{}/revoke", mock_server.uri());

        let result = google_oauth_disconnect_service_at(&revoke_uri, &db, "u1", &key)
            .await
            .unwrap();

        assert!(result.success);
        assert!(!result.already_disconnected);

        let db_user = crate::user_service::get_user_by_id(&db, "u1")
            .await
            .unwrap()
            .unwrap();
        let stored = parse_oauth_data(db_user.oauth_data.as_deref(), &key).unwrap();
        assert!(
            stored.and_then(|o| o.google_oauth_tokens).is_none(),
            "tokens must be cleared once revocation is confirmed"
        );

        let auth_method = crate::user_service::get_auth_method(&db, "u1", "google_oauth")
            .await
            .unwrap();
        assert!(
            auth_method.is_none(),
            "the google_oauth auth method must be deactivated"
        );
    }

    #[tokio::test]
    async fn disconnect_preserves_local_state_when_revocation_fails() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();

        let data = OAuthData {
            google_oauth_tokens: Some(tokens_with(Some("refresh-abc"), "access-xyz")),
            ..Default::default()
        };
        let encrypted = build_oauth_data(&data, &key).unwrap();
        crate::user_service::update_user_oauth_data(&db, "u1", Some(&encrypted))
            .await
            .unwrap();
        crate::user_service::upsert_auth_method(&db, "u1", "google_oauth", &serde_json::json!({}))
            .await
            .unwrap();
        // KYO-701: also give this user a password, so the KYO-701 guard
        // doesn't intercept the call before it ever reaches Google — this
        // test is specifically about the revocation-failure path, proven
        // below by asserting the mock server actually received the request.
        crate::user_service::upsert_auth_method(&db, "u1", "password", &serde_json::json!({"hash": "x"}))
            .await
            .unwrap();

        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;
        let revoke_uri = format!("{}/revoke", mock_server.uri());

        let result = google_oauth_disconnect_service_at(&revoke_uri, &db, "u1", &key).await;

        assert!(
            result.is_err(),
            "disconnect must fail when Google does not confirm revocation"
        );

        let requests = mock_server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert_eq!(
            requests.len(),
            1,
            "this test must exercise the revocation-failure path, not the KYO-701 guard"
        );

        let db_user = crate::user_service::get_user_by_id(&db, "u1")
            .await
            .unwrap()
            .unwrap();
        let stored = parse_oauth_data(db_user.oauth_data.as_deref(), &key).unwrap();
        assert!(
            stored.and_then(|o| o.google_oauth_tokens).is_some(),
            "tokens must be preserved when revocation could not be confirmed — otherwise \
             Kyomi loses its only copy of the token and can never revoke the grant"
        );

        let auth_method = crate::user_service::get_auth_method(&db, "u1", "google_oauth")
            .await
            .unwrap();
        assert!(
            auth_method.is_some(),
            "the google_oauth auth method must remain active when disconnect failed"
        );
    }

    #[tokio::test]
    async fn disconnect_refuses_and_never_calls_google_when_it_is_the_only_sign_in_method() {
        // KYO-701: google_oauth is this user's only sign-in method (no
        // password, no passkey). The pre-check must refuse before
        // `revoke_google_token_at` ever runs — proven here by asserting the
        // mock server received zero requests, not just by the Err return —
        // and must leave both the stored tokens and the auth method row
        // untouched, exactly like the revocation-failure case above.
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();

        let data = OAuthData {
            google_oauth_tokens: Some(tokens_with(Some("refresh-abc"), "access-xyz")),
            ..Default::default()
        };
        let encrypted = build_oauth_data(&data, &key).unwrap();
        crate::user_service::update_user_oauth_data(&db, "u1", Some(&encrypted))
            .await
            .unwrap();
        crate::user_service::upsert_auth_method(&db, "u1", "google_oauth", &serde_json::json!({}))
            .await
            .unwrap();

        // Would respond 200 (a confirmed revocation) if ever called — the
        // point of this test is that it must not be called at all.
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&mock_server)
            .await;
        let revoke_uri = format!("{}/revoke", mock_server.uri());

        let result = google_oauth_disconnect_service_at(&revoke_uri, &db, "u1", &key).await;

        assert!(
            matches!(result, Err(kyomi_core::Error::Conflict(_))),
            "disconnect must be refused with Conflict when google_oauth is the only sign-in \
             method, got {result:?}"
        );

        let requests = mock_server
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(
            requests.is_empty(),
            "the pre-check must run before any call to Google — revoking a grant the user was \
             just told 'no' about is irreversible"
        );

        let db_user = crate::user_service::get_user_by_id(&db, "u1")
            .await
            .unwrap()
            .unwrap();
        let stored = parse_oauth_data(db_user.oauth_data.as_deref(), &key).unwrap();
        assert!(
            stored.and_then(|o| o.google_oauth_tokens).is_some(),
            "tokens must be untouched when the pre-check refuses the disconnect"
        );

        let auth_method = crate::user_service::get_auth_method(&db, "u1", "google_oauth")
            .await
            .unwrap();
        assert!(
            auth_method.is_some(),
            "the google_oauth auth method must remain active when the pre-check refuses"
        );
    }

    #[tokio::test]
    async fn disconnect_still_reports_already_disconnected_when_no_tokens_stored() {
        // The pre-check must not disturb the existing already_disconnected
        // early return: a user with no stored Google tokens at all (e.g.
        // disconnect was already completed, or never connected) still gets
        // that response rather than being routed into the guard.
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();

        let result = google_oauth_disconnect_service_at(GOOGLE_REVOKE_URI, &db, "u1", &key)
            .await
            .unwrap();

        assert!(result.success);
        assert!(result.already_disconnected);
    }

    // ── build_authorization_url — include_granted_scopes is per-flow ────

    #[test]
    fn authorization_url_omits_include_granted_scopes_when_false() {
        let url = build_authorization_url(
            "client-id",
            "https://example.com/cb",
            "state",
            LOGIN_SCOPES,
            false,
            false,
            false,
        );
        assert!(!url.contains("include_granted_scopes"));
    }

    #[test]
    fn authorization_url_includes_granted_scopes_when_true() {
        let url = build_authorization_url(
            "client-id",
            "https://example.com/cb",
            "state",
            BIGQUERY_SCOPES,
            true,
            true,
            true,
        );
        assert!(url.contains("include_granted_scopes=true"));
    }

    // ── datasource_oauth_data / build_datasource_user_context (KYO-1017) ──

    const CLIENT_SECRET: &str = "client-secret-must-stay-out-of-debug-and-the-db";

    fn fresh_tokens() -> GoogleOAuthTokens {
        GoogleOAuthTokens {
            expires_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
            ..tokens_with(Some("refresh-abc"), "access-xyz")
        }
    }

    #[test]
    fn datasource_oauth_data_adds_the_oauth_client_under_the_datasource_crates_names() {
        use kyomi_datasource_server::{OAUTH_DATA_CLIENT_ID, OAUTH_DATA_CLIENT_SECRET};

        let value = datasource_oauth_data(fresh_tokens(), "client-id", CLIENT_SECRET);

        assert_eq!(value[OAUTH_DATA_CLIENT_ID], "client-id");
        assert_eq!(value[OAUTH_DATA_CLIENT_SECRET], CLIENT_SECRET);
        assert_eq!(value["google_oauth_tokens"]["access_token"], "access-xyz");
        assert_eq!(value["google_oauth_tokens"]["refresh_token"], "refresh-abc");
    }

    #[tokio::test]
    async fn the_datasource_user_context_carries_the_client_but_never_stores_or_prints_it() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();
        let encrypted = build_oauth_data(
            &OAuthData {
                google_oauth_tokens: Some(fresh_tokens()),
                ..Default::default()
            },
            &key,
        )
        .expect("encrypt");
        crate::user_service::update_user_oauth_data(&db, "u1", Some(&encrypted))
            .await
            .expect("store");

        let ctx = build_datasource_user_context(
            &db,
            "u1",
            Some(&key),
            Some("client-id"),
            Some(CLIENT_SECRET),
            "u1@example.com".into(),
            "ws-1".into(),
        )
        .await
        .expect("context")
        .expect("some");

        let oauth_data = ctx.oauth_data.as_ref().expect("oauth_data");
        assert_eq!(oauth_data["google_oauth_client_id"], "client-id");
        assert_eq!(oauth_data["google_oauth_client_secret"], CLIENT_SECRET);
        assert_eq!(oauth_data["google_oauth_tokens"]["refresh_token"], "refresh-abc");
        let shown = format!("{ctx:?} {ctx:#?}");
        for secret in [CLIENT_SECRET, "refresh-abc", "access-xyz"] {
            assert!(!shown.contains(secret), "{shown}");
        }
        // What the database holds is unchanged: no client in it.
        let db_user = crate::user_service::get_user_by_id(&db, "u1")
            .await
            .expect("query")
            .expect("user");
        let stored = parse_oauth_data(db_user.oauth_data.as_deref(), &key)
            .expect("parse")
            .expect("data");
        let stored = serde_json::to_string(&stored).expect("serialize");
        assert!(!stored.contains(CLIENT_SECRET), "{stored}");
        assert!(!stored.contains("google_oauth_client"), "{stored}");
    }

    /// KYO-1028: a required `kyomi_oauth` context returns the token error to
    /// the caller instead of turning it into an empty `oauth_data`.
    #[tokio::test]
    async fn build_required_datasource_user_context_returns_the_token_error() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "u1", "u1@example.com").await;
        let key = test_key();

        let err = build_required_datasource_user_context(
            &db,
            "u1",
            &key,
            "client-id",
            CLIENT_SECRET,
            "u1@example.com".into(),
            "ws-1".into(),
        )
        .await
        .expect_err("a user with no stored tokens cannot get a context");

        assert!(
            err.to_string().contains("No Google OAuth data found"),
            "must keep the underlying token error: {err}"
        );
    }
}
