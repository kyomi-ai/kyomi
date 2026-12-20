// SPDX-License-Identifier: AGPL-3.0-or-later

//! `AcpLocalAgentHost` turns driven through the real durable chat worker
//! (design §6.1, §11; KYO-1010 done-when 1).

use std::time::Duration;

use crate::host_support::{
    HostFixture, PreparedRun, WAIT, alive, assistant_message, group_is_empty, prepare_run,
    recorded_token, run_state, wait_frames, wait_run_state, wait_until,
};
use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_core::MessageType;
use serde_json::{Value, json};
use uuid::Uuid;

async fn turn(
    fixture: &HostFixture,
    agent_id: &str,
    is_new_session: bool,
    session_id: &str,
    message: &str,
) -> (String, PreparedRun) {
    let prepared = prepare_run(
        &fixture.db,
        session_id,
        is_new_session,
        message,
        agent_id,
    )
    .await;
    let state = wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    (state, prepared)
}

#[tokio::test]
async fn a_streamed_answer_and_timeline_events_are_stored_and_delivered() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {"op": "thought", "text": "thinking about it"},
            {"op": "tool_call", "id": "call-1", "title": "run_query"},
            {"op": "tool_update", "id": "call-1", "status": "in_progress"},
            {"op": "tool_update", "id": "call-1", "status": "completed"},
            {"op": "plan", "entries": ["inspect", "answer"]},
            {"op": "title", "title": "Revenue question"},
            {"op": "chunk", "text": "Hel"},
            {"op": "chunk", "text": "lo"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "How much revenue?").await;
    assert_eq!(state, "completed");

    let message = assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_eq!(message.content, "Hello");
    assert_eq!(message.status, "complete");
    assert_eq!(message.metadata["component"], "local_agent");
    assert_eq!(message.metadata["agent_id"], agent_id);
    assert_eq!(message.metadata["agent_name"], "Test Agent");
    assert_eq!(message.metadata["stop_reason"], "end_turn");
    let events = message.metadata["thinking_events"]
        .as_array()
        .expect("thinking events");
    let ids: Vec<&str> = events
        .iter()
        .filter_map(|event| event["event_id"].as_str())
        .collect();
    assert!(ids.contains(&"acp-thought-1"), "{ids:?}");
    assert!(ids.contains(&"acp-tool-call-1"), "{ids:?}");
    assert!(ids.contains(&"acp-plan"), "{ids:?}");

    let frames = wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|frame| frame.message_type == MessageType::ChatComplete)
    })
    .await;
    let streams: Vec<(String, usize)> = frames
        .iter()
        .filter(|frame| frame.message_type == MessageType::ChatStream)
        .map(|frame| {
            let data = frame.data.as_ref().expect("chat_stream data");
            (
                data["content"].as_str().unwrap_or("").to_string(),
                data["content_offset"].as_u64().unwrap_or(0) as usize,
            )
        })
        .collect();
    assert_eq!(streams, vec![("Hel".to_string(), 0), ("lo".to_string(), 3)]);
    for id in ["acp-thought-1", "acp-tool-call-1", "acp-plan"] {
        assert!(
            frames.iter().any(|frame| {
                frame.message_type == MessageType::AgentThinking
                    && frame
                        .data
                        .as_ref()
                        .is_some_and(|data| data["event"]["event_id"] == id)
            }),
            "no agent_thinking frame for {id}: {frames:?}"
        );
    }
    assert!(frames.iter().any(|frame| {
        frame.message_type == MessageType::TitleUpdate
            && frame
                .data
                .as_ref()
                .is_some_and(|data| data["title"] == "Revenue question")
    }));
    let complete = frames
        .iter()
        .find(|frame| frame.message_type == MessageType::ChatComplete)
        .expect("chat_complete");
    assert_eq!(complete.data.as_ref().expect("data")["full_content"], "Hello");

    let session = kyomi_auth::chat_service::get_session(&fixture.db, &prepared.session_id)
        .await
        .expect("session")
        .expect("exists");
    assert_eq!(session.title.as_deref(), Some("Revenue question"));

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

struct StopReasonCase {
    label: &'static str,
    script: Value,
    expected_state: &'static str,
    stop_reason: Option<&'static str>,
    expected_content: &'static str,
    error_kind: Option<&'static str>,
}

#[tokio::test]
async fn each_stop_reason_is_handled() {
    let fixture = HostFixture::new().await;
    let worker = fixture.start_worker();

    let cases = vec![
        StopReasonCase {
            label: "end",
            script: json!([{"op": "chunk", "text": "answer"}]),
            expected_state: "completed",
            stop_reason: Some("end_turn"),
            expected_content: "answer",
            error_kind: None,
        },
        StopReasonCase {
            label: "max_tokens",
            script: json!([{"op": "chunk", "text": "partial"}, {"op": "stop", "reason": "max_tokens"}]),
            expected_state: "completed",
            stop_reason: Some("max_tokens"),
            expected_content: "partial\n\nThe agent stopped: it reached its output limit.",
            error_kind: None,
        },
        StopReasonCase {
            label: "max_turn_requests",
            script: json!([
                {"op": "chunk", "text": "partial"},
                {"op": "stop", "reason": "max_turn_requests"}
            ]),
            expected_state: "completed",
            stop_reason: Some("max_turn_requests"),
            expected_content: "partial\n\nThe agent stopped: it reached its step limit.",
            error_kind: None,
        },
        StopReasonCase {
            label: "refusal",
            script: json!([
                {"op": "chunk", "text": "no"},
                {"op": "stop", "reason": "refusal"}
            ]),
            expected_state: "completed",
            stop_reason: Some("refusal"),
            expected_content: "no\n\nThe agent declined to continue.",
            error_kind: None,
        },
        StopReasonCase {
            label: "cancelled_without_kyomi",
            script: json!([{"op": "stop", "reason": "cancelled"}]),
            expected_state: "failed",
            stop_reason: None,
            expected_content: "The agent stopped the turn.",
            error_kind: Some("agent_error"),
        },
        StopReasonCase {
            label: "prompt_error",
            script: json!([{"op": "prompt_error", "message": "model overloaded"}]),
            expected_state: "failed",
            stop_reason: None,
            expected_content: "Test Agent reported an error: model overloaded",
            error_kind: Some("agent_error"),
        },
    ];

    for case in cases {
        let label = case.label;
        let agent_id = fixture.add_agent("Test Agent", case.script, &[]);
        let session_id = Uuid::new_v4().to_string();
        let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "go").await;
        assert_eq!(state, case.expected_state, "{label}");
        let message =
            assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id)
                .await;
        assert_eq!(message.content, case.expected_content, "{label}");
        match case.stop_reason {
            Some(reason) => assert_eq!(message.metadata["stop_reason"], reason, "{label}"),
            None => assert!(message.metadata.get("stop_reason").is_none(), "{label}: {}", message.metadata),
        }
        match case.error_kind {
            Some(kind) => {
                assert_eq!(message.metadata["local_agent_error"]["kind"], kind, "{label}");
            }
            None => assert!(message.metadata.get("local_agent_error").is_none(), "{label}"),
        }
    }

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn an_fs_request_is_refused_and_a_permission_waits_for_the_selected_answer() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {"op": "read_file", "path": "/etc/hosts"},
            {"op": "chunk", "text": " after fs"},
            {
                "op": "permission",
                "tool": "write-file",
                "title": "Write file",
                "options": [["allow", "Allow once", "allow_once"]]
            },
            {"op": "chunk", "text": " after permission"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    // The turn waits for the user's answer; nothing answers on its own.
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|frame| {
            frame.message_type == MessageType::LocalAgentPermission
                && frame
                    .data
                    .as_ref()
                    .is_some_and(|data| data["state"] == "pending")
        })
    })
    .await;
    assert_eq!(run_state(&fixture.db, &prepared.run_id).await, "running");
    let pending = fixture.host.pending_permissions(&prepared.session_id);
    assert_eq!(pending.len(), 1);
    fixture
        .host
        .answer_permission(&prepared.session_id, &pending[0].request_id, "allow")
        .await
        .expect("answer accepted");

    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "completed");
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert!(
        message.content.contains("fs:error:-32601"),
        "fs request must be refused with -32601: {:?}",
        message.content
    );
    assert!(
        message.content.contains("permission:selected:allow"),
        "the selected option must reach the agent: {:?}",
        message.content
    );
    assert!(message.content.ends_with(" after permission"), "{:?}", message.content);

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn crash_mid_turn_fails_with_crashed_and_restart_works() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {"op": "chunk", "text": "before the crash"},
            {"op": "crash", "code": 3, "stderr": "agent exploded: out of cheese"}
        ]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "go").await;
    assert_eq!(state, "failed");
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_eq!(message.metadata["local_agent_error"]["kind"], "crashed");
    assert!(message.content.contains("Test Agent stopped unexpectedly"), "{:?}", message.content);
    assert!(message.content.contains("exit code 3"), "{:?}", message.content);
    assert!(message.content.contains("agent exploded: out of cheese"), "{:?}", message.content);
    let startups = fixture.wait_startups(1).await;
    let old_pid = startups[0];
    wait_until_dead(old_pid).await;

    fixture.restart(&prepared.session_id).await.expect("restart after crash");
    let startups = fixture.wait_startups(2).await;
    let new_pid = startups[1];
    assert_ne!(old_pid, new_pid);
    assert!(alive(new_pid), "restarted agent must be running");

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    wait_until_dead(new_pid).await;
}

#[tokio::test]
async fn an_agent_exiting_right_after_its_final_response_retires_the_idle_entry_and_token() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([]),
        &[("ACP_TEST_EXIT_AFTER_RESPONSE", "1")],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "first").await;
    assert_eq!(state, "completed");
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_eq!(message.content, "answer");
    let pid = fixture.wait_startups(1).await[0];
    let token = recorded_token(&fixture.record_dir);

    // Signing in immediately must not reuse the dead idle connection: it retires
    // the dead entry (or finds it already retired) and starts a fresh process.
    fixture.authenticate(&prepared.session_id, "test-login")
        .await
        .expect("authenticate starts a fresh process");
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "{startups:?}");
    assert_ne!(startups[1], pid);
    assert!(alive(startups[1]));
    wait_until("the exited agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&token).is_none()
    })
    .await;
    wait_until("the exited agent's process group to be gone", || {
        group_is_empty(pid)
    })
    .await;

    // The next turn reuses that authenticated process, and when it too exits at
    // its final response its new token is revoked as well.
    let (state, prepared2) = turn(&fixture, &agent_id, false, &prepared.session_id, "second").await;
    assert_eq!(state, "completed");
    assert_eq!(fixture.startups().len(), 2, "the turn reused the authenticated process");
    let new_token = recorded_token(&fixture.record_dir);
    assert_ne!(new_token, token);
    assert_eq!(fixture.host.resolve_chat_binding(&token), None);
    let answer = assistant_message(
        &fixture.db,
        &prepared2.session_id,
        &prepared2.assistant_message_id,
    )
    .await;
    assert_eq!(answer.content, "answer");
    wait_until("the second exited agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&new_token).is_none()
    })
    .await;
    wait_until("the second exited agent's process group to be gone", || {
        group_is_empty(startups[1])
    })
    .await;

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn an_idle_agent_exit_is_noticed_and_the_next_turn_starts_fresh() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "answer"}]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "first").await;
    assert_eq!(state, "completed");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let token = recorded_token(&fixture.record_dir);
    assert_eq!(
        fixture.host.resolve_chat_binding(&token).as_deref(),
        Some(session_id.as_str())
    );

    // The idle process exits on its own; the watcher must retire this generation
    // and revoke its binding token. The next turn starts a fresh process.
    // SAFETY: signal number 9 only kills the test agent process we just spawned.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    wait_until("the idle agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&token).is_none()
    })
    .await;
    wait_until("the idle agent's process group to be gone", || {
        group_is_empty(pid)
    })
    .await;

    let (state, prepared2) = turn(&fixture, &agent_id, false, &prepared.session_id, "second").await;
    assert_eq!(state, "completed");
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "{startups:?}");
    assert_ne!(startups[1], pid);
    let new_token = recorded_token(&fixture.record_dir);
    assert_ne!(new_token, token, "a fresh process gets a fresh binding token");
    assert_eq!(fixture.host.resolve_chat_binding(&token), None);
    assert_eq!(
        fixture.host.resolve_chat_binding(&new_token).as_deref(),
        Some(session_id.as_str())
    );
    let answer = assistant_message(
        &fixture.db,
        &prepared2.session_id,
        &prepared2.assistant_message_id,
    )
    .await;
    assert_eq!(answer.content, "answer");
    assert!(alive(startups[1]));

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    wait_until("the fresh agent to be gone", || !alive(startups[1])).await;
}

#[tokio::test]
async fn auth_required_then_authenticate_then_the_next_turn_works() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "signed in"}]),
        &[("ACP_TEST_AUTH_REQUIRED", "1")],
    );
    let worker = fixture.start_worker();

    // The process from the auth_required failure stays live and is reused.
    let session_live = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_live, "first").await;
    assert_eq!(state, "failed");
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_eq!(message.metadata["local_agent_error"]["kind"], "auth_required");
    assert_eq!(
        message.metadata["local_agent_error"]["methods"][0]["id"],
        "test-login"
    );
    let startups = fixture.wait_startups(1).await;
    let first_pid = startups[0];

    fixture.authenticate(&prepared.session_id, "test-login")
        .await
        .expect("authenticate uses the live process");
    assert_eq!(fixture.startups().len(), 1, "authenticate reused the live process");
    let (state, prepared2) = turn(&fixture, &agent_id, false, &prepared.session_id, "second").await;
    assert_eq!(state, "completed");
    let answer =
        assistant_message(&fixture.db, &prepared2.session_id, &prepared2.assistant_message_id).await;
    assert_eq!(answer.content, "signed in");
    assert_eq!(fixture.startups().len(), 1, "the next turn reused the same process");
    assert!(alive(first_pid));

    // With no process live (the auth_required process exited), authenticate
    // spawns a fresh process and the next turn works on it.
    let session_fresh = Uuid::new_v4().to_string();
    let (state, prepared_fresh) = turn(&fixture, &agent_id, true, &session_fresh, "first").await;
    assert_eq!(state, "failed");
    let startups = fixture.wait_startups(2).await;
    let second_pid = startups[1];
    // SAFETY: signal number 9 only kills the test agent process we just spawned.
    unsafe {
        libc::kill(second_pid as libc::pid_t, libc::SIGKILL);
    }
    wait_until_dead(second_pid).await;
    wait_until("the exited agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&recorded_token(&fixture.record_dir)).is_none()
    })
    .await;

    fixture.authenticate(&prepared_fresh.session_id, "test-login")
        .await
        .expect("authenticate spawns a process when none is live");
    let startups = fixture.wait_startups(3).await;
    let third_pid = startups[2];
    assert!(alive(third_pid));
    let (state, prepared_fresh2) =
        turn(&fixture, &agent_id, false, &prepared_fresh.session_id, "second").await;
    assert_eq!(state, "completed");
    let answer = assistant_message(
        &fixture.db,
        &prepared_fresh2.session_id,
        &prepared_fresh2.assistant_message_id,
    )
    .await;
    assert_eq!(answer.content, "signed in");
    assert_eq!(fixture.startups().len(), 3, "the next turn reused the authenticated process");

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_while_running_through_the_worker_ends_cancelled() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "wait_cancel"}]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|frame| {
            frame.message_type == MessageType::ChatStream
                && frame
                    .data
                    .as_ref()
                    .and_then(|data| data["content"].as_str())
                    == Some("ready")
        })
    })
    .await;
    let pid = fixture.wait_startups(1).await[0];
    let _release_hold = fixture.release(&prepared.session_id).await;
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_eq!(message.status, "cancelled");
    assert!(message.metadata.get("local_agent_error").is_none());
    crate::host_support::wait_until("the released agent to be gone", || !alive(pid)).await;

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn inactive_membership_expires_the_queued_run_before_the_agent_starts() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "should not run"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "hello", &agent_id).await;
    kyomi_core::db_execute!(
        fixture.db,
        "UPDATE workspace_users SET active = FALSE WHERE workspace_id=$1 AND user_id=$2",
        crate::host_support::WORKSPACE_ID,
        crate::host_support::USER_ID
    )
    .expect("deactivate membership");

    let worker = fixture.start_worker();
    let state = wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    assert_eq!(state, "interrupted");
    let message =
        assistant_message(&fixture.db, &prepared.session_id, &prepared.assistant_message_id).await;
    assert_ne!(message.status, "complete");
    assert!(
        fixture.startups().is_empty(),
        "the agent must not start for an inactive member"
    );

    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn the_first_prompt_carries_the_preamble_and_prior_transcript() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "First answer"}]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, prepared) = turn(&fixture, &agent_id, true, &session_id, "First question").await;
    assert_eq!(state, "completed");
    let first_prompt = crate::host_support::recorded(&fixture.record_dir, "prompt.json").expect("prompt.json");
    let blocks = first_prompt["prompt"].as_array().expect("prompt blocks");
    assert_eq!(blocks.len(), 2, "{blocks:?}");
    assert_eq!(
        blocks[0]["text"].as_str(),
        Some(kyomi_agent::prompt::local_agent_preamble().as_str())
    );
    assert_eq!(blocks[1]["text"].as_str(), Some("First question"));

    // Stop the idle process so the next turn opens a new ACP session, then verify
    // it gets the prior transcript before the new user text.
    let pid = fixture.wait_startups(1).await[0];
    let token = recorded_token(&fixture.record_dir);
    // SAFETY: signal number 9 only kills the test agent process we just spawned.
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
    wait_until("the exited agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&token).is_none()
    })
    .await;
    wait_until("the exited agent's process group to be gone", || {
        group_is_empty(pid)
    })
    .await;
    let (state, prepared2) = turn(&fixture, &agent_id, false, &prepared.session_id, "Second question").await;
    assert_eq!(state, "completed");
    assert_eq!(fixture.startups().len(), 2);
    let second_prompt =
        crate::host_support::recorded(&fixture.record_dir, "prompt.json").expect("prompt.json");
    let blocks = second_prompt["prompt"].as_array().expect("prompt blocks");
    assert_eq!(blocks.len(), 3, "{blocks:?}");
    assert_eq!(
        blocks[0]["text"].as_str(),
        Some(kyomi_agent::prompt::local_agent_preamble().as_str())
    );
    assert_eq!(
        blocks[1]["text"].as_str(),
        Some("User: First question\n\nAssistant: First answer")
    );
    assert_eq!(blocks[2]["text"].as_str(), Some("Second question"));

    let message = assistant_message(&fixture.db, &prepared2.session_id, &prepared2.assistant_message_id).await;
    assert_eq!(message.content, "First answer");
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

async fn wait_until_dead(pid: u32) {
    crate::host_support::wait_until("the agent to be gone", || !alive(pid)).await;
}
