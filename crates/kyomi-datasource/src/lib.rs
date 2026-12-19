// SPDX-License-Identifier: AGPL-3.0-or-later

//! kyomi-datasource-server — Server-side Connect registry and provider.
//!
//! This crate contains the server-side infrastructure for routing queries
//! through customer-deployed Kyomi Connect instances via WebSocket. It is the
//! only workspace crate that depends on `kyomi-datasource-drivers`; callers
//! use its named re-exports and wrapper functions (the driver's modules are
//! not re-exported).
//!
//! ## Architecture
//!
//! - **`connect::registry`** — Maps `datasource_config_id` to active WebSocket
//!   connections, with cross-replica routing via Redis pub/sub.
//! - **`connect::provider`** — `DatasourceProvider` implementation that routes
//!   queries through the registry to a Connect instance.

pub mod connect;

pub use connect::provider::ConnectProvider;
pub use connect::registry::ConnectRegistry;

// ---------------------------------------------------------------------------
// Re-exports from kyomi-datasource-drivers for backwards compatibility
// ---------------------------------------------------------------------------

// Type re-exports (no error-type issues — these are pure types)
pub use kyomi_datasource_drivers::{
    UserContext,
    DatasourceProvider, QueryResult, DryRunResult, DiscoveryResult,
    QueryStatus, ColumnInfo, SimpleType,
    provider::extract_string_col_from_batch,
};

// Named constants/type BigQuery callers outside the driver need (KYO-1019).
pub use kyomi_datasource_drivers::providers::bigquery::{
    OAUTH_DATA_CLIENT_ID, OAUTH_DATA_CLIENT_SECRET,
};
pub use kyomi_datasource_drivers::providers::google_adc::GoogleAccessToken;

// Timeout constants
pub use kyomi_datasource_drivers::{
    DATASOURCE_TIMEOUT_CONNECT, DATASOURCE_TIMEOUT_QUERY,
    DATASOURCE_TIMEOUT_DRY_RUN, OAUTH_REFRESH_TIMEOUT,
};

// Named re-exports from kyomi-datasource-drivers. The driver's modules are
// not re-exported (KYO-1019): `crates/kyomi-datasource` is the only workspace
// crate that may call the driver directly, and callers go through the
// wrapper functions below.
pub use kyomi_datasource_drivers::NetworkPolicy;
pub use kyomi_datasource_drivers::net_policy::ADDRESS_REFUSED;

// ---------------------------------------------------------------------------
// Wrapper functions that bridge kyomi_connect_protocol::Result → kyomi_core::Result
// ---------------------------------------------------------------------------
// The drivers crate returns kyomi_connect_protocol::Result, but monorepo code
// uses kyomi_core::Result. These thin wrappers provide backward compatibility.

/// Build a shared HTTP client with a proper User-Agent header.
pub fn http_client() -> kyomi_core::Result<reqwest::Client> {
    kyomi_datasource_drivers::http_client().map_err(Into::into)
}

/// Select an explicitly shared password identity before provider auth selection.
/// Snowflake prefers OAuth/key-pair fields and Redshift prefers IAM fields, so
/// retaining personal credentials would let them override the shared identity.
fn supported_shared_credentials(
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    connection_config: &serde_json::Value,
) -> Option<serde_json::Value> {
    if connection_config.get("shared_credentials") != Some(&serde_json::Value::Bool(true)) {
        return None;
    }
    let config = connection_config
        .as_object()?
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mode = kyomi_core::datasource_registry::get_metadata(ds_type)
        .get_active_auth_mode(&config)
        .ok()
        .flatten()?;
    mode.supports_shared_credentials.then(|| {
        kyomi_datasource_drivers::resolve_shared_credentials(
            connection_config,
            &serde_json::json!({}),
        )
    })
}

/// The server-owned ClickHouse endpoint a managed datasource may use.
///
/// Built from Kyomi's own server configuration, never from a datasource row
/// (KYO-1027). `database` is `Some` only for the sample datasource, whose
/// database comes from the sample ClickHouse configuration; analytics sites
/// keep their per-site database while the host/port/secure come from the
/// server's analytics ClickHouse configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedClickHouseEndpoint {
    pub host: String,
    pub port: u16,
    pub secure: bool,
    pub database: Option<String>,
}

/// Kyomi's own ClickHouse targets for its two server-provisioned datasources.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ManagedClickHouseTargets {
    pub sample_data: Option<ManagedClickHouseEndpoint>,
    pub analytics_site: Option<ManagedClickHouseEndpoint>,
}

static MANAGED_CLICKHOUSE_TARGETS: std::sync::OnceLock<ManagedClickHouseTargets> =
    std::sync::OnceLock::new();

/// Register Kyomi's own ClickHouse targets from the server configuration.
/// Called once at startup; a second registration is ignored.
pub fn set_managed_clickhouse_targets(targets: ManagedClickHouseTargets) {
    if MANAGED_CLICKHOUSE_TARGETS.set(targets).is_err() {
        tracing::warn!(
            "managed ClickHouse targets were already registered; ignoring a second registration"
        );
    }
}

fn managed_clickhouse_targets() -> ManagedClickHouseTargets {
    MANAGED_CLICKHOUSE_TARGETS.get().cloned().unwrap_or_default()
}

/// The address policy for this deployment: Kyomi Cloud refuses addresses inside
/// Kyomi's network using the one shared policy
/// ([`kyomi_mcp_client::is_public_address`]); self-hosted and the personal
/// desktop app dial as before.
pub fn network_policy_for_deployment(
    deployment: kyomi_core::datasource_registry::Deployment,
) -> NetworkPolicy {
    use kyomi_core::datasource_registry::Deployment;
    match deployment {
        Deployment::KyomiCloud => NetworkPolicy::restricted(kyomi_mcp_client::is_public_address),
        Deployment::SelfHosted => NetworkPolicy::unrestricted(),
    }
}

/// Resolve the effective connection config and policy for one datasource.
///
/// Only a server-marked managed ClickHouse datasource on Kyomi Cloud gets the
/// exemption, and only for the endpoint from `targets` (the server's own
/// ClickHouse config): the row's host/port/secure (and sample database) are
/// replaced and any SSH config stripped before the provider is built, so a
/// tampered row cannot redirect it. That server-owned connection then uses an
/// unrestricted policy; the shared address policy has no host:port exception.
/// Every customer datasource, and every datasource on self-hosted/desktop, gets
/// the deployment policy.
fn prepare_datasource(
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    connection_config: &serde_json::Value,
    deployment: kyomi_core::datasource_registry::Deployment,
    managed: Option<kyomi_core::ManagedDatasource>,
    targets: &ManagedClickHouseTargets,
) -> kyomi_core::Result<(serde_json::Value, NetworkPolicy)> {
    use kyomi_core::datasource_registry::{DatasourceType, Deployment};
    let policy = network_policy_for_deployment(deployment);
    if deployment != Deployment::KyomiCloud {
        return Ok((connection_config.clone(), policy));
    }
    let Some(kind) = managed else {
        return Ok((connection_config.clone(), policy));
    };
    if *ds_type != DatasourceType::ClickHouse {
        // The marker only ever names a managed ClickHouse datasource; on
        // another type it grants nothing.
        return Ok((connection_config.clone(), policy));
    }
    let target = match kind {
        kyomi_core::ManagedDatasource::SampleData => targets.sample_data.as_ref(),
        kyomi_core::ManagedDatasource::AnalyticsSite => targets.analytics_site.as_ref(),
    }
    .ok_or_else(|| {
        kyomi_core::Error::Internal(format!(
            "Kyomi's managed ClickHouse target for {kind} is not configured"
        ))
    })?;
    let mut effective = connection_config.clone();
    let object = effective.as_object_mut().ok_or_else(|| {
        kyomi_core::Error::BadRequest("Invalid datasource configuration".into())
    })?;
    // Kyomi-provisioned ClickHouse is dialled directly; a tampered row cannot
    // add an SSH bastion (or any other host) to redirect the connection.
    object.retain(|key, _| !key.starts_with("ssh_"));
    object.insert("host".to_string(), target.host.clone().into());
    object.insert("port".to_string(), target.port.into());
    object.insert("secure".to_string(), target.secure.into());
    if let Some(database) = &target.database {
        object.insert("database".to_string(), database.clone().into());
    }
    // The target was just replaced from Kyomi's server configuration and SSH
    // redirection stripped, so this connection dials only Kyomi's own service.
    // Every customer row stays on the restricted policy.
    Ok((effective, NetworkPolicy::unrestricted()))
}

/// Refuse a datasource whose host Kyomi would dial at an address this deployment
/// does not allow, without connecting (for save paths, so a refused host is
/// rejected when it is typed). With an SSH tunnel Kyomi dials the bastion;
/// otherwise the database host. Connect-type datasources are dialled by the
/// customer's own agent, never by Kyomi, so they are not checked.
///
/// `managed` is the server-owned marker from the datasource row (never from
/// user input). Only a marked managed ClickHouse datasource on Kyomi Cloud is
/// checked against the server's own ClickHouse target instead of its row config.
pub async fn check_datasource_hosts(
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    connection_type: &str,
    connection_config: &serde_json::Value,
    deployment: kyomi_core::datasource_registry::Deployment,
    managed: Option<kyomi_core::ManagedDatasource>,
) -> kyomi_core::Result<()> {
    if connection_type == "connect" {
        return Ok(());
    }
    let targets = managed_clickhouse_targets();
    let (effective, policy) = prepare_datasource(
        ds_type,
        connection_config,
        deployment,
        managed,
        &targets,
    )?;
    kyomi_datasource_drivers::check_datasource_hosts(ds_type, &effective, &policy)
        .await
        .map_err(|e| kyomi_core::Error::BadRequest(e.to_string()))
}

/// Read the host key an SSH bastion presents, dialling it only where `deployment`
/// allows.
pub async fn fetch_ssh_host_key(
    host: &str,
    port: u16,
    deployment: kyomi_core::datasource_registry::Deployment,
) -> kyomi_core::Result<kyomi_datasource_drivers::ssh_tunnel::HostKeyInfo> {
    kyomi_datasource_drivers::ssh_tunnel::fetch_host_key_with(
        host,
        port,
        &network_policy_for_deployment(deployment),
    )
    .await
    .map_err(|e| kyomi_core::Error::BadRequest(e.to_string()))
}

/// The pinned SSH host-key fingerprint in `connection_config`, or `None`.
pub fn ssh_pinned_fingerprint(
    connection_config: &serde_json::Value,
) -> kyomi_core::Result<Option<String>> {
    kyomi_datasource_drivers::ssh_tunnel::pinned_fingerprint(connection_config)
        .map_err(Into::into)
}

/// The pinned SSH host-key fingerprint, or an error when none is confirmed.
pub fn require_ssh_pinned_fingerprint(
    connection_config: &serde_json::Value,
) -> kyomi_core::Result<String> {
    kyomi_datasource_drivers::ssh_tunnel::require_pinned_fingerprint(connection_config)
        .map_err(Into::into)
}

/// The refusal for an SSH tunnel with no confirmed host key.
pub const SSH_HOST_KEY_UNCONFIRMED: &str =
    kyomi_datasource_drivers::ssh_tunnel::HOST_KEY_UNCONFIRMED;

/// Whether `connection_config` selects BigQuery's exact-string `adc` mode
/// (KYO-1019). Used to keep per-user credentials of an earlier auth mode out
/// of the ADC provider's refresh and billing-project paths.
fn is_adc_auth_mode(
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    connection_config: &serde_json::Value,
) -> bool {
    *ds_type == kyomi_core::datasource_registry::DatasourceType::BigQuery
        && connection_config
            .get("auth_mode")
            .and_then(serde_json::Value::as_str)
            == Some("adc")
}

/// Map a user-facing deployment refusal (`ensure_auth_mode_allowed`'s
/// `BadRequest`) to the prefix-free provider-construction error variant the
/// rest of the datasource paths already display (KYO-1019).
fn map_deployment_refusal(error: kyomi_core::Error) -> kyomi_core::Error {
    match error {
        kyomi_core::Error::BadRequest(msg) => kyomi_core::Error::DatasourceConnection(msg),
        other => other,
    }
}

/// Create a datasource provider from configuration.
pub async fn create_provider(
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    connection_config: &serde_json::Value,
    credentials: &serde_json::Value,
    user_context: Option<&UserContext>,
    deployment: kyomi_core::datasource_registry::Deployment,
    managed: Option<kyomi_core::ManagedDatasource>,
) -> kyomi_core::Result<Box<dyn DatasourceProvider>> {
    // On Kyomi Cloud an `adc` config is refused before any driver call, so
    // no credential file is read and the metadata server is never queried
    // (KYO-1019). Reads `connection_config` directly — the same object
    // handed to the driver below.
    kyomi_core::datasource_registry::ensure_auth_mode_allowed(ds_type, connection_config, deployment)
        .map_err(map_deployment_refusal)?;
    let targets = managed_clickhouse_targets();
    let (effective, policy) = prepare_datasource(
        ds_type,
        connection_config,
        deployment,
        managed,
        &targets,
    )?;
    let shared = supported_shared_credentials(ds_type, &effective);
    // An `adc` datasource never uses per-user credentials: an earlier auth
    // mode's leftover user blob could otherwise supply a stale billing
    // project to `resolve_billing_project` (KYO-1019).
    let no_credentials = serde_json::json!({});
    let driver_credentials = if is_adc_auth_mode(ds_type, connection_config) {
        &no_credentials
    } else {
        shared.as_ref().unwrap_or(credentials)
    };
    kyomi_datasource_drivers::create_provider_with_network(
        ds_type,
        &effective,
        driver_credentials,
        user_context,
        &policy,
    )
    .await
    .map_err(map_driver_error)
}

/// Keep a policy refusal as the one clear, user-facing sentence (not wrapped in
/// an `internal:` log prefix) when it crosses from the driver crate.
///
/// Driver `Provider` errors are messages written for the user (expired or
/// missing BigQuery credentials, refused address, ...), so they become
/// [`kyomi_core::Error::DatasourceConnection`] whose `Display` is
/// prefix-free (KYO-1019).
fn map_driver_error(error: kyomi_connect_protocol::Error) -> kyomi_core::Error {
    match error {
        kyomi_connect_protocol::Error::Provider(msg) => {
            kyomi_core::Error::DatasourceConnection(msg)
        }
        other => other.into(),
    }
}

/// Resolve a BigQuery access token together with its quota project, refusing
/// an `adc` config on Kyomi Cloud before any driver call (KYO-1019).
///
/// For `adc` the token comes from the machine's Application Default
/// Credentials and carries the credential's `quota_project_id`; for every
/// other mode it is the existing token with no quota project.
pub async fn resolve_bigquery_access(
    connection_config: &serde_json::Value,
    credentials: &serde_json::Value,
    user_context: Option<&UserContext>,
    deployment: kyomi_core::datasource_registry::Deployment,
) -> kyomi_core::Result<GoogleAccessToken> {
    kyomi_core::datasource_registry::ensure_auth_mode_allowed(
        &kyomi_core::datasource_registry::DatasourceType::BigQuery,
        connection_config,
        deployment,
    )
    .map_err(map_deployment_refusal)?;
    // `adc` never uses per-user credentials (KYO-1019).
    let no_credentials = serde_json::json!({});
    let driver_credentials =
        if is_adc_auth_mode(&kyomi_core::datasource_registry::DatasourceType::BigQuery, connection_config)
        {
            &no_credentials
        } else {
            credentials
        };
    kyomi_datasource_drivers::providers::bigquery::resolve_google_access(
        connection_config,
        driver_credentials,
        user_context,
    )
    .await
    .map_err(map_driver_error)
}

/// Exchange a BigQuery service-account JSON for an access token, using the
/// driver's fixed Google token endpoint (KYO-1019 wrapper).
pub async fn exchange_service_account_jwt(
    client: &reqwest::Client,
    connection_config: &serde_json::Value,
) -> kyomi_core::Result<(String, String)> {
    kyomi_datasource_drivers::providers::bigquery::exchange_service_account_jwt(
        client,
        connection_config,
    )
    .await
    .map_err(map_driver_error)
}

/// Resolve shared credentials from connection config.
pub fn resolve_shared_credentials(
    connection_config: &serde_json::Value,
    credentials: &serde_json::Value,
) -> serde_json::Value {
    kyomi_datasource_drivers::resolve_shared_credentials(connection_config, credentials)
}

/// Ensure personal OAuth credentials are valid (refresh if needed).
///
/// Explicit shared auth bypasses personal refresh and returns the personal blob
/// unchanged. Shared credentials are selected only when constructing a provider;
/// they must never become refresh output that callers persist to a personal row.
pub async fn ensure_valid_oauth_credentials(
    credentials: &serde_json::Value,
    connection_config: &serde_json::Value,
    ds_type: &kyomi_core::datasource_registry::DatasourceType,
    deployment: kyomi_core::datasource_registry::Deployment,
) -> kyomi_core::Result<serde_json::Value> {
    if supported_shared_credentials(ds_type, connection_config).is_some() {
        // This API returns personal credentials and may be persisted by callers.
        // Shared identity is selected only during provider construction.
        return Ok(credentials.clone());
    }
    if is_adc_auth_mode(ds_type, connection_config) {
        // `adc` has no per-user OAuth credentials to refresh; a stale blob
        // from an earlier auth mode must not be sent through the driver's
        // enterprise refresh path (KYO-1019).
        return Ok(credentials.clone());
    }
    kyomi_datasource_drivers::ensure_valid_oauth_credentials_with_network(
        credentials,
        connection_config,
        ds_type,
        &network_policy_for_deployment(deployment),
    )
    .await
    .map_err(map_driver_error)
}

/// Everything [`create_provider_from_parts`] needs, bundled so its signature
/// stays readable and under clippy's argument-count threshold.
pub struct ProviderBuildParts<'a> {
    /// Config ID of the datasource (used by `ConnectProvider`).
    pub datasource_id: &'a str,
    /// `"connect"` routes through the registry; anything else goes through the
    /// driver factory.
    pub connection_type: &'a str,
    /// Full JSON connection config from the datasource record.
    pub connection_config: &'a serde_json::Value,
    /// Resolved datasource type (e.g. BigQuery, ClickHouse).
    pub datasource_type: kyomi_core::datasource_registry::DatasourceType,
    /// Already-decrypted credentials JSON (pass `json!({})` if none).
    pub credentials: serde_json::Value,
    /// Pre-built user context for OAuth-based providers (may be `None` when
    /// the auth mode doesn't require it).
    pub user_context: Option<UserContext>,
    /// Registry for Connect-type datasource routing; only required when
    /// `connection_type == "connect"` — pass `None` to signal that Connect
    /// is not available (returns an error if the datasource needs it).
    pub connect_registry: Option<&'a ConnectRegistry>,
    /// Where Kyomi runs; on Kyomi Cloud addresses inside Kyomi's network are
    /// refused.
    pub deployment: kyomi_core::datasource_registry::Deployment,
    /// The server-owned marker from the datasource row, if any; only a marked
    /// managed ClickHouse datasource on Kyomi Cloud uses the server's own
    /// ClickHouse target.
    pub managed_datasource: Option<kyomi_core::ManagedDatasource>,
}

/// Create a datasource provider from pre-resolved parts.
///
/// Centralises the Connect-vs-direct branching and connection timeout logic
/// that was previously duplicated in `query_arrow.rs` and
/// `server_fns/datasources.rs`.
///
/// # Errors
///
/// Returns `kyomi_core::Error` on connection failure or timeout. The caller is
/// responsible for mapping this to the appropriate response type
/// (`StatusCode`, `ServerFnError`, etc.).
pub async fn create_provider_from_parts(
    parts: ProviderBuildParts<'_>,
) -> kyomi_core::Result<Box<dyn DatasourceProvider>> {
    let ProviderBuildParts {
        datasource_id,
        connection_type,
        connection_config,
        datasource_type,
        credentials,
        user_context,
        connect_registry,
        deployment,
        managed_datasource,
    } = parts;
    if connection_type == "connect" {
        // Server-side configuration issue (registry not wired up), not
        // something the user can act on — keep as `Internal`.
        let registry = connect_registry.ok_or_else(|| {
            kyomi_core::Error::Internal("Connect registry not available".into())
        })?;
        return Ok(Box::new(ConnectProvider::new(
            registry.clone(),
            datasource_id.to_string(),
        )));
    }

    // KYO-1019: direct connections refuse an `adc` config on Kyomi Cloud
    // before any driver call (the Connect branch above returned first: a
    // Connect agent resolves credentials on the customer's own machine).
    kyomi_core::datasource_registry::ensure_auth_mode_allowed(
        &datasource_type,
        connection_config,
        deployment,
    )
    .map_err(map_deployment_refusal)?;

    // OAuth refresh failure (e.g. re-authorization required) is
    // user-actionable — remap `Internal` to `DatasourceConnection` so it
    // surfaces prefix-free like the connect/timeout failures below.
    let credentials = ensure_valid_oauth_credentials(
        &credentials,
        connection_config,
        &datasource_type,
        deployment,
    )
    .await
    .map_err(|e| match e {
        kyomi_core::Error::Internal(msg) => kyomi_core::Error::DatasourceConnection(msg),
        other => other,
    })?;

    // Provider-build/connection failures below are user-actionable (bad
    // credentials, unreachable host) — use `DatasourceConnection` so the
    // message reaches the client without an `internal: ` prefix.
    match tokio::time::timeout(
        DATASOURCE_TIMEOUT_CONNECT,
        create_provider(
            &datasource_type,
            connection_config,
            &credentials,
            user_context.as_ref(),
            deployment,
            managed_datasource,
        ),
    )
    .await
    {
        Ok(Ok(p)) => Ok(p),
        Ok(Err(e)) if e.user_message() == ADDRESS_REFUSED => Err(e),
        Ok(Err(e)) => Err(kyomi_core::Error::DatasourceConnection(format!(
            "failed to connect to datasource: {e}"
        ))),
        Err(_) => Err(kyomi_core::Error::DatasourceConnection(
            "datasource connection timed out".into(),
        )),
    }
}


#[cfg(test)]
mod shared_credentials_tests {
    use super::*;
    use kyomi_core::datasource_registry::{DatasourceType, Deployment};
    use serde_json::json;

    #[tokio::test]
    async fn shared_password_identity_excludes_personal_oauth_keypair_and_iam_fields() {
        let personal = json!({"username": "personal", "password": "personal-password",
            "oauth_access_token": "personal-token", "oauth_refresh_token": "personal-refresh",
            "private_key": "personal-key", "iam": true, "oauth_token_expiry": "2000-01-01T00:00:00Z"});
        for ds_type in [DatasourceType::Snowflake, DatasourceType::Redshift] {
            let config = json!({"auth_mode": "password", "shared_credentials": true,
                "shared_username": "workspace-reader", "shared_password": "workspace-secret"});
            let unchanged = ensure_valid_oauth_credentials(&personal, &config, &ds_type, Deployment::SelfHosted)
                .await
                .unwrap();
            assert_eq!(unchanged, personal);
            assert_eq!(
                supported_shared_credentials(&ds_type, &config).unwrap(),
                json!({"username": "workspace-reader", "password": "workspace-secret"})
            );
            let mut disabled = config;
            disabled["shared_credentials"] = json!(false);
            assert!(supported_shared_credentials(&ds_type, &disabled).is_none());
        }
        let keypair = json!({"auth_mode": "keypair", "shared_credentials": true});
        assert!(supported_shared_credentials(&DatasourceType::Snowflake, &keypair).is_none());
    }
}

#[cfg(test)]
mod bigquery_adc_tests {
    use super::*;
    use kyomi_core::datasource_registry::{
        ADC_UNAVAILABLE_ON_KYOMI_CLOUD, DatasourceType, Deployment,
    };
    use serde_json::json;

    fn refused(error: kyomi_core::Error) {
        assert!(
            matches!(error, kyomi_core::Error::DatasourceConnection(_)),
            "must be a user-facing connection error, got {error:?}"
        );
        assert_eq!(error.user_message(), ADC_UNAVAILABLE_ON_KYOMI_CLOUD);
    }

    #[tokio::test]
    async fn create_provider_refuses_adc_on_kyomi_cloud_before_the_driver() {
        let err = create_provider(
            &DatasourceType::BigQuery,
            &json!({"auth_mode": "adc"}),
            &json!({}),
            None,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .err()
        .expect("adc must be refused on Kyomi Cloud");
        refused(err);
    }

    #[tokio::test]
    async fn create_provider_from_parts_refuses_adc_on_kyomi_cloud_but_accepts_connect() {
        let err = create_provider_from_parts(ProviderBuildParts {
            datasource_id: "ds-adc",
            connection_type: "direct",
            connection_config: &json!({"auth_mode": "adc"}),
            datasource_type: DatasourceType::BigQuery,
            credentials: json!({}),
            user_context: None,
            connect_registry: None,
            deployment: Deployment::KyomiCloud,
            managed_datasource: None,
        })
        .await
        .err()
        .expect("adc must be refused on Kyomi Cloud");
        refused(err);

        let registry = ConnectRegistry::new_local();
        create_provider_from_parts(ProviderBuildParts {
            datasource_id: "ds-connect-adc",
            connection_type: "connect",
            connection_config: &json!({"auth_mode": "adc"}),
            datasource_type: DatasourceType::BigQuery,
            credentials: json!({}),
            user_context: None,
            connect_registry: Some(&registry),
            deployment: Deployment::KyomiCloud,
            managed_datasource: None,
        })
        .await
        .expect("a Connect datasource resolves credentials on the customer's agent");
    }

    #[tokio::test]
    async fn resolve_bigquery_access_refuses_adc_on_kyomi_cloud() {
        let err = resolve_bigquery_access(
            &json!({"auth_mode": "adc"}),
            &json!({}),
            None,
            Deployment::KyomiCloud,
        )
        .await
        .expect_err("adc must be refused on Kyomi Cloud");
        refused(err);
    }

    #[tokio::test]
    async fn adc_skips_stale_per_user_oauth_refresh() {
        // A datasource switched from enterprise_oauth leaves a per-user blob
        // with an old refresh token and no readable expiry. `adc` must not
        // send that blob through the driver's enterprise refresh path (which
        // would fail on the stripped oauth_client_id) (KYO-1019).
        let stale = json!({
            "oauth_refresh_token": "stale-refresh-token",
            "oauth_token_expiry": "2000-01-01T00:00:00Z",
            "billing_project": "stale-user-billing-project"
        });
        let adc = json!({"auth_mode": "adc"});
        let out = ensure_valid_oauth_credentials(
            &stale,
            &adc,
            &DatasourceType::BigQuery,
            Deployment::SelfHosted,
        )
        .await
        .expect("adc has no per-user OAuth credentials to refresh");
        assert_eq!(out, stale, "the stale blob is neither refreshed nor modified");
    }

    #[tokio::test]
    async fn exchange_service_account_jwt_wrapper_delegates_without_network() {
        let err = exchange_service_account_jwt(
            &reqwest::Client::new(),
            &json!({"auth_mode": "service_account"}),
        )
        .await
        .unwrap_err();
        assert!(
            err.user_message().contains("service_account_json"),
            "wrapper must surface the driver's missing-key error: {}",
            err.user_message()
        );
    }

    #[tokio::test]
    async fn the_gate_does_not_treat_near_misses_as_adc() {
        for config in [
            json!({"auth_mode": "ADC"}),
            json!({"auth_mode": " adc"}),
            json!({"auth_mode": 123}),
            json!({"auth_mode": {"mode": "adc"}}),
        ] {
            let err = create_provider(
                &DatasourceType::BigQuery,
                &config,
                &json!({}),
                None,
                Deployment::KyomiCloud,
                None,
            )
            .await
            .err()
            .expect("no usable credentials for these configs");
            assert_ne!(
                err.user_message(),
                ADC_UNAVAILABLE_ON_KYOMI_CLOUD,
                "{config} must not be refused by the ADC gate"
            );
        }
    }

    #[test]
    fn only_kyomi_datasource_server_declares_the_driver_dependency() {
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let root = manifest_dir
            .parent()
            .and_then(std::path::Path::parent)
            .expect("workspace root");
        let root_manifest: toml::Value = toml::from_str(
            &std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml"),
        )
        .expect("parse root Cargo.toml");
        // The root `[workspace.dependencies]` entry is the one allowed
        // declaration.
        assert!(
            root_manifest["workspace"]["dependencies"]
                .get("kyomi-datasource-drivers")
                .is_some(),
            "the workspace dependency declaration is the allowed reference"
        );
        let members = root_manifest["workspace"]["members"]
            .as_array()
            .expect("workspace members array");
        let mut checked = 0;
        for member in members {
            let member = member.as_str().expect("member path string");
            let manifest_path = root.join(member).join("Cargo.toml");
            let manifest: toml::Value = toml::from_str(
                &std::fs::read_to_string(&manifest_path)
                    .unwrap_or_else(|e| panic!("read {}: {e}", manifest_path.display())),
            )
            .unwrap_or_else(|e| panic!("parse {}: {e}", manifest_path.display()));
            let package = manifest["package"]["name"]
                .as_str()
                .unwrap_or_else(|| panic!("{} has no package name", manifest_path.display()));
            checked += 1;
            if package == "kyomi-datasource-server" {
                continue;
            }
            for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                if let Some(dependencies) = manifest.get(table).and_then(toml::Value::as_table) {
                    assert!(
                        !dependencies.contains_key("kyomi-datasource-drivers"),
                        "{package}'s {table} must not declare kyomi-datasource-drivers; \
                         only kyomi-datasource-server (crates/kyomi-datasource) may call the \
                         driver directly"
                    );
                }
            }
            for target in ["target", "workspace"] {
                if let Some(targets) = manifest.get(target).and_then(toml::Value::as_table) {
                    for target_manifest in targets.values() {
                        for table in ["dependencies", "dev-dependencies", "build-dependencies"] {
                            if let Some(dependencies) =
                                target_manifest.get(table).and_then(toml::Value::as_table)
                            {
                                assert!(
                                    !dependencies.contains_key("kyomi-datasource-drivers"),
                                    "{package}'s target {target} {table} must not declare \
                                     kyomi-datasource-drivers"
                                );
                            }
                        }
                    }
                }
            }
        }
        assert!(checked >= 10, "expected every workspace member to be checked, got {checked}");
    }
}

#[cfg(test)]
mod network_policy_tests {
    use super::*;
    use kyomi_core::datasource_registry::{DatasourceType, Deployment};
    use kyomi_core::ManagedDatasource;
    use serde_json::json;

    const REFUSED: &str = "addresses inside Kyomi's network can't be used";

    fn targets(sample: Option<(&str, u16)>, analytics: Option<(&str, u16)>) -> ManagedClickHouseTargets {
        ManagedClickHouseTargets {
            sample_data: sample.map(|(host, port)| ManagedClickHouseEndpoint {
                host: host.to_string(),
                port,
                secure: false,
                database: Some("acme_analytics".into()),
            }),
            analytics_site: analytics.map(|(host, port)| ManagedClickHouseEndpoint {
                host: host.to_string(),
                port,
                secure: false,
                database: None,
            }),
        }
    }

    #[tokio::test]
    async fn kyomi_cloud_refuses_every_address_class_inside_the_network() {
        let policy = network_policy_for_deployment(Deployment::KyomiCloud);
        assert!(policy.is_restricted());
        for host in [
            "127.0.0.1",        // loopback
            "10.0.0.5",         // private
            "172.16.4.4",       // private
            "192.168.1.1",      // private
            "169.254.169.254",  // link-local / cloud metadata
            "0.0.0.0",          // unspecified
            "::1",              // v6 loopback
            "fd00::1",          // v6 unique-local
            "fe80::1",          // v6 link-local
            "::ffff:10.0.0.5",  // v4-mapped private
            "::ffff:169.254.169.254", // v4-mapped metadata
            "fd00:ec2::254",    // cloud metadata (v6)
        ] {
            let err = policy
                .resolve_checked(host, 5432)
                .await
                .err()
                .unwrap_or_else(|| panic!("{host} must be refused"));
            assert_eq!(err.to_string(), REFUSED, "{host}");
        }
        // CGNAT (shared address space), built from octets so the real-identifier
        // lint does not read it as a live public IPv4 fixture.
        let cgnat = std::net::Ipv4Addr::new(100, 64, 0, 1).to_string();
        let err = policy
            .resolve_checked(&cgnat, 5432)
            .await
            .err()
            .unwrap_or_else(|| panic!("{cgnat} must be refused"));
        assert_eq!(err.to_string(), REFUSED, "{cgnat}");
        assert!(policy.resolve_checked("2600:1:2:3::1", 5432).await.is_ok());
    }

    #[tokio::test]
    async fn self_hosted_and_personal_keep_reaching_private_addresses() {
        let policy = network_policy_for_deployment(Deployment::SelfHosted);
        assert!(!policy.is_restricted());
        for host in ["127.0.0.1", "10.0.0.5", "169.254.169.254"] {
            policy.resolve_checked(host, 5432).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_managed_target_comes_from_server_config_not_the_row() {
        let targets = targets(Some(("10.8.8.8", 8126)), Some(("10.8.8.9", 8127)));
        let tampered = json!({
            "host": "10.66.66.66", "port": 9999, "database": "evil", "secure": true,
            "shared_credentials": true, "shared_username": "u", "shared_password": "p",
            "ssh_enabled": true, "ssh_host": "10.77.77.77", "ssh_port": 22
        });
        let (sample, sample_policy) = prepare_datasource(
            &DatasourceType::ClickHouse,
            &tampered,
            Deployment::KyomiCloud,
            Some(ManagedDatasource::SampleData),
            &targets,
        )
        .unwrap();
        assert_eq!(sample["host"], "10.8.8.8");
        assert_eq!(sample["port"], 8126);
        assert_eq!(sample["database"], "acme_analytics");
        assert_eq!(sample["secure"], false);
        assert!(sample.get("ssh_enabled").is_none(), "tampered SSH config is stripped");
        assert!(sample.get("ssh_host").is_none());
        assert!(!sample_policy.is_restricted(), "only the server-owned target is exempt");

        let (analytics, analytics_policy) = prepare_datasource(
            &DatasourceType::ClickHouse,
            &tampered,
            Deployment::KyomiCloud,
            Some(ManagedDatasource::AnalyticsSite),
            &targets,
        )
        .unwrap();
        assert_eq!(analytics["host"], "10.8.8.9");
        assert_eq!(analytics["port"], 8127);
        assert_eq!(analytics["database"], "evil", "analytics keeps its per-site database");
        assert!(!analytics_policy.is_restricted(), "only the server-owned target is exempt");
    }

    #[tokio::test]
    async fn a_customer_datasource_is_refused_at_the_managed_host_and_port() {
        let targets = targets(Some(("10.8.8.8", 8126)), None);
        let row = json!({"host": "10.8.8.8", "port": 8126, "database": "d"});
        let (effective, policy) = prepare_datasource(
            &DatasourceType::ClickHouse,
            &row,
            Deployment::KyomiCloud,
            None,
            &targets,
        )
        .unwrap();
        let err = kyomi_datasource_drivers::check_datasource_hosts(
            &DatasourceType::ClickHouse,
            &effective,
            &policy,
        )
        .await
        .unwrap_err();
        assert_eq!(err.to_string(), REFUSED);
    }

    #[tokio::test]
    async fn marker_does_not_exempt_another_provider_type_or_a_missing_target() {
        let targets = targets(Some(("10.8.8.8", 8126)), None);
        let row = json!({"host": "10.8.8.8", "port": 8126, "database": "d"});
        let (_, policy) = prepare_datasource(
            &DatasourceType::Postgres,
            &row,
            Deployment::KyomiCloud,
            Some(ManagedDatasource::SampleData),
            &targets,
        )
        .unwrap();
        let err = policy.resolve_checked("10.8.8.8", 8126).await.unwrap_err();
        assert_eq!(err.to_string(), REFUSED);

        let err = prepare_datasource(
            &DatasourceType::ClickHouse,
            &row,
            Deployment::KyomiCloud,
            Some(ManagedDatasource::AnalyticsSite),
            &targets,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not configured"), "{err}");
    }

    #[tokio::test]
    async fn the_wrapper_refuses_a_private_host_on_cloud_and_tries_it_when_self_hosted() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = json!({"host": "127.0.0.1", "port": port, "database": "d", "ssl_mode": "disable"});
        let creds = json!({"username": "u", "password": "p"});
        let err = create_provider(
            &DatasourceType::Postgres,
            &config,
            &creds,
            None,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .err()
        .expect("refused on Kyomi Cloud");
        assert_eq!(err.to_string(), REFUSED);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
        let accept = tokio::spawn(async move { listener.accept().await.is_ok() });
        let _ = create_provider(
            &DatasourceType::Postgres,
            &config,
            &creds,
            None,
            Deployment::SelfHosted,
            None,
        )
        .await;
        assert!(accept.await.unwrap(), "self-hosted must still dial a private host");
    }

    #[tokio::test]
    async fn the_save_path_check_refuses_on_cloud_and_exempts_connect_and_self_hosted() {
        let config = json!({"host": "10.1.2.3", "database": "d"});
        let err = check_datasource_hosts(
            &DatasourceType::Postgres,
            "direct",
            &config,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, kyomi_core::Error::BadRequest(_)));
        assert_eq!(err.user_message(), REFUSED);
        check_datasource_hosts(
            &DatasourceType::Postgres,
            "connect",
            &config,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .unwrap();
        check_datasource_hosts(
            &DatasourceType::Postgres,
            "direct",
            &config,
            Deployment::SelfHosted,
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn fetching_a_host_key_from_a_private_bastion_is_refused_on_cloud() {
        let err = fetch_ssh_host_key("127.0.0.1", 22, Deployment::KyomiCloud).await.unwrap_err();
        assert_eq!(err.user_message(), REFUSED);
    }

    /// A tiny ClickHouse-like HTTP endpoint: answers every POST with 200 "UTC".
    async fn mock_clickhouse() -> std::net::SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 4096];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nUTC")
                        .await;
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn managed_sample_and_analytics_datasources_connect_on_cloud() {
        let addr = mock_clickhouse().await;
        set_managed_clickhouse_targets(ManagedClickHouseTargets {
            sample_data: Some(ManagedClickHouseEndpoint {
                host: addr.ip().to_string(),
                port: addr.port(),
                secure: false,
                database: Some("acme_analytics".into()),
            }),
            analytics_site: Some(ManagedClickHouseEndpoint {
                host: addr.ip().to_string(),
                port: addr.port(),
                secure: false,
                database: None,
            }),
        });
        let creds = json!({"username": "u", "password": "p"});
        for (kind, database) in [
            (ManagedDatasource::SampleData, "acme_analytics"),
            (ManagedDatasource::AnalyticsSite, "site_db"),
        ] {
            // A tampered row target must be ignored in favour of the server target.
            let row = json!({
                "host": "127.0.0.1", "port": 1, "database": database, "secure": false,
                "shared_credentials": true, "shared_username": "u", "shared_password": "p"
            });
            let provider = create_provider(
                &DatasourceType::ClickHouse,
                &row,
                &creds,
                None,
                Deployment::KyomiCloud,
                Some(kind),
            )
            .await
            .expect("managed datasource builds with the server target");
            assert!(provider.test_connection().await.unwrap(), "{kind}");
            provider.close().await;
        }
        // A customer datasource pointing at the same host:port is still refused.
        let row = json!({"host": addr.ip().to_string(), "port": addr.port(), "database": "x"});
        let err = create_provider(
            &DatasourceType::ClickHouse,
            &row,
            &creds,
            None,
            Deployment::KyomiCloud,
            None,
        )
        .await
        .err()
        .expect("customer must be refused");
        assert_eq!(err.to_string(), REFUSED);
    }
}
