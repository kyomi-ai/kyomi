// SPDX-License-Identifier: AGPL-3.0-or-later

//! User Dataset Indexer.
//!
//! Indexes BigQuery datasets for workspace-specific catalog search. Every
//! Google REST request asks the caller's [`AccessTokenSource`] for a valid
//! token; in production that is the `resolve_bigquery_access` wrapper serving
//! the shared kyomi-datasource cache in every auth mode, so a run can outlive
//! one token.
//!
//! Python ref: `apps/backend-python/src/api/services/user_dataset_indexer.py` (783 lines).
//!
//! Architecture:
//! - Workspace-scoped: each workspace gets its own cache
//! - Per-request tokens: no auth mode holds one token for the whole run
//! - A 401 from BigQuery ends the run as skipped ("OAuth token expired") for
//!   the existing OAuth modes; for an `adc` token the driver's expired/revoked
//!   message is recorded as a failed run and the cached token is evicted.
//! - Incremental updates with soft deletes (is_archived flag)
//! - Uses shared `cache_table()` from traits.rs

use chrono::Utc;
use kyomi_core::{DbPool, Result};
use kyomi_embed::EmbeddingService;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{info, warn};

use crate::catalog::helpers::{
    apply_container_coverage, apply_incomplete_read_failure, archive_missing_tables, cache_table,
    check_container_coverage, fold_table_outcomes, log_container_table_summary,
    log_run_enumeration_summary, reconcile_container_liveness_with_evidence,
    update_datasource_last_refresh, update_datasource_status, ArchiveScope, ContainerKey,
    ContainerLivenessEvidence, DatasetOutcome, IndexerContext, TableOutcome,
};
use crate::catalog::types::{CatalogIndexResult, ColumnEntry};

/// Hands the indexer an access token for each Google request.
///
/// A run can outlive any one token, so the REST calls below ask for a token
/// before every request (every page of a listing too) instead of holding one.
/// The implementation only calls `resolve_google_access`, which serves the
/// shared token cache and renews in memory; this seam refreshes nothing itself.
///
/// Returns the full token (not a bare string) so `adc`'s quota project travels
/// with it and is sent as `x-goog-user-project` (KYO-1019).
#[async_trait::async_trait]
pub trait AccessTokenSource: Send + Sync {
    /// A token that is valid for the next request.
    async fn access_token(&self) -> Result<kyomi_datasource_server::GoogleAccessToken>;
}

/// User Dataset Indexer service.
///
/// Indexes BigQuery datasets into the workspace-specific cache using the
/// caller's [`AccessTokenSource`] for each REST request.
pub struct UserDatasetIndexer;

impl UserDatasetIndexer {
    /// Index all BigQuery datasets for a workspace.
    ///
    /// Iterates over the given project IDs, lists datasets and tables in each
    /// (asking `token_source` for a valid token per request), and caches the
    /// tables with embeddings.
    ///
    /// A project listing that fails with 401 ends the run as "skipped" with
    /// reason "OAuth token expired".
    pub async fn index_workspace_catalog(
        db: &DbPool,
        embedding: &EmbeddingService,
        workspace_id: &str,
        datasource_config_id: &str,
        token_source: &dyn AccessTokenSource,
        project_ids: &[String],
        max_tables_per_dataset: Option<usize>,
    ) -> CatalogIndexResult {
        let start_time = Utc::now();

        if project_ids.is_empty() {
            return CatalogIndexResult::skipped("No BigQuery project IDs provided")
                .with_times(&start_time.to_rfc3339(), &Utc::now().to_rfc3339())
                .with_ids(datasource_config_id, workspace_id);
        }

        // Mark this datasource's catalog refresh as running
        let _ = update_datasource_status(
            db,
            workspace_id,
            datasource_config_id,
            "running",
            Some(serde_json::json!({
                "total_projects": project_ids.len(),
                "processed": 0,
            })),
            None,
            &[],
        )
        .await;

        let ctx = IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id: workspace_id.to_string(),
            datasource_config_id: datasource_config_id.to_string(),
            connection_config: serde_json::json!({}),
            encryption_key: Arc::new([0u8; 32]),
            // Fixed public endpoints only; never dials a user's host.
            deployment: kyomi_core::datasource_registry::Deployment::KyomiCloud,
            managed_datasource: None,
        };

        let client = match crate::http_client() {
            Ok(c) => c,
            Err(e) => return CatalogIndexResult::error(&format!("Failed to build HTTP client: {e}")),
        };
        let mut tables_indexed = 0usize;
        let mut errors = Vec::new();
        let mut incomplete_read_errors = Vec::new();
        let mut seen_table_ids = HashSet::new();
        // KYO-614: `(project_id, dataset_id)` pairs this run genuinely
        // enumerated, i.e. whose table *listing* succeeded — independent of
        // whether every individual table's schema read or cache write also
        // succeeded. Keyed by the full pair, not bare `dataset_id`: a
        // single datasource can index several GCP projects
        // (`catalog_projects`), and two of them sharing a dataset name must
        // not let one project's enumeration authorise archiving another's
        // same-named, un-enumerated dataset — see `ContainerKey`'s doc
        // comment.
        let mut enumerated_datasets: HashSet<ContainerKey> = HashSet::new();
        let mut any_project_succeeded = false;
        // KYO-616: every dataset entry BigQuery's `datasets.list` handed
        // back across all processed projects, whether or not its own
        // `tables.list` (which is what actually earns it a place in
        // `enumerated_datasets`) went on to succeed — the gap between this
        // and `enumerated_datasets.len()` is exactly "discovered but not
        // enumerated", the per-run enumeration summary logged below.
        let mut total_datasets_discovered = 0usize;
        let mut liveness = ContainerLivenessEvidence::default();

        for (i, project_id) in project_ids.iter().enumerate() {
            info!(
                project_id,
                index = i + 1,
                total = project_ids.len(),
                "indexing BigQuery project"
            );

            match index_project_datasets(IndexProjectParams {
                client: &client,
                db,
                embedding,
                ctx: &ctx,
                base_url: BIGQUERY_API_BASE_URL,
                token_source,
                project_id,
                max_tables_per_dataset,
                seen_table_ids: &mut seen_table_ids,
                enumerated_datasets: &mut enumerated_datasets,
                liveness: &mut liveness,
            })
            .await
            {
                Ok((datasets_discovered, count, dataset_errors, read_errors)) => {
                    any_project_succeeded = true;
                    tables_indexed += count;
                    total_datasets_discovered += datasets_discovered;
                    errors.extend(dataset_errors);
                    incomplete_read_errors.extend(read_errors);
                }
                Err(e) => {
                    // Check if this is an auth error (401) — skip silently
                    let err_str = format!("{e}");
                    if err_str.contains("401") || err_str.contains("Unauthorized") {
                        info!(
                            project_id,
                            "skipping project due to expired OAuth token"
                        );
                        let _ = update_datasource_status(
                            db,
                            workspace_id,
                            datasource_config_id,
                            "idle",
                            None,
                            None,
                            &[],
                        )
                        .await;

                        return CatalogIndexResult::skipped("OAuth token expired")
                            .with_times(
                                &start_time.to_rfc3339(),
                                &Utc::now().to_rfc3339(),
                            )
                            .with_ids(datasource_config_id, workspace_id);
                    }

                    warn!(
                        project_id,
                        error = %e,
                        "failed to index project"
                    );
                    let msg = format!("{project_id}: {e}");
                    errors.push(msg.clone());
                    incomplete_read_errors.push(msg);
                }
            }

            // Update progress
            let _ = update_datasource_status(
                db,
                workspace_id,
                datasource_config_id,
                "running",
                Some(serde_json::json!({
                    "total_projects": project_ids.len(),
                    "processed": i + 1,
                    "tables_indexed": tables_indexed,
                })),
                None,
                &[],
            )
            .await;
        }

        // KYO-616: per-run enumeration summary — containers (datasets)
        // discovered vs. successfully enumerated, and the enumerated ones'
        // names — logged before the archive/status decisions below so a
        // destructive run is legible from logs alone, matching the other
        // two catalog indexer paths.
        log_run_enumeration_summary(
            workspace_id,
            datasource_config_id,
            "dataset",
            total_datasets_discovered,
            &enumerated_datasets,
        );

        let mut outcome = resolve_run_outcome(!seen_table_ids.is_empty(), tables_indexed, &errors);

        // KYO-1064: a failed dataset/table listing, an unreadable table
        // schema, or a configured cap that hid rows means this run did not
        // read everything. It must never report itself complete; use the
        // existing failed/error state.
        mark_outcome_incomplete(&mut outcome, &incomplete_read_errors);

        // KYO-614: which cached rows this run is even allowed to archive.
        // Unlike the SQL-template and Connect paths, this module has no
        // "user deliberately configured an empty scope" state at this layer
        // (an empty `project_ids` returns `skipped(..)` above, before this
        // point) — always `Containers`, never `EntireDatasource`.
        let archive_scope = ArchiveScope::Containers(enumerated_datasets.clone());

        // KYO-673: each fully paginated datasets.list proves presence/absence
        // only within its project. A dataset tables.list failure protects that
        // known dataset; a project listing failure cannot authorize any misses
        // in that project. Keep the KYO-622 untrustworthy-zero guard.
        if outcome.archive
            && let Err(e) = reconcile_container_liveness_with_evidence(
                db, workspace_id, datasource_config_id, &liveness,
            ).await
        {
            warn!(error = %e, "failed to reconcile container liveness — skipping the liveness GC for this run");
        }

        // KYO-614: did this run enumerate enough of the datasource's
        // currently-live datasets to trust an "idle" status? See the
        // SQL-template path (`kyomi_agent::catalog::traits::index_catalog_sql`)
        // for the identical reasoning.
        match check_container_coverage(db, workspace_id, datasource_config_id, &enumerated_datasets)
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
                    workspace_id,
                    datasource_config_id,
                    error = %e,
                    "failed to check container coverage — skipping the shortfall check for this run"
                );
            }
        }

        // Archive tables that no longer exist — see `resolve_run_outcome` for
        // why this is gated on "was anything listed" rather than "was
        // anything usable".
        let tables_archived = if outcome.archive {
            let archived_names = archive_missing_tables(
                db,
                workspace_id,
                datasource_config_id,
                &archive_scope,
                &seen_table_ids,
                tables_indexed,
            )
            .await
            .unwrap_or_default();
            archived_names.len()
        } else {
            warn!(
                workspace_id,
                datasource_config_id,
                any_project_succeeded,
                "No tables found — preserving existing catalog (archiving skipped)"
            );
            0
        };

        // Update last refresh timestamp
        let _ = update_datasource_last_refresh(db, datasource_config_id).await;

        let _ = update_datasource_status(
            db,
            workspace_id,
            datasource_config_id,
            outcome.status,
            None,
            outcome.failure_reason.as_deref(),
            &errors,
        )
        .await;

        let end_time = Utc::now();
        let elapsed = (end_time - start_time).num_seconds();

        info!(
            workspace_id,
            tables_indexed,
            tables_archived,
            errors = errors.len(),
            elapsed_secs = elapsed,
            "user dataset indexing complete"
        );

        if let Some(message) = outcome.error_message {
            return catalog_error_result(&message, tables_indexed, tables_archived, errors)
                .with_times(&start_time.to_rfc3339(), &end_time.to_rfc3339())
                .with_ids(datasource_config_id, workspace_id);
        }

        let mut result = CatalogIndexResult::completed(tables_indexed, tables_archived)
            .with_times(&start_time.to_rfc3339(), &end_time.to_rfc3339())
            .with_ids(datasource_config_id, workspace_id);

        if !errors.is_empty() {
            result.errors = Some(errors);
        }

        result
    }
}

/// The end-of-run decisions `index_workspace_catalog` makes once every
/// project has been walked: whether to archive, what status to persist, and
/// what the returned `CatalogIndexResult` should say.
struct RunOutcome {
    /// Whether `archive_missing_tables` should run at all.
    archive: bool,
    /// Value written to `datasource_configs.catalog_refresh_status`.
    status: &'static str,
    /// Failure reason persisted alongside a `"failed"` status.
    failure_reason: Option<String>,
    /// `Some(msg)` when the run produced nothing usable or could not read
    /// everything, and the caller must return `CatalogIndexResult::error(msg)`
    /// instead of `completed(..)`, even if some tables indexed successfully.
    error_message: Option<String>,
}

/// The terminal error result for a run that produced nothing usable or could
/// not read everything (KYO-1064), preserving the indexed/archived counts of
/// the work it actually did. When no per-run `errors` were collected the
/// single error message remains the result's error, as `CatalogIndexResult::error`
/// produced it.
fn catalog_error_result(
    message: &str,
    tables_indexed: usize,
    tables_archived: usize,
    errors: Vec<String>,
) -> CatalogIndexResult {
    let mut result = CatalogIndexResult::error(message);
    result.tables_indexed = tables_indexed;
    result.tables_archived = tables_archived;
    if !errors.is_empty() {
        result.errors = Some(errors);
    }
    result
}

/// Apply KYO-1064's literal completeness rule to the resolved outcome: any
/// failed listing/page/cap means the run could not read everything, so it
/// must use the existing failed/error state instead of completed/idle. The
/// returned error message is the summarized reason for the first failed read.
fn mark_outcome_incomplete(outcome: &mut RunOutcome, incomplete_read_errors: &[String]) {
    if let Some(reason) = apply_incomplete_read_failure(
        &mut outcome.status,
        &mut outcome.failure_reason,
        incomplete_read_errors,
    ) && outcome.error_message.is_none()
    {
        outcome.error_message = Some(reason);
    }
}

/// Resolve the two questions `index_workspace_catalog` needs answered once
/// every project has been walked — "should we archive?" and "what status do
/// we persist, with what reason and caller-facing message?"
///
/// The archive/status/failure_reason split itself — "did discovery
/// (listing) see anything?" vs. "did we get anything *usable*?" — is not
/// re-derived here. It's delegated to `catalog::helpers::resolve_run_outcome`
/// (KYO-385), which this module originated (KYO-324) and which now also
/// backs the SQL-indexer template and the Connect indexer in `kyomi-agent` —
/// see that function's doc comment for the full reasoning, including why
/// conflating the two questions is the exact KYO-324/KYO-364/KYO-385 family
/// of regressions. This module always passes `empty_scope_is_expected =
/// false`: an empty `project_ids` returns `CatalogIndexResult::skipped(..)`
/// before ever reaching this function, so there is no equivalent state here
/// to the SQL/Connect paths' "user configured/cleared an empty scope".
///
/// What stays local to this wrapper is the **returned error message**,
/// which must not claim more than what actually happened: when nothing was
/// ever listed, no archiving ran; when tables WERE listed but none of them
/// ended up indexed, archiving already ran and preserved exactly those
/// listed tables. Note the second message says "indexed", not "read": a
/// listed table also fails to be indexed when its schema read succeeded but
/// the `cache_table` write itself failed (`TableOutcome::WriteFailed`,
/// KYO-364), so naming the read specifically would overclaim on that path.
///
/// Pure and I/O-free (mirrors `fold_dataset_outcomes` above and
/// `fold_table_outcomes` in `catalog::helpers`) so this exact decision — not
/// a re-derivation of it — can be exercised directly by a unit test; see
/// `all_tables_listed_all_schemas_denied_resolves_to_failed` et al.
fn resolve_run_outcome(
    seen_any_table: bool,
    tables_indexed: usize,
    errors: &[String],
) -> RunOutcome {
    let shared = crate::catalog::helpers::resolve_run_outcome(
        seen_any_table,
        tables_indexed,
        errors,
        false,
    );

    // Derived from `shared`, not recomputed: this wrapper always passes
    // `empty_scope_is_expected = false`, so `shared.archive` is exactly
    // `!nothing_listed` by construction (see `resolve_run_outcome`'s doc
    // comment) — reusing it here means a future change to that predicate
    // can't silently desync the message text from the archive decision it
    // describes.
    let nothing_listed = !shared.archive;

    // NOT derived from `shared`: `resolve_final_status` folds
    // `nothing_usable` together with `errors.is_empty()` into `status`/
    // `failure_reason`, and `"idle"` is genuinely ambiguous between
    // `nothing_usable == false` and `nothing_usable == true` with no
    // errors — so unlike `nothing_listed` above, there is no lossless way
    // to recover this boolean from `shared`'s output fields. `tables_indexed`
    // is a plain input already in scope, not a re-derivation of any
    // decision `resolve_run_outcome` makes internally.
    let nothing_usable = tables_indexed == 0;

    let message = if nothing_listed {
        "No tables discovered — existing catalog preserved"
    } else {
        "Tables were listed but none could be indexed — existing catalog preserved for the tables still present"
    };
    let error_message = nothing_usable.then(|| message.to_string());

    RunOutcome {
        archive: shared.archive,
        status: shared.status,
        failure_reason: shared.failure_reason,
        error_message,
    }
}

/// Parameters for [`index_project_datasets`].
struct IndexProjectParams<'a> {
    client: &'a reqwest::Client,
    db: &'a DbPool,
    embedding: &'a EmbeddingService,
    ctx: &'a IndexerContext,
    /// BigQuery REST API base URL (scheme + host, no trailing slash) — see
    /// [`BIGQUERY_API_BASE_URL`]. Every real caller passes that constant;
    /// tests pass a local mock server's URL instead.
    base_url: &'a str,
    token_source: &'a dyn AccessTokenSource,
    project_id: &'a str,
    max_tables_per_dataset: Option<usize>,
    seen_table_ids: &'a mut HashSet<String>,
    /// KYO-614: `(project_id, dataset_id)` pairs whose table listing
    /// succeeded this run — see `ArchiveScope::Containers`'s /
    /// `ContainerKey`'s doc comments for why the bare dataset id is not
    /// enough once a datasource can span multiple GCP projects.
    enumerated_datasets: &'a mut HashSet<ContainerKey>,
    liveness: &'a mut ContainerLivenessEvidence,
}

/// Parameters for [`index_dataset_tables`].
struct IndexDatasetParams<'a> {
    client: &'a reqwest::Client,
    db: &'a DbPool,
    embedding: &'a EmbeddingService,
    ctx: &'a IndexerContext,
    /// BigQuery REST API base URL — see [`IndexProjectParams::base_url`].
    base_url: &'a str,
    token_source: &'a dyn AccessTokenSource,
    project_id: &'a str,
    dataset_id: &'a str,
    max_tables: Option<usize>,
    seen_table_ids: &'a mut HashSet<String>,
    /// KYO-614: `(project_id, dataset_id)` pairs whose table listing
    /// succeeded this run.
    enumerated_datasets: &'a mut HashSet<ContainerKey>,
}

/// Index all datasets in a single BigQuery project.
///
/// Lists datasets via BigQuery REST API, then iterates tables in each.
/// Returns how many datasets `datasets.list` discovered (KYO-616 — every
/// entry it returned, whether or not that dataset's own `tables.list` went
/// on to succeed), the total number of tables indexed across all datasets in
/// the project, any per-dataset errors collected along the way (KYO-264),
/// and the subset of those errors that mean a listing or table schema read
/// could not be completed (KYO-1064). The `Err` return here is
/// reserved for a whole-project failure (listing the datasets themselves
/// failed, including an expired-OAuth 401 the caller checks for) — it is
/// distinct from per-dataset errors, which are always returned via the `Ok`
/// tuple's error list so the caller can fold them into its `errors`
/// accumulator regardless of whether other datasets in the project
/// succeeded.
async fn index_project_datasets(
    params: IndexProjectParams<'_>,
) -> Result<(usize, usize, Vec<String>, Vec<String>)> {
    let IndexProjectParams {
        client,
        db,
        embedding,
        ctx,
        base_url,
        token_source,
        project_id,
        max_tables_per_dataset,
        seen_table_ids,
        enumerated_datasets,
        liveness,
    } = params;
    // List all datasets in the project. An `Err` here (propagated via `?`)
    // means no datasets are inserted into `enumerated_datasets` for this
    // project at all (KYO-614) — exactly right, since none of them were
    // enumerated.
    let datasets = list_bigquery_datasets(client, base_url, token_source, project_id).await?;
    let datasets_discovered = datasets.len();
    liveness.complete_projects.insert(project_id.to_string());
    liveness.present.extend(datasets.iter().map(|dataset| (project_id.to_string(), dataset.clone())));

    let mut outcomes = Vec::with_capacity(datasets.len());

    for dataset_id in &datasets {
        let outcome = index_dataset_tables(IndexDatasetParams {
            client,
            db,
            embedding,
            ctx,
            base_url,
            token_source,
            project_id,
            dataset_id,
            max_tables: max_tables_per_dataset,
            seen_table_ids,
            enumerated_datasets,
        })
        .await;

        if let Err(ref e) = outcome {
            warn!(
                project_id,
                dataset_id,
                error = %e,
                "failed to index dataset"
            );
        }

        outcomes.push((dataset_id.clone(), outcome));
    }

    let read_errors = collect_read_errors(project_id, &outcomes);
    let (tables_indexed, errors) = fold_dataset_outcomes(project_id, outcomes);
    Ok((datasets_discovered, tables_indexed, errors, read_errors))
}

/// Collect the read-failure messages from a project's dataset outcomes.
/// Every dataset-level `Err` is a failed dataset or table listing; every
/// table-level `read_errors` entry is a schema (column) read that failed.
fn collect_read_errors(
    project_id: &str,
    outcomes: &[(String, Result<DatasetOutcome>)],
) -> Vec<String> {
    let mut read_errors = Vec::new();
    for (dataset_id, outcome) in outcomes {
        match outcome {
            Ok(outcome) => read_errors.extend(outcome.read_errors.iter().cloned()),
            Err(e) => read_errors.push(format!("{project_id}.{dataset_id}: {e}")),
        }
    }
    read_errors
}

/// Fold per-dataset indexing outcomes into a project's total indexed-table
/// count and a list of formatted per-dataset (and, since KYO-324, per-table)
/// error strings.
///
/// KYO-264: before this existed, `index_project_datasets` only logged
/// (`warn!`) each per-dataset `Err` and discarded it — so a project where
/// every dataset's table listing failed (e.g. IAM allows
/// `bigquery.datasets.list` but denies `bigquery.tables.list` on every
/// dataset) still returned `Ok(0)` with an empty error list. That made a
/// total discovery failure indistinguishable, to `resolve_final_status`,
/// from a project that genuinely has zero datasets — both look like
/// `nothing_found == true` with `errors.is_empty() == true`, which resolves
/// to `"idle"`.
///
/// KYO-324: each `Ok` outcome now also carries `table_errors` — per-table
/// schema-fetch failures collected by `fold_table_outcomes` for datasets
/// whose table *listing* succeeded but whose table *schema reads* were
/// denied. Those are folded into the same `errors` output so a total
/// schema-fetch denial reaches `resolve_final_status` exactly like a total
/// dataset-listing denial does.
///
/// Deliberately free of I/O (`outcomes` are already-resolved `Result`s) so
/// this can be exercised directly by a unit test without an HTTP-mocking
/// dependency — none exists in this workspace, and this fold is the entire
/// piece of decision logic KYO-264/KYO-324 needs proven.
fn fold_dataset_outcomes(
    project_id: &str,
    outcomes: Vec<(String, Result<DatasetOutcome>)>,
) -> (usize, Vec<String>) {
    let mut tables_indexed = 0usize;
    let mut errors = Vec::new();

    for (dataset_id, outcome) in outcomes {
        match outcome {
            Ok(o) => {
                tables_indexed += o.tables_indexed;
                errors.extend(o.table_errors);
            }
            Err(e) => errors.push(format!("{project_id}.{dataset_id}: {e}")),
        }
    }

    (tables_indexed, errors)
}

/// Index all tables in a single BigQuery dataset.
///
/// Returns a [`DatasetOutcome`] carrying the indexed-table count, every
/// listed table id (readable or not — see `fold_table_outcomes`), and any
/// bounded per-table failures. The `Err` return here is for a table *listing*
/// failure, or a configured `max_tables` cap that stops before the listing
/// ends (KYO-1064); a per-table schema-fetch failure is captured as
/// `TableOutcome::SchemaUnreadable` and a per-table `cache_table` write
/// failure as `TableOutcome::WriteFailed` (KYO-364), both folded into the
/// `Ok` result instead (KYO-324), because the table was still demonstrably
/// listed and must still count toward `seen_table_ids`.
async fn index_dataset_tables(
    params: IndexDatasetParams<'_>,
) -> Result<DatasetOutcome> {
    let IndexDatasetParams {
        client,
        db,
        embedding,
        ctx,
        base_url,
        token_source,
        project_id,
        dataset_id,
        max_tables,
        seen_table_ids,
        enumerated_datasets,
    } = params;
    let tables =
        list_bigquery_tables(client, base_url, token_source, project_id, dataset_id).await?;

    // A configured maximum is a hard cap: stopping at it while more tables
    // exist leaves the listing short and must not be reported complete.
    if let Some(max) = max_tables
        && tables.len() > max
    {
        return Err(kyomi_core::Error::DatasourceConnection(format!(
            "table listing returned {} tables, more than the configured maximum of {max} (the listing stopped short at the cap)",
            tables.len()
        )));
    }

    // KYO-614: the table *listing* call above succeeded and was accepted —
    // this dataset was genuinely enumerated this run, regardless of whether
    // any individual table's schema read or cache write also succeeds below.
    // Recorded only after the cap check above so a rejected/aborted listing
    // never authorises archiving this dataset's cached rows. Recorded as
    // the full `(project_id, dataset_id)` pair (see `ContainerKey`'s doc
    // comment) — BigQuery can index several GCP projects in one datasource
    // run, and two of them can share a dataset name, so `dataset_id` alone
    // is not a unique container identity here.
    enumerated_datasets.insert((project_id.to_string(), dataset_id.to_string()));

    let mut outcomes = Vec::with_capacity(tables.len());

    for table_id in &tables {
        let full_table_id = format!("{project_id}.{dataset_id}.{table_id}");

        // Fetch table schema
        let columns = match get_bigquery_table_schema(
            client,
            base_url,
            token_source,
            project_id,
            dataset_id,
            table_id,
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(
                    table = full_table_id,
                    error = %e,
                    "could not fetch schema, skipping"
                );
                outcomes.push((full_table_id, TableOutcome::SchemaUnreadable(format!("{e}"))));
                continue;
            }
        };

        let outcome = match cache_table(crate::catalog::helpers::CacheTableParams {
            db,
            embedding,
            ctx,
            project_id,
            dataset_id,
            table_name: table_id,
            table_type: "TABLE",
            columns: &columns,
            full_table_id: &full_table_id,
        })
        .await
        {
            Ok(()) => TableOutcome::Indexed,
            Err(e) => {
                warn!(
                    table = full_table_id,
                    error = %e,
                    "failed to cache table"
                );
                TableOutcome::WriteFailed(format!("{e}"))
            }
        };
        outcomes.push((full_table_id, outcome));
    }

    let dataset_label = format!("{project_id}.{dataset_id}");
    let dataset_outcome = fold_table_outcomes(&dataset_label, outcomes);
    seen_table_ids.extend(dataset_outcome.seen_table_ids.iter().cloned());

    // KYO-616: per-container (per-dataset) tables listed/cached/errored —
    // `tables.len()` is the exact listed count (a `max_tables` cap that
    // stopped short returns `Err` above instead of truncating);
    // `tables_errored` is derived from `dataset_outcome.tables_indexed` rather than
    // `table_errors.len()` because the latter is capped
    // (`MAX_TABLE_ERRORS_PER_DATASET`) for the persisted summary, while this
    // count must stay exact.
    log_container_table_summary(
        &ctx.workspace_id,
        &ctx.datasource_config_id,
        "dataset",
        &dataset_label,
        tables.len(),
        dataset_outcome.tables_indexed,
        tables.len() - dataset_outcome.tables_indexed,
    );

    Ok(dataset_outcome)
}

// ─── BigQuery REST API helpers ──────────────────────────────────────────────────

use super::bigquery_rest::{
    extract_column_entry, extract_dataset_id, extract_table_id, MISSING_LIST_KEY_HINT,
};

/// Production BigQuery REST API base URL.
///
/// Every real caller reaches these functions through
/// [`IndexProjectParams::base_url`]/[`IndexDatasetParams::base_url`], both of
/// which are populated from this constant in [`UserDatasetIndexer::index_workspace_catalog`] —
/// so production requests resolve to exactly the same URLs as before this
/// constant existed. It's threaded as a parameter, rather than hardcoded in
/// each function below, so tests can point these functions at a local mock
/// HTTP server instead: `kyomi-auth` has no HTTP-mocking dev-dependency
/// before KYO-623, and a hardcoded host makes the three REST call sites
/// (`list_bigquery_datasets`, `list_bigquery_tables`,
/// `get_bigquery_table_schema`) untestable without a real network call to
/// Google.
pub(crate) const BIGQUERY_API_BASE_URL: &str = "https://bigquery.googleapis.com";

/// List all dataset IDs in a BigQuery project.
///
/// Paginates via `nextPageToken` (KYO-619) and errs, rather than silently
/// returning zero, when a page's `datasets` key is absent — see
/// `bigquery_rest::parse_list_field` for why that distinction matters.
pub async fn list_bigquery_datasets(
    client: &reqwest::Client,
    base_url: &str,
    token_source: &dyn AccessTokenSource,
    project_id: &str,
) -> Result<Vec<String>> {
    let url = format!("{base_url}/bigquery/v2/projects/{project_id}/datasets");

    super::bigquery_rest::paginate(
        "datasets",
        extract_dataset_id,
        Some(MISSING_LIST_KEY_HINT),
        |page_token| async {
            let access_token = token_source.access_token().await?;
            super::bigquery_rest::fetch_bigquery_list_page(
                client,
                &access_token,
                &url,
                page_token,
                "BigQuery datasets list",
            )
            .await
        },
    )
    .await
}

/// List all table IDs in a BigQuery dataset.
///
/// Paginates via `nextPageToken` (KYO-619) and errs, rather than silently
/// returning zero, when a page's `tables` key is absent — see
/// `bigquery_rest::parse_list_field` for why that distinction matters.
pub async fn list_bigquery_tables(
    client: &reqwest::Client,
    base_url: &str,
    token_source: &dyn AccessTokenSource,
    project_id: &str,
    dataset_id: &str,
) -> Result<Vec<String>> {
    let url = format!(
        "{base_url}/bigquery/v2/projects/{project_id}/datasets/{dataset_id}/tables"
    );

    super::bigquery_rest::paginate(
        "tables",
        extract_table_id,
        Some(MISSING_LIST_KEY_HINT),
        |page_token| async {
            let access_token = token_source.access_token().await?;
            super::bigquery_rest::fetch_bigquery_list_page(
                client,
                &access_token,
                &url,
                page_token,
                "BigQuery tables list",
            )
            .await
        },
    )
    .await
}

/// Fetch column schema for a BigQuery table.
///
/// `tables.get` returns a single resource, not a paginated list, so unlike
/// `list_bigquery_datasets`/`list_bigquery_tables` this makes exactly one
/// request. It still routes through `bigquery_rest::parse_list_field` for
/// `schema.fields` so an absent `fields` key errs instead of silently
/// reporting zero columns (KYO-619).
pub async fn get_bigquery_table_schema(
    client: &reqwest::Client,
    base_url: &str,
    token_source: &dyn AccessTokenSource,
    project_id: &str,
    dataset_id: &str,
    table_id: &str,
) -> Result<Vec<ColumnEntry>> {
    let url = format!(
        "{base_url}/bigquery/v2/projects/{project_id}/datasets/{dataset_id}/tables/{table_id}"
    );

    let access_token = token_source.access_token().await?;
    let resp = access_token
        .authorize(client.get(&url))
        .timeout(std::time::Duration::from_secs(30))
        .send()
        .await
        .map_err(|e| {
            kyomi_core::Error::Internal(format!("BigQuery table get failed: {e}"))
        })?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if let Some(error) = super::bigquery_rest::google_adc_rejection(&access_token, status, &body)
        {
            return Err(error);
        }
        return Err(kyomi_core::Error::Internal(format!(
            "BigQuery table get failed (HTTP {status}): {body}"
        )));
    }

    let body: Value = resp.json().await.map_err(|e| {
        kyomi_core::Error::Internal(format!("Failed to parse BigQuery table response: {e}"))
    })?;

    let schema = body.get("schema").ok_or_else(|| {
        kyomi_core::Error::Internal(
            "BigQuery table response missing expected \"schema\" field".to_string(),
        )
    })?;

    super::bigquery_rest::parse_list_field(schema, "fields", extract_column_entry, None)
}

#[cfg(test)]
pub(crate) mod test_tokens {
    use super::{AccessTokenSource, Result};

    /// A token that never changes.
    pub(crate) struct FixedToken(pub(crate) &'static str);

    #[async_trait::async_trait]
    impl AccessTokenSource for FixedToken {
        async fn access_token(&self) -> Result<kyomi_datasource_server::GoogleAccessToken> {
            Ok(kyomi_datasource_server::GoogleAccessToken::without_quota_project(
                self.0.to_string(),
            ))
        }
    }

    /// Hands out `tok-old` for its first request and `tok-new` after that,
    /// like a cached token that runs out partway through a run.
    pub(crate) struct ExpiringToken(std::sync::atomic::AtomicUsize);

    impl ExpiringToken {
        pub(crate) fn new() -> Self {
            Self(std::sync::atomic::AtomicUsize::new(0))
        }
    }

    #[async_trait::async_trait]
    impl AccessTokenSource for ExpiringToken {
        async fn access_token(&self) -> Result<kyomi_datasource_server::GoogleAccessToken> {
            let n = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(kyomi_datasource_server::GoogleAccessToken::without_quota_project(
                if n == 0 { "tok-old" } else { "tok-new" }.to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_table_id_format() {
        let full = format!("{}.{}.{}", "my-project", "my_dataset", "my_table");
        assert_eq!(full, "my-project.my_dataset.my_table");
    }

    // ── fold_dataset_outcomes (KYO-264, updated shape for KYO-324) ────────

    /// An `Ok` dataset outcome carrying only a table count, for tests that
    /// exercise `fold_dataset_outcomes`'s roll-up logic and don't care
    /// about individual table ids or per-table errors.
    fn dataset_ok(tables_indexed: usize) -> Result<DatasetOutcome> {
        Ok(DatasetOutcome {
            tables_indexed,
            seen_table_ids: Vec::new(),
            table_errors: Vec::new(),
            read_errors: Vec::new(),
        })
    }

    fn permission_denied(dataset_id: &str) -> Result<DatasetOutcome> {
        Err(kyomi_core::Error::Internal(format!(
            "BigQuery tables list failed (HTTP 403): permission denied on {dataset_id}"
        )))
    }

    #[test]
    fn all_datasets_ok_sums_counts_with_no_errors() {
        let outcomes = vec![
            ("ds_a".to_string(), dataset_ok(3)),
            ("ds_b".to_string(), dataset_ok(2)),
        ];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);
        assert_eq!(tables_indexed, 5);
        assert!(errors.is_empty());
    }

    /// The KYO-264 headline scenario: IAM allows listing datasets but denies
    /// `bigquery.tables.list` on every one of them. Before the fix,
    /// `index_project_datasets` only `warn!`-logged each of these and
    /// returned `Ok(0)` with an empty error list — indistinguishable from a
    /// project with zero real datasets. This asserts the errors actually
    /// reach the fold's output, and that each is prefixed with enough
    /// context (project + dataset id) to be actionable.
    #[test]
    fn all_datasets_failing_produces_non_empty_errors_and_zero_count() {
        let outcomes = vec![
            ("ds_a".to_string(), permission_denied("ds_a")),
            ("ds_b".to_string(), permission_denied("ds_b")),
        ];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);
        assert_eq!(tables_indexed, 0);
        assert_eq!(errors.len(), 2);
        assert!(
            errors[0].starts_with("proj-1.ds_a: "),
            "expected project+dataset prefix, got: {}",
            errors[0]
        );
        assert!(
            errors[1].starts_with("proj-1.ds_b: "),
            "expected project+dataset prefix, got: {}",
            errors[1]
        );
    }

    #[test]
    fn mixed_outcomes_sum_successes_and_collect_only_failures() {
        let outcomes = vec![
            ("ds_a".to_string(), dataset_ok(4)),
            ("ds_b".to_string(), permission_denied("ds_b")),
        ];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);
        assert_eq!(tables_indexed, 4);
        assert_eq!(errors.len(), 1);
        assert!(errors[0].starts_with("proj-1.ds_b: "));
    }

    /// KYO-324: an `Ok` dataset outcome can itself carry `table_errors` when
    /// the dataset's table *listing* succeeded but individual schema reads
    /// were denied. `fold_dataset_outcomes` must surface those into its
    /// `errors` output exactly like a whole-dataset `Err` does, or a total
    /// schema-fetch denial across one dataset would go unnoticed at the
    /// project level.
    #[test]
    fn ok_dataset_with_table_errors_propagates_into_project_errors() {
        let outcomes = vec![(
            "ds_a".to_string(),
            Ok(DatasetOutcome {
                tables_indexed: 0,
                seen_table_ids: vec!["proj-1.ds_a.t1".to_string()],
                table_errors: vec!["proj-1.ds_a.t1: HTTP 403 permission denied".to_string()],
                read_errors: vec!["proj-1.ds_a.t1: HTTP 403 permission denied".to_string()],
            }),
        )];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);
        assert_eq!(tables_indexed, 0);
        assert_eq!(errors, vec!["proj-1.ds_a.t1: HTTP 403 permission denied"]);
    }

    // ── error propagation end-to-end into resolve_run_outcome (KYO-264) ──
    //
    // These tie `fold_dataset_outcomes`'s output to the same
    // `resolve_run_outcome` call `index_workspace_catalog` makes, proving
    // the fix actually changes the persisted status — not just that errors
    // exist in a vec somewhere. Both scenarios here never list a single
    // table (every dataset failed, or every dataset was empty), so
    // `seen_any_table` is `false`.

    #[test]
    fn errored_and_empty_resolves_to_failed_with_non_generic_reason() {
        let outcomes = vec![
            ("ds_a".to_string(), permission_denied("ds_a")),
            ("ds_b".to_string(), permission_denied("ds_b")),
        ];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);

        let run_outcome = resolve_run_outcome(false, tables_indexed, &errors);
        assert_eq!(run_outcome.status, "failed");
        let reason = run_outcome
            .failure_reason
            .expect("failed status must carry a reason");
        assert_ne!(
            reason, "No tables discovered — existing catalog preserved",
            "reason must be the real per-dataset error, not the generic result message"
        );
        assert!(reason.contains("proj-1.ds_a"));
        assert!(reason.contains("permission denied"));
    }

    #[test]
    fn accessible_but_genuinely_empty_resolves_to_idle() {
        let outcomes = vec![
            ("ds_a".to_string(), dataset_ok(0)),
            ("ds_b".to_string(), dataset_ok(0)),
        ];
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);

        let run_outcome = resolve_run_outcome(false, tables_indexed, &errors);
        assert_eq!(
            run_outcome.status, "idle",
            "datasets that were listed fine and are genuinely empty must not report failed"
        );
        assert_eq!(run_outcome.failure_reason, None);
    }

    /// KYO-622: this module's counterpart to the SQL-template
    /// path's `three_reachable_empty_*_refreshes_do_not_archive_via_liveness_gc`
    /// regression test (`catalog::traits`).
    ///
    /// Driving the real `UserDatasetIndexer::index_workspace_catalog` entry
    /// point end-to-end for the same "reachable but empty" scenario is NOT
    /// practical here, unlike the other two indexers: `SQLCatalogIndexer` is
    /// an injectable trait (see `MockAlwaysEmptyIndexer` in
    /// `catalog::traits`'s tests), but `index_project_datasets` calls the
    /// real `https://bigquery.googleapis.com` REST API through a hardcoded
    /// `reqwest::Client` with no seam to substitute a canned empty response.
    /// This crate's `[dev-dependencies]` (`crates/kyomi-auth/Cargo.toml`)
    /// carry no HTTP-mocking crate — the same gap `apply_container_coverage`'s
    /// own doc comment in `catalog::helpers` already notes ("no
    /// HTTP-mocking seam ... no such dependency exists in this crate").
    /// Manufacturing the zero-errors precondition here would require either
    /// a live call to Google's real API (non-deterministic, an external
    /// dependency no unit test should have) or a new mocking
    /// dependency/seam — both out of scope for this fix. Stated explicitly
    /// rather than substituted silently.
    ///
    /// What this test instead pins is the one piece of the call site that
    /// can regress independently of the HTTP layer: this module's
    /// `resolve_run_outcome` wrapper — the exact function
    /// `index_workspace_catalog` calls to produce `outcome` — must resolve
    /// `archive: false` for the exact untrustworthy-zero shape the KYO-622
    /// fix's `run_complete = errors.is_empty() && outcome.archive` depends
    /// on: zero datasets listed, zero errors.
    /// `accessible_but_genuinely_empty_resolves_to_idle` above already
    /// exercises this exact input through `status`; this extends it to
    /// `archive`, since `archive` — not `status` — is the field the
    /// KYO-622 fix actually reads. This does NOT prove the call site's `&&`
    /// itself hasn't regressed back to `errors.is_empty()` alone — only an
    /// end-to-end test could show that — so it is a partial substitute, not
    /// equivalent coverage to the other two indexers' tests.
    #[test]
    fn untrustworthy_zero_resolves_archive_false_for_liveness_gc_gate() {
        let outcomes: Vec<(String, Result<DatasetOutcome>)> = Vec::new();
        let (tables_indexed, errors) = fold_dataset_outcomes("proj-1", outcomes);

        let run_outcome = resolve_run_outcome(false, tables_indexed, &errors);
        assert!(
            !run_outcome.archive,
            "zero datasets listed with zero errors is the untrustworthy zero the KYO-622 \
             liveness GC's run_complete gate must never treat as a complete run"
        );
    }

    // `fold_table_outcomes` / `TableOutcome` / `DatasetOutcome` /
    // `MAX_TABLE_ERRORS_PER_DATASET` themselves — and the pure fold tests
    // that exercise them directly — moved to `catalog::helpers` (KYO-365),
    // which `bigquery_public.rs` now shares. `schema_denied`/`write_failed`
    // stay here as tiny fixture builders for the `resolve_run_outcome`
    // end-to-end tests below, which are specific to this module (public
    // dataset indexing has no `resolve_run_outcome` — no archiving to
    // decide — so there is nothing there to share).

    fn schema_denied(table: &str) -> TableOutcome {
        TableOutcome::SchemaUnreadable(format!("HTTP 403: permission denied reading {table}"))
    }

    /// A `cache_table` write failure (KYO-364) — the schema read succeeded,
    /// but the catalog write itself (existing-row lookup, UPDATE, INSERT, or
    /// embedding generation/storage) returned `Err`.
    fn write_failed(table: &str) -> TableOutcome {
        TableOutcome::WriteFailed(format!("failed to insert cache entry for {table}: db closed"))
    }

    // ── end-to-end through resolve_run_outcome (KYO-324 acceptance) ───────
    //
    // These run `fold_table_outcomes`'s output through `resolve_run_outcome`
    // — the exact function `index_workspace_catalog` calls — rather than
    // re-deriving `nothing_listed` / `nothing_usable` / the
    // `resolve_final_status` call inline. That is deliberate: a test that
    // re-derives the production decision instead of calling it still passes
    // if someone reverts `index_workspace_catalog`'s call site back to the
    // pre-fix predicate, which is exactly the KYO-324 regression. Routing
    // through `resolve_run_outcome` means a mutation to that function's
    // predicates is what fails these tests, not a mutation to a copy living
    // in the test body.
    //
    // Four cases, matching `resolve_run_outcome`'s full input matrix as
    // reachable through `fold_table_outcomes`:
    //   seen_any_table | tables_indexed | errors     | archive | status | error_message
    //   false          | 0              | empty      | false   | idle   | Some("No tables discovered...")
    //   true            | 0              | non-empty | true    | failed | Some("Tables were listed but none could be indexed...")
    //   true            | >0             | non-empty | true    | idle   | None
    // (seen_any_table=false with non-empty errors is exercised indirectly —
    // it can only arise from a whole-project listing failure, not from
    // `fold_table_outcomes`, so it isn't representable via this fixture.)
    //
    // This enumeration is now exhaustive over `fold_table_outcomes`'s output
    // (KYO-364). Before this ticket, a fifth, buggy state was reachable:
    // `seen_any_table = true, tables_indexed == 0, errors == empty` — every
    // table listed, every `cache_table` write failing, but `TableOutcome::
    // NotCached` contributed nothing to `table_errors`, so `resolve_run_outcome`
    // resolved it to `"idle"` (the headline KYO-364 bug). With `NotCached`
    // removed and every failing `TableOutcome` (`SchemaUnreadable` and
    // `WriteFailed` alike) contributing to `table_errors`, that state can no
    // longer be produced by `fold_table_outcomes` — `tables_indexed == 0`
    // with `seen_any_table == true` now always carries non-empty `errors`,
    // landing on row two above. `all_tables_listed_all_writes_failed_resolves_to_failed`
    // below exercises exactly the scenario that used to hit the missing row.

    /// AC1: every table listed, every schema fetch denied ⇒ `"failed"` with
    /// a reason naming the underlying error (not the generic message), and
    /// archiving must still run.
    #[test]
    fn all_tables_listed_all_schemas_denied_resolves_to_failed() {
        let table_ids = ["proj-1.ds_a.t1", "proj-1.ds_a.t2"];
        let outcomes: Vec<(String, TableOutcome)> = table_ids
            .iter()
            .map(|t| (t.to_string(), schema_denied(t)))
            .collect();
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            run_outcome.archive,
            "tables were listed — archiving must still run"
        );
        assert_eq!(run_outcome.status, "failed");
        assert_eq!(
            run_outcome.error_message.as_deref(),
            Some(
                "Tables were listed but none could be indexed — existing catalog preserved for the tables still present"
            )
        );
        let reason = run_outcome
            .failure_reason
            .expect("failed status must carry a reason");
        assert_ne!(
            reason, "No tables discovered — existing catalog preserved",
            "reason must name the real schema-fetch error, not the generic empty-discovery message"
        );
        assert!(reason.contains("proj-1.ds_a.t1"));
        assert!(reason.contains("permission denied"));
    }

    // ── KYO-364: cache_table write failures ────────────────────────────
    //
    // These mirror the KYO-324 suite above but exercise `TableOutcome::
    // WriteFailed` instead of `SchemaUnreadable` — the state that used to be
    // `TableOutcome::NotCached`, a bare `false` with no attached reason that
    // contributed nothing to `table_errors`. Before this ticket, a run where
    // every table was listed fine, every schema read succeeded, but every
    // `cache_table` write failed produced `seen_any_table = true,
    // tables_indexed = 0, errors = []`, which `resolve_run_outcome` resolved
    // to `"idle"` — a silent success indistinguishable from a healthy run
    // with zero tables. This is the fourth variant of the KYO-126/KYO-264/
    // KYO-324 family, on the catalog *write* path this time.

    /// Criterion 1 (headline): every table listed, every schema read OK,
    /// every `cache_table` write failing ⇒ `"failed"` with a reason naming
    /// the real underlying write error — not the generic empty-discovery
    /// message — and archiving must still run.
    #[test]
    fn all_tables_listed_all_writes_failed_resolves_to_failed() {
        let table_ids = ["proj-1.ds_a.t1", "proj-1.ds_a.t2"];
        let outcomes: Vec<(String, TableOutcome)> = table_ids
            .iter()
            .map(|t| (t.to_string(), write_failed(t)))
            .collect();
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        assert!(seen_any_table, "every table was listed");
        assert_eq!(dataset_outcome.tables_indexed, 0);
        assert!(
            !dataset_outcome.table_errors.is_empty(),
            "write failures must reach table_errors — this is the exact KYO-364 bug"
        );

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            run_outcome.archive,
            "tables were listed — archiving must still run"
        );
        assert_eq!(run_outcome.status, "failed");
        let reason = run_outcome
            .failure_reason
            .expect("failed status must carry a reason");
        assert_ne!(
            reason, "No tables discovered — existing catalog preserved",
            "reason must name the real cache_table write error, not the generic message"
        );
        assert!(
            reason.contains("proj-1.ds_a.t1"),
            "reason must name the failing table, got: {reason}"
        );
        assert!(
            reason.contains("failed to insert cache entry"),
            "reason must contain the real underlying cache_table error text, got: {reason}"
        );
    }

    /// Criterion 2 (partial): some tables cache_table-succeed, some
    /// cache_table-fail ⇒ status stays `"idle"` and the write failure is
    /// still present in `table_errors` (which the real caller folds into
    /// `CatalogIndexResult::errors`).
    #[test]
    fn partial_write_failure_resolves_to_idle_with_errors_still_surfaced() {
        let outcomes = vec![
            ("proj-1.ds_a.t1".to_string(), TableOutcome::Indexed),
            ("proj-1.ds_a.t2".to_string(), write_failed("proj-1.ds_a.t2")),
        ];
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            run_outcome.archive,
            "one table indexed successfully — archiving must run"
        );
        assert_eq!(
            run_outcome.status, "idle",
            "partial success must not be reported as failed"
        );
        assert_eq!(run_outcome.failure_reason, None);
        assert_eq!(
            dataset_outcome.table_errors.len(),
            1,
            "the write failure must still be present for CatalogIndexResult::errors"
        );
        assert!(dataset_outcome.table_errors[0].starts_with("proj-1.ds_a.t2: "));
    }

    /// Criterion 3 (archiving invariant): an all-write-failed dataset must
    /// still return EVERY listed table id in `seen_table_ids` — the
    /// archiving invariant this whole family of fixes protects, since a
    /// table whose write failed was still demonstrably present in the
    /// datasource and must not be evicted. `resolve_run_outcome` must still
    /// report `archive: true`.
    #[test]
    fn all_write_failed_still_populates_seen_table_ids_completely_and_archives() {
        let table_ids = ["proj-1.ds_a.t1", "proj-1.ds_a.t2", "proj-1.ds_a.t3"];
        let outcomes: Vec<(String, TableOutcome)> = table_ids
            .iter()
            .map(|t| (t.to_string(), write_failed(t)))
            .collect();
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);

        let expected: HashSet<String> = table_ids.iter().map(|t| t.to_string()).collect();
        let actual: HashSet<String> = dataset_outcome.seen_table_ids.iter().cloned().collect();
        assert_eq!(
            actual, expected,
            "every listed table must appear in seen_table_ids even when its cache_table write failed"
        );
        assert_eq!(dataset_outcome.seen_table_ids.len(), table_ids.len());

        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();
        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );
        assert!(
            run_outcome.archive,
            "tables were listed, so archiving must run and use the full seen_table_ids set"
        );
    }

    /// AC2: some tables indexed, some schema fetches failed ⇒ still
    /// `"idle"` (partial success), with no failure reason or caller-facing
    /// error message — the schema-fetch failure itself still lives in
    /// `dataset_outcome.table_errors`, which the real caller folds into
    /// `CatalogIndexResult::errors` separately from `RunOutcome`.
    #[test]
    fn partial_success_resolves_to_idle_with_errors_still_surfaced() {
        let outcomes = vec![
            ("proj-1.ds_a.t1".to_string(), TableOutcome::Indexed),
            ("proj-1.ds_a.t2".to_string(), schema_denied("proj-1.ds_a.t2")),
        ];
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            run_outcome.archive,
            "one table indexed successfully — archiving must run"
        );
        assert_eq!(
            run_outcome.status, "idle",
            "partial success must not be reported as failed"
        );
        assert_eq!(run_outcome.failure_reason, None);
        assert_eq!(run_outcome.error_message, None);
        assert_eq!(
            dataset_outcome.table_errors.len(),
            1,
            "the schema-fetch failure must still be present for CatalogIndexResult::errors"
        );
        assert!(dataset_outcome.table_errors[0].starts_with("proj-1.ds_a.t2: "));
    }

    /// AC3 regression, tied directly to `resolve_run_outcome`'s `archive`
    /// field: when every table's schema fetch is denied, `seen_table_ids`
    /// (which `archive_missing_tables` is keyed on) must still contain
    /// every table that was listed, and `resolve_run_outcome` must still
    /// report `archive: true` — so the existing cached catalog is not
    /// archived.
    #[test]
    fn all_schema_denied_does_not_starve_archiving_of_seen_ids() {
        let table_ids = ["proj-1.ds_a.t1", "proj-1.ds_a.t2", "proj-1.ds_a.t3"];
        let outcomes: Vec<(String, TableOutcome)> = table_ids
            .iter()
            .map(|t| (t.to_string(), schema_denied(t)))
            .collect();
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", outcomes);
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            run_outcome.archive,
            "tables were listed, so archiving must run and use the full seen_table_ids set"
        );
        let seen_table_ids: HashSet<String> = dataset_outcome.seen_table_ids.iter().cloned().collect();
        for t in &table_ids {
            assert!(
                seen_table_ids.contains(*t),
                "{t} must be present so archive_missing_tables does not evict it"
            );
        }
    }

    /// The fourth row of `resolve_run_outcome`'s matrix: a genuinely empty
    /// run — nothing was ever listed (e.g. a dataset with zero tables) and
    /// nothing failed outright. Archiving must be skipped (there is no
    /// positive evidence of tables to archive against) and the status must
    /// be `"idle"`, not `"failed"` — an empty-but-accessible dataset is not
    /// an error, even though the caller still gets an informational
    /// `error_message` back so `CatalogIndexResult` reflects that nothing
    /// was indexed this run.
    #[test]
    fn genuinely_empty_run_skips_archiving_and_resolves_to_idle() {
        let dataset_outcome = fold_table_outcomes("proj-1.ds_a", Vec::new());
        let seen_any_table = !dataset_outcome.seen_table_ids.is_empty();

        let run_outcome = resolve_run_outcome(
            seen_any_table,
            dataset_outcome.tables_indexed,
            &dataset_outcome.table_errors,
        );

        assert!(
            !run_outcome.archive,
            "nothing was ever listed — archiving must be skipped"
        );
        assert_eq!(run_outcome.status, "idle");
        assert_eq!(run_outcome.failure_reason, None);
        assert_eq!(
            run_outcome.error_message.as_deref(),
            Some("No tables discovered — existing catalog preserved")
        );
    }

    // ── ArchiveScope keyed by (project_id, dataset_id) (KYO-614 follow-up) ──
    //
    // A single datasource can index several GCP projects in one run
    // (`catalog_projects` / `ConfiguredProjectScope::Explicit`, see
    // `kyomi_agent::catalog::indexers::bigquery`), and two of them sharing a
    // dataset name is a routine dev/prod convention, not an edge case. These
    // tests are DB-backed — calling `archive_missing_tables` and
    // `check_container_coverage` directly, the same shared helpers
    // `index_workspace_catalog` calls — rather than end-to-end through the
    // real BigQuery REST client: that boundary (no HTTP-mocking dependency
    // in this crate) is about the REST client itself, not about these
    // helpers, which take plain Rust values.

    /// Seeds one BigQuery-shaped datasource with cache rows across possibly
    /// multiple GCP projects. `rows` is `(project_id, dataset_id, table_id)`
    /// triples, all inserted non-archived.
    async fn seed_multi_project_fixture(
        sq: &sqlx::SqlitePool,
        suffix: &str,
        rows: &[(&str, &str, &str)],
    ) -> (String, String) {
        let user_id = format!("u-mp-{suffix}");
        let workspace_id = format!("ws-mp-{suffix}");
        let datasource_config_id = format!("ds-mp-{suffix}");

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
             VALUES (?, ?, 'DS', 'bigquery', ?)",
        )
        .bind(&datasource_config_id)
        .bind(&workspace_id)
        .bind(format!("ds-{suffix}"))
        .execute(sq)
        .await
        .expect("insert datasource_config");

        for (project_id, dataset_id, table_id) in rows {
            sqlx::query(
                r#"
                INSERT INTO datasource_table_cache
                    (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived)
                VALUES (?, ?, ?, ?, ?, '{}', 0)
                "#,
            )
            .bind(&workspace_id)
            .bind(&datasource_config_id)
            .bind(*project_id)
            .bind(*dataset_id)
            .bind(*table_id)
            .execute(sq)
            .await
            .expect("seed cache row");
        }

        (workspace_id, datasource_config_id)
    }

    async fn row_archived(
        sq: &sqlx::SqlitePool,
        datasource_config_id: &str,
        project_id: &str,
        dataset_id: &str,
        table_id: &str,
    ) -> bool {
        let is_archived: i64 = sqlx::query_scalar(
            "SELECT is_archived FROM datasource_table_cache \
             WHERE datasource_config_id = ? AND project_id = ? AND dataset_id = ? AND table_id = ?",
        )
        .bind(datasource_config_id)
        .bind(project_id)
        .bind(dataset_id)
        .bind(table_id)
        .fetch_one(sq)
        .await
        .expect("read archival state");
        is_archived != 0
    }

    /// Headline regression: `acme-dev` and `acme-prod` both have a dataset
    /// named `analytics` — a routine dev/prod convention. This run
    /// enumerates only `acme-dev.analytics` (e.g. `acme-prod` failed this
    /// run, the existing `Err(e) => { ...; errors.push(...) }` branch in
    /// `index_workspace_catalog`, so none of its datasets were ever listed).
    /// Before keying `ArchiveScope::Containers` by the full
    /// `(project_id, dataset_id)` pair, the scope filter matched on bare
    /// `dataset_id` alone, so `acme-prod.analytics`'s cached rows would pass
    /// the filter, fail the (also project-blind) `seen_table_ids` check, and
    /// be archived — the exact KYO-614 defect, arriving on the project axis
    /// instead of the dataset axis.
    #[tokio::test]
    async fn subset_enumeration_across_projects_preserves_other_projects_shared_dataset_name() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!("expected sqlite pool");
        };
        let (workspace_id, ds) = seed_multi_project_fixture(
            sq,
            "sharedname",
            &[
                ("acme-dev", "analytics", "t1"),
                ("acme-prod", "analytics", "t1"),
            ],
        )
        .await;

        // Only acme-dev.analytics was enumerated this run — acme-prod
        // failed outright and contributed nothing to `enumerated_datasets`.
        let scope = ArchiveScope::Containers(HashSet::from([(
            "acme-dev".to_string(),
            "analytics".to_string(),
        )]));
        // Nothing was found in acme-dev.analytics this run either — a real
        // deletion within the one project that WAS enumerated.
        let seen_table_ids = HashSet::new();

        let archived = archive_missing_tables(&db, &workspace_id, &ds, &scope, &seen_table_ids, 0)
            .await
            .expect("archive_missing_tables");

        assert_eq!(
            archived,
            vec!["acme-dev.analytics.t1".to_string()],
            "only the enumerated project's dataset may be archived"
        );
        assert!(
            !row_archived(sq, &ds, "acme-prod", "analytics", "t1").await,
            "acme-prod.analytics was never enumerated this run (acme-prod failed outright) — \
             its row must be untouched even though acme-dev's same-named dataset was \
             enumerated and archived from"
        );
    }

    /// `check_container_coverage`'s live-container count must not collapse
    /// `acme-dev.analytics` and `acme-prod.analytics` into a single entry —
    /// a bare `SELECT DISTINCT dataset_id` would under-count `live_count` as
    /// 1 instead of 2, masking a multi-project shortfall from the
    /// material-shortfall check entirely.
    #[tokio::test]
    async fn coverage_check_counts_same_named_datasets_in_different_projects_separately() {
        let db = DbPool::connect("sqlite::memory:")
            .await
            .expect("connect in-memory sqlite");
        let (workspace_id, ds) = {
            let DbPool::Sqlite(sq) = &db else {
                unreachable!("expected sqlite pool");
            };
            seed_multi_project_fixture(
                sq,
                "covsharedname",
                &[
                    ("acme-dev", "analytics", "t1"),
                    ("acme-prod", "analytics", "t1"),
                ],
            )
            .await
        };

        let coverage = check_container_coverage(&db, &workspace_id, &ds, &HashSet::new())
            .await
            .expect("check_container_coverage");

        let warning = coverage.warning.expect("warning must be present");
        assert!(
            warning.contains("0 of 2"),
            "acme-dev.analytics and acme-prod.analytics must count as two distinct live \
             containers, not one — got: {warning}"
        );
        assert!(
            coverage.material,
            "enumerating 0 of 2 live containers must be material"
        );
    }
    #[test]
    fn incomplete_reads_force_the_failed_error_state() {
        let mut outcome = resolve_run_outcome(true, 1, &[]);
        assert_eq!(outcome.status, "idle");
        assert_eq!(outcome.error_message, None);

        mark_outcome_incomplete(
            &mut outcome,
            &["proj-1.ds_a.t2: HTTP 403 permission denied".to_string()],
        );

        assert_eq!(
            outcome.status, "failed",
            "any failed listing/column read must not resolve to idle/completed"
        );
        assert!(
            outcome
                .failure_reason
                .as_deref()
                .is_some_and(|r| r.contains("t2") && r.contains("permission denied"))
        );
        assert!(
            outcome
                .error_message
                .as_deref()
                .is_some_and(|m| m.contains("t2") && m.contains("permission denied")),
            "the returned CatalogIndexResult must be error(..) with the failed read, not completed(..)"
        );
    }

    #[test]
    fn collect_read_errors_covers_dataset_listing_and_table_schema_failures() {
        let outcomes = vec![
            (
                "ds_ok".to_string(),
                Ok(DatasetOutcome {
                    tables_indexed: 1,
                    seen_table_ids: vec!["proj-1.ds_ok.t1".to_string()],
                    table_errors: vec!["proj-1.ds_ok.t2: HTTP 403 denied".to_string()],
                    read_errors: vec!["proj-1.ds_ok.t2: HTTP 403 denied".to_string()],
                }),
            ),
            ("ds_denied".to_string(), permission_denied("ds_denied")),
        ];

        let read_errors = collect_read_errors("proj-1", &outcomes);
        assert_eq!(read_errors.len(), 2, "got: {read_errors:?}");
        assert!(read_errors.iter().any(|e| e.contains("proj-1.ds_ok.t2")));
        assert!(read_errors.iter().any(|e| e.contains("proj-1.ds_denied")));
    }

    #[test]
    fn partial_error_result_preserves_indexed_and_archived_counts() {
        let result = catalog_error_result(
            "some listing failed",
            1199,
            2,
            vec!["some listing failed".to_string()],
        );
        assert_eq!(result.status, "error");
        assert_eq!(
            result.tables_indexed, 1199,
            "a partial error run must not report zero indexed tables"
        );
        assert_eq!(
            result.tables_archived, 2,
            "a partial error run must not report zero archived tables"
        );
        assert_eq!(
            result.errors,
            Some(vec!["some listing failed".to_string()])
        );

        let empty_errors = catalog_error_result("nothing discovered", 0, 0, Vec::new());
        assert_eq!(empty_errors.status, "error");
        assert_eq!(
            empty_errors.errors,
            Some(vec!["nothing discovered".to_string()]),
            "with no per-run errors the message itself remains the error"
        );
    }

}

// ─── HTTP boundary tests for the BigQuery REST client (KYO-623) ────────────
//
// `bigquery_rest.rs`'s own `mod tests` cover the *parsing* layer via an
// injected fetcher closure — no HTTP, no `reqwest::Client`, no base URL.
// These tests are the layer above that: real requests over the wire (via
// `wiremock`, this crate's first HTTP-mocking dev-dependency — KYO-623) to
// the three `pub` functions this file exposes
// (`list_bigquery_datasets`/`list_bigquery_tables`/`get_bigquery_table_schema`),
// proving the URL each one builds, the `Authorization` header each one
// sends, and that a real `reqwest` round trip integrates correctly with the
// parsing `bigquery_rest.rs` already covers — not re-testing that parsing
// logic itself.
//
// `base_url` is threaded through `IndexProjectParams`/`IndexDatasetParams`
// (see their doc comments) specifically so these tests never reach
// `bigquery.googleapis.com` — every test here points at a local
// `wiremock::MockServer` instead, so the suite runs fully offline.
#[cfg(test)]
mod http_boundary {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{bearer_token, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::test_tokens::{ExpiringToken, FixedToken};

    /// Seed the minimum `users`/`workspaces`/`datasource_configs` rows an
    /// `IndexerContext` needs so `cache_table` (invoked by
    /// `index_dataset_tables` for every listed table) can write a real row.
    /// Mirrors `mod tests`'s own `seed_multi_project_fixture`, kept as a
    /// separate (smaller) copy here rather than sharing it, since this
    /// module only ever needs one container's worth of context, not the
    /// multi-project fixture that module's `ArchiveScope` tests need.
    async fn seed_ctx(sq: &sqlx::SqlitePool, suffix: &str) -> IndexerContext {
        let user_id = format!("u-http-{suffix}");
        let workspace_id = format!("ws-http-{suffix}");
        let datasource_config_id = format!("ds-http-{suffix}");

        sqlx::query("INSERT INTO users (user_id, email) VALUES (?, ?)")
            .bind(&user_id)
            .bind(format!("{user_id}@test.local"))
            .execute(sq)
            .await
            .expect("insert user");
        sqlx::query(
            "INSERT INTO workspaces (workspace_id, name, owner_user_id) VALUES (?, 'WS', ?)",
        )
        .bind(&workspace_id)
        .bind(&user_id)
        .execute(sq)
        .await
        .expect("insert workspace");
        sqlx::query(
            "INSERT INTO datasource_configs (id, workspace_id, name, datasource_type, slug) \
             VALUES (?, ?, 'DS', 'bigquery', ?)",
        )
        .bind(&datasource_config_id)
        .bind(&workspace_id)
        .bind(format!("ds-{suffix}"))
        .execute(sq)
        .await
        .expect("insert datasource_config");

        IndexerContext {
            connection_type: "direct".to_string(),
            workspace_id,
            datasource_config_id,
            connection_config: serde_json::json!({}),
            encryption_key: Arc::new([0u8; 32]),
            deployment: kyomi_core::datasource_registry::Deployment::SelfHosted,
            managed_datasource: None,
        }
    }

    // ── list_bigquery_datasets ──────────────────────────────────────────

    #[tokio::test]
    async fn datasets_populated_response_is_ok_with_entries_correct_path_and_bearer_token() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(bearer_token("tok-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kind": "bigquery#datasetList",
                "datasets": [
                    {"datasetReference": {"datasetId": "ds_a"}},
                    {"datasetReference": {"datasetId": "ds_b"}},
                ],
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1").await;

        assert_eq!(result.unwrap(), vec!["ds_a".to_string(), "ds_b".to_string()]);

        let requests = mock_server.received_requests().await.expect("request recording enabled");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].url.path(), "/bigquery/v2/projects/proj-1/datasets");
        assert_eq!(
            requests[0].headers.get("authorization").map(|v| v.to_str().unwrap()),
            Some("Bearer tok-123"),
            "the access token must be sent as a Bearer Authorization header"
        );
        assert!(
            requests[0].headers.get("x-goog-user-project").is_none(),
            "a token with no quota project (every non-adc mode) must not send \
             x-goog-user-project; existing modes' requests are unchanged (KYO-1019)"
        );
    }

    /// The exact KYO-619 shape, proven at the real HTTP boundary this time
    /// (`bigquery_rest.rs::datasets_key_absent_is_err` proves it at the
    /// parsing layer): a 200 whose body never mentions "datasets" must not
    /// be read as zero datasets.
    #[tokio::test]
    async fn datasets_200_with_missing_key_is_err_not_empty() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kind": "bigquery#datasetList",
                "etag": "1B2M2Y8AsgTpgAmY7PhCfg==",
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1").await;

        assert!(
            result.is_err(),
            "a real 200 response with the \"datasets\" key entirely absent must not be \
             read as zero datasets — this is the exact KYO-619 production incident"
        );
    }

    #[tokio::test]
    async fn datasets_200_with_empty_array_is_ok_empty() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kind": "bigquery#datasetList",
                "datasets": [],
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1").await;

        assert_eq!(
            result.unwrap(),
            Vec::<String>::new(),
            "a present-but-empty \"datasets\" array is a genuinely empty, accessible project"
        );
    }

    #[tokio::test]
    async fn datasets_401_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid credentials"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"), "got: {err}");
    }

    #[tokio::test]
    async fn datasets_403_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .respond_with(ResponseTemplate::new(403).set_body_string("permission denied"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "got: {err}");
    }

    #[tokio::test]
    async fn datasets_malformed_non_json_body_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not valid json {"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1").await;
        assert!(result.is_err(), "a non-JSON body must not be silently swallowed");
    }

    /// Drives a real two-page HTTP exchange end to end and proves the page
    /// token the first page hands back is what actually gets sent on the
    /// second request — `bigquery_rest.rs::multi_page_returns_every_entry_and_terminates`
    /// proves the same loop against an in-memory fetcher closure; this
    /// proves the real `reqwest` request carries the token as a query
    /// parameter.
    #[tokio::test]
    async fn datasets_paginates_across_a_real_two_page_http_exchange() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [{"datasetReference": {"datasetId": "ds_a"}}],
                "nextPageToken": "page-2",
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(query_param("pageToken", "page-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [{"datasetReference": {"datasetId": "ds_b"}}],
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result = list_bigquery_datasets(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1").await;

        assert_eq!(result.unwrap(), vec!["ds_a".to_string(), "ds_b".to_string()]);

        let requests = mock_server.received_requests().await.expect("request recording enabled");
        assert_eq!(requests.len(), 2, "exactly two HTTP requests, one per page");
        assert!(
            requests[1].url.query_pairs().any(|(k, v)| k == "pageToken" && v == "page-2"),
            "the second request must actually carry the token the first page returned"
        );
    }

    // ── list_bigquery_tables ─────────────────────────────────────────────

    #[tokio::test]
    async fn tables_populated_response_is_ok_with_entries_correct_path_and_bearer_token() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .and(bearer_token("tok-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [
                    {"tableReference": {"tableId": "t1"}},
                    {"tableReference": {"tableId": "t2"}},
                ],
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a").await;

        assert_eq!(result.unwrap(), vec!["t1".to_string(), "t2".to_string()]);

        let requests = mock_server.received_requests().await.expect("request recording enabled");
        assert_eq!(requests[0].url.path(), "/bigquery/v2/projects/proj-1/datasets/ds_a/tables");
    }

    #[tokio::test]
    async fn tables_200_with_missing_key_is_err_not_empty() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "kind": "bigquery#tableList",
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a").await;
        assert!(
            result.is_err(),
            "a real 200 response with the \"tables\" key entirely absent must not be \
             read as zero tables"
        );
    }

    #[tokio::test]
    async fn tables_200_with_empty_array_is_ok_empty() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"tables": []})))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a").await;
        assert_eq!(result.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn tables_401_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid credentials"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err = list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"), "got: {err}");
    }

    #[tokio::test]
    async fn tables_403_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(403).set_body_string("permission denied"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err = list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"), "got: {err}");
    }

    #[tokio::test]
    async fn tables_malformed_non_json_body_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<not json at all>"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn tables_paginates_across_a_real_two_page_http_exchange() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .and(query_param_is_missing("pageToken"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{"tableReference": {"tableId": "t1"}}],
                "nextPageToken": "page-2",
            })))
            .expect(1)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .and(query_param("pageToken", "page-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{"tableReference": {"tableId": "t2"}}],
            })))
            .expect(1)
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            list_bigquery_tables(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a").await;

        assert_eq!(result.unwrap(), vec!["t1".to_string(), "t2".to_string()]);
        let requests = mock_server.received_requests().await.expect("request recording enabled");
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1].url.query_pairs().any(|(k, v)| k == "pageToken" && v == "page-2"),
            "the second request must carry the token the first page returned"
        );
    }

    // ── get_bigquery_table_schema ────────────────────────────────────────

    #[tokio::test]
    async fn schema_populated_response_is_ok_with_entries_correct_path_and_bearer_token() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .and(bearer_token("tok-123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schema": {
                    "fields": [
                        {"name": "id", "type": "INTEGER"},
                        {"name": "name", "type": "STRING", "description": "the name"},
                    ],
                },
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].name, "id");
        assert_eq!(result[0].col_type.as_deref(), Some("INTEGER"));
        assert_eq!(result[1].name, "name");
        assert_eq!(result[1].description.as_deref(), Some("the name"));

        let requests = mock_server.received_requests().await.expect("request recording enabled");
        assert_eq!(
            requests.len(),
            1,
            "tables.get is a single-resource read, not paginated — exactly one request"
        );
        assert_eq!(requests[0].url.path(), "/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1");
    }

    #[tokio::test]
    async fn schema_200_with_schema_key_entirely_absent_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"kind": "bigquery#table"})))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap_err();
        assert!(err.to_string().contains("schema"), "got: {err}");
    }

    /// `schema` is present but `fields` is absent — routes through
    /// `parse_list_field`'s absent-key branch with `missing_key_hint: None`
    /// (unlike the two listing endpoints, which pass
    /// `Some(MISSING_LIST_KEY_HINT)`): a preceding `tables.get` already
    /// proved access, so the "likely no access" hint would mislead here.
    #[tokio::test]
    async fn schema_present_but_fields_key_absent_is_err_without_the_access_hint() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"schema": {}})))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap_err();
        assert!(err.to_string().contains("fields"), "got: {err}");
        assert!(
            !err.to_string().contains("access"),
            "a missing \"fields\" key after a successful tables.get must not fabricate an \
             access-denial hint, got: {err}"
        );
    }

    #[tokio::test]
    async fn schema_present_but_fields_empty_is_ok_empty() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schema": {"fields": []},
            })))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap();
        assert!(result.is_empty());
    }

    #[tokio::test]
    async fn schema_401_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(401).set_body_string("invalid credentials"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap_err();
        assert!(err.to_string().contains("401"), "got: {err}");
    }

    #[tokio::test]
    async fn schema_403_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(403).set_body_string("permission denied"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let err =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await
                .unwrap_err();
        assert!(err.to_string().contains("403"), "got: {err}");
    }

    #[tokio::test]
    async fn schema_malformed_non_json_body_is_err() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not json"))
            .mount(&mock_server)
            .await;

        let client = reqwest::Client::new();
        let result =
            get_bigquery_table_schema(&client, &mock_server.uri(), &FixedToken("tok-123"), "proj-1", "ds_a", "t1")
                .await;
        assert!(result.is_err());
    }

    // ── KYO-614: enumerated_datasets accumulator (index_dataset_tables) ──

    /// Headline KYO-614 acceptance: a successful table listing must record
    /// `(project_id, dataset_id)` as enumerated, driven through
    /// `index_dataset_tables` against a real mocked HTTP exchange and a real
    /// in-memory DB + a real, non-stubbed `EmbeddingService` (KYO-623
    /// explicitly forbids stubbing this to make the test green) — rather
    /// than by re-deriving the accumulator's update in the test body.
    #[tokio::test]
    async fn kyo614_successful_table_listing_populates_enumerated_datasets() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{"tableReference": {"tableId": "t1"}}],
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schema": {"fields": [{"name": "id", "type": "INTEGER"}]},
            })))
            .mount(&mock_server)
            .await;

        let db = DbPool::connect("sqlite::memory:").await.expect("connect in-memory sqlite");
        let ctx = {
            let DbPool::Sqlite(sq) = &db else { unreachable!("expected sqlite pool") };
            seed_ctx(sq, "kyo614ok").await
        };
        let embedding = EmbeddingService::new().expect("load embedding model");
        let client = reqwest::Client::new();
        let mut seen_table_ids = HashSet::new();
        let mut enumerated_datasets: HashSet<ContainerKey> = HashSet::new();

        let result = index_dataset_tables(IndexDatasetParams {
            client: &client,
            db: &db,
            embedding: &embedding,
            ctx: &ctx,
            base_url: &mock_server.uri(),
            token_source: &FixedToken("tok-123"),
            project_id: "proj-1",
            dataset_id: "ds_a",
            max_tables: None,
            seen_table_ids: &mut seen_table_ids,
            enumerated_datasets: &mut enumerated_datasets,
        })
        .await;

        assert!(
            result.is_ok(),
            "the table listing succeeded, so index_dataset_tables must not error: {}",
            result.err().map(|e| e.to_string()).unwrap_or_default()
        );
        assert!(
            enumerated_datasets.contains(&("proj-1".to_string(), "ds_a".to_string())),
            "a successful table listing must record (project_id, dataset_id) as enumerated"
        );
    }

    /// Headline KYO-614 acceptance, negative half: a *failed* table listing
    /// must not record the container as enumerated — the exact bug KYO-614
    /// fixed, where a project that failed outright still let its
    /// same-named-dataset sibling in another project get archived from.
    #[tokio::test]
    async fn kyo614_failed_table_listing_does_not_populate_enumerated_datasets() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(403).set_body_string("permission denied"))
            .mount(&mock_server)
            .await;

        let db = DbPool::connect("sqlite::memory:").await.expect("connect in-memory sqlite");
        let ctx = {
            let DbPool::Sqlite(sq) = &db else { unreachable!("expected sqlite pool") };
            seed_ctx(sq, "kyo614fail").await
        };
        let embedding = EmbeddingService::new().expect("load embedding model");
        let client = reqwest::Client::new();
        let mut seen_table_ids = HashSet::new();
        let mut enumerated_datasets: HashSet<ContainerKey> = HashSet::new();

        let result = index_dataset_tables(IndexDatasetParams {
            client: &client,
            db: &db,
            embedding: &embedding,
            ctx: &ctx,
            base_url: &mock_server.uri(),
            token_source: &FixedToken("tok-123"),
            project_id: "proj-1",
            dataset_id: "ds_a",
            max_tables: None,
            seen_table_ids: &mut seen_table_ids,
            enumerated_datasets: &mut enumerated_datasets,
        })
        .await;

        assert!(result.is_err(), "the table listing failed, so index_dataset_tables must return Err");
        assert!(
            enumerated_datasets.is_empty(),
            "a failed table listing must NOT record (project_id, dataset_id) as enumerated — \
             this is the exact KYO-614 accumulator invariant"
        );
    }

    /// KYO-1064: a configured `max_tables` cap that hides tables rejects the
    /// listing like a failed one — it must not record the dataset as
    /// enumerated, or archiving would treat every cached table in it as gone
    /// and archive the whole dataset.
    #[tokio::test]
    async fn kyo1064_cap_that_hides_tables_does_not_populate_enumerated_datasets() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [
                    {"tableReference": {"tableId": "t1"}},
                    {"tableReference": {"tableId": "t2"}},
                    {"tableReference": {"tableId": "t3"}},
                ],
            })))
            .mount(&mock_server)
            .await;

        let db = DbPool::connect("sqlite::memory:").await.expect("connect in-memory sqlite");
        let ctx = {
            let DbPool::Sqlite(sq) = &db else { unreachable!("expected sqlite pool") };
            seed_ctx(sq, "kyo1064cap").await
        };
        let embedding = EmbeddingService::new().expect("load embedding model");
        let client = reqwest::Client::new();
        let mut seen_table_ids = HashSet::new();
        let mut enumerated_datasets: HashSet<ContainerKey> = HashSet::new();

        let result = index_dataset_tables(IndexDatasetParams {
            client: &client,
            db: &db,
            embedding: &embedding,
            ctx: &ctx,
            base_url: &mock_server.uri(),
            token_source: &FixedToken("tok-123"),
            project_id: "proj-1",
            dataset_id: "ds_a",
            max_tables: Some(2),
            seen_table_ids: &mut seen_table_ids,
            enumerated_datasets: &mut enumerated_datasets,
        })
        .await;

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("a cap that hides rows must reject the listing"),
        };
        assert!(
            err.to_string()
                .contains("more than the configured maximum of 2"),
            "the cap failure must surface, got: {err}"
        );
        assert!(
            seen_table_ids.is_empty(),
            "no table from the rejected listing may be recorded as seen"
        );
        assert!(
            enumerated_datasets.is_empty(),
            "a capped listing must NOT record (project_id, dataset_id) as enumerated — \
             otherwise archiving removes every cached table in the dataset"
        );
    }
    /// KYO-1028: a run that outlives its access token must carry on with a
    /// renewed one. The mock accepts `tok-old` for the dataset listing only
    /// (the token "expires" right after) and every later request needs
    /// `tok-new`.
    #[tokio::test]
    async fn kyo1028_token_that_expires_mid_run_does_not_fail_the_run() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(bearer_token("tok-old"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"datasets": [{"datasetReference": {"datasetId": "ds_a"}}]}),
            ))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(bearer_token("tok-old"))
            .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables"))
            .and(bearer_token("tok-new"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"tables": [{"tableReference": {"tableId": "t1"}}]}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets/ds_a/tables/t1"))
            .and(bearer_token("tok-new"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"schema": {"fields": [{"name": "id", "type": "INTEGER"}]}}),
            ))
            .mount(&server)
            .await;

        let db = DbPool::connect("sqlite::memory:").await.expect("sqlite");
        let DbPool::Sqlite(sq) = &db else { unreachable!() };
        let ctx = seed_ctx(sq, "kyo1028").await;
        let embedding = EmbeddingService::new().expect("embedding model");
        let client = reqwest::Client::new();
        let mut seen = HashSet::new();
        let mut enumerated = HashSet::new();
        let mut liveness = ContainerLivenessEvidence::default();

        let (_, _, errors, _) = index_project_datasets(IndexProjectParams {
            client: &client,
            db: &db,
            embedding: &embedding,
            ctx: &ctx,
            base_url: &server.uri(),
            token_source: &ExpiringToken::new(),
            project_id: "proj-1",
            max_tables_per_dataset: None,
            seen_table_ids: &mut seen,
            enumerated_datasets: &mut enumerated,
            liveness: &mut liveness,
        })
        .await
        .expect("project listing succeeds");

        // The in-memory SQLite database cannot store embeddings, so the table's
        // last step fails there; every Google request before it must succeed.
        assert!(
            errors.iter().all(|e| e.contains("pgvector embeddings are not supported")),
            "no Google request may fail on the expired token: {errors:?}"
        );
        let requests = server.received_requests().await.expect("recorded requests");
        let schema_get = requests
            .iter()
            .find(|r| r.url.path().ends_with("/tables/t1"))
            .expect("the table schema was requested");
        assert_eq!(
            schema_get.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer tok-new"),
            "the later requests must carry the renewed token"
        );
    }

    /// KYO-1028: each *page* of a listing asks for its own token, so a token
    /// that expires between two pages is renewed for the second one.
    #[tokio::test]
    async fn kyo1028_token_that_expires_between_pages_is_renewed_for_the_next_page() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(query_param_is_missing("pageToken"))
            .and(bearer_token("tok-old"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [{"datasetReference": {"datasetId": "ds_a"}}],
                "nextPageToken": "p2",
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj-1/datasets"))
            .and(query_param("pageToken", "p2"))
            .and(bearer_token("tok-new"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"datasets": [{"datasetReference": {"datasetId": "ds_b"}}]}),
            ))
            .mount(&server)
            .await;
        Mock::given(bearer_token("tok-old"))
            .and(query_param("pageToken", "p2"))
            .respond_with(ResponseTemplate::new(401).set_body_string("token expired"))
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let datasets = list_bigquery_datasets(
            &client,
            &server.uri(),
            &ExpiringToken::new(),
            "proj-1",
        )
        .await
        .expect("both pages list");

        assert_eq!(datasets, vec!["ds_a".to_string(), "ds_b".to_string()]);
    }

    #[tokio::test]
    async fn project_discovery_liveness_preserves_denied_dataset_and_failed_project() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/good/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"datasets": [{"datasetReference": {"datasetId": "denied"}}]}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/good/datasets/denied/tables"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/unknown/datasets"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let db = DbPool::connect("sqlite::memory:").await.expect("sqlite");
        let DbPool::Sqlite(sq) = &db else {
            unreachable!()
        };
        let ctx = seed_ctx(sq, "liveness").await;
        for (project, dataset) in [
            ("good", "denied"),
            ("good", "deleted"),
            ("unknown", "deleted"),
        ] {
            sqlx::query("INSERT INTO datasource_table_cache (workspace_id, datasource_config_id, project_id, dataset_id, table_id, table_metadata, is_archived) VALUES (?, ?, ?, ?, 'old', '{}', 0)")
                .bind(&ctx.workspace_id).bind(&ctx.datasource_config_id).bind(project).bind(dataset)
                .execute(sq).await.expect("seed cache");
        }
        let embedding = EmbeddingService::new().expect("embedding model");
        let client = reqwest::Client::new();
        for run in 0..9 {
            let mut liveness = ContainerLivenessEvidence::default();
            let mut seen = HashSet::new();
            let mut enumerated = HashSet::new();
            for project in ["good", "unknown"] {
                let result = index_project_datasets(IndexProjectParams {
                    client: &client,
                    db: &db,
                    embedding: &embedding,
                    ctx: &ctx,
                    base_url: &server.uri(),
                    token_source: &FixedToken("token"),
                    project_id: project,
                    max_tables_per_dataset: None,
                    seen_table_ids: &mut seen,
                    enumerated_datasets: &mut enumerated,
                    liveness: &mut liveness,
                })
                .await;
                if project == "good" {
                    let (discovered, indexed, errors, _) = result.expect("project listing succeeds");
                    assert_eq!((discovered, indexed, errors.len()), (1, 0, 1));
                } else {
                    assert!(result.is_err());
                }
            }
            assert!(
                enumerated.is_empty(),
                "denied and deleted must look identical to table archiving"
            );
            // The real run also requires outcome.archive (tested by the existing
            // empty-run regressions); exercise its liveness evidence here directly.
            reconcile_container_liveness_with_evidence(
                &db,
                &ctx.workspace_id,
                &ctx.datasource_config_id,
                &liveness,
            )
            .await
            .expect("reconcile");
            let live: Vec<(String, String)> = sqlx::query_as("SELECT project_id, dataset_id FROM datasource_table_cache WHERE datasource_config_id = ? AND is_archived = 0 ORDER BY project_id, dataset_id")
                .bind(&ctx.datasource_config_id).fetch_all(sq).await.expect("live rows");
            let expected = if run < 2 {
                vec![
                    ("good".into(), "deleted".into()),
                    ("good".into(), "denied".into()),
                    ("unknown".into(), "deleted".into()),
                ]
            } else {
                vec![
                    ("good".into(), "denied".into()),
                    ("unknown".into(), "deleted".into()),
                ]
            };
            assert_eq!(live, expected, "run {run}");
        }
    }
}
