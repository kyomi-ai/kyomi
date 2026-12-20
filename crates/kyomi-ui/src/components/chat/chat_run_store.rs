// SPDX-License-Identifier: AGPL-3.0-or-later

//! Layout-owned chat runs. Views attach to a session; the single WebSocket
//! listener keeps receiving its frames even when no chat view is mounted.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

use leptos::prelude::*;
use kyomi_types::local_agent::{LocalAgentPermissionEvent, PermissionRequestView};

use super::chat_state::{ChatState, ChatStateData};
use super::thinking::ThinkingData;
use crate::server_fns::chat::ChatMessageItem;

/// Monotonic epoch shared by every permission list across run instances.
/// A newly created run or a WebSocket permission event moves it forward, so a
/// stale mount-time list response for one run can never match another run for
/// the same session id.
static NEXT_PERMISSION_EPOCH: AtomicU64 = AtomicU64::new(0);

fn next_permission_epoch() -> u64 {
    NEXT_PERMISSION_EPOCH.fetch_add(1, Ordering::Relaxed) + 1
}

/// Pending local-agent permission requests for one chat run. `epoch` changes
/// on every WebSocket permission event so a chat page's mount-time list
/// response can tell whether it raced an event and retry instead of
/// overwriting newer state.
#[derive(Clone)]
pub(crate) struct PermissionData {
    requests: ArcRwSignal<Vec<PermissionRequestView>>,
    /// The assistant message each pending request belongs to, so a stale
    /// resolved frame from an earlier generation cannot remove a new turn's
    /// request that reuses the same ACP request id.
    message_ids: ArcRwSignal<HashMap<String, Option<String>>>,
    epoch: ArcRwSignal<u64>,
}

impl PermissionData {
    fn new() -> Self {
        Self {
            requests: ArcRwSignal::new(Vec::new()),
            message_ids: ArcRwSignal::new(HashMap::new()),
            epoch: ArcRwSignal::new(next_permission_epoch()),
        }
    }

    pub(crate) fn pending(&self) -> ArcReadSignal<Vec<PermissionRequestView>> {
        self.requests.read_only()
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.get_untracked()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.requests.with_untracked(Vec::is_empty)
    }

    pub(crate) fn upsert(&self, request: PermissionRequestView, message_id: Option<String>) {
        let request_id = request.request_id.clone();
        self.requests.update(|requests| {
            if let Some(existing) = requests
                .iter_mut()
                .find(|existing| existing.request_id == request.request_id)
            {
                *existing = request;
            } else {
                requests.push(request);
            }
        });
        self.message_ids.update(|ids| {
            ids.insert(request_id, message_id);
        });
        self.epoch.set(next_permission_epoch());
    }

    pub(crate) fn remove(&self, request_id: &str, message_id: Option<&str>) {
        let stored = self
            .message_ids
            .with_untracked(|ids| ids.get(request_id).cloned().flatten());
        if let (Some(stored), Some(incoming)) = (stored.as_deref(), message_id)
            && stored != incoming
        {
            // A resolved frame for a previous message/generation that reused
            // this request id; the current pending card belongs to a newer
            // message and must stay.
            return;
        }
        self.requests.update(|requests| {
            requests.retain(|request| request.request_id != request_id);
        });
        self.message_ids.update(|ids| {
            ids.remove(request_id);
        });
        // Even when the id was not present (for example a resolved event that
        // beat a mount-time list response), the epoch moved.
        self.epoch.set(next_permission_epoch());
    }

    pub(crate) fn replace(&self, requests: Vec<PermissionRequestView>) {
        self.requests.set(requests);
        self.message_ids.set(HashMap::new());
        self.epoch.set(next_permission_epoch());
    }

    pub(crate) fn clear(&self) {
        self.requests.try_update(Vec::clear);
        self.message_ids.try_update(HashMap::clear);
        self.epoch.try_set(next_permission_epoch());
    }
}

#[derive(Clone)]
pub(crate) struct ChatRun {
    pub messages: ArcRwSignal<Vec<ChatMessageItem>>,
    pub chat_state: ChatStateData,
    pub thinking: ThinkingData,
    pub permissions: PermissionData,
    pub context_type: Option<String>,
}

impl ChatRun {
    pub(crate) fn new(context_type: Option<String>) -> Self {
        Self {
            messages: ArcRwSignal::new(Vec::new()),
            chat_state: ChatStateData::new(),
            thinking: ThinkingData::new(),
            permissions: PermissionData::new(),
            context_type,
        }
    }

    fn is_live(&self) -> bool {
        matches!(
            self.chat_state.state().get_untracked(),
            ChatState::Sending | ChatState::Streaming | ChatState::Cancelling
        ) || self.messages.with_untracked(|messages| {
            messages
                .last()
                .is_some_and(|message| message.status == "in_progress")
        })
            || !self.permissions.is_empty()
    }
}

struct ViewRegistration {
    session_id: Option<String>,
    events: Vec<String>,
    callback: Option<Callback<(String, serde_json::Value)>>,
}

// Remember terminal message identities without retaining their content. This
// prevents late frames from recreating an evicted run, while a new assistant
// message in the same conversation can still start a fresh run.
const MAX_TERMINAL_MESSAGES: usize = 256;

struct StoreInner {
    runs: HashMap<String, ChatRun>,
    terminal_messages: HashSet<(String, String)>,
    terminal_order: VecDeque<(String, String)>,
    views: HashMap<u64, ViewRegistration>,
    next_view: u64,
    #[cfg(target_arch = "wasm32")]
    ws: Option<super::WebSocketContext>,
    #[cfg(target_arch = "wasm32")]
    subscriptions: HashMap<String, send_wrapper::SendWrapper<Box<dyn FnOnce()>>>,
}

/// Retains only mounted sessions and live runs. Completed runs have no idle
/// cache: the last view release or terminal event drops them immediately.
/// Live runs are deliberately exempt from an arbitrary count limit; dropping
/// one under memory pressure would reintroduce navigation gaps.
#[derive(Clone, Copy)]
pub struct ChatRunStore {
    inner: StoredValue<StoreInner>,
    pub(crate) generation: RwSignal<u64>,
}

impl Default for ChatRunStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatRunStore {
    pub fn new() -> Self {
        Self {
            inner: StoredValue::new(StoreInner {
                runs: HashMap::new(),
                terminal_messages: HashSet::new(),
                terminal_order: VecDeque::new(),
                views: HashMap::new(),
                next_view: 0,
                #[cfg(target_arch = "wasm32")]
                ws: None,
                #[cfg(target_arch = "wasm32")]
                subscriptions: HashMap::new(),
            }),
            generation: RwSignal::new(0),
        }
    }

    pub(crate) fn register_view(
        self,
        events: Vec<String>,
        callback: Option<Callback<(String, serde_json::Value)>>,
    ) -> u64 {
        #[cfg(target_arch = "wasm32")]
        for event in &events {
            self.subscribe(event);
        }
        let mut id = 0;
        self.inner.update_value(|inner| {
            inner.next_view += 1;
            id = inner.next_view;
            inner.views.insert(
                id,
                ViewRegistration {
                    session_id: None,
                    events,
                    callback,
                },
            );
        });
        id
    }

    pub(crate) fn attach(self, view: u64, session_id: Option<&str>, draft: ChatRun) -> ChatRun {
        let mut selected = draft.clone();
        self.inner.update_value(|inner| {
            if let Some(registration) = inner.views.get_mut(&view) {
                registration.session_id = session_id.map(str::to_string);
            }
            if let Some(sid) = session_id {
                selected = inner.runs.entry(sid.to_string()).or_insert(draft).clone();
            }
            inner.evict();
        });
        selected
    }

    pub(crate) fn release_view(self, view: u64) {
        self.inner.try_update_value(|inner| {
            inner.views.remove(&view);
            inner.evict();
        });
    }

    pub(crate) fn forget(self, session_id: &str) {
        self.inner.try_update_value(|inner| {
            inner.runs.remove(session_id);
        });
    }

    pub(crate) fn sweep(self) {
        self.inner.try_update_value(StoreInner::evict);
    }

    fn clear(self) {
        self.inner.try_update_value(|inner| {
            for run in inner.runs.values() {
                run.messages.set(Vec::new());
                run.thinking.clear_all();
                run.chat_state.reset();
                run.permissions.clear();
            }
            inner.runs.clear();
            inner.terminal_messages.clear();
            inner.terminal_order.clear();
            for view in inner.views.values_mut() {
                view.session_id = None;
            }
        });
        self.generation.try_update(|generation| *generation += 1);
    }

    pub fn receive(self, event: &str, msg: super::websocket_client::WebSocketMessage) {
        use super::chat_engine::{
            context_type_matches, error_event_context_type, handle_run_event,
        };
        let Some(sid) = msg.session_id.as_deref().filter(|sid| !sid.is_empty()) else {
            return;
        };
        let context_type = msg
            .data
            .as_ref()
            .and_then(|data| {
                if event == "agent_thinking" {
                    data.get("event")
                } else {
                    Some(data)
                }
            })
            .and_then(|data| data.get("context_type"))
            .and_then(|value| value.as_str());
        let context_type = if event == "error" {
            error_event_context_type(msg.data.as_ref())
        } else {
            context_type
        };
        // Parse the typed permission event once; a pending frame creates the
        // retained run so the card is there on return, while a resolved frame
        // never creates a run.
        let permission_event = if event == "local_agent_permission" {
            msg.data
                .as_ref()
                .and_then(|data| serde_json::from_value::<LocalAgentPermissionEvent>(data.clone()).ok())
        } else {
            None
        };
        let is_pending_permission = matches!(
            permission_event,
            Some(LocalAgentPermissionEvent::Pending { .. })
        );
        let creates_run = is_pending_permission;
        let mut run = None;
        let mut callbacks = Vec::new();
        self.inner.try_update_value(|inner| {
            if (matches!(event, "agent_thinking" | "chat_stream")
                || is_pending_permission)
                && msg.message_id.as_ref().is_some_and(|message_id| {
                    inner
                        .terminal_messages
                        .contains(&(sid.to_string(), message_id.clone()))
                })
            {
                return;
            }
            // Ephemeral sessions only exist while their view is active. Late
            // frames after deleting one must not recreate it in the store.
            // Main-chat producers explicitly send "chat"; these runs may
            // first arrive before a view mounts and route by session alone.
            if !inner.runs.contains_key(sid)
                && context_type.is_some_and(|context| context != "chat")
            {
                return;
            }
            if !inner.runs.contains_key(sid)
                && !creates_run
                && !matches!(
                    event,
                    "agent_thinking"
                        | "chat_stream"
                        | "chat_complete"
                        | "error"
                        | "request_cancelled"
                )
            {
                return;
            }
            let entry = inner
                .runs
                .entry(sid.to_string())
                .or_insert_with(|| ChatRun::new(None));
            if event != "token_usage_update"
                && !context_type_matches(entry.context_type.as_deref(), context_type)
            {
                return;
            }
            run = Some(entry.clone());
            for view in inner.views.values() {
                if view.session_id.as_deref() == Some(sid)
                    && view.events.iter().any(|name| name == event)
                    && let Some(callback) = view.callback
                {
                    callbacks.push(callback);
                }
            }
        });
        let Some(run) = run else { return };
        handle_run_event(&run, event, &msg, permission_event.as_ref());
        if let Some(message_id) = &msg.message_id {
            let terminal = run.messages.with_untracked(|messages| {
                messages.iter().any(|message| {
                    message.message_id == *message_id
                        && matches!(
                            message.status.as_str(),
                            "complete" | "error" | "cancelled" | "interrupted"
                        )
                })
            }) || matches!(event, "error" | "request_cancelled")
                && matches!(
                    run.chat_state.state().get_untracked(),
                    ChatState::Error | ChatState::Cancelled
                );
            if terminal {
                self.inner
                    .try_update_value(|inner| inner.remember_terminal(sid, message_id));
            }
        }
        if let Some(data) = msg.data {
            for callback in callbacks {
                callback.try_run((event.to_string(), data.clone()));
            }
        }
        self.sweep();
    }

    pub(crate) fn permission_epoch(self, session_id: &str) -> Option<u64> {
        self.inner.with_value(|inner| {
            inner
                .runs
                .get(session_id)
                .map(|run| run.permissions.epoch())
        })
    }

    /// Apply a mount-time list result only if no permission WebSocket event
    /// changed the run since the request began. Returns `true` when applied.
    pub(crate) fn apply_listed_permissions(
        self,
        session_id: &str,
        expected_epoch: u64,
        requests: Vec<PermissionRequestView>,
    ) -> bool {
        self.inner
            .try_update_value(|inner| {
                let Some(run) = inner.runs.get(session_id) else {
                    return false;
                };
                if run.permissions.epoch() != expected_epoch {
                    return false;
                }
                run.permissions.replace(requests);
                true
            })
            .unwrap_or(false)
    }

    #[cfg(target_arch = "wasm32")]
    fn subscribe(self, event: &str) {
        let ws = self.inner.with_value(|inner| {
            if inner.subscriptions.contains_key(event) {
                None
            } else {
                inner.ws.clone()
            }
        });
        let Some(ws) = ws else { return };
        let name = event.to_string();
        let unsubscribe = ws.subscribe(event, move |msg| self.receive(&name, msg));
        self.inner.update_value(|inner| {
            inner.subscriptions.insert(
                event.to_string(),
                send_wrapper::SendWrapper::new(unsubscribe),
            );
        });
    }
}

impl StoreInner {
    fn remember_terminal(&mut self, session_id: &str, message_id: &str) {
        let identity = (session_id.to_string(), message_id.to_string());
        if self.terminal_messages.insert(identity.clone()) {
            self.terminal_order.push_back(identity);
        }
        while self.terminal_order.len() > MAX_TERMINAL_MESSAGES {
            if let Some(oldest) = self.terminal_order.pop_front() {
                self.terminal_messages.remove(&oldest);
            }
        }
    }

    fn evict(&mut self) {
        let mounted = |sid: &str| {
            self.views
                .values()
                .any(|view| view.session_id.as_deref() == Some(sid))
        };
        let eligible: Vec<_> = self
            .runs
            .iter()
            .filter(|(sid, run)| !mounted(sid) && !run.is_live())
            .map(|(sid, _)| sid.clone())
            .collect();
        for sid in eligible {
            if let Some(run) = self.runs.remove(&sid)
                && let Some(last) = run.messages.with_untracked(|messages| {
                    messages
                        .last()
                        .filter(|message| message.message_type == "assistant")
                        .map(|message| message.message_id.clone())
                })
            {
                self.remember_terminal(&sid, &last);
            }
            tracing::debug!(session_id = %sid, reason = "terminal_without_view", "Evicted chat run");
        }
    }
}

/// Installed once under Layout's WebSocketProvider. Only this component owns
/// chat subscriptions; route cleanup merely releases a view registration.
#[component]
pub fn ChatRunStoreProvider(
    workspace_id: Signal<Option<String>>,
    children: Children,
) -> impl IntoView {
    let store = ChatRunStore::new();
    provide_context(store);
    Effect::new(move |previous: Option<Option<String>>| {
        let workspace = workspace_id.get();
        if previous.is_some_and(|previous| previous != workspace) {
            store.clear();
        }
        workspace
    });
    #[cfg(target_arch = "wasm32")]
    {
        let ws = expect_context::<super::WebSocketContext>();
        store.inner.update_value(|inner| inner.ws = Some(ws));
        for event in [
            "agent_thinking",
            "chat_stream",
            "chat_complete",
            "token_usage_update",
            "error",
            "request_cancelled",
            "shared_chat_message",
            "local_agent_permission",
        ] {
            store.subscribe(event);
        }
        on_cleanup(move || {
            if let Some(subscriptions) = store
                .inner
                .try_update_value(|inner| std::mem::take(&mut inner.subscriptions))
            {
                for (_, unsubscribe) in subscriptions {
                    unsubscribe.take()();
                }
            }
        });
    }
    children()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame(
        event: &str,
        session: Option<&str>,
        content: &str,
        offset: usize,
    ) -> super::super::websocket_client::WebSocketMessage {
        serde_json::from_value(json!({
            "type": event, "session_id": session, "message_id": "answer",
            "timestamp": "2026-09-27T01:00:00Z",
            "data": { "content": content, "content_offset": offset, "full_content": content,
                "context_type": "chat" }
        }))
        .expect("valid WebSocket fixture")
    }

    fn attach(store: ChatRunStore, sid: &str) -> (u64, ChatRun) {
        let view = store.register_view(vec![], None);
        (view, store.attach(view, Some(sid), ChatRun::new(None)))
    }

    #[test]
    fn thinking_usage_errors_and_cancellation_follow_the_retained_session() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (view, run) = attach(store, "a");
            let mut thought = frame("agent_thinking", Some("a"), "", 0);
            thought.data = Some(json!({ "event": {
                "event_id": "step-1", "event_type": "agent_thought",
                "timestamp": "now", "title": "Working while away"
            }}));
            store.receive("agent_thinking", thought);
            store.release_view(view);
            let mut usage = frame("token_usage_update", Some("a"), "", 0);
            usage.data = Some(json!({"token_usage": {"input_tokens": 12, "output_tokens": 8}}));
            store.receive("token_usage_update", usage);
            let state = run.thinking.get_for_message("answer");
            assert_eq!(state.events[0].title, "Working while away");
            assert_eq!(
                state
                    .token_usage
                    .expect("usage retained while unmounted")
                    .output_tokens,
                8
            );
            store.receive(
                "request_cancelled",
                frame("request_cancelled", Some("a"), "", 0),
            );
            assert!(run.thinking.get_for_message("answer").cancelled);
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
            store.receive("chat_stream", frame("chat_stream", Some("b"), "partial", 0));
            let mut error = frame("error", Some("b"), "", 0);
            error.data = Some(json!({"error": "test error"}));
            store.receive("error", error);
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }

    #[test]
    fn navigation_retains_all_frames_and_terminal_unmounted_run_is_evicted() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (view, run) = attach(store, "a");
            store.receive("chat_stream", frame("chat_stream", Some("a"), "before ", 0));
            store.release_view(view);
            store.receive("chat_stream", frame("chat_stream", Some("a"), "away ", 7));
            let (returning, restored) = attach(store, "a");
            assert_eq!(restored.messages.get_untracked()[0].content, "before away ");
            assert_eq!(
                restored.chat_state.state().get_untracked(),
                ChatState::Streaming
            );
            store.receive("chat_stream", frame("chat_stream", Some("a"), "back", 12));
            assert_eq!(run.messages.get_untracked()[0].content, "before away back");
            store.release_view(returning);
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 1);
            store.receive(
                "chat_complete",
                frame("chat_complete", Some("a"), "before away back", 0),
            );
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }

    #[test]
    fn background_sessions_are_separate_and_missing_identity_is_rejected() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            store.receive("chat_stream", frame("chat_stream", Some("a"), "Alpha", 0));
            store.receive("chat_stream", frame("chat_stream", Some("b"), "Beta", 0));
            store.receive("chat_stream", frame("chat_stream", None, "foreign", 0));
            let (_, a) = attach(store, "a");
            let (_, b) = attach(store, "b");
            assert_eq!(a.messages.get_untracked()[0].content, "Alpha");
            assert_eq!(b.messages.get_untracked()[0].content, "Beta");
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 2);
        });
    }

    #[test]
    fn unseen_main_chat_thinking_accepts_contextless_terminal_events() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let mut thought = frame("agent_thinking", Some("a"), "", 0);
            thought.data = Some(json!({ "event": {
                "event_id": "background", "event_type": "agent_thought",
                "timestamp": "now", "title": "Background reasoning", "context_type": "chat"
            }}));
            store.receive("agent_thinking", thought);
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 1);
            let mut cancelled = frame("request_cancelled", Some("a"), "", 0);
            cancelled.data = Some(json!({}));
            store.receive("request_cancelled", cancelled);
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }

    #[test]
    fn completed_runs_do_not_accumulate_while_all_live_runs_remain_retained() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            for index in 0..34 {
                let sid = format!("live-{index}");
                store.receive("chat_stream", frame("chat_stream", Some(&sid), "live", 0));
            }
            for index in 0..200 {
                let sid = format!("done-{index}");
                let (view, _) = attach(store, &sid);
                store.receive(
                    "chat_complete",
                    frame("chat_complete", Some(&sid), "done", 0),
                );
                store.release_view(view);
            }
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 34);
            for index in 0..34 {
                let sid = format!("live-{index}");
                store.receive(
                    "chat_complete",
                    frame("chat_complete", Some(&sid), "live done", 0),
                );
            }
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }

    #[test]
    fn copilot_release_drops_custom_callbacks_and_late_frames_cannot_recreate_session() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let calls = ArcRwSignal::new(0);
            let captured = calls.clone();
            let view = store.register_view(
                vec!["chart_update".into()],
                Some(Callback::new(move |_| captured.update(|n| *n += 1))),
            );
            let run = store.attach(
                view,
                Some("copilot"),
                ChatRun::new(Some("chart_copilot".into())),
            );
            let mut event = frame("chart_update", Some("copilot"), "", 0);
            event.data = Some(json!({"context_type":"chart_copilot"}));
            store.receive("chart_update", event.clone());
            assert_eq!(calls.get_untracked(), 1);
            run.chat_state.start_sending("copilot");
            store.release_view(view);
            store.forget("copilot");
            store.receive("chart_update", event);
            let mut late = frame("chat_stream", Some("copilot"), "late", 0);
            late.data.as_mut().expect("fixture data")["context_type"] = json!("chart_copilot");
            store.receive("chat_stream", late);
            assert_eq!(calls.get_untracked(), 1);
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }

    #[test]
    fn delayed_frames_do_not_restart_or_retain_a_terminal_run() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            for terminal in ["complete", "error", "cancelled", "interrupted"] {
                let (view, run) = attach(store, terminal);
                store.receive(
                    "chat_stream",
                    frame("chat_stream", Some(terminal), "answer", 0),
                );
                store.receive(
                    "chat_complete",
                    frame("chat_complete", Some(terminal), "answer", 0),
                );
                run.messages
                    .update(|messages| messages[0].status = terminal.into());
                let mut thought = frame("agent_thinking", Some(terminal), "", 0);
                thought.data = Some(json!({"event": {
                    "event_id": "late", "event_type": "agent_thought",
                    "timestamp": "now", "title": "Late reasoning"
                }}));
                store.receive("agent_thinking", thought);
                store.receive(
                    "chat_stream",
                    frame("chat_stream", Some(terminal), "late", 6),
                );
                assert_eq!(run.chat_state.state().get_untracked(), ChatState::Idle);
                assert_eq!(run.messages.get_untracked()[0].content, "answer");
                assert!(!run.thinking.get_for_message("answer").is_active);
                store.release_view(view);
                assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
            }
        });
    }

    #[test]
    fn terminal_identity_cache_is_bounded_and_does_not_block_the_next_turn() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            for index in 0..MAX_TERMINAL_MESSAGES + 20 {
                let sid = format!("done-{index}");
                store.receive(
                    "chat_complete",
                    frame("chat_complete", Some(&sid), "done", 0),
                );
                store.receive("chat_stream", frame("chat_stream", Some(&sid), "late", 0));
                assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
            }
            assert_eq!(
                store
                    .inner
                    .with_value(|inner| inner.terminal_messages.len()),
                MAX_TERMINAL_MESSAGES
            );
            assert_eq!(
                store.inner.with_value(|inner| inner.terminal_order.len()),
                MAX_TERMINAL_MESSAGES
            );
            let sid = format!("done-{}", MAX_TERMINAL_MESSAGES + 19);
            let mut next_turn = frame("chat_stream", Some(&sid), "new turn", 0);
            next_turn.message_id = Some("next-answer".into());
            store.receive("chat_stream", next_turn);
            let (_, run) = attach(store, &sid);
            assert_eq!(run.messages.get_untracked()[0].content, "new turn");
            store.clear();
            assert!(
                store
                    .inner
                    .with_value(|inner| inner.terminal_messages.is_empty())
            );
            assert!(
                store
                    .inner
                    .with_value(|inner| inner.terminal_order.is_empty())
            );
        });
    }

    fn permission_view(request_id: &str, label: &str) -> permission_fixture::View {
        permission_fixture::view(request_id, label)
    }

    mod permission_fixture {
        use kyomi_types::local_agent::{
            PermissionOptionView, PermissionRequestView, PermissionToolCallView,
        };

        pub type View = PermissionRequestView;

        pub fn view(request_id: &str, title: &str) -> View {
            PermissionRequestView {
                request_id: request_id.to_string(),
                tool_call: PermissionToolCallView {
                    title: Some(title.to_string()),
                    kind: Some("edit".to_string()),
                    raw_input: None,
                    content: Vec::new(),
                },
                options: vec![PermissionOptionView {
                    option_id: "allow".to_string(),
                    name: "Allow once".to_string(),
                    kind: "allow_once".to_string(),
                }],
            }
        }
    }

    fn permission_frame(state: &str, request_id: &str) -> super::super::websocket_client::WebSocketMessage {
        let header = match state {
            "pending" => json!({
                "state": "pending",
                "request_id": request_id,
                "tool_call": {
                    "title": "Write notes",
                    "kind": "edit",
                    "raw_input": {"path": "/tmp/notes.md"},
                    "content": []
                },
                "options": [{
                    "option_id": "allow",
                    "name": "Allow once",
                    "kind": "allow_once"
                }]
            }),
            _ => json!({"state": "resolved", "request_id": request_id}),
        };
        serde_json::from_value(json!({
            "type": "local_agent_permission",
            "session_id": "perm-chat",
            "timestamp": "2026-12-20T00:00:00Z",
            "data": header,
        }))
        .expect("valid permission frame")
    }

    #[test]
    fn pending_permission_frame_creates_a_live_run_and_resolved_removes_the_card() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            store.receive(
                "local_agent_permission",
                permission_frame("pending", "req-1"),
            );
            // No stream or view yet: the pending request alone retains the run.
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 1);
            let (view, run) = attach(store, "perm-chat");
            let pending = run.permissions.pending().get_untracked();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].request_id, "req-1");
            assert_eq!(pending[0].tool_call.title.as_deref(), Some("Write notes"));
            assert_eq!(pending[0].options[0].option_id, "allow");

            // A duplicate pending event updates in place, not duplicates.
            store.receive(
                "local_agent_permission",
                permission_frame("pending", "req-1"),
            );
            assert_eq!(run.permissions.pending().get_untracked().len(), 1);

            store.receive(
                "local_agent_permission",
                permission_frame("resolved", "req-1"),
            );
            assert!(run.permissions.pending().get_untracked().is_empty());
            store.release_view(view);
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 0);
        });
    }

    #[test]
    fn pending_permission_with_a_message_id_creates_its_running_assistant_placeholder() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let mut frame = permission_frame("pending", "req-1");
            frame.message_id = Some("answer-1".into());
            store.receive("local_agent_permission", frame);
            let (view, _) = attach(store, "perm-chat");
            let run_messages = store.inner.with_value(|inner| {
                inner.runs.get("perm-chat").expect("run").messages.get_untracked()
            });
            assert_eq!(run_messages.len(), 1);
            assert_eq!(run_messages[0].message_id, "answer-1");
            assert_eq!(run_messages[0].message_type, "assistant");
            assert_eq!(run_messages[0].status, "in_progress");
            store.release_view(view);
        });
    }

    #[test]
    fn stale_resolved_for_previous_turn_does_not_remove_reused_request_id_card() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (view, run) = attach(store, "perm-chat");
            let mut old_pending = permission_frame("pending", "req-1");
            old_pending.message_id = Some("answer-old".into());
            store.receive("local_agent_permission", old_pending);
            let mut new_pending = permission_frame("pending", "req-1");
            new_pending.message_id = Some("answer-new".into());
            store.receive("local_agent_permission", new_pending);
            assert_eq!(run.permissions.pending().get_untracked().len(), 1);

            let mut stale_resolved = permission_frame("resolved", "req-1");
            stale_resolved.message_id = Some("answer-old".into());
            store.receive("local_agent_permission", stale_resolved);
            assert_eq!(
                run.permissions.pending().get_untracked().len(),
                1,
                "a resolved frame for the previous message must not remove the new turn's card"
            );

            let mut current_resolved = permission_frame("resolved", "req-1");
            current_resolved.message_id = Some("answer-new".into());
            store.receive("local_agent_permission", current_resolved);
            assert!(run.permissions.pending().get_untracked().is_empty());
            store.release_view(view);
        });
    }

    #[test]
    fn resolved_without_a_retained_run_does_not_create_one() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            store.receive(
                "local_agent_permission",
                permission_frame("resolved", "req-1"),
            );
            assert_eq!(store.inner.with_value(|inner| inner.runs.len()), 0);
        });
    }

    #[test]
    fn a_stale_list_response_cannot_apply_to_a_recreated_run() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (first_view, _) = attach(store, "perm-chat");
            let stale_epoch = store.permission_epoch("perm-chat").expect("epoch");
            store.release_view(first_view);
            let (second_view, run) = attach(store, "perm-chat");
            assert_ne!(
                store.permission_epoch("perm-chat").expect("new epoch"),
                stale_epoch,
                "a recreated run gets a fresh permission epoch"
            );
            assert!(
                !store.apply_listed_permissions(
                    "perm-chat",
                    stale_epoch,
                    vec![permission_view("req-old", "Old")],
                ),
                "a list from the previous run must not apply to the new one"
            );
            assert!(run.permissions.pending().get_untracked().is_empty());
            store.release_view(second_view);
        });
    }

    #[test]
    fn listed_permissions_never_overwrite_a_newer_permission_event() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (view, run) = attach(store, "perm-chat");
            let listed = vec![permission_view("req-1", "First")];
            let epoch = store.permission_epoch("perm-chat").expect("epoch");
            assert!(store.apply_listed_permissions("perm-chat", epoch, listed));
            assert_eq!(
                run.permissions.pending().get_untracked()[0].request_id,
                "req-1"
            );

            let stale_epoch = store.permission_epoch("perm-chat").expect("epoch");
            store.receive(
                "local_agent_permission",
                permission_frame("pending", "req-2"),
            );
            assert!(
                !store.apply_listed_permissions(
                    "perm-chat",
                    stale_epoch,
                    vec![permission_view("req-1", "Stale")],
                ),
                "a list response racing a permission event must not overwrite it"
            );
            let ids: Vec<String> = run
                .permissions
                .pending()
                .get_untracked()
                .into_iter()
                .map(|request| request.request_id)
                .collect();
            assert_eq!(ids, vec!["req-1".to_string(), "req-2".to_string()]);
            store.release_view(view);
        });
    }

    #[test]
    fn workspace_change_clears_retained_content() {
        Owner::new().with(|| {
            let store = ChatRunStore::new();
            let (_, run) = attach(store, "a");
            store.receive("chat_stream", frame("chat_stream", Some("a"), "private", 0));
            store.clear();
            assert!(run.messages.get_untracked().is_empty());
            assert_eq!(run.chat_state.state().get_untracked(), ChatState::Idle);
            assert!(store.inner.with_value(|inner| inner.runs.is_empty()));
        });
    }
}
