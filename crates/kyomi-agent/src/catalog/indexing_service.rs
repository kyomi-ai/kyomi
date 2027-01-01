// SPDX-License-Identifier: AGPL-3.0-or-later

//! Catalog indexing service -- routes indexing requests to the correct provider indexer.
//!
//! Mirrors Python's `CatalogIndexingService` from `datasources/catalog_service.py`.
//!
//! The service loads datasource configuration from the database, determines the
//! correct indexer implementation, and dispatches the indexing call. Provider-
//! specific indexer implementations are registered in [`get_indexer`].

use kyomi_core::datasource_registry::DatasourceType;
use kyomi_core::DbPool;
use kyomi_embed::EmbeddingService;
use serde_json::Value;
use std::str::FromStr;
use std::sync::Arc;
use tracing::{error, info, warn};

/// Row type for loading a datasource config.
#[derive(sqlx::FromRow)]
struct DsConfigRow {
    datasource_type: String,
    connection_config: Value,
    connection_type: String,
    name: String,
    managed_datasource: Option<kyomi_core::ManagedDatasource>,
}

/// Row type for resolving a single datasource config ID.
#[derive(sqlx::FromRow)]
struct DsConfigIdRow {
    id: String,
}

use super::indexers;
use super::traits::CatalogIndexer;
use kyomi_auth::catalog::helpers::{append_catalog_status_warning, can_refresh_now, IndexerContext};
use kyomi_auth::catalog::types::CatalogIndexResult;

// ─── Indexer factory ───────────────────────────────────────────────────────────

/// Create the appropriate catalog indexer for a datasource type.
///
/// Returns `Some` with a concrete indexer for supported datasource types.
pub fn get_indexer(
    ds_type: &DatasourceType,
    config: &Arc<kyomi_core::Config>,
) -> Option<Box<dyn CatalogIndexer>> {
    match ds_type {
        DatasourceType::Postgres => Some(Box::new(indexers::PostgresIndexer)),
        DatasourceType::MySQL => Some(Box::new(indexers::MySqlIndexer)),
        DatasourceType::ClickHouse => Some(Box::new(indexers::ClickHouseIndexer)),
        DatasourceType::Snowflake => Some(Box::new(indexers::SnowflakeIndexer)),
        DatasourceType::Databricks => Some(Box::new(indexers::DatabricksIndexer)),
        DatasourceType::Redshift => Some(Box::new(indexers::RedshiftIndexer)),
        DatasourceType::SqlServer => Some(Box::new(indexers::SqlServerIndexer)),
        DatasourceType::Synapse => Some(Box::new(indexers::SynapseIndexer)),
        DatasourceType::BigQuery => Some(Box::new(indexers::BigQueryIndexer {
            config: config.clone(),
        })),
        DatasourceType::FlareDb => Some(Box::new(indexers::FlareDbIndexer)),
    }
}

// ─── CatalogIndexingService ────────────────────────────────────────────────────

/// Arguments for [`CatalogIndexingService::index_datasource`].
///
/// Packaged into a struct to keep the call signature under clippy's
/// `too_many_arguments` threshold while keeping every field explicit at
/// the call site.
pub struct IndexDatasourceParams<'a> {
    pub db: &'a DbPool,
    pub encryption_key: std::sync::Arc<[u8; 32]>,
    /// Application configuration (the Google OAuth client BigQuery's
    /// `kyomi_oauth` mode renews its token with).
    pub config: Arc<kyomi_core::Config>,
    pub embedding: &'a EmbeddingService,
    pub workspace_id: &'a str,
    pub datasource_config_id: &'a str,
    pub user_email: Option<&'a str>,
    pub credentials: Option<&'a Value>,
    pub max_tables_per_dataset: Option<usize>,
    /// Where Kyomi runs (KYO-1027): on Kyomi Cloud an indexer may not dial a host
    /// inside Kyomi's network.
    pub deployment: kyomi_core::datasource_registry::Deployment,
    /// When `true`, bypass the concurrent-run guard (the check that skips
    /// if an indexing run started within the last hour). All current
    /// callers — scheduler, post-create spawn, and the manual refresh
    /// server fn — leave this `false` so they defer to an in-flight run.
    /// The manual refresh path performs its own upfront
    /// [`CONCURRENT_RUN_GUARD_MINUTES`] check before spawning the
    /// background indexing task, so this flag is a race backstop for
    /// callers that skip the upfront check, not a way to jump the queue.
    pub force: bool,
}

/// Arguments for [`CatalogIndexingService::spawn_analytics_post_create`].
pub struct AnalyticsPostCreateParams {
    pub db: kyomi_core::DbPool,
    pub redis: Option<kyomi_core::RedisPool>,
    pub encryption_key: Arc<[u8; 32]>,
    pub config: Arc<kyomi_core::Config>,
    pub embedding: kyomi_embed::LazyEmbedding,
    pub workspace_id: String,
    pub datasource_id: String,
    pub subscription_tier: String,
    /// Where Kyomi runs (KYO-1027): on Kyomi Cloud an indexer may not dial a host
    /// inside Kyomi's network.
    pub deployment: kyomi_core::datasource_registry::Deployment,
}

/// How long a just-started indexing run blocks subsequent runs before
/// the stamp ages out. Chosen to cover all realistic indexing durations
/// plus slack — a ClickHouse sample schema indexes in 1s, a 50-table
/// Postgres in ~60s, so 60 minutes is 60× headroom. Longer than any
/// single run should take, shorter than the 24h `can_refresh_now` rate
/// limit so the two gates stay orthogonal. Panicked runs self-heal
/// after the stamp ages out.
///
/// `pub` so callers that need to check the guard themselves before
/// deciding whether to do more work (e.g. `refresh_catalog` checking
/// before running connection validation and spawning the background
/// index) reference this constant instead of hardcoding `60`.
pub const CONCURRENT_RUN_GUARD_MINUTES: i64 = 60;

/// Provider-agnostic catalog indexing service.
///
/// Routes indexing requests to the correct provider-specific indexer based on
/// the datasource type. All datasource configuration is loaded from the database.
pub struct CatalogIndexingService;

impl CatalogIndexingService {
    /// Index a specific datasource by its config ID.
    ///
    /// 1. Loads datasource config from the database
    /// 2. Resolves the appropriate indexer for the datasource type
    /// 3. Dispatches the indexing call
    pub async fn index_datasource(params: IndexDatasourceParams<'_>) -> CatalogIndexResult {
        let IndexDatasourceParams {
            db,
            encryption_key,
            config,
            embedding,
            workspace_id,
            datasource_config_id,
            user_email,
            credentials,
            max_tables_per_dataset,
            deployment,
            force,
        } = params;
        // Load datasource config
        let ds_config = kyomi_core::db_fetch_optional!(
            db, DsConfigRow,
            "SELECT datasource_type, connection_config, \
                    COALESCE(connection_type, 'direct') AS connection_type, name, managed_datasource \
             FROM datasource_configs \
             WHERE id = $1 AND workspace_id = $2",
            &datasource_config_id,
            &workspace_id
        );

        let ds_config = match ds_config {
            Ok(Some(row)) => row,
            Ok(None) => {
                return CatalogIndexResult::error(&format!(
                    "Datasource config {datasource_config_id} not found in workspace {workspace_id}"
                ));
            }
            Err(e) => {
                return CatalogIndexResult::error(&format!(
                    "Failed to load datasource config: {e}"
                ));
            }
        };

        let ds_type_str = ds_config.datasource_type;
        let connection_config = ds_config.connection_config;
        let connection_type = ds_config.connection_type;
        let ds_name = ds_config.name;
        let managed_datasource = ds_config.managed_datasource;

        // Parse datasource type (still needed for logging and non-connect dispatch)
        let ds_type = match DatasourceType::from_str(&ds_type_str) {
            Ok(t) => t,
            Err(_) => {
                return CatalogIndexResult::error(&format!(
                    "Unsupported datasource type: '{ds_type_str}'"
                ));
            }
        };

        // The indexer is selected by datasource type alone. Connect is a
        // transport: only provider creation (`index_catalog_sql`) knows it.
        let indexer: Box<dyn CatalogIndexer> = match get_indexer(&ds_type, &config) {
            Some(i) => i,
            None => {
                return CatalogIndexResult::skipped(&format!(
                    "No catalog indexer available for datasource type '{ds_type_str}'"
                ));
            }
        };

        // Concurrent-run guard: skip if an indexing run started within the
        // last hour. This is the serialization point that prevents the
        // scheduler, spawn_post_create, and the manual refresh background
        // task from doubling up. `force: true` bypasses the guard entirely
        // — no current caller sets it; it exists for callers that have
        // already established (via their own check) that proceeding is
        // safe and want to skip the redundant read here.
        //
        // The stamp is written below BEFORE dispatching to the indexer, so
        // the first caller wins and any later caller (scheduler tick firing
        // 1 second after a fresh datasource create) observes the recent
        // stamp and skips cleanly.
        //
        // Self-healing: if the winning run panics and never updates
        // `last_catalog_refresh`, the start stamp ages out after 60 minutes
        // and the next scheduler tick picks the datasource back up. No
        // "running" status to get stuck in.
        if !force
            && kyomi_auth::catalog::helpers::index_started_within(
                db,
                datasource_config_id,
                CONCURRENT_RUN_GUARD_MINUTES,
            )
            .await
        {
            info!(
                workspace_id,
                datasource_config_id,
                datasource_name = ds_name,
                "skipping catalog indexing — another run started recently"
            );
            return CatalogIndexResult::skipped(
                "another indexing run started within the concurrent-run guard window",
            );
        }

        // Stamp the start so any concurrent caller skips. Failure to stamp
        // is logged but doesn't abort — better to proceed with the index
        // than to fail the whole run because the guard column couldn't be
        // updated.
        if let Err(e) =
            kyomi_auth::catalog::helpers::stamp_last_index_started_at(db, datasource_config_id)
                .await
        {
            warn!(
                workspace_id,
                datasource_config_id,
                error = %e,
                "failed to stamp last_index_started_at — concurrent-run guard may not engage for the next caller"
            );
        }

        // `connection_config` came straight off the SELECT above and may
        // hold encrypted `COMMON_SENSITIVE` fields — `shared_password`,
        // `ssh_private_key`, `ssh_passphrase`, and (KYO-786)
        // `oauth_client_secret`/`service_account_json`. Decrypt once here so
        // every `CatalogIndexer` impl gets plaintext via
        // `IndexerContext.connection_config`, rather than each one needing
        // its own decrypt call. This is what makes `index_catalog_sql`'s own
        // decrypt (`traits.rs`) redundant — removed there — and incidentally
        // fixes `resolve_indexing_credentials`'s pass-through of
        // `ctx.connection_config` to `resolve_shared_credentials`, which read
        // the same raw ciphertext.
        //
        // A decrypt failure is reported as a `"failed"` status with an
        // actionable reason before this indexer ever starts, mirroring how
        // `BigQueryIndexer::record_failure` (KYO-449) skips straight to
        // `"failed"` on its own early validation failures rather than first
        // writing `"running"`. Nothing before this point has done any work
        // worth showing as `"running"`, so this keeps every indexer's
        // early-failure behavior consistent rather than diverging by type.
        let connection_config = match kyomi_auth::credential_service::decrypt_connection_config_secrets(
            &connection_config,
            &encryption_key,
        ) {
            Ok(config) => config,
            Err(e) => {
                let msg = format!("Failed to decrypt connection_config: {e}");
                let _ = kyomi_auth::catalog::helpers::update_datasource_status(
                    db,
                    workspace_id,
                    datasource_config_id,
                    "failed",
                    None,
                    Some(&msg),
                    &[],
                )
                .await;
                return CatalogIndexResult::error(&msg);
            }
        };

        let ctx = IndexerContext {
            workspace_id: workspace_id.to_string(),
            datasource_config_id: datasource_config_id.to_string(),
            connection_type,
            connection_config,
            encryption_key,
            deployment,
            managed_datasource,
        };

        info!(
            workspace_id,
            datasource_config_id,
            datasource_name = ds_name,
            datasource_type = ds_type_str,
            force,
            "starting catalog indexing"
        );

        let mut result = indexer
            .index_catalog(&ctx, db, embedding, user_email, credentials, max_tables_per_dataset)
            .await;

        populate_index_embeddings_for_result(
            &mut result,
            db,
            embedding,
            workspace_id,
            datasource_config_id,
        )
        .await;

        result
    }

    /// Check if a datasource can be refreshed (respects 24hr rate limit).
    pub async fn can_refresh_datasource(
        db: &DbPool,
        datasource_config_id: &str,
        hours_threshold: i64,
    ) -> bool {
        can_refresh_now(db, datasource_config_id, hours_threshold).await
    }

    /// Spawn background catalog indexing for a newly-created datasource.
    ///
    /// This is the provider-agnostic entry point called by the datasource
    /// creation route right after a new datasource is persisted. It:
    ///
    /// 1. Looks up the workspace owner's email so the credential resolver
    ///    can fall back to the owner's stored per-user credentials if neither
    ///    `indexing_credentials` nor shared credentials are configured.
    /// 2. Waits for the embedding model to finish loading.
    /// 3. Dispatches to [`index_datasource`], which routes through the
    ///    polymorphic [`CatalogIndexer`] trait — no per-provider branching.
    ///
    /// The rate limit check (`can_refresh_now`) is intentionally skipped:
    /// this is the *initial* index for a brand-new datasource, so there is
    /// nothing to rate-limit. Any failure (missing credentials, unreachable
    /// database, permission errors) is logged — the datasource row is left
    /// in place so the user can fix credentials and retry via the manual
    /// refresh button.
    ///
    /// Credential resolution order (handled by `resolve_indexing_credentials`
    /// in `catalog/traits.rs`):
    /// 1. `indexing_credentials` from connection_config (dedicated indexer creds)
    /// 2. Shared workspace credentials
    /// 3. Workspace owner's stored per-user credentials
    ///
    /// [`index_datasource`]: Self::index_datasource
    /// [`CatalogIndexer`]: crate::catalog::traits::CatalogIndexer
    pub fn spawn_post_create(
        db: kyomi_core::DbPool,
        encryption_key: Arc<[u8; 32]>,
        config: Arc<kyomi_core::Config>,
        embedding: kyomi_embed::LazyEmbedding,
        workspace_id: String,
        datasource_id: String,
        deployment: kyomi_core::datasource_registry::Deployment,
    ) {
        tokio::spawn(async move {
            // Resolve workspace owner email so the third-tier credential
            // fallback (owner's stored creds) can run if shared/dedicated
            // creds aren't configured.
            let owner_email =
                kyomi_auth::catalog::helpers::get_workspace_owner_email(&db, &workspace_id).await;

            let embed = match embedding.wait_ready().await {
                Ok(e) => e,
                Err(e) => {
                    warn!(
                        datasource_id = %datasource_id,
                        workspace_id = %workspace_id,
                        error = %e,
                        "Embedding model not ready, skipping initial catalog indexing"
                    );
                    return;
                }
            };

            let result = Self::index_datasource(IndexDatasourceParams {
                db: &db,
                encryption_key,
                config,
                embedding: embed,
                workspace_id: &workspace_id,
                datasource_config_id: &datasource_id,
                user_email: owner_email.as_deref(),
                credentials: None,
                max_tables_per_dataset: None,
                deployment,
                force: false,
            })
            .await;

            info!(
                datasource_id = %datasource_id,
                workspace_id = %workspace_id,
                status = ?result.status,
                tables = result.tables_indexed,
                "Initial catalog indexing completed for new datasource"
            );
        });
    }

    /// Spawn background post-creation tasks for a new analytics site.
    ///
    /// Performs two operations in a background `tokio::spawn`:
    /// 1. Syncs analytics quota to Redis so the collector can enforce limits.
    /// 2. Runs catalog indexing so the AI agent can discover tables/columns.
    ///
    /// Used by both the REST handler and the MCP tool after creating an
    /// analytics site, ensuring consistent behavior regardless of entry point.
    pub fn spawn_analytics_post_create(params: AnalyticsPostCreateParams) {
        let AnalyticsPostCreateParams {
            db,
            redis,
            encryption_key,
            config,
            embedding,
            workspace_id,
            datasource_id,
            subscription_tier,
            deployment,
        } = params;
        tokio::spawn(async move {
            // 1. Sync analytics quota to Redis (requires raw Redis connection)
            if let Some(mut redis_conn) = redis {
                let configs = kyomi_auth::analytics_quota::default_tier_configs();
                if let Some(config) = configs.get(&subscription_tier)
                    && let Err(e) = kyomi_auth::analytics_quota::sync_quota_to_redis(
                        &mut redis_conn,
                        &workspace_id,
                        config,
                    )
                    .await
                {
                    warn!(error = %e, "Failed to sync analytics quota to Redis");
                }
            } else {
                tracing::debug!("Skipping analytics quota sync — Redis not available");
            }

            // 2. Catalog indexing
            let embed = match embedding.wait_ready().await {
                Ok(e) => e,
                Err(e) => {
                    warn!(error = %e, "Embedding model not ready, skipping catalog indexing");
                    return;
                }
            };

            let result = Self::index_datasource(IndexDatasourceParams {
                db: &db,
                encryption_key,
                config,
                embedding: embed,
                workspace_id: &workspace_id,
                datasource_config_id: &datasource_id,
                user_email: None,
                credentials: None,
                max_tables_per_dataset: None,
                deployment,
                force: false,
            })
            .await;

            info!(
                datasource_id = %datasource_id,
                workspace_id = %workspace_id,
                status = ?result.status,
                tables = result.tables_indexed,
                "Background catalog indexing completed for new analytics datasource"
            );
        });
    }

    /// Resolve a single datasource config ID for a workspace + type.
    ///
    /// Used when the caller specifies a datasource type instead of a config ID.
    /// Returns `None` if zero or multiple datasources of that type exist.
    pub async fn resolve_datasource(
        db: &DbPool,
        workspace_id: &str,
        datasource_type: &str,
    ) -> Option<String> {
        let rows = kyomi_core::db_fetch_all!(
            db, DsConfigIdRow,
            "SELECT id FROM datasource_configs \
             WHERE workspace_id = $1 AND datasource_type = $2 \
             LIMIT 2",
            &workspace_id,
            &datasource_type
        )
        .ok()?;

        if rows.len() == 1 {
            Some(rows[0].id.clone())
        } else {
            None // ambiguous or none found
        }
    }
}

/// Generate embeddings for freshly indexed catalog data.
///
/// Indexing itself already completed by the time this runs — this never
/// flips `CatalogIndexResult.status` back to failed. But a failure here is
/// not nothing: it means the datasource ships with table embeddings and no
/// (or partial) column embeddings, invisibly, until KYO-658. So this
/// returns `Some(message)` on anything short of a fully clean run — a total
/// failure of either pass, or a [`kyomi_knowledge::populate::ColumnEmbeddingOutcome`]
/// with a non-zero skip count — and the caller folds that into
/// `result.errors` rather than discarding it. `None` means every table and
/// column that could be embedded, was.
async fn populate_embeddings_after_indexing(
    db: &DbPool,
    embedding: &EmbeddingService,
    workspace_id: &str,
    datasource_config_id: &str,
) -> Option<String> {
    let table_count = match kyomi_knowledge::populate::populate_table_embeddings(
        db,
        embedding,
        workspace_id,
        datasource_config_id,
    )
    .await
    {
        Ok(n) => n,
        Err(e) => {
            error!(
                workspace_id,
                datasource_config_id,
                error = %e,
                "Table embedding population failed after catalog indexing"
            );
            return Some(format!("table embedding population failed: {e}"));
        }
    };

    match kyomi_knowledge::populate::populate_column_embeddings(
        db,
        embedding,
        workspace_id,
        datasource_config_id,
    )
    .await
    {
        Ok(outcome) => {
            info!(
                workspace_id,
                datasource_config_id,
                tables = table_count,
                columns_embedded = outcome.embedded,
                columns_skipped = outcome.skipped,
                "Embeddings populated after catalog indexing"
            );
            if let Some(message) = outcome.failure_message() {
                error!(
                    workspace_id,
                    datasource_config_id,
                    columns_embedded = outcome.embedded,
                    columns_skipped = outcome.skipped,
                    "Column embedding population did not fully succeed after catalog indexing"
                );
                return Some(message);
            }
            None
        }
        Err(e) => {
            error!(
                workspace_id,
                datasource_config_id,
                error = %e,
                "Column embedding population failed after catalog indexing"
            );
            Some(format!("column embedding population failed: {e}"))
        }
    }
}

/// Populate post-index table and column embeddings for a catalog run and
/// attach any shortfall warning to `result`.
///
/// Runs after indexing for every table that was cached so the AI agent can
/// search catalog data. This is the single code path for all callers
/// (scheduler, manual refresh, post-create).
///
/// A partial run reports `"error"` when some listing or column read was
/// incomplete (KYO-1064) while still caching the tables it did read; those
/// newly cached tables still need the name and column embeddings, so the
/// gate is `tables_indexed > 0` rather than `status == "completed"`. A
/// failure here doesn't flip the result's status — but it must not vanish
/// either (KYO-658). `result.errors` alone is not enough: no production
/// caller reads `result.errors` on the successful branch (every real caller
/// of `index_datasource` / `spawn_post_create` /
/// `spawn_analytics_post_create` logs only `status`/`tables_indexed`), so a
/// shortfall folded only there is computed and unit-tested but never
/// surfaced to a user or operator — the "third variant"
/// `docs/standards/error-handling/one-outcome-one-report.md` warns about.
/// `append_catalog_status_warning` routes it through the existing,
/// already-polled `warnings` channel on
/// `datasource_configs.catalog_refresh_progress` instead (the same envelope
/// `get_catalog_refresh_status` / the Settings page poll read), without
/// disturbing the status/error/progress `index_catalog` itself already wrote
/// moments earlier.
async fn populate_index_embeddings_for_result(
    result: &mut CatalogIndexResult,
    db: &DbPool,
    embedding: &EmbeddingService,
    workspace_id: &str,
    datasource_config_id: &str,
) {
    if result.tables_indexed == 0 {
        return;
    }

    let Some(failure) =
        populate_embeddings_after_indexing(db, embedding, workspace_id, datasource_config_id).await
    else {
        return;
    };

    if let Err(e) = append_catalog_status_warning(db, workspace_id, datasource_config_id, &failure)
        .await
    {
        error!(
            workspace_id,
            datasource_config_id,
            error = %e,
            "failed to persist column-embedding shortfall as a catalog-status warning"
        );
    }

    let mut errors = result.errors.take().unwrap_or_default();
    errors.push(failure);
    result.errors = Some(errors);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_indexer_returns_some_for_all_10_types() {
        let config = Arc::new(kyomi_core::Config::test_config());
        assert!(get_indexer(&DatasourceType::Postgres, &config).is_some());
        assert!(get_indexer(&DatasourceType::MySQL, &config).is_some());
        assert!(get_indexer(&DatasourceType::ClickHouse, &config).is_some());
        assert!(get_indexer(&DatasourceType::Snowflake, &config).is_some());
        assert!(get_indexer(&DatasourceType::Databricks, &config).is_some());
        assert!(get_indexer(&DatasourceType::Redshift, &config).is_some());
        assert!(get_indexer(&DatasourceType::SqlServer, &config).is_some());
        assert!(get_indexer(&DatasourceType::Synapse, &config).is_some());
        assert!(get_indexer(&DatasourceType::BigQuery, &config).is_some());
        assert!(get_indexer(&DatasourceType::FlareDb, &config).is_some());
    }

    // -- populate_embeddings_after_indexing -- KYO-658 ------------------------
    //
    // The FK-violation-guard and "did this run fully succeed" logic are
    // pinned directly against a real in-memory-SQLite FK constraint in
    // `kyomi_knowledge::populate` (`write_column_embeddings_with_fk_guard_*`
    // and `column_embedding_outcome_*`) -- see that crate's tests for the
    // deterministic race reproduction. Forcing a real skip through this
    // *entire* async pipeline (config load -> table SELECT -> embed ->
    // column SELECT -> embed -> insert) deterministically would need either
    // a live concurrent delete timed against the embedding call (exactly
    // the kind of scheduler-dependent test
    // `docs/standards/testing/nondeterministic-verdict-is-a-failing-test.md`
    // rules out) or a test-only hook into production code. This test
    // instead pins the one thing that *is* safe to assert here
    // deterministically: a clean run, with nothing vanishing, must not be
    // misreported as a failure.
    #[tokio::test]
    async fn populate_embeddings_after_indexing_reports_none_on_a_clean_run() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let lazy_embedding = crate::test_support::loaded_embedding();
        let embed = lazy_embedding
            .wait_ready()
            .await
            .expect("embedding model is already loaded by loaded_embedding()");

        let sq = match &db {
            DbPool::Sqlite(pool) => pool,
            DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
        };
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds-1', 'ws-1', 'Test DS', 'postgres', 'test-ds')",
        )
        .execute(sq)
        .await
        .expect("seed datasource_configs");
        sqlx::query(
            "INSERT INTO datasource_table_cache \
                 (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata) \
             VALUES ('ws-1', 'ds-1', 'proj', 'dataset', 'orders', $1)",
        )
        .bind(serde_json::json!({"columns": [{"name": "id", "type": "INTEGER"}]}).to_string())
        .execute(sq)
        .await
        .expect("seed datasource_table_cache");

        let report = populate_embeddings_after_indexing(&db, embed, "ws-1", "ds-1").await;
        assert_eq!(
            report, None,
            "a clean run with nothing vanishing must not be reported as a failure"
        );
    }

    #[tokio::test]
    async fn partial_error_result_with_indexed_tables_still_populates_embeddings() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;
        let lazy_embedding = crate::test_support::loaded_embedding();
        let embed = lazy_embedding
            .wait_ready()
            .await
            .expect("embedding model is already loaded by loaded_embedding()");

        let sq = match &db {
            DbPool::Sqlite(pool) => pool,
            DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
        };
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES ('ds-1', 'ws-1', 'Test DS', 'postgres', 'test-ds')",
        )
        .execute(sq)
        .await
        .expect("seed datasource_configs");
        sqlx::query(
            "INSERT INTO datasource_table_cache \
                 (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata) \
             VALUES ('ws-1', 'ds-1', 'proj', 'dataset', 'orders', $1)",
        )
        .bind(serde_json::json!({"columns": [{"name": "id", "type": "INTEGER"}]}).to_string())
        .execute(sq)
        .await
        .expect("seed datasource_table_cache");

        // A partial run: some other listing failed so the result is "error",
        // but this table was cached and still needs its search embeddings.
        let mut result = CatalogIndexResult::error("some listing failed");
        result.tables_indexed = 1;
        result.errors = Some(vec!["some listing failed".to_string()]);

        populate_index_embeddings_for_result(&mut result, &db, embed, "ws-1", "ds-1").await;

        let name_embedding: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT name_embedding FROM datasource_table_cache \
             WHERE datasource_config_id = 'ds-1' AND table_id = 'orders'",
        )
        .fetch_one(sq)
        .await
        .expect("read name_embedding");
        assert!(
            name_embedding.is_some(),
            "a partial error run that cached a table must still populate its name embedding"
        );
        let column_embeddings: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM column_embeddings")
            .fetch_one(sq)
            .await
            .expect("count column embeddings");
        assert!(
            column_embeddings > 0,
            "a partial error run that cached a table must still populate its column embeddings"
        );
        assert_eq!(
            result.status, "error",
            "populating embeddings must not change the partial run's error status"
        );
        assert!(
            result
                .errors
                .as_deref()
                .is_some_and(|errors| errors.iter().any(|e| e == "some listing failed")),
            "the original read failure must remain in the result"
        );
    }

    // -- KYO-786: decrypt happens once, at IndexerContext construction -------

    /// A `connection_config` `COMMON_SENSITIVE` field that looks like Kyomi
    /// ciphertext but was encrypted with a different key must fail to
    /// decrypt — proving `index_datasource` actually calls
    /// `decrypt_connection_config_secrets` before dispatching to an indexer,
    /// rather than silently handing ciphertext through.
    #[tokio::test]
    async fn index_datasource_reports_failed_status_when_connection_config_cannot_be_decrypted() {
        let db = crate::test_support::test_pool().await;
        crate::test_support::seed_user_and_workspace(&db).await;

        let sq = match &db {
            DbPool::Sqlite(pool) => pool,
            DbPool::Postgres(_) => unreachable!("test pool is always sqlite"),
        };

        // Ciphertext encrypted with a key other than the one passed to
        // `index_datasource` below — `looks_encrypted` recognizes the
        // format, so this is a guaranteed decrypt failure, not the
        // legacy-plaintext passthrough. Sharing is active so this secret
        // is used; dormant shared secrets deliberately skip decryption.
        let wrong_key = [7u8; 32];
        let bogus_ciphertext =
            kyomi_auth::encryption::encrypt("irrelevant", &wrong_key).expect("encrypt fixture");
        let connection_config =
            serde_json::json!({ "shared_credentials": true, "shared_password": bogus_ciphertext }).to_string();

        sqlx::query(
            "INSERT INTO datasource_configs \
                 (id, workspace_id, name, datasource_type, slug, connection_config) \
             VALUES ('ds-decrypt-fail', 'ws-1', 'Test DS', 'postgres', 'test-ds-decrypt-fail', $1)",
        )
        .bind(connection_config)
        .execute(sq)
        .await
        .expect("seed datasource_configs");

        let lazy_embedding = crate::test_support::loaded_embedding();
        let embed = lazy_embedding
            .wait_ready()
            .await
            .expect("embedding model is already loaded by loaded_embedding()");

        let result = CatalogIndexingService::index_datasource(IndexDatasourceParams {
            db: &db,
            encryption_key: Arc::new([0u8; 32]),
            config: Arc::new(kyomi_core::Config::test_config()),
            embedding: embed,
            workspace_id: "ws-1",
            datasource_config_id: "ds-decrypt-fail",
            user_email: None,
            credentials: None,
            max_tables_per_dataset: None,
            force: false,
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
    })
        .await;

        assert_eq!(
            result.status, "error",
            "a decrypt failure must be reported as an error result, not silently swallowed"
        );
        let errors = result.errors.expect("error result must carry a reason");
        assert!(
            errors.iter().any(|e| e.contains("Failed to decrypt connection_config")),
            "errors must name the decrypt failure, got: {errors:?}"
        );

        // The datasource's own persisted status must be "failed" — the
        // observable status behaviour KYO-786 requires stays correct even
        // though the decrypt now runs before any indexer-specific status
        // write (e.g. the generic SQL path's old "running" write).
        #[derive(sqlx::FromRow)]
        struct StatusRow {
            catalog_refresh_status: Option<String>,
        }
        let row: StatusRow = sqlx::query_as(
            "SELECT catalog_refresh_status FROM datasource_configs WHERE id = 'ds-decrypt-fail'",
        )
        .fetch_one(sq)
        .await
        .expect("fetch status row");
        assert_eq!(row.catalog_refresh_status.as_deref(), Some("failed"));
    }
}
