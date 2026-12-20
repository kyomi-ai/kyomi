// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1014 done-when 3 and 4: leaving, switching and remounting the chat page
//! never stops a local-agent turn, and Stop in one view cancels it for both
//! views.

use std::time::{Duration, Instant};

use leptos::prelude::*;
use kyomi_agent::local_agent::LocalAgentHost;

use crate::host_support::{
    HostFixture, KEY, PreparedRun, USER_ID, WAIT, WORKSPACE_ID, alive, assistant_message,
    group_is_empty, prepare_run, recorded_token, wait_run_state, wait_until,
};
use kyomi_core::MessageType;
use kyomi_ui::components::chat::chat_engine::{ChatEngine, ChatEngineConfig, SessionMode};
use kyomi_ui::components::chat::chat_run_store::ChatRunStore;
use kyomi_ui::components::chat::chat_state::ChatState;
use kyomi_ui::components::chat::websocket_client::WebSocketMessage;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

fn receive_raw(store: ChatRunStore, raw: &str) {
    let value: Value = serde_json::from_str(raw).expect("valid websocket frame");
    let event = value["type"]
        .as_str()
        .expect("frame type")
        .to_string();
    let message: WebSocketMessage =
        serde_json::from_value(value).expect("typed websocket frame");
    store.receive(&event, message);
}

struct Page {
    owner: Owner,
    engine: ChatEngine,
    session: RwSignal<Option<String>>,
}

impl Page {
    fn messages(&self) -> Vec<kyomi_ui::server_fns::chat::ChatMessageItem> {
        self.engine.messages().try_get_untracked().unwrap_or_default()
    }

    fn select_chat(&self, session_id: Option<String>) {
        self.session.set(session_id.clone());
        self.engine.select_session(session_id);
    }
}

fn mount_page(layout: &Owner, session_id: Option<String>) -> Page {
    let owner = layout.child();
    let session = owner.with(|| RwSignal::new(session_id));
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
    Page {
        owner,
        engine,
        session,
    }
}

/// Forward every available frame into the chat run store and return the raw
/// frames seen, so tests can also assert no cancellation frame arrived.
fn drain_frames(
    frames: &mut mpsc::Receiver<String>,
    store: ChatRunStore,
) -> Vec<WebSocketMessage> {
    let mut seen = Vec::new();
    while let Ok(raw) = frames.try_recv() {
        if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
            && message.message_type != MessageType::Heartbeat
        {
            seen.push(message);
        }
        receive_raw(store, &raw);
    }
    seen
}

async fn pump_until(
    frames: &mut mpsc::Receiver<String>,
    store: ChatRunStore,
    timeout: Duration,
    mut done: impl FnMut(&[WebSocketMessage]) -> bool,
) -> Vec<WebSocketMessage> {
    let deadline = Instant::now() + timeout;
    let mut seen = Vec::new();
    loop {
        seen.extend(drain_frames(frames, store));
        if done(&seen) {
            return seen;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for frames; seen {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assistant_content(messages: &[kyomi_ui::server_fns::chat::ChatMessageItem]) -> Option<(String, String)> {
    messages
        .iter()
        .rev()
        .find(|message| message.message_type == "assistant")
        .map(|message| (message.content.clone(), message.status.clone()))
}

async fn run_state(db: &kyomi_core::DbPool, run_id: &str) -> String {
    kyomi_core::db_fetch_scalar!(
        db,
        String,
        "SELECT state FROM conversation_runs WHERE run_id=$1",
        run_id
    )
    .expect("run state")
}

#[tokio::test]
async fn leaving_switching_and_remounting_the_chat_keep_the_turn_running_to_idle() {
    let _ = any_spawner::Executor::init_tokio();
    tokio::task::LocalSet::new().run_until(async {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {"op": "chunk", "text": "ready"},
            {"op": "delay", "ms": 1200},
            {"op": "chunk", "text": " and done"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();

    let other_session = Uuid::new_v4().to_string();
    kyomi_auth::chat_service::create_session_with_id(
        &fixture.db,
        USER_ID,
        WORKSPACE_ID,
        &other_session,
        Some("Another chat"),
        "chat",
        None,
    )
    .await
    .expect("other chat");

    let layout = Owner::new();
    let store = layout.with(|| {
        let store = ChatRunStore::new();
        provide_context(store);
        store
    });

    // The chat page is mounted on the chat that starts the turn.
    let session_id = Uuid::new_v4().to_string();
    let page = mount_page(&layout, Some(session_id.clone()));
    let prepared: PreparedRun =
        prepare_run(&fixture.db, &session_id, true, "hello", &agent_id).await;

    // Wait until the real test agent is mid-turn and has streamed its first chunk.
    pump_until(&mut fixture.frames, store, WAIT, |seen| {
        seen.iter().any(|frame| {
            frame.message_type == MessageType::ChatStream
                && frame.message_id.as_deref() == Some(prepared.assistant_message_id.as_str())
                && frame.data.as_ref().and_then(|d| d["content"].as_str()) == Some("ready")
        })
    })
    .await;
    wait_until("the chat page to show the running turn", || {
        matches!(assistant_content(&page.messages()), Some((content, status)) if content == "ready" && status == "in_progress")
    })
    .await;
    let pid = fixture.wait_startups(1).await[0];
    let token = recorded_token(&fixture.record_dir);
    let binding = || fixture.host.resolve_chat_binding(&token);
    assert!(alive(pid));
    assert_eq!(binding().as_deref(), Some(session_id.as_str()));
    assert_eq!(run_state(&fixture.db, &prepared.run_id).await, "running");

    // 1. Navigating away from the chat page unmounts the page view.
    page.owner.cleanup();
    assert!(alive(pid), "navigating away must not stop the agent process");
    assert_eq!(binding().as_deref(), Some(session_id.as_str()));
    assert_eq!(run_state(&fixture.db, &prepared.run_id).await, "running");

    // 2. Switching to another chat mounts that chat's view while the first
    //    chat's turn is still running in the retained run store.
    let other_page = mount_page(&layout, Some(other_session.clone()));
    other_page.select_chat(Some(other_session.clone()));
    assert!(alive(pid), "switching chats must not stop the agent process");
    assert_eq!(binding().as_deref(), Some(session_id.as_str()));
    assert_eq!(run_state(&fixture.db, &prepared.run_id).await, "running");

    // 3. Remounting the original chat page reattaches the retained run.
    other_page.owner.cleanup();
    let remounted = mount_page(&layout, Some(session_id.clone()));
    remounted.select_chat(Some(session_id.clone()));
    assert!(
        matches!(assistant_content(&remounted.messages()), Some((content, status)) if content == "ready" && status == "in_progress"),
        "remount must reattach the still-running turn: {:?}",
        remounted.messages()
    );
    assert!(alive(pid));

    // The turn runs to completion after all three page transitions.
    let seen = pump_until(&mut fixture.frames, store, WAIT, |seen| {
        seen.iter().any(|frame| frame.message_type == MessageType::ChatComplete)
    })
    .await;
    assert!(
        !seen.iter().any(|frame| frame.message_type == MessageType::RequestCancelled),
        "leaving, switching or remounting must not ask for a cancellation"
    );
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "completed"
    );
    wait_until("the remounted chat page to show the answer", || {
        matches!(assistant_content(&remounted.messages()), Some((content, status)) if content == "ready and done" && status == "complete")
    })
    .await;
    let message = assistant_message(
        &fixture.db,
        &prepared.session_id,
        &prepared.assistant_message_id,
    )
    .await;
    assert_eq!(message.content, "ready and done");
    assert_eq!(message.status, "complete");

    // The process stayed alive and Idle after the turn: the binding is still
    // valid and a second turn reuses the same process rather than spawning one.
    assert!(alive(pid));
    assert_eq!(binding().as_deref(), Some(session_id.as_str()));
    let second = prepare_run(&fixture.db, &session_id, false, "again", &agent_id).await;
    pump_until(&mut fixture.frames, store, WAIT, |seen| {
        seen.iter().any(|frame| {
            frame.message_type == MessageType::ChatComplete
                && frame.message_id.as_deref() == Some(second.assistant_message_id.as_str())
        })
    })
    .await;
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "completed"
    );
    assert_eq!(
        fixture.startups().len(),
        1,
        "the idle agent process was reused, not replaced"
    );
    assert!(alive(pid));

    remounted.owner.cleanup();
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    }).await;
}

async fn wait_ready_both(
    first: &mut mpsc::Receiver<String>,
    second: &mut mpsc::Receiver<String>,
    assistant_message_id: &str,
) -> (Vec<WebSocketMessage>, Vec<WebSocketMessage>) {
    let deadline = Instant::now() + WAIT;
    let (mut seen_first, mut seen_second) = (Vec::new(), Vec::new());
    loop {
        while let Ok(raw) = first.try_recv() {
            if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
                && message.message_type != MessageType::Heartbeat
            {
                seen_first.push(message);
            }
        }
        while let Ok(raw) = second.try_recv() {
            if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
                && message.message_type != MessageType::Heartbeat
            {
                seen_second.push(message);
            }
        }
        let first_ready = seen_first.iter().any(|frame| {
            frame.message_type == MessageType::ChatStream
                && frame.message_id.as_deref() == Some(assistant_message_id)
                && frame.data.as_ref().and_then(|d| d["content"].as_str()) == Some("ready")
        });
        let second_ready = seen_second.iter().any(|frame| {
            frame.message_type == MessageType::ChatStream
                && frame.message_id.as_deref() == Some(assistant_message_id)
                && frame.data.as_ref().and_then(|d| d["content"].as_str()) == Some("ready")
        });
        if first_ready && second_ready {
            return (seen_first, seen_second);
        }
        assert!(Instant::now() < deadline, "timed out waiting for ready on both views");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_cancelled_both(
    first: &mut mpsc::Receiver<String>,
    second: &mut mpsc::Receiver<String>,
    assistant_message_id: &str,
) -> (Vec<WebSocketMessage>, Vec<WebSocketMessage>) {
    let deadline = Instant::now() + WAIT;
    let (mut seen_first, mut seen_second) = (Vec::new(), Vec::new());
    loop {
        while let Ok(raw) = first.try_recv() {
            if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
                && message.message_type != MessageType::Heartbeat
            {
                seen_first.push(message);
            }
        }
        while let Ok(raw) = second.try_recv() {
            if let Ok(message) = serde_json::from_str::<WebSocketMessage>(&raw)
                && message.message_type != MessageType::Heartbeat
            {
                seen_second.push(message);
            }
        }
        let has_cancel = |seen: &[WebSocketMessage]| {
            seen.iter().any(|frame| {
                frame.message_type == MessageType::RequestCancelled
                    && frame.message_id.as_deref() == Some(assistant_message_id)
                    && frame
                        .data
                        .as_ref()
                        .and_then(|data| data["context_type"].as_str())
                        == Some("chat")
            })
        };
        if has_cancel(&seen_first) && has_cancel(&seen_second) {
            return (seen_first, seen_second);
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for cancellation on both views"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn stop_in_one_view_cancels_the_turn_and_both_views_receive_it() {
    let _ = any_spawner::Executor::init_tokio();
    tokio::task::LocalSet::new().run_until(async {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "wait_cancel"}]),
        &[],
    );
    // The second view is a second connection of the same user to the same chat.
    let (_second_conn, mut second_frames) = fixture
        .ws_manager
        .connect(USER_ID)
        .expect("second websocket view");
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "hello", &agent_id).await;

    wait_ready_both(
        &mut fixture.frames,
        &mut second_frames,
        &prepared.assistant_message_id,
    )
    .await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    // Stop from view one: the same durable cancel the WS cancel_request handler runs.
    let store = kyomi_auth::conversation_events::ConversationStore::new(
        &fixture.db,
        &KEY,
        USER_ID,
        WORKSPACE_ID,
    );
    let snapshot = store
        .cancel(
            &agent_runtime::ConversationId(prepared.session_id.clone()),
            &agent_runtime::RunId(prepared.run_id.clone()),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("cancel accepted");
    assert!(snapshot.cancellation_requested);

    let (first_seen, second_seen) = wait_cancelled_both(
        &mut fixture.frames,
        &mut second_frames,
        &prepared.assistant_message_id,
    )
    .await;
    for seen in [&first_seen, &second_seen] {
        assert!(
            seen.iter().any(|frame| frame.message_type == MessageType::RequestCancelled),
            "each view receives request_cancelled: {seen:?}"
        );
    }

    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    let message = assistant_message(
        &fixture.db,
        &prepared.session_id,
        &prepared.assistant_message_id,
    )
    .await;
    assert_eq!(message.status, "cancelled");
    assert!(message.metadata.get("local_agent_error").is_none());
    wait_until("the stopped agent to be gone", || !alive(pid)).await;
    wait_until("the stopped agent's process group to be gone", || group_is_empty(pid)).await;

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    }).await;
}

/// A pure component-level check that two mounted chat page views of the same
/// session both show a cancelled message when one view stops the turn.
#[tokio::test]
async fn chat_page_views_show_a_cancelled_turn_from_the_shared_run_store() {
    let _ = any_spawner::Executor::init_tokio();
    tokio::task::LocalSet::new().run_until(async {
    Owner::new().with(|| {
        let store = ChatRunStore::new();
        provide_context(store);
        let layout = Owner::current().expect("owner");
        let first = mount_page(&layout, Some("chat-a".into()));
        let second = mount_page(&layout, Some("chat-a".into()));
        assert_eq!(
            first.engine.chat_state().state().get_untracked(),
            ChatState::Idle
        );

        let frame = |event: &str, data: Value| {
            serde_json::from_value::<WebSocketMessage>(json!({
                "type": event,
                "session_id": "chat-a",
                "message_id": "answer",
                "data": data,
            }))
            .expect("frame")
        };
        store.receive(
            "chat_stream",
            frame(
                "chat_stream",
                json!({"content": "ready", "content_offset": 0, "context_type": "chat"}),
            ),
        );
        for page in [&first, &second] {
            assert_eq!(assistant_content(&page.messages()), Some(("ready".into(), "in_progress".into())));
        }
        store.receive(
            "request_cancelled",
            frame("request_cancelled", json!({"context_type": "chat"})),
        );
        for page in [&first, &second] {
            assert_eq!(
                assistant_content(&page.messages()),
                Some(("_Request cancelled by user._".into(), "cancelled".into())),
                "both views show the shared run as cancelled"
            );
        }
        first.owner.cleanup();
        second.owner.cleanup();
    });
    }).await;
}
