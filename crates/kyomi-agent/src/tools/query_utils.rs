// SPDX-License-Identifier: AGPL-3.0-or-later

//! Shared query execution utilities for agent tools.
//!
//! Extracts the common pattern of:
//! 1. Resolve datasource by slug
//! 2. Get/decrypt credentials
//! 3. Create provider
//! 4. Execute query
//! 5. Convert rows to dict format
//!
//! Used by `forecast_data`, `render_chart`, and dashboard tools.


use arrow_array::{
    Array, BooleanArray,
    cast::AsArray,
    types::{
        TimestampMicrosecondType, TimestampMillisecondType, TimestampNanosecondType,
        TimestampSecondType,
    },
};
use arrow_schema::{DataType, TimeUnit};
use chartml_core::data::DataTable;
use serde_json::Value;
use tracing;

use super::QueryContext;

/// Unrestricted SQL may commit before a provider reports a timeout/error. Both
/// transport errors and returned error envelopes lack a rollback guarantee.
pub(super) fn sql_result_domain_outcome(text: &str) -> agent_runtime::DomainOutcome {
    match serde_json::from_str::<Value>(text) {
        Ok(value) if value.get("error").is_none_or(Value::is_null) => agent_runtime::DomainOutcome::Succeeded,
        _ => agent_runtime::DomainOutcome::Unknown,
    }
}

/// Skip a quoted string/identifier, honouring doubled-quote and backslash
/// escapes. Returns the index just past the closing quote (or the end).
fn skip_clickhouse_quoted(bytes: &[u8], mut i: usize, quote: u8) -> usize {
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
        } else if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
            } else {
                return i + 1;
            }
        } else {
            i += 1;
        }
    }
    i
}

/// Skip a (possibly nested) block comment. `i` points at the opening `/`.
fn skip_clickhouse_block_comment(bytes: &[u8], mut i: usize) -> usize {
    i += 2;
    let mut depth = 1;
    while i + 1 < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    i
}

fn skip_clickhouse_line_comment(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn is_clickhouse_statement_starter(word: &str) -> bool {
    matches!(
        word,
        "SELECT"
            | "INSERT"
            | "CREATE"
            | "ALTER"
            | "DROP"
            | "TRUNCATE"
            | "RENAME"
            | "UPDATE"
            | "DELETE"
            | "OPTIMIZE"
            | "ATTACH"
            | "DETACH"
            | "USE"
            | "SET"
            | "KILL"
            | "SYSTEM"
            | "GRANT"
            | "REVOKE"
            | "EXPLAIN"
            | "SHOW"
            | "DESCRIBE"
            | "DESC"
            | "EXISTS"
            | "CHECK"
            | "WATCH"
            | "BACKUP"
            | "RESTORE"
            | "MOVE"
            | "EXCHANGE"
            | "UNDROP"
            | "REFRESH"
            | "LIGHTWEIGHT"
    )
}

/// Scan the top level of a statement, skipping strings, quoted identifiers and
/// comments. Returns the first top-level word plus whether a top-level
/// `SELECT` and any other top-level statement starter were seen.
///
/// For a leading `WITH`, ClickHouse allows CTE names/aliases that collide with
/// keywords, so "the first starter after WITH" is not a reliable statement
/// kind. The safety gate instead accepts a `WITH` query only when it contains a
/// top-level `SELECT` and no other top-level statement starter. This is
/// deliberately conservative: a valid CTE or column alias named `insert` is
/// rejected (no recovery) rather than risking a mutation being treated as a
/// SELECT.
fn clickhouse_statement_scan(sql: &str) -> Option<(String, bool, bool)> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut depth = 0usize;
    let mut first_word: Option<String> = None;
    let mut has_select = false;
    let mut has_other_starter = false;
    while i < bytes.len() {
        match bytes[i] {
            quote @ (b'\'' | b'"' | b'`') => {
                i = skip_clickhouse_quoted(bytes, i, quote);
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = skip_clickhouse_line_comment(bytes, i);
            }
            b'#' => {
                // ClickHouse accepts both `#` and `#!` line comments.
                i = skip_clickhouse_line_comment(bytes, i);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = skip_clickhouse_block_comment(bytes, i);
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            byte if byte.is_ascii_alphabetic() || byte == b'_' => {
                let start = i;
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                {
                    i += 1;
                }
                if depth == 0 {
                    let word = sql[start..i].to_ascii_uppercase();
                    if first_word.is_none() {
                        first_word = Some(word.clone());
                        if word != "WITH" {
                            return Some((word, false, false));
                        }
                    } else if word == "SELECT" {
                        has_select = true;
                    } else if is_clickhouse_statement_starter(&word) {
                        has_other_starter = true;
                    }
                }
            }
            _ => i += 1,
        }
    }
    first_word.map(|word| (word, has_select, has_other_starter))
}

/// A single read-only ClickHouse statement. `WITH ... SELECT` is accepted only
/// when its top level contains a `SELECT` and no other statement starter;
/// `WITH ... INSERT` and every other top-level mutation are rejected. Batches
/// and ambiguous statements stay uncertain because an earlier statement can
/// have committed.
fn clickhouse_read_only_query(sql: &str) -> bool {
    // Conservatively exclude batches. Semicolons inside strings/comments may
    // exclude a safe query too; they must never authorize retrying a batch that
    // could have committed an earlier statement.
    let trimmed = sql.trim();
    let single_statement = !trimmed.strip_suffix(';').unwrap_or(trimmed).contains(';');
    if !single_statement {
        return false;
    }
    match clickhouse_statement_scan(trimmed) {
        Some((word, _, _)) if word == "SELECT" => true,
        Some((word, has_select, has_other_starter)) if word == "WITH" => {
            has_select && !has_other_starter
        }
        _ => false,
    }
}

/// ClickHouse renders server-side exceptions as `Code: N. DB::Exception: ...`.
/// Client-side transport and response-decoding failures use other shapes, so
/// they cannot prove the query reached the server's analyzer.
fn clickhouse_server_error(error: &str) -> bool {
    error.starts_with("Code: ") && error.contains(" DB::Exception: ")
}

fn clickhouse_error_code(error: &str) -> Option<u16> {
    error
        .strip_prefix("Code: ")?
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// ClickHouse parse/semantic analysis error codes that cannot be raised by
/// data-dependent runtime evaluation. Curated from ClickHouse's
/// `src/Common/ErrorCodes.cpp` (26.1). The selection rule: include identifier,
/// syntax, AST, alias, aggregation, join, set-operation and query-structure
/// errors. Exclude value-conversion/parsing codes (e.g. 70, 72, 376, 441, 467,
/// 675, 676), BAD_ARGUMENTS (36), NOT_IMPLEMENTED (48), and every
/// execution/admission/resource/network/storage code.
const CLICKHOUSE_ANALYSIS_ERROR_CODES: &[u16] = &[
    8, 15, 16, 20, 34, 35, 37, 42, 43, 44, 46, 47, 50, 51, 52, 53, 59, 60, 62, 63, 73, 78, 81,
    115, 133, 134, 174, 179, 181, 182, 183, 184, 206, 207, 215, 223, 258, 264, 352, 377, 378,
    403, 406, 417, 440, 475, 476, 498, 544, 545, 557, 558, 596, 628, 704, 719, 731,
];

fn is_clickhouse_analysis_code(code: u16) -> bool {
    CLICKHOUSE_ANALYSIS_ERROR_CODES.contains(&code)
}

/// Definitely analysis-only errors we can recognize without a second round
/// trip. The dry-run fallback can confirm other analysis errors when EXPLAIN
/// reproduces the same code.
fn known_clickhouse_rejection(raw_error: &str) -> bool {
    matches!(clickhouse_error_code(raw_error), Some(47 | 62 | 184))
}

/// Only a single read-only ClickHouse statement can be retried after a
/// server-side error.
fn clickhouse_recoverable_error(datasource_type: &str, sql: &str, raw_error: &str) -> bool {
    datasource_type == "clickhouse"
        && clickhouse_read_only_query(sql)
        && clickhouse_server_error(raw_error)
}

/// Best-effort bound for the exploratory `EXPLAIN`. The canonical validation
/// dry run uses 30s; this path runs only after a failed query and must not hold
/// the turn open. A timeout keeps the outcome uncertain.
const QUERY_RECOVERY_DRY_RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A ClickHouse dry-run failure confirms a pre-execution rejection only when it
/// reproduces the original error code and that code is a parse/analysis error.
/// A different error, a successful dry run, a transport failure, or an
/// execution/admission/resource error leaves the outcome uncertain.
fn dry_run_confirms_rejection(
    original_error: &str,
    dry_run: &kyomi_connect_protocol::Result<kyomi_datasource_server::DryRunResult>,
) -> bool {
    match dry_run {
        Ok(result) if !result.valid => {
            let original_code = clickhouse_error_code(original_error);
            let dry_run_code = clickhouse_error_code(&result.message);
            let confirmed = clickhouse_server_error(&result.message)
                && original_code.is_some()
                && original_code == dry_run_code
                && original_code.is_some_and(is_clickhouse_analysis_code);
            tracing::debug!(
                confirmed,
                ?original_code,
                ?dry_run_code,
                "ClickHouse dry run classified for query recovery"
            );
            confirmed
        }
        Ok(_) => false,
        Err(error) => {
            tracing::debug!(%error, "ClickHouse dry run failed; keeping query outcome uncertain");
            false
        }
    }
}

/// Decide whether a model-visible query failure is safe to return to the model.
///
/// For analysis errors not in `known_clickhouse_rejection`, ask the provider
/// for a dry run (`EXPLAIN`): it repeats query analysis without executing
/// anything. The dry run must reproduce the original error code and that code
/// must be a parse/analysis error, proving the original statement never
/// started. A different error, a successful dry run, a timeout or a transport
/// failure remains uncertain.
pub(crate) async fn query_error_is_recoverable(
    provider: &dyn kyomi_datasource_server::DatasourceProvider,
    datasource_type: &str,
    sql: &str,
    raw_error: &str,
) -> bool {
    if !clickhouse_recoverable_error(datasource_type, sql, raw_error) {
        return false;
    }
    if known_clickhouse_rejection(raw_error) {
        return true;
    }
    let dry_run = tokio::time::timeout(
        QUERY_RECOVERY_DRY_RUN_TIMEOUT,
        provider.dry_run(sql),
    )
    .await;
    match dry_run {
        Ok(result) => dry_run_confirms_rejection(raw_error, &result),
        Err(_) => {
            tracing::debug!("ClickHouse dry run timed out; keeping query outcome uncertain");
            false
        }
    }
}

/// Build the model-visible error envelope with an explicit recovery decision.
/// `query_rejected_before_execution` is read by `QueryDatasourceTool`'s
/// `result_domain_outcome`: true means the turn may continue and the model may
/// repair or retry, false means the outcome is uncertain and the run must halt.
pub(crate) fn query_error_response_with_rejection(
    datasource_slug: &str,
    raw_error: &str,
    query_rejected_before_execution: bool,
) -> String {
    serde_json::json!({
        "error": kyomi_core::sanitize_error(raw_error),
        "datasource": datasource_slug,
        "query_rejected_before_execution": query_rejected_before_execution,
    })
    .to_string()
}

#[cfg(test)]
mod query_recovery_tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use super::{query_error_is_recoverable, query_error_response_with_rejection};
    use crate::test_support::{build_ctx, seed_user_and_workspace, test_pool};
    use crate::tools::{AgentTool, ToolContext, datasource::QueryDatasourceTool};
    use agent_runtime::DomainOutcome;
    use kyomi_core::connect_protocol::{ConnectOp, ConnectResponse, ConnectResponseBody};
    use kyomi_datasource_server::connect::registry::CommandPayload;
    use kyomi_datasource_server::{
        ConnectRegistry, DatasourceProvider, DryRunResult, QueryResult, QueryStatus,
    };

    type DryRunSlot = std::sync::Mutex<Option<kyomi_connect_protocol::Result<DryRunResult>>>;
    type DryRunSqlSlot = Arc<std::sync::Mutex<Option<String>>>;

    struct DryRunProbe {
        result: DryRunSlot,
        calls: AtomicUsize,
    }

    impl DryRunProbe {
        fn new(result: Option<kyomi_connect_protocol::Result<DryRunResult>>) -> Self {
            Self {
                result: std::sync::Mutex::new(result),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl DatasourceProvider for DryRunProbe {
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
            unreachable!("only dry_run is exercised")
        }

        async fn dry_run(&self, _sql: &str) -> kyomi_connect_protocol::Result<DryRunResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.result.lock().unwrap().take().expect("one dry run")
        }

        async fn close(&self) {}
    }

    struct HangingProbe;

    #[async_trait::async_trait]
    impl DatasourceProvider for HangingProbe {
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
            unreachable!("only dry_run is exercised")
        }

        async fn dry_run(&self, _sql: &str) -> kyomi_connect_protocol::Result<DryRunResult> {
            std::future::pending::<kyomi_connect_protocol::Result<DryRunResult>>().await
        }

        async fn close(&self) {}
    }

    struct ConnectFixture {
        query_calls: Arc<AtomicUsize>,
        dry_run_calls: Arc<AtomicUsize>,
        dry_run_sql: DryRunSqlSlot,
        handler: tokio::task::JoinHandle<()>,
        connection_id: u64,
    }

    async fn attach_clickhouse_connect(
        ctx: &mut ToolContext,
        query_error: String,
        dry_run: DryRunResult,
    ) -> ConnectFixture {
        let kyomi_core::DbPool::Sqlite(pool) = &ctx.db else {
            unreachable!("SQLite fixture")
        };
        sqlx::query(
            "INSERT INTO datasource_configs \
             (id, workspace_id, name, datasource_type, connection_config, active, slug, connection_type) \
             VALUES ('ds-clickhouse', 'ws-1', 'Analytics', 'clickhouse', '{}', 1, 'analytics', 'connect')",
        )
        .execute(pool)
        .await
        .expect("seed datasource");
        let registry = ConnectRegistry::new_local();
        let (sender, mut receiver) = tokio::sync::mpsc::channel::<CommandPayload>(16);
        let connection_id = registry.register("ds-clickhouse", sender).await;
        let query_calls = Arc::new(AtomicUsize::new(0));
        let dry_run_calls = Arc::new(AtomicUsize::new(0));
        let dry_run_sql = Arc::new(std::sync::Mutex::new(None));
        let observed_query = query_calls.clone();
        let observed_dry_run = dry_run_calls.clone();
        let observed_dry_run_sql = dry_run_sql.clone();
        let dry_run_json = serde_json::to_value(dry_run).expect("serialize dry run");
        let handler = tokio::spawn(async move {
            while let Some((request, response)) = receiver.recv().await {
                let body = match &request.op {
                    ConnectOp::ExecuteQuery => {
                        observed_query.fetch_add(1, Ordering::SeqCst);
                        let result = QueryResult {
                            status: QueryStatus::Error,
                            columns: None,
                            total_rows: None,
                            has_more: false,
                            bytes_processed: None,
                            execution_time_ms: Some(1),
                            error: Some(query_error.clone()),
                            record_batch: None,
                            job_id: None,
                        };
                        ConnectResponseBody::Result {
                            result: serde_json::to_value(result).expect("serialize query result"),
                        }
                    }
                    ConnectOp::DryRun => {
                        observed_dry_run.fetch_add(1, Ordering::SeqCst);
                        let params: kyomi_core::connect_protocol::DryRunParams =
                            serde_json::from_value(
                                request.params.clone().expect("dry-run params"),
                            )
                            .expect("dry-run params");
                        *observed_dry_run_sql.lock().unwrap() = Some(params.sql);
                        ConnectResponseBody::Result {
                            result: dry_run_json.clone(),
                        }
                    }
                    _ => panic!("unexpected Connect op"),
                };
                response
                    .send(ConnectResponse { id: request.id, body })
                    .expect("deliver result");
            }
        });
        ctx.connect_registry = Some(registry);
        ConnectFixture {
            query_calls,
            dry_run_calls,
            dry_run_sql,
            handler,
            connection_id,
        }
    }

    async fn finish_connect(ctx: &ToolContext, fixture: ConnectFixture) {
        ctx.connect_registry
            .as_ref()
            .expect("registry")
            .unregister("ds-clickhouse", fixture.connection_id)
            .await;
        fixture.handler.await.expect("connect handler");
    }

    async fn query_context() -> ToolContext {
        let db = test_pool().await;
        seed_user_and_workspace(&db).await;
        build_ctx(db)
    }

    fn analysis_error(code: u16) -> String {
        format!("Code: {code}. DB::Exception: analysis failure (test)")
    }

    fn execution_error(code: u16) -> String {
        format!("Code: {code}. DB::Exception: execution failure (test)")
    }

    fn envelope(error: &str, rejected: bool) -> String {
        query_error_response_with_rejection("analytics", error, rejected)
    }

    fn domain(text: &str) -> DomainOutcome {
        QueryDatasourceTool.result_domain_outcome(text)
    }

    #[tokio::test]
    async fn known_clickhouse_rejections_reach_model_without_a_dry_run() {
        for code in [47u16, 62, 184] {
            let error = analysis_error(code);
            for sql in [
                "SELECT page_url FROM events",
                "WITH v AS (SELECT 1) SELECT * FROM v",
                "SELECT page_url FROM events;",
                " \nselect\tpage_url FROM events;  ",
            ] {
                let probe = DryRunProbe::new(None);
                assert!(
                    query_error_is_recoverable(&probe, "clickhouse", sql, &error).await,
                    "{sql}"
                );
                assert_eq!(probe.calls(), 0, "known rejection must not dry-run: {sql}");
                let text = envelope(&error, true);
                assert_eq!(domain(&text), DomainOutcome::Rejected);
                let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["error"], error);
                assert_eq!(value["datasource"], "analytics");
            }
        }
    }

    #[tokio::test]
    async fn query_recovery_returns_illegal_aggregation_and_cte_rejections_to_model() {
        let error = "Code: 184. DB::Exception: Aggregate function any(sw) is found in GROUP BY in query. (ILLEGAL_AGGREGATION)";
        for sql in [
            "SELECT any(sw) FROM events GROUP BY screen",
            "WITH v AS (SELECT visitor_id, any(screen_width) AS sw FROM events GROUP BY visitor_id)\nSELECT sw FROM v",
            " \nwith v as (select 1) select * from v;  ",
        ] {
            let probe = DryRunProbe::new(None);
            assert!(
                query_error_is_recoverable(&probe, "clickhouse", sql, error).await,
                "{sql}"
            );
            assert_eq!(probe.calls(), 0);
            let text = envelope(error, true);
            assert_eq!(domain(&text), DomainOutcome::Rejected, "{sql}");
        }
    }

    #[tokio::test]
    async fn query_recovery_preserves_uncertainty_for_batches_and_mutations() {
        let identifier = analysis_error(47);
        for (kind, sql, error) in [
            (
                "clickhouse",
                "SELECT 1",
                "timeout after possible commit".to_string(),
            ),
            (
                "clickhouse",
                "SELECT 1",
                "Failed to parse ClickHouse response".to_string(),
            ),
            (
                "clickhouse",
                "SELECT 1",
                "wrapped: Code: 47. DB::Exception: unknown".to_string(),
            ),
            ("postgres", "SELECT 1", identifier.clone()),
            (
                "clickhouse",
                "INSERT INTO t VALUES (1)",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "# SELECT\nWITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH x AS (SELECT 1) # SELECT\nINSERT INTO t SELECT * FROM x",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH x AS (SELECT 1) #! SELECT\nINSERT INTO t SELECT * FROM x",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH 1 AS select INSERT INTO t SELECT 1",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH select AS (SELECT 7 AS v) INSERT INTO t SELECT v FROM select",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH 1 AS select, 2 AS x INSERT INTO t SELECT 1",
                identifier.clone(),
            ),
            // Conservative false negatives: keyword-named CTEs/aliases are
            // treated as mutations rather than risking a bypass.
            (
                "clickhouse",
                "WITH insert AS (SELECT 1) SELECT * FROM insert",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH 1 AS x SELECT 1 AS insert",
                identifier.clone(),
            ),
            ("clickhouse", "SELECTED page_url", identifier.clone()),
            (
                "clickhouse",
                "INSERT INTO t VALUES (1); SELECT page_url FROM events",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "INSERT INTO t VALUES (1); SELECT page_url FROM events;",
                identifier.clone(),
            ),
            (
                "clickhouse",
                "WITH v AS (SELECT 1) SELECT * FROM v; INSERT INTO t VALUES (1)",
                identifier.clone(),
            ),
        ] {
            let probe = DryRunProbe::new(None);
            assert!(
                !query_error_is_recoverable(&probe, kind, sql, &error).await,
                "{sql}: {error}"
            );
            assert_eq!(probe.calls(), 0, "must not dry-run {sql}: {error}");
            assert_eq!(
                domain(&envelope(&error, false)),
                DomainOutcome::Unknown
            );
        }

        // A mutation that starts with WITH must be rejected even when its
        // error is the 184 fast-path analysis code.
        let illegal_aggregation = analysis_error(184);
        let probe = DryRunProbe::new(None);
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
                &illegal_aggregation,
            )
            .await
        );
        assert_eq!(probe.calls(), 0);

        // Leading # and #! comments are skipped, so a genuine WITH...SELECT
        // remains recoverable.
        for sql in [
            "# note\nWITH x AS (SELECT 1) SELECT * FROM x",
            "#! note\nWITH x AS (SELECT 1) SELECT * FROM x",
        ] {
            let probe = DryRunProbe::new(None);
            assert!(
                query_error_is_recoverable(&probe, "clickhouse", sql, &illegal_aggregation)
                    .await,
                "{sql}"
            );
            assert_eq!(probe.calls(), 0);
        }
    }

    #[test]
    fn clickhouse_statement_scanner_rejects_top_level_mutations() {
        for sql in [
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "WITH 1 AS select INSERT INTO t SELECT 1",
            "WITH select AS (SELECT 7 AS v) INSERT INTO t SELECT v FROM select",
            "WITH 1 AS select, 2 AS x INSERT INTO t SELECT 1",
            "# SELECT\nWITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
            "WITH x AS (SELECT 1) # SELECT\nINSERT INTO t SELECT * FROM x",
            "WITH x AS (SELECT 1) #! SELECT\nINSERT INTO t SELECT * FROM x",
            "WITH insert AS (SELECT 1) SELECT * FROM insert",
            "WITH 1 AS x SELECT 1 AS insert",
            "INSERT INTO t SELECT 1",
            "INSERT INTO t VALUES (1); SELECT 1",
        ] {
            assert!(
                !super::clickhouse_read_only_query(sql),
                "must not be read-only: {sql}"
            );
        }
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "# note\nWITH x AS (SELECT 1) SELECT * FROM x",
            "#! note\nWITH x AS (SELECT 1) SELECT * FROM x",
            "-- note\nWITH x AS (SELECT 1) SELECT * FROM x",
            "/* note */ WITH x AS (SELECT 1) SELECT * FROM x",
            "WITH 'INSERT' AS x SELECT x",
            "WITH `insert` AS x SELECT x",
        ] {
            assert!(super::clickhouse_read_only_query(sql), "must be read-only: {sql}");
        }
    }

    #[tokio::test]
    async fn dry_run_confirms_only_analysis_errors() {
        // An unknown analysis code is confirmed by a dry run that repeats it.
        let original = analysis_error(43);
        let probe =
            DryRunProbe::new(Some(Ok(DryRunResult::failure(original.as_str(), None, None))));
        assert!(
            query_error_is_recoverable(&probe, "clickhouse", "SELECT 1", &original).await
        );
        assert_eq!(probe.calls(), 1);

        // A different analysis error does not prove the original failure.
        let probe = DryRunProbe::new(Some(Ok(DryRunResult::failure(
            analysis_error(47),
            None,
            None,
        ))));
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "SELECT 1",
                &analysis_error(43)
            )
            .await
        );
        assert_eq!(probe.calls(), 1);

        // A successful dry run means the original failure was execution-phase.
        let probe = DryRunProbe::new(Some(Ok(DryRunResult::success("Query valid"))));
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "SELECT 1",
                &execution_error(159)
            )
            .await
        );
        assert_eq!(probe.calls(), 1);

        // Server-shaped execution, admission and resource dry-run failures are
        // not proof that the original query was rejected before execution.
        for dry_run_code in [159u16, 202, 209, 241, 80] {
            let probe = DryRunProbe::new(Some(Ok(DryRunResult::failure(
                execution_error(dry_run_code),
                None,
                None,
            ))));
            assert!(
                !query_error_is_recoverable(
                    &probe,
                    "clickhouse",
                    "SELECT 1",
                    &execution_error(159)
                )
                .await,
                "dry-run code {dry_run_code} must stay uncertain"
            );
            assert_eq!(probe.calls(), 1);
        }

        // A different analysis error after an execution-phase original is not
        // proof that the original never started.
        let probe = DryRunProbe::new(Some(Ok(DryRunResult::failure(
            analysis_error(43),
            None,
            None,
        ))));
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "SELECT 1",
                &execution_error(159)
            )
            .await
        );
        assert_eq!(probe.calls(), 1);

        // A matching non-fast-path analysis code is confirmed.
        let original = analysis_error(42);
        let probe =
            DryRunProbe::new(Some(Ok(DryRunResult::failure(original.as_str(), None, None))));
        assert!(
            query_error_is_recoverable(&probe, "clickhouse", "SELECT 1", &original).await
        );
        assert_eq!(probe.calls(), 1);

        // Value-conversion/parsing codes can be raised at runtime and are not
        // in the analysis-only set, even when the dry run repeats them.
        for code in [70u16, 72, 376, 441, 467, 675, 676] {
            let original = execution_error(code);
            let probe = DryRunProbe::new(Some(Ok(DryRunResult::failure(
                original.as_str(),
                None,
                None,
            ))));
            assert!(
                !query_error_is_recoverable(&probe, "clickhouse", "SELECT 1", &original)
                    .await,
                "runtime-capable code {code} must stay uncertain"
            );
            assert_eq!(probe.calls(), 1);
        }

        // A non-server-shaped dry-run message with a matching code is not proof.
        let probe = DryRunProbe::new(Some(Ok(DryRunResult::failure(
            "Code: 43. not a DB::Exception",
            None,
            None,
        ))));
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "SELECT 1",
                &analysis_error(43)
            )
            .await
        );
        assert_eq!(probe.calls(), 1);

        // A dry-run transport failure is not proof.
        let probe = DryRunProbe::new(Some(Err(
            kyomi_connect_protocol::Error::Internal("connection reset".into())
        )));
        assert!(
            !query_error_is_recoverable(
                &probe,
                "clickhouse",
                "SELECT 1",
                &analysis_error(43)
            )
            .await
        );
        assert_eq!(probe.calls(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn dry_run_timeout_stays_uncertain() {
        assert!(
            !query_error_is_recoverable(
                &HangingProbe,
                "clickhouse",
                "SELECT 1",
                &analysis_error(43)
            )
            .await
        );
    }

    #[tokio::test]
    async fn query_datasource_real_tool_rejects_illegal_aggregation_cte() {
        let mut ctx = query_context().await;
        let error = analysis_error(184);
        let fixture = attach_clickhouse_connect(
            &mut ctx,
            error.clone(),
            DryRunResult::failure(error.as_str(), None, None),
        )
        .await;
        let sql = "WITH v AS (SELECT visitor_id, any(screen_width) AS sw FROM events GROUP BY visitor_id) SELECT sw FROM v";
        let text = QueryDatasourceTool
            .execute(
                serde_json::json!({"sql_query": sql, "datasource": "analytics"}),
                &ctx,
            )
            .await
            .expect("tool result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["query_rejected_before_execution"], true);
        assert_eq!(domain(&text), DomainOutcome::Rejected);
        assert_eq!(fixture.query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.dry_run_calls.load(Ordering::SeqCst), 0);
        finish_connect(&ctx, fixture).await;
    }

    #[tokio::test]
    async fn query_datasource_real_tool_confirms_unknown_analysis_error() {
        let mut ctx = query_context().await;
        let error = analysis_error(43);
        let fixture = attach_clickhouse_connect(
            &mut ctx,
            error.clone(),
            DryRunResult::failure(error.as_str(), None, None),
        )
        .await;
        let text = QueryDatasourceTool
            .execute(
                serde_json::json!({"sql_query": "SELECT 1", "datasource": "analytics"}),
                &ctx,
            )
            .await
            .expect("tool result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["query_rejected_before_execution"], true);
        assert_eq!(domain(&text), DomainOutcome::Rejected);
        assert_eq!(fixture.query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.dry_run_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.dry_run_sql.lock().unwrap().as_deref(),
            Some("SELECT 1")
        );
        finish_connect(&ctx, fixture).await;
    }

    #[tokio::test]
    async fn query_datasource_real_tool_keeps_execution_failure_uncertain() {
        let mut ctx = query_context().await;
        let error = execution_error(159);
        let fixture = attach_clickhouse_connect(
            &mut ctx,
            error,
            DryRunResult::success("Query valid"),
        )
        .await;
        let text = QueryDatasourceTool
            .execute(
                serde_json::json!({"sql_query": "SELECT 1", "datasource": "analytics"}),
                &ctx,
            )
            .await
            .expect("tool result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["query_rejected_before_execution"], false);
        assert_eq!(domain(&text), DomainOutcome::Unknown);
        assert_eq!(fixture.query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.dry_run_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.dry_run_sql.lock().unwrap().as_deref(),
            Some("SELECT 1")
        );
        finish_connect(&ctx, fixture).await;
    }

    #[tokio::test]
    async fn query_datasource_real_tool_keeps_different_analysis_error_uncertain() {
        let mut ctx = query_context().await;
        let original = execution_error(159);
        let fixture = attach_clickhouse_connect(
            &mut ctx,
            original,
            DryRunResult::failure(analysis_error(43), None, None),
        )
        .await;
        let text = QueryDatasourceTool
            .execute(
                serde_json::json!({"sql_query": "SELECT 1", "datasource": "analytics"}),
                &ctx,
            )
            .await
            .expect("tool result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["query_rejected_before_execution"], false);
        assert_eq!(domain(&text), DomainOutcome::Unknown);
        assert_eq!(fixture.query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.dry_run_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            fixture.dry_run_sql.lock().unwrap().as_deref(),
            Some("SELECT 1")
        );
        finish_connect(&ctx, fixture).await;
    }

    #[tokio::test]
    async fn query_datasource_real_tool_keeps_with_insert_uncertain() {
        let mut ctx = query_context().await;
        let error = analysis_error(184);
        let fixture = attach_clickhouse_connect(
            &mut ctx,
            error.clone(),
            DryRunResult::failure(error.as_str(), None, None),
        )
        .await;
        let text = QueryDatasourceTool
            .execute(
                serde_json::json!({
                    "sql_query": "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x",
                    "datasource": "analytics",
                }),
                &ctx,
            )
            .await
            .expect("tool result");
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["query_rejected_before_execution"], false);
        assert_eq!(domain(&text), DomainOutcome::Unknown);
        assert_eq!(fixture.query_calls.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.dry_run_calls.load(Ordering::SeqCst), 0);
        finish_connect(&ctx, fixture).await;
    }
}

// ---------------------------------------------------------------------------
// Arrow → JSON conversion
// ---------------------------------------------------------------------------

/// Convert an Arrow [`RecordBatch`] to a row-major `Vec<Vec<Value>>`.
///
/// This is the single authoritative place where Arrow columnar data is
/// converted to JSON values for the tool→LLM text boundary. A cell is JSON
/// `null` only where the database holds `NULL`: it reads every type the
/// browser's chart renderer reads, and shows the same value.
///
/// **Only call this at the tool output boundary.** The Arrow pipeline must
/// stay intact through query execution; JSON conversion belongs here, not
/// inside providers or the query executor.
///
/// # Errors
///
/// A value of a type that cannot be shown, naming its column and type.
pub fn record_batch_to_rows(
    batch: &arrow_array::RecordBatch,
) -> Result<Vec<Vec<Value>>, String> {
    let num_cols = batch.num_columns();
    let mut rows: Vec<Vec<Value>> = (0..batch.num_rows())
        .map(|_| Vec::with_capacity(num_cols))
        .collect();
    for col_idx in 0..num_cols {
        // One column at a time: the renderer looks cells up by column name,
        // and a result may repeat a name.
        let column = batch
            .project(&[col_idx])
            .map_err(|e| format!("Query result could not be read: {e}"))?;
        let field = column.schema().field(0).clone();
        let table = DataTable::from_record_batch(column.clone());
        let values = column.column(0);
        for (row_idx, row) in rows.iter_mut().enumerate() {
            let value = if values.is_null(row_idx) || *field.data_type() == DataType::Null {
                Value::Null
            } else {
                arrow_cell_to_json(values.as_ref(), &table, field.name(), row_idx).ok_or_else(
                    || {
                        format!(
                            "column \"{}\" has a {} value that Kyomi cannot show; \
                             cast the column to text or leave it out of the query",
                            field.name(),
                            field.data_type()
                        )
                    },
                )?
            };
            row.push(value);
        }
    }
    Ok(rows)
}

/// Convert a cell that is not null, or `None` if it cannot be shown.
///
/// `table` holds the column alone, for the types whose text is the renderer's.
fn arrow_cell_to_json(
    col: &dyn Array,
    table: &DataTable,
    name: &str,
    row_idx: usize,
) -> Option<Value> {
    let shown = || table.get_string(row_idx, name);
    Some(match col.data_type() {
        DataType::Utf8 | DataType::LargeUtf8 => Value::String(shown()?),
        DataType::Boolean => Value::Bool(col.as_any().downcast_ref::<BooleanArray>()?.value(row_idx)),
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => Value::Number(shown()?.parse().ok()?),
        // NaN and the infinities are not JSON numbers: they are sent as the
        // text the renderer draws.
        DataType::Float32 | DataType::Float64 | DataType::Decimal128(_, _) => {
            let text = shown()?;
            text.parse::<f64>()
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map_or(Value::String(text), Value::Number)
        }
        DataType::Date32 | DataType::Date64 | DataType::Time32(_) | DataType::Time64(_) => {
            Value::String(shown()?)
        }
        DataType::Timestamp(unit, zone) => {
            let (raw, per_second, nanos) = match unit {
                TimeUnit::Second => (
                    col.as_primitive::<TimestampSecondType>().value(row_idx),
                    1,
                    1_000_000_000,
                ),
                TimeUnit::Millisecond => (
                    col.as_primitive::<TimestampMillisecondType>().value(row_idx),
                    1_000,
                    1_000_000,
                ),
                TimeUnit::Microsecond => (
                    col.as_primitive::<TimestampMicrosecondType>().value(row_idx),
                    1_000_000,
                    1_000,
                ),
                TimeUnit::Nanosecond => (
                    col.as_primitive::<TimestampNanosecondType>().value(row_idx),
                    1_000_000_000,
                    1,
                ),
            };
            let time = chrono::DateTime::from_timestamp(
                raw.div_euclid(per_second),
                u32::try_from(raw.rem_euclid(per_second) * nanos).ok()?,
            )?;
            // The renderer's text, keeping every digit it would cut.
            let mut text = time.format("%Y-%m-%dT%H:%M:%S%.f").to_string();
            if zone.is_some() {
                text.push('Z');
            }
            Value::String(text)
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Maximum rows returned for chart data queries.
pub const CHART_QUERY_MAX_ROWS: u32 = 5000;

// ---------------------------------------------------------------------------
// Provider creation
// ---------------------------------------------------------------------------

/// Create a [`DatasourceProvider`] for a datasource, handling both direct and
/// Connect connection types.
///
/// For `connection_type == "connect"`: creates a [`ConnectProvider`] that routes
/// queries through the Kyomi Connect WebSocket agent.
///
/// For `connection_type == "direct"` (or any other value): resolves credentials,
/// then creates a direct provider via the datasource factory.
///
/// This is the single source of truth for provider creation in agent tools.
/// All agent tool code should use this instead of calling the datasource
/// provider constructor directly.
pub use kyomi_auth::chartml_validation::create_provider_for_datasource;

// ---------------------------------------------------------------------------
// Query execution
// ---------------------------------------------------------------------------

/// The names under which a row map holds a value of a kind of type. A result
/// may repeat a name, and the map keeps the last column of that name.
fn columns_of(schema: &arrow_schema::Schema, kind: fn(&DataType) -> bool) -> Vec<String> {
    let matching: std::collections::HashMap<&str, bool> = schema
        .fields()
        .iter()
        .map(|field| (field.name().as_str(), kind(field.data_type())))
        .collect();
    matching
        .into_iter()
        .filter(|(_, matches)| *matches)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// Result of executing a datasource query: column names + rows as dicts.
pub struct QueryRows {
    /// Column names in order.
    pub columns: Vec<String>,
    /// Each row as a `{column_name: value}` dict.
    pub rows: Vec<serde_json::Map<String, Value>>,
    /// The columns that hold numbers. A `NaN` or infinity among them is the
    /// only value written as a string.
    pub numeric_columns: Vec<String>,
    /// The columns that hold timestamps.
    pub timestamp_columns: Vec<String>,
}

impl QueryRows {
    /// The rows of `batch` under `columns`, its column names in order.
    pub(crate) fn from_batch(
        columns: Vec<String>,
        batch: Option<&arrow_array::RecordBatch>,
    ) -> Result<Self, String> {
        let rows = batch
            .map(record_batch_to_rows)
            .transpose()?
            .unwrap_or_default()
            .into_iter()
            .map(|row| columns.iter().cloned().zip(row).collect())
            .collect();
        let named = |kind| {
            batch
                .map(|batch| columns_of(batch.schema_ref(), kind))
                .unwrap_or_default()
        };
        Ok(Self {
            numeric_columns: named(DataType::is_numeric),
            timestamp_columns: named(|kind| matches!(kind, DataType::Timestamp(_, _))),
            columns,
            rows,
        })
    }
}

/// Execute a SQL query against a datasource and return structured results.
///
/// Handles the full lifecycle: resolve datasource → decrypt credentials →
/// create provider → execute → close provider.
///
/// # Errors
///
/// Returns a user-facing error string (not a `kyomi_core::Error`) so callers
/// can include it directly in tool responses.
pub async fn execute_datasource_query(
    ctx: &QueryContext,
    datasource_slug: &str,
    sql: &str,
    max_rows: Option<u32>,
) -> Result<QueryRows, String> {
    // 1. Resolve datasource
    let ds = kyomi_auth::datasource_service::resolve_datasource(
        &ctx.db,
        datasource_slug,
        &ctx.workspace_id,
        false,
    )
    .await
    .map_err(|e| format!("Failed to resolve datasource '{datasource_slug}': {e}"))?;

    // 2. Create provider (handles both direct and Connect datasources)
    let provider = create_provider_for_datasource(ctx, &ds).await?;

    // 3. Execute query
    let limit = max_rows.unwrap_or(CHART_QUERY_MAX_ROWS);
    let result = provider
        .execute_query(sql, Some(limit), None, false, None)
        .await
        .map_err(|e| {
            tracing::warn!(raw_error = %e, "datasource query error (sanitized for caller)");
            format!("Query execution failed: {}", kyomi_core::sanitize_error(&e.to_string()))
        })?;
    provider.close().await;

    // 4. Check status
    match result.status {
        kyomi_datasource_server::QueryStatus::Error => {
            let msg = result.error.unwrap_or_else(|| "Unknown error".into());
            tracing::warn!(raw_error = %msg, "datasource query status error (sanitized for caller)");
            return Err(format!("Query failed: {}", kyomi_core::sanitize_error(&msg)));
        }
        kyomi_datasource_server::QueryStatus::Success => {}
    }

    // 5. Convert to column names + dict rows
    let columns = result.columns.unwrap_or_default();
    let col_names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();

    let query_rows = QueryRows::from_batch(col_names, result.record_batch.as_ref())?;

    tracing::debug!(
        datasource = %datasource_slug,
        rows = query_rows.rows.len(),
        cols = query_rows.columns.len(),
        "Query executed successfully"
    );

    Ok(query_rows)
}

// ---------------------------------------------------------------------------
// ChartML SQL validation
// ---------------------------------------------------------------------------

/// Extract `(block_number, sql, datasource_slug)` triples from ChartML blocks
/// in markdown content. Only returns entries that have both `data.query` and
/// `data.datasource`.
pub fn extract_chartml_queries(text: &str) -> Vec<(usize, String, String)> {
    kyomi_core::chartml_validation::markdown_blocks(text).iter().enumerate()
        .filter_map(|(i, b)| kyomi_core::chartml_validation::validate_block(b, i + 1).ok().map(|v| (i + 1, v)))
        .flat_map(|(i, v)| kyomi_core::chartml_validation::sql_sources(&v, i))
        .filter_map(|s| s.datasource.map(|d| (s.block, s.sql, d))).collect()
}

/// Per-block SQL dry-run validation errors.
///
/// The primitive [`validate_chartml_sql`] (aggregate) wraps. Each entry's
/// `usize` is the block's **0-based position** in `chartml_re()`'s
/// capture-iteration order — `extract_chartml_queries`'s 1-based
/// `block_number` minus one. This is the same 0-based indexing contract
/// `agent.rs`'s `chartml_block_errors` and `strip_chartml_blocks` use; the
/// `Block N` text embedded in each message stays 1-based for readability,
/// but the index used for stripping is always 0-based. A block that passes
/// validation (or has no SQL source) contributes no entry.
///
/// All unavailable or failed dry-runs produce an error, including credential and connection failures.
pub async fn chartml_sql_block_errors(
    ctx: &QueryContext,
    content: &str,
) -> Vec<(usize, String)> {
    validate_chartml_complete(ctx, &kyomi_core::chartml_validation::markdown_blocks(content)).await
        .into_iter().map(|e| (e.block - 1, e.to_string())).collect()
}

/// Validate all SQL queries inside ChartML blocks via dry-run.
///
/// Returns `None` if all queries are valid (or there are no queries).
/// Returns `Some(error_message)` with details of any invalid SQL. Thin
/// aggregate wrapper over [`chartml_sql_block_errors`] — see that function
/// for the per-block primitive.
pub async fn validate_chartml_sql(
    ctx: &QueryContext,
    content: &str,
) -> Option<String> {
    let errors = chartml_sql_block_errors(ctx, content).await;
    if errors.is_empty() {
        None
    } else {
        let message = errors.iter().map(|(_, msg)| msg.as_str()).collect::<Vec<_>>().join("; ");
        Some(message)
    }
}

pub async fn validate_chartml_complete(ctx: &QueryContext, blocks: &[&str]) -> Vec<kyomi_core::chartml_validation::Diagnostic> {
    kyomi_core::chartml_validation::validate_blocks(blocks, |source| async move {
        kyomi_auth::chartml_validation::dry_run_datasource_query_detailed(ctx, source.datasource.as_deref().expect("orchestrator checked datasource"), &source.sql).await
    }).await
}

// ---------------------------------------------------------------------------
// Single-query dry-run
// ---------------------------------------------------------------------------

/// Dry-run a SQL query against a datasource to validate syntax.
///
/// Returns `Ok(())` on success or a user-facing error string on failure.
pub use kyomi_auth::chartml_validation::dry_run_datasource_query;

pub(super) use kyomi_auth::chartml_validation::log_dry_run_issue;

/// Preserve the existing internal-error classification while removing
/// connection details from transport errors returned by agent query tools.
pub(super) fn sanitize_query_transport_error(
    error: kyomi_connect_protocol::Error,
) -> kyomi_core::Error {
    tracing::warn!(error = %error, "Datasource query transport failed");
    kyomi_core::Error::Internal(kyomi_core::sanitize_error(&error.to_string()))
}

/// Sanitize both provider validation messages and transport errors before
/// either can reach an agent tool result or its caller.
pub(super) use kyomi_auth::chartml_validation::sanitize_dry_run_result;

#[cfg(test)]
mod dry_run_redaction_tests {
    use super::{sanitize_dry_run_result, sanitize_query_transport_error};

    const URL: &str = "http://clickhouse.example:8123/?database=analytics&password=secret123";

    #[test]
    fn sanitizes_provider_validation_message() {
        let driver = kyomi_datasource_server::DryRunResult::failure(
            format!("ClickHouse request failed for {URL}"),
            Some(2),
            Some(4),
        );
        let result = sanitize_dry_run_result(Ok(driver)).expect("provider returned a result");
        assert!(!result.valid);
        assert_eq!((result.line, result.column), (Some(2), Some(4)));
        assert!(result.message.contains("[connection details redacted]"));
        assert!(!result.message.contains("secret123"));
        assert!(!result.message.contains("password="));
    }

    #[test]
    fn sanitizes_provider_error() {
        let error = kyomi_connect_protocol::Error::Provider(format!(
            "ClickHouse request failed for {URL}"
        ));
        let message = sanitize_dry_run_result(Err(error)).expect_err("provider failed");
        assert!(message.starts_with("Dry-run failed:"));
        assert!(message.contains("[connection details redacted]"));
        assert!(!message.contains("secret123"));
        assert!(!message.contains("password="));
    }

    #[test]
    fn sanitizes_query_transport_error() {
        let error = kyomi_connect_protocol::Error::Provider(format!(
            "ClickHouse request failed for {URL}"
        ));
        let output = sanitize_query_transport_error(error).to_string();
        assert!(output.contains("[connection details redacted]"));
        assert!(!output.contains("secret123"));
        assert!(!output.contains("password="));
    }
}

#[cfg(test)]
mod arrow_to_json_tests {
    use std::sync::Arc;

    use arrow_array::{
        TimestampMicrosecondArray,
        ArrayRef, BinaryArray, Date64Array, Decimal128Array, Float32Array, Float64Array, Int8Array, NullArray,
        RecordBatch, Time64MicrosecondArray, TimestampNanosecondArray, UInt32Array,
    };
    use arrow_schema::DataType;
    use serde_json::{Value, json};

    #[test]
    fn a_repeated_name_is_numeric_only_when_its_last_column_is() {
        let field = |name: &str, kind| arrow_schema::Field::new(name, kind, true);
        let schema = arrow_schema::Schema::new(vec![
            field("id", arrow_schema::DataType::Int64),
            field("id", arrow_schema::DataType::Utf8),
            field("code", arrow_schema::DataType::Utf8),
            field("code", arrow_schema::DataType::Float64),
        ]);
        assert_eq!(super::columns_of(&schema, DataType::is_numeric), ["code"]);
    }

    use super::record_batch_to_rows;

    fn cells(column: ArrayRef) -> Vec<Value> {
        let batch = RecordBatch::try_from_iter([("v", column)]).unwrap();
        record_batch_to_rows(&batch)
            .unwrap()
            .into_iter()
            .map(|mut row| row.remove(0))
            .collect()
    }

    /// Every type the chart renderer reads shows a value on the server too.
    #[test]
    fn every_type_the_browser_shows_has_a_value() {
        assert_eq!(
            cells(Arc::new(Float64Array::from(vec![
                Some(1.5),
                Some(f64::NAN),
                Some(f64::INFINITY),
                Some(f64::NEG_INFINITY),
                None,
            ]))),
            [json!(1.5), json!("NaN"), json!("inf"), json!("-inf"), json!(null)]
        );
        assert_eq!(cells(Arc::new(Float32Array::from(vec![1.5]))), [json!(1.5)]);
        assert_eq!(cells(Arc::new(Int8Array::from(vec![-5]))), [json!(-5)]);
        assert_eq!(cells(Arc::new(UInt32Array::from(vec![7]))), [json!(7)]);
        assert_eq!(
            cells(Arc::new(
                Decimal128Array::from(vec![12345])
                    .with_precision_and_scale(10, 2)
                    .unwrap()
            )),
            [json!(123.45)]
        );
        assert_eq!(
            cells(Arc::new(Time64MicrosecondArray::from(vec![
                11_045_500_000,
                -3_723_000_000,
                360_000_000_000,
            ]))),
            [json!("03:04:05"), json!("-01:02:03"), json!("100:00:00")]
        );
        assert_eq!(
            cells(Arc::new(Date64Array::from(vec![86_400_000]))),
            [json!("1970-01-02")]
        );
        // The renderer's form: `Z` only for a column with a time zone, no
        // fraction on a whole second, and every digit there is.
        assert_eq!(
            cells(Arc::new(TimestampNanosecondArray::from(vec![
                1_000_000_000,
                1_500_000_000,
                1_000_000_001,
            ]))),
            [
                json!("1970-01-01T00:00:01"),
                json!("1970-01-01T00:00:01.500"),
                json!("1970-01-01T00:00:01.000000001"),
            ]
        );
        assert_eq!(
            cells(Arc::new(
                TimestampMicrosecondArray::from(vec![1_000_000, 1_000_500]).with_timezone("UTC")
            )),
            [json!("1970-01-01T00:00:01Z"), json!("1970-01-01T00:00:01.000500Z")]
        );
        assert_eq!(cells(Arc::new(NullArray::new(1))), [json!(null)]);
    }

    #[test]
    fn a_type_that_cannot_be_shown_fails_naming_column_and_type() {
        let column: ArrayRef = Arc::new(BinaryArray::from(vec![&b"x"[..]]));
        let batch = RecordBatch::try_from_iter([("payload", column)]).unwrap();

        let error = record_batch_to_rows(&batch).unwrap_err();

        assert!(error.contains("column \"payload\""), "{error}");
        assert!(error.contains("Binary"), "{error}");
    }

    #[test]
    fn columns_with_one_name_keep_their_own_values() {
        let first: ArrayRef = Arc::new(Int8Array::from(vec![1]));
        let second: ArrayRef = Arc::new(Int8Array::from(vec![2]));
        let batch = RecordBatch::try_from_iter([("v", first), ("v", second)]).unwrap();

        assert_eq!(
            record_batch_to_rows(&batch).unwrap(),
            [[json!(1), json!(2)]]
        );
    }
}
