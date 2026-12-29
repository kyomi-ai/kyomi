// SPDX-License-Identifier: AGPL-3.0-or-later

//! Chat page — session loading, message display, sending, and streaming.
//!
//! Route: `/chat` (new chat) or `/chat/:session_id` (existing session).
//!
//! Ported from `apps/frontend/src/pages/Chat.jsx` (lines 206-1715 for state,
//! session loading, and message rendering) and
//! `apps/frontend/src/components/ChatInterface.jsx` (lines 200-480 for
//! WebSocket subscriptions, send logic, and cancellation).
//!
//! CSS classes are copied verbatim from the React source.
//!
//! ## Features implemented:
//! - URL parameter parsing for `session_id`
//! - Session loading via `get_session_messages()` server function
//! - New chat mode with random greeting
//! - Messages container with `ChatMessage` rendering
//! - Pinned-only filter
//! - Smart scroll (auto-scroll only when near bottom)
//! - Loading state with spinner
//! - Message sending via `send_chat_message()` server function (Phase 8)
//! - WebSocket streaming: chat_stream, chat_complete, agent_thinking,
//!   session_created, title_update, token_usage_update, request_cancelled,
//!   error events (Phase 8)
//! - Cancellation flow (Phase 8)
//! - ChatInput component integration (Phase 8)
//! - Session header: inline editable title, Slack sync badge, share/private
//!   badge, share dropdown, pinned filter button (Phase 9)
//! - Message actions: toggle pin via server function, dashboard modal,
//!   chart info modal (Phase 9)
//! - Shared conversation features: skip AI checkbox, shared_chat_message
//!   WebSocket subscription, mark session read, sender attribution (Phase 9)
//! - Special navigation contexts: chart exploration ("Ask about this chart"),
//!   watch creation context (Phase 11)
//! - Empty states: nothing connected, personal mode without LLM (Phase 12)

use crate::components::chat::thinking::thinking_event_is_terminal;
use leptos::prelude::*;
use phosphor_leptos::{Icon, IconWeight};
use leptos_router::components::Outlet;
use leptos_router::hooks::{use_location, use_navigate};

use super::chat_message::ChatMessage;
use crate::components::chat::websocket_client::{ConnectionState, WebSocketContext};
use crate::components::chat::ChatInput;
#[cfg(test)]
use crate::components::chat::ChatStateMachine;
use crate::components::chat::{
    AgentOptionsStore, ChatEngine, ChatEngineConfig, InlineEditableTitle, LocalAgentFooterLabel,
    LocalAgentOptionsControl, OptionsChat, SessionMode,
    ThinkingEvent, ThinkingManager, TokenUsage,
};
use crate::components::dashboard::{ChartInfoModal, SaveDashboardModal};
use crate::components::button::{Button, ButtonLink, ButtonSize, ButtonVariant, ToggleButton};
use crate::components::{ConfirmDialog, EmptyState, Skeleton};
use std::sync::Arc;
#[cfg(target_arch = "wasm32")]
use crate::components::chat::agent_options::control_agent;
#[cfg(target_arch = "wasm32")]
use crate::server_fns::chat::get_chart_context;
use crate::server_fns::chat::{
    get_session_messages, mark_session_read, send_chat_message, send_setup_try_chat_message,
    share_session, toggle_message_pin, unshare_session, update_message_content,
    update_session_title,
    ChatMessageItem, SessionDetail, TurnModels,
};
use crate::server_fns::local_agents::get_local_agent_settings;
#[cfg(target_arch = "wasm32")]
use crate::server_fns::local_agents::list_local_agent_permissions;
use crate::server_fns::local_agents::{get_local_agent_options, set_local_agent_option};
use crate::server_fns::context::{get_chat_has_sources, UserContext};
use crate::query_cache::use_query;
use crate::utils::permissions::use_permissions;
use kyomi_types::Permission;
use crate::chartml_provider::provide_chart_context;
use crate::cache::store::SyncStore;
use kyomi_types::local_agent::{
    AgentChoices, AgentOptionKind, LocalAgentSettings,
};
#[cfg(target_arch = "wasm32")]
use kyomi_types::local_agent::LocalAgentOptionsEvent;

// ─── Greetings ──────────────────────────────────────────────────────────────

/// Random greetings shown on the new-chat screen.
///
/// Matches React's `generateGreeting()` in Chat.jsx (lines 299-324).
/// The `{name}` placeholder is replaced with the user's first name at runtime.
const GREETINGS: &[&str] = &[
    "Ready to dive into the data, {name}?",
    "What patterns shall we uncover today, {name}?",
    "Which datasets are calling your attention, {name}?",
    "What story do you think the numbers will tell us, {name}?",
    "Let's turn your data into decisions, {name}!",
    "Ready to crunch some numbers, {name}?",
    "What metrics should we examine today, {name}?",
    "Time to unlock some data-driven insights, {name}!",
    "What hidden trends can we discover, {name}?",
    "Ready to explore the data landscape, {name}?",
    "What analytics adventure awaits us, {name}?",
    "Let's dig deeper into your data, {name}!",
    "What analysis can I help you with today, {name}?",
    "Ready to transform data into actionable insights, {name}?",
    "What questions should we ask the data, {name}?",
    "Let's make sense of your numbers, {name}!",
    "What's the data puzzle we're solving today, {name}?",
    "Ready to connect the dots in your data, {name}?",
    "What trends are you curious about, {name}?",
    "Let's see what the data reveals, {name}!",
];

/// Pick a random greeting and substitute the user's first name.
///
/// Uses a simple time-based seed on WASM, falls back to index 0 on SSR.
fn generate_greeting(user_name: &str) -> String {
    let first_name = user_name
        .split_whitespace()
        .next()
        .unwrap_or(user_name);

    let index = pick_random_index(GREETINGS.len());
    GREETINGS[index].replace("{name}", first_name)
}

/// Pick a pseudo-random index in range `[0, len)`.
///
/// On WASM we use `js_sys::Math::random()`. On SSR we use the current
/// timestamp subsecond component for a reasonable spread.
fn pick_random_index(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let r = js_sys::Math::random();
        (r * len as f64).floor() as usize % len
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // Use subsecond nanos from std::time as a simple seed.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        nanos as usize % len
    }
}

// ─── Time Context ───────────────────────────────────────────────────────────

use crate::utils::time::get_time_context;

/// Generate a unique user message ID.
///
/// Matches React's `id: `user-${Date.now()}-${Math.random().toString(36).substring(2, 11)}`
/// in ChatInterface.jsx line 417.
fn generate_user_message_id() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let timestamp = js_sys::Date::now() as u64;
        let random_part = js_sys::Math::random();
        // Convert to base-36-like suffix using the fractional part
        let suffix = format!("{:.10}", random_part)
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(9)
            .collect::<String>();
        format!("user-{}-{}", timestamp, suffix)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // On SSR, use timestamp + nanos for uniqueness (message sending only happens on WASM,
        // but we need this to compile on SSR).
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!("user-{}", nanos)
    }
}

/// Format 16 bytes as an RFC 4122 v4 UUID string, after stamping the
/// version/variant bits.
///
/// Split out from [`generate_client_session_id`] so the formatting is
/// testable on its own, without a WASM `Math.random()` source.
fn format_uuid_v4(mut bytes: [u8; 16]) -> String {
    bytes[6] = (bytes[6] & 0x0F) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3F) | 0x80; // variant RFC 4122
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

/// Generate a client-side session id for a brand-new chat.
///
/// KYO-494: the client mints this id itself, before the first message ever
/// leaves, so it has a real session identity to filter WebSocket events
/// against from frame one (see `ChatEngine::should_handle`) instead of a
/// window where "no session yet" used to mean "accept every session's
/// events." The server validates and adopts this exact id — see
/// `chat_service::prepare_chat_dispatch`.
///
/// Hand-rolled with `js_sys::Math::random()` (the same primitive
/// `generate_user_message_id` above already uses for client-side ids)
/// rather than the `uuid` crate: `uuid`'s `v4()` generation needs
/// `getrandom`'s wasm backend, which this crate's non-`ssr` (client/WASM)
/// build doesn't wire up, and pulling in a new dependency chain for one
/// call site isn't worth it.
///
/// Only ever actually invoked client-side (message sending is a WASM-only
/// user action), but — like `generate_user_message_id` above — needs a
/// non-wasm32 branch too so the component still compiles under SSR.
fn generate_client_session_id() -> String {
    #[cfg(target_arch = "wasm32")]
    {
        let mut bytes = [0u8; 16];
        for b in bytes.iter_mut() {
            *b = (js_sys::Math::random() * 256.0) as u8;
        }
        format_uuid_v4(bytes)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        // SSR never sends a message, so this value is never observed —
        // it only needs to exist so the call site compiles. Still shaped
        // like a real v4 UUID so it would pass server-side validation if
        // it were ever (incorrectly) used.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(&nanos.to_le_bytes()[..16]);
        format_uuid_v4(bytes)
    }
}

/// Resolve the session id the `ChatEngine`'s WS event filter should use.
///
/// KYO-494: prefer `current_session_id` (the URL-driven, established
/// identity) whenever it's set; fall back to `pending_new_session_id` (the
/// optimistic client-generated id set synchronously by `on_send`, before
/// this chat's own `chat_stream`/`chat_complete`/`agent_thinking` frames can
/// possibly arrive) only while `current_session_id` hasn't caught up yet.
/// This is the actual rule the page's `Signal::derive` uses — see the
/// `ChatEngineConfig` construction above — pulled out as a plain function so
/// the resolution rule itself is unit-testable without a reactive owner.
fn resolve_engine_session_id(
    current: Option<String>,
    pending: Option<String>,
) -> Option<String> {
    current.or(pending)
}

/// Only the latest assistant row can represent the currently running turn.
fn in_progress_assistant(messages: &[ChatMessageItem]) -> Option<&str> {
    messages
        .last()
        .filter(|msg| msg.message_type == "assistant" && msg.status == "in_progress")
        .map(|msg| msg.message_id.as_str())
}

/// Preserve WebSocket updates that arrived after a DB read began. A completed
/// row is authoritative over an in-progress row; while both are running,
/// streamed content is append-only, so the longer prefix is the newer copy.
fn live_assistant_is_newer(live: &[ChatMessageItem], loaded: &[ChatMessageItem]) -> bool {
    let Some(current) = live.last().filter(|m| m.message_type == "assistant") else {
        return false;
    };
    if let Some(snapshot) = loaded.last()
        && snapshot.message_type == "assistant"
        && current.message_id == snapshot.message_id
    {
        return matches!(current.status.as_str(), "complete" | "error" | "cancelled" | "interrupted") && snapshot.status == "in_progress"
            || current.status == "in_progress" && snapshot.status == "in_progress"
                && current.content.starts_with(&snapshot.content)
                && current.content.len() > snapshot.content.len();
    }
    // The read may predate the assistant insert altogether. Only use the
    // local row if the preceding messages identify the same conversation.
    !loaded.is_empty()
        && live.len() == loaded.len() + 1
        && (current.status == "in_progress" || current.status == "complete")
        && live.iter().zip(loaded).all(|(a, b)| a.message_id == b.message_id)
}

/// Preserve retained live content while filling in history that was never
/// loaded by this tab (a run can first arrive while another page is mounted).
fn merge_run_history(
    mut stored: Vec<ChatMessageItem>,
    live: &[ChatMessageItem],
) -> Vec<ChatMessageItem> {
    // A history read can see the persisted prompt before its HTTP reply has
    // replaced the optimistic ID. Identify that turn through neighbouring
    // durable IDs, never by matching content anywhere in the conversation.
    let mut claimed = std::collections::HashSet::new();
    let mut reconciled = live.to_vec();
    for (index, current) in live.iter().enumerate() {
        if current.message_type != "user" || !current.message_id.starts_with("user-") {
            continue;
        }
        let previous = reconciled[..index].iter().rev().find_map(|message| {
            stored
                .iter()
                .position(|row| row.message_id == message.message_id)
        });
        let next_assistant = live
            .get(index + 1)
            .filter(|message| message.message_type == "assistant")
            .and_then(|message| {
                stored
                    .iter()
                    .position(|row| row.message_id == message.message_id)
            });
        let candidate = if let Some(next) = next_assistant {
            stored[..next]
                .iter()
                .rposition(|row| row.message_type == "user")
                .filter(|position| previous.is_none_or(|previous| *position > previous))
        } else {
            previous.and_then(|previous| {
                stored
                    .iter()
                    .enumerate()
                    .skip(previous + 1)
                    .find(|(_, row)| row.message_type == "user")
                    .map(|(position, _)| position)
            })
        };
        if let Some(position) = candidate {
            let row = &stored[position];
            if row.content == current.content
                && !claimed.contains(&row.message_id)
                && !live
                    .iter()
                    .any(|message| message.message_id == row.message_id)
            {
                claimed.insert(row.message_id.clone());
                reconciled[index].message_id = row.message_id.clone();
            }
        }
    }
    for (index, current) in reconciled.iter().enumerate() {
        if let Some(snapshot) = stored
            .iter_mut()
            .find(|message| message.message_id == current.message_id)
        {
            if live_assistant_is_newer(
                std::slice::from_ref(current),
                std::slice::from_ref(snapshot),
            ) {
                *snapshot = current.clone();
            }
        } else {
            // Keep an unresolved optimistic prompt before the assistant it
            // belongs to, even when the DB has already inserted that answer.
            let position = reconciled[index + 1..]
                .iter()
                .find_map(|message| {
                    stored
                        .iter()
                        .position(|row| row.message_id == message.message_id)
                })
                .or_else(|| {
                    // The first history response may precede both the HTTP
                    // acknowledgment and the very first WebSocket frame.
                    // Keep the unresolved prompt distinct until its reply
                    // identifies it, but leave the running answer last.
                    if current.message_type == "user"
                        && current.message_id.starts_with("user-")
                        && in_progress_assistant(&stored).is_some()
                    {
                        stored.len().checked_sub(1)
                    } else {
                        None
                    }
                })
                .unwrap_or(stored.len());
            stored.insert(position, current.clone());
        }
    }
    stored
}

/// Replay persisted reasoning without replacing a newer live answer. On a
/// stale fetch, preserve WS events/usage and terminal state already received.
fn restore_stored_thinking(
    thinking: &ThinkingManager,
    stored: &[ChatMessageItem],
    live: Option<&[ChatMessageItem]>,
) {
    if live.is_none() {
        thinking.clear_all();
    }
    for msg in stored {
        let existing = live.map(|_| thinking.get_for_message(&msg.message_id));
        for event in msg.thinking_events.iter().filter_map(|v|
            serde_json::from_value::<ThinkingEvent>(v.clone()).ok()
        ) {
            if let Some(live_event) = existing.as_ref().and_then(|state|
                state.events.iter().find(|e| e.event_id == event.event_id)
            ) {
                // A persisted tool completion may have revised the same
                // event ID after the live start; never replace a live
                // completion with an older persisted start. A thought is
                // revised once, when its full text is stored.
                let newer_offer = event.has_full_text && !live_event.has_full_text;
                if !newer_offer
                    && (!thinking_event_is_terminal(&event) || thinking_event_is_terminal(live_event))
                {
                    continue;
                }
            }
            thinking.handle_thinking_event(&msg.message_id, event, None);
        }
        if let Some(usage) = msg.token_usage.as_ref()
            .and_then(|v| serde_json::from_value::<TokenUsage>(v.clone()).ok())
            && existing.as_ref().is_none_or(|state| state.token_usage.is_none())
        {
            thinking.update_token_usage(&msg.message_id, usage);
        }
        let live_status = live.and_then(|msgs| msgs.iter()
            .find(|m| m.message_id == msg.message_id).map(|m| m.status.as_str()));
        if msg.status != "in_progress" || live_status.is_some_and(|status| status != "in_progress") {
            thinking.complete_thinking(&msg.message_id);
        }
    }
}

/// Reconcile a completion or partial stream that beat the HTTP send
/// response. Only the assistant ID assigned to this send can finish it.
fn reconcile_send_reply(
    state: &crate::components::chat::chat_state::ChatStateData,
    session_id: &str,
    send_token: &str,
    assistant_id: &str,
    messages: &[ChatMessageItem],
) {
    if assistant_id.is_empty()
        || !state.expect_assistant(session_id, send_token, assistant_id)
    {
        return;
    }
    if let Some(reply) = messages.iter().find(|m|
        m.message_type == "assistant" && m.message_id == assistant_id
    ) {
        if reply.status == "complete" {
            state.complete();
        } else if reply.status == "in_progress" {
            state.start_streaming(assistant_id);
        }
    }
}

/// A cancellation sent before acceptance has no durable identity yet. Once the
/// owned reply arrives, retry it against that exact run, including retained views.
fn cancellation_after_acceptance(
    state: &crate::components::chat::chat_state::ChatStateData,
    session_id: &str,
    send_token: &str,
    run_id: Option<&str>,
    assistant_id: &str,
) -> Option<serde_json::Value> {
    if state.state().get_untracked() != crate::components::chat::chat_state::ChatState::Cancelling
        || !state.owns_send(session_id, send_token)
        || !state.expect_assistant(session_id, send_token, assistant_id)
    {
        return None;
    }
    Some(serde_json::json!({
        "type": "cancel_request", "session_id": session_id,
        "run_id": run_id?, "message_id": assistant_id,
    }))
}

/// Format cost for the chat footer — always 2 decimal places.
fn format_footer_cost(cost: f64) -> String {
    format!("${:.2}", cost)
}

/// What the chat input's footer needs for the model and effort control.
#[derive(Clone, Copy)]
struct AgentOptionsFooter {
    store: AgentOptionsStore,
    turn_running: Signal<bool>,
    on_start: Callback<()>,
    on_pick: Callback<(AgentOptionKind, String)>,
}

/// Builds the chat input's backend footer fresh on each render from the
/// page's signals: the label, which renders nothing unless the build has a
/// local-agent host and the chat has a backend, and beside it the model and
/// effort control of such a chat.
fn chat_backend_footer(
    local_agents_available: Signal<bool>,
    chat_backend: Signal<Option<String>>,
    settings: Signal<Option<kyomi_types::local_agent::LocalAgentSettings>>,
    options: AgentOptionsFooter,
) -> ChildrenFn {
    std::sync::Arc::new(move || {
        // A new chat has no stored backend yet; it is the one the control is for.
        let backend = Signal::derive(move || {
            chat_backend.try_get().flatten().or_else(|| {
                options
                    .store
                    .chat
                    .try_get()
                    .flatten()
                    .map(|chat| chat.agent_id)
            })
        });
        view! {
            <div class="flex items-start justify-between gap-2">
                <LocalAgentFooterLabel
                    local_agents_available=local_agents_available
                    chat_backend=backend
                    settings=settings
                />
                <Show when=move || {
                    local_agents_available.get() && options.store.chat.get().is_some()
                }>
                    <div class="ml-auto mt-1 min-w-0">
                        <LocalAgentOptionsControl
                            store=options.store
                            disabled=options.turn_running
                            on_start=options.on_start
                            on_pick=options.on_pick
                        />
                    </div>
                </Show>
            </div>
        }
        .into_any()
    })
}

/// Record the backend a send reply reports on the current chat's metadata,
/// updating the footer label without waiting for a reload. The metadata signal
/// is shared by whichever chat the page currently shows, so a delayed reply is
/// applied only while the engine still has that reply's chat selected: if the
/// user has switched chats, the reply must not relabel the newly opened one.
/// Uses `try_update` because the page may also have been navigated away from
/// while the reply was in flight.
fn session_metadata_backend_update(
    set_session_metadata: WriteSignal<SessionDetail>,
    current_session_id: Option<&str>,
    response_session_id: &str,
    backend: Option<String>,
) {
    if current_session_id != Some(response_session_id) {
        return;
    }
    set_session_metadata.try_update(|metadata| metadata.chat_backend = backend);
}

/// Which backend the current chat will use, as far as the UI knows yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChatBackendState {
    Kyomi,
    LocalAgent,
    /// Settings or session metadata are still loading, or their fetch failed.
    /// This must not be treated as Kyomi: a local-agent chat must not show the
    /// "requires an AI provider" screen while its backend is unresolved.
    Loading,
}

/// What the messages container shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MessageListBody {
    /// An existing chat whose messages are loading.
    Loading,
    /// The greeting and input of a chat with no messages.
    NewChat,
    /// The keyed list of messages.
    List,
}

/// Choose the body of the messages container.
fn message_list_body(
    is_loading: Signal<bool>,
    current_session_id: Signal<Option<String>>,
    messages: Signal<Vec<ChatMessageItem>>,
    is_on_chat_route: Signal<bool>,
) -> Memo<MessageListBody> {
    // A memo, so the container is rebuilt only when the body changes: a
    // streamed chunk then updates its own message and nothing else.
    Memo::new(move |_| {
        let no_messages = messages.try_with(Vec::is_empty).unwrap_or(true);
        if is_loading.try_get().unwrap_or(false)
            && current_session_id.try_get().flatten().is_some() {
            MessageListBody::Loading
        } else if no_messages && is_on_chat_route.try_get().unwrap_or(false) {
            MessageListBody::NewChat
        } else {
            MessageListBody::List
        }
    })
}

/// Resolve the current chat's backend state from its route, stored backend,
/// load status and (for a new chat) the Settings → AI resource state.
fn chat_backend_state(
    is_new_chat: bool,
    chat_backend: Option<&str>,
    session_backend_loaded: bool,
    settings_state: Option<&Result<Option<LocalAgentSettings>, String>>,
) -> ChatBackendState {
    if is_new_chat {
        match settings_state {
            Some(Ok(Some(settings))) if settings.selected.runs_on_kyomi_llm() => {
                ChatBackendState::Kyomi
            }
            Some(Ok(Some(_))) => ChatBackendState::LocalAgent,
            // Loading, an error, or the pre-availability `Ok(None)` value
            // retained while a desktop host refetches leave the selection
            // unknown; hosted/web still gates via `local_agents_available`.
            _ => ChatBackendState::Loading,
        }
    } else if chat_backend.is_some() {
        ChatBackendState::LocalAgent
    } else if session_backend_loaded {
        ChatBackendState::Kyomi
    } else {
        ChatBackendState::Loading
    }
}

/// Whether the personal-mode "no LLM provider" screen should block the chat.
/// Only Kyomi-backend turns need Kyomi's own LLM (design §6.1): an existing
/// chat follows its stored `chat_backend`, and a new chat follows the backend
/// selected in Settings → AI. Kyomi's own backend remains blocked without a key.
fn personal_mode_requires_llm_provider(
    is_personal_mode: bool,
    llm_configured: bool,
    local_agents_available: bool,
    backend: ChatBackendState,
) -> bool {
    if !is_personal_mode || llm_configured {
        return false;
    }
    if !local_agents_available {
        return true;
    }
    match backend {
        ChatBackendState::LocalAgent | ChatBackendState::Loading => false,
        ChatBackendState::Kyomi => true,
    }
}

/// What chat shows in place of the message box while the workspace has neither
/// a datasource nor an MCP connection. Only someone who can add one gets the
/// buttons (KYO-1061).
fn nothing_connected_state(can_add: bool) -> AnyView {
    let icon: ChildrenFn = Arc::new(|| {
        view! { <Icon icon=phosphor_leptos::DATABASE weight=IconWeight::Duotone size="64px" /> }
            .into_any()
    });
    let title = "Ask a question to get started.";
    if !can_add {
        return view! {
            <EmptyState
                icon=icon
                title=title
                description="Ask a workspace admin to connect a database or an MCP connection, then ask Kyomi about it in plain language."
            />
        }
        .into_any();
    }
    let action: ChildrenFn = Arc::new(|| {
        view! {
            <div class="flex flex-wrap justify-center gap-3">
                <ButtonLink href="/settings/datasources">"Connect Data Source"</ButtonLink>
                <ButtonLink href="/settings/mcp" variant=ButtonVariant::Secondary>
                    "Add MCP Connection"
                </ButtonLink>
            </div>
        }
        .into_any()
    });
    view! {
        <EmptyState
            icon=icon
            title=title
            description="Connect a database or an MCP connection, then ask Kyomi about it in plain language."
            action=action
        />
    }
    .into_any()
}

/// Asks the host for the current chat's model and effort. `start` is set when
/// the user opened the control, which starts an agent that is not running.
fn load_agent_options(store: AgentOptionsStore, start: bool) {
    let Some(chat) = store.chat.try_get_untracked().flatten() else {
        return;
    };
    let held = store.held();
    store.loading.try_set(true);
    leptos::task::spawn_local(async move {
        let session_id = chat.session_id.clone();
        let result =
            get_local_agent_options(chat.session_id, chat.agent_id, held, start).await;
        if store
            .chat
            .try_get_untracked()
            .flatten()
            .is_none_or(|current| current.session_id != session_id)
        {
            return;
        }
        store.loading.try_set(false);
        match result {
            Ok(view) => store.apply_view(&session_id, view),
            Err(error) => store.load_failed(&session_id, &error),
        }
    });
}

// ─── Chat Page Component ────────────────────────────────────────────────────

/// Main chat page component.
///
/// Handles session loading from URL parameters, displays messages, sends
/// messages, streams AI responses via WebSocket, and supports cancellation.
#[component]
pub fn ChatPage() -> impl IntoView {
    // ── URL parameter parsing ───────────────────────────────────────────
    // NOTE: ChatPage is mounted as a ParentRoute view (path="/chat"). In Leptos
    // router, use_params_map() in a ParentRoute component only sees the PARENT
    // route's params — NOT the child routes' params. Since /chat has no params,
    // use_params_map().get("session_id") always returns empty string.
    //
    // Fix: parse session_id directly from use_location().pathname, which always
    // reflects the actual browser URL regardless of route nesting depth.
    let location = use_location();
    // Both Memos below read only `location.pathname` — a single router-level
    // signal that outlives every page (never page-scoped), so a bare .get()
    // is safe (KYO-500).
    let url_session_id = Memo::new(move |_| {
        let pathname = location.pathname.get(); // lint-allow: disposal-safe=single-source derive, router location.pathname only, never page-scoped
        // pathname is "/chat" or "/chat/:session_id"
        // Strip the "/chat/" prefix and treat the remainder as session_id.
        pathname
            .strip_prefix("/chat/")
            .map(|s| s.trim_matches('/'))
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
    });

    let is_on_chat_route = Memo::new(move |_| {
        location.pathname.get().starts_with("/chat") // lint-allow: disposal-safe=single-source derive, router location.pathname only, never page-scoped
    });

    // ── User context (for ownership checks, personal mode) ──
    // Provided by the parent Layout as a LocalResource — one fetch per session,
    // no skeleton flash on navigation into /chat. LocalResource is required
    // here because the resource is read in Signal::derive closures which run
    // outside Suspense.
    let user_ctx_resource =
        expect_context::<LocalResource<Result<UserContext, ServerFnError>>>();

    // Derive the user's display name from the user context resource.
    // Uses the user's name if available, falls back to email prefix, then "there".
    // KYO-548: `Memo::new` is arena-allocated the same way `Signal::derive`
    // is (both wrap `ArenaItem::new_with_storage`), so it registers against
    // THIS page's Owner regardless of what it reads. Safe because every
    // read of it (chat_page.rs:713, 810) is inside this page's own effects,
    // a descendant scope of the same page Owner -- not because
    // user_ctx_resource itself outlives the page. See
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md.
    let user_display_name = Memo::new(move |_| {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own effects (chat_page.rs:713,810); see KYO-548
            .and_then(|res| res.ok())
            .map(|ctx| {
                ctx.name
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| {
                        ctx.email
                            .split('@')
                            .next()
                            .unwrap_or("there")
                            .to_string()
                    })
            })
            .unwrap_or_else(|| "there".to_string())
    });

    // Must be at the component top level (not in an Effect) so provide_context
    // registers in this owner scope, visible to descendant ChartBlock components.
    {
        let workspace_id = user_ctx_resource
            .get()
            .and_then(|res| res.ok())
            .and_then(|ctx| ctx.workspace_id)
            .unwrap_or_else(|| "default".to_string());
        provide_chart_context(&workspace_id);
    }

    // ── Query parameters (for chart exploration and watch creation) ──────
    // The location is used on WASM for query parameter parsing (Phase 11).
    let _location = use_location();

    // ── Page-specific state signals ────────────────────────────────────
    let (current_session_id, set_current_session_id) = signal(Option::<String>::None);
    let (session_title, set_session_title) = signal(String::new());
    let (session_metadata, set_session_metadata) = signal(SessionDetail::default());
    // True once the loaded session's metadata (including `chat_backend`) has
    // been applied for the current chat; false while loading or if loading failed.
    let (session_backend_loaded, set_session_backend_loaded) = signal(false);
    let (is_loading, set_is_loading) = signal(false);
    let (show_pinned_only, set_show_pinned_only) = signal(false);
    let (current_greeting, set_current_greeting) = signal(String::new());

    // Phase 9 — shared conversation: skip AI response checkbox
    // RwSignal so it can be passed to ChatInput's skip_ai prop.
    let skip_ai_response: RwSignal<bool> = RwSignal::new(false);

    // M8 — Track just-created sessions to skip redundant reload when URL changes.
    // When on_send creates a new session and navigates, the URL change triggers
    // the session loading effect. This signal lets us skip that redundant load.
    let just_created_session: RwSignal<Option<String>> = RwSignal::new(None);

    // KYO-494 — Optimistic session id for a brand-new chat, set synchronously
    // by on_send (before the network round trip) so the ChatEngine's WS event
    // filter has a real session identity from the very first frame.
    //
    // Cleared on send FAILURE immediately (no handover is coming). On send
    // SUCCESS it is deliberately NOT cleared right away — `current_session_id`
    // is still None at that point (it only becomes Some via the URL-driven
    // effect below, once `navigate_inner` completes) and streaming for this
    // new session can already be arriving, so clearing early would leave a
    // None/None gap in which the engine's default-deny `should_handle` would
    // reject this chat's own first tokens. It is cleared instead where the
    // handover actually completes: in the "state management effect:
    // clear/reset on URL change" below, once `current_session_id` becomes
    // Some (branch 1) or when navigating away to a fresh new chat, to stop a
    // stale id from leaking into that fresh chat as its filter identity
    // (branch 2).
    //
    // Deliberately a SEPARATE signal from `current_session_id` rather than
    // setting that one early — the state-management effect below relies on
    // `current_session_id` only ever changing in response to `url_session_id`,
    // and setting it directly from on_send would desync that invariant (see
    // the effect's own comments about the `(None, Some(_))` reset race).
    let pending_new_session_id: RwSignal<Option<String>> = RwSignal::new(None);

    // Phase 9 — dashboard modal state
    let (dashboard_modal_open, set_dashboard_modal_open) = signal(false);
    let (dashboard_modal_content, set_dashboard_modal_content) = signal(String::new());
    let (_dashboard_modal_message_id, set_dashboard_modal_message_id) =
        signal(Option::<String>::None);

    // Phase 9 — chart info modal state
    let (chart_info_modal_open, set_chart_info_modal_open) = signal(false);
    let (chart_info_spec, set_chart_info_spec) = signal(Option::<String>::None);

    // Confirmation dialog for unshare action
    // Matches React: Chat.jsx lines 1405-1428 (confirm before unsharing)
    let (confirm_unshare_open, set_confirm_unshare_open) = signal(false);

    // Phase 11 — chart exploration context
    // Stores chart markdown to prepend to the first user message.
    let (chart_context, set_chart_context) = signal(Option::<String>::None);

    // Phase 11 — watch creation context (signals used on WASM only for
    // query parameter handling)
    let (_watch_context, _set_watch_context) = signal(false);

    // ── ChatEngine — unified state container ────────────────────────────
    // Projects the selected session from Layout's ChatRunStore. The store
    // owns streaming subscriptions and keeps receiving frames off-page.
    let engine = ChatEngine::new(ChatEngineConfig {
        session_mode: SessionMode::External {
            // KYO-494: fall back to the optimistic client-generated id while
            // `current_session_id` hasn't caught up yet (new-chat send in
            // flight) — see `pending_new_session_id`'s doc comment above.
            // KYO-500: both signals here are page-scoped (declared at the top
            // of this component) — no Layout-scoped signal mixed in, so no
            // disposal hazard despite the lint's advisory WARN:B on this line
            // (Rule B fires on every bare .get() in a derive by design, not
            // just genuinely mixed ones — see enforcement-status.md).
            session_id: Signal::derive(move || {
                resolve_engine_session_id(current_session_id.get(), pending_new_session_id.get()) // lint-allow: disposal-safe=both signals page-scoped (declared at top of this component), no Layout mix despite Rule B firing unconditionally here
            }),
        },
        context_type: None, // Main chat doesn't filter by context_type
        custom_ws_events: vec!["shared_chat_message".into()],
        on_custom_ws_event: Some(Callback::new(move |_| {
            if let Some(sid) = current_session_id.try_get_untracked().flatten() {
                leptos::task::spawn_local(async move { let _ = mark_session_read(sid, None).await; });
            }
        })),
        context_content: None,
        context_label: None,
        // Main chat is not scoped to a single document and never autosaves.
        document_id: None,
        view_context: None,
        historical_preview: None,
        before_send: None,
    });

    // Page-owned projections of the selected run.
    let messages = engine.messages();
    let permission_requests = engine.permissions();
    let chat_state = engine.chat_state().clone();

    // Wire is_streaming and active_message_id from ChatStateMachine.
    let is_streaming = chat_state.is_streaming;
    let chat_state_active_message_id = chat_state.active_message_id();
    // Single-source derive (page-scoped chat_state, owned by the ChatEngine
    // created in this component body) — no Layout-scoped signal mixed in,
    // so no disposal hazard (KYO-500).
    let active_message_id = Signal::derive(move || chat_state_active_message_id.get()); // lint-allow: disposal-safe=single-source derive, page-scoped chat_state (owned by this page ChatEngine) only

    // ── WebSocket context ───────────────────────────────────────────────
    let ws_ctx = use_context::<WebSocketContext>();

    // Connection state as a string signal for ChatInput.
    // KYO-548: page-owned derive (created here). Safe because every read of
    // it (chat_page.rs:2114, 2201 — both passed as a prop inside this
    // page's own view tree) is a descendant scope of this same page Owner,
    // not because WebSocketContext itself outlives the page. See
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md.
    let ws_ctx_for_connection = ws_ctx.clone();
    let connection_state_signal = Signal::derive(move || {
        ws_ctx_for_connection
            .as_ref()
            .map(|ctx| ctx.connection_state.get().to_string()) // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_page.rs:2114,2201); see KYO-548
            .unwrap_or_else(|| "disconnected".to_string())
    });

    // ── Workspace settings (default model, token usage, etc.) ──────────
    // Provided by the layout-level SyncStore. Used to pass the workspace
    // default model to send_chat_message and to display the active model name.
    let sync_store = expect_context::<SyncStore>();
    // KYO-548: page-owned derive (created here). Safe because its only
    // read (chat_page.rs:1519, `get_untracked()`) happens synchronously
    // inside this page's own click handler -- before the `spawn_local`
    // that follows it, not inside that detached async block -- so the read
    // always occurs while the page is mounted, not because SyncStore
    // itself outlives the page. See
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md.
    let workspace_default_model = Signal::derive(move || {
        sync_store
            .workspace_settings()
            .get() // lint-allow: disposal-safe=page-owned derive, only read is synchronous inside this page's own click handler before spawn_local (chat_page.rs:1519); see KYO-548
            .and_then(|ws| ws.default_model)
    });

    // ── Refs for smart scroll ───────────────────────────────────────────
    let messages_end_ref = NodeRef::<leptos::html::Div>::new();
    let messages_container_ref = NodeRef::<leptos::html::Div>::new();

    // ── Navigation ──────────────────────────────────────────────────────
    let navigate = use_navigate();

    // ── Session loading resource ────────────────────────────────────────
    // When url_session_id changes, load the session from the server.
    // Matches React's useEffect for urlSessionId (Chat.jsx lines 782-804).
    //
    // Uses Resource::new (the correct Leptos 0.8 pattern for async data
    // fetching) rather than Effect::new + spawn_local. The key Memo filters
    // out just-created sessions so we don't reload data that already arrived
    // via WebSocket.
    // Single-source derive (page-scoped url_session_id Memo only —
    // `just_created_session` below is read with get_untracked(), which
    // isn't a signal-read hazard) — no Layout-scoped signal mixed in, so no
    // disposal hazard (KYO-500).
    let session_id_to_load = Memo::new(move |_| {
        let session_id = url_session_id.get(); // tracked — triggers reload // lint-allow: disposal-safe=single-source derive, page-scoped url_session_id Memo (owned by this same component) only
        let just_created = just_created_session.get_untracked(); // untracked — no extra rerun
        if just_created.is_some() && just_created.as_deref() == session_id.as_deref() {
            // This session was just created by on_send; data arrives via WebSocket.
            // Return None to skip the fetch — clearing the flag is done in the Effect below.
            None
        } else {
            session_id
        }
    });

    let session_messages_resource = Resource::new(
        move || session_id_to_load.get(),
        move |session_id| async move {
            match session_id {
                Some(sid) => Some((sid.clone(), get_session_messages(sid).await)),
                None => None,
            }
        },
    );

    // ── Tier 2 cache: warm messages from IndexedDB before server responds ─
    // (KYO-215) On WASM, whenever url_session_id changes to a known session,
    // we immediately read any cached messages from IndexedDB and populate the
    // engine.  This means returning visitors see their previous messages
    // instantly — no skeleton — while the server fetch runs in background.
    //
    // Rule: use spawn_local inside a wasm32 block, never Resource::new, to
    // avoid desyncing Leptos serialized resource IDs (SSR_HYDRATION_GUIDE.md).
    #[cfg(target_arch = "wasm32")]
    {
        let engine_for_cache_read = engine.clone();
        let identity_for_cache = use_context::<crate::browser_data::CurrentIdentity>();
        let write_fence_for_cache =
            use_context::<crate::browser_data::CurrentWriteFence>();
        Effect::new(move |prev_sid: Option<Option<String>>| {
            let session_id = url_session_id.get();

            // Only run when we navigate TO a session (not away from one).
            let Some(ref sid) = session_id else {
                return session_id;
            };

            // Skip if the session ID hasn't changed since last run.
            if prev_sid.as_ref().and_then(|p| p.as_ref()) == Some(sid) {
                return session_id;
            }

            let sid = sid.clone();
            let engine_inner = engine_for_cache_read.clone();
            let Some(identity) = identity_for_cache.and_then(|ctx| ctx.get_untracked()).map(|scope| scope.identity) else {
                return session_id;
            };
            let Some(fence) = write_fence_for_cache.map(|fence| fence.current()) else {
                return session_id;
            };

            leptos::task::spawn_local(async move {
                if !fence.allows() {
                    return;
                }
                let Ok(db) =
                    crate::cache::db::init_cache_db(&fence).await
                else {
                    return;
                };

                let Ok(entries) = crate::cache::db::read_all(
                    &db,
                    &identity,
                    kyomi_types::sync::entity_types::CHAT_MESSAGES,
                )
                .await
                else {
                    db.close();
                    return;
                };

                let Some((_id, json, _ts)) =
                    entries.iter().find(|(id, _, _)| id == &sid)
                else {
                    db.close();
                    return;
                };

                let Ok(cached_messages) =
                    serde_json::from_str::<Vec<ChatMessageItem>>(json)
                else {
                    db.close();
                    return;
                };

                // Only hydrate if the resource hasn't already resolved with
                // fresh data (checked untracked to avoid reactive dependency).
                // Use try_ variants: the user may have navigated away while
                // the IndexedDB read was in flight.
                if fence.allows()
                    && !cached_messages.is_empty()
                    && url_session_id.try_get_untracked().flatten().as_deref() == Some(sid.as_str())
                    && is_loading.try_get_untracked().unwrap_or(false)
                    && engine_inner.messages().try_get_untracked().is_some_and(|live_messages|
                        !live_assistant_is_newer(&live_messages, &cached_messages)
                    )
                {
                    engine_inner.try_set_messages(cached_messages);
                    set_is_loading.try_set(false);
                }
                db.close();
            });

            session_id
        });
    }

    // ── Tier 2 cache: write messages to IndexedDB after server load ───────
    // (KYO-215) After the resource resolves with fresh server data, persist
    // the messages so the next visit can load from cache.
    #[cfg(target_arch = "wasm32")]
    {
        let identity_for_cache_write = use_context::<crate::browser_data::CurrentIdentity>();
        let write_fence_for_cache_write =
            use_context::<crate::browser_data::CurrentWriteFence>();
        Effect::new(move |_| {
            let Some(Some((ref sid, Ok(ref response)))) = session_messages_resource.get() else {
                return;
            };

            let sid = sid.clone();
            let messages_to_cache = response.messages.clone();
            let Some(identity) = identity_for_cache_write
                .and_then(|ctx| ctx.get_untracked())
                .map(|scope| scope.identity)
            else {
                return;
            };
            let Some(fence) = write_fence_for_cache_write.map(|fence| fence.current()) else {
                return;
            };

            leptos::task::spawn_local(async move {
                if !fence.allows() {
                    return;
                }
                let Ok(db) = crate::cache::db::init_cache_db(&fence).await else {
                    return;
                };

                let Ok(json) = serde_json::to_string(&messages_to_cache) else {
                    db.close();
                    return;
                };

                // Use current timestamp as updated_at for the cache entry.
                let updated_at = {
                    let ts = js_sys::Date::now() as u64;
                    format!("{ts}")
                };

                match crate::cache::db::upsert(
                    &db,
                    &identity,
                    kyomi_types::sync::entity_types::CHAT_MESSAGES,
                    &sid,
                    &json,
                    &updated_at,
                    &fence,
                )
                .await
                {
                    Ok(crate::cache::db::CacheWriteOutcome::Stored) => {}
                    Ok(crate::cache::db::CacheWriteOutcome::Refused) => {
                        tracing::info!(
                            session_id = %sid,
                            "chat_messages cache write refused after sign-out"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(
                            session_id = %sid,
                            "chat_messages cache write failed: {e}"
                        );
                    }
                }
                db.close();
            });
        });
    }

    // ── State management effect: clear / reset on URL change ────────────
    // Handles the two navigation cases:
    //   1. Navigating TO a session — set is_loading, clear messages
    //   2. Navigating AWAY from all sessions — clear all state (new chat)
    let engine_for_load = engine.clone();
    Effect::new(move |_| {
        let new_session_id = url_session_id.get();
        let current = current_session_id.get_untracked();

        match (&new_session_id, &current) {
            // URL has a session ID and it's different from current — prepare for load
            (Some(sid), _) if Some(sid) != current.as_ref() => {
                // Check if this is a session we just created in on_send.
                // If so, streaming is already in progress via WebSocket — don't reset chat_state.
                let just_created = just_created_session.get_untracked();
                let is_just_created = just_created.as_deref() == Some(sid.as_str());
                set_session_backend_loaded.set(false);
                // Clear just_created_session if we're navigating to a different session.
                // This must happen here (Effect) not in the Memo — writing to signals
                // inside Memo::new is illegal in Leptos 0.8 and causes WASM panics.
                if !is_just_created {
                    just_created_session.set(None);
                    // The title and metadata signals belong to whichever chat
                    // the page shows. Clear them when switching to another
                    // existing chat so the previous chat's title/backend label
                    // cannot show while this one loads (or remain if its load
                    // fails).
                    set_session_title.set(String::new());
                    set_session_metadata.set(SessionDetail::default());
                }
                engine_for_load.select_session(Some(sid.clone()));
                set_current_greeting.set(String::new());
                set_is_loading.set(!is_just_created && engine_for_load.messages().get_untracked().is_empty());
                set_current_session_id.set(Some(sid.clone()));
                // KYO-494 — Handover from the optimistic new-chat fallback to
                // the real, URL-driven session id is complete: current_session_id
                // is now Some and takes priority in the engine's session_id
                // derive (`.or_else`), so the fallback is shadowed and safe to
                // drop. Clearing it here (rather than at send-success time)
                // avoids a None-None gap while streaming is still in flight —
                // see the async response handler's comment in on_send.
                pending_new_session_id.set(None);
            }
            // URL has no session ID but we have a current session — clear state (new chat)
            (None, Some(_)) => {
                if !location.pathname.get_untracked().starts_with("/chat") {
                    return;
                }
                just_created_session.set(None);
                set_current_session_id.set(None);
                // KYO-494 — A stale `pending_new_session_id` from an earlier
                // send (this session, or one abandoned by navigating away
                // before it resolved) must not survive into this fresh new
                // chat — otherwise the engine's session_id derive would fall
                // back to that old id and admit its frames into the new,
                // empty window. Same leak KYO-494 exists to close, via a
                // different route.
                pending_new_session_id.set(None);
                engine_for_load.select_session(None);
                set_session_title.set(String::new());
                set_session_metadata.set(SessionDetail::default());
                set_session_backend_loaded.set(false);
                set_current_greeting.set(generate_greeting(&user_display_name.get()));
            }
            _ => {}
        }
    });

    // ── Resource sync effect: apply loaded session data to signals ───────
    // Fires when session_messages_resource resolves. Populates messages,
    // session metadata, thinking state, and clears is_loading.
    let engine_for_resource = engine.clone();
    Effect::new(move |_| {
        match session_messages_resource.get() {
            Some(Some((sid, Ok(response)))) => {
                if url_session_id.get_untracked().as_deref() != Some(sid.as_str()) {
                    return;
                }
                if current_session_id.get_untracked().as_deref() != Some(sid.as_str()) {
                    return;
                }
                let live_messages = engine_for_resource.messages().get_untracked();
                // Set session metadata
                if let Some(ref title) = response.session.title {
                    set_session_title.set(title.clone());
                }
                let is_shared = response.session.shared;
                set_session_metadata.set(response.session);
                set_session_backend_loaded.set(true);

                // Answer text and reasoning travel on separate WS events.
                // Equal answer text does not make a DB thinking snapshot newer
                // than events or usage already received over the socket.
                let same_live_turn = response.messages.iter().any(|stored| {
                    live_messages.iter().any(|live| live.message_id == stored.message_id)
                });
                restore_stored_thinking(
                    engine_for_resource.thinking(), &response.messages,
                    same_live_turn.then_some(live_messages.as_slice()),
                );

                // M16 — Capture last message ID before the move
                let merged = merge_run_history(response.messages, &live_messages);
                let last_msg_id = merged.last().map(|m| m.message_id.clone());
                let running_message_id = in_progress_assistant(&merged).map(str::to_string);
                engine_for_resource.set_messages(merged);
                if let Some(message_id) = running_message_id {
                    if engine_for_resource.chat_state().state().get_untracked()
                        == crate::components::chat::ChatState::Idle
                    {
                        engine_for_resource.chat_state().start_sending(&sid);
                        engine_for_resource.chat_state().start_streaming(&message_id);
                    }
                } else if engine_for_resource.chat_state().state().get_untracked()
                    == crate::components::chat::ChatState::Streaming
                {
                    engine_for_resource.chat_state().complete();
                }
                set_is_loading.set(false);

                // M16 — Mark session read for shared conversations
                if is_shared {
                    let read_sid = sid.clone();
                    leptos::task::spawn_local(async move {
                        let _ = mark_session_read(read_sid, last_msg_id).await;
                    });
                }
            }
            Some(Some((sid, Err(_e)))) => {
                if url_session_id.get_untracked().as_deref() != Some(sid.as_str()) {
                    return;
                }
                // A failed history request must not erase a retained live run.
                // A session without retained messages is already empty.
                set_is_loading.set(false);
            }
            Some(None) => {
                // session_id_to_load returned None — just_created_session skip path.
                // State is already set by the URL change effect; nothing to do here.
                set_is_loading.set(false);
            }
            None => {
                // Resource not yet resolved — is_loading was set by the URL change effect.
            }
        }
    });

    // The initial load is the recovery snapshot. If the socket disconnects
    // afterwards, a single refetch on reconnection fills any missed terminal
    // event; no polling or provider-side streaming is needed.
    #[cfg(target_arch = "wasm32")]
    {
        let ws_for_reconnect = ws_ctx.clone();
        let engine_for_reconnect = engine.clone();
        Effect::new(move |previous: Option<Option<ConnectionState>>| {
            let connection = ws_for_reconnect
                .as_ref()
                .map(|ws| ws.connection_state.get());
            if connection == Some(ConnectionState::Connected)
                && previous != Some(connection)
                && url_session_id.get_untracked() == current_session_id.get_untracked()
                && in_progress_assistant(&engine_for_reconnect.messages().get_untracked()).is_some()
            {
                session_messages_resource.refetch();
            }
            connection
        });
    }

    // ── Generate greeting on mount if no messages ───────────────────────
    // Matches React's useEffect for greeting (Chat.jsx lines 760-765)
    //
    // This effect is reactive to `user_display_name`, which starts as "there"
    // (before user_ctx_resource resolves) then updates to the real name.
    // We regenerate the greeting when the name changes from the placeholder
    // so the user sees their actual name, not "there".
    let (greeting_was_placeholder, set_greeting_was_placeholder) = signal(false);
    Effect::new(move |_| {
        let msgs = messages.get();
        let greeting = current_greeting.get();
        let name = user_display_name.get();
        let is_placeholder = name == "there";

        if msgs.is_empty() && url_session_id.get().is_none() {
            if greeting.is_empty() {
                // First render — generate greeting (may use placeholder name)
                set_current_greeting.set(generate_greeting(&name));
                set_greeting_was_placeholder.set(is_placeholder);
            } else if greeting_was_placeholder.get_untracked() && !is_placeholder {
                // User context resolved — regenerate with real name
                set_current_greeting.set(generate_greeting(&name));
                set_greeting_was_placeholder.set(false);
            }
        }
    });

    // ── Smart scroll ────────────────────────────────────────────────────
    // Auto-scroll to bottom when messages change, but only if user is
    // near the bottom (within 100px). Delegated to the engine which
    // matches React's scrollToBottom with isNearBottom check.
    engine.setup_scroll(messages_container_ref);

    // ── Page-specific WebSocket subscriptions ─────────────────────────────
    // ChatRunStore owns streaming and shared-message subscriptions. Only
    // navigation and the mounted page's title are handled here.
    #[cfg(target_arch = "wasm32")]
    {
        let chat_state_ws = chat_state.clone();
        let navigate_ws = navigate.clone();

        let ws_ctx_for_effect = ws_ctx.clone();
        Effect::new(move |_| {
            let Some(ws) = ws_ctx_for_effect.as_ref().cloned() else {
                return;
            };

            // We need to clone these for each closure since they each need ownership.
            let chat_state_session = chat_state_ws.clone();
            let navigate_session = navigate_ws.clone();

            // ── session_created ─────────────────────────────────────────
            // Matches React: Chat.jsx lines 348-373
            // When a new session is created, navigate to it and update metadata.
            //
            // KYO-494 — why this round trip (wait for the server, then
            // navigate) still exists instead of navigating optimistically
            // the moment `on_send` mints a client-side id:
            //
            // 1. The server can now REJECT the client's id.
            //    `prepare_chat_dispatch` validates the client-generated id
            //    and can return `Conflict` (collides with an existing
            //    session) or `BadRequest` (malformed) instead of creating
            //    it. Navigating to `/chat/<id>` before the server confirms
            //    it accepted that exact id would strand the user on a URL
            //    for a session that was never created. Client-minted ids
            //    make waiting for the response MORE necessary than before,
            //    not less — the ticket's original premise (that owning the
            //    id client-side removes the need to wait) doesn't hold once
            //    rejection is possible.
            //
            // 2. `just_created_session` does a job client-minted ids don't
            //    replace: once the URL changes to `/chat/<id>`,
            //    `session_id_to_load` would otherwise re-fetch messages via
            //    `get_session_messages`, racing the server's own session
            //    creation (and clobbering the messages already streaming in
            //    over WebSocket). `just_created_session` is what tells that
            //    Memo to skip the redundant fetch. Nothing about knowing the
            //    id in advance eliminates that race — the fetch would race
            //    the server-side row's creation exactly the same either way.
            //
            // `pending_new_session_id` (the optimistic id used only for the
            // WS event filter, cleared once `current_session_id` catches up
            // — see its declaration above and the state-management effect
            // below) and `just_created_session` (used only to skip the
            // redundant reload once the URL changes) are two DISTINCT
            // mechanisms solving two different problems. Don't try to
            // collapse them into one signal — no changes made here reduce
            // this handler or `just_created_session`; a full audit of every
            // path that can legitimately reach this handler (shared-session
            // broadcasts, multi-tab, the MCP chart deep-link flow) would be
            // needed before removing it, and that audit hasn't been done.
            let unsub_session_created = ws.subscribe("session_created", move |msg| {
                let current_sid = current_session_id.get_untracked();
                let expected_sid = resolve_engine_session_id(current_sid.clone(), pending_new_session_id.get_untracked());
                if expected_sid.is_none() || msg.session_id != expected_sid { return; }
                let state = chat_state_session.state().get_untracked();

                // Skip if this session was just created by on_send — metadata is already set
                if let Some(msg_sid) = &msg.session_id
                    && just_created_session.get_untracked().as_deref() == Some(msg_sid.as_str()) {
                        return;
                    }

                // Only process if we don't have a session ID yet AND we're in SENDING state
                if current_sid.is_none()
                    && state == crate::components::chat::ChatState::Sending
                    && let (Some(session_id_ref), Some(data)) =
                        (msg.session_id.as_ref(), msg.data.as_ref())
                {
                    let session_id = session_id_ref.clone();

                    // Mark as just-created BEFORE navigating so the URL change Effect
                    // sees is_just_created=true and does NOT reset chat_state.
                    // The WS session_created event can arrive BEFORE the HTTP response
                    // (the backend sends WS events then returns the HTTP response), so
                    // just_created_session may still be None here. Setting it now prevents
                    // the URL change Effect from calling chat_state_for_load.reset().
                    just_created_session.set(Some(session_id.clone()));

                    // Navigate to the new session URL (replace: true for new chat)
                    let path = format!("/chat/{}", session_id);
                    navigate_session(&path, leptos_router::NavigateOptions {
                        replace: true,
                        ..Default::default()
                    });

                    // Set title if present (null title = will arrive later via title_update)
                    if let Some(title) = data.get("title").and_then(|v| v.as_str()) {
                        set_session_title.set(title.to_string());
                    }

                    // Set session metadata from backend data
                    let shared = data.get("shared").and_then(|v| v.as_bool()).unwrap_or(false);
                    let created_by = data
                        .get("created_by")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    let slack_channel_id = data
                        .get("slack_channel_id")
                        .and_then(|v| v.as_str())
                        .map(String::from);

                    set_session_metadata.set(SessionDetail {
                        title: data.get("title").and_then(|v| v.as_str()).map(String::from),
                        shared,
                        created_by,
                        slack_channel_id,
                        chat_backend: data
                            .get("chat_backend")
                            .and_then(|v| v.as_str())
                            .map(String::from),
                    });
                }
            });

            // ── title_update ────────────────────────────────────────────
            // Matches React: Chat.jsx lines 376-383
            let unsub_title_update = ws.subscribe("title_update", move |msg| {
                if let (Some(sid), Some(data)) = (&msg.session_id, &msg.data)
                    && let Some(title) = data.get("title").and_then(|v| v.as_str()) {
                        let current_sid = current_session_id.get_untracked();
                        if current_sid.as_deref() == Some(sid.as_str()) {
                            set_session_title.set(title.to_string());
                        }
                    }
            });

            // ── Cleanup: unsubscribe page-specific events on unmount ────
            // Streaming and shared-message subscriptions belong to ChatRunStore.
            let unsub_session_created = send_wrapper::SendWrapper::new(unsub_session_created);
            let unsub_title_update = send_wrapper::SendWrapper::new(unsub_title_update);
            on_cleanup(move || {
                unsub_session_created.take()();
                unsub_title_update.take()();
            });
        });
    }

    // ── Filtered messages (pinned filter) ───────────────────────────────
    // Same-scope derive: `messages` (owned by the page-scoped ChatEngine)
    // and `show_pinned_only` (declared at the top of this component) are
    // both page-scoped — no Layout-scoped signal mixed in, so no disposal
    // hazard (KYO-500).
    let filtered_messages = Memo::new(move |_| {
        let msgs = messages.get(); // lint-allow: disposal-safe=same-scope derive, page-scoped messages (via this page ChatEngine) and show_pinned_only below, no Layout mix
        let pinned_only = show_pinned_only.get(); // lint-allow: disposal-safe=same-scope derive, page-scoped show_pinned_only and messages above, no Layout mix
        if pinned_only {
            msgs.into_iter().filter(|m| m.pinned).collect::<Vec<_>>()
        } else {
            msgs
        }
    });

    // Whether any messages are pinned (controls filter button visibility).
    // Single-source derive (page-scoped messages only) — no Layout-scoped
    // signal mixed in, so no disposal hazard (KYO-500).
    let has_pinned = Memo::new(move |_| messages.get().iter().any(|m| m.pinned)); // lint-allow: disposal-safe=single-source derive, page-scoped messages only

    // "Just now" and the like are recomputed when a message is added and when
    // a turn starts or ends; a kept message is otherwise never re-rendered.
    let times_as_of = Memo::new(move |_| {
        (
            messages.try_with(Vec::len).unwrap_or(0),
            is_streaming.try_get().unwrap_or(false),
        )
    });
    let list_body = message_list_body(
        is_loading.into(),
        current_session_id.into(),
        filtered_messages.into(),
        is_on_chat_route.into(),
    );

    // ── C5 — MCP deep-link chart context (?chart=<id>) ─────────────────
    // When a user clicks "Continue in Kyomi" in the MCP chart app (Claude.ai),
    // they arrive at /chat?chart=<contextId>. We fetch the stored context
    // from KV and bootstrap the conversation with the chart.
    // Matches React: Chat.jsx lines 835-886.
    #[cfg(target_arch = "wasm32")]
    {
        let location_search_chart = _location.search;
        let navigate_chart = navigate.clone();
        let engine_for_chart = engine.clone();
        Effect::new(move |_| {
            let search = location_search_chart.get();
            if search.is_empty() {
                return;
            }

            let url_params = web_sys::UrlSearchParams::new_with_str(&search).ok();
            let chart_id = url_params.as_ref().and_then(|p| p.get("chart"));

            let Some(chart_id) = chart_id else {
                return;
            };

            // Fetch chart context from KV via server function
            let navigate_inner = navigate_chart.clone();
            let engine_inner = engine_for_chart.clone();
            // Use try_ variants throughout: the user may have navigated away
            // while the async KV fetch was in flight.
            leptos::task::spawn_local(async move {
                match get_chart_context(chart_id).await {
                    Ok(Some(ctx)) => {
                        // Store chart context for prepending to first user message
                        set_chart_context.try_set(Some(ctx.chart_markdown.clone()));

                        // Create an initial assistant message with the chart
                        let initial_message = ChatMessageItem {
                            message_id: format!(
                                "chart-context-{}",
                                js_sys::Date::now() as u64
                            ),
                            message_type: "assistant".to_string(),
                            content: format!(
                                "I'm ready to help you explore this chart:\n\n{}\n\nWhat would you like to know about it?",
                                ctx.chart_markdown
                            ),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pinned: false,
                            status: "complete".to_string(),
                            sent_by: None,
                            thinking_events: Vec::new(),
                            token_usage: None,
                            local_agent_error: None,
                        };

                        engine_inner.try_set_messages(vec![initial_message]);
                        set_session_title.try_set(
                            if ctx.title.is_empty() {
                                "Chart Exploration".to_string()
                            } else {
                                format!("Exploring: {}", ctx.title)
                            },
                        );
                        set_current_greeting.try_set(String::new());
                    }
                    Ok(None) => {
                        // Chart context expired or invalid — show friendly message
                        let initial_message = ChatMessageItem {
                            message_id: format!(
                                "chart-context-error-{}",
                                js_sys::Date::now() as u64
                            ),
                            message_type: "assistant".to_string(),
                            content: "This chart link has expired or is no longer available. You can still ask me anything about your data!".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pinned: false,
                            status: "complete".to_string(),
                            sent_by: None,
                            thinking_events: Vec::new(),
                            token_usage: None,
                            local_agent_error: None,
                        };

                        engine_inner.try_set_messages(vec![initial_message]);
                        set_current_greeting.try_set(String::new());
                    }
                    Err(e) => {
                        tracing::warn!("Failed to fetch chart context: {e}");
                        let initial_message = ChatMessageItem {
                            message_id: format!(
                                "chart-context-error-{}",
                                js_sys::Date::now() as u64
                            ),
                            message_type: "assistant".to_string(),
                            content: "This chart link has expired or is no longer available. You can still ask me anything about your data!".to_string(),
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            pinned: false,
                            status: "complete".to_string(),
                            sent_by: None,
                            thinking_events: Vec::new(),
                            token_usage: None,
                            local_agent_error: None,
                        };

                        engine_inner.try_set_messages(vec![initial_message]);
                        set_current_greeting.try_set(String::new());
                    }
                }

                // Clear the query parameter to prevent re-triggering on refresh
                if let Some(window) = web_sys::window()
                    && let Ok(pathname) = window.location().pathname() {
                        navigate_inner(&pathname, leptos_router::NavigateOptions {
                            replace: true,
                            ..Default::default()
                        });
                    }
            });
        });
    }

    // ── Phase 11 — Chart exploration context ─────────────────────────────
    // Handle "Ask about this chart" navigation. When the user navigates to
    // /chat with ?exploreChart=true&chartMarkdown=... or ?createWatch=true,
    // we store the context and display an initial assistant message.
    // Matches React: Chat.jsx lines 806-833, 888-916.
    #[cfg(target_arch = "wasm32")]
    {
        let location_search = _location.search;
        let navigate_explore = navigate.clone();
        let engine_for_explore = engine.clone();
        Effect::new(move |_| {
            let search = location_search.get();
            if search.is_empty() {
                return;
            }

            // Parse query params using web_sys::UrlSearchParams for proper decoding
            let url_params = web_sys::UrlSearchParams::new_with_str(&search).ok();
            let get_param = |name: &str| -> Option<String> {
                url_params.as_ref().and_then(|p| p.get(name))
            };

            let has_explore_chart = get_param("exploreChart").as_deref() == Some("true");
            let chart_markdown = get_param("chartMarkdown");
            let chart_title = get_param("chartTitle");
            let has_create_watch = get_param("createWatch").as_deref() == Some("true");

            if has_explore_chart {
                if let Some(ref markdown) = chart_markdown {
                    // Store chart context for prepending to first user message
                    set_chart_context.set(Some(markdown.clone()));

                    // Create an initial assistant message with the chart
                    let initial_message = ChatMessageItem {
                        message_id: format!("chart-context-{}", js_sys::Date::now() as u64),
                        message_type: "assistant".to_string(),
                        content: format!(
                            "I'm ready to help you explore this chart:\n\n{}\n\nWhat would you like to know about it?",
                            markdown
                        ),
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        pinned: false,
                        status: "complete".to_string(),
                        sent_by: None,
                        thinking_events: Vec::new(),
                        token_usage: None,
                        local_agent_error: None,
                    };

                    engine_for_explore.set_messages(vec![initial_message]);
                    set_session_title.set(
                        chart_title
                            .map(|t| format!("Exploring: {}", t))
                            .unwrap_or_else(|| "Chart Exploration".to_string()),
                    );
                    set_current_greeting.set(String::new());
                }
            } else if has_create_watch {
                // Phase 11 — Watch creation context
                // Matches React: Chat.jsx lines 888-916
                _set_watch_context.set(true);

                let initial_message = ChatMessageItem {
                    message_id: format!("watch-create-{}", js_sys::Date::now() as u64),
                    message_type: "assistant".to_string(),
                    content: "I can help you set up a watch to monitor your data. What would you like me to keep an eye on?\n\n\
                        For example, you could say:\n\
                        - \"Alert me if daily revenue drops more than 10%\"\n\
                        - \"Watch for unusual spikes in error rates\"\n\
                        - \"Monitor our conversion rate and tell me if it changes significantly\"\n\
                        - \"Check our inventory levels daily and warn me if anything is running low\"\n\n\
                        Just describe what you want to monitor, and I'll set it up for you.".to_string(),
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    pinned: false,
                    status: "complete".to_string(),
                    sent_by: None,
                    thinking_events: Vec::new(),
                    token_usage: None,
                    local_agent_error: None,
                };

                engine_for_explore.set_messages(vec![initial_message]);
                set_session_title.set("Setting up a Watch".to_string());
                set_current_greeting.set(String::new());
            }

            // M14 — Clear query params after processing so browser refresh
            // doesn't re-trigger the context effect.
            if (has_explore_chart || has_create_watch)
                && let Some(window) = web_sys::window()
                    && let Ok(location) = window.location().pathname() {
                        navigate_explore(&location, leptos_router::NavigateOptions {
                            replace: true,
                            ..Default::default()
                        });
                    }
        });
    }

    // M16 — mark-session-read is now called inside the session loading
    // spawn_local (above) right after messages are loaded, rather than in a
    // separate Effect that over-fires on metadata/session_id changes.

    // ── Callbacks ───────────────────────────────────────────────────────

    // Phase 9 — Toggle pin: update local state + call server function
    // Matches React: Chat.jsx lines 1345-1359
    let engine_for_pin = engine.clone();
    let on_toggle_pin = Callback::new(move |message_id: String| {
        // Optimistically toggle local state
        let mut msgs = engine_for_pin.messages().get_untracked();
        if let Some(msg) = msgs.iter_mut().find(|m| m.message_id == message_id) {
            msg.pinned = !msg.pinned;
        }
        engine_for_pin.set_messages(msgs);

        // Call server function (fire-and-forget)
        let sid = current_session_id.get_untracked();
        if let Some(session_id) = sid {
            let mid = message_id.clone();
            leptos::task::spawn_local(async move {
                if let Err(_e) = toggle_message_pin(session_id, mid).await {
                    // Revert on error would be ideal but matches React's
                    // fire-and-forget pattern (no error handling in React either)
                }
            });
        }
    });

    // Phase 9 — Show chart info modal with the chart's YAML spec
    // Matches React: handleShowChartInfo (Chat.jsx line 1324)
    let on_show_chart_info = Callback::new(move |spec: String| {
        set_chart_info_spec.set(Some(spec));
        set_chart_info_modal_open.set(true);
    });

    // Phase 9 — Open dashboard modal with message content
    // Matches React: Chat.jsx lines 1305-1311
    let on_open_dashboard_modal = Callback::new(move |content: String| {
        set_dashboard_modal_content.set(content);
        set_dashboard_modal_message_id.set(None);
        set_dashboard_modal_open.set(true);
    });

    // Phase 9 — Update message content via server function
    // Matches React: Chat.jsx lines 1361-1377
    let engine_for_update = engine.clone();
    let on_message_update = Callback::new(move |(message_id, new_content): (String, String)| {
        // Update local state immediately
        let mut msgs = engine_for_update.messages().get_untracked();
        if let Some(msg) = msgs.iter_mut().find(|m| m.message_id == message_id) {
            msg.content = new_content.clone();
        }
        engine_for_update.set_messages(msgs);

        // Call server function
        let sid = current_session_id.get_untracked();
        if let Some(session_id) = sid {
            let mid = message_id;
            leptos::task::spawn_local(async move {
                let _ = update_message_content(session_id, mid, new_content).await;
            });
        }
    });

    // Phase 9 — Share session handler
    // Matches React: Chat.jsx lines 1379-1403
    let handle_share = move |_| {
        let sid = current_session_id.get_untracked();
        if let Some(session_id) = sid {
            leptos::task::spawn_local(async move {
                match share_session(session_id).await {
                    Ok(()) => {
                        // try_update: the user may have navigated away while the
                        // server call was in flight.
                        set_session_metadata.try_update(|m| m.shared = true);
                    }
                    Err(_e) => {
                        // Error handling — could show toast in future
                    }
                }
            });
        }
    };

    // Phase 9 — Unshare session handler
    // Matches React: Chat.jsx lines 1405-1428 — opens confirmation dialog first
    let handle_unshare = move |_| {
        set_confirm_unshare_open.set(true);
    };

    // Called when user confirms the "Make Private?" dialog
    let on_confirm_unshare = Callback::new(move |()| {
        set_confirm_unshare_open.set(false);
        let sid = current_session_id.get_untracked();
        if let Some(session_id) = sid {
            leptos::task::spawn_local(async move {
                match unshare_session(session_id).await {
                    Ok(()) => {
                        // try_update: the user may have navigated away while the
                        // server call was in flight.
                        set_session_metadata.try_update(|m| m.shared = false);
                    }
                    Err(_e) => {
                        // Error handling — could show toast in future
                    }
                }
            });
        }
    });

    let on_cancel_unshare = Callback::new(move |()| {
        set_confirm_unshare_open.set(false);
    });

    // Phase 9 — Update session title handler
    // Matches React: Chat.jsx lines 1293-1303
    let on_title_save = Callback::new(move |new_title: String| {
        // M15 — Guard against empty titles (matches React: if (!newTitle.trim()) return)
        let trimmed = new_title.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        set_session_title.set(trimmed.clone());
        let sid = current_session_id.get_untracked();
        if let Some(session_id) = sid {
            leptos::task::spawn_local(async move {
                let _ = update_session_title(session_id, trimmed).await;
            });
        }
    });

    // ── Local agent model and effort (KYO-1043) ─────────────────────────
    let agent_options = AgentOptionsStore::new();
    // The id a new chat's composer was shown with. The agent is opened under it
    // before the first message, and that message creates the chat with it.
    let composer_session_id: RwSignal<Option<String>> = RwSignal::new(None);

    // ── Send message handler (Task 8.1, updated Phase 9/11) ─────────────
    // Matches React's sendMessage() in ChatInterface.jsx (lines 410-460)
    // and Chat.jsx lines 1121-1126 (chart context prepending).
    let chat_state_send = chat_state.clone();
    let navigate_send = navigate.clone();
    let ws_ctx_for_send = ws_ctx.clone();
    let engine_for_send = engine.clone();
    let (setup_try_chat, set_setup_try_chat) = signal(false);
    #[cfg(not(target_arch = "wasm32"))]
    let _ = set_setup_try_chat;
    let setup_try_for_send = setup_try_chat;
    let on_send = Callback::new(move |input_text: String| {
        // Validate: input not empty, can_send, WebSocket connected
        if input_text.trim().is_empty() {
            return;
        }
        if !chat_state_send.can_send.get_untracked() {
            return;
        }
        let ws_connected = ws_ctx_for_send
            .as_ref()
            .map(|ctx| ctx.connection_state.get_untracked() == ConnectionState::Connected)
            .unwrap_or(false);
        if !ws_connected {
            return;
        }

        // KYO-1029: the Try-it marker applies to this one starter message only.
        // Consume it here so later messages in the same mounted ChatPage never
        // carry setup_try.
        let setup_try = setup_try_for_send.try_get_untracked().unwrap_or(false);
        if setup_try {
            let _ = set_setup_try_chat.try_set(false);
        }

        // Add optimistic user message via engine (returns generated message_id)
        let user_message_id = engine_for_send.add_user_message(&input_text);

        // Phase 11 — If this is the first message in a chart exploration context,
        // prepend the chart markdown. Matches React: Chat.jsx lines 1121-1126.
        let mut message_to_send = input_text.clone();
        if let Some(chart_md) = chart_context.get_untracked()
            && current_session_id.get_untracked().is_none()
        {
            message_to_send = format!(
                "Here's a chart I'd like to explore:\n\n{}\n\nMy question: {}",
                chart_md, input_text
            );
            set_chart_context.set(None); // Clear after first use
        }

        // Phase 9 — Read skip_ai flag for shared conversations
        let skip_ai = skip_ai_response.get_untracked();

        // Compute time context
        let time_context = get_time_context();

        // KYO-494 — Resolve the session this message belongs to. For a
        // continued conversation this is the already-established id. For a
        // brand-new chat, mint the id *here* — synchronously, before the
        // network round trip — and publish it via `pending_new_session_id`
        // so the ChatEngine's WS event filter (`should_handle`) has a real
        // identity to match against from the first frame, instead of the
        // "no session yet" window that used to admit every session's
        // events. The server is told `is_new_session` and adopts this exact
        // id (`chat_service::prepare_chat_dispatch`) rather than generating
        // its own.
        let existing_session_id = current_session_id.get_untracked();
        let is_new_session = existing_session_id.is_none();
        let session_id = match existing_session_id {
            Some(sid) => sid,
            None => {
                let new_id = composer_session_id
                    .get_untracked()
                    .unwrap_or_else(generate_client_session_id);
                composer_session_id.set(None);
                pending_new_session_id.set(Some(new_id.clone()));
                new_id
            }
        };

        // A per-send token must not reuse the engines resettable user ID:
        // an earlier HTTP response may return after navigating away and back.
        engine_for_send.select_session(Some(session_id.clone()));
        let send_token = generate_client_session_id();
        chat_state_send.start_sending_with_token(&session_id, &send_token);

        // Call send_chat_message server function
        let run = engine_for_send.run();
        let chat_state_inner = run.chat_state.clone();
        let navigate_inner = navigate_send.clone();
        let engine_inner = engine_for_send.clone();
        let ws_for_acceptance = ws_ctx_for_send.clone();
        // C4 — Keep optimistic message ID for updating after server response
        let optimistic_id = user_message_id.clone();
        // M9 — Pass client_msg_id for shared conversation deduplication
        let client_msg_id = Some(user_message_id);
        // Capture the workspace default model at dispatch time so the value
        // reflects the model configured when the user clicked Send, not a
        // potentially-stale async read. Passing None falls back to the server's
        // own resolution chain (LLM_MODEL env var → built-in default).
        let dispatch_model = workspace_default_model.get_untracked();
        // The agent's values this message carries, so that they are applied
        // before its prompt whether or not a pick has answered yet.
        let turn_models = TurnModels {
            model: dispatch_model,
            agent_choices: agent_options.choices_for_send(&session_id),
        };
        // All signal writes inside this async block use try_ variants: the user
        // may navigate away (or the copilot sidebar may close) while send_chat_message
        // is awaiting a server response, disposing the page-scoped signals.
        leptos::task::spawn_local(async move {
            let time_ctx = if time_context.is_empty() {
                None
            } else {
                Some(time_context)
            };

            let response = if setup_try {
                send_setup_try_chat_message(
                    message_to_send,
                    session_id.clone(),
                    is_new_session,
                    time_ctx,
                    skip_ai,
                    client_msg_id,
                    Some(turn_models),
                )
                .await
            } else {
                send_chat_message(
                    message_to_send,
                    session_id.clone(),
                    is_new_session,
                    time_ctx,
                    skip_ai,
                    client_msg_id,
                    Some(turn_models),
                )
                .await
            };
            match response {
                Ok(response) => {
                    let current_session_id = engine_inner
                        .session_id()
                        .try_get_untracked()
                        .flatten();
                    session_metadata_backend_update(
                        set_session_metadata,
                        current_session_id.as_deref(),
                        &response.session_id,
                        response.chat_backend.clone(),
                    );
                    if let Some(payload) = cancellation_after_acceptance(
                        &chat_state_inner, &session_id, &send_token,
                        response.run_id.as_deref(), &response.assistant_message_id,
                    ) && let Some(ws) = ws_for_acceptance.as_ref() {
                        ws.send(payload);
                    }
                    // C4 — Update optimistic user message ID to server-assigned ID.
                    // React does: response.user_message_id → update optimistic msg.
                    if !response.user_message_id.is_empty() {
                        let server_id = response.user_message_id.clone();
                        if let Some(mut msgs) = run.messages.try_get_untracked() {
                            crate::components::chat::chat_engine::reconcile_user_message_id(
                                &mut msgs, &optimistic_id, &server_id,
                            );
                            run.messages.try_set(msgs);
                        }
                    }

                    // KYO-494 — Deliberately NOT clearing `pending_new_session_id`
                    // here. `current_session_id` is still None at this point
                    // (see the comments below — it's only set by the URL
                    // change Effect, after `navigate_inner` below completes)
                    // and clearing the fallback now would open a window where
                    // the session-id derive resolves to None right as the
                    // server starts streaming this chat's own first tokens —
                    // `should_handle` would then default-deny its own
                    // content. The fallback is cleared once the handover to
                    // `current_session_id` actually completes, in the "state
                    // management effect: clear / reset on URL change" below.

                    // Phase 9 — If skip_ai was enabled, reset state and return
                    // (no AI response expected). Matches React: Chat.jsx lines 1147-1151.
                    if response.skip_ai {
                        // A retained run may already be sending a newer turn
                        // when this older HTTP response arrives.
                        if !chat_state_inner.owns_send(&session_id, &send_token) {
                            engine_inner.sweep();
                            return;
                        }
                        chat_state_inner.reset();
                        if engine_inner.session_id().try_get_untracked().flatten().as_deref() == Some(session_id.as_str()) {
                            skip_ai_response.try_set(false);
                        }
                        // Still need to update session_id if new
                        if is_new_session && engine_inner.session_id().try_get_untracked().flatten().as_deref() == Some(session_id.as_str()) {
                            // M8 — Mark as just-created to skip redundant reload.
                            // Do NOT set current_session_id here — setting it before navigate
                            // causes a race: effects flush with url_session_id=None but
                            // current_session_id=Some(sid), triggering the (None, Some(_)) branch
                            // which resets chat_state and hides the stop button.
                            // The URL change Effect sets current_session_id after navigate completes.
                            just_created_session.try_set(Some(response.session_id.clone()));
                            let path = format!("/chat/{}", response.session_id);
                            navigate_inner(&path, leptos_router::NavigateOptions {
                                replace: true,
                                ..Default::default()
                            });
                        }
                        engine_inner.sweep();
                        return;
                    }

                    // WebSocket frames may beat this HTTP response. Bind the
                    // server-assigned assistant ID before reconciling any
                    // already-delivered terminal row or partial stream.
                    if chat_state_inner.state().try_get_untracked().is_some()
                        && let Some(msgs) = run.messages.try_get_untracked()
                    {
                        reconcile_send_reply(
                            &chat_state_inner, &session_id, &send_token,
                            &response.assistant_message_id, &msgs,
                        );
                    }

                    // Update current_session_id from response (for new chats)
                    //
                    // KYO-494 — this navigate only runs here, after the
                    // server has confirmed it accepted `session_id` (a
                    // Conflict/BadRequest response would have gone to the
                    // Err arm below instead, before this ever runs) — not
                    // optimistically at send time. See the `session_created`
                    // WS handler's doc comment further down for why that's
                    // still required now that the client mints the id.
                    if is_new_session && engine_inner.session_id().try_get_untracked().flatten().as_deref() == Some(session_id.as_str()) {
                        // M8 — Mark as just-created to skip redundant reload.
                        // Do NOT set current_session_id here — setting it before navigate
                        // causes a race: effects flush with url_session_id=None but
                        // current_session_id=Some(sid), triggering the (None, Some(_)) branch
                        // which resets chat_state and hides the stop button.
                        // The URL change Effect sets current_session_id after navigate completes.
                        just_created_session.try_set(Some(response.session_id.clone()));

                        // Navigate to the new session URL
                        let path = format!("/chat/{}", response.session_id);
                        navigate_inner(&path, leptos_router::NavigateOptions {
                            replace: true,
                            ..Default::default()
                        });
                    }
                }
                Err(err) => {
                    // Navigation preserves this run, so a cancelled turn's
                    // delayed HTTP failure must not interrupt a later send.
                    if !chat_state_inner.owns_send(&session_id, &send_token) {
                        engine_inner.sweep();
                        return;
                    }
                    // M11 — Display actual error text instead of generic message.
                    // React distinguishes budget-exhausted errors, etc.
                    let error_text = err.to_string();
                    let error_content = if error_text.is_empty() {
                        "Sorry, I encountered an error. Please try again.".to_string()
                    } else {
                        error_text.clone()
                    };
                    let error_msg = ChatMessageItem {
                        message_id: generate_user_message_id().replace("user-", "error-"),
                        message_type: "assistant".to_string(),
                        content: error_content,
                        timestamp: chrono::Utc::now().to_rfc3339(),
                        pinned: false,
                        status: "error".to_string(),
                        sent_by: None,
                        thinking_events: Vec::new(),
                        token_usage: None,
                        local_agent_error: None,
                    };
                    if let Some(mut msgs) = run.messages.try_get_untracked() {
                        msgs.push(error_msg);
                        run.messages.try_set(msgs);
                    }

                    chat_state_inner.set_error(&error_text);
                    // Preserve the failed first prompt and its error in a
                    // fresh draft before dropping its unpublished session ID.
                    if is_new_session && engine_inner.return_failed_draft(&session_id) {
                        agent_options.return_draft(&session_id);
                        pending_new_session_id.try_set(None);
                    }
                }
            }
            engine_inner.sweep();
        });

    });

    // KYO-1029: `/chat?setup=try` from the setup checklist opens a new chat
    // and sends a starter question once the WebSocket is connected.
    #[cfg(target_arch = "wasm32")]
    {
        let location_setup = use_location();
        let starter_sent = StoredValue::new(false);
        let on_send_setup = on_send;
        let ws_ctx_setup = ws_ctx.clone();
        let chat_state_setup = chat_state.clone();
        Effect::new(move |_| {
            if starter_sent.get_value() {
                return;
            }
            let search = location_setup.search.get();
            let is_setup_try = web_sys::UrlSearchParams::new_with_str(&search)
                .ok()
                .and_then(|params| params.get("setup"))
                .is_some_and(|value| value == "try");
            if !is_setup_try {
                return;
            }
            if url_session_id.get().is_some() {
                return;
            }
            let connected = ws_ctx_setup
                .as_ref()
                .map(|ctx| ctx.connection_state.get() == ConnectionState::Connected)
                .unwrap_or(false);
            if !connected || !chat_state_setup.can_send.get() {
                return;
            }
            starter_sent.set_value(true);
            set_setup_try_chat.try_set(true);
            on_send_setup.run(
                "What tables are in my connected datasource? Give me a quick summary of the data.".to_string()
            );
        });

    }

    // ── Cancel handler (Task 8.4) ───────────────────────────────────────
    // Matches React's handleCancel() in ChatInterface.jsx (lines 471-480).
    // Delegated to engine.cancel() which handles state transition and WS send.
    let engine_for_cancel = engine.clone();
    let on_cancel = Callback::new(move |_: ()| {
        engine_for_cancel.cancel();
    });

    // ── Derived signals for ChatInput ───────────────────────────────────
    let can_send_signal = chat_state.can_send;
    let show_stop_button_signal = chat_state.show_stop_button;

    // Extract thinking state ReadSignal (Copy) for use in the view template.
    // Must be extracted here rather than inside the view to avoid moving `engine`
    // into non-FnMut closures.
    let thinking_state_signal = engine.thinking().state();

    // Cumulative cost across all messages.
    // try_get: these signals may be disposed during page navigation while the
    // reactive graph is still re-evaluating (route signal triggers cascading
    // updates through derived signals that reference page-scoped signals).
    let cumulative_cost = Signal::derive(move || {
        let Some(map) = thinking_state_signal.try_get() else { return 0.0 };
        map.values()
            .filter_map(|ts| ts.token_usage.as_ref())
            .map(|tu| tu.cost)
            .sum::<f64>()
    });

    // Latest context usage from the most recent assistant message.
    let latest_context = Signal::derive(move || {
        let msgs = messages.try_get()?;
        let thinking_map = thinking_state_signal.try_get()?;
        msgs.iter()
            .rev()
            .filter(|m| m.message_type == "assistant")
            .find_map(|m| {
                thinking_map
                    .get(&m.message_id)
                    .and_then(|ts| ts.token_usage.clone())
            })
    });

    // Credits exhausted — disable chat input when workspace has no AI budget.
    // Matches React: Chat.jsx uses `creditsExhausted` from useCapabilities() to
    // disable the textarea and send button (Chat.jsx lines 1668-1677).
    //
    // KYO-548: this and the five derives immediately below (is_personal_mode,
    // is_self_hosted, current_user_id, llm_configured,
    // local_agents_available) are each a page-owned derive (created here, in this
    // page component body) — `Signal::derive` registers against whatever
    // Owner is current at construction, which is this page's Owner
    // regardless of what the closure reads (see
    // docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md).
    // Reading only the Layout-scoped user_ctx_resource does not by itself
    // make the DERIVE safe. Each is safe on the actual grounds: every read
    // is confined to this page's own view/effect tree (a descendant scope
    // of this same page Owner), so the derive and its readers dispose
    // together. See each derive's own comment below for its read sites.
    let credits_exhausted = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_page.rs:2115,2202); see KYO-548
            .and_then(|r| r.ok())
            .and_then(|ctx| ctx.capabilities.get("credits_exhausted").copied())
            .unwrap_or(false)
    });

    // ── Derived: user context fields ──────────────────────────────────────
    // KYO-548: page-owned derive; only read at chat_page.rs:1815
    // (personal_no_llm, itself only called from this page's own <Show when=...>).
    let is_personal_mode = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_page.rs:1815); see KYO-548
            .and_then(|r| r.ok())
            .map(|ctx| ctx.is_personal_mode)
            .unwrap_or(false)
    });

    // KYO-548: page-owned derive; only read at chat_page.rs:2209, inside
    // this page's own view tree.
    let is_self_hosted = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_page.rs:2209); see KYO-548
            .and_then(|r| r.ok())
            .map(|ctx| ctx.is_self_hosted)
            .unwrap_or(false)
    });

    // KYO-548: page-owned derive; read at chat_page.rs:1802 (same-scope
    // `is_owner` derive below, already correctly justified on these
    // grounds) and chat_page.rs:2173, both inside this page's own tree.
    let current_user_id = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view/derive tree (chat_page.rs:1802,2173); see KYO-548
            .and_then(|r| r.ok())
            .map(|ctx| ctx.user_id.clone())
            .unwrap_or_default()
    });

    // Check if LLM is configured — read from capabilities.
    // In personal mode without an LLM, we show a special empty state.
    // The `llm_configured` capability is set by the backend when an API key
    // is present. We derive it from the user context resource.
    // KYO-548: page-owned derive, same grounds as credits_exhausted above;
    // only read at chat_page.rs:1815 (personal_no_llm), inside this page's
    // own view tree.
    let llm_configured = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, all reads confined to this page's own view tree (chat_page.rs:1815); see KYO-548
            .and_then(|r| r.ok())
            .and_then(|ctx| ctx.capabilities.get("llm_configured").copied())
            .unwrap_or(true) // Default to true so we don't flash the empty state
    });

    // Whether the desktop app embedded a local-agent host (setup is desktop
    // only, so this is false in every hosted/web build). Gates the chat error
    // controls (design §10), the permission-listing effect, the footer's
    // settings fetch and the footer label itself.
    let local_agents_available = Signal::derive(move || {
        user_ctx_resource
            .get() // lint-allow: disposal-safe=page-owned derive, read only by page-owned consumers disposed with this page (chat error controls, permission-listing effect, personal-mode no-LLM gate, footer resource source, footer label); see KYO-548
            .and_then(|r| r.ok())
            .map(|ctx| ctx.local_agents_available)
            .unwrap_or(false)
    });

    // The Settings → AI agent list, used to resolve a chat's stored
    // `chat_backend` id to its display name for the input footer label
    // (design §7). Only fetched in a build with a local-agent host.
    let local_agent_settings_resource = Resource::new(
        move || local_agents_available.get(),
        move |available| async move {
            if available {
                get_local_agent_settings().await.map_err(|error| {
                    tracing::warn!(%error, "could not load local agent settings for the chat footer");
                    error.to_string()
                })
            } else {
                Ok(None)
            }
        },
    );
    let local_agent_settings = Signal::derive(move || {
        match local_agent_settings_resource.try_get().flatten() {
            Some(Ok(Some(settings))) => Some(settings),
            _ => None,
        }
    });
    let chat_backend_signal =
        Signal::derive(move || session_metadata.try_get().and_then(|metadata| metadata.chat_backend));

    // Which chat the model and effort control is for: an existing local-agent
    // chat, or a new one whose selected backend is a local agent.
    #[cfg(target_arch = "wasm32")]
    Effect::new(move |_| {
        // Leaving the chat page changes the URL before the page is gone.
        if !is_on_chat_route.get() {
            return;
        }
        let url_session = url_session_id.get();
        let is_new_chat = url_session.is_none();
        let selected = local_agent_settings.get().map(|settings| settings.selected);
        let agent_id = control_agent(
            local_agents_available.get(),
            is_new_chat,
            chat_backend_signal.get(),
            selected,
        );
        let chat = agent_id.map(|agent_id| match url_session {
            Some(session_id) => OptionsChat {
                session_id,
                agent_id,
                is_new: false,
            },
            None => {
                let sent = pending_new_session_id.get();
                let is_new = sent.is_none();
                let session_id = sent
                    .or_else(|| composer_session_id.get_untracked())
                    .unwrap_or_else(|| {
                        let id = generate_client_session_id();
                        composer_session_id.set(Some(id.clone()));
                        id
                    });
                OptionsChat {
                    session_id,
                    agent_id,
                    is_new,
                }
            }
        });
        if agent_options.select(chat) {
            load_agent_options(agent_options, false);
        }
    });
    let turn_running: Signal<bool> = chat_state.show_stop_button;
    #[cfg(target_arch = "wasm32")]
    if let Some(ws) = ws_ctx.as_ref() {
        let unsubscribe = ws.subscribe("local_agent_options", move |message| {
            let event = message
                .data
                .clone()
                .and_then(|data| serde_json::from_value::<LocalAgentOptionsEvent>(data).ok());
            match event {
                Some(event) => agent_options.apply_view(&event.session_id, event.view),
                None => tracing::warn!("unreadable local_agent_options message"),
            }
        });
        let unsubscribe = send_wrapper::SendWrapper::new(unsubscribe);
        on_cleanup(move || unsubscribe.take()());
    }
    let set_agent_option = Action::new_local(
        move |(chat, held, kind, value): &(OptionsChat, AgentChoices, AgentOptionKind, String)| {
            let (chat, held, kind, value) = (chat.clone(), held.clone(), *kind, value.clone());
            async move {
                let session_id = chat.session_id.clone();
                let result =
                    set_local_agent_option(chat.session_id, chat.agent_id, held, kind, value).await;
                agent_options.finish_pick(&session_id, result);
            }
        },
    );
    let agent_options_footer = AgentOptionsFooter {
        store: agent_options,
        turn_running,
        on_start: Callback::new(move |()| load_agent_options(agent_options, true)),
        on_pick: Callback::new(move |(kind, value): (AgentOptionKind, String)| {
            let held = agent_options.held();
            if let Some(chat) = agent_options.begin_pick(kind, &value) {
                set_agent_option.dispatch_local((chat, held, kind, value));
            }
        }),
    };

    // On mount and whenever the chat page switches chats, list the chat's
    // still-pending local-agent permission requests so a request raised while
    // the user was elsewhere (or before a reload) shows its card (design §6.4,
    // §4.7). The list is applied only when no permission WebSocket event
    // changed the run during the request; otherwise it is fetched again so a
    // newer pending/resolved frame is never overwritten.
    #[cfg(target_arch = "wasm32")]
    {
        let engine_for_permissions = engine.clone();
        let ws_ctx_for_permissions = ws_ctx.clone();
        Effect::new(move |_| {
            // Track the socket state so a reconnect re-lists requests whose
            // pending/resolved frame was missed while disconnected.
            let Some(ws) = ws_ctx_for_permissions.as_ref() else {
                return;
            };
            if ws.connection_state.get() != ConnectionState::Connected {
                return;
            }
            let Some(sid) = url_session_id.get() else {
                return;
            };
            if !local_agents_available.get() {
                return;
            }
            // Wait until the engine has attached the selected session's
            // retained run; this read re-runs the effect once it has.
            if engine_for_permissions.session_id().get().as_deref() != Some(sid.as_str()) {
                return;
            }
            let engine = engine_for_permissions.clone();
            leptos::task::spawn_local(async move {
                let mut settled = false;
                let mut attempts = 0;
                for _ in 0..3 {
                    let Some(epoch) = engine.permission_epoch(&sid) else {
                        return;
                    };
                    attempts += 1;
                    match list_local_agent_permissions(sid.clone()).await {
                        Ok(requests) => {
                            if engine.apply_listed_permissions(&sid, epoch, requests) {
                                settled = true;
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::debug!(
                                session_id = %sid,
                                %error,
                                "could not list local-agent permissions"
                            );
                            return;
                        }
                    }
                }
                if !settled && attempts == 3 {
                    tracing::warn!(
                        session_id = %sid,
                        "local-agent permission list did not settle after repeated racing events"
                    );
                }
            });
        });
    }

    // Whether there is anything to ask about: a datasource or an MCP
    // connection (for empty state). Its own query, so that refetching it when
    // one is added or removed leaves the rest of the app alone (KYO-1061).
    let chat_sources = use_query("chat_sources", || (), |_: ()| get_chat_has_sources());
    let has_chat_sources = Memo::new(move |_| {
        chat_sources
            .try_get()
            .flatten()
            .and_then(|r| r.ok())
            .unwrap_or(true) // Default to true so we don't flash the empty state
    });

    // Is the current user the session owner?
    // Same-scope derive: `current_user_id` (a page-owned Signal::derive,
    // even though it transitively reads the Layout-scoped user_ctx_resource
    // above) and `session_metadata` (declared at the top of this component)
    // are both owned by this page's reactive scope — no Layout-scoped
    // signal is read directly here, so no disposal hazard (KYO-500).
    let is_owner = Signal::derive(move || {
        let uid = current_user_id.get(); // lint-allow: disposal-safe=same-scope derive, page-scoped current_user_id and session_metadata below, no Layout mix
        let metadata = session_metadata.get(); // lint-allow: disposal-safe=same-scope derive, page-scoped session_metadata and current_user_id above, no Layout mix
        metadata
            .created_by
            .as_ref()
            .map(|cb| cb.user_id == uid)
            .unwrap_or(true) // If no created_by, assume owner (single-user)
    });

    // ── Render ──────────────────────────────────────────────────────────

    // Phase 12 — Personal mode without LLM: show settings prompt
    // Matches React: ChatInterface.jsx lines 488-526 and Chat.jsx lines 1433-1457
    let personal_no_llm = move || {
        let is_new_chat = url_session_id.try_get().flatten().is_none();
        let chat_backend = chat_backend_signal.try_get().flatten();
        let settings_state = local_agent_settings_resource.try_get().flatten();
        let backend = chat_backend_state(
            is_new_chat,
            chat_backend.as_deref(),
            session_backend_loaded.try_get().unwrap_or(false),
            settings_state.as_ref(),
        );
        personal_mode_requires_llm_provider(
            is_personal_mode.get(),
            llm_configured.get(),
            local_agents_available.get(),
            backend,
        )
    };

    // Phase 12 — Nothing connected empty state
    let no_chat_sources = move || !has_chat_sources.get();
    let permissions = use_permissions();

    view! {
        <>
        <Show
            when=move || !personal_no_llm()
            fallback=move || {
                // Phase 12.2 — Personal mode without LLM configured
                view! {
                    <div class="flex flex-col items-center justify-center h-full w-full p-8 bg-background">
                        <div class="max-w-md w-full bg-card border border-border rounded-lg p-8 shadow text-center">
                            <div class="text-muted-foreground mx-auto mb-6 flex items-center justify-center">
                                <Icon icon=phosphor_leptos::CHAT_CIRCLE_TEXT weight=IconWeight::Duotone size="64px" />
                            </div>
                            <h2 class="text-xl font-semibold text-foreground mb-3">
                                "Chat requires an AI provider"
                            </h2>
                            <p class="text-muted-foreground mb-6">
                                "Choose a local chat agent in setup, or use Kyomi from another tool via MCP."
                            </p>
                            <div class="flex flex-col gap-3">
                                <ButtonLink href="/setup#chat-agent">"Open Settings"</ButtonLink>
                                <ButtonLink href="/setup" variant=ButtonVariant::Secondary>"Learn about MCP"</ButtonLink>
                            </div>
                        </div>
                    </div>
                }
            }
        >
            <Show
                when=move || !no_chat_sources()
                fallback=move || {
                    // Phase 12.1 — Nothing connected empty state
                    // Uses the shared EmptyState component to stay structurally
                    // identical to /dashboards and /knowledge.
                    view! {
                        <div class="flex flex-col h-full bg-background overflow-y-auto">
                            <div class="p-4 md:p-6 w-full">
                                {move || nothing_connected_state(
                                    permissions.can(Permission::ManageDatasources),
                                )}
                            </div>
                        </div>
                    }
                }
            >
                <div class="flex flex-col h-full bg-background overflow-x-hidden" style="flex-direction: column;">
                    <div class="flex-1 flex flex-col overflow-hidden">
                        // Chat Header — only rendered when a session is active.
                        // The empty/no-session state is bare: the EmptyState below
                        // already carries its own heading and the top bar would
                        // duplicate that affordance. See KYO-21.
                        <Show when=move || !messages.get().is_empty()>
                            <div class="page-header h-16 px-4 md:px-6 flex-shrink-0 z-20 flex items-center justify-between gap-4">
                                    // Left side: back button + title + badges
                                    <div class="flex items-center gap-2 min-w-0 flex-1 overflow-hidden">
                                        // Back to chat list — DESIGN.md: detail pages must have back nav
                                        <ButtonLink
                                            href="/chats"
                                            variant=ButtonVariant::Ghost
                                            size=ButtonSize::Icon
                                            class="flex-shrink-0 text-muted-foreground hover:text-foreground"
                                            aria_label="Back to chats"
                                        >
                                            <Icon icon=phosphor_leptos::CARET_LEFT size="18px" />
                                        </ButtonLink>
                                        <Show
                                            when=move || current_session_id.get().is_some()
                                            fallback=move || view! {
                                                <div class="text-base font-semibold text-muted-foreground py-1">{"\u{00A0}"}</div>
                                            }
                                        >
                                            // Inline editable title
                                            <InlineEditableTitle
                                                // Single-source derive (page-scoped session_title only) — no
                                                // Layout-scoped signal mixed in, so no disposal hazard (KYO-500).
                                                value=Signal::derive(move || session_title.get()) // lint-allow: disposal-safe=single-source derive, page-scoped session_title only
                                                on_save=on_title_save
                                                placeholder="New Chat"
                                            />

                                            // Slack sync badge — show for channel threads (C/G prefix), not DMs (D prefix)
                                            // Matches React: Chat.jsx lines 1480-1497
                                            {move || {
                                                let meta = session_metadata.get();
                                                let is_slack_channel = meta.slack_channel_id.as_ref().map(|id| {
                                                    meta.shared && !id.starts_with('D')
                                                }).unwrap_or(false);

                                                if is_slack_channel {
                                                    view! {
                                                        <span class="inline-flex items-center rounded-full border px-2.5 py-0.5 text-xs font-semibold flex-shrink-0 gap-1" title="Synced with Slack channel thread">
                                                            // Slack icon
                                                            <svg class="w-3 h-3" viewBox="0 0 24 24" fill="currentColor">
                                                                <path d="M6 15a2 2 0 0 1-2 2a2 2 0 0 1-2-2a2 2 0 0 1 2-2h2v2zm1 0a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-5zm2-8a2 2 0 0 1-2-2a2 2 0 0 1 2-2a2 2 0 0 1 2 2v2H9zm0 1a2 2 0 0 1 2 2a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5zm8 2a2 2 0 0 1 2-2a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-2v-2zm-1 0a2 2 0 0 1-2 2a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2a2 2 0 0 1 2 2v5zm-2 8a2 2 0 0 1 2 2a2 2 0 0 1-2 2a2 2 0 0 1-2-2v-2h2zm0-1a2 2 0 0 1-2-2a2 2 0 0 1 2-2h5a2 2 0 0 1 2 2a2 2 0 0 1-2 2h-5z"/>
                                                            </svg>
                                                            "Slack Sync"
                                                        </span>
                                                    }.into_any()
                                                } else {
                                                    // Share/Private status badge
                                                    // Matches React: Chat.jsx lines 1497-1512
                                                    let shared = meta.shared;
                                                    let tooltip = if shared {
                                                        meta.created_by
                                                            .as_ref()
                                                            .map(|cb| format!("Owner: {}", cb.display_name))
                                                            .unwrap_or_else(|| "Owner: Unknown".to_string())
                                                    } else {
                                                        "Only you can see this conversation".to_string()
                                                    };
                                                    let badge_class = if shared {
                                                        "inline-flex items-center rounded-full border px-2.5 py-0.5 text-xs font-semibold flex-shrink-0 bg-primary text-primary-foreground"
                                                    } else {
                                                        "inline-flex items-center rounded-full border px-2.5 py-0.5 text-xs font-semibold flex-shrink-0 bg-secondary text-secondary-foreground"
                                                    };
                                                    let label = if shared { "Shared" } else { "Private" };
                                                    view! {
                                                        <span class=badge_class title=tooltip>
                                                            {label}
                                                        </span>
                                                    }.into_any()
                                                }
                                            }}
                                        </Show>
                                    </div>

                                    // Right side: actions
                                    <div class="flex items-center gap-2">
                                        // Share dropdown (owner only)
                                        // Matches React: Chat.jsx lines 1522-1586
                                        <Show when=move || {
                                            current_session_id.get().is_some()
                                            && is_owner.get()
                                        }>
                                            {move || {
                                                let shared = session_metadata.get().shared;
                                                let slack_id = session_metadata.get().slack_channel_id.clone();
                                                let is_slack_channel = slack_id.as_ref().map(|id| !id.starts_with('D')).unwrap_or(false);

                                                if shared {
                                                    if is_slack_channel {
                                                        // Slack channel conversations cannot be made private
                                                        view! {
                                                            <Button
                                                                variant=ButtonVariant::Secondary
                                                                size=ButtonSize::Sm
                                                                disabled=true
                                                                aria_label="Slack channel conversations are always shared with your team"
                                                            >
                                                                <Icon icon=phosphor_leptos::LOCK size="14px" />
                                                                <span class="hidden sm:inline">"Make Private"</span>
                                                            </Button>
                                                        }.into_any()
                                                    } else {
                                                        view! {
                                                            <Button
                                                                variant=ButtonVariant::Secondary
                                                                size=ButtonSize::Sm
                                                                aria_label="Make this conversation private"
                                                                on:click=handle_unshare
                                                            >
                                                                <Icon icon=phosphor_leptos::LOCK size="14px" />
                                                                <span class="hidden sm:inline">"Make Private"</span>
                                                            </Button>
                                                        }.into_any()
                                                    }
                                                } else {
                                                    view! {
                                                        <Button
                                                            variant=ButtonVariant::Secondary
                                                            size=ButtonSize::Sm
                                                            aria_label="Share this conversation with your workspace"
                                                            on:click=handle_share
                                                        >
                                                            <Icon icon=phosphor_leptos::SHARE_NETWORK size="14px" />
                                                            <span class="hidden sm:inline">"Share"</span>
                                                        </Button>
                                                    }.into_any()
                                                }
                                            }}
                                        </Show>

                                        // Pinned messages filter button
                                        // Matches React: Chat.jsx lines 1588-1609
                                        <Show when=move || current_session_id.get().is_some() && has_pinned.get()>
                                            <ToggleButton
                                                variant=Signal::derive(move || if show_pinned_only.get() { ButtonVariant::Active } else { ButtonVariant::Secondary })
                                                size=ButtonSize::Sm
                                                aria_label=MaybeProp::derive(move || Some(if show_pinned_only.get() { "Show all messages".to_string() } else { "Show only pinned messages".to_string() }))
                                                on:click=move |_| set_show_pinned_only.update(|v| *v = !*v)
                                            >
                                                <Icon icon=phosphor_leptos::STAR attr:class=move || if show_pinned_only.get() { "fill-current" } else { "" } size="14px" />
                                                <span>{move || if show_pinned_only.get() { "Pinned Only" } else { "Pinned" }}</span>
                                            </ToggleButton>
                                        </Show>
                                    </div>
                            </div>
                        </Show>

                        // Messages container
                        <div
                            node_ref=messages_container_ref
                            class=move || format!(
                                "flex-1 overflow-y-auto {}",
                                if !messages.get().is_empty() { "p-4 md:p-6" } else { "" }
                            )
                        >
                            {move || match list_body.get() {
                                MessageListBody::Loading => {
                                    // Loading existing session — skeleton placeholders shown immediately.
                                    // `message_list_body` picks this first to prevent reactive scope
                                    // disposal panic: old messages stay in the signal while loading,
                                    // so we must not let the <For> render while is_loading=true.
                                    // DESIGN.md: "Never use a bare spinner for page content."
                                    view! {
                                        <div class="p-4 md:p-6 space-y-6">
                                            // Skeleton: user message (right-aligned)
                                            <div class="flex flex-col items-end">
                                                <Skeleton class="h-12 w-48 rounded-2xl" />
                                                <Skeleton class="h-3 w-24 mt-1" />
                                            </div>
                                            // Skeleton: assistant message (full-width card)
                                            <div class="flex flex-col items-start w-full">
                                                <div class="w-full rounded-2xl border border-border bg-card shadow p-6 space-y-3">
                                                    <Skeleton class="h-4 w-3/4" />
                                                    <Skeleton class="h-4 w-full" />
                                                    <Skeleton class="h-4 w-2/3" />
                                                    <Skeleton class="h-32 w-full mt-2" />
                                                </div>
                                                <Skeleton class="h-3 w-20 mt-1" />
                                            </div>
                                            // Skeleton: another user message
                                            <div class="flex flex-col items-end">
                                                <Skeleton class="h-10 w-64 rounded-2xl" />
                                                <Skeleton class="h-3 w-20 mt-1" />
                                            </div>
                                        </div>
                                    }.into_any()
                                }
                                MessageListBody::NewChat => {
                                    let greeting = current_greeting.get();
                                    // New chat — greeting + inline input (vertically centered)
                                    // Matches React: new chat greeting (Chat.jsx lines 1624-1689)
                                    // React renders the input INSIDE the centered greeting area, NOT
                                    // at the bottom of the viewport. The bottom ChatInput is hidden
                                    // when messages are empty.
                                    view! {
                                        <div class="h-full flex items-center justify-center px-4">
                                            <div class="text-center w-full max-w-2xl -mt-24">
                                                <div class="mb-12">
                                                    <div class="mb-6">
                                                        // Kyomi sparkle logo (matches React's inline SVG)
                                                        <svg class="w-16 h-16 mx-auto" viewBox="0 0 80 80" xmlns="http://www.w3.org/2000/svg">
                                                            <g transform="translate(40, 40)">
                                                                <g fill="#d97706">
                                                                    <polygon points="0,-20 3,-8 0,-5 -3,-8"/>
                                                                    <polygon points="14,-14 8,-3 5,-5 8,-8"/>
                                                                    <polygon points="20,0 8,3 5,0 8,-3"/>
                                                                    <polygon points="14,14 3,8 0,5 3,8"/>
                                                                    <polygon points="0,20 -3,8 0,5 3,8"/>
                                                                    <polygon points="-14,14 -8,3 -5,5 -8,8"/>
                                                                    <polygon points="-20,0 -8,-3 -5,0 -8,3"/>
                                                                    <polygon points="-14,-14 -3,-8 0,-5 -3,-8"/>
                                                                </g>
                                                                <circle cx="0" cy="0" r="4" fill="#d97706"/>
                                                            </g>
                                                        </svg>
                                                    </div>
                                                    <h1 class="text-3xl md:text-4xl font-display font-normal text-foreground mb-8">
                                                        {greeting}
                                                    </h1>
                                                </div>
                                                // Inline chat input — centered with the greeting.
                                                // Matches React: Chat.jsx lines 1650-1686.
                                                // No cancel button needed on new chat screen.
                                                <div class="mt-8">
                                                    <ChatInput
                                                        on_send=on_send
                                                        on_cancel=on_cancel
                                                        can_send=can_send_signal
                                                        show_stop_button=show_stop_button_signal
                                                        connection_state=connection_state_signal
                                                        credits_exhausted=credits_exhausted.get()
                                                        inline=true
                                                        footer=chat_backend_footer(local_agents_available, chat_backend_signal, local_agent_settings, agent_options_footer)
                                                    />
                                                </div>
                                            </div>
                                        </div>
                                    }.into_any()
                                }
                                MessageListBody::List => {
                                    // Messages list
                                    // Matches React: <div className="w-full max-w-full space-y-6"> (Chat.jsx line 1692)
                                    // Use <For> keyed list so Leptos can reconcile items without
                                    // creating reactive signals inside a non-reactive closure,
                                    // which caused "disposed reactive value" WASM panics.
                                    view! {
                                        <div class="w-full max-w-6xl mx-auto space-y-6" style="display: block;">
                                            <For
                                                // The viewer is part of the key: it can resolve
                                                // after the messages load, and it decides which
                                                // side a shared chat's messages sit on.
                                                each=move || {
                                                    let viewer = current_user_id.get();
                                                    filtered_messages
                                                        .get()
                                                        .into_iter()
                                                        .map(|message| (viewer.clone(), message))
                                                        .collect::<Vec<_>>()
                                                }
                                                key=|(viewer, msg)| (viewer.clone(), msg.message_id.clone())
                                                children=move |(viewer, message)| {
                                                    let msg_id = message.message_id.clone();
                                                    // Memos, so a kept message is updated only when
                                                    // its own value changes.
                                                    // KYO-500: the memos below are single-source
                                                    // (page-scoped thinking_state_signal / messages,
                                                    // each owned by the ChatEngine created in this
                                                    // component body) — the child scope is nested
                                                    // under the page scope, not a Layout-scoped
                                                    // survivor of it, so no disposal hazard.
                                                    let thinking_signal = Memo::new({
                                                        let msg_id = msg_id.clone();
                                                        move |_| {
                                                            thinking_state_signal.get() // lint-allow: disposal-safe=single-source derive, page-scoped thinking_state_signal (via this page ChatEngine), For child scope nested under page scope
                                                                .get(&msg_id)
                                                                .cloned()
                                                                .unwrap_or_default()
                                                        }
                                                    });
                                                    // Reactive pin state — derived from the messages signal
                                                    // so that on_toggle_pin updates propagate without
                                                    // re-running the <For> children closure.
                                                    let is_pinned = Memo::new({
                                                        let msg_id = msg_id.clone();
                                                        move |_| {
                                                            messages.get() // lint-allow: disposal-safe=single-source derive, page-scoped messages (via this page ChatEngine), For child scope nested under page scope
                                                                .iter()
                                                                .find(|m| m.message_id == msg_id)
                                                                .map(|m| m.pinned)
                                                                .unwrap_or(false)
                                                        }
                                                    });
                                                    // The keyed <For> child is built once per message id;
                                                    // derive the live item so streaming content and a
                                                    // terminal error/complete update the mounted bubble.
                                                    let live_message = Memo::new({
                                                        let msg_id = msg_id.clone();
                                                        let initial = message.clone();
                                                        move |_| {
                                                            messages.get() // lint-allow: disposal-safe=single-source derive, page-scoped messages (via this page ChatEngine), For child scope nested under page scope
                                                                .into_iter()
                                                                .find(|m| m.message_id == msg_id)
                                                                .unwrap_or_else(|| initial.clone())
                                                        }
                                                    });
                                                    view! {
                                                        <ChatMessage
                                                            message=message.clone()
                                                            live_message=live_message.into()
                                                            thinking_state=thinking_signal.into()
                                                            is_streaming=is_streaming
                                                            active_message_id=active_message_id
                                                            current_session_id=current_session_id.into()
                                                            session_metadata=session_metadata.into()
                                                            current_user_id=viewer
                                                            on_toggle_pin=on_toggle_pin
                                                            on_open_dashboard_modal=on_open_dashboard_modal
                                                            on_show_chart_info=on_show_chart_info
                                                            on_message_update=on_message_update
                                                            is_pinned=is_pinned.into()
                                                            times_as_of=times_as_of.into()
                                                            local_agents_available=local_agents_available
                                                            permission_requests=permission_requests
                                                        />
                                                    }
                                                }
                                            />
                                        </div>
                                    }.into_any()
                                }
                            }}
                            // Scroll anchor — always at the bottom of the messages container
                            <div node_ref=messages_end_ref />
                        </div>

                        // Bottom-pinned input area — only shown when messages exist.
                        // Matches React: Chat.jsx line 1718 — `{messages.length > 0 && (`
                        // When messages are empty (new chat), the input is rendered inline
                        // with the greeting above, not at the bottom.
                        <Show when=move || !messages.try_get().map(|m| m.is_empty()).unwrap_or(true)>
                            <ChatInput
                                on_send=on_send
                                on_cancel=on_cancel
                                can_send=can_send_signal
                                show_stop_button=show_stop_button_signal
                                connection_state=connection_state_signal
                                credits_exhausted=credits_exhausted.try_get().unwrap_or(false)
                                footer=chat_backend_footer(local_agents_available, chat_backend_signal, local_agent_settings, agent_options_footer)
                                show_skip_ai=current_session_id.try_get().flatten().is_some()
                                skip_ai=skip_ai_response
                                context_tokens=Signal::derive(move || {
                                    latest_context.try_get().flatten().map(|tu| (tu.context_tokens, tu.context_window))
                                })
                                context_cost=Signal::derive(move || {
                                    if is_self_hosted.try_get().unwrap_or(false) {
                                        let cost = cumulative_cost.try_get().unwrap_or(0.0);
                                        if cost > 0.0 { Some(format_footer_cost(cost)) } else { None }
                                    } else {
                                        None
                                    }
                                })
                            />
                        </Show>
                    </div>
                </div>
            </Show>
        </Show>

        // Unshare confirmation dialog
        // Matches React: Chat.jsx lines 1405-1428 (confirm before making private)
        // Single-source derive (page-scoped confirm_unshare_open only) — no
        // Layout-scoped signal mixed in, so no disposal hazard (KYO-500).
        <ConfirmDialog
            open=Signal::derive(move || confirm_unshare_open.get()) // lint-allow: disposal-safe=single-source derive, page-scoped confirm_unshare_open only
            title="Make Private?"
            message="Are you sure you want to make this conversation private? Other workspace members will lose access to it."
            confirm_text="Make Private"
            destructive=false
            on_confirm=on_confirm_unshare
            on_cancel=on_cancel_unshare
        />

        // Save to Dashboard modal
        // Matches React: Chat.jsx lines 1803-1809
        // Single-source derive (page-scoped dashboard_modal_open only) — no
        // Layout-scoped signal mixed in, so no disposal hazard (KYO-500).
        <SaveDashboardModal
            open=Signal::derive(move || dashboard_modal_open.get()) // lint-allow: disposal-safe=single-source derive, page-scoped dashboard_modal_open only
            chart_yaml=dashboard_modal_content
            on_close=Callback::new(move |()| set_dashboard_modal_open.set(false))
            on_saved=Callback::new(move |_dashboard_id: String| {
                set_dashboard_modal_open.set(false);
            })
        />

        // Chart info modal — shown when user clicks chart info button in MarkdownRenderer.
        // Matches React: <ChartInfoModal open={chartInfoModal.isOpen} spec={chartInfoModal.spec} onClose={...} />
        {move || chart_info_spec.get().map(|spec| {
            let yaml_signal = Signal::derive({
                let spec = spec.clone();
                move || spec.clone()
            });
            view! {
                <ChartInfoModal
                    // Single-source derive (page-scoped chart_info_modal_open
                    // only) — no Layout-scoped signal mixed in, so no
                    // disposal hazard (KYO-500).
                    open=Signal::derive(move || chart_info_modal_open.get()) // lint-allow: disposal-safe=single-source derive, page-scoped chart_info_modal_open only
                    yaml=yaml_signal
                    on_close=Callback::new(move |()| set_chart_info_modal_open.set(false))
                />
            }
        })}

        // Required by ParentRoute — renders the matched child route's view.
        // Child routes (/chat and /chat/:session_id) have empty views, so this
        // renders nothing but must be present for the router to function.
        <Outlet/>
        </>
    }
}

#[cfg(test)]
mod tests {
    //! KYO-494 regression coverage for the optimistic-session-id handover.
    //!
    //! A prior version of this fix cleared `pending_new_session_id` as soon
    //! as the send's server response arrived — but `current_session_id` is
    //! still `None` at that point (it only becomes `Some` via the URL-driven
    //! effect, after `navigate_inner` runs later in the same handler). That
    //! opened a `None`/`None` window, during which this chat's *own*
    //! `chat_stream`/`chat_complete`/`agent_thinking` frames — which can
    //! already be arriving, since the agent is spawned server-side as soon
    //! as the session is created — were incorrectly default-denied by
    //! `should_handle`. These tests pin the actual resolution rule
    //! (`resolve_engine_session_id`, the function the page's `Signal::derive`
    //! really calls) and its interaction with `should_handle` across the
    //! three states of a new-chat send: in flight, handed over, and idle.

    use super::*;
    use crate::components::chat::chat_engine::should_handle;
    use kyomi_types::local_agent::{ChatBackend, LocalAgentSettings};

    fn settings_with(selected: ChatBackend) -> LocalAgentSettings {
        LocalAgentSettings {
            selected,
            agents: Vec::new(),
            shell_env_error: None,
            selection_explicit: false,
        }
    }

    /// A streamed chunk must not rebuild the message list: that closes the
    /// steps panel and drops a thought opened with "more".
    #[test]
    fn a_streamed_chunk_does_not_change_the_message_list_body() {
        Owner::new().with(|| {
            let message = |content: &str| ChatMessageItem {
                message_id: "answer-1".into(),
                message_type: "assistant".into(),
                content: content.into(),
                timestamp: "2026-12-19T00:00:00Z".into(),
                pinned: false,
                status: "in_progress".into(),
                sent_by: None,
                thinking_events: Vec::new(),
                token_usage: None,
                local_agent_error: None,
            };
            let messages = RwSignal::new(Vec::new());
            let body = message_list_body(
                Signal::stored(false),
                Signal::stored(Some("chat-1".into())),
                messages.into(),
                Signal::stored(true),
            );
            let builds = StoredValue::new(0);
            let rendered = Memo::new_with_compare(
                move |_| {
                    builds.update_value(|n| *n += 1);
                    body.get()
                },
                |_, _| true,
            );

            assert_eq!(rendered.get_untracked(), MessageListBody::NewChat);
            messages.set(vec![message("The")]);
            assert_eq!(rendered.get_untracked(), MessageListBody::List);
            let built = builds.get_value();
            messages.set(vec![message("The answer")]);
            assert_eq!(rendered.get_untracked(), MessageListBody::List);
            assert_eq!(builds.get_value(), built, "the chunk rebuilt the list");
        });
    }

    #[test]
    fn backend_state_maps_loading_error_and_loaded_settings() {
        let kyomi = settings_with(ChatBackend::Kyomi);
        let local = settings_with(ChatBackend::LocalAgent("opencode".into()));
        let error: Result<Option<LocalAgentSettings>, String> = Err("unreadable".into());
        // New chat: unknown/loading or failed settings, and the stale
        // pre-availability Ok(None), must stay Loading rather than Kyomi.
        assert_eq!(
            chat_backend_state(true, None, true, None),
            ChatBackendState::Loading
        );
        assert_eq!(
            chat_backend_state(true, None, true, Some(&error)),
            ChatBackendState::Loading
        );
        assert_eq!(
            chat_backend_state(true, None, true, Some(&Ok(None))),
            ChatBackendState::Loading
        );
        assert_eq!(
            chat_backend_state(true, None, false, Some(&Ok(Some(kyomi)))),
            ChatBackendState::Kyomi
        );
        assert_eq!(
            chat_backend_state(true, None, false, Some(&Ok(Some(local)))),
            ChatBackendState::LocalAgent
        );
        // Existing chat: a stored local backend wins immediately; only a
        // successfully loaded session with no stored backend is Kyomi.
        assert_eq!(
            chat_backend_state(false, Some("opencode"), false, None),
            ChatBackendState::LocalAgent
        );
        assert_eq!(
            chat_backend_state(false, None, false, None),
            ChatBackendState::Loading
        );
        assert_eq!(
            chat_backend_state(false, None, true, None),
            ChatBackendState::Kyomi
        );
    }

    #[test]
    fn personal_mode_without_an_llm_only_blocks_kyomi_backend_chats() {
        // Personal mode with no Kyomi key blocks a Kyomi-backend chat.
        assert!(personal_mode_requires_llm_provider(
            true,
            false,
            true,
            ChatBackendState::Kyomi,
        ));
        // A local-agent chat runs on that agent's login instead.
        assert!(!personal_mode_requires_llm_provider(
            true,
            false,
            true,
            ChatBackendState::LocalAgent,
        ));
        // Unknown/loading or failed settings/session metadata must not be
        // mistaken for Kyomi and wrongly block a local-agent chat.
        assert!(!personal_mode_requires_llm_provider(
            true,
            false,
            true,
            ChatBackendState::Loading,
        ));
        // Outside a desktop host (hosted/web) the personal-mode prompt still applies.
        assert!(personal_mode_requires_llm_provider(
            true,
            false,
            false,
            ChatBackendState::Kyomi,
        ));
        assert!(personal_mode_requires_llm_provider(
            true,
            false,
            false,
            ChatBackendState::Loading,
        ));
        // With an LLM key, or outside personal mode, the gate never applies.
        assert!(!personal_mode_requires_llm_provider(
            true,
            true,
            true,
            ChatBackendState::Kyomi,
        ));
        assert!(!personal_mode_requires_llm_provider(
            false,
            false,
            true,
            ChatBackendState::Kyomi,
        ));
        // Sanity: the local-agent ChatBackend still identifies itself as not
        // running on Kyomi's LLM.
        assert!(ChatBackend::Kyomi.runs_on_kyomi_llm());
        assert!(!ChatBackend::LocalAgent("opencode".into()).runs_on_kyomi_llm());
    }

    #[test]
    fn delayed_send_reply_keeps_the_backend_of_the_chat_still_open() {
        Owner::new().with(|| {
            let (metadata, set_metadata) = signal(SessionDetail {
                chat_backend: Some("opencode".into()),
                ..Default::default()
            });
            // A reply for a chat the user has left must not relabel this one.
            session_metadata_backend_update(
                set_metadata,
                Some("chat-b"),
                "chat-a",
                Some("claude-code".into()),
            );
            assert_eq!(
                metadata.try_get_untracked().unwrap().chat_backend.as_deref(),
                Some("opencode")
            );
            // Nor may a reply arriving while no chat is selected.
            session_metadata_backend_update(
                set_metadata,
                None,
                "chat-a",
                Some("claude-code".into()),
            );
            assert_eq!(
                metadata.try_get_untracked().unwrap().chat_backend.as_deref(),
                Some("opencode")
            );
            // The reply for the chat still open updates its own metadata.
            session_metadata_backend_update(
                set_metadata,
                Some("chat-a"),
                "chat-a",
                Some("claude-code".into()),
            );
            assert_eq!(
                metadata.try_get_untracked().unwrap().chat_backend.as_deref(),
                Some("claude-code")
            );
        });
    }

    #[test]
    fn restored_background_run_keeps_newer_content_and_loads_older_history() {
        let user = ChatMessageItem {
            message_id: "question".into(), message_type: "user".into(),
            content: "Question".into(), timestamp: String::new(), pinned: false,
            status: "complete".into(), sent_by: None, thinking_events: Vec::new(), token_usage: None, local_agent_error: None,
        };
        let mut partial = user.clone();
        partial.message_id = "answer".into();
        partial.message_type = "assistant".into();
        partial.content = "Before".into();
        partial.status = "in_progress".into();
        let mut live = partial.clone();
        live.content = "Before and during navigation".into();
        let merged = merge_run_history(vec![user.clone(), partial.clone()], &[live.clone()]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].message_id, "question");
        assert_eq!(merged[1].content, live.content);
        live.status = "complete".into();
        let merged = merge_run_history(vec![user, partial], &[live]);
        assert_eq!(merged[1].status, "complete");
    }

    fn history_row(id: &str, kind: &str, content: &str, status: &str) -> ChatMessageItem {
        ChatMessageItem {
            message_id: id.into(),
            message_type: kind.into(),
            content: content.into(),
            timestamp: String::new(),
            pinned: false,
            status: status.into(),
            sent_by: None,
            thinking_events: Vec::new(),
            token_usage: None,
            local_agent_error: None,
        }
    }

    #[test]
    fn remount_before_send_reply_reconciles_prompt_and_preserves_running_answer() {
        let prompt = history_row("persisted-user", "user", "Question", "complete");
        let answer = history_row("answer", "assistant", "Before", "in_progress");
        let optimistic = history_row("user-client-uuid", "user", "Question", "complete");
        let mut live_answer = answer.clone();
        live_answer.content = "Before and during navigation".into();
        let mut merged = merge_run_history(vec![prompt, answer], &[optimistic, live_answer]);
        assert_eq!(
            merged
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["persisted-user", "answer"]
        );
        assert_eq!(in_progress_assistant(&merged), Some("answer"));
        assert_eq!(merged[1].content, "Before and during navigation");
        // The delayed HTTP acknowledgement must not create a second keyed row.
        crate::components::chat::chat_engine::reconcile_user_message_id(
            &mut merged,
            "user-client-uuid",
            "persisted-user",
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged
                .iter()
                .filter(|row| row.message_id == "persisted-user")
                .count(),
            1
        );
    }

    #[test]
    fn repeated_prompt_content_reconciles_only_its_own_turn() {
        let old_prompt = history_row("old-user", "user", "Again", "complete");
        let old_answer = history_row("old-answer", "assistant", "Old", "complete");
        let new_prompt = history_row("new-user", "user", "Again", "complete");
        let new_answer = history_row("new-answer", "assistant", "New", "in_progress");
        let optimistic = history_row("user-new-uuid", "user", "Again", "complete");
        let merged = merge_run_history(
            vec![
                old_prompt.clone(),
                old_answer.clone(),
                new_prompt,
                new_answer.clone(),
            ],
            &[old_prompt, old_answer, optimistic, new_answer],
        );
        assert_eq!(
            merged
                .iter()
                .map(|row| row.message_id.as_str())
                .collect::<Vec<_>>(),
            vec!["old-user", "old-answer", "new-user", "new-answer"]
        );
        assert_eq!(
            merged
                .iter()
                .filter(|row| row.message_type == "user")
                .count(),
            2
        );
        assert_eq!(in_progress_assistant(&merged), Some("new-answer"));
    }

    #[test]
    fn history_before_first_stream_reconciles_prompt_after_known_previous_turn() {
        let old_prompt = history_row("old-user", "user", "Again", "complete");
        let old_answer = history_row("old-answer", "assistant", "Old", "complete");
        let prompt = history_row("new-user", "user", "Again", "complete");
        let answer = history_row("new-answer", "assistant", "", "in_progress");
        let optimistic = history_row("user-new-uuid", "user", "Again", "complete");
        let merged = merge_run_history(
            vec![old_prompt.clone(), old_answer.clone(), prompt, answer],
            &[old_prompt, old_answer, optimistic],
        );
        assert_eq!(merged.len(), 4);
        assert_eq!(merged[2].message_id, "new-user");
        assert_eq!(in_progress_assistant(&merged), Some("new-answer"));
    }

    #[test]
    fn first_history_before_stream_keeps_unresolved_prompt_before_running_answer() {
        let prompt = history_row("persisted-user", "user", "Question", "complete");
        let answer = history_row("answer", "assistant", "", "in_progress");
        let optimistic = history_row("user-client-uuid", "user", "Question", "complete");
        let mut merged = merge_run_history(vec![prompt, answer], &[optimistic]);
        assert_eq!(merged.iter().map(|row| row.message_id.as_str()).collect::<Vec<_>>(),
            vec!["persisted-user", "user-client-uuid", "answer"]);
        assert_eq!(in_progress_assistant(&merged), Some("answer"));
        crate::components::chat::chat_engine::reconcile_user_message_id(
            &mut merged, "user-client-uuid", "persisted-user",
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].message_id, "persisted-user");
        assert_eq!(in_progress_assistant(&merged), Some("answer"));
    }

    #[test]
    fn repeated_content_without_a_shared_turn_anchor_remains_distinct() {
        let persisted = history_row("earlier-user", "user", "Again", "complete");
        let optimistic = history_row("user-new-uuid", "user", "Again", "complete");
        let merged = merge_run_history(vec![persisted], &[optimistic]);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].message_id, "earlier-user");
        assert_eq!(merged[1].message_id, "user-new-uuid");
    }

    #[test]
    fn unresolved_prompt_stays_before_its_answer_without_content_deduplication() {
        let prompt = history_row(
            "persisted-user",
            "user",
            "Server-expanded question",
            "complete",
        );
        let answer = history_row("answer", "assistant", "Reply", "in_progress");
        let optimistic = history_row("user-client-uuid", "user", "Question", "complete");
        let mut merged = merge_run_history(vec![prompt, answer.clone()], &[optimistic, answer]);
        assert_eq!(in_progress_assistant(&merged), Some("answer"));
        assert_eq!(merged[1].message_id, "user-client-uuid");
        crate::components::chat::chat_engine::reconcile_user_message_id(
            &mut merged,
            "user-client-uuid",
            "persisted-user",
        );
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].content, "Server-expanded question");
        assert_eq!(in_progress_assistant(&merged), Some("answer"));
    }

    #[test]
    fn stale_read_merges_reasoning_without_reactivating_live_completion() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |id: &str| serde_json::json!({
            "event_id": id, "event_type": "agent_thought", "timestamp": "now", "title": id,
        });
        let live_event: ThinkingEvent = serde_json::from_value(event("02")).expect("live event");
        thinking.handle_thinking_event("a", live_event, None);
        thinking.update_token_usage("a", TokenUsage {
            input_tokens: 2, output_tokens: 3, total_tokens: 5,
            cost: 0.0, context_tokens: 0, context_window: 0,
        });
        thinking.complete_thinking("a");
        let stored = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: "prefix".into(), status: "in_progress".into(),
            timestamp: String::new(), pinned: false, sent_by: None,
            thinking_events: vec![event("01"), event("02")],
            token_usage: Some(serde_json::json!({ "input_tokens": 1, "output_tokens": 1 })),
            local_agent_error: None,
        };
        let mut live = stored.clone();
        live.content = "finished".into();
        live.status = "complete".into();
        assert!(live_assistant_is_newer(std::slice::from_ref(&live), std::slice::from_ref(&stored)));
        restore_stored_thinking(&thinking, std::slice::from_ref(&stored), Some(std::slice::from_ref(&live)));
        let state = thinking.get_for_message("a");
        assert_eq!(state.events.iter().map(|e| e.event_id.as_str()).collect::<Vec<_>>(), vec!["01", "02"]);
        assert!(!state.is_active);
        assert_eq!(state.token_usage.expect("live usage").input_tokens, 2);
        assert_eq!(live.content, "finished");
        assert_eq!(live.status, "complete");
        owner.cleanup();
    }

    #[test]
    fn equal_answer_snapshot_preserves_newer_live_reasoning_and_usage() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |id: &str| serde_json::json!({
            "event_id": id, "event_type": "agent_thought", "timestamp": "now", "title": id,
        });
        thinking.handle_thinking_event(
            "a", serde_json::from_value(event("live")).expect("live event"), None,
        );
        thinking.update_token_usage("a", TokenUsage {
            input_tokens: 8, output_tokens: 5, total_tokens: 13,
            cost: 0.0, context_tokens: 0, context_window: 0,
        });
        let stored = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: "same answer".into(), status: "in_progress".into(),
            timestamp: String::new(), pinned: false, sent_by: None,
            thinking_events: vec![event("stored")],
            token_usage: Some(serde_json::json!({ "input_tokens": 1, "output_tokens": 1 })),
            local_agent_error: None,
        };
        let live = stored.clone();
        assert!(!live_assistant_is_newer(std::slice::from_ref(&live), std::slice::from_ref(&stored)));
        restore_stored_thinking(&thinking, std::slice::from_ref(&stored), Some(std::slice::from_ref(&live)));
        let state = thinking.get_for_message("a");
        assert_eq!(state.events.iter().map(|e| e.event_id.as_str()).collect::<Vec<_>>(), vec!["live", "stored"]);
        assert!(state.is_active);
        assert_eq!(state.token_usage.expect("live usage").input_tokens, 8);
        owner.cleanup();
    }

    #[test]
    fn a_stored_offer_of_full_text_reaches_a_live_thought_that_missed_it() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |has_full_text: bool| serde_json::json!({
            "event_id": "thought-1", "event_type": "agent_thought",
            "timestamp": "now", "title": "Planning", "has_full_text": has_full_text,
        });
        let mut row = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: String::new(), status: "complete".into(), timestamp: String::new(),
            pinned: false, sent_by: None, thinking_events: vec![event(true)],
            token_usage: None,
            local_agent_error: None,
        };
        let live = serde_json::from_value(event(false)).expect("live event");
        thinking.handle_thinking_event("a", live, None);
        restore_stored_thinking(&thinking, std::slice::from_ref(&row), Some(std::slice::from_ref(&row)));
        assert!(thinking.get_for_message("a").events[0].has_full_text);
        row.thinking_events = vec![event(false)];
        restore_stored_thinking(&thinking, std::slice::from_ref(&row), Some(std::slice::from_ref(&row)));
        assert!(thinking.get_for_message("a").events[0].has_full_text, "never withdrawn");
        owner.cleanup();
    }

    #[test]
    fn stored_tool_completion_upgrades_live_start_but_not_the_reverse() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |status: &str| serde_json::json!({
            "event_id": "tool-1", "event_type": "tool_execution_start",
            "timestamp": "now", "title": status, "data": { "status": status },
        });
        let mut row = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: String::new(), status: "complete".into(), timestamp: String::new(),
            pinned: false, sent_by: None, thinking_events: vec![event("completed")],
            token_usage: None,
            local_agent_error: None,
        };
        let live_start = serde_json::from_value(event("processing")).expect("start event");
        thinking.handle_thinking_event("a", live_start, None);
        restore_stored_thinking(&thinking, std::slice::from_ref(&row), Some(std::slice::from_ref(&row)));
        let state = thinking.get_for_message("a");
        assert_eq!(state.events[0].title, "completed");
        assert!(!state.is_active);
        row.thinking_events = vec![event("processing")];
        restore_stored_thinking(&thinking, std::slice::from_ref(&row), Some(std::slice::from_ref(&row)));
        assert_eq!(thinking.get_for_message("a").events[0].title, "completed");
        owner.cleanup();
    }

    #[test]
    fn stored_thinking_equal_time_revision_matches_live_order() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |id: &str, kind: &str| serde_json::json!({
            "event_id": id, "event_type": kind,
            "timestamp": "2026-10-16T05:00:00Z", "title": id,
        });
        let start = event("a", "tool_execution_start");
        let peer = event("b", "agent_thought");
        let mut completion = event("a", "tool_execution_end");
        completion["data"] = serde_json::json!({"status": "completed"});
        for event in [&start, &peer, &completion] {
            thinking.handle_thinking_event("a", serde_json::from_value(event.clone()).expect("event"), None);
        }
        let live_ids = thinking.get_for_message("a").events.into_iter().map(|event| event.event_id).collect::<Vec<_>>();
        let mut stored = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: "answer".into(), status: "complete".into(), timestamp: String::new(),
            pinned: false, sent_by: None, thinking_events: vec![completion, peer], token_usage: None, local_agent_error: None,
        };
        for _ in 0..2 {
            restore_stored_thinking(&thinking, std::slice::from_ref(&stored), None);
            assert_eq!(thinking.get_for_message("a").events.into_iter().map(|event| event.event_id).collect::<Vec<_>>(), live_ids);
            stored.thinking_events.reverse();
        }
        owner.cleanup();
    }

    #[test]
    fn stored_thinking_hash_chronology_matches_live_and_stale_merge() {
        let owner = Owner::new();
        owner.set();
        let thinking = ThinkingManager::new();
        let event = |id: &str, second: u8, kind: &str| serde_json::json!({
            "event_id": id, "event_type": kind,
            "timestamp": format!("2026-10-16T05:00:0{second}Z"), "title": id,
        });
        let all = vec![
            event("1770000-001", 0, "agent_start"),
            event("ffffhash", 1, "agent_thought"),
            event("eeeehash", 2, "tool_execution_start"),
            event("aaaahash", 3, "tool_execution_end"),
            event("1770000-002", 4, "agent_complete"),
        ];
        let mut stored = ChatMessageItem {
            message_id: "a".into(), message_type: "assistant".into(),
            content: "answer".into(), status: "complete".into(), timestamp: String::new(),
            pinned: false, sent_by: None, thinking_events: all.clone(), token_usage: None, local_agent_error: None,
        };
        stored.thinking_events.reverse();
        restore_stored_thinking(&thinking, std::slice::from_ref(&stored), None);
        let expected = all.iter().map(|event| event["event_id"].as_str().expect("id")).collect::<Vec<_>>();
        assert_eq!(thinking.get_for_message("a").events.iter().map(|event| event.event_id.as_str()).collect::<Vec<_>>(), expected);
        thinking.clear_all();
        for event in &all[2..] {
            thinking.handle_thinking_event("a", serde_json::from_value(event.clone()).expect("live event"), None);
        }
        thinking.complete_thinking("a");
        let live = stored.clone();
        stored.status = "in_progress".into();
        stored.thinking_events = all[..3].to_vec();
        for _ in 0..2 {
            restore_stored_thinking(&thinking, std::slice::from_ref(&stored), Some(std::slice::from_ref(&live)));
            let state = thinking.get_for_message("a");
            assert_eq!(state.events.iter().map(|event| event.event_id.as_str()).collect::<Vec<_>>(), expected);
            assert!(!state.is_active);
        }
        owner.cleanup();
    }

    #[test]
    fn send_reply_reconciles_zero_chunk_before_or_after_http() {
        let owner = Owner::new();
        owner.set();
        let state = ChatStateMachine::new();
        let reply = ChatMessageItem {
            message_id: "b".into(), message_type: "assistant".into(),
            content: String::new(), status: "complete".into(), timestamp: String::new(),
            pinned: false, sent_by: None, thinking_events: Vec::new(), token_usage: None, local_agent_error: None,
        };
        state.start_sending_with_token("s1", "token-b");
        let other = ChatMessageItem { message_id: "a".into(), ..reply.clone() };
        reconcile_send_reply(&state.snapshot(), "s1", "token-b", "b", &[other, reply.clone()]);
        assert_eq!(state.state().get_untracked(), crate::components::chat::ChatState::Idle);
        state.start_sending_with_token("s1", "token-b2");
        reconcile_send_reply(&state.snapshot(), "s1", "token-b2", "b", &[]);
        assert_eq!(state.expected_assistant_id().get_untracked().as_deref(), Some("b"));
        assert_eq!(state.state().get_untracked(), crate::components::chat::ChatState::Sending);
        reconcile_send_reply(&state.snapshot(), "other", "token-b2", "a", std::slice::from_ref(&reply));
        assert_eq!(state.expected_assistant_id().get_untracked().as_deref(), Some("b"));
        owner.cleanup();
    }

    #[test]
    fn delayed_same_session_http_response_cannot_bind_a_later_send() {
        let owner = Owner::new();
        owner.set();
        let state = ChatStateMachine::new();
        let optimistic_id_a = "user_0";
        state.start_sending_with_token("session", "token-a");
        // Navigation resets A; B starts after returning to the same URL.
        state.reset();
        let optimistic_id_b = "user_0";
        assert_eq!(optimistic_id_a, optimistic_id_b);
        state.start_sending_with_token("session", "token-b");
        reconcile_send_reply(&state.snapshot(), "session", "token-a", "assistant-a", &[]);
        assert_eq!(state.expected_assistant_id().get_untracked(), None);
        assert_eq!(state.state().get_untracked(), crate::components::chat::ChatState::Sending);
        reconcile_send_reply(&state.snapshot(), "session", "token-b", "assistant-b", &[]);
        assert_eq!(state.expected_assistant_id().get_untracked().as_deref(), Some("assistant-b"));
        reconcile_send_reply(&state.snapshot(), "session", "token-a", "assistant-a", &[]);
        assert_eq!(state.expected_assistant_id().get_untracked().as_deref(), Some("assistant-b"));
        // Copilot still uses start_sending without a page token; it does not
        // accidentally accept a page HTTP response.
        state.start_sending("session");
        reconcile_send_reply(&state.snapshot(), "session", "token-a", "assistant-a", &[]);
        assert_eq!(state.expected_assistant_id().get_untracked(), None);
        owner.cleanup();
    }

    #[test]
    fn pending_cancellation_binds_the_accepted_run_and_ignores_replaced_sends() {
        use crate::components::chat::chat_state::{ChatState, ChatStateData};
        let owner = leptos::reactive::owner::Owner::new();
        owner.with(|| {
            let state = ChatStateData::new();
            state.start_sending_with_token("session", "first");
            assert!(state.request_cancel());
            let retained = state.clone();
            let payload = cancellation_after_acceptance(&retained, "session", "first", Some("run-first"), "assistant-first").expect("pending cancellation targets accepted run");
            assert_eq!(payload["run_id"], "run-first");
            assert_eq!(retained.state().get_untracked(), ChatState::Cancelling);
            assert_eq!(retained.expected_assistant_id().get_untracked().as_deref(), Some("assistant-first"));
            retained.reset();
            retained.start_sending_with_token("session", "second");
            assert!(retained.request_cancel());
            assert!(cancellation_after_acceptance(&state, "session", "first", Some("run-first"), "assistant-first").is_none());
            assert_eq!(retained.expected_assistant_id().get_untracked(), None);
            assert!(cancellation_after_acceptance(&retained, "session", "second", Some("run-second"), "assistant-second").is_some());
        });
        owner.cleanup();
    }

    #[test]
    fn restores_only_the_latest_in_progress_assistant_turn() {
        let msg = |id: &str, role: &str, status: &str| ChatMessageItem {
            message_id: id.to_string(),
            message_type: role.to_string(),
            content: String::new(),
            timestamp: String::new(),
            pinned: false,
            status: status.to_string(),
            sent_by: None,
            thinking_events: Vec::new(),
            token_usage: None,
            local_agent_error: None,
        };
        let mut messages = vec![msg("old", "assistant", "in_progress")];
        assert_eq!(in_progress_assistant(&messages), Some("old"));
        messages.push(msg("next", "user", "complete"));
        assert_eq!(in_progress_assistant(&messages), None);
        messages.push(msg("current", "assistant", "in_progress"));
        assert_eq!(in_progress_assistant(&messages), Some("current"));
        messages.last_mut().expect("latest message").status = "interrupted".to_string();
        assert_eq!(in_progress_assistant(&messages), None);
    }

    #[test]
    fn an_older_load_cannot_undo_a_live_completion() {
        let msg = |status: &str| ChatMessageItem {
            message_id: "turn-1".to_string(),
            message_type: "assistant".to_string(),
            content: String::new(),
            timestamp: String::new(),
            pinned: false,
            status: status.to_string(),
            sent_by: None,
            thinking_events: Vec::new(),
            token_usage: None,
            local_agent_error: None,
        };
        assert!(live_assistant_is_newer(&[msg("complete")], &[msg("in_progress")]));
        assert!(!live_assistant_is_newer(&[msg("in_progress")], &[msg("complete")]));
        assert!(!live_assistant_is_newer(&[msg("complete")], &[msg("complete")]));
        let mut live = msg("in_progress");
        live.content = "partial response".to_string();
        let mut snapshot = msg("in_progress");
        snapshot.content = "partial".to_string();
        assert!(live_assistant_is_newer(&[live.clone()], &[snapshot.clone()]));
        assert!(!live_assistant_is_newer(&[snapshot], &[live]));
        let user = ChatMessageItem { message_id: "user-1".into(), message_type: "user".into(), ..msg("complete") };
        assert!(live_assistant_is_newer(&[user.clone(), msg("complete")], std::slice::from_ref(&user)));
        assert!(!live_assistant_is_newer(&[user, msg("complete")], &[msg("complete")]));
    }

    #[test]
    fn resolves_to_pending_id_while_a_new_chat_send_is_in_flight() {
        // current_session_id == None, pending_new_session_id == Some(id):
        // the state between on_send's synchronous mint and the URL effect
        // catching up.
        let id = "11111111-1111-4111-8111-111111111111".to_string();
        let resolved = resolve_engine_session_id(None, Some(id.clone()));

        assert_eq!(resolved, Some(id.clone()));
        assert!(
            should_handle(resolved.as_deref(), Some(id.as_str())),
            "the engine must admit this chat's own frames while the send is in flight"
        );
    }

    #[test]
    fn resolves_to_current_id_once_handover_completes() {
        // current_session_id == Some(id) (URL effect has run and cleared the
        // pending fallback), pending_new_session_id == None.
        let id = "11111111-1111-4111-8111-111111111111".to_string();
        let resolved = resolve_engine_session_id(Some(id.clone()), None);

        assert_eq!(resolved, Some(id.clone()));
        assert!(should_handle(resolved.as_deref(), Some(id.as_str())));
    }

    #[test]
    fn prefers_current_id_over_a_stale_pending_id() {
        // Defends the ordering itself: if both are somehow set (shouldn't
        // happen given the call sites, but the rule must still be
        // unambiguous), the URL-driven id wins, never the optimistic one.
        let current = "22222222-2222-4222-8222-222222222222".to_string();
        let stale_pending = "33333333-3333-4333-8333-333333333333".to_string();

        let resolved = resolve_engine_session_id(Some(current.clone()), Some(stale_pending));

        assert_eq!(resolved, Some(current));
    }

    #[test]
    fn resolves_to_none_on_a_fresh_new_chat_with_no_send_in_flight() {
        // Baseline: sitting on an empty /chat page, nothing sent yet.
        let resolved = resolve_engine_session_id(None, None);

        assert_eq!(resolved, None);
        assert!(
            !should_handle(resolved.as_deref(), Some("some-other-session")),
            "an empty new chat must still default-deny another session's frames"
        );
    }

    #[test]
    fn format_uuid_v4_produces_a_well_formed_uuid_shape() {
        // Sanity check for the client-generated session id's format, since
        // the server rejects anything that doesn't parse as a UUID
        // (`chat_service::validate_client_session_id`).
        let formatted = format_uuid_v4([0xAB; 16]);

        assert_eq!(formatted.len(), 36);
        let parts: Vec<&str> = formatted.split('-').collect();
        assert_eq!(parts.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert!(formatted.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
        // Version nibble (first char of the third group) must be '4'.
        assert_eq!(parts[2].chars().next(), Some('4'));
        // Variant nibble (first char of the fourth group) must be 8/9/a/b.
        assert!(matches!(parts[3].chars().next(), Some('8' | '9' | 'a' | 'b')));
    }
}

// KYO-548 requires `Owner`/`Signal::derive` from `reactive_graph` directly, which
// this crate's other reactive tests (e.g. `pages/settings/team.rs`'s
// `current_user_id_from_memoized_...` test) exercise fine under plain `#[cfg(test)]`.
// This module is still gated on `feature = "ssr"` to match the convention used
// throughout this crate for tests that touch the reactive graph rather than pure
// functions — see docs/standards (kyomi-ui tests need `--features ssr`, otherwise
// the module silently does not compile and a zero-test run looks green).
#[cfg(all(test, feature = "ssr"))]
mod tests_disposal_scope {
    //! KYO-548 — proves the *mechanism* behind
    //! `docs/standards/leptos-frontend-patterns/derive-disposal-scope-is-where-it-was-created.md`
    //! directly against `reactive_graph` 0.2.14 (pinned via `Cargo.lock`; leptos
    //! 0.8.20), rather than reasoning about it from the Leptos book.
    //!
    //! This is a synthetic `Owner` hierarchy, not a live reproduction through real
    //! routing. No live reproduction was attempted or found: tracing every read site
    //! of the 12 corrected `chat_list.rs`/`chat_page.rs` justifications this ticket
    //! covers turned up no reader that can plausibly outlive the page that created
    //! the derive it reads (every read is inside that same page's own view/effect
    //! tree — see the corrected `// lint-allow:` comments at those sites), so there
    //! was no candidate panic path to drive through a mounted route. This test
    //! commits the mechanism to CI instead: it is exactly the reasoning a future
    //! `lint-allow: disposal-safe=` justification for this shape has to satisfy, and
    //! previously only lived in a throwaway, never-staged reproduction (see KYO-548's
    //! ticket description) that nobody else could re-run.
    //!
    //! What it proves: a `Signal::derive` registers against whichever `Owner` is
    //! current when it is CREATED (`reactive_graph` `wrappers.rs:631-649` ->
    //! `owner/arena_item.rs:47-64`), not against whatever it reads. Disposing that
    //! Owner removes the derive from the arena regardless of the lifetime of what it
    //! reads — contrasted here against the signal it reads, which is registered on a
    //! *parent* Owner and is deliberately still alive afterwards.
    use leptos::prelude::*;

    #[test]
    fn page_owned_derive_disposes_with_its_own_owner_while_what_it_reads_survives() {
        // "Layout" — the long-lived parent scope. A real Layout component's Owner
        // outlives every page mounted under it; a signal created here stands in for
        // something like `user_ctx_resource`, `WebSocketContext`, or `SyncStore`.
        let layout_owner = Owner::new();
        layout_owner.set();
        let (layout_signal, _set_layout_signal) = signal(42_i32);

        // "Page" — a child scope created while the Layout owner is current, exactly
        // as a routed page component is mounted as a child of its Layout's Owner.
        let page_owner = layout_owner.child();
        page_owner.set();

        // This mirrors the 12 corrected sites exactly: a `Signal::derive` created in
        // the page scope whose closure reads ONLY the Layout-scoped signal above —
        // no page-scoped signal is mixed in.
        let page_derive = Signal::derive(move || layout_signal.get() * 2);

        // Both alive before any disposal. `Signal<T>` (the `Signal::derive` wrapper
        // type) does not itself implement `IsDisposed` -- only the more primitive
        // arena types (`ReadSignal`, `ArenaItem`, `ArcMemo`, ...) do -- so the
        // derive's arena membership is asserted through `try_get()`'s `Option`
        // directly instead: `Get::get()` is defined as exactly
        // `self.try_get().unwrap_or_else(unwrap_signal!(self))` (`traits.rs:393`),
        // so `try_get()` returning `Some`/`None` IS the same arena-membership check
        // a bare `.get()` would panic on, not a proxy for it.
        assert!(!layout_signal.is_disposed(), "layout signal must start alive");
        assert_eq!(page_derive.try_get(), Some(84), "page derive must start alive");

        // Simulate the page being navigated away from. `Owner::cleanup()` is the
        // same explicit disposal path used in production (route unmount), not
        // reliance on Rust's Drop/refcounting.
        page_owner.cleanup();

        // The derive is gone — this is the panic surface a bare `.get()` on
        // `page_derive` would hit; `try_get()` reports it directly instead of
        // panicking.
        assert_eq!(
            page_derive.try_get(),
            None,
            "a page-owned Signal::derive must be disposed when its own (page) Owner \
             is cleaned up, regardless of what it reads -- the bare .get() this \
             stands in for would panic with \"Tried to access a reactive value that \
             has already been disposed.\""
        );

        // The contrast that is the whole point of this test: the signal the derive
        // read is registered on the PARENT (Layout) owner, which was never disposed,
        // so it is still perfectly alive. "This derive only reads a Layout-scoped
        // signal" is true and irrelevant -- the derive's own disposal is governed by
        // where IT was created, not by what it reads.
        assert!(
            !layout_signal.is_disposed(),
            "the Layout-scoped signal the derive read must survive its child page's \
             disposal untouched"
        );
        assert_eq!(layout_signal.try_get(), Some(42));
    }
}

/// KYO-1014 done-when 3: the chat page's unmount, chat switch and remount path
/// never cancels a running turn or calls a local-agent release.
#[cfg(all(test, feature = "ssr"))]
mod local_agent_page_navigation_tests {
    use super::*;
    use crate::components::chat::ChatState;
    use crate::components::chat::chat_run_store::ChatRunStore;
    use crate::components::chat::websocket_client::WebSocketMessage;

    fn mount_page(layout: &Owner, session_id: &str) -> (Owner, ChatEngine) {
        let owner = layout.child();
        let session = owner.with(|| RwSignal::new(Some(session_id.to_string())));
        let engine = owner.with(|| {
            ChatEngine::new(ChatEngineConfig {
                session_mode: SessionMode::External {
                    session_id: Signal::derive(move || session.get()),
                },
                context_type: None,
                custom_ws_events: vec![],
                on_custom_ws_event: None,
                context_content: None,
                context_label: None,
                document_id: None,
                view_context: None,
                historical_preview: None,
                before_send: None,
            })
        });
        (owner, engine)
    }

    fn frame(event: &str, session_id: &str, content: &str, offset: usize) -> WebSocketMessage {
        serde_json::from_value(serde_json::json!({
            "type": event,
            "session_id": session_id,
            "message_id": "answer",
            "data": {
                "content": content,
                "content_offset": offset,
                "full_content": content,
                "context_type": "chat",
            }
        }))
        .expect("websocket frame")
    }

    fn assistant(messages: &[ChatMessageItem]) -> Option<(String, String)> {
        messages
            .iter()
            .find(|m| m.message_type == "assistant")
            .map(|m| (m.content.clone(), m.status.clone()))
    }

    #[tokio::test]
    async fn navigation_switch_and_remount_leave_a_running_turn_untouched() {
        let _ = any_spawner::Executor::init_tokio();
        tokio::task::LocalSet::new()
            .run_until(async {
                let layout = Owner::new();
                let store = layout.with(|| {
                    let store = ChatRunStore::new();
                    provide_context(store);
                    store
                });

                // Chat page mounted on chat A; a turn is streaming.
                let (page_a, engine_a) = mount_page(&layout, "chat-a");
                store.receive("chat_stream", frame("chat_stream", "chat-a", "partial", 0));
                assert_eq!(
                    assistant(&engine_a.messages().get_untracked()),
                    Some(("partial".into(), "in_progress".into()))
                );
                assert_eq!(
                    engine_a.chat_state().state().get_untracked(),
                    ChatState::Streaming
                );

                // 1. Navigating away disposes the page view only; the shared run stays live.
                page_a.cleanup();
                let (page_b, engine_b) = mount_page(&layout, "chat-b");
                assert!(engine_b.messages().get_untracked().is_empty());
                // The retained chat A run still receives frames while chat B is mounted.
                store.receive("chat_stream", frame("chat_stream", "chat-a", " in background", 7));

                // 2. Switching back to chat A reattaches the still-running turn.
                engine_b.select_session(Some("chat-a".into()));
                assert_eq!(
                    assistant(&engine_b.messages().get_untracked()),
                    Some(("partial in background".into(), "in_progress".into()))
                );
                assert_eq!(
                    engine_b.chat_state().state().get_untracked(),
                    ChatState::Streaming
                );

                // 3. Remounting the chat page on chat A after navigating away again.
                page_b.cleanup();
                let (page_a_again, engine_a_again) = mount_page(&layout, "chat-a");
                assert_eq!(
                    assistant(&engine_a_again.messages().get_untracked()),
                    Some(("partial in background".into(), "in_progress".into()))
                );
                assert_eq!(
                    engine_a_again.chat_state().state().get_untracked(),
                    ChatState::Streaming
                );
                store.receive(
                    "chat_complete",
                    frame("chat_complete", "chat-a", "partial in background and done", 0),
                );
                assert_eq!(
                    assistant(&engine_a_again.messages().get_untracked()),
                    Some(("partial in background and done".into(), "complete".into()))
                );
                page_a_again.cleanup();
            })
            .await;
    }

    #[test]
    fn chat_page_cleanup_has_no_cancel_or_release_call_and_no_release_server_fn_is_wired() {
        let src = include_str!("chat_page.rs");
        let production = &src[..src
            .find("#[cfg(test)]\nmod tests {")
            .expect("production tests boundary")];
        let start = production
            .find("// ── Cleanup: unsubscribe page-specific events on unmount")
            .expect("page cleanup block");
        let end = start
            + production[start..]
                .find("// ── Filtered messages")
                .expect("end of page cleanup block");
        let cleanup = &production[start..end];
        assert!(!cleanup.contains("cancel"), "{cleanup}");
        assert!(!cleanup.contains("release"), "{cleanup}");
        assert!(!cleanup.contains("delete_chat_session"), "{cleanup}");
        assert!(!production.contains("release_local_agent"));
    }
}

#[cfg(all(test, feature = "ssr"))]
mod agent_options_footer_tests {
    use super::*;
    use crate::components::chat::agent_options::control_agent;
    use kyomi_types::local_agent::{AgentChoices, AgentOptionValue, AgentOptionsView, ChatBackend};

    /// The footer as the page renders it, for a chat the page's rule selects.
    fn footer(available: bool, chat_backend: Option<&str>) -> String {
        Owner::new().with(|| {
            let store = AgentOptionsStore::new();
            let backend = chat_backend.map(str::to_string);
            store.select(
                control_agent(
                    available,
                    false,
                    backend.clone(),
                    Some(ChatBackend::LocalAgent("agent".into())),
                )
                .map(|agent_id| OptionsChat {
                    session_id: "s".into(),
                    agent_id,
                    is_new: false,
                }),
            );
            let value = AgentOptionValue {
                value: "m".into(),
                name: "Model One".into(),
            };
            store.apply_view(
                "s",
                AgentOptionsView::Stored {
                    choices: AgentChoices {
                        model: Some(value),
                        effort: None,
                    },
                },
            );
            let footer = chat_backend_footer(
                Signal::stored(available),
                Signal::stored(backend),
                Signal::stored(None),
                AgentOptionsFooter {
                    store,
                    turn_running: Signal::stored(false),
                    on_start: Callback::new(|()| {}),
                    on_pick: Callback::new(|_| {}),
                },
            );
            footer().to_html()
        })
    }

    #[test]
    fn a_local_agent_chat_has_the_control_beside_the_message_box() {
        assert!(footer(true, Some("agent")).contains("agent-options-trigger"));
    }

    #[test]
    fn a_kyomi_chat_has_no_control() {
        let html = footer(true, None);
        assert!(!html.contains("agent-options"), "{html}");
    }

    #[test]
    fn a_build_without_local_agents_has_no_control() {
        let html = footer(false, Some("agent"));
        assert!(!html.contains("agent-options"), "{html}");
    }
}
