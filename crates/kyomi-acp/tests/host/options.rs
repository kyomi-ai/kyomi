// SPDX-License-Identifier: AGPL-3.0-or-later

//! A chat's model and effort on its local agent (KYO-1043, design §4.8), through
//! the host and the real durable chat worker.

use std::sync::Arc;
use std::time::Duration;

use crate::host_support::{
    HostFixture, USER_ID, WAIT, WORKSPACE_ID, Worker, assistant_message, prepare_run_with,
    wait_frames, wait_run_state, wait_until,
};
use kyomi_agent::local_agent::{AgentOptionsRequest, LocalAgentHost};
use kyomi_auth::chat_service;
use kyomi_core::MessageType;
use kyomi_types::local_agent::{
    AgentChoices, AgentChoicesFor, AgentOptionKind, AgentOptionValue, AgentOptionsState,
    AgentOptionsView, LocalAgentOptionsEvent,
};
use serde_json::{Value, json};
use uuid::Uuid;

/// Two grouped models with different effort levels, and one without any.
fn models() -> Value {
    json!({
        "models": [
            {"value": "big", "name": "Big", "group": "Acme", "efforts": ["low", "high"]},
            {"value": "wide", "name": "Wide", "group": "Acme", "efforts": ["medium", "max"]},
            {"value": "small", "name": "Small", "group": "Other",
             "notice": ["Auto mode ", "unavailable"]}
        ]
    })
}

fn say_options() -> Value {
    json!([{ "op": "say_options" }])
}

fn add_agent(fixture: &HostFixture, script: Value, options: Value, extra: &[(&str, &str)]) -> String {
    let options = options.to_string();
    let mut env = vec![("ACP_TEST_OPTIONS", options.as_str())];
    env.extend_from_slice(extra);
    fixture.add_agent("Test Agent", script, &env)
}

fn request(session_id: &str, agent_id: &str, held: AgentChoices) -> AgentOptionsRequest {
    AgentOptionsRequest {
        session_id: session_id.to_string(),
        user_id: USER_ID.to_string(),
        workspace_id: WORKSPACE_ID.to_string(),
        agent_id: agent_id.to_string(),
        held,
    }
}

async fn options(fixture: &HostFixture, session_id: &str, agent_id: &str) -> AgentOptionsView {
    fixture
        .host
        .agent_options(request(session_id, agent_id, AgentChoices::default()), false)
        .await
        .expect("agent options")
}

async fn set(
    fixture: &HostFixture,
    session_id: &str,
    agent_id: &str,
    held: AgentChoices,
    kind: AgentOptionKind,
    value: &str,
) -> AgentOptionsView {
    fixture
        .host
        .set_agent_option(request(session_id, agent_id, held), kind, value.to_string())
        .await
        .expect("set agent option")
}

fn live(view: AgentOptionsView) -> (AgentOptionsState, Option<String>) {
    match view {
        AgentOptionsView::Live { options, message } => (options, message),
        other => panic!("expected a live view, got {other:?}"),
    }
}

fn in_use(state: &AgentOptionsState) -> (String, Option<String>) {
    (
        state.model.as_ref().expect("model").current.value.clone(),
        state.effort.as_ref().map(|effort| effort.current.value.clone()),
    )
}

fn pick(value: &str) -> Option<AgentOptionValue> {
    Some(AgentOptionValue {
        value: value.to_string(),
        name: value.to_string(),
    })
}

fn sent(agent_id: &str, model: Option<&str>, effort: Option<&str>) -> AgentChoicesFor {
    AgentChoicesFor {
        agent_id: agent_id.to_string(),
        choices: AgentChoices {
            model: model.and_then(pick),
            effort: effort.and_then(pick),
        },
    }
}

async fn stored(fixture: &HostFixture, session_id: &str) -> Option<(Option<String>, Option<String>)> {
    chat_service::get_agent_options(&fixture.db, session_id)
        .await
        .expect("read agent options")
        .map(|choices| {
            (
                choices.model.map(|model| model.value),
                choices.effort.map(|effort| effort.value),
            )
        })
}

fn both(model: &str, effort: &str) -> Option<(Option<String>, Option<String>)> {
    Some((Some(model.to_string()), Some(effort.to_string())))
}

/// Sends one message and returns the run's end state and the answer.
async fn turn(
    fixture: &HostFixture,
    agent_id: &str,
    session_id: &str,
    is_new_session: bool,
    choices: Option<&AgentChoicesFor>,
) -> (String, String) {
    let prepared = prepare_run_with(
        &fixture.db,
        session_id,
        is_new_session,
        "hello",
        agent_id,
        choices,
    )
    .await;
    let state = wait_run_state(&fixture.db, &prepared.run_id, WAIT).await;
    let message =
        assistant_message(&fixture.db, session_id, &prepared.assistant_message_id).await;
    (state, message.content)
}

async fn finish(fixture: &HostFixture, worker: Worker) {
    worker.stop().await;
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

fn prompts(fixture: &HostFixture) -> bool {
    fixture.record_dir.join("prompt.json").exists()
}

#[tokio::test]
async fn both_can_be_chosen_before_the_first_message_and_the_same_process_answers() {
    let fixture = HostFixture::new().await;
    let agent_id = add_agent(&fixture, say_options(), models(), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();

    let (state, message) = live(options(&fixture, &session_id, &agent_id).await);
    assert_eq!(message, None);
    assert_eq!(in_use(&state), ("big".into(), Some("low".into())));
    assert!(!prompts(&fixture), "preparing sends no prompt");

    let (state, _) = live(
        set(&fixture, &session_id, &agent_id, state.choices(), AgentOptionKind::Model, "wide").await,
    );
    assert_eq!(in_use(&state), ("wide".into(), Some("medium".into())));
    let (state, _) = live(
        set(&fixture, &session_id, &agent_id, state.choices(), AgentOptionKind::Effort, "max").await,
    );
    assert_eq!(in_use(&state), ("wide".into(), Some("max".into())));

    let held = AgentChoicesFor {
        agent_id: agent_id.clone(),
        choices: state.choices(),
    };
    let (run, answer) = turn(&fixture, &agent_id, &session_id, true, Some(&held)).await;
    assert_eq!(run, "completed");
    assert_eq!(answer, "options:wide:max");
    assert_eq!(fixture.startups().len(), 1);
    assert_eq!(stored(&fixture, &session_id).await, both("wide", "max"));
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn choices_change_between_messages_and_survive_restart_and_a_new_host() {
    let fixture = HostFixture::new().await;
    let agent_id = add_agent(&fixture, say_options(), models(), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (_, first) = turn(&fixture, &agent_id, &session_id, true, None).await;
    assert_eq!(first, "options:big:low");
    assert_eq!(stored(&fixture, &session_id).await, both("big", "low"));

    set(&fixture, &session_id, &agent_id, AgentChoices::default(), AgentOptionKind::Effort, "high").await;
    assert_eq!(stored(&fixture, &session_id).await, both("big", "high"));
    let (_, second) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(second, "options:big:high");

    fixture.restart(&session_id).await.expect("restart");
    let (state, _) = live(options(&fixture, &session_id, &agent_id).await);
    assert_eq!(in_use(&state), ("big".into(), Some("high".into())));
    let (_, third) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(third, "options:big:high");
    finish(&fixture, worker).await;

    // The app is reopened: the stored names are shown without starting an agent,
    // and the next session gets the same values.
    let starts = fixture.startups().len();
    let fixture = fixture.reopened();
    match options(&fixture, &session_id, &agent_id).await {
        AgentOptionsView::Stored { choices } => {
            assert_eq!(choices.effort.map(|e| e.name).as_deref(), Some("High"));
        }
        other => panic!("expected the stored names, got {other:?}"),
    }
    assert_eq!(fixture.startups().len(), starts);
    let worker = fixture.start_worker();
    let (_, fourth) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(fourth, "options:big:high");
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_change_the_agent_makes_itself_is_shown_and_stored() {
    let mut fixture = HostFixture::new().await;
    let script = json!([{ "op": "change_options", "model": "wide", "effort": "max" }]);
    let agent_id = add_agent(&fixture, script, models(), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (run, _) = turn(&fixture, &agent_id, &session_id, true, None).await;
    assert_eq!(run, "completed");

    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames
            .iter()
            .filter(|frame| frame.message_type == MessageType::LocalAgentOptions)
            .filter_map(|frame| {
                serde_json::from_value::<LocalAgentOptionsEvent>(frame.data.clone()?).ok()
            })
            .any(|event| {
                event.session_id == session_id
                    && matches!(&event.view, AgentOptionsView::Live { options, .. }
                        if in_use(options) == ("wide".into(), Some("max".into())))
            })
    })
    .await;
    let db = fixture.db.clone();
    let session = session_id.clone();
    let deadline = std::time::Instant::now() + WAIT;
    while chat_service::get_agent_options(&db, &session)
        .await
        .expect("read")
        .and_then(|choices| choices.model)
        .is_none_or(|model| model.value != "wide")
    {
        assert!(std::time::Instant::now() < deadline, "the change was not stored");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_rejected_value_is_reported_and_what_is_in_use_stays() {
    let fixture = HostFixture::new().await;
    let mut script = models();
    script["rejected"] = json!(["wide"]);
    let agent_id = add_agent(&fixture, say_options(), script, &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    turn(&fixture, &agent_id, &session_id, true, None).await;

    let (state, message) = live(
        set(&fixture, &session_id, &agent_id, AgentChoices::default(), AgentOptionKind::Model, "wide").await,
    );
    assert!(message.expect("the agent's error").contains("wide is not available"));
    assert_eq!(in_use(&state).0, "big");
    assert_eq!(stored(&fixture, &session_id).await, both("big", "low"));

    // A send carrying a value the agent refuses fails with its message, and so
    // does every later one, until the user picks.
    let carried = sent(&agent_id, Some("wide"), None);
    let (run, _) = turn(&fixture, &agent_id, &session_id, false, Some(&carried)).await;
    assert_eq!(run, "failed");
    let (run, _) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(run, "failed");

    set(&fixture, &session_id, &agent_id, AgentChoices::default(), AgentOptionKind::Model, "big").await;
    let (run, answer) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!((run.as_str(), answer.as_str()), ("completed", "options:big:low"));
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn an_agent_without_the_options_is_recorded_and_not_started_again_to_be_viewed() {
    let fixture = HostFixture::new().await;
    let agent_id = fixture.add_agent("Plain Agent", json!([]), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    turn(&fixture, &agent_id, &session_id, true, None).await;
    assert_eq!(stored(&fixture, &session_id).await, Some((None, None)));
    finish(&fixture, worker).await;

    let fixture = fixture.reopened();
    let starts = fixture.startups().len();
    assert_eq!(
        options(&fixture, &session_id, &agent_id).await,
        AgentOptionsView::Stored {
            choices: AgentChoices::default()
        }
    );
    assert_eq!(fixture.startups().len(), starts);
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn preparing_another_chat_replaces_the_unused_process_and_its_work_directory() {
    let fixture = HostFixture::new().await;
    let agent_id = add_agent(&fixture, say_options(), models(), &[]);
    let first = Uuid::new_v4().to_string();
    let second = Uuid::new_v4().to_string();

    live(options(&fixture, &first, &agent_id).await);
    let first_pid = fixture.startups()[0];
    let first_dir = fixture.work_dir(&first);
    assert!(first_dir.is_dir());

    live(options(&fixture, &second, &agent_id).await);
    wait_until("the first process to be replaced", || {
        !crate::host_support::alive(first_pid)
    })
    .await;
    wait_until("its work directory to be removed", || !first_dir.exists()).await;
    assert!(fixture.work_dir(&second).is_dir());

    fixture.host.shutdown(Duration::from_secs(5)).await;
    assert!(!fixture.work_dir(&second).exists());
}

async fn send_while_waiting(extra: &[(&str, &str)], set_first: bool) {
    let fixture = Arc::new(HostFixture::new().await);
    let mut script = models();
    if set_first {
        script["set_delay_ms"] = json!(1500);
    }
    let agent_id = add_agent(&fixture, say_options(), script, extra);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    if set_first {
        live(options(&fixture, &session_id, &agent_id).await);
    }

    let waiting = {
        let fixture = Arc::clone(&fixture);
        let (session_id, agent_id) = (session_id.clone(), agent_id.clone());
        tokio::spawn(async move {
            if set_first {
                set(&fixture, &session_id, &agent_id, AgentChoices::default(), AgentOptionKind::Model, "wide").await
            } else {
                options(&fixture, &session_id, &agent_id).await
            }
        })
    };
    wait_until("the agent to be starting or asked", || {
        if set_first {
            fixture.record_dir.join("set_options.log").exists()
        } else {
            !fixture.startups().is_empty()
        }
    })
    .await;

    let carried = sent(&agent_id, Some("wide"), None);
    let (run, answer) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(run, "completed");
    assert_eq!(answer, "options:wide:medium");
    assert_eq!(fixture.startups().len(), 1);
    waiting.await.expect("the waiting request");
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_message_sent_while_the_agent_is_being_prepared_waits_and_gets_the_pick() {
    send_while_waiting(&[("ACP_TEST_START_DELAY_MS", "1500")], false).await;
}

#[tokio::test]
async fn a_message_sent_while_a_set_is_unanswered_waits_and_gets_the_pick() {
    send_while_waiting(&[], true).await;
}

#[tokio::test]
async fn stop_works_on_a_message_waiting_for_the_agent_to_be_prepared() {
    let fixture = Arc::new(HostFixture::new().await);
    let agent_id = add_agent(
        &fixture,
        say_options(),
        models(),
        &[("ACP_TEST_START_DELAY_MS", "60000")],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let preparing = {
        let fixture = Arc::clone(&fixture);
        let (session_id, agent_id) = (session_id.clone(), agent_id.clone());
        tokio::spawn(async move { options(&fixture, &session_id, &agent_id).await })
    };
    wait_until("the agent to be starting", || !fixture.startups().is_empty()).await;
    let pid = fixture.startups()[0];

    let prepared =
        prepare_run_with(&fixture.db, &session_id, true, "hello", &agent_id, None).await;
    fixture.wait_running(&prepared.run_id).await;
    // Stop stops the preparing agent once the message has joined it; a running
    // run may not have got that far.
    wait_until("the message to join the preparation", || {
        fixture.host.turn_joined_preparation(&session_id)
    })
    .await;
    fixture.cancel(&session_id, &prepared.run_id).await;
    assert_eq!(wait_run_state(&fixture.db, &prepared.run_id, WAIT).await, "cancelled");
    wait_until("the starting agent to be stopped", || {
        !crate::host_support::alive(pid)
    })
    .await;
    assert!(!prompts(&fixture));
    assert!(matches!(
        preparing.await.expect("prepare"),
        AgentOptionsView::Failed { .. }
    ));
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn text_outside_a_turn_is_a_notice_and_never_part_of_the_answer() {
    let mut fixture = HostFixture::new().await;
    let agent_id = add_agent(
        &fixture,
        json!([{ "op": "chunk", "text": "the answer" }]),
        models(),
        &[],
    );
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, _) = live(options(&fixture, &session_id, &agent_id).await);
    set(&fixture, &session_id, &agent_id, state.choices(), AgentOptionKind::Model, "small").await;

    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|frame| {
            frame.message_type == MessageType::LocalAgentOptions
                && frame
                    .data
                    .as_ref()
                    .is_some_and(|data| data["view"]["message"] == "Auto mode unavailable")
        })
    })
    .await;
    // A second pick that sends the same notice replaces the line: nothing was
    // prompted in between, and the two are still separate notices.
    let held = state.choices();
    let (big, _) =
        live(set(&fixture, &session_id, &agent_id, held, AgentOptionKind::Model, "big").await);
    while fixture.frames.try_recv().is_ok() {}
    set(&fixture, &session_id, &agent_id, big.choices(), AgentOptionKind::Model, "small").await;
    let mut line = String::new();
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames
            .iter()
            .filter(|frame| frame.message_type == MessageType::LocalAgentOptions)
            .filter_map(|frame| frame.data.as_ref()?["view"]["message"].as_str())
            .any(|message| {
                line = message.to_string();
                message.ends_with("unavailable")
            })
    })
    .await;
    assert_eq!(line, "Auto mode unavailable");

    let carried = sent(&agent_id, Some("small"), None);
    let (_, answer) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(answer, "the answer");
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_turn_after_a_crash_gets_the_chosen_values() {
    let fixture = HostFixture::new().await;
    let agent_id = add_agent(&fixture, say_options(), models(), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let carried = sent(&agent_id, Some("wide"), Some("max"));
    let (_, first) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(first, "options:wide:max");

    let pid = fixture.startups()[0];
    let killed = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .expect("kill the agent");
    assert!(killed.success());
    wait_until("the crashed agent to be gone", || !crate::host_support::alive(pid)).await;

    let (run, answer) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!((run.as_str(), answer.as_str()), ("completed", "options:wide:max"));
    assert_eq!(fixture.startups().len(), 2);
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn options_a_later_session_offers_appear_on_a_chat_recorded_with_none() {
    let mut fixture = HostFixture::new().await;
    let agent_id = add_agent(&fixture, say_options(), models(), &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    turn(&fixture, &agent_id, &session_id, true, None).await;
    // The chat as an earlier session, which offered nothing, left it.
    chat_service::set_agent_options(&fixture.db, &session_id, &agent_id, &AgentChoices::default())
        .await
        .expect("record none");
    fixture.restart(&session_id).await.expect("restart");
    while fixture.frames.try_recv().is_ok() {}

    turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(stored(&fixture, &session_id).await, both("big", "low"));
    wait_frames(&mut fixture.frames, WAIT, |frames| {
        frames.iter().any(|frame| {
            frame.message_type == MessageType::LocalAgentOptions
                && frame
                    .data
                    .as_ref()
                    .is_some_and(|data| data["view"]["options"]["model"]["current"]["name"] == "Big")
        })
    })
    .await;
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn restart_while_a_set_is_unanswered_is_not_reported_as_a_failure_of_the_agent() {
    let fixture = Arc::new(HostFixture::new().await);
    let mut script = models();
    script["set_delay_ms"] = json!(60_000);
    let agent_id = add_agent(&fixture, say_options(), script, &[]);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    // The chat has a row, which Restart needs.
    turn(&fixture, &agent_id, &session_id, true, None).await;
    let setting = {
        let fixture = Arc::clone(&fixture);
        let (session_id, agent_id) = (session_id.clone(), agent_id.clone());
        tokio::spawn(async move {
            fixture
                .host
                .set_agent_option(
                    request(&session_id, &agent_id, AgentChoices::default()),
                    AgentOptionKind::Model,
                    "wide".to_string(),
                )
                .await
        })
    };
    wait_until("the agent to be asked", || {
        fixture.record_dir.join("set_options.log").exists()
    })
    .await;
    fixture.restart(&session_id).await.expect("restart");

    let result = setting.await.expect("the set");
    assert!(
        matches!(result, Err(kyomi_core::Error::ServiceUnavailable(_))),
        "{result:?}"
    );
    finish(&fixture, worker).await;
}

/// An agent whose only sign-in is a terminal command, signed in once the returned
/// file exists when a process starts.
fn terminal_sign_in_agent(
    fixture: &HostFixture,
    refusal: &str,
    script: Value,
) -> (String, std::path::PathBuf) {
    let signed_in = fixture.record_dir.join("signed-in");
    let path = signed_in.to_string_lossy().into_owned();
    let agent_id = add_agent(
        fixture,
        script,
        models(),
        &[
            (refusal, "1"),
            ("ACP_TEST_TERMINAL_AUTH", "1"),
            ("ACP_TEST_SIGNED_IN_FILE", path.as_str()),
        ],
    );
    (agent_id, signed_in)
}

async fn wait_gone(pid: u32) {
    wait_until("the signed-out agent to be stopped", || !crate::host_support::alive(pid)).await;
}

#[tokio::test]
async fn a_terminal_sign_in_at_the_prompt_answers_the_next_message_in_a_fresh_process() {
    let fixture = HostFixture::new().await;
    let script = json!([{ "op": "chunk", "text": "after sign in" }]);
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_PROMPT_AUTH_REQUIRED", script);
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, message) = turn(&fixture, &agent_id, &session_id, true, None).await;
    assert_eq!(state, "failed");
    assert!(message.contains("Sign in to Test Agent"), "{message}");
    wait_gone(fixture.startups()[0]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, answer) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!((state.as_str(), answer.as_str()), ("completed", "after sign in"));
    assert_eq!(fixture.startups().len(), 2);
    let prompt = crate::host_support::recorded(&fixture.record_dir, "prompt.json").expect("prompt");
    let blocks = prompt["prompt"].as_array().expect("blocks");
    assert_eq!(blocks.len(), 3, "instructions, history and the message: {blocks:?}");
    assert!(
        blocks[1]["text"].as_str().is_some_and(|text| text.starts_with("User: hello")),
        "{blocks:?}"
    );
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_terminal_sign_in_asked_while_applying_a_pick_applies_it_to_the_fresh_process() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_PROMPT_AUTH_REQUIRED", say_options());
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let carried = sent(&agent_id, Some("wide"), Some("max"));
    let (state, message) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(state, "failed");
    assert!(message.contains("Sign in to Test Agent"), "{message}");
    wait_gone(fixture.startups()[0]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, answer) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!((state.as_str(), answer.as_str()), ("completed", "options:wide:max"));
    assert_eq!(fixture.startups().len(), 2);
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_terminal_sign_in_asked_by_a_pick_stops_the_process_and_the_next_pick_is_taken() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_PROMPT_AUTH_REQUIRED", say_options());
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, _) = live(options(&fixture, &session_id, &agent_id).await);
    let held = state.choices();
    let (_, message) = live(
        set(&fixture, &session_id, &agent_id, held.clone(), AgentOptionKind::Model, "small").await,
    );
    assert!(
        message.as_deref().is_some_and(|message| message.contains("Sign in to Test Agent")),
        "{message:?}"
    );
    wait_gone(fixture.startups()[0]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, message) = live(
        set(&fixture, &session_id, &agent_id, held, AgentOptionKind::Model, "small").await,
    );
    assert_eq!((in_use(&state).0.as_str(), message), ("small", None));
    assert_eq!(fixture.startups().len(), 2);
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_terminal_sign_in_asked_for_a_session_starts_a_fresh_process_next() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_AUTH_REQUIRED", say_options());
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let (state, message) = turn(&fixture, &agent_id, &session_id, true, None).await;
    assert_eq!(state, "failed");
    assert!(message.contains("Sign in to Test Agent"), "{message}");
    wait_gone(fixture.startups()[0]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, _) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!(state, "completed");
    assert_eq!(fixture.startups().len(), 2);
    finish(&fixture, worker).await;
}

#[tokio::test]
async fn a_restart_that_finds_the_agent_signed_out_leaves_no_process_behind() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_PROMPT_AUTH_REQUIRED", say_options());
    std::fs::write(&signed_in, "").expect("signed in");
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let carried = sent(&agent_id, Some("wide"), Some("max"));
    let (state, _) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(state, "completed");

    std::fs::remove_file(&signed_in).expect("signed out");
    fixture.restart(&session_id).await.expect("restart");
    wait_gone(fixture.startups()[1]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, answer) = turn(&fixture, &agent_id, &session_id, false, None).await;
    assert_eq!((state.as_str(), answer.as_str()), ("completed", "options:wide:max"));
    assert_eq!(fixture.startups().len(), 3);
    finish(&fixture, worker).await;
}

async fn open_control(fixture: &HostFixture, session_id: &str, agent_id: &str) -> AgentOptionsView {
    fixture
        .host
        .agent_options(request(session_id, agent_id, AgentChoices::default()), true)
        .await
        .expect("open the control")
}

#[tokio::test]
async fn a_terminal_sign_in_asked_when_the_control_opens_leaves_no_process_behind() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_AUTH_REQUIRED", say_options());
    let session_id = Uuid::new_v4().to_string();
    let AgentOptionsView::Failed { message } =
        open_control(&fixture, &session_id, &agent_id).await
    else {
        panic!("a signed-out agent offers no options");
    };
    assert_eq!(message, "Sign in to Test Agent");
    wait_gone(fixture.startups()[0]).await;

    std::fs::write(&signed_in, "").expect("sign in");
    let (state, _) = live(open_control(&fixture, &session_id, &agent_id).await);
    assert_eq!(in_use(&state).0, "big");
    assert_eq!(fixture.startups().len(), 2);
    fixture.host.shutdown(Duration::from_secs(5)).await;
}

#[tokio::test]
async fn a_terminal_sign_in_asked_for_a_stored_value_when_the_control_opens_stops_the_process() {
    let fixture = HostFixture::new().await;
    let (agent_id, signed_in) =
        terminal_sign_in_agent(&fixture, "ACP_TEST_PROMPT_AUTH_REQUIRED", say_options());
    std::fs::write(&signed_in, "").expect("signed in");
    let worker = fixture.start_worker();
    let session_id = Uuid::new_v4().to_string();
    let carried = sent(&agent_id, Some("wide"), Some("max"));
    let (state, _) = turn(&fixture, &agent_id, &session_id, true, Some(&carried)).await;
    assert_eq!(state, "completed");
    let first = fixture.startups()[0];
    let killed = std::process::Command::new("kill")
        .args(["-9", &first.to_string()])
        .status()
        .expect("kill the agent");
    assert!(killed.success());
    wait_gone(first).await;

    std::fs::remove_file(&signed_in).expect("signed out");
    let AgentOptionsView::Failed { message } =
        open_control(&fixture, &session_id, &agent_id).await
    else {
        panic!("the stored value was refused");
    };
    assert_eq!(message, "Sign in to Test Agent");
    wait_gone(fixture.startups()[1]).await;
    assert_eq!(stored(&fixture, &session_id).await, both("wide", "max"));
    finish(&fixture, worker).await;
}
