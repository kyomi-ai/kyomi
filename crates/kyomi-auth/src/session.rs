// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared session creation helper.
//!
//! Every completed sign-in (password, passkey, Google, signup link, accept
//! terms, recovery) goes through `create_sign_in_session`. Re-minting the
//! session of someone already signed in (workspace switch) uses
//! `create_authenticated_session`.
//!
//! Extracts the duplicated session logic from `auth.rs` (refresh_token, switch_workspace).

use axum::http::HeaderMap;
use chrono::{Duration, Utc};
use kyomi_core::enums::WorkspaceRole;
use kyomi_core::models::User;
use kyomi_core::{DbPool, KVPool};

use crate::cookies;
use crate::jwt;
use crate::rate_limiter::LoginAccountLimit;
use crate::token_service::{self, DeviceInfo};
use crate::user_service;

/// Result of creating an authenticated session.
pub struct AuthenticatedSession {
    /// JWT access token
    pub access_token: String,
    /// Opaque refresh token
    pub refresh_token: String,
    /// Set-Cookie headers to include in the response
    pub cookie_headers: HeaderMap,
    /// User data for the response body
    pub user: User,
    /// Workspace context
    pub workspace_id: Option<String>,
    pub workspace_name: Option<String>,
    pub workspace_roles: Vec<WorkspaceRole>,
}

/// Create a full authenticated session for a user.
///
/// 1. Loads workspace context
/// 2. Creates JWT access token with user + workspace claims
/// 3. Creates opaque refresh token and stores in DB
/// 4. Sets HTTPOnly cookies
/// 5. Updates last_login timestamp
pub async fn create_authenticated_session(
    db: &DbPool,
    kv: &KVPool,
    jwt_secret: &str,
    user: &User,
    device_info: &DeviceInfo,
) -> kyomi_core::Result<AuthenticatedSession> {
    let fresh_user = user_service::get_user_by_id(db, &user.user_id).await?
        .ok_or_else(|| kyomi_core::Error::Unauthorized("User not found".into()))?;
    let user = &fresh_user;
    let _ = kv; // Reserved for future use (e.g., session tracking)

    let jwt_config = &kyomi_core::constants::get().jwt;

    // Load workspace context
    let workspace_ctx = user_service::get_user_workspace_context(db, &user.user_id).await?;

    // Build JWT claims
    let mut extra = std::collections::HashMap::new();
    extra.insert("user_id".into(), serde_json::json!(&user.user_id));
    extra.insert("email".into(), serde_json::json!(&user.email));
    extra.insert("name".into(), serde_json::json!(&user.name));
    extra.insert("roles".into(), serde_json::json!(user.roles()));

    let mut workspace_id = None;
    let mut workspace_name = None;
    let mut workspace_roles = vec![];

    if let Some((ws, wu)) = &workspace_ctx {
        extra.insert("workspace_id".into(), serde_json::json!(&ws.workspace_id));
        extra.insert("workspace_name".into(), serde_json::json!(&ws.name));
        extra.insert("workspace_status".into(), serde_json::json!(&ws.status));
        extra.insert("workspace_roles".into(), serde_json::json!(vec![&wu.role]));
        extra.insert("subscription_tier".into(), serde_json::json!(&ws.subscription_tier));

        workspace_id = Some(ws.workspace_id.clone());
        workspace_name = ws.name.clone();
        workspace_roles = vec![wu.role];
    }

    // Create access token
    let access_token = jwt::create_session_access_token_str(
        &user.user_id,
        jwt_secret,
        jwt_config.access_token_expire_minutes,
        extra,
        user.sessions_valid_from,
    )?;

    // Create refresh token with a new family
    let raw_refresh = jwt::create_refresh_token();
    let token_hash = token_service::hash_refresh_token(&raw_refresh);
    let expires_at = Utc::now() + Duration::days(jwt_config.refresh_token_expire_days);
    let family_id = token_service::generate_family_id();
    let issued_at_us = jwt::validate_token(&access_token, jwt_secret)?.claims.session_iat_us
        .ok_or_else(|| kyomi_core::Error::Internal("Missing session issuance claim".into()))?;
    token_service::store_session_refresh_token(
        db, &user.user_id, &token_hash, expires_at, device_info, &family_id, issued_at_us,
    ).await?;

    // Set cookies
    let mut cookie_headers = HeaderMap::new();
    cookies::set_token_cookies(&mut cookie_headers, Some(&access_token), Some(&raw_refresh));

    // Update last_login
    let _ = user_service::update_last_login(db, &user.user_id).await;

    // Fetch fresh user data after update
    let fresh_user = user_service::get_user_by_id(db, &user.user_id)
        .await?
        .unwrap_or_else(|| user.clone());

    Ok(AuthenticatedSession {
        access_token,
        refresh_token: raw_refresh,
        cookie_headers,
        user: fresh_user,
        workspace_id,
        workspace_name,
        workspace_roles,
    })
}

/// Validate session authority at handlers that do not use an auth extractor.
/// These handlers have no existing user lookup; perform one fresh lookup and
/// enforce the same cutoff as the shared middleware.
pub async fn require_current_browser_session(db: &DbPool, claims: &jwt::Claims) -> kyomi_core::Result<()> {
    claims.require_session()?;
    let user = user_service::get_user_by_id(db, &claims.sub).await?
        .ok_or_else(|| kyomi_core::Error::Unauthorized("User not found".into()))?;
    claims.require_current_session(user.sessions_valid_from)
}

/// Create the session of a completed sign-in, by any method, and forget the
/// account's failed password logins.
///
/// Only for a person proving who they are. Re-minting the session of someone
/// already signed in is [`create_authenticated_session`], which leaves the
/// count alone.
pub async fn create_sign_in_session(
    db: &DbPool,
    kv: &KVPool,
    jwt_secret: &str,
    user: &User,
    device_info: &DeviceInfo,
) -> kyomi_core::Result<AuthenticatedSession> {
    let session = create_authenticated_session(db, kv, jwt_secret, user, device_info).await?;
    LoginAccountLimit::new(jwt_secret, &user.email)
        .clear(kv)
        .await?;
    Ok(session)
}

/// Mint a browser access token from the latest user revocation state (also
/// used for WebSocket reconnects, which do not create a refresh-token family).
pub async fn create_user_access_token(
    db: &DbPool,
    user_id: &str,
    secret: &str,
    expires_minutes: i64,
    extra: std::collections::HashMap<String, serde_json::Value>,
) -> kyomi_core::Result<String> {
    let user = user_service::get_user_by_id(db, user_id).await?
        .ok_or_else(|| kyomi_core::Error::Unauthorized("User not found".into()))?;
    jwt::create_session_access_token_str(user_id, secret, expires_minutes, extra, user.sessions_valid_from)
}

/// Switch the user's active workspace and mint a fresh session for it.
///
/// 1. Validates the caller has an ACTIVE membership in the target workspace
///    (rejects with `Forbidden` otherwise).
/// 2. Persists it as `users.last_workspace_id`.
/// 3. Re-mints the session JWT + refresh token + cookies via
///    `create_authenticated_session`, which now resolves the target workspace
///    as the active context.
pub async fn switch_active_workspace(
    db: &DbPool,
    kv: &KVPool,
    jwt_secret: &str,
    user: &User,
    target_workspace_id: &str,
    device_info: &DeviceInfo,
) -> kyomi_core::Result<AuthenticatedSession> {
    // Validate active membership. `get_workspace_user` filters `active = true`,
    // matching what `get_user_workspace_context` treats as a valid last workspace.
    user_service::get_workspace_user(db, target_workspace_id, &user.user_id)
        .await?
        .ok_or_else(|| {
            kyomi_core::Error::Forbidden("You do not have access to this workspace".into())
        })?;

    user_service::update_last_workspace(db, &user.user_id, target_workspace_id).await?;

    create_authenticated_session(db, kv, jwt_secret, user, device_info).await
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::test_pool;

    #[tokio::test]
    async fn switch_active_workspace_rejects_workspace_with_no_active_membership() {
        let pool = test_pool().await;

        // A user who belongs to ws-member but NOT ws-other.
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('user-1', 'user@test.local')")
            .execute(match &pool {
                DbPool::Sqlite(sq) => sq,
                _ => unreachable!(),
            })
            .await
            .expect("insert user");

        sqlx::query("INSERT INTO users (user_id, email) VALUES ('owner-2', 'owner2@test.local')")
            .execute(match &pool {
                DbPool::Sqlite(sq) => sq,
                _ => unreachable!(),
            })
            .await
            .expect("insert other owner");

        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-member', 'Member Workspace', 'user-1')",
        )
        .execute(match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        })
        .await
        .expect("insert ws-member");

        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-other', 'Other Workspace', 'owner-2')",
        )
        .execute(match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        })
        .await
        .expect("insert ws-other");

        sqlx::query(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ('ws-member', 'user-1', 'workspace_admin', 1)",
        )
        .execute(match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        })
        .await
        .expect("insert membership");

        let user = user_service::get_user_by_id(&pool, "user-1")
            .await
            .expect("query user")
            .expect("user exists");

        let kv = kyomi_core::create_kv_store(None)
            .await
            .expect("in-memory kv store");

        let device = DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        };

        let result =
            switch_active_workspace(&pool, &kv, "test-secret", &user, "ws-other", &device).await;

        match result {
            Err(kyomi_core::Error::Forbidden(msg)) => {
                assert!(msg.contains("do not have access"), "message: {msg}");
            }
            Err(other) => panic!("expected Forbidden error, got: {other:?}"),
            Ok(_) => panic!("expected Forbidden error, but switch succeeded"),
        }
    }

    /// KYO-171: accepting a workspace invitation must make the just-joined
    /// workspace immediately switchable-into, and switching into it must
    /// persist as the user's active workspace.
    ///
    /// Uses the real `accept_invitation_for_user` service path (not a
    /// simulated membership insert) — the sqlite `workspace_invitations`
    /// schema's NOT NULL columns (invitation_id, workspace_id, email,
    /// invited_by_user_id, expires_at) all have straightforward test values,
    /// so there was no need to fall back to directly inserting the
    /// membership via `create_workspace_user`.
    #[tokio::test]
    async fn accept_then_switch_drops_user_into_joined_workspace() {
        let pool = test_pool().await;
        let sq = match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        };

        // user-1 already belongs to ws-home (their current active workspace).
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('user-1', 'user@test.local')")
            .execute(sq)
            .await
            .expect("insert user-1");
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('owner-2', 'owner2@test.local')")
            .execute(sq)
            .await
            .expect("insert owner-2");

        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-home', 'Home Workspace', 'user-1')",
        )
        .execute(sq)
        .await
        .expect("insert ws-home");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-joined', 'Joined Workspace', 'owner-2')",
        )
        .execute(sq)
        .await
        .expect("insert ws-joined");

        sqlx::query(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ('ws-home', 'user-1', 'workspace_admin', 1)",
        )
        .execute(sq)
        .await
        .expect("insert ws-home membership");

        sqlx::query("UPDATE users SET last_workspace_id = 'ws-home' WHERE user_id = 'user-1'")
            .execute(sq)
            .await
            .expect("set last_workspace_id");

        // Pending invitation for user-1 into ws-joined.
        sqlx::query(
            "INSERT INTO workspace_invitations \
             (invitation_id, workspace_id, email, role, invited_by_user_id, status, expires_at) \
             VALUES ('inv-1', 'ws-joined', 'user@test.local', 'workspace_user', 'owner-2', \
             'pending', datetime('now', '+1 day'))",
        )
        .execute(sq)
        .await
        .expect("insert invitation");

        // Accept — mirrors what accept_invitation (the server fn) calls before
        // performing the KYO-171 switch.
        crate::workspace_service::accept_invitation_for_user(&pool, "inv-1", "user-1", None)
            .await
            .expect("accept invitation");

        let user = user_service::get_user_by_id(&pool, "user-1")
            .await
            .expect("query user")
            .expect("user exists");

        let kv = kyomi_core::create_kv_store(None)
            .await
            .expect("in-memory kv store");

        let device = DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        };

        let sess = switch_active_workspace(&pool, &kv, "test-secret", &user, "ws-joined", &device)
            .await
            .expect("switch into just-joined workspace should succeed");

        assert_eq!(sess.workspace_id, Some("ws-joined".to_string()));

        let updated_user = user_service::get_user_by_id(&pool, "user-1")
            .await
            .expect("query user")
            .expect("user exists");
        assert_eq!(updated_user.last_workspace_id, Some("ws-joined".to_string()));
    }

    /// KYO-171 follow-up: `workspace_service::accept_invitation_and_switch`
    /// is the single service-layer call the `accept_invitation` server fn now
    /// makes to fold accept-then-switch into one orchestration (extracted to
    /// satisfy `check-server-fns.sh` Rule B — see KYO-143 precedent). This
    /// test exercises that fn end to end, mirroring
    /// `accept_then_switch_drops_user_into_joined_workspace` above but through
    /// the new entry point instead of calling `accept_invitation_for_user` +
    /// `switch_active_workspace` separately.
    #[tokio::test]
    async fn accept_invitation_and_switch_drops_user_into_joined_workspace() {
        let pool = test_pool().await;
        let sq = match &pool {
            DbPool::Sqlite(sq) => sq,
            _ => unreachable!(),
        };

        // user-1 already belongs to ws-home (their current active workspace).
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('user-1', 'user@test.local')")
            .execute(sq)
            .await
            .expect("insert user-1");
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('owner-2', 'owner2@test.local')")
            .execute(sq)
            .await
            .expect("insert owner-2");

        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-home', 'Home Workspace', 'user-1')",
        )
        .execute(sq)
        .await
        .expect("insert ws-home");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-joined', 'Joined Workspace', 'owner-2')",
        )
        .execute(sq)
        .await
        .expect("insert ws-joined");

        sqlx::query(
            "INSERT INTO workspace_users (workspace_id, user_id, role, active) \
             VALUES ('ws-home', 'user-1', 'workspace_admin', 1)",
        )
        .execute(sq)
        .await
        .expect("insert ws-home membership");

        sqlx::query("UPDATE users SET last_workspace_id = 'ws-home' WHERE user_id = 'user-1'")
            .execute(sq)
            .await
            .expect("set last_workspace_id");

        // Pending invitation for user-1 into ws-joined.
        sqlx::query(
            "INSERT INTO workspace_invitations \
             (invitation_id, workspace_id, email, role, invited_by_user_id, status, expires_at) \
             VALUES ('inv-2', 'ws-joined', 'user@test.local', 'workspace_user', 'owner-2', \
             'pending', datetime('now', '+1 day'))",
        )
        .execute(sq)
        .await
        .expect("insert invitation");

        let kv = kyomi_core::create_kv_store(None)
            .await
            .expect("in-memory kv store");

        let device = DeviceInfo {
            user_agent: None,
            ip_address: None,
            country_code: None,
            oauth_client_id: None,
        };

        let accept_ctx = crate::workspace_service::AcceptInvitationCtx {
            db: &pool,
            kv: &kv,
            jwt_secret: "test-secret",
            config: None,
        };
        let sess = crate::workspace_service::accept_invitation_and_switch(
            &accept_ctx,
            "inv-2",
            "user-1",
            "ws-joined",
            &device,
        )
        .await
        .expect("accept-and-switch should succeed")
        .expect("switch should succeed and return a session");

        assert_eq!(sess.workspace_id, Some("ws-joined".to_string()));

        let updated_user = user_service::get_user_by_id(&pool, "user-1")
            .await
            .expect("query user")
            .expect("user exists");
        assert_eq!(updated_user.last_workspace_id, Some("ws-joined".to_string()));
    }
}
