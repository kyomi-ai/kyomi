// SPDX-License-Identifier: AGPL-3.0-or-later

//! The one place the workspace reads environment variables, and the list of which
//! of them are Kyomi's secrets.
//!
//! Local coding agents started by the desktop app must never receive Kyomi's server
//! secrets (database URL, encryption key, JWT secret, API tokens, ...). The agent's
//! environment is built from the user's own, minus every name in [`SECRET`]. That is
//! only sound if the list is complete, so completeness is enforced mechanically:
//!
//! - every variable name is written as [`env_name!`]`("NAME")`, an [`EnvName`] built
//!   from a string literal (the macro takes `$name:literal`);
//! - [`var`] and [`var_os`] are the only way workspace code reads a variable; the
//!   workspace `clippy.toml` bans `std::env::var` and `std::env::var_os`;
//! - `tests/env_vars_classified.rs` scans every workspace source file and fails on
//!   any `std::env::var`, `var_os`, `vars` or `vars_os` read (or an import, alias or
//!   glob of one) outside this file, on `EnvName::__new` or an `env_name!` alias, on
//!   `env_vars::vars_os` outside `kyomi-acp/src/env.rs`, on an `env_name!` whose
//!   argument is not a string literal, and on an `env_name!` literal that is not in
//!   exactly one of [`SECRET`] and [`PASSED`].
//!
//! A new environment read therefore cannot land without being classified.

use std::env::VarError;
use std::ffi::{OsStr, OsString};

/// The name of an environment variable, built from a string literal by [`env_name!`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EnvName(&'static str);

impl EnvName {
    /// Do not call this: use [`env_name!`]. It is public only because a `macro_rules!`
    /// macro expands in the calling crate; the scan test fails on any other use.
    #[doc(hidden)]
    pub const fn __new(name: &'static str) -> Self {
        Self(name)
    }

    pub const fn as_str(self) -> &'static str {
        self.0
    }
}

impl std::fmt::Display for EnvName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// `env_name!("DATABASE_URL")`: an [`EnvName`] from a string literal. Anything that is
/// not a literal does not compile, so a name cannot be built at run time.
#[macro_export]
macro_rules! env_name {
    ($name:literal) => {
        $crate::env_vars::EnvName::__new($name)
    };
}

/// Reads a variable. Same result as `std::env::var`.
pub fn var(name: EnvName) -> Result<String, VarError> {
    match var_os(name) {
        Some(value) => value.into_string().map_err(VarError::NotUnicode),
        None => Err(VarError::NotPresent),
    }
}

/// Reads a variable without requiring it to be UTF-8.
///
/// Names are matched exactly on Unix and ignoring ASCII case on Windows, as the
/// platform's own lookup does (the environment there holds `Path`, not `PATH`). A
/// non-Unicode name matches nothing on Windows.
///
/// This walks the environment, which copies each entry, instead of calling `getenv`:
/// the workspace `clippy.toml` bans `std::env::var_os` so that this function is the one
/// way in. The reads that matter are startup configuration and a few per-request
/// settings; none is a tight loop.
pub fn var_os(name: EnvName) -> Option<OsString> {
    std::env::vars_os()
        .find(|(key, _)| names_match(key, name.0))
        .map(|(_, value)| value)
}

/// Whether an environment variable's actual key matches `name`: exact on Unix and
/// ignoring ASCII case on Windows, where the environment holds `Path`, not `PATH`.
pub fn names_match(key: &OsStr, name: &str) -> bool {
    #[cfg(unix)]
    {
        key == OsStr::new(name)
    }
    #[cfg(windows)]
    {
        key.to_str().is_some_and(|key| key.eq_ignore_ascii_case(name))
    }
}

/// Every variable of the environment, as `std::env::vars_os`. For code that must see
/// all of it (the launch snapshot of the desktop app); it is the only such function.
pub fn vars_os() -> std::env::VarsOs {
    std::env::vars_os()
}

/// Variables that hold a server secret or credential of Kyomi's, or a URL that can
/// carry one. They are removed from the environment of every local agent process.
///
/// Every name read anywhere in the workspace is in exactly one of this list and
/// [`PASSED`]; `tests/env_vars_classified.rs` enforces it.
pub const SECRET: &[&str] = &[
    "ANALYTICS_CLICKHOUSE_PASSWORD",
    "ANALYTICS_SIGNING_SECRET",
    "CONNECT_JWT_PRIVATE_KEY",
    "DATABASE_URL",
    "ENCRYPTION_KEY",
    "GOOGLE_OAUTH_CLIENT_SECRET",
    "JWT_SECRET_KEY",
    "KYO973_LIVE_ANTHROPIC_KEY",
    "KYO973_LIVE_OPENROUTER_KEY",
    "KYOMI_CHAT_BINDING",
    "KYOMI_TEST_REDIS_URL",
    "LLM_API_KEY",
    "LLM_WATCH_API_KEY",
    "MCP_CONNECTION_OAUTH_CLIENTS_JSON",
    "MICROSOFT_OAUTH_CLIENT_SECRET",
    "REDIS_URL",
    "SAMPLE_CLICKHOUSE_PASSWORD",
    "SLACK_BOT_TOKEN",
    "SLACK_CLIENT_SECRET",
    "SLACK_FEEDBACK_WEBHOOK_URL",
    "SLACK_SIGNING_SECRET",
    "SMTP_PASSWORD",
    "STRIPE_SECRET_KEY",
    "STRIPE_WEBHOOK_SECRET",
    "TRAKKT_API_TOKEN",
    "VAPID_PRIVATE_KEY",
    "WEB_FETCH_API_KEY",
    "WEB_FETCH_OPTIONS",
    "WEB_SEARCH_API_KEY",
    "WEB_SEARCH_OPTIONS",
    "WORKSPACE_SECRETS_KEY",
];

/// Variables that carry settings or the user's own values rather than Kyomi's secrets.
/// They are passed to agents unchanged. `ANTHROPIC_API_KEY` is here on purpose: it is
/// the user's own provider key, which agents such as Claude Code read.
pub const PASSED: &[&str] = &[
    "ACP_TEST_AUTH_DELAY_MS",
    "ACP_TEST_AUTH_REQUIRED",
    "ACP_TEST_AUTH_STATUS",
    "ACP_TEST_ENV_DUMP",
    "ACP_TEST_EXIT_AFTER_RESPONSE",
    "ACP_TEST_OPTIONS",
    "ACP_TEST_PROMPT_AUTH_REQUIRED",
    "ACP_TEST_PROTOCOL_VERSION",
    "ACP_TEST_RECORD_DIR",
    "ACP_TEST_SCRIPT",
    "ACP_TEST_SIGNED_IN_FILE",
    "ACP_TEST_START_DELAY_MS",
    "ACP_TEST_TERMINAL_AUTH",
    "AI_BUDGET_PER_USER",
    "AI_BUNDLE_CREDIT_USD",
    "ANALYTICS_BUNDLE_CREDIT_EVENTS",
    "ANALYTICS_CLICKHOUSE_HOST",
    "ANALYTICS_CLICKHOUSE_PORT",
    "ANALYTICS_CLICKHOUSE_SECURE",
    "ANTHROPIC_API_KEY",
    "BASE_URL",
    "CARGO_MANIFEST_DIR",
    "CLIENT_IP_HEADER",
    "CLOUDSDK_CONFIG",
    "CONNECT_OWNER_RECOVERY_DIR",
    "CONNECT_URL",
    "CONTRACT_TEST_BASE_URL",
    "DATA_DIR",
    "DEMO_MODE",
    "DOCS_DIR",
    "ENABLE_SCHEDULERS",
    "FRONTEND_URL",
    "GCE_METADATA_HOST",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_OAUTH_CLIENT_ID",
    "HOSTNAME",
    "KYO973_LIVE_OPENROUTER_MODEL",
    "KYO973_LIVE_OUT_DIR",
    "KYOMI_CRASH_OWNER_FIXTURE_DIR",
    "KYOMI_DESKTOP_DEVTOOLS",
    "KYOMI_ENV_VARS_TEST_BYTES",
    "KYOMI_ENV_VARS_TEST_CHILD",
    "KYOMI_ENV_VARS_TEST_SURELY_UNSET",
    "KYOMI_LOW_FD_HELPER",
    "KYOMI_MCP_URL",
    "KYOMI_MODE",
    "KYOMI_PROCESS_TEST_AGENT",
    "KYOMI_REAPER_TEST_SLEEP",
    "KYOMI_REAPER_TEST_WRITER_DIR",
    "KYOMI_REQUIRE_POSTGRES_TESTS",
    "KYOMI_STAND_IN_DIR",
    "KYOMI_TEST_ENV_GUARD_DOUBLE",
    "KYOMI_TEST_ENV_GUARD_PRIOR",
    "KYOMI_TEST_ENV_GUARD_UNSET",
    "KYOMI_TEST_REDIS_CONTAINER",
    "KYOMI_TEST_REDIS_DOWNTIME_SECS",
    "KYOMI_TLS_PROVIDER_TEST",
    "LLM_BASE_URL",
    "LLM_COMPACTION_FRACTION",
    "LLM_COMPACTION_THRESHOLD",
    "LLM_CONTEXT_WINDOW",
    "LLM_MODEL",
    "LLM_PROVIDER",
    "LLM_REASONING_EFFORT",
    "LLM_TEMPERATURE",
    "LLM_TITLE_MODEL",
    "LLM_TITLE_REASONING_EFFORT",
    "LLM_TITLE_TEMPERATURE",
    "LLM_WATCH_BASE_URL",
    "LLM_WATCH_BATCH_ON_FAILURE",
    "LLM_WATCH_BATCH_WINDOW_MINUTES",
    "LLM_WATCH_MODE",
    "LLM_WATCH_MODEL",
    "LLM_WATCH_PROVIDER",
    "LLM_WATCH_REASONING_EFFORT",
    "LLM_WATCH_TEMPERATURE",
    "LOG_LLM_CONTEXT",
    "MICROSOFT_OAUTH_CLIENT_ID",
    "PASSKEYS_ENABLED",
    "PASSWORD_AUTH_ENABLED",
    "PATH",
    "PORT",
    "PUSH_ALLOWED_ENDPOINT_HOSTS",
    "SAMPLE_CLICKHOUSE_DATABASE",
    "SAMPLE_CLICKHOUSE_HOST",
    "SAMPLE_CLICKHOUSE_PORT",
    "SAMPLE_CLICKHOUSE_SECURE",
    "SAMPLE_CLICKHOUSE_USER",
    "SELF_HOSTED",
    "SHARED_CONSTANTS_PATH",
    "SLACK_CLIENT_ID",
    "SLACK_FEEDBACK_CHANNEL_ID",
    "SMTP_FROM_EMAIL",
    "SMTP_FROM_NAME",
    "SMTP_HOST",
    "SMTP_PORT",
    "SMTP_USER",
    "STRIPE_AI_BUNDLE",
    "STRIPE_ANALYTICS_BUNDLE",
    "STRIPE_CLOUD_MONTHLY",
    "STRIPE_PUBLISHABLE_KEY",
    "SUPPORT_EMAIL",
    "TRAKKT_API_URL",
    "TRAKKT_FEEDBACK_TEAM_KEY",
    "USER",
    "VAPID_CONTACT",
    "WEBAUTHN_RP_ID",
    "WEBAUTHN_RP_NAME",
    "WEB_FETCH_ALLOWED_DOMAINS",
    "WEB_FETCH_BASE_URL",
    "WEB_FETCH_BLOCKED_DOMAINS",
    "WEB_FETCH_PROVIDER",
    "WEB_SEARCH_BASE_URL",
    "WEB_SEARCH_PROVIDER",
    "WEB_TOOLS_FETCHES_PER_TURN",
    "WEB_TOOLS_GLOBAL_MONTHLY_CAP",
    "WEB_TOOLS_SEARCHES_PER_TURN",
    "WEB_TOOLS_UNATTENDED",
    "WEB_TOOLS_WORKSPACE_MONTHLY_CAP",
    "__NONEXISTENT_TEST_VAR__",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn var_reads_what_std_reads() {
        // PATH is set in every test environment.
        let ours = var(env_name!("PATH")).expect("PATH is set");
        assert_eq!(Some(ours), std::env::vars().find(|(k, _)| k == "PATH").map(|(_, v)| v));
    }

    #[test]
    fn a_missing_variable_is_not_present() {
        assert_eq!(
            var(env_name!("KYOMI_ENV_VARS_TEST_SURELY_UNSET")),
            Err(VarError::NotPresent)
        );
        assert_eq!(var_os(env_name!("KYOMI_ENV_VARS_TEST_SURELY_UNSET")), None);
    }

    #[test]
    fn names_match_the_way_the_platform_does() {
        assert!(names_match(OsStr::new("PATH"), "PATH"));
        assert!(!names_match(OsStr::new("PATHS"), "PATH"));
        #[cfg(windows)]
        assert!(names_match(OsStr::new("Path"), "PATH"));
        #[cfg(unix)]
        assert!(!names_match(OsStr::new("Path"), "PATH"));
    }

    #[cfg(unix)]
    #[test]
    fn a_non_utf8_value_is_reported_as_such() {
        use std::os::unix::ffi::OsStringExt;
        // Run in a child process: setting a variable in a test process races with
        // other threads reading the environment.
        if var_os(env_name!("KYOMI_ENV_VARS_TEST_CHILD")).is_some() {
            let error = var(env_name!("KYOMI_ENV_VARS_TEST_BYTES")).expect_err("not unicode");
            assert!(matches!(error, VarError::NotUnicode(_)));
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args(["--exact", "env_vars::tests::a_non_utf8_value_is_reported_as_such"])
            .env("KYOMI_ENV_VARS_TEST_CHILD", "1")
            .env(
                "KYOMI_ENV_VARS_TEST_BYTES",
                OsString::from_vec(vec![b'a', 0xff, b'b']),
            )
            .status()
            .expect("run child");
        assert!(status.success());
    }
}
