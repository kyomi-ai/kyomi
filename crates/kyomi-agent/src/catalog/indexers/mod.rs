// SPDX-License-Identifier: AGPL-3.0-or-later

//! SQL-based catalog indexer implementations.
//!
//! Each indexer implements [`super::traits::SQLCatalogIndexer`] and
//! [`super::traits::CatalogIndexer`], providing provider-specific SQL
//! queries for container discovery, table listing, and column inspection.
//!
//! The shared template method [`super::traits::index_catalog_sql`] orchestrates
//! the full indexing flow using these provider-specific details.
//!
//! ## BigQuery
//!
//! BigQuery uses a REST API for catalog indexing, not SQL. The
//! [`BigQueryIndexer`] gets an access token for each request, based on the
//! configured `auth_mode` (`service_account` — the default since KYO-704 —,
//! `enterprise_oauth`, or `adc` — self-hosted/personal only; `kyomi_oauth` is
//! retired but still resolves for a pre-KYO-704 row that names it explicitly),
//! and delegates to
//! `UserDatasetIndexer::index_workspace_catalog()` for the actual REST API
//! work (list datasets → list tables → get schema → cache).

pub(crate) mod bigquery;
mod clickhouse;
mod databricks;
mod flaredb;
mod mysql;
mod postgres;
mod redshift;
mod snowflake;
mod sqlserver;
mod synapse;

#[cfg(test)]
mod postgres_pg_tests;

// Re-export indexer structs for use by CatalogIndexingService.
pub use bigquery::BigQueryIndexer;
pub use clickhouse::ClickHouseIndexer;
pub use databricks::DatabricksIndexer;
pub use flaredb::FlareDbIndexer;
pub use mysql::MySqlIndexer;
pub use postgres::PostgresIndexer;
pub use redshift::RedshiftIndexer;
pub use snowflake::SnowflakeIndexer;
pub use sqlserver::SqlServerIndexer;
pub use synapse::SynapseIndexer;

// ─── Shared helpers used by multiple SQL indexers ────────────────────────────

use kyomi_datasource_server::{QueryResult, QueryStatus};

/// Convert a query-level failure into a Rust error.
///
/// Providers report permission errors, timeouts, and bad SQL as
/// `Ok(QueryResult { status: QueryStatus::Error, error: Some(..) })` rather
/// than `Err`. Reading `record_batch` without checking `status` silently
/// turns a permission denial into "0 rows discovered" — both
/// [`extract_string_column`] and [`extract_rows_from_batch`] read only
/// `record_batch`, which is `None` on an error result, so a schema the role
/// can't read looks identical to a schema that is genuinely empty (KYO-126).
///
/// Callers must call this immediately after `execute_query` and before
/// calling either extractor, so the real database message propagates up
/// through `discover_all_containers`/`get_tables_in_container`/
/// `get_table_columns` instead of being silently swallowed.
///
/// Uses [`kyomi_core::Error::DatasourceConnection`] rather than
/// `Error::Internal`: a provider-reported query failure (permission denied,
/// bad SQL, timeout) is a datasource-side problem the user can act on, not a
/// server bug. `DatasourceConnection`'s `Display` is prefix-free and its
/// message is meant to surface verbatim in a client-facing message —
/// `Internal`'s message is intentionally hidden from the client, which would
/// re-create the exact silence this fix removes.
pub fn ensure_query_ok(result: &QueryResult, context: &str) -> kyomi_core::Result<()> {
    if result.status == QueryStatus::Error {
        let msg = result
            .error
            .as_deref()
            .unwrap_or("query failed with no error message");
        return Err(kyomi_core::Error::DatasourceConnection(format!(
            "{context}: {msg}"
        )));
    }
    Ok(())
}

/// Extract a column of string values from a query result.
///
/// Returns all non-null string values from the specified column index.
/// Used by indexers to extract schema/database/table names from discovery queries.
///
/// Callers must check [`ensure_query_ok`] first — this function has no way
/// to distinguish a query error from a genuinely empty result, since both
/// leave `record_batch` as `None`.
pub fn extract_string_column(result: &QueryResult, col_index: usize) -> Vec<String> {
    kyomi_datasource_server::extract_string_col_from_batch(
        result.record_batch.as_ref(),
        col_index,
    )
}

/// Extract all rows from a query result as a Vec of JSON value rows.
///
/// Delegates to [`crate::tools::query_utils::record_batch_to_rows`] which
/// fails, naming the column and type, on a value that cannot be shown.
///
/// Callers must check [`ensure_query_ok`] first — this function has no way
/// to distinguish a query error from a genuinely empty result, since both
/// leave `record_batch` as `None`.
pub fn extract_rows_from_batch(
    result: &QueryResult,
) -> kyomi_core::Result<Vec<Vec<serde_json::Value>>> {
    result
        .record_batch
        .as_ref()
        .map(crate::tools::query_utils::record_batch_to_rows)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(kyomi_core::Error::DatasourceConnection)
}

/// Escape single quotes in SQL string literals.
///
/// Replaces `'` with `''` (SQL standard escaping). Used for interpolating
/// schema/table names into catalog discovery queries.
pub fn sql_escape(s: &str) -> String {
    s.replace('\'', "''")
}

/// System schemas shared by SQL Server and Azure Synapse (T-SQL engines).
pub const TSQL_SYSTEM_SCHEMAS: &[&str] = &[
    "sys",
    "INFORMATION_SCHEMA",
    "db_owner",
    "db_accessadmin",
    "db_securityadmin",
    "db_ddladmin",
    "db_backupoperator",
    "db_datareader",
    "db_datawriter",
    "db_denydatareader",
    "db_denydatawriter",
    "guest",
];

/// Check if a schema name is a T-SQL system schema (case-insensitive).
///
/// Used by both the SQL Server and Synapse indexers.
pub fn is_tsql_system_schema(name: &str) -> bool {
    let lower = name.to_lowercase();
    TSQL_SYSTEM_SCHEMAS
        .iter()
        .any(|s| lower == s.to_lowercase())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use arrow_array::{ArrayRef, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};
    use async_trait::async_trait;
    use kyomi_connect_protocol::Error as ConnectError;
    use kyomi_datasource_server::DatasourceProvider;

    use super::*;
    use crate::catalog::traits::SQLCatalogIndexer;

    #[test]
    fn sql_escape_single_quotes() {
        assert_eq!(sql_escape("O'Reilly"), "O''Reilly");
        assert_eq!(sql_escape("no quotes"), "no quotes");
        assert_eq!(sql_escape("a'b'c"), "a''b''c");
    }

    #[test]
    fn tsql_system_schema_detection() {
        assert!(is_tsql_system_schema("sys"));
        assert!(is_tsql_system_schema("SYS"));
        assert!(is_tsql_system_schema("INFORMATION_SCHEMA"));
        assert!(is_tsql_system_schema("information_schema"));
        assert!(is_tsql_system_schema("db_owner"));
        assert!(is_tsql_system_schema("guest"));

        assert!(!is_tsql_system_schema("dbo"));
        assert!(!is_tsql_system_schema("public"));
        assert!(!is_tsql_system_schema("my_schema"));
    }

    #[test]
    fn extract_string_column_empty_result() {
        let result = QueryResult::success_empty();
        assert!(extract_string_column(&result, 0).is_empty());
    }

    // ── ensure_query_ok (KYO-126) ─────────────────────────────────────────

    #[test]
    fn ensure_query_ok_errors_on_error_status_with_provider_message() {
        let mut result = QueryResult::success_empty();
        result.status = QueryStatus::Error;
        result.error = Some("permission denied for schema analytics".to_string());

        let err = ensure_query_ok(&result, "listing schemas")
            .expect_err("an error-status result must be rejected");
        assert_eq!(
            err.to_string(),
            "listing schemas: permission denied for schema analytics"
        );
    }

    #[test]
    fn ensure_query_ok_falls_back_to_generic_message_when_provider_gives_none() {
        let mut result = QueryResult::success_empty();
        result.status = QueryStatus::Error;
        result.error = None;

        let err = ensure_query_ok(&result, "listing schemas")
            .expect_err("an error-status result must be rejected even with no message");
        assert_eq!(
            err.to_string(),
            "listing schemas: query failed with no error message"
        );
    }

    #[test]
    fn ensure_query_ok_accepts_success_status() {
        let result = QueryResult::success_empty();
        assert!(ensure_query_ok(&result, "listing schemas").is_ok());
    }

    #[test]
    fn ensure_query_ok_accepts_genuinely_empty_success_result() {
        // Regression guard (KYO-126): a schema the role CAN read but which
        // simply has zero tables must still succeed. `success_empty()` has
        // no `record_batch`, same as an error result — `ensure_query_ok`
        // must key off `status`, not the presence of rows, or it would
        // reintroduce a false positive on every legitimately empty schema.
        let result = QueryResult::success_empty();
        assert!(extract_rows_from_batch(&result).unwrap().is_empty());
        assert!(ensure_query_ok(&result, "listing tables in schema 'empty_schema'").is_ok());
    }

    // ── Page size beyond 1,000 (KYO-1064) ────────────────────────────────

    /// A fake provider that reproduces the SQL drivers' behaviour exactly
    /// where it matters for KYO-1064: a SELECT query with no explicit
    /// `limit` is capped at the drivers' default 1,000 rows, while an
    /// explicit `limit`/`offset` is honoured. `SHOW` statements are not
    /// capped, matching the drivers' SELECT-only pagination.
    struct MetadataMockProvider {
        columns: usize,
        total_rows: usize,
        default_limit: Option<usize>,
        fail_on_offset: Option<usize>,
        ignore_paging: bool,
        calls: Mutex<Vec<(Option<u32>, Option<u32>)>>,
    }

    impl MetadataMockProvider {
        fn with_default_cap(columns: usize, total_rows: usize) -> Self {
            Self {
                columns,
                total_rows,
                default_limit: Some(1000),
                fail_on_offset: None,
                ignore_paging: false,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<(Option<u32>, Option<u32>)> {
            self.calls.lock().expect("calls lock poisoned").clone()
        }

        fn row(&self, index: usize) -> Vec<String> {
            (0..self.columns).map(|col| format!("c{col}_{index}")).collect()
        }

        fn record_batch(&self, rows: &[Vec<String>]) -> Option<RecordBatch> {
            if self.columns == 0 {
                return None;
            }
            let fields: Vec<Field> = (0..self.columns)
                .map(|col| Field::new(format!("c{col}"), DataType::Utf8, false))
                .collect();
            let schema = Arc::new(Schema::new(fields));
            let arrays: Vec<ArrayRef> = (0..self.columns)
                .map(|col| {
                    let values: Vec<String> =
                        rows.iter().map(|row| row[col].clone()).collect();
                    Arc::new(StringArray::from(values)) as ArrayRef
                })
                .collect();
            Some(RecordBatch::try_new(schema, arrays).expect("valid metadata batch"))
        }
    }

    #[async_trait]
    impl DatasourceProvider for MetadataMockProvider {
        async fn test_connection(&self) -> kyomi_connect_protocol::Result<bool> {
            Ok(true)
        }

        async fn execute_query(
            &self,
            sql: &str,
            limit: Option<u32>,
            offset: Option<u32>,
            _include_total: bool,
            _job_id: Option<&str>,
        ) -> kyomi_connect_protocol::Result<QueryResult> {
            let offset_rows = offset.unwrap_or(0) as usize;
            self.calls
                .lock()
                .expect("calls lock poisoned")
                .push((limit, offset));

            if self.fail_on_offset == Some(offset_rows) {
                let mut result = QueryResult::success_empty();
                result.status = QueryStatus::Error;
                result.error = Some("page read failed".to_string());
                return Ok(result);
            }

            let rows: Vec<Vec<String>> = if self.ignore_paging {
                (0..self.total_rows).map(|i| self.row(i)).collect()
            } else {
                let is_show = sql.trim_start().to_ascii_uppercase().starts_with("SHOW");
                let effective_limit = if is_show {
                    None
                } else {
                    limit.map(|n| n as usize).or(self.default_limit)
                };
                let start = offset_rows.min(self.total_rows);
                let end = match effective_limit {
                    Some(n) => (start + n).min(self.total_rows),
                    None => self.total_rows,
                };
                (start..end).map(|i| self.row(i)).collect()
            };

            let mut result = QueryResult::success_empty();
            result.record_batch = self.record_batch(&rows);
            Ok(result)
        }

        async fn close(&self) {}
    }

    async fn assert_lists_beyond_1000(
        indexer: &dyn SQLCatalogIndexer,
        table_columns: usize,
        column_columns: usize,
        table_container: &str,
        column_container: &str,
        table_name_column: usize,
    ) {
        let table_provider = MetadataMockProvider::with_default_cap(table_columns, 1200);
        let tables = indexer
            .get_tables_in_container(&table_provider, table_container, None)
            .await
            .expect("listing tables must succeed");
        assert_eq!(
            tables.len(),
            1200,
            "{} must list all 1200 tables, not just the first 1000",
            indexer.container_label()
        );
        assert_eq!(
            tables.last().map(|table| table.name.clone()),
            Some(format!("c{table_name_column}_1199")),
            "the last table in the schema must be the final row of the final page"
        );
        let table_calls = table_provider.calls();
        assert!(
            table_calls.len() >= 2,
            "the table listing must request more than one page: {table_calls:?}"
        );
        assert!(
            table_calls.iter().all(|(limit, _)| limit.is_some()),
            "every table page must pass an explicit limit: {table_calls:?}"
        );

        let column_provider = MetadataMockProvider::with_default_cap(column_columns, 1200);
        let columns = indexer
            .get_table_columns(&column_provider, column_container, "wide")
            .await
            .expect("listing columns must succeed");
        assert_eq!(
            columns.len(),
            1200,
            "{} must list all 1200 columns, not just the first 1000",
            indexer.container_label()
        );
        assert_eq!(
            columns.last().map(|column| column.name.clone()),
            Some("c0_1199".to_string()),
            "the last column must be the final row of the final page"
        );
        let column_calls = column_provider.calls();
        assert!(
            column_calls.len() >= 2,
            "the column listing must request more than one page: {column_calls:?}"
        );
        assert!(
            column_calls.iter().all(|(limit, _)| limit.is_some()),
            "every column page must pass an explicit limit: {column_calls:?}"
        );
    }

    #[tokio::test]
    async fn sql_indexers_list_all_tables_and_columns_beyond_1000() {
        assert_lists_beyond_1000(&PostgresIndexer, 2, 4, "public", "public", 0).await;
        assert_lists_beyond_1000(&MySqlIndexer, 2, 4, "mydb", "mydb", 0).await;
        assert_lists_beyond_1000(&ClickHouseIndexer, 2, 3, "default", "default", 0).await;
        assert_lists_beyond_1000(&SnowflakeIndexer, 3, 3, "MYDB", "MYDB.PUBLIC", 1).await;
        assert_lists_beyond_1000(&RedshiftIndexer, 2, 4, "public", "public", 0).await;
        assert_lists_beyond_1000(&FlareDbIndexer, 2, 2, "public", "public", 0).await;
        assert_lists_beyond_1000(&SqlServerIndexer, 2, 3, "dbo", "dbo", 0).await;
        assert_lists_beyond_1000(&SynapseIndexer, 2, 3, "dbo", "dbo", 0).await;
    }

    async fn assert_discovers_beyond_1000(indexer: &dyn SQLCatalogIndexer) {
        let provider = MetadataMockProvider::with_default_cap(1, 1200);
        let discovery = indexer
            .discover_all_containers(&provider)
            .await
            .expect("discovering containers must succeed");
        assert!(discovery.complete);
        assert_eq!(
            discovery.containers.len(),
            1200,
            "{} must discover all 1200 containers, not just the first 1000",
            indexer.container_label()
        );
        assert!(
            discovery.containers.iter().any(|name| name == "c0_1199"),
            "the final container must be returned"
        );
        let calls = provider.calls();
        assert!(calls.len() >= 2, "container discovery must page: {calls:?}");
        assert!(
            calls.iter().all(|(limit, _)| limit.is_some()),
            "every container page must pass an explicit limit: {calls:?}"
        );
    }

    #[tokio::test]
    async fn sql_indexers_discover_all_containers_beyond_1000() {
        assert_discovers_beyond_1000(&PostgresIndexer).await;
        assert_discovers_beyond_1000(&MySqlIndexer).await;
        assert_discovers_beyond_1000(&ClickHouseIndexer).await;
        assert_discovers_beyond_1000(&RedshiftIndexer).await;
        assert_discovers_beyond_1000(&FlareDbIndexer).await;
        assert_discovers_beyond_1000(&SqlServerIndexer).await;
        assert_discovers_beyond_1000(&SynapseIndexer).await;
    }

    #[tokio::test]
    async fn snowflake_show_databases_is_not_capped() {
        let provider = MetadataMockProvider::with_default_cap(2, 1200);
        let discovery = SnowflakeIndexer
            .discover_all_containers(&provider)
            .await
            .expect("SHOW DATABASES must succeed");
        assert_eq!(discovery.containers.len(), 1200);
        assert!(discovery.complete);
    }

    #[tokio::test]
    async fn a_later_page_that_cannot_be_read_is_an_error_not_a_short_complete_list() {
        let table_provider = MetadataMockProvider {
            fail_on_offset: Some(1000),
            ..MetadataMockProvider::with_default_cap(2, 2500)
        };
        let err = PostgresIndexer
            .get_tables_in_container(&table_provider, "public", None)
            .await
            .expect_err("a failed second page must not be accepted as the first page");
        assert!(
            err.to_string().contains("page read failed"),
            "the page error must surface, got: {err}"
        );
        let calls = table_provider.calls();
        assert!(
            calls.iter().any(|(_, offset)| *offset == Some(1000)),
            "the second page must be requested: {calls:?}"
        );

        let column_provider = MetadataMockProvider {
            fail_on_offset: Some(1000),
            ..MetadataMockProvider::with_default_cap(4, 2500)
        };
        let err = PostgresIndexer
            .get_table_columns(&column_provider, "public", "wide")
            .await
            .expect_err("a failed column page must not be accepted as the first page");
        assert!(
            err.to_string().contains("page read failed"),
            "the column page error must surface, got: {err}"
        );
        let calls = column_provider.calls();
        assert!(
            calls.iter().any(|(_, offset)| *offset == Some(1000)),
            "the second column page must be requested: {calls:?}"
        );
    }
}
