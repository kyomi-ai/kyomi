// SPDX-License-Identifier: AGPL-3.0-or-later

//! Google OAuth endpoints.
//!
//! Wire-compatible with Python's `routers/auth_google_oauth.py`.
//!
//! Phase 3B: Login flow (3 endpoints)
//!   - GET  /auth/google/login     — Generate authorization URL
//!   - POST /auth/google/callback  — Exchange code, detect new/existing user
//!   - POST /auth/accept-terms     — Accept terms, complete signup
//!
//! Phase 3C: BigQuery flow (5 endpoints) — added later

use axum::{
    extract::{Query, State},
    http::HeaderMap,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;

use kyomi_auth::security_events::{record_failed_login, Account, FailureReason, LoginMethod};
use kyomi_auth::{
    google_oauth::{self, OAuthData},
    middleware::AuthUser,
    rate_limiter,
    redis_ops,
    request_meta,
    session,
    user_service,
    websocket::helpers as ws_helpers,
};

use crate::state::AppState;

/// Build the Google OAuth router.
///
/// Mounted at `/auth` — these paths are relative:
///   - `/google/login`
///   - `/google/callback`
///   - `/accept-terms`
///   - `/google-oauth/connect`     (Phase 3C)
///   - `/google/link-callback`     (Phase 3C)
///   - `/google-oauth/disconnect`  (Phase 3C)
///   - `/google-oauth/status`      (Phase 3C)
///   - `/google-oauth/projects`    (Phase 3C)
pub fn routes() -> Router<AppState> {
    Router::new()
        // Phase 3B: Login flow
        .route("/google/login", get(google_login))
        .route("/google/callback", post(google_callback))
        .route("/accept-terms", post(accept_terms))
        // Phase 3C: BigQuery connect + management
        .route("/google-oauth/connect", get(google_oauth_connect))
        .route("/google/link-callback", post(google_link_callback))
        .route("/google-oauth/disconnect", post(google_oauth_disconnect))
        .route("/google-oauth/status", get(google_oauth_status))
        .route("/google-oauth/projects", get(google_oauth_projects))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

use kyomi_core::TERMS_VERSION;

// ---------------------------------------------------------------------------
// Request/Response types
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GoogleLoginQuery {
    oauth_continue: Option<String>,
}

#[derive(Deserialize)]
struct GoogleCallbackRequest {
    code: String,
    state: Option<String>,
}

#[derive(Deserialize)]
struct AcceptTermsRequest {
    temp_token: String,
    accepted: bool,
    #[serde(default)]
    marketing_consent: bool,
}

#[derive(Deserialize)]
struct LinkCallbackRequest {
    code: String,
    state: String,
}

// ---------------------------------------------------------------------------
// GET /auth/google/login
// ---------------------------------------------------------------------------

async fn google_login(
    State(state): State<AppState>,
    Query(query): Query<GoogleLoginQuery>,
) -> Result<Json<serde_json::Value>, kyomi_core::Error> {
    let (client_id, client_secret) = get_oauth_credentials(&state)?;
    let _ = client_secret; // Not needed for auth URL

    // Generate CSRF state token
    let csrf_state = redis_ops::generate_token();

    // Build redirect URI
    let redirect_uri = format!(
        "{}/auth/google/callback",
        state.config.frontend_url.trim_end_matches('/')
    );

    // Build authorization URL (login scopes, no offline access)
    let authorization_url = google_oauth::build_authorization_url(
        &client_id,
        &redirect_uri,
        &csrf_state,
        google_oauth::LOGIN_SCOPES,
        false, // don't force consent for login
        false, // no offline access
        // KYO-700: must NOT request every previously granted scope back —
        // otherwise a user who disconnected BigQuery (which revokes the
        // grant at Google) would have it silently re-granted on their next
        // plain sign-in.
        false,
    );

    // Store state in Redis
    let mut state_data = serde_json::json!({
        "created_at": chrono::Utc::now().to_rfc3339(),
    });
    if let Some(ref oauth_continue) = query.oauth_continue {
        state_data["oauth_continue"] = serde_json::json!(oauth_continue);
    }
    redis_ops::store_oauth_state(&state.kv, "google", &csrf_state, &state_data).await?;

    Ok(Json(serde_json::json!({
        "authorization_url": authorization_url,
        "state": csrf_state,
    })))
}

// ---------------------------------------------------------------------------
// POST /auth/google/callback
// ---------------------------------------------------------------------------

async fn google_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(data): Json<GoogleCallbackRequest>,
) -> Result<impl IntoResponse, kyomi_core::Error> {
    let (client_id, client_secret) = get_oauth_credentials(&state)?;

    let device = request_meta::extract_device_info(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref());
    let failed = |reason, account: Account<'_>| {
        record_failed_login(&state.db, LoginMethod::Google, reason, account, &device)
    };

    // Rate limit
    let ip = request_meta::extract_client_ip_with_header(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref());
    let rate_result = rate_limiter::check_rate_limit(&state.kv, &ip, "login").await?;
    if !rate_result.allowed {
        failed(FailureReason::RateLimited, Account::Unnamed);
        tracing::warn!(ip = %ip, "Google OAuth callback rate limited");
        return Err(kyomi_core::Error::TooManyRequests(
            format!("Rate limited. Try again in {} seconds", rate_result.retry_after_secs),
            rate_result.retry_after_secs,
        ));
    }

    // Verify CSRF state (optional — frontend may not send it)
    let mut oauth_continue = None;
    if let Some(ref csrf_state) = data.state {
        let state_data = redis_ops::verify_oauth_state(&state.kv, "google", csrf_state).await?;
        if let Some(state_data) = state_data {
            oauth_continue = state_data
                .get("oauth_continue")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
        }
    }

    // Exchange code for tokens
    let redirect_uri = format!(
        "{}/auth/google/callback",
        state.config.frontend_url.trim_end_matches('/')
    );
    let token_data =
        google_oauth::exchange_code_for_tokens(&client_id, &client_secret, &data.code, &redirect_uri)
            .await
            .inspect_err(|_| failed(FailureReason::GoogleCodeRejected, Account::Unnamed))?;

    // Get user info from Google
    let user_info = google_oauth::get_user_info(&token_data.access_token)
        .await
        .inspect_err(|_| failed(FailureReason::GoogleProfileUnavailable, Account::Unnamed))?;
    let email = user_info.email.to_lowercase();

    // Look up existing user
    let existing_user = user_service::get_user_by_email(&state.db, &email).await?;

    if let Some(user) = &existing_user
        && !user.active
    {
        failed(FailureReason::InactiveAccount, Account::Id(&user.user_id));
        return Err(kyomi_core::Error::Unauthorized("Invalid credentials".into()));
    }

    match existing_user {
        None => {
            // NEW USER — store pending signup, return temp token
            let temp_token = redis_ops::generate_token();
            let signup_data = serde_json::json!({
                "email": email,
                "name": user_info.name.unwrap_or_default(),
                "oauth_data": {
                    "google_id": user_info.id,
                    "oauth_provider": "google",
                    "picture": user_info.picture,
                }
            });
            redis_ops::store_pending_signup(&state.kv, &temp_token, &signup_data).await?;

            let redirect_url = format!(
                "{}/welcome?temp_token={temp_token}",
                state.config.frontend_url.trim_end_matches('/')
            );

            Ok((
                HeaderMap::new(),
                Json(serde_json::json!({
                    "status": "pending_terms",
                    "temp_token": temp_token,
                    "redirect_url": redirect_url,
                    "message": "Please accept terms to complete signup",
                })),
            ))
        }
        Some(user) if user.terms_accepted_at.is_none() => {
            // EXISTING USER — needs terms acceptance
            let temp_token = redis_ops::generate_token();
            let terms_data = serde_json::json!({
                "user_id": user.user_id,
                "email": email,
            });
            redis_ops::store_pending_terms(&state.kv, &temp_token, &terms_data).await?;

            let redirect_url = format!(
                "{}/welcome?temp_token={temp_token}&existing_user=true",
                state.config.frontend_url.trim_end_matches('/')
            );

            Ok((
                HeaderMap::new(),
                Json(serde_json::json!({
                    "status": "pending_terms",
                    "temp_token": temp_token,
                    "redirect_url": redirect_url,
                    "message": "Please accept updated terms",
                })),
            ))
        }
        Some(user) => {
            // EXISTING USER — terms accepted, normal login

            // Ensure google_oauth auth method exists
            let auth_method = user_service::get_auth_method(&state.db, &user.user_id, "google_oauth").await?;
            if auth_method.is_none() {
                let auth_data = serde_json::json!({
                    "linked_at": chrono::Utc::now().to_rfc3339(),
                });
                user_service::upsert_auth_method(&state.db, &user.user_id, "google_oauth", &auth_data)
                    .await?;
            }

            // Ensure user has a workspace
            let ws_ctx = user_service::get_user_workspace_context(&state.db, &user.user_id).await?;
            if ws_ctx.is_none() {
                user_service::create_workspace_for_user(
                    &state.db,
                    &user.user_id,
                    user.name.as_deref(),
                    &email,
                    Some(&state.config),
                )
                .await?;
            }

            // Update profile in oauth_data (NOT tokens — login doesn't store tokens)
            let existing_oauth = google_oauth::parse_oauth_data(
                user.oauth_data.as_deref(),
                &state.encryption_key,
            )?;

            let updated_oauth = OAuthData {
                google_id: Some(user_info.id),
                oauth_provider: Some("google".to_string()),
                picture: user_info.picture,
                last_oauth_login: Some(chrono::Utc::now().to_rfc3339()),
                // Preserve existing BigQuery tokens
                google_oauth_tokens: existing_oauth.and_then(|o| o.google_oauth_tokens),
                ..Default::default()
            };

            let encrypted =
                google_oauth::build_oauth_data(&updated_oauth, &state.encryption_key)?;
            user_service::update_user_oauth_data(&state.db, &user.user_id, Some(&encrypted))
                .await?;

            // Create authenticated session
            let sess = session::create_sign_in_session(
                &state.db,
                &state.kv,
                &state.config.jwt_secret,
                &user,
                &device,
            )
            .await?;

            let mut body = serde_json::json!({
                "message": "Successfully logged in with Google",
                "user": {
                    "user_id": sess.user.user_id,
                    "email": sess.user.email,
                    "name": sess.user.name,
                    "roles": sess.user.roles(),
                },
                "access_token": sess.access_token,
                "refresh_token": sess.refresh_token,
            });

            if let Some(ref oc) = oauth_continue {
                body["oauth_continue"] = serde_json::json!(oc);
            }

            Ok((sess.cookie_headers, Json(body)))
        }
    }
}

// ---------------------------------------------------------------------------
// POST /auth/accept-terms
// ---------------------------------------------------------------------------

async fn accept_terms(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(data): Json<AcceptTermsRequest>,
) -> Result<impl IntoResponse, kyomi_core::Error> {
    if !data.accepted {
        return Err(kyomi_core::Error::BadRequest(
            "You must accept the terms of service to continue".into(),
        ));
    }

    // Try pending signup first (new user)
    if let Some(signup_data) = redis_ops::get_pending_signup(&state.kv, &data.temp_token).await?
    {
        let email = signup_data["email"]
            .as_str()
            .ok_or_else(|| kyomi_core::Error::Internal("Missing email in signup data".into()))?;
        let name = signup_data["name"].as_str().unwrap_or("");

        // Create user (verified = true — OAuth means email is verified by Google)
        let user = user_service::create_user(&state.db, email, Some(name), true).await?;

        // Notify admin (Slack + email) — fire-and-forget
        let notify_state = state.clone();
        let notify_email = email.to_string();
        let notify_name = name.to_string();
        let notify_user_id = user.user_id.clone();
        tokio::spawn(async move {
            crate::routes::admin_notify::notify_signup(
                &notify_state,
                &notify_email,
                &notify_name,
                &notify_user_id,
            )
            .await;
        });

        // Store OAuth data
        if let Some(oauth_data_json) = signup_data.get("oauth_data") {
            let oauth = OAuthData {
                google_id: oauth_data_json.get("google_id").and_then(|v| v.as_str()).map(|s| s.to_string()),
                oauth_provider: oauth_data_json.get("oauth_provider").and_then(|v| v.as_str()).map(|s| s.to_string()),
                picture: oauth_data_json.get("picture").and_then(|v| v.as_str()).map(|s| s.to_string()),
                last_oauth_login: Some(chrono::Utc::now().to_rfc3339()),
                ..Default::default()
            };
            let encrypted = google_oauth::build_oauth_data(&oauth, &state.encryption_key)?;
            user_service::update_user_oauth_data(&state.db, &user.user_id, Some(&encrypted))
                .await?;
        }

        // Update terms
        user_service::update_terms_acceptance(
            &state.db,
            &user.user_id,
            TERMS_VERSION,
            data.marketing_consent,
        )
        .await?;

        // Register google_oauth auth method
        let auth_data = serde_json::json!({
            "linked_at": chrono::Utc::now().to_rfc3339(),
        });
        user_service::upsert_auth_method(&state.db, &user.user_id, "google_oauth", &auth_data)
            .await?;

        // Create personal workspace
        user_service::create_workspace_for_user(
            &state.db,
            &user.user_id,
            Some(name),
            email,
            Some(&state.config),
        )
        .await?;

        // Create authenticated session
        let device = request_meta::extract_device_info(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref());
        let sess = session::create_sign_in_session(
            &state.db,
            &state.kv,
            &state.config.jwt_secret,
            &user,
            &device,
        )
        .await?;

        let body = serde_json::json!({
            "message": "Account created successfully",
            "user": {
                "user_id": sess.user.user_id,
                "email": sess.user.email,
                "name": sess.user.name,
                "roles": sess.user.roles(),
            },
            "access_token": sess.access_token,
            "refresh_token": sess.refresh_token,
        });

        return Ok((sess.cookie_headers, Json(body)));
    }

    // Try pending terms (existing user)
    if let Some(terms_data) = redis_ops::get_pending_terms(&state.kv, &data.temp_token).await? {
        let user_id = terms_data["user_id"]
            .as_str()
            .ok_or_else(|| kyomi_core::Error::Internal("Missing user_id in terms data".into()))?;

        if let Some(user) = user_service::get_user_by_id(&state.db, user_id).await?
            && !user.active
        {
            record_failed_login(
                &state.db,
                LoginMethod::Google,
                FailureReason::InactiveAccount,
                Account::Id(&user.user_id),
                &request_meta::extract_device_info(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref()),
            );
            return Err(kyomi_core::Error::Unauthorized("Invalid credentials".into()));
        }

        // Update terms
        user_service::update_terms_acceptance(
            &state.db,
            user_id,
            TERMS_VERSION,
            data.marketing_consent,
        )
        .await?;

        // Get fresh user
        let user = user_service::get_user_by_id(&state.db, user_id)
            .await?
            .ok_or_else(|| kyomi_core::Error::NotFound("User not found".into()))?;

        // Create authenticated session
        let device = request_meta::extract_device_info(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref());
        let sess = session::create_sign_in_session(
            &state.db,
            &state.kv,
            &state.config.jwt_secret,
            &user,
            &device,
        )
        .await?;

        let body = serde_json::json!({
            "message": "Terms accepted successfully",
            "user": {
                "user_id": sess.user.user_id,
                "email": sess.user.email,
                "name": sess.user.name,
                "roles": sess.user.roles(),
            },
            "access_token": sess.access_token,
            "refresh_token": sess.refresh_token,
        });

        return Ok((sess.cookie_headers, Json(body)));
    }

    // Neither found
    record_failed_login(
        &state.db,
        LoginMethod::Google,
        FailureReason::InvalidChallenge,
        Account::Unnamed,
        &request_meta::extract_device_info(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref()),
    );
    Err(kyomi_core::Error::BadRequest(
        "Invalid or expired terms acceptance token".into(),
    ))
}

// ---------------------------------------------------------------------------
// GET /auth/google-oauth/connect (authenticated — BigQuery linking)
// ---------------------------------------------------------------------------

async fn google_oauth_connect(user: AuthUser) -> Result<(), kyomi_core::Error> {
    // KYO-704: this endpoint used to redirect straight to Google requesting
    // `google_oauth::BIGQUERY_SCOPES` with force-consent + offline access —
    // the exact account-wide credential escalation the retired `kyomi_oauth`
    // auth mode performed, and exactly what retiring it exists to stop.
    //
    // Audited every caller that used to reach this URL:
    // - `oauth_url_for_datasource` / `get_oauth_connect_url` (the two places
    //   that build this URL for the settings modal, the datasource list, and
    //   the onboarding checklist) now only ever produce it for BigQuery's
    //   `enterprise_oauth` mode, which is a different, slug-scoped endpoint —
    //   neither can reach this handler for `service_account` (the new
    //   default) or for an absent `auth_mode`.
    // - The one caller that still can is a datasource whose *stored*
    //   `connection_config.auth_mode` is still the now-retired `kyomi_oauth`
    //   (a pre-KYO-704 row nobody has re-saved) — the settings modal's
    //   legacy OAuth panel still renders for that row so the user can see
    //   its state, and its Connect button still points here.
    //
    // For that last, genuinely-reachable case, redirecting to Google and
    // granting the scopes anyway would be silently doing the exact thing
    // this ticket exists to stop. Report the same named, actionable error
    // `DatasourceTypeMetadata::get_active_auth_mode` already returns for
    // that row everywhere else, instead of a silent redirect.
    let (_, reason) = kyomi_core::datasource_registry::RETIRED_AUTH_MODES
        .iter()
        .find(|(id, _)| *id == "kyomi_oauth")
        .expect("kyomi_oauth is a permanent entry in RETIRED_AUTH_MODES");

    tracing::warn!(
        user_email = %user.email,
        "Rejected Google account linking (BigQuery kyomi_oauth) — auth mode is retired"
    );

    Err(kyomi_core::Error::BadRequest(format!(
        "datasource type 'bigquery': {reason}"
    )))
}

// ---------------------------------------------------------------------------
// POST /auth/google/link-callback
// ---------------------------------------------------------------------------

async fn google_link_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(data): Json<LinkCallbackRequest>,
) -> Result<Json<serde_json::Value>, kyomi_core::Error> {
    use kyomi_auth::auth_service::{google_link_callback_service, GoogleLinkCallbackParams};

    let (client_id, client_secret) = get_oauth_credentials(&state)?;
    let ip = request_meta::extract_client_ip_with_header(&headers, request_meta::peer_addr(&extensions), state.config.client_ip_header.as_ref());

    let result = google_link_callback_service(GoogleLinkCallbackParams {
        db: &state.db,
        kv: &state.kv,
        encryption_key: &state.encryption_key,
        code: &data.code,
        state: &data.state,
        client_id: &client_id,
        client_secret: &client_secret,
        frontend_url: &state.config.frontend_url,
        ip: &ip,
    })
    .await?;

    // Send credential_status_changed WebSocket notification (for BigQuery kyomi_oauth mode).
    // The service function does not have access to ws_manager (server-crate-specific),
    // so the route handler fires the notification using the data returned by the service.
    if let Some(workspace_id) = result.workspace_id {
        let ws_manager = state.ws_manager.clone();
        let ws_user_id = result.user_id.clone();
        tokio::spawn(async move {
            ws_helpers::send_credential_status_changed(
                &ws_manager,
                &ws_user_id,
                &workspace_id,
                // Global OAuth — no specific datasource slug; affects all BigQuery datasources
                "",
                "connected",
                "bigquery",
            )
            .await;
        });
    }

    Ok(Json(serde_json::json!({
        "message": "Google account successfully linked",
        "google_email": result.google_email,
        "bigquery_access": result.bigquery_access,
        "linked_at": chrono::Utc::now().to_rfc3339(),
    })))
}

// ---------------------------------------------------------------------------
// POST /auth/google-oauth/disconnect
// ---------------------------------------------------------------------------

async fn google_oauth_disconnect(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<serde_json::Value>, kyomi_core::Error> {
    // KYO-700: this used to duplicate `google_oauth_disconnect_service`'s
    // logic inline (clear-tokens-only, no revocation at Google) — a second
    // copy that would have needed the same revoke-before-clear fix applied
    // twice. Delegating to the shared service means this route and the
    // Leptos server_fn (`disconnect_google_oauth`) can no longer drift, and
    // both now revoke the grant at Google before clearing local state. A
    // revocation failure propagates as an `Err` here — the pre-existing
    // `IntoResponse for kyomi_core::Error` impl turns that into a non-2xx
    // response, so a REST caller sees that disconnect did not happen instead
    // of a false "disconnected" response.
    let result = google_oauth::google_oauth_disconnect_service(
        &state.db,
        &user.user_id,
        &state.encryption_key,
    )
    .await?;

    if result.already_disconnected {
        return Ok(Json(serde_json::json!({
            "already_disconnected": true,
        })));
    }

    Ok(Json(serde_json::json!({
        "message": "Google account disconnected successfully",
        "disconnected_account": result.disconnected_email.unwrap_or_default(),
        "bigquery_access": "disabled",
        "disconnected_at": chrono::Utc::now().to_rfc3339(),
    })))
}

// ---------------------------------------------------------------------------
// GET /auth/google-oauth/status
// ---------------------------------------------------------------------------

async fn google_oauth_status(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<serde_json::Value>, kyomi_core::Error> {
    let db_user = user_service::get_user_by_id(&state.db, &user.user_id)
        .await?
        .ok_or_else(|| kyomi_core::Error::NotFound("User not found".into()))?;

    let oauth_data = google_oauth::parse_oauth_data(
        db_user.oauth_data.as_deref(),
        &state.encryption_key,
    )?;

    let tokens = oauth_data
        .as_ref()
        .and_then(|o| o.google_oauth_tokens.as_ref());

    match tokens {
        None => {
            Ok(Json(serde_json::json!({
                "connected": false,
                "needs_bigquery_connect": true,
                "connect_url": "/api/v1/auth/google-oauth/connect",
                "disconnect_url": "/api/v1/auth/google-oauth/disconnect",
            })))
        }
        Some(t) => {
            let scope_str = &t.scope;
            let has_bq_scopes = google_oauth::has_bigquery_scopes(scope_str);
            let bq_access = google_oauth::bigquery_access_level(scope_str);

            // Check token expiry
            let expires_at = t.expires_at.as_deref();
            let has_refresh = t.refresh_token.is_some();

            let parsed_expiry = expires_at
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|exp| exp.with_timezone(&chrono::Utc));

            let token_expired = parsed_expiry
                .map(|exp| exp < chrono::Utc::now())
                .unwrap_or(false);

            // Only report expired if no refresh token
            let effectively_expired = token_expired && !has_refresh;

            let needs_connect = !has_bq_scopes || effectively_expired;

            let google_email = t.email.clone();
            let google_name = t.name.clone();

            // Parse scopes into a list
            let scopes: Vec<&str> = scope_str.split_whitespace().collect();

            // Calculate time to expiry
            let (expires_in_seconds, expires_in_minutes) = parsed_expiry
                .map(|exp| {
                    let secs = (exp - chrono::Utc::now()).num_seconds().max(0);
                    (secs, secs / 60)
                })
                .unwrap_or((0, 0));

            Ok(Json(serde_json::json!({
                "connected": true,
                "google_email": google_email,
                "google_name": google_name,
                "has_bigquery_scopes": has_bq_scopes,
                "bigquery_access": bq_access,
                "needs_bigquery_connect": needs_connect,
                "token_expired": effectively_expired,
                "has_refresh_token": has_refresh,
                "expires_at": expires_at,
                "expires_in_seconds": expires_in_seconds,
                "expires_in_minutes": expires_in_minutes,
                "scopes": scopes,
                "last_login": oauth_data.as_ref().and_then(|o| o.last_oauth_login.as_deref()),
                "can_disconnect": true,
                "connect_url": "/api/v1/auth/google-oauth/connect",
                "disconnect_url": "/api/v1/auth/google-oauth/disconnect",
            })))
        }
    }
}

// ---------------------------------------------------------------------------
// GET /auth/google-oauth/projects
// ---------------------------------------------------------------------------

async fn google_oauth_projects(
    State(state): State<AppState>,
    user: AuthUser,
) -> Result<Json<serde_json::Value>, kyomi_core::Error> {
    let client_id = state
        .config
        .google_oauth_client_id
        .as_deref()
        .ok_or_else(|| {
            kyomi_core::Error::Internal("GOOGLE_OAUTH_CLIENT_ID not configured".into())
        })?;
    let client_secret = state
        .config
        .google_oauth_client_secret
        .as_deref()
        .ok_or_else(|| {
            kyomi_core::Error::Internal("GOOGLE_OAUTH_CLIENT_SECRET not configured".into())
        })?;

    // Centralized token resolution: reads DB, checks expiry, refreshes, persists
    let tokens = google_oauth::ensure_valid_google_token(
        &state.db,
        &user.user_id,
        &state.encryption_key,
        client_id,
        client_secret,
    )
    .await?;

    let google_email = tokens.email.clone().unwrap_or_default();

    // Call Google Cloud Resource Manager API
    let client = kyomi_datasource_server::http_client()?;
    let resp = client
        .get(google_oauth::GOOGLE_PROJECTS_URI)
        .bearer_auth(&tokens.access_token)
        .query(&[("filter", "lifecycleState:ACTIVE")])
        .send()
        .await
        .map_err(|e| kyomi_core::Error::Internal(format!("Google projects request failed: {e}")))?;

    if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
        return Err(kyomi_core::Error::Unauthorized(
            "Google OAuth token expired or revoked".into(),
        ));
    }

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(kyomi_core::Error::Internal(format!(
            "Google projects request failed ({status}): {body}"
        )));
    }

    let body: serde_json::Value = resp.json().await.map_err(|e| {
        kyomi_core::Error::Internal(format!("Failed to parse projects response: {e}"))
    })?;

    // Extract projects and sort by name.
    // Shape must match Python's GCPService.list_projects_with_permission():
    //   { project_id, name, project_number, display_name, can_be_billing_project }
    let mut projects: Vec<serde_json::Value> = body["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|p| {
            let project_id = p["projectId"].as_str().unwrap_or("");
            let name = p["name"].as_str().unwrap_or(project_id);
            let project_number = p["projectNumber"].as_str().unwrap_or("");
            serde_json::json!({
                "project_id": project_id,
                "name": name,
                "project_number": project_number,
                "display_name": format!("{name} ({project_id})"),
                "can_be_billing_project": true,
            })
        })
        .collect();

    projects.sort_by(|a, b| {
        let name_a = a["name"].as_str().unwrap_or("");
        let name_b = b["name"].as_str().unwrap_or("");
        name_a.to_lowercase().cmp(&name_b.to_lowercase())
    });

    let total = projects.len();

    Ok(Json(serde_json::json!({
        "projects": projects,
        "total_count": total,
        "google_email": google_email,
    })))
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Get OAuth client credentials from config.
fn get_oauth_credentials(state: &AppState) -> kyomi_core::Result<(String, String)> {
    let client_id = state
        .config
        .google_oauth_client_id
        .as_ref()
        .ok_or_else(|| {
            kyomi_core::Error::Internal("GOOGLE_OAUTH_CLIENT_ID not configured".into())
        })?
        .clone();

    let client_secret = state
        .config
        .google_oauth_client_secret
        .as_ref()
        .ok_or_else(|| {
            kyomi_core::Error::Internal("GOOGLE_OAUTH_CLIENT_SECRET not configured".into())
        })?
        .clone();

    Ok((client_id, client_secret))
}
