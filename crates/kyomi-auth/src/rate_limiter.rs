// SPDX-License-Identifier: AGPL-3.0-or-later

//! KV-backed fixed-window rate limiter, per address and per login account.

use hmac::{Hmac, Mac};
use kyomi_core::kv_store::ExpiringCount;
use sha2::Sha256;

/// Sentinel value returned in `remaining` for endpoints that are not rate-limited.
const UNLIMITED_REMAINING: u32 = u32::MAX;

/// Result of a rate limit check.
#[derive(Debug, Clone)]
pub struct RateLimitResult {
    pub allowed: bool,
    pub remaining: u32,
    pub retry_after_secs: u64,
}

/// Rate limiter configuration for a single bucket.
#[derive(Debug, Clone)]
pub struct BucketConfig {
    pub capacity: u32,
    pub window_secs: u64,
}

/// Check the per-address rate limit for an endpoint.
///
/// Returns `Ok(RateLimitResult)` with `allowed: false` if rate limited.
pub async fn check_rate_limit(
    kv: &kyomi_core::KVPool,
    ip: &str,
    endpoint: &str,
) -> kyomi_core::Result<RateLimitResult> {
    let constants = kyomi_core::constants::get();
    let rate_config = match endpoint {
        "login" => &constants.rate_limits.login,
        "register" => &constants.rate_limits.register,
        // "signup" is the same operation as "register" — same config applies.
        "signup" => &constants.rate_limits.register,
        "refresh" => &constants.rate_limits.refresh,
        "api_call" => &constants.rate_limits.api_call,
        // Passkey recovery is a credential-recovery flow — treat like login.
        "passkey_recovery" => &constants.rate_limits.login,
        _ => {
            return Ok(RateLimitResult {
                allowed: true,
                remaining: UNLIMITED_REMAINING,
                retry_after_secs: 0,
            })
        }
    };

    let ip_key = constants.redis.key_prefixes.rate_limit_ip
        .replace("{ip}", ip)
        .replace("{endpoint}", endpoint);

    let (result, _) = check_bucket(
        kv,
        &ip_key,
        &BucketConfig {
            capacity: rate_config.ip_capacity,
            window_secs: rate_config.window_seconds,
        },
    )
    .await?;
    Ok(result)
}

/// Keeps the HMAC below apart from every other use of the server secret.
const LOGIN_ACCOUNT_KEY_PURPOSE: &[u8] = b"kyomi:login-account-limit:v1\0";

/// The limit on failed password logins for one account, from any address.
///
/// The account is the email address as typed (normalized), so an address
/// without an account is limited exactly like one with an account. Only an
/// HMAC of it reaches the KV store.
///
/// Each attempt takes a slot before its password or code is checked, so
/// attempts made at once (on one replica or several) cannot get more guesses
/// than the limit. An attempt that turns out not to be a failure gives its
/// slot back, and a completed sign-in clears them all.
pub struct LoginAccountLimit {
    key: String,
}

impl LoginAccountLimit {
    pub fn new(secret: &str, email: &str) -> Self {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes())
            .expect("HMAC accepts a key of any length");
        mac.update(LOGIN_ACCOUNT_KEY_PURPOSE);
        mac.update(normalize_email(email).as_bytes());
        let account = hex::encode(mac.finalize().into_bytes());
        let key = kyomi_core::constants::get()
            .redis
            .key_prefixes
            .rate_limit_user
            .replace("{user_id}", &account)
            .replace("{endpoint}", "login");
        Self { key }
    }

    /// Take a slot for one attempt. `allowed: false` means none is left, and
    /// `retry_after_secs` is what remains of the window.
    pub async fn take(&self, kv: &kyomi_core::KVPool) -> kyomi_core::Result<RateLimitResult> {
        let config = &kyomi_core::constants::get().rate_limits.login;
        let (mut result, expires_in_secs) = check_bucket(
            kv,
            &self.key,
            &BucketConfig {
                capacity: config.user_capacity,
                window_secs: config.window_seconds,
            },
        )
        .await?;
        if !result.allowed {
            result.retry_after_secs = expires_in_secs;
        }
        Ok(result)
    }

    /// Return the slot of an attempt that was not a failure.
    pub async fn give_back(&self, kv: &kyomi_core::KVPool) -> kyomi_core::Result<()> {
        kv.decr_if_positive(&self.key).await
    }

    /// Forget the account's failures.
    pub async fn clear(&self, kv: &kyomi_core::KVPool) -> kyomi_core::Result<()> {
        kv.del(&self.key).await
    }
}

/// The form in which a typed email address is looked up and counted.
pub fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

/// Fixed-window counter.
///
/// The first increment sets the window's end. Later increments within the
/// window do not move it. Returns the result and the seconds left in the window.
async fn check_bucket(
    kv: &kyomi_core::KVPool,
    key: &str,
    config: &BucketConfig,
) -> kyomi_core::Result<(RateLimitResult, u64)> {
    let ExpiringCount {
        count,
        expires_in_secs,
    } = kv.incr_with_expiry(key, config.window_secs).await?;

    let allowed = count <= config.capacity as i64;
    let remaining = (config.capacity as i64 - count).max(0) as u32;
    let retry_after_secs = if allowed { 0 } else { config.window_secs };

    let result = RateLimitResult {
        allowed,
        remaining,
        retry_after_secs,
    };
    Ok((result, expires_in_secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_key_is_a_keyed_hash_of_the_normalized_email() {
        let _ = kyomi_core::constants::load_with_fallback();
        let key = |secret, email| LoginAccountLimit::new(secret, email).key;
        let known = key("secret", "known@example.com");
        assert_eq!(known, key("secret", "  Known@EXAMPLE.com "));
        assert_ne!(known, key("secret", "other@example.com"));
        assert_ne!(known, key("another-secret", "known@example.com"));
        assert!(known.starts_with("ratelimit:user:") && known.ends_with(":login"));
        assert!(!known.contains("known") && !known.contains("example"));
    }
}
