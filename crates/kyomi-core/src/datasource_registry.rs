// SPDX-License-Identifier: AGPL-3.0-or-later

//! Datasource type registry — static metadata for all supported datasource types.
//!
//! Mirrors the Python `DatasourceTypeRegistry` + `DatasourceTypeMetadata` +
//! `AuthModeConfig` from `datasources/registry.py` and `datasources/auth_modes.py`.
//!
//! The Rust version is a static registry (match-based) rather than a runtime
//! self-registration pattern, since all types are known at compile time.

use std::collections::HashMap;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// DatasourceType — re-exported from kyomi-connect-protocol
// ---------------------------------------------------------------------------

pub use kyomi_connect_protocol::types::DatasourceType;

/// All variants in the canonical order (matches Python's list).
const ALL_TYPES: [DatasourceType; 10] = [
    DatasourceType::BigQuery,
    DatasourceType::ClickHouse,
    DatasourceType::Snowflake,
    DatasourceType::Databricks,
    DatasourceType::Redshift,
    DatasourceType::Postgres,
    DatasourceType::MySQL,
    DatasourceType::SqlServer,
    DatasourceType::Synapse,
    DatasourceType::FlareDb,
];

// ---------------------------------------------------------------------------
// AuthModeConfig
// ---------------------------------------------------------------------------

/// Authentication mode configuration for a datasource type.
///
/// Contains credential-routing and UI metadata. The datasource types endpoint
/// projects the UI fields into its `AuthModeOption` DTO.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthModeConfig {
    // === Identity ===
    /// Internal identifier matching `connection_config.auth_mode`
    /// (e.g., `"password"`, `"kyomi_oauth"`, `"service_account"`).
    pub mode_id: String,

    /// Human-readable name shown in UI
    /// (e.g., `"Password"`, `"Google OAuth (Kyomi)"`).
    pub display_name: String,

    /// Brief description for UI tooltips
    /// (e.g., `"Authenticate with database username and password"`).
    pub description: String,

    // === Credential Type Configuration ===
    /// Category of credentials for routing logic.
    ///
    /// Values: `"password"`, `"oauth_global"`, `"oauth_per_datasource"`,
    /// `"service_account"`, `"application_default"`, `"token"`, `"keypair"`,
    /// `"none"`.
    pub credential_type: String,

    /// OAuth provider name if applicable (e.g., `"google"`, `"snowflake"`, `"microsoft"`).
    pub oauth_provider: Option<String>,

    /// `true` if uses app-level OAuth (`User.oauth_data`),
    /// `false` for enterprise OAuth (per-datasource tokens).
    pub oauth_global: bool,

    // === Scope Configuration ===
    /// Where credentials are stored/managed.
    ///
    /// Values: `"user"` (per-user), `"workspace"` (connection_config),
    /// `"global_oauth"` (User.oauth_data).
    pub credential_scope: String,

    /// Which table tracks the user's enabled preference.
    ///
    /// Values: `"credential"` (UserDatasourceCredential.enabled),
    /// `"preference"` (UserDatasourcePreference.enabled).
    pub preference_tracking: String,

    // === Field Configuration ===
    /// Credential field names required from users (e.g., `["username", "password"]`).
    ///
    /// **Not the same thing as [`Self::connection_config_fields`] below** —
    /// this list is *per-user credential* fields (`username`, `password`,
    /// `oauth_token`, ...), stored in `UserDatasourceCredential.credentials`
    /// or `user_datasource_credentials.credentials`, scoped to the
    /// requesting user. It is never written to the workspace-level
    /// `connection_config` JSON blob on `datasource_configs`. KYO-702's
    /// root cause was exactly this confusion: a ticket assumed this field
    /// already tracked `connection_config` ownership, and it never did.
    ///
    /// Read by `shared_credential_status` (KYO-518), which validates the
    /// `shared_<field>` keys holding a mode's shared credential. KYO-332
    /// removed this field as unused; it gained its first consumer here, so
    /// "no reader" is not by itself a reason to delete it again — remove it
    /// only alongside the shared-credential readiness check that reads it.
    pub credential_fields: Vec<String>,

    /// `connection_config` keys this auth mode owns — i.e. the keys
    /// `build_connection_config` (kyomi-ui) writes only when this mode is
    /// active, and that a switch to a *different* mode must not leave
    /// behind (KYO-702).
    ///
    /// This is workspace-level `connection_config` on `datasource_configs`,
    /// not a per-user credential. A field can appear in no mode, one mode, or (if
    /// two modes both write it, e.g. Synapse's `tenant_id`) more than one
    /// mode's list — this list only needs to name fields that are
    /// mode-*exclusive*, since [`DatasourceTypeMetadata::inactive_auth_mode_connection_config_fields`]
    /// keeps a field owned by two modes whenever either is active.
    ///
    /// Empty for every auth mode whose credentials live entirely in the
    /// per-user `credentials` map or nowhere at all (`password`, `token`,
    /// `keypair`, `none`, Synapse's `service_principal`).
    pub connection_config_fields: Vec<String>,

    // === Flags ===
    /// `true` if this is the default auth mode for the datasource.
    pub is_default: bool,

    /// `true` if the explicit shared username/password toggle resolves all
    /// required credential fields through the published provider factory.
    /// Intrinsic workspace service-account auth is independent of this flag.
    pub supports_shared_credentials: bool,

    /// Whether this mode can authenticate a *headless* background catalog-indexing
    /// run. Interactive OAuth modes cannot: there is no user session to complete the
    /// flow. Modes with no credentials at all (`none`) have nothing to store, so the
    /// indexing credential form has nothing to offer.
    ///
    /// Rust-side only — there is no Python counterpart for this field.
    pub supports_headless_indexing: bool,

    /// Whether this mode is offered and accepted on hosted Kyomi Cloud
    /// (KYO-1019). `false` only for BigQuery's `adc` mode: on Kyomi Cloud
    /// Application Default Credentials would resolve to Kyomi's own cloud
    /// identity, so the server refuses `adc` there — see
    /// [`ensure_auth_mode_allowed`].
    pub available_on_kyomi_cloud: bool,
}

impl AuthModeConfig {
    /// Check if this auth mode uses shared/workspace-level authentication.
    ///
    /// Shared auth means users don't provide individual credentials.
    /// Their enabled/disabled preference is tracked in `UserDatasourcePreference`.
    pub fn is_shared_auth(&self) -> bool {
        self.preference_tracking == "preference"
    }

    /// Check if this auth mode requires OAuth authentication.
    pub fn requires_oauth(&self) -> bool {
        self.credential_type == "oauth_global" || self.credential_type == "oauth_per_datasource"
    }

    /// Check if users need to provide their own credentials.
    pub fn requires_user_credentials(&self) -> bool {
        self.credential_scope == "user"
            && matches!(
                self.credential_type.as_str(),
                "password" | "token" | "keypair" | "oauth_per_datasource"
            )
    }
}

// ---------------------------------------------------------------------------
// AuthModeConfig factory functions
// ---------------------------------------------------------------------------
// These mirror the Python factory functions in `datasources/auth_modes.py`.

/// Create a password authentication mode.
///
/// Used by: PostgreSQL, MySQL, ClickHouse, Redshift, SQL Server.
fn password_auth_mode(is_default: bool, supports_shared: bool) -> AuthModeConfig {
    AuthModeConfig {
        mode_id: "password".into(),
        display_name: "Password".into(),
        description: "Authenticate with database username and password".into(),
        credential_type: "password".into(),
        oauth_provider: None,
        oauth_global: false,
        credential_scope: "user".into(),
        preference_tracking: "credential".into(),
        credential_fields: vec!["username".into(), "password".into()],
        connection_config_fields: vec![],
        is_default,
        supports_shared_credentials: supports_shared,
        supports_headless_indexing: true,
        available_on_kyomi_cloud: true,
    }
}

/// Create an enterprise OAuth authentication mode (customer's OAuth client per datasource).
fn enterprise_oauth_auth_mode(
    oauth_provider: &str,
    is_default: bool,
    display_name: Option<&str>,
    description: Option<&str>,
) -> AuthModeConfig {
    let provider_display = match oauth_provider {
        "google" => "Google",
        "microsoft" => "Microsoft",
        "snowflake" => "Snowflake",
        _ => oauth_provider,
    };
    AuthModeConfig {
        mode_id: "enterprise_oauth".into(),
        display_name: display_name
            .map(String::from)
            .unwrap_or_else(|| format!("{provider_display} OAuth (Enterprise)")),
        description: description
            .map(String::from)
            .unwrap_or_else(|| {
                format!("Use your organization's {provider_display} OAuth configuration")
            }),
        credential_type: "oauth_per_datasource".into(),
        oauth_provider: Some(oauth_provider.into()),
        oauth_global: false,
        credential_scope: "user".into(),
        preference_tracking: "credential".into(),
        credential_fields: vec!["oauth_token".into()],
        // Both factories write into the same connection_config keys —
        // build_connection_config (kyomi-ui) gates its "oauth_client_id"/
        // "oauth_client_secret" writes on this exact mode_id for every
        // caller of either factory (BigQuery/Synapse's "enterprise_oauth",
        // Snowflake/Databricks' "oauth").
        connection_config_fields: vec!["oauth_client_id".into(), "oauth_client_secret".into()],
        is_default,
        supports_shared_credentials: false,
        supports_headless_indexing: false,
        available_on_kyomi_cloud: true,
    }
}

/// Create an OAuth authentication mode with `mode_id="oauth"`.
///
/// Similar to enterprise OAuth but uses `mode_id="oauth"` to match frontend
/// schemas (e.g., Snowflake, Databricks).
fn oauth_auth_mode(
    oauth_provider: &str,
    is_default: bool,
    display_name: Option<&str>,
    description: Option<&str>,
) -> AuthModeConfig {
    let provider_display = match oauth_provider {
        "google" => "Google",
        "microsoft" => "Microsoft",
        "snowflake" => "Snowflake",
        "databricks" => "Databricks",
        _ => oauth_provider,
    };
    AuthModeConfig {
        mode_id: "oauth".into(),
        display_name: display_name
            .map(String::from)
            .unwrap_or_else(|| format!("{provider_display} OAuth")),
        description: description
            .map(String::from)
            .unwrap_or_else(|| {
                format!("Authenticate with your {provider_display} account via OAuth")
            }),
        credential_type: "oauth_per_datasource".into(),
        oauth_provider: Some(oauth_provider.into()),
        oauth_global: false,
        credential_scope: "user".into(),
        preference_tracking: "credential".into(),
        credential_fields: vec!["oauth_token".into()],
        // Both factories write into the same connection_config keys —
        // build_connection_config (kyomi-ui) gates its "oauth_client_id"/
        // "oauth_client_secret" writes on this exact mode_id for every
        // caller of either factory (BigQuery/Synapse's "enterprise_oauth",
        // Snowflake/Databricks' "oauth").
        connection_config_fields: vec!["oauth_client_id".into(), "oauth_client_secret".into()],
        is_default,
        supports_shared_credentials: false,
        supports_headless_indexing: false,
        available_on_kyomi_cloud: true,
    }
}

/// Create a service account authentication mode (workspace-level shared auth).
fn service_account_auth_mode(is_default: bool) -> AuthModeConfig {
    AuthModeConfig {
        mode_id: "service_account".into(),
        display_name: "Service Account".into(),
        // KYO-274: the previous copy ("Use a service account for
        // server-side authentication") didn't say who shares it. That's
        // the one fact that actually distinguishes this mode from the
        // per-user password/OAuth modes above — every workspace member
        // authenticates as the same identity — so it belongs in the
        // description, not just in `credential_scope: "workspace"`.
        description: "All users share a service account for automated access".into(),
        credential_type: "service_account".into(),
        oauth_provider: None,
        oauth_global: false,
        credential_scope: "workspace".into(),
        preference_tracking: "preference".into(),
        credential_fields: vec![],
        // BigQuery is this factory's only caller today (verified via
        // `grep -n "service_account_auth_mode(" crates/kyomi-core/src/datasource_registry.rs`)
        // and its driver-facing key is genuinely "service_account_json" —
        // see build_connection_config's "bigquery" arm
        // (kyomi-ui/src/pages/settings/datasources.rs).
        connection_config_fields: vec!["service_account_json".into()],
        is_default,
        // Intrinsic workspace auth uses service_account_json, independently
        // of the explicit shared username/password toggle.
        supports_shared_credentials: false,
        supports_headless_indexing: true,
        available_on_kyomi_cloud: true,
    }
}

/// Create BigQuery's `adc` authentication mode (KYO-1019): the machine's own
/// Google Application Default Credentials.
///
/// Workspace-scoped and shared like `service_account`, but the credential
/// lives on the machine Kyomi runs on, not in `connection_config` — it owns
/// no config key, so switching to `adc` strips `service_account_json` and
/// the OAuth client fields through the existing KYO-702 code
/// ([`AuthModeConfig::connection_config_fields`] is empty). Not available on
/// Kyomi Cloud ([`AuthModeConfig::available_on_kyomi_cloud`] is `false`).
fn application_default_auth_mode() -> AuthModeConfig {
    AuthModeConfig {
        mode_id: "adc".into(),
        display_name: "Use this machine's Google credentials".into(),
        description: "Uses the Google Application Default Credentials of the computer running Kyomi, such as your `gcloud auth application-default login`.".into(),
        credential_type: "application_default".into(),
        oauth_provider: None,
        oauth_global: false,
        credential_scope: "workspace".into(),
        preference_tracking: "preference".into(),
        credential_fields: vec![],
        connection_config_fields: vec![],
        is_default: false,
        supports_shared_credentials: false,
        supports_headless_indexing: true,
        available_on_kyomi_cloud: false,
    }
}

/// Create a token authentication mode (e.g., Databricks personal access token).
fn token_auth_mode(
    is_default: bool,
    token_field: &str,
    display_name: &str,
    description: &str,
    supports_shared: bool,
) -> AuthModeConfig {
    AuthModeConfig {
        mode_id: "token".into(),
        display_name: display_name.into(),
        description: description.into(),
        credential_type: "token".into(),
        oauth_provider: None,
        oauth_global: false,
        credential_scope: "user".into(),
        preference_tracking: "credential".into(),
        credential_fields: vec![token_field.into()],
        connection_config_fields: vec![],
        is_default,
        supports_shared_credentials: supports_shared,
        supports_headless_indexing: true,
        available_on_kyomi_cloud: true,
    }
}

// ---------------------------------------------------------------------------
// Retired auth modes (KYO-704)
// ---------------------------------------------------------------------------

/// Auth mode ids that have been removed from every type's `auth_modes` list,
/// paired with the reason a resolution attempt must report.
///
/// A retired id can still show up in a stored `connection_config.auth_mode`
/// — self-hosted installs, or a stale row nobody has re-saved since the mode
/// was retired — so [`DatasourceTypeMetadata::get_active_auth_mode`] must
/// tell that case apart from "unknown/typo" and from "absent" and fail
/// loudly rather than silently falling through to the default auth mode.
///
/// `kyomi_oauth`: escalated the user's **sign-in** credential to
/// account-wide Google Cloud project-listing scope, with nothing to
/// de-escalate it afterward. Measured against production 2026-09-08: zero
/// BigQuery datasources used it and zero queries ever ran through it — both
/// live rows carry an explicit `service_account`. Removed from BigQuery's
/// `auth_modes` and as its default (KYO-704 phase A); there is no automatic
/// mapping from a `kyomi_oauth` row to a working configuration (it has no
/// `service_account_json`), so the only correct response is to say so.
pub const RETIRED_AUTH_MODES: &[(&str, &str)] = &[(
    "kyomi_oauth",
    "the 'Google OAuth (Kyomi)' auth mode has been retired and no longer \
     resolves to a working configuration — reconfigure this datasource with \
     a service account",
)];

// ---------------------------------------------------------------------------
// Deployment
// ---------------------------------------------------------------------------

/// Where this Kyomi runs, as far as what a datasource may reach or use.
///
/// Kyomi Cloud runs every customer's datasources on Kyomi's own servers, so
/// things that would expose Kyomi's network or identity are refused there (KYO-1027
/// refuses private addresses; the BigQuery ADC design refuses machine
/// credentials). Self-hosted servers and the personal desktop app run on the
/// customer's own machine and network, where those are the normal targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Deployment {
    /// Hosted Kyomi (SaaS mode).
    KyomiCloud,
    /// A self-hosted server, in team mode or personal (desktop) mode.
    SelfHosted,
}

impl Deployment {
    /// `self_hosted` true (a self-hosted server or the personal app) is
    /// [`SelfHosted`](Self::SelfHosted); anything else is Kyomi Cloud.
    pub fn from_config(config: &crate::config::Config) -> Self {
        if config.self_hosted {
            Self::SelfHosted
        } else {
            Self::KyomiCloud
        }
    }
}

/// The exact refusal for a BigQuery `adc` datasource on Kyomi Cloud
/// (KYO-1019). On hosted Kyomi, Application Default Credentials would
/// resolve to Kyomi's own cloud identity, so it is refused server-side.
pub const ADC_UNAVAILABLE_ON_KYOMI_CLOUD: &str =
    "Using this machine's Google credentials isn't available on Kyomi Cloud. Use a service account or Google OAuth (Enterprise) instead.";

/// Refuse a BigQuery `adc` connection config on Kyomi Cloud (KYO-1019).
///
/// Matches only when `connection_config["auth_mode"]` is the JSON string
/// exactly `"adc"` — read from the same decrypted config object the provider
/// wrapper passes to the driver, never through
/// [`DatasourceTypeMetadata::get_active_auth_mode`] (which falls back to the
/// default for unknown values). `"ADC"`, `" adc"` and non-string values are
/// not ADC here, matching the driver's own exact-string check, so they never
/// reach an ADC lookup.
///
/// Self-hosted servers and the personal desktop app are allowed: there the
/// credentials belong to the machine the customer controls.
pub fn ensure_auth_mode_allowed(
    ds_type: &DatasourceType,
    connection_config: &serde_json::Value,
    deployment: Deployment,
) -> crate::Result<()> {
    if deployment == Deployment::KyomiCloud
        && *ds_type == DatasourceType::BigQuery
        && connection_config.get("auth_mode").and_then(serde_json::Value::as_str) == Some("adc")
    {
        return Err(crate::Error::BadRequest(
            ADC_UNAVAILABLE_ON_KYOMI_CLOUD.into(),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// DatasourceTypeMetadata
// ---------------------------------------------------------------------------

/// Complete metadata for a datasource type, returned by [`get_metadata`].
///
/// This is a static struct returned as a `&'static` reference from the registry.
#[derive(Debug)]
pub struct DatasourceTypeMetadata {
    /// Internal type identifier (e.g., `"postgres"`).
    pub type_id: &'static str,

    /// Human-readable name (e.g., `"PostgreSQL"`).
    pub display_name: &'static str,

    /// Brief description (e.g., `"PostgreSQL database"`).
    pub description: &'static str,

    /// Default port, or `None` for API-based (BigQuery, Snowflake).
    pub default_port: Option<u16>,

    /// Connection config fields that must be masked in API responses
    /// **and** restored from the stored config on write when the client's
    /// submission still carries that mask or omits the field (KYO-780) —
    /// these fields are a read/write pair, not read-only. See
    /// `kyomi_auth::credential_service::mask_connection_config` (the read
    /// side) and `finalize_connection_config_secrets` (the write side,
    /// which further gates *restoring* one of these fields on it being
    /// owned by the auth mode active in the write, via
    /// [`DatasourceTypeMetadata::inactive_auth_mode_connection_config_fields`]).
    ///
    /// Empty for every type as of KYO-786: `oauth_client_secret` and
    /// `service_account_json` (BigQuery, Snowflake, Databricks, Synapse)
    /// used to live here, but moved into `COMMON_SENSITIVE` in
    /// `kyomi_auth::credential_service` so they are encrypted at rest like
    /// every other secret, not just masked. This field remains as the
    /// extension point for a future *type-specific* sensitive field — one
    /// added here gets the same masking, at-rest encryption, and
    /// auth-mode-ownership-gated restoration as `COMMON_SENSITIVE` members
    /// (`finalize_connection_config_secrets` treats the two sets
    /// identically). It does **not** get the same decryption: `kyomi_auth`'s
    /// `decrypt_connection_config_secrets` reads only `COMMON_SENSITIVE`, so
    /// adding a type-specific entry here without also extending that
    /// function would repeat the KYO-786 plaintext-at-rest gap in a new
    /// form — encrypted on write, never decrypted on read. Prefer adding the
    /// field to `COMMON_SENSITIVE` instead unless it genuinely needs to vary
    /// by type.
    ///
    /// Note: `shared_password`, `ssh_private_key`, `ssh_passphrase`,
    /// `oauth_client_secret`, and `service_account_json` are always masked
    /// (and encrypted at rest) regardless of this list — see
    /// `COMMON_SENSITIVE` in `kyomi_auth::credential_service`.
    pub sensitive_connection_config_fields: &'static [&'static str],

    /// Whether users must provide their own credentials.
    pub requires_user_credentials: bool,

    /// Whether the provider needs user context (OAuth flow).
    pub accepts_user_context: bool,

    /// Supported authentication modes.
    pub auth_modes: &'static [AuthModeConfig],

    /// UI label for catalog containers (singular: `"schema"`, `"project"`, `"database"`).
    pub catalog_container_label: &'static str,

    /// Config keys for catalog status (e.g., `["catalog_schemas"]`).
    pub catalog_config_keys: &'static [&'static str],

    /// Whether the provider supports listing schemas/databases for discovery.
    pub supports_catalog_discovery: bool,

    /// Tree level 1 node type (e.g., `"project"` for BigQuery, `"database"` for Snowflake/SQL Server).
    ///
    /// Used when building hierarchical catalog trees. Only meaningful when
    /// `skip_empty_project_wrapper` and `skip_single_project_wrapper` are both `false`.
    pub tree_level1_type: &'static str,

    /// Tree level 2 node type (e.g., `"dataset"` for BigQuery, `"schema"` for Postgres).
    ///
    /// This is the container level that holds tables in the catalog tree.
    pub tree_level2_type: &'static str,

    /// Skip the level-1 wrapper when `project_id` is empty.
    ///
    /// Set to `true` for datasources where `project_id` is always empty
    /// (e.g., PostgreSQL, MySQL, ClickHouse, Redshift).
    pub skip_empty_project_wrapper: bool,

    /// Skip the level-1 wrapper when there is only a single project.
    ///
    /// Set to `true` for single-database datasources where showing the project
    /// wrapper is redundant (e.g., PostgreSQL, MySQL).
    pub skip_single_project_wrapper: bool,

    /// Whether this datasource type supports connecting through an SSH tunnel.
    ///
    /// `true` for direct-TCP database protocols (PostgreSQL, MySQL, Redshift,
    /// ClickHouse, SQL Server, Azure Synapse). `false` for API/HTTPS-based
    /// providers (BigQuery, Snowflake, Databricks, FlareDB) where a tunnel
    /// doesn't apply.
    pub supports_ssh_tunnel: bool,
}

impl DatasourceTypeMetadata {
    /// Get an [`AuthModeConfig`] by its `mode_id`.
    ///
    /// Returns `None` if no auth mode with that ID exists.
    pub fn get_auth_mode(&self, mode_id: &str) -> Option<&AuthModeConfig> {
        self.auth_modes.iter().find(|m| m.mode_id == mode_id)
    }

    /// Get the default [`AuthModeConfig`] for this datasource.
    ///
    /// Returns the mode with `is_default == true`, or the first mode if none
    /// is explicitly marked as default, or `None` if there are no auth modes.
    pub fn get_default_auth_mode(&self) -> Option<&AuthModeConfig> {
        // First, look for explicitly marked default
        if let Some(mode) = self.auth_modes.iter().find(|m| m.is_default) {
            return Some(mode);
        }
        // Fall back to first mode
        self.auth_modes.first()
    }

    /// Get the active [`AuthModeConfig`] based on `connection_config`.
    ///
    /// Looks up `auth_mode` from the config map and returns the matching
    /// `AuthModeConfig`. Falls back to the default (KYO-442: currently
    /// `service_account` for BigQuery) if `auth_mode` is absent/null.
    ///
    /// Returns `Err` if `auth_mode` names a [`RETIRED_AUTH_MODES`] id — a
    /// retired mode must never be confused with "unspecified" and silently
    /// resolved to the default; see that constant's doc for why (KYO-704).
    /// An `auth_mode` that names neither a live nor a retired mode (a typo,
    /// or a type that genuinely has no such mode) still falls back to the
    /// default, unchanged from before.
    pub fn get_active_auth_mode(
        &self,
        connection_config: &HashMap<String, serde_json::Value>,
    ) -> crate::Result<Option<&AuthModeConfig>> {
        if let Some(serde_json::Value::String(mode_id)) = connection_config.get("auth_mode") {
            if let Some((_, reason)) =
                RETIRED_AUTH_MODES.iter().find(|(id, _)| *id == mode_id.as_str())
            {
                return Err(crate::Error::BadRequest(format!(
                    "datasource type '{}': {reason}",
                    self.type_id
                )));
            }
            if let Some(mode) = self.get_auth_mode(mode_id) {
                return Ok(Some(mode));
            }
        }
        // Fall back to default
        Ok(self.get_default_auth_mode())
    }

    /// Check if the active auth mode uses shared/workspace-level authentication.
    ///
    /// Shared auth means users don't provide individual credentials.
    ///
    /// This only classifies credential *shape* for preference-tracking
    /// purposes — it does not enforce whether the mode is actually usable.
    /// A retired mode (KYO-704: `kyomi_oauth`) is deliberately **not**
    /// treated as an error here the way [`Self::get_active_auth_mode`]
    /// treats it: `get_active_auth_mode`'s `Err` is where a retired row must
    /// be reported, and this method must not mask that by failing here too,
    /// nor by silently granting anything — it falls through to the same
    /// legacy string check used when the type/mode is unrecognized, which
    /// already lists `kyomi_oauth` as shared-auth-shaped (it was, and still
    /// is, a workspace-wide credential in shape — that fact doesn't change
    /// just because the mode was retired).
    pub fn is_shared_auth(
        &self,
        connection_config: &HashMap<String, serde_json::Value>,
    ) -> bool {
        // Check explicit shared_credentials flag first
        if let Some(serde_json::Value::Bool(true)) = connection_config.get("shared_credentials") {
            return true;
        }

        // Get active auth mode and check its preference_tracking. A retired
        // mode (Err) falls through to the legacy check below rather than
        // propagating — see the doc comment above.
        if let Ok(Some(active_mode)) = self.get_active_auth_mode(connection_config) {
            return active_mode.is_shared_auth();
        }

        // Legacy fallback for known shared auth mode IDs
        if let Some(serde_json::Value::String(mode_id)) = connection_config.get("auth_mode") {
            return mode_id == "service_account" || mode_id == "kyomi_oauth";
        }

        false
    }

    /// Get list of all auth mode IDs for this datasource.
    pub fn get_auth_mode_ids(&self) -> Vec<&str> {
        self.auth_modes.iter().map(|m| m.mode_id.as_str()).collect()
    }

    /// This type's auth modes available on `deployment` (KYO-1019).
    ///
    /// Kyomi Cloud omits modes whose [`AuthModeConfig::available_on_kyomi_cloud`]
    /// is `false` (BigQuery's `adc`); self-hosted servers and the personal
    /// desktop app get every mode.
    pub fn auth_modes_for(
        &self,
        deployment: Deployment,
    ) -> impl Iterator<Item = &AuthModeConfig> {
        self.auth_modes
            .iter()
            .filter(move |m| deployment == Deployment::SelfHosted || m.available_on_kyomi_cloud)
    }

    /// Auth modes usable for headless catalog-indexing credentials.
    ///
    /// This is a strict subset of `auth_modes`: interactive OAuth modes are
    /// excluded because there is no user session for a background job to
    /// complete the flow with, and modes with no credentials at all (`none`)
    /// have nothing for the indexing credential form to collect. See
    /// [`AuthModeConfig::supports_headless_indexing`].
    pub fn indexing_auth_modes(&self) -> impl Iterator<Item = &AuthModeConfig> {
        self.auth_modes.iter().filter(|m| m.supports_headless_indexing)
    }

    /// `connection_config` keys that belong to some *other* auth mode of
    /// this type and must not survive under `active_mode_id` (KYO-702).
    ///
    /// This is the union of every mode's [`AuthModeConfig::connection_config_fields`],
    /// minus whatever `active_mode_id` itself owns. The subtraction is why a
    /// field owned by two modes (there are none today, but the method must
    /// stay correct if one is ever added) is kept whenever either mode is
    /// active, rather than being stripped out from under the mode using it.
    ///
    /// `active_mode_id` naming an unknown mode (a typo, or a type with no
    /// auth modes at all) is treated as "owns nothing" — the full union is
    /// returned as inactive. Callers that need retired-mode or
    /// absent-`auth_mode` handling should resolve the active mode via
    /// [`Self::get_active_auth_mode`] first and decide separately what to do
    /// with its `Err`/`None` — this method only answers "given this mode id,
    /// what does every other mode own," and intentionally does not duplicate
    /// that resolution logic.
    ///
    /// Result order is deterministic (sorted) but otherwise unspecified.
    pub fn inactive_auth_mode_connection_config_fields(&self, active_mode_id: &str) -> Vec<&str> {
        let owned_by_active: std::collections::BTreeSet<&str> = self
            .get_auth_mode(active_mode_id)
            .map(|m| m.connection_config_fields.iter().map(String::as_str).collect())
            .unwrap_or_default();

        let all_owned: std::collections::BTreeSet<&str> = self
            .auth_modes
            .iter()
            .flat_map(|m| m.connection_config_fields.iter().map(String::as_str))
            .collect();

        all_owned.difference(&owned_by_active).copied().collect()
    }
}

// ---------------------------------------------------------------------------
// Static metadata per type
// ---------------------------------------------------------------------------

use std::sync::LazyLock;

/// Leak a `Vec<AuthModeConfig>` to get a `&'static [AuthModeConfig]`.
///
/// This is called exactly once per datasource type (10 calls total) during
/// `LazyLock` initialization. The leaked memory is program-lifetime data
/// that is never freed — this is intentional and safe because:
///
/// - There are exactly 10 datasource types, each with 1-4 auth modes.
/// - Total leaked memory is under 5 KB for all types combined.
/// - The data lives for the entire program lifetime (same as `&'static`).
/// - `LazyLock` ensures each call happens exactly once.
///
/// This pattern avoids the complexity of `const` construction for types
/// containing `String` fields while maintaining `&'static` references.
fn leak_auth_modes(modes: Vec<AuthModeConfig>) -> &'static [AuthModeConfig] {
    Vec::leak(modes)
}

// --- BigQuery ---
// Python: apps/backend-python/src/api/datasources/bigquery/__init__.py
static BIGQUERY_META: LazyLock<DatasourceTypeMetadata> = LazyLock::new(|| DatasourceTypeMetadata {
    type_id: "bigquery",
    display_name: "BigQuery",
    description: "Google Cloud BigQuery",
    default_port: None,
    // oauth_client_secret and service_account_json moved to COMMON_SENSITIVE
    // in kyomi_auth::credential_service (KYO-786) — masking is unaffected,
    // see that constant's doc.
    sensitive_connection_config_fields: &[],
    requires_user_credentials: false,
    accepts_user_context: true,
    auth_modes: leak_auth_modes(vec![
        enterprise_oauth_auth_mode("google", false, None, None),
        service_account_auth_mode(true),
        application_default_auth_mode(),
    ]),
    catalog_container_label: "project",
    catalog_config_keys: &["catalog_projects", "include_public_datasets"],
    supports_catalog_discovery: true,
    tree_level1_type: "project",
    tree_level2_type: "dataset",
    skip_empty_project_wrapper: false,
    skip_single_project_wrapper: false,
    supports_ssh_tunnel: false,
});

// --- ClickHouse ---
// Python: apps/backend-python/src/api/datasources/clickhouse/__init__.py
static CLICKHOUSE_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "clickhouse",
        display_name: "ClickHouse",
        description: "ClickHouse analytics database",
        default_port: Some(8123),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![password_auth_mode(true, true)]),
        catalog_container_label: "database",
        catalog_config_keys: &["catalog_databases"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "database",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: true,
        supports_ssh_tunnel: true,
    });

// --- Snowflake ---
// Python: apps/backend-python/src/api/datasources/snowflake/__init__.py
// auth_modes: [password_auth_mode(is_default=True), oauth_auth_mode(oauth_provider="snowflake")]
// oauth_client_secret was added here for KYO-780 (mirroring what
// `oauth_auth_mode`'s own `connection_config_fields` already declared this
// mode owns) and moved to COMMON_SENSITIVE in kyomi_auth::credential_service
// for KYO-786 — masking is unaffected, see that constant's doc.
static SNOWFLAKE_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "snowflake",
        display_name: "Snowflake",
        description: "Snowflake cloud data warehouse",
        default_port: None,
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![
            password_auth_mode(true, true),
            oauth_auth_mode("snowflake", false, None, None),
            // Key-pair auth (KYO-274). This mode was already fully wired in
            // `kyomi-ui` — a dedicated credential field (`cred_private_key`),
            // its own field-set UI, and a live server-side credential-status
            // branch (`datasource_auth_service.rs`'s `"keypair"` arm) — but
            // had no registry entry at all, so it was invisible to every
            // registry-driven consumer. That included
            // `indexing_auth_modes()` (KYO-187): a workspace using Snowflake
            // key-pair auth could not select key-pair for catalog-indexing
            // credentials, because the indexing selector is built from this
            // list and key-pair simply wasn't in it. `supports_headless_indexing:
            // true` below is what fixes that — a key-pair is precisely the
            // kind of credential that authenticates without an interactive
            // session, exactly like `password` and `token`
            // (`datasource_auth_service.rs:345-356` already treats it that
            // way).
            AuthModeConfig {
                mode_id: "keypair".into(),
                display_name: "Key Pair".into(),
                description: "Authenticate using an RSA key pair".into(),
                credential_type: "keypair".into(),
                oauth_provider: None,
                oauth_global: false,
                // Matches `password_auth_mode`: a personal, per-user
                // credential tracked via `UserDatasourceCredential.enabled`,
                // same as password. No reason found to diverge.
                credential_scope: "user".into(),
                preference_tracking: "credential".into(),
                // Keypair auth's credentials live entirely in the per-user
                // `credentials` map (username/password/private_key) —
                // nothing is written into workspace-level `connection_config`
                // for this mode.
                credential_fields: vec!["username".into(), "password".into(), "private_key".into()],
                connection_config_fields: vec![],
                is_default: false,
                // The common resolver copies username/password, never a private key.
                supports_shared_credentials: false,
                supports_headless_indexing: true,
                available_on_kyomi_cloud: true,
            },
        ]),
        catalog_container_label: "database",
        catalog_config_keys: &["catalog_databases"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: false,
        supports_ssh_tunnel: false,
    });

// --- Databricks ---
// Python: apps/backend-python/src/api/datasources/databricks/__init__.py
//
// oauth_client_secret was added here for KYO-780 — see the identical note on
// Snowflake above — and moved to COMMON_SENSITIVE for KYO-786.
static DATABRICKS_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "databricks",
        display_name: "Databricks",
        description: "Databricks SQL warehouse",
        default_port: Some(443),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![
            token_auth_mode(
                true,
                "access_token",
                "Personal Access Token",
                "Use a Databricks personal access token for authentication",
                false,
            ),
            oauth_auth_mode(
                "databricks",
                false,
                Some("Databricks OAuth"),
                Some("Authenticate with your Databricks account via OAuth"),
            ),
        ]),
        catalog_container_label: "catalog",
        catalog_config_keys: &["catalog_catalogs"],
        supports_catalog_discovery: true,
        tree_level1_type: "catalog",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: false,
        supports_ssh_tunnel: false,
    });

// --- Redshift ---
// Python: apps/backend-python/src/api/datasources/redshift/__init__.py
// No sensitive_connection_config_fields
static REDSHIFT_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "redshift",
        display_name: "Amazon Redshift",
        description: "Amazon Redshift data warehouse",
        default_port: Some(5439),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![password_auth_mode(true, true)]),
        catalog_container_label: "schema",
        catalog_config_keys: &["catalog_schemas"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: true,
        supports_ssh_tunnel: true,
    });

// --- PostgreSQL ---
// Python: apps/backend-python/src/api/datasources/postgres/__init__.py
// No sensitive_connection_config_fields (defaults to [])
// Note: ssh_private_key is handled by COMMON_SENSITIVE in mask_connection_config.
static POSTGRES_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "postgres",
        display_name: "PostgreSQL",
        description: "PostgreSQL database",
        default_port: Some(5432),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![password_auth_mode(true, true)]),
        catalog_container_label: "schema",
        catalog_config_keys: &["catalog_schemas"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: true,
        supports_ssh_tunnel: true,
    });

// --- MySQL ---
// Python: apps/backend-python/src/api/datasources/mysql/__init__.py
static MYSQL_META: LazyLock<DatasourceTypeMetadata> = LazyLock::new(|| DatasourceTypeMetadata {
    type_id: "mysql",
    display_name: "MySQL",
    description: "MySQL database server",
    default_port: Some(3306),
    sensitive_connection_config_fields: &[],
    requires_user_credentials: true,
    accepts_user_context: false,
    auth_modes: leak_auth_modes(vec![password_auth_mode(true, true)]),
    catalog_container_label: "database",
    catalog_config_keys: &["catalog_databases"],
    supports_catalog_discovery: true,
    tree_level1_type: "database",
    tree_level2_type: "database",
    skip_empty_project_wrapper: true,
    skip_single_project_wrapper: true,
    supports_ssh_tunnel: true,
});

// --- SQL Server ---
// Python: apps/backend-python/src/api/datasources/sqlserver/__init__.py
// Uses password_auth_mode(is_default=True, supports_shared=True) which gives mode_id="password"
static SQLSERVER_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "sqlserver",
        display_name: "SQL Server",
        description: "Microsoft SQL Server database",
        default_port: Some(1433),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![password_auth_mode(true, true)]),
        catalog_container_label: "schema",
        catalog_config_keys: &["catalog_schemas"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: false,
        supports_ssh_tunnel: true,
    });

// --- Azure Synapse ---
// Python: apps/backend-python/src/api/datasources/synapse/__init__.py
static SYNAPSE_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "synapse",
        display_name: "Azure Synapse",
        description: "Azure Synapse Analytics (SQL pools)",
        default_port: Some(1433),
        // oauth_client_secret moved to COMMON_SENSITIVE for KYO-786 (see the
        // note on BigQuery above).
        sensitive_connection_config_fields: &[],
        requires_user_credentials: true,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![
            // SQL Authentication - mode_id="sql" (custom, not from password_auth_mode factory)
            AuthModeConfig {
                mode_id: "sql".into(),
                display_name: "SQL Authentication".into(),
                description: "Authenticate with database username and password".into(),
                credential_type: "password".into(),
                oauth_provider: None,
                oauth_global: false,
                credential_scope: "user".into(),
                preference_tracking: "credential".into(),
                credential_fields: vec!["username".into(), "password".into()],
                connection_config_fields: vec![],
                is_default: true,
                supports_shared_credentials: true,
                supports_headless_indexing: true,
                available_on_kyomi_cloud: true,
            },
            // Service Principal - Azure AD app registration
            AuthModeConfig {
                mode_id: "service_principal".into(),
                display_name: "Service Principal".into(),
                // These credentials are personal; the shared resolver does
                // not copy tenant/client secrets from connection_config.
                description: "Authenticate using a service principal (app registration) identity"
                    .into(),
                credential_type: "password".into(),
                oauth_provider: None,
                oauth_global: false,
                credential_scope: "user".into(),
                preference_tracking: "credential".into(),
                credential_fields: vec![
                    "tenant_id".into(),
                    "client_id".into(),
                    "client_secret".into(),
                ],
                // client_id/client_secret for this mode live in the
                // per-user `credentials` map (`cred_sp_client_id`/
                // `cred_sp_client_secret` — datasources.rs's
                // build_credentials "service_principal" arm), not
                // connection_config. `tenant_id` IS also written to
                // connection_config, but unconditionally for every Synapse
                // auth mode (build_connection_config's "synapse" arm writes
                // it outside the `syn_mode == "enterprise_oauth"` gate) —
                // so it is never mode-exclusive and does not belong here;
                // see `inactive_auth_mode_connection_config_fields`'s doc.
                connection_config_fields: vec![],
                is_default: false,
                supports_shared_credentials: false,
                supports_headless_indexing: true,
                available_on_kyomi_cloud: true,
            },
            // NOTE: a plain (non-enterprise) `oauth_auth_mode("microsoft", ...)`
            // — "Microsoft Account" — lived here previously but was never
            // wired up: no credential-field UI rendered for it, the
            // connection-config builder's synapse match had no arm for it
            // (would have silently mis-persisted a username/password for an
            // OAuth-only mode), and `synapse_oauth_source` never mapped it to
            // an OAuth-status fetch. `kyomi-ui`'s Authentication Mode
            // selector never offered it either — the selector only ever
            // exposed `sql` / `service_principal` / `enterprise_oauth`.
            // Removed as dead (KYO-274); `enterprise_oauth` already covers
            // Microsoft OAuth for Synapse. Do not re-add it speculatively —
            // if a non-enterprise Microsoft OAuth mode is genuinely needed,
            // it needs the UI wiring (field set, credential-config arm,
            // OAuth-source mapping) built alongside it, not just a registry
            // entry.
            // Microsoft Enterprise OAuth
            enterprise_oauth_auth_mode(
                "microsoft",
                false,
                Some("Microsoft OAuth (Enterprise)"),
                Some("Use your organization's Azure AD OAuth configuration"),
            ),
        ]),
        catalog_container_label: "schema",
        catalog_config_keys: &["catalog_schemas"],
        supports_catalog_discovery: true,
        tree_level1_type: "database",
        tree_level2_type: "schema",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: false,
        supports_ssh_tunnel: true,
    });

// --- FlareDB ---
static FLAREDB_META: LazyLock<DatasourceTypeMetadata> =
    LazyLock::new(|| DatasourceTypeMetadata {
        type_id: "flaredb",
        display_name: "FlareDB",
        description: "FlareDB analytics database (Arrow Flight SQL)",
        default_port: Some(8815),
        sensitive_connection_config_fields: &[],
        requires_user_credentials: false,
        accepts_user_context: false,
        auth_modes: leak_auth_modes(vec![
            AuthModeConfig {
                mode_id: "none".into(),
                display_name: "No Authentication".into(),
                description: "FlareDB does not require authentication".into(),
                credential_type: "none".into(),
                oauth_provider: None,
                oauth_global: false,
                credential_scope: "workspace".into(),
                preference_tracking: "preference".into(),
                credential_fields: vec![],
                connection_config_fields: vec![],
                is_default: true,
                supports_shared_credentials: false,
                supports_headless_indexing: false,
                available_on_kyomi_cloud: true,
            },
        ]),
        catalog_container_label: "schema",
        catalog_config_keys: &["catalog_schemas"],
        supports_catalog_discovery: true,
        tree_level1_type: "schema",
        tree_level2_type: "",
        skip_empty_project_wrapper: true,
        skip_single_project_wrapper: true,
        supports_ssh_tunnel: false,
    });

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Look up static metadata for a datasource type.
///
/// Returns a `&'static DatasourceTypeMetadata` reference — zero allocation.
pub fn get_metadata(ds_type: &DatasourceType) -> &'static DatasourceTypeMetadata {
    match ds_type {
        DatasourceType::BigQuery => &BIGQUERY_META,
        DatasourceType::ClickHouse => &CLICKHOUSE_META,
        DatasourceType::Snowflake => &SNOWFLAKE_META,
        DatasourceType::Databricks => &DATABRICKS_META,
        DatasourceType::Redshift => &REDSHIFT_META,
        DatasourceType::Postgres => &POSTGRES_META,
        DatasourceType::MySQL => &MYSQL_META,
        DatasourceType::SqlServer => &SQLSERVER_META,
        DatasourceType::Synapse => &SYNAPSE_META,
        DatasourceType::FlareDb => &FLAREDB_META,
    }
}

/// Look up static metadata by the string form of the type.
///
/// Returns `None` if the type string is not recognised.
pub fn get_metadata_by_str(ds_type: &str) -> Option<&'static DatasourceTypeMetadata> {
    DatasourceType::from_str(ds_type).ok().map(|t| get_metadata(&t))
}

/// Return all registered types with their metadata, for the `/types` endpoint.
///
/// The order matches `ALL_TYPES` (same as Python's `SUPPORTED_DATASOURCE_TYPES`).
pub fn all_metadata() -> Vec<(&'static str, &'static DatasourceTypeMetadata)> {
    ALL_TYPES
        .iter()
        .map(|t| (t.as_str(), get_metadata(t)))
        .collect()
}

/// Check whether a type string is a supported datasource type.
pub fn is_supported_type(ds_type: &str) -> bool {
    DatasourceType::from_str(ds_type).is_ok()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_types_round_trip_from_str() {
        for ds_type in &ALL_TYPES {
            let s = ds_type.as_str();
            let parsed: DatasourceType = s.parse().expect("parse should succeed");
            assert_eq!(&parsed, ds_type);
        }
    }

    #[test]
    fn from_str_unknown_type_is_err() {
        assert!(DatasourceType::from_str("unknown").is_err());
    }

    #[test]
    fn display_matches_as_str() {
        for ds_type in &ALL_TYPES {
            assert_eq!(ds_type.to_string(), ds_type.as_str());
        }
    }

    #[test]
    fn all_metadata_returns_10_types() {
        let all = all_metadata();
        assert_eq!(all.len(), 10);
    }

    #[test]
    fn metadata_type_ids_match() {
        for ds_type in &ALL_TYPES {
            let meta = get_metadata(ds_type);
            assert_eq!(meta.type_id, ds_type.as_str());
        }
    }

    #[test]
    fn metadata_display_names_match() {
        for ds_type in &ALL_TYPES {
            let meta = get_metadata(ds_type);
            assert_eq!(meta.display_name, ds_type.display_name());
        }
    }

    #[test]
    fn metadata_default_ports_match() {
        for ds_type in &ALL_TYPES {
            let meta = get_metadata(ds_type);
            assert_eq!(meta.default_port, ds_type.default_port());
        }
    }

    // --- BigQuery auth modes ---

    #[test]
    fn bigquery_has_three_auth_modes() {
        // KYO-704 phase A: `kyomi_oauth` was removed from BigQuery's
        // auth_modes entirely (not merely un-defaulted) — see
        // `bigquery_kyomi_oauth_is_retired_and_not_in_auth_modes` below for
        // the dedicated regression guard on that. KYO-1019 adds `adc`.
        let meta = get_metadata(&DatasourceType::BigQuery);
        assert_eq!(meta.auth_modes.len(), 3);

        assert_eq!(meta.auth_modes[0].mode_id, "enterprise_oauth");
        assert_eq!(meta.auth_modes[0].credential_type, "oauth_per_datasource");
        assert!(!meta.auth_modes[0].is_default);
        assert!(meta.auth_modes[0].available_on_kyomi_cloud);

        assert_eq!(meta.auth_modes[1].mode_id, "service_account");
        assert_eq!(meta.auth_modes[1].credential_type, "service_account");
        assert_eq!(meta.auth_modes[1].credential_scope, "workspace");
        assert_eq!(meta.auth_modes[1].preference_tracking, "preference");
        // KYO-704: service_account is now BigQuery's default (was
        // kyomi_oauth).
        assert!(meta.auth_modes[1].is_default);
        assert!(meta.auth_modes[1].available_on_kyomi_cloud);

        let adc = &meta.auth_modes[2];
        assert_eq!(adc.mode_id, "adc");
        assert_eq!(adc.display_name, "Use this machine's Google credentials");
        assert_eq!(adc.credential_type, "application_default");
        assert_eq!(adc.credential_scope, "workspace");
        assert_eq!(adc.preference_tracking, "preference");
        assert!(adc.credential_fields.is_empty());
        assert!(adc.connection_config_fields.is_empty());
        assert!(!adc.is_default);
        assert!(!adc.supports_shared_credentials);
        assert!(adc.supports_headless_indexing);
        assert!(!adc.available_on_kyomi_cloud);
        assert!(adc.is_shared_auth());
        assert!(!adc.requires_oauth());
    }

    #[test]
    fn bigquery_adc_switching_strips_other_modes_secrets() {
        let meta = get_metadata(&DatasourceType::BigQuery);
        assert_eq!(
            meta.inactive_auth_mode_connection_config_fields("adc"),
            vec!["oauth_client_id", "oauth_client_secret", "service_account_json"]
        );
    }

    #[test]
    fn auth_modes_for_filters_adc_only_on_kyomi_cloud() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let cloud: Vec<&str> = bq
            .auth_modes_for(Deployment::KyomiCloud)
            .map(|m| m.mode_id.as_str())
            .collect();
        assert_eq!(cloud, vec!["enterprise_oauth", "service_account"]);

        let self_hosted: Vec<&str> = bq
            .auth_modes_for(Deployment::SelfHosted)
            .map(|m| m.mode_id.as_str())
            .collect();
        assert_eq!(self_hosted, vec!["enterprise_oauth", "service_account", "adc"]);

        for (type_id, meta) in all_metadata() {
            if type_id == "bigquery" {
                continue;
            }
            assert_eq!(
                meta.auth_modes_for(Deployment::KyomiCloud)
                    .map(|m| m.mode_id.as_str())
                    .collect::<Vec<_>>(),
                meta.auth_modes_for(Deployment::SelfHosted)
                    .map(|m| m.mode_id.as_str())
                    .collect::<Vec<_>>(),
                "{type_id}'s modes must not vary by deployment"
            );
        }
    }

    #[test]
    fn ensure_auth_mode_allowed_refuses_only_exact_adc_on_cloud() {
        let bq = &DatasourceType::BigQuery;
        let adc = serde_json::json!({"auth_mode": "adc"});
        let err = ensure_auth_mode_allowed(bq, &adc, Deployment::KyomiCloud).unwrap_err();
        assert!(matches!(err, crate::Error::BadRequest(_)));
        assert_eq!(err.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);

        for config in [
            serde_json::json!({"auth_mode": "ADC"}),
            serde_json::json!({"auth_mode": " adc"}),
            serde_json::json!({"auth_mode": "adc "}),
            serde_json::json!({"auth_mode": 123}),
            serde_json::json!({"auth_mode": {"mode": "adc"}}),
            serde_json::json!({"auth_mode": ["adc"]}),
            serde_json::json!({"auth_mode": null}),
            serde_json::json!({"auth_mode": "service_account"}),
            serde_json::json!({}),
        ] {
            assert!(
                ensure_auth_mode_allowed(bq, &config, Deployment::KyomiCloud).is_ok(),
                "must not treat {config} as ADC"
            );
        }
        for deployment in [Deployment::SelfHosted, Deployment::KyomiCloud] {
            assert!(ensure_auth_mode_allowed(&DatasourceType::Postgres, &adc, deployment).is_ok());
        }
        assert!(ensure_auth_mode_allowed(bq, &adc, Deployment::SelfHosted).is_ok());
    }

    // --- PostgreSQL auth modes ---

    #[test]
    fn postgres_has_password_auth_mode() {
        let meta = get_metadata(&DatasourceType::Postgres);
        assert_eq!(meta.auth_modes.len(), 1);
        assert_eq!(meta.auth_modes[0].mode_id, "password");
        assert_eq!(meta.auth_modes[0].credential_type, "password");
        assert!(meta.auth_modes[0].is_default);
        assert!(meta.auth_modes[0].supports_shared_credentials);
        assert_eq!(meta.auth_modes[0].credential_scope, "user");
        assert_eq!(meta.auth_modes[0].preference_tracking, "credential");
    }

    // --- Snowflake auth modes ---

    #[test]
    fn snowflake_has_three_auth_modes() {
        let meta = get_metadata(&DatasourceType::Snowflake);
        assert_eq!(meta.auth_modes.len(), 3);
        assert_eq!(meta.auth_modes[0].mode_id, "password");
        assert!(meta.auth_modes[0].is_default);
        assert_eq!(meta.auth_modes[1].mode_id, "oauth");
        assert_eq!(meta.auth_modes[1].credential_type, "oauth_per_datasource");
        assert_eq!(meta.auth_modes[1].oauth_provider.as_deref(), Some("snowflake"));

        // Key-pair auth (KYO-274) — see the long comment on this entry's
        // construction for why it was added and why
        // `supports_headless_indexing` is `true`.
        assert_eq!(meta.auth_modes[2].mode_id, "keypair");
        assert_eq!(meta.auth_modes[2].credential_type, "keypair");
        assert!(!meta.auth_modes[2].is_default);
        assert!(!meta.auth_modes[2].supports_shared_credentials);
        assert!(meta.auth_modes[2].supports_headless_indexing);
    }

    // --- Synapse auth modes ---

    #[test]
    fn synapse_has_three_auth_modes() {
        let meta = get_metadata(&DatasourceType::Synapse);
        assert_eq!(meta.auth_modes.len(), 3);
        assert_eq!(meta.auth_modes[0].mode_id, "sql");
        assert_eq!(meta.auth_modes[0].display_name, "SQL Authentication");
        assert!(meta.auth_modes[0].is_default);

        assert_eq!(meta.auth_modes[1].mode_id, "service_principal");
        assert_eq!(meta.auth_modes[1].display_name, "Service Principal");

        // The plain "Microsoft Account" oauth mode that used to sit here was
        // removed as an unwired dead entry (KYO-274) — see the comment left
        // in its place in the registry.
        assert_eq!(meta.auth_modes[2].mode_id, "enterprise_oauth");
        assert_eq!(
            meta.auth_modes[2].display_name,
            "Microsoft OAuth (Enterprise)"
        );
    }

    // --- Databricks auth modes ---

    #[test]
    fn databricks_has_token_and_oauth() {
        let meta = get_metadata(&DatasourceType::Databricks);
        assert_eq!(meta.auth_modes.len(), 2);
        assert_eq!(meta.auth_modes[0].mode_id, "token");
        assert_eq!(meta.auth_modes[0].credential_type, "token");
        assert_eq!(meta.auth_modes[0].display_name, "Personal Access Token");
        assert!(meta.auth_modes[0].is_default);

        assert_eq!(meta.auth_modes[1].mode_id, "oauth");
        assert_eq!(meta.auth_modes[1].credential_type, "oauth_per_datasource");
        assert_eq!(
            meta.auth_modes[1].oauth_provider.as_deref(),
            Some("databricks")
        );
    }

    // --- SQL Server auth modes ---

    #[test]
    fn sqlserver_has_password_auth_mode() {
        let meta = get_metadata(&DatasourceType::SqlServer);
        assert_eq!(meta.auth_modes.len(), 1);
        assert_eq!(meta.auth_modes[0].mode_id, "password");
        assert_eq!(meta.auth_modes[0].credential_type, "password");
        assert!(meta.auth_modes[0].is_default);
    }

    #[test]
    fn get_metadata_by_str_works() {
        let meta = get_metadata_by_str("postgres");
        assert!(meta.is_some());
        assert_eq!(meta.expect("should be Some").type_id, "postgres");

        let none = get_metadata_by_str("unknown");
        assert!(none.is_none());
    }

    #[test]
    fn is_supported_type_works() {
        assert!(is_supported_type("postgres"));
        assert!(is_supported_type("bigquery"));
        assert!(!is_supported_type("oracle"));
        assert!(!is_supported_type(""));
    }

    #[test]
    fn serde_roundtrip() {
        let ds = DatasourceType::BigQuery;
        let json = serde_json::to_string(&ds).expect("serialize should succeed");
        assert_eq!(json, "\"bigquery\"");
        let parsed: DatasourceType =
            serde_json::from_str(&json).expect("deserialize should succeed");
        assert_eq!(parsed, ds);
    }

    #[test]
    fn catalog_config_keys_are_correct() {
        assert_eq!(
            get_metadata(&DatasourceType::BigQuery).catalog_config_keys,
            &["catalog_projects", "include_public_datasets"]
        );
        assert_eq!(
            get_metadata(&DatasourceType::Postgres).catalog_config_keys,
            &["catalog_schemas"]
        );
        assert_eq!(
            get_metadata(&DatasourceType::MySQL).catalog_config_keys,
            &["catalog_databases"]
        );
        assert_eq!(
            get_metadata(&DatasourceType::Databricks).catalog_config_keys,
            &["catalog_catalogs"]
        );
    }

    // --- AuthModeConfig helper methods ---

    #[test]
    fn auth_mode_is_shared_auth() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        // enterprise_oauth has preference_tracking="credential" -> not shared
        assert!(!bq.auth_modes[0].is_shared_auth());
        // service_account has preference_tracking="preference" -> shared
        assert!(bq.auth_modes[1].is_shared_auth());
    }

    #[test]
    fn auth_mode_requires_oauth() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        assert!(bq.auth_modes[0].requires_oauth()); // enterprise_oauth, oauth_per_datasource
        assert!(!bq.auth_modes[1].requires_oauth()); // service_account

        let pg = get_metadata(&DatasourceType::Postgres);
        assert!(!pg.auth_modes[0].requires_oauth()); // password
    }

    #[test]
    fn auth_mode_requires_user_credentials() {
        let pg = get_metadata(&DatasourceType::Postgres);
        assert!(pg.auth_modes[0].requires_user_credentials()); // password, user scope

        let bq = get_metadata(&DatasourceType::BigQuery);
        assert!(bq.auth_modes[0].requires_user_credentials()); // enterprise_oauth, user scope
        assert!(!bq.auth_modes[1].requires_user_credentials()); // service_account, workspace scope
    }

    // --- DatasourceTypeMetadata helper methods ---

    #[test]
    fn get_auth_mode_finds_by_id() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let mode = bq.get_auth_mode("service_account");
        assert!(mode.is_some());
        assert_eq!(mode.expect("should exist").credential_type, "service_account");

        assert!(bq.get_auth_mode("nonexistent").is_none());
    }

    #[test]
    fn get_default_auth_mode_returns_default() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let default = bq.get_default_auth_mode();
        assert!(default.is_some());
        // KYO-704: service_account replaced kyomi_oauth as BigQuery's default.
        assert_eq!(default.expect("should have default").mode_id, "service_account");

        let pg = get_metadata(&DatasourceType::Postgres);
        let default = pg.get_default_auth_mode();
        assert!(default.is_some());
        assert_eq!(default.expect("should have default").mode_id, "password");
    }

    #[test]
    fn get_active_auth_mode_uses_config() {
        let bq = get_metadata(&DatasourceType::BigQuery);

        let mut config = HashMap::new();
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("service_account".into()),
        );
        let active = bq.get_active_auth_mode(&config).expect("should resolve");
        assert_eq!(active.expect("should find mode").mode_id, "service_account");

        // KYO-442/KYO-704: a null/absent auth_mode falls back to the
        // default, which is now service_account (was kyomi_oauth).
        let empty_config = HashMap::new();
        let active = bq.get_active_auth_mode(&empty_config).expect("should resolve");
        assert_eq!(active.expect("should fall back").mode_id, "service_account");
    }

    #[test]
    fn get_active_auth_mode_errors_on_retired_kyomi_oauth() {
        // KYO-704 acceptance criterion: a row that still names the retired
        // `kyomi_oauth` mode must produce a named error, never silently
        // resolve to the new default (service_account) or anything else.
        let bq = get_metadata(&DatasourceType::BigQuery);

        let mut config = HashMap::new();
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("kyomi_oauth".into()),
        );

        let err = bq
            .get_active_auth_mode(&config)
            .expect_err("a retired auth mode must error, not resolve");
        assert!(
            err.user_message().contains("kyomi_oauth")
                || err.user_message().contains("Google OAuth (Kyomi)"),
            "error must name the retired mode: {}",
            err.user_message()
        );
        assert!(
            err.user_message().contains("service account"),
            "error must tell the admin how to fix it: {}",
            err.user_message()
        );
    }

    #[test]
    fn bigquery_kyomi_oauth_is_retired_and_not_in_auth_modes() {
        // KYO-704: kyomi_oauth must be gone from the live auth_modes list,
        // not merely un-defaulted.
        let bq = get_metadata(&DatasourceType::BigQuery);
        assert!(bq.get_auth_mode("kyomi_oauth").is_none());
        assert!(!bq.get_auth_mode_ids().contains(&"kyomi_oauth"));
        assert!(RETIRED_AUTH_MODES.iter().any(|(id, _)| *id == "kyomi_oauth"));
    }

    #[test]
    fn enterprise_oauth_still_resolves_normally() {
        // KYO-704 A3: enterprise_oauth is untouched by the kyomi_oauth
        // retirement and must keep resolving exactly as before.
        let bq = get_metadata(&DatasourceType::BigQuery);
        let mut config = HashMap::new();
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("enterprise_oauth".into()),
        );
        let active = bq
            .get_active_auth_mode(&config)
            .expect("enterprise_oauth is not retired")
            .expect("enterprise_oauth is a known mode");
        assert_eq!(active.mode_id, "enterprise_oauth");
        assert!(active.requires_oauth());
        assert!(!active.oauth_global);
    }

    #[test]
    fn live_prod_row_shape_unaffected() {
        // KYO-704: both live BigQuery datasources in production carry this
        // exact shape (`{"auth_mode": "service_account", ...}`) — asserted
        // against the shape, not against production itself.
        let bq = get_metadata(&DatasourceType::BigQuery);
        let mut config = HashMap::new();
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("service_account".into()),
        );
        config.insert(
            "billing_project".into(),
            serde_json::Value::String("my-gcp-project".into()),
        );

        let active = bq
            .get_active_auth_mode(&config)
            .expect("service_account is not retired")
            .expect("service_account is a known mode");
        assert_eq!(active.mode_id, "service_account");
        assert!(bq.is_shared_auth(&config));
    }

    #[test]
    fn is_shared_auth_checks_config() {
        let bq = get_metadata(&DatasourceType::BigQuery);

        // service_account is shared
        let mut config = HashMap::new();
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("service_account".into()),
        );
        assert!(bq.is_shared_auth(&config));

        // enterprise_oauth is not shared
        config.insert(
            "auth_mode".into(),
            serde_json::Value::String("enterprise_oauth".into()),
        );
        assert!(!bq.is_shared_auth(&config));

        // explicit shared_credentials flag overrides
        config.insert(
            "shared_credentials".into(),
            serde_json::Value::Bool(true),
        );
        assert!(bq.is_shared_auth(&config));
    }

    #[test]
    fn deployment_is_kyomi_cloud_only_for_saas() {
        use crate::config::{Config, KyomiMode};
        // `self_hosted` is computed from the mode (Saas false; SelfHosted and Personal true).
        let mut config = Config::test_config();
        assert_eq!(config.mode, KyomiMode::Saas);
        assert_eq!(Deployment::from_config(&config), Deployment::KyomiCloud);
        for mode in [KyomiMode::SelfHosted, KyomiMode::Personal] {
            config.mode = mode;
            config.self_hosted = true;
            assert_eq!(Deployment::from_config(&config), Deployment::SelfHosted);
        }
    }

    #[test]
    fn supports_ssh_tunnel_is_correct() {
        const SSH_TUNNEL_SUPPORTED: &[&str] =
            &["postgres", "mysql", "redshift", "clickhouse", "sqlserver", "synapse"];

        for (type_id, meta) in all_metadata() {
            let expected = SSH_TUNNEL_SUPPORTED.contains(&type_id);
            assert_eq!(
                meta.supports_ssh_tunnel, expected,
                "supports_ssh_tunnel mismatch for {type_id}"
            );
        }
    }

    // --- Headless indexing auth modes (KYO-187) ---

    #[test]
    fn indexing_auth_modes_match_legacy_client_hardcoded_table() {
        // Mirrors the table that `get_indexing_auth_modes` in
        // `kyomi-ui/src/pages/settings/datasources.rs` used to hardcode before
        // KYO-187 moved this knowledge into the registry. This is the whole
        // safety property of that migration: the derived list must exactly
        // equal what the old client-side `match` produced, including
        // flaredb's empty list (its only auth mode, `none`, has no
        // credentials and cannot back a headless indexing run).
        //
        // Snowflake's row below is the one deliberate exception, and it is
        // an intended fix, not an accommodation: KYO-274 added the `keypair`
        // auth mode to the registry with `supports_headless_indexing: true`.
        // Before that, `keypair` did not exist in the registry at all, so it
        // could never appear here — a workspace using Snowflake key-pair
        // auth had no way to select key-pair credentials for catalog
        // indexing, even though key-pair is exactly the kind of credential
        // that can authenticate a headless background job. This test
        // failing on that line (before the table below was updated) is what
        // proved the gap was real; the updated expectation is the shipped
        // fix.
        let expected: &[(&str, &[(&str, &str)])] = &[
            (
                "bigquery",
                &[
                    ("service_account", "Service Account"),
                    ("adc", "Use this machine's Google credentials"),
                ],
            ),
            ("clickhouse", &[("password", "Password")]),
            (
                "snowflake",
                &[("password", "Password"), ("keypair", "Key Pair")],
            ),
            ("databricks", &[("token", "Personal Access Token")]),
            ("redshift", &[("password", "Password")]),
            ("postgres", &[("password", "Password")]),
            ("mysql", &[("password", "Password")]),
            ("sqlserver", &[("password", "Password")]),
            (
                "synapse",
                &[
                    ("sql", "SQL Authentication"),
                    ("service_principal", "Service Principal"),
                ],
            ),
            ("flaredb", &[]),
        ];

        assert_eq!(
            expected.len(),
            ALL_TYPES.len(),
            "test table must cover every registered type"
        );

        for (type_id, expected_modes) in expected {
            let meta = get_metadata_by_str(type_id)
                .unwrap_or_else(|| panic!("unknown datasource type {type_id}"));
            let actual: Vec<(&str, &str)> = meta
                .indexing_auth_modes()
                .map(|m| (m.mode_id.as_str(), m.display_name.as_str()))
                .collect();
            assert_eq!(
                &actual, expected_modes,
                "indexing auth modes mismatch for {type_id}"
            );
        }
    }

    #[test]
    fn indexing_auth_modes_excludes_oauth_by_construction() {
        // The filter is `supports_headless_indexing`, not an allowlist of
        // known-safe mode_ids -- so a future OAuth mode added to any type
        // (e.g. a new enterprise_oauth variant) can never silently appear in
        // the indexing selector just by existing in `auth_modes`.
        for (type_id, meta) in all_metadata() {
            for mode in meta.indexing_auth_modes() {
                assert!(
                    !mode.requires_oauth(),
                    "{type_id}'s indexing_auth_modes yielded an OAuth mode: {:?}",
                    mode.mode_id
                );
            }
        }
    }

    #[test]
    fn get_auth_mode_ids_returns_all() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let ids = bq.get_auth_mode_ids();
        assert_eq!(ids, vec!["enterprise_oauth", "service_account", "adc"]);

        let sy = get_metadata(&DatasourceType::Synapse);
        let ids = sy.get_auth_mode_ids();
        assert_eq!(ids, vec!["sql", "service_principal", "enterprise_oauth"]);
    }

    // --- Connection auth-mode ids (KYO-274) ---

    /// After KYO-274, `kyomi-ui`'s four `*AuthModeSection` components
    /// (BigQuery, Snowflake, Databricks, Synapse) no longer hardcode auth
    /// mode ids/labels/descriptions — they render whatever
    /// `DatasourceTypeInfo::connection_auth_modes` returns, which
    /// `get_datasource_types()` populates directly from `meta.auth_modes`
    /// for the type (see `kyomi-ui/src/server_fns/datasources.rs`). That
    /// means the UI's mode list is, by construction, always exactly this
    /// registry's `auth_modes` — there is no longer a second copy that can
    /// drift out of sync the way the BigQuery label text did before this
    /// ticket.
    ///
    /// This test pins today's known-good id list per provider as a
    /// regression guard: a future edit to any of these four types'
    /// `auth_modes` (add, remove, or reorder a mode) is still a real,
    /// user-visible change to what admins can select — this test forces
    /// that change to be a deliberate, reviewed edit here rather than a
    /// silent drift discovered later in the UI.
    #[test]
    fn connection_auth_mode_ids_match_expected_table() {
        let expected: &[(&str, &[&str])] = &[
            ("bigquery", &["enterprise_oauth", "service_account", "adc"]),
            ("snowflake", &["password", "oauth", "keypair"]),
            ("databricks", &["token", "oauth"]),
            ("synapse", &["sql", "service_principal", "enterprise_oauth"]),
        ];

        for (type_id, expected_ids) in expected {
            let meta = get_metadata_by_str(type_id)
                .unwrap_or_else(|| panic!("unknown datasource type {type_id}"));
            let actual: Vec<&str> = meta.auth_modes.iter().map(|m| m.mode_id.as_str()).collect();
            assert_eq!(
                &actual, expected_ids,
                "connection auth mode ids mismatch for {type_id}"
            );
        }
    }

    // --- inactive_auth_mode_connection_config_fields (KYO-702) ---

    #[test]
    fn bigquery_service_account_active_strips_oauth_pair() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let inactive = bq.inactive_auth_mode_connection_config_fields("service_account");
        assert_eq!(inactive, vec!["oauth_client_id", "oauth_client_secret"]);
    }

    #[test]
    fn bigquery_enterprise_oauth_active_strips_service_account_json() {
        let bq = get_metadata(&DatasourceType::BigQuery);
        let inactive = bq.inactive_auth_mode_connection_config_fields("enterprise_oauth");
        assert_eq!(inactive, vec!["service_account_json"]);
    }

    #[test]
    fn active_modes_own_fields_are_never_returned_as_inactive() {
        // A field owned by the active mode must never appear in its own
        // "inactive" set, for every mode of every type — not just the two
        // BigQuery cases above.
        for (type_id, meta) in all_metadata() {
            for mode in meta.auth_modes {
                let inactive = meta.inactive_auth_mode_connection_config_fields(&mode.mode_id);
                for owned in &mode.connection_config_fields {
                    assert!(
                        !inactive.contains(&owned.as_str()),
                        "{type_id}'s '{}' mode owns '{owned}', but it was returned as \
                         inactive while '{}' was the active mode",
                        mode.mode_id,
                        mode.mode_id
                    );
                }
            }
        }
    }

    #[test]
    fn snowflake_password_active_strips_oauth_pair_keeps_nothing_else() {
        // Snowflake has no service-account-style mode, so switching away
        // from "oauth" to "password" or "keypair" must strip exactly the
        // oauth_client_id/oauth_client_secret pair and nothing else.
        let sf = get_metadata(&DatasourceType::Snowflake);
        assert_eq!(
            sf.inactive_auth_mode_connection_config_fields("password"),
            vec!["oauth_client_id", "oauth_client_secret"]
        );
        assert_eq!(
            sf.inactive_auth_mode_connection_config_fields("keypair"),
            vec!["oauth_client_id", "oauth_client_secret"]
        );
        assert!(sf
            .inactive_auth_mode_connection_config_fields("oauth")
            .is_empty());
    }

    #[test]
    fn unknown_active_mode_id_treats_everything_as_inactive() {
        // A typo'd or absent-resolution mode id owns nothing, so the full
        // union is reported inactive rather than panicking or guessing.
        let bq = get_metadata(&DatasourceType::BigQuery);
        let inactive = bq.inactive_auth_mode_connection_config_fields("not_a_real_mode");
        assert_eq!(inactive, vec!["oauth_client_id", "oauth_client_secret", "service_account_json"]);
    }

    #[test]
    fn types_with_no_connection_config_fields_never_strip_anything() {
        // Postgres/MySQL/etc. auth modes never write connection_config
        // fields at all, so the inactive set must always be empty
        // regardless of which mode id is passed.
        for type_id in ["postgres", "mysql", "clickhouse", "redshift", "sqlserver"] {
            let meta = get_metadata_by_str(type_id)
                .unwrap_or_else(|| panic!("unknown datasource type {type_id}"));
            assert!(
                meta.inactive_auth_mode_connection_config_fields("password").is_empty(),
                "{type_id} should have no connection_config-owning auth modes"
            );
        }
    }

    // --- credential_fields (restored in KYO-518 after KYO-332 removed it) ---

    #[test]
    fn shared_credential_modes_publish_exactly_the_resolver_contract() {
        // `kyomi_datasource_drivers::resolve_shared_credentials` (kyomi-connect,
        // crates/kyomi-datasource/src/factory.rs) copies exactly two keys out of
        // `connection_config`: `shared_username` -> `username` and
        // `shared_password` -> `password`, and nothing else.
        //
        // `shared_credential_status` (kyomi-auth) validates `shared_<field>` for
        // every entry of `credential_fields` and returns "shared" only when all of
        // them are present. So a mode that offers the shared toggle must list
        // exactly those two fields — and this is a cross-repo contract nothing else
        // pins:
        //   * fewer fields than the resolver copies -> a secret the resolver will
        //     use is never validated, and readiness is claimed from partial data;
        //   * more fields than the resolver copies -> the extra `shared_<field>` is
        //     never written, so the mode reports "missing" forever and the shared
        //     toggle can never be satisfied.
        // Both directions fail; keep them aligned here rather than in a comment.
        for ds_type in &ALL_TYPES {
            for mode in get_metadata(ds_type).auth_modes.iter() {
                if !mode.supports_shared_credentials {
                    continue;
                }
                let expected: Vec<String> =
                    ["username", "password"].iter().map(|s| s.to_string()).collect();
                assert_eq!(
                    mode.credential_fields, expected,
                    "{:?} mode `{}` opts into shared credentials but its credential_fields \
                     do not match the two keys resolve_shared_credentials copies",
                    ds_type, mode.mode_id,
                );
            }
        }
    }

    #[test]
    fn credential_fields_per_mode_id_match_expected_table() {
        // The complete per-mode credential-field inventory. KYO-332 (#593) deleted
        // this field as unused and KYO-518 restored it, so the values now have
        // exactly one consumer (`shared_credential_status`) and would otherwise be
        // unpinned — a future mode added or flipped could silently carry a field
        // nobody copies or omit one everybody does.
        let expected: &[(&str, &[&str])] = &[
            ("password", &["username", "password"]),
            ("sql", &["username", "password"]),
            ("keypair", &["username", "password", "private_key"]),
            ("oauth", &["oauth_token"]),
            ("enterprise_oauth", &["oauth_token"]),
            ("token", &["access_token"]),
            ("service_principal", &["tenant_id", "client_id", "client_secret"]),
            ("service_account", &[]),
            ("adc", &[]),
            ("none", &[]),
        ];

        let mut seen = std::collections::BTreeSet::new();
        for ds_type in &ALL_TYPES {
            for mode in get_metadata(ds_type).auth_modes.iter() {
                seen.insert(mode.mode_id.as_str());
                let want = expected.iter().find(|(id, _)| *id == mode.mode_id.as_str());
                let Some((_, fields)) = want else {
                    panic!(
                        "{:?} mode `{}` has no credential_fields expectation in this table",
                        ds_type, mode.mode_id
                    );
                };
                assert_eq!(
                    &mode.credential_fields.iter().map(String::as_str).collect::<Vec<_>>(),
                    fields,
                    "{:?} mode `{}` credential_fields drifted",
                    ds_type,
                    mode.mode_id,
                );
            }
        }
        // Every entry in the table must actually exist somewhere in the registry,
        // so deleting a mode cannot quietly leave a stale row behind.
        for (id, _) in expected {
            assert!(seen.contains(id), "table row `{id}` matches no registry mode");
        }
    }
}
