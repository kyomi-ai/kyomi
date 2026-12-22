// SPDX-License-Identifier: AGPL-3.0-or-later

//! `AcpConnection` against a real ACP agent process over real stdio: the test agent in
//! `tests/bin/acp_test_agent.rs`, built on the SDK's `Agent.v1()` role except for the
//! raw-JSON-RPC answer that tests a protocol-version mismatch. Unix only, like the
//! process tests (they check for leftover processes with `kill(pid, 0)`).
//!
//! The bridge and MCP-binding end-to-end test belongs to KYO-1010.
#![cfg(unix)]

mod acp_agent;

use std::path::Path;
use std::time::Duration;

use acp_agent::procs::{alive, group_is_empty, wait_until};
use acp_agent::{Harness, stop_and_check};
use kyomi_acp::connection::schema::{
    AuthMethod, ContentBlock, EnvVariable, McpServer, McpServerStdio, SessionId, SessionUpdate,
    StopReason, TextContent, ToolCallStatus,
};
use kyomi_acp::connection::{
    AcpConnection, ConnectionError, PermissionRequest, PermissionStream, SessionEvent,
    UpdateStream,
};
use kyomi_acp::options::options_state;
use kyomi_acp::process::AgentProcess;
use serde_json::{Value, json};

const GRACE: Duration = Duration::from_millis(300);

/// A started agent, its connection and what the test needs to prove nothing is left.
struct Running {
    harness: Harness,
    process: AgentProcess,
    connection: AcpConnection,
    updates: UpdateStream,
    permissions: PermissionStream,
}

impl Running {
    async fn start(script: Value) -> Self {
        Self::start_with(script, &[]).await
    }

    async fn start_with(script: Value, extra: &[(&str, &str)]) -> Self {
        let harness = Harness::new();
        let mut process = harness.test_agent("chat-1", &script, extra).await;
        let mut connection = AcpConnection::start(&mut process)
            .await
            .expect("the handshake succeeds");
        let updates = connection.take_updates().expect("updates");
        let permissions = connection.take_permissions().expect("permissions");
        Self {
            harness,
            process,
            connection,
            updates,
            permissions,
        }
    }

    async fn session(&self) -> SessionId {
        self.connection
            .new_session(&self.harness.root, Vec::new())
            .await
            .expect("session/new")
            .session_id
    }

    /// Everything the agent has sent so far, as text and in order.
    fn drain_updates(&mut self) -> Vec<SessionUpdate> {
        let mut seen = Vec::new();
        while let Ok(notification) = self.updates.try_recv() {
            seen.push(notification.update);
        }
        seen
    }

    /// Closes the connection, stops the process and proves that no process of its tree
    /// is left.
    async fn finish(self) {
        let Self {
            process,
            connection,
            ..
        } = self;
        connection.close().await;
        stop_and_check(process).await;
    }
}

fn text(content: &str) -> Vec<ContentBlock> {
    vec![ContentBlock::Text(TextContent::new(content))]
}

fn message_text(update: &SessionUpdate) -> Option<&str> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        },
        _ => None,
    }
}

#[tokio::test]
async fn the_handshake_sends_kyomis_identity_and_auth_terminal_capability() {
    let dir = tempfile::tempdir().expect("dir");
    let record = dir.path().to_str().expect("utf-8 path");
    let running = Running::start_with(json!([]), &[("ACP_TEST_RECORD_DIR", record)]).await;

    let initialize: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join("initialize.json")).expect("initialize.json"),
    )
    .expect("json");
    assert_eq!(initialize["protocolVersion"], 1);
    assert_eq!(initialize["clientInfo"]["name"], "kyomi");
    assert_eq!(initialize["clientInfo"]["title"], "Kyomi");
    assert!(
        initialize["clientInfo"]["version"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    // No fs, no terminal, no elicitation, no plan, no session extras; only
    // auth.terminal is advertised so agents report their own terminal sign-in
    // methods for display (design §3.5, KYO-1029).
    assert_eq!(
        initialize["clientCapabilities"],
        json!({
            "fs": { "readTextFile": false, "writeTextFile": false },
            "terminal": false,
            "auth": { "terminal": true }
        })
    );
    assert_eq!(running.connection.agent().agent_info.as_ref().expect("info").name, "acp-test-agent");
    running.finish().await;
}

#[tokio::test]
async fn another_protocol_version_is_a_mismatch_error() {
    // The SDK's agent role never answers with another version, so for these two cases
    // the test agent writes the `initialize` answer by hand.
    for version in [0_u16, 2] {
        let harness = Harness::new();
        let mut process = harness
            .test_agent(
                "chat-1",
                &json!([]),
                &[("ACP_TEST_PROTOCOL_VERSION", &version.to_string())],
            )
            .await;
        let error = AcpConnection::start(&mut process)
            .await
            .err()
            .expect("the handshake fails");
        assert!(
            matches!(error, ConnectionError::ProtocolMismatch { agent } if agent == version),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!("the agent speaks ACP version {version}; Kyomi supports version 1")
        );
        stop_and_check(process).await;
    }
}

#[tokio::test]
async fn the_stdio_can_be_taken_only_once() {
    let mut running = Running::start(json!([])).await;
    let error = AcpConnection::start(&mut running.process)
        .await
        .err()
        .expect("the second start fails");
    assert!(matches!(error, ConnectionError::StdioTaken), "{error:?}");
    running.finish().await;
}

#[tokio::test]
async fn a_new_session_carries_the_cwd_and_the_mcp_servers() {
    let dir = tempfile::tempdir().expect("dir");
    let record = dir.path().to_str().expect("utf-8 path");
    let running = Running::start_with(json!([]), &[("ACP_TEST_RECORD_DIR", record)]).await;

    let entry = McpServer::Stdio(
        McpServerStdio::new("kyomi", "/opt/kyomi/bridge")
            .args(vec!["--stdio".to_string()])
            .env(vec![EnvVariable::new("KYOMI_BINDING", "token-1")]),
    );
    let cwd = Path::new("/work/chat-1");
    let response = running
        .connection
        .new_session(cwd, vec![entry])
        .await
        .expect("session/new");
    assert_eq!(response.session_id.0.as_ref(), "test-session-0");

    let sent = recorded_in(dir.path(), "session_new.json");
    assert_eq!(sent["cwd"], "/work/chat-1");
    assert_eq!(
        sent["mcpServers"],
        json!([{
            "name": "kyomi",
            "command": "/opt/kyomi/bridge",
            "args": ["--stdio"],
            "env": [{ "name": "KYOMI_BINDING", "value": "token-1" }]
        }])
    );
    running.finish().await;
}

fn recorded_in(dir: &Path, name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join(name)).expect("recorded request"))
        .expect("recorded JSON")
}

#[tokio::test]
async fn a_prompt_returns_each_stop_reason() {
    for (name, expected) in [
        ("end_turn", StopReason::EndTurn),
        ("max_tokens", StopReason::MaxTokens),
        ("max_turn_requests", StopReason::MaxTurnRequests),
        ("refusal", StopReason::Refusal),
        ("cancelled", StopReason::Cancelled),
    ] {
        let running = Running::start(json!([{ "op": "stop", "reason": name }])).await;
        let session = running.session().await;
        let reason = running
            .connection
            .prompt(&session, text("hello"))
            .await
            .expect("prompt");
        assert_eq!(reason, expected, "stop reason {name}");
        running.finish().await;
    }
}

#[tokio::test]
async fn a_script_that_runs_off_the_end_stops_with_end_turn() {
    let running = Running::start(json!([])).await;
    let session = running.session().await;
    let reason = running
        .connection
        .prompt(&session, text("hello"))
        .await
        .expect("prompt");
    assert_eq!(reason, StopReason::EndTurn);
    running.finish().await;
}

#[tokio::test]
async fn updates_arrive_in_order_and_typed() {
    let mut running = Running::start(json!([
        { "op": "thought", "text": "thinking" },
        { "op": "chunk", "text": "Hel" },
        { "op": "chunk", "text": "lo" },
        { "op": "tool_call", "id": "call-a", "title": "run_query" },
        { "op": "tool_call", "id": "call-b", "title": "run_query" },
        { "op": "tool_update", "id": "call-b", "status": "completed" },
        { "op": "tool_update", "id": "call-a", "status": "failed" },
        { "op": "plan", "entries": ["look", "answer"] },
        { "op": "chunk", "text": "done" }
    ]))
    .await;
    let session = running.session().await;
    running
        .connection
        .prompt(&session, text("go"))
        .await
        .expect("prompt");

    // Every update the turn produced is already queued when the prompt returns.
    let updates = running.drain_updates();
    assert_eq!(updates.len(), 9, "{updates:#?}");
    assert!(matches!(&updates[0], SessionUpdate::AgentThoughtChunk(_)));
    assert_eq!(message_text(&updates[1]), Some("Hel"));
    assert_eq!(message_text(&updates[2]), Some("lo"));
    // Two parallel calls of one tool stay distinct by id.
    let (SessionUpdate::ToolCall(a), SessionUpdate::ToolCall(b)) = (&updates[3], &updates[4])
    else {
        panic!("expected two tool calls: {updates:#?}");
    };
    assert_eq!((a.tool_call_id.0.as_ref(), a.title.as_str()), ("call-a", "run_query"));
    assert_eq!((b.tool_call_id.0.as_ref(), b.title.as_str()), ("call-b", "run_query"));
    let (SessionUpdate::ToolCallUpdate(done), SessionUpdate::ToolCallUpdate(failed)) =
        (&updates[5], &updates[6])
    else {
        panic!("expected two tool call updates: {updates:#?}");
    };
    assert_eq!(done.tool_call_id.0.as_ref(), "call-b");
    assert_eq!(done.fields.status, Some(ToolCallStatus::Completed));
    assert_eq!(failed.tool_call_id.0.as_ref(), "call-a");
    assert_eq!(failed.fields.status, Some(ToolCallStatus::Failed));
    let SessionUpdate::Plan(plan) = &updates[7] else {
        panic!("expected a plan: {updates:#?}");
    };
    assert_eq!(
        plan.entries.iter().map(|e| e.content.as_str()).collect::<Vec<_>>(),
        ["look", "answer"]
    );
    assert_eq!(message_text(&updates[8]), Some("done"));
    running.finish().await;
}

/// Answers the first permission request with `answer` while the prompt runs, and returns
/// what the request offered, the stop reason and the updates.
async fn permission_round(
    answer: impl FnOnce(PermissionRequest),
) -> (Value, StopReason, Vec<SessionUpdate>) {
    let mut running = Running::start(json!([{
        "op": "permission",
        "tool": "write-file",
        "options": [
            ["allow", "Allow once", "allow_once"],
            ["always", "Always allow", "allow_always"],
            ["reject", "Reject", "reject_once"]
        ]
    }]))
    .await;
    let session = running.session().await;
    let (reason, offered) = tokio::join!(
        running.connection.prompt(&session, text("write it")),
        async {
            let request = running.permissions.recv().await.expect("a permission request");
            let offered = serde_json::to_value(request.request()).expect("json");
            answer(request);
            offered
        }
    );
    let reason = reason.expect("prompt");
    let updates = running.drain_updates();
    running.finish().await;
    (offered, reason, updates)
}

#[tokio::test]
async fn a_permission_request_answered_selected() {
    let (offered, reason, updates) =
        permission_round(|request| request.select("allow").expect("answer")).await;
    assert_eq!(offered["toolCall"]["toolCallId"], "write-file");
    assert_eq!(
        offered["options"],
        json!([
            { "optionId": "allow", "name": "Allow once", "kind": "allow_once" },
            { "optionId": "always", "name": "Always allow", "kind": "allow_always" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" }
        ])
    );
    assert_eq!(reason, StopReason::EndTurn);
    assert_eq!(message_text(&updates[0]), Some("permission:selected:allow"));
}

#[tokio::test]
async fn a_permission_request_answered_cancelled() {
    let (_, reason, updates) =
        permission_round(|request| request.cancel().expect("answer")).await;
    assert_eq!(reason, StopReason::EndTurn);
    assert_eq!(message_text(&updates[0]), Some("permission:cancelled"));
}

#[tokio::test]
async fn session_cancel_reaches_the_agent() {
    let mut running = Running::start(json!([{ "op": "wait_cancel" }])).await;
    let session = running.session().await;
    let (reason, ()) = tokio::join!(running.connection.prompt(&session, text("long")), async {
        running.connection.cancel(&session).expect("session/cancel");
    });
    assert_eq!(reason.expect("prompt"), StopReason::Cancelled);
    let updates = running.drain_updates();
    assert_eq!(message_text(&updates[0]), Some("cancel:received"));
    running.finish().await;
}

#[tokio::test]
async fn an_agent_that_ignores_cancel_ends_when_its_process_is_stopped() {
    let Running {
        harness: _harness,
        process,
        connection,
        mut updates,
        permissions: _permissions,
    } = Running::start(json!([
        { "op": "chunk", "text": "turn started" },
        { "op": "hang" }
    ]))
    .await;
    let session = connection
        .new_session(Path::new("/"), Vec::new())
        .await
        .expect("session/new")
        .session_id;
    let pid = process.pid();
    {
        let prompt = connection.prompt(&session, text("long"));
        tokio::pin!(prompt);

        // Poll the prompt until the agent has started the turn, so `session/prompt` is
        // on the wire before cancel is sent.
        let started = tokio::select! {
            update = updates.recv() => update.expect("the turn's first update"),
            result = &mut prompt => panic!("the turn ended before it started: {result:?}"),
        };
        assert_eq!(message_text(&started.update), Some("turn started"));

        // Cancel is sent, and the agent does not react: the turn is still running.
        connection.cancel(&session).expect("session/cancel");
        assert!(
            tokio::time::timeout(Duration::from_millis(500), &mut prompt)
                .await
                .is_err(),
            "the prompt ended although the agent ignores cancel"
        );

        // Stopping the process is what ends it.
        process.stop(GRACE).await;
        let error = prompt.await.expect_err("the turn is over");
        assert!(
            matches!(error, ConnectionError::TransportEnded { .. }),
            "{error:?}"
        );
        assert!(!alive(pid));
        wait_until("the process group to be gone", || group_is_empty(pid)).await;
    }
    connection.close().await;
}

#[tokio::test]
async fn auth_required_then_authenticate_then_the_session_succeeds() {
    let running = Running::start_with(json!([]), &[("ACP_TEST_AUTH_REQUIRED", "1")]).await;
    let cwd = &running.harness.root;

    let error = running
        .connection
        .new_session(cwd, Vec::new())
        .await
        .expect_err("not signed in");
    let ConnectionError::AuthRequired { auth_methods } = error else {
        panic!("expected AuthRequired, got {error:?}");
    };
    let [AuthMethod::Agent(method)] = auth_methods.as_slice() else {
        panic!("expected one agent auth method: {auth_methods:?}");
    };
    assert_eq!(method.id.0.as_ref(), "test-login");
    assert_eq!(method.name, "Test login");

    // A method the agent never offered is refused.
    let error = running
        .connection
        .authenticate("other")
        .await
        .expect_err("unknown method");
    assert!(matches!(error, ConnectionError::Agent { code: -32602, .. }), "{error:?}");

    running
        .connection
        .authenticate("test-login")
        .await
        .expect("authenticate");
    let session = running
        .connection
        .new_session(cwd, Vec::new())
        .await
        .expect("session/new after authenticate");
    assert_eq!(session.session_id.0.as_ref(), "test-session-0");
    running.finish().await;
}

#[tokio::test]
async fn client_methods_kyomi_does_not_advertise_get_method_not_found_and_the_turn_continues() {
    let mut running = Running::start(json!([
        { "op": "read_file", "path": "/etc/hosts" },
        { "op": "request", "method": "terminal/create" },
        { "op": "request", "method": "fs/write_text_file" },
        { "op": "request", "method": "elicitation/create" },
        { "op": "request", "method": "vendor/unknown" },
        { "op": "chunk", "text": "still going" }
    ]))
    .await;
    let session = running.session().await;
    let reason = running
        .connection
        .prompt(&session, text("go"))
        .await
        .expect("prompt");
    assert_eq!(reason, StopReason::EndTurn);
    let said: Vec<String> = running
        .drain_updates()
        .iter()
        .filter_map(|u| message_text(u).map(str::to_string))
        .collect();
    assert_eq!(
        said,
        [
            "fs:error:-32601",
            "request:error:-32601",
            "request:error:-32601",
            "request:error:-32601",
            "request:error:-32601",
            "still going"
        ]
    );
    running.finish().await;
}

#[tokio::test]
async fn a_crash_mid_turn_is_a_transport_ended_error_with_the_stderr_tail() {
    let mut running = Running::start(json!([
        { "op": "chunk", "text": "before the crash" },
        { "op": "crash", "code": 3, "stderr": "agent exploded: out of cheese" }
    ]))
    .await;
    let session = running.session().await;
    let error = running
        .connection
        .prompt(&session, text("go"))
        .await
        .expect_err("the agent died");
    let ConnectionError::TransportEnded { exit, stderr_tail } = &error else {
        panic!("expected TransportEnded, got {error:?}");
    };
    assert_eq!(exit.expect("exit status").code, Some(3));
    assert!(
        stderr_tail.contains("agent exploded: out of cheese"),
        "{stderr_tail:?}"
    );
    // What it said before dying was delivered.
    assert_eq!(message_text(&running.drain_updates()[0]), Some("before the crash"));
    // The connection is over: later calls fail the same way.
    let cancel = running.connection.cancel(&session);
    assert!(matches!(cancel, Err(ConnectionError::TransportEnded { .. })), "{cancel:?}");
    let again = running.connection.new_session(Path::new("/"), Vec::new()).await;
    assert!(matches!(again, Err(ConnectionError::TransportEnded { .. })), "{again:?}");
    running.finish().await;
}

#[tokio::test]
async fn a_grandchild_of_the_agent_does_not_outlive_it() {
    let mut running = Running::start(json!([{ "op": "spawn_grandchild" }]))
    .await;
    let session = running.session().await;
    running
        .connection
        .prompt(&session, text("go"))
        .await
        .expect("prompt");
    let grandchild: u32 = running
        .drain_updates()
        .iter()
        .find_map(|u| message_text(u)?.strip_prefix("grandchild:")?.parse().ok())
        .expect("the agent reports its grandchild's pid");
    assert!(alive(grandchild));

    let agent = running.process.pid();
    running.finish().await;
    wait_until("the grandchild to be gone", || !alive(grandchild)).await;
    assert!(group_is_empty(agent));
}

#[tokio::test]
async fn the_streams_can_be_taken_only_once() {
    let mut running = Running::start(json!([])).await;
    assert!(running.connection.take_updates().is_none());
    assert!(running.connection.take_permissions().is_none());
    running.finish().await;
}

#[tokio::test]
async fn dropping_the_connection_without_close_releases_the_agents_stdio() {
    let Running {
        harness: _harness,
        process,
        connection,
        updates: _updates,
        permissions: _permissions,
    } = Running::start(json!([])).await;
    drop(connection);
    // The agent sees its stdin close and ends by itself; the process was not stopped.
    tokio::time::timeout(Duration::from_secs(10), process.exited())
        .await
        .expect("the agent ends once the connection is gone")
        .expect("exit");
    stop_and_check(process).await;
}

#[tokio::test]
async fn answering_a_permission_request_after_the_agent_is_gone_is_transport_ended() {
    let Running {
        harness: _harness,
        process,
        connection,
        updates: _updates,
        mut permissions,
    } = Running::start(json!([{
        "op": "permission",
        "tool": "write-file",
        "options": [["allow", "Allow once", "allow_once"]]
    }]))
    .await;
    let session = connection
        .new_session(Path::new("/"), Vec::new())
        .await
        .expect("session/new")
        .session_id;
    let prompt = connection.prompt(&session, text("write it"));
    tokio::pin!(prompt);
    let request = tokio::select! {
        request = permissions.recv() => request.expect("a permission request"),
        _ = &mut prompt => panic!("the turn ended before the permission was answered"),
    };

    let pid = process.pid();
    process.stop(GRACE).await;
    wait_until("the connection to notice", || connection.cancel(&session).is_err()).await;
    let error = request.select("allow").expect_err("the agent is gone");
    assert!(matches!(error, ConnectionError::TransportEnded { .. }), "{error:?}");
    assert!(prompt.await.is_err());
    assert!(!alive(pid));
    wait_until("the process group to be gone", || group_is_empty(pid)).await;
}

/// Two grouped models with different effort levels, and one without any.
fn model_options() -> String {
    json!({
        "models": [
            {"value": "big", "name": "Big", "group": "Acme", "efforts": ["low", "high"]},
            {"value": "wide", "name": "Wide", "group": "Acme", "efforts": ["medium", "max"]},
            {"value": "small", "name": "Small", "group": "Other",
             "notice": ["Auto mode unavailable"]}
        ],
        "rejected": ["max"]
    })
    .to_string()
}

async fn with_options(script: Value) -> Running {
    Running::start_with(script, &[("ACP_TEST_OPTIONS", &model_options())]).await
}

fn current(connection: &AcpConnection) -> (Option<String>, Option<String>) {
    let state = options_state(&connection.options());
    (
        state.model.map(|model| model.current.value),
        state.effort.map(|effort| effort.current.value),
    )
}

fn some(model: &str, effort: Option<&str>) -> (Option<String>, Option<String>) {
    (Some(model.to_string()), effort.map(str::to_string))
}

#[tokio::test]
async fn session_new_brings_the_options_and_a_set_replaces_them() {
    let running = with_options(json!([])).await;
    assert!(running.connection.options().is_empty());
    let session = running.session().await;
    assert_eq!(current(&running.connection), some("big", Some("low")));

    running
        .connection
        .set_config_option(&session, "the-model", "wide")
        .await
        .expect("set the model");
    assert_eq!(current(&running.connection), some("wide", Some("medium")));
    running.finish().await;
}

#[tokio::test]
async fn a_rejected_value_is_an_error_with_the_agents_message_and_changes_nothing() {
    let running = with_options(json!([])).await;
    let session = running.session().await;
    running
        .connection
        .set_config_option(&session, "the-model", "wide")
        .await
        .expect("set the model");

    let error = running
        .connection
        .set_config_option(&session, "the-effort", "max")
        .await
        .expect_err("the agent refuses");
    assert!(error.to_string().contains("max is not available"), "{error}");
    assert_eq!(current(&running.connection), some("wide", Some("medium")));
    running.finish().await;
}

#[tokio::test]
async fn text_sent_outside_a_turn_is_a_notice_and_not_an_update() {
    let mut running = with_options(json!([{ "op": "chunk", "text": "the answer" }])).await;
    let mut events = running.connection.take_events().expect("events");
    let session = running.session().await;
    running
        .connection
        .set_config_option(&session, "the-model", "small")
        .await
        .expect("set the model");

    assert!(
        matches!(events.try_recv(), Ok(SessionEvent::Notice { text, .. }) if text == "Auto mode unavailable")
    );
    assert_eq!(current(&running.connection), some("small", None));

    running
        .connection
        .prompt(&session, text("hello"))
        .await
        .expect("prompt");
    let said: Vec<_> = running
        .drain_updates()
        .iter()
        .filter_map(|update| message_text(update).map(str::to_string))
        .collect();
    assert_eq!(said, ["the answer"]);
    assert!(events.try_recv().is_err());
    running.finish().await;
}

#[tokio::test]
async fn the_agents_own_changes_are_reported_and_kept_only_once_applied() {
    let mut running = with_options(json!([
        { "op": "change_options", "model": "wide" }
    ]))
    .await;
    let mut events = running.connection.take_events().expect("events");
    let session = running.session().await;
    assert!(running.connection.take_events().is_none());

    running.connection.prompt(&session, text("one")).await.expect("prompt");
    assert!(matches!(events.try_recv(), Ok(SessionEvent::OptionsChanged { keep: false })));
    assert_eq!(current(&running.connection), some("wide", Some("medium")));

    running.connection.mark_applied();
    running.connection.prompt(&session, text("two")).await.expect("prompt");
    assert!(matches!(events.try_recv(), Ok(SessionEvent::OptionsChanged { keep: true })));
    running.finish().await;
}

#[tokio::test]
async fn a_signed_out_answer_to_a_set_or_a_prompt_asks_for_a_sign_in() {
    let options = model_options();
    let mut running = Running::start_with(
        json!([]),
        &[("ACP_TEST_OPTIONS", &options), ("ACP_TEST_PROMPT_AUTH_REQUIRED", "1")],
    )
    .await;
    let session = running.session().await;
    let set = running
        .connection
        .set_config_option(&session, "the-model", "small")
        .await
        .expect_err("signed out");
    let prompted = running
        .connection
        .prompt(&session, text("hello"))
        .await
        .expect_err("signed out");
    for error in [set, prompted] {
        assert!(
            matches!(&error, ConnectionError::AuthRequired { auth_methods } if auth_methods.len() == 1),
            "{error:?}"
        );
    }
    running.finish().await;
}
