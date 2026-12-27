// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat message bubble component.
//!
//! Renders a single chat message — user messages right-aligned with primary
//! background, assistant messages full-width with card background. Includes
//! agent thinking header, markdown rendering, pin/save actions, and sender
//! attribution with relative timestamps.
//!
//! Ported from `apps/frontend/src/pages/Chat.jsx` `ChatMessage` component
//! (lines 35-203). CSS classes are copied verbatim from the React source.

use leptos::prelude::*;
use phosphor_leptos::Icon;
use crate::components::chat::{
    AgentMessageBody, LocalAgentErrorControls, LocalAgentPermissionCard, ThinkingState,
};
use crate::components::Tooltip;
use crate::server_fns::chat::{ChatMessageItem, SessionDetail};
use kyomi_types::local_agent::PermissionRequestView;

use super::format_relative_time;

// ─── Chat Message Component ─────────────────────────────────────────────────

/// A single chat message bubble.
///
/// Matches the React `ChatMessage` memo component exactly:
/// - User messages: right-aligned, primary background, sender + timestamp below
/// - Assistant messages: full-width, card background, thinking header, markdown
///   content, footer with sender + timestamp + pin/save actions
///
/// Props match the React component's destructured props.
// Props current_session_id, session_metadata, and on_message_update are part
// of the component API but will be wired in Phases 9-10 (session header,
// markdown renderer chat extensions). Suppress warnings until then.
#[component]
pub fn ChatMessage(
    /// The message data to render.
    message: ChatMessageItem,
    /// The latest version of this message from the page's messages signal,
    /// reactive as streamed chunks and terminal updates arrive.
    live_message: Signal<ChatMessageItem>,
    /// Thinking state for this message (events, isActive, tokenUsage).
    thinking_state: Signal<ThinkingState>,
    /// Whether any message is currently streaming.
    is_streaming: Signal<bool>,
    /// The message ID currently being streamed to (if any).
    active_message_id: Signal<Option<String>>,
    /// Current session ID (for MarkdownRenderer context).
    current_session_id: Signal<Option<String>>,
    /// Session metadata (shared status, owner info).
    session_metadata: Signal<SessionDetail>,
    /// Current user's ID for determining "is mine" alignment.
    current_user_id: String,
    /// Callback when pin/unpin is toggled — receives message_id.
    on_toggle_pin: Callback<String>,
    /// Callback to open save-to-dashboard modal — receives message content.
    on_open_dashboard_modal: Callback<String>,
    /// Callback to show chart info modal — receives the chart YAML spec.
    on_show_chart_info: Callback<String>,
    /// Callback when message content is updated — receives (message_id, new_content).
    on_message_update: Callback<(String, String)>,
    /// Reactive pin state — derived from the messages signal so updates propagate.
    is_pinned: Signal<bool>,
    /// Changes when the relative times ("Just now") should be recomputed.
    times_as_of: Signal<(usize, bool)>,
    /// Whether this build has a local coding-agent host (desktop only).
    local_agents_available: Signal<bool>,
    /// The chat's pending local-agent permission requests.
    permission_requests: Signal<Vec<PermissionRequestView>>,
) -> impl IntoView {
    // These props are part of the API but will be wired in later phases.
    let _ = (&current_session_id, &session_metadata, &on_message_update);

    // ── Determine alignment and sender ──────────────────────────────────

    // In shared conversations, check sent_by.user_id.
    // In private conversations, sent_by is None, so all user messages are "mine".
    // Matches React: message.sender === 'user' && (!message.sent_by || message.sent_by.user_id === currentUser?.user_id)
    let is_user_message = message.message_type == "user";
    let is_my_message = is_user_message
        && match &message.sent_by {
            Some(sent_by) => sent_by.user_id == current_user_id,
            None => true,
        };

    // Sender name logic — matches React exactly:
    // For assistant messages: always "Kyomi"
    // For user messages: use sent_by.display_name if available, otherwise "You"
    let sender_name = if message.message_type == "assistant" {
        "Kyomi".to_string()
    } else {
        message
            .sent_by
            .as_ref()
            .map(|sb| sb.display_name.clone())
            .unwrap_or_else(|| "You".to_string())
    };

    // Clone message fields we need in closures
    let message_id_for_pin = message.message_id.clone();
    let message_id_for_thinking = message.message_id.clone();
    let message_content = message.content.clone();
    let message_timestamp = message.timestamp.clone();
    let message_timestamp_user = message.timestamp.clone();
    let sender_name_footer = sender_name.clone();
    let sender_name_user = sender_name.clone();

    // ── Render ──────────────────────────────────────────────────────────

    if is_my_message {
        // ── User message (mine) — right-aligned ─────────────────────────
        let ts_display = Signal::derive(move || {
            times_as_of.track();
            format_relative_time(&message_timestamp_user)
        });
        view! {
            <div class="flex flex-col items-end">
                <div
                    id=format!("message-{}", message.message_id)
                    class="max-w-sm sm:max-w-md lg:max-w-lg xl:max-w-2xl px-4 py-3 text-primary-foreground bg-primary rounded-2xl shadow-sm"
                >
                    <div class="text-sm">
                        {message_content}
                    </div>
                </div>
                // Sender name + timestamp below user message
                <div class="text-xs text-muted-foreground mt-1 px-1 text-right">
                    {sender_name_user}" \u{00B7} "{ts_display}
                </div>
            </div>
        }
        .into_any()
    } else if is_user_message {
        // ── User message (someone else's in shared conversation) — left-aligned
        let ts_display = Signal::derive(move || {
            times_as_of.track();
            format_relative_time(&message_timestamp_user)
        });
        view! {
            <div class="flex flex-col items-start">
                <div
                    id=format!("message-{}", message.message_id)
                    class="max-w-sm sm:max-w-md lg:max-w-lg xl:max-w-2xl px-4 py-3 text-primary-foreground bg-primary rounded-2xl shadow-sm"
                >
                    <div class="text-sm">
                        {message_content}
                    </div>
                </div>
                // Sender name + timestamp below user message
                <div class="text-xs text-muted-foreground mt-1 px-1 text-left">
                    {sender_name_user}" \u{00B7} "{ts_display}
                </div>
            </div>
        }
        .into_any()
    } else {
        // ── Assistant message — full width ───────────────────────────────

        // Everything below is a memo, so a message is updated only when its own
        // value changes, not on every chunk of another message.

        // Messages loaded from the database have thinking_events as JSON values.
        // Parse them into ThinkingEvent structs for the AgentThinking component.
        let stored_raw = Memo::new(move |_| {
            live_message
                .try_get()
                .map(|message| (message.thinking_events, message.token_usage))
                .unwrap_or_default()
        });
        let stored_thinking = Memo::new(move |_| {
            let (events, usage) = stored_raw.try_get().unwrap_or_default();
            ThinkingState {
                events: events
                    .into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect(),
                token_usage: usage.and_then(|v| serde_json::from_value(v).ok()),
                ..Default::default()
            }
        });

        // Thinking state signal that merges stored (DB) events with live streaming events.
        let merged_thinking_state = Memo::new(move |_| {
            let stored = stored_thinking.try_get().unwrap_or_default();
            let Some(live) = thinking_state.try_get() else {
                return stored;
            };
            ThinkingState {
                events: if !live.events.is_empty() {
                    live.events
                } else {
                    stored.events
                },
                token_usage: live.token_usage.or(stored.token_usage),
                is_active: live.is_active,
                cancelled: live.cancelled,
            }
        });

        // The keyed <For> child is created once per message id; derive the
        // content, status and local-agent error reactively so streamed chunks
        // and a terminal error/complete update reach the mounted bubble.
        let content_signal = Memo::new(move |_| {
            live_message.try_get().map(|message| message.content).unwrap_or_default()
        });
        let live_status = Memo::new(move |_| {
            live_message.try_get().map(|message| message.status).unwrap_or_default()
        });
        let live_local_agent_error = Memo::new(move |_| {
            live_message.try_get().and_then(|message| message.local_agent_error)
        });

        let msg_id_for_streaming = message.message_id.clone();
        let is_streaming_this_msg = Memo::new(move |_| {
            is_streaming.try_get().unwrap_or(false)
                && active_message_id.try_get().flatten().as_deref() == Some(&msg_id_for_streaming)
        });

        // KYO-493: a row the stuck-row sweep reclassified as `interrupted`
        // renders as exactly that — a muted note — instead of a blank
        // bubble the reader waits on forever. Whatever partial content the
        // incremental flushes managed to land stays visible above the note.
        let show_interrupted = Memo::new(move |_| {
            live_status.try_get().unwrap_or_default() == "interrupted"
                && !is_streaming_this_msg.try_get().unwrap_or(false)
        });

        // force_show_thinking: true when this is the active streaming message but
        // no thinking events have arrived yet (timer must start immediately).
        let message_id_for_force = message_id_for_thinking.clone();
        let force_show_thinking = Memo::new(move |_| {
            is_streaming.try_get().unwrap_or(false)
                && active_message_id.try_get().flatten().as_deref() == Some(&message_id_for_force)
        });

        let ts_display_assistant = Signal::derive(move || {
            times_as_of.track();
            format_relative_time(&message_timestamp)
        });
        let sender_name_footer = StoredValue::new(sender_name_footer);
        // Store String values so they can be accessed by Fn closures (not FnOnce).
        let message_id_for_pin = StoredValue::new(message_id_for_pin);

        view! {
            <div class="flex flex-col items-start">
                <div
                    id=format!("message-{}", message.message_id)
                    class="w-full px-6 py-4 bg-card border border-border rounded-2xl shadow-sm overflow-hidden"
                >
                    <AgentMessageBody
                        message_id=Signal::stored(message_id_for_thinking.clone())
                        content=content_signal
                        thinking_state=Signal::from(merged_thinking_state)
                        is_streaming=is_streaming_this_msg
                        force_show_thinking=force_show_thinking
                        on_chart_info=on_show_chart_info
                    />
                    <Show when=move || {
                        local_agents_available.get() && live_status.get() == "in_progress"
                    }>
                        <For
                            each=move || permission_requests.get()
                            key=|request| request.request_id.clone()
                            children=move |request| view! {
                                <LocalAgentPermissionCard
                                    session_id=current_session_id
                                    request=request
                                />
                            }
                        />
                    </Show>
                    <LocalAgentErrorControls
                        session_id=current_session_id
                        status=live_status.into()
                        local_agent_error=live_local_agent_error.into()
                        local_agents_available=local_agents_available
                    />
                    <Show when=move || show_interrupted.get()>
                        <div class="text-xs text-muted-foreground mt-2">
                            "Response interrupted"
                        </div>
                    </Show>
                </div>

                // Footer: sender · timestamp on left, pin + save-to-dashboard on right.
                // Only shown when message has content. Matches React Chat.jsx lines 119-161.
                <Show when=move || {
                    !content_signal
                        .try_get()
                        .unwrap_or_default()
                        .is_empty()
                }>
                    <div class="w-full flex items-center justify-between gap-2 mt-1 px-1">
                        <div class="text-xs text-muted-foreground">
                            {sender_name_footer.try_get_value().unwrap_or_default()}" \u{00B7} "{ts_display_assistant}
                        </div>
                        <div class="flex items-center gap-3">
                            <Tooltip content="Pin / Unpin message">
                                <button
                                    class=move || {
                                        let base = "text-xs transition-colors flex items-center gap-1 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring rounded";
                                        if is_pinned.try_get().unwrap_or(false) {
                                            format!("{base} text-primary hover:text-primary/80")
                                        } else {
                                            format!("{base} text-muted-foreground hover:text-foreground")
                                        }
                                    }
                                    aria-label=move || if is_pinned.try_get().unwrap_or(false) { "Unpin message" } else { "Pin message" }
                                    on:click=move |_| { let Some(mid) = message_id_for_pin.try_get_value() else { return }; on_toggle_pin.run(mid) }
                                >
                                    <Icon icon=phosphor_leptos::STAR attr:class=move || if is_pinned.try_get().unwrap_or(false) { "fill-current" } else { "" } size="16px" />
                                </button>
                            </Tooltip>
                            <Tooltip content="Save to Dashboard">
                                <button
                                    class="text-xs text-muted-foreground hover:text-primary transition-colors flex items-center gap-1 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring rounded"
                                    aria-label="Save to Dashboard"
                                    on:click=move |_| {
                                        on_open_dashboard_modal.run(live_message.get_untracked().content)
                                    }
                                >
                                    <Icon icon=phosphor_leptos::DOWNLOAD_SIMPLE size="16px" />
                                    <span>"Save to Dashboard"</span>
                                </button>
                            </Tooltip>
                        </div>
                    </div>
                </Show>
            </div>
        }
        .into_any()
    }
}

#[cfg(all(test, feature = "ssr"))]
mod tests {
    use super::*;
    use crate::components::chat::ThinkingState;
    use kyomi_types::local_agent::{AuthMethodKind, AuthMethodView, LocalAgentErrorKind};

    fn message(
        status: &str,
        local_agent_error: Option<LocalAgentErrorKind>,
    ) -> ChatMessageItem {
        ChatMessageItem {
            message_id: "answer-1".into(),
            message_type: "assistant".into(),
            content: "Test Agent stopped unexpectedly (exit code 1).".into(),
            timestamp: "2026-12-19T00:00:00Z".into(),
            pinned: false,
            status: status.into(),
            sent_by: None,
            thinking_events: Vec::new(),
            token_usage: None,
            local_agent_error,
        }
    }

    fn render_item(message: ChatMessageItem, live_message: ChatMessageItem, available: bool) -> String {
        Owner::new().with(|| {
            view! {
                <ChatMessage
                    message=message.clone()
                    live_message=Signal::stored(live_message)
                    thinking_state=Signal::stored(ThinkingState::default())
                    is_streaming=Signal::stored(false)
                    active_message_id=Signal::stored(None::<String>)
                    current_session_id=Signal::stored(Some("chat-1".to_string()))
                    session_metadata=Signal::stored(SessionDetail::default())
                    current_user_id="user-1".to_string()
                    on_toggle_pin=Callback::new(|_: String| {})
                    on_open_dashboard_modal=Callback::new(|_: String| {})
                    on_show_chart_info=Callback::new(|_: String| {})
                    on_message_update=Callback::new(|_: (String, String)| {})
                    is_pinned=Signal::stored(false)
                    times_as_of=Signal::stored((1, false))
                    local_agents_available=Signal::stored(available)
                    permission_requests=Signal::stored(Vec::new())
                />
            }
            .to_html()
        })
    }

    fn render(
        status: &str,
        local_agent_error: Option<LocalAgentErrorKind>,
        available: bool,
    ) -> String {
        let message = message(status, local_agent_error);
        render_item(message.clone(), message, available)
    }

    #[test]
    fn footer_and_save_follow_the_live_content_not_the_mount_snapshot() {
        let initial = {
            let mut message = message("in_progress", None);
            message.content.clear();
            message
        };
        let mut live = initial.clone();
        live.content = "streamed answer".into();
        let html = render_item(initial, live, true);
        assert!(html.contains("Save to Dashboard"), "{html}");
        assert!(html.contains("Pin message"), "{html}");
    }

    #[test]
    fn steps_follow_the_live_message_not_the_mount_snapshot() {
        let mut initial = message("in_progress", None);
        initial.content.clear();
        let mut live = initial.clone();
        live.thinking_events = vec![serde_json::json!({
            "event_id": "thought-1",
            "event_type": "agent_thought",
            "timestamp": "2026-12-19T00:00:01Z",
            "title": "Planning",
            "description": "Counting the seatings."
        })];
        let html = render_item(initial, live, true);
        assert!(html.contains("Counting the seatings."), "{html}");
    }

    fn permission_request() -> PermissionRequestView {
        PermissionRequestView {
            request_id: "req-1".into(),
            tool_call: kyomi_types::local_agent::PermissionToolCallView {
                title: Some("Write notes".into()),
                kind: Some("edit".into()),
                raw_input: None,
                content: Vec::new(),
            },
            options: vec![kyomi_types::local_agent::PermissionOptionView {
                option_id: "allow".into(),
                name: "Allow once".into(),
                kind: "allow_once".into(),
            }],
        }
    }

    fn render_with_permissions(
        status: &str,
        available: bool,
        permissions: Vec<PermissionRequestView>,
    ) -> String {
        let message = message(status, None);
        Owner::new().with(|| {
            view! {
                <ChatMessage
                    message=message.clone()
                    live_message=Signal::stored(message)
                    thinking_state=Signal::stored(ThinkingState::default())
                    is_streaming=Signal::stored(false)
                    active_message_id=Signal::stored(None::<String>)
                    current_session_id=Signal::stored(Some("chat-1".to_string()))
                    session_metadata=Signal::stored(SessionDetail::default())
                    current_user_id="user-1".to_string()
                    on_toggle_pin=Callback::new(|_: String| {})
                    on_open_dashboard_modal=Callback::new(|_: String| {})
                    on_show_chart_info=Callback::new(|_: String| {})
                    on_message_update=Callback::new(|_: (String, String)| {})
                    is_pinned=Signal::stored(false)
                    times_as_of=Signal::stored((1, false))
                    local_agents_available=Signal::stored(available)
                    permission_requests=Signal::stored(permissions)
                />
            }
            .to_html()
        })
    }

    #[test]
    fn permission_card_renders_only_under_a_running_message_with_a_host() {
        let running = render_with_permissions("in_progress", true, vec![permission_request()]);
        assert!(running.contains("Write notes"), "{running}");
        assert!(running.contains("Allow once"), "{running}");

        let finished = render_with_permissions("complete", true, vec![permission_request()]);
        assert!(!finished.contains("Write notes"), "{finished}");
        assert!(!finished.contains("Allow once"), "{finished}");

        let no_host = render_with_permissions("in_progress", false, vec![permission_request()]);
        assert!(!no_host.contains("Write notes"), "{no_host}");
        assert!(!no_host.contains("Allow once"), "{no_host}");

        let resolved = render_with_permissions("in_progress", true, Vec::new());
        assert!(!resolved.contains("Write notes"), "{resolved}");
        assert!(!resolved.contains("Allow once"), "{resolved}");
    }

    #[test]
    fn error_bubble_shows_restart_only_for_an_error_crashed_message_with_a_host() {
        let html = render("error", Some(LocalAgentErrorKind::Crashed), true);
        assert!(html.contains("Restart agent"), "{html}");
        assert!(html.contains("Test Agent stopped unexpectedly"), "{html}");

        for status in ["cancelled", "complete", "in_progress", "interrupted"] {
            let html = render(status, Some(LocalAgentErrorKind::Crashed), true);
            assert!(!html.contains("Restart agent"), "{status}: {html}");
        }
        let no_host = render("error", Some(LocalAgentErrorKind::Crashed), false);
        assert!(!no_host.contains("Restart agent"), "{no_host}");
    }

    #[test]
    fn error_bubble_shows_sign_in_only_for_an_error_auth_required_message() {
        let error = LocalAgentErrorKind::AuthRequired {
            methods: vec![
                AuthMethodView {
                    id: "login".into(),
                    name: "Test login".into(),
                    description: None,
                    kind: AuthMethodKind::Agent,
                },
                AuthMethodView {
                    id: "terminal".into(),
                    name: "CLI login".into(),
                    description: None,
                    kind: AuthMethodKind::Terminal {
                        command: "claude /login".into(),
                    },
                },
            ],
        };
        let html = render("error", Some(error.clone()), true);
        assert!(html.contains("Test login"), "{html}");
        assert!(html.contains("claude /login"), "{html}");
        assert_eq!(
            html.matches(r#"aria-label="Sign in with "#).count(),
            1,
            "{html}"
        );

        let cancelled = render("cancelled", Some(error.clone()), true);
        assert!(!cancelled.contains("Test login"), "{cancelled}");
        assert!(!cancelled.contains("claude /login"), "{cancelled}");

        let no_host = render("error", Some(error), false);
        assert!(!no_host.contains("Test login"), "{no_host}");
        assert!(!no_host.contains("claude /login"), "{no_host}");
    }
}
