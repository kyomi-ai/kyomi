// SPDX-License-Identifier: AGPL-3.0-or-later

//! Push notification REST endpoints — Web Push (VAPID) subscription management.
//!
//! ## Endpoints
//!
//! - `GET  /vapid-key`          — The VAPID public key, or null when push is not configured
//! - `POST /subscribe`          — Save a push subscription from the browser
//! - `POST /device`             — Whether this browser's subscription is the signed-in person's
//! - `POST /unsubscribe`        — Remove a push subscription by endpoint
//! - `GET  /subscriptions`      — List user's registered devices (settings UI)
//! - `DELETE /subscriptions/:id` — Remove a specific device subscription

use axum::{
    extract::{Path, State},
    http::HeaderMap,
    routing::{delete, get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};

use kyomi_agent::web_push;
use kyomi_auth::{
    middleware::{AuthUser, AuthUserAllowLapsed},
    push_service,
};

use crate::state::AppState;

// ===========================================================================
// Router
// ===========================================================================

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/vapid-key", get(get_vapid_key))
        .route("/subscribe", post(subscribe))
        .route("/device", post(device))
        .route("/unsubscribe", post(unsubscribe))
        .route("/subscriptions", get(list_subscriptions))
        .route("/subscriptions/{id}", delete(delete_subscription))
}

// ===========================================================================
// Types
// ===========================================================================

#[derive(Deserialize)]
struct SubscribeRequest {
    endpoint: String,
    p256dh: String,
    auth: String,
    user_agent: Option<String>,
    device_label: Option<String>,
    replaces: Option<String>,
}

#[derive(Deserialize)]
struct EndpointRequest {
    endpoint: String,
}

// ===========================================================================
// Handlers
// ===========================================================================

/// `GET /vapid-key` — The VAPID public key for `pushManager.subscribe()`, or
/// `null` when this server cannot send push notifications (it needs both
/// `VAPID_PRIVATE_KEY` and `VAPID_CONTACT`).
///
/// The `AuthUserAllowLapsed` handlers here only show or remove what exists, so
/// they keep working when billing has lapsed; adding a device does not.
async fn get_vapid_key(
    State(state): State<AppState>,
    _user: AuthUserAllowLapsed,
) -> Result<Json<Value>, kyomi_core::Error> {
    let public_key = web_push::public_key(
        state.config.vapid_private_key.as_deref(),
        state.config.vapid_contact.as_deref(),
    )
    .map_err(kyomi_core::Error::Internal)?;

    Ok(Json(json!({ "public_key": public_key })))
}

/// The sign-in session of the browser making this request.
async fn browser_session(
    state: &AppState,
    user_id: &str,
    headers: &HeaderMap,
) -> Result<String, kyomi_core::Error> {
    let name = &kyomi_core::constants::get().cookies.refresh_token_name;
    let family = match kyomi_auth::cookies::get_cookie_value(headers, name) {
        Some(token) => {
            kyomi_auth::token_service::session_family_id(&state.db, user_id, token).await?
        }
        None => None,
    };
    family.ok_or_else(|| {
        kyomi_core::Error::Unauthorized("Push notifications need a browser sign-in".into())
    })
}

/// `POST /subscribe` — Save a push subscription from the browser.
///
/// `endpoint` is validated before it ever reaches storage — see
/// `push_service::validate_push_endpoint` (KYO-219). The server will later
/// POST to this URL carrying a VAPID-signed `Authorization` header, so an
/// unvalidated endpoint is an SSRF primitive with credential leakage.
async fn subscribe(
    State(state): State<AppState>,
    user: AuthUser,
    headers: HeaderMap,
    Json(body): Json<SubscribeRequest>,
) -> Result<Json<Value>, kyomi_core::Error> {
    push_service::validate_push_endpoint(&body.endpoint).map_err(kyomi_core::Error::BadRequest)?;
    let session = browser_session(&state, &user.user_id, &headers).await?;

    let input = push_service::SaveSubscriptionInput {
        endpoint: body.endpoint,
        p256dh: body.p256dh,
        auth: body.auth,
        user_agent: body.user_agent,
        device_label: body.device_label,
        replaces: body.replaces,
    };

    let sub = push_service::save_subscription(&state.db, &user.user_id, &session, &input).await?;

    Ok(Json(json!({
        "id": sub.id,
        "device_label": sub.device_label,
    })))
}

/// `POST /device` — Given this browser's endpoint, return the id of the
/// signed-in person's record of it, or `null` if it is not theirs (in which
/// case no record of it remains, and the browser should unsubscribe).
async fn device(
    State(state): State<AppState>,
    user: AuthUserAllowLapsed,
    headers: HeaderMap,
    Json(body): Json<EndpointRequest>,
) -> Result<Json<Value>, kyomi_core::Error> {
    let session = browser_session(&state, &user.user_id, &headers).await?;
    let id = push_service::claim_device(&state.db, &user.user_id, &session, &body.endpoint).await?;
    Ok(Json(json!({ "id": id })))
}

/// `POST /unsubscribe` — Remove a push subscription by endpoint.
async fn unsubscribe(
    State(state): State<AppState>,
    user: AuthUserAllowLapsed,
    Json(body): Json<EndpointRequest>,
) -> Result<Json<Value>, kyomi_core::Error> {
    push_service::remove_subscription(&state.db, &user.user_id, &body.endpoint).await?;
    Ok(Json(json!({ "ok": true })))
}

/// `GET /subscriptions` — List user's registered push devices (settings UI).
async fn list_subscriptions(
    State(state): State<AppState>,
    user: AuthUserAllowLapsed,
) -> Result<Json<Value>, kyomi_core::Error> {
    let subs = push_service::list_user_subscriptions(&state.db, &user.user_id).await?;
    Ok(Json(json!({ "subscriptions": subs })))
}

/// `DELETE /subscriptions/:id` — Remove a specific device subscription.
async fn delete_subscription(
    State(state): State<AppState>,
    user: AuthUserAllowLapsed,
    Path(id): Path<i32>,
) -> Result<Json<Value>, kyomi_core::Error> {
    push_service::remove_subscription_by_id(&state.db, &user.user_id, id).await?;
    Ok(Json(json!({ "ok": true })))
}
