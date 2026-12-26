// SPDX-License-Identifier: AGPL-3.0-or-later

//! Datasource tools — list, query, and validate SQL against datasources.

use async_trait::async_trait;

use crate::tools::{AgentTool, ToolContext};
use crate::types::ToolAnnotations;

// ---------------------------------------------------------------------------
// ListDatasourcesTool
// ---------------------------------------------------------------------------

/// List all available datasources in the current workspace.
pub struct ListDatasourcesTool;

#[async_trait]
impl AgentTool for ListDatasourcesTool {
    fn name(&self) -> &str {
        "list_datasources"
    }

    fn description(&self) -> &str {
        "List every datasource connected to the current workspace. Returns each \
         datasource's slug, name, `type`, and number of indexed tables. The `type` \
         determines the SQL dialect and table-name syntax to use with \
         query_datasource and get_table_info: for example BigQuery uses GoogleSQL and \
         backticked `project.dataset.table` names, Postgres uses PostgreSQL syntax, and \
         ClickHouse uses ClickHouse SQL. Call this first when you don't know which \
         datasource to query."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {},
            "required": []
        })
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        })
    }

    async fn execute(
        &self,
        _args: serde_json::Value,
        ctx: &ToolContext,
    ) -> kyomi_core::Result<String> {
        let datasources =
            kyomi_auth::datasource_service::list_datasources(&ctx.db, &ctx.workspace_id, false)
                .await?;

        // Count cached (non-archived) tables for every datasource in a
        // single grouped query via the canonical accessor — the same one
        // `browse_catalog`'s `total_tables` derives from (KYO-615), so the
        // two tools can never again report different numbers for the same
        // datasource. The sample datasource is treated like any other — it
        // gets its own per-workspace cache populated on creation by the
        // initial catalog index, so there's no special-case sentinel lookup.
        let ds_ids: Vec<String> = datasources.iter().map(|ds| ds.id.clone()).collect();
        let table_counts =
            match kyomi_auth::datasource_service::fetch_table_counts(&ctx.db, &ds_ids, None).await
            {
                Ok(counts) => counts,
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        "failed to fetch cached table counts for datasources; defaulting all to 0"
                    );
                    std::collections::HashMap::new()
                }
            };

        let mut results = Vec::new();
        for ds in &datasources {
            let table_count = table_counts.get(&ds.id).copied().unwrap_or(0);

            results.push(serde_json::json!({
                "slug": ds.slug,
                "name": ds.name,
                "type": ds.datasource_type,
                "tables_indexed": table_count,
            }));
        }

        Ok(serde_json::json!({ "datasources": results }).to_string())
    }
}

// ---------------------------------------------------------------------------
// QueryDatasourceTool
// ---------------------------------------------------------------------------

/// Execute a SQL query against a datasource (max 20 rows).
pub struct QueryDatasourceTool;

#[async_trait]
impl AgentTool for QueryDatasourceTool {
    /// Definite parse/analysis failures can be corrected by the model. Other
    /// provider errors may follow a committed mutation, including timeouts.
    fn result_domain_outcome(&self, text: &str) -> agent_runtime::DomainOutcome {
        if serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| {
            value.get("error").is_some_and(serde_json::Value::is_string)
                && value.get("query_rejected_before_execution").and_then(serde_json::Value::as_bool) == Some(true)
        }) {
            return agent_runtime::DomainOutcome::Rejected;
        }
        super::query_utils::sql_result_domain_outcome(text)
    }

    fn name(&self) -> &str {
        "query_datasource"
    }

    fn description(&self) -> &str {
        "Execute a SQL query against one datasource. HARD LIMIT: returns at most 20 \
         rows — use it to check SQL and inspect results, not to present a full dataset. \
         For larger results, build a visualization instead: chat renders a ChartML \
         block, and MCP clients use render_chart. Pass the datasource slug from \
         list_datasources or search_knowledge, use fully qualified table names, and \
         write SQL in the dialect of that datasource's `type`. Returns `cols`, columnar \
         `data`, `rows`, `truncated`, and the datasource slug and type. On failure \
         returns a sanitized error message."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "sql_query": {
                    "type": "string",
                    "description": "SQL query to execute"
                },
                "datasource": {
                    "type": "string",
                    "description": "Datasource slug from list_datasources (e.g. 'production-postgres'). Required."
                }
            },
            "required": ["sql_query", "datasource"]
        })
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> kyomi_core::Result<String> {
        let sql = args
            .get("sql_query")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest("Missing required parameter 'sql_query'".into())
            })?;
        let datasource_slug = args.get("datasource").and_then(|v| v.as_str());

        let ds_slug = datasource_slug.ok_or_else(|| {
            kyomi_core::Error::BadRequest("Parameter 'datasource' is required".into())
        })?;
        let ds = kyomi_auth::datasource_service::resolve_datasource(
            &ctx.db,
            ds_slug,
            &ctx.workspace_id,
            false,
        )
        .await?;

        // Create provider (handles both direct and Connect datasources)
        let query_ctx = ctx.query_context();
        let provider =
            super::query_utils::create_provider_for_datasource(&query_ctx, &ds)
                .await
                .map_err(kyomi_core::Error::Internal)?;

        let result = provider
            .execute_query(sql, Some(20), None, false, None)
            .await
            .map_err(super::query_utils::sanitize_query_transport_error)?;

        let response = match result.status {
            kyomi_datasource_server::QueryStatus::Success => {
                let columns = result.columns.unwrap_or_default();
                // A conversion failure is kept until the provider is closed.
                result
                    .record_batch
                    .as_ref()
                    .map(super::query_utils::record_batch_to_rows)
                    .transpose()
                    .map_err(kyomi_core::Error::DatasourceConnection)
                    .map(|rows| {
                        let mut rows = rows.unwrap_or_default();
                        // Defensive truncation: cap at 20 rows even if provider
                        // returns more (shouldn't happen, but belt-and-suspenders).
                        rows.truncate(20);
                        let row_count = rows.len();

                        // Build columnar format: { col_name: [values] }
                        let mut col_data: serde_json::Map<String, serde_json::Value> =
                            serde_json::Map::new();
                        let mut col_info = Vec::new();
                        for col in &columns {
                            col_info.push(serde_json::json!({
                                "name": col.name,
                                "type": col.col_type.as_str(),
                            }));
                            col_data.insert(
                                col.name.clone(),
                                serde_json::Value::Array(Vec::new()),
                            );
                        }
                        for row in rows {
                            for (col, value) in columns.iter().zip(row) {
                                if let Some(arr) =
                                    col_data.get_mut(&col.name).and_then(|v| v.as_array_mut())
                                {
                                    arr.push(value);
                                }
                            }
                        }

                        serde_json::json!({
                            "cols": col_info,
                            "data": col_data,
                            "rows": row_count,
                            "truncated": row_count >= 20,
                            "datasource": ds.slug,
                            "type": ds.datasource_type,
                        })
                        .to_string()
                    })
            }
            kyomi_datasource_server::QueryStatus::Error => {
                let raw_err = result.error.unwrap_or_else(|| "Unknown query error".to_string());
                tracing::warn!(raw_error = %raw_err, datasource = %ds.slug, "datasource query error (sanitized for agent)");
                // A dry run that reproduces the original analysis error proves
                // the query was rejected before execution; transport, timeout,
                // decoding and different errors stay uncertain.
                let rejected = super::query_utils::query_error_is_recoverable(
                    provider.as_ref(),
                    ds.datasource_type.as_ref(),
                    sql,
                    &raw_err,
                )
                .await;
                Ok(super::query_utils::query_error_response_with_rejection(
                    &ds.slug, &raw_err, rejected,
                ))
            }
        };
        provider.close().await;
        response
    }
}

// ---------------------------------------------------------------------------
// ValidateSqlTool
// ---------------------------------------------------------------------------

/// Validate SQL query syntax without executing.
pub struct ValidateSqlTool;

#[async_trait]
impl AgentTool for ValidateSqlTool {
    fn name(&self) -> &str {
        "validate_sql"
    }

    fn description(&self) -> &str {
        "Dry-run a SQL statement against a datasource without executing it. Use it to \
         catch syntax errors, wrong table or column names, and dialect mistakes before \
         calling query_datasource — especially when a query would be expensive, or when \
         query_datasource returned an error and you need to isolate whether the SQL \
         itself is wrong. Returns `success` and a message, plus `error_message`, `line` \
         and `column` when invalid. If the provider cannot dry-run, the message says the \
         dry run is not available and the statement was not validated. It never returns \
         rows."
    }

    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "sql": {
                    "type": "string",
                    "description": "SQL statement to validate"
                },
                "datasource": {
                    "type": "string",
                    "description": "Datasource slug from list_datasources"
                }
            },
            "required": ["sql", "datasource"]
        })
    }

    fn annotations(&self) -> Option<ToolAnnotations> {
        Some(ToolAnnotations {
            read_only_hint: Some(true),
            ..Default::default()
        })
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> kyomi_core::Result<String> {
        let sql = args
            .get("sql")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest("Missing required parameter 'sql'".into())
            })?;
        let datasource_slug = args
            .get("datasource")
            .and_then(|v| v.as_str())
            .ok_or_else(|| {
                kyomi_core::Error::BadRequest("Missing required parameter 'datasource'".into())
            })?;

        let ds = kyomi_auth::datasource_service::resolve_datasource(
            &ctx.db,
            datasource_slug,
            &ctx.workspace_id,
            false,
        )
        .await?;

        // Create provider (handles both direct and Connect datasources)
        let query_ctx = ctx.query_context();
        let provider =
            super::query_utils::create_provider_for_datasource(&query_ctx, &ds)
                .await
                .map_err(kyomi_core::Error::Internal)?;

        let driver_result = provider.dry_run(sql).await;
        super::query_utils::log_dry_run_issue(&driver_result);
        let result = super::query_utils::sanitize_dry_run_result(driver_result)
            .map_err(kyomi_core::Error::Internal)?;
        provider.close().await;

        let mut response = serde_json::json!({
            "success": result.valid,
            "message": result.message,
        });

        if !result.valid {
            response["error_message"] = serde_json::Value::String(result.message.clone());
            if let Some(line) = result.line {
                response["line"] = serde_json::json!(line);
            }
            if let Some(col) = result.column {
                response["column"] = serde_json::json!(col);
            }
        }

        Ok(response.to_string())
    }
}

// ---------------------------------------------------------------------------
// Tests — KYO-615: `list_datasources.tables_indexed` must exclude
// soft-deleted (`is_archived`) rows and must batch every datasource's count
// into a single query rather than one `COUNT(*)` per datasource.
//
// Real in-memory SQLite pool with full migrations applied, exercising the
// actual tool `execute()` path end-to-end — mirrors the pattern in
// `tools::catalog::tests`.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{build_ctx, seed_user_and_workspace, test_pool};

    /// Insert a plain datasource row in workspace "ws-1".
    async fn seed_datasource(db: &kyomi_core::DbPool, ds_id: &str, slug: &str) {
        let sq = match db {
            kyomi_core::DbPool::Sqlite(sq) => sq,
            _ => unreachable!("test pool is always sqlite"),
        };
        sqlx::query(
            "INSERT INTO datasource_configs \
             (id, workspace_id, name, datasource_type, connection_config, slug) \
             VALUES (?, 'ws-1', ?, 'postgres', '{}', ?)",
        )
        .bind(ds_id)
        .bind(format!("Datasource {slug}"))
        .bind(slug)
        .execute(sq)
        .await
        .expect("insert datasource");
    }

    /// Insert one table cache row for `ds_id`.
    async fn seed_table_row(db: &kyomi_core::DbPool, ds_id: &str, table_id: &str, is_archived: bool) {
        let sq = match db {
            kyomi_core::DbPool::Sqlite(sq) => sq,
            _ => unreachable!("test pool is always sqlite"),
        };
        sqlx::query(
            "INSERT INTO datasource_table_cache \
             (workspace_id, project_id, dataset_id, table_id, table_metadata, \
              datasource_config_id, is_archived) \
             VALUES ('ws-1', 'proj', 'public', ?, '{}', ?, ?)",
        )
        .bind(table_id)
        .bind(ds_id)
        .bind(is_archived)
        .execute(sq)
        .await
        .expect("insert table cache row");
    }

    /// Extract `tables_indexed` for `slug` out of a `list_datasources` JSON
    /// response.
    fn tables_indexed_for(parsed: &serde_json::Value, slug: &str) -> i64 {
        parsed["datasources"]
            .as_array()
            .expect("datasources array present")
            .iter()
            .find(|d| d["slug"] == slug)
            .unwrap_or_else(|| panic!("datasource '{slug}' present in response: {parsed}"))["tables_indexed"]
            .as_i64()
            .expect("tables_indexed is a number")
    }

    /// `execute()` rejects a missing `datasource` for every datasource type
    /// (KYO-950): the parameter is not just non-BigQuery, it is required, so
    /// the schema declares it required too.
    #[tokio::test]
    async fn query_datasource_requires_datasource_slug() {
        let ctx = build_ctx(test_pool().await);
        let err = QueryDatasourceTool
            .execute(serde_json::json!({"sql_query": "SELECT 1"}), &ctx)
            .await
            .expect_err("omitting datasource must be rejected");
        match err {
            kyomi_core::Error::BadRequest(message) => {
                assert!(message.contains("datasource"), "{message}");
            }
            other => panic!("expected BadRequest, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tables_indexed_excludes_archived_rows() {
        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        seed_datasource(&db, "ds-a", "a").await;
        seed_table_row(&db, "ds-a", "t1", false).await;
        seed_table_row(&db, "ds-a", "t2", false).await;
        seed_table_row(&db, "ds-a", "t3", true).await; // archived
        let ctx = build_ctx(db);

        let result = ListDatasourcesTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .expect("list_datasources execute");
        let parsed: serde_json::Value =
            serde_json::from_str(&result).expect("list_datasources result is JSON");

        assert_eq!(
            tables_indexed_for(&parsed, "a"),
            2,
            "the archived row must not be counted: {result}"
        );
    }

    /// Structural proof of single-query batching (KYO-615): `execute()`
    /// above calls `datasource_service::fetch_table_counts` exactly once,
    /// with every datasource id, outside any per-datasource loop — the
    /// per-datasource `COUNT(*)` loop this ticket replaces no longer exists
    /// in the source at all. This crate has no query-count instrumentation
    /// to assert "exactly one SQL statement executed" at runtime, so this
    /// test instead proves *correctness* of that single batched call across
    /// a zero-table datasource, a one-table datasource, and a two-table
    /// datasource together in one response — which an N+1 implementation
    /// would also get right, but which corroborates the single call reads
    /// every id's count correctly rather than, say, only the first.
    #[tokio::test]
    async fn tables_indexed_is_correct_for_every_datasource_in_one_response() {
        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        seed_datasource(&db, "ds-a", "a").await;
        seed_datasource(&db, "ds-b", "b").await;
        seed_datasource(&db, "ds-c", "c").await; // zero cached tables
        seed_table_row(&db, "ds-a", "t1", false).await;
        seed_table_row(&db, "ds-b", "t1", false).await;
        seed_table_row(&db, "ds-b", "t2", false).await;
        let ctx = build_ctx(db);

        let result = ListDatasourcesTool
            .execute(serde_json::json!({}), &ctx)
            .await
            .expect("list_datasources execute");
        let parsed: serde_json::Value =
            serde_json::from_str(&result).expect("list_datasources result is JSON");

        assert_eq!(tables_indexed_for(&parsed, "a"), 1);
        assert_eq!(tables_indexed_for(&parsed, "b"), 2);
        assert_eq!(tables_indexed_for(&parsed, "c"), 0, "a datasource with no cached tables must read 0, not be omitted");
    }
}
