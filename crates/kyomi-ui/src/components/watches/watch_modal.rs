// SPDX-License-Identifier: AGPL-3.0-or-later

//! WatchModal component — unified modal for creating and editing watches.
//!
//! Supports two sub-tabs:
//! - **Configure**: form-based editing (name, mode, prompt, queries, schedule, notifications)
//! - **AI**: CopilotChat for AI-guided creation/editing with `watch_copilot` context
//!
//! In create mode (`watch = None`), the modal opens with empty defaults.
//! In edit mode (`watch = Some(...)`), it populates from the existing watch.

use std::sync::Arc;

use leptos::prelude::*;
use phosphor_leptos::{Icon, IconWeight};
use crate::components::chat::CopilotChat;
use crate::components::toast::{toast_error, toast_success};
use crate::components::{
    ButtonSize, ButtonVariant, Select, Label, Modal, ModalSize, Spinner, Switch, ToggleButton,
    INPUT_CLASS,
};
use crate::server_fns::context::UserContext;
use crate::types::WatchListItem;

use super::ScheduleSelector;
use super::watch_query_form::{WatchQueryForm, current_entries, entries_to_save};
use kyomi_types::watch_query::SavedQuery;
use crate::components::dashboard::shared::{BTN_BASE, BTN_OUTLINE};

use crate::server_fns::slack::SlackChannel;

// ---------------------------------------------------------------------------
// Button CSS constants not available in shared — unique to this file.
// ---------------------------------------------------------------------------

const BTN_GHOST: &str = "text-foreground hover:bg-secondary hover:text-accent-foreground";
const BTN_SM: &str = "h-8 rounded-md px-3 text-xs";

// ---------------------------------------------------------------------------
// Editing an MCP saved query
// ---------------------------------------------------------------------------

/// The connection, tool and arguments fields of the MCP query at `idx`.
fn mcp_fields(
    idx: usize,
    (connection, tool): (String, String),
    queries: ReadSignal<Vec<WatchQueryForm>>,
    set_queries: WriteSignal<Vec<WatchQueryForm>>,
) -> impl IntoView {
    let update = move |change: &dyn Fn(&mut WatchQueryForm)| {
        set_queries.update(|qs| {
            if let Some(query) = qs.get_mut(idx) {
                change(query);
            }
        });
    };
    let arguments = move || {
        queries.with(|qs| qs.get(idx).map(WatchQueryForm::arguments_text).unwrap_or_default())
    };
    let arguments_error =
        move || queries.with(|qs| qs.get(idx).and_then(WatchQueryForm::arguments_error));
    view! {
        <div class="space-y-2">
            <label class="text-sm font-medium leading-none text-xs">"MCP Connection"</label>
            <input
                type="text"
                class=format!("{INPUT_CLASS} text-sm font-mono")
                aria-label="MCP Connection"
                prop:value=connection
                on:input=move |ev| {
                    let value = event_target_value(&ev);
                    update(&|query| query.set_text("mcp", value.clone()));
                }
            />
        </div>
        <div class="space-y-2">
            <label class="text-sm font-medium leading-none text-xs">"Tool"</label>
            <input
                type="text"
                class=format!("{INPUT_CLASS} text-sm font-mono")
                aria-label="Tool"
                prop:value=tool
                on:input=move |ev| {
                    let value = event_target_value(&ev);
                    update(&|query| query.set_text("tool", value.clone()));
                }
            />
        </div>
        <div class="space-y-2">
            <label class="text-sm font-medium leading-none text-xs">"Arguments (JSON)"</label>
            <textarea
                aria-label="Arguments (JSON)"
                prop:value=arguments
                on:input=move |ev| {
                    let value = event_target_value(&ev);
                    update(&|query| query.set_arguments_text(value.clone()));
                }
                rows=4
                class="w-full font-mono text-xs p-2 border border-input rounded-md bg-background"
            />
            {move || arguments_error().map(|error| view! {
                <p class="text-xs text-destructive">{error}</p>
            })}
        </div>
    }
}

// ---------------------------------------------------------------------------
// Component
// ---------------------------------------------------------------------------

/// Unified modal for creating and editing watches with Configure + AI sub-tabs.
///
/// - `watch = None` → create mode (empty defaults, calls `create_watch` on save)
/// - `watch = Some(w)` → edit mode (populated from `w`, calls `update_watch` on save)
#[component]
pub fn WatchModal(
    /// The watch to edit (None = create mode).
    watch: Option<WatchListItem>,
    /// Which sub-tab to show initially ("configure" or "ai").
    #[prop(into, optional, default = "configure".to_string())]
    initial_tab: String,
    /// Whether the modal is open (reactive).
    #[prop(into)]
    open: Signal<bool>,
    /// Called when the modal should close.
    on_close: Callback<()>,
    /// Called after a successful save (or AI update).
    on_saved: Callback<()>,
) -> impl IntoView {
    let is_editing = watch.is_some();
    let watch_id = watch.as_ref().map(|w| w.watch_id.clone());

    // Whether this server can send the emails configured below. Assumed until
    // the user context has arrived.
    let user_ctx = use_context::<LocalResource<Result<UserContext, ServerFnError>>>();
    let email_configured = Memo::new(move |_| {
        user_ctx
            .and_then(|resource| resource.try_get().flatten())
            .and_then(|result| result.ok())
            .and_then(|ctx| ctx.capabilities.get("email_configured").copied())
            .unwrap_or(true)
    });

    // ── Form signals ────────────────────────────────────────────────────
    let (name, set_name) = signal(
        watch.as_ref().map(|w| w.name.clone()).unwrap_or_default(),
    );
    let (prompt, set_prompt) = signal(
        watch.as_ref().map(|w| w.prompt.clone()).unwrap_or_default(),
    );
    let (schedule, set_schedule) = signal(
        watch
            .as_ref()
            .map(|w| w.schedule.clone())
            .unwrap_or_else(|| "0 9 * * 1-5".to_string()),
    );
    let (timezone, set_timezone) = signal(
        watch.as_ref().map(|watch| watch.timezone.clone().unwrap_or_else(|| "UTC".into()))
            .unwrap_or_else(crate::utils::time::get_user_timezone),
    );
    let (mode, set_mode) = signal(
        watch
            .as_ref()
            .map(|w| w.mode.clone())
            .unwrap_or_else(|| "alert".to_string()),
    );
    let (slack_channel_id, set_slack_channel_id) = signal(
        watch
            .as_ref()
            .and_then(|w| w.slack_channel_id.clone())
            .unwrap_or_default(),
    );
    let (alert_emails, set_alert_emails) = signal(
        watch
            .as_ref()
            .and_then(|w| w.alert_emails.clone())
            .unwrap_or_default(),
    );
    let (alert_emails_enabled, set_alert_emails_enabled) = signal(
        watch.as_ref().map(|w| w.alert_emails_enabled).unwrap_or(false),
    );

    let initial_queries = WatchQueryForm::from_entries(watch.as_ref().and_then(|w| w.queries.as_ref()));
    let (queries, set_queries) = signal(initial_queries);

    // UI state — which query is being edited (None = none)
    let (editing_query_idx, set_editing_query_idx) = signal::<Option<usize>>(None);

    // Save pending state
    let (is_saving, set_is_saving) = signal(false);

    // ── Sub-tab state (Configure / AI) ──────────────────────────────────
    let (config_tab, set_config_tab) = signal(initial_tab.clone());

    // Reset tab when modal opens
    let initial_tab_stored = StoredValue::new(initial_tab);
    Effect::new(move |_| {
        if open.get()
            && let Some(tab) = initial_tab_stored.try_get_value() {
                set_config_tab.set(tab);
        }
    });

    // ── Datasources query ────────────────────────────────────────────────
    // Shared QueryCache entry — invalidated by `datasource_update` WS events
    // (see layout.rs QueryCacheWsBridge) so the dropdown stays fresh when
    // another tab/member creates, updates, or deletes a datasource.
    let datasources_signal = crate::query_cache::use_query(
        "datasources",
        || (),
        |_: ()| crate::server_fns::datasources::list_datasources(),
    );

    // ── Schedule change callback ────────────────────────────────────────
    let on_schedule_change = Callback::new(move |new_schedule: String| {
        set_schedule.set(new_schedule);
    });

    // ── Derived context signal for AI tab ───────────────────────────────
    let watch_config_json = Signal::derive(move || {
        let queries_json = current_entries(&queries.try_get().unwrap_or_default());

        serde_json::json!({
            "name": name.get(),
            "prompt": prompt.get(),
            "schedule": schedule.get(),
            "timezone": timezone.try_get(),
            "mode": mode.get(),
            "queries": queries_json,
            "slack_channel_id": slack_channel_id.get(),
            "alert_emails": alert_emails.get(),
            "alert_emails_enabled": alert_emails_enabled.get(),
        })
        .to_string()
    });

    // ── Apply watch_update from AI ──────────────────────────────────────
    let apply_watch_update = Callback::new(move |data: serde_json::Value| {
        if let Some(v) = data.get("name").and_then(|v| v.as_str()) {
            set_name.set(v.to_string());
        }
        if let Some(v) = data.get("prompt").and_then(|v| v.as_str()) {
            set_prompt.set(v.to_string());
        }
        if let Some(v) = data.get("timezone").and_then(|v| v.as_str()) {
            set_timezone.set(v.to_string());
        }
        if let Some(v) = data.get("schedule").and_then(|v| v.as_str()) {
            set_schedule.set(v.to_string());
        }
        if let Some(v) = data.get("mode").and_then(|v| v.as_str()) {
            set_mode.set(v.to_string());
        }
        if let Some(v) = data.get("slack_channel_id").and_then(|v| v.as_str()) {
            set_slack_channel_id.set(v.to_string());
        }
        if let Some(v) = data.get("alert_emails").and_then(|v| v.as_str()) {
            set_alert_emails.set(v.to_string());
        }
        if let Some(v) = data.get("alert_emails_enabled").and_then(|v| v.as_bool()) {
            set_alert_emails_enabled.set(v);
        }
        if let Some(entries) = data.get("queries").filter(|v| v.is_array()) {
            set_queries.set(WatchQueryForm::from_entries(Some(entries)));
        }

        // Refresh the list to reflect changes
        on_saved.run(());
    });

    // ── Submit handler ──────────────────────────────────────────────────
    let watch_id_for_submit = watch_id.clone();
    let handle_submit = move || {
        // Validation
        let name_val = name.get_untracked();
        let prompt_val = prompt.get_untracked();

        if name_val.trim().len() < 3 {
            toast_error("Name must be at least 3 characters");
            return;
        }
        if prompt_val.trim().len() < 10 {
            toast_error("Monitoring instruction must be at least 10 characters");
            return;
        }

        let queries_val = match entries_to_save(&queries.get_untracked()) {
            Ok(entries) => entries,
            Err(error) => {
                toast_error(&error);
                return;
            }
        };

        set_is_saving.set(true);

        let watch_id = watch_id_for_submit.clone();
        let schedule_val = schedule.get_untracked();
        let mode_val = mode.get_untracked();
        let slack_val = slack_channel_id.get_untracked();
        let emails_val = alert_emails.get_untracked();
        let emails_enabled = alert_emails_enabled.get_untracked();
        // An edit always sends the list, so deleting the last query is saved;
        // a new watch with none stores none.
        let queries_json = (watch_id.is_some() || !queries_val.is_empty())
            .then(|| serde_json::Value::Array(queries_val).to_string());

        let slack_channel_id_param = if slack_val.is_empty() {
            Some(String::new()) // empty string = remove channel
        } else {
            Some(slack_val)
        };

        let config = crate::server_fns::watches::WatchConfig {
            name: name_val.trim().to_string(),
            prompt: prompt_val.trim().to_string(),
            schedule: schedule_val,
            timezone: Some(timezone.get_untracked()),
            mode: Some(mode_val),
            queries: queries_json,
            slack_channel_id: slack_channel_id_param,
            slack_channel_name: None, // resolved server-side
            alert_emails: Some(emails_val.trim().to_string()),
            alert_emails_enabled: Some(emails_enabled),
        };

        let on_saved = on_saved;
        let on_close = on_close;

        leptos::task::spawn_local(async move {
            let result = if let Some(wid) = watch_id {
                // Edit mode — update existing watch
                crate::server_fns::watches::update_watch(wid, config)
                    .await
                    .map(|()| None)
            } else {
                // Create mode — create new watch
                crate::server_fns::watches::create_watch(config)
                    .await
                    .map(Some)
            };

            match result {
                Ok(_) => {
                    set_is_saving.try_set(false);
                    if is_editing {
                        toast_success("Watch updated successfully");
                    } else {
                        toast_success("Watch created successfully");
                    }
                    on_saved.run(());
                    on_close.run(());
                }
                Err(e) => {
                    let msg = crate::utils::server_fn_error::plain_server_fn_message(&e);
                    toast_error(msg);
                    set_is_saving.try_set(false);
                }
            }
        });
    };

    let handle_submit_form = StoredValue::new(handle_submit.clone());

    // ── Modal title ─────────────────────────────────────────────────────
    let modal_title = if is_editing { "Edit Watch" } else { "Create Watch" };

    // Store watch name for use in WatchCopilot (avoids moving `watch` into view closure)
    let editing_watch_name = StoredValue::new(
        watch
            .as_ref()
            .map(|w| w.name.clone())
            .unwrap_or_default(),
    );

    // ── Footer ──────────────────────────────────────────────────────────
    let save_label = if is_editing { "Save Changes" } else { "Create Watch" };
    let footer_view = {
        let handle_submit = handle_submit.clone();
        ChildrenFn::to_children(move || {
            let handle_submit = handle_submit.clone();
            view! {
                <button
                    type="button"
                    class=format!("{BTN_BASE} {BTN_GHOST} {BTN_SM}")
                    disabled=move || is_saving.get()
                    on:click=move |_| on_close.run(())
                >
                    "Cancel"
                </button>
                <button
                    type="button"
                    class=format!("{BTN_BASE} bg-primary text-primary-foreground shadow hover:bg-primary/90 {BTN_SM}")
                    disabled=move || is_saving.get()
                    on:click=move |_| handle_submit()
                >
                    {move || {
                        if is_saving.get() {
                            view! {
                                <Spinner class="mr-2"/>
                                "Saving..."
                            }.into_any()
                        } else {
                            view! { {save_label} }.into_any()
                        }
                    }}
                </button>
            }
            .into_any()
        })
    };

    view! {
        <Modal
            show=open
            on_close=on_close
            title=modal_title
            size=ModalSize::Xl
            footer=footer_view
        >
            <div class="@container flex flex-col -m-4 sm:-m-6 max-h-[calc(90vh-8rem)] overflow-hidden">
                // ── Sub-tab bar (Configure / AI) — hidden at @3xl+ where both panels show side-by-side ─
                <div class="@3xl:hidden border-b border-border px-4 py-2 bg-muted flex items-center gap-1 flex-shrink-0">
                    <ToggleButton
                        variant=Signal::derive(move || if config_tab.get() == "configure" { ButtonVariant::PillActive } else { ButtonVariant::Pill })
                        size=ButtonSize::Pill
                        on:click=move |_| set_config_tab.set("configure".to_string())
                    >
                        "Configure"
                    </ToggleButton>
                    <ToggleButton
                        variant=Signal::derive(move || if config_tab.get() == "ai" { ButtonVariant::PillActive } else { ButtonVariant::Pill })
                        size=ButtonSize::Pill
                        on:click=move |_| set_config_tab.set("ai".to_string())
                    >
                        "AI"
                    </ToggleButton>
                </div>

                // ── Content region ─────────────────────────────────────
                // Below @3xl: single column, only active tab visible.
                // At @3xl+: two columns side-by-side so the user sees the AI populate the form live.
                <div class="flex-1 min-h-0 flex flex-col @3xl:flex-row">
                    // ── Configure column ───────────────────────────────
                    <div class=move || {
                        let base = "flex-1 min-h-0 min-w-0 overflow-y-auto @3xl:border-r @3xl:border-border";
                        if config_tab.get() == "configure" {
                            base.to_string()
                        } else {
                            format!("{base} hidden @3xl:block")
                        }
                    }>
                        <form
                            class="space-y-5 p-4 sm:p-6"
                            on:submit=move |ev: web_sys::SubmitEvent| {
                                ev.prevent_default();
                                handle_submit_form.with_value(|f| f());
                            }
                        >
                            // ── Name ────────────────────────────────────────────────
                            <div class="space-y-2">
                                <Label html_for="watch-name">"Name"</Label>
                                <input
                                    id="watch-name"
                                    type="text"
                                    class=INPUT_CLASS
                                    prop:value=move || name.get()
                                    on:input=move |ev| set_name.set(event_target_value(&ev))
                                    placeholder="Daily Sales Monitor"
                                />
                                <p class="text-xs text-muted-foreground">
                                    "A short, descriptive name for this watch"
                                </p>
                            </div>

                            // ── Mode Toggle ─────────────────────────────────────────
                            <div class="space-y-2">
                                <Label>"Mode"</Label>
                                <div class="flex flex-col sm:flex-row gap-3 sm:gap-4">
                                    // Alert button
                                    <button
                                        type="button"
                                        class=move || {
                                            let base = "flex-1 p-3 rounded-lg border text-left transition-colors";
                                            if mode.get() == "alert" {
                                                format!("{base} border-primary bg-primary/5")
                                            } else {
                                                format!("{base} border-border hover:border-muted-foreground/50")
                                            }
                                        }
                                        on:click=move |_| set_mode.set("alert".to_string())
                                    >
                                        <div class="flex items-center gap-2 mb-1">
                                            <Icon icon=phosphor_leptos::BELL attr:class="h-5 w-5" />
                                            <span class=move || {
                                                if mode.get() == "alert" {
                                                    "font-medium text-primary"
                                                } else {
                                                    "font-medium"
                                                }
                                            }>
                                                "Alert"
                                            </span>
                                        </div>
                                        <p class="text-xs text-muted-foreground">
                                            "Agent decides when to notify you based on conditions"
                                        </p>
                                    </button>
                                    // Report button
                                    <button
                                        type="button"
                                        class=move || {
                                            let base = "flex-1 p-3 rounded-lg border text-left transition-colors";
                                            if mode.get() == "report" {
                                                format!("{base} border-primary bg-primary/5")
                                            } else {
                                                format!("{base} border-border hover:border-muted-foreground/50")
                                            }
                                        }
                                        on:click=move |_| set_mode.set("report".to_string())
                                    >
                                        <div class="flex items-center gap-2 mb-1">
                                            <Icon icon=phosphor_leptos::CHART_BAR attr:class="h-5 w-5" />
                                            <span class=move || {
                                                if mode.get() == "report" {
                                                    "font-medium text-primary"
                                                } else {
                                                    "font-medium"
                                                }
                                            }>
                                                "Report"
                                            </span>
                                        </div>
                                        <p class="text-xs text-muted-foreground">
                                            "Always sends a summary on schedule, no conditions"
                                        </p>
                                    </button>
                                </div>
                            </div>

                            // ── Prompt / Instructions ───────────────────────────────
                            <div class="space-y-2">
                                <Label html_for="watch-prompt">
                                    {move || {
                                        if mode.get() == "report" {
                                            "Report Instructions"
                                        } else {
                                            "Monitoring Instructions"
                                        }
                                    }}
                                </Label>
                                <textarea
                                    id="watch-prompt"
                                    prop:value=move || prompt.get()
                                    on:input=move |ev| set_prompt.set(event_target_value(&ev))
                                    placeholder=move || {
                                        if mode.get() == "report" {
                                            "Summarize our daily sales revenue. Include key metrics, trends, and any notable observations."
                                        } else {
                                            "Check our daily sales revenue. Alert me if it drops more than 10% compared to the same day last week, or if there are any unusual patterns."
                                        }
                                    }
                                    rows=6
                                    class="flex w-full rounded-md border border-input bg-transparent px-3 py-2 text-sm shadow-sm placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:cursor-not-allowed disabled:opacity-50 resize-y min-h-[120px]"
                                />
                                <p class="text-xs text-muted-foreground">
                                    {move || {
                                        if mode.get() == "report" {
                                            "Describe what data to include in the scheduled report. Be specific about metrics and format."
                                        } else {
                                            "Describe what to monitor and when to alert you. Be specific about thresholds or conditions."
                                        }
                                    }}
                                </p>
                            </div>

                            // ── Reference Queries ───────────────────────────────────
                            <div class="space-y-3">
                                <Label>
                                    <span class="flex items-center gap-2">
                                        <Icon icon=phosphor_leptos::CODE attr:class="h-4 w-4"/>
                                        "Reference Queries"
                                    </span>
                                </Label>
                                <p class="text-xs text-muted-foreground">
                                    {move || {
                                        if mode.get() == "report" {
                                            "These queries serve as reference for the report generation."
                                        } else {
                                            "These queries serve as reference for the monitoring agent."
                                        }
                                    }}
                                </p>

                                {move || {
                                    let qs = queries.get();
                                    if qs.is_empty() {
                                        view! {
                                            <div class="text-sm text-muted-foreground italic p-3 bg-muted/50 rounded-lg">
                                                "No reference queries configured"
                                            </div>
                                        }.into_any()
                                    } else {
                                        let items = qs.into_iter().enumerate().map(|(idx, query)| {
                                            let editing_idx = editing_query_idx.get();
                                            let (is_mcp, comment, sql, datasource, target) = match query.read() {
                                                SavedQuery::Sql { comment, sql, datasource } => (
                                                    false,
                                                    comment.to_string(),
                                                    sql.to_string(),
                                                    datasource.map(str::to_string),
                                                    (String::new(), String::new()),
                                                ),
                                                SavedQuery::Mcp { comment, connection, tool, .. } => (
                                                    true,
                                                    comment.to_string(),
                                                    String::new(),
                                                    None,
                                                    (connection.to_string(), tool.to_string()),
                                                ),
                                            };
                                            if editing_idx == Some(idx) {
                                                // Edit mode for this query
                                                view! {
                                                    <div class="border border-border rounded-lg p-4 space-y-3 bg-muted/20">
                                                        <div class="flex items-start gap-2">
                                                            <div class="flex-1 space-y-2">
                                                                <label class="text-sm font-medium leading-none text-xs">"Query Title"</label>
                                                                <input
                                                                    type="text"
                                                                    class=format!("{INPUT_CLASS} text-sm")
                                                                    prop:value=comment
                                                                    on:input=move |ev| {
                                                                        set_queries.update(|qs| {
                                                                            if let Some(q) = qs.get_mut(idx) {
                                                                                q.set_text("comment", event_target_value(&ev));
                                                                            }
                                                                        });
                                                                    }
                                                                    placeholder="e.g., Daily Revenue Trend"
                                                                />
                                                            </div>
                                                            // Delete button
                                                            <button
                                                                type="button"
                                                                class=format!("{BTN_BASE} {BTN_GHOST} h-9 w-9 mt-6")
                                                                on:click=move |_| {
                                                                    set_queries.update(|qs| {
                                                                        qs.remove(idx);
                                                                    });
                                                                    set_editing_query_idx.set(None);
                                                                }
                                                            >
                                                                <Icon icon=phosphor_leptos::TRASH attr:class="h-4 w-4 text-destructive"/>
                                                            </button>
                                                        </div>

                                                        {if is_mcp {
                                                            mcp_fields(idx, target, queries, set_queries).into_any()
                                                        } else {
                                                            view! {
                                                        <div class="space-y-2">
                                                            <label class="text-sm font-medium leading-none text-xs">"SQL Query"</label>
                                                            <textarea
                                                                prop:value=sql
                                                                on:input=move |ev| {
                                                                    set_queries.update(|qs| {
                                                                        if let Some(q) = qs.get_mut(idx) {
                                                                            q.set_text("sql", event_target_value(&ev));
                                                                        }
                                                                    });
                                                                }
                                                                placeholder="SELECT ..."
                                                                rows=4
                                                                class="w-full font-mono text-xs p-2 border border-input rounded-md bg-background"
                                                            />
                                                        </div>

                                                        // Datasource selector
                                                        <div class="space-y-2">
                                                            <label class="text-sm font-medium leading-none text-xs">"Datasource (Optional)"</label>
                                                            <Select
                                                                value=Signal::derive(move || {
                                                                    queries.with(|qs| {
                                                                        qs.get(idx)
                                                                            .and_then(|q| match q.read() {
                                                                                SavedQuery::Sql { datasource, .. } => datasource.map(str::to_string),
                                                                                SavedQuery::Mcp { .. } => None,
                                                                            })
                                                                            .unwrap_or_else(|| "none".to_string())
                                                                    })
                                                                })
                                                                options=Signal::derive(move || {
                                                                    let mut opts = vec![("none".to_string(), "None".to_string())];
                                                                    if let Some(Ok(ds_list)) = datasources_signal.get() {
                                                                        for ds in ds_list {
                                                                            opts.push((ds.slug.clone(), ds.name.clone()));
                                                                        }
                                                                    }
                                                                    opts
                                                                })
                                                                on_change=move |val: String| {
                                                                    set_queries.update(|qs| {
                                                                        if let Some(q) = qs.get_mut(idx) {
                                                                            q.set_datasource((val != "none").then_some(val));
                                                                        }
                                                                    });
                                                                }
                                                                placeholder="Select a datasource"
                                                            />
                                                        </div>
                                                            }.into_any()
                                                        }}

                                                        <div class="flex gap-2 pt-2 border-t border-border">
                                                            <button
                                                                type="button"
                                                                class=format!("{BTN_BASE} {BTN_OUTLINE} {BTN_SM}")
                                                                on:click=move |_| set_editing_query_idx.set(None)
                                                            >
                                                                "Done"
                                                            </button>
                                                        </div>
                                                    </div>
                                                }.into_any()
                                            } else {
                                                // Read-only view: compact block
                                                let icon = if is_mcp { phosphor_leptos::PLUGS } else { phosphor_leptos::CODE };
                                                let detail = if is_mcp {
                                                    format!("{} / {}", target.0, target.1)
                                                } else {
                                                    sql
                                                };
                                                let arguments = query.arguments_text();
                                                view! {
                                                    <div class="flex items-start gap-3 p-3 rounded-lg border border-border bg-muted/30 hover:bg-muted/50 transition-colors group">
                                                        <Icon icon=icon attr:class="h-4 w-4 text-muted-foreground mt-0.5 shrink-0"/>
                                                        <div class="flex-1 min-w-0">
                                                            <p class="font-medium text-sm text-foreground break-words">{comment}</p>
                                                            <p class="text-xs text-muted-foreground font-mono mt-1 truncate">{detail}</p>
                                                            {(is_mcp && !arguments.is_empty()).then(|| view! {
                                                                <p class="text-xs text-muted-foreground font-mono truncate">{arguments}</p>
                                                            })}
                                                            {datasource.map(|ds| view! {
                                                                <div class="mt-2">
                                                                    <span class="inline-block px-2 py-1 rounded-md text-xs bg-secondary text-secondary-foreground">
                                                                        {ds}
                                                                    </span>
                                                                </div>
                                                            })}
                                                        </div>
                                                        // Edit button (pencil)
                                                        <button
                                                            type="button"
                                                            class=format!("{BTN_BASE} {BTN_GHOST} h-8 w-8 shrink-0 sm:opacity-0 sm:group-hover:opacity-100 transition-opacity")
                                                            on:click=move |_| set_editing_query_idx.set(Some(idx))
                                                        >
                                                            <Icon icon=phosphor_leptos::PENCIL_SIMPLE attr:class="h-4 w-4" />
                                                        </button>
                                                    </div>
                                                }.into_any()
                                            }
                                        }).collect_view();

                                        view! {
                                            <div class="space-y-2">
                                                {items}
                                            </div>
                                        }.into_any()
                                    }
                                }}

                                // Add Query button
                                <button
                                    type="button"
                                    class=format!("{BTN_BASE} {BTN_OUTLINE} {BTN_SM}")
                                    on:click=move |_| {
                                        set_queries.update(|qs| {
                                            qs.push(WatchQueryForm::new_sql());
                                        });
                                        set_editing_query_idx.set(Some(queries.get().len() - 1));
                                    }
                                >
                                    <Icon icon=phosphor_leptos::PLUS attr:class="h-4 w-4 mr-1"/>
                                    "Add Query"
                                </button>
                            </div>

                            // ── Schedule ────────────────────────────────────────────
                            <ScheduleSelector
                                value=Signal::derive(move || schedule.get())
                                on_change=on_schedule_change
                                timezone=Signal::derive(move || timezone.try_get().unwrap_or_default())
                                on_timezone_change=Callback::new(move |zone: String| set_timezone.set(zone))
                            />

                            // ── Slack Notifications ─────────────────────────────────
                            <SlackNotificationsSection
                                open=open
                                mode=Signal::derive(move || mode.get())
                                slack_channel_id=Signal::derive(move || slack_channel_id.get())
                                set_slack_channel_id=set_slack_channel_id
                            />

                            // ── Email Notifications ─────────────────────────────────
                            <div class="space-y-3">
                                <div class="flex items-center justify-between">
                                    <Label html_for="alert-emails-toggle">
                                        <span class="flex items-center gap-2">
                                            <Icon icon=phosphor_leptos::ENVELOPE attr:class="h-4 w-4"/>
                                            "Email Notifications"
                                        </span>
                                    </Label>
                                    <div class="flex items-center gap-2">
                                        <span class="text-xs text-muted-foreground">
                                            {move || if alert_emails_enabled.get() { "Enabled" } else { "Disabled" }}
                                        </span>
                                        <Switch
                                            checked=Signal::derive(move || alert_emails_enabled.get())
                                            on_change=Callback::new(move |val: bool| set_alert_emails_enabled.set(val))
                                        />
                                    </div>
                                </div>
                                <input
                                    id="alert-emails"
                                    type="text"
                                    class=move || {
                                        if alert_emails_enabled.get() {
                                            INPUT_CLASS.to_string()
                                        } else {
                                            format!("{INPUT_CLASS} opacity-50")
                                        }
                                    }
                                    prop:value=move || alert_emails.get()
                                    on:input=move |ev| set_alert_emails.set(event_target_value(&ev))
                                    placeholder="your@email.com, colleague@email.com"
                                    disabled=move || !alert_emails_enabled.get()
                                />
                                <p class="text-xs text-muted-foreground">
                                    {move || {
                                        if alert_emails_enabled.get() {
                                            if mode.get() == "report" {
                                                "Comma-separated email addresses to receive reports."
                                            } else {
                                                "Comma-separated email addresses to receive alerts."
                                            }
                                        } else {
                                            "Enable email notifications to configure recipients."
                                        }
                                    }}
                                </p>
                                {move || (!email_configured.get()).then(|| view! {
                                    <p class="text-xs text-warning-foreground">
                                        "This server has no email configured, so no email will be sent."
                                    </p>
                                })}
                            </div>

                            // ── Help text ───────────────────────────────────────────
                            <div class="rounded-lg bg-muted/50 p-4 text-sm text-muted-foreground">
                                <p class="font-medium text-foreground mb-2">"How it works"</p>
                                {move || {
                                    if mode.get() == "report" {
                                        view! {
                                            <ul class="space-y-1 text-xs">
                                                <li>"The AI will analyze your data based on your instructions"</li>
                                                <li>"A report summary will be sent on every scheduled run"</li>
                                                <li>"You can view all reports in the Alerts tab"</li>
                                            </ul>
                                        }.into_any()
                                    } else {
                                        view! {
                                            <ul class="space-y-1 text-xs">
                                                <li>"The AI will analyze your data based on your instructions"</li>
                                                <li>"If something noteworthy is found, you will receive an alert"</li>
                                                <li>"You can view all alerts in the Alerts tab"</li>
                                            </ul>
                                        }.into_any()
                                    }
                                }}
                            </div>
                        </form>
                    </div>

                    // ── AI column ──────────────────────────────────────
                    <div class=move || {
                        let base = "flex-1 min-h-0 min-w-0 flex flex-col";
                        if config_tab.get() == "ai" {
                            base.to_string()
                        } else {
                            format!("{base} hidden @3xl:flex")
                        }
                    }>
                        <WatchCopilot
                            watch_config_json=watch_config_json
                            is_editing=is_editing
                            editing_watch_name=editing_watch_name.try_get_value().unwrap_or_default()
                            on_watch_update=apply_watch_update
                            active=Signal::derive(move || open.get())
                        />
                    </div>
                </div>
            </div>
        </Modal>
    }
}

// ---------------------------------------------------------------------------
// WatchCopilot sub-component
// ---------------------------------------------------------------------------

/// AI copilot for watch creation/editing, rendered inline as tab content.
///
/// Follows the `ChartCopilot` pattern from `chart_builder.rs`.
#[component]
fn WatchCopilot(
    /// JSON-serialized current form state, used as context for the AI.
    #[prop(into)]
    watch_config_json: Signal<String>,
    /// Whether we are editing an existing watch (vs creating).
    is_editing: bool,
    /// Name of the watch being edited (empty in create mode).
    #[prop(into)]
    editing_watch_name: String,
    /// Callback when the AI sends a `watch_update` event.
    on_watch_update: Callback<serde_json::Value>,
    /// Whether the modal is open (controls session lifecycle).
    #[prop(into)]
    active: Signal<bool>,
) -> impl IntoView {
    let on_custom = Callback::new(move |(_event_name, data): (String, serde_json::Value)| {
        on_watch_update.run(data);
    });

    let placeholder = if is_editing {
        "Make it run hourly instead..."
    } else {
        "Alert me when daily revenue drops more than 10%..."
    };

    let empty_title = if is_editing {
        format!("Editing: {editing_watch_name}")
    } else {
        "What would you like to monitor?".to_string()
    };

    let empty_description = if is_editing {
        "Tell me what you'd like to change."
    } else {
        "Describe what data to watch and when to alert you."
    };

    let empty_icon_fn: Arc<dyn Fn() -> AnyView + Send + Sync> = Arc::new(move || {
        view! {
            <Icon icon=phosphor_leptos::EYE weight=IconWeight::Duotone size="64px" />
        }
        .into_any()
    });

    view! {
        <CopilotChat
            context_type="watch_copilot"
            context_content=watch_config_json
            context_label="Watch Configuration"
            active=active
            placeholder=placeholder.to_string()
            empty_icon=empty_icon_fn
            empty_title=empty_title
            empty_description=empty_description.to_string()
            custom_ws_events=vec!["watch_update".to_string()]
            on_custom_ws_event=on_custom
        />
    }
}

// ---------------------------------------------------------------------------
// Slack Notifications sub-component — feature-gated
// ---------------------------------------------------------------------------

/// Slack notifications section.
///
/// Fetches Slack status and channel list, then renders the appropriate UI
/// state: not installed, user not connected, loading, no channels, or the
/// channel selector dropdown. Matches the React WatchModal.jsx Slack section.
#[component]
fn SlackNotificationsSection(
    /// Whether the parent modal is open (drives resource fetches).
    #[prop(into)]
    open: Signal<bool>,
    /// Current watch mode ("alert" or "report").
    #[prop(into)]
    mode: Signal<String>,
    /// Currently selected Slack channel ID.
    #[prop(into)]
    slack_channel_id: Signal<String>,
    /// Setter for the selected Slack channel ID.
    set_slack_channel_id: WriteSignal<String>,
) -> impl IntoView {
    let slack_status_resource = Resource::new(
        move || open.get(),
        move |is_open| async move {
            if !is_open {
                return None;
            }
            crate::server_fns::slack::get_slack_status().await.ok()
        },
    );

    let slack_channels_resource = Resource::new(
        move || {
            let status = slack_status_resource.get().flatten();
            matches!(status, Some(ref s) if s.workspace_connected && s.user_connected)
        },
        move |should_fetch| async move {
            if !should_fetch {
                return Vec::<SlackChannel>::new();
            }
            crate::server_fns::slack::get_slack_channels()
                .await
                .unwrap_or_default()
        },
    );

    view! {
        <div class="space-y-2">
            <Label>
                <span class="flex items-center gap-2">
                    <Icon icon=phosphor_leptos::CHAT attr:class="h-4 w-4"/>
                    "Slack Notifications"
                </span>
            </Label>

            {move || {
                let status = slack_status_resource.get().flatten();
                match status {
                    // Still loading status
                    None => view! {
                        <div class="flex items-center gap-2 text-sm text-muted-foreground">
                            <Spinner />
                            <span>"Checking Slack status..."</span>
                        </div>
                    }.into_any(),

                    Some(ref status) if !status.workspace_connected => view! {
                        // Slack app not installed in workspace
                        <div class="flex items-start gap-2 p-3 bg-muted/50 rounded-lg text-sm text-muted-foreground">
                            <Icon icon=phosphor_leptos::WARNING attr:class="h-4 w-4 text-warning-foreground mt-0.5 shrink-0"/>
                            <span>
                                "Slack is not installed. Ask your workspace admin to connect Slack in Settings."
                            </span>
                        </div>
                    }.into_any(),

                    Some(ref status) if !status.user_connected => {
                        let label = if mode.get() == "report" { "reports" } else { "alerts" };
                        view! {
                            // User not connected to Slack
                            <div class="flex items-start gap-2 p-3 bg-muted/50 rounded-lg text-sm text-muted-foreground">
                                <Icon icon=phosphor_leptos::WARNING attr:class="h-4 w-4 text-warning-foreground mt-0.5 shrink-0"/>
                                <span>
                                    {format!("Connect your Slack account in Profile Settings to send {label} to Slack.")}
                                </span>
                            </div>
                        }.into_any()
                    },

                    Some(_) => {
                        // User is connected — show channel selector or loading/empty state
                        let channels = slack_channels_resource.get();
                        match channels {
                            None => view! {
                                <div class="flex items-center gap-2 text-sm text-muted-foreground">
                                    <Spinner />
                                    <span>"Loading channels..."</span>
                                </div>
                            }.into_any(),

                            Some(ref ch) if ch.is_empty() => view! {
                                <div class="flex items-start gap-2 p-3 bg-muted/50 rounded-lg text-sm text-muted-foreground">
                                    <Icon icon=phosphor_leptos::WARNING attr:class="h-4 w-4 text-warning-foreground mt-0.5 shrink-0"/>
                                    <span>
                                        "Invite the Kyomi app to a Slack channel first. Then refresh this page to see available channels."
                                    </span>
                                </div>
                            }.into_any(),

                            Some(ref channels) => {
                                let channel_options: Vec<(String, String)> = {
                                    let mut opts = vec![("none".to_string(), "None (no Slack notifications)".to_string())];
                                    for ch in channels {
                                        let label = if ch.is_private {
                                            format!("#{} (private)", ch.channel_name)
                                        } else {
                                            format!("#{}", ch.channel_name)
                                        };
                                        opts.push((
                                            ch.channel_id.clone(),
                                            label,
                                        ));
                                    }
                                    opts
                                };
                                let (channel_opts_sig, _) = signal(channel_options);
                                let select_val = Signal::derive(move || {
                                    let val = slack_channel_id.get();
                                    if val.is_empty() { "none".to_string() } else { val }
                                });
                                let mode_label = if mode.get() == "report" { "Reports" } else { "Alerts" };
                                view! {
                                    <Select
                                        value=select_val
                                        options=Signal::derive(move || channel_opts_sig.get())
                                        on_change=move |val: String| {
                                            if val == "none" {
                                                set_slack_channel_id.set(String::new());
                                            } else {
                                                set_slack_channel_id.set(val);
                                            }
                                        }
                                        placeholder="Select a channel"
                                    />
                                    <p class="text-xs text-muted-foreground">
                                        {format!("{mode_label} will be posted to this channel as Kyomi.")}
                                    </p>
                                }.into_any()
                            }
                        }
                    }
                }
            }}
        </div>
    }
}

