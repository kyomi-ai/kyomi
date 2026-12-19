// SPDX-License-Identifier: AGPL-3.0-or-later

//! BigQuery catalog indexer.
//!
//! BigQuery catalog indexing uses the BigQuery REST API (datasets.list,
//! tables.list, tables.get), NOT SQL queries. This indexer resolves
//! credentials based on the configured `auth_mode`, resolves which
//! project(s) to index (see "Project Scope" below), then delegates to
//! `UserDatasetIndexer::index_workspace_catalog()` for the actual REST
//! API work.
//!
//! ## Project Scope (KYO-444)
//!
//! `connection_config["catalog_projects"]` has three possible states,
//! mirroring the three states `get_catalog_containers`
//! (`kyomi_agent::catalog::traits`) distinguishes for every SQL indexer:
//!
//! | State | Meaning |
//! |---|---|
//! | absent, or `null` | discover all projects accessible to the resolved access token |
//! | `[]` | the user explicitly cleared the project list — index nothing |
//! | `[...]` with entries | index exactly those projects |
//!
//! Before KYO-444 this indexer collapsed "absent" into the same "index
//! nothing" outcome as `[]`, so a brand-new datasource (which never has the
//! key at all — the create modal only writes it when the optional catalog
//! picker is filled in) indexed nothing, forever, indistinguishable from a
//! deliberate empty selection. See [`classify_configured_project_scope`].
//!
//! Every terminal path here — skip, failure, or a successful delegation to
//! `UserDatasetIndexer` — writes a `catalog_refresh_status` the Catalog tab
//! renders, so a run that gave up looks different from a run that never
//! started.
//!
//! ## Auth Modes
//!
//! - **service_account** (default, KYO-704) — GCP service account JSON in
//!   `connection_config`.
//!
//! - **enterprise_oauth** — workspace-level OAuth with per-datasource
//!   client credentials in `connection_config`. Checked at the start of the
//!   run with `ensure_valid_oauth_credentials()`.
//!
//! - **adc** — the machine's Google Application Default Credentials
//!   (KYO-1019), resolved through `resolve_bigquery_access`. Self-hosted and
//!   personal deployments only: Kyomi Cloud refuses an `adc` config before any
//!   ADC lookup.
//!
//! - **kyomi_oauth** (retired, KYO-704) — user connected via Kyomi's Google
//!   OAuth. No longer selectable for a new or re-saved datasource, and no
//!   longer the fallback for an absent `auth_mode`; a pre-KYO-704 row still
//!   carrying this value falls into the catch-all branch below and keeps
//!   indexing off whatever token that user already granted — this indexer
//!   does not request any new scopes on its behalf. Tokens, where still
//!   present, live in the user's `oauth_data` and are refreshed via
//!   `build_required_datasource_user_context()`, which takes the Google OAuth
//!   client from `Config` and keeps the token load/refresh error.
//!
//! ### Token lifetime (KYO-1028)
//!
//! No auth mode holds a token for the run. Every REST request (each page of a
//! listing too) gets its token from the wrapper's `resolve_bigquery_access`,
//! which serves kyomi-datasource's shared Google token cache and renews
//! tokens in memory before they expire.
//!
//! ### Token resolution failures (KYO-449)
//!
//! Each auth-mode branch above can fail to produce an access token —
//! an expired/revoked OAuth grant, a rotated or under-scoped service
//! account, missing workspace OAuth client credentials, missing/expired ADC.
//! Before KYO-449 these branches `return`ed a `CatalogIndexResult::error(..)`
//! straight to the caller without ever calling `update_datasource_status`,
//! so the failure was silent: the Catalog tab showed zero tables, "Last
//! indexed: never", no error — the same silence KYO-444 fixed on the
//! project-scope branches below, just on an earlier early-exit path. All
//! three now go through [`record_failure`] with a message worded for that
//! specific auth mode (a rotated service account reads differently from an
//! expired user OAuth token that needs reconnecting), so the reason is both
//! visible and actionable in the Catalog tab.

use async_trait::async_trait;
use kyomi_core::datasource_registry::DatasourceType;
use kyomi_embed::EmbeddingService;
use serde_json::Value;
use tracing::{info, warn};

use crate::catalog::traits::CatalogIndexer;
use kyomi_auth::catalog::helpers::{
    update_datasource_last_refresh, update_datasource_status, IndexerContext,
};
use kyomi_auth::catalog::indexers::user_dataset::{AccessTokenSource, UserDatasetIndexer};
use kyomi_auth::catalog::types::CatalogIndexResult;
use kyomi_auth::google_oauth::list_active_google_projects;

/// BigQuery catalog indexer.
///
/// Builds a per-request token source based on `auth_mode`, resolves the project
/// scope to index (see the module doc's "Project Scope" table), and
/// delegates to `UserDatasetIndexer::index_workspace_catalog()`.
pub struct BigQueryIndexer {
    /// Source of the Google OAuth client (`google_oauth_client_id` /
    /// `google_oauth_client_secret`) that `kyomi_oauth` renews its token with.
    pub config: std::sync::Arc<kyomi_core::Config>,
}

#[async_trait]
impl CatalogIndexer for BigQueryIndexer {
    async fn index_catalog(
        &self,
        ctx: &IndexerContext,
        db: &kyomi_core::DbPool,
        embedding: &EmbeddingService,
        user_email: Option<&str>,
        credentials: Option<&Value>,
        max_tables_per_dataset: Option<usize>,
    ) -> CatalogIndexResult {
        // KYO-704: an absent `auth_mode` now resolves to `service_account`,
        // matching the registry default
        // (`DatasourceTypeMetadata::get_active_auth_mode`) now that
        // `kyomi_oauth` is retired. An explicit `auth_mode: "kyomi_oauth"`
        // on a pre-KYO-704 row is unaffected by this default and still
        // falls into the catch-all branch below.
        let configured_mode = ctx
            .connection_config
            .get("auth_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("service_account");
        // A dedicated indexing credential selects its own BigQuery auth mode
        // (KYO-1019): `adc` uses the machine's Google credentials,
        // `service_account` uses the key supplied under
        // `indexing_credentials`. The decrypted connection_config carries it
        // on every indexing path (scheduler, manual Refresh Now, post-create);
        // the passed credentials argument also carries it from the scheduler.
        let dedicated_indexing = ctx
            .connection_config
            .get("indexing_credentials")
            .filter(|v| v.is_object())
            .or_else(|| {
                credentials.filter(|c| c.get("type").and_then(|v| v.as_str()).is_some())
            });
        let dedicated_mode = dedicated_indexing
            .and_then(|c| c.get("type"))
            .and_then(|v| v.as_str());
        let auth_mode = match dedicated_mode {
            Some("adc") => "adc",
            Some("service_account") => "service_account",
            _ => configured_mode,
        };

        info!(
            workspace_id = ctx.workspace_id,
            datasource_config_id = ctx.datasource_config_id,
            auth_mode,
            "BigQuery background indexer starting"
        );

        // 1. Build the token source for `auth_mode`.
        //
        // KYO-449: each failure here used to `return
        // CatalogIndexResult::error(...)` directly — bypassing
        // `update_datasource_status` entirely, so a token-resolution
        // failure left `catalog_refresh_status` at whatever it was before
        // (usually never-set) and the Catalog tab showed zero tables, "Last
        // indexed: never", no error — the exact silence KYO-444 fixed on
        // the project-scope branches. Routing through `record_failure`
        // writes a visible `"failed"` status with a per-auth-mode,
        // actionable reason, and — matching every other `record_failure`
        // call site — deliberately does NOT stamp `last_catalog_refresh`,
        // so a broken datasource doesn't look freshly indexed and isn't
        // rate-limited out of hourly retries by `can_refresh_now`.
        //
        // KYO-1028: the run does not hold a token. Every REST request asks
        // `token_source` for one, and the first request is made here so a
        // broken credential still fails the run up front.
        let token_source = match build_token_source(db, &self.config, ctx, auth_mode, user_email, credentials)
            .await
        {
            Ok(source) => source,
            Err(e) => {
                return record_failure(db, ctx, &auth_failure_message(auth_mode, &e)).await;
            }
        };
        if let Err(e) = token_source.access_token().await {
            return record_failure(db, ctx, &auth_failure_message(auth_mode, &e.to_string()))
                .await;
        }

        // 2. Resolve which project(s) to index (KYO-444 — see the module
        // doc for the three-state table this mirrors). Extracted into
        // `resolve_project_scope` so the decision — including the
        // populated-but-filters-to-empty case — is directly unit-testable
        // without needing a real access token.
        let catalog_projects = match resolve_project_scope(db, ctx, &token_source).await {
            Ok(projects) => projects,
            Err(result) => return *result,
        };

        info!(
            workspace_id = ctx.workspace_id,
            projects = ?catalog_projects,
            "BigQuery indexing {} project(s)",
            catalog_projects.len()
        );

        // 3. Delegate to UserDatasetIndexer for the actual REST API work
        UserDatasetIndexer::index_workspace_catalog(
            db,
            embedding,
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            &token_source,
            &catalog_projects,
            max_tables_per_dataset,
        )
        .await
    }
}

// ─── Project scope resolution (KYO-444) ────────────────────────────────────────

/// The three states BigQuery's `catalog_projects` scope key in
/// `connection_config` can be in, mirroring the three states
/// `get_catalog_containers` (`kyomi_agent::catalog::traits`) distinguishes
/// for every SQL indexer. Before KYO-444, this indexer derived its decision
/// from `catalog_projects.is_empty()` alone, which cannot tell "the key is
/// absent" apart from "the key is `[]`" — both produced an empty `Vec` and
/// both were treated as "index nothing". Representing `DiscoverAll` and
/// `ExplicitlyEmpty` as distinct enum variants (rather than re-deriving the
/// distinction from `is_empty()` at each call site) makes *that* collapse a
/// type error, not just a code-review nit.
///
/// `Explicit`'s own empty case is a narrower guarantee: a populated key that
/// filters down to zero valid project IDs (e.g. `[123, true, null]`) still
/// produces `Explicit(vec![])`, indistinguishable at the type level from a
/// real, non-empty `Explicit`. Only the runtime `is_empty()` guard in
/// `resolve_project_scope` — not this enum — keeps that case from silently
/// proceeding to index zero projects.
#[derive(Debug, PartialEq, Eq)]
enum ConfiguredProjectScope {
    /// Key absent, or present as JSON `null` — discover all projects
    /// accessible to the resolved access token.
    DiscoverAll,
    /// Key present as `[]` — the user explicitly cleared the project list.
    /// Index nothing; this is a genuine skip, not a defect.
    ExplicitlyEmpty,
    /// Key present with one or more entries — index exactly those projects.
    /// May still be `Explicit(vec![])` after filtering out non-string
    /// entries; `resolve_project_scope` is what checks for that and skips
    /// rather than proceeding to index zero projects.
    Explicit(Vec<String>),
}

/// Classify `connection_config["catalog_projects"]` into the three states
/// above. Pure and synchronous so it's directly unit-testable without a
/// network call, following the shape of `connection_step_satisfied_from`
/// (`kyomi-ui/src/pages/settings/datasources.rs`).
fn classify_configured_project_scope(connection_config: &Value) -> ConfiguredProjectScope {
    match connection_config.get("catalog_projects") {
        None | Some(Value::Null) => ConfiguredProjectScope::DiscoverAll,
        Some(Value::Array(arr)) if arr.is_empty() => ConfiguredProjectScope::ExplicitlyEmpty,
        Some(Value::Array(arr)) => {
            let projects: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            ConfiguredProjectScope::Explicit(projects)
        }
        // Unexpected type (e.g. a stray string or number) — discover all as
        // a fallback, mirroring `get_catalog_containers`'s treatment of the
        // same case.
        Some(_) => ConfiguredProjectScope::DiscoverAll,
    }
}

/// Resolve which BigQuery project(s) `index_catalog` should index, or
/// short-circuit with a terminal `CatalogIndexResult` (a recorded skip or
/// failure) for the KYO-444 three-state handling.
///
/// Returns `Ok(projects)` — always non-empty — when indexing should
/// proceed, or `Err(result)` for every early-return case, so the caller can
/// simply propagate `result`. Splitting this out of `index_catalog` makes
/// the decision testable on its own: in particular, `Explicit(_)` filtering
/// down to zero valid project IDs never reaches `list_active_google_projects`
/// at all, so this is directly exercisable with a token source that panics
/// if asked.
async fn resolve_project_scope(
    db: &kyomi_core::DbPool,
    ctx: &IndexerContext,
    token_source: &dyn AccessTokenSource,
) -> Result<Vec<String>, Box<CatalogIndexResult>> {
    match classify_configured_project_scope(&ctx.connection_config) {
        ConfiguredProjectScope::Explicit(projects) if !projects.is_empty() => Ok(projects),
        ConfiguredProjectScope::Explicit(_) => Err(Box::new(
            record_skip(
                db,
                ctx,
                "BigQuery catalog_projects contained no valid project IDs — nothing to index.",
            )
            .await,
        )),
        ConfiguredProjectScope::ExplicitlyEmpty => Err(Box::new(
            record_skip(
                db,
                ctx,
                "BigQuery catalog indexing configured with zero projects \
                 (catalog_projects: []) — nothing to index.",
            )
            .await,
        )),
        ConfiguredProjectScope::DiscoverAll => {
            info!(
                workspace_id = ctx.workspace_id,
                datasource_config_id = ctx.datasource_config_id,
                "no BigQuery catalog_projects configured, discovering all accessible projects"
            );

            let projects = match token_source.access_token().await {
                Ok(access_token) => list_active_google_projects(&access_token).await,
                Err(e) => Err(e),
            };
            match projects {
                Ok(projects) if projects.is_empty() => Err(Box::new(
                    record_skip(
                        db,
                        ctx,
                        "No BigQuery projects are accessible to this account.",
                    )
                    .await,
                )),
                Ok(projects) => Ok(projects.into_iter().map(|p| p.project_id).collect()),
                Err(e @ kyomi_core::Error::DatasourceConnection(_)) => {
                    // An ADC refusal/expired-login message is already a
                    // complete user-facing sentence naming the fix (KYO-1019).
                    Err(Box::new(record_failure(db, ctx, e.user_message()).await))
                }
                Err(e) => {
                    // Commonly `resourcemanager.projects.list` denied — e.g.
                    // a service account scoped only to "BigQuery Job User".
                    // Degrade to a recorded, visible failure rather than a
                    // silent skip or a propagated error, mirroring
                    // `discover_datasource_resources`'s treatment of the
                    // same denial (server_fns/datasources.rs).
                    warn!(
                        workspace_id = ctx.workspace_id,
                        datasource_config_id = ctx.datasource_config_id,
                        error = %e,
                        "BigQuery project discovery failed"
                    );
                    let msg = format!(
                        "Failed to list accessible BigQuery projects: {e}. If this account's \
                         IAM role lacks resourcemanager.projects.list (e.g. \"BigQuery Job \
                         User\"), configure specific projects in datasource settings instead \
                         of relying on discovery."
                    );
                    Err(Box::new(record_failure(db, ctx, &msg).await))
                }
            }
        }
    }
}

/// Record a "skip" outcome: `catalog_refresh_status = idle` with `reason`
/// carried in the progress envelope's `warnings` array (so
/// `get_catalog_stats`'s `extract_refresh_warnings` surfaces it in the
/// Catalog tab — `refresh_failure_reason` only reads `"failed"` runs, so a
/// reason for an `"idle"` run has to travel as a warning instead), then
/// stamp `last_catalog_refresh`.
///
/// Stamping `last_catalog_refresh` here mirrors `index_catalog_sql`'s
/// treatment of an explicitly-empty container scope: a deliberate,
/// nothing-to-do run still counts as a completed refresh. Without this, the
/// Catalog tab cannot distinguish "indexing ran and found nothing to do"
/// from "indexing never ran" — the exact silence KYO-444 exists to fix.
async fn record_skip(
    db: &kyomi_core::DbPool,
    ctx: &IndexerContext,
    reason: &str,
) -> CatalogIndexResult {
    let _ = update_datasource_status(
        db,
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        "idle",
        None,
        None,
        &[reason.to_string()],
    )
    .await;
    let _ = update_datasource_last_refresh(db, &ctx.datasource_config_id).await;

    CatalogIndexResult::skipped(reason).with_ids(&ctx.datasource_config_id, &ctx.workspace_id)
}

/// Record a "failed" outcome: `catalog_refresh_status = failed` with
/// `message` as the recorded error (read by `get_catalog_stats` as
/// `refresh_failure_reason`). Does **not** stamp `last_catalog_refresh` —
/// nothing was refreshed, mirroring `index_catalog_sql`'s treatment of a
/// discovery failure (e.g. a schema-listing permission error), which also
/// leaves the timestamp untouched.
async fn record_failure(
    db: &kyomi_core::DbPool,
    ctx: &IndexerContext,
    message: &str,
) -> CatalogIndexResult {
    let _ = update_datasource_status(
        db,
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        "failed",
        None,
        Some(message),
        &[],
    )
    .await;

    CatalogIndexResult::error(message).with_ids(&ctx.datasource_config_id, &ctx.workspace_id)
}

// ─── Auth mode token source ────────────────────────────────────────────────────

/// Gives each REST request a token from kyomi-datasource's shared Google token
/// cache (`resolve_bigquery_access`), the same cache queries use. It renews
/// nothing itself: the cache serves a token with time left and renews it in
/// memory before it expires, in every auth mode.
pub(crate) struct GoogleTokenSource {
    connection_config: Value,
    credentials: Value,
    user_context: Option<kyomi_datasource_server::UserContext>,
    deployment: kyomi_core::datasource_registry::Deployment,
}

#[async_trait]
impl AccessTokenSource for GoogleTokenSource {
    async fn access_token(&self) -> kyomi_core::Result<kyomi_datasource_server::GoogleAccessToken> {
        kyomi_datasource_server::resolve_bigquery_access(
            &self.connection_config,
            &self.credentials,
            self.user_context.as_ref(),
            self.deployment,
        )
        .await
    }
}

impl GoogleTokenSource {
    /// A `service_account` source for `connection_config` (a decrypted
    /// datasource config holding `service_account_json`).
    pub(crate) fn service_account(
        connection_config: &Value,
        deployment: kyomi_core::datasource_registry::Deployment,
    ) -> Result<Self, String> {
        Ok(Self {
            connection_config: with_auth_mode(connection_config, "service_account")?,
            credentials: serde_json::json!({}),
            user_context: None,
            deployment,
        })
    }
}

/// `connection_config` with `auth_mode` set to the mode the caller chose.
/// `resolve_google_access` reads the mode from the config and defaults an
/// absent one to `kyomi_oauth`, so a mode chosen here must be written into it.
fn with_auth_mode(connection_config: &Value, mode: &str) -> Result<Value, String> {
    let mut config = connection_config.clone();
    config
        .as_object_mut()
        .ok_or("the datasource's connection config is not a JSON object")?
        .insert("auth_mode".to_string(), Value::String(mode.to_string()));
    Ok(config)
}

/// The inputs `resolve_google_access` needs for `auth_mode`.
async fn build_token_source(
    db: &kyomi_core::DbPool,
    config: &kyomi_core::Config,
    ctx: &IndexerContext,
    auth_mode: &str,
    user_email: Option<&str>,
    provided_credentials: Option<&Value>,
) -> Result<GoogleTokenSource, String> {
    let (mode, credentials, user_context) = match auth_mode {
        "service_account" => ("service_account", serde_json::json!({}), None),
        "adc" => ("adc", serde_json::json!({}), None),
        "enterprise_oauth" => (
            "enterprise_oauth",
            resolve_enterprise_oauth_credentials(db, ctx, user_email, provided_credentials)
                .await?,
            None,
        ),
        _ => (
            "kyomi_oauth",
            serde_json::json!({}),
            Some(resolve_kyomi_oauth_user_context(db, config, ctx, user_email).await?),
        ),
    };
    // `resolve_google_access` reads `auth_mode` from the connection config and
    // defaults an absent one to `kyomi_oauth`; this indexer defaults it to
    // `service_account` (KYO-704), so hand over the mode chosen here.
    let mut connection_config = with_auth_mode(&ctx.connection_config, mode)?;
    if mode == "service_account" {
        // Dedicated service-account indexing credentials (KYO-1019) supply the
        // key through `indexing_credentials.service_account_json` rather than
        // the datasource's own `service_account_json`.
        let dedicated_sa = ctx
            .connection_config
            .get("indexing_credentials")
            .filter(|ic| ic.get("type").and_then(Value::as_str) == Some("service_account"))
            .and_then(|ic| ic.get("service_account_json"))
            .or_else(|| {
                provided_credentials
                    .filter(|c| c.get("type").and_then(Value::as_str) == Some("service_account"))
                    .and_then(|c| c.get("service_account_json"))
            });
        if let Some(sa) = dedicated_sa {
            connection_config["service_account_json"] = sa.clone();
        }
    }
    Ok(GoogleTokenSource {
        connection_config,
        credentials,
        user_context,
        deployment: ctx.deployment,
    })
}

/// The per-mode wording of a failure to get the first token (KYO-449).
fn auth_failure_message(auth_mode: &str, cause: &str) -> String {
    match auth_mode {
        "service_account" => format!(
            "BigQuery service account authentication failed: {cause}. The \
             service account JSON in datasource settings may have been \
             rotated, revoked, or lost a required IAM role — verify it \
             in the Google Cloud console and update it in datasource \
             settings if needed."
        ),
        "enterprise_oauth" => format!(
            "BigQuery enterprise OAuth credentials failed to resolve: {cause}. \
             The workspace's OAuth client credentials for this datasource \
             may be invalid or revoked — reconfigure them in datasource \
             settings."
        ),
        // ADC errors from the driver are already complete, user-facing
        // sentences naming the fix (KYO-1019).
        "adc" => cause.to_string(),
        _ => format!(
            "BigQuery's connected Google account needs to be reconnected: \
             {cause}. Reconnect this datasource's Google account in datasource \
             settings to restore catalog indexing."
        ),
    }
}

/// Resolve the credentials for `enterprise_oauth` auth mode.
///
/// Uses `ensure_valid_oauth_credentials()` to refresh the token if expired,
/// as the query path does, and persists refreshed credentials back to the
/// database. Later renewals during the run are the token cache's.
async fn resolve_enterprise_oauth_credentials(
    db: &kyomi_core::DbPool,
    ctx: &IndexerContext,
    user_email: Option<&str>,
    provided_credentials: Option<&Value>,
) -> Result<Value, String> {
    // Resolve credentials (provided → shared → stored user creds)
    let credentials = crate::catalog::traits::resolve_indexing_credentials(
        db,
        ctx,
        user_email,
        provided_credentials,
    )
    .await
    .ok_or("No credentials available for enterprise_oauth BigQuery")?;

    // Refresh if expired
    let refreshed = kyomi_datasource_server::ensure_valid_oauth_credentials(
        &credentials,
        &ctx.connection_config,
        &DatasourceType::BigQuery,
        ctx.deployment,
    )
    .await
    .map_err(|e| format!("{e}"))?;

    // If credentials changed (token was refreshed), persist them back
    if refreshed != credentials
        && let Some(email) = user_email
        && let Some(user_id) = resolve_user_id(db, email).await
    {
        let _ = kyomi_auth::datasource_service::save_user_credential(
            db,
            &ctx.encryption_key,
            &user_id,
            &ctx.datasource_config_id,
            &ctx.workspace_id,
            &refreshed,
        )
        .await;
        info!(
            user_id,
            "Persisted refreshed enterprise_oauth credentials"
        );
    }

    Ok(refreshed)
}

/// The `UserContext` for `kyomi_oauth` auth mode (retired, KYO-704 — reached
/// only for a pre-KYO-704 row that still names it explicitly, not as a
/// default).
///
/// The user connected via Kyomi's own Google OAuth flow. Their tokens are in
/// `oauth_data` (encrypted on the `users` table);
/// `build_required_datasource_user_context` refreshes them if expired,
/// persists them, adds the Google OAuth client from `Config` so the token
/// cache can renew the token during the run, and returns the token
/// load/refresh error so the run records why it could not get a token.
async fn resolve_kyomi_oauth_user_context(
    db: &kyomi_core::DbPool,
    config: &kyomi_core::Config,
    ctx: &IndexerContext,
    user_email: Option<&str>,
) -> Result<kyomi_datasource_server::UserContext, String> {
    let email = user_email.filter(|s| !s.is_empty()).ok_or(
        "kyomi_oauth requires a user email for token refresh, but none was provided. \
         Ensure the workspace has an owner.",
    )?;

    let user_id = resolve_user_id(db, email)
        .await
        .ok_or_else(|| format!("User not found for email: {email}"))?;

    let client_id = config.google_oauth_client_id.as_deref().ok_or(
        "Google OAuth client id is not configured — required for kyomi_oauth background refresh",
    )?;
    let client_secret = config.google_oauth_client_secret.as_deref().ok_or(
        "Google OAuth client secret is not configured — required for kyomi_oauth background refresh",
    )?;

    kyomi_auth::google_oauth::build_required_datasource_user_context(
        db,
        &user_id,
        &ctx.encryption_key,
        client_id,
        client_secret,
        email.to_string(),
        ctx.workspace_id.clone(),
    )
    .await
    .map_err(|e| format!("{e}"))
}

// ─── Helpers ───────────────────────────────────────────────────────────────────

/// Look up a user_id from an email address.
async fn resolve_user_id(db: &kyomi_core::DbPool, email: &str) -> Option<String> {
    let row: Option<String> = match db {
        kyomi_core::DbPool::Postgres(pg) => {
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE email = $1")
                .bind(email)
                .fetch_optional(pg)
                .await
                .ok()
                .flatten()
        }
        kyomi_core::DbPool::Sqlite(sq) => {
            sqlx::query_scalar::<_, String>("SELECT user_id FROM users WHERE email = $1")
                .bind(email)
                .fetch_optional(sq)
                .await
                .ok()
                .flatten()
        }
    };

    row
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token source that must never be asked: scope decisions that need no
    /// Google call must not fetch a token either.
    struct NeverAskedForToken;

    #[async_trait]
    impl AccessTokenSource for NeverAskedForToken {
        async fn access_token(
            &self,
        ) -> kyomi_core::Result<kyomi_datasource_server::GoogleAccessToken> {
            panic!("the project scope was decided without a Google request");
        }
    }

    #[test]
    fn bigquery_indexer_exists() {
        // Verify the struct exists and can be instantiated
        let _indexer = BigQueryIndexer {
            config: std::sync::Arc::new(kyomi_core::Config::test_config()),
        };
    }

    // ── classify_configured_project_scope (KYO-444) ─────────────────────
    //
    // These call the real function the indexer uses, not a reimplementation
    // — the pre-fix version of this test module asserted
    // `catalog_projects_empty_when_missing` produced an *empty Vec*, which
    // was itself an assertion of the bug: a missing key must never be
    // treated the same as an explicitly emptied list.

    #[test]
    fn scope_absent_key_discovers_all() {
        let config = serde_json::json!({});
        assert_eq!(
            classify_configured_project_scope(&config),
            ConfiguredProjectScope::DiscoverAll,
            "a brand-new datasource has no catalog_projects key at all (the create modal \
             only writes it when the optional catalog picker is filled in) — it must \
             discover all accessible projects, not be treated as \"index nothing\" (KYO-444)"
        );
    }

    #[test]
    fn scope_null_key_discovers_all() {
        let config = serde_json::json!({"catalog_projects": null});
        assert_eq!(
            classify_configured_project_scope(&config),
            ConfiguredProjectScope::DiscoverAll
        );
    }

    #[test]
    fn scope_explicit_empty_array_skips() {
        let config = serde_json::json!({"catalog_projects": []});
        assert_eq!(
            classify_configured_project_scope(&config),
            ConfiguredProjectScope::ExplicitlyEmpty,
            "an explicitly cleared project list is a genuine skip and must stay \
             distinguishable from an absent key (KYO-444)"
        );
    }

    #[test]
    fn scope_populated_array_indexes_those_projects() {
        let config = serde_json::json!({"catalog_projects": ["project-a", "project-b"]});
        assert_eq!(
            classify_configured_project_scope(&config),
            ConfiguredProjectScope::Explicit(vec![
                "project-a".to_string(),
                "project-b".to_string()
            ])
        );
    }

    /// KYO-444 review follow-up: a *populated* `catalog_projects` key that
    /// filters down to zero valid string project IDs is the original bug
    /// wearing a new hat — a non-empty key that ends up indexing nothing.
    /// `classify_configured_project_scope` alone cannot fail this case (an
    /// enum variant doesn't know it's "empty" the way `is_empty()` does) —
    /// see `resolve_project_scope_skips_when_explicit_scope_filters_to_empty`
    /// below for the routing that actually catches it.
    #[test]
    fn scope_populated_array_with_no_valid_strings_classifies_as_explicit_empty_vec() {
        let config = serde_json::json!({"catalog_projects": [123, true, null]});
        assert_eq!(
            classify_configured_project_scope(&config),
            ConfiguredProjectScope::Explicit(vec![]),
            "a populated catalog_projects key with no valid string entries must still \
             classify as Explicit(vec![]) — it's resolve_project_scope's job to catch \
             that and skip rather than silently proceed to index zero projects"
        );
    }

    /// The core KYO-444 assertion: absent and `[]` must not collapse into
    /// the same outcome. This is the exact bug — both previously produced
    /// an empty `Vec` via `.unwrap_or_default()` and were indistinguishable
    /// by the time `is_empty()` ran.
    #[test]
    fn scope_absent_and_explicitly_empty_remain_distinguishable() {
        let absent = classify_configured_project_scope(&serde_json::json!({}));
        let explicit_empty =
            classify_configured_project_scope(&serde_json::json!({"catalog_projects": []}));
        assert_ne!(
            absent, explicit_empty,
            "absent catalog_projects and an explicit [] must resolve to different scopes"
        );
    }

    // ── record_skip / record_failure write a visible status (KYO-444) ──
    //
    // Uses the same `DbPool::connect("sqlite::memory:")` + real migrations
    // pattern as `catalog::traits`'s tests (see `resolve_indexing_credentials`
    // tests in that module) so these exercise the real
    // `update_datasource_status` / `update_datasource_last_refresh` SQL,
    // not a mock.

    /// Seeds the FK chain a `datasource_configs` row requires: a user, a
    /// workspace they own, then the datasource config itself — same shape
    /// as `catalog::traits::tests::seed_credential_resolution_rows`.
    async fn seed_bq_datasource(sq: &sqlx::SqlitePool, id: &str, workspace_id: &str) {
        let user_id = format!("user-{id}");
        sqlx::query("INSERT INTO users (user_id, email) VALUES (?, ?)")
            .bind(&user_id)
            .bind(format!("{id}@test.local"))
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query("INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES (?, 'WS', ?)")
            .bind(workspace_id)
            .bind(&user_id)
            .execute(sq)
            .await
            .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES (?, ?, 'BQ', 'bigquery', ?)",
        )
        .bind(id)
        .bind(workspace_id)
        .bind(id)
        .execute(sq)
        .await
        .expect("insert bigquery datasource_config");
    }

    fn bq_ctx(workspace_id: &str, datasource_config_id: &str) -> IndexerContext {
        IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: workspace_id.to_string(),
            datasource_config_id: datasource_config_id.to_string(),
            connection_config: serde_json::json!({}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
        }
    }

    /// Connects a fresh in-memory sqlite pool and seeds the FK chain a
    /// single BigQuery `datasource_configs` row needs. Extracted so the
    /// tests in this module (three from KYO-444, three more from KYO-449)
    /// share one setup path instead of a sixth inline copy of the same
    /// `DbPool::connect` + pattern-match + `seed_bq_datasource` sequence —
    /// see "the third copy of a test helper is the extraction trigger"
    /// (`docs/standards/code-organization/`).
    async fn seeded_bq_db(id: &str, workspace_id: &str) -> kyomi_core::DbPool {
        let db = kyomi_core::DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        seed_bq_datasource(sq, id, workspace_id).await;
        db
    }

    /// The MAJOR from the KYO-444 review: a populated-but-filters-to-empty
    /// `catalog_projects` must skip via `resolve_project_scope`, not
    /// silently proceed to index zero projects. Proven by the reviewer to
    /// be a live gap — replacing the `Explicit(_) if !projects.is_empty()`
    /// guard with an unconditional `Explicit(projects) => projects` still
    /// passed every other test in this module.
    ///
    /// Uses `NeverAskedForToken` deliberately: `Explicit(_)` must never
    /// reach `list_active_google_projects` at all, so if the token source
    /// panics here, the guard was removed.
    #[tokio::test]
    async fn resolve_project_scope_skips_when_explicit_scope_filters_to_empty() {
        let db = seeded_bq_db("ds-filtered", "ws-filtered").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-filtered".to_string(),
            datasource_config_id: "ds-filtered".to_string(),
            connection_config: serde_json::json!({"catalog_projects": [123, true, null]}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };

        let outcome = resolve_project_scope(&db, &ctx, &NeverAskedForToken).await;

        let Err(result) = outcome else {
            panic!(
                "a catalog_projects key that filters to zero valid project IDs must skip, \
                 not proceed to index zero projects — got Ok({outcome:?})"
            );
        };
        assert_eq!(result.status, "skipped");

        let status: String =
            sqlx::query_scalar("SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read catalog_refresh_status");
        assert_eq!(
            status, "idle",
            "a populated-but-invalid catalog_projects key must record a visible skip \
             (KYO-444), not proceed silently"
        );
    }

    /// The heart of the KYO-444 fix: a skip must not reach "no status write
    /// at all" — the exact defect that made a run which deliberately gave
    /// up indistinguishable from a run that never happened.
    #[tokio::test]
    async fn record_skip_writes_idle_status_with_reason_and_stamps_last_refresh() {
        let db = seeded_bq_db("ds-skip", "ws-skip").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = bq_ctx("ws-skip", "ds-skip");

        // Sanity check on the seeded fixture: a fresh datasource starts
        // with no refresh timestamp, matching the "Last indexed: never"
        // production symptom — so the post-call assertion below actually
        // proves something changed.
        let before: Option<String> =
            sqlx::query_scalar("SELECT last_catalog_refresh FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read last_catalog_refresh before");
        assert!(
            before.is_none(),
            "expected a freshly seeded datasource to start with no refresh timestamp"
        );

        let result = record_skip(&db, &ctx, "test skip reason").await;
        assert_eq!(result.status, "skipped");

        let status: String =
            sqlx::query_scalar("SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read catalog_refresh_status");
        assert_eq!(
            status, "idle",
            "a skip must write a status the Catalog tab renders, not leave the column \
             at its default"
        );

        let progress_raw: String = sqlx::query_scalar(
            "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read catalog_refresh_progress");
        let progress: serde_json::Value =
            serde_json::from_str(&progress_raw).expect("progress is JSON");
        let warnings: Vec<&str> = progress["warnings"]
            .as_array()
            .expect("warnings array present")
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(
            warnings,
            vec!["test skip reason"],
            "the skip reason must be readable — get_catalog_stats reads \
             catalog_refresh_progress.warnings for a non-\"failed\" status \
             (refresh_failure_reason only reads .error on a \"failed\" run)"
        );

        let after: Option<String> =
            sqlx::query_scalar("SELECT last_catalog_refresh FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read last_catalog_refresh after");
        assert!(
            after.is_some(),
            "a skip must stamp last_catalog_refresh so \"Last indexed\" no longer reads \
             \"never\" for a run that deliberately gave up (KYO-444)"
        );
    }

    /// A `resourcemanager.projects.list` denial must degrade to a recorded,
    /// visible failure — not a silent skip, and not a run that claims to
    /// have refreshed the catalog when nothing was discovered.
    #[tokio::test]
    async fn record_failure_writes_failed_status_and_does_not_stamp_last_refresh() {
        let db = seeded_bq_db("ds-fail", "ws-fail").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = bq_ctx("ws-fail", "ds-fail");

        let result = record_failure(&db, &ctx, "resourcemanager.projects.list denied").await;
        assert_eq!(result.status, "error");

        let status: String =
            sqlx::query_scalar("SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read catalog_refresh_status");
        assert_eq!(
            status, "failed",
            "a resourcemanager.projects.list denial must degrade to a recorded, visible \
             failure, not a silent skip"
        );

        let progress_raw: String = sqlx::query_scalar(
            "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read catalog_refresh_progress");
        let progress: serde_json::Value =
            serde_json::from_str(&progress_raw).expect("progress is JSON");
        assert_eq!(
            progress["error"].as_str(),
            Some("resourcemanager.projects.list denied"),
            "get_catalog_stats reads catalog_refresh_progress.error as refresh_failure_reason \
             for a \"failed\" run"
        );

        let after: Option<String> =
            sqlx::query_scalar("SELECT last_catalog_refresh FROM datasource_configs WHERE id = ?")
                .bind(&ctx.datasource_config_id)
                .fetch_one(sq)
                .await
                .expect("read last_catalog_refresh after");
        assert!(
            after.is_none(),
            "nothing was refreshed on a discovery failure — last_catalog_refresh must stay \
             untouched, mirroring index_catalog_sql's treatment of a discover-containers failure"
        );
    }

    // ── Token-resolution failures write a visible status (KYO-449) ─────
    //
    // Before this fix, all three `auth_mode` branches in `index_catalog`
    // `return`ed `CatalogIndexResult::error(..)` straight to the caller on
    // a token-resolution failure, bypassing `update_datasource_status`
    // entirely — the same silent-failure shape KYO-444 fixed on the
    // project-scope branches, just on this earlier early-exit path. These
    // three tests run the real `BigQueryIndexer::index_catalog` trait
    // method end to end (not `record_failure` directly, and not a
    // reimplementation of the branch) so a regression that reintroduces a
    // bare early return is caught here.
    //
    // Each `connection_config`/`user_email` combination is chosen so the
    // underlying token resolver fails deterministically without ever
    // making a network call or reading an environment variable — verified
    // against each resolver's own logic (see `build_token_source`,
    // `resolve_enterprise_oauth_credentials` and
    // `resolve_kyomi_oauth_user_context` above, and kyomi-datasource's
    // `ServiceAccountKey::from_connection_config`).

    /// Runs `BigQueryIndexer::index_catalog` and reads back the three
    /// pieces of persisted state every test below needs — extracted so the
    /// three KYO-449 tests share one readback path instead of a third and
    /// fourth copy of the same query trio already used inline by the
    /// `record_skip`/`record_failure` tests above.
    async fn run_index_catalog_and_read_status(
        db: &kyomi_core::DbPool,
        sq: &sqlx::SqlitePool,
        ctx: &IndexerContext,
        user_email: Option<&str>,
        credentials: Option<&Value>,
    ) -> (CatalogIndexResult, String, Option<String>, Option<String>) {
        let embedding = EmbeddingService::new().expect("load embedding model");
        let result = BigQueryIndexer {
            config: std::sync::Arc::new(kyomi_core::Config::test_config()),
        }
            .index_catalog(ctx, db, &embedding, user_email, credentials, None)
            .await;

        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read catalog_refresh_status");

        let progress_raw: String = sqlx::query_scalar(
            "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read catalog_refresh_progress");
        let progress: serde_json::Value =
            serde_json::from_str(&progress_raw).expect("progress is JSON");
        let error = progress["error"].as_str().map(str::to_string);

        let last_refresh: Option<String> = sqlx::query_scalar(
            "SELECT last_catalog_refresh FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read last_catalog_refresh");

        (result, status, error, last_refresh)
    }

    /// `service_account` mode: `connection_config` deliberately omits
    /// `service_account_json`, so the token request fails at
    /// its very first field lookup — before it would ever build a JWT or
    /// make a network call.
    #[tokio::test]
    async fn service_account_token_failure_writes_failed_status_with_actionable_reason() {
        let db = seeded_bq_db("ds-sa-fail", "ws-sa-fail").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-sa-fail".to_string(),
            datasource_config_id: "ds-sa-fail".to_string(),
            connection_config: serde_json::json!({"auth_mode": "service_account"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };

        let (result, status, error, last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(
            status, "failed",
            "a service_account token failure must write a visible \"failed\" \
             status (KYO-449) — the pre-fix code returned CatalogIndexResult::error \
             directly and never called update_datasource_status at all"
        );

        let error = error.expect("a \"failed\" run must carry an error reason (get_catalog_stats reads it as refresh_failure_reason)");
        assert!(
            error.to_lowercase().contains("service account"),
            "the reason must be actionable for service_account specifically, not a generic \
             \"credentials failed\" message — got: {error}"
        );
        assert!(
            error.contains("service_account_json"),
            "must still carry the underlying, offline-deterministic cause — got: {error}"
        );
        assert!(
            !error.to_lowercase().contains("oauth client credentials")
                && !error.to_lowercase().contains("reconnect"),
            "the three auth-mode messages must be distinguishable — this one must not reuse \
             the enterprise_oauth or kyomi_oauth wording, got: {error}"
        );

        assert!(
            last_refresh.is_none(),
            "a failed token resolution must NOT stamp last_catalog_refresh — doing so would \
             make a broken datasource look freshly indexed, and would rate-limit hourly \
             retries via can_refresh_now for 24h (helpers.rs:76)"
        );
    }

    /// `enterprise_oauth` mode: no `provided_credentials`, no
    /// `shared_credentials` in `connection_config`, and no `user_email` —
    /// `resolve_indexing_credentials` returns `None` at its very first
    /// `user_email?` short-circuit, before any DB query or network call.
    #[tokio::test]
    async fn enterprise_oauth_token_failure_writes_failed_status_with_actionable_reason() {
        let db = seeded_bq_db("ds-eo-fail", "ws-eo-fail").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-eo-fail".to_string(),
            datasource_config_id: "ds-eo-fail".to_string(),
            connection_config: serde_json::json!({"auth_mode": "enterprise_oauth"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };

        let (result, status, error, last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(
            status, "failed",
            "an enterprise_oauth credential-resolution failure must write a visible \
             \"failed\" status (KYO-449)"
        );

        let error = error.expect("a \"failed\" run must carry an error reason");
        assert!(
            error.to_lowercase().contains("oauth client credentials"),
            "the reason must be actionable for enterprise_oauth specifically — a \
             workspace-level OAuth client credentials problem reads differently from an \
             expired end-user OAuth token — got: {error}"
        );
        assert!(
            error.contains("No credentials available for enterprise_oauth BigQuery"),
            "must still carry the underlying, offline-deterministic cause — got: {error}"
        );
        assert!(
            !error.to_lowercase().contains("service account") && !error.to_lowercase().contains("reconnect"),
            "the three auth-mode messages must be distinguishable — this one must not reuse \
             the service_account or kyomi_oauth wording, got: {error}"
        );

        assert!(
            last_refresh.is_none(),
            "a failed token resolution must NOT stamp last_catalog_refresh"
        );
    }

    /// `kyomi_oauth` mode (retired, KYO-704 — reached only via the
    /// catch-all `_` arm, for a pre-KYO-704 row that still names it
    /// explicitly; it is no longer the fallback for an absent
    /// `auth_mode`): no `user_email` is provided, so
    /// `resolve_kyomi_oauth_user_context` fails at its very first check, before
    /// any DB query or network call.
    #[tokio::test]
    async fn kyomi_oauth_token_failure_writes_failed_status_with_actionable_reason() {
        let db = seeded_bq_db("ds-ko-fail", "ws-ko-fail").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-ko-fail".to_string(),
            datasource_config_id: "ds-ko-fail".to_string(),
            connection_config: serde_json::json!({"auth_mode": "kyomi_oauth"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };

        let (result, status, error, last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(
            status, "failed",
            "a kyomi_oauth token-resolution failure must write a visible \"failed\" status \
             (KYO-449) — this is the exact scenario from the ticket: an expired user OAuth \
             token must not leave the Catalog tab silently at zero tables / \"Last indexed: \
             never\""
        );

        let error = error.expect("a \"failed\" run must carry an error reason");
        assert!(
            error.to_lowercase().contains("reconnect"),
            "the reason must tell the user to reconnect their Google account — the one \
             concrete action available for kyomi_oauth specifically — got: {error}"
        );
        assert!(
            error.contains("kyomi_oauth requires a user email for token refresh"),
            "must still carry the underlying, offline-deterministic cause — got: {error}"
        );
        assert!(
            !error.to_lowercase().contains("service account")
                && !error.to_lowercase().contains("oauth client credentials"),
            "the three auth-mode messages must be distinguishable — this one must not reuse \
             the service_account or enterprise_oauth wording, got: {error}"
        );

        assert!(
            last_refresh.is_none(),
            "a failed token resolution must NOT stamp last_catalog_refresh"
        );
    }

    /// KYO-1019: a BigQuery `adc` datasource on Kyomi Cloud is refused by the
    /// catalog indexer with the design's message, recorded as a visible
    /// failed run, before any ADC lookup.
    #[tokio::test]
    async fn adc_catalog_indexing_on_kyomi_cloud_records_the_deployment_refusal() {
        let db = seeded_bq_db("ds-adc-index-cloud", "ws-adc-index-cloud").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-adc-index-cloud".to_string(),
            datasource_config_id: "ds-adc-index-cloud".to_string(),
            connection_config: serde_json::json!({"auth_mode": "adc"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::KyomiCloud,
            managed_datasource: None,
        };

        let (result, status, error, last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(status, "failed");
        assert_eq!(
            error.as_deref(),
            Some(kyomi_core::datasource_registry::ADC_UNAVAILABLE_ON_KYOMI_CLOUD)
        );
        assert!(
            last_refresh.is_none(),
            "a refused run must not stamp last_catalog_refresh"
        );
    }

    /// KYO-1019: a dedicated indexing credential of type `adc` selects the
    /// machine's Google credentials for the BigQuery catalog indexer even
    /// when the datasource's own auth mode is different; on Kyomi Cloud that
    /// is refused with the deployment message.
    #[tokio::test]
    async fn dedicated_adc_indexing_credential_selects_adc_and_is_refused_on_cloud() {
        let db = seeded_bq_db("ds-dedicated-adc", "ws-dedicated-adc").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-dedicated-adc".to_string(),
            datasource_config_id: "ds-dedicated-adc".to_string(),
            connection_config: serde_json::json!({"auth_mode": "service_account"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::KyomiCloud,
            managed_datasource: None,
        };
        let credentials = serde_json::json!({"type": "adc"});

        let (result, status, error, _last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, Some(&credentials)).await;

        assert_eq!(result.status, "error");
        assert_eq!(status, "failed");
        assert_eq!(
            error.as_deref(),
            Some(kyomi_core::datasource_registry::ADC_UNAVAILABLE_ON_KYOMI_CLOUD)
        );
    }

    /// KYO-1019: the manual Refresh Now path passes the datasource credentials
    /// rather than `indexing_credentials`, so the decrypted
    /// `connection_config.indexing_credentials` must also select dedicated
    /// adc indexing.
    #[tokio::test]
    async fn dedicated_adc_indexing_credential_in_config_is_refused_on_cloud() {
        let db = seeded_bq_db("ds-dedicated-adc-cfg", "ws-dedicated-adc-cfg").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-dedicated-adc-cfg".to_string(),
            datasource_config_id: "ds-dedicated-adc-cfg".to_string(),
            connection_config: serde_json::json!({
                "auth_mode": "service_account",
                "indexing_credentials": {"type": "adc"}
            }),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::KyomiCloud,
            managed_datasource: None,
        };

        let (result, status, error, _last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(status, "failed");
        assert_eq!(
            error.as_deref(),
            Some(kyomi_core::datasource_registry::ADC_UNAVAILABLE_ON_KYOMI_CLOUD)
        );
    }

    /// KYO-1019: a dedicated service-account indexing credential overrides an
    /// `adc` datasource's own auth mode and supplies the key, instead of
    /// running as the machine identity.
    #[tokio::test]
    async fn dedicated_service_account_indexing_credential_supplies_the_key() {
        let db = seeded_bq_db("ds-dedicated-sa", "ws-dedicated-sa").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let dedicated_sa_type = ["service_", "account"].concat();
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-dedicated-sa".to_string(),
            datasource_config_id: "ds-dedicated-sa".to_string(),
            connection_config: serde_json::json!({
                "auth_mode": "adc",
                "indexing_credentials": {
                    "type": dedicated_sa_type,
                    "service_account_json": "not a key"
                }
            }),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::KyomiCloud,
            managed_datasource: None,
        };

        let (result, status, error, _last_refresh) =
            run_index_catalog_and_read_status(&db, sq, &ctx, None, None).await;

        assert_eq!(result.status, "error");
        assert_eq!(status, "failed");
        let error = error.expect("a failed run carries its reason");
        assert!(
            error.contains("Invalid service_account_json"),
            "dedicated service_account_json must be the key the driver parses: {error}"
        );
        assert!(
            !error.contains("Using this machine's Google credentials"),
            "dedicated service_account must not run as adc: {error}"
        );
    }

    /// KYO-1028: the Google OAuth client for `kyomi_oauth` comes from `Config`,
    /// never from the process environment. With the client missing from
    /// `Config` the run fails with a message naming the setting.
    #[tokio::test]
    async fn kyomi_oauth_takes_the_google_client_from_config_not_the_environment() {
        let db = seeded_bq_db("ds-cfg", "ws-cfg").await;
        let ctx = bq_ctx("ws-cfg", "ds-cfg");
        let email = "ds-cfg@test.local";

        let no_id = kyomi_core::Config {
            google_oauth_client_id: None,
            ..kyomi_core::Config::test_config()
        };
        let no_secret = kyomi_core::Config {
            google_oauth_client_secret: None,
            ..kyomi_core::Config::test_config()
        };

        let id_err = resolve_kyomi_oauth_user_context(&db, &no_id, &ctx, Some(email))
            .await
            .expect_err("no client id in Config");
        let secret_err = resolve_kyomi_oauth_user_context(&db, &no_secret, &ctx, Some(email))
            .await
            .expect_err("no client secret in Config");

        assert!(id_err.contains("client id is not configured"), "{id_err}");
        assert!(secret_err.contains("client secret is not configured"), "{secret_err}");
    }

    /// KYO-1028: when the user's Google tokens are missing the run's recorded
    /// failure keeps `ensure_valid_google_token`'s actual cause, rather than
    /// replacing it with a generic message.
    #[tokio::test]
    async fn kyomi_oauth_failure_records_the_underlying_token_error() {
        let db = seeded_bq_db("ds-ko-missing", "ws-ko-missing").await;
        let kyomi_core::DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-ko-missing".to_string(),
            datasource_config_id: "ds-ko-missing".to_string(),
            connection_config: serde_json::json!({"auth_mode": "kyomi_oauth"}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
        };

        let (result, status, error, last_refresh) = run_index_catalog_and_read_status(
            &db,
            sq,
            &ctx,
            Some("ds-ko-missing@test.local"),
            None,
        )
        .await;

        assert_eq!(result.status, "error");
        assert_eq!(status, "failed");
        let error = error.expect("a failed run carries its reason");
        assert!(
            error.contains("No Google OAuth data found"),
            "the recorded reason must keep the underlying token error: {error}"
        );
        assert!(last_refresh.is_none());
    }

    /// KYO-1028: the `kyomi_oauth` source built from `Config` hands the shared
    /// token cache the user's stored tokens plus the OAuth client it renews
    /// with, so a run can renew its token. The client secret is not written
    /// to `users.oauth_data` and is redacted from the context's `Debug`.
    #[tokio::test]
    async fn kyomi_oauth_token_source_carries_the_config_client_and_stored_tokens() {
        use kyomi_auth::google_oauth::{
            GoogleOAuthTokens, OAuthData, build_oauth_data, parse_oauth_data,
        };

        let db = seeded_bq_db("ds-ko-ok", "ws-ko-ok").await;
        let key = [0u8; 32];
        let tokens = GoogleOAuthTokens {
            access_token: "tok-stored".to_string(),
            refresh_token: Some("refresh-stored".to_string()),
            token_type: "Bearer".to_string(),
            scope: "https://www.googleapis.com/auth/bigquery".to_string(),
            expires_in: Some(3600),
            expires_at: Some((chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339()),
            email: None,
            name: None,
        };
        let encrypted = build_oauth_data(
            &OAuthData {
                google_oauth_tokens: Some(tokens),
                ..Default::default()
            },
            &key,
        )
        .expect("encrypt oauth data");
        assert!(
            kyomi_auth::user_service::update_user_oauth_data(
                &db,
                "user-ds-ko-ok",
                Some(&encrypted),
            )
            .await
            .expect("store oauth data")
        );
        let mut ctx = bq_ctx("ws-ko-ok", "ds-ko-ok");
        ctx.connection_config = serde_json::json!({"auth_mode": "kyomi_oauth"});
        ctx.encryption_key = std::sync::Arc::new(key);
        let config = kyomi_core::Config::test_config();

        let source = build_token_source(
            &db,
            &config,
            &ctx,
            "kyomi_oauth",
            Some("ds-ko-ok@test.local"),
            None,
        )
        .await
        .expect("kyomi_oauth token source");
        assert_eq!(
            source.access_token().await.expect("stored token").token,
            "tok-stored"
        );

        let context = source.user_context.as_ref().expect("user context");
        let oauth_data = context.oauth_data.as_ref().expect("oauth data");
        assert_eq!(oauth_data["google_oauth_client_id"], "test-google-client-id");
        assert_eq!(
            oauth_data["google_oauth_client_secret"],
            "test-google-client-secret"
        );
        let shown = format!("{context:?} {context:#?}");
        for secret in ["test-google-client-secret", "refresh-stored", "tok-stored"] {
            assert!(!shown.contains(secret), "{shown}");
        }

        let user = kyomi_auth::user_service::get_user_by_id(&db, "user-ds-ko-ok")
            .await
            .expect("query user")
            .expect("user");
        let stored = parse_oauth_data(user.oauth_data.as_deref(), &key).expect("parse stored");
        let stored = serde_json::to_string(&stored).expect("serialize stored");
        assert!(
            !stored.contains("test-google-client-secret") && !stored.contains("google_oauth_client"),
            "{stored}"
        );
    }

    /// KYO-1028: the mode this indexer chose (an absent `auth_mode` is
    /// `service_account`) is the mode `resolve_google_access` runs, not that
    /// crate's own `kyomi_oauth` default.
    #[tokio::test]
    async fn token_source_runs_the_mode_the_indexer_chose_when_auth_mode_is_absent() {
        let db = seeded_bq_db("ds-absent", "ws-absent").await;
        let mut ctx = bq_ctx("ws-absent", "ds-absent");
        ctx.connection_config = serde_json::json!({"service_account_json": "not a key"});
        let config = kyomi_core::Config::test_config();

        let source = build_token_source(&db, &config, &ctx, "service_account", None, None)
            .await
            .expect("service_account needs no credentials to build");
        let err = source.access_token().await.expect_err("the key is not valid");

        assert_eq!(source.connection_config["auth_mode"], "service_account");
        assert!(
            !err.to_string().contains("user context"),
            "an absent auth_mode must not run kyomi_oauth: {err}"
        );
    }

    /// KYO-1028: a connection config that is not a JSON object cannot carry
    /// the chosen auth mode, so building the token source fails loudly rather
    /// than letting `resolve_google_access` run a different mode.
    #[tokio::test]
    async fn token_source_refuses_a_connection_config_that_is_not_an_object() {
        let db = seeded_bq_db("ds-notobj", "ws-notobj").await;
        let mut ctx = bq_ctx("ws-notobj", "ds-notobj");
        ctx.connection_config = serde_json::json!("not an object");
        let config = kyomi_core::Config::test_config();

        let Err(err) = build_token_source(&db, &config, &ctx, "service_account", None, None).await
        else {
            panic!("a non-object connection config must be refused");
        };

        assert!(err.contains("not a JSON object"), "{err}");
    }

    /// KYO-1028: `GoogleTokenSource` hands out the enterprise credentials'
    /// token through `resolve_google_access` without a network call while the
    /// token has no refresh token to renew it with.
    #[tokio::test]
    async fn token_source_returns_the_enterprise_credentials_token() {
        let source = GoogleTokenSource {
            connection_config: serde_json::json!({"auth_mode": "enterprise_oauth"}),
            credentials: serde_json::json!({"oauth_access_token": "tok-enterprise"}),
            user_context: None,
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
        };

        let token = source.access_token().await.expect("token");

        assert_eq!(token.token, "tok-enterprise");
        assert_eq!(token.quota_project, None);
    }

    /// KYO-1019: the BigQuery catalog indexer refuses an `adc` config on
    /// Kyomi Cloud with the design's message — before touching ADC.
    #[tokio::test]
    async fn adc_indexing_is_refused_on_kyomi_cloud() {
        let db = seeded_bq_db("ds-adc-cloud", "ws-adc-cloud").await;
        let mut ctx = bq_ctx("ws-adc-cloud", "ds-adc-cloud");
        ctx.connection_config = serde_json::json!({"auth_mode": "adc"});
        ctx.deployment = kyomi_core::datasource_registry::Deployment::KyomiCloud;
        let config = kyomi_core::Config::test_config();

        let source = build_token_source(&db, &config, &ctx, "adc", None, None)
            .await
            .expect("adc source builds; the wrapper refuses it");
        let err = source
            .access_token()
            .await
            .expect_err("adc must be refused on Kyomi Cloud");
        assert_eq!(
            err.user_message(),
            kyomi_core::datasource_registry::ADC_UNAVAILABLE_ON_KYOMI_CLOUD
        );
        assert_eq!(source.connection_config["auth_mode"], "adc");
    }

    #[test]
    fn auth_mode_defaults_to_service_account() {
        // KYO-704: an absent `auth_mode` used to default to the now-retired
        // `kyomi_oauth`; it now defaults to `service_account`, matching the
        // registry default (`DatasourceTypeMetadata::get_active_auth_mode`).
        let config = serde_json::json!({});
        let auth_mode = config
            .get("auth_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("service_account");
        assert_eq!(auth_mode, "service_account");
    }

    #[test]
    fn auth_mode_reads_from_config() {
        let config = serde_json::json!({"auth_mode": "service_account"});
        let auth_mode = config
            .get("auth_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("service_account");
        assert_eq!(auth_mode, "service_account");
    }

    #[test]
    fn auth_mode_kyomi_oauth_is_not_the_default_but_still_resolves_explicitly() {
        // KYO-704: a pre-KYO-704 row that still names the retired mode
        // explicitly must keep resolving to that literal value here (this
        // indexer's own catch-all `_` arm handles it, using whatever token
        // that user already granted rather than requesting new scopes) —
        // it must NOT be reinterpreted as the new default.
        let config = serde_json::json!({"auth_mode": "kyomi_oauth"});
        let auth_mode = config
            .get("auth_mode")
            .and_then(|v| v.as_str())
            .unwrap_or("service_account");
        assert_eq!(auth_mode, "kyomi_oauth");
    }
}
