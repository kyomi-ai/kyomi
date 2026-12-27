// SPDX-License-Identifier: AGPL-3.0-or-later

//! Dashboard PDF export service.
//!
//! Generates PDF exports of dashboards by:
//! 1. Extracting ChartML specs from dashboard markdown
//! 2. Resolving chart data (executing queries)
//! 3. Rendering charts to PNG via chartml-rs (Rust-native, no external service)
//! 4. Converting markdown + chart images to Typst markup
//! 5. Compiling Typst to PDF (pure Rust, no external deps)

use std::collections::HashMap;

use serde_json::{json, Value};
use tracing::{error, info};

use crate::chartml_factory;
use crate::chartml_utils;
use crate::d3_format;
use crate::markdown_to_typst;
use crate::pdf_typst;
use crate::tools::chart_data_resolver;
use crate::tools::chart_data_resolver::ChartDataError;
use kyomi_auth::mcp_connection_oauth::McpAuthorizer;
use kyomi_chartml_document::substitute_params;
use crate::tools::QueryContext;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Chart width (px) optimized for A4 landscape within margins.
const PDF_CHART_WIDTH: u32 = 700;

/// Default chart height (px).
const PDF_CHART_HEIGHT: u32 = 400;

/// Render at 2x density (144 DPI) for crisp text/lines in PDF.
const PDF_CHART_DENSITY: u32 = 144;

/// Maximum rows in a PDF table.
const PDF_TABLE_MAX_ROWS: usize = 50;

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Generate a PDF export of a dashboard.
///
/// Orchestrates the full pipeline: extract → resolve → render → assemble → PDF.
///
/// Returns raw PDF bytes.
pub async fn generate_dashboard_pdf(
    content: &str,
    title: &str,
    ctx: &QueryContext,
    mcp: &McpAuthorizer,
    user_palette: &[String],
    parameter_values: Option<&Value>,
) -> Result<Vec<u8>, String> {
    // 1. Extract ChartML specs from dashboard content
    let params = parameter_values.and_then(parameter_strings);
    let extraction =
        chartml_utils::extract_chartml_specs_with_parameters(content, params.as_ref());
    info!(
        specs = extraction.specs.len(),
        "PDF export: found charts in dashboard '{}'", title
    );

    let mut chart_png_bytes: HashMap<String, Vec<u8>> = HashMap::new(); // filename -> PNG bytes
    let mut chart_image_refs: HashMap<usize, String> = HashMap::new(); // spec_idx -> filename
    let mut typst_rendered: HashMap<usize, String> = HashMap::new(); // spec_idx -> Typst markup
    let mut mcp_failures: HashMap<usize, String> = HashMap::new(); // spec_idx -> message

    if !extraction.specs.is_empty() {
        // 2. Resolve data for all charts sequentially
        let mut resolved_specs: Vec<(usize, Value)> = Vec::new();

        for (idx, spec) in extraction.specs.iter().enumerate() {
            if let Some(message) = extraction.parameter_errors.get(&idx) {
                mcp_failures.insert(idx, message.clone());
                continue;
            }

            // Apply parameter values to the spec if provided
            let spec_to_resolve = if let Some(params) = parameter_values {
                apply_parameters(spec, params)
            } else {
                spec.clone()
            };

            match chart_data_resolver::resolve_chart_data(&spec_to_resolve, ctx, mcp).await {
                Ok(resolved) => resolved_specs.push((idx, resolved)),
                Err(e) => {
                    if let ChartDataError::Mcp { message, .. } = &e {
                        mcp_failures.insert(idx, message.clone());
                    }
                    let chart_title = chartml_utils::get_chart_title(spec);
                    error!(
                        error = %e, chart_idx = idx,
                        "PDF export: failed to resolve data for chart '{}'", chart_title
                    );
                }
            }
        }

        // 3. Separate metric/table (native Typst) from chart specs
        let mut chart_render_specs: Vec<(usize, Value)> = Vec::new();

        for (idx, resolved) in &resolved_specs {
            let viz_type = chartml_utils::get_visualize_type(resolved);
            let table = match viz_type.as_deref() {
                Some("metric") => false,
                Some("table") => true,
                _ => {
                    chart_render_specs.push((*idx, resolved.clone()));
                    continue;
                }
            };
            match chart_data_resolver::with_final_rows(resolved.clone(), &extraction.components)
                .await
            {
                Ok(spec) => {
                    let typst = if table {
                        render_table_typst_markup(&extraction.specs[*idx], &spec)
                    } else {
                        render_metric_typst_markup(&spec)
                    };
                    typst_rendered.insert(*idx, typst);
                }
                Err(e) => {
                    error!(error = %e, chart_idx = idx, "PDF export: failed to calculate chart data");
                }
            }
        }

        // 4. Render non-metric/non-table charts via chartml-rs (Rust-native)
        for (idx, resolved_spec) in &chart_render_specs {
            let spec_height = resolved_spec
                .get("visualize")
                .and_then(|v| v.get("style"))
                .and_then(|v| v.get("height"))
                .and_then(|v| v.as_u64())
                .map(|h| h as u32);
            let chart_height = spec_height.unwrap_or(PDF_CHART_HEIGHT);

            let yaml = match serde_yaml::to_string(resolved_spec) {
                Ok(y) => y,
                Err(e) => {
                    error!(error = %e, chart_idx = idx, "PDF export: failed to serialize spec to YAML");
                    continue;
                }
            };

            match chartml_factory::render_chart_to_png(
                &yaml,
                PDF_CHART_WIDTH,
                chart_height,
                PDF_CHART_DENSITY,
                Some(user_palette),
                &extraction.components,
            )
            .await
            {
                Ok(png_bytes) => {
                    let filename = format!("chart_{idx}.png");
                    chart_image_refs.insert(*idx, filename.clone());
                    chart_png_bytes.insert(filename, png_bytes);
                }
                Err(e) => {
                    let chart_title = chartml_utils::get_chart_title(resolved_spec);
                    error!(
                        error = %e, chart_idx = idx,
                        "PDF export: failed to render chart '{}'", chart_title
                    );
                }
            }
        }
    }

    // 5. Replace ChartML blocks with Typst markers
    let processed_content = replace_chartml_with_typst(
        content,
        &extraction,
        &chart_image_refs,
        &typst_rendered,
        &mcp_failures,
    );

    // 5b. Strip the leading H1 if it matches the dashboard title — the branded
    // page header already displays the title, so the duplicate H1 wastes space.
    let processed_content = strip_leading_title(&processed_content, title);

    // 6. Convert processed markdown to Typst markup
    let typst_body = markdown_to_typst::markdown_to_typst(&processed_content);

    // 7. Wrap in full Typst document with page setup. Every export gets
    //    an editorial cover page showing the dashboard title and the
    //    export date — gives the document a "finished publication" feel
    //    rather than dropping straight into content on page 1.
    let today = chrono::Utc::now().format("%B %Y").to_string();
    let typst_doc = pdf_typst::wrap_document_with_cover(title, &typst_body, Some(&today));

    // 8. Compile Typst → PDF (pure Rust, no external deps).
    //    Typst compilation is CPU-intensive and fully synchronous — run it on
    //    the blocking thread pool so it doesn't starve the Tokio async runtime.
    let pdf_bytes = tokio::task::spawn_blocking(move || {
        pdf_typst::generate_pdf(&typst_doc, &chart_png_bytes)
    })
    .await
    .map_err(|e| format!("PDF generation panicked: {e}"))??;

    info!(
        bytes = pdf_bytes.len(),
        "PDF export: generated PDF for dashboard '{}'", title
    );

    Ok(pdf_bytes)
}

// ---------------------------------------------------------------------------
// Parameter application
// ---------------------------------------------------------------------------

/// Apply parameter values to a ChartML spec.
///
/// Replaces `{{param_name}}` placeholders in query strings.
fn apply_parameters(spec: &Value, params: &Value) -> Value {
    let mut spec = spec.clone();

    let Some(params) = parameter_strings(params) else {
        return spec;
    };

    // Replace in data.query
    if let Some(query) = spec
        .get("data")
        .and_then(|d| d.get("query"))
        .and_then(|q| q.as_str())
    {
        spec["data"]["query"] = Value::String(substitute_params(query, &params));
    }

    // Replace in named source queries
    if let Some(data) = spec.get("data").and_then(|d| d.as_object()).cloned() {
        for (source_name, source_val) in &data {
            if let Some(query) = source_val.get("query").and_then(|q| q.as_str()) {
                spec["data"][source_name]["query"] =
                    Value::String(substitute_params(query, &params));
            }
        }
    }

    spec
}

// ---------------------------------------------------------------------------
// ChartML block replacement
// ---------------------------------------------------------------------------

/// Replace ChartML code blocks with Typst image references or rendered Typst markup.
///
/// When a block contains multiple metric specs, they are laid out side-by-side
/// in a Typst grid, respecting each spec's `layout.colSpan` value (out of 12
/// columns, matching the web dashboard grid). Charts and tables remain full-width.
fn replace_chartml_with_typst(
    content: &str,
    extraction: &chartml_utils::ExtractionResult,
    chart_image_refs: &HashMap<usize, String>,
    typst_rendered: &HashMap<usize, String>,
    mcp_failures: &HashMap<usize, String>,
) -> String {
    if extraction.blocks.is_empty() {
        return content.to_string();
    }

    let mut result = content.to_string();

    for block in extraction.blocks.iter().rev() {
        if block.spec_indices.is_empty() {
            result.replace_range(block.range.clone(), "");
            continue;
        }

        // Classify each spec in this block as metric or non-metric
        let mut metrics: Vec<(usize, String)> = Vec::new(); // (spec_idx, typst)
        let mut others: Vec<String> = Vec::new();

        for &spec_idx in &block.spec_indices {
            let is_metric = spec_idx < extraction.specs.len()
                && chartml_utils::get_visualize_type(&extraction.specs[spec_idx]).as_deref()
                    == Some("metric");

            if is_metric && let Some(typst) = typst_rendered.get(&spec_idx) {
                metrics.push((spec_idx, typst.clone()));
                continue;
            }

            // Non-metric: table, chart image, or unavailable
            if let Some(typst) = typst_rendered.get(&spec_idx) {
                others.push(typst.clone());
            } else if let Some(filename) = chart_image_refs.get(&spec_idx) {
                // Emit a `#figure(...)` rather than a plain block. The
                // `#show figure` rule in `wrap_document()` adds the
                // editorial top+bottom rule treatment plus a
                // "FIGURE N" eyebrow above the chart — the distinctive
                // markup-as-published-paper move from the variants
                // reference site. ChartML 6 draws the chart's `title` inside
                // the PNG on this path (`render_to_png`, CHA-59), so the
                // figure has no host caption — that would show the title twice.
                others.push(format!(
                    r##"#figure(image("{filename}", width: 100%))"##,
                ));
            } else if let Some(message) = mcp_failures.get(&spec_idx) {
                let title = chartml_utils::get_chart_title(&extraction.specs[spec_idx]);
                others.push(unavailable_chart_typst(
                    &pdf_typst::typst_string_literal(&title),
                    &pdf_typst::typst_string_literal(message),
                ));
            } else {
                let chart_title = if spec_idx < extraction.specs.len() {
                    chartml_utils::get_chart_title(&extraction.specs[spec_idx])
                } else {
                    "Chart".to_string()
                };
                let escaped = pdf_typst::typst_escape_data(&chart_title);
                others.push(unavailable_tile(&format!(
                    r##"  #align(center)[#text(fill: rgb("#6B6660"), style: "italic", font: "DM Sans")[Chart unavailable: {escaped}]]"##
                )));
            }
        }

        let mut block_parts: Vec<String> = Vec::new();

        // Lay out metrics in a grid if there are 2+
        if metrics.len() >= 2 {
            let col_spans: Vec<u32> = metrics
                .iter()
                .map(|(idx, _)| get_col_span(&extraction.specs[*idx]))
                .collect();

            // Build Typst grid columns as fractional widths from colSpan values
            let columns = col_spans
                .iter()
                .map(|s| format!("{}fr", s))
                .collect::<Vec<_>>()
                .join(", ");

            let cells = metrics
                .iter()
                .map(|(_, typst)| format!("  [{}]", typst))
                .collect::<Vec<_>>()
                .join(",\n");

            block_parts.push(format!(
                "#grid(\n  columns: ({columns}),\n  column-gutter: 12pt,\n{cells}\n)"
            ));
        } else if metrics.len() == 1 {
            block_parts.push(metrics[0].1.clone());
        }

        block_parts.extend(others);

        let block_replacement = block_parts.join("\n");
        result.replace_range(block.range.clone(), &block_replacement);
    }

    result
}

/// The tile in a chart's place when its MCP source failed: the chart's title
/// and why it could not be drawn, each given as a Typst string literal.
fn unavailable_chart_typst(title: &str, message: &str) -> String {
    unavailable_tile(&format!(
        r##"  #align(center)[#text(fill: rgb("#6B6660"), style: "italic", font: "DM Sans")[#{title}]]
  #align(center)[#text(fill: rgb("#1C1917"), font: "DM Sans")[#{message}]]"##
    ))
}

/// The box drawn where a chart could not be.
fn unavailable_tile(body: &str) -> String {
    format!(
        r##"#block(fill: rgb("#F5F3EF"), stroke: rgb("#E8E5DE"), radius: 6pt, inset: 24pt, width: 100%)[
{body}
]"##
    )
}

/// Parameter values as the browser holds them: text.
fn parameter_strings(params: &Value) -> Option<HashMap<String, String>> {
    Some(
        params
            .as_object()?
            .iter()
            .map(|(key, value)| (key.clone(), parameter_text(value)))
            .collect(),
    )
}

fn parameter_text(value: &Value) -> String {
    match value.as_str() {
        Some(s) => s.to_string(),
        None => value.to_string(),
    }
}

/// Get the colSpan value from a chart spec's layout section (default: 4 = 1/3 width).
fn get_col_span(spec: &Value) -> u32 {
    spec.get("layout")
        .and_then(|l| l.get("colSpan").or_else(|| l.get("col_span")))
        .and_then(|v| v.as_u64())
        .map(|v| v as u32)
        .unwrap_or(4) // default: 4 of 12 = 1/3 width (3 metrics per row)
}

/// Strip the leading `# Title` heading from dashboard content if it matches
/// the dashboard title. The PDF header already displays the title, so the
/// duplicate H1 wastes vertical space.
fn strip_leading_title(content: &str, title: &str) -> String {
    let trimmed = content.trim_start();
    // Match "# Title" or "# Title\n"
    if let Some(rest) = trimmed.strip_prefix("# ") {
        let first_line = rest.lines().next().unwrap_or("");
        if first_line.trim() == title.trim() {
            // Skip the heading line and any immediately following blank lines
            let after_heading = rest[first_line.len()..].trim_start_matches(['\n', '\r']);
            return after_heading.to_string();
        }
    }
    content.to_string()
}

/// Render a metric spec as Typst markup for PDF export.
fn render_metric_typst_markup(spec: &Value) -> String {
    let visualize = spec.get("visualize").cloned().unwrap_or(json!({}));
    let data = spec.get("data").cloned().unwrap_or(json!({}));
    let rows = data
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();

    let title = chartml_utils::get_chart_title(spec);

    if rows.is_empty() {
        return markdown_to_typst::render_metric_typst(&title, "No data", None);
    }

    let first_row = &rows[0];
    let value_field = visualize
        .get("value")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let raw_value = first_row.get(value_field).cloned().unwrap_or(json!(null));
    let format_str = visualize
        .get("format")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let formatted = d3_format::metric_value_text(&raw_value, format_str);

    // Trend calculation
    let trend = if let Some(compare_field) = visualize.get("compareWith").and_then(|v| v.as_str()) {
        // A missing value or a word has no change to report.
        let current = raw_value.as_f64();
        let previous = first_row.get(compare_field).and_then(|v| v.as_f64());

        if let (Some(current), Some(previous)) = (current, previous)
            && previous != 0.0
        {
            let pct_change = ((current - previous) / previous.abs()) * 100.0;
            let invert = visualize
                .get("invertTrend")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let is_positive = if invert {
                pct_change <= 0.0
            } else {
                pct_change >= 0.0
            };
            Some((format!("{:.1}%", pct_change.abs()), is_positive))
        } else {
            None
        }
    } else {
        None
    };

    let trend_ref = trend
        .as_ref()
        .map(|(pct, positive)| (pct.as_str(), *positive));

    markdown_to_typst::render_metric_typst(&title, &formatted, trend_ref)
}

/// Render a table spec as Typst markup for PDF export.
fn render_table_typst_markup(written: &Value, spec: &Value) -> String {
    let data = spec.get("data").cloned().unwrap_or(json!({}));
    let rows = data
        .get("rows")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();

    let title = chartml_utils::get_chart_title(spec);

    if rows.is_empty() {
        return markdown_to_typst::render_metric_typst(&title, "No data available", None);
    }

    let columns = chartml_utils::table_columns(written, spec);

    let total_rows = rows.len();
    let display_rows = rows.iter().take(PDF_TABLE_MAX_ROWS);

    let headers: Vec<String> = columns.iter().map(|(_, label)| label.clone()).collect();
    let row_data: Vec<Vec<String>> = display_rows
        .map(|row| {
            columns
                .iter()
                .map(|(field, _)| {
                    match row.get(field) {
                        Some(Value::String(s)) => s.clone(),
                        Some(Value::Number(n)) => n.to_string(),
                        Some(Value::Bool(b)) => b.to_string(),
                        Some(Value::Null) | None => String::new(),
                        Some(other) => other.to_string(),
                    }
                })
                .collect()
        })
        .collect();

    markdown_to_typst::render_data_table_typst(
        &title,
        &headers,
        &row_data,
        total_rows,
        PDF_TABLE_MAX_ROWS,
    )
}


// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // -- metric cards --

    #[test]
    fn a_formatted_metric_shows_the_word_or_nothing_and_no_trend() {
        let cases = [
            (json!("NaN"), "$NaN"),
            (json!("-inf"), "-$inf"),
            (Value::Null, "N/A"),
        ];
        for (value, text) in cases {
            let markup = render_metric_typst_markup(&json!({
                "visualize": {
                    "type": "metric",
                    "value": "total",
                    "format": "$,.0f",
                    "compareWith": "previous"
                },
                "data": {"rows": [{"total": value, "previous": 100}]}
            }));
            assert_eq!(
                markup,
                markdown_to_typst::render_metric_typst("Chart", text, None),
                "{value}"
            );
        }
    }

    // -- table columns --

    /// The header and cell text of a table drawn from `visualize`, in order.
    fn table_text(visualize: Value) -> Vec<String> {
        let spec = json!({
            "visualize": visualize,
            "data": {"rows": [{"name": "orders", "count": 120}]}
        });
        let markup = render_table_typst_markup(&spec, &spec);
        let mut found: Vec<(usize, &str)> = ["name", "Table", "count", "orders", "120"]
            .into_iter()
            .filter_map(|text| Some((markup.find(&format!("[{text}]"))?, text)))
            .collect();
        found.sort();
        found.into_iter().map(|(_, text)| text.to_owned()).collect()
    }

    #[test]
    fn a_tables_columns_are_read_in_every_form_the_page_accepts() {
        let both = ["name", "count", "orders", "120"];
        assert_eq!(table_text(json!({"columns": ["name", "count"]})), both);
        assert_eq!(table_text(json!({"columns": "name", "rows": "count"})), both);
        assert_eq!(table_text(json!({"columns": ["name"], "rows": [{"field": "count"}]})), both);
        assert_eq!(
            table_text(json!({"columns": {"field": "name", "label": "Table"}})),
            ["Table", "orders"]
        );
        // Rows typed into the chart, with no columns named: the page draws
        // them in ChartML's order, by name.
        assert_eq!(table_text(json!({})), ["count", "name", "120", "orders"]);
    }

    // -- apply_parameters --

    #[test]
    fn apply_params_to_query() {
        let spec = json!({
            "type": "chart",
            "data": {
                "datasource": "prod",
                "query": "SELECT * FROM orders WHERE region = '{{region}}'"
            }
        });
        let params = json!({"region": "North"});
        let result = apply_parameters(&spec, &params);
        assert_eq!(
            result["data"]["query"].as_str().unwrap(),
            "SELECT * FROM orders WHERE region = 'North'"
        );
    }

    // -- replace_chartml_with_typst placeholder tests --

    #[test]
    fn component_fences_are_removed_and_chart_figure_kept() {
        let content = concat!(
            "## Dashboard\n\n",
            "```chartml\ntype: style\nversion: 1\nname: compact\nheight: 275\n```\n\n",
            "```chartml\ntype: config\nversion: 1\nstyle: compact\n```\n\n",
            "```chartml\ntype: chart\nversion: 1\ntitle: Revenue\nstyle: compact\n",
            "data:\n  provider: inline\n  rows: []\nvisualize:\n  type: bar\n```\n",
        );
        let extraction = chartml_utils::extract_chartml_specs(content);
        assert_eq!(extraction.components.len(), 2);
        assert_eq!(extraction.specs.len(), 1);
        assert_eq!(extraction.blocks.len(), 3);
        assert!(extraction.blocks[0].spec_indices.is_empty());
        assert!(extraction.blocks[1].spec_indices.is_empty());
        assert_eq!(extraction.blocks[2].spec_indices, vec![0]);

        let chart_image_refs = HashMap::from([(0, "chart_0.png".to_string())]);
        let typst_rendered: HashMap<usize, String> = HashMap::new();
        let result = replace_chartml_with_typst(
            content,
            &extraction,
            &chart_image_refs,
            &typst_rendered,
            &HashMap::new(),
        );
        assert!(!result.contains("Chart unavailable"));
        assert!(!result.contains("```chartml"));
        assert_eq!(result.matches("chart_0.png").count(), 1);
    }

    /// A rendered chart PNG gets a bare `#figure(image(...))`: ChartML 6 draws
    /// the chart title inside the PNG (`render_to_png`), so a caption with the
    /// same title would display it twice.
    #[test]
    fn rendered_chart_figure_has_no_duplicate_title_caption() {
        let content = "```chartml\ntype: chart\ntitle: Revenue\nvisualize:\n  type: bar\n```";
        let extraction = chartml_utils::extract_chartml_specs(content);
        assert_eq!(extraction.specs.len(), 1);
        let chart_image_refs = HashMap::from([(0, "chart_0.png".to_string())]);
        let typst_rendered: HashMap<usize, String> = HashMap::new();

        let result = replace_chartml_with_typst(
            content,
            &extraction,
            &chart_image_refs,
            &typst_rendered,
            &HashMap::new(),
        );

        assert_eq!(result, r##"#figure(image("chart_0.png", width: 100%))"##);
    }

    /// When a chart's data fails to resolve (it's not in resolved_specs),
    /// `replace_chartml_with_typst` must emit the "Chart unavailable" placeholder
    /// instead of leaving a raw ChartML fenced block in the document.
    #[test]
    fn failed_chart_produces_placeholder() {
        let content = "## Dashboard\n\n```chartml\ntype: chart\ntitle: Revenue\nvisualize:\n  type: bar\n```\n\nAfter.";
        let extraction = chartml_utils::extract_chartml_specs(content);
        assert_eq!(extraction.specs.len(), 1, "should extract one chart");

        // Simulate: data resolution failed — nothing in chart_image_refs or typst_rendered
        let chart_image_refs: HashMap<usize, String> = HashMap::new();
        let typst_rendered: HashMap<usize, String> = HashMap::new();

        let result = replace_chartml_with_typst(
            content,
            &extraction,
            &chart_image_refs,
            &typst_rendered,
            &HashMap::new(),
        );

        // The ChartML block must be replaced (not present in output)
        assert!(
            !result.contains("```chartml"),
            "raw ChartML block must not appear in output: {result}"
        );
        // The placeholder must be present
        assert!(
            result.contains("Chart unavailable"),
            "placeholder missing from output: {result}"
        );
        assert!(
            result.contains("Revenue"),
            "chart title missing from placeholder: {result}"
        );
        // Surrounding content must be preserved
        assert!(result.contains("## Dashboard"), "heading missing: {result}");
        assert!(result.contains("After."), "trailing content missing: {result}");
    }

    /// When a chart title contains backticks or square brackets, the placeholder
    /// Typst markup must use properly escaped values so the Typst compiler can
    /// process the document without "unclosed raw block" or "unclosed delimiter"
    /// errors.
    #[test]
    fn failed_chart_with_special_title_escapes_correctly() {
        let content =
            "```chartml\ntype: chart\ntitle: \"Revenue from `orders` table [Q1]\"\nvisualize:\n  type: bar\n```";
        let extraction = chartml_utils::extract_chartml_specs(content);
        assert_eq!(extraction.specs.len(), 1);

        let chart_image_refs: HashMap<usize, String> = HashMap::new();
        let typst_rendered: HashMap<usize, String> = HashMap::new();

        let result = replace_chartml_with_typst(
            content,
            &extraction,
            &chart_image_refs,
            &typst_rendered,
            &HashMap::new(),
        );

        // The placeholder must contain escaped versions of the special chars
        assert!(
            result.contains("\\`orders\\`"),
            "backticks must be escaped in placeholder: {result}"
        );
        assert!(
            result.contains("\\[Q1\\]"),
            "square brackets must be escaped in placeholder: {result}"
        );
        // The placeholder must be valid enough to compile — verify via pdf_typst
        use crate::markdown_to_typst::markdown_to_typst;
        use crate::pdf_typst::{generate_pdf, wrap_document};
        let typst_body = markdown_to_typst(&result);
        let typst_doc = wrap_document("Test", &typst_body);
        let pdf = generate_pdf(&typst_doc, &std::collections::HashMap::new());
        assert!(
            pdf.is_ok(),
            "Typst compilation must succeed with escaped special chars in chart title: {:?}",
            pdf.err()
        );
    }

    /// When ALL charts fail (data and render both), the PDF must still succeed
    /// with placeholder blocks for each failed chart.
    #[test]
    fn all_charts_failed_pdf_still_succeeds() {
        let content = concat!(
            "## Dashboard\n\n",
            "```chartml\ntype: chart\ntitle: \"Chart A\"\nvisualize:\n  type: bar\n```\n\n",
            "Some text.\n\n",
            "```chartml\ntype: chart\ntitle: \"Chart B `with backtick`\"\nvisualize:\n  type: line\n```\n\n",
            "End."
        );
        let extraction = chartml_utils::extract_chartml_specs(content);
        assert_eq!(extraction.specs.len(), 2);

        // No charts resolved or rendered
        let chart_image_refs: HashMap<usize, String> = HashMap::new();
        let typst_rendered: HashMap<usize, String> = HashMap::new();

        let replaced = replace_chartml_with_typst(
            content,
            &extraction,
            &chart_image_refs,
            &typst_rendered,
            &HashMap::new(),
        );

        // Both charts must be placeholders
        assert_eq!(
            replaced.matches("Chart unavailable").count(),
            2,
            "both charts must show placeholder: {replaced}"
        );

        // Full Typst compilation must succeed
        let processed = strip_leading_title(&replaced, "Dashboard");
        use crate::markdown_to_typst::markdown_to_typst;
        use crate::pdf_typst::{generate_pdf, wrap_document_with_cover};
        let typst_body = markdown_to_typst(&processed);
        let typst_doc = wrap_document_with_cover("Dashboard", &typst_body, Some("May 2026"));
        let pdf = generate_pdf(&typst_doc, &std::collections::HashMap::new());
        assert!(
            pdf.is_ok(),
            "PDF must succeed even when all charts fail: {:?}",
            pdf.err()
        );
        assert!(pdf.unwrap().len() > 1000, "PDF must have non-trivial content");
    }
}
