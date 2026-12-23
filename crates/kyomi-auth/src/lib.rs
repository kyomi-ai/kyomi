// SPDX-License-Identifier: AGPL-3.0-or-later

//! kyomi-auth — Authentication & encryption for the Kyomi backend.
//!
//! Provides:
//! - JWT creation and validation (HS256, shared secret with Python backend)
//! - AES-256-GCM encryption for credentials at rest
//! - Password hashing (bcrypt for legacy, argon2 for new)
//! - Axum middleware for extracting authenticated users
//! - User service (CRUD operations)
//! - Token service (refresh tokens, verification tokens)
//! - Cookie helpers
//! - Redis-backed rate limiting

pub mod chartml_validation;
pub mod analytics_clickhouse;
pub mod analytics_notifications;
pub mod analytics_quota;
pub mod analytics_site_service;
pub mod auth_service;
pub mod billing_gate;
pub mod billing_service;
pub mod billing_webhook;
pub mod catalog;
pub mod chat_service;
pub mod conversation_events;
pub mod collection_service;
pub mod connect_token;
pub mod copilot_service;
pub mod cookies;
pub mod credential_service;
pub mod dashboard_service;
pub mod datasource_auth_service;
pub mod datasource_oauth;
pub mod datasource_service;
pub mod email_service;
pub mod embedding_persistence;
pub mod encryption;
pub mod feedback_service;
pub mod google_oauth;
pub mod jwt;
pub mod trakkt_service;
pub mod mcp_session_manager;
pub mod mcp_call;
pub mod mcp_connection_oauth;
pub mod mcp_connection_service;
pub mod middleware;
pub mod notifications;
pub mod onboarding_service;
pub mod password;
pub mod payment_recovery;
pub mod permissions;
pub mod push_service;
pub mod rate_limiter;
pub mod redis_ops;
pub mod request_meta;
pub mod security_alerts;
pub mod security_events;
pub mod security_service;
pub mod session;
// Slack client and helpers moved to enterprise/kyomi-slack crate (Phase 12).
pub mod sql_history_service;
pub mod ssh_keygen;
pub mod sync_log_service;
pub mod stripe_config;
pub mod stripe_service;
pub mod subscription_service;
pub mod totp;
pub mod token_refresh;
pub mod token_service;
pub mod user_service;
pub mod watch_batch_service;
pub mod watch_service;
pub mod workspace_ai_config;
pub mod workspace_web_config;
pub mod workspace_secrets;
pub mod webauthn;
pub mod webauthn_challenge_purpose;
#[cfg(any(test, feature = "test-helpers"))]
pub mod test_mail;
pub mod websocket;
pub mod workspace_service;

/// Shared support for tests that mutate process environment variables.
/// See its module docs for why every such test in this crate must go
/// through it rather than rolling its own lock.
#[cfg(test)]
pub(crate) mod test_env;

#[cfg(test)]
mod adc_tests;

/// Shared connect-or-skip helper for tests that need a real Postgres pool
/// (KYO-292). See its module docs for why this exists and the constraint
/// it upholds (Postgres-absent runs must still pass, visibly skipped).
#[cfg(test)]
pub(crate) mod test_pg;

/// Shared SQLite test-fixture scaffolding — pool creation, migrations, and
/// `users`/`workspaces`/`workspace_users` seeding — used by every test
/// module in this crate that needs a database (KYO-271, KYO-368). See its
/// module docs for what belongs here vs. in the calling module.
#[cfg(test)]
mod security_tests;
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod token_sliding_expiry_tests;

/// Select AWS-LC (with post-quantum key exchange) as the fallback TLS provider,
/// preserving an embedding application's choice.
///
/// Call before constructing clients that use Rustls's implicit provider builder.
/// Rustls 0.23.45 `CryptoProvider::install_default` installs atomically and cannot
/// replace an existing provider; a concurrent install losing the race is harmless.
/// AWS-LC matches kyomi-connect, whose `kyomi-datasource` this process links, and
/// is what Rustls recommends now that `ring::default_provider` is deprecated.
pub fn initialize_tls_provider() {
    if rustls::crypto::CryptoProvider::get_default().is_none() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    }
}

fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().user_agent("Kyomi/1.0")
}

/// Build a shared HTTP client with a proper User-Agent header.
///
/// Some APIs (notably Snowflake) reject requests without a User-Agent.
pub fn http_client() -> kyomi_core::Result<reqwest::Client> {
    initialize_tls_provider();
    http_client_builder()
        .build()
        .map_err(|e| kyomi_core::Error::Internal(format!("Failed to build HTTP client: {e}")))
}

/// Build an HTTP client for a request to `url`, pinned to the address the
/// deployment's network policy checked. On Kyomi Cloud a user-typed Snowflake
/// account or Databricks hostname that parses to an address inside Kyomi's
/// network is refused before any dial; self-hosted/desktop keep dialing as
/// before.
pub(crate) async fn http_client_for_url(
    deployment: kyomi_core::datasource_registry::Deployment,
    url: &str,
) -> kyomi_core::Result<reqwest::Client> {
    initialize_tls_provider();
    let policy = kyomi_datasource_server::network_policy_for_deployment(deployment);
    let builder = policy
        .pin_http_url(http_client_builder(), url)
        .await
        .map_err(|e| {
            let message = e.to_string();
            if message == kyomi_datasource_server::ADDRESS_REFUSED {
                kyomi_core::Error::DatasourceConnection(message)
            } else {
                kyomi_core::Error::Internal(message)
            }
        })?;
    builder
        .build()
        .map_err(|e| kyomi_core::Error::Internal(format!("Failed to build HTTP client: {e}")))
}
