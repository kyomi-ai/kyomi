// SPDX-License-Identifier: AGPL-3.0-or-later

//! Application configuration loaded from environment variables.

use std::env;

use axum::http::HeaderName;

use crate::env_name;
use crate::env_vars::{self, EnvName};
use crate::standalone;

/// Deployment mode for the Kyomi backend.
///
/// Set via `KYOMI_MODE` env var. Falls back to `SELF_HOSTED` for backward compat.
/// - `saas`: Multi-tenant hosted service (app.kyomi.ai)
/// - `self_hosted`: Team server with full auth (password, optional OAuth)
/// - `personal`: Single-user desktop app — zero auth, SQLite, localhost only
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KyomiMode {
    Saas,
    SelfHosted,
    Personal,
}

impl KyomiMode {
    /// Derive the legacy `self_hosted` bool from the mode.
    fn self_hosted(&self) -> bool {
        matches!(self, KyomiMode::SelfHosted | KyomiMode::Personal)
    }
}

/// The three SMTP environment variables, in the order an operator sets them.
///
/// One list, so [`SmtpSettings::classify`]'s presence check and every
/// diagnostic derived from it can never name a different set of variables.
static SMTP_ENV_VARS: [&str; 3] = [
    env_name!("SMTP_HOST").as_str(),
    env_name!("SMTP_USER").as_str(),
    env_name!("SMTP_PASSWORD").as_str(),
];

/// Completeness of the SMTP settings — the single definition of "can this
/// deployment send mail?".
///
/// The mailer (`kyomi_auth::email_service::EmailService`) is the authoritative
/// reader: it is the thing that actually opens the SMTP connection, and it
/// authenticates with lettre's `Credentials::new(user, password)` before it can
/// submit a message. All three of host, user and password are therefore
/// required — a host/user pair with no password cannot deliver anything,
/// however much the rest of the app would like to believe otherwise.
///
/// [`Config::smtp_configured`] and `EmailService::is_configured()` both route
/// through this type, and neither may re-spell the conjunction. They had
/// drifted (KYO-685): the config flag required two variables and the mailer
/// three, so an install with `SMTP_HOST` and `SMTP_USER` set but
/// `SMTP_PASSWORD` unset reported `smtp_configured = true` while the mailer
/// refused to send. Self-hosted signup took the SaaS "we emailed you a
/// verification link" branch instead of `signup_smtp_less_new_user` and no
/// account could be created at all — with nothing said at boot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmtpSettings {
    /// Host, user and password are all present: mail can be sent.
    Complete,
    /// None of the three is set. A supported deployment, not an error — a
    /// self-hosted install with no mail server runs the SMTP-less signup and
    /// recovery paths.
    Absent,
    /// Some are set and some are not. Always operator error; `missing` names
    /// the variables still needed, in [`SMTP_ENV_VARS`] order.
    Incomplete { missing: Vec<&'static str> },
}

impl SmtpSettings {
    /// Classify the three SMTP parts by presence.
    ///
    /// Pure: takes the values rather than reading the environment, so both
    /// readers — and their tests — can share it without mutating process env.
    pub fn classify(host: Option<&str>, user: Option<&str>, password: Option<&str>) -> Self {
        let missing: Vec<&'static str> = SMTP_ENV_VARS
            .iter()
            .zip([host.is_some(), user.is_some(), password.is_some()])
            .filter_map(|(name, present)| (!present).then_some(*name))
            .collect();

        if missing.is_empty() {
            Self::Complete
        } else if missing.len() == SMTP_ENV_VARS.len() {
            Self::Absent
        } else {
            Self::Incomplete { missing }
        }
    }

    /// Whether mail can be sent — the predicate [`Config::smtp_configured`]
    /// and `EmailService::is_configured()` share.
    pub fn can_send(&self) -> bool {
        matches!(self, Self::Complete)
    }

    /// The environment variables that still need setting: empty when
    /// [`Complete`](Self::Complete), all three when [`Absent`](Self::Absent).
    pub fn missing_vars(&self) -> &[&'static str] {
        match self {
            Self::Complete => &[],
            Self::Absent => &SMTP_ENV_VARS,
            Self::Incomplete { missing } => missing,
        }
    }

    /// The boot-time diagnostic an operator must see, or `None` when there is
    /// nothing unambiguous to report.
    ///
    /// Only a *partial* configuration warrants this: all three set works, none
    /// set is a deliberate choice, but some-but-not-all is always a mistake —
    /// and it is otherwise invisible until a user fails to sign up.
    pub fn startup_warning(&self) -> Option<String> {
        match self {
            Self::Complete | Self::Absent => None,
            Self::Incomplete { missing } => Some(format!(
                "SMTP is only partially configured: {} not set. Email sending stays \
                 disabled, so verification, recovery, invitation and alert emails will \
                 not be delivered. Set the missing variable(s), or unset the SMTP \
                 variables entirely to run without email.",
                missing.join(", ")
            )),
        }
    }
}

/// Central application configuration.
///
/// Mirrors the Python `KyomiAPIConfig` — loaded from environment variables.
#[derive(Debug, Clone)]
pub struct Config {
    /// PostgreSQL connection string
    pub database_url: String,

    /// Redis connection string.
    ///
    /// When `None`, the server falls back to the in-memory KV store
    /// (suitable for single-instance / self-hosted deployments).
    pub redis_url: Option<String>,

    /// JWT signing secret (HS256, shared with Python backend)
    pub jwt_secret: String,

    /// AES-256-GCM encryption key for credentials at rest
    pub encryption_key: String,

    /// Server listen port
    pub port: u16,

    /// Header that names each visitor's address (`CLIENT_IP_HEADER`),
    /// validated once at startup.
    ///
    /// When `None`, request metadata keeps the default order: `X-Real-IP`, then
    /// the first entry of `X-Forwarded-For`, then the connection's address. When
    /// `Some`, only this header is read; a missing, repeated or invalid value
    /// uses the connection's address and no other header is consulted.
    ///
    /// Only name a header the deployment's proxy always overwrites: a header a
    /// visitor can set themselves lets them choose their own address.
    pub client_ip_header: Option<HeaderName>,

    /// Enable background schedulers (watches, catalog refresh)
    pub enable_schedulers: bool,

    /// Demo mode — disables HSTS headers
    pub demo_mode: bool,

    /// Self-hosted mode — disables billing and analytics
    pub self_hosted: bool,

    /// Deployment mode. Determines auth strategy, database backend, and UI surface.
    /// The `self_hosted` field is computed from this for backward compat.
    pub mode: KyomiMode,

    /// Whether SMTP is configured at startup time.
    ///
    /// True only when all three of `SMTP_HOST`, `SMTP_USER` and
    /// `SMTP_PASSWORD` are set: the mailer authenticates before it can submit
    /// a message, so two of the three is not enough to send anything.
    ///
    /// Computed by [`SmtpSettings::classify`] — the same predicate
    /// `EmailService::is_configured()` calls — so this flag cannot disagree
    /// with the mailer about whether mail can be sent (KYO-685).
    pub smtp_configured: bool,

    // ── Auth Methods ─────────────────────────────────────────────────────
    /// Enable passkey (WebAuthn) authentication. Defaults to true.
    pub passkeys_enabled: bool,

    /// Enable password-based authentication. Defaults to true.
    pub password_auth_enabled: bool,

    // ── Google OAuth ────────────────────────────────────────────────────
    /// Google OAuth client ID
    pub google_oauth_client_id: Option<String>,

    /// Google OAuth client secret
    pub google_oauth_client_secret: Option<String>,

    // ── WebAuthn (Passkeys) ─────────────────────────────────────────────
    /// Relying Party ID for WebAuthn (e.g., "localhost" or "kyomi.ai")
    pub webauthn_rp_id: String,

    /// Relying Party display name
    pub webauthn_rp_name: String,

    // ── Frontend ────────────────────────────────────────────────────────
    /// Frontend URL for constructing callback/redirect URLs
    pub frontend_url: String,

    /// Backend base URL for constructing OAuth redirect URIs
    pub base_url: String,

    // ── AI / Agent ──────────────────────────────────────────────────────
    /// Anthropic API key for LLM calls.
    pub anthropic_api_key: Option<String>,

    /// Generic LLM provider name (e.g., "anthropic", "openai", "gemini").
    /// When set together with `llm_api_key`, overrides the legacy `anthropic_api_key`.
    pub llm_provider: Option<String>,

    /// API key for the LLM provider specified by `llm_provider`.
    pub llm_api_key: Option<String>,

    /// Model override for the LLM provider (uses provider default when absent).
    pub llm_model: Option<String>,

    /// Custom base URL for the LLM API (e.g., for proxies or OpenAI-compatible endpoints).
    pub llm_base_url: Option<String>,

    /// Context window size for the configured LLM model (in tokens).
    /// `LLM_CONTEXT_WINDOW` when set (it always wins); otherwise populated at
    /// startup from the provider's model list API (e.g., OpenRouter), and
    /// otherwise left 0 so the provider uses its own per-model window.
    /// 0 = unknown.
    pub llm_context_window: u32,

    /// Model for lightweight tasks (title generation, dashboard summaries).
    /// Uses the cheapest model for the provider when absent.
    pub llm_title_model: Option<String>,

    /// Conversation compaction threshold (KYO-975): the fraction of the model's
    /// resolved context window at which older turns are summarised
    /// (`LLM_COMPACTION_FRACTION`), and an absolute token override
    /// (`LLM_COMPACTION_THRESHOLD`) that wins over any fraction. See
    /// [`crate::llm_compaction`].
    pub llm_compaction: crate::llm_compaction::LlmCompactionSettings,

    /// Instance-default reasoning effort / temperature per call profile
    /// (`LLM_REASONING_EFFORT`, `LLM_TITLE_REASONING_EFFORT`,
    /// `LLM_WATCH_REASONING_EFFORT`, `LLM_TEMPERATURE`,
    /// `LLM_TITLE_TEMPERATURE`, `LLM_WATCH_TEMPERATURE`). Unset fields send
    /// nothing; set values are passed through as given. See
    /// [`crate::llm_sampling`].
    pub llm_sampling: crate::llm_sampling::LlmSamplingSettings,

    /// Instance-default watch LLM connection and mode (KYO-973):
    /// `LLM_WATCH_PROVIDER`, `LLM_WATCH_API_KEY`, `LLM_WATCH_BASE_URL`,
    /// `LLM_WATCH_MODEL`, `LLM_WATCH_MODE`, `LLM_WATCH_BATCH_WINDOW_MINUTES`,
    /// `LLM_WATCH_BATCH_ON_FAILURE`. See [`crate::watch_llm`].
    pub llm_watch: crate::watch_llm::WatchLlmSettings,

    /// Web search / web fetch backends and caps (KYO-969). See [`crate::web_tools`].
    pub web_tools: crate::web_tools::WebToolsSettings,

    // ── Stripe ──────────────────────────────────────────────────────────
    /// Stripe secret key (sk_test_ or sk_live_).
    /// Optional — server starts without it (no billing features).
    pub stripe_secret_key: Option<String>,

    /// Stripe publishable key (pk_test_ or pk_live_).
    /// Optional — needed for embedded checkout on the frontend.
    pub stripe_publishable_key: Option<String>,

    /// Stripe webhook signing secret (whsec_...).
    /// Optional — server starts without it (webhooks rejected).
    pub stripe_webhook_secret: Option<String>,

    // ── Slack ───────────────────────────────────────────────────────────
    /// Slack app client ID (for OAuth flows).
    /// Optional — server starts without it (Slack features unavailable).
    pub slack_client_id: Option<String>,

    /// Slack app client secret (for OAuth token exchange).
    pub slack_client_secret: Option<String>,

    /// Slack app signing secret (for verifying request signatures).
    pub slack_signing_secret: Option<String>,

    // ── Slack Feedback ─────────────────────────────────────────────────
    /// Slack incoming webhook URL for posting feedback notifications.
    /// Optional — feedback still stored without it, just no Slack alerts.
    pub slack_feedback_webhook_url: Option<String>,

    /// Slack bot token for feedback screenshot uploads (files.getUploadURLExternal API).
    /// This is the Kyomi app's own bot token, separate from per-workspace bot tokens.
    /// Optional — screenshots are skipped if not configured.
    pub slack_bot_token: Option<String>,

    /// Slack channel ID for uploading feedback screenshots.
    /// Optional — screenshots are skipped if not configured.
    pub slack_feedback_channel_id: Option<String>,

    // ── Trakkt Feedback ──────────────────────────────────────────────
    /// Trakkt API bearer token for creating feedback issues.
    /// Optional — feedback still stored locally without it, just no Trakkt issues.
    pub trakkt_api_token: Option<String>,

    /// Trakkt API base URL. Defaults to "https://trakkt.app".
    pub trakkt_api_url: String,

    /// Trakkt team key for feedback issue creation (e.g. "KYO").
    pub trakkt_feedback_team_key: Option<String>,

    // ── Admin Notifications ──────────────────────────────────────────
    /// Email address for admin notifications (feedback, signups).
    /// Defaults to "support@kyomi.ai".
    ///
    /// Operator notices that carry people's data (signups, security alerts)
    /// must not read this directly: use [`Config::admin_notice_email`], which
    /// keeps a self-hosted server from sending them to the default.
    pub support_email: String,
    /// Whether `SUPPORT_EMAIL` was explicitly set (to a non-empty value).
    pub support_email_set: bool,

    // ── Web Push (VAPID) ──────────────────────────────────────────────
    /// Base64url-encoded ECDSA P-256 private key for VAPID signing.
    /// Optional — push notifications disabled when not configured.
    pub vapid_private_key: Option<String>,

    /// Contact URI for push service identification (e.g., "mailto:support@kyomi.ai").
    /// Optional — push notifications disabled when not configured.
    pub vapid_contact: Option<String>,

    // ── Analytics ──────────────────────────────────────────────────────
    /// HMAC-SHA256 secret for signing analytics site keys.
    /// The collector uses this to verify keys statelessly (no DB lookup).
    /// Empty string disables analytics site creation.
    pub analytics_signing_secret: String,

    /// Analytics ClickHouse host for admin operations (user/policy DDL).
    pub analytics_clickhouse_host: String,

    /// Analytics ClickHouse HTTP port.
    pub analytics_clickhouse_port: u16,

    /// Analytics ClickHouse admin password (for the `default` user).
    pub analytics_clickhouse_password: String,

    /// Whether to use HTTPS for ClickHouse connections.
    pub analytics_clickhouse_secure: bool,

    // ── Kyomi Connect ────────────────────────────────────────────────
    /// PEM-encoded ECDSA P-256 private key for signing Connect JWTs (ES256).
    /// Optional — Connect features disabled when not configured.
    pub connect_jwt_private_key: Option<String>,

    /// WebSocket URL embedded in Connect tokens (where the Connect binary connects).
    /// Defaults to `wss://connect.kyomi.ai/v1`.
    pub connect_url: String,

    // ── Workspace Secrets (BYOK) ────────────────────────────────────────
    /// Base64-encoded 32-byte master key for encrypting workspace-level
    /// secrets (BYOK API keys), loaded from `WORKSPACE_SECRETS_KEY`.
    ///
    /// **Required in SaaS mode** — the server refuses to start without it.
    /// Optional in self-hosted mode; absence disables BYOK features.
    pub workspace_secrets_key: Option<String>,
}

impl Config {
    /// Load configuration from environment variables.
    ///
    /// When `DATABASE_URL` is absent, enters standalone mode: creates a data
    /// directory, generates secrets, and configures SQLite.
    ///
    /// Panics on missing required variables — fail fast at startup.
    pub fn from_env() -> Self {
        // Standalone mode: if DATABASE_URL is not set, auto-configure for single-binary operation.
        if env_vars::var(env_name!("DATABASE_URL")).is_err() {
            let data_dir = standalone::data_dir();
            std::fs::create_dir_all(&data_dir).expect("Failed to create data directory");

            let standalone_config = standalone::load_or_create_config(&data_dir)
                .expect("Failed to load or create standalone config");

            // Inject env vars for the rest of initialization
            let db_path = data_dir.join("kyomi.db");
            // SAFETY: env::set_var is called before the tokio runtime spawns worker threads
            // (this runs in main() before any async work begins), so there are no data races.
            unsafe {
                env::set_var(
                    "DATABASE_URL",
                    format!("sqlite://{}?mode=rwc", db_path.display()),
                );
                env::set_var("JWT_SECRET_KEY", &standalone_config.jwt_secret);
                env::set_var("ENCRYPTION_KEY", &standalone_config.encryption_key);
                // Only set SELF_HOSTED if KYOMI_MODE is not already set to personal.
                // Personal mode is distinct from self-hosted; it inherits self_hosted=true
                // via KyomiMode::Personal.self_hosted(), but we don't pollute the env.
                if env_vars::var(env_name!("KYOMI_MODE")).unwrap_or_default().to_lowercase() != "personal" {
                    env::set_var("SELF_HOSTED", "true");
                }
            }

            // Set defaults only if not already set by user
            if env_vars::var(env_name!("PORT")).is_err() {
                // SAFETY: Single-threaded startup — no worker threads yet.
                unsafe { env::set_var("PORT", "3000") };
            }
            if env_vars::var(env_name!("FRONTEND_URL")).is_err() {
                let port = env_vars::var(env_name!("PORT")).unwrap_or_else(|_| "3000".to_string());
                // SAFETY: Single-threaded startup — no worker threads yet.
                unsafe { env::set_var("FRONTEND_URL", format!("http://localhost:{port}")) };
            }
            if env_vars::var(env_name!("BASE_URL")).is_err() {
                let port = env_vars::var(env_name!("PORT")).unwrap_or_else(|_| "3000".to_string());
                // SAFETY: Single-threaded startup — no worker threads yet.
                unsafe { env::set_var("BASE_URL", format!("http://localhost:{port}")) };
            }
        }

        // Determine deployment mode.
        // KYOMI_MODE takes precedence; fall back to SELF_HOSTED for backward compat.
        let mode = match env_vars::var(env_name!("KYOMI_MODE")).unwrap_or_default().to_lowercase().as_str() {
            "personal" => KyomiMode::Personal,
            "self_hosted" | "selfhosted" => KyomiMode::SelfHosted,
            "saas" => KyomiMode::Saas,
            _ => {
                // Backward compat: check legacy SELF_HOSTED bool
                if env_vars::var(env_name!("SELF_HOSTED"))
                    .unwrap_or_else(|_| "false".into())
                    .parse()
                    .unwrap_or(false)
                {
                    KyomiMode::SelfHosted
                } else {
                    KyomiMode::Saas
                }
            }
        };

        // One classification of the SMTP settings, used for both the boot
        // diagnostic and the `smtp_configured` flag every downstream reader
        // consumes. This is the only startup-path read of these three
        // variables, so the warning fires exactly once per process (KYO-685);
        // the mailer's own per-construction warning in
        // `EmailService::from_env` reports the same classification at the
        // moment an email is actually skipped.
        let smtp = SmtpSettings::classify(
            env_vars::var(env_name!("SMTP_HOST")).ok().as_deref(),
            env_vars::var(env_name!("SMTP_USER")).ok().as_deref(),
            env_vars::var(env_name!("SMTP_PASSWORD")).ok().as_deref(),
        );
        if let Some(warning) = smtp.startup_warning() {
            tracing::warn!("{warning}");
        }

        Self {
            database_url: required_env(env_name!("DATABASE_URL")),
            redis_url: env_vars::var(env_name!("REDIS_URL")).ok(),
            jwt_secret: required_env(env_name!("JWT_SECRET_KEY")),
            encryption_key: required_env(env_name!("ENCRYPTION_KEY")),
            port: env_vars::var(env_name!("PORT"))
                .unwrap_or_else(|_| "8003".into())
                .parse()
                .expect("PORT must be a valid u16"),
            client_ip_header: client_ip_header_from(env_vars::var),
            enable_schedulers: env_vars::var(env_name!("ENABLE_SCHEDULERS"))
                .unwrap_or_else(|_| "true".into())
                .parse()
                .unwrap_or(true),
            demo_mode: env_vars::var(env_name!("DEMO_MODE"))
                .unwrap_or_else(|_| "false".into())
                .parse()
                .unwrap_or(false),
            self_hosted: mode.self_hosted(),
            mode,
            smtp_configured: smtp.can_send(),
            passkeys_enabled: env_vars::var(env_name!("PASSKEYS_ENABLED"))
                .unwrap_or_else(|_| "true".into())
                .parse()
                .unwrap_or(true),
            password_auth_enabled: env_vars::var(env_name!("PASSWORD_AUTH_ENABLED"))
                .unwrap_or_else(|_| "true".into())
                .parse()
                .unwrap_or(true),
            google_oauth_client_id: env_vars::var(env_name!("GOOGLE_OAUTH_CLIENT_ID")).ok(),
            google_oauth_client_secret: env_vars::var(env_name!("GOOGLE_OAUTH_CLIENT_SECRET")).ok(),
            webauthn_rp_id: env_vars::var(env_name!("WEBAUTHN_RP_ID")).unwrap_or_else(|_| {
                // Infer from FRONTEND_URL, matching Python backend behavior
                let frontend = env_vars::var(env_name!("FRONTEND_URL"))
                    .unwrap_or_else(|_| "http://localhost:5173".into());
                url::Url::parse(&frontend)
                    .ok()
                    .and_then(|u| u.host_str().map(String::from))
                    .unwrap_or_else(|| "localhost".into())
            }),
            webauthn_rp_name: env_vars::var(env_name!("WEBAUTHN_RP_NAME"))
                .unwrap_or_else(|_| "Kyomi".into()),
            frontend_url: env_vars::var(env_name!("FRONTEND_URL"))
                .unwrap_or_else(|_| "http://localhost:5173".into()),
            base_url: env_vars::var(env_name!("BASE_URL"))
                .unwrap_or_else(|_| "http://localhost:8003".into()),
            anthropic_api_key: env_vars::var(env_name!("ANTHROPIC_API_KEY")).ok(),
            llm_provider: env_vars::var(env_name!("LLM_PROVIDER")).ok(),
            llm_api_key: env_vars::var(env_name!("LLM_API_KEY")).ok(),
            llm_model: env_vars::var(env_name!("LLM_MODEL")).ok(),
            llm_base_url: env_vars::var(env_name!("LLM_BASE_URL")).ok(),
            llm_context_window: context_window_from(|k| env_vars::var(k).ok()),
            llm_title_model: env_vars::var(env_name!("LLM_TITLE_MODEL")).ok(),
            llm_compaction: crate::llm_compaction::from_env(|k| env_vars::var(k).ok()),
            llm_sampling: llm_sampling_from_env(),
            llm_watch: crate::watch_llm::watch_llm_from_env(|k| env_vars::var(k).ok())
                .unwrap_or_else(|e| panic!("{e}")),

            web_tools: crate::web_tools::WebToolsSettings::from_env(),
            stripe_secret_key: env_vars::var(env_name!("STRIPE_SECRET_KEY")).ok(),
            stripe_publishable_key: env_vars::var(env_name!("STRIPE_PUBLISHABLE_KEY")).ok(),
            stripe_webhook_secret: env_vars::var(env_name!("STRIPE_WEBHOOK_SECRET")).ok(),
            slack_client_id: env_vars::var(env_name!("SLACK_CLIENT_ID")).ok(),
            slack_client_secret: env_vars::var(env_name!("SLACK_CLIENT_SECRET")).ok(),
            slack_signing_secret: env_vars::var(env_name!("SLACK_SIGNING_SECRET")).ok(),
            slack_feedback_webhook_url: env_vars::var(env_name!("SLACK_FEEDBACK_WEBHOOK_URL")).ok(),
            slack_bot_token: env_vars::var(env_name!("SLACK_BOT_TOKEN")).ok(),
            slack_feedback_channel_id: env_vars::var(env_name!("SLACK_FEEDBACK_CHANNEL_ID")).ok(),
            trakkt_api_token: env_vars::var(env_name!("TRAKKT_API_TOKEN")).ok(),
            trakkt_api_url: env_vars::var(env_name!("TRAKKT_API_URL"))
                .unwrap_or_else(|_| "https://trakkt.app".into()),
            trakkt_feedback_team_key: env_vars::var(env_name!("TRAKKT_FEEDBACK_TEAM_KEY")).ok(),
            support_email: env_vars::var(env_name!("SUPPORT_EMAIL"))
                .ok()
                .filter(|v| !v.trim().is_empty())
                .unwrap_or_else(|| "support@kyomi.ai".into()),
            support_email_set: env_vars::var(env_name!("SUPPORT_EMAIL"))
                .is_ok_and(|v| !v.trim().is_empty()),
            vapid_private_key: env_vars::var(env_name!("VAPID_PRIVATE_KEY")).ok(),
            vapid_contact: env_vars::var(env_name!("VAPID_CONTACT")).ok(),
            analytics_signing_secret: env_vars::var(env_name!("ANALYTICS_SIGNING_SECRET"))
                .unwrap_or_default(),
            analytics_clickhouse_host: env_vars::var(env_name!("ANALYTICS_CLICKHOUSE_HOST"))
                .unwrap_or_else(|_| "localhost".into()),
            analytics_clickhouse_port: env_vars::var(env_name!("ANALYTICS_CLICKHOUSE_PORT"))
                .unwrap_or_else(|_| "8123".into())
                .parse()
                .expect("ANALYTICS_CLICKHOUSE_PORT must be a valid u16"),
            analytics_clickhouse_password: env_vars::var(env_name!("ANALYTICS_CLICKHOUSE_PASSWORD"))
                .unwrap_or_default(),
            analytics_clickhouse_secure: env_vars::var(env_name!("ANALYTICS_CLICKHOUSE_SECURE"))
                .map(|v| v == "true" || v == "1")
                .unwrap_or(false),
            connect_jwt_private_key: env_vars::var(env_name!("CONNECT_JWT_PRIVATE_KEY")).ok(),
            connect_url: env_vars::var(env_name!("CONNECT_URL"))
                .unwrap_or_else(|_| "wss://connect.kyomi.ai/v1".into()),
            workspace_secrets_key: env_vars::var(env_name!("WORKSPACE_SECRETS_KEY"))
                .ok()
                .filter(|v| !v.is_empty()),
        }
    }

    /// Load configuration for tests with sensible defaults.
    ///
    /// Available under `#[cfg(test)]` and the `test-helpers` feature (for
    /// integration tests in dependent crates).
    #[cfg(any(test, feature = "test-helpers"))]
    pub fn test_config() -> Self {
        // base64url-encoded 32-byte key for test encryption
        // Decoded: "test-aes-key-for-unit-tests!!!!!" (32 bytes)
        const TEST_ENCRYPTION_KEY_B64: &str = "dGVzdC1hZXMta2V5LWZvci11bml0LXRlc3RzISEhISE=";

        Self {
            // KYO-242: derives a private per-worktree database by default
            // instead of hardcoding the shared `kyomi_test` database, so
            // this stays in agreement with `test_db::connect_test_pool()`
            // (an explicit `DATABASE_URL` still overrides both).
            database_url: crate::test_db::test_database_url(),
            redis_url: env_vars::var(env_name!("REDIS_URL")).ok(),
            jwt_secret: env_vars::var(env_name!("JWT_SECRET_KEY"))
                .unwrap_or_else(|_| "test-jwt-secret-not-for-production".into()),
            encryption_key: env_vars::var(env_name!("ENCRYPTION_KEY"))
                .unwrap_or_else(|_| TEST_ENCRYPTION_KEY_B64.into()),
            port: 0, // random port for tests
            client_ip_header: None,
            enable_schedulers: false,
            demo_mode: false,
            self_hosted: false,
            mode: KyomiMode::Saas,
            smtp_configured: false,
            passkeys_enabled: true,
            password_auth_enabled: true,
            google_oauth_client_id: Some("test-google-client-id".into()),
            google_oauth_client_secret: Some("test-google-client-secret".into()),
            webauthn_rp_id: "localhost".into(),
            webauthn_rp_name: "Kyomi Test".into(),
            frontend_url: "http://localhost:5173".into(),
            base_url: "http://localhost:8003".into(),
            anthropic_api_key: Some("test-anthropic-key".into()),
            llm_provider: None,
            llm_api_key: None,
            llm_model: None,
            llm_base_url: None,
            llm_context_window: 0,
            llm_title_model: None,
            llm_compaction: crate::llm_compaction::LlmCompactionSettings::default(),
            llm_sampling: crate::llm_sampling::LlmSamplingSettings::default(),
            llm_watch: crate::watch_llm::WatchLlmSettings::default(),

            web_tools: crate::web_tools::WebToolsSettings::default(),
            stripe_secret_key: None,
            stripe_publishable_key: None,
            stripe_webhook_secret: None,
            slack_client_id: None,
            slack_client_secret: None,
            slack_signing_secret: None,
            slack_feedback_webhook_url: None,
            slack_bot_token: None,
            slack_feedback_channel_id: None,
            trakkt_api_token: None,
            trakkt_api_url: "https://trakkt.app".into(),
            trakkt_feedback_team_key: None,
            support_email: "support@kyomi.ai".into(),
            support_email_set: false,
            vapid_private_key: None,
            vapid_contact: None,
            analytics_signing_secret: "test-analytics-signing-secret".into(),
            analytics_clickhouse_host: "localhost".into(),
            analytics_clickhouse_port: 8123,
            analytics_clickhouse_password: "test-clickhouse-password".into(),
            analytics_clickhouse_secure: false,
            connect_jwt_private_key: None,
            connect_url: "wss://localhost:8003/connect/v1".into(),
            workspace_secrets_key: None,
        }
    }

}

impl Config {
    /// Returns true if the server is running in personal (desktop) mode.
    pub fn is_personal(&self) -> bool {
        self.mode == KyomiMode::Personal
    }

    /// Where operator notices that carry people's data are emailed, if
    /// anywhere. Kyomi Cloud uses `support_email` (with its default); a
    /// self-hosted server only sends when the operator set `SUPPORT_EMAIL`,
    /// so it never mails its users' data to Kyomi by default.
    pub fn admin_notice_email(&self) -> Option<&str> {
        if !self.self_hosted || self.support_email_set {
            Some(&self.support_email)
        } else {
            None
        }
    }

    /// Returns true if SMTP is configured (account emails and alerts enabled).
    pub fn smtp_configured(&self) -> bool {
        self.smtp_configured
    }

    /// Whether email can be sent from here: Cloud always can, a self-hosted or
    /// personal server needs its own SMTP server configured.
    pub fn can_send_email(&self) -> bool {
        !self.self_hosted || self.smtp_configured
    }

    /// Returns true if Slack integration is configured (client ID + secret present).
    pub fn slack_configured(&self) -> bool {
        self.slack_client_id.is_some() && self.slack_client_secret.is_some()
    }

    /// Record a context window fetched from the provider's model list API. An
    /// explicit `LLM_CONTEXT_WINDOW` is never overwritten.
    pub fn apply_fetched_context_window(&mut self, tokens: u32) {
        if self.llm_context_window == 0 {
            self.llm_context_window = tokens;
        }
    }

    /// Returns true if an LLM provider is configured (AI features available).
    pub fn llm_configured(&self) -> bool {
        self.anthropic_api_key.is_some() || self.llm_api_key.is_some()
    }
}

/// Read one optional setting through `get` and parse it; an invalid value
/// aborts startup with the variable name rather than being silently ignored.
/// An empty value is treated as unset.
fn optional_parsed<T>(
    get: &impl Fn(EnvName) -> Option<String>,
    key: EnvName,
    parse: fn(&str) -> Result<T, crate::llm_sampling::InvalidSetting>,
) -> Option<T> {
    match get(key) {
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => Some(parse(&raw).unwrap_or_else(|e| panic!("{key}: {e}"))),
        None => None,
    }
}

/// `CLIENT_IP_HEADER`: the header carrying each visitor's address, or `None`
/// for the built-in `X-Real-IP` / `X-Forwarded-For` / connection-address order.
///
/// Takes an explicit lookup so tests can cover unset, valid and invalid values
/// without touching the process environment. Only `NotPresent` is unset; an
/// empty or non-UTF-8 value is an invalid header name and aborts startup
/// naming the variable.
fn client_ip_header_from(
    get: impl Fn(EnvName) -> Result<String, env::VarError>,
) -> Option<HeaderName> {
    match get(env_name!("CLIENT_IP_HEADER")) {
        Err(env::VarError::NotPresent) => None,
        Err(env::VarError::NotUnicode(_)) => panic!(
            "CLIENT_IP_HEADER: value is not valid UTF-8 and is not a valid HTTP header name; \
             set it to the header your proxy overwrites with the visitor's address \
             (for example CF-Connecting-IP), or leave it unset"
        ),
        Ok(raw) => match HeaderName::from_bytes(raw.as_bytes()) {
            Ok(name) => Some(name),
            Err(_) => panic!(
                "CLIENT_IP_HEADER: {raw:?} is not a valid HTTP header name; set it to the header \
                 your proxy overwrites with the visitor's address (for example CF-Connecting-IP), \
                 or leave it unset"
            ),
        },
    }
}

/// `LLM_CONTEXT_WINDOW` in tokens; unset or empty means 0 (use the provider's
/// per-model window). An invalid value aborts startup naming the variable.
fn context_window_from(get: impl Fn(EnvName) -> Option<String>) -> u32 {
    match get(env_name!("LLM_CONTEXT_WINDOW")) {
        Some(raw) if !raw.trim().is_empty() => raw
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or_else(|| panic!("LLM_CONTEXT_WINDOW: expected a positive integer, got {raw:?}")),
        _ => 0,
    }
}

fn llm_sampling_from_env() -> crate::llm_sampling::LlmSamplingSettings {
    llm_sampling_from(|k| env_vars::var(k).ok())
}

/// Build the instance LLM tuning from a variable lookup (the process
/// environment in production; a map in tests).
fn llm_sampling_from(get: impl Fn(EnvName) -> Option<String>) -> crate::llm_sampling::LlmSamplingSettings {
    use crate::llm_sampling::parse_reasoning_effort as effort;
    // Temperature is passed through as set (no validation); empty text is unset.
    let temp = |key: EnvName| {
        get(key)
            .filter(|raw| !raw.trim().is_empty())
            .inspect(|raw| crate::llm_sampling::warn_if_legacy_omit(key.as_str(), Some(raw)))
            .map(|raw| crate::llm_sampling::temperature_value(&raw))
    };
    for key in [
        env_name!("LLM_REASONING_EFFORT"),
        env_name!("LLM_TITLE_REASONING_EFFORT"),
        env_name!("LLM_WATCH_REASONING_EFFORT"),
    ] {
        crate::llm_sampling::warn_if_legacy_omit(key.as_str(), get(key).as_deref());
    }
    crate::llm_sampling::LlmSamplingSettings {
        reasoning_effort: optional_parsed(&get, env_name!("LLM_REASONING_EFFORT"), effort),
        title_reasoning_effort: optional_parsed(&get, env_name!("LLM_TITLE_REASONING_EFFORT"), effort),
        watch_reasoning_effort: optional_parsed(&get, env_name!("LLM_WATCH_REASONING_EFFORT"), effort),
        temperature: temp(env_name!("LLM_TEMPERATURE")),
        title_temperature: temp(env_name!("LLM_TITLE_TEMPERATURE")),
        watch_temperature: temp(env_name!("LLM_WATCH_TEMPERATURE")),
    }
}

fn required_env(key: EnvName) -> String {
    require_non_empty(key.as_str(), env_vars::var(key).ok())
}

/// A required variable must be set and non-empty. An empty value is rejected
/// at startup because an empty `JWT_SECRET_KEY` cannot sign or verify tokens
/// (jsonwebtoken refuses it), which would otherwise fail every login at
/// runtime instead of at boot.
fn require_non_empty(key: &str, value: Option<String>) -> String {
    match value {
        None => panic!("{key} environment variable is required"),
        Some(v) if v.is_empty() => panic!("{key} environment variable must not be empty"),
        Some(v) => v,
    }
}

/// Resolve this process's identity for owning `chat_messages` rows that are
/// `in_progress` (KYO-493's `owner_instance` column — see
/// `kyomi_auth::chat_service::prepare_chat_dispatch`).
///
/// Called exactly once, at server startup (`apps/server/src/main.rs`,
/// building `AppState`) — not lazily on a caller's first chat message — so
/// that a misconfigured `HOSTNAME` fails the server at boot instead of
/// panicking mid-request. The result is stored on `AppState`/`ServerContext`
/// for `send_chat_message` (and, later, KYO-493 Phase 4's startup sweep) to
/// read; nothing else in this crate re-derives it, and `HOSTNAME` is read
/// from the environment exactly here — never a second time.
///
/// - **SaaS and self-hosted (server) modes:** `"{hostname}:{port}"`. Both
///   Kubernetes and Docker set `HOSTNAME` automatically to the pod/container
///   name, but `HOSTNAME` alone collides on a single dev machine running
///   several server processes against the same Postgres on the same host —
///   dev.kyomi.ai on `:3000` plus per-worktree verifier servers on
///   `:3100+`. Appending `port` (`Config::port`, i.e. the same `PORT` this
///   process is actually listening on — read from nowhere else) makes the
///   identity unique per process while staying stable across restarts of
///   *that same* instance, which the later stuck-row sweep (KYO-493 Phase 4)
///   needs: a restart must recognize its own prior `in_progress` rows, not
///   treat every restart as a brand-new, indistinguishable owner. It also
///   still differs correctly between real Kubernetes pods (different `hostname`,
///   typically the same `port`). A missing `hostname` is not a
///   degraded-but-usable case to paper over with an invented name —
///   inventing one would make every row from this process indistinguishable
///   from every other unconfigured process's rows, which defeats the
///   column's entire purpose. So this panics instead, exactly like
///   [`required_env`] does for the handful of env vars this module already
///   treats as mandatory.
/// - **Personal (desktop) mode:** [`Config::is_personal`] is a structural,
///   compile-time-knowable deployment fact, not an ambient environment
///   accident, and personal mode is by definition a single local process —
///   never more than one instance that could contend for a row, so `port`
///   is irrelevant. A fixed literal, `"desktop"`, is therefore the correct
///   identity for it, not a fallback for a value that happens to be
///   missing.
///
/// Pure — takes `hostname` as an explicit parameter rather than reading
/// `env::var` itself — per
/// `docs/standards/testing/a-tests-verdict-must-not-depend-on-the-ambient-environment.md`
/// ("prefer a parameter over a lookup"), so the personal-vs-server branch,
/// the `"{hostname}:{port}"` format, and the panic condition are all
/// unit-testable without depending on whatever the process environment
/// happens to hold.
pub fn resolve_process_instance(config: &Config, hostname: Option<&str>, port: u16) -> String {
    if config.is_personal() {
        "desktop".to_string()
    } else {
        let hostname = hostname.unwrap_or_else(|| {
            panic!(
                "HOSTNAME environment variable is required outside personal mode — it \
                 identifies this process as the owner of in_progress chat_messages rows \
                 (owner_instance). Kubernetes and Docker set it automatically; if this \
                 process runs as neither, set HOSTNAME explicitly."
            )
        });
        format!("{hostname}:{port}")
    }
}

#[cfg(test)]
mod tests;
