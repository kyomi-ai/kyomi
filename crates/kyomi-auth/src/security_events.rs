// SPDX-License-Identifier: AGPL-3.0-or-later

//! What the server remembers about attacks: failed logins and refused
//! requests. [`crate::security_alerts`] reads these to decide when to tell the
//! operator.
//!
//! No password, code or token is ever stored, and neither is the text typed
//! for an email address that has no account.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};

use kyomi_core::{db_execute, db_fetch_scalar, sql_compat, DbPool};

use crate::token_service::DeviceInfo;

/// How a login was attempted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginMethod {
    Password,
    Passkey,
    Google,
    SignupLink,
    AccountRecovery,
    PasskeyRecovery,
}

impl LoginMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Passkey => "passkey",
            Self::Google => "google",
            Self::SignupLink => "signup_link",
            Self::AccountRecovery => "account_recovery",
            Self::PasskeyRecovery => "passkey_recovery",
        }
    }
}

/// Why a login failed or was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureReason {
    RateLimited,
    UnknownEmail,
    NoPassword,
    WrongPassword,
    WrongSecondFactor,
    Unverified,
    InactiveAccount,
    MalformedRequest,
    InvalidChallenge,
    UnknownPasskey,
    PasskeyRejected,
    GoogleCodeRejected,
    GoogleProfileUnavailable,
    InvalidLink,
    InvalidRecoverySession,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::UnknownEmail => "unknown_email",
            Self::NoPassword => "no_password",
            Self::WrongPassword => "wrong_password",
            Self::WrongSecondFactor => "wrong_second_factor",
            Self::Unverified => "unverified",
            Self::InactiveAccount => "inactive_account",
            Self::MalformedRequest => "malformed_request",
            Self::InvalidChallenge => "invalid_challenge",
            Self::UnknownPasskey => "unknown_passkey",
            Self::PasskeyRejected => "passkey_rejected",
            Self::GoogleCodeRejected => "google_code_rejected",
            Self::GoogleProfileUnavailable => "google_profile_unavailable",
            Self::InvalidLink => "invalid_link",
            Self::InvalidRecoverySession => "invalid_recovery_session",
        }
    }
}

/// The account a failed login was aimed at.
#[derive(Debug, Clone, Copy)]
pub enum Account<'a> {
    /// The attempt did not name one.
    Unnamed,
    Id(&'a str),
    /// Looked up after the answer is decided; the address is not stored.
    Email(&'a str),
}

enum OwnedAccount {
    Unnamed,
    Id(String),
    Email(String),
}

/// Record a failed or refused login, off the request path.
///
/// The write (and any account lookup) runs in its own task, so a known and an
/// unknown email answer in the same time and a failure to record never blocks
/// a login. It is logged as an error instead.
pub fn record_failed_login(
    db: &DbPool,
    method: LoginMethod,
    reason: FailureReason,
    account: Account<'_>,
    device: &DeviceInfo,
) {
    let db = db.clone();
    let account = match account {
        Account::Unnamed => OwnedAccount::Unnamed,
        Account::Id(id) => OwnedAccount::Id(id.to_string()),
        Account::Email(email) => OwnedAccount::Email(email.to_string()),
    };
    let ip = device
        .ip_address
        .clone()
        .unwrap_or_else(|| "unknown".to_string());
    let country = device.country_code.clone();
    tokio::spawn(async move {
        if let Err(e) = insert_failed_login(&db, method, reason, account, &ip, country).await {
            tracing::error!(
                method = method.as_str(),
                reason = reason.as_str(),
                error = %e,
                "Failed to record a failed login"
            );
        }
    });
}

async fn insert_failed_login(
    db: &DbPool,
    method: LoginMethod,
    reason: FailureReason,
    account: OwnedAccount,
    ip: &str,
    country: Option<String>,
) -> kyomi_core::Result<()> {
    let (user_id, unknown_email) = match account {
        OwnedAccount::Unnamed => (None, false),
        OwnedAccount::Id(id) => (Some(id), false),
        OwnedAccount::Email(email) => {
            match crate::user_service::get_user_by_email(db, &email).await? {
                Some(user) => (Some(user.user_id), false),
                None => (None, true),
            }
        }
    };
    let now = sql_compat::epoch_now(db.is_postgres());
    let sql = format!(
        "INSERT INTO auth_failures \
         (failure_id, occurred_at, method, reason, ip_address, country_code, user_id, unknown_email) \
         VALUES ($1, {now}, $2, $3, $4, $5, $6, $7)"
    );
    db_execute!(
        db,
        sqlx::AssertSqlSafe(sql),
        uuid::Uuid::new_v4().to_string(),
        method.as_str(),
        reason.as_str(),
        ip,
        country,
        user_id,
        unknown_email
    )?;
    Ok(())
}

/// Refused requests seen by this replica and not yet written to the database.
///
/// Counting in memory and writing periodically means a scanner costs one row
/// update per address per flush, not one database write per request.
#[derive(Default)]
pub struct RefusedTally {
    pending: Mutex<HashMap<TallyKey, i64>>,
}

#[derive(PartialEq, Eq, Hash)]
struct TallyKey {
    ip: String,
    minute_start: i64,
    /// Set when the request carried a refresh token: the request is not
    /// counted if that token turns out to be one Kyomi issued.
    refresh_token_hash: Option<String>,
}

impl RefusedTally {
    /// Count one refused request from `ip`.
    pub fn record(&self, ip: &str, refresh_token_hash: Option<String>) {
        let now = chrono::Utc::now().timestamp();
        let key = TallyKey {
            ip: ip.to_string(),
            minute_start: now - now.rem_euclid(60),
            refresh_token_hash,
        };
        *self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(key)
            .or_insert(0) += 1;
    }

    /// Write the counts gathered since the last flush.
    pub async fn flush(&self, db: &DbPool) {
        let pending = std::mem::take(
            &mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner),
        );
        for (key, count) in pending {
            if let Err(e) = write_count(db, &key, count).await {
                tracing::error!(ip = %key.ip, count, error = %e, "Failed to record refused requests");
            }
        }
    }
}

async fn write_count(db: &DbPool, key: &TallyKey, count: i64) -> kyomi_core::Result<()> {
    if let Some(hash) = &key.refresh_token_hash {
        let issued = db_fetch_scalar!(
            db,
            i64,
            "SELECT COUNT(*) FROM refresh_tokens WHERE token_hash = $1",
            hash
        )?;
        if issued > 0 {
            return Ok(());
        }
    }
    db_execute!(
        db,
        "INSERT INTO refused_requests (ip_address, minute_start, request_count) \
         VALUES ($1, $2, $3) \
         ON CONFLICT (ip_address, minute_start) \
         DO UPDATE SET request_count = refused_requests.request_count + excluded.request_count",
        &key.ip,
        key.minute_start,
        count
    )?;
    Ok(())
}

/// Delete records older than their retention period.
pub async fn prune(db: &DbPool) -> kyomi_core::Result<()> {
    let limits = &kyomi_core::constants::get().security_alerts;
    let now = sql_compat::epoch_now(db.is_postgres());
    let records = limits.retention_days * 86_400;
    let counts = limits.refused_retention_seconds;
    for sql in [
        format!("DELETE FROM auth_failures WHERE occurred_at < {now} - {records}"),
        format!("DELETE FROM security_alerts_sent WHERE sent_at < {now} - {records}"),
        format!("DELETE FROM refused_requests WHERE minute_start < {now} - {counts}"),
    ] {
        db_execute!(db, sqlx::AssertSqlSafe(sql))?;
    }
    Ok(())
}
