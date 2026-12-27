// SPDX-License-Identifier: AGPL-3.0-or-later

//! ChartML extraction utilities — shared between Slack, PDF export, and email.
//!
//! Extracts ChartML specs from ` ```chartml ``` ` fenced blocks,
//! provides helpers for chart title and visualize type lookup.

use std::collections::HashMap;
use std::sync::LazyLock;

use chartml_core::spec::{FieldRef, FieldRefItem, FieldSpec};

use kyomi_chart_theme::mcp_source_info;
use kyomi_chartml_document::{split_chartml_render_block, substitute_params};
use serde::Deserialize;
use serde_json::Value;
use tracing::{info, warn};

// ---------------------------------------------------------------------------
// Regex
// ---------------------------------------------------------------------------

/// Regex to capture ` ```chartml ` fenced blocks.
///
/// The closing fence may or may not be preceded by a newline — the chart tool
/// emits `format!("```chartml\n{yaml}```")` without a trailing newline, while
/// the LLM often adds one.  `\s*` before the closing fence handles both.
pub static RE_CHARTML: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(?s)```chartml\s*\n([\s\S]*?)\s*```").expect("valid regex")
});

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// Result of extracting ChartML from a message.
///
/// A single fenced ` ```chartml ``` ` block can contain:
/// - A single YAML dict (one component)
/// - A YAML list of multiple components
///
/// Only `type: "chart"` components are extracted as chart specs. Valid
/// document-scoped `style` and `config` components are collected in
/// [`ExtractionResult::components`] for registration.
pub struct ExtractionResult {
    /// All extracted chart specs (flat list, filtered to `type: "chart"` only).
    pub specs: Vec<Value>,
    /// Fenced blocks with their byte ranges and mapping to spec indices.
    pub blocks: Vec<ExtractedBlock>,
    /// Valid document-scoped `type: "style"` and `"config"` components in
    /// source order, ready for `ChartML::register_component`.
    pub components: Vec<String>,
    /// `mcp` charts, by index into `specs`, whose YAML the parameter values
    /// break, and why. Their spec is the YAML as written, and must not be
    /// resolved: its tool would be sent the placeholder.
    pub parameter_errors: HashMap<usize, String>,
}

/// A fenced ` ```chartml ``` ` block with its byte range and associated spec indices.
pub struct ExtractedBlock {
    /// Byte range of the full ` ```chartml ... ``` ` block in the source text.
    pub range: std::ops::Range<usize>,
    /// Indices into `ExtractionResult::specs` for chart components in this block.
    pub spec_indices: Vec<usize>,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Extract ChartML specs and document-scoped components from
/// ` ```chartml ``` ` fenced blocks.
///
/// Handles both single-component (YAML dict) and multi-component (YAML list)
/// blocks. Charts are extracted as specs; valid document-scoped `style` and
/// `config` components are returned in source order in
/// [`ExtractionResult::components`] for registration on every render instance.
pub fn extract_chartml_specs(message: &str) -> ExtractionResult {
    extract_chartml_specs_with_parameters(message, None)
}

/// [`extract_chartml_specs`] for a dashboard with parameter values.
///
/// A chart with an `mcp` source is parsed from its YAML after `{{id}}`
/// substitution, as the browser parses it, so a tool's arguments get the types
/// the browser sends. Every other chart is returned as written.
pub fn extract_chartml_specs_with_parameters(
    message: &str,
    params: Option<&HashMap<String, String>>,
) -> ExtractionResult {
    let mut specs: Vec<Value> = Vec::new();
    let mut blocks: Vec<ExtractedBlock> = Vec::new();
    let mut components: Vec<String> = Vec::new();
    let mut parameter_errors = HashMap::new();

    for cap in RE_CHARTML.captures_iter(message) {
        let Some(full_match) = cap.get(0) else {
            continue;
        };
        let yaml_content = &cap[1];
        let parts = split_chartml_render_block(yaml_content);
        components.extend(parts.components);

        let mut block_spec_indices = Vec::new();

        for item_yaml in parts.yamls {
            let substituted = params.map(|params| {
                serde_yaml::from_str::<Value>(&substitute_params(&item_yaml, params))
            });
            let (parsed, parameter_error) = match substituted {
                Some(Ok(spec)) if !mcp_source_info(&spec).is_empty() => (spec, None),
                substituted => match serde_yaml::from_str::<Value>(&item_yaml) {
                    Ok(spec) => {
                        let error = substituted
                            .and_then(Result::err)
                            .filter(|_| !mcp_source_info(&spec).is_empty())
                            .map(|e| invalid_parameter_yaml(&e));
                        (spec, error)
                    }
                    // An unquoted placeholder is not a chart until it has a
                    // value. When the value given breaks an `mcp` chart, a
                    // stand-in value finds the chart to say so in its place.
                    Err(e) => match params.zip(substituted.and_then(Result::err)).and_then(
                        |(params, error)| {
                            stand_in_mcp_chart(&item_yaml, params).map(|spec| (spec, error))
                        },
                    ) {
                        Some((spec, error)) => (spec, Some(invalid_parameter_yaml(&error))),
                        None => {
                            warn!(error = %e, "Failed to parse ChartML YAML");
                            continue;
                        }
                    },
                },
            };

            match parsed {
                Value::Object(_) => {
                    match parsed.get("type").and_then(|v| v.as_str()) {
                        Some("chart") => {
                            let idx = specs.len();
                            if let Some(error) = parameter_error {
                                parameter_errors.insert(idx, error);
                            }
                            specs.push(parsed);
                            block_spec_indices.push(idx);
                        }
                        Some(other_type) => {
                            info!(
                                component_type = %other_type,
                                "Skipping non-chart ChartML component"
                            );
                        }
                        None => {
                            warn!("ChartML component missing 'type' field, skipping");
                        }
                    }
                }
                _ => {
                    warn!("ChartML component is not a dict, skipping");
                }
            }
        }

        blocks.push(ExtractedBlock {
            range: full_match.start()..full_match.end(),
            spec_indices: block_spec_indices,
        });
    }

    info!(
        specs = specs.len(),
        components = components.len(),
        blocks = blocks.len(),
        "Extracted ChartML specs and document components"
    );

    ExtractionResult {
        specs,
        blocks,
        components,
        parameter_errors,
    }
}

fn invalid_parameter_yaml(error: &serde_yaml::Error) -> String {
    format!("The chart's parameter values make its YAML invalid: {error}")
}

/// The `mcp` chart `yaml` is when every parameter is a plain word, with the
/// real values back in its title: the title is all that is shown of it.
fn stand_in_mcp_chart(yaml: &str, params: &HashMap<String, String>) -> Option<Value> {
    let stand_in = |key: &str| format!("__kyomi_parameter_{key}__");
    let stand_ins = params
        .keys()
        .map(|key| (key.clone(), stand_in(key)))
        .collect();
    let mut spec = serde_yaml::from_str::<Value>(&substitute_params(yaml, &stand_ins))
        .ok()
        .filter(|spec| !mcp_source_info(spec).is_empty())?;
    if let Some(title) = spec.get("title").and_then(Value::as_str) {
        let title = params.iter().fold(title.to_string(), |title, (key, value)| {
            title.replace(&stand_in(key), value)
        });
        spec["title"] = Value::String(title);
    }
    Some(spec)
}

/// A table's columns as (field, heading), in the order the page draws them:
/// `visualize.columns` then `visualize.rows`, each a name, a `{field, label}`
/// or a list of either. With neither, every field of the rows: by name for rows
/// typed into the chart, as ChartML orders those, and in the order the row
/// objects hold them for rows that were fetched or calculated.
///
/// `written` is the chart as saved and `drawn` the same chart with its rows.
pub fn table_columns(written: &Value, drawn: &Value) -> Vec<(String, String)> {
    let named: Vec<(String, String)> = ["columns", "rows"]
        .into_iter()
        .filter_map(|key| drawn.get("visualize")?.get(key))
        .filter_map(|value| FieldRef::deserialize(value).ok())
        .flat_map(|field| match field {
            FieldRef::Simple(name) => vec![FieldRefItem::Simple(name)],
            FieldRef::Detailed(spec) => vec![FieldRefItem::Detailed(spec)],
            FieldRef::Multiple(items) => items,
        })
        .filter_map(|item| match item {
            FieldRefItem::Simple(name) => Some((name.clone(), name)),
            FieldRefItem::Detailed(spec) => {
                let FieldSpec { field, label, .. } = *spec;
                let field = field?;
                let label = label.unwrap_or_else(|| field.clone());
                Some((field, label))
            }
        })
        .collect();
    if !named.is_empty() {
        return named;
    }
    let mut fields: Vec<String> = Vec::new();
    let rows = drawn.get("data").and_then(|data| data.get("rows"));
    for row in rows.and_then(Value::as_array).into_iter().flatten() {
        for field in row.as_object().into_iter().flat_map(|row| row.keys()) {
            if !fields.contains(field) {
                fields.push(field.clone());
            }
        }
    }
    let typed = written.get("transform").is_none()
        && written.get("data").and_then(|data| data.get("rows")).is_some();
    if typed {
        fields.sort();
    }
    fields.into_iter().map(|field| (field.clone(), field)).collect()
}

/// Get the `visualize.type` from a ChartML spec.
pub fn get_visualize_type(spec: &Value) -> Option<String> {
    spec.get("visualize")?
        .get("type")?
        .as_str()
        .map(String::from)
}

/// Get the title from a ChartML spec.
pub fn get_chart_title(spec: &Value) -> String {
    spec.get("title")
        .and_then(|v| v.as_str())
        .map(String::from)
        .unwrap_or_else(|| "Chart".to_string())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extract_chartml_basic() {
        let msg =
            "Text\n```chartml\ntype: chart\ntitle: Revenue\nvisualize:\n  type: bar\n```\nMore text";
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 1);
        assert_eq!(result.blocks.len(), 1);
        assert_eq!(get_chart_title(&result.specs[0]), "Revenue");
    }

    #[test]
    fn extract_chartml_multiple() {
        let msg =
            "```chartml\ntype: chart\ntitle: A\n```\nMiddle\n```chartml\ntype: chart\ntitle: B\n```";
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 2);
        assert_eq!(result.blocks.len(), 2);
    }

    #[test]
    fn extract_chartml_none() {
        let result = extract_chartml_specs("No charts here");
        assert!(result.specs.is_empty());
        assert!(result.blocks.is_empty());
    }

    #[test]
    fn extract_chartml_invalid_yaml_skipped() {
        let msg = "```chartml\n[invalid yaml: {\n```";
        let result = extract_chartml_specs(msg);
        assert!(result.specs.is_empty());
        assert_eq!(result.blocks.len(), 1);
        assert!(result.blocks[0].spec_indices.is_empty());
    }

    #[test]
    fn extract_chartml_filters_non_chart_types() {
        let msg = "```chartml\ntype: source\nname: my_source\n```";
        let result = extract_chartml_specs(msg);
        assert!(result.specs.is_empty());
        assert_eq!(result.blocks.len(), 1);
        assert!(result.blocks[0].spec_indices.is_empty());
    }

    #[test]
    fn extract_chartml_filters_missing_type() {
        let msg = "```chartml\ntitle: NoType\nvisualize:\n  type: bar\n```";
        let result = extract_chartml_specs(msg);
        assert!(result.specs.is_empty());
    }

    #[test]
    fn extract_chartml_yaml_list() {
        let msg =
            "```chartml\n- type: chart\n  title: Chart A\n- type: chart\n  title: Chart B\n```";
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 2);
        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].spec_indices, vec![0, 1]);
    }

    #[test]
    fn extract_chartml_yaml_list_mixed_types() {
        let msg = "```chartml\n- type: style\n  palette: blues\n- type: chart\n  title: Revenue\n- type: config\n  key: val\n```";
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 1);
        assert_eq!(get_chart_title(&result.specs[0]), "Revenue");
        assert_eq!(result.blocks[0].spec_indices, vec![0]);
    }

    #[test]
    fn extract_chartml_collects_document_components_across_fences() {
        let msg = concat!(
            "```chartml\ntype: style\nversion: 1\nname: compact\nheight: 275\n```\n",
            "```chartml\ntype: config\nversion: 1\nstyle: compact\n```\n",
            "```chartml\ntype: chart\nversion: 1\ntitle: Revenue\n",
            "data:\n  provider: inline\n  rows: []\nvisualize:\n  type: bar\n```",
        );
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 1);
        assert_eq!(result.components.len(), 2);
        assert_eq!(result.blocks.len(), 3);
        assert!(result.blocks[0].spec_indices.is_empty());
        assert!(result.blocks[1].spec_indices.is_empty());
        assert_eq!(result.blocks[2].spec_indices, vec![0]);
    }

    #[test]
    fn extract_chartml_mixed_sequence_separates_components() {
        let msg = concat!(
            "```chartml\n",
            "- type: style\n  version: 1\n  name: compact\n  height: 275\n",
            "- type: config\n  version: 1\n  style: compact\n",
            "- type: chart\n  version: 1\n  title: Revenue\n",
            "  data:\n    provider: inline\n    rows: []\n  visualize:\n    type: bar\n",
            "```",
        );
        let result = extract_chartml_specs(msg);
        assert_eq!(result.specs.len(), 1);
        assert_eq!(result.components.len(), 2);
        assert_eq!(result.blocks.len(), 1);
        assert_eq!(result.blocks[0].spec_indices, vec![0]);
    }

    #[test]
    fn extract_chartml_yaml_list_no_charts() {
        let msg = "```chartml\n- type: source\n  name: src\n- type: params\n  key: val\n```";
        let result = extract_chartml_specs(msg);
        assert!(result.specs.is_empty());
        assert_eq!(result.blocks.len(), 1);
        assert!(result.blocks[0].spec_indices.is_empty());
    }

    #[test]
    fn an_mcp_chart_takes_parameters_before_it_is_parsed_and_a_database_chart_does_not() {
        let message = "```chartml\ntype: chart\ndata:\n  mcp: tracker\n  tool: list\n  \
                       arguments:\n    limit: {{limit}}\n    text: '{{limit}}'\n  \
                       result: { format: records }\n```\n\
                       ```chartml\ntype: chart\ndata:\n  datasource: w\n  query: SELECT {{limit}}\n```\n";
        let params = HashMap::from([("limit".to_string(), "25".to_string())]);
        let specs = extract_chartml_specs_with_parameters(message, Some(&params)).specs;
        assert_eq!(
            specs[0]["data"]["arguments"],
            serde_json::json!({"limit": 25, "text": "25"})
        );
        assert_eq!(specs[1]["data"]["query"], "SELECT {{limit}}");
    }

    #[test]
    fn an_mcp_chart_broken_by_a_value_in_an_unquoted_placeholder_is_kept_to_say_so() {
        let message = "```chartml\ntype: chart\ntitle: Issues for {{team}}\ndata:\n  mcp: tracker\n  tool: list\n  \
                       arguments:\n    q: {{q}}\n  result: { format: records }\n```\n";
        let params = HashMap::from([
            ("q".to_string(), "bug: crash".to_string()),
            ("team".to_string(), "core".to_string()),
        ]);
        let extraction = extract_chartml_specs_with_parameters(message, Some(&params));
        assert_eq!(extraction.specs.len(), 1);
        assert_eq!(get_chart_title(&extraction.specs[0]), "Issues for core");
        assert!(extraction.parameter_errors.contains_key(&0));
    }

    #[test]
    fn chart_title_from_top_level() {
        assert_eq!(get_chart_title(&json!({"title": "My Chart"})), "My Chart");
    }

    #[test]
    fn chart_title_fallback() {
        assert_eq!(get_chart_title(&json!({})), "Chart");
    }

    #[test]
    fn visualize_type_extracted() {
        assert_eq!(
            get_visualize_type(&json!({"visualize": {"type": "bar"}})),
            Some("bar".to_string())
        );
    }

    #[test]
    fn visualize_type_none() {
        assert_eq!(get_visualize_type(&json!({})), None);
    }
}
