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

use chartml_core::spec::InlineData;
use chartml_core::RenderOptions;
use kyomi_auth::mcp_call::{McpActor, McpCallError};
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use serde_json::{json, Map, Value};
use tracing;

use super::mcp_table::{mcp_table, McpTableError, McpTableSource};
use super::query_utils::{execute_datasource_query, record_batch_to_rows, CHART_QUERY_MAX_ROWS};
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
    #[error("{0}")]
    Mcp(String),
}

impl From<McpTableError> for ChartDataError {
    fn from(error: McpTableError) -> Self {
        Self::Mcp(error.to_string())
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

    // Case 4: Named sources
    if is_named_sources(data_obj) {
        let resolved_data = resolve_named_sources(data_obj, ctx, mcp).await?;
        spec["data"] = Value::Object(resolved_data);
        return Ok(spec);
    }

    // Case 5: Unnamed single source
    let resolved_data = resolve_single_source(data_obj, ctx, mcp).await?;
    spec["data"] = resolved_data;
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
) -> Result<Map<String, Value>, ChartDataError> {
    let mut resolved = Map::new();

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
            let inline = resolve_mcp_source(source_obj, ctx, mcp).await?;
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

        let inline_rows: Vec<Value> = rows
            .rows
            .into_iter()
            .map(Value::Object)
            .collect();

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

    Ok(resolved)
}

// ---------------------------------------------------------------------------
// Single (unnamed) source
// ---------------------------------------------------------------------------

/// Resolve an unnamed single data source with datasource + query.
async fn resolve_single_source(
    data: &Map<String, Value>,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
) -> Result<Value, ChartDataError> {
    if is_mcp_source(data) {
        return resolve_mcp_source(data, ctx, mcp).await;
    }

    let query = match data.get("query").and_then(|v| v.as_str()) {
        Some(q) => q,
        None => {
            tracing::debug!("ChartML data has no query to execute");
            return Ok(Value::Object(data.clone()));
        }
    };

    let Some(datasource_slug) = data.get("datasource").and_then(|v| v.as_str()) else {
        tracing::warn!("ChartML data has query but no datasource specified");
        return Ok(Value::Object(data.clone()));
    };

    let rows = execute_datasource_query(
        ctx,
        datasource_slug,
        query,
        Some(CHART_QUERY_MAX_ROWS),
    )
    .await
    .map_err(ChartDataError::Database)?;

    let inline_rows: Vec<Value> = rows
        .rows
        .into_iter()
        .map(Value::Object)
        .collect();

    tracing::info!(rows = inline_rows.len(), "Resolved chart data");

    Ok(json!({ "provider": "inline", "rows": inline_rows }))
}

// ---------------------------------------------------------------------------
// Final rows
// ---------------------------------------------------------------------------

/// A resolved chart with the rows it draws as its one inline source, and no
/// `transform`: what reads rows from the spec itself (a native table or metric,
/// a chart app) sees what a drawn chart would.
///
/// A chart with a `transform` or named sources takes ChartML's own `fetch` and
/// `transform`, with `components` registered; any other chart already is this
/// and is returned as it came.
pub async fn with_final_rows(mut spec: Value, components: &[String]) -> Result<Value, String> {
    let calculated = spec.get("transform").is_some()
        || spec
            .get("data")
            .and_then(Value::as_object)
            .is_some_and(is_named_sources);
    if !calculated {
        return Ok(spec);
    }

    let yaml = serde_yaml::to_string(&spec).map_err(|e| e.to_string())?;
    let mut chartml = chartml_factory::create_chartml();
    kyomi_chartml_document::register_chartml_components(&mut chartml, components)?;
    let options = RenderOptions::default();
    let fetched = chartml.fetch(&yaml, &options).await.map_err(|e| e.to_string())?;
    let prepared = chartml
        .transform(fetched, &options)
        .await
        .map_err(|e| e.to_string())?;

    let rows: Vec<Value> = prepared
        .data
        .to_rows()
        .into_iter()
        .map(|row| {
            let row = row
                .into_iter()
                .map(|(column, value)| (column, whole_number_as_integer(value)));
            Value::Object(row.collect())
        })
        .collect();
    if let Some(chart) = spec.as_object_mut() {
        chart.remove("transform");
        chart.insert("data".into(), json!({ "provider": "inline", "rows": rows }));
    }
    Ok(spec)
}

// ---------------------------------------------------------------------------
// MCP sources
// ---------------------------------------------------------------------------

/// `mcp` holding a connection slug marks an MCP source.
fn is_mcp_source(source: &Map<String, Value>) -> bool {
    source.get("mcp").is_some_and(Value::is_string)
}

/// The `result` decoder types every number as a float. A whole one is written
/// as an integer, so the server's tables and metrics print `3` as the browser
/// does, not `3.0`.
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
) -> Result<Value, ChartDataError> {
    let invalid = |message: String| ChartDataError::Mcp(message);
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
        .into_iter()
        .map(|row| {
            let row = row.into_iter().map(whole_number_as_integer);
            Value::Object(columns.iter().cloned().zip(row).collect())
        })
        .collect();
    tracing::info!(%connection, rows = rows.len(), "Resolved MCP chart data");
    Ok(json!({ "provider": "inline", "rows": rows }))
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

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
}
