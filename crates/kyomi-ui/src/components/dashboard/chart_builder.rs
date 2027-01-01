// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chart Builder Modal — Leptos port of
//! `apps/frontend/src/components/ChartBuilderModal.jsx`.
//!
//! Two-screen flow:
//! 1. **SQL Editor** — datasource selection, SQL query, catalog sidebar
//! 2. **Chart Config** — split pane: left editing panel (Visual / AI / YAML sub-tabs),
//!    right live preview
//!
//! ## State model — single source of truth
//!
//! The three config sub-tabs (Visual / AI / YAML) all share a single source of
//! truth: the parsed YAML AST (`serde_yaml::Value`) held in `ast`. Every tab
//! reads from and writes to this AST. The `yaml_text` signal is just a buffer
//! for the YAML editor — when a Visual-tab control mutates the AST, the handler
//! also synchronously writes the freshly-serialized YAML into `yaml_text`.
//! There is intentionally NO effect that reacts to AST changes and re-syncs
//! `yaml_text`, because that would clobber in-progress typing in the YAML tab.
//!
//! Parse errors while typing in the YAML tab surface in `yaml_parse_error`
//! without disturbing the AST or the text buffer — the Visual tab keeps
//! showing the last-known-good AST.
//!
//! React reference: `ChartBuilderModal.jsx`, `ChartVisualEditor.jsx`,
//! `ChartMLConfigEditor.jsx`, `ChartBuilderCopilotSidebar.jsx`.

use std::sync::Arc;

use kyomi_chart_theme::{kyomi_palette, kyomi_theme, mcp_source_info};
use leptos::prelude::*;
use phosphor_leptos::{Icon, IconWeight};
use serde_yaml::{Mapping, Value};
use crate::components::chat::CopilotChat;
use crate::components::input::INPUT_CLASS;
use crate::components::modal::{Modal, ModalSize};
use crate::components::select::Select;
use crate::components::{Button, ButtonSize, ButtonVariant, RightPanel, SearchInput, Skeleton};
use crate::components::Spinner;
use crate::pages::sql_editor::catalog_tree::CatalogTree;
use crate::pages::sql_editor::results_table::ResultsTable;
use crate::pages::sql_editor::types::QueryResult;
use crate::pages::sql_editor::SqlCodeEditor;
use crate::server_fns::datasources::list_datasources;

use crate::chartml_mcp_provider::{McpFailureTile, McpFailures};
use crate::chartml_provider::{configured_chartml, signed_in_cache_namespace, signed_in_write_fence};
use super::markdown_renderer::switch_visualize_type_in_place;
use super::mcp_preview::{McpPreview, run_mcp_preview};
use crate::components::toast::toast_error;
use super::shared::{BTN_BASE, BTN_DEFAULT, BTN_SIZE};
use kyomi_ui_components::dashboard::chart_header_bar::CHART_TYPES;

/// Label classes — matches the design system (uppercase tracking-wide like React).
const LABEL_CLASS: &str =
    "text-xs font-medium text-muted-foreground uppercase tracking-wide";

/// Seed YAML for a new (blank) chart.
///
/// The renderer's `extract_query` reads `data.query` (or `data.url`); it does
/// NOT read `data.sql`. Seeding with `query:` ensures new single-chart
/// dashboards actually render once data is supplied.
const NEW_CHART_SEED: &str = r#"type: chart
version: 1
title: "New Chart"
data:
  datasource: ""
  query: ""
visualize:
  type: bar
"#;

// ─── Series entry (Visual tab view model) ───────────────────────────────────

/// A single Y-axis series entry — used only as a view model for the Visual
/// tab's series list so `<For>` gets stable keys. The canonical form lives in
/// the AST under `visualize.rows`.
#[derive(Clone, Debug)]
struct SeriesEntry {
    /// Unique ID for stable keying in `<For>` loops.
    id: u32,
    y_field: String,
    label: String,
}

// ─── AST helpers: mapping / key manipulation ────────────────────────────────

/// Ensure `ast` is a mapping, replacing non-mapping values with an empty one.
pub(crate) fn ensure_root_mapping(ast: &mut Value) {
    if !ast.is_mapping() {
        *ast = Value::Mapping(Mapping::new());
    }
}

/// Ensure `parent[key]` exists and is a mapping, creating or **replacing** it if not.
///
/// Destructive: if `parent[key]` currently holds a scalar or sequence, it is
/// silently replaced with an empty mapping rather than asserting. This is
/// intentional — the chart builder edits an always-valid "in-progress" AST,
/// and a single Visual-tab edit should never fail just because the previous
/// YAML was malformed at this key. Callers relying on preserving a
/// non-mapping value should check the shape themselves first.
pub(crate) fn ensure_nested_mapping(parent: &mut Value, key: &str) {
    ensure_root_mapping(parent);
    let map = parent.as_mapping_mut().expect("ensured above");
    let k = Value::String(key.to_string());
    match map.get(&k) {
        Some(v) if v.is_mapping() => {}
        _ => {
            map.insert(k, Value::Mapping(Mapping::new()));
        }
    }
}

/// Remove `parent[key]` if `parent` is a mapping.
fn remove_key(parent: &mut Value, key: &str) {
    if let Some(map) = parent.as_mapping_mut() {
        map.remove(Value::String(key.to_string()));
    }
}

/// Get a nested string value by path (e.g. `["visualize", "type"]`).
fn get_string_at(ast: &Value, path: &[&str]) -> Option<String> {
    let mut cur = ast;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_str().map(String::from)
}

// ─── AST: document extraction (strip sequence wrapper) ──────────────────────

/// Extract the chart document from a top-level YAML `Value`.
///
/// On-disk chart specs are a single-element sequence (`- type: chart\n ...`),
/// but the AST we operate on internally is the bare chart mapping. This helper
/// unwraps the sequence if present, preferring the first element whose
/// `type: chart`.
fn extract_chart_doc(val: Value) -> Value {
    match val {
        Value::Sequence(mut seq) => {
            // Prefer an explicit `type: chart` entry, else fall back to first.
            let idx = seq
                .iter()
                .position(|d| d.get("type").and_then(|t| t.as_str()) == Some("chart"));
            match idx {
                Some(i) => seq.swap_remove(i),
                None => seq.into_iter().next().unwrap_or_else(|| Value::Mapping(Mapping::new())),
            }
        }
        other => other,
    }
}

/// Wrap the chart document back into a single-element sequence for saving.
fn wrap_as_sequence(doc: &Value) -> Value {
    // Ensure the top-level `type: chart` tag is present — it's required for the
    // renderer to identify the block.
    let mut doc = doc.clone();
    if doc.get("type").and_then(|v| v.as_str()) != Some("chart") {
        ensure_root_mapping(&mut doc);
        if let Some(map) = doc.as_mapping_mut() {
            map.insert(
                Value::String("type".to_string()),
                Value::String("chart".to_string()),
            );
        }
    }
    Value::Sequence(vec![doc])
}

/// Parse an incoming YAML string into the chart-document AST. Returns `None`
/// on parse error so the caller can display an inline error without disturbing
/// the current AST.
fn parse_chart_yaml(text: &str) -> Result<Value, serde_yaml::Error> {
    serde_yaml::from_str::<Value>(text).map(extract_chart_doc)
}

/// Serialize the current AST for display in the YAML editor / preview.
pub(super) fn serialize_ast(ast: &Value) -> String {
    serde_yaml::to_string(&wrap_as_sequence(ast)).unwrap_or_default()
}

/// Produce the initial AST: either from existing YAML, or from the new-chart seed.
fn initial_ast(existing: Option<&str>) -> Value {
    match existing {
        Some(y) if !y.trim().is_empty() => match serde_yaml::from_str::<Value>(y) {
            Ok(v) => extract_chart_doc(v),
            Err(_) => seed_ast(),
        },
        _ => seed_ast(),
    }
}

/// Fresh AST for a new chart. Uses `data.query` (not `sql`) so the renderer
/// picks it up.
fn seed_ast() -> Value {
    serde_yaml::from_str::<Value>(NEW_CHART_SEED)
        .unwrap_or_else(|_| Value::Mapping(Mapping::new()))
}

// ─── AST field accessors — Visual tab controls ──────────────────────────────

/// Get the chart title. The canonical location is the top-level `title` field;
/// `visualize.style.title` is accepted as a legacy fallback for older saves.
fn ast_get_title(ast: &Value) -> String {
    get_string_at(ast, &["title"])
        .or_else(|| get_string_at(ast, &["visualize", "style", "title"]))
        .unwrap_or_default()
}

/// Set (or clear) the chart title, writing to the top-level `title` field.
/// Cleans up any legacy `visualize.style.title` so we don't have two copies.
fn ast_set_title(ast: &mut Value, val: &str) {
    ensure_root_mapping(ast);

    // Clean up legacy visualize.style.title so we don't have two copies.
    if let Some(vis) = ast.get_mut("visualize")
        && let Some(style) = vis.get_mut("style")
    {
        remove_key(style, "title");
        if style.as_mapping().is_some_and(|m| m.is_empty()) {
            remove_key(vis, "style");
        }
    }

    if val.is_empty() {
        remove_key(ast, "title");
        return;
    }

    if let Some(map) = ast.as_mapping_mut() {
        map.insert(
            Value::String("title".to_string()),
            Value::String(val.to_string()),
        );
    }
}

/// Whether the chart reads from an MCP connection, in its one source or in any
/// of its named ones. Such a chart has no database or SQL to pick: its data
/// block is edited as ChartML, and its preview runs on the Refresh button.
fn ast_uses_mcp(ast: &Value) -> bool {
    serde_json::to_value(ast).is_ok_and(|spec| !mcp_source_info(&spec).is_empty())
}

/// Whether saving `ast` would change nothing of an MCP chart opened from
/// `existing`. The builder then leaves the chart's text as it was written.
fn is_untouched_mcp_chart(ast: &Value, existing: Option<&str>) -> bool {
    // Compared as text, so that reordering keys counts as a change.
    existing.is_some()
        && ast_uses_mcp(ast)
        && serialize_ast(ast) == serialize_ast(&initial_ast(existing))
}

fn ast_get_datasource(ast: &Value) -> String {
    get_string_at(ast, &["data", "datasource"]).unwrap_or_default()
}

fn ast_set_datasource(ast: &mut Value, val: &str) {
    ensure_root_mapping(ast);
    if val.is_empty() {
        if let Some(data) = ast.get_mut("data") {
            remove_key(data, "datasource");
        }
        return;
    }
    ensure_nested_mapping(ast, "data");
    let data = ast.get_mut("data").expect("ensured");
    if let Some(map) = data.as_mapping_mut() {
        map.insert(
            Value::String("datasource".to_string()),
            Value::String(val.to_string()),
        );
    }
}

/// Get the SQL query — accepts legacy `sql` as a fallback for older saves.
fn ast_get_query(ast: &Value) -> String {
    get_string_at(ast, &["data", "query"])
        .or_else(|| get_string_at(ast, &["data", "sql"]))
        .unwrap_or_default()
}

/// Set (or clear) the SQL query. Always writes to `data.query` — the renderer
/// only reads `query`/`url`. Also migrates away from any legacy `data.sql`.
fn ast_set_query(ast: &mut Value, val: &str) {
    ensure_root_mapping(ast);
    if val.is_empty() {
        if let Some(data) = ast.get_mut("data") {
            remove_key(data, "query");
            remove_key(data, "sql");
        }
        return;
    }
    ensure_nested_mapping(ast, "data");
    let data = ast.get_mut("data").expect("ensured");
    // Clear legacy `sql` so the saved YAML is canonical.
    remove_key(data, "sql");
    if let Some(map) = data.as_mapping_mut() {
        map.insert(
            Value::String("query".to_string()),
            Value::String(val.to_string()),
        );
    }
}

fn ast_get_chart_type(ast: &Value) -> String {
    get_string_at(ast, &["visualize", "type"]).unwrap_or_else(|| "bar".to_string())
}

/// Switch the chart type through the one cleanup every type switch uses (see
/// `switch_visualize_type_in_place`), so the builder gives the same `visualize`
/// block as the MCP chart app and a dashboard, with the author's key order kept.
///
/// Returns `false` (the AST untouched) when `visualize` cannot be switched, i.e. it
/// has a key that is not text.
pub(crate) fn ast_set_chart_type(ast: &mut Value, val: &str) -> bool {
    ensure_root_mapping(ast);
    ensure_nested_mapping(ast, "visualize");
    let vis = ast.get_mut("visualize").expect("ensured");
    switch_visualize_type_in_place(vis, val).is_some()
}

fn ast_get_x_field(ast: &Value) -> String {
    get_string_at(ast, &["visualize", "columns"]).unwrap_or_default()
}

fn ast_set_x_field(ast: &mut Value, val: &str) {
    ensure_root_mapping(ast);
    if val.is_empty() {
        if let Some(vis) = ast.get_mut("visualize") {
            remove_key(vis, "columns");
        }
        return;
    }
    ensure_nested_mapping(ast, "visualize");
    let vis = ast.get_mut("visualize").expect("ensured");
    if let Some(map) = vis.as_mapping_mut() {
        map.insert(
            Value::String("columns".to_string()),
            Value::String(val.to_string()),
        );
    }
}

fn ast_get_orientation(ast: &Value) -> Option<String> {
    get_string_at(ast, &["visualize", "orientation"])
}

fn ast_set_orientation(ast: &mut Value, val: Option<&str>) {
    ensure_root_mapping(ast);
    match val {
        None => {
            if let Some(vis) = ast.get_mut("visualize") {
                remove_key(vis, "orientation");
            }
        }
        Some(v) => {
            ensure_nested_mapping(ast, "visualize");
            let vis = ast.get_mut("visualize").expect("ensured");
            if let Some(map) = vis.as_mapping_mut() {
                map.insert(
                    Value::String("orientation".to_string()),
                    Value::String(v.to_string()),
                );
            }
        }
    }
}

fn ast_get_mode(ast: &Value) -> Option<String> {
    get_string_at(ast, &["visualize", "mode"])
}

fn ast_set_mode(ast: &mut Value, val: Option<&str>) {
    ensure_root_mapping(ast);
    match val {
        None => {
            if let Some(vis) = ast.get_mut("visualize") {
                remove_key(vis, "mode");
            }
        }
        Some(v) => {
            ensure_nested_mapping(ast, "visualize");
            let vis = ast.get_mut("visualize").expect("ensured");
            if let Some(map) = vis.as_mapping_mut() {
                map.insert(
                    Value::String("mode".to_string()),
                    Value::String(v.to_string()),
                );
            }
        }
    }
}

// ─── Series (visualize.rows) ────────────────────────────────────────────────

/// Derive the Visual-tab series view model from the AST's `visualize.rows`.
///
/// `rows` may be:
/// - absent (→ empty list)
/// - a bare string (single series by field name)
/// - a single `{field, label}` mapping
/// - a sequence of strings or `{field, label}` mappings
///
/// Unknown entry shapes are rendered as an empty-field entry so the list still
/// round-trips in length; we don't silently drop entries.
fn ast_get_series(ast: &Value) -> Vec<SeriesEntry> {
    let Some(rows_val) = ast.get("visualize").and_then(|v| v.get("rows")) else {
        return Vec::new();
    };
    match rows_val {
        Value::String(s) => vec![SeriesEntry {
            id: 0,
            y_field: s.clone(),
            label: String::new(),
        }],
        Value::Mapping(m) => {
            let field = m
                .get(Value::String("field".to_string()))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let label = m
                .get(Value::String("label".to_string()))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            vec![SeriesEntry { id: 0, y_field: field, label }]
        }
        Value::Sequence(seq) => seq
            .iter()
            .enumerate()
            .map(|(i, entry)| match entry {
                Value::String(s) => SeriesEntry {
                    id: i as u32,
                    y_field: s.clone(),
                    label: String::new(),
                },
                _ => SeriesEntry {
                    id: i as u32,
                    y_field: entry
                        .get("field")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    label: entry
                        .get("label")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string(),
                },
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Derive the Visual-tab series view-state from the AST.
///
/// If the AST has no series entries, returns a single blank row so the user
/// always has something to type into. The returned list is the authoritative
/// editable state for the Visual tab's series list — see the `visual_series`
/// signal in `ChartBuilderModal`.
fn visual_series_from_ast(ast: &Value) -> Vec<SeriesEntry> {
    let series = ast_get_series(ast);
    if series.is_empty() {
        vec![SeriesEntry {
            id: 0,
            y_field: String::new(),
            label: String::new(),
        }]
    } else {
        series
    }
}

/// Next `SeriesEntry.id` to hand out, given an existing list. Used to keep
/// `<For>` keys stable across adds/removes.
fn next_id_after(entries: &[SeriesEntry]) -> u32 {
    entries.iter().map(|s| s.id).max().map(|m| m + 1).unwrap_or(1)
}

/// Write the series list back to `visualize.rows`, preserving the compact-form
/// conventions used on-disk: a single bare-field entry collapses to a string.
fn ast_set_series(ast: &mut Value, series: &[SeriesEntry]) {
    let non_empty: Vec<&SeriesEntry> = series.iter().filter(|s| !s.y_field.is_empty()).collect();

    ensure_root_mapping(ast);

    if non_empty.is_empty() {
        if let Some(vis) = ast.get_mut("visualize") {
            remove_key(vis, "rows");
        }
        return;
    }

    ensure_nested_mapping(ast, "visualize");
    let vis = ast.get_mut("visualize").expect("ensured");
    let vis_map = vis.as_mapping_mut().expect("ensured");

    // Single entry, no label → store as bare string for parity with React.
    if non_empty.len() == 1 && non_empty[0].label.is_empty() {
        vis_map.insert(
            Value::String("rows".to_string()),
            Value::String(non_empty[0].y_field.clone()),
        );
        return;
    }

    let rows: Vec<Value> = non_empty
        .iter()
        .map(|s| {
            if s.label.is_empty() {
                Value::String(s.y_field.clone())
            } else {
                let mut map = Mapping::new();
                map.insert(
                    Value::String("field".to_string()),
                    Value::String(s.y_field.clone()),
                );
                map.insert(
                    Value::String("label".to_string()),
                    Value::String(s.label.clone()),
                );
                Value::Mapping(map)
            }
        })
        .collect();

    vis_map.insert(Value::String("rows".to_string()), Value::Sequence(rows));
}

// ─── Keyboard shortcut: ⌘K opens the catalog sidebar ────────────────────────

/// Sets up a document-level `keydown` listener for Cmd/Ctrl+K that toggles the
/// modal's own catalog sidebar (`catalog_open`).
///
/// `SqlCodeEditor` (`pages/sql_editor/code_editor.rs:485`) always shows the
/// "press ⌘K to browse the catalog" placeholder, but only the SQL editor
/// *page* installs a shortcut that makes it do anything
/// (`pages/sql_editor/mod.rs:390-400`) — inside this modal the shortcut
/// previously did nothing (KYO-725). Mirrors that page handler's shape:
/// document-level listener, `Closure` kept alive via `SendWrapper` and
/// removed in `on_cleanup` rather than leaked with `.forget()` — same
/// established pattern as `code_editor.rs`'s `use_run_shortcut`.
///
/// **Registered in the CAPTURE phase, not bubble — this is load-bearing.**
/// `ChartBuilderModal` is reachable from two places: `results_container.rs:429`
/// mounts it as an overlay directly inside `SqlEditorPage`, and that page
/// installs its own unconditional bubble-phase `document` ⌘K listener
/// (`pages/sql_editor/mod.rs:393-400`) that toggles `state.active_right_tab`
/// with no guard for an overlay being open. Two bubble-phase listeners on the
/// same `document` target both fire for one keypress — the page's handler
/// would silently flip its own sidebar tab underneath the modal every time
/// this one opens the catalog. Capture-phase listeners on a target run before
/// bubble-phase ones regardless of registration order, so this handler runs
/// first and calls `stop_propagation()` once it decides to act, which keeps
/// the page's listener from ever seeing the event. Only the keys this handler
/// actually handles are stopped — everything else passes through untouched.
/// Same nesting trap as the `EditorHandle` context collision fixed in #509.
///
/// `open` is checked at keydown time (not read reactively) so a modal that
/// stays mounted-but-closed doesn't steal ⌘K from the SQL editor page it can
/// be rendered alongside.
#[cfg(target_arch = "wasm32")]
fn use_catalog_shortcut(
    open: Signal<bool>,
    catalog_open: ReadSignal<bool>,
    set_catalog_open: WriteSignal<bool>,
) {
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::JsCast;

    Effect::new(move |_| {
        let Some(window) = web_sys::window() else { return };
        let Some(document) = window.document() else { return };

        let closure = Closure::wrap(Box::new(move |ev: web_sys::KeyboardEvent| {
            if !open.get_untracked() {
                return;
            }
            let is_meta = ev.meta_key() || ev.ctrl_key();
            if is_meta && ev.key().eq_ignore_ascii_case("k") {
                // Stop the page's own bubble-phase ⌘K listener
                // (pages/sql_editor/mod.rs:393-400) from also firing for this
                // keypress — see the capture-phase note on this fn's doc
                // comment. Only stopped for the key this handler actually
                // handles; every other keydown passes through untouched.
                ev.prevent_default();
                ev.stop_propagation();
                let is_open = catalog_open.try_get_untracked().unwrap_or(false);
                set_catalog_open.try_set(!is_open);
            }
        }) as Box<dyn FnMut(web_sys::KeyboardEvent)>);

        // `use_capture = true` — see the capture-phase note on this fn's doc
        // comment. The matching `remove_event_listener_with_callback_and_bool`
        // below must pass the same `true`; a bubble-phase removal call would
        // silently fail to remove a capture-phase listener, leaking it across
        // every modal open/close cycle.
        let _ = document.add_event_listener_with_callback_and_bool(
            "keydown",
            closure.as_ref().unchecked_ref(),
            true,
        );

        // Move the Closure into the cleanup callback so it stays alive as long as
        // the listener exists, and is properly dropped when the component unmounts
        // (instead of closure.forget(), which permanently leaks memory).
        // SendWrapper is required because Closure is !Send but on_cleanup needs Send+Sync.
        let document_clone = document.clone();
        let closure_ref = closure.as_ref().unchecked_ref::<js_sys::Function>().clone();
        let closure_wrapper = send_wrapper::SendWrapper::new(closure);
        on_cleanup(move || {
            let _ = document_clone.remove_event_listener_with_callback_and_bool(
                "keydown",
                &closure_ref,
                true,
            );
            drop(closure_wrapper);
        });
    });
}

// ─── Component ──────────────────────────────────────────────────────────────

/// Chart Builder Modal — create or edit a ChartML chart.
///
/// React reference: `apps/frontend/src/components/ChartBuilderModal.jsx`
///
/// Features:
/// - SQL Editor tab with datasource selector, catalog sidebar, query execution
/// - Chart Config tab with 50/50 split pane:
///   - Left: Visual / AI / YAML sub-tabs
///   - Right: live chart preview
/// - Chart type modifier chips (Horizontal, Grouped, Normalized)
#[component]
pub fn ChartBuilderModal(
    /// Whether the modal is open.
    #[prop(into)]
    open: Signal<bool>,
    /// Existing chart YAML to edit (None for new chart).
    #[prop(optional)]
    existing_yaml: Option<String>,
    /// Workspace UUID — used to construct a `KyomiDatasourceProvider` registered
    /// on the preview chartml so charts with `data: { datasource, query }` render
    /// in the visual editor. The modal mounts outside the dashboard's own
    /// DashboardChartProviders, so the provider must be supplied here.
    #[prop(into, optional)]
    workspace_id: String,
    /// Document-scoped ChartML components (`type: style`, `config`) from the
    /// dashboard being edited, registered on preview ChartML instances so a
    /// chart's named `style:` resolves in the builder.
    #[prop(into)]
    chartml_components: Vec<String>,
    /// Callback to close the modal.
    on_close: Callback<()>,
    /// Callback with the generated/updated ChartML YAML.
    on_insert: Callback<String>,
) -> impl IntoView {
    let is_edit_mode = existing_yaml.is_some();
    let existing_yaml_stored = StoredValue::new(existing_yaml.clone());

    let theme_state = crate::components::theme::use_theme();
    let is_dark = theme_state
        .map(|s| s.effective.get_untracked() == "dark")
        .unwrap_or(false);

    // ── Canonical state: the chart-document AST ─────────────────────────
    // All three sub-tabs read from and write to this signal. There is NO
    // effect that syncs AST → yaml_text; instead, every AST-mutating handler
    // in the Visual/AI tabs also writes the serialized AST into yaml_text
    // synchronously.
    let initial_ast_val = initial_ast(existing_yaml.as_deref());

    let ast = RwSignal::new(initial_ast_val.clone());

    // ── Text buffer for the YAML editor ─────────────────────────────────
    // Tracks what the user is typing; never clobbered by an AST write.
    let initial_yaml_text = existing_yaml
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| serialize_ast(&initial_ast_val));
    let yaml_text = RwSignal::new(initial_yaml_text);

    // ── Text buffer for the SQL editor ──────────────────────────────────
    // Tracks what the user is typing; never clobbered by an AST write.
    // `SqlCodeEditor` two-way binds this, so it must be owned, not derived
    // from the AST — a derived value is replaced underneath the cursor on
    // every keystroke (KYO-725).
    let sql_text = RwSignal::new(ast_get_query(&initial_ast_val));

    // Inline parse error for the YAML editor; None = clean.
    let yaml_parse_error = RwSignal::new(None::<String>);

    // ── Visual-tab series view-state ────────────────────────────────────
    // The AST is the serialization authority — `ast_set_series` drops empty
    // entries so the saved YAML stays clean — but the Visual tab needs to
    // keep blank rows around while the user is typing (otherwise
    // "+ Add Series" would do nothing visible on a chart that already has
    // a series). `visual_series` is the editable list the Visual tab's
    // `<For>` iterates; non-empty entries are propagated into the AST on
    // every edit.
    let initial_visual_series = visual_series_from_ast(&initial_ast_val);
    let (next_series_id, set_next_series_id) = signal(next_id_after(&initial_visual_series));
    let visual_series = RwSignal::new(initial_visual_series);

    // ── Reset state when the modal opens with new yaml ──────────────────
    Effect::new(move || {
        if open.try_get().unwrap_or(false) {
            let yaml = existing_yaml_stored.try_get_value().flatten();
            let new_ast = initial_ast(yaml.as_deref());

            // Derive Visual-tab series state (seeded with one blank if empty)
            // and re-seed the id counter so new rows never collide with the
            // ones we just loaded.
            let new_visual_series = visual_series_from_ast(&new_ast);
            let _ = set_next_series_id.try_set(next_id_after(&new_visual_series));

            // Text buffer: prefer the raw existing YAML so the user sees
            // exactly what was saved (preserves formatting/comments the AST
            // might drop). For a brand-new chart, use the seed serialization.
            let text = yaml
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| serialize_ast(&new_ast));

            let new_sql = ast_get_query(&new_ast);

            let _ = ast.try_set(new_ast);
            let _ = visual_series.try_set(new_visual_series);
            let _ = yaml_text.try_set(text);
            let _ = sql_text.try_set(new_sql);
            let _ = yaml_parse_error.try_set(None);
        }
    });

    // ── Datasource options from server ──────────────────────────────────
    // Shared QueryCache entry — invalidated by `datasource_update` WS events
    // (see layout.rs QueryCacheWsBridge) so the dropdown stays fresh when
    // another tab/member creates, updates, or deletes a datasource.
    let datasources_signal = crate::query_cache::use_query(
        "datasources",
        || (),
        |_: ()| list_datasources(),
    );

    // Derive Select options: (slug, "name (type)")
    let datasource_options = Signal::derive(move || {
        datasources_signal
            .get()
            .and_then(|res| res.ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|ds| ds.active)
            .map(|ds| {
                let label = format!("{} ({})", ds.name, ds.type_display_name);
                (ds.slug, label)
            })
            .collect::<Vec<(String, String)>>()
    });

    // ── Derived signals for Visual-tab inputs ───────────────────────────
    // Each getter reads only the slice of the AST it needs, so an edit to
    // e.g. the title doesn't invalidate the chart-type <Select>.
    // Use Memo::new (not Signal::derive) so subscribers are only notified
    // when the derived value actually changes — prevents cascading re-renders
    // that destroy DOM nodes and cause input focus loss on every keystroke.
    // Use try_with so these Memo closures gracefully handle disposal — they
    // can fire during the <Show> teardown cascade.
    let title_sig = Memo::new(move |_| ast.try_with(ast_get_title).unwrap_or_default());
    let datasource_slug_sig = Memo::new(move |_| ast.try_with(ast_get_datasource).unwrap_or_default());
    // `Memo -> Signal` via `.into()` allocates a NEW arena node, owned by
    // whatever Owner is current at the call site. Converting here — in
    // ChartBuilder's own component body — makes this Signal ChartBuilder-owned,
    // so it outlives any child subtree (e.g. the `<Select>` below) that reads
    // it. Converting inline at the read site would instead tie its lifetime
    // to that subtree's Owner, disposing it out from under any reader that
    // survives the subtree's teardown (KYO-676).
    let datasource_value: Signal<String> = datasource_slug_sig.into();
    // Catalog sidebar's datasource filter — `None` when no datasource is
    // selected so `CatalogTree` and `SqlCodeEditor` both read the same
    // signal instead of each deriving their own copy inline.
    let catalog_slug_signal = Signal::derive(move || {
        let slug = datasource_slug_sig.get();
        if slug.is_empty() { None } else { Some(slug) }
    });
    let sql_sig = Memo::new(move |_| ast.try_with(ast_get_query).unwrap_or_default());
    // The footer is a `ChildrenFn` invoked inside `Modal`'s `<Show>` children
    // context, so a signal read directly in that closure's body (not inside
    // its own nested `move ||`) subscribes THAT context — re-running the
    // entire modal subtree and remounting both code editors when it fires.
    // Reading `sql_sig` there directly rebuilt the editors on every keystroke
    // (KYO-725), but only once a datasource was selected, because the
    // no-datasource branch short-circuits before `sql_sig` is ever read.
    //
    // This `Memo` only reduces HOW OFTEN that would fire (once, when the
    // disabled boolean actually flips) — it does not by itself fix WHERE it
    // is read. `footer_view` reads `save_disabled` inside the `disabled`
    // attribute's own `move ||` closure, not here in the component body, so
    // the subscription is scoped to that one attribute instead of the
    // Show's children context. See `footer_view` below for why that
    // placement is what actually matters.
    let save_disabled = Memo::new(move |_| {
        if datasource_slug_sig.try_get().unwrap_or_default().is_empty() {
            false // inline chart — no SQL required
        } else {
            sql_sig.try_get().unwrap_or_default().trim().is_empty() // remote chart — SQL is required
        }
    });
    let chart_type_sig = Memo::new(move |_| ast.try_with(ast_get_chart_type).unwrap_or_else(|| "bar".to_string()));
    let x_field_sig = Memo::new(move |_| ast.try_with(ast_get_x_field).unwrap_or_default());
    let orientation_sig = Memo::new(move |_| ast.try_with(ast_get_orientation).unwrap_or_default());
    let mode_sig = Memo::new(move |_| ast.try_with(ast_get_mode).unwrap_or_default());

    // ── Helper: mutate AST and refresh the YAML text buffer atomically ──
    // Used by every Visual-tab / AI-tab handler that touches the AST. Keeping
    // both writes in one place guarantees yaml_text never lags behind the AST
    // (no feedback loop, no effect needed).
    //
    // This is a plain function that takes the signals as arguments. All three
    // signals here are `Copy` (RwSignal), so handlers can just capture them by
    // value and call `mutate_ast(ast, yaml_text, yaml_parse_error, |a| …)`.
    fn mutate_ast(
        ast: RwSignal<Value>,
        yaml_text: RwSignal<String>,
        yaml_parse_error: RwSignal<Option<String>>,
        f: impl FnOnce(&mut Value),
    ) {
        ast.update(f);
        yaml_text.set(ast.with_untracked(serialize_ast));
        yaml_parse_error.set(None);
    }

    // ── SQL buffer → AST ────────────────────────────────────────────────
    // `SqlCodeEditor` writes the user's text straight into `sql_text`, so
    // this is where it reaches the AST. The equality guard is what keeps
    // the *programmatic* re-seeds below (load-back, YAML tab, AI tab,
    // catalog inserts) from re-entering `mutate_ast` and re-serialising
    // `yaml_text` — which would destroy the raw saved YAML the load-back
    // effect deliberately preserves. It does NOT diff the editor's own
    // content; the editor is written unconditionally.
    Effect::new(move |_| {
        let text = sql_text.get();
        if ast.with_untracked(ast_get_query) != text {
            mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                ast_set_query(a, &text);
            });
        }
    });

    // ── Series management ───────────────────────────────────────────────
    // Adds / removes operate on `visual_series` first, then propagate the
    // non-empty subset into the AST via `ast_set_series`. The blank row
    // produced by "+ Add Series" lives only in `visual_series` until the
    // user types a field name — this is what makes the row show up in the
    // Visual tab without polluting the saved YAML with empty entries.
    let add_series = move |_: web_sys::MouseEvent| {
        let id = next_series_id.get_untracked();
        set_next_series_id.set(id + 1);
        visual_series.update(|s| {
            s.push(SeriesEntry {
                id,
                y_field: String::new(),
                label: String::new(),
            });
        });
        // No AST mutation here — the new row is empty, so `ast_set_series`
        // would drop it anyway.
    };

    let remove_series = move |id: u32| {
        // Preserve the "always at least one row" invariant: refuse to remove
        // the final row so the user always has somewhere to type.
        if visual_series.with_untracked(|s| s.len()) <= 1 {
            return;
        }
        visual_series.update(|s| s.retain(|e| e.id != id));
        mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
            ast_set_series(a, &visual_series.get_untracked());
        });
    };

    // ── Save handler ────────────────────────────────────────────────────
    // Use try_get_untracked so a disposal race (insert_cb closes the <Show>
    // before this closure completes) returns the last-known AST instead of
    // panicking. on_close is omitted here — insert_cb already sets
    // chart_builder_open to false, which closes the modal.
    let handle_insert = Callback::new(move |()| {
        let mut doc = ast.try_get_untracked().unwrap_or_default();
        let existing = existing_yaml_stored.try_get_value().flatten();
        if is_untouched_mcp_chart(&doc, existing.as_deref()) {
            on_close.run(());
            return;
        }
        if doc.get("type").and_then(|v| v.as_str()) != Some("chart") {
            ensure_root_mapping(&mut doc);
            if let Some(map) = doc.as_mapping_mut() {
                map.insert(
                    Value::String("type".to_string()),
                    Value::String("chart".to_string()),
                );
            }
        }
        let yaml = serde_yaml::to_string(&doc).unwrap_or_default();
        on_insert.run(yaml);
    });

    // ── Footer ──────────────────────────────────────────────────────────
    let cancel_class = format!(
        "{BTN_BASE} text-foreground hover:text-foreground hover:bg-secondary {BTN_SIZE}"
    );
    let insert_class = format!("{BTN_BASE} {BTN_DEFAULT} {BTN_SIZE}");

    let cancel_class_clone = cancel_class.clone();
    let insert_class_clone = insert_class.clone();

    let insert_label = if is_edit_mode { "Update Chart" } else { "Save Chart" };

    let footer_view: ChildrenFn = Arc::new(move || {
        let cancel_class = cancel_class_clone.clone();
        let insert_class = insert_class_clone.clone();

        // Disable insert: inline charts are always saveable, but remote charts
        // (datasource selected) require SQL to be useful. This whole closure
        // body — everything up to the `view!` call — runs inside `Modal`'s
        // `<Show>` children context (`crates/kyomi-ui-components/src/
        // components/modal.rs:229`), so reading a signal directly HERE (not
        // inside a nested `move ||`) subscribes that context, and firing it
        // rebuilds the entire modal subtree, remounting both code editors.
        // `save_disabled` flipping empty->non-empty on the first SQL
        // keystroke did exactly that (KYO-725) even though the Memo only
        // fires once — the bug is the READ'S SCOPE, not how often it fires.
        // `disabled` below reads `save_disabled` inside its own `move ||`
        // instead, so only that one attribute updates — the same leaf-closure
        // shape already used correctly by the Title/X-Axis inputs'
        // `prop:value=move || title_sig.get()` / `x_field_sig.get()`.
        // Use try_get so that leaf closure gracefully handles disposal — it
        // can be called by Modal during the <Show> teardown cascade.
        view! {
            <button
                class=cancel_class
                on:click=move |_| on_close.run(())
            >
                "Cancel"
            </button>
            <button
                class=insert_class
                on:click=move |_| handle_insert.run(())
                disabled=move || save_disabled.try_get().unwrap_or(false)
            >
                {insert_label}
            </button>
        }
        .into_any()
    });

    // ── YAML editor on_change ───────────────────────────────────────────
    // Writes the incoming text to yaml_text unconditionally (so cursor state
    // survives). Attempts a parse: on success, update the AST and clear the
    // error; on failure, surface the error but leave the AST untouched.
    let yaml_on_change: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |new_val: String| {
        yaml_text.set(new_val.clone());
        match parse_chart_yaml(&new_val) {
            Ok(doc) => {
                // Re-derive Visual-tab series state from the new AST so the
                // Visual tab reflects whatever the user just wrote in YAML
                // (e.g. adding a 3rd series). Bump the id counter past the
                // loaded rows so subsequent "+ Add Series" clicks don't
                // collide with freshly-loaded entry ids.
                let new_visual_series = visual_series_from_ast(&doc);
                set_next_series_id.set(next_id_after(&new_visual_series));
                visual_series.set(new_visual_series);
                ast.set(doc);
                sql_text.set(ast.with_untracked(ast_get_query));
                yaml_parse_error.set(None);
            }
            Err(e) => {
                yaml_parse_error.set(Some(e.to_string()));
            }
        }
    });
    let yaml_on_change = StoredValue::new(yaml_on_change);

    // ── Editor handle for this modal's SQL editor ───────────────────────
    // `SqlCodeEditor` resolves its `EditorHandle` from context. This modal
    // is also rendered from inside `SqlEditorPage` (via `ResultsContainer`),
    // which provides its own handle for the page's editor — so without a
    // fresh one here the modal's editor would overwrite it on `on_ready`,
    // hijacking the page's cursor readout, insert-at-cursor and dry-run
    // markers, and leaving a dangling handle when the modal closes.
    // Shadowing it in this subtree keeps the two editors independent.
    #[cfg(target_arch = "wasm32")]
    provide_context(RwSignal::new(None::<kode_leptos::EditorHandle>));

    // ── Catalog sidebar state ──────────────────────────────────────────
    let (catalog_open, set_catalog_open) = signal(false);
    let (catalog_tab, set_catalog_tab) = signal("catalog".to_string());
    let (catalog_search, set_catalog_search) = signal(String::new());
    let (catalog_refresh_trigger, set_catalog_refresh_trigger) = signal(0u32);
    let catalog_sidebar_width = RwSignal::new(320.0_f64);

    // ⌘K toggles the catalog sidebar while this modal is open (KYO-725) —
    // `SqlCodeEditor`'s placeholder advertises the shortcut but nothing wired
    // it up inside the modal.
    #[cfg(target_arch = "wasm32")]
    use_catalog_shortcut(open, catalog_open, set_catalog_open);

    // ── Query execution state ─────────────────────────────────────────
    let (query_running, set_query_running) = signal(false);
    let (query_result, set_query_result) = signal(None::<QueryResult>);
    let (query_error, set_query_error) = signal(None::<String>);

    // ── Run query callback ──────────────────────────────────────────────
    // Wired to both the shared `SqlCodeEditor`'s status-bar Run Query button
    // and its Cmd/Ctrl+Enter shortcut (`on_run` + `on_run_query`).
    let run_query_cb = Callback::new(move |()| {
        let ds_slug = datasource_slug_sig.get_untracked();
        let query_text = sql_text.get_untracked();
        if ds_slug.is_empty() || query_text.trim().is_empty() {
            return;
        }
        set_query_running.set(true);
        set_query_error.set(None);
        set_query_result.set(None);

        #[cfg(target_arch = "wasm32")]
        leptos::task::spawn_local(async move {
            match crate::arrow_fetch::fetch_arrow_buffered(&ds_slug, &query_text, 50, 0, true, None).await {
                Ok(arrow_result) => {
                    let result = QueryResult::from_arrow(arrow_result, None, None);
                    set_query_result.try_set(Some(result));
                }
                Err(e) => {
                    set_query_error.try_set(Some(e));
                }
            }
            set_query_running.try_set(false);
        });
    });

    // ── Preview state — remote data fetching ──────────────────────────
    // `ChartMLRef` is `Rc<ChartML>` on WASM (!Send + !Sync). Leptos signals
    // require Send + Sync on the inner value, so we wrap in SendWrapper —
    // safe because wasm32-unknown-unknown is single-threaded and the wrapper
    // panics if accessed from a different thread (which can never happen).
    let (preview_chartml, _set_preview_chartml) =
        signal(None::<send_wrapper::SendWrapper<chartml_leptos::ChartMLRef>>);
    let (preview_loading, set_preview_loading) = signal(false);
    let (preview_error, set_preview_error) = signal(None::<String>);

    // Stable ChartML instance for the inline-data preview branch. Constructed
    // ONCE per modal mount and stashed in a `StoredValue` (Copy, survives
    // across reactive closures) so the preview closure can read the same
    // `ChartMLRef` on every re-render. Without this, the closure would call
    // `configured_chartml(...)` on every render — handing `<ChartMLChart>`
    // a fresh `chartml` prop each time, which restarts its internal Resource
    // and visibly never settles. `StoredValue::new_local` allows the
    // wasm-only `Rc`-backed `ChartMLRef` (`!Send`) without a SendWrapper.
    //
    // Also register `KyomiDatasourceProvider` on this chartml's resolver so
    // preview charts with `data: { datasource, query }` work — the modal
    // mounts outside DashboardChartProviders, so ChartMLChart's context
    // fallback finds nothing. We register directly here.
    // Stored so that the preview's event handlers, which are `Copy`, can use it.
    let build_live_chartml = StoredValue::new_local({
        let components = chartml_components.clone();
        let workspace_id = workspace_id.clone();
        move |cache_namespace: Option<&str>, cache_fence: Option<&crate::browser_data::WriteFence>| {
            configured_chartml("kyomi", is_dark, cache_namespace, cache_fence, &components).inspect(
                |(chartml, _)| {
                    if !workspace_id.is_empty() {
                        let provider: chartml_leptos::ProviderRef = std::sync::Arc::new(
                            crate::chartml_provider::KyomiDatasourceProvider::new(
                                workspace_id.clone(),
                            ),
                        );
                        chartml.resolver().register_provider("datasource", provider);
                    }
                },
            )
        }
    });
    let inline_chartml: StoredValue<
        Result<(chartml_leptos::ChartMLRef, McpFailures), String>,
        LocalStorage,
    > = StoredValue::new_local(build_live_chartml.with_value(|build| {
        let cache_namespace = signed_in_cache_namespace();
        let cache_fence = signed_in_write_fence();
        build(cache_namespace.as_deref(), cache_fence.as_ref())
    }));

    // Keep the document components alongside the preview instances for the
    // async remote-preview builds below. StoredValue is Copy, so the preview
    // view's event handler can clone the list without turning the view closure
    // into FnOnce on wasm32.
    let remote_chartml_components = StoredValue::new_local(chartml_components.clone());

    // The preview of an MCP chart (see `mcp_preview`). It runs on opening the
    // chart, on the Refresh button and on a failure's Retry, each time on an
    // instance with no persistent cache, so that it calls the tool.
    let mcp_preview = RwSignal::new_local(None::<McpPreview>);
    let run_mcp = move || {
        let chart = ast.get_untracked();
        let live = build_live_chartml.with_value(|build| build(None, None));
        let components = remote_chartml_components.with_value(|c| c.clone());
        mcp_preview.set(Some(McpPreview::Running));
        leptos::task::spawn_local(async move {
            let state = match live {
                Ok((chartml, failures)) => {
                    run_mcp_preview(chartml, failures, chart, is_dark, &components).await
                }
                Err(error) => McpPreview::Failed(error),
            };
            mcp_preview.try_set(Some(state));
        });
    };
    // Only in the browser: server rendering has no task to run it on.
    #[cfg(target_arch = "wasm32")]
    if ast_uses_mcp(&initial_ast_val) {
        run_mcp();
    }

    // ── Auto-fetch preview data when opening with existing datasource + SQL ──
    #[cfg(target_arch = "wasm32")]
    {
        let initial_ds = ast_get_datasource(&initial_ast_val);
        let initial_sql = ast_get_query(&initial_ast_val);
        if !initial_ds.is_empty() && !initial_sql.trim().is_empty() {
            set_preview_loading.set(true);
            let dark = is_dark;
            let components = remote_chartml_components.with_value(|c| c.clone());
            leptos::task::spawn_local(async move {
                match crate::arrow_fetch::fetch_arrow_stream(&initial_ds, &initial_sql).await {
                    Ok(data_table) => {
                        match build_remote_chartml([("_remote".to_string(), data_table)], dark, &components) {
                            Ok(chartml_inst) => {
                                _set_preview_chartml.try_set(Some(send_wrapper::SendWrapper::new(
                                    chartml_leptos::ChartMLRef::new(chartml_inst),
                                )));
                                set_preview_loading.try_set(false);
                            }
                            Err(error) => {
                                set_preview_error.try_set(Some(error));
                                set_preview_loading.try_set(false);
                            }
                        }
                    }
                    Err(e) => {
                        set_preview_error.try_set(Some(format!("Query error: {e}")));
                        set_preview_loading.try_set(false);
                    }
                }
            });
        }
    }

    // ── View ────────────────────────────────────────────────────────────

    // Derived so the header tracks Title-field edits live in both the Visual
    // and YAML tabs — they both write through `ast`, so reading the current
    // title here gives us reactive updates for free. Create-mode keeps the
    // static "New Chart" label because there's no meaningful title yet.
    let modal_title = Signal::derive(move || {
        if is_edit_mode {
            // Use try_with to gracefully handle disposal — this Signal::derive
            // can be evaluated by Modal during the <Show> teardown cascade.
            let t = ast.try_with(ast_get_title).unwrap_or_default();
            let display = if t.is_empty() { "(untitled)".to_string() } else { t };
            format!("Chart Builder: {display}")
        } else {
            "Chart Builder: New Chart".to_string()
        }
    });

    // ── Tab state ──────────────────────────────────────────────────────
    let reads_from_mcp = Memo::new(move |_| ast.try_with(ast_uses_mcp).unwrap_or(false));
    let (active_tab, set_active_tab) = signal(
        if is_edit_mode { "chart".to_string() } else { "sql".to_string() }
    );
    // A new chart starts on the SQL tab, and becomes an MCP chart when its
    // ChartML is written; the SQL tab is then gone.
    Effect::new(move |_| {
        if reads_from_mcp.get() && active_tab.get() == "sql" {
            set_active_tab.set("chart".to_string());
        }
    });

    // ── Chart Config sub-tab state (Visual / AI / YAML) ────────────────
    let (config_tab, set_config_tab) = signal("visual".to_string());

    /// CSS classes for underlined tab buttons — matches React's border-b-2 style.
    /// Active border routes through `border-primary` (design token) rather than
    /// the hardcoded Tailwind palette `border-amber-600` so it tracks DESIGN.md
    /// primary color changes automatically.
    const TAB_ACTIVE: &str =
        "px-1 py-3 text-sm font-medium border-b-2 border-primary text-primary transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring focus-visible:ring-offset-1 rounded-sm";
    const TAB_INACTIVE: &str =
        "px-1 py-3 text-sm font-medium border-b-2 border-transparent text-muted-foreground hover:text-foreground hover:border-border transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring focus-visible:ring-offset-1 rounded-sm";

    /// CSS for config sub-tab pills (segmented-control pattern — the active
    /// face reads as a card raised above the muted container).
    const SUB_TAB_ACTIVE: &str =
        "px-3 py-1 text-xs font-medium rounded bg-background text-foreground shadow-sm transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
    const SUB_TAB_INACTIVE: &str =
        "px-3 py-1 text-xs font-medium rounded text-muted-foreground hover:text-foreground transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";

    /// CSS for modifier chip — active state.
    const CHIP_ACTIVE: &str =
        "inline-flex items-center px-2.5 py-0.5 text-xs font-medium rounded-full border transition-colors bg-primary/10 border-primary/50 text-primary";
    /// CSS for modifier chip — inactive state.
    const CHIP_INACTIVE: &str =
        "inline-flex items-center px-2.5 py-0.5 text-xs font-medium rounded-full border transition-colors bg-transparent border-border text-muted-foreground hover:border-foreground hover:text-foreground";

    // ── Preview YAML — derived from the AST ─────────────────────────────
    // The preview pane renders the current AST serialization, not the raw
    // text buffer, so invalid YAML in the editor doesn't blank the preview.
    // Use try_with so this Signal::derive gracefully handles disposal.
    let preview_yaml = Signal::derive(move || ast.try_with(serialize_ast).unwrap_or_default());
    // What the held rows of an MCP preview are drawn as. A memo, so that an
    // edit that does not change the drawing does not draw it again.
    let mcp_drawn = Memo::new(move |_| {
        let chart = ast.try_get()?;
        mcp_preview
            .try_with(|preview| match preview {
                Some(McpPreview::Fetched(rows)) => Some(rows.spec(&chart)),
                _ => None,
            })
            .flatten()
    });
    let preview_busy = Signal::derive(move || {
        preview_loading.try_get().unwrap_or(false)
            || mcp_preview
                .try_with(|preview| matches!(preview, Some(McpPreview::Running)))
                .unwrap_or(false)
    });

    view! {
        <Modal
            show=open
            on_close=on_close
            title=modal_title
            size=ModalSize::Full
            footer=footer_view
        >
            // Full-height flex column so content fills the modal.
            <div class="flex flex-col -m-4 sm:-m-6">
                // ── Tab bar — underlined style matching React ────────────
                // React: border-b border-border px-6 flex gap-8
                <div class="border-b border-border px-6 flex gap-8 flex-shrink-0">
                    <button
                        type="button"
                        class=move || {
                            if active_tab.get() == "sql" { TAB_ACTIVE } else { TAB_INACTIVE }
                        }
                        class:hidden=move || reads_from_mcp.get()
                        on:click=move |_| set_active_tab.set("sql".to_string())
                    >
                        "SQL Editor"
                    </button>
                    <button
                        type="button"
                        class=move || {
                            if active_tab.get() == "chart" { TAB_ACTIVE } else { TAB_INACTIVE }
                        }
                        on:click=move |_| set_active_tab.set("chart".to_string())
                    >
                        "Chart Config"
                    </button>
                </div>

                // ── SQL Editor tab ──────────────────────────────────────
                // React: px-6 py-4 flex-1 min-h-0 flex flex-col gap-4
                // Always rendered — visibility toggled via `hidden` class so the
                // SQL editor DOM node is never destroyed while the tab is inactive.
                <div class:hidden=move || active_tab.get() != "sql">
                        // Horizontal layout: editor area + optional catalog sidebar
                        // min-h-[70vh] gives the SQL code editor real vertical space.
                        <div class="flex flex-1 min-h-[70vh]">
                            // Main editor column
                            <div class="px-6 py-4 flex-1 min-h-0 min-w-0 flex flex-col gap-4">
                                // Datasource selector row with catalog toggle
                                <div class="flex items-center gap-3 flex-shrink-0">
                                    // Database icon before dropdown
                                    <Icon icon=phosphor_leptos::DATABASE attr:class="w-4 h-4 text-muted-foreground flex-shrink-0" />
                                    <div class="w-full sm:w-[240px] min-w-0 sm:flex-shrink-0">
                                        <Select
                                            value=datasource_value
                                            options=datasource_options
                                            on_change=move |slug: String| {
                                                mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                    ast_set_datasource(a, &slug);
                                                });
                                            }
                                            placeholder="Select a datasource..."
                                        />
                                    </div>
                                    // Catalog toggle button (pill-style)
                                    <button
                                        type="button"
                                        class=move || {
                                            if catalog_open.get() {
                                                "flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-full bg-primary/10 text-primary border border-primary/30 transition-colors flex-shrink-0"
                                            } else {
                                                "flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-full border border-input text-muted-foreground hover:text-foreground hover:bg-secondary transition-colors flex-shrink-0"
                                            }
                                        }
                                        on:click=move |_| set_catalog_open.update(|v| *v = !*v)
                                    >
                                        <Icon icon=phosphor_leptos::DATABASE size="14px" />
                                        "Catalog"
                                    </button>
                                </div>

                                // SQL query editor — shared component; its StatusBar carries dry-run
                                // validation, the BigQuery cost estimate, cursor position and Run Query.
                                <div class="min-h-[200px] border border-input rounded-md overflow-hidden flex flex-col" style="height: calc(100vh - 420px);">
                                    <SqlCodeEditor
                                        content=sql_text
                                        on_run=run_query_cb
                                        datasource_slug=catalog_slug_signal
                                        query_running=Signal::derive(move || query_running.get())
                                        run_disabled=Signal::derive(move || {
                                            datasource_slug_sig.get().is_empty() || sql_text.get().trim().is_empty()
                                        })
                                        on_run_query=run_query_cb
                                    />
                                </div>

                                // Query error display
                                {move || {
                                    let err = query_error.get();
                                    err.map(|msg| view! {
                                        <div class="flex-shrink-0 max-h-[200px] overflow-auto border border-error-border rounded-md bg-error p-3">
                                            <p class="text-sm text-error-foreground font-medium">"Query Error"</p>
                                            <p class="text-sm text-error-foreground mt-1">{msg}</p>
                                        </div>
                                    })
                                }}

                                // Query results table
                                {move || {
                                    let result = query_result.get();
                                    result.map(|r| view! {
                                        <div class="flex-shrink-0 max-h-[250px] overflow-auto border border-border rounded-md">
                                            <ResultsTable
                                                result=r
                                                current_page=1
                                                page_size=50
                                                on_page_change=Callback::new(|_| {})
                                                on_page_size_change=Callback::new(|_| {})
                                            />
                                        </div>
                                    })
                                }}
                            </div>

                            // Catalog sidebar — uses shared RightPanel for consistent
                            // styling with the main SQL editor sidebar.
                            {
                                let catalog_tab_class = move |tab: &str| {
                                    let base = "flex items-center gap-1.5 px-3 py-1.5 text-sm rounded-md transition-colors";
                                    if catalog_tab.get() == tab {
                                        format!("{base} bg-background text-foreground shadow-sm")
                                    } else {
                                        format!("{base} text-muted-foreground hover:text-foreground")
                                    }
                                };

                                let catalog_header_fn: ChildrenFn = Arc::new(move || {
                                    view! {
                                        <div class="flex items-center gap-2 min-w-0">
                                            <div
                                                class="flex items-center rounded-lg bg-muted p-1"
                                                role="tablist"
                                                aria-label="Sidebar panels"
                                            >
                                                <button
                                                    class=move || catalog_tab_class("catalog")
                                                    on:click=move |_| set_catalog_tab.set("catalog".to_string())
                                                    role="tab"
                                                    aria-selected=move || if catalog_tab.get() == "catalog" { "true" } else { "false" }
                                                >
                                                    "Catalog"
                                                </button>
                                                <button
                                                    class=move || catalog_tab_class("history")
                                                    on:click=move |_| set_catalog_tab.set("history".to_string())
                                                    role="tab"
                                                    aria-selected=move || if catalog_tab.get() == "history" { "true" } else { "false" }
                                                >
                                                    "History"
                                                </button>
                                            </div>
                                            // Refresh button — catalog tab only
                                            <Show when=move || catalog_tab.get() == "catalog">
                                                <Button
                                                    variant=ButtonVariant::GhostMuted
                                                    size=ButtonSize::IconSm
                                                    aria_label="Refresh catalog"
                                                    on:click=move |_| set_catalog_refresh_trigger.update(|v| *v += 1)
                                                >
                                                    <Icon icon=phosphor_leptos::ARROWS_CLOCKWISE size="14px" />
                                                </Button>
                                            </Show>
                                        </div>
                                    }
                                    .into_any()
                                });

                                view! {
                                    <RightPanel
                                        open=Signal::derive(move || catalog_open.get())
                                        on_close=Callback::new(move |()| set_catalog_open.set(false))
                                        width=catalog_sidebar_width
                                        min_width=280.0
                                        max_width=480.0
                                        header=catalog_header_fn
                                        close_label="Close sidebar".to_string()
                                        flex_body=true
                                    >
                                        // Catalog tab
                                        <div class=move || {
                                            if catalog_tab.get() == "catalog" { "h-full flex flex-col" } else { "h-full flex flex-col hidden" }
                                        }>
                                            // Search input
                                            <div class="px-3 py-2 border-b border-border">
                                                <SearchInput
                                                    value=Signal::derive(move || catalog_search.get())
                                                    on_input=Callback::new(move |val: String| set_catalog_search.set(val))
                                                    placeholder="Search tables..."
                                                />
                                            </div>
                                            // Catalog tree
                                            <div class="flex-1 overflow-auto">
                                                <CatalogTree
                                                    datasource_slug=catalog_slug_signal
                                                    search_query=Signal::derive(move || catalog_search.get())
                                                    refresh_trigger=Signal::derive(move || catalog_refresh_trigger.get())
                                                    on_table_click=Callback::new(move |table_id: String| {
                                                        // Insert table name into SQL — append at cursor or end
                                                        mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                            let cur = ast_get_query(a);
                                                            let next = if cur.is_empty() {
                                                                format!("SELECT * FROM {table_id}")
                                                            } else {
                                                                format!("{cur} {table_id}")
                                                            };
                                                            ast_set_query(a, &next);
                                                        });
                                                        sql_text.set(ast.with_untracked(ast_get_query));
                                                    })
                                                    on_column_click=Callback::new(move |col_name: String| {
                                                        mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                            let cur = ast_get_query(a);
                                                            let next = if cur.is_empty() {
                                                                col_name.clone()
                                                            } else {
                                                                format!("{cur} {col_name}")
                                                            };
                                                            ast_set_query(a, &next);
                                                        });
                                                        sql_text.set(ast.with_untracked(ast_get_query));
                                                    })
                                                />
                                            </div>
                                        </div>

                                        // History tab placeholder
                                        <div class=move || {
                                            if catalog_tab.get() == "history" { "h-full flex flex-col" } else { "h-full flex flex-col hidden" }
                                        }>
                                            <div class="flex flex-col items-center justify-center py-8 px-4 text-center">
                                                <Icon icon=phosphor_leptos::CLOCK size="40px" attr:class="text-muted-foreground mb-2" />
                                                <p class="text-sm text-muted-foreground">"Query history"</p>
                                                <p class="text-xs text-muted-foreground mt-1">"Coming soon"</p>
                                            </div>
                                        </div>
                                    </RightPanel>
                                }
                            }
                        </div>
                </div>

                // ── Chart Config tab — 50/50 split pane ────────────────
                // React: flex-1 min-h-0 flex → left 50% editing, right 50% preview
                // Always rendered — visibility toggled via `hidden` class so all
                // sub-tab DOM nodes (Visual / AI / YAML) are preserved across tab
                // switches, preventing focus loss on inputs during re-renders.
                <div class:hidden=move || active_tab.get() != "chart">
                        <div class="flex flex-1 min-h-[70vh]">
                            // ── Left: Editing Panel (50%) ──────────────
                            <div class="w-1/2 border-r border-border flex flex-col min-h-0">
                                // Config sub-tab bar (Visual / AI / YAML)
                                <div class="border-b border-border px-4 py-2 bg-muted flex items-center gap-1 flex-shrink-0">
                                    <button
                                        type="button"
                                        class=move || if config_tab.get() == "visual" { SUB_TAB_ACTIVE } else { SUB_TAB_INACTIVE }
                                        on:click=move |_| set_config_tab.set("visual".to_string())
                                    >
                                        "Visual"
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if config_tab.get() == "ai" { SUB_TAB_ACTIVE } else { SUB_TAB_INACTIVE }
                                        on:click=move |_| set_config_tab.set("ai".to_string())
                                    >
                                        "AI"
                                    </button>
                                    <button
                                        type="button"
                                        class=move || if config_tab.get() == "yaml" { SUB_TAB_ACTIVE } else { SUB_TAB_INACTIVE }
                                        on:click=move |_| set_config_tab.set("yaml".to_string())
                                    >
                                        "ChartML"
                                    </button>
                                </div>

                                <Show when=move || reads_from_mcp.get()>
                                    <p class="px-4 py-2 border-b border-border text-xs text-muted-foreground flex-shrink-0">
                                        "This chart reads from an MCP connection. Edit its data in the ChartML tab."
                                    </p>
                                </Show>

                                // Sub-tab content
                                <div class="flex-1 min-h-0 flex flex-col">
                                    // ── Visual sub-tab ──────────────────
                                    // Always rendered — hidden class toggled so inputs keep
                                    // DOM focus when switching between Visual / AI / YAML tabs.
                                    <div class="p-4 space-y-6 flex-1 min-h-0 overflow-auto" class:hidden=move || config_tab.get() != "visual">
                                            // Chart Type
                                            <div class="space-y-2">
                                                <label class=LABEL_CLASS>"Chart Type"</label>
                                                <Select
                                                    value=chart_type_sig.into()
                                                    options=Signal::stored(
                                                        CHART_TYPES
                                                            .iter()
                                                            .map(|(k, v)| (k.to_string(), v.to_string()))
                                                            .collect::<Vec<_>>()
                                                    )
                                                    on_change=move |ct: String| {
                                                        // Try the switch on a copy first, so one that cannot be
                                                        // made leaves the AST and the saved raw YAML as they were.
                                                        let can_switch = ast.with_untracked(|a| ast_set_chart_type(&mut a.clone(), &ct));
                                                        if !can_switch {
                                                            toast_error("Cannot switch the chart type: `visualize` has a key that is not text.");
                                                            return;
                                                        }
                                                        mutate_ast(ast, yaml_text, yaml_parse_error, |a| {
                                                            ast_set_chart_type(a, &ct);
                                                        });
                                                        // The switch rewrote `rows` (and `columns`), so the
                                                        // series list is re-derived from the AST, as after a
                                                        // YAML-tab edit; otherwise a series edit would write
                                                        // the old type's rows back.
                                                        // Rows get fresh ids: the list is keyed by id, and a row
                                                        // that kept its id would keep the input text typed into it.
                                                        let mut switched = visual_series_from_ast(&ast.get_untracked());
                                                        let first_id = next_series_id.get_untracked();
                                                        for (offset, entry) in switched.iter_mut().enumerate() {
                                                            entry.id = first_id + offset as u32;
                                                        }
                                                        set_next_series_id.set(first_id + switched.len() as u32);
                                                        visual_series.set(switched);
                                                    }
                                                />

                                                // Modifier chips — contextual based on chart type
                                                // React: ChartVisualEditor lines 216-258
                                                // Always rendered — hidden class toggled so chip DOM
                                                // nodes are preserved as chart type changes.
                                                <div class="flex flex-wrap gap-2 mt-2"
                                                    class:hidden=move || {
                                                        let ct = chart_type_sig.get();
                                                        ct != "bar" && ct != "area"
                                                    }
                                                >
                                                    // Horizontal chip (bar only)
                                                    <div class:hidden=move || chart_type_sig.get() != "bar">
                                                        <button
                                                            type="button"
                                                            class=move || {
                                                                if orientation_sig.get().as_deref() == Some("horizontal") { CHIP_ACTIVE } else { CHIP_INACTIVE }
                                                            }
                                                            on:click=move |_| {
                                                                let is_horizontal = orientation_sig.get_untracked().as_deref() == Some("horizontal");
                                                                mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                                    if is_horizontal {
                                                                        ast_set_orientation(a, None);
                                                                    } else {
                                                                        ast_set_orientation(a, Some("horizontal"));
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            "Horizontal"
                                                        </button>
                                                    </div>
                                                    // Grouped chip (bar only)
                                                    <div class:hidden=move || chart_type_sig.get() != "bar">
                                                        <button
                                                            type="button"
                                                            class=move || {
                                                                if mode_sig.get().as_deref() == Some("grouped") { CHIP_ACTIVE } else { CHIP_INACTIVE }
                                                            }
                                                            on:click=move |_| {
                                                                let is_grouped = mode_sig.get_untracked().as_deref() == Some("grouped");
                                                                mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                                    if is_grouped {
                                                                        ast_set_mode(a, None);
                                                                    } else {
                                                                        ast_set_mode(a, Some("grouped"));
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            "Grouped"
                                                        </button>
                                                    </div>
                                                    // Normalized chip (area only)
                                                    <div class:hidden=move || chart_type_sig.get() != "area">
                                                        <button
                                                            type="button"
                                                            class=move || {
                                                                if mode_sig.get().as_deref() == Some("normalized") { CHIP_ACTIVE } else { CHIP_INACTIVE }
                                                            }
                                                            on:click=move |_| {
                                                                let is_normalized = mode_sig.get_untracked().as_deref() == Some("normalized");
                                                                mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                                    if is_normalized {
                                                                        ast_set_mode(a, None);
                                                                    } else {
                                                                        ast_set_mode(a, Some("normalized"));
                                                                    }
                                                                });
                                                            }
                                                        >
                                                            "Normalized"
                                                        </button>
                                                    </div>
                                                </div>
                                            </div>

                                            // Title
                                            <div class="space-y-2">
                                                <label class=LABEL_CLASS>"Title"</label>
                                                <input
                                                    type="text"
                                                    class=INPUT_CLASS
                                                    prop:value=move || title_sig.get()
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                            ast_set_title(a, &val);
                                                        });
                                                    }
                                                    placeholder="Chart title"
                                                />
                                            </div>

                                            // X Axis Field — hidden for pie/doughnut/metric
                                            // Always rendered — hidden class toggled so the input
                                            // keeps DOM focus when the chart type changes.
                                            <div class="space-y-2"
                                                class:hidden=move || {
                                                    matches!(chart_type_sig.get().as_str(), "metric" | "pie" | "doughnut")
                                                }
                                            >
                                                <label class=LABEL_CLASS>"X Axis Field"</label>
                                                <input
                                                    type="text"
                                                    class=INPUT_CLASS
                                                    prop:value=move || x_field_sig.get()
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                            ast_set_x_field(a, &val);
                                                        });
                                                    }
                                                    placeholder="e.g. date, category, name..."
                                                />
                                            </div>

                                            // Series (Y Axis)
                                            <div class="space-y-3">
                                                <div class="flex items-center justify-between">
                                                    <label class=LABEL_CLASS>"Series (Y Axis)"</label>
                                                    <button
                                                        type="button"
                                                        class="text-sm text-primary hover:text-primary/80 font-medium transition-colors px-2 py-1.5 -mr-2 rounded-md hover:bg-primary/5"
                                                        on:click=add_series
                                                    >
                                                        "+ Add Series"
                                                    </button>
                                                </div>

                                                <For
                                                    // Iterate `visual_series` directly — it always
                                                    // contains at least one (possibly blank) entry
                                                    // thanks to `visual_series_from_ast` seeding,
                                                    // so no ghost-row fallback is needed.
                                                    each=move || visual_series.try_get().unwrap_or_default()
                                                    key=|entry| entry.id
                                                    let:entry
                                                >
                                                    {
                                                        // Capture the stable entry id — not the
                                                        // position — so surviving rows after a
                                                        // remove still target the right entry.
                                                        let entry_id = entry.id;
                                                        let y_val = entry.y_field.clone();
                                                        let label_val = entry.label.clone();
                                                        let show_remove = move || visual_series.try_with(|s| s.len() > 1).unwrap_or(false);

                                                        view! {
                                                            <div class="flex items-start gap-2">
                                                                <div class="flex-1 space-y-1">
                                                                    <input
                                                                        type="text"
                                                                        class=INPUT_CLASS
                                                                        prop:value=y_val.clone()
                                                                        on:input=move |ev| {
                                                                            let val = event_target_value(&ev);
                                                                            // Update view-state by id, then
                                                                            // propagate the non-empty subset
                                                                            // into the AST.
                                                                            visual_series.update(|s| {
                                                                                if let Some(e) = s.iter_mut().find(|e| e.id == entry_id) {
                                                                                    e.y_field = val;
                                                                                }
                                                                            });
                                                                            mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                                                ast_set_series(a, &visual_series.get_untracked());
                                                                            });
                                                                        }
                                                                        placeholder="Y field name (e.g. revenue, count)"
                                                                    />
                                                                    <input
                                                                        type="text"
                                                                        class=INPUT_CLASS
                                                                        prop:value=label_val.clone()
                                                                        on:input=move |ev| {
                                                                            let val = event_target_value(&ev);
                                                                            visual_series.update(|s| {
                                                                                if let Some(e) = s.iter_mut().find(|e| e.id == entry_id) {
                                                                                    e.label = val;
                                                                                }
                                                                            });
                                                                            mutate_ast(ast, yaml_text, yaml_parse_error, move |a| {
                                                                                ast_set_series(a, &visual_series.get_untracked());
                                                                            });
                                                                        }
                                                                        placeholder="Label (optional)"
                                                                    />
                                                                </div>
                                                                {move || show_remove().then(|| {
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="mt-1 p-2 rounded-md hover:bg-secondary text-muted-foreground hover:text-foreground transition-colors"
                                                                            on:click=move |_| remove_series(entry_id)
                                                                            title="Remove series"
                                                                        >
                                                                            <Icon icon=phosphor_leptos::X size="16px" />
                                                                        </button>
                                                                    }
                                                                })}
                                                            </div>
                                                        }
                                                    }
                                                </For>
                                            </div>
                                        </div>

                                    // ── AI sub-tab ─────────────────────
                                    // Always rendered — hidden class toggled so ChartCopilot
                                    // maintains its internal state across tab switches.
                                    <div class:hidden=move || config_tab.get() != "ai">
                                        <ChartCopilot
                                            chart_yaml=preview_yaml
                                            on_chart_update=Callback::new(move |new_yaml: String| {
                                                // AI returns fresh YAML — replace the AST and sync the
                                                // text buffer. On parse failure, leave the AST alone and
                                                // surface the error in the YAML tab.
                                                match parse_chart_yaml(&new_yaml) {
                                                    Ok(doc) => {
                                                        // Keep the Visual tab and id counter in sync
                                                        // with the AI-produced AST, same as the YAML
                                                        // editor path.
                                                        let new_visual_series = visual_series_from_ast(&doc);
                                                        set_next_series_id.set(next_id_after(&new_visual_series));
                                                        visual_series.set(new_visual_series);
                                                        ast.set(doc);
                                                        yaml_text.set(ast.with_untracked(serialize_ast));
                                                        sql_text.set(ast.with_untracked(ast_get_query));
                                                        yaml_parse_error.set(None);
                                                    }
                                                    Err(e) => {
                                                        yaml_parse_error.set(Some(e.to_string()));
                                                    }
                                                }
                                            })
                                        />
                                    </div>

                                    // ── YAML sub-tab ────────────────────
                                    // Always rendered — hidden class toggled so the YAML
                                    // editor input keeps focus across tab switches.
                                    <div class="flex flex-col flex-1 min-h-0" class:hidden=move || config_tab.get() != "yaml">
                                            // Inline parse error banner — shown only while the buffer
                                            // fails to parse. The AST keeps showing the last-known-good
                                            // state to the Visual tab in the meantime.
                                            {move || yaml_parse_error.get().map(|msg| view! {
                                                <div class="mx-4 mt-3 border border-error-border rounded-md bg-error p-3">
                                                    <p class="text-sm text-error-foreground font-medium">"ChartML Parse Error"</p>
                                                    <p class="text-xs text-error-foreground mt-1 font-mono whitespace-pre-wrap">{msg}</p>
                                                </div>
                                            })}
                                            <div class="flex-1 min-h-0">
                                                <YamlEditorSection
                                                    content=Signal::derive(move || yaml_text.get())
                                                    on_change=yaml_on_change.try_get_value().unwrap_or_else(|| std::sync::Arc::new(|_| {}))
                                                />
                                            </div>
                                        </div>
                                </div>
                            </div>

                            // ── Right: Always-visible Preview (50%) ────
                            <div class="w-1/2 flex flex-col min-h-0">
                                <div class="border-b border-border px-4 py-2 bg-muted flex items-center justify-between flex-shrink-0">
                                    <h3 class="text-xs font-medium text-foreground">"Preview"</h3>
                                    // Refresh preview button
                                    <button
                                        type="button"
                                        class="p-1 rounded-md hover:bg-secondary text-muted-foreground hover:text-foreground transition-colors"
                                        title="Refresh preview"
                                        disabled=move || preview_busy.get()
                                        on:click=move |_| {
                                            if reads_from_mcp.get_untracked() {
                                                run_mcp();
                                                return;
                                            }
                                            let ds_slug = datasource_slug_sig.get_untracked();
                                            let query_text = sql_sig.get_untracked();
                                            if ds_slug.is_empty() || query_text.trim().is_empty() {
                                                return;
                                            }
                                            set_preview_loading.set(true);
                                            set_preview_error.set(None);

                                            #[cfg(target_arch = "wasm32")]
                                            {
                                            let dark = is_dark;
                                            let components = remote_chartml_components.with_value(|c| c.clone());
                                            leptos::task::spawn_local(async move {
                                                match crate::arrow_fetch::fetch_arrow_stream(&ds_slug, &query_text).await {
                                                    Ok(data_table) => {
                                                        match build_remote_chartml([("_remote".to_string(), data_table)], dark, &components) {
                                                            Ok(chartml_inst) => {
                                                                _set_preview_chartml.try_set(Some(send_wrapper::SendWrapper::new(
                                                                    chartml_leptos::ChartMLRef::new(chartml_inst),
                                                                )));
                                                                set_preview_loading.try_set(false);
                                                            }
                                                            Err(error) => {
                                                                set_preview_error.try_set(Some(error));
                                                                set_preview_loading.try_set(false);
                                                            }
                                                        }
                                                    }
                                                    Err(e) => {
                                                        set_preview_error.try_set(Some(format!("Query error: {e}")));
                                                        set_preview_loading.try_set(false);
                                                    }
                                                }
                                            });
                                            }
                                        }
                                    >
                                        {move || {
                                            if preview_busy.get() {
                                                view! { <Spinner class="text-primary w-3.5 h-3.5".to_string() /> }.into_any()
                                            } else {
                                                view! {
                                                    <Icon icon=phosphor_leptos::ARROWS_CLOCKWISE size="14px" />
                                                }.into_any()
                                            }
                                        }}
                                    </button>
                                </div>

                                <div class="chart-builder-preview flex-1 min-h-0 overflow-auto p-4">
                                    // Preview content
                                    {move || {
                                        if reads_from_mcp.get() {
                                            match mcp_preview.get() {
                                                Some(McpPreview::Running) => view! {
                                                    <div class="h-full w-full">
                                                        <Skeleton class="h-full w-full rounded-lg" />
                                                    </div>
                                                }.into_any(),
                                                Some(McpPreview::Fetched(rows)) => mcp_drawn
                                                    .get()
                                                    .map(|spec| view! {
                                                        <ChartPreview
                                                            spec=spec
                                                            chartml=rows.chartml()
                                                            mcp_failures=McpFailures::default()
                                                        />
                                                    })
                                                    .into_any(),
                                                Some(McpPreview::Refused(refusal)) => view! {
                                                    <McpFailureTile
                                                        error=refusal
                                                        on_retry=Callback::new(move |()| run_mcp())
                                                    />
                                                }.into_any(),
                                                Some(McpPreview::Failed(error)) => preview_failure(error),
                                                None => view! {
                                                    <div class="flex items-center justify-center h-full">
                                                        <div class="text-center px-4">
                                                            <Icon icon=phosphor_leptos::CHART_BAR size="48px" attr:class="text-muted-foreground/30 mx-auto mb-3" />
                                                            <p class="text-sm text-muted-foreground mb-1">"No preview available"</p>
                                                            <p class="text-xs text-muted-foreground">"Click the refresh button to run the tool and see a preview."</p>
                                                        </div>
                                                    </div>
                                                }.into_any(),
                                            }
                                        } else if preview_loading.get() {
                                            // Chart-area block matching the box the real
                                            // `ChartPreview` fills once data arrives
                                            // (DESIGN.md "Loading State Pattern" — KYO-233).
                                            view! {
                                                <div class="h-full w-full">
                                                    <Skeleton class="h-full w-full rounded-lg" />
                                                </div>
                                            }.into_any()
                                        } else if let Some(ref err) = preview_error.get() {
                                            preview_failure(err.clone())
                                        } else if let Some(chartml_inst) = preview_chartml.get() {
                                            // Render remote chart preview — data was fetched.
                                            // `preview_chartml` stores a SendWrapper<ChartMLRef> (Leptos
                                            // signals require Send + Sync but ChartMLRef is !Send on wasm),
                                            // so `.take()` unwraps it on the wasm main thread.
                                            let spec = rewrite_spec_for_remote(&preview_yaml.get());
                                            let chartml_inst = chartml_inst.take();
                                            view! {
                                                <div class="h-full animate-fade-in">
                                                    <ChartPreview
                                                        spec=spec
                                                        chartml=chartml_inst
                                                        mcp_failures=McpFailures::default()
                                                    />
                                                </div>
                                            }.into_any()
                                        } else if datasource_slug_sig.get().is_empty() {
                                            // Inline data chart — render directly without remote fetch.
                                            // Reuse the stable per-mount `inline_chartml` (created above
                                            // outside the reactive closure) — recreating it here would
                                            // re-mount `<ChartMLChart>` on every preview-yaml change and
                                            // the chart would never settle.
                                            let chartml_result = inline_chartml.with_value(|c| c.clone());
                                            match chartml_result {
                                                Ok((chartml_inst, mcp_failures)) => view! {
                                                    <ChartPreview
                                                        spec=preview_yaml.get()
                                                        chartml=chartml_inst
                                                        mcp_failures=mcp_failures
                                                    />
                                                }.into_any(),
                                                Err(error) => chart_setup_error(error),
                                            }
                                        } else {
                                            // Has datasource but no data fetched yet
                                            view! {
                                                <div class="flex items-center justify-center h-full">
                                                    <div class="text-center px-4">
                                                        <Icon icon=phosphor_leptos::CHART_BAR size="48px" attr:class="text-muted-foreground/30 mx-auto mb-3" />
                                                        <p class="text-sm text-muted-foreground mb-1">"No preview available"</p>
                                                        <p class="text-xs text-muted-foreground">"Run your SQL query first, then click the refresh button to see a preview."</p>
                                                    </div>
                                                </div>
                                            }.into_any()
                                        }
                                    }}
                                </div>
                            </div>
                        </div>
                </div>
            </div>
        </Modal>
    }
}

// ─── Helper: build a ChartML instance pre-loaded with a `_remote` source ───

/// Builds a fully-configured [`chartml_core::ChartML`] instance with all
/// renderers + transform + palette + theme registered, then binds each given
/// [`DataTable`](chartml_core::data::DataTable) under its name.
///
/// Used by the preview-fetch paths in `ChartBuilderModal`, which hold the rows
/// they fetched and hand the result to `ChartMLChart` via `ChartMLRef`: a
/// database preview under `_remote`, an MCP preview under its source names.
///
/// Note: [`crate::chartml_provider::configured_chartml`] solves the same
/// "register all renderers" problem but returns a [`chartml_leptos::ChartMLRef`]
/// with hooks installed. This helper returns a raw [`chartml_core::ChartML`]
/// so the caller can register an inline data source before wrapping it —
/// that post-construction step doesn't fit the shared-factory model.
pub(super) fn build_remote_chartml(
    sources: impl IntoIterator<Item = (String, chartml_core::data::DataTable)>,
    is_dark: bool,
    components: &[String],
) -> Result<chartml_core::ChartML, String> {
    let colors = kyomi_palette("kyomi", is_dark);
    let theme = kyomi_theme(is_dark);
    let mut chartml_inst = chartml_core::ChartML::new();
    kyomi_chart_theme::register_kyomi_renderers(&mut chartml_inst);
    chartml_inst.register_transform(chartml_datafusion::DataFusionTransform);
    chartml_inst.set_default_palette(colors);
    chartml_inst.set_theme(theme);
    kyomi_chartml_document::register_chartml_components(&mut chartml_inst, components)?;
    for (name, table) in sources {
        chartml_inst.register_source(&name, table);
    }
    Ok(chartml_inst)
}

// ─── Helper: rewrite YAML spec to use _remote data source ──────────────────

/// Rewrites a ChartML YAML spec to reference the named `_remote` source
/// instead of a datasource + SQL query. This is the same pattern used by
/// `ChartBlock` in `markdown_renderer.rs`.
fn rewrite_spec_for_remote(yaml: &str) -> String {
    match serde_yaml::from_str::<serde_json::Value>(yaml) {
        Ok(mut val) => {
            let doc = if let Some(arr) = val.as_array_mut() {
                arr.first_mut()
            } else {
                Some(&mut val)
            };
            if let Some(doc) = doc
                && let Some(obj) = doc.as_object_mut()
            {
                obj.insert(
                    "data".to_string(),
                    serde_json::Value::String("_remote".to_string()),
                );
            }
            serde_yaml::to_string(&val).unwrap_or_else(|_| yaml.to_string())
        }
        Err(_) => yaml.to_string(),
    }
}

fn chart_setup_error(error: String) -> AnyView {
    view! {
        <div class="flex items-center justify-center h-full">
            <div class="text-center px-4">
                <p class="text-sm text-error-foreground mb-1">"Chart setup error"</p>
                <p class="text-xs text-muted-foreground">{error}</p>
            </div>
        </div>
    }
    .into_any()
}

fn preview_failure(error: String) -> AnyView {
    view! {
        <div class="flex items-center justify-center h-full">
            <div class="text-center px-4">
                <p class="text-sm text-error-foreground mb-1">"Preview Error"</p>
                <p class="text-xs text-muted-foreground">{error}</p>
            </div>
        </div>
    }
    .into_any()
}

// ─── Chart Preview component ──────────────────────────────────────────────

/// Renders a live chart preview using `ChartMLChart`.
#[component]
fn ChartPreview(
    #[prop(into)] spec: String,
    chartml: chartml_leptos::ChartMLRef,
    /// The failures of `chartml`'s `mcp` provider.
    mcp_failures: McpFailures,
) -> impl IntoView {
    #[cfg(target_arch = "wasm32")]
    {
        use crate::chartml_mcp_provider::mcp_error_view;
        use chartml_leptos::ChartMLChart;

        view! {
            <ChartMLChart spec=Signal::stored(spec) chartml=chartml error_view=mcp_error_view(mcp_failures) />
        }
        .into_any()
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = spec;
        let _ = chartml;
        let _ = mcp_failures;
        view! {
            <div class="flex items-center justify-center h-full text-muted-foreground text-sm">
                "Chart preview loading..."
            </div>
        }
        .into_any()
    }
}

// ─── YAML Editor Section ────────────────────────────────────────────────────

/// Renders a kode-leptos CodeEditor in YAML mode for the YAML sub-tab.
#[component]
fn YamlEditorSection(
    content: Signal<String>,
    on_change: Arc<dyn Fn(String) + Send + Sync>,
) -> impl IntoView {
    #[cfg(target_arch = "wasm32")]
    {
        use kode_leptos::{CodeEditor, Language};
        let theme = crate::pages::sql_editor::code_editor::use_editor_theme();

        view! {
            <div class="min-h-[200px] border-t border-border overflow-hidden" style="height: calc(100vh - 280px);">
                <CodeEditor
                    language=Signal::stored(Language::new_static("yaml"))
                    content=content
                    theme=theme
                    on_change=on_change
                />
            </div>
        }
        .into_any()
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = content;
        let _ = on_change;

        view! {
            <div class="h-full min-h-[400px] bg-muted rounded-md p-4 flex items-center justify-center text-muted-foreground text-sm">
                "Loading ChartML editor..."
            </div>
        }
        .into_any()
    }
}

// ─── Chart Copilot ──────────────────────────────────────────────────────────

/// Chart Builder Copilot — inline AI chat for editing charts.
///
/// Delegates to the shared [`CopilotChat`] component with chart-builder-specific
/// configuration: `context_type = "chart_builder_copilot"`, chart YAML context,
/// and a `chart_update` custom WS event handler that applies AI-generated specs.
///
/// Rendered inline as tab content (no sidebar chrome).
#[component]
fn ChartCopilot(
    /// Current chart YAML — sent as context with each message.
    #[prop(into)]
    chart_yaml: Signal<String>,
    /// Callback when the AI updates the chart spec.
    on_chart_update: Callback<String>,
) -> impl IntoView {
    let on_custom = Callback::new(move |(_event_name, data): (String, serde_json::Value)| {
        if let Some(content) = data.get("content").and_then(|v| v.as_str()) {
            on_chart_update.run(content.to_string());
        }
    });

    view! {
        <CopilotChat
            context_type="chart_builder_copilot"
            context_content=chart_yaml
            context_label="Chart Content"
            placeholder="Ask about your chart..."
            empty_icon=Arc::new(|| view! { <Icon icon=phosphor_leptos::SPARKLE weight=IconWeight::Duotone size="64px" /> }.into_any())
            empty_title="Ask me anything about your chart!"
            empty_description="I can help you change chart types, adjust styling, or fix configuration issues."
            custom_ws_events=vec!["chart_update".to_string()]
            on_custom_ws_event=on_custom
        />
    }
}

#[cfg(test)]
mod type_switch_tests {
    use super::*;

    const BAR_WITH_EVERY_SETTING: &str = "type: chart\nversion: 1\ntitle: Revenue\n\
        visualize:\n  type: bar\n  columns: region\n  orientation: horizontal\n  mode: stacked\n\
        \x20 rows:\n  - field: revenue\n    mark: line\n    label: Revenue\n  - cost\n";

    fn switched(new_type: &str) -> Value {
        let mut ast: Value = serde_yaml::from_str(BAR_WITH_EVERY_SETTING).expect("parses");
        assert!(ast_set_chart_type(&mut ast, new_type));
        ast
    }

    fn visualize_json(ast: &Value) -> serde_json::Value {
        serde_json::to_value(ast.get("visualize").expect("visualize")).expect("json")
    }

    /// The builder's type select is the shared cleanup: the same `visualize`
    /// block `kyomi_chart_theme::switch_visualize_type` gives (what the MCP chart
    /// app and a dashboard produce), including a table's `columns`.
    #[test]
    fn the_builder_switch_is_the_shared_cleanup() {
        for new_type in ["line", "area", "table", "metric"] {
            let original: Value = serde_yaml::from_str(BAR_WITH_EVERY_SETTING).expect("parses");
            let serde_json::Value::Object(mut expected) = visualize_json(&original) else {
                panic!("visualize is not a map")
            };
            kyomi_chart_theme::switch_visualize_type(&mut expected, "bar", new_type);
            assert_eq!(
                visualize_json(&switched(new_type)),
                serde_json::Value::Object(expected),
                "bar -> {new_type}"
            );
        }
    }

    /// After a switch the series list is re-derived from the AST: a bar chart's
    /// two series are gone from a table's `visualize` (the builder shows one
    /// blank row), and a metric switched back to a chart has its single row.
    #[test]
    fn the_series_list_follows_the_switched_ast() {
        let table = switched("table");
        let blank = visual_series_from_ast(&table);
        assert_eq!(blank.len(), 1);
        assert!(blank[0].y_field.is_empty());
        let mut metric = switched("metric");
        assert!(ast_set_chart_type(&mut metric, "bar"));
        let fields: Vec<String> = visual_series_from_ast(&metric).into_iter().map(|s| s.y_field).collect();
        assert_eq!(fields, ["revenue"]);
    }

    /// The author's key order survives: the keys that stay are where they were
    /// written, outside `visualize` too.
    #[test]
    fn the_builder_switch_keeps_the_key_order() {
        let ast = switched("line");
        let keys: Vec<&str> = ast.as_mapping().expect("mapping").keys().filter_map(Value::as_str).collect();
        assert_eq!(keys, ["type", "version", "title", "visualize"]);
        let viz_keys: Vec<&str> = ast["visualize"].as_mapping().expect("mapping").keys().filter_map(Value::as_str).collect();
        assert_eq!(viz_keys, ["type", "columns", "rows"]);
        assert_eq!(serialize_ast(&ast).matches("mark").count(), 0);
    }

    /// A `visualize` block that cannot be switched is reported, not ignored, and
    /// is left as it was.
    #[test]
    fn a_visualize_with_a_non_text_key_is_reported_and_left_alone() {
        let mut ast: Value = serde_yaml::from_str("type: chart\nvisualize:\n  type: bar\n  1: x\n").expect("parses");
        let before = ast.clone();
        assert!(!ast_set_chart_type(&mut ast, "line"));
        assert_eq!(ast, before);
    }
}

#[cfg(test)]
mod mcp_chart_tests {
    use super::*;

    const MCP: &str = "type: chart\nversion: 1\n# open issues\ndata:\n  mcp: trakkt\n  \
        tool: list_issues\n  arguments: { state: open }\n  result: { format: records }\n\
        visualize:\n  type: table\n";
    const JOINED: &str = "type: chart\nversion: 1\ndata:\n  issues:\n    mcp: trakkt\n    \
        tool: list_issues\n    result: { format: records }\n  teams:\n    datasource: db\n    \
        query: SELECT 1\nvisualize:\n  type: table\n";

    #[test]
    fn mcp_sources_are_found_alone_and_among_named_ones() {
        for yaml in [MCP, JOINED, &format!("- {}", MCP.replace('\n', "\n  "))] {
            assert!(ast_uses_mcp(&initial_ast(Some(yaml))), "{yaml}");
        }
        for yaml in [
            "data:\n  datasource: db\n  query: SELECT 1\n",
            "data: issues\n",
            "data:\n  mcp:\n    datasource: db\n    query: SELECT 1\n",
        ] {
            assert!(!ast_uses_mcp(&initial_ast(Some(yaml))), "{yaml}");
        }
    }

    #[test]
    fn only_an_unchanged_mcp_chart_keeps_its_text() {
        let opened = initial_ast(Some(MCP));
        assert!(is_untouched_mcp_chart(&opened, Some(MCP)));

        let mut retitled = opened.clone();
        ast_set_title(&mut retitled, "Issues");
        assert!(!is_untouched_mcp_chart(&retitled, Some(MCP)));
        assert_eq!(retitled.get("data"), opened.get("data"));
        assert_eq!(ast_get_datasource(&retitled), "");

        let reordered = MCP.replace(
            "  mcp: trakkt\n  tool: list_issues\n",
            "  tool: list_issues\n  mcp: trakkt\n",
        );
        assert_ne!(reordered, MCP);
        assert!(!is_untouched_mcp_chart(&initial_ast(Some(&reordered)), Some(MCP)));

        // Nothing was opened, or the chart reads from a database.
        assert!(!is_untouched_mcp_chart(&opened, None));
        let database = "type: chart\ndata:\n  datasource: db\n  query: SELECT 1\n";
        assert!(!is_untouched_mcp_chart(&initial_ast(Some(database)), Some(database)));
    }
}
