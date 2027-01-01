// SPDX-License-Identifier: AGPL-3.0-or-later

//! Catalog indexer traits and shared helpers.
//!
//! Defines:
//! - [`CatalogIndexer`] — async trait for all catalog indexers
//! - [`SQLCatalogIndexer`] — trait extension for SQL-based indexers
//! - [`IndexerContext`] — shared state for indexing operations
//! - Shared helper functions (caching, archiving, status updates)
//! - [`index_catalog_sql`] — template method for SQL-based catalog indexing
//!
//! Moved from `kyomi-auth/src/catalog/traits.rs` to break the cyclic dependency
//! (`kyomi-auth` → `kyomi-datasource` → `kyomi-auth`).

use async_trait::async_trait;
use chrono::Utc;
use kyomi_core::{DbPool, Result};
use kyomi_datasource_server::DatasourceProvider;
use kyomi_embed::EmbeddingService;
use serde_json::Value;
use tracing::{info, warn};

use kyomi_auth::catalog::helpers::{
    apply_container_coverage, apply_incomplete_read_failure, archive_missing_tables, cache_table,
    check_container_coverage, log_container_table_summary, log_run_enumeration_summary,
    reconcile_container_liveness_with_evidence, resolve_run_outcome,
    update_datasource_last_refresh, update_datasource_status, ArchiveScope, CacheTableParams,
    ContainerKey, ContainerLivenessEvidence, IndexerContext,
};
use kyomi_auth::catalog::types::{CatalogIndexResult, ColumnEntry, TableEntry};

// ─── CatalogIndexer trait ──────────────────────────────────────────────────────

/// Core catalog indexer trait.
///
/// All catalog indexers (SQL-based and BigQuery REST) implement this trait.
/// It provides the main entry point for indexing a datasource's catalog.
#[async_trait]
pub trait CatalogIndexer: Send + Sync {
    /// Index the catalog for this datasource.
    ///
    /// This is the primary entry point. Implementations should:
    /// 1. Resolve credentials
    /// 2. Connect to the datasource
    /// 3. Discover and cache tables with embeddings
    /// 4. Archive missing tables
    /// 5. Update this datasource's catalog refresh status
    async fn index_catalog(
        &self,
        ctx: &IndexerContext,
        db: &DbPool,
        embedding: &EmbeddingService,
        user_email: Option<&str>,
        credentials: Option<&Value>,
        max_tables_per_dataset: Option<usize>,
    ) -> CatalogIndexResult;

    /// Build the fully-qualified table identifier for this datasource type.
    ///
    /// Default: `"dataset_id.table_name"`.
    /// Override for datasources with different naming (e.g., BigQuery: `"project.dataset.table"`).
    fn build_full_table_id(&self, dataset_id: &str, table_name: &str) -> String {
        format!("{dataset_id}.{table_name}")
    }
}

/// Structured top-level discovery. `complete` asserts that no unnamed container
/// could have been omitted. Known failures must be named in `failed`; those
/// names protect existing cache rows without parsing the diagnostic messages.
#[derive(Default)]
pub struct ContainerDiscovery {
    pub containers: Vec<String>,
    pub failed: Vec<String>,
    pub complete: bool,
}

impl ContainerDiscovery {
    /// A successful atomic container query has no partial-failure channel.
    pub fn complete(containers: Vec<String>) -> Self {
        Self {
            containers,
            failed: Vec::new(),
            complete: true,
        }
    }
}
// ─── SQLCatalogIndexer trait ───────────────────────────────────────────────────

/// SQL-specific catalog indexer trait.
///
/// For datasources that use SQL for catalog discovery (PostgreSQL, MySQL,
/// ClickHouse, Snowflake, Databricks, Redshift, SQL Server, Synapse).
///
/// Implementors provide 5 methods; the shared [`index_catalog_sql`] function
/// implements the complete indexing flow (template method pattern).
#[async_trait]
pub trait SQLCatalogIndexer: Send + Sync {
    /// Container label for this datasource type (e.g., "schema", "database", "catalog").
    fn container_label(&self) -> &str;

    /// Connection config key for catalog containers (e.g., "catalog_schemas", "catalog_databases").
    fn container_config_key(&self) -> &str;

    /// Create a provider instance with the given credentials.
    async fn create_provider(
        &self,
        connection_config: &Value,
        credentials: &Value,
        deployment: kyomi_core::datasource_registry::Deployment,
        managed_datasource: Option<kyomi_core::ManagedDatasource>,
    ) -> Result<Box<dyn DatasourceProvider>>;

    /// Discover all available containers, excluding system ones.
    ///
    /// Implementations should filter out provider-specific system containers
    /// (e.g., `information_schema`, `pg_catalog`, `system`).
    async fn discover_all_containers(
        &self,
        provider: &dyn DatasourceProvider,
    ) -> Result<ContainerDiscovery>;

    /// Get all tables in a container.
    ///
    /// Returns table entries with name and type. Should escape special characters
    /// in `container_name` for use in SQL.
    async fn get_tables_in_container(
        &self,
        provider: &dyn DatasourceProvider,
        container_name: &str,
        max_tables: Option<usize>,
    ) -> Result<Vec<TableEntry>>;

    /// Like [`get_tables_in_container`], but also returns any partial-failure
    /// messages the indexer accumulated while producing the table list.
    ///
    /// Default implementation: delegate to `get_tables_in_container` and
    /// report zero partial failures. This is correct for every indexer whose
    /// container listing is a single query (Postgres, MySQL, ClickHouse,
    /// Snowflake, Redshift, SQL Server, Synapse, FlareDb) — a failure there
    /// naturally becomes the `Err` case that `index_catalog_sql`'s caller
    /// already handles (recorded in `errors`, container skipped).
    ///
    /// Override this when `get_tables_in_container`'s implementation
    /// internally loops over sub-containers (Databricks: catalog -> schemas
    /// -> tables) and must tolerate an individual sub-container failing
    /// without aborting the whole container. Swallowing such a failure with
    /// only a log and no return path makes a fully permission-denied
    /// container indistinguishable from a genuinely empty one to the
    /// status decision below — the exact silent-success bug KYO-126 exists
    /// to fix, reappearing one level down (KYO-126, second pass). Returning
    /// the messages here lets [`index_catalog_sql`] fold them into the same
    /// `errors` accumulator every other indexer's `Err` path already feeds,
    /// so `resolve_run_outcome` can see them.
    ///
    /// [`get_tables_in_container`]: SQLCatalogIndexer::get_tables_in_container
    async fn get_tables_in_container_with_partial_failures(
        &self,
        provider: &dyn DatasourceProvider,
        container_name: &str,
        max_tables: Option<usize>,
    ) -> Result<(Vec<TableEntry>, Vec<String>)> {
        let tables = self
            .get_tables_in_container(provider, container_name, max_tables)
            .await?;
        Ok((tables, Vec::new()))
    }

    /// Get column metadata for a specific table.
    ///
    /// Returns column entries with name, type, native_type, and description.
    /// Should escape special characters in container/table names.
    async fn get_table_columns(
        &self,
        provider: &dyn DatasourceProvider,
        container_name: &str,
        table_name: &str,
    ) -> Result<Vec<ColumnEntry>>;

    /// Get the project_id for this datasource.
    ///
    /// Default: empty string. Override for datasources where project_id matters
    /// (e.g., PostgreSQL returns the database name).
    fn get_project_id(&self, _ctx: &IndexerContext) -> String {
        String::new()
    }

    /// Build the fully-qualified table identifier.
    ///
    /// Default: `"dataset_id.table_name"`. Override for non-standard naming.
    fn build_full_table_id(&self, dataset_id: &str, table_name: &str) -> String {
        format!("{dataset_id}.{table_name}")
    }
}

// ─── Shared helpers ────────────────────────────────────────────────────────────

// `can_refresh_now`, `archive_missing_tables`, `update_datasource_status`,
// `update_datasource_last_refresh`, `cache_table` all live in
// `kyomi_auth::catalog::helpers` and are imported above.

/// The result of resolving which containers a run should index.
///
/// Split from a bare `Vec<String>` (KYO-614) so the caller can distinguish
/// three states that used to collapse into one: containers the run will
/// actually enumerate (`valid`), containers the user configured that
/// `discover_all_containers` did not return (`missing` — item 3, previously
/// dropped with only a `warn!`), and whether an empty `valid` list reflects
/// the user's deliberate choice (`deliberately_empty`) or merely a
/// discovery/configuration shortfall. That last distinction is exactly what
/// [`kyomi_auth::catalog::helpers::ArchiveScope`] needs to decide between
/// `EntireDatasource` (safe to sweep) and `Containers(..)` (must not sweep
/// what was never looked at) — collapsing it back into "was `valid` empty?"
/// is the KYO-614 bug in miniature.
pub struct CatalogContainers {
    /// Containers this run will actually enumerate.
    pub valid: Vec<String>,
    /// Unfiltered source presence; selection and table errors cannot erase it.
    pub discovery: ContainerDiscovery,
    /// Containers the user configured that `discover_all_containers` did
    /// not return this run — never enumerated, so never eligible for
    /// archiving either.
    pub missing: Vec<String>,
    /// `true` only when the user configured `container_config_key` as an
    /// explicit empty array — a deliberate "index nothing" selection
    /// (KYO-162). `false` for every other empty case (nothing configured or
    /// discovered, or every configured container turned out invalid this
    /// run) — those are enumeration shortfalls, not user intent, and must
    /// not be treated as authorization to sweep the whole datasource
    /// (KYO-614).
    pub deliberately_empty: bool,
}

/// Resolve which containers to index using the template method pattern.
///
/// Logic:
/// 1. Check `connection_config[container_config_key]`
/// 2. If `None` or missing -> discover all containers (default for new datasources)
/// 3. If `[]` (empty list) -> return empty (user explicitly chose none)
/// 4. If `[...]` with items -> validate against available containers
pub async fn get_catalog_containers(
    ctx: &IndexerContext,
    indexer: &dyn SQLCatalogIndexer,
    provider: &dyn DatasourceProvider,
) -> Result<CatalogContainers> {
    let config_key = indexer.container_config_key();
    let configured = ctx.connection_config.get(config_key);

    match configured {
        None => {
            // Not configured -> discover all available containers
            info!(
                workspace_id = ctx.workspace_id,
                config_key,
                "no catalog containers configured, discovering all"
            );
            let discovery = indexer.discover_all_containers(provider).await?;
            let valid = discovery.containers.clone();
            Ok(CatalogContainers {
                valid,
                discovery,
                missing: Vec::new(),
                deliberately_empty: false,
            })
        }
        Some(Value::Null) => {
            // Explicitly null -> discover all
            let discovery = indexer.discover_all_containers(provider).await?;
            let valid = discovery.containers.clone();
            Ok(CatalogContainers {
                valid,
                discovery,
                missing: Vec::new(),
                deliberately_empty: false,
            })
        }
        Some(Value::Array(arr)) if arr.is_empty() => {
            // Empty array -> user chose to index nothing
            info!(
                workspace_id = ctx.workspace_id,
                config_key,
                "catalog containers configured as empty, indexing nothing"
            );
            Ok(CatalogContainers {
                valid: Vec::new(),
                discovery: ContainerDiscovery::default(),
                missing: Vec::new(),
                deliberately_empty: true,
            })
        }
        Some(Value::Array(arr)) => {
            // Specific containers configured -> validate they exist
            let configured: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();

            let available = indexer.discover_all_containers(provider).await?;
            let mut valid = Vec::new();
            let mut missing = Vec::new();
            for c in configured {
                let exists = available.containers.iter().any(|a| a.eq_ignore_ascii_case(&c));
                if exists {
                    valid.push(c);
                } else {
                    warn!(
                        workspace_id = ctx.workspace_id,
                        container = c,
                        label = indexer.container_label(),
                        "configured {} not found on server, skipping",
                        indexer.container_label()
                    );
                    missing.push(c);
                }
            }

            // A configured-but-not-found container was never enumerated
            // this run, even though the user asked for it — an empty
            // `valid` here is a discovery shortfall (every requested
            // container vanished), not the deliberate empty selection
            // `deliberately_empty` exists to flag.
            Ok(CatalogContainers {
                valid,
                discovery: available,
                missing,
                deliberately_empty: false,
            })
        }
        _ => {
            // Invalid type -> discover all as fallback
            warn!(
                workspace_id = ctx.workspace_id,
                config_key,
                "unexpected type for catalog config key, discovering all"
            );
            let discovery = indexer.discover_all_containers(provider).await?;
            let valid = discovery.containers.clone();
            Ok(CatalogContainers {
                valid,
                discovery,
                missing: Vec::new(),
                deliberately_empty: false,
            })
        }
    }
}

// ─── Credential resolution ─────────────────────────────────────────────────────

/// Resolve credentials for catalog indexing.
///
/// Priority order:
/// 1. Provided credentials (if valid/non-empty)
/// 2. Shared credentials from connection_config
/// 3. User's stored credentials (from user_datasource_credentials)
///
/// Returns `None` if no credentials could be resolved.
pub async fn resolve_indexing_credentials(
    db: &DbPool,
    ctx: &IndexerContext,
    user_email: Option<&str>,
    provided_credentials: Option<&Value>,
) -> Option<Value> {
    let encryption_key = &*ctx.encryption_key;
    // 1. Use provided credentials if they have content
    if let Some(creds) = provided_credentials
        && creds.as_object().is_some_and(|o| !o.is_empty())
    {
        return Some(creds.clone());
    }

    // 2. Check shared credentials in connection_config
    let shared = kyomi_datasource_server::resolve_shared_credentials(
        &ctx.connection_config,
        &serde_json::json!({}),
    );
    if shared.is_object()
        && shared
            .as_object()
            .is_some_and(|obj| !obj.is_empty() && obj.values().any(|v| v.is_string()))
    {
        return Some(shared);
    }

    // 3. Look up user's stored credentials
    let email = user_email?;

    // Resolve user_id from email
    #[derive(sqlx::FromRow)]
    struct UserIdRow {
        user_id: String,
    }
    let user_id_row: Option<UserIdRow> = kyomi_core::db_fetch_optional!(
        db, UserIdRow,
        "SELECT user_id FROM users WHERE email = $1",
        &email
    )
    .map_err(|e| {
        // `email` is intentionally omitted (PII) — this is an indexing path,
        // not an auth path. `datasource_config_id` is enough to correlate.
        warn!(
            datasource_config_id = ctx.datasource_config_id,
            error = %e,
            "failed to look up user for catalog indexing credential resolution"
        );
    })
    .ok()
    .flatten();

    let user_row = user_id_row?;

    let user_id = user_row.user_id;

    // Fetch the user's credential record
    let cred = kyomi_auth::datasource_service::get_user_credential(
        db,
        &user_id,
        &ctx.datasource_config_id,
    )
    .await
    .map_err(|e| {
        warn!(
            user_id,
            datasource_config_id = ctx.datasource_config_id,
            error = %e,
            "failed to fetch stored credentials for catalog indexing"
        );
    })
    .ok()
    .flatten();

    let cred_record = cred?;

    // Decrypt the stored credentials
    match kyomi_auth::encryption::decrypt(&cred_record.credentials, encryption_key) {
        Ok(ref plaintext) => match serde_json::from_str::<Value>(plaintext) {
            Ok(value) => Some(value),
            Err(e) => {
                // Decryption succeeded (key is right, ciphertext intact) but the
                // plaintext isn't valid JSON — a corruption/schema-drift signal
                // that must not be confused with the decrypt-failure branch below.
                // NEVER log `plaintext` here — it is decrypted credential material.
                warn!(
                    user_id,
                    datasource_config_id = ctx.datasource_config_id,
                    error = %e,
                    "decrypted credentials failed to parse for catalog indexing"
                );
                None
            }
        },
        Err(e) => {
            warn!(
                user_id,
                datasource_config_id = ctx.datasource_config_id,
                error = %e,
                "failed to decrypt stored credentials for catalog indexing"
            );
            None
        }
    }
}

// ─── Provider creation (the only transport-aware step) ──────────────────────────

/// Create the provider for a catalog run, recording any failure on the
/// datasource's status so a stale "last indexed" is always explainable.
///
/// - `connection_type == "connect"`: the Connect agent holds the credentials,
///   so none are resolved; the provider tunnels through the ambient registry.
/// - otherwise: resolve credentials, then the indexer builds a direct provider.
///
/// On failure returns the finished [`CatalogIndexResult`] (boxed to keep the
/// `Result` small); status has already been written.
async fn create_catalog_provider(
    indexer: &dyn SQLCatalogIndexer,
    ctx: &IndexerContext,
    db: &DbPool,
    user_email: Option<&str>,
    provided_credentials: Option<&Value>,
    start_time: &chrono::DateTime<Utc>,
) -> std::result::Result<Box<dyn DatasourceProvider>, Box<CatalogIndexResult>> {
    let finish = |result: CatalogIndexResult| {
        Box::new(
            result
                .with_times(&start_time.to_rfc3339(), &Utc::now().to_rfc3339())
                .with_ids(&ctx.datasource_config_id, &ctx.workspace_id),
        )
    };

    if ctx.connection_type == "connect" {
        return match crate::catalog::connect_transport::connect_provider(&ctx.datasource_config_id)
        {
            Some(provider) => Ok(provider),
            None => {
                let msg = "Connect datasource cannot be indexed: no Connect registry is \
                           installed (server wiring error)";
                warn!(
                    workspace_id = ctx.workspace_id,
                    datasource_config_id = ctx.datasource_config_id,
                    "{msg}"
                );
                let _ = update_datasource_status(
                    db,
                    &ctx.workspace_id,
                    &ctx.datasource_config_id,
                    "failed",
                    None,
                    Some(msg),
                    &[],
                )
                .await;
                Err(finish(CatalogIndexResult::error(msg)))
            }
        };
    }

    let Some(credentials) =
        resolve_indexing_credentials(db, ctx, user_email, provided_credentials).await
    else {
        let _ = update_datasource_status(
            db,
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            "idle",
            None,
            None,
            &["No credentials available for catalog indexing".to_string()],
        )
        .await;
        return Err(finish(CatalogIndexResult::skipped(
            "No credentials available for catalog indexing",
        )));
    };

    // `ctx.connection_config` is already decrypted — `indexing_service.rs`
    // decrypts once at `IndexerContext` construction time (KYO-786), before
    // any `CatalogIndexer` impl (this SQL path included) ever sees it.
    match indexer
        .create_provider(&ctx.connection_config, &credentials, ctx.deployment, ctx.managed_datasource)
        .await
    {
        Ok(p) => Ok(p),
        Err(e) => {
            let msg = if e.user_message() == kyomi_datasource_server::ADDRESS_REFUSED {
                e.user_message().to_string()
            } else {
                format!("Failed to create provider: {e}")
            };
            let _ = update_datasource_status(
                db,
                &ctx.workspace_id,
                &ctx.datasource_config_id,
                "failed",
                None,
                Some(&msg),
                &[],
            )
            .await;
            Err(finish(CatalogIndexResult::error(&msg)))
        }
    }
}

// ─── SQL catalog indexing template method ───────────────────────────────────────

/// Template method for SQL-based catalog indexing.
///
/// Orchestrates the complete indexing flow for SQL-based datasources:
/// 1. Resolve credentials
/// 2. Create provider and test connection
/// 3. Discover containers (schemas/databases)
/// 4. For each container: enumerate tables -> fetch columns -> cache with embeddings
/// 5. Archive missing tables
/// 6. Update workspace/datasource status
///
/// Individual SQL indexers implement [`SQLCatalogIndexer`] with provider-specific
/// details; this function handles all the shared logic.
pub async fn index_catalog_sql(
    indexer: &dyn SQLCatalogIndexer,
    ctx: &IndexerContext,
    db: &DbPool,
    embedding: &EmbeddingService,
    user_email: Option<&str>,
    provided_credentials: Option<&Value>,
    max_tables_per_dataset: Option<usize>,
) -> CatalogIndexResult {
    let start_time = Utc::now();

    // Update status to running
    let _ = update_datasource_status(
        db,
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        "running",
        None,
        None,
        &[],
    )
    .await;

    // Provider creation is the ONLY place that knows the transport (KYO-967).
    let provider = match create_catalog_provider(
        indexer,
        ctx,
        db,
        user_email,
        provided_credentials,
        &start_time,
    )
    .await
    {
        Ok(p) => p,
        Err(result) => return *result,
    };

    // Test connection
    if let Err(e) = provider.test_connection().await {
        provider.close().await;
        let msg = format!("Connection test failed: {e}");
        let result = CatalogIndexResult::error(&msg)
            .with_times(&start_time.to_rfc3339(), &Utc::now().to_rfc3339())
            .with_ids(&ctx.datasource_config_id, &ctx.workspace_id);

        let _ = update_datasource_status(
            db,
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            "failed",
            None,
            Some(&msg),
            &[],
        )
        .await;

        return result;
    }

    // Discover containers
    let CatalogContainers {
        valid: containers,
        missing: missing_containers,
        deliberately_empty,
        discovery,
    } = match get_catalog_containers(ctx, indexer, provider.as_ref()).await {
        Ok(c) => c,
        Err(e) => {
            provider.close().await;
            let msg = format!("Failed to discover {}: {e}", indexer.container_label());
            let result = CatalogIndexResult::error(&msg)
                .with_times(&start_time.to_rfc3339(), &Utc::now().to_rfc3339())
                .with_ids(&ctx.datasource_config_id, &ctx.workspace_id);

            let _ = update_datasource_status(
                db,
                &ctx.workspace_id,
                &ctx.datasource_config_id,
                "failed",
                None,
                Some(&msg),
                &[],
            )
            .await;

            return result;
        }
    };

    info!(
        workspace_id = ctx.workspace_id,
        datasource_config_id = ctx.datasource_config_id,
        containers = containers.len(),
        label = indexer.container_label(),
        "discovered {} {}(s)",
        containers.len(),
        indexer.container_label()
    );

    // Index each container
    let mut tables_indexed = 0usize;
    let mut errors = Vec::new();
    // Errors from a container/table/column listing or discovery that could
    // not read everything. Any entry here makes the run error/failed rather
    // than completed: an incomplete read never reports itself complete.
    let mut incomplete_read_errors = Vec::new();
    let mut seen_table_ids = std::collections::HashSet::new();
    let mut any_container_succeeded = false;
    let project_id = indexer.get_project_id(ctx);
    let mut liveness = ContainerLivenessEvidence::default();
    for name in discovery.containers.iter().chain(&discovery.failed) {
        liveness.present.insert((project_id.clone(), name.clone()));
        liveness.protected_subtrees.insert((project_id.clone(), name.clone()));
    }
    for failed in &discovery.failed {
        let msg = format!("Failed to discover {} '{failed}' — its cached tables were left untouched", indexer.container_label());
        errors.push(msg.clone());
        incomplete_read_errors.push(msg);
    }
    if !discovery.complete {
        let msg = "Container discovery was incomplete — missing containers were left untouched".to_string();
        errors.push(msg.clone());
        // A deliberately empty container selection returns the default
        // (incomplete) discovery without asking the server anything; that is
        // the user's choice, not a read that stopped short.
        if !deliberately_empty {
            incomplete_read_errors.push(msg);
        }
    }


    // KYO-614: `(project_id, dataset_id)` pairs this run actually
    // enumerated — see `ArchiveScope::Containers`'s / `ContainerKey`'s doc
    // comments. `project_id` is a run constant here (`indexer.get_project_id`
    // is called once above, not per-container), unlike the BigQuery REST
    // path where it varies within a run — so this key shape is a
    // behavioural no-op for this indexer, not a provider fork. A container
    // the user configured but that `discover_all_containers` never
    // returned was never enumerated at all, so it is never eligible for
    // archiving either (item 3): each one is surfaced as a real `errors`
    // entry so it reaches the persisted `warnings`/`failure_reason`,
    // instead of the `warn!`-only handling `get_catalog_containers` used to
    // give it.
    let mut enumerated_containers: std::collections::HashSet<ContainerKey> =
        std::collections::HashSet::new();
    for missing in &missing_containers {
        let msg = format!(
            "Configured {} '{missing}' not found on server — its cached tables were left untouched",
            indexer.container_label()
        );
        errors.push(msg.clone());
        incomplete_read_errors.push(msg);
    }

    // Analytics datasources use _-prefixed hidden tables for transforms;
    // only the public views (without _) should be indexed.
    let is_analytics = ctx.managed_datasource == Some(kyomi_core::ManagedDatasource::AnalyticsSite);

    if is_analytics && !liveness.present.is_empty() {
        liveness.present.insert((project_id.clone(), String::new()));
    }

    for container in &containers {
        // Get tables in container. `_with_partial_failures` also surfaces
        // any sub-container errors the indexer tolerated internally (e.g.
        // Databricks: one permission-denied schema out of several in a
        // catalog) — see the trait method's doc comment. Every other
        // indexer's default implementation reports zero partial failures,
        // so this is a no-op for them.
        let (tables, partial_failures) = match indexer
            .get_tables_in_container_with_partial_failures(
                provider.as_ref(),
                container,
                max_tables_per_dataset,
            )
            .await
        {
            Ok((t, partial_failures)) => {
                any_container_succeeded = true;
                // KYO-614: this container's listing call succeeded, so it
                // was genuinely enumerated this run — record it under the
                // same value a row with zero tables in it would have for
                // `dataset_id`, so a container that is now completely empty
                // (every table deleted) still archives correctly even
                // though the table loop below never runs for it.
                if partial_failures.is_empty() {
                    // Configured names are validated case-insensitively;
                    // remove the matching discovered spelling as well.
                    liveness.protected_subtrees.retain(|(project, name)| {
                        project != &project_id || !name.eq_ignore_ascii_case(container)
                    });
                    enumerated_containers.insert((
                        project_id.clone(),
                        if is_analytics {
                            String::new()
                        } else {
                            container.clone()
                        },
                    ));
                }
                (t, partial_failures)
            }
            Err(e) => {
                let msg = format!(
                    "Failed to list tables in {} '{}': {e}",
                    indexer.container_label(),
                    container
                );
                warn!("{msg}");
                errors.push(msg.clone());
                incomplete_read_errors.push(msg);
                continue;
            }
        };

        // Already logged by the indexer at the point of failure (it has
        // richer context — e.g. which sub-schema) — fold straight into the
        // shared accumulator without a second log line.
        let listing_complete = partial_failures.is_empty();
        errors.extend(partial_failures.iter().cloned());
        incomplete_read_errors.extend(partial_failures);

        // KYO-616: per-container tables listed/cached/errored, logged once
        // this container's table loop finishes below.
        let mut container_tables_cached = 0usize;
        let mut container_tables_errored = 0usize;

        for table in &tables {
            // Skip hidden transform tables (e.g. _sessions, _visitors) for analytics datasources
            if is_analytics && table.name.starts_with('_') {
                continue;
            }
            // Use dataset_override if the indexer provides one (e.g., Snowflake
            // returns "database.schema", Databricks returns "catalog.schema").
            let effective_dataset = table
                .dataset_override
                .as_deref()
                .unwrap_or(container);

            // For analytics datasources, store bare table names (no database prefix)
            // since the connection is already scoped to the per-site database.
            // The real database name is still used for column queries below.
            let (cache_dataset, full_table_id) = if is_analytics {
                (String::new(), table.name.clone())
            } else {
                (
                    effective_dataset.to_string(),
                    indexer.build_full_table_id(effective_dataset, &table.name),
                )
            };
            // `archive_missing_tables` reconstructs each cached table's identity
            // from its stored (project_id, dataset_id, table_id) columns via
            // `build_full_table_name`. The seen-set key MUST be built the same
            // way. Datasources whose `project_id` is non-empty (Postgres and
            // Redshift set it to the database name) produce a 3-part archival
            // key, so a 2-part `dataset.table` seen key never matches — every
            // table would be archived the instant it is cached ("0 tables
            // found / N archived"). Mirrors the Connect-path indexer.
            let archive_id = kyomi_core::build_full_table_name(
                &project_id,
                &cache_dataset,
                &table.name,
            );
            seen_table_ids.insert(archive_id);
            // KYO-614: covers providers that set `table.dataset_override`
            // (Snowflake `database.schema`, Databricks `catalog.schema`) —
            // `cache_dataset` there is the sub-container actually derived
            // from a table this run found, distinct from the top-level
            // `container` name already inserted above. A no-op duplicate
            // insert for every other provider, where `cache_dataset ==
            // container` already.
            // A partial parent listing cannot authorize deletion of unseen
            // parent rows. Databricks' concrete successful schema listings still
            // have their own dataset_override and retain their table scope.
            if listing_complete || effective_dataset != container {
                enumerated_containers.insert((project_id.clone(), cache_dataset.clone()));
            }
            liveness.present.insert((project_id.clone(), cache_dataset.clone()));

            // Get columns — use effective_dataset (real database name) so the
            // indexer can query system.columns correctly.
            let columns = match indexer
                .get_table_columns(provider.as_ref(), effective_dataset, &table.name)
                .await
            {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!(
                        "Failed to get columns for {}: {e}",
                        full_table_id
                    );
                    warn!("{msg}");
                    errors.push(msg.clone());
                    incomplete_read_errors.push(msg);
                    container_tables_errored += 1;
                    continue;
                }
            };

            let table_type = table
                .table_type
                .as_deref()
                .unwrap_or("TABLE");

            // Cache table with embeddings
            match cache_table(CacheTableParams {
                db,
                embedding,
                ctx,
                project_id: &project_id,
                dataset_id: &cache_dataset,
                table_name: &table.name,
                table_type,
                columns: &columns,
                full_table_id: &full_table_id,
            })
            .await
            {
                Ok(()) => {
                    tables_indexed += 1;
                    container_tables_cached += 1;
                }
                Err(e) => {
                    let msg = format!("Failed to cache table {full_table_id}: {e}");
                    warn!("{msg}");
                    errors.push(msg);
                    container_tables_errored += 1;
                }
            }
        }

        // KYO-616: `tables.len()` here counts every table this container's
        // listing returned, including any analytics hidden (`_`-prefixed)
        // tables skipped above — those are neither cached nor errored, so
        // `tables_listed` can legitimately exceed `cached + errored`.
        log_container_table_summary(
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            indexer.container_label(),
            container,
            tables.len(),
            container_tables_cached,
            container_tables_errored,
        );
    }

    // KYO-616: per-run enumeration summary — containers discovered vs.
    // successfully enumerated, and the enumerated ones' names — logged
    // before the archive/status decisions below so a destructive run is
    // legible from logs alone.
    log_run_enumeration_summary(
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        indexer.container_label(),
        containers.len(),
        &enumerated_containers,
    );

    // Resolve the archive/status decision (KYO-385). These are two
    // different questions and must not be answered by one predicate:
    //
    // - Archiving keys off "was anything *listed*" (`seen_table_ids`) — a
    //   listed-but-unwritable table (schema read OK, `cache_table` write
    //   failed) demonstrably exists and must not be evicted. A successful
    //   container query returning 0 rows is just as unsafe to archive on as
    //   a failed one.
    // - Status keys off "was anything *usable*" (`tables_indexed`).
    //   Conflating the two — as the single `nothing_found` predicate this
    //   replaces did — is the KYO-385 bug: `seen_table_ids` is populated
    //   before `cache_table` runs, so a run where every table listed and
    //   read fine but every write failed always looked like `nothing_found
    //   == false` and silently reported `"idle"`, no matter how many
    //   `errors` accumulated.
    //
    // `deliberately_empty` is the one exception: the user explicitly
    // configured no containers, so an empty result is expected — archive
    // the existing catalog (removes stale tables from a datasource the user
    // intentionally emptied) and never report a failure for a run that
    // found nothing because there was nothing configured to look at. See
    // `resolve_run_outcome`'s doc comment for the full reasoning. This is
    // NOT the same test as `containers.is_empty()` (KYO-614): the latter is
    // also true when discovery itself came back with nothing, or every
    // configured container turned out invalid — neither of those is user
    // intent, and `ArchiveScope` below must not treat them as one.
    let mut outcome = resolve_run_outcome(
        !seen_table_ids.is_empty(),
        tables_indexed,
        &errors,
        deliberately_empty,
    );

    // KYO-1064: a listing that stopped short, a cap that hid rows, or a page
    // that failed means this run did not read everything. It must never
    // report itself complete (not even with warnings); use the existing
    // failed/error state.
    let incomplete_reason = apply_incomplete_read_failure(
        &mut outcome.status,
        &mut outcome.failure_reason,
        &incomplete_read_errors,
    );

    // KYO-614: which cached rows this run is even allowed to archive.
    // `deliberately_empty` is the sole path to `EntireDatasource` — every
    // other empty-`containers` case (discovery found nothing, every
    // configured container was invalid) resolves to `Containers` with
    // whatever (possibly empty) set was actually enumerated, so an
    // un-enumerated container's rows are never touched.
    let archive_scope = if deliberately_empty {
        ArchiveScope::EntireDatasource
    } else {
        ArchiveScope::Containers(enumerated_containers.clone())
    };

    // KYO-673: container presence comes from top-level discovery, before
    // table listing. A denied sibling or a column/cache failure cannot hide a
    // genuinely deleted container. A discovered parent also protects its cached
    // `database.schema` descendants when a nested listing is partial (KYO-941).
    // Complete parent listings retain the existing healthy child cleanup.
    // Retain outcome.archive: a wholly empty refresh is untrustworthy (KYO-622).
    if !deliberately_empty && outcome.archive {
        if discovery.complete {
            liveness.complete_projects.insert(project_id.clone());
        }
        if let Err(e) = reconcile_container_liveness_with_evidence(
            db, &ctx.workspace_id, &ctx.datasource_config_id, &liveness,
        ).await {
            warn!(error = %e, "failed to reconcile container liveness — skipping the liveness GC for this run");
        }
    }

    // KYO-614: did this run enumerate enough of the datasource's currently
    // -live containers to trust an "idle" status? Skipped for a
    // deliberately emptied selection — every previously-live container is
    // expected to look "un-enumerated" there by design, and warning about
    // that would be noise, not signal.
    if !deliberately_empty {
        match check_container_coverage(
            db,
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            &enumerated_containers,
        )
        .await
        {
            Ok(coverage) => apply_container_coverage(
                coverage,
                &mut outcome.status,
                &mut outcome.failure_reason,
                &mut errors,
            ),
            Err(e) => {
                warn!(
                    workspace_id = ctx.workspace_id,
                    datasource_config_id = ctx.datasource_config_id,
                    error = %e,
                    "failed to check container coverage — skipping the shortfall check for this run"
                );
            }
        }
    }

    let tables_archived = if outcome.archive {
        let archived_names = archive_missing_tables(
            db,
            &ctx.workspace_id,
            &ctx.datasource_config_id,
            &archive_scope,
            &seen_table_ids,
            tables_indexed,
        )
        .await
        .unwrap_or_default();
        archived_names.len()
    } else {
        warn!(
            workspace_id = ctx.workspace_id,
            datasource_config_id = ctx.datasource_config_id,
            any_container_succeeded,
            "No tables found — preserving existing catalog (archiving skipped)"
        );
        0
    };

    // Update datasource last refresh time
    let _ = update_datasource_last_refresh(db, &ctx.datasource_config_id).await;

    let _ = update_datasource_status(
        db,
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        outcome.status,
        None,
        outcome.failure_reason.as_deref(),
        &errors,
    )
    .await;

    // Close provider
    provider.close().await;

    let end_time = Utc::now();

    info!(
        workspace_id = ctx.workspace_id,
        datasource_config_id = ctx.datasource_config_id,
        tables_indexed,
        tables_archived,
        errors = errors.len(),
        elapsed_secs = (end_time - start_time).num_seconds(),
        "catalog indexing complete"
    );

    // If nothing was ever listed, return an error result so callers can
    // surface the failure rather than silently reporting zero tables
    // indexed. This is `!outcome.archive` rather than a write-failure
    // check: it fires only when discovery itself found nothing (or
    // `containers` was configured empty) — the same condition `nothing_found`
    // captured before the archive/status split, unaffected by KYO-385 (an
    // all-write-failed run still has `outcome.archive == true`, and falls
    // through to the `completed(..)` result below with its errors attached,
    // exactly as before).
    if !outcome.archive {
        let mut result =
            CatalogIndexResult::error("No tables discovered — existing catalog preserved")
                .with_times(&start_time.to_rfc3339(), &end_time.to_rfc3339())
                .with_ids(&ctx.datasource_config_id, &ctx.workspace_id);
        if !errors.is_empty() {
            result.errors = Some(errors);
        }
        return result;
    }

    let mut result = if let Some(reason) = incomplete_reason {
        let mut result = CatalogIndexResult::error(&reason)
            .with_times(&start_time.to_rfc3339(), &end_time.to_rfc3339())
            .with_ids(&ctx.datasource_config_id, &ctx.workspace_id);
        result.tables_indexed = tables_indexed;
        result.tables_archived = tables_archived;
        result
    } else {
        CatalogIndexResult::completed(tables_indexed, tables_archived)
            .with_times(&start_time.to_rfc3339(), &end_time.to_rfc3339())
            .with_ids(&ctx.datasource_config_id, &ctx.workspace_id)
    };

    if !errors.is_empty() {
        result.errors = Some(errors);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use kyomi_core::DbPool;
    use kyomi_datasource_server::{DatasourceProvider, QueryResult};
    use kyomi_embed::EmbeddingService;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    // ─── Log capture for KYO-217 credential-resolution warnings ────────────
    //
    // There is no `tracing-test` in this workspace and we were told not to add
    // a new dependency for this. `tracing-subscriber` is already a workspace
    // dependency (used by kyomi-core, apps/server, apps/desktop) — this wires
    // it in as a dev-dependency for kyomi-agent and uses its `fmt` layer with a
    // custom `MakeWriter` to capture formatted log lines into memory so tests
    // can assert on them directly, instead of only asserting on return values.

    #[derive(Clone, Default)]
    struct CapturingWriter(Arc<Mutex<Vec<u8>>>);

    impl CapturingWriter {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().expect("lock poisoned")).into_owned()
        }
    }

    impl std::io::Write for CapturingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock poisoned").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturingWriter {
        type Writer = CapturingWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    /// Installs a capturing `tracing` subscriber as the thread-local default
    /// for the duration of the returned guard. `#[tokio::test]` uses a
    /// current-thread runtime by default, so the thread-local dispatcher
    /// stays active across `.await` points in the test body.
    fn capture_logs() -> (CapturingWriter, tracing::subscriber::DefaultGuard) {
        let writer = CapturingWriter::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer.clone())
            .with_ansi(false)
            .without_time()
            .with_target(false)
            // Scope capture to WARN and above. `DbPool::connect` itself emits
            // an unrelated INFO "SQLite pool connected" line — without this
            // filter the "no warning at all" test below sees that line and
            // false-fails even though `resolve_indexing_credentials` logged
            // nothing.
            .with_max_level(tracing::Level::WARN)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        (writer, guard)
    }

    /// Seeds the FK chain `resolve_indexing_credentials` walks: a user, a
    /// workspace they own, and a datasource config to attach credentials to.
    async fn seed_credential_resolution_rows(sq: &sqlx::SqlitePool, user_id: &str, email: &str) {
        sqlx::query("INSERT INTO users (user_id, email) VALUES (?, ?)")
            .bind(user_id)
            .bind(email)
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) \
             VALUES ('ws-cred', 'WS', ?)",
        )
        .bind(user_id)
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds-cred', 'ws-cred', 'DS', 'postgres', 'ds-cred')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");
    }

    fn cred_resolution_ctx(key: [u8; 32]) -> IndexerContext {
        IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws-cred".to_string(),
            datasource_config_id: "ds-cred".to_string(),
            connection_config: json!({}),
            encryption_key: Arc::new(key),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
        }
    }

    /// KYO-217 regression: the `users` lookup query itself can fail (pool
    /// exhaustion, connection blip, transient Postgres error) — distinct from
    /// "email not found," which is a normal `Ok(None)`. Proven by dropping
    /// the `users` table so `SELECT user_id FROM users WHERE email = $1`
    /// itself errors, rather than merely returning zero rows: an empty
    /// result would silently take the same "no credentials" path and prove
    /// nothing about this failure mode.
    #[tokio::test]
    async fn users_lookup_query_failure_returns_none_and_warns_without_leaking_email() {
        let (writer, _guard) = capture_logs();

        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        // No rows seeded — the `users` lookup is the very first DB step in
        // `resolve_indexing_credentials`, so nothing else needs to exist for
        // this failure mode. Dropping the table with no FK-dependent rows
        // present (unlike the seeded fixture, which would trip SQLite's
        // "FOREIGN KEY constraint failed" on a referenced parent table)
        // gives a clean, genuine query error.
        sqlx::query("DROP TABLE users")
            .execute(sq)
            .await
            .expect("drop users table");

        let ctx = cred_resolution_ctx([2u8; 32]);
        let result =
            resolve_indexing_credentials(&db, &ctx, Some("u-lookup-fail@test.local"), None).await;

        assert!(
            result.is_none(),
            "a failed user lookup must not resolve credentials"
        );

        let logs = writer.contents();
        assert!(
            logs.contains("failed to look up user for catalog indexing credential resolution"),
            "expected the users-lookup warning, got logs: {logs}"
        );
        assert!(
            !logs.contains("u-lookup-fail@test.local"),
            "the user's email is PII and must never appear in this indexing-path log, \
             got logs: {logs}"
        );
    }

    /// KYO-217 regression: `get_user_credential`'s query can fail
    /// independently of the (successful) users lookup that precedes it —
    /// same operational shape as the case above, one query later. Proven by
    /// dropping `user_datasource_credentials` so its SELECT itself errors.
    #[tokio::test]
    async fn get_user_credential_query_failure_returns_none_and_warns() {
        let (writer, _guard) = capture_logs();

        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        seed_credential_resolution_rows(sq, "u-cred-fail", "u-cred-fail@test.local").await;

        // Force a genuine query error, not an empty result. The user row
        // resolved fine above; only the credential-fetch query fails.
        sqlx::query("DROP TABLE user_datasource_credentials")
            .execute(sq)
            .await
            .expect("drop user_datasource_credentials table");

        let ctx = cred_resolution_ctx([3u8; 32]);
        let result =
            resolve_indexing_credentials(&db, &ctx, Some("u-cred-fail@test.local"), None).await;

        assert!(
            result.is_none(),
            "a failed credential fetch must not resolve credentials"
        );

        let logs = writer.contents();
        assert!(
            logs.contains("failed to fetch stored credentials for catalog indexing"),
            "expected the credential-fetch warning, got logs: {logs}"
        );
    }

    /// KYO-217 case 1: decryption succeeds but the plaintext isn't valid JSON.
    ///
    /// This is the sharpest of the three failure modes — the key is right and
    /// the ciphertext is intact, so a silent `None` here hides schema drift or
    /// corruption. Must return `None` AND emit a warning distinguishable from
    /// the decrypt-failure warning below it.
    #[tokio::test]
    async fn parse_failure_returns_none_and_warns_distinctly_from_decrypt_failure() {
        let (writer, _guard) = capture_logs();

        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        seed_credential_resolution_rows(sq, "u-parse", "u-parse@test.local").await;

        let key = [7u8; 32];
        let encrypted =
            kyomi_auth::encryption::encrypt("this is not json {{{", &key).expect("encrypt");
        sqlx::query(
            "INSERT INTO user_datasource_credentials \
             (user_id, datasource_config_id, workspace_id, credentials) \
             VALUES (?, 'ds-cred', 'ws-cred', ?)",
        )
        .bind("u-parse")
        .bind(&encrypted)
        .execute(sq)
        .await
        .expect("insert credential");

        let ctx = cred_resolution_ctx(key);
        let result =
            resolve_indexing_credentials(&db, &ctx, Some("u-parse@test.local"), None).await;

        assert!(
            result.is_none(),
            "decrypted-but-unparseable credentials must not resolve"
        );

        let logs = writer.contents();
        assert!(
            logs.contains("decrypted credentials failed to parse for catalog indexing"),
            "expected the parse-failure warning, got logs: {logs}"
        );
        assert!(
            !logs.contains("failed to decrypt stored credentials for catalog indexing"),
            "parse failure must not also emit the decrypt-failure message — \
             the two must stay distinguishable, got logs: {logs}"
        );
        assert!(
            logs.contains("ds-cred"),
            "warning must identify which datasource_config_id (and thus provider) \
             failed, got logs: {logs}"
        );
    }

    /// KYO-217 case 2 (regression guard): decryption itself fails. The
    /// existing decrypt-failure warning must still fire, and must stay
    /// distinct from the new parse-failure message added alongside it —
    /// this is what stops the two from merging into one indistinguishable
    /// warning in a future edit.
    #[tokio::test]
    async fn decrypt_failure_returns_none_and_keeps_existing_warning() {
        let (writer, _guard) = capture_logs();

        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        seed_credential_resolution_rows(sq, "u-decrypt", "u-decrypt@test.local").await;

        // Too short to be a valid AES-256-GCM payload (version + nonce + tag) —
        // `kyomi_auth::encryption::decrypt` rejects it before ever touching JSON.
        sqlx::query(
            "INSERT INTO user_datasource_credentials \
             (user_id, datasource_config_id, workspace_id, credentials) \
             VALUES ('u-decrypt', 'ds-cred', 'ws-cred', 'short')",
        )
        .execute(sq)
        .await
        .expect("insert credential");

        let ctx = cred_resolution_ctx([9u8; 32]);
        let result =
            resolve_indexing_credentials(&db, &ctx, Some("u-decrypt@test.local"), None).await;

        assert!(result.is_none(), "undecryptable credentials must not resolve");

        let logs = writer.contents();
        assert!(
            logs.contains("failed to decrypt stored credentials for catalog indexing"),
            "expected the existing decrypt-failure warning, got logs: {logs}"
        );
        assert!(
            !logs.contains("decrypted credentials failed to parse for catalog indexing"),
            "decrypt failure must not also emit the parse-failure message, got logs: {logs}"
        );
    }

    /// KYO-217 case 3 (most important): a user with genuinely no stored
    /// credential row is a normal, expected condition — not a failure. It
    /// must return `None` with NO warning at all, or this fix turns routine
    /// "user hasn't connected this datasource" cases into permanent log noise.
    #[tokio::test]
    async fn no_credential_row_returns_none_without_any_warning() {
        let (writer, _guard) = capture_logs();

        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        seed_credential_resolution_rows(sq, "u-none", "u-none@test.local").await;
        // Deliberately no INSERT into user_datasource_credentials.

        let ctx = cred_resolution_ctx([1u8; 32]);
        let result = resolve_indexing_credentials(&db, &ctx, Some("u-none@test.local"), None).await;

        assert!(result.is_none(), "no stored credentials should resolve to None");

        let logs = writer.contents();
        assert!(
            logs.trim().is_empty(),
            "no credential row is expected/routine and must not log anything, got logs: {logs}"
        );
    }

    /// Minimal provider stub. The mock indexer overrides all catalog SQL, so
    /// only `test_connection`/`close` are ever exercised.
    struct MockProvider;

    #[async_trait]
    impl DatasourceProvider for MockProvider {
        async fn test_connection(&self) -> kyomi_connect_protocol::Result<bool> {
            Ok(true)
        }

        async fn execute_query(
            &self,
            _sql: &str,
            _limit: Option<u32>,
            _offset: Option<u32>,
            _include_total: bool,
            _job_id: Option<&str>,
        ) -> kyomi_connect_protocol::Result<QueryResult> {
            Ok(QueryResult::success_empty())
        }

        async fn close(&self) {}
    }

    /// Mimics the Redshift/Postgres indexers: `get_project_id` returns the
    /// database name (non-empty), which is what triggers the 3-part archival
    /// key vs 2-part seen-key mismatch.
    struct MockRedshiftIndexer;

    #[async_trait]
    impl SQLCatalogIndexer for MockRedshiftIndexer {
        fn container_label(&self) -> &str {
            "schema"
        }

        fn container_config_key(&self) -> &str {
            "catalog_schemas"
        }

        async fn create_provider(
            &self,
            _connection_config: &Value,
            _credentials: &Value,
            _deployment: kyomi_core::datasource_registry::Deployment,
            _managed_datasource: Option<kyomi_core::ManagedDatasource>,
        ) -> Result<Box<dyn DatasourceProvider>> {
            Ok(Box::new(MockProvider))
        }

        async fn discover_all_containers(
            &self,
            _provider: &dyn DatasourceProvider,
        ) -> Result<ContainerDiscovery> {
            Ok(ContainerDiscovery::complete(vec!["public".to_string()]))
        }

        async fn get_tables_in_container(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _max_tables: Option<usize>,
        ) -> Result<Vec<TableEntry>> {
            Ok(vec![
                TableEntry {
                    name: "users".to_string(),
                    table_type: Some("BASE TABLE".to_string()),
                    dataset_override: None,
                },
                TableEntry {
                    name: "events".to_string(),
                    table_type: Some("BASE TABLE".to_string()),
                    dataset_override: None,
                },
            ])
        }

        async fn get_table_columns(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _table_name: &str,
        ) -> Result<Vec<ColumnEntry>> {
            Ok(vec![ColumnEntry {
                name: "id".to_string(),
                col_type: Some("number".to_string()),
                native_type: Some("INTEGER".to_string()),
                description: None,
            }])
        }

        fn get_project_id(&self, ctx: &IndexerContext) -> String {
            ctx.connection_config
                .get("database")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        }
    }

    /// Migrated from the deleted `ConnectIndexer` suite (KYO-967): an explicit
    /// empty container selection ("index nothing") archives every previously
    /// cached table, and the run reports idle rather than failed. Connect
    /// datasources now run through this same shared path.
    #[tokio::test]
    async fn explicit_empty_container_selection_archives_every_cached_table() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'RS', 'redshift', 'rs')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");
        for i in 0..3 {
            sqlx::query("INSERT INTO datasource_table_cache (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived) VALUES ('ws1', 'ds1', '', ?, 'table', '{}', 0)")
                .bind(format!("schema_{i}"))
                .execute(sq)
                .await
                .expect("seed cached table");
        }

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".into(),
            datasource_config_id: "ds1".into(),
            connection_config: serde_json::json!({"database": "db", "catalog_schemas": []}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let creds = serde_json::json!({"user": "u", "password": "p"});
        let result = index_catalog_sql(
            &MockRedshiftIndexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&creds),
            None,
        )
        .await;

        assert_ne!(result.status, "error", "explicit empty selection is not a failure: {result:?}");
        let live: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM datasource_table_cache WHERE datasource_config_id = 'ds1' AND is_archived = 0",
        )
        .fetch_one(sq)
        .await
        .expect("count live");
        assert_eq!(live, 0, "every cached table must be archived");
        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = 'ds1'",
        )
        .fetch_one(sq)
        .await
        .expect("status");
        assert_eq!(status, "idle");
    }

    /// Regression for the Redshift/Postgres "0 tables found / N archived" bug.
    ///
    /// When a SQL indexer reports a non-empty `project_id` (Redshift and
    /// Postgres return the database name), the refresh loop must record each
    /// cached table in `seen_table_ids` under the SAME 3-part identity that
    /// `archive_missing_tables` reconstructs from the stored
    /// `(project_id, dataset_id, table_id)` columns. Before the fix the seen-key
    /// was the 2-part `schema.table`, so every freshly-cached table was archived
    /// the instant it was cached — the catalog came back empty.
    #[tokio::test]
    async fn redshift_refresh_does_not_archive_freshly_cached_tables() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        // Seed FK parents: users -> workspaces -> datasource_configs.
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'RS', 'redshift', 'rs')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".to_string(),
            datasource_config_id: "ds1".to_string(),
            connection_config: json!({ "database": "analytics" }),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let credentials = json!({ "user": "x", "password": "y" });

        let result = index_catalog_sql(
            &MockRedshiftIndexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        assert_eq!(
            result.tables_archived, 0,
            "freshly-cached tables must not be archived (bug archived all of them)"
        );

        // The user-observable symptom: rows must remain un-archived so they
        // show up in the catalog.
        let visible: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM datasource_table_cache WHERE is_archived = 0")
                .fetch_one(sq)
                .await
                .expect("count visible tables");
        assert_eq!(
            visible, 2,
            "both tables should remain visible in the catalog after refresh"
        );
    }


    /// AC3 (KYO-385): a genuine mixed run — one table's `cache_table` call
    /// takes the "schema unchanged AND embeddings exist" skip branch
    /// (`crates/kyomi-auth/src/catalog/helpers.rs`, the `Ok(())` path that
    /// never calls `generate_and_store_embeddings`, so it never touches
    /// pgvector) and genuinely counts toward `tables_indexed`, while a
    /// second, newly-discovered table still fails on this SQLite pool
    /// exactly as in the all-failed tests above. This is the one scenario
    /// none of those tests can exercise, because they never seed a
    /// matching pre-existing cache + embeddings row: on this pool
    /// `store_search_embeddings` unconditionally errors, so without the
    /// skip branch `tables_indexed` can only ever be `0`.
    ///
    /// Also seeds a third, unrelated stale table that this run's discovery
    /// never lists, to confirm archiving runs *normally* here — not the
    /// "preserve everything" branch that a `nothing_listed` run takes.
    #[tokio::test]
    async fn partial_write_failure_one_cached_one_failed_resolves_to_idle() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        // Seed FK parents: users -> workspaces -> datasource_configs.
        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'RS', 'redshift', 'rs')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");

        // Stale table this run's discovery will never list — proves
        // archiving ran normally (not skipped) when the run finds *some*
        // real evidence of tables.
        sqlx::query(
            r#"
            INSERT INTO datasource_table_cache
                (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
            VALUES ('ws1', 'ds1', 'analytics', 'public', 'stale_table', '{}', 0)
            "#,
        )
        .execute(sq)
        .await
        .expect("seed stale cache row");

        // `users` — pre-seeded with a `table_metadata` whose schema
        // signature matches exactly what `MockRedshiftIndexer::
        // get_table_columns` returns (`id`/`number`/no description, same
        // for every table name it's asked about), plus a search-embeddings
        // row so `cache_table`'s "schema unchanged AND embeddings exist"
        // branch is taken: `compute_schema_signature` reads `col_type` off
        // the freshly-discovered `ColumnEntry`, `extract_schema_signature`
        // reads the stored `columns[].type` — both must resolve to
        // `[("id", "number", "")]`, or the skip branch will be missed and
        // `users` will silently fail its write too, defeating the point of
        // this fixture.
        let insert_result = sqlx::query(
            r#"
            INSERT INTO datasource_table_cache
                (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
            VALUES ('ws1', 'ds1', 'analytics', 'public', 'users', ?, 0)
            "#,
        )
        .bind(
            json!({
                "table_name": "users",
                "dataset_id": "public",
                "project_id": "analytics",
                "table_type": "BASE TABLE",
                "columns": [
                    {"name": "id", "type": "number", "native_type": "INTEGER", "description": ""}
                ],
            })
            .to_string(),
        )
        .execute(sq)
        .await
        .expect("seed users cache row");
        let users_cache_id = insert_result.last_insert_rowid();

        sqlx::query(
            r#"
            INSERT INTO datasource_search_embeddings
                (table_cache_id, workspace_id, project_id, dataset_id, table_id, entry_type, text, weight, embedding, datasource_config_id)
            VALUES (?, 'ws1', 'analytics', 'public', 'users', 'schema_table', 'public.users', 1.0, ?, 'ds1')
            "#,
        )
        .bind(users_cache_id)
        .bind(vec![0u8; 4])
        .execute(sq)
        .await
        .expect("seed users embedding row");

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".to_string(),
            datasource_config_id: "ds1".to_string(),
            connection_config: json!({ "database": "analytics" }),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let credentials = json!({ "user": "x", "password": "y" });

        let result = index_catalog_sql(
            &MockRedshiftIndexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        // Loud failure mode if the skip branch was missed: this would read
        // `0`, not `1`, and every other assertion below would be testing
        // the wrong scenario (another all-failed run) for the wrong reason.
        assert_eq!(
            result.tables_indexed, 1,
            "users must take the schema-unchanged/embeddings-exist skip branch and genuinely count \
             as indexed — if this is 0, the seeded schema signature didn't match and users failed too"
        );

        let errors = result
            .errors
            .as_deref()
            .expect("the events write failure must still reach the caller-visible result");
        assert_eq!(errors.len(), 1, "got: {errors:?}");
        assert!(
            errors[0].contains("events"),
            "the one real failure must be for events, got: {errors:?}"
        );

        assert_eq!(
            result.tables_archived, 1,
            "the stale table must be archived — this run found real evidence of tables, so archiving \
             must run normally, not take the nothing-listed preserve-everything branch"
        );

        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read datasource status");
        assert_eq!(
            status, "idle",
            "AC3: a partial write failure (one cached, one failed) must still resolve to idle"
        );

        // Parsed inline rather than via connect.rs's `datasource_progress_envelope`
        // helper (that module's test-only fixture, not shared).
        let progress_raw: String = sqlx::query_scalar(
            "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read progress envelope");
        let envelope: Value =
            serde_json::from_str(&progress_raw).expect("progress envelope must be valid JSON");
        let warnings = envelope
            .get("warnings")
            .and_then(|w| w.as_array())
            .expect("warnings must be a present JSON array");
        assert_eq!(warnings.len(), 1, "got: {warnings:?}");
        assert!(
            warnings[0]
                .as_str()
                .is_some_and(|w| w.contains("events")),
            "the events write failure must also be persisted in the warnings array, got: {warnings:?}"
        );

        let stale_archived: i64 = sqlx::query_scalar(
            "SELECT is_archived FROM datasource_table_cache WHERE datasource_config_id = 'ds1' AND table_id = 'stale_table'",
        )
        .fetch_one(sq)
        .await
        .expect("read stale_table archival state");
        assert_eq!(stale_archived, 1, "stale_table must be archived — it was never re-listed this run");

        let visible: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM datasource_table_cache WHERE datasource_config_id = 'ds1' AND is_archived = 0")
                .fetch_one(sq)
                .await
                .expect("count visible tables");
        assert_eq!(
            visible, 2,
            "users (skip-branch success) and events (write-failed but still cached) must both remain visible"
        );
    }
    // ── get_tables_in_container_with_partial_failures wiring (KYO-126, second pass) ──
    //
    // Databricks-shaped mock: overrides `get_tables_in_container_with_partial_failures`
    // directly (bypassing SQL entirely) to prove that whatever an indexer
    // returns through this channel actually reaches `errors` and, from there,
    // `resolve_final_status` — independent of Databricks' own SQL plumbing,
    // which is unit-tested separately in `indexers::databricks`.
    struct MockPartialFailureIndexer {
        tables: Vec<TableEntry>,
        partial_failures: Vec<String>,
    }

    #[async_trait]
    impl SQLCatalogIndexer for MockPartialFailureIndexer {
        fn container_label(&self) -> &str {
            "catalog"
        }

        fn container_config_key(&self) -> &str {
            "catalog_catalogs"
        }

        async fn create_provider(
            &self,
            _connection_config: &Value,
            _credentials: &Value,
            _deployment: kyomi_core::datasource_registry::Deployment,
            _managed_datasource: Option<kyomi_core::ManagedDatasource>,
        ) -> Result<Box<dyn DatasourceProvider>> {
            Ok(Box::new(MockProvider))
        }

        async fn discover_all_containers(
            &self,
            _provider: &dyn DatasourceProvider,
        ) -> Result<ContainerDiscovery> {
            Ok(ContainerDiscovery::complete(vec!["main".to_string()]))
        }

        async fn get_tables_in_container(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _max_tables: Option<usize>,
        ) -> Result<Vec<TableEntry>> {
            Ok(self.tables.clone())
        }

        async fn get_tables_in_container_with_partial_failures(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _max_tables: Option<usize>,
        ) -> Result<(Vec<TableEntry>, Vec<String>)> {
            Ok((self.tables.clone(), self.partial_failures.clone()))
        }

        async fn get_table_columns(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _table_name: &str,
        ) -> Result<Vec<ColumnEntry>> {
            Ok(vec![ColumnEntry {
                name: "id".to_string(),
                col_type: Some("number".to_string()),
                native_type: Some("INTEGER".to_string()),
                description: None,
            }])
        }
    }

    /// Seeds the same FK chain as `redshift_refresh_does_not_archive_freshly_cached_tables`,
    /// parameterized so the two new tests below don't collide on row IDs.
    async fn seed_partial_failure_fixture(sq: &sqlx::SqlitePool, suffix: &str) -> IndexerContext {
        let user_id = format!("u-pf-{suffix}");
        let workspace_id = format!("ws-pf-{suffix}");
        let datasource_config_id = format!("ds-pf-{suffix}");

        sqlx::query("INSERT INTO users (user_id, email) VALUES (?, ?)")
            .bind(&user_id)
            .bind(format!("{user_id}@test.local"))
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query("INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES (?, 'WS', ?)")
            .bind(&workspace_id)
            .bind(&user_id)
            .execute(sq)
            .await
            .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES (?, ?, 'DB', 'databricks', ?)",
        )
        .bind(&datasource_config_id)
        .bind(&workspace_id)
        .bind(format!("db-{suffix}"))
        .execute(sq)
        .await
        .expect("insert datasource_config");

        IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id,
            datasource_config_id,
            connection_config: json!({}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
        }
    }

    /// KYO-126, second pass: a Databricks-shaped catalog where every schema
    /// is permission-denied must end up `"failed"` on the datasource's
    /// status column with a real reason, not `"idle"`. Before this fix, the
    /// per-schema failures never reached `errors` at all — the container
    /// call returned `Ok(vec![])`, `resolve_final_status(true, &[])` always
    /// resolves to `("idle", None)` regardless of how the emptiness arose.
    #[tokio::test]
    async fn databricks_shaped_all_schemas_failing_reports_failed_not_idle() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = seed_partial_failure_fixture(sq, "allfail").await;
        let embedding = EmbeddingService::new().expect("load embedding model");
        let credentials = json!({ "token": "x" });

        let indexer = MockPartialFailureIndexer {
            tables: Vec::new(),
            partial_failures: vec![
                "Failed to list tables in schema 'main.sales': permission denied".to_string(),
                "Failed to list tables in schema 'main.marketing': permission denied".to_string(),
            ],
        };

        let result = index_catalog_sql(
            &indexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        assert_eq!(
            result.errors.as_ref().map(Vec::len),
            Some(2),
            "both per-schema partial failures must reach the errors accumulator"
        );

        // The datasource-scoped status column is what the UI actually reads
        // (`CatalogIndexResult::status` is always "error" whenever nothing
        // is found, successful-empty or genuinely-failed alike — see
        // `resolve_final_status`'s doc comment for why that distinction
        // lives in the status column instead).
        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read datasource status");
        assert_eq!(
            status, "failed",
            "a catalog where every schema is permission-denied must surface as failed"
        );
    }

    /// AC1 headline (KYO-385): a Databricks-shaped catalog where one schema
    /// is permission-denied (`main.marketing`) while the other schema's one
    /// table (`orders`, from `main.sales`) lists and reads fine — but its
    /// `cache_table` write fails too, on this in-memory SQLite pool, since
    /// `store_search_embeddings` unconditionally errors (pgvector
    /// unsupported). So `tables_indexed` ends at `0`: nothing from either
    /// schema was actually usable this run, and with two real errors
    /// recorded (the schema-list denial and the write failure) the correct
    /// status is `"failed"`.
    ///
    /// This test used to be named `..._still_completes` and asserted
    /// `"idle"` — the KYO-126 "one bad apple" doctrine it was written to
    /// pin (one denied schema must not fail tables found in a sibling
    /// schema) is still true, and still demonstrated below by the cached
    /// row surviving archival, but the *status* claim was wrong: it relied
    /// on `seen_table_ids` (populated as soon as `orders` was discovered,
    /// independent of whether its embeddings could be stored) rather than
    /// on `tables_indexed`, which is exactly the KYO-385 bug. KYO-364 fixed
    /// the equivalent case on the BigQuery REST path
    /// (`kyomi_auth::catalog::indexers::user_dataset::resolve_run_outcome`,
    /// now shared via `kyomi_auth::catalog::helpers::resolve_run_outcome`);
    /// this test is the SQL-indexer-template port of that fix.
    #[tokio::test]
    async fn databricks_shaped_partial_schema_failure_all_writes_failed_resolves_to_failed() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let ctx = seed_partial_failure_fixture(sq, "partial").await;
        let embedding = EmbeddingService::new().expect("load embedding model");
        let credentials = json!({ "token": "x" });

        let indexer = MockPartialFailureIndexer {
            tables: vec![TableEntry {
                name: "orders".to_string(),
                table_type: Some("TABLE".to_string()),
                dataset_override: Some("main.sales".to_string()),
            }],
            partial_failures: vec![
                "Failed to list tables in schema 'main.marketing': permission denied".to_string(),
            ],
        };

        let result = index_catalog_sql(
            &indexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        // Two errors, not one: the schema-list partial failure PLUS a
        // `cache_table` write failure for `orders` (KYO-364) — pgvector
        // storage is unsupported on the in-memory SQLite pool this test runs
        // against (see the comment below), so `cache_table` always returns
        // `Err` here. Before KYO-364, `cache_table` returned a bare `false`
        // on any failure, and this loop's `if cached { tables_indexed += 1 }`
        // simply didn't increment — the failure never reached `errors` at
        // all. It now does.
        assert_eq!(
            result.errors.as_deref().map(<[String]>::len),
            Some(2),
            "the schema-list partial failure and the orders cache_table write failure must both surface"
        );
        let errors = result.errors.as_deref().expect("errors present");
        assert!(
            errors.iter().any(|e| e.contains("main.marketing")),
            "schema-list partial failure must be present, got: {errors:?}"
        );
        assert!(
            errors.iter().any(|e| e.contains("orders")),
            "cache_table write failure for orders must be present, got: {errors:?}"
        );

        // Not `result.tables_indexed` — `cache_table` only counts a table as
        // "indexed" if embedding storage also succeeds, and pgvector storage
        // is unsupported on the in-memory SQLite pool this test runs
        // against (see `redshift_refresh_does_not_archive_freshly_cached_tables`
        // above, which has the same property and asserts on the cache row
        // directly for the same reason). Archiving keys off `seen_table_ids`
        // (populated as soon as `orders` is discovered, independent of
        // whether its embeddings could be stored) — not `tables_indexed` —
        // so the accessible schema's table is still cached/preserved here
        // (the KYO-324 invariant) even though the run as a whole is
        // reported failed below.
        let cached_rows: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM datasource_table_cache WHERE datasource_config_id = ? AND is_archived = 0",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("count cached tables");
        assert_eq!(
            cached_rows, 1,
            "the accessible schema's table must still be cached despite the other schema's failure"
        );

        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read datasource status");
        assert_eq!(
            status, "failed",
            "zero usable tables with two real errors recorded must surface as failed, not idle"
        );

        let progress: String = sqlx::query_scalar(
            "SELECT catalog_refresh_progress FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read progress envelope");
        assert!(
            progress.contains("main.marketing"),
            "failure reason must name a real underlying error, not a generic message, got: {progress}"
        );
    }

    // ── KYO-614: container-scoped archiving wired through index_catalog_sql ──

    /// KYO-614 item 3: a container the user configured that
    /// `discover_all_containers` did not return must surface as a real
    /// `errors` entry (reaching the persisted `warnings`/`failure_reason`),
    /// and — because it was never enumerated this run — its cached rows
    /// must be preserved, not archived.
    #[tokio::test]
    async fn configured_missing_container_is_surfaced_and_preserved() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'RS', 'redshift', 'rs')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");

        // A cached row under the configured-but-missing container.
        sqlx::query(
            r#"
            INSERT INTO datasource_table_cache
                (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
            VALUES ('ws1', 'ds1', 'analytics', 'ghost', 'old_table', '{}', 0)
            "#,
        )
        .execute(sq)
        .await
        .expect("seed ghost cache row");

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".to_string(),
            datasource_config_id: "ds1".to_string(),
            connection_config: json!({ "database": "analytics", "catalog_schemas": ["public", "ghost"] }),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let credentials = json!({ "user": "x", "password": "y" });

        let result = index_catalog_sql(
            &MockRedshiftIndexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        let errors = result
            .errors
            .as_deref()
            .expect("the missing-container message must reach the caller-visible result");
        assert!(
            errors.iter().any(|e| e.contains("ghost")),
            "the missing configured container must be named in errors, got: {errors:?}"
        );

        let ghost_archived: i64 = sqlx::query_scalar(
            "SELECT is_archived FROM datasource_table_cache WHERE datasource_config_id = 'ds1' AND dataset_id = 'ghost'",
        )
        .fetch_one(sq)
        .await
        .expect("read ghost archival state");
        assert_eq!(
            ghost_archived, 0,
            "a configured-but-missing container was never enumerated and must be preserved"
        );
    }

    /// Configurable single-container mock for the material-shortfall test
    /// below. Its one table is seeded to match exactly, so `cache_table`
    /// takes the schema-unchanged/embeddings-exist skip branch (see
    /// `partial_write_failure_one_cached_one_failed_resolves_to_idle` above
    /// for why that fixture shape is needed on this in-memory SQLite pool)
    /// and genuinely counts toward `tables_indexed` — the precondition for
    /// this scenario, since without at least one real success the run would
    /// resolve to `"failed"` regardless of the shortfall check this test
    /// exists to pin.
    struct MockSingleContainerIndexer {
        container: String,
        table_name: String,
    }

    #[async_trait]
    impl SQLCatalogIndexer for MockSingleContainerIndexer {
        fn container_label(&self) -> &str {
            "schema"
        }

        fn container_config_key(&self) -> &str {
            "catalog_schemas"
        }

        async fn create_provider(
            &self,
            _connection_config: &Value,
            _credentials: &Value,
            _deployment: kyomi_core::datasource_registry::Deployment,
            _managed_datasource: Option<kyomi_core::ManagedDatasource>,
        ) -> Result<Box<dyn DatasourceProvider>> {
            Ok(Box::new(MockProvider))
        }

        async fn discover_all_containers(
            &self,
            _provider: &dyn DatasourceProvider,
        ) -> Result<ContainerDiscovery> {
            Ok(ContainerDiscovery::complete(vec![self.container.clone()]))
        }

        async fn get_tables_in_container(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _max_tables: Option<usize>,
        ) -> Result<Vec<TableEntry>> {
            Ok(vec![TableEntry {
                name: self.table_name.clone(),
                table_type: Some("BASE TABLE".to_string()),
                dataset_override: None,
            }])
        }

        async fn get_table_columns(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _table_name: &str,
        ) -> Result<Vec<ColumnEntry>> {
            Ok(vec![ColumnEntry {
                name: "id".to_string(),
                col_type: Some("number".to_string()),
                native_type: Some("INTEGER".to_string()),
                description: None,
            }])
        }
    }

    /// AC4 (SQL-template path): enumerating 1 of 4 live containers is a
    /// material shortfall (KYO-614) — the run must not report `"idle"` even
    /// though the one container it did enumerate found a genuinely usable
    /// table, and the three un-enumerated containers must be left
    /// untouched (not just "not archived" — the coverage check itself must
    /// not be the thing that archives them).
    #[tokio::test]
    async fn material_container_shortfall_does_not_report_idle() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'PG', 'postgres', 'pg')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");

        // The schema-matching + embedded row so `ds_a.t_seed` takes the
        // skip branch and genuinely counts as indexed.
        let insert_result = sqlx::query(
            r#"
            INSERT INTO datasource_table_cache
                (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
            VALUES ('ws1', 'ds1', '', 'ds_a', 't_seed', ?, 0)
            "#,
        )
        .bind(
            json!({
                "table_name": "t_seed",
                "dataset_id": "ds_a",
                "project_id": "",
                "table_type": "BASE TABLE",
                "columns": [
                    {"name": "id", "type": "number", "native_type": "INTEGER", "description": ""}
                ],
            })
            .to_string(),
        )
        .execute(sq)
        .await
        .expect("seed ds_a cache row");
        let cache_id = insert_result.last_insert_rowid();
        sqlx::query(
            r#"
            INSERT INTO datasource_search_embeddings
                (table_cache_id, workspace_id, project_id, dataset_id, table_id, entry_type, text, weight, embedding, datasource_config_id)
            VALUES (?, 'ws1', '', 'ds_a', 't_seed', 'schema_table', 'ds_a.t_seed', 1.0, ?, 'ds1')
            "#,
        )
        .bind(cache_id)
        .bind(vec![0u8; 4])
        .execute(sq)
        .await
        .expect("seed embedding row");

        // Three OTHER live containers this run never enumerates —
        // `MockSingleContainerIndexer::discover_all_containers` only ever
        // returns "ds_a".
        for (dataset_id, table_id) in [("ds_b", "t1"), ("ds_c", "t1"), ("ds_d", "t1")] {
            sqlx::query(
                r#"
                INSERT INTO datasource_table_cache
                    (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
                VALUES ('ws1', 'ds1', '', ?, ?, '{}', 0)
                "#,
            )
            .bind(dataset_id)
            .bind(table_id)
            .execute(sq)
            .await
            .expect("seed other-container cache row");
        }

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".to_string(),
            datasource_config_id: "ds1".to_string(),
            connection_config: json!({}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let credentials = json!({ "user": "x", "password": "y" });
        let indexer = MockSingleContainerIndexer {
            container: "ds_a".to_string(),
            table_name: "t_seed".to_string(),
        };

        let result = index_catalog_sql(
            &indexer,
            &ctx,
            &db,
            &embedding,
            None,
            Some(&credentials),
            None,
        )
        .await;

        assert_eq!(
            result.tables_indexed, 1,
            "the skip-branch table must genuinely count as indexed — the precondition \
             this test needs (otherwise the run would already be \"failed\" for an \
             unrelated reason)"
        );

        let status: String = sqlx::query_scalar(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = ?",
        )
        .bind(&ctx.datasource_config_id)
        .fetch_one(sq)
        .await
        .expect("read datasource status");
        assert_eq!(
            status, "failed",
            "enumerating 1 of 4 live containers is a material shortfall and must not report idle"
        );

        for dataset_id in ["ds_b", "ds_c", "ds_d"] {
            let is_archived: i64 = sqlx::query_scalar(
                "SELECT is_archived FROM datasource_table_cache WHERE datasource_config_id = 'ds1' AND dataset_id = ?",
            )
            .bind(dataset_id)
            .fetch_one(sq)
            .await
            .expect("read archival state");
            assert_eq!(
                is_archived, 0,
                "{dataset_id} was never enumerated this run and must be preserved"
            );
        }
    }

    /// Always discovers zero containers — models the SQL-template path's
    /// "reachable but empty" scenario for the KYO-622 regression test
    /// below, mirroring `MockSingleContainerIndexer` above but with an
    /// empty `discover_all_containers` result instead of one live
    /// container.
    struct MockAlwaysEmptyIndexer;

    #[async_trait]
    impl SQLCatalogIndexer for MockAlwaysEmptyIndexer {
        fn container_label(&self) -> &str {
            "schema"
        }

        fn container_config_key(&self) -> &str {
            "catalog_schemas"
        }

        async fn create_provider(
            &self,
            _connection_config: &Value,
            _credentials: &Value,
            _deployment: kyomi_core::datasource_registry::Deployment,
            _managed_datasource: Option<kyomi_core::ManagedDatasource>,
        ) -> Result<Box<dyn DatasourceProvider>> {
            Ok(Box::new(MockProvider))
        }

        async fn discover_all_containers(
            &self,
            _provider: &dyn DatasourceProvider,
        ) -> Result<ContainerDiscovery> {
            Ok(ContainerDiscovery::complete(Vec::new()))
        }

        async fn get_tables_in_container(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _max_tables: Option<usize>,
        ) -> Result<Vec<TableEntry>> {
            Ok(Vec::new())
        }

        async fn get_table_columns(
            &self,
            _provider: &dyn DatasourceProvider,
            _container_name: &str,
            _table_name: &str,
        ) -> Result<Vec<ColumnEntry>> {
            Ok(Vec::new())
        }
    }

    /// KYO-622 regression for the `run_complete` CRITICAL: a SQL-template
    /// run whose `connection_config` has no `catalog_schemas` key at all
    /// (so `deliberately_empty` is `false` — this is a discovery shortfall,
    /// not a user's deliberate empty selection) and whose
    /// `discover_all_containers` genuinely finds nothing, with zero
    /// errors, is exactly the "untrustworthy zero" `outcome.archive`
    /// (KYO-385/KYO-614) already refuses to let `archive_missing_tables`
    /// act on. Before the fix, `run_complete` was derived from
    /// `errors.is_empty()` alone, which is `true` here; three such
    /// refreshes in a row advanced the liveness GC's `missed_runs` counter
    /// for every live cached container and archived a previously-live
    /// table on the third. Drives the real `index_catalog_sql` entry point
    /// three times (not `reconcile_container_liveness` directly).
    #[tokio::test]
    async fn three_reachable_empty_sql_refreshes_do_not_archive_via_liveness_gc() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };

        sqlx::query("INSERT INTO users (user_id, email) VALUES ('u1', 'u1@test.local')")
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES ('ws1', 'WS', 'u1')",
        )
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds1', 'ws1', 'PG', 'postgres', 'pg')",
        )
        .execute(sq)
        .await
        .expect("insert datasource_config");

        // A previously-cached, still-live table in a container this
        // "reachable but empty" run never enumerates.
        sqlx::query(
            r#"
            INSERT INTO datasource_table_cache
                (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
            VALUES ('ws1', 'ds1', '', 'public', 'old_table', '{}', 0)
            "#,
        )
        .execute(sq)
        .await
        .expect("seed live cache row");

        let embedding = EmbeddingService::new().expect("load embedding model");
        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: "ws1".to_string(),
            datasource_config_id: "ds1".to_string(),
            connection_config: json!({}),
            encryption_key: std::sync::Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
    };
        let credentials = json!({ "user": "x", "password": "y" });

        for i in 0..3 {
            let result = index_catalog_sql(
                &MockAlwaysEmptyIndexer,
                &ctx,
                &db,
                &embedding,
                None,
                Some(&credentials),
                None,
            )
            .await;
            assert_eq!(
                result.tables_indexed, 0,
                "run {i}: this scenario must stay a genuinely empty, error-free refresh"
            );
        }

        let is_archived: i64 = sqlx::query_scalar(
            "SELECT is_archived FROM datasource_table_cache \
             WHERE datasource_config_id = 'ds1' AND dataset_id = 'public' AND table_id = 'old_table'",
        )
        .fetch_one(sq)
        .await
        .expect("read archival state");
        assert_eq!(
            is_archived, 0,
            "three ordinary reachable-but-empty refreshes must not archive a live table \
             via the liveness GC — an un-enumerated container is an unknown, not a \
             confirmed absence"
        );
    }
    /// Both denied and deleted start as cached rows absent from the table
    /// enumeration scope. Only structured source discovery separates them.
    struct LivenessIndexer {
        complete: bool,
        named_failure: bool,
        partial_failure: bool,
        uppercase_healthy: bool,
    }

    #[async_trait]
    impl SQLCatalogIndexer for LivenessIndexer {
        fn container_label(&self) -> &str {
            "catalog"
        }
        fn container_config_key(&self) -> &str {
            "catalog_catalogs"
        }
        async fn create_provider(
            &self,
            _: &Value,
            _: &Value,
            _: kyomi_core::datasource_registry::Deployment,
            _: Option<kyomi_core::ManagedDatasource>,
        ) -> Result<Box<dyn DatasourceProvider>> {
            Ok(Box::new(MockProvider))
        }
        async fn discover_all_containers(
            &self,
            _: &dyn DatasourceProvider,
        ) -> Result<ContainerDiscovery> {
            let healthy = if self.uppercase_healthy { "HEALTHY" } else { "healthy" };
            Ok(ContainerDiscovery {
                containers: if self.named_failure {
                    vec![healthy.into()]
                } else {
                    vec![healthy.into(), "denied".into()]
                },
                failed: if self.named_failure {
                    vec!["denied".into()]
                } else {
                    Vec::new()
                },
                complete: self.complete,
            })
        }
        async fn get_tables_in_container(
            &self,
            _: &dyn DatasourceProvider,
            container: &str,
            _: Option<usize>,
        ) -> Result<Vec<TableEntry>> {
            if container == "denied" {
                return Err(kyomi_core::Error::Internal("opaque failure".into()));
            }
            Ok(vec![TableEntry {
                name: "current".into(),
                table_type: None,
                dataset_override: None,
            }])
        }
        async fn get_tables_in_container_with_partial_failures(
            &self,
            provider: &dyn DatasourceProvider,
            container: &str,
            limit: Option<usize>,
        ) -> Result<(Vec<TableEntry>, Vec<String>)> {
            if container == "denied" && self.partial_failure {
                return Ok((Vec::new(), vec!["opaque partial failure".into()]));
            }
            Ok((
                self.get_tables_in_container(provider, container, limit)
                    .await?,
                Vec::new(),
            ))
        }
        async fn get_table_columns(
            &self,
            _: &dyn DatasourceProvider,
            _: &str,
            _: &str,
        ) -> Result<Vec<ColumnEntry>> {
            Ok(Vec::new())
        }
    }

    async fn assert_sql_liveness(complete: bool, named_failure: bool, partial_failure: bool, case_mismatch: bool) {
        let db = DbPool::connect("sqlite::memory:").await.expect("sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!()
        };
        let mut ctx = seed_partial_failure_fixture(sq, "liveness").await;
        if case_mismatch {
            ctx.connection_config = json!({"catalog_catalogs": ["healthy", "denied"]});
        }
        let healthy_child = if case_mismatch { "HEALTHY.deleted" } else { "healthy.deleted" };
        for dataset in [
            "denied",
            "denied.private",
            "DENIED",
            "DENIED.private",
            "deleted",
            "deleted.private",
            healthy_child,
            "denied_extra.private",
        ] {
            sqlx::query("INSERT INTO datasource_table_cache (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived) VALUES (?, ?, '', ?, 'old', '{}', 0)")
                .bind(&ctx.workspace_id).bind(&ctx.datasource_config_id).bind(dataset)
                .execute(sq).await.expect("seed cached container");
        }
        let embedding = EmbeddingService::new().expect("embedding model");
        let credentials = json!({"user": "x"});
        for run in 0..9 {
            let result = index_catalog_sql(
                &LivenessIndexer {
                    complete,
                    named_failure,
                    partial_failure,
                    uppercase_healthy: case_mismatch,
                },
                &ctx,
                &db,
                &embedding,
                None,
                Some(&credentials),
                None,
            )
            .await;
            assert!(
                result.errors.as_ref().is_some_and(|e| !e.is_empty()),
                "the sibling must persistently fail"
            );
            for dataset in [
                "denied",
                "denied.private",
                "DENIED",
                "DENIED.private",
                "deleted",
                "deleted.private",
                healthy_child,
                "denied_extra.private",
            ] {
                let archived: i64 = sqlx::query_scalar("SELECT is_archived FROM datasource_table_cache WHERE datasource_config_id = ? AND dataset_id = ?")
                    .bind(&ctx.datasource_config_id).bind(dataset).fetch_one(sq).await.expect("read cache");
                let expected = i64::from(
                    complete
                        && (dataset.starts_with("deleted")
                            || dataset == healthy_child
                            || dataset == "denied_extra.private")
                        && run >= 2,
                );
                assert_eq!(archived, expected, "run {run}, dataset {dataset}");
            }
            let live: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM datasource_table_cache WHERE datasource_config_id = ? AND is_archived = 0")
                .bind(&ctx.datasource_config_id).fetch_one(sq).await.expect("live count");
            assert_eq!(live, if complete && run >= 2 { 5 } else { 9 }, "run {run}: exact live catalog size");
        }
    }

    #[tokio::test]
    async fn sql_liveness_reclaims_deleted_while_table_listing_sibling_fails() {
        assert_sql_liveness(true, false, false, false).await;
    }

    #[tokio::test]
    async fn sql_liveness_named_discovery_failure_protects_parent_and_descendants() {
        assert_sql_liveness(true, true, false, false).await;
    }

    #[tokio::test]
    async fn sql_liveness_unknown_discovery_failure_never_advances_deleted_lookalike() {
        assert_sql_liveness(false, true, false, false).await;
    }

    #[tokio::test]
    async fn sql_liveness_partial_parent_listing_never_archives_parent_or_children() {
        assert_sql_liveness(true, false, true, false).await;
    }

    #[tokio::test]
    async fn sql_liveness_case_mismatch_reclaims_deleted_child_after_successful_listing() {
        assert_sql_liveness(true, false, false, true).await;
    }

}
