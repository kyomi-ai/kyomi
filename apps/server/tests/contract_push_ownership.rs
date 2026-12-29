// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1058: a push subscription belongs to one person and one sign-in.
//!
//! A browser endpoint that two users share must never carry one user's alerts
//! to the other, and every way of ending a session must also end that
//! session's notifications. Each test runs against SQLite and Postgres.

use chrono::{Duration, Utc};
use kyomi_core::DbPool;
use kyomi_test_harness::{on_both_databases, setup_auth_context_on, AuthContext};
use serde_json::json;

const P256DH: &str =
    "BNvsCh-iTzovU3ujQD_THGIPeFKTMjZV0V4GN3IeN5otYKGgFtPEQ7IC0D0kGE8VPil54L_IcWUsIMIjpwa2bww";
const AUTH: &str = "BdoZ3UeQMCUdmCzzw6OuDg";

/// A signed-in browser: the access token plus the refresh cookie of one
/// sign-in session.
struct Browser {
    refresh: String,
    family: String,
}

async fn sign_in(ctx: &AuthContext) -> Browser {
    let refresh = format!("refresh-{}", kyomi_auth::token_service::generate_family_id());
    let family = kyomi_auth::token_service::generate_family_id();
    kyomi_auth::token_service::store_refresh_token(
        &ctx.db,
        &ctx.user_id,
        &kyomi_auth::token_service::hash_refresh_token(&refresh),
        Utc::now() + Duration::days(7),
        &kyomi_auth::token_service::DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        },
        &family,
    )
    .await
    .expect("store refresh token");
    Browser { refresh, family }
}

fn cookie(ctx: &AuthContext, browser: &Browser) -> String {
    format!(
        "access_token={}; refresh_token={}",
        ctx.access_token, browser.refresh
    )
}

fn post(ctx: &AuthContext, path: &str, cookie: &str) -> reqwest::RequestBuilder {
    reqwest::Client::new()
        .post(format!("{}{path}", ctx.base_url))
        .header("origin", "http://localhost:5173")
        .header("cookie", cookie.to_string())
}

fn endpoint(name: &str) -> String {
    format!("https://fcm.googleapis.com/fcm/send/{name}")
}

async fn subscribe(ctx: &AuthContext, browser: &Browser, endpoint: &str) -> reqwest::StatusCode {
    post(ctx, "/api/v1/push/subscribe", &cookie(ctx, browser))
        .json(&json!({ "endpoint": endpoint, "p256dh": P256DH, "auth": AUTH }))
        .send()
        .await
        .expect("subscribe request")
        .status()
}

async fn rows(db: &DbPool, endpoint: &str) -> Vec<String> {
    #[derive(sqlx::FromRow)]
    struct Row {
        user_id: String,
    }
    kyomi_core::db_fetch_all!(
        db,
        Row,
        "SELECT user_id FROM push_subscriptions WHERE endpoint = $1",
        endpoint
    )
    .expect("select subscriptions")
    .into_iter()
    .map(|r| r.user_id)
    .collect()
}

async fn user(db: DbPool, who: &str) -> AuthContext {
    setup_auth_context_on(db, "Push Ownership", "push-owner", who).await
}

async fn one_browser_two_people(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let b = user(db.clone(), "b").await;
    let shared = endpoint("shared-browser");

    let a_session = sign_in(&a).await;
    assert!(subscribe(&a, &a_session, &shared).await.is_success());
    let b_session = sign_in(&b).await;
    assert!(subscribe(&b, &b_session, &shared).await.is_success());

    assert_eq!(rows(&db, &shared).await, vec![b.user_id.clone()]);
}
on_both_databases!(one_browser_two_people);

async fn subscribing_needs_a_live_sign_in(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let session = sign_in(&a).await;
    kyomi_auth::token_service::revoke_token_family(&db, &session.family)
        .await
        .expect("revoke");
    let target = endpoint("revoked-session");

    // The access token is still valid for up to 15 minutes after revocation.
    assert!(subscribe(&a, &session, &target).await.is_client_error());
    assert!(rows(&db, &target).await.is_empty());
}
on_both_databases!(subscribing_needs_a_live_sign_in);

/// Sign in twice, subscribe one device from each, run `revoke` against the
/// first sign-in, and return whether each device is still registered.
async fn after_revoking<F>(db: DbPool, revoke: F) -> (bool, bool)
where
    F: AsyncFnOnce(&AuthContext, &Browser),
{
    let a = user(db.clone(), "a").await;
    let first = sign_in(&a).await;
    let second = sign_in(&a).await;
    assert!(subscribe(&a, &first, &endpoint("first")).await.is_success());
    assert!(subscribe(&a, &second, &endpoint("second")).await.is_success());

    revoke(&a, &first).await;

    (
        !rows(&db, &endpoint("first")).await.is_empty(),
        !rows(&db, &endpoint("second")).await.is_empty(),
    )
}

/// The Logout button: the current session's refresh token is revoked.
async fn logout_ends_this_devices_alerts(db: DbPool) {
    let pool = db.clone();
    let kept = after_revoking(db, async move |_, first| {
        kyomi_auth::security_service::logout(&pool, Some(&first.refresh))
            .await
            .expect("logout");
    })
    .await;
    assert_eq!(kept, (false, true));
}
on_both_databases!(logout_ends_this_devices_alerts);

/// Settings → Security: revoke one session (also used by the REST auth layer).
async fn revoking_one_session_ends_its_alerts(db: DbPool) {
    let pool = db.clone();
    let kept = after_revoking(db, async move |a, first| {
        #[derive(sqlx::FromRow)]
        struct Row {
            token_id: String,
        }
        let row = kyomi_core::db_fetch_one!(
            &pool,
            Row,
            "SELECT token_id FROM refresh_tokens WHERE family_id = $1",
            &first.family
        )
        .expect("token row");
        assert!(
            kyomi_auth::token_service::revoke_user_refresh_token(&pool, &a.user_id, &row.token_id)
                .await
                .expect("revoke session")
        );
    })
    .await;
    assert_eq!(kept, (false, true));
}
on_both_databases!(revoking_one_session_ends_its_alerts);

/// Log out all devices, password recovery and passkey recovery, and refresh
/// token reuse all go through `revoke_all_user_sessions`.
async fn log_out_everywhere_ends_all_alerts(db: DbPool) {
    let pool = db.clone();
    let kept = after_revoking(db, async move |a, _| {
        kyomi_auth::token_service::revoke_all_user_sessions(&pool, &a.user_id)
            .await
            .expect("revoke all");
    })
    .await;
    assert_eq!(kept, (false, false));
}
on_both_databases!(log_out_everywhere_ends_all_alerts);

async fn revoking_all_refresh_tokens_ends_all_alerts(db: DbPool) {
    let pool = db.clone();
    let kept = after_revoking(db, async move |a, _| {
        kyomi_auth::token_service::revoke_all_user_refresh_tokens(&pool, &a.user_id)
            .await
            .expect("revoke all tokens");
    })
    .await;
    assert_eq!(kept, (false, false));
}
on_both_databases!(revoking_all_refresh_tokens_ends_all_alerts);

/// A rotated-away refresh token used after the grace period revokes the family.
async fn detected_token_theft_ends_that_sessions_alerts(db: DbPool) {
    let pool = db.clone();
    let kept = after_revoking(db, async move |_, first| {
        let hash = kyomi_auth::token_service::hash_refresh_token(&first.refresh);
        let long_ago = Utc::now() - Duration::hours(1);
        kyomi_core::db_execute!(
            &pool,
            "UPDATE refresh_tokens SET replaced_at = $1 WHERE token_hash = $2",
            long_ago,
            &hash
        )
        .expect("mark replaced");
        let result = kyomi_auth::token_service::verify_refresh_token(&pool, &first.refresh)
            .await
            .expect("verify");
        assert!(matches!(
            result,
            kyomi_auth::token_service::RefreshTokenVerifyResult::TheftDetected { .. }
        ));
    })
    .await;
    assert_eq!(kept, (false, true));
}
on_both_databases!(detected_token_theft_ends_that_sessions_alerts);

/// Going quiet for longer than a session lasts is not signing out: alerts have
/// to keep arriving while nobody opens Kyomi.
async fn an_idle_expired_session_keeps_its_alerts(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let session = sign_in(&a).await;
    let target = endpoint("idle");
    assert!(subscribe(&a, &session, &target).await.is_success());

    let yesterday = Utc::now() - Duration::days(1);
    kyomi_core::db_execute!(
        &db,
        "UPDATE refresh_tokens SET expires_at = $1 WHERE family_id = $2",
        yesterday,
        &session.family
    )
    .expect("expire session");

    assert_eq!(rows(&db, &target).await, vec![a.user_id.clone()]);
}
on_both_databases!(an_idle_expired_session_keeps_its_alerts);

async fn device(ctx: &AuthContext, browser: &Browser, endpoint: &str) -> serde_json::Value {
    let response = post(ctx, "/api/v1/push/device", &cookie(ctx, browser))
        .json(&json!({ "endpoint": endpoint }))
        .send()
        .await
        .expect("device request");
    assert!(response.status().is_success(), "{}", response.status());
    response.json::<serde_json::Value>().await.expect("JSON")["id"].clone()
}

/// Someone else signs in on the same browser: the app asks whose the browser's
/// subscription is, and the answer removes the previous person's record.
async fn another_person_claiming_the_browser_gets_nothing_and_releases_it(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let b = user(db.clone(), "b").await;
    let shared = endpoint("claimed");
    let a_session = sign_in(&a).await;
    assert!(subscribe(&a, &a_session, &shared).await.is_success());
    assert!(device(&a, &a_session, &shared).await.is_number());

    let b_session = sign_in(&b).await;
    assert!(device(&b, &b_session, &shared).await.is_null());
    assert!(rows(&db, &shared).await.is_empty());
}
on_both_databases!(another_person_claiming_the_browser_gets_nothing_and_releases_it);

/// Signing in again (or switching workspace) starts a new session; the device
/// follows it, so ending the session in use now removes the device.
async fn a_claimed_device_follows_the_session_in_use(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let first = sign_in(&a).await;
    let second = sign_in(&a).await;
    let target = endpoint("follows");
    assert!(subscribe(&a, &first, &target).await.is_success());
    assert!(device(&a, &second, &target).await.is_number());

    kyomi_auth::token_service::revoke_token_family(&db, &first.family)
        .await
        .expect("revoke the old session");
    assert_eq!(rows(&db, &target).await.len(), 1);

    kyomi_auth::token_service::revoke_token_family(&db, &second.family)
        .await
        .expect("revoke the current session");
    assert!(rows(&db, &target).await.is_empty());
}
on_both_databases!(a_claimed_device_follows_the_session_in_use);

/// Removing another device takes effect on the server, and only for its owner.
async fn removing_a_device_is_the_owners_alone(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let b = user(db.clone(), "b").await;
    let a_session = sign_in(&a).await;
    let target = endpoint("removed");
    assert!(subscribe(&a, &a_session, &target).await.is_success());
    let id = device(&a, &a_session, &target).await;

    let delete = |ctx: &AuthContext| {
        reqwest::Client::new()
            .delete(format!("{}/api/v1/push/subscriptions/{id}", ctx.base_url))
            .header("origin", "http://localhost:5173")
            .header("cookie", format!("access_token={}", ctx.access_token))
            .send()
    };
    assert_eq!(delete(&b).await.expect("delete").status(), 404);
    assert_eq!(rows(&db, &target).await.len(), 1);
    assert!(delete(&a).await.expect("delete").status().is_success());
    assert!(rows(&db, &target).await.is_empty());
}
on_both_databases!(removing_a_device_is_the_owners_alone);

/// Sending needs a private key and a contact; with either missing the settings
/// card must say push is not set up, not offer a button.
#[tokio::test]
async fn the_vapid_key_is_only_offered_when_alerts_can_be_sent() {
    const PRIVATE: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAE";
    for (private, contact, offered) in [
        (None, None, false),
        (Some(PRIVATE), None, false),
        (None, Some("mailto:test@example.com"), false),
        (Some(PRIVATE), Some("mailto:test@example.com"), true),
    ] {
        let ctx = kyomi_test_harness::setup_auth_context_with(
            "Push Keys",
            "push-keys",
            &format!("{}-{}", private.is_some(), contact.is_some()),
            &|config| {
                config.vapid_private_key = private.map(str::to_string);
                config.vapid_contact = contact.map(str::to_string);
            },
            None,
        )
        .await
        .expect("an in-process server");
        let body: serde_json::Value = reqwest::Client::new()
            .get(format!("{}/api/v1/push/vapid-key", ctx.base_url))
            .header("cookie", format!("access_token={}", ctx.access_token))
            .send()
            .await
            .expect("vapid key")
            .json()
            .await
            .expect("JSON");
        assert_eq!(body["public_key"].is_string(), offered, "{private:?} {contact:?}");
    }
}

/// The browser replaces its own subscription: the new endpoint is saved only
/// in place of one the signed-in person still holds, keeping its name.
async fn a_replaced_subscription_takes_over_only_from_a_held_one(db: DbPool) {
    let a = user(db.clone(), "a").await;
    let b = user(db.clone(), "b").await;
    let a_session = sign_in(&a).await;
    let b_session = sign_in(&b).await;
    assert!(post(&a, "/api/v1/push/subscribe", &cookie(&a, &a_session))
        .json(&json!({
            "endpoint": endpoint("old"), "p256dh": P256DH, "auth": AUTH,
            "device_label": "Firefox on macOS",
        }))
        .send()
        .await
        .expect("subscribe")
        .status()
        .is_success());
    let replace = async |ctx: &AuthContext, browser: &Browser, old: &str, new: &str| {
        post(ctx, "/api/v1/push/subscribe", &cookie(ctx, browser))
            .json(&json!({
                "endpoint": endpoint(new), "p256dh": P256DH, "auth": AUTH,
                "replaces": endpoint(old),
            }))
            .send()
            .await
            .expect("replace")
            .status()
    };

    // Another person, or a device that was removed, gains nothing.
    assert_eq!(replace(&b, &b_session, "old", "stolen").await, 404);
    assert_eq!(replace(&a, &a_session, "removed", "ghost").await, 404);
    assert!(rows(&db, &endpoint("stolen")).await.is_empty());
    assert!(rows(&db, &endpoint("ghost")).await.is_empty());

    assert!(replace(&a, &a_session, "old", "new").await.is_success());
    assert!(rows(&db, &endpoint("old")).await.is_empty());
    assert_eq!(rows(&db, &endpoint("new")).await, vec![a.user_id.clone()]);
    #[derive(sqlx::FromRow)]
    struct Label {
        device_label: Option<String>,
    }
    let label = kyomi_core::db_fetch_one!(
        &db,
        Label,
        "SELECT device_label FROM push_subscriptions WHERE endpoint = $1",
        endpoint("new")
    )
    .expect("label");
    assert_eq!(label.device_label.as_deref(), Some("Firefox on macOS"));
}
on_both_databases!(a_replaced_subscription_takes_over_only_from_a_held_one);
