// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chart data resolver — executes datasource queries in ChartML specs.
//!
//! The chart renderer (and MCP App) only work with inline data. This module
//! checks if a chart spec has `data.datasource` + `data.query` (needs query
//! execution) or an `mcp` source (needs a tool call on an MCP connection) and
//! converts it to inline `{ provider: "inline", rows: [...] }`.
//!
//! Ports Python's `chart_data_resolver.py`.

use std::collections::HashSet;

use arrow_array::{Array, StringViewArray};
use chartml_core::spec::InlineData;
use chartml_core::RenderOptions;
use kyomi_auth::mcp_call::{McpActor, McpCallError};
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use serde_json::{json, Map, Value};
use tracing;

use super::mcp_table::{mcp_table, McpTableError, McpTableSource};
use super::query_utils::{
    execute_datasource_query, record_batch_to_rows, QueryRows, CHART_QUERY_MAX_ROWS,
};
use super::QueryContext;
use crate::chartml_factory;

/// Why a chart's data could not be resolved.
#[derive(Debug, thiserror::Error)]
pub enum ChartDataError {
    /// A database source failed.
    #[error("{0}")]
    Database(String),
    /// An `mcp` source failed: the message the person sees in place of the
    /// chart, the same text the browser shows.
    #[error("{message}")]
    Mcp {
        message: String,
        /// The connection's slug, where signing in to it would help.
        sign_in_to: Option<String>,
    },
}

impl From<McpTableError> for ChartDataError {
    fn from(error: McpTableError) -> Self {
        let sign_in_to = match &error {
            McpTableError::Call(call) => call.sign_in_to().map(str::to_owned),
            McpTableError::Decode(_) => None,
        };
        Self::Mcp {
            message: error.to_string(),
            sign_in_to,
        }
    }
}

// ---------------------------------------------------------------------------
// Reserved data keys
// ---------------------------------------------------------------------------

/// Keys that indicate an unnamed (single) data source, not named sources.
/// Matches Python's `_RESERVED_DATA_KEYS` and frontend's `RESERVED_DATA_KEYS`.
fn reserved_data_keys() -> HashSet<&'static str> {
    ["datasource", "provider", "query", "rows", "url", "cache"]
        .into_iter()
        .collect()
}

/// Check if spec.data uses named sources (not an unnamed source).
fn is_named_sources(data: &Map<String, Value>) -> bool {
    let reserved = reserved_data_keys();
    !data.keys().any(|k| reserved.contains(k.as_str()))
        // `mcp` holding a connection slug marks one MCP source; a source that
        // is merely named `mcp` holds a descriptor.
        && !is_mcp_source(data)
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Writes each of the chart's own `params` defaults over the values that are
/// exactly `"$id"`, as ChartML does before it fetches. The server has no
/// controls, so the default is the parameter's value here.
fn apply_param_defaults(spec: &mut Value) {
    fn write(value: &mut Value, defaults: &Map<String, Value>) {
        match value {
            Value::String(text) => {
                if let Some(default) = text.strip_prefix('$').and_then(|id| defaults.get(id)) {
                    *value = default.clone();
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| write(item, defaults)),
            Value::Object(entries) => entries.values_mut().for_each(|item| write(item, defaults)),
            _ => {}
        }
    }
    let defaults: Map<String, Value> = spec
        .get("params")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| Some((p.get("id")?.as_str()?.to_string(), p.get("default")?.clone())))
        .collect();
    if !defaults.is_empty() {
        write(spec, &defaults);
    }
}

/// Resolve ChartML chart data by executing queries if needed.
///
/// Checks the `data` section of a ChartML spec and, if it contains
/// `datasource` + `query` or an `mcp` source, fetches the data as the user in
/// `ctx` and replaces the source with inline rows.
///
/// Handles:
/// - String references (logged, returned as-is)
/// - Already-inline data (returned as-is)
/// - Named sources (each resolved independently)
/// - Unnamed single source (resolved directly)
pub async fn resolve_chart_data(
    spec: &Value,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
) -> Result<Value, ChartDataError> {
    let mut spec = spec.clone();
    apply_param_defaults(&mut spec);

    let data = match spec.get("data") {
        Some(d) => d.clone(),
        None => return Ok(spec),
    };

    // Case 1: data is a string (reference to named source) — not supported
    if data.is_string() {
        tracing::warn!(
            source = data.as_str().unwrap_or("?"),
            "ChartML data references named source — not resolved"
        );
        return Ok(spec);
    }

    // Case 2: data is not an object — nothing to do
    let data_obj = match data.as_object() {
        Some(obj) => obj,
        None => return Ok(spec),
    };

    // Case 3: already has inline rows
    if data_obj.get("provider").and_then(|v| v.as_str()) == Some("inline")
        || data_obj.contains_key("rows")
    {
        tracing::debug!("ChartML data already has inline rows");
        return Ok(spec);
    }

    let transformed = spec.get("transform").is_some();
    let shows_rows = shows_query_rows(&spec);

    // Case 4: Named sources
    if is_named_sources(data_obj) {
        let joined = transformed || data_obj.len() > 1;
        // A chart's only source is drawn as it came, named or not.
        let shows_rows = shows_rows && data_obj.len() == 1;
        let (resolved_data, columns) =
            resolve_named_sources(data_obj, ctx, mcp, shows_rows, joined).await?;
        // A lone queried source that is not transformed is left unnamed, so it
        // is drawn exactly as an unnamed one.
        spec["data"] = match resolved_data.values().next() {
            Some(only) if data_obj.len() == 1 && !transformed && !columns.is_empty() => only.clone(),
            _ => Value::Object(resolved_data),
        };
        if data_obj.len() == 1 {
            name_table_columns(&mut spec, columns);
        }
        return Ok(spec);
    }

    // Case 5: Unnamed single source
    let (resolved_data, columns) =
        resolve_single_source(data_obj, ctx, mcp, shows_rows, transformed).await?;
    spec["data"] = resolved_data;
    name_table_columns(&mut spec, columns);
    Ok(spec)
}

// ---------------------------------------------------------------------------
// Named sources
// ---------------------------------------------------------------------------

/// Resolve each named data source individually.
///
/// Named sources look like:
/// ```yaml
/// data:
///   sales:
///     datasource: my-db
///     query: SELECT * FROM sales
///   targets:
///     provider: inline
///     rows: [...]
/// ```
async fn resolve_named_sources(
    data: &Map<String, Value>,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
    shows_rows: bool,
    joined: bool,
) -> Result<(Map<String, Value>, Vec<String>), ChartDataError> {
    let mut resolved = Map::new();
    // The last resolved source's column names, in order.
    let mut columns = Vec::new();

    for (source_name, source_spec) in data {
        let source_obj = match source_spec.as_object() {
            Some(obj) => obj,
            None => {
                resolved.insert(source_name.clone(), source_spec.clone());
                continue;
            }
        };

        // Already has inline rows — keep as-is
        if source_obj.get("provider").and_then(|v| v.as_str()) == Some("inline")
            || source_obj.contains_key("rows")
        {
            resolved.insert(source_name.clone(), source_spec.clone());
            continue;
        }

        if is_mcp_source(source_obj) {
            let (inline, names) = resolve_mcp_source(source_obj, ctx, mcp).await?;
            columns = names;
            resolved.insert(source_name.clone(), inline);
            continue;
        }

        // Needs query execution
        let query = match source_obj.get("query").and_then(|v| v.as_str()) {
            Some(q) => q,
            None => {
                resolved.insert(source_name.clone(), source_spec.clone());
                continue;
            }
        };

        let Some(datasource_slug) = source_obj.get("datasource").and_then(|v| v.as_str()) else {
            resolved.insert(source_name.clone(), source_spec.clone());
            continue;
        };

        let rows = execute_datasource_query(
            ctx,
            datasource_slug,
            query,
            Some(CHART_QUERY_MAX_ROWS),
        )
        .await
        .map_err(|e| {
            ChartDataError::Database(format!("Failed to resolve named source '{source_name}': {e}"))
        })?;

        columns = rows.columns.clone();
        let inline_rows = chart_rows(rows, shows_rows, joined);

        tracing::info!(
            source = %source_name,
            rows = inline_rows.len(),
            "Resolved named source"
        );

        resolved.insert(
            source_name.clone(),
            json!({ "provider": "inline", "rows": inline_rows }),
        );
    }

    Ok((resolved, columns))
}

// ---------------------------------------------------------------------------
// Single (unnamed) source
// ---------------------------------------------------------------------------

/// Resolve an unnamed single data source with datasource + query. Also
/// returns the result's column names in order, which row maps do not keep.
async fn resolve_single_source(
    data: &Map<String, Value>,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
    shows_rows: bool,
    transformed: bool,
) -> Result<(Value, Vec<String>), ChartDataError> {
    if is_mcp_source(data) {
        return resolve_mcp_source(data, ctx, mcp).await;
    }

    let query = match data.get("query").and_then(|v| v.as_str()) {
        Some(q) => q,
        None => {
            tracing::debug!("ChartML data has no query to execute");
            return Ok((Value::Object(data.clone()), Vec::new()));
        }
    };

    let Some(datasource_slug) = data.get("datasource").and_then(|v| v.as_str()) else {
        tracing::warn!("ChartML data has query but no datasource specified");
        return Ok((Value::Object(data.clone()), Vec::new()));
    };

    let rows = execute_datasource_query(
        ctx,
        datasource_slug,
        query,
        Some(CHART_QUERY_MAX_ROWS),
    )
    .await
    .map_err(ChartDataError::Database)?;

    let columns = rows.columns.clone();
    let inline_rows = chart_rows(rows, shows_rows, transformed);

    tracing::info!(rows = inline_rows.len(), "Resolved chart data");

    Ok((json!({ "provider": "inline", "rows": inline_rows }), columns))
}

// ---------------------------------------------------------------------------
// Chart rows
// ---------------------------------------------------------------------------

/// Whether a chart with one source prints its query's rows as they
/// came: a table or metric with no `transform`.
fn shows_query_rows(spec: &Value) -> bool {
    spec.get("transform").is_none()
        && matches!(
            crate::chartml_utils::get_visualize_type(spec).as_deref(),
            Some("table" | "metric")
        )
}

/// Name a table's columns in the query's order, when the chart names none and
/// prints the rows as they came. ChartML's `fetch` sorts them otherwise.
fn name_table_columns(spec: &mut Value, columns: Vec<String>) {
    let unnamed_table = spec.get("transform").is_none()
        && crate::chartml_utils::get_visualize_type(spec).as_deref() == Some("table")
        && ["columns", "rows"].iter().all(|key| match spec["visualize"].get(key) {
            None | Some(Value::Null) => true,
            Some(Value::Array(list)) => list.is_empty(),
            Some(_) => false,
        });
    if !unnamed_table || columns.is_empty() {
        return;
    }
    let mut named = HashSet::new();
    spec["visualize"]["columns"] = columns
        .into_iter()
        .filter(|name| named.insert(name.clone()))
        .map(|name| json!({ "field": name }))
        .collect();
}

/// The rows a chart is given for a query's result.
///
/// A chart that prints the rows as they came has their whole numbers written as
/// integers, as the browser prints them: the drivers give every number as a
/// float.
///
/// JSON has no `NaN` or infinity, so they arrive as words, and ChartML reads a
/// column holding a word as text. Only a chart that prints the rows keeps them;
/// any other gets a gap, and its column stays numeric.
///
/// Timestamps of rows that are `joined` (a `transform`, or more than one
/// source) all get six digits and a `Z`, so they match and compare in SQL.
/// Rows drawn as they came get the browser's text.
fn chart_rows(mut result: QueryRows, shows_rows: bool, joined: bool) -> Vec<Value> {
    for row in &mut result.rows {
        for column in &result.timestamp_columns {
            let Some(Value::String(text)) = row.get_mut(column) else {
                continue;
            };
            *text = chart_timestamp(text, joined);
        }
        for column in &result.numeric_columns {
            let Some(value) = row.get_mut(column) else {
                continue;
            };
            if shows_rows {
                *value = whole_number_as_integer(value.take());
            } else if value.is_string() {
                *value = Value::Null;
            }
        }
    }
    result.rows.into_iter().map(Value::Object).collect()
}

/// A converted timestamp as chart rows carry it (see [`chart_rows`]).
fn chart_timestamp(text: &str, joined: bool) -> String {
    let (time, zone) = match text.strip_suffix('Z') {
        Some(time) => (time, "Z"),
        None => (text, ""),
    };
    let (seconds, fraction) = time.split_once('.').unwrap_or((time, ""));
    if joined {
        format!("{seconds}.{fraction:0<6.6}Z")
    } else if fraction.is_empty() {
        format!("{seconds}{zone}")
    } else {
        format!("{seconds}.{fraction:0<3.3}{zone}")
    }
}

// ---------------------------------------------------------------------------
// Final rows
// ---------------------------------------------------------------------------

/// A resolved chart with the rows it draws as its one inline source, and no
/// `transform`: what reads rows from the spec itself (a native table or metric,
/// a chart app) sees what a drawn chart would.
///
/// A chart with a `transform` or named sources takes ChartML's own `fetch` and
/// `transform`, with `components` registered; any other chart is returned as it
/// came. A source with rows is calculated over those rows alone; any other is
/// left to ChartML, which on the server has nothing that fetches it (a web
/// address is refused by [`chartml_factory`]'s provider).
pub async fn with_final_rows(mut spec: Value, components: &[String]) -> Result<Value, String> {
    let named = spec
        .get("data")
        .and_then(Value::as_object)
        .is_some_and(is_named_sources);
    if !named && spec.get("transform").is_none() {
        return Ok(spec);
    }

    let data = spec.get("data").cloned().unwrap_or_default();
    let sources: Vec<(Option<&String>, &Value)> = match data.as_object() {
        Some(sources) if named => sources.iter().map(|(n, s)| (Some(n), s)).collect(),
        _ => vec![(None, &data)],
    };
    let mut inline = Map::new();
    let mut single = Value::Null;
    let mut empty = true;
    for (name, source) in sources {
        let source = match source.get("rows").and_then(Value::as_array) {
            Some(rows) => {
                empty &= rows.is_empty();
                json!({ "provider": "inline", "rows": rows })
            }
            None => {
                empty = false;
                source.clone()
            }
        };
        match name {
            Some(name) => {
                inline.insert(name.clone(), source);
            }
            None => single = source,
        }
    }

    // No rows have no columns for a calculation to name: there is no data.
    let (rows, columns) = if empty {
        (Vec::new(), Vec::new())
    } else {
        if let Some(chart) = spec.as_object_mut() {
            let data = if named { Value::Object(inline) } else { single };
            chart.insert("data".into(), data);
        }
        calculate(&spec, components).await?
    };
    if let Some(chart) = spec.as_object_mut() {
        chart.remove("transform");
        chart.insert("data".into(), json!({ "provider": "inline", "rows": rows }));
    }
    name_table_columns(&mut spec, columns);
    Ok(spec)
}

/// The rows ChartML's `fetch` and `transform` end with for `spec`, their
/// columns, in the order the result has them.
async fn calculate(
    spec: &Value,
    components: &[String],
) -> Result<(Vec<Value>, Vec<String>), String> {
    let yaml = serde_yaml::to_string(spec).map_err(|e| e.to_string())?;
    let mut chartml = chartml_factory::create_chartml();
    kyomi_chartml_document::register_chartml_components(&mut chartml, components)?;
    let options = RenderOptions::default();
    let fetched = chartml.fetch(&yaml, &options).await.map_err(|e| e.to_string())?;
    let table = chartml
        .transform(fetched, &options)
        .await
        .map_err(|e| e.to_string())?
        .data;

    let columns = table.field_names();
    let batch = table.record_batch();
    let rows = table.to_rows().into_iter().enumerate().map(|(index, mut row)| {
        let row = columns.iter().enumerate().map(|(column, name)| {
            // `to_rows` has no `Utf8View` arm, which is what SQL casts to text.
            let text = batch.column(column).as_any().downcast_ref::<StringViewArray>();
            let value = match text {
                Some(text) if text.is_valid(index) => Value::from(text.value(index)),
                _ => whole_number_as_integer(row.remove(name).unwrap_or_default()),
            };
            (name.clone(), value)
        });
        Value::Object(row.collect())
    });
    Ok((rows.collect(), columns))
}

// ---------------------------------------------------------------------------
// MCP sources
// ---------------------------------------------------------------------------

/// `mcp` holding a connection slug marks an MCP source.
fn is_mcp_source(source: &Map<String, Value>) -> bool {
    source.get("mcp").is_some_and(Value::is_string)
}

/// A whole float written as an integer, so the server's tables and metrics
/// print `3` as the browser does, not `3.0`. The MCP `result` decoder types
/// every number as a float.
fn whole_number_as_integer(value: Value) -> Value {
    // Every integer up to 2^53 is exact as a float.
    const EXACT: f64 = 9_007_199_254_740_992.0;
    match value.as_f64() {
        Some(number) if value.is_f64() && number.fract() == 0.0 && number.abs() <= EXACT => {
            Value::from(number as i64)
        }
        _ => value,
    }
}

/// Call the tool an `mcp` source names, as the user in `ctx`, and replace the
/// source with the table its `result:` block reads. A table over
/// [`CHART_QUERY_MAX_ROWS`] is an error: there is no `LIMIT` to push down to a
/// tool, and it is not cut.
async fn resolve_mcp_source(
    source: &Map<String, Value>,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
) -> Result<(Value, Vec<String>), ChartDataError> {
    let invalid = |message: String| ChartDataError::Mcp {
        message,
        sign_in_to: None,
    };
    let missing = |key: &str| invalid(format!("an mcp source requires `{key}`"));
    let source: InlineData = serde_json::from_value(Value::Object(source.clone()))
        .map_err(|error| invalid(format!("Invalid mcp source: {error}")))?;
    let connection = source.mcp.as_deref().ok_or_else(|| missing("mcp"))?;
    let tool = source.tool.as_deref().ok_or_else(|| missing("tool"))?;
    let result = source.result.as_ref().ok_or_else(|| missing("result"))?;
    let arguments = match source.arguments {
        None => Map::new(),
        Some(Value::Object(arguments)) => arguments,
        Some(_) => return Err(invalid("`arguments` must be an object".into())),
    };

    let actor = McpActor {
        workspace_id: &ctx.workspace_id,
        user_id: &ctx.user_id,
    };
    let table = mcp_table(
        mcp,
        &ctx.db,
        &ctx.encryption_key,
        actor,
        McpTableSource {
            connection,
            tool,
            arguments,
            result,
        },
    )
    .await?;
    if table.num_rows() > CHART_QUERY_MAX_ROWS as usize {
        return Err(McpTableError::from(McpCallError::TooLarge(CHART_QUERY_MAX_ROWS)).into());
    }

    let batch = table.record_batch();
    let columns = table.field_names();
    let rows: Vec<Value> = record_batch_to_rows(batch)
        .map_err(invalid)?
        .into_iter()
        .map(|row| {
            let row = row.into_iter().map(whole_number_as_integer);
            Value::Object(columns.iter().cloned().zip(row).collect())
        })
        .collect();
    tracing::info!(%connection, rows = rows.len(), "Resolved MCP chart data");
    Ok((json!({ "provider": "inline", "rows": rows }), columns))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// The `value` cells of the chart rows for a query that returned a `NaN`,
    /// a number, and the text `NaN`.
    fn chart_values(spec: Value) -> Vec<Value> {
        let row = |value: Value| {
            let mut row = Map::new();
            row.insert("value".into(), value);
            row.insert("label".into(), json!("NaN"));
            row
        };
        let result = QueryRows {
            columns: vec!["value".into(), "label".into()],
            rows: vec![row(json!("NaN")), row(json!(5.0)), row(json!("-inf"))],
            numeric_columns: vec!["value".into()],
            timestamp_columns: Vec::new(),
        };
        let rows = chart_rows(result, shows_query_rows(&spec), spec.get("transform").is_some());
        assert!(rows.iter().all(|row| row["label"] == "NaN"));
        rows.into_iter().map(|row| row["value"].clone()).collect()
    }

    #[tokio::test]
    async fn a_sum_over_rows_with_a_nan_adds_the_numbers() {
        let sql = "SELECT SUM(value) AS total FROM source";
        let rows = chart_values(json!({
            "transform": {"sql": sql},
            "visualize": {"type": "table"},
        }))
        .into_iter()
        .map(|value| json!({ "value": value }))
        .collect::<Vec<_>>();
        let chart = calculated(json!({"provider": "inline", "rows": rows}), sql);

        let spec = with_final_rows(chart, &[]).await.expect("rows");

        assert_eq!(spec["data"]["rows"], json!([{ "total": 5 }]));
    }

    #[test]
    fn a_table_or_metric_of_query_rows_shows_the_word() {
        for kind in ["table", "metric"] {
            assert_eq!(
                chart_values(json!({"visualize": {"type": kind}})),
                [json!("NaN"), json!(5), json!("-inf")],
            );
        }
    }

    /// The drivers give every number as a float, integer columns included.
    #[test]
    fn a_whole_number_in_a_table_of_query_rows_is_an_integer() {
        let mut row = Map::new();
        row.insert("id".into(), json!(1.0));
        let result = QueryRows {
            columns: vec!["id".into()],
            rows: vec![row],
            numeric_columns: vec!["id".into()],
            timestamp_columns: Vec::new(),
        };

        assert_eq!(chart_rows(result, true, false), [json!({ "id": 1 })]);
    }

    #[test]
    fn a_number_beside_a_word_prints_as_the_browser_prints_it() {
        let rows: Vec<chartml_core::data::Row> = chart_values(json!({"visualize": {"type": "table"}}))
            .into_iter()
            .map(|value| [("value".to_string(), value)].into_iter().collect())
            .collect();
        let data = chartml_core::data::DataTable::from_rows(&rows).expect("chart rows");

        assert_eq!(data.get_string(1, "value").as_deref(), Some("5"));
    }

    #[test]
    fn a_plotted_or_calculated_chart_has_a_gap_and_stays_numeric() {
        let gap = [Value::Null, json!(5.0), Value::Null];
        let summed = json!({
            "transform": {"sql": "SELECT SUM(value) FROM source"},
            "visualize": {"type": "table"},
        });
        assert_eq!(chart_values(json!({"visualize": {"type": "line"}})), gap);
        assert_eq!(chart_values(summed), gap);

        let rows: Vec<chartml_core::data::Row> = gap
            .into_iter()
            .map(|value| [("value".to_string(), value)].into_iter().collect())
            .collect();
        let data = chartml_core::data::DataTable::from_rows(&rows).expect("chart rows");
        assert_eq!(data.get_f64(1, "value"), Some(5.0));
    }

    #[test]
    fn reserved_keys_match_python() {
        let keys = reserved_data_keys();
        assert!(keys.contains("datasource"));
        assert!(keys.contains("provider"));
        assert!(keys.contains("query"));
        assert!(keys.contains("rows"));
        assert!(keys.contains("url"));
        assert!(keys.contains("cache"));
        assert_eq!(keys.len(), 6);
    }

    #[test]
    fn is_named_sources_detects_named() {
        let data: Map<String, Value> = serde_json::from_value(json!({
            "sales": { "datasource": "db", "query": "SELECT 1" },
            "targets": { "provider": "inline", "rows": [] }
        }))
        .unwrap();
        assert!(is_named_sources(&data));
    }

    #[test]
    fn is_named_sources_detects_unnamed() {
        let data: Map<String, Value> = serde_json::from_value(json!({
            "datasource": "my-db",
            "query": "SELECT 1"
        }))
        .unwrap();
        assert!(!is_named_sources(&data));
    }

    #[test]
    fn is_named_sources_reads_an_mcp_call_as_one_source() {
        let call = serde_json::json!({"mcp": "tracker", "tool": "list_issues"});
        assert!(!is_named_sources(call.as_object().expect("object")));
        let named = serde_json::json!({"mcp": {"datasource": "db", "query": "SELECT 1"}});
        assert!(is_named_sources(named.as_object().expect("object")));
    }

    #[test]
    fn is_named_sources_inline_rows() {
        let data: Map<String, Value> = serde_json::from_value(json!({
            "rows": [{"a": 1}]
        }))
        .unwrap();
        assert!(!is_named_sources(&data));
    }

    #[test]
    fn is_named_sources_provider_inline() {
        let data: Map<String, Value> = serde_json::from_value(json!({
            "provider": "inline",
            "rows": [{"x": 1}]
        }))
        .unwrap();
        assert!(!is_named_sources(&data));
    }

    /// One timestamp column as the database path reads it.
    fn timestamps(name: &str, micros: &[i64], zone: Option<&str>) -> QueryRows {
        let column = arrow_array::TimestampMicrosecondArray::from(micros.to_vec())
            .with_timezone_opt(zone);
        let batch = arrow_array::RecordBatch::try_from_iter([(
            name,
            std::sync::Arc::new(column) as arrow_array::ArrayRef,
        )])
        .expect("batch");
        QueryRows::from_batch(vec![name.to_string()], Some(&batch)).expect("rows")
    }

    /// 2026-01-02 03:04:05 UTC, then half a second and 123456 µs later.
    const INSTANTS: [i64; 3] = [
        1_767_323_045_000_000,
        1_767_323_045_500_000,
        1_767_323_046_123_456,
    ];

    /// Rows drawn as they came carry the text the browser's renderer draws.
    #[test]
    fn drawn_timestamps_are_the_browsers_text() {
        for (zone, z) in [(None, ""), (Some("UTC"), "Z")] {
            let rows = chart_rows(timestamps("at", &INSTANTS, zone), false, false);
            let expected = [
                "2026-01-02T03:04:05",
                "2026-01-02T03:04:05.500",
                "2026-01-02T03:04:06.123",
            ]
            .map(|at| json!({ "at": format!("{at}{z}") }));
            assert_eq!(rows, expected);
        }
    }

    /// The text every timestamp had before: a join of a column with a time zone
    /// and one without still matches equal instants.
    #[tokio::test]
    async fn joined_timestamps_keep_matching_as_before() {
        let before = [
            "2026-01-02T03:04:05.000000Z",
            "2026-01-02T03:04:05.500000Z",
            "2026-01-02T03:04:06.123456Z",
        ];
        let zoned = chart_rows(timestamps("at", &INSTANTS, Some("UTC")), false, true);
        let unzoned = chart_rows(timestamps("at", &INSTANTS, None), false, true);
        assert_eq!(zoned, before.map(|at| json!({ "at": at })));
        assert_eq!(unzoned, zoned);

        let chart = calculated(
            json!({
                "a": {"provider": "inline", "rows": zoned},
                "b": {"provider": "inline", "rows": unzoned},
            }),
            "SELECT a.at AS at FROM a JOIN b ON a.at = b.at ORDER BY 1",
        );
        let spec = with_final_rows(chart, &[]).await.expect("rows");

        assert_eq!(spec["data"]["rows"], Value::from(zoned));
    }

    /// A server-drawn line over a timestamp without a time zone draws the same
    /// marks as from the text it had before, whatever the machine's zone.
    #[test]
    fn a_line_over_unzoned_timestamps_is_drawn_as_before() {
        let marks = |ats: Vec<Value>| {
            let rows: Vec<Value> = ats
                .into_iter()
                .zip([1, 3, 2])
                .map(|(at, value)| json!({"at": at["at"], "value": value}))
                .collect();
            let chart = json!({"type": "chart", "version": 1,
                "data": {"provider": "inline", "rows": rows},
                "visualize": {"type": "line", "columns": "at", "rows": "value"}});
            let element = chartml_factory::create_chartml()
                .render_from_yaml(&serde_yaml::to_string(&chart).expect("yaml"))
                .expect("chart");
            let svg = chartml_core::svg::element_to_svg(&element, 600.0, 400.0);
            svg.split(" d=\"")
                .skip(1)
                .map(|path| path.split('"').next().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        let before = vec![
            json!({"at": "2026-01-02T03:04:05.000000Z"}),
            json!({"at": "2026-01-02T03:04:05.500000Z"}),
            json!({"at": "2026-01-02T03:04:06.123456Z"}),
        ];
        let now = chart_rows(timestamps("at", &INSTANTS, None), false, false);

        let drawn = marks(now);
        assert!(!drawn.is_empty());
        assert_eq!(drawn, marks(before));
    }

    fn calculated(data: Value, sql: &str) -> Value {
        json!({"type": "chart", "version": 1, "data": data,
               "transform": {"sql": sql}, "visualize": {"type": "table"}})
    }

    #[tokio::test]
    async fn calculated_rows_keep_the_columns_in_the_order_selected() {
        let data = json!({"provider": "inline", "rows": [{"a": 1}]});
        let sql = "SELECT a AS zeta, a AS alpha, a AS mid, a AS beta, a AS omega FROM source";
        let spec = with_final_rows(calculated(data, sql), &[]).await.expect("rows");
        // A row object need not keep the order of its keys, so the table is
        // told its columns.
        assert_eq!(
            spec["visualize"]["columns"],
            json!([{"field": "zeta"}, {"field": "alpha"}, {"field": "mid"},
                   {"field": "beta"}, {"field": "omega"}])
        );
    }

    #[tokio::test]
    async fn an_empty_column_list_names_no_columns() {
        for blank in [json!(null), json!([])] {
            let data = json!({"provider": "inline", "rows": [{"a": 1}]});
            let mut chart = calculated(data, "SELECT a AS zeta, a AS alpha FROM source");
            chart["visualize"]["columns"] = blank.clone();
            let spec = with_final_rows(chart, &[]).await.expect("rows");
            assert_eq!(
                spec["visualize"]["columns"],
                json!([{"field": "zeta"}, {"field": "alpha"}]),
                "columns: {blank}"
            );
        }
    }

    #[tokio::test]
    async fn a_calculation_never_fetches_data_of_its_own() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/rows", listener.local_addr().expect("address"));
        listener.set_nonblocking(true).expect("nonblocking");
        let fetched = json!({ "url": url });
        for data in [
            fetched.clone(),
            json!({ "source": fetched }),
            json!({ "source": {"provider": "http", "url": url} }),
        ] {
            let chart = calculated(data, "SELECT * FROM source");
            let reply = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                with_final_rows(chart, &[]),
            )
            .await;
            assert!(matches!(reply, Ok(Err(_))), "{reply:?}");
        }

        // A chart's parameter default is written into its text after the
        // data was checked, so it can add a source of its own.
        let added = format!("\n  evil:\n    url: {url}\n#");
        let mut chart = calculated(
            json!({"source": {"rows": [{"a": "x \"$p\""}]}}),
            "SELECT * FROM evil",
        );
        chart["params"] = json!([{"id": "p", "type": "text", "label": "p", "default": added}]);
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            with_final_rows(chart, &[]),
        )
        .await;
        assert!(listener.accept().is_err(), "the server was asked for data");
        assert!(matches!(reply, Ok(Err(_))), "{reply:?}");
    }

    #[tokio::test]
    async fn calculated_text_casts_keep_their_values() {
        let data = json!({"provider": "inline", "rows": [{"a": 1, "b": "x"}]});
        let sql = "SELECT CAST(a AS VARCHAR) AS cast_number, concat(b, 'y') AS joined, \
                   upper(b) AS upper, CAST(a AS BIGINT) AS whole FROM source";
        let spec = with_final_rows(calculated(data, sql), &[]).await.expect("rows");
        // The transform engine holds inline numbers as floats, hence "1.0".
        assert_eq!(
            spec["data"]["rows"][0],
            json!({"cast_number": "1.0", "joined": "xy", "upper": "X", "whole": 1})
        );
    }

    #[tokio::test]
    async fn a_calculation_over_no_rows_has_no_rows() {
        let data = json!({"provider": "inline", "rows": []});
        let chart = calculated(data, "SELECT SUM(points) AS total FROM source");
        let spec = with_final_rows(chart, &[]).await.expect("rows");
        assert_eq!(spec["data"]["rows"], json!([]));
    }
}
