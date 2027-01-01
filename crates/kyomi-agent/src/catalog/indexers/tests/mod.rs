// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1064: catalog listings must read past the drivers' default 1,000-row
//! cap, page deterministically, and refuse to treat a short or failed page as
//! a complete listing.

use std::sync::{Arc, Mutex};

use arrow_array::{ArrayRef, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema};
use async_trait::async_trait;
use kyomi_datasource_server::{DatasourceProvider, QueryResult, QueryStatus};

use super::{
    ClickHouseIndexer, FlareDbIndexer, MySqlIndexer, PostgresIndexer, RedshiftIndexer,
    SnowflakeIndexer, SqlServerIndexer, SynapseIndexer,
};
use crate::catalog::traits::SQLCatalogIndexer;
use super::*;

/// A fake provider that reproduces the SQL drivers' behaviour exactly where
/// it matters for KYO-1064. A query whose text mentions `LIMIT`, `OFFSET` or
/// `TOP` anywhere is run as written; any other SELECT is given a window from
/// `limit`/`offset`, capped at 1,000 when no `limit` is passed. `SHOW`
/// statements are not capped. Misbehaving drivers can be simulated with
/// `ignore_paging`, `ignore_offset`, and `fail_on_offset`. `calls` records the
/// window each query asked for, from its text or its arguments.
struct MetadataMockProvider {
    columns: usize,
    total_rows: usize,
    default_limit: Option<usize>,
    fail_on_offset: Option<usize>,
    ignore_paging: bool,
    ignore_offset: bool,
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
            ignore_offset: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(Option<u32>, Option<u32>)> {
        self.calls.lock().expect("calls lock poisoned").clone()
    }

    fn row(&self, index: usize) -> Vec<String> {
        (0..self.columns)
            .map(|col| format!("c{col}_{index}"))
            .collect()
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
                let values: Vec<String> = rows.iter().map(|row| row[col].clone()).collect();
                Arc::new(StringArray::from(values)) as ArrayRef
            })
            .collect();
        Some(RecordBatch::try_new(schema, arrays).expect("valid metadata batch"))
    }
}

/// The page window written at the end of an upper-cased query, if there is one.
fn written_window(sql: &str) -> (Option<u32>, Option<u32>) {
    let words: Vec<&str> = sql.split_whitespace().collect();
    let number = |word: &str| word.parse::<u32>().ok();
    match words.as_slice() {
        [.., "LIMIT", limit, "OFFSET", offset] => (number(limit), number(offset)),
        [.., "OFFSET", offset, "ROWS", "FETCH", "NEXT", limit, "ROWS", "ONLY"] => {
            (number(limit), number(offset))
        }
        _ => (None, None),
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
        let upper = sql.to_ascii_uppercase();
        let mentions_a_window = ["LIMIT", "OFFSET", "TOP"]
            .iter()
            .any(|word| upper.contains(word));
        let (limit, offset) = if mentions_a_window {
            written_window(&upper)
        } else {
            (limit, offset)
        };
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
            } else if mentions_a_window {
                limit.map(|n| n as usize)
            } else {
                limit.map(|n| n as usize).or(self.default_limit)
            };
            let start = if self.ignore_offset {
                0
            } else {
                offset_rows.min(self.total_rows)
            };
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
    assert!(
        calls.len() >= 2,
        "container discovery must page: {calls:?}"
    );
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
async fn names_containing_limit_offset_or_top_do_not_stop_the_listing_paging() {
    let indexers: [&dyn SQLCatalogIndexer; 7] = [
        &ClickHouseIndexer,
        &FlareDbIndexer,
        &MySqlIndexer,
        &PostgresIndexer,
        &RedshiftIndexer,
        &SqlServerIndexer,
        &SynapseIndexer,
    ];
    for indexer in indexers {
        for container in ["rate_limits", "stop_offsets"] {
            let provider = MetadataMockProvider::with_default_cap(2, 1200);
            let tables = indexer
                .get_tables_in_container(&provider, container, None)
                .await
                .unwrap_or_else(|e| panic!("{} {container}: {e}", indexer.container_label()));
            assert_eq!(tables.len(), 1200, "{} {container}", indexer.container_label());
        }
    }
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

#[tokio::test]
async fn a_driver_that_ignores_pagination_is_an_error_not_a_complete_list() {
    let provider = MetadataMockProvider {
        ignore_paging: true,
        ..MetadataMockProvider::with_default_cap(2, 1200)
    };
    let err = PostgresIndexer
        .get_tables_in_container(&provider, "public", None)
        .await
        .expect_err("an over-size page means pagination was not applied");
    assert!(
        err.to_string().contains("pagination limit was not applied"),
        "the pagination failure must surface, got: {err}"
    );

    let repeated = MetadataMockProvider {
        ignore_offset: true,
        ..MetadataMockProvider::with_default_cap(2, 2500)
    };
    let err = PostgresIndexer
        .get_tables_in_container(&repeated, "public", None)
        .await
        .expect_err("a repeated page means the offset was not applied");
    assert!(
        err.to_string().contains("pagination offset was not applied"),
        "the repeated-page failure must surface, got: {err}"
    );
}

#[tokio::test]
async fn a_configured_table_cap_that_hides_rows_is_an_error_not_complete() {
    let over_cap = MetadataMockProvider::with_default_cap(2, 1200);
    let err = PostgresIndexer
        .get_tables_in_container(&over_cap, "public", Some(1000))
        .await
        .expect_err("a cap that stops before the end of the listing must not look complete");
    assert!(
        err.to_string()
            .contains("more than the configured maximum of 1000"),
        "the cap failure must surface, got: {err}"
    );

    let at_cap = MetadataMockProvider::with_default_cap(2, 1200);
    let tables = PostgresIndexer
        .get_tables_in_container(&at_cap, "public", Some(1200))
        .await
        .expect("a cap covering every row is complete");
    assert_eq!(tables.len(), 1200);
}

#[tokio::test]
async fn an_exact_page_multiple_fetches_one_more_page_to_prove_it_is_complete() {
    let provider = MetadataMockProvider::with_default_cap(2, 2000);
    let tables = PostgresIndexer
        .get_tables_in_container(&provider, "public", None)
        .await
        .expect("exact multiple of a page must be listed in full");
    assert_eq!(tables.len(), 2000);
    let calls = provider.calls();
    assert_eq!(
        calls,
        vec![
            (Some(1000), Some(0)),
            (Some(1000), Some(1000)),
            (Some(1000), Some(2000)),
        ],
        "a full final page must be followed by one empty page to prove exhaustion"
    );
}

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
    fn extract_string_column_from_rows_empty_rows() {
        assert!(extract_string_column_from_rows(&[]).is_empty());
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
