// SPDX-License-Identifier: AGPL-3.0-or-later

//! Lifecycle tests for `AcpLocalAgentHost`: Stop, re-send, sign-in, release,
//! restart, shutdown and binding-token logging (KYO-1010 done-when 2 and the
//! token half of done-when 3).

use std::time::{Duration, Instant};

use crate::host_support::{
    HostFixture, PreparedRun, WAIT, alive, drain_frames, group_is_empty, local_turn, prepare_run,
    recorded_token, wait_frames, wait_until, wait_run_state,
};
use kyomi_agent::local_agent::LocalAgentHost;
use kyomi_types::local_agent::{ChatBackend, LocalAgentErrorKind};
use kyomi_core::MessageType;
use serde_json::json;
use tokio::task::JoinHandle;
use uuid::Uuid;

async fn assert_tree_gone(pid: u32) {
    wait_until("the agent to be gone", || !alive(pid)).await;
    wait_until("the agent's process group to be gone", || group_is_empty(pid)).await;
}

fn spawn_turn(
    fixture: &HostFixture,
    agent_id: &str,
    prepared: &PreparedRun,
    text: &str,
) -> JoinHandle<Result<kyomi_agent::local_agent::LocalAgentTurnResult, kyomi_agent::local_agent::LocalAgentFailure>> {
    let host = fixture.host.clone();
    let turn = local_turn(fixture, agent_id, prepared, text);
    tokio::spawn(async move { host.run_turn(turn).await })
}

async fn wait_ready(frames: &mut tokio::sync::mpsc::Receiver<String>) {
    let seen = wait_frames(frames, WAIT, |frames| {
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
    assert!(seen.iter().any(|frame| frame.message_type == MessageType::ChatStream));
}

async fn wait_grandchild_pid(frames: &mut tokio::sync::mpsc::Receiver<String>) -> u32 {
    let seen = wait_frames(frames, WAIT, |frames| {
        frames.iter().any(|frame| {
            frame.message_type == MessageType::ChatStream
                && frame
                    .data
                    .as_ref()
                    .and_then(|data| data["content"].as_str())
                    .is_some_and(|content| content.starts_with("grandchild:"))
        })
    })
    .await;
    seen.iter()
        .filter_map(|frame| {
            frame
                .data
                .as_ref()
                .and_then(|data| data["content"].as_str())
                .and_then(|content| content.strip_prefix("grandchild:"))
                .and_then(|pid| pid.parse::<u32>().ok())
        })
        .next()
        .expect("grandchild pid in the chat stream")
}

#[tokio::test]
async fn stop_acknowledged_by_the_agent_leaves_no_process() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "wait_cancel"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let started = Instant::now();
    turn.abort();
    let _ = turn.await;
    assert_tree_gone(pid).await;
    assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
}

#[tokio::test]
async fn stop_kills_a_descendant_that_outlives_its_leader() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([
            {"op": "chunk", "text": "ready"},
            {"op": "spawn_grandchild"},
            {"op": "wait_cancel"}
        ]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    let grandchild = wait_grandchild_pid(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    assert!(alive(grandchild), "the descendant must be alive before Stop");

    turn.abort();
    let _ = turn.await;
    assert_tree_gone(pid).await;
    wait_until("the agent's descendant to be gone", || !alive(grandchild)).await;
}

#[tokio::test]
async fn stop_ignored_by_the_agent_kills_it_after_five_seconds() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let started = Instant::now();
    turn.abort();
    let _ = turn.await;
    assert_tree_gone(pid).await;
    assert!(
        started.elapsed() >= Duration::from_millis(4500),
        "an agent that ignores session/cancel is killed only after the 5 s wait: {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn resend_right_after_stop_leaves_exactly_one_process() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let first = spawn_turn(&fixture, &agent_id, &prepared, "first");
    wait_ready(&mut fixture.frames).await;
    let old_pid = fixture.wait_startups(1).await[0];
    first.abort();
    let _ = first.await;

    // The stop sequence is still running (the agent ignores cancel), so this
    // turn waits for it and then starts a fresh generation.
    let second = spawn_turn(&fixture, &agent_id, &prepared, "second");
    wait_ready(&mut fixture.frames).await;
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "exactly two generations started: {startups:?}");
    assert_ne!(old_pid, startups[1]);
    assert!(!alive(old_pid), "the stopped generation must be gone");
    wait_until("the old process group to be gone", || group_is_empty(old_pid)).await;
    assert!(alive(startups[1]), "the new generation is the one running");

    second.abort();
    let _ = second.await;
    assert_tree_gone(startups[1]).await;
}

#[tokio::test]
async fn send_during_a_sign_in_starting_waits_and_uses_that_process() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "after sign in"}]),
        &[("ACP_TEST_AUTH_REQUIRED", "1"), ("ACP_TEST_START_DELAY_MS", "1500")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let session = prepared.session_id.clone();
    let auth_host = fixture.host.clone();
    let identity = fixture.identity(&session).await;
    let auth = tokio::spawn(async move { auth_host.authenticate(&session, &identity, "test-login").await });
    let startups = fixture.wait_startups(1).await;
    let pid = startups[0];
    assert!(alive(pid));

    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    tokio::time::timeout(WAIT, auth)
        .await
        .expect("authenticate finishes")
        .expect("task")
        .expect("authenticate succeeds");
    let result = tokio::time::timeout(WAIT, turn)
        .await
        .expect("turn finishes")
        .expect("task")
        .expect("turn succeeds");
    assert_eq!(result.content, "after sign in");
    assert_eq!(fixture.startups().len(), 1, "the turn reused the signing-in process");
    assert!(alive(pid));

    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn cancelling_a_turn_waiting_during_sign_in_stops_the_process() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[("ACP_TEST_AUTH_REQUIRED", "1"), ("ACP_TEST_START_DELAY_MS", "15000")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let session = prepared.session_id.clone();
    let auth_host = fixture.host.clone();
    let identity = fixture.identity(&session).await;
    let auth = tokio::spawn(async move { auth_host.authenticate(&session, &identity, "test-login").await });
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    tokio::time::sleep(Duration::from_millis(200)).await;
    turn.abort();
    let _ = turn.await;

    assert_tree_gone(pid).await;
    let auth_error = tokio::time::timeout(WAIT, auth)
        .await
        .expect("authenticate finishes")
        .expect("task")
        .expect_err("the signing-in process was stopped");
    assert!(auth_error.to_string().contains("stopped"), "{auth_error}");
}

#[tokio::test]
async fn dropping_authenticate_during_start_leaves_no_process_or_wedge() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[("ACP_TEST_START_DELAY_MS", "1500")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let auth_host = fixture.host.clone();
    let session = prepared.session_id.clone();
    let identity = fixture.identity(&session).await;
    let auth = tokio::spawn(async move { auth_host.authenticate(&session, &identity, "test-login").await });
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    auth.abort();
    let _ = auth.await;
    assert_tree_gone(pid).await;

    let turn = local_turn(&fixture, &agent_id, &prepared, "hello");
    let result = tokio::time::timeout(WAIT, fixture.host.run_turn(turn))
        .await
        .expect("a fresh turn starts after the dropped request")
        .expect("turn succeeds");
    assert_eq!(result.content, "done");
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "{startups:?}");
    assert_ne!(startups[1], pid);
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(startups[1]).await;
}

#[tokio::test]
async fn dropping_restart_during_start_leaves_no_process_or_wedge() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[("ACP_TEST_START_DELAY_MS", "1500")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let restart_host = fixture.host.clone();
    let session = prepared.session_id.clone();
    let identity = fixture.identity(&session).await;
    let restart = tokio::spawn(async move { restart_host.restart(&session, &identity).await });
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    restart.abort();
    let _ = restart.await;
    assert_tree_gone(pid).await;

    let turn = local_turn(&fixture, &agent_id, &prepared, "hello");
    let result = tokio::time::timeout(WAIT, fixture.host.run_turn(turn))
        .await
        .expect("a fresh turn starts after the dropped request")
        .expect("turn succeeds");
    assert_eq!(result.content, "done");
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "{startups:?}");
    assert_ne!(startups[1], pid);
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(startups[1]).await;
}

#[tokio::test]
async fn dropping_authenticate_during_rpc_stops_the_live_agent() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[("ACP_TEST_AUTH_DELAY_MS", "15000")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let first = local_turn(&fixture, &agent_id, &prepared, "first");
    fixture
        .host
        .run_turn(first)
        .await
        .expect("first turn completes");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let token = recorded_token(&fixture.record_dir);
    assert_eq!(
        fixture.host.resolve_chat_binding(&token).as_deref(),
        Some(prepared.session_id.as_str())
    );

    let auth_host = fixture.host.clone();
    let session = prepared.session_id.clone();
    let identity = fixture.identity(&session).await;
    let auth = tokio::spawn(async move { auth_host.authenticate(&session, &identity, "test-login").await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    auth.abort();
    let _ = auth.await;
    assert_tree_gone(pid).await;
    wait_until("the stopped agent's binding token to be revoked", || {
        fixture.host.resolve_chat_binding(&token).is_none()
    })
    .await;

    let second = local_turn(&fixture, &agent_id, &prepared, "second");
    let result = tokio::time::timeout(WAIT, fixture.host.run_turn(second))
        .await
        .expect("the next turn starts a fresh process")
        .expect("turn succeeds");
    assert_eq!(result.content, "done");
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2, "{startups:?}");
    assert_ne!(startups[1], pid);
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(startups[1]).await;
}

#[tokio::test]
async fn release_while_a_turn_waits_on_a_sign_in_leaves_no_fresh_agent() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[("ACP_TEST_AUTH_REQUIRED", "1"), ("ACP_TEST_START_DELAY_MS", "15000")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let session = prepared.session_id.clone();
    let auth_host = fixture.host.clone();
    let identity = fixture.identity(&session).await;
    let auth = tokio::spawn(async move { auth_host.authenticate(&session, &identity, "test-login").await });
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    tokio::time::sleep(Duration::from_millis(200)).await;
    let _release_hold = tokio::time::timeout(WAIT, fixture.release(&prepared.session_id))
        .await
        .expect("release returns");
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    assert_tree_gone(pid).await;
    let outcome = tokio::time::timeout(WAIT, turn)
        .await
        .expect("the waiting turn finishes")
        .expect("task")
        .expect_err("release stops the waiting turn");
    assert_eq!(outcome.kind, LocalAgentErrorKind::StoppedByKyomi);
    assert_eq!(
        fixture.startups().len(),
        1,
        "release must not let the waiting turn start a fresh agent"
    );
    let auth_error = tokio::time::timeout(WAIT, auth)
        .await
        .expect("authenticate finishes")
        .expect("task")
        .expect_err("release stopped the sign-in process");
    assert!(auth_error.to_string().contains("stopped"), "{auth_error}");
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_while_running_ends_cancelled_not_crashed() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "wait_cancel"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];

    let _release_hold = fixture.release(&prepared.session_id).await;
    let outcome = tokio::time::timeout(WAIT, turn)
        .await
        .expect("turn finishes")
        .expect("task")
        .expect_err("a released turn is stopped by Kyomi");
    assert_eq!(outcome.kind, LocalAgentErrorKind::StoppedByKyomi);
    let state = wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    assert_eq!(state, "cancelled");
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn release_while_starting_some_cancels_the_run_and_stops_the_process() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[("ACP_TEST_START_DELAY_MS", "15000")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let _release_hold = tokio::time::timeout(Duration::from_secs(10), fixture.release(&prepared.session_id))
        .await
        .expect("release returns");
    let state = wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    assert_eq!(state, "cancelled");
    assert_tree_gone(pid).await;
    let outcome = tokio::time::timeout(WAIT, turn)
        .await
        .expect("turn finishes")
        .expect("task")
        .expect_err("the turn was stopped");
    assert_eq!(outcome.kind, LocalAgentErrorKind::StoppedByKyomi);
}

#[tokio::test]
async fn release_before_the_worker_claimed_cancels_the_run_and_the_agent_never_starts() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let _release_hold = fixture.release(&prepared.session_id).await;
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    assert!(fixture.startups().is_empty());

    // Even with a worker scanning, the cancelled run is never claimed and the
    // agent never starts.
    let worker = fixture.start_worker();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        wait_run_state(&fixture.db, &prepared.run_id, WAIT).await,
        "cancelled"
    );
    assert!(fixture.startups().is_empty());
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_blocks_restart_and_authenticate_from_starting_a_new_agent() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let release_id = fixture.release(&prepared.session_id).await;
    let restart = fixture.restart(&prepared.session_id)
        .await
        .expect_err("restart after release must be refused");
    assert!(restart.to_string().contains("stopped"), "{restart}");
    let auth = fixture.authenticate(&prepared.session_id, "test-login")
        .await
        .expect_err("authenticate after release must be refused");
    assert!(auth.to_string().contains("stopped"), "{auth}");
    assert!(
        fixture.startups().is_empty(),
        "release is terminal for the chat; no process may start afterwards"
    );

    // A failed deletion rolls back its hold so the still-existing chat can use
    // its agent again.
    drop(release_id);
    fixture.restart(&prepared.session_id)
        .await
        .expect("restart works again after rollback_release");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let _release_hold = fixture.release(&prepared.session_id).await;
    assert_tree_gone(pid).await;

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_new_chats_turn_waits_for_the_previous_deletes_commit_then_starts() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "new chat answer"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "old chat", &agent_id).await;
    let release_id = fixture.release(&session_id).await;

    // Simulate the old delete removing its row (and cascading its run) while
    // its release hold is still active, then a new chat reusing the id.
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_messages WHERE session_id = $1",
        &session_id
    )
    .expect("delete old messages");
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .expect("delete old session");
    let new_run = prepare_run(&fixture.db, &session_id, true, "new chat", &agent_id).await;
    let new_turn = local_turn(&fixture, &agent_id, &new_run, "hello");

    let host = fixture.host.clone();
    let mut turn = tokio::spawn(async move { host.run_turn(new_turn).await });
    tokio::time::timeout(Duration::from_millis(200), &mut turn)
        .await
        .expect_err("the new chat's turn must wait while the old delete holds the fence");
    assert!(fixture.startups().is_empty());

    fixture.commit_release(release_id).await;
    let result = tokio::time::timeout(WAIT, turn)
        .await
        .expect("turn finishes after commit")
        .expect("turn task")
        .expect("new chat turn succeeds");
    assert_eq!(result.content, "new chat answer");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn a_deleted_chats_turn_does_not_start_after_the_delete_commits() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let old_run = prepare_run(&fixture.db, &session_id, true, "old chat", &agent_id).await;
    let old_turn = local_turn(&fixture, &agent_id, &old_run, "hello");
    let release_id = fixture.release(&session_id).await;
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_messages WHERE session_id = $1",
        &session_id
    )
    .expect("delete old messages");
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .expect("delete old session");
    fixture.commit_release(release_id).await;
    // Even after the id is reopened for a new chat, the deleted chat's old run
    // must not start an agent.
    fixture.host.reopen_for_new_chat(&session_id).await;

    let failure = tokio::time::timeout(WAIT, fixture.host.run_turn(old_turn))
        .await
        .expect("deleted turn finishes")
        .expect_err("a deleted chat's turn must not start an agent");
    assert_eq!(failure.kind, LocalAgentErrorKind::StoppedByKyomi);
    assert!(fixture.startups().is_empty());

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_turn_recorded_as_stale_at_release_stops_even_while_its_row_exists() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "old chat", &agent_id).await;
    let turn = local_turn(&fixture, &agent_id, &prepared, "hello");
    let release_id = fixture.release(&session_id).await;

    let failure = tokio::time::timeout(WAIT, fixture.host.run_turn(turn))
        .await
        .expect("stale turn stops without waiting for a commit")
        .expect_err("a turn released for deletion must not start an agent");
    assert_eq!(failure.kind, LocalAgentErrorKind::StoppedByKyomi);
    assert!(fixture.startups().is_empty());
    drop(release_id);
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_release_stays_fenced_until_every_concurrent_delete_resolves() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let first = fixture.release(&session_id).await;
    let second = fixture.release(&session_id).await;
    drop(first);
    let still_fenced = fixture.restart(&session_id)
        .await
        .expect_err("another delete attempt still holds the fence");
    assert!(still_fenced.to_string().contains("stopped"), "{still_fenced}");
    assert!(fixture.startups().is_empty());

    drop(second);
    fixture.restart(&session_id)
        .await
        .expect("restart works once every failed attempt released its hold");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let _release_hold = fixture.release(&session_id).await;
    assert_tree_gone(pid).await;

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_committed_release_stays_terminal_until_a_new_chat_reopens_the_id() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let release_id = fixture.release(&session_id).await;
    fixture.commit_release(release_id).await;
    let restart = fixture.restart(&session_id)
        .await
        .expect_err("a committed delete keeps its fence terminal");
    assert!(restart.to_string().contains("stopped"), "{restart}");
    let auth = fixture.authenticate(&session_id, "test-login")
        .await
        .expect_err("a committed delete keeps its fence terminal");
    assert!(auth.to_string().contains("stopped"), "{auth}");
    assert!(fixture.startups().is_empty());

    fixture.host.reopen_for_new_chat(&session_id).await;
    fixture.restart(&session_id)
        .await
        .expect("restart works after a new chat reopens the id");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let _release_hold = fixture.release(&session_id).await;
    assert_tree_gone(pid).await;

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn reopening_a_reused_id_waits_for_an_in_flight_delete_to_finish() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let release_id = fixture.release(&session_id).await;
    let reopen_host = fixture.host.clone();
    let reopen_session = session_id.clone();
    let mut reopen =
        tokio::spawn(async move { reopen_host.reopen_for_new_chat(&reopen_session).await });
    tokio::time::timeout(Duration::from_millis(200), &mut reopen)
        .await
        .expect_err("reopen must wait while a delete still holds the release");

    fixture.commit_release(release_id).await;
    tokio::time::timeout(WAIT, reopen)
        .await
        .expect("reopen finishes after commit")
        .expect("reopen task");
    fixture.restart(&session_id)
        .await
        .expect("restart works once the delete committed and the id reopened");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let _release_hold = fixture.release(&session_id).await;
    assert_tree_gone(pid).await;

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_during_a_restart_start_stops_the_new_process_and_refuses_restart() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[("ACP_TEST_START_DELAY_MS", "1500")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let restart_host = fixture.host.clone();
    let session = prepared.session_id.clone();
    let identity = fixture.identity(&session).await;
    let restart = tokio::spawn(async move { restart_host.restart(&session, &identity).await });
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let _release_hold = fixture.release(&prepared.session_id).await;
    let error = tokio::time::timeout(WAIT, restart)
        .await
        .expect("restart finishes")
        .expect("task")
        .expect_err("release stops the restart");
    assert!(error.to_string().contains("stopped"), "{error}");
    assert_tree_gone(pid).await;
    assert_eq!(fixture.startups().len(), 1, "release must not let restart spawn again");

    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_with_an_idle_agent_and_queued_run_cancels_the_run_and_stops_the_agent() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "first answer"}]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let first = prepare_run(&fixture.db, &session_id, true, "first", &agent_id).await;
    assert_eq!(wait_run_state(&fixture.db, &first.run_id, WAIT).await, "completed");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let token = recorded_token(&fixture.record_dir);
    assert_eq!(
        fixture.host.resolve_chat_binding(&token).as_deref(),
        Some(session_id.as_str())
    );
    worker.stop().await;

    let second = prepare_run(&fixture.db, &session_id, false, "second", &agent_id).await;
    let _release_hold = fixture.release(&session_id).await;
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "cancelled"
    );
    assert_eq!(fixture.startups().len(), 1, "no agent started for the cancelled run");
    assert_eq!(fixture.host.resolve_chat_binding(&token), None);
    assert_tree_gone(pid).await;

    let worker = fixture.start_worker();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "cancelled"
    );
    assert_eq!(fixture.startups().len(), 1, "the queued run was never claimed");
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn release_cancels_the_running_and_queued_runs_and_never_starts_the_queued_agent() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let first = prepare_run(&fixture.db, &session_id, true, "first", &agent_id).await;
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let second = prepare_run(&fixture.db, &session_id, false, "second", &agent_id).await;
    let queued = kyomi_core::db_fetch_scalar!(
        &fixture.db,
        String,
        "SELECT state FROM conversation_runs WHERE run_id=$1",
        &second.run_id
    )
    .expect("queued run state");
    assert_eq!(queued, "queued");

    let _release_hold = fixture.release(&first.session_id).await;
    assert_eq!(
        wait_run_state(&fixture.db, &first.run_id, WAIT).await,
        "cancelled"
    );
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "cancelled"
    );
    assert_eq!(
        fixture.startups().len(),
        1,
        "the queued run must not start another agent"
    );
    assert_tree_gone(pid).await;

    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        fixture.startups().len(),
        1,
        "the worker must never claim the cancelled queued run"
    );
    assert_eq!(
        wait_run_state(&fixture.db, &second.run_id, WAIT).await,
        "cancelled"
    );
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn restart_while_running_is_refused() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];

    let error = fixture.restart(&prepared.session_id)
        .await
        .expect_err("restart is refused while the agent is answering");
    assert!(error.to_string().contains("still answering"), "{error}");
    assert!(alive(pid), "a refused restart must not stop the live agent");

    turn.abort();
    let _ = turn.await;
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn host_shutdown_stops_every_process() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_one = Uuid::new_v4().to_string();
    let prepared_one = prepare_run(&fixture.db, &session_one, true, "go", &agent_id).await;
    let turn_one = spawn_turn(&fixture, &agent_id, &prepared_one, "one");
    wait_ready(&mut fixture.frames).await;
    drain_frames(&mut fixture.frames);

    let session_two = Uuid::new_v4().to_string();
    let prepared_two = prepare_run(&fixture.db, &session_two, true, "go", &agent_id).await;
    let turn_two = spawn_turn(&fixture, &agent_id, &prepared_two, "two");
    wait_ready(&mut fixture.frames).await;
    let startups = fixture.wait_startups(2).await;
    assert_eq!(startups.len(), 2);
    for &pid in &startups {
        assert!(alive(pid));
    }

    let started = Instant::now();
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "shutdown stops processes directly, without the cancel-response wait: {:?}",
        started.elapsed()
    );
    for &pid in &startups {
        assert_tree_gone(pid).await;
    }
    for turn in [turn_one, turn_two] {
        let outcome = tokio::time::timeout(WAIT, turn)
            .await
            .expect("turn finishes")
            .expect("task")
            .expect_err("shutdown stopped the turn");
        assert_eq!(outcome.kind, LocalAgentErrorKind::StoppedByKyomi);
    }
}

#[tokio::test]
async fn host_shutdown_escalates_an_already_stopping_agent() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    turn.abort();
    let _ = turn.await;
    // The turn's guard has started the normal stop sequence, which waits up to
    // 5 s for the prompt response the hanging agent never sends.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "shutdown must escalate an already-stopping entry instead of waiting out the cancel window: {:?}",
        started.elapsed()
    );
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn shutdown_fence_refuses_new_turns_restart_and_sign_in() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    fixture.host.shutdown(Duration::from_secs(5)).await;

    let turn = local_turn(&fixture, &agent_id, &prepared, "hello");
    let failure = fixture
        .host
        .run_turn(turn)
        .await
        .expect_err("a shut-down host starts no turn");
    assert_eq!(failure.kind, LocalAgentErrorKind::StoppedByKyomi);
    let error = fixture.restart(&prepared.session_id)
        .await
        .expect_err("a shut-down host refuses restart");
    assert!(error.to_string().contains("shutting down"), "{error}");
    let error = fixture.authenticate(&prepared.session_id, "test-login")
        .await
        .expect_err("a shut-down host refuses sign-in");
    assert!(error.to_string().contains("shutting down"), "{error}");
    assert!(
        fixture.startups().is_empty(),
        "no agent may start after shutdown"
    );
}

#[tokio::test]
async fn selected_backend_follows_the_agents_file() {
    let fixture = HostFixture::new().await;
    assert_eq!(fixture.host.selected_backend(), ChatBackend::Kyomi);
    let agent_id = fixture.add_agent("Test Agent", json!([]), &[]);
    fixture
        .config
        .set_selected(&agent_id)
        .expect("select the custom agent");
    assert_eq!(
        fixture.host.selected_backend(),
        ChatBackend::LocalAgent(agent_id.clone())
    );
    fixture.config.set_selected("kyomi").expect("select Kyomi");
    assert_eq!(fixture.host.selected_backend(), ChatBackend::Kyomi);
}

#[tokio::test]
async fn binding_tokens_are_exact_256_bit_keys_and_are_never_logged() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[("ACP_TEST_AGENT_KEY", "agent-secret-env-value")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let logs = kyomi_test_tracing::capture_tracing();
    let turn = local_turn(&fixture, &agent_id, &prepared, "hello");
    fixture.host.run_turn(turn).await.expect("turn completes");
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));
    let token = recorded_token(&fixture.record_dir);
    assert_eq!(
        token.len(),
        43,
        "32 random bytes in unpadded base64url (256-bit token): {token:?}"
    );
    assert!(
        token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
        "{token:?}"
    );
    assert_eq!(
        fixture.host.resolve_chat_binding(&token).as_deref(),
        Some(prepared.session_id.as_str())
    );
    let last = token.chars().last().expect("last character");
    let replacement = if last == 'A' { 'B' } else { 'A' };
    let changed = format!("{}{replacement}", &token[..token.len() - 1]);
    assert_ne!(fixture.host.resolve_chat_binding(&changed), Some(prepared.session_id.clone()));
    assert_ne!(
        fixture
            .host
            .resolve_chat_binding(&format!("{token}0")),
        Some(prepared.session_id.clone())
    );
    assert_ne!(
        fixture
            .host
            .resolve_chat_binding(&token[..token.len() - 1]),
        Some(prepared.session_id.clone())
    );
    let events = logs.events();
    assert!(
        events.iter().any(|(_, line)| line.contains("session/new")),
        "capture must include connection events: {events:#?}"
    );
    for needle in [token.as_str(), "agent-secret-env-value"] {
        let leaks: Vec<_> = events.iter().filter(|(_, line)| line.contains(needle)).collect();
        assert!(leaks.is_empty(), "{needle:?} was logged: {leaks:#?}");
    }

    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_eq!(fixture.host.resolve_chat_binding(&token), None);
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn dropping_a_release_future_mid_stop_releases_its_hold() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &prepared, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    let identity = fixture.identity(&session_id).await;
    let release_host = fixture.host.clone();
    let release_session = session_id.clone();
    let result = tokio::time::timeout(
        Duration::from_millis(150),
        release_host.release(&release_session, &identity),
    )
    .await;
    assert!(
        result.is_err(),
        "release must still be waiting on the hanging agent's stop"
    );

    tokio::time::timeout(
        Duration::from_millis(500),
        fixture.host.reopen_for_new_chat(&session_id),
    )
    .await
    .expect("a cancelled release future must roll back its hold");
    let _ = turn.await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert_tree_gone(pid).await;
}

#[tokio::test]
async fn dropping_a_release_hold_clears_the_fence() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;

    let hold = fixture.release(&session_id).await;
    let refused = fixture.restart(&session_id)
        .await
        .expect_err("a held release blocks restart");
    assert!(refused.to_string().contains("stopped"), "{refused}");
    drop(hold);
    fixture.restart(&session_id)
        .await
        .expect("dropping the hold reopens the chat");
    let pid = fixture.wait_startups(1).await[0];
    let _cleanup = fixture.release(&session_id).await;
    assert_tree_gone(pid).await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn dropping_a_commit_future_clears_the_release_hold() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "done"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let identity = fixture.identity(&session_id).await;
    let hold = fixture
        .host
        .release(&session_id, &identity)
        .await
        .expect("release");
    let commit = fixture.host.commit_release(hold);
    drop(commit);

    fixture.restart(&session_id)
        .await
        .expect("cancelling commit_release must clear its hold");
    let pid = fixture.wait_startups(1).await[0];
    let _cleanup = fixture.release(&session_id).await;
    assert_tree_gone(pid).await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_stale_release_does_not_stop_a_new_chat_reusing_the_id() {
    let mut fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "ready"}, {"op": "hang"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "old chat", &agent_id).await;
    let old_identity = fixture.identity(&session_id).await;
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_messages WHERE session_id = $1",
        &session_id
    )
    .expect("delete old messages");
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .expect("delete old session");

    let new_run = prepare_run(&fixture.db, &session_id, true, "new chat", &agent_id).await;
    let turn = spawn_turn(&fixture, &agent_id, &new_run, "hello");
    wait_ready(&mut fixture.frames).await;
    let pid = fixture.wait_startups(1).await[0];
    assert!(alive(pid));

    let stale_hold = fixture
        .host
        .release(&session_id, &old_identity)
        .await
        .expect("stale release returns an inert hold");
    assert!(
        alive(pid),
        "a delayed release for the old row must not stop the new chat's agent"
    );
    turn.abort();
    let _ = turn.await;
    assert_tree_gone(pid).await;

    // While the stale hold is still around, the new chat remains usable.
    fixture.restart(&session_id)
        .await
        .expect("the stale release must not fence the new chat");
    let new_pid = fixture.wait_startups(2).await[1];
    assert!(alive(new_pid));
    let _cleanup = fixture.release(&session_id).await;
    assert_tree_gone(new_pid).await;
    drop(stale_hold);
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_stale_restart_or_sign_in_identity_does_not_start_a_reused_chats_agent() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "never"}]),
        &[],
    );
    let session_id = Uuid::new_v4().to_string();
    prepare_run(&fixture.db, &session_id, true, "old chat", &agent_id).await;
    let old_identity = fixture.identity(&session_id).await;
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_messages WHERE session_id = $1",
        &session_id
    )
    .expect("delete old messages");
    kyomi_core::db_execute!(
        &fixture.db,
        "DELETE FROM chat_sessions WHERE session_id = $1",
        &session_id
    )
    .expect("delete old session");
    prepare_run(&fixture.db, &session_id, true, "new chat", &agent_id).await;

    let restart = fixture
        .host
        .restart(&session_id, &old_identity)
        .await
        .expect_err("a restart bound to the old row must be refused");
    assert!(restart.to_string().contains("changed"), "{restart}");
    let auth = fixture
        .host
        .authenticate(&session_id, &old_identity, "test-login")
        .await
        .expect_err("a sign-in bound to the old row must be refused");
    assert!(auth.to_string().contains("changed"), "{auth}");
    assert!(fixture.startups().is_empty());
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_prompt_that_needs_a_sign_in_offers_it_and_the_next_message_is_answered() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent(
        "Test Agent",
        json!([{"op": "chunk", "text": "after sign in"}]),
        &[("ACP_TEST_PROMPT_AUTH_REQUIRED", "1")],
    );
    let session_id = Uuid::new_v4().to_string();
    let prepared = prepare_run(&fixture.db, &session_id, true, "go", &agent_id).await;
    let failure = spawn_turn(&fixture, &agent_id, &prepared, "hello")
        .await
        .expect("task")
        .expect_err("the agent is signed out");
    assert_eq!(failure.message, "Sign in to Test Agent");
    let LocalAgentErrorKind::AuthRequired { methods } = failure.kind else {
        panic!("expected a sign-in error, got {:?}", failure.kind);
    };
    assert_eq!(methods[0].id, "test-login");

    let session = prepared.session_id.clone();
    fixture
        .host
        .authenticate(&session, &fixture.identity(&session).await, "test-login")
        .await
        .expect("sign in");
    std::fs::remove_file(fixture.record_dir.join("prompt.json")).expect("forget the first prompt");
    // A run of the same chat, as the next message makes one.
    let next = prepare_run(&fixture.db, &session, false, "again", &agent_id).await;
    let result = spawn_turn(&fixture, &agent_id, &next, "again")
        .await
        .expect("task")
        .expect("answered");
    assert_eq!(result.content, "after sign in");
    assert_eq!(fixture.startups().len(), 1, "the same process");
    let prompt = crate::host_support::recorded(&fixture.record_dir, "prompt.json").expect("prompt");
    assert_eq!(
        prompt["prompt"].as_array().expect("blocks").len(),
        2,
        "the agent never took the first prompt, so it gets the instructions again: {prompt}"
    );

    fixture.host.shutdown(Duration::from_secs(5)).await;
}
