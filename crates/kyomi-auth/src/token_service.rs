// SPDX-License-Identifier: AGPL-3.0-or-later

//! Token service — refresh token and verification token operations.
//!
//! Refresh tokens: stored as SHA-256 hash of opaque `rt_<base64url>` value.
//! Verification tokens: stored as bcrypt hash.
//!
//! ## Token Rotation
//!
//! Each login creates a "token family" (shared `family_id`). On refresh,
//! the old token is marked as replaced (`replaced_at = NOW()`) and a new
//! token is created in the same family. A 30-second grace period allows
//! multi-tab race conditions. If an old token is used after the grace
//! period, the entire family is revoked (theft detection).

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use kyomi_core::models::VerificationToken;
use kyomi_core::sql_compat;
use kyomi_core::DbPool;
use rand::Rng;
use sha2::{Digest, Sha256};

/// Device info extracted from the HTTP request.
#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub country_code: Option<String>,
    pub oauth_client_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Refresh token verification result
// ---------------------------------------------------------------------------

/// Result of verifying a refresh token, accounting for rotation state.
#[derive(Debug)]
pub enum RefreshTokenVerifyResult {
    /// Token is valid and current (not replaced). Caller should rotate it.
    Valid(RefreshTokenUserData),
    /// Token was replaced but is within the grace period. Caller should
    /// rotate again so each tab gets a fresh token in its cookie.
    GracePeriod(RefreshTokenUserData),
    /// Token was replaced AND used after the grace period expired.
    /// This indicates theft — the entire family has been revoked.
    TheftDetected {
        family_id: String,
        user_id: String,
    },
    /// Token not found, expired, or revoked.
    Invalid,
}

// ---------------------------------------------------------------------------
// Refresh token operations
// ---------------------------------------------------------------------------

/// Hash a raw refresh token using SHA-256 for storage/lookup.
pub fn hash_refresh_token(raw_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw_token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Generate a new family_id for a login session.
pub fn generate_family_id() -> String {
    let random_bytes: [u8; 16] = rand::rng().random();
    format!("fam_{}", URL_SAFE_NO_PAD.encode(random_bytes))
}

/// Store a new refresh token in the database.
///
/// Returns the token_id (format: `"rt_{token_urlsafe(16)}"`).
pub async fn store_refresh_token(
    pool: &DbPool,
    user_id: &str,
    token_hash: &str,
    expires_at: DateTime<Utc>,
    device_info: &DeviceInfo,
    family_id: &str,
) -> kyomi_core::Result<String> {
    let random_bytes: [u8; 16] = rand::rng().random();
    let token_id = format!("rt_{}", URL_SAFE_NO_PAD.encode(random_bytes));

    kyomi_core::db_execute!(
        pool,
        "INSERT INTO refresh_tokens \
         (token_id, user_id, token_hash, expires_at, user_agent, ip_address, country_code, family_id, oauth_client_id) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        &token_id, user_id, token_hash, &expires_at,
        &device_info.user_agent, &device_info.ip_address,
        &device_info.country_code, family_id, &device_info.oauth_client_id
    )?;

    Ok(token_id)
}

// SQLite stores both RFC3339 (Chrono binds) and SQL timestamp text. Compare
// parsed instants at SQLite millisecond precision, rather than their separators.
pub(crate) fn unexpired_token_sql(is_pg: bool, column: &str) -> String {
    if is_pg {
        format!("{column} > NOW()")
    } else {
        format!("julianday({column}) > julianday('now')")
    }
}

/// The sign-in session (token family) `raw_token` belongs to, if it is
/// `user_id`'s. Says nothing about whether the session is still live.
pub async fn session_family_id(
    pool: &DbPool,
    user_id: &str,
    raw_token: &str,
) -> kyomi_core::Result<Option<String>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        family_id: String,
    }
    let hash = hash_refresh_token(raw_token);
    let row = kyomi_core::db_fetch_optional!(
        pool,
        Row,
        "SELECT family_id FROM refresh_tokens WHERE token_hash = $1 AND user_id = $2",
        &hash,
        user_id
    )?;
    Ok(row.map(|r| r.family_id))
}

/// Verify a raw refresh token, handling rotation grace period and theft detection.
pub async fn verify_refresh_token(
    pool: &DbPool,
    raw_token: &str,
) -> kyomi_core::Result<RefreshTokenVerifyResult> {
    let token_hash = hash_refresh_token(raw_token);
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let unexpired = unexpired_token_sql(is_pg, "rt.expires_at");

    // Fetch the token + user data in one query (include replaced_at and family_id)
    let sql = format!(
        "SELECT rt.token_id, rt.user_id, rt.family_id, rt.replaced_at, rt.oauth_client_id, \
                u.email, u.name, u.extra_metadata, u.active as user_active \
         FROM refresh_tokens rt \
         JOIN users u ON u.user_id = rt.user_id \
         WHERE rt.token_hash = $1 \
           AND rt.is_active = {bt} \
           AND {unexpired}"
    );
    let row = kyomi_core::db_fetch_optional!(
        pool, RefreshTokenWithUser, sqlx::AssertSqlSafe(sql), &token_hash
    )?;

    let Some(row) = row else {
        return Ok(RefreshTokenVerifyResult::Invalid);
    };

    if !row.user_active {
        return Ok(RefreshTokenVerifyResult::Invalid);
    }

    // Extract roles from extra_metadata
    let roles = row.extra_metadata
        .as_ref()
        .and_then(|m| m.get("roles"))
        .and_then(|r| serde_json::from_value::<Vec<String>>(r.clone()).ok())
        .unwrap_or_else(|| vec!["user".to_string()]);

    let user_data = RefreshTokenUserData {
        user_id: row.user_id.clone(),
        email: row.email,
        name: row.name,
        roles,
        token_id: row.token_id,
        family_id: row.family_id.clone(),
        oauth_client_id: row.oauth_client_id,
    };

    // Check if this token has been replaced (rotated)
    if let Some(replaced_at) = row.replaced_at {
        let grace_seconds = kyomi_core::constants::get().jwt.refresh_token_grace_period_seconds;
        let grace_deadline = replaced_at + Duration::seconds(grace_seconds);

        if Utc::now() <= grace_deadline {
            // Within grace period — allow but don't rotate again
            // Update last_used
            let update_sql = format!(
                "UPDATE refresh_tokens SET last_used = {now} WHERE token_id = $1"
            );
            kyomi_core::db_execute!(pool, sqlx::AssertSqlSafe(update_sql), &user_data.token_id)?;

            return Ok(RefreshTokenVerifyResult::GracePeriod(user_data));
        } else {
            // Past grace period — theft detected! Revoke entire family.
            tracing::warn!(
                family_id = %row.family_id,
                user_id = %row.user_id,
                token_id = %user_data.token_id,
                "refresh token reuse after grace period — revoking token family (theft detection)"
            );
            revoke_token_family(pool, &row.family_id).await?;
            return Ok(RefreshTokenVerifyResult::TheftDetected {
                family_id: row.family_id,
                user_id: row.user_id,
            });
        }
    }

    // Token is current (not replaced) — update last_used
    let update_sql = format!(
        "UPDATE refresh_tokens SET last_used = {now} WHERE token_id = $1"
    );
    kyomi_core::db_execute!(pool, sqlx::AssertSqlSafe(update_sql), &user_data.token_id)?;

    Ok(RefreshTokenVerifyResult::Valid(user_data))
}

/// Persist a successful MCP refresh without rotating its opaque token.
///
/// The guarded update serializes with revocation and keeps the later expiry
/// when concurrent requests finish out of order. Replaced tokens remain usable
/// only within their original grace period; neither deadline is extended.
/// Returns false if the grant stopped being usable after verification.
pub async fn renew_oauth_refresh_token(
    pool: &DbPool,
    token_id: &str,
    oauth_client_id: &str,
    expires_at: DateTime<Utc>,
) -> kyomi_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let grace_seconds = kyomi_core::constants::get().jwt.refresh_token_grace_period_seconds;
    // SQLite stores both RFC3339 timestamps (chrono binds) and SQL datetime
    // strings. Compare instants, not their different textual representations.
    let (later, unexpired, within_grace) = if is_pg {
        (
            "expires_at < $3".to_string(),
            "expires_at > clock_timestamp()".to_string(),
            format!("replaced_at + INTERVAL '{grace_seconds} seconds' >= clock_timestamp()"),
        )
    } else {
        (
            "julianday(expires_at) < julianday($3)".to_string(),
            "julianday(expires_at) > julianday('now')".to_string(),
            format!("julianday(replaced_at) + {grace_seconds} / 86400.0 >= julianday('now')"),
        )
    };
    let sql = format!(
        "UPDATE refresh_tokens \
         SET expires_at = CASE WHEN replaced_at IS NULL AND {later} THEN $3 ELSE expires_at END \
         WHERE token_id = $1 AND oauth_client_id = $2 \
           AND is_active = {bt} AND revoked_at IS NULL AND {unexpired} \
           AND (replaced_at IS NULL OR {within_grace}) \
           AND EXISTS (SELECT 1 FROM users u WHERE u.user_id = refresh_tokens.user_id AND u.active = {bt})"
    );
    let result = kyomi_core::db_execute!(pool, sqlx::AssertSqlSafe(sql), token_id, oauth_client_id, &expires_at)?;
    Ok(result.rows_affected() > 0)
}

/// Rotate a refresh token: mark the old one as replaced, create a new one in the same family.
///
/// Returns the new token_id.
pub async fn rotate_refresh_token(
    pool: &DbPool,
    old_token_id: &str,
    user_id: &str,
    family_id: &str,
    new_token_hash: &str,
    expires_at: DateTime<Utc>,
    device_info: &DeviceInfo,
) -> kyomi_core::Result<String> {
    let random_bytes: [u8; 16] = rand::rng().random();
    let new_token_id = format!("rt_{}", URL_SAFE_NO_PAD.encode(random_bytes));
    // Lock order is always user then tokens, shared with all-session revocation.
    // SQLite's first write obtains the database write lock; Postgres locks this row.
    macro_rules! rotate {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            sqlx::query("UPDATE users SET sessions_valid_from = sessions_valid_from WHERE user_id = $1")
                .bind(user_id).execute(&mut *tx).await?;
            let now = sql_compat::now(pool.is_postgres());
            let bt = sql_compat::bool_true(pool.is_postgres());
            let unexpired = unexpired_token_sql(pool.is_postgres(), "expires_at");
            let sql = format!("UPDATE refresh_tokens SET replaced_at = {now} WHERE token_id = $1 AND user_id = $2 AND family_id = $3 AND is_active = {bt} AND {unexpired}");
            let replaced = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(old_token_id).bind(user_id).bind(family_id)
                .execute(&mut *tx).await?;
            if replaced.rows_affected() == 0 {
                return Err(kyomi_core::Error::Unauthorized("Refresh token has been revoked".into()));
            }
            sqlx::query("INSERT INTO refresh_tokens (token_id, user_id, token_hash, expires_at, user_agent, ip_address, country_code, family_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
                .bind(&new_token_id).bind(user_id).bind(new_token_hash).bind(expires_at)
                .bind(&device_info.user_agent).bind(&device_info.ip_address)
                .bind(&device_info.country_code).bind(family_id).execute(&mut *tx).await?;
            tx.commit().await?;
        }};
    }
    match pool {
        DbPool::Postgres(pg) => rotate!(pg),
        DbPool::Sqlite(sq) => rotate!(sq),
    }
    Ok(new_token_id)
}

/// Revoke all tokens in a family (theft detection or logout).
///
/// The session's push subscriptions go in the same transaction, under the
/// user-row lock [`crate::push_service::save_subscription`] also takes.
pub async fn revoke_token_family(
    pool: &DbPool,
    family_id: &str,
) -> kyomi_core::Result<u64> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE family_id = $1 AND is_active = {bt}"
    );
    macro_rules! revoke {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            sqlx::query(
                "UPDATE users SET sessions_valid_from = sessions_valid_from \
                 WHERE user_id IN (SELECT user_id FROM refresh_tokens WHERE family_id = $1)",
            )
            .bind(family_id)
            .execute(&mut *tx)
            .await?;
            let count = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(family_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
            sqlx::query("DELETE FROM push_subscriptions WHERE session_family_id = $1")
                .bind(family_id)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            count
        }};
    }
    Ok(match pool {
        DbPool::Postgres(pg) => revoke!(pg),
        DbPool::Sqlite(sq) => revoke!(sq),
    })
}

/// Revoke a specific refresh token.
pub async fn revoke_refresh_token(
    pool: &DbPool,
    token_id: &str,
) -> kyomi_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE token_id = $1"
    );
    let result = kyomi_core::db_execute!(pool, sqlx::AssertSqlSafe(sql), token_id)?;
    Ok(result.rows_affected() > 0)
}

/// Revoke a specific refresh token owned by a user — revokes the entire family.
///
/// Looks up the token's family_id, then revokes all tokens in that family.
pub async fn revoke_user_refresh_token(
    pool: &DbPool,
    user_id: &str,
    token_id: &str,
) -> kyomi_core::Result<bool> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "SELECT family_id FROM refresh_tokens \
         WHERE token_id = $1 AND user_id = $2 AND is_active = {bt}"
    );

    // Use a helper struct for the scalar-like query
    #[derive(sqlx::FromRow)]
    struct FamilyIdRow {
        family_id: String,
    }

    let row = kyomi_core::db_fetch_optional!(pool, FamilyIdRow, sqlx::AssertSqlSafe(sql), token_id, user_id)?;

    let Some(row) = row else {
        return Ok(false);
    };

    // Revoke the entire family
    let count = revoke_token_family(pool, &row.family_id).await?;
    Ok(count > 0)
}

/// Persist a browser login's refresh token only if its signed access issuance
/// still follows the current cutoff. Serializes with revocation so a pre-event
/// mint cannot insert a surviving refresh token after the event commits.
pub async fn store_session_refresh_token(
    pool: &DbPool,
    user_id: &str,
    token_hash: &str,
    expires_at: DateTime<Utc>,
    device_info: &DeviceInfo,
    family_id: &str,
    issued_at_us: i64,
) -> kyomi_core::Result<String> {
    let random_bytes: [u8; 16] = rand::rng().random();
    let token_id = format!("rt_{}", URL_SAFE_NO_PAD.encode(random_bytes));
    macro_rules! store {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            let cutoff: Option<i64> = sqlx::query_scalar("UPDATE users SET sessions_valid_from = sessions_valid_from WHERE user_id = $1 RETURNING sessions_valid_from")
                .bind(user_id).fetch_one(&mut *tx).await?;
            if cutoff.is_some_and(|cutoff| issued_at_us <= cutoff) {
                return Err(kyomi_core::Error::Unauthorized("Session revoked during login".into()));
            }
            sqlx::query("INSERT INTO refresh_tokens (token_id, user_id, token_hash, expires_at, user_agent, ip_address, country_code, family_id) VALUES ($1, $2, $3, $4, $5, $6, $7, $8)")
                .bind(&token_id).bind(user_id).bind(token_hash).bind(expires_at)
                .bind(&device_info.user_agent).bind(&device_info.ip_address)
                .bind(&device_info.country_code).bind(family_id).execute(&mut *tx).await?;
            tx.commit().await?;
        }};
    }
    match pool {
        DbPool::Postgres(pg) => store!(pg),
        DbPool::Sqlite(sq) => store!(sq),
    }
    Ok(token_id)
}

/// Immediately revoke browser access sessions and all user refresh tokens.
/// Both writes commit together even with no refresh tokens. The cutoff advances
/// strictly under concurrent/repeated events, including wall-clock rollback.
pub async fn revoke_all_user_sessions(pool: &DbPool, user_id: &str) -> kyomi_core::Result<u64> {
    macro_rules! revoke {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            // Sample issuance cutoff only after acquiring the serialization lock.
            // A queued event must include sessions minted while it was waiting.
            sqlx::query("UPDATE users SET sessions_valid_from = sessions_valid_from WHERE user_id = $1")
                .bind(user_id).execute(&mut *tx).await?;
            let candidate = Utc::now().timestamp_micros();
            let advanced = sqlx::query("UPDATE users SET sessions_valid_from = CASE WHEN sessions_valid_from >= $1 THEN sessions_valid_from + 1 ELSE $1 END WHERE user_id = $2")
                .bind(candidate).bind(user_id).execute(&mut *tx).await?;
            if advanced.rows_affected() == 0 {
                return Err(kyomi_core::Error::Unauthorized("User not found".into()));
            }
            let now = sql_compat::now(pool.is_postgres());
            let bf = sql_compat::bool_false(pool.is_postgres());
            let bt = sql_compat::bool_true(pool.is_postgres());
            let sql = format!("UPDATE refresh_tokens SET is_active = {bf}, revoked_at = {now} WHERE user_id = $1 AND is_active = {bt}");
            let count = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(user_id).execute(&mut *tx).await?.rows_affected();
            sqlx::query("DELETE FROM push_subscriptions WHERE user_id = $1")
                .bind(user_id).execute(&mut *tx).await?;
            tx.commit().await?;
            count
        }};
    }
    Ok(match pool {
        DbPool::Postgres(pg) => revoke!(pg),
        DbPool::Sqlite(sq) => revoke!(sq),
    })
}

/// Revoke ALL refresh tokens for a user, and with them their notifications.
/// Returns count of revoked tokens.
pub async fn revoke_all_user_refresh_tokens(
    pool: &DbPool,
    user_id: &str,
) -> kyomi_core::Result<u64> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);
    let sql = format!(
        "UPDATE refresh_tokens \
         SET is_active = {bf}, revoked_at = {now} \
         WHERE user_id = $1 AND is_active = {bt}"
    );
    macro_rules! revoke {
        ($pool:expr) => {{
            let mut tx = $pool.begin().await?;
            sqlx::query("UPDATE users SET sessions_valid_from = sessions_valid_from WHERE user_id = $1")
                .bind(user_id).execute(&mut *tx).await?;
            let count = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(user_id).execute(&mut *tx).await?.rows_affected();
            sqlx::query("DELETE FROM push_subscriptions WHERE user_id = $1")
                .bind(user_id).execute(&mut *tx).await?;
            tx.commit().await?;
            count
        }};
    }
    Ok(match pool {
        DbPool::Postgres(pg) => revoke!(pg),
        DbPool::Sqlite(sq) => revoke!(sq),
    })
}

/// Get all active sessions (refresh tokens) for a user.
///
/// Only returns the *current* token per family (where `replaced_at IS NULL`),
/// so rotated-away tokens don't clutter the session list.
///
/// Postgres uses `DISTINCT ON`; SQLite uses a subquery with GROUP BY.
pub async fn get_user_sessions(
    pool: &DbPool,
    user_id: &str,
) -> kyomi_core::Result<Vec<SessionInfo>> {
    let is_pg = pool.is_postgres();
    let bt = sql_compat::bool_true(is_pg);

    let unexpired = unexpired_token_sql(is_pg, "rt.expires_at");

    let sql = if is_pg {
        format!(
            "SELECT s.token_id, s.token_hash, s.family_id, s.created_at, s.last_used, \
                    s.expires_at, s.user_agent, s.ip_address, s.country_code, \
                    s.oauth_client_name \
             FROM ( \
                 SELECT DISTINCT ON (rt.family_id) \
                        rt.token_id, rt.token_hash, rt.family_id, rt.created_at, rt.last_used, \
                        rt.expires_at, rt.user_agent, rt.ip_address, rt.country_code, \
                        oc.name AS oauth_client_name \
                 FROM refresh_tokens rt \
                 LEFT JOIN oauth_clients oc ON rt.oauth_client_id = oc.client_id \
                 WHERE rt.user_id = $1 AND rt.is_active = {bt} AND {unexpired} \
                       AND rt.replaced_at IS NULL \
                 ORDER BY rt.family_id, rt.created_at DESC \
             ) s \
             ORDER BY s.last_used DESC NULLS LAST"
        )
    } else {
        // SQLite: replaced_at IS NULL already gives us one token per family
        // (the current non-replaced token). No DISTINCT ON needed.
        format!(
            "SELECT rt.token_id, rt.token_hash, rt.family_id, rt.created_at, rt.last_used, \
                    rt.expires_at, rt.user_agent, rt.ip_address, rt.country_code, \
                    oc.name AS oauth_client_name \
             FROM refresh_tokens rt \
             LEFT JOIN oauth_clients oc ON rt.oauth_client_id = oc.client_id \
             WHERE rt.user_id = $1 AND rt.is_active = {bt} AND {unexpired} \
                   AND rt.replaced_at IS NULL \
             ORDER BY COALESCE(rt.last_used, '1970-01-01') DESC"
        )
    };

    let sessions = kyomi_core::db_fetch_all!(pool, SessionInfo, sqlx::AssertSqlSafe(sql), user_id)?;
    Ok(sessions)
}

// ---------------------------------------------------------------------------
// Verification token operations
// ---------------------------------------------------------------------------

/// Create a new email verification token.
///
/// Returns the raw (unhashed) token value for inclusion in the verification link.
///
/// `expire_hours` overrides the default from constants.toml — used for short-lived
/// recovery tokens (15 min = 0.25 hours). Pass `None` for the default.
pub async fn create_verification_token(
    pool: &DbPool,
    email: &str,
    token_type: &str,
) -> kyomi_core::Result<String> {
    create_verification_token_with_expiry(pool, email, token_type, None).await
}

/// Create a verification token with custom expiry (in hours).
pub async fn create_verification_token_with_expiry(
    pool: &DbPool,
    email: &str,
    token_type: &str,
    expire_hours: Option<f64>,
) -> kyomi_core::Result<String> {
    let random_bytes: [u8; 32] = rand::rng().random();
    let raw_token = URL_SAFE_NO_PAD.encode(random_bytes);

    // Hash with bcrypt (verification tokens are low-entropy, need slow hash)
    let token_hash = bcrypt::hash(&raw_token, bcrypt::DEFAULT_COST)
        .map_err(|e| kyomi_core::Error::Internal(format!("bcrypt hash failed: {e}")))?;

    let id_bytes: [u8; 16] = rand::rng().random();
    let token_id = format!("vt_{}", URL_SAFE_NO_PAD.encode(id_bytes));

    let default_hours = kyomi_core::constants::get().jwt.email_verification_expire_hours as f64;
    let hours = expire_hours.unwrap_or(default_hours);
    let expires_at = Utc::now() + Duration::seconds((hours * 3600.0) as i64);

    kyomi_core::db_execute!(
        pool,
        "INSERT INTO verification_tokens \
         (token_id, email, token_hash, token_type, expires_at) \
         VALUES ($1, $2, $3, $4, $5)",
        &token_id, email, &token_hash, token_type, &expires_at
    )?;

    Ok(raw_token)
}

/// Verify an email verification token.
///
/// Checks all unused, unexpired tokens of the given type and compares with bcrypt.
/// If valid, marks the token as used and returns the associated email.
pub async fn verify_verification_token(
    pool: &DbPool,
    raw_token: &str,
    token_type: &str,
) -> kyomi_core::Result<Option<String>> {
    let is_pg = pool.is_postgres();
    let now = sql_compat::now(is_pg);
    let bf = sql_compat::bool_false(is_pg);
    let bt = sql_compat::bool_true(is_pg);

    let unexpired = unexpired_token_sql(is_pg, "expires_at");
    let fetch_sql = format!(
        "SELECT * FROM verification_tokens \
         WHERE token_type = $1 AND used = {bf} AND {unexpired}"
    );
    let tokens = kyomi_core::db_fetch_all!(pool, VerificationToken, sqlx::AssertSqlSafe(fetch_sql), token_type)?;

    for db_token in tokens {
        let is_match = bcrypt::verify(raw_token, &db_token.token_hash)
            .unwrap_or(false);

        if is_match {
            // Mark as used
            let update_sql = format!(
                "UPDATE verification_tokens \
                 SET used = {bt}, used_at = {now} \
                 WHERE token_id = $1"
            );
            kyomi_core::db_execute!(pool, sqlx::AssertSqlSafe(update_sql), &db_token.token_id)?;

            return Ok(Some(db_token.email));
        }
    }

    Ok(None)
}

// ---------------------------------------------------------------------------
// Helper types
// ---------------------------------------------------------------------------

/// User data returned by refresh token verification.
#[derive(Debug, Clone)]
pub struct RefreshTokenUserData {
    pub user_id: String,
    pub email: String,
    pub name: Option<String>,
    pub roles: Vec<String>,
    pub token_id: String,
    pub family_id: String,
    /// OAuth client this refresh token was issued to; absent for browser sessions.
    pub oauth_client_id: Option<String>,
}

/// Internal query result for refresh token + user join.
#[derive(Debug, sqlx::FromRow)]
struct RefreshTokenWithUser {
    token_id: String,
    user_id: String,
    family_id: String,
    replaced_at: Option<DateTime<Utc>>,
    oauth_client_id: Option<String>,
    email: String,
    name: Option<String>,
    extra_metadata: Option<serde_json::Value>,
    user_active: bool,
}

/// Session info returned to the frontend.
#[derive(Debug, Clone, sqlx::FromRow, serde::Serialize)]
pub struct SessionInfo {
    pub token_id: String,
    /// Used internally for `is_current` comparison — never serialized.
    #[serde(skip)]
    pub token_hash: String,
    /// Family ID for this session — used for current-session comparison.
    #[serde(skip)]
    pub family_id: String,
    pub created_at: DateTime<Utc>,
    pub last_used: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub user_agent: Option<String>,
    pub ip_address: Option<String>,
    pub country_code: Option<String>,
    pub oauth_client_name: Option<String>,
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use crate::test_support::{seed_user, sqlite_pool, test_pool};

    async fn chronological_expiry_regression(db: DbPool) {
        let _ = kyomi_core::constants::load_with_fallback();
        let user = crate::user_service::create_user(
            &db,
            &format!("{}@test.local", generate_family_id()),
            None,
            true,
        )
        .await
        .unwrap();
        let device = test_device_info();
        // The live-path expired fixture shares today's date with the database clock.
        let now = Utc::now();
        let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
        let cases = [
            (midnight, false),
            (now - Duration::days(1), false),
            (now + Duration::days(1), true),
            (now + Duration::hours(1), true),
        ];
        let mut expected_sessions = 0;
        for (index, (expiry, valid)) in cases.into_iter().enumerate() {
            for sql_format in [false, true] {
                let raw = format!("rt_{}_{}_{}", user.user_id, index, sql_format);
                let family = generate_family_id();
                let id = store_refresh_token(
                    &db,
                    &user.user_id,
                    &hash_refresh_token(&raw),
                    expiry,
                    &device,
                    &family,
                )
                .await
                .unwrap();
                if let DbPool::Sqlite(sq) = &db {
                    let text = if sql_format {
                        expiry.format("%Y-%m-%d %H:%M:%S%.3f").to_string()
                    } else {
                        expiry.to_rfc3339()
                    };
                    sqlx::query("UPDATE refresh_tokens SET expires_at = $1 WHERE token_id = $2")
                        .bind(text)
                        .bind(&id)
                        .execute(sq)
                        .await
                        .unwrap();
                }
                assert_eq!(
                    matches!(
                        verify_refresh_token(&db, &raw).await.unwrap(),
                        RefreshTokenVerifyResult::Valid(_)
                    ),
                    valid,
                    "case {index}, SQL format {sql_format}"
                );
                let listed = get_user_sessions(&db, &user.user_id).await.unwrap();
                expected_sessions += usize::from(valid);
                assert_eq!(
                    listed.len(),
                    expected_sessions,
                    "only unexpired current families are listed"
                );
                assert_eq!(listed.iter().any(|row| row.token_id == id), valid);
                let rotated = rotate_refresh_token(
                    &db,
                    &id,
                    &user.user_id,
                    &family,
                    &format!("new-{raw}"),
                    now + Duration::days(7),
                    &device,
                )
                .await;
                if valid {
                    assert!(rotated.is_ok());
                } else {
                    assert!(matches!(rotated, Err(kyomi_core::Error::Unauthorized(_))));
                }
            }
        }
        // Expiry wins over theft detection: an expired replaced token must
        // not revoke a still-valid sibling in its family.
        let family = generate_family_id();
        let expired_raw = format!("rt_expired_replaced_{}", user.user_id);
        let expired_id = store_refresh_token(
            &db,
            &user.user_id,
            &hash_refresh_token(&expired_raw),
            midnight,
            &device,
            &family,
        )
        .await
        .unwrap();
        let sibling_raw = format!("rt_live_sibling_{}", user.user_id);
        store_refresh_token(
            &db,
            &user.user_id,
            &hash_refresh_token(&sibling_raw),
            now + Duration::days(1),
            &device,
            &family,
        )
        .await
        .unwrap();
        let replaced_at = now - Duration::hours(1);
        kyomi_core::db_execute!(
            &db,
            "UPDATE refresh_tokens SET replaced_at = $1 WHERE token_id = $2",
            &replaced_at,
            &expired_id
        )
        .unwrap();
        assert!(matches!(
            verify_refresh_token(&db, &expired_raw).await.unwrap(),
            RefreshTokenVerifyResult::Invalid
        ));
        assert!(matches!(
            verify_refresh_token(&db, &sibling_raw).await.unwrap(),
            RefreshTokenVerifyResult::Valid(_)
        ));
        // Persist the database's exact current boundary. Equality is expired;
        // conversion to RFC3339 must not turn that instant into a future value.
        let raw = format!("rt_boundary_{}", user.user_id);
        let family = generate_family_id();
        let id = store_refresh_token(
            &db,
            &user.user_id,
            &hash_refresh_token(&raw),
            now + Duration::days(1),
            &device,
            &family,
        )
        .await
        .unwrap();
        let boundary = if db.is_postgres() {
            "NOW()"
        } else {
            "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')"
        };
        let sql = format!("UPDATE refresh_tokens SET expires_at = {boundary} WHERE token_id = $1");
        kyomi_core::db_execute!(&db, sqlx::AssertSqlSafe(sql), &id).unwrap();
        assert!(matches!(
            verify_refresh_token(&db, &raw).await.unwrap(),
            RefreshTokenVerifyResult::Invalid
        ));
        assert!(
            !get_user_sessions(&db, &user.user_id)
                .await
                .unwrap()
                .iter()
                .any(|row| row.token_id == id)
        );
        assert!(matches!(
            rotate_refresh_token(
                &db,
                &id,
                &user.user_id,
                &family,
                "boundary-replacement",
                now + Duration::days(7),
                &device
            )
            .await,
            Err(kyomi_core::Error::Unauthorized(_))
        ));
        kyomi_core::db_execute!(
            &db,
            "DELETE FROM refresh_tokens WHERE user_id = $1",
            &user.user_id
        )
        .unwrap();
        kyomi_core::db_execute!(&db, "DELETE FROM users WHERE user_id = $1", &user.user_id)
            .unwrap();
    }

    async fn chronological_verification_expiry_regression(db: DbPool) {
        let _ = kyomi_core::constants::load_with_fallback();
        let email = format!("{}@test.local", generate_family_id());
        let raw = create_verification_token_with_expiry(&db, &email, "email", Some(1.0))
            .await
            .unwrap();
        let expiry = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        kyomi_core::db_execute!(
            &db,
            "UPDATE verification_tokens SET expires_at = $1 WHERE email = $2",
            &expiry,
            &email
        )
        .unwrap();
        assert_eq!(
            verify_verification_token(&db, &raw, "email").await.unwrap(),
            None
        );
        let future = Utc::now() + Duration::days(1);
        kyomi_core::db_execute!(
            &db,
            "UPDATE verification_tokens SET expires_at = $1 WHERE email = $2",
            &future,
            &email
        )
        .unwrap();
        assert_eq!(
            verify_verification_token(&db, &raw, "email").await.unwrap(),
            Some(email.clone())
        );
        assert_eq!(
            verify_verification_token(&db, &raw, "email").await.unwrap(),
            None
        );
        kyomi_core::db_execute!(
            &db,
            "DELETE FROM verification_tokens WHERE email = $1",
            &email
        )
        .unwrap();
    }

    #[tokio::test]
    async fn chronological_verification_expiry_sqlite() {
        chronological_verification_expiry_regression(test_pool().await).await;
    }

    #[tokio::test]
    async fn chronological_verification_expiry_postgres() {
        let db = crate::test_pg::postgres_test_pool_or_skip(
            "chronological_verification_expiry_postgres",
        )
        .await
        .expect("real Postgres required for verification expiry regression");
        chronological_verification_expiry_regression(db).await;
    }

    #[tokio::test]
    async fn chronological_expiry_sqlite_exact_fractional_boundary() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "boundary-user", "boundary@test.local").await;
        // Fixed reference clock only for this predicate test: the production
        // verifier/rotation/listing paths are exercised above with the real clock.
        let predicate =
            unexpired_token_sql(false, "expires_at").replace("'now'", "'2026-01-15T12:00:00.500Z'");
        for expiry in [
            "2026-01-15T11:00:00Z",
            "2026-01-15 11:00:00",
            "2026-01-15T12:00:00.499Z",
            "2026-01-15 12:00:00.499",
            "2026-01-15T12:00:00.500Z",
            "2026-01-15 12:00:00.500",
            "2026-01-15T13:00:00.500+01:00",
        ] {
            sqlx::query("INSERT OR REPLACE INTO refresh_tokens (token_id, user_id, token_hash, expires_at, family_id) VALUES ('boundary', 'boundary-user', 'boundary-hash', $1, 'boundary-family')")
                .bind(expiry).execute(sq).await.unwrap();
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM refresh_tokens WHERE {predicate}"
            )))
            .fetch_one(sq)
            .await
            .unwrap();
            assert_eq!(count, 0, "expired or equal instant: {expiry}");
        }
        for expiry in [
            "2026-01-15T12:00:00.501Z",
            "2026-01-15 12:00:00.501",
            "2026-01-15T18:00:00Z",
        ] {
            sqlx::query("UPDATE refresh_tokens SET expires_at = $1 WHERE token_id = 'boundary'")
                .bind(expiry)
                .execute(sq)
                .await
                .unwrap();
            let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM refresh_tokens WHERE {predicate}"
            )))
            .fetch_one(sq)
            .await
            .unwrap();
            assert_eq!(count, 1, "future instant: {expiry}");
        }
    }

    #[tokio::test]
    async fn chronological_expiry_sqlite() {
        chronological_expiry_regression(test_pool().await).await;
    }

    #[tokio::test]
    async fn chronological_expiry_postgres() {
        let db = crate::test_pg::postgres_test_pool_or_skip("chronological_expiry_postgres")
            .await
            .expect("real Postgres required for expiry regression");
        chronological_expiry_regression(db).await;
    }

    // ─── family_id NOT NULL constraint (KYO-294) ─────────────────────────────
    //
    // Regression coverage for the SQLite/Postgres divergence
    // schema-parity-allowlist.toml tracked before
    // migrations-sqlite/00034_refresh_tokens_family_id_not_null.sql: SQLite's
    // `refresh_tokens.family_id` was nullable (no NOT NULL step after 00003's
    // backfill), so an INSERT that omitted family_id silently succeeded on
    // self-hosted while the same INSERT already failed loudly on Postgres
    // (20260216121703_add_refresh_token_rotation.sql's `SET NOT NULL`).
    // Confirmed by hand against the pre-00034 schema before writing these:
    // the sqlite insert below succeeds silently (storing family_id = NULL)
    // without the fix, and is rejected with it.
    //
    // These bypass `store_refresh_token` (which always supplies family_id)
    // and insert raw SQL directly, the same way a bad migration, import
    // script, or future callsite could.

    fn test_device_info() -> DeviceInfo {
        DeviceInfo {
            user_agent: Some("test-agent".to_string()),
            ip_address: Some("127.0.0.1".to_string()),
            country_code: None,
            oauth_client_id: None,
        }
    }

    #[tokio::test]
    async fn sqlite_insert_omitting_family_id_fails() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-1", "user1@example.com").await;

        let result = sqlx::query(
            "INSERT INTO refresh_tokens (token_id, user_id, token_hash, expires_at) \
             VALUES ('rt-no-family', 'user-1', 'hash-1', '2030-01-01T00:00:00Z')",
        )
        .execute(sq)
        .await;

        assert!(
            result.is_err(),
            "omitting family_id must be rejected by the NOT NULL constraint \
             (no default), got: {result:?}"
        );
    }

    #[tokio::test]
    async fn postgres_insert_omitting_family_id_fails() {
        let test_name = "postgres_insert_omitting_family_id_fails";
        let Some(db) = crate::test_pg::postgres_test_pool_or_skip(test_name).await else {
            return;
        };
        let pg = crate::test_pg::postgres_pool(&db);

        let user_id = crate::test_pg::unique_test_id("user");
        crate::test_pg::seed_user_pg(pg, &user_id, &format!("{user_id}@example.com")).await;

        let token_id = crate::test_pg::unique_test_id("rt");
        let result = sqlx::query(
            "INSERT INTO refresh_tokens (token_id, user_id, token_hash, expires_at) \
             VALUES ($1, $2, 'hash-1', now() + interval '30 days')",
        )
        .bind(&token_id)
        .bind(&user_id)
        .execute(pg)
        .await;

        assert!(
            result.is_err(),
            "omitting family_id must be rejected by Postgres's NOT NULL constraint, got: {result:?}"
        );

        sqlx::query("DELETE FROM users WHERE user_id = $1")
            .bind(&user_id)
            .execute(pg)
            .await
            .expect("cleanup user (postgres)");
    }

    // ─── Rotation + family revocation end-to-end (KYO-294) ───────────────────
    //
    // Confirms rotation and family-based revocation still work on SQLite
    // with the 00034 migration applied — nothing about the NOT NULL
    // constraint changes these code paths, since both insert sites already
    // bound family_id unconditionally, but this is the regression guard
    // that would catch it if that stopped being true.

    #[tokio::test]
    async fn rotation_and_family_revocation_end_to_end_on_sqlite() {
        let db = test_pool().await;
        let sq = sqlite_pool(&db);
        seed_user(sq, "user-1", "user1@example.com").await;

        let device_info = test_device_info();
        let expires_at = Utc::now() + Duration::days(30);
        let family_id = generate_family_id();

        // 1. Store the initial token in a new family.
        let raw_token_1 = "rt_initial_raw_token_value";
        let token_hash_1 = hash_refresh_token(raw_token_1);
        let token_id_1 = store_refresh_token(
            &db, "user-1", &token_hash_1, expires_at, &device_info, &family_id,
        )
        .await
        .expect("store initial refresh token");

        // 2. Verifying the fresh token returns Valid, with the family_id we
        //    supplied at insert.
        match verify_refresh_token(&db, raw_token_1).await.expect("verify initial token") {
            RefreshTokenVerifyResult::Valid(user_data) => {
                assert_eq!(user_data.token_id, token_id_1);
                assert_eq!(user_data.family_id, family_id);
                assert_eq!(user_data.user_id, "user-1");
            }
            other => panic!("expected Valid, got a different variant: {other:?}"),
        }

        // 3. Rotate: old token marked replaced, new token created in the
        //    same family.
        let raw_token_2 = "rt_rotated_raw_token_value";
        let token_hash_2 = hash_refresh_token(raw_token_2);
        let token_id_2 = rotate_refresh_token(
            &db, &token_id_1, "user-1", &family_id, &token_hash_2, expires_at, &device_info,
        )
        .await
        .expect("rotate refresh token");
        assert_ne!(token_id_2, token_id_1);

        // 4. The old token is now within its grace period — GracePeriod, not
        //    Invalid.
        match verify_refresh_token(&db, raw_token_1).await.expect("verify replaced token") {
            RefreshTokenVerifyResult::GracePeriod(user_data) => {
                assert_eq!(user_data.family_id, family_id);
            }
            other => panic!("expected GracePeriod, got a different variant: {other:?}"),
        }

        // 5. The new token verifies as Valid.
        match verify_refresh_token(&db, raw_token_2).await.expect("verify rotated token") {
            RefreshTokenVerifyResult::Valid(user_data) => {
                assert_eq!(user_data.token_id, token_id_2);
                assert_eq!(user_data.family_id, family_id);
            }
            other => panic!("expected Valid, got a different variant: {other:?}"),
        }

        // 6. Revoke the whole family — both tokens (replaced + current) are
        //    active rows in this family, so both are revoked.
        let revoked_count = revoke_token_family(&db, &family_id).await.expect("revoke family");
        assert_eq!(revoked_count, 2, "both tokens in the family must be revoked");

        // 7. The previously-valid rotated token must now fail verification.
        match verify_refresh_token(&db, raw_token_2).await.expect("verify after revocation") {
            RefreshTokenVerifyResult::Invalid => {}
            other => panic!("expected Invalid after family revocation, got: {other:?}"),
        }
    }
}
