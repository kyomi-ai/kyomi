// SPDX-License-Identifier: AGPL-3.0-or-later

//! The agent's thinking (KYO-1053): what Kyomi asks an agent for when it creates
//! a session, and when a long thought can be read in full. The built-in agents
//! are the test agent behind a script of the preset's command name.

use std::time::Duration;

use crate::host_support::{
    HostFixture, KEY, USER_ID, WAIT, WORKSPACE_ID, assistant_message, drain_frames, prepare_run,
    preset_fixture, recorded, wait_frames, wait_run_state,
};
use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_auth::chat_service::get_thinking_event_detail;
use kyomi_core::{MessageType, WebSocketMessage};
use serde_json::{Value, json};
use uuid::Uuid;

/// Runs one turn with `agent_id` for a user whose login shell exports
/// `user_vars`.
async fn session_start(agent_id: Option<&str>, user_vars: &[(&str, &str)]) -> Started {
    let temp = tempfile::tempdir().expect("tempdir");
    let env_dump = temp.path().join("env_dump");
    let (fixture, records) = preset_fixture(
        temp.path(),
        &["claude-agent-acp", "opencode"],
        &format!("export ACP_TEST_ENV_DUMP='{}'", env_dump.display()),
        user_vars,
    )
    .await;
    let agent_id = match agent_id {
        Some(id) => id.to_string(),
        None => fixture.add_agent("Custom", json!([]), &[]),
    };
    let record_dir = if agent_id.starts_with("c-") {
        &fixture.record_dir
    } else {
        &records
    };

    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "completed");
    let request = recorded(record_dir, "session_new.json").expect("session/new record");

    let env = std::fs::read_to_string(&env_dump).unwrap_or_default();
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    Started {
        meta: request.get("_meta").cloned().unwrap_or(Value::Null),
        env,
    }
}

/// What the agent was started with and asked for.
struct Started {
    /// The `_meta` of its `session/new`.
    meta: Value,
    /// Its environment; written only by the built-in agents' script.
    env: String,
}

fn summary_request() -> Value {
    json!({"claudeCode": {"options": {"extraArgs": {"thinking-display": "summarized"}}}})
}

#[tokio::test]
async fn claude_code_is_asked_for_a_summary_of_its_thinking() {
    assert_eq!(session_start(Some("claude-code"), &[]).await.meta, summary_request());
}

#[tokio::test]
async fn a_users_thinking_budget_reaches_claude_code_and_the_summary_is_still_asked_for() {
    for value in ["0", "8000"] {
        let started = session_start(Some("claude-code"), &[("MAX_THINKING_TOKENS", value)]).await;
        assert_eq!(started.meta, summary_request(), "MAX_THINKING_TOKENS={value}");
        let line = format!("MAX_THINKING_TOKENS={value}");
        assert!(started.env.lines().any(|l| l == line), "{}", started.env);
    }
}

#[tokio::test]
async fn a_users_own_thinking_display_is_left_to_claude_code() {
    for value in ["omitted", "summarized"] {
        let vars = [("CLAUDE_CODE_THINKING_DISPLAY", value)];
        let started = session_start(Some("claude-code"), &vars).await;
        assert_eq!(started.meta, Value::Null, "CLAUDE_CODE_THINKING_DISPLAY={value}");
        let line = format!("CLAUDE_CODE_THINKING_DISPLAY={value}");
        assert!(started.env.lines().any(|l| l == line), "{}", started.env);
    }
}

#[tokio::test]
async fn other_agents_are_asked_for_nothing() {
    assert_eq!(session_start(Some("opencode"), &[]).await.meta, Value::Null);
    assert_eq!(session_start(None, &[]).await.meta, Value::Null);
}

/// The full text the panel's "more" fetches, or `None` if none is stored.
async fn full_text(fixture: &HostFixture, message_id: &str, event_id: &str) -> Option<String> {
    get_thinking_event_detail(&fixture.db, &KEY, message_id, event_id, USER_ID, WORKSPACE_ID)
        .await
        .expect("read the full thought")
}

/// Each published state of one thinking event: does it offer "more"?
fn offers(frames: &[WebSocketMessage], event_id: &str) -> Vec<bool> {
    frames
        .iter()
        .filter(|frame| frame.message_type == MessageType::AgentThinking)
        .filter_map(|frame| frame.data.as_ref())
        .filter(|data| data["event"]["event_id"] == event_id)
        .map(|data| data["event"]["has_full_text"] == true)
        .collect()
}

fn gated(frames: &[WebSocketMessage]) -> bool {
    frames.iter().any(|frame| frame.message_type == MessageType::LocalAgentPermission)
}

/// Ends the gate's permission request and waits for the turn to complete.
async fn finish_turn(fixture: &HostFixture, session_id: &str, run_id: &str) {
    let request = fixture.host.pending_permissions(session_id).remove(0);
    fixture
        .host
        .answer_permission(session_id, &request.request_id, "allow")
        .await
        .expect("answer the request");
    assert_eq!(wait_run_state(&fixture.db, run_id, WAIT).await, "completed");
}

/// Holds the turn open until the test answers.
fn gate() -> Value {
    json!({"op": "permission", "tool": "gate", "options": [["allow", "Allow", "allow_once"]]})
}

#[tokio::test]
async fn a_long_thought_can_be_read_in_full_while_the_turn_is_still_running() {
    let mut fixture = HostFixture::new().await;
    let thought = "The orders table is the place to look. ".repeat(10);
    let agent_id = fixture.add_agent(
        "Thinker",
        json!([
            {"op": "thought", "text": thought},
            {"op": "delay", "ms": 50},
            {"op": "thought", "text": "Then I will sum it."},
            {"op": "tool_call", "id": "c1", "title": "run_query"},
            gate(),
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    let frames = wait_frames(&mut fixture.frames, WAIT, |frames| {
        gated(frames) && !offers(frames, "acp-tool-c1").is_empty()
    })
    .await;

    let message_id = &prepared.assistant_message_id;
    assert_eq!(
        full_text(&fixture, message_id, "acp-thought-1").await,
        Some(format!("{thought}Then I will sum it.")),
        "stored once the thought is complete, before the turn ends"
    );
    let offered = offers(&frames, "acp-thought-1");
    assert_eq!(offered, [false, false, true], "\"more\" only once the whole thought is stored");

    finish_turn(&fixture, &session_id, &prepared.run_id).await;
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn at_turn_end_every_thought_is_stored_exactly_once_even_after_a_failed_write() {
    let mut fixture = HostFixture::new().await;
    let texts = ["first ", "second ", "third "].map(|word| word.repeat(60));
    let agent_id = fixture.add_agent(
        "Thinker",
        json!([
            {"op": "thought", "text": texts[0]},
            {"op": "tool_call", "id": "c1", "title": "run_query"},
            {"op": "thought", "text": texts[1]},
            {"op": "tool_call", "id": "c2", "title": "run_query"},
            gate(),
            {"op": "thought", "text": texts[2]},
        ]),
        &[],
    );
    // Refuse the first thought's write until the trigger is dropped.
    kyomi_core::db_execute!(
        &fixture.db,
        "CREATE TRIGGER refuse_first BEFORE INSERT ON thinking_event_details \
         WHEN NEW.event_id = 'acp-thought-1' BEGIN SELECT RAISE(ABORT, 'refused'); END"
    )
    .expect("create trigger");
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    let mut frames = wait_frames(&mut fixture.frames, WAIT, |frames| {
        gated(frames) && !offers(frames, "acp-tool-c2").is_empty()
    })
    .await;

    let message_id = &prepared.assistant_message_id;
    assert_eq!(full_text(&fixture, message_id, "acp-thought-1").await, None);
    assert!(!offers(&frames, "acp-thought-1").contains(&true), "no \"more\" after a failed write");
    assert_eq!(full_text(&fixture, message_id, "acp-thought-2").await.as_ref(), Some(&texts[1]));

    kyomi_core::db_execute!(&fixture.db, "DROP TRIGGER refuse_first").expect("drop trigger");
    finish_turn(&fixture, &session_id, &prepared.run_id).await;
    frames.extend(drain_frames(&mut fixture.frames));

    let stored = assistant_message(&fixture.db, &prepared.session_id, message_id).await;
    let events = stored.metadata["thinking_events"].as_array().expect("events");
    for (index, text) in texts.iter().enumerate() {
        let id = format!("acp-thought-{}", index + 1);
        let rows = kyomi_core::db_fetch_scalar!(
            &fixture.db,
            i64,
            "SELECT COUNT(*) FROM thinking_event_details WHERE message_id=$1 AND event_id=$2",
            message_id,
            id.as_str()
        )
        .expect("count");
        assert_eq!(rows, 1, "{id}");
        assert_eq!(full_text(&fixture, message_id, &id).await.as_ref(), Some(text), "{id}");
        assert_eq!(offers(&frames, &id).last(), Some(&true), "{id} offers more live");
        assert!(
            events.iter().any(|e| e["event_id"] == id.as_str() && e["has_full_text"] == true),
            "{id} offers more after a reload: {events:?}"
        );
    }

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_thought_still_open_when_kyomi_stops_the_turn_is_stored() {
    let mut fixture = HostFixture::new().await;
    let thought = "Still working out which table to read. ".repeat(10);
    let agent_id = fixture.add_agent(
        "Thinker",
        json!([{"op": "thought", "text": thought}, gate()]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        gated(frames) && !offers(frames, "acp-thought-1").is_empty()
    })
    .await;

    fixture.host.shutdown(Duration::from_secs(5)).await;
    wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;

    let message_id = &prepared.assistant_message_id;
    assert_eq!(full_text(&fixture, message_id, "acp-thought-1").await, Some(thought));
    let stored = assistant_message(&fixture.db, &prepared.session_id, message_id).await;
    let events = stored.metadata["thinking_events"].as_array().expect("events");
    assert!(
        events.iter().any(|e| e["event_id"] == "acp-thought-1" && e["has_full_text"] == true),
        "{events:?}"
    );
    worker.stop().await;
}

/// The steps a reload would show now, once they satisfy `done`.
async fn stored_steps(
    fixture: &HostFixture,
    session_id: &str,
    message_id: &str,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let message = assistant_message(&fixture.db, session_id, message_id).await;
        let events = message.metadata["thinking_events"].as_array().cloned().unwrap_or_default();
        if done(&events) {
            return events;
        }
        assert!(std::time::Instant::now() < deadline, "stored steps: {events:?}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn step<'a>(events: &'a [Value], id: &str) -> Option<&'a Value> {
    events.iter().find(|event| event["event_id"] == id)
}

#[tokio::test]
async fn the_steps_of_a_running_turn_can_be_read_back() {
    let fixture = HostFixture::new().await;
    let thought = "Reading the orders table first. ".repeat(10);
    let agent_id = fixture.add_agent(
        "Thinker",
        json!([
            {"op": "thought", "text": thought},
            {"op": "tool_call", "id": "c1", "title": "run_query"},
            gate(),
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    let message_id = &prepared.assistant_message_id;

    let events = stored_steps(&fixture, &prepared.session_id, message_id, |events| {
        step(events, "acp-tool-c1").is_some()
    })
    .await;
    let saved = step(&events, "acp-thought-1").expect("the thought before the tool call");
    assert_eq!(saved["has_full_text"], true);

    fixture.cancel(&prepared.session_id, &prepared.run_id).await;
    wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_turn_the_user_stops_keeps_its_steps_and_the_thought_being_written() {
    let mut fixture = HostFixture::new().await;
    let done = "Reading the orders table first. ".repeat(10);
    let open = "Now working out how to group it. ".repeat(10);
    let agent_id = fixture.add_agent(
        "Thinker",
        json!([
            {"op": "thought", "text": done},
            {"op": "tool_call", "id": "c1", "title": "run_query"},
            {"op": "thought", "text": open},
            {"op": "delay", "ms": 60000},
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        !offers(frames, "acp-thought-2").is_empty()
    })
    .await;

    fixture.cancel(&prepared.session_id, &prepared.run_id).await;
    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "cancelled");
    // The open chat is offered the thought's full text before it is told the
    // turn was cancelled: a cancelled panel takes no more updates.
    let after = wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|f| f.message_type == MessageType::RequestCancelled)
    })
    .await;
    let cancelled = after
        .iter()
        .position(|f| f.message_type == MessageType::RequestCancelled)
        .expect("cancellation notice");
    assert_eq!(offers(&after[..cancelled], "acp-thought-2").last(), Some(&true));

    let message_id = &prepared.assistant_message_id;
    let message = assistant_message(&fixture.db, &prepared.session_id, message_id).await;
    assert_eq!(message.metadata["component"], "local_agent");
    assert_eq!(message.metadata["agent_id"], agent_id);
    assert_eq!(message.metadata["agent_name"], "Thinker");
    let events = message.metadata["thinking_events"].as_array().expect("steps");
    assert!(step(events, "acp-tool-c1").is_some(), "{events:?}");
    for (id, text) in [("acp-thought-1", done), ("acp-thought-2", open)] {
        assert_eq!(step(events, id).map(|e| &e["has_full_text"]), Some(&Value::Bool(true)), "{id}");
        assert_eq!(full_text(&fixture, message_id, id).await, Some(text), "{id}");
    }

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_turn_stopped_at_a_permission_request_keeps_it_as_cancelled() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent("Asker", json!([gate()]), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "Hello", &agent_id).await;
    wait_frames(&mut fixture.frames, WAIT, gated).await;

    fixture.cancel(&prepared.session_id, &prepared.run_id).await;
    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "cancelled");
    // The open chat hears the outcome before it is told of the cancellation.
    let after = wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|f| f.message_type == MessageType::RequestCancelled)
    })
    .await;
    let shown = after
        .iter()
        .take_while(|f| f.message_type != MessageType::RequestCancelled)
        .filter(|f| f.message_type == MessageType::AgentThinking)
        .filter_map(|f| f.data.as_ref())
        .filter(|data| data["event"]["title"] == "Asked: Tool call")
        .last()
        .map(|data| data["event"]["data"]["outcome"].clone());
    assert_eq!(shown, Some(json!("Cancelled")));

    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    let events = message.metadata["thinking_events"].as_array().expect("steps");
    let asked = events
        .iter()
        .find(|event| event["title"] == "Asked: Tool call")
        .unwrap_or_else(|| panic!("{events:?}"));
    assert_eq!(asked["description"], "Cancelled");
    assert_eq!(asked["data"]["status"], "resolved");
    assert_eq!(asked["data"]["outcome"], "Cancelled");

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}
