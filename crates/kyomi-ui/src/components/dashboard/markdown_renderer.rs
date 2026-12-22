// SPDX-License-Identifier: AGPL-3.0-or-later

//! Markdown + ChartML renderer component.
//!
//! Splits content into alternating Markdown, code-block, and ChartML segments.
//! Markdown is rendered via `pulldown-cmark`, code blocks get syntax-styled
//! `<pre><code>` with a copy button, and ChartML blocks are delegated to
//! [`super::kyomi_chart::KyomiChart`] — the single source of truth for
//! per-chart state, override signals, header chrome, and the
//! `chartml_leptos::ChartMLChart` call that dispatches every `data:` shape
//! (inline, flat-remote, named-single, named-multi + transform) through the
//! chartml 6.0 resolver. Kyomi installs its `KyomiDatasourceProvider` via
//! Leptos context at the dashboard root so any chart spec carrying a
//! `datasource` slug + `query` flows through Kyomi's auth + datasource
//! plumbing transparently.

use std::collections::HashMap;

use chartml_chart_cartesian::CartesianRenderer;
use chartml_chart_metric::MetricRenderer;
use chartml_chart_pie::PieRenderer;
use chartml_chart_scatter::ScatterRenderer;
use chartml_chart_table::TableRenderer;
use chartml_core::spec::{ChartMLSpec, Component, VisualizeSpec};
use chartml_core::{ChartML, ChartRenderer};
use leptos::tachys::view::any_view::AnyView;
// `kyomi_palette` and `kyomi_theme` live in the tiny `kyomi-chart-theme`
// crate so they're accessible from both the browser rendering path
// (kyomi-ui compiled for wasm32) and the SSR rendering path (kyomi-agent
// via chartml_factory → PDF export, email snapshots, MCP chart app). The
// crate has zero server-only dependencies, so it compiles cleanly under
// the `hydrate` feature. Re-exported here so existing callers in this
// file don't have to touch their import paths.
#[cfg(target_arch = "wasm32")]
pub(crate) use kyomi_chart_theme::{kyomi_palette, kyomi_theme};
use crate::chartml_provider::{configured_chartml, ChartCacheWorkspaceId};
use super::kyomi_chart::KyomiChart;
use kyomi_types::text::safe_markdown_url;
use leptos::prelude::*;

// ---------------------------------------------------------------------------
// Content segmentation
// ---------------------------------------------------------------------------

/// A segment of dashboard content.
#[derive(Clone, Debug, PartialEq, Hash)]
enum ContentSegment {
    /// Plain markdown text to be rendered as HTML.
    Markdown(String),
    /// ChartML YAML content extracted from a ```chartml fenced code block.
    ///
    /// `yamls` carries one fully-serialized chart YAML per chart in the block.
    /// Non-chart components (`type: style`, `config`, `source`, `params`) are
    /// registered in the block's [`ChartML`] scope instead of rendered as
    /// chart cards, so they do not appear here.
    /// `chart_indices` holds each chart's original zero-based index within the
    /// block sequence for edit/splice callbacks.
    ChartML {
        yamls: Vec<String>,
        chart_indices: Vec<usize>,
        block_index: usize,
    },
    /// Non-chartml fenced code block.
    CodeBlock { language: String, code: String },
}

/// A parsed ChartML block: renderable charts (with their original sequence
/// indexes) plus document-scoped non-chart components validated for
/// registration on the `ChartML` instance.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ChartMLBlockParts {
    pub(crate) yamls: Vec<String>,
    pub(crate) chart_indices: Vec<usize>,
    pub(crate) components: Vec<String>,
    /// Number of entries in the original block sequence (1 for a mapping).
    pub(crate) array_len: usize,
}

/// A rendered document with its document-wide ChartML components (`type:
/// style`, `config`, `source`, `params`) in source order. Every chart in the
/// document is rendered with these registered on its `ChartML` instance, so
/// named styles and dashboard-scoped configs apply across chartml fences.
#[derive(Clone, Debug, PartialEq, Hash, Default)]
struct ParsedChartMLDocument {
    segments: Vec<ContentSegment>,
    components: Vec<String>,
}

/// Clean up incomplete ChartML code blocks during streaming.
///
/// When streaming content, the last `\`\`\`chartml` fence may not yet have a
/// closing `\`\`\``. This causes partial YAML to be parsed, producing errors.
/// This function removes everything from the last unclosed `\`\`\`chartml`
/// fence to the end of the content.
///
/// Matches the React implementation in MarkdownRenderer.jsx (lines 578-593).
fn clean_streaming_markdown(content: &str) -> String {
    let last_chartml_start = content.rfind("```chartml");
    match last_chartml_start {
        Some(start) => {
            // Check if there's a closing ``` after the ```chartml opening
            let after_opening = &content[start + 10..]; // Skip past "```chartml"
            let has_closing = after_opening.contains("```");
            if has_closing {
                // Block is complete, return as-is
                content.to_string()
            } else {
                // Incomplete block — strip everything from the opening fence onward
                content[..start].to_string()
            }
        }
        None => content.to_string(),
    }
}

/// Parse content into alternating Markdown, ChartML, and CodeBlock segments,
/// collecting document-scoped ChartML components separately from charts.
///
/// Scans for fenced code blocks (```language). ChartML blocks are extracted
/// separately from other code blocks. Everything outside fenced blocks is
/// treated as Markdown.
fn parse_document(content: &str) -> ParsedChartMLDocument {
    let mut segments = Vec::new();
    let mut components = Vec::new();
    let mut remaining = content;
    let mut chartml_block_index: usize = 0;

    loop {
        // Find the next fenced code block opening (``` at start of line)
        match find_any_fence(remaining) {
            Some((fence_start, language)) => {
                // Everything before the fence is Markdown
                let before = &remaining[..fence_start];
                if !before.trim().is_empty() {
                    segments.push(ContentSegment::Markdown(before.to_string()));
                }

                // Skip past the opening fence line
                let after_open = &remaining[fence_start..];
                let fence_end = after_open
                    .find('\n')
                    .map(|i| i + 1)
                    .unwrap_or(after_open.len());
                let inner = &after_open[fence_end..];

                // Find the closing ```
                match find_closing_fence(inner) {
                    Some(close_start) => {
                        let block_content = inner[..close_start].trim();

                        if language == "chartml" {
                            if !block_content.is_empty() {
                                let parts = split_chartml_render_block(block_content);
                                components.extend(parts.components);
                                if !parts.yamls.is_empty() {
                                    segments.push(ContentSegment::ChartML {
                                        yamls: parts.yamls,
                                        chart_indices: parts.chart_indices,
                                        block_index: chartml_block_index,
                                    });
                                }
                            }
                            chartml_block_index += 1;
                        } else if !block_content.is_empty() {
                            segments.push(ContentSegment::CodeBlock {
                                language: language.to_string(),
                                code: block_content.to_string(),
                            });
                        }

                        // Skip past the closing ``` line
                        let after_close = &inner[close_start..];
                        let close_fence_end = after_close
                            .find('\n')
                            .map(|i| i + 1)
                            .unwrap_or(after_close.len());
                        remaining = &after_close[close_fence_end..];
                    }
                    None => {
                        // No closing fence — treat rest as the block
                        let block_content = inner.trim();
                        if language == "chartml" {
                            if !block_content.is_empty() {
                                let parts = split_chartml_render_block(block_content);
                                components.extend(parts.components);
                                if !parts.yamls.is_empty() {
                                    segments.push(ContentSegment::ChartML {
                                        yamls: parts.yamls,
                                        chart_indices: parts.chart_indices,
                                        block_index: chartml_block_index,
                                    });
                                }
                            }
                            // Not incrementing here since we break out
                        } else if !block_content.is_empty() {
                            segments.push(ContentSegment::CodeBlock {
                                language: language.to_string(),
                                code: block_content.to_string(),
                            });
                        }
                        break;
                    }
                }
            }
            None => {
                // No more code blocks — rest is Markdown
                if !remaining.trim().is_empty() {
                    segments.push(ContentSegment::Markdown(remaining.to_string()));
                }
                break;
            }
        }
    }

    ParsedChartMLDocument { segments, components }
}

#[cfg(test)]
fn parse_segments(content: &str) -> Vec<ContentSegment> {
    parse_document(content).segments
}

/// Extract every document-scoped non-chart ChartML component (`type: style`,
/// `config`, `source`, `params`) from a markdown document in source order.
pub(crate) fn document_component_yamls(content: &str) -> Vec<String> {
    parse_document(content).components
}

/// Render a setup error in the same visual slot as ChartMLChart's error tile.
pub(crate) fn chart_setup_error_view(error: String) -> AnyView {
    view! {
        <div class="chart-card">
            <div class="chartml-error" role="alert">
                <p style="color: #dc3545; font-family: monospace; padding: 12px; background: #fff5f5; border: 1px solid #dc3545; border-radius: 4px;">
                    {error}
                </p>
            </div>
        </div>
    }
    .into_any()
}

/// Find the byte offset and language of the next fenced code block opening.
/// Returns `(offset, language)` where language may be empty.
fn find_any_fence(text: &str) -> Option<(usize, &str)> {
    let pattern = "```";
    for (idx, _) in text.match_indices(pattern) {
        // Must be at start of text or preceded by a newline
        if idx == 0 || text.as_bytes().get(idx - 1) == Some(&b'\n') {
            let after = &text[idx + 3..];
            // Extract language identifier (everything until newline or end)
            let lang_end = after.find('\n').unwrap_or(after.len());
            let lang = after[..lang_end].trim();
            // Opening fence: has a language identifier
            if !lang.is_empty() {
                return Some((idx, lang));
            }
            // A bare ``` followed by newline with no language — could be an
            // opening fence for a no-language block. We only treat it as an
            // opening fence if the content after it contains a closing fence.
            if lang_end < after.len() {
                let inner = &after[lang_end + 1..];
                if find_closing_fence(inner).is_some() {
                    return Some((idx, ""));
                }
            }
        }
    }
    None
}

/// Find the byte offset of a closing ``` fence.
fn find_closing_fence(text: &str) -> Option<usize> {
    let pattern = "```";
    for (idx, _) in text.match_indices(pattern) {
        if idx == 0 || text.as_bytes().get(idx - 1) == Some(&b'\n') {
            let after = idx + 3;
            match text.as_bytes().get(after) {
                None | Some(b'\n') | Some(b'\r') | Some(b' ') => return Some(idx),
                _ => continue,
            }
        }
    }
    None
}

/// Split a ChartML block into `(original sequence length, [(array_index, YAML)])`.
/// A mapping/failed parse returns one entry at index 0 with `array_len == 1`.
fn split_chartml_entries(block_content: &str) -> (usize, Vec<(usize, String)>) {
    match serde_yaml::from_str::<serde_yaml::Value>(block_content) {
        Ok(serde_yaml::Value::Sequence(items)) => {
            let array_len = items.len();
            let per_item: Vec<(usize, String)> = items
                .iter()
                .enumerate()
                .filter_map(|(index, v)| serde_yaml::to_string(v).ok().map(|yaml| (index, yaml)))
                .collect();
            if per_item.is_empty() {
                (1, vec![(0, block_content.to_string())])
            } else {
                (array_len, per_item)
            }
        }
        _ => (1, vec![(0, block_content.to_string())]),
    }
}

/// Parse a ```chartml``` block. If the YAML top-level value is a Sequence,
/// return each item re-serialized to its own YAML string. If it's a Mapping
/// (or fails to parse), return a single-element vec containing the original
/// block content unchanged.
pub(crate) fn split_chartml_block(block_content: &str) -> Vec<String> {
    split_chartml_entries(block_content)
        .1
        .into_iter()
        .map(|(_, yaml)| yaml)
        .collect()
}

/// Is `yaml` a valid non-chart ChartML component that belongs in the
/// document's `ChartML` scope rather than as a rendered chart?
///
/// Only components accepted by `ChartML::register_component` are excluded
/// from chart rendering. A malformed style/config/source/params item stays a
/// chart item so ChartMLChart renders its parse/validation error instead of
/// silently dropping it.
fn chartml_component_yaml(yaml: &str) -> Option<String> {
    let parsed = chartml_core::parse(yaml).ok()?;
    let ChartMLSpec::Single(component) = parsed else {
        return None;
    };
    if matches!(component.as_ref(), Component::Chart(_)) {
        return None;
    }
    ChartML::new().register_component(yaml).ok()?;
    Some(yaml.to_string())
}

/// Split a ChartML block into renderable chart items and document-scoped
/// components. Non-chart components are registered in the document's
/// `ChartML` scope, not rendered as chart cards. Chart items keep their
/// original sequence index so edit/delete/splice callbacks address the exact
/// item in the source YAML.
pub(crate) fn split_chartml_render_block(block_content: &str) -> ChartMLBlockParts {
    let (array_len, entries) = split_chartml_entries(block_content);
    let mut yamls = Vec::new();
    let mut chart_indices = Vec::new();
    let mut components = Vec::new();
    for (array_index, yaml) in entries {
        if let Some(component) = chartml_component_yaml(&yaml) {
            components.push(component);
        } else {
            yamls.push(yaml);
            chart_indices.push(array_index);
        }
    }
    ChartMLBlockParts {
        yamls,
        chart_indices,
        components,
        array_len,
    }
}

/// Splice a single chart item back into a chartml block.
///
/// - If `block_content` is a single YAML mapping, `array_index` MUST be `0`
///   and the block is replaced wholesale with `new_item_yaml`.
/// - If `block_content` is a YAML sequence, the `array_index`-th entry is
///   replaced with `new_item_yaml`'s parsed value and the sequence is
///   re-serialized as YAML.
/// - If `block_content` fails to parse, or the index is out of range for a
///   sequence (or non-zero for a mapping), returns `None`.
///
/// The returned string is a YAML document ready to be substituted back into
/// the text between the opening ```` ```chartml ```` fence and the closing
/// ```` ``` ```` fence. It does NOT include fence lines.
pub(crate) fn splice_chartml_item(
    block_content: &str,
    array_index: usize,
    new_item_yaml: &str,
) -> Option<String> {
    // Parsed as `serde_yaml::Value`, whose mappings keep their key order, so
    // splicing one item does not reorder the keys of the others (or its own).
    let parsed: serde_yaml::Value = serde_yaml::from_str(block_content).ok()?;
    match parsed {
        serde_yaml::Value::Sequence(mut items) => {
            if array_index >= items.len() {
                return None;
            }
            let new_item: serde_yaml::Value = serde_yaml::from_str(new_item_yaml).ok()?;
            items[array_index] = new_item;
            serde_yaml::to_string(&serde_yaml::Value::Sequence(items)).ok()
        }
        serde_yaml::Value::Mapping(_) => {
            if array_index != 0 {
                return None;
            }
            Some(new_item_yaml.to_string())
        }
        // Null / scalar / etc. — not a valid chartml block shape.
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Markdown → HTML
// ---------------------------------------------------------------------------

/// Convert untrusted Markdown to HTML using pulldown-cmark with GFM extensions.
/// Raw HTML tags are discarded and unsafe Markdown destinations are blanked
/// before the result reaches `inner_html`.
fn markdown_to_html(markdown: &str) -> String {
    use pulldown_cmark::{CowStr, Event, Options, Tag};
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS;
    // Replace horizontal rules with a centered asterism — an editorial
    // typographic ornament rendered in Instrument Serif (font-display) at
    // a muted color. See DESIGN.md "Typographic Marks".
    const ASTERISM_HTML: &str = "<div class=\"my-10 text-center text-[color:var(--color-muted-foreground)] text-xl font-display\">\u{2042}</div>";
    let parser = pulldown_cmark::Parser::new_ext(markdown, options).map(|event| match event {
        Event::Rule => Event::Html(CowStr::Borrowed(ASTERISM_HTML)),
        Event::Html(_) | Event::InlineHtml(_) => Event::Text(CowStr::Borrowed("")),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let dest_url = if safe_markdown_url(&dest_url, false) {
                dest_url
            } else {
                CowStr::Borrowed("")
            };
            Event::Start(Tag::Link {
                link_type,
                dest_url,
                title,
                id,
            })
        }
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => {
            let dest_url = if safe_markdown_url(&dest_url, true) {
                dest_url
            } else {
                CowStr::Borrowed("")
            };
            Event::Start(Tag::Image {
                link_type,
                dest_url,
                title,
                id,
            })
        }
        other => other,
    });
    let mut html_output = String::new();
    pulldown_cmark::html::push_html(&mut html_output, parser);
    // Add loading="lazy" to all images for performance
    html_output = html_output.replace("<img ", "<img loading=\"lazy\" ");
    html_output
}

// ---------------------------------------------------------------------------
// Parameter substitution
// ---------------------------------------------------------------------------

/// Replace `{{param_id}}` placeholders with parameter values.
///
/// Operates on raw text — when applied to a full ChartML YAML spec, every
/// occurrence of `{{key}}` (in `query:` fields, `title:`, anywhere else) is
/// substituted. This matches the legacy behavior of the React frontend and
/// keeps existing dashboard templates working unchanged through the
/// chartml 5.0 cutover.
pub(crate) fn substitute_params(yaml: &str, params: &HashMap<String, String>) -> String {
    let mut result = yaml.to_string();
    for (key, value) in params {
        result = result.replace(&format!("{{{{{key}}}}}"), value);
    }
    result
}

// ---------------------------------------------------------------------------
// ChartML spec extraction helpers
// ---------------------------------------------------------------------------
// Used to populate the `ChartHeaderBar` selectors. The chart title itself is
// extracted by chartml-leptos directly from the YAML it receives, so the
// renderer doesn't surface it here.

/// Extract the chart type from a parsed YAML spec (e.g. "bar", "line", "pie").
pub(crate) fn extract_chart_type(spec: &serde_json::Value) -> Option<String> {
    spec.get("visualize")
        .and_then(|v| v.get("type"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Extract the chart orientation from a parsed YAML spec (e.g. "horizontal").
pub(crate) fn extract_chart_orientation(spec: &serde_json::Value) -> Option<String> {
    spec.get("visualize")
        .and_then(|v| v.get("orientation"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Extract the chart mode from a parsed YAML spec (e.g. "stacked", "grouped").
pub(crate) fn extract_chart_mode(spec: &serde_json::Value) -> Option<String> {
    spec.get("visualize")
        .and_then(|v| v.get("mode"))
        .and_then(|v| v.as_str())
        .map(String::from)
}

/// Extract the explicit chart height from `visualize.style.height` in the YAML spec.
///
/// Returns `None` if the spec omits it — callers should fall back to the
/// per-type renderer default (via [`default_chart_height_for_type`]) so the
/// loading placeholder reserves the same vertical space the rendered chart
/// will occupy, preventing layout shift on data-arrival.
pub(crate) fn extract_chart_height(spec: &serde_json::Value) -> Option<f64> {
    spec.get("visualize")
        .and_then(|v| v.get("style"))
        .and_then(|s| s.get("height"))
        .and_then(|h| h.as_f64())
}

/// Hard fallback when we can't look up a per-type default — matches the
/// historical blanket default used before KYO-118 and the `height` returned
/// by every non-metric built-in renderer today.
const GENERIC_CHART_HEIGHT_PX: f64 = 400.0;

/// Return the built-in default height (in pixels) for the given chart type
/// by asking the matching concrete renderer. Used when the YAML spec omits
/// an explicit `visualize.style.height` so the outer wrapper reserves the
/// same height the rendered chart will occupy — metric cards are 150px,
/// everything else is 400px.
///
/// TODO(KYO-109): The render-pipeline unification ticket should move this
/// reserved-height calc into `chartml-core` (or a shared Kyomi helper) so
/// the Leptos consumer doesn't have to know which concrete renderer backs
/// each chart type. Today we mirror `configured_chartml`'s type → renderer
/// mapping by hand.
pub(crate) fn default_chart_height_for_type(chart_type: Option<&str>) -> f64 {
    // Ask the concrete renderer for its own default. The renderers'
    // `default_dimensions` currently ignores the spec arg, but we pass a
    // minimal `VisualizeSpec` (typed to match the renderer) so future
    // spec-aware defaults work without another round of wiring.
    let chart_type = match chart_type {
        Some(t) => t,
        None => return GENERIC_CHART_HEIGHT_PX,
    };
    let viz: VisualizeSpec = match serde_json::from_value(serde_json::json!({
        "type": chart_type,
    })) {
        Ok(v) => v,
        Err(_) => return GENERIC_CHART_HEIGHT_PX,
    };
    let dims = match chart_type {
        "bar" | "line" | "area" => CartesianRenderer::new().default_dimensions(&viz),
        "pie" | "donut" | "doughnut" => PieRenderer::new().default_dimensions(&viz),
        "scatter" => ScatterRenderer::new().default_dimensions(&viz),
        "metric" => MetricRenderer::new().default_dimensions(&viz),
        "table" => TableRenderer::new().default_dimensions(&viz),
        _ => None,
    };
    dims.map(|d| d.height).unwrap_or(GENERIC_CHART_HEIGHT_PX)
}

/// Extract `layout.colSpan` (or snake_case `col_span`) from a parsed spec,
/// clamped to 1..=12. Defaults to 12 when missing / invalid.
pub(crate) fn extract_col_span(spec: &serde_json::Value) -> u8 {
    let raw = spec
        .get("layout")
        .and_then(|l| l.get("colSpan").or_else(|| l.get("col_span")))
        .and_then(|v| v.as_u64());
    match raw {
        Some(n) if (1..=12).contains(&n) => n as u8,
        _ => 12,
    }
}

/// Map colSpan (1..=12) to static Tailwind classes. Mobile = full width,
/// `md:` breakpoint = specified span. Static strings so Tailwind's content
/// scanner picks them up.
pub(crate) fn chart_col_span_class(col_span: u8) -> &'static str {
    match col_span {
        1 => "col-span-12 md:col-span-1",
        2 => "col-span-12 md:col-span-2",
        3 => "col-span-12 md:col-span-3",
        4 => "col-span-12 md:col-span-4",
        5 => "col-span-12 md:col-span-5",
        6 => "col-span-12 md:col-span-6",
        7 => "col-span-12 md:col-span-7",
        8 => "col-span-12 md:col-span-8",
        9 => "col-span-12 md:col-span-9",
        10 => "col-span-12 md:col-span-10",
        11 => "col-span-12 md:col-span-11",
        _ => "col-span-12", // 12 or anything unexpected
    }
}

/// Set `layout.colSpan` in a per-item ChartML YAML string.
///
/// Parses the YAML, sets or creates the `layout.colSpan` field, and
/// re-serializes, keeping every other key in the order it was written. Returns `None` if the YAML cannot be parsed or serialized.
///
/// Used by the `chart-resize-request` handler in the dashboard editor to
/// persist width changes made via the WYSIWYG drag-to-resize handles.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn set_col_span(yaml: &str, new_col_span: u8) -> Option<String> {
    let mut spec: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
    let layout = mapping_child(spec.as_mapping_mut()?, "layout")?;
    layout.insert("colSpan".into(), serde_yaml::Value::Number(new_col_span.into()));
    serde_yaml::to_string(&spec).ok()
}

/// The mapping under `key`, created empty when absent; `None` when the key
/// holds something that is not a mapping.
#[cfg(any(target_arch = "wasm32", test))]
fn mapping_child<'a>(
    parent: &'a mut serde_yaml::Mapping,
    key: &str,
) -> Option<&'a mut serde_yaml::Mapping> {
    if !parent.contains_key(key) {
        parent.insert(key.into(), serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    }
    parent.get_mut(key)?.as_mapping_mut()
}

/// Set `visualize.style.height` in a per-item ChartML YAML string.
///
/// Parses the YAML, sets or creates the `visualize.style.height` field, and
/// re-serializes. Returns `None` if the YAML cannot be parsed or serialized.
///
/// Used by the `chart-resize-request` handler in the dashboard editor to
/// persist height changes made via the WYSIWYG drag-to-resize handles.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn set_chart_height(yaml: &str, new_height: f64) -> Option<String> {
    let mut spec: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
    let visualize = mapping_child(spec.as_mapping_mut()?, "visualize")?;
    let style = mapping_child(visualize, "style")?;
    // Store as integer when the value is whole-number to keep YAML clean
    let height = if new_height.fract() == 0.0 {
        serde_yaml::Number::from(new_height as i64)
    } else {
        serde_yaml::Number::from(new_height)
    };
    style.insert("height".into(), serde_yaml::Value::Number(height));
    serde_yaml::to_string(&spec).ok()
}

// ---------------------------------------------------------------------------
// Sub-components
// ---------------------------------------------------------------------------

/// Renders a non-chartml fenced code block with language badge and copy button.
#[component]
fn CodeBlockView(
    #[prop(into)] language: String,
    #[prop(into)] code: String,
) -> impl IntoView {
    let code_for_copy = code.clone();
    let (copied, set_copied) = signal(false);

    let on_copy = move |_| {
        let text = code_for_copy.clone();
        leptos::task::spawn_local(async move {
            if let Some(window) = web_sys::window() {
                let clipboard = window.navigator().clipboard();
                let promise = clipboard.write_text(&text);
                let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
                set_copied.try_set(true);
                gloo_timers::future::TimeoutFuture::new(2000).await;
                set_copied.try_set(false);
            }
        });
    };

    let lang_display = language.clone();

    view! {
        <div class="relative group my-4">
            // Language badge
            <div class="absolute top-2 left-3 z-10">
                <span class="text-xs font-mono text-muted-foreground/70 select-none">
                    {lang_display}
                </span>
            </div>
            // Copy button
            <button
                on:click=on_copy
                class="absolute top-2 right-2 p-1.5 rounded-md bg-accent hover:bg-secondary/80 opacity-0 group-hover:opacity-100 transition-opacity z-10 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring focus-visible:opacity-100"
                title=move || if copied.get() { "Copied!" } else { "Copy code" }
            >
                {move || {
                    if copied.get() {
                        view! {
                            <svg class="h-4 w-4 text-success-foreground" fill="none" stroke="currentColor" viewBox="0 0 24 24">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M5 13l4 4L19 7" />
                            </svg>
                        }.into_any()
                    } else {
                        view! {
                            <svg class="h-4 w-4 text-muted-foreground" fill="none" stroke="currentColor" viewBox="0 0 24 24">
                                <path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M8 5H6a2 2 0 00-2 2v12a2 2 0 002 2h10a2 2 0 002-2v-1M8 5a2 2 0 002 2h2a2 2 0 002-2M8 5a2 2 0 012-2h2a2 2 0 012 2m0 0h2a2 2 0 012 2v3m2 4H10m0 0l3-3m-3 3l3 3" />
                            </svg>
                        }.into_any()
                    }
                }}
            </button>
            // Code content
            <pre class="rounded-md bg-muted p-4 pt-8 overflow-x-auto text-sm">
                <code class="font-mono text-foreground">
                    {code}
                </code>
            </pre>
        </div>
    }
}

/// Switch one chart item's type in place, for saving to the dashboard source.
///
/// Only the item's `visualize` block is rewritten (the type, the fields the new
/// type needs, and the properties it cannot keep, as the chart shows them, with
/// the keys that remain in the order they were written);
/// everything else keeps its keys in the order the author wrote them, because
/// the item is edited as a `serde_yaml::Value`, whose mappings keep their order.
/// Returns `None` when the item has no `visualize` block to switch.
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn switch_chart_item_type(yaml: &str, new_type: &str) -> Option<String> {
    let mut item: serde_yaml::Value = serde_yaml::from_str(yaml).ok()?;
    switch_visualize_type_in_place(item.get_mut("visualize")?, new_type)?;
    serde_yaml::to_string(&item).ok()
}

/// Switch a `visualize` mapping's type in place through
/// `kyomi_chart_theme::switch_visualize_type`, the one cleanup every chart-type
/// switch uses, keeping the keys that remain in the order they were written.
/// Returns `None` when `visualize` is not a mapping.
pub(crate) fn switch_visualize_type_in_place(
    visualize: &mut serde_yaml::Value,
    new_type: &str,
) -> Option<()> {
    let original = visualize.as_mapping()?.clone();
    let mut viz_json = match serde_json::to_value(&*visualize).ok()? {
        serde_json::Value::Object(map) => map,
        _ => return None,
    };
    let original_type = viz_json
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    kyomi_chart_theme::switch_visualize_type(&mut viz_json, &original_type, new_type);
    *visualize = serde_yaml::Value::Mapping(rebuild_in_original_order(&original, viz_json)?);
    Some(())
}

/// `converted` (a `serde_json` map, so its keys are sorted) as a YAML mapping
/// laid out like `original`: keys that survive keep their position, and a value
/// the switch did not change keeps its own YAML (so its nested key order too);
/// keys the switch added come last, and keys it removed are gone.
fn rebuild_in_original_order(
    original: &serde_yaml::Mapping,
    mut converted: serde_json::Map<String, serde_json::Value>,
) -> Option<serde_yaml::Mapping> {
    let mut rebuilt = serde_yaml::Mapping::new();
    for (key, old_value) in original {
        // A key that is not text cannot be matched to the converted map, and
        // skipping it would drop it from the saved item, so the switch is refused.
        let name = key.as_str()?;
        let Some(new_value) = converted.remove(name) else { continue };
        let unchanged = serde_json::to_value(old_value).ok().as_ref() == Some(&new_value);
        let value = if unchanged { old_value.clone() } else { serde_yaml::to_value(new_value).ok()? };
        rebuilt.insert(key.clone(), value);
    }
    for (name, value) in converted {
        rebuilt.insert(name.into(), serde_yaml::to_value(value).ok()?);
    }
    Some(rebuilt)
}

/// Apply type/orientation/mode overrides to a parsed ChartML spec.
///
/// Matches React's `ChartWithChrome` useMemo logic:
/// - Applies `type_override` to `visualize.type`
/// - Applies `orientation_override` (Some = set, None = remove)
/// - Applies `mode_override` (Some = set, None = remove)
/// - A type change goes through `kyomi_chart_theme::switch_visualize_type`: it
///   converts the fields across chart/table/metric and drops the `orientation`,
///   `mode` and per-row `mark` the new type does not have
pub(crate) fn apply_spec_overrides(
    yaml: &str,
    type_override: Option<&str>,
    orientation_override: Option<Option<&str>>,
    mode_override: Option<Option<&str>>,
) -> String {
    let mut spec: serde_json::Value = match serde_yaml::from_str(yaml) {
        Ok(v) => v,
        Err(_) => return yaml.to_string(),
    };

    let viz = match spec.get_mut("visualize").and_then(|v| v.as_object_mut()) {
        Some(v) => v,
        None => return yaml.to_string(),
    };

    let original_type = viz
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Apply orientation override (Some(Some("horizontal")) = set, Some(None) = remove)
    if let Some(orient_val) = orientation_override {
        if let Some(o) = orient_val {
            viz.insert(
                "orientation".to_string(),
                serde_json::Value::String(o.to_string()),
            );
        } else {
            viz.remove("orientation");
        }
    }

    // Apply mode override (Some(Some("stacked")) = set, Some(None) = remove)
    if let Some(mode_val) = mode_override {
        if let Some(m) = mode_val {
            viz.insert("mode".to_string(), serde_json::Value::String(m.to_string()));
        } else {
            viz.remove("mode");
        }
    }

    // Apply the type override last, through the one shared switch, so a type
    // change also drops an orientation/mode the new type does not have.
    if let Some(t) = type_override {
        kyomi_chart_theme::switch_visualize_type(viz, &original_type, t);
    }

    // Re-serialize to YAML
    serde_yaml::to_string(&spec).unwrap_or_else(|_| yaml.to_string())
}

// ---------------------------------------------------------------------------
// Main component
// ---------------------------------------------------------------------------

/// Renders dashboard markdown content, handling embedded ChartML code blocks.
///
/// Markdown segments are converted to HTML via `pulldown-cmark` and rendered
/// with Tailwind prose classes. Code blocks get styled `<pre><code>` with a
/// copy button. ChartML blocks are parsed, data is fetched, and charts are
/// rendered as SVG using chartml-core.
#[component]
pub fn MarkdownRenderer(
    /// The markdown content to render (may contain ```chartml blocks)
    #[prop(into)]
    content: Signal<String>,
    /// Parameter values for SQL template substitution
    #[prop(into, optional)]
    parameters: Signal<HashMap<String, String>>,
    /// Whether content is currently being streamed (incomplete markdown cleanup)
    #[prop(optional)]
    is_streaming: Option<Signal<bool>>,
    /// Callback when a chart's "edit" action is clicked (block_index, array_index)
    #[prop(optional)]
    on_edit_chart: Option<Callback<(usize, usize)>>,
    /// Callback when a chart's "delete" action is clicked
    #[prop(optional)]
    on_delete_chart: Option<Callback<(usize, usize)>>,
    /// Callback to save a chart to another dashboard (receives chart YAML wrapped in code fence)
    #[prop(optional)]
    on_save_to_dashboard: Option<Callback<String>>,
    /// Callback to show chart info/spec (receives chart YAML)
    #[prop(optional)]
    on_chart_info: Option<Callback<String>>,
    /// Callback for "ask about this chart" — receives chart YAML wrapped in code fence
    #[prop(optional)]
    on_ask_about_chart: Option<Callback<String>>,
    /// User's chart palette preference (e.g. "kyomi", "balanced", "vibrant", "accessible")
    #[prop(optional, into)]
    chart_palette: Option<String>,
    /// Additional CSS class(es) to apply to the prose wrapper div
    #[prop(optional, into)]
    class: Option<String>,
    /// Optional workspace UUID. When non-empty and no
    /// `chartml_leptos::ProviderRef` is already in Leptos context,
    /// `MarkdownRenderer` installs a `KyomiDatasourceProvider` (and the
    /// matching IndexedDB cache backend signal) scoped to that workspace via
    /// [`crate::chartml_provider::provide_chart_context`]. Lets callers that
    /// mount outside `DashboardChartProviders` (e.g. the Watches alerts +
    /// execution-log viewers — KYO-119) render chartml blocks with
    /// `data: { datasource, query }` without patching each callsite
    /// individually. When the caller doesn't pass it, passes an empty
    /// string, or a provider is already in context (the Dashboard
    /// viewer/editor case), this prop is a no-op — preserving today's
    /// behavior for every existing caller.
    ///
    /// Empty string is the "no id" sentinel because Leptos' `#[prop(optional,
    /// into)]` on `String` already wraps the caller's value in `Some` for
    /// the internal field, so we can't distinguish "caller passed nothing"
    /// from "caller passed `None`" at runtime — treating `""` as "skip"
    /// gives callers a single knob that matches `UserContext.workspace_id
    /// .unwrap_or_default()` naturally.
    #[prop(optional, into)]
    workspace_id: String,
) -> impl IntoView {
    // Register the chart provider + cache backend for this subtree when the
    // caller asks for it and nothing higher up has already done so. Dashboards
    // wire `DashboardChartProviders` above `MarkdownRenderer`, so they keep
    // that single shared provider + cache. Watches/other hosts that mount the
    // renderer in isolation pass `workspace_id` and we install the same
    // context entries locally — same plumbing, just narrower scope.
    //
    // Called at component-body scope (before the view tree is built) so the
    // `provide_context` entries are visible to every descendant
    // `ChartMLChart` via `use_context`.
    if !workspace_id.is_empty()
        && use_context::<chartml_leptos::ProviderRef>().is_none()
    {
        crate::chartml_provider::provide_chart_context(&workspace_id);
    }

    let workspace_id = if workspace_id.is_empty() {
        use_context::<ChartCacheWorkspaceId>()
            .map(|c| c.0)
            .unwrap_or_default()
    } else {
        workspace_id
    };

    let palette_name = chart_palette.unwrap_or_else(|| "kyomi".to_string());
    let theme_state = crate::components::theme::use_theme();
    let is_dark = theme_state
        .map(|s| s.effective.get_untracked() == "dark")
        .unwrap_or(false);
    let extra_class = class.unwrap_or_default();

    let parsed = Memo::new(move |_| {
        let Some(raw) = content.try_get() else { return ParsedChartMLDocument::default() };
        let cleaned = match is_streaming {
            Some(streaming_sig) if streaming_sig.try_get().unwrap_or(false) => {
                clean_streaming_markdown(&raw)
            }
            _ => raw,
        };
        parse_document(&cleaned)
    });
    let document_components =
        Memo::new(move |_| parsed.try_get().map(|doc| doc.components).unwrap_or_default());

    // Store callbacks in StoredValue so they can be cloned into the For loop closure.
    let edit_cb = StoredValue::new(on_edit_chart);
    let delete_cb = StoredValue::new(on_delete_chart);
    let save_cb = StoredValue::new(on_save_to_dashboard);
    let info_cb = StoredValue::new(on_chart_info);
    let ask_cb = StoredValue::new(on_ask_about_chart);

    view! {
        // Single outer grid lets adjacent chartml blocks share rows; each
        // segment picks its own col-span so two `colSpan: 6` charts in
        // separate ```chartml``` fences render side-by-side instead of in
        // isolated 12-column grids. Prose typography rules still apply
        // inside each Markdown segment's inner_html div.
        <div class=format!("prose-kyomi grid grid-cols-12 gap-4{}", if extra_class.is_empty() { String::new() } else { format!(" {extra_class}") })>
            <For
                each=move || {
                    parsed.try_get().unwrap_or_default().segments.into_iter().enumerate().collect::<Vec<_>>()
                }
                key=|(i, seg)| {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    i.hash(&mut hasher);
                    match seg {
                        ContentSegment::ChartML { block_index, .. } => {
                            "chartml".hash(&mut hasher);
                            block_index.hash(&mut hasher);
                        }
                        other => other.hash(&mut hasher),
                    }
                    hasher.finish()
                }
                children=move |(_, segment)| {
                    match segment {
                        ContentSegment::Markdown(md) => {
                            let html = markdown_to_html(&md);
                            view! {
                                <div class="col-span-12" inner_html=html></div>
                            }.into_any()
                        }
                        ContentSegment::CodeBlock { language, code } => {
                            view! {
                                <div class="col-span-12">
                                    <CodeBlockView language=language code=code />
                                </div>
                            }.into_any()
                        }
                        ContentSegment::ChartML { yamls, chart_indices, block_index } => {
                            let Some(edit) = edit_cb.try_get_value() else { return view! { <div/> }.into_any() };
                            let Some(delete) = delete_cb.try_get_value() else { return view! { <div/> }.into_any() };
                            let Some(save) = save_cb.try_get_value() else { return view! { <div/> }.into_any() };
                            let Some(info) = info_cb.try_get_value() else { return view! { <div/> }.into_any() };
                            let Some(ask) = ask_cb.try_get_value() else { return view! { <div/> }.into_any() };
                            // Emit each chart as its own grid item directly into the
                            // outer grid (no nested `grid grid-cols-12` wrapper) so
                            // siblings from different ChartML segments can share rows.
                            let palette_for_charts = palette_name.clone();
                            let workspace_id_for_charts = workspace_id.clone();
                            let components_memo = document_components;
                            yamls
                                .into_iter()
                                .zip(chart_indices)
                                .map(|(chart_yaml, array_index)| {
                                    let col_span = serde_yaml::from_str::<serde_json::Value>(&chart_yaml)
                                        .ok()
                                        .as_ref()
                                        .map(extract_col_span)
                                        .unwrap_or(12);
                                    let col_class = chart_col_span_class(col_span);
                                    let palette_for_chart = palette_for_charts.clone();
                                    let ws_id_for_chart = workspace_id_for_charts.clone();
                                    // Reactive in the document components too: a
                                    // style/config-only fence does not alter this
                                    // chart segment's key, so the chart must
                                    // re-resolve when the document styles change.
                                    let chart_view = move || -> AnyView {
                                        let components = components_memo.try_get().unwrap_or_default();
                                        let chart_yaml = chart_yaml.clone();
                                        let palette = palette_for_chart.clone();
                                        let ws_id = ws_id_for_chart.clone();
                                        let chartml = match configured_chartml(
                                            &palette,
                                            is_dark,
                                            &ws_id,
                                            &components,
                                        ) {
                                            Ok(chartml) => chartml,
                                            Err(error) => {
                                                return view! {
                                                    <div class=col_class>
                                                        {chart_setup_error_view(error)}
                                                    </div>
                                                }.into_any();
                                            }
                                        };
                                        view! {
                                            <div class=col_class>
                                                <KyomiChart
                                                    yaml=chart_yaml
                                                    block_index=block_index
                                                    array_index=array_index
                                                    parameters=parameters
                                                    chartml=chartml
                                                    on_edit_chart=edit
                                                    on_delete_chart=delete
                                                    on_save_to_dashboard=save
                                                    on_chart_info=info
                                                    on_ask_about_chart=ask
                                                />
                                            </div>
                                        }.into_any()
                                    };
                                    chart_view.into_any()
                                })
                                .collect_view()
                                .into_any()
                        }
                    }
                }
            />
        </div>
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

// Tests for `kyomi_palette` and `kyomi_theme` live alongside their
// definitions in `crates/kyomi-chart-theme/src/lib.rs`.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_plain_markdown_only() {
        let segments = parse_segments("# Hello\n\nSome text.");
        assert_eq!(segments.len(), 1);
        assert!(matches!(&segments[0], ContentSegment::Markdown(_)));
    }

    #[test]
    fn test_chartml_block_extraction() {
        let input = "# Title\n\n```chartml\ntype: bar\ndata: test\n```\n\nMore text.";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 3);
        assert!(matches!(&segments[0], ContentSegment::Markdown(_)));
        match &segments[1] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls.len(), 1);
                assert!(yamls[0].contains("type: bar"));
            }
            _ => panic!("expected ChartML segment"),
        }
        assert!(matches!(&segments[2], ContentSegment::Markdown(_)));
    }

    #[test]
    fn test_multiple_chartml_blocks() {
        let input =
            "Text\n```chartml\nchart1\n```\nMiddle\n```chartml\nchart2\n```\nEnd";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 5);
        assert!(matches!(&segments[0], ContentSegment::Markdown(_)));
        match &segments[1] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls.len(), 1);
                assert_eq!(yamls[0], "chart1");
            }
            _ => panic!("expected ChartML segment"),
        }
        assert!(matches!(&segments[2], ContentSegment::Markdown(_)));
        match &segments[3] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls.len(), 1);
                assert_eq!(yamls[0], "chart2");
            }
            _ => panic!("expected ChartML segment"),
        }
        assert!(matches!(&segments[4], ContentSegment::Markdown(_)));
    }

    #[test]
    fn test_chartml_at_start() {
        let input = "```chartml\nchart_data\n```\nAfter.";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 2);
        match &segments[0] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls.len(), 1);
                assert_eq!(yamls[0], "chart_data");
            }
            _ => panic!("expected ChartML segment"),
        }
        assert!(matches!(&segments[1], ContentSegment::Markdown(_)));
    }

    #[test]
    fn test_empty_content() {
        let segments = parse_segments("");
        assert!(segments.is_empty());
    }

    #[test]
    fn test_non_chartml_code_blocks_are_code_segments() {
        let input = "```python\nprint('hello')\n```";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 1);
        assert!(matches!(
            &segments[0],
            ContentSegment::CodeBlock { language, code }
            if language == "python" && code == "print('hello')"
        ));
    }

    #[test]
    fn test_markdown_to_html_basic() {
        let html = markdown_to_html("**bold** and *italic*");
        assert!(html.contains("<strong>bold</strong>"));
        assert!(html.contains("<em>italic</em>"));
    }

    #[test]
    fn markdown_raw_html_cannot_add_active_elements_or_attributes() {
        let html = markdown_to_html(
            "<script>alert(1)</script>\n\n<img src=x onerror=alert(1)>\n\n<a href=\"javascript:alert(1)\" inert onclick=\"alert(1)\">bad</a>",
        );
        assert!(!html.contains("<script"));
        assert!(!html.contains("<img"));
        assert!(!html.contains("<a "));
        assert!(!html.contains("onerror"));
        assert!(!html.contains("onclick"));
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("inert"));
    }

    #[test]
    fn markdown_strips_audited_inline_event_attribute() {
        let html = markdown_to_html("<span onclick=\"void(0)\">Synthetic audit text</span>");
        assert!(!html.contains("onclick"), "{html}");
        assert!(html.contains("Synthetic audit text"), "{html}");
    }

    #[test]
    fn markdown_unsafe_destinations_cannot_reach_href_or_src() {
        for (markdown, safe_attribute) in [
            ("[click](javascript:alert%281%29)", "href=\"\""),
            ("[click](JaVaScRiPt:alert%281%29)", "href=\"\""),
            ("[click](data:text/html,hello)", "href=\"\""),
            ("[click](vbscript:msgbox%281%29)", "href=\"\""),
            ("[click](java&#x09;script:alert%281%29)", "href=\"\""),
            ("[click](javascript&#58;alert%281%29)", "href=\"\""),
            ("![image](data:image/svg+xml,%3Csvg%3E)", "src=\"\""),
            ("![image](javascript:alert%281%29)", "src=\"\""),
        ] {
            let html = markdown_to_html(markdown);
            assert!(html.contains(safe_attribute), "{markdown}: {html}");
            assert!(!html.contains("javascript:"), "{markdown}: {html}");
            assert!(!html.contains("data:"), "{markdown}: {html}");
            assert!(!html.contains("vbscript:"), "{markdown}: {html}");
            assert!(!html.contains("<script"), "{markdown}: {html}");
        }
    }

    #[test]
    fn markdown_keeps_safe_prose_code_tables_links_images_and_asterism() {
        let markdown = "# Report\n\n`<script>` and **bold**\n\n| A | B |\n|---|---|\n| 1 | 2 |\n\n[site](https://example.com/a?q=1) [mail](mailto:a@example.com) [local](/dashboards/1) ![plot](images/plot.png)\n\n---";
        let html = markdown_to_html(markdown);
        for expected in [
            "<h1>Report</h1>",
            "<code>&lt;script&gt;</code>",
            "<strong>bold</strong>",
            "<table>",
            "href=\"https://example.com/a?q=1\"",
            "href=\"mailto:a@example.com\"",
            "href=\"/dashboards/1\"",
            "src=\"images/plot.png\"",
            "loading=\"lazy\"",
            "font-display",
        ] {
            assert!(html.contains(expected), "missing {expected}: {html}");
        }
    }

    #[test]
    fn markdown_sanitization_keeps_chartml_segment_separate() {
        let content = "<span onclick=\"void(0)\">Intro</span>\n\n```chartml\ntype: bar\ntitle: Sales\n```";
        let segments = parse_segments(content);
        assert_eq!(segments.len(), 2);
        match &segments[0] {
            ContentSegment::Markdown(markdown) => {
                assert!(!markdown_to_html(markdown).contains("onclick"));
            }
            _ => panic!("expected Markdown before chart"),
        }
        match &segments[1] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls, &["type: bar\ntitle: Sales".to_string()]);
            }
            _ => panic!("expected ChartML block"),
        }
    }

    #[test]
    fn test_substitute_params_basic() {
        let sql = "SELECT * FROM users WHERE region = '{{region}}' AND year = {{year}}";
        let mut params = HashMap::new();
        params.insert("region".to_string(), "US".to_string());
        params.insert("year".to_string(), "2024".to_string());
        let result = substitute_params(sql, &params);
        assert_eq!(
            result,
            "SELECT * FROM users WHERE region = 'US' AND year = 2024"
        );
    }

    #[test]
    fn test_substitute_params_empty() {
        let sql = "SELECT 1";
        let params = HashMap::new();
        let result = substitute_params(sql, &params);
        assert_eq!(result, "SELECT 1");
    }

    #[test]
    fn test_chartml_block_indices() {
        let input = "```chartml\nfirst\n```\ntext\n```chartml\nsecond\n```";
        let segments = parse_segments(input);
        match &segments[0] {
            ContentSegment::ChartML { block_index, yamls, .. } => {
                assert_eq!(*block_index, 0);
                assert_eq!(yamls.len(), 1);
            }
            _ => panic!("expected ChartML segment at index 0"),
        }
        match &segments[2] {
            ContentSegment::ChartML { block_index, yamls, .. } => {
                assert_eq!(*block_index, 1);
                assert_eq!(yamls.len(), 1);
            }
            _ => panic!("expected ChartML segment at index 2"),
        }
    }

    #[test]
    fn test_mixed_code_blocks() {
        let input =
            "```sql\nSELECT 1;\n```\n\n```chartml\ntype: chart\n```\n\n```python\nprint(1)\n```";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 3);
        assert!(matches!(
            &segments[0],
            ContentSegment::CodeBlock { language, .. } if language == "sql"
        ));
        match &segments[1] {
            ContentSegment::ChartML { yamls, .. } => {
                assert_eq!(yamls.len(), 1);
                assert!(yamls[0].contains("type: chart"));
            }
            _ => panic!("expected ChartML segment"),
        }
        assert!(matches!(
            &segments[2],
            ContentSegment::CodeBlock { language, .. } if language == "python"
        ));
    }

    // -----------------------------------------------------------------------
    // Streaming markdown cleanup tests
    // -----------------------------------------------------------------------

    #[test]
    fn test_clean_streaming_incomplete_chartml() {
        let input = "Some text\n```chartml\ntype: bar\ndata:";
        let result = clean_streaming_markdown(input);
        assert_eq!(result, "Some text\n");
    }

    #[test]
    fn test_clean_streaming_complete_chartml() {
        let input = "Some text\n```chartml\ntype: bar\n```\nAfter.";
        let result = clean_streaming_markdown(input);
        assert_eq!(result, input);
    }

    #[test]
    fn test_clean_streaming_no_chartml() {
        let input = "Just regular markdown with **bold**.";
        let result = clean_streaming_markdown(input);
        assert_eq!(result, input);
    }

    #[test]
    fn test_clean_streaming_multiple_chartml_last_incomplete() {
        let input =
            "```chartml\nchart1\n```\nMiddle\n```chartml\nchart2_incomplete";
        let result = clean_streaming_markdown(input);
        assert_eq!(result, "```chartml\nchart1\n```\nMiddle\n");
    }

    #[test]
    fn test_clean_streaming_multiple_chartml_all_complete() {
        let input =
            "```chartml\nchart1\n```\nMiddle\n```chartml\nchart2\n```\nEnd";
        let result = clean_streaming_markdown(input);
        assert_eq!(result, input);
    }

    // -----------------------------------------------------------------------
    // ChartML array splitting + colSpan extraction
    // -----------------------------------------------------------------------

    #[test]
    fn test_chartml_array_block_splits_per_chart() {
        let input = "```chartml\n- type: chart\n  version: 1\n  title: A\n- type: chart\n  version: 1\n  title: B\n```";
        let segments = parse_segments(input);
        assert_eq!(segments.len(), 1);
        match &segments[0] {
            ContentSegment::ChartML { yamls, block_index, .. } => {
                assert_eq!(*block_index, 0);
                assert_eq!(yamls.len(), 2);
                assert!(yamls[0].contains("title: A"));
                assert!(yamls[1].contains("title: B"));
                // Each item should contain its own type/version, not be the raw array
                assert!(!yamls[0].trim_start().starts_with('-'));
            }
            _ => panic!("expected ChartML segment"),
        }
    }

    #[test]
    fn test_extract_col_span() {
        let s: serde_json::Value = serde_json::json!({"layout": {"colSpan": 6}});
        assert_eq!(extract_col_span(&s), 6);
        let s2: serde_json::Value = serde_json::json!({"layout": {"col_span": 3}});
        assert_eq!(extract_col_span(&s2), 3);
        let s3: serde_json::Value = serde_json::json!({"layout": {"colSpan": 99}});
        assert_eq!(extract_col_span(&s3), 12); // out of range → default 12
        let s4: serde_json::Value = serde_json::json!({});
        assert_eq!(extract_col_span(&s4), 12);
    }

    // -----------------------------------------------------------------------
    // Substitution end-to-end (whole-spec text replacement)
    // -----------------------------------------------------------------------

    #[test]
    fn test_substitute_params_inside_yaml_query() {
        // Verifies that placeholder substitution still works when applied to
        // the full YAML text — `{{region}}` inside a `query:` value gets
        // replaced exactly the way it did in the bespoke fetch path.
        let yaml = "data:\n  datasource: db\n  query: SELECT * FROM t WHERE r = '{{region}}'\n";
        let mut params = HashMap::new();
        params.insert("region".to_string(), "US".to_string());
        let out = substitute_params(yaml, &params);
        assert!(out.contains("WHERE r = 'US'"));
        assert!(!out.contains("{{region}}"));
    }

    #[test]
    fn test_substitute_params_in_title() {
        let yaml = "title: Sales for {{year}}\n";
        let mut params = HashMap::new();
        params.insert("year".to_string(), "2026".to_string());
        let out = substitute_params(yaml, &params);
        assert_eq!(out, "title: Sales for 2026\n");
    }

    /// Regression guard for KYO-95: two adjacent ```chartml``` fences with
    /// `layout.colSpan: 6` must parse into two separate ChartML segments,
    /// each carrying a single yaml whose colSpan is 6. The renderer flattens
    /// these into the outer 12-column grid, so both end up as
    /// `col-span-12 md:col-span-6` siblings sharing one row instead of
    /// occupying isolated grids.
    #[test]
    fn test_adjacent_chartml_blocks_with_col_span() {
        let input = "\
```chartml
- type: bar
  layout:
    colSpan: 6
  data: a
```

```chartml
- type: line
  layout:
    colSpan: 6
  data: b
```";
        let segments = parse_segments(input);
        let chartml_segments: Vec<_> = segments
            .iter()
            .filter_map(|s| match s {
                ContentSegment::ChartML { yamls, .. } => Some(yamls),
                _ => None,
            })
            .collect();
        assert_eq!(
            chartml_segments.len(),
            2,
            "two adjacent chartml blocks should produce two segments"
        );
        for yamls in &chartml_segments {
            assert_eq!(yamls.len(), 1, "each block contains a single chart");
            let val: serde_json::Value = serde_yaml::from_str(&yamls[0]).unwrap();
            assert_eq!(
                extract_col_span(&val),
                6,
                "each chart's colSpan should parse as 6"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// ChartML 6 document-scoped style/config components
// ---------------------------------------------------------------------------

#[cfg(test)]
mod document_component_tests {
    use super::*;
    use crate::components::dashboard::kyomi_chart::resolve_reserved_chart_height;

    const COMPONENT_DOCUMENT: &str = r##"```chartml
- type: style
  version: 1
  name: compact
  height: 275
  colors: ["#112233", "#445566"]
- type: config
  version: 1
  style: compact
- type: chart
  version: 1
  title: Revenue
  data:
    provider: inline
    rows: []
  visualize:
    type: bar
```"##;

    const CROSS_FENCE_DOCUMENT: &str = "\
```chartml
type: style
version: 1
name: compact
height: 275
```

```chartml
type: config
version: 1
style: compact
```

```chartml
type: chart
version: 1
title: Revenue
style: compact
data:
  provider: inline
  rows: []
visualize:
  type: bar
```";

    #[test]
    fn sequence_components_are_registered_and_not_rendered_as_chart_cards() {
        let document = parse_document(COMPONENT_DOCUMENT);
        assert_eq!(document.components.len(), 2, "style + config components collected");
        let (chart_yaml, array_index) = match &document.segments[0] {
            ContentSegment::ChartML { yamls, chart_indices, .. } => {
                assert_eq!(yamls.len(), 1, "only the chart item renders as a card");
                assert_eq!(chart_indices, &[2], "chart keeps its original sequence index");
                (yamls[0].clone(), chart_indices[0])
            }
            other => panic!("expected ChartML segment, got {other:?}"),
        };
        assert_eq!(array_index, 2);

        let chartml = match configured_chartml("kyomi", false, "", &document.components) {
            Ok(chartml) => chartml,
            Err(error) => panic!("configured_chartml failed: {error}"),
        };
        let spec = match chartml.resolve_chart_from_yaml(&chart_yaml, None) {
            Ok(spec) => spec,
            Err(error) => panic!("document style did not resolve on the chart: {error}"),
        };
        let style = spec.visualize.style.expect("resolved style");
        assert_eq!(style.height, Some(275.0));
        assert_eq!(
            style.colors,
            Some(vec!["#112233".to_string(), "#445566".to_string()])
        );
        assert_eq!(
            resolve_reserved_chart_height(&chartml, &chart_yaml),
            275.0,
            "production split + registration path feeds the reserved-height helper"
        );
    }

    #[test]
    fn components_in_separate_fences_apply_to_later_chart_fences() {
        let document = parse_document(CROSS_FENCE_DOCUMENT);
        assert_eq!(document.components.len(), 2, "style + config across fences");
        let chart_yaml = match &document.segments[0] {
            ContentSegment::ChartML { yamls, chart_indices, .. } => {
                assert_eq!(yamls.len(), 1);
                assert_eq!(chart_indices, &[0], "mapping chart index stays 0");
                yamls[0].clone()
            }
            other => panic!("expected ChartML segment, got {other:?}"),
        };
        assert_eq!(
            document
                .segments
                .iter()
                .filter(|segment| matches!(segment, ContentSegment::ChartML { .. }))
                .count(),
            1,
            "style/config fences render no chart card"
        );

        let chartml = match configured_chartml("kyomi", false, "", &document.components) {
            Ok(chartml) => chartml,
            Err(error) => panic!("configured_chartml failed: {error}"),
        };
        let spec = match chartml.resolve_chart_from_yaml(&chart_yaml, None) {
            Ok(spec) => spec,
            Err(error) => panic!("named chart style did not resolve: {error}"),
        };
        assert_eq!(
            spec.visualize.style.and_then(|style| style.height),
            Some(275.0),
            "chart style: compact resolves through the registered document style"
        );
        assert_eq!(
            resolve_reserved_chart_height(&chartml, &chart_yaml),
            275.0,
            "cross-fence named style reaches reserved height"
        );
        assert_eq!(
            document_component_yamls(CROSS_FENCE_DOCUMENT),
            document.components,
            "editor extraction shares the viewer parser and component order"
        );
    }

    #[test]
    fn invalid_component_stays_visible_instead_of_being_silently_dropped() {
        let document = parse_document(
            r#"```chartml
- type: style
  version: 1
  name: broken
  height: 275
  colors: not-a-list
- type: chart
  version: 1
  title: Revenue
  data:
    provider: inline
    rows: []
  visualize:
    type: bar
```"#,
        );
        assert!(document.components.is_empty(), "invalid style is not registered");
        match &document.segments[0] {
            ContentSegment::ChartML { yamls, chart_indices, .. } => {
                assert_eq!(yamls.len(), 2, "invalid style remains visible as an error item");
                assert_eq!(chart_indices, &[0, 1]);
            }
            other => panic!("expected ChartML segment, got {other:?}"),
        }
    }

    #[test]
    fn component_only_fences_collect_without_chart_cards() {
        let document = parse_document(
            r#"```chartml
type: style
version: 1
name: compact
height: 275
```

```chartml
type: config
version: 1
style: compact
```"#,
        );
        assert_eq!(document.components.len(), 2);
        assert!(
            !document
                .segments
                .iter()
                .any(|segment| matches!(segment, ContentSegment::ChartML { .. })),
            "component-only fences render no chart cards"
        );
    }
}

// ---------------------------------------------------------------------------
// default_chart_height_for_type — guards metric-card layout shift (KYO-118)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod default_height_tests {
    use super::*;

    #[test]
    fn metric_returns_150_not_generic_400() {
        // Regression guard for KYO-118: metric cards were reserving 400px,
        // then the MetricRenderer rendered into 150px, causing layout shift.
        assert_eq!(default_chart_height_for_type(Some("metric")), 150.0);
    }

    #[test]
    fn non_metric_types_return_400() {
        for t in ["bar", "line", "area", "pie", "donut", "scatter", "table"] {
            assert_eq!(default_chart_height_for_type(Some(t)), 400.0, "type: {t}");
        }
    }

    #[test]
    fn unknown_and_missing_types_fall_back_to_generic() {
        assert_eq!(default_chart_height_for_type(None), 400.0);
        assert_eq!(default_chart_height_for_type(Some("not-a-chart")), 400.0);
    }
}

// ---------------------------------------------------------------------------
// split_chartml_block — focused coverage
// ---------------------------------------------------------------------------

#[cfg(test)]
mod split_tests {
    use super::*;

    #[test]
    fn mapping_returns_single_item() {
        let block = "type: bar\ntitle: A\n";
        let out = split_chartml_block(block);
        assert_eq!(out.len(), 1);
        // Mapping is preserved verbatim (split doesn't re-serialize it).
        assert_eq!(out[0], block);
    }

    #[test]
    fn sequence_returns_one_string_per_item() {
        let block = "- type: bar\n  title: A\n- type: line\n  title: B\n- type: pie\n  title: C\n";
        let out = split_chartml_block(block);
        assert_eq!(out.len(), 3);
        // Each item re-serialized as its own mapping (no leading `-`).
        for item in &out {
            assert!(!item.trim_start().starts_with('-'));
        }
        assert!(out[0].contains("title: A"));
        assert!(out[1].contains("title: B"));
        assert!(out[2].contains("title: C"));
    }

    #[test]
    fn malformed_yaml_returns_original() {
        let block = "type: [unclosed";
        let out = split_chartml_block(block);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0], block);
    }

    #[test]
    fn empty_string_returns_original() {
        // Empty string parses as null; fallback returns the original content.
        let out = split_chartml_block("");
        assert_eq!(out, vec!["".to_string()]);
    }
}

// ---------------------------------------------------------------------------
// splice_chartml_item — round-trip and edge cases
// ---------------------------------------------------------------------------

#[cfg(test)]
mod splice_tests {
    use super::*;

    fn parse(yaml: &str) -> serde_json::Value {
        serde_yaml::from_str(yaml).expect("yaml parses")
    }

    #[test]
    fn mapping_index_zero_replaces_whole_block() {
        let block = "type: bar\ntitle: Old\n";
        let new_item = "type: line\ntitle: New\n";
        let out = splice_chartml_item(block, 0, new_item).expect("mapping @ 0");
        // The mapping case returns the new item verbatim.
        assert_eq!(out, new_item);
    }

    #[test]
    fn mapping_nonzero_index_returns_none() {
        let block = "type: bar\ntitle: Old\n";
        let new_item = "type: line\ntitle: New\n";
        assert!(splice_chartml_item(block, 1, new_item).is_none());
    }

    #[test]
    fn sequence_replaces_only_target_index() {
        let block = "- type: bar\n  title: A\n- type: line\n  title: B\n- type: pie\n  title: C\n";
        let new_item = "type: scatter\ntitle: B2\n";
        let out = splice_chartml_item(block, 1, new_item).expect("seq @ 1");

        // Re-parse and assert structurally — don't compare bytes.
        let parsed = parse(&out);
        let arr = parsed.as_array().expect("array");
        assert_eq!(arr.len(), 3);

        assert_eq!(arr[0]["title"].as_str(), Some("A"));
        assert_eq!(arr[0]["type"].as_str(), Some("bar"));

        assert_eq!(arr[1]["title"].as_str(), Some("B2"));
        assert_eq!(arr[1]["type"].as_str(), Some("scatter"));

        assert_eq!(arr[2]["title"].as_str(), Some("C"));
        assert_eq!(arr[2]["type"].as_str(), Some("pie"));
    }

    #[test]
    fn sequence_out_of_range_returns_none() {
        let block = "- type: bar\n  title: A\n- type: line\n  title: B\n- type: pie\n  title: C\n";
        let new_item = "type: scatter\ntitle: X\n";
        assert!(splice_chartml_item(block, 5, new_item).is_none());
    }

    #[test]
    fn malformed_block_returns_none() {
        let block = "type: [unclosed";
        let new_item = "type: bar\n";
        assert!(splice_chartml_item(block, 0, new_item).is_none());
    }

    #[test]
    fn malformed_new_item_in_sequence_returns_none() {
        // Sequence + unparseable new item must fail, not corrupt the block.
        let block = "- type: bar\n- type: line\n";
        let malformed_new = "type: [unclosed";
        assert!(splice_chartml_item(block, 0, malformed_new).is_none());
    }

    #[test]
    fn round_trip_split_then_splice_preserves_structure() {
        // Take a sequence, split it, splice each item back at its own index,
        // and verify every intermediate parses to the same structure as the
        // original. We re-parse rather than compare strings because YAML
        // re-serialization may normalize whitespace and indentation.
        let block = "- type: bar\n  title: A\n  version: 1\n- type: line\n  title: B\n  version: 1\n- type: pie\n  title: C\n  version: 1\n";
        let items = split_chartml_block(block);
        assert_eq!(items.len(), 3);

        let original_parsed = parse(block);

        for (i, item) in items.iter().enumerate() {
            let spliced = splice_chartml_item(block, i, item)
                .unwrap_or_else(|| panic!("splice @ {i}"));
            let spliced_parsed = parse(&spliced);
            assert_eq!(
                spliced_parsed, original_parsed,
                "round-trip at index {i} should parse identically",
            );
        }
    }

    // ── set_col_span tests ───────────────────────────────────────────────────

    #[test]
    fn set_col_span_creates_layout_section_when_absent() {
        let yaml = "type: bar\ntitle: My Chart\n";
        let result = set_col_span(yaml, 6).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["layout"]["colSpan"], 6);
    }

    #[test]
    fn set_col_span_updates_existing_col_span() {
        let yaml = "type: bar\nlayout:\n  colSpan: 12\n";
        let result = set_col_span(yaml, 4).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["layout"]["colSpan"], 4);
    }

    #[test]
    fn set_col_span_preserves_other_layout_fields() {
        let yaml = "type: bar\nlayout:\n  colSpan: 12\n  align: center\n";
        let result = set_col_span(yaml, 6).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["layout"]["colSpan"], 6);
        assert_eq!(v["layout"]["align"], "center");
    }

    #[test]
    fn set_col_span_returns_none_on_invalid_yaml() {
        assert!(set_col_span("type: [unclosed", 6).is_none());
    }

    // ── set_chart_height tests ───────────────────────────────────────────────

    #[test]
    fn set_chart_height_creates_visualize_style_when_absent() {
        let yaml = "type: bar\ntitle: My Chart\n";
        let result = set_chart_height(yaml, 300.0).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["visualize"]["style"]["height"], 300);
    }

    #[test]
    fn set_chart_height_updates_existing_height() {
        let yaml = "type: bar\nvisualize:\n  style:\n    height: 200\n";
        let result = set_chart_height(yaml, 350.0).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["visualize"]["style"]["height"], 350);
    }

    #[test]
    fn set_chart_height_stores_whole_number_as_integer() {
        // Whole-number heights should serialize as integers, not floats.
        let yaml = "type: bar\n";
        let result = set_chart_height(yaml, 400.0).expect("should succeed");
        // The YAML should contain "400" not "400.0"
        assert!(result.contains("400"), "expected integer in output: {result}");
        assert!(!result.contains("400.0"), "unexpected float in output: {result}");
    }

    #[test]
    fn set_chart_height_preserves_other_style_fields() {
        let yaml = "type: bar\nvisualize:\n  style:\n    height: 200\n    color: red\n";
        let result = set_chart_height(yaml, 300.0).expect("should succeed");
        let v: serde_json::Value = serde_yaml::from_str(&result).unwrap();
        assert_eq!(v["visualize"]["style"]["height"], 300);
        assert_eq!(v["visualize"]["style"]["color"], "red");
    }

    #[test]
    fn set_chart_height_returns_none_on_invalid_yaml() {
        assert!(set_chart_height("type: [unclosed", 300.0).is_none());
    }
}

// ---------------------------------------------------------------------------
// apply_spec_overrides — switching chart type across categories (KYO-999)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod type_switch_tests {
    use super::*;

    const BAR_YAML: &str = "type: chart\nversion: 1\ntitle: Revenue\n\
        data:\n  provider: inline\n  rows:\n    - { region: North, revenue: 120, cost: 80 }\n\
        visualize:\n  type: bar\n  columns: region\n  rows:\n    - revenue\n    - cost\n";

    fn viz_of(yaml: &str) -> serde_json::Value {
        let spec: serde_json::Value = serde_yaml::from_str(yaml).expect("yaml parses");
        spec.get("visualize").cloned().expect("visualize present")
    }

    /// A bar chart switched to metric must name the field to show, as the MCP
    /// chart app's switch does; without `value` the metric renderer fails with
    /// "Missing required field: visualize.value".
    #[test]
    fn bar_to_metric_sets_the_value_field_from_the_first_row() {
        let out = apply_spec_overrides(BAR_YAML, Some("metric"), None, None);
        let viz = viz_of(&out);
        assert_eq!(viz["type"], "metric");
        assert_eq!(viz["value"], "revenue");
        assert!(viz.get("rows").is_none() && viz.get("columns").is_none(), "{viz}");
    }

    /// A bar chart switched to table must list its fields as table columns;
    /// the table renderer reads `columns`.
    #[test]
    fn bar_to_table_turns_the_axes_into_table_columns() {
        let out = apply_spec_overrides(BAR_YAML, Some("table"), None, None);
        let viz = viz_of(&out);
        assert_eq!(viz["type"], "table");
        let fields: Vec<&str> = viz["columns"]
            .as_array()
            .expect("columns is a list")
            .iter()
            .map(|c| c["field"].as_str().expect("field"))
            .collect();
        assert_eq!(fields, ["region", "revenue", "cost"]);
        assert!(viz.get("rows").is_none(), "{viz}");
    }

    /// A table switched back to a chart gets an x axis and y rows again.
    #[test]
    fn table_to_bar_turns_the_columns_into_axes() {
        let table_yaml = "type: chart\nversion: 1\ndata:\n  provider: inline\n  rows: []\n\
            visualize:\n  type: table\n  columns:\n    - field: region\n    - field: revenue\n    - field: cost\n";
        let out = apply_spec_overrides(table_yaml, Some("bar"), None, None);
        let viz = viz_of(&out);
        assert_eq!(viz["type"], "bar");
        assert_eq!(viz["columns"], "region");
        assert_eq!(viz["rows"], serde_json::json!(["revenue", "cost"]));
    }

    /// `rows: revenue` (a single field, not a list) is valid ChartML, so the
    /// switch must keep it rather than drop it.
    #[test]
    fn a_single_field_rows_survives_the_switch_to_table_and_metric() {
        let yaml = "type: chart\nversion: 1\ndata:\n  provider: inline\n  rows: []\n\
            visualize:\n  type: bar\n  columns: region\n  rows: revenue\n";
        let table = viz_of(&apply_spec_overrides(yaml, Some("table"), None, None));
        let fields: Vec<&str> = table["columns"]
            .as_array()
            .expect("columns is a list")
            .iter()
            .map(|c| c["field"].as_str().expect("field"))
            .collect();
        assert_eq!(fields, ["region", "revenue"]);
        let metric = viz_of(&apply_spec_overrides(yaml, Some("metric"), None, None));
        assert_eq!(metric["value"], "revenue");
    }

    /// Switching within a category (bar to line) leaves the axes alone.
    #[test]
    fn bar_to_line_keeps_the_axes() {
        let viz = viz_of(&apply_spec_overrides(BAR_YAML, Some("line"), None, None));
        assert_eq!(viz["type"], "line");
        assert_eq!(viz["columns"], "region");
        assert_eq!(viz["rows"], serde_json::json!(["revenue", "cost"]));
    }

    /// A switch is saved to the dashboard source as `apply_spec_overrides`'s
    /// output and the chart then renders from that source with no override, so
    /// the saved spec has to render as the new type on its own (and switching
    /// to the type it already has changes nothing).
    #[test]
    fn the_saved_spec_of_a_switch_renders_as_the_new_type_on_its_own() {
        for new_type in ["metric", "table"] {
            let saved = apply_spec_overrides(BAR_YAML, Some(new_type), None, None);
            let reloaded = apply_spec_overrides(&saved, None, None, None);
            assert_eq!(viz_of(&reloaded), viz_of(&saved), "{new_type}");
            let again = apply_spec_overrides(&saved, Some(new_type), None, None);
            assert_eq!(viz_of(&again), viz_of(&saved), "{new_type}");
        }
        let saved = apply_spec_overrides(BAR_YAML, Some("metric"), None, None);
        assert_eq!(viz_of(&saved)["value"], "revenue");
    }

    const AUTHORED_YAML: &str = "type: chart\nversion: 1\ntitle: Revenue\n\
        data:\n  provider: inline\n  rows:\n  - region: North\n    revenue: 120\n    cost: 80\n\
        visualize:\n  type: bar\n  columns: region\n  rows:\n  - revenue\n  - cost\n";

    fn outside_visualize(yaml: &str) -> Vec<&str> {
        yaml.lines()
            .take_while(|line| !line.starts_with("visualize:"))
            .collect()
    }

    /// Saving a type switch rewrites only the `visualize` block: the author's
    /// key order  (`type`, `version`, `title`, `data`, and a data row's own key
    /// order) is exactly as written, for a switch within a category and across.
    #[test]
    fn a_saved_switch_leaves_everything_outside_visualize_as_written() {
        for new_type in ["line", "metric", "table"] {
            let saved = switch_chart_item_type(AUTHORED_YAML, new_type).expect("switches");
            assert_eq!(
                outside_visualize(&saved),
                outside_visualize(AUTHORED_YAML),
                "{new_type}: {saved}"
            );
            assert_eq!(viz_of(&saved)["type"], new_type);
        }
    }

    /// The saved item carries what the new type needs, the same as the view.
    #[test]
    fn a_saved_switch_converts_visualize_like_the_view() {
        let metric = switch_chart_item_type(AUTHORED_YAML, "metric").expect("switches");
        assert_eq!(viz_of(&metric)["value"], "revenue");
        let table = switch_chart_item_type(AUTHORED_YAML, "table").expect("switches");
        assert_eq!(
            viz_of(&table),
            viz_of(&apply_spec_overrides(AUTHORED_YAML, Some("table"), None, None))
        );
    }

    /// A `visualize` key that is not text is refused, never dropped from the save.
    #[test]
    fn an_item_whose_visualize_has_a_non_text_key_is_not_switched() {
        assert!(switch_chart_item_type("type: chart\nvisualize:\n  type: bar\n  1: x\n", "line").is_none());
    }

    #[test]
    fn an_item_without_visualize_is_not_switched() {
        assert!(switch_chart_item_type("type: chart\ntitle: x\n", "line").is_none());
    }

    const TWO_CHARTS: &str = "- type: chart\n  version: 1\n  title: First\n  data:\n    provider: inline\n    rows:\n    - region: North\n      revenue: 120\n      cost: 80\n  visualize:\n    type: bar\n    columns: region\n    rows:\n    - revenue\n- type: chart\n  version: 1\n  title: Second\n  data:\n    provider: inline\n    rows:\n    - region: South\n      revenue: 90\n      cost: 60\n  visualize:\n    type: bar\n    columns: region\n    rows:\n    - revenue\n";

    /// A chart that is one item of a list block: switching its type through the
    /// split, the item switch and the splice, as the editor does, changes only
    /// that item's `visualize` and keeps every other line in the block as is.
    #[test]
    fn switching_one_chart_of_a_block_list_changes_only_its_visualize() {
        let items = split_chartml_block(TWO_CHARTS);
        assert_eq!(items.len(), 2);
        let switched = switch_chart_item_type(&items[1], "line").expect("switches");
        let block = splice_chartml_item(TWO_CHARTS, 1, &switched).expect("splices");
        // Everything before the switched chart's `visualize` (the whole first
        // chart and the second chart's own keys and data) is as written.
        let head = |text: &str| {
            let cut = text.rfind("  visualize:").expect("second chart has visualize");
            text[..cut].to_string()
        };
        assert_eq!(head(&block), head(TWO_CHARTS), "{block}");
        assert!(block.contains("type: line"), "{block}");
    }

    /// A resize save sets one field and leaves every other line of the chart
    /// item as written, key order included (the item is edited as a
    /// `serde_yaml::Value`, whose mappings keep their order).
    #[test]
    fn a_resize_save_changes_only_the_resized_field() {
        let with_layout = format!("{AUTHORED_YAML}layout:\n  colSpan: 6\n");
        let col_span = set_col_span(&with_layout, 12).expect("sets colSpan");
        assert_eq!(col_span, with_layout.replace("colSpan: 6", "colSpan: 12"));

        let height = set_chart_height(AUTHORED_YAML, 320.0).expect("sets height");
        assert_eq!(height, format!("{AUTHORED_YAML}  style:\n    height: 320\n"));
    }

    /// The lines of the `visualize` block of an item written like `AUTHORED_YAML`.
    fn visualize_lines(yaml: &str) -> Vec<&str> {
        yaml.lines()
            .skip_while(|line| !line.starts_with("visualize:"))
            .collect()
    }

    /// Within a category only the type value changes: the `visualize` block
    /// keeps its keys in the order written (`type`, then `columns`, `rows`).
    #[test]
    fn bar_to_line_changes_only_the_type_line_of_visualize() {
        let saved = switch_chart_item_type(AUTHORED_YAML, "line").expect("switches");
        let expected: Vec<String> = visualize_lines(AUTHORED_YAML)
            .iter()
            .map(|line| line.replace("type: bar", "type: line"))
            .collect();
        assert_eq!(visualize_lines(&saved), expected, "{saved}");
    }

    /// Across categories the keys that survive stay in their written order and
    /// the key the conversion adds (`value`) comes after them.
    #[test]
    fn bar_to_metric_keeps_the_surviving_keys_in_order() {
        let saved = switch_chart_item_type(AUTHORED_YAML, "metric").expect("switches");
        assert_eq!(visualize_lines(&saved), ["visualize:", "  type: metric", "  value: revenue"], "{saved}");
        let keyed = "type: chart\nvisualize:\n  type: bar\n  title: Keep me\n  columns: region\n  rows:\n  - revenue\n";
        let saved = switch_chart_item_type(keyed, "metric").expect("switches");
        assert_eq!(
            visualize_lines(&saved),
            ["visualize:", "  type: metric", "  title: Keep me", "  value: revenue"],
            "{saved}"
        );
    }

    /// A bar chart authored with each setting some other type drops.
    const BAR_WITH_EVERY_SETTING: &str = "type: chart\nversion: 1\ntitle: Revenue\n\
        data:\n  provider: inline\n  rows:\n  - region: North\n    revenue: 120\n    cost: 80\n\
        visualize:\n  type: bar\n  columns: region\n  orientation: horizontal\n  mode: stacked\n\
        \x20 rows:\n  - field: revenue\n    mark: line\n    label: Revenue\n  - cost\n";

    /// What `kyomi_chart_theme::switch_visualize_type` gives for the fixture.
    fn shared_switch(new_type: &str) -> serde_json::Value {
        let mut viz = match viz_of(BAR_WITH_EVERY_SETTING) {
            serde_json::Value::Object(map) => map,
            other => panic!("visualize is not a map: {other}"),
        };
        kyomi_chart_theme::switch_visualize_type(&mut viz, "bar", new_type);
        serde_json::Value::Object(viz)
    }

    /// A dashboard's switch is the shared cleanup: the view (`apply_spec_overrides`)
    /// and the saved item (`switch_chart_item_type`) both give the visualize block
    /// `switch_visualize_type` gives, orientation, mode and row marks included.
    #[test]
    fn a_dashboard_switch_is_the_shared_cleanup() {
        for new_type in ["line", "area", "table", "metric"] {
            let expected = shared_switch(new_type);
            let view = apply_spec_overrides(BAR_WITH_EVERY_SETTING, Some(new_type), None, None);
            assert_eq!(viz_of(&view), expected, "view, bar -> {new_type}");
            let saved = switch_chart_item_type(BAR_WITH_EVERY_SETTING, new_type).expect("switches");
            assert_eq!(viz_of(&saved), expected, "saved, bar -> {new_type}");
        }
    }

    /// The save keeps the author's key order: the surviving keys of `visualize`
    /// stay where they were written, and the cleanup only removes keys.
    #[test]
    fn a_saved_switch_through_the_shared_cleanup_keeps_the_key_order() {
        let saved = switch_chart_item_type(BAR_WITH_EVERY_SETTING, "line").expect("switches");
        assert_eq!(
            visualize_lines(&saved),
            [
                "visualize:",
                "  type: line",
                "  columns: region",
                "  rows:",
                "  - field: revenue",
                "    label: Revenue",
                "  - cost",
            ],
            "{saved}"
        );
    }

    /// An orientation chosen on the header bar does not outlive a switch to a
    /// type without orientations.
    #[test]
    fn a_type_override_wins_over_an_orientation_override_the_new_type_cannot_have() {
        let out = apply_spec_overrides(BAR_YAML, Some("line"), Some(Some("horizontal")), Some(Some("stacked")));
        let viz = viz_of(&out);
        assert!(viz.get("orientation").is_none(), "{viz}");
        assert!(viz.get("mode").is_none(), "{viz}");
        let out = apply_spec_overrides(BAR_YAML, None, Some(Some("horizontal")), None);
        assert_eq!(viz_of(&out)["orientation"], "horizontal");
    }
}
