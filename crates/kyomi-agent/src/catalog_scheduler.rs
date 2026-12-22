// SPDX-License-Identifier: AGPL-3.0-or-later

//! Catalog Refresh Scheduler — background tasks for catalog re-indexing and housekeeping.
//!
//! Ports Python's `CatalogRefreshScheduler` from `catalog_refresh_scheduler.py`.
//!
//! # Architecture
//!
//! Four periodic tasks run as `tokio::spawn` background tasks inside the API server:
//!
//! 1. **Hourly catalog refresh** — Iterates all workspaces and their active datasources,
//!    checks if last refresh was >24h ago, and triggers re-indexing. Uses a Redis
//!    distributed lock (SETNX with TTL) to prevent concurrent runs across replicas.
//!
//! 2. **Daily token cleanup** — Deletes expired refresh tokens and verification tokens.
//!    Also uses a Redis distributed lock.
//!
//! 3. **Daily query history cleanup** — Deletes unstarred queries older than retention period.
//!
//! 4. **Daily public dataset refresh** — Indexes curated BigQuery public datasets
//!    (bigquery-public-data) into a sentinel workspace. Requires a BigQuery datasource
//!    with `auth_mode=service_account` for a GCP token source.
//!
//! # Credential Resolution Priority
//!
//! 1. `indexing_credentials` from connection_config (if valid and non-OAuth)
//! 2. Shared credentials from connection_config
//! 3. Workspace owner's stored credentials
//!
//! # Multi-replica Safety
//!
//! All tasks use Redis SETNX with TTL for distributed locking. Only one replica
//! runs a given task at a time.
//!
//! # Graceful Shutdown
//!
//! Uses a shared `CancellationToken` (same as `WatchScheduler`) for coordinated
//! shutdown on SIGTERM/SIGINT.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use kyomi_auth::catalog::helpers as catalog_helpers;
use kyomi_auth::credential_service::decrypt_connection_config_secrets;
use kyomi_core::{Config, DbPool, KVPool};
use kyomi_embed::LazyEmbedding;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// How often the catalog refresh check runs (1 hour).
const REFRESH_INTERVAL_SECONDS: u64 = 3600;

/// Initial delay before the first refresh run (1 minute).
///
/// Allows the application to fully initialize before starting background work.
const REFRESH_INITIAL_DELAY_SECONDS: u64 = 60;

/// How often the token cleanup runs (24 hours).
const CLEANUP_INTERVAL_SECONDS: u64 = 86400;

/// Initial delay before the first cleanup run (12 hours).
///
/// No rush to clean up expired tokens — they are harmless until cleaned.
const CLEANUP_INITIAL_DELAY_SECONDS: u64 = 43200;

/// How often query history cleanup runs (24 hours).
const QUERY_HISTORY_CLEANUP_INTERVAL_SECONDS: u64 = 86400;

/// Initial delay before the first query history cleanup run (3 hours).
///
/// Stagger with token cleanup (12h) for load distribution.
const QUERY_HISTORY_CLEANUP_INITIAL_DELAY_SECONDS: u64 = 10800;

/// Redis lock key for query history cleanup.
const QUERY_HISTORY_CLEANUP_LOCK_KEY: &str = "query_history_cleanup_lock";

/// Redis lock TTL for query history cleanup (1 hour).
const QUERY_HISTORY_CLEANUP_LOCK_TTL: u64 = 3600;

/// Default retention period in days for query history entries.
const DEFAULT_QUERY_HISTORY_RETENTION_DAYS: i64 = 30;

/// Redis lock key for catalog refresh. Only one replica runs at a time.
const CATALOG_REFRESH_LOCK_KEY: &str = "catalog_refresh_lock";

/// Redis lock TTL (1 hour — matches the check interval).
const CATALOG_REFRESH_LOCK_TTL: u64 = 3600;

/// Redis lock key for token cleanup.
const TOKEN_CLEANUP_LOCK_KEY: &str = "token_cleanup_lock";

/// Redis lock TTL for token cleanup (1 hour).
const TOKEN_CLEANUP_LOCK_TTL: u64 = 3600;

/// How often the public dataset refresh runs (24 hours).
const PUBLIC_DATASET_REFRESH_INTERVAL_SECONDS: u64 = 86400;

/// Initial delay before the first public dataset refresh (5 minutes).
///
/// Stagger after the regular catalog refresh (1 min) so the embedding
/// model is loaded by the time we need it.
const PUBLIC_DATASET_REFRESH_INITIAL_DELAY_SECONDS: u64 = 300;

/// Redis lock key for public dataset refresh.
const PUBLIC_DATASET_REFRESH_LOCK_KEY: &str = "catalog:public_dataset_refresh_lock";

/// Redis lock TTL for public dataset refresh (30 minutes).
const PUBLIC_DATASET_REFRESH_LOCK_TTL: u64 = 1800;

/// Per-datasource refresh threshold in hours.
const REFRESH_HOURS_THRESHOLD: i64 = 24;

// ---------------------------------------------------------------------------
// CatalogRefreshScheduler
// ---------------------------------------------------------------------------

/// Background scheduler for catalog re-indexing and housekeeping.
///
/// Spawns four periodic tasks:
/// 1. Hourly catalog refresh check (iterates workspaces, checks staleness, triggers re-index)
/// 2. Daily token cleanup (expired refresh tokens + verification tokens)
/// 3. Daily query history cleanup (unstarred queries older than retention)
/// 4. Daily public dataset refresh (curated BigQuery public datasets)
///
/// All tasks use Redis distributed locks for multi-replica safety and respect
/// a shared `CancellationToken` for graceful shutdown.
pub struct CatalogRefreshScheduler {
    db: DbPool,
    kv: KVPool,
    encryption_key: std::sync::Arc<[u8; 32]>,
    embedding: LazyEmbedding,
    cancel: CancellationToken,
    /// Threaded explicitly (never sniffed from an env var) so the
    /// per-workspace loops below can apply the KYO-805 billing gate via
    /// `kyomi_core::capability::billing_gate_blocks`, which needs to know
    /// whether this deployment enforces billing at all.
    config: std::sync::Arc<Config>,
}

impl CatalogRefreshScheduler {
    /// Create a new `CatalogRefreshScheduler`.
    pub fn new(
        db: DbPool,
        kv: KVPool,
        encryption_key: std::sync::Arc<[u8; 32]>,
        embedding: LazyEmbedding,
        cancel: CancellationToken,
        config: std::sync::Arc<Config>,
    ) -> Self {
        Self {
            db,
            kv,
            encryption_key,
            embedding,
            cancel,
            config,
        }
    }

    /// Start all background tasks.
    ///
    /// Returns `JoinHandle`s for all tasks. The tasks run until the cancel
    /// token is triggered.
    #[allow(clippy::type_complexity)]
    pub fn start(self: Arc<Self>) -> (JoinHandle<()>, JoinHandle<()>, JoinHandle<()>, JoinHandle<()>) {
        let refresh_handle = {
            let this = self.clone();
            tokio::spawn(async move {
                this.refresh_loop().await;
            })
        };

        let cleanup_handle = {
            let this = self.clone();
            tokio::spawn(async move {
                this.cleanup_loop().await;
            })
        };

        let query_history_cleanup_handle = {
            let this = self.clone();
            tokio::spawn(async move {
                this.query_history_cleanup_loop().await;
            })
        };

        let public_dataset_handle = {
            let this = self.clone();
            tokio::spawn(async move {
                this.public_dataset_refresh_loop().await;
            })
        };

        (refresh_handle, cleanup_handle, query_history_cleanup_handle, public_dataset_handle)
    }

    // -----------------------------------------------------------------------
    // Catalog refresh loop
    // -----------------------------------------------------------------------

    /// Hourly catalog refresh loop.
    ///
    /// After an initial delay, runs every hour until cancelled. Each iteration
    /// acquires a Redis lock, iterates all workspaces and their datasources,
    /// and triggers re-indexing for stale datasources (>24h since last refresh).
    async fn refresh_loop(self: &Arc<Self>) {
        // Initial delay — allow app to fully initialize
        tokio::select! {
            _ = self.cancel.cancelled() => {
                info!("Catalog refresh scheduler cancelled during initial delay");
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(REFRESH_INITIAL_DELAY_SECONDS)) => {}
        }

        info!("Catalog refresh scheduler started (hourly checks)");

        loop {
            // Try to acquire distributed lock
            if try_acquire_lock(&self.kv, CATALOG_REFRESH_LOCK_KEY, CATALOG_REFRESH_LOCK_TTL)
                .await
            {
                info!("Starting hourly catalog refresh check");

                self.refresh_all_workspaces().await;

                // Release the lock after completion
                release_lock(&self.kv, CATALOG_REFRESH_LOCK_KEY).await;
            } else {
                debug!("Catalog refresh lock held by another replica, skipping");
            }

            // Wait for the next interval, or cancel
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Catalog refresh scheduler received cancel signal");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(REFRESH_INTERVAL_SECONDS)) => {
                    // Normal timeout — continue polling
                }
            }
        }

        info!("Catalog refresh scheduler exited");
    }

    /// Whether `workspace_id`'s billing gate blocks scheduled background
    /// work (KYO-805) — used by `refresh_all_workspaces` (hourly catalog
    /// re-indexing).
    ///
    /// A thin wrapper around `kyomi_auth::billing_gate::check_workspace_billing_gate`
    /// — the single "load workspace, apply the gate, fail closed"
    /// implementation also used by the WS sync handlers
    /// (`apps/server/src/routes/websocket.rs`) and the watch scheduler
    /// (`kyomi_agent::scheduler::due_watches_to_execute`), extracted (KYO-805
    /// follow-up) so none of the three can drift from each other. Its own
    /// unit tests (fail-closed on a missing workspace, on a DB/decode error,
    /// etc.) live alongside it in `kyomi-auth`; the tests here only need to
    /// prove this method forwards `self.config.self_hosted` correctly and
    /// interprets the result via `blocks()`.
    async fn workspace_billing_gate_blocks(&self, workspace_id: &str) -> bool {
        kyomi_auth::billing_gate::check_workspace_billing_gate(
            &self.db,
            workspace_id,
            self.config.self_hosted,
            Utc::now(),
        )
        .await
        .blocks()
    }

    /// Refresh catalog for all eligible datasources across all workspaces.
    ///
    /// For each workspace:
    /// 1. Query all active datasources
    /// 2. For each datasource: check if last refresh was >24h ago
    /// 3. If stale: trigger re-indexing via `CatalogIndexingService::index_datasource`
    async fn refresh_all_workspaces(&self) {
        // Get all workspaces
        #[derive(sqlx::FromRow)]
        struct WsRow { workspace_id: String }

        let workspaces = match kyomi_core::db_fetch_all!(
            self.db, WsRow,
            "SELECT workspace_id FROM workspaces"
        ) {
            Ok(ws) => ws,
            Err(e) => {
                warn!(error = %e, "Failed to list workspaces for catalog refresh");
                return;
            }
        };

        // Count total active datasources across all workspaces for the start log.
        #[derive(sqlx::FromRow)]
        struct CountRow { count: i64 }
        let is_pg = self.db.is_postgres();
        let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
        let count_sql = format!(
            "SELECT COUNT(*) AS count FROM datasource_configs WHERE active = {bool_true}"
        );
        let total_datasources = kyomi_core::db_fetch_one!(self.db, CountRow, sqlx::AssertSqlSafe(count_sql))
            .map(|r| r.count)
            .unwrap_or(0);

        info!(
            workspace_count = workspaces.len(),
            total_datasources,
            "Starting catalog refresh across all workspaces"
        );

        let mut refreshed_count = 0usize;
        let mut skipped_count = 0usize;
        let mut failed_count = 0usize;

        for ws_row in &workspaces {
            let workspace_id = &ws_row.workspace_id;

            if self.workspace_billing_gate_blocks(workspace_id).await {
                debug!(workspace_id, "Skipping catalog refresh — workspace billing is lapsed");
                continue;
            }

            // Get all active datasources for this workspace
            #[derive(sqlx::FromRow)]
            struct DsRow {
                id: String,
                datasource_type: String,
                connection_config: Value,
                name: String,
            }

            let is_pg = self.db.is_postgres();
            let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
            let ds_sql = format!(
                "SELECT id, datasource_type, connection_config, name \
                 FROM datasource_configs \
                 WHERE workspace_id = $1 AND active = {bool_true}"
            );
            let datasources = match kyomi_core::db_fetch_all!(
                self.db, DsRow,
                sqlx::AssertSqlSafe(ds_sql),
                workspace_id
            ) {
                Ok(ds) => ds,
                Err(e) => {
                    warn!(
                        workspace_id,
                        error = %e,
                        "Failed to list datasources for workspace"
                    );
                    continue;
                }
            };

            if datasources.is_empty() {
                debug!(workspace_id, "No active datasources, skipping");
                continue;
            }

            // Get workspace owner's email (needed for credential lookup)
            let owner_email =
                catalog_helpers::get_workspace_owner_email(&self.db, workspace_id).await;

            for ds_row in &datasources {
                let ds_id = &ds_row.id;
                let ds_type = &ds_row.datasource_type;
                let ds_name = &ds_row.name;
                let connection_config = &ds_row.connection_config;

                match self
                    .refresh_datasource(
                        workspace_id,
                        ds_id,
                        ds_type,
                        ds_name,
                        connection_config,
                        owner_email.as_deref(),
                    )
                    .await
                {
                    RefreshResult::Refreshed => refreshed_count += 1,
                    RefreshResult::Skipped => skipped_count += 1,
                    RefreshResult::Failed => failed_count += 1,
                }
            }
        }

        info!(
            refreshed = refreshed_count,
            skipped = skipped_count,
            failed = failed_count,
            "Hourly catalog refresh check completed"
        );
    }

    /// Refresh a single datasource's catalog.
    ///
    /// Checks rate limiting, resolves credentials, and triggers re-indexing.
    async fn refresh_datasource(
        &self,
        workspace_id: &str,
        datasource_config_id: &str,
        datasource_type: &str,
        datasource_name: &str,
        connection_config: &Value,
        owner_email: Option<&str>,
    ) -> RefreshResult {
        // Check if datasource can be refreshed (24hr threshold)
        if !catalog_helpers::can_refresh_now(&self.db, datasource_config_id, REFRESH_HOURS_THRESHOLD)
            .await
        {
            info!(
                workspace_id,
                datasource = datasource_name,
                "Skipping datasource: rate limited or refreshed within threshold"
            );
            return RefreshResult::Skipped;
        }

        // Decrypt connection_config secrets before reading indexing_credentials.
        // The DB stores them as encrypted strings; get_indexing_credentials needs
        // the decrypted JSON object to work correctly.
        //
        // A decrypt failure here (wrong/rotated encryption key) is reported as
        // a failed refresh for THIS datasource only — it must not abort the
        // hourly refresh loop for every other datasource (KYO-221).
        let decrypted_config =
            match decrypt_connection_config_secrets(connection_config, &self.encryption_key) {
                Ok(config) => config,
                Err(e) => {
                    warn!(
                        workspace_id,
                        datasource = datasource_name,
                        error = %e,
                        "Skipping datasource refresh: credential could not be decrypted"
                    );
                    return RefreshResult::Failed;
                }
            };

        // Get indexing credentials
        let (_user_email, indexing_creds) = get_indexing_credentials(&decrypted_config);

        // Determine effective email for credential lookup
        let effective_email = owner_email.unwrap_or("");

        // Credential availability is decided inside indexing (provider
        // creation), where Connect datasources need none. Gating here would
        // silently skip them and freeze `last_catalog_refresh` (KYO-967).

        // Log which credential path will be used for this datasource refresh.
        let credential_path = if indexing_creds.is_some() {
            "indexing_credentials"
        } else if !effective_email.is_empty() {
            "owner_email"
        } else {
            "shared"
        };
        info!(
            workspace_id,
            datasource = datasource_name,
            datasource_type,
            credential_path,
            "Starting scheduled catalog refresh"
        );

        // Wait for the embedding service to be ready
        let embedding = match self.embedding.wait_ready().await {
            Ok(e) => e,
            Err(e) => {
                warn!(
                    workspace_id,
                    datasource = datasource_name,
                    error = %e,
                    "Embedding service not ready, skipping catalog refresh"
                );
                return RefreshResult::Skipped;
            }
        };

        let result = crate::catalog::indexing_service::CatalogIndexingService::index_datasource(
            crate::catalog::indexing_service::IndexDatasourceParams {
                db: &self.db,
                encryption_key: self.encryption_key.clone(),
                config: self.config.clone(),
                embedding,
                workspace_id,
                datasource_config_id,
                user_email: Some(effective_email),
                credentials: indexing_creds.as_ref(),
                max_tables_per_dataset: None,
                deployment: kyomi_core::datasource_registry::Deployment::from_config(&self.config),
                force: false,
            },
        )
        .await;

        match result.status.as_str() {
            "completed" => {
                info!(
                    workspace_id,
                    datasource = datasource_name,
                    datasource_type,
                    tables_indexed = result.tables_indexed,
                    tables_archived = result.tables_archived,
                    "Catalog refresh completed"
                );
            }
            "skipped" => {
                warn!(
                    workspace_id,
                    datasource = datasource_name,
                    datasource_type,
                    errors = ?result.errors,
                    "Catalog refresh skipped"
                );
                return RefreshResult::Skipped;
            }
            "error" => {
                warn!(
                    workspace_id,
                    datasource = datasource_name,
                    datasource_type,
                    errors = ?result.errors,
                    "Catalog refresh failed"
                );
                return RefreshResult::Failed;
            }
            other => {
                warn!(
                    workspace_id,
                    datasource = datasource_name,
                    status = other,
                    "Unexpected catalog refresh status"
                );
            }
        }

        RefreshResult::Refreshed
    }

    // -----------------------------------------------------------------------
    // BigQuery public dataset refresh loop
    // -----------------------------------------------------------------------

    /// Daily public dataset refresh loop.
    ///
    /// After an initial delay (5 minutes), runs every 24 hours until cancelled.
    /// Indexes curated BigQuery public datasets (bigquery-public-data) into
    /// a sentinel workspace (`public-data-workspace`) so they appear in search
    /// results and catalog trees for workspaces that have `include_public_datasets` enabled.
    ///
    /// Requires at least one BigQuery datasource with `auth_mode = "service_account"`
    /// for a GCP token source. If none exists, the loop skips gracefully.
    async fn public_dataset_refresh_loop(self: &Arc<Self>) {
        // Initial delay — allow regular catalog refresh to start first
        tokio::select! {
            _ = self.cancel.cancelled() => {
                info!("Public dataset refresh scheduler cancelled during initial delay");
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(PUBLIC_DATASET_REFRESH_INITIAL_DELAY_SECONDS)) => {}
        }

        info!("Public dataset refresh scheduler started (daily)");

        loop {
            if try_acquire_lock(
                &self.kv,
                PUBLIC_DATASET_REFRESH_LOCK_KEY,
                PUBLIC_DATASET_REFRESH_LOCK_TTL,
            )
            .await
            {
                self.refresh_public_datasets().await;

                release_lock(&self.kv, PUBLIC_DATASET_REFRESH_LOCK_KEY).await;
            } else {
                debug!("Public dataset refresh lock held by another replica, skipping");
            }

            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Public dataset refresh scheduler received cancel signal");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(PUBLIC_DATASET_REFRESH_INTERVAL_SECONDS)) => {}
            }
        }

        info!("Public dataset refresh scheduler exited");
    }

    /// Refresh BigQuery public datasets if stale.
    ///
    /// 1. Check if public datasets need refreshing (24h threshold)
    /// 2. Find a BigQuery datasource with service account credentials for token
    /// 3. Build a service account token source (a token for each request)
    /// 4. Run the public dataset indexer
    /// 5. Populate the knowledge graph for the public workspace
    async fn refresh_public_datasets(&self) {
        use kyomi_auth::catalog::indexers::bigquery_public::BigQueryPublicIndexer;

        // Check if we need to refresh
        if !BigQueryPublicIndexer::needs_refresh(&self.db, REFRESH_HOURS_THRESHOLD).await {
            debug!("Public datasets recently refreshed, skipping");
            return;
        }

        info!("Public datasets are stale, starting refresh");

        // Find a BigQuery datasource with service account auth for a GCP token source.
        // Public datasets are publicly readable — any valid GCP token works.
        let token_source = match self.resolve_service_account_token_source().await {
            Some(source) => source,
            None => {
                info!(
                    "No BigQuery service account datasource found — \
                     skipping public dataset indexing. Configure a BigQuery \
                     datasource with auth_mode=service_account to enable."
                );
                return;
            }
        };

        // Wait for the embedding model
        let embedding = match self.embedding.wait_ready().await {
            Ok(e) => e,
            Err(e) => {
                warn!(error = %e, "Embedding service not ready, skipping public dataset refresh");
                return;
            }
        };

        // Run the indexer
        let result = BigQueryPublicIndexer::index_public_datasets(
            &self.db,
            embedding,
            &token_source,
            None, // max_tables_per_dataset — use default
        )
        .await;

        match result.status.as_str() {
            "completed" => {
                info!(
                    tables_indexed = result.tables_indexed,
                    tables_archived = result.tables_archived,
                    "Public dataset indexing completed"
                );
            }
            "skipped" => {
                debug!(errors = ?result.errors, "Public dataset indexing skipped");
                return;
            }
            "error" => {
                warn!(errors = ?result.errors, "Public dataset indexing failed");
                return;
            }
            _ => {}
        }

        // Public dataset indexing doesn't go through `index_datasource`, so
        // populate embeddings explicitly for this path.
        if result.tables_indexed > 0 {
            let ws_id = kyomi_auth::catalog::indexers::bigquery_public::PUBLIC_DATA_WORKSPACE_ID;
            match kyomi_knowledge::populate::populate_table_embeddings(
                &self.db,
                embedding,
                ws_id,
                "bigquery-public-indexer",
            )
            .await
            {
                Ok(table_count) => {
                    match kyomi_knowledge::populate::populate_column_embeddings(
                        &self.db,
                        embedding,
                        ws_id,
                        "bigquery-public-indexer",
                    )
                    .await
                    {
                        Ok(outcome) => {
                            info!(
                                tables = table_count,
                                columns_embedded = outcome.embedded,
                                columns_skipped = outcome.skipped,
                                "Public dataset embeddings populated"
                            );
                            // A non-zero skip means this run did NOT fully
                            // succeed even though it returned `Ok` -- see
                            // `ColumnEmbeddingOutcome::failure_message`
                            // (KYO-658). This path has no `CatalogIndexResult`
                            // of its own to fold the failure into, so a loud
                            // log is the only channel available.
                            if let Some(message) = outcome.failure_message() {
                                error!(%message, "Public dataset column embedding population did not fully succeed");
                            }
                        }
                        Err(e) => {
                            error!(error = %e, "Public dataset column embedding population failed");
                        }
                    }
                }
                Err(e) => {
                    error!(error = %e, "Public dataset table embedding population failed");
                }
            }
        }
    }

    /// Find a BigQuery datasource with service account auth and build a token source from it.
    ///
    /// Scans all active BigQuery datasources across all workspaces for one with
    /// `auth_mode = "service_account"` and `service_account_json` in its connection_config.
    async fn resolve_service_account_token_source(
        &self,
    ) -> Option<crate::catalog::indexers::bigquery::GoogleTokenSource> {
        // Query for any BigQuery datasource with service_account auth
        #[derive(sqlx::FromRow)]
        struct ConfigRow { connection_config: Value }

        let is_pg = self.db.is_postgres();
        let bool_true = kyomi_core::sql_compat::bool_true(is_pg);
        let auth_mode = kyomi_core::sql_compat::json_extract_text(is_pg, "connection_config", "auth_mode");
        let sa_json = kyomi_core::sql_compat::json_extract_text(is_pg, "connection_config", "service_account_json");
        let sa_sql = format!(
            "SELECT connection_config \
             FROM datasource_configs \
             WHERE datasource_type = 'bigquery' \
               AND active = {bool_true} \
               AND {auth_mode} = 'service_account' \
               AND {sa_json} IS NOT NULL \
             LIMIT 1"
        );
        let row = kyomi_core::db_fetch_optional!(
            self.db, ConfigRow,
            sqlx::AssertSqlSafe(sa_sql)
        )
        .ok()
        .flatten();

        let row = row?;

        // `row.connection_config` came straight off the SELECT above and may
        // hold an encrypted `service_account_json` (COMMON_SENSITIVE,
        // KYO-786) — the token source needs the plaintext key file.
        let decrypted_connection_config =
            match decrypt_connection_config_secrets(&row.connection_config, &self.encryption_key) {
                Ok(config) => config,
                Err(e) => {
                    warn!(error = %e, "Failed to decrypt connection_config for the service account token source");
                    return None;
                }
            };

        match crate::catalog::indexers::bigquery::GoogleTokenSource::service_account(
            &decrypted_connection_config,
            kyomi_core::datasource_registry::Deployment::from_config(&self.config),
        ) {
            Ok(source) => Some(source),
            Err(e) => {
                warn!(error = %e, "Failed to build the service account token source for public dataset indexing");
                None
            }
        }
    }

    // -----------------------------------------------------------------------
    // Query history cleanup loop
    // -----------------------------------------------------------------------

    /// Daily query history cleanup loop.
    ///
    /// After an initial delay (3 hours), runs every 24 hours until cancelled.
    /// Each iteration acquires a Redis lock, then for each user:
    /// - Reads `extra_metadata->'query_history_retention_days'` (default 30)
    /// - Deletes unstarred queries older than the retention period
    /// - Starred queries (`is_saved = true`) are never deleted
    ///
    /// Matches Python's `QueryHistoryCleanupScheduler._cleanup_query_history`.
    async fn query_history_cleanup_loop(self: &Arc<Self>) {
        // Initial delay — stagger with existing tasks
        tokio::select! {
            _ = self.cancel.cancelled() => {
                info!("Query history cleanup scheduler cancelled during initial delay");
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(QUERY_HISTORY_CLEANUP_INITIAL_DELAY_SECONDS)) => {}
        }

        info!("Query history cleanup scheduler started (daily)");

        loop {
            if try_acquire_lock(
                &self.kv,
                QUERY_HISTORY_CLEANUP_LOCK_KEY,
                QUERY_HISTORY_CLEANUP_LOCK_TTL,
            )
            .await
            {
                info!("Starting daily query history cleanup");

                cleanup_query_history(&self.db).await;

                release_lock(&self.kv, QUERY_HISTORY_CLEANUP_LOCK_KEY).await;
            } else {
                debug!("Query history cleanup lock held by another replica, skipping");
            }

            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Query history cleanup scheduler received cancel signal");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(QUERY_HISTORY_CLEANUP_INTERVAL_SECONDS)) => {}
            }
        }

        info!("Query history cleanup scheduler exited");
    }

    // -----------------------------------------------------------------------
    // Token cleanup loop
    // -----------------------------------------------------------------------

    /// Daily token cleanup loop.
    ///
    /// After an initial delay (12 hours), runs every 24 hours until cancelled.
    /// Each iteration acquires a Redis lock and deletes expired tokens.
    async fn cleanup_loop(self: &Arc<Self>) {
        // Initial delay — no rush to clean up expired tokens
        tokio::select! {
            _ = self.cancel.cancelled() => {
                info!("Token cleanup scheduler cancelled during initial delay");
                return;
            }
            _ = tokio::time::sleep(Duration::from_secs(CLEANUP_INITIAL_DELAY_SECONDS)) => {}
        }

        info!("Token cleanup scheduler started (daily)");

        loop {
            // Try to acquire distributed lock
            if try_acquire_lock(&self.kv, TOKEN_CLEANUP_LOCK_KEY, TOKEN_CLEANUP_LOCK_TTL).await {
                info!("Starting daily token cleanup");

                cleanup_expired_tokens(&self.db).await;

                release_lock(&self.kv, TOKEN_CLEANUP_LOCK_KEY).await;
            } else {
                debug!("Token cleanup lock held by another replica, skipping");
            }

            // Wait for the next interval, or cancel
            tokio::select! {
                _ = self.cancel.cancelled() => {
                    info!("Token cleanup scheduler received cancel signal");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(CLEANUP_INTERVAL_SECONDS)) => {
                    // Normal timeout — continue
                }
            }
        }

        info!("Token cleanup scheduler exited");
    }
}

// ---------------------------------------------------------------------------
// Refresh result
// ---------------------------------------------------------------------------

/// Outcome of a single datasource refresh attempt.
enum RefreshResult {
    /// Successfully refreshed.
    Refreshed,
    /// Skipped (rate limited, no credentials, etc.).
    Skipped,
    /// Failed (error during refresh).
    Failed,
}

// ---------------------------------------------------------------------------
// Redis distributed locking
// ---------------------------------------------------------------------------

/// Try to acquire a distributed lock using the KV store.
///
/// Uses a simple SET-if-absent pattern. In single-instance mode (in-memory KV),
/// this still provides mutual exclusion within the process. In multi-replica mode
/// (Redis-backed KV), it provides cross-replica locking.
///
/// Returns `true` if the lock was acquired, `false` if already held.
async fn try_acquire_lock(kv: &KVPool, key: &str, ttl_seconds: u64) -> bool {
    // Check if the key already exists (approximates SET NX behavior).
    // In single-instance mode this is sufficient; in multi-replica mode
    // there's a small race window, but the catalog scheduler tolerates
    // occasional duplicate runs (operations are idempotent).
    match kv.get(key).await {
        Ok(Some(_)) => false, // lock already held
        Ok(None) => {
            // Try to set the lock
            kv.set(key, "1", Some(ttl_seconds)).await.is_ok()
        }
        Err(_) => false, // on error, don't acquire
    }
}

/// Release a distributed lock.
async fn release_lock(kv: &KVPool, key: &str) {
    let _ = kv.del(key).await;
}

// ---------------------------------------------------------------------------
// Credential resolution
// ---------------------------------------------------------------------------

/// Get indexing credentials from the datasource's connection_config.
///
/// Checks for dedicated `indexing_credentials` in the connection_config.
/// Rejects OAuth credentials (cannot refresh tokens in background jobs).
///
/// Returns `(user_email, credentials)` where credentials are `None` if
/// the indexer should use the workspace owner's credentials.
fn get_indexing_credentials(connection_config: &Value) -> (Option<String>, Option<Value>) {
    let indexing_creds = connection_config.get("indexing_credentials");

    let Some(creds) = indexing_creds else {
        return (None, None);
    };

    if !creds.is_object() {
        return (None, None);
    }

    let cred_type = creds
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if cred_type.is_empty() {
        warn!("indexing_credentials missing 'type' field, falling back to owner credentials");
        return (None, None);
    }

    // Reject OAuth — no automated token refresh for background jobs
    let auth_type = creds
        .get("auth_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    if cred_type == "oauth" || auth_type == "oauth" {
        warn!(
            "OAuth indexing credentials not supported for background jobs, \
             falling back to owner credentials"
        );
        return (None, None);
    }

    debug!(cred_type, "Using dedicated indexing credentials");

    (None, Some(creds.clone()))
}

// ---------------------------------------------------------------------------
// Token cleanup
// ---------------------------------------------------------------------------

/// Clean up expired tokens from the database.
///
/// Removes:
/// - Expired refresh tokens (sessions)
/// - Replaced refresh tokens past the grace period (1 hour buffer)
/// - Revoked refresh tokens older than 30 days
/// - Expired verification tokens
/// - Expired MCP sign-ins, including ones whose code exchange never finished
async fn cleanup_expired_tokens(db: &DbPool) {
    let now = Utc::now();

    // Clean up expired refresh tokens (sessions)
    match kyomi_core::db_execute!(
        db,
        "DELETE FROM refresh_tokens WHERE expires_at < $1",
        now
    ) {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                info!(count, "Cleaned up expired sessions");
            } else {
                debug!("No expired sessions to clean up");
            }
        }
        Err(e) => {
            warn!(error = %e, "Failed to clean up expired sessions");
        }
    }

    // Clean up replaced tokens past the grace period (1 hour buffer, well past 30s grace)
    let one_hour_ago = now - chrono::Duration::hours(1);
    match kyomi_core::db_execute!(
        db,
        "DELETE FROM refresh_tokens WHERE replaced_at IS NOT NULL AND replaced_at < $1",
        one_hour_ago
    ) {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                info!(count, "Cleaned up replaced refresh tokens past grace period");
            }
        }
        Err(e) => {
            warn!(error = %e, "Failed to clean up replaced refresh tokens");
        }
    }

    // Clean up revoked tokens older than 30 days
    let thirty_days_ago = now - chrono::Duration::days(30);
    let is_pg = db.is_postgres();
    let bool_false = kyomi_core::sql_compat::bool_false(is_pg);
    let revoked_sql = format!(
        "DELETE FROM refresh_tokens WHERE is_active = {bool_false} AND revoked_at IS NOT NULL AND revoked_at < $1"
    );
    match kyomi_core::db_execute!(
        db,
        sqlx::AssertSqlSafe(revoked_sql),
        thirty_days_ago
    ) {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                info!(count, "Cleaned up revoked refresh tokens older than 30 days");
            }
        }
        Err(e) => {
            warn!(error = %e, "Failed to clean up revoked refresh tokens");
        }
    }

    match kyomi_auth::mcp_connection_service::delete_expired_sign_ins(db).await {
        Ok(count) if count > 0 => info!(count, "Cleaned up expired MCP sign-ins"),
        Ok(_) => {}
        Err(e) => warn!(error = %e, "Failed to clean up expired MCP sign-ins"),
    }

    // Clean up expired verification tokens
    match kyomi_core::db_execute!(
        db,
        "DELETE FROM verification_tokens WHERE expires_at < $1",
        now
    ) {
        Ok(result) => {
            let count = result.rows_affected();
            if count > 0 {
                info!(count, "Cleaned up expired verification tokens");
            }
        }
        Err(e) => {
            let err_msg = e.to_string();
            if err_msg.contains("does not exist") || err_msg.contains("no such table") {
                debug!(
                    error = %e,
                    "verification_tokens table does not exist, skipping cleanup"
                );
            } else {
                warn!(error = %e, "Failed to clean up expired verification tokens");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Query history cleanup
// ---------------------------------------------------------------------------

/// Clean up old query history entries for all users.
///
/// For each user:
/// - Gets their `query_history_retention_days` preference from `extra_metadata` (default 30)
/// - Deletes unstarred queries (`is_saved = false`) older than the retention period
/// - Never deletes starred/saved queries
///
/// Matches Python's `QueryHistoryCleanupScheduler._cleanup_query_history`.
async fn cleanup_query_history(db: &DbPool) {
    // Get all users with their extra_metadata
    #[derive(sqlx::FromRow)]
    struct UserRow {
        user_id: String,
        extra_metadata: Option<Value>,
    }

    let users = match kyomi_core::db_fetch_all!(
        db, UserRow,
        "SELECT user_id, extra_metadata FROM users"
    ) {
        Ok(u) => u,
        Err(e) => {
            warn!(error = %e, "Failed to list users for query history cleanup");
            return;
        }
    };

    let mut total_deleted: u64 = 0;
    let mut users_processed: u64 = 0;
    let mut users_skipped: u64 = 0;

    for user_row in &users {
        let user_id = &user_row.user_id;

        // Get user's retention preference (default 30 days)
        let retention_days = user_row
            .extra_metadata
            .as_ref()
            .and_then(|m| m.get("query_history_retention_days"))
            .and_then(|v| v.as_i64())
            .unwrap_or(DEFAULT_QUERY_HISTORY_RETENTION_DAYS);

        // Calculate cutoff date
        let cutoff = Utc::now() - chrono::Duration::days(retention_days);

        // Delete unstarred queries older than cutoff
        let is_pg = db.is_postgres();
        let bool_false = kyomi_core::sql_compat::bool_false(is_pg);
        let del_sql = format!(
            "DELETE FROM sql_query_history \
             WHERE user_id = $1 AND is_saved = {bool_false} AND executed_at < $2"
        );
        match kyomi_core::db_execute!(
            db,
            sqlx::AssertSqlSafe(del_sql),
            user_id,
            cutoff
        ) {
            Ok(result) => {
                let count = result.rows_affected();
                if count > 0 {
                    total_deleted += count;
                    users_processed += 1;
                    debug!(
                        user_id,
                        deleted = count,
                        retention_days,
                        "Deleted old query history entries"
                    );
                } else {
                    users_skipped += 1;
                }
            }
            Err(e) => {
                error!(
                    user_id,
                    error = %e,
                    "Failed to clean query history for user"
                );
            }
        }
    }

    info!(
        total_deleted,
        users_processed,
        users_skipped,
        "Query history cleanup completed"
    );
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Shared constructor for scheduler tests that do not need custom config.
    fn test_scheduler(
        db: DbPool,
        self_hosted: bool,
        cancel: CancellationToken,
    ) -> Arc<CatalogRefreshScheduler> {
        let mut config = kyomi_core::Config::test_config();
        config.self_hosted = self_hosted;
        Arc::new(CatalogRefreshScheduler::new(
            db,
            kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
            std::sync::Arc::new([0u8; 32]),
            LazyEmbedding::new(),
            cancel,
            std::sync::Arc::new(config),
        ))
    }

    #[tokio::test]
    async fn daily_cleanup_removes_expired_mcp_sign_ins() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        kyomi_core::db_execute!(
            db,
            "INSERT INTO mcp_connections (connection_id, workspace_id, name, slug, endpoint, auth_kind, credential_mode) VALUES ('mcp-1', 'ws-1', 'M', 'm', 'https://mcp.example.com/mcp', 'oauth', 'shared')"
        )
        .unwrap();
        for (state, expires_at) in [
            ("expired", Utc::now().timestamp() - 1),
            ("live", Utc::now().timestamp() + 600),
        ] {
            kyomi_core::db_execute!(
                db,
                "INSERT INTO mcp_auth_transactions (state_hash, connection_id, user_id, endpoint, issuer, resource, redirect_uri, encrypted_payload, expires_at) VALUES ($1, 'mcp-1', 'user-a', 'e', 'i', 'r', 'u', 'p', $2)",
                state,
                expires_at
            )
            .unwrap();
        }

        cleanup_expired_tokens(&db).await;

        let left = kyomi_core::db_fetch_all!(
            db,
            (String,),
            "SELECT state_hash FROM mcp_auth_transactions"
        )
        .unwrap();
        assert_eq!(left, vec![("live".to_string(),)]);
    }

    #[test]
    fn refresh_interval_is_1_hour() {
        assert_eq!(REFRESH_INTERVAL_SECONDS, 3600);
    }

    #[test]
    fn refresh_initial_delay_is_1_minute() {
        assert_eq!(REFRESH_INITIAL_DELAY_SECONDS, 60);
    }

    #[test]
    fn cleanup_interval_is_24_hours() {
        assert_eq!(CLEANUP_INTERVAL_SECONDS, 86400);
    }

    #[test]
    fn cleanup_initial_delay_is_12_hours() {
        assert_eq!(CLEANUP_INITIAL_DELAY_SECONDS, 43200);
    }

    #[test]
    fn lock_key_constants_are_stable() {
        assert_eq!(CATALOG_REFRESH_LOCK_KEY, "catalog_refresh_lock");
        assert_eq!(TOKEN_CLEANUP_LOCK_KEY, "token_cleanup_lock");
        assert_eq!(QUERY_HISTORY_CLEANUP_LOCK_KEY, "query_history_cleanup_lock");
        assert_eq!(
            PUBLIC_DATASET_REFRESH_LOCK_KEY,
            "catalog:public_dataset_refresh_lock"
        );
    }

    #[test]
    fn lock_ttls_match_check_intervals() {
        assert_eq!(CATALOG_REFRESH_LOCK_TTL, REFRESH_INTERVAL_SECONDS);
        assert_eq!(TOKEN_CLEANUP_LOCK_TTL, REFRESH_INTERVAL_SECONDS);
    }

    #[test]
    fn public_dataset_refresh_interval_is_24_hours() {
        assert_eq!(PUBLIC_DATASET_REFRESH_INTERVAL_SECONDS, 86400);
    }

    #[test]
    fn public_dataset_refresh_initial_delay_is_5_minutes() {
        assert_eq!(PUBLIC_DATASET_REFRESH_INITIAL_DELAY_SECONDS, 300);
    }

    #[test]
    fn public_dataset_refresh_initial_delay_is_less_than_interval() {
        const {
            assert!(PUBLIC_DATASET_REFRESH_INITIAL_DELAY_SECONDS < PUBLIC_DATASET_REFRESH_INTERVAL_SECONDS);
        }
    }

    #[test]
    fn refresh_threshold_is_24_hours() {
        assert_eq!(REFRESH_HOURS_THRESHOLD, 24);
    }

    #[test]
    fn get_indexing_credentials_returns_none_for_empty_config() {
        let config = serde_json::json!({});
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_rejects_oauth() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "oauth",
                "access_token": "test"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_rejects_oauth_auth_type() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "bigquery",
                "auth_type": "oauth",
                "access_token": "test"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_accepts_service_account() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "service_account",
                "project_id": "my-project",
                "client_email": "sa@project.iam.gserviceaccount.com"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_some());
        let creds = creds.expect("should have credentials");
        assert_eq!(creds["type"], "service_account");
    }

    #[test]
    fn get_indexing_credentials_rejects_missing_type() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "access_token": "test"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_rejects_non_object() {
        let config = serde_json::json!({
            "indexing_credentials": "not_an_object"
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    // -- Additional get_indexing_credentials edge cases --

    #[test]
    fn get_indexing_credentials_rejects_null() {
        let config = serde_json::json!({
            "indexing_credentials": null
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_rejects_array() {
        let config = serde_json::json!({
            "indexing_credentials": [1, 2, 3]
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_rejects_empty_type() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "",
                "project_id": "my-project"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_none());
    }

    #[test]
    fn get_indexing_credentials_accepts_postgres_type() {
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "postgres",
                "host": "localhost",
                "port": 5432,
                "database": "mydb",
                "user": "admin",
                "password": "secret"
            }
        });
        let (email, creds) = get_indexing_credentials(&config);
        assert!(email.is_none());
        assert!(creds.is_some());
        let creds = creds.unwrap();
        assert_eq!(creds["type"], "postgres");
        assert_eq!(creds["host"], "localhost");
    }

    #[test]
    fn get_indexing_credentials_rejects_oauth_via_auth_type_only() {
        // Even if type is "bigquery", if auth_type is "oauth", reject it
        let config = serde_json::json!({
            "indexing_credentials": {
                "type": "bigquery",
                "auth_type": "oauth"
            }
        });
        let (_, creds) = get_indexing_credentials(&config);
        assert!(creds.is_none());
    }

    // -- Scheduler-level encrypt-decrypt-resolution round-trip --

    #[test]
    fn indexing_credentials_survive_encrypt_decrypt_round_trip() {
        use kyomi_auth::credential_service::{
            decrypt_connection_config_secrets, finalize_connection_config_secrets,
        };

        let key = [42u8; 32];

        // 1. Plaintext config — what the frontend sends on save
        let mut config = serde_json::json!({
            "host": "redshift.example.com",
            "port": "5439",
            "database": "mydb",
            "indexing_credentials": {
                "type": "password",
                "username": "index_user",
                "password": "s3cret!"
            }
        });

        // 2. Encrypt on write (simulate what finalize_connection_config_secrets does)
        finalize_connection_config_secrets(&mut config, None, "redshift", &key)
            .expect("finalize should succeed");

        // After encryption, indexing_credentials should be an encrypted string, not an object
        assert!(
            config["indexing_credentials"].is_string(),
            "after finalize, indexing_credentials must be an encrypted string"
        );

        // 3. get_indexing_credentials on the ENCRYPTED config returns None — this is the bug
        let (email_before, creds_before) = get_indexing_credentials(&config);
        assert!(
            creds_before.is_none(),
            "encrypted indexing_credentials (string) must not resolve — this was the bug"
        );
        assert!(email_before.is_none());

        // 4. Decrypt (simulate what the scheduler should do before reading)
        let decrypted = decrypt_connection_config_secrets(&config, &key).unwrap();

        // After decryption, indexing_credentials should be an object again
        assert!(
            decrypted["indexing_credentials"].is_object(),
            "after decrypt, indexing_credentials must be a JSON object"
        );

        // 5. get_indexing_credentials on the DECRYPTED config returns the creds
        let (email_after, creds_after) = get_indexing_credentials(&decrypted);
        assert!(
            creds_after.is_some(),
            "decrypted indexing_credentials must resolve to dedicated creds"
        );
        let creds = creds_after.unwrap();
        assert_eq!(creds["type"], "password");
        assert_eq!(creds["username"], "index_user");
        assert_eq!(creds["password"], "s3cret!");
        assert!(email_after.is_none());
    }

    // -- RefreshResult enum exists and is used --

    #[test]
    fn refresh_result_variants_exist() {
        // Verify the RefreshResult enum has the expected variants
        let _refreshed = RefreshResult::Refreshed;
        let _skipped = RefreshResult::Skipped;
        let _failed = RefreshResult::Failed;
    }

    // -- Interval relationships --

    #[test]
    fn refresh_interval_is_one_hour() {
        assert_eq!(REFRESH_INTERVAL_SECONDS, 3600);
    }

    #[test]
    fn initial_delay_is_less_than_interval() {
        // Initial delay should be less than the refresh interval
        const { assert!(REFRESH_INITIAL_DELAY_SECONDS < REFRESH_INTERVAL_SECONDS) };
    }

    #[test]
    fn cleanup_initial_delay_is_reasonable() {
        // Cleanup initial delay should be less than or equal to the cleanup interval
        const { assert!(CLEANUP_INITIAL_DELAY_SECONDS <= CLEANUP_INTERVAL_SECONDS) };
        // And at least 1 hour (no rush for cleanup)
        const { assert!(CLEANUP_INITIAL_DELAY_SECONDS >= 3600) };
    }

    #[test]
    fn lock_ttl_prevents_deadlock() {
        // Lock TTL should be at most equal to the check interval
        // so locks auto-expire even if the holder crashes
        const { assert!(CATALOG_REFRESH_LOCK_TTL <= REFRESH_INTERVAL_SECONDS) };
        const { assert!(TOKEN_CLEANUP_LOCK_TTL <= CLEANUP_INTERVAL_SECONDS) };
        const { assert!(QUERY_HISTORY_CLEANUP_LOCK_TTL <= QUERY_HISTORY_CLEANUP_INTERVAL_SECONDS) };
    }

    // -- Query history cleanup constants --

    #[test]
    fn query_history_cleanup_interval_is_24_hours() {
        assert_eq!(QUERY_HISTORY_CLEANUP_INTERVAL_SECONDS, 86400);
    }

    #[test]
    fn query_history_cleanup_initial_delay_is_3_hours() {
        assert_eq!(QUERY_HISTORY_CLEANUP_INITIAL_DELAY_SECONDS, 10800);
    }

    #[test]
    fn query_history_cleanup_initial_delay_is_less_than_interval() {
        const {
            assert!(QUERY_HISTORY_CLEANUP_INITIAL_DELAY_SECONDS < QUERY_HISTORY_CLEANUP_INTERVAL_SECONDS);
        }
    }

    #[test]
    fn default_retention_is_30_days() {
        assert_eq!(DEFAULT_QUERY_HISTORY_RETENTION_DAYS, 30);
    }

    // -- resolve_service_account_token_source (KYO-786: service_account_json is now encrypted at rest) --

    #[tokio::test]
    async fn resolve_service_account_token_source_returns_none_when_service_account_json_cannot_be_decrypted() {
        // KYO-786 regression guard: `service_account_json` is now
        // COMMON_SENSITIVE (encrypted at rest). Ciphertext encrypted with a
        // key other than the scheduler's own must fail to decrypt and yield
        // `None` (logged, not panicked) — never be handed to
        // the token source as if it were the plaintext key file.
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;

        let sq = match &db {
            DbPool::Sqlite(pool) => pool,
            DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
        };

        let wrong_key = [7u8; 32];
        let bogus_ciphertext =
            kyomi_auth::encryption::encrypt("{\"type\":\"service_account\"}", &wrong_key)
                .expect("encrypt fixture");
        let connection_config = serde_json::json!({
            "auth_mode": "service_account",
            "service_account_json": bogus_ciphertext,
        })
        .to_string();

        sqlx::query(
            "INSERT INTO datasource_configs \
                 (id, workspace_id, name, datasource_type, slug, connection_config) \
             VALUES ('ds-bq-1', 'ws-1', 'BQ', 'bigquery', 'test-bq', $1)",
        )
        .bind(connection_config)
        .execute(sq)
        .await
        .expect("seed datasource_configs");

        let scheduler = CatalogRefreshScheduler::new(
            db,
            kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
            std::sync::Arc::new([0u8; 32]),
            LazyEmbedding::new(),
            CancellationToken::new(),
            std::sync::Arc::new(kyomi_core::Config::test_config()),
        );

        let source = scheduler.resolve_service_account_token_source().await;
        assert!(
            source.is_none(),
            "an undecryptable service_account_json must never yield a token source"
        );
    }

    // -- workspace_billing_gate_blocks (KYO-805: skip lapsed workspaces) --
    //
    // `workspace_billing_gate_blocks` is now a thin wrapper around
    // `kyomi_auth::billing_gate::check_workspace_billing_gate`, which carries
    // its own exhaustive coverage (active/lapsed/self-hosted/missing-
    // workspace/decode-error) in `crates/kyomi-auth/src/billing_gate.rs`.
    // These tests are trimmed to what still proves *wiring* — that this
    // method forwards `self.config.self_hosted` and interprets the shared
    // helper's result via `blocks()` correctly — not a second copy of the
    // shared helper's own fail-closed matrix (KYO-805 follow-up).

    mod billing_gate_tests {
        use super::*;
        use crate::test_support::{seed_user_and_workspace, test_pool};

        async fn set_subscription_status(db: &DbPool, workspace_id: &str, status: &str) {
            let sq = match db {
                DbPool::Sqlite(sq) => sq,
                DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
            };
            sqlx::query("UPDATE workspaces SET subscription_status = $1 WHERE workspace_id = $2")
                .bind(status)
                .bind(workspace_id)
                .execute(sq)
                .await
                .expect("update subscription_status");
        }

        #[tokio::test]
        async fn active_workspace_is_not_blocked() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            let scheduler = test_scheduler(db, false, CancellationToken::new());
            assert!(!scheduler.workspace_billing_gate_blocks("ws-1").await);
        }

        #[tokio::test]
        async fn lapsed_workspace_is_blocked() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            set_subscription_status(&db, "ws-1", "past_due").await;
            let scheduler = test_scheduler(db, false, CancellationToken::new());
            assert!(scheduler.workspace_billing_gate_blocks("ws-1").await);
        }

        #[tokio::test]
        async fn self_hosted_never_blocks_even_when_past_due() {
            let db = test_pool().await;
            seed_user_and_workspace(&db).await;
            set_subscription_status(&db, "ws-1", "past_due").await;
            let scheduler = test_scheduler(db, true, CancellationToken::new());
            assert!(
                !scheduler.workspace_billing_gate_blocks("ws-1").await,
                "self-hosted/personal mode must never block scheduled work on billing status"
            );
        }

    }

    // -- Connect datasources are indexed by the scheduler (KYO-967) ---------
    //
    // Regression: the scheduler used to pass no Connect registry, so every
    // `connection_type = 'connect'` datasource was skipped (logged at debug!)
    // and its `last_catalog_refresh` froze forever. It also gated on owner
    // credentials, which Connect datasources never need. The scheduler must
    // dispatch Connect datasources through the same indexing path as direct
    // ones: with no Connect agent connected the run must FAIL VISIBLY
    // (status `failed` + reason), never be silently skipped.
    #[tokio::test]
    async fn scheduler_dispatches_connect_datasource_instead_of_skipping_it() {
        use crate::test_support::{seed_user_and_workspace, test_pool};

        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        let sq = match &db {
            DbPool::Sqlite(pool) => pool,
            DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
        };
        sqlx::query(
            "INSERT INTO datasource_configs \
                 (id, workspace_id, name, datasource_type, slug, connection_type, connection_config) \
             VALUES ('ds-connect-1', 'ws-1', 'Connect PG', 'postgres', 'connect-pg', 'connect', '{}')",
        )
        .execute(sq)
        .await
        .expect("seed connect datasource");

        crate::catalog::connect_transport::install_connect_registry(
            kyomi_datasource_server::ConnectRegistry::new_local(),
        );

        let embedding = kyomi_embed::EmbeddingService::new().expect("load embedding model");
        let scheduler = Arc::new(CatalogRefreshScheduler::new(
            db.clone(),
            kyomi_core::kv_store_memory::InMemoryKVStore::new_pool(),
            std::sync::Arc::new([0u8; 32]),
            LazyEmbedding::loaded(embedding),
            CancellationToken::new(),
            std::sync::Arc::new(kyomi_core::Config::test_config()),
        ));

        // `owner_email: None` and no indexing credentials: a direct datasource
        // is skipped here, but a Connect datasource needs neither.
        let result = scheduler
            .refresh_datasource(
                "ws-1",
                "ds-connect-1",
                "postgres",
                "Connect PG",
                &serde_json::json!({}),
                None,
            )
            .await;

        assert!(
            matches!(result, RefreshResult::Failed),
            "a Connect datasource with no connected agent must fail visibly, not be skipped"
        );
        let (status, progress): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT catalog_refresh_status, CAST(catalog_refresh_progress AS TEXT) \
             FROM datasource_configs WHERE id = 'ds-connect-1'",
        )
        .fetch_one(sq)
        .await
        .expect("read status");
        assert_eq!(status.as_deref(), Some("failed"));
        assert!(
            progress.unwrap_or_default().contains("Connection test failed"),
            "the failure reason must be persisted so the UI can explain a stale 'last indexed'"
        );
    }

    // -- start() wiring (KYO-953) -------------------------------------------
    //
    // The knowledge-maintenance loop was removed together with the legacy
    // learning-reference backfill. This pins the remaining wiring: `start()`
    // spawns four tasks, each is polled and stays live until cancellation, and
    // each exits cleanly on the shared token rather than being dropped or
    // panicking.
    #[tokio::test]
    async fn start_spawns_four_cancellable_tasks() {
        use crate::test_support::test_pool;

        let cancel = CancellationToken::new();
        let scheduler = test_scheduler(test_pool().await, false, cancel.clone());

        // The destructuring arity is itself the compile-time assertion that the
        // removed knowledge-maintenance task is no longer part of `start()`.
        let (refresh, cleanup, query_history, public_dataset) = scheduler.start();
        let handles = [refresh, cleanup, query_history, public_dataset];

        // Let the runtime poll each spawned task once. Without this yield the
        // aliveness assertion below would be unfalsifiable on the default
        // current-thread test runtime: freshly spawned tasks have not run yet.
        tokio::task::yield_now().await;

        for handle in &handles {
            assert!(
                !handle.is_finished(),
                "scheduler task exited before cancellation"
            );
        }

        cancel.cancel();

        for handle in handles {
            tokio::time::timeout(Duration::from_secs(5), handle)
                .await
                .expect("scheduler task did not stop within 5s of cancellation")
                .expect("scheduler task panicked");
        }
    }
}
