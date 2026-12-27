// SPDX-License-Identifier: AGPL-3.0-or-later

//! KYO-1011: local-agent permission requests against the real test agent
//! (design §6.4, §4.7, §11).

use std::time::Duration;

use leptos::prelude::*;
use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_core::MessageType;
use kyomi_types::local_agent::{
    LocalAgentPermissionEvent, PermissionContent, PermissionRequestView,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::host_support::{
    HostFixture, KEY, PreparedRun, USER_ID, WAIT, WORKSPACE_ID, alive, assistant_message,
    group_is_empty, local_turn, prepare_run, run_state, wait_frames, wait_run_state,
    wait_until,
};
use kyomi_ui::components::chat::chat_engine::{ChatEngine, ChatEngineConfig, SessionMode};
use kyomi_ui::components::chat::chat_run_store::ChatRunStore;
use kyomi_ui::components::chat::websocket_client::WebSocketMessage;
use kyomi_ui::components::chat::ThinkingState;
use kyomi_ui::pages::chat::ChatMessage;
use kyomi_ui::server_fns::chat::{ChatMessageItem, SessionDetail};

fn parse_permission_event(frame: &WebSocketMessage) -> Option<LocalAgentPermissionEvent> {
    if frame.message_type != MessageType::LocalAgentPermission {
        return None;
    }
    serde_json::from_value(frame.data.clone()?).ok()
}

fn pending_request(frames: &[WebSocketMessage]) -> Option<PermissionRequestView> {
    frames.iter().find_map(|frame| match parse_permission_event(frame)? {
        LocalAgentPermissionEvent::Pending {
            request_id,
            tool_call,
            options,
        } => Some(PermissionRequestView {
            request_id,
            tool_call,
            options,
        }),
        LocalAgentPermissionEvent::Resolved { .. } => None,
    })
}

fn has_resolved(frames: &[WebSocketMessage], request_id: &str) -> bool {
    frames.iter().any(|frame| {
        matches!(
            parse_permission_event(frame),
            Some(LocalAgentPermissionEvent::Resolved { request_id: id }) if id == request_id
        )
    })
}

fn has_request_cancelled(frames: &[WebSocketMessage], message_id: &str) -> bool {
    frames.iter().any(|frame| {
        frame.message_type == MessageType::RequestCancelled
            && frame.message_id.as_deref() == Some(message_id)
    })
}

fn recorded_permission_answers(record_dir: &std::path::Path) -> Vec<Value> {
    std::fs::read_to_string(record_dir.join("permissions.log"))
        .map(|text| {
            text.lines()
                .map(|line| serde_json::from_str::<Value>(line).expect("permission log line JSON"))
                .collect()
        })
        .unwrap_or_default()
}

async fn next_frame(frames: &mut mpsc::Receiver<String>) -> WebSocketMessage {
    loop {
        let raw = tokio::time::timeout(WAIT, frames.recv())
            .await
            .expect("timed out waiting for a WebSocket frame")
            .expect("WebSocket frame channel closed");
        let message: WebSocketMessage = serde_json::from_str(&raw).expect("typed frame");
        if message.message_type != MessageType::Heartbeat {
            return message;
        }
    }
}

async fn wait_pending_frame(frames: &mut mpsc::Receiver<String>) -> PermissionRequestView {
    loop {
        let frame = next_frame(frames).await;
        if let Some(LocalAgentPermissionEvent::Pending {
            request_id,
            tool_call,
            options,
        }) = parse_permission_event(&frame)
        {
            return PermissionRequestView {
                request_id,
                tool_call,
                options,
            };
        }
    }
}

async fn wait_resolved_frame(frames: &mut mpsc::Receiver<String>, request_id: &str) {
    loop {
        let frame = next_frame(frames).await;
        if matches!(
            parse_permission_event(&frame),
            Some(LocalAgentPermissionEvent::Resolved { request_id: id }) if id == request_id
        ) {
            return;
        }
    }
}

fn in_progress_assistant(message_id: &str) -> ChatMessageItem {
    ChatMessageItem {
        message_id: message_id.to_string(),
        message_type: "assistant".to_string(),
        content: String::new(),
        timestamp: "2026-12-20T00:00:00Z".to_string(),
        pinned: false,
        status: "in_progress".to_string(),
        sent_by: None,
        thinking_events: Vec::new(),
        token_usage: None,
        local_agent_error: None,
    }
}

fn render_chat_message(message: ChatMessageItem, permissions: Vec<PermissionRequestView>) -> String {
    Owner::new().with(|| {
        view! {
            <ChatMessage
                message=message.clone()
                live_message=Signal::stored(message)
                thinking_state=Signal::stored(ThinkingState::default())
                is_streaming=Signal::stored(false)
                active_message_id=Signal::stored(None::<String>)
                current_session_id=Signal::stored(Some("chat".to_string()))
                session_metadata=Signal::stored(SessionDetail::default())
                current_user_id="user-a".to_string()
                on_toggle_pin=Callback::new(|_: String| {})
                on_open_dashboard_modal=Callback::new(|_: String| {})
                on_show_chart_info=Callback::new(|_: String| {})
                on_message_update=Callback::new(|_: (String, String)| {})
                times_as_of=Signal::stored((1, false))
                is_pinned=Signal::stored(false)
                local_agents_available=Signal::stored(true)
                permission_requests=Signal::stored(permissions)
            />
        }
        .to_html()
    })
}

struct RunView {
    owner: Owner,
    engine: ChatEngine,
}

fn mount_view(layout: &Owner, session_id: &str) -> RunView {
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
    RunView { owner, engine }
}

#[tokio::test]
async fn every_permission_option_kind_reaches_the_agent_as_the_selected_option_id() {
    let mut fixture = HostFixture::new().await;
    let options = json!([
        ["allow-once", "Allow once", "allow_once"],
        ["allow-always", "Allow always", "allow_always"],
        ["reject-once", "Reject once", "reject_once"],
        ["reject-always", "Reject always", "reject_always"]
    ]);
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {
                "op": "permission",
                "tool": "write-first",
                "title": "Write first",
                "kind": "edit",
                "raw_input": {"path": "/tmp/first.txt"},
                "content": [
                    {"type": "diff", "path": "/tmp/first.txt", "oldText": "old\n", "newText": "new\n"},
                    {"type": "content", "content": {"type": "text", "text": "Will write the file"}}
                ],
                "options": options
            },
            {"op": "permission", "tool": "write-second", "title": "Write second", "options": options},
            {"op": "permission", "tool": "write-third", "title": "Write third", "options": options},
            {"op": "permission", "tool": "write-fourth", "title": "Write fourth", "options": options}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared: PreparedRun =
        prepare_run(&fixture.db, &session_id, true, "change the files", &agent_id).await;

    let selected = [
        ("allow-once", "Allowed once"),
        ("reject-once", "Rejected"),
        ("allow-always", "Allowed always"),
        ("reject-always", "Rejected always"),
    ];
    let mut request_ids = Vec::new();
    for (index, (option_id, _label)) in selected.iter().enumerate() {
        let request = wait_pending_frame(&mut fixture.frames).await;
        request_ids.push(request.request_id.clone());
        if index == 0 {
            assert_eq!(request.tool_call.title.as_deref(), Some("Write first"));
            assert_eq!(request.tool_call.kind.as_deref(), Some("edit"));
            assert_eq!(
                request.tool_call.raw_input,
                Some(json!({"path": "/tmp/first.txt"}))
            );
            assert_eq!(
                request.tool_call.content,
                vec![
                    PermissionContent::Diff {
                        path: "/tmp/first.txt".into(),
                        old_text: Some("old\n".into()),
                        new_text: "new\n".into(),
                    },
                    PermissionContent::Text {
                        text: "Will write the file".into(),
                    },
                ]
            );
        }
        assert_eq!(
            request
                .options
                .iter()
                .map(|option| (option.option_id.as_str(), option.name.as_str(), option.kind.as_str()))
                .collect::<Vec<_>>(),
            vec![
                ("allow-once", "Allow once", "allow_once"),
                ("allow-always", "Allow always", "allow_always"),
                ("reject-once", "Reject once", "reject_once"),
                ("reject-always", "Reject always", "reject_always"),
            ],
            "options come from the agent's request"
        );

        let pending = fixture.host.pending_permissions(&prepared.session_id);
        assert_eq!(pending, vec![request.clone()]);

        if index == 0 {
            // Kyomi never invents an option: an id the agent did not offer is refused.
            let refused = fixture
                .host
                .answer_permission(&prepared.session_id, &request.request_id, "invented")
                .await;
            assert!(refused.is_err(), "an unoffered option id must be refused");
            assert_eq!(
                fixture.host.pending_permissions(&prepared.session_id),
                vec![request.clone()],
                "a refused answer leaves the request pending"
            );
        }

        fixture
            .host
            .answer_permission(&prepared.session_id, &request.request_id, option_id)
            .await
            .expect("answer accepted");
        wait_resolved_frame(&mut fixture.frames, &request.request_id).await;
        assert!(
            !fixture
                .host
                .pending_permissions(&prepared.session_id)
                .iter()
                .any(|pending| pending.request_id == request.request_id),
            "the answered request is no longer pending"
        );
    }

    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "completed"
    );
    let message = assistant_message(
        &fixture.db,
        &prepared.session_id,
        &prepared.assistant_message_id,
    )
    .await;
    assert_eq!(
        message.content,
        "permission:selected:allow-oncepermission:selected:reject-once\
         permission:selected:allow-alwayspermission:selected:reject-always"
    );
    let log = recorded_permission_answers(&fixture.record_dir);
    assert_eq!(
        log,
        vec![
            json!({"tool": "write-first", "outcome": "selected", "option_id": "allow-once"}),
            json!({"tool": "write-second", "outcome": "selected", "option_id": "reject-once"}),
            json!({"tool": "write-third", "outcome": "selected", "option_id": "allow-always"}),
            json!({"tool": "write-fourth", "outcome": "selected", "option_id": "reject-always"}),
        ]
    );

    let events = message.metadata["thinking_events"]
        .as_array()
        .expect("thinking events");
    for (index, ((_, label), request_id)) in selected.iter().zip(&request_ids).enumerate() {
        let title = format!("Asked: Write {}", ["first", "second", "third", "fourth"][index]);
        let event = events
            .iter()
            .find(|event| event["event_id"] == format!("acp-permission-{request_id}"))
            .unwrap_or_else(|| panic!("timeline event for request {request_id}: {events:?}"));
        assert_eq!(event["title"], title);
        assert_eq!(event["description"], *label);
        assert_eq!(event["data"]["status"], "resolved");
        assert_eq!(event["data"]["outcome"], *label);
    }

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn stop_with_a_pending_permission_cancels_it_and_resolves_the_card() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {
                "op": "permission",
                "tool": "write-file",
                "title": "Write file",
                "options": [["allow", "Allow once", "allow_once"]]
            },
            {"op": "wait_cancel"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let request = wait_pending_frame(&mut fixture.frames).await;
    assert_eq!(fixture.host.pending_permissions(&session_id), vec![request.clone()]);
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let conversation = kyomi_auth::conversation_events::ConversationStore::new(
        &fixture.db,
        &KEY,
        USER_ID,
        WORKSPACE_ID,
    );
    let snapshot = conversation
        .cancel(
            &agent_runtime::ConversationId(session_id.clone()),
            &agent_runtime::RunId(prepared.run_id.clone()),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("cancel accepted");
    assert!(snapshot.cancellation_requested);

    let seen = wait_frames(&mut fixture.frames, WAIT, |seen| {
        has_request_cancelled(seen, &prepared.assistant_message_id)
            && has_resolved(seen, &request.request_id)
    })
    .await;
    assert!(has_resolved(&seen, &request.request_id), "{seen:?}");
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    wait_until("the stopped agent to be gone", || !alive(pid)).await;
    wait_until("the stopped agent's process group to be gone", || group_is_empty(pid)).await;
    assert!(fixture.host.pending_permissions(&session_id).is_empty());
    assert_eq!(
        recorded_permission_answers(&fixture.record_dir),
        vec![json!({"tool": "write-file", "outcome": "cancelled"})]
    );

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn stopping_a_turn_with_a_pending_permission_records_the_cancelled_timeline_outcome() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {
                "op": "permission",
                "tool": "write-file",
                "title": "Write file",
                "options": [["allow", "Allow once", "allow_once"]],
                "cancel_first": true
            }
        ]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = local_turn(&fixture, &agent_id, &prepared, "go");
    let host = fixture.host.clone();
    let turn = tokio::spawn(async move { host.run_turn(turn).await });
    let request = wait_pending_frame(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let identity = fixture.identity(&session_id).await;
    let hold = fixture
        .host
        .release(&session_id, &identity)
        .await
        .expect("release stops the turn");
    let failure = tokio::time::timeout(WAIT, turn)
        .await
        .expect("turn finishes")
        .expect("turn task")
        .expect_err("stopped by Kyomi");
    assert_eq!(failure.kind, kyomi_types::local_agent::LocalAgentErrorKind::StoppedByKyomi);
    let event = failure
        .thinking_events
        .iter()
        .find(|event| event["event_id"] == format!("acp-permission-{}", request.request_id))
        .unwrap_or_else(|| panic!("permission timeline event: {:?}", failure.thinking_events));
    assert_eq!(event["title"], "Asked: Write file");
    assert_eq!(event["description"], "Cancelled");
    wait_until("the released agent to be gone", || !alive(pid)).await;
    drop(hold);
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn resolved_frame_precedes_the_next_generations_pending_frame() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {
                "op": "permission",
                "tool": "write-file",
                "title": "Write file",
                "options": [["allow", "Allow once", "allow_once"]]
            },
            {"op": "wait_cancel"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let first = prepare_run(&fixture.db, &session_id, true, "first", &agent_id).await;
    let first_request = wait_pending_frame(&mut fixture.frames).await;
    let conversation = kyomi_auth::conversation_events::ConversationStore::new(
        &fixture.db,
        &KEY,
        USER_ID,
        WORKSPACE_ID,
    );
    conversation
        .cancel(
            &agent_runtime::ConversationId(session_id.clone()),
            &agent_runtime::RunId(first.run_id.clone()),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("cancel first turn");
    let second = prepare_run(&fixture.db, &session_id, false, "second", &agent_id).await;

    let mut saw_first_resolved = false;
    let mut saw_second_pending = false;
    for _ in 0..200 {
        let frame = next_frame(&mut fixture.frames).await;
        if matches!(
            parse_permission_event(&frame),
            Some(LocalAgentPermissionEvent::Resolved { request_id }) if request_id == first_request.request_id
        ) {
            saw_first_resolved = true;
        }
        if let Some(LocalAgentPermissionEvent::Pending { request_id, .. }) =
            parse_permission_event(&frame)
            && frame.message_id.as_deref() == Some(second.assistant_message_id.as_str())
        {
            assert!(
                saw_first_resolved,
                "the stopped generation's resolved frame must arrive before the next generation's pending request {request_id}"
            );
            saw_second_pending = true;
            break;
        }
    }
    assert!(saw_first_resolved, "first generation resolved frame seen");
    assert!(saw_second_pending, "second generation pending frame seen");

    conversation
        .cancel(
            &agent_runtime::ConversationId(session_id.clone()),
            &agent_runtime::RunId(second.run_id.clone()),
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .expect("cancel second turn");
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "cancelled"
    );
    assert_eq!(
        wait_run_state(&fixture.db, &first.run_id, WAIT).await,
        "cancelled"
    );
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn deleting_a_chat_with_a_pending_permission_cancels_it_and_stops_the_agent() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {
                "op": "permission",
                "tool": "write-file",
                "title": "Write file",
                "options": [["allow", "Allow once", "allow_once"]]
            },
            {"op": "wait_cancel"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let request = wait_pending_frame(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let identity = fixture.identity(&session_id).await;

    // The delete path: release (cancel turn + stop agent) before deleting the row.
    let hold = fixture
        .host
        .release(&session_id, &identity)
        .await
        .expect("release");
    wait_resolved_frame(&mut fixture.frames, &request.request_id).await;
    assert!(fixture.host.pending_permissions(&session_id).is_empty());
    assert_eq!(
        recorded_permission_answers(&fixture.record_dir),
        vec![json!({"tool": "write-file", "outcome": "cancelled"})]
    );
    wait_until("the deleted chat's agent to be gone", || !alive(pid)).await;
    wait_until("the deleted chat's process group to be gone", || group_is_empty(pid)).await;
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );

    let outcome = kyomi_auth::chat_service::delete_session_if_identity(
        &fixture.db,
        USER_ID,
        &session_id,
        Some(WORKSPACE_ID),
        &identity,
    )
    .await
    .expect("delete session");
    assert!(matches!(
        outcome,
        kyomi_auth::chat_service::SessionDeleteOutcome::Deleted
    ));
    fixture.host.commit_release(hold).await.expect("commit release");
    assert!(
        fixture
            .host
            .pending_permissions(&session_id)
            .is_empty()
    );

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_crash_with_a_pending_permission_resolves_the_card() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{
            "op": "permission",
            "tool": "write-file",
            "title": "Write file",
            "options": [["allow", "Allow once", "allow_once"]],
            "crash_after_ms": 300,
            "crash_code": 7,
            "crash_stderr": "agent crashed while waiting for permission"
        }]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let request = wait_pending_frame(&mut fixture.frames).await;
    assert_eq!(fixture.host.pending_permissions(&session_id), vec![request.clone()]);
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    wait_resolved_frame(&mut fixture.frames, &request.request_id).await;
    assert!(fixture.host.pending_permissions(&session_id).is_empty());
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "failed"
    );
    let message = assistant_message(
        &fixture.db,
        &prepared.session_id,
        &prepared.assistant_message_id,
    )
    .await;
    assert_eq!(message.metadata["local_agent_error"]["kind"], "crashed");
    assert!(
        message.content.contains("Test Agent stopped unexpectedly"),
        "{}",
        message.content
    );
    let events = message.metadata["thinking_events"]
        .as_array()
        .expect("thinking events");
    let event = events
        .iter()
        .find(|event| event["event_id"] == format!("acp-permission-{}", request.request_id))
        .unwrap_or_else(|| panic!("permission timeline event: {events:?}"));
    assert_eq!(event["title"], "Asked: Write file");
    assert_eq!(event["description"], "Cancelled");
    wait_until("the crashed agent to be gone", || !alive(pid)).await;
    wait_until("the crashed agent's process group to be gone", || group_is_empty(pid)).await;
    assert!(recorded_permission_answers(&fixture.record_dir).is_empty());

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_permission_pending_when_the_agent_ends_the_turn_is_cancelled_and_resolved() {
    for (label, terminator, expected_content) in [
        (
            "prompt_error",
            json!({"op": "prompt_error", "message": "agent failed"}),
            "Test Agent reported an error: agent failed",
        ),
        (
            "agent_cancelled",
            json!({"op": "stop", "reason": "cancelled"}),
            "The agent stopped the turn.",
        ),
    ] {
        let mut fixture = HostFixture::new().await;
        let agent_id = fixture.add_agent(
            "Test Agent",
            json!([
                {
                    "op": "send_permission",
                    "tool": "write-file",
                    "title": "Write file",
                    "options": [["allow", "Allow once", "allow_once"]]
                },
                {"op": "delay", "ms": 250},
                terminator
            ]),
            &[],
        );
        let worker = fixture.start_worker();
        let session_id = Uuid::new_v4().to_string();
        let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
        let seen = wait_frames(&mut fixture.frames, WAIT, |seen| {
            let Some(pending) = pending_request(seen) else {
                return false;
            };
            has_resolved(seen, &pending.request_id)
        })
        .await;
        let pending = pending_request(&seen).expect("pending permission frame");
        assert!(
            has_resolved(&seen, &pending.request_id),
            "{label}: resolved frame after pending request: {seen:?}"
        );
        assert_eq!(
            wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
            "failed",
            "{label}"
        );
        assert!(
            fixture.host.pending_permissions(&session_id).is_empty(),
            "{label}: no pending request remains after the turn ends"
        );
        let message = assistant_message(
            &fixture.db,
            &prepared.session_id,
            &prepared.assistant_message_id,
        )
        .await;
        assert_eq!(message.content, expected_content, "{label}");
        assert_eq!(message.metadata["local_agent_error"]["kind"], "agent_error", "{label}");
        let events = message.metadata["thinking_events"]
            .as_array()
            .expect("thinking events");
        let event = events
            .iter()
            .find(|event| event["event_id"] == format!("acp-permission-{}", pending.request_id))
            .unwrap_or_else(|| panic!("{label}: permission timeline event: {events:?}"));
        assert_eq!(event["description"], "Cancelled", "{label}");

        worker.stop().await;
        fixture.host.shutdown(Duration::from_secs(5)).await;
    }
}

#[tokio::test]
async fn a_permission_raised_while_away_keeps_waiting_and_is_listed_on_return_and_reload() {
    let _ = any_spawner::Executor::init_tokio();
    tokio::task::LocalSet::new().run_until(async {
        let mut fixture = HostFixture::new().await;
        let agent_id = fixture.add_agent(
            "Test Agent",
            json!([
                {
                    "op": "permission",
                    "tool": "write-file",
                    "title": "Write file",
                    "kind": "edit",
                    "raw_input": {"path": "/tmp/notes.md"},
                    "options": [
                        ["allow", "Allow once", "allow_once"],
                        ["reject", "Reject once", "reject_once"]
                    ]
                },
                {"op": "chunk", "text": "answered and done"}
            ]),
            &[],
        );
        let worker = fixture.start_worker();
        let session_id = Uuid::new_v4().to_string();
        let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

        // A mounted chat page receives the pending request.
        let layout = Owner::new();
        let store = layout.with(|| {
            let store = ChatRunStore::new();
            provide_context(store);
            store
        });
        let page = mount_view(&layout, &session_id);

        let raw_pending = wait_frames(&mut fixture.frames, WAIT, |seen| {
            pending_request(seen).is_some()
        })
        .await;
        let request = pending_request(&raw_pending).expect("pending request");
        let pid = fixture.wait_startups(1).await[0];
        assert!(alive(pid));

        // Feed the pending frame into the retained run (the page is mounted).
        // Reconstruct the raw frame from the typed message for the store path.
        let pending_frame = raw_pending
            .iter()
            .find(|frame| frame.message_type == MessageType::LocalAgentPermission)
            .expect("permission frame");
        store.receive("local_agent_permission", pending_frame.clone());
        assert_eq!(page.engine.permissions().get_untracked(), vec![request.clone()]);
        let messages = page.engine.messages().get_untracked();
        assert!(
            messages.iter().any(|message| {
                message.message_id == prepared.assistant_message_id
                    && message.status == "in_progress"
            }),
            "the pending card has a running assistant message to sit under: {messages:?}"
        );

        // Leaving the chat page stops nothing (design §4.7): the turn stays
        // waiting and the request stays pending.
        page.owner.cleanup();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(alive(pid), "leaving must not stop the agent");
        assert_eq!(run_state(&fixture.db, &prepared.run_id).await, "running");
        assert_eq!(fixture.host.pending_permissions(&session_id), vec![request.clone()]);

        // Coming back: list_local_agent_permissions returns it (the server
        // function is an ownership-checked wrapper around pending_permissions,
        // covered by contract_local_agent_controls). A fresh page after reload
        // has no retained run state; it loads the in-progress assistant row
        // from the database and lists the pending request on mount.
        let listed = fixture.host.pending_permissions(&session_id);
        assert_eq!(listed, vec![request.clone()]);
        let stored_status = kyomi_core::db_fetch_scalar!(
            &fixture.db,
            String,
            "SELECT status FROM chat_messages WHERE message_id=$1",
            &prepared.assistant_message_id
        )
        .expect("stored assistant status");
        assert_eq!(stored_status, "in_progress");

        let reload_layout = Owner::new();
        let reload_store = reload_layout.with(|| {
            let store = ChatRunStore::new();
            provide_context(store);
            store
        });
        let reloaded = mount_view(&reload_layout, &session_id);
        reloaded
            .engine
            .set_messages(vec![in_progress_assistant(&prepared.assistant_message_id)]);
        assert!(reloaded.engine.permissions().get_untracked().is_empty());
        let epoch = reloaded
            .engine
            .permission_epoch(&session_id)
            .expect("permission epoch for selected session");
        assert!(reloaded
            .engine
            .apply_listed_permissions(&session_id, epoch, listed));
        assert_eq!(reloaded.engine.permissions().get_untracked(), vec![request.clone()]);
        let reloaded_html = render_chat_message(
            in_progress_assistant(&prepared.assistant_message_id),
            reloaded.engine.permissions().get_untracked(),
        );
        assert!(
            reloaded_html.contains("Write file")
                && reloaded_html.contains("Allow once"),
            "the reloaded in-progress assistant message renders the listed card: {reloaded_html}"
        );

        // Answering on return completes the turn; the resolved frame removes the card.
        fixture
            .host
            .answer_permission(&session_id, &request.request_id, "allow")
            .await
            .expect("answer accepted");
        let resolved = wait_frames(&mut fixture.frames, WAIT, |seen| {
            has_resolved(seen, &request.request_id)
                && seen
                    .iter()
                    .any(|frame| frame.message_type == MessageType::ChatComplete)
        })
        .await;
        let resolved_frame = resolved
            .iter()
            .find(|frame| {
                matches!(
                    parse_permission_event(frame),
                    Some(LocalAgentPermissionEvent::Resolved { .. })
                )
            })
            .expect("resolved frame");
        reload_store.receive("local_agent_permission", resolved_frame.clone());
        assert!(reloaded.engine.permissions().get_untracked().is_empty());
        let resolved_html = render_chat_message(
            in_progress_assistant(&prepared.assistant_message_id),
            reloaded.engine.permissions().get_untracked(),
        );
        assert!(
            !resolved_html.contains("Write file") && !resolved_html.contains("Allow once"),
            "the resolved event removes the card: {resolved_html}"
        );

        assert_eq!(
            wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
            "completed"
        );
        let message = assistant_message(
            &fixture.db,
            &prepared.session_id,
            &prepared.assistant_message_id,
        )
        .await;
        assert_eq!(message.content, "permission:selected:allowanswered and done");
        assert!(fixture.host.pending_permissions(&session_id).is_empty());
        assert_eq!(
            recorded_permission_answers(&fixture.record_dir),
            vec![json!({"tool": "write-file", "outcome": "selected", "option_id": "allow"})]
        );

        reloaded.owner.cleanup();
        worker.stop().await;
        fixture.host.shutdown(Duration::from_secs(5)).await;
    })
    .await;
}
