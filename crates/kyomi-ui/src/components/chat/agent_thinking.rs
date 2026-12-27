// SPDX-License-Identifier: AGPL-3.0-or-later

//! Agent Thinking UI Component
//!
//! Displays agent thinking events in an expandable/collapsible panel with a
//! live timer, auto-scroll, event icons, and multiple rendering variants.
//!
//! Ported from `apps/frontend/src/components/AgentThinking.jsx` (240 lines React).
//! CSS classes are copied verbatim from the React source.

use std::collections::HashMap;
use leptos::prelude::*;
use phosphor_leptos::Icon;
use super::thinking::{ThinkingEvent, TokenUsage, tool_execution_count};
use super::tool_schema_renderer;
use crate::server_fns::chat::get_thinking_event_detail;

/// What one entry's "more" has produced.
#[derive(Clone, Debug, PartialEq)]
enum FullText {
    Loaded(String),
    /// Shown as such; the next click fetches again.
    Failed,
}

/// A click on an entry's "more" / "less": collapses text that is showing and
/// returns `false`, otherwise returns `true`, for the caller to fetch it.
fn toggle_full_text(texts: &mut HashMap<String, FullText>, event_id: &str) -> bool {
    !matches!(texts.remove(event_id), Some(FullText::Loaded(_)))
}

/// Keeps what the fetch for `event_id` returned.
fn record_full_text(texts: &mut HashMap<String, FullText>, event_id: String, fetched: Option<String>) {
    let text = fetched.map_or(FullText::Failed, FullText::Loaded);
    texts.insert(event_id, text);
}

/// Rendering variant for the agent thinking panel.
///
/// Matches React's `variant` prop: `"inset" | "header-bar" | "tab" | "default"`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ThinkingVariant {
    /// Deep inset — recessed behind the message.
    #[default]
    Inset,
    /// Slim bar at top that expands downward.
    HeaderBar,
    /// Tab sticking out from top-left.
    Tab,
    /// Plain card (original floating card).
    Default,
}

impl ThinkingVariant {
    /// Parse from a string prop value — matches React's string variant prop.
    pub fn parse(s: &str) -> Self {
        match s {
            "inset" => Self::Inset,
            "header-bar" => Self::HeaderBar,
            "tab" => Self::Tab,
            _ => Self::Default,
        }
    }
}

/// Get the Lucide icon for a thinking event type.
///
/// Matches React's `getEventIcon()` semantics with proper Lucide icons.
fn get_event_icon(event_type: &str) -> AnyView {
    match event_type {
        "agent_start" => view! { <Icon icon=phosphor_leptos::ROBOT size="14px"/> }.into_any(),
        "agent_thought" => view! { <Icon icon=phosphor_leptos::CHAT_CIRCLE size="14px"/> }.into_any(),
        "tool_execution_start" => view! { <Icon icon=phosphor_leptos::WRENCH size="14px"/> }.into_any(),
        "tool_execution_end" => view! { <Icon icon=phosphor_leptos::CHECK_CIRCLE size="14px"/> }.into_any(),
        "agent_decision" => view! { <Icon icon=phosphor_leptos::TARGET size="14px"/> }.into_any(),
        "agent_complete" => view! { <Icon icon=phosphor_leptos::FLAG size="14px"/> }.into_any(),
        "error" => view! { <Icon icon=phosphor_leptos::WARNING size="14px"/> }.into_any(),
        _ => view! { <Icon icon=phosphor_leptos::FILE_TEXT size="14px"/> }.into_any(),
    }
}

/// Format a duration in milliseconds to a human-readable string.
///
/// Matches React's `formatDuration()` exactly:
/// - `< 1000ms` → `"Xms"`
/// - `>= 1000ms` → `"X.Xs"`
fn format_duration(duration_ms: u64) -> String {
    if duration_ms == 0 {
        return String::new();
    }
    if duration_ms < 1000 {
        format!("{}ms", duration_ms)
    } else {
        format!("{:.1}s", duration_ms as f64 / 1000.0)
    }
}

/// Format a timestamp string to HH:MM:SS.sss (24-hour, milliseconds).
///
/// Format a timestamp to `HH:MM:SS` (no milliseconds — the user doesn't
/// need that precision).
fn format_timestamp(timestamp: &str) -> String {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(timestamp) {
        dt.format("%H:%M:%S").to_string()
    } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%dT%H:%M:%S%.f")
    {
        dt.format("%H:%M:%S").to_string()
    } else {
        timestamp.to_string()
    }
}

/// Strip emojis from text — they clash with the sparkly logo in the header.
///
/// Matches React's `stripEmojis()` — removes Unicode emoji ranges and trims.
fn strip_emojis(text: &str) -> String {
    text.chars()
        .filter(|c| {
            let cp = *c as u32;
            // Filter out common emoji ranges (matching the React regex ranges).
            // Broad ranges are listed first; specific sub-ranges within them are
            // omitted to avoid unreachable pattern warnings.
            !matches!(cp,
                0x1F300..=0x1F9FF |  // Misc Symbols, Emoticons, Transport, etc.
                0x2300..=0x23FF |     // Misc Technical (covers 231A-231B, 23CF, 23E9-23FA, 23F1-23F2)
                0x25AA..=0x25FE |     // Geometric shapes subset
                0x2600..=0x26FF |     // Misc Symbols (covers 2614-2615, 2648-2653, 267F, 2693, etc.)
                0x2700..=0x27BF |     // Dingbats (covers 2702, 2705, 2708-270D, 270F, 2712, etc.)
                0x2934..=0x2935 |
                0x2B05..=0x2B07 |
                0x2B1B..=0x2B1C |
                0x2B50 |
                0x2B55 |
                0x3030 |
                0x303D |
                0x3297 |
                0x3299 |
                0x200D |             // Zero-width joiner (used in emoji sequences)
                0xFE0F              // Variation selector (emoji presentation)
            )
        })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Render tool schema data from a thinking event.
///
/// Delegates to `tool_schema_renderer::render_tool_schema()` which has dedicated
/// renderers for each tool type (query results, cost estimates, dashboards, etc.).
fn render_tool_schema(schema: serde_json::Value) -> impl IntoView {
    view! {
        <div class="mt-1.5 text-xs bg-muted rounded px-2 py-1.5">
            {tool_schema_renderer::render_tool_schema(schema)}
        </div>
    }
}

/// Format a token count with comma separators (e.g., 12345 → "12,345").
fn format_token_count(n: u64) -> String {
    if n == 0 {
        return "0".to_string();
    }
    let s = n.to_string();
    let mut result = String::new();
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

/// Agent Thinking UI component.
///
/// Displays agent thinking events in an expandable/collapsible panel with a
/// live timer while active, auto-scroll on new events, and variant-based styling.
///
/// Matches React's `AgentThinking` component exactly (layout, classes, behavior).
///
/// Props accept either `Signal<T>` directly or plain `T` values — Leptos's
/// `#[prop(into)]` converts plain values via `Signal::stored(value)`, so
/// callers that pass static data (e.g. `execution_log_viewer`) need no changes.
#[component]
pub fn AgentThinking(
    /// List of thinking events to display.
    #[prop(into, default = Signal::stored(vec![]))]
    thinking_events: Signal<Vec<ThinkingEvent>>,
    /// Whether the agent is currently actively thinking.
    #[prop(into, default = Signal::stored(false))]
    is_active: Signal<bool>,
    /// Visual variant: "inset", "header-bar", "tab", or "default".
    #[prop(default = "inset")]
    variant: &'static str,
    /// Token usage information (prompt + completion counts).
    #[prop(into, default = Signal::stored(None))]
    token_usage: Signal<Option<TokenUsage>>,
    /// Message ID — needed for fetching full reasoning text on demand.
    #[prop(into, default = Signal::stored(String::new()))]
    message_id: Signal<String>,
    /// Optional start time in milliseconds (from `js_sys::Date::now()`).
    /// When provided, the live timer measures elapsed time from this value
    /// instead of from the moment the component mounts. This prevents the
    /// timer from resetting when the parent re-renders and re-mounts the
    /// component with new events.
    #[prop(optional)]
    start_time_ms: Option<f64>,
) -> impl IntoView {
    let variant = ThinkingVariant::parse(variant);

    // -- State --
    let (is_expanded, set_is_expanded) = signal(false);
    let (elapsed_time, set_elapsed_time) = signal(0u64);

    // Refs for auto-scroll
    let thinking_end_ref = NodeRef::<leptos::html::Div>::new();
    let scroll_container_ref = NodeRef::<leptos::html::Div>::new();

    // -- Live timer: reactive, starts/stops based on is_active signal --
    // Uses gloo_timers::callback::Interval on WASM, no-op on SSR.
    #[cfg(target_arch = "wasm32")]
    {
        use send_wrapper::SendWrapper;

        let interval_handle: StoredValue<Option<SendWrapper<gloo_timers::callback::Interval>>> =
            StoredValue::new(None);
        let timer_start: StoredValue<Option<f64>> = StoredValue::new(start_time_ms);

        Effect::new(move |_| {
            if is_active.get() {
                let already_running = interval_handle.with_value(|h| h.is_some());
                if !already_running {
                    let start = timer_start.try_get_value().flatten().unwrap_or_else(|| {
                        let now = js_sys::Date::now();
                        timer_start.set_value(Some(now));
                        now
                    });
                    let interval = gloo_timers::callback::Interval::new(100, move || {
                        let now = js_sys::Date::now();
                        set_elapsed_time.try_set((now - start) as u64);
                    });
                    interval_handle.set_value(Some(SendWrapper::new(interval)));
                }
            } else {
                interval_handle.set_value(None);
            }
        });

        on_cleanup(move || {
            interval_handle.set_value(None);
        });
    }

    // Suppress unused warnings on SSR
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (set_elapsed_time, start_time_ms);
    }

    // Follow the newest step until the reader scrolls up or opens a thought,
    // and again once they are back at the bottom.
    let follow = StoredValue::new(true);
    let last_scroll_top = StoredValue::new(0);
    // Where the list is scrolled to, and whether that is at its bottom.
    let position = move || {
        let guard = scroll_container_ref.try_read_untracked()?;
        let el = guard.as_ref()?;
        let top = el.scroll_top();
        Some((top, el.scroll_height() - top - el.client_height() < 30))
    };
    let on_scroll = move |_: web_sys::Event| {
        let Some((top, at_bottom)) = position() else {
            return;
        };
        if at_bottom {
            follow.try_set_value(true);
        } else if last_scroll_top.try_get_value().is_some_and(|last| top < last) {
            follow.try_set_value(false);
        }
        last_scroll_top.try_set_value(top);
    };

    // -- Auto-scroll: scroll to bottom when events change or panel expands --
    #[cfg(target_arch = "wasm32")]
    {
        Effect::new(move |_| {
            let events = thinking_events.get();
            if is_expanded.get() && !events.is_empty() && follow.try_get_value().unwrap_or(false) {
                // Scroll the inner container to the bottom — NOT the page.
                // Using scrollIntoView on the sentinel would scroll the entire
                // page, which is jarring. Instead, set scrollTop on the
                // overflow container directly.
                if let Some(guard) = scroll_container_ref.try_read_untracked()
                    && let Some(el) = guard.as_ref() {
                        el.set_scroll_top(el.scroll_height());
                    }
            }
        });
    }

    // -- Derived data --
    let latest_event = Signal::derive(move || thinking_events.get().last().cloned());

    let tool_executions_count = Signal::derive(move || {
        thinking_events
            .try_get()
            .map_or(0, |events| tool_execution_count(&events))
    });

    let total_duration = Signal::derive(move || {
        latest_event.get()
            .and_then(|e| e.duration_ms)
            .unwrap_or(0)
    });

    // Current title: only show while actively processing, strip emojis
    let current_title = Signal::derive(move || {
        if is_active.get() {
            latest_event.get().map(|e| strip_emojis(&e.title))
        } else {
            None
        }
    });

    // Unified display duration — elapsed when active, total when complete.
    let display_duration = Signal::derive(move || {
        if is_active.get() { elapsed_time.get() } else { total_duration.get() }
    });

    // What each entry's "more" has produced, by event_id; absent = collapsed.
    let (full_texts, set_full_texts) = signal(HashMap::<String, FullText>::new());

    // -- Content renderer (shared across variants) --
    let render_content = move || {
        view! {
            // Header — always visible, clickable to expand/collapse
            <div
                class="flex items-center justify-between cursor-pointer h-8"
                on:click=move |_| set_is_expanded.update(|v| *v = !*v)
            >
                <div class="flex items-center gap-2 min-w-0 flex-1">
                    <img
                        src=move || if is_active.get() { "/kyomi_animated_logo.svg" } else { "/kyomi_small_logo.svg" }
                        alt=move || if is_active.get() { "Processing" } else { "Thinking" }
                        class="w-4 h-4 flex-shrink-0"
                    />
                    {move || current_title.get().map(|title| {
                        view! {
                            <span class="text-xs text-muted-foreground truncate">{title}</span>
                        }
                    })}
                </div>
                <div class="flex items-center gap-2 flex-shrink-0">
                    <span
                        class="text-xs text-muted-foreground font-mono whitespace-nowrap"
                        title=move || {
                            token_usage.get()
                                .filter(|tu| tu.context_tokens > 0 && tu.context_window > 0)
                                .map(|tu| format!(
                                    "Context window usage \u{2014} {} of {} tokens",
                                    format_token_count(tu.context_tokens),
                                    format_token_count(tu.context_window)
                                ))
                                .unwrap_or_default()
                        }
                    >
                        {move || format!(
                            "{} tools \u{2022} {}",
                            tool_executions_count.get(),
                            format_duration(display_duration.get())
                        )}
                    </span>
                    <Icon
                        icon=phosphor_leptos::CARET_DOWN
                        attr:class=move || format!(
                            "w-3.5 h-3.5 text-muted-foreground transition-transform {}",
                            if is_expanded.get() { "rotate-180" } else { "" }
                        )
                        size="14px"
                    />
                </div>
            </div>

            // Expanded event list — simple rows, no nested cards
            <div
                node_ref=scroll_container_ref
                on:scroll=on_scroll
                class="overflow-y-auto transition-all duration-200 ease-in-out"
                style=move || format!(
                    "max-height: {}; opacity: {}; scroll-behavior: smooth;",
                    if is_expanded.get() { "24rem" } else { "0" },
                    if is_expanded.get() { "1" } else { "0" },
                )
            >
                <div class="border-t border-border mt-1 pt-1">
                    // Keyed by position and content, so a row is replaced only
                    // when its own step changes: a thought being written leaves
                    // the other rows, and their "more" buttons, in place.
                    <For
                        each=move || { thinking_events.get().into_iter().enumerate().collect::<Vec<_>>() }
                        key=|(index, event)| (*index, format!("{event:?}"))
                        children=move |(_, event)| {
                            let icon = get_event_icon(&event.event_type);
                            let title = event.title.clone();
                            let description = event.description.clone();
                            let has_full_text = event.has_full_text;
                            let event_id = event.event_id.clone();
                            let duration_ms = event.duration_ms;
                            let timestamp = format_timestamp(&event.timestamp);

                            // Extract schema from event.data for tool result rendering.
                            // Matches React: event.data?.schema → ToolSchemaRenderer
                            let schema = event.data.as_ref()
                                .and_then(|d| d.get("schema"))
                                .cloned();

                            view! {
                                <div class="flex items-start gap-2.5 py-2 px-1">
                                    <div class="flex-shrink-0 mt-0.5 text-muted-foreground">
                                        {icon}
                                    </div>
                                    <div class="flex-1 min-w-0">
                                        <div class="flex items-center justify-between gap-2">
                                            <span class="text-xs font-medium text-foreground truncate">
                                                {title}
                                            </span>
                                            <span class="text-xs text-muted-foreground font-mono whitespace-nowrap flex-shrink-0">
                                                {duration_ms.map(|d| format!("{} ", format_duration(d))).unwrap_or_default()}
                                                {timestamp}
                                            </span>
                                        </div>
                                        {description.map(|desc| {
                                            let eid = event_id.clone();
                                            let full_text = {
                                                let eid = eid.clone();
                                                Signal::derive(move || full_texts.try_get().and_then(|texts| texts.get(&eid).cloned()))
                                            };
                                            view! {
                                                <p class="text-xs text-muted-foreground mt-0.5 whitespace-pre-wrap">
                                                    {move || match full_text.get() {
                                                        Some(FullText::Loaded(text)) => text,
                                                        Some(FullText::Failed) | None => desc.clone(),
                                                    }}
                                                </p>
                                                {move || (full_text.get() == Some(FullText::Failed)).then(|| view! {
                                                    <p class="text-xs text-error-foreground mt-0.5">"Full text not available"</p>
                                                })}
                                                {if has_full_text {
                                                    let eid_toggle = eid.clone();
                                                    let eid_fetch = eid.clone();
                                                    Some(view! {
                                                        <button
                                                            class="text-xs text-primary hover:underline mt-0.5 cursor-pointer"
                                                            on:click=move |e| {
                                                                e.stop_propagation();
                                                                // Opening a thought stops the following; closing one
                                                                // resumes it if that leaves the reader at the bottom,
                                                                // which no scroll event reports for a short list.
                                                                if matches!(full_text.get_untracked(), Some(FullText::Loaded(_))) {
                                                                    request_animation_frame(move || {
                                                                        if position().is_some_and(|(_, at_bottom)| at_bottom) {
                                                                            follow.try_set_value(true);
                                                                        }
                                                                    });
                                                                } else {
                                                                    follow.try_set_value(false);
                                                                }
                                                                let fetch = set_full_texts
                                                                    .try_update(|texts| toggle_full_text(texts, &eid_toggle))
                                                                    .unwrap_or(false);
                                                                if fetch {
                                                                    let eid = eid_fetch.clone();
                                                                    let mid = message_id.get_untracked();
                                                                    leptos::task::spawn_local(async move {
                                                                        let fetched = get_thinking_event_detail(mid, eid.clone())
                                                                            .await
                                                                            .ok()
                                                                            .flatten();
                                                                        set_full_texts.try_update(|texts| record_full_text(texts, eid, fetched));
                                                                    });
                                                                }
                                                            }
                                                        >
                                                            {move || match full_text.get() {
                                                                Some(FullText::Loaded(_)) => "less",
                                                                Some(FullText::Failed) | None => "more",
                                                            }}
                                                        </button>
                                                    })
                                                } else {
                                                    None
                                                }}
                                            }
                                        })}
                                        // Tool schema/result rendering
                                        {schema.map(render_tool_schema)}
                                    </div>
                                </div>
                            }
                        }
                    />
                    <div node_ref=thinking_end_ref />
                </div>
            </div>
        }
    };

    // -- Variant rendering --
    // All variants now use a clean, minimal container. The Inset variant
    // (default for chat messages) no longer bleeds with bg-accent.
    match variant {
        ThinkingVariant::Inset => {
            // Subtle top section inside the message card — no background bleed
            view! {
                <div class="mb-3 pb-3 border-b border-border" data-testid="agent-thinking">
                    {render_content()}
                </div>
            }
            .into_any()
        }
        ThinkingVariant::HeaderBar => {
            // Slim bar at top that expands downward
            view! {
                <div class="mb-3 -mx-6 -mt-4 border-b border-border overflow-hidden" data-testid="agent-thinking">
                    <div class="py-1 px-4">
                        {render_content()}
                    </div>
                </div>
            }
            .into_any()
        }
        ThinkingVariant::Tab => {
            // Tab — same as header bar (tab variant was unused and had emoji)
            view! {
                <div class="mb-3 border-b border-border" data-testid="agent-thinking">
                    {render_content()}
                </div>
            }
            .into_any()
        }
        ThinkingVariant::Default => {
            // Plain section with bottom border
            view! {
                <div class="mb-3 pb-3 border-b border-border" data-testid="agent-thinking">
                    {render_content()}
                </div>
            }
            .into_any()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetched_text_shows_until_the_next_click_collapses_it() {
        let mut texts = HashMap::new();
        assert!(toggle_full_text(&mut texts, "e1"), "the first click fetches");
        record_full_text(&mut texts, "e1".into(), Some("all of it".into()));
        assert_eq!(texts.get("e1"), Some(&FullText::Loaded("all of it".into())));
        assert!(!toggle_full_text(&mut texts, "e1"), "the next click collapses");
        assert!(texts.is_empty());
    }

    #[test]
    fn a_failed_fetch_is_asked_again_by_the_next_click() {
        let mut texts = HashMap::new();
        record_full_text(&mut texts, "e1".into(), None);
        assert_eq!(texts.get("e1"), Some(&FullText::Failed), "the failure is shown");
        assert!(toggle_full_text(&mut texts, "e1"));
    }
}
