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
mod tests;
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

use kyomi_datasource_server::{DatasourceProvider, QueryResult, QueryStatus};
use serde_json::Value;

/// Rows requested per page for catalog metadata queries.
///
/// Kept at 1,000 (the drivers' own default cap) so each page travels the
/// drivers' buffered query path, including over Connect, while still asking
/// explicitly for every page instead of accepting the silent default.
pub(crate) const METADATA_PAGE_SIZE: usize = 1000;

/// Run a catalog metadata query and return every row.
///
/// The SQL drivers cap an unwindowed query at 1,000 rows, so a listing that
/// must be complete is read in pages until one is shorter than asked for. The
/// page window is written into the SQL, and no `limit` is passed: a driver
/// given a `limit` adds the window itself only when the text has no such word
/// anywhere, and a schema or table name in the text can contain one. Given no
/// `limit`, every driver (and every installed Connect agent) runs the query as
/// written.
///
/// A page that returns more rows than requested (the datasource ignored the
/// limit) or a page at a later offset whose first row repeats the previous
/// page's first row (the datasource ignored the offset) is an error, never a
/// safe stop: the listing cannot be claimed complete. The caller's SQL must
/// therefore end with a deterministic, unique `ORDER BY` over the same
/// columns on every page.
///
/// `max_rows`, when set, is the caller's hard cap: if the datasource has any
/// row beyond it, the listing stopped short and is an error too.
pub(crate) async fn query_all_rows(
    provider: &dyn DatasourceProvider,
    sql: &str,
    context: &str,
    max_rows: Option<usize>,
) -> kyomi_core::Result<Vec<Vec<Value>>> {
    let window = |size, offset| format!("LIMIT {size} OFFSET {offset}");
    query_pages(provider, sql, window, context, max_rows).await
}

/// [`query_all_rows`] for SQL Server and Synapse, which write the window
/// differently.
pub(crate) async fn query_all_rows_tsql(
    provider: &dyn DatasourceProvider,
    sql: &str,
    context: &str,
    max_rows: Option<usize>,
) -> kyomi_core::Result<Vec<Vec<Value>>> {
    let window =
        |size, offset| format!("OFFSET {offset} ROWS FETCH NEXT {size} ROWS ONLY");
    query_pages(provider, sql, window, context, max_rows).await
}

async fn query_pages(
    provider: &dyn DatasourceProvider,
    sql: &str,
    window: fn(usize, usize) -> String,
    context: &str,
    max_rows: Option<usize>,
) -> kyomi_core::Result<Vec<Vec<Value>>> {
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut offset = 0usize;
    let mut previous_first_row: Option<Vec<Value>> = None;

    loop {
        let page_size = match max_rows {
            Some(max) => max
                .saturating_sub(rows.len())
                .saturating_add(1)
                .min(METADATA_PAGE_SIZE),
            None => METADATA_PAGE_SIZE,
        };
        let page_sql = format!("{sql} {}", window(page_size, offset));
        let result = provider
            .execute_query(&page_sql, None, None, false, None)
            .await?;
        ensure_query_ok(&result, context)?;
        let page = extract_rows_from_batch(&result)?;
        let returned = page.len();

        if returned > page_size {
            return Err(kyomi_core::Error::DatasourceConnection(format!(
                "{context}: datasource returned {returned} rows for a page of {page_size} \
                 (the requested pagination limit was not applied)"
            )));
        }
        if offset > 0
            && returned > 0
            && previous_first_row.as_ref().is_some_and(|previous| {
                page.first().is_some_and(|first| first == previous)
            })
        {
            return Err(kyomi_core::Error::DatasourceConnection(format!(
                "{context}: datasource repeated the previous page at offset {offset} \
                 (the requested pagination offset was not applied)"
            )));
        }

        let page_first_row = page.first().cloned();
        rows.extend(page);

        if let Some(max) = max_rows
            && rows.len() > max
        {
            return Err(kyomi_core::Error::DatasourceConnection(format!(
                "{context}: listing has more than the configured maximum of {max} rows \
                 (the listing stopped short at the cap)"
            )));
        }

        if returned < page_size {
            break;
        }

        offset += returned;
        previous_first_row = page_first_row;
    }

    Ok(rows)
}

/// Extract the first column's string values from rows returned by
/// [`query_all_rows`].
pub(crate) fn extract_string_column_from_rows(rows: &[Vec<Value>]) -> Vec<String> {
    rows.iter()
        .filter_map(|row| row.first()?.as_str().map(str::to_string))
        .collect()
}

/// Convert a query-level failure into a Rust error.
///
/// Providers report permission errors, timeouts, and bad SQL as
/// `Ok(QueryResult { status: QueryStatus::Error, error: Some(..) })` rather
/// than `Err`. Reading `record_batch` without checking `status` silently
/// turns a permission denial into "0 rows discovered" — both
/// [`query_all_rows`] and [`extract_rows_from_batch`] read only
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
