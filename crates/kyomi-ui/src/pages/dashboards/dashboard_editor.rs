// SPDX-License-Identifier: AGPL-3.0-or-later

//! Dashboard editor page — two-panel editor with live preview.
//!
//! Route: `/dashboard/:id/edit` (existing) or `/dashboard/new/edit` (create)
//!
//! Layout:
//! ```text
//! ┌──────────────────────────────────────────────────────────────────────────────────┐
//! │ ← Dashboard │ Title │ Source/Visual │ Chart │ Link │ Unsaved │ Copilot │ History │ Save │
//! ├──────────────────────────────┬───────────────────────────────────────────────────┤
//! │                              │                                  │
//! │   Kode Editor                │   Live Preview                   │
//! │   (language=markdown)        │   (MarkdownRenderer)             │
//! │                              │                                  │
//! └──────────────────────────────┴──────────────────────────────────┘
//! ```
//!
//! - Source mode: left = `CodeEditor`, right = debounced `MarkdownRenderer`
//! - Visual mode: full-width `WysiwygEditor` (rich-text WYSIWYG markdown editing)
//! - History panel via `HistoryPanel` component
//! - Cmd/Ctrl+S keyboard shortcut for save
//! - `beforeunload` warning when unsaved changes exist

use std::sync::Arc;
#[cfg(any(target_arch = "wasm32", test))]
use std::sync::OnceLock;

use leptos::prelude::*;
use phosphor_leptos::Icon;
use leptos_router::hooks::use_params_map;

use crate::components::chat::BeforeSendHook;
use kyomi_chartml_document::split_chartml_block;
use crate::components::dashboard::{
    ChartBuilderModal, ChartInfoModal, CopilotSidebar, HistoryPanel,
    InsertDashboardLinkModal, MarkdownRenderer,
    markdown_renderer::{document_component_yamls, splice_chartml_item},
};
#[cfg(target_arch = "wasm32")]
use crate::components::dashboard::{
    markdown_renderer::{set_chart_height, set_col_span, switch_chart_item_type},
};
#[cfg(target_arch = "wasm32")]
use crate::components::toast::toast_error;
use crate::components::{Alert, AlertDescription, AlertTitle, AlertVariant, Button, ButtonLink, ButtonSize, ButtonVariant, DetailPageSkeleton, ToggleButton, Spinner};
use crate::server_fns::context::UserContext;
use crate::server_fns::dashboards::{create_editor_dashboard, get_dashboard, update_dashboard};

#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorSnapshot {
    title: String,
    content: String,
}

impl EditorSnapshot {
    fn new(title: String, content: String) -> Self { Self { title, content } }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RemoteDecision {
    Unchanged,
    Apply,
    Conflict,
}

fn reconcile_remote(saved: &EditorSnapshot, draft: &EditorSnapshot, remote: &EditorSnapshot) -> RemoteDecision {
    if remote == saved { RemoteDecision::Unchanged }
    else if draft == saved || draft == remote { RemoteDecision::Apply }
    else { RemoteDecision::Conflict }
}

fn reconciled_hash(decision: &RemoteDecision, held_hash: Option<String>, remote_hash: Option<String>) -> Option<String> {
    match decision {
        RemoteDecision::Conflict => held_hash,
        RemoteDecision::Unchanged | RemoteDecision::Apply => remote_hash,
    }
}

// A remote saved version adopted while the save was in flight is newer than
// this response. Keep that baseline; never attach its hash to older bytes.
fn should_adopt_save(current_generation: u64, dispatched_generation: u64, current: &EditorSnapshot, saved: &EditorSnapshot) -> bool {
    current_generation == dispatched_generation || current == saved
}

// A read started before this save committed must never restore older bytes.
// Re-read if an outstanding refresh or conflict still needs reconciliation.
fn invalidate_refresh_after_save(
    set_generation: WriteSignal<u64>,
    pending: ReadSignal<bool>,
    set_pending: WriteSignal<bool>,
    has_conflict: bool,
) -> bool {
    let needs_refresh = pending.try_get_untracked().unwrap_or(false) || has_conflict;
    set_generation.try_update(|generation| *generation += 1);
    set_pending.try_set(false);
    needs_refresh
}

/// One read of the saved document. A refresh is marked pending, which blocks
/// writes, before this returns. The future answers `None`, leaving the mark,
/// when a later read or a save replaced this one or the editor moved to
/// another document; otherwise it clears the mark and answers what was read.
/// `None` when the editor is gone.
fn refresh_read<F: Future>(
    set_pending: WriteSignal<bool>,
    set_generation: WriteSignal<u64>,
    generation: ReadSignal<u64>,
    same_document: impl FnOnce() -> bool,
    read: F,
) -> Option<impl Future<Output = Option<F::Output>>> {
    // `try_set` hands the value back only when the signal is gone.
    if set_pending.try_set(true).is_some() { return None; }
    set_generation.try_update(|generation| *generation += 1)?;
    let started = generation.try_get_untracked()?;
    Some(async move {
        let result = read.await;
        if generation.try_get_untracked() != Some(started) || !same_document() { return None; }
        set_pending.try_set(false);
        Some(result)
    })
}

#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PersistedEvent { Updated, Deleted }

#[cfg(any(target_arch = "wasm32", test))]
fn persisted_document_event(data: &serde_json::Value, current_id: &str) -> Option<PersistedEvent> {
    if data.get("entity_id")?.as_str()? != current_id { return None; }
    match data.get("entity_type")?.as_str()? {
        kyomi_types::sync::entity_types::DASHBOARD | kyomi_types::sync::entity_types::KNOWLEDGE => {}
        _ => return None,
    }
    match data.get("action")?.as_str()? {
        "insert" | "update" => Some(PersistedEvent::Updated),
        "delete" => Some(PersistedEvent::Deleted),
        _ => None,
    }
}

#[cfg(test)]
mod reconciliation_tests {
    use super::*;

    #[test]
    fn clean_buffer_accepts_persisted_update() {
        let saved = EditorSnapshot::new("Old".into(), "before".into());
        let latest = EditorSnapshot::new("New".into(), "after".into());
        assert_eq!(reconcile_remote(&saved, &saved, &latest), RemoteDecision::Apply);
    }

    #[test]
    fn dirty_title_or_content_requires_explicit_resolution() {
        let saved = EditorSnapshot::new("Old".into(), "before".into());
        let latest = EditorSnapshot::new("New".into(), "after".into());
        for draft in [
            EditorSnapshot::new("Draft".into(), "before".into()),
            EditorSnapshot::new("Old".into(), "draft content".into()),
        ] {
            assert_eq!(reconcile_remote(&saved, &draft, &latest), RemoteDecision::Conflict);
        }
    }

    #[test]
    fn own_persisted_version_acknowledges_draft_without_conflict() {
        let saved = EditorSnapshot::new("Old".into(), "before".into());
        let draft = EditorSnapshot::new("Mine".into(), "after".into());
        assert_eq!(reconcile_remote(&saved, &draft, &draft), RemoteDecision::Apply);
        assert_eq!(reconcile_remote(&saved, &draft, &saved), RemoteDecision::Unchanged);
    }

    #[test]
    fn remote_hash_is_adopted_only_with_the_saved_snapshot() {
        let saved = EditorSnapshot::new("Title".into(), "before".into());
        let remote = EditorSnapshot::new("Title".into(), "copilot write".into());
        let draft = EditorSnapshot::new("Title".into(), "typed locally".into());
        let held = Some("old hash".to_string());
        let latest = Some("remote hash".to_string());
        let conflict = reconcile_remote(&saved, &draft, &remote);
        assert_eq!(conflict, RemoteDecision::Conflict);
        assert_eq!(reconciled_hash(&conflict, held.clone(), latest.clone()), held);
        let applied = reconcile_remote(&saved, &saved, &remote);
        assert_eq!(reconciled_hash(&applied, held, latest.clone()), latest);
    }

    #[test]
    fn save_response_preserves_a_newer_adopted_remote_baseline() {
        let before = EditorSnapshot::new("Before".into(), "content".into());
        let saved = EditorSnapshot::new("Saved".into(), "content".into());
        let newer = EditorSnapshot::new("Newer remote title".into(), "content".into());
        assert!(should_adopt_save(0, 0, &before, &saved));
        assert!(should_adopt_save(1, 0, &saved, &saved));
        assert!(!should_adopt_save(2, 0, &newer, &saved), "same content hash must not undo a newer title");
    }

    #[test]
    fn save_invalidates_an_older_in_flight_read_before_refreshing() {
        let owner = Owner::new();
        owner.with(|| {
            let (generation, set_generation) = signal(7u64);
            let (pending, set_pending) = signal(true);
            let earlier_read = generation.get_untracked();
            assert!(invalidate_refresh_after_save(set_generation, pending, set_pending, false));
            assert_ne!(generation.get_untracked(), earlier_read, "the old response fails the refresh generation gate");
            assert!(!pending.get_untracked());
            assert!(!invalidate_refresh_after_save(set_generation, pending, set_pending, false));
            assert!(invalidate_refresh_after_save(set_generation, pending, set_pending, true), "a pending conflict must be reconsidered against the committed baseline");
        });
    }

    #[tokio::test]
    async fn a_refresh_reads_the_saved_document_and_then_unblocks_writes() {
        let owner = Owner::new();
        owner.set();
        let (generation, set_generation) = signal(0u64);
        let (pending, set_pending) = signal(false);
        let start = |answer: &'static str| {
            refresh_read(set_pending, set_generation, generation, || true, async move { answer })
        };

        let read = start("saved").expect("the document is read");
        assert!(pending.get_untracked(), "writes are blocked while it loads");
        assert_eq!(read.await, Some("saved"));
        assert!(!pending.get_untracked(), "and unblocked once it has");

        let older = start("older").expect("read");
        let newer = start("newer").expect("read");
        assert_eq!(older.await, None, "a replaced read is dropped");
        assert!(pending.get_untracked(), "the newer read is still out");
        assert_eq!(newer.await, Some("newer"));
        assert!(!pending.get_untracked());

        let saved_over = start("stale").expect("read");
        invalidate_refresh_after_save(set_generation, pending, set_pending, false);
        assert_eq!(saved_over.await, None, "a save replaces the read");
        assert!(!pending.get_untracked());

        let elsewhere = refresh_read(set_pending, set_generation, generation, || false, async {})
            .expect("read");
        assert_eq!(elsewhere.await, None, "another document is open by now");

        owner.cleanup();
        assert!(start("gone").is_none(), "nothing is read for an editor that is gone");
    }

    #[test]
    fn persisted_sync_routes_only_the_open_dashboard_or_knowledge_document() {
        for entity_type in ["dashboard", "knowledge"] {
            let event = serde_json::json!({"entity_id": "open", "entity_type": entity_type, "action": "update"});
            assert_eq!(persisted_document_event(&event, "open"), Some(PersistedEvent::Updated));
            assert_eq!(persisted_document_event(&event, "other"), None);
        }
        let deleted = serde_json::json!({"entity_id": "open", "entity_type": "knowledge", "action": "delete"});
        assert_eq!(persisted_document_event(&deleted, "open"), Some(PersistedEvent::Deleted));
        let unrelated = serde_json::json!({"entity_id": "open", "entity_type": "watch", "action": "update"});
        assert_eq!(persisted_document_event(&unrelated, "open"), None);
    }
}

// ─── Editor mode ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq)]
enum EditorMode {
    Source,
    Visual,
}

/// Find the index of the ```chartml fence in `source` whose inner content
/// matches `block_content` (byte-exact after trim). Returns `None` if no
/// match is found.
///
/// Used by the chart-edit event listener to translate a Visual-mode chart
/// click back to a (block_index, array_index) pair — the Visual extension
/// can't count fences itself because it only sees one block's content at a
/// time, so it ships the full block content as a fingerprint and we scan
/// the source here.
///
/// Gated to `target_arch = "wasm32"` (where the event listener lives) plus
/// `test` (for the focused unit tests below) — the server-side build has no
/// event listeners and would otherwise flag this as dead code.
/// Returns the compiled chartml fence regex, initialising on first call.
///
/// Shared static to avoid recompiling `(?s)```chartml\s*\n(.*?)``` ` on every
/// call to `find_chartml_block_index` and every event-handler invocation.
/// Static OnceLock avoids recompiling on every call.
#[cfg(any(target_arch = "wasm32", test))]
fn chartml_fence_regex() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(r"(?s)```chartml\s*\n(.*?)```")
            .expect("chartml fence regex is valid")
    })
}

#[cfg(any(target_arch = "wasm32", test))]
fn find_chartml_block_index(source: &str, block_content: &str) -> Option<usize> {
    let re = chartml_fence_regex();
    let target = block_content.trim();
    for (idx, cap) in re.captures_iter(source).enumerate() {
        let inner = cap.get(1).map_or("", |m| m.as_str()).trim();
        if inner == target {
            return Some(idx);
        }
    }
    None
}

// ─── Top-level page component ────────────────────────────────────────────────

/// Dashboard editor page.
///
/// Extracts `:id` from URL params. If `id == "new"`, starts with an empty
/// editor and creates the dashboard on first save. Otherwise fetches the
/// existing dashboard and loads it into the editor.
#[component]
pub fn DashboardEditorPage() -> impl IntoView {
    // The ChartML 6.0 resolver's KyomiDatasourceProvider + per-workspace
    // IndexedDB cache backend are wired by `DashboardChartProviders` (around
    // the inline `MarkdownRenderer` preview in `DashboardEditorInner`) once
    // the workspace id is known. We can't call `provide_context` here
    // because the workspace id loads asynchronously via the user-context
    // resource. Same pattern as the viewer.

    let params = use_params_map();
    let dashboard_id = Memo::new(move |_| params.get().get("id").unwrap_or_default());

    let is_new = Memo::new(move |_| dashboard_id.get() == "new");

    let location = leptos_router::hooks::use_location();
    let is_knowledge = Memo::new(move |_| location.pathname.get().starts_with("/knowledge"));

    // Resource created at component level, keyed on dashboard_id
    let dashboard_resource = Resource::new(
        move || dashboard_id.get(),
        get_dashboard,
    );

    view! {
        {move || {
            if is_new.get() {
                // New dashboard / document: skip fetch, go straight to the editor.
                // Title placeholder is noun-specific so the user sees the right word.
                let initial_title = if is_knowledge.get() { "Untitled Document" } else { "Untitled Dashboard" };
                view! {
                    <DashboardEditorInner
                        dashboard_id=None
                        initial_title=initial_title.to_string()
                        initial_content=String::new()
                        initial_content_hash=None
                    />
                }
                .into_any()
            } else {
                // Existing dashboard: fetch then render
                view! {
                    <Transition fallback=move || view! { <DetailPageSkeleton /> }>
                        {move || Suspend::new(async move {
                            match dashboard_resource.await {
                                Err(e) => {
                                    view! {
                                        <div class="flex h-full items-center justify-center bg-background">
                                            <div class="text-center">
                                                <h2 class="text-lg font-semibold text-foreground mb-4">
                                                    {if is_knowledge.get() { "Knowledge Document Not Found" } else { "Dashboard Not Found" }}
                                                </h2>
                                                <p class="text-muted-foreground mb-6">{e.to_string()}</p>
                                                <ButtonLink href=(if is_knowledge.get() { "/knowledge" } else { "/dashboards" }).to_string()>
                                                    {if is_knowledge.get() { "Back to Knowledge" } else { "Back to Dashboards" }}
                                                </ButtonLink>
                                            </div>
                                        </div>
                                    }
                                    .into_any()
                                }
                                Ok(dashboard) => {
                                    view! {
                                        <DashboardEditorInner
                                            dashboard_id=Some(dashboard.dashboard_id.clone())
                                            initial_title=dashboard.title.clone()
                                            initial_content=dashboard.content.clone()
                                            initial_content_hash=dashboard.content_hash.clone()
                                        />
                                    }
                                    .into_any()
                                }
                            }
                        })}
                    </Transition>
                }
                .into_any()
            }
        }}
    }
}

// ─── Inner editor component ──────────────────────────────────────────────────

/// Inner editor component — rendered once data is available.
///
/// Owns all editor state: title, content, mode, unsaved tracking, save logic,
/// history panel integration, keyboard shortcuts, and beforeunload guard.
/// Source/Visual mode toggle pill — rendered inside the editor area, not the header.
/// Matches React's `modeToggle` which appears in the toolbar row.
fn editor_mode_toggle(mode: ReadSignal<EditorMode>, set_mode: WriteSignal<EditorMode>) -> impl IntoView {
    view! {
        <div class="flex items-center bg-muted rounded-md p-0.5 flex-shrink-0 font-sans">
            <button
                class=move || {
                    let base = "px-1.5 sm:px-2 py-1 text-xs font-medium rounded-md transition-colors flex items-center gap-1";
                    if mode.get() == EditorMode::Source {
                        format!("{base} bg-card text-foreground shadow-sm")
                    } else {
                        format!("{base} text-muted-foreground hover:text-foreground")
                    }
                }
                on:click=move |_| set_mode.set(EditorMode::Source)
                aria-label="Source editor"
            >
                <Icon icon=phosphor_leptos::CODE attr:class="w-3.5 h-3.5" />
                <span class="hidden sm:inline">"Source"</span>
            </button>
            <button
                class=move || {
                    let base = "px-1.5 sm:px-2 py-1 text-xs font-medium rounded-md transition-colors flex items-center gap-1";
                    if mode.get() == EditorMode::Visual {
                        format!("{base} bg-card text-foreground shadow-sm")
                    } else {
                        format!("{base} text-muted-foreground hover:text-foreground")
                    }
                }
                on:click=move |_| set_mode.set(EditorMode::Visual)
                aria-label="Visual editor"
            >
                <Icon icon=phosphor_leptos::EYE attr:class="w-3.5 h-3.5" />
                <span class="hidden sm:inline">"Visual"</span>
            </button>
        </div>
    }
}

#[component]
fn DashboardEditorInner(
    /// `None` for new dashboards, `Some(id)` for existing.
    dashboard_id: Option<String>,
    initial_title: String,
    initial_content: String,
    initial_content_hash: Option<String>,
) -> impl IntoView {
    // This page is mounted at both /dashboard/:id/edit and /knowledge/:id/edit.
    // Derive section-specific labels and URL bases from the current pathname
    // so back/save navigation stays inside the right section.
    let location = leptos_router::hooks::use_location();
    let is_knowledge = Memo::new(move |_| location.pathname.get().starts_with("/knowledge"));
    let list_href = move || if is_knowledge.get() { "/knowledge" } else { "/dashboards" };
    let base_path = move || if is_knowledge.get() { "/knowledge" } else { "/dashboard" };

    // ── Core signals ─────────────────────────────────────────────────────
    let (title, set_title) = signal(initial_title.clone());
    let (editor_content, set_editor_content) = signal(initial_content.clone());
    let (preview_content, set_preview_content) = signal(initial_content.clone());
    let (original_title, set_original_title) = signal(initial_title);
    let (original_content, set_original_content) = signal(initial_content);
    let (content_hash, set_content_hash) = signal(initial_content_hash);
    let (baseline_generation, set_baseline_generation) = signal(0u64);

    // ── Dashboard ID signal (updated after create) ───────────────────────
    let (current_dashboard_id, set_current_dashboard_id) =
        signal(dashboard_id.clone());

    // ── Editor mode ──────────────────────────────────────────────────────
    let (mode, set_mode) = signal(EditorMode::Visual);

    // ── Save state ───────────────────────────────────────────────────────
    let (save_error, set_save_error) = signal(Option::<String>::None);
    let (save_success, set_save_success) = signal(false);
    let (remote_conflict, set_remote_conflict) = signal(Option::<(EditorSnapshot, Option<String>)>::None);
    let (retained_draft, set_retained_draft) = signal(Option::<EditorSnapshot>::None);
    let (refresh_error, set_refresh_error) = signal(Option::<String>::None);
    let (refresh_pending, set_refresh_pending) = signal(false);
    let (remote_deleted, set_remote_deleted) = signal(false);
    let (refresh_generation, set_refresh_generation) = signal(0u64);
    let (history_revision, set_history_revision) = signal(0u64);
    let (pending_snapshot, set_pending_snapshot) = signal(Option::<EditorSnapshot>::None);

    // ── History panel ────────────────────────────────────────────────────
    let (history_open, set_history_open) = signal(false);
    let (history_preview_content, set_history_preview_content) =
        signal(Option::<String>::None);

    // ── Chart builder modal ──────────────────────────────────────────────
    let (chart_builder_open, set_chart_builder_open) = signal(false);
    let (edit_chart_yaml, set_edit_chart_yaml) = signal(Option::<String>::None);
    // Target of an in-progress edit: `(block_index, array_index)` of the
    // chartml fence + item within it that the user clicked. `None` means the
    // chart builder is in "add new chart" mode (append at end of source).
    // Source of truth for the save-back logic in `insert_cb` below.
    let (edit_chart_target, set_edit_chart_target) =
        signal(Option::<(usize, usize)>::None);
    // Document-scoped ChartML components (`type: style`, `config`) from the
    // source at the moment the chart builder opens, passed to its preview
    // ChartML instances so named styles resolve there.
    let (edit_chart_components, set_edit_chart_components) = signal(Vec::<String>::new());

    // ── Insert link modal ────────────────────────────────────────────────
    let (insert_link_open, set_insert_link_open) = signal(false);

    // ── Chart info modal ────────────────────────────────────────────────
    let (chart_info_open, set_chart_info_open) = signal(false);
    let (chart_info_yaml, set_chart_info_yaml) = signal(String::new());

    // ── Inject content at cursor (used by modals to insert at cursor position) ──
    let inject = RwSignal::new(Option::<kode_leptos::InjectCommand>::None);

    // ── Copilot sidebar ──────────────────────────────────────────────────
    let (copilot_open, set_copilot_open) = signal(false);

    // ── User context (for chart palette) ────────────────────────────────
    // Provided by the parent Layout.
    let user_ctx_resource =
        expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();
    let chart_palette = Memo::new(move |_| {
        user_ctx_resource
            .get()
            .and_then(|r| r.ok())
            .map(|ctx| ctx.chart_palette)
    });
    // Workspace UUID for the ChartML 6.0 provider + IndexedDB cache. Falls
    // back to "default" for single-tenant deployments where the user context
    // has no workspace_id (matches the viewer's fallback). See
    // [`crate::chartml_provider::DashboardChartProviders`] for wiring details.
    let workspace_id = Memo::new(move |_| {
        user_ctx_resource
            .get()
            .and_then(|r| r.ok())
            .and_then(|ctx| ctx.workspace_id)
            .unwrap_or_else(|| "default".to_string())
    });

    // ── Unsaved changes (derived) ────────────────────────────────────────
    let has_unsaved_changes = Memo::new(move |_| {
        title.get() != original_title.get()
            || editor_content.get() != original_content.get()
    });
    let writes_blocked = Memo::new(move |_| {
        remote_conflict.try_get().flatten().is_some() || refresh_error.try_get().flatten().is_some()
            || refresh_pending.try_get().unwrap_or(true) || remote_deleted.try_get().unwrap_or(true)
    });

    // ── Debounced preview update (500ms) ─────────────────────────────────
    #[cfg(target_arch = "wasm32")]
    let debounce_handle: StoredValue<
        Option<send_wrapper::SendWrapper<gloo_timers::callback::Timeout>>,
    > = StoredValue::new(None);

    let on_editor_change = Arc::new(move |text: String| {
        set_save_error.set(None);
        set_editor_content.set(text.clone());

        #[cfg(target_arch = "wasm32")]
        {
            use send_wrapper::SendWrapper;

            let preview_text = text;
            // Cancel any pending timeout
            debounce_handle.update_value(|h| {
                drop(h.take());
            });

            let handle = gloo_timers::callback::Timeout::new(500, move || {
                set_preview_content.try_set(preview_text);
            });

            debounce_handle.set_value(Some(SendWrapper::new(handle)));
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            set_preview_content.set(text);
        }
    });

    // Clean up debounce timer on component teardown
    #[cfg(target_arch = "wasm32")]
    on_cleanup(move || {
        debounce_handle.update_value(|h| {
            drop(h.take());
        });
    });

    // WebSocket events carry an identity and action. Read the authoritative
    // saved document, then reconcile against the current buffer. The
    // generation prevents a slower earlier read from winning.
    let refresh_remote = move || {
        let Some(did) = current_dashboard_id.try_get_untracked().flatten() else { return; };
        let id = did.clone();
        let Some(read) = refresh_read(
            set_refresh_pending,
            set_refresh_generation,
            refresh_generation,
            move || current_dashboard_id.try_get_untracked().flatten().as_deref() == Some(id.as_str()),
            get_dashboard(did),
        ) else { return; };
        leptos::task::spawn_local(async move {
            let Some(result) = read.await else { return; };
            match result {
                Ok(dashboard) => {
                    set_refresh_error.try_set(None);
                    set_remote_deleted.try_set(false);
                    set_history_revision.try_update(|n| *n += 1);
                    let (Some(saved_title), Some(saved_content), Some(draft_title), Some(draft_content)) = (
                        original_title.try_get_untracked(), original_content.try_get_untracked(),
                        title.try_get_untracked(), editor_content.try_get_untracked(),
                    ) else { return; };
                    let saved = EditorSnapshot::new(saved_title, saved_content);
                    let draft = EditorSnapshot::new(draft_title, draft_content);
                    let remote_hash = dashboard.content_hash;
                    let remote = EditorSnapshot::new(dashboard.title, dashboard.content);
                    if pending_snapshot.try_get_untracked().flatten().as_ref() == Some(&remote) {
                        set_original_title.try_set(remote.title);
                        set_original_content.try_set(remote.content);
                        set_content_hash.try_set(remote_hash);
                        set_baseline_generation.try_update(|n| *n += 1);
                        set_remote_conflict.try_set(None);
                        return;
                    }
                    let decision = reconcile_remote(&saved, &draft, &remote);
                    set_content_hash.try_set(reconciled_hash(&decision, content_hash.try_get_untracked().flatten(), remote_hash.clone()));
                    match decision {
                        RemoteDecision::Unchanged => {
                            set_remote_conflict.try_set(None);
                        }
                        RemoteDecision::Apply => {
                            #[cfg(target_arch = "wasm32")]
                            debounce_handle.try_update_value(|h| { drop(h.take()); });
                            set_title.try_set(remote.title.clone());
                            set_editor_content.try_set(remote.content.clone());
                            set_preview_content.try_set(remote.content.clone());
                            set_original_title.try_set(remote.title);
                            set_original_content.try_set(remote.content);
                            set_baseline_generation.try_update(|n| *n += 1);
                            set_remote_conflict.try_set(None);
                        }
                        RemoteDecision::Conflict => { set_remote_conflict.try_set(Some((remote, remote_hash))); }
                    }
                }
                Err(e) => {
                    // An unavailable document may have been deleted or access
                    // revoked. Keep the buffer and require a successful Retry.
                    set_refresh_error.try_set(Some(format!("Could not load the latest saved version: {e}")));
                }
            }
        });
    };

    #[cfg(target_arch = "wasm32")]
    {
        use crate::components::chat::websocket_client::{ConnectionState, WebSocketContext};
        if let Some(ws) = use_context::<WebSocketContext>() {
            // Agent dashboard writes send dashboard_update followed by
            // sync_action. Delay the first event briefly so the paired sync
            // event can cancel it; a standalone event still triggers a read.
            let pending_event_refresh: StoredValue<Option<send_wrapper::SendWrapper<gloo_timers::callback::Timeout>>> = StoredValue::new(None);
            let connection_state = ws.connection_state;
            Effect::new(move |_| {
                if connection_state.get() == ConnectionState::Connected {
                    refresh_remote();
                }
            });
            let dashboard_unsubscribe = ws.subscribe("dashboard_update", move |msg| {
                let Some(data) = msg.data.as_ref() else { return; };
                let Some(event_id) = data.get("dashboard_id").and_then(|v| v.as_str()) else { return; };
                if current_dashboard_id.get_untracked().as_deref() != Some(event_id) { return; }
                match data.get("action").and_then(|v| v.as_str()) {
                    Some("updated") => {
                        pending_event_refresh.update_value(|h| { drop(h.take()); });
                        let timeout = gloo_timers::callback::Timeout::new(75, refresh_remote);
                        pending_event_refresh.set_value(Some(send_wrapper::SendWrapper::new(timeout)));
                    }
                    Some("deleted") => {
                        pending_event_refresh.update_value(|h| { drop(h.take()); });
                        set_refresh_generation.update(|n| *n += 1);
                        set_refresh_pending.set(false);
                        set_refresh_error.set(None);
                        set_remote_deleted.set(true);
                        set_remote_conflict.set(None);
                    }
                    _ => {}
                }
            });
            let sync_unsubscribe = ws.subscribe("sync_action", move |msg| {
                let Some(data) = msg.data.as_ref() else { return; };
                let Some(did) = current_dashboard_id.get_untracked() else { return; };
                let Some(event) = persisted_document_event(data, &did) else { return; };
                pending_event_refresh.update_value(|h| { drop(h.take()); });
                match event {
                    PersistedEvent::Updated => refresh_remote(),
                    PersistedEvent::Deleted => {
                        set_refresh_generation.update(|n| *n += 1);
                        set_refresh_pending.set(false);
                        set_refresh_error.set(None);
                        set_remote_deleted.set(true);
                        set_remote_conflict.set(None);
                    }
                }
            });
            let dashboard_unsubscribe = send_wrapper::SendWrapper::new(dashboard_unsubscribe);
            let sync_unsubscribe = send_wrapper::SendWrapper::new(sync_unsubscribe);
            on_cleanup(move || {
                pending_event_refresh.update_value(|h| { drop(h.take()); });
                dashboard_unsubscribe.take()();
                sync_unsubscribe.take()();
            });
        }
    }

    // ── Save Action ──────────────────────────────────────────────────────
    // Capture the expected hash with the submitted text at dispatch.
    // The response carries the exact committed baseline for the next save.
    type SaveEditorInput = (Option<String>, String, String, String, u64);

    let save_action = Action::new(|input: &SaveEditorInput| {
        let (existing_id, title, content, expected_hash, dispatched_generation) = input.clone();
        async move {
            if let Some(did) = existing_id {
                update_dashboard(did, Some(title), Some(content), None, expected_hash.clone())
                    .await
                    .map(|saved| (None::<String>, saved, dispatched_generation))
            } else {
                create_editor_dashboard(title, content).await
                    .map(|(new_id, saved)| (Some(new_id), saved, dispatched_generation))
            }
        }
    });

    Effect::new(move |_| {
        if let Some(result) = save_action.value().get() {
            set_pending_snapshot.set(None);
            match result {
                Ok((maybe_new_id, saved, dispatched_generation)) => {
                    if let Some(new_id) = maybe_new_id {
                        set_current_dashboard_id.set(Some(new_id.clone()));

                        // Update URL without full navigation (WASM only).
                        #[cfg(target_arch = "wasm32")]
                        {
                            let url = format!("{}/{new_id}/edit", base_path());
                            if let Some(window) = web_sys::window() {
                                let _ = window
                                    .history()
                                    .ok()
                                    .and_then(|h| {
                                        h.replace_state_with_url(
                                            &wasm_bindgen::JsValue::NULL,
                                            "",
                                            Some(&url),
                                        )
                                        .ok()
                                    });
                            }
                        }
                    }
                    // A keystroke after dispatch is still an unsaved draft.
                    // Advancing the baseline must not replace that buffer.
                    let current = EditorSnapshot::new(original_title.get_untracked(), original_content.get_untracked());
                    let committed = EditorSnapshot::new(saved.title.clone(), saved.content.clone());
                    if should_adopt_save(baseline_generation.get_untracked(), dispatched_generation, &current, &committed) {
                        set_original_title.set(saved.title);
                        set_original_content.set(saved.content);
                        set_content_hash.set(saved.content_hash);
                        set_baseline_generation.update(|n| *n += 1);
                    }
                    if invalidate_refresh_after_save(set_refresh_generation, refresh_pending, set_refresh_pending, remote_conflict.get_untracked().is_some()) {
                        refresh_remote();
                    }
                    set_save_success.set(true);
                    #[cfg(target_arch = "wasm32")]
                    gloo_timers::callback::Timeout::new(2000, move || {
                        set_save_success.try_set(false);
                    }).forget();
                }
                Err(e) => {
                    set_save_error.set(Some(e.to_string()));
                }
            }
        }
    });

    // ── Save handler ─────────────────────────────────────────────────────
    let trigger_save = move || {
        if writes_blocked.get_untracked() || save_action.pending().get_untracked() || !has_unsaved_changes.get_untracked() {
            return;
        }

        let current_title = title.get_untracked();
        let current_content = editor_content.get_untracked();
        let existing_id = current_dashboard_id.get_untracked();

        set_save_error.set(None);
        set_pending_snapshot.set(Some(EditorSnapshot::new(current_title.trim().to_string(), current_content.clone())));
        save_action.dispatch((existing_id, current_title, current_content, content_hash.get_untracked().unwrap_or_default(), baseline_generation.get_untracked()));
    };

    // Clone for button handler
    let save_on_click = {
        move |_: leptos::ev::MouseEvent| {
            trigger_save();
        }
    };

    // ── Keyboard shortcut: Cmd/Ctrl+S ────────────────────────────────────
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let trigger_save_kb = trigger_save;

        let handler = Closure::<dyn Fn(web_sys::KeyboardEvent)>::new(
            move |ev: web_sys::KeyboardEvent| {
                if ev.key() == "s" && (ev.meta_key() || ev.ctrl_key()) {
                    ev.prevent_default();
                    trigger_save_kb();
                }
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "keydown",
                handler.as_ref().unchecked_ref(),
            );
        }

        // Store for cleanup
        let handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(handler)));

        on_cleanup(move || {
            handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "keydown",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── beforeunload warning ─────────────────────────────────────────────
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let handler = Closure::<dyn Fn(web_sys::BeforeUnloadEvent)>::new(
            move |ev: web_sys::BeforeUnloadEvent| {
                if has_unsaved_changes.get_untracked() {
                    ev.prevent_default();
                    ev.set_return_value("");
                }
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "beforeunload",
                handler.as_ref().unchecked_ref(),
            );
        }

        let handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(handler)));

        on_cleanup(move || {
            handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "beforeunload",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── Chart info event listener (from WYSIWYG extension) ────────────
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let handler = Closure::<dyn Fn(web_sys::CustomEvent)>::new(
            move |ev: web_sys::CustomEvent| {
                if let Some(yaml) = ev.detail().as_string() {
                    set_chart_info_yaml.set(yaml);
                    set_chart_info_open.set(true);
                }
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "chart-info-request",
                handler.as_ref().unchecked_ref(),
            );
        }

        let handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(handler)));

        on_cleanup(move || {
            handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "chart-info-request",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── Chart edit event listener (from WYSIWYG extension + source preview) ──
    // The WYSIWYG ChartMLExtension dispatches `chart-edit-request` with a
    // JSON-stringified payload:
    //   { yaml, block_content, array_index }
    // We resolve `block_index` by scanning the editor source for a ```chartml
    // fence whose inner content matches `block_content` (byte-for-byte after
    // trim), then hand (block_index, array_index) + per-item yaml to the same
    // chart-builder entry point as the source-mode edit button. That keeps
    // one save-back code path for both edit modes — the save logic in
    // `insert_cb` uses `edit_chart_target` regardless of whether the click
    // came from Source mode or Visual mode.
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let handler = Closure::<dyn Fn(web_sys::CustomEvent)>::new(
            move |ev: web_sys::CustomEvent| {
                let Some(detail) = ev.detail().as_string() else { return; };
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(&detail) else { return; };
                let Some(yaml) = payload.get("yaml").and_then(|v| v.as_str()) else { return; };
                let Some(array_index) = payload
                    .get("array_index")
                    .and_then(|v| v.as_u64()) else { return; };
                let block_content = payload
                    .get("block_content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let array_index = array_index as usize;
                let source = editor_content.get_untracked();
                // Resolve which ```chartml fence in the editor source this
                // came from by matching the full block content. If we can't
                // identify the block (e.g. the user edited the source after
                // rendering the WYSIWYG view), fall through with
                // `edit_chart_target = None` so save-back appends rather
                // than corrupting an unrelated block via a wrong splice.
                let block_index = find_chartml_block_index(&source, block_content);
                set_edit_chart_components.set(document_component_yamls(&source));
                set_edit_chart_yaml.set(Some(yaml.trim().to_string()));
                set_edit_chart_target
                    .set(block_index.map(|bi| (bi, array_index)));
                set_chart_builder_open.set(true);
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "chart-edit-request",
                handler.as_ref().unchecked_ref(),
            );
        }

        let handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(handler)));

        on_cleanup(move || {
            handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "chart-edit-request",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── Chart type-change event listener (from WYSIWYG extension) ────────
    // The WYSIWYG ChartMLExtension dispatches `chart-type-change-request` when
    // the user picks a new chart type from the header bar dropdown. Unlike
    // chart-edit-request (which opens ChartBuilderModal), this directly mutates
    // the `visualize.type` field in the source YAML so the change is staged for
    // the next Save without opening any modal.
    //
    // Payload: { yaml, block_content, array_index, new_type }
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let type_change_handler = Closure::<dyn Fn(web_sys::CustomEvent)>::new(
            move |ev: web_sys::CustomEvent| {
                let Some(detail) = ev.detail().as_string() else { return; };
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(&detail) else { return; };
                let Some(yaml) = payload.get("yaml").and_then(|v| v.as_str()) else { return; };
                let Some(new_type) = payload.get("new_type").and_then(|v| v.as_str()) else { return; };
                let Some(array_index) = payload
                    .get("array_index")
                    .and_then(|v| v.as_u64()) else { return; };
                let block_content = payload
                    .get("block_content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let array_index = array_index as usize;

                // Save the chart as it now shows: the new type with the fields it
                // needs (a metric's `value`, a table's `columns`), so it still
                // renders after a reload. Only `visualize` is rewritten.
                let Some(updated_yaml) = switch_chart_item_type(yaml, new_type) else {
                    toast_error("Cannot switch the chart type: this chart's `visualize` block is missing or cannot be rewritten.");
                    return;
                };

                // Locate the block in the current editor source.
                let current = editor_content.get_untracked();
                let Some(block_index) =
                    find_chartml_block_index(&current, block_content) else { return; };

                let re = chartml_fence_regex();
                let Some(m) = re.captures_iter(&current).nth(block_index) else { return; };
                let Some(inner) = m.get(1) else { return; };
                let old_block = inner.as_str();

                // Splice the updated per-item yaml back into the block.
                let Some(new_block) = splice_chartml_item(
                    old_block.trim(),
                    array_index,
                    &updated_yaml,
                ) else {
                    tracing::warn!(
                        block_index,
                        array_index,
                        "splice_chartml_item returned None on type-change; aborting"
                    );
                    return;
                };

                let new_block_with_newline = if new_block.ends_with('\n') {
                    new_block
                } else {
                    format!("{new_block}\n")
                };
                let mut out =
                    String::with_capacity(current.len() + new_block_with_newline.len());
                out.push_str(&current[..inner.start()]);
                out.push_str(&new_block_with_newline);
                out.push_str(&current[inner.end()..]);

                set_editor_content.try_set(out.clone());
                set_preview_content.try_set(out);
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "chart-type-change-request",
                type_change_handler.as_ref().unchecked_ref(),
            );
        }

        let type_change_handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(type_change_handler)));

        on_cleanup(move || {
            type_change_handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "chart-type-change-request",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── Chart resize event listener (from WYSIWYG extension) ─────────────
    // The WYSIWYG ChartMLExtension dispatches `chart-resize-request` when the
    // user finishes a drag-to-resize gesture on a chart block. Unlike
    // chart-edit-request (which opens ChartBuilderModal), this directly mutates
    // `layout.colSpan` and/or `visualize.style.height` in the source YAML.
    //
    // Payload: { yaml, block_content, array_index, new_col_span?, new_height? }
    #[cfg(target_arch = "wasm32")]
    {
        use wasm_bindgen::prelude::*;
        use wasm_bindgen::closure::Closure;

        let resize_handler = Closure::<dyn Fn(web_sys::CustomEvent)>::new(
            move |ev: web_sys::CustomEvent| {
                let Some(detail) = ev.detail().as_string() else { return; };
                let Ok(payload) = serde_json::from_str::<serde_json::Value>(&detail) else { return; };
                let Some(yaml) = payload.get("yaml").and_then(|v| v.as_str()) else { return; };
                let Some(array_index) = payload
                    .get("array_index")
                    .and_then(|v| v.as_u64()) else { return; };
                let block_content = payload
                    .get("block_content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let array_index = array_index as usize;
                let new_col_span = payload
                    .get("new_col_span")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as u8);
                let new_height = payload
                    .get("new_height")
                    .and_then(|v| v.as_f64());

                // Nothing changed — bail early.
                if new_col_span.is_none() && new_height.is_none() {
                    return;
                }

                // Apply colSpan mutation to the per-item yaml.
                let yaml_after_col = if let Some(cs) = new_col_span {
                    match set_col_span(yaml, cs) {
                        Some(y) => y,
                        None => {
                            tracing::warn!(
                                array_index,
                                cs,
                                "set_col_span returned None on resize; aborting"
                            );
                            return;
                        }
                    }
                } else {
                    yaml.to_string()
                };

                // Apply height mutation to the (possibly already mutated) yaml.
                let updated_yaml = if let Some(h) = new_height {
                    match set_chart_height(&yaml_after_col, h) {
                        Some(y) => y,
                        None => {
                            tracing::warn!(
                                array_index,
                                h,
                                "set_chart_height returned None on resize; aborting"
                            );
                            return;
                        }
                    }
                } else {
                    yaml_after_col
                };

                // Locate the block in the current editor source.
                let current = editor_content.get_untracked();
                let Some(block_index) =
                    find_chartml_block_index(&current, block_content) else { return; };

                let re = chartml_fence_regex();
                let Some(m) = re.captures_iter(&current).nth(block_index) else { return; };
                let Some(inner) = m.get(1) else { return; };
                let old_block = inner.as_str();

                // Splice the updated per-item yaml back into the block.
                let Some(new_block) = splice_chartml_item(
                    old_block.trim(),
                    array_index,
                    &updated_yaml,
                ) else {
                    tracing::warn!(
                        block_index,
                        array_index,
                        "splice_chartml_item returned None on resize; aborting"
                    );
                    return;
                };

                let new_block_with_newline = if new_block.ends_with('\n') {
                    new_block
                } else {
                    format!("{new_block}\n")
                };
                let mut out =
                    String::with_capacity(current.len() + new_block_with_newline.len());
                out.push_str(&current[..inner.start()]);
                out.push_str(&new_block_with_newline);
                out.push_str(&current[inner.end()..]);

                set_editor_content.try_set(out.clone());
                set_preview_content.try_set(out);
            },
        );

        if let Some(window) = web_sys::window() {
            let _ = window.add_event_listener_with_callback(
                "chart-resize-request",
                resize_handler.as_ref().unchecked_ref(),
            );
        }

        let resize_handler_stored =
            StoredValue::new(Some(send_wrapper::SendWrapper::new(resize_handler)));

        on_cleanup(move || {
            resize_handler_stored.update_value(|h| {
                if let Some(cb) = h.take()
                    && let Some(window) = web_sys::window() {
                        let _ = window.remove_event_listener_with_callback(
                            "chart-resize-request",
                            cb.as_ref().unchecked_ref(),
                        );
                    }
            });
        });
    }

    // ── Title input handler ──────────────────────────────────────────────
    let on_title_input = move |ev: leptos::ev::Event| {
        set_title.set(event_target_value(&ev));
    };

    // ── History panel callbacks ──────────────────────────────────────────
    let on_history_preview = Callback::new(move |content: Option<String>| {
        set_history_preview_content.set(content);
    });

    let on_history_restore = Callback::new(move |()| {
        // The restored version is persisted before this callback fires. Read
        // it through the same generation and draft reconciliation path as a
        // WebSocket update; an older response cannot replace a newer one.
        set_history_preview_content.set(None);
        set_history_open.set(false);
        refresh_remote();
    });

    let on_history_close = Callback::new(move |()| {
        set_history_open.set(false);
        set_history_preview_content.set(None);
    });

    // ── Back href ────────────────────────────────────────────────────────
    let back_href = Memo::new(move |_| {
        match current_dashboard_id.get() {
            Some(id) => format!("{}/{id}", base_path()),
            None => list_href().to_string(),
        }
    });

    // ── Derived: is existing dashboard (for history button visibility) ───
    let is_existing = Memo::new(move |_| current_dashboard_id.get().is_some());

    // ── Preview content: history preview takes priority ──────────────────
    let effective_preview = Signal::derive(move || {
        history_preview_content
            .get()
            .unwrap_or_else(|| preview_content.get())
    });

    // Editor content: show historical version when previewing, current content otherwise
    let effective_editor_content = Signal::derive(move || {
        history_preview_content
            .get()
            .unwrap_or_else(|| editor_content.get())
    });
    // External/remote/history updates that change only a document-scoped
    // style/config fence must remount the WYSIWYG editor so kode's chart node
    // views rebuild with the new component snapshot. Ordinary text edits hash
    // to the same component list and do not notify this memo.
    let document_components_revision = Memo::new(move |_| {
        use std::hash::{Hash, Hasher};
        let content = effective_editor_content.try_get().unwrap_or_default();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        document_component_yamls(&content).hash(&mut hasher);
        hasher.finish()
    });

    let is_previewing_version = Signal::derive(move || {
        history_preview_content.get().is_some()
    });

    // ── ChartML 6.0 provider context ─────────────────────────────────────
    // Install on this component's owner so BOTH the Source-mode
    // `MarkdownRenderer` preview and the Visual-mode inline
    // `ChartMLChart` renders inherit a single `KyomiDatasourceProvider`.
    // Calling at component-body scope (not inside the Source/Visual
    // `move ||` closure) means one provider per mount instead of one per
    // mode toggle. `workspace_id` is a `Memo`, so `.get()` here subscribes
    // this owner to it — if it ever changes, the reactive graph replaces
    // the context, matching the previous per-branch behaviour at a cleaner
    // scope.
    crate::chartml_provider::provide_chart_context(&workspace_id.get());

    // Callbacks hoisted out of the mode-switching reactive closure so their
    // captures remain in the stable component scope even when mode.get() or
    // chart_palette.get() re-evaluates the closure, which would otherwise
    // dispose StoredValue-backed signal captures and cause WASM panics.
    let on_chart_info = Callback::new(move |yaml: String| {
        set_chart_info_yaml.set(yaml);
        set_chart_info_open.set(true);
    });
    let on_edit_chart = Callback::new(move |(block_index, array_index): (usize, usize)| {
        // Extract the YAML for the clicked chart. For a sequence block
        // (```chartml` containing `- type: chart` items), `array_index`
        // selects which item within the block was clicked. For a mapping
        // block it's always 0.
        let content = editor_content.get_untracked();
        let Ok(re) = regex::Regex::new(r"(?s)```chartml\s*\n(.*?)```") else { return; };
        let Some(cap) = re.captures_iter(&content).nth(block_index) else { return; };
        let block_content = cap.get(1).map_or("", |m| m.as_str());
        let items = split_chartml_block(block_content.trim());
        let item_yaml = items
            .get(array_index)
            .cloned()
            .unwrap_or_else(|| block_content.trim().to_string());
        set_edit_chart_components.set(document_component_yamls(&content));
        set_edit_chart_yaml.set(Some(item_yaml));
        set_edit_chart_target.set(Some((block_index, array_index)));
        set_chart_builder_open.set(true);
    });

    view! {
        <div class="flex flex-col h-full bg-background overflow-hidden @container">
            // ── Header bar — matches viewer: page-header pattern ────────
            <div class="page-header h-16 px-4 md:px-6 flex-shrink-0 flex items-center justify-between">
                // Left: back button + title input
                <div class="flex items-center gap-4 flex-1 min-w-0 overflow-hidden">
                    <ButtonLink href=list_href().to_string() variant=ButtonVariant::Ghost size=ButtonSize::Icon
                        class="flex-shrink-0 text-muted-foreground hover:text-foreground"
                        aria_label=(if is_knowledge.get() { "Back to knowledge" } else { "Back to dashboards" }).to_string()>
                        <Icon icon=phosphor_leptos::CARET_LEFT size="18px" />
                    </ButtonLink>

                    <div class="min-w-0 flex-1">
                        <input
                            type="text"
                            class="text-3xl font-display text-foreground bg-transparent border-none outline-none w-full placeholder:text-muted-foreground truncate"
                            placeholder=if is_knowledge.get() { "Untitled Document" } else { "Untitled Dashboard" }
                            prop:value=move || title.get()
                            on:input=on_title_input
                        />
                    </div>
                </div>

                // Right: action buttons — matches viewer responsive toolbar pattern
                <div class="flex items-center gap-1 @6xl:gap-2 flex-shrink-0">
                    // Unsaved indicator
                    {move || {
                        has_unsaved_changes.get().then(|| {
                            view! {
                                <div class="flex items-center gap-1.5 whitespace-nowrap">
                                    <span class="w-2 h-2 rounded-full bg-warning-foreground" />
                                    <span class="text-xs text-warning-foreground font-medium">"Unsaved"</span>
                                </div>
                            }
                        })
                    }}

                    // History button (only for existing dashboards)
                    {move || {
                        is_existing.get().then(|| {
                            view! {
                                <div class="hidden @3xl:flex">
                                    <ToggleButton
                                        variant=Signal::derive(move || if history_open.get() { ButtonVariant::Active } else { ButtonVariant::Secondary })
                                        size=ButtonSize::Sm
                                        aria_label="Toggle version history"
                                        on:click=move |_| {
                                            if history_open.get() {
                                                set_history_open.set(false);
                                                set_history_preview_content.set(None);
                                            } else {
                                                set_copilot_open.set(false);
                                                set_history_open.set(true);
                                            }
                                        }
                                    >
                                        <Icon icon=phosphor_leptos::CLOCK size="14px" />
                                        <span class="hidden @6xl:inline whitespace-nowrap">"History"</span>
                                    </ToggleButton>
                                </div>
                            }
                        })
                    }}

                    // Copilot button (only for existing dashboards)
                    {move || {
                        is_existing.get().then(|| {
                            view! {
                                <div class="hidden @3xl:flex">
                                    <ToggleButton
                                        variant=Signal::derive(move || if copilot_open.get() { ButtonVariant::Active } else { ButtonVariant::Secondary })
                                        size=ButtonSize::Sm
                                        aria_label="Toggle copilot"
                                        on:click=move |_| {
                                            if copilot_open.get() {
                                                set_copilot_open.set(false);
                                            } else {
                                                set_history_open.set(false);
                                                set_history_preview_content.set(None);
                                                set_copilot_open.set(true);
                                            }
                                        }
                                    >
                                        <Icon icon=phosphor_leptos::SPARKLE size="14px" />
                                        <span class="hidden @6xl:inline whitespace-nowrap">"Copilot"</span>
                                    </ToggleButton>
                                </div>
                            }
                        })
                    }}

                    // Close button — navigates back to dashboard view or list
                    <Button variant=ButtonVariant::Secondary size=ButtonSize::Sm
                        aria_label="Close editor".to_string()
                        on:click=move |_| {
                            let href = back_href.get();
                            let nav = leptos_router::hooks::use_navigate();
                            nav(&href, leptos_router::NavigateOptions::default());
                        }
                    >
                        <Icon icon=phosphor_leptos::X size="14px" />
                        <span class="hidden @6xl:inline whitespace-nowrap">"Close"</span>
                    </Button>

                    // Save button
                    <Button
                        size=ButtonSize::Sm
                        disabled=Signal::derive(move || writes_blocked.try_get().unwrap_or(true) || save_action.pending().try_get().unwrap_or(true) || !has_unsaved_changes.try_get().unwrap_or(false))
                        on:click=save_on_click
                    >
                        {move || {
                            if save_action.pending().get() {
                                view! { <Spinner class="w-4 h-4" /> }.into_any()
                            } else if save_success.get() {
                                view! { <Icon icon=phosphor_leptos::CHECK size="14px" /> }.into_any()
                            } else {
                                view! { <Icon icon=phosphor_leptos::FLOPPY_DISK size="14px" /> }.into_any()
                            }
                        }}
                        <span class="hidden @6xl:inline whitespace-nowrap">
                            {move || if save_action.pending().get() { "Saving..." } else if save_success.get() { "Saved!" } else { "Save" }}
                        </span>
                    </Button>
                </div>
            </div>

            <Show when=move || save_error.try_get().flatten().is_some()>
                <div class="px-6 py-2">
                    <Alert variant=AlertVariant::Error>
                        <AlertTitle>"Could not save this document"</AlertTitle>
                        <AlertDescription>
                            <p>{move || save_error.try_get().flatten().unwrap_or_default()}</p>
                            <Button variant=ButtonVariant::Outline size=ButtonSize::Xs class="mt-2" on:click=move |_| refresh_remote()>"Review latest saved version"</Button>
                        </AlertDescription>
                    </Alert>
                </div>
            </Show>
            {move || remote_deleted.get().then(|| view! {
                <div class="px-6 py-2">
                    <Alert variant=AlertVariant::Error>
                        <AlertTitle>"Document unavailable"</AlertTitle>
                        <AlertDescription>"This document was deleted or is no longer available. Your local draft remains here; saving is disabled."</AlertDescription>
                    </Alert>
                </div>
            })}
            {move || refresh_error.get().map(|error| view! {
                <div class="px-6 py-2">
                    <Alert variant=AlertVariant::Warning>
                        <AlertTitle>"Could not refresh this document"</AlertTitle>
                        <AlertDescription>
                            <p>{error}</p>
                            <Button variant=ButtonVariant::Outline size=ButtonSize::Xs class="mt-2" on:click=move |_| refresh_remote()>"Retry"</Button>
                        </AlertDescription>
                    </Alert>
                </div>
            })}
            {move || remote_conflict.get().map(|(latest, latest_hash)| {
                let noun = if is_knowledge.get() { "document" } else { "dashboard" };
                let latest_for_use = latest.clone();
                view! {
                    <div class="px-6 py-2">
                    <Alert variant=AlertVariant::Warning>
                        <AlertTitle>{format!("This {noun} changed while you were editing")}</AlertTitle>
                        <AlertDescription>
                        <p>"Review your draft and the latest saved version before choosing. Saving is paused."</p>
                        <details>
                            <summary class="cursor-pointer underline">"Review changes"</summary>
                            <div class="grid grid-cols-1 md:grid-cols-2 gap-3 mt-2">
                                <div><p class="font-medium mb-1">"Your local draft"</p>
                                    <p>{move || title.get()}</p>
                                    <textarea readonly class="w-full h-32 p-2 bg-card border border-border rounded font-mono text-xs" prop:value=move || editor_content.get() />
                                </div>
                                <div><p class="font-medium mb-1">"Latest saved version"</p>
                                    <p>{latest.title.clone()}</p>
                                    <textarea readonly class="w-full h-32 p-2 bg-card border border-border rounded font-mono text-xs" prop:value=latest.content.clone() />
                                </div>
                            </div>
                        </details>
                        <div class="flex gap-3">
                            <Button variant=ButtonVariant::Outline size=ButtonSize::Xs on:click=move |_| {
                                #[cfg(target_arch = "wasm32")]
                                if let Some(window) = web_sys::window() {
                                    let draft = format!("# {}\n\n{}", title.get_untracked(), editor_content.get_untracked());
                                    let _ = window.navigator().clipboard().write_text(&draft);
                                }
                            }>"Copy local draft"</Button>
                            <Button size=ButtonSize::Xs on:click=move |_| {
                                set_retained_draft.set(Some(EditorSnapshot::new(title.get_untracked(), editor_content.get_untracked())));
                                #[cfg(target_arch = "wasm32")]
                                debounce_handle.update_value(|h| { drop(h.take()); });
                                set_title.set(latest_for_use.title.clone());
                                set_editor_content.set(latest_for_use.content.clone());
                                set_preview_content.set(latest_for_use.content.clone());
                                set_original_title.set(latest_for_use.title.clone());
                                set_original_content.set(latest_for_use.content.clone());
                                set_content_hash.set(latest_hash.clone());
                                set_baseline_generation.update(|n| *n += 1);
                                set_remote_conflict.set(None);
                                set_save_error.set(None);
                                set_history_revision.update(|n| *n += 1);
                            }>"Use saved version"</Button>
                        </div>
                        </AlertDescription>
                    </Alert>
                    </div>
                }
            })}
            {move || retained_draft.get().map(|draft| view! {
                <div class="px-6 py-2">
                    <Alert variant=AlertVariant::Info>
                    <AlertDescription>
                    <details><summary class="cursor-pointer">"Previous local draft (available to copy)"</summary>
                        <p>{draft.title.clone()}</p>
                        <textarea readonly class="w-full h-32 p-2 bg-card border border-border rounded font-mono text-xs" prop:value=draft.content.clone() />
                        <Button variant=ButtonVariant::Outline size=ButtonSize::Xs on:click=move |_| {
                            #[cfg(target_arch = "wasm32")]
                            if let Some(window) = web_sys::window() {
                                let text = format!("# {}\n\n{}", draft.title, draft.content);
                                let _ = window.navigator().clipboard().write_text(&text);
                            }
                        }>"Copy previous draft"</Button>
                    </details>
                    </AlertDescription>
                    </Alert>
                </div>
            })}

            // ── Content area — no card wrapper, matches viewer bg-background ──
            <div class="flex-1 overflow-hidden flex">
                <div class="flex-1 overflow-hidden flex flex-col bg-background">
                // Main editor area (switches between Source and Visual)
                {move || {
                    if mode.get() == EditorMode::Source {
                        // Source mode: sub-toolbar + code editor + live preview
                        view! {
                            <div class="flex flex-col flex-1 min-h-0">
                                // Sub-toolbar: "Markdown" label + mode toggle
                                // Yellow bg when previewing version (matches React DashboardEditor.jsx:849)
                                <div class=move || {
                                    if is_previewing_version.get() {
                                        "flex items-center gap-2 p-3 border-b border-warning-border bg-warning flex-shrink-0"
                                    } else {
                                        "flex items-center gap-2 p-3 border-b border-border bg-muted flex-shrink-0"
                                    }
                                }>
                                    {move || {
                                        if is_previewing_version.get() {
                                            view! {
                                                <>
                                                    <span class="text-sm font-medium text-warning-foreground">"Previewing historical version"</span>
                                                    <span class="text-xs text-warning-foreground">"Read-only"</span>
                                                </>
                                            }.into_any()
                                        } else {
                                            view! {
                                                <span class="text-xs text-muted-foreground">"Markdown"</span>
                                            }.into_any()
                                        }
                                    }}
                                    <div class="flex-1" />
                                    {editor_mode_toggle(mode, set_mode)}
                                </div>
                                // Editor panels
                                <div class="flex flex-1 min-h-0 overflow-hidden">
                                    // Left panel: Kode editor (read-only when previewing history)
                                    <div class="flex-1 min-h-0 overflow-hidden border-r border-border">
                                        <DashboardCodeEditor
                                            content=effective_editor_content
                                            on_change=on_editor_change.clone()
                                        />
                                    </div>

                                    // Right panel: Live preview — wrapped in dashboard-content
                                    // for chart container styling (border, bg, header bar).
                                    // Chartml provider + IndexedDB cache context come from
                                    // `DashboardEditorInner`'s owner (installed above the
                                    // Source/Visual `move ||` closure), so no per-mode wrapper
                                    // is needed here.
                                    <div class="flex-1 min-h-0 overflow-y-auto flex flex-col">
                                        <div class="dashboard-content p-6 flex-1 w-full max-w-6xl mx-auto">
                                            <MarkdownRenderer
                                                content=effective_preview
                                                chart_palette=chart_palette.get_untracked().unwrap_or_else(|| "kyomi".to_string())
                                                on_chart_info=on_chart_info
                                                on_edit_chart=on_edit_chart
                                            />
                                        </div>
                                    </div>
                                </div>
                            </div>
                        }
                        .into_any()
                    } else {
                        // Visual mode: toolbar matches React — H1-H3 | B I <> | lists | Add Chart, Link | spacer | Source/Visual
                        // Track document-component changes so external updates
                        // remount the editor with a fresh component snapshot.
                        let set_chart_open = set_chart_builder_open;
                        let set_link_open = set_insert_link_open;
                        let editor_palette = chart_palette
                            .get_untracked()
                            .unwrap_or_else(|| "kyomi".to_string());
                        let editor_on_change = on_editor_change.clone();

                        use kode_leptos::{BuiltinButton, CustomToolbarButton, ToolbarItem};

                        // Built per editor mount because kode's ToolbarItem is
                        // not Clone; the keyed <For> below only rebuilds this
                        // list when the document component snapshot changes.
                        let make_toolbar_items = move || -> Vec<ToolbarItem> {
                            vec![
                            // Headings
                            ToolbarItem::Builtin(BuiltinButton::H1),
                            ToolbarItem::Builtin(BuiltinButton::H2),
                            ToolbarItem::Builtin(BuiltinButton::H3),
                            ToolbarItem::Separator,
                            // Formatting
                            ToolbarItem::Builtin(BuiltinButton::Bold),
                            ToolbarItem::Builtin(BuiltinButton::Italic),
                            ToolbarItem::BuiltinWithView(BuiltinButton::InlineCode, view! {
                                // Lucide Code icon
                                <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="m16 18 6-6-6-6" /><path d="m8 6-6 6 6 6" />
                                </svg>
                            }.into_any()),
                            ToolbarItem::Separator,
                            // Lists + blocks
                            ToolbarItem::BuiltinWithView(BuiltinButton::BulletList, view! {
                                // Lucide List icon
                                <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M3 12h.01" /><path d="M3 18h.01" /><path d="M3 6h.01" />
                                    <path d="M8 12h13" /><path d="M8 18h13" /><path d="M8 6h13" />
                                </svg>
                            }.into_any()),
                            ToolbarItem::BuiltinWithView(BuiltinButton::OrderedList, view! {
                                // Lucide ListOrdered icon
                                <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M10 12h11" /><path d="M10 18h11" /><path d="M10 6h11" />
                                    <path d="M4 10h2" /><path d="M4 6h1v4" /><path d="M6 18H4c0-1 2-2 2-3s-1-1.5-2-1" />
                                </svg>
                            }.into_any()),
                            ToolbarItem::BuiltinWithView(BuiltinButton::Blockquote, view! {
                                // Lucide TextQuote icon
                                <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M17 6H3" /><path d="M21 12H8" /><path d="M21 18H8" /><path d="M3 12v6" />
                                </svg>
                            }.into_any()),
                            ToolbarItem::BuiltinWithView(BuiltinButton::CodeBlock, view! {
                                // Lucide FileCode icon
                                <svg class="w-4 h-4" fill="none" stroke="currentColor" viewBox="0 0 24 24" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
                                    <path d="M10 12.5 8 15l2 2.5" /><path d="m14 12.5 2 2.5-2 2.5" />
                                    <path d="M14 2v4a2 2 0 0 0 2 2h4" /><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7z" />
                                </svg>
                            }.into_any()),
                            ToolbarItem::Separator,
                            // Add Chart — uses kode-toolbar-button class to match builtins
                            ToolbarItem::Custom(CustomToolbarButton {
                                label: view! {
                                    <Icon icon=phosphor_leptos::CHART_BAR size="16px" />
                                    <span class="hidden sm:inline">"Add Chart"</span>
                                }.into_any(),
                                title: "Add Chart".to_string(),
                                on_click: Arc::new(move || {
                                    // New-chart previews inherit dashboard-scoped
                                    // styles/config defaults just like edit mode.
                                    set_edit_chart_components.set(document_component_yamls(
                                        &editor_content.get_untracked(),
                                    ));
                                    set_edit_chart_yaml.set(None);
                                    set_edit_chart_target.set(None);
                                    set_chart_open.set(true);
                                }),
                                class: Some("kode-toolbar-button flex items-center gap-1".to_string()),
                            }),
                            // Link — uses kode-toolbar-button class to match builtins
                            ToolbarItem::Custom(CustomToolbarButton {
                                label: view! {
                                    <Icon icon=phosphor_leptos::LINK size="16px" />
                                    <span class="hidden sm:inline">"Link"</span>
                                }.into_any(),
                                title: if is_knowledge.get_untracked() { "Link to Document".to_string() } else { "Link to Dashboard".to_string() },
                                on_click: Arc::new(move || set_link_open.set(true)),
                                class: Some("kode-toolbar-button flex items-center gap-1".to_string()),
                            }),
                            // Push mode toggle to far right
                            ToolbarItem::Spacer,
                            // Source/Visual mode toggle
                            ToolbarItem::Slot(editor_mode_toggle(mode, set_mode).into_any()),
                            ]
                        };

                        // Chartml provider + cache backend context are installed
                        // once on `DashboardEditorInner`'s owner (above this
                        // Source/Visual closure), so the inline ChartMLChart
                        // renders inside the WYSIWYG editor inherit them via
                        // `use_context` — no per-mode re-registration required.
                        //
                        // Key the editor on the document component revision so a
                        // change to a style/config-only fence unmounts the old
                        // TreeWysiwygEditor and mounts a fresh ChartMLExtension
                        // snapshot instead of rebuilding node views in place.
                        view! {
                            <div class="flex flex-1 min-h-0 overflow-hidden dashboard-wysiwyg">
                                <div class="flex-1 min-h-0 overflow-hidden w-full max-w-6xl mx-auto">
                                    <For
                                        each=move || vec![document_components_revision.get()]
                                        key=|revision| *revision
                                        children=move |_| {
                                            let items = make_toolbar_items();
                                            view! {
                                                <DashboardWysiwygEditor
                                                    content=effective_editor_content
                                                    on_change=editor_on_change.clone()
                                                    palette_name=editor_palette.clone()
                                                    toolbar_items=items
                                                    inject=inject
                                                />
                                            }
                                        }
                                    />
                                </div>
                            </div>
                        }
                        .into_any()
                    }
                }}
                </div>

                // History panel (only for existing dashboards)
                {move || {
                    current_dashboard_id.get().map(|did| {
                        view! {
                            <HistoryPanel
                                dashboard_id=did
                                refresh_revision=history_revision
                                open=Signal::derive(move || history_open.get())
                                on_close=on_history_close
                                on_preview=on_history_preview
                                on_restore=on_history_restore
                            />
                        }
                    })
                }}

                // Copilot sidebar (only for existing dashboards)
                //
                // The copilot writes the open document directly and the
                // write is saved (KYO-536) — the sync/version-history path
                // every other save goes through, not a draft the sidebar
                // pushes into the buffer via a bespoke WebSocket event.
                {move || {
                    current_dashboard_id.get().map(|did| {
                        let on_copilot_close = Callback::new(move |()| {
                            set_copilot_open.set(false);
                        });
                        let context_name = if is_knowledge.get() {
                            "document".to_string()
                        } else {
                            "dashboard".to_string()
                        };

                        // KYO-536: commit any unsaved edit before the copilot
                        // ever reads or writes this document, so it always
                        // acts on the saved content — never races an
                        // in-flight local edit. Reuses the exact save call
                        // `trigger_save` makes; `current_dashboard_id` is
                        // always `Some` here (this sidebar only renders for
                        // an existing dashboard), so there is no "create"
                        // branch to consider.
                        let before_send_did = did.clone();
                        let before_send: BeforeSendHook = std::sync::Arc::new(move || {
                            let did = before_send_did.clone();
                            if writes_blocked.get_untracked() || save_action.pending().get_untracked() {
                                return Box::pin(async { false }) as std::pin::Pin<
                                    Box<dyn std::future::Future<Output = bool> + Send>,
                                >;
                            }
                            if !has_unsaved_changes.get_untracked() {
                                return Box::pin(async { true }) as std::pin::Pin<
                                    Box<dyn std::future::Future<Output = bool> + Send>,
                                >;
                            }
                            let current_title = title.get_untracked();
                            let current_content = editor_content.get_untracked();
                            set_pending_snapshot.set(Some(EditorSnapshot::new(current_title.trim().to_string(), current_content.clone())));
                            let expected_hash = content_hash.get_untracked().unwrap_or_default();
                            let dispatched_generation = baseline_generation.get_untracked();
                            Box::pin(async move {
                                match update_dashboard(
                                    did,
                                    Some(current_title.clone()),
                                    Some(current_content.clone()),
                                    None,
                                    expected_hash.clone(),
                                )
                                .await
                                {
                                    Ok(saved) => {
                                        set_pending_snapshot.try_set(None);
                                        let (Some(generation), Some(saved_title), Some(saved_content)) = (
                                            baseline_generation.try_get_untracked(), original_title.try_get_untracked(), original_content.try_get_untracked(),
                                        ) else { return false; };
                                        let current = EditorSnapshot::new(saved_title, saved_content);
                                        let committed = EditorSnapshot::new(saved.title.clone(), saved.content.clone());
                                        if should_adopt_save(generation, dispatched_generation, &current, &committed) {
                                            set_original_title.try_set(saved.title);
                                            set_original_content.try_set(saved.content);
                                            set_content_hash.try_set(saved.content_hash);
                                            set_baseline_generation.try_update(|n| *n += 1);
                                        }
                                        if invalidate_refresh_after_save(set_refresh_generation, refresh_pending, set_refresh_pending, remote_conflict.try_get_untracked().flatten().is_some()) {
                                            refresh_remote();
                                        }
                                        set_save_success.try_set(true);
                                        #[cfg(target_arch = "wasm32")]
                                        gloo_timers::callback::Timeout::new(2000, move || {
                                            set_save_success.try_set(false);
                                        })
                                        .forget();
                                        !writes_blocked.try_get_untracked().unwrap_or(true)
                                    }
                                    Err(e) => {
                                        set_pending_snapshot.try_set(None);
                                        set_save_error.try_set(Some(e.to_string()));
                                        false
                                    }
                                }
                            })
                        });

                        view! {
                            <CopilotSidebar
                                dashboard_id=did
                                dashboard_content=Signal::derive(move || editor_content.get())
                                open=Signal::derive(move || copilot_open.get())
                                on_close=on_copilot_close
                                before_send=before_send
                                context_name=context_name
                            />
                        }
                    })
                }}
            </div>

            // ── Modals (rendered outside the layout flow) ─────────────────
            // Chart builder modal — Show/hide based on open signal to avoid
            // disposal panics from reactive re-rendering.
            <Show when=move || chart_builder_open.get()>
                {move || {
                    let existing = edit_chart_yaml.get_untracked();
                    let close_cb = Callback::new(move |()| {
                        set_chart_builder_open.set(false);
                        set_edit_chart_yaml.set(None);
                        set_edit_chart_target.set(None);
                        set_edit_chart_components.set(Vec::new());
                    });
                    // Save-back: route through `splice_chartml_item` when we're
                    // editing a known (block_index, array_index) target, so
                    // sequence blocks (```chartml` with `- type: chart` items)
                    // replace only the clicked item instead of blindly
                    // string-replacing the whole block yaml. When there's no
                    // target, we're in "add chart" mode — append at end.
                    let insert_cb = Callback::new(move |yaml: String| {
                        let current = editor_content.get_untracked();
                        let new_content = match edit_chart_target.get_untracked() {
                            Some((block_index, array_index)) => {
                                let Ok(re) = regex::Regex::new(r"(?s)```chartml\s*\n(.*?)```") else { return; };
                                let Some(m) = re.captures_iter(&current).nth(block_index) else { return; };
                                let Some(inner) = m.get(1) else { return; };
                                let old_block = inner.as_str();
                                // Splice the per-item yaml back into the block.
                                // Preserve the block's leading/trailing whitespace by
                                // substituting only the captured inner span so the
                                // fence lines remain untouched.
                                let Some(new_block) = splice_chartml_item(
                                    old_block.trim(),
                                    array_index,
                                    &yaml,
                                ) else {
                                    tracing::warn!(
                                        block_index,
                                        array_index,
                                        "splice_chartml_item returned None; aborting save to avoid destroying sibling charts"
                                    );
                                    return;
                                };
                                // Re-wrap with a trailing newline so the closing ```
                                // sits on its own line (matches the common authoring
                                // style and the way we emit new blocks below).
                                let new_block_with_newline = if new_block.ends_with('\n') {
                                    new_block
                                } else {
                                    format!("{new_block}\n")
                                };
                                let mut out = String::with_capacity(
                                    current.len() + new_block_with_newline.len(),
                                );
                                out.push_str(&current[..inner.start()]);
                                out.push_str(&new_block_with_newline);
                                out.push_str(&current[inner.end()..]);
                                out
                            }
                            None => {
                                let new_fenced = format!("```chartml\n{yaml}\n```");
                                let separator = if current.is_empty() || current.ends_with('\n') { "" } else { "\n\n" };
                                format!("{current}{separator}{new_fenced}\n")
                            }
                        };

                        set_editor_content.set(new_content.clone());
                        set_preview_content.set(new_content);
                        set_chart_builder_open.set(false);
                        set_edit_chart_yaml.set(None);
                        set_edit_chart_target.set(None);
                        set_edit_chart_components.set(Vec::new());
                    });
                    let open_sig = Signal::derive(move || chart_builder_open.get());
                    // Pass workspace_id so ChartBuilderModal can register its own
                    // KyomiDatasourceProvider on its preview chartml. Without this,
                    // charts with `data: { datasource: ..., query: ... }` in the
                    // visual editor surface a "no provider registered for kind
                    // datasource" error (the modal mounts outside the dashboard's
                    // own DashboardChartProviders, so it has no provider context).
                    let ws_id = workspace_id.get();
                    let ws_id_for_some = ws_id.clone();
                    let chartml_components = edit_chart_components.get_untracked();
                    match existing {
                        Some(yaml) => view! {
                            <ChartBuilderModal open=open_sig existing_yaml=yaml workspace_id=ws_id_for_some chartml_components=chartml_components on_close=close_cb on_insert=insert_cb />
                        }.into_any(),
                        None => view! {
                            <ChartBuilderModal open=open_sig workspace_id=ws_id chartml_components=chartml_components on_close=close_cb on_insert=insert_cb />
                        }.into_any(),
                    }
                }}
            </Show>

            <InsertDashboardLinkModal
                open=Signal::derive(move || insert_link_open.get())
                on_close=Callback::new(move |()| set_insert_link_open.set(false))
                on_insert=Callback::new(move |link: String| {
                    // Parse the markdown link [text](url) and insert at cursor
                    if let (Some(text), Some(url)) = (
                        link.strip_prefix('[').and_then(|s| s.split("](").next()),
                        link.split("](").nth(1).and_then(|s| s.strip_suffix(')')),
                    ) {
                        inject.set(Some(kode_leptos::InjectCommand::Link {
                            text: text.to_string(),
                            url: url.to_string(),
                        }));
                    }
                    set_insert_link_open.set(false);
                })
            />

            <ChartInfoModal
                open=Signal::derive(move || chart_info_open.get())
                yaml=chart_info_yaml
                on_close=Callback::new(move |()| set_chart_info_open.set(false))
            />
        </div>
    }
}

// ─── Kode CodeEditor wrapper ─────────────────────────────────────────────────

/// Wrapper for the Kode `CodeEditor` that handles conditional compilation.
///
/// On WASM targets, renders the Kode `CodeEditor` with Markdown highlighting.
/// On server (SSR), renders a placeholder since Kode requires browser DOM APIs.
#[component]
fn DashboardCodeEditor(
    #[prop(into)]
    content: Signal<String>,
    on_change: Arc<dyn Fn(String) + Send + Sync>,
) -> impl IntoView {
    #[cfg(target_arch = "wasm32")]
    {
        use kode_leptos::{CodeEditor, Language};
        use crate::components::dashboard::chartml_completion::chartml_markdown_completion_provider;

        let editor_theme = crate::pages::sql_editor::code_editor::use_editor_theme();
        let completion_providers = Signal::stored(vec![chartml_markdown_completion_provider()]);

        view! {
            <CodeEditor
                language=Signal::stored(Language::new_static("markdown"))
                content=content
                theme=editor_theme
                on_change=on_change
                completion_providers=completion_providers
            />
        }
        .into_any()
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = content;
        let _ = on_change;

        view! {
            <div class="flex-1 bg-muted p-4 text-muted-foreground">
                "Loading editor..."
            </div>
        }
        .into_any()
    }
}

/// WYSIWYG markdown editor wrapper — used for Visual mode.
///
/// On WASM targets, renders the Kode `WysiwygEditor` with rich-text editing.
/// On server (SSR), renders a placeholder since Kode requires browser DOM APIs.
#[component]
fn DashboardWysiwygEditor(
    #[prop(into)]
    content: Signal<String>,
    on_change: Arc<dyn Fn(String) + Send + Sync>,
    /// Kyomi palette name (e.g. `"kyomi"`). Forwarded to
    /// [`ChartMLExtension::new`] which calls [`configured_chartml`] so visual-mode
    /// charts use the same palette as source-mode preview. Defaults to `"kyomi"`
    /// when the user has no preference.
    #[prop(into, optional)]
    palette_name: Option<String>,
    #[prop(optional)]
    toolbar_items: Option<Vec<kode_leptos::ToolbarItem>>,
    /// Signal for injecting text at the cursor position from outside the editor.
    #[prop(optional)]
    inject: Option<RwSignal<Option<kode_leptos::InjectCommand>>>,
) -> impl IntoView {
    #[cfg(target_arch = "wasm32")]
    {
        use std::sync::Arc;
        use kode_leptos::TreeWysiwygEditor;
        use crate::components::dashboard::chartml_extension::ChartMLExtension;

        let editor_theme = crate::pages::sql_editor::code_editor::use_editor_theme();

        let palette = palette_name.unwrap_or_else(|| "kyomi".to_string());
        let theme_state = crate::components::theme::use_theme();
        let is_dark_memo = Memo::new(move |_| {
            theme_state
                .map(|s| s.effective.get() == "dark")
                .unwrap_or(false)
        });
        // Capture the current component's reactive owner. This owner lives for
        // the lifetime of `DashboardWysiwygEditor` (destroyed only when the user
        // switches away from Visual mode). Passing it into ChartMLExtension lets
        // `on_info` / `on_edit` callbacks be rooted here rather than in kode's
        // internal node-view scopes, preventing "reactive value already disposed"
        // panics when ProseMirror re-mounts a node view mid-session.
        let editor_owner = Owner::current()
            .expect("DashboardWysiwygEditor must be rendered inside a reactive owner");
        let components =
            document_component_yamls(&content.try_get_untracked().unwrap_or_default());
        let extension = ChartMLExtension::new(
            &palette,
            is_dark_memo,
            editor_owner,
            components,
        );
        let extensions: Vec<Arc<dyn kode_leptos::extension::Extension>> =
            vec![Arc::new(extension)];

        let ext_ctx: Arc<dyn Fn() + Send + Sync> =
            match use_context::<chartml_leptos::ProviderRef>() {
                Some(provider) => Arc::new(move || {
                    provide_context(provider.clone());
                }),
                None => Arc::new(|| {}),
            };

        match (toolbar_items, inject) {
            (Some(items), Some(inj)) => view! {
                <TreeWysiwygEditor
                    content=content on_change=on_change theme=editor_theme
                    extensions=extensions container_max_width="100%"
                    enable_block_drag=true
                    toolbar_items=items inject=inj
                    extension_context=ext_ctx
                />
            }.into_any(),
            (Some(items), None) => view! {
                <TreeWysiwygEditor
                    content=content on_change=on_change theme=editor_theme
                    extensions=extensions container_max_width="100%"
                    enable_block_drag=true
                    toolbar_items=items
                    extension_context=ext_ctx
                />
            }.into_any(),
            (None, Some(inj)) => view! {
                <TreeWysiwygEditor
                    content=content on_change=on_change theme=editor_theme
                    extensions=extensions container_max_width="100%"
                    enable_block_drag=true
                    inject=inj
                    extension_context=ext_ctx
                />
            }.into_any(),
            (None, None) => view! {
                <TreeWysiwygEditor
                    content=content on_change=on_change theme=editor_theme
                    extensions=extensions container_max_width="100%"
                    enable_block_drag=true
                    extension_context=ext_ctx
                />
            }.into_any(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = content;
        let _ = on_change;
        let _ = palette_name;
        let _ = toolbar_items;
        let _ = inject;

        view! {
            <div class="flex-1 bg-muted p-4 text-muted-foreground">
                "Loading editor..."
            </div>
        }
        .into_any()
    }
}

#[cfg(test)]
mod find_block_index_tests {
    use super::find_chartml_block_index;

    #[test]
    fn finds_single_block() {
        let src = "# Title\n\n```chartml\ntype: bar\ntitle: A\n```\n";
        assert_eq!(
            find_chartml_block_index(src, "type: bar\ntitle: A"),
            Some(0)
        );
    }

    #[test]
    fn finds_second_block_among_many() {
        let src = "\
```chartml
type: bar
title: A
```

```chartml
- type: bar
  title: B
- type: line
  title: C
```

```chartml
type: pie
title: D
```
";
        let seq_block = "- type: bar\n  title: B\n- type: line\n  title: C";
        assert_eq!(find_chartml_block_index(src, seq_block), Some(1));
    }

    #[test]
    fn returns_none_when_content_not_present() {
        let src = "```chartml\ntype: bar\n```\n";
        assert_eq!(find_chartml_block_index(src, "type: line"), None);
    }

    #[test]
    fn returns_none_when_no_chartml_fence() {
        assert_eq!(find_chartml_block_index("# just markdown", "anything"), None);
    }
}
